// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/am/ActivityManagerService.java, frameworks/base/services/core/java/com/android/server/am/ProcessList.java, frameworks/base/services/core/java/com/android/server/am/InstrumentationReporter.java, frameworks/base/services/core/java/com/android/server/am/ContentProviderHelper.java, frameworks/base/services/core/java/com/android/server/am/ContentProviderRecord.java, frameworks/base/services/core/java/com/android/server/wm/ActivityTaskSupervisor.java, frameworks/base/services/core/java/com/android/server/wm/ActivityClientController.java
//! IActivityManager + the ActivityTaskManager launch path + IActivityClientController, subset: a process the services started attaches (attachApplication -> bindApplication), finishes attaching
//! (finishAttachApplication -> scheduleTransaction([LaunchActivityItem, ResumeActivityItem]) of its launcher activity), asks for the settings provider (getContentProvider) and its display (getDisplayId);
//! instrumentation runs (startInstrumentation, addInstrumentationResults, finishInstrumentation, a crash or kill of the instrumented process), and broadcasts, P1 (BroadcastController's IActivityManager
//! half: registerReceiverWithFeature / unregisterReceiver, non-ordered broadcastIntentWithFeature to registered receivers and explicit-component manifest receivers, stickies, unbroadcastIntent;
//! the rules are broadcast.rs, the sends broadcast_queue.rs). A manifest receiver whose process is not running gets it started headless (no activity launch); its deliveries wait for the attach.
//! Processes are started and killed through [`ProcessControl`] (the zygote / Process.killProcess seam); a crash report (handleApplicationCrash) is logged; every other method is counted unimplemented (counters).
//! PendingIntent records (getIntentSenderWithFeature, cancelIntentSender) are pending_intent.rs's; IIntentSender.send of a BROADCAST record is send_pending_broadcast (below), of a SERVICE record start_service_as (active_services.rs); the activity kinds are counted, not modelled.
//! Locking: one state lock (AMS's `this` + mProcLock). Nothing blocking runs under it but the control socket's start request (as AOSP starts a process under the lock); a kill, and every call into a watcher
//! (the reporter thread: AOSP posts them for the same reason, "can't call out of the system process with a lock held"), happens after the lock is released.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use atl_aidl::aidl::android::app::IActivityClientController::{
    BnActivityClientController, IActivityClientController,
};
use atl_aidl::aidl::android::app::IActivityManager::{EnforcePermission, IActivityManager};
use atl_aidl::aidl::android::app::IApplicationThread::IApplicationThread;
use atl_aidl::aidl::android::app::IInstrumentationWatcher::IInstrumentationWatcher;
use atl_aidl::aidl::android::app::IRequestFinishCallback::IRequestFinishCallback;
use atl_aidl::aidl::android::app::IServiceConnection::IServiceConnection;
use atl_aidl::aidl::android::app::IUiAutomationConnection::IUiAutomationConnection;
use atl_aidl::aidl::android::content::IIntentReceiver::IIntentReceiver;
use atl_aidl::aidl::android::content::IIntentSender::IIntentSender;
use atl_broker::control::StartRequest;
use atl_parcelables::android::app::servertransaction::ClientTransaction;
use atl_parcelables::android::app::{
    ActivityManager_MemoryInfo, ActivityManager_PendingIntentInfo,
    ActivityManager_ProcessErrorStateInfo, ActivityManager_RunningAppProcessInfo,
    ActivityManager_RunningTaskInfo, ActivityManager_TaskDescription,
    ApplicationErrorReport_ParcelableCrashInfo, ContentProviderHolder, Notification,
};
use atl_parcelables::android::content::pm::{ActivityInfo, ProviderInfo, ProviderInfoList};
use atl_parcelables::android::content::res::{CompatibilityInfo, Configuration};
use atl_parcelables::android::content::{ComponentName, Intent, IntentFilter};
use atl_parcelables::android::graphics::Rect;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::android::util::MergedConfiguration;
use atl_parcelables::android::window::SizeConfigurationBuckets;
use atl_parcelables::codecs::android::app::servertransaction::ClientTransaction::ClientTransactionItem;
use atl_parcelables::codecs::java::util::Map::Value as MapValue;
use atl_parcelables::java::io::FileDescriptor;
use atl_parcelables::java::util::Map;
use atl_parcelables::parts::{
    ActivityConfigurationChangeItem, ActivityRelaunchItem, ActivityWindowInfo,
    ConfigurationChangeItem, LaunchActivityItem, ResumeActivityItem,
};
use atl_services_types::compat_config::CompatConfig;
use atl_services_types::hw_timeouts::{
    HwTimeouts, KILL_TASK_PROCESSES_TIMEOUT, PROC_START_TIMEOUT_BASE_MS,
};
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status, Strong,
    ThreadState,
};

use crate::activity_task::{
    self, ActivityTasks, AttachedProc, Back, INVALID_TASK_ID, TaskOpen, WaitingStart,
};
use crate::am_handler::AmHandler;
use crate::app_errors::StartOrigin;
use crate::appops::AppOps;
use crate::broadcast::{
    self, BroadcastFilter, Broadcasts, ExportRefusal, IntentKey, StickyRefusal,
};
use crate::broadcast_dispatch::{Outcome, ProcKey};
use crate::broadcast_queue;
use crate::config_diff::{self, Config, Delivery};
pub use crate::desktop_bounds::OrientationReshape;
use crate::desktop_bounds::{self, ActivityInput, reshaped_size};
use crate::display::DisplayCallbacks;
use crate::input::set_input_configuration;
use crate::memory_levels;
use crate::night::Night;
use crate::package;
use crate::packages::{PackageRecord, PackageTable, Packages, Permissions};
use crate::pattern_matcher;
use crate::pending_intent::{self, IntentSink, PendingIntents};
use crate::pending_intent_table::Key;
use crate::process_control::ProcessControl;
use crate::provider_connections;
use crate::running_processes;
use crate::shared_memory::ApplicationSharedMemory;
use crate::tasks::{DisplayChange, TaskId, TaskSize, Tasks, WindowHandle};
use crate::ui_agents::{AppProcess, UiAgents};
use crate::uid_state::{self, ProcessState, Settle, UidView};
use crate::usagestats;
use atl_broker::control::ProcessGroup;
use atl_services_types::display_model::DisplayModel;
use atl_services_types::packages::SCREEN_ORIENTATION_UNSPECIFIED;
use atl_services_types::permission::{self, ROOT_UID, SHELL_UID, SYSTEM_UID};
use atl_services_types::screen_layout::{
    SCREENLAYOUT_LAYOUTDIR_MASK, SCREENLAYOUT_RESET, SCREENLAYOUT_ROUND_MASK,
    SCREENLAYOUT_ROUND_NO, compute_screen_layout, layout_direction_bits,
};
use atl_services_types::size_buckets::SizeBuckets;
use atl_services_wire::ui_agent::IUiAgent;

#[path = "active_services.rs"]
mod active_services;
#[path = "broadcasts_am.rs"]
mod broadcasts_am;

use broadcasts_am::{Dispatch, SystemStep};

const AM: &str = "IActivityManager";
const ACC: &str = "IActivityClientController";

/// Display.DEFAULT_DISPLAY.
pub(crate) const DEFAULT_DISPLAY: i32 = 0;
/// Context.DEVICE_ID_DEFAULT.
const DEVICE_ID_DEFAULT: i32 = 0;
/// ActivityManager.PROCESS_STATE_TOP: the reported state of the process whose activity is launched in front.
const PROCESS_STATE_TOP: i32 = 2;
/// ActivityManager.PROCESS_STATE_UNKNOWN (ProcessStateEnum.UNKNOWN, -1): the procState of ResumeActivityItem's three-argument constructor, which realStartActivityLocked uses.
const PROCESS_STATE_UNKNOWN: i32 = -1;
/// Build.UNKNOWN: the serial apps targeting P+ get (ActivityManagerService attachApplicationLocked buildSerial).
const BUILD_UNKNOWN: &str = "unknown";
/// The changes ATL holds disabled for every app beside the config's ([`Inner::disabled_compat_changes`]): Toast.CHANGE_TEXT_TOASTS_IN_THE_SYSTEM (Toast.java:124, 147798919). Enabled (AOSP's default for targetSdk > Q), a text toast goes to enqueueTextToast and SystemUI's ToastUI draws it.
/// There is no SystemUI here, so every app takes AOSP's own disabled-change path (maintainer 2026-11-05, kept 2026-11-06): Toast.makeText builds the view (Toast.java:523, ToastPresenter.getTextToastView); Toast.show's else branch (:199-215) sends enqueueToast with the app's TN;
/// notification.rs answers TN.show(windowToken), and TN.handleShow (:758-792) adds the TYPE_TOAST window through ToastPresenter.show in the app. App-visible difference: Toast.getView() is non-null for text toasts. Delete this when a system UI renders enqueueTextToast.
const COMPAT_CHANGES_OFF: [i64; 1] = [147_798_919];
/// Intent.FLAG_RECEIVER_BOOT_UPGRADE (Intent.java:7647): refused in a broadcast from an app.
const FLAG_RECEIVER_BOOT_UPGRADE: i32 = 0x0200_0000;
/// ActivityManager.BROADCAST_SUCCESS (ActivityManager.java:639).
const BROADCAST_SUCCESS: i32 = 0;
/// The locale of the global configuration when the host gives no UI language (`--locale` absent): what Android uses when neither `persist.sys.locale` nor `ro.product.locale` is set (LocaleList's default,
/// `Locale.US`). A started app needs at least one: ActivityThread.handleBindApplication calls `LocaleList.setDefault(config.getLocales())`, which throws on an empty list.
const DEFAULT_LOCALE: &str = "en-US";
/// ProcessList.startProcessLocked's entryPoint (ProcessList.java:2093): every app process runs ActivityThread.main.
const ACTIVITY_THREAD: &str = "android.app.ActivityThread";
/// ActivityThread.PROC_START_SEQ_IDENT: the argument prefix that carries the startSeq to ActivityThread.main.
const PROC_START_SEQ_IDENT: &str = "seq=";
/// Activity.RESULT_CANCELED: what finishInstrumentation reports for a crashed process (ActivityManagerService.java:3365).
const RESULT_CANCELED: i32 = 0;
/// Instrumentation.REPORT_KEY_IDENTIFIER and the status code of a failed start (reportStartInstrumentationFailureLocked: `Instrumentation.REPORT_KEY_IDENTIFIER`, status -1).
const REPORT_KEY_IDENTIFIER: &str = "id";
const START_FAILURE_STATUS: i32 = -1;
/// ActivityManager.INSTR_FLAG_* (ActivityManager.java:173-206). The hidden-API and test-API flags only relax ART's hidden API enforcement, which the launcher does not turn on.
const INSTR_FLAG_DISABLE_HIDDEN_API_CHECKS: i32 = 1 << 0;
const INSTR_FLAG_DISABLE_ISOLATED_STORAGE: i32 = 1 << 1;
const INSTR_FLAG_DISABLE_TEST_API_CHECKS: i32 = 1 << 2;
const INSTR_FLAG_NO_RESTART: i32 = 1 << 3;
const INSTR_FLAG_ALWAYS_CHECK_SIGNATURE: i32 = 1 << 4;
/// UserHandle.USER_CURRENT / USER_SYSTEM: `am instrument` sends USER_CURRENT, which UserController.handleIncomingUser resolves to the current user, always 0 here.
const USER_CURRENT: i32 = -2;
const USER_SYSTEM: i32 = 0;
/// UserHandle.USER_CURRENT_OR_SELF.
const USER_CURRENT_OR_SELF: i32 = -3;

/// UserController.handleIncomingUser for the one user: the current-user aliases resolve to USER_SYSTEM; USER_ALL and explicit users stay.
fn incoming_user(user_id: i32) -> i32 {
    match user_id {
        USER_CURRENT | USER_CURRENT_OR_SELF => USER_SYSTEM,
        u => u,
    }
}

/// Configuration.ORIENTATION_PORTRAIT / ORIENTATION_LANDSCAPE (Configuration.java:713-714) and DisplayMetrics.DENSITY_DEFAULT (160): the density a dpi is measured against.
const ORIENTATION_PORTRAIT: i32 = 1;
const ORIENTATION_LANDSCAPE: i32 = 2;
const DENSITY_DEFAULT: f32 = 160.0;

/// The global configuration a started app gets (ActivityTaskManagerService's `getGlobalConfiguration`), from the display model: font scale 1 (the `font_scale` setting's default), the locale (`locale`, the host's UI language tag; None: DEFAULT_LOCALE),
/// the uiMode of `night` (uimode.rs, the one source the `uimode` service answers from too: UI_MODE_TYPE_NORMAL | the night bits), and the display's density and size. The size is DisplayContent.computeScreenAppConfiguration:2462-2468 for the one display: dp = px / (dpi / 160), rounded; portrait when width <= height.
/// screenLayout: the AOSP rule from that dp, from the reset start (DisplayContent.java:2469-2471; screen_layout.rs), LAYOUTDIR of the locale (Configuration.setLayoutDirection:2419-2424; atl_fonts::is_right_to_left) and ROUND_NO (DisplayContent.java:2493-2496: no ATL display is round).
/// The input fields: input::set_input_configuration (`touchscreen`: the declared feature). Shared with window.rs (the MergedConfiguration of a relayout).
pub(crate) fn global_configuration(
    display: &DisplayModel,
    locale: Option<&str>,
    night: Night,
    touchscreen: bool,
) -> Configuration {
    let (width_dp, height_dp) = display_dp(display);
    let locale = locale.unwrap_or(DEFAULT_LOCALE);
    let mut config = Configuration {
        font_scale: 1.0,
        locale_list: Some(locale.to_owned()),
        density_dpi: display.dpi,
        screen_width_dp: width_dp,
        screen_height_dp: height_dp,
        smallest_screen_width_dp: width_dp.min(height_dp),
        screen_layout: compute_screen_layout(SCREENLAYOUT_RESET, width_dp, height_dp)
            | layout_direction_bits(atl_fonts::is_right_to_left(locale))
            | SCREENLAYOUT_ROUND_NO,
        orientation: if width_dp <= height_dp {
            ORIENTATION_PORTRAIT
        } else {
            ORIENTATION_LANDSCAPE
        },
        ui_mode: night.ui_mode(),
        // DisplayContent.computeScreenConfiguration:2486-2488: bounds = maxBounds = the display; computeScreenAppConfiguration:2458-2460: appBounds = the non-decor frame (no decor here
        // = the display) and the display's rotation as both. A process's resources (application context) carry this: ViewConfiguration's drawing-cache limit is 4 x maxBounds area
        // (ViewConfiguration.java:485), so empty maxBounds -> limit 0 -> every software-layer view "not displayed" (AB2's settings WebView).
        window_configuration: atl_parcelables::parts::WindowConfiguration {
            bounds: display_rect(display),
            app_bounds: Some(display_rect(display)),
            max_bounds: display_rect(display),
            rotation: display.rotation,
            display_rotation: display.rotation,
            ..Default::default()
        },
        ..Configuration::default()
    };
    set_input_configuration(&mut config, touchscreen);
    config
}

/// The display's size in dp (DisplayContent.computeScreenAppConfiguration:2463-2464, one display): px / (dpi / 160), rounded. The global configuration's dp and the Tasks' parent's screenLayout come from it.
fn display_dp(display: &DisplayModel) -> (i32, i32) {
    let density = display.dpi as f32 / DENSITY_DEFAULT;
    (
        (display.width as f32 / density + 0.5) as i32,
        (display.height as f32 / density + 0.5) as i32,
    )
}

/// The display's logical rect from the origin (DisplayContent.computeScreenConfiguration's mTmpRect).
fn display_rect(display: &DisplayModel) -> Rect {
    Rect {
        left: 0,
        top: 0,
        right: display.width,
        bottom: display.height,
    }
}

/// WindowConfiguration.ROTATION_UNDEFINED (WindowConfiguration.java:100): an override that leaves the rotation to its parent (WindowConfiguration.updateFrom skips it).
const ROTATION_UNDEFINED: i32 = -1;

/// WindowConfiguration.WINDOWING_MODE_FREEFORM (WindowConfiguration.java:113): a Task the user sizes, one per toplevel window.
const WINDOWING_MODE_FREEFORM: i32 = 5;

/// The override of a Task of `size` on `display` (TaskFragment.computeConfigResourceOverrides, TaskFragment.java:2408, for a FREEFORM Task): the bounds from the origin, the mode, and
/// the dp of the bounds. A floating Task is not restricted to the stable (inset) area (TaskFragment.java:2485), so the dp come from the bounds; the smallest width is min(w, h) / density (:2548-2552).
/// Density stays the display's: a resize changes only screenWidthDp/HeightDp and what derives from them, screenLayout included (the rule from the Task's dp, reduced from the display's LONG and SIZE: TaskFragment.java:2568-2584).
pub(crate) fn task_override(display: &DisplayModel, size: TaskSize) -> Configuration {
    let density = display.dpi as f32 / DENSITY_DEFAULT;
    let width_dp = (size.width as f32 / density + 0.5) as i32;
    let height_dp = (size.height as f32 / density + 0.5) as i32;
    // TaskFragment.java:2583 reduces from the parent's (the display's) LONG and SIZE, not from the reset start: a Task keeps LONG_NO of a display that is not long.
    let (display_width, display_height) = display_dp(display);
    let parent = compute_screen_layout(SCREENLAYOUT_RESET, display_width, display_height);
    let rect = |right: i32, bottom: i32| Rect {
        left: 0,
        top: 0,
        right,
        bottom,
    };
    Configuration {
        screen_width_dp: width_dp,
        screen_height_dp: height_dp,
        smallest_screen_width_dp: width_dp.min(height_dp),
        screen_layout: compute_screen_layout(parent, width_dp, height_dp),
        orientation: if width_dp <= height_dp {
            ORIENTATION_PORTRAIT
        } else {
            ORIENTATION_LANDSCAPE
        },
        window_configuration: atl_parcelables::parts::WindowConfiguration {
            bounds: rect(size.width, size.height),
            app_bounds: Some(rect(size.width, size.height)),
            max_bounds: rect(display.width, display.height),
            windowing_mode: WINDOWING_MODE_FREEFORM,
            rotation: ROTATION_UNDEFINED,
            display_rotation: ROTATION_UNDEFINED,
            ..Default::default()
        },
        ..Configuration::default()
    }
}

/// `task`'s merged override as sent to its activities and windows (launch, relayout, resized, configuration change), stamped with the Task's configuration seq: the default display's override
/// is the global configuration (RootWindowContainer.dispatchConfigurationToChild:611-614), the Task's override on top (ConfigurationContainer.onMergedOverrideConfigurationChanged:382-394)
/// = [`task_configuration`]. The global part must be in it: a relayout's reply reaches the activity before its queued change item (ViewRootImpl.performConfigurationChange -> handleActivityConfigurationChanged
/// against the not yet applied process configuration), takes the seq, and the item is then dropped as not newer -> an override without the night bits lost the uiMode change.
pub(crate) fn sent_task_override<C: Clone + PartialEq>(
    tasks: &Tasks<C>,
    display: &DisplayModel,
    task: TaskId,
    size: TaskSize,
) -> Configuration {
    Configuration {
        seq: tasks.config_seq(task),
        ..configuration_of_task(tasks, display, task, size)
    }
}

/// [`task_configuration`] of `task`: a size-compat Task reads its kept dpi, and its bounds as the max bounds (AOSP sandboxes them for such activities).
pub(crate) fn configuration_of_task<C: Clone + PartialEq>(
    tasks: &Tasks<C>,
    display: &DisplayModel,
    task: TaskId,
    size: TaskSize,
) -> Configuration {
    let kept = tasks.kept_dpi(task);
    let display = DisplayModel {
        dpi: kept.unwrap_or(display.dpi),
        ..*display
    };
    let mut config = task_configuration(
        &display,
        tasks.locale(),
        tasks.night(),
        tasks.touchscreen(),
        size,
    );
    if kept.is_some() {
        config.window_configuration.max_bounds = config.window_configuration.bounds.clone();
    }
    config
}

/// The configuration of a Task of `size` on `display`: the global configuration with the Task's override (the fields the override sets replace the global ones).
pub(crate) fn task_configuration(
    display: &DisplayModel,
    locale: Option<&str>,
    night: Night,
    touchscreen: bool,
    size: TaskSize,
) -> Configuration {
    let over = task_override(display, size);
    let mut config = global_configuration(display, locale, night, touchscreen);
    config.screen_width_dp = over.screen_width_dp;
    config.screen_height_dp = over.screen_height_dp;
    config.smallest_screen_width_dp = over.smallest_screen_width_dp;
    config.orientation = over.orientation;
    // the override's LONG, SIZE and COMPAT replace the global's (AOSP Configuration.updateFrom, Configuration.java:1700-1722); LAYOUTDIR and ROUND stay the display's
    config.screen_layout = over.screen_layout
        | (config.screen_layout & (SCREENLAYOUT_LAYOUTDIR_MASK | SCREENLAYOUT_ROUND_MASK));
    let rotations = (
        config.window_configuration.rotation,
        config.window_configuration.display_rotation,
    );
    config.window_configuration = over.window_configuration;
    // the override leaves them undefined: the parent's stay
    (
        config.window_configuration.rotation,
        config.window_configuration.display_rotation,
    ) = rotations;
    config
}

/// The configuration of the process `pid` (WindowProcessController.getConfiguration): the configuration of the Task it follows ([`Tasks::process_task`], its activity launched last, kept by
/// activity_task), else the global one. The one source of bindApplication's, LaunchActivityItem.curConfig, ConfigurationChangeItem and the global part of a window's MergedConfiguration.
/// activityType stays undefined and seq the global's (0), as WindowProcessController.resolveOverrideConfiguration leaves them.
pub(crate) fn process_configuration<C: Clone + PartialEq>(
    tasks: &Tasks<C>,
    pid: i32,
) -> Configuration {
    let display = tasks.display();
    match tasks
        .process_task(pid)
        .and_then(|t| Some((t, tasks.size(t)?)))
    {
        Some((task, size)) => configuration_of_task(tasks, &display, task, size),
        None => global_configuration(&display, tasks.locale(), tasks.night(), tasks.touchscreen()),
    }
}

/// WindowProcessController.dispatchConfiguration:1770: a process configuration as its ConfigurationChangeItem (device 0: the default display's).
pub(crate) fn configuration_change_item(configuration: Configuration) -> ClientTransactionItem {
    ClientTransactionItem::ConfigurationChange(Box::new(ConfigurationChangeItem {
        configuration,
        device_id: DEVICE_ID_DEFAULT,
    }))
}

/// The plain form of a configuration: the fields config_diff reads, as the parcelable holds them (undefined stays as the parcel has it).
impl From<&Configuration> for Config {
    fn from(c: &Configuration) -> Self {
        let rect = |r: &Rect| config_diff::Rect4 {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };
        let w = &c.window_configuration;
        Config {
            font_scale: c.font_scale,
            mcc: c.mcc,
            mnc: c.mnc,
            locale_list: c.locale_list.clone(),
            touchscreen: c.touchscreen,
            keyboard: c.keyboard,
            keyboard_hidden: c.keyboard_hidden,
            hard_keyboard_hidden: c.hard_keyboard_hidden,
            navigation: c.navigation,
            navigation_hidden: c.navigation_hidden,
            orientation: c.orientation,
            screen_layout: c.screen_layout,
            color_mode: c.color_mode,
            ui_mode: c.ui_mode,
            screen_width_dp: c.screen_width_dp,
            screen_height_dp: c.screen_height_dp,
            smallest_screen_width_dp: c.smallest_screen_width_dp,
            density_dpi: c.density_dpi,
            assets_seq: c.assets_seq,
            font_weight_adjustment: c.font_weight_adjustment,
            grammatical_gender: c.grammatical_gender,
            window: config_diff::Window {
                bounds: rect(&w.bounds),
                app_bounds: w.app_bounds.as_ref().map(rect),
                max_bounds: rect(&w.max_bounds),
                windowing_mode: w.windowing_mode,
                activity_type: w.activity_type,
                always_on_top: w.always_on_top,
                rotation: w.rotation,
                display_rotation: w.display_rotation,
            },
        }
    }
}

/// ActivityTaskSupervisor.java:1034: the ResumeActivityItem realStartActivityLocked schedules after the launch (andResume), with the same token as the launch.
/// isForward is the launch's (the transition is forward), no compat fake focus.
pub(crate) fn resume_item(token: SpIBinder) -> ResumeActivityItem {
    ResumeActivityItem {
        activity_token: Some(token),
        proc_state: PROCESS_STATE_UNKNOWN,
        is_forward: true,
        should_send_compat_fake_focus: false,
    }
}

/// The LaunchActivityItem of `p`'s `activity` (ActivityTaskSupervisor.realStartActivityLocked's launch): `intent` as the start sent it, the controller every activity names. Built by activity_task when the machine's Launch step is sent.
/// `process_config` = curConfig, the process's configuration (prepareConfigurationForLaunchingActivity:1868, [`process_configuration`]), already following this activity;
/// `task_override` = the activity's merged override configuration (ActivityTaskSupervisor.java:1001 `r.getMergedOverrideConfiguration()`): its freeform Task's, so onCreate lays out at the Task's size, not the display's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn launch_item(
    packages: &Packages,
    process_config: Configuration,
    task_override: Configuration,
    controller: &SpIBinder,
    p: &PackageRecord,
    activity: &ActivityInfo,
    token: SpIBinder,
    ident: i32,
    intent: Intent,
) -> LaunchActivityItem {
    let info = package::activity_info(p, packages, activity, package::STOCK_PM_FLAGS);
    LaunchActivityItem {
        activity_token: Some(token),
        ident,
        cur_config: Some(process_config),
        override_config: Some(task_override),
        device_id: DEVICE_ID_DEFAULT,
        proc_state: PROCESS_STATE_TOP,
        is_forward: true,
        activity_client_controller: Some(controller.clone()),
        activity_window_info: Some(ActivityWindowInfo::default()),
        intent: Some(intent),
        info: Some(info),
        ..Default::default()
    }
}

/// ContentProviderRecord, reduced: a provider some caller asked for, from its process start until its process dies.
struct ProviderRecord {
    package: String,
    class: String,
    /// the process that hosts it (ProviderInfo.processName)
    process: String,
    /// resolved for the stock PackageManager flags (package::process_providers)
    info: ProviderInfo,
    /// IContentProvider, once publishContentProviders delivered it
    provider: Option<SpIBinder>,
    /// the publishing process
    pid: Option<i32>,
    /// callers told at publication (ContentProviderConnection.waiting)
    waiters: Vec<Strong<dyn IApplicationThread>>,
}

impl ProviderRecord {
    fn key(&self) -> provider_connections::ProviderKey {
        (self.package.clone(), self.class.clone())
    }

    /// ContentProviderRecord.newHolder (ContentProviderRecord.java:89-96), no connection; noReleaseNeeded as its constructor (:75-76): a root or system uid provider, Settings app excepted.
    fn holder(&self) -> ContentProviderHolder {
        let uid = self.info.component.application_info.uid as u32;
        ContentProviderHolder {
            info: self.info.clone(),
            provider: self.provider.clone(),
            connection: None,
            no_release_needed: permission::is_system_or_root(uid)
                && self.package != SETTINGS_APP_PACKAGE,
            local: false,
        }
    }
}

/// A caller waiting on a provider that will not be published: told publish status false after the lock (Inner::deliver).
struct LostWaiter {
    thread: Strong<dyn IApplicationThread>,
    holder: ContentProviderHolder,
    authority: String,
}

/// What a state change leaves for after the state lock: the pids to kill, and the waiters to tell (Inner::deliver).
#[derive(Default)]
struct Effects {
    pids: Vec<i32>,
    lost: Vec<LostWaiter>,
    bound: Vec<Bound>,
}

/// The windows a waiting record bound to its process asks for, once the state lock is released (Inner::show_bound).
#[derive(Default)]
struct Bound {
    /// a new Task whose host is a process that was already starting: it is told to open the Task's window
    adopted: Option<TaskId>,
    /// (Task, pid): the process shows the Task as a child toplevel
    viewer: Option<(TaskId, i32)>,
}

/// The Settings app, the exception to a system provider's noReleaseNeeded (ContentProviderRecord.java:76).
const SETTINGS_APP_PACKAGE: &str = "com.android.settings";

/// PMS resolveContentProvider, user 0: the first package with a provider of `authority` (ProviderInfo.authority is `;`-separated), resolved as process_providers does for its process.
pub(crate) fn resolve_provider<'a>(
    packages: &'a Packages,
    authority: &str,
) -> Option<(&'a PackageRecord, ProviderInfo)> {
    let has = |d: &ProviderInfo| {
        d.authority
            .as_deref()
            .is_some_and(|a| a.split(';').any(|x| x == authority))
    };
    packages.all().iter().find_map(|p| {
        let process = p
            .providers()
            .find(|d| has(d))?
            .component
            .process_name
            .clone()?;
        package::process_providers(p, packages, &process, package::STOCK_PM_FLAGS)
            .into_iter()
            .find(|d| has(d))
            .map(|d| (p, d))
    })
}

/// ActiveInstrumentation (frameworks/base/services/core/java/com/android/server/am/ActiveInstrumentation.java), reduced: one target process, no profiler, no SDK sandbox.
struct ActiveInstrumentation {
    /// mClass (= mResultClass): the Instrumentation class's component.
    class: ComponentName,
    /// mTargetInfo's package: the package whose code the process runs.
    target_package: String,
    arguments: Option<Bundle>,
    watcher: Option<Strong<dyn IInstrumentationWatcher>>,
    ui_connection: Option<Strong<dyn IUiAutomationConnection>>,
    /// mCurResults: what addInstrumentationResults gathered.
    cur_results: Option<Bundle>,
    no_restart: bool,
}

/// The root activity a process start launches into a Task of its own.
enum Root {
    /// The package's launcher ([`ActivityManager::start_launcher`]): the launcher activity of this class, None: the first
    Launcher(Option<String>),
    /// The HOME activity [`ActivityManager::start_home`] resolved, by class
    Home(String),
    /// The activity of an app's start into a new Task, whose process was not running: the Task and its record exist, the process becomes its host
    Started { task: TaskId, class: String },
}

impl Root {
    fn activity<'a>(&self, packages: &Packages, p: &'a PackageRecord) -> Option<&'a ActivityInfo> {
        match self {
            Root::Launcher(None) => packages.launcher(p),
            Root::Launcher(Some(class)) => packages
                .launchers(p)
                .find(|a| a.component.item.name.as_ref() == Some(class)),
            Root::Home(class) | Root::Started { class, .. } => p.activity(class),
        }
    }

    /// The category of the start's intent filter.
    fn category(&self) -> &'static str {
        match self {
            Root::Launcher(_) => activity_task::CATEGORY_LAUNCHER,
            Root::Home(_) => activity_task::CATEGORY_HOME,
            // never read: its record carries the start's own intent
            Root::Started { .. } => "",
        }
    }

    /// The refusal when the record has no such activity.
    fn missing(&self, p: &PackageRecord) -> std::io::Error {
        std::io::Error::other(match self {
            Root::Launcher(None) => format!("{} has no launcher activity", p.name()),
            Root::Launcher(Some(class)) => {
                format!("{} has no launcher activity {class}", p.name())
            }
            Root::Home(class) | Root::Started { class, .. } => {
                format!("{} has no activity {class}", p.name())
            }
        })
    }
}

/// A process the services started (ProcessRecord, reduced); its `thread` is set once it attached.
struct ProcessRecord {
    package: String,
    process_name: String,
    uid: u32,
    /// ProcessRecord.getStartSeq
    start_seq: i64,
    /// the binderd tag [`ProcessControl::start`] returned: the calling pid of this process's transactions
    pid: i32,
    /// ProcessRecord.getDisabledCompatChanges: fixed at the start, handed to the zygote and to bindApplication
    disabled_compat_changes: Vec<i64>,
    attach: Attach,
    /// started for the package's launcher: its record waits in the launch Task, made at the process start (Tasks::hosted_by), and is launched at the attach
    /// (ActivityTaskSupervisor.realStartActivityLocked, activity_task.rs)
    launch_activity: bool,
    /// ProcessRecord.getActiveInstrumentation
    instr: Option<ActiveInstrumentation>,
    /// finishAttachApplication ran: the process takes its deliveries and service calls (the attach is complete; its thread alone is not enough)
    attach_finished: bool,
    /// elapsed ms of the last holding change ([`Inner::touch_all_locked`]): the headless grace runs from here while nothing holds the process (uid_state::ends)
    touched: u64,
    /// elapsed ms of the start (ProcessRecord.mStartUptime, ProcessList.startProcessLocked :1846): the attach logs its time since ([`attached_line`])
    started: u64,
    /// why the activity service ended this process; None while it lives. Read by its death (services_died: restart or not)
    kill_reason: Option<KillReason>,
    /// what the host was last told ([`Inner::apply_process_groups`]); None: nothing yet
    group: Option<ProcessGroup>,
}

/// Why the activity service ended a process it started: a window's close (removeTask, M29), the empty-headless end rule (uid_state::ends), or a crash that made it bad
/// (AppErrors removeProcessLocked(app, false, tryAgain): its services restart only if `try_again`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KillReason {
    WindowClosed,
    EmptyHeadless,
    Bad { try_again: bool },
}

/// AMC DEFAULT_PROCESS_KILL_TIMEOUT_MS (ActivityManagerConstants.java:249, 10 s): how long a start waits for its killed predecessor before it is cancelled.
const PROCESS_KILL_TIMEOUT_BASE_MS: u64 = 10_000;
/// AMC DEFAULT_SERVICE_START_FOREGROUND_TIMEOUT_MS (ActivityManagerConstants.java:318, 30 s): a startForegroundService's service must call startForeground within it.
const SERVICE_START_FOREGROUND_TIMEOUT_MS: u64 = 30_000;
/// AMC DEFAULT_SERVICE_START_FOREGROUND_ANR_DELAY_MS (ActivityManagerConstants.java:320, 10 s): the ANR follows a startForeground timeout this long after its stop (AS :7640).
const SERVICE_START_FOREGROUND_ANR_DELAY_MS: u64 = 10_000;

/// The activity service's delayed messages (am_handler.rs), keyed by what each concerns.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Timer {
    /// removeTask's kill (KILL_TASK_PROCESSES_TIMEOUT): the Task's processes end unless its destroy came first
    KillTask(TaskId),
    /// a uid's settle sweep (uid_state, OomAdjuster idleUids at bgTime + 60 s)
    UidSettle(u32),
    /// an empty headless process's grace, by ProcessRecord.start_seq
    EmptyProcess(i64),
    /// a service's restart (service_records.rs `Restart.at`, ActiveServices.scheduleServiceRestartLocked's restarter): one per component, re-armed by each scheduled restart
    Restart((String, String)),
    /// a deferred start's limit on its predecessor's death (PROCESS_KILL_TIMEOUT_BASE_MS x the multiplier), by the waiting record's start_seq
    PredecessorKill(i64),
    /// a process's start timeout (PROC_START_TIMEOUT_BASE_MS x the multiplier), by ProcessRecord.start_seq: a process still unattached when it fires failed to attach
    ProcessStart(i64),
    /// a broadcast delivery's timeout (BROADCAST_FG / BG_TIMEOUT): the delivery (pid, broadcast, receiver index); broadcasts_am.rs ignores a delivery that ended
    Broadcast { pid: i32, id: u64, index: usize },
    /// a cold start's backstop (hw_timeouts: PENDING_COLD_START_ABANDON_BASE_MS x the multiplier): the start of process `key` named by its token; releases the broadcast queue's slot, ends no process
    ColdStart { key: ProcKey, token: u64 },
    /// a temp allowlist grant's expiry, by uid (uid_state `on_temp_expired`): the uid settles at the deadline that returns (`UidSettle`)
    TempExpiry(u32),
    /// a started foreground service's startForeground deadline (SERVICE_START_FOREGROUND_TIMEOUT_MS), by component; armed when the start is delivered (AS :6199-6204)
    FgsStart((String, String)),
    /// a startForeground timeout's ANR, 10 s after the stop: the host pid of the process that ran the service (AS :7640)
    FgsAnr(i32),
    /// a launch held behind its package's first-start boot broadcasts, released (due now) by BOOT_COMPLETED's final result: the launch runs here, off the state lock; by start_seq
    HeldLaunch(i64),
    /// the delayed end of a provider connection's last reference (provider_connections.rs REMOVE_DELAY_MS); `seq` keeps each release its own message
    ProviderRelease {
        connection: u64,
        stable: bool,
        seq: u64,
    },
    /// a launch's fixed-orientation turn that changed other Tasks' display (start_process_locked): its fan-out runs here, once the state lock is released (display_turned, "launch")
    LaunchTurn(DisplayChange),
    /// something that may be in use changed: the report runs here, once the state and machine locks are released ([`Inner::report_use`])
    Use,
}

/// The thread of an attached process and the death link on its binder (AppDeathRecipient, ActivityManagerService.java:4600); the recipient is only held so the link outlives the attach call.
struct Attached {
    thread: Strong<dyn IApplicationThread>,
    /// the process's pid in its own sandbox ([`ProcessControl::program_pid`], read at attach); None when the lookup failed (logged)
    program_pid: Option<i32>,
    attached_at_ms: u64,
    _death: DeathRecipient,
}

/// Attach state: Pending has a thread and death link; only Bound receives app traffic.
enum Attach {
    None,
    Pending(Attached),
    Bound(Attached),
}

impl Attach {
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    fn is_pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    fn is_bound(&self) -> bool {
        matches!(self, Self::Bound(_))
    }

    fn is_attached(&self) -> bool {
        !self.is_none()
    }

    fn attached(&self) -> Option<&Attached> {
        match self {
            Self::None => None,
            Self::Pending(attached) | Self::Bound(attached) => Some(attached),
        }
    }

    fn bound(&self) -> Option<&Attached> {
        match self {
            Self::Bound(attached) => Some(attached),
            Self::None | Self::Pending(_) => None,
        }
    }

    fn mark_bound(&mut self) {
        let state = std::mem::replace(self, Self::None);
        *self = match state {
            Self::Pending(attached) => Self::Bound(attached),
            other => other,
        };
    }
}

#[derive(Default)]
struct State {
    processes: Vec<ProcessRecord>,
    /// ProcessList.mProcStartSeqCounter: counts from 0, pre-incremented.
    proc_start_seq_counter: i64,
    /// ActivityManagerService.mApplicationSharedMemoryReadOnlyFd's region
    shared_memory: Option<ApplicationSharedMemory>,
    /// BroadcastController's registrations and stickies
    broadcasts: Broadcasts<ReceiverHandle, Intent>,
    /// every broadcast's delivery state and the process queues (broadcast_dispatch.rs); the deliveries that wait for a process are its
    dispatcher: Dispatch,
    /// ActiveServices' service records (service_records.rs)
    services: active_services::Services,
    /// ProviderMap: the providers asked for, starting or published
    providers: Vec<ProviderRecord>,
    /// what the client processes hold of them
    provider_connections: provider_connections::Connections,
    /// counts the delayed releases (Timer::ProviderRelease)
    provider_releases: u64,
    /// the uid state (uid_state.rs): each uid's launch Tasks, idle flag and settle sweep
    uids: uid_state::Uids,
    /// the launch Tasks counted in `uids`, with their uid: a Task leaves once (task_gone_locked)
    open_tasks: std::collections::BTreeMap<TaskId, u32>,
    /// PackageFreezer's mFrozenPackages: each frozen package's freezes; a frozen package starts nothing (start_process_locked)
    frozen: std::collections::BTreeMap<String, Freeze>,
    /// install sessions being committed, from before their freeze (in use: the host must not end under an installer run)
    commits: u32,
    /// the packages that got the boot broadcasts at a first process start this run (D2 clause 2, broadcast::first_start_boot)
    booted: std::collections::BTreeSet<String>,
    /// AppErrors' crash times, crash counts and bad processes (app_errors.rs)
    app_errors: crate::app_errors::AppErrors,
    /// processes (by start_seq) whose activity launch waits for their package's first-start BOOT_COMPLETED to finish (broadcasts_am.rs release_held_launches_locked)
    held_launches: std::collections::BTreeSet<i64>,
    /// by start_seq, the starts waiting for the death of a killed process of the same (name, uid) (ProcessRecord.mPredecessor): their record has no process yet, its pid is -start_seq
    deferred: std::collections::BTreeMap<i64, StartRequest>,
}

