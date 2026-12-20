// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the services do for a startActivity call: ActivityStarter's decision as a pure function ([`decide`], no binder), so the tests build without the converter feature.
//! An implicit intent arrives here already resolved by the package manager (activity_task: ActivityTaskSupervisor.resolveIntent), so `component` is None only when nothing matched.
//! Accepted: an explicit component of any installed package the caller may start (exported, its permission held; the owner's uid always), in the activity's own process: where it runs is the lifecycle's (activity_task: the process of the declaration, started and waited for when it is not attached); a new Task is shown by that process, as its own window. The decision follows ActivityStarter.startActivityInner's order: FORWARD_RESULT, the launch flags
//! (setInitialState, computeLaunchingTaskFlags), the explicit NEW_TASK's result cancel, the Task (resolveReusableTask: findTask / findActivity over every Task, else computeTargetTask:
//! the source's Task or a new one, [`Where`]), then in an existing Task complyActivityFlags (NEW_TASK|CLEAR_TASK, CLEAR_TOP / singleTask / singleInstance(PerTask), REORDER_TO_FRONT, the root's
//! class), deliverToCurrentTopIfNeeded, else a push ([`Plan`]).
//! A shell / home start (no caller app) of a package's launcher whose process is not running is [`check_shell`].
//! Every other call is refused: a SecurityException when the caller does not own the activity it names (fail-closed; counted `exception:SECURITY` by the reply hook, not here), otherwise the START code
//! AOSP returns for the case (ActivityManager.java:162 FIRST_START_FATAL = -100), counted by `atl_diag::refused` under its reason. Refusals are never silent: the app sees the code, the log sees the count.
//! A start by a uid with no visible activity is a background start ([`Background`], BackgroundActivityStartController.checkBackgroundActivityStart). Blocked, into a new Task or a Task holding no activity of the caller's uid it is aborted
//! (isAllowedToStart: START_ABORTED, which getExternalResult makes START_SUCCESS: the app sees no error, nothing starts, an owed result is answered RESULT_CANCELED; [`Refusal::Aborted`], counted and logged here);
//! into a Task of the caller's own uid it is started but the Task is not brought to front.
//! Refused, not modelled: implicit intents of the shell path, a chooser tie (no ResolverActivity), NEW_DOCUMENT, LAUNCH_ADJACENT with NEW_TASK, task reset, bringing a running app's task to front from the shell.

use std::time::Duration;

use atl_services_types::permission::{SHELL_UID, SYSTEM_UID};

/// UserHandle.PER_USER_RANGE: a uid is `user * 100000 + appId`.
const PER_USER_RANGE: u32 = 100_000;
/// Process.NFC_UID (Process.java:151).
const NFC_UID: u32 = 1027;
/// The permission BackgroundActivityStartController.hasBalPermission reads.
pub const START_ACTIVITIES_FROM_BACKGROUND: &str =
    "android.permission.START_ACTIVITIES_FROM_BACKGROUND";

/// ActivityTaskManagerService.ACTIVITY_BG_START_GRACE_PERIOD_MS (:326).
pub const BG_START_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// What a uid's background-activity-start check reads of it: BackgroundActivityStartController's BalState for the calling uid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub uid: u32,
    /// The uid has an activity on screen: launching, resumed or paused, finishing or not, in any of its processes (BalState.mCallingUidHasVisibleActivity; the same fact as ProcessState::Top).
    pub visible: bool,
    /// The uid holds START_ACTIVITIES_FROM_BACKGROUND.
    pub permission: bool,
    /// How long ago the youngest launch or finish of an activity in a live process of the uid was. None: none, or the uid is not the one of the process making the call
    /// (checkProcessAllowsBal needs a caller process: a PendingIntent's creator has none, BalState :425).
    pub since_launch_or_finish: Option<Duration>,
}

/// BackgroundActivityStartController's verdict for a start: the rule that allows it, or blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    Allowed(&'static str),
    Blocked,
}

impl Background {
    /// checkBackgroundActivityStartAllowedByCaller (:991-1015, no PendingIntent): the first rule of the chain that allows, in AOSP's order. Rules read are mCheckCallerVisible (the uid's activity is visible;
    /// the app-switch state is always allowed here), mCheckCallerIsAllowlistedUid (root, system, NFC), mCheckCallerHasBackgroundPermission. mCheckCallerProcessAllowsForeground
    /// (hasActivityInVisibleTask) is the visible rule again here: a Task is visible when an activity of it is. Last, the grace period after a launch or finish
    /// (BackgroundLaunchProcessController.areBackgroundActivityStartsAllowed; its stopAppSwitches condition never cuts it short: no app switches are stopped here). Not modelled: bound by a
    /// foreground uid, background-start tokens, SYSTEM_ALERT_WINDOW, the home app, the IME, persistent apps, recents, device owner, companion apps.
    pub fn of(standing: Standing) -> Self {
        if standing.visible {
            Background::Allowed("callingUid has visible window")
        } else if standing.uid == 0 || matches!(standing.uid % PER_USER_RANGE, SYSTEM_UID | NFC_UID)
        {
            Background::Allowed("important callingUid")
        } else if standing.permission {
            Background::Allowed("START_ACTIVITIES_FROM_BACKGROUND permission granted")
        } else if standing
            .since_launch_or_finish
            .is_some_and(|since| since < BG_START_GRACE_PERIOD)
        {
            Background::Allowed("within the grace period of a launch or finish")
        } else {
            Background::Blocked
        }
    }

    /// A PendingIntent's start: the creator or the sender allowing is enough (checkBackgroundActivityStart :816-846; the opt-in modes of the two are not modelled).
    pub fn or(self, other: Background) -> Self {
        match self {
            Background::Blocked => other,
            allowed => allowed,
        }
    }
}

/// What a start's check reads of the activity it starts (the installed ActivityInfo's, crate::packages::declared): its class, launch mode, process, task affinity, noHistory and access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub name: String,
    /// ActivityInfo.launchMode
    pub launch_mode: i32,
    /// ComponentInfo.processName (the parse fills it: the component's, else the package's)
    pub process: Option<String>,
    /// ActivityInfo.taskAffinity as the parse fills it: the package's when the manifest names none, None for `taskAffinity=""` (ComponentParseUtils.buildTaskAffinityName): no affinity, matches no Task
    pub task_affinity: Option<String>,
    /// ActivityInfo.FLAG_NO_HISTORY (manifest android:noHistory)
    pub no_history: bool,
    /// ActivityInfo.permission: what a caller of another uid must hold to start it
    pub permission: Option<String>,
    /// ComponentInfo.exported
    pub exported: bool,
    /// The owning package's uid (applicationInfo.uid)
    pub uid: u32,
}

/// ActivityManager.START_SUCCESS: the activity is started (the record is pushed and its launch sent).
pub const START_SUCCESS: i32 = 0;
/// ActivityManager.START_TASK_TO_FRONT: an existing instance got the intent in a reused Task that was not in front (recycleTask, mMovedToFront); a success code.
pub const START_TASK_TO_FRONT: i32 = 2;
/// ActivityManager.START_DELIVERED_TO_TOP: an existing instance got the intent (deliverToCurrentTopIfNeeded, or recycleTask in a Task already in front); a success code, Instrumentation does not throw.
pub const START_DELIVERED_TO_TOP: i32 = 3;
/// ActivityManager.START_CANCELED: Instrumentation.execStartActivity throws "Activity could not be started" (Instrumentation.java:2452).
pub const START_CANCELED: i32 = -96;
/// ActivityManager.START_FORWARD_AND_REQUEST_CONFLICT (FIRST_START_FATAL_ERROR_CODE + 7): FORWARD_RESULT with a request code (ActivityStarter.java:1126-1128).
pub const START_FORWARD_AND_REQUEST_CONFLICT: i32 = -93;
/// ActivityManager.START_CLASS_NOT_FOUND: the explicit component's class is not in the package.
pub const START_CLASS_NOT_FOUND: i32 = -92;
/// ActivityManager.START_INTENT_NOT_RESOLVED: no activity matches the implicit intent.
pub const START_INTENT_NOT_RESOLVED: i32 = -91;

/// Intent.FLAG_ACTIVITY_* bits the decision reads (Intent.java).
pub const NEW_TASK: i32 = 0x1000_0000;
const SINGLE_TOP: i32 = 0x2000_0000;
const NO_HISTORY: i32 = 0x4000_0000;
const MULTIPLE_TASK: i32 = 0x0800_0000;
const CLEAR_TOP: i32 = 0x0400_0000;
const FORWARD_RESULT: i32 = 0x0200_0000;
const PREVIOUS_IS_TOP: i32 = 0x0100_0000;
const RESET_TASK_IF_NEEDED: i32 = 0x0020_0000;
const NO_USER_ACTION: i32 = 0x0004_0000;
const REORDER_TO_FRONT: i32 = 0x0002_0000;
const CLEAR_TASK: i32 = 0x0000_8000;
const LAUNCH_ADJACENT: i32 = 0x0000_1000;
/// FLAG_GRANT_READ_URI_PERMISSION 0x1, WRITE 0x2, PERSISTABLE 0x40, PREFIX 0x80: counted on a start of another package, which they are about.
const GRANT_URI_BITS: i32 = 0x1 | 0x2 | 0x40 | 0x80;
/// Bits the decision models (some only in their single-Task cases, checked in `decide`).
const MODELLED: i32 = NEW_TASK
    | SINGLE_TOP
    | NO_HISTORY
    | MULTIPLE_TASK
    | CLEAR_TOP
    | FORWARD_RESULT
    | PREVIOUS_IS_TOP
    | RESET_TASK_IF_NEEDED
    | NO_USER_ACTION
    | REORDER_TO_FRONT
    | CLEAR_TASK
    | LAUNCH_ADJACENT;
