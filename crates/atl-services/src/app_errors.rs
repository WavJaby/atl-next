// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/am/AppErrors.java, ActivityManagerConstants.java and ProcessList.java
//! AppErrors' crash bookkeeping as plain state, keyed by (process name, uid): the last crash time (mProcessCrashTimes), the crash count of the current 12 h window (mProcessCrashCounts) and the bad processes (mBadProcesses).
//! A crash that follows the last one inside MIN_CRASH_INTERVAL, or reaches PROCESS_CRASH_COUNT_LIMIT inside the window, makes a non-persistent process bad (handleAppCrashLSPB :888-960).
//! A start the user asked for (an activity, a service, a provider: ProcessList.startProcessLocked without FLAG_FROM_BACKGROUND) forgets the crashes and clears badness; a background start (a broadcast,
//! BroadcastQueueImpl :1023) of a bad process is refused (ProcessList :2658-2681); a start from a ProcessRecord (addAppLocked: persistent, instrumentation) does neither.
//! Not modelled: isolated processes (none here), the crash dialog and its persistent crash times (mProcessCrashTimesPersistent feeds the dialog's "repeating" only), ANR_SHOW_BACKGROUND (default 0, so a bad process's crash returns before its time is recorded, :955-960), app standby restriction.

use std::collections::{BTreeMap, BTreeSet};

/// DEFAULT_MIN_CRASH_INTERVAL (ActivityManagerConstants.java:237): a crash this soon after the last one is a quick crash.
pub const MIN_CRASH_INTERVAL: i64 = 2 * 60 * 1000;
/// DEFAULT_PROCESS_CRASH_COUNT_RESET_INTERVAL (:239): the window the crash count covers.
pub const PROCESS_CRASH_COUNT_RESET_INTERVAL: i64 = 12 * 60 * 60 * 1000;
/// DEFAULT_PROCESS_CRASH_COUNT_LIMIT (:240): crashes inside the window that make a process bad.
pub const PROCESS_CRASH_COUNT_LIMIT: u32 = 12;

type Key = (String, u32);

/// Who starts a process, as ProcessList.startProcessLocked reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StartOrigin {
    /// no FLAG_FROM_BACKGROUND (activities, services, providers): crashes forgotten, badness cleared
    User,
    /// FLAG_FROM_BACKGROUND (broadcasts): a bad process is not started
    Background,
    /// addAppLocked's ProcessRecord start (persistent apps, instrumentation): no check
    Record,
}

/// AppErrors' crash state.
#[derive(Default)]
pub struct AppErrors {
    crash_times: BTreeMap<Key, i64>,
    /// (window start, count)
    crash_counts: BTreeMap<Key, (i64, u32)>,
    bad: BTreeSet<Key>,
}

impl AppErrors {
    /// handleAppCrashLSPB for a crash of (process, uid) at `now`: true = the process crashed too much and is now bad (only a non-persistent one becomes bad; the caller removes it, its services
    /// restarted only if incServiceCrashCountLocked said tryAgain). False = an ordinary crash, recorded.
    pub fn crash(&mut self, process: &str, uid: u32, persistent: bool, now: i64) -> bool {
        let key = (process.to_owned(), uid);
        let quick = self
            .crash_times
            .get(&key)
            .is_some_and(|t| now < t + MIN_CRASH_INTERVAL);
        // isProcOverCrashLimitLBp (:1012-1018)
        let over = self.crash_counts.get(&key).is_some_and(|(start, n)| {
            now < start + PROCESS_CRASH_COUNT_RESET_INTERVAL && *n >= PROCESS_CRASH_COUNT_LIMIT
        });
        if (quick || over) && !persistent {
            self.crash_times.remove(&key);
            self.crash_counts.remove(&key);
            self.bad.insert(key);
            return true;
        }
        self.crash_times.insert(key.clone(), now);
        // updateProcessCrashCountLBp (:1001-1010)
        let count = match self.crash_counts.get(&key) {
            Some((start, n)) if start + PROCESS_CRASH_COUNT_RESET_INTERVAL >= now => {
                (*start, n + 1)
            }
            _ => (now, 1),
        };
        self.crash_counts.insert(key, count);
        false
    }

    /// ProcessList.startProcessLocked's check (:2654-2681): false = a background start of a bad process, refused. A user start forgets the crashes (resetProcessCrashTime :403-408) and the badness.
    pub fn may_start(&mut self, process: &str, uid: u32, origin: StartOrigin) -> bool {
        let key = (process.to_owned(), uid);
        match origin {
            StartOrigin::Record => true,
            StartOrigin::Background => !self.bad.contains(&key),
            StartOrigin::User => {
                self.crash_times.remove(&key);
                self.crash_counts.remove(&key);
                self.bad.remove(&key);
                true
            }
        }
    }

    /// isBadProcess
    pub fn is_bad(&self, process: &str, uid: u32) -> bool {
        self.bad.contains(&(process.to_owned(), uid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "com.example.app";
    const UID: u32 = 10_001;

    /// Two crashes 1 min apart (under MIN_CRASH_INTERVAL, 2 min): the second makes the process bad; a background start is then refused.
    #[test]
    fn a_quick_second_crash_makes_the_process_bad() {
        let mut e = AppErrors::default();
        assert!(!e.crash(P, UID, false, 0));
        assert!(!e.is_bad(P, UID));
        assert!(e.crash(P, UID, false, 60_000));
        assert!(e.is_bad(P, UID));
        assert!(!e.may_start(P, UID, StartOrigin::Background));
        assert!(e.may_start(P, UID, StartOrigin::Record));
    }

    /// Crashes 3 min apart are never quick; the 13th inside 12 h finds 12 counted (PROCESS_CRASH_COUNT_LIMIT) and is the one that makes the process bad.
    #[test]
    fn the_crash_count_limit_makes_the_process_bad() {
        let mut e = AppErrors::default();
        let step = 3 * 60 * 1000;
        for i in 0..12 {
            assert!(!e.crash(P, UID, false, i * step), "crash {}", i + 1);
        }
        assert!(e.crash(P, UID, false, 12 * step));
    }

    /// A crash past the 12 h window starts a new count: 12 spaced crashes, then one 12 h + 1 ms after the window began, is ordinary.
    #[test]
    fn the_crash_count_resets_after_its_window() {
        let mut e = AppErrors::default();
        let step = 3 * 60 * 1000;
        for i in 0..12 {
            e.crash(P, UID, false, i * step);
        }
        assert!(!e.crash(P, UID, false, 12 * 60 * 60 * 1000 + 1));
    }

    /// A persistent process is never made bad (:922-925 "for persistent process, we really need to keep it running").
    #[test]
    fn a_persistent_process_is_never_bad() {
        let mut e = AppErrors::default();
        assert!(!e.crash(P, UID, true, 0));
        assert!(!e.crash(P, UID, true, 1));
        assert!(!e.is_bad(P, UID));
    }

    /// A user start clears the badness and the crash time: the next crash is not quick.
    #[test]
    fn a_user_start_clears_bad_and_crash_times() {
        let mut e = AppErrors::default();
        e.crash(P, UID, false, 0);
        e.crash(P, UID, false, 1);
        assert!(e.may_start(P, UID, StartOrigin::User));
        assert!(!e.is_bad(P, UID));
        assert!(e.may_start(P, UID, StartOrigin::Background));
        assert!(!e.crash(P, UID, false, 2));
    }
}
