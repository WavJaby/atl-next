// SPDX-License-Identifier: AGPL-3.0-or-later
//! The activity usage history apps read back: which lifecycle changes become usage events ([`Tracker`]) and the log they are queried from ([`UsageLog`]). Pure, no binder.
//! AOSP references (android-16.0.0_r1): services/core/java/com/android/server/wm/ActivityRecord.java :5668-5712 (setState), am/ActivityManagerService.java :2976-2986 (updateActivityUsageStats),
//! services/usage/java/com/android/server/usage/UsageStatsService.java :1139-1290 (reportEvent), UserUsageStatsService.java :302-372 and :440-720, core/java/android/app/usage/UsageStats.java :479-640.
//! Kept in memory for the atld run (AOSP writes daily to yearly files): the history starts with atld, and every interval type answers that one interval.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use crate::activity_stack::Phase;

/// UsageEvents.Event.ACTIVITY_RESUMED (:121).
pub const ACTIVITY_RESUMED: i32 = 1;
/// UsageEvents.Event.ACTIVITY_PAUSED (:138).
pub const ACTIVITY_PAUSED: i32 = 2;
/// UsageEvents.Event.ACTIVITY_STOPPED (:284).
pub const ACTIVITY_STOPPED: i32 = 23;
/// UsageEvents.Event.MAX_EVENT_TYPE (:356).
const MAX_EVENT_TYPE: i32 = 31;
/// UsageStatsManager.INTERVAL_BEST (:109), the last interval type after DAILY 0 .. YEARLY 3.
const INTERVAL_BEST: i32 = 4;

/// Wall clock in ms since the epoch (System.currentTimeMillis), the clock of every time here.
pub fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// An activity class of a package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Component {
    pub package: String,
    pub class: String,
}

/// One usage event (UsageEvents.Event, the fields an activity event has).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: i32,
    pub activity: Component,
    /// Tells apart two records of one class.
    pub instance: i32,
    /// The root activity of the Task.
    pub task_root: Component,
    pub time: i64,
}

/// One activity record as the lifecycle machine holds it now, for [`Tracker::observe`].
pub struct Observed<'a, K> {
    pub token: &'a K,
    pub phase: Phase,
    /// (package, class) of the record and of its Task's root.
    pub activity: (&'a str, &'a str),
    pub task_root: (&'a str, &'a str),
}

struct Seen<K> {
    token: K,
    phase: Phase,
    activity: Component,
    task_root: Component,
    instance: i32,
    /// An event made it visible and no STOPPED followed (UsageStatsService.mVisibleActivities): only such a record gets one.
    shown: bool,
}

impl<K> Seen<K> {
    fn event(&self, kind: i32, time: i64) -> Event {
        Event {
            kind,
            activity: self.activity.clone(),
            instance: self.instance,
            task_root: self.task_root.clone(),
            time,
        }
    }
}

/// The phase each record had at the last look, to tell the events of the changes since (ActivityRecord.setState's calls).
pub struct Tracker<K> {
    seen: Vec<Seen<K>>,
    instances: i32,
}

impl<K> Default for Tracker<K> {
    fn default() -> Self {
        Tracker {
            seen: Vec::new(),
            instances: 0,
        }
    }
}

fn resumed(phase: Phase) -> bool {
    matches!(phase, Phase::Resuming | Phase::Resumed)
}

fn component((package, class): (&str, &str)) -> Component {
    Component {
        package: package.to_owned(),
        class: class.to_owned(),
    }
}

