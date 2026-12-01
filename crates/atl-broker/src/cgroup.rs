// SPDX-License-Identifier: MIT
//! An app process's cgroup leaf (AOSP libprocessgroup: `createProcessGroup` per app process, `killProcessGroup` through `cgroup.kill` where the kernel has it, processgroup.cpp):
//! a cgroup v2 dir below the broker's own, which the child joins itself before anything else ([`atl_specialize::FdRole::Cgroup`]), and a web process it asks for joins too (atl-sandbox-join `--cgroup`).
//! Zygote children share the zygote's pid namespace, so the leaf, not a namespace, is what ends everything an app started.
//! Needs the broker's cgroup writable by its uid: a delegated subtree (systemd `Delegate=yes` on atld's unit; a `systemd-run --user --scope` scope is delegated). No controller is enabled here,
//! so the broker's own cgroup may keep its processes (cgroup v2's no-internal-process rule binds only with controllers in `cgroup.subtree_control`).

use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::other;

/// The cgroup v2 mount.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Leaves made by this process so far: their names' sequence number.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// One app process's leaf; its dir is removed on drop once nothing is left in it.
#[derive(Debug)]
pub struct AppGroup {
    dir: PathBuf,
}

/// This process's cgroup v2 dir: the `0::` line of `/proc/self/cgroup`, under the mount.
fn own_dir() -> io::Result<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup")?;
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| other("/proc/self/cgroup: no cgroup v2 line"))?;
    Ok(Path::new(CGROUP_ROOT).join(path.trim_start_matches('/')))
}

impl AppGroup {
    /// Makes a new leaf below the broker's cgroup.
    pub(crate) fn new() -> io::Result<Self> {
        let parent = own_dir()?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("atl-app-{}-{n}", std::process::id()));
        fs::create_dir(&dir).map_err(|e| {
            other(format!(
                "app cgroup {}: {e} (the broker's cgroup must be delegated to its user: systemd Delegate=yes)",
                dir.display()
            ))
        })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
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
        Ok(events.lines().any(|l| l == "populated 1"))
    }
}

impl Drop for AppGroup {
    fn drop(&mut self) {
        // a populated leaf refuses (EBUSY) and stays: its processes outlive this handle only when nobody killed them
        let _ = fs::remove_dir(&self.dir);
    }
}
