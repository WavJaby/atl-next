// SPDX-License-Identifier: AGPL-3.0-or-later
//! ActivityTaskManager-lite (`activity_task`): the activity lifecycle and startActivity, the two things the app's Instrumentation and ActivityThread ask of ATM.
//! [`ActivityTasks`] owns the lifecycle machine (activity_stack) and is the only place a lifecycle decision becomes a transaction: every command the machine returns is sent here,
//! as one ClientTransaction per command, under the machine lock (the sends are oneway, so none blocks). The accepted starts are checked by activity_start.
//! activity.rs keeps the processes and forwards the client controller's acks here. Converter-gated: it speaks binder.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use atl_aidl::aidl::android::app::IActivityClientController::IActivityClientController;
use atl_aidl::aidl::android::app::IActivityTaskManager::{
    BnActivityTaskManager, IActivityTaskManager,
};
use atl_aidl::aidl::android::app::IAppTask::{BnAppTask, IAppTask};
use atl_aidl::aidl::android::app::IApplicationThread::IApplicationThread;
use atl_parcelables::android::app::ProfilerInfo;
use atl_parcelables::android::app::servertransaction::ClientTransaction;
use atl_parcelables::android::app::{
    ActivityManager_RecentTaskInfo, ActivityManager_RunningTaskInfo,
    ActivityManager_TaskDescription,
};
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::app::servertransaction::ClientTransaction::ClientTransactionItem;
use atl_parcelables::parts::{
    ActivityResultItem, DestroyActivityItem, NewIntentItem, PauseActivityItem, ReferrerIntent,
    ResultInfo, StartActivityItem, StopActivityItem,
};
use atl_parcelables::task_info::TaskInfo;
use binder::{
    BinderFeatures, ExceptionCode, FromIBinder, Interface, SpIBinder, Status, Strong, ThreadState,
};

use crate::activity::{
    ActivityManager, configuration_change_item, configuration_of_task, global_configuration,
    illegal_argument, launch_item, log, process_configuration, resume_item, security,
    sent_task_override,
};
use crate::pending_intent::{self, ActivityFill, ActivityTake};
use atl_aidl::aidl::android::content::IIntentSender::IIntentSender;

/// Intent.EXTENDED_FLAG_FILTER_MISMATCH (Intent.java:7748): set by the system, cleared from an intent an app sends (startActivityIntentSender :1326).
const EXTENDED_FLAG_FILTER_MISMATCH: i32 = 1 << 0;
use crate::activity_stack::{Cancelled, Push};
use crate::activity_stack::{Command, Machine, Phase, ResultTo, SameProcess, Step};
use crate::activity_start::{
    self, Background, Call, NEW_TASK, Rec, Refusal, Source, Standing, Target, TaskView, Then, Where,
};
use crate::config_diff::Config;
use crate::desktop_bounds::{ActivityInput, ActivityOrientation};
use crate::package::USER_SYSTEM;
use crate::packages::{PackageRecord, PackageTable, Packages, Permissions, real_config_changes};
use crate::permission_request;
use crate::tasks::{TaskId, Tasks};
use crate::token;
use crate::uid_state::Activity;
use crate::usage_log::{self, UsageLog};
use atl_parcelables::android::content::pm::{ActivityInfo, ConfigurationInfo};
use atl_parcelables::android::content::res::Configuration;
use atl_parcelables::codecs::android::content::pm::ResolveInfo::Resolved;
use atl_services_types::packages::SCREEN_ORIENTATION_UNSPECIFIED;
use atl_services_types::permission::{ROOT_UID, SHELL_UID, SYSTEM_UID};

const ATM: &str = "IActivityTaskManager";
/// AOSP ActivityTaskManager.INVALID_TASK_ID (ActivityTaskManager.java:63 at the pin).
pub(crate) const INVALID_TASK_ID: i32 = -1;

/// Configuration.KEYBOARD_UNDEFINED / KEYBOARD_NOKEYS, NAVIGATION_DPAD / NAVIGATION_TRACKBALL (Configuration.java) and ConfigurationInfo.INPUT_FEATURE_HARD_KEYBOARD / FIVE_WAY_NAV (ConfigurationInfo.java).
const KEYBOARD_UNDEFINED: i32 = 0;
const KEYBOARD_NOKEYS: i32 = 1;
const NAVIGATION_DPAD: i32 = 2;
const NAVIGATION_TRACKBALL: i32 = 3;
const INPUT_FEATURE_HARD_KEYBOARD: i32 = 1;
const INPUT_FEATURE_FIVE_WAY_NAV: i32 = 2;

/// ActivityTaskManagerService.getDeviceConfigurationInfo (:1155): the input fields of the caller's global configuration, the input features they imply, and the GL ES version read at service start.
pub(crate) fn device_configuration_info(
    global: &Configuration,
    gl_es_version: i32,
) -> ConfigurationInfo {
    let mut features = 0;
    if global.navigation == NAVIGATION_DPAD || global.navigation == NAVIGATION_TRACKBALL {
        features |= INPUT_FEATURE_FIVE_WAY_NAV;
    }
    if global.keyboard != KEYBOARD_UNDEFINED && global.keyboard != KEYBOARD_NOKEYS {
        features |= INPUT_FEATURE_HARD_KEYBOARD;
    }
    ConfigurationInfo {
        req_touch_screen: global.touchscreen,
        req_keyboard_type: global.keyboard,
        req_navigation: global.navigation,
        req_input_features: features,
        req_gl_es_version: gl_es_version,
    }
}

/// What the machine keeps per activity (ActivityRecord, reduced): its app thread, the identity its starts are checked against, and the configuration state a change is delivered by.
#[derive(Clone)]
pub(crate) struct Owner {
    /// the app thread of the process the activity runs in; None while the record waits for its process to attach (Phase::Waiting: no transaction is sent to it)
    pub thread: Option<Strong<dyn IApplicationThread>>,
    /// the pid of the process the activity runs in (ActivityRecord.app): the process whose configuration follows it ([`Machine::process_top`]); 0 while a waiting record's process is not started
    pub pid: i32,
    pub uid: u32,
    pub package: String,
    /// Original launch intent for the task snapshot when this is its base activity.
    pub intent: Intent,
    /// the activity's taskAffinity as parsed (the package's when the manifest names none; None for `""`): a Task's rootAffinity is its root's
    pub affinity: Option<String>,
    /// ActivityInfo.launchMode: findTask skips a Task whose top is singleInstance, and a singleInstance source makes a new Task
    pub launch_mode: i32,
    /// the activity's class name (ActivityInfo.name); the services' log names the activity by it
    pub component: String,
    /// the merged configuration the app last got (ActivityRecord.mLastReportedConfiguration); a configuration change is diffed against it (activity.rs task_resized)
    pub reported: Config,
    /// ActivityInfo.getRealConfigChanged: the CONFIG_* bits the activity handles itself
    pub declared: u32,
    /// a relaunch was sent and activityRelaunched has not come (ActivityRecord.mPendingRelaunchCount, at most 1 here: Delivery::Wait)
    pub relaunching: bool,
    /// started by the launcher with its MAIN / LAUNCHER intent (ActivityRecord LAUNCH_SOURCE_TYPE_HOME + isMainIntent): an unhandled Back on it as the Task's root moves the Task back, see [`ActivityTasks::back`]
    pub entry: bool,
    /// the label of the activity's last setTaskDescription (ActivityRecord.taskDescription.getLabel()); None until it sets one, and for a null label
    pub task_label: Option<String>,
    /// ActivityRecord.mOrientation: the manifest's screenOrientation, then each setRequestedOrientation; kept across a relaunch (same record)
    pub orientation: i32,
    /// the manifest's resize mode and aspect limits as the initial-bounds rule reads them (packages::bounds_input); read through [`Owner::bounds_input`], which takes the orientation from `orientation`
    pub bounds: ActivityInput,
}

impl SameProcess for Owner {
    fn same_process(&self, other: &Self) -> bool {
        self.pid == other.pid
    }
}

impl Owner {
    /// What the bounds rules read of this activity now: its manifest limits with its requested orientation.
    pub(crate) fn bounds_input(&self) -> ActivityInput {
        ActivityInput {
            orientation: ActivityOrientation::from_screen_orientation(self.orientation),
            ..self.bounds
        }
    }
}

/// What a Task's window is titled from ([`ActivityTasks::task_title`]): the merged TaskDescription label, and the root activity whose label stands in when there is none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskTitle {
    /// the Task titled: its window is in the process the Task was launched in (activity.rs process_of_task)
    pub task: TaskId,
    pub label: Option<String>,
    pub package: String,
    pub class: String,
}

/// What an unhandled Back on an activity does (ActivityClientController.onBackPressed:1720-1747).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Back {
    /// requestFinish: the app finishes the activity (the default, :1744).
    Finish,
    /// moveActivityTaskToBack (:1736-1739): `task`, of the app with this uid, goes to the back, the activity stays.
    TaskToBack { uid: u32, task: TaskId },
}

/// Intent.ACTION_MAIN / CATEGORY_LAUNCHER: how the launcher starts an app.
pub const ACTION_MAIN: &str = "android.intent.action.MAIN";
pub const CATEGORY_LAUNCHER: &str = "android.intent.category.LAUNCHER";
/// Intent.CATEGORY_INFO: a package's front door when it is not a launcher entry ([`launch_intent`]).
const CATEGORY_INFO: &str = "android.intent.category.INFO";
/// Intent.CATEGORY_HOME: the boot's start of the home activity (ActivityTaskManagerService.getHomeIntent).
pub(crate) const CATEGORY_HOME: &str = "android.intent.category.HOME";

/// What a Launch step is built from: the activity's package and declaration, the LaunchActivityItem's ident, and the intent it delivers.
#[derive(Clone)]
pub(crate) struct Launch {
    pub package: String,
    pub decl: ActivityInfo,
    pub ident: i32,
    /// the start's intent as sent (ActivityRecord.intent, ActivityTaskSupervisor.java:1021); a launcher start's MAIN / LAUNCHER intent
    pub intent: Intent,
}

/// The intent a reused record gets in onNewIntent (ActivityRecord.deliverNewIntentLocked: the start's intent, referrer = the calling package, no caller token here).
type Lifecycle = Machine<SpIBinder, Owner, Launch, ReferrerIntent, ResultInfo>;
/// One command of the machine, sent as one transaction.
type Cmd = Command<SpIBinder, Owner, Launch, ReferrerIntent, ResultInfo>;
/// Activity.RESULT_CANCELED: the result of a start that does not happen.
const RESULT_CANCELED: i32 = 0;

/// What a startActivity did: the START code, and the Task whose window the host process must open or bring to front (the caller sends it once the machine lock is released).
/// `waiting`: the new record waits for a process that is not attached; the caller starts (or finds) that process and binds the record to it ([`ActivityTasks::bind_waiting`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Started {
    pub code: i32,
    pub open: Option<TaskOpen>,
    pub waiting: Option<WaitingStart>,
    /// the new record runs in an attached process that is not its Task's host: that process shows the Task as a child toplevel (Tasks::add_viewer, made under the machine lock before the launch is sent, so its first window is admitted); the caller asks for its window
    pub viewer: Option<(TaskId, i32)>,
}

impl Started {
    fn code(code: i32) -> Self {
        Started {
            code,
            open: None,
            waiting: None,
            viewer: None,
        }
    }
}

/// The record a start pushed for a process that is not attached: its token, and the process (uid, package, process name) to start for it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WaitingStart {
    pub token: SpIBinder,
    pub uid: u32,
    pub package: String,
    pub process: String,
    /// the record's activity class: the root of its Task when the Task has no process yet
    pub class: String,
}

/// One held attach ([`ActivityTasks::hold_launch`]): the Task whose window is awaited, and the attached process once it is.
struct LaunchHold {
    task: TaskId,
    proc: Option<AttachedProc>,
}

/// A process that finished its attach (finishAttachApplication): what a start reads to run an activity in it.
#[derive(Clone)]
pub(crate) struct AttachedProc {
    pub pid: i32,
    pub uid: u32,
    pub process: String,
    pub thread: Strong<dyn IApplicationThread>,
    /// the latest launch into, or finish by the app of an activity of, this process (WindowProcessController.mLastActivityLaunchTime / mLastActivityFinishTime, of which only the maximum
    /// is read): the background-start grace period runs from it
    pub activity_at: Option<Instant>,
}

/// What a process's death left ([`ActivityTasks::process_died`]).
pub(crate) struct Died {
    /// it held no launched activity that was not finishing: the app ended itself or its Task was removed; false when it died with a live one
    pub finished: bool,
    /// the never-launched records that survive it, each waiting for a new process
    pub restart: Vec<WaitingStart>,
}

/// ActivityInfo.processName as the parse fills it: the component's, else the package's.
fn process_name(decl: &ActivityInfo, package: Option<&PackageRecord>) -> String {
    decl.component
        .process_name
        .clone()
        .or_else(|| package.map(|p| p.process_name().to_owned()))
        .unwrap_or_default()
}

/// What a destroy ack ended: the record's Task and whether the Task has nothing left (its window goes), the record's process and whether it has no activity record left anywhere (it ends, M29).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Destroyed {
    pub task: TaskId,
    pub task_empty: bool,
    pub pid: i32,
    pub idle: bool,
    /// the record's process holds no other record of `task`: if it shows the Task as a child toplevel, that window goes
    pub pid_left: bool,
}

/// A Task whose window a start wants shown: `new` -> made by this start (its window does not exist yet), else a reused Task brought to front. `opener`: the source's Task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TaskOpen {
    pub task: TaskId,
    pub opener: Option<TaskId>,
    pub new: bool,
}

/// One record of a Task as `start` reads it for the decision, with its token.
struct TaskRecordView {
    token: SpIBinder,
    package: String,
    class: String,
    affinity: Option<String>,
    finishing: bool,
    uid: u32,
    launch_mode: i32,
}

/// The parts of a startActivity call the lifecycle needs besides the caller's identity.
pub(crate) struct StartArgs<'a> {
    pub intent: Option<&'a Intent>,
    /// false: a start that would reuse an instance is refused instead (`--no-new-intent`, the deliberate break of the start-finish stage's new-intent sub-gate)
    pub reuse: bool,
    /// false: the start owes no result, so none is delivered or cancelled (`--no-activity-result`, the deliberate break of the app gate's result sub-gate); the start is decided as with one
    pub results: bool,
    pub request_code: i32,
    pub result_to: Option<&'a SpIBinder>,
    /// resultWho: the name the caller gave the result (startActivity's resultWho)
    pub result_who: Option<&'a str>,
    /// resolvedType: the intent's MIME type as the caller resolved it (Intent.resolveTypeIfNeeded), matched against the filters' data types
    pub resolved_type: Option<&'a str>,
}

/// Who makes a start and as whom. A startActivity is made as its own caller ([`StartAs::own`]); a PendingIntent's start by the sender as the record's creator (PendingIntentRecord.sendInner ->
/// startActivityInPackage: callingUid / callingPackage = the creator's, realCallingPid / realCallingUid = the sender's).
pub(crate) struct StartAs<'a> {
    /// the sender's app thread: only matches resultTo's record to its process (a record of another process is no source). None: no source.
    pub thread: Option<&'a Strong<dyn IApplicationThread>>,
    /// realCallingPid / realCallingUid: the process that made the call, whose window shows a new Task
    pub pid: i32,
    pub uid: u32,
    /// callingUid / callingPackage: what the permission, export and resolution checks run as, and the new Task's owner
    pub calling_uid: u32,
    pub calling_package: &'a str,
    /// The start has no caller app ([`StartAs::without_caller`]): [`Call::from_home`].
    pub from_home: bool,
}

impl<'a> StartAs<'a> {
    /// A start made as its own caller.
    pub fn own(
        thread: &'a Strong<dyn IApplicationThread>,
        pid: i32,
        uid: u32,
        package: &'a str,
    ) -> Self {
        StartAs {
            thread: Some(thread),
            pid,
            uid,
            calling_uid: uid,
            calling_package: package,
            from_home: false,
        }
    }

    /// A start with no caller app thread (ActivityTaskManagerService.startActivityAsUser with caller null: `am start`, a desktop entry). Only the system and shell uids may make one
    /// (fail-closed; what they may then start is decided as for any caller): any other uid is a SecurityException.
    pub fn without_caller(pid: i32, uid: u32, package: &'a str) -> Result<Self, Status> {
        if uid != SYSTEM_UID && uid != SHELL_UID {
            return Err(security("startActivity: no caller app thread"));
        }
        Ok(StartAs {
            thread: None,
            pid,
            uid,
            calling_uid: uid,
            calling_package: package,
            from_home: true,
        })
    }
}