impl State {
    /// The record of (process, uid) that can be given work (mProcessNames). A killed one keeps its place until its death is reported, and is no target.
    fn usable(&self, process: &str, uid: u32) -> Option<&ProcessRecord> {
        self.processes
            .iter()
            .find(|r| r.kill_reason.is_none() && r.process_name == process && r.uid == uid)
    }
}

/// An IIntentReceiver as a registration key: equal when the binder is (mRegisteredReceivers is keyed by `receiver.asBinder()`). `System` is the services' own resultTo (AOSP's in-process
/// IIntentReceiver.Stub in UserController), run from the dispatcher's result, never a binder call.
#[derive(Clone)]
enum ReceiverHandle {
    Binder(Strong<dyn IIntentReceiver>),
    System(SystemStep),
}

impl PartialEq for ReceiverHandle {
    fn eq(&self, o: &Self) -> bool {
        match (self, o) {
            (Self::Binder(a), Self::Binder(b)) => a.as_binder() == b.as_binder(),
            (Self::System(a), Self::System(b)) => a == b,
            _ => false,
        }
    }
}

/// What the broadcast rules read of an Intent (broadcast::IntentKey); the categories as a set. resolvedType falls back to the Intent's own type (Intent.resolveTypeIfNeeded without a resolver).
pub(crate) fn intent_key(intent: &Intent, resolved_type: Option<&str>) -> IntentKey {
    let mut categories: Vec<String> = intent.categories.iter().flatten().cloned().collect();
    categories.sort();
    categories.dedup();
    IntentKey {
        action: intent.action.clone(),
        data: intent.data.clone(),
        r#type: intent.r#type.clone(),
        identifier: intent.identifier.clone(),
        package: intent.package.clone(),
        component: intent
            .component
            .as_ref()
            .map(|c| (c.package.clone(), c.class.clone())),
        categories,
        resolved_type: resolved_type
            .map(str::to_owned)
            .or_else(|| intent.r#type.clone()),
    }
}

/// An IntentFilter (registered, or a manifest `<intent-filter>`) in the rules' form: actions, categories, schemes, scheme-specific parts, authorities, paths, types (mDataTypes).
pub(crate) fn filter_of(f: &IntentFilter) -> broadcast::Filter {
    let flat = |v: &Vec<Option<String>>| v.iter().flatten().cloned().collect::<Vec<_>>();
    broadcast::Filter {
        actions: flat(&f.actions),
        categories: f.categories.as_ref().map(flat),
        schemes: f.data_schemes.as_ref().map(flat),
        ssps: non_empty(&f.data_scheme_specific_parts, pattern_of),
        authorities: non_empty(&f.data_authorities, |a| broadcast::Authority {
            host: a.host.clone().unwrap_or_default(),
            wild: a.wild,
            port: a.port,
        }),
        paths: non_empty(&f.data_paths, pattern_of),
        types: f.data_types.as_ref().map(flat),
    }
}

/// The codec reads a count of 0 as an empty list; AOSP writes null and an empty list alike (IntentFilter.writeToParcel), so empty is null.
fn non_empty<T, U>(v: &[T], map: impl Fn(&T) -> U) -> Option<Vec<U>> {
    (!v.is_empty()).then(|| v.iter().map(map).collect())
}

/// A parcelled PatternMatcher. A null pattern is not a valid filter (AOSP's matchPattern throws on it); it reads as "".
fn pattern_of(p: &atl_parcelables::parts::PatternMatcher) -> pattern_matcher::Pattern {
    pattern_matcher::Pattern {
        pattern: p.pattern.clone().unwrap_or_default(),
        kind: p.kind,
        parsed: p.parsed_pattern.clone().unwrap_or_default(),
    }
}

/// InstrumentationReporter.Report: a status or the final report for a watcher.
enum Report {
    Status {
        watcher: Strong<dyn IInstrumentationWatcher>,
        name: ComponentName,
        code: i32,
        results: Option<Bundle>,
    },
    Finished {
        watcher: Strong<dyn IInstrumentationWatcher>,
        name: ComponentName,
        code: i32,
        results: Option<Bundle>,
    },
}

/// InstrumentationReporter: delivers reports to watchers on its own thread, in order, so no call into a watcher (a blocking, non-oneway binder call into another process) is made under the state lock.
/// AOSP's thread starts on demand and ends after ten idle seconds; this one lives as long as the services.
struct Reporter {
    queue: Mutex<Sender<Report>>,
}

impl Reporter {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Report>();
        std::thread::Builder::new()
            .name("InstrumentationReporter".into())
            .spawn(move || {
                for report in rx {
                    let (what, result) = match &report {
                        Report::Status {
                            watcher,
                            name,
                            code,
                            results,
                        } => (
                            "status",
                            watcher.r#instrumentationStatus(Some(name), *code, results.as_ref()),
                        ),
                        Report::Finished {
                            watcher,
                            name,
                            code,
                            results,
                        } => (
                            "finished",
                            watcher.r#instrumentationFinished(Some(name), *code, results.as_ref()),
                        ),
                    };
                    if let Err(e) = result {
                        log(format_args!(
                            "Failure reporting {what} to instrumentation watcher: {e}"
                        ));
                    }
                }
            })
            .expect("starting the InstrumentationReporter thread");
        Reporter {
            queue: Mutex::new(tx),
        }
    }

    fn report(&self, report: Report) {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // the receiver ends with the process; a failed send means shutdown
        let _ = queue.send(report);
    }
}

/// The paths a PendingIntent record sends through (pending_intent.rs): a BROADCAST record's send_broadcast and a SERVICE record's start, as the record's creator. Weak, so the records do not keep the service alive.
struct IntentRoute(Weak<Inner>);

impl IntentSink for IntentRoute {
    fn send_as(
        &self,
        intent: &Intent,
        uid: u32,
        user_id: i32,
        finished: Option<&Strong<dyn IIntentReceiver>>,
        options: &crate::pending_intent::SendOptions,
        caller: u32,
    ) -> binder::Result<()> {
        let inner = self
            .0
            .upgrade()
            .ok_or_else(|| illegal_state("PendingIntent send: the service is gone"))?;
        // BroadcastController :965-988: a temp allowlist request needs one of its permissions from the real caller
        if options.temp_requested
            && !crate::pending_intent::may_request_temp_allowlist(|p| inner.holds(caller, p))
        {
            atl_diag::refused(
                AM,
                "PendingIntent broadcast temp allowlist (permission denied)",
            );
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "Permission Denial: broadcast temp allowlist from uid {caller} requires CHANGE_DEVICE_IDLE_TEMP_WHITELIST or START_ACTIVITIES_FROM_BACKGROUND or START_FOREGROUND_SERVICES_FROM_BACKGROUND"
                )),
            ));
        }
        // the finishedReceiver belongs to the process that called send (PendingIntentRecord.sendInner's resultToApp)
        let caller_pid = ThreadState::get_calling_pid();
        ActivityManager { inner }.send_pending_broadcast(
            intent,
            uid,
            user_id,
            finished.map(|h| (h, caller_pid)),
            options.grant,
        )
    }

    fn start_service_as(
        &self,
        intent: &Intent,
        uid: u32,
        _user_id: i32,
        foreground: bool,
        options: &crate::pending_intent::SendOptions,
        caller: u32,
    ) -> binder::Result<()> {
        let inner = self
            .0
            .upgrade()
            .ok_or_else(|| illegal_state("PendingIntent send: the service is gone"))?;
        // PendingIntentRecord :604-613: only a FOREGROUND_SERVICE send grants its options' allowlist, to the creator, and only for a caller that may request one (tempAllowlistForPendingIntentLocked :15723-15733)
        let grant = match options.grant {
            Some(grant)
                if foreground
                    && crate::pending_intent::may_request_temp_allowlist(|p| {
                        inner.holds(caller, p)
                    }) =>
            {
                Some(grant)
            }
            Some(_) if foreground => {
                atl_diag::answered(
                    AM,
                    "PendingIntent temp allowlist (caller holds no permission)",
                );
                None
            }
            _ => None,
        };
        inner.start_service_as(intent, uid, foreground, grant);
        Ok(())
    }
}

struct Inner {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    control: Arc<dyn ProcessControl>,
    /// what the host was last told is in use ([`Inner::report_use`]); None: nothing yet, the boot is not over. Taken before the state lock, never under it
    use_report: Mutex<Option<Option<String>>>,
    /// `ro.hw_timeout_multiplier`:scales the process-start timer here and the broadcast timers in the dispatcher (hw_timeouts.rs)
    hw: HwTimeouts,
    state: Mutex<State>,
    reporter: Reporter,
    /// the activity lifecycle: records, launches and starts (activity_task.rs); the client controller forwards its acks here
    atm: Arc<ActivityTasks>,
    /// the Tasks: a launch that starts a Task creates it here and binds its activity's token to it (tasks.rs)
    tasks: Arc<Tasks<SpIBinder>>,
    /// the display service's callbacks: a display change (a monitor report or a turn) reaches them (display_changed)
    display_callbacks: Arc<DisplayCallbacks>,
    /// the apps' UI agents: a turned Task's window is resized through the agent of its process (turn_window)
    agents: Arc<UiAgents>,
    /// what each activity reported (ReportedBuckets), shared with the activity client controller
    buckets: Arc<ReportedBuckets>,
    /// the broadcast sender thread (broadcast_queue.rs)
    broadcast_queue: broadcast_queue::Queue,
    /// the PendingIntent records (pending_intent.rs)
    pending: PendingIntents,
    /// the sender of the bound-service calls (active_services.rs)
    service_calls: active_services::Outbox,
    /// false is the test-only break (`--no-bind-service`): every bindService answers 0 (no such service), so ServiceConnection and the job runner never connect
    bind_services: bool,
    /// set by ActivityManager::stop_restarts (the daemon's SIGTERM): no persistent restart from then on
    stopping: AtomicBool,
    /// Removed Tasks whose processes wait for the top's activityDestroyed or the timeout (Task.mKillProcessesOnDestroyed)
    kill_armed: Mutex<std::collections::BTreeSet<TaskId>>,
    /// the sysconfig allow list (SystemConfig.getAllowImplicitBroadcasts, system_config.rs): send_broadcast_locked adds INCLUDE_BACKGROUND to an intent of one of these actions
    implicit_broadcasts: std::collections::BTreeSet<String>,
    /// PlatformCompat's changes (compat_config.rs)
    compat: CompatConfig,
    /// SystemConfig.getAllowInPowerSave (system_config.rs): package names; their system packages' appIds are AMS's mDeviceIdleAllowlist ([`Inner::on_device_idle_allowlist`])
    power_save: Arc<crate::device_idle::PowerSaveAllowlist>,
    /// the activity service's delayed messages (am_handler.rs): removeTask's kill, the uid settle sweep, an empty headless process's grace
    handler: AmHandler<Timer, Timer>,
    /// the clock of the delayed messages: uid_state's times are elapsed ms from here ([`Inner::now_ms`])
    origin: std::time::Instant,
    /// the empty-headless grace, ms (`--empty-process-grace-ms`): a process nothing holds ends this long after its last holding change, with its uid idle
    empty_grace_ms: u64,
    /// `--window-close-stops-services`: a window's close ends its processes' services without a restart (AOSP restarts STICKY ones)
    window_close_stops_services: bool,
    /// `--relaunch-after-update`: a package whose live activity its own update killed gets its launcher started again when the freeze ends (AOSP: it stays stopped)
    relaunch_after_update: bool,
    /// `--no-close-task` withholds CLOSE_TASK after a Task leaves while its process lives.
    close_task: bool,
    /// the foreground service notifications (ServiceRecord.postNotification): posted and cancelled as the app's own (notification.rs)
    notices: Arc<dyn crate::notification::ForegroundNotices>,
    /// bindApplication's `services` (mAppBindArgs, [`common_services`]), built at the first bind
    common_services: std::sync::OnceLock<Map>,
}

/// ActivityManagerService.getCommonServicesLocked (:2793-2833, the non-isolated list; no isolated processes here), by Context constant value. ActivityThread puts the map in ServiceManager's
/// cache, so an app reaches these without a servicemanager lookup -- the only way for those its domain may not `find` (window, display: system_api_service, not app_api_service).
const COMMON_SERVICES: [&str; 21] = [
    "package",
    "permissionmgr",
    "window",
    "alarm",
    "display",
    "network_management",
    "connectivity",
    "accessibility",
    "input_method",
    "input",
    "graphicsstats",
    "appops",
    "content",
    "jobscheduler",
    "notification",
    "vibrator",
    "account",
    "power",
    "user",
    "mount",
    "platform_compat",
];

/// The map of [`COMMON_SERVICES`] as addServiceToMap fills it: ServiceManager.getService of each, an absent one skipped. Built once at the first bind, as mAppBindArgs is: atl-system-services
/// registers every service before `services: ready`, and no process starts before that, so no later registration is missed.
fn common_services() -> Map {
    Map {
        entries: COMMON_SERVICES
            .iter()
            .filter_map(|&name| {
                binder::check_service(name).map(|b| {
                    (
                        MapValue::String(Some(name.to_owned())),
                        MapValue::Binder(Some(b)),
                    )
                })
            })
            .collect(),
    }
}

/// The service; a clone shares it (one is registered with servicemanager, another starts the launcher package).
#[derive(Clone)]
pub struct ActivityManager {
    inner: Arc<Inner>,
}

/// One package's freezes: they nest; `relaunch`: one of them killed a live activity, with `--relaunch-after-update` on.
#[derive(Default)]
struct Freeze {
    count: u32,
    relaunch: bool,
}

/// A freeze of a package (PackageFreezer): while it lives the package starts nothing; its drop counts the freeze down (PackageFreezer.close :110-121).
pub struct Frozen {
    inner: Arc<Inner>,
    package: String,
}

impl Drop for Frozen {
    fn drop(&mut self) {
        // one hold of the state lock from the unfreeze to the relaunch's record: no report in between can see nothing in use
        let mut st = self.inner.state();
        let Some(freeze) = st.frozen.get_mut(&self.package) else {
            return;
        };
        freeze.count -= 1;
        if freeze.count > 0 {
            return;
        }
        self.inner.use_changed();
        if !st.frozen.remove(&self.package).is_some_and(|f| f.relaunch) {
            return;
        }
        let package = &self.package;
        log(format_args!(
            "relaunching {package}: its update stopped a live activity"
        ));
        if let Err(e) = self.inner.start_launcher_locked(&mut st, package, None) {
            log(format_args!("relaunch of {package} failed: {e}"));
        }
    }
}

impl crate::install::PackageStops for ActivityManager {
    fn freeze(&self, package: &str) -> Box<dyn Send> {
        Box::new(self.freeze_package(package))
    }

    fn committing(&self) -> Box<dyn Send> {
        self.inner.state().commits += 1;
        self.inner.use_changed();
        Box::new(Committing(Arc::clone(&self.inner)))
    }
}

/// A session being committed ([`crate::install::PackageStops::committing`]).
struct Committing(Arc<Inner>);

impl Drop for Committing {
    fn drop(&mut self) {
        self.0.state().commits -= 1;
        self.0.use_changed();
    }
}

/// The attach of a started process (AMS attachApplicationLocked: event am_proc_bound :4610; PROCESS_START_TIME's bind - start :4984): `took` = start -> attach on the services' monotonic clock.
/// One line per process; the harness records it as the declared wait behind the start timeout's need.
fn attached_line(rec: &ProcessRecord, now_ms: u64) -> String {
    format!(
        "process {} (pid {}) attached took={} at={}",
        rec.process_name,
        rec.pid,
        now_ms.saturating_sub(rec.started),
        atl_diag::wall_stamp()
    )
}

pub(crate) fn log(msg: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "services: {msg}");
}

/// UserController.isUserRunning:3074 with one started user, the system user in STATE_RUNNING_UNLOCKED: any other id has no state; the only flag it fails is FLAG_AND_LOCKED, and FLAG_OR_STOPPED is checked first.
fn system_user_running(user_id: i32, flags: i32) -> bool {
    /// ActivityManager.FLAG_OR_STOPPED / FLAG_AND_LOCKED.
    const FLAG_OR_STOPPED: i32 = 1;
    const FLAG_AND_LOCKED: i32 = 2;
    user_id == 0 && (flags & FLAG_OR_STOPPED != 0 || flags & FLAG_AND_LOCKED == 0)
}

pub(crate) fn security(msg: &str) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(msg))
}

fn illegal_state(msg: &str) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_STATE, Some(msg))
}

pub(crate) fn illegal_argument(msg: &str) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_ARGUMENT, Some(msg))
}

/// onBackPressed's effect: a known record's callback gets requestFinish. Unknown token or no callback: nothing sent, counted (AOSP returns the same way).
/// A failed send is logged, not returned: the call is oneway, so no caller hears of it. Returns whether requestFinish was sent.
fn back_pressed(known: bool, callback: Option<&dyn IRequestFinishCallback>) -> bool {
    let (true, Some(callback)) = (known, callback) else {
        atl_diag::answered(ACC, "onBackPressed: no such activity");
        return false;
    };
    if let Err(e) = callback.requestFinish() {
        log(format_args!("onBackPressed: requestFinish: {e:?}"));
    }
    true
}

/// What an unhandled Back on a Task's launcher root does: the system default behind ActivityClientController.shouldMoveTaskToBack. One value for every app now; a per-app setting chooses it later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RootBack {
    /// moveTaskToBack, Android 12+ (maintainer 2026-11-12): the window is minimized, the app keeps running.
    #[default]
    Minimize,
    /// requestFinish, as before Android 12: the root finishes, its window closes and with the last window the process ends.
    Close,
}

/// The policy applied to onBackPressed's choice: under [`RootBack::Close`] a move to the back finishes instead.
fn under_policy(back: Back, root: RootBack) -> Back {
    match (back, root) {
        (Back::TaskToBack { .. }, RootBack::Close) => Back::Finish,
        (back, _) => back,
    }
}

impl ActivityManager {
    /// `tasks` is the table the window service and the registry read: the launch binds each activity it starts to its Task there. `agents` are the apps' UI agents: a root Back minimizes through them,
    /// and a turned Task's window is resized through them. `display_callbacks` are the display service's: a display change reaches them.
    /// `back_finish` false is the test-only break (`--no-back-finish`): see [`ActivityClientController::back_finish`]. `root_back`: see [`RootBack`]. `orientation_reshape`: see [`OrientationReshape`]. `bind_services` false is the test-only
    /// break `--no-bind-service`: every bindService answers 0. `hw`: the multiplier of the process-start and broadcast timers ([`HwTimeouts`]). `implicit_broadcasts`: the sysconfig allow list ([`Inner::implicit_broadcasts`]).
    /// `close_task` false is the test-only break `--no-close-task`: `send_close_task` withholds CLOSE_TASK for a removed Task whose process lives.
    /// `power_save`: the boot-resolved shared device-idle allowlist ([`Inner::power_save`]).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        control: Arc<dyn ProcessControl>,
        tasks: Arc<Tasks<SpIBinder>>,
        agents: Arc<UiAgents>,
        display_callbacks: Arc<DisplayCallbacks>,
        back_finish: bool,
        root_back: RootBack,
        orientation_reshape: OrientationReshape,
        bind_services: bool,
        empty_grace_ms: u64,
        window_close_stops_services: bool,
        relaunch_after_update: bool,
        close_task: bool,
        notices: Arc<dyn crate::notification::ForegroundNotices>,
        hw: HwTimeouts,
        implicit_broadcasts: std::collections::BTreeSet<String>,
        compat: CompatConfig,
        power_save: Arc<crate::device_idle::PowerSaveAllowlist>,
    ) -> Self {
        let buckets = Arc::new(ReportedBuckets::default());
        ActivityManager {
            inner: Arc::new_cyclic(|inner| {
                let controller = BnActivityClientController::new_binder(
                    ActivityClientController {
                        buckets: Arc::clone(&buckets),
                        inner: inner.clone(),
                        back_finish,
                        root_back,
                        orientation_reshape,
                    },
                    BinderFeatures::default(),
                )
                .as_binder();
                let atm = Arc::new(ActivityTasks::new(
                    Arc::clone(&packages),
                    Arc::clone(&permissions),
                    Arc::clone(&tasks),
                    controller.clone(),
                ));
                let watched = inner.clone();
                atm.on_change(move || {
                    if let Some(inner) = watched.upgrade() {
                        inner.use_changed();
                    }
                });
                Inner {
                    atm,
                    use_report: Mutex::new(None),
                    packages,
                    permissions,
                    control,
                    hw,
                    state: Mutex::new(State {
                        dispatcher: Dispatch::with_hw(hw),
                        ..State::default()
                    }),
                    reporter: Reporter::new(),
                    tasks,
                    display_callbacks,
                    agents,
                    buckets,
                    broadcast_queue: broadcast_queue::Queue::new(),
                    pending: PendingIntents::new(Arc::new(IntentRoute(inner.clone()))),
                    service_calls: active_services::Outbox::new(),
                    bind_services,
                    stopping: AtomicBool::new(false),
                    kill_armed: Mutex::default(),
                    implicit_broadcasts,
                    compat,
                    power_save,
                    handler: {
                        let inner = inner.clone();
                        AmHandler::spawn("ActivityHandler", move |timer: Timer| {
                            if let Some(inner) = inner.upgrade() {
                                inner.on_timer(timer);
                            }
                        })
                        .expect("starting the ActivityHandler thread")
                    },
                    origin: std::time::Instant::now(),
                    empty_grace_ms,
                    window_close_stops_services,
                    relaunch_after_update,
                    close_task,
                    notices,
                    common_services: std::sync::OnceLock::new(),
                }
            }),
        }
    }

    /// The boot is over, `--launch` included: the host gets the first report of what is in use, and every change from now on.
    pub fn open_use_report(&self) {
        self.inner.report_use(true);
    }

    /// Reports a change now, ahead of the reply of the call that made it: a start's reply never overtakes its use.
    pub(crate) fn report_use(&self) {
        self.inner.report_use(false);
    }

    /// The services' start pass for persistent apps, after their registration (system_services.rs): see `Inner::start_persistent_apps`.
    pub fn start_persistent_apps(&self) {
        self.inner.start_persistent_apps();
    }

    /// The daemon is stopping (SIGTERM): no persistent process is restarted from now on, so the deaths its exit brings bring nothing back.
    pub fn stop_restarts(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
    }

    /// ActivityManagerService.systemReady's startHomeOnAllDisplays (RootWindowContainer.startHomeOnTaskDisplayArea): the MAIN + HOME activity the package manager resolves for the system
    /// (MATCH_DEFAULT_ONLY, highest priority) is launched as a process start's root. Nothing resolves (Provision disables itself once it has set the device provisioned, no other home app is
    /// installed, or a tie: there is no ResolverActivity) -> nothing starts.
    /// `skip_setup_wizard` (the first-boot adaptation): vendor setup wizards are no candidates ([`Packages::vendor_setup_wizard`]), so AOSP's Provision does the setup; off = AOSP's priority order.
    pub fn start_home(&self, skip_setup_wizard: bool) {
        let intent = Intent {
            action: Some(activity_task::ACTION_MAIN.into()),
            categories: vec![Some(activity_task::CATEGORY_HOME.into())],
            ..Default::default()
        };
        let installed = self.inner.packages.snapshot();
        let keep = |package: &str| {
            let skip = skip_setup_wizard && installed.vendor_setup_wizard(package);
            if skip {
                log(format_args!("home: setup wizard {package} skipped"));
            }
            !skip
        };
        let Some(component) = self
            .inner
            .atm
            .resolve_among(SYSTEM_UID, &intent, None, keep)
            .and_then(|i| i.component)
        else {
            log(format_args!("home: no activity"));
            return;
        };
        let mut st = self.inner.state();
        let packages = self.inner.packages.snapshot();
        let Some(p) = packages.by_name(&component.package) else {
            return;
        };
        let root = Root::Home(component.class);
        match self
            .inner
            .start_process_locked(&mut st, p, None, Some(&root), None)
        {
            Ok(()) => log(format_args!("home start {}", p.name())),
            Err(e) => log(format_args!("home start {} failed: {e}", p.name())),
        }
    }

    /// Starts the process of `package`'s launcher activity, which launches once the process has attached: what ActivityTaskManager does for a MAIN / LAUNCHER start (startActivity is not
    /// implemented, so atl-system-services calls this for its `--launch` package, the stand-in for the home screen's tap).
    /// `class`: one of its launcher activities (LauncherAppsService.startMainActivity: only one with MAIN + LAUNCHER), None: the first.
    pub fn start_launcher(&self, package: &str, class: Option<&str>) -> Result<(), String> {
        // state lock first, record read after it: a publish that waited for the lock is seen; start_process_locked refuses a record with no launcher
        let mut st = self.inner.state();
        self.inner.start_launcher_locked(&mut st, package, class)
    }

    /// The services' own bind (the job runner: JobServiceContext.executeRunnableJob's bindServiceAsUser): bindServiceLocked as the system uid. bindService's code: 1 bound, 0 no such service, -1 denied.
    pub fn bind_service_as_system(
        &self,
        intent: &Intent,
        conn: Strong<dyn IServiceConnection>,
        flags: i64,
    ) -> i32 {
        self.inner
            .bind_service_as_system(intent, conn, flags)
            .code()
    }

    /// unbindService of a connection [`Self::bind_service_as_system`] made; false when it had no bindings.
    pub fn unbind_service_as_system(&self, conn: Strong<dyn IServiceConnection>) -> bool {
        let mut st = self.inner.state();
        self.inner.unbind_service_locked(&mut st, conn)
    }

    /// The lifecycle the activity_task service (IActivityTaskManager) is built on.
    /// PackageFreezer.freezePackage (:65-97): the count and the package's stop share one hold of the state lock, so no start can land between them. The kills and the
    /// waiters' answers follow once the lock is released. The returned guard's drop counts the freeze down.
    pub fn freeze_package(&self, package: &str) -> Frozen {
        let fx = {
            let mut st = self.inner.state();
            // read before the stop takes the activities out of the stack
            let relaunch = self.inner.relaunch_after_update
                && st
                    .processes
                    .iter()
                    .any(|r| r.package == package && self.inner.atm.hosts_activity(r.pid));
            let freeze = st.frozen.entry(package.to_owned()).or_default();
            freeze.count += 1;
            freeze.relaunch |= relaunch;
            // AOSP's kill line (ProcessRecord.killLocked, ProcessList.killPackageProcessesLSP "stop <pkg> due to <reason>"), ahead of the kills: run-apk reads it (a replaced process is not the app's end)
            for r in st.processes.iter().filter(|r| r.package == package) {
                log(format_args!(
                    "Killing {}:{}/{}: stop {package} due to installPackageLI",
                    r.pid, r.process_name, r.uid
                ));
            }
            self.inner.force_stop_package_locked(&mut st, package)
        };
        self.inner.use_changed();
        self.inner.deliver(fx);
        Frozen {
            inner: Arc::clone(&self.inner),
            package: package.to_owned(),
        }
    }

    pub fn activity_tasks(&self) -> Arc<ActivityTasks> {
        Arc::clone(&self.inner.atm)
    }

    /// The activity usage history `usagestats` answers from.
    pub fn usage_log(&self) -> Arc<crate::usage_log::UsageLog> {
        self.inner.atm.usage_log()
    }

    /// The PendingIntent records (pending_intent.rs): ActivityTaskService::startActivityIntentSender sends an activity record through them.
    pub(crate) fn pending_intents(&self) -> &PendingIntents {
        &self.inner.pending
    }

    /// processinfo's view (process_info.rs): each pid's process as the caller (binderd tag `calling_tag`) numbers it, read at one instant; None where no attached process of its sandbox is.
    /// Only the caller's own records can match (pid_seen_by answers 0 for another sandbox's), so only those have their holdings read.
    pub fn process_states(&self, calling_tag: i32, pids: &[i32]) -> Vec<Option<ProcessState>> {
        let st = self.inner.state();
        let own: Vec<(i32, Option<i32>, ProcessState)> = st
            .processes
            .iter()
            .filter(|r| r.pid == calling_tag)
            .filter_map(|r| {
                let a = r.attach.bound()?;
                let state = uid_state::process_state(&self.inner.holdings_locked(&st, r));
                Some((r.pid, a.program_pid, state))
            })
            .collect();
        pids.iter()
            .map(|&pid| running_processes::state_of_pid(own.iter().copied(), calling_tag, pid))
            .collect()
    }

    /// The best state of the attached processes running `package`; None: none does.
    fn package_state(&self, package: &str) -> Option<ProcessState> {
        let st = self.inner.state();
        st.processes
            .iter()
            .filter(|r| r.package == package && r.attach.is_bound())
            .map(|r| uid_state::process_state(&self.inner.holdings_locked(&st, r)))
            .min()
    }

    /// ActivityManagerService.enforceUsageStatsPermission's two steps (:3109, :7903): SecurityException unless the app op or the held permission grants usage access.
    fn enforce_usage_stats(
        &self,
        method: &str,
        caller: u32,
        calling_package: Option<&str>,
    ) -> binder::Result<()> {
        const PACKAGE_USAGE_STATS: &str = "android.permission.PACKAGE_USAGE_STATS";
        if let Some(package) = calling_package {
            let am = self.clone();
            let app_ops = AppOps::new(
                Arc::clone(&self.inner.permissions),
                Arc::clone(&self.inner.packages),
                Arc::new(move |uid| am.uid_view(uid)),
            );
            if usagestats::usage_stats_permitted(
                &app_ops,
                &self.inner.permissions,
                caller,
                package,
            )? {
                return Ok(());
            }
        }
        if permission::is_system_or_root(caller) || self.inner.holds(caller, PACKAGE_USAGE_STATS) {
            return Ok(());
        }
        Err(security(&format!(
            "Permission denial for <{method}> from uid={caller} which requires PACKAGE_USAGE_STATS permission"
        )))
    }

    /// AMInternal.getUidProcessState and the uid observer history, for the shortcut and appops services (uid_state::UidView): the best state of `uid`'s attached processes, read at one instant.
    pub fn uid_view(&self, uid: u32) -> UidView {
        let st = self.inner.state();
        let state = st
            .processes
            .iter()
            .filter(|r| r.uid == uid && r.attach.is_bound())
            .map(|r| uid_state::process_state(&self.inner.holdings_locked(&st, r)))
            .min();
        UidView {
            state,
            top_since: st.uids.top_since(uid),
            restricted_since: st.uids.restricted_since(uid),
            now: self.inner.now_ms(),
        }
    }

    /// A display change (registry REPORT_MONITOR, the desktop's monitors, or a launch's turn): see [`Inner::display_changed`]. Every attached process gets its configuration again (ActivityTaskManagerService.updateGlobalConfigurationLocked),
    /// its Task's on the new display ([`process_configuration`]): a Task's override leaves density to the global configuration (task_override).
    pub fn display_changed(&self, change: DisplayChange) {
        self.inner.display_changed(change);
    }

    /// The desktop's colour scheme changed (atld's `NightChange`): the global configuration's night bits become `night` (UiModeManagerService.updateConfigurationLocked -> ActivityTaskManagerService.updateConfiguration),
    /// every attached process gets its configuration again and each Task's activities the change (relaunched or told, by their configChanges). Nothing happens for the state it already has.
    pub fn night_changed(&self, night: Night) {
        if let Some(tasks) = self.inner.tasks.set_night(night) {
            self.inner.night_changed(night, tasks);
        }
    }

    /// A process registered its UI agent in the compositor registry.
    pub(crate) fn ui_registered(&self, process: AppProcess) {
        self.inner.ui_registered(process);
    }

    /// forceStopPackageLocked for a reason outside a binder call of this service (PMS's PACKAGE_CHANGED without DONT_KILL_APP): the package's processes leave the table and are killed.
    pub fn force_stop_package(&self, package: &str) {
        let fx = {
            let mut st = self.inner.state();
            self.inner.force_stop_package_locked(&mut st, package)
        };
        self.inner.deliver(fx);
    }

    /// `task`'s configuration changed (registry SET_BOUNDS, or a display change): see [`Inner::task_changed`].
    pub(crate) fn task_changed(&self, task: TaskId) {
        self.inner.task_changed(task);
    }

    /// The Task TASK_INFO answers to the window the process `pid` opens at its start ([`Tasks::starting_window_task`]); every other hosted Task reaches the process by OPEN_TASK.
    pub(crate) fn task_of_process(&self, pid: i32) -> Option<TaskId> {
        self.inner.tasks.starting_window_task(pid)
    }

    /// A start chose a Task to show (activity_task::Started.open), after the machine lock: a new Task counts for its owner's uid as a launch Task does (open_tasks, uid state). The window: OPEN_TASK
    /// to the host process after the state lock is dropped (the same call for a reused Task: its window, to front).
    pub(crate) fn task_opened(&self, open: TaskOpen) {
        if let Some(uid) = self.inner.tasks.owner(open.task).filter(|_| open.new) {
            let now = self.inner.now_ms();
            let mut st = self.inner.state();
            self.inner.task_added_locked(&mut st, open.task, uid, now);
        }
        log(format_args!(
            "task {} {} (opener {}) at={}",
            open.task.raw(),
            if open.new { "opened" } else { "to front" },
            open.opener.map_or(0, TaskId::raw),
            atl_diag::wall_stamp()
        ));
        self.inner.send_open_task(open.task, open.opener);
    }

    /// A start's record runs in the attached process `pid`, which is not its Task's host (activity_task::Started::viewer): its toplevel for the Task, see [`Inner::show_viewer`].
    pub(crate) fn viewer_started(&self, task: TaskId, pid: i32) {
        self.inner.show_viewer(task, pid);
    }

    /// The host of `task` answered the handle request (registry TASK_HANDLE): see [`Inner::task_handle`].
    pub(crate) fn task_handle(&self, task: TaskId, handle: Option<&str>) {
        self.inner.task_handle(task, handle);
    }

    /// A record of the app `uid` is in `task` (any process).
    pub(crate) fn has_record(&self, task: TaskId, uid: u32) -> bool {
        self.inner.atm.has_record(task, uid)
    }

    /// A record of the app `uid` is in some Task.
    pub(crate) fn has_record_any(&self, uid: u32) -> bool {
        self.inner.atm.has_record_any(uid)
    }

    /// A start's record waits for a process that is not attached (activity_task::Started::waiting): see [`Inner::bind_waiting_start`].
    pub(crate) fn bind_waiting_start(&self, waiting: WaitingStart) {
        self.inner.bind_waiting_start(waiting);
    }

    /// The host process of `task`: the one whose window shows it. None when none lives.
    pub(crate) fn process_of_task(&self, task: TaskId) -> Option<AppProcess> {
        self.inner.process_of_task(task)
    }

    /// See ActivityTasks::hold_launch.
    pub(crate) fn hold_launch(&self, pid: i32, task: TaskId) {
        self.inner.atm.hold_launch(pid, task);
    }

    /// See ActivityTasks::release_launch.
    pub(crate) fn release_launch(&self, task: TaskId) {
        self.inner.atm.release_launch(task);
    }

    /// ActivityTaskSupervisor.removeTask(killProcess=true), the desktop window's close (registry REMOVE_TASK): every activity of `task` finishes; its processes end once the shown top
    /// reported its destroy, at most [`KILL_TASK_PROCESSES_TIMEOUT`] later, or at once when the top was not shown. cleanUpServices is not separate: the kill ends the process's services
    /// (Q-B1: a foreground service does not keep it, M29).
    pub(crate) fn remove_task(&self, task: TaskId) {
        if !self.inner.atm.remove_task(task) {
            self.inner.kill_task_processes(task);
            return;
        }
        // AOSP posts the timeout only for a Task not armed yet (ActivityTaskSupervisor :1865-1869, !mKillProcessesOnDestroyed): a repeat removeTask keeps the first deadline
        let newly_armed = self
            .inner
            .kill_armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task);
        if newly_armed {
            let timer = Timer::KillTask(task);
            self.inner.handler.post(
                timer.clone(),
                timer,
                std::time::Instant::now() + KILL_TASK_PROCESSES_TIMEOUT,
            );
        }
    }
}

/// ApplicationInfo.FLAG_SYSTEM | FLAG_PERSISTENT (ApplicationInfo.java:189, :213; ActivityManagerService.PERSISTENT_MASK): the processes the empty rule never ends, and the callers' persistent check.
const PERSISTENT_MASK: i32 = crate::packages::FLAG_SYSTEM | crate::packages::FLAG_PERSISTENT;

/// The package's main process is persistent (ApplicationInfo carries PERSISTENT_MASK). install.rs clears FLAG_PERSISTENT on a non-system package, so only system packages qualify.
fn is_persistent(p: &PackageRecord) -> bool {
    p.app().flags & PERSISTENT_MASK == PERSISTENT_MASK
}

