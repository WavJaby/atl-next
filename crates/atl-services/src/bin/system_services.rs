// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-system-services: registers the M2 services and the window service with servicemanager (`activity`, `package`, `display`, `window`, as Context.ACTIVITY_SERVICE / PACKAGE_SERVICE /
//! DISPLAY_SERVICE / WINDOW_SERVICE / INPUT_METHOD_SERVICE name them) and the compositor registry (compositor_registry.rs: how an app's in-process SurfaceFlinger gets registered) and serves them on libbinder's thread pool, until killed. Runs as the system uid: servicemanager accepts addService from it. The packages are
//! installed at start from the sessions atld holds files for (`--session`), the shared libraries and the display come from arguments (`--monitor`, `--declare-display`: display_model.rs; omitted, the model's default and no declaration). Processes are started
//! and killed through the control connection atld passes as stdin ([`atl_services::process_control`]).
//! Prints `services: ready` once all are registered; non-OK replies are counted on stderr (atl-diag).

// the converter's rlib, on the crate search path build.rs sets (no cargo dependency names it)
extern crate binder;
// librustutils: the process's system properties (ro.opengles.version, which atld writes into the services' property area)
extern crate rustutils;
// the converter's one libatl_diag, which the AIDL crates' reply hook counts into (atl-services lib.rs)
extern crate atl_diag;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use atl_aidl::aidl::android::app::IActivityManager::BnActivityManager;
use atl_aidl::aidl::android::content::pm::IPackageManager::BnPackageManager;
use atl_services::activity::{ActivityManager, OrientationReshape, RootBack};
use atl_services::app_id::AppIds;
use atl_services::install;
use atl_services::key_attestation;
use atl_services::package::PackageManager;
use atl_services::package_settings::{self, PackageSettings, keystore_top};
use atl_services::package_state::PackageUserStates;
use atl_services::packages::{PackageRecord, PackageTable, Packages, Permissions};
use atl_services::process_control::ControlSocket;
use atl_services::ui_agents::UiAgents;
use atl_services_types::compat_config::CompatConfig;
use atl_services_types::compositor_registry;
use atl_services_types::default_permissions::DefaultGrants;
use atl_services_types::display_model::{Declaration, DisplayModel};
use atl_services_types::hw_timeouts::HwTimeouts;
use atl_services_types::native_libs::SupportedAbi;
use atl_services_types::system_config::SystemConfig;
use binder::{BinderFeatures, ProcessState};
use clap::Parser;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