/// ActivityRecord.isMainIntent (:2836): the intent of a launcher's tap.
fn is_main_intent(intent: &Intent) -> bool {
    intent.action.as_deref() == Some(ACTION_MAIN)
        && intent.categories.len() == 1
        && intent.categories[0].as_deref() == Some(CATEGORY_LAUNCHER)
        && intent.data.is_none()
        && intent.r#type.is_none()
}

/// ApplicationPackageManager.getLaunchIntentForPackage (:310-339), what a launcher's "open" sends: the package's MAIN + CATEGORY_INFO activity, else its MAIN + CATEGORY_LAUNCHER one
/// (`first`: the first of queryIntentActivities), as an intent pinned to the package with that component and NEW_TASK. None: neither, or the package is not installed.
pub fn launch_intent<E>(
    package: &str,
    mut first: impl FnMut(&Intent) -> Result<Option<ComponentName>, E>,
) -> Result<Option<Intent>, E> {
    for category in [CATEGORY_INFO, CATEGORY_LAUNCHER] {
        let mut intent = Intent {
            action: Some(ACTION_MAIN.into()),
            categories: vec![Some(category.into())],
            package: Some(package.to_owned()),
            ..Default::default()
        };
        if let Some(component) = first(&intent)? {
            intent.component = Some(component);
            intent.flags = NEW_TASK;
            return Ok(Some(intent));
        }
    }
    Ok(None)
}

/// Answers the result `owed` as cancelled (RESULT_CANCELED, no data), as every cancelled start does (ActivityStarter.java:1222, 2470, 2846); nothing when none is owed.
fn cancel_owed(m: &mut Lifecycle, owed: Option<&ResultTo<SpIBinder>>) -> Vec<Cmd> {
    answer_owed(m, owed, RESULT_CANCELED, None)
}

/// The result a record the services finish answers (clear-top, clear-task, no-history: finishIfPossible): RESULT_CANCELED, no data.
impl Cancelled<SpIBinder> for ResultInfo {
    fn cancelled(to: &ResultTo<SpIBinder>) -> Self {
        ResultInfo {
            result_who: to.who.clone(),
            request_code: to.request_code,
            result_code: RESULT_CANCELED,
            data: None,
            caller_token: None,
        }
    }
}

/// Answers the result `owed` with (`code`, `data`) through the one deliver path (Machine::deliver: at once to a resumed caller, else with its next resume); nothing when none is owed.
fn answer_owed(
    m: &mut Lifecycle,
    owed: Option<&ResultTo<SpIBinder>>,
    code: i32,
    data: Option<Intent>,
) -> Vec<Cmd> {
    owed.map_or_else(Vec::new, |to| {
        m.deliver(
            to,
            ResultInfo {
                result_who: to.who.clone(),
                request_code: to.request_code,
                result_code: code,
                data,
                caller_token: None,
            },
        )
    })
}

