// SPDX-License-Identifier: AGPL-3.0-or-later
//! The activity lifecycle of the services (ATMS-lite), as a pure machine: per Task, which activity the app must pause, resume, start, stop or destroy next. Plain Rust, no binder, so its tests build without the converter feature.
//! Every decision comes back as [`Command`]s in decision order. The caller sends them under its lock: each is a oneway `scheduleTransaction`, so the app runs them in the order decided.
//! Nothing waits on an ack. `resumed` / `paused` / `stopped` move one record to its next phase and advance its task again, so the order of acks between records does not change what is sent.
//! Generic over the token `K` (the services use SpIBinder), the owner `O` (the app's thread and identity, cloned into each command) and the launch payload `L` (taken by the one Launch step).
//! A Task is shown or hidden ([`Machine::set_visible`]): hidden, every record of it stays stopped; shown again, its top restarts. A Task starts shown.
//! A result goes to its caller at once while the caller is resumed, else waits in the caller's results for its next resume ([`Machine::finish`], [`Machine::deliver`]).

use std::collections::{BTreeMap, BTreeSet};

use crate::tasks::TaskId;
use crate::uid_state::Activity;

/// Where an activity is in its lifecycle, as the app has acknowledged it. `Resuming`, `Pausing` and `Stopping` are sent and not yet acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Pushed for a process that has not attached ([`Push::waiting`]): never launched until [`Machine::attach`] (ActivityRecord INITIALIZING with no app: ActivityTaskSupervisor.startSpecificActivity starts the process, realStartActivityLocked runs at its attach).
    Waiting,
    /// Pushed or attached, not launched yet: the launch waits while a record of its Task is Pausing (TaskFragment.resumeTopActivity :1506, [`Machine::advance`]).
    Created,
    Resuming,
    Resumed,
    Pausing,
    Paused,
    Stopping,
    Stopped,
    /// Restarted below the top without a resume: visible again under an activity that does not occlude it (ActivityRecord.makeActiveIfNeeded, ActivityRecord.java:6049-6060: STARTED, StartActivityItem).
    Started,
}

/// One lifecycle item the app must run, in order. Each maps to one servertransaction item (the caller builds it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step<L, I, R> {
    /// LaunchActivityItem: the record's launch payload, taken once.
    Launch(L),
    /// NewIntentItem: `intents` delivered to onNewIntent. `resume`: the item itself ends resumed (ActivityRecord.java:4997 `mState == RESUMED`); false when a Resume step follows or the record stays paused.
    NewIntent { intents: Vec<I>, resume: bool },
    /// ActivityResultItem: the results of activities that finished for this one, in order. Sent before the NewIntent and Resume of the same resume (TaskFragment.java:1665-1668).
    Result(Vec<R>),
    /// StartActivityItem: a stopped activity is visible again; a Resume follows when it is the top.
    Start,
    /// ResumeActivityItem.
    Resume,
    /// PauseActivityItem. `finished`: the record is finishing. `user_leaving`: covered by a start, not finished.
    Pause { finished: bool, user_leaving: bool },
    /// StopActivityItem.
    Stop,
    /// DestroyActivityItem; only for a finishing record, which then leaves the table.
    Destroy { finished: bool },
}

/// The steps for one record, sent to its owner as one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command<K, O, L, I, R> {
    pub token: K,
    pub owner: O,
    pub steps: Vec<Step<L, I, R>>,
}

/// A decision's commands, in decision order; the records of one Task, bottom -> top.
type Commands<K, O, L, I, R> = Vec<Command<K, O, L, I, R>>;
/// Whether [`Machine::set_occludes_parent`] changed the record, and its commands.
type Converted<K, O, L, I, R> = (bool, Commands<K, O, L, I, R>);
type Records<K, O, L, I, R> = Vec<Record<K, O, L, I, R>>;

/// The result a record owes its caller: ActivityRecord.resultTo, resultWho and requestCode. Held from the start until the record finishes (`finish`), or answered as cancelled when the start does not happen (`deliver`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultTo<K> {
    pub token: K,
    pub who: Option<String>,
    pub request_code: i32,
    /// resultTo's (package, class) at the start (`r.resultTo.intent.getComponent()`): what getCallingActivity / getCallingPackage answer. Kept, not looked up: AOSP holds the record, so the
    /// answer outlives the caller's finish.
    pub caller: (String, String),
}

struct Record<K, O, L, I, R> {
    token: K,
    owner: O,
    phase: Phase,
    /// `finish` was called: the record leaves the stack once stopped.
    finishing: bool,
    /// Taken by the Launch step.
    launch: Option<L>,
    /// When the Launch step was taken, in machine-wide launch order (0: not launched yet): the order WindowProcessController.mActivities adds records in (setProcess at realStartActivityLocked).
    started: u64,
    /// The result owed to the caller, taken by `finish`.
    owed: Option<ResultTo<K>>,
    /// ActivityRecord.newIntents: intents not sent at once (record not resumed or paused), delivered before its next Resume (TaskFragment.java:1691-1693).
    pending: Vec<I>,
    /// ActivityRecord.results: results of records that finished while this one was not resumed, delivered before its next Resume (TaskFragment.java:1665-1668).
    results: Vec<R>,
    /// ActivityRecord.isNoHistory (intent FLAG_ACTIVITY_NO_HISTORY or manifest noHistory): finished instead of stopped (ActivityRecord.stopIfPossible, ActivityRecord.java:6324).
    no_history: bool,
    /// ActivityRecord.mOccludesParent: false (a see-through or floating theme, or converted at runtime) leaves the records below it visible ([`visible`]).
    occludes_parent: bool,
}

/// Which `records` (bottom -> top) are visible (EnsureActivitiesVisibleHelper.java:140-217): from the top down until the first one that occludes its parent; none in a hidden Task.
/// A finishing record is not visible and occludes nothing (ActivityRecord.occludesParent :3022-3032).
fn visible<K, O, L, I, R>(records: &[Record<K, O, L, I, R>], hidden: bool) -> Vec<bool> {
    let mut occluded = hidden;
    let mut out = vec![false; records.len()];
    for (r, v) in records.iter().zip(&mut out).rev() {
        if !r.finishing {
            *v = !occluded;
            occluded |= r.occludes_parent;
        }
    }
    out
}

/// The result a record answers when the services finish it, not the app: RESULT_CANCELED with no data (ActivityRecord.finishIfPossible(reason) -> finishActivityResults).
pub trait Cancelled<K> {
    fn cancelled(to: &ResultTo<K>) -> Self;
}

/// What a pushed record carries besides its launch: the result it owes, whether it is no-history, and whether the pause its push causes is a user leave.
pub struct Push<K> {
    pub owed: Option<ResultTo<K>>,
    pub no_history: bool,
    /// false: FLAG_ACTIVITY_NO_USER_ACTION (ActivityStarter.java:2735 mUserLeaving): the record it covers pauses without onUserLeaveHint.
    pub user_leaving: bool,
    /// The record's process has not attached: it is pushed [`Phase::Waiting`] (the Task's resumed top still pauses, the record is launched by [`Machine::attach`]).
    pub waiting: bool,
    /// The initial ActivityRecord.mOccludesParent, from the activity's theme.
    pub occludes_parent: bool,
}

impl<K> Default for Push<K> {
    fn default() -> Self {
        Push {
            owed: None,
            no_history: false,
            user_leaving: true,
            waiting: false,
            occludes_parent: true,
        }
    }
}

impl<K: Clone, O: Clone, L, I, R> Record<K, O, L, I, R> {
    fn command(&self, steps: Vec<Step<L, I, R>>) -> Command<K, O, L, I, R> {
        Command {
            token: self.token.clone(),
            owner: self.owner.clone(),
            steps,
        }
    }
}

/// What the machine reads of an owner: which records run in one process (the pause hold, [`Machine::advance`]).
pub trait SameProcess: Clone {
    fn same_process(&self, other: &Self) -> bool;
}

/// A record found by its token, with its Task.
type Found<'a, R> = Option<(TaskId, &'a R)>;
type FoundMut<'a, R> = Option<(TaskId, &'a mut R)>;

/// The stack of every Task: records bottom -> top, Tasks in id order. A Task with no records is dropped.
pub struct Machine<K, O, L, I, R> {
    tasks: BTreeMap<TaskId, Records<K, O, L, I, R>>,
    /// Tasks whose window is hidden (minimized or occluded: one path, `suspended`). Kept while the Task has no records: the window outlives them.
    hidden: BTreeSet<TaskId>,
    /// Records sent their Destroy and not yet acknowledged (ActivityRecord state DESTROYING): out of the stack, still counted by [`Machine::destroyed`] until `activityDestroyed`.
    destroying: Vec<(TaskId, K, O)>,
    /// The userLeaving of the pauses the current start causes (ActivityTaskSupervisor.mUserLeaving); true outside a NO_USER_ACTION start.
    user_leaving: bool,
    /// The last launch order handed out ([`Record::started`]).
    launches: u64,
}

impl<K, O, L, I, R> Default for Machine<K, O, L, I, R> {
    fn default() -> Self {
        Machine {
            destroying: Vec::new(),
            tasks: BTreeMap::new(),
            hidden: BTreeSet::new(),
            user_leaving: true,
            launches: 0,
        }
    }
}

impl<K: Clone + PartialEq, O: SameProcess, L, I, R: Cancelled<K>> Machine<K, O, L, I, R> {
    pub fn new() -> Self {
        Self::default()
    }

    /// A launch on top of `task`: the record is added and its task advanced at once.
    pub fn push(
        &mut self,
        task: TaskId,
        token: K,
        owner: O,
        launch: L,
    ) -> Vec<Command<K, O, L, I, R>> {
        self.push_with(task, token, owner, launch, Push::default())
    }

    /// A launch on top of `task` with what [`Push`] carries; an owed result goes out when the new record finishes.
    pub fn push_with(
        &mut self,
        task: TaskId,
        token: K,
        owner: O,
        launch: L,
        push: Push<K>,
    ) -> Vec<Command<K, O, L, I, R>> {
        self.tasks.entry(task).or_default().push(Record {
            token,
            owner,
            phase: if push.waiting {
                Phase::Waiting
            } else {
                Phase::Created
            },
            finishing: false,
            launch: Some(launch),
            started: 0,
            owed: push.owed,
            pending: Vec::new(),
            results: Vec::new(),
            no_history: push.no_history,
            occludes_parent: push.occludes_parent,
        });
        self.user_leaving = push.user_leaving;
        let out = self.advance(task);
        self.user_leaving = true;
        out
    }

