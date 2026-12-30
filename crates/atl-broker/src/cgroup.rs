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

/// `cpuset.cpus` of a Default leaf: the parent's set. A real "\n": `fs::write("")` makes no write, so the kernel never clears the set.
const PARENT_CORES: &str = "\n";

/// What a leaf takes from its parent's controllers (atld's subtree, `cgroup_scope::enable_cpu`); each field is set where its controller is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeafLimits {
    /// `cpu` is delegated: `cpu.weight.nice` is written.
    pub weights: bool,
    /// `cpuset` is delegated: a Background leaf gets this list (kernel list format, `12-15`); a Default leaf gets the parent's set.
    pub background_cores: Option<String>,
}

impl LeafLimits {
    /// Neither controller is on: no leaf takes anything.
    pub fn is_off(&self) -> bool {
        !self.weights && self.background_cores.is_none()
    }
}

/// One app process's leaf; its dir is removed on drop once nothing is left in it.
#[derive(Debug)]
pub struct AppGroup {
    dir: PathBuf,
    limits: LeafLimits,
}

impl AppGroup {
    /// Makes a new leaf below `parent`.
    pub(crate) fn new(parent: &Path, limits: LeafLimits) -> io::Result<Self> {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("atl-app-{}-{n}", std::process::id()));
        fs::create_dir(&dir).map_err(|e| {
            other(format!(
                "app cgroup {}: {e} (its parent must be delegated to the broker's user: systemd Delegate=yes)",
                dir.display()
            ))
        })?;
        Ok(Self { dir, limits })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The leaf's CPU weight by the group's nice (`cpu.weight.nice`, where `cpu` is on) and its cores (`cpuset.cpus`, where `cpuset` is on).
    /// A background leaf weighs 9 times less than a front one (kernel sched_prio_to_weight 1024 / 110); measured in docs cpu-priority D3.
    /// Both writes are attempted: a failed one does not skip the other, and the first error is returned.
    pub fn set_group(&self, group: ProcessGroup) -> io::Result<()> {
        let weight = if self.limits.weights {
            let nice = match group {
                ProcessGroup::Default => "0",
                ProcessGroup::Background => "10",
            };
            fs::write(self.dir.join("cpu.weight.nice"), nice)
        } else {
            Ok(())
        };
        let cores = match (&self.limits.background_cores, group) {
            (None, _) => Ok(()),
            (Some(list), ProcessGroup::Background) => fs::write(self.dir.join("cpuset.cpus"), list),
            (Some(_), ProcessGroup::Default) => {
                fs::write(self.dir.join("cpuset.cpus"), PARENT_CORES)
            }
        };
        weight.and(cores)
    }

    /// `cgroup.procs` opened for writing: what a process joins by (the move is checked against this opener's credentials).
    pub(crate) fn procs(&self) -> io::Result<OwnedFd> {
        Ok(fs::OpenOptions::new()
            .write(true)
            .open(self.dir.join("cgroup.procs"))?
            .into())
    }

    /// SIGKILL to every process in the leaf (`cgroup.kill`, kernel 5.14+), the ones that joined after a kill began included.
    /// The leaf goes to the Default group first (lmkd reaper.cpp set_process_group_and_prio, CPUSET_SP_FOREGROUND + SCHED_SP_FOREGROUND): each thread needs CPU time to exit, and on busy background
    /// cores a killed game waited up to 37 s for it, its death unreported. A leaf that cannot be moved is killed all the same.
    pub fn kill(&self) -> io::Result<()> {
        let _ = self.set_group(ProcessGroup::Default);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A parent dir of plain files standing for a cgroup; the leaves' files are plain files too. Removed on drop.
    struct Parent(PathBuf);

    impl Drop for Parent {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parent(tag: &str) -> Parent {
        let dir = std::env::temp_dir().join(format!("atl-leaf-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).expect("parent");
        Parent(dir)
    }

    fn leaf(parent: &Parent, limits: LeafLimits) -> AppGroup {
        AppGroup::new(&parent.0, limits).expect("leaf")
    }

    fn file(group: &AppGroup, name: &str) -> String {
        fs::read_to_string(group.dir().join(name)).expect(name)
    }

    fn both(cores: &str) -> LeafLimits {
        LeafLimits {
            weights: true,
            background_cores: Some(cores.to_owned()),
        }
    }

    /// A Background leaf takes the short list and the background weight.
    #[test]
    fn background_leaf_takes_the_short_list() {
        let p = parent("bg");
        let g = leaf(&p, both("12-15"));
        g.set_group(ProcessGroup::Background).expect("set");
        assert_eq!(file(&g, "cpuset.cpus"), "12-15");
        assert_eq!(file(&g, "cpu.weight.nice"), "10");
    }

    /// A Default leaf gets the parent's set: a real "\n" over the list an earlier Background set. A bare `fs::write("")` would leave "12-15" (no write), so this is the trap.
    #[test]
    fn default_leaf_gets_the_newline() {
        let p = parent("def");
        let g = leaf(&p, both("12-15"));
        g.set_group(ProcessGroup::Background).expect("background");
        g.set_group(ProcessGroup::Default).expect("default");
        assert_eq!(file(&g, "cpuset.cpus"), "\n");
        assert_eq!(file(&g, "cpu.weight.nice"), "0");
    }

    /// A killed leaf leaves the background cores and weight; a failed move does not stop the kill.
    #[test]
    fn a_kill_lifts_the_leaf_out_of_the_background() {
        let p = parent("kill");
        let g = leaf(&p, both("12-15"));
        g.set_group(ProcessGroup::Background).expect("background");
        g.kill().expect("kill");
        assert_eq!(file(&g, "cpuset.cpus"), "\n");
        assert_eq!(file(&g, "cpu.weight.nice"), "0");
        assert_eq!(file(&g, "cgroup.kill"), "1");

        let g = leaf(&p, both("12-15"));
        // a directory where the weight file goes: the write fails
        fs::create_dir(g.dir().join("cpu.weight.nice")).expect("blocker");
        g.kill().expect("kill");
        assert_eq!(file(&g, "cgroup.kill"), "1");
    }

    /// No `cpuset`: weights only, no cpuset file written.
    #[test]
    fn without_cpuset_the_weights_only() {
        let p = parent("nocpuset");
        let g = leaf(
            &p,
            LeafLimits {
                weights: true,
                background_cores: None,
            },
        );
        g.set_group(ProcessGroup::Background).expect("set");
        assert_eq!(file(&g, "cpu.weight.nice"), "10");
        assert!(!g.dir().join("cpuset.cpus").exists());
    }

    /// No `cpu`: the cores only, no weight written.
    #[test]
    fn without_cpu_the_cores_only() {
        let p = parent("nocpu");
        let g = leaf(
            &p,
            LeafLimits {
                weights: false,
                background_cores: Some("3".into()),
            },
        );
        g.set_group(ProcessGroup::Background).expect("set");
        assert_eq!(file(&g, "cpuset.cpus"), "3");
        assert!(!g.dir().join("cpu.weight.nice").exists());
    }

    /// A failed weight write does not skip the cores; the error is returned.
    #[test]
    fn a_failed_weight_does_not_skip_the_cores() {
        let p = parent("weightfail");
        let g = leaf(&p, both("12-15"));
        // a directory where the weight file goes: the write fails
        fs::create_dir(g.dir().join("cpu.weight.nice")).expect("blocker");
        assert!(g.set_group(ProcessGroup::Background).is_err());
        assert_eq!(file(&g, "cpuset.cpus"), "12-15");
    }
}