#[derive(Parser)]
struct Args {
    /// /data/app's host dir, writable: where an app's PackageInstaller sessions are staged (installer_session.rs). Omitted: openSession answers that there is no install path.
    #[arg(long)]
    stage_dir: Option<std::path::PathBuf>,
    /// An install session the host holds files for (repeat, in install order), by its id. Installed at start through the control socket (atl_services::install): the installer's parse is the
    /// package, its uid the appId allocator's (atl_services::app_id).
    #[arg(long = "session")]
    sessions: Vec<u32>,
    /// An installed /data package (repeat, name order): atld's `apps/<name>/apk` holding a base APK. Scanned in place at `/data/app/<name>` after the system packages, before the sessions.
    #[arg(long = "data-package")]
    data_packages: Vec<String>,
    /// A device ABI with its instruction set (repeat, preferred first): `<abi>=<isa>` (ro.product.cpu.abilist with arches.toml row keys).
    #[arg(long = "abi", value_parser = parse_abi)]
    abis: Vec<SupportedAbi>,
    /// The services' own state dir, writable (atld: `<data root>/system`): user 0's shortcuts (`shortcut_service/`, atl_services::shortcut) and package state (`package-state.json`, atl_services::package_state) are read at start and written on each change.
    /// Omitted: that state is kept in memory only and starts empty.
    #[arg(long)]
    system_dir: Option<PathBuf>,
    /// A package whose launcher activity (`<package>/<class>`: that one of its launcher activities) starts once the services are up (the stand-in for a home screen tap at boot; later starts come as startActivity with no caller app, `atl-am`).
    #[arg(long)]
    launch: Option<String>,
    /// The monitor the services start on (`WxH@hz,dpi,rotation`, display_model.rs), until a window reports its own. Omitted: the model's default.
    #[arg(long, value_parser = DisplayModel::parse_arg)]
    monitor: Option<DisplayModel>,
    /// One monitor of the desktop, the same form, once per monitor (atld: its list at start, followed through control `MonitorsChange`). None given: the display is held not certain until a list arrives.
    #[arg(long = "desktop-monitor", value_parser = DisplayModel::parse_arg)]
    desktop_monitors: Vec<DisplayModel>,
    /// The display declared in dp (`WxH`, display_model.rs `Declaration`): the apps see this size on the monitor's density. Omitted: the monitor is the display.
    #[arg(long, value_parser = Declaration::parse_arg)]
    declare_display: Option<Declaration>,
    /// `ro.hw_timeout_multiplier` as atld reads it (hw_timeouts.rs): scales the process-start and broadcast timers. Omitted: 1.
    #[arg(long = "hw-timeout-multiplier", value_parser = HwTimeouts::parse_arg, default_value = "1")]
    hw_timeouts: HwTimeouts,
    /// The desktop's UI language as a BCP-47 tag (atld: atl_platform_host::ui_locale). Omitted: none, and the global configuration takes activity.rs DEFAULT_LOCALE.
    #[arg(long)]
    locale: Option<String>,
    /// Desktop adaptation: the global configuration's night bits follow the desktop's colour scheme (atld `--follow-desktop-theme`: its reading at start, `dark` or `light`); uimode.rs `Night::Desktop`.
    /// Omitted: AOSP's default, UI_MODE_NIGHT_NO (`Night::No`).
    #[arg(long, value_parser = ["light", "dark"])]
    desktop_night: Option<String>,
    /// The directory holding the partitions (`system/`, `vendor/`, ...) as this process sees them: SystemConfig's system features are read from their `etc/{sysconfig,permissions}/*.xml`
    /// (atl_services_types::system_config), and the preinstalled packages scanned from their `priv-app/`, `app/` (atl_services_types::system_packages). Omitted: no feature, hasSystemFeature false for
    /// every name, no system package.
    #[arg(long)]
    partitions: Option<PathBuf>,
    /// AOSP's keychars directory (/system/usr/keychars): Virtual.kcm (the virtual keyboard's map, also carried by the pointer devices) and Generic.kcm (the physical keyboard's), loaded through libinput at start.
    #[arg(long)]
    keychars: PathBuf,
    /// AOSP's Generic.kl (/system/usr/keylayout/Generic.kl), the physical keyboard's key layout: the keys IInputManager.hasKeys reports.
    #[arg(long)]
    keylayout: PathBuf,
    /// Test only: input method clients get no death link, the deliberate break of the ime gate's death sub-gate (a dead app's client then stays in the table).
    #[arg(long)]
    no_ime_death_link: bool,
    /// Test only: a start that would reuse a singleTop / singleTask instance (onNewIntent) is refused, the deliberate break of the start-finish stage's new-intent sub-gate.
    #[arg(long)]
    no_new_intent: bool,
    /// Test only: a start owes its caller no result, so no onActivityResult arrives (none is delivered or cancelled), the deliberate break of the app gate's result sub-gate.
    #[arg(long)]
    no_activity_result: bool,
    /// Test only: the records waiting for a process of this name are never launched at its attach, the deliberate break of the app gate's cross-package sub-gate (the caller never gets its result).
    #[arg(long, value_name = "PROCESS")]
    hold_attach_launch: Option<String>,
    /// Test only: startActivityIntentSender answers started and starts nothing, the deliberate break of the app gate's intent-sender row (the sender never gets its result).
    #[arg(long)]
    no_intent_sender_start: bool,
    /// Test only: onBackPressed sends no requestFinish, the deliberate break of the dialog gate's back sub-gate (no activity finishes on an unhandled Back).
    #[arg(long)]
    no_back_finish: bool,
    /// Test only: the services withhold CLOSE_TASK after a Task leaves while its process lives.
    #[arg(long)]
    no_close_task: bool,
    /// Test only: every bindService answers 0 (no such service), the deliberate break of the app gate's bound-service and jobscheduler lines (no ServiceConnection connects, no job starts).
    #[arg(long)]
    no_bind_service: bool,
    /// Test only: the jobscheduler stores jobs and never runs them, the deliberate break of the app gate's jobscheduler line (no onStartJob).
    #[arg(long)]
    no_job_runner: bool,
    /// Test only: the account service answers every add (addAccountExplicitly*) false and stores nothing, the deliberate break of the app gate's account rows.
    #[arg(long)]
    no_account_add: bool,
    /// Test only: invalidateAuthToken refuses a caller that does not manage the type, the deliberate break of the app gate's invalidate row (AOSP checks no caller).
    #[arg(long)]
    invalidate_owner_check: bool,
    /// What an unhandled Back on a Task's launcher root does: `minimize` (Android 12+ moveTaskToBack; the app keeps running) or `close` (the root finishes; pre-Android-12).
    #[arg(long, value_parser = parse_root_back, default_value = "minimize")]
    root_back: RootBack,
    /// Which windows an activity's fixed-orientation request (manifest screenOrientation of a new top activity, or setRequestedOrientation) reshapes: `every` (a portrait request turns a landscape
    /// window portrait, resizeable apps included: the desktop default) or `unresizeable` (AOSP desktop windowing: only non-resizeable activities; a resizeable one keeps its window).
    /// Undeclared displays only: a declared display turns for the request (`--declare-display`, display_rotation.rs) and never reshapes.
    #[arg(long, value_parser = parse_orientation_reshape, default_value = "every")]
    orientation_reshape: OrientationReshape,
    /// `on`: a game of fixed orientation or aspect that a resize would relaunch keeps the size it opened at, its picture scaled into the window (size compat). `off`: AOSP's rule alone (non-resizeable apps).
    #[arg(long, value_parser = ["on", "off"], default_value = "on")]
    game_size_compat: String,
    /// The headless empty grace, ms (atld `--empty-process-grace-ms`): a process nothing holds ends this long after its last holding change, once its uid is idle (uid_state settle period).
    #[arg(long, default_value_t = atl_services::uid_state::BACKGROUND_SETTLE_TIME_MS)]
    empty_process_grace_ms: u64,
    /// A window's close ends its processes' services with no restart (atld `--window-close-stops-services`); false: AOSP restarts STICKY services of a killed process.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    window_close_stops_services: bool,
    /// Desktop default (atld `--relaunch-after-update`): a package whose live activity its own update killed is started again once published. Off: AOSP, it stays stopped.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    relaunch_after_update: bool,
    /// Desktop default (OD5, atld `--grant-notifications`): POST_NOTIFICATIONS starts granted with GRANTED_BY_DEFAULT for each runtime-model app whose state is created at boot or install.
    /// Off: AOSP, denied until the user grants it. A switch flipped later does not change states already made.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    grant_notifications: bool,
    /// Desktop default (atld `--skip-setup-wizard`): a vendor setup wizard is not the boot HOME, so AOSP's Provision marks the device set up. Off: AOSP, the HOME activity of the highest priority.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    skip_setup_wizard: bool,
    /// atld `--in-app-purchases`; off: a store billing service reads as disabled to other apps (Packages::service_enabled).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    in_app_purchases: bool,
    /// A package that gets LOCKED_BOOT_COMPLETED and BOOT_COMPLETED at start (atld `--autostart`, repeat; decision D2, per-app "start at login", default off). The setting is per run: packages not listed are opted out.
    #[arg(long = "autostart", value_name = "PACKAGE")]
    autostart: Vec<String>,
    /// Test only: `sensorservice` is not registered, the deliberate break of the sensors gate's empty stage (SensorManager then waits for it, SensorManager.cpp `waitForSensorService`).
    #[arg(long)]
    no_sensor_service: bool,
    /// Test only: these services (`account`, `appops`, `appwidget`, `batterystats` (with `batteryproperties`), `connectivity`, `deviceidle`, `jobscheduler`, `locale`, `location`,
    /// `netstats`, `network_management`, `permissionmgr`, `power`, `remote_provisioning`, `rollback`, `shortcut`, `storagestats`, `telephony.registry`, `thermalservice`, `time_detector`, `time_zone_detector`, `uimode`, `webviewupdate`, `wifi`) are not registered (repeat).
    /// This deliberately breaks the app gate's line for a service (its manager is then null).
    #[arg(long)]
    omit_service: Vec<String>,
    /// Start `sensorservice` in HAL bypass data injection mode with this package allow-listed (AOSP `dumpsys sensorservice hal_bypass_replay_data_injection <package>`); a real accelerometer is then replaced by the injected one for every app of this instance. atld sets it when the run's accelerometer is the key tilt (`--tilt-keys on`, or `auto` without a host accelerometer).
    #[arg(long)]
    sensor_injection: Option<String>,
    /// Test only: injected events are accepted from any process, not only the focused window's, the deliberate break of the sensors gate's tilt `focus` sub-gate.
    #[arg(long)]
    no_sensor_focus_check: bool,
    /// The desktop input adaptations (compositor_registry `DesktopInput::to_arg`, atld's `--mouse-touch`, `--esc-back`, ...), the value apps get as `ro.atl.desktop-input`. Here `esc-back` combines ATL's overlay into the physical keyboard's map (atl_services::input::keyboard_map). Default `none`: AOSP's maps.
    #[arg(long, value_parser = compositor_registry::DesktopInput::parse_arg, default_value = "none")]
    desktop_input: compositor_registry::DesktopInput,
}