impl<K: Clone + PartialEq> Tracker<K> {
    /// `records`: every record of every Task now. The events since the last call, the ones leaving the screen first (a pause is acknowledged before the next activity resumes).
    /// Several steps between two calls count: a record found Stopping or Stopped that was resumed or pausing passed through Paused.
    pub fn observe<'a>(
        &mut self,
        records: impl Iterator<Item = Observed<'a, K>>,
        time: i64,
    ) -> Vec<Event>
    where
        K: 'a,
    {
        let mut left = Vec::new();
        let mut arrived = Vec::new();
        let mut present = Vec::new();
        for r in records {
            let known = self.seen.iter().position(|s| s.token == *r.token);
            let before = known.map(|i| self.seen[i].phase);
            let i = known.unwrap_or_else(|| {
                self.instances += 1;
                self.seen.push(Seen {
                    token: r.token.clone(),
                    phase: r.phase,
                    activity: component(r.activity),
                    task_root: component(r.task_root),
                    instance: self.instances,
                    shown: false,
                });
                self.seen.len() - 1
            });
            present.push(r.token.clone());
            if before == Some(r.phase) {
                continue;
            }
            let s = &mut self.seen[i];
            s.phase = r.phase;
            s.task_root = component(r.task_root);
            let paused = match r.phase {
                Phase::Paused => true,
                Phase::Stopping | Phase::Stopped => {
                    before.is_some_and(|p| resumed(p) || p == Phase::Pausing)
                }
                _ => false,
            };
            if paused {
                s.shown = true;
                left.push(s.event(ACTIVITY_PAUSED, time));
            }
            // visible again without a resume: no event of its own, its next stop has one
            s.shown |= r.phase == Phase::Started;
            if r.phase == Phase::Stopped && s.shown {
                s.shown = false;
                left.push(s.event(ACTIVITY_STOPPED, time));
            }
            if resumed(r.phase) && !before.is_some_and(resumed) {
                s.shown = true;
                arrived.push(s.event(ACTIVITY_RESUMED, time));
            }
        }
        // a record gone from every Task was destroyed: STOPPED for the ones still shown (UsageStatsService takes ACTIVITY_DESTROYED as STOPPED)
        let mut events = Vec::new();
        self.seen.retain(|s| {
            let here = present.contains(&s.token);
            if !here && s.shown {
                events.push(s.event(ACTIVITY_STOPPED, time));
            }
            here
        });
        events.extend(left);
        events.extend(arrived);
        events
    }
}

/// UsageStats of one package: the fields activity events move.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageStats {
    pub package: String,
    pub begin: i64,
    pub end: i64,
    pub last_used: i64,
    pub last_visible: i64,
    pub last_component_used: i64,
    pub total_foreground: i64,
    pub total_visible: i64,
    pub launch_count: i32,
    pub app_launch_count: i32,
    /// instance -> its last event, while it is not stopped (UsageStats.mActivities)
    pub activities: BTreeMap<i32, i32>,
}

impl PackageStats {
    fn has(&self, kinds: &[i32]) -> bool {
        self.activities.values().any(|k| kinds.contains(k))
    }

    fn add_foreground(&mut self, time: i64) {
        if time > self.last_used {
            self.total_foreground += time - self.last_used;
            self.last_used = time;
        }
    }

    fn add_visible(&mut self, time: i64) {
        if time > self.last_visible {
            self.total_visible += time - self.last_visible;
            self.last_visible = time;
        }
    }

    /// UsageStats.updateActivity, then the end stamp and launch count of UsageStats.update.
    fn update(&mut self, event: &Event) {
        let time = event.time;
        match self.activities.get(&event.instance).copied() {
            Some(ACTIVITY_RESUMED) => {
                self.add_foreground(time);
                self.add_visible(time);
            }
            Some(ACTIVITY_PAUSED) => self.add_visible(time),
            _ => {}
        }
        match event.kind {
            ACTIVITY_RESUMED => {
                if !self.has(&[ACTIVITY_RESUMED, ACTIVITY_PAUSED]) {
                    self.last_used = time;
                    self.last_visible = time;
                } else if !self.has(&[ACTIVITY_RESUMED]) {
                    self.last_used = time;
                }
                self.activities.insert(event.instance, event.kind);
                self.launch_count += 1;
                // updateActivityUsageStats also reports APP_COMPONENT_USED for a resume
                self.last_component_used = time;
            }
            ACTIVITY_PAUSED => {
                if !self.has(&[ACTIVITY_RESUMED, ACTIVITY_PAUSED]) {
                    self.last_visible = time;
                }
                self.activities.insert(event.instance, event.kind);
            }
            _ => {
                self.activities.remove(&event.instance);
            }
        }
        self.end = time;
    }
}

/// An event type a query asked for that UsageEvents does not have (IllegalArgumentException "invalid event type").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidEventType(pub i32);

#[derive(Default)]
struct Log {
    events: Vec<Event>,
    packages: BTreeMap<String, PackageStats>,
    /// UserUsageStatsService.mLastBackgroundedPackage: a resume of another package is an app launch
    last_backgrounded: Option<String>,
    /// time of the last event (IntervalStats.endTime)
    end: i64,
}

