// SPDX-License-Identifier: AGPL-3.0-or-later
//! When atld ends by itself: the idle clock of `--idle-exit`. In use = the services hold something (control `Use`: a window, a foreground service, an install, an instrumentation run) or a control request is in flight.
//! The main loop asks [`IdleClock::due`] on its poll; `Instant` is CLOCK_MONOTONIC, so a suspended machine does not use up the time.

use std::time::{Duration, Instant};

use atl_data_root::holder::{IdleExit, OPTIMISING};

/// The holder until the services' first report: their boot, `--launch` included, is not over.
const STARTING: &str = "services starting";

pub(crate) struct IdleClock {
    policy: IdleExit,
    /// what the services last reported
    holder: Option<String>,
    /// control requests being answered
    in_flight: u32,
    /// since when nothing is in use
    idle_since: Option<Instant>,
    /// atld's own idle work (idle_dexopt.rs) holds the end back
    hold: bool,
}

/// What `status` tells of the clock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Usage {
    InUse(String),
    /// nothing in use; the time left until the run ends (None: it does not end by itself)
    Idle(Option<Duration>),
}

impl IdleClock {
    pub(crate) fn new(policy: IdleExit) -> Self {
        Self {
            policy,
            holder: Some(STARTING.to_owned()),
            in_flight: 0,
            idle_since: None,
            hold: false,
        }
    }

    pub(crate) fn policy(&self) -> IdleExit {
        self.policy
    }

    pub(crate) fn set_policy(&mut self, policy: IdleExit) {
        self.policy = policy;
    }

    /// The services' report.
    /// True: nothing is in use from now on.
    pub(crate) fn used(&mut self, holder: Option<String>, now: Instant) -> bool {
        self.holder = holder;
        self.settle(now)
    }

    /// A request is in use until [`Self::end_request`]: it closes the race of a start accepted while the last app ends.
    pub(crate) fn begin_request(&mut self, now: Instant) {
        self.in_flight += 1;
        self.settle(now);
    }

    /// True: nothing is in use from now on.
    pub(crate) fn end_request(&mut self, now: Instant) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.settle(now)
    }

    fn settle(&mut self, now: Instant) -> bool {
        let began = self.idle_since.is_none();
        if self.holder.is_none() && self.in_flight == 0 {
            self.idle_since.get_or_insert(now);
            began
        } else {
            self.idle_since = None;
            false
        }
    }

    /// Nothing is in use.
    pub(crate) fn idle(&self) -> bool {
        self.idle_since.is_some()
    }

    /// While `hold`, the run does not end by idle time.
    pub(crate) fn set_hold(&mut self, hold: bool) {
        self.hold = hold;
    }

    /// The policy's idle time is over, held back or not.
    pub(crate) fn expired(&self, now: Instant) -> bool {
        self.left(now).is_some_and(|left| left.is_zero())
    }

    fn left(&self, now: Instant) -> Option<Duration> {
        let since = self.idle_since?;
        match self.policy {
            IdleExit::Now => Some(Duration::ZERO),
            IdleExit::After(limit) => {
                Some(limit.saturating_sub(now.saturating_duration_since(since)))
            }
            IdleExit::Never => None,
        }
    }

    /// The run ends now.
    pub(crate) fn due(&self, now: Instant) -> bool {
        !self.hold && self.expired(now)
    }

    pub(crate) fn usage(&self, now: Instant) -> Usage {
        if self.idle_since.is_none() {
            let holder = self.holder.as_deref().unwrap_or("a control request");
            return Usage::InUse(holder.to_owned());
        }
        if self.hold && self.expired(now) {
            return Usage::InUse(OPTIMISING.to_owned());
        }
        Usage::Idle(self.left(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    /// (policy, what the services reported, requests in flight, time since) -> the run ends
    #[test]
    fn the_run_ends_by_policy_idle_time_and_requests() {
        let two = IdleExit::After(2 * HOUR);
        let window = Some("window of a.b");
        let rows: [(IdleExit, Option<&str>, u32, Duration, bool); 10] = [
            (IdleExit::Now, None, 0, Duration::ZERO, true),
            (IdleExit::Now, window, 0, 3 * HOUR, false),
            (IdleExit::Now, None, 1, 3 * HOUR, false),
            (two, None, 0, Duration::ZERO, false),
            (two, None, 0, 2 * HOUR - Duration::from_secs(1), false),
            (two, None, 0, 2 * HOUR, true),
            (two, window, 0, 3 * HOUR, false),
            (two, None, 1, 3 * HOUR, false),
            (IdleExit::Never, None, 0, 300 * HOUR, false),
            (IdleExit::Never, window, 0, 3 * HOUR, false),
        ];
        for (policy, holder, requests, after, ends) in rows {
            let start = Instant::now();
            let mut clock = IdleClock::new(policy);
            for _ in 0..requests {
                clock.begin_request(start);
            }
            clock.used(holder.map(str::to_owned), start);
            assert_eq!(
                clock.due(start + after),
                ends,
                "{policy} {holder:?} {requests} {after:?}"
            );
        }
    }

    #[test]
    fn nothing_ends_before_the_first_report() {
        let start = Instant::now();
        let clock = IdleClock::new(IdleExit::Now);
        assert!(!clock.due(start + HOUR));
        assert_eq!(clock.usage(start), Usage::InUse(STARTING.to_owned()));
    }

    /// A use, or a request, restarts the clock; a repeated "nothing in use" does not.
    #[test]
    fn the_clock_runs_from_the_end_of_the_last_use() {
        let start = Instant::now();
        let mut clock = IdleClock::new(IdleExit::After(HOUR));
        clock.used(None, start);
        clock.used(None, start + HOUR / 2);
        assert!(clock.due(start + HOUR), "repeated report");
        clock.used(Some("window of a.b".into()), start + HOUR / 2);
        clock.used(None, start + HOUR);
        assert!(!clock.due(start + HOUR * 3 / 2));
        clock.begin_request(start + HOUR * 3 / 2);
        clock.end_request(start + HOUR * 3 / 2);
        assert_eq!(
            clock.usage(start + HOUR * 2),
            Usage::Idle(Some(HOUR / 2)),
            "a request restarts it"
        );
    }

    /// Idle work holds the end past the policy's time, and only that: a new idle period is told once.
    #[test]
    fn a_hold_keeps_an_expired_run_going() {
        let start = Instant::now();
        let mut clock = IdleClock::new(IdleExit::Now);
        assert!(clock.used(None, start));
        assert!(!clock.used(None, start), "idle already");
        clock.set_hold(true);
        assert!(clock.expired(start) && !clock.due(start));
        assert_eq!(
            clock.usage(start),
            Usage::InUse("optimising apps".to_owned())
        );
        clock.set_hold(false);
        assert!(clock.due(start));
    }
}
