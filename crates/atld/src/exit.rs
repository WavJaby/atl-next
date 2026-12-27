// SPDX-License-Identifier: AGPL-3.0-or-later
//! When atld ends by itself: the idle clock of `--idle-exit`. In use = the services hold something (control `Use`: a window, a foreground service, an install, an instrumentation run) or a control request is in flight.
//! The main loop asks [`IdleClock::due`] on its poll; `Instant` is CLOCK_MONOTONIC, so a suspended machine does not use up the time.

use std::time::{Duration, Instant};

use atl_data_root::holder::IdleExit;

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
        }
    }

    pub(crate) fn policy(&self) -> IdleExit {
        self.policy
    }

    pub(crate) fn set_policy(&mut self, policy: IdleExit) {
        self.policy = policy;
    }

    /// The services' report.
    pub(crate) fn used(&mut self, holder: Option<String>, now: Instant) {
        self.holder = holder;
        self.settle(now);
    }

    /// A request is in use until [`Self::end_request`]: it closes the race of a start accepted while the last app ends.
    pub(crate) fn begin_request(&mut self, now: Instant) {
        self.in_flight += 1;
        self.settle(now);
    }

    pub(crate) fn end_request(&mut self, now: Instant) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.settle(now);
    }

    fn settle(&mut self, now: Instant) {
        if self.holder.is_none() && self.in_flight == 0 {
            self.idle_since.get_or_insert(now);
        } else {
            self.idle_since = None;
        }
    }

    /// The run ends now.
    pub(crate) fn due(&self, now: Instant) -> bool {
        match self.usage(now) {
            Usage::Idle(Some(left)) => left.is_zero(),
            _ => false,
        }
    }

    pub(crate) fn usage(&self, now: Instant) -> Usage {
        let Some(since) = self.idle_since else {
            let holder = self.holder.as_deref().unwrap_or("a control request");
            return Usage::InUse(holder.to_owned());
        };
        Usage::Idle(match self.policy {
            IdleExit::Now => Some(Duration::ZERO),
            IdleExit::After(limit) => {
                Some(limit.saturating_sub(now.saturating_duration_since(since)))
            }
            IdleExit::Never => None,
        })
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
}