/// Bits with no effect on which record gets the intent, what finishes or the result, accepted and ignored: EXCLUDE_FROM_RECENTS 0x00800000, BROUGHT_TO_FRONT 0x00400000 and LAUNCHED_FROM_HISTORY
/// 0x00100000 (set by the system, read by no start decision; apps resend intents they received), NO_ANIMATION 0x00010000 (transition only, ActivityStarter.java:2831), TASK_ON_HOME 0x00004000 (Back
/// from the Task's root goes home: ATL has no home), RETAIN_IN_RECENTS 0x00002000 (recents only: ATL has no recents list), MATCH_EXTERNAL 0x00000800 (instant apps), and 0x1-0x100: URI grants,
/// FROM_BACKGROUND, DEBUG_LOG_RESOLUTION, stopped-package filters, DIRECT_BOOT_AUTO (not activity placement; a same-package start needs no grant).
const IGNORED: i32 = 0x0080_0000
    | 0x0040_0000
    | 0x0010_0000
    | 0x0001_0000
    | 0x0000_4000
    | 0x0000_2000
    | 0x0000_0800
    | 0x0000_01ff;
/// Every named FLAG_ACTIVITY_* bit, for the refusal log line ([`flag_names`]).
const NAMES: &[(i32, &str)] = &[
    (NO_HISTORY, "NO_HISTORY"),
    (SINGLE_TOP, "SINGLE_TOP"),
    (NEW_TASK, "NEW_TASK"),
    (MULTIPLE_TASK, "MULTIPLE_TASK"),
    (CLEAR_TOP, "CLEAR_TOP"),
    (FORWARD_RESULT, "FORWARD_RESULT"),
    (PREVIOUS_IS_TOP, "PREVIOUS_IS_TOP"),
    (0x0080_0000, "EXCLUDE_FROM_RECENTS"),
    (0x0040_0000, "BROUGHT_TO_FRONT"),
    (RESET_TASK_IF_NEEDED, "RESET_TASK_IF_NEEDED"),
    (0x0010_0000, "LAUNCHED_FROM_HISTORY"),
    (0x0008_0000, "NEW_DOCUMENT"),
    (NO_USER_ACTION, "NO_USER_ACTION"),
    (REORDER_TO_FRONT, "REORDER_TO_FRONT"),
    (0x0001_0000, "NO_ANIMATION"),
    (CLEAR_TASK, "CLEAR_TASK"),
    (0x0000_4000, "TASK_ON_HOME"),
    (0x0000_2000, "RETAIN_IN_RECENTS"),
    (LAUNCH_ADJACENT, "LAUNCH_ADJACENT"),
    (0x0000_0800, "MATCH_EXTERNAL"),
    (0x0000_0400, "REQUIRE_NON_BROWSER"),
    (0x0000_0200, "REQUIRE_DEFAULT"),
];
/// ActivityInfo.LAUNCH_MULTIPLE: `standard`, the launch mode a manifest without `android:launchMode` gets; LAUNCH_SINGLE_TOP / LAUNCH_SINGLE_TASK / LAUNCH_SINGLE_INSTANCE /
/// LAUNCH_SINGLE_INSTANCE_PER_TASK.
const LAUNCH_MODE_STANDARD: i32 = 0;
const LAUNCH_SINGLE_TOP: i32 = 1;
const LAUNCH_SINGLE_TASK: i32 = 2;
const LAUNCH_SINGLE_INSTANCE: i32 = 3;
const LAUNCH_SINGLE_INSTANCE_PER_TASK: i32 = 4;
const INTERFACE: &str = "IActivityTaskManager";

/// `bits` as FLAG_ACTIVITY_* names joined by `|`; an unnamed bit as hex.
pub fn flag_names(bits: i32) -> String {
    let named: i32 = NAMES.iter().map(|(b, _)| b).fold(0, |a, b| a | b);
    let mut out: Vec<String> = NAMES
        .iter()
        .filter(|(b, _)| bits & b != 0)
        .map(|(_, n)| (*n).to_owned())
        .collect();
    if bits & !named != 0 {
        out.push(format!("0x{:x}", bits & !named));
    }
    out.join("|")
}

/// Why a start is refused. `Security` is thrown as a SecurityException; `Code` is returned as the startActivity result; `flags`: the intent flag bits the refusal is about (0: none).
/// `Aborted` is START_ABORTED: the start is dropped and the caller is told START_SUCCESS (ActivityStarter.getExternalResult), so the app throws nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Aborted(&'static str),
    Security(&'static str),
    Code {
        code: i32,
        reason: &'static str,
        flags: i32,
    },
}

/// The activity resultTo names, as the services know its owner: the owner's uid and package. Its record is the [`Rec`] marked `source` in one of [`Target::tasks`].
#[derive(Debug, Clone, Copy)]
pub struct Source<'a> {
    pub uid: u32,
    pub package: &'a str,
    /// ActivityRecord.finishing: no result is owed to a finishing caller (ActivityStarter.java:1112).
    pub finishing: bool,
    /// The source owes its own caller a result (ActivityRecord.resultTo): what FORWARD_RESULT moves to the new record.
    pub owes: bool,
}

/// One startActivity call, as the binder interface delivers it.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    /// ActivityStarter's callingUid / callingPackage: what the permission, export and resolution checks run as. The caller's own, or the creator's of the PendingIntent a start is sent through.
    pub calling_uid: u32,
    pub calling_package: &'a str,
    /// realCallingUid: the uid of the process that made the call, whose activity `source` is and whose window shows a new Task. Equals `calling_uid` except for a PendingIntent's start (PendingIntentRecord.sendInner).
    pub real_calling_uid: u32,
    pub request_code: i32,
    pub flags: i32,
    /// The intent's explicit component: (package, class name). None for an implicit intent.
    pub component: Option<(&'a str, &'a str)>,
    /// resultTo's activity, when the caller's thread runs it. None: resultTo is null (a start from a non-activity Context) or names no record, e.g. a finished activity's token
    /// (ActivityRecord.isInAnyTask null, ActivityStarter.java:1106-1107): not an error, the start has no source and owes no result.
    pub source: Option<Source<'a>>,
}

impl Call<'_> {
    /// FLAG_ACTIVITY_FORWARD_RESULT with a source record: the source's result target moves to the new record (ActivityStarter.java:1123-1136).
    pub fn forwards(&self) -> bool {
        self.flags & FORWARD_RESULT != 0 && self.source.is_some()
    }

    /// The start has a result record (ActivityStarter.executeRequest, :1106-1136): forwarded, the source's own; else requestCode >= 0 and the source not finishing.
    pub fn result_requested(&self) -> bool {
        if self.forwards() {
            self.request_code < 0 && self.source.is_some_and(|s| s.owes)
        } else {
            self.request_code >= 0 && self.source.is_some_and(|s| !s.finishing)
        }
    }
}

/// One record of a Task, as the decision reads it, bottom -> top.
#[derive(Debug, Clone, Copy)]
pub struct Rec<'a> {
    /// The package whose activity it is: an activity's identity is its ComponentName (two apps' Tasks may hold a class of one name, e.g. a shared library's).
    pub package: &'a str,
    /// Its activity class.
    pub class: &'a str,
    /// ActivityRecord.finishing
    pub finishing: bool,
    /// The uid of the app whose activity it is (ActivityRecord.getUid): Task.isUidPresent.
    pub uid: u32,
    /// It is the start's source record.
    pub source: bool,
    /// ActivityRecord.launchMode (its ActivityInfo's)
    pub launch_mode: i32,
}

/// One Task, of any app, as the reuse search reads it (RootWindowContainer.findTask, findActivity).
#[derive(Debug, Clone, Copy)]
pub struct TaskView<'a> {
    /// Task.realActivity: the (package, class) of the activity that made the Task.
    pub real_activity: (&'a str, &'a str),
    /// Task.rootAffinity: its first root's taskAffinity; None for no affinity (`taskAffinity=""`), which matches nothing.
    pub root_affinity: Option<&'a str>,
    pub recs: &'a [Rec<'a>],
    /// Task.isSameIntentFilter (:1063): the start's intent filterEquals the Task's base intent (its root record's), read when the start's class is the Task's realActivity.
    pub same_intent: bool,
}

impl TaskView<'_> {
    /// Task.getRootActivity: the bottom record that is not finishing.
    fn root(&self) -> Option<&Rec<'_>> {
        self.recs.iter().find(|r| !r.finishing)
    }

    /// Task.getTopNonFinishingActivity.
    fn top(&self) -> Option<&Rec<'_>> {
        self.recs.iter().rev().find(|r| !r.finishing)
    }
}

/// The component's package's declaration of the class, and every Task.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub decl: Option<&'a Declared>,
    /// The caller holds `decl`'s permission (true when it names none). START_ANY_ACTIVITY is not read: signature|installer, no app holds it.
    pub holds_permission: bool,
    /// Every Task, in AOSP's search order: top Task first (before a focused Task is known, the newest first). The source's record is in one of them.
    pub tasks: &'a [TaskView<'a>],
    /// The background-activity-start verdict of the caller ([`Background::of`], the creator's or the PendingIntent sender's).
    pub background: Background,
}

/// The Task a start goes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Where {
    /// [`Target::tasks`]`[i]`: the reused Task, or the source's.
    Existing(usize),
    /// A new Task (computeTargetTask null -> setNewTask); always with [`Then::Push`].
    New,
}

/// What an accepted start does: in `task`, `finish` first, then `then`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub task: Where,
    /// Records the start finishes (indices into `task`'s records), in AOSP's order: clear-top top first (finishActivityAbove), clear-task bottom first (removeActivities).
    /// Each answers its own owed result RESULT_CANCELED.
    pub finish: Vec<usize>,
    pub then: Then,
    /// The new record is no-history (FLAG_ACTIVITY_NO_HISTORY or manifest noHistory).
    pub no_history: bool,
    /// false: FLAG_ACTIVITY_NO_USER_ACTION, the record the start covers pauses without onUserLeaveHint.
    pub user_leaving: bool,
    /// The owed result is answered RESULT_CANCELED before anything else: the launch flags have NEW_TASK at sendNewTaskResultRequestIfNeeded (ActivityStarter.java:2718), the intent's own or
    /// singleInstancePerTask's (:2703). singleTask's and singleInstance's NEW_TASK come later (computeLaunchingTaskFlags) and keep the result.
    pub cancel_result: bool,
    /// The existing Task is not the one in front: it comes to front (setTargetRootTaskIfNeeded, mMovedToFront), its window is raised.
    pub to_front: bool,
    /// A new Task takes the bounds of this one ([`inherits_bounds`]): the Task in front, of the same package.
    pub inherit_from: Option<usize>,
    /// A singleInstance started into its source's Task (a result is owed): the instance in another Task, (task, record), is destroyed (ActivityStarter.java:1964-1973).
    pub destroy_elsewhere: Option<(usize, usize)>,
}