impl Inner {
    /// activityDestroyed of `token`: false when no destroying record has it. The last record of a Task gone closes the Task's window; after a removeTask it also ends the Task's processes (the
    /// wait ends early, as killTaskProcessesOnDestroyedIfNeeded). A process left with no activity record anywhere ends, whichever Task it was in: M29, ATL's stand-in for the low-memory killer
    /// ending a cached process, keyed per process (a callee process of another package shows no Task and is ended by this alone).
    fn activity_destroyed(&self, token: &SpIBinder) -> bool {
        let Some(d) = self.atm.destroyed(token) else {
            return false;
        };
        if d.task_empty {
            let armed = self
                .kill_armed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&d.task);
            if armed {
                self.kill_task_processes(d.task);
            } else {
                self.close_empty_task(d.task, d.idle.then_some(d.pid));
            }
        }
        if !d.task_empty && d.pid_left && !d.idle && self.tasks.remove_viewer(d.task, d.pid) {
            // the callee's last record of the Task is gone and its process lives on: its child window closes
            self.send_close_task(d.task, self.agent_of(d.pid));
        }
        if d.idle {
            self.end_idle_process(d.pid);
        } else if !d.task_empty {
            self.touch_all();
        }
        true
    }

    /// CLOSE_TASK to every process that shows `task` as a child toplevel, except `ending` (its death closes its window); they show it no more. Call with no lock held, before the Task leaves `Tasks`.
    fn close_viewers(&self, task: TaskId, ending: Option<i32>) {
        for pid in self.tasks.viewers(task) {
            self.tasks.remove_viewer(task, pid);
            if Some(pid) != ending {
                self.send_close_task(task, self.agent_of(pid));
            }
        }
    }

    /// The Task whose last record was destroyed goes with its window: out of `Tasks` and closed by CLOSE_TASK, unless the process that shows it is the one `ending` (its death closes the window).
    fn close_empty_task(&self, task: TaskId, ending: Option<i32>) {
        self.task_gone(task);
        self.close_viewers(task, ending);
        let host = self.process_of_task(task).map(|p| p.pid);
        if host.is_some() && host == ending {
            return;
        }
        let agent = self.task_agent(task);
        self.tasks.remove(task);
        self.send_close_task(task, agent);
    }

    /// M29 for the process `pid`: its last activity is destroyed, so it ends (a process already ending for another reason is left to it).
    fn end_idle_process(&self, pid: i32) {
        let fx = {
            let mut st = self.state();
            let Some(name) = st
                .processes
                .iter()
                .find(|r| r.pid == pid && r.kill_reason.is_none())
                .map(|r| r.process_name.clone())
            else {
                return;
            };
            log(format_args!(
                "process {name} (pid {pid}) has no activity left: ending it at={}",
                atl_diag::wall_stamp()
            ));
            self.retire_locked(&mut st, pid, KillReason::WindowClosed)
        };
        self.deliver(fx);
    }

    /// The one place a process record is killed (ProcessRecord.killLocked): from here it is no target for an activity, service, provider or receiver, so its services, deliveries and
    /// providers end now; its activities and Tasks wait for its death (app_died). One that never attached reports no death (noteAppKill records only a linked one): it leaves at once.
    fn retire_locked(&self, st: &mut State, pid: i32, reason: KillReason) -> Effects {
        let Some(i) = st
            .processes
            .iter()
            .position(|r| r.pid == pid && r.kill_reason.is_none())
        else {
            return Effects::default();
        };
        let mut fx = Effects {
            pids: vec![pid],
            ..Effects::default()
        };
        if st.processes[i].attach.is_none() {
            let rec = st.processes.remove(i);
            fx.lost = self.end_unattached_locked(st, &rec);
            return fx;
        }
        let r = &mut st.processes[i];
        r.kill_reason = Some(reason);
        let (package, name, uid) = (r.package.clone(), r.process_name.clone(), r.uid);
        self.atm.detached(pid);
        let allow_restart = match reason {
            KillReason::WindowClosed => !self.window_close_stops_services,
            KillReason::Bad { try_again } => try_again,
            KillReason::EmptyHeadless => true,
        };
        self.services_died(st, pid, &package, allow_restart);
        fx.lost = Self::remove_providers_of_process(st, &package, &name, |_| true);
        self.broadcasts_died_locked(st, pid, &ProcKey { name, uid });
        fx
    }

    /// An unattached process's end, its record already out of the table: the start it may still wait to make is dropped and every side is told. The waiters of its providers, to tell after the lock.
    fn end_unattached_locked(&self, st: &mut State, rec: &ProcessRecord) -> Vec<LostWaiter> {
        st.deferred.remove(&rec.start_seq);
        let lost = self.unattached_ended_locked(st, rec);
        self.services_died(st, rec.pid, &rec.package, false);
        self.hosted_gone_locked(st, rec.pid, &[]);
        self.uid_gone_locked(st, rec.uid);
        self.touch_all_locked(st);
        lost
    }

    /// The killed predecessor of (name, uid) is gone: the start that waited for it is made now (ProcessList.handlePredecessorProcDied).
    fn start_successor_locked(&self, st: &mut State, name: &str, uid: u32) -> Vec<LostWaiter> {
        let same = |r: &ProcessRecord| r.process_name == name && r.uid == uid;
        if st
            .processes
            .iter()
            .any(|r| same(r) && r.kill_reason.is_some())
        {
            return Vec::new();
        }
        let Some(i) = st
            .processes
            .iter()
            .position(|r| same(r) && st.deferred.contains_key(&r.start_seq))
        else {
            return Vec::new();
        };
        let start_seq = st.processes[i].start_seq;
        let request = st.deferred.remove(&start_seq).expect("found by its key");
        self.handler.remove(&Timer::PredecessorKill(start_seq));
        match self.control.start(&request) {
            Ok(pid) => {
                let now = self.now_ms();
                let r = &mut st.processes[i];
                let old = std::mem::replace(&mut r.pid, pid);
                r.started = now;
                self.tasks.rehost(old, pid);
                self.atm.rebind(old, pid);
                self.arm(
                    Timer::ProcessStart(start_seq),
                    now + self.hw.scale(PROC_START_TIMEOUT_BASE_MS),
                );
                self.touch_all_locked(st);
                Vec::new()
            }
            Err(e) => {
                let rec = st.processes.remove(i);
                log(format_args!("start of process {name} failed: {e}"));
                self.end_unattached_locked(st, &rec)
            }
        }
    }

    /// PROC_KILL_TIMEOUT (handleProcessStartOrKillTimeoutLocked, isKillTimeout): the predecessor refuses to die, so the waiting start is cancelled.
    fn predecessor_timed_out(&self, start_seq: i64) {
        let mut st = self.state();
        if !st.deferred.contains_key(&start_seq) {
            return;
        }
        let Some(i) = st.processes.iter().position(|r| r.start_seq == start_seq) else {
            return;
        };
        let rec = st.processes.remove(i);
        log(format_args!(
            "process {}: the killed process before it refused to die, start cancelled at={}",
            rec.process_name,
            atl_diag::wall_stamp()
        ));
        atl_diag::refused(AM, "start cancelled: the killed predecessor did not die");
        let lost = self.end_unattached_locked(&mut st, &rec);
        drop(st);
        self.deliver(Effects {
            lost,
            ..Effects::default()
        });
    }

    /// The timer of a removeTask: the processes end now unless the destroy came first (KILL_TASK_PROCESSES_TIMEOUT_MSG).
    fn kill_task_processes_on_timeout(&self, task: TaskId) {
        let armed = self
            .kill_armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&task);
        if armed {
            log(format_args!(
                "remove task {}: no destroy within {KILL_TASK_PROCESSES_TIMEOUT:?} at={}",
                task.raw(),
                atl_diag::wall_stamp()
            ));
            self.kill_task_processes(task);
        }
    }

    /// ActivityTaskSupervisor.killTaskProcessesIfPossible: the processes of the Task's package and uid end, unless one of them holds an activity in another Task (then none ends).
    /// A foreground service does not keep them (D1 = M29: the process ends with its last window; the FGS notification's Stop action is notifications N6, not on main). Killed after the state lock is released.
    fn kill_task_processes(&self, task: TaskId) {
        self.kill_armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task);
        self.handler.remove(&Timer::KillTask(task));
        self.task_gone(task);
        let (Some(package), Some(uid)) = (self.tasks.package(task), self.tasks.owner(task)) else {
            return;
        };
        // before the state lock (task_agent takes it) and before `Tasks::remove` (it reads the host); called only in the kept branch, after the lock
        let agent = self.task_agent(task);
        // the processes that show the Task for another process (W1) end with it, as the Task's own package's do
        let viewers = self.tasks.viewers(task);
        let in_task =
            |r: &ProcessRecord| (r.uid == uid && r.package == package) || viewers.contains(&r.pid);
        let fx = {
            let mut st = self.state();
            let held = st
                .processes
                .iter()
                .filter(|r| in_task(r))
                .any(|r| r.attach.bound().is_some() && self.atm.holds_other_task(task, r.pid));
            if held {
                log(format_args!(
                    "task {} removed: a process of {package} holds another Task, kept",
                    task.raw()
                ));
                // the Task is gone and its process lives on (AOSP: the Task leaves when its last activity does, only removeTask kills); its window closes by CLOSE_TASK
                drop(st);
                self.close_viewers(task, None);
                self.tasks.remove(task);
                self.send_close_task(task, agent);
                return;
            }
            let pids: Vec<i32> = st
                .processes
                .iter()
                .filter(|r| in_task(r) && r.kill_reason.is_none())
                .map(|r| r.pid)
                .collect();
            // ahead of the retiring: its own lines (scheduled restarts) follow the kill they come from
            log(format_args!(
                "task {} removed: killing {package} pids {pids:?} at={}",
                task.raw(),
                atl_diag::wall_stamp()
            ));
            let mut fx = Effects::default();
            for &pid in &pids {
                let one = self.retire_locked(&mut st, pid, KillReason::WindowClosed);
                fx.pids.extend(one.pids);
                fx.lost.extend(one.lost);
            }
            fx
        };
        self.deliver(fx);
    }
    /// WindowProcessController.dispatchConfiguration:1743-1771 to each attached process of `pids`: its configuration now ([`process_configuration`]) as a ConfigurationChangeItem. Returns the processes told.
    fn dispatch_process_configuration(&self, pids: &[i32]) -> usize {
        let threads: Vec<_> = {
            let st = self.state();
            pids.iter()
                .filter_map(|pid| {
                    let p = st.processes.iter().find(|p| p.pid == *pid)?;
                    Some((*pid, p.attach.bound()?.thread.clone()))
                })
                .collect()
        };
        let mut told = 0;
        for (pid, thread) in threads {
            let transaction = ClientTransaction {
                items: vec![Some(configuration_change_item(process_configuration(
                    &self.tasks,
                    pid,
                )))],
            };
            match thread.r#scheduleTransaction(Some(&transaction)) {
                Ok(()) => told += 1,
                Err(e) => log(format_args!(
                    "scheduleTransaction (process configuration): {e}"
                )),
            }
        }
        told
    }

    /// ActivityRecord.ensureActivityConfiguration for each activity of `task`, at the Task's size now. Reported is recorded before the send, as AOSP's mLastReportedConfiguration.
    /// Each activity is a record of the lifecycle machine (activity_task Owner): one started by startActivity gets the change as the launcher one does; the steps after a relaunch come from its phase.
    /// First the processes that follow `task` get their new configuration: the activity's configuration change reaches its process's listener before the activity's own item (AOSP queues both).
    fn task_resized(&self, task: TaskId) {
        let Some(size) = self.tasks.size(task) else {
            return;
        };
        let told = self.dispatch_process_configuration(&self.tasks.processes_following(task));
        if told > 0 {
            log(format_args!(
                "process configuration of task {} sent to {told} process(es)",
                task.raw()
            ));
        }
        let display = self.tasks.display();
        let over = sent_task_override(&self.tasks, &display, task, size);
        let new = Config::from(&configuration_of_task(&self.tasks, &display, task, size));
        let task_rect = || Rect {
            left: 0,
            top: 0,
            right: size.width,
            bottom: size.height,
        };
        let window_info = || {
            Some(ActivityWindowInfo {
                is_embedded: false,
                task_bounds: task_rect(),
                task_fragment_bounds: task_rect(),
            })
        };
        let mut sends = Vec::new();
        {
            for (token, entry) in self.atm.config_records(task) {
                let mut relaunching = entry.relaunching;
                let buckets = self.buckets.get(&token);
                let items = match config_diff::delivery(
                    &entry.reported,
                    &new,
                    buckets.as_ref(),
                    entry.declared,
                    entry.relaunching,
                ) {
                    Delivery::Nothing => continue,
                    Delivery::Wait => {
                        atl_diag::answered(AM, "configuration change waits for the relaunch");
                        continue;
                    }
                    Delivery::Send => {
                        atl_diag::answered(
                            AM,
                            "configuration change sent (ActivityConfigurationChangeItem)",
                        );
                        vec![Some(ClientTransactionItem::ActivityConfigurationChange(
                            Box::new(ActivityConfigurationChangeItem {
                                activity_token: Some(token.clone()),
                                configuration: Some(over.clone()),
                                activity_window_info: window_info(),
                            }),
                        ))]
                    }
                    Delivery::Relaunch {
                        changes,
                        preserve_window,
                    } => {
                        atl_diag::answered(
                            AM,
                            "configuration change relaunch (ActivityRelaunchItem)",
                        );
                        relaunching = true;
                        // the lifecycle items after the relaunch come from the machine: Resume only for a resumed activity
                        let mut items = vec![Some(ClientTransactionItem::ActivityRelaunch(
                            Box::new(ActivityRelaunchItem {
                                activity_token: Some(token.clone()),
                                config: Some(MergedConfiguration {
                                    // ActivityRecord.getProcessGlobalConfiguration:8617: the process's
                                    global: process_configuration(&self.tasks, entry.pid),
                                    override_config: over.clone(),
                                    merged: configuration_of_task(
                                        &self.tasks,
                                        &display,
                                        task,
                                        size,
                                    ),
                                }),
                                activity_window_info: window_info(),
                                config_changes: changes as i32,
                                preserve_window,
                            }),
                        ))];
                        items.extend(self.atm.relaunch_items(&token));
                        items
                    }
                };
                self.atm.update_owner(&token, |o| {
                    o.reported = new.clone();
                    o.relaunching = relaunching;
                });
                // a record still waiting for its process has no thread: its launch carries the configuration then
                if let Some(thread) = entry.thread.clone() {
                    sends.push((thread, ClientTransaction { items }));
                }
            }
        }
        for (thread, transaction) in sends {
            if let Err(e) = thread.r#scheduleTransaction(Some(&transaction)) {
                log(format_args!(
                    "scheduleTransaction (configuration change): {e}"
                ));
            }
        }
    }

    /// ActivityRecord.finishRelaunching: the relaunch of `token` ended, so what its Task's size did meanwhile is delivered now, and its windows, held back meanwhile, get the size unless another relaunch began.
    fn relaunch_finished(&self, token: &SpIBinder) {
        self.atm.update_owner(token, |o| o.relaunching = false);
        let Some(task) = self.tasks.task_of_token(Some(token)) else {
            return;
        };
        self.task_resized(task);
        if !self.task_relaunching(task) {
            crate::window::notify_resized(&self.tasks, task);
        }
    }

    fn task_relaunching(&self, task: TaskId) -> bool {
        self.atm.task_relaunching(task)
    }

    /// The display changed (a monitor report, or a launch's turn after the lock): every app's composer takes the display first ([`Inner::push_display`]), then the display event to the
    /// registered callbacks, then for a configuration change every attached process's configuration and each listed Task's ([`Inner::task_changed`]). AOSP's order: the SurfaceFlinger mode
    /// changes first (LocalDisplayAdapter -> SurfaceControl), then DisplayManagerService delivers the event, then the global configuration, then each activity.
    /// Takes the state lock: never called with it held.
    fn display_changed(&self, change: DisplayChange) {
        if change != DisplayChange::Unchanged {
            self.push_display();
        }
        match change {
            DisplayChange::Unchanged => {}
            DisplayChange::Refresh => {
                // a display event only: the apps' display listeners hear it, no Configuration changes
                let callbacks = self.display_callbacks.display_changed();
                log(format_args!(
                    "display change told {callbacks} display callbacks, 0 processes"
                ));
            }
            DisplayChange::Config(tasks) => {
                let callbacks = self.display_callbacks.display_changed();
                let processes = self.global_configuration_changed();
                log(format_args!(
                    "display change told {callbacks} display callbacks, {processes} processes"
                ));
                for task in tasks {
                    self.task_changed(task);
                }
            }
        }
    }

    /// The night state changed ([`Tasks::set_night`] listed `tasks`): the global configuration to every attached process, then each Task's activities ([`Inner::task_resized`]: the new configuration against the one each reported).
    /// No display event and no window resize: nothing about the display changed. Takes the state lock: never called with it held.
    fn night_changed(&self, night: Night, tasks: Vec<TaskId>) {
        let processes = self.global_configuration_changed();
        log(format_args!(
            "night change to {night:?} told {processes} processes, {} tasks",
            tasks.len()
        ));
        for task in tasks {
            self.task_resized(task);
        }
    }

    /// The display now to every registered app's composer (UI agent DISPLAY, synchronous), before any app hears of the change: an app's SurfaceFlinger answers the new mode from its first
    /// callback on (a process that did not report the monitor, and tilt's rotation, have no other route). Logged as `display <d> pushed to <n> composers[, <f> failed]`.
    fn push_display(&self) {
        let display = self.tasks.display().to_arg();
        let (told, failed) = self.agents.push_display(&display);
        let failed = if failed == 0 {
            String::new()
        } else {
            format!(", {failed} failed")
        };
        log(format_args!(
            "display {display} pushed to {told} composers{failed}"
        ));
    }

    /// A display change that turns the display (a fixed-orientation request): [`Inner::display_changed`], then each turned Task's window takes the turned size ([`Inner::turn_window`]).
    fn display_turned(&self, change: DisplayChange, why: &str) {
        let tasks = match &change {
            DisplayChange::Config(tasks) => tasks.clone(),
            DisplayChange::Unchanged | DisplayChange::Refresh => Vec::new(),
        };
        self.display_changed(change);
        for task in tasks {
            self.turn_window(task, why);
        }
    }

    /// ProcessList.setAllHttpProxy: every attached process asks ConnectivityManager again and sets its `http.proxyHost` ... properties.
    fn update_http_proxy(&self) {
        let threads: Vec<_> = self
            .state()
            .processes
            .iter()
            .filter_map(|p| Some(p.attach.bound()?.thread.clone()))
            .collect();
        for thread in threads {
            if let Err(e) = thread.r#updateHttpProxy() {
                log(format_args!("updateHttpProxy: {e}"));
            }
        }
    }

    /// The processes' global configuration after the display changed (ActivityTaskManagerService.updateGlobalConfigurationLocked:4807-4813): each attached process gets it again. Returns the processes told.
    fn global_configuration_changed(&self) -> usize {
        let pids: Vec<i32> = self
            .state()
            .processes
            .iter()
            .filter(|p| p.attach.is_bound())
            .map(|p| p.pid)
            .collect();
        self.dispatch_process_configuration(&pids)
    }

    /// `task`'s configuration changed (its size or the display): its activities get the change (task_resized), then its windows `resized`, unless a relaunch holds them.
    fn task_changed(&self, task: TaskId) {
        self.task_resized(task);
        if self.task_relaunching(task) {
            log(format_args!(
                "resize of task {} held for the relaunch",
                task.raw()
            ));
            return;
        }
        let windows = crate::window::notify_resized(&self.tasks, task);
        log(format_args!(
            "resized {windows} windows of task {}",
            task.raw()
        ));
    }

    /// The Task's window takes the Task's size after a turn: a RESIZE to its UI agent (the desktop toplevel takes the turned shape). Logged as `turned task=<id> <w>x<h> (<why>)`;
    /// no size or no agent (headless): counted, nothing else.
    fn turn_window(&self, task: TaskId, why: &str) {
        let Some(size) = self.tasks.size(task) else {
            return;
        };
        log(format_args!(
            "turned task={} {}x{} ({why})",
            task.raw(),
            size.width,
            size.height
        ));
        let Some(agent) = self.task_agent(task) else {
            atl_diag::answered(AM, "turn window: no UI agent");
            return;
        };
        atl_diag::answered(AM, "turn window (window resize asked)");
        if let Err(e) = agent.resize(task.raw(), size.width, size.height) {
            log(format_args!("turn window: resize: {e:?}"));
        }
    }

    /// OPEN_TASK of `task` (opened by `opener`) to its host process's UI agent; call with no lock held. No agent yet: nothing, [`Inner::ui_registered`] sends it at REGISTER.
    fn send_open_task(&self, task: TaskId, opener: Option<TaskId>) {
        let Some(agent) = self.task_agent(task) else {
            log(format_args!(
                "task {}: no UI agent yet, opened at register",
                task.raw()
            ));
            return;
        };
        let (Some((size, dpi)), Some(package)) =
            (self.tasks.size_and_dpi(task), self.tasks.package(task))
        else {
            return;
        };
        let opener = opener.map_or(0, TaskId::raw);
        if let Err(e) = agent.open_task(
            task.raw(),
            opener,
            size.width,
            size.height,
            dpi,
            &package,
            None,
        ) {
            log(format_args!("task {}: open task: {e:?}", task.raw()));
        }
    }

    /// The UI agent of the process `pid`; None when it has none (not registered yet, or gone).
    fn agent_of(&self, pid: i32) -> Option<Strong<dyn IUiAgent>> {
        let process = self
            .state()
            .processes
            .iter()
            .find(|r| r.pid == pid)
            .map(|r| AppProcess {
                uid: r.uid,
                pid: r.pid,
            })?;
        self.agents
            .agent(process)
            .and_then(|b| b.into_interface::<dyn IUiAgent>().ok())
    }

    /// The process `pid` runs a record of `task`, which another process hosts: it shows the Task as a child toplevel of the host's window (W1). Its OPEN_TASK needs the host window's handle:
    /// asked of the host once per Task (EXPORT_TASK, answered by TASK_HANDLE), sent when known. A viewer with no UI agent yet is opened at its REGISTER ([`Inner::ui_registered`]).
    /// Call with no lock held.
    fn show_viewer(&self, task: TaskId, pid: i32) {
        let Some(agent) = self.agent_of(pid) else {
            log(format_args!(
                "task {}: viewer {pid} has no UI agent yet, opened at register",
                task.raw()
            ));
            return;
        };
        match self.tasks.handle(task) {
            Some(WindowHandle::Known(parent)) => {
                self.open_for_viewer(task, pid, &agent, parent.as_deref())
            }
            Some(WindowHandle::Asked) => {}
            None => {
                if !self.tasks.ask_handle(task) {
                    return;
                }
                let asked = self
                    .task_agent(task)
                    .is_some_and(|host| host.export_task(task.raw()).is_ok());
                if !asked {
                    // the host has no window (not UI mode, not registered) or is gone: the viewer's window is its own
                    log(format_args!(
                        "task {}: host cannot export its window",
                        task.raw()
                    ));
                    self.task_handle(task, None);
                }
            }
        }
    }

    /// OPEN_TASK of `task` to the viewer `pid`'s `agent` with `parent` (None: an unparented window, counted); once per viewer.
    fn open_for_viewer(
        &self,
        task: TaskId,
        pid: i32,
        agent: &Strong<dyn IUiAgent>,
        parent: Option<&str>,
    ) {
        if !self.tasks.mark_opened(task, pid) {
            return;
        }
        let (Some((size, dpi)), Some(package)) =
            (self.tasks.size_and_dpi(task), self.tasks.package(task))
        else {
            return;
        };
        if parent.is_none() {
            atl_diag::count("xpkg-window", "open-task", Some("unparented"));
        }
        log(format_args!(
            "task {}: child window in pid {pid}, parent {}",
            task.raw(),
            if parent.is_some() {
                "exported"
            } else {
                "none (unparented)"
            }
        ));
        if let Err(e) = agent.open_task(
            task.raw(),
            0,
            size.width,
            size.height,
            dpi,
            &package,
            parent,
        ) {
            log(format_args!(
                "task {}: open task (viewer): {e:?}",
                task.raw()
            ));
        }
    }

    /// The host answered (TASK_HANDLE): every viewer waiting for the handle opens now.
    fn task_handle(&self, task: TaskId, handle: Option<&str>) {
        if !self.tasks.set_handle(task, handle.map(str::to_owned)) {
            return;
        }
        for pid in self.tasks.viewers(task) {
            if let Some(agent) = self.agent_of(pid) {
                self.open_for_viewer(task, pid, &agent, handle);
            }
        }
    }

    /// CLOSE_TASK of `task`, which left while its process lives on, to `agent` (resolved before the Task was removed); call with no lock held.
    fn send_close_task(&self, task: TaskId, agent: Option<Strong<dyn IUiAgent>>) {
        if !self.close_task {
            log(format_args!(
                "task {}: CLOSE_TASK withheld (--no-close-task)",
                task.raw()
            ));
            return;
        }
        let Some(agent) = agent else {
            return;
        };
        if let Err(e) = agent.close_task(task.raw()) {
            log(format_args!("task {}: close task: {e:?}", task.raw()));
        }
    }

    /// The UI agent of the process `task`'s window is in ([`Inner::process_of_task`]); None when no process has the Task or no agent is registered.
    fn task_agent(&self, task: TaskId) -> Option<Strong<dyn IUiAgent>> {
        let process = self.process_of_task(task)?;
        self.agents
            .agent(process)
            .and_then(|b| b.into_interface::<dyn IUiAgent>().ok())
    }

    /// The process whose window shows `task` (Tasks::host). None when none lives.
    fn process_of_task(&self, task: TaskId) -> Option<AppProcess> {
        let host = self.tasks.host(task)?;
        self.state()
            .processes
            .iter()
            .find(|r| r.pid == host)
            .map(|r| AppProcess {
                uid: r.uid,
                pid: r.pid,
            })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Elapsed ms on the uid state's clock (origin = Inner construction): uid_state's deadlines are in these units. The services' clock is the same one (services_now).
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// now_ms as service_records.rs times (i64; only differences and order are read).
    fn services_now(&self) -> i64 {
        i64::try_from(self.now_ms()).unwrap_or(i64::MAX)
    }

    /// Replaces the pending message of `timer` with one due at `at_ms` (now_ms units).
    fn arm(&self, timer: Timer, at_ms: u64) {
        self.handler.remove(&timer);
        self.handler.post(
            timer.clone(),
            timer,
            self.origin + std::time::Duration::from_millis(at_ms),
        );
    }

    /// Arms the uid's settle sweep at the deadline uid_state returned, when it started one.
    fn arm_settle(&self, uid: u32, at: Option<u64>) {
        if let Some(at) = at {
            self.arm(Timer::UidSettle(uid), at);
        }
    }

    /// Every process's headless grace restarts now, with its timer re-armed. Conservative: a holding's release is not traced to its process, so every process is touched (a later end, never an earlier one).
    fn touch_all_locked(&self, st: &mut State) {
        let now = self.now_ms();
        for r in st.processes.iter_mut() {
            r.touched = now;
            self.arm(Timer::EmptyProcess(r.start_seq), now + self.empty_grace_ms);
        }
        self.use_changed();
    }

    /// Something that may be in use changed, under any lock: the report follows on the handler thread.
    fn use_changed(&self) {
        self.arm(Timer::Use, self.now_ms());
    }

    /// What is in use, named for `atl status`: an activity record in any Task, a foreground service, an install, an instrumentation run. Started and bound services, receivers and jobs are not:
    /// Google services hold some almost always, and ending is a reboot to them.
    fn holder_locked(&self, st: &State) -> Option<String> {
        if let Some(package) = self.atm.window_package() {
            return Some(format!("window of {package}"));
        }
        if let Some((package, class)) = st.services.foreground_holder() {
            return Some(format!("foreground service {package}/{class}"));
        }
        if let Some(package) = st.frozen.keys().next() {
            return Some(format!("installing {package}"));
        }
        if st.commits > 0 {
            return Some("installing a package".to_owned());
        }
        st.processes
            .iter()
            .find(|r| r.instr.is_some())
            .map(|r| format!("instrumentation of {}", r.package))
    }

    /// Tells the host what is in use, when the answer changed. The answer is computed inside `use_report`, so reports leave in the order of what they saw: a late "nothing" cannot follow a newer use.
    /// `boot_over`: the first report ([`ActivityManager::open_use_report`]). Never called with the state or the machine lock held.
    fn report_use(&self, boot_over: bool) {
        let mut sent = self.use_report.lock().unwrap_or_else(|e| e.into_inner());
        if sent.is_none() && !boot_over {
            return;
        }
        let holder = self.holder_locked(&self.state());
        if sent.as_ref() == Some(&holder) {
            return;
        }
        if let Err(e) = self.control.in_use(holder.as_deref()) {
            log(format_args!("reporting what is in use: {e}"));
        }
        *sent = Some(holder);
    }

    /// Tells the host the group of each process whose group changed (OomAdjuster applyOomAdjLSP's `setProcessGroup`), after the change signal [`Inner::use_changed`]. On the handler thread only, so a later state is never overtaken.
    /// Default: an activity on screen or about to be (a start's record waits in its Task before the process attaches), a foreground service, instrumentation. Background: everything else, a process bound by the front app included.
    fn apply_process_groups(&self) {
        let changed: Vec<(i32, ProcessGroup)> = {
            let mut st = self.state();
            let groups: Vec<ProcessGroup> = st
                .processes
                .iter()
                .map(|r| {
                    let mut holdings = self.holdings_locked(&st, r);
                    // not gated on the attach, as the observable state is: a start for an activity counts from the start
                    holdings.activity = self.atm.activity_state(r.pid);
                    let front = holdings.instrumented
                        || uid_state::process_state(&holdings) <= ProcessState::ForegroundService;
                    if front {
                        ProcessGroup::Default
                    } else {
                        ProcessGroup::Background
                    }
                })
                .collect();
            st.processes
                .iter_mut()
                .zip(groups)
                .filter_map(|(r, group)| {
                    (r.pid >= 0 && r.group.replace(group) != Some(group)).then_some((r.pid, group))
                })
                .collect()
        };
        for (pid, group) in changed {
            if let Err(e) = self.control.set_process_group(pid, group) {
                log(format_args!("process {pid}: group {group:?}: {e}"));
            }
        }
    }

    fn touch_all(&self) {
        let mut st = self.state();
        self.touch_all_locked(&mut st);
    }

    /// A Task left: its uid loses its active reason, once (kill_task_processes and a death can both see the same Task).
    fn task_gone_locked(&self, st: &mut State, task: TaskId) {
        if let Some(uid) = st.open_tasks.remove(&task) {
            let at = st.uids.on_task_removed(uid, self.now_ms());
            self.arm_settle(uid, at);
            self.uid_gone_locked(st, uid);
        }
    }

    /// The process `pid` ended: every Task it showed goes with its window ([`Self::task_gone_locked`], then out of `Tasks`, so toasts and captures never pick a dead one).
    fn hosted_gone_locked(&self, st: &mut State, pid: i32, kept: &[TaskId]) {
        // a viewer's death closes its child windows; a host's death leaves its viewers' windows to the desktop (xdg-foreign unparents them)
        self.tasks.drop_viewer(pid);
        for task in self.tasks.hosted_by(pid) {
            // a Task holding a record that survives the death stays, hostless: the process started for the record becomes its host
            if kept.contains(&task) {
                self.tasks.unhost(task);
            } else {
                self.task_gone_locked(st, task);
                self.tasks.remove(task);
            }
        }
    }

    /// Clears `uid`'s foreground settle once no attached process of `uid` remains (AppOpsUidStateTrackerImpl.updateUidProcState :242-243, commitUidPendingState :402-405).
    fn uid_gone_locked(&self, st: &mut State, uid: u32) {
        if !st
            .processes
            .iter()
            .any(|r| r.uid == uid && r.attach.is_bound())
        {
            st.uids.on_uid_gone(uid);
        }
    }

    fn task_gone(&self, task: TaskId) {
        let mut st = self.state();
        self.task_gone_locked(&mut st, task);
    }

    /// The delayed-message thread's dispatch, with no lock held: each timer's own action.
    fn on_timer(&self, timer: Timer) {
        match timer {
            Timer::KillTask(task) => self.kill_task_processes_on_timeout(task),
            Timer::UidSettle(uid) => self.settle_uid(uid),
            Timer::ProviderRelease {
                connection, stable, ..
            } => {
                let mut st = self.state();
                if st.provider_connections.finish(connection, stable) {
                    self.touch_all_locked(&mut st);
                }
            }
            Timer::EmptyProcess(seq) => self.end_headless(|r| r.start_seq == seq),
            Timer::Restart(component) => self.restart_service(component),
            Timer::ProcessStart(start_seq) => self.process_start_timed_out(start_seq),
            Timer::PredecessorKill(start_seq) => self.predecessor_timed_out(start_seq),
            Timer::Broadcast { pid, id, index } => self.broadcast_timeout(pid, id, index),
            Timer::ColdStart { key, token } => self.cold_start_timeout(&key, token),
            Timer::TempExpiry(uid) => self.temp_expired(uid),
            Timer::FgsStart(component) => self.foreground_timeout(component),
            Timer::FgsAnr(pid) => self.foreground_anr(pid),
            Timer::HeldLaunch(seq) => self.attach_activities(seq),
            Timer::LaunchTurn(change) => self.display_turned(change, "launch"),
            Timer::Use => {
                self.report_use(false);
                self.apply_process_groups();
            }
        }
    }

    /// A registered UI agent releases a pending process to bind. Every Task the process hosts but the one TASK_INFO answered ([`Tasks::starting_window_task`]) gets its
    /// OPEN_TASK now: a start whose OPEN_TASK found no agent yet (before REGISTER), and a Task with no starting window. If the oldest left before REGISTER, the
    /// window TASK_INFO opened is the next one's and that one is skipped: kept, since TASK_INFO answers the oldest hosted Task too.
    fn ui_registered(&self, process: AppProcess) {
        {
            let mut st = self.state();
            if let Err(e) = self.bind_locked(&mut st, process, "register") {
                log(format_args!("bind {} by=register: {e}", process));
            }
        }
        let at_start = self.tasks.starting_window_task(process.pid);
        for task in self.tasks.hosted_by(process.pid) {
            if Some(task) != at_start {
                self.send_open_task(task, None);
            }
        }
        // the Tasks it shows for another process's window (W1): a viewer started before its agent registered
        for task in self.tasks.viewed_by(process.pid) {
            self.show_viewer(task, process.pid);
        }
    }

    /// Link the app thread, publish Pending, and bind immediately if REGISTER already won the race.
    fn attach_application(
        inner: &Arc<Self>,
        pid: i32,
        uid: u32,
        thread: &Strong<dyn IApplicationThread>,
        start_seq: i64,
    ) -> binder::Result<()> {
        let program_pid = inner
            .control
            .program_pid(pid)
            .inspect_err(|e| log(format_args!("program pid of {pid}: {e}")))
            .ok();
        let mut st = inner.state();
        let Some(i) = st.processes.iter().position(|r| {
            r.attach.is_none()
                && start_seq > 0
                && r.start_seq == start_seq
                && r.uid == uid
                && r.pid == pid
        }) else {
            log(format_args!(
                "No pending application record for pid {pid} (uid {uid}, startSeq {start_seq}); dropping process"
            ));
            drop(st);
            inner.kill(&[pid]);
            return Ok(());
        };
        log(format_args!(
            "{}",
            attached_line(&st.processes[i], inner.now_ms())
        ));
        let packages = inner.packages.snapshot();
        if packages.by_name(&st.processes[i].package).is_none() {
            log(format_args!(
                "pending start {start_seq}: no package {}",
                st.processes[i].package
            ));
            return Ok(());
        }

        let weak = Arc::downgrade(inner);
        let mut death = DeathRecipient::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.app_died(pid, Some(start_seq));
            }
        });
        thread
            .as_binder()
            .link_to_death(&mut death)
            .map_err(|e| illegal_state(&format!("linkToDeath: {e:?}")))?;

        let attached = Attached {
            thread: thread.clone(),
            program_pid,
            attached_at_ms: inner.now_ms(),
            _death: death,
        };
        inner.publish_attach(&mut st, i, attached)
    }

    /// The attach step after the checks and the death link: publish Pending (process `i` of the table), and bind at once when REGISTER already won the race.
    /// Only a registered UI agent releases a pending process, and no timer does: a bind before REGISTER leaves every IWindowSession call failing "no UI agent registered" for good, however late REGISTER comes (a slow display: GTK's first frame took 37 s on QiLai).
    /// A process that dies leaves by its death link ([`Inner::app_died`]); AOSP's BIND_APPLICATION_TIMEOUT (ActivityManagerService.java:4786) is armed after bindApplication is sent and times the app's completion, not a wait before it.
    fn publish_attach(&self, st: &mut State, i: usize, attached: Attached) -> binder::Result<()> {
        let process = AppProcess {
            uid: st.processes[i].uid,
            pid: st.processes[i].pid,
        };
        st.processes[i].attach = Attach::Pending(attached);
        if self.agents.contains(process) {
            self.bind_locked(st, process, "attach")?;
        }
        Ok(())
    }

    /// The sole bindApplication path, for attach and REGISTER.
    fn bind_locked(
        &self,
        st: &mut State,
        process: AppProcess,
        reason: &str,
    ) -> binder::Result<Option<String>> {
        let Some(i) = st
            .processes
            .iter()
            .position(|r| r.uid == process.uid && r.pid == process.pid && r.attach.is_pending())
        else {
            return Ok(None);
        };
        let record = &st.processes[i];
        let attached = record
            .attach
            .attached()
            .expect("pending attach has a thread");
        let thread = attached.thread.clone();
        let attached_at_ms = attached.attached_at_ms;
        let process_name = record.process_name.clone();
        let package_name = record.package.clone();
        let disabled_compat_changes = record.disabled_compat_changes.clone();
        // the launch goes into the launch Task: the oldest the process shows
        let launch_task = record
            .launch_activity
            .then(|| self.tasks.hosted_by(record.pid).first().copied())
            .flatten();
        let instr = record.instr.as_ref().map(|instr| {
            (
                instr.class.clone(),
                instr.target_package.clone(),
                instr.arguments.clone(),
                instr.watcher.clone(),
                instr.ui_connection.clone(),
            )
        });

        let packages = self.packages.snapshot();
        let Some(p) = packages.by_name(&package_name) else {
            return Err(illegal_state("attached package vanished before bind"));
        };
        let memory_error = |e: &dyn std::fmt::Display| {
            Status::new_exception_str(
                ExceptionCode::ILLEGAL_STATE,
                Some(format!("ApplicationSharedMemory: {e}")),
            )
        };
        if st.shared_memory.is_none() {
            st.shared_memory =
                Some(ApplicationSharedMemory::create().map_err(|e| memory_error(&e))?);
        }
        let app_memory = st
            .shared_memory
            .as_ref()
            .map(|m| m.read_only.try_clone())
            .transpose()
            .map_err(|e| memory_error(&e))?
            .map(FileDescriptor::new);
        let info = match instr.as_ref() {
            Some((_, target, _, _, _)) => packages
                .by_name(target)
                .map(|t| package::application_info(t, &packages, package::STOCK_PM_FLAGS))
                .ok_or_else(|| illegal_state("instrumentation target vanished"))?,
            None => package::application_info(p, &packages, package::STOCK_PM_FLAGS),
        };
        let bind_config = self.atm.bind_configuration(process.pid, launch_task);
        let (test_name, test_arguments, test_watcher, test_ui) = match instr.as_ref() {
            Some((class, _, arguments, watcher, ui)) => (
                Some(class),
                arguments.as_ref(),
                watcher.as_ref(),
                ui.as_ref(),
            ),
            None => (None, None, None, None),
        };
        let providers = ProviderInfoList {
            list: package::process_providers(p, &packages, &process_name, package::STOCK_PM_FLAGS)
                .into_iter()
                .map(Some)
                .collect(),
        };
        thread.r#bindApplication(
            Some(&process_name),
            Some(&info),
            None,
            None,
            false,
            Some(&providers),
            test_name,
            None,
            test_arguments,
            test_watcher,
            test_ui,
            0,
            false,
            false,
            false,
            false,
            Some(&bind_config),
            Some(&CompatibilityInfo::default()),
            Some(self.common_services.get_or_init(common_services)),
            Some(&Bundle::default()),
            Some(BUILD_UNKNOWN),
            None,
            None,
            Some(&disabled_compat_changes),
            Some(&[]),
            None,
            app_memory.as_ref(),
            0,
            0,
        )?;

        st.processes[i].attach.mark_bound();
        let line = format!(
            "process {process_name} bound waited={} by={reason}",
            self.now_ms().saturating_sub(attached_at_ms)
        );
        log(format_args!("{line}"));
        Ok(Some(line))
    }

    /// The attach ActivityTaskManager makes for a bound process (realStartActivityLocked's precondition): later starts run activities in it, and the records waiting for it (the launcher's, pushed
    /// at its start, or a start's) are launched (activity_task.rs). Under the state lock: a death takes it to remove the record, so a process that died is never registered. The app was bound
    /// with its Task's configuration (bind_configuration).
    fn attach_activities(&self, start_seq: i64) {
        let st = self.state();
        let Some(rec) = st.processes.iter().find(|r| r.start_seq == start_seq) else {
            return;
        };
        let Some(thread) = rec.attach.bound().map(|a| a.thread.clone()) else {
            return;
        };
        self.atm.attached(AttachedProc {
            activity_at: None,
            pid: rec.pid,
            uid: rec.uid,
            process: rec.process_name.clone(),
            thread,
        });
    }

    /// A start pushed a record for a process that is not attached (activity_task::Started::waiting): the process of (uid, name) is found or started for it, without a Task (it shows none: a
    /// visible callee is W1), and the record is bound to it; launched once it has attached. A start that fails drops the record: its owed result is answered RESULT_CANCELED.
    pub(crate) fn bind_waiting_start(&self, w: WaitingStart) {
        let mut st = self.state();
        let bound = self.bind_waiting_start_locked(&mut st, w);
        drop(st);
        self.show_bound(bound);
    }

    fn bind_waiting_start_locked(&self, st: &mut State, w: WaitingStart) -> Bound {
        let packages = self.packages.snapshot();
        let find = |st: &State| st.usable(&w.process, w.uid).map(|r| r.pid);
        let task = self.tasks.task_of_token(Some(&w.token));
        // a start's new Task with no process yet: this one is its host, started as a launch (the control `start` path)
        let hostless = task.filter(|&t| self.tasks.host(t).is_none());
        let root = hostless.map(|task| Root::Started {
            task,
            class: w.class.clone(),
        });
        let mut running = false;
        let pid = match find(st) {
            Some(pid) => {
                running = true;
                Some(pid)
            }
            None => match packages.by_name(&w.package) {
                Some(p) => {
                    match self.start_process_locked(st, p, Some(&w.process), root.as_ref(), None) {
                        Ok(()) => find(st),
                        Err(e) => {
                            log(format_args!(
                                "start of process {} for {} failed: {e}",
                                w.process, w.package
                            ));
                            None
                        }
                    }
                }
                None => None,
            },
        };
        match pid {
            Some(pid) => {
                // a running process not attached yet (start_process_locked took the one it started): the new Task is its window
                let adopted = hostless.filter(|_| running);
                if let Some(task) = adopted {
                    self.tasks.set_host(task, pid, false, None);
                }
                // a process that is not the Task's host shows the Task as a child toplevel: registered before the record can launch (state -> machine -> tasks), so its first window is admitted
                let viewer = task.filter(|&t| self.tasks.add_viewer(t, pid));
                self.atm.bind_waiting(&w.token, pid);
                Bound {
                    adopted,
                    viewer: viewer.map(|task| (task, pid)),
                }
            }
            None => {
                atl_diag::refused(AM, "activity process start failed (result cancelled)");
                self.atm.start_failed(&w.token);
                // the new Task goes with its only record: no process will show it
                if let Some(task) = hostless {
                    self.task_gone_locked(st, task);
                    self.tasks.remove(task);
                }
                Bound::default()
            }
        }
    }

    /// The uid's settle sweep (idleUids :3996-4008): BecameIdle stops the uid's started services whose start mode is not NORMAL (stopInBackgroundLocked, active_services.rs), then
    /// ends the uid's headless processes whose grace has run.
    fn settle_uid(&self, uid: u32) {
        let now = self.now_ms();
        let mut st = self.state();
        let became_idle = st.uids.settle(uid, now) == Settle::BecameIdle;
        if became_idle {
            self.stop_in_background_locked(&mut st, uid);
        }
        drop(st);
        if became_idle {
            self.end_headless(|r| r.uid == uid);
        }
    }

    /// AMS tempAllowlistUidLocked (:15746-15765) for `uid`: the grant makes the uid active until its expiry, which is armed (a later grant's expiry replaces it).
    fn grant_temp_locked(&self, st: &mut State, uid: u32, grant: uid_state::TempGrant) {
        let now = self.now_ms();
        if let Some(at) = st
            .uids
            .on_temp_allowlist(uid, now, grant.duration_ms, grant.fgs)
        {
            atl_diag::answered(AM, "temp allowlist granted (tempAllowlistUidLocked)");
            self.arm(Timer::TempExpiry(uid), at);
        }
    }

    /// A grant's expiry fired: the uid's settle sweep is armed at the deadline `on_temp_expired` returns, when no other reason holds the uid.
    fn temp_expired(&self, uid: u32) {
        let now = self.now_ms();
        let mut st = self.state();
        atl_diag::answered(AM, "temp allowlist expired");
        if let Some(at) = st.uids.on_temp_expired(uid, now) {
            self.arm(Timer::UidSettle(uid), at);
        }
    }

    /// What holds the process (uid_state::Holdings): an activity it did not finish, a started service or BIND_AUTO_CREATE binding (service_records.rs held_by, a waiting start included), a manifest
    /// delivery in flight or waiting for it (the dispatcher's queue). A foreground service holds its process (uid_state `ends`: a process with an FGS is never empty).
    fn holdings_locked(&self, st: &State, r: &ProcessRecord) -> uid_state::Holdings {
        let held = st.services.held_by(r.pid, &r.process_name, r.uid);
        let key = ProcKey {
            name: r.process_name.clone(),
            uid: r.uid,
        };
        uid_state::Holdings {
            activity: r
                .attach
                .bound()
                .and_then(|_| self.atm.activity_state(r.pid)),
            fgs: !st.services.foreground_of_pid(r.pid).is_empty(),
            started_service: held.started,
            auto_create_binding: held.bound,
            receiver: st.dispatcher.holds(&key),
            // one a client holds, or waits for
            provider: st.providers.iter().any(|p| {
                p.package == r.package
                    && p.process == r.process_name
                    && (!p.waiters.is_empty() || st.provider_connections.held(&p.key()))
            }),
            instrumented: r.instr.is_some(),
            persistent: self.persistent_main(&r.package, &r.process_name),
        }
    }

    /// The main process of a persistent package: its hold (never ended by the empty rule) and its restart. Other processes of the package hold nothing for it: the main-process rule
    /// of broadcast.rs isCallerSystem (ProcessList.java:3447-3454), kept in one place.
    fn persistent_main(&self, package: &str, process: &str) -> bool {
        self.packages
            .snapshot()
            .by_name(package)
            .is_some_and(|p| is_persistent(p) && p.process_name() == process)
    }

    /// The package's manifest FLAG_PERSISTENT, for any of its processes: the services' package-level check (ActiveServices background start, active_services.rs).
    fn persistent_app(&self, package: &str) -> bool {
        self.packages
            .snapshot()
            .by_name(package)
            .is_some_and(is_persistent)
    }

    /// AMS isOnDeviceIdleAllowlistLOSP(uid, allowExceptIdleToo=false) (:6427-6436), system part: `uid`'s appId is the appId of a system package named by allow-in-power-save
    /// (DeviceIdleController :2656-2675 resolves each name with MATCH_ANY_USER | MATCH_SYSTEM_ONLY; a missing or non-system one adds nothing). The user allowlist is always empty here (device_idle.rs);
    /// the temp lists are uid_state's.
    fn on_device_idle_allowlist(&self, uid: u32) -> bool {
        self.power_save.contains_full_app_id(uid)
    }

    /// appServicesRestrictedInBackgroundLOSP's exemptions before the common criteria (AMS :6327-6353): a persistent package, or a uid on the device-idle allowlist.
    /// The background allowlist (uidOnBackgroundAllowlistLOSP, config_backgroundAllowlist) is not modelled.
    pub(crate) fn service_start_exempt(&self, package: &str, uid: u32) -> bool {
        self.persistent_app(package) || self.on_device_idle_allowlist(uid)
    }

    /// ActivityManagerService.startPersistentApps, run once after the services are registered (system_services.rs): each persistent package's main process starts with no launch,
    /// in table order. Single user 0 is unlocked at boot, so the unlock pass (UserController.java:813) is this same pass. The parse keeps no application-level Direct Boot flag
    /// (only the component's direct_boot_aware), so no package is in the aware phase: both AOSP phases collapse here.
    fn start_persistent_apps(&self) {
        let packages = self.packages.snapshot();
        let mut st = self.state();
        for p in packages
            .all()
            .iter()
            .filter(|p| p.name() != "android" && is_persistent(p))
        {
            match self.start_process_locked(&mut st, p, None, None, None) {
                Ok(()) => log(format_args!("persistent start {}", p.name())),
                Err(e) => log(format_args!("persistent start {} failed: {e}", p.name())),
            }
        }
        log(format_args!("persistent: start pass done"));
    }

    /// The launch's fixed-orientation turn (AOSP fixed-rotation launch): requested before the process binds; its fan-out to the other Tasks is armed (Timer::LaunchTurn), run after the
    /// state lock. A failed start keeps the turn: the display did change.
    fn launch_turn(&self, launcher: Option<&ActivityInfo>, now: u64) {
        let turn = launcher.map(|a| {
            self.tasks
                .request_orientation(a.screen_orientation, "launch")
        });
        if let Some(change @ DisplayChange::Config(_)) = turn {
            self.arm(Timer::LaunchTurn(change), now);
        }
    }

    /// A process start's launch Task, made before its attach at the turned size and shown by the process `host`: the composer asks for its bounds and package at its window's install
    /// (TASK_INFO). The launcher's record is pushed in it, waiting for `host`. A start's Task ([`Root::Started`]) has both already: it only gets its host. None without a root.
    fn open_task(
        &self,
        st: &mut State,
        p: &PackageRecord,
        root: Option<(&Root, &ActivityInfo)>,
        host: i32,
        now: u64,
    ) -> Option<TaskId> {
        let (root, a) = root?;
        let splash = p
            .launcher
            .iter()
            .find(|entry| a.component.item.name.as_deref() == Some(entry.name.as_str()))
            .and_then(|entry| entry.splash.as_ref())
            .and_then(|window| window.shown(matches!(root, Root::Started { .. })));
        if let Root::Started { task, .. } = root {
            self.tasks.set_host(*task, host, true, splash);
            return Some(*task);
        }
        let size = self.tasks.opening_size(&crate::packages::bounds_input(a));
        let task = self.tasks.new_task(p.uid, p.name(), None, size);
        self.tasks.set_host(task, host, true, splash);
        self.task_added_locked(st, task, p.uid, now);
        // the root's record waits in the Task for the process `host` and is launched at its attach (attach_activities), as any activity of a process that is not attached
        self.atm
            .push_root(host, p.uid, p.name(), root.category(), a, task);
        Some(task)
    }

    /// A Task of `uid` was made (a launch Task or a start's new Task): its uid gains an active reason until the Task goes (task_gone_locked).
    fn task_added_locked(&self, st: &mut State, task: TaskId, uid: u32, now: u64) {
        st.open_tasks.insert(task, uid);
        st.uids.on_task_added(uid, now);
    }

    /// The empty-headless end rule (uid_state::ends) over the processes `only` selects: nothing holds the process, its uid is idle, and its grace has run since its last touch.
    /// Each one ended is marked EmptyHeadless, logged and counted, then killed after the state lock. A window's process is never here: its Task holds it, and its uid is active.
    fn end_headless(&self, only: impl Fn(&ProcessRecord) -> bool) {
        let now = self.now_ms();
        let fx = {
            let mut st = self.state();
            let due: Vec<usize> = (0..st.processes.len())
                .filter(|&i| {
                    let r = &st.processes[i];
                    r.kill_reason.is_none()
                        && only(r)
                        && uid_state::ends(
                            &self.holdings_locked(&st, r),
                            st.uids.is_idle(r.uid),
                            r.touched,
                            self.empty_grace_ms,
                            now,
                        )
                })
                .collect();
            let victims: Vec<(String, i32)> = due
                .into_iter()
                .map(|i| (st.processes[i].process_name.clone(), st.processes[i].pid))
                .collect();
            let mut fx = Effects::default();
            for (name, pid) in victims {
                atl_diag::answered(AM, "headless process ended: empty, uid idle, grace run");
                log(format_args!(
                    "process {name} ended: empty headless (grace {} ms)",
                    self.empty_grace_ms
                ));
                let one = self.retire_locked(&mut st, pid, KillReason::EmptyHeadless);
                fx.pids.extend(one.pids);
                fx.lost.extend(one.lost);
            }
            fx
        };
        self.deliver(fx);
    }

    /// Kills processes by pid, after the state lock was released (AOSP's Process.killProcess is a local syscall; here it is a request to atld).
    fn kill(&self, pids: &[i32]) {
        // a negative pid names a start that still waits: there is no process
        for &pid in pids.iter().filter(|&&pid| pid >= 0) {
            if let Err(e) = self.control.kill(pid) {
                log(format_args!("killing pid {pid}: {e}"));
            }
        }
    }

    /// The effects of a state change, once the state lock is released: the lost providers' waiters are told (ContentProviderRecord.java:217-219), then the processes are killed
    /// (AMS handleProcessStartOrKillTimeoutLocked: the provider cleanup comes before killLocked).
    fn show_bound(&self, bound: Bound) {
        if let Some(task) = bound.adopted {
            self.send_open_task(task, None);
        }
        if let Some((task, pid)) = bound.viewer {
            self.show_viewer(task, pid);
        }
    }

    fn deliver(&self, fx: Effects) {
        for bound in fx.bound {
            self.show_bound(bound);
        }
        for w in fx.lost {
            if let Err(e) = w.thread.r#notifyContentProviderPublishStatus(
                Some(&w.holder),
                Some(&w.authority),
                0,
                false,
            ) {
                log(format_args!(
                    "notifyContentProviderPublishStatus {}: {e}",
                    w.authority
                ));
            }
        }
        self.kill(&fx.pids);
    }

    /// [`ActivityManager::start_launcher`] under the state lock.
    fn start_launcher_locked(
        &self,
        st: &mut State,
        package: &str,
        class: Option<&str>,
    ) -> Result<(), String> {
        let packages = self.packages.snapshot();
        let p = packages
            .by_name(package)
            .ok_or_else(|| format!("no package {package}"))?;
        self.start_process_locked(
            st,
            p,
            None,
            Some(&Root::Launcher(class.map(str::to_owned))),
            None,
        )
        .map_err(|e| format!("starting {package}: {e}"))
    }

    /// ProcessList.startProcessLocked (ProcessList.java:2093-2168) + Process.start:a new startSeq, the pending record, the start request. The process is a record at once (mPendingStarts + mPidsSelfLocked).
    fn start_process_locked(
        &self,
        st: &mut State,
        p: &PackageRecord,
        process_name: Option<&str>,
        root: Option<&Root>,
        instr: Option<ActiveInstrumentation>,
    ) -> std::io::Result<()> {
        // a frozen package starts nothing (ComputerEngine.getPackageStartability :3643; the text is PackageManagerService :4642); the refusal is counted
        if st.frozen.contains_key(p.name()) {
            atl_diag::refused(AM, "start refused: package frozen");
            return Err(std::io::Error::other(format!(
                "Package {} is currently frozen!",
                p.name()
            )));
        }
        // package `android` (framework-res): its components run in process "system" (`<application android:process="system">`) or "android:ui" (`:ui` components); neither exists here
        // -> refused, counted. System-only guard: app starts into `android` stop earlier (activity_start::decide, active_services may_bind; no providers, no launcher)
        if p.name() == atl_services_types::permission::PLATFORM_PACKAGE {
            atl_diag::refused(AM, "start refused: package android runs in system_server");
            return Err(std::io::Error::other(
                "package android: no system_server process",
            ));
        }
        // the record is read under the state lock: a caller's snapshot may predate an update published while it waited for the lock
        let packages = self.packages.snapshot();
        let Some(p) = packages.by_name(p.name()) else {
            return Err(std::io::Error::other(format!(
                "Package {} is not installed",
                p.name()
            )));
        };
        // None: the fresh record's process name (the caller's record may predate a publish that renamed the process)
        let process_name = process_name.unwrap_or(p.process_name());
        // a launch needs its root activity in the record it starts from: an update that removed it refuses the launch before the control start
        let launch_activity = root.is_some();
        let root = match root {
            Some(r) => Some((r, r.activity(&packages, p).ok_or_else(|| r.missing(p))?)),
            None => None,
        };
        st.proc_start_seq_counter += 1;
        let start_seq = st.proc_start_seq_counter;
        let declared = root.map(|(_, a)| a);
        let now = self.now_ms();
        // a launch of a package whose main process runs (an autostarted persistent app) joins it: one process per name (ProcessList mProcessNames). Its Task is made here; the launch
        // runs off the state lock (Timer::HeldLaunch) once attached, else at its attach (attach: launch_attached)
        if launch_activity
            && let Some(i) = st.processes.iter().position(|r| {
                r.kill_reason.is_none()
                    && r.package == p.name()
                    && r.process_name == process_name
                    && r.uid == p.uid
            })
        {
            if !st.processes[i].launch_activity {
                self.launch_turn(declared, now);
                let host = st.processes[i].pid;
                self.open_task(st, p, root, host, now);
                let r = &mut st.processes[i];
                r.launch_activity = true;
                if r.attach.is_bound() {
                    self.arm(Timer::HeldLaunch(r.start_seq), now);
                }
            }
            return Ok(());
        }
        // an activity launch is a user start (no FLAG_FROM_BACKGROUND): the process's crashes are forgotten and it is good again (ProcessList :2665-2681)
        if launch_activity {
            st.app_errors
                .may_start(process_name, p.uid, StartOrigin::User);
        }
        // the root's fixed orientation turns the display before the process starts (AOSP fixed-rotation launch), so the process binds in the turned configuration
        self.launch_turn(declared, now);
        let disabled_compat_changes = self.disabled_compat_changes(p.app().target_sdk_version);
        let request = StartRequest {
            uid: p.uid,
            process_name: process_name.to_owned(),
            package: p.name().to_owned(),
            background: !launch_activity && instr.is_none(),
            category: p.app().category,
            flags: p.app().flags,
            target_sdk: p.app().target_sdk_version,
            disabled_compat_changes: disabled_compat_changes.clone(),
            privileged: packages.uid_privileged(p.uid),
            entry_point: ACTIVITY_THREAD.to_owned(),
            args: vec![format!("{PROC_START_SEQ_IDENT}{start_seq}")],
            instruction_set: p.instruction_set.clone(),
            rights: atl_broker::rights_of(self.permissions.granted_names(p.uid).as_slice()),
        };
        // a killed process of this name not yet dead: the start waits for its death (ProcessList.handleProcessStartWithPredecessor)
        let dying = st
            .processes
            .iter()
            .any(|r| r.kill_reason.is_some() && r.process_name == process_name && r.uid == p.uid);
        let pid = if dying {
            log(format_args!(
                "start of process {process_name} waits for the death of the killed one at={}",
                atl_diag::wall_stamp()
            ));
            st.deferred.insert(start_seq, request);
            -i32::try_from(start_seq).unwrap_or(i32::MAX)
        } else {
            self.control.start(&request)?
        };
        // the launch's Task exists before the process attaches: the composer asks for its bounds and package at its window's install (registry TASK_INFO); it is made at the turned size
        self.open_task(st, p, root, pid, now);
        let settle = st.uids.on_process_started(p.uid, now);
        st.processes.push(ProcessRecord {
            package: p.name().to_owned(),
            process_name: process_name.to_owned(),
            uid: p.uid,
            start_seq,
            pid,
            disabled_compat_changes,
            attach: Attach::None,
            launch_activity,
            instr,
            attach_finished: false,
            touched: now,
            started: now,
            kill_reason: None,
            group: None,
        });
        self.arm_settle(p.uid, settle);
        self.touch_all_locked(st);
        let (timer, limit) = if dying {
            (
                Timer::PredecessorKill(start_seq),
                PROCESS_KILL_TIMEOUT_BASE_MS,
            )
        } else {
            (Timer::ProcessStart(start_seq), PROC_START_TIMEOUT_BASE_MS)
        };
        self.arm(timer, now + self.hw.scale(limit));
        Ok(())
    }

    /// The compat changes an app of `target_sdk` runs with disabled (ProcessList.startProcessLocked: PlatformCompat.getDisabledChanges), [`COMPAT_CHANGES_OFF`] included; AppCompatCallbacks sorts them.
    fn disabled_compat_changes(&self, target_sdk: i32) -> Vec<i64> {
        let mut ids = self.compat.disabled(target_sdk, crate::alarm::SDK_CURRENT);
        ids.extend(
            COMPAT_CHANGES_OFF
                .iter()
                .filter(|id| !ids.contains(id))
                .copied()
                .collect::<Vec<_>>(),
        );
        ids
    }

    /// ContentProviderHelper.getContentProviderImpl for a caller with an app thread, user 0: the provider of `authority` (PMS resolveContentProvider over the installed packages), its
    /// record found or made (mProviderMap); published -> the full holder; else its process starts through start_headless_locked unless its package runs one (:540-593), and the
    /// caller is kept as a waiter: told at publication (:620-648, ActivityThread.acquireProvider waits for it), or at the end of its process without attach (unattached_ended_locked).
    /// None: no such provider, its process failed to start (:570-575), or its process is held by another package (not modelled: AOSP installs the provider there, :540-546).
    /// The holder carries the caller's connection, its count raised by this request (`stable` says which); a provider the caller runs itself has none.
    fn content_provider_locked(
        &self,
        st: &mut State,
        caller: &Strong<dyn IApplicationThread>,
        caller_uid: u32,
        authority: &str,
        stable: bool,
    ) -> binder::Result<Option<ContentProviderHolder>> {
        let packages = self.packages.snapshot();
        let Some((p, info)) = resolve_provider(&packages, authority) else {
            return Ok(None);
        };
        // checkContentProviderPermission's first rule: an unexported provider serves its own uid only (ContentProviderHelper :1186-1192)
        if !info.component.exported
            && permission::app_id(p.uid) != permission::app_id(caller_uid)
            && !permission::is_system_or_root(caller_uid)
        {
            return Err(security(&format!(
                "Permission Denial: opening provider {} from uid {caller_uid} that is not exported from uid {}",
                info.component.item.name.as_deref().unwrap_or(""),
                p.uid
            )));
        }
        let class = info.component.item.name.clone().unwrap_or_default();
        let i = match st
            .providers
            .iter()
            .position(|r| r.package == p.name() && r.class == class)
        {
            Some(i) => i,
            None => {
                st.providers.push(ProviderRecord {
                    package: p.name().to_owned(),
                    class,
                    process: info
                        .component
                        .process_name
                        .clone()
                        .unwrap_or_else(|| p.process_name().to_owned()),
                    info,
                    provider: None,
                    pid: None,
                    waiters: Vec::new(),
                });
                st.providers.len() - 1
            }
        };
        let process = st.providers[i].process.clone();
        // ContentProviderRecord.canRunHere (:122-125): the caller's own process may host it -> newHolder(null, true), the caller instantiates its own (ContentProviderHelper :278-286 running,
        // :481-487 not running). A provider reading its own authority from onCreate (SettingsProvider does) would otherwise wait for its own publication.
        let here = Self::record_for_thread(st, caller)
            .and_then(|pid| st.processes.iter().find(|r| r.pid == pid))
            .is_some_and(|r| {
                (st.providers[i].info.multiprocess || r.process_name == process) && r.uid == p.uid
            });
        if here {
            let mut h = st.providers[i].holder();
            h.provider = None;
            h.local = true;
            return Ok(Some(h));
        }
        if st.providers[i].provider.is_some() {
            return Ok(Some(Self::connected_holder(st, i, caller, stable)));
        }
        // A provider is published only by its own package's process (r#publishContentProviders matches the publisher's package), so a wait needs a record of
        // (package, process). Without one, start_headless_locked starts it; a record of (process, uid) owned by another package answers Ok(false) and leaves no way to publish here: refused.
        let own = st
            .processes
            .iter()
            .any(|r| r.kill_reason.is_none() && r.package == p.name() && r.process_name == process);
        if own {
            atl_diag::answered(AM, "getContentProvider: waits for its running process");
        } else {
            match self.start_headless_locked(st, p.name(), &process, p.uid, StartOrigin::User) {
                Ok(true) => {
                    atl_diag::answered(AM, "provider cold start (getContentProviderImpl)");
                    log(format_args!(
                        "provider {authority}: started process {process} of {}",
                        p.name()
                    ));
                }
                Ok(false) => {
                    atl_diag::answered(
                        AM,
                        "getContentProvider: process held by another package (not modelled)",
                    );
                    st.providers.remove(i);
                    return Ok(None);
                }
                Err(e) => {
                    atl_diag::answered(AM, "getContentProvider: process start failed");
                    log(format_args!(
                        "Unable to launch app {}/{} for provider {authority}: process is bad ({e})",
                        p.name(),
                        p.uid
                    ));
                    st.providers.remove(i);
                    return Ok(None);
                }
            }
        }
        st.providers[i].waiters.push(caller.clone());
        Ok(Some(Self::connected_holder(st, i, caller, stable)))
    }

    /// The holder of provider `i` with the connection of `caller`'s process (none for a caller that is no attached process).
    fn connected_holder(
        st: &mut State,
        i: usize,
        caller: &Strong<dyn IApplicationThread>,
        stable: bool,
    ) -> ContentProviderHolder {
        let mut holder = st.providers[i].holder();
        let key = st.providers[i].key();
        holder.connection = Self::record_for_thread(st, caller)
            .map(|pid| st.provider_connections.acquire(&key, pid, stable));
        holder
    }

    /// ActivityManagerService.reportStartInstrumentationFailureLocked (:14804-14815): written to the log, and sent to the watcher as status -1 with the id and the error.
    fn report_start_failure(
        &self,
        watcher: Option<&Strong<dyn IInstrumentationWatcher>>,
        class: &ComponentName,
        report: &str,
    ) {
        log(format_args!("{report}"));
        if let Some(watcher) = watcher {
            self.reporter.report(Report::Status {
                watcher: watcher.clone(),
                name: class.clone(),
                code: START_FAILURE_STATUS,
                results: Some(Bundle::from_strings(&[
                    (REPORT_KEY_IDENTIFIER, "ActivityManagerService"),
                    ("Error", report),
                ])),
            });
        }
    }

    /// forceStopPackageLocked (as finishInstrumentationLocked and startInstrumentation call it): the package's processes leave the table; the returned Effects (their pids, the waiters of their providers) are delivered once the lock is
    /// released. A removed process's instrumentation, if any, ends as a crash would end it (handleAppDiedLocked).
    fn force_stop_package_locked(&self, st: &mut State, package: &str) -> Effects {
        let (stopped, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut st.processes)
            .into_iter()
            .partition(|r| r.package == package);
        st.processes = kept;
        // cleanupDisabledPackageReceiversLocked: the package's waiting manifest deliveries are over. It runs before the kills below (AOSP runs it after them) because the drives here
        // start waiting receivers synchronously: a force-stopped package must not start a process while it is being stopped.
        self.drop_package_locked(st, package);
        let mut fx = Effects::default();
        for mut rec in stopped {
            fx.pids.push(rec.pid);
            // forceStopPackageInternalLocked: killPackageProcessesLSP(allowRestart false) (AMS :4360-4361) -> cleanUpApplicationRecordLocked -> killServicesLocked(app, false):
            // every hosted service is brought down, STICKY ones included (ActiveServices :7343-7345); none is restarted. No LastAppEnded: the user did not close the app
            if rec.attach.is_attached() {
                // a force stop finishes every activity of the package (AOSP onForceStopPackage): none is started again
                let (out, _) = self.process_out_locked(st, &rec, false, false);
                fx.lost.extend(out.lost);
                // a start of another package sharing the name may have waited for it
                fx.lost
                    .extend(self.start_successor_locked(st, &rec.process_name, rec.uid));
            } else {
                // no binder death comes for an unattached process: its end is the one shared with the start timeout (unattached_ended_locked), whose providers are the unpublished ones only
                fx.lost.extend(self.end_unattached_locked(st, &rec));
            }
            if let Some(instr) = rec.instr.take() {
                // the process is being killed with its package: the same CANCELED a crash reports (no further force stop: the package's processes are all gone)
                self.report_finished(instr, RESULT_CANCELED, Some(crash_info()));
            }
        }
        fx
    }

    /// The reporting half of finishInstrumentationLocked (:14854-14915): the final results are what addInstrumentationResults gathered, over-written with `results` (:14867-14878), reported to the
    /// watcher. The UiAutomation connection's shutdown and the app-op reset (:14883-14897) are not modelled: there are no app ops and no UiAutomation service.
    fn report_finished(&self, instr: ActiveInstrumentation, code: i32, results: Option<Bundle>) {
        let Some(watcher) = instr.watcher else {
            return;
        };
        let final_results = match instr.cur_results {
            Some(mut cur) => {
                if let Some(r) = &results
                    && let Err(e) = cur.put_all(r)
                {
                    log(format_args!("instrumentation results not merged: {e:?}"));
                }
                Some(cur)
            }
            None => results,
        };
        self.reporter.report(Report::Finished {
            watcher,
            name: instr.class,
            code,
            results: final_results,
        });
    }

    /// finishInstrumentationLocked: reports, then (not for no-restart) force-stops the package; the effects to deliver.
    fn finish_instrumentation_locked(
        &self,
        st: &mut State,
        pid: i32,
        code: i32,
        results: Option<Bundle>,
    ) -> Effects {
        let Some(rec) = st.processes.iter_mut().find(|r| r.pid == pid) else {
            return Effects::default();
        };
        let Some(instr) = rec.instr.take() else {
            log(format_args!(
                "finishInstrumentation called on non-instrumented: pid {pid}"
            ));
            return Effects::default();
        };
        let (no_restart, package) = (instr.no_restart, rec.package.clone());
        // the instrumentation no longer holds its process: its grace runs from now
        self.touch_all_locked(st);
        self.report_finished(instr, code, results);
        if no_restart {
            return Effects::default();
        }
        self.force_stop_package_locked(st, &package)
    }

    /// The death of an attached process, from its record's removal to the end of its providers, in app_died's order: its launch Task, its activities, its broadcasts, its services (`allow_restart`: STICKY restarts, false for a force stop), the grace of the processes left, and the providers it published (their waiters returned, told after the lock). A force stop runs it too (forceStopPackageInternalLocked = a death with no restart). `relaunch`: the records never launched into the process survive it and get a new process (activity_task::process_died). The Some of the second value: this death ends the last app. Not for an unattached process: unattached_ended_locked.
    fn process_out_locked(
        &self,
        st: &mut State,
        rec: &ProcessRecord,
        allow_restart: bool,
        relaunch: bool,
    ) -> (Effects, Option<bool>) {
        // WindowProcessController.destroy: its configuration listener goes
        self.tasks.set_process_task(rec.pid, None);
        // Some(finished): this death left no activity anywhere and the process showed a Task (a launched app; SettingsProvider, WebView and other no-Task processes never count)
        let showed_task = !self.tasks.hosted_by(rec.pid).is_empty();
        let died = self.atm.process_died(rec.pid, relaunch);
        let kept: Vec<TaskId> = died
            .restart
            .iter()
            .filter_map(|w| self.tasks.task_of_token(Some(&w.token)))
            .collect();
        self.hosted_gone_locked(st, rec.pid, &kept);
        // a killed one's deliveries and providers ended when it was retired: what waits under its name now is its successor's
        let retired = rec.kill_reason.is_some();
        if !retired {
            let key = ProcKey {
                name: rec.process_name.clone(),
                uid: rec.uid,
            };
            self.broadcasts_died_locked(st, rec.pid, &key);
        }
        self.services_died(st, rec.pid, &rec.package, allow_restart);
        self.uid_gone_locked(st, rec.uid);
        st.provider_connections.client_gone(rec.pid);
        self.touch_all_locked(st);
        let lost = Self::remove_providers_of_process(st, &rec.package, &rec.process_name, |p| {
            !retired || p.pid == Some(rec.pid)
        });
        // after the dead process is gone from every table, so the new one starts from a clean state; a start that fails drops its record, and the app may then have ended after all
        let bound = died
            .restart
            .into_iter()
            .map(|w| self.bind_waiting_start_locked(st, w))
            .collect();
        let last_app = (showed_task && self.atm.no_records()).then_some(died.finished);
        let fx = Effects {
            pids: Vec::new(),
            lost,
            bound,
        };
        (fx, last_app)
    }

    /// AppErrors.handleAppCrashLSPB (:888-1000) for the attached process `pid`: its services count the crash (incServiceCrashCountLocked -> tryAgain), then the process's crash
    /// times decide. Too many (a quick crash or the 12 h limit) and not persistent: the process is bad and removed now (removeProcessLocked(app, false, tryAgain) :955 -> its
    /// death restarts its services only if tryAgain). Otherwise the crash is recorded and the process ends by itself, as an ordinary death.
    fn app_crashed(&self, pid: i32) {
        let now = self.services_now();
        let mut st = self.state();
        let Some(i) = st
            .processes
            .iter()
            .position(|r| r.pid == pid && r.attach.is_bound())
        else {
            return;
        };
        let (name, uid, package) = {
            let r = &st.processes[i];
            (r.process_name.clone(), r.uid, r.package.clone())
        };
        let try_again = st.services.crashed(pid, now);
        let persistent = self.persistent_main(&package, &name);
        if !st.app_errors.crash(&name, uid, persistent, now) {
            return;
        }
        log(format_args!(
            "Process {name} has crashed too many times, killing! (bad, services restart {try_again})"
        ));
        let fx = self.retire_locked(&mut st, pid, KillReason::Bad { try_again });
        drop(st);
        self.deliver(fx);
    }

    /// AppDeathRecipient.binderDied -> appDiedLocked -> handleAppDiedLocked (:3347-3367): the record leaves the table, and an instrumentation it ran ends CANCELED with "Process crashed.".
    fn app_died(&self, pid: i32, start_seq: Option<i64>) {
        let (fx, last_app) = {
            let mut st = self.state();
            // a death link names its own start: a late one must not take a record the pid was given to since
            let Some(i) = st.processes.iter().position(|r| {
                r.pid == pid && start_seq.is_none_or(|s| r.start_seq == s) && r.attach.is_attached()
            }) else {
                return;
            };
            let mut rec = st.processes.remove(i);
            let allow_restart = match rec.kill_reason {
                Some(KillReason::WindowClosed) => !self.window_close_stops_services,
                Some(KillReason::Bad { try_again }) => try_again,
                Some(KillReason::EmptyHeadless) | None => true,
            };
            // instrumentation's death force-stops its package below, and a stopping daemon starts nothing
            let relaunch = rec.instr.is_none() && !self.stopping.load(Ordering::SeqCst);
            let (out, finished) = self.process_out_locked(&mut st, &rec, allow_restart, relaunch);
            // cleanUpApplicationRecordLocked (ActivityManagerService.java:13578-13592): a persistent process that dies comes back, unless ATL ended it (window close, empty rule),
            // it ran instrumentation (its report ends it), its package is frozen, or the daemon stops. A force stop or freeze never gets here: its record left the table before.
            // Decided before the death line is logged: the harness reads that line as the end of the death (system_scan.rs persistent arms).
            if rec.kill_reason.is_none()
                && rec.instr.is_none()
                && self.persistent_main(&rec.package, &rec.process_name)
                // a surviving activity record may have started it already
                && st.usable(&rec.process_name, rec.uid).is_none()
                && !self.stopping.load(Ordering::SeqCst)
                && !st.frozen.contains_key(&rec.package)
            {
                let packages = self.packages.snapshot();
                if let Some(p) = packages.by_name(&rec.package) {
                    match self.start_process_locked(&mut st, p, None, None, None) {
                        Ok(()) => log(format_args!("persistent restart {}", rec.package)),
                        Err(e) => log(format_args!(
                            "persistent restart {} failed: {e}",
                            rec.package
                        )),
                    }
                }
            }
            log(format_args!(
                "process {} (pid {pid}) died at={}",
                rec.process_name,
                atl_diag::wall_stamp()
            ));
            let mut fx = match rec.instr.take() {
                Some(instr) => {
                    log(format_args!(
                        "Crash of app {} running instrumentation {}/{}",
                        rec.process_name, instr.class.package, instr.class.class
                    ));
                    let no_restart = instr.no_restart;
                    self.report_finished(instr, RESULT_CANCELED, Some(crash_info()));
                    if no_restart {
                        Effects::default()
                    } else {
                        self.force_stop_package_locked(&mut st, &rec.package)
                    }
                }
                None => Effects::default(),
            };
            fx.lost.extend(out.lost);
            fx.bound.extend(out.bound);
            fx.lost
                .extend(self.start_successor_locked(&mut st, &rec.process_name, rec.uid));
            (fx, finished)
        };
        self.deliver(fx);
        if let Some(finished) = last_app {
            // read by the harness's run-apk verdict (`finished` / `live`); whether the run ends is the host's idle clock ([`Inner::report_use`])
            log(format_args!(
                "last app process ended: pid {pid} {} at={}",
                if finished { "finished" } else { "live" },
                atl_diag::wall_stamp()
            ));
        }
    }

    /// ContentProviderHelper.removeDyingProviderLocked (:1794-1806) for the providers of (package, process) that `dying` takes: their records go, and the callers still waiting
    /// are returned to be told publish status false after the lock (ContentProviderRecord.onProviderPublishStatusLocked :190-226).
    /// Their connections are marked dead. Not modelled: killing the stable clients of a published provider (AOSP kills them, :1832-1871).
    fn remove_providers_of_process(
        st: &mut State,
        package: &str,
        process: &str,
        dying: impl Fn(&ProviderRecord) -> bool,
    ) -> Vec<LostWaiter> {
        let mut lost = Vec::new();
        let connections = &mut st.provider_connections;
        st.providers.retain_mut(|r| {
            if r.package != package || r.process != process || !dying(r) {
                return true;
            }
            connections.provider_gone(&r.key());
            let holder = r.holder();
            let authority = r.info.authority.clone().unwrap_or_default();
            for thread in std::mem::take(&mut r.waiters) {
                lost.push(LostWaiter {
                    thread,
                    holder: holder.clone(),
                    authority: authority.clone(),
                });
            }
            false
        });
        lost
    }

    /// checkPermission(permission, pid, uid) against the uid's granted permission states.
    fn holds(&self, uid: u32, perm: &str) -> bool {
        self.permissions.check(uid, Some(perm))
    }

    /// getRecordForAppLOSP (:3369): the attached process whose IApplicationThread is `thread`.
    fn record_for_thread(st: &State, thread: &Strong<dyn IApplicationThread>) -> Option<i32> {
        let binder = thread.as_binder();
        st.processes
            .iter()
            .find(|r| {
                r.attach
                    .bound()
                    .is_some_and(|a| a.thread.as_binder() == binder)
            })
            .map(|r| r.pid)
    }

    /// broadcastIntentWithFeature's callerApp (BroadcastController.java:722, getRecordForAppLOSP) as broadcastIntentLocked reads it: its package (callerPackage, :741) and whether the process is
    /// persistent (ProcessList.java:3447-3454: FLAG_SYSTEM | FLAG_PERSISTENT, user 0, the application's own process). (None, false) = no attached process for `caller`.
    fn caller_app(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
    ) -> (Option<String>, bool) {
        let st = self.state();
        let Some(rec) = caller
            .and_then(|t| Self::record_for_thread(&st, t))
            .and_then(|pid| st.processes.iter().find(|r| r.pid == pid))
        else {
            return (None, false);
        };
        let packages = self.packages.snapshot();
        let persistent = packages.by_name(&rec.package).is_some_and(|p| {
            p.app().flags & PERSISTENT_MASK == PERSISTENT_MASK
                && permission::user_id(rec.uid) == 0
                && p.process_name() == rec.process_name
        });
        (Some(rec.package.clone()), persistent)
    }
}

