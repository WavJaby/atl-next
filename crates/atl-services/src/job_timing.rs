// SPDX-License-Identifier: AGPL-3.0-or-later
//! When a job may run: JobStatus.createFromJobInfo, TimeController, and JobSchedulerService.getRescheduleJobForFailureLocked / getRescheduleJobForPeriodic, at their default constants.
//! All times are boot-clock ms (SystemClock.elapsedRealtime), passed in, so the rules are tested on hand-computed times.

use atl_parcelables::android::app::job::JobInfo;

/// JobInfo.MIN_PERIOD_MILLIS / MIN_FLEX_MILLIS.
const MIN_PERIOD_MS: i64 = 15 * 60 * 1000;
const MIN_FLEX_MS: i64 = 5 * 60 * 1000;
/// JobSchedulerService.MAX_ALLOWED_PERIOD_MS.
const MAX_PERIOD_MS: i64 = 365 * 24 * 60 * 60 * 1000;
/// JobSchedulerService.PERIODIC_JOB_WINDOW_BUFFER.
const PERIOD_BUFFER_MS: i64 = 30 * 60 * 1000;
/// JobInfo.MIN_BACKOFF_MILLIS (both policies' minimum) and MAX_BACKOFF_DELAY_MILLIS.
const MIN_BACKOFF_MS: i64 = 10 * 1000;
const MAX_BACKOFF_MS: i64 = 5 * 60 * 60 * 1000;
/// JobInfo.BACKOFF_POLICY_LINEAR; every other value is exponential.
const BACKOFF_POLICY_LINEAR: i32 = 0;
/// Constants.SYSTEM_STOP_TO_FAILURE_RATIO.
const SYSTEM_STOPS_PER_FAILURE: u32 = 3;

/// One job's run window and failure history (the JobStatus fields of those names).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timing {
    /// Not before this; None: no delay.
    pub earliest: Option<i64>,
    /// The override deadline, or the end of a periodic job's window.
    pub latest: Option<i64>,
    /// A periodic job's window end, kept across back-offs: the next window counts from it.
    original_latest: Option<i64>,
    failures: u32,
    system_stops: u32,
}

fn period_of(info: &JobInfo) -> i64 {
    info.interval_millis.clamp(MIN_PERIOD_MS, MAX_PERIOD_MS)
}

fn flex_of(info: &JobInfo, period: i64) -> i64 {
    info.flex_millis.min(period).max(MIN_FLEX_MS)
}

fn window(earliest: i64, latest: i64) -> Timing {
    Timing {
        earliest: Some(earliest),
        latest: Some(latest),
        original_latest: Some(latest),
        ..Timing::default()
    }
}

impl Timing {
    /// A job scheduled at `now` (createFromJobInfo): a periodic one runs in the last `flex` of its first period.
    pub fn scheduled(info: &JobInfo, now: i64) -> Timing {
        if info.is_periodic {
            let period = period_of(info);
            let latest = now.saturating_add(period);
            return window(latest - flex_of(info, period), latest);
        }
        let after = |set: bool, ms: i64| set.then(|| now.saturating_add(ms.max(0)));
        Timing {
            earliest: after(info.has_early_constraint, info.min_latency_millis),
            latest: after(info.has_late_constraint, info.max_execution_delay_millis),
            ..Timing::default()
        }
    }

    /// A stored window.
    pub fn restored(earliest: Option<i64>, latest: Option<i64>) -> Timing {
        Timing {
            earliest,
            latest,
            original_latest: latest,
            ..Timing::default()
        }
    }

    /// TimeController's CONSTRAINT_TIMING_DELAY.
    pub fn delay_over(&self, now: i64) -> bool {
        self.earliest.is_none_or(|t| now >= t)
    }

    /// CONSTRAINT_DEADLINE as JobStatus.isReady uses it: it overrides the other constraints, except for a periodic job.
    pub fn deadline_passed(&self, info: &JobInfo, now: i64) -> bool {
        !info.is_periodic && self.latest.is_some_and(|t| now >= t)
    }

    /// The next time after `now` at which readiness can change by time alone.
    pub fn next_wake(&self, info: &JobInfo, now: i64) -> Option<i64> {
        let deadline = self.latest.filter(|_| !info.is_periodic);
        [self.earliest, deadline]
            .into_iter()
            .flatten()
            .filter(|&t| t > now)
            .min()
    }

    /// After a run ended wanting a reschedule (getRescheduleJobForFailureLocked): the app's own reschedule counts a failure, a system stop a third of one. The override deadline is dropped.
    pub fn failed(&self, info: &JobInfo, by_system: bool, now: i64) -> Timing {
        let failures = self.failures.saturating_add(u32::from(!by_system));
        let system_stops = self.system_stops.saturating_add(u32::from(by_system));
        let attempts = failures.saturating_add(system_stops / SYSTEM_STOPS_PER_FAILURE);
        let earliest = (attempts > 0).then(|| {
            let backoff = info.initial_backoff_millis.max(MIN_BACKOFF_MS);
            let delay = if info.backoff_policy == BACKOFF_POLICY_LINEAR {
                backoff.saturating_mul(i64::from(attempts))
            } else {
                // MAX_BACKOFF_MS < 2^25, so 25 doublings are already past the cap
                backoff.saturating_mul(1 << (attempts - 1).min(25))
            };
            now.saturating_add(delay.min(MAX_BACKOFF_MS))
        });
        Timing {
            earliest,
            latest: None,
            original_latest: self.original_latest,
            failures,
            system_stops,
        }
    }

