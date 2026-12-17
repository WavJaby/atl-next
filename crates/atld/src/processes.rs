// SPDX-License-Identifier: AGPL-3.0-or-later
//! The live app processes atld started for the services, one record each, by host pid: the pid the services know (binderd tags them with it), as ProcessList's `mPidsSelfLocked` keys its records by pid.
//! A kill and a program-pid request are for these only. `kill`: the services' kill went out (marked under the same lock as the signal), the process is dying and not left running at the end of the run. `ended`: the zygote reported its exit, the record goes.
//! `wait_gone`: an update of a package waits until every one of its processes ended. A kill only signals, so a killed process still counts as alive.

use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A started process not yet ended: its package, whether the services' kill went out, and what atld holds for it.
struct Live<T> {
    package: String,
    killed: bool,
    record: T,
}

/// The started processes not yet ended, by host pid.
pub struct Processes<T> {
    live: Mutex<BTreeMap<i32, Live<T>>>,
    /// notified at each end, for `wait_gone`
    ended: Condvar,
}

impl<T> Default for Processes<T> {
    fn default() -> Self {
        Self {
            live: Mutex::new(BTreeMap::new()),
            ended: Condvar::new(),
        }
    }
}

impl<T> Processes<T> {
    /// Starts a process for the services of `package` with `start` (its host pid and record) and keeps it until its end. The registry stays locked while `start` runs:
    /// the end of a process that dies at once ([`Processes::ended`]) waits for its record.
    pub fn start<E>(
        &self,
        package: &str,
        start: impl FnOnce() -> Result<(i32, T), E>,
    ) -> Result<i32, E> {
        let mut live = self.lock();
        let (pid, record) = start()?;
        live.insert(
            pid,
            Live {
                package: package.to_owned(),
                killed: false,
                record,
            },
        );
        Ok(pid)
    }

    /// `f` on the record of `pid` while the services may still query or kill it (started, its kill not gone out yet); None otherwise.
    pub fn controlled<R>(&self, pid: i32, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.lock()
            .get(&pid)
            .filter(|l| !l.killed)
            .map(|l| f(&l.record))
    }

    /// The services' kill: `send` on the record of `pid` while the services may still kill it (started, not killed yet); None otherwise.
    /// `Ok` marks it killed under the same lock. Do not split send and mark: in a gap, teardown's `each` logs the sent kill as `left at the end`. `controlled` holds the lock, so it cannot mark either (deadlock).
    pub fn kill<E>(
        &self,
        pid: i32,
        send: impl FnOnce(&T) -> Result<(), E>,
    ) -> Option<Result<(), E>> {
        let mut live = self.lock();
        let l = live.get_mut(&pid).filter(|l| !l.killed)?;
        let sent = send(&l.record);
        if sent.is_ok() {
            l.killed = true;
        }
        Some(sent)
    }

    /// The process whose record matches `is` ended: its host pid, whether the services' kill went out, and the record, removed.
    pub fn ended(&self, is: impl Fn(&T) -> bool) -> Option<(i32, bool, T)> {
        let mut live = self.lock();
        let pid = *live.iter().find(|(_, l)| is(&l.record))?.0;
        let gone = live.remove(&pid).map(|l| (pid, l.killed, l.record));
        self.ended.notify_all();
        gone
    }

    /// `f` on each record not ended yet: its host pid, whether the services' kill went out (dying, not left running), the record.
    pub fn each(&self, mut f: impl FnMut(i32, bool, &T)) {
        for (pid, l) in self.lock().iter() {
            f(*pid, l.killed, &l.record);
        }
    }