/// handleAppDiedLocked's info Bundle (:3362-3364): the crash report of an instrumented process.
fn crash_info() -> Bundle {
    Bundle::from_strings(&[("shortMsg", "Process crashed.")])
}

impl Interface for ActivityManager {}

impl IActivityManager for ActivityManager {
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .inner
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(security(&format!("{method}: caller lacks {permission:?}")))
    }

    /// ActivityManagerService.checkPermission (:6177-6179) delegates to the default-device path.
    fn r#checkPermission(
        &self,
        permission: Option<&str>,
        pid: i32,
        uid: i32,
    ) -> binder::Result<i32> {
        <Self as IActivityManager>::r#checkPermissionForDevice(
            self,
            permission,
            pid,
            uid,
            DEVICE_ID_DEFAULT,
        )
    }

    /// ActivityManagerService.checkPermissionForDevice (:6193-6200) -> checkComponentPermission: the granted permission states of `uid` (Permissions::check); one device.
    /// Was unimplemented, whose empty reply reads 0 = PERMISSION_GRANTED: every check passed.
    fn r#checkPermissionForDevice(
        &self,
        permission: Option<&str>,
        _pid: i32,
        uid: i32,
        _device_id: i32,
    ) -> binder::Result<i32> {
        /// PackageManager.PERMISSION_GRANTED / PERMISSION_DENIED.
        const GRANTED: i32 = 0;
        const DENIED: i32 = -1;
        let Ok(uid) = u32::try_from(uid) else {
            return Ok(DENIED);
        };
        Ok(if self.inner.permissions.check(uid, permission) {
            GRANTED
        } else {
            DENIED
        })
    }

    /// ActivityManagerService.handleApplicationCrash: an app's uncaught exception as its process dies (RuntimeInit's KillApplicationHandler, which kills the process itself afterwards).
    /// Logged with the process it came from, then AppErrors' bookkeeping (Inner::app_crashed). No dialog: the crash dialog and its activity finishing are not modelled.
    fn r#handleApplicationCrash(
        &self,
        app: Option<&SpIBinder>,
        crash: Option<&ApplicationErrorReport_ParcelableCrashInfo>,
    ) -> binder::Result<()> {
        let Some(crash) = crash else {
            return Ok(());
        };
        let pid = {
            let st = self.inner.state();
            st.processes
                .iter()
                .find(|r| {
                    r.attach
                        .bound()
                        .is_some_and(|a| app.is_some_and(|b| a.thread.as_binder() == *b))
                })
                .map(|r| (r.pid, r.process_name.clone()))
        };
        let who = pid.as_ref().map_or_else(
            || "an unknown process".to_owned(),
            |(pid, name)| format!("{name} (pid {pid})"),
        );
        log(format_args!(
            "crash report from {who}: {}: {}; thrown at {}.{}({}:{})",
            crash.exception_class_name.as_deref().unwrap_or("?"),
            crash.exception_message.as_deref().unwrap_or(""),
            crash.throw_class_name.as_deref().unwrap_or("?"),
            crash.throw_method_name.as_deref().unwrap_or("?"),
            crash.throw_file_name.as_deref().unwrap_or("?"),
            crash.throw_line_number,
        ));
        if let Some((pid, _)) = pid {
            self.inner.app_crashed(pid);
        }
        Ok(())
    }

    /// ActivityManagerService.addPackageDependency (WebViewFactory registers on its provider package): AMS records the package so the caller dies when it is updated or removed.
    /// Packages here change only at atld start (install sessions), never under a running process, so the record would have no reader: accepted and dropped, as AOSP also returns void.
    fn r#addPackageDependency(&self, _package_name: Option<&str>) -> binder::Result<()> {
        Ok(())
    }

    /// ActivityManagerService.getMemoryInfo:6833 -> ProcessList.getMemoryInfo: the host's MemTotal / MemAvailable through AOSP's thresholds (memory_levels.rs), the display the OOM levels scale
    /// with being the services' one display. An unreadable /proc/meminfo is refused and counted (AOSP's getFreeMemory throws there too).
    fn r#getMemoryInfo(
        &self,
        out_info: &mut Option<ActivityManager_MemoryInfo>,
    ) -> binder::Result<()> {
        use atl_platform_host::MemorySource;
        let host = atl_platform_host::PlatformMemory.memory().map_err(|e| {
            atl_diag::refused(AM, &format!("getMemoryInfo: {e}"));
            Status::new_exception_str(ExceptionCode::ILLEGAL_STATE, Some(e.to_string()))
        })?;
        let display = self.inner.tasks.display();
        let m =
            memory_levels::memory_info(host.total, host.available, display.width, display.height);
        atl_diag::answered(AM, "getMemoryInfo");
        *out_info = Some(ActivityManager_MemoryInfo {
            advertised_mem: m.advertised_mem,
            avail_mem: m.avail_mem,
            total_mem: m.total_mem,
            threshold: m.threshold,
            low_memory: m.low_memory,
            hidden_app_threshold: m.hidden_app_threshold,
            secondary_server_threshold: m.secondary_server_threshold,
            visible_app_threshold: m.visible_app_threshold,
            foreground_app_threshold: m.foreground_app_threshold,
        });
        Ok(())
    }

    /// ActivityManagerService.java:6842 delegates the deprecated entry point to the task service.
    fn r#getTasks(
        &self,
        max_num: i32,
    ) -> binder::Result<Option<Vec<Option<ActivityManager_RunningTaskInfo>>>> {
        Ok(Some(self.activity_tasks().running_tasks(
            ThreadState::get_calling_uid(),
            max_num,
            false,
        )))
    }

    /// ActivityManagerService.java:10354 and ProcessList.java:4180 fill the fresh out object from the Binder caller's process, leaving process name and package lists unset.
    fn r#getMyMemoryState(
        &self,
        out_info: &mut Option<ActivityManager_RunningAppProcessInfo>,
    ) -> binder::Result<()> {
        // ActivityManager.java:4115 initializes a fresh out object to FOREGROUND and IMPORTANT_FOREGROUND.
        const PROCESS_STATE_IMPORTANT_FOREGROUND: i32 = 6;
        // ActivityManager.java:3783.
        const FLAG_HAS_ACTIVITIES: i32 = 1 << 2;

        let pid = ThreadState::get_calling_pid();
        let st = self.inner.state();
        let mut info = ActivityManager_RunningAppProcessInfo {
            importance: running_processes::IMPORTANCE_FOREGROUND,
            process_state: PROCESS_STATE_IMPORTANT_FOREGROUND,
            ..Default::default()
        };
        if let Some(record) = st.processes.iter().find(|r| r.pid == pid) {
            let program_pid = record.attach.bound().and_then(|a| a.program_pid);
            let holdings = self.inner.holdings_locked(&st, record);
            let state = uid_state::process_state(&holdings);
            info.pid = running_processes::pid_seen_by(record.pid, program_pid, pid);
            info.uid = record.uid as i32;
            info.flags = i32::from(holdings.activity.is_some()) * FLAG_HAS_ACTIVITIES;
            info.importance = running_processes::importance(state);
            info.process_state = state as i32;
            // No trim dispatched, OOM adjustment, device TopApp or last-activity clock in this service.
        }
        *out_info = Some(info);
        atl_diag::answered(AM, "getMyMemoryState");
        Ok(())
    }

    /// ActivityManagerService.getUidProcessState:7903: hasUsageStatsPermission or PACKAGE_USAGE_STATS; another user's uid needs INTERACT_ACROSS_USERS_FULL (ALLOW_FULL_ONLY); then the best of the uid's processes, NONEXISTENT with none.
    fn r#getUidProcessState(&self, uid: i32, calling_package: Option<&str>) -> binder::Result<i32> {
        let caller = ThreadState::get_calling_uid();
        self.enforce_usage_stats("getUidProcessState", caller, calling_package)?;
        let Ok(uid) = u32::try_from(uid) else {
            return Ok(running_processes::PROCESS_STATE_NONEXISTENT);
        };
        if permission::user_id(uid) != permission::user_id(caller)
            && !permission::is_system_or_root(caller)
            && !self
                .inner
                .holds(caller, "android.permission.INTERACT_ACROSS_USERS_FULL")
        {
            return Err(security(&format!(
                "Permission Denial: getUidProcessState from uid {caller} asks for another user's uid {uid}"
            )));
        }
        atl_diag::answered(AM, "getUidProcessState");
        Ok(self
            .uid_view(uid)
            .state
            .map_or(running_processes::PROCESS_STATE_NONEXISTENT, |s| s as i32))
    }

    /// ActivityManagerService.getPackageProcessState:3135: the same permission, then the best of the processes running the package (pkgDeps are not tracked), NONEXISTENT with none.
    fn r#getPackageProcessState(
        &self,
        package_name: Option<&str>,
        calling_package: Option<&str>,
    ) -> binder::Result<i32> {
        self.enforce_usage_stats(
            "getPackageProcessState",
            ThreadState::get_calling_uid(),
            calling_package,
        )?;
        atl_diag::answered(AM, "getPackageProcessState");
        Ok(package_name
            .and_then(|package| self.package_state(package))
            .map_or(running_processes::PROCESS_STATE_NONEXISTENT, |s| s as i32))
    }

    /// ActivityManagerService.getProcessesInErrorState:10004: the processes that are crashing or not responding, null ("lazy create the list") when none is. ATL keeps no crash / ANR state:
    /// a crashing app process exits, and no ANR is detected, so the list is always null.
    fn r#getProcessesInErrorState(
        &self,
    ) -> binder::Result<Option<Vec<Option<ActivityManager_ProcessErrorStateInfo>>>> {
        Ok(None)
    }

    /// UserController.getCurrentUserIdChecked:3168: INTERACT_ACROSS_USERS or _FULL (checkGetCurrentUserPermissions :3138), then the current user: the system user, the only one.
    fn r#getCurrentUserId(&self) -> binder::Result<i32> {
        let uid = ThreadState::get_calling_uid();
        if !self
            .inner
            .holds(uid, "android.permission.INTERACT_ACROSS_USERS")
            && !self
                .inner
                .holds(uid, "android.permission.INTERACT_ACROSS_USERS_FULL")
        {
            return Err(security(&format!(
                "Permission Denial: getCurrentUser() from pid={}, uid={uid} requires android.permission.INTERACT_ACROSS_USERS",
                ThreadState::get_calling_pid()
            )));
        }
        atl_diag::answered(AM, "getCurrentUserId");
        Ok(0)
    }

    /// ActivityManagerService.isUserRunning:16298: another user than the caller's (no profiles here) needs INTERACT_ACROSS_USERS; then UserController.isUserRunning ([`system_user_running`]).
    fn r#isUserRunning(&self, user_id: i32, flags: i32) -> binder::Result<bool> {
        let uid = ThreadState::get_calling_uid();
        if i32::try_from(permission::user_id(uid)) != Ok(user_id)
            && !self
                .inner
                .holds(uid, "android.permission.INTERACT_ACROSS_USERS")
        {
            return Err(security(&format!(
                "Permission Denial: isUserRunning() from pid={}, uid={uid} requires android.permission.INTERACT_ACROSS_USERS",
                ThreadState::get_calling_pid()
            )));
        }
        atl_diag::answered(AM, "isUserRunning");
        Ok(system_user_running(user_id, flags))
    }

    /// ActivityManagerService.frozenBinderTransactionDetected:19262: an app's report that a binder call failed (ActivityThread's Binder.transactionCallback, for every non-OK transact).
    /// AOSP logs it and acts only with the freezer on (CachedAppOptimizer.binderError); there is no freezer here, so it is only counted (power-of-two log points, not AOSP's line per call:
    /// apps repeat it for every unanswered call).
    fn r#frozenBinderTransactionDetected(
        &self,
        _debug_pid: i32,
        _code: i32,
        _flags: i32,
        _err: i32,
    ) -> binder::Result<()> {
        atl_diag::answered("IActivityManager", "frozenBinderTransactionDetected");
        Ok(())
    }

    /// ActivityManagerService.getRunningAppProcesses: the attached processes the caller may see (running_processes), each with its state's importance and processState (ProcessList.fillInProcMemInfoLOSP :4183-4205). Not enforced: enforceNotIsolatedCaller (no isolated uids).
    fn r#getRunningAppProcesses(
        &self,
    ) -> binder::Result<Option<Vec<Option<ActivityManager_RunningAppProcessInfo>>>> {
        let uid = ThreadState::get_calling_uid();
        let caller = running_processes::Caller {
            uid,
            all_users: self
                .inner
                .holds(uid, "android.permission.INTERACT_ACROSS_USERS_FULL"),
            all_uids: self.inner.holds(uid, "android.permission.REAL_GET_TASKS"),
        };
        let calling_pid = ThreadState::get_calling_pid();
        let st = self.inner.state();
        let procs = st.processes.iter().filter_map(|r| {
            let a = r.attach.bound()?;
            Some(running_processes::RunningProcess {
                process_name: &r.process_name,
                package: &r.package,
                uid: r.uid,
                pid: running_processes::pid_seen_by(r.pid, a.program_pid, calling_pid),
                state: uid_state::process_state(&self.inner.holdings_locked(&st, r)),
            })
        });
        Ok(running_processes::visible(procs, &caller).map(|list| {
            list.into_iter()
                .map(|p| {
                    Some(ActivityManager_RunningAppProcessInfo {
                        process_name: Some(p.process_name.to_owned()),
                        pid: p.pid,
                        uid: p.uid as i32,
                        pkg_list: Some(vec![Some(p.package.to_owned())]),
                        importance: running_processes::importance(p.state),
                        process_state: p.state as i32,
                        ..Default::default()
                    })
                })
                .collect()
        }))
    }

    /// ActivityManagerService.attachApplication:4852 -> attachApplicationLocked:4517: a null thread is a SecurityException; the app is the process this service started (:4540-4563: found by
    /// pid, whose uid and startSeq must match, else the pending start of that startSeq and uid); with none the process is dropped (:4566-4580: killed). Then bindApplication (:4754) of its package,
    /// with the instrumentation, if one is to run in it (:4682-4761).
    fn r#attachApplication(
        &self,
        thread: Option<&Strong<dyn IApplicationThread>>,
        start_seq: i64,
    ) -> binder::Result<()> {
        let Some(thread) = thread else {
            return Err(security("Invalid application interface"));
        };
        Inner::attach_application(
            &self.inner,
            ThreadState::get_calling_pid(),
            ThreadState::get_calling_uid(),
            thread,
            start_seq,
        )
    }

    /// ActivityManagerService.finishAttachApplication:4995 -> finishAttachApplicationInner:4865: the attached app of the caller's pid with the same uid and startSeq (:4874), else
    /// dropped (:4877-4892, killed); then the ActivityTaskManager attach (:4905-4909 -> realStartActivityLocked) schedules the launch transaction of the activity it was started for, if any: LaunchActivityItem, then ResumeActivityItem.
    fn r#finishAttachApplication(&self, start_seq: i64, _on_create_ns: i64) -> binder::Result<()> {
        let inner = &self.inner;
        let pid = ThreadState::get_calling_pid();
        let uid = ThreadState::get_calling_uid();
        let st = inner.state();
        let Some(rec) = st.processes.iter().find(|r| {
            r.pid == pid && r.uid == uid && r.start_seq == start_seq && r.attach.is_bound()
        }) else {
            log(format_args!(
                "Mismatched or missing ProcessRecord: pid {pid}, uid {uid}, startSeq {start_seq}"
            ));
            drop(st);
            inner.kill(&[pid]);
            return Ok(());
        };
        let (package, launch, seq) = (rec.package.clone(), rec.launch_activity, rec.start_seq);
        let mut st = st;
        // D2 clause 2: a package's first process start of the run gets its boot broadcasts ahead of its first activity: the launch waits for BOOT's final result (Timer::HeldLaunch)
        // the activities that wait for this process (the launcher's, a start's) are held behind the boot broadcasts; a process none waits for is registered at once
        let waits = launch || inner.atm.waits(pid);
        let boot = inner.first_start_boot_locked(&mut st, &package, waits.then_some(seq));
        drop(st);
        if !(boot && waits) {
            inner.attach_activities(seq);
        }
        let mut st = inner.state();
        if let Some(r) = st.processes.iter_mut().find(|r| r.pid == pid) {
            r.attach_finished = true;
        }
        // :4933 mBroadcastQueue.onApplicationAttachedLocked, after the activity attach: the process's queue resumes (broadcasts_am.rs)
        inner.process_attached_locked(&mut st, pid);
        // the deliveries that were waiting for it left the pending hold: the headless grace restarts from here
        inner.touch_all_locked(&mut st);
        // :4921 mServices.attachApplicationLocked: the services that waited for this process start (their order against the broadcasts is no app's concern: separate senders, as in AOSP)
        inner.services_attached(&mut st, pid);
        drop(st);
        Ok(())
    }

    /// bindService (the greylisted form) -> bindServiceInstance without an instance name.
    fn r#bindService(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        token: Option<&SpIBinder>,
        service: Option<&Intent>,
        resolved_type: Option<&str>,
        connection: Option<&Strong<dyn IServiceConnection>>,
        flags: i64,
        calling_package: Option<&str>,
        user_id: i32,
    ) -> binder::Result<i32> {
        self.r#bindServiceInstance(
            caller,
            token,
            service,
            resolved_type,
            connection,
            flags,
            None,
            calling_package,
            user_id,
        )
    }

    /// ActivityManagerService.bindServiceInstance -> ActiveServices.bindServiceLocked: the caller must be an attached app (SecurityException "Unable to find app for caller"), then the lookup,
    /// checkComponentPermission and the binding rules (active_services.rs, service_records.rs). ContextImpl turns -1 into SecurityException and 0 into a false bindService.
    fn r#bindServiceInstance(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        _token: Option<&SpIBinder>,
        service: Option<&Intent>,
        _resolved_type: Option<&str>,
        connection: Option<&Strong<dyn IServiceConnection>>,
        flags: i64,
        instance_name: Option<&str>,
        _calling_package: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<i32> {
        let inner = &self.inner;
        let uid = ThreadState::get_calling_uid();
        let mut st = inner.state();
        let client = caller.and_then(|c| Inner::record_for_thread(&st, c));
        let Some(client_pid) = client else {
            return Err(security(&format!(
                "Unable to find app for caller (pid={}) when binding service",
                ThreadState::get_calling_pid()
            )));
        };
        let (Some(intent), Some(conn)) = (service, connection) else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("bindService: null service or connection"),
            ));
        };
        if instance_name.is_some() {
            atl_diag::answered(AM, "bindServiceInstance: instanceName ignored");
        }
        Ok(inner
            .bind_service_locked(&mut st, client_pid, uid, intent, conn.clone(), flags)
            .code())
    }

    /// ActiveServices.unbindServiceLocked: false when the connection has no bindings.
    fn r#unbindService(
        &self,
        connection: Option<&Strong<dyn IServiceConnection>>,
    ) -> binder::Result<bool> {
        let Some(conn) = connection else {
            return Ok(false);
        };
        let mut st = self.inner.state();
        Ok(self.inner.unbind_service_locked(&mut st, conn.clone()))
    }

    /// ActiveServices.publishServiceLocked: the service's onBind result reaches the binding's connections. A null token is IllegalArgumentException ("Invalid service token").
    /// A token of no current record is ignored: AOSP's token is the ServiceRecord itself, so a publish that arrives after the service was brought down (its last client unbound while onBind ran)
    /// finds no binding and does nothing. A forged token, which AOSP refuses, is ignored too: the services keep no record of tokens they minted once the record is gone.
    fn r#publishService(
        &self,
        token: Option<&SpIBinder>,
        intent: Option<&Intent>,
        service: Option<&SpIBinder>,
    ) -> binder::Result<()> {
        let (Some(token), Some(intent)) = (token, intent) else {
            return Err(illegal_argument("Invalid service token"));
        };
        let inner = &self.inner;
        let mut st = inner.state();
        let mut calls = Vec::new();
        if !st.services.publish(
            token,
            &intent_key(intent, None),
            service.cloned(),
            &mut calls,
        ) {
            atl_diag::answered(AM, "publishService: service already brought down (ignored)");
        }
        inner.service_calls.post(calls);
        Ok(())
    }

    /// ActiveServices.unbindFinishedLocked: onUnbind returned true.
    fn r#unbindFinished(
        &self,
        token: Option<&SpIBinder>,
        service: Option<&Intent>,
    ) -> binder::Result<()> {
        let (Some(token), Some(intent)) = (token, service) else {
            return Err(illegal_argument("Invalid service token"));
        };
        let inner = &self.inner;
        let mut st = inner.state();
        let mut calls = Vec::new();
        st.services
            .unbind_finished(token, &intent_key(intent, None), &mut calls);
        inner.service_calls.post(calls);
        Ok(())
    }

    /// ActivityManagerService.startService -> ActiveServices.startServiceLocked (active_services.rs). A caller that names an app must be an attached one
    /// (SecurityException). The answer is the ComponentName ContextImpl reads: the service's own, the `!` / `?` / `!!` sentinels, or null for no such service.
    /// `require_foreground` (startForegroundService): the wait for startForeground is the service's (service_records.rs, armed at the delivery).
    fn r#startService(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        service: Option<&Intent>,
        _resolved_type: Option<&str>,
        require_foreground: bool,
        _calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<Option<ComponentName>> {
        let uid = ThreadState::get_calling_uid();
        let Some(service) = service else {
            return Ok(None);
        };
        let inner = &self.inner;
        let mut st = inner.state();
        let caller_fg = match caller {
            None => true,
            Some(c) => {
                let Some(pid) = Inner::record_for_thread(&st, c) else {
                    return Err(security(&format!(
                        "Unable to find app for caller (pid={}) when starting service",
                        ThreadState::get_calling_pid()
                    )));
                };
                inner.atm.hosts_activity(pid)
            }
        };
        Ok(inner.start_service_locked(&mut st, uid, caller_fg, service, require_foreground))
    }

    /// ActivityManagerService.stopService -> ActiveServices.stopServiceLocked: 1 the service's start was dropped, 0 no such service, -1 a refused permission
    /// (ContextImpl throws SecurityException on -1 and returns `res != 0`).
    fn r#stopService(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        service: Option<&Intent>,
        _resolved_type: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<i32> {
        let uid = ThreadState::get_calling_uid();
        let inner = &self.inner;
        let mut st = inner.state();
        if let Some(c) = caller
            && Inner::record_for_thread(&st, c).is_none()
        {
            return Err(security(&format!(
                "Unable to find app for caller (pid={}) when stopping service",
                ThreadState::get_calling_pid()
            )));
        }
        let Some(service) = service else {
            return Ok(0);
        };
        Ok(inner.stop_service_locked(&mut st, uid, service))
    }

    /// ActivityManagerService.stopServiceToken -> ActiveServices.stopServiceTokenLocked (stopSelf): true when the service stopped.
    fn r#stopServiceToken(
        &self,
        class_name: Option<&ComponentName>,
        token: Option<&SpIBinder>,
        start_id: i32,
    ) -> binder::Result<bool> {
        let Some(token) = token else {
            return Ok(false);
        };
        let mut st = self.inner.state();
        Ok(self
            .inner
            .stop_self_locked(&mut st, class_name, token, start_id))
    }

    /// ActivityManagerService.setServiceForeground -> ActiveServices.setServiceForegroundLocked (active_services.rs): the checks and the state under the lock; the notification
    /// is posted (or an old one cancelled) after the lock is released. An unknown service is a silent no-op, as AOSP's findServiceLocked.
    fn r#setServiceForeground(
        &self,
        class_name: Option<&ComponentName>,
        token: Option<&SpIBinder>,
        id: i32,
        notification: Option<&Notification>,
        flags: i32,
        foreground_service_type: i32,
    ) -> binder::Result<()> {
        let inner = &self.inner;
        let posting = {
            let mut st = inner.state();
            inner.set_service_foreground_locked(
                &mut st,
                class_name,
                token,
                id,
                notification,
                flags,
                foreground_service_type,
            )?
        };
        if let Some(p) = posting {
            inner.notices.post(p.uid, &p.package, p.id, &p.notification);
        }
        Ok(())
    }

    /// ActivityManagerService.getForegroundServiceType -> ActiveServices.getForegroundServiceTypeLocked: the type of the named service while it is foreground, else NONE.
    fn r#getForegroundServiceType(
        &self,
        class_name: Option<&ComponentName>,
        token: Option<&SpIBinder>,
    ) -> binder::Result<i32> {
        let st = self.inner.state();
        Ok(self
            .inner
            .foreground_service_type_locked(&st, class_name, token))
    }

    /// serviceDoneExecuting (oneway): the app finished a scheduled service call (ActiveServices.serviceDoneExecutingLocked, active_services.rs).
    fn r#serviceDoneExecuting(
        &self,
        token: Option<&SpIBinder>,
        kind: i32,
        start_id: i32,
        res: i32,
        _intent: Option<&Intent>,
    ) -> binder::Result<()> {
        let mut st = self.inner.state();
        self.inner
            .service_done_executing_locked(&mut st, token, kind, start_id, res)
    }

    /// ActivityManagerService.getContentProvider:7074 -> ContentProviderHelper.getContentProvider:134: a null caller is a SecurityException (:137-141), as is a callingPackage not
    /// of the caller's uid (:145-149); then the provider of `name`, or null when none (getContentProviderImpl, [`Inner::content_provider_locked`]).
    fn r#getContentProvider(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        calling_package: Option<&str>,
        name: Option<&str>,
        _user: i32,
        stable: bool,
    ) -> binder::Result<Option<ContentProviderHolder>> {
        let Some(caller) = caller else {
            return Err(security(&format!(
                "null IApplicationThread when getting content provider {name:?}"
            )));
        };
        let uid = ThreadState::get_calling_uid();
        if let Some(pkg) = calling_package {
            let packages = self.inner.packages.snapshot();
            let owns = packages
                .by_name(pkg)
                .is_some_and(|p| permission::app_id(p.uid) == permission::app_id(uid));
            if !owns && !permission::is_system_or_root(uid) {
                return Err(security(&format!(
                    "Given calling package {pkg} does not match caller's uid {uid}"
                )));
            }
        }
        let Some(name) = name else {
            return Ok(None);
        };
        let mut st = self.inner.state();
        self.inner
            .content_provider_locked(&mut st, caller, uid, name, stable)
    }

    /// ContentProviderHelper.refContentProvider:898: false = the provider is dead.
    fn r#refContentProvider(
        &self,
        connection: Option<&SpIBinder>,
        stable: i32,
        unstable: i32,
    ) -> binder::Result<bool> {
        let mut st = self.inner.state();
        st.provider_connections.adjust(connection, stable, unstable)
    }

    /// ContentProviderHelper.removeContentProvider:825: one reference less, the last one after a delay.
    fn r#removeContentProvider(
        &self,
        connection: Option<&SpIBinder>,
        stable: bool,
    ) -> binder::Result<()> {
        let mut st = self.inner.state();
        if let provider_connections::Release::Later(connection) =
            st.provider_connections.release(connection, stable)?
        {
            st.provider_releases += 1;
            let timer = Timer::ProviderRelease {
                connection,
                stable,
                seq: st.provider_releases,
            };
            let at = self.inner.now_ms() + provider_connections::REMOVE_DELAY_MS;
            self.inner.arm(timer, at);
        }
        Ok(())
    }

    /// ContentProviderHelper.unstableProviderDied:922: the client saw its provider die before the services did. Believed only when the provider no longer answers a ping; then its process has died.
    fn r#unstableProviderDied(&self, connection: Option<&SpIBinder>) -> binder::Result<()> {
        let published = {
            let mut st = self.inner.state();
            let key = st.provider_connections.provider_of(connection)?;
            st.providers
                .iter()
                .find(|r| r.key() == key)
                .and_then(|r| Some((r.provider.clone()?, r.pid?)))
        };
        if let Some((mut provider, pid)) = published
            && provider.ping_binder().is_err()
        {
            self.inner.app_died(pid, None);
        }
        Ok(())
    }

    /// ContentProviderHelper.publishContentProviders:731: an unknown caller is a SecurityException (:742); each holder whose provider a caller asked for (mProviderMap's record of the
    /// caller's package and class, :750-760) gets its binder and the publishing pid, and its waiters notifyContentProviderPublishStatus (:780-790, sent after the lock). A holder nobody asked for
    /// yet is recorded too (the process publishes all its providers at bind; a later getContentProvider must find it published, not wait).
    fn r#publishContentProviders(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        providers: Option<&[Option<ContentProviderHolder>]>,
    ) -> binder::Result<()> {
        let mut st = self.inner.state();
        let Some(pid) = caller.and_then(|t| Inner::record_for_thread(&st, t)) else {
            return Err(security(
                "Unable to find app for caller when publishing content providers",
            ));
        };
        let Some(proc) = st.processes.iter().find(|r| r.pid == pid) else {
            return Err(security(
                "Unable to find app for caller when publishing content providers",
            ));
        };
        let (package, process) = (proc.package.clone(), proc.process_name.clone());
        let mut sends = Vec::new();
        for h in providers.into_iter().flatten().flatten() {
            let Some(binder) = h.provider.clone() else {
                continue;
            };
            let class = h.info.component.item.name.clone().unwrap_or_default();
            let i = match st
                .providers
                .iter()
                .position(|r| r.package == package && r.class == class)
            {
                Some(i) => i,
                None => {
                    st.providers.push(ProviderRecord {
                        package: package.clone(),
                        class,
                        process: process.clone(),
                        info: h.info.clone(),
                        provider: None,
                        pid: None,
                        waiters: Vec::new(),
                    });
                    st.providers.len() - 1
                }
            };
            let r = &mut st.providers[i];
            r.provider = Some(binder);
            r.pid = Some(pid);
            let holder = r.holder();
            let key = r.key();
            let auth = r.info.authority.clone().unwrap_or_default();
            for w in std::mem::take(&mut r.waiters) {
                // each waiter's own connection (onProviderPublishStatusLocked :196-205)
                let mut holder = holder.clone();
                holder.connection = Inner::record_for_thread(&st, &w)
                    .and_then(|client| st.provider_connections.token_of(&key, client));
                sends.push((w, holder, auth.clone()));
            }
        }
        drop(st);
        atl_diag::answered(AM, "publishContentProviders");
        for (w, holder, auth) in sends {
            if let Err(e) =
                w.r#notifyContentProviderPublishStatus(Some(&holder), Some(&auth), 0, true)
            {
                log(format_args!(
                    "notifyContentProviderPublishStatus {auth}: {e}"
                ));
            }
        }
        Ok(())
    }

    /// ActivityManagerService.startInstrumentation (:14452-14644), user 0 only. The PackageManager lookups (:14472-14500) read the same package table the PackageManager service answers from.
    /// Not modelled, each counted when asked for: no-restart (:14639 instrumentWithoutRestart), the SDK sandbox flags (:14566), a target process list other than the default process
    /// (:14589-14596; the first listed process is started, the instrumentation does not follow into the others). Not enforced: enforceNotIsolatedCaller (:14456, no isolated uids),
    /// the DISABLE_HIDDEN_API_CHECKS permission (:14551-14563: the flags change nothing, ART's hidden API enforcement is off), the app op for DISABLE_ISOLATED_STORAGE (:14633).
    /// Not modelled: the signature check between the instrumentation and its target (:14503-14523: checkSignatures, then a SecurityException unless root on a debuggable build).
    fn r#startInstrumentation(
        &self,
        class_name: Option<&ComponentName>,
        _profile_file: Option<&str>,
        flags: i32,
        arguments: Option<&Bundle>,
        watcher: Option<&Strong<dyn IInstrumentationWatcher>>,
        connection: Option<&Strong<dyn IUiAutomationConnection>>,
        user_id: i32,
        _abi_override: Option<&str>,
    ) -> binder::Result<bool> {
        let inner = &self.inner;
        let Some(class_name) = class_name else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("startInstrumentation: null className"),
            ));
        };
        let calling_uid = ThreadState::get_calling_uid();
        // UserController.handleIncomingUser (:14459): the current user is user 0; no other user exists
        if user_id != USER_CURRENT && user_id != USER_SYSTEM {
            return Err(security(&format!(
                "Call from pid {} to user {user_id}: no such user",
                ThreadState::get_calling_pid()
            )));
        }
        // :14462-14464 refuse possible leaked file descriptors
        if arguments.is_some_and(Bundle::has_file_descriptors) {
            return Err(illegal_argument("File descriptors passed in Bundle"));
        }
        let no_restart = flags & INSTR_FLAG_NO_RESTART != 0;
        if flags & INSTR_FLAG_NO_RESTART != 0 {
            // unimplemented sub-cases: the reply hook counts startInstrumentation `unimplemented` with the cause
            atl_diag::set_cause("INSTR_FLAG_NO_RESTART");
            return Err(binder::StatusCode::UNKNOWN_TRANSACTION.into());
        }
        if flags >> 5 != 0 {
            atl_diag::set_cause("INSTR_FLAG_INSTRUMENT_SDK_SANDBOX");
            return Err(binder::StatusCode::UNKNOWN_TRANSACTION.into());
        }
        for (flag, what) in [
            (
                INSTR_FLAG_DISABLE_HIDDEN_API_CHECKS,
                "INSTR_FLAG_DISABLE_HIDDEN_API_CHECKS",
            ),
            (
                INSTR_FLAG_DISABLE_TEST_API_CHECKS,
                "INSTR_FLAG_DISABLE_TEST_API_CHECKS",
            ),
            (
                INSTR_FLAG_DISABLE_ISOLATED_STORAGE,
                "INSTR_FLAG_DISABLE_ISOLATED_STORAGE",
            ),
            (
                INSTR_FLAG_ALWAYS_CHECK_SIGNATURE,
                "INSTR_FLAG_ALWAYS_CHECK_SIGNATURE",
            ),
        ] {
            if flags & flag != 0 {
                atl_diag::answered(AM, &format!("startInstrumentation ({what} ignored)"));
            }
        }

        let mut st = inner.state();
        // :14472-14486 getInstrumentationInfoAsUser, getApplicationInfo of its target
        let packages = inner.packages.snapshot();
        let Some((_, decl)) = packages.instrumentation(&class_name.package, &class_name.class)
        else {
            inner.report_start_failure(
                watcher,
                class_name,
                &format!(
                    "Unable to find instrumentation info for: {}/{}",
                    class_name.package, class_name.class
                ),
            );
            return Ok(false);
        };
        let target_package = decl.target_package.as_deref().unwrap_or_default();
        let Some(target) = packages.by_name(target_package) else {
            inner.report_start_failure(
                watcher,
                class_name,
                &format!("Unable to find instrumentation target package: {target_package}"),
            );
            return Ok(false);
        };
        // :14513 (BUILD IS_DEBUGGABLE false): only root, shell and the system uid start an instrumentation, else one already running instrumentation does (hasActiveInstrumentationLocked(callingPid))
        let calling_pid = ThreadState::get_calling_pid();
        let from_instrumentation = st
            .processes
            .iter()
            .any(|r| r.pid == calling_pid && r.instr.is_some());
        if ![ROOT_UID, SHELL_UID, SYSTEM_UID].contains(&calling_uid) && !from_instrumentation {
            let msg = format!(
                "Permission Denial: instrumentation test {}/{} from pid={calling_pid}, uid={calling_uid}, pkgName={} not allowed because it's not started from SHELL",
                class_name.package,
                class_name.class,
                packages
                    .by_app_id(permission::app_id(calling_uid))
                    .next()
                    .map_or("null", |p| p.name())
            );
            inner.report_start_failure(watcher, class_name, &msg);
            return Err(security(&msg));
        }
        // :14583-14596 targetProcesses: null = the application's process, "*" = every process of the package, else a comma list whose first is the one started
        let default_process = match decl.target_processes.as_deref() {
            None => target.process_name().to_owned(),
            Some("*") => {
                atl_diag::answered(AM, "startInstrumentation (targetProcesses=*)");
                target.process_name().to_owned()
            }
            Some(list) => {
                let mut names = list.split(',');
                let first = names.next().unwrap_or_default().to_owned();
                if names.next().is_some() {
                    atl_diag::answered(AM, "startInstrumentation (more than one target process)");
                }
                first
            }
        };
        let instr = ActiveInstrumentation {
            class: class_name.clone(),
            target_package: target.name().to_owned(),
            arguments: arguments.cloned(),
            watcher: watcher.cloned(),
            ui_connection: connection.cloned(),
            cur_results: None,
            no_restart,
        };
        // :14613-14622 forceStopPackageLocked of the target, addAppLocked -> startProcessLocked
        let fx = inner.force_stop_package_locked(&mut st, target.name());
        let started =
            inner.start_process_locked(&mut st, target, Some(&default_process), None, Some(instr));
        drop(st);
        inner.deliver(fx);
        started.map_err(|e| illegal_state(&format!("starting {}: {e}", target.name())))?;
        Ok(true)
    }

    /// ActivityManagerService.addInstrumentationResults (:14831-14850): the results of the instrumentation running in `target`'s process join its current results (:14815-14829, putAll); a process with no
    /// instrumentation is logged and ignored. A results Bundle with a file descriptor is refused first (:14834-14836, IllegalArgumentException).
    fn r#addInstrumentationResults(
        &self,
        target: Option<&Strong<dyn IApplicationThread>>,
        results: Option<&Bundle>,
    ) -> binder::Result<()> {
        if results.is_some_and(Bundle::has_file_descriptors) {
            return Err(illegal_argument("File descriptors passed in Intent"));
        }
        let mut st = self.inner.state();
        let Some(pid) = target.and_then(|t| Inner::record_for_thread(&st, t)) else {
            log(format_args!(
                "addInstrumentationResults: no app for the thread"
            ));
            return Ok(());
        };
        let Some(instr) = st
            .processes
            .iter_mut()
            .find(|r| r.pid == pid)
            .and_then(|r| r.instr.as_mut())
        else {
            log(format_args!(
                "finishInstrumentation called on non-instrumented: pid {pid}"
            ));
            return Ok(());
        };
        if let Some(results) = results {
            match &mut instr.cur_results {
                None => instr.cur_results = Some(results.clone()),
                Some(cur) => cur.put_all(results).map_err(|e| {
                    illegal_state(&format!("instrumentation results not merged: {e:?}"))
                })?,
            }
        }
        Ok(())
    }

    /// ActivityManagerService.finishInstrumentation (:14917-14932) -> finishInstrumentationLocked: the final report goes to the watcher, and the instrumented package is stopped
    /// (killed through the process control) unless it was started with no-restart. Results with a file descriptor are refused first (:14921-14923, IllegalArgumentException).
    fn r#finishInstrumentation(
        &self,
        target: Option<&Strong<dyn IApplicationThread>>,
        result_code: i32,
        results: Option<&Bundle>,
    ) -> binder::Result<()> {
        if results.is_some_and(Bundle::has_file_descriptors) {
            return Err(illegal_argument("File descriptors passed in Intent"));
        }
        let inner = &self.inner;
        let fx = {
            let mut st = inner.state();
            let Some(pid) = target.and_then(|t| Inner::record_for_thread(&st, t)) else {
                log(format_args!("finishInstrumentation: no app for the thread"));
                return Ok(());
            };
            inner.finish_instrumentation_locked(&mut st, pid, result_code, results.cloned())
        };
        inner.deliver(fx);
        Ok(())
    }

    /// getIntentSenderWithFeature (:5467-5581), the caller owning the record. AOSP's order: the intents (:5492-5541), the owner's package (:5559-5572), then getIntentSender (PendingIntentController.java:120), whose records are pending_intent.rs. The activity-result kind goes to ActivityTaskManager (:5574): counted, not modelled.
    /// bOptions are send-time data here, not part of the key. The user is the key's only: one user.
    #[allow(clippy::too_many_arguments)]
    fn r#getIntentSenderWithFeature(
        &self,
        kind: i32,
        package: Option<&str>,
        feature_id: Option<&str>,
        token: Option<&SpIBinder>,
        result_who: Option<&str>,
        request_code: i32,
        intents: Option<&[Option<Intent>]>,
        resolved_types: Option<&[Option<String>]>,
        flags: i32,
        _options: Option<&Bundle>,
        user_id: i32,
    ) -> binder::Result<Option<Strong<dyn IIntentSender>>> {
        let uid = ThreadState::get_calling_uid();
        let package = package.unwrap_or_default();
        let packages = self.inner.packages.snapshot();
        if let Some(intents) = intents {
            if intents.is_empty() {
                return Err(illegal_argument("Intents array length must be >= 1"));
            }
            // CompatChanges.isChangeEnabled of the named package; an unknown one gets the change's default, enabled
            let target_sdk = packages
                .by_name(package)
                .map(|p| p.app().target_sdk_version);
            for intent in intents.iter().flatten() {
                if kind == pending_intent::INTENT_SENDER_BROADCAST
                    && intent.flags & FLAG_RECEIVER_BOOT_UPGRADE != 0
                {
                    return Err(illegal_argument(
                        "Can't use FLAG_RECEIVER_BOOT_UPGRADE here",
                    ));
                }
                if let Some(msg) = pending_intent::refuse_mutable_implicit(
                    kind, flags, intent, package, target_sdk,
                ) {
                    return Err(illegal_argument(&msg));
                }
            }
            if resolved_types.is_some_and(|t| t.len() != intents.len()) {
                return Err(illegal_argument(
                    "Intent array length does not match resolvedTypes length",
                ));
            }
        }
        let owned = permission::is_system_or_root(uid) || packages.is_same_app(package, uid);
        if !owned {
            return Err(security(&format!(
                "Permission Denial: getIntentSender() from uid={uid} is not allowed to send as package {package}"
            )));
        }
        if kind == pending_intent::INTENT_SENDER_ACTIVITY_RESULT {
            atl_diag::set_cause("activity result");
            return Err(binder::StatusCode::UNKNOWN_TRANSACTION.into());
        }
        let request = intents.and_then(|v| v.last()).and_then(Option::as_ref);
        let resolved = resolved_types
            .and_then(|v| v.last())
            .and_then(Option::as_deref);
        let key = Key {
            r#type: kind,
            package: package.to_owned(),
            feature_id: feature_id.map(str::to_owned),
            activity: token.cloned(),
            who: result_who.map(str::to_owned),
            request_code,
            intent: request.map(|i| intent_key(i, None)),
            resolved_type: resolved.map(str::to_owned),
            flags: 0,
            user_id,
        };
        let request = intents
            .and_then(|list| list.last())
            .and_then(|last| last.clone());
        let sender = self.inner.pending.get_or_create(
            key,
            uid,
            flags,
            request,
            intents.map_or(1, <[_]>::len),
        )?;
        atl_diag::answered(AM, "getIntentSenderWithFeature");
        Ok(sender)
    }

    /// PendingIntent.send of an app ([`PendingIntents::send_with_result`]).
    fn r#sendIntentSender(
        &self,
        _caller: Option<&Strong<dyn IApplicationThread>>,
        target: Option<&Strong<dyn IIntentSender>>,
        allowlist_token: Option<&SpIBinder>,
        code: i32,
        intent: Option<&Intent>,
        resolved_type: Option<&str>,
        finished: Option<&Strong<dyn IIntentReceiver>>,
        required_permission: Option<&str>,
        options: Option<&Bundle>,
    ) -> binder::Result<i32> {
        let Some(target) = target else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("sendIntentSender: null IIntentSender"),
            ));
        };
        self.inner.pending.send_with_result(
            target,
            pending_intent::SendRequest {
                code,
                intent,
                resolved_type,
                allowlist_token,
                finished,
                required_permission,
                options,
            },
        )
    }

    /// getInfoForIntentSender (ActivityManagerService.java:5685-5701): a record this service holds reports its key's package and FLAG_IMMUTABLE, its creator uid and its type; any other sender
    /// (null, or not a record here) null / INVALID_UID / false / INTENT_SENDER_UNKNOWN. Not modelled: package visibility (filterAppAccess), so the package and uid are never filtered.
    fn r#getInfoForIntentSender(
        &self,
        sender: Option<&Strong<dyn IIntentSender>>,
    ) -> binder::Result<Option<ActivityManager_PendingIntentInfo>> {
        let record = sender.and_then(|s| self.inner.pending.info(&s.as_binder()));
        let info = match record {
            Some(r) => {
                atl_diag::answered(AM, "getInfoForIntentSender");
                ActivityManager_PendingIntentInfo {
                    creator_package: Some(r.package),
                    creator_uid: r.uid as i32,
                    immutable: r.flags & pending_intent::FLAG_IMMUTABLE != 0,
                    intent_sender_type: r.r#type,
                }
            }
            None => {
                atl_diag::answered(
                    AM,
                    "getInfoForIntentSender (no PendingIntent of this service)",
                );
                ActivityManager_PendingIntentInfo {
                    creator_package: None,
                    creator_uid: permission::INVALID_UID,
                    immutable: false,
                    intent_sender_type: pending_intent::INTENT_SENDER_UNKNOWN,
                }
            }
        };
        Ok(Some(info))
    }

    /// cancelIntentSender (:5668 -> PendingIntentController.java:262-283): a record this service holds, cancelled by its creator's app id (AOSP compares the package's uid, :269-271). Any other sender: nothing (:263-264).
    fn r#cancelIntentSender(
        &self,
        sender: Option<&Strong<dyn IIntentSender>>,
    ) -> binder::Result<()> {
        let Some(sender) = sender else {
            return Ok(());
        };
        let binder = sender.as_binder();
        let Some(owner) = self.inner.pending.info(&binder).map(|r| r.uid) else {
            atl_diag::answered(AM, "cancelIntentSender (no PendingIntent of this service)");
            return Ok(());
        };
        let uid = ThreadState::get_calling_uid();
        if permission::app_id(owner) != permission::app_id(uid) {
            return Err(security(&format!(
                "Permission Denial: cancelIntentSender() from uid={uid} is not allowed to cancel the PendingIntent of uid={owner}"
            )));
        }
        self.inner.pending.cancel(&binder);
        atl_diag::answered(AM, "cancelIntentSender");
        Ok(())
    }

    /// ActivityManagerService.broadcastIntentWithFeature:14402 -> BroadcastController.broadcastIntentWithFeature:710-754: the Intent is verified as verifyBroadcastLocked does (:1878-1917: a null
    /// Intent is a NullPointerException (`intent.getFlags()`), a file descriptor in the extras and FLAG_RECEIVER_BOOT_UPGRADE are IllegalArgumentExceptions, FLAG_RECEIVER_FROM_SHELL is dropped
    /// unless the caller is root or shell), then broadcastIntentLocked: the sender check (:1031-1093, broadcast::sender_check: a protected action from a non-system caller is a SecurityException),
    /// a sticky is checked and stored (:1415-1495), an explicit component reaches its manifest receiver (:1516-1518, unless FLAG_RECEIVER_REGISTERED_ONLY), an intent without one the matching registered
    /// receivers (:1520-1545); each passes BroadcastSkipPolicy (broadcast.rs) and is queued for its process (BroadcastQueueImpl, broadcast_queue.rs). Result BROADCAST_SUCCESS.
    /// Not modelled, each counted when used: ordered delivery and `resultTo` (P2: sent unordered, no result), implicit manifest receivers (P2). Not modelled: the isolated-caller check (:715), the options
    /// Bundle, excluded permissions / packages, app ops.
    fn r#broadcastIntentWithFeature(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        _calling_feature_id: Option<&str>,
        intent: Option<&Intent>,
        resolved_type: Option<&str>,
        result_to: Option<&Strong<dyn IIntentReceiver>>,
        result_code: i32,
        result_data: Option<&str>,
        result_extras: Option<&Bundle>,
        required_permissions: Option<&[Option<String>]>,
        _excluded_permissions: Option<&[Option<String>]>,
        _excluded_packages: Option<&[Option<String>]>,
        _app_op: i32,
        _options: Option<&Bundle>,
        serialized: bool,
        sticky: bool,
        user_id: i32,
    ) -> binder::Result<i32> {
        // null stays None: a null requiredPermissions is not an empty list (isSignaturePerm, BroadcastSkipPolicy :680-684)
        let required: Option<Vec<String>> =
            required_permissions.map(|list| list.iter().flatten().cloned().collect());
        self.broadcast_from_caller(
            (
                ThreadState::get_calling_pid(),
                ThreadState::get_calling_uid(),
            ),
            self.inner.caller_app(caller),
            intent,
            resolved_type,
            serialized || result_to.is_some(),
            required.as_deref(),
            (
                result_code,
                result_data.map(str::to_owned),
                result_extras.cloned(),
            ),
            sticky,
            user_id,
            result_to.map(|handle| ReceiverHandle::Binder(handle.clone())),
        )
    }

    /// BroadcastController.unbroadcastIntent:1756-1790: the caller needs BROADCAST_STICKY (:1766-1772, SecurityException), then the sticky with an equal Intent (filterEquals) goes.
    fn r#unbroadcastIntent(
        &self,
        _caller: Option<&Strong<dyn IApplicationThread>>,
        intent: Option<&Intent>,
        user_id: i32,
    ) -> binder::Result<()> {
        let pid = ThreadState::get_calling_pid();
        let uid = ThreadState::get_calling_uid();
        if !self.inner.holds(uid, permission::BROADCAST_STICKY) {
            let msg = format!(
                "Permission Denial: unbroadcastIntent() from pid={pid}, uid={uid} requires {}",
                permission::BROADCAST_STICKY
            );
            log(format_args!("{msg}"));
            return Err(security(&msg));
        }
        let Some(intent) = intent else {
            return Ok(());
        };
        if intent.has_file_descriptors() {
            return Err(illegal_argument("File descriptors passed in Intent"));
        }
        let key = intent_key(intent, None);
        self.inner
            .state()
            .broadcasts
            .remove_sticky(incoming_user(user_id), &key);
        Ok(())
    }

    /// BroadcastController.unregisterReceiver:618 -> unregisterReceiverTraced:647: the receiver's registrations go (no current ordered broadcast exists to finish: P1 has none).
    fn r#unregisterReceiver(
        &self,
        receiver: Option<&Strong<dyn IIntentReceiver>>,
    ) -> binder::Result<()> {
        if let Some(r) = receiver {
            let removed = self
                .inner
                .state()
                .broadcasts
                .unregister(&ReceiverHandle::Binder(r.clone()));
            if !removed {
                atl_diag::answered(AM, "unregisterReceiver: not registered");
            }
        }
        Ok(())
    }

    /// ActivityManagerService.finishReceiver: a receiver reports done with its result (an ordered broadcast passes it on, an abort skips the rest unless NO_ABORT); the
    /// delivery ends and so does the process's hold on it ([`Inner::finish_receiver`]).
    fn r#finishReceiver(
        &self,
        who: Option<&SpIBinder>,
        result_code: i32,
        result_data: Option<&str>,
        map: Option<&Bundle>,
        abort_broadcast: bool,
        _flags: i32,
    ) -> binder::Result<()> {
        let result = Outcome {
            code: result_code,
            data: result_data.map(str::to_owned),
            extras: map.cloned(),
        };
        self.inner.finish_receiver(who, result, abort_broadcast);
        Ok(())
    }

    /// ActivityManagerService.registerReceiverWithFeature -> BroadcastController.registerReceiverWithFeature:249 -> registerReceiverWithFeatureTraced:296: the caller's process is looked up by its thread
    /// (unknown: logged, null, :312-315); a caller package the process does not run is a SecurityException (:316-320; core uids, below 10000, are exempt: UserHandle.isCore). Then the export flags
    /// (:428-472, broadcast::register_export), the matching stickies (:378-395, :474-509), the first of which is returned; a null receiver stops there (the sticky read). Else the registration is kept
    /// (:530-579) and every matching sticky is queued to it as an initial sticky (:582-604); the first one the receiver may see (exported, or the sticky's sender is its uid / system) is returned.
    /// The filter was decoded, so a filter with parts the codec does not model was refused before it got here. Not modelled: instant apps, MAX_RECEIVERS_ALLOWED_PER_APP, priorities.
    fn r#registerReceiverWithFeature(
        &self,
        caller: Option<&Strong<dyn IApplicationThread>>,
        caller_package: Option<&str>,
        _calling_feature_id: Option<&str>,
        _receiver_id: Option<&str>,
        receiver: Option<&Strong<dyn IIntentReceiver>>,
        filter: Option<&IntentFilter>,
        required_permission: Option<&str>,
        user_id: i32,
        flags: i32,
    ) -> binder::Result<Option<Intent>> {
        let inner = &self.inner;
        let mut st = inner.state();
        let Some(rec) = caller
            .and_then(|t| Inner::record_for_thread(&st, t))
            .and_then(|pid| st.processes.iter().find(|r| r.pid == pid))
        else {
            log(format_args!(
                "registerReceiverWithFeature: no app for the caller"
            ));
            return Ok(None);
        };
        if permission::app_id(rec.uid) >= permission::FIRST_APPLICATION_UID
            && caller_package != Some(rec.package.as_str())
        {
            return Err(security(&format!(
                "Given caller package {caller_package:?} is not running in process {}",
                rec.process_name
            )));
        }
        let (pid, uid, package) = (rec.pid, rec.uid, rec.package.clone());
        let Some(filter) = filter else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("registerReceiver: null IntentFilter"),
            ));
        };
        let packages = inner.packages.snapshot();
        let target_sdk = packages
            .by_name(&package)
            .map_or(0, |p| p.app().target_sdk_version);
        let priority = filter.priority;
        let filter = filter_of(filter);
        let only_protected = !filter.actions.is_empty()
            && filter
                .actions
                .iter()
                .all(|a| packages.is_protected_broadcast(Some(a)));
        let exported = broadcast::register_export(
            flags,
            receiver.is_some(),
            target_sdk,
            only_protected,
            &package,
        )
        .map_err(|e| match e {
            ExportRefusal::IllegalArgument(m) => illegal_argument(&m),
            ExportRefusal::Security(m) => {
                log(format_args!("{m}"));
                security(&m)
            }
        })?;
        let user = incoming_user(user_id);
        let stickies = st.broadcasts.stickies(&filter, user);
        let Some(receiver) = receiver else {
            return Ok(stickies.into_iter().next().map(|s| s.intent));
        };
        let bf = BroadcastFilter {
            filter,
            priority,
            package,
            required_permission: required_permission.map(str::to_owned),
            exported,
        };
        let handle = ReceiverHandle::Binder(receiver.clone());
        if !st
            .broadcasts
            .register(handle.clone(), pid, uid, user, bf)
            .map_err(|m| illegal_argument(&m))?
        {
            atl_diag::answered(AM, "registerReceiver: filter already registered");
        }
        let mut first = None;
        for s in stickies {
            if first.is_none()
                && (exported
                    || s.calling_uid == uid
                    || permission::is_system_or_root(s.calling_uid))
            {
                first = Some(s.intent.clone());
            }
            inner.sticky_replay_locked(&mut st, pid, handle.clone(), priority, s.intent);
        }
        drop(st);
        Ok(first)
    }
}

