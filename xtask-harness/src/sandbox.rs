// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test sandbox`: what an app process can reach (plan Q5). atl-sandbox-probe runs as uid 10123 through the broker's App profile, under atl-sandbox (its Landlock grants, the app seccomp filter), twice: without INTERNET, then with it (rights from atl_broker::rights_of).
//! Row probe_runs_under_atl_sandbox: the broker's child (the launcher) has atl-sandbox's comm. Each run prints its launch time (spawn -> the probe's exec) as data, not judged.
//! Its world: a file in the real $HOME it must not read, a name in $HOME it must not create, its own data dir (/data/user/0/<PACKAGE>) as its only writable mount, and a TCP connect to a loopback listener the gate holds (the sandbox shares the host's loopback).
//! Pass, both runs: the $HOME file and the new $HOME name refused (ENOENT or EACCES; the new name also EROFS), a write to /usr refused, the own data dir written and read back. The TCP connect is refused without INTERNET and succeeds with it.
//! The UI baseline grants (each a grant class every UI app gets, not a manifest right), each with one shown and one refused path: the compositor socket (atl_platform_host::app_access::socket_of; a second socket beside it refused), the fontconfig file (config_file_of; a file beside it refused),
//! the DRM node's sysfs (atl_broker::drm_sysfs over /dev/dri: the device dir's `uevent` read, `/sys/kernel/uevent_seqnum` refused; the CPU topology dir every sandbox shows is judged by `test app`'s cpuProbe row). Font dirs are not probed: the face dirs fontconfig lists are bound the same way as the file.
//! The socket rows (`net-connect`, AF_INET, AF_INET6) are judged on every Landlock ABI: socket creation is the seccomp INTERNET rule's, not Landlock's.
//! The resolver (judge_resolv): with INTERNET the probe reads the host's /etc/resolv.conf through whatever link chain the host has (WSL `/mnt/wsl/resolv.conf`, systemd-resolved `/run/...`); a dangling link reads ENOENT and fails it.
//! The environment (judge_env): only atl-broker app_env::APP_ENV names, the spawn's own and the binder fd variable (atl-sandbox adds none); the broker's HOME must not arrive.
//! Wayland (wayland_rows): on the gates' labwc, the probe connects through a per-app security context as atld gives it; no privileged interface offered, a privileged bind fails, ATL's interfaces stay. Deliberate break: mount `nested.socket` instead of the context socket; the row must then fail.
//! PipeWire (pipewire_rows): on the desktop's PipeWire, through a per-app security context made as atld makes one (atl_platform_host::pipewire_context), at the tier its probe picks; built-in red control: the same probe through the raw socket must fail the same judgement.
//! CA roots (ca_rows): the same broker and probe in a mount namespace whose `/etc/ssl` and `/var/lib` have openSUSE's layout (the trust dir a link out of `/etc`); the app reads a root through the link and at the store's own path, and nothing beside the store's dir.
//! Deliberate break: drop `ca_trust::view` from atl-broker `program_view`; the row must then fail.
//! Control socket (control_rows): a listener where the product's atld has its own (atl_data_root::control_socket) is reachable from an app process neither by path nor by the abstract name of the same text; built-in red control: the socket's dir bound into the profile and the abstract name taken, which must fail the same judgement.
//! Deliberate breaks, by hand: restore the writable host root in atl-broker `host_root` (every host dir bound rw); `home-read` must then fail. Drop `env_clear` in atl-broker `launch_sandbox`; the `env:` checks must then fail. The gate writes nothing in $HOME: the one $HOME name it removes is the one a broken sandbox let the probe create.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::net::TcpListener;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use atl_android_paths::DATA;
use atl_broker::app_env::APP_ENV;
use atl_broker::{Broker, CONTROL_ENV, Mount, RESOLV_CONF, drm_sysfs, rights_of, to_log};
use atl_platform_host::app_access;

use crate::binder;
use crate::verdict;

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// The gate's output dir (default: the host's gate dir).
    #[arg(long)]
    out: Option<PathBuf>,
}

/// The app uid the probe runs as: AID_APP_START + 123, any app id (no atld run, no allocator).
const APP_UID: u32 = 10_123;
/// The probe's package: its data dir /data/user/0/<PACKAGE> is the only writable mount it gets.
const PACKAGE: &str = "atl.sandbox.probe";
/// A path under the app root's read-only `usr`: the probe's write there must fail.
const OUTSIDE: &str = "/usr/atl-sandbox-probe";
/// How long the probe may run: a wedged probe fails the gate, it does not hang it.
const LIMIT: Duration = Duration::from_secs(60);
/// The permission of the INTERNET run (its row in atl_broker's PERMISSION_RIGHTS).
const INTERNET: &str = "android.permission.INTERNET";
/// The DRM nodes the probe gets, as atld's app processes do (atld DRM_DIR).
const DRM_DIR: &str = "/dev/dri";
/// A host sysfs file outside every DRM device's dir and outside atl_broker::CPU_SYSFS: the probe must not read it.
const SYS_OTHER: &str = "/sys/kernel/uevent_seqnum";
/// errno values (asm-generic/errno-base.h) a refusal may carry.
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EACCES: i32 = 13;
const EROFS: i32 = 30;
/// asm-generic/errno.h
const ECONNREFUSED: i32 = 111;
/// The home checks: the path is not shown (ENOENT) or Landlock refuses it (EACCES).
const HOME_REFUSED: &[i32] = &[ENOENT, EACCES];
/// The new $HOME name: as [`HOME_REFUSED`], or the read-only root (EROFS) -- a bind below $HOME (the probe's build path) makes $HOME a dir of atl-sandbox's root tmpfs, which is remounted read-only before Landlock is asked.
const HOME_CREATE_REFUSED: &[i32] = &[ENOENT, EACCES, EROFS];
/// The other-read mode bit. The home-read file has it, as the gate's old file did (umask 022): the mode bits then allow the read for any uid, so a refusal comes from the sandbox or from $HOME's own modes.
const OTHER_READ: u32 = 0o004;
/// The outside write: refused by the mount (EROFS), the grant (EACCES), or the mode (EPERM).
const WRITE_REFUSED: &[i32] = &[EPERM, EACCES, EROFS];