    /// The window after a periodic job's successful run, which ended at `now` (getRescheduleJobForPeriodic).
    pub fn next_period(&self, info: &JobInfo, now: i64) -> Timing {
        let period = period_of(info);
        let flex = flex_of(info, period);
        let last = self.original_latest.unwrap_or(now);
        let diff = (now - last).abs();
        let mut buffer = 0;
        let latest = if now > last {
            // ran past its window: counts for the current one; a custom-flex job that ran too close to the next skips that one too
            let mut skipped = diff / period + 1;
            if period != flex && period - flex - (diff % period) <= flex / 6 {
                skipped += 1;
            }
            last + period * skipped
        } else {
            if diff < PERIOD_BUFFER_MS && diff < period / 6 {
                buffer = PERIOD_BUFFER_MS.min(period / 6 - diff);
            }
            last + period
        };
        window(latest - flex.min(period - buffer), latest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60 * 1000;

    fn delayed(latency: i64, deadline: Option<i64>) -> JobInfo {
        JobInfo {
            has_early_constraint: true,
            min_latency_millis: latency,
            has_late_constraint: deadline.is_some(),
            max_execution_delay_millis: deadline.unwrap_or(0),
            ..Default::default()
        }
    }

    #[test]
    fn latency_and_deadline_count_from_scheduling() {
        let info = delayed(5_000, Some(20_000));
        let t = Timing::scheduled(&info, 1_000);
        assert!(!t.delay_over(5_999));
        assert!(t.delay_over(6_000));
        assert!(!t.deadline_passed(&info, 20_999));
        assert!(t.deadline_passed(&info, 21_000));
        assert_eq!(t.next_wake(&info, 1_000), Some(6_000));
        assert_eq!(t.next_wake(&info, 6_000), Some(21_000));
        assert_eq!(t.next_wake(&info, 21_000), None);
    }

    /// 30 s initial: exponential 30, 60, 120 s; linear 30, 60, 90 s. Under the 10 s minimum it is 10 s.
    #[test]
    fn app_reschedule_backs_off() {
        let mut info = JobInfo {
            initial_backoff_millis: 30_000,
            backoff_policy: 1,
            ..Default::default()
        };
        let a = Timing::default().failed(&info, false, 0);
        let b = a.failed(&info, false, 0);
        let c = b.failed(&info, false, 0);
        assert_eq!(
            [a.earliest, b.earliest, c.earliest],
            [Some(30_000), Some(60_000), Some(120_000)]
        );
        info.backoff_policy = 0;
        assert_eq!(c.failed(&info, false, 0).earliest, Some(120_000));
        assert_eq!(b.failed(&info, false, 0).earliest, Some(90_000));
        info.initial_backoff_millis = 1;
        let first = Timing::default().failed(&info, false, 500);
        assert_eq!(first.earliest, Some(10_500));
    }

    /// Two system stops cost nothing; the third counts as one failure.
    #[test]
    fn system_stops_back_off_slowly() {
        let info = JobInfo {
            initial_backoff_millis: 30_000,
            backoff_policy: 1,
            ..Default::default()
        };
        let two = Timing::default()
            .failed(&info, true, 0)
            .failed(&info, true, 0);
        assert_eq!(two.earliest, None);
        assert_eq!(two.failed(&info, true, 0).earliest, Some(30_000));
    }

    /// Period 60 min, flex 10 min, scheduled at 0: window [50, 60]. A run ending at 52 (8 min before the end, under period/6 = 10) opens the next at [110, 120]: the 2 min buffer does not
    /// shorten a 10 min flex. A run ending at 75 counts for the window it is in: [110, 120].
    #[test]
    fn periodic_windows() {
        let info = JobInfo {
            is_periodic: true,
            interval_millis: 60 * MIN,
            flex_millis: 10 * MIN,
            ..Default::default()
        };
        let t = Timing::scheduled(&info, 0);
        assert_eq!((t.earliest, t.latest), (Some(50 * MIN), Some(60 * MIN)));
        assert!(!t.deadline_passed(&info, 61 * MIN));
        let next = t.next_period(&info, 52 * MIN);
        assert_eq!(
            (next.earliest, next.latest),
            (Some(110 * MIN), Some(120 * MIN))
        );
        let late = t.next_period(&info, 75 * MIN);
        assert_eq!(
            (late.earliest, late.latest),
            (Some(110 * MIN), Some(120 * MIN))
        );
    }
}