    /// Returns once every process of `package` ended. Killed counts as alive. After `limit`: error naming the pids still there.
    pub fn wait_gone(&self, package: &str, limit: Duration) -> Result<()> {
        let deadline = Instant::now() + limit;
        let mut live = self.lock();
        loop {
            let pids: Vec<i32> = live
                .iter()
                .filter(|(_, l)| l.package == package)
                .map(|(pid, _)| *pid)
                .collect();
            if pids.is_empty() {
                return Ok(());
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                bail!("{package}: process {pids:?} not reaped within {limit:?}");
            };
            live = self
                .ended
                .wait_timeout(live, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<i32, Live<T>>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::Processes;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// A record whose zygote pid is `z`, started as host pid `pid` for `package`.
    fn start(p: &Processes<i32>, pid: i32, z: i32, package: &str) {
        p.start(package, || Ok::<_, ()>((pid, z))).expect("started");
    }

    #[test]
    fn a_started_process_may_be_killed_once() {
        let processes = Processes::default();
        start(&processes, 41, 2, "com.a");
        assert_eq!(
            processes.controlled(41, |z| *z),
            Some(2),
            "a started process is controlled"
        );
        assert!(
            processes.kill(42, |_| Ok::<(), ()>(())).is_none(),
            "a pid the services did not start may not be killed"
        );
        assert_eq!(processes.kill(41, |_| Ok::<(), ()>(())), Some(Ok(())));
        assert!(
            processes.kill(41, |_| Ok::<(), ()>(())).is_none(),
            "a killed process may not be killed again"
        );
        assert!(processes.controlled(41, |_| ()).is_none());
        let mut seen = Vec::new();
        processes.each(|pid, killed, _| seen.push((pid, killed)));
        assert_eq!(seen, [(41, true)], "a sent kill is marked at once");
    }

    /// A kill that does not go out is no kill: the process stays live, and teardown reports it.
    #[test]
    fn a_failed_kill_is_no_kill() {
        let processes = Processes::default();
        start(&processes, 41, 2, "com.a");
        assert_eq!(
            processes.kill(41, |_| Err::<(), _>("EPERM")),
            Some(Err("EPERM"))
        );
        let mut seen = Vec::new();
        processes.each(|pid, killed, _| seen.push((pid, killed)));
        assert_eq!(seen, [(41, false)]);
        assert!(processes.controlled(41, |_| ()).is_some());
    }

    /// The zygote reports by its own pid: the record is found by it, the host pid comes back.
    #[test]
    fn an_end_finds_its_record_by_the_zygote_pid() {
        let processes = Processes::default();
        start(&processes, 41, 2, "com.a");
        start(&processes, 43, 3, "com.a");
        assert_eq!(processes.ended(|z| *z == 3), Some((43, false, 3)));
        assert!(processes.ended(|z| *z == 3).is_none(), "ended once");
        assert!(processes.controlled(41, |_| ()).is_some());
    }

    /// An update waits for the end, not for the kill. The reaper sets its flag before the end, so a return before it shows as the flag not set.
    #[test]
    fn wait_gone_returns_after_the_end_not_after_the_kill() {
        let processes = Arc::new(Processes::default());
        start(&processes, 41, 2, "com.a");
        processes
            .kill(41, |_| Ok::<(), ()>(()))
            .expect("controlled")
            .expect("sent");
        let reaped = Arc::new(AtomicBool::new(false));
        let reaper = {
            let (processes, reaped) = (Arc::clone(&processes), Arc::clone(&reaped));
            std::thread::spawn(move || {
                // killed, not gone: the waiter has to stay until here
                std::thread::sleep(Duration::from_millis(100));
                reaped.store(true, Ordering::SeqCst);
                processes.ended(|z| *z == 2);
            })
        };
        processes
            .wait_gone("com.a", Duration::from_secs(10))
            .expect("the end comes within the limit");
        assert!(
            reaped.load(Ordering::SeqCst),
            "wait_gone returned before the end: a killed process counted as gone"
        );
        reaper.join().expect("the reaper");
    }

    #[test]
    fn wait_gone_times_out_naming_the_pid() {
        let processes = Processes::default();
        start(&processes, 42, 2, "com.a");
        let err = processes
            .wait_gone("com.a", Duration::from_millis(20))
            .expect_err("pid 42 is not reaped");
        assert!(
            err.to_string().contains("42"),
            "the error names the pid: {err}"
        );
    }

    #[test]
    fn wait_gone_ignores_other_packages() {
        let processes = Processes::default();
        start(&processes, 41, 2, "com.b");
        processes
            .wait_gone("com.a", Duration::from_millis(20))
            .expect("no process of com.a is alive");
    }
}