/// The size buckets each activity reported (ActivityRecord.setSizeConfigurations, ActivityClientController.java:333-342), by the activity's token. A report of none forgets the activity's.
#[derive(Default)]
struct ReportedBuckets {
    entries: Mutex<Vec<(SpIBinder, SizeBuckets)>>,
}

/// The parcelable's thresholds, as size_buckets.rs reads them.
fn buckets_of(b: &SizeConfigurationBuckets) -> SizeBuckets {
    SizeBuckets {
        horizontal: b.horizontal.clone(),
        vertical: b.vertical.clone(),
        smallest: b.smallest.clone(),
        screen_layout_size: b.screen_layout_size.clone(),
        screen_layout_long_set: b.screen_layout_long_set,
    }
}

impl ReportedBuckets {
    /// Keeps `buckets` for `token`, replacing what it reported before.
    fn set(&self, token: &SpIBinder, buckets: Option<SizeBuckets>) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(t, _)| t != token);
        if let Some(buckets) = buckets {
            entries.push((token.clone(), buckets));
        }
    }

    /// What `token` reported last; None when it reported none.
    fn get(&self, token: &SpIBinder) -> Option<SizeBuckets> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .find(|(t, _)| t == token)
            .map(|(_, b)| b.clone())
    }
}

/// IActivityClientController, handed to the app in LaunchActivityItem (ActivityTaskSupervisor.java:1028 activityClientController). `buckets` holds what each activity reports. `inner` is weak: Inner owns this binder.
struct ActivityClientController {
    buckets: Arc<ReportedBuckets>,
    inner: Weak<Inner>,
    /// false: onBackPressed sends no requestFinish (`--no-back-finish`, the dialog gate's back sub-gate's deliberate break); a Back then never finishes an activity.
    back_finish: bool,
    /// what an unhandled Back on a launcher root does
    root_back: RootBack,
    /// which Tasks an orientation request reshapes
    orientation_reshape: OrientationReshape,
}