/// Step names of one command for the log: `Pause(finished=true,user_leaving=false),Stop`.
fn step_names<L, I, R>(steps: &[Step<L, I, R>]) -> String {
    steps
        .iter()
        .map(|s| match s {
            Step::Launch(_) => "Launch".to_owned(),
            Step::NewIntent { resume, .. } => format!("NewIntent(resume={resume})"),
            Step::Result(_) => "Result".to_owned(),
            Step::Start => "Start".to_owned(),
            Step::Resume => "Resume".to_owned(),
            Step::Pause {
                finished,
                user_leaving,
            } => format!("Pause(finished={finished},user_leaving={user_leaving})"),
            Step::Stop => "Stop".to_owned(),
            Step::Destroy { finished } => format!("Destroy(finished={finished})"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether the theme of `decl`, an activity of `package`, occludes the activity below it.
fn occludes_parent(package: Option<&PackageRecord>, decl: &ActivityInfo) -> bool {
    let class = decl.component.item.name.as_deref().unwrap_or_default();
    package.is_none_or(|p| p.occludes_parent(class))
}

pub struct ActivityTasks {
    packages: Arc<PackageTable>,
    /// the callers' grants: a dismissed permission request returns their current state (permission_request)
    permissions: Arc<Permissions>,
    tasks: Arc<Tasks<SpIBinder>>,
    /// the ActivityClientController every LaunchActivityItem names: ActivityClient routes its calls through it
    controller: SpIBinder,
    machine: Mutex<Lifecycle>,
    /// the processes that finished their attach, with the thread an activity of theirs is sent to; locked after the machine
    procs: Mutex<Vec<AttachedProc>>,
    /// LaunchActivityItem.ident: a stand-in for System.identityHashCode(r), unique per launch
    idents: AtomicI32,
    /// the machine's settled state as last logged; written only under the machine lock (note_settle)
    settled: AtomicBool,
    /// the phases as usage events last saw them; written only under the machine lock (note_settle)
    seen: Mutex<usage_log::Tracker<SpIBinder>>,
    /// the activity history `usagestats` answers from
    usage: Arc<UsageLog>,
    /// The test-only `--hold-attach-launch`: the process name whose waiting records are never launched at its attach (the deliberate break of the app gate's cross-package sub-gate)
    held: Mutex<Option<String>>,
    /// Processes registered before their window is up (TASK_INFO answered certain), by pid: their attach waits for the window's first size ([`Self::release_launch`]), so the first launch carries the
    /// Task's configuration. bindApplication does not wait (AOSP: its own step before realStartActivityLocked). Taken only under the machine lock. No timeout: the release is an event.
    launch_holds: Mutex<BTreeMap<i32, LaunchHold>>,
    /// The test-only `--no-intent-sender-start`: startActivityIntentSender answers START_SUCCESS and starts nothing (the deliberate break of the app gate's intent-sender row)
    drop_intent_sender: AtomicBool,
    /// told of every machine change, under the machine lock: what is in use may differ ([`Self::on_change`])
    changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl ActivityTasks {
    pub(crate) fn new(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        tasks: Arc<Tasks<SpIBinder>>,
        controller: SpIBinder,
    ) -> Self {
        ActivityTasks {
            packages,
            permissions,
            tasks,
            controller,
            machine: Mutex::new(Machine::new()),
            procs: Mutex::new(Vec::new()),
            idents: AtomicI32::new(0),
            settled: AtomicBool::new(true),
            seen: Mutex::new(usage_log::Tracker::default()),
            usage: Arc::new(UsageLog::new(usage_log::wall_ms())),
            held: Mutex::new(None),
            launch_holds: Mutex::default(),
            drop_intent_sender: AtomicBool::new(false),
            changed: OnceLock::new(),
        }
    }

    /// Sets the one listener of machine changes; it must take no lock the machine lock is taken under.
    pub(crate) fn on_change(&self, changed: impl Fn() + Send + Sync + 'static) {
        let _ = self.changed.set(Box::new(changed));
    }

    /// The package of a record in some Task, None with no record at all: a window, open or on its way.
    pub(crate) fn window_package(&self) -> Option<String> {
        let m = self.machine();
        m.stack()
            .next()
            .map(|(_, _, owner, _)| owner.package.clone())
    }

    /// Test only (`--no-intent-sender-start`): every startActivityIntentSender is dropped, answered as started.
    pub fn drop_intent_sender_starts(&self) {
        self.drop_intent_sender.store(true, Ordering::Relaxed);
    }

    /// Test only (`--hold-attach-launch`): records waiting for a process named `process` stay waiting when it attaches, so a start into it never launches.
    pub fn hold_attach_launch(&self, process: &str) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(process.to_owned());
    }

    fn is_held(&self, process: &str) -> bool {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            == Some(process)
    }

    /// The controller binder the services hand out (getActivityClientController and each LaunchActivityItem).
    pub(crate) fn controller(&self) -> SpIBinder {
        self.controller.clone()
    }

    fn machine(&self) -> MutexGuard<'_, Lifecycle> {
        self.machine.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn procs(&self) -> MutexGuard<'_, Vec<AttachedProc>> {
        self.procs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next_ident(&self) -> i32 {
        self.idents.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Logs each change of the machine's settled state: `activity unsettled` once a launch, start or lifecycle step is sent and not acknowledged, `activity settled` once all is. run-apk reads the last one.
    /// Called under the machine lock, before the commands are sent, so the line precedes the acks it can cause. Every machine change comes through here, so the usage events are told here too.
    fn note_settle(&self, m: &Lifecycle) {
        self.note_usage(m);
        if let Some(changed) = self.changed.get() {
            changed();
        }
        let now = m.settled();
        if self.settled.swap(now, Ordering::Relaxed) != now {
            let state = if now { "settled" } else { "unsettled" };
            log(format_args!(
                "activity {state} at={}",
                atl_diag::wall_stamp()
            ));
        }
    }

    /// Records the usage events of the phase changes since the last look.
    fn note_usage(&self, m: &Lifecycle) {
        let records = m.stack().map(|(task, token, owner, phase)| {
            let root = m.root_of(task).and_then(|t| m.owner(t)).unwrap_or(owner);
            usage_log::Observed {
                token,
                phase,
                activity: (&owner.package, &owner.component),
                task_root: (&root.package, &root.component),
            }
        });
        let events = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe(records, usage_log::wall_ms());
        for event in events {
            self.usage.report(event);
        }
    }

    pub(crate) fn usage_log(&self) -> Arc<UsageLog> {
        Arc::clone(&self.usage)
    }

    /// The transaction item of one step of `token`'s record, which runs in the process `pid`. None: a launch of a package that is no longer installed (counted, never reached).
    fn item(
        &self,
        token: &SpIBinder,
        pid: i32,
        step: Step<Launch, ReferrerIntent, ResultInfo>,
    ) -> Option<ClientTransactionItem> {
        let packages = self.packages.snapshot();
        let activity_token = Some(token.clone());
        Some(match step {
            Step::Launch(launch) => {
                let Some(p) = packages.by_name(&launch.package) else {
                    atl_diag::answered(ATM, "launch of a package not installed");
                    return None;
                };
                // the token is bound to its Task before the machine sends its launch, and Tasks are never removed: no Task or size is a broken invariant, refused and counted
                let Some((task, size)) = self
                    .tasks
                    .task_of_token(Some(token))
                    .and_then(|task| Some((task, self.tasks.size(task)?)))
                else {
                    atl_diag::refused(ATM, "launch of an activity whose Task has no size");
                    return None;
                };
                let display = self.tasks.display();
                ClientTransactionItem::LaunchActivity(Box::new(launch_item(
                    &packages,
                    process_configuration(&*self.tasks, pid),
                    sent_task_override(&*self.tasks, &display, task, size),
                    &self.controller,
                    p,
                    &launch.decl,
                    token.clone(),
                    launch.ident,
                    launch.intent,
                )))
            }
            Step::Result(results) => ClientTransactionItem::ActivityResult(ActivityResultItem {
                activity_token,
                result_infos: Some(results.into_iter().map(Some).collect()),
            }),
            Step::Start => {
                ClientTransactionItem::StartActivity(StartActivityItem { activity_token })
            }
            Step::NewIntent { intents, resume } => {
                ClientTransactionItem::NewIntent(NewIntentItem {
                    activity_token,
                    resume,
                    intents: Some(intents.into_iter().map(Some).collect()),
                })
            }
            Step::Resume => ClientTransactionItem::ResumeActivity(resume_item(token.clone())),
            Step::Pause {
                finished,
                user_leaving,
            } => ClientTransactionItem::PauseActivity(PauseActivityItem {
                activity_token,
                finished,
                user_leaving,
                dont_report: false,
                auto_entering_pip: false,
            }),
            Step::Stop => ClientTransactionItem::StopActivity(StopActivityItem { activity_token }),
            Step::Destroy { finished } => {
                ClientTransactionItem::DestroyActivity(DestroyActivityItem {
                    activity_token,
                    finished,
                })
            }
        })
    }

    /// An activity was launched into, or finished by, the process `pid` now ([`AttachedProc::activity_at`]).
    fn stamp_activity(&self, pid: i32) {
        if let Some(p) = self.procs().iter_mut().find(|p| p.pid == pid) {
            p.activity_at = Some(Instant::now());
        }
    }

    /// Time since the latest launch or finish of an activity in any attached process of `uid`, for a call from the process `caller` (BackgroundActivityStartController.checkProcessAllowsBal
    /// :1253: the caller's process, else any other of its uid). None: `caller` is no attached app process, or none of them had one.
    fn since_activity(&self, caller: i32, uid: u32) -> Option<Duration> {
        let procs = self.procs();
        procs.iter().any(|p| p.pid == caller).then_some(())?;
        procs
            .iter()
            .filter(|p| p.uid == uid)
            .filter_map(|p| p.activity_at)
            .max()
            .map(|at| at.elapsed())
    }

    /// One transaction per command, in the order the machine decided. Called under the machine lock.
    fn send(&self, m: &Lifecycle, commands: Vec<Cmd>) {
        for (pid, thread) in self.follow_process_tops(m) {
            // ActivityTaskSupervisor.java:838-846: a launch carries the process configuration (curConfig), the change is not sent apart
            let launched = commands.iter().any(|c| {
                c.owner.pid == pid && c.steps.iter().any(|s| matches!(s, Step::Launch(_)))
            });
            if launched {
                continue;
            }
            let transaction = ClientTransaction {
                items: vec![Some(configuration_change_item(process_configuration(
                    &*self.tasks,
                    pid,
                )))],
            };
            if let Err(e) = thread.r#scheduleTransaction(Some(&transaction)) {
                log(format_args!(
                    "scheduleTransaction (process configuration): {e}"
                ));
            }
        }
        for command in commands {
            log(format_args!(
                "activity send {} {} at={}",
                step_names(&command.steps),
                command.owner.component,
                atl_diag::wall_stamp()
            ));
            if command
                .steps
                .iter()
                .any(|s| matches!(s, Step::NewIntent { .. }))
            {
                // the line the onNewIntent gate counts
                log(format_args!(
                    "activity new intent to {} at={}",
                    command.owner.component,
                    atl_diag::wall_stamp()
                ));
            }
            let pid = command.owner.pid;
            if command.steps.iter().any(|s| matches!(s, Step::Launch(_))) {
                self.stamp_activity(pid);
            }
            // a record that waits for its process has no thread and is never commanded (Machine::advance launches only a Created record)
            let Some(thread) = command.owner.thread.as_ref() else {
                log(format_args!(
                    "activity send {} dropped: no app thread (broken invariant)",
                    command.owner.component
                ));
                atl_diag::refused(ATM, "transaction for a record without a process");
                continue;
            };
            let items = command
                .steps
                .into_iter()
                .filter_map(|step| self.item(&command.token, pid, step))
                .map(Some)
                .collect();
            let transaction = ClientTransaction { items };
            if let Err(e) = thread.r#scheduleTransaction(Some(&transaction)) {
                log(format_args!("scheduleTransaction (lifecycle): {e}"));
            }
        }
    }

    /// WindowProcessController.updateActivityConfigurationListener after the machine decided: each process with a record follows its record launched last (Machine::process_top), recorded in
    /// Tasks (what process_configuration reads). Returns the processes whose followed Task changed, with the thread to tell them by.
    /// A process with no record in any Task is left as it is: it may be bound for its first launch (bind_configuration) and not pushed yet; one whose records all went keeps its last Task
    /// until it dies (activity.rs forgets it then) where AOSP returns it to the global configuration -- not observable while the services end a process whose Task emptied (kill_task_processes).
    fn follow_process_tops(&self, m: &Lifecycle) -> Vec<(i32, Strong<dyn IApplicationThread>)> {
        let mut seen: Vec<i32> = Vec::new();
        let mut changed = Vec::new();
        for owner in m.owners() {
            let Some(thread) = &owner.thread else {
                continue;
            };
            if seen.contains(&owner.pid) {
                continue;
            }
            seen.push(owner.pid);
            let Some(top) = m.process_top(|o| o.pid == owner.pid) else {
                continue;
            };
            if self.tasks.set_process_task(owner.pid, Some(top)) {
                log(format_args!(
                    "process {} configuration follows task {}",
                    owner.pid,
                    top.raw()
                ));
                changed.push((owner.pid, thread.clone()));
            }
        }
        changed
    }

    /// bindApplication's configuration (ActivityTaskManagerService.preBindApplication:6792-6809): a process started for the launch of an activity into `task` follows that Task from the
    /// bind, so its Application starts with the configuration its activity will have; any other process (`task` None) gets the global one. Set either way: a reused pid starts clean.
    pub(crate) fn bind_configuration(&self, pid: i32, task: Option<TaskId>) -> Configuration {
        self.tasks.set_process_task(pid, task);
        process_configuration(&*self.tasks, pid)
    }

    /// A process finished its attach (finishAttachApplication -> realStartActivityLocked, ActivityTaskSupervisor.java:1131-1162): later starts run activities in it, and the records waiting
    /// for its pid are launched (their Task advances, the launch still waits for a Pausing record of the Task).
    pub(crate) fn attached(&self, proc: AttachedProc) {
        let mut m = self.machine();
        if let Some(hold) = self.holds().get_mut(&proc.pid) {
            hold.proc = Some(proc);
            return;
        }
        self.attach_proc(&mut m, proc);
    }

    fn holds(&self) -> MutexGuard<'_, BTreeMap<i32, LaunchHold>> {
        self.launch_holds.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The process `pid` opens the window of `task` while it starts: its launches wait for that window's size. No effect once it has attached.
    pub(crate) fn hold_launch(&self, pid: i32, task: TaskId) {
        let _m = self.machine();
        if !self.procs().iter().any(|p| p.pid == pid) {
            self.holds().insert(pid, LaunchHold { task, proc: None });
        }
    }

    /// The window of `task` has its size, will have none, or its Task goes: what waited for it launches now.
    pub(crate) fn release_launch(&self, task: TaskId) {
        let mut m = self.machine();
        let released: Vec<AttachedProc> = {
            let mut holds = self.holds();
            let pids: Vec<i32> = holds
                .iter()
                .filter(|(_, h)| h.task == task)
                .map(|(&pid, _)| pid)
                .collect();
            pids.iter()
                .filter_map(|pid| holds.remove(pid)?.proc)
                .collect()
        };
        for proc in released {
            log(format_args!(
                "activity launch released pid={} task {} at={}",
                proc.pid,
                task.raw(),
                atl_diag::wall_stamp()
            ));
            self.attach_proc(&mut m, proc);
        }
    }

    fn attach_proc(&self, m: &mut Lifecycle, proc: AttachedProc) {
        let (pid, thread) = (proc.pid, proc.thread.clone());
        let held = self.is_held(&proc.process);
        {
            let mut procs = self.procs();
            procs.retain(|p| p.pid != pid);
            procs.push(proc);
        }
        if !held {
            self.attach_waiting(m, pid, &thread);
        }
    }

    fn attach_waiting(&self, m: &mut Lifecycle, pid: i32, thread: &Strong<dyn IApplicationThread>) {
        let commands = m.attach(
            |o| o.pid == pid,
            |o| {
                if o.thread.is_none() {
                    o.thread = Some(thread.clone());
                }
            },
        );
        self.note_settle(m);
        self.send(m, commands);
    }

    /// The record `token` (a start's [`Started::waiting`]) runs in the process `pid`, which was found or started for it: launched at once when `pid` has attached, else at its attach.
    pub(crate) fn bind_waiting(&self, token: &SpIBinder, pid: i32) {
        let mut m = self.machine();
        if let Some(o) = m.owner_mut(token).filter(|o| o.thread.is_none()) {
            o.pid = pid;
        }
        let thread = self
            .procs()
            .iter()
            .find(|p| p.pid == pid && !self.is_held(&p.process))
            .map(|p| p.thread.clone());
        if let Some(thread) = thread {
            self.attach_waiting(&mut m, pid, &thread);
        }
    }

    /// A record waits for the process `pid` to attach.
    pub(crate) fn waits(&self, pid: i32) -> bool {
        self.machine().waits(|o| o.pid == pid)
    }

    /// The process of the record `token` could not be started: the record is dropped, its owed result answered RESULT_CANCELED, its caller resumes.
    pub(crate) fn start_failed(&self, token: &SpIBinder) {
        let mut m = self.machine();
        let commands = m.drop_record(token);
        self.note_settle(&m);
        self.send(&m, commands);
    }

    /// The root activity (the launcher, or the boot's home: `category` names which start) of a package whose process `pid` was just started (or is running) with its Task `task` (made at the start):
    /// the record is pushed waiting for the process, and launched at its attach ([`Self::attached`]), as any activity of a process that is not attached.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_root(
        &self,
        pid: i32,
        uid: u32,
        package: &str,
        category: &str,
        decl: &ActivityInfo,
        task: TaskId,
    ) -> SpIBinder {
        let packages = self.packages.snapshot();
        // machine -> tasks: the order send takes too
        let mut m = self.machine();
        let thread = None;
        let token = token::new();
        self.tasks.bind_token(token.clone(), task);
        crate::size_compat::apply(&self.tasks, task, decl, packages.by_name(package));
        let intent = Intent {
            action: Some(ACTION_MAIN.into()),
            categories: vec![Some(category.into())],
            flags: NEW_TASK,
            component: Some(ComponentName {
                package: package.to_owned(),
                class: decl.component.item.name.clone().unwrap_or_default(),
            }),
            ..Default::default()
        };
        let owner = Owner {
            thread,
            pid,
            uid,
            package: package.to_owned(),
            intent: intent.clone(),
            affinity: decl.task_affinity.clone(),
            launch_mode: decl.launch_mode,
            component: decl.component.item.name.clone().unwrap_or_default(),
            reported: self.launch_config(task),
            declared: packages
                .by_name(package)
                .map_or(0, |_| real_config_changes(decl)),
            relaunching: false,
            entry: true,
            task_label: None,
            orientation: decl.screen_orientation,
            bounds: crate::packages::bounds_input(decl),
        };
        // the Task's size came from this root's orientation (Tasks::opening_size): the base the first top change is compared with
        self.tasks
            .replace_top_orientation(task, decl.screen_orientation);
        let launch = Launch {
            package: package.to_owned(),
            decl: decl.clone(),
            ident: self.next_ident(),
            intent,
        };
        let push = Push {
            no_history: crate::packages::declared(decl, uid).no_history,
            waiting: true,
            occludes_parent: occludes_parent(packages.by_name(package), decl),
            ..Push::default()
        };
        let commands = m.push_with(task, token.clone(), owner, launch, push);
        self.note_settle(&m);
        self.send(&m, commands);
        token
    }

    /// startActivity as `who`, the one start path of startActivity and of a PendingIntent's start (ActivityTaskService::startActivityIntentSender): validate, choose the Task
    /// (activity_start::decide over every Task with a record of the calling uid or of the sender's: the source's Task is in the sender's), then reuse a record or push a new one and send its launch.
    /// Ok: the START code (>= 0 started, else refused) and the Task whose window must open or come to front. A foreign resultTo (not one of this caller's records) is no source.
    /// The new record runs in the process of its declaration (the caller's, an attached one, or a [`Started::waiting`] one the caller starts); a new Task is minted here, under the machine lock, shown by that process (plan S2 Ordering).
    pub(crate) fn start_as(
        &self,
        who: StartAs<'_>,
        args: StartArgs<'_>,
    ) -> Result<Started, Status> {
        let StartAs {
            thread: caller,
            pid: calling_pid,
            uid: real_calling_uid,
            calling_uid,
            calling_package,
            from_home,
        } = who;
        let packages = self.packages.snapshot();
        let StartArgs {
            intent,
            reuse,
            results,
            request_code,
            result_to,
            result_who,
            resolved_type,
        } = args;
        // ActivityStarter.Request.resolveActivity -> ActivityTaskSupervisor.resolveIntent (MATCH_DEFAULT_ONLY, :768-769) -> the package manager's one resolver; resolveActivity stores the
        // found component back into the intent (:712-716), so the rest decides on an explicit start. No match (or a chooser tie, M76: no ResolverActivity) keeps the intent implicit:
        // activity_start refuses it with START_INTENT_NOT_RESOLVED -> ActivityNotFoundException.
        let resolved = intent
            .filter(|i| i.component.is_none())
            .and_then(|i| self.resolve(calling_uid, i, resolved_type));
        let intent = resolved.as_ref().or(intent);
        let component = intent
            .and_then(|i| i.component.as_ref())
            .map(|c| (c.package.as_str(), c.class.as_str()));
        // ActivityStarter.mLaunchFlags start from intent.getFlags() (ActivityStarter.java computeLaunchingTaskFlags); the binder `flags` argument is startFlags (debug / profiling), unused here
        let flags = intent.map_or(0, |i| i.flags);
        let mut m = self.machine();
        let source = result_to.and_then(|t| {
            m.owner(t)
                .filter(|o| {
                    caller.is_some_and(|c| {
                        o.thread
                            .as_ref()
                            .is_some_and(|t| t.as_binder() == c.as_binder())
                    })
                })
                .map(|o| (t.clone(), o.clone()))
        });
        let source_view = source.as_ref().map(|(t, o)| Source {
            uid: o.uid,
            package: &o.package,
            finishing: m.is_finishing(t) == Some(true),
            owes: m.owed(t).is_some(),
        });
        let package = component.and_then(|(p, _)| packages.by_name(p));
        let info = component.and_then(|(_, class)| package.and_then(|p| p.activity(class)));
        let declared = info
            .zip(package)
            .map(|(a, p)| crate::packages::declared(a, p.uid));
        let call = Call {
            calling_uid,
            calling_package,
            real_calling_uid,
            request_code,
            flags,
            component,
            source: source_view,
            from_home,
        };
        // the result the start owes its caller: the source's record, when a result was asked and the source is not finishing (Call::result_requested); with FORWARD_RESULT the source's own,
        // taken from it before the start is decided (ActivityStarter.java:1130-1136; a refused start then answers it cancelled, :1222); none with `results` off
        let mut owed = match (call.result_requested(), &source) {
            (true, Some((to, _))) if call.forwards() => m.take_owed(to).filter(|_| results),
            (true, Some((to, o))) if results => Some(ResultTo {
                token: to.clone(),
                who: result_who.map(str::to_owned),
                request_code,
                caller: (o.package.clone(), o.component.clone()),
            }),
            _ => None,
        };
        // runtime-permissions P1 (maintainer 2026-11-14): no permission controller installed -> the request is answered as dismissed; deleted when PermissionController is the controller (S4)
        if let Some(request) = intent.filter(|_| {
            permission_request::answered_as_dismissed(intent, packages.permission_controller())
        }) {
            let target_sdk = packages
                .by_name(calling_package)
                .map_or(0, |p| p.app().target_sdk_version);
            let data =
                permission_request::dismissed_result(request, calling_package, target_sdk, |p| {
                    self.permissions.check(calling_uid, Some(p))
                });
            atl_diag::answered(
                ATM,
                "startActivity REQUEST_PERMISSIONS (no permission controller: dismissed, P1)",
            );
            log(format_args!(
                "activity permission request from {calling_package} answered as dismissed (no permission controller) owed={} at={}",
                owed.is_some(),
                atl_diag::wall_stamp()
            ));
            let commands = answer_owed(
                &mut m,
                owed.as_ref(),
                permission_request::RESULT_OK,
                Some(data),
            );
            self.note_settle(&m);
            self.send(&m, commands);
            return Ok(Started::code(activity_start::START_SUCCESS));
        }
        // every Task (findTask searches all apps' Tasks: another app's running Task is reused), newest first (the search order until a focused Task is known, plan W4), each with its records
        // bottom -> top as the decision reads them
        let tasks: Vec<(TaskId, Vec<TaskRecordView>)> = m
            .task_ids()
            .rev()
            .map(|task| {
                let records = m
                    .records(task)
                    .map(|(k, o)| TaskRecordView {
                        token: k.clone(),
                        package: o.package.clone(),
                        class: o.component.clone(),
                        affinity: o.affinity.clone(),
                        finishing: m.is_finishing(k) == Some(true),
                        uid: o.uid,
                        launch_mode: o.launch_mode,
                    })
                    .collect();
                (task, records)
            })
            .collect();
        let recs: Vec<Vec<Rec<'_>>> = tasks
            .iter()
            .map(|(_, records)| {
                records
                    .iter()
                    .map(|r| Rec {
                        package: &r.package,
                        class: &r.class,
                        finishing: r.finishing,
                        uid: r.uid,
                        source: source.as_ref().is_some_and(|(t, _)| *t == r.token),
                        launch_mode: r.launch_mode,
                    })
                    .collect()
            })
            .collect();
        let start_key = intent.map(|i| crate::activity::intent_key(i, None));
        let views: Vec<TaskView<'_>> = tasks
            .iter()
            .zip(&recs)
            .map(|((_, records), recs)| {
                // Task.realActivity / rootAffinity / intent: its first root's, kept here as its bottom record's
                let root = records.first();
                TaskView {
                    real_activity: root.map_or(("", ""), |r| (&r.package, &r.class)),
                    root_affinity: root.and_then(|r| r.affinity.as_deref()),
                    recs,
                    // Task.isSameIntentFilter: component and package taken from the base intent, both naming the Task's realActivity
                    same_intent: root
                        .filter(|r| component == Some((&r.package, &r.class)))
                        .and_then(|r| m.owner(&r.token))
                        .zip(start_key.clone())
                        .is_some_and(|(o, mut key)| {
                            let base = crate::activity::intent_key(&o.intent, None);
                            key.component.clone_from(&base.component);
                            key.package.clone_from(&base.package);
                            key.filter_equals(&base)
                        }),
                }
            })
            .collect();
        let target = Target {
            decl: declared.as_ref(),
            holds_permission: declared
                .as_ref()
                .and_then(|d| d.permission.as_deref())
                .is_none_or(|p| self.permissions.check(calling_uid, Some(p))),
            tasks: &views,
            // a uid's visible activity is Lifecycle::visibility, the one derivation ProcessState::Top is made from (activity.rs holdings_locked); the creator's or the sender's allowing is enough
            background: [calling_uid, real_calling_uid]
                .into_iter()
                .map(|uid| {
                    Background::of(Standing {
                        uid,
                        visible: m.visibility(|o| o.uid == uid) == Some(Activity::Visible),
                        permission: self
                            .permissions
                            .check(uid, Some(activity_start::START_ACTIVITIES_FROM_BACKGROUND)),
                        since_launch_or_finish: (uid == real_calling_uid)
                            .then(|| self.since_activity(calling_pid, uid))
                            .flatten(),
                    })
                })
                .fold(Background::Blocked, Background::or),
        };
        let (decl, plan) = match activity_start::decide(&call, target) {
            Ok((_, plan)) => (
                info.expect("decide accepts only a class the package declares"),
                plan,
            ),
            Err(Refusal::Code {
                code,
                reason,
                flags: bits,
            }) => {
                log(format_args!(
                    "activity start refused code={code} ({reason}{}): component={component:?} flags=0x{flags:x} result_to={} request_code={request_code} caller={calling_package} at={}",
                    if bits == 0 {
                        String::new()
                    } else {
                        format!(": {}", activity_start::flag_names(bits))
                    },
                    match (result_to, &source) {
                        (None, _) => "null",
                        (Some(_), None) => "no record",
                        (Some(_), Some(_)) => "record",
                    },
                    atl_diag::wall_stamp()
                ));
                // a refused start answers the result it owes as cancelled (ActivityStarter.java:1220-1222)
                let cancelled = cancel_owed(&mut m, owed.as_ref());
                self.note_settle(&m);
                self.send(&m, cancelled);
                return Ok(Started::code(code));
            }
            // START_ABORTED: the app is told START_SUCCESS, an owed result is answered cancelled (ActivityStarter.handleBackgroundActivityAbort :1545-1553)
            Err(Refusal::Aborted(reason)) => {
                log(format_args!(
                    "activity start aborted ({reason}): component={component:?} flags=0x{flags:x} request_code={request_code} caller={calling_package} uid={calling_uid} pid={calling_pid} at={}",
                    atl_diag::wall_stamp()
                ));
                let cancelled = cancel_owed(&mut m, owed.as_ref());
                self.note_settle(&m);
                self.send(&m, cancelled);
                return Ok(Started::code(activity_start::START_SUCCESS));
            }
            Err(Refusal::Security(msg)) => return Err(security(msg)),
        };
        let mut commands: Vec<Cmd> = Vec::new();
        // the launch flags' NEW_TASK cancels the owed result before the Task is chosen (sendNewTaskResultRequestIfNeeded, ActivityStarter.java:2718, 2846-2849)
        if plan.cancel_result {
            commands.extend(cancel_owed(&mut m, owed.take().as_ref()));
        }
        let Some(intent) = intent else {
            commands.extend(cancel_owed(&mut m, owed.take().as_ref()));
            self.note_settle(&m);
            self.send(&m, commands);
            return Ok(Started::code(activity_start::START_CANCELED));
        };
        if let (Then::Deliver { .. }, false) = (plan.then, reuse) {
            atl_diag::refused(ATM, "startActivity (reuse refused: --no-new-intent)");
            commands.extend(cancel_owed(&mut m, owed.take().as_ref()));
            self.note_settle(&m);
            self.send(&m, commands);
            return Ok(Started::code(activity_start::START_CANCELED));
        }
        // the record is the target's: its package, uid and process (ActivityRecord: info.applicationInfo, processName). An attached process of that (uid, process name) runs it at once,
        // else it waits for the process the caller starts (Started::waiting); the caller's own process is attached, so a same-process start never waits
        let target_package = component.map_or(calling_package, |(p, _)| p);
        let target_uid = package.map_or(calling_uid, |p| p.uid);
        let process = process_name(decl, package);
        let proc = self
            .procs()
            .iter()
            .find(|p| p.uid == target_uid && p.process == process)
            .cloned();
        // a window holds its opener's only in one process: a Task another process shows has none
        let opener = source
            .as_ref()
            .and_then(|(t, _)| m.task_of(t))
            .filter(|&o| {
                proc.as_ref()
                    .is_some_and(|p| self.tasks.host(o) == Some(p.pid))
            });
        // :1964-1973: the singleInstance's instance in another Task is destroyed (destroyIfPossible: it finishes, its owed result answered RESULT_CANCELED)
        if let Some((t, r)) = plan.destroy_elsewhere {
            let other = tasks[t].1[r].token.clone();
            log(format_args!(
                "activity start removes the singleInstance {} of task {} at={}",
                tasks[t].1[r].class,
                tasks[t].0.raw(),
                atl_diag::wall_stamp()
            ));
            commands.extend(m.finish_for_start(&[other]));
        }
        let (task, records): (TaskId, &[TaskRecordView]) = match plan.task {
            Where::Existing(t) => (tasks[t].0, &tasks[t].1),
            Where::New => {
                // a declared display keeps its full size; else AOSP's trampoline rule (the front Task's bounds), else the initial bounds
                let inherited = plan
                    .inherit_from
                    .filter(|_| self.tasks.full_display().is_none())
                    .and_then(|t| self.tasks.size(tasks[t].0));
                let size = inherited.unwrap_or_else(|| {
                    self.tasks
                        .opening_size(&crate::packages::bounds_input(decl))
                });
                // the Task is the target's and is shown by the process of its root activity, as a window of its own; one not running yet is set when it is started (bind_waiting_start)
                let task = self.tasks.new_task(target_uid, target_package, None, size);
                crate::size_compat::apply(&self.tasks, task, decl, package);
                if let Some(p) = &proc {
                    self.tasks.set_host(task, p.pid, false, None);
                }
                log(format_args!(
                    "activity start makes task {} {}x{}{} for {component:?} opener={} at={}",
                    task.raw(),
                    size.width,
                    size.height,
                    if inherited.is_some() {
                        " (inherited)"
                    } else {
                        ""
                    },
                    opener.map_or(0, TaskId::raw),
                    atl_diag::wall_stamp()
                ));
                (task, &[])
            }
        };
        let open = match plan.task {
            Where::New => Some(TaskOpen {
                task,
                opener,
                new: true,
            }),
            Where::Existing(_) if plan.to_front => Some(TaskOpen {
                task,
                opener,
                new: false,
            }),
            Where::Existing(_) => None,
        };
        let token_at = |i: usize| records[i].token.clone();
        if !plan.finish.is_empty() {
            log(format_args!(
                "activity start finishes {} for {component:?} flags=0x{flags:x} at={}",
                plan.finish
                    .iter()
                    .map(|&i| records[i].class.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                atl_diag::wall_stamp()
            ));
        }
        let finished: Vec<SpIBinder> = plan.finish.iter().map(|&i| token_at(i)).collect();
        commands.extend(m.finish_for_start(&finished));
        if plan.then == Then::Keep {
            // moveTaskToFront only: no record, no intent; the result the start would owe stays unanswered (recycleTask)
            if let Some(top) = records.iter().rev().find(|r| !r.finishing)
                && plan.to_front
            {
                m.move_to_top(&top.token);
                self.tasks.raise_token(&top.token);
            }
            self.note_settle(&m);
            self.send(&m, commands);
            return Ok(Started {
                code: plan.code(),
                open,
                waiting: None,
                viewer: None,
            });
        }
        if let Then::Deliver {
            to,
            to_front,
            cancel,
        } = plan.then
        {
            // deliverNewIntent: deliverToCurrentTopIfNeeded cancels the owed result first (:2469); recycleTask's reuse (clear-top, singleTask, reorder) sends none, the result is
            // never answered. START_DELIVERED_TO_TOP: a success code the app does not throw for.
            let instance = token_at(to);
            let referrer = ReferrerIntent {
                intent: intent.clone(),
                referrer: Some(calling_package.to_owned()),
                caller_token: None,
            };
            if cancel {
                commands.extend(cancel_owed(&mut m, owed.take().as_ref()));
            }
            if to_front {
                m.move_to_top(&instance);
                self.tasks.raise_token(&instance);
            }
            commands.extend(
                m.new_intent(&instance, referrer, plan.user_leaving)
                    .unwrap_or_default(),
            );
            self.note_settle(&m);
            self.send(&m, commands);
            return Ok(Started {
                code: plan.code(),
                open,
                waiting: None,
                viewer: None,
            });
        }
        let token = token::new();
        self.tasks.bind_token(token.clone(), task);
        let waiting = proc.is_none();
        let launched_class = decl.component.item.name.clone().unwrap_or_default();
        let owner = Owner {
            thread: proc.as_ref().map(|p| p.thread.clone()),
            pid: proc.as_ref().map_or(0, |p| p.pid),
            uid: target_uid,
            package: target_package.to_owned(),
            intent: intent.clone(),
            affinity: decl.task_affinity.clone(),
            launch_mode: decl.launch_mode,
            component: decl.component.item.name.clone().unwrap_or_default(),
            reported: self.launch_config(task),
            declared: package.map_or(0, |_| real_config_changes(decl)),
            relaunching: false,
            // the root a launcher's tap made (LAUNCH_SOURCE_TYPE_HOME with a main intent): Back moves its Task to the back instead of finishing it
            entry: from_home && plan.task == Where::New && is_main_intent(intent),
            task_label: None,
            orientation: decl.screen_orientation,
            bounds: crate::packages::bounds_input(decl),
        };
        let launch = Launch {
            package: target_package.to_owned(),
            decl: decl.clone(),
            ident: self.next_ident(),
            intent: intent.clone(),
        };
        let push = Push {
            owed,
            no_history: plan.no_history,
            user_leaving: plan.user_leaving,
            waiting,
            occludes_parent: occludes_parent(package, decl),
        };
        // an attached process that is not the Task's host shows the Task as a child toplevel: registered before the launch goes out (machine -> tasks), so its window is admitted
        let viewer = proc
            .as_ref()
            .filter(|p| self.tasks.add_viewer(task, p.pid))
            .map(|p| (task, p.pid));
        commands.extend(m.push_with(task, token.clone(), owner, launch, push));
        self.note_settle(&m);
        self.send(&m, commands);
        Ok(Started {
            code: plan.code(),
            open,
            viewer,
            waiting: waiting.then(|| WaitingStart {
                token,
                uid: target_uid,
                package: target_package.to_owned(),
                process,
                class: launched_class,
            }),
        })
    }

    /// ActivityClientController.onBackPressed's choice for the record with `token`; None when no record has it (isInRootTaskLocked null: nothing happens). A lookup only.
    /// shouldMoveTaskToBack (:1750-1767): the record is its Task's root (the bottom record), the root is the launcher's entry, and the record is the Task's top. isRelativeTaskRootActivity is
    /// false here (no TaskFragments, so no record sits on a finishing root), and no task organizer intercepts (:1728-1735).
    pub(crate) fn back(&self, token: &SpIBinder) -> Option<Back> {
        let m = self.machine();
        let task = m.task_of(token)?;
        let records: Vec<_> = m.records(task).collect();
        let (root, root_owner) = records.first()?;
        let top = records.last().map(|(t, _)| *t);
        Some(
            if *root == token && root_owner.entry && top == Some(token) {
                Back::TaskToBack {
                    uid: root_owner.uid,
                    task,
                }
            } else {
                Back::Finish
            },
        )
    }

    /// `intent` made explicit to the activity the package manager resolves it to for `caller` (visibility, MATCH_DEFAULT_ONLY, priority); None: no activity, or a chooser tie.
    pub(crate) fn resolve(
        &self,
        caller: u32,
        intent: &Intent,
        resolved_type: Option<&str>,
    ) -> Option<Intent> {
        self.resolve_among(caller, intent, resolved_type, |_| true)
    }

    /// [`Self::resolve`] over the candidates whose package `keep` admits.
    pub(crate) fn resolve_among(
        &self,
        caller: u32,
        intent: &Intent,
        resolved_type: Option<&str>,
        keep: impl Fn(&str) -> bool,
    ) -> Option<Intent> {
        let packages = self.packages.snapshot();
        let found = crate::package::resolve_activity_among(
            &packages,
            caller,
            intent,
            resolved_type,
            crate::package::MATCH_DEFAULT_ONLY,
            USER_SYSTEM,
            keep,
        )?;
        let Resolved::Activity(a) = found.info else {
            return None;
        };
        let item = a.component.item;
        let component = ComponentName {
            package: item.package_name?,
            class: item.name?,
        };
        log(format_args!(
            "activity implicit start resolved to {}/{}",
            component.package, component.class
        ));
        Some(Intent {
            component: Some(component),
            ..intent.clone()
        })
    }

    /// ActivityClientController.getCallingRecord:707-710: the (package, class) of the record `token` owes its result to; None when it was not started for a result, already finished, or unknown.
    pub(crate) fn calling(&self, token: &SpIBinder) -> Option<(String, String)> {
        self.machine().owed(token).map(|o| o.caller.clone())
    }

    /// ActivityClientController.getTaskForActivity: no record or a non-root with onlyRoot -> INVALID_TASK_ID.
    pub(crate) fn task_id_for_activity(&self, token: Option<&SpIBinder>, only_root: bool) -> i32 {
        let Some(token) = token else {
            return INVALID_TASK_ID;
        };
        let machine = self.machine();
        let Some(task) = machine.task_of(token) else {
            return INVALID_TASK_ID;
        };
        if only_root && machine.root_of(task) != Some(token) {
            return INVALID_TASK_ID;
        }
        task.raw()
    }

    /// ActivityClientController.activityResumed: the resume ack, logged as `activity resumed <class> at=<stamp>` before the settled change it may cause. False when no record has the token (nothing logged).
    pub(crate) fn resumed(&self, token: &SpIBinder) -> bool {
        let mut m = self.machine();
        let Some(component) = m.owner(token).map(|o| o.component.clone()) else {
            return false;
        };
        log(format_args!(
            "activity resumed {component} at={}",
            atl_diag::wall_stamp()
        ));
        let commands = m.resumed(token);
        self.note_settle(&m);
        self.send(&m, commands);
        true
    }

    /// activityPaused (synchronous): the pause ack. False when no record has the token.
    pub(crate) fn paused(&self, token: &SpIBinder) -> bool {
        let mut m = self.machine();
        if m.phase(token).is_none() {
            return false;
        }
        let component = m
            .owner(token)
            .map(|o| o.component.clone())
            .unwrap_or_default();
        log(format_args!(
            "activity paused {component} at={}",
            atl_diag::wall_stamp()
        ));
        let commands = m.paused(token);
        self.note_settle(&m);
        self.send(&m, commands);
        true
    }

    /// convertToTranslucent (`occludes` false) / convertFromTranslucent: whether it changed the record; false for an unknown token.
    pub(crate) fn set_occludes_parent(&self, token: &SpIBinder, occludes: bool) -> bool {
        let mut m = self.machine();
        let Some((changed, commands)) = m.set_occludes_parent(token, occludes) else {
            return false;
        };
        self.note_settle(&m);
        self.send(&m, commands);
        changed
    }

    /// activityStopped: the stop ack.
    pub(crate) fn stopped(&self, token: &SpIBinder) -> bool {
        let mut m = self.machine();
        if m.phase(token).is_none() {
            return false;
        }
        let component = m
            .owner(token)
            .map(|o| o.component.clone())
            .unwrap_or_default();
        log(format_args!(
            "activity stopped {component} at={}",
            atl_diag::wall_stamp()
        ));
        let commands = m.stopped(token);
        self.note_settle(&m);
        self.send(&m, commands);
        true
    }

    /// The window of `task` is shown or hidden (Machine::set_visible). Logged as `activity task <id> visible=<bool>` before the commands it causes.
    /// No caller yet: the composer's visibility report reaches it in window lifecycle S2.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "S2 sends the composer's visibility report here")
    )]
    pub(crate) fn visibility(&self, task: TaskId, visible: bool) {
        let mut m = self.machine();
        log(format_args!(
            "activity task {} visible={visible} at={}",
            task.raw(),
            atl_diag::wall_stamp()
        ));
        let commands = m.set_visible(task, visible);
        self.note_settle(&m);
        self.send(&m, commands);
    }

    /// finishActivity: the record is finishing and its result (`code`, `data`) goes to its caller (ActivityRecord.finishActivityResults); false when the token names no record.
    /// The result's callerToken stays null: AOSP's per-result caller Binder (content-URI identity) is not modelled.
    pub(crate) fn finish(&self, token: &SpIBinder, code: i32, data: Option<Intent>) -> bool {
        let mut m = self.machine();
        let result = |to: &ResultTo<SpIBinder>| ResultInfo {
            result_who: to.who.clone(),
            request_code: to.request_code,
            result_code: code,
            data,
            caller_token: None,
        };
        let component = m
            .owner(token)
            .map(|o| o.component.clone())
            .unwrap_or_default();
        log(format_args!(
            "activity finish {component} code={code} at={}",
            atl_diag::wall_stamp()
        ));
        // ActivityClientController.finishActivity :503 stamps the process before the finish, and only while it has an activity in a visible Task (setLastActivityFinishTimeIfNeeded)
        if let Some(pid) = m.owner(token).map(|o| o.pid)
            && m.stack()
                .any(|(task, _, o, _)| o.pid == pid && m.is_visible(task))
        {
            self.stamp_activity(pid);
        }
        match m.finish(token, result) {
            Some(commands) => {
                self.note_settle(&m);
                self.send(&m, commands);
                true
            }
            None => false,
        }
    }

    /// The items a relaunch of `token` ends with, decided by the machine from the record's phase (Resume only for a resumed record).
    pub(crate) fn relaunch_items(&self, token: &SpIBinder) -> Vec<Option<ClientTransactionItem>> {
        let mut m = self.machine();
        let steps = m.relaunch(token);
        self.note_settle(&m);
        // a relaunch ends with Resume at most (Machine::relaunch): no Launch, so the pid is never read
        let pid = m.owner(token).map_or(0, |o| o.pid);
        steps
            .into_iter()
            .filter_map(|step| self.item(token, pid, step))
            .map(Some)
            .collect()
    }

    /// The configuration a launch into `task` carries (launch_item: global + the Task's override; ActivityTaskSupervisor.java:1002 setLastReportedConfiguration(procConfig, overrideConfig)):
    /// what the record's `reported` starts from. A Task without a size gets no launch (item refuses it): the global one then.
    fn launch_config(&self, task: TaskId) -> Config {
        match self.tasks.size(task) {
            Some(size) => Config::from(&configuration_of_task(
                &self.tasks,
                &self.tasks.display(),
                task,
                size,
            )),
            None => Config::from(&self.global_configuration()),
        }
    }

    /// ActivityTaskManagerService.getGlobalConfiguration (a caller's own is process_configuration).
    fn global_configuration(&self) -> Configuration {
        global_configuration(
            &self.tasks.display(),
            self.tasks.locale(),
            self.tasks.night(),
            self.tasks.touchscreen(),
        )
    }

    /// The records of `task` with their owners, bottom -> top, that a configuration change of the Task is delivered to: not finishing (ActivityRecord.java:8441-8445 ensureActivityConfiguration
    /// skips a finishing activity; relaunching one re-ran a splash's onCreate, which started its next activity again). A destroyed record is not on the stack, so not listed.
    /// A record not launched yet ([`Phase::Created`]: pushed, its LaunchActivityItem not built) is not listed either: the app has no client record, so a relaunch would fail there (ensureActivityConfiguration skips
    /// an activity with no app). Its launch is built with the configuration of that moment, so its `reported` takes the current one here.
    pub(crate) fn config_records(&self, task: TaskId) -> Vec<(SpIBinder, Owner)> {
        let mut m = self.machine();
        let current = self.launch_config(task);
        let created: Vec<SpIBinder> = m
            .records(task)
            .filter(|(k, _)| m.phase(k) == Some(Phase::Created))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &created {
            if let Some(o) = m.owner_mut(k) {
                o.reported = current.clone();
            }
        }
        m.records(task)
            .filter(|(k, _)| m.is_finishing(k) == Some(false) && !created.contains(k))
            .map(|(k, o)| (k.clone(), o.clone()))
            .collect()
    }

    /// Changes the owner of `token`'s record; false when no record has it.
    pub(crate) fn update_owner(&self, token: &SpIBinder, f: impl FnOnce(&mut Owner)) -> bool {
        self.machine().owner_mut(token).map(f).is_some()
    }

    /// setTaskDescription of `token` with `label`, then the title of its Task; None when no record has the token. Task.updateTaskDescription (Task.java:1919-1932,
    /// setTaskDescriptionFromActivityAboveRoot): forAllActivities walks top -> bottom and stops at the root; the first non-null label wins. Task overlays are not modelled.
    pub(crate) fn set_task_label(
        &self,
        token: &SpIBinder,
        label: Option<String>,
    ) -> Option<TaskTitle> {
        let mut m = self.machine();
        m.owner_mut(token)?.task_label = label;
        let task = m.task_of(token)?;
        let records: Vec<_> = m.records(task).collect();
        let (_, root) = records.first()?;
        Some(TaskTitle {
            task,
            label: records.iter().rev().find_map(|(_, o)| o.task_label.clone()),
            package: root.package.clone(),
            class: root.component.clone(),
        })
    }

    /// setRequestedOrientation of `token`'s record (ActivityRecord.setRequestedOrientation -> setOrientation): the request becomes its mOrientation; when the record is its Task's top it is also the
    /// Task's top orientation ([`Tasks::replace_top_orientation`]). Returns the record's Task, its bounds input for the reshape check AOSP runs on every request
    /// (notifyActivityRequestedOrientationChanged -> DesktopActivityOrientationChangeHandler), and the orientation when the record is its Task's top (`Some`: the request the display turns
    /// to); None when no record has the token.
    pub(crate) fn set_requested_orientation(
        &self,
        token: &SpIBinder,
        orientation: i32,
    ) -> Option<(TaskId, ActivityInput, Option<i32>)> {
        let mut m = self.machine();
        let owner = m.owner_mut(token)?;
        owner.orientation = orientation;
        let input = owner.bounds_input();
        let task = m.task_of(token)?;
        let top = m
            .records(task)
            .last()
            .is_some_and(|(top, _)| top == token)
            .then_some(orientation);
        if top.is_some() {
            self.tasks.replace_top_orientation(task, orientation);
        }
        Some((task, input, top))
    }

    /// ActivityClientController.getRequestedOrientation:843-850: the record's mOrientation (no app-compat override is modelled), SCREEN_ORIENTATION_UNSPECIFIED for no record.
    pub(crate) fn requested_orientation(&self, token: &SpIBinder) -> i32 {
        self.machine()
            .owner(token)
            .map_or(SCREEN_ORIENTATION_UNSPECIFIED, |o| o.orientation)
    }

    /// DesktopActivityOrientationChangeHandler's task-info branch (`:72-81`): a new top activity whose orientation differs from the previous top's is checked as a request. When `token`'s record
    /// is its Task's top: returns the Task, the record's bounds input, its orientation (the request the display turns to) and whether it differs from the Task's top orientation at the last
    /// check (`changed`: the reshape's trigger). The check's value becomes the record's. Called at each resume (the top changes by a push or by a finish, and the new top resumes either way).
    pub(crate) fn top_orientation_checked(
        &self,
        token: &SpIBinder,
    ) -> Option<(TaskId, ActivityInput, i32, bool)> {
        let m = self.machine();
        let task = m.task_of(token)?;
        let (top, owner) = m.records(task).last()?;
        if top != token {
            return None;
        }
        let before = self.tasks.replace_top_orientation(task, owner.orientation);
        let changed = before.is_some_and(|b| b != owner.orientation);
        Some((task, owner.bounds_input(), owner.orientation, changed))
    }

    /// Whether a record of `task` waits for its relaunch.
    pub(crate) fn task_relaunching(&self, task: TaskId) -> bool {
        self.machine().records(task).any(|(_, o)| o.relaunching)
    }

    /// ActivityTaskSupervisor.removeTask's lifecycle half: every record of `task` finishes (Machine::remove_task). True when the shown, unstopped top must report its destroy before the
    /// Task's processes end (cleanUpRemovedTask's wait); false: they may end at once. Logged as `activity remove task <id>` before the commands it causes.
    pub(crate) fn remove_task(&self, task: TaskId) -> bool {
        let mut m = self.machine();
        let wait = m.top_visible(task);
        log(format_args!(
            "activity remove task {} wait={wait} at={}",
            task.raw(),
            atl_diag::wall_stamp()
        ));
        let commands = m.remove_task(task);
        self.note_settle(&m);
        self.send(&m, commands);
        drop(m);
        // the Task's own records are finishing by now; any other the process was started for launches
        self.release_launch(task);
        wait
    }

    /// activityDestroyed (Machine::destroyed): the record's Task and whether it has nothing left (its window goes), the record's process and whether it has no activity record left anywhere
    /// (it ends, M29); None for no destroying record.
    pub(crate) fn destroyed(&self, token: &SpIBinder) -> Option<Destroyed> {
        let mut m = self.machine();
        let (task, task_empty, owner) = m.destroyed(token)?;
        let pid = owner.pid;
        Some(Destroyed {
            task,
            task_empty,
            pid,
            idle: !m.holds_any(|o| o.pid == pid),
            pid_left: !m.records(task).any(|(_, o)| o.pid == pid),
        })
    }

    /// A record of the app `uid` is in `task`, in any process: the app may size and close the Task as its child window shows it (registry SET_BOUNDS, REMOVE_TASK).
    pub(crate) fn has_record(&self, task: TaskId, uid: u32) -> bool {
        self.machine().records(task).any(|(_, o)| o.uid == uid)
    }

    /// The process `pid` is being killed: no later start runs in it. Its records leave at its death ([`Self::process_died`]).
    pub(crate) fn detached(&self, pid: i32) {
        self.drop_hold(pid);
        self.procs().retain(|p| p.pid != pid);
    }

    /// The process is gone: nothing of it is left to launch.
    fn drop_hold(&self, pid: i32) {
        let _m = self.machine();
        self.holds().remove(&pid);
    }

    /// The process named `old` while its start waited has started as `new`: the records waiting for it follow.
    pub(crate) fn rebind(&self, old: i32, new: i32) {
        let mut m = self.machine();
        for o in m.owners_mut().filter(|o| o.pid == old) {
            o.pid = new;
        }
    }

    /// A record of the app `uid` is in some Task (an app with a window: registry REPORT_MONITOR).
    pub(crate) fn has_record_any(&self, uid: u32) -> bool {
        self.machine().holds_any(|o| o.uid == uid)
    }

    /// A record of the process `pid` is in a Task other than `task` (Machine::holds_other_task).
    pub(crate) fn holds_other_task(&self, task: TaskId, pid: i32) -> bool {
        self.machine().holds_other_task(task, |o| o.pid == pid)
    }

    /// A record of the process `pid` is live in some Task, not finishing (Machine::holds_live): the process has an activity the app did not end, on screen or not.
    pub(crate) fn hosts_activity(&self, pid: i32) -> bool {
        self.machine().holds_live(|o| o.pid == pid)
    }

    /// uid_state::Holdings.activity of the process `pid` (Machine::visibility).
    pub(crate) fn activity_state(&self, pid: i32) -> Option<Activity> {
        self.machine().visibility(|o| o.pid == pid)
    }

    /// The process `pid` died, attached or not: its launched records leave the stack (Machine::drop_owned), the results they owed are answered RESULT_CANCELED and the callers resume. With
    /// `restart`, a record never launched into it survives, unbound, for the caller to start a process for (Machine::release_unlaunched); without it (a force stop, which finishes every
    /// activity of the package; a process that never attached, whose pending starts AOSP finishes: onProcessRemoved) those leave too.
    pub(crate) fn process_died(&self, pid: i32, restart: bool) -> Died {
        let packages = self.packages.snapshot();
        let mut m = self.machine();
        self.procs().retain(|p| p.pid != pid);
        self.holds().remove(&pid);
        let of = |o: &Owner| o.pid == pid;
        let kept = if restart {
            m.release_unlaunched(of, |o| {
                o.pid = 0;
                o.thread = None;
            })
        } else {
            Vec::new()
        };
        let restart = kept
            .into_iter()
            .filter_map(|token| {
                let o = m.owner(&token)?;
                let launch = m.launch(&token)?;
                Some(WaitingStart {
                    uid: o.uid,
                    package: o.package.clone(),
                    process: process_name(&launch.decl, packages.by_name(&o.package)),
                    class: o.component.clone(),
                    token,
                })
            })
            .collect();
        let finished = !m.holds_live(of);
        let commands = m.drop_owned(of);
        self.note_settle(&m);
        self.send(&m, commands);
        Died { finished, restart }
    }

    /// No activity record is left in any Task.
    pub(crate) fn no_records(&self) -> bool {
        self.machine().is_empty()
    }

    /// RunningTasks.java:141 considers leaf tasks with a non-finishing activity and the caller's effective UID.
    pub(crate) fn running_tasks(
        &self,
        uid: u32,
        max_num: i32,
        keep_intent_extra: bool,
    ) -> Vec<Option<ActivityManager_RunningTaskInfo>> {
        let limit = max_num.max(0) as usize;
        let m = self.machine();
        let machine = &*m;
        let candidates = [true, false].into_iter().flat_map(|visible| {
            machine
                .task_ids()
                .rev()
                .filter(move |&id| machine.is_visible(id) == visible)
        });
        candidates
            .filter_map(|id| self.task_info(machine, id, uid, !keep_intent_extra))
            .take(limit)
            .map(|task| {
                Some(ActivityManager_RunningTaskInfo {
                    id: task.task_id,
                    task,
                })
            })
            .collect()
    }

    fn task_info(
        &self,
        m: &Lifecycle,
        id: TaskId,
        uid: u32,
        strip_extras: bool,
    ) -> Option<TaskInfo> {
        if self.tasks.owner(id) != Some(uid) {
            return None;
        }
        let mut records = m
            .records(id)
            .filter(|(token, _)| m.is_finishing(token) == Some(false));
        let (_, base) = records.next()?;
        let mut top = base;
        let mut count = 1;
        for (_, owner) in records {
            top = owner;
            count += 1;
        }
        let size = self.tasks.size(id)?;
        let token = self.tasks.container_token(id, token::new)?;
        let component = |owner: &Owner| ComponentName {
            package: owner.package.clone(),
            class: owner.component.clone(),
        };
        // Task.java:3365 snapshots the base intent, with cloneFilter for a running-task query.
        let base_intent = if strip_extras {
            Intent {
                action: base.intent.action.clone(),
                data: base.intent.data.clone(),
                r#type: base.intent.r#type.clone(),
                identifier: base.intent.identifier.clone(),
                flags: base.intent.flags,
                package: base.intent.package.clone(),
                component: base.intent.component.clone(),
                categories: base.intent.categories.clone(),
                ..Default::default()
            }
        } else {
            base.intent.clone()
        };
        let visible = m.is_visible(id);
        Some(TaskInfo {
            user_id: atl_services_types::permission::user_id(uid) as i32,
            task_id: id.raw(),
            effective_uid: uid as i32,
            is_running: true,
            base_intent: Some(base_intent),
            base_activity: Some(component(base)),
            top_activity: (top.uid == uid).then(|| component(top)),
            real_activity: Some(component(base)),
            num_activities: count,
            task_description: Some(ActivityManager_TaskDescription {
                label: top.task_label.clone(),
                ..Default::default()
            }),
            configuration: configuration_of_task(&self.tasks, &self.tasks.display(), id, size),
            token: Some(token),
            is_visible: visible,
            is_visible_requested: visible,
            ..Default::default()
        })
    }
}

/// IActivityTaskManager's activity lifecycle, configuration and caller-owned task queries.
pub struct ActivityTaskService {
    atm: Arc<ActivityTasks>,
    /// the processes: opens a start's Task window and starts the process a record waits for
    am: ActivityManager,
    /// StartArgs::reuse
    reuse: bool,
    /// StartArgs::results
    results: bool,
    /// ActivityTaskManagerService.GL_ES_VERSION: `ro.opengles.version` at service start, 0 (GL_ES_VERSION_UNDEFINED) when unset
    gl_es_version: i32,
}

impl ActivityTaskService {
    pub fn new(am: ActivityManager, reuse: bool, results: bool, gl_es_version: i32) -> Self {
        ActivityTaskService {
            atm: am.activity_tasks(),
            am,
            reuse,
            results,
            gl_es_version,
        }
    }

    /// One start as `who`, then the host-side work its outcome asks for (the one path of startActivity and startActivityIntentSender). Ok: the START code.
    fn start_and_open(&self, who: StartAs<'_>, args: StartArgs<'_>) -> binder::Result<i32> {
        let started = self.atm.start_as(who, args)?;
        // after the machine lock: the activity service takes its state lock for the new Task's uid bookkeeping, then asks the host for the window
        if let Some(open) = started.open {
            self.am.task_opened(open);
        }
        // the new record runs in an attached process that is not its Task's host: that process opens a child toplevel for the Task
        if let Some((task, pid)) = started.viewer {
            self.am.viewer_started(task, pid);
        }
        // the new record waits for a process that is not attached: it is found or started and the record bound to it, off the machine lock
        if let Some(waiting) = started.waiting {
            self.am.bind_waiting_start(waiting);
        }
        self.am.report_use();
        Ok(started.code)
    }

    /// `reuse` false: the test-only `--no-new-intent` (StartArgs::reuse); `results` false: the test-only `--no-activity-result` (StartArgs::results).
    pub fn new_binder(
        am: ActivityManager,
        reuse: bool,
        results: bool,
        gl_es_version: i32,
    ) -> SpIBinder {
        BnActivityTaskManager::new_binder(
            ActivityTaskService::new(am, reuse, results, gl_es_version),
            BinderFeatures::default(),
        )
        .as_binder()
    }
}

impl Interface for ActivityTaskService {}

/// ActivityTaskManagerService.assertPackageMatchesCallingUid (:2360, first step of startActivityAsUser :1278): `package` must be the calling uid's (isSameApp :2349: uid 0 and SYSTEM_UID
/// exactly pass), else SecurityException "Permission Denial: package=<p> does not belong to uid=<uid>".
fn assert_package_matches_calling_uid(
    packages: &Packages,
    uid: u32,
    package: &str,
) -> Result<(), Status> {
    if uid == ROOT_UID || uid == SYSTEM_UID || packages.is_same_app(package, uid) {
        return Ok(());
    }
    Err(security(&format!(
        "Permission Denial: package={package} does not belong to uid={uid}"
    )))
}

struct AppTask {
    atm: Arc<ActivityTasks>,
    id: TaskId,
    uid: u32,
}

impl Interface for AppTask {}

impl IAppTask for AppTask {
    /// AppTaskImpl.java:55,95 restrict the handle to the acquiring UID, system and root.
    fn r#getTaskInfo(&self) -> binder::Result<Option<ActivityManager_RecentTaskInfo>> {
        let caller = ThreadState::get_calling_uid();
        if caller != self.uid && caller != SYSTEM_UID && caller != ROOT_UID {
            return Err(security("Caller does not own this app task"));
        }
        let m = self.atm.machine();
        let Some(task) = self.atm.task_info(&m, self.id, self.uid, false) else {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("Unable to find task ID {}", self.id.raw())),
            ));
        };
        Ok(Some(ActivityManager_RecentTaskInfo {
            id: task.task_id,
            persistent_id: task.task_id,
            task,
        }))
    }
}

