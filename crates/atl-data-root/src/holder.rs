// SPDX-License-Identifier: AGPL-3.0-or-later
//! The atld holding a data root, as another process of the user finds it (`atl run` joining it): who holds the lock, where its control socket is, and how long each phase of its life may take.
//! One home for both sides: atld runs by these times, a client waits by them.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use atl_flock::{Flock, Mode};

/// The run's control socket, below atld's `--root`.
pub const CONTROL_SOCKET: &str = "control.sock";
/// The control socket's answer to `start` once the run's end has begun: the root is about to be free, so the client waits for the lock and starts an atld of its own. A word, not an `error <why>`: a refusal is final, this is not.
pub const ENDING: &str = "ending";
/// The holder `status` names once the idle time is over and only the idle compile keeps atld: without that job it would have ended.
pub const OPTIMISING: &str = "optimising apps";

/// When atld ends by itself (atld `--idle-exit`, control `idle-exit <value>`): how long it stays with nothing in use (a window, a foreground service, an install, an instrumentation run).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleExit {
    /// `0`: as soon as nothing is in use
    Now,
    /// `90s`, `30m`, `2h`: once nothing was in use for this long; never zero
    After(Duration),
    /// `never`: only on `stop`, as AOSP's system_server outlives its apps
    Never,
}

/// The units a duration is written in, largest first: seconds, suffix.
const UNITS: [(u64, char); 3] = [(3600, 'h'), (60, 'm'), (1, 's')];

impl std::fmt::Display for IdleExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Now => f.write_str("0"),
            Self::Never => f.write_str("never"),
            // the largest unit that holds it whole: `parse` reads it back
            Self::After(d) => {
                let secs = d.as_secs();
                let (size, unit) = UNITS
                    .into_iter()
                    .find(|(size, _)| secs % size == 0)
                    .unwrap_or((1, 's'));
                write!(f, "{}{unit}", secs / size)
            }
        }
    }
}

impl std::str::FromStr for IdleExit {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "0" => return Ok(Self::Now),
            "never" => return Ok(Self::Never),
            _ => {}
        }
        let secs = UNITS.into_iter().find_map(|(size, unit)| {
            let number = s.strip_suffix(unit)?;
            // digits only: `u64::from_str` would take a sign
            let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| number.parse::<u64>().ok()?.checked_mul(size))?
        });
        match secs {
            Some(0) => Ok(Self::Now),
            Some(secs) => Ok(Self::After(Duration::from_secs(secs))),
            None => Err(format!(
                "`{s}`: expected `0`, `never` or a duration such as `90s`, `30m`, `2h`"
            )),
        }
    }
}

/// atld's `--idle-exit` value as a client sends it: a policy, or the user's setting, which atld reads (`apps.toml` `[background] idle_exit`; `atl start` without the option).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleExitArg {
    Setting,
    Value(IdleExit),
}

impl std::fmt::Display for IdleExitArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Setting => f.write_str("setting"),
            Self::Value(v) => v.fmt(f),
        }
    }
}

impl std::str::FromStr for IdleExitArg {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "setting" => Ok(Self::Setting),
            _ => s.parse().map(Self::Value),
        }
    }
}

/// The command that ends the atld holding `data_root`, as a refusal names it.
pub fn stop_command(data_root: &Path) -> String {
    format!("`atl stop --data-root {}`", data_root.display())
}

/// atld's `--stop-grace-ms` default. A stop writes one line per counter key (tens) and exits: milliseconds; 2 s is a loaded machine's margin.
pub const STOP_GRACE_MS: u64 = 2_000;
/// How long the services may take to register: servicemanager's start, then two addService round trips (well under a second measured by `xtask test binder`; libbinder waits 1 s
/// per retry while the context manager is missing); 20 s for a loaded machine.
pub const READY: Duration = Duration::from_secs(20);
/// What each install session adds to the services' start (they install before registering): the installer measured 0.8-5.1 s cold (inst-m3/m5) plus staging copies of up to ~600 MB (an asset-pack split)
/// at a slow disk's ~10 MB/s; a loaded machine's margin.
pub const INSTALL_READY: Duration = Duration::from_secs(120);

/// How long an atld whose end has begun may still hold the lock: its teardown waits at most one grace each for the system processes (stopped in parallel), the installer lane, binderd and the log copiers.
/// 8 s: inside `xtask remote run-apk`'s KILL_GRACE (10 s after the limit's TERM) and the harness's STOP_WAIT (10 s after `stop`).
pub const RELEASE_WAIT: Duration = Duration::from_millis(4 * STOP_GRACE_MS);
/// How long an atld that has the lock may take to bind its control socket: the layout move and the wipe of its last runtime root, less work than the services' start.
pub const BIND_WAIT: Duration = READY;
/// How long a `start` may wait for its reply. It waits in the listen backlog until the services are up, and `atl run` starts atld with one install session at most.
pub const REPLY_WAIT: Duration = READY.saturating_add(INSTALL_READY);

/// The runtime root (`--root`) of the product's atld on `data_root`: atld wipes and makes it at each start.
pub fn run_root(data_root: &Path) -> PathBuf {
    data_root.join("run").join("root")
}

/// The control socket of the product's atld on `data_root`.
pub fn control_socket(data_root: &Path) -> PathBuf {
    run_root(data_root).join(CONTROL_SOCKET)
}

/// The data root's lock file ([`crate::lock`]).
pub(crate) fn lock_file(data_root: &Path) -> PathBuf {
    data_root.join(".lock")
}

/// The pid text of the atld holding `data_root` (empty between its lock and its write), None when the root is free. Makes nothing.
/// The probe is a shared lock held for an instant: an atld taking its lock in that instant fails as "in use", but then this caller saw the root free, so one of the two still starts.
pub fn holder(data_root: &Path) -> Result<Option<String>> {
    let path = lock_file(data_root);
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    if Flock::try_take(file, Mode::Shared)
        .with_context(|| format!("flock {}", path.display()))?
        .is_some()
    {
        return Ok(None);
    }
    let pid = std::fs::read_to_string(&path).unwrap_or_default();
    Ok(Some(pid.trim().to_owned()))
}