    /// Records a start finishes (clear-top, clear-task: Task.finishActivityAbove / removeActivities -> finishIfPossible): each is finishing and answers its owed result RESULT_CANCELED
    /// ([`Cancelled`]). Nothing advances here: the start's push or new intent that follows advances the Task once, so no record between them is resumed on the way.
    pub fn finish_for_start(&mut self, tokens: &[K]) -> Commands<K, O, L, I, R> {
        let mut owed = Vec::new();
        for token in tokens {
            if let Some((_, r)) = self.find_mut(token) {
                r.finishing = true;
                r.results.clear();
                owed.extend(r.owed.take());
            }
        }
        owed.iter()
            .flat_map(|to| self.deliver(to, R::cancelled(to)))
            .collect()
    }

    /// FLAG_ACTIVITY_FORWARD_RESULT (ActivityStarter.java:1130-1136): the result `token`'s record owes moves to the record its start pushes; the record owes nothing after.
    pub fn take_owed(&mut self, token: &K) -> Option<ResultTo<K>> {
        self.find_mut(token).and_then(|(_, r)| r.owed.take())
    }

    /// FLAG_ACTIVITY_REORDER_TO_FRONT (Task.moveActivityToFront): `token`'s record moves to the top of its Task; nothing is sent until the new intent that follows advances it. False: no record.
    pub fn move_to_top(&mut self, token: &K) -> bool {
        let Some(task) = self.task_of(token) else {
            return false;
        };
        let Some(records) = self.tasks.get_mut(&task) else {
            return false;
        };
        let Some(at) = records.iter().position(|r| &r.token == token) else {
            return false;
        };
        let r = records.remove(at);
        records.push(r);
        true
    }

    /// Sends `item` to the record `to` (ActivityRecord.sendResult): at once when it is resumed (Resuming counts, as in new_intent), else kept in its results for its next resume
    /// (addResultLocked, ActivityRecord.java:4920). A record that is gone gets nothing.
    pub fn deliver(&mut self, to: &ResultTo<K>, item: R) -> Vec<Command<K, O, L, I, R>> {
        match self.find_mut(&to.token) {
            Some((_, r)) if matches!(r.phase, Phase::Resumed | Phase::Resuming) => {
                vec![r.command(vec![Step::Result(vec![item])])]
            }
            Some((_, r)) => {
                r.results.push(item);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// A start reuses `token`'s record (ActivityStarter.deliverNewIntent -> ActivityRecord.deliverNewIntentLocked); records the start clears went through [`Machine::finish_for_start`] first.
    /// (ActivityRecord.java:4990-5011) a Resumed / Resuming record gets the intent at once and stays resumed (AOSP sets RESUMED when it sends the resume, so Resuming counts), a Paused one at
    /// once without resume; any other keeps it pending for its next Resume. `user_leaving`: as [`Push::user_leaving`], for the pause of a top it covers (REORDER_TO_FRONT).
    /// None when the token names no record.
    pub fn new_intent(
        &mut self,
        token: &K,
        intent: I,
        user_leaving: bool,
    ) -> Option<Commands<K, O, L, I, R>> {
        let task = self.task_of(token)?;
        let records = self.tasks.get_mut(&task)?;
        let at = records.iter().position(|r| &r.token == token)?;
        let r = &mut records[at];
        let mut out = Vec::new();
        match r.phase {
            Phase::Resumed | Phase::Resuming => out.push(r.command(vec![Step::NewIntent {
                intents: vec![intent],
                resume: true,
            }])),
            Phase::Paused => out.push(r.command(vec![Step::NewIntent {
                intents: vec![intent],
                resume: false,
            }])),
            _ => r.pending.push(intent),
        }
        self.user_leaving = user_leaving;
        out.extend(self.advance(task));
        self.user_leaving = true;
        Some(out)
    }

    /// The app acknowledged a resume. In `Pausing` the phase stays: the resume ran before the pause, so its ack comes first and the pause ack is still to come.
    pub fn resumed(&mut self, token: &K) -> Vec<Command<K, O, L, I, R>> {
        let Some((task, record)) = self.find_mut(token) else {
            return Vec::new();
        };
        if record.phase == Phase::Resuming {
            record.phase = Phase::Resumed;
        }
        self.advance(task)
    }

    /// The app acknowledged a pause (`activityPaused`): its Task advances, then the other Tasks of its process, whose launch or resume it held.
    pub fn paused(&mut self, token: &K) -> Vec<Command<K, O, L, I, R>> {
        let Some((task, record)) = self.find_mut(token) else {
            return Vec::new();
        };
        if record.phase == Phase::Pausing {
            record.phase = Phase::Paused;
        }
        let owner = record.owner.clone();
        let mut out = self.advance(task);
        let held: Vec<TaskId> = self
            .tasks
            .iter()
            .filter(|(t, records)| {
                **t != task && records.iter().any(|r| r.owner.same_process(&owner))
            })
            .map(|(t, _)| *t)
            .collect();
        out.extend(held.into_iter().flat_map(|t| self.advance(t)));
        out
    }

    /// The app acknowledged a stop (`activityStopped`).
    pub fn stopped(&mut self, token: &K) -> Vec<Command<K, O, L, I, R>> {
        let Some((task, record)) = self.find_mut(token) else {
            return Vec::new();
        };
        if record.phase == Phase::Stopping {
            record.phase = Phase::Stopped;
        }
        self.advance(task)
    }

    /// `finishActivity`: the record is finishing and its result goes out first (ActivityRecord.finishActivityResults, before the record pauses). `result` builds it from the
    /// owed request. None when the token names no record.
    pub fn finish(
        &mut self,
        token: &K,
        result: impl FnOnce(&ResultTo<K>) -> R,
    ) -> Option<Commands<K, O, L, I, R>> {
        let (task, record) = self.find_mut(token)?;
        record.finishing = true;
        record.results.clear();
        let owed = record.owed.take();
        let mut out = match owed {
            Some(owed) => {
                let item = result(&owed);
                self.deliver(&owed, item)
            }
            None => Vec::new(),
        };
        out.extend(self.advance(task));
        Some(out)
    }

    /// Activity.convertToTranslucent (`occludes` false) / convertFromTranslucent (true): whether that changed the record (ActivityRecord.setOccludesParent, ActivityRecord.java:3034-3053), and what the
    /// records below it do for it. None when the token names no record.
    pub fn set_occludes_parent(
        &mut self,
        token: &K,
        occludes: bool,
    ) -> Option<Converted<K, O, L, I, R>> {
        let (task, record) = self.find_mut(token)?;
        let changed = record.occludes_parent != occludes;
        record.occludes_parent = occludes;
        Some((changed, self.advance(task)))
    }

    pub fn phase(&self, token: &K) -> Option<Phase> {
        self.find(token).map(|(_, r)| r.phase)
    }

    /// The launch payload of a record not launched yet; None once launched.
    pub fn launch(&self, token: &K) -> Option<&L> {
        self.find(token).and_then(|(_, r)| r.launch.as_ref())
    }

    pub fn owner(&self, token: &K) -> Option<&O> {
        self.find(token).map(|(_, r)| &r.owner)
    }

    /// The result `token`'s record still owes (ActivityRecord.resultTo): None once it finished, when none was asked, or when the token names no record.
    pub fn owed(&self, token: &K) -> Option<&ResultTo<K>> {
        self.find(token).and_then(|(_, r)| r.owed.as_ref())
    }

    pub fn task_of(&self, token: &K) -> Option<TaskId> {
        self.find(token).map(|(task, _)| task)
    }

    /// Every record of every Task, with its Task and phase (the usage log's look at the stack).
    pub fn stack(&self) -> impl Iterator<Item = (TaskId, &K, &O, Phase)> {
        self.tasks.iter().flat_map(|(task, records)| {
            records
                .iter()
                .map(move |r| (*task, &r.token, &r.owner, r.phase))
        })
    }

    /// TaskView identity follows the base intent; this root is the first live record from bottom.
    pub fn root_of(&self, task: TaskId) -> Option<&K> {
        self.tasks
            .get(&task)?
            .iter()
            .find(|record| !record.finishing)
            .map(|record| &record.token)
    }

    /// Active task identities in creation order.
    pub fn task_ids(&self) -> impl DoubleEndedIterator<Item = TaskId> + '_ {
        self.tasks.keys().copied()
    }

    pub fn owner_mut(&mut self, token: &K) -> Option<&mut O> {
        self.find_mut(token).map(|(_, r)| &mut r.owner)
    }

    /// The records of `task`, bottom -> top: their tokens and owners.
    pub fn records(&self, task: TaskId) -> impl Iterator<Item = (&K, &O)> {
        self.tasks
            .get(&task)
            .into_iter()
            .flatten()
            .map(|r| (&r.token, &r.owner))
    }

    /// The process of the owners `of` matches attached (realStartActivityLocked at its attach, ActivityTaskSupervisor.java:1131-1162): each of its [`Phase::Waiting`] records takes `bind`'s
    /// owner update and is launchable; its Task advances (the launch still waits for a Pausing record of the Task).
    pub fn attach(
        &mut self,
        of: impl Fn(&O) -> bool,
        bind: impl Fn(&mut O),
    ) -> Vec<Command<K, O, L, I, R>> {
        let mut touched = Vec::new();
        for (task, records) in &mut self.tasks {
            let mut any = false;
            for r in records
                .iter_mut()
                .filter(|r| r.phase == Phase::Waiting && of(&r.owner))
            {
                bind(&mut r.owner);
                r.phase = Phase::Created;
                any = true;
            }
            if any {
                touched.push(*task);
            }
        }
        touched.into_iter().flat_map(|t| self.advance(t)).collect()
    }

    /// A [`Phase::Waiting`] record of an owner `of` matches is bound to a process.
    pub fn waits(&self, of: impl Fn(&O) -> bool) -> bool {
        self.tasks
            .values()
            .flatten()
            .any(|r| r.phase == Phase::Waiting && of(&r.owner))
    }

    /// The records of the owners `of` matches that were never launched and are not finishing go back to [`Phase::Waiting`], `unbind` taking their process from them; their tokens. Call before
    /// [`Machine::drop_owned`] for a dead process: a record is bound to its process only by its launch (ActivityTaskSupervisor.realStartActivityLocked :846 r.setProcess), so a process's death
    /// (WindowProcessController.handleAppDied reads only the launched ones) leaves an unlaunched one in place, to be started in a new process.
    pub fn release_unlaunched(
        &mut self,
        of: impl Fn(&O) -> bool,
        unbind: impl Fn(&mut O),
    ) -> Vec<K> {
        self.tasks
            .values_mut()
            .flatten()
            .filter(|r| r.phase == Phase::Created && !r.finishing && of(&r.owner))
            .map(|r| {
                r.phase = Phase::Waiting;
                unbind(&mut r.owner);
                r.token.clone()
            })
            .collect()
    }

    /// The owner process died (ActivityManagerService.handleAppDiedLocked): its records leave the stack at once, nothing is sent to them. The result each owed to a caller that lives is answered
    /// RESULT_CANCELED (handleAppDied -> finishIfPossible -> finishActivityResults; a never attached record owes it the same), and the Tasks it left advance: a caller waiting for the dead
    /// record resumes. A Task left empty is dropped.
    pub fn drop_owned(&mut self, dead: impl Fn(&O) -> bool) -> Vec<Command<K, O, L, I, R>> {
        self.drop_where(|_, o| dead(o))
    }

    /// The record `token` leaves the stack the same way (its process could not be started for it).
    pub fn drop_record(&mut self, token: &K) -> Vec<Command<K, O, L, I, R>> {
        self.drop_where(|k, _| k == token)
    }

    fn drop_where(&mut self, dead: impl Fn(&K, &O) -> bool) -> Vec<Command<K, O, L, I, R>> {
        let mut owed = Vec::new();
        let mut touched = Vec::new();
        for (task, records) in &mut self.tasks {
            let before = records.len();
            records.retain_mut(|r| {
                let gone = dead(&r.token, &r.owner);
                if gone {
                    owed.extend(r.owed.take());
                }
                !gone
            });
            if records.len() != before {
                touched.push(*task);
            }
        }
        self.destroying.retain(|(_, k, o)| !dead(k, o));
        let mut out: Vec<_> = owed
            .iter()
            .flat_map(|to| self.deliver(to, R::cancelled(to)))
            .collect();
        out.extend(touched.into_iter().flat_map(|t| self.advance(t)));
        self.tasks.retain(|_, records| !records.is_empty());
        out
    }

    /// Task.removeActivities for ActivityTaskSupervisor.removeTask: every record of `task` finishes, the top through pause and stop, a stopped one straight to its Destroy.
    /// Owed results are dropped: their callers are in the same Task and finish too. Empty for an unknown Task.
    pub fn remove_task(&mut self, task: TaskId) -> Commands<K, O, L, I, R> {
        let Some(records) = self.tasks.get_mut(&task) else {
            return Vec::new();
        };
        for r in records.iter_mut() {
            r.finishing = true;
            r.owed = None;
            r.results.clear();
        }
        self.advance(task)
    }

    /// The top of `task` is shown and not stopped (ActivityTaskSupervisor.cleanUpRemovedTask: `!top.mAppStopped && top.lastVisibleTime > 0`): a removal then waits for its destroy before the kill.
    pub fn top_visible(&self, task: TaskId) -> bool {
        self.is_visible(task)
            && self
                .tasks
                .get(&task)
                .and_then(|r| r.last())
                .is_some_and(|r| {
                    !matches!(
                        r.phase,
                        Phase::Waiting | Phase::Created | Phase::Stopping | Phase::Stopped
                    )
                })
    }

    /// activityDestroyed of `token`: the destroying record goes. Its Task, and true when the Task has nothing left, in the stack or destroying: the Task's processes may end
    /// (ActivityTaskSupervisor.killTaskProcessesOnDestroyedIfNeeded, which counts the destroying records the same way), and the record's owner. None when no destroying record has the token.
    pub fn destroyed(&mut self, token: &K) -> Option<(TaskId, bool, O)> {
        let i = self.destroying.iter().position(|(_, k, _)| k == token)?;
        let (task, _, owner) = self.destroying.remove(i);
        let empty =
            !self.tasks.contains_key(&task) && !self.destroying.iter().any(|(t, _, _)| *t == task);
        Some((task, empty, owner))
    }

    /// An owner `of` matches holds a record anywhere, in a Task (any phase) or destroying: the process of such an owner still has an activity.
    pub fn holds_any(&self, of: impl Fn(&O) -> bool) -> bool {
        self.tasks.values().flatten().any(|r| of(&r.owner))
            || self.destroying.iter().any(|(_, _, o)| of(o))
    }

    /// The Tasks other than `task` holding a record of an owner `of` matches (WindowProcessController.shouldKillProcessForRemovedTask: an activity in another Task keeps the process).
    pub fn holds_other_task(&self, task: TaskId, of: impl Fn(&O) -> bool) -> bool {
        self.tasks
            .iter()
            .any(|(t, records)| *t != task && records.iter().any(|r| of(&r.owner)))
    }

    /// An owner `of` matches holds a record that is not finishing: an activity the app did not end (a destroying record has finished).
    pub fn holds_live(&self, of: impl Fn(&O) -> bool) -> bool {
        self.tasks
            .values()
            .flatten()
            .any(|r| !r.finishing && of(&r.owner))
    }

    /// The best state among the records of the owners `of` matches ([`Activity`]); None: they hold none. A finishing record counts while it is on screen, as in AOSP
    /// (WindowProcessController.computeProcessActivityState has no finishing filter: a finishing activity not yet stopped keeps its process visible, and lets its uid start activities); once
    /// stopping it counts for nothing (AOSP ranks a process of only finishing stopping ones as cached).
    pub fn visibility(&self, of: impl Fn(&O) -> bool) -> Option<Activity> {
        self.tasks
            .values()
            .flatten()
            .filter(|r| !(r.finishing && r.phase == Phase::Stopping) && of(&r.owner))
            .map(|r| match r.phase {
                Phase::Stopping => Activity::Stopping,
                Phase::Stopped => Activity::Stopped,
                Phase::Waiting
                | Phase::Created
                | Phase::Resuming
                | Phase::Resumed
                | Phase::Pausing
                | Phase::Paused
                | Phase::Started => Activity::Visible,
            })
            .min()
    }

    /// The Task of the record whose configuration the process of the owners `of` matches carries (WindowProcessController.updateActivityConfigurationListener): its non-finishing record
    /// launched last. None: no such record, the process carries the global configuration. AOSP drops a record from the process at its destroy; here a finishing one is skipped at once
    /// (its Destroy follows its stop). A record not launched yet (Waiting, Created) is not in the process's list (`started` 0), as in AOSP (WindowProcessController.addActivityIfNeeded at the launch).
    pub fn process_top(&self, of: impl Fn(&O) -> bool) -> Option<TaskId> {
        self.tasks
            .iter()
            .flat_map(|(task, records)| records.iter().map(move |r| (*task, r)))
            .filter(|(_, r)| !r.finishing && r.started > 0 && of(&r.owner))
            .max_by_key(|(_, r)| r.started)
            .map(|(task, _)| task)
    }

    /// Every owner of a record in a Task, to rewrite what it says of its process.
    pub fn owners_mut(&mut self) -> impl Iterator<Item = &mut O> {
        self.tasks.values_mut().flatten().map(|r| &mut r.owner)
    }

    /// Every owner of a record in a Task, bottom -> top per Task (an owner may repeat).
    pub fn owners(&self) -> impl Iterator<Item = &O> {
        self.tasks.values().flatten().map(|r| &r.owner)
    }

    /// No record anywhere, in a Task or destroying: no app has an activity.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.destroying.is_empty()
    }

    pub fn is_finishing(&self, token: &K) -> Option<bool> {
        self.find(token).map(|(_, r)| r.finishing)
    }

    /// The steps a relaunch of `token` ends with (the relaunch item runs the lifecycle again). A resumed record resumes: Resume, phase Resuming, its ack awaited as any resume.
    /// Any other record keeps its phase, so no Resume: a paused or stopped activity is not resumed by a relaunch.
    pub fn relaunch(&mut self, token: &K) -> Vec<Step<L, I, R>> {
        let Some((_, record)) = self.find_mut(token) else {
            return Vec::new();
        };
        match record.phase {
            Phase::Resumed | Phase::Resuming => {
                record.phase = Phase::Resuming;
                vec![Step::Resume]
            }
            _ => Vec::new(),
        }
    }

    /// At rest: no record is Created, Resuming, Pausing or Stopping, so nothing sent is still unacknowledged. The services log each change of this (activity_task.rs); run-apk waits for it.
    pub fn settled(&self) -> bool {
        self.tasks.values().flatten().all(|r| {
            !matches!(
                r.phase,
                Phase::Waiting
                    | Phase::Created
                    | Phase::Resuming
                    | Phase::Pausing
                    | Phase::Stopping
            )
        })
    }

    /// The window of `task` is shown or hidden. Hidden: its records pause and stop, the top included, and none is resumed until shown (each step waits for its ack).
    /// Shown: the top restarts from Stopped or Paused, as any record does, and the records visible below it start. The commands come back in decision order; a Task with no records only changes its flag.
    pub fn set_visible(&mut self, task: TaskId, visible: bool) -> Vec<Command<K, O, L, I, R>> {
        if visible {
            self.hidden.remove(&task);
        } else {
            self.hidden.insert(task);
        }
        self.advance(task)
    }

    pub fn is_visible(&self, task: TaskId) -> bool {
        !self.hidden.contains(&task)
    }

    fn find(&self, token: &K) -> Found<'_, Record<K, O, L, I, R>> {
        self.tasks.iter().find_map(|(task, records)| {
            records
                .iter()
                .find(|r| &r.token == token)
                .map(|r| (*task, r))
        })
    }