/// DesktopModeLaunchParamsModifier.shouldInheritExistingTaskBounds (:153-163, flag inherit_task_bounds_for_trampoline_task_launches, default on): a singleTask, singleInstance or
/// singleInstancePerTask start with CLEAR_TASK or without MULTIPLE_TASK takes the bounds of the top Task of its package (a trampoline does not cascade).
pub fn inherits_bounds(launch_mode: i32, flags: i32) -> bool {
    matches!(
        launch_mode,
        LAUNCH_SINGLE_TASK | LAUNCH_SINGLE_INSTANCE | LAUNCH_SINGLE_INSTANCE_PER_TASK
    ) && (flags & CLEAR_TASK != 0 || flags & MULTIPLE_TASK == 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Then {
    /// A new record on top of the Task, owing the start's result.
    Push,
    /// No record and no intent: the found Task only comes to front (complyActivityFlags :2590-2596: the start's intent is the root's, as a launcher's "open" of a running app).
    Keep,
    /// The record `to` gets the intent (onNewIntent). `to_front`: moved to the top first (REORDER_TO_FRONT). `cancel`: the start's owed result is answered RESULT_CANCELED first
    /// (deliverToCurrentTopIfNeeded, :2469); false: recycleTask's reuse sends none, the result is never answered.
    Deliver {
        to: usize,
        to_front: bool,
        cancel: bool,
    },
}

impl Plan {
    /// The START code the call returns (recycleTask: a reuse moved to front is START_TASK_TO_FRONT).
    pub fn code(&self) -> i32 {
        match self.then {
            Then::Push => START_SUCCESS,
            Then::Keep | Then::Deliver { .. } if self.to_front => START_TASK_TO_FRONT,
            Then::Keep | Then::Deliver { .. } => START_DELIVERED_TO_TOP,
        }
    }
}

/// RootWindowContainer.findActivity (compareIntentFilters false): the top non-finishing record of `class` in any Task, as (task, record).
fn find_activity(tasks: &[TaskView<'_>], package: &str, class: &str) -> Option<(usize, usize)> {
    tasks.iter().enumerate().find_map(|(t, view)| {
        view.recs
            .iter()
            .rposition(|r| !r.finishing && r.package == package && r.class == class)
            .map(|r| (t, r))
    })
}

/// RootWindowContainer.findTask (:355-430): skip a Task whose top is singleInstance or that has no live record; a Task made by `class` wins at once, else the first Task whose
/// rootAffinity equals `affinity` (both present; documents are not modelled).
fn find_task(
    tasks: &[TaskView<'_>],
    component: (&str, &str),
    affinity: Option<&str>,
) -> Option<usize> {
    let mut candidate = None;
    for (i, view) in tasks.iter().enumerate() {
        if view
            .top()
            .is_none_or(|top| top.launch_mode == LAUNCH_SINGLE_INSTANCE)
        {
            continue;
        }
        if view.real_activity == component {
            return Some(i);
        }
        if candidate.is_none() && view.root_affinity.is_some() && view.root_affinity == affinity {
            candidate = Some(i);
        }
    }
    candidate
}

fn refused(code: i32, reason: &'static str, flags: i32) -> Refusal {
    atl_diag::refused(INTERFACE, &format!("startActivity ({reason})"));
    Refusal::Code {
        code,
        reason,
        flags,
    }
}

/// Decides one start (ActivityStarter.executeRequest's checks, then startActivityInner's order). Ok: the declaration of the activity to start and what to do in the Task.
pub fn decide<'a>(call: &Call<'_>, target: Target<'a>) -> Result<(&'a Declared, Plan), Refusal> {
    // resultTo must be an activity of the process that made the call (a PendingIntent's start is made as its creator, so not the calling uid)
    if let Some(source) = call.source
        && source.uid != call.real_calling_uid
    {
        return Err(Refusal::Security("resultTo is not the caller's activity"));
    }
    if call.forwards() && call.request_code >= 0 {
        return Err(refused(
            START_FORWARD_AND_REQUEST_CONFLICT,
            "FORWARD_RESULT with a request code",
            FORWARD_RESULT,
        ));
    }
    let Some((package, class)) = call.component else {
        return Err(refused(
            START_INTENT_NOT_RESOLVED,
            "implicit intent (no activity matches)",
            0,
        ));
    };
    let cross = package != call.calling_package;
    if cross {
        // checkStartAnyActivityPermission -> checkComponentPermission (ActivityTaskSupervisor.java:1167-1212, ActivityManager.checkComponentPermission): root / system and the owner's
        // uid pass; else !exported -> denied; else a named permission the caller lacks -> denied. A denial throws SecurityException (Instrumentation: START_PERMISSION_DENIED)
        if let Some(d) = target.decl.filter(|d| d.name == class)
            && call.calling_uid != 0
            && call.calling_uid != SYSTEM_UID
            && call.calling_uid != d.uid
        {
            if !d.exported {
                return Err(Refusal::Security(
                    "Permission Denial: starting an activity not exported from its uid",
                ));
            }
            if !target.holds_permission {
                return Err(Refusal::Security(
                    "Permission Denial: starting an activity requires its permission",
                ));
            }
        }
        // URI grants (FLAG_GRANT_READ / WRITE / PERSISTABLE / PREFIX) are not recorded yet: the start is not refused, the bits are counted (uri-grants S6)
        if call.flags & GRANT_URI_BITS != 0 {
            atl_diag::answered(
                INTERFACE,
                "startActivity of another package with FLAG_GRANT_* (URI grants not recorded)",
            );
        }
    }
    let Some(decl) = target.decl.filter(|d| d.name == class) else {
        return Err(refused(
            START_CLASS_NOT_FOUND,
            "class not declared by the package",
            0,
        ));
    };
    let mode = decl.launch_mode;
    let single_task = mode == LAUNCH_SINGLE_TASK;
    let single_instance = mode == LAUNCH_SINGLE_INSTANCE;
    let per_task = mode == LAUNCH_SINGLE_INSTANCE_PER_TASK;
    // the source's record: (its Task, its index there)
    let source_at = call.source.and_then(|_| {
        target
            .tasks
            .iter()
            .enumerate()
            .find_map(|(t, view)| view.recs.iter().position(|r| r.source).map(|r| (t, r)))
    });
    if call.source.is_some() && source_at.is_none() {
        return Err(refused(START_CANCELED, "no task to start into", 0));
    }
    // setInitialState (ActivityStarter.java:2703): singleInstancePerTask adds NEW_TASK before sendNewTaskResultRequestIfNeeded (:2718) cancels the owed result for NEW_TASK
    let mut flags = call.flags | if per_task { NEW_TASK } else { 0 };
    let cancel_result = call.result_requested() && flags & NEW_TASK != 0;
    let owed = call.result_requested() && !cancel_result;
    // computeLaunchingTaskFlags (:2905-2930), after the cancel, so singleTask and singleInstance keep their result: no source -> NEW_TASK is forced ("startActivity called from
    // non-Activity context"); a singleInstance source, singleInstance and singleTask imply it
    let source_single_instance = source_at
        .is_some_and(|(t, r)| target.tasks[t].recs[r].launch_mode == LAUNCH_SINGLE_INSTANCE);
    if call.source.is_none() || source_single_instance || single_instance || single_task {
        flags |= NEW_TASK;
    }
    let unmodelled = flags & !(MODELLED | IGNORED);
    if unmodelled != 0 {
        return Err(refused(
            START_CANCELED,
            "intent flags not modelled",
            unmodelled,
        ));
    }
    let new_task = flags & NEW_TASK != 0;
    // computeLaunchingTaskFlags :2931-2939 drops LAUNCH_ADJACENT without NEW_TASK or a source; with both it asks for a task beside the source's
    if flags & LAUNCH_ADJACENT != 0 && new_task && call.source.is_some() {
        return Err(refused(
            START_CANCELED,
            "LAUNCH_ADJACENT with NEW_TASK (a task beside is not modelled)",
            LAUNCH_ADJACENT,
        ));
    }
    // resolveReusableTask (:2972-3012): NEW_TASK without MULTIPLE_TASK, or singleInstance / singleTask, and no result still owed. singleInstance looks for its instance anywhere
    // (findActivity), the rest for a Task (findTask); singleInstancePerTask drops a Task whose root is another activity
    let search =
        (new_task && flags & MULTIPLE_TASK == 0 || single_instance || single_task) && !owed;
    let reused = if !search {
        None
    } else if single_instance {
        find_activity(target.tasks, package, class).map(|(t, _)| t)
    } else {
        find_task(
            target.tasks,
            (package, class),
            decl.task_affinity.as_deref(),
        )
    }
    .filter(|&t| {
        !per_task
            || target.tasks[t]
                .root()
                .is_some_and(|r| r.package == package && r.class == class)
    });
    // computeTargetTask (:2161-2185): no result owed and NEW_TASK -> a new Task; else the source's
    let task = match (reused, source_at) {
        (Some(t), _) => Where::Existing(t),
        (None, _) if new_task && !owed => Where::New,
        (None, Some((t, _))) => Where::Existing(t),
        (None, None) => return Err(refused(START_CANCELED, "no task to start into", 0)),
    };
    // isAllowedToStart (:2245-2249), before the flags are complied with: a blocked background start (BAL_BLOCK; default_background_activity_starts_enabled is false, so handleBackgroundActivityAbort
    // aborts) into a new Task or a Task with no activity of the calling uid is START_ABORTED. Into the uid's own Task it goes on, but the Task is not moved to front (:2833-2836 MOVE_TO_FRONT_AVOID_LEGACY;
    // its mDoResume = false is not modelled: the records of a uid with no visible activity are stopped, so a Task of its own is not resumed by the push either)
    let mut avoid_front = false;
    match target.background {
        Background::Allowed(why) => {
            atl_diag::answered(
                INTERFACE,
                &format!("startActivity background check allowed ({why})"),
            );
        }
        Background::Blocked => {
            let uid_present = match task {
                Where::New => false,
                Where::Existing(t) => target.tasks[t]
                    .recs
                    .iter()
                    .any(|r| r.uid == call.calling_uid),
            };
            if !uid_present {
                let why =
                    "background activity start blocked (the calling uid has no visible activity)";
                atl_diag::refused(INTERFACE, &format!("startActivity ({why})"));
                return Err(Refusal::Aborted(why));
            }
            atl_diag::answered(
                INTERFACE,
                "startActivity background check blocked, into the caller's own Task: not brought to front",
            );
            avoid_front = true;
        }
    }
    // complyActivityFlags :2493-2497 resets only a reused task
    if reused.is_some() && flags & RESET_TASK_IF_NEEDED != 0 {
        return Err(refused(
            START_CANCELED,
            "RESET_TASK_IF_NEEDED on a reused task (task reset is not modelled)",
            RESET_TASK_IF_NEEDED,
        ));
    }
    if call.source.is_none() {
        atl_diag::answered(INTERFACE, "startActivity with no source activity");
    }
    // the Task in front: the source's (the user acts in it), else the top of the search order
    let front = source_at
        .map(|(t, _)| t)
        .or((!target.tasks.is_empty()).then_some(0));
    let mut plan = match task {
        Where::Existing(t) => {
            let view = &target.tasks[t];
            // only a Task the search found comes to front without a record (mAddingToTask: a start into the source's own Task adds one)
            let same_root = reused.is_some() && view.same_intent;
            comply(owed, flags, (package, decl), view.recs, same_root)
        }
        Where::New => Plan {
            task,
            finish: Vec::new(),
            then: Then::Push,
            no_history: false,
            user_leaving: true,
            cancel_result,
            to_front: false,
            // "the top Task of its package": a Task of another app's gives no bounds
            inherit_from: front.filter(|&t| {
                inherits_bounds(mode, flags) && target.tasks[t].real_activity.0 == package
            }),
            destroy_elsewhere: None,
        },
    };
    plan.task = task;
    plan.cancel_result = cancel_result;
    plan.no_history = flags & NO_HISTORY != 0 || decl.no_history;
    plan.user_leaving = flags & NO_USER_ACTION == 0;
    if let Where::Existing(t) = task {
        plan.to_front = Some(t) != front;
        // :1964-1973: a singleInstance put into its source's Task removes the instance in another Task
        if single_instance && source_at.is_some_and(|(s, _)| s == t) {
            plan.destroy_elsewhere = target.tasks.iter().enumerate().find_map(|(o, view)| {
                (o != t)
                    .then(|| {
                        view.recs
                            .iter()
                            .rposition(|r| !r.finishing && r.package == package && r.class == class)
                    })
                    .flatten()
                    .map(|r| (o, r))
            });
        }
    }
    if avoid_front {
        plan.to_front = false;
        if let Then::Deliver { to_front, .. } = &mut plan.then {
            *to_front = false;
        }
    }
    Ok((decl, plan))
}

/// complyActivityFlags (ActivityStarter.java:2490-2611) on an existing Task, then deliverToCurrentTopIfNeeded (:2441-2484) when the start still adds a record. `owed`: a result is
/// still owed. The fields past `then` are the caller's.
fn comply(
    owed: bool,
    flags: i32,
    (package, decl): (&str, &Declared),
    task: &[Rec<'_>],
    same_root: bool,
) -> Plan {
    let class = decl.name.as_str();
    let is = |r: &Rec<'_>| r.package == package && r.class == class;
    let live = |i: &usize| !task[*i].finishing;
    // Task.findActivityInHistory: the newest non-finishing record of the class
    let newest = task.iter().rposition(|r| !r.finishing && is(r));
    let single_top = flags & SINGLE_TOP != 0 || decl.launch_mode == LAUNCH_SINGLE_TOP;
    let mut finish: Vec<usize> = Vec::new();
    let mut then = None;
    if flags & (NEW_TASK | CLEAR_TASK) == NEW_TASK | CLEAR_TASK {
        // performClearTaskForReuse -> removeActivities: every record, bottom first; the new record becomes the root
        finish = (0..task.len()).filter(live).collect();
    } else if flags & CLEAR_TOP != 0
        || matches!(
            decl.launch_mode,
            LAUNCH_SINGLE_TASK | LAUNCH_SINGLE_INSTANCE | LAUNCH_SINGLE_INSTANCE_PER_TASK
        )
    {
        // Task.clearTopActivities: above r top first; a standard r without SINGLE_TOP finishes too and a new one is pushed, else r gets the intent
        if let Some(r) = newest {
            finish = (r + 1..task.len()).rev().filter(live).collect();
            if decl.launch_mode == LAUNCH_MODE_STANDARD && flags & SINGLE_TOP == 0 {
                finish.push(r);
            } else {
                then = Some(Then::Deliver {
                    to: r,
                    to_front: false,
                    cancel: false,
                });
            }
        }
    } else if flags & REORDER_TO_FRONT != 0 {
        then = newest.map(|r| Then::Deliver {
            to: r,
            to_front: true,
            cancel: false,
        });
    } else if task.first().is_some_and(is) {
        // the Task's root component (realActivity): singleTop with it on top and no result -> the intent to the top; else the root's own intent only brings the Task to front
        // (:2590-2596), another intent adds a record
        let top = task.iter().rposition(|r| !r.finishing);
        if let Some(t) = top.filter(|&t| single_top && is(&task[t]) && !owed) {
            then = Some(Then::Deliver {
                to: t,
                to_front: false,
                cancel: false,
            });
        } else if same_root {
            then = Some(Then::Keep);
        }
    }
    let then = then.unwrap_or_else(|| {
        // topRunningNonDelayedActivityLocked(mNotTop): PREVIOUS_IS_TOP leaves the source out (:2793)
        let skip_source = flags & PREVIOUS_IS_TOP != 0;
        let top = (0..task.len()).rev().find(|i| {
            !task[*i].finishing && !finish.contains(i) && !(skip_source && task[*i].source)
        });
        match top {
            Some(t) if single_top && is(&task[t]) => Then::Deliver {
                to: t,
                to_front: false,
                cancel: true,
            },
            _ => Then::Push,
        }
    });
    Plan {
        task: Where::New,
        finish,
        then,
        no_history: false,
        user_leaving: true,
        cancel_result: false,
        to_front: false,
        inherit_from: None,
        destroy_elsewhere: None,
    }
}

/// A start with no caller app thread (ActivityTaskManagerService.startActivityAsUser with caller null: `am start`, a home screen). The uid must hold START_ANY_ACTIVITY, which only
/// the system and shell uids are given here (ActivityTaskSupervisor.checkStartAnyActivityPermission; fail-closed: any other uid is a SecurityException). Accepted: the explicit
/// launcher activity of an installed package whose process is not running, with NEW_TASK (ContextImpl.startActivity requires it outside an activity): its process is started and the
/// activity launched on attach (ActivityTaskManagerService.startProcessAsync -> realStartActivityLocked), in a new task. Refused: a running process (bringing its task to front is not
/// modelled), another class, flags other than NEW_TASK.
pub fn check_shell(
    calling_uid: u32,
    flags: i32,
    component: Option<(&str, &str)>,
    launcher: Option<&str>,
    running: bool,
) -> Result<(), Refusal> {
    if calling_uid != SYSTEM_UID && calling_uid != SHELL_UID {
        return Err(Refusal::Security("startActivity: no caller app thread"));
    }
    let Some((_, class)) = component else {
        return Err(refused(
            START_INTENT_NOT_RESOLVED,
            "implicit intent (intent filters are not modelled)",
            0,
        ));
    };
    let Some(launcher) = launcher else {
        return Err(refused(
            START_CLASS_NOT_FOUND,
            "package not installed or without launcher",
            0,
        ));
    };
    if class != launcher {
        return Err(refused(
            START_CANCELED,
            "shell start of a class other than the launcher",
            0,
        ));
    }
    if flags != NEW_TASK {
        return Err(refused(
            START_CANCELED,
            "shell start without NEW_TASK alone",
            flags & !NEW_TASK,
        ));
    }
    if running {
        return Err(refused(
            START_CANCELED,
            "shell start of a running process (task to front not modelled)",
            0,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = "org.example.app";
    const UID: u32 = 10_123;
    const MAIN: &str = "org.example.app.MainActivity";
    const SPLASH: &str = "org.example.app.SplashActivity";
    const OTHER_PACKAGE: &str = "org.example.other";

    /// A standard activity in the package's process, no affinity written (the parse fills both with the package's).
    fn decl(name: &str) -> Declared {
        Declared {
            name: name.to_owned(),
            launch_mode: LAUNCH_MODE_STANDARD,
            process: Some(PACKAGE.to_owned()),
            task_affinity: Some(PACKAGE.to_owned()),
            no_history: false,
            permission: None,
            exported: false,
            uid: UID,
        }
    }

    fn source() -> Source<'static> {
        Source {
            uid: UID,
            package: PACKAGE,
            finishing: false,
            owes: false,
        }
    }

    /// A start from Splash of the package's own Main: the call every test below changes one field of.
    fn call<'a>() -> Call<'a> {
        Call {
            calling_uid: UID,
            calling_package: PACKAGE,
            real_calling_uid: UID,
            request_code: -1,
            flags: 0,
            component: Some((PACKAGE, MAIN)),
            source: Some(source()),
        }
    }

    /// The Task [Splash (source, top)].
    const SPLASH_TASK: &[Rec<'static>] = &[Rec {
        package: PACKAGE,
        class: SPLASH,
        finishing: false,
        uid: UID,
        source: true,
        launch_mode: LAUNCH_MODE_STANDARD,
    }];

    /// A Task of the package affinity made by its bottom record.
    fn view<'a>(recs: &'a [Rec<'a>]) -> TaskView<'a> {
        TaskView {
            real_activity: recs.first().map_or(("", ""), |r| (r.package, r.class)),
            same_intent: false,
            root_affinity: Some(PACKAGE),
            recs,
        }
    }

    /// The caller with the one Task `task` (leaked: a test's views must outlive the call).
    fn target<'a>(main: &'a Declared, task: &'a [Rec<'a>]) -> Target<'a> {
        targets(main, Box::leak(Box::new([view(task)])))
    }

    fn targets<'a>(main: &'a Declared, tasks: &'a [TaskView<'a>]) -> Target<'a> {
        Target {
            decl: Some(main),
            holds_permission: true,
            tasks,
            background: Background::Allowed("test"),
        }
    }

    fn code_of(r: Result<(&Declared, Plan), Refusal>) -> Refusal {
        match r {
            Err(refusal) => refusal,
            Ok((d, _)) => panic!("accepted {}, refusal expected", d.name),
        }
    }

    fn plan_of(r: Result<(&Declared, Plan), Refusal>) -> Plan {
        r.expect("accepted").1
    }

    /// A push into the one Task, which is in front.
    fn push() -> Plan {
        Plan {
            task: Where::Existing(0),
            finish: Vec::new(),
            then: Then::Push,
            no_history: false,
            user_leaving: true,
            cancel_result: false,
            to_front: false,
            inherit_from: None,
            destroy_elsewhere: None,
        }
    }

    /// A push into a new Task.
    fn new_task(inherit_from: Option<usize>) -> Plan {
        Plan {
            task: Where::New,
            inherit_from,
            ..push()
        }
    }

    fn deliver(to: usize, to_front: bool, cancel: bool) -> Then {
        Then::Deliver {
            to,
            to_front,
            cancel,
        }
    }

    fn canceled(reason: &'static str, flags: i32) -> Refusal {
        Refusal::Code {
            code: START_CANCELED,
            reason,
            flags,
        }
    }

    #[test]
    fn accepts_an_explicit_start_in_the_callers_task() {
        let main = decl(MAIN);
        let (accepted, plan) = decide(&call(), target(&main, SPLASH_TASK)).expect("accepted");
        assert_eq!(accepted.name, MAIN);
        assert_eq!(plan, push());
        assert_eq!(plan.code(), START_SUCCESS);
    }

    /// The shell start: system / shell uid only, the launcher only, NEW_TASK alone, a process not running.
    #[test]
    fn shell_starts_only_a_dead_packages_launcher() {
        let ok = |uid, flags, class, running| {
            check_shell(uid, flags, Some((PACKAGE, class)), Some(MAIN), running)
        };
        let canceled_code = |r: Result<(), Refusal>| {
            matches!(
                r,
                Err(Refusal::Code {
                    code: START_CANCELED,
                    ..
                })
            )
        };
        assert_eq!(ok(SHELL_UID, NEW_TASK, MAIN, false), Ok(()));
        assert_eq!(ok(SYSTEM_UID, NEW_TASK, MAIN, false), Ok(()));
        assert!(matches!(
            ok(UID, NEW_TASK, MAIN, false),
            Err(Refusal::Security(_))
        ));
        assert!(canceled_code(ok(SHELL_UID, NEW_TASK, MAIN, true)));
        assert!(canceled_code(ok(SHELL_UID, NEW_TASK, SPLASH, false)));
        assert!(canceled_code(ok(SHELL_UID, 0, MAIN, false)));
        assert!(matches!(
            check_shell(SHELL_UID, NEW_TASK, Some((PACKAGE, MAIN)), None, false),
            Err(Refusal::Code {
                code: START_CLASS_NOT_FOUND,
                ..
            })
        ));
    }

    #[test]
    fn accepts_new_task_into_the_callers_affinity() {
        let main = decl(MAIN);
        let c = Call {
            flags: NEW_TASK,
            ..call()
        };
        assert_eq!(plan_of(decide(&c, target(&main, SPLASH_TASK))), push());
    }

    /// findTask matches the declared affinity against the Task's rootAffinity: equal -> that Task.
    #[test]
    fn accepts_a_declared_affinity_that_matches_the_task() {
        let mut main = decl(MAIN);
        main.task_affinity = Some("org.example.tasks".to_owned());
        let c = Call {
            flags: NEW_TASK,
            ..call()
        };
        let tasks = [TaskView {
            root_affinity: Some("org.example.tasks"),
            ..view(SPLASH_TASK)
        }];
        assert_eq!(plan_of(decide(&c, targets(&main, &tasks))), push());
    }

    /// resultTo null or naming no record, with a request code and no NEW_TASK in the intent: ActivityStarter.executeRequest leaves sourceRecord and resultRecord null (:1104-1120, no error),
    /// computeLaunchingTaskFlags forces NEW_TASK (:2910-2918), findTask finds the caller's Task of the package affinity and a standard activity of another class is added on top
    /// (:2597-2602, recycleTask :2398-2402 START_SUCCESS): a push, no result owed.
    #[test]
    fn a_start_with_no_source_goes_into_its_affinitys_task() {
        let main = decl(MAIN);
        let c = Call {
            source: None,
            request_code: 7,
            ..call()
        };
        assert!(!c.result_requested());
        assert_eq!(plan_of(decide(&c, target(&main, SPLASH_TASK))), push());
    }

    /// No source and no Task of the activity's affinity: computeTargetTask returns null -> a new Task (setNewTask), START_SUCCESS. No Task to inherit from.
    #[test]
    fn a_start_with_no_source_and_no_affinity_task_makes_a_new_task() {
        let main = decl(MAIN);
        let c = Call {
            source: None,
            ..call()
        };
        let plan = plan_of(decide(&c, targets(&main, &[])));
        assert_eq!(plan, new_task(None));
        assert_eq!(plan.code(), START_SUCCESS);
    }

    /// The forced NEW_TASK with MULTIPLE_TASK skips the reuse search (resolveReusableTask :2972): a new Task beside the affinity's.
    #[test]
    fn a_start_with_no_source_and_multiple_task_makes_a_new_task() {
        let main = decl(MAIN);
        let c = Call {
            source: None,
            flags: MULTIPLE_TASK,
            ..call()
        };
        assert_eq!(
            plan_of(decide(&c, target(&main, SPLASH_TASK))),
            new_task(None)
        );
    }

    #[test]
    fn a_source_of_another_uid_is_a_security_error() {
        let main = decl(MAIN);
        let c = Call {
            source: Some(Source {
                uid: UID + 1,
                ..source()
            }),
            ..call()
        };
        assert!(matches!(
            code_of(decide(&c, target(&main, SPLASH_TASK))),
            Refusal::Security(_)
        ));
    }

    /// A PendingIntent's start (PendingIntentRecord.sendInner): made by the sender (UID, the source's), as the creator (CREATOR_UID, calling): the export check runs as the creator, so the creator's own
    /// non-exported activity starts in the sender's Task; the sender's own start of it is refused. A new Task of it is refused (the Task's host is another uid's process).
    #[test]
    fn a_pending_intent_start_runs_as_its_creator() {
        const CREATOR_UID: u32 = UID + 2;
        let hidden = Declared {
            exported: false,
            uid: CREATOR_UID,
            ..decl(MAIN)
        };
        let component = Some((OTHER_PACKAGE, MAIN));
        let as_creator = Call {
            calling_uid: CREATOR_UID,
            calling_package: OTHER_PACKAGE,
            component,
            ..call()
        };
        assert_eq!(
            plan_of(decide(&as_creator, target(&hidden, SPLASH_TASK))),
            push()
        );
        let as_sender = Call {
            calling_uid: UID,
            calling_package: PACKAGE,
            component,
            ..call()
        };
        assert!(matches!(
            code_of(decide(&as_sender, target(&hidden, SPLASH_TASK))),
            Refusal::Security(m) if m.contains("not exported")
        ));
        let in_new_task = Call {
            flags: NEW_TASK,
            ..as_creator
        };
        let own_affinity = Declared {
            task_affinity: Some(OTHER_PACKAGE.to_owned()),
            ..hidden
        };
        assert_eq!(
            plan_of(decide(&in_new_task, target(&own_affinity, SPLASH_TASK))),
            new_task(None)
        );
    }

    /// No result is owed to a plain start (request code -1), nor to a source that is finishing (ActivityStarter.java:1112-1119); one is for a request code.
    #[test]
    fn owes_a_result_for_a_request_code_from_a_live_source() {
        assert!(!call().result_requested());
        let asked = Call {
            request_code: 7,
            ..call()
        };
        assert!(asked.result_requested());
        let finishing = Call {
            source: Some(Source {
                finishing: true,
                ..source()
            }),
            ..asked
        };
        assert!(!finishing.result_requested());
        let main = decl(MAIN);
        assert_eq!(
            plan_of(decide(&finishing, target(&main, SPLASH_TASK))),
            push()
        );
    }

    /// FORWARD_RESULT: the result requested is the source's own (owes), never with a request code (-93 before anything else, ActivityStarter.java:1126-1128).
    #[test]
    fn forward_result_moves_the_sources_result_and_refuses_a_request_code() {
        let main = decl(MAIN);
        let forward = Call {
            flags: FORWARD_RESULT,
            source: Some(Source {
                owes: true,
                ..source()
            }),
            ..call()
        };
        assert!(forward.forwards());
        assert!(forward.result_requested());
        assert_eq!(
            plan_of(decide(&forward, target(&main, SPLASH_TASK))),
            push()
        );
        let owes_nothing = Call {
            source: Some(source()),
            ..forward
        };
        assert!(!owes_nothing.result_requested());
        let with_code = Call {
            request_code: 4,
            ..forward
        };
        assert_eq!(
            code_of(decide(&with_code, target(&main, SPLASH_TASK))),
            Refusal::Code {
                code: START_FORWARD_AND_REQUEST_CONFLICT,
                reason: "FORWARD_RESULT with a request code",
                flags: FORWARD_RESULT
            }
        );
        // with no source the flag forwards nothing (sourceRecord null, :1123)
        let no_source = Call {
            source: None,
            ..forward
        };
        assert!(!no_source.forwards());
    }

    /// An explicit NEW_TASK cancels the result before the reuse decision (ActivityStarter.java:2718), so the reuse search runs and finds the affinity's Task.
    #[test]
    fn an_explicit_new_task_cancels_the_result_before_the_reuse() {
        let main = decl(MAIN);
        let c = Call {
            request_code: 7,
            flags: NEW_TASK,
            ..call()
        };
        let plan = plan_of(decide(&c, target(&main, SPLASH_TASK)));
        assert_eq!(
            plan,
            Plan {
                cancel_result: true,
                ..push()
            }
        );
    }

    #[test]
    fn refuses_an_implicit_intent_with_intent_not_resolved() {
        let main = decl(MAIN);
        let c = Call {
            component: None,
            ..call()
        };
        assert_eq!(
            code_of(decide(&c, target(&main, SPLASH_TASK))),
            Refusal::Code {
                code: START_INTENT_NOT_RESOLVED,
                reason: "implicit intent (no activity matches)",
                flags: 0
            }
        );
    }

    /// ActivityStarter.startActivityInner for another package's activity (same uid: no export check) in the source's Task: a push, its process the declaration's (activity_task).
    #[test]
    fn another_packages_activity_of_the_callers_uid_is_pushed_on_the_source_task() {
        let main = decl(MAIN);
        let c = Call {
            component: Some((OTHER_PACKAGE, MAIN)),
            ..call()
        };
        assert_eq!(plan_of(decide(&c, target(&main, SPLASH_TASK))), push());
    }

    /// NEW_TASK of another package's activity of another affinity: a new Task (startActivityInner: resolveReusableTask finds none).
    #[test]
    fn another_packages_activity_in_a_new_task_makes_its_own() {
        let mut main = decl(MAIN);
        main.task_affinity = Some(OTHER_PACKAGE.to_owned());
        let c = Call {
            flags: NEW_TASK,
            component: Some((OTHER_PACKAGE, MAIN)),
            ..call()
        };
        assert_eq!(
            plan_of(decide(&c, target(&main, SPLASH_TASK))),
            new_task(None)
        );
    }

    /// The other app's running Task, found by its realActivity (a ComponentName: the caller's Task of a class of the same name does not match): the root's own intent only brings it to
    /// front (recycleTask START_TASK_TO_FRONT, no record); another intent (extras do not count) adds a record; its singleTop top gets the intent.
    #[test]
    fn another_apps_running_task_is_reused() {
        let mut main = decl(MAIN);
        main.task_affinity = Some(OTHER_PACKAGE.to_owned());
        let c = Call {
            flags: NEW_TASK,
            component: Some((OTHER_PACKAGE, MAIN)),
            ..call()
        };
        let theirs = [Rec {
            package: OTHER_PACKAGE,
            uid: UID + 1,
            ..rec(MAIN, LAUNCH_MODE_STANDARD, false)
        }];
        let own = [rec(MAIN, LAUNCH_MODE_STANDARD, true)];
        let tasks = |same_intent| {
            [
                TaskView {
                    root_affinity: Some(PACKAGE),
                    ..view(&own)
                },
                TaskView {
                    root_affinity: Some(OTHER_PACKAGE),
                    same_intent,
                    ..view(&theirs)
                },
            ]
        };
        let (_, plan) = decide(&c, targets(&main, &tasks(true))).expect("started");
        assert_eq!(
            (plan.task, plan.then, plan.to_front, plan.code()),
            (Where::Existing(1), Then::Keep, true, START_TASK_TO_FRONT)
        );
        let (_, plan) = decide(&c, targets(&main, &tasks(false))).expect("started");
        assert_eq!(
            (plan.task, plan.then, plan.code()),
            (Where::Existing(1), Then::Push, START_SUCCESS)
        );
        let top = Call {
            flags: NEW_TASK | SINGLE_TOP,
            ..c
        };
        let (_, plan) = decide(&top, targets(&main, &tasks(true))).expect("started");
        assert_eq!(
            plan.then,
            Then::Deliver {
                to: 0,
                to_front: false,
                cancel: false
            }
        );
    }

    /// checkStartAnyActivityPermission (ActivityTaskSupervisor.java:1167-1212) for another uid's activity: REBOOT-shaped (exported, permission not held) and not exported -> SecurityException;
    /// exported + held passes the check and is started.
    #[test]
    fn another_uids_activity_checks_export_and_permission_first() {
        // any uid but the caller's, root's and system's
        const OTHER_UID: u32 = UID + 1;
        let c = Call {
            component: Some((OTHER_PACKAGE, MAIN)),
            ..call()
        };
        let shutdown = Declared {
            permission: Some("android.permission.SHUTDOWN".to_owned()),
            exported: true,
            uid: OTHER_UID,
            ..decl(MAIN)
        };
        let hidden = Declared {
            exported: false,
            ..shutdown.clone()
        };
        for (d, held, want) in [
            (&shutdown, false, "requires its permission"),
            (&hidden, true, "not exported"),
        ] {
            let t = Target {
                holds_permission: held,
                ..target(d, SPLASH_TASK)
            };
            assert!(
                matches!(code_of(decide(&c, t)), Refusal::Security(m) if m.contains(want)),
                "{want}"
            );
        }
        assert_eq!(plan_of(decide(&c, target(&shutdown, SPLASH_TASK))), push());
    }

    #[test]
    fn refuses_a_class_the_package_does_not_declare_with_class_not_found() {
        let splash = decl(SPLASH);
        let not_found = Refusal::Code {
            code: START_CLASS_NOT_FOUND,
            reason: "class not declared by the package",
            flags: 0,
        };
        assert_eq!(
            code_of(decide(&call(), target(&splash, SPLASH_TASK))),
            not_found
        );
        let none = Target {
            decl: None,
            ..target(&splash, SPLASH_TASK)
        };
        assert_eq!(code_of(decide(&call(), none)), not_found);
    }

    /// An activity of another declared process is started (its process is the lifecycle's concern, not a refusal).
    #[test]
    fn an_activity_of_another_process_is_pushed() {
        let mut remote = decl(MAIN);
        remote.process = Some(format!("{PACKAGE}:remote"));
        assert_eq!(
            plan_of(decide(&call(), target(&remote, SPLASH_TASK))),
            push()
        );
    }

    /// CTS newTask/test-4 shape: NEW_TASK of another affinity finds no Task -> a new one; without NEW_TASK it joins the source's Task (newTask/test-3: [TaskAffinity1 Regular]).
    #[test]
    fn new_task_into_another_affinity_makes_a_new_task() {
        let mut main = decl(MAIN);
        main.task_affinity = Some("org.example.tasks".to_owned());
        let c = Call {
            flags: NEW_TASK,
            ..call()
        };
        assert_eq!(
            plan_of(decide(&c, target(&main, SPLASH_TASK))),
            new_task(None)
        );
        assert_eq!(plan_of(decide(&call(), target(&main, SPLASH_TASK))), push());
    }

    fn rec(class: &'static str, mode: i32, source: bool) -> Rec<'static> {
        Rec {
            package: PACKAGE,
            class,
            finishing: false,
            uid: UID,
            source,
            launch_mode: mode,
        }
    }

    /// The multi-Task rows of plan S1 (ActivityStarter computeLaunchingTaskFlags / resolveReusableTask / computeTargetTask, RootWindowContainer findTask / findActivity). Search order:
    /// the newest Task first. A = the opener (standard, package affinity), S = singleInstance, P = singleInstancePerTask, E = `taskAffinity=""`.
    #[test]
    fn tasks_are_chosen_as_aosp_chooses_them() {
        const A: &str = "org.example.app.A";
        const S: &str = "org.example.app.S";
        const P: &str = "org.example.app.P";
        const E: &str = "org.example.app.E";
        let opener = [rec(A, LAUNCH_MODE_STANDARD, true)];
        let only_opener = [view(&opener)];
        let start = |class: &'static str| Call {
            component: Some((PACKAGE, class)),
            ..call()
        };
        let si = activity(S, LAUNCH_SINGLE_INSTANCE);
        let pt = activity(P, LAUNCH_SINGLE_INSTANCE_PER_TASK);

        // singleInstance from A: NEW_TASK implied, findActivity finds none -> a new Task that inherits A's bounds (trampoline)
        let plan = plan_of(decide(&start(S), targets(&si, &only_opener)));
        assert_eq!(plan, new_task(Some(0)));

        // singleInstance again, its instance in the newer Task: that Task, the intent to it, brought to front (START_TASK_TO_FRONT)
        let s_task = [rec(S, LAUNCH_SINGLE_INSTANCE, false)];
        let opener_back = [rec(A, LAUNCH_MODE_STANDARD, true)];
        let two = [view(&s_task), view(&opener_back)];
        let plan = plan_of(decide(&start(S), targets(&si, &two)));
        assert_eq!(
            (plan.task, plan.then, plan.to_front, plan.code()),
            (
                Where::Existing(0),
                deliver(0, false, false),
                true,
                START_TASK_TO_FRONT
            )
        );

        // singleInstance for a result: NEW_TASK comes after the cancel, the owed result blocks the search -> the source's Task, result kept, the other instance destroyed (:1964)
        let for_result = Call {
            request_code: 7,
            ..start(S)
        };
        let plan = plan_of(decide(&for_result, targets(&si, &two)));
        assert_eq!(
            (
                plan.task,
                plan.then,
                plan.cancel_result,
                plan.destroy_elsewhere
            ),
            (Where::Existing(1), Then::Push, false, Some((0, 0)))
        );

        // a standard start from a singleInstance source: NEW_TASK implied (:2919), findTask skips the singleInstance Task, takes the package-affinity Task, brings it to front
        let s_source = [rec(S, LAUNCH_SINGLE_INSTANCE, true)];
        let a_back = [rec(A, LAUNCH_MODE_STANDARD, false)];
        let from_si = [view(&s_source), view(&a_back)];
        let r = decl(MAIN);
        let plan = plan_of(decide(&call(), targets(&r, &from_si)));
        assert_eq!(
            (plan.task, plan.then, plan.to_front, plan.code()),
            (Where::Existing(1), Then::Push, true, START_SUCCESS)
        );

        // taskAffinity "": no rootAffinity matches, not even another "" -> a new Task each time
        let mut e = activity(E, LAUNCH_MODE_STANDARD);
        e.task_affinity = None;
        let new_task_flag = |class| Call {
            flags: NEW_TASK,
            ..start(class)
        };
        assert_eq!(
            plan_of(decide(&new_task_flag(E), targets(&e, &only_opener))).task,
            Where::New
        );
        let e_source = [rec(E, LAUNCH_MODE_STANDARD, true)];
        let e_task = [TaskView {
            root_affinity: None,
            ..view(&e_source)
        }];
        let mut e2 = activity(MAIN, LAUNCH_MODE_STANDARD);
        e2.task_affinity = None;
        assert_eq!(
            plan_of(decide(&new_task_flag(MAIN), targets(&e2, &e_task))).task,
            Where::New
        );

        // NEW_TASK|MULTIPLE_TASK: no search -> a new Task, even with the affinity's Task there; standard inherits nothing
        let multiple = Call {
            flags: NEW_TASK | MULTIPLE_TASK,
            ..start(MAIN)
        };
        assert_eq!(
            plan_of(decide(&multiple, targets(&r, &only_opener))),
            new_task(None)
        );

        // singleInstancePerTask: the affinity's Task has another root -> dropped (:3006), a new Task; again -> its own Task, the intent to its root
        assert_eq!(
            plan_of(decide(&start(P), targets(&pt, &only_opener))),
            new_task(Some(0))
        );
        let p_task = [rec(P, LAUNCH_SINGLE_INSTANCE_PER_TASK, false)];
        let p_two = [view(&p_task), view(&opener_back)];
        let plan = plan_of(decide(&start(P), targets(&pt, &p_two)));
        assert_eq!(
            (plan.task, plan.then),
            (Where::Existing(0), deliver(0, false, false))
        );
        // with MULTIPLE_TASK: no search -> a new Task, no inherited bounds
        let p_multiple = Call {
            flags: MULTIPLE_TASK,
            ..start(P)
        };
        assert_eq!(
            plan_of(decide(&p_multiple, targets(&pt, &p_two))),
            new_task(None)
        );
        // for a result: its NEW_TASK comes before the cancel (:2703) -> the result is cancelled
        let p_result = Call {
            request_code: 7,
            ..start(P)
        };
        assert!(plan_of(decide(&p_result, targets(&pt, &only_opener))).cancel_result);

        // a new Task from a uid with no visible activity: aborted (START_ABORTED), not refused with a code
        let headless = Target {
            background: Background::Blocked,
            ..targets(&si, &only_opener)
        };
        assert_eq!(
            code_of(decide(&start(S), headless)),
            Refusal::Aborted(
                "background activity start blocked (the calling uid has no visible activity)"
            )
        );
    }

    /// BackgroundActivityStartController's chain, in AOSP's order (:1000-1015): a visible activity, the important uids (root, system, NFC, in any user), the permission, the grace period; else blocked.
    #[test]
    fn background_rules_allow_by_visibility_uid_permission_or_grace() {
        let ms = |ms| Some(Duration::from_millis(ms));
        let of = |uid, visible, permission, since_launch_or_finish| {
            Background::of(Standing {
                uid,
                visible,
                permission,
                since_launch_or_finish,
            })
        };
        let visible = Background::Allowed("callingUid has visible window");
        let important = Background::Allowed("important callingUid");
        let permitted = Background::Allowed("START_ACTIVITIES_FROM_BACKGROUND permission granted");
        let grace = Background::Allowed("within the grace period of a launch or finish");
        // (uid, visible, permission, since a launch or finish, verdict)
        let table = [
            (UID, true, false, None, visible),
            // the visible rule comes before the grace period
            (UID, true, true, ms(0), visible),
            (0, false, false, None, important),
            (1000, false, false, None, important),
            (1027, false, false, None, important),
            (101_000, false, false, None, important),
            (101_027, false, false, None, important),
            (UID, false, true, ms(0), permitted),
            (UID, false, false, ms(0), grace),
            (UID, false, false, ms(9_999), grace),
            // `timeSinceLastStartOrFinish < gracePeriod`: 10 s itself is over
            (UID, false, false, ms(10_000), Background::Blocked),
            (UID, false, false, None, Background::Blocked),
        ];
        for (uid, is_visible, permission, since, verdict) in table {
            assert_eq!(
                of(uid, is_visible, permission, since),
                verdict,
                "uid {uid} visible {is_visible} permission {permission} since {since:?}"
            );
        }
        // the shell uid has no exemption of its own here (it holds the permission)
        assert_eq!(of(SHELL_UID, false, false, None), Background::Blocked);
        // a PendingIntent's start: the creator or the sender allowing is enough
        assert_eq!(
            Background::Blocked.or(Background::Allowed("x")),
            Background::Allowed("x")
        );
        assert_eq!(
            Background::Allowed("a").or(Background::Blocked),
            Background::Allowed("a")
        );
    }

    /// A blocked start into a Task that holds an activity of the calling uid goes on (isAllowedToStart blocks only a new Task or a Task without the uid), and an existing Task is not raised.
    #[test]
    fn blocked_start_into_the_callers_own_task_is_not_aborted() {
        let main = decl(MAIN);
        let blocked = Target {
            background: Background::Blocked,
            ..target(&main, SPLASH_TASK)
        };
        let plan = plan_of(decide(&call(), blocked));
        assert_eq!(plan, push());
        // another uid's Task: the calling uid is absent from it
        let theirs = [Rec {
            uid: UID + 1,
            ..SPLASH_TASK[0]
        }];
        let blocked_elsewhere = Target {
            background: Background::Blocked,
            ..target(&main, Box::leak(Box::new(theirs)))
        };
        assert!(matches!(
            decide(&call(), blocked_elsewhere),
            Err(Refusal::Aborted(_))
        ));
    }

    /// The bounds rule: singleTask / singleInstance / singleInstancePerTask, unless MULTIPLE_TASK without CLEAR_TASK.
    #[test]
    fn only_single_modes_inherit_bounds() {
        for mode in [
            LAUNCH_SINGLE_TASK,
            LAUNCH_SINGLE_INSTANCE,
            LAUNCH_SINGLE_INSTANCE_PER_TASK,
        ] {
            assert!(inherits_bounds(mode, NEW_TASK));
            assert!(!inherits_bounds(mode, NEW_TASK | MULTIPLE_TASK));
            assert!(inherits_bounds(mode, NEW_TASK | MULTIPLE_TASK | CLEAR_TASK));
        }
        assert!(!inherits_bounds(LAUNCH_MODE_STANDARD, NEW_TASK));
        assert!(!inherits_bounds(LAUNCH_SINGLE_TOP, NEW_TASK));
    }

    /// Bits that need a second Task or are not modelled are refused with the bits named; ignored bits and the single-Task flags are accepted.
    #[test]
    fn refusals_name_the_flag_bits() {
        let main = decl(MAIN);
        let new_document = 0x0008_0000;
        let require_non_browser = 0x0000_0400;
        assert_eq!(
            code_of(decide(
                &Call {
                    flags: new_document | require_non_browser | CLEAR_TOP,
                    ..call()
                },
                target(&main, SPLASH_TASK)
            )),
            canceled(
                "intent flags not modelled",
                new_document | require_non_browser
            )
        );
        assert_eq!(
            flag_names(new_document | require_non_browser),
            "NEW_DOCUMENT|REQUIRE_NON_BROWSER"
        );
        assert_eq!(flag_names(CLEAR_TOP | NEW_TASK), "NEW_TASK|CLEAR_TOP");
        assert_eq!(
            code_of(decide(
                &Call {
                    flags: NEW_TASK | LAUNCH_ADJACENT,
                    ..call()
                },
                target(&main, SPLASH_TASK)
            )),
            canceled(
                "LAUNCH_ADJACENT with NEW_TASK (a task beside is not modelled)",
                LAUNCH_ADJACENT
            )
        );
        assert_eq!(
            code_of(decide(
                &Call {
                    flags: NEW_TASK | RESET_TASK_IF_NEEDED,
                    ..call()
                },
                target(&main, SPLASH_TASK)
            )),
            canceled(
                "RESET_TASK_IF_NEEDED on a reused task (task reset is not modelled)",
                RESET_TASK_IF_NEEDED
            )
        );
        // ignored: no placement effect; LAUNCH_ADJACENT / RESET_TASK_IF_NEEDED / MULTIPLE_TASK / CLEAR_TASK without NEW_TASK have none either (CTS clear-task_without_new-task,
        // newTask/test-multiple-task)
        for flags in [
            IGNORED,
            LAUNCH_ADJACENT | RESET_TASK_IF_NEEDED | MULTIPLE_TASK | CLEAR_TASK,
        ] {
            let c = Call { flags, ..call() };
            assert_eq!(
                plan_of(decide(&c, target(&main, SPLASH_TASK))),
                push(),
                "{flags:x}"
            );
        }
    }

    /// A Task view from CTS-style names, bottom -> top; the last record is the source.
    fn task_of<'a>(classes: &[&'a str]) -> Vec<Rec<'a>> {
        let n = classes.len();
        classes
            .iter()
            .enumerate()
            .map(|(i, c)| Rec {
                package: PACKAGE,
                class: c,
                finishing: false,
                uid: UID,
                source: i + 1 == n,
                // no record here is singleInstance: the source's mode is read only for that
                launch_mode: LAUNCH_MODE_STANDARD,
            })
            .collect()
    }

    const R: &str = "Regular";
    const A1: &str = "TaskAffinity1";
    const A2: &str = "TaskAffinity2";
    const ST: &str = "SingleTop";
    const TASK: &str = "SingleTask";

    fn activity(name: &str, mode: i32) -> Declared {
        Declared {
            name: name.to_owned(),
            launch_mode: mode,
            ..decl(name)
        }
    }

    /// One CTS intent case in the single-Task scope (cts/tests/framework/base/windowmanager/intent_tests, plan S6), stacks bottom -> top: decide's plan applied to the stack must give
    /// the case's end stack. `kept` is how the end stack is made of the old records (Some(i)) and a pushed one (None), so a reused record and a new instance are told apart where the JSON
    /// alone cannot: AOSP's clearTopActivities / deliverToCurrentTopIfNeeded say which (comments per row).
    struct Case {
        name: &'static str,
        initial: &'static [&'static str],
        start: &'static str,
        mode: i32,
        flags: i32,
        request: i32,
        end: &'static [Option<usize>],
    }

    /// Applies a plan to the bottom -> top indices of a stack: finished records leave, a delivered record may move to the top, a push adds None.
    fn apply(n: usize, plan: &Plan) -> Vec<Option<usize>> {
        let mut stack: Vec<Option<usize>> = (0..n)
            .filter(|i| !plan.finish.contains(i))
            .map(Some)
            .collect();
        match plan.then {
            Then::Push => stack.push(None),
            Then::Keep => {}
            Then::Deliver { to, to_front, .. } => {
                if to_front {
                    stack.retain(|r| *r != Some(to));
                    stack.push(Some(to));
                }
            }
        }
        stack
    }

    #[test]
    fn cts_intent_cases_in_one_task() {
        const STANDARD: i32 = LAUNCH_MODE_STANDARD;
        let cases = [
            // clearCases/test-1, forResult/test-5,6: [R] CLEAR_TOP R -> [R]: standard without SINGLE_TOP finishes R and starts a new one (clearTopActivities :1731-1736)
            Case {
                name: "clear-1",
                initial: &[R],
                start: R,
                mode: STANDARD,
                flags: CLEAR_TOP,
                request: -1,
                end: &[None],
            },
            Case {
                name: "forResult-6",
                initial: &[R],
                start: R,
                mode: STANDARD,
                flags: CLEAR_TOP,
                request: 1,
                end: &[None],
            },
            // clearCases/test-2: [R R] -> [R R]: the newest R is cleared and recreated
            Case {
                name: "clear-2",
                initial: &[R, R],
                start: R,
                mode: STANDARD,
                flags: CLEAR_TOP,
                request: -1,
                end: &[Some(0), None],
            },
            // clearCases/test-5: PREVIOUS_IS_TOP does not change a clear-top
            Case {
                name: "clear-5",
                initial: &[R, R],
                start: R,
                mode: STANDARD,
                flags: CLEAR_TOP | PREVIOUS_IS_TOP,
                request: -1,
                end: &[Some(0), None],
            },
            // clearCases/test-6: [R A1 R] CLEAR_TOP A1 -> [R A1]: the top R and A1 finish, a new A1 is pushed
            Case {
                name: "clear-6",
                initial: &[R, A1, R],
                start: A1,
                mode: STANDARD,
                flags: CLEAR_TOP,
                request: -1,
                end: &[Some(0), None],
            },
            // CLEAR_TOP|SINGLE_TOP keeps the instance: the intent to it after the records above finish
            Case {
                name: "clear-top-single-top",
                initial: &[R, A1, R],
                start: A1,
                mode: STANDARD,
                flags: CLEAR_TOP | SINGLE_TOP,
                request: -1,
                end: &[Some(0), Some(1)],
            },
            // clear-task_with_new-task: [R] NEW_TASK|CLEAR_TASK R -> [R], a new root
            Case {
                name: "clear-task-new-task",
                initial: &[R],
                start: R,
                mode: STANDARD,
                flags: NEW_TASK | CLEAR_TASK,
                request: -1,
                end: &[None],
            },
            // clear-task_without_new-task: CLEAR_TASK alone is ignored -> [R R]
            Case {
                name: "clear-task-alone",
                initial: &[R],
                start: R,
                mode: STANDARD,
                flags: CLEAR_TASK,
                request: -1,
                end: &[Some(0), None],
            },
            // forResult/test-1,2: [R] SINGLE_TOP R -> [R] (the top gets the intent)
            Case {
                name: "forResult-1",
                initial: &[R],
                start: R,
                mode: STANDARD,
                flags: SINGLE_TOP,
                request: -1,
                end: &[Some(0)],
            },
            Case {
                name: "forResult-2",
                initial: &[R],
                start: R,
                mode: STANDARD,
                flags: SINGLE_TOP,
                request: 1,
                end: &[Some(0)],
            },
            // forResult/test-3,4: [ST] ST -> [ST]
            Case {
                name: "forResult-3",
                initial: &[ST],
                start: ST,
                mode: LAUNCH_SINGLE_TOP,
                flags: 0,
                request: -1,
                end: &[Some(0)],
            },
            Case {
                name: "forResult-4",
                initial: &[ST],
                start: ST,
                mode: LAUNCH_SINGLE_TOP,
                flags: 0,
                request: 1,
                end: &[Some(0)],
            },
            // forResult/test-8,9: [R A1] REORDER_TO_FRONT R -> [A1 R]
            Case {
                name: "forResult-8",
                initial: &[R, A1],
                start: R,
                mode: STANDARD,
                flags: REORDER_TO_FRONT,
                request: 1,
                end: &[Some(1), Some(0)],
            },
            Case {
                name: "forResult-9",
                initial: &[R, A1],
                start: R,
                mode: STANDARD,
                flags: REORDER_TO_FRONT,
                request: -1,
                end: &[Some(1), Some(0)],
            },
            // reorderToFront/reorder-to-front: [R A1 A2 R] REORDER_TO_FRONT A1 -> [R A2 R A1]
            Case {
                name: "reorder-to-front",
                initial: &[R, A1, A2, R],
                start: A1,
                mode: STANDARD,
                flags: REORDER_TO_FRONT,
                request: -1,
                end: &[Some(0), Some(2), Some(3), Some(1)],
            },
            // newTask/test-multiple-task: MULTIPLE_TASK alone -> [R ST]; newTask/test-6: NEW_TASK ST of the same affinity -> [R ST]
            Case {
                name: "multiple-task-alone",
                initial: &[R],
                start: ST,
                mode: LAUNCH_SINGLE_TOP,
                flags: MULTIPLE_TASK,
                request: -1,
                end: &[Some(0), None],
            },
            Case {
                name: "newTask-6",
                initial: &[R],
                start: ST,
                mode: LAUNCH_SINGLE_TOP,
                flags: NEW_TASK,
                request: -1,
                end: &[Some(0), None],
            },
            // singleTask in the Task: clear to it and the intent to it, also while a result is asked (complyActivityFlags runs on the source's Task, :2511-2532)
            Case {
                name: "single-task",
                initial: &[TASK, R],
                start: TASK,
                mode: LAUNCH_SINGLE_TASK,
                flags: 0,
                request: -1,
                end: &[Some(0)],
            },
            Case {
                name: "single-task-result",
                initial: &[TASK, R],
                start: TASK,
                mode: LAUNCH_SINGLE_TASK,
                flags: 0,
                request: 1,
                end: &[Some(0)],
            },
            // PREVIOUS_IS_TOP: the source is not top for singleTop -> a new instance above it (the root branch needs a root of the class: here the root is R)
            Case {
                name: "previous-is-top",
                initial: &[R, ST],
                start: ST,
                mode: LAUNCH_SINGLE_TOP,
                flags: PREVIOUS_IS_TOP,
                request: -1,
                end: &[Some(0), Some(1), None],
            },
        ];
        for case in &cases {
            let d = activity(case.start, case.mode);
            let task = task_of(case.initial);
            let c = Call {
                component: Some((PACKAGE, case.start)),
                flags: case.flags,
                request_code: case.request,
                ..call()
            };
            let plan = plan_of(decide(&c, target(&d, &task)));
            assert_eq!(
                apply(task.len(), &plan),
                case.end.to_vec(),
                "{}: {plan:?}",
                case.name
            );
        }
    }

    /// The finish order and the result handling of each reuse: clear-top above top first, clear-task bottom first; deliverToCurrentTopIfNeeded cancels the owed result, recycleTask's reuse does not.
    #[test]
    fn finish_order_and_result_cancel() {
        let r = activity(R, LAUNCH_MODE_STANDARD);
        let a1 = activity(A1, LAUNCH_MODE_STANDARD);
        let task = task_of(&[R, A1, R]);
        let clear_top = Call {
            component: Some((PACKAGE, A1)),
            flags: CLEAR_TOP,
            ..call()
        };
        assert_eq!(
            plan_of(decide(&clear_top, target(&a1, &task))).finish,
            vec![2, 1]
        );
        let clear_task = Call {
            component: Some((PACKAGE, R)),
            flags: NEW_TASK | CLEAR_TASK,
            ..call()
        };
        assert_eq!(
            plan_of(decide(&clear_task, target(&r, &task))).finish,
            vec![0, 1, 2]
        );
        let single_top = Call {
            component: Some((PACKAGE, R)),
            flags: SINGLE_TOP,
            request_code: 1,
            ..call()
        };
        assert_eq!(
            plan_of(decide(&single_top, target(&r, &task))).then,
            deliver(2, false, true)
        );
        let keep = Call {
            component: Some((PACKAGE, A1)),
            flags: CLEAR_TOP | SINGLE_TOP,
            request_code: 1,
            ..call()
        };
        let plan = plan_of(decide(&keep, target(&a1, &task)));
        assert_eq!(
            (plan.finish, plan.then),
            (vec![2], deliver(1, false, false))
        );
        assert_eq!(
            plan_of(decide(&keep, target(&a1, &task))).code(),
            START_DELIVERED_TO_TOP
        );
    }

    /// The new record's no-history (intent flag or manifest) and NO_USER_ACTION's userLeaving.
    #[test]
    fn no_history_and_no_user_action_reach_the_plan() {
        let mut main = decl(MAIN);
        let p = plan_of(decide(
            &Call {
                flags: NO_HISTORY | NO_USER_ACTION,
                ..call()
            },
            target(&main, SPLASH_TASK),
        ));
        assert!(p.no_history && !p.user_leaving);
        main.no_history = true;
        let p = plan_of(decide(&call(), target(&main, SPLASH_TASK)));
        assert!(p.no_history && p.user_leaving);
    }
}