impl ActivityClientController {
    /// `call` (convertToTranslucent / convertFromTranslucent) of the record `token`; false, counted, for none.
    fn set_occludes_parent(&self, call: &str, token: Option<&SpIBinder>, occludes: bool) -> bool {
        let (Some(token), Some(inner)) = (token, self.inner.upgrade()) else {
            atl_diag::answered(ACC, &format!("{call}: no token"));
            return false;
        };
        inner.atm.set_occludes_parent(token, occludes)
    }

    /// The UI agent of the process `task`'s window is in ([`Inner::task_agent`]). Not the binder caller's: onBackPressed is oneway, and a oneway call carries no calling pid.
    fn task_agent(&self, task: TaskId) -> Option<Strong<dyn IUiAgent>> {
        self.inner.upgrade()?.task_agent(task)
    }

    /// The reshape check (desktop_bounds::reshaped_size) of `task` for `input`, an orientation request (`why`: what made it): a due reshape goes to the Task's window as RESIZE. Logged as
    /// `orientation reshape task=<id> <w>x<h> -> <w>x<h> (<why>)`. No Task size or no agent (headless): counted, nothing else.
    fn reshape(&self, inner: &Inner, task: TaskId, input: &ActivityInput, why: &str) {
        let Some(size) = inner.tasks.size(task) else {
            atl_diag::answered(ACC, "orientation reshape: no Task size");
            return;
        };
        let display = inner.tasks.display();
        let area = desktop_bounds::Rect {
            left: 0,
            top: 0,
            right: display.width,
            bottom: display.height,
        };
        let current = (size.width, size.height);
        let Some((width, height)) = reshaped_size(area, current, input, self.orientation_reshape)
        else {
            return;
        };
        if (width, height) == current {
            return;
        }
        log(format_args!(
            "orientation reshape task={} {}x{} -> {width}x{height} ({why})",
            task.raw(),
            size.width,
            size.height
        ));
        // a size-compat Task ignores its window's sizes: it takes the new shape here
        if inner.tasks.kept_dpi(task).is_some()
            && inner.tasks.replace_size(task, TaskSize { width, height })
        {
            inner.task_changed(task);
        }
        let Some(agent) = self.task_agent(task) else {
            atl_diag::answered(ACC, "orientation reshape: no UI agent");
            return;
        };
        atl_diag::answered(ACC, "orientation reshape (window resize asked)");
        if let Err(e) = agent.resize(task.raw(), width, height) {
            log(format_args!("orientation reshape: resize: {e:?}"));
        }
    }

    /// moveActivityTaskToBack of `task`, of the app of `uid`: its window's UI agent minimizes the window (the desktop's "back": the Task stays, behind the others). Logged as `onBackPressed: moveTaskToBack uid=<uid>`.
    /// No agent (headless, or not registered yet): counted, nothing else; the activity stays.
    fn task_to_back(&self, uid: u32, task: TaskId) {
        log(format_args!("onBackPressed: moveTaskToBack uid={uid}"));
        let Some(agent) = self.task_agent(task) else {
            atl_diag::answered(ACC, "onBackPressed: moveTaskToBack, no UI agent");
            return;
        };
        atl_diag::answered(ACC, "onBackPressed: moveTaskToBack");
        if let Err(e) = agent.minimize(task.raw()) {
            log(format_args!("onBackPressed: minimize: {e:?}"));
        }
    }
}

impl ActivityClientController {
    /// An orientation request of a record; `top` is its orientation when the record is its Task's top (the orientation the display turns to), else None. An undeclared display runs the
    /// reshape check as before (`--orientation-reshape`, maintainer option A). A declared display never reshapes (its Task is the display): it turns (Tasks::request_orientation) or keeps.
    fn orientation_request(
        &self,
        inner: &Inner,
        task: TaskId,
        input: &ActivityInput,
        top: Option<i32>,
        why: &str,
    ) {
        if inner.tasks.full_display().is_none() {
            self.reshape(inner, task, input, why);
            return;
        }
        if let Some(orientation) = top {
            inner.display_turned(inner.tasks.request_orientation(orientation, why), why);
        }
    }

    /// getCallingRecord's (package, class) for `token`; None for no token, no services, or no owed result.
    fn calling(&self, token: Option<&SpIBinder>) -> Option<(String, String)> {
        self.inner.upgrade()?.atm.calling(token?)
    }
}

impl Interface for ActivityClientController {}