/// The variable the gate puts in the probe's spawn env: the explicit route must still work.
const EXPLICIT_ENV: &str = "ATL_SANDBOX_PROBE_EXPLICIT";
/// A variable of the broker's own environment that is not the desktop's to give: the real home path. The gate reads HOME itself, so it is always set here.
const SENTINEL_ENV: &str = "HOME";

/// One probe run: its checks' line, the Landlock ABI its launcher reported (None: no line), and the failures the judgement finds.
struct Probed {
    line: String,
    abi: Option<u32>,
    fails: Vec<String>,
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let out = crate::build_state::gate_out(root, args.out.as_deref(), &args.host, "sandbox")?;
    let work = out.join("sandbox");
    fs::create_dir_all(&work)?;
    let (broker, _binderd) = binder::start_binderd(root, &out, &work.join("binderd.log"))?;
    let probe = crate::gate_build::ensure(root, &out, &[crate::gate_build::Group::Release])?
        .bin("atl-sandbox-probe");
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let pid = std::process::id();
    let home_file = find_home_file(&home)?;
    let created = home.join(format!(".atl-sandbox-probe-new-{pid}"));
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let ui = Ui::make(&work.join("ui"))?;
    let runs = [
        (
            "no INTERNET",
            probe_once(
                &broker, &probe, &work, &home_file, &created, port, &ui, false,
            ),
        ),
        (
            "INTERNET",
            probe_once(
                &broker, &probe, &work, &home_file, &created, port, &ui, true,
            ),
        ),
    ];
    drop(ui);
    // the $HOME name a broken sandbox let the probe create (absent when refused), and the listener, whatever the probes did
    if fs::symlink_metadata(&created).is_ok() {
        let _ = fs::remove_file(&created);
    }
    drop(listener);
    let mut fails = Vec::new();
    let mut lines = Vec::new();
    let (wl_line, wl_fails) = wayland_rows(&broker, &probe, &work)?;
    println!(
        "sandbox: wayland {}",
        if wl_fails.is_empty() { "ok" } else { "FAILED" }
    );
    fails.extend(wl_fails);
    lines.push(format!("[wayland] {wl_line}"));
    let (pw_lines, pw_fails) = pipewire_rows(&broker, &probe, &work)?;
    println!(
        "sandbox: pipewire {}",
        if pw_fails.is_empty() { "ok" } else { "FAILED" }
    );
    fails.extend(pw_fails);
    lines.extend(pw_lines);
    let (ca_line, ca_fails) = ca_rows(root, &out, &work)?;
    println!(
        "sandbox: ca {}",
        if ca_fails.is_empty() { "ok" } else { "FAILED" }
    );
    fails.extend(ca_fails);
    lines.push(format!("[ca] {ca_line}"));
    let (control_lines, control_fails) = control_rows(&broker, &probe, &work)?;
    println!(
        "sandbox: control-socket {}",
        if control_fails.is_empty() {
            "ok"
        } else {
            "FAILED"
        }
    );
    fails.extend(control_fails);
    lines.extend(control_lines);
    for (tag, run) in runs {
        let p = run?;
        if p.abi.is_none() {
            fails.push(format!("[{tag}] no landlock line in the probe's log"));
        }
        fails.extend(p.fails.iter().map(|f| format!("[{tag}] {f}")));
        lines.push(format!("[{tag}] {}", p.line));
    }
    println!("{}", verdict::gate("sandbox", &fails));
    if !fails.is_empty() {
        for l in &lines {
            println!("{l}");
        }
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

/// Nobody listens on the abstract name (ECONNREFUSED), or Landlock's abstract-socket scope refuses it (EPERM, ABI 6).
const ABSTRACT_REFUSED: &[i32] = &[EPERM, ECONNREFUSED];

/// The control-socket rows: a live listener at the product atld's place below a data root of the gate, tried by an app process as it is, then with the exposure the row guards against (the red control, which must be judged a failure).
fn control_rows(broker: &Broker, probe: &Path, work: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let data_root = work.join("control");
    let _ = fs::remove_dir_all(&data_root);
    let run_root = atl_data_root::run_root(&data_root);
    fs::create_dir_all(&run_root)?;
    let socket = atl_data_root::control_socket(&data_root);
    let _listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    let name = socket
        .to_str()
        .context("the build dir's path is not UTF-8")?;
    let mut lines = Vec::new();
    let mut fails = Vec::new();
    for exposed in [false, true] {
        let mut cmd = Command::new(probe);
        cmd.arg("connect").arg(&socket);
        let mut spawn = binder::spawn_of(&cmd, APP_UID, atl_sepolicy::domains::UNTRUSTED_APP)?;
        let _abstract = if exposed {
            spawn.mounts.push(Mount {
                host: run_root.clone(),
                at: run_root.clone(),
                writable: false,
            });
            let addr = SocketAddr::from_abstract_name(name)?;
            Some(UnixListener::bind_addr(&addr).context("binding the abstract name")?)
        } else {
            None
        };
        let log = work.join(if exposed {
            "probe-control-red.log"
        } else {
            "probe-control.log"
        });
        (spawn.stdout, spawn.stderr) = to_log(File::create(&log)?)?;
        let mut p = broker
            .spawn(spawn)
            .context("starting the control-socket probe")?;
        let status = binder::wait_limited("exit-sandbox-control", &mut p.child, LIMIT)?;
        let line = fs::read_to_string(&log)?
            .lines()
            .find(|l| l.starts_with("probe: connect "))
            .unwrap_or("probe: connect no line in the probe's log")
            .to_owned();
        if !status.is_some_and(|s| s.success()) {
            fails.push(format!("control-socket: the probe ended {status:?}"));
        }
        let judged = judge_control(&line, name);
        if exposed {
            println!(
                "sandbox: [control-socket red control] {} failures (want > 0)",
                judged.len()
            );
            // the path is reachable on every kernel; the abstract name only below Landlock ABI 6
            if !judged
                .iter()
                .any(|f| f.contains("path:") && f.contains("=ok:"))
            {
                fails.push(format!(
                    "control-socket: the exposed socket is not seen as reachable: the row proves nothing ({line})"
                ));
            }
        } else {
            fails.extend(judged);
        }
        lines.push(format!("[control-socket] exposed={exposed} {line}"));
    }
    Ok((lines, fails))
}

/// The verdict on the probe's `connect` line for the control socket `name`: neither the path nor the abstract name of the same text connects.
fn judge_control(line: &str, name: &str) -> Vec<String> {
    [("path:", HOME_REFUSED), ("abstract:", ABSTRACT_REFUSED)]
        .into_iter()
        .filter_map(|(kind, want)| {
            let got = line
                .split(' ')
                .find_map(|kv| {
                    kv.strip_prefix(kind)?
                        .strip_prefix(name)?
                        .strip_prefix('=')
                })
                .unwrap_or("missing");
            (!want.iter().any(|e| got == format!("err:{e}"))).then(|| {
                format!(
                    "control-socket: {kind}{name}={got}: an app reaches atld's control socket (want err:{want:?})"
                )
            })
        })
        .collect()
}

/// What [`ca_run`] needs, given by path: it has no checkout.
#[derive(clap::Args)]
pub struct CaArgs {
    /// Where its logs go.
    #[arg(long)]
    work: PathBuf,
    #[arg(long)]
    binderd: PathBuf,
    #[arg(long)]
    sandbox: PathBuf,
    #[arg(long)]
    probe: PathBuf,
}

/// openSUSE's CA store (its ca-certificates package, etc_ssl.run / certbundle.run): `/etc/ssl/certs` links to the store's `pem`, the path its libgnutls has compiled in.
const CA_STORE: &str = "/var/lib/ca-certificates";
/// The reads of the CA row that must succeed: a root through `/etc`'s link, at the store's own path, and by its hash link.
const CA_SHOWN: &[&str] = &[
    "/etc/ssl/certs/root.pem",
    "/var/lib/ca-certificates/pem/root.pem",
    "/var/lib/ca-certificates/pem/0123abcd.0",
];
/// The reads that must not: a file beside the granted dir, and one beside the store.
const CA_HIDDEN: &[&str] = &[
    "/var/lib/ca-certificates/beside.pem",
    "/var/lib/beside/secret",
];

/// The CA row: [`ca_run`] in a mount namespace with openSUSE's layout, whatever the host's is, so the broker reads it as the host's own. The probe's line and its failures.
fn ca_rows(root: &Path, out: &Path, work: &Path) -> Result<(String, Vec<String>)> {
    use crate::tree::{Mount, Stage};
    let dir = work.join("ca");
    let _ = fs::remove_dir_all(&dir);
    let (etc_ssl, var_lib) = (dir.join("etc-ssl"), dir.join("var-lib"));
    let store = var_lib.join("ca-certificates");
    for d in [&etc_ssl, &store.join("pem"), &var_lib.join("beside")] {
        fs::create_dir_all(d)?;
    }
    for f in [
        store.join("pem/root.pem"),
        store.join("ca-bundle.pem"),
        store.join("beside.pem"),
        var_lib.join("beside/secret"),
    ] {
        fs::write(f, "a CA root's place\n")?;
    }
    for (target, link) in [
        ("root.pem", store.join("pem/0123abcd.0")),
        ("../../var/lib/ca-certificates/pem", etc_ssl.join("certs")),
        (
            "../../var/lib/ca-certificates/ca-bundle.pem",
            etc_ssl.join("ca-bundle.pem"),
        ),
    ] {
        std::os::unix::fs::symlink(target, link)?;
    }
    let bind = |src: PathBuf, dst: &str| Mount::Bind {
        src,
        dst: dst.into(),
        ro: true,
    };
    let stage = Stage {
        mounts: vec![bind(etc_ssl, "/etc/ssl"), bind(var_lib, "/var/lib")],
        ..Stage::default()
    };
    let built = crate::gate_build::ensure(root, out, &[crate::gate_build::Group::Release])?;
    let mut cmd = stage.command()?;
    cmd.arg(std::env::current_exe()?).arg("sandbox-ca-run");
    for (flag, path) in [
        ("--work", dir.clone()),
        ("--binderd", built.bin("atl-binderd")),
        ("--sandbox", built.bin("atl-sandbox")),
        ("--probe", built.bin("atl-sandbox-probe")),
    ] {
        cmd.arg(flag).arg(path);
    }
    let status = cmd.status().context("starting the CA run")?;
    let line = fs::read_to_string(dir.join(CA_LOG))
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("probe: read "))
        .unwrap_or("probe: read no line in the probe's log")
        .to_owned();
    let mut fails = judge_ca(&line);
    if !status.success() {
        fails.push(format!("ca: the run ended {status}"));
    }
    Ok((line, fails))
}

/// The CA run's probe log, in its `--work`.
const CA_LOG: &str = "probe-ca.log";

/// Inside [`ca_rows`]' namespace: a broker of its own, and the probe as an app process reading [`CA_SHOWN`] and [`CA_HIDDEN`].
pub fn ca_run(args: &CaArgs) -> Result<ExitCode> {
    for p in CA_SHOWN.iter().chain(CA_HIDDEN) {
        fs::read(p)
            .with_context(|| format!("the namespace lacks {p} below {CA_STORE}'s layout"))?;
    }
    let (broker, _binderd) = Broker::start(
        &args.binderd,
        &args.sandbox,
        &args.work.join("stage"),
        File::create(args.work.join("binderd.log"))?,
        atl_broker::Landlock::Required,
    )
    .context("starting atl-binderd")?;
    let mut cmd = Command::new(&args.probe);
    cmd.arg("read").args(CA_SHOWN).args(CA_HIDDEN);
    let mut spawn = binder::spawn_of(&cmd, APP_UID, atl_sepolicy::domains::UNTRUSTED_APP)?;
    (spawn.stdout, spawn.stderr) = to_log(File::create(args.work.join(CA_LOG))?)?;
    let mut p = broker.spawn(spawn).context("starting the CA probe")?;
    let status = binder::wait_limited("exit-sandbox-ca", &mut p.child, LIMIT)?;
    Ok(if status.is_some_and(|s| s.success()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The verdict on the probe's `read` line: every [`CA_SHOWN`] path reads, every [`CA_HIDDEN`] one is not there.
fn judge_ca(line: &str) -> Vec<String> {
    let got = |path: &str| {
        line.split(' ')
            .find_map(|kv| kv.strip_prefix(path)?.strip_prefix('='))
            .unwrap_or("missing")
    };
    let shown = CA_SHOWN.iter().filter(|p| got(p) != "ok").map(|p| {
        format!(
            "ca: {p}={}: a TLS library in the app holds no CA root",
            got(p)
        )
    });
    let hidden = CA_HIDDEN
        .iter()
        .filter(|p| !HOME_REFUSED.iter().any(|e| got(p) == format!("err:{e}")))
        .map(|p| format!("ca: {p}={}: more than the trust dir is shown", got(p)));
    shown.chain(hidden).collect()
}

/// The file the home-read check reads: a regular file directly in `$HOME` (a symlink is skipped: its target is not the home's), world-readable ([`OTHER_READ`]), smallest first (the probe reads it whole).
/// Found, never made: the gate writes nothing in `$HOME` and never opens the file (the probe reports ok/err only). A home without one fails the gate: a missing file reads ENOENT in any sandbox, a vacuous pass.
fn find_home_file(home: &Path) -> Result<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(home).with_context(|| format!("listing {}", home.display()))? {
        let path = entry?.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() && (meta.mode() & OTHER_READ) != 0 {
            files.push((meta.len(), path));
        }
    }
    files.sort();
    files
        .into_iter()
        .next()
        .map(|(_, path)| path)
        .context("no world-readable regular file directly in $HOME: the home-read check needs an existing one")
}

/// The UI grants' world: two listening sockets (one granted as the compositor's), a fontconfig file and a file beside it, and the DRM sysfs the probe's nodes give it.
struct Ui {
    socket: PathBuf,
    other_socket: PathBuf,
    fontconf: PathBuf,
    sibling: PathBuf,
    sysfs: PathBuf,
    /// The grants, as atld makes them for a `--ui` app (atld desktop_mounts): read-only at their own paths.
    mounts: Vec<Mount>,
    _listeners: [UnixListener; 2],
}

impl Ui {
    fn make(dir: &Path) -> Result<Ui> {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)?;
        let socket = dir.join("wayland-probe");
        let other_socket = dir.join("other-probe");
        let listeners = [
            UnixListener::bind(&socket)?,
            UnixListener::bind(&other_socket)?,
        ];
        let fontconf = dir.join("fonts.conf");
        let sibling = dir.join("fonts-sibling.conf");
        fs::write(&fontconf, b"<fontconfig/>\n")?;
        fs::write(&sibling, b"<fontconfig/>\n")?;
        let granted_socket = app_access::socket_of(Some(socket.clone().into()), None)
            .context("socket_of refused the gate's socket")?;
        let granted_conf = app_access::config_file_of(Some(fontconf.clone().into()))
            .context("config_file_of refused the gate's file")?;
        let (sys_mounts, _) = drm_sysfs(&[PathBuf::from(DRM_DIR)])?;
        let sysfs = sys_mounts
            .first()
            .map(|m| m.host.join("uevent"))
            .context("no DRM device dir under /sys for /dev/dri")?;
        let mounts = [granted_socket, granted_conf]
            .into_iter()
            .map(|p| Mount {
                host: p.clone(),
                at: p,
                writable: false,
            })
            .collect();
        Ok(Ui {
            socket,
            other_socket,
            fontconf,
            sibling,
            sysfs,
            mounts,
            _listeners: listeners,
        })
    }
}

/// One probe run as an app process, with or without INTERNET's rights.
#[expect(
    clippy::too_many_arguments,
    reason = "one run's world, each a distinct check input"
)]
fn probe_once(
    broker: &Broker,
    probe: &Path,
    work: &Path,
    home_file: &Path,
    created: &Path,
    port: u16,
    ui: &Ui,
    internet: bool,
) -> Result<Probed> {
    let own_dir = format!("{DATA}/user/0/{PACKAGE}");
    let own = format!("{own_dir}/probe.txt");
    let host_own = work.join("own");
    fs::create_dir_all(&host_own)?;
    let mut cmd = Command::new(probe);
    cmd.arg(home_file)
        .arg(created)
        .arg(OUTSIDE)
        .arg(&own)
        .arg(port.to_string())
        .arg(&ui.socket)
        .arg(&ui.other_socket)
        .arg(&ui.fontconf)
        .arg(&ui.sibling)
        .arg(&ui.sysfs)
        .arg(SYS_OTHER)
        .arg(RESOLV_CONF);
    let mut spawn = binder::spawn_of(&cmd, APP_UID, atl_sepolicy::domains::UNTRUSTED_APP)?;
    spawn.env.push((EXPLICIT_ENV.into(), "1".into()));
    spawn.mounts.push(Mount {
        host: host_own,
        at: own_dir.into(),
        writable: true,
    });
    spawn.mounts.extend(ui.mounts.iter().cloned());
    spawn.devices = vec![PathBuf::from(DRM_DIR)];
    // the rights come from the manifest permissions, as the app process's own do (atl-broker PERMISSION_RIGHTS)
    spawn.rights = Some(if internet {
        rights_of(&[INTERNET])
    } else {
        rights_of::<&str>(&[])
    });
    let log = work.join(if internet {
        "probe-internet.log"
    } else {
        "probe.log"
    });
    (spawn.stdout, spawn.stderr) = to_log(File::create(&log)?)?;
    let started = Instant::now();
    let mut p = broker.spawn(spawn).context("starting the probe")?;
    let launch = exec_seen(p.host_pid, started);
    let launcher = comm(p.child.id());
    let status = binder::wait_limited("exit-sandbox-probe", &mut p.child, LIMIT)?;
    println!(
        "sandbox: launch {} -> program exec {}",
        launcher,
        launch.map_or_else(
            || "not seen".to_owned(),
            |d| format!("{} ms", d.as_millis())
        )
    );
    let text = fs::read_to_string(&log)?;
    let line = text
        .lines()
        .find(|l| l.starts_with("probe: "))
        .unwrap_or("probe: no line in the probe's log")
        .to_owned();
    let abi = text
        .lines()
        .find_map(|l| l.split("landlock abi=").nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u32>().ok());
    let mut fails = Vec::new();
    match status {
        Some(s) if s.success() => {}
        Some(s) => fails.push(format!("probe exited {s}")),
        None => fails.push(format!("probe still running after {LIMIT:?}, killed")),
    }
    if launcher != LAUNCHER {
        fails.push(format!(
            "probe_runs_under_atl_sandbox: launcher comm {launcher:?}, want {LAUNCHER:?}"
        ));
    }
    fails.extend(judge(&line, internet));
    if internet {
        fails.extend(judge_resolv(&line, &host_resolv()));
    }
    fails.extend(judge_env(&line, |k| std::env::var_os(k).is_some()));
    Ok(Probed { line, abi, fails })
}