/// The names the framework looks the services up by (Context.ACTIVITY_SERVICE, Context.PACKAGE_SERVICE / ActivityThread.getPackageManager).
const ACTIVITY: &str = "activity";
/// Context.ACTIVITY_TASK_SERVICE (Context.java:4730).
const ACTIVITY_TASK: &str = "activity_task";
const PACKAGE: &str = "package";
/// AMS publishes ProcessInfoService as "processinfo" (ActivityManagerService.setSystemProcess).
const PROCESS_INFO: &str = "processinfo";
/// Context.DISPLAY_SERVICE.
const DISPLAY: &str = "display";
/// Context.WINDOW_SERVICE.
const WINDOW: &str = "window";
/// Context.INPUT_SERVICE (InputManagerGlobal.java:172-181 looks it up by this name).
const INPUT: &str = "input";
/// Context.INPUT_METHOD_SERVICE (Context.java:5471).
const INPUT_METHOD: &str = "input_method";
/// ContentResolver.CONTENT_SERVICE_NAME (ContentResolver.java:3925).
const CONTENT: &str = "content";
/// Context.MEDIA_ROUTER_SERVICE.
const MEDIA_ROUTER: &str = "media_router";
/// Context.MEDIA_SESSION_SERVICE.
const MEDIA_SESSION: &str = "media_session";
/// Context.AUDIO_SERVICE.
const AUDIO: &str = "audio";
/// Context.USER_SERVICE.
const USER: &str = "user";
/// Context.RESTRICTIONS_SERVICE (RestrictionsManager's constructor looks IRestrictionsManager up by it).
const RESTRICTIONS: &str = "restrictions";
/// Context.GRAMMATICAL_INFLECTION_SERVICE (GrammaticalInflectionManager's SystemServiceRegistry fetcher uses getService, so an absent one is a null manager).
const GRAMMATICAL_INFLECTION: &str = "grammatical_inflection";
/// Context.AUTH_SERVICE (BiometricManager's SystemServiceRegistry fetcher uses getServiceOrThrow, so an absent one is a null manager).
const AUTH: &str = "auth";
/// The name RecoveryController and LockPatternUtils look ILockSettings up by (ServiceManager.getService, so an absent one is a null binder).
const LOCK_SETTINGS: &str = "lock_settings";
/// The name StorageManager looks IStorageManager up by (StorageManager.java:326).
const MOUNT: &str = "mount";
/// Context.CLIPBOARD_SERVICE.
const CLIPBOARD: &str = "clipboard";
/// Context.NOTIFICATION_SERVICE (Toast.getService looks INotificationManager up by it).
const NOTIFICATION: &str = "notification";
/// Context.ALARM_SERVICE (Context.java:4750).
const ALARM: &str = "alarm";
/// Context.JOB_SCHEDULER_SERVICE (JobSchedulerFrameworkInitializer registers its static service over this name).
const JOB_SCHEDULER: &str = "jobscheduler";
/// The name libsensor's SensorManager waits for (SensorManager.cpp `waitForSensorService`).
const SENSOR: &str = "sensorservice";
/// Context.CONNECTIVITY_SERVICE (ConnectivityFrameworkInitializer.registerServiceWrappers looks it up by this name).
const CONNECTIVITY: &str = "connectivity";
/// Context.WIFI_SERVICE (WifiFrameworkInitializer); started only with FEATURE_WIFI (SystemServer.startOtherServices).
const WIFI: &str = "wifi";
const FEATURE_WIFI: &str = "android.hardware.wifi";
/// The name PermissionManager's constructor looks IPermissionManager up by (PermissionManager.java getServiceOrThrow("permissionmgr")).
const PERMISSION_MANAGER: &str = "permissionmgr";
/// Context.POWER_SERVICE and Context.THERMAL_SERVICE: SystemServiceRegistry builds PowerManager from both (getServiceOrThrow each).
const POWER: &str = "power";
const THERMAL: &str = "thermalservice";
/// Context.SYSTEM_CONFIG_SERVICE (SystemConfigManager looks ISystemConfig up by it).
const SYSTEM_CONFIG: &str = "system_config";
const UI_MODE: &str = "uimode";
/// Context.LOCALE_SERVICE (LocaleManager's constructor looks ILocaleManager up by it).
const LOCALE: &str = "locale";
/// Context.TRUST_SERVICE (KeyguardManager's and TrustManager's constructors look ITrustManager up by it).
const TRUST: &str = "trust";
/// Context.NETWORKMANAGEMENT_SERVICE (StrictMode, and every app's bindApplication services map, look INetworkManagementService up by it) and Context.TIME_ZONE_DETECTOR_SERVICE (TimeZoneDetector's constructor, getServiceOrThrow).
const NETWORK_MANAGEMENT: &str = "network_management";
const TIME_ZONE_DETECTOR: &str = "time_zone_detector";
/// Context.TIME_DETECTOR_SERVICE (TimeDetectorImpl's constructor, getServiceOrThrow; TimeManager needs it and `time_zone_detector`).
const TIME_DETECTOR: &str = "time_detector";
/// Context.TELEPHONY_REGISTRY_SERVICE (TelephonyRegistryManager's registry; SystemServer adds it on every device).
const TELEPHONY_REGISTRY: &str = "telephony.registry";
/// Context.NETWORK_STATS_SERVICE (NetworkStatsManager; TrafficStats.init in every app process).
const NETSTATS: &str = "netstats";
const ACCOUNT: &str = "account";
const DEVICE_IDLE: &str = "deviceidle";
/// Context.LOCATION_SERVICE (LocationManager looks ILocationManager up by it).
const LOCATION: &str = "location";
/// Context.SHORTCUT_SERVICE (ShortcutManager's constructor looks IShortcutService up by it).
const SHORTCUT: &str = "shortcut";
/// Context.SLICE_SERVICE (SliceManager's constructor looks ISliceManager up by it).
const SLICE: &str = "slice";
/// Context.DEVICE_POLICY_SERVICE (DevicePolicyManager comes from getServiceOrThrow on it).
const DEVICE_POLICY: &str = "device_policy";
/// BatteryStats.SERVICE_NAME and BatteryService's registrar name: BatteryManager needs both (SystemServiceRegistry.java:507); `--omit-service batterystats` omits both.
const BATTERY_STATS: &str = "batterystats";
const BATTERY_PROPERTIES: &str = "batteryproperties";
/// Context.APP_OPS_SERVICE.
const APP_OPS: &str = "appops";
/// Context.USAGE_STATS_SERVICE (Context.java): SystemServer starts UsageStatsService on every phone.
const USAGE_STATS: &str = "usagestats";
/// Context.STORAGE_STATS_SERVICE: SystemServer starts StorageStatsService on every device.
const STORAGE_STATS: &str = "storagestats";
/// Context.APPWIDGET_SERVICE: AppWidgetManager.getInstance is null without it.
const APPWIDGET: &str = "appwidget";
/// Context.STATS_MANAGER: StatsCompanion publishes StatsManagerService on every device.
const STATS_MANAGER: &str = "statsmanager";
/// Context.CREDENTIAL_SERVICE: SystemServer starts CredentialManagerService with FEATURE_CREDENTIALS, which every phone declares.
const CREDENTIAL: &str = "credential";
/// Context.CROSS_PROFILE_APPS_SERVICE.
const CROSS_PROFILE_APPS: &str = "crossprofileapps";
/// Context.SAFETY_CENTER_SERVICE: SafetyCenterService publishes its binder unconditionally (onStart), enabled or not.
const SAFETY_CENTER: &str = "safety_center";
/// Context.REMOTE_PROVISIONING_SERVICE: RemoteProvisioningService publishes its binder unconditionally (onStart); keystore2's rkpd_client looks it up with a blocking getService (5 s poll on a miss).
const REMOTE_PROVISIONING: &str = "remote_provisioning";
/// Context.ROLLBACK_SERVICE: SystemServer always starts RollbackManagerService.
const ROLLBACK: &str = "rollback";
/// Context.DEVICE_IDENTIFIERS_SERVICE: SystemServer always starts DeviceIdentifiersPolicyService.
const DEVICE_IDENTIFIERS: &str = "device_identifiers";
/// Context.LEGACY_PERMISSION_SERVICE: SystemServer always starts LegacyPermissionManagerService (with the permission manager).
const LEGACY_PERMISSION: &str = "legacy_permission";
/// Context.DROPBOX_SERVICE: SystemServer always starts DropBoxManagerService.
const DROPBOX: &str = "dropbox";
/// Context.DOMAIN_VERIFICATION_SERVICE: PackageManagerService always creates its DomainVerificationService; ATL has no verification agent.
const DOMAIN_VERIFICATION: &str = "domain_verification";
/// Context.PERFORMANCE_HINT_SERVICE: SystemServer starts HintManagerService even without hint session support.
const PERFORMANCE_HINT: &str = "performance_hint";
/// Context.STATUS_BAR_SERVICE: SystemServer always starts StatusBarManagerService; the desktop has no IStatusBar, so every method answers its mBar-null path.
const STATUS_BAR: &str = "statusbar";
/// Context.PERMISSION_CHECKER_SERVICE.
const PERMISSION_CHECKER: &str = "permission_checker";
/// WebViewFactory.WEBVIEW_UPDATE_SERVICE_NAME.
const WEBVIEW_UPDATE: &str = "webviewupdate";
/// keystore2's attestation application id source (SystemServer.java:1579-1581, KeyAttestationApplicationIdProviderService).
const KEY_ATTESTATION_APP_ID: &str = "sec_key_att_app_id_provider";
/// The name keystore2's check_android_permission looks IPermissionController up by (utils.rs:180); AOSP registers it at ActivityManagerService.java:1972.
const PERMISSION_CONTROLLER: &str = "permission";

fn parse_abi(s: &str) -> Result<SupportedAbi, String> {
    let (abi, isa) = s.split_once('=').ok_or("expected <abi>=<isa>")?;
    Ok(SupportedAbi {
        abi: abi.into(),
        isa: isa.into(),
    })
}

/// `--root-back`'s values.
fn parse_root_back(s: &str) -> Result<RootBack, String> {
    match s {
        "minimize" => Ok(RootBack::Minimize),
        "close" => Ok(RootBack::Close),
        _ => Err(format!("{s}: expected minimize or close")),
    }
}

