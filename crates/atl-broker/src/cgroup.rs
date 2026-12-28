// SPDX-License-Identifier: AGPL-3.0-or-later
//! An app process's cgroup leaf (AOSP libprocessgroup: `createProcessGroup` per app process, `killProcessGroup` through `cgroup.kill` where the kernel has it, processgroup.cpp):
//! a cgroup v2 dir below the one the caller names (atld's delegated subtree, atl_platform_host cgroup_scope), which the child joins itself before anything else ([`atl_specialize::FdRole::Cgroup`]), and a web process it asks for joins too (atl-sandbox `--join-cgroup`).
//! Zygote children share the zygote's pid namespace, so the leaf, not a namespace, is what ends everything an app started.
//! Needs that dir writable by the broker's uid: a delegated subtree (systemd `Delegate=yes` on atld's unit; a `systemd-run --user --scope` scope is delegated). No controller is enabled here.

use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::control::ProcessGroup;
use crate::other;

/// Leaves made by this process so far: their names' sequence number.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// One app process's leaf; its dir is removed on drop once nothing is left in it.
#[derive(Debug)]
pub struct AppGroup {
    dir: PathBuf,
}

impl AppGroup {
    /// Makes a new leaf below `parent`.
    pub(crate) fn new(parent: &Path) -> io::Result<Self> {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("atl-app-{}-{n}", std::process::id()));
        fs::create_dir(&dir).map_err(|e| {
            other(format!(
                "app cgroup {}: {e} (its parent must be delegated to the broker's user: systemd Delegate=yes)",
                dir.display()
            ))
        })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The leaf's CPU weight by the group's nice (`cpu.weight.nice`, present only where `cpu` is on in the parent).
    /// A background leaf weighs 9 times less than a front one (kernel sched_prio_to_weight 1024 / 110); measured in docs cpu-priority D3.
    pub fn set_group(&self, group: ProcessGroup) -> io::Result<()> {
        let nice = match group {
            ProcessGroup::Default => "0",
            ProcessGroup::Background => "10",
        };
        fs::write(self.dir.join("cpu.weight.nice"), nice)
    }

    /// `cgroup.procs` opened for writing: what a process joins by (the move is checked against this opener's credentials).
    pub(crate) fn procs(&self) -> io::Result<OwnedFd> {
        Ok(fs::OpenOptions::new()
            .write(true)
            .open(self.dir.join("cgroup.procs"))?
            .into())
    }

    /// SIGKILL to every process in the leaf (`cgroup.kill`, kernel 5.14+), the ones that joined after a kill began included.
    pub fn kill(&self) -> io::Result<()> {
        fs::write(self.dir.join("cgroup.kill"), "1")
    }

    /// Whether any process is left in it (`cgroup.events` `populated`).
    pub fn populated(&self) -> io::Result<bool> {
        let events = fs::read_to_string(self.dir.join("cgroup.events"))?;
        Ok(is_populated(&events))
    }

    /// libprocessgroup `KillProcessGroup` (processgroup.cpp): `cgroup.kill`, a wait for `populated 0` (poll on `cgroup.events`), then the leaf removed; again while the removal is EBUSY (a fork that
    /// joined late), all within [`END_LIMIT`]. A leaf left behind keeps its parent from being removed: the unit or scope atld runs in could not be released. An ended leaf is left as it is.
    pub fn end(&self) -> io::Result<()> {
        let until = Instant::now() + END_LIMIT;
        let events = match fs::File::open(self.dir.join("cgroup.events")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            r => r?,
        };
        let populated = || -> io::Result<bool> {
            let mut buf = [0u8; 256];
            let n = events.read_at(&mut buf, 0)?;
            Ok(is_populated(&String::from_utf8_lossy(&buf[..n])))
        };
        loop {
            self.kill()?;
            while populated()? {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let ts = Timespec::try_from(left).map_err(|_| other("limit out of range"))?;
                // cgroup.events notifies a change as POLLPRI (cgroup-v2.rst)
                poll(&mut [PollFd::new(&events, PollFlags::PRI)], Some(&ts))?;
            }
            match fs::remove_dir(&self.dir) {
                Err(e) if e.raw_os_error() == Some(EBUSY) && Instant::now() < until => {}
                r => return r,
            }
        }
    }
}

/// libprocessgroup's kill bound (processgroup.cpp `KillProcessGroup`): 2200 ms, from its former 40 kill and 400 removal retries at 5 ms.
pub const END_LIMIT: Duration = Duration::from_millis(2200);

/// errno EBUSY (asm-generic/errno-base.h): rmdir of a cgroup that still has processes.
const EBUSY: i32 = 16;

/// `cgroup.events` text says processes are left.
fn is_populated(events: &str) -> bool {
    events.lines().any(|l| l == "populated 1")
}

impl Drop for AppGroup {
    fn drop(&mut self) {
        // a populated leaf refuses (EBUSY) and stays: its processes outlive this handle only when nobody killed them
        let _ = fs::remove_dir(&self.dir);
    }
}