impl IActivityClientController for ActivityClientController {
    /// ActivityClientController.activityResumed:200-206 -> ActivityRecord.activityResumedLocked:6173, which finds the record by token, then clears its saved state, sets its splash-exit
    /// animation and handles size compat. None of that state exists here yet: the resume is logged by activity_task (`services: activity resumed <class> at=<stamp>`), which run-apk reads as onResume of the last one.
    fn r#activityResumed(
        &self,
        token: Option<&SpIBinder>,
        _handle_splash_screen_exit: bool,
    ) -> binder::Result<()> {
        if let (Some(token), Some(inner)) = (token, self.inner.upgrade()) {
            if !inner.atm.resumed(token) {
                atl_diag::answered(ACC, "activityResumed: no such activity");
                return Ok(());
            }
            if let Some((task, input, orientation, changed)) =
                inner.atm.top_orientation_checked(token)
            {
                // an undeclared display reshapes when the top's request changed, as before; a declared one follows the top's request at each resume (AOSP updateOrientation)
                if changed || inner.tasks.full_display().is_some() {
                    self.orientation_request(
                        &inner,
                        task,
                        &input,
                        Some(orientation),
                        "top activity",
                    );
                }
            }
        }
        Ok(())
    }

    /// ActivityClientController.activityPaused (synchronous): the pause ack moves the record on, and what that unblocks is sent by activity_task. Counted when no record has the token.
    fn r#activityPaused(&self, token: Option<&SpIBinder>) -> binder::Result<()> {
        let known = match (token, self.inner.upgrade()) {
            (Some(token), Some(inner)) => inner.atm.paused(token),
            _ => false,
        };
        if !known {
            atl_diag::answered(ACC, "activityPaused: no such activity");
        }
        Ok(())
    }

    /// ActivityClientController.activityStopped (oneway): the stop ack. Counted when no record has the token.
    fn r#activityStopped(
        &self,
        token: Option<&SpIBinder>,
        _state: Option<&Bundle>,
        _persistent_state: Option<&binder::PersistableBundle>,
        _description: Option<&atl_parcelables::java::lang::CharSequence>,
    ) -> binder::Result<()> {
        let known = match (token, self.inner.upgrade()) {
            (Some(token), Some(inner)) => inner.atm.stopped(token),
            _ => false,
        };
        if !known {
            atl_diag::answered(ACC, "activityStopped: no such activity");
        }
        Ok(())
    }

    /// ActivityClientController.convertFromTranslucent :853-890: the activity occludes the ones below it again, which stop; whether that changed it, false for an unknown token.
    fn r#convertFromTranslucent(&self, token: Option<&SpIBinder>) -> binder::Result<bool> {
        Ok(self.set_occludes_parent("convertFromTranslucent", token, true))
    }

    /// ActivityClientController.convertToTranslucent :893-926: the activities below become visible, started without a resume. `options` (the returning scene transition of the one below) is unused:
    /// ATL runs no activity transitions.
    fn r#convertToTranslucent(
        &self,
        token: Option<&SpIBinder>,
        _options: Option<&Bundle>,
    ) -> binder::Result<bool> {
        Ok(self.set_occludes_parent("convertToTranslucent", token, false))
    }

    /// ActivityClientController.activityDestroyed (oneway): the destroying record goes; the last one of a Task ends the Task's processes (ActivityRecord.destroyed ->
    /// killTaskProcessesOnDestroyedIfNeeded). Counted when no destroying record has the token.
    fn r#activityDestroyed(&self, token: Option<&SpIBinder>) -> binder::Result<()> {
        let known = match (token, self.inner.upgrade()) {
            (Some(token), Some(inner)) => inner.activity_destroyed(token),
            _ => false,
        };
        if !known {
            atl_diag::answered(ACC, "activityDestroyed: no such destroying activity");
        }
        Ok(())
    }

    /// ActivityClientController.finishActivity (synchronous): the record is finishing with its result (code, data), true when the token names one. finishTask (finishAndRemoveTask) is not modelled: refused, counted.
    fn r#finishActivity(
        &self,
        token: Option<&SpIBinder>,
        code: i32,
        data: Option<&Intent>,
        finish_task: i32,
    ) -> binder::Result<bool> {
        let (Some(token), Some(inner)) = (token, self.inner.upgrade()) else {
            atl_diag::answered(ACC, "finishActivity: no token");
            return Ok(false);
        };
        if finish_task != 0 {
            atl_diag::answered(ACC, "finishActivity (finishTask not modelled: refused)");
            return Ok(false);
        }
        Ok(inner.atm.finish(token, code, data.cloned()))
    }

    /// ActivityClientController.onBackPressed:1720-1747 (oneway, AIDL). The app calls it only for a Back it left unhandled (Activity.onBackInvoked after its own callbacks, OnBackPressedDispatcher
    /// and dialogs declined it). The launcher root of its Task moves the Task back (shouldMoveTaskToBack, :1736-1739): its window is minimized and the app keeps running, unless the policy is
    /// [`RootBack::Close`]. Any other record gets requestFinish (:1744), and the app finishes it. No task organizer (:1728-1735).
    fn r#onBackPressed(
        &self,
        token: Option<&SpIBinder>,
        callback: Option<&Strong<dyn IRequestFinishCallback>>,
    ) -> binder::Result<()> {
        let inner = self.inner.upgrade();
        let back = match (token, &inner) {
            (Some(token), Some(inner)) => inner.atm.back(token),
            _ => None,
        };
        match back.map(|b| under_policy(b, self.root_back)) {
            Some(Back::TaskToBack { uid, task }) => self.task_to_back(uid, task),
            Some(Back::Finish) if !self.back_finish => {
                atl_diag::refused(ACC, "onBackPressed (--no-back-finish)");
            }
            known => {
                back_pressed(known.is_some(), callback.map(|c| &**c));
            }
        }
        Ok(())
    }

    /// ActivityClientController.setRequestedOrientation:826-840 -> ActivityRecord.setRequestedOrientation: the record keeps the request, then the Task gets AOSP's reshape check
    /// (notifyActivityRequestedOrientationChanged, every call). Not modelled: the API 36 large-screen "ignore" rule (isRestrictedFixedOrientation), which the initial bounds do not apply either.
    /// A Task whose reshape is due asks its window for the new size; the size the compositor grants comes back as SET_BOUNDS, and the configuration change follows from there (task_resized).
    fn r#setRequestedOrientation(
        &self,
        token: Option<&SpIBinder>,
        orientation: i32,
    ) -> binder::Result<()> {
        let (Some(token), Some(inner)) = (token, self.inner.upgrade()) else {
            atl_diag::answered(ACC, "setRequestedOrientation: no token");
            return Ok(());
        };
        let Some((task, input, top)) = inner.atm.set_requested_orientation(token, orientation)
        else {
            atl_diag::answered(ACC, "setRequestedOrientation: no such activity");
            return Ok(());
        };
        log(format_args!(
            "setRequestedOrientation task={} orientation={orientation}",
            task.raw()
        ));
        self.orientation_request(&inner, task, &input, top, "setRequestedOrientation");
        Ok(())
    }

    /// ActivityClientController.getRequestedOrientation:843-850.
    fn r#getRequestedOrientation(&self, token: Option<&SpIBinder>) -> binder::Result<i32> {
        Ok(match (token, self.inner.upgrade()) {
            (Some(token), Some(inner)) => inner.atm.requested_orientation(token),
            _ => SCREEN_ORIENTATION_UNSPECIFIED,
        })
    }

    /// ActivityClientController.getDisplayId:626-635: the root task's display, DEFAULT_DISPLAY when invalid or when the token has no task. M2 has one display.
    fn r#getDisplayId(&self, _token: Option<&SpIBinder>) -> binder::Result<i32> {
        Ok(DEFAULT_DISPLAY)
    }

    /// ActivityClientController.getCallingActivity:692-697: the component of the record the activity owes its result to (getCallingRecord), null when not started for a result.
    fn r#getCallingActivity(
        &self,
        token: Option<&SpIBinder>,
    ) -> binder::Result<Option<ComponentName>> {
        Ok(self
            .calling(token)
            .map(|(package, class)| ComponentName { package, class }))
    }

    /// ActivityClientController.getCallingPackage:699-704: that record's package, null when not started for a result.
    fn r#getCallingPackage(&self, token: Option<&SpIBinder>) -> binder::Result<Option<String>> {
        Ok(self.calling(token).map(|(package, _)| package))
    }

    /// ActivityClientController.getTaskForActivity:638-650; no record or non-root with onlyRoot -> INVALID_TASK_ID.
    fn r#getTaskForActivity(
        &self,
        token: Option<&SpIBinder>,
        only_root: bool,
    ) -> binder::Result<i32> {
        let task = self.inner.upgrade().map_or(INVALID_TASK_ID, |inner| {
            inner.atm.task_id_for_activity(token, only_root)
        });
        atl_diag::answered(ACC, "getTaskForActivity");
        Ok(task)
    }

    /// ActivityClientController.activityRelaunched (ActivityThread.reportRelaunch): the relaunch ended. Oneway, so a token-less call is only counted.
    fn r#activityRelaunched(&self, token: Option<&SpIBinder>) -> binder::Result<()> {
        let (Some(token), Some(inner)) = (token, self.inner.upgrade()) else {
            atl_diag::answered(ACC, "activityRelaunched: no token");
            return Ok(());
        };
        atl_diag::answered(ACC, "activityRelaunched");
        inner.relaunch_finished(token);
        Ok(())
    }

    /// ActivityClientController.reportSizeConfigurations:333-342: the activity's size buckets, kept under its token for the size changes after it (filterDiff reads them there). The app sends it oneway, so a token-less report is only counted.
    fn r#reportSizeConfigurations(
        &self,
        token: Option<&SpIBinder>,
        sizes: Option<&SizeConfigurationBuckets>,
    ) -> binder::Result<()> {
        let Some(token) = token else {
            atl_diag::answered(ACC, "reportSizeConfigurations: no token");
            return Ok(());
        };
        atl_diag::answered(ACC, "reportSizeConfigurations (kept per activity)");
        self.buckets.set(token, sizes.map(buckets_of));
        Ok(())
    }

    /// ActivityClientController.setTaskDescription -> ActivityRecord.setTaskDescription + Task.updateTaskDescription. Activity.onApplyThemeResource sends it for every themed activity (label null),
    /// so each activity's create retitles. The label is kept per activity; the Task's merged label (ActivityTasks::set_task_label) and root activity go to the app's UI agent, whose window is
    /// titled as recents labels the task. Only the label is kept: colours and icon have no desktop consumer. Not recomputed when an activity leaves (AOSP also updates on removal).
    fn r#setTaskDescription(
        &self,
        token: Option<&SpIBinder>,
        values: Option<&ActivityManager_TaskDescription>,
    ) -> binder::Result<()> {
        let (Some(token), Some(inner)) = (token, self.inner.upgrade()) else {
            atl_diag::answered(ACC, "setTaskDescription: no token");
            return Ok(());
        };
        let label = values.and_then(|v| v.label.clone());
        let Some(title) = inner.atm.set_task_label(token, label) else {
            atl_diag::answered(ACC, "setTaskDescription: no such activity");
            return Ok(());
        };
        let Some(agent) = self.task_agent(title.task) else {
            atl_diag::answered(ACC, "setTaskDescription (kept, no UI agent)");
            return Ok(());
        };
        atl_diag::answered(ACC, "setTaskDescription (window titled)");
        if let Err(e) = agent.task_title(
            title.task.raw(),
            title.label.as_deref(),
            &title.package,
            &title.class,
        ) {
            log(format_args!("setTaskDescription: task title: {e:?}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use atl_aidl::aidl::android::app::IApplicationThread::BnApplicationThread;
    use atl_aidl::aidl::android::app::IServiceConnection::BnServiceConnection;
    use atl_services_types::app_ops;
    use atl_services_types::display_model::Declaration;
    use binder::{BinderFeatures, Interface, StatusCode};

    use std::collections::BTreeMap;

    use atl_parcelables::codecs::android::os::Bundle::Value;
    use atl_services_types::installer_output::Kind;

    use super::*;
    use crate::appops;
    use crate::install;
    use crate::installed::ComponentIntents;
    use crate::packages::fixture;

    /// A process control that starts nothing: the broadcast tests below send to no receiver.
    struct NoProcesses;
    impl ProcessControl for NoProcesses {
        fn start(&self, _: &StartRequest) -> std::io::Result<i32> {
            Err(std::io::Error::other("no processes in this test"))
        }
        fn kill(&self, _: i32) -> std::io::Result<()> {
            Ok(())
        }
        fn set_process_group(&self, _: i32, _: ProcessGroup) -> std::io::Result<()> {
            Ok(())
        }
        fn program_pid(&self, pid: i32) -> std::io::Result<i32> {
            Ok(pid)
        }
        fn in_use(&self, _: Option<&str>) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Records the reports in the order they arrive; with `hold` set, the next one is kept on its way until `release`.
    struct SlowReports {
        told: Mutex<Vec<Option<String>>>,
        hold: AtomicBool,
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl ProcessControl for SlowReports {
        fn start(&self, _: &StartRequest) -> std::io::Result<i32> {
            Err(std::io::Error::other("no processes in this test"))
        }
        fn kill(&self, _: i32) -> std::io::Result<()> {
            Ok(())
        }
        fn set_process_group(&self, _: i32, _: ProcessGroup) -> std::io::Result<()> {
            Ok(())
        }
        fn program_pid(&self, pid: i32) -> std::io::Result<i32> {
            Ok(pid)
        }
        fn in_use(&self, holder: Option<&str>) -> std::io::Result<()> {
            if self.hold.swap(false, Ordering::SeqCst) {
                self.entered.send(()).expect("the test waits");
                let release = self.release.lock().expect("one report held");
                release.recv().expect("released");
            }
            self.told
                .lock()
                .expect("no panic under it")
                .push(holder.map(str::to_owned));
            Ok(())
        }
    }

    /// A "nothing in use" still on its way when a use begins arrives before that use: the other order would end the host under it.
    #[test]
    fn a_late_idle_report_never_follows_a_newer_use() {
        let (entered, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let control = Arc::new(SlowReports {
            told: Mutex::default(),
            hold: AtomicBool::new(false),
            entered,
            release: Mutex::new(released),
        });
        let am = manager_with(control.clone());
        let commits = |n| am.inner.state().commits = n;
        am.open_use_report();
        commits(1);
        am.report_use();
        commits(0);
        control.hold.store(true, Ordering::SeqCst);
        std::thread::scope(|s| {
            s.spawn(|| am.report_use());
            held.recv().expect("the idle report is on its way");
            commits(1);
            s.spawn(|| am.report_use());
            // time for a report that does not wait to overtake; a waiting one is not affected by its length
            std::thread::sleep(std::time::Duration::from_millis(200));
            release.send(()).expect("the held report waits");
        });
        let used = Some("installing a package".to_owned());
        assert_eq!(
            *control.told.lock().expect("no panic under it"),
            [None, used.clone(), None, used]
        );
    }

    fn no_app_manager() -> ActivityManager {
        manager_with(Arc::new(NoProcesses))
    }

    /// An empty manager whose processes go through `control`.
    fn manager_with(control: Arc<dyn ProcessControl>) -> ActivityManager {
        manager_over(control, Vec::new())
    }

    /// A manager whose live table holds `list`, its processes going through `control`.
    fn manager_over(control: Arc<dyn ProcessControl>, list: Vec<PackageRecord>) -> ActivityManager {
        manager_power_save(control, list, &[])
    }

    /// [`manager_over`] with the sysconfig allow-in-power-save packages `power_save`.
    fn manager_power_save(
        control: Arc<dyn ProcessControl>,
        list: Vec<PackageRecord>,
        power_save: &[&str],
    ) -> ActivityManager {
        let packages = Arc::new(PackageTable::new(Packages::new(list, Default::default())));
        let permissions = Arc::new(Permissions::new(&packages.snapshot()));
        let power_save_names = power_save.iter().map(|s| (*s).to_owned()).collect();
        let power_save = Arc::new(crate::device_idle::PowerSaveAllowlist::resolve(
            &packages.snapshot(),
            &power_save_names,
            &std::collections::BTreeSet::new(),
        ));
        ActivityManager::new(
            packages,
            permissions,
            control,
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            Arc::new(UiAgents::default()),
            Arc::new(DisplayCallbacks::default()),
            true,
            RootBack::default(),
            OrientationReshape::default(),
            true,
            uid_state::BACKGROUND_SETTLE_TIME_MS,
            true,
            true,
            true,
            Arc::new(crate::notification::NoForegroundNotices),
            HwTimeouts::default(),
            std::collections::BTreeSet::new(),
            CompatConfig::default(),
            power_save,
        )
    }

    fn sticky_uids(am: &ActivityManager, action: &str) -> Vec<u32> {
        let filter = broadcast::Filter {
            actions: vec![action.to_owned()],
            ..Default::default()
        };
        let st = am.inner.state();
        st.broadcasts
            .stickies(&filter, USER_SYSTEM)
            .iter()
            .map(|s| s.calling_uid)
            .collect()
    }

    /// R7-3: what broadcastIntentWithFeature does for an app-uid binder caller. The battery's sticky ACTION_BATTERY_CHANGED needs BROADCAST_STICKY, which an app without it does not hold:
    /// SecurityException, nothing stored. Only the services' own entry ([`ActivityManager::broadcast_as_system`], no binder method) stores it, as SYSTEM_UID.
    #[test]
    fn app_caller_cannot_send_the_system_sticky() {
        const ACTION: &str = "android.intent.action.BATTERY_CHANGED";
        const APP_UID: u32 = 10_050;
        let am = no_app_manager();
        let intent = Intent {
            action: Some(ACTION.to_owned()),
            ..Intent::default()
        };
        let sent = am.broadcast_from_caller(
            (4242, APP_UID),
            (None, false),
            Some(&intent),
            None,
            false,
            Some(&[]),
            (0, None, None),
            true,
            USER_CURRENT,
            None,
        );
        let e = sent.expect_err("an app without BROADCAST_STICKY sends no sticky");
        assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
        assert!(sticky_uids(&am, ACTION).is_empty());
        am.broadcast_as_system(&intent, true);
        assert_eq!(sticky_uids(&am, ACTION), vec![SYSTEM_UID]);
    }

    /// A process that never attaches (it died before attach, so no binder death comes) leaves at its start timeout; another process of the table stays. Its
    /// services are brought down by the same call (service_records.rs start_failed).
    #[test]
    fn unattached_process_is_removed_at_its_start_timeout() {
        let am = no_app_manager();
        let record = |start_seq: i64, pid: i32| ProcessRecord {
            package: "p".into(),
            process_name: "p:x".into(),
            uid: 10_001,
            start_seq,
            pid,
            disabled_compat_changes: vec![],
            attach: Attach::None,
            launch_activity: false,
            instr: None,
            attach_finished: false,
            touched: 0,
            started: 0,
            kill_reason: None,
            group: None,
        };
        am.inner
            .state()
            .processes
            .extend([record(1, 41), record(2, 42)]);
        am.inner.process_start_timed_out(1);
        let seqs: Vec<i64> = am
            .inner
            .state()
            .processes
            .iter()
            .map(|r| r.start_seq)
            .collect();
        assert_eq!(seqs, [2]);
    }

    /// The startForeground timeout's ANR by the process's state (`foreground_anr`, AS :7640): a windowed process is only counted (no ANR dialog), a process that ended
    /// first is counted, a headless one is killed. The row fgstimeout proves the headless kill end to end; this pins the other two counters.
    #[test]
    fn fgs_timeout_anr_by_process_state() {
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_with(control.clone());
        let record = |pid: i32| ProcessRecord {
            package: "p".into(),
            process_name: "p:fgs".into(),
            uid: 10_001,
            start_seq: 1,
            pid,
            disabled_compat_changes: vec![],
            attach: Attach::None,
            launch_activity: false,
            instr: None,
            attach_finished: false,
            touched: 0,
            started: 0,
            kill_reason: None,
            group: None,
        };
        // 41 shows a Task (windowed), 43 none (headless)
        hosted_task(&am, 10_001, 41);
        am.inner.state().processes.push(record(41));
        am.inner.state().processes.push(record(43));
        let counted = |api: &str| {
            atl_diag::counts()
                .into_iter()
                .find(|(o, a, _)| o == "answered" && a == api)
                .map_or(0, |(_, _, n)| n)
        };
        let windowed = "IActivityManager.fgs start timeout: ANR not modelled";
        let ended = "IActivityManager.fgs start timeout: process ended before the ANR";
        let headless = "IActivityManager.fgs start timeout: headless process ended (silent bg ANR)";
        let before = (counted(windowed), counted(ended), counted(headless));
        am.inner.foreground_anr(41);
        am.inner.foreground_anr(42);
        am.inner.foreground_anr(43);
        assert_eq!(counted(windowed) - before.0, 1, "windowed: counted");
        assert_eq!(counted(ended) - before.1, 1, "no such process: counted");
        assert_eq!(counted(headless) - before.2, 1, "headless: counted");
        assert_eq!(
            *control.kills.lock().expect("kills"),
            [43],
            "only the headless process is killed"
        );
    }

    /// The extras of `intent` as sorted `key=type value` text (`int 10001`, `bool true`).
    fn extras_text(intent: &Intent) -> Vec<String> {
        let Some(extras) = &intent.extras else {
            return Vec::new();
        };
        let mut out: Vec<String> = extras
            .entries()
            .expect("extras")
            .into_iter()
            .map(|(k, v)| match v {
                Value::Int(i) => format!("{k}=int {i}"),
                Value::Bool(b) => format!("{k}=bool {b}"),
                _ => format!("{k}=other"),
            })
            .collect();
        out.sort();
        out
    }

    /// A package of `uid` and targetSdk `sdk` with an exported receiver (`.Receiver`) that filters `actions` on the `package` scheme: a package broadcast's data is
    /// `package:<name>`, and a filter with no data specs matches no data (IntentFilter.matchData).
    fn receiver_app(package: &str, uid: u32, sdk: i32, actions: &[&str]) -> PackageRecord {
        let mut p = fixture::record(package);
        p.uid = uid;
        if let Some(app) = p.info.application_info.as_mut() {
            app.target_sdk_version = sdk;
        }
        let mut component = fixture::component(package, ".Receiver");
        component.exported = true;
        p.info.receivers = Some(vec![Some(ActivityInfo {
            component,
            ..Default::default()
        })]);
        let mut filter = fixture::filter(actions, &[]);
        if let Some(f) = filter.intent_filter.as_mut() {
            f.data_schemes = Some(vec![Some("package".to_owned())]);
        }
        p.intents.push(ComponentIntents {
            kind: Kind::ReceiverIntents,
            name: ".Receiver".to_owned(),
            intents: vec![filter],
        });
        p
    }

    /// An update's package broadcasts in send order, each judged by its audience: REMOVED and REPLACED the table before the publish, ADDED the one it published, MY_PACKAGE_REPLACED
    /// none. The extras are AOSP's, not the code's: BroadcastHelper.sendPackageRemovedBroadcasts :1082-1095 on the replace call :593-595, killApp true (INSTALL_DONT_KILL_APP unset,
    /// handlePackagePostInstall :3054-3055), removedBySystem false; REMOVED_FOR_ALL_USERS true, since the replace's delete takes the package out of mPackages (IPH :2484-2485,
    /// RemovePackageHelper :396, DeletePackageHelper :563).
    #[test]
    fn update_sends_removed_added_replaced_my_replaced() {
        const PACKAGE: &str = "com.example.app";
        let table = || {
            Arc::new(Packages::new(
                vec![fixture::record(PACKAGE)],
                BTreeMap::new(),
            ))
        };
        let (before, after) = (table(), table());
        let audience = install::Audience {
            before: Arc::clone(&before),
            after: Arc::clone(&after),
        };
        let reports = [install::Reported {
            package: PACKAGE.to_owned(),
            uid: 10_001,
            version: 2,
            change: install::Change::Updated { from: 1 },
        }];
        let sends = broadcasts_am::package_sends(&reports, &audience);
        let actions: Vec<&str> = sends
            .iter()
            .map(|s| s.intent.action.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            actions,
            [
                broadcast::ACTION_PACKAGE_REMOVED,
                broadcast::ACTION_PACKAGE_ADDED,
                broadcast::ACTION_PACKAGE_REPLACED,
                broadcast::ACTION_MY_PACKAGE_REPLACED,
            ]
        );
        assert_eq!(
            extras_text(&sends[0].intent),
            [
                "android.intent.extra.DATA_REMOVED=bool false",
                "android.intent.extra.DONT_KILL_APP=bool false",
                "android.intent.extra.REMOVED_FOR_ALL_USERS=bool true",
                "android.intent.extra.REPLACING=bool true",
                "android.intent.extra.SYSTEM_UPDATE_UNINSTALL=bool false",
                "android.intent.extra.UID=int 10001",
                "android.intent.extra.USER_INITIATED=bool true",
                "android.intent.extra.user_handle=int 0",
            ]
        );
        assert_eq!(
            sends[0].intent.data.as_deref(),
            Some("package:com.example.app")
        );
        // ADDED and REPLACED carry DATA_LOADER_TYPE NONE (BroadcastHelper.java :618, :827; DataLoaderType.aidl NONE = 0), as every package broadcast carries the user handle (:191)
        let added = [
            "android.content.pm.extra.DATA_LOADER_TYPE=int 0",
            "android.intent.extra.REPLACING=bool true",
            "android.intent.extra.UID=int 10001",
            "android.intent.extra.user_handle=int 0",
        ];
        assert_eq!(extras_text(&sends[1].intent), added);
        assert_eq!(extras_text(&sends[2].intent), added);
        assert_eq!(sends[3].intent.package.as_deref(), Some(PACKAGE));
        assert_eq!(
            extras_text(&sends[3].intent),
            ["android.intent.extra.user_handle=int 0"]
        );
        assert!(sends[3].intent.data.is_none());
        assert!(
            sends[3].grant.is_some(),
            "MY_PACKAGE_REPLACED: the temp allowlist"
        );
        let judge = |i: usize| match &sends[i].about {
            None => "none",
            Some((t, _)) if Arc::ptr_eq(t, &before) => "before",
            Some((t, _)) if Arc::ptr_eq(t, &after) => "after",
            Some(_) => "other",
        };
        assert_eq!(
            [judge(0), judge(1), judge(2), judge(3)],
            ["before", "after", "before", "none"]
        );
    }

    /// A package broadcast reaches only the receivers whose uid may see the package in its audience table (receivers_locked; counted `broadcast skipped: package not
    /// visible`). X (uid 10_060, targetSdk 29: sees every package) is admitted by the table before the update; Y (uid 10_050, targetSdk 34, no <queries>) never is. ADDED is
    /// judged by the table after the update, where X is targetSdk 34 too: no receiver is admitted.
    #[test]
    fn package_broadcast_reaches_only_uids_that_see_it() {
        const PACKAGE: &str = "com.example.app";
        const ACTIONS: [&str; 2] = [
            broadcast::ACTION_PACKAGE_REMOVED,
            broadcast::ACTION_PACKAGE_ADDED,
        ];
        let world = |x_sdk: i32| {
            let mut app = fixture::record(PACKAGE);
            app.uid = 10_070;
            vec![
                // names sort X first: the resolver's delivery order is by package name (the red line reads [X, Y])
                receiver_app("com.example.alpha", 10_060, x_sdk, &ACTIONS),
                receiver_app("com.example.beta", 10_050, 34, &ACTIONS),
                app,
            ]
        };
        let before = Arc::new(Packages::new(world(29), BTreeMap::new()));
        let after = Arc::new(Packages::new(world(34), BTreeMap::new()));
        let am = manager_over(Arc::new(NoProcesses), world(29));
        let skipped = || {
            // the api key is `<interface>.<what>` (atl_diag::answered)
            let api = format!("{AM}.broadcast skipped: package not visible");
            atl_diag::counts()
                .into_iter()
                .find(|(o, a, _)| o == "answered" && a == &api)
                .map_or(0, |(_, _, n)| n)
        };
        let receivers = |action: &str, judge: &Arc<Packages>| -> Vec<u32> {
            let intent = Intent {
                action: Some(action.to_owned()),
                data: Some(format!("package:{PACKAGE}")),
                ..Intent::default()
            };
            let key = intent_key(&intent, None);
            let spec = broadcasts_am::SendSpec {
                intent: &intent,
                resolved_type: None,
                sender: (1, SYSTEM_UID),
                user: USER_SYSTEM,
                required: None,
                result: (-1, None, None),
                sticky: false,
                ordered: false,
                result_to: None,
                max_manifest_api: None,
                grant: None,
                about: Some((Arc::clone(judge), PACKAGE.to_owned())),
            };
            let st = am.inner.state();
            am.inner
                .receivers_locked(&st, &spec, &intent, &key)
                .iter()
                .map(|r| r.proc.uid)
                .collect()
        };
        let skipped_before = skipped();
        assert_eq!(
            receivers(broadcast::ACTION_PACKAGE_REMOVED, &before),
            [10_060]
        );
        assert_eq!(skipped() - skipped_before, 1, "Y is counted once");
        assert_eq!(
            receivers(broadcast::ACTION_PACKAGE_ADDED, &after),
            Vec::<u32>::new()
        );
    }

    /// A boot Updated's package is absent from `before` (boot's table holds the system scans; install.rs refuses a name already there), so REMOVED is judged by `after`, the
    /// table its receivers see. X (uid 10_060, targetSdk 29) sees every package and must get it; judged by `before`, the lookup finds no package and every receiver is dropped.
    #[test]
    fn a_boot_update_reaches_the_receivers_that_see_the_package_after() {
        const PACKAGE: &str = "com.example.app";
        const ACTIONS: [&str; 1] = [broadcast::ACTION_PACKAGE_REMOVED];
        let world = |with_package: bool| {
            let mut list = vec![
                receiver_app("com.example.alpha", 10_060, 29, &ACTIONS),
                receiver_app("com.example.beta", 10_050, 34, &ACTIONS),
            ];
            if with_package {
                let mut app = fixture::record(PACKAGE);
                app.uid = 10_070;
                list.push(app);
            }
            list
        };
        let audience = install::Audience {
            before: Arc::new(Packages::new(world(false), BTreeMap::new())),
            after: Arc::new(Packages::new(world(true), BTreeMap::new())),
        };
        let reports = [install::Reported {
            package: PACKAGE.to_owned(),
            uid: 10_070,
            version: 2,
            change: install::Change::Updated { from: 1 },
        }];
        let sends = broadcasts_am::package_sends(&reports, &audience);
        let removed = &sends[0];
        let am = manager_over(Arc::new(NoProcesses), world(true));
        let st = am.inner.state();
        let key = intent_key(&removed.intent, None);
        let spec = broadcasts_am::SendSpec {
            intent: &removed.intent,
            resolved_type: None,
            sender: (1, SYSTEM_UID),
            user: USER_SYSTEM,
            required: None,
            result: (-1, None, None),
            sticky: false,
            ordered: false,
            result_to: None,
            max_manifest_api: None,
            grant: None,
            about: removed.about.clone(),
        };
        let uids: Vec<u32> = am
            .inner
            .receivers_locked(&st, &spec, &removed.intent, &key)
            .iter()
            .map(|r| r.proc.uid)
            .collect();
        assert_eq!(uids, [10_060]);
    }

    /// Records the process starts, in order, and the kills a test makes.
    #[derive(Default)]
    struct RecordingProcesses {
        starts: Mutex<Vec<String>>,
        target_sdks: Mutex<Vec<i32>>,
        disabled: Mutex<Vec<Vec<i64>>>,
        kills: Mutex<Vec<i32>>,
        groups: Mutex<Vec<(i32, ProcessGroup)>>,
    }

    impl ProcessControl for RecordingProcesses {
        fn start(&self, request: &StartRequest) -> std::io::Result<i32> {
            self.target_sdks
                .lock()
                .expect("target_sdks")
                .push(request.target_sdk);
            self.disabled
                .lock()
                .expect("disabled")
                .push(request.disabled_compat_changes.clone());
            let mut starts = self.starts.lock().expect("starts");
            starts.push(request.process_name.clone());
            // any pid: the n-th start gets n
            Ok(starts.len() as i32)
        }
        fn kill(&self, pid: i32) -> std::io::Result<()> {
            self.kills.lock().expect("kills").push(pid);
            Ok(())
        }
        fn set_process_group(&self, pid: i32, group: ProcessGroup) -> std::io::Result<()> {
            self.groups.lock().expect("groups").push((pid, group));
            Ok(())
        }
        fn program_pid(&self, pid: i32) -> std::io::Result<i32> {
            Ok(pid)
        }
        fn in_use(&self, _: Option<&str>) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An app thread waiting for a provider: each publish status it is told, in order.
    struct PublishStatus {
        told: Arc<Mutex<Vec<bool>>>,
    }

    impl Interface for PublishStatus {}

    impl IApplicationThread for PublishStatus {
        fn r#notifyContentProviderPublishStatus(
            &self,
            _holder: Option<&ContentProviderHolder>,
            _authority: Option<&str>,
            _user_id: i32,
            published: bool,
        ) -> binder::Result<()> {
            self.told.lock().expect("told").push(published);
            Ok(())
        }
    }

    /// A caller's app thread binder, and the list of the publish statuses it is told.
    fn waiting_caller() -> (Strong<dyn IApplicationThread>, Arc<Mutex<Vec<bool>>>) {
        let told = Arc::new(Mutex::new(Vec::new()));
        let thread = BnApplicationThread::new_binder(
            PublishStatus {
                told: Arc::clone(&told),
            },
            BinderFeatures::default(),
        );
        (thread, told)
    }

    #[derive(Clone, Default)]
    struct BindEvents {
        configurations: Arc<Mutex<Vec<Configuration>>>,
        transactions: Arc<Mutex<usize>>,
    }

    struct BindingThread(BindEvents);

    impl Interface for BindingThread {}

    impl IApplicationThread for BindingThread {
        #[allow(clippy::too_many_arguments)]
        fn r#bindApplication(
            &self,
            _: Option<&str>,
            _: Option<&atl_parcelables::android::content::pm::ApplicationInfo>,
            _: Option<&str>,
            _: Option<&str>,
            _: bool,
            _: Option<&ProviderInfoList>,
            _: Option<&ComponentName>,
            _: Option<&atl_parcelables::android::app::ProfilerInfo>,
            _: Option<&Bundle>,
            _: Option<&Strong<dyn IInstrumentationWatcher>>,
            _: Option<&Strong<dyn IUiAutomationConnection>>,
            _: i32,
            _: bool,
            _: bool,
            _: bool,
            _: bool,
            configuration: Option<&Configuration>,
            _: Option<&CompatibilityInfo>,
            _: Option<&Map>,
            _: Option<&Bundle>,
            _: Option<&str>,
            _: Option<&atl_parcelables::android::content::AutofillOptions>,
            _: Option<&atl_parcelables::android::content::ContentCaptureOptions>,
            _: Option<&[i64]>,
            _: Option<&[i64]>,
            _: Option<&atl_parcelables::android::os::SharedMemory>,
            _: Option<&FileDescriptor>,
            _: i64,
            _: i64,
        ) -> binder::Result<()> {
            if let Some(configuration) = configuration {
                self.0
                    .configurations
                    .lock()
                    .expect("configurations")
                    .push(configuration.clone());
            }
            Ok(())
        }

        fn r#scheduleTransaction(&self, _: Option<&ClientTransaction>) -> binder::Result<()> {
            *self.0.transactions.lock().expect("transactions") += 1;
            Ok(())
        }
    }

    fn binding_caller() -> (Strong<dyn IApplicationThread>, BindEvents) {
        let events = BindEvents::default();
        let thread = BnApplicationThread::new_binder(
            BindingThread(events.clone()),
            BinderFeatures::default(),
        );
        (thread, events)
    }

    const BIND_PACKAGE: &str = "com.example.bind";
    const BIND_UID: u32 = 10_444;
    const BIND_PID: i32 = 404;
    const BIND_START_SEQ: i64 = 1;

    fn bind_gate_manager() -> (ActivityManager, AppProcess) {
        let mut package = fixture::record(BIND_PACKAGE);
        package.uid = BIND_UID;
        let am = manager_over(Arc::new(NoProcesses), vec![package]);
        am.inner.common_services.get_or_init(Map::default);
        let now = am.inner.now_ms();
        am.inner.state().processes.push(ProcessRecord {
            package: BIND_PACKAGE.into(),
            process_name: BIND_PACKAGE.into(),
            uid: BIND_UID,
            start_seq: BIND_START_SEQ,
            pid: BIND_PID,
            disabled_compat_changes: vec![],
            attach: Attach::None,
            launch_activity: false,
            instr: None,
            attach_finished: false,
            touched: now,
            started: now,
            kill_reason: None,
            group: None,
        });
        (
            am,
            AppProcess {
                uid: BIND_UID,
                pid: BIND_PID,
            },
        )
    }

    /// Waits for the handler thread to have told the host `want`, the groups of the process in order.
    fn groups_told(control: &RecordingProcesses, want: &[(i32, ProcessGroup)]) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while control.groups.lock().expect("groups").len() < want.len()
            && std::time::Instant::now() < end
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(*control.groups.lock().expect("groups"), want);
    }

    /// The group follows the activity through the change signal: Default with its activity on screen, Background once it stops, Default when it returns.
    #[test]
    fn process_group_follows_the_activity_stopping_and_returning() {
        use crate::activity_task::tests::{
            PACKAGE, PID, UID, app_thread, attach_launcher_with_task,
        };
        use ProcessGroup::{Background, Default};
        let mut package = fixture::record(PACKAGE);
        package.uid = UID;
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            Arc::clone(&control) as Arc<dyn ProcessControl>,
            vec![package],
        );
        let now = am.inner.now_ms();
        am.inner.state().processes.push(ProcessRecord {
            package: PACKAGE.into(),
            process_name: PACKAGE.into(),
            uid: UID,
            start_seq: 1,
            pid: PID,
            disabled_compat_changes: vec![],
            attach: Attach::None,
            launch_activity: true,
            instr: None,
            attach_finished: false,
            touched: now,
            started: now,
            kill_reason: None,
            group: None,
        });
        let atm = am.activity_tasks();
        let (thread, _scheduled) = app_thread();
        let (task, token) = attach_launcher_with_task(&atm, &thread);
        atm.resumed(&token);
        groups_told(&control, &[(PID, Default)]);
        atm.visibility(task, false);
        atm.paused(&token);
        groups_told(&control, &[(PID, Default), (PID, Background)]);
        atm.stopped(&token);
        atm.visibility(task, true);
        groups_told(
            &control,
            &[(PID, Default), (PID, Background), (PID, Default)],
        );
    }

    fn register_bind_process(am: &ActivityManager, process: AppProcess) {
        am.inner
            .agents
            .insert(
                process,
                crate::ui_agents::tests_support::local_binder(),
                crate::ui_agents::tests_support::local_binder(),
            )
            .expect("register UI agent");
        am.inner.ui_registered(process);
    }

    fn report_bind_monitor(am: &ActivityManager, monitor: &str) {
        let model = DisplayModel::parse_arg(monitor).expect("valid monitor");
        let (change, _) = am.inner.tasks.set_monitor(model).expect("valid display");
        am.inner.display_changed(change);
    }

    /// Build a pending attach like the existing attach fixtures; local binders cannot be death-linked.
    fn mark_pending_bind_process(
        am: &ActivityManager,
        process: AppProcess,
        thread: &Strong<dyn IApplicationThread>,
    ) {
        let attached_at_ms = am.inner.now_ms();
        let mut st = am.inner.state();
        let i = st
            .processes
            .iter()
            .position(|r| r.uid == process.uid && r.pid == process.pid)
            .expect("pending process");
        am.inner
            .publish_attach(
                &mut st,
                i,
                Attached {
                    thread: thread.clone(),
                    program_pid: None,
                    attached_at_ms,
                    _death: DeathRecipient::new(|| {}),
                },
            )
            .expect("publish attach");
    }

    #[test]
    fn attach_without_register_waits_and_start_timeout_keeps_pending_process() {
        let (am, process) = bind_gate_manager();
        let (thread, events) = binding_caller();
        mark_pending_bind_process(&am, process, &thread);
        assert!(am.inner.state().processes[0].attach.is_pending());
        assert!(
            events
                .configurations
                .lock()
                .expect("configurations")
                .is_empty()
        );

        am.inner.process_start_timed_out(BIND_START_SEQ);

        let st = am.inner.state();
        assert_eq!(st.processes.len(), 1);
        assert!(st.processes[0].attach.is_pending());
        assert!(
            events
                .configurations
                .lock()
                .expect("configurations")
                .is_empty()
        );
    }

    /// A slow display delays REGISTER past every timer (QiLai: GTK's first frame took 37 s): the test clock fires everything the attach armed, the process stays unbound with no agent, and the late
    /// REGISTER binds it, so its window session finds the agent. A timer that bound it blind would leave addToDisplay failing "no UI agent registered" for good.
    #[test]
    fn register_after_every_timer_fired_still_binds() {
        let (am, process) = bind_gate_manager();
        let (thread, events) = binding_caller();
        mark_pending_bind_process(&am, process, &thread);

        for timer in am.inner.handler.drain_all() {
            am.inner.on_timer(timer);
        }

        assert!(am.inner.state().processes[0].attach.is_pending());
        assert!(am.inner.agents.agent(process).is_none());
        assert!(
            events
                .configurations
                .lock()
                .expect("configurations")
                .is_empty()
        );

        register_bind_process(&am, process);

        assert!(am.inner.state().processes[0].attach.is_bound());
        assert!(am.inner.agents.agent(process).is_some());
        assert_eq!(
            events.configurations.lock().expect("configurations").len(),
            1
        );
    }

    #[test]
    fn register_after_attach_binds_once() {
        let (am, process) = bind_gate_manager();
        let (thread, events) = binding_caller();
        mark_pending_bind_process(&am, process, &thread);
        register_bind_process(&am, process);

        assert!(am.inner.state().processes[0].attach.is_bound());
        assert_eq!(
            events.configurations.lock().expect("configurations").len(),
            1
        );
        am.inner.ui_registered(process);
        assert_eq!(
            events.configurations.lock().expect("configurations").len(),
            1
        );
    }

    /// OPEN_TASK (multi-task-windows W1b): REGISTER opens every hosted Task but the oldest (TASK_INFO's), and a start's Task goes to the registered agent with its opener.
    #[test]
    fn open_task_reaches_the_host_at_register_and_at_a_start() {
        let (am, process) = bind_gate_manager();
        // post-boot starts: the launch Task has a starting window
        am.inner.tasks.enable_display();
        let size = crate::tasks::TaskSize {
            width: 700,
            height: 900,
        };
        let launch = am
            .inner
            .tasks
            .new_task(BIND_UID, BIND_PACKAGE, BIND_PID, size);
        let early = am
            .inner
            .tasks
            .new_task(BIND_UID, BIND_PACKAGE, BIND_PID, size);
        let dpi = am.inner.tasks.display().dpi;
        let (agent, calls) = crate::ui_agents::tests_support::task_agent();
        am.inner
            .agents
            .insert(
                process,
                agent,
                crate::ui_agents::tests_support::local_binder(),
            )
            .expect("register UI agent");
        am.inner.ui_registered(process);
        let opened = |task: TaskId, opener: i32| {
            format!(
                "open {} opener {opener} 700x900 {dpi} {BIND_PACKAGE}",
                task.raw()
            )
        };
        assert_eq!(
            *calls.lock().expect("calls"),
            vec![opened(early, 0)],
            "the launch Task {} is TASK_INFO's",
            launch.raw()
        );
        let started = am
            .inner
            .tasks
            .new_task(BIND_UID, BIND_PACKAGE, BIND_PID, size);
        am.task_opened(TaskOpen {
            task: started,
            opener: Some(launch),
            new: true,
        });
        // a reused Task: the same call, its window to front
        am.task_opened(TaskOpen {
            task: launch,
            opener: Some(started),
            new: false,
        });
        assert_eq!(
            *calls.lock().expect("calls"),
            vec![
                opened(early, 0),
                opened(started, launch.raw()),
                opened(launch, started.raw())
            ]
        );
    }

    /// OPEN_TASK for a hosted Task still reaches an attached process when REGISTER follows attach.
    #[test]
    fn open_task_reaches_host_when_attach_precedes_register() {
        let (am, process) = bind_gate_manager();
        // post-boot starts: the launch Task has a starting window
        am.inner.tasks.enable_display();
        let size = crate::tasks::TaskSize {
            width: 700,
            height: 900,
        };
        let launch = am
            .inner
            .tasks
            .new_task(BIND_UID, BIND_PACKAGE, BIND_PID, size);
        let early = am
            .inner
            .tasks
            .new_task(BIND_UID, BIND_PACKAGE, BIND_PID, size);
        let dpi = am.inner.tasks.display().dpi;
        let (thread, _) = binding_caller();
        mark_pending_bind_process(&am, process, &thread);
        let (agent, calls) = crate::ui_agents::tests_support::task_agent();
        am.inner
            .agents
            .insert(
                process,
                agent,
                crate::ui_agents::tests_support::local_binder(),
            )
            .expect("register UI agent");

        am.inner.ui_registered(process);

        assert!(am.inner.state().processes[0].attach.is_bound());
        assert_eq!(
            *calls.lock().expect("calls"),
            vec![format!(
                "open {} opener 0 700x900 {dpi} {BIND_PACKAGE}",
                early.raw()
            )],
            "the oldest Task {} remains TASK_INFO's",
            launch.raw()
        );
    }

    #[test]
    fn register_before_attach_binds_at_attach() {
        let (am, process) = bind_gate_manager();
        let (thread, events) = binding_caller();
        register_bind_process(&am, process);
        assert!(
            events
                .configurations
                .lock()
                .expect("configurations")
                .is_empty()
        );

        mark_pending_bind_process(&am, process, &thread);

        assert!(am.inner.state().processes[0].attach.is_bound());
        assert_eq!(
            events.configurations.lock().expect("configurations").len(),
            1
        );
    }

    #[test]
    fn display_report_while_pending_skips_configuration_then_bind_uses_new_display() {
        let (am, process) = bind_gate_manager();
        let (thread, events) = binding_caller();
        mark_pending_bind_process(&am, process, &thread);
        report_bind_monitor(&am, "1920x1080@60,160,0");

        assert!(am.inner.state().processes[0].attach.is_pending());
        assert_eq!(*events.transactions.lock().expect("transactions"), 0);
        assert!(
            events
                .configurations
                .lock()
                .expect("configurations")
                .is_empty()
        );

        register_bind_process(&am, process);

        let configurations = events.configurations.lock().expect("configurations");
        assert_eq!(configurations.len(), 1);
        assert_eq!(configurations[0].screen_width_dp, 1920);
        assert_eq!(configurations[0].screen_height_dp, 1080);
    }

    #[test]
    fn death_while_pending_removes_process_and_later_register_does_not_bind() {
        let (am, process) = bind_gate_manager();
        let (thread, events) = binding_caller();
        mark_pending_bind_process(&am, process, &thread);

        am.inner.app_died(process.pid, None);
        assert!(am.inner.state().processes.is_empty());
        register_bind_process(&am, process);
        assert!(
            events
                .configurations
                .lock()
                .expect("configurations")
                .is_empty()
        );
    }

    const PROVIDER_PACKAGE: &str = "com.example.provider";
    const PROVIDER_CLASS: &str = "com.example.provider.Data";
    const PROVIDER_AUTHORITY: &str = "com.example.provider.data";
    /// the uid of the provider's package and of every caller here (one app)
    const PROVIDER_UID: u32 = 10_321;

    /// One installed package with one provider, hosted by its default process.
    fn provider_manager(control: Arc<RecordingProcesses>) -> ActivityManager {
        let mut package = fixture::record(PROVIDER_PACKAGE);
        package.uid = PROVIDER_UID;
        package.info.providers = Some(vec![Some(ProviderInfo {
            component: fixture::component(PROVIDER_PACKAGE, PROVIDER_CLASS),
            authority: Some(PROVIDER_AUTHORITY.to_owned()),
            ..Default::default()
        })]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![package],
            Default::default(),
        )));
        let permissions = Arc::new(Permissions::new(&packages.snapshot()));
        ActivityManager::new(
            packages,
            permissions,
            control,
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            Arc::new(UiAgents::default()),
            Arc::new(DisplayCallbacks::default()),
            true,
            RootBack::default(),
            OrientationReshape::default(),
            true,
            uid_state::BACKGROUND_SETTLE_TIME_MS,
            true,
            true,
            true,
            Arc::new(crate::notification::NoForegroundNotices),
            HwTimeouts::default(),
            std::collections::BTreeSet::new(),
            CompatConfig::default(),
            Arc::new(crate::device_idle::PowerSaveAllowlist::default()),
        )
    }

    /// getContentProviderImpl for `caller` (an app thread of PROVIDER_UID): the holder, without a provider while its process has not published it.
    fn ask_for_provider(
        am: &ActivityManager,
        caller: &Strong<dyn IApplicationThread>,
    ) -> Option<ContentProviderHolder> {
        let mut st = am.inner.state();
        am.inner
            .content_provider_locked(&mut st, caller, PROVIDER_UID, PROVIDER_AUTHORITY, true)
            .expect("no binder error")
    }

    /// The cold start of a provider, then its process never attaching (AMS handleProcessStartOrKillTimeoutLocked :4444-4491): every waiter is told false, the record goes,
    /// and the next request starts the process again.
    #[test]
    fn provider_waiters_are_released_when_their_process_never_attaches() {
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let (first, first_told) = waiting_caller();
        let (second, second_told) = waiting_caller();
        let holder = ask_for_provider(&am, &first).expect("a holder for the first caller");
        assert!(holder.provider.is_none(), "not published yet");
        ask_for_provider(&am, &second).expect("a holder for the second caller");
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            1,
            "the second request waits on the starting process: one start"
        );
        let (start_seq, pid) = {
            let st = am.inner.state();
            (st.processes[0].start_seq, st.processes[0].pid)
        };
        am.inner.process_start_timed_out(start_seq);
        assert_eq!(*first_told.lock().expect("told"), [false]);
        assert_eq!(*second_told.lock().expect("told"), [false]);
        assert!(am.inner.state().providers.is_empty());
        assert_eq!(*control.kills.lock().expect("kills"), [pid]);
        ask_for_provider(&am, &first).expect("a holder after the release");
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            2,
            "no record is left: the next request starts the process again"
        );
    }

    /// forceStopPackageLocked of the package whose provider process never attached: the same end releases its waiters (AMS :4385-4393 for the providers, :4360 for the kill).
    #[test]
    fn force_stop_releases_the_waiters_of_an_unattached_provider_process() {
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let (caller, told) = waiting_caller();
        ask_for_provider(&am, &caller).expect("a holder for the caller");
        am.force_stop_package(PROVIDER_PACKAGE);
        assert_eq!(*told.lock().expect("told"), [false]);
        assert!(am.inner.state().providers.is_empty());
        assert!(am.inner.state().processes.is_empty());
    }

    /// A force stop is a process death (forceStopPackageInternalLocked, AMS :4309): the attached process's launch Task, its activity and the providers it published
    /// go with it, as they do when it dies (app_died). Red before process_out_locked: all three stayed in the table.
    #[test]
    fn force_stop_drops_the_providers_tasks_and_activities_of_an_attached_process() {
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let (caller, _) = waiting_caller();
        ask_for_provider(&am, &caller).expect("a holder for the caller");
        let (app, _) = waiting_caller();
        let host = am.inner.state().processes[0].pid;
        let task = am.inner.tasks.new_task(
            PROVIDER_UID,
            PROVIDER_PACKAGE,
            host,
            TaskSize {
                width: 1080,
                height: 1920,
            },
        );
        let now = am.inner.now_ms();
        let pid = {
            let mut st = am.inner.state();
            st.uids.on_task_added(PROVIDER_UID, now);
            st.open_tasks.insert(task, PROVIDER_UID);
            st.processes[0].attach = Attach::Bound(Attached {
                thread: app.clone(),
                program_pid: None,
                attached_at_ms: 0,
                _death: DeathRecipient::new(|| {}),
            });
            let pid = st.processes[0].pid;
            // published: the provider's binder stands in for the app's IContentProvider; its waiters were told at publication
            st.providers[0].provider = Some(app.as_binder());
            st.providers[0].pid = Some(pid);
            st.providers[0].waiters.clear();
            pid
        };
        let decl = fixture::activity(PROVIDER_PACKAGE, PROVIDER_CLASS);
        am.activity_tasks().push_root(
            pid,
            PROVIDER_UID,
            PROVIDER_PACKAGE,
            activity_task::CATEGORY_LAUNCHER,
            &decl,
            task,
        );
        am.activity_tasks().attached(AttachedProc {
            activity_at: None,
            pid,
            uid: PROVIDER_UID,
            process: PROVIDER_PACKAGE.to_owned(),
            thread: app.clone(),
        });
        assert!(
            am.activity_tasks().hosts_activity(pid),
            "the activity is in the stack before the stop"
        );
        am.force_stop_package(PROVIDER_PACKAGE);
        let activity = am.activity_tasks().hosts_activity(pid);
        let left = {
            let st = am.inner.state();
            (st.processes.len(), st.providers.len(), st.open_tasks.len())
        };
        assert_eq!(
            (left, activity),
            ((0, 0, 0), false),
            "after the force stop: (processes, providers, launch Tasks) left, and the activity's presence"
        );
        assert_eq!(*control.kills.lock().expect("kills"), [pid]);
    }

    /// BroadcastQueueImpl.onApplicationCleanupLocked (:721-756): a cold-started receiver process that dies after attachApplication and before finishAttachApplication releases the cold slot so the next cold broadcast starts its process immediately. Red with broadcasts_died_locked (pid-only lookup): the second package never starts.
    #[test]
    fn cold_start_death_before_finish_attach_releases_the_slot_and_starts_next() {
        let control = Arc::new(RecordingProcesses::default());
        let mut p1 = fixture::record("com.example.p1");
        p1.uid = 10_321;
        let mut p2 = fixture::record("com.example.p2");
        p2.uid = 10_322;
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![p1, p2],
            Default::default(),
        )));
        let permissions = Arc::new(Permissions::new(&packages.snapshot()));
        let am = ActivityManager::new(
            packages,
            permissions,
            control.clone(),
            Arc::new(Tasks::new(DisplayModel::default(), None, None).expect("the default display")),
            Arc::new(UiAgents::default()),
            Arc::new(DisplayCallbacks::default()),
            true,
            RootBack::default(),
            OrientationReshape::default(),
            true,
            uid_state::BACKGROUND_SETTLE_TIME_MS,
            true,
            true,
            true,
            Arc::new(crate::notification::NoForegroundNotices),
            HwTimeouts::default(),
            std::collections::BTreeSet::new(),
            CompatConfig::default(),
            Arc::new(crate::device_idle::PowerSaveAllowlist::default()),
        );
        let receiver = |pkg: &str, uid: u32| crate::broadcast_dispatch::Receiver {
            target: crate::broadcast_dispatch::Target::Manifest(
                crate::broadcast_dispatch::Component {
                    package: pkg.to_owned(),
                    class: ".R".to_owned(),
                },
            ),
            priority: 0,
            proc: ProcKey {
                name: pkg.to_owned(),
                uid,
            },
        };
        let b = crate::broadcast_dispatch::NewBroadcast {
            facts: crate::broadcast_dispatch::Facts {
                explicit: true,
                ..Default::default()
            },
            receivers: vec![
                receiver("com.example.p1", 10_321),
                receiver("com.example.p2", 10_322),
            ],
            ordered: false,
            result: Outcome {
                code: -1,
                data: None,
                extras: None,
            },
            result_to: None,
            payload: broadcasts_am::Payload {
                intent: Intent::default(),
                user: USER_SYSTEM,
                initial_sticky: false,
                grant: None,
            },
        };
        let (app, _) = waiting_caller();
        let pid = {
            let mut st = am.inner.state();
            let (_, actions) = am.inner.dispatch(&mut st, |d, p| d.enqueue(b, p));
            am.inner.perform(&mut st, actions);
            assert_eq!(*control.starts.lock().expect("starts"), ["com.example.p1"]);
            // attachApplication completed, finishAttachApplication has not run yet
            st.processes[0].attach = Attach::Bound(Attached {
                thread: app,
                program_pid: None,
                attached_at_ms: 0,
                _death: DeathRecipient::new(|| {}),
            });
            st.processes[0].pid
        };
        am.inner.app_died(pid, None);
        assert_eq!(
            *control.starts.lock().expect("starts"),
            ["com.example.p1", "com.example.p2"],
            "p1's death before finishAttach releases the cold slot so p2 starts immediately"
        );
    }

    /// A system package whose manifest is persistent, as install.rs keeps it: FLAG_SYSTEM | FLAG_PERSISTENT.
    fn persistent_system_app(package: &str, uid: u32) -> PackageRecord {
        let mut p = fixture::record(package);
        p.uid = uid;
        if let Some(app) = p.info.application_info.as_mut() {
            app.flags |= crate::packages::FLAG_SYSTEM | crate::packages::FLAG_PERSISTENT;
        }
        p
    }

    /// attachApplication of the process `pid`: its death is then the attached kind that app_died handles.
    fn attach_process(am: &ActivityManager, pid: i32) {
        let (thread, _) = waiting_caller();
        let mut st = am.inner.state();
        let r = st
            .processes
            .iter_mut()
            .find(|r| r.pid == pid)
            .expect("a process with that pid");
        r.attach = Attach::Bound(Attached {
            thread,
            program_pid: None,
            attached_at_ms: 0,
            _death: DeathRecipient::new(|| {}),
        });
    }

    /// A ServiceConnection that ignores everything: the system's own bind (account sessions, jobs) needs only the binder.
    struct IgnoredConnection;
    impl Interface for IgnoredConnection {}
    impl IServiceConnection for IgnoredConnection {
        fn r#connected(
            &self,
            _: Option<&ComponentName>,
            _: Option<&SpIBinder>,
            _: bool,
        ) -> binder::Result<()> {
            Ok(())
        }
    }

    /// An exported service `class` in the package's main process.
    fn with_service(mut p: PackageRecord, class: &str) -> PackageRecord {
        let mut c = fixture::component(p.name(), class);
        c.exported = true;
        p.info.services = Some(vec![Some(
            atl_parcelables::android::content::pm::ServiceInfo {
                component: c,
                ..Default::default()
            },
        )]);
        p
    }

    /// bringUpServiceLocked: a system bind (bindServiceAsUser, BIND_AUTO_CREATE) of a service whose process is not running starts it, also after the process was attached and ended
    /// (the empty-headless end, a death): AOSP keeps no record of an ended process, the next call cold-starts it.
    #[test]
    fn a_system_bind_cold_starts_the_service_process_again_after_its_attached_end() {
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            control.clone(),
            vec![with_service(
                fixture::record("com.example.auth"),
                "com.example.auth.Svc",
            )],
        );
        let intent = Intent {
            component: Some(ComponentName {
                package: "com.example.auth".to_owned(),
                class: "com.example.auth.Svc".to_owned(),
            }),
            ..Default::default()
        };
        let bind = |am: &ActivityManager| {
            let conn =
                BnServiceConnection::new_binder(IgnoredConnection, BinderFeatures::default());
            am.bind_service_as_system(&intent, conn.clone(), 1);
            conn
        };
        let first = bind(&am);
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            1,
            "cold start"
        );
        let pid = am.inner.state().processes[0].pid;
        attach_process(&am, pid);
        am.inner.state().processes[0].attach_finished = true;
        am.unbind_service_as_system(first);
        // the process ends (empty headless, or a death): its record leaves
        am.inner.app_died(pid, None);
        assert!(
            am.inner.state().processes.is_empty(),
            "no record of the ended process"
        );
        bind(&am);
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            2,
            "the bind starts the ended process again"
        );
    }

    /// startPersistentApps starts the main process with no launch; the attached death of that process starts it again (cleanUpApplicationRecordLocked).
    #[test]
    fn a_persistent_system_app_starts_at_boot_and_again_after_its_attached_death() {
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            control.clone(),
            vec![persistent_system_app("com.example.sys", 10_100)],
        );
        am.start_persistent_apps();
        let started = control.starts.lock().expect("starts").clone();
        assert_eq!(started.len(), 1, "one start at boot");
        let pid = am.inner.state().processes[0].pid;
        attach_process(&am, pid);
        am.inner.app_died(pid, None);
        assert_eq!(
            *control.starts.lock().expect("starts"),
            [started[0].clone(), started[0].clone()],
            "the death of the attached process restarts it"
        );
    }

    /// Both flags are needed: a persistent manifest in a package that is not a system package starts nothing (install.rs drops the flag at the scan; the table here keeps it).
    #[test]
    fn a_persistent_flag_outside_a_system_package_starts_nothing_at_boot() {
        let control = Arc::new(RecordingProcesses::default());
        let mut app = persistent_system_app("com.example.data", 10_101);
        if let Some(info) = app.info.application_info.as_mut() {
            info.flags &= !crate::packages::FLAG_SYSTEM;
        }
        let am = manager_over(control.clone(), vec![app]);
        am.start_persistent_apps();
        assert!(control.starts.lock().expect("starts").is_empty());
    }

    /// AMS isOnDeviceIdleAllowlistLOSP via appServicesRestrictedInBackgroundLOSP (:6337-6353): a system package named by allow-in-power-save exempts its appId from the background-start check,
    /// another package sharing that uid included (the check is by appId); a non-system package of that name, or a package not named, is not exempt (DeviceIdleController :2656-2675 MATCH_ANY_USER | MATCH_SYSTEM_ONLY).
    #[test]
    fn allow_in_power_save_exempts_a_system_package_uid() {
        let mut named = fixture::record("com.example.listed");
        named.uid = 10_400;
        if let Some(app) = named.info.application_info.as_mut() {
            app.flags |= crate::packages::FLAG_SYSTEM;
        }
        let mut shared = fixture::record("com.example.shared");
        shared.uid = 10_400;
        let mut data = fixture::record("com.example.data");
        data.uid = 10_401;
        let mut other = fixture::record("com.example.other");
        other.uid = 10_402;
        let am = manager_power_save(
            Arc::new(NoProcesses),
            vec![named, shared, data, other],
            &[
                "com.example.listed",
                "com.example.data",
                "com.example.absent",
            ],
        );
        assert!(am.inner.service_start_exempt("com.example.listed", 10_400));
        assert!(am.inner.service_start_exempt("com.example.shared", 10_400));
        assert!(
            !am.inner.service_start_exempt("com.example.data", 10_401),
            "not a system package"
        );
        assert!(!am.inner.service_start_exempt("com.example.other", 10_402));
    }

    /// A force stop or a freeze ends the process with its record, so the death that follows finds no record and restarts nothing; a frozen package starts nothing either.
    #[test]
    fn a_force_stop_or_a_freeze_restarts_no_persistent_app() {
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            control.clone(),
            vec![persistent_system_app("com.example.sys", 10_100)],
        );
        am.start_persistent_apps();
        let pid = am.inner.state().processes[0].pid;
        attach_process(&am, pid);
        am.force_stop_package("com.example.sys");
        am.inner.app_died(pid, None);
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            1,
            "force stop: no restart"
        );

        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            control.clone(),
            vec![persistent_system_app("com.example.sys", 10_100)],
        );
        am.start_persistent_apps();
        let pid = am.inner.state().processes[0].pid;
        attach_process(&am, pid);
        let frozen = am.freeze_package("com.example.sys");
        am.inner.app_died(pid, None);
        am.start_persistent_apps();
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            1,
            "freeze: no restart, and no start while frozen"
        );
        drop(frozen);
    }

    /// The last drop of nested freezes starts the launcher again when the first stop killed a live activity; a package with no activity on the stack is left stopped.
    #[test]
    fn the_last_thaw_relaunches_a_package_whose_activity_the_freeze_killed() {
        const MAIN: &str = "android.intent.action.MAIN";
        const LAUNCHER: &str = "android.intent.category.LAUNCHER";
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let starts = || control.starts.lock().expect("starts").len();
        start_provider_process(&am).expect("a start");
        drop(am.freeze_package(PROVIDER_PACKAGE));
        assert_eq!(starts(), 1, "no activity: nothing to bring back");

        let mut record = fixture::record(PROVIDER_PACKAGE);
        record.uid = PROVIDER_UID;
        record.info.activities = Some(vec![Some(fixture::activity(PROVIDER_PACKAGE, ".Main"))]);
        record.intents.push(ComponentIntents {
            kind: Kind::ActivityIntents,
            name: ".Main".to_owned(),
            intents: vec![fixture::filter(&[MAIN], &[LAUNCHER])],
        });
        let next = am.inner.packages.snapshot().with_records(vec![record]);
        am.inner.packages.publish(next);
        // the launcher's start puts its activity on the stack
        am.start_launcher(PROVIDER_PACKAGE, None).expect("a start");
        let first = am.freeze_package(PROVIDER_PACKAGE);
        let second = am.freeze_package(PROVIDER_PACKAGE);
        drop(first);
        assert_eq!(starts(), 2, "still frozen");
        drop(second);
        assert_eq!(starts(), 3, "thawed");
    }

    /// The daemon's stop (SIGTERM): the deaths its exit brings restart nothing.
    #[test]
    fn a_daemon_stop_restarts_no_persistent_app() {
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            control.clone(),
            vec![persistent_system_app("com.example.sys", 10_100)],
        );
        am.start_persistent_apps();
        let pid = am.inner.state().processes[0].pid;
        attach_process(&am, pid);
        am.stop_restarts();
        am.inner.app_died(pid, None);
        assert_eq!(control.starts.lock().expect("starts").len(), 1);
    }

    /// A process that never attaches ends at its start timeout and is not restarted: a broken app would restart at every timeout (AOSP restarts here; ATL has no backoff).
    #[test]
    fn a_persistent_app_that_never_attaches_is_not_restarted() {
        let control = Arc::new(RecordingProcesses::default());
        let am = manager_over(
            control.clone(),
            vec![persistent_system_app("com.example.sys", 10_100)],
        );
        am.start_persistent_apps();
        let start_seq = am.inner.state().processes[0].start_seq;
        am.inner.process_start_timed_out(start_seq);
        assert_eq!(control.starts.lock().expect("starts").len(), 1);
    }

    /// A launcher record waiting for its process leaves with the process's force stop (process_died drops it), and the attach announced afterwards launches nothing: attach_activities
    /// finds no process record. Red: the activity is in the stack.
    #[test]
    fn a_waiting_launcher_dies_with_a_force_stopped_process() {
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        start_provider_process(&am).expect("the provider process starts");
        let (app, _) = waiting_caller();
        let host = am.inner.state().processes[0].pid;
        let task = am.inner.tasks.new_task(
            PROVIDER_UID,
            PROVIDER_PACKAGE,
            host,
            TaskSize {
                width: 1080,
                height: 1920,
            },
        );
        let now = am.inner.now_ms();
        let (pid, start_seq) = {
            let mut st = am.inner.state();
            st.uids.on_task_added(PROVIDER_UID, now);
            st.open_tasks.insert(task, PROVIDER_UID);
            st.processes[0].attach = Attach::Bound(Attached {
                thread: app.clone(),
                program_pid: None,
                attached_at_ms: 0,
                _death: DeathRecipient::new(|| {}),
            });
            (st.processes[0].pid, st.processes[0].start_seq)
        };
        let decl = fixture::activity(PROVIDER_PACKAGE, PROVIDER_CLASS);
        am.activity_tasks().push_root(
            pid,
            PROVIDER_UID,
            PROVIDER_PACKAGE,
            activity_task::CATEGORY_LAUNCHER,
            &decl,
            task,
        );
        am.force_stop_package(PROVIDER_PACKAGE);
        // the death dropped the waiting record; the attach announced after it finds no process record and registers nothing
        am.inner.attach_activities(start_seq);
        assert!(
            !am.activity_tasks().waits(pid) && !am.activity_tasks().hosts_activity(pid),
            "no activity is registered after the death"
        );
    }

    /// The start every caller reaches: start_process_locked for the provider package's default process, under the state lock.
    const REOPEN: &str = "com.example.reopen";
    const REOPEN_SERVICE: &str = "com.example.reopen.Svc";

    /// An app with a launcher activity and a service, its launcher started, attached, and its Task then removed with the process not yet reported dead: the window's close.
    fn closed_app(control: &Arc<RecordingProcesses>) -> (ActivityManager, TaskId) {
        const MAIN: &str = "android.intent.action.MAIN";
        const LAUNCHER: &str = "android.intent.category.LAUNCHER";
        let mut record = with_service(fixture::record(REOPEN), REOPEN_SERVICE);
        record.info.activities = Some(vec![Some(fixture::activity(REOPEN, ".Main"))]);
        record.intents.push(ComponentIntents {
            kind: Kind::ActivityIntents,
            name: ".Main".to_owned(),
            intents: vec![fixture::filter(&[MAIN], &[LAUNCHER])],
        });
        let am = manager_over(control.clone(), vec![record]);
        am.start_launcher(REOPEN, None).expect("a start");
        attach_process(&am, 1);
        am.inner.state().processes[0].attach_finished = true;
        let task = am.inner.tasks.hosted_by(1)[0];
        am.remove_task(task);
        am.inner.kill_task_processes(task);
        assert_eq!(*control.kills.lock().expect("kills"), [1]);
        (am, task)
    }

    fn bind_reopen(am: &ActivityManager) {
        let intent = Intent {
            component: Some(ComponentName {
                package: REOPEN.to_owned(),
                class: REOPEN_SERVICE.to_owned(),
            }),
            ..Default::default()
        };
        let conn = BnServiceConnection::new_binder(IgnoredConnection, BinderFeatures::default());
        am.bind_service_as_system(&intent, conn, 1);
    }

    /// A killed process is no target (ProcessRecord.killLocked): a launch before its death is reported makes a new record, started at that death (handlePredecessorProcDied),
    /// which keeps its Task and activity. Red when the launch joins the killed record: no second start, and the death leaves nothing.
    #[test]
    fn a_launch_before_the_killed_process_dies_starts_after_its_death() {
        let control = Arc::new(RecordingProcesses::default());
        let (am, _) = closed_app(&control);
        am.start_launcher(REOPEN, None).expect("a start");
        let starts = || control.starts.lock().expect("starts").len();
        assert_eq!(starts(), 1, "the predecessor still lives");
        am.inner.app_died(1, None);
        assert_eq!(starts(), 2);
        let pids: Vec<i32> = am.inner.state().processes.iter().map(|r| r.pid).collect();
        assert_eq!(pids, [2]);
        let tasks = am.inner.tasks.hosted_by(2);
        assert_eq!(tasks.len(), 1, "the new Task is the new process's");
        assert!(am.inner.atm.hosts_activity(2));
    }

    #[test]
    fn a_bind_before_the_killed_process_dies_starts_after_its_death() {
        let control = Arc::new(RecordingProcesses::default());
        let (am, _) = closed_app(&control);
        bind_reopen(&am);
        assert_eq!(control.starts.lock().expect("starts").len(), 1);
        am.inner.app_died(1, None);
        assert_eq!(control.starts.lock().expect("starts").len(), 2);
        let st = am.inner.state();
        assert_eq!(st.processes.len(), 1);
        assert!(
            st.services.held_by(2, REOPEN, st.processes[0].uid).bound,
            "the binding waits for the new process"
        );
    }

    /// PROC_KILL_TIMEOUT: a predecessor that never dies cancels the waiting start (handleProcessStartOrKillTimeoutLocked).
    #[test]
    fn a_predecessor_that_does_not_die_cancels_the_waiting_start() {
        let control = Arc::new(RecordingProcesses::default());
        let (am, _) = closed_app(&control);
        am.start_launcher(REOPEN, None).expect("a start");
        let start_seq = am.inner.state().processes[1].start_seq;
        am.inner.predecessor_timed_out(start_seq);
        am.inner.app_died(1, None);
        assert_eq!(control.starts.lock().expect("starts").len(), 1);
        assert!(am.inner.state().processes.is_empty());
        assert_eq!(*control.kills.lock().expect("kills"), [1]);
    }

    fn start_provider_process(am: &ActivityManager) -> std::io::Result<()> {
        let mut st = am.inner.state();
        let packages = am.inner.packages.snapshot();
        let p = packages
            .by_name(PROVIDER_PACKAGE)
            .expect("the provider package is installed");
        am.inner
            .start_process_locked(&mut st, p, Some(PROVIDER_PACKAGE), None, None)
    }

    /// Starts process `process_name` of the provider package; its host pid when accepted (the record the start leaves is found by its name).
    fn start_provider_process_as(am: &ActivityManager, process_name: &str) -> std::io::Result<i32> {
        let mut st = am.inner.state();
        let packages = am.inner.packages.snapshot();
        let p = packages
            .by_name(PROVIDER_PACKAGE)
            .expect("the provider package is installed");
        am.inner
            .start_process_locked(&mut st, p, Some(process_name), None, None)?;
        Ok(st
            .processes
            .iter()
            .find(|r| r.process_name == process_name)
            .expect("the start recorded its process")
            .pid)
    }

    /// PackageFreezer.freezePackage counts: two freezes need two drops. A frozen package's start is refused (ComputerEngine.getPackageStartability :3643, the text
    /// PackageManagerService :4642); the first start after the last drop runs. Red before the gate: the start goes through.
    #[test]
    fn a_frozen_package_does_not_start() {
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let first = am.freeze_package(PROVIDER_PACKAGE);
        let second = am.freeze_package(PROVIDER_PACKAGE);
        let refused = start_provider_process(&am).expect_err("frozen: the start is refused");
        assert_eq!(
            refused.to_string(),
            format!("Package {PROVIDER_PACKAGE} is currently frozen!")
        );
        drop(first);
        start_provider_process(&am).expect_err("one freeze left: still refused");
        drop(second);
        start_provider_process(&am).expect("unfrozen: the start runs");
        assert_eq!(
            control.starts.lock().expect("starts").len(),
            1,
            "only the unfrozen start reached the control"
        );
    }

    /// A start takes its record from a snapshot taken before the state lock; a publish while it waits must not start the old record: start_process_locked re-reads
    /// the record under the lock. Red before the re-read: the process starts with the stale target SDK.
    #[test]
    fn a_start_waiting_for_the_lock_takes_the_published_record() {
        const UPDATED_TARGET_SDK: i32 = 30;
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let update = am.inner.state();
        let (taken_tx, taken_rx) = std::sync::mpsc::channel();
        let inner = Arc::clone(&am.inner);
        let racer = std::thread::spawn(move || {
            let snapshot = inner.packages.snapshot();
            taken_tx.send(()).expect("the test waits for the snapshot");
            let p = snapshot
                .by_name(PROVIDER_PACKAGE)
                .expect("the provider package is installed");
            let mut st = inner.state();
            inner.start_process_locked(&mut st, p, Some(PROVIDER_PACKAGE), None, None)
        });
        taken_rx.recv().expect("the start took its snapshot");
        // the update publishes the package with another target SDK while the start waits for the lock
        let mut updated = fixture::record(PROVIDER_PACKAGE);
        updated.uid = PROVIDER_UID;
        updated
            .info
            .application_info
            .as_mut()
            .expect("the fixture's application info")
            .target_sdk_version = UPDATED_TARGET_SDK;
        let next = am.inner.packages.snapshot().with_records(vec![updated]);
        am.inner.packages.publish(next);
        drop(update);
        racer
            .join()
            .expect("the racing start")
            .expect("the start is not refused");
        assert_eq!(
            *control.target_sdks.lock().expect("target_sdks"),
            [UPDATED_TARGET_SDK]
        );
        // the empty config of this test disables nothing, so the start carries only the changes ATL holds off (Toast.CHANGE_TEXT_TOASTS_IN_THE_SYSTEM)
        assert_eq!(
            *control.disabled.lock().expect("disabled"),
            [vec![147_798_919_i64]]
        );
    }

    /// A start whose caller holds a record from before a publish takes the published process name: start_process_locked's default comes from the record it reads under the lock.
    /// Red: the default came from the caller's record (the old name).
    #[test]
    fn a_start_with_a_stale_record_takes_the_published_process_name() {
        const RENAMED: &str = "com.example.provider:renamed";
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let stale = am.inner.packages.snapshot();
        let mut updated = fixture::record(PROVIDER_PACKAGE);
        updated.uid = PROVIDER_UID;
        updated
            .info
            .application_info
            .as_mut()
            .expect("the fixture's application info")
            .process_name = Some(RENAMED.to_owned());
        let next = am.inner.packages.snapshot().with_records(vec![updated]);
        am.inner.packages.publish(next);
        let stale_record = stale
            .by_name(PROVIDER_PACKAGE)
            .expect("the provider package is installed");
        let mut st = am.inner.state();
        am.inner
            .start_process_locked(&mut st, stale_record, None, None, None)
            .expect("the start is not refused");
        assert_eq!(*control.starts.lock().expect("starts"), [RENAMED]);
    }

    /// A launch of a package whose publish removed its launcher is refused, though the caller's record still has one. Red: the start went through.
    #[test]
    fn a_launch_after_an_update_removed_the_launcher_is_refused() {
        const MAIN: &str = "android.intent.action.MAIN";
        const LAUNCHER: &str = "android.intent.category.LAUNCHER";
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        let mut with_launcher = fixture::record(PROVIDER_PACKAGE);
        with_launcher.uid = PROVIDER_UID;
        with_launcher.info.activities =
            Some(vec![Some(fixture::activity(PROVIDER_PACKAGE, ".Main"))]);
        with_launcher.intents.push(ComponentIntents {
            kind: Kind::ActivityIntents,
            name: ".Main".to_owned(),
            intents: vec![fixture::filter(&[MAIN], &[LAUNCHER])],
        });
        let next = am
            .inner
            .packages
            .snapshot()
            .with_records(vec![with_launcher]);
        am.inner.packages.publish(next);
        let stale = am.inner.packages.snapshot();
        let mut updated = fixture::record(PROVIDER_PACKAGE);
        updated.uid = PROVIDER_UID;
        let next = am.inner.packages.snapshot().with_records(vec![updated]);
        am.inner.packages.publish(next);
        let stale_record = stale
            .by_name(PROVIDER_PACKAGE)
            .expect("the provider package is installed");
        let mut st = am.inner.state();
        assert!(
            am.inner
                .start_process_locked(
                    &mut st,
                    stale_record,
                    None,
                    Some(&Root::Launcher(None)),
                    None
                )
                .is_err(),
            "a launch whose published package has no launcher is refused"
        );
        assert!(
            control.starts.lock().expect("starts").is_empty(),
            "nothing started"
        );
    }

    /// freezePackage stops and counts in one hold (PackageFreezer.java :65-97). Four racers start processes of the package in a tight loop, each under its own process name
    /// (each start is real); the freeze lands among them. Once it returns, the kills are exactly the starts accepted before it: a refused start kills nothing.
    /// Red with the stop and the count in two holds: a start accepted between them is neither killed nor refused.
    #[test]
    fn freeze_kills_every_accepted_start() {
        const RACERS: usize = 4;
        const STARTS: usize = 64;
        for round in 0..200 {
            let control = Arc::new(RecordingProcesses::default());
            let am = provider_manager(Arc::clone(&control));
            let gate = Arc::new(std::sync::Barrier::new(RACERS + 1));
            let racers: Vec<_> = (0..RACERS)
                .map(|r| {
                    let (am, gate) = (am.clone(), Arc::clone(&gate));
                    std::thread::spawn(move || {
                        gate.wait();
                        (0..STARTS)
                            .filter_map(|s| {
                                let name = format!("{PROVIDER_PACKAGE}:r{r}s{s}");
                                start_provider_process_as(&am, &name).ok()
                            })
                            .collect::<Vec<i32>>()
                    })
                })
                .collect();
            gate.wait();
            let frozen = am.freeze_package(PROVIDER_PACKAGE);
            let mut accepted: Vec<i32> = racers
                .into_iter()
                .flat_map(|t| t.join().expect("a racing start"))
                .collect();
            let mut killed = control.kills.lock().expect("kills").clone();
            drop(frozen);
            accepted.sort_unstable();
            killed.sort_unstable();
            assert_eq!(
                killed, accepted,
                "round {round}: the freeze kills the starts accepted before it, and a refused start kills nothing"
            );
        }
    }

    /// A process of (process, uid) that another package owns cannot publish this provider (publishContentProviders matches the publisher's package): the request gets
    /// no provider, starts nothing, and waits for nothing.
    #[test]
    fn provider_is_refused_when_another_package_owns_its_process() {
        let control = Arc::new(RecordingProcesses::default());
        let am = provider_manager(Arc::clone(&control));
        am.inner.state().processes.push(ProcessRecord {
            package: "com.example.other".to_owned(),
            process_name: PROVIDER_PACKAGE.to_owned(),
            uid: PROVIDER_UID,
            start_seq: 1,
            pid: 77,
            disabled_compat_changes: vec![],
            attach: Attach::None,
            launch_activity: false,
            instr: None,
            attach_finished: false,
            touched: 0,
            started: 0,
            kill_reason: None,
            group: None,
        });
        let (caller, told) = waiting_caller();
        assert!(ask_for_provider(&am, &caller).is_none());
        assert!(am.inner.state().providers.is_empty());
        assert!(control.starts.lock().expect("starts").is_empty());
        assert!(told.lock().expect("told").is_empty());
    }

    /// The global configuration's locale: the host's UI language tag as given, else AOSP's en-US (LocaleList needs one; ActivityThread.handleBindApplication).
    #[test]
    fn global_configuration_locale_is_the_host_tag_or_the_default() {
        let display = DisplayModel::default();
        let config = global_configuration(&display, Some("zh-TW"), Night::No, false);
        assert_eq!(config.locale_list.as_deref(), Some("zh-TW"));
        let config = global_configuration(&display, None, Night::No, false);
        assert_eq!(config.locale_list.as_deref(), Some("en-US"));
    }

    /// screenLayout by hand (screen_layout.rs tests give the rule) with en-US's LTR (0x40) and ROUND_NO (0x100): the phone's 1080x2400 px at 420 dpi is 411x914 dp, 0x10000162 (NORMAL, LONG_YES, COMPAT, LTR, ROUND_NO); the 1920x1200 px tablet at 160 dpi is 0x10000154 (XLARGE, LONG_NO, COMPAT, LTR, ROUND_NO).
    /// A 1000x1000 px Task at 420 dpi is 381x381 dp: SMALL, LONG_NO and no COMPAT (the display has it), so 0x11 in the override; the merged configuration keeps the display's LTR and ROUND_NO: 0x151.
    #[test]
    fn screen_layout_is_the_display_rule_and_a_task_reduces_it() {
        let phone = DisplayModel {
            width: 1080,
            height: 2400,
            dpi: 420,
            ..DisplayModel::default()
        };
        assert_eq!(
            global_configuration(&phone, None, Night::No, false).screen_layout,
            0x1000_0162
        );
        let tablet = DisplayModel {
            width: 1920,
            height: 1200,
            dpi: 160,
            ..DisplayModel::default()
        };
        assert_eq!(
            global_configuration(&tablet, None, Night::No, false).screen_layout,
            0x1000_0154
        );
        let task = TaskSize {
            width: 1000,
            height: 1000,
        };
        assert_eq!(task_override(&phone, task).screen_layout, 0x11);
        assert_eq!(
            task_configuration(&phone, None, Night::No, false, task).screen_layout,
            0x151
        );
    }

    /// The sent override is the merged one (the default display's override = the global configuration, RootWindowContainer.dispatchConfigurationToChild:611-614), so it carries the night bits:
    /// a relayout reply that takes the new seq before the change item still changes the activity's uiMode. By hand: TYPE_NORMAL 0x1 | NIGHT_YES 0x20 = 0x21, | NIGHT_NO 0x10 = 0x11 (Configuration.java); seq 1 after one change.
    #[test]
    fn sent_override_carries_the_global_night() {
        let display = DisplayModel::default();
        let tasks: Tasks<()> = Tasks::new(display, None, None)
            .expect("the default display")
            .with_night(Night::Desktop { dark: true });
        let size = TaskSize {
            width: 800,
            height: 600,
        };
        let task = tasks.new_task(10_003, "com.example", 4242, size);
        assert_eq!(
            sent_task_override(&tasks, &display, task, size).ui_mode,
            0x21
        );
        tasks.set_night(Night::Desktop { dark: false });
        let over = sent_task_override(&tasks, &display, task, size);
        assert_eq!((over.ui_mode, over.seq), (0x11, 1));
    }

    /// LAYOUTDIR from the locale (TextUtils.getLayoutDirectionFromLocale, TextUtils.java:2131-2138; Configuration.setLayoutDirection, Configuration.java:2419-2424) and ROUND_NO (DisplayContent.java:2493-2496), by hand: en-US is LTR (0x40); ar, he and fa are RTL (0x80) with the phone's SIZE and LONG; a Task of the display keeps the locale's bit and ROUND_NO: 0x11 | 0x80 | 0x100 = 0x191.
    #[test]
    fn layout_direction_follows_the_locale_and_round_is_no() {
        let phone = DisplayModel {
            width: 1080,
            height: 2400,
            dpi: 420,
            ..DisplayModel::default()
        };
        assert_eq!(
            global_configuration(&phone, Some("en-US"), Night::No, false).screen_layout,
            0x1000_0162
        );
        for tag in ["ar", "he", "fa"] {
            assert_eq!(
                global_configuration(&phone, Some(tag), Night::No, false).screen_layout,
                0x1000_01A2,
                "{tag}"
            );
        }
        let task = TaskSize {
            width: 1000,
            height: 1000,
        };
        assert_eq!(
            task_configuration(&phone, Some("ar"), Night::No, false, task).screen_layout,
            0x191
        );
    }

    /// The declared 411x914 dp at 160 dpi (px = dp) and 256 dpi (px = dp x 1.6): 411 x 1.6 = 657.6 -> 658 px, 914 x 1.6 = 1462.4 -> 1462 px.
    /// Back to dp as global_configuration does (px / 1.6, rounded): 658 / 1.6 = 411.25 -> 411, 1462 / 1.6 = 913.75 -> 914. The smallest width is 411 at both densities.
    #[test]
    fn global_configuration_of_a_declared_display_is_411_dp_at_every_density() {
        let declared = Declaration {
            width_dp: 411,
            height_dp: 914,
        };
        for (dpi, px) in [(160, (411, 914)), (256, (658, 1462))] {
            let monitor = DisplayModel {
                dpi,
                ..DisplayModel::default()
            };
            let display =
                DisplayModel::of(monitor, Some(declared)).expect("411x914 dp is in bounds");
            assert_eq!((display.width, display.height), px);
            let config = global_configuration(&display, None, Night::No, false);
            assert_eq!(config.density_dpi, dpi);
            assert_eq!(
                (config.screen_width_dp, config.screen_height_dp),
                (411, 914)
            );
            assert_eq!(config.smallest_screen_width_dp, 411);
        }
    }

    /// The input fields (computeScreenConfiguration over the listed devices): the touchscreen follows the declared feature (`--mouse-touch`), the rest is the same: QWERTY (2), NONAV (1), keyboards not hidden (1), navigation hidden (2).
    #[test]
    fn global_configuration_input_fields_follow_the_devices() {
        for (touchscreen, want) in [(true, 3), (false, 1)] {
            let c = global_configuration(&DisplayModel::default(), None, Night::No, touchscreen);
            assert_eq!(
                (
                    c.touchscreen,
                    c.keyboard,
                    c.navigation,
                    c.keyboard_hidden,
                    c.hard_keyboard_hidden,
                    c.navigation_hidden
                ),
                (want, 2, 1, 1, 1, 2),
                "touchscreen {touchscreen}"
            );
        }
    }

    /// DisplayContent.computeScreenConfiguration:2486-2488 + computeScreenAppConfiguration:2458: bounds, appBounds and maxBounds of the global configuration are the display from the origin.
    #[test]
    fn global_configuration_bounds_are_the_display() {
        let display = DisplayModel {
            width: 1440,
            height: 900,
            ..DisplayModel::default()
        };
        let w = global_configuration(&display, None, Night::No, false).window_configuration;
        let want = Rect {
            left: 0,
            top: 0,
            right: 1440,
            bottom: 900,
        };
        assert_eq!(
            (w.bounds, w.app_bounds, w.max_bounds),
            (want.clone(), Some(want.clone()), want)
        );
    }

    /// Configuration.java: uiMode = TYPE_NORMAL 0x01 | NIGHT_NO 0x10 (AOSP's default, 0x11) or NIGHT_YES 0x20 (0x21). The global configuration and a Task's merged one carry the night state's bits; following a light desktop equals the default.
    #[test]
    fn ui_mode_of_the_configuration_is_the_night_states() {
        let display = DisplayModel::default();
        let size = TaskSize {
            width: 800,
            height: 600,
        };
        for (night, want) in [
            (Night::No, 0x11),
            (Night::Desktop { dark: false }, 0x11),
            (Night::Desktop { dark: true }, 0x21),
        ] {
            assert_eq!(
                global_configuration(&display, None, night, false).ui_mode,
                want
            );
            assert_eq!(
                task_configuration(&display, None, night, false, size).ui_mode,
                want,
                "a Task's configuration keeps the global uiMode"
            );
        }
    }

    /// Counts requestFinish calls; `fail` answers each with DEAD_OBJECT (the app died before the oneway call landed).
    struct Callback {
        calls: AtomicU32,
        fail: bool,
    }

    impl Callback {
        fn new(fail: bool) -> Self {
            Callback {
                calls: AtomicU32::new(0),
                fail,
            }
        }

        fn calls(&self) -> u32 {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Interface for Callback {}

    impl IRequestFinishCallback for Callback {
        fn r#requestFinish(&self) -> binder::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(StatusCode::DEAD_OBJECT.into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn unknown_token_sends_nothing() {
        let cb = Callback::new(false);
        assert!(!back_pressed(false, Some(&cb)));
        assert_eq!(cb.calls(), 0);
    }

    #[test]
    fn known_token_sends_one_request_finish() {
        let cb = Callback::new(false);
        assert!(back_pressed(true, Some(&cb)));
        assert_eq!(cb.calls(), 1);
    }

    #[test]
    fn failed_send_is_logged_not_a_panic() {
        let cb = Callback::new(true);
        assert!(back_pressed(true, Some(&cb)));
        assert_eq!(cb.calls(), 1);
    }

    #[test]
    fn no_callback_sends_nothing() {
        assert!(!back_pressed(true, None));
    }

    #[test]
    fn get_task_for_activity_without_inner_answers_invalid_task_id() {
        let controller = ActivityClientController {
            buckets: Arc::new(ReportedBuckets::default()),
            inner: Weak::new(),
            back_finish: true,
            root_back: RootBack::default(),
            orientation_reshape: OrientationReshape::default(),
        };
        assert_eq!(
            controller
                .r#getTaskForActivity(None, false)
                .expect("getTaskForActivity"),
            INVALID_TASK_ID
        );
    }

    /// Minimize keeps the move to the back; Close turns it into the pre-Android-12 finish; a plain finish stays a finish under both.
    #[test]
    fn root_back_policy() {
        let back = Back::TaskToBack {
            uid: 10_001,
            task: TaskId::from_raw(1).expect("task number"),
        };
        assert_eq!(under_policy(back, RootBack::Minimize), back);
        assert_eq!(under_policy(back, RootBack::Close), Back::Finish);
        assert_eq!(under_policy(Back::Finish, RootBack::Minimize), Back::Finish);
        assert_eq!(under_policy(Back::Finish, RootBack::Close), Back::Finish);
    }

    /// AppOpsManager.OP_TAKE_AUDIO_FOCUS: MODE_FOREGROUND by default, no capability.
    const OP_TAKE_AUDIO_FOCUS: i32 = 32;

    /// A Task of `uid` shown by the process `pid` (its launch Task: the process's death drops it).
    fn hosted_task(am: &ActivityManager, uid: u32, pid: i32) -> TaskId {
        am.inner.tasks.new_task(
            uid,
            "com.example.app",
            pid,
            TaskSize {
                width: 480,
                height: 800,
            },
        )
    }

    /// An attached ProcessRecord for foreground-settle tests; tests call `app_died` / `force_stop_package` directly so no binder death link is registered.
    fn attached_process(uid: u32, pid: i32, launch_activity: bool) -> ProcessRecord {
        let (thread, _) = waiting_caller();
        ProcessRecord {
            package: "com.example.app".into(),
            process_name: "com.example.app".into(),
            uid,
            start_seq: i64::from(pid),
            pid,
            disabled_compat_changes: vec![],
            attach: Attach::Bound(Attached {
                thread,
                program_pid: Some(pid),
                attached_at_ms: 0,
                _death: DeathRecipient::new(|| {}),
            }),
            launch_activity,
            instr: None,
            attach_finished: true,
            touched: 0,
            started: 0,
            kill_reason: None,
            group: None,
        }
    }

    /// Pins that once a uid's Task ends and its last process dies (or is force-stopped), a new process restarting 1 s later gets no 5 s foreground settle (AppOpsUidStateTrackerImpl.updateUidProcState :242-248, commitUidPendingState :402-405); break: omitting `process_out_locked` in `app_died` or `force_stop_package_locked`.
    #[test]
    fn last_process_death_ends_foreground_settle() {
        const UID: u32 = 10_401;
        let am = no_app_manager();
        let task = hosted_task(&am, UID, 41);
        let t = am.inner.now_ms();
        {
            let mut st = am.inner.state();
            st.open_tasks.insert(task, UID);
            st.uids.on_task_added(UID, t);
            st.processes.push(attached_process(UID, 41, true));
        }
        am.inner.task_gone(task);
        am.inner.app_died(41, None);
        am.inner
            .state()
            .processes
            .push(attached_process(UID, 42, false));
        let mut view = am.uid_view(UID);
        view.now = view.restricted_since.unwrap_or(t) + 1_000;
        assert_eq!(view.state, Some(ProcessState::CachedEmpty));
        assert_eq!(view.restricted_since, None);
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &view),
            app_ops::IGNORED
        );
        let task2 = TaskId::from_raw(2).expect("task id");
        let t2 = am.inner.now_ms();
        {
            let mut st = am.inner.state();
            st.open_tasks.insert(task2, UID);
            st.uids.on_task_added(UID, t2);
        }
        am.inner.task_gone(task2);
        am.force_stop_package("com.example.app");
        am.inner
            .state()
            .processes
            .push(attached_process(UID, 43, false));
        let mut view = am.uid_view(UID);
        view.now = view.restricted_since.unwrap_or(t2) + 1_000;
        assert_eq!(view.restricted_since, None);
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &view),
            app_ops::IGNORED
        );
    }

    /// Pins that a uid whose Task ends while its process stays alive keeps the 5 s foreground settle (AppOpsUidStateTrackerImpl.updateUidProcState :262-277); break: clearing `restricted_since` in `task_gone_locked` while a live process remains.
    #[test]
    fn surviving_process_keeps_foreground_settle() {
        const UID: u32 = 10_402;
        let am = no_app_manager();
        let task = hosted_task(&am, UID, 51);
        let t = am.inner.now_ms();
        {
            let mut st = am.inner.state();
            st.open_tasks.insert(task, UID);
            st.uids.on_task_added(UID, t);
            st.processes.push(attached_process(UID, 51, true));
        }
        am.inner.task_gone(task);
        let view = am.uid_view(UID);
        assert_eq!(view.state, Some(ProcessState::CachedEmpty));
        let since = view.restricted_since.expect("live process keeps settle");
        let at = |now| UidView { now, ..view };
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &at(since + 4_999)),
            app_ops::ALLOWED
        );
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &at(since + 5_000)),
            app_ops::IGNORED
        );
    }

    /// Pins that when one of a uid's two attached processes dies with its Task, the surviving process keeps the 5 s foreground settle until it also dies (AppOpsUidStateTrackerImpl.updateUidProcState :242-243, :262-277); break: calling `on_uid_gone` on any process death without checking for another attached process of the uid.
    #[test]
    fn one_of_two_processes_dying_keeps_foreground_settle() {
        const UID: u32 = 10_403;
        let am = no_app_manager();
        let task = hosted_task(&am, UID, 61);
        let t = am.inner.now_ms();
        {
            let mut st = am.inner.state();
            st.open_tasks.insert(task, UID);
            st.uids.on_task_added(UID, t);
            st.processes.push(attached_process(UID, 61, true));
            st.processes.push(attached_process(UID, 62, false));
        }
        am.inner.app_died(61, None);
        let view = am.uid_view(UID);
        assert_eq!(view.state, Some(ProcessState::CachedEmpty));
        let since = view.restricted_since.expect("second process keeps settle");
        let at = |now| UidView { now, ..view };
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &at(since + 1_000)),
            app_ops::ALLOWED
        );
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &at(since + 5_000)),
            app_ops::IGNORED
        );
        am.inner.app_died(62, None);
        am.inner
            .state()
            .processes
            .push(attached_process(UID, 63, false));
        let mut view = am.uid_view(UID);
        assert_eq!(view.restricted_since, None);
        view.now = since + 1_000;
        assert_eq!(
            appops::eval_mode(OP_TAKE_AUDIO_FOCUS, app_ops::FOREGROUND, &view),
            app_ops::IGNORED
        );
    }

    #[test]
    fn check_permission_refuses_ungranted_uid_and_allows_system() {
        let am = manager_over(Arc::new(NoProcesses), Vec::new());
        assert_eq!(
            am.r#checkPermission(Some("android.permission.CAMERA"), 0, 10_000)
                .expect("check"),
            -1
        );
        assert_eq!(
            am.r#checkPermission(
                Some("android.permission.CAMERA"),
                0,
                permission::SYSTEM_UID as i32,
            )
            .expect("check"),
            0
        );
    }
}