    fn find_mut(&mut self, token: &K) -> FoundMut<'_, Record<K, O, L, I, R>> {
        self.tasks.iter_mut().find_map(|(task, records)| {
            records
                .iter_mut()
                .find(|r| &r.token == token)
                .map(|r| (*task, r))
        })
    }

    /// The rules, applied to one task in order. D = the top record that is not finishing: the one to resume, unless the Task is hidden. The records below it follow [`visible`].
    fn advance(&mut self, task: TaskId) -> Vec<Command<K, O, L, I, R>> {
        let mut out = Vec::new();
        let hidden = !self.is_visible(task);
        let user_leaving = self.user_leaving;
        let pausing_elsewhere: Vec<O> = self
            .tasks
            .iter()
            .filter(|(t, _)| **t != task)
            .flat_map(|(_, records)| records)
            .filter(|r| r.phase == Phase::Pausing)
            .map(|r| r.owner.clone())
            .collect();
        let Some(records) = self.tasks.get_mut(&task) else {
            return out;
        };
        let top = records.iter().rposition(|r| !r.finishing);
        let visible = visible(records, hidden);
        // (1) every record other than D that is Resumed or Resuming is paused first; a hidden Task pauses D too
        for (i, r) in records.iter_mut().enumerate() {
            if (Some(i) != top || hidden) && matches!(r.phase, Phase::Resumed | Phase::Resuming) {
                r.phase = Phase::Pausing;
                let steps = vec![Step::Pause {
                    finished: r.finishing,
                    user_leaving: !r.finishing && user_leaving,
                }];
                out.push(r.command(steps));
            }
        }
        // a record of the Task is Pausing (just paused above, or its ack is still to come): D is not launched, restarted or resumed before its ack (TaskFragment.resumeTopActivity :1500-1529
        // returns once startPausing started a pause, completePause :2008 resumes next); a Waiting D waits for its process as well
        // And D is not launched or resumed while its process has a record Pausing in any Task: the launch would bind the record to a process still inside onPause, which may end itself there (an
        // app restarting itself) and take the record with it. AOSP holds every launch and resume while anything pauses (:1432 allPausedActivitiesComplete) and forces the pause after PAUSE_TIMEOUT
        // (500 ms); here other processes are not held and there is no timeout: what the pausing app itself observes is the same, and a launch into it could not run before onPause returns anyway.
        let process_pausing = top.is_some_and(|i| {
            let here = records.iter().filter(|r| r.phase == Phase::Pausing);
            here.map(|r| &r.owner)
                .chain(&pausing_elsewhere)
                .any(|o| o.same_process(&records[i].owner))
        });
        let task_pausing = records.iter().any(|r| r.phase == Phase::Pausing);
        let pausing = process_pausing || task_pausing;
        // (2) a hidden Task's created D is launched stopped: Launch, then Stop, so it never resumes unseen (its stop ack comes back as any other).
        if let Some(i) =
            top.filter(|&i| hidden && !process_pausing && records[i].phase == Phase::Created)
        {
            let r = &mut records[i];
            let launch = r
                .launch
                .take()
                .expect("a Created record holds its launch payload");
            self.launches += 1;
            r.started = self.launches;
            r.phase = Phase::Stopping;
            out.push(r.command(vec![Step::Launch(launch), Step::Stop]));
        }
        // (2') D comes back when its Task is shown: launched, restarted from Stopped, or resumed from Paused. Pausing/Resuming/Stopping wait for their ack.
        if let Some(i) = top.filter(|_| !hidden && !pausing) {
            let r = &mut records[i];
            let steps = match r.phase {
                Phase::Created => {
                    self.launches += 1;
                    r.started = self.launches;
                    Some(vec![
                        Step::Launch(
                            r.launch
                                .take()
                                .expect("a Created record holds its launch payload"),
                        ),
                        Step::Resume,
                    ])
                }
                Phase::Stopped => Some(vec![Step::Start, Step::Resume]),
                Phase::Paused | Phase::Started => Some(vec![Step::Resume]),
                _ => None,
            };
            if let Some(mut steps) = steps {
                // results, then intents, go before the Resume that ends the steps (TaskFragment.java:1665-1693: results first, then new intents, ahead of its ResumeActivityItem)
                let at = steps.len() - 1;
                if !r.pending.is_empty() {
                    let intents = std::mem::take(&mut r.pending);
                    steps.insert(
                        at,
                        Step::NewIntent {
                            intents,
                            resume: false,
                        },
                    );
                }
                if !r.results.is_empty() {
                    let results = std::mem::take(&mut r.results);
                    steps.insert(at, Step::Result(results));
                }
                r.phase = Phase::Resuming;
                out.push(r.command(steps));
            }
        }
        // (2'') a visible record below D starts without a resume; one never launched is launched paused (makeVisibleAndRestartIfNeeded -> startSpecificActivity andResume false, then the
        // PauseActivityItem of ActivityTaskSupervisor.realStartActivityLocked). After D, as ensureActivitiesVisible runs after the top's resume; held by a pause as D is.
        for (i, r) in records.iter_mut().enumerate() {
            if task_pausing || !visible[i] || Some(i) == top {
                continue;
            }
            match r.phase {
                Phase::Stopped => {
                    r.phase = Phase::Started;
                    out.push(r.command(vec![Step::Start]));
                }
                Phase::Created if !pausing_elsewhere.iter().any(|o| o.same_process(&r.owner)) => {
                    let launch = r
                        .launch
                        .take()
                        .expect("a Created record holds its launch payload");
                    self.launches += 1;
                    r.started = self.launches;
                    r.phase = Phase::Pausing;
                    let pause = Step::Pause {
                        finished: false,
                        user_leaving: false,
                    };
                    out.push(r.command(vec![Step::Launch(launch), pause]));
                }
                _ => {}
            }
        }
        // (3) records no longer visible (covered, finishing, or the Task hidden, D included) are stopped once D is Resumed, once no D is left, or at once in a hidden Task
        let ready = hidden
            || match top {
                None => true,
                Some(i) => records[i].phase == Phase::Resumed,
            };
        // a no-history record is finished instead (ActivityRecord.stopIfPossible :6324-6331, also when its Task goes to the back): it answers its result RESULT_CANCELED, then stops and is destroyed
        let mut owed = Vec::new();
        if ready {
            for (i, r) in records.iter_mut().enumerate() {
                if !visible[i] && matches!(r.phase, Phase::Paused | Phase::Started) {
                    if r.no_history && !r.finishing {
                        r.finishing = true;
                        r.results.clear();
                        owed.extend(r.owed.take());
                    }
                    r.phase = Phase::Stopping;
                    out.push(r.command(vec![Step::Stop]));
                }
            }
        }
        // (4) finishing and stopped: destroyed, and gone from the table; finishing and never launched (Waiting, Created): gone with nothing to destroy
        let mut i = 0;
        while i < records.len() {
            if records[i].finishing && matches!(records[i].phase, Phase::Waiting | Phase::Created) {
                records.remove(i);
            } else if records[i].finishing && records[i].phase == Phase::Stopped {
                let r = records.remove(i);
                out.push(r.command(vec![Step::Destroy { finished: true }]));
                self.destroying.push((task, r.token, r.owner));
            } else {
                i += 1;
            }
        }
        if records.is_empty() {
            self.tasks.remove(&task);
        }
        for to in &owed {
            let item = R::cancelled(to);
            out.extend(self.deliver(to, item));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Machine = super::Machine<u32, &'static str, &'static str, &'static str, &'static str>;

    /// The tests' owner is the process's name.
    impl super::SameProcess for &'static str {
        fn same_process(&self, other: &Self) -> bool {
            self == other
        }
    }
    type Command = super::Command<u32, &'static str, &'static str, &'static str, &'static str>;
    type Step = super::Step<&'static str, &'static str, &'static str>;

    const SPLASH: u32 = 1;
    const MAIN: u32 = 2;
    const OTHER: u32 = 3;
    const UNKNOWN: u32 = 99;
    const APP: &str = "app";

    fn task(raw: i32) -> TaskId {
        TaskId::from_raw(raw).expect("a positive task id")
    }

    /// The root is the first non-finishing record from the bottom.
    #[test]
    fn root_of_is_first_non_finishing_record_from_bottom() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.push(t, MAIN, APP, "main");

        assert_eq!(m.root_of(t), Some(&SPLASH));
        m.tasks.get_mut(&t).expect("Task")[0].finishing = true;
        assert_eq!(m.root_of(t), Some(&MAIN));
        m.tasks.get_mut(&t).expect("Task")[1].finishing = true;
        assert_eq!(m.root_of(t), None);
        assert_eq!(m.root_of(task(2)), None);
    }

    /// The services' cancel, as these tests name it.
    impl Cancelled<u32> for &'static str {
        fn cancelled(_: &super::ResultTo<u32>) -> Self {
            "cancelled"
        }
    }

    /// WindowProcessController.updateActivityConfigurationListener: the process follows its non-finishing record launched last, across Tasks; none (finishing, other owner) -> None.
    #[test]
    fn process_top_is_the_live_record_launched_last() {
        let mut m = Machine::new();
        let of_app = |o: &&str| *o == APP;
        assert_eq!(m.process_top(of_app), None, "no record: global");
        m.push(task(1), SPLASH, APP, "splash");
        assert_eq!(m.process_top(of_app), Some(task(1)));
        m.resumed(&SPLASH);
        m.push(task(2), MAIN, APP, "main");
        assert_eq!(m.process_top(of_app), Some(task(2)), "launched last");
        // moving Task 1's record to its top does not re-add it (mActivities keeps its add order)
        m.move_to_top(&SPLASH);
        assert_eq!(m.process_top(of_app), Some(task(2)));
        // the record launched last finishes: the process falls back to the one before
        m.finish(&MAIN, |_| "done");
        assert_eq!(m.process_top(of_app), Some(task(1)));
        assert_eq!(m.process_top(|o| *o == "other"), None, "another process");
        m.finish(&SPLASH, |_| "done");
        assert_eq!(
            m.process_top(of_app),
            None,
            "every record finishing: global"
        );
    }

    /// A clear-top finish answers the cleared record's own owed result RESULT_CANCELED (finishIfPossible): to its caller, at once when that caller is resumed, else with its next resume.
    #[test]
    fn a_record_a_start_clears_answers_its_result_cancelled() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push_with(t, OTHER, APP, "other", owing(owed(MAIN, 7)));
        m.paused(&MAIN);
        m.resumed(&OTHER);
        m.stopped(&MAIN);
        assert!(
            m.finish_for_start(&[OTHER]).is_empty(),
            "MAIN is stopped: the cancel waits"
        );
        let cmds = m.new_intent(&MAIN, "again", true).expect("known token");
        // TaskFragment.resumeTopActivity :1500-1529: the record below is restarted after the finishing top's pause ack, not beside its pause
        assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&OTHER)),
            vec![(
                MAIN,
                vec![
                    Step::Start,
                    Step::Result(vec!["cancelled"]),
                    new_intent(false),
                    Step::Resume
                ]
            )]
        );
    }

    /// A no-history record is finished where it would be stopped (ActivityRecord.stopIfPossible): the record above resumed, it stops and is destroyed; its owed result is answered cancelled.
    #[test]
    fn a_no_history_record_finishes_instead_of_staying_stopped() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        let no_history = Push {
            owed: Some(owed(MAIN, 3)),
            no_history: true,
            ..Push::default()
        };
        m.push_with(t, SPLASH, APP, "splash", no_history);
        m.paused(&MAIN);
        m.resumed(&SPLASH);
        m.stopped(&MAIN);
        m.push(t, OTHER, APP, "other");
        m.paused(&SPLASH);
        assert_eq!(m.is_finishing(&SPLASH), Some(false));
        assert_eq!(sent(&m.resumed(&OTHER)), vec![(SPLASH, vec![Step::Stop])]);
        assert_eq!(m.is_finishing(&SPLASH), Some(true));
        assert_eq!(
            sent(&m.stopped(&SPLASH)),
            vec![(SPLASH, vec![Step::Destroy { finished: true }])]
        );
        // OTHER finishes: MAIN comes back with the no-history record's cancel, not SPLASH
        let cmds = m.finish(&OTHER, |_| "unused").expect("known token");
        assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&OTHER)),
            vec![(
                MAIN,
                vec![Step::Start, Step::Result(vec!["cancelled"]), Step::Resume]
            )]
        );
    }

    /// REORDER_TO_FRONT: the stopped record moves to the top and comes back with the intent; the covered top pauses as a user leave, or not with NO_USER_ACTION.
    #[test]
    fn a_record_moved_to_top_resumes_with_the_intent() {
        for user_leaving in [true, false] {
            let mut m = Machine::new();
            let t = task(1);
            m.push(t, MAIN, APP, "main");
            m.resumed(&MAIN);
            m.push(t, OTHER, APP, "other");
            m.paused(&MAIN);
            m.resumed(&OTHER);
            m.stopped(&MAIN);
            assert!(m.move_to_top(&MAIN));
            let cmds = m
                .new_intent(&MAIN, "again", user_leaving)
                .expect("known token");
            assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(false, user_leaving)])]);
            assert_eq!(
                sent(&m.paused(&OTHER)),
                vec![(MAIN, vec![Step::Start, new_intent(false), Step::Resume])]
            );
            assert_eq!(
                m.records(t).map(|(k, _)| *k).collect::<Vec<_>>(),
                vec![OTHER, MAIN]
            );
        }
        assert!(!Machine::new().move_to_top(&UNKNOWN));
    }

    /// (token, steps) of each command, in order.
    fn sent(cmds: &[Command]) -> Vec<(u32, Vec<Step>)> {
        cmds.iter().map(|c| (c.token, c.steps.clone())).collect()
    }

    fn pause(finished: bool, user_leaving: bool) -> Step {
        Step::Pause {
            finished,
            user_leaving,
        }
    }

    fn new_intent(resume: bool) -> Step {
        Step::NewIntent {
            intents: vec!["again"],
            resume,
        }
    }

    /// singleTop on top, resumed: the intent alone, resume true; nothing else is sent (ActivityRecord.java:4990-4997).
    #[test]
    fn new_intent_to_the_resumed_top_is_sent_at_once_and_resumes() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        let cmds = m.new_intent(&MAIN, "again", true).expect("known token");
        assert_eq!(sent(&cmds), vec![(MAIN, vec![new_intent(true)])]);
        assert_eq!(m.phase(&MAIN), Some(Phase::Resumed));
        assert!(m.new_intent(&UNKNOWN, "again", true).is_none());
    }

    /// singleTask under a top: the records above finish (clear top), the stopped target comes back with the intent between Start and Resume, as TransactionExecutor cycles a stopped
    /// activity to ON_START before NewIntentItem's post state ON_RESUME; the cleared record is paused, stopped, destroyed.
    #[test]
    fn new_intent_with_clear_top_finishes_above_and_delivers_before_the_resume() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push(t, OTHER, APP, "other");
        m.paused(&MAIN);
        m.resumed(&OTHER);
        m.stopped(&MAIN);
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopped));
        assert!(
            m.finish_for_start(&[OTHER]).is_empty(),
            "OTHER owes nothing"
        );
        let cmds = m.new_intent(&MAIN, "again", true).expect("known token");
        assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(true, false)])]);
        assert_eq!(m.is_finishing(&OTHER), Some(true));
        // the restart waits for the pause ack (TaskFragment.resumeTopActivity :1500-1529)
        assert_eq!(
            sent(&m.paused(&OTHER)),
            vec![(MAIN, vec![Step::Start, new_intent(false), Step::Resume])]
        );
        assert_eq!(sent(&m.resumed(&MAIN)), vec![(OTHER, vec![Step::Stop])]);
        assert_eq!(
            sent(&m.stopped(&OTHER)),
            vec![(OTHER, vec![Step::Destroy { finished: true }])]
        );
    }

    /// A record in transit (Pausing) keeps the intent: none is sent, the next Resume carries it.
    #[test]
    fn new_intent_to_a_pausing_record_waits_for_its_resume() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push(t, OTHER, APP, "other");
        assert_eq!(m.phase(&MAIN), Some(Phase::Pausing));
        m.finish_for_start(&[OTHER]);
        // OTHER was never launched (the launch waits for MAIN's pause ack): finishing it sends it nothing
        let cmds = m.new_intent(&MAIN, "again", true).expect("known token");
        assert!(sent(&cmds).is_empty());
        assert_eq!(
            sent(&m.paused(&MAIN)),
            vec![(MAIN, vec![new_intent(false), Step::Resume])]
        );
    }

    #[test]
    fn push_launches_and_resumes_the_new_top() {
        let mut m = Machine::new();
        let cmds = m.push(task(1), SPLASH, APP, "splash");
        assert_eq!(
            sent(&cmds),
            vec![(SPLASH, vec![Step::Launch("splash"), Step::Resume])]
        );
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resuming));
        assert!(m.resumed(&SPLASH).is_empty());
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resumed));
        assert_eq!(m.owner(&SPLASH), Some(&APP));
        assert_eq!(m.task_of(&SPLASH), Some(task(1)));
    }

    /// The Splash -> Main flow: Splash starts Main and finishes itself in onCreate, so its resume ack arrives while it is Pausing.
    #[test]
    fn splash_starts_main_and_finishes_itself() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        // onCreate: startActivity(Main) -> pause Splash, launch Main
        let cmds = m.push(t, MAIN, APP, "main");
        // Main is launched after Splash's pause ack (TaskFragment.resumeTopActivity :1500-1529), not beside the pause
        assert_eq!(sent(&cmds), vec![(SPLASH, vec![pause(false, true)])]);
        assert_eq!(m.phase(&MAIN), Some(Phase::Created));
        // onCreate: finish() -> nothing to send, Main waits for the pause
        assert!(sent(&m.finish(&SPLASH, |_| "ok").expect("known token")).is_empty());
        assert!(m.resumed(&SPLASH).is_empty());
        assert_eq!(m.phase(&SPLASH), Some(Phase::Pausing));
        assert_eq!(
            sent(&m.paused(&SPLASH)),
            vec![(MAIN, vec![Step::Launch("main"), Step::Resume])]
        );
        assert_eq!(m.phase(&SPLASH), Some(Phase::Paused));
        // Main resumed: Splash stops, then is destroyed and gone
        assert_eq!(sent(&m.resumed(&MAIN)), vec![(SPLASH, vec![Step::Stop])]);
        assert_eq!(
            sent(&m.stopped(&SPLASH)),
            vec![(SPLASH, vec![Step::Destroy { finished: true }])]
        );
        assert_eq!(m.phase(&SPLASH), None);
        assert_eq!(m.phase(&MAIN), Some(Phase::Resumed));
    }

    #[test]
    fn a_resumed_record_under_a_new_top_is_paused_first() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        assert_eq!(
            sent(&m.push(t, MAIN, APP, "main")),
            vec![(SPLASH, vec![pause(false, true)])]
        );
        assert_eq!(
            sent(&m.paused(&SPLASH)),
            vec![(MAIN, vec![Step::Launch("main"), Step::Resume])]
        );
    }

    /// Rule (3): the record below stops only after the new top is Resumed, not while it is still Resuming.
    #[test]
    fn stop_waits_for_the_new_top_to_be_resumed() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        m.push(t, MAIN, APP, "main");
        assert_eq!(
            sent(&m.paused(&SPLASH)),
            vec![(MAIN, vec![Step::Launch("main"), Step::Resume])]
        );
        assert_eq!(m.phase(&MAIN), Some(Phase::Resuming));
        assert_eq!(sent(&m.resumed(&MAIN)), vec![(SPLASH, vec![Step::Stop])]);
        assert_eq!(m.phase(&SPLASH), Some(Phase::Stopping));
    }

    /// Finishing the top restarts the stopped record below it; the finished one is paused first, stopped once the restart resumes, then destroyed.
    #[test]
    fn finishing_the_top_restarts_the_stopped_record_below() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        m.push(t, MAIN, APP, "main");
        m.paused(&SPLASH);
        m.resumed(&MAIN);
        m.stopped(&SPLASH);
        assert_eq!(m.phase(&SPLASH), Some(Phase::Stopped));

        let cmds = m.finish(&MAIN, |_| "ok").expect("known token");
        assert_eq!(sent(&cmds), vec![(MAIN, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&MAIN)),
            vec![(SPLASH, vec![Step::Start, Step::Resume])]
        );
        assert_eq!(sent(&m.resumed(&SPLASH)), vec![(MAIN, vec![Step::Stop])]);
        assert_eq!(
            sent(&m.stopped(&MAIN)),
            vec![(MAIN, vec![Step::Destroy { finished: true }])]
        );
        assert_eq!(m.phase(&MAIN), None);
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resumed));
    }

    #[test]
    fn a_stopped_record_that_is_not_finishing_is_kept() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        m.push(t, MAIN, APP, "main");
        m.paused(&SPLASH);
        m.resumed(&MAIN);
        assert!(m.stopped(&SPLASH).is_empty());
        assert_eq!(m.phase(&SPLASH), Some(Phase::Stopped));
    }

    /// Rule (1) on the finishing top with no record left below it: it is paused, stopped and destroyed, and the task disappears.
    #[test]
    fn finishing_the_only_activity_pauses_stops_and_destroys_it() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        assert_eq!(
            sent(&m.finish(&MAIN, |_| "ok").expect("known token")),
            vec![(MAIN, vec![pause(true, false)])]
        );
        assert_eq!(sent(&m.paused(&MAIN)), vec![(MAIN, vec![Step::Stop])]);
        assert_eq!(
            sent(&m.stopped(&MAIN)),
            vec![(MAIN, vec![Step::Destroy { finished: true }])]
        );
        assert_eq!(m.phase(&MAIN), None);
        assert_eq!(
            sent(&m.push(t, OTHER, APP, "other")),
            vec![(OTHER, vec![Step::Launch("other"), Step::Resume])]
        );
    }

    /// A pause sent while the resume is still in flight: the resume ack keeps Pausing, the pause ack makes Paused, and the stop waits for the new top.
    #[test]
    fn resume_ack_while_pausing_keeps_the_pause() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        let cmds = m.push(t, MAIN, APP, "main");
        assert_eq!(sent(&cmds), vec![(SPLASH, vec![pause(false, true)])]);
        assert!(m.resumed(&SPLASH).is_empty());
        assert_eq!(m.phase(&SPLASH), Some(Phase::Pausing));
        assert_eq!(
            sent(&m.paused(&SPLASH)),
            vec![(MAIN, vec![Step::Launch("main"), Step::Resume])]
        );
        assert_eq!(m.phase(&SPLASH), Some(Phase::Paused));
        assert_eq!(sent(&m.resumed(&MAIN)), vec![(SPLASH, vec![Step::Stop])]);
    }

    /// Acks that do not match the record's phase change nothing and send nothing.
    #[test]
    fn an_ack_in_the_wrong_phase_changes_nothing() {
        let mut m = Machine::new();
        m.push(task(1), SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        assert!(m.paused(&SPLASH).is_empty());
        assert!(m.stopped(&SPLASH).is_empty());
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resumed));
    }

    /// Each task advances alone: a launch on task 2 leaves task 1's resumed record alone.
    #[test]
    fn tasks_advance_separately() {
        let mut m = Machine::new();
        m.push(task(1), SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        let cmds = m.push(task(2), OTHER, APP, "other");
        assert_eq!(
            sent(&cmds),
            vec![(OTHER, vec![Step::Launch("other"), Step::Resume])]
        );
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resumed));
    }

    /// A relaunch resumes a resumed record only; a paused one keeps its phase and sends no Resume.
    #[test]
    fn relaunch_resumes_only_a_resumed_record() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        assert_eq!(m.relaunch(&SPLASH), vec![Step::Resume]);
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resuming));
        m.resumed(&SPLASH);
        m.push(t, MAIN, APP, "main");
        m.paused(&SPLASH);
        assert!(m.relaunch(&SPLASH).is_empty());
        assert_eq!(m.phase(&SPLASH), Some(Phase::Paused));
        assert!(m.relaunch(&UNKNOWN).is_empty());
    }

    /// A start is pending from its push until the new top is resumed and the paused record is stopped: the probe must not pass in between.
    #[test]
    fn settled_only_when_no_record_is_in_transit() {
        let mut m = Machine::new();
        assert!(m.settled());
        m.push(task(1), SPLASH, APP, "splash");
        assert!(!m.settled(), "launch sent, not acknowledged");
        m.resumed(&SPLASH);
        assert!(m.settled());
        m.push(task(1), MAIN, APP, "main");
        assert!(!m.settled(), "start pending: Splash pausing, Main resuming");
        m.paused(&SPLASH);
        m.resumed(&MAIN);
        assert!(!m.settled(), "Splash still to be stopped");
        m.stopped(&SPLASH);
        assert!(m.settled());
    }

    /// A dead owner's records leave the stack and are no longer listed; the others stay.
    #[test]
    fn drop_owned_removes_only_the_dead_owners_records() {
        let mut m = Machine::new();
        m.push(task(1), SPLASH, APP, "splash");
        m.push(task(2), OTHER, "other", "other");
        assert_eq!(m.records(task(1)).count(), 1);
        m.drop_owned(|o| *o == APP);
        assert_eq!(m.records(task(1)).count(), 0);
        assert!(m.phase(&SPLASH).is_none());
        assert_eq!(
            m.records(task(2)).map(|(k, _)| *k).collect::<Vec<_>>(),
            vec![OTHER]
        );
    }

    /// removeTask on a resumed top over a stopped record (AOSP Task.removeActivities): the stopped one is destroyed at once, the top pauses, stops and is destroyed; the Task is empty only after both destroy acks.
    #[test]
    fn remove_task_finishes_every_record_and_empties_after_the_destroy_acks() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push(t, OTHER, APP, "other");
        m.paused(&MAIN);
        m.resumed(&OTHER);
        m.stopped(&MAIN);
        assert!(m.top_visible(t));
        assert_eq!(
            sent(&m.remove_task(t)),
            vec![
                (OTHER, vec![pause(true, false)]),
                (MAIN, vec![Step::Destroy { finished: true }])
            ]
        );
        assert_eq!(sent(&m.paused(&OTHER)), vec![(OTHER, vec![Step::Stop])]);
        assert_eq!(
            sent(&m.stopped(&OTHER)),
            vec![(OTHER, vec![Step::Destroy { finished: true }])]
        );
        assert_eq!(
            m.destroyed(&OTHER),
            Some((t, false, APP)),
            "MAIN is still destroying"
        );
        assert_eq!(m.destroyed(&MAIN), Some((t, true, APP)));
        assert_eq!(m.destroyed(&MAIN), None, "a second ack names no record");
    }

    /// A hidden or stopped top is not waited for (cleanUpRemovedTask kills at once when the top is stopped).
    #[test]
    fn a_hidden_top_is_not_visible_for_removal() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.set_visible(t, false);
        m.paused(&MAIN);
        m.stopped(&MAIN);
        assert!(!m.top_visible(t));
        assert!(!m.top_visible(task(9)), "unknown Task");
    }

    /// One process with records in two Tasks: removing one Task keeps the process (shouldKillProcessForRemovedTask); a process only in the removed Task does not hold another.
    #[test]
    fn a_record_in_another_task_holds_the_process() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.push(task(2), OTHER, APP, "other");
        m.push(task(3), SPLASH, "solo", "splash");
        assert!(m.holds_other_task(task(1), |o| *o == APP));
        assert!(!m.holds_other_task(task(3), |o| *o == "solo"));
    }

    /// A dead owner's destroying records go with it: no destroy ack is waited for from a dead process.
    #[test]
    fn drop_owned_forgets_destroying_records() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.finish(&MAIN, |_| "ok");
        m.paused(&MAIN);
        m.stopped(&MAIN);
        m.drop_owned(|o| *o == APP);
        assert_eq!(m.destroyed(&MAIN), None);
    }

    #[test]
    fn unknown_tokens_are_ignored() {
        let mut m = Machine::new();
        m.push(task(1), SPLASH, APP, "splash");
        assert!(m.resumed(&UNKNOWN).is_empty());
        assert!(m.paused(&UNKNOWN).is_empty());
        assert!(m.stopped(&UNKNOWN).is_empty());
        assert!(m.finish(&UNKNOWN, |_| "ok").is_none());
        assert_eq!(m.phase(&UNKNOWN), None);
        assert_eq!(m.is_finishing(&SPLASH), Some(false));
    }

    /// A finishing record pausing is still on screen (visible); its successor in a new Task (an app restarting itself from onPause) is not launched behind the pause, survives the process's
    /// death and is launched in the next one.
    #[test]
    fn an_unlaunched_record_survives_its_owners_death() {
        const NONE: &str = "";
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        m.finish(&MAIN, |_| "ok").expect("MAIN is there");
        assert_eq!(m.visibility(|o| *o == APP), Some(Activity::Visible));
        assert!(m.push(task(2), OTHER, APP, "other").is_empty());
        assert_eq!(m.phase(&OTHER), Some(Phase::Created));

        assert_eq!(
            m.release_unlaunched(|o| *o == APP, |o| *o = NONE),
            vec![OTHER]
        );
        assert!(m.drop_owned(|o| *o == APP).is_empty());
        assert_eq!(m.phase(&MAIN), None);
        assert_eq!(m.phase(&OTHER), Some(Phase::Waiting));
        assert_eq!(
            sent(&m.attach(|o| *o == NONE, |o| *o = APP)),
            vec![(OTHER, vec![Step::Launch("other"), Step::Resume])]
        );
    }

    /// A pause holds its own process's launches in every Task, not another process's; its ack releases them.
    #[test]
    fn a_pause_holds_its_processes_launches_in_every_task() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        m.finish(&MAIN, |_| "ok").expect("MAIN is there");
        assert!(m.push(task(2), OTHER, APP, "other").is_empty());
        assert_eq!(
            sent(&m.push(task(3), SPLASH, "peer", "splash")),
            vec![(SPLASH, vec![Step::Launch("splash"), Step::Resume])]
        );
        assert_eq!(
            sent(&m.paused(&MAIN)),
            vec![
                (MAIN, vec![Step::Stop]),
                (OTHER, vec![Step::Launch("other"), Step::Resume])
            ]
        );
    }

    /// A finishing record stopping is off screen: it counts for no visibility.
    #[test]
    fn a_finishing_stopping_record_is_not_visible() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        m.finish(&MAIN, |_| "ok").expect("MAIN is there");
        m.paused(&MAIN);
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopping));
        assert_eq!(m.visibility(|o| *o == APP), None);
    }

    /// A Task starts shown; hiding one leaves another Task's resumed top resumed.
    #[test]
    fn hiding_one_task_leaves_the_others_resumed() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push(task(2), OTHER, APP, "other");
        m.resumed(&OTHER);
        assert!(m.is_visible(task(1)));
        let cmds = m.set_visible(task(1), false);
        assert_eq!(sent(&cmds), vec![(MAIN, vec![pause(false, true)])]);
        assert_eq!(m.phase(&OTHER), Some(Phase::Resumed));
        assert!(m.is_visible(task(2)));
    }

    /// Hiding a resumed top: it pauses first, as a cover (`user_leaving`, not finished), and stops only after the pause ack; the stop ack ends it Stopped with nothing sent.
    #[test]
    fn hiding_pauses_the_resumed_top_then_stops_it() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        let cmds = m.set_visible(t, false);
        assert_eq!(sent(&cmds), vec![(MAIN, vec![pause(false, true)])]);
        assert_eq!(m.phase(&MAIN), Some(Phase::Pausing));
        assert_eq!(sent(&m.paused(&MAIN)), vec![(MAIN, vec![Step::Stop])]);
        assert!(m.stopped(&MAIN).is_empty());
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopped));
        assert!(!m.is_visible(t));
    }

    /// The resume of a launch is still unacknowledged when the Task is hidden: the pause goes after it, its ack keeps the pause (as `resume_ack_while_pausing_keeps_the_pause`), then the stop.
    #[test]
    fn hiding_a_resuming_top_pauses_it_after_its_resume_ack() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        assert_eq!(m.phase(&MAIN), Some(Phase::Resuming));
        let cmds = m.set_visible(t, false);
        assert_eq!(sent(&cmds), vec![(MAIN, vec![pause(false, true)])]);
        assert!(m.resumed(&MAIN).is_empty());
        assert_eq!(m.phase(&MAIN), Some(Phase::Pausing));
        assert_eq!(sent(&m.paused(&MAIN)), vec![(MAIN, vec![Step::Stop])]);
    }

    /// Hiding a Task with two records: the resumed top pauses, and the paused record below it is stopped by the pause ack's advance. Both end Stopped.
    #[test]
    fn hiding_stops_every_record_of_the_task() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push(t, OTHER, APP, "other");
        m.paused(&MAIN);
        m.resumed(&OTHER);
        m.stopped(&MAIN);
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopped));
        assert_eq!(m.phase(&OTHER), Some(Phase::Resumed));
        let cmds = m.set_visible(t, false);
        assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(false, true)])]);
        assert_eq!(sent(&m.paused(&OTHER)), vec![(OTHER, vec![Step::Stop])]);
        assert!(m.stopped(&OTHER).is_empty());
        assert_eq!(m.phase(&OTHER), Some(Phase::Stopped));
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopped));
    }

    /// A launch into a hidden Task: created and stopped in one transaction (Launch, Stop), never resumed; the stop ack ends it Stopped.
    #[test]
    fn a_launch_into_a_hidden_task_stays_stopped() {
        let mut m = Machine::new();
        let t = task(1);
        assert!(m.set_visible(t, false).is_empty());
        let cmds = m.push(t, MAIN, APP, "main");
        assert_eq!(
            sent(&cmds),
            vec![(MAIN, vec![Step::Launch("main"), Step::Stop])]
        );
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopping));
        assert!(m.stopped(&MAIN).is_empty());
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopped));
    }

    /// Restore: a shown Task's stopped top gets Start then Resume, the rule of any stop; the resume ack makes it Resumed.
    #[test]
    fn showing_a_hidden_task_restarts_its_top_with_start_then_resume() {
        let mut m = Machine::new();
        let t = task(1);
        m.set_visible(t, false);
        m.push(t, MAIN, APP, "main");
        m.stopped(&MAIN);
        let cmds = m.set_visible(t, true);
        assert_eq!(sent(&cmds), vec![(MAIN, vec![Step::Start, Step::Resume])]);
        assert_eq!(m.phase(&MAIN), Some(Phase::Resuming));
        assert!(m.is_visible(t));
        m.resumed(&MAIN);
        assert_eq!(m.phase(&MAIN), Some(Phase::Resumed));
    }

    /// Shown while the hide's stop is unacknowledged: nothing is sent; the stop ack then restarts the top.
    #[test]
    fn showing_while_stopping_waits_for_the_stop_ack() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.set_visible(t, false);
        m.paused(&MAIN);
        assert_eq!(m.phase(&MAIN), Some(Phase::Stopping));
        assert!(m.set_visible(t, true).is_empty());
        assert_eq!(
            sent(&m.stopped(&MAIN)),
            vec![(MAIN, vec![Step::Start, Step::Resume])]
        );
    }

    /// An intent to a hidden Task's stopped top waits (pending) and goes between Start and Resume when the Task is shown, as ActivityRecord.newIntents.
    #[test]
    fn an_intent_to_a_hidden_stopped_top_waits_for_the_show() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.set_visible(t, false);
        m.paused(&MAIN);
        m.stopped(&MAIN);
        let cmds = m.new_intent(&MAIN, "again", true).expect("known token");
        assert!(cmds.is_empty());
        assert_eq!(
            sent(&m.set_visible(t, true)),
            vec![(MAIN, vec![Step::Start, new_intent(false), Step::Resume])]
        );
    }

    fn owed(to: u32, request_code: i32) -> super::ResultTo<u32> {
        super::ResultTo {
            token: to,
            who: None,
            request_code,
            caller: ("app".into(), format!("Caller{to}")),
        }
    }

    fn owing(to: super::ResultTo<u32>) -> Push<u32> {
        Push {
            owed: Some(to),
            ..Push::default()
        }
    }

    /// getCallingRecord: the owed record names the caller while the child lives, also after the caller finished (AOSP keeps the reference); none once the child finished, none without a result.
    #[test]
    fn the_owed_record_names_the_caller_until_the_child_finishes() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.push_with(t, OTHER, APP, "other", owing(owed(MAIN, 7)));
        m.push(t, SPLASH, APP, "splash");
        let main = Some(("app".to_owned(), format!("Caller{MAIN}")));
        assert_eq!(m.owed(&OTHER).map(|o| o.caller.clone()), main);
        assert_eq!(m.owed(&SPLASH), None, "started without a result");
        m.finish(&MAIN, |_| "r");
        assert_eq!(
            m.owed(&OTHER).map(|o| o.caller.clone()),
            main,
            "after the caller finished"
        );
        m.finish(&OTHER, |_| "r");
        assert_eq!(m.owed(&OTHER), None, "after the child finished");
    }

    /// The child finishes while its caller is resumed in another Task: the result is sent at once (ActivityRecord.java:4873-4887), before the child pauses.
    #[test]
    fn a_result_to_a_resumed_caller_is_sent_at_once() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push_with(task(2), OTHER, APP, "other", owing(owed(MAIN, 7)));
        m.resumed(&OTHER);
        let cmds = m
            .finish(&OTHER, |to| {
                assert_eq!((to.token, to.request_code), (MAIN, 7));
                "ok"
            })
            .expect("known token");
        assert_eq!(
            sent(&cmds),
            vec![
                (MAIN, vec![Step::Result(vec!["ok"])]),
                (OTHER, vec![pause(true, false)]),
            ]
        );
        assert_eq!(m.phase(&MAIN), Some(Phase::Resumed));
    }

    /// The caller is stopped when its child finishes: the result waits in the caller's results and goes between its Start and its Resume (TaskFragment.java:1665-1693).
    #[test]
    fn a_result_to_a_stopped_caller_rides_its_restart() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        m.push_with(t, MAIN, APP, "main", owing(owed(SPLASH, 7)));
        m.paused(&SPLASH);
        m.resumed(&MAIN);
        m.stopped(&SPLASH);
        assert_eq!(m.phase(&SPLASH), Some(Phase::Stopped));
        let cmds = m.finish(&MAIN, |_| "ok").expect("known token");
        assert_eq!(sent(&cmds), vec![(MAIN, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&MAIN)),
            vec![(
                SPLASH,
                vec![Step::Start, Step::Result(vec!["ok"]), Step::Resume]
            )]
        );
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resuming));
    }

    /// Results go before the intents that wait for the same resume (TaskFragment.java:1665-1693).
    #[test]
    fn a_result_goes_before_the_intents_of_the_same_resume() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push_with(t, OTHER, APP, "other", owing(owed(MAIN, 7)));
        m.paused(&MAIN);
        m.resumed(&OTHER);
        m.stopped(&MAIN);
        assert!(
            m.new_intent(&MAIN, "again", true)
                .expect("known token")
                .is_empty()
        );
        let cmds = m.finish(&OTHER, |_| "ok").expect("known token");
        assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&OTHER)),
            vec![(
                MAIN,
                vec![
                    Step::Start,
                    Step::Result(vec!["ok"]),
                    new_intent(false),
                    Step::Resume,
                ]
            )]
        );
    }

    const GMS: &str = "gms";

    /// The command's owner of `token` in `cmds`.
    fn owner_of(cmds: &[Command], token: u32) -> &'static str {
        cmds.iter()
            .find(|c| c.token == token)
            .expect("a command for the token")
            .owner
    }

    /// startSpecificActivity -> startProcessAsync (ActivityTaskSupervisor.java:1131-1162): a record of a process that has not attached is not launched; the resumed caller still pauses
    /// (TaskFragment.java:1500-1529) and stays paused, not stopped, until the callee resumes. The attach launches it.
    #[test]
    fn a_waiting_record_is_launched_by_its_process_attach() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        let waiting = Push {
            waiting: true,
            ..owing(owed(SPLASH, 1))
        };
        let cmds = m.push_with(t, MAIN, GMS, "main", waiting);
        assert_eq!(sent(&cmds), vec![(SPLASH, vec![pause(false, true)])]);
        assert_eq!(m.phase(&MAIN), Some(Phase::Waiting));
        assert!(m.waits(|o| *o == GMS));
        assert!(!m.settled(), "an unlaunched record is unsettled");
        assert!(m.paused(&SPLASH).is_empty(), "no launch before the attach");
        assert_eq!(m.phase(&SPLASH), Some(Phase::Paused), "not stopped either");
        let cmds = m.attach(|o| *o == GMS, |_| {});
        assert_eq!(
            sent(&cmds),
            vec![(MAIN, vec![Step::Launch("main"), Step::Resume])]
        );
        assert_eq!(owner_of(&cmds, MAIN), GMS, "sent to the callee's process");
        assert!(!m.waits(|o| *o == GMS));
    }

    /// Caller paused -> the callee's result (RESULT_OK + data) is delivered to the caller's process with its resume (ActivityRecord.finishActivityResults, TaskFragment.java:1665-1668):
    /// the callee finishes in onCreate, so the resume waits for the callee's pause ack.
    #[test]
    fn a_result_crosses_processes_and_resumes_the_caller() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        let waiting = Push {
            waiting: true,
            ..owing(owed(SPLASH, 1))
        };
        m.push_with(t, MAIN, GMS, "main", waiting);
        m.paused(&SPLASH);
        m.attach(|o| *o == GMS, |_| {});
        let finished = m.finish(&MAIN, |_| "ok-with-data").expect("known token");
        assert_eq!(sent(&finished), vec![(MAIN, vec![pause(true, false)])]);
        assert!(
            m.resumed(&MAIN).is_empty(),
            "the resume ack keeps the pause"
        );
        let cmds = m.paused(&MAIN);
        assert_eq!(
            sent(&cmds),
            vec![(
                SPLASH,
                vec![Step::Result(vec!["ok-with-data"]), Step::Resume]
            )]
        );
        assert_eq!(owner_of(&cmds, SPLASH), APP, "sent to the caller's process");
    }

    /// The callee's process dies before it attaches: the record leaves, the result it owed is answered cancelled to the caller's process, and the caller resumes with it
    /// (ActivityRecord.finishIfPossible -> finishActivityResults).
    #[test]
    fn death_before_attach_cancels_the_result() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        let waiting = Push {
            waiting: true,
            ..owing(owed(SPLASH, 1))
        };
        m.push_with(t, MAIN, GMS, "main", waiting);
        m.paused(&SPLASH);
        let cmds = m.drop_owned(|o| *o == GMS);
        assert_eq!(
            sent(&cmds),
            vec![(SPLASH, vec![Step::Result(vec!["cancelled"]), Step::Resume])]
        );
        assert_eq!(m.phase(&MAIN), None);
        assert_eq!(m.phase(&SPLASH), Some(Phase::Resuming));
    }

    /// A caller whose process died is gone: nothing is sent for the result, and the child's own finish still pauses the child.
    #[test]
    fn a_result_to_a_gone_caller_is_dropped() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push_with(task(2), OTHER, "other", "other", owing(owed(MAIN, 7)));
        m.resumed(&OTHER);
        m.drop_owned(|o| *o == APP);
        assert_eq!(m.phase(&MAIN), None);
        let cmds = m.finish(&OTHER, |_| "ok").expect("known token");
        assert_eq!(sent(&cmds), vec![(OTHER, vec![pause(true, false)])]);
    }

    /// singleTop reuse with a result owed to the top: the cancelled result goes out before the new intent (ActivityStarter.java:2469-2476).
    #[test]
    fn a_reuse_with_a_result_sends_the_cancel_before_the_intent() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        let mut cmds = m.deliver(&owed(MAIN, 7), "cancel");
        cmds.extend(m.new_intent(&MAIN, "again", true).expect("known token"));
        assert_eq!(
            sent(&cmds),
            vec![
                (MAIN, vec![Step::Result(vec!["cancel"])]),
                (MAIN, vec![new_intent(true)]),
            ]
        );
        assert_eq!(m.phase(&MAIN), Some(Phase::Resumed));
    }

    /// A cancelled start to a paused caller waits in its results and goes with the caller's next resume, not before it.
    #[test]
    fn a_cancel_to_a_paused_caller_waits_for_its_resume() {
        let mut m = Machine::new();
        let t = task(1);
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        m.push(t, MAIN, APP, "main");
        m.paused(&SPLASH);
        assert!(m.deliver(&owed(SPLASH, 7), "cancel").is_empty());
        assert_eq!(sent(&m.resumed(&MAIN)), vec![(SPLASH, vec![Step::Stop])]);
        m.stopped(&SPLASH);
        let cmds = m.finish(&MAIN, |_| "unused").expect("known token");
        assert_eq!(sent(&cmds), vec![(MAIN, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&MAIN)),
            vec![(
                SPLASH,
                vec![Step::Start, Step::Result(vec!["cancel"]), Step::Resume]
            )]
        );
    }

    /// The last-app rule's inputs (ActivityTasks::process_died): a resumed record is live; once its Task is removed every record is finishing, so the owner holds none live,
    /// and the stack is empty only after the death drops the records, destroying ones included.
    #[test]
    fn a_removed_task_holds_no_live_record_and_empties_on_death() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.resumed(&MAIN);
        assert!(m.holds_live(|o| *o == APP));
        m.remove_task(task(1));
        assert!(!m.holds_live(|o| *o == APP));
        assert!(!m.is_empty());
        m.drop_owned(|o| *o == APP);
        assert!(m.is_empty());
    }

    /// Two apps: the first one's death leaves the other's Task, so the stack is not empty (only the last app's end counts).
    #[test]
    fn another_apps_task_keeps_the_stack_non_empty() {
        let mut m = Machine::new();
        m.push(task(1), MAIN, APP, "main");
        m.push(task(2), OTHER, "other", "other");
        m.drop_owned(|o| *o == APP);
        assert!(!m.is_empty());
        assert!(m.holds_live(|o| *o == "other"));
    }

    /// A push of an activity whose theme does not occlude its parent.
    fn see_through() -> Push<u32> {
        Push {
            occludes_parent: false,
            ..Push::default()
        }
    }

    /// MAIN with the see-through SPLASH resumed on top of it, every ack in.
    fn main_under_see_through(t: TaskId) -> Machine {
        let mut m = Machine::new();
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push_with(t, SPLASH, APP, "splash", see_through());
        m.paused(&MAIN);
        assert_eq!(
            sent(&m.resumed(&SPLASH)),
            vec![],
            "MAIN is visible: no stop"
        );
        m
    }

    /// EnsureActivitiesVisibleHelper: the record below a see-through top stays paused, and resumes without a start when the top finishes.
    #[test]
    fn a_record_under_a_see_through_top_stays_paused_and_resumes() {
        let mut m = main_under_see_through(task(1));
        assert_eq!(m.phase(&MAIN), Some(Phase::Paused));
        let cmds = m.finish(&SPLASH, |_| "unused").expect("known token");
        assert_eq!(sent(&cmds), vec![(SPLASH, vec![pause(true, false)])]);
        assert_eq!(sent(&m.paused(&SPLASH)), vec![(MAIN, vec![Step::Resume])]);
        assert_eq!(sent(&m.resumed(&MAIN)), vec![(SPLASH, vec![Step::Stop])]);
    }

    /// Two see-through records leave everything below visible; an opaque one on top stops all, and its finish resumes the top and starts the visible ones below it without a resume.
    #[test]
    fn an_opaque_top_stops_a_see_through_stack_and_its_finish_shows_it() {
        const SECOND: u32 = 4;
        let t = task(1);
        let mut m = main_under_see_through(t);
        m.push_with(t, SECOND, APP, "second", see_through());
        m.paused(&SPLASH);
        assert_eq!(sent(&m.resumed(&SECOND)), vec![]);
        m.push(t, OTHER, APP, "other");
        m.paused(&SECOND);
        assert_eq!(
            sent(&m.resumed(&OTHER)),
            [MAIN, SPLASH, SECOND]
                .map(|k| (k, vec![Step::Stop]))
                .to_vec()
        );
        for k in [MAIN, SPLASH, SECOND] {
            m.stopped(&k);
        }
        m.finish(&OTHER, |_| "unused");
        assert_eq!(
            sent(&m.paused(&OTHER)),
            vec![
                (SECOND, vec![Step::Start, Step::Resume]),
                (MAIN, vec![Step::Start]),
                (SPLASH, vec![Step::Start]),
            ]
        );
        assert_eq!(m.phase(&MAIN), Some(Phase::Started));
        m.resumed(&SECOND);
        assert!(m.visibility(|o| *o == APP) == Some(Activity::Visible));
        // SPLASH becomes the top: resumed from Started, with the intent it could not take before, no second start
        assert_eq!(
            sent(&m.new_intent(&SPLASH, "again", true).expect("known")),
            vec![]
        );
        m.finish(&SECOND, |_| "unused");
        assert_eq!(
            sent(&m.paused(&SECOND)),
            vec![(SPLASH, vec![new_intent(false), Step::Resume])]
        );
    }

    /// A hidden Task shows nothing: every record stops; shown again, the top resumes and the record below it starts.
    #[test]
    fn hiding_and_showing_a_task_stops_and_starts_the_visible_record_below() {
        let t = task(1);
        let mut m = main_under_see_through(t);
        assert_eq!(
            sent(&m.set_visible(t, false)),
            vec![(SPLASH, vec![pause(false, true)]), (MAIN, vec![Step::Stop])]
        );
        assert_eq!(sent(&m.paused(&SPLASH)), vec![(SPLASH, vec![Step::Stop])]);
        m.stopped(&MAIN);
        m.stopped(&SPLASH);
        assert_eq!(
            sent(&m.set_visible(t, true)),
            vec![
                (SPLASH, vec![Step::Start, Step::Resume]),
                (MAIN, vec![Step::Start])
            ]
        );
        // hidden again from Started: it stops without a pause
        m.resumed(&SPLASH);
        assert!(sent(&m.set_visible(t, false)).contains(&(MAIN, vec![Step::Stop])));
    }

    /// stopIfPossible :6324-6331: a no-history record is finished at its stop, so not while a see-through top leaves it visible.
    #[test]
    fn a_no_history_record_lives_while_it_is_visible() {
        let t = task(1);
        let mut m = Machine::new();
        let no_history = Push {
            no_history: true,
            ..Push::default()
        };
        m.push_with(t, MAIN, APP, "main", no_history);
        m.resumed(&MAIN);
        m.push_with(t, SPLASH, APP, "splash", see_through());
        m.paused(&MAIN);
        m.resumed(&SPLASH);
        assert_eq!(m.is_finishing(&MAIN), Some(false));
        m.push(t, OTHER, APP, "other");
        m.paused(&SPLASH);
        m.resumed(&OTHER);
        assert_eq!(m.is_finishing(&MAIN), Some(true));
    }

    /// A see-through trampoline that finishes before its resume ack: the caller only pauses and resumes.
    #[test]
    fn a_see_through_activity_that_finishes_at_once_never_stops_its_caller() {
        let t = task(1);
        let mut m = Machine::new();
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push_with(t, SPLASH, APP, "splash", see_through());
        m.paused(&MAIN);
        m.finish(&SPLASH, |_| "unused");
        assert_eq!(sent(&m.resumed(&SPLASH)), vec![]);
        assert_eq!(sent(&m.paused(&SPLASH)), vec![(MAIN, vec![Step::Resume])]);
    }

    /// A result to the caller that stayed paused below waits for its resume and goes before it.
    #[test]
    fn a_result_to_a_visible_paused_caller_rides_its_resume() {
        let t = task(1);
        let mut m = Machine::new();
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        let push = Push {
            occludes_parent: false,
            ..owing(owed(MAIN, 7))
        };
        m.push_with(t, SPLASH, APP, "splash", push);
        m.paused(&MAIN);
        m.resumed(&SPLASH);
        let cmds = m.finish(&SPLASH, |_| "paid").expect("known token");
        assert_eq!(sent(&cmds), vec![(SPLASH, vec![pause(true, false)])]);
        assert_eq!(
            sent(&m.paused(&SPLASH)),
            vec![(MAIN, vec![Step::Result(vec!["paid"]), Step::Resume])]
        );
    }

    /// setOccludesParent :3034-3053: convertToTranslucent starts the stopped record below, convertFromTranslucent stops it; each answers whether it changed anything.
    #[test]
    fn converting_the_top_starts_and_stops_the_record_below() {
        let t = task(1);
        let mut m = Machine::new();
        m.push(t, MAIN, APP, "main");
        m.resumed(&MAIN);
        m.push(t, OTHER, APP, "other");
        m.paused(&MAIN);
        m.resumed(&OTHER);
        m.stopped(&MAIN);
        let (changed, cmds) = m.set_occludes_parent(&OTHER, false).expect("known token");
        assert!(changed);
        assert_eq!(sent(&cmds), vec![(MAIN, vec![Step::Start])]);
        let (changed, cmds) = m.set_occludes_parent(&OTHER, false).expect("known token");
        assert!(!changed && cmds.is_empty());
        let (changed, cmds) = m.set_occludes_parent(&OTHER, true).expect("known token");
        assert!(changed);
        assert_eq!(sent(&cmds), vec![(MAIN, vec![Step::Stop])]);
        assert!(m.set_occludes_parent(&UNKNOWN, true).is_none());
    }

    /// A record never launched that a see-through top leaves visible is launched paused, after the top (realStartActivityLocked with andResume false).
    #[test]
    fn an_unlaunched_record_under_a_see_through_top_is_launched_paused() {
        let t = task(1);
        let mut m = Machine::new();
        m.push(t, SPLASH, APP, "splash");
        m.resumed(&SPLASH);
        m.push(t, MAIN, APP, "main");
        m.push_with(t, OTHER, APP, "other", see_through());
        assert_eq!(
            sent(&m.paused(&SPLASH)),
            vec![
                (OTHER, vec![Step::Launch("other"), Step::Resume]),
                (MAIN, vec![Step::Launch("main"), pause(false, false)]),
            ]
        );
        assert_eq!(sent(&m.paused(&MAIN)), vec![]);
        assert_eq!(m.phase(&MAIN), Some(Phase::Paused));
    }
}