/// The one history, written by the activity tasks and read by `usagestats`.
pub struct UsageLog {
    /// when the history starts (IntervalStats.beginTime)
    begin: i64,
    log: Mutex<Log>,
}

impl UsageLog {
    pub fn new(begin: i64) -> Self {
        UsageLog {
            begin,
            log: Mutex::new(Log {
                end: begin,
                ..Log::default()
            }),
        }
    }

    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn report(&self, event: Event) {
        let mut log = self.log();
        let package = event.activity.package.clone();
        let launch =
            event.kind == ACTIVITY_RESUMED && log.last_backgrounded.as_ref() != Some(&package);
        if event.kind == ACTIVITY_PAUSED {
            log.last_backgrounded = Some(package.clone());
        }
        let stats = log
            .packages
            .entry(package.clone())
            .or_insert_with(|| PackageStats {
                package,
                begin: self.begin,
                ..Default::default()
            });
        stats.update(&event);
        stats.app_launch_count += i32::from(launch);
        log.end = log.end.max(event.time);
        log.events.push(event);
    }

    /// UserUsageStatsService.validRange, and queryStats' "nothing newer".
    fn answers(&self, log: &Log, begin: i64, end: i64, now: i64) -> bool {
        begin <= now && begin < end && begin < log.end && end > self.begin
    }

    /// queryUsageStats: every package's stats; None for an interval type or range with nothing to answer.
    pub fn usage_stats(
        &self,
        interval: i32,
        begin: i64,
        end: i64,
        now: i64,
    ) -> Option<Vec<PackageStats>> {
        let log = self.log();
        if !(0..=INTERVAL_BEST).contains(&interval) || !self.answers(&log, begin, end, now) {
            return None;
        }
        let stats: Vec<PackageStats> = log.packages.values().cloned().collect();
        (!stats.is_empty()).then_some(stats)
    }