/// `--orientation-reshape`'s values.
fn parse_orientation_reshape(s: &str) -> Result<OrientationReshape, String> {
    match s {
        "every" => Ok(OrientationReshape::Every),
        "unresizeable" => Ok(OrientationReshape::Unresizeable),
        _ => Err(format!("{s}: expected every or unresizeable")),
    }
}

/// System property `name` of the services' area; None when unset.
fn system_property(name: &str) -> Result<Option<String>> {
    rustutils::system_properties::read(name).with_context(|| format!("reading {name}"))
}

/// ActivityTaskManagerService's GL_ES_VERSION: `SystemProperties.getInt("ro.opengles.version", GL_ES_VERSION_UNDEFINED)` (:867); unset -> 0. A value that is not an int is atld's bug: fail the start.
fn gl_es_version() -> Result<i32> {
    let name = atl_property_service::GLES_VERSION;
    match rustutils::system_properties::read(name).with_context(|| format!("reading {name}"))? {
        Some(v) if !v.is_empty() => v
            .parse()
            .with_context(|| format!("{name}={v:?}: not an int")),
        _ => Ok(0),
    }
}

/// SIGTERM (atld's stop) or SIGINT: write the exact total of every counter key ([`atl_diag::flush_totals`]), then exit 0, an orderly end. Before the ready line, so a stop after it always flushes.
fn exit_totals_on_terminate(activity: ActivityManager) -> Result<()> {
    let mut signals = Signals::new([SIGTERM, SIGINT]).context("SIGTERM/SIGINT handler")?;
    std::thread::Builder::new()
        .name("exit-totals".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                // no persistent restart in the deaths this exit brings (ActivityManager::stop_restarts)
                activity.stop_restarts();
                atl_diag::flush_totals();
                std::process::exit(0);
            }
        })?;
    Ok(())
}

/// The install lock's state at start: `<--system-dir>/packages.json` with the pool rebuilt from it; no state dir -> nothing stored, memory only.
/// M2 (pre-P7 root: no packages.json, N = the /data packages atld lists (`data`) > 0): ids up to `legacy_floor` are taken (by install::scan, after the system dirs), so no new id is one that root's runs or keys used; a keystore
/// the build cannot read fails the start. atld binds the keystore dir read-only for this read.
fn identity(system_dir: Option<&std::path::Path>, data: &[String]) -> Result<install::Identity> {
    let Some(dir) = system_dir else {
        return Ok(install::Identity::fresh());
    };
    // the data root is the system dir's parent (atld: `<data root>/system`)
    let root = dir.parent().context("--system-dir has no parent")?;
    let file = dir.join(package_settings::FILE);
    let settings = PackageSettings::load(&file, data);
    let ids = AppIds::from_settings(&settings);
    // the floor itself is taken by install::scan after the system dirs (their ids came first in a pre-P7 run too)
    let legacy = if !file.exists() && !data.is_empty() {
        let top = keystore_top(root).map_err(anyhow::Error::msg)?;
        Some((u32::try_from(data.len())?, top))
    } else {
        None
    };
    Ok(install::Identity {
        ids,
        settings,
        file: Some(file),
        legacy,
        disabled: Default::default(),
    })
}