impl IActivityTaskManager for ActivityTaskService {
    /// RecentTasks.java:928 selects by effective UID and base package.
    fn r#getAppTasks(
        &self,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<SpIBinder>>>> {
        let uid = ThreadState::get_calling_uid();
        let Some(package) = calling_package else {
            return Err(security("getAppTasks: no calling package"));
        };
        assert_package_matches_calling_uid(&self.atm.packages.snapshot(), uid, package)?;
        let m = self.atm.machine();
        let tasks = m
            .task_ids()
            .rev()
            .filter(|&id| {
                self.atm.tasks.owner(id) == Some(uid)
                    && self.atm.tasks.package(id).as_deref() == Some(package)
            })
            .map(|id| {
                Some(
                    BnAppTask::new_binder(
                        AppTask {
                            atm: self.atm.clone(),
                            id,
                            uid,
                        },
                        BinderFeatures::default(),
                    )
                    .as_binder(),
                )
            })
            .collect();
        Ok(Some(tasks))
    }

    fn r#getTasks(
        &self,
        max_num: i32,
        _filter_only_visible_recents: bool,
        keep_intent_extra: bool,
        display_id: i32,
    ) -> binder::Result<Option<Vec<Option<ActivityManager_RunningTaskInfo>>>> {
        let tasks = if display_id == -1 || display_id == 0 {
            self.atm
                .running_tasks(ThreadState::get_calling_uid(), max_num, keep_intent_extra)
        } else {
            Vec::new()
        };
        Ok(Some(tasks))
    }

    fn r#startActivity(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
        intent: Option<&Intent>,
        resolved_type: Option<&str>,
        result_to: Option<&SpIBinder>,
        result_who: Option<&str>,
        request_code: i32,
        _start_flags: i32,
        _profiler_info: Option<&ProfilerInfo>,
        _options: Option<&Bundle>,
    ) -> binder::Result<i32> {
        let calling_uid = ThreadState::get_calling_uid();
        let Some(calling_package) = calling_package else {
            return Err(security("startActivity: no calling package"));
        };
        assert_package_matches_calling_uid(
            &self.atm.packages.snapshot(),
            calling_uid,
            calling_package,
        )?;
        let pid = ThreadState::get_calling_pid();
        let who = match caller {
            Some(caller) => StartAs::own(caller, pid, calling_uid, calling_package),
            None => StartAs::without_caller(pid, calling_uid, calling_package)?,
        };
        let args = StartArgs {
            intent,
            reuse: self.reuse,
            results: self.results,
            request_code,
            result_to,
            result_who,
            resolved_type,
        };
        self.start_and_open(who, args)
    }

    /// ActivityTaskManagerService.startActivityIntentSender (:1319-1355) -> PendingIntentRecord.sendInner (PendingIntentRecord.java:465-720) for an activity record: the start runs as the record's
    /// creator (uid, package: permission, export and resolution checks, the Task's owner), made by the sender (the caller: resultTo's process and the realCallingUid), through the one start path.
    /// A RuntimeException of the start (the SecurityException of the export check) is swallowed and the call answers START_SUCCESS (:696-700). A record of another kind is sent as that kind
    /// ([`pending_intent::PendingIntents::send_with_result`]: its flagsMask / flagsValues are not applied, counted). Not modelled: addCreatorToken, the app-switch state, ActivityOptions
    /// (the launch flags and background-start modes), getActivities (an array of intents: refused START_CANCELED).
    fn r#startActivityIntentSender(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        target: Option<&Strong<dyn IIntentSender>>,
        allowlist_token: Option<&SpIBinder>,
        fill_in_intent: Option<&Intent>,
        resolved_type: Option<&str>,
        result_to: Option<&SpIBinder>,
        result_who: Option<&str>,
        request_code: i32,
        flags_mask: i32,
        flags_values: i32,
        options: Option<&Bundle>,
    ) -> binder::Result<i32> {
        let mut fill_in = fill_in_intent.cloned();
        if let Some(intent) = &mut fill_in {
            if intent.has_file_descriptors() {
                return Err(illegal_argument("File descriptors passed in Intent"));
            }
            intent.extended_flags &= !EXTENDED_FLAG_FILTER_MISMATCH;
        }
        // `target instanceof PendingIntentRecord`: a record is a local binder of this service, an app's own IIntentSender is remote
        let Some(target) = target.filter(|t| !t.as_binder().is_remote()) else {
            return Err(illegal_argument("Bad PendingIntent object"));
        };
        let binder = target.as_binder();
        let pending = self.am.pending_intents();
        let fill = ActivityFill {
            fill_in: fill_in.as_ref(),
            resolved_type,
            flags_mask,
            flags_values,
        };
        let send = match pending.take_activity(&binder, fill) {
            ActivityTake::Cancelled => return Ok(activity_start::START_CANCELED),
            ActivityTake::OtherKind => {
                if flags_mask != 0 {
                    atl_diag::answered(
                        ATM,
                        "startActivityIntentSender of a record that is no activity send (flagsMask not applied)",
                    );
                }
                return pending.send_with_result(
                    target,
                    pending_intent::SendRequest {
                        code: 0,
                        intent: fill_in.as_ref(),
                        resolved_type,
                        allowlist_token,
                        finished: None,
                        required_permission: None,
                        options,
                    },
                );
            }
            ActivityTake::Activity(send) => send,
        };
        let sender_uid = ThreadState::get_calling_uid();
        let sender_pid = ThreadState::get_calling_pid();
        if self.atm.drop_intent_sender.load(Ordering::Relaxed) {
            atl_diag::refused(
                ATM,
                "startActivityIntentSender (dropped: --no-intent-sender-start)",
            );
            return Ok(activity_start::START_SUCCESS);
        }
        if send.intents > 1 {
            atl_diag::refused(
                ATM,
                "startActivityIntentSender (getActivities: several intents)",
            );
            return Ok(activity_start::START_CANCELED);
        }
        log(format_args!(
            "intent sender start {} uid={} by uid={sender_uid} pid={sender_pid} for {:?} at={}",
            send.package,
            send.uid,
            send.intent
                .component
                .as_ref()
                .map(|c| format!("{}/{}", c.package, c.class)),
            atl_diag::wall_stamp()
        ));
        let args = StartArgs {
            intent: Some(&send.intent),
            reuse: self.reuse,
            results: self.results,
            request_code,
            result_to,
            result_who,
            resolved_type: send.resolved_type.as_deref(),
        };
        let who = StartAs {
            thread: caller,
            pid: sender_pid,
            uid: sender_uid,
            calling_uid: send.uid,
            calling_package: &send.package,
            from_home: false,
        };
        match self.start_and_open(who, args) {
            Ok(code) => Ok(code),
            // PendingIntentRecord.sendInner :696-700 logs the RuntimeException and answers START_SUCCESS
            Err(e) => {
                atl_diag::answered(
                    ATM,
                    "startActivityIntentSender (the start threw: swallowed as AOSP does)",
                );
                log(format_args!(
                    "intent sender start of {} threw {e:?} at={}",
                    send.package,
                    atl_diag::wall_stamp()
                ));
                Ok(activity_start::START_SUCCESS)
            }
        }
    }

    fn r#getActivityClientController(
        &self,
    ) -> binder::Result<Option<Strong<dyn IActivityClientController>>> {
        let controller = <dyn IActivityClientController>::try_from(self.atm.controller())?;
        Ok(Some(controller))
    }

    fn r#getDeviceConfigurationInfo(&self) -> binder::Result<Option<ConfigurationInfo>> {
        // getGlobalConfigurationForCallingPid: the caller's process configuration
        Ok(Some(device_configuration_info(
            &process_configuration(&*self.atm.tasks, ThreadState::get_calling_pid()),
            self.gl_es_version,
        )))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use atl_aidl::aidl::android::app::IApplicationThread::BnApplicationThread;
    use atl_parcelables::codecs::android::os::Bundle::Value;
    use atl_services_types::display_model::DisplayModel;

    use super::*;
    use crate::tasks::TaskSize;

    pub(crate) const PACKAGE: &str = "com.example.player";
    const LAUNCHER: &str = "com.example.player.Main";
    const VIDEO: &str = "com.example.player.Video";
    pub(crate) const UID: u32 = 10_123;
    /// the app process's pid: any value, the tests' app runs one process
    pub(crate) const PID: i32 = 4242;
    /// the request code of a startActivityForResult
    const REQUEST_CODE: i32 = 1131;

    /// Keeps every transaction scheduled on it, in order.
    struct Thread {
        scheduled: Arc<Mutex<Vec<ClientTransaction>>>,
    }

    impl Interface for Thread {}

    impl IApplicationThread for Thread {
        fn r#scheduleTransaction(
            &self,
            transaction: Option<&ClientTransaction>,
        ) -> binder::Result<()> {
            let transaction = transaction.cloned().unwrap_or_default();
            self.scheduled
                .lock()
                .expect("transactions lock")
                .push(transaction);
            Ok(())
        }
    }

    /// The app thread binder, and the list the services' transactions for it are kept in.
    pub(crate) fn app_thread() -> (
        Strong<dyn IApplicationThread>,
        Arc<Mutex<Vec<ClientTransaction>>>,
    ) {
        let scheduled = Arc::new(Mutex::new(Vec::new()));
        let thread = BnApplicationThread::new_binder(
            Thread {
                scheduled: Arc::clone(&scheduled),
            },
            BinderFeatures::default(),
        );
        (thread, scheduled)
    }

    /// `name` as the manifest declares it: standard launch mode (LAUNCH_MULTIPLE = 0), no attribute beyond its name.
    fn decl(name: &str) -> ActivityInfo {
        crate::packages::fixture::activity(PACKAGE, name)
    }

    /// One installed package: its launcher and one video activity.
    fn fixture_atm() -> ActivityTasks {
        let mut record = crate::packages::fixture::record(PACKAGE);
        record.uid = UID;
        record.info.activities = Some(vec![Some(decl(LAUNCHER)), Some(decl(VIDEO))]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![record],
            BTreeMap::new(),
        )));
        ActivityTasks::new(
            Arc::clone(&packages),
            Arc::new(Permissions::new(&packages.snapshot())),
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            token::new(),
        )
    }

    /// R7-9: ActivityTaskManagerService.java:2349-2368: the calling package must be the calling uid's; uid 0 and SYSTEM_UID (1000) exactly pass; another app's uid, or SYSTEM_UID in user 1
    /// (101000: isSameApp compares the uid, not its app id), gets SecurityException with AOSP's message.
    #[test]
    fn calling_package_must_be_the_callers() {
        let atm = fixture_atm();
        let other = UID + 1;
        assert!(assert_package_matches_calling_uid(&atm.packages.snapshot(), UID, PACKAGE).is_ok());
        for uid in [0, 1000] {
            assert!(
                assert_package_matches_calling_uid(&atm.packages.snapshot(), uid, PACKAGE).is_ok()
            );
        }
        for uid in [other, 101_000] {
            let e = assert_package_matches_calling_uid(&atm.packages.snapshot(), uid, PACKAGE)
                .unwrap_err();
            assert_eq!(e.exception_code(), binder::ExceptionCode::SECURITY);
            let want = format!("Permission Denial: package={PACKAGE} does not belong to uid={uid}");
            assert!(e.get_description().contains(&want), "{e:?}");
        }
    }

    /// `am start` (atl-am): the shell uid names com.android.shell, which a device has installed under sharedUserId android.uid.shell, so isSameApp passes as there; an app naming it does not.
    #[test]
    fn shell_start_passes_as_the_shell_package() {
        const SHELL: &str = "com.android.shell";
        let atm = fixture_atm();
        let shell_uid = atl_services_types::permission::SHELL_UID;
        assert!(
            assert_package_matches_calling_uid(&atm.packages.snapshot(), shell_uid, SHELL).is_ok()
        );
        assert!(
            assert_package_matches_calling_uid(&atm.packages.snapshot(), shell_uid, PACKAGE)
                .is_err()
        );
        assert!(assert_package_matches_calling_uid(&atm.packages.snapshot(), UID, SHELL).is_err());
    }

    /// The launcher record, pushed and launched as finishAttachApplication does it; returns its token.
    fn attach_launcher(atm: &ActivityTasks, thread: &Strong<dyn IApplicationThread>) -> SpIBinder {
        attach_launcher_with_task(atm, thread).1
    }

    pub(crate) fn attach_launcher_with_task(
        atm: &ActivityTasks,
        thread: &Strong<dyn IApplicationThread>,
    ) -> (TaskId, SpIBinder) {
        let task = atm.tasks.new_task(
            UID,
            PACKAGE,
            PID,
            TaskSize {
                width: 480,
                height: 800,
            },
        );
        (task, launch_launcher(atm, thread, task))
    }

    /// The launcher's record pushed waiting for the process at its start, then launched at the process's attach (the order of Inner::open_task and attach_activities).
    fn launch_launcher(
        atm: &ActivityTasks,
        thread: &Strong<dyn IApplicationThread>,
        task: TaskId,
    ) -> SpIBinder {
        let root = atm.push_root(PID, UID, PACKAGE, CATEGORY_LAUNCHER, &decl(LAUNCHER), task);
        atm.attached(AttachedProc {
            activity_at: None,
            pid: PID,
            uid: UID,
            process: PACKAGE.to_owned(),
            thread: thread.clone(),
        });
        root
    }

    /// The intent of the LaunchActivityItem scheduled for `class`, as the app thread received it.
    fn intent_of(scheduled: &Mutex<Vec<ClientTransaction>>, class: &str) -> Intent {
        scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .filter_map(|item| match item {
                ClientTransactionItem::LaunchActivity(launch) => launch.intent.clone(),
                _ => None,
            })
            .find(|i| i.component.as_ref().is_some_and(|c| c.class == class))
            .expect("a LaunchActivityItem for the class")
    }

    /// A held attach launches nothing until the window's size, its Task's removal, or never once the process is gone.
    #[test]
    fn a_held_launch_waits_for_its_release() {
        let launches = |release: &dyn Fn(&ActivityTasks, TaskId)| {
            let atm = filtered_atm(true, SDK_U);
            let (thread, scheduled) = app_thread();
            let task = atm.tasks.new_task(
                UID,
                PACKAGE,
                Some(PID),
                TaskSize {
                    width: 480,
                    height: 800,
                },
            );
            atm.hold_launch(PID, task);
            launch_launcher(&atm, &thread, task);
            let before = scheduled.lock().expect("transactions lock").len();
            assert_eq!(before, 0, "launched while held");
            release(&atm, task);
            let sent = scheduled.lock().expect("transactions lock");
            sent.iter()
                .flat_map(|t| t.items.iter().flatten())
                .filter(|i| matches!(i, ClientTransactionItem::LaunchActivity(_)))
                .count()
        };
        assert_eq!(launches(&|atm, task| atm.release_launch(task)), 1);
        // the removed Task's record is finishing: nothing of it launches, and the hold is gone
        assert_eq!(
            launches(&|atm, task| {
                atm.remove_task(task);
                assert!(atm.holds().is_empty(), "hold kept after the removal");
            }),
            0
        );
        assert_eq!(
            launches(&|atm, task| {
                atm.process_died(PID, false);
                assert!(atm.holds().is_empty(), "hold kept after the death");
                atm.release_launch(task);
            }),
            0
        );
    }

    /// ActivityTaskSupervisor.java:1001: the launch carries the activity's merged override = its freeform Task's. TaskFragment.computeConfigResourceOverrides: a freeform Task's bounds and
    /// appBounds are the Task's own (here from the origin); maxBounds is inherited from DisplayContent.computeScreenConfiguration:2488 (the display; ActivityRecord sandboxes it only for
    /// size-compat); WINDOWING_MODE_FREEFORM = 5 (WindowConfiguration.java:113). Values: a 562x900 Task on a 1920x1200 display.
    #[test]
    fn launch_carries_the_task_override() {
        let mut record = crate::packages::fixture::record(PACKAGE);
        record.uid = UID;
        record.info.activities = Some(vec![Some(decl(LAUNCHER))]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![record],
            BTreeMap::new(),
        )));
        let display = DisplayModel {
            width: 1920,
            height: 1200,
            ..DisplayModel::default()
        };
        let atm = ActivityTasks::new(
            Arc::clone(&packages),
            Arc::new(Permissions::new(&packages.snapshot())),
            Arc::new(Tasks::new(display, None, None).expect("the test display")),
            token::new(),
        );
        let (thread, scheduled) = app_thread();
        let task = atm.tasks.new_task(
            UID,
            PACKAGE,
            PID,
            TaskSize {
                width: 562,
                height: 900,
            },
        );
        launch_launcher(&atm, &thread, task);
        let over = scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .find_map(|item| match item {
                ClientTransactionItem::LaunchActivity(launch) => launch.override_config.clone(),
                _ => None,
            })
            .expect("a LaunchActivityItem with an override");
        let rect = |right, bottom| atl_parcelables::parts::Rect {
            left: 0,
            top: 0,
            right,
            bottom,
        };
        let w = over.window_configuration;
        assert_eq!(
            (w.bounds, w.app_bounds, w.max_bounds, w.windowing_mode),
            (rect(562, 900), Some(rect(562, 900)), rect(1920, 1200), 5)
        );
    }

    /// preBindApplication + prepareConfigurationForLaunchingActivity: a process started for a launch binds with its Task's configuration and its launch's curConfig is the same; a process
    /// started for no launch binds with the display's. Values: 320 dpi = density 2, so a 562x900 Task is 281x450 dp portrait (1), the 1920x1200 display 960x600 dp landscape (2).
    #[test]
    fn bind_and_launch_carry_the_process_configuration_of_its_task() {
        let mut record = crate::packages::fixture::record(PACKAGE);
        record.uid = UID;
        record.info.activities = Some(vec![Some(decl(LAUNCHER))]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![record],
            BTreeMap::new(),
        )));
        let display = DisplayModel {
            width: 1920,
            height: 1200,
            dpi: 320,
            ..DisplayModel::default()
        };
        let atm = ActivityTasks::new(
            Arc::clone(&packages),
            Arc::new(Permissions::new(&packages.snapshot())),
            Arc::new(Tasks::new(display, None, None).expect("the test display")),
            token::new(),
        );
        let task = atm.tasks.new_task(
            UID,
            PACKAGE,
            PID,
            TaskSize {
                width: 562,
                height: 900,
            },
        );
        let dp = |c: &Configuration| (c.screen_width_dp, c.screen_height_dp, c.orientation);
        assert_eq!(dp(&atm.bind_configuration(PID + 1, None)), (960, 600, 2));
        let bound = atm.bind_configuration(PID, Some(task));
        assert_eq!(dp(&bound), (281, 450, 1));
        let (thread, scheduled) = app_thread();
        launch_launcher(&atm, &thread, task);
        let cur = scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .find_map(|item| match item {
                ClientTransactionItem::LaunchActivity(launch) => launch.cur_config.clone(),
                _ => None,
            })
            .expect("a LaunchActivityItem with a curConfig");
        assert_eq!(dp(&cur), (281, 450, 1));
        assert_eq!(atm.tasks.process_task(PID), Some(task));
        // the launch carried it: no ConfigurationChangeItem of its own (ActivityTaskSupervisor.java:838-846)
        let changes = scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .filter(|item| matches!(item, ClientTransactionItem::ConfigurationChange(_)))
            .count();
        assert_eq!(changes, 0);
    }

    /// The start an app's startActivity carries (ZVideoPlayer: setClass + putExtra, no action, no flags) is the intent the fresh launch of its activity delivers: the caller's fields, extras included.
    #[test]
    fn fresh_start_delivers_the_caller_intent() {
        let atm = fixture_atm();
        let (thread, scheduled) = app_thread();
        let source = attach_launcher(&atm, &thread);
        let pairs = [("path", "clip.mp4"), ("mute", "true")];
        let caller_intent = Intent {
            component: Some(ComponentName {
                package: PACKAGE.to_owned(),
                class: VIDEO.to_owned(),
            }),
            extras: Some(Bundle::from_strings(&pairs)),
            ..Default::default()
        };
        let status = atm
            .start_as(
                StartAs::own(&thread, PID, UID, PACKAGE),
                StartArgs {
                    intent: Some(&caller_intent),
                    reuse: true,
                    results: true,
                    request_code: REQUEST_CODE,
                    result_to: Some(&source),
                    result_who: None,
                    resolved_type: None,
                },
            )
            .expect("start")
            .code;
        assert_eq!(status, activity_start::START_SUCCESS);
        // the app acks the pause of the source: the new record is launched after it
        atm.paused(&source);

        let launched = intent_of(&scheduled, VIDEO);
        // expected: the caller's own fields, read from the input (AOSP ActivityRecord keeps r.intent as the start's intent)
        assert_eq!(launched.action, caller_intent.action);
        assert_eq!(launched.categories, caller_intent.categories);
        assert_eq!(launched.flags, caller_intent.flags);
        assert_eq!(launched.component, caller_intent.component);
        // a Bundle is a map: the entries compare by key, not in the order the codec returns them
        let expected: BTreeMap<String, Value> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), Value::String(Some((*v).to_owned()))))
            .collect();
        let extras: BTreeMap<String, Value> = launched
            .extras
            .as_ref()
            .map_or_else(Vec::new, |b| b.entries().expect("extras"))
            .into_iter()
            .collect();
        assert_eq!(extras, expected);
    }

    /// The launcher start carries AOSP's launcher intent: ACTION_MAIN, CATEGORY_LAUNCHER, FLAG_ACTIVITY_NEW_TASK (0x10000000), the launcher's component, no extras.
    #[test]
    fn launcher_start_is_main_launcher_in_a_new_task() {
        let atm = fixture_atm();
        let (thread, scheduled) = app_thread();
        attach_launcher(&atm, &thread);

        let launched = intent_of(&scheduled, LAUNCHER);
        assert_eq!(
            launched.action.as_deref(),
            Some("android.intent.action.MAIN")
        );
        assert_eq!(
            launched.categories,
            vec![Some("android.intent.category.LAUNCHER".to_owned())]
        );
        assert_eq!(launched.flags, 0x1000_0000);
        assert_eq!(
            launched.component,
            Some(ComponentName {
                package: PACKAGE.to_owned(),
                class: LAUNCHER.to_owned(),
            })
        );
        assert!(launched.extras.is_none());
    }

    /// Activity.requestPermissions' who (Activity.java:807 REQUEST_PERMISSIONS_WHO_PREFIX) and PackageManager.buildRequestPermissionsIntent's start for POST_NOTIFICATIONS.
    const PERMISSIONS_WHO: &str = "@android:requestPermissions:";
    const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";

    /// The REQUEST_PERMISSIONS start from the resumed launcher; the results the app thread got for it (request code, result code, data).
    fn request_permissions(atm: &ActivityTasks) -> (i32, Vec<(i32, i32, Option<Intent>)>) {
        let (thread, scheduled) = app_thread();
        let source = attach_launcher(atm, &thread);
        atm.resumed(&source);
        let request = Intent {
            action: Some(permission_request::ACTION_REQUEST_PERMISSIONS.into()),
            extras: Some(Bundle::from_entries([(
                permission_request::EXTRA_NAMES.to_owned(),
                Value::StringArray(Some(vec![Some(POST_NOTIFICATIONS.into())])),
            )])),
            ..Default::default()
        };
        let status = atm
            .start_as(
                StartAs::own(&thread, PID, UID, PACKAGE),
                StartArgs {
                    intent: Some(&request),
                    reuse: true,
                    results: true,
                    request_code: REQUEST_CODE,
                    result_to: Some(&source),
                    result_who: Some(PERMISSIONS_WHO),
                    resolved_type: None,
                },
            )
            .expect("start")
            .code;
        let results = scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .filter_map(|item| match item {
                ClientTransactionItem::ActivityResult(r) => Some(r.result_infos.clone()),
                _ => None,
            })
            .flatten()
            .flatten()
            .flatten()
            .inspect(|r| assert_eq!(r.result_who.as_deref(), Some(PERMISSIONS_WHO)))
            .map(|r| (r.request_code, r.result_code, r.data))
            .collect();
        (status, results)
    }

    /// P1 fires with no permission controller installed: the start succeeds (the dialog would have started) and the owed result is GrantPermissionsActivity's dismissal: RESULT_OK (-1) with
    /// the requested name and its current state, PERMISSION_DENIED (-1) for a runtime permission never granted.
    #[test]
    fn permission_request_without_a_controller_is_answered_as_dismissed() {
        let atm = fixture_atm();
        let (status, results) = request_permissions(&atm);
        assert_eq!(status, activity_start::START_SUCCESS);
        let [(code, result, Some(data))] = results.as_slice() else {
            panic!("one result with data, got {results:?}");
        };
        assert_eq!((*code, *result), (REQUEST_CODE, -1));
        let extras: BTreeMap<String, Value> = data
            .extras
            .as_ref()
            .expect("extras")
            .entries()
            .expect("entries")
            .into_iter()
            .collect();
        assert_eq!(
            extras.get(permission_request::EXTRA_NAMES),
            Some(&Value::StringArray(Some(vec![Some(
                POST_NOTIFICATIONS.into()
            )])))
        );
        assert_eq!(
            extras.get(permission_request::EXTRA_RESULTS),
            Some(&Value::IntArray(Some(vec![-1])))
        );
    }

    /// With a resolvable controller (a privileged system package resolving MANAGE_PERMISSIONS) P1 stays out of the way: the start takes the normal path, which refuses the implicit intent
    /// (START_INTENT_NOT_RESOLVED, -91) and cancels the owed result (RESULT_CANCELED 0, no data) until runtime-permissions S5 resolves it.
    #[test]
    fn permission_request_with_a_controller_takes_the_normal_start() {
        let controller = "com.android.permissioncontroller";
        let class = "com.android.permissioncontroller.permission.ui.ManagePermissionsActivity";
        let mut c = crate::packages::fixture::record(controller);
        c.uid = 10_200;
        c.info.activities = Some(vec![Some(crate::packages::fixture::activity(
            controller, class,
        ))]);
        c.intents.push(crate::installed::ComponentIntents {
            kind: atl_services_types::installer_output::Kind::ActivityIntents,
            name: class.to_owned(),
            intents: vec![crate::packages::fixture::filter(
                &["android.intent.action.MANAGE_PERMISSIONS"],
                &["android.intent.category.DEFAULT"],
            )],
        });
        if let Some(a) = c.info.application_info.as_mut() {
            // FLAG_SYSTEM, PRIVATE_FLAG_PRIVILEGED (ApplicationInfo.java:189, :535)
            a.flags = 1;
            a.private_flags = 1 << 3;
        }
        let mut app = crate::packages::fixture::record(PACKAGE);
        app.uid = UID;
        app.info.activities = Some(vec![Some(decl(LAUNCHER))]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![app, c],
            BTreeMap::new(),
        )));
        assert_eq!(
            packages.snapshot().permission_controller(),
            Some(controller)
        );
        let atm = ActivityTasks::new(
            Arc::clone(&packages),
            Arc::new(Permissions::new(&packages.snapshot())),
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            token::new(),
        );
        let (status, results) = request_permissions(&atm);
        assert_eq!(status, activity_start::START_INTENT_NOT_RESOLVED);
        assert!(
            matches!(results.as_slice(), [(REQUEST_CODE, 0, None)]),
            "{results:?}"
        );
    }

    /// getDeviceConfigurationInfo over the global configuration (no touchscreen feature): NOTOUCH (1), QWERTY (2) -> the hard-keyboard feature, NONAV (1); the GL ES version passes through
    /// (0x30001 = ES 3.1). Then AOSP's derivation on a configuration with a QWERTY keyboard (2) and a d-pad (2): both features; NOKEYS (1) and NONAV (1) give none (the break).
    #[test]
    fn device_configuration_info_follows_the_global_configuration() {
        let atm = fixture_atm();
        let info = device_configuration_info(&atm.global_configuration(), 0x30001);
        assert_eq!(
            info,
            ConfigurationInfo {
                req_touch_screen: 1,
                req_keyboard_type: 2,
                req_navigation: 1,
                req_input_features: INPUT_FEATURE_HARD_KEYBOARD,
                req_gl_es_version: 0x30001,
            }
        );
        let keys = Configuration {
            touchscreen: 3,
            keyboard: 2,
            navigation: NAVIGATION_DPAD,
            ..Configuration::default()
        };
        let info = device_configuration_info(&keys, 0x20000);
        assert_eq!(
            (
                info.req_touch_screen,
                info.req_keyboard_type,
                info.req_navigation
            ),
            (3, 2, NAVIGATION_DPAD)
        );
        assert_eq!(info.req_input_features, 0b11);
        assert_eq!(info.req_gl_es_version, 0x20000);
        let none = Configuration {
            keyboard: KEYBOARD_NOKEYS,
            navigation: 1,
            ..Configuration::default()
        };
        assert_eq!(device_configuration_info(&none, 0).req_input_features, 0);
    }

    const ACTION_VIEW: &str = "android.intent.action.VIEW";
    const CATEGORY_DEFAULT: &str = "android.intent.category.DEFAULT";
    const OTHER: &str = "com.example.browser";

    /// `class` of `package` with one filter: ACTION_VIEW, CATEGORY_DEFAULT (what startActivity's MATCH_DEFAULT_ONLY requires).
    fn viewer(class: &str) -> crate::installed::ComponentIntents {
        crate::installed::ComponentIntents {
            kind: atl_services_types::installer_output::Kind::ActivityIntents,
            name: class.to_owned(),
            intents: vec![crate::packages::fixture::filter(
                &[ACTION_VIEW],
                &[CATEGORY_DEFAULT],
            )],
        }
    }

    /// The player (targetSdk `target_sdk`) with VIDEO filtering ACTION_VIEW, and with `other` a second package whose one activity filters it too.
    fn filtered_atm(other: bool, target_sdk: i32) -> ActivityTasks {
        let mut record = crate::packages::fixture::record(PACKAGE);
        record.uid = UID;
        if let Some(app) = record.info.application_info.as_mut() {
            app.target_sdk_version = target_sdk;
        }
        record.info.activities = Some(vec![Some(decl(LAUNCHER)), Some(decl(VIDEO))]);
        record.intents = vec![viewer(VIDEO)];
        let mut records = vec![record];
        if other {
            let class = format!("{OTHER}.View");
            let mut o = crate::packages::fixture::record(OTHER);
            o.uid = UID + 1;
            // exported: another app's filtered activity (manifest android:exported="true"), so the start passes checkStartAnyActivityPermission
            let mut view = crate::packages::fixture::activity(OTHER, &class);
            view.component.exported = true;
            o.info.activities = Some(vec![Some(view)]);
            o.intents = vec![viewer(&class)];
            records.push(o);
        }
        let packages = Arc::new(PackageTable::new(Packages::new(records, BTreeMap::new())));
        ActivityTasks::new(
            Arc::clone(&packages),
            Arc::new(Permissions::new(&packages.snapshot())),
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            token::new(),
        )
    }

    /// startActivity(ForResult) of `intent` from `source`.
    fn start_of(
        atm: &ActivityTasks,
        thread: &Strong<dyn IApplicationThread>,
        source: &SpIBinder,
        intent: &Intent,
        request_code: i32,
    ) -> i32 {
        let started = atm
            .start_as(
                StartAs::own(thread, PID, UID, PACKAGE),
                StartArgs {
                    intent: Some(intent),
                    reuse: true,
                    results: true,
                    request_code,
                    result_to: Some(source),
                    result_who: None,
                    resolved_type: None,
                },
            )
            .expect("start");
        // the app acks the pause the start caused (activityPaused): the new record is launched after it (TaskFragment.resumeTopActivity :1500-1529)
        atm.paused(source);
        started.code
    }

    fn view() -> Intent {
        Intent {
            action: Some(ACTION_VIEW.into()),
            ..Default::default()
        }
    }

    /// The token of the record the LaunchActivityItem for `class` launched.
    fn token_of(scheduled: &Mutex<Vec<ClientTransaction>>, class: &str) -> SpIBinder {
        scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .find_map(|item| match item {
                ClientTransactionItem::LaunchActivity(l)
                    if l.intent
                        .as_ref()
                        .and_then(|i| i.component.as_ref())
                        .is_some_and(|c| c.class == class) =>
                {
                    l.activity_token.clone()
                }
                _ => None,
            })
            .expect("a LaunchActivityItem for the class")
    }

    /// An implicit intent one activity of the caller's own package filters starts that activity (ActivityTaskSupervisor.resolveIntent): the launch carries the intent made explicit
    /// (resolveActivity stores the component, :712-716) and keeps its action.
    #[test]
    fn an_implicit_intent_of_the_own_package_starts_the_resolved_activity() {
        let atm = filtered_atm(false, SDK_U);
        let (thread, scheduled) = app_thread();
        let source = attach_launcher(&atm, &thread);
        assert_eq!(
            start_of(&atm, &thread, &source, &view(), -1),
            activity_start::START_SUCCESS
        );
        let launched = intent_of(&scheduled, VIDEO);
        assert_eq!(launched.action.as_deref(), Some(ACTION_VIEW));
        assert_eq!(
            launched.component.map(|c| c.package),
            Some(PACKAGE.to_owned())
        );
    }

    /// No activity matches (Doodle Jump's `market://` VIEW, an `https://` VIEW with no browser): START_INTENT_NOT_RESOLVED -> ActivityNotFoundException in the app, as AOSP.
    #[test]
    fn an_implicit_intent_nothing_matches_is_not_resolved() {
        let atm = filtered_atm(false, SDK_U);
        let (thread, _) = app_thread();
        let source = attach_launcher(&atm, &thread);
        for data in ["market://details?id=x", "https://example.com/"] {
            let market = Intent {
                data: Some(data.into()),
                ..view()
            };
            assert_eq!(
                start_of(&atm, &thread, &source, &market, -1),
                activity_start::START_INTENT_NOT_RESOLVED,
                "{data}"
            );
        }
    }

    /// Another package filtering the same action. Caller targetSdk >= R without `<queries>`: the other package is invisible (AppsFilter, M76), so the own activity is the only match and
    /// starts; pinned to the other package, nothing matches. Caller targetSdk < R: both are visible and tie -> null (M76: no ResolverActivity) -> not resolved; pinned to the other
    /// package, it resolves and starts (the activity is exported: another package's activity is started, waiting for its process).
    #[test]
    fn an_implicit_intent_of_another_package_starts_it_when_pinned() {
        let to_other = Intent {
            package: Some(OTHER.into()),
            ..view()
        };
        for (sdk, open, pinned) in [
            (
                SDK_U,
                activity_start::START_SUCCESS,
                activity_start::START_INTENT_NOT_RESOLVED,
            ),
            (
                SDK_Q,
                activity_start::START_INTENT_NOT_RESOLVED,
                activity_start::START_SUCCESS,
            ),
        ] {
            let atm = filtered_atm(true, sdk);
            let (thread, _) = app_thread();
            let source = attach_launcher(&atm, &thread);
            assert_eq!(
                start_of(&atm, &thread, &source, &to_other, -1),
                pinned,
                "sdk {sdk} pinned"
            );
            assert_eq!(
                start_of(&atm, &thread, &source, &view(), -1),
                open,
                "sdk {sdk}"
            );
        }
    }

    /// The Play Store -> gms shape (ActivityStarter, ActivityTaskSupervisor.startSpecificActivity :1131-1162): an explicit startActivityForResult of another package's exported activity
    /// is accepted; the caller pauses, the new record is the target's (package, uid, `Launch.package`) and waits for its process; bound to the started process and attached, it is
    /// launched in that process's thread, not the caller's.
    #[test]
    fn another_packages_activity_waits_for_its_process_then_launches_there() {
        let atm = filtered_atm(true, SDK_U);
        let (thread, scheduled) = app_thread();
        let source = attach_launcher(&atm, &thread);
        let class = format!("{OTHER}.View");
        let intent = Intent {
            component: Some(ComponentName {
                package: OTHER.to_owned(),
                class: class.clone(),
            }),
            ..Default::default()
        };
        let started = atm
            .start_as(
                StartAs::own(&thread, PID, UID, PACKAGE),
                StartArgs {
                    intent: Some(&intent),
                    reuse: true,
                    results: true,
                    request_code: 1,
                    result_to: Some(&source),
                    result_who: None,
                    resolved_type: None,
                },
            )
            .expect("start");
        assert_eq!(started.code, activity_start::START_SUCCESS);
        let waiting = started
            .waiting
            .expect("the target's process is not attached");
        assert_eq!(
            (waiting.uid, waiting.package.as_str()),
            (UID + 1, OTHER),
            "the record is the target's"
        );
        assert!(atm.waits(0), "unbound: waits for a process to be started");
        // the caller paused; the callee is not launched in it
        assert!(atm.paused(&source));
        assert!(
            !scheduled
                .lock()
                .expect("transactions lock")
                .iter()
                .flat_map(|t| t.items.iter().flatten())
                .any(|i| matches!(i, ClientTransactionItem::LaunchActivity(l)
                    if l.intent.as_ref().and_then(|i| i.component.as_ref()).is_some_and(|c| c.class == class))),
            "not launched in the caller's process"
        );
        assert_eq!(
            atm.calling(&waiting.token),
            Some((PACKAGE.to_owned(), LAUNCHER.to_owned()))
        );
        // the process was started (pid 4321) and attaches: the launch goes to its thread
        let (other_thread, other_scheduled) = app_thread();
        atm.bind_waiting(&waiting.token, 4321);
        assert!(atm.waits(4321));
        atm.attached(AttachedProc {
            activity_at: None,
            pid: 4321,
            uid: UID + 1,
            process: OTHER.to_owned(),
            thread: other_thread,
        });
        assert!(!atm.waits(4321));
        assert_eq!(token_of(&other_scheduled, &class), waiting.token);
    }

    /// The process of a waiting record dies before it attaches: the record leaves, its owed result is answered RESULT_CANCELED and the caller resumes with it.
    #[test]
    fn a_waiting_records_process_dying_cancels_the_result() {
        let atm = filtered_atm(true, SDK_U);
        let (thread, scheduled) = app_thread();
        let source = attach_launcher(&atm, &thread);
        let class = format!("{OTHER}.View");
        let intent = Intent {
            component: Some(ComponentName {
                package: OTHER.to_owned(),
                class,
            }),
            ..Default::default()
        };
        let waiting = atm
            .start_as(
                StartAs::own(&thread, PID, UID, PACKAGE),
                StartArgs {
                    intent: Some(&intent),
                    reuse: true,
                    results: true,
                    request_code: 1,
                    result_to: Some(&source),
                    result_who: None,
                    resolved_type: None,
                },
            )
            .expect("start")
            .waiting
            .expect("waiting");
        atm.paused(&source);
        atm.bind_waiting(&waiting.token, 4321);
        scheduled.lock().expect("transactions lock").clear();
        atm.process_died(4321, true);
        let results: Vec<_> = scheduled
            .lock()
            .expect("transactions lock")
            .iter()
            .flat_map(|t| t.items.iter().flatten())
            .filter_map(|i| match i {
                ClientTransactionItem::ActivityResult(r) => Some(r.result_infos.clone()),
                _ => None,
            })
            .collect();
        let code = results
            .first()
            .and_then(|r| r.as_ref())
            .and_then(|r| r.first())
            .and_then(|r| r.as_ref())
            .map(|r| (r.request_code, r.result_code));
        assert_eq!(
            code,
            Some((1, RESULT_CANCELED)),
            "the caller got RESULT_CANCELED"
        );
        assert!(
            scheduled
                .lock()
                .expect("transactions lock")
                .iter()
                .flat_map(|t| t.items.iter().flatten())
                .any(|i| matches!(i, ClientTransactionItem::ResumeActivity(_))),
            "and resumes"
        );
    }

    /// Build.VERSION_CODES.UPSIDE_DOWN_CAKE (34, the fixture's) and Q (29, below R = 30 where package visibility filtering starts).
    const SDK_U: i32 = 34;
    const SDK_Q: i32 = 29;

    /// ActivityClientController.getTaskForActivity: AOSP returns INVALID_TASK_ID for a missing record or a non-root with onlyRoot.
    #[test]
    fn task_id_for_activity_matches_aosp_root_filter() {
        let atm = fixture_atm();
        let missing = token::new();
        assert_eq!(atm.task_id_for_activity(None, false), INVALID_TASK_ID);
        assert_eq!(
            atm.task_id_for_activity(Some(&missing), false),
            INVALID_TASK_ID
        );

        let (thread, scheduled) = app_thread();
        let (task, root) = attach_launcher_with_task(&atm, &thread);
        let intent = Intent {
            component: Some(ComponentName {
                package: PACKAGE.to_owned(),
                class: VIDEO.to_owned(),
            }),
            ..Default::default()
        };
        start_of(&atm, &thread, &root, &intent, REQUEST_CODE);
        let child = token_of(&scheduled, VIDEO);
        assert_eq!(atm.task_id_for_activity(Some(&root), false), task.raw());
        assert_eq!(atm.task_id_for_activity(Some(&root), true), task.raw());
        assert_eq!(atm.task_id_for_activity(Some(&child), false), task.raw());
        assert_eq!(
            atm.task_id_for_activity(Some(&child), true),
            INVALID_TASK_ID
        );
    }

    /// getCallingActivity / getCallingPackage (ActivityClientController.getCallingRecord): the caller's component for a start for result, null for a plain start, null once the child finished.
    #[test]
    fn the_calling_activity_is_the_result_caller() {
        let atm = fixture_atm();
        let (thread, scheduled) = app_thread();
        let source = attach_launcher(&atm, &thread);
        let video = Intent {
            component: Some(ComponentName {
                package: PACKAGE.to_owned(),
                class: VIDEO.to_owned(),
            }),
            ..Default::default()
        };
        assert_eq!(
            start_of(&atm, &thread, &source, &video, REQUEST_CODE),
            activity_start::START_SUCCESS
        );
        let child = token_of(&scheduled, VIDEO);
        assert_eq!(
            atm.calling(&child),
            Some((PACKAGE.to_owned(), LAUNCHER.to_owned()))
        );
        assert_eq!(
            atm.calling(&source),
            None,
            "the launcher was not started for a result"
        );
        atm.finish(&child, RESULT_CANCELED, None);
        assert_eq!(atm.calling(&child), None, "the child finished");
    }

    /// A resultTo naming no record (an ad SDK's start from a token that is not an activity of this run) with a request code: ActivityStarter.executeRequest leaves sourceRecord and
    /// resultRecord null (:1104-1120), NEW_TASK is forced (:2885-2891) and findTask puts the activity on the caller's Task of the package affinity (:2972-3000, :2595-2602): START_SUCCESS,
    /// launched in the launcher's Task, owing no result (getCallingActivity null). Before this, ATL refused it START_CANCELED ("resultTo names no activity").
    #[test]
    fn a_start_with_a_stale_result_to_goes_into_the_callers_task() {
        let atm = fixture_atm();
        let (thread, scheduled) = app_thread();
        let launcher = attach_launcher(&atm, &thread);
        let video = Intent {
            component: Some(ComponentName {
                package: PACKAGE.to_owned(),
                class: VIDEO.to_owned(),
            }),
            ..Default::default()
        };
        let stale = token::new();
        assert_eq!(
            start_of(&atm, &thread, &stale, &video, REQUEST_CODE),
            activity_start::START_SUCCESS
        );
        // the launcher (the Task's top) acks its pause: the new record launches after it
        atm.paused(&launcher);
        let child = token_of(&scheduled, VIDEO);
        assert_eq!(atm.calling(&child), None, "no result is owed");
        let m = atm.machine();
        assert_eq!(
            m.task_of(&child),
            m.task_of(&launcher),
            "the launcher's Task"
        );
    }

    const SETTINGS: &str = "com.example.player.Settings";
    const SHELL: &str = "com.android.shell";

    /// The player: an exported launcher (MAIN + LAUNCHER), an exported activity that views (VIEW + DEFAULT) and a non-exported one.
    fn shell_atm() -> ActivityTasks {
        use crate::packages::fixture::filter;
        let mut record = crate::packages::fixture::record(PACKAGE);
        record.uid = UID;
        let exported = |class| {
            let mut a = decl(class);
            a.component.exported = true;
            Some(a)
        };
        record.info.activities = Some(vec![
            exported(LAUNCHER),
            exported(SETTINGS),
            Some(decl(VIDEO)),
        ]);
        for (class, filter) in [
            (LAUNCHER, filter(&[ACTION_MAIN], &[CATEGORY_LAUNCHER])),
            (SETTINGS, filter(&[ACTION_VIEW], &[CATEGORY_DEFAULT])),
        ] {
            record.intents.push(crate::installed::ComponentIntents {
                kind: atl_services_types::installer_output::Kind::ActivityIntents,
                name: class.to_owned(),
                intents: vec![filter],
            });
        }
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![record],
            BTreeMap::new(),
        )));
        ActivityTasks::new(
            Arc::clone(&packages),
            Arc::new(Permissions::new(&packages.snapshot())),
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            token::new(),
        )
    }

    /// [`launch_intent`] as atl-am asks it: queryIntentActivities as the shell uid, flags 0.
    fn launch_of(atm: &ActivityTasks, package: &str) -> Option<Intent> {
        let packages = atm.packages.snapshot();
        launch_intent(package, |i| {
            let found = crate::package::query_intent(
                &packages,
                SHELL_UID,
                i,
                None,
                0,
                USER_SYSTEM,
                crate::package::Component::Activity,
            );
            Ok::<_, ()>(found.into_iter().next().and_then(|(_, r)| match r.info {
                Resolved::Activity(a) => Some(ComponentName {
                    package: a.component.item.package_name?,
                    class: a.component.item.name?,
                }),
                _ => None,
            }))
        })
        .expect("query")
    }

    fn shell_start(atm: &ActivityTasks, intent: &Intent) -> Result<Started, Status> {
        atm.start_as(
            StartAs::without_caller(999, SHELL_UID, SHELL).expect("the shell may"),
            StartArgs {
                intent: Some(intent),
                reuse: true,
                results: true,
                request_code: -1,
                result_to: None,
                result_who: None,
                resolved_type: None,
            },
        )
    }

    fn explicit(class: &str) -> Intent {
        Intent {
            component: Some(ComponentName {
                package: PACKAGE.to_owned(),
                class: class.to_owned(),
            }),
            flags: NEW_TASK,
            ..Default::default()
        }
    }

    /// The classes of every record, bottom first per Task, the newest Task last.
    fn classes(atm: &ActivityTasks) -> Vec<Vec<String>> {
        let m = atm.machine();
        m.task_ids()
            .map(|t| m.records(t).map(|(_, o)| o.component.clone()).collect())
            .collect()
    }

    /// Not running: the launcher's tap makes a Task and a record waiting for the process, and that root is the launcher's entry (Back moves the Task to the back).
    #[test]
    fn shell_start_of_a_stopped_package_waits_for_its_process() {
        let atm = shell_atm();
        let intent = launch_of(&atm, PACKAGE).expect("a launcher");
        let started = shell_start(&atm, &intent).expect("start");
        assert_eq!(started.code, activity_start::START_SUCCESS);
        assert!(started.open.expect("a Task to show").new);
        let waiting = started.waiting.expect("waits for the process");
        assert_eq!(
            (
                waiting.uid,
                waiting.process.as_str(),
                waiting.class.as_str()
            ),
            (UID, PACKAGE, LAUNCHER)
        );
        assert!(matches!(
            atm.back(&waiting.token),
            Some(Back::TaskToBack { uid: UID, .. })
        ));
    }

    /// The running package's Task is reused: START_TASK_TO_FRONT (ActivityManager.java START_TASK_TO_FRONT = 2), its window raised even when it is the newest Task, no record.
    #[test]
    fn shell_start_of_a_running_package_brings_its_task_to_front() {
        let atm = shell_atm();
        let (thread, _scheduled) = app_thread();
        let (task, _) = attach_launcher_with_task(&atm, &thread);
        let intent = launch_of(&atm, PACKAGE).expect("a launcher");
        let started = shell_start(&atm, &intent).expect("start");
        assert_eq!(started.code, 2);
        assert_eq!(
            started.open,
            Some(TaskOpen {
                task,
                opener: None,
                new: false
            })
        );
        assert_eq!(started.waiting, None);
        assert_eq!(classes(&atm), [[LAUNCHER]]);
    }

    /// The process lives with no Task (a service keeps it): a new Task in it, nothing to wait for.
    #[test]
    fn shell_start_of_a_process_without_a_task_makes_one_in_it() {
        let atm = shell_atm();
        let (thread, _scheduled) = app_thread();
        atm.attached(AttachedProc {
            activity_at: None,
            pid: PID,
            uid: UID,
            process: PACKAGE.to_owned(),
            thread: thread.clone(),
        });
        let intent = launch_of(&atm, PACKAGE).expect("a launcher");
        let started = shell_start(&atm, &intent).expect("start");
        assert_eq!(started.code, activity_start::START_SUCCESS);
        assert!(started.open.expect("a Task to show").new);
        assert_eq!(started.waiting, None);
        assert_eq!(classes(&atm), [[LAUNCHER]]);
    }

    /// Any class the shell may start, not only the launcher: an exported one is pushed on the running Task; a non-exported one is refused as for any other uid (the shell holds no START_ANY_ACTIVITY).
    #[test]
    fn shell_start_of_another_class_needs_it_exported() {
        let atm = shell_atm();
        let (thread, _scheduled) = app_thread();
        attach_launcher(&atm, &thread);
        let e = shell_start(&atm, &explicit(VIDEO)).unwrap_err();
        assert_eq!(e.exception_code(), binder::ExceptionCode::SECURITY);
        let started = shell_start(&atm, &explicit(SETTINGS)).expect("start");
        assert_eq!(started.code, activity_start::START_SUCCESS);
        assert_eq!(classes(&atm), [[LAUNCHER, SETTINGS]]);
    }

    #[test]
    fn only_the_shell_and_the_system_start_without_a_caller() {
        for uid in [SHELL_UID, SYSTEM_UID] {
            assert!(StartAs::without_caller(1, uid, SHELL).is_ok());
        }
        for uid in [UID, 0] {
            let e = StartAs::without_caller(1, uid, PACKAGE)
                .err()
                .expect("refused");
            assert_eq!(e.exception_code(), binder::ExceptionCode::SECURITY);
        }
    }

    #[test]
    fn shell_start_of_a_pinned_implicit_intent_resolves_it() {
        let atm = shell_atm();
        let intent = Intent {
            action: Some(ACTION_VIEW.into()),
            package: Some(PACKAGE.into()),
            flags: NEW_TASK,
            ..Default::default()
        };
        let started = shell_start(&atm, &intent).expect("start");
        assert_eq!(started.code, activity_start::START_SUCCESS);
        assert_eq!(classes(&atm), [[SETTINGS]]);
    }

    /// getLaunchIntentForPackage: INFO before LAUNCHER, pinned, NEW_TASK (0x10000000); neither, or no such package: None.
    #[test]
    fn launch_intent_is_info_else_launcher_pinned() {
        let intent = launch_of(&shell_atm(), PACKAGE).expect("a launcher");
        assert_eq!(intent.categories, vec![Some(CATEGORY_LAUNCHER.to_owned())]);
        assert_eq!(intent.package.as_deref(), Some(PACKAGE));
        assert_eq!(intent.flags, 0x1000_0000);
        assert_eq!(intent.component.expect("component").class, LAUNCHER);
        assert!(launch_of(&shell_atm(), "com.example.absent").is_none());
        let mut asked = Vec::new();
        let none = launch_intent(PACKAGE, |i| {
            asked.push(i.categories.clone());
            Ok::<_, ()>(None)
        });
        assert!(matches!(none, Ok(None)));
        let category = |c: &str| vec![Some(c.to_owned())];
        assert_eq!(
            asked,
            [
                category("android.intent.category.INFO"),
                category(CATEGORY_LAUNCHER)
            ]
        );
    }
}