    /// queryEvents: the events with `begin <= time < end`, of `kinds` and of `packages` (either empty = all); None when there are none.
    pub fn events(
        &self,
        begin: i64,
        end: i64,
        now: i64,
        kinds: &[i32],
        packages: &[&str],
    ) -> Result<Option<Vec<Event>>, InvalidEventType> {
        let log = self.log();
        if !(begin <= now && begin < end) {
            return Ok(None);
        }
        if let Some(&bad) = kinds.iter().find(|k| !(0..=MAX_EVENT_TYPE).contains(*k)) {
            return Err(InvalidEventType(bad));
        }
        if !self.answers(&log, begin, end, now) {
            return Ok(None);
        }
        let found: Vec<Event> = log
            .events
            .iter()
            .filter(|e| begin <= e.time && e.time < end)
            .filter(|e| kinds.is_empty() || kinds.contains(&e.kind))
            .filter(|e| packages.is_empty() || packages.contains(&e.activity.package.as_str()))
            .cloned()
            .collect();
        Ok((!found.is_empty()).then_some(found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: (&str, &str) = ("org.a", "org.a.Main");
    const B: (&str, &str) = ("org.b", "org.b.Main");

    fn observe(t: &mut Tracker<u8>, records: &[(u8, Phase)], time: i64) -> Vec<(i32, i32)> {
        t.observe(
            records.iter().map(|(token, phase)| Observed {
                token,
                phase: *phase,
                activity: if *token == 1 { A } else { B },
                task_root: A,
            }),
            time,
        )
        .into_iter()
        .map(|e| (e.instance, e.kind))
        .collect()
    }

    #[test]
    fn events_follow_set_state() {
        use Phase::*;
        let mut t = Tracker::default();
        assert_eq!(observe(&mut t, &[(1, Waiting)], 0), []);
        // RESUMED is set when the resume is sent, and not again by its ack
        assert_eq!(observe(&mut t, &[(1, Resuming)], 1), [(1, 1)]);
        assert_eq!(observe(&mut t, &[(1, Resumed)], 2), []);
        // a second activity: the first one's pause is told before the other's resume
        assert_eq!(observe(&mut t, &[(1, Pausing), (2, Created)], 3), []);
        assert_eq!(
            observe(&mut t, &[(1, Paused), (2, Resuming)], 4),
            [(1, 2), (2, 1)]
        );
        assert_eq!(observe(&mut t, &[(1, Stopping), (2, Resumed)], 5), []);
        assert_eq!(observe(&mut t, &[(1, Stopped), (2, Resumed)], 6), [(1, 23)]);
        // from resumed straight to stopping: PAUSED first (ActivityRecord :5694-5698)
        assert_eq!(observe(&mut t, &[(1, Stopped), (2, Stopping)], 7), [(2, 2)]);
        assert_eq!(observe(&mut t, &[(1, Stopped), (2, Stopped)], 8), [(2, 23)]);
        // a stopped record destroyed has had its STOPPED; a resumed one gone gets one
        assert_eq!(observe(&mut t, &[(1, Resuming)], 9), [(1, 1)]);
        assert_eq!(observe(&mut t, &[], 10), [(1, 23)]);
        // a record that never showed leaves without a word
        assert_eq!(observe(&mut t, &[(3, Created)], 11), []);
        assert_eq!(observe(&mut t, &[], 12), []);
    }

    fn event(package: (&str, &str), instance: i32, kind: i32, time: i64) -> Event {
        Event {
            kind,
            activity: component(package),
            instance,
            task_root: component(package),
            time,
        }
    }

    #[test]
    fn stats_add_up_as_usage_stats_does() {
        let log = UsageLog::new(1_000);
        log.report(event(A, 1, ACTIVITY_RESUMED, 2_000));
        log.report(event(A, 1, ACTIVITY_PAUSED, 5_000));
        log.report(event(B, 2, ACTIVITY_RESUMED, 5_000));
        log.report(event(A, 1, ACTIVITY_STOPPED, 6_000));
        let stats = log
            .usage_stats(0, 0, 10_000, 10_000)
            .expect("stats in range");
        assert_eq!(
            stats[0],
            PackageStats {
                package: "org.a".to_owned(),
                begin: 1_000,
                end: 6_000,
                // resumed 2 000..5 000; visible 2 000..6 000
                last_used: 5_000,
                last_visible: 6_000,
                last_component_used: 2_000,
                total_foreground: 3_000,
                total_visible: 4_000,
                launch_count: 1,
                app_launch_count: 1,
                activities: BTreeMap::new(),
            }
        );
        // B resumed after A was backgrounded: an app launch
        assert_eq!(stats[1].app_launch_count, 1);
        // the same package again is not one
        log.report(event(B, 2, ACTIVITY_PAUSED, 7_000));
        log.report(event(B, 2, ACTIVITY_RESUMED, 8_000));
        let stats = log
            .usage_stats(4, 0, 10_000, 10_000)
            .expect("stats in range");
        assert_eq!((stats[1].launch_count, stats[1].app_launch_count), (2, 1));
    }

    #[test]
    fn queries_keep_aosp_ranges_and_filters() {
        let log = UsageLog::new(1_000);
        assert_eq!(log.usage_stats(0, 0, 10_000, 10_000), None);
        log.report(event(A, 1, ACTIVITY_RESUMED, 2_000));
        log.report(event(B, 2, ACTIVITY_RESUMED, 3_000));
        let times = |begin, end, kinds: &[i32], packages: &[&str]| {
            log.events(begin, end, 10_000, kinds, packages)
                .expect("known event types")
                .map(|found| found.iter().map(|e| e.time).collect::<Vec<_>>())
        };
        // begin inclusive, end exclusive
        assert_eq!(times(2_000, 3_000, &[], &[]), Some(vec![2_000]));
        assert_eq!(times(0, 10_000, &[1], &["org.b"]), Some(vec![3_000]));
        assert_eq!(times(0, 10_000, &[2], &[]), None);
        // nothing newer than the last event; a range that starts in the future or is empty
        assert_eq!(times(3_000, 10_000, &[], &[]), None);
        assert_eq!(times(10_001, 20_000, &[], &[]), None);
        assert_eq!(times(2_000, 2_000, &[], &[]), None);
        assert_eq!(
            log.events(0, 10_000, 10_000, &[32], &[]),
            Err(InvalidEventType(32))
        );
        // interval types are 0..=4
        assert_eq!(log.usage_stats(5, 0, 10_000, 10_000), None);
        assert_eq!(log.usage_stats(-1, 0, 10_000, 10_000), None);
    }
}