fn main() -> Result<()> {
    let a = Args::parse();
    let monitor = a.monitor.unwrap_or_default();
    let control = Arc::new(ControlSocket::from_stdin().context("the process control on stdin")?);
    // the notification service's display half shares the connection (notifications plan N2)
    let desktop: Arc<dyn atl_services::notification::DesktopNotifications> = control.clone();
    // the connectivity service asks atld for the host's network on this connection (control `Network`)
    let network_control = Arc::clone(&control);
    let disk_control = Arc::clone(&control);
    let usage_meter = Arc::clone(&control);
    // the package list: the system packages are scanned now through the host's file work (atl_services::install); the boot's sessions are installed once the table exists (Installer::boot), before any service answers
    let config = install::Config {
        abis: a.abis.clone(),
        icon_dir: a
            .system_dir
            .as_ref()
            .map(|d| d.join(atl_broker::control::LAUNCHER_ICON_DIR)),
    };
    // the runtime's permission files, read before the scan as PMS reads SystemConfig; their <library> rows are the shared library registry (system_config.rs)
    let system = match &a.partitions {
        Some(root) => SystemConfig::read(root)?,
        None => SystemConfig::default(),
    };
    // the platform's compat changes: each app process starts with the ones its target SDK disables
    let compat = match &a.partitions {
        Some(root) => CompatConfig::read(root)?,
        None => CompatConfig::default(),
    };
    // the partitions' default-permissions files (DefaultPermissionGrantPolicy's exceptions), applied to the boot's permission states
    let default_grants = match &a.partitions {
        Some(root) => DefaultGrants::read(root)?,
        None => DefaultGrants::default(),
    };
    // Resolve both power-save lists once against the boot package table; ActivityManager and deviceidle share the result.
    let implicit_broadcasts = system.implicit_broadcasts;
    let power_save = system.power_save;
    let power_save_except_idle = system.power_save_except_idle;
    // the privapp-permissions lists go to the permission states: a system priv-app's privileged permission of android's needs its row (ro.control_privapp_permissions=enforce)
    let privapp = system.privapp;
    let libraries = system.libraries;
    // one appId pool across the scans and the sessions, system packages first (PMS's boot order), rebuilt from packages.json (Settings.readLPw)
    let mut identity = identity(a.system_dir.as_deref(), &a.data_packages)?;
    // PMS's upgrade check (PackageManagerService.java:2242-2246): the partitions' fingerprint against the stored one; the new value is saved with the boot's publish
    let fingerprint =
        atl_services_types::partitions_fingerprint::partitions_fingerprint(system_property)?;
    let upgraded_from = identity.settings.take_upgrade(&fingerprint);
    if let Some(old) = &upgraded_from {
        writeln!(
            std::io::stderr(),
            "services: Upgrading from {old} to {fingerprint} ({})",
            system_property("ro.build.fingerprint")?.unwrap_or_default()
        )?;
    }
    let scanned: Vec<PackageRecord> = install::scan(
        &control,
        a.partitions.as_deref(),
        &a.data_packages,
        &mut identity,
        &config,
        &libraries,
    )?;
    // an upgrade empties every package's code cache, keeping ART profiles (:2387-2405; ours are not under code_cache). No permission re-grant (:2371-2376): the permission states are
    // rebuilt from the packages at every start (packages.rs Permissions, not persisted), so an upgraded boot already has fresh ones
    if upgraded_from.is_some() {
        for r in &scanned {
            control
                .clear_code_cache(r.name())
                .with_context(|| format!("clearing the code cache of {}", r.name()))?;
        }
    }
    // user 0's package state as the last run left it: the recorded install versions (install::change_of) and the boot opt-ins; entries of packages no longer installed go after the install
    let state = Arc::new(
        match &a.system_dir {
            Some(dir) => PackageUserStates::load(dir),
            None => PackageUserStates::default(),
        }
        .with_in_app_purchases(a.in_app_purchases),
    );
    // the system copies the scan hid for their /data update (install::scan) are the table's disabled packages
    let packages = Packages::new(scanned, libraries)
        .with_disabled(std::mem::take(&mut identity.disabled))
        .with_user_state_arc(Arc::clone(&state));
    let table = Arc::new(PackageTable::new(packages));
    let power_save = Arc::new(atl_services::device_idle::PowerSaveAllowlist::resolve(
        &table.snapshot(),
        &power_save,
        &power_save_except_idle,
    ));
    // the permission states every service checks callers against: the packages' definitions in scan order (framework-res's first), then their requests (permission::initial_states, then runtime grants)
    let permissions = Arc::new(Permissions::with_defaults(
        &table.snapshot(),
        atl_services_types::permission::InstallDefaults {
            grant_notifications: a.grant_notifications,
        },
        privapp,
        &default_grants,
    ));
    // PermissionManagerServiceImpl.onSystemReady (:4394-4397): a start violation of the enforced allowlist fails the start, naming each package and permission
    let violations = permissions.privapp_violations();
    if !violations.is_empty() {
        bail!(
            "Signature|privileged permissions not in privapp-permissions allowlist: {}",
            violations.join(", ")
        );
    }
    ProcessState::start_thread_pool();
    // the UI agents the registry takes in REGISTER, read by the window service at each window's first relayout
    let agents = Arc::new(UiAgents::default());
    // the Tasks of the display: each app's window size (tasks.rs), read by the window service and the registry; the activity service creates each launch's Task here
    let tasks = Arc::new(
        atl_services::tasks::Tasks::new(monitor, a.declare_display, a.locale)
            .map_err(anyhow::Error::msg)?
            .with_game_size_compat(a.game_size_compat == "on")
            .with_touchscreen(system.features.has("android.hardware.touchscreen", 0))
            .with_night(match a.desktop_night.as_deref() {
                Some(scheme) => atl_services::night::Night::Desktop {
                    dark: scheme == "dark",
                },
                None => atl_services::night::Night::No,
            })
            .with_monitors(a.desktop_monitors.clone()),
    );
    // the display listeners of the apps (IDisplayManager.registerCallback): the display service takes them, the registry tells them of a change
    let display_callbacks = Arc::new(atl_services::display::DisplayCallbacks::default());
    // the notification service's state: the activity service posts and cancels the foreground service notifications through it (ServiceRecord.postNotification)
    let notices = Arc::new(atl_services::notification::Notices::new(
        Arc::clone(&tasks),
        Arc::clone(&permissions),
        Arc::clone(&table),
        desktop,
    ));
    let process_control: Arc<dyn atl_services::process_control::ProcessControl> = control.clone();
    let activity = ActivityManager::new(
        Arc::clone(&table),
        Arc::clone(&permissions),
        Arc::clone(&process_control),
        Arc::clone(&tasks),
        Arc::clone(&agents),
        Arc::clone(&display_callbacks),
        !a.no_back_finish,
        a.root_back,
        a.orientation_reshape,
        !a.no_bind_service,
        a.empty_process_grace_ms,
        a.window_close_stops_services,
        a.relaunch_after_update,
        !a.no_close_task,
        notices.clone(),
        a.hw_timeouts,
        implicit_broadcasts,
        compat,
        Arc::clone(&power_save),
    );
    // the desktop's colour scheme while apps run: atld answers each wait at the next change (control `NightChange`, its own lane), and the activity manager tells the apps as the global configuration changes (UiModeManagerService)
    // a failed wait ends the watch (atld does not follow the scheme, or the run is ending), said once
    if let Some(scheme) = a.desktop_night.as_deref() {
        let host_control = Arc::clone(&network_control);
        let activity = activity.clone();
        let mut seen = scheme == "dark";
        std::thread::Builder::new()
            .name("night-watch".into())
            .spawn(move || {
                loop {
                    match host_control.night_change(seen) {
                        Ok(dark) => {
                            seen = dark;
                            activity.night_changed(atl_services::night::Night::Desktop { dark });
                        }
                        Err(e) => {
                            let _ = writeln!(std::io::stderr(), "services: night watch ends: {e}");
                            break;
                        }
                    }
                }
            })
            .context("night-watch thread")?;
    }
    // the desktop's monitors while the run lasts (control `MonitorsChange`, its own lane): an agreed change with no window open reaches the display and the apps as a window's report does
    {
        let host_control = Arc::clone(&network_control);
        let (activity, tasks) = (activity.clone(), Arc::clone(&tasks));
        let mut seen: Vec<String> = a.desktop_monitors.iter().map(|m| m.to_arg()).collect();
        std::thread::Builder::new()
            .name("monitor-watch".into())
            .spawn(move || {
                loop {
                    let monitors = host_control.monitors_change(&seen).and_then(|now| {
                        seen = now;
                        seen.iter()
                            .map(|m| DisplayModel::parse_arg(m).map_err(std::io::Error::other))
                            .collect::<std::io::Result<Vec<_>>>()
                    });
                    match monitors {
                        Ok(monitors) => {
                            let adopted = tasks.set_monitors(monitors);
                            let _ = writeln!(
                                std::io::stderr(),
                                "services: desktop monitors {}: {}",
                                seen.join(" "),
                                match &adopted {
                                    Some((_, display)) => format!("display {}", display.to_arg()),
                                    None => "not adopted".to_owned(),
                                }
                            );
                            if let Some((change, _)) = adopted {
                                activity.display_changed(change);
                            }
                        }
                        Err(e) => {
                            let _ =
                                writeln!(std::io::stderr(), "services: monitor watch ends: {e}");
                            break;
                        }
                    }
                }
            })
            .context("monitor-watch thread")?;
    }
    // the boot's sessions: one batch, published once (Installer::publish); the permissions and the table are the ones the services already hold
    let installer = Arc::new(install::Installer::new(
        control,
        config,
        identity,
        Arc::clone(&table),
        Arc::clone(&permissions),
        Arc::clone(&state),
        Arc::new(activity.clone()),
    ));
    let installed = installer.boot(&a.sessions)?;
    for r in &installed.reports {
        writeln!(
            std::io::stderr(),
            "services: install {} version {} {:?}",
            r.package,
            r.version,
            r.change
        )?;
    }
    state.set_autostart(&a.autostart);
    state.prune(|name| table.snapshot().by_name(name).is_some());
    installer.launcher_sync();
    installer.dexopt_sync();
    if let Some(dir) = &a.system_dir {
        // a failed save is logged, not a start failure (package_state.rs: the state never fails a start); the next save replaces the file
        if let Err(e) = state.save() {
            writeln!(
                std::io::stderr(),
                "services: package state not saved in {}: {e}",
                dir.display()
            )?;
        }
        writeln!(
            std::io::stderr(),
            "services: package state: {} overrides from {}; boot opt-ins {}",
            state.len(),
            dir.display(),
            a.autostart.len()
        )?;
    }
    let launch = a.launch.as_deref().map(|l| match l.split_once('/') {
        Some((package, class)) => (package, Some(class)),
        None => (l, None),
    });
    if let Some((package, _)) = launch
        && table.snapshot().by_name(package).is_none()
    {
        bail!("--launch {package}: not an installed package");
    }
    // ro.opengles.version, read by ActivityTaskManagerService and PackageManagerService alike
    let gl_es = gl_es_version()?;
    if let Some(process) = &a.hold_attach_launch {
        activity.activity_tasks().hold_attach_launch(process);
    }
    if a.no_intent_sender_start {
        activity.activity_tasks().drop_intent_sender_starts();
    }
    let am = BnActivityManager::new_binder(activity.clone(), BinderFeatures::default());
    binder::add_service(ACTIVITY, am.as_binder()).context("addService activity")?;
    binder::add_service(
        ACTIVITY_TASK,
        atl_services::activity_task::ActivityTaskService::new_binder(
            activity.clone(),
            !a.no_new_intent,
            !a.no_activity_result,
            gl_es,
        ),
    )
    .context("addService activity_task")?;
    let features = system.features;
    let automotive = features.has("android.hardware.type.automotive", 0);
    let wifi = features.has(FEATURE_WIFI, 0);
    writeln!(
        std::io::stderr(),
        "services: system features {}: {}",
        features.len(),
        features
            .iter()
            .map(|(n, v)| if v == 0 {
                n.to_owned()
            } else {
                format!("{n}={v}")
            })
            .collect::<Vec<_>>()
            .join(" ")
    )?;
    // component-state changes broadcast PACKAGE_CHANGED and stop the package through the activity manager, as PMS does through AMS
    let manager = PackageManager::new(
        Arc::clone(&table),
        Arc::clone(&permissions),
        features,
        gl_es,
    )
    .with_events(Arc::new(activity.clone()))
    .with_upgrade(upgraded_from.is_some());
    let manager = match &a.stage_dir {
        Some(stages) => manager.with_installer(
            Arc::clone(&installer),
            activity.clone(),
            stages.clone(),
            i32::try_from(a.sessions.iter().max().map_or(0, |s| *s + 1))?,
        ),
        None => manager,
    };
    // the publish's package broadcasts reach the package monitors too (registerPackageMonitorCallback)
    let package_monitors = manager.monitors();
    let webview_package =
        match atl_services::webview_update::current_package(&table.snapshot(), &manager) {
            Ok(p) => p,
            Err(why) => {
                writeln!(std::io::stderr(), "services: webviewupdate: {why}")?;
                None
            }
        };
    let pm = BnPackageManager::new_binder(manager, BinderFeatures::default());
    binder::add_service(PACKAGE, pm.as_binder()).context("addService package")?;
    binder::add_service(
        KEY_ATTESTATION_APP_ID,
        key_attestation::new_binder(Arc::clone(&table)),
    )
    .context("addService sec_key_att_app_id_provider")?;
    let focus = Arc::new(atl_services::focus::FocusedProcess::default());
    binder::add_service(
        DISPLAY,
        atl_services::display::new_binder(
            Arc::clone(&tasks),
            Arc::clone(&display_callbacks),
            Arc::clone(&permissions),
        ),
    )
    .context("addService display")?;
    binder::add_service(
        WINDOW,
        atl_services::window::new_binder(
            Arc::clone(&agents),
            Arc::clone(&tasks),
            Arc::clone(&permissions),
        ),
    )
    .context("addService window")?;
    binder::add_service(
        INPUT_METHOD,
        atl_services::input_method::new_binder(
            Arc::clone(&permissions),
            Arc::clone(&agents),
            !a.no_ime_death_link,
            Arc::clone(&focus),
            Arc::clone(&tasks),
        ),
    )
    .context("addService input_method")?;
    let accounts = atl_services::account::new(
        Arc::clone(&table),
        Arc::clone(&permissions),
        activity.clone(),
        a.system_dir.clone(),
        !a.no_account_add,
        a.invalidate_owner_check,
    );
    if !a.omit_service.iter().any(|s| s == CONTENT) {
        binder::add_service(
            CONTENT,
            atl_services::content::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                activity.clone(),
                accounts.clone(),
                a.system_dir.as_deref(),
            ),
        )
        .context("addService content")?;
    }
    // the uid state shortcut, appops and audio read (AMInternal.getUidProcessState + uid observer history): the activity manager's, one source
    let uid_views: atl_services::uid_state::UidViews = {
        let activity = activity.clone();
        Arc::new(move |uid| activity.uid_view(uid))
    };
    // the volume broadcasts reach the changed app's receivers through the activity manager's delivery
    let volume_broadcasts = activity.clone();
    // the app processes' volume listeners: AudioService tells each of a write (volume_listeners), the registry takes them in
    let volume_listeners = atl_services::volume_listeners::shared();
    // the apps volumes are shared by the audio service and the media_session service, which hears which players are started
    let app_volumes = Arc::new(atl_services::audio::VolumeControl::new(
        Arc::new(move |uid, intent| {
            volume_broadcasts.broadcast_registered(intent, Some(uid));
        }),
        Arc::clone(&volume_listeners),
    ));
    let media_sessions = atl_services::media_session::MediaSessions::new(
        Arc::clone(&permissions),
        Arc::clone(&table),
        Arc::clone(&app_volumes),
    );
    if !a.omit_service.iter().any(|s| s == MEDIA_SESSION) {
        binder::add_service(MEDIA_SESSION, media_sessions.binder())
            .context("addService media_session")?;
    }
    let media_router = atl_services::media_router::MediaRouter::new(
        Arc::clone(&permissions),
        Arc::clone(&table),
        Arc::clone(&app_volumes),
    );
    if !a.omit_service.iter().any(|s| s == MEDIA_ROUTER) {
        binder::add_service(MEDIA_ROUTER, media_router.binder())
            .context("addService media_router")?;
    }
    binder::add_service(
        AUDIO,
        atl_services::audio::new_binder(
            Arc::clone(&permissions),
            app_volumes,
            Arc::clone(&table),
            Arc::clone(&uid_views),
            Arc::new(move |started| {
                media_router.playback_changed(started);
                media_sessions.playback_changed(started);
            }),
        ),
    )
    .context("addService audio")?;
    binder::add_service(
        atl_services::volume_listeners::SERVICE,
        atl_services::volume_listeners::new_binder(volume_listeners),
    )
    .context("addService audio volume registry")?;
    binder::add_service(
        USER,
        atl_services::user::new_binder(Arc::clone(&permissions), Arc::clone(&table)),
    )
    .context("addService user")?;
    if !a.omit_service.iter().any(|s| s == RESTRICTIONS) {
        binder::add_service(
            RESTRICTIONS,
            atl_services::restrictions::new_binder(Arc::clone(&table)),
        )
        .context("addService restrictions")?;
    }
    if !a.omit_service.iter().any(|s| s == GRAMMATICAL_INFLECTION) {
        binder::add_service(
            GRAMMATICAL_INFLECTION,
            atl_services::grammatical_inflection::new_binder(
                Arc::clone(&permissions),
                Arc::clone(&table),
                atl_services::appops::AppOps::new(
                    Arc::clone(&permissions),
                    Arc::clone(&table),
                    Arc::clone(&uid_views),
                ),
            ),
        )
        .context("addService grammatical_inflection")?;
    }
    if !a.omit_service.iter().any(|s| s == AUTH) {
        binder::add_service(
            AUTH,
            atl_services::auth::new_binder(Arc::clone(&permissions)),
        )
        .context("addService auth")?;
    }
    if !a.omit_service.iter().any(|s| s == LOCK_SETTINGS) {
        binder::add_service(
            LOCK_SETTINGS,
            atl_services::lock_settings::new_binder(Arc::clone(&permissions), a.system_dir.clone()),
        )
        .context("addService lock_settings")?;
    }
    binder::add_service(
        PROCESS_INFO,
        atl_services::process_info::new_binder(activity.clone()),
    )
    .context("addService processinfo")?;
    binder::add_service(
        MOUNT,
        atl_services::storage::new_binder(Arc::clone(&permissions)),
    )
    .context("addService mount")?;
    binder::add_service(
        CLIPBOARD,
        atl_services::clipboard::new_binder(Arc::clone(&permissions)),
    )
    .context("addService clipboard")?;
    // built before the services that push its readiness inputs (connectivity's network, battery's stable charging): their listeners declare the inputs
    let jobs = atl_services::job_scheduler::Scheduler::new(
        Arc::clone(&table),
        Arc::clone(&permissions),
        (!a.no_job_runner).then(|| activity.clone()),
        a.system_dir.clone(),
    );
    if !a.omit_service.iter().any(|s| s == CONNECTIVITY) {
        // the host's network comes from atld (control `Network`), never from GIO here: inside the sandbox GIO reaches no NetworkManager (DefaultNetwork doc)
        let (host_control, change_control) =
            (Arc::clone(&network_control), Arc::clone(&network_control));
        let sticky_activity = activity.clone();
        let (connectivity, network) = atl_services::connectivity::start(
            Arc::clone(&permissions),
            Arc::clone(&table),
            Arc::new(move || host_control.network()),
            Box::new(move |seen| change_control.network_change(seen)),
            Arc::new(move |intent, max| {
                sticky_activity.broadcast_as_system_max_api(intent, true, max);
            }),
            jobs.network_listener(),
            wifi,
        )
        .context("connectivity watch")?;
        binder::add_service(CONNECTIVITY, connectivity).context("addService connectivity")?;
        // the Wi-Fi connection is the connectivity agent's network: without connectivity (test only) there is none to show
        if wifi && !a.omit_service.iter().any(|s| s == WIFI) {
            binder::add_service(
                WIFI,
                atl_services::wifi::new_binder(
                    Arc::clone(&permissions),
                    Arc::clone(&table),
                    network,
                ),
            )
            .context("addService wifi")?;
        }
    }
    if !a.omit_service.iter().any(|s| s == POWER) {
        binder::add_service(
            POWER,
            atl_services::power::new_binder(Arc::clone(&permissions)),
        )
        .context("addService power")?;
    }
    if !a.omit_service.iter().any(|s| s == THERMAL) {
        binder::add_service(
            THERMAL,
            atl_services::power::new_thermal_binder(Arc::clone(&permissions)),
        )
        .context("addService thermalservice")?;
    }
    binder::add_service(
        SYSTEM_CONFIG,
        atl_services::system_config::new_binder(Arc::clone(&permissions)),
    )
    .context("addService system_config")?;
    if !a.omit_service.iter().any(|s| s == UI_MODE) {
        binder::add_service(
            UI_MODE,
            atl_services::uimode::new_binder(Arc::clone(&permissions), Arc::clone(&tasks)),
        )
        .context("addService uimode")?;
    }
    if !a.omit_service.iter().any(|s| s == LOCALE) {
        binder::add_service(
            LOCALE,
            atl_services::locale::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                Arc::clone(&tasks),
            ),
        )
        .context("addService locale")?;
    }
    binder::add_service(
        TRUST,
        atl_services::trust::new_binder(Arc::clone(&permissions)),
    )
    .context("addService trust")?;
    if !a.omit_service.iter().any(|s| s == NETWORK_MANAGEMENT) {
        binder::add_service(
            NETWORK_MANAGEMENT,
            atl_services::network_management::new_binder(Arc::clone(&permissions)),
        )
        .context("addService network_management")?;
    }
    if !a.omit_service.iter().any(|s| s == TIME_ZONE_DETECTOR) {
        binder::add_service(
            TIME_ZONE_DETECTOR,
            atl_services::time_zone_detector::new_binder(Arc::clone(&permissions)),
        )
        .context("addService time_zone_detector")?;
    }
    if !a.omit_service.iter().any(|s| s == TIME_DETECTOR) {
        binder::add_service(
            TIME_DETECTOR,
            atl_services::time_detector::new_binder(Arc::clone(&permissions)),
        )
        .context("addService time_detector")?;
    }
    if !a.omit_service.iter().any(|s| s == TELEPHONY_REGISTRY) {
        binder::add_service(
            TELEPHONY_REGISTRY,
            atl_services::telephony_registry::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
            ),
        )
        .context("addService telephony.registry")?;
    }
    // Context.ACCOUNT_SERVICE / Context.DEVICE_IDLE_CONTROLLER: published on every device (SystemServer.java:1619, DeviceIdleController.java:2696)
    if !a.omit_service.iter().any(|s| s == ACCOUNT) {
        binder::add_service(ACCOUNT, accounts.binder()).context("addService account")?;
    }
    if !a.omit_service.iter().any(|s| s == DEVICE_IDLE) {
        binder::add_service(
            DEVICE_IDLE,
            atl_services::device_idle::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                Arc::clone(&power_save),
            ),
        )
        .context("addService deviceidle")?;
    }
    if !a.omit_service.iter().any(|s| s == LOCATION) {
        binder::add_service(
            LOCATION,
            atl_services::location::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                automotive,
            ),
        )
        .context("addService location")?;
    }
    if !a.omit_service.iter().any(|s| s == NETSTATS) {
        binder::add_service(
            NETSTATS,
            atl_services::netstats::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                atl_services::appops::AppOps::new(
                    Arc::clone(&permissions),
                    Arc::clone(&table),
                    Arc::clone(&uid_views),
                ),
            ),
        )
        .context("addService netstats")?;
    }
    if !a.omit_service.iter().any(|s| s == SHORTCUT) {
        binder::add_service(
            SHORTCUT,
            atl_services::shortcut::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                Arc::clone(&tasks),
                Arc::clone(&uid_views),
                a.system_dir.clone(),
            ),
        )
        .context("addService shortcut")?;
    }
    binder::add_service(
        SLICE,
        atl_services::slice::new_binder(Arc::clone(&table), Arc::clone(&permissions)),
    )
    .context("addService slice")?;
    binder::add_service(
        DEVICE_POLICY,
        atl_services::device_policy::new_binder(Arc::clone(&permissions)),
    )
    .context("addService device_policy")?;
    binder::add_service(
        USAGE_STATS,
        atl_services::usagestats::new_binder(
            Arc::clone(&table),
            Arc::clone(&permissions),
            atl_services::appops::AppOps::new(
                Arc::clone(&permissions),
                Arc::clone(&table),
                Arc::clone(&uid_views),
            ),
            activity.usage_log(),
        ),
    )
    .context("addService usagestats")?;
    if !a.omit_service.iter().any(|s| s == APPWIDGET) {
        binder::add_service(
            APPWIDGET,
            atl_services::appwidget::new_binder(Arc::clone(&table), Arc::clone(&permissions)),
        )
        .context("addService appwidget")?;
    }
    if !a.omit_service.iter().any(|s| s == STORAGE_STATS) {
        binder::add_service(
            STORAGE_STATS,
            atl_services::storage_stats::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                atl_services::appops::AppOps::new(
                    Arc::clone(&permissions),
                    Arc::clone(&table),
                    Arc::clone(&uid_views),
                ),
                disk_control,
            ),
        )
        .context("addService storagestats")?;
    }
    binder::add_service(
        STATS_MANAGER,
        atl_services::statsmanager::new_binder(
            Arc::clone(&permissions),
            atl_services::appops::AppOps::new(
                Arc::clone(&permissions),
                Arc::clone(&table),
                Arc::clone(&uid_views),
            ),
        ),
    )
    .context("addService statsmanager")?;
    binder::add_service(
        CREDENTIAL,
        atl_services::credential::new_binder(Arc::clone(&table), Arc::clone(&permissions)),
    )
    .context("addService credential")?;
    if !a.omit_service.iter().any(|s| s == CROSS_PROFILE_APPS) {
        binder::add_service(
            CROSS_PROFILE_APPS,
            atl_services::cross_profile_apps::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
            ),
        )
        .context("addService crossprofileapps")?;
    }
    if !a.omit_service.iter().any(|s| s == REMOTE_PROVISIONING) {
        binder::add_service(
            REMOTE_PROVISIONING,
            atl_services::remote_provisioning::new_binder(),
        )
        .context("addService remote_provisioning")?;
    }
    if !a.omit_service.iter().any(|s| s == SAFETY_CENTER) {
        binder::add_service(
            SAFETY_CENTER,
            atl_services::safety_center::new_binder(Arc::clone(&table), Arc::clone(&permissions)),
        )
        .context("addService safety_center")?;
    }
    if !a.omit_service.iter().any(|s| s == ROLLBACK) {
        binder::add_service(
            ROLLBACK,
            atl_services::rollback::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                activity.clone(),
            ),
        )
        .context("addService rollback")?;
    }
    if !a.omit_service.iter().any(|s| s == DEVICE_IDENTIFIERS) {
        // init copies ro.boot.serialno to ro.serialno; this build sets neither, so the service answers Build.UNKNOWN
        binder::add_service(
            DEVICE_IDENTIFIERS,
            atl_services::device_identifiers::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                Arc::clone(&uid_views),
                system_property("ro.serialno")?,
            ),
        )
        .context("addService device_identifiers")?;
    }
    if !a.omit_service.iter().any(|s| s == LEGACY_PERMISSION) {
        binder::add_service(
            LEGACY_PERMISSION,
            atl_services::legacy_permission::new_binder(
                atl_services::legacy_permission::LegacyPermission::new(
                    Arc::clone(&table),
                    Arc::clone(&permissions),
                    atl_services::appops::AppOps::new(
                        Arc::clone(&permissions),
                        Arc::clone(&table),
                        Arc::clone(&uid_views),
                    ),
                ),
            ),
        )
        .context("addService legacy_permission")?;
    }
    if !a.omit_service.iter().any(|s| s == DROPBOX) {
        binder::add_service(
            DROPBOX,
            atl_services::dropbox::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                atl_services::appops::AppOps::new(
                    Arc::clone(&permissions),
                    Arc::clone(&table),
                    Arc::clone(&uid_views),
                ),
            ),
        )
        .context("addService dropbox")?;
    }
    if !a.omit_service.iter().any(|s| s == DOMAIN_VERIFICATION) {
        binder::add_service(
            DOMAIN_VERIFICATION,
            atl_services::domain_verification::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
            ),
        )
        .context("addService domain_verification")?;
    }
    if !a.omit_service.iter().any(|s| s == PERFORMANCE_HINT) {
        binder::add_service(PERFORMANCE_HINT, atl_services::hint_manager::new_binder())
            .context("addService performance_hint")?;
    }
    if !a.omit_service.iter().any(|s| s == STATUS_BAR) {
        binder::add_service(
            STATUS_BAR,
            atl_services::status_bar::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
                Arc::clone(&uid_views),
            ),
        )
        .context("addService statusbar")?;
    }
    if !a.omit_service.iter().any(|s| s == BATTERY_STATS) {
        // BatteryService's constructor waits for the declared health HAL (HealthServiceWrapperAidl); undeclared = atld ran without `--health`: no battery services, said so
        if binder::is_declared(atl_services::battery::IHEALTH).context("isDeclared IHealth")? {
            let health = binder::wait_for_interface::<
                dyn atl_aidl::health::aidl::android::hardware::health::IHealth::IHealth,
            >(atl_services::battery::IHEALTH)
            .context("waiting for the health HAL")?;
            let system_broadcasts = activity.clone();
            let (properties, stats) = atl_services::battery::new_binders(
                health,
                Arc::clone(&permissions),
                Arc::new(move |intent, sticky| {
                    system_broadcasts.broadcast_as_system(intent, sticky);
                }),
                jobs.charging_listener(),
            )
            .context("registering with the health HAL")?;
            binder::add_service(BATTERY_PROPERTIES, properties)
                .context("addService batteryproperties")?;
            binder::add_service(BATTERY_STATS, stats).context("addService batterystats")?;
        } else {
            writeln!(
                std::io::stderr(),
                "battery: {} not declared; no batterystats / batteryproperties",
                atl_services::battery::IHEALTH
            )?;
        }
    }
    if !a.omit_service.iter().any(|s| s == PERMISSION_CHECKER) {
        binder::add_service(
            PERMISSION_CHECKER,
            atl_services::permission_checker::new_binder(
                Arc::clone(&permissions),
                Arc::clone(&table),
                atl_services::appops::AppOps::new(
                    Arc::clone(&permissions),
                    Arc::clone(&table),
                    Arc::clone(&uid_views),
                ),
            ),
        )
        .context("addService permission_checker")?;
    }
    if !a.omit_service.iter().any(|s| s == APP_OPS) {
        binder::add_service(
            APP_OPS,
            atl_services::appops::new_binder(
                Arc::clone(&permissions),
                Arc::clone(&table),
                uid_views,
            ),
        )
        .context("addService appops")?;
    }
    if !a.omit_service.iter().any(|s| s == WEBVIEW_UPDATE) {
        binder::add_service(
            WEBVIEW_UPDATE,
            atl_services::webview_update::new_binder(webview_package)?,
        )
        .context("addService webviewupdate")?;
    }
    if !a.omit_service.iter().any(|s| s == PERMISSION_MANAGER) {
        binder::add_service(
            PERMISSION_MANAGER,
            atl_services::permission_manager::new_binder(
                Arc::clone(&table),
                Arc::clone(&permissions),
            ),
        )
        .context("addService permissionmgr")?;
    }
    binder::add_service(
        PERMISSION_CONTROLLER,
        atl_services::permission_controller::new_binder(Arc::clone(&permissions)),
    )
    .context("addService permission")?;
    binder::add_service(NOTIFICATION, notices.binder()).context("addService notification")?;
    binder::add_service(
        ALARM,
        atl_services::alarm::new_binder(
            Arc::clone(&table),
            Arc::clone(&permissions),
            Arc::clone(&power_save),
        ),
    )
    .context("addService alarm")?;
    if !a.omit_service.iter().any(|s| s == JOB_SCHEDULER) {
        // the inputs were declared above (connectivity's listener at its start, before any restored job is judged)
        jobs.restore();
        binder::add_service(JOB_SCHEDULER, jobs.binder()).context("addService jobscheduler")?;
    }
    let mut sensors = None;
    if !a.no_sensor_service {
        // the machine's sensors through the platform layer, listed once at start
        let source: Arc<dyn atl_platform_host::Sensors> =
            Arc::new(atl_platform_host::PlatformSensors::default());
        let hub = atl_services::sensor::SensorHub::new(
            source,
            a.sensor_injection.as_deref(),
            (!a.no_sensor_focus_check).then(|| Arc::clone(&focus)),
        );
        hub.follow_panel(tasks.panel_half_turn());
        writeln!(
            std::io::stderr(),
            "sensor: {} sensors listed",
            hub.sensor_list().len()
        )?;
        sensors = Some(Arc::clone(&hub));
        binder::add_service(SENSOR, atl_services::sensor_wire::new_binder(hub))
            .context("addService sensorservice")?;
    }
    // the bare file name is the load name the Parcel form carries (atl-libinput KeyCharacterMap::load); only the physical keyboard's map takes the desktop overlay (its keys are the composer's)
    let kcm = |name: &str, esc_back: bool| -> anyhow::Result<Vec<u8>> {
        let path = a.keychars.join(name);
        let contents =
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        atl_services::input::keyboard_map(name, &contents, esc_back)
            .with_context(|| format!("loading {}", path.display()))
    };
    writeln!(
        std::io::stderr(),
        "input: esc-back {}",
        if a.desktop_input.esc_back {
            "on"
        } else {
            "off"
        }
    )?;
    let key_maps = Arc::new(
        atl_services::input::KeyMaps::new(
            kcm("Virtual.kcm", false)?,
            kcm("Generic.kcm", a.desktop_input.esc_back)?,
        )
        .map_err(anyhow::Error::msg)?,
    );
    let layout = a
        .keylayout
        .to_str()
        .context("--keylayout is not UTF-8")
        .and_then(|path| {
            atl_libinput::KeyLayoutMap::load(path).with_context(|| format!("loading {path}"))
        })?;
    let input = atl_services::input::new_binder(
        &key_maps,
        &layout,
        Arc::clone(&agents),
        Arc::clone(&tasks),
        Arc::clone(&permissions),
    )
    .map_err(anyhow::Error::msg)?;
    binder::add_service(INPUT, input).context("addService input")?;
    binder::add_service(
        compositor_registry::SERVICE,
        atl_services::registry_service::new_binder(
            Arc::clone(&agents),
            Arc::clone(&tasks),
            activity.clone(),
            key_maps,
            sensors,
            usage_meter,
        ),
    )
    .context("addService compositor registry")?;
    exit_totals_on_terminate(activity.clone())?;
    writeln!(std::io::stderr(), "services: ready")?;
    // ActivityManagerService.systemReady's order: the persistent apps, then the home activity (Provision on a root that has not been set up); then the start-time broadcasts
    activity.start_persistent_apps();
    activity.start_home(a.skip_setup_wizard);
    // the boot starts are made: Tasks from here on get a starting window (AOSP enableScreenAfterBoot follows the systemReady starts)
    tasks.enable_display();
    // the start-time broadcasts: the install's package broadcasts, then the boot ones (UserController's order); processes are ready here, so no before-boot flag
    activity.package_broadcasts(&installed.reports, &installed.audience, &package_monitors);
    activity.boot_completed();
    if let Some((package, class)) = launch {
        activity
            .start_launcher(package, class)
            .map_err(anyhow::Error::msg)?;
    }
    // after `--launch`: the host counts its boot as in use until this first report
    activity.open_use_report();
    ProcessState::join_thread_pool();
    Ok(())
}