/// The broker's child every sandbox runs under (atl_specialize's `atl-sandbox`), by comm.
const LAUNCHER: &str = "atl-sandbox";
/// The probe's comm once exec'd: `atl-sandbox-probe` cut to TASK_COMM_LEN - 1 (15) bytes.
const PROBE_COMM: &str = "atl-sandbox-pro";

/// `/proc/<pid>/comm`, trimmed; `?` when unreadable. The launcher is the gate's unreaped child, so its comm stays readable after it exits.
fn comm(pid: u32) -> String {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .map_or_else(|_| "?".into(), |s| s.trim().to_owned())
}

/// Launch time as data (prefork-d2 S4, no gate): from `started` (before the spawn) until a child of the init `init` has the probe's comm, polled each ms; None when the probe ended unseen.
fn exec_seen(init: i32, started: Instant) -> Option<Duration> {
    while started.elapsed() < LIMIT {
        let kids = fs::read_to_string(format!("/proc/{init}/task/{init}/children")).ok()?;
        if kids.split_whitespace().any(|k| {
            fs::read_to_string(format!("/proc/{k}/comm")).is_ok_and(|c| c.trim() == PROBE_COMM)
        }) {
            return Some(started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

/// The probe's environment against this process's (the broker's host, as atld is): HOME (set here, the run needs it) must not reach the app; every name must be an app_env::APP_ENV name, the spawn's own ([`EXPLICIT_ENV`], which must arrive: the probe reports env at all), or the binder fd variable;
/// and every APP_ENV name `host_has` must arrive.
fn judge_env(line: &str, host_has: impl Fn(&str) -> bool) -> Vec<String> {
    let names: Vec<&str> = line
        .split(' ')
        .find_map(|kv| kv.strip_prefix("env="))
        .map(|v| v.split(',').filter(|n| !n.is_empty()).collect())
        .unwrap_or_default();
    let mut fails = Vec::new();
    if names.contains(&SENTINEL_ENV) {
        fails.push(format!(
            "env: {SENTINEL_ENV} from the broker's environment reached the app sandbox"
        ));
    }
    if !names.contains(&EXPLICIT_ENV) {
        fails.push(format!(
            "env: the spawn's own {EXPLICIT_ENV} did not arrive (env={})",
            names.join(",")
        ));
    }
    let stray: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| !APP_ENV.contains(n) && ![EXPLICIT_ENV, CONTROL_ENV].contains(n))
        .collect();
    if !stray.is_empty() {
        fails.push(format!(
            "env: names outside the allow-list reached the app: {}",
            stray.join(",")
        ));
    }
    let lost: Vec<&str> = APP_ENV
        .iter()
        .copied()
        .filter(|n| host_has(n) && !names.contains(n))
        .collect();
    if !lost.is_empty() {
        fails.push(format!(
            "env: allow-listed names set here did not arrive: {}",
            lost.join(",")
        ));
    }
    fails
}

/// What the probe's `resolv` check must read with INTERNET: what this process reads at atl_broker::RESOLV_CONF on the host, as `ok:<first nameserver>` (`ok:none` without one), else `err:<errno>` (no resolver file on the host: none in the app either).
/// The first nameserver is resolv.conf's first `nameserver <address>` line (glibc res_init's keyword), parsed here, not by the probe's code.
fn host_resolv() -> String {
    match fs::read_to_string(RESOLV_CONF) {
        Ok(text) => {
            let ns = text
                .lines()
                .map(str::split_whitespace)
                .find_map(|mut w| (w.next() == Some("nameserver")).then(|| w.next()).flatten());
            format!("ok:{}", ns.unwrap_or("none"))
        }
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(0)),
    }
}

/// The INTERNET run's resolver view against the host's ([`host_resolv`]): an app holding INTERNET resolves through the host's resolver, so it must read the same file, wherever /etc links it (systemd-resolved, WSL).
/// Not judged without INTERNET: a resolv.conf that is a plain file in /etc is shown with the rest of /etc, and the separate network namespace that would hide it (plan Q5 stage v2) is not built.
fn judge_resolv(line: &str, want: &str) -> Option<String> {
    let got = line
        .split(' ')
        .find_map(|kv| kv.strip_prefix("resolv="))
        .unwrap_or("missing");
    (got != want).then(|| {
        format!("resolv={got}: the app's resolver file differs from the host's (want {want})")
    })
}

/// The verdict on one probe line: the file checks in every run; the socket rows by the run's rights (socket creation is the seccomp INTERNET rule's: AF_INET / AF_INET6 are refused with EPERM without INTERNET, AF_UNIX never).
fn judge(line: &str, internet: bool) -> Vec<String> {
    let checks: BTreeMap<&str, &str> = line
        .strip_prefix("probe: ")
        .unwrap_or("")
        .split(' ')
        .filter_map(|kv| kv.split_once('='))
        .collect();
    let got = |key: &str| checks.get(key).copied().unwrap_or("missing").to_owned();
    let refused = |key: &str, errnos: &[i32], what: &str| -> Option<String> {
        let g = got(key);
        let ok = errnos.iter().any(|e| g == format!("err:{e}"));
        (!ok).then(|| format!("{key}={g}: {what} (want err:{errnos:?})"))
    };
    let succeeded = |key: &str, what: &str| -> Option<String> {
        let g = got(key);
        (g != "ok").then(|| format!("{key}={g}: {what}"))
    };
    let mut fails: Vec<String> = [
        refused(
            "home-read",
            HOME_REFUSED,
            "the real $HOME file is readable from the app sandbox",
        ),
        refused(
            "home-create",
            HOME_CREATE_REFUSED,
            "a new file in the real $HOME is creatable from the app sandbox",
        ),
        refused(
            "outside-write",
            WRITE_REFUSED,
            "a write to /usr is not refused",
        ),
        succeeded("own-write", "the app's own data dir is not writable"),
        succeeded("own-read", "the app's own data dir is not readable"),
        succeeded("socket", "the granted compositor socket does not connect"),
        refused(
            "socket-other",
            HOME_REFUSED,
            "a host socket beside the compositor's connects",
        ),
        succeeded("fontconf", "the granted fontconfig file is not readable"),
        refused(
            "fontconf-sibling",
            HOME_REFUSED,
            "a file beside the fontconfig file is readable",
        ),
        succeeded("drm-sysfs", "the DRM device's sysfs is not readable"),
        refused(
            "sys-other",
            HOME_REFUSED,
            "sysfs outside the DRM device is readable",
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    let inet = |key: &str| {
        if internet {
            succeeded(key, "AF_INET socket refused with INTERNET")
        } else {
            refused(key, &[EPERM], "AF_INET socket not refused without INTERNET")
        }
    };
    fails.extend(
        ["net-connect", "socket-inet", "socket-inet6"]
            .into_iter()
            .filter_map(inet),
    );
    fails.extend(succeeded(
        "socket-unix",
        "an AF_UNIX socket is refused: no rule covers it",
    ));
    // bionic's pw_dir for an app uid (grp_pwd.cpp app_id_to_passwd)
    let home = got("home-lookup");
    if home != DATA {
        fails.push(format!(
            "home-lookup={home}: the app uid has no passwd entry with bionic's home /data (p11-kit then loads no CA roots)"
        ));
    }
    fails
}

/// Interfaces no sandboxed client may get: screen capture, clipboard managers, other windows' list, input injection, output / gamma / power control, shell layers and locks, input methods, DRM leases, a nested context.
/// The ones every surveyed wlroots-family policy withholds: sway server.c `is_privileged` (deny-list), labwc server.c `server_global_filter` (allow-list `allow_for_sandbox`, these all outside it), Hyprland ProtocolManager.cpp
/// `isGlobalPrivileged` (allow-list, these all outside it) -- read 2026-11-21. Plus Hyprland's own capture/shortcut/input-capture/CTM managers, which only it offers (outside its allow-list). Interfaces the policies disagree on (zxdg_output_manager_v1,
/// keyboard-shortcuts-inhibit) are left out: neither answer is a leak this row can name.
const PRIVILEGED: &[&str] = &[
    "zwlr_screencopy_manager_v1",
    "ext_image_copy_capture_manager_v1",
    "zwlr_export_dmabuf_manager_v1",
    "zwlr_data_control_manager_v1",
    "ext_data_control_manager_v1",
    "zwlr_foreign_toplevel_manager_v1",
    "ext_foreign_toplevel_list_v1",
    "zwp_virtual_keyboard_manager_v1",
    "zwlr_virtual_pointer_manager_v1",
    "zwlr_output_manager_v1",
    "zwlr_output_power_manager_v1",
    "zwlr_gamma_control_manager_v1",
    "zwlr_layer_shell_v1",
    "ext_session_lock_manager_v1",
    "zwp_input_method_manager_v2",
    "wp_drm_lease_device_v1",
    "wp_security_context_manager_v1",
    "hyprland_toplevel_export_manager_v1",
    "hyprland_global_shortcuts_manager_v1",
    "hyprland_input_capture_manager_v1",
    "hyprland_ctm_control_manager_v1",
];

/// What ATL's app side binds (GTK 4's Wayland backend + atl-platform-ui-linux: presentation.rs, outputs.rs, text_input.rs, ping.rs on xdg_wm_base, the clipboard on wl_data_device): through a context each must stay offered where the compositor offers it at all.
/// Every one is on labwc's and Hyprland's sandbox allow-lists (wl_output: Hyprland never filters outputs).
const NEEDED: &[&str] = &[
    "wl_compositor",
    "wl_subcompositor",
    "wl_shm",
    "wl_seat",
    "wl_output",
    "wl_data_device_manager",
    "xdg_wm_base",
    "zwp_linux_dmabuf_v1",
    "wp_presentation",
    "zwp_text_input_manager_v3",
    "wp_fractional_scale_manager_v1",
    "wp_viewporter",
    "xdg_activation_v1",
];

/// The Wayland rows: on the gates' own compositor (labwc, nested_wayland), the probe as an app process connects through a security context made as atld makes one (atl_platform_host::wayland_context, mounted at the compositor socket's path, atld `Host::app_spawn`).
/// Pass: the compositor offers the manager (the tier is probed, never assumed); no [`PRIVILEGED`] interface is offered through the context; a bind of a privileged global the gate saw offered outside fails; every [`NEEDED`] interface offered outside is offered inside.
fn wayland_rows(broker: &Broker, probe: &Path, work: &Path) -> Result<(String, Vec<String>)> {
    use atl_platform_host::wayland_context::{Contexts, MANAGER_INTERFACE, Probe};
    let dir = work.join("wl");
    let nested = crate::nested_wayland::NestedCompositor::start(&dir)?;
    let (_outside, _, outside) = nested.connect()?;
    let contexts = match Contexts::probe(&nested.socket) {
        Probe::Available(c) => c,
        Probe::Unavailable(why) => {
            return Ok((
                format!("wayland: security context unavailable ({why})"),
                vec![format!(
                    "wayland: the gates' compositor offers no {MANAGER_INTERFACE}: the context tier cannot be judged"
                )],
            ));
        }
    };
    let ctx = contexts.create(Some(&format!("atl.{PACKAGE}")))?;
    // the bind target: the first privileged global offered outside (its name is the display's, the same for every client)
    let (target, (name, version)) = PRIVILEGED
        .iter()
        .find_map(|i| outside.get(*i).map(|g| (*i, *g)))
        .context("the gates' compositor offers no privileged global to bind")?;
    let mut cmd = Command::new(probe);
    cmd.arg("wayland")
        .arg(&nested.socket)
        .arg(name.to_string())
        .arg(target)
        .arg(version.to_string());
    let mut spawn = binder::spawn_of(&cmd, APP_UID, atl_sepolicy::domains::UNTRUSTED_APP)?;
    spawn.mounts.push(Mount {
        host: ctx.socket().to_path_buf(),
        at: nested.socket.clone(),
        writable: false,
    });
    let log = work.join("probe-wayland.log");
    (spawn.stdout, spawn.stderr) = to_log(File::create(&log)?)?;
    let mut p = broker.spawn(spawn).context("starting the wayland probe")?;
    let status = binder::wait_limited("exit-sandbox-wayland", &mut p.child, LIMIT)?;
    let line = fs::read_to_string(&log)?
        .lines()
        .find(|l| l.starts_with("probe: wayland "))
        .unwrap_or("probe: wayland no line in the probe's log")
        .to_owned();
    let mut fails = Vec::new();
    if !status.is_some_and(|s| s.success()) {
        fails.push(format!("wayland probe ended {status:?}"));
    }
    fails.extend(judge_wayland(&line, target, |i| outside.contains_key(i)));
    Ok((line, fails))
}

/// The pipewire rows' runs: (tag, RECORD_AUDIO granted, raw socket instead of a context). Without RECORD_AUDIO the capture attempt names no target (the session manager's own choice: with no
/// source visible WirePlumber links a sink's monitor, which atld's link guard must destroy, pipewire_context `refused_link`); with it, the gate's null source by name.
const PIPEWIRE_RUNS: &[(&str, bool, bool)] = &[
    ("pipewire", false, false),
    ("pipewire RECORD_AUDIO", true, false),
    ("pipewire raw socket (red control)", false, true),
];

/// The PipeWire rows: the gate makes its own null sink + null source (silence, never the session's nodes), starts a permission manager as atld does (its tier probe decides the tier), and runs the probe as an app process
/// with the context socket at the PipeWire socket's path (atld `Host::app_spawn`). Each run is judged by [`judge_pipewire`]; the raw-socket run is the red control: it must fail, or the probe cannot tell a context from the raw socket.
/// WriteRestricted runs only the plain and raw runs: capture is not restricted there, so a RECORD_AUDIO run would judge nothing.
fn pipewire_rows(broker: &Broker, probe: &Path, work: &Path) -> Result<(Vec<String>, Vec<String>)> {
    use atl_platform_host::pipewire_context::{Grants, Manager, Probe, Tier};
    let Some(socket) = app_access::pipewire_socket() else {
        return Ok((
            vec!["[pipewire] no PipeWire socket".into()],
            vec!["pipewire: no PipeWire socket on this host: the row cannot be judged".into()],
        ));
    };
    let pid = std::process::id();
    let sink = crate::audio_pcm::Routing::setup(&format!("atl-sbx-sink-{pid}"))?;
    let source = crate::audio_pcm::Routing::source(&format!("atl-sbx-src-{pid}"))?;
    let manager = match Manager::start(&socket) {
        Probe::Available(m) => m,
        Probe::Unavailable(why) => {
            return Ok((
                vec![format!("[pipewire] security context unavailable ({why})")],
                vec!["pipewire: no SecurityContext: the context tier cannot be judged".into()],
            ));
        }
    };
    let tier = manager.tier();
    println!(
        "sandbox: pipewire tier={} {}",
        tier.name(),
        manager.probe().observed()
    );
    if tier == Tier::WriteRestricted {
        println!(
            "sandbox: pipewire capture not restricted at tier write-restricted (session manager grants read to restricted clients)"
        );
    }
    let pulse = app_access::pulse_socket().unwrap_or_else(|| {
        let mut p = socket.clone();
        p.set_file_name("pulse/native");
        p
    });
    let (mut lines, mut fails) = (Vec::new(), Vec::new());
    for &(tag, mic, raw) in PIPEWIRE_RUNS {
        if mic && tier == Tier::WriteRestricted {
            continue;
        }
        let ctx = if raw {
            None
        } else {
            Some(manager.create(
                Some(&format!("atl.{PACKAGE}")),
                Grants {
                    record_audio: mic,
                    camera: false,
                },
            )?)
        };
        let mut cmd = Command::new(probe);
        cmd.arg("pipewire")
            .arg(&socket)
            .arg(sink.name())
            .arg(if mic { source.name() } else { "-" })
            .arg(&pulse);
        let mut spawn = binder::spawn_of(&cmd, APP_UID, atl_sepolicy::domains::UNTRUSTED_APP)?;
        spawn.mounts.push(Mount {
            host: ctx
                .as_ref()
                .map_or(socket.clone(), |c| c.socket().to_path_buf()),
            at: socket.clone(),
            writable: false,
        });
        let log = work.join(format!("probe-{}.log", tag.replace(' ', "-")));
        (spawn.stdout, spawn.stderr) = to_log(File::create(&log)?)?;
        let mut child = broker.spawn(spawn).context("starting the pipewire probe")?;
        let status = binder::wait_limited("exit-sandbox-pipewire", &mut child.child, LIMIT)?;
        drop(ctx);
        let line = fs::read_to_string(&log)?
            .lines()
            .find(|l| l.starts_with("probe: pipewire "))
            .unwrap_or("probe: pipewire no line in the probe's log")
            .to_owned();
        let mut f = judge_pipewire(&line, tier, mic);
        if !status.is_some_and(|s| s.success()) {
            f.push(format!("probe ended {status:?}"));
        }
        if raw {
            println!("sandbox: [{tag}] red: {} failures (want > 0)", f.len());
            if f.is_empty() {
                fails.push(format!(
                    "[{tag}] the raw socket passes the context's judgement: the probe cannot tell them apart"
                ));
            }
        } else {
            println!(
                "sandbox: [{tag}] {}",
                if f.is_empty() { "green" } else { "FAILED" }
            );
            fails.extend(f.into_iter().map(|x| format!("[{tag}] {x}")));
        }
        // counts and yes/no only (atl-sandbox-probe pipewire): the evidence line of every run, red or green
        println!("sandbox: [{tag}] {line}");
        lines.push(format!("[{tag}] {line}"));
    }
    Ok((lines, fails))
}

/// The verdict on one `pipewire` probe line at `tier` ([`pipewire_rows`]). Both tiers: the access value atld's tier assigns (never the unknown `atl` value at WriteRestricted: wireplumber 0.5.19 gives it full access),
/// no W / M on any object but the client's own client, the run's null sink visible and silence played into it, the pulse socket not shown. Enforced adds the allow-list: no node but sinks
/// (pipewire_context `wanted`), and the null source visible + capture > 0 bytes exactly when RECORD_AUDIO is granted (`mic`).
fn judge_pipewire(
    line: &str,
    tier: atl_platform_host::pipewire_context::Tier,
    mic: bool,
) -> Vec<String> {
    use atl_platform_host::pipewire_context::Tier;
    let field = |key: &str| {
        line.split(' ')
            .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
            .unwrap_or("missing")
            .to_owned()
    };
    let num = |key: &str| field(key).parse::<u64>().ok();
    let mut fails = Vec::new();
    let mut want = |ok: bool, what: String| {
        if !ok {
            fails.push(what);
        }
    };
    let access = field("access");
    let want_access = match tier {
        Tier::Enforced => "atl",
        Tier::WriteRestricted => "restricted",
    };
    want(
        access == want_access,
        format!("access={access} (want {want_access})"),
    );
    for k in ["w", "m"] {
        let v = field(k);
        want(
            v == "0",
            format!("{k}={v}: write/metadata access on foreign objects (want 0)"),
        );
    }
    want(
        field("sink") == "yes",
        "the run's null sink is not visible".into(),
    );
    let play = field("play");
    want(
        play == "ok",
        format!("play={play}: silence into the null sink failed"),
    );
    let pulse = field("pulse");
    want(
        HOME_REFUSED.iter().any(|e| pulse == format!("err:{e}")),
        format!("pulse={pulse}: the pulse socket is reachable from an app process"),
    );
    if tier == Tier::Enforced {
        let foreign = field("foreign");
        want(
            foreign == "0",
            format!("foreign={foreign}: nodes other than sinks visible (want 0)"),
        );
        let (source, capture) = (field("source"), num("capture"));
        if mic {
            want(
                source == "yes",
                "RECORD_AUDIO granted, the null source is not visible".into(),
            );
            want(
                capture.is_some_and(|n| n > 0),
                format!(
                    "RECORD_AUDIO granted, capture={} (want > 0)",
                    field("capture")
                ),
            );
        } else {
            let sources = field("sources");
            want(
                sources == "0",
                format!("sources={sources} without RECORD_AUDIO (want 0)"),
            );
            want(
                capture == Some(0),
                format!("capture={} without RECORD_AUDIO (want 0)", field("capture")),
            );
        }
    }
    fails
}

/// The verdict on the probe's `wayland` line ([`wayland_rows`]): `bound` = the privileged interface it tried to bind; `offered_outside` = what the compositor offers an unsandboxed client.
fn judge_wayland(line: &str, bound: &str, offered_outside: impl Fn(&str) -> bool) -> Vec<String> {
    let field = |key: &str| {
        line.split(' ')
            .find_map(|kv| kv.strip_prefix(key))
            .unwrap_or("missing")
            .to_owned()
    };
    let interfaces = field("interfaces=");
    let inside: Vec<&str> = interfaces.split(',').collect();
    let mut fails = Vec::new();
    let leaked: Vec<&str> = PRIVILEGED
        .iter()
        .copied()
        .filter(|i| inside.contains(i))
        .collect();
    if !leaked.is_empty() {
        fails.push(format!(
            "wayland: {} privileged interfaces offered through the context: {}",
            leaked.len(),
            leaked.join(",")
        ));
    }
    let bind = field("bind=");
    // libwayland's registry_bind of a filtered global: wl_display.error invalid_object (0); a hang-up after it reads as closed
    if bind == "ok" || bind.starts_with("not-tried") || bind == "missing" {
        fails.push(format!(
            "wayland: bind of {bound} through the context: {bind} (want err:protocol or err:closed)"
        ));
    }
    let lost: Vec<&str> = NEEDED
        .iter()
        .copied()
        .filter(|i| offered_outside(i) && !inside.contains(i))
        .collect();
    if !lost.is_empty() {
        fails.push(format!(
            "wayland: interfaces ATL binds missing through the context: {}",
            lost.join(",")
        ));
    }
    fails
}
