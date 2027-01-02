// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test app`: the M2 gate. The test APK (xtask-harness/testdata/app: a manifest and one Activity whose onCreate logs [`MARKER`]) is started the Android way by atld: atl-binderd,
//! AOSP servicemanager, the M2 services (atl-system-services), then the services start the app through atld's process control (the broker's sandbox); ActivityThread attaches, is bound, launches the activity.
//! The APK is built here as an app is built (atld_run.rs); the package record atld installs is read back from it (`aapt2 dump xmltree`, manifest.rs), not restated.
//! Every run has the graphics allocator HAL (it must register with servicemanager, the VINTF-declared way) and the GL driver (`Runtime::with_gl_driver`).
//! Fonts sub-gate ([`FONTS`]): the app's text advances equal the pinned test fonts' hmtx sums, i.e. atld's font list (atl-fonts via fontconfig) reached Typeface; `--font-break` must fail it.
//! Config row ([`FIRST_CONFIG`]): the first config eglChooseConfig lists for RGB 8 minimum on pbuffer surfaces reports a FIXED Android pixel format (no float config for a request that omits the component type). The GL driver's break `--egl-break no_config_filter` must fail it.
//! Pass: [`MARKER`] in the app's log within [`LIMIT`], then the startActivityForResult round trip after it ([`result_failures`]; `--result-break` must fail it). Always printed: the services' counters (unimplemented calls and refused parcelables, atld_run.rs `counter_lines`); on failure also the atld, app and services log tails.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use atl_layout::Layout;
use atl_services_types::hw_timeouts::{HwTimeouts, PROC_START_TIMEOUT_BASE_MS};

use crate::atld_run::{Package, Run, Runtime, children_outside_broker, counter_lines, counters};
use crate::gl_scene::{Judged, Scene};
use crate::native_load::PLAYER_STEPS;
use crate::test_fonts;
use crate::wait::{self, LOOP_POLL, Miss, WATCH_POLL, Wait, until_child};
use crate::window::{self, WINDOW_MS};
use crate::{gl_probe, jni_fixture, manifest};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// liblog tag filter of the app (ANDROID_LOG_TAGS).
    #[arg(long, default_value = "*:i")]
    log_tags: String,
    /// Print the whole app log.
    #[arg(long, short)]
    verbose: bool,
    /// The test fonts' conf prefers the mono font for sans-serif, so the fonts sub-gate must fail (the gate's deliberate break).
    #[arg(long)]
    font_break: bool,
    /// The bridge-1 JNI fixture variant packaged, by API level = the APK's minSdk: 21 = emulated TLS, 29 = ELF TLS (jni_fixture.rs).
    #[arg(long, default_value_t = jni_fixture::EMULATED_TLS_API)]
    fixture_api: u32,
    /// The fixture's ISA (an arches.toml row with `[guest]`), default the host's (identity). A foreign one ships only that ABI's libraries, so the app runs under that ISA's QEMU engine (staged with its guest), and the calls the engine does not carry yet are skipped and listed (`QEMU_DEFERRED`).
    /// Needs the ISA's NB guest built (`xtask native --native-bridge <isa>`).
    #[arg(long)]
    fixture_arch: Option<String>,
    /// The C12 break: leaves this native-bridge guest library (an NB_LIBS file, e.g. libstdc++.so or libz.so) out of the guest, so the legacy fixture's load fails naming it; the gate must then go red.
    #[arg(long)]
    drop_nb_lib: Option<String>,
    /// The SoundPool break: unlinks libsoundpool.so from the ART lib dir, so `new SoundPool` must fail naming it and the soundpool line must go red.
    #[arg(long)]
    soundpool_break: bool,
    /// The MediaPlayer break: unlinks libmedia_jni.so from the ART lib dir, so `new MediaPlayer` must fail and the mediaplayer lines must go red.
    #[arg(long)]
    mediaplayer_break: bool,
    /// The per-service break: the services do not register this [`SERVICE_LINES`] service (repeat), so its manager is null and its line must go red.
    #[arg(long)]
    omit_service: Vec<String>,
    /// The media player break: the app starts with `--no-media-player-service` (atld, then the launcher), so the view answers no media.player; the probe's lookup is never answered and its line reads "no answer", so the gate must go red.
    #[arg(long)]
    media_player_break: bool,
    /// The result break: the services owe no start its result (atld `--no-activity-result`), so Main's startActivityForResult answers never arrive and the result lines must go red.
    #[arg(long)]
    result_break: bool,
    /// The cross-package break: the services never launch the record waiting for the peer package's process at its attach (atld `--hold-attach-launch`), so Caller waits paused for a result that never comes and the xpkg rows must go red.
    #[arg(long)]
    xpkg_break: bool,
    /// The intent-sender break: startActivityIntentSender starts nothing (atld `--no-intent-sender-start`), so the peer's IntentSender start never returns its result and the xpkg-sender row must go red.
    #[arg(long)]
    intent_sender_break: bool,
    /// The bound-service break: every bindService answers 0 (atld `--no-bind-service`), so no ServiceConnection connects and no job service is bound: the bound-service and jobrun lines must go red.
    #[arg(long)]
    bind_break: bool,
    /// The job-runner break: the jobscheduler stores jobs and never runs them (atld `--no-job-runner`), so AtlJob.onStartJob never runs and the jobrun line must go red.
    #[arg(long)]
    job_runner_break: bool,
    /// The account break: the account service adds nothing (atld `--no-account-add`), so the account rows (add, visibility, restart restore) must go red.
    #[arg(long)]
    account_break: bool,
    /// The invalidate break: invalidateAuthToken refuses a caller that does not manage the type (atld `--invalidate-owner-check`), so the client's invalidate row must go red.
    #[arg(long)]
    invalidate_break: bool,
    /// The switch-off run (atld `--grant-notifications false`, OD5's off = AOSP): POST_NOTIFICATIONS starts denied, so the app's request is dismissed (PERMISSION_DISMISSED).
    /// On (default): the grant is the state (PERMISSION_GRANTED_BY_DEFAULT), and the notification rows judge the on mode.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    grant_notifications: bool,
    /// The switch-off run (atld `--network-as-wifi false` = AOSP without Wi-Fi): no FEATURE_WIFI, no `wifi` service (WifiManager null), the host network as Ethernet.
    /// On (default): the wifi, connectivity, features and null-services rows judge the on mode (one connected, redacted Wi-Fi).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    network_as_wifi: bool,
    /// The follow-the-desktop run (atld `--follow-desktop-theme`): atld reads the fake portal (colour scheme dark), so the uimode row judges night on; after the marker the gate flips the portal to light and the app must see the live uiMode ([`LIVE_NIGHT`]). Off (default) = AOSP NIGHT_NO whatever the portal says.
    #[arg(long)]
    follow_desktop_theme: bool,
    /// The routing break: the legacy fixture is linked without DT_NEEDED `libc.so`, so the NativeBridge core refuses it, glibc's dlerror surfaces and the legacy rows must go red.
    #[arg(long)]
    legacy_no_libc: bool,
    /// The thread-priority break: apps start without the app seccomp filter (atld `--no-app-seccomp`), so restoring a thread's priority after BACKGROUND meets the kernel's EACCES on a host that grants
    /// RLIMIT_NICE below 40, Process.setThreadPriority throws SecurityException and the priority line must go red.
    #[arg(long)]
    priority_break: bool,
    /// The cpuinfo break (with `--fixture-arch` foreign): atld gets no `--cpuinfo-probe`, so the app's Java reads the host's /proc/cpuinfo while its translated library reads the engine's, and the cpuinfoView line must go red.
    #[arg(long)]
    cpuinfo_break: bool,
    /// The system-features break: the run places none of AOSP's static permission files (atld_run.rs FEATURE_FILES), so the always-present feature reads false and the features line must go red.
    #[arg(long)]
    features_break: bool,
    /// The flag-storage break: the run places nothing in /metadata/aconfig, so the platform's flag reader finds no package and the aconfig line must go red (storage=error).
    #[arg(long)]
    aconfig_break: bool,
    /// The WebView provider break: the run does not place the provider package (`<out>/partitions/product/app/webview/webview.apk`), so webviewupdate has no current package and the
    /// webview-package line must go red (null).
    #[arg(long)]
    webview_provider_break: bool,
    /// The settings provider break: the run does not place AOSP SettingsProvider, so no package declares the `settings` authority, getContentProvider answers null and the settings line must go red.
    #[arg(long)]
    settings_provider_break: bool,
    /// The provisioning break: the run does not place AOSP Provision, so the two settings stay 0 and the provisioned line never comes.
    #[arg(long)]
    provision_break: bool,
    /// The WebView engine break: the run's library dir lacks the engine module (libatl_webview_linux.so) = a host without WebKit, so atld's probe fails and declares no FEATURE_WEBVIEW:
    /// getProvider throws AOSP's no-WebView UnsupportedOperationException (:345) and the webview-ua, webview-package (null) and webview-page lines must go red.
    #[arg(long)]
    webview_engine_break: bool,
    /// The probe join break: atld writes the host features without reading its web engine probe, so `features: host` lacks webview and the lines `--webview-engine-break` turns red go red.
    #[arg(long)]
    webview_join_break: bool,
    /// The WebView sandbox break: atld runs without the apps' web-process channel (no `--flatpak-spawn`), so WebKit tries its own bubblewrap inside the app sandbox, which
    /// Landlock forbids, and aborts the app at the first load (`Connection: failed to receive credentials`): the webview-page line must go red.
    #[arg(long)]
    webview_sandbox_break: bool,
    /// A GL driver break (repeat; atl-egl-driver build.rs `BREAKS`, e.g. `no_config_filter`, which must fail the config row): the run places a driver built with feature `break-<name>`.
    #[arg(long = "egl-break", value_name = "NAME")]
    egl_break: Vec<String>,
    /// The public-list break (LN6a-2): the run places no test-only `/system/etc/public.libraries-atltest.txt`, so `libatlext.atltest.so` is no native library of the registry and ApplicationInfo lists no native row; the native-libs line must go red.
    #[arg(long)]
    drop_ext_list: bool,
    /// Set by `remote test app` ([`remote`]): the run goes to this target, headless.
    #[arg(skip)]
    remote: Option<RemoteTest>,
}

/// `remote test app`'s target: ssh alias (or `local:<dir>`), the bundle break, and whether it runs (`--apply`) or only prints the plan.
pub(crate) struct RemoteTest {
    host: String,
    brk: Option<crate::remote::Break>,
    apply: bool,
    render_node: Option<Box<str>>,
}

/// atld's limit on the target: the marker's [`LIMIT`], then the watch and one stall after it at the base [`RESULT_STALL_BASE_MS`] (x1: the run logs its multiplier only itself, so none is known before
/// it starts, and a remote run has no watch to scale). atld runs to it (nothing stops it earlier there), and its logs come back then; the target is not watched, so this is one fixed budget for
/// the whole chain, not the local watch's progress bound.
const REMOTE_LIMIT: Duration =
    Duration::from_secs(LIMIT.as_secs() + RESULT_STALL_BASE_MS / 1000 + WINDOW_MS / 1000 + 1);

/// The local gate's checks the headless subset does not claim, each with why (printed as `app: SKIP`).
const REMOTE_SKIPPED: [(&str, &str); 4] = [
    (
        "children_outside_broker",
        "reads atld's process tree through this host's /proc; atld runs on the target",
    ),
    (
        "exit totals",
        "atld ends at the target's limit (timeout), not at the gate's stop, so the exit rows have nothing to compare",
    ),
    (
        "webview-ua, webview-settings, webview-create-window, webview-cookie-set, webview-cookie-web, webview-download, webview-scale, webview-override, webview-scheme, webview-http, webview-frames, webview-threads, webview-reenter, webview-bridge-views, webview-bridge-latency, webview-slow-callback, webview-looper-thread, webview-classloader",
        "WebKitSettings needs a GDK display: no compositor on a headless run",
    ),
    (
        "fonts, cacerts, soundpool, mediaplayer, media.player, services, async and result rows, signatures, pendingintent, processes, settings, webview-package, features, native-libs, priority, counters, prop rows",
        "outside the headless subset (start, onCreate/onResume, no fault, guest JNI rows); the local gate judges them",
    ),
];

/// `xtask remote test app` (remote.rs): the headless subset of the gate on a target. The run is built for `--arch` and recorded here, pushed and checked on the target (remote.rs `Target::deliver`), then atld runs there headless
/// (no compositor) through the same `RemoteRun` as `gl`'s; the logs come back at its limit. Judged: the process start, Main's onCreate and resume lines, no fault, the guest JNI (bridge1) rows. Every other check is named as skipped.
pub fn remote(root: &Path, a: &crate::remote::TestArgs) -> Result<ExitCode> {
    let args = Args {
        host: a.target_arch.resolve(root)?,
        out: a.out.clone(),
        java_out: None,
        log_tags: "*:i".to_owned(),
        verbose: false,
        font_break: false,
        fixture_api: jni_fixture::EMULATED_TLS_API,
        fixture_arch: a.fixture_arch.clone(),
        drop_nb_lib: None,
        drop_ext_list: false,
        soundpool_break: false,
        mediaplayer_break: false,
        omit_service: Vec::new(),
        media_player_break: false,
        result_break: false,
        xpkg_break: false,
        intent_sender_break: false,
        bind_break: false,
        job_runner_break: false,
        account_break: false,
        invalidate_break: false,
        grant_notifications: true,
        network_as_wifi: true,
        follow_desktop_theme: false,
        legacy_no_libc: false,
        priority_break: false,
        cpuinfo_break: false,
        features_break: false,
        aconfig_break: false,
        webview_provider_break: false,
        settings_provider_break: false,
        provision_break: false,
        webview_engine_break: false,
        webview_join_break: false,
        webview_sandbox_break: false,
        egl_break: Vec::new(),
        remote: Some(RemoteTest {
            host: a.host.clone(),
            brk: a.brk,
            apply: a.apply,
            render_node: a.render_node.clone(),
        }),
    };
    run(root, &args)
}

/// The fixture's dir.
const FIXTURE: &str = "xtask-harness/testdata/app";
/// The generated sources of android.provider.flags' exported library (gate_goals `app`), below the Java build dir: the fixture compiles them in, as an app links the library.
const FLAGS_SRCJAR: &str = "device/configinfra_framework_flags_java_exported_lib/gen/configinfra_framework_flags_java_exported_lib.srcjar";
/// What Main.onCreate logs (tag `AtlTest`), as the launcher's logger writes it (`<tag>: <message>`).
const MARKER: &str = "AtlTest: onCreate reached";
/// Main.onCreate's CA line before [`MARKER`]: the default TrustManagerFactory trusts a distro root (atld's /system CA store, cacerts.rs); `cacerts: trusted ...` passes, `cacerts: FAIL ...` says why not.
const CACERTS: &str = "AtlTest: cacerts: ";
/// Main.onCreate's fonts line: `default=<adv> monospace=<adv>`, Typeface.DEFAULT's and MONOSPACE's advance of [`FONT_TEXT`] at text size 2048 (Main.FONT_SIZE), kerning/ligatures off.
/// Pass: each equals the pinned font's hmtx sum (test_fonts.rs `advance`, read-fonts): Roboto for the default (atld's fonts.toml sans-serif row through fontconfig), Droid Sans Mono for monospace.
const FONTS: &str = "AtlTest: fonts: ";
/// Main.onCreate's SoundPool line: `soundpool: constructed` when `new SoundPool` loaded libsoundpool.so and returned (the load gate, plan A-early), after its release; otherwise what it threw.
const SOUNDPOOL: &str = "AtlTest: soundpool: ";
/// The audio service's calls the SoundPool row makes (IAudioService, services.toml `audio`): the track at construction, the release. Each must be answered in the services' log.
const SOUNDPOOL_CALLS: [&str; 2] = ["trackPlayer", "releasePlayer"];
/// Main.onCreate's MediaPlayer lines: `AtlTest: mediaplayer: <step> ok`, or `<step> <throwable>`, one per step of native_load.rs PLAYER_STEPS (Happy Jump's GameShared.loadMusic sequence).
const MEDIAPLAYER: &str = "AtlTest: mediaplayer: ";
/// AOSP's ALOGE in MediaPlayer::start for a player in Idle (mediaplayer.cpp:364, tag MediaPlayerNative, state 1 = MEDIA_PLAYER_IDLE): start() reached the native player and was refused there. Java's _start throws nothing for that (android_media_MediaPlayer.cpp), so this line is the only evidence the native path ran.
const MEDIAPLAYER_START: &str = "MediaPlayerNative: start called in state 1";
/// The names for which an ordinary app's getSystemService answers null today (`!`: throws): services ATL does not publish, or that a phone also hides from an app without the hardware or the permission.
/// The literal is what the run shows, not what a phone answers: publishing a service takes its name out.
const NULL_SERVICES: &str = "adb advanced_protection ambient_context app_function app_hibernation app_prediction attestation_verification authentication_policy blocked_numbers broadcastradio bugreport color_display! consumer_ir content_capture contexthub contextual_search dataloader_manager device_lock device_state! dream dynamic_system ecm_enhanced_confirmation ethernet face file_integrity fingerprint font game hardware_properties hdmi_control healthconnect incremental intrusion_detection ipsec iris lights media_metrics media_quality midi nearby netd netpolicy network_score network_watchlist oem_lock on_device_intelligence pac_proxy people permission_controller! persistent_data_block ranging reboot_readiness recovery role rttmanager search! search_ui security_state sensor_privacy serial servicediscovery shared_connectivity smartspace soundtrigger supervision system_update test_network! textservices translation transparency tv_ad tv_input tv_interactive_app tv_tuner_resource_mgr ui_translation usb uwb virtualdevice virtualization vpn_management! vrmanager wallpaper_effects_generation wearable_sensing webviewupdate wifi wifi_usd wifiaware wifip2p wifirtt wifiscanner";

/// Main.onCreate's lines for services an app reaches through a manager that is null without them: (servicemanager name, line prefix, expected value; None = derived from the host, [`service_want`]). A missing service logs `absent`.
/// connectivity: [`connectivity_want`].
/// permissionmgr: PackageManager.checkPermission for the fixture itself: ACCESS_NETWORK_STATE is requested + NORMAL -> granted (0, permission.rs rule A); CAMERA is not requested -> denied (-1).
/// notification: Main.channels creates channel `atl.test` at IMPORTANCE_LOW (2) and reads it back: PreferencesHelper.createNotificationChannel gives a new app channel the package's visibility
/// (VISIBILITY_NO_OVERRIDE, -1000); the channel list holds it alone; an unknown id reads null; re-creating it at IMPORTANCE_HIGH keeps 2 (an app may only lower an existing channel's importance).
/// power: Main.power: a desktop session is interactive with battery saver off; PARTIAL is a supported level; a PARTIAL wake lock is held after acquire and not after release
/// (WAKE_LOCK is requested + NORMAL -> granted; a refused acquire or release throws SecurityException and the line reads `threw ...`).
/// uimode: Main.uiMode: UI_MODE_TYPE_NORMAL (1), MODE_NIGHT_NO (1), and the Configuration's uiMode TYPE_NORMAL | NIGHT_NO = 0x11 = 17 (UiModeManagerService's default for a normal device). With `--follow-desktop-theme` and the fake portal saying dark: night = MODE_NIGHT_AUTO (0), uiMode 0x21 = 33 (the night bits come from the desktop, as AOSP's computed night).
/// locale: Main.locales: no per-app locale is stored, so the fixture's own are LocaleManagerService.getApplicationLocales' empty list (:450-460, "[]"); getSystemLocales (:534-554) is the global
/// configuration's list, the same the app's Configuration holds (`config`); `android` is not the caller's package and the fixture lacks READ_APP_SPECIFIC_LOCALES -> SecurityException; an unknown package
/// fails isPackageOwnedByCaller (:363) -> IllegalArgumentException.
/// shortcut: Main.shortcuts against ShortcutService (svc/pm/ShortcutService.java): max 15 per activity (DEFAULT_MAX_SHORTCUTS_PER_ACTIVITY :182), icon 96 dp (:188), not rate-limited = calls left (the fixture is in front: getApiCallCount resets for a foreground uid, ShortcutPackage :695), no launcher to pin -> pinSupported false; set [a, b] + add [c] answer true; ids come out in ArrayMap order
/// (String.hashCode "a" 97 < "b" 98 < "c" 99) with ranks 0..2 by adjustRanks (set's implicit ranks, then the added one last); nothing pinned; removing b re-ranks c to 1; 16 at once exceed 15 for the
/// one activity (enforceMaxActivityShortcuts :1805) -> IllegalArgumentException; package `android` is not the caller's (verifyCaller :1740) -> SecurityException; requestPinShortcut false; removeAll -> 0.
/// network_management: Main.netmgmt, raw transactions of INetworkManagementService (AIDL order: listInterfaces 3, setUidCleartextNetworkPolicy 21, isBandwidthControlEnabled 22): NetworkManagementService answers
/// isBandwidthControlEnabled true to anyone (1), listInterfaces needs NETWORK_STACK / CONNECTIVITY_INTERNAL (SecurityException for the fixture), setUidCleartextNetworkPolicy of the caller's own uid needs nothing (StrictMode's call).
/// time_zone_detector: Main.tzdetector: TimeZoneDetector's constructor needs the service (getServiceOrThrow; `manager=yes`), and getCapabilitiesAndConfig enforces MANAGE_TIME_AND_ZONE_DETECTION (SecurityException for the fixture).
/// time_detector: Main.timedetector: TimeDetectorImpl's constructor needs the service (getServiceOrThrow; `manager=yes`, and `time_manager`, which needs both detectors, is no longer null), and getCapabilitiesAndConfig enforces MANAGE_TIME_AND_ZONE_DETECTION (SecurityException for the fixture).
/// trust: Main.keyguard: KeyguardManager's constructor needs `trust` (getServiceOrThrow) and the window service's keyguard calls; with no lock-screen credential the manager is non-null and isDeviceLocked, isKeyguardLocked, isDeviceSecure, isKeyguardSecure are all false.
/// jobscheduler: Main.jobs: each enqueue answers RESULT_SUCCESS (1); the second, of an equal JobInfo, joins the first job (JobSchedulerService.scheduleAsPackage), so one job is pending; cancel removes it;
/// a job whose service is an activity fails enforceValidJobRequest ("non-existent component") -> IllegalArgumentException.
/// appops: Main.appOps (AppOpsManager.MODE_ALLOWED 0, MODE_IGNORED 1, MODE_ERRORED 2): POST_NOTIFICATION's mode (`{post}`) follows the run's switch: granted -> MODE_ALLOWED, denied -> MODE_IGNORED (PermissionPolicyService's sync); COARSE_LOCATION's is not
/// requested -> the op's default MODE_ALLOWED, noted the same; noted for `android` (not the fixture's uid) -> MODE_ERRORED (noteOperationUnchecked); checkPackage passes for the fixture, throws for `android`.
/// queryservices: Main.queryServices: PackageManager.queryIntentServices of action atl.test.BIND scoped to the fixture finds its one `<service>` with that filter (AtlBound; ComputerEngine
/// queryIntentServicesInternalBody), and of Play billing's Intent (action ...InAppBillingService.BIND, package com.android.vending, not installed) an empty list. A service without the method
/// answers null, which ApplicationPackageManager turns into an empty list: `own=0`.
/// user: Main.userProfile: the process user is the full system user, not a profile (UserManagerService.getProfileType:2590 answers ""), so isProfile and isManagedProfile are false.
/// zen: Main.zen: Do Not Disturb off (ZenModeHelper.getZenMode:396 ZEN_MODE_OFF) -> NotificationManager.zenModeToInterruptionFilter -> INTERRUPTION_FILTER_ALL (1).
/// receiver: Main.receiverInfo: ComputerEngine.getReceiverInfo:3810 answers the declared `<receiver>` (exported="false" in the manifest) and null for an undeclared class, which
/// ApplicationPackageManager.getReceiverInfo turns into NameNotFoundException. A service without the method answers null for both: `own=threw NameNotFoundException`.
/// installer: Main.installerSessions: IPackageManagerBase.getPackageInstaller:599 answers the installer service; with no session PackageInstallerService.getMySessions:1374 and getAllSessions:1354
/// are empty and getSessionInfo:1324 null. A service without getPackageInstaller answers null, and PackageInstaller's first call throws NullPointerException.
/// session: Main.storeSession: createSessionInternal keeps the params a store sets (the installer the caller's own package, so no permission is needed) and the session is the caller's in
/// getSessionInfo and getMySessions / getAllSessions until abandonSession:1170; the callback hears onSessionCreated and onSessionFinished(false). openSession is not implemented: the
/// `session-write:` line is read by a person, not the gate.
/// audiodevices: Main.audioDevices: the app's AudioPolicyService (atl-audioflinger policy.rs) lists one device port, the speaker (AudioPolicyManager::listAudioPorts:5275; AudioDeviceInfo.TYPE_BUILTIN_SPEAKER 2,
/// a sink), no input; A2DP is not connected (getDeviceConnectionState:523 UNAVAILABLE). Without listAudioPorts, AudioManager.updateAudioPortCache fails and getDevices answers no device: `outputs=[]`.
/// telephony.registry: Main.telephony on a Wi-Fi-only device: no android.hardware.telephony* feature declared, and framework-res's legacy config_voice/sms/mobile_data_capable all false (java/overlay), which
/// TelephonyManager.hasCapability reads while the vendor API level is unset (< 2024Q2). So isVoiceCapable, isDeviceVoiceCapable, isSmsCapable false; getActiveModemCount 0 (multi-SIM config UNKNOWN, none
/// capable), getPhoneCount and getSupportedModemCount the same; getSimState SIM_STATE_UNKNOWN (0), not ABSENT, as on an AOSP Wi-Fi tablet: PhoneGlobals.onCreate returns without FEATURE_TELEPHONY
/// (config_force_phone_globals_creation false), so no ITelephony and no ISub is published: slot -1 = SIM_NOT_INSERTED -> DEFAULT_SIM_SLOT_INDEX (getSlotIndex), not the all-slots loop -> getSimStateForSlotIndex with a null ITelephony;
/// getPhoneType PHONE_TYPE_NONE (0: neither voice nor data capable); getNetworkOperator "" (operator_numeric unset); getDataState DATA_DISCONNECTED (0; null ITelephony).
/// registerTelephonyCallback reaches the registry, which delivers nothing (validatePhoneId: the service sees no modem) -> calls=0; without the registry the register NPEs.
/// batterystats: [`battery_want`] (the sticky ACTION_BATTERY_CHANGED read with a null receiver, isCharging, getIntProperty(CAPACITY)).
/// netstats: Main.netstats: TrafficStats for the app's uid and the device total read null stats (NetworkStatsService's native-null answer, netstats.rs) -> UNSUPPORTED -1 (TrafficStats.java:1343-1345).
/// account: Main.accounts on a device with no accounts: getAccountsByType / getAccounts -> AccountManagerService.getAccountsAsUser (:4584) empty; getAuthenticatorTypes (:1685) lists the fixture's
/// authenticators, read from res/xml/authenticator.xml (customTokens) and authenticator_tokens.xml (G6c's non-custom type) at install (AccountAuthenticatorCache.java:52-79; authtypes row).
/// The fixture's own types are managed by it (isAccountManagedByCaller :5958-5964), so the managed adds are stored (G6b: password, user data, visibility for the client package; G6c: the
/// `tok` account of the session rows), and on a root that holds them the restored state is removed (restart rows, [`account_restarts`]).
/// Auth$Malformed (same action, no meta-data) is skipped by the installer.
/// deviceidle: Main.deviceIdle: isIgnoringBatteryOptimizations (PowerManager.java:2701) -> isPowerSaveWhitelistApp (DeviceIdleController.java:2253-2259): no sysconfig allow-in-power-save entry and
/// no user allowlist -> false.
/// sharedlibs: Main.sharedLibraries: the manifest's optional `<uses-library>` com.android.location.provider is on the class path (the jar and permission file are in every run).
/// bigquery: Main.bigQuery: six services with 12000-character meta-data -> BaseParceledListSlice splits the reply and the app fetches the rest from its binder.
/// channelgroups: Main.channelGroups: createNotificationChannelGroup (GMS's first notification call; the list slice's element class was refused, so the app got IllegalArgumentException), a channel naming the group,
/// the group read back with that one channel, a channel naming an unknown group refused (PreferencesHelper.createNotificationChannel :1093), and deleting the group deleting the channel; a channel with a vibration pattern (so a VibrationEffect) is created and read back.
/// netdeath: Main.netDeath: two processes of the app in turn register 60 network callbacks and are killed holding them; a uid may hold 99, so the second gets all of its 60 only if the death released the first's.
/// restrictions: Main.restrictions, an app with nothing stored: UserManager.getApplicationRestrictions (own package, so getApplicationRestrictionsForUser of the own user), RestrictionsManager.getApplicationRestrictions and UserManager.getUserRestrictions each a non-null EMPTY Bundle (size 0; -1 = null, -2 = threw), no restrictions provider. AOSP never returns null for these (UserManagerService reads an empty Bundle for a package without a file); a null made gms's addAccount NPE.
/// crossprofileapps: Main.crossProfile on the one user without profiles: no target user, nothing allowed across profiles; startMainActivity even into the own user is "cannot access unrelated user".
/// dropbox: Main.dropBox, every tag disabled and no store: isTagEnabled false, addText dropped, getNextEntry refused for want of READ_DROPBOX_DATA (targetSdk past U).
/// domain_verification: Main.domainVerification, no verification agent: queryValidVerificationPackageNames and getOwnersForDomain fail the enforcer for an app (SecurityException); the user state of an unknown package is NameNotFoundException.
/// statusbar: Main.statusBar, no IStatusBar registered (AOSP mBar-null paths): collapsePanels needs STATUS_BAR (targetSdk past S), which the app lacks -> SecurityException; requestTileServiceListeningState for the own package returns, for package `android` (not the caller's, checkCallingUidPackage) SecurityException.
/// legacy_permission: Main.legacyPermission, an app asks about its own uid with its sandbox pid, and about uid 0: both SecurityException (the pid check sees the host pid). The allowed and denied answers are unit tests (legacy_permission.rs).
/// device_identifiers: Main.serial, Build.getSerial() of an app that holds no device-identifier access: TelephonyPermissions refuses it with SecurityException (the answer to a permitted caller is `ro.serialno`, else "unknown").
/// safety_center: Main.safetyCenter with no Safety Center resources APK (AOSP's disabled path): an app without the privileged permissions fails each call's permission check, after the SafetyEvent was read.
/// rollback: Main.rollback, an app without MANAGE_ROLLBACKS / TEST_MANAGE_ROLLBACKS: RollbackManagerServiceImpl.enforceManageRollbacks -> SecurityException for both lists (a holder's answers: system-scan row privapp).
/// credential: Main.credential on a device with no enabled provider: CredentialManagerService.isEnabledCredentialProviderService false; executeGetCredential reports TYPE_NO_CREDENTIAL.
/// thermalservice: Main.thermal on a device with no thermal HAL (ThermalManagerService.onActivityManagerReady leaves mHalReady false, mStatus THROTTLING_NONE): status 0; the status listener is
/// called once with 0 on register (postStatusListenerLocked); getThermalHeadroom NaN (HAL not ready); getThermalHeadroomThresholds IllegalStateException; registerThermalHeadroomListener false ->
/// PowerManager's RuntimeException; the status listener's remove finds it. Without the methods the status-listener add throws RuntimeException (WeChat's death).
/// grammatical_inflection: Main.grammatical, an app without READ_SYSTEM_GRAMMATICAL_GENDER or CHANGE_CONFIGURATION and no stored gender: Settings.System.getConfiguration (which asks the manager's peek; SystemServiceRegistry fetches it with getService,
/// so a missing service was gms's MinuteMaidActivity NullPointerException) and the peek answer GRAMMATICAL_GENDER_NOT_SPECIFIED (0), the app's set of 0 returns, getSystemGrammaticalGender and the system-wide set are SecurityException.
/// performance_hint: HintManagerService advertises -1 with no hint support and rejects session creation, which libandroid surfaces as a null Java session.
/// auth: Main.biometric, BiometricManager.canAuthenticate with no sensor and no credential: BIOMETRIC_ERROR_NO_HARDWARE (12) for biometric alone, BIOMETRIC_ERROR_NONE_ENROLLED (11) once DEVICE_CREDENTIAL is asked,
/// a SecurityException for an invalid authenticator set (BiometricService.canAuthenticate); a missing service was gms's SetupServices NullPointerException.
/// lock_settings: Main.recovery, RecoveryController.setServerParams / getRecoveryStatus and LockPatternUtils.getCredentialTypeForUser from an app without RECOVER_KEYSTORE or ACCESS_KEYGUARD_SECURE_STORAGE: SecurityException each
/// (a missing service was gms's KeySyncIntentOperation NullPointerException, "absent" here).
/// netactive: Main.netActive, ConnectivityManager.addDefaultNetworkActiveListener / isDefaultNetworkActive / removeDefaultNetworkActiveListener: the services typed-read the listener's binder, whose descriptor
/// the shipped Java jar renamed (jarjar, `android.net.connectivity.` prefix; atl-aidl's `--rust_jarjar_rules`), so a stub with the source descriptor answers BAD_TYPE and the call throws IllegalArgumentException (gms.persistent's crash loop);
/// a desktop has no radio idle state, so the default network is active (rule 3).
/// sync: Main.sync, ContentResolver.requestSync(account, authority, extras) and requestSync(SyncRequest): the services parse the SyncRequest (BAD_VALUE without its codec) and hand both to the SyncManager they lack ([`SYNC_HANDOVER`]).
/// appwidget: Main.appWidgets with no widget host (appwidget.rs): no provider listed or bound, ids handed to a host, another package's provider refused.
/// media_router: Main.mediaRouter, the legacy MediaRouter of a video player: one route (the built-in speaker), selected, then MediaRouter2's system route and session through a route callback; a missing service is a NullPointerException in the constructor.
/// wifi: Main.wifi, WifiManager as an app without location access reads it ([`wifi_want`]; `absent` in the switch-off run).
const SERVICE_LINES: [(&str, &str, Option<&str>); 55] = [
    (
        "media_router",
        "AtlTest: media_router: ",
        Some("routes=1 default=true types=3 r2 routes=1 selected=1 system=true type=2 volume=true"),
    ),
    (
        "media_session",
        "AtlTest: media_session: ",
        Some(
            "title=atl,state=2,queue=2 play,pause,play 2@1000 items=2 type=1 volume=true tag=atl others=SecurityException end=destroyed",
        ),
    ),
    (
        "appwidget",
        "AtlTest: appwidget: ",
        Some("ids=0 providers=0 other=SecurityException allocated=true bound=false"),
    ),
    (
        "auth",
        "AtlTest: biometric: ",
        Some("strong=12 credential=11 both=11 invalid=SecurityException"),
    ),
    (
        "lock_settings",
        "AtlTest: recovery: ",
        Some(
            "serverParams=SecurityException status=SecurityException credential=SecurityException",
        ),
    ),
    (
        "grammatical_inflection",
        "AtlTest: grammatical: ",
        Some(
            "config=0 peek=0 app=0 set=returned get=SecurityException setSystem=SecurityException",
        ),
    ),
    (
        "performance_hint",
        "AtlTest: performance_hint: ",
        Some("javaRate=-1 javaSession=null native=rate=-1 session=null"),
    ),
    (
        "restrictions",
        "AtlTest: restrictions: ",
        Some("um=0 rm=0 provider=false userRestrictions=0"),
    ),
    (
        "domain_verification",
        "AtlTest: domainverification: ",
        Some("query=SecurityException unknown=NameNotFoundException owners=SecurityException"),
    ),
    (
        "dropbox",
        "AtlTest: dropbox: ",
        Some("enabled=false add=returned next=SecurityException"),
    ),
    (
        "statusbar",
        "AtlTest: statusbar: ",
        Some("collapse=SecurityException own=returned other=SecurityException"),
    ),
    (
        "legacy_permission",
        "AtlTest: legacypermission: ",
        Some("guest-pid=SecurityException other-uid=SecurityException"),
    ),
    (
        "device_identifiers",
        "AtlTest: serial: ",
        Some("SecurityException"),
    ),
    (
        "safety_center",
        "AtlTest: safetycenter: ",
        Some("enabled=SecurityException set=SecurityException"),
    ),
    (
        "rollback",
        "AtlTest: rollback: ",
        Some("available=SecurityException committed=SecurityException"),
    ),
    (
        "notification",
        "AtlTest: channelgroups: ",
        Some(
            "name=ATL group channels=1 groups=1 unknown=IllegalArgumentException after=0 channel=gone vibration=[0, 100, 50, 200]",
        ),
    ),
    (
        "netdeath",
        "AtlTest: netdeath: ",
        Some("first=60 second=60"),
    ),
    (
        "crossprofileapps",
        "AtlTest: crossprofileapps: ",
        Some("targets=0 interact=false request=false start=SecurityException"),
    ),
    (
        "sharedlibs",
        "AtlTest: sharedlibs: ",
        Some("geofence=GeofenceProvider location=true obex=true runner=true"),
    ),
    (
        "bigquery",
        "AtlTest: bigquery: ",
        Some("n=6 chars=72000 component=1"),
    ),
    (
        "nullservices",
        "AtlTest: nullservices: ",
        Some(NULL_SERVICES),
    ),
    (
        "credential",
        "AtlTest: credential: ",
        Some("enabled=false get=android.credentials.GetCredentialException.TYPE_NO_CREDENTIAL"),
    ),
    ("content", "AtlTest: synckept: ", Some(SYNC_DEFAULTS)),
    (
        "content",
        "AtlTest: syncset: ",
        Some(
            "types=org.atl.fixture.account,false,false,false,false syncable=1 auto=true master=false unheard=0 pendingheard=0 active=false pending=false",
        ),
    ),
    (
        "account",
        "AtlTest: account: ",
        Some(
            "byType=0 all=0 types=2 add=true pw=true data=true visible=true after=2 tok=true mapped=true pv=true av=true tokdrop=true",
        ),
    ),
    (
        "authtypes",
        "AtlTest: authtypes: ",
        Some(
            "count=2 org.atl.fixture.account pkg=com.example.atltest label=true icon=true prefs=true customTokens=true \
             org.atl.fixture.tokens pkg=com.example.atltest label=true icon=true prefs=true customTokens=false",
        ),
    ),
    (
        "deviceidle",
        "AtlTest: deviceidle: ",
        Some("ignoring=false"),
    ),
    ("location", "AtlTest: location: ", Some("enabled=false")),
    (
        "thermalservice",
        "AtlTest: thermal: ",
        Some(
            "status=0 callback=0 headroom=NaN thresholds=IllegalStateException headroomListener=RuntimeException removed=ok",
        ),
    ),
    ("batterystats", "AtlTest: battery: ", None),
    ("netstats", "AtlTest: netstats: ", Some("uid=-1 total=-1")),
    (
        "audio",
        "AtlTest: audiodevices: ",
        Some("outputs=[2] inputs=0 a2dp=false"),
    ),
    (
        "package",
        "AtlTest: installer: ",
        Some("my=0 all=0 info=null"),
    ),
    (
        "package",
        "AtlTest: session: ",
        Some(
            "id>0=true pkg=com.example.atlstored label=Stored installer=com.example.atltest mine=true mode=1 size=123456 reason=4 source=2 action=2 originating=https://example.com/from referrer=https://example.com/ref active=false sealed=false my=1 all=1 abandoned info=null my=0 created=true finished=true:false",
        ),
    ),
    (
        "package",
        "AtlTest: receiver: ",
        Some("own=com.example.atltest.AtlReceiver exported=false missing=NameNotFoundException"),
    ),
    (
        "user",
        "AtlTest: user: ",
        Some("profile=false managed=false"),
    ),
    ("notification", "AtlTest: zen: ", Some("filter=1")),
    (
        "package",
        "AtlTest: queryservices: ",
        Some("own=1 com.example.atltest.AtlBound billing=0"),
    ),
    (
        "jobscheduler",
        "AtlTest: jobscheduler: ",
        Some(
            "enqueue=1 again=1 pending=true count=1 cancelled=true rejected=IllegalArgumentException",
        ),
    ),
    ("connectivity", "AtlTest: connectivity: ", None),
    ("wifi", "AtlTest: wifi: ", None),
    (
        "connectivity",
        "AtlTest: netactive: ",
        Some(
            "addDefaultNetworkActiveListener=ok isDefaultNetworkActive=true removeDefaultNetworkActiveListener=ok",
        ),
    ),
    (
        "content",
        "AtlTest: sync: ",
        Some("requestSync(account,authority,extras)=ok requestSync(SyncRequest)=ok"),
    ),
    (
        "permissionmgr",
        "AtlTest: permission: ",
        Some("network_state=0 camera=-1"),
    ),
    (
        "notification",
        "AtlTest: notification: ",
        Some(
            "importance=2 name=ATL test visibility=-1000 count=1 absent=null raised=2 notify=ok enabled={enabled} packageImportance={importance}",
        ),
    ),
    (
        "power",
        "AtlTest: power: ",
        Some("interactive=true powersave=false partial=true held=true released=true"),
    ),
    (
        "uimode",
        "AtlTest: uimode: ",
        Some("type=1 night=1 config=17"),
    ),
    (
        "shortcut",
        "AtlTest: shortcut: ",
        Some(
            "max=15 icon=dp96 limited=false pinSupported=false set=true add=true dynamic=a:0,b:1,c:2 pinned=0 removed=a:0,c:1 over=IllegalArgumentException other=SecurityException pin=false removeAll=0",
        ),
    ),
    (
        "locale",
        "AtlTest: locale: ",
        Some("app=[] system=config other=SecurityException unknown=IllegalArgumentException"),
    ),
    (
        "network_management",
        "AtlTest: netmgmt: ",
        Some("bandwidth=1 list=SecurityException own=ok"),
    ),
    (
        "time_zone_detector",
        "AtlTest: tzdetector: ",
        Some("manager=yes capabilities=SecurityException"),
    ),
    (
        "time_detector",
        "AtlTest: timedetector: ",
        Some("manager=yes capabilities=SecurityException"),
    ),
    (
        "trust",
        "AtlTest: keyguard: ",
        Some("manager=yes locked=false keyguardLocked=false secure=false keyguardSecure=false"),
    ),
    (
        "telephony.registry",
        "AtlTest: telephony: ",
        Some(
            "sim=0 voice=false deviceVoice=false sms=false modems=0/0/0 features=[] phone=0 operator=[] data=0 callback=registered calls=0",
        ),
    ),
    (
        "appops",
        "AtlTest: appops: ",
        Some("post={post} coarse=0 noted=0 noted-foreign=2 own=ok foreign=SecurityException"),
    ),
];
/// The fixture's package and its desktop id (atl-platform-types `app_id`: `atl.<package>`): the freedesktop `Notify` arguments name both.
const FIXTURE_PACKAGE: &str = "com.example.atltest";
const FIXTURE_APP_ID: &str = "atl.com.example.atltest";
/// The desktop calls of the notification rows, as the fake desktop service must receive them, local runs only (a remote run has no private bus):
/// Main.channels' id 8 posted ("ATL test" / "posted") -> `Notify` with replaces_id 0, answered id 1 (the fake's first); re-posted ("updated") -> `Notify` replacing 1.
/// Main.channels' id 10 reply post (RemoteInput action, BubbleMetadata; "ATL test" / "reply") -> `Notify` with replaces_id 0, answered id 2.
/// The `fgs` row's notice (AtlFgs, after its startForeground) -> `Notify` answered id 3. Then AtlFgs cancels id 8 -> `CloseNotification(1)`: the fake leaves the bus, so its id 9 post sends nothing.
/// Channel `atl.test` is IMPORTANCE_LOW (kept when raised: SERVICE_LINES): quiet, so urgency 0 and suppress-sound; `desktop-entry` the app id.
/// Not ongoing: no `resident`, expire_timeout -1 (the server's default).
/// The FGS notice is ongoing: AOSP fixNotification keeps FLAG_FOREGROUND_SERVICE (NotificationManagerService.java :8664-8681), a persistent notice: `resident` true, expire_timeout 0.
/// app_name: the package (no label reaches atld yet).
/// Without the grant (`--grant-notifications false`) none: NMS refuses each post before its record (:9144-9155), so the FGS notice is not shown either and the cancel finds nothing.
fn notify_calls(grant: bool) -> Vec<crate::session_bus::Call> {
    use crate::session_bus::Call;
    if !grant {
        return Vec::new();
    }
    let hints: std::collections::BTreeMap<String, String> = [
        ("desktop-entry", FIXTURE_APP_ID),
        ("suppress-sound", "true"),
        ("urgency", "0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let notify = |replaces_id, body: &str| Call::Notify {
        app_name: FIXTURE_PACKAGE.to_owned(),
        replaces_id,
        summary: "ATL test".to_owned(),
        body: body.to_owned(),
        hints: hints.clone(),
        expire_timeout: -1,
        id: 1,
    };
    let mut fgs_hints = hints.clone();
    fgs_hints.insert("resident".to_owned(), "true".to_owned());
    let fgs = Call::Notify {
        app_name: FIXTURE_PACKAGE.to_owned(),
        replaces_id: 0,
        summary: FGS_NOTICE_TITLE.to_owned(),
        body: FGS_NOTICE_BODY.to_owned(),
        hints: fgs_hints,
        expire_timeout: 0,
        id: 3,
    };
    let reply = Call::Notify {
        app_name: FIXTURE_PACKAGE.to_owned(),
        replaces_id: 0,
        summary: "ATL test".to_owned(),
        body: "reply".to_owned(),
        hints: hints.clone(),
        expire_timeout: -1,
        id: 2,
    };
    vec![
        notify(0, "posted"),
        notify(1, "updated"),
        reply,
        fgs,
        Call::Close(1),
    ]
}

/// The `fgs` row's notice: AtlFgs's title and text (AtlFgs.java onStartCommand). Unique among the package's notices, so the desktop record is its marker.
const FGS_NOTICE_TITLE: &str = "ATL fgs";
const FGS_NOTICE_BODY: &str = "fgs notice";

/// Whether the fake desktop service recorded the FGS notice, by its title and text (the marker).
fn is_fgs_notice(c: &crate::session_bus::Call) -> bool {
    matches!(
        c,
        crate::session_bus::Call::Notify { summary, body, .. }
            if summary.as_str() == FGS_NOTICE_TITLE && body.as_str() == FGS_NOTICE_BODY
    )
}
/// The services' counts of those posts (local runs): shown, updated in place, withdrawn by the app's cancel, and id 9 found no service (the app saw success).
/// Without the grant: each post refused for it instead.
fn notify_counts(grant: bool) -> &'static [&'static str] {
    if grant {
        &[
            "INotificationManager.notification.shown",
            "INotificationManager.notification.updated",
            "INotificationManager.notification.withdrawn reason=app",
            "INotificationManager.notification.not_shown reason=no-service",
        ]
    } else {
        &["INotificationManager.notification.not_shown reason=no-permission"]
    }
}
/// atld's tier lines of a local run: the fake service at start, none once it left; and the one log line for the package's unshown post.
/// Without the grant only the first: no post reaches atld, so it never finds the service gone.
fn notify_atld_lines(grant: bool) -> &'static [&'static str] {
    let all: &'static [&'static str] = &[
        "notification: tier fdo",
        "notification: tier none",
        "notification: not shown: no notification service (com.example.atltest)",
    ];
    if grant { all } else { &all[..1] }
}
/// [`SERVICE_CALLS`] keys only a granted run makes: a refused post has no record, so neither its count nor a cancel that finds it.
const GRANTED_ONLY_CALLS: [&str; 2] = [
    "INotificationManager.notification.posted",
    "INotificationManager.cancelNotificationWithTag (cancelled)",
];
/// Main.syncKept on a new root, AOSP's defaults: 0 without an adapter for the authority and account type (SyncManager.computeSyncable), -1 with one no one has set (AuthorityInfo.NOT_INITIALIZED), not automatic,
/// master on (config_syncstorageengine_masterSyncAutomatically).
const SYNC_DEFAULTS: &str = "none=0,0 syncable=-1 auto=false master=true";
/// The same line in the restart runs: run C reads what the first run set (Main.syncSet) and then removes the account; run D reads the account's records gone (removeStaleAccounts) and the user's master switch kept.
const SYNC_KEPT_LINE: &str = "AtlTest: synckept: none=0,0 syncable=1 auto=true master=false";
/// Main.syncSet in run C, right after accounts() removed the account: its records are gone in the same services process, before any reload checks them.
const SYNC_REMOVED_LINE: &str = "AtlTest: syncset: removed syncable=-1 auto=false";
const SYNC_DROPPED_LINE: &str = "AtlTest: synckept: none=0,0 syncable=-1 auto=false master=false";
/// The sync requests one app run hands over: Main.sync's two, then setIsSyncable(1) and setSyncAutomatically(true) of Main.syncSet (the master switch goes off: none).
const SYNC_REQUESTS: u64 = 4;
/// The `unimplemented` counter of ContentService's hand-over of a validated sync request to the SyncManager (content.rs): a count of at least [`SYNC_REQUESTS`] shows all reached it
/// (an undecodable SyncRequest counts BAD_VALUE and a method the service lacks counts UNKNOWN_TRANSACTION, and both read back as no error).
const SYNC_HANDOVER: &str = "IContentService.scheduleSync (no SyncManager)";
/// Calls a [`SERVICE_LINES`] row makes that the app cannot see refused (a method a service lacks reads back as no error and zeros), so the services' own `answered` count must show each:
/// (service, counter key). notification: Main.channels' NotificationManager.cancel of a never-posted id, then notify of id 8 (recorded) and its cancel, which finds the record.
/// appops: Main.appOps' first noted COARSE_LOCATION (runtime permission -> notes collected) reports its stack trace, AppOpsManager's sConfig starting expired.
/// user: Main.userProfile's isProfile; a missing method reads back as null = "not a profile" too, so only this count tells them apart (and UserManager then caches the answer instead of asking again).
/// notification (zen): a missing getZenMode reads back as 0 = ZEN_MODE_OFF too; only the count tells them apart.
/// locale: Main.locales' own getApplicationLocales: the empty list is also what a reply without a LocaleList would make of an app that sets none, so the count shows the service answered.
/// netstats: a missing getUidStats / getTotalStats reads back as null stats = UNSUPPORTED -1 too; only the count tells them apart.
/// account / deviceidle: a missing getAccountsAsUser / isPowerSaveWhitelistApp reads back as an empty array / false too; only the count tells them apart.
/// appwidget: a missing getAppWidgetIds / bindAppWidgetId reads back as an empty array / false too; only the count tells them apart.
/// performance_hint: libandroid surfaces any Binder failure as a null legacy session. Confirm HintManagerService deliberately refused creation.
const SERVICE_CALLS: [(&str, &str); 21] = [
    (
        "appwidget",
        "IAppWidgetService.getAppWidgetIds (nothing bound)",
    ),
    (
        "appwidget",
        "IAppWidgetService.bindAppWidgetId (no provider: false)",
    ),
    (
        "performance_hint",
        "IHintManager.createHintSessionWithConfig (no ADPF)",
    ),
    ("account", "IAccountManager.getAccountsAsUser"),
    ("account", "IAccountManager.getAuthenticatorTypes (cached)"),
    (
        "deviceidle",
        "IDeviceIdleController.isPowerSaveWhitelistApp",
    ),
    (
        "netstats",
        "INetworkStatsService.getUidStats (null: no per-app accounting)",
    ),
    (
        "netstats",
        "INetworkStatsService.getTotalStats (null: host-wide counters withheld)",
    ),
    ("user", "IUserManager.getProfileType"),
    (
        "locale",
        "ILocaleManager.getApplicationLocales (no override: empty)",
    ),
    ("notification", "INotificationManager.getZenMode"),
    (
        "telephony.registry",
        "ITelephonyRegistry.listenWithEventList (no modem: never notified)",
    ),
    (
        "telephony.registry",
        "ITelephonyRegistry.listenWithEventList (unregistered)",
    ),
    (
        "notification",
        "INotificationManager.cancelNotificationWithTag (nothing posted)",
    ),
    ("notification", "INotificationManager.notification.posted"),
    (
        "notification",
        "INotificationManager.cancelNotificationWithTag (cancelled)",
    ),
    (
        "appops",
        "IAppOpsService.reportRuntimeAppOpAccessMessageAndGetConfig (not sampled)",
    ),
    (
        "trust",
        "ITrustManager.isDeviceLocked (no credential: false)",
    ),
    (
        "trust",
        "ITrustManager.isDeviceSecure (no credential: false)",
    ),
    (
        "window",
        "IWindowManager.isKeyguardLocked (no keyguard: false)",
    ),
    (
        "window",
        "IWindowManager.isKeyguardSecure (no credential: false)",
    ),
];
/// Main.pendingIntent's line: PendingIntent's creator getters for this package's own immutable broadcast, then isImmutable of a FLAG_MUTABLE one (ActivityManagerService.getInfoForIntentSender reports the record's
/// key package, its creator uid, FLAG_IMMUTABLE and INTENT_SENDER_BROADCAST). A service without the method gives the app a null PendingIntentInfo, and the line reads `threw ...NullPointerException...`.
const PENDING_INTENT: (&str, &str) = (
    "AtlTest: pendingintent: ",
    "package=com.example.atltest self=true immutable=true broadcast=true mutable=true",
);
/// Main.onCreate's native rows of ApplicationInfo.sharedLibraryInfos (LN6a-2, Main.nativeLibs): `<name> native=<isNative> type=<getType()>` each, `; `-joined, `none` without one.
const NATIVE_LIBS: &str = "AtlTest: native-libs: ";
/// The run's test-only public native list (LN6a-2): SystemConfig reads `system/etc/public.libraries-*.txt` (system_config.rs PUBLIC_NATIVE_DIRS; SystemConfig.java:2115-2116), so its soname is public in this run's registry.
const EXT_LIST_FILE: &str = "public.libraries-atltest.txt";
/// The list's one soname. The fixture also declares `libatlabsent.atltest.so` (optional), which no list gives: SharedLibrariesImpl.java:1040-1042 skips an absent optional native library.
const EXT_LIST_TEXT: &str = "libatlext.atltest.so\n";
/// Main.features' line (platform-fidelity row 4): `landscape=<b> touchscreen=<b> aep=<b> gl-aep=<b> listed=<b> gles=<hex> config=<hex> wifi=<b> cameras=<n> input=<..> req=<..>` ([`features_why`]).
const FEATURES: &str = "AtlTest: features: ";
/// Main.priority's line: `start=<n> lowest=<r>/<nice> background=<r>/<nice> restore=<r>/<nice> foreground=<r>/<nice>`, r = `ok` or the throwable's simple name ([`priority_why`]).
const PRIORITY: &str = "AtlTest: priority: ";
/// Main.signatures' line: the fixture's signer as GET_SIGNATURES and GET_SIGNING_CERTIFICATES return it and checkSignatures against itself ([`signatures_want`]).
const SIGNATURES: &str = "AtlTest: signatures: ";
/// Main.processes' line: getRunningAppProcesses shows the fixture its one process (AOSP: a caller sees its own uid's processes only), with the fixture's Process.myPid / myUid, its processName and
/// package, and IMPORTANCE_FOREGROUND (100: ATL answers every app process as PROCESS_STATE_TOP). `null` = the list AOSP gives a caller with no attached process.
const PROCESSES: &str = "AtlTest: processes: ";
const PROCESSES_WANT: &str = "count=1 own=1 uid=true name=true pkg=true importance=100";
/// Main.sysAnswers' line: small system-service answers, one field each.
/// - `checksums=0`: requestChecksums reaches the listener with an empty list, ApkChecksums' answer when no APK file can be read (getAvailableApkChecksums / calculateChecksumIfRequested skip on
///   IOException). A device would list the required SHA256; the services cannot read app files yet (counted divergence). Before: the List argument was refused -> IllegalArgumentException.
const SYSANSWERS: &str = "AtlTest: sysanswers: ";
/// - `volume=15 max=15 ringer=2 mode=0`: STREAM_MUSIC of an app whose audio output registered as an absolute-volume device (registerDeviceVolumeDispatcherForAbsoluteVolume, done at the app's
///   AudioFlinger serve, before any app code): AudioService sets the group to the device's index (AS:8240-8250), which starts at the host's new-stream default, WirePlumber
///   `node.stream.default-playback-volume` 1.0 -> round(max * cbrt(1.0)) = max = AudioService.MAX_STREAM_VOLUME[3] = 15 (the output opens lazily: no restored value is seen yet).
///   AOSP's DEFAULT_STREAM_VOLUME[3] = 5 is what a uid that never registers reads. RINGER_MODE_NORMAL (2), MODE_NORMAL (0). Before: all four 0 (UNKNOWN_TRANSACTION's empty reply).
/// - `installer=null source=null/null`: an install with no installer of record (the `adb install` case, ComputerEngine.getInstallerPackageName / getInstallSourceInfo): no installer, and an
///   InstallSourceInfo whose installing and initiating packages are null. Before: the same null installer, but a null InstallSourceInfo (`nosource`), which AOSP gives only for an unknown package.
/// - `errors=null`: getProcessesInErrorState with no crashing or ANR process (AMS returns its lazily created list, still null). The unanswered call read the same; the run's diag counters tell them apart.
/// - `memthreshold=226492416 memsized=true`: ProcessList.getMemoryInfo on any host of >= 700 MB (updateOomLevels scale 1): threshold = getMemLevel(HOME_APP_ADJ 600) = the 64-bit-raised
///   mOomMinFreeHigh[4], 147456 * 3 / 2 = 221184 KB = 226492416 bytes; total > 0, avail <= total, advertised (roundStorageSize) >= total. Before: the out param untouched, threshold 0, sized false.
/// - `insets=0,0,0,0`: the desktop display has no system bars or cutout. The unanswered call left an empty InsetsState, the same zeros; the diag counters tell them apart.
/// - `ownMemory=true`: ProcessList.java:4180 fills caller identity and top-process importance, leaving name and package list at their defaults.
/// - `ownRunning=true ownApp=true`: RunningTasks.java:58,141 and RecentTasks.java:928 include the caller's current task and respect the running-task limit.
/// - `props=1:v1:null actprops=1:7:com.example.atltest.Main`: the fixture manifest's `<property atl.test.prop>` on its application (string, no class) and on Main (integer), each found once by
///   PackageProperty.queryProperty (PackageProperty.java:77-113). Before: `props=0 actprops=0` (UNKNOWN_TRANSACTION -> null slice -> ApplicationPackageManager's empty list).
/// - `upgrading=false`: a fresh data root has no stored fingerprint, PMS's first boot, so mIsUpgrade is false (PackageManagerService.java:2242). The unanswered call read the same; the counters tell them apart.
const SYSANSWERS_WANT: &str = "checksums=0 volume=15 max=15 ringer=2 mode=0 installer=null source=null/null errors=null memthreshold=226492416 memsized=true insets=0,0,0,0 ownMemory=true ownRunning=true ownApp=true props=1:v1:null actprops=1:7:com.example.atltest.Main upgrading=false";
/// Main.settings' line, answered by AOSP SettingsProvider in its own process (`id=<s> again=<b> screen_off=<s> auto_time=<s> rotation=<s>`, [`settings_why`]).
const SETTINGS: &str = "AtlTest: settings: ";
/// The line after `id=`: the defaults DatabaseHelper loads from SettingsProvider's res/values/defaults.xml -- def_screen_off_timeout 60000, def_auto_time true (loadBooleanSetting writes "1"),
/// def_accelerometer_rotation false ("0") -- and a second ANDROID_ID read equal to the first.
const SETTINGS_WANT_REST: &str = "again=true screen_off=60000 auto_time=1 rotation=0";

/// Why the settings line fails: ANDROID_ID must be the SSAID's form, 16 lowercase hex digits (SettingsProvider.generateSsaidLocked: HMAC-SHA256 of the signer, first 8 bytes as hex), and the rest
/// must equal [`SETTINGS_WANT_REST`]. Without the provider (`--settings-provider-break`) every read is null.
fn settings_why(line: Option<&str>) -> Option<String> {
    let ok = line.and_then(|l| l.strip_prefix("id=")).is_some_and(|r| {
        r.split_once(' ').is_some_and(|(id, rest)| {
            id.len() == 16
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && rest == SETTINGS_WANT_REST
        })
    });
    (!ok).then(|| format!("settings: want \"id=<16 hex> {SETTINGS_WANT_REST}\", got {line:?}"))
}
/// Main.webView's line: WebSettings.getDefaultUserAgent with FEATURE_WEBVIEW declared (atld, when the web engine module loads).
/// Without the provider placed, AOSP: `webviewupdate`'s waitForAndGetProvider answers LIBLOAD_FAILED_LISTING_WEBVIEW_PACKAGES -> WebViewFactory.getWebViewContextAndSetProvider throws
/// MissingWebViewPackageException, getProviderClass wraps it in AndroidRuntimeException, getProvider's catch (Exception) wraps that once more. Without the feature: UnsupportedOperationException
/// alone (getProvider :345); without the service: asInterface(null)'s NullPointerException, wrapped once by getProvider (measured).
/// With the provider placed and shown to apps (system + forceQueryable, Packages::visible): getProvider loads the provider APK's class loader, WebViewChromiumFactoryProviderForT.create, then
/// getStatics -> getDefaultUserAgent in libatl_webview.so (webview plan W1). Pass ([`webview_ua_why`]): `cts=true` (CTS's pattern, run in the app) and `ua=` equal to [`webview_ua_want`].
const WEBVIEW_UA: &str = "AtlTest: webview-ua: ";
/// libatl_webview.so's record of the engine's own default UA (atl-webview `default_user_agent`), what [`webview_ua_want`] takes the engine tokens from.
const WEBVIEW_ENGINE_UA: &str = "webview: engine user agent: ";

/// The expected UA, assembled here from webview plan S5 (CDD 3.4.1 format), independently of atl-webview `ua`: the device fields the app logged (its android.os.Build), the engine's
/// `AppleWebKit/` and `Safari/` versions cut to `<major>.<minor>`, `Version/4.0`, the engine's Chrome quirk token `Chrome/300.0.0.0` (WebKit UserAgentQuirks.cpp), no ` Mobile` (desktop).
fn webview_ua_want(engine: &str, release: &str, model: &str, id: &str) -> Option<String> {
    let token = |name: &str| -> Option<String> {
        let v = engine.split(' ').find_map(|t| t.strip_prefix(name))?;
        let mut parts = v.splitn(3, '.');
        Some(format!("{name}{}.{}", parts.next()?, parts.next()?))
    };
    Some(format!(
        "Mozilla/5.0 (Linux; Android {release}; {model} Build/{id}; wv) {} (KHTML, like Gecko) Version/4.0 Chrome/300.0.0.0 {}",
        token("AppleWebKit/")?,
        token("Safari/")?
    ))
}

/// Why the webview-ua line fails, None when it passes: `line` = the line after [`WEBVIEW_UA`], `engine` = the engine record's UA.
fn webview_ua_why(line: Option<&str>, engine: Option<&str>) -> Option<String> {
    let Some(line) = line else {
        return Some("no webview-ua line".into());
    };
    let parsed = (|| {
        let rest = line.strip_prefix("cts=")?;
        let (cts, rest) = rest.split_once(" release=")?;
        let (fields, ua) = rest.split_once(" ua=")?;
        let mut f = fields.split('|');
        let release = f.next()?;
        let model = f.next()?.strip_prefix("model=")?;
        let id = f.next()?.strip_prefix("id=")?;
        Some((cts, release, model, id, ua))
    })();
    let Some((cts, release, model, id, ua)) = parsed else {
        return Some(format!("webview-ua: {line:?}"));
    };
    if cts != "true" {
        return Some(format!("webview-ua: CTS pattern does not match {ua:?}"));
    }
    let Some(engine) = engine else {
        return Some("webview-ua: no engine user agent record".into());
    };
    match webview_ua_want(engine, release, model, id) {
        Some(want) if want == ua => None,
        want => Some(format!("webview-ua: want {want:?}, got {ua:?}")),
    }
}
/// Main.webViewPackage's line: WebView.getCurrentWebViewPackage (webviewupdate's getCurrentWebViewPackage, WebView.java:3128-3140) with the provider placed: the scanned
/// `com.android.webview` with FLAG_SYSTEM (WebViewUpdateServiceImpl2.providerHasValidSignature accepts a system app). `null` = no valid provider.
const WEBVIEW_PACKAGE: Line = Line {
    row: "webview-package",
    prefix: "AtlTest: webview-package: ",
    want: Want::Exact("name=com.android.webview system=true"),
    timing: Timing::Create,
};
/// Main.webViewPage's line (webview plan W2 gate): an unattached WebView loads Main.WEBVIEW_PAGE through loadData, then runs Main.WEBVIEW_SCRIPT at the first onPageFinished.
/// `events`: the WebViewClient order -- onPageStarted, then onPageFinished once. `titles`: onReceivedTitle once with the page's `<title>`, in no fixed order with onPageFinished (AOSP fixes none:
/// CTS WebChromeClientTest.testOnReceivedTitle polls for the title after the load completes; WebKit notifies it after LOAD_FINISHED for this data: page, W2 run w2-app5x). `js`: evaluateJavascript's JSON of the script's array (JSON.stringify form):
/// `typeof atl.add` "function" (annotated, exposed), `atl.add(2, 3)` 5 and `atl.echo('hi')` "hi!" (the bridge round trip: Bridge.add / Bridge.echo), `typeof atl.hidden` "undefined"
/// (no @JavascriptInterface: not callable, WebView.addJavascriptInterface doc for API >= 17), `document.title` "atl" (the page's title).
const WEBVIEW_PAGE: Line = Line {
    row: "webview-page",
    prefix: "AtlTest: webview-page: ",
    want: Want::Exact(
        r#"events=started,finished, titles=atl, js=["function",5,"hi!","undefined","atl"]"#,
    ),
    timing: Timing::Async,
};
/// Main.webViewSettings's line (webview plan S4.1, W4a): a WebView reads back what it sets, a flag and an int and a text the engine applies (font-size 20, serif "atl-serif", text-zoom 150) and
/// the stored ones; the rest are AOSP's defaults (WebSettings.java:333, :934, :902, :640 MEDIUM, :797 NARROW_COLUMNS), the table in atl-webview settings.rs.
const WEBVIEW_SETTINGS: Line = Line {
    row: "webview-settings",
    prefix: "AtlTest: webview-settings: ",
    want: Want::Exact(
        "js=true font-size=20 serif=atl-serif text-zoom=150 min-font=8 zoom=MEDIUM layout=NARROW_COLUMNS support-zoom=true",
    ),
    timing: Timing::Create,
};
/// Main.webViewCreateWindow's line (webview plan A34 slice 4): the popup cases on a HandlerThread's opener, one verdict after all of them. Judged by [`once_why`]: exactly one `ok`;
/// a missing, duplicate or `fail ...` line fails and names its case.
const WEBVIEW_CREATE_WINDOW: Line = Line {
    row: "webview-create-window",
    prefix: "AtlTest: webview-create-window: ",
    want: Want::Once("ok"),
    timing: Timing::Async,
};
/// Main.webViewCookies's line (webview plan D5, W4b): CookieManager.setCookie from a thread without a Looper is readable at once on that thread (the copy), `a=1` being the cookie it set and
/// hasCookies true; the ValueCallback reports success on the main Looper (CookieManager.java javadoc: the caller's Looper, the main one for a caller without).
const WEBVIEW_COOKIE_SET: Line = Line {
    row: "webview-cookie-set",
    prefix: "AtlTest: webview-cookie-set: ",
    want: Want::Exact("get=a=1 has=true cb=true main=true"),
    timing: Timing::Async,
};
/// Main.webViewCookieWeb's line: a page's document.cookie set reaches CookieManager.getCookie (`visible=true`) within the poll's 5 s; `window-us=` is the measured D5 window, recorded; a poll that ran out is a measured late wait ([`cookie_web_late`]).
const WEBVIEW_COOKIE_WEB: Line = Line {
    row: "webview-cookie-web",
    prefix: "AtlTest: webview-cookie-web: ",
    want: Want::Prefix("visible=true "),
    timing: Timing::Async,
};
/// Main.webViewCookieWeb's poll window: `System.nanoTime() - t0 < 5000000000L`, in us as the line's `window-us=`.
const COOKIE_POLL_US: u64 = 5_000_000;
const COOKIE_WEB_WAIT: &str = "app-webview-cookie-web";

/// The webview-cookie-web line's poll: (visible, window-us, t0 ns on CLOCK_MONOTONIC when logged).
fn cookie_web_poll(got: &str) -> Option<(bool, u64, Option<i64>)> {
    let field = |key: &str| got.split_whitespace().find_map(|w| w.strip_prefix(key));
    let visible = field("visible=")?.parse().ok()?;
    let us = field("window-us=")?.parse().ok()?;
    Some((visible, us, field("t0=").and_then(|t| t.parse().ok())))
}

/// A cookie poll that ran out its window unseen: Late on its measured span t0..t0 + window (no t0: no span, judged). Unseen under the window (the poll was interrupted) is no
/// measured wait: None, the row stays Wrong.
fn cookie_web_late(got: &str) -> Option<Measured> {
    let (visible, us, t0) = cookie_web_poll(got)?;
    (!visible && us >= COOKIE_POLL_US).then(|| Measured {
        wait: COOKIE_WEB_WAIT,
        why: format!("webview-cookie-web: poll ran out after {us} us unseen"),
        bound: Duration::from_micros(COOKIE_POLL_US),
        span: t0.and_then(|t0| {
            let to = t0.checked_add(i64::try_from(us).ok()?.checked_mul(1_000)?)?;
            Some(Stamps::Mono(t0, to))
        }),
    })
}
/// Main.webViewDownload's line: a response of a type the engine does not render goes to DownloadListener (its MIME type) with the view's user agent.
const WEBVIEW_DOWNLOAD: Line = Line {
    row: "webview-download",
    prefix: "AtlTest: webview-download: ",
    want: Want::Exact("mime=application/x-atl-test ua=true"),
    timing: Timing::Async,
};
/// Main.webViewNavigation's lines (WebViewClient.java shouldOverrideUrlLoading javadoc, :33-92): a page's script (no gesture, after the load) navigates; the app's own loadDataWithBaseURL is not asked
/// ("not called for navigations which the app initiated with loadUrl()"), so `calls=1`; the request is the main frame's GET, no redirect, no gesture. Each row then reads the page and destroys the view.
/// override: the client returns true -> the load is aborted: no onPageStarted for it (`started=https,` = the first page only), no error, the page is still the first one (`<row> https:`).
const WEBVIEW_OVERRIDE: Line = Line {
    row: "webview-override",
    prefix: "AtlTest: webview-override: ",
    want: Want::Exact(
        r#"calls=1 request=atl-test://done?x=1 main=true redirect=false gesture=false method=GET started=https, error=none page="webview-override https:" destroyed=true"#,
    ),
    timing: Timing::Async,
};
/// scheme: the client returns false for a scheme no loader takes -> onReceivedError(ERROR_UNSUPPORTED_SCHEME -10, WebViewClient.java:278) for the main-frame request; nothing loads (no onPageStarted:
/// the engine never starts it), the first page stays (not blank).
const WEBVIEW_SCHEME: Line = Line {
    row: "webview-scheme",
    prefix: "AtlTest: webview-scheme: ",
    want: Want::Exact(
        r#"calls=1 request=atl-test://fail main=true redirect=false gesture=false method=GET started=https, error=-10 atl-test://fail main=true page="webview-scheme https:" destroyed=true"#,
    ),
    timing: Timing::Async,
};
/// http: the client returns false for an http URL -> it loads as usual (onPageStarted for it). What follows the refused connection is printed, not judged: the engine's error page (WebKit loads one
/// for the failing URL: a second `http` start), the error code and the page. The app reads at the load's onPageFinished, not after a fixed delay: the start of this cross-site load waits for a new
/// web process (0.3 s to over 1 s on a loaded host), and a read before it judged a load that had not begun. A dropped start still fails (`started=https,`), a load that never ends leaves no line.
const WEBVIEW_HTTP: Line = Line {
    row: "webview-http",
    prefix: "AtlTest: webview-http: ",
    want: Want::Prefix(
        "calls=1 request=http://127.0.0.1:49151/next main=true redirect=false gesture=false method=GET started=https,http,",
    ),
    timing: Timing::Async,
};
/// Main.webViewFrames' line (Chromium AwContentRendererClient::HandleNavigation): in subframes only the custom scheme is asked, not http(s) or about:. `main=` is printed, not judged: WebKitGTK
/// names the frame from 2.56 (false there), below it the request says main.
const WEBVIEW_FRAMES: Line = Line {
    row: "webview-frames",
    prefix: "AtlTest: webview-frames: ",
    want: Want::Prefix("asked=[atl-test://frame] main="),
    timing: Timing::Async,
};
/// Main.webViewThreads' line (display-thread S2, WTC S5 row 1): every client callback of a main-Looper WebView runs on the WebView's Looper (`wv`: WebView.checkThread's thread; CTS
/// WebViewSyncLoader.pumpMessages waits for load callbacks by looping that Looper; evaluateJavascript's callback "on the UI thread", WebView.java:878); the @JavascriptInterface method runs on a
/// background thread (WebView.java:1915), named `JavaBridge` as in Chromium's provider (the name: Chromium, not AOSP; the AOSP part is "not the WebView's Looper", no `:wv` suffix).
const WEBVIEW_THREADS: Line = Line {
    row: "webview-threads",
    prefix: "AtlTest: webview-threads: ",
    want: Want::Exact(
        "override=wv started=wv finished=wv title=wv progress=wv eval=wv download=wv bridge=JavaBridge",
    ),
    timing: Timing::Async,
};
/// Main.webViewReenter's line (display-thread S2, WTC R3 / S5 row 2): getters inside client callbacks agree with the events delivered so far, and loadUrl from onPageFinished loads (Main.webViewReenter's
/// doc derives each value from AOSP's contract).
const WEBVIEW_REENTER: Line = Line {
    row: "webview-reenter",
    prefix: "AtlTest: webview-reenter: ",
    want: Want::Exact(
        "p1-url=true after-load=true p2-url=true back=true forward=false override-url=true title-match=true",
    ),
    timing: Timing::Async,
};
/// Main.webViewSlowCallback's line (WTC S5 row 5): a shouldOverrideUrlLoading that sleeps 2 s and answers "load" -- the load starts after the answer (`waited=true`), the http navigation runs
/// (`started=https,http,`). The rest (the engine's error page) is printed, not judged, as webview-http.
const WEBVIEW_SLOW_CALLBACK: Line = Line {
    row: "webview-slow-callback",
    prefix: "AtlTest: webview-slow-callback: ",
    want: Want::Prefix("calls=1 waited=true started=https,http,"),
    timing: Timing::Async,
};
/// Main.webViewLooperThread's line (display-thread S2, WTC S5 row 6): a WebView made on a HandlerThread has that thread's Looper as getWebViewLooper() (`looper=ht`, WebView.java mWebViewThread) and
/// every client callback runs on it (`wv`), as webview-threads' main-Looper view.
const WEBVIEW_LOOPER_THREAD: Line = Line {
    row: "webview-looper-thread",
    prefix: "AtlTest: webview-looper-thread: ",
    want: Want::Exact("looper=ht override=wv started=wv finished=wv title=wv progress=wv eval=wv"),
    timing: Timing::Async,
};
/// Main.webViewBridgeViews' line: two WebViews on one URL, one with atlA, one with atlB; each view's top document and iframe see only its own object (WebView.java:1879 "injected into all
/// frames of the web page, including all the iframes"; :1888 "will not appear in JavaScript until the page is next (re)loaded"), on the first load, a reload and a navigation. Each frame
/// reports through its own view's object, so a frame without it leaves no hit and the line never comes. The backend builds every view on one script controller, so a source installed per
/// interface would show `AB` in both views.
const WEBVIEW_BRIDGE_VIEWS: Line = Line {
    row: "webview-bridge-views",
    prefix: "AtlTest: webview-bridge-views: ",
    want: Want::Exact(
        "a=load-top:A,load-frame:A,reload-top:A,reload-frame:A,nav-top:A,nav-frame:A b=load-top:B,load-frame:B,reload-top:B,reload-frame:B,nav-top:B,nav-frame:B",
    ),
    timing: Timing::Async,
};
/// Main.webViewBridgeLatency's line: 11 timed loads of one page in a WebView with an interface (median and samples, microseconds). Measured, not judged: only the load count is.
const WEBVIEW_BRIDGE_LATENCY: Line = Line {
    row: "webview-bridge-latency",
    prefix: "AtlTest: webview-bridge-latency: ",
    want: Want::Prefix("loads=11 "),
    timing: Timing::Async,
};
/// Main.webViewScale's line: setInitialScale(200) -> 200 % = 2 device pixels per CSS pixel whatever the screen density (WebView.java:1184-1188), the page's devicePixelRatio.
const WEBVIEW_SCALE: Line = Line {
    row: "webview-scale",
    prefix: "AtlTest: webview-scale: ",
    want: Want::Exact("dpr=2"),
    timing: Timing::Async,
};
/// Main.webViewClassLoader's line: WebView.getWebViewClassLoader is the loader of the provider's factory class (WebView.java:2428, WebViewFactoryProvider.java:262); it has no Chromium
/// support-library glue, so androidx.webkit reports its extra features unsupported.
const WEBVIEW_CLASSLOADER: Line = Line {
    row: "webview-classloader",
    prefix: "AtlTest: webview-classloader: ",
    want: Want::Exact("provider=true glue=false"),
    timing: Timing::Create,
};
/// Main.noSourceStarts' rows (after the permission callback): starts with no source activity, the call shape of Temple Run's rewarded ad. AOSP: a null resultTo, or one naming no record, leaves
/// sourceRecord and resultRecord null (ActivityStarter.executeRequest, ActivityStarter.java:1104-1120; no error), NEW_TASK is forced (computeLaunchingTaskFlags :2885-2891), findTask finds the
/// fixture's Task (the package affinity) and the standard NoSourceChild is added on top (complyActivityFlags :2595-2602, recycleTask :2398-2402: START_SUCCESS). So NoSourceChild is created,
/// and with no result record getCallingActivity is null even for the raw call's request code 5.
const START_APP_CONTEXT: Line = Line {
    row: "start-app-context",
    prefix: "AtlTest: start-app-context: ",
    want: Want::Exact("started calling=null"),
    timing: Timing::Async,
};
const START_STALE_RESULT_TO: Line = Line {
    row: "start-stale-result-to",
    prefix: "AtlTest: start-stale-result-to: ",
    want: Want::Exact("started calling=null"),
    timing: Timing::Async,
};
/// Flags.java's launch-flag scenarios (after the no-source starts): Main starts A1; each instance's events in its own order (c create, r onResume, n onNewIntent, s<req>:<code>:<from> result,
/// x the start threw, d onDestroy). The last start begins the unwind, so the instance that ends on top resumes once more and finishes, and so on down to Main. Expected values from AOSP:
/// clear-top: [A1 B1] + CLEAR_TOP A -> B1 finishes (Task.finishActivityAbove), the standard A1 finishes too without SINGLE_TOP (Task.clearTopActivities :1731-1736) and A2 is new
/// (complyActivityFlags :2533-2537); A1 stopped under B1 never resumes again. clear-top-single-top: A1 is kept and gets onNewIntent before its resume (deliverNewIntent :2532; onResume follows
/// onNewIntent, Activity.onNewIntent docs). single-top: the top A1 gets the intent (deliverToCurrentTopIfNeeded :2441-2483). no-history: B1 (NO_HISTORY) is finished where it would stop
/// (ActivityRecord.stopIfPossible :6324), which runs only after C1's idle (ActivityTaskSupervisor.activityIdleInternal -> processStoppingAndFinishingActivities), so Flags.java
/// holds C1's unwind until B1 is destroyed; C1's finish then resumes A1. reorder-to-front: A1 moves above B1 with onNewIntent (complyActivityFlags :2553-2570, Task.moveActivityToFront), B1 resumes
/// after A1 finishes. forward-result: B1's FORWARD_RESULT start moves A1's request 3 to C1 (executeRequest :1123-1136), so getCallingActivity of C1 is A and A1 gets C1's RESULT_OK (-1), not B1's; B1 itself was started for A1's result, so its getCallingActivity is A too.
/// refused-new-document (control, unchanged by the flags work): NEW_DOCUMENT needs a new Task, which ATL does not model: the start throws (START_CANCELED -96).
/// The see-through rows also log t onStop and S onRestart. see-through: T1's theme does not occlude (ActivityRecord.java:1901-1904), so A1 below it stays visible (EnsureActivitiesVisibleHelper.java:140-217)
/// and is never stopped. see-through-covered: the opaque B1 on top stops both; B1's finish shows both again, A1 by a start without resume (ActivityRecord.makeActiveIfNeeded :6049-6060).
/// convert: B1.setTranslucent(true) restarts the stopped A1 below it, setTranslucent(false) stops it again (ActivityRecord.setOccludesParent :3034-3053).
const FLAG_LINES: [Line; 10] = [
    flag_line(
        "flags-clear-top",
        "AtlTest: flags-clear-top: ",
        "A1[c,r,d] B1[c,r,d] A2[c,r,d]",
    ),
    flag_line(
        "flags-clear-top-single-top",
        "AtlTest: flags-clear-top-single-top: ",
        "A1[c,r,n,r,d] B1[c,r,d]",
    ),
    flag_line(
        "flags-single-top",
        "AtlTest: flags-single-top: ",
        "A1[c,r,n,r,d]",
    ),
    flag_line(
        "flags-no-history",
        "AtlTest: flags-no-history: ",
        "A1[c,r,r,d] B1[c,r,d] C1[c,r,d]",
    ),
    flag_line(
        "flags-reorder-to-front",
        "AtlTest: flags-reorder-to-front: ",
        "A1[c,r,n,r,d] B1[c,r,r,d]",
    ),
    flag_line(
        "flags-forward-result",
        "AtlTest: flags-forward-result: ",
        "A1[c,r,s3:-1:C1,r,d] B1[c<A,r,d] C1[c<A,r,d]",
    ),
    flag_line(
        "flags-refused-new-document",
        "AtlTest: flags-refused-new-document: ",
        "A1[c,r,x,d]",
    ),
    flag_line(
        "flags-see-through",
        "AtlTest: flags-see-through: ",
        "A1[c,r,r,t,d] T1[c,r,t,d]",
    ),
    flag_line(
        "flags-see-through-covered",
        "AtlTest: flags-see-through-covered: ",
        "A1[c,r,t,S,r,t,d] T1[c,r,t,S,r,t,d] B1[c,r,t,d]",
    ),
    flag_line(
        "flags-convert",
        "AtlTest: flags-convert: ",
        "A1[c,r,t,S,t,S,r,t,d] B1[c,r,t,d]",
    ),
];

/// S1 expectations from AOSP ActivityStarter.java:2169, :2695, :2703, :2919, :2957, :3006 and RootWindowContainer.java:355-430.
const TASK_LINES: [Line; 7] = [
    task_line(
        "tasks-single-instance",
        "AtlTest: tasks-single-instance: ",
        "other=true root=true samePid=true openerFinished=true processLives=true",
    ),
    task_line(
        "tasks-single-instance-again",
        "AtlTest: tasks-single-instance-again: ",
        "onNewIntent=1 instances=1",
    ),
    task_line(
        "tasks-single-instance-for-result",
        "AtlTest: tasks-single-instance-for-result: ",
        "callerTask=true delivered=true",
    ),
    task_line(
        "tasks-from-single-instance",
        "AtlTest: tasks-from-single-instance: ",
        "packageTask=true sourceTask=false root=false",
    ),
    task_line(
        "tasks-empty-affinity",
        "AtlTest: tasks-empty-affinity: ",
        "distinct=true bothRoot=true",
    ),
    task_line(
        "tasks-multiple-task",
        "AtlTest: tasks-multiple-task: ",
        "distinct=true bothRoot=true",
    ),
    task_line(
        "tasks-per-task",
        "AtlTest: tasks-per-task: ",
        "other=true root=true instances=1",
    ),
];

const fn task_line(row: &'static str, prefix: &'static str, want: &'static str) -> Line {
    Line {
        row,
        prefix,
        want: Want::Exact(want),
        timing: Timing::Async,
    }
}

const fn flag_line(row: &'static str, prefix: &'static str, want: &'static str) -> Line {
    Line {
        row,
        prefix,
        want: Want::Exact(want),
        timing: Timing::Async,
    }
}

/// The cross-package callee fixture (testdata/xpkg-peer): another package and signer, placed in every run here, started only by Xpkg.Caller; no launcher, so its main process has no Task.
const XPKG_FIXTURE: &str = "xtask-harness/testdata/xpkg-peer";
const XPKG_PACKAGE: &str = "com.example.atlpeer";
/// PeerTask's process (android:process=":task").
const XPKG_TASK_PROCESS: &str = "com.example.atlpeer:task";
/// PeerBg's and PeerBgTarget's process (android:process=":bg").
const XPKG_BG_PROCESS: &str = "com.example.atlpeer:bg";

/// Xpkg.Caller's rows (cross-package-activity-start.md S-min), the caller's events c create, r onResume, p onPause, t onStop, s<request>:<code>:<extra> onActivityResult. Expected from AOSP:
/// xpkg-result: startActivityForResult of another package's exported NoDisplay activity (resolveForStart ignores visibility, ActivityTaskSupervisor.checkStartAnyActivityPermission :1167-1210 passes
/// an exported component): the resumed caller is paused first (TaskFragment.resumeTopActivity :1500-1529: p), the callee's process starts and the activity finishes in onCreate with RESULT_OK (-1) and
/// its data (s31: "peer" + "/" + "calling", getCallingPackage = the caller's package), the result goes out before the caller's resume (TaskFragment.java:1665-1693: s before r), and a translucent
/// callee does not stop the caller (ActivityRecord.java:1901 mOccludesParent = !(isTranslucent || isFloating), Theme.NoDisplay = windowIsTranslucent: no t).
/// xpkg-visible: the exported visible (opaque) activity is shown on top of the caller's Task, as AOSP does (W1: a child toplevel of the caller's window, xdg-foreign): the caller is paused, then stopped
/// (the callee is opaque: ActivityRecord.java:1901) while the callee shows for a moment, the callee finishes with RESULT_OK and data, and the result reaches the caller before its resume: p, t, s32:-1:..., r.
/// xpkg-sender: the exported visible PeerSender starts, as gms's redirect activity does, the IntentSender of a PendingIntent of the caller's package (extra of its start) for a result
/// (IActivityTaskManager.startActivityIntentSender -> PendingIntentRecord.sendInner, ATMS :1319-1355): the target is the caller's non-exported NoDisplay Third, which only a start made as the
/// PendingIntent's creator may start (ActivityTaskSupervisor.checkStartAnyActivityPermission, callingUid = the creator's uid). Third's result (getCallingPackage = the peer: the result record is the
/// sender's, resultTo) reaches PeerSender, which forwards "third" = Third's extra + "/" + its calling package; the caller sees, as for xpkg-visible, p, t (opaque PeerSender), the result, r.
/// xpkg-task: the peer's launch intent (NEW_TASK) started for a result: the result is cancelled at once (sendNewTaskResultRequestIfNeeded, ActivityStarter.java:2718; a resumed caller is paused
/// around its delivery, ActivityThread.handleSendResult: p, s34, r), the peer's :task process starts and shows a Task of its own; the caller's window stays visible beside it, so it is not stopped (multi-window: every visible Task's top stays resumed, Android 10+).
/// The second start of the same intent only brings that Task to front (complyActivityFlags :2590-2596): no second activity, no new intent.
const XPKG_LINES: [Line; 5] = [
    Line {
        row: "xpkg-result",
        prefix: "AtlTest: xpkg-result: ",
        want: Want::Exact("Caller[c,r,p,s31:-1:atl-peer-ok/com.example.atltest,r]"),
        timing: Timing::Async,
    },
    Line {
        row: "xpkg-visible",
        prefix: "AtlTest: xpkg-visible: ",
        want: Want::Exact("Caller[p,t,s32:-1:atl-peer-visible/com.example.atltest,r]"),
        timing: Timing::Async,
    },
    Line {
        row: "xpkg-sender",
        prefix: "AtlTest: xpkg-sender: ",
        want: Want::Exact(
            "Caller[p,t,s33:-1:atl-peer-sender/com.example.atltest/atl-third-ok/com.example.atlpeer,r]",
        ),
        timing: Timing::Async,
    },
    Line {
        row: "xpkg-task",
        prefix: "AtlTest: xpkg-task: ",
        want: Want::Exact("Caller[p,s34:0:none,r]"),
        timing: Timing::Async,
    },
    Line {
        row: "xpkg-again",
        prefix: "AtlTest: xpkg-again: ",
        want: Want::Exact("results=2"),
        timing: Timing::Async,
    },
];

/// xpkg-again: the caller starts PeerAgain for a result twice, the second after the first's window closed, while PeerTask's own Task keeps the peer's ":task" process alive. The process must open the
/// caller's Task's window, present and close it, twice over: the order proves the close came between the opens (a second sheet started earlier reuses the window and proves nothing). Results alone
/// (XPKG_LINES, `results=2`) prove nothing either: each sheet finishes itself, window or not.
fn xpkg_again_failures(task_log: &str) -> Vec<String> {
    let mut whys = Vec::new();
    // one process for all three activities: a new process starts with no closed Task
    let pids: Vec<&str> = ["AtlPeer: task created pid=", "AtlPeer: again created pid="]
        .iter()
        .flat_map(|p| task_log.lines().filter_map(move |l| l.split_once(p)))
        .map(|(_, pid)| pid.trim())
        .collect();
    if pids.len() != 3 || pids.iter().any(|p| *p != pids[0]) {
        whys.push(format!(
            "xpkg-again: PeerTask and the two sheets were created in pids {pids:?}, want three times the same"
        ));
    }
    let task = task_log.lines().find_map(|l| {
        l.split_once("opening the window of task ")?
            .1
            .strip_suffix(" as a child window")
    });
    let Some(task) = task else {
        whys.push("xpkg-again: the task process opened no child window".to_owned());
        return whys;
    };
    let steps = [
        (
            "open",
            format!("opening the window of task {task} as a child window"),
        ),
        ("present", format!("ui: task {task} first present ")),
        ("close", format!("ui: task {task} closed")),
    ];
    let seen: Vec<&str> = task_log
        .lines()
        .filter_map(|l| steps.iter().find(|(_, s)| l.contains(s)).map(|(n, _)| *n))
        .collect();
    let want = ["open", "present", "close", "open", "present", "close"];
    if seen != want {
        whys.push(format!(
            "xpkg-again: the task process's window of task {task} did {seen:?}, want {want:?}"
        ));
    }
    whys
}

/// Every judged prefix line: LOG_LINES, FLAG_LINES, TASK_LINES and XPKG_LINES.
fn judged_lines() -> impl Iterator<Item = &'static Line> {
    LOG_LINES
        .iter()
        .chain(FLAG_LINES.iter())
        .chain(TASK_LINES.iter())
        .chain(XPKG_LINES.iter())
}

/// The callee side of the cross-package rows, from the peer's own log and the services' log: the NoDisplay start made exactly one process start and one activity (a line `process created` right
/// before `result created`, the caller's package as calling); the visible start's activity was created once and died of the BadTokenException the refused window raised; the services refused
/// exactly the visible activity's window (`window refused <package>/<class>`, and the counter), none of the NoDisplay one, and added none of the peer's (`window add`).
/// The background starts (BackgroundActivityStartController.checkBackgroundActivityStart; Xpkg.Caller runs PeerBg first, before the uid has any activity): the NEW_TASK start from PeerBg's service
/// context is blocked (the uid has no visible activity and no grace period), ActivityStarter.isAllowedToStart returns START_ABORTED and getExternalResult makes it START_SUCCESS: the app sees no exception
/// ("bg blocked returned", never "bg uncaught"), nothing starts (no "bg target created case=blocked", no Task, no window), and the services log one `activity start aborted`. The same start from
/// PeerTask's application context, a uid with a resumed window, is allowed: one Task and window of PeerBgTarget (own taskAffinity), "bg target created case=visible".
fn xpkg_failures(peer: &str, services: &str) -> Vec<String> {
    let mut whys = Vec::new();
    let peer_lines: Vec<&str> = peer
        .lines()
        .filter_map(|l| l.split_once("AtlPeer: ").map(|(_, r)| r.trim_end()))
        .collect();
    let created: Vec<usize> = peer_lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("result created "))
        .map(|(i, _)| i)
        .collect();
    match created.as_slice() {
        [i] => {
            if !(*i > 0 && peer_lines[i - 1].starts_with("process created ")) {
                whys.push(format!(
                    "xpkg: the NoDisplay activity was not created by its own process start (before it: {:?})",
                    i.checked_sub(1).map(|p| peer_lines[p])
                ));
            }
            if peer_lines[..*i]
                .iter()
                .filter(|l| l.starts_with("process created "))
                .count()
                != 1
            {
                whys.push("xpkg: the NoDisplay start made other than one process start".to_owned());
            }
            let want = format!("calling={FIXTURE_PACKAGE}");
            if !peer_lines[*i].ends_with(&want) {
                whys.push(format!(
                    "xpkg: peer {:?}, want it to end {want:?}",
                    peer_lines[*i]
                ));
            }
        }
        other => whys.push(format!(
            "xpkg: {} `result created` lines in the peer's log, want one",
            other.len()
        )),
    }
    for (prefix, want) in [
        ("visible created ", 1),
        ("visible resumed", 1),
        ("visible finishing", 1),
        ("visible uncaught ", 0),
        ("sender created", 1),
        ("sender starting", 1),
        (
            "sender result code=-1 third=atl-third-ok/com.example.atlpeer",
            1,
        ),
        ("sender uncaught ", 0),
        ("task created ", 1),
        ("task resumed", 1),
        ("task new intent", 0),
        ("task uncaught ", 0),
        // PeerBg (no visible activity of the uid): the blocked start returns, no exception; its target is never created. PeerTask (a window of the uid): its start is allowed
        ("bg blocked starting", 1),
        ("bg blocked returned", 1),
        ("bg uncaught ", 0),
        ("bg target created case=blocked", 0),
        ("bg target created case=visible", 1),
    ] {
        let n = peer_lines.iter().filter(|l| l.starts_with(prefix)).count();
        if n != want {
            whys.push(format!("xpkg: {n} peer lines {prefix:?}, want {want}"));
        }
    }
    let count = |log: &str, needle: &str| log.lines().filter(|l| l.contains(needle)).count();
    // the visible activity's window is admitted (a process that shows the Task), the NoDisplay one adds none
    if count(services, "window refused ") != 0 {
        whys.push("xpkg: the services refused a window of the peer".to_owned());
    }
    let added = |class: &str| {
        count(
            services,
            &format!("window add {XPKG_PACKAGE}/{XPKG_PACKAGE}.{class} "),
        )
    };
    if added("PeerVisible") != 1 {
        whys.push(format!(
            "xpkg: {} `window add` lines for the visible activity, want one",
            added("PeerVisible")
        ));
    }
    if added("PeerSender") != 1 {
        whys.push(format!(
            "xpkg: {} `window add` lines for the IntentSender starter, want one",
            added("PeerSender")
        ));
    }
    if added("PeerResult") != 0 {
        whys.push("xpkg: the NoDisplay activity added a window".to_owned());
    }
    // the NEW_TASK start: a new Task of the peer, in a process started for it, its window presented; the second start raises it
    if added("PeerTask") != 1 {
        whys.push(format!(
            "xpkg: {} `window add` lines for the launch activity of the new Task, want one",
            added("PeerTask")
        ));
    }
    if !peer_lines
        .iter()
        .position(|l| l.starts_with("task created "))
        .is_some_and(|i| i > 0 && peer_lines[i - 1].starts_with("process created "))
    {
        whys.push(
            "xpkg: the new Task's activity was not created by its own process start".to_owned(),
        );
    }
    let made = format!("for Some((\"{XPKG_PACKAGE}\", \"{XPKG_PACKAGE}.PeerTask\"))");
    let tasks: Vec<&str> = services
        .lines()
        .filter(|l| l.contains("activity start makes task ") && l.contains(&made))
        .filter_map(|l| l.split_once("makes task ")?.1.split(' ').next())
        .collect();
    match tasks.as_slice() {
        [task] => {
            if count(peer, &format!("task {task} first present")) != 1 {
                whys.push(format!("xpkg: the new Task {task} presented no window"));
            }
            if count(services, &format!("task {task} to front ")) != 1 {
                whys.push(format!(
                    "xpkg: the second start did not bring Task {task} to front"
                ));
            }
        }
        other => whys.push(format!(
            "xpkg: {} new Tasks for the launch activity in the services log, want one",
            other.len()
        )),
    }
    // the background starts (BackgroundActivityStartController): the blocked one (new Task, uid without a visible activity) is START_ABORTED in the services, answered as success; the allowed one
    // (the uid shows PeerTask's window) makes the Task of PeerBgTarget and presents its window
    let target = format!("{XPKG_PACKAGE}.PeerBgTarget");
    let aborted = services
        .lines()
        .filter(|l| l.contains("activity start aborted") && l.contains(&target))
        .count();
    if aborted != 1 {
        whys.push(format!(
            "xpkg: {aborted} `activity start aborted` lines for the blocked background start, want one"
        ));
    }
    let bg_tasks = services
        .lines()
        .filter(|l| l.contains("activity start makes task ") && l.contains(&target))
        .count();
    if bg_tasks != 1 {
        whys.push(format!(
            "xpkg: {bg_tasks} new Tasks for the allowed background start's activity, want one"
        ));
    }
    if added("PeerBgTarget") != 1 {
        whys.push(format!(
            "xpkg: {} `window add` lines for the background start's activity, want one",
            added("PeerBgTarget")
        ));
    }
    // the host is asked for its window's handle once per Task (Tasks::ask_handle), whatever the number of child windows that use the answer
    let exported = count(services, " handle exported");
    let none = count(services, " handle none");
    if exported + none != 1 {
        whys.push(format!(
            "xpkg: {} handle answers in the services log, want one",
            exported + none
        ));
    }
    // child windows per process, in the order of their first: the main process's visible and sender activity are started one after the other, and whether the first's destroy closes the child window
    // before the second starts is the machine's timing (1 or 2); the ":task" process opens one per PeerAgain sheet (2, row xpkg-again)
    let mut children: Vec<(&str, usize)> = Vec::new();
    for pid in services.lines().filter_map(|l| {
        let (_, rest) = l.split_once("child window in pid ")?;
        rest.split(',').next()
    }) {
        match children.iter_mut().find(|(p, _)| *p == pid) {
            Some((_, n)) => *n += 1,
            None => children.push((pid, 1)),
        }
    }
    if !matches!(children[..], [(_, 1 | 2), (_, 2)]) {
        whys.push(format!(
            "xpkg: child windows by pid {children:?} in the services log, want 1 or 2 in the first and 2 in the second"
        ));
    }
    let children: usize = children.iter().map(|(_, n)| n).sum();
    // the desktop's answer decides the parent (capability, never an environment name): a handle the host exported must be applied to every child, none leaves each unparented and counted
    let applied = count(peer, "window parent applied");
    let want_applied = if exported > 0 { children } else { 0 };
    if applied != want_applied {
        whys.push(format!(
            "xpkg: {exported} handles exported, {children} child windows, {applied} logged `window parent applied`, want {want_applied}"
        ));
    }
    let unparented = count(services, "parent none (unparented)");
    if unparented != children - want_applied {
        whys.push(format!(
            "xpkg: {unparented} of {children} child windows counted unparented, want {}",
            children - want_applied
        ));
    }
    // the IntentSender start reached the services once, as the PendingIntent's creator
    let starts = count(services, &format!("intent sender start {FIXTURE_PACKAGE} "));
    if starts != 1 {
        whys.push(format!(
            "xpkg: {starts} `intent sender start` lines of the app's PendingIntent in the services log, want one"
        ));
    }
    whys
}

/// When the fixture logs a judged line. `Async`: from a binder or WebView callback after onCreate; the watch waits for it while awaited lines keep arriving ([`watch_on`]).
/// `Create`: in onCreate, or on a thread onCreate starts before any callback, so WINDOW_MS covers it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Timing {
    Create,
    Async,
}

/// What a judged line's value must be: `Exact` the whole value; `Prefix` its start (the rest carries measurements, printed not judged); `Host` the run host's zone ([`HostFacts::zone_want`]).
#[derive(Clone, Copy)]
enum Want {
    Exact(&'static str),
    Prefix(&'static str),
    /// The line with the prefix appears exactly once, with this value; absent, a second line or another value fails ([`once_why`]).
    Once(&'static str),
    Host,
}

/// A `Want::Once(want)` row's verdict: exactly one line carrying `prefix`, its value (trailing blanks cut) equal to `want`. Absent, a second line and another value each name the failure.
fn once_why(app: &str, prefix: &str, want: &str) -> Option<String> {
    let values: Vec<&str> = app
        .lines()
        .filter_map(|l| l.split_once(prefix).map(|(_, r)| r.trim_end()))
        .collect();
    match values.as_slice() {
        [v] if *v == want => None,
        [v] => Some(format!("want {want:?} once, got {v:?}")),
        [] => Some(format!("no line with {prefix:?}")),
        many => Some(format!("{} lines with {prefix:?}, want one", many.len())),
    }
}

/// A fixture log line the gate judges: `row` names it in verdicts, `prefix` finds it in the app log, `want` is its value, `timing` says when the fixture logs it.
#[derive(Clone, Copy)]
struct Line {
    row: &'static str,
    prefix: &'static str,
    want: Want,
    timing: Timing,
}

/// Every prefix-judged line of the fixture's log: the webview rows above and the binder callbacks below, one list read twice. The watch waits for each `Async` row
/// (`waiting` in `judge`), and the gate judges each row. A new async row is declared with `timing: Timing::Async` in this list: it is awaited and judged, and no second list names it.
/// bindservice: Main.bound's bindService(AtlBound, BIND_AUTO_CREATE) answers true (bindServiceLocked found the service: code 1).
/// bindimplicit: Main.bindImplicit's bindService(Intent atl.test.BIND, setPackage) answers true and connects to AtlBound: the implicit Intent resolves as retrieveServiceLocked resolves it (queryIntentServices, first match).
/// bound: its onServiceConnected names AtlBound and the binder it got is AtlBound's (FIRST_CALL_TRANSACTION answers AtlBound.ANSWER, 42).
/// unbind: unbindService from onServiceConnected reaches AtlBound.onUnbind with the bound Intent (action atl.test.BIND): the last connection left (removeConnectionLocked -> scheduleUnbindService).
/// jobrun: Main.jobRun's job 9 runs (onStartJob) and drains its one work item: action atl.test.WORK, delivery count 1 (JobStatus.dequeueWorkLocked bumps it from 0 on its first delivery),
/// completeWork accepted (JobParameters.completeWork throws when the item is not executing), then dequeueWork answers null (the last work dequeued finishes the job).
/// bindmissing: Main.bindMissing binds to the absent com.android.vending (implicit with package, then explicit): bindServiceLocked answers 0 for both (no ServiceRecord, no callback),
/// and unbindService right after finds the dispatcher ContextImpl.bindServiceCommon registered before the AM call (LoadedApk.forgetServiceDispatcher does not throw).
/// sdkext: Main.onCreate's SdkExtensions.getExtensionVersion for R and AD_SERVICES (not a binder callback; logged in onCreate). The values are the build.prop rows
/// sdkext.go derives as derive_sdk.cpp SetSdkLevels computes them: r stops at 8, the last db version that does not require EXT_SERVICES (not installed in ATL; version 9 is the first that does).
/// ad_services is AD_SERVICES' module version, 17.
/// aconfig: Main.aconfig, android.provider.flags' exported accessor and its storage. dump_improvements is declared exported (ConfigInfrastructure framework/flags.aconfig) with no value in the release's value sets, so aconfig's
/// default, disabled: false from the storage, which the same call with default true would not show without it; accessor=app: the boot classpath holds the framework's own copy under another name (jarjar-rules.txt).
/// timezone: Main.onCreate's TimeZone.getDefault(), from persist.sys.timezone (RuntimeInit.java:252 reads it; atld sets it to the host zone). None = the run host's zone ([`HostFacts::zone_want`]: the target's on a remote run, never the build host's).
/// build-display: Main.onCreate's Build.DISPLAY (`ro.build.display.id`). Pass: the pinned BUILD_ID + ` dev-keys`, AOSP's user-build rule `<BuildId> <BuildKeys>` (gen_build_prop.py:193-195) with ATL's testkey tag (keys.rs, not AOSP's testKey).
/// native-libs: Main.onCreate's nativeLibs() of ApplicationInfo.sharedLibraryInfos (LN6a-2): exactly `libatlext.atltest.so`, native, TYPE_BUILTIN (0): the registry's public-list row, path = soname (SharedLibrariesImpl.java:757, :761).
/// A declared native library the list does not give (`libatlabsent.atltest.so`) is absent: no row, and the install did not fail (optional).
/// display: Main.onCreate's Display.getAppVsyncOffsetNanos and getPresentationDeadlineNanos less the period of getRefreshRate: SurfaceFlinger.cpp getDynamicDisplayInfoInternal's appVsyncOffset
/// and `period - sfVsyncOffset + 1 ms`, with both offsets 0 (the compositor sends app vsync and latches at the tick itself), so 0 and 1 000 000 at any refresh rate.
/// alarm: Main.alarms: both AlarmManager delivery kinds fire once: the RTC_WAKEUP PendingIntent broadcast reaches the registered receiver, and the ELAPSED_REALTIME OnAlarmListener's onAlarm runs (alarm.rs, pending_intent.rs).
/// alarmcancel: Main.alarms' cancel before due, on the public Binder path (AlarmManager.cancel -> IAlarmManager.remove): the cancelled alarm (due ALARM_DELAY_MS) never delivers, judged at the later fence broadcast (ALARM_FENCE_MS), which proves the delivery path too.
/// startservice, stopservice, stopself: Main.started's chain of AtlStarted (active_services.rs, service_records.rs: the start, stopService, stopSelf). START's onStartCommand (startId 1);
/// stopService's onDestroy; STOPSELF's stopSelf(1) then onDestroy. The STICKY restart and the NOT_STICKY process are judged by [`StickyCase`], from their own processes' logs.
/// fgsnotype: Main.foregroundStarts' AtlFgsNoType (targetSdk 36, no foregroundServiceType, main process): startForeground without a type throws `Starting FGS without a type` (AS :2883-2886); the line carries the message's start.
/// The `fgs` and `fgstimeout` rows are [`ForegroundCase`]'s, from their own processes' logs.
/// provisioned: Main.provisioned polls Settings.Global.DEVICE_PROVISIONED and Settings.Secure.USER_SETUP_COMPLETE until both read 1, which AOSP's Provision writes once it has run (the boot's
/// HOME start). `--provision-break` places no Provision: both stay 0 and the line never comes.
const LOG_LINES: [Line; 44] = [
    Line {
        row: "provisioned",
        prefix: "AtlTest: provisioned: ",
        want: Want::Exact("device=1 setup=1"),
        timing: Timing::Async,
    },
    START_APP_CONTEXT,
    START_STALE_RESULT_TO,
    // the app process is a fork of atld's zygote (prefork plan P3a-4): its main thread's bottom frame is ZygoteInit.main, as on a device, not the launcher's own entry
    Line {
        row: "zygote-child",
        prefix: "AtlTest: zygote-child: ",
        want: Want::Exact("bottom=com.android.internal.os.ZygoteInit.main"),
        timing: Timing::Create,
    },
    Line {
        row: "display",
        prefix: "AtlTest: display: ",
        want: Want::Exact("offset=0 deadline_less_period=1000000"),
        timing: Timing::Create,
    },
    Line {
        row: "bindservice",
        prefix: "AtlTest: bindservice: ",
        want: Want::Exact("bindService=true"),
        timing: Timing::Async,
    },
    Line {
        row: "bindimplicit",
        prefix: "AtlTest: bindimplicit: ",
        want: Want::Exact("bindService=true connected=com.example.atltest.AtlBound"),
        timing: Timing::Async,
    },
    Line {
        row: "bindmissing",
        prefix: "AtlTest: bindmissing: ",
        want: Want::Exact("bindService=false explicit=false unbind=ok called=false"),
        timing: Timing::Async,
    },
    Line {
        row: "bound",
        prefix: "AtlTest: bound: ",
        want: Want::Exact("connected=com.example.atltest.AtlBound answer=42"),
        timing: Timing::Async,
    },
    Line {
        row: "unbind",
        prefix: "AtlTest: unbind: ",
        want: Want::Exact("onUnbind action=atl.test.BIND"),
        timing: Timing::Async,
    },
    Line {
        row: "jobrun",
        prefix: "AtlTest: jobrun: ",
        want: Want::Exact("started=9 work=atl.test.WORK delivery=1 completed=true next=null"),
        timing: Timing::Async,
    },
    Line {
        row: "alarm",
        prefix: "AtlTest: alarm: ",
        want: Want::Exact("broadcast=1 listener=1"),
        timing: Timing::Async,
    },
    Line {
        row: "alarmcancel",
        prefix: "AtlTest: alarmcancel: ",
        want: Want::Exact("cancelled-fired=0 fence=1"),
        timing: Timing::Async,
    },
    Line {
        row: "startservice",
        prefix: "AtlTest: startservice: ",
        want: Want::Exact("onStartCommand startId=1 action=atl.test.START"),
        timing: Timing::Async,
    },
    Line {
        row: "stopservice",
        prefix: "AtlTest: stopservice: ",
        want: Want::Exact("onDestroy"),
        timing: Timing::Async,
    },
    Line {
        row: "stopself",
        prefix: "AtlTest: stopself: ",
        want: Want::Exact("onDestroy after stopSelf startId=1"),
        timing: Timing::Async,
    },
    Line {
        row: "fgsnotype",
        prefix: "AtlTest: fgsnotype: ",
        want: Want::Prefix("Starting FGS without a type"),
        timing: Timing::Async,
    },
    Line {
        row: "sdkext",
        prefix: "AtlTest: sdkext: ",
        want: Want::Exact("r=8 ad_services=17"),
        timing: Timing::Create,
    },
    Line {
        row: "aconfig",
        prefix: "AtlTest: aconfig: ",
        want: Want::Exact("dumpImprovements=false storage=false accessor=app"),
        timing: Timing::Create,
    },
    Line {
        row: "timezone",
        prefix: "AtlTest: timezone: ",
        want: Want::Host,
        timing: Timing::Create,
    },
    Line {
        row: "build-display",
        prefix: "AtlTest: build-display: ",
        want: Want::Exact("BP2A.250605.031.A2 dev-keys"),
        timing: Timing::Create,
    },
    Line {
        row: "native-libs",
        prefix: NATIVE_LIBS,
        want: Want::Exact("libatlext.atltest.so native=true type=0"),
        timing: Timing::Create,
    },
    WEBVIEW_PACKAGE,
    WEBVIEW_PAGE,
    WEBVIEW_SETTINGS,
    WEBVIEW_CREATE_WINDOW,
    WEBVIEW_COOKIE_SET,
    WEBVIEW_COOKIE_WEB,
    WEBVIEW_DOWNLOAD,
    WEBVIEW_SCALE,
    WEBVIEW_OVERRIDE,
    WEBVIEW_SCHEME,
    WEBVIEW_HTTP,
    WEBVIEW_FRAMES,
    WEBVIEW_THREADS,
    WEBVIEW_REENTER,
    WEBVIEW_BRIDGE_VIEWS,
    WEBVIEW_BRIDGE_LATENCY,
    WEBVIEW_SLOW_CALLBACK,
    WEBVIEW_LOOPER_THREAD,
    WEBVIEW_CLASSLOADER,
    COMPONENT_STATE,
    COMPONENT_STATE_LIST,
    COMPONENT_STATE_RECEIVE,
];

/// A [`SERVICE_LINES`] expectation: the fixed value, or this host's (None): [`connectivity_want`], [`wifi_want`], [`battery_want`].
/// appops' `{post}` = POST_NOTIFICATION's mode, which the run's switch decides (granted -> MODE_ALLOWED 0, denied -> MODE_IGNORED 1).
/// notification's `{enabled}` / `{importance}`: areNotificationsEnabled and getPackageImportance from the same grant (NMS :4313-4331, :4420-4428: true / IMPORTANCE_DEFAULT 3, else false / NONE 0).
/// nullservices: with `--network-as-wifi` the `wifi` name is served, so it leaves the null list.
fn service_want(
    service: &str,
    fixed: Option<&str>,
    grant: bool,
    wifi: bool,
    follow_theme: bool,
) -> String {
    match (fixed, service) {
        (Some(f), "uimode") if follow_theme => f.replace("night=1 config=17", "night=0 config=33"),
        (Some(f), "nullservices") if wifi => f
            .split(' ')
            .filter(|name| *name != "wifi")
            .collect::<Vec<_>>()
            .join(" "),
        (Some(f), "appops") => f.replace("{post}", if grant { "0" } else { "1" }),
        (Some(f), "notification") => f
            .replace("{enabled}", if grant { "true" } else { "false" })
            .replace("{importance}", if grant { "3" } else { "0" }),
        (Some(f), _) => f.to_owned(),
        (None, "batterystats") => battery_want(),
        (None, "connectivity") => connectivity_want(wifi),
        (None, "wifi") => wifi_want(wifi),
        (None, other) => format!("<no host-derived want for {other}>"),
    }
}

/// The wifi line (Main.wifi). Off: no `wifi` service, WifiManager null -> `absent`. On: the radio enabled (WIFI_STATE_ENABLED 3), the connection redacted as for an app without location access
/// (WifiInfo copy constructor: SSID WifiManager.UNKNOWN_SSID, BSSID and MAC WifiInfo.DEFAULT_MAC_ADDRESS, network id -1), COMPLETED with RSSI WifiManager.MAX_RSSI -55 while the host has a
/// default network ([`connectivity_want`] not offline), else reset()'s DISCONNECTED / INVALID_RSSI -127; link speed LINK_SPEED_UNKNOWN -1, frequency UNKNOWN_FREQUENCY -1; no scan results
/// (location off: getScanResults null -> empty list); one multicast lock acquired and released.
fn wifi_want(wifi: bool) -> String {
    if !wifi {
        return "absent".to_owned();
    }
    let (supplicant, rssi) = if connectivity_want(true).starts_with("active=null") {
        ("DISCONNECTED", -127)
    } else {
        ("COMPLETED", -55)
    };
    format!(
        "state=3 ssid=<unknown ssid> bssid=02:00:00:00:00:00 mac=02:00:00:00:00:00 netid=-1 supplicant={supplicant} rssi={rssi} speed=-1 freq=-1 scans=0 held=true released=true"
    )
}

/// The battery line (Main.battery) for this host, from its power-supply sysfs read here, not through the HAL: each `/sys/class/power_supply/<name>`'s `type`; a `Battery` gives present (`present`, else 1),
/// level and CAPACITY (`capacity`), status (`status`: BatteryMonitor's names, Unknown 1 / Charging 2 / Discharging 3 / Not charging 4 / Full 5); plugged = the first online of Mains (AC 1), USB (2),
/// Wireless (4) (BatteryService.plugType's order); charging = BatteryStatsImpl's state at a fresh start: false only on battery (unplugged with a known status).
/// No battery (the WSL dev host): BatteryMonitor's initHealthInfo answer -- present false, level 0, status UNKNOWN 1 -- and CAPACITY unsupported: Health::getCapacity EX_UNSUPPORTED_OPERATION -> getProperty -1 ->
/// BatteryManager.queryProperty Long.MIN_VALUE -> getIntProperty Integer.MIN_VALUE (targetSdk >= P). Scale BatteryService.BATTERY_SCALE 100.
/// The EXTRA_LEVEL of the system's sticky ACTION_BATTERY_CHANGED on this host: [`battery_want`]'s level (BatteryService.sendBatteryChangedIntentLocked puts batteryLevel).
pub(crate) fn battery_level() -> String {
    battery_want()
        .split(' ')
        .find_map(|kv| kv.strip_prefix("level="))
        .unwrap_or_default()
        .to_owned()
}

fn battery_want() -> String {
    let read = |p: &Path| std::fs::read_to_string(p).map(|s| s.trim().to_owned()).ok();
    let (mut battery, mut plugged) = (None, 0);
    let mut online = Vec::new();
    for e in std::fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
    {
        let d = e.path();
        let is_online = read(&d.join("online")).as_deref() == Some("1");
        match read(&d.join("type")).as_deref() {
            Some("Battery") => {
                battery = Some((
                    read(&d.join("present")).is_none_or(|p| p == "1"),
                    read(&d.join("capacity"))
                        .and_then(|c| c.parse::<i32>().ok())
                        .unwrap_or(0),
                    match read(&d.join("status")).as_deref() {
                        Some("Charging") => 2,
                        Some("Discharging") => 3,
                        Some("Not charging") => 4,
                        Some("Full") => 5,
                        _ => 1,
                    },
                ))
            }
            Some("Mains") if is_online => online.push(1),
            Some(t) if t.starts_with("USB") && is_online => online.push(2),
            Some("Wireless") if is_online => online.push(4),
            _ => {}
        }
    }
    for p in [1, 2, 4] {
        if online.contains(&p) {
            plugged = p;
            break;
        }
    }
    let (present, level, status, capacity) = match battery {
        Some((present, level, status)) => (present, level, status, i64::from(level)),
        None => (false, 0, 1, i64::from(i32::MIN)),
    };
    let charging = !(plugged == 0 && status != 1);
    format!(
        "present={present} level={level} status={status} plugged={plugged} charging={charging} capacity={capacity} scale=100"
    )
}

/// Main.componentState (PackageManager component state, values from AOSP): AtlStateReceiver starts DEFAULT 0 (PackageSetting.getCurrentEnabledStateLPr with no override); DISABLED 2 reads back 2 and
/// getReceiverInfo no longer finds it (PackageUserStateUtils.isEnabled: an explicit DISABLED); DEFAULT 0 reads back 0 and it resolves again (restoreComponentLPw, the manifest's enabled=true);
/// the manifest-disabled AtlOffReceiver does not resolve, ENABLED 1 makes it resolve, DEFAULT hides it again; an undeclared class of the fixture (targetSdk 36 >= JELLY_BEAN) is
/// IllegalArgumentException and another package's component SecurityException (PackageManagerService.setEnabledSettings :3913-4004: ownership first). Without the methods (UNKNOWN_TRANSACTION
/// reads back no exception and 0) the row is `get0=0 disable=0 resolve=1 default=0 resolve2=1 off=0 enable=0 offresolve=0 offdefault=0 unknown=none other=none`.
const COMPONENT_STATE: Line = Line {
    row: "componentstate",
    prefix: "AtlTest: componentstate: ",
    want: Want::Exact(
        "get0=0 disable=2 resolve=0 default=0 resolve2=1 off=0 enable=1 offresolve=1 offdefault=0 unknown=IllegalArgumentException other=SecurityException",
    ),
    timing: Timing::Create,
};
/// AtlStateReceiver's first onReceive: the explicit broadcast Main.componentState sent while it was DISABLED reaches nothing (BroadcastQueue resolves at send time; activity.rs
/// deliver_to_component_locked asks Packages::enabled), so the first to arrive is the one sent after DEFAULT, n=2.
const COMPONENT_STATE_RECEIVE: Line = Line {
    row: "componentstate-receive",
    prefix: "AtlTest: componentstate-receive: ",
    want: Want::Exact("n=2"),
    timing: Timing::Async,
};

/// Main.componentStateList (the list form of setComponentEnabledSettings, same two components as COMPONENT_STATE): an empty list is IllegalArgumentException; one list
/// disables AtlStateReceiver and enables AtlOffReceiver, read back as COMPONENT_STATE does (disable=2 resolve=0 enable=1 offresolve=1); one list restores both to DEFAULT
/// (default=0 resolve2=1 offdefault=0).
const COMPONENT_STATE_LIST: Line = Line {
    row: "componentstatelist",
    prefix: "AtlTest: componentstatelist: ",
    want: Want::Exact(
        "empty=IllegalArgumentException disable=2 resolve=0 enable=1 offresolve=1 default=0 resolve2=1 offdefault=0",
    ),
    timing: Timing::Create,
};
/// The connectivity line (Main.connectivity) for this host, read with the host's own tools, not the platform layer's code: the default route's interface from iproute2 (`ip route show default`, IPv4 then IPv6, lowest metric);
/// its agent from the run's switch, not the link (`wifi` = `--network-as-wifi`: the Wi-Fi agent "WIFI", else the Ethernet agent "Ethernet", on every host); the Internet verdict and metered flag as GIO's network monitor takes them from NetworkManager (`nmcli`: connectivity none -> offline,
/// full / unknown -> VALIDATED, limited / portal -> not; device GENERAL.METERED yes) and, without NetworkManager, as its netlink base does (a default route = full, not metered).
/// Online: the active network's NetworkInfo is CONNECTED (NetworkAgent.markConnected), INTERNET is held, and the default-network callback delivers the same network with the same values.
/// A registerNetworkCallback for INTERNET hears that network once and nothing after unregister; one for the cellular transport hears nothing.
/// Offline: ConnectivityService with no agent (getActiveNetworkInfo null, isActiveNetworkMetered true) and no callback.
fn connectivity_want(wifi: bool) -> String {
    const OFFLINE: &str = "active=null metered=true internet=false validated=false iface=null of=null callback=none listen=0 cellular=0 after=0";
    let run = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new(args[0])
            .args(&args[1..])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let best = |text: String| -> Option<String> {
        text.lines()
            .filter_map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                let field = |k: &str| w.iter().position(|x| *x == k).and_then(|i| w.get(i + 1));
                Some((
                    field("metric")
                        .and_then(|m| m.parse::<u32>().ok())
                        .unwrap_or(0),
                    field("dev")?.to_string(),
                ))
            })
            .min()
            .map(|(_, dev)| dev)
    };
    let Some(iface) = run(&["ip", "-4", "route", "show", "default"])
        .and_then(best)
        .or_else(|| run(&["ip", "-6", "route", "show", "default"]).and_then(best))
    else {
        return OFFLINE.to_owned();
    };
    let (validated, metered) = match run(&["nmcli", "-t", "networking", "connectivity"]) {
        None => (true, false),
        Some(c) => {
            let metered = run(&[
                "nmcli",
                "-t",
                "-g",
                "GENERAL.METERED",
                "device",
                "show",
                &iface,
            ])
            .is_some_and(|m| m.trim_start().starts_with("yes"));
            match c.trim() {
                "none" => return OFFLINE.to_owned(),
                "limited" | "portal" => (false, metered),
                _ => (true, metered),
            }
        }
    };
    let kind = if wifi { "WIFI" } else { "Ethernet" };
    format!(
        "active={kind}/CONNECTED metered={metered} internet=true validated={validated} iface={iface} of={kind}/CONNECTED callback=same validated={validated} iface={iface} listen=1 cellular=0 after=0"
    )
}

/// The signatures line for an APK whose one signer's certificate SHA-256 is `cert` (from `apksigner verify --print-certs`, not our code): one signature and one current signer with that digest,
/// no rotation history (apksigner signs with one key, no lineage), and checkSignatures of a package with itself SIGNATURE_MATCH (0, PackageManager.java:1480).
fn signatures_want(cert: &str) -> String {
    format!("signatures=1 sig0={cert} signers=1 signer0={cert} history=false check=0")
}
/// Main.priority's requests in order (android.os.Process THREAD_PRIORITY_LOWEST 19, BACKGROUND 10, the start value, THREAD_PRIORITY_FOREGROUND -2); None = the start value.
const PRIORITY_ASKS: [(&str, Option<i32>); 4] = [
    ("lowest", Some(19)),
    ("background", Some(10)),
    ("restore", None),
    ("foreground", Some(-2)),
];

/// Why the features line is wrong under `cap`, else None. This headless run has:
/// - landscape: an always-present feature (atld_run.rs FEATURE_FILES, AOSP's own file in /system/etc/permissions) -> true;
/// - touchscreen: none, as no window takes input (atld declares it only with `--ui` and mouse-touch) -> false;
/// - aep: atld's advertised feature, the host's: equal to `gl-aep` (the app's own ES 3 context; GL_EXTENSIONS has GL_ANDROID_extension_pack_es31a);
/// - listed: getSystemAvailableFeatures holds landscape; `gles` (its GL ES entry) = `config` (ActivityManager.getDeviceConfigurationInfo().reqGlEsVersion), both ro.opengles.version, non-zero (the run probes GL);
/// - wifi: FEATURE_WIFI = the run's `--network-as-wifi` (`wifi`).
/// - input / req: the Configuration's and ConfigurationInfo's input fields (AOSP computeScreenConfiguration): NOTOUCH (no FEATURE_TOUCHSCREEN), QWERTY, NONAV, keyboards not hidden, navigation hidden; hard-keyboard feature.
/// - cameras: Camera.getNumberOfCameras, 0 at once (`config.disable_cameraservice`); without that property the call never returns and there is no line.
fn features_why(line: Option<&str>, wifi: bool) -> Option<String> {
    let Some(line) = line else {
        return Some("no line".to_owned());
    };
    let fields: BTreeMap<&str, &str> = line
        .split_whitespace()
        .filter_map(|f| f.split_once('='))
        .collect();
    let get = |k: &str| fields.get(k).copied();
    for (key, want) in [
        ("landscape", "true"),
        ("touchscreen", "false"),
        ("listed", "true"),
        ("wifi", if wifi { "true" } else { "false" }),
        ("cameras", "0"),
        ("input", "1/2/1/1/1/2"),
        ("req", "1/2/1/1"),
    ] {
        if get(key) != Some(want) {
            return Some(format!("{key}: want {want}, got {:?}", get(key)));
        }
    }
    // the host's: equal to the app's GL list
    let aep_ok = match (get("aep"), get("gl-aep")) {
        (Some(a), Some(g)) => a == g && (a == "true" || a == "false"),
        _ => false,
    };
    if !aep_ok {
        return Some(format!(
            "aep {:?} vs the app's GL {:?}",
            get("aep"),
            get("gl-aep")
        ));
    }
    match (get("gles"), get("config")) {
        (Some(g), Some(c)) if g == c && g != "0x0" => None,
        (g, c) => Some(format!(
            "GL ES entry {g:?} != configuration {c:?}, or unset"
        )),
    }
}

/// Why the priority line is wrong for a host whose app tiers are `tiers` (atl-broker NiceTiers), else None.
/// Every request must succeed, as on Android; Process.getThreadPriority then reads the kernel's value: the request when the tiers apply it, the previous nice when it was answered without effect.
fn priority_why(line: Option<&str>, tiers: atl_broker::NiceTiers) -> Option<String> {
    let Some(line) = line else {
        return Some("no priority line".into());
    };
    let fields: BTreeMap<&str, &str> = line
        .split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .collect();
    let Some(start) = fields.get("start").and_then(|s| s.parse::<i32>().ok()) else {
        return Some(format!("no start in {line:?}"));
    };
    let mut nice = start;
    for (name, ask) in PRIORITY_ASKS {
        let ask = ask.unwrap_or(start);
        if tiers.applies(ask) {
            nice = ask;
        }
        let want = format!("ok/{nice}");
        if fields.get(name) != Some(&want.as_str()) {
            return Some(format!(
                "{name}: want {want}, got {:?} in {line:?}",
                fields.get(name)
            ));
        }
    }
    // Thread.setPriority on the Java scale (AOSP's palette table: 1 -> 19, 10 -> -8): the request when the tiers apply it, else the start nice
    for (name, ask) in [("java1", 19), ("java10", -8)] {
        let want = if tiers.applies(ask) { ask } else { start };
        if fields.get(name) != Some(&want.to_string().as_str()) {
            return Some(format!(
                "{name}: want {want}, got {:?} in {line:?}",
                fields.get(name)
            ));
        }
    }
    // the JIT pool asks for 9; below H = 20 atld passes -Xjitpthreadpriority:10, the one value the app rule passes there
    let jit = if tiers.applies(9) { 9 } else { 10 };
    if fields.get("jit") != Some(&jit.to_string().as_str()) {
        return Some(format!(
            "jit: want {jit}, got {:?} in {line:?}",
            fields.get("jit")
        ));
    }
    None
}

/// The native bridge's report of atl_jni_test.c sigsegvRecover, which faults twice at one pc (SIGSEGV = 11, SEGV_MAPERR, address 16): a foreign guest's QEMU engine reports the first in full and writes one short line for the second (engine/fault_report.rs `report_once`); identity reports through signal.rs guest_handler, in full each time.
fn sigsegv_report_failure(foreign: bool, app: &str) -> Option<String> {
    let count = |want: &str| app.lines().filter(|l| l.contains(want)).count();
    if foreign {
        let full = count(
            "atl-native-bridge: fatal-signal report: guest fault handed to QEMU: sig 11 code 1 addr 0x10 ",
        );
        let short = count("atl-native-bridge: guest fault (short): sig 11 code 1 addr 0x10 ");
        return ((full, short) != (1, 1)).then(|| {
            format!("bridge1: sigsegvRecover's two faults left {full} full reports and {short} short lines, want 1 and 1")
        });
    }
    let want =
        "atl-native-bridge: fatal-signal report: fault handed to the guest's handler: sig 11 ";
    (count(want) == 0).then(|| format!("bridge1: sigsegvRecover left no {want:?} line"))
}
/// Main.mediaPlayerService's line: "returned" when the view answered the lookup and setDataSource(fd) returned, "no answer" when nothing did. A return means an answer (getMediaPlayerService waits for media.player, IMediaDeathNotifier.cpp:41); a native setDataSource error is logged and dropped by MediaPlayer.java:1305, so a return does not prove setDataSource ran: MEDIA_WAV is that check.
const MEDIA_PLAYER_SERVICE: &str = "AtlTest: media.player: ";
/// The probe's line when its lookup was answered and setDataSource(fd) returned (MEDIA_PLAYER_SERVICE).
const MEDIA_PLAYER_ANSWERED: &str = "returned";
/// Main.mediaPlayerWav's lines: `round <i> ok <ms> ms` per round, `round <i> <step> <throwable>` when a step threw, `no answer within <ms> ms at <step>` when a round never
/// returned. Rounds alternate fd and path (Main.WAV_ROUNDS). A pass means the served service sniffed and extracted a valid WAV (prepare throws without an extractor).
/// This replaces the failure-text marker "initFromDataSource, cannot create extractor!": GenericSource prints it on every stored.bin probe, pass or fail (GenericSource.cpp:181).
const MEDIA_WAV: &str = "AtlTest: mediaplayer-wav: ";
const MEDIA_WAV_ROUNDS: usize = 4;
/// Main.mediaPlayerReset's lines: `round <i> ok <ms> ms` per reset, `round <i> <step> <throwable>`, or `no answer within <ms> ms at <step>` when a round never returned.
const MEDIA_RESET: &str = "AtlTest: mediaplayer-reset: ";
const MEDIA_RESET_ROUNDS: usize = 4;
/// Main.ROUND_BOUND_MS: the most one round of the WAV and reset probes may take; a probe whose worker outlives rounds x this is named by the probe.
const MEDIA_ROUND_BOUND_MS: u64 = 10_000;
/// Main.mediaPlayerOpenPair's lines: `pair <ms> ms` once the probe ran (its span is logged, not judged: the probe thread does not sleep on the race).
const MEDIA_OPEN: &str = "AtlTest: mediaplayer-open: ";
/// libhidl's line for a getService that sleeps (ServiceManagement.cpp, built without ENFORCE_VINTF_MANIFEST); its absence is the gate's criterion.
const VINTF_RACE: &str = "Potential race detected";
/// The startActivityForResult round trip (Main.java, ResultChild.java): after the marker Main starts ResultChild for request 7; its RESULT_OK (-1) and extra come back in
/// onActivityResult, then Main's singleTop self-start cancels request 9 (RESULT_CANCELED, 0) before its new intent. Lines are `AtlTest: result request=<r> code=<c> extra=<e>`.
const RESULT: &str = "AtlTest: result ";
const RESULT_CHILD: &str = "request=7 code=-1 extra=atl-result-7";
const RESULT_CANCELED: &str = "request=9 code=0 extra=none";
const CHILD_FINISHING: &str = "AtlTest: result child finishing";
/// ResultChild's getCallingActivity / getCallingPackage: the resultTo record, Main (ActivityClientController.getCallingRecord). ResultChild is started by its filter's implicit action, so the
/// line also shows the start resolved through the package manager (ActivityTaskSupervisor.resolveIntent).
const CALLING: &str = "AtlTest: calling ";
const CALLING_MAIN: &str = "activity=com.example.atltest.Main package=com.example.atltest";
/// Main.implicitNone: a market:// VIEW no installed activity filters -> START_INTENT_NOT_RESOLVED -> Instrumentation.checkStartActivityResult throws ActivityNotFoundException (AOSP without a store).
const IMPLICIT_NONE: &str = "AtlTest: implicit-none ";
const IMPLICIT_NONE_THROWS: &str = "threw ActivityNotFoundException";
const MAIN_RESUMED: &str = "AtlTest: main resumed";
const MAIN_NEW_INTENT: &str = "AtlTest: main new intent";
/// Main.onNewIntent's requestPermissions(POST_NOTIFICATIONS, 11) (Main.java onRequestPermissionsResult), the round trip's last line. With no permission controller installed (runtime-permissions P1) the
/// services answer it as GrantPermissionsActivity's dismissal: setResultIfNeeded returns the requested names and checkPermission of each for a targetSdk >= M app (36 here); the never-granted
/// runtime permission is PERMISSION_DENIED (-1), and checkSelfPermission stays -1 (a dismissal grants nothing). Activity.dispatchRequestPermissionsResult hands both arrays to the callback.
const PERMISSION_REQUEST: &str = "AtlTest: permission-request ";
const PERMISSION_DISMISSED: &str =
    "request=11 names=[android.permission.POST_NOTIFICATIONS] results=[-1] self=-1";
/// PN1 (OD5, default on): the grant is the state (GRANTED_BY_DEFAULT), so checkPermission answers PackageManager.PERMISSION_GRANTED (0) and the request is answered granted.
const PERMISSION_GRANTED_BY_DEFAULT: &str =
    "request=11 names=[android.permission.POST_NOTIFICATIONS] results=[0] self=0";
/// Base of the stall: how long the watch after the marker waits for the next awaited line ([`awaited_logged`]) once WINDOW_MS has passed, scaled by the run's multiplier ([`result_stall`]).
/// Each awaited line that arrives restarts it, so a chain of rows logged seconds apart (Flags.java: 5-10 s per scenario under load) is bounded by its progress, not by one budget for the whole chain;
/// a stalled chain, broken round trip or missing callback line fails this long after the last line that came. 30 s x1: each single step fits many times over. Scaled: a legal product timer on a slow
/// host is not cut off by the watch (the sticky restart's bound is 1 s + PROC_START_TIMEOUT x m + 1 s: 32 s at x3, past 30 s).
const RESULT_STALL_BASE_MS: u64 = 30 * 1000;

/// Main.onConfigurationChanged's line for the live colour scheme (`--follow-desktop-theme` run only): after the marker the gate flips the fake portal from dark to light, so atld's watch reports it, the services change the
/// global configuration's night bits (UiModeManagerService.updateConfigurationLocked -> ActivityTaskManagerService.updateConfiguration) and the activity, declaring configChanges=uiMode, is told, not relaunched:
/// night mode stays AUTO (0), uiMode TYPE_NORMAL | NIGHT_NO = 0x11 = 17. Exactly one line: a relaunch or a second change would add one.
const LIVE_NIGHT: &str = "AtlTest: uimode-live: ";
const LIVE_NIGHT_WANT: &str = "type=1 night=0 config=17";
/// The fake portal's values (settings portal spec): 1 prefer dark (the run's start), 2 prefer light (the flip).
const PORTAL_DARK: u32 = 1;
const PORTAL_LIGHT: u32 = 2;

/// The awaited lines the log holds, of how many: the round trip's last line ([`PERMISSION_REQUEST`]), every Async row of [`judged_lines`], and with `live` (the run flips the fake portal) [`LIVE_NIGHT`].
fn awaited_logged(log: &str, live: bool) -> (usize, usize) {
    std::iter::once(PERMISSION_REQUEST)
        .chain(
            judged_lines()
                .filter(|l| l.timing == Timing::Async)
                .map(|l| l.prefix),
        )
        .chain(live.then_some(LIVE_NIGHT))
        .fold((0, 0), |(got, all), p| {
            (got + usize::from(log.contains(p)), all + 1)
        })
}

/// Whether the watch after the marker goes on: always within WINDOW_MS (a crash shows there), then while an awaited line is missing and the last progress (an awaited line arriving, or the
/// watch's start) is less than `stall` ago (the run's [`result_stall`]). `timed`: a [`ForegroundCase`] timer runs (the 30 s start timeout, then the ANR's delay): no step comes in between, so the watch waits it out.
fn watch_on(
    since_watch: Duration,
    since_progress: Duration,
    missing: bool,
    timed: bool,
    stall: Duration,
) -> bool {
    since_watch < Duration::from_millis(WINDOW_MS) || timed || (missing && since_progress < stall)
}
const FONT_TEXT: &str = "Handgloves";
/// Main.FONT_SIZE: at unitsPerEm every advance is whole pixels, so the comparison is exact; a font with another unitsPerEm fails the gate instead of being compared with rounding.
const FONT_SIZE: u16 = 2048;
/// What Main.onCreate logs before MARKER once the bridge-1 fixture (`libatl-jni-test.so`, an x86_64 bionic library) loaded: libnativeloader routed it to the NativeBridge core, whose guest linker loaded it.
const BRIDGE1: &str = "AtlTest: bridge1 loaded";
/// Main.bridge1Calls' lines: `AtlTest: bridge1 call <name> = <value>`.
const BRIDGE1_CALL: &str = "AtlTest: bridge1 call ";
/// (call, expected value), from the fixture's sources (xtask-harness/testdata/jni-test, AtlJniTest.java): `tlsCounter` is a `__thread` counter per thread (1, 2, untouched by threadSum's worker: 3, a fresh Java thread's own: 1); threadSum = 1 + .. + 100; errno ENOENT = 2; atl_jni_sibling.c's answer 42; RegisterNatives' `registeredAnswer` 7; `sigsegvRecover` 1 (guest handler + siglongjmp ran); `nullFieldRead` "caught" (ART's null check still first, guest handler installed); `jitUpCall` 8000000 (AtlJniTest.UP_CALLS up-calls into JIT-compiled jitWork; derivation there).
const BRIDGE1_CALLS: &[(&str, &str)] = &[
    ("tlsCounter#1", "1"),
    ("tlsCounter#2", "2"),
    ("threadSum", "5050"),
    ("tlsCounter#3", "3"),
    ("tlsCounterFreshThread", "1"),
    // atl_jni_test.c keyDtorDetach: destructor ran once; DetachCurrentThread and AttachCurrentThread both JNI_OK (0); return and pthread_exit endings
    ("keyDtorDetachReturn", "ran 1 rc 0 attach 0"),
    ("keyDtorDetachExit", "ran 1 rc 0 attach 0"),
    // mode 2: the destructor's own AttachCurrentThread JNI_OK (0, already attached) and GetVersion = JNI_VERSION_1_6 (0x10006 = 65542, ART's answer)
    (
        "keyDtorAttach",
        "ran 1 rc 0 attach 0 dtor-attach 0 version 65542",
    ),
    // atl_jni_test.c attachedExit: AttachCurrentThread JNI_OK (0), the thread dump over, the dead thread still in ART's list once, as on a device; its dump entry: [`attached_exit_why`]
    (ATTACHED_EXIT, "attach 0 dumped 1 listed 1"),
    // atl_jni_test.c nullString: GetStringUTFChars(null) answers NULL (ART's jni_internal.cc); the lines naming the answer: [`NULL_STRING_LINES`]
    ("nullString", "method 1 field 1"),
    ("errnoRoundTrip", "2"),
    ("cppThrowCatch", "1"),
    ("dlopenSibling", "42"),
    ("greet", "hello, bridge1"),
    ("callJavaAdd", "5"),
    ("registeredAnswer", "7"),
    // P5 JNI objects rows (atl_jni_test.c, AtlJniTest wrappers), values from the JNI specification and ART (src/aosp/art/runtime/jni/jni_internal.cc):
    // GetStringUTFChars always copies (isCopy 1); "é中" is 2 + 3 = 5 modified-UTF-8 bytes (c3a9 e4b8ad); GetStringChars of a movable string copies (1); GetStringRegion(1, 3) of "bridge1" = "rid"; GetStringCritical copies a compressed (ASCII, kUseStringCompression) string (1) and hands out an uncompressed one's own chars (0); NewString {'H','i'}
    (
        "stringChars",
        "utf bridge1 7 copy 1 wide 5 chars e9 4e2d copy 1 region rid c3a9e4b8ad critical b 1 wide e9 0 new Hi",
    ),
    // a movable int[] is copied (1); JNI_COMMIT copies back 11 and keeps the copy, JNI_ABORT then drops the 22; double {0.5} * 4 released with mode 0 = 2.0; bytes {0,0,0,1} with region {7,9} set sum to 17 through GetPrimitiveArrayCritical (ART: the array's own data, isCopy 0), whose write of 5 at [3] Java sees
    (
        "arrayElements",
        "int copy 1 region 11 2 3 double copy 1 critical copy 0 sum 17 len 4 java 11 2 3 2.0 [7, 9, 0, 5]",
    ),
    // NewDirectByteBuffer over the guest's 8 bytes {1..8}: same address back, capacity 8, Java reads [7] = 8; ByteBuffer.allocateDirect(16): capacity 16, the native write of 42 at [0] seen by Java
    ("directBuffer", "same 1 cap 8 16 java 1 get 8 42"),
    // (1, 0x100000002, 3, 2.5, -5, 1.25f) back as text; 0x100000002 * 3 + 1 = 12884901895; 2.5 * 2 + 1.25 = 6.25; mixLong(0x100000000, 2.5, 7) = 4294967296 + 25 + 7 through `...`, V and A
    (
        "wideArgs",
        "args 1 4294967298 3 2.500 -5 1.25 long 12884901895 double 6.25 var 4294967328 V 4294967328 A 4294967328",
    ),
    // ExceptionCheck 1 after ThrowNew, 0 after ExceptionClear; ExceptionOccurred an IllegalStateException, then null; the NewObject'ed exception thrown and pending across the native return
    ("exceptions", "caught check 1 0 occurred 1 null 1"),
    // MonitorEnter twice JNI_OK (0, reentrant), Thread.holdsLock true (1); MonitorExit twice 0, then false
    ("monitors", "enter 0 0 held 1 exit 0 0 held 0"),
    // GetObjectRefType: JNILocalRefType 1, JNIGlobalRefType 2, JNIWeakGlobalRefType 3 (jni.h); IsSameObject 1 1; PushLocalFrame 0, PopLocalFrame's result the same object (1); join("ab", 0x100000003, "obj") by CallStaticObjectMethodA; StringBuilder("x"/"y"/"z") by NewObject, NewObjectV, NewObjectA
    (
        "jniRefs",
        "types 1 2 3 same 1 1 frame 0 1 join ab4294967299obj new x y z",
    ),
    // a guest pthread: AttachCurrentThread JNI_OK (0), javaAdd(20, 22) = 42, DetachCurrentThread 0
    ("guestThreadAttach", "attach 0 add 42 detach 0"),
    ("sigsegvRecover", "1"),
    ("nullFieldRead", "caught"),
    ("jitUpCall", "8000000"),
    ("guestLog", "1"),
    // 10 (read_callback's guest callback ran once, on the caller's guest thread) + 1 (foreach's, every call): atl_jni_test.c propCallbacks
    ("propCallbacks", "11"),
    // GLES2 through the GL proxies: 64x64 pixels that equal the scene's geometry (jni-test atl_jni_test.c glesPbuffer)
    ("glesPbuffer", "4096"),
    // after glesPbuffer, the process maps libEGL_atl.so (a /proc/self/maps line naming it): the proxies reached the driver, not a stand-in
    ("driverMapped", "1"),
    // S3 guest ES1 (plan gs3 S3): es1Begin makes an EGL10 pbuffer and ES1 context on this thread, as Happy Jump's GLSurfaceView does; es1Pixels is 1 when the scene ran with no GL error, and its rows are judged by es1_pixels
    ("es1Begin", "true"),
    ("es1Version", "1"),
    ("es1Driver", "1"),
    ("es1Pixels", "1"),
    ("es1End", "true"),
    // C12 legacy fixture (AtlLegacyTest.java, atl_jni_legacy.cpp): seven values in order: 17 (fprintf "legacy-stdout 42\n"), 1 (_CTYPE_U of 'A'), 6 (strlen "abcdef"), 3 (strchr 'd' offset), 2 (strlen after strncpy "xy"), 2 (fpclassify(NAN) = FP_NAN 0x02), 2 (errno ENOENT after a failing open)
    ("legacyStdio", "17 1 6 3 2 2 2"),
    // new int(40) through operator new/delete, then the guarded static g_seed + 2
    ("legacyNew", "40 42"),
    // compress + uncompress of "123456789", then crc32 of the result: the CRC-32 check value 0xCBF43926 (3421780262)
    ("zRoundTrip", "3421780262"),
    // C3 asset probe (atl_jni_test.c assetProbe): the 70000-byte assets, stored and deflated, streamed to the same SHA-256 F; the tail after seek 1000: remaining 69000 and SHA-256 T; AAsset_getBuffer of the stored one: F; a missing name: NULL. F and T: sha256sum over the bytes of an awk generator (`asset_row_matches_the_generated_bytes` derives them again from write_assets' bytes)
    (
        "assetProbe",
        "stream b56c58471e5e93f1329a5878b818e0cd23ab1a59925a7dc2b1576063a9109955 deflated b56c58471e5e93f1329a5878b818e0cd23ab1a59925a7dc2b1576063a9109955 seek 69000 df8a2c0f36b885db9597fe5aa4d4776d7068707f53d44b45efb587c405b15f86 buffer b56c58471e5e93f1329a5878b818e0cd23ab1a59925a7dc2b1576063a9109955 missing null",
    ),
    // C3 bitmap probe (AtlJniTest.bitmapProbe, 3x2 ARGB_8888: RGBA bytes, stride 12, format 1, flags 0 = ANDROID_BITMAP_FLAGS_ALPHA_PREMUL in bitmap.h): red, green, blue / white, black, gray 0x80
    (
        "bitmapArgb8888",
        "info 3 2 12 1 0 bytes ff0000ff00ff00ff0000ffffffffffff000000ff808080ff",
    ),
    // C3 bitmap probe, 3x2 RGB_565 (stride 6, format 4, flags 1 = ANDROID_BITMAP_FLAGS_ALPHA_OPAQUE in bitmap.h: no alpha): red, green, blue / white, black, yellow, as little-endian 565 words
    (
        "bitmapRgb565",
        "info 3 2 6 4 1 bytes 00f8e0071f00ffff0000e0ff",
    ),
    // tr-first blockers 2-3 (atl_jni_test.c windowProbe, Main.probeSurface): a SurfaceTexture producer with setDefaultBufferSize(48, 32); width and height are BufferQueueProducer::query's mDefaultWidth/Height (Surface::query forwards NATIVE_WINDOW_WIDTH/HEIGHT), format 1 = BufferQueueCore's default PIXEL_FORMAT_RGBA_8888 (Surface.cpp: no mReqFormat yet)
    ("windowProbe", "window 48 32 1"),
    // G6b: the fixture library (DT_NEEDED libmediandk.so) loaded, so the guest found the libmediandk proxy; 1 = C's `f != NULL` for AMediaFormat_new (atl_jni_test.c mediandkLinked)
    ("mediandkLinked", "1"),
    // atl_jni_test.c mediaProbe: AOSP's WAV extractor over a guest AMediaDataSource yields the PCM, ReadAt filling its buffer by stores and (second thread) by pread; setOnFrameRenderedCallback and both AImageReader listener setters answer AMEDIA_OK (0); the image listener ran for a posted buffer. Red without the bindings: the setReadAt stub aborts the process
    (
        "mediaProbe",
        "media extract 1 1 codec 0 listeners 0 0 image 1",
    ),
    // aaudio-guest-route (atl_jni_test.c aaudioProbe): the guest's dlopen finds the libaaudio proxy; open, start, stop, close answer AAUDIO_OK (0, AAudio.h); the data callback ran AAUDIO_PROBE_CALLS times through its down shell, never on the caller's thread and with its own stream and user data (bad 0); getFramesWritten covers what the callbacks produced (frames 1). Red before the proxy: "aaudio dlopen null"
    (
        "aaudioProbe",
        "aaudio open 0 start 0 calls 1 frames 1 bad 0 stop 0 close 0",
    ),
    // the same in Angry Birds 2's FMOD shape (aaudioFloatProbe): AAUDIO_FORMAT_PCM_FLOAT stereo at 24000 Hz, a float track the flinger serves (flinger.rs mixer_format). Red with float refused: "aaudio open <negative AAudio error>"
    (
        "aaudioFloatProbe",
        "aaudio open 0 start 0 calls 1 frames 1 bad 0 stop 0 close 0",
    ),
    // atl_jni_test.c openmaxalProbe: the guest finds the libOpenMAXAL proxy; 3 functions and 41 IDs of libOpenMAXAL.map.txt, each ID wilhelm's (OpenSLES_IID.cpp). engine: XA_RESULT_SUCCESS, 6 interfaces (classes.cpp Engine_interfaces with USE_PROFILES=0: Object, DynamicInterfaceManagement, Engine, XAEngine, AndroidEffectCapabilities, XAVideoDecoderCapabilities), the 4th XA_IID_ENGINE, past the end XA_RESULT_PARAMETER_INVALID (2).
    // create: XA_RESULT_FEATURE_UNSUPPORTED (12) with a null engine (engine/maxal.rs), a null pEngine 2. Red before the proxy: "openmaxal dlopen null"
    (
        "openmaxalProbe",
        "openmaxal functions 3 iids 41 bad - engine 0 6 45c58f40 2 create 12 1 2",
    ),
    // atl_jni_test.c vulkanProbe: libvulkan.so by dlopen; 250 of the 251 libvulkan.map.txt symbols resolve, the one NBS's stub list lacks is vkGetImageSubresourceLayout2EXT (AOSP's libvulkan defines it nowhere). The stub HAL (api.cpp, driver.cpp, stubhal.cpp): version 1.4 (pinned release config: vulkan_1_4_instance_api ENABLED), 8 instance extensions (the loader's 7 plus VK_EXT_debug_report), 0 layers, vkCreateInstance VK_SUCCESS, 0 devices; a debug chain refused (-7) with a null handle (engine/vulkan.rs)
    (
        "vulkanProbe",
        "vulkan functions 250 bad vkGetImageSubresourceLayout2EXT version 0 4210688 ext 0 8 layers 0 0 create 0 instance 1 devices 0 0 proc 1 1 debug -7 1",
    ),
    // net-bp (engine/netdb.rs; atl_jni_test.c resolverProbe): getaddrinfo / freeaddrinfo / getnameinfo / gai_strerror through the bridge on both engines; the failures carry bionic's EAI_* codes (service 9, numerichost 8), the loop is 1000 lookups with every node freed; herr 1 = a failed gethostbyname left HOST_NOT_FOUND or TRY_AGAIN in the guest's h_errno
    (
        "resolverProbe",
        "numeric 1 passive 1 service 9 numerichost 8 text 1 loop 1000 list ok herr 1",
    ),
    // tr-first blocker 5 (atl_jni_test.c looperNow / looperArm / looperLater; engine/ndk.rs `call_mapped` hands the host a down shell for the guest callback): (a) one call, on the calling thread, pollOnce = ALOOPER_POLL_CALLBACK (-2, looper.h), no wrong user data; (b) the main Looper's later call of the callback a fresh thread registered: one call, on the main thread, which is not the arming one, no wrong user data
    ("looperNow", "now 1 1 -2 0"),
    ("looperArm", "armed"),
    ("looperLater", "later 1 1 1 0"),
    // candy-crush-next-blockers (atl_jni_test.c vsyncFrames; build.rs CALLBACKS `AChoreographer_vsyncCallback`): VSYNC_FRAMES (8) guest vsync callbacks on the main Looper, each re-posted from the previous one; frame times and preferred vsync ids strictly increasing, every timeline's deadline <= its presentation > frame time, presentations increasing (bad 0); median frame-time step within 25% of the display period Java reports (cadence 1). Red without the binding: the stub aborts the process
    ("vsyncFrames", "vsync 8 bad 0 cadence 1"),
];
/// Main.bridge1Calls' firstConfig row: `r=<r> g=<g> b=<b> a=<a> visual=<v>`, the first config eglChooseConfig lists for RGB 8 minimum on pbuffer surfaces (atl_jni_test.c firstConfig).
/// The driver orders the list as the host does, so the row is judged ([`first_config_why`]), not compared with a fixed line.
const FIRST_CONFIG: &str = "firstConfig";
/// The Android pixel formats (hardware/interfaces/graphics/common/aidl PixelFormat.aidl) the row's visual may be, all FIXED: RGBA_8888 0x1, RGBX_8888 0x2, RGB_565 0x4, RGBA_1010102 0x2B.
/// A driver lists only configs that map to an Android format (real Android drivers do the same). RGBA_FP16 (0x16) is out: the row's request omits EGL_COLOR_COMPONENT_TYPE_EXT, whose default is FIXED, so its first config is never a float one.
const FIXED_FORMATS: [i32; 4] = [0x1, 0x2, 0x4, 0x2B];
/// The line atl_jni_test.c `guestLog` writes through the guest's liblog, as the launcher's logdw receiver records it (`<W> liblog/<tag>: <text>`, log.rs `format`): priority, tag and text all checked.
/// ART's PrettyMethod / PrettyField of the two null answers atl_jni_test.c nullString passes on.
const NULL_STRING_LINES: [&str; 2] = [
    "java.lang.String atl.bridge1.testlib.AtlJniTest.nullName()",
    "java.lang.String atl.bridge1.testlib.AtlJniTest.nullField",
];
/// The fatal-signal report of the fault in atl_jni_test.c sigsegvRecover names that thread's path calls that answered NULL (ENOENT = 2).
const NULL_RETURN_LINES: [&str; 3] = [
    "atl-native-bridge: null return: fopen errno 2 path \"/atl-null-probe-fopen\"",
    "atl-native-bridge: null return: opendir errno 2 path \"/atl-null-probe-opendir\"",
    "atl-native-bridge: null return: realpath errno 2 path \"/atl-null-probe-realpath\"",
];
const GUEST_LOG: &str = " W liblog/AtlJniGuest: guest liblog 42";
/// The NativeBridge core's line at each thread's detach (atl-native-bridge engine/thread.rs `detach`): `attached A, detached D`. By the run's end every thread that ran guest code has exited except the main thread and, once a guest data source was closed, AOSP's `mediaCloser`.
const BRIDGE1_DETACH: &str = "atl-native-bridge: thread detached (attached ";
/// The log prefix of atl_jni_es1.c's lines, `row <y> <hex>` (RGBA bytes, row 0 first) and `version ...`: liblog writes ` W liblog/<tag>: <text>`, the tag `AtlEs1`.
const ES1_LOG: &str = "liblog/AtlEs1: ";
/// The C3 assets (game-support §2): `stored.bin` (aapt2 stores `.bin`: `-0 bin`) and `deflated.txt`, `ASSET_LEN` bytes each, byte i = (i*31+7) mod 251. The probe seeks to 1000 (atl_jni_test.c `ASSET_SEEK`).
const ASSET_LEN: usize = 70_000;
/// The bytes both assets hold.
fn asset_bytes() -> Vec<u8> {
    (0..ASSET_LEN).map(|i| ((i * 31 + 7) % 251) as u8).collect()
}
/// Writes the two assets into `dir`, which `Apk::build` packs as the APK's assets, and [`SKIP_ASSET`] naming the `deferred` calls when there are any (removed otherwise: `dir` outlives runs).
fn write_assets(dir: &Path, deferred: &[&str]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let bytes = asset_bytes();
    std::fs::write(dir.join("stored.bin"), &bytes)?;
    std::fs::write(dir.join("deflated.txt"), &bytes)?;
    let skip = dir.join(SKIP_ASSET);
    if deferred.is_empty() {
        if skip.exists() {
            std::fs::remove_file(&skip)?;
        }
    } else {
        std::fs::write(&skip, deferred.join("\n") + "\n")?;
    }
    Ok(())
}

/// Main's line value for a skipped call (Main.java `bridge1Call`).
const SKIPPED: &str = "skipped";
/// The asset naming the calls Main skips, one label a line (Main.java SKIP_ASSET); written only for a run with [`deferred`] calls.
const SKIP_ASSET: &str = "bridge1-skip.txt";
/// The [`BRIDGE1_CALLS`] labels the QEMU engine does not carry yet: C++ exceptions through the guest unwinder (cppThrowCatch), the null-field fault (nullFieldRead), the JIT up-call (jitUpCall), guest liblog / property callbacks (guestLog, propCallbacks), the EGL config list (FIRST_CONFIG), and the C12 legacy library (legacyStdio, legacyNew, zRoundTrip).
/// Each is skipped by Main and must log `skipped`.
const QEMU_DEFERRED: &[&str] = &[
    "cppThrowCatch",
    "nullFieldRead",
    "jitUpCall",
    "guestLog",
    "propCallbacks",
    FIRST_CONFIG,
    "legacyStdio",
    "legacyNew",
    "zRoundTrip",
];
/// Main.linkerNamespaces' lines: `AtlTest: ns <label> = <value>`.
const NS_LINE: &str = "AtlTest: ns ";
/// LN3 rows 1-3 (plan linker-namespaces LN3), as the pinned bionic linker words them for a modern (target SDK 36) app's classloader namespace `clns-<N>` (linker.cpp: `library "%s" not found`,
/// `library "%s" ("%s") needed or dlopened by "%s" is not accessible for the namespace "%s"`, a dependency's miss `... not found: needed by <requester> in namespace <ns>`): (label, fragments the value must
/// all hold). A native bare name is `not found` (the name is not in `clns`' search path nor shared from `default`); an existing private path is `not accessible`; `System.loadLibrary("cutils")` is a path
/// too, since BaseDexClassLoader.findLibrary searches `java.library.path` (the system lib dirs) after the app's and hands the found file to the linker; libatl_needs_private.so names its private
/// dependency and itself as requester. Public liblog/libz load (`ok`). Exact text past the fragments (install paths, the `N` of clns-N) is normalised away, as LN3 says.
const NS_ROWS: &[(&str, &[&str])] = &[
    (
        "loadLibraryPrivate",
        &[
            "threw java.lang.UnsatisfiedLinkError",
            "libcutils.so\" needed or dlopened by ",
            "is not accessible for the namespace \"clns-",
        ],
    ),
    (
        "loadPrivatePath",
        &[
            "threw java.lang.UnsatisfiedLinkError",
            "libcutils.so",
            "is not accessible for the namespace \"clns-",
        ],
    ),
    (
        "loadNeedsPrivate",
        &[
            "threw java.lang.UnsatisfiedLinkError",
            "\"libcutils.so\" not found: needed by ",
            "libatl_needs_private.so",
        ],
    ),
    (
        "dlopenPrivateName",
        &["null errno ", "\"libcutils.so\" not found"],
    ),
    (
        "dlopenPrivatePath",
        &[
            "null errno ",
            "libcutils.so",
            "is not accessible for the namespace \"clns-",
        ],
    ),
    ("dlopenPublicLog", &["ok"]),
    ("dlopenPublicZ", &["ok"]),
];
/// atl_needs_private.c's constructor line: present = the refused library was initialised.
const NEEDS_PRIVATE_MARKER: &str = "AtlNeedsPrivate: constructor ran";

/// Every [`NS_ROWS`] row whose line is missing or lacks a fragment (an `ok` row must be exactly `ok`), and the needs-private marker. `jni`: the bridge-1 fixture loaded (else its dlopen rows are not logged).
fn ns_failures(app: &str, jni: bool) -> Vec<String> {
    let got = |name: &str| {
        app.lines().find_map(|l| {
            let (_, r) = l.split_once(NS_LINE)?;
            let (n, v) = r.split_once(" = ")?;
            (n == name).then(|| v.trim_end().to_owned())
        })
    };
    let mut whys: Vec<String> = NS_ROWS
        .iter()
        .filter(|(name, _)| jni || !name.starts_with("dlopen"))
        .filter_map(|&(name, want)| match got(name) {
            Some(v) if want == ["ok"] && v == "ok" => None,
            Some(v) if want != ["ok"] && want.iter().all(|f| v.contains(f)) => None,
            other => Some(format!("ns {name}: want {want:?}, got {other:?}")),
        })
        .collect();
    if app.lines().any(|l| l.contains(NEEDS_PRIVATE_MARKER)) {
        whys.push(format!(
            "ns loadNeedsPrivate: {NEEDS_PRIVATE_MARKER:?} logged: the refused library was initialised"
        ));
    }
    whys
}

/// Main.logIdentity's line: `key=value` fields, space-separated.
const IDENTITY: &str = "AtlTest: identity ";

/// What the app process reports of its own width and ABIs (Main.logIdentity), against AOSP's rules for an app of fixture ISA `isa` (arches.toml `pointer_bits`, first `android_abis` entry `primary_abi`):
/// `Process.is64Bit()` = the ISA is 64-bit (a 32-bit app runs in a 32-bit zygote); `Build.CPU_ABI` / `CPU_ABI2` = entries 0 / 1 ("" when none) of `SUPPORTED_64_BIT_ABIS` or `SUPPORTED_32_BIT_ABIS` by that answer (Build.java:320-326);
/// `SUPPORTED_ABIS` (`ro.product.cpu.abilist`) holds the 64-bit and 32-bit lists, whatever the process width (board_config.mk: abilist = 64-bit + 32-bit ABIs); `primaryCpuAbi` the APK's ABI and `nativeLibraryDir` `.../lib/<isa>` (PackageManager's NativeLibraryHelper choice, VMRuntime.getInstructionSet).
/// `os.arch` is logged, not judged: AOSP takes it from `uname().machine` (libcore System.java) or the bridge's `getAppEnv` (libnativebridge `SetupEnvironment`), and neither the kernel's 32-bit answer nor a `getAppEnv` before Build's natives is settled here.
fn identity_failures(app: &str, isa: &str, pointer_bits: u32, primary_abi: &str) -> Vec<String> {
    let Some(line) = app
        .lines()
        .find_map(|l| l.split_once(IDENTITY).map(|(_, r)| r.trim_end()))
    else {
        return vec![format!("identity: no {IDENTITY:?} line")];
    };
    let field = |k: &str| {
        line.split(' ')
            .find_map(|f| f.strip_prefix(k)?.strip_prefix('='))
            .unwrap_or("<missing>")
    };
    let list = |k: &str| -> Vec<&str> { field(k).split(',').filter(|s| !s.is_empty()).collect() };
    let is64 = pointer_bits == 64;
    let width = if is64 { list("abis64") } else { list("abis32") };
    let want = [
        ("is64", is64.to_string()),
        ("cpu_abi", width.first().copied().unwrap_or("").to_owned()),
        ("cpu_abi2", width.get(1).copied().unwrap_or("").to_owned()),
        ("primary", primary_abi.to_owned()),
    ];
    let mut whys: Vec<String> = want
        .iter()
        .filter(|(k, v)| field(k) != v)
        .map(|(k, v)| format!("identity {k}: want {v}, got {} ({line})", field(k)))
        .collect();
    let mut all = list("abis");
    let mut both = [list("abis64"), list("abis32")].concat();
    all.sort_unstable();
    both.sort_unstable();
    if all != both || all.is_empty() {
        whys.push(format!("identity abis: want abis64 + abis32, got {line}"));
    }
    if !field("libdir").ends_with(&format!("/lib/{isa}")) {
        whys.push(format!("identity libdir: want .../lib/{isa}, got {line}"));
    }
    whys
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    /// The rows over the Linux-branch base's measured lines (LN7-2 red, x86_64 identity): every private load succeeded and the marker ran -> 5 rows + the marker fail; the public rows pass.
    #[test]
    fn ns_rows_fail_on_the_unenforced_base() {
        let red = "I AtlTest: ns loadLibraryPrivate = ok\nI AtlTest: ns loadPrivatePath = ok\nW AtlNeedsPrivate: constructor ran\nI AtlTest: ns loadNeedsPrivate = ok\nI AtlTest: ns dlopenPrivateName = ok\nI AtlTest: ns dlopenPrivatePath = ok\nI AtlTest: ns dlopenPublicLog = ok\nI AtlTest: ns dlopenPublicZ = ok\n";
        assert_eq!(ns_failures(red, true).len(), 6);
        let green = "I AtlTest: ns loadLibraryPrivate = threw java.lang.UnsatisfiedLinkError: dlopen failed: library \"/system/lib64/libcutils.so\" needed or dlopened by \"z\" is not accessible for the namespace \"clns-1\"\nI AtlTest: ns loadPrivatePath = threw java.lang.UnsatisfiedLinkError: dlopen failed: library \"/system/lib64/x86_64/libcutils.so\" needed or dlopened by \"x\" is not accessible for the namespace \"clns-1\"\nI AtlTest: ns loadNeedsPrivate = threw java.lang.UnsatisfiedLinkError: dlopen failed: library \"libcutils.so\" not found: needed by /data/app/p/lib/x86_64/libatl_needs_private.so in namespace clns-1\nI AtlTest: ns dlopenPrivateName = null errno 0 dlopen failed: library \"libcutils.so\" not found\nI AtlTest: ns dlopenPrivatePath = null errno 0 dlopen failed: library \"/system/lib64/x86_64/libcutils.so\" needed or dlopened by \"y\" is not accessible for the namespace \"clns-1\"\nI AtlTest: ns dlopenPublicLog = ok\nI AtlTest: ns dlopenPublicZ = ok\n";
        assert_eq!(ns_failures(green, true), Vec::<String>::new());
        // without the fixture class only the Java rows are judged
        let java_only: String = green
            .lines()
            .filter(|l| !l.contains("ns dlopen"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(ns_failures(&java_only, false), Vec::<String>::new());
    }

    /// An arm app on a 64-bit device with abilist64 "x86_64,arm64-v8a" and abilist32 "armeabi-v7a,armeabi" (hand-written, as board_config.mk builds them): a 32-bit process takes CPU_ABI / CPU_ABI2 from the 32-bit list (Build.java:320-326). The 64-bit answers -- what ART's own `is64Bit` gives without the launcher -- fail on is64, cpu_abi and cpu_abi2.
    #[test]
    fn a_32_bit_process_reports_the_32_bit_list() {
        let lists = "abis=x86_64,arm64-v8a,armeabi-v7a,armeabi abis32=armeabi-v7a,armeabi abis64=x86_64,arm64-v8a libdir=/data/app/p/lib/arm primary=armeabi-v7a os.arch=x86_64";
        let good =
            format!("I AtlTest: identity is64=false cpu_abi=armeabi-v7a cpu_abi2=armeabi {lists}");
        assert!(identity_failures(&good, "arm", 32, "armeabi-v7a").is_empty());
        let host =
            format!("I AtlTest: identity is64=true cpu_abi=x86_64 cpu_abi2=arm64-v8a {lists}");
        assert_eq!(identity_failures(&host, "arm", 32, "armeabi-v7a").len(), 3);
        assert_eq!(identity_failures("", "arm", 32, "armeabi-v7a").len(), 1);
    }
}

/// The diag key prefix of the bridge's refusals of a host pointer to a 32-bit guest (atl-native-bridge engine dispatch.rs `REFUSED_*`).
const ILP32_REFUSAL: &str = "native-bridge.ilp32-";
/// The bridge-1 calls a 32-bit guest carries (32-bit JNI objects: slice 1, the guest's JavaVM / JNIEnv in `JNI_OnLoad` with GetEnv, FindClass and RegisterNatives, and native methods answering an int; slice 2, variadic Call*Method: `callJavaAdd`, `jitUpCall`, then strings and arrays as window copies, direct buffers, jlong/jdouble, exceptions, monitors, references, NewObject*). Every other call of a 32-bit fixture is deferred until the slice that carries it (guest threads, the NDK rows).
const ILP32_CARRIED: &[&str] = &[
    "tlsCounter#1",
    "tlsCounter#2",
    "tlsCounter#3",
    "errnoRoundTrip",
    "dlopenSibling",
    "registeredAnswer",
    "callJavaAdd",
    "jitUpCall",
    "greet",
    "stringChars",
    "arrayElements",
    "directBuffer",
    "wideArgs",
    "exceptions",
    "monitors",
    "jniRefs",
    "guestThreadAttach",
];
/// The calls a run of fixture ISA `isa` (guest pointer width `pointer_bits`) on host `host` skips: none for the host's (identity), [`QEMU_DEFERRED`] for a foreign 64-bit one, all but [`ILP32_CARRIED`] for a 32-bit one.
fn deferred(isa: &str, host: &str, pointer_bits: u32) -> Vec<&'static str> {
    if isa == host {
        Vec::new()
    } else if pointer_bits == 32 {
        BRIDGE1_CALLS
            .iter()
            .map(|&(name, _)| name)
            .chain([FIRST_CONFIG, CPU_PROBE, CPUINFO_VIEW])
            .filter(|name| !ILP32_CARRIED.contains(name))
            .collect()
    } else {
        QEMU_DEFERRED.to_vec()
    }
}

/// atl_jni_test.c VSYNC_FRAMES: the frames vsyncFrames collects (7 steps).
const VSYNC_FRAMES: i64 = 8;
/// vsyncFrames' log line: `median step <m> ns, display period <p> ns, first <t0> last <t7> frames <n>` (frame times CLOCK_MONOTONIC ns, the samples' clock).
const VSYNC_LOG: &str = " AtlJniTest: vsyncFrames: ";
const VSYNC_WAIT: &str = "app-vsync-frames";

/// The vsyncFrames loop as logged. `took` = last - first frame time; `bound` = 7 steps at 5/4 of the period (the cadence band's upper edge: median x 4 <= period x 5).
#[derive(Debug, PartialEq, Eq)]
struct VsyncLoop {
    median: i64,
    period: i64,
    first: i64,
    last: i64,
    took: Duration,
    bound: Duration,
}

/// The loop of a vsyncFrames line that logged VSYNC_FRAMES frames. None: no such line, another frame count, period <= 0, or a clock going backwards.
fn vsync_loop(app: &str) -> Option<VsyncLoop> {
    let line = app
        .lines()
        .find_map(|l| l.split_once(VSYNC_LOG).map(|(_, rest)| rest))?;
    let num = |key: &str| value_after(line, key)?.parse::<i64>().ok();
    let (median, period) = (num("step ")?, num("period ")?);
    let (first, last) = (num("first ")?, num("last ")?);
    if num("frames ")? != VSYNC_FRAMES || period <= 0 || last < first {
        return None;
    }
    Some(VsyncLoop {
        median,
        period,
        first,
        last,
        took: Duration::from_nanos(u64::try_from(last - first).ok()?),
        bound: Duration::from_nanos(u64::try_from((VSYNC_FRAMES - 1) * period * 5 / 4).ok()?),
    })
}

/// vsyncFrames' slow cadence as its measured loop: Late over its first..last frame span when the value has no bad frame (`bad 0`: a bad frame is a fixture defect, not starvation) and the median step is over 5/4 of the period. The fast side (median under 3/4) and any other value stay Wrong (None).
fn vsync_late(l: &VsyncLoop, value: &str) -> Option<Measured> {
    let bad: i64 = value_after(value, "bad ")?.parse().ok()?;
    (bad == 0 && l.median * 4 > l.period * 5).then(|| Measured {
        wait: VSYNC_WAIT,
        why: format!(
            "bridge1 call vsyncFrames: {VSYNC_FRAMES} frames took {} ms, bound {} ms (median step {} ns, display period {} ns)",
            l.took.as_millis(),
            l.bound.as_millis(),
            l.median,
            l.period
        ),
        bound: l.bound,
        span: Some(Stamps::Mono(l.first, l.last)),
    })
}

/// Every bridge-1 call whose line is missing or wrong (a `deferred` label's line must be `skipped`), then the thread balance. vsyncFrames' slow cadence is a measured loop ([`vsync_late`]); the rest are wrong values.
fn bridge1_call_failures(
    app: &str,
    deferred: &[&str],
    foreign: bool,
    cpu: &Result<HostFacts, String>,
) -> Vec<RowMiss> {
    let got = |name: &str| {
        app.lines().find_map(|l| {
            let (_, r) = l.split_once(BRIDGE1_CALL)?;
            let (n, v) = r.split_once(" = ")?;
            (n == name).then(|| v.trim_end().to_owned())
        })
    };
    // recorded whenever the loop is logged, pass or fail: the need ledger learns its quiet pace
    let vsync = vsync_loop(app);
    if let Some(l) = &vsync {
        wait::record(VSYNC_WAIT, l.took, l.bound, None);
    }
    let mut rows: Vec<RowMiss> = BRIDGE1_CALLS
        .iter()
        .map(|&(name, want)| {
            (
                name,
                if deferred.contains(&name) {
                    SKIPPED
                } else {
                    want
                },
            )
        })
        .filter_map(|(name, want)| {
            let value = got(name);
            if value.as_deref() == Some(want) {
                return None;
            }
            if name == "vsyncFrames"
                && let Some(l) = &vsync
                && let Some(m) = value.as_deref().and_then(|v| vsync_late(l, v))
            {
                return Some(RowMiss::Late(m));
            }
            Some(RowMiss::Wrong(format!(
                "bridge1 call {name}: want {want}, got {value:?}"
            )))
        })
        .collect();
    let mut whys: Vec<String> = Vec::new();
    if deferred.contains(&FIRST_CONFIG) {
        if got(FIRST_CONFIG).as_deref() != Some(SKIPPED) {
            whys.push(format!(
                "bridge1 call {FIRST_CONFIG}: want {SKIPPED}, got {:?}",
                got(FIRST_CONFIG)
            ));
        }
    } else if let Some(why) = first_config_why(got(FIRST_CONFIG).as_deref()) {
        whys.push(format!("bridge1 call {FIRST_CONFIG}: {why}"));
    }
    // every carried call runs without the bridge refusing a host pointer to a 32-bit guest (engine dispatch.rs `report_refused`, keys `native-bridge.ilp32-*`): a JNI method's class or reference argument, a reference ART returned, the guest's env or vm
    if let Some(l) = app.lines().find(|l| l.contains(ILP32_REFUSAL)) {
        whys.push(format!("bridge1: a host pointer refused to the guest: {l}"));
    }
    // a deferred cpu row must log `skipped`, as every deferred row
    for name in [CPU_PROBE, CPUINFO_VIEW] {
        if deferred.contains(&name) && got(name).as_deref() != Some(SKIPPED) {
            whys.push(format!(
                "bridge1 call {name}: want {SKIPPED}, got {:?}",
                got(name)
            ));
        }
    }
    match cpu {
        _ if deferred.contains(&CPU_PROBE) => {}
        Ok(cpu) => {
            if let Some(why) = cpu_probe_why(got(CPU_PROBE).as_deref(), foreign, cpu) {
                whys.push(format!("bridge1 call {CPU_PROBE}: {why}"));
            }
        }
        Err(e) => whys.push(format!(
            "bridge1 call {CPU_PROBE}: the host's CPU facts: {e}"
        )),
    }
    let host_word = cpuinfo_features(cpu.as_ref().map_or("", |c| c.cpuinfo.as_str()));
    if !deferred.contains(&CPUINFO_VIEW)
        && let Some(why) = cpuinfo_view_why(got(CPUINFO_VIEW).as_deref(), foreign, host_word)
    {
        whys.push(format!("bridge1 call {CPUINFO_VIEW}: {why}"));
    }
    if app.contains("called unimplemented OpenGL ES API") {
        whys.push("GL: the front reports an unimplemented OpenGL ES API call".to_owned());
    }
    if !deferred.contains(&"guestLog") && !app.lines().any(|l| l.ends_with(GUEST_LOG)) {
        whys.push(format!("guest liblog: no line ending {GUEST_LOG:?}"));
    }
    if !deferred.contains(&"sigsegvRecover") {
        for want in NULL_RETURN_LINES {
            if !app.lines().any(|l| l.ends_with(want)) {
                whys.push(format!("null path return: no line ending {want:?}"));
            }
        }
    }
    if !deferred.contains(&"nullString") {
        for member in NULL_STRING_LINES {
            let want = format!(
                "ATL jni: thread \"atl-null-string\": GetStringUTFChars(null jstring); last null answer of this thread: {member} (count 1)"
            );
            if !app.lines().any(|l| l.ends_with(&want)) {
                whys.push(format!("null jstring: no line ending {want:?}"));
            }
        }
    }
    if !deferred.contains(&ATTACHED_EXIT)
        && let Some(why) = attached_exit_why(app)
    {
        whys.push(format!("bridge1 call {ATTACHED_EXIT}: {why}"));
    }
    let last = app.lines().rev().find_map(|l| l.split_once(BRIDGE1_DETACH));
    let balance = last.and_then(|(_, r)| {
        let (a, d) = r
            .trim_end()
            .trim_end_matches(')')
            .split_once(", detached ")?;
        Some((a.parse::<u32>().ok()?, d.parse::<u32>().ok()?))
    });
    // the main thread; after mediaProbe also AOSP's `mediaCloser` (RemoteMediaExtractor.cpp: one per process, never ends), which runs the guest data source's close callback
    let live = 1 + u32::from(!deferred.contains(&"mediaProbe"));
    match balance {
        Some((a, d)) if a == d + live => {}
        // no row that starts a thread ran (a 32-bit fixture defers them), so no thread detached
        None if deferred.contains(&"tlsCounterFreshThread") && deferred.contains(&"threadSum") => {}
        other => whys.push(format!(
            "bridge1 threads: want attached = detached + {live} (threads that never end), got {other:?}"
        )),
    }
    rows.extend(whys.into_iter().map(RowMiss::Wrong));
    rows
}
/// Main.bridge1Calls' attachedExit row (atl_jni_test.c attachedExit).
const ATTACHED_EXIT: &str = "attachedExit";
/// What the row's thread dump lacks: a dump written to its end (`----- pid` .. `----- end`, ART's SignalCatcher) that lists the ended thread, by the name it attached under and in state Native, where it ended.
fn attached_exit_why(app: &str) -> Option<String> {
    let dump: Vec<&str> = app
        .lines()
        .skip_while(|l| !l.contains("----- pid "))
        .collect();
    let Some(end) = dump.iter().position(|l| l.contains("----- end ")) else {
        return Some("no thread dump written to its end".to_owned());
    };
    let Some(thread) = dump[..end]
        .iter()
        .find(|l| l.contains("\"atl-left-attached\" prio="))
    else {
        return Some("the thread dump lacks the ended thread".to_owned());
    };
    (!thread.trim_end().ends_with(" Native"))
        .then(|| format!("the ended thread is dumped as {thread:?}, want state Native"))
}

/// Main.bridge1Calls' cpuProbe row (atl_jni_test.c cpuProbe): `conf C onln O affinity A java J cpuinfo P features F`, judged by [`cpu_probe_why`] against this host's own answers.
const CPU_PROBE: &str = "cpuProbe";
/// The host CPU lists an app's counts must equal: Android lets every domain read the whole dir (sepolicy domain.te `r_dir_file(domain, sysfs_devices_system_cpu)`).
const CPU_POSSIBLE: &str = "/sys/devices/system/cpu/possible";
const CPU_ONLINE: &str = "/sys/devices/system/cpu/online";

/// The run host's answers the cpuProbe / cpuinfoView / timezone rows are judged against: CPU counts, /proc/cpuinfo and time zone of the machine atld ran on.
struct HostFacts {
    /// [`CPU_POSSIBLE`]'s count
    possible: usize,
    /// [`CPU_ONLINE`]'s count
    online: usize,
    /// CPUs in the affinity mask atld inherits
    affinity: usize,
    /// /proc/cpuinfo text
    cpuinfo: String,
    /// [`ZONE_SH`]'s output: zone id, then its TZif footer
    zone: String,
}

use crate::remote::{CPU_INFO, HOST_FACTS, ZONE_SH};

impl HostFacts {
    /// This host's own answers (a local run: the app inherits atld's affinity and environment, which inherit the gate's).
    fn here() -> Result<Self, String> {
        let read = |p: &str| std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"));
        let count =
            |p: &str| cpu_list_count(&read(p)?).ok_or_else(|| format!("{p} does not parse"));
        let set = rustix::thread::sched_getaffinity(None)
            .map_err(|e| format!("the gate's own sched_getaffinity: {e}"))?;
        Ok(Self {
            possible: count(CPU_POSSIBLE)?,
            online: count(CPU_ONLINE)?,
            affinity: (0..rustix::thread::CpuSet::MAX_CPU)
                .filter(|&i| set.is_set(i))
                .count(),
            cpuinfo: read("/proc/cpuinfo")?,
            zone: std::process::Command::new("sh")
                .args(["-c", ZONE_SH])
                .output()
                .map_err(|e| format!("sh -c ZONE_SH: {e}"))
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())?,
        })
    }

    /// The target's answers a remote run brought back in `scratch`.
    fn of_remote(scratch: &Path) -> Result<Self, String> {
        let read = |n: &str| {
            let p = scratch.join(n);
            std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))
        };
        let facts = read(HOST_FACTS)?;
        let mut lines = facts.lines();
        let mut next = |what: &str, parse: fn(&str) -> Option<usize>| {
            lines
                .next()
                .and_then(parse)
                .ok_or_else(|| format!("{HOST_FACTS}: no {what} line"))
        };
        Ok(Self {
            possible: next("possible", cpu_list_count)?,
            online: next("online", cpu_list_count)?,
            affinity: next("nproc", |l| l.trim().parse().ok())?,
            cpuinfo: read(CPU_INFO)?,
            zone: lines.collect::<Vec<_>>().join("\n"),
        })
    }

    /// The timezone row this host must show: `id=<zone> raw=<ms>`, raw = the footer's standard offset (POSIX TZ: `std offset ...`, offset `[+-]hh[:mm[:ss]]` west of Greenwich, so negated), as libcore's getRawOffset.
    fn zone_want(&self) -> Result<String, String> {
        let mut lines = self.zone.lines();
        let (Some(id), Some(footer)) = (lines.next(), lines.next()) else {
            return Err(format!(
                "zone facts: want id and footer lines, got {:?}",
                self.zone
            ));
        };
        let raw = posix_std_offset_s(footer)
            .ok_or_else(|| format!("zone facts: footer {footer:?} does not parse"))?;
        Ok(format!("id={id} raw={}", -raw * 1000))
    }
}

/// The std offset (seconds, positive west) of a POSIX TZ string (XBD 8.3): std a `<...>` quoted name or 3+ letters, then `[+-]hh[:mm[:ss]]`. None when it does not parse.
fn posix_std_offset_s(tz: &str) -> Option<i64> {
    let rest = match tz.strip_prefix('<') {
        Some(q) => q.split_once('>')?.1,
        None => tz.trim_start_matches(|c: char| c.is_ascii_alphabetic()),
    };
    let (sign, rest) = match rest.as_bytes().first()? {
        b'-' => (-1, &rest[1..]),
        b'+' => (1, &rest[1..]),
        _ => (1, rest),
    };
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != ':')
        .unwrap_or(rest.len());
    let mut secs = 0;
    let mut scale = 3600;
    for part in rest[..end].split(':') {
        if part.is_empty() || scale == 0 {
            return None;
        }
        secs += part.parse::<i64>().ok()? * scale;
        scale /= 60;
    }
    Some(sign * secs)
}

/// The number of CPUs a kernel cpu list names (Documentation/admin-guide/cputopology.rst: `0-3,8,10-11`); None when it does not parse.
fn cpu_list_count(list: &str) -> Option<usize> {
    list.trim().split(',').try_fold(0, |n, part| {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.parse().ok()?, b.parse().ok()?);
        (b >= a).then(|| n + b - a + 1)
    })
}

/// The features word of a /proc/cpuinfo text, by the fixture's rule: "asimd" from a `Features` line, "sse2" from a `flags` line, else "none".
fn cpuinfo_features(text: &str) -> &'static str {
    let mut word = "none";
    for line in text.lines() {
        let words = || {
            line.split_once(':')
                .map(|(_, w)| w.split_whitespace())
                .into_iter()
                .flatten()
        };
        if line.starts_with("Features") && words().any(|w| w == "asimd") {
            word = "asimd";
        } else if line.starts_with("flags") && words().any(|w| w == "sse2") {
            word = "sse2";
        }
    }
    word
}

/// The cpuProbe row's judge. Each count must equal the host's answer to the same question: conf the possible list, onln, java and the cpuinfo `processor` lines the online list, affinity this process's affinity mask (the app inherits atld's, which inherits the gate's).
/// features: an identity guest sees the host's own cpuinfo (the host's word); a foreign guest (`foreign`, QEMU) must see its own ISA's, so a word that is neither the host's nor "none". `None`: the row passes.
fn cpu_probe_why(value: Option<&str>, foreign: bool, cpu: &HostFacts) -> Option<String> {
    let Some(value) = value else {
        return Some("no line".to_owned());
    };
    let HostFacts {
        possible,
        online,
        affinity,
        ref cpuinfo,
        ..
    } = *cpu;
    let host_word = cpuinfo_features(cpuinfo);
    let fields: BTreeMap<&str, &str> = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .chunks(2)
        .filter_map(|c| Some((*c.first()?, *c.get(1)?)))
        .collect();
    let want = [
        ("conf", possible),
        ("onln", online),
        ("java", online),
        ("cpuinfo", online),
        ("affinity", affinity),
    ];
    let mut wrong: Vec<String> = want
        .iter()
        .filter(|&&(k, n)| fields.get(k).and_then(|v| v.parse::<usize>().ok()) != Some(n))
        .map(|&(k, n)| format!("{k} want {n}"))
        .collect();
    let features = fields.get("features").copied().unwrap_or("missing");
    let features_ok = if foreign {
        features != host_word && features != "none" && features != "missing"
    } else {
        features == host_word
    };
    if !features_ok {
        wrong.push(format!(
            "features {features:?}: want {} (host's is {host_word:?})",
            if foreign {
                "the guest ISA's own word"
            } else {
                "the host's"
            }
        ));
    }
    (!wrong.is_empty()).then(|| format!("{value:?}: {}", wrong.join(", ")))
}

/// Main.bridge1Calls' cpuinfoView row (atl_jni_test.c cpuinfoView): `same features W` or `differs java J guest G bytes A/B`.
const CPUINFO_VIEW: &str = "cpuinfoView";

/// The cpuinfoView row's judge: Java and the app's native code must read one /proc/cpuinfo (on a device the bridge's cpuinfo.<isa>.txt is bound over it), the native code's own ISA's: a foreign guest's word is neither
/// `host_word` nor "none" (atld's guest cpuinfo bound for Java), an identity guest's is the host's. `None`: the row passes.
fn cpuinfo_view_why(value: Option<&str>, foreign: bool, host_word: &str) -> Option<String> {
    let Some(value) = value else {
        return Some("no line".to_owned());
    };
    let ok = match value.strip_prefix("same features ") {
        Some(w) if foreign => w != host_word && w != "none",
        Some(w) => w == host_word,
        None => false,
    };
    (!ok).then(|| {
        format!(
            "{value:?}: want `same features <{}>` (host's word {host_word:?})",
            if foreign {
                "the guest ISA's word"
            } else {
                "the host's word"
            }
        )
    })
}

/// The firstConfig row's judge: its visual (EGL_NATIVE_VISUAL_ID) must be one of [`FIXED_FORMATS`]. The sizes sit in the reason, so a failure shows which config came first. `None`: the row passes.
fn first_config_why(value: Option<&str>) -> Option<String> {
    let Some(value) = value else {
        return Some("no line".to_owned());
    };
    let visual = value
        .split_whitespace()
        .find_map(|w| w.strip_prefix("visual="))
        .and_then(|v| v.parse::<i32>().ok());
    match visual {
        Some(v) if FIXED_FORMATS.contains(&v) => None,
        _ => Some(format!(
            "{value:?}: visual {visual:?}, want one of {FIXED_FORMATS:?}"
        )),
    }
}
/// The ES1 scene's pixels: the `row <y> <hex>` lines of the app log, judged by the scene's model (gl_scene.rs `judge`). Ok: the pixels compared.
fn es1_pixels(app: &str, scene: &Scene) -> Result<usize, String> {
    let mut rows = BTreeMap::new();
    for text in app
        .lines()
        .filter_map(|l| l.split_once(ES1_LOG).map(|(_, t)| t))
    {
        let Some(row) = text.strip_prefix("row ") else {
            continue;
        };
        let (y, hex) = row
            .split_once(' ')
            .ok_or_else(|| format!("row line without pixels: {text}"))?;
        let y: usize = y.parse().map_err(|e| format!("row number {y:?}: {e}"))?;
        if rows.insert(y, hex.trim_end().to_owned()).is_some() {
            return Err(format!("row {y} logged twice"));
        }
    }
    match scene.judge(&rows) {
        Ok(Judged::Match(n)) => Ok(n),
        Ok(Judged::Mismatch(why)) => Err(why),
        Ok(Judged::Missing(why)) => Err(format!("no readback: {why}")),
        Err(e) => Err(format!("{e:#}")),
    }
}
/// How long a cold start may take: ART without a boot image interprets framework.jar's class initialisation (the parcel stage's runs take seconds); 180 s for a loaded machine.
const LIMIT: Duration = Duration::from_secs(180);
/// App log lines shown on failure.
const TAIL: usize = 40;
fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// The fonts line against the pinned fonts' tables: one reason per mismatch.
fn font_check(layout: &Layout, line: Option<&str>) -> Result<Vec<String>> {
    let Some(line) = line else {
        return Ok(vec!["no fonts line".into()]);
    };
    let mut whys = Vec::new();
    for (key, font) in [
        ("default", test_fonts::ROBOTO),
        ("monospace", test_fonts::MONO),
    ] {
        let (want, upem) = test_fonts::advance(&test_fonts::file(layout, font), FONT_TEXT)?;
        if upem != FONT_SIZE {
            whys.push(format!(
                "{}: unitsPerEm {upem}, the fixture measures at {FONT_SIZE}",
                font.1
            ));
            continue;
        }
        let got = line
            .split_whitespace()
            .find_map(|w| w.strip_prefix(&format!("{key}=")))
            .and_then(|v| v.parse::<f32>().ok());
        if got != Some(want as f32) {
            whys.push(format!(
                "{key}: advance {got:?}, want {want} ({} hmtx)",
                font.1
            ));
        }
    }
    Ok(whys)
}

/// Whether a media.player lookup was logged between Happy Jump's first and last MediaPlayer line: its steps run in that window, and the media.player probe starts after it.
fn mediaplayer_looked_up(app: &str) -> bool {
    let lines: Vec<&str> = app.lines().collect();
    let first = lines.iter().position(|l| l.contains(MEDIAPLAYER));
    let last = lines.iter().rposition(|l| l.contains(MEDIAPLAYER));
    match (first, last) {
        (Some(first), Some(last)) => lines[first..=last]
            .iter()
            .any(|l| l.contains("media.player")),
        _ => false,
    }
}

/// Main.mediaPlayerOpenPair's lines: the probe must have run (a `pair` line), a throwing step is a failure, and the app log holds no VINTF_RACE line.
fn mediaplayer_open_failures(app: &str) -> Vec<String> {
    let mut why = Vec::new();
    let mut ran = false;
    for r in app
        .lines()
        .filter_map(|l| l.split_once(MEDIA_OPEN).map(|(_, r)| r.trim_end()))
    {
        if r.starts_with("pair ") {
            ran = true;
        } else {
            why.push(format!("mediaplayer-open: a step threw: {r}"));
        }
    }
    if !ran {
        why.push("mediaplayer-open: no pair line, the probe did not run".to_owned());
    }
    let races = app.matches(VINTF_RACE).count();
    if races > 0 {
        why.push(format!(
            "mediaplayer-open: {races} \"{VINTF_RACE}\" lines in the app log"
        ));
    }
    why
}

/// Main.onCreate's MediaPlayer lines in order, joined: `new ok; setLooping ok; ...`.
fn mediaplayer_steps(app: &str) -> String {
    app.lines()
        .filter_map(|l| l.split_once(MEDIAPLAYER).map(|(_, r)| r.trim_end()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The MediaPlayer lines against PLAYER_STEPS: one reason per step whose line is missing or does not start with what the sequence must print.
fn player_failures(app: &str) -> Vec<String> {
    PLAYER_STEPS
        .iter()
        .filter_map(|&(step, want)| {
            let got = app.lines().find_map(|l| {
                let (_, r) = l.split_once(MEDIAPLAYER)?;
                let r = r.strip_prefix(step)?.strip_prefix(' ')?;
                Some(r.trim_end().to_owned())
            });
            match got {
                Some(r) if r.starts_with(want) => None,
                other => Some(format!("mediaplayer {step}: want {want}, got {other:?}")),
            }
        })
        .collect()
}

/// One `round <i> ok <ms> ms [t0=<ns> t1=<ns>]` line: (i, ms, the CLOCK_MONOTONIC stamps around the timed call when logged).
fn round_ok(line: &str) -> Option<(usize, u64, Option<Stamps>)> {
    let (n, rest) = line.strip_prefix("round ")?.split_once(" ok ")?;
    let (ms, stamps) = rest.split_once(" ms").unwrap_or((rest, ""));
    let stamp = |key: &str| {
        stamps
            .split_whitespace()
            .find_map(|w| w.strip_prefix(key)?.parse::<i64>().ok())
    };
    let span = stamp("t0=")
        .zip(stamp("t1="))
        .map(|(t0, t1)| Stamps::Mono(t0, t1));
    Some((n.parse().ok()?, ms.parse().ok()?, span))
}

/// The rounds of a Main probe (`prefix` = its line prefix): round i must log `round <i> ok <ms> ms` in order, within `bound_ms`. A round over the bound still counts as done (one slow
/// round is one fault, not a cascade) and is `Late` on `wait` over its logged t0..t1 (none logged: no span, judged); each round's ms is recorded on `wait`. A round whose step threw names
/// that step's throwable; `no answer` (joinProbe's rounds x bound, no start stamp) names the round a reset never returned; a probe short of `rounds` names where it stopped: all Wrong.
fn round_failures(
    app: &str,
    prefix: &str,
    wait: &'static str,
    rounds: usize,
    bound_ms: u64,
) -> Vec<RowMiss> {
    let name = prefix.trim_end().trim_end_matches(':');
    let bound = Duration::from_millis(bound_ms);
    let mut rows = Vec::new();
    let mut done = 0;
    for line in app
        .lines()
        .filter_map(|l| l.split_once(prefix).map(|(_, r)| r.trim_end()))
    {
        match round_ok(line) {
            Some((n, ms, span)) if n == done => {
                done += 1;
                wait::record(wait, Duration::from_millis(ms), bound, None);
                if ms > bound_ms {
                    rows.push(RowMiss::Late(Measured {
                        wait,
                        why: format!("{name}: round {n} took {ms} ms, bound {bound_ms} ms"),
                        bound,
                        span,
                    }));
                }
            }
            _ if line.starts_with("no answer") => rows.push(RowMiss::Wrong(format!(
                "{name}: {line}: round {done} never returned"
            ))),
            _ => rows.push(RowMiss::Wrong(format!(
                "{name}: {line:?}: want round {done} ok"
            ))),
        }
    }
    if done != rounds {
        rows.push(RowMiss::Wrong(format!(
            "{name}: {done} of {rounds} rounds ok"
        )));
    }
    rows
}

/// A name the fixture looks up that nobody serves: Main.nullServices asks getSystemService("vrmanager") (a VR device service, never served on a desktop) among every SystemServiceRegistry name, and its fetcher
/// gets null from servicemanager. The day the services serve it, this row goes red by design (the plan break): move it to another unserved name of NULL_SERVICES.
const UNSERVED_NAME: &str = "vrmanager";

/// The service-miss row: servicemanager's log counts the app's (uid from FIRST_APPLICATION_UID) null lookup of [`UNSERVED_NAME`], which only the patched servicemanager reports and atld counts.
fn service_miss_failures(servicemanager: &str) -> Vec<String> {
    let want = format!("{UNSERVED_NAME} uid=1");
    let counted = counters(servicemanager).iter().any(|c| {
        c.outcome == atl_diag::SERVICE_MISS
            && c.api.starts_with(&want)
            && c.api.ends_with(" (not published)")
    });
    if counted {
        vec![]
    } else {
        vec![format!(
            "service-miss: servicemanager's log holds no `{} {UNSERVED_NAME} uid=<app> (not published)`",
            atl_diag::SERVICE_MISS
        )]
    }
}

/// The web-process row: no line of the shim's failure (atl_broker::webspawn::SHIM_FAILED, written to the app's stderr = the app log) -> None; else how many and the first, which carries the broker's reason.
fn web_spawn_failure(app: &str) -> Option<String> {
    let mut failed = app.lines().filter_map(|l| {
        l.find(atl_broker::webspawn::SHIM_FAILED)
            .map(|i| l[i..].to_owned())
    });
    let first = failed.next()?;
    Some(format!(
        "web-process starts: {} failed, first {first:?}",
        1 + failed.count()
    ))
}

/// Main.java resultToSecurity's line, and what it must read: the services' SecurityException reached the app.
const RESULT_TO_SECURITY: &str = "AtlTest: result-to-security ";
const RESULT_TO_SECURITY_WANT: &str = "threw SecurityException";
/// The key the reply hook counts that refusal under (atl-diag `binder_reply`: outcome `exception:SECURITY`, api `<Interface>.<method>`).
const SECURITY_OUTCOME: &str = "exception:SECURITY";
const START_ACTIVITY_API: &str = "IActivityTaskManager.startActivity";

/// The resultTo refusal row (plan diagnostics-f4 D3): the app's line says it threw SecurityException and the services counted `exception:SECURITY` for startActivity at least once
/// (a lower bound until the services exit cleanly: the fixture makes one such call, and no other call of the run is refused that way).
fn result_to_security_failures(app: &str, services: &str) -> Vec<String> {
    let mut whys = Vec::new();
    let got = app
        .lines()
        .find_map(|l| l.split_once(RESULT_TO_SECURITY).map(|(_, r)| r.trim_end()));
    if got != Some(RESULT_TO_SECURITY_WANT) {
        whys.push(format!(
            "result-to-security: want {RESULT_TO_SECURITY_WANT:?}, got {got:?}"
        ));
    }
    let counted = counters(services)
        .iter()
        .any(|c| c.outcome == SECURITY_OUTCOME && c.api == START_ACTIVITY_API && c.count > 0);
    if !counted {
        whys.push(format!("result-to-security: no `{SECURITY_OUTCOME} {START_ACTIVITY_API}` count in the services log"));
    }
    whys
}

const DEX_LOAD_API: &str = "IPackageManager.notifyDexLoad";

/// Every app's startup dex-load report (DexLoadReporter, a non-empty classLoaderContextMap through the generated Proxy's typed Map) reached PackageService's handler: it counts
/// `answered IPackageManager.notifyDexLoad (not recorded)`. A map the codec cannot decode never reaches the handler (refused-parcel + status:BAD_VALUE instead).
fn dex_load_failures(services: &str) -> Vec<String> {
    let counted = counters(services)
        .iter()
        .any(|c| c.outcome == atl_diag::ANSWERED && c.api.starts_with(DEX_LOAD_API) && c.count > 0);
    if counted {
        Vec::new()
    } else {
        vec![format!(
            "dex-load: no `{} {DEX_LOAD_API}` count in the services log",
            atl_diag::ANSWERED
        )]
    }
}

/// Main.drawingCache: `drawing-cache app=<bytes> real=<w>x<h>`. The application context's resources carry the global configuration, whose maxBounds is the display
/// (DisplayContent.computeScreenConfiguration:2486-2488), and ViewConfiguration's limit is 4 x maxBounds area (ViewConfiguration.java:485, ARGB_8888 bytes): so 4 x w x h of the real size.
const DRAWING_CACHE: &str = "AtlTest: drawing-cache ";

fn drawing_cache_failures(app: &str) -> Vec<String> {
    let Some(rest) = app
        .lines()
        .find_map(|l| l.split_once(DRAWING_CACHE).map(|(_, r)| r.trim_end()))
    else {
        return vec![format!("drawing-cache: no {DRAWING_CACHE:?} line")];
    };
    let parsed = rest.split_once(" real=").and_then(|(app, real)| {
        let bytes: i64 = app.strip_prefix("app=")?.parse().ok()?;
        let (w, h) = real.split_once('x')?;
        Some((bytes, w.parse::<i64>().ok()?, h.parse::<i64>().ok()?))
    });
    match parsed {
        Some((bytes, w, h)) if w > 0 && h > 0 && bytes == 4 * w * h => Vec::new(),
        Some((bytes, w, h)) => vec![format!(
            "drawing-cache: application context limit {bytes}, want 4 x {w} x {h} (maxBounds = the display)"
        )],
        None => vec![format!("drawing-cache: unreadable {rest:?}")],
    }
}

/// The round trip's lines against what Main.java and ResultChild.java log, one reason per missing or wrong line. The child's result carries its code and extra. Main's first
/// result or resume after the child finished is that result: a pending result goes out before the resume (ActivityResultItem, TaskFragment.java:1665-1693). The self-start's
/// cancel comes before its new intent (ActivityStarter.java:2469).
/// The permission request's answer (Main.onNewIntent) for the run's switch: the grant the default makes (`[0]`), or AOSP's dismissal with the switch off (`[-1]`).
/// Judged apart from [`result_failures`]: the round trip's lines do not depend on the switch.
fn permission_failures(app: &str, grant: bool) -> Vec<String> {
    let want = permission_want(grant);
    let permission = app
        .lines()
        .find_map(|l| l.split_once(PERMISSION_REQUEST).map(|(_, r)| r.trim_end()));
    if permission == Some(want) {
        return Vec::new();
    }
    vec![format!(
        "permission request: want {want:?}, got {permission:?}"
    )]
}

/// The permission request's expected line for the run's switch ([`permission_failures`]); also the pass line's text.
fn permission_want(grant: bool) -> &'static str {
    if grant {
        PERMISSION_GRANTED_BY_DEFAULT
    } else {
        PERMISSION_DISMISSED
    }
}

fn result_failures(app: &str) -> Vec<String> {
    let lines: Vec<&str> = app.lines().collect();
    let results: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| l.split_once(RESULT).map(|(_, r)| (i, r.trim_end())))
        .collect();
    let line_of = |prefix: &str| results.iter().copied().find(|(_, r)| r.starts_with(prefix));
    let mut whys = Vec::new();
    let child = line_of("request=7 ");
    if child.map(|(_, r)| r) != Some(RESULT_CHILD) {
        whys.push(format!(
            "result 7: want {RESULT_CHILD:?}, got {:?}",
            child.map(|(_, r)| r)
        ));
    }
    if let (Some((at, _)), Some(done)) = (
        child,
        lines.iter().position(|l| l.contains(CHILD_FINISHING)),
    ) {
        let first = lines
            .iter()
            .enumerate()
            .skip(done + 1)
            .find(|(_, l)| l.contains(RESULT) || l.contains(MAIN_RESUMED))
            .map(|(i, _)| i);
        if first != Some(at) {
            whys.push(format!(
                "result 7 (line {at}) is not Main's first result or resume after the child finished (line {first:?})"
            ));
        }
    }
    let cancel = line_of("request=9 ");
    if cancel.map(|(_, r)| r) != Some(RESULT_CANCELED) {
        whys.push(format!(
            "result 9: want {RESULT_CANCELED:?}, got {:?}",
            cancel.map(|(_, r)| r)
        ));
    }
    match (
        cancel,
        lines.iter().position(|l| l.contains(MAIN_NEW_INTENT)),
    ) {
        (Some((c, _)), Some(i)) if c > i => whys.push(format!(
            "result 9 (line {c}) comes after the new intent (line {i})"
        )),
        (_, None) => whys.push(format!("main new intent: no {MAIN_NEW_INTENT:?} line")),
        _ => {}
    }
    for (prefix, want) in [
        (CALLING, CALLING_MAIN),
        (IMPLICIT_NONE, IMPLICIT_NONE_THROWS),
    ] {
        let got = app
            .lines()
            .find_map(|l| l.split_once(prefix).map(|(_, r)| r.trim_end()));
        if got != Some(want) {
            whys.push(format!("{}: want {want:?}, got {got:?}", prefix.trim_end()));
        }
    }
    whys
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let layout = Layout::of(root)?;
    let scene = gl_probe::load_scene(root)?;
    anyhow::ensure!(
        [jni_fixture::EMULATED_TLS_API, jni_fixture::ELF_TLS_API].contains(&args.fixture_api),
        "--fixture-api: {} or {}",
        jni_fixture::EMULATED_TLS_API,
        jni_fixture::ELF_TLS_API
    );
    let rt = Runtime::new(
        root,
        "app",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "app",
        args.verbose,
    )?
    // the activity's window renders through hwui, which needs EGL: the allocator and the GL driver are part of every run (needs a DRM device that allocates, WSL: vgem)
    .with_gralloc(root)?
    .with_gl_driver_breaks(root, &args.egl_break)?;
    // Runtime::new placed the host ISA's guest where its identity engine exists (arches.toml `identity`); elsewhere every fixture is foreign
    let identity = crate::arches::identity(root, &args.host)?;
    let isa = args.fixture_arch.as_deref().unwrap_or(&args.host);
    ensure!(
        identity || isa != args.host,
        "--host {}: no identity engine (arches.toml), so the fixture needs a foreign --fixture-arch",
        args.host
    );
    let (pointer_bits, primary_abi) = crate::arches::load(root)?
        .get(isa)
        .map(|a| {
            let abi = a.guest.as_ref().and_then(|g| g.android_abis.first());
            (a.pointer_bits, abi.cloned().unwrap_or_default())
        })
        .with_context(|| format!("--fixture-arch {isa}: no arches.toml row"))?;
    let deferred = &deferred(isa, &args.host, pointer_bits)[..];
    let rt = if isa == args.host {
        rt
    } else {
        rt.with_native_bridge_guest(isa)?
            .with_qemu_engine(root, isa)?
    };
    let rt = match &args.drop_nb_lib {
        Some(file) => rt.without_nb_lib(file)?,
        None => rt,
    };
    let rt = if args.soundpool_break {
        rt.without_art_lib("libsoundpool.so")?
    } else {
        rt
    };
    let rt = if args.mediaplayer_break {
        rt.without_art_lib("libmedia_jni.so")?
    } else {
        rt
    };
    let rt = args
        .omit_service
        .iter()
        .fold(rt, |rt, s| rt.without_service(s));
    let rt = if args.media_player_break {
        rt.without_media_player_service()
    } else {
        rt
    };
    let rt = if args.bind_break {
        rt.without_bind_service()
    } else {
        rt
    };
    let rt = if args.job_runner_break {
        rt.without_job_runner()
    } else {
        rt
    };
    let rt = if args.account_break {
        rt.without_account_add()
    } else {
        rt
    };
    let rt = if args.invalidate_break {
        rt.with_invalidate_owner_check()
    } else {
        rt
    };
    let rt = if args.grant_notifications {
        rt
    } else {
        rt.without_grant_notifications()
    };
    let rt = if args.network_as_wifi {
        rt
    } else {
        rt.without_network_as_wifi()
    };
    let rt = if args.follow_desktop_theme {
        rt.with_follow_desktop_theme()
    } else {
        rt
    };
    let rt = if args.result_break {
        rt.without_activity_result()
    } else {
        rt
    };
    let rt = if args.xpkg_break {
        rt.holding_attach_launch(XPKG_PACKAGE)
    } else {
        rt
    };
    let rt = if args.intent_sender_break {
        rt.without_intent_sender_start()
    } else {
        rt
    };
    let rt = if args.cpuinfo_break {
        rt.without_cpuinfo()
    } else {
        rt
    };
    let rt = if args.priority_break {
        rt.without_app_seccomp()
    } else {
        rt
    };
    let rt = if args.font_break {
        rt.with_sans_serif(&layout, test_fonts::MONO.2)?
    } else {
        rt
    };
    let rt = if args.features_break {
        rt.without_feature_files()
    } else {
        rt
    };
    let rt = if args.aconfig_break {
        rt.without_aconfig_storage()
    } else {
        rt
    };
    let rt = if args.webview_provider_break {
        rt.without_webview_provider()
    } else {
        rt
    };
    let rt = if args.settings_provider_break {
        rt.without_settings_provider()
    } else {
        rt
    };
    let rt = if args.provision_break {
        rt.without_provision()
    } else {
        rt
    };
    let rt = if args.webview_engine_break {
        rt.without_webview_engine()?
    } else {
        rt
    };
    let rt = if args.webview_join_break {
        rt.without_webview_join()
    } else {
        rt
    };
    let rt = if args.webview_sandbox_break {
        rt.without_webspawn()
    } else {
        rt
    };
    let work = rt.out.join("app");
    // UI mode on a nested compositor: an app on a desktop has a display, and WebKit cannot make its settings (the default UA's source) without one -- WebKitSettings' constructor
    // dereferences a missing GDK display (atl-webview-linux `default_user_agent`); its AppleWebKit token is a literal in WebKit's UserAgentGLib.cpp, not derivable from webkit_get_*_version
    // a remote run takes the target's display (remote.rs `probe_test_display`: its own headless labwc wherever the target has labwc, else the session's socket) and the full judge; with none it falls back to the headless subset ([`REMOTE_SKIPPED`])
    let display = match &args.remote {
        Some(r) => {
            let (display, why) = crate::remote::probe_test_display(&r.host)?;
            if let Some(node) = &r.render_node {
                anyhow::ensure!(
                    display == crate::remote::Display::NestedHeadless,
                    "app --render-node {node}: labwc renders on the node only on the run's own headless labwc; this target gives {why}"
                );
            }
            if display == crate::remote::Display::Headless {
                println!("app: remote display: none ({why}): falling back to the headless subset");
            } else {
                println!("app: remote display: {why}: the full gate (UI mode)");
            }
            display
        }
        None => crate::remote::Display::Headless,
    };
    let (_nested, rt) = if args.remote.is_some() {
        if display == crate::remote::Display::Headless {
            (None, rt)
        } else {
            (None, rt.with_ui("gtk"))
        }
    } else {
        let nested = crate::nested_wayland::NestedCompositor::start(&work.join("nested"))?;
        let rt = rt.with_ui("gtk").with_wayland(&nested.socket);
        (Some(nested), rt)
    };
    // LN6a-2: the run's public native list holds the fixture's declared soname; the optional one it also declares is not public, so it is absent
    let rt = if args.drop_ext_list {
        rt
    } else {
        let list = work.join("public-libraries");
        std::fs::create_dir_all(&list).with_context(|| format!("creating {}", list.display()))?;
        let host = list.join(EXT_LIST_FILE);
        std::fs::write(&host, EXT_LIST_TEXT)
            .with_context(|| format!("writing {}", host.display()))?;
        let system = atl_android_paths::SYSTEM;
        rt.with_fixture_file(host, &format!("{system}/etc/{EXT_LIST_FILE}"))
    };
    // the bridge-1 JNI fixture rides along in lib/<abi>/ (jni_fixture.rs); the NativeBridge core loads it into the guest
    let native = jni_fixture::apk_libs(
        root,
        isa,
        args.fixture_api,
        &work.join("jni-fixture"),
        args.legacy_no_libc,
    )?;
    let assets = work.join("assets");
    write_assets(&assets, deferred)?;
    let flags = rt.java_out.join(FLAGS_SRCJAR);
    ensure!(flags.is_file(), "missing input {}", flags.display());
    let apk = rt.apk.build_with(
        &root.join(FIXTURE),
        &work.join("apk"),
        &[],
        Some(&native),
        Some(&assets),
        &[flags],
    )?;
    let cert = rt.apk.signer.cert_sha256(&apk)?;
    let m = manifest::read(&rt.apk.aapt2, &apk)?;
    let activity = m
        .launch_activity()
        .map(|a| a.name.clone())
        .context("the fixture has no launcher activity")?;
    anyhow::ensure!(
        i64::from(m.min_sdk) == i64::from(args.fixture_api),
        "APK minSdk {} != --fixture-api {}",
        m.min_sdk,
        args.fixture_api
    );
    println!(
        "app: built {} ({} versionCode {}, sdk {}..{}, launcher activity {})",
        apk.display(),
        m.name,
        m.version_code,
        m.min_sdk,
        m.target_sdk,
        activity
    );
    // G6b's client: another signer than the app, so not managed. Its hidden copy is the same APK as package HIDDEN_PACKAGE (never made visible). Both are installed in every run here.
    let account_signer = rt.apk.signer.with_keystore(
        &rt.apk.jdk,
        &work.join("account-client.keystore"),
        "CN=ATL account client",
    )?;
    let client_apk = rt.apk.build_signed(
        &account_signer,
        &root.join(CLIENT_FIXTURE),
        &work.join("account-client"),
        &[],
        None,
        None,
        &[],
    )?;
    let hidden_src = work.join("account-hidden-src");
    crate::broadcast::copy_tree(&root.join(CLIENT_FIXTURE), &hidden_src)?;
    let hidden_manifest = hidden_src.join("AndroidManifest.xml");
    let text = std::fs::read_to_string(&hidden_manifest)?;
    std::fs::write(
        &hidden_manifest,
        text.replace(
            &format!("package=\"{CLIENT_PACKAGE}\""),
            &format!("package=\"{HIDDEN_PACKAGE}\""),
        ),
    )?;
    let hidden_apk = rt.apk.build_signed(
        &account_signer,
        &hidden_src,
        &work.join("account-hidden"),
        &[],
        None,
        None,
        &[],
    )?;
    // the cross-package callee (XPKG rows): another package and signer than the app, started only by the app's Xpkg.Caller
    let peer_apk = rt.apk.build_signed(
        &account_signer,
        &root.join(XPKG_FIXTURE),
        &work.join("xpkg-peer"),
        &[],
        None,
        None,
        &[],
    )?;
    let account_apks = vec![apk.clone(), client_apk, hidden_apk, peer_apk];
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(m.name.clone()),
        packages: account_apks
            .iter()
            .map(|p| Package::base(p.clone()))
            .collect(),
        shell: None,
        log_tags: args.log_tags.clone(),
    };
    if let Some(r) = &args.remote {
        rt.record_inputs(&run)?;
        let target = crate::remote::Target::of(root, &rt.out, "app", &r.host, r.brk)?;
        if !r.apply {
            println!("{}", target.summary());
            println!(
                "dry run: pushes the bundle to {}, checks {} ELF files there, then runs {} {} with atld's limit at {} s; --apply runs it",
                target.target(),
                target.elf_count(),
                m.name,
                match display {
                    crate::remote::Display::Headless => "headless (the headless subset)",
                    crate::remote::Display::Session => "on the session's display (the full gate)",
                    crate::remote::Display::NestedX11 =>
                        "on labwc nested in the X11 session (the full gate)",
                    crate::remote::Display::NestedHeadless =>
                        "on its own headless labwc (the full gate)",
                    crate::remote::Display::NestedXvnc =>
                        "on labwc nested in the run's own Xvnc (viewing only: software rendering)",
                },
                REMOTE_LIMIT.as_secs()
            );
            return Ok(ExitCode::SUCCESS);
        }
        let (pushed, problems) = target.deliver("app")?;
        if !problems.is_empty() {
            println!("{}", crate::verdict::gate("remote app", &problems));
            return Ok(ExitCode::FAILURE);
        }
        let dir = rt
            .out
            .join(crate::remote::REMOTE_DIR)
            .join(target.log_dir());
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let log = dir.join("app.log");
        std::fs::write(&log, "").with_context(|| format!("writing {}", log.display()))?;
        // the run's own muted sink, as remote run-apk makes it (run_apk.rs): NO_SINK is refused on WirePlumber 0.5 and falls back to the default sink on 0.4
        let sink = format!("atl-run-app-{}", std::process::id());
        println!("remote app: audio muted: the run's own null sink {sink}");
        let rt = rt.with_remote_audio_sink(&sink);
        let rt = rt.with_site(
            target
                .run_site(&pushed, REMOTE_LIMIT, log.clone(), display)?
                .with_audio(crate::remote::RunAudio { sink: Some(sink) })
                .with_render_node(r.render_node.clone()),
        );
        let child = rt.start_atld(&run)?;
        if display != crate::remote::Display::Headless {
            let (rc, atld_exited, elapsed) = remote_end(&rt, &run, child)?;
            let code = judge(&AppJudge {
                run: &run,
                app_name: &m.name,
                verbose: args.verbose,
                libs: &native.libs,
                layout: &layout,
                cert: &cert,
                deferred,
                isa,
                pointer_bits,
                primary_abi: &primary_abi,
                foreign: isa != args.host,
                scene: &scene,
                activity: &activity,
                elapsed,
                passed: atl_diag::logfiles::read(&run.log(&m.name))
                    .lines()
                    .any(|l| l.contains(MARKER)),
                atld_exited,
                no_marker: format!("no {MARKER:?} line (atld rc {rc})"),
                last_late: None,
                local: None,
                sticky: &StickyCase::default(),
                foreground: &ForegroundCase::default(),
                desktop: None,
                grant_notifications: args.grant_notifications,
                network_as_wifi: args.network_as_wifi,
                follow_desktop_theme: args.follow_desktop_theme,
            })?;
            println!("remote test app: transcript {}", log.display());
            return Ok(code);
        }
        let code = remote_verdict(
            &rt,
            &run,
            child,
            &m.name,
            &native.libs,
            deferred,
            isa != args.host,
            &scene,
        )?;
        println!("remote test app: transcript {}", log.display());
        return Ok(code);
    }
    // the notification rows' desktop: a private bus with the fake freedesktop service (session_bus.rs); atld finds it through its environment only
    let bus = crate::session_bus::PrivateBus::start(&work.join("bus"))?;
    let fake = crate::session_bus::FakeNotifications::serve(&bus)?;
    // the colour-scheme read: the fake settings portal says prefer-dark, so only `--follow-desktop-theme` makes the uimode row night
    let portal = crate::session_bus::FakePortal::serve(&bus, PORTAL_DARK)?;
    let mut rt =
        rt.with_desktop_env(&[("DBUS_SESSION_BUS_ADDRESS".to_owned(), bus.address.clone())]);
    let mut atld_child = rt.start_atld(&run)?;
    let app_log = run.log(&m.name);
    let start = Instant::now();
    let read = atl_diag::logfiles::read;
    let has_marker = || read(&app_log).lines().any(|l| l.contains(MARKER));
    // the marker, or the app's end (the run's end here, as when atld ended with it), ends the wait; atld's own exit is a death
    let marker_or_end = || has_marker() || run.app_ended();
    // a late marker keeps its miss (and budget) for the starvation rule ([`judge`])
    let mut marker_late = None;
    let (passed, ended) = match until_child(
        &Wait::logs(
            "app-marker",
            format!("no marker after {LIMIT:?}"),
            LIMIT,
            LOOP_POLL,
            &marker_or_end,
        ),
        &mut atld_child,
    ) {
        Ok(_) if has_marker() => (true, None),
        Ok(_) => {
            let s = run.stop(&mut atld_child)?;
            (has_marker(), Some(s))
        }
        Err(Miss::Exited { .. }) => (has_marker(), Some(run.stop(&mut atld_child)?)),
        Err(late @ Miss::Late { .. }) => {
            marker_late = Some(late);
            (false, None)
        }
        Err(miss) => anyhow::bail!(miss.text()),
    };
    let elapsed = start.elapsed();
    // while atld runs with everything started: each child of it must be a broker launch (plan F1.2 B.4, runtime side of the clippy gate)
    let outside = match ended {
        None => Some(children_outside_broker(atld_child.id())?),
        Some(_) => None,
    };
    // the watch after the marker, as declared waits: the window (WINDOW_MS, every row polled; the app's or atld's end ends it early), then while a row is missing or
    // timed ([`watch_on`]) one wait per progress step, bounded by what is left of the run's stall ([`result_stall`]). A step: an awaited line, the sticky restart, the not-sticky death
    // (the fence in StickyCase::finished), a foreground step. A late wait ends the watch; the checks below judge what it left missing
    let mut ended = ended;
    // the last progress wait, when it ran late: the rows it left absent are its consequence ([`watch_faults`])
    let mut progress_late = None;
    let sticky = RefCell::new(StickyCase::default());
    let foreground = RefCell::new(ForegroundCase::default());
    if passed && ended.is_none() {
        // the user flips the desktop to light while the app runs (the marker is logged: the activity exists): atld's watch -> the services' night-watch -> the app's `uimode-live` line
        if args.follow_desktop_theme {
            portal.set(PORTAL_LIGHT)?;
        }
        let watch = Instant::now();
        let (seen, progress) = (Cell::new(0), Cell::new(watch));
        // one watch step: both rows poll, the awaited lines count. Returns (missing, timed)
        let step = || {
            let now = sticky_wall_ms();
            sticky.borrow_mut().poll(&run, &m.name);
            foreground.borrow_mut().poll(&run, &m.name, now);
            let crashes =
                crash_restarts(&atl_diag::logfiles::read(&run.log("services")), &m.name).len();
            let steps = sticky.borrow().steps() + foreground.borrow().steps() + crashes;
            let (got, all) = awaited_logged(&read(&app_log), args.follow_desktop_theme);
            if got + steps > seen.get() {
                seen.set(got + steps);
                progress.set(Instant::now());
            }
            let (s, f) = (sticky.borrow(), foreground.borrow());
            (
                got < all || !s.finished() || !f.finished(now) || crashes < 2,
                f.timer_running(now),
            )
        };
        let window = || {
            step();
            run.app_ended()
        };
        match until_child(
            &Wait::logs(
                "app-window",
                "",
                Duration::from_millis(WINDOW_MS),
                WATCH_POLL,
                &window,
            ),
            &mut atld_child,
        ) {
            Ok(_) | Err(Miss::Exited { .. }) => ended = Some(run.stop(&mut atld_child)?),
            Err(Miss::Late { .. }) => {}
            Err(miss) => anyhow::bail!(miss.text()),
        }
        while ended.is_none() {
            // read per step, not once: atld logs its multiplier at startup, before the marker, so the line is there unless its log is not flushed yet (then x1 for this step only)
            let stall = result_stall(&atl_diag::logfiles::read(&run.atld_log()))
                .map_err(anyhow::Error::msg)?;
            let (missing, timed) = step();
            let since_progress = progress.get().elapsed();
            if !watch_on(watch.elapsed(), since_progress, missing, timed, stall) {
                break;
            }
            let base = seen.get();
            let next = || {
                let (missing, timed) = step();
                seen.get() > base || (!missing && !timed) || run.app_ended()
            };
            let bound = if timed {
                stall
            } else {
                stall.saturating_sub(since_progress)
            };
            match until_child(
                &Wait::logs("app-progress", "", bound, WATCH_POLL, &next),
                &mut atld_child,
            ) {
                Err(Miss::Exited { .. }) => ended = Some(run.stop(&mut atld_child)?),
                Ok(_) if run.app_ended() => ended = Some(run.stop(&mut atld_child)?),
                Ok(_) => progress_late = None,
                Err(late @ Miss::Late { .. }) => progress_late = Some(late),
                Err(miss) => anyhow::bail!(miss.text()),
            }
        }
    }
    let sticky = sticky.into_inner();
    let foreground = foreground.into_inner();
    if ended.is_none() {
        run.stop(&mut atld_child)?;
    }
    let no_marker = match ended {
        Some(s) => format!("atld exited {s} before the marker"),
        None if elapsed > LIMIT => format!("no marker after {LIMIT:?}"),
        None => "no marker".to_owned(),
    };
    let code = judge(&AppJudge {
        run: &run,
        app_name: &m.name,
        verbose: args.verbose,
        libs: &native.libs,
        layout: &layout,
        cert: &cert,
        deferred,
        isa,
        pointer_bits,
        primary_abi: &primary_abi,
        foreign: isa != args.host,
        scene: &scene,
        activity: &activity,
        elapsed,
        passed,
        atld_exited: ended.is_some(),
        no_marker,
        last_late: marker_late.as_ref().or(progress_late.as_ref()),
        local: Some(outside),
        sticky: &sticky,
        foreground: &foreground,
        desktop: Some(fake.calls()),
        grant_notifications: args.grant_notifications,
        network_as_wifi: args.network_as_wifi,
        follow_desktop_theme: args.follow_desktop_theme,
    })?;
    if !account_restarts(&mut rt, &work, &account_apks, &m.name, &args.log_tags)? {
        return Ok(ExitCode::FAILURE);
    }
    Ok(code)
}

/// The account client fixture (testdata/account-client): another signer than the app, so not managed. Its package, and the hidden copy the client starts (the same APK under HIDDEN_PACKAGE).
const CLIENT_FIXTURE: &str = "xtask-harness/testdata/account-client";
const CLIENT_PACKAGE: &str = "com.example.atlclient";
const HIDDEN_PACKAGE: &str = "com.example.atlhidden";
/// G6b's account rows, each a line of the run's own log (contains). Client: the app made it visible in the first run, a restart keeps that, it is refused the managed calls, and its
/// listener gets ACTION_VISIBLE_ACCOUNTS_CHANGED once. Hidden: no visibility, sees none. App: the change, the restored state, and the account gone after the restart.
const ACCOUNT_CLIENT_LINE: &str =
    "AtlAccountClient: client byType=1 secured=SecurityException,SecurityException";
const ACCOUNT_LISTENER_LINE: &str = "AtlAccountClient: client listener=ok";
/// The client (not the authenticator) invalidates the app's token of the account type: AOSP's invalidateAuthToken (:2629) checks no caller, so no SecurityException; the app's next run (`inv=true`) peeks it gone.
const ACCOUNT_INVALIDATE_LINE: &str = "AtlAccountClient: invalidate=ok";
const ACCOUNT_VISIBLE_LINE: &str = "AtlAccountClient: visible changed 1 byType=0";
const ACCOUNT_HIDDEN_LINE: &str = "AtlAccountClient: hidden byType=1";
const ACCOUNT_CHANGE_LINE: &str = "AtlTest: account: change visibility=true";
const ACCOUNT_RESTORED_LINE: &str = "AtlTest: account: byType=2 all=3 types=2 pw=true data=true removed=true after=1 tok=true mapkept=true inv=true";
const ACCOUNT_GONE_LINE: &str = "AtlTest: account: byType=0 all=0 types=2 add=true pw=true data=true visible=true after=2 tok=true mapped=true pv=true av=true tokdrop=true";
/// Run C also removes the map-added account through its authenticator (removeAccountAsUser, getAccountRemovalAllowed): the worker thread logs it once the answer came, the store holding none of the type then.
const ACCOUNT_ASYNC_LINE: &str = "AtlTest: account: async removed=true after=0";
/// G6c's session rows in run B (AccountManagerService.Session :5003-5450). Client (another signer, no grant): getAuthToken on the app's non-custom account -> the grant intent
/// (getAuthTokenLabel :3197-3221); addAccount -> the authenticator's KEY_INTENT naming its own activity, made explicit by checkKeyIntent (:5090-5132); an authenticator KEY_INTENT naming the
/// client's activity (another signer) -> ERROR_CODE_INVALID_RESPONSE "invalid intent in bundle returned" (:5336-5342; AccountManager maps it to AuthenticatorException);
/// getAccountsByTypeAndFeatures -> the account whose hasFeatures answers true, none for another feature (:4914-4948); addAccount's options reach the authenticator with the client's
/// own uid and a pid (the host's, not the guest's myPid; KEY_CALLER_UID, KEY_CALLER_PID: addAccountAndLogMetrics :3520-3523; the fixture hands back what it saw, the client compares); a client's
/// options with a nested Bundle, a String[] and a binder reach it entry for entry, plus the package name AccountManager.addAccount adds (`options=ok`).
/// App (managing, granted): getAuthToken of the non-custom type -> t1, stored (saveAuthTokenToDatabase :2705), so the second call and peekAuthToken read t1 without the authenticator
/// (:3134-3145); the customTokens type asks the authenticator each time (c1, c2) and stores nothing (:3093-3099, peek null); an authenticator process killed mid-session -> onError
/// REMOTE_EXCEPTION "disconnected" (onServiceDisconnected :5262-5267), not a hang (the fixture's wait is bounded at 20 s; a hang prints OperationCanceledException).
const ACCOUNT_SESSIONS_LINE: &str = "AtlAccountClient: tokens grant=android.accounts.GrantCredentialsPermissionActivity \
     add=com.example.atltest/com.example.atltest.Main evil=AuthenticatorException:invalid intent in bundle returned caller=uid:true,pid:true options=ok features=tok none=";
const ACCOUNT_TOKENS_LINE: &str = "AtlTest: account: tokens own=t1 again=t1 peek=t1 custom=c1,c2 customPeek=null \
     killed=AuthenticatorException:disconnected";

/// G6b's restart rows on the app run's root (its data root kept across the runs: set_data_root), after the run's own judge. Run B launches the client (restored visibility, the
/// listener, the change the app makes when the client starts it with atl.phase=change, the hidden copy); run C launches the app, which finds the password and user data and
/// removes the account; run D launches the app again: no account before its add. Each run's rows are read from its own log. Returns whether every row held.
fn account_restarts(
    rt: &mut Runtime,
    work: &Path,
    apks: &[PathBuf],
    app: &str,
    log_tags: &str,
) -> Result<bool> {
    let data = crate::atld_run::fresh_data_root(&work.join("root"));
    rt.set_data_root(Some(&data));
    let run = |scratch: &str, launch: &str| Run {
        root: work.join("root"),
        scratch: work.join(scratch),
        launch: Some(launch.to_owned()),
        packages: apks.iter().map(|p| Package::base(p.clone())).collect(),
        shell: None,
        log_tags: log_tags.to_owned(),
    };
    let client_run = run("acc-client", CLIENT_PACKAGE);
    let client_rows = [
        (client_run.log(CLIENT_PACKAGE), ACCOUNT_CLIENT_LINE),
        (client_run.log(CLIENT_PACKAGE), ACCOUNT_LISTENER_LINE),
        (client_run.log(CLIENT_PACKAGE), ACCOUNT_INVALIDATE_LINE),
        (client_run.log(CLIENT_PACKAGE), ACCOUNT_VISIBLE_LINE),
        (client_run.log(HIDDEN_PACKAGE), ACCOUNT_HIDDEN_LINE),
        (client_run.log(app), ACCOUNT_CHANGE_LINE),
        (client_run.log(CLIENT_PACKAGE), ACCOUNT_SESSIONS_LINE),
        (client_run.log(app), ACCOUNT_TOKENS_LINE),
    ];
    let mut ok = account_run(rt, &client_run, &client_rows)?;
    let restored = run("acc-restored", app);
    ok &= account_run(
        rt,
        &restored,
        &[
            (restored.log(app), SYNC_KEPT_LINE),
            (restored.log(app), SYNC_REMOVED_LINE),
            (restored.log(app), ACCOUNT_RESTORED_LINE),
            (restored.log(app), ACCOUNT_ASYNC_LINE),
        ],
    )?;
    let gone = run("acc-gone", app);
    ok &= account_run(
        rt,
        &gone,
        &[
            (gone.log(app), SYNC_DROPPED_LINE),
            (gone.log(app), ACCOUNT_GONE_LINE),
        ],
    )?;
    rt.set_data_root(None);
    Ok(ok)
}

/// One restart row: atld starts with `run`, the rows are waited for (each line in its file), atld stops; a missing row is printed with its file.
fn account_run(rt: &mut Runtime, run: &Run, rows: &[(PathBuf, &str)]) -> Result<bool> {
    let read = atl_diag::logfiles::read;
    let mut child = rt.start_atld(run)?;
    let present = || {
        rows.iter()
            .all(|(f, want)| read(f).lines().any(|l| l.contains(want)))
    };
    let _ = wait::until(&Wait::logs(
        "account-run",
        "account rows missing",
        LIMIT,
        LOOP_POLL,
        &present,
    ));
    run.stop(&mut child)?;
    let mut ok = true;
    for (file, want) in rows {
        if !read(file).lines().any(|l| l.contains(want)) {
            println!("app: account row missing in {}: {want}", file.display());
            let text = read(file);
            let seen: Vec<&str> = text
                .lines()
                .filter(|l| {
                    l.contains("AtlAccountClient")
                        || l.contains("AtlTest: account")
                        || l.contains("AtlTest: sync")
                })
                .collect();
            println!(
                "---- {}: account lines seen (none = no file)\n{}",
                file.display(),
                seen.join("\n")
            );
            ok = false;
        }
    }
    Ok(ok)
}

/// The STICKY case's processes (S6c): AtlSticky (START_STICKY) in `:sticky`, AtlNotSticky (START_NOT_STICKY) in `:notsticky`; each in its own process, so its log is
/// `log/<pkg>:<process>.log`. Once both logged their first start, the gate ends both on purpose (SIGKILL to the host pid atld logged as `started <process>`).
/// The exemption is these two ends and no other: a killed process is expected, not a fault, and not the run's end (atld's run end follows the first app process, the main one).
const STICKY_PROC: &str = ":sticky";
const NOT_STICKY_PROC: &str = ":notsticky";
/// AtlSticky's first start (startId 1) and its sticky restart (startId 2, null Intent); AtlNotSticky's first start.
const STICKY_FIRST: &str = "AtlTest: sticky: onStartCommand startId=1 action=atl.test.STICKY";
const STICKY_RESTART: &str = "AtlTest: sticky: onStartCommand startId=2 action=null";
const NOT_STICKY_FIRST: &str =
    "AtlTest: notsticky: onStartCommand startId=1 action=atl.test.NOTSTICKY";
/// AtlSticky's first start logs its process's importance (S11) before STICKY_FIRST: this prefix, then the value. A started service's process is IMPORTANCE_SERVICE (ActivityManager.java:3897):
/// PROCESS_STATE_SERVICE (10) and RECEIVER (11) fall in procStateToImportance's SERVICE band (:3956-3957).
const STICKY_IMPORTANCE: &str = "AtlTest: importance: sticky=";
const IMPORTANCE_SERVICE: i32 = 300;
/// ActivityManagerConstants.java:223 DEFAULT_SERVICE_RESTART_DURATION: a killed service's restart comes this long after the kill (ActiveServices.scheduleServiceRestartLocked).
const SERVICE_RESTART_DURATION_MS: u64 = 1_000;
/// Above the upper bound: the death's binder notice and the spawn's own latency, which the rule's numbers do not count.
const STICKY_SLACK_MS: u64 = 1_000;
/// The measured wait of the sticky restart: the kill -> the restart line, bound = the verdict's `hi`.
const STICKY_WAIT: &str = "app-sticky-restart";
/// The not-sticky fence (services log): atld's line for the not-sticky process's death, logged after that death's restart decisions (activity.rs app_died).
/// A restart starts only from a decision (active_services.rs services_died: `restart of <pkg>/<class> scheduled`), so none logged before this line means none.
/// No time bound: a window shorter than the sticky rule's bound (12 s at x1, 22 s at x2) passes a restart started after it.
const NOT_STICKY_CLASS: &str = "AtlNotSticky";
const STICKY_CLASS: &str = "AtlSticky";
const RESTART_DECIDED: &str = "restart of ";

/// The services log's death line of `package`'s process `proc`, logged after what the death decided.
fn died_line(package: &str, proc: &str) -> String {
    format!("process {package}{proc} (pid ")
}

/// Whether the services have applied the result of `class`'s first start (active_services.rs service_done_executing_locked): the fence before a kill.
/// The app's own line is logged inside onStartCommand and serviceDoneExecuting is oneway: a kill before it arrives restarts even a START_NOT_STICKY service, its start redelivered
/// (ActiveServices.java:6737 sets stopIfKilled, scheduleServiceRestartLocked :5306-5317 puts an unfinished start back).
fn first_start_done(services: &str, package: &str, class: &str) -> bool {
    services.contains(&format!("start 1 of {package}/{package}.{class} done: "))
}

/// The STICKY case's state: [`StickyCase::poll`] in the watch after the marker, [`StickyCase::verdict`] in the judge.
#[derive(Default)]
struct StickyCase {
    /// the kill: wall ms when it was sent, and atld's not-sticky starts logged before it
    killed: Option<(u64, usize)>,
    /// the first kill that failed (no pid, or the signal), as the reason
    kill_failed: Option<String>,
    /// the sticky restart line's stamp, wall ms
    restart_ms: Option<u64>,
    /// the not-sticky death line is in the services log (the fence): from here the not-sticky verdict reads nothing later
    not_sticky_died: bool,
    /// AtlSticky's logged importance (the word after STICKY_IMPORTANCE), read at the kill
    importance: Option<String>,
}

impl StickyCase {
    /// Progress steps for the watch: the kill and the restart line.
    fn steps(&self) -> usize {
        usize::from(self.killed.is_some()) + usize::from(self.restart_ms.is_some())
    }

    /// Whether the case has run its course: the restart is logged and the not-sticky death is (the fence).
    fn finished(&self) -> bool {
        self.killed.is_some() && self.restart_ms.is_some() && self.not_sticky_died
    }

    /// One watch step: once both first starts are logged and their results applied ([`first_start_done`]), kills both processes; then looks for the sticky restart line and the not-sticky death (the fence).
    fn poll(&mut self, run: &Run, package: &str) {
        let log = |proc: &str| atl_diag::logfiles::read(&run.log(&format!("{package}{proc}")));
        if self.killed.is_none() {
            let sticky = log(STICKY_PROC);
            if !(sticky.contains(STICKY_FIRST) && log(NOT_STICKY_PROC).contains(NOT_STICKY_FIRST)) {
                return;
            }
            let services = atl_diag::logfiles::read(&run.log("services"));
            if ![STICKY_CLASS, NOT_STICKY_CLASS]
                .iter()
                .all(|class| first_start_done(&services, package, class))
            {
                return;
            }
            // the importance line precedes STICKY_FIRST in AtlSticky's onStartCommand: once that line is in the log, so is this one
            self.importance = value_after(&sticky, STICKY_IMPORTANCE).map(str::to_owned);
            let atld = atl_diag::logfiles::read(&run.atld_log());
            self.killed = Some((
                sticky_wall_ms(),
                started_count(&atld, package, NOT_STICKY_PROC),
            ));
            for proc in [STICKY_PROC, NOT_STICKY_PROC] {
                let end = last_started_pid(&atld, package, proc)
                    .ok_or_else(|| format!("no `started` line for {package}{proc} in atld's log"))
                    .and_then(|pid| {
                        kill_pid(pid).map_err(|e| format!("killing {package}{proc} pid {pid}: {e}"))
                    });
                if let Err(e) = end {
                    self.kill_failed.get_or_insert(e);
                }
            }
            return;
        }
        if self.restart_ms.is_none() {
            self.restart_ms = log(STICKY_PROC)
                .lines()
                .find(|l| l.contains(STICKY_RESTART))
                .and_then(stamp_ms);
        }
        if !self.not_sticky_died {
            let services = atl_diag::logfiles::read(&run.log("services"));
            self.not_sticky_died = services.contains(&died_line(package, NOT_STICKY_PROC));
        }
    }

    /// The pass line, or the failing row: `Absent` where a watch step never came, else `Wrong`. `atld` is atld's log at judge time: a not-sticky start after the kill is the restart it must not have.
    /// `services` is the services log at judge time: the not-sticky fence ([`not_sticky_fence`]).
    fn verdict(&self, atld: &str, services: &str, package: &str) -> Result<String, RowMiss> {
        let Some((at, starts_before)) = self.killed else {
            return Err(RowMiss::Absent(
                "sticky: the first starts were never logged (AtlSticky, AtlNotSticky)".to_owned(),
            ));
        };
        if let Some(e) = &self.kill_failed {
            return Err(RowMiss::Wrong(format!("sticky: {e}")));
        }
        let importance = importance_verdict(self.importance.as_deref()).map_err(RowMiss::Wrong)?;
        let Some(restart) = self.restart_ms else {
            return Err(RowMiss::Absent(format!(
                "sticky: no {STICKY_RESTART:?} line after the kill"
            )));
        };
        // the start budget is PROC_START_TIMEOUT_BASE_MS x the multiplier atld logged for this run: the host may set it, so never a default
        let hw = logged_hw(atld).map_err(|e| RowMiss::Wrong(format!("sticky: {e}")))?;
        let gap = restart.saturating_sub(at);
        let (lo, hi) = (
            SERVICE_RESTART_DURATION_MS,
            SERVICE_RESTART_DURATION_MS + hw.scale(PROC_START_TIMEOUT_BASE_MS) + STICKY_SLACK_MS,
        );
        wait::record(
            STICKY_WAIT,
            Duration::from_millis(gap),
            Duration::from_millis(hi),
            None,
        );
        if !(lo..=hi).contains(&gap) {
            let why = format!(
                "sticky: restart {gap} ms after the kill, want {lo}..={hi} ms (the restart timer, then an attach within PROC_START_TIMEOUT)"
            );
            // past hi: the restart ran late on the host, a measured wait over [kill, restart]; before lo starvation cannot make it early: Wrong
            return Err(if gap > hi {
                RowMiss::Late(Measured {
                    wait: STICKY_WAIT,
                    why,
                    bound: Duration::from_millis(hi),
                    span: Some(Stamps::Wall(at, restart)),
                })
            } else {
                RowMiss::Wrong(why)
            });
        }
        let restarted = started_count(atld, package, NOT_STICKY_PROC).saturating_sub(starts_before);
        if restarted > 0 {
            return Err(RowMiss::Wrong(format!(
                "notsticky: {restarted} start(s) after its process was ended: a NOT_STICKY service is not restarted (killServicesLocked, canStopIfKilled)"
            )));
        }
        not_sticky_fence(services, package)?;
        Ok(format!(
            "{importance}; sticky: restart {gap} ms after the kill (want {lo}..={hi}), notsticky: no restart decided before its death (services log)"
        ))
    }
}

/// atld's startup line for the multiplier it applied (main.rs, after the host props): `hw timeouts: x<N> (<source>)`. The bound reads this run's line, not the host file.
const HW_TIMEOUTS_LINE: &str = "hw timeouts: x";

/// The multiplier atld logged for this run. No line, or a value `parse_arg` refuses: Err, never a default (a default bounds a restart or a stall at x1 on a host that set x2).
fn logged_hw(atld: &str) -> Result<HwTimeouts, String> {
    let value = value_after(atld, HW_TIMEOUTS_LINE).ok_or_else(|| {
        format!("no {HW_TIMEOUTS_LINE:?} line in atld's log (the bounds need the multiplier)")
    })?;
    HwTimeouts::parse_arg(value).map_err(|e| format!("atld's multiplier: {e}"))
}

/// The CRASH case (G1b): AtlCrash in `:crash` throws at every start. ActivityManagerConstants.java:230 DEFAULT_BOUND_SERVICE_CRASH_RESTART_DURATION: the restart delay x (crashCount - 1)
/// once a service crashed again inside MIN_CRASH_INTERVAL of its restart (ActiveServices.scheduleServiceRestartLocked :5344-5346).
const BOUND_SERVICE_CRASH_RESTART_DURATION_MS: u64 = 30 * 60_000;
const CRASH_CLASS: &str = "AtlCrash";

/// The restart delays the services logged for AtlCrash (active_services.rs services_died: `restart of <pkg>/<class> in <ms> ms`), in order.
fn crash_restarts(services: &str, package: &str) -> Vec<u64> {
    let key = format!("restart of {package}/{package}.{CRASH_CLASS} in ");
    services
        .lines()
        .filter_map(|l| l.split_once(&key))
        .filter_map(|(_, rest)| rest.strip_suffix(" ms")?.parse().ok())
        .collect()
}

/// The CRASH verdict: the first crash restarts after the normal delay (at least SERVICE_RESTART_DURATION, ActivityManagerConstants.java:223), the second after exactly
/// BOUND_SERVICE_CRASH_RESTART_DURATION x 1 (crashCount 2), and nothing restarts it within the run after that.
fn crash_verdict(services: &str, package: &str) -> Result<String, RowMiss> {
    let delays = crash_restarts(services, package);
    match delays.as_slice() {
        [first, second]
            if *first >= SERVICE_RESTART_DURATION_MS
                && *first < BOUND_SERVICE_CRASH_RESTART_DURATION_MS
                && *second == BOUND_SERVICE_CRASH_RESTART_DURATION_MS =>
        {
            Ok(format!(
                "crash: restarts after {first} ms, then {second} ms (crashCount 2)"
            ))
        }
        // no restart yet, or only the first in its normal range: the watch's crash steps, not reached (it waits for the second)
        steps => {
            let why = format!(
                "crash: AtlCrash restart delays {steps:?}, want [>= {SERVICE_RESTART_DURATION_MS}, {BOUND_SERVICE_CRASH_RESTART_DURATION_MS}] (crash backoff)"
            );
            let normal = SERVICE_RESTART_DURATION_MS..BOUND_SERVICE_CRASH_RESTART_DURATION_MS;
            let unreached = match steps {
                [] => true,
                [first] => normal.contains(first),
                _ => false,
            };
            Err(if unreached {
                RowMiss::Absent(why)
            } else {
                RowMiss::Wrong(why)
            })
        }
    }
}

/// The watch's stall for this run: [`RESULT_STALL_BASE_MS`] x the multiplier atld logged ([`logged_hw`], the sticky bound's reader). Before the line is logged: x1 (AOSP's unset value).
/// atld logs it at startup, before the marker the watch starts after, so x1 holds only for an unflushed log; the next step reads the logged value. A refused value is Err, not x1.
fn result_stall(atld: &str) -> Result<Duration, String> {
    let hw = if value_after(atld, HW_TIMEOUTS_LINE).is_some() {
        logged_hw(atld)?
    } else {
        HwTimeouts::default()
    };
    Ok(Duration::from_millis(hw.scale(RESULT_STALL_BASE_MS)))
}

/// The not-sticky fence on the services log: a restart decided for AtlNotSticky before its process's death line is one it must not have. No death line: Absent (the watch's death step), not judged.
fn not_sticky_fence(services: &str, package: &str) -> Result<(), RowMiss> {
    let died = died_line(package, NOT_STICKY_PROC);
    let end = services.find(&died).ok_or_else(|| {
        RowMiss::Absent(format!("notsticky: no `{died}` line in the services log"))
    })?;
    match services[..end]
        .lines()
        .find(|l| l.contains(RESTART_DECIDED) && l.contains(NOT_STICKY_CLASS))
    {
        Some(line) => Err(RowMiss::Wrong(format!(
            "notsticky: restart decided before its death: {}",
            line.trim()
        ))),
        None => Ok(()),
    }
}

/// The first word after `prefix` on the first log line that holds it (None: no such line, or nothing after it).
fn value_after<'a>(log: &'a str, prefix: &str) -> Option<&'a str> {
    log.lines()
        .find_map(|line| line.split_once(prefix))
        .and_then(|(_, rest)| rest.split_whitespace().next())
}

/// The started-service process's importance, judged: IMPORTANCE_SERVICE passes; any other value, a missing line or a non-number fails.
fn importance_verdict(value: Option<&str>) -> Result<String, String> {
    let Some(value) = value else {
        return Err(format!(
            "importance: no {STICKY_IMPORTANCE:?} line in AtlSticky's log"
        ));
    };
    match value.parse::<i32>() {
        Ok(IMPORTANCE_SERVICE) => Ok(format!(
            "importance: sticky process {IMPORTANCE_SERVICE} (IMPORTANCE_SERVICE)"
        )),
        Ok(other) => Err(format!(
            "importance: sticky process is {other}, want {IMPORTANCE_SERVICE} (IMPORTANCE_SERVICE)"
        )),
        Err(_) => Err(format!("importance: sticky value {value:?} is not an int")),
    }
}

/// The wall clock in ms, the clock of the app's logcat stamps ([`stamp_ms`]).
fn sticky_wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// A logcat line's stamp (`<secs>.<ms>`, its first field) in wall ms.
fn stamp_ms(line: &str) -> Option<u64> {
    let (secs, frac) = line.split_whitespace().next()?.split_once('.')?;
    Some(secs.parse::<u64>().ok()? * 1_000 + frac.get(..3)?.parse::<u64>().ok()?)
}

/// The `started` lines atld logged for `proc` of `package`: one per start of that process.
fn started_lines<'a>(atld: &'a str, package: &str, proc: &str) -> impl Iterator<Item = &'a str> {
    let needle = format!("started {package}{proc} (package ");
    atld.lines().filter(move |l| l.contains(&needle))
}

fn started_count(atld: &str, package: &str, proc: &str) -> usize {
    started_lines(atld, package, proc).count()
}

/// The host pid of the newest start of `proc` (atld's `started ..., host pid <n>`).
fn last_started_pid(atld: &str, package: &str, proc: &str) -> Option<i32> {
    started_lines(atld, package, proc)
        .last()?
        .rsplit("host pid ")
        .next()?
        .trim()
        .parse()
        .ok()
}

/// SIGKILL to a process atld started, by its host pid: the STICKY case's own end of a process, not a product path (system_scan.rs's persistent arms share it).
pub(crate) fn kill_pid(pid: i32) -> Result<(), String> {
    let pid = rustix::process::Pid::from_raw(pid).ok_or_else(|| "pid 0".to_owned())?;
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).map_err(|e| e.to_string())
}

#[cfg(test)]
mod sticky_case_tests {
    use super::*;

    const ATLD_START: &str = "atld: started com.example.atltest:notsticky (package com.example.atltest): uid 10001, host pid ";
    /// The services log of a not-sticky death with no restart decided before it: the fence passes.
    const SERVICES_DIED: &str = "services: process com.example.atltest:notsticky (pid 7) died\n";
    /// atld's startup lines for the multiplier (main.rs): x1 is AOSP's unset value, x2 is the rvvm host's `/etc/atl/vendor.prop`.
    const ATLD_X1: &str = "hw timeouts: x1 (default)\n";
    const ATLD_X2: &str = "hw timeouts: x2 (from /etc/atl/vendor.prop)\n";
    const ATLD_X3: &str = "hw timeouts: x3 (from /etc/atl/vendor.prop)\n";

    /// The case as killed at wall 10 000 with `restart` logged: the restart's gap from the kill is the verdict's number.
    fn case(restart: u64) -> StickyCase {
        StickyCase {
            killed: Some((10_000, 1)),
            kill_failed: None,
            restart_ms: Some(restart),
            not_sticky_died: false,
            importance: Some("300".to_owned()),
        }
    }

    /// The bound's upper end follows the multiplier atld logged: 1 s + PROC_START (10 s x m) + 1 s of slack, from the literals.
    /// A restart 15 s after the kill is past x1's 12 s bound and inside x2's 22 s: rvvm's attach takes up to 8.5 s, so x1 would fail a legitimate restart there.
    #[test]
    fn restart_bound_follows_the_logged_multiplier() {
        let check = |atld: &str, restart: u64| {
            case(restart).verdict(atld, SERVICES_DIED, "com.example.atltest")
        };
        let x2 = format!("{ATLD_X2}{ATLD_START}7\n");
        assert!(check(&x2, 10_000 + 22_000).is_ok());
        assert!(check(&x2, 10_000 + 22_001).is_err());
        assert!(check(&x2, 10_000 + 15_000).is_ok());
        let x1 = format!("{ATLD_X1}{ATLD_START}7\n");
        assert!(check(&x1, 10_000 + 12_000).is_ok());
        assert!(check(&x1, 10_000 + 12_001).is_err());
        assert!(check(&x1, 10_000 + 15_000).is_err());
    }

    /// The case finishes at its fence, not at a wall time: the sticky restart alone does not end it, nor does the death alone without it.
    #[test]
    fn finished_waits_for_the_not_sticky_death() {
        let mut c = case(11_000);
        assert!(!c.finished(), "the death line is not logged yet");
        c.not_sticky_died = true;
        assert!(c.finished());
        let no_restart = StickyCase {
            restart_ms: None,
            not_sticky_died: true,
            ..case(11_000)
        };
        assert!(!no_restart.finished(), "the sticky restart line is missing");
    }

    /// CRASH: a first delay >= 1 s then exactly 30 min (ActivityManagerConstants.java:223, :230) passes; the factor-4 backoff (4 s), one restart only, or a third restart fail.
    #[test]
    fn crash_verdict_wants_the_crash_restart_duration() {
        let pkg = "com.example.atltest";
        let line = |ms: u64| format!("services: restart of {pkg}/{pkg}.AtlCrash in {ms} ms\n");
        assert!(crash_verdict(&(line(1_000) + &line(1_800_000)), pkg).is_ok());
        assert!(crash_verdict(&(line(1_000) + &line(4_000)), pkg).is_err());
        assert!(crash_verdict(&line(1_000), pkg).is_err());
        let three = line(1_000) + &line(1_800_000) + &line(3_600_000);
        assert!(crash_verdict(&three, pkg).is_err());
        assert!(crash_verdict(&(line(999) + &line(1_800_000)), pkg).is_err());
    }

    /// A crash list short of its second restart (none, or only the first in its normal range) is the watch's absence; a first delay below the normal range is a wrong value.
    #[test]
    fn a_short_crash_list_is_absent_a_wrong_delay_is_not() {
        let pkg = "com.example.atltest";
        let line = |ms: u64| format!("services: restart of {pkg}/{pkg}.AtlCrash in {ms} ms\n");
        assert!(matches!(crash_verdict("", pkg), Err(RowMiss::Absent(_))));
        assert!(matches!(
            crash_verdict(&line(SERVICE_RESTART_DURATION_MS), pkg),
            Err(RowMiss::Absent(_))
        ));
        assert!(matches!(
            crash_verdict(&line(SERVICE_RESTART_DURATION_MS - 1), pkg),
            Err(RowMiss::Wrong(_))
        ));
    }

    /// The fence is the death line in the services log: without it nothing is judged, and a decision for AtlNotSticky before it is the restart.
    #[test]
    fn not_sticky_fence_orders_the_decision_before_the_death() {
        let pkg = "com.example.atltest";
        let no_death = "services: restart of com.example.atltest/com.example.atltest.AtlSticky scheduled (am_handler timer)\n";
        assert!(
            not_sticky_fence(no_death, pkg)
                .map_err(|r| r.why().to_owned())
                .unwrap_err()
                .starts_with("notsticky: no `process com.example.atltest:notsticky (pid `")
        );
        assert!(not_sticky_fence(SERVICES_DIED, pkg).is_ok());
        let sticky_only = format!(
            "services: restart of {pkg}/{pkg}.AtlSticky scheduled (am_handler timer)\n{SERVICES_DIED}"
        );
        assert!(
            not_sticky_fence(&sticky_only, pkg).is_ok(),
            "AtlSticky's own decision is not AtlNotSticky's"
        );
        let decided = format!(
            "{SERVICES_DIED}services: restart of {pkg}/{pkg}.AtlNotSticky scheduled (am_handler timer)\n"
        );
        assert!(
            not_sticky_fence(&decided, pkg).is_ok(),
            "a decision after the death line is outside the fence"
        );
        let before = format!(
            "services: restart of {pkg}/{pkg}.AtlNotSticky scheduled (am_handler timer)\n{SERVICES_DIED}"
        );
        let why = not_sticky_fence(&before, pkg)
            .map_err(|r| r.why().to_owned())
            .unwrap_err();
        assert!(
            why.starts_with("notsticky: restart decided before its death: services: restart of"),
            "{why}"
        );
    }

    #[test]
    fn stamp_is_the_logcat_first_field_in_wall_ms() {
        assert_eq!(
            stamp_ms("1793747156.733 1 2 I AtlTest: sticky: x"),
            Some(1_793_747_156_733)
        );
        assert_eq!(stamp_ms("no stamp here"), None);
    }

    /// Lower bound: SERVICE_RESTART_DURATION (1 000 ms) after the kill; upper: that plus PROC_START_TIMEOUT (10 000) plus 1 000 of slack = 12 000 ms.
    #[test]
    fn restart_gap_bounds_are_the_rule() {
        let atld = format!("{ATLD_X1}{ATLD_START}");
        let pass = |restart| {
            case(restart)
                .verdict(&atld, SERVICES_DIED, "com.example.atltest")
                .is_ok()
        };
        assert!(!pass(10_999), "999 ms: before the restart timer");
        assert!(pass(11_000), "exactly SERVICE_RESTART_DURATION");
        assert!(pass(22_000), "exactly 12 000 ms");
        assert!(!pass(22_001), "past the attach budget");
    }

    /// A missing sticky restart is the watch's absence (Absent); a restart below the bound's lower end is a wrong value (starvation cannot make a restart early).
    #[test]
    fn a_missing_restart_is_an_absence_a_wrong_gap_is_not() {
        let atld = format!("{ATLD_X1}{ATLD_START}");
        let missing = StickyCase {
            restart_ms: None,
            ..case(11_000)
        };
        assert!(matches!(
            missing.verdict(&atld, SERVICES_DIED, "com.example.atltest"),
            Err(RowMiss::Absent(_))
        ));
        let early = case(10_000 + SERVICE_RESTART_DURATION_MS - 1);
        assert!(matches!(
            early.verdict(&atld, SERVICES_DIED, "com.example.atltest"),
            Err(RowMiss::Wrong(_))
        ));
    }

    /// A restart past the upper bound is a measured wait over [kill, restart] with bound hi (x1: 1 s + 10 s + 1 s = 12 000 ms); one before the lower bound stays Wrong.
    #[test]
    fn a_late_sticky_restart_is_measured_an_early_one_is_wrong() {
        let atld = format!("{ATLD_X1}{ATLD_START}");
        let lo = SERVICE_RESTART_DURATION_MS;
        let hi = SERVICE_RESTART_DURATION_MS + PROC_START_TIMEOUT_BASE_MS + STICKY_SLACK_MS;
        let gap = hi + 500;
        match case(10_000 + gap).verdict(&atld, SERVICES_DIED, "com.example.atltest") {
            Err(RowMiss::Late(m)) => {
                assert_eq!(m.span, Some(Stamps::Wall(10_000, 10_000 + gap)));
                assert_eq!(m.bound, Duration::from_millis(hi));
            }
            other => panic!("want Late, got {other:?}"),
        }
        assert!(matches!(
            case(10_000 + lo - 1).verdict(&atld, SERVICES_DIED, "com.example.atltest"),
            Err(RowMiss::Wrong(_))
        ));
    }

    /// A not-sticky start logged after the kill (atld's `started` line) fails the verdict; the starts before the kill do not count.
    #[test]
    fn not_sticky_restart_fails_and_its_first_start_does_not_count() {
        let before = case(11_000);
        let atld = format!("{ATLD_X1}{ATLD_START}7\n");
        assert!(
            before
                .verdict(&atld, SERVICES_DIED, "com.example.atltest")
                .is_ok()
        );
        let restarted = format!("{ATLD_X1}{ATLD_START}7\n{ATLD_START}9\n");
        let why = StickyCase {
            killed: Some((10_000, 1)),
            ..case(11_000)
        }
        .verdict(&restarted, SERVICES_DIED, "com.example.atltest")
        .map_err(|r| r.why().to_owned())
        .unwrap_err();
        assert!(why.starts_with("notsticky: 1 start(s)"), "{why}");
    }

    /// A decision for AtlNotSticky before its death fails the verdict even though no start was logged yet: the decision is what the fence orders.
    #[test]
    fn decided_restart_fails_before_any_start() {
        let pkg = "com.example.atltest";
        let decided = format!(
            "services: restart of {pkg}/{pkg}.AtlNotSticky scheduled (am_handler timer)\n{SERVICES_DIED}"
        );
        let atld = format!("{ATLD_X1}{ATLD_START}");
        let why = case(11_000)
            .verdict(&atld, &decided, pkg)
            .map_err(|r| r.why().to_owned())
            .unwrap_err();
        assert!(
            why.starts_with("notsticky: restart decided before its death"),
            "{why}"
        );
    }

    /// AtlSticky's importance (S11) must be IMPORTANCE_SERVICE: 300 passes; a foreground-service band (125), a missing line and a non-number fail.
    #[test]
    fn importance_must_be_the_started_service_band() {
        assert_eq!(
            importance_verdict(Some("300")),
            Ok("importance: sticky process 300 (IMPORTANCE_SERVICE)".to_owned())
        );
        assert!(
            importance_verdict(Some("125"))
                .unwrap_err()
                .contains("want 300")
        );
        assert!(
            importance_verdict(None)
                .unwrap_err()
                .contains("no \"AtlTest: importance: sticky=\" line")
        );
        assert!(
            importance_verdict(Some("x"))
                .unwrap_err()
                .contains("not an int")
        );
    }

    /// The word after the prefix on the first line holding it; the importance line's value is the first word after `sticky=`.
    #[test]
    fn value_after_is_the_first_word_after_the_prefix() {
        let log = "1793747156.733 1 2 I AtlTest: importance: sticky=300\n1793747156.800 1 2 I AtlTest: sticky: onStartCommand startId=1";
        assert_eq!(value_after(log, STICKY_IMPORTANCE), Some("300"));
        assert_eq!(value_after("no such line", STICKY_IMPORTANCE), None);
    }

    /// The multiplier is the value atld logged after its prefix, judged by `parse_arg`: x2 and x1 read; no line, 0 or a non-number fail, never a default.
    #[test]
    fn logged_multiplier_is_atlds_value() {
        let logged = |atld: &str| logged_hw(atld).map(|hw| hw.to_arg());
        assert_eq!(logged(ATLD_X2), Ok("2".to_owned()));
        assert_eq!(logged(ATLD_X1), Ok("1".to_owned()));
        assert_eq!(
            logged(&format!("{ATLD_START}7\n{ATLD_X2}")),
            Ok("2".to_owned()),
            "the line may come after the starts"
        );
        assert!(
            logged(ATLD_START)
                .unwrap_err()
                .starts_with("no \"hw timeouts: x\" line")
        );
        assert!(
            logged("hw timeouts: x0 (from /etc/atl/vendor.prop)\n")
                .unwrap_err()
                .starts_with("atld's multiplier: 0:")
        );
        assert!(
            logged("hw timeouts: xtwo (from build.prop)\n")
                .unwrap_err()
                .starts_with("atld's multiplier: two:")
        );
    }

    /// The watch's stall is the base x the logged multiplier, from the literal 30 s: x1 30 s, x2 60 s, x3 90 s. Before the line is logged, x1; a refused value is Err, never x1.
    #[test]
    fn result_stall_is_the_base_times_the_logged_multiplier() {
        let s = Duration::from_secs;
        assert_eq!(result_stall(ATLD_X1), Ok(s(30)));
        assert_eq!(result_stall(ATLD_X2), Ok(s(60)));
        assert_eq!(result_stall(ATLD_X3), Ok(s(90)));
        assert_eq!(result_stall(ATLD_START), Ok(s(30)), "not logged yet: x1");
        assert!(result_stall("hw timeouts: x0 (from /etc/atl/vendor.prop)\n").is_err());
    }

    /// At x3 the watch outlasts the sticky restart's bound: 1 s + 3 x 10 s + 1 s = 32 s (literals), and the kill is watch progress, so the stall counted from it is 90 s, not x1's 30 s.
    #[test]
    fn sticky_bound_fits_the_stall_at_x3() {
        let x3 = format!("{ATLD_X3}{ATLD_START}7\n");
        // a restart at the bound's top (32 s after the kill at wall 10 000) passes at x3
        let verdict = case(10_000 + 32_000).verdict(&x3, SERVICES_DIED, "com.example.atltest");
        assert!(verdict.is_ok(), "{verdict:?}");
        let stall = result_stall(&x3).expect("x3 is a multiplier");
        assert_eq!(stall, Duration::from_secs(90));
        // 31 s since the kill (past the window): still watched at x3, stopped at x1's 30 s
        let s = Duration::from_secs;
        let (since_watch, since_kill, x1) = (s(3), s(31), s(30));
        assert!(watch_on(since_watch, since_kill, true, false, stall));
        assert!(!watch_on(since_watch, since_kill, true, false, x1));
    }

    /// The verdict judges the restart only against atld's logged multiplier: a log without the line fails, it does not fall back to x1.
    #[test]
    fn verdict_refuses_a_log_without_the_multiplier() {
        let why = case(11_000)
            .verdict(ATLD_START, SERVICES_DIED, "com.example.atltest")
            .map_err(|r| r.why().to_owned())
            .unwrap_err();
        assert!(
            why.starts_with("sticky: no \"hw timeouts: x\" line"),
            "{why}"
        );
    }
}

/// The `:fgs` process of the `fgs` row (AtlFgs, dataSync) and the `:fgstimeout` process of the `fgstimeout` row (AtlFgsSilent, never startForeground): each its own process,
/// so its log is `log/<pkg><proc>.log`.
const FGS_PROC: &str = ":fgs";
const FGS_TIMEOUT_PROC: &str = ":fgstimeout";
const FGS_CLASS: &str = "AtlFgs";
/// AtlFgs's startForeground returned (logged after the call).
const FGS_STARTED: &str = "AtlTest: fgs: startForeground ok";
/// AtlFgsSilent's onStartCommand (the delivered start arms the timer, ActiveServices :6199-6204) and onDestroy (the timeout's stop, ActiveServices :7628).
const FGS_TIMEOUT_START: &str = "AtlTest: fgstimeout: onStartCommand";
const FGS_TIMEOUT_STOP: &str = "AtlTest: fgstimeout: onDestroy";
/// The services' counters the rows prove: the foreground state ends with its process (ActiveServices, uid FGS reason drops); the ANR ends a headless process (AS :7640).
const FGS_ENDED: &str = "IActivityManager.foreground service ended: uid FGS reason drops";
const FGS_ANR_KILLED: &str =
    "IActivityManager.fgs start timeout: headless process ended (silent bg ANR)";
/// ActivityManagerConstants.java:318 DEFAULT_SERVICE_START_FOREGROUND_TIMEOUT_MS: a started service must call startForeground within this long, else it is stopped (AS :7597).
const FGS_START_TIMEOUT_MS: u64 = 30_000;
/// ActivityManagerConstants.java:320 DEFAULT_SERVICE_START_FOREGROUND_ANR_DELAY_MS: the ANR follows the stop this long later (AS :7640), and a headless process ends then.
const FGS_ANR_DELAY_MS: u64 = 10_000;
/// The stamps' latency (dispatch, logcat), as STICKY_SLACK_MS.
const FGS_SLACK_MS: u64 = 1_000;
/// Sampled this long after the stop, well before the ANR: alive here shows the ANR, not something earlier, is what ends the process.
const FGS_ALIVE_AFTER_STOP_MS: u64 = 5_000;
/// The alive sample's measured wait: its due time (stop + ALIVE) to the earliest ANR end (stop + ANR delay - slack) = the room the sample has.
const FGS_ALIVE_BOUND_MS: u64 = FGS_ANR_DELAY_MS - FGS_SLACK_MS - FGS_ALIVE_AFTER_STOP_MS;
const FGS_ALIVE_WAIT: &str = "app-fgs-alive-sample";

/// The FGS rows' state: [`ForegroundCase::poll`] in the watch after the marker, [`ForegroundCase::verdicts`] in the judge. `fgs`: the gate kills `:fgs` once its startForeground is logged and its start's result applied,
/// and the foreground state must end with the process. `fgstimeout`: AtlFgsSilent is left alone; it is stopped 30 s after its start and the headless process ends 10 s after that.
#[derive(Default)]
struct ForegroundCase {
    /// the `:fgs` kill was sent
    fgs_killed: bool,
    /// `:fgs`'s death line is in the services log (the fence): its counter is written before that line
    fgs_died: bool,
    /// the first kill that failed (no pid, or the signal), as the reason
    kill_failed: Option<String>,
    /// `:fgstimeout`: onStartCommand's stamp, its host pid (atld's newest `started` line), onDestroy's stamp (wall ms)
    timeout_start: Option<u64>,
    timeout_pid: Option<i32>,
    timeout_stop: Option<u64>,
    /// the process's state sampled at stop + FGS_ALIVE_AFTER_STOP_MS, and at the ANR's end (stop + FGS_ANR_DELAY_MS + FGS_SLACK_MS): true = gone
    alive_after_stop: Option<bool>,
    /// wall ms of the alive sample (the poll's `now` when it read the state): a sample past the earliest ANR end is a late wait ([`ForegroundCase::timeout_verdict`])
    alive_sampled_at: Option<u64>,
    gone_after_anr: Option<bool>,
}

impl ForegroundCase {
    /// Progress steps for the watch: the kill, the death, each stamp, each sample.
    fn steps(&self) -> usize {
        [
            self.fgs_killed,
            self.fgs_died,
            self.timeout_start.is_some(),
            self.timeout_stop.is_some(),
            self.alive_after_stop.is_some(),
            self.gone_after_anr.is_some(),
        ]
        .into_iter()
        .filter(|&set| set)
        .count()
    }

    /// The latest wall ms the `fgstimeout` case can end at, from its start: the timeout's upper bound, the ANR delay, and the slacks of the stop and of the sample.
    fn timeout_window_end(start: u64) -> u64 {
        start + FGS_START_TIMEOUT_MS + FGS_SLACK_MS + FGS_ANR_DELAY_MS + FGS_SLACK_MS + FGS_SLACK_MS
    }

    /// Whether the `fgstimeout` case has run its course at `now` (wall ms): its ANR's end sampled, or its window run out (the verdict then names what is missing).
    fn timeout_done(&self, now: u64) -> bool {
        self.gone_after_anr.is_some()
            || self
                .timeout_start
                .is_some_and(|s| now >= Self::timeout_window_end(s))
    }

    /// Whether the `fgstimeout` timer runs at `now`: the watch waits it out ([`watch_on`] `timed`), since no progress step comes between the start and the stop.
    fn timer_running(&self, now: u64) -> bool {
        self.timeout_start.is_some() && !self.timeout_done(now)
    }

    /// Whether both rows have run their course at `now`: the `:fgs` death is logged, and `fgstimeout` is done.
    fn finished(&self, now: u64) -> bool {
        self.fgs_died && self.timeout_done(now)
    }

    /// One watch step: kills `:fgs` once its startForeground is logged and its start's result applied ([`first_start_done`]), then looks for its death; records `:fgstimeout`'s stamps, then the process's state at the two marks (`now`: wall ms).
    fn poll(&mut self, run: &Run, package: &str, now: u64) {
        let log = |proc: &str| atl_diag::logfiles::read(&run.log(&format!("{package}{proc}")));
        let pid_of = |proc: &str| {
            last_started_pid(&atl_diag::logfiles::read(&run.atld_log()), package, proc)
        };
        let services = || atl_diag::logfiles::read(&run.log("services"));
        if self.fgs_killed {
            self.fgs_died = self.fgs_died || services().contains(&died_line(package, FGS_PROC));
        } else if log(FGS_PROC).contains(FGS_STARTED)
            && first_start_done(&services(), package, FGS_CLASS)
        {
            self.fgs_killed = true;
            let end = pid_of(FGS_PROC)
                .ok_or_else(|| format!("no `started` line for {package}{FGS_PROC} in atld's log"))
                .and_then(|pid| {
                    kill_pid(pid).map_err(|e| format!("killing {package}{FGS_PROC} pid {pid}: {e}"))
                });
            if let Err(e) = end {
                self.kill_failed.get_or_insert(e);
            }
        }
        let timeout = log(FGS_TIMEOUT_PROC);
        if self.timeout_start.is_none()
            && let Some(start) = timeout
                .lines()
                .find(|l| l.contains(FGS_TIMEOUT_START))
                .and_then(stamp_ms)
        {
            self.timeout_start = Some(start);
            self.timeout_pid = pid_of(FGS_TIMEOUT_PROC);
        }
        if self.timeout_stop.is_none() {
            self.timeout_stop = timeout
                .lines()
                .find(|l| l.contains(FGS_TIMEOUT_STOP))
                .and_then(stamp_ms);
        }
        let (Some(stop), Some(pid)) = (self.timeout_stop, self.timeout_pid) else {
            return;
        };
        if self.alive_after_stop.is_none() && now >= stop + FGS_ALIVE_AFTER_STOP_MS {
            self.alive_after_stop = Some(process_alive(pid));
            self.alive_sampled_at = Some(now);
        }
        if self.gone_after_anr.is_none() && now >= stop + FGS_ANR_DELAY_MS + FGS_SLACK_MS {
            self.gone_after_anr = Some(!process_alive(pid));
        }
    }

    /// One result per row: the pass line, or the reason it failed. `services` is atld's services log: the counters are written at its orderly exit, after the judged run.
    /// `desktop`: the fake desktop service's calls. The FGS notice is gated there first, then the lifecycle. `grant`: the run's POST_NOTIFICATIONS switch; without it
    /// the service still runs in the foreground but its notice is refused (NMS :9144-9155), so the desktop must not have it.
    fn verdicts(
        &self,
        services: &str,
        desktop: &[crate::session_bus::Call],
        grant: bool,
    ) -> [Result<String, RowMiss>; 2] {
        [
            self.fgs_verdict(services, desktop, grant),
            self.timeout_verdict(services),
        ]
    }

    fn fgs_verdict(
        &self,
        services: &str,
        desktop: &[crate::session_bus::Call],
        grant: bool,
    ) -> Result<String, RowMiss> {
        let shown = desktop.iter().any(is_fgs_notice);
        // a notice without the grant is no lateness: Wrong before any step check
        if !grant && shown {
            return Err(RowMiss::Wrong(format!(
                "fgs: desktop notice {FGS_NOTICE_TITLE:?} shown without the POST_NOTIFICATIONS grant"
            )));
        }
        // startForeground posts its notice before the log line the kill waits for: an unreached kill explains a missing notice
        if !self.fgs_killed {
            return Err(RowMiss::Absent(format!(
                "fgs: not killed: no {FGS_STARTED:?} line in log/<pkg>{FGS_PROC}.log, or no `start 1 of <pkg>/<pkg>.{FGS_CLASS} done` line in the services log"
            )));
        }
        if let Some(e) = &self.kill_failed {
            return Err(RowMiss::Wrong(format!("fgs: {e}")));
        }
        if grant && !shown {
            return Err(RowMiss::Wrong(format!(
                "fgs: no desktop notice {FGS_NOTICE_TITLE:?} / {FGS_NOTICE_BODY:?}: the FGS post did not reach the fake desktop service"
            )));
        }
        if !self.fgs_died {
            return Err(RowMiss::Absent(format!(
                "fgs: no death line `process <pkg>{FGS_PROC} (pid ` in the services log after the kill"
            )));
        }
        let ended = answered_count(services, FGS_ENDED);
        if ended == 0 {
            return Err(RowMiss::Wrong(format!(
                "fgs: the kill of {FGS_PROC} left no foreground state ended: no {FGS_ENDED:?} count"
            )));
        }
        Ok(format!(
            "fgs: startForeground ok; the kill ended the foreground state (x{ended})"
        ))
    }

    fn timeout_verdict(&self, services: &str) -> Result<String, RowMiss> {
        let (Some(start), Some(stop)) = (self.timeout_start, self.timeout_stop) else {
            return Err(RowMiss::Absent(format!(
                "fgstimeout: no {FGS_TIMEOUT_START:?} and {FGS_TIMEOUT_STOP:?} lines (AtlFgsSilent)"
            )));
        };
        // the sample's lateness, a measured wait over [stop + ALIVE, sampled]: recorded whenever the sample was taken
        if let Some(sampled) = self.alive_sampled_at {
            wait::record(
                FGS_ALIVE_WAIT,
                Duration::from_millis(sampled.saturating_sub(stop + FGS_ALIVE_AFTER_STOP_MS)),
                Duration::from_millis(FGS_ALIVE_BOUND_MS),
                None,
            );
        }
        // the timer is armed at the start's delivery, before onStartCommand logs its stamp (AS :6199-6204): the stop can fall a little before 30 s after the stamp
        let stopped_after = stop.saturating_sub(start);
        let (lo, hi) = (
            FGS_START_TIMEOUT_MS - FGS_SLACK_MS,
            FGS_START_TIMEOUT_MS + FGS_SLACK_MS,
        );
        if !(lo..=hi).contains(&stopped_after) {
            return Err(RowMiss::Wrong(format!(
                "fgstimeout: stopped {stopped_after} ms after its start, want {lo}..={hi} ms (ActivityManagerConstants :318)"
            )));
        }
        if self.timeout_pid.is_none() {
            return Err(RowMiss::Wrong(format!(
                "fgstimeout: no `started` line for {FGS_TIMEOUT_PROC} in atld's log"
            )));
        }
        // a sample the watch never took: Absent; a sample that found the process alive (alive_after_stop) or still there (gone_after_anr): Wrong
        // gone at a sample taken past the earliest ANR end (stop + ANR delay - slack): the ANR may have ended it, so the sample is late, not early
        if self.alive_after_stop == Some(false)
            && let Some(sampled) = self.alive_sampled_at
            && sampled > stop + FGS_ANR_DELAY_MS - FGS_SLACK_MS
        {
            return Err(RowMiss::Late(Measured {
                wait: FGS_ALIVE_WAIT,
                why: format!(
                    "fgstimeout: alive {FGS_ALIVE_AFTER_STOP_MS} ms after its stop = Some(false), sampled {} ms after its stop: past the ANR's earliest end (+{} ms), so the ANR may have ended it",
                    sampled - stop,
                    FGS_ANR_DELAY_MS - FGS_SLACK_MS
                ),
                bound: Duration::from_millis(FGS_ALIVE_BOUND_MS),
                span: Some(Stamps::Wall(stop + FGS_ALIVE_AFTER_STOP_MS, sampled)),
            }));
        }
        if self.alive_after_stop != Some(true) {
            let why = format!(
                "fgstimeout: alive {FGS_ALIVE_AFTER_STOP_MS} ms after its stop = {:?}, want Some(true): something ended it before the ANR",
                self.alive_after_stop
            );
            return Err(match self.alive_after_stop {
                None => RowMiss::Absent(why),
                Some(_) => RowMiss::Wrong(why),
            });
        }
        if self.gone_after_anr != Some(true) {
            let why = format!(
                "fgstimeout: gone {} ms after its stop = {:?}, want Some(true): the silent bg ANR did not end it",
                FGS_ANR_DELAY_MS + FGS_SLACK_MS,
                self.gone_after_anr
            );
            return Err(match self.gone_after_anr {
                None => RowMiss::Absent(why),
                Some(_) => RowMiss::Wrong(why),
            });
        }
        let killed = answered_count(services, FGS_ANR_KILLED);
        if killed == 0 {
            return Err(RowMiss::Wrong(format!(
                "fgstimeout: no {FGS_ANR_KILLED:?} count"
            )));
        }
        Ok(format!(
            "fgstimeout: stopped {stopped_after} ms after its start (want {lo}..={hi}); alive at +{FGS_ALIVE_AFTER_STOP_MS} ms; ended by the ANR (x{killed})"
        ))
    }
}

/// The total of an `answered` key in atld's services log (`diag: total`, written at its orderly exit); 0 when absent.
fn answered_count(services: &str, key: &str) -> u64 {
    counters(services)
        .iter()
        .find(|c| c.outcome == "answered" && c.api == key)
        .map_or(0, |c| c.count)
}

/// Whether host pid `pid` still runs: `/proc/<pid>/stat` is there and its state is not a zombie (Z) or dead (X), since the parent may not have reaped it yet.
fn process_alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .and_then(|rest| rest.trim_start().chars().next())
            .is_some_and(|state| !matches!(state, 'Z' | 'X'))
    })
}

#[cfg(test)]
mod foreground_case_tests {
    use super::*;

    /// atld's services log with the two counters' totals.
    fn services(fgs_ended: u64, anr_killed: u64) -> String {
        format!(
            "diag: total answered IActivityManager.foreground service ended: uid FGS reason drops {fgs_ended} first=1793747150.000\n\
             diag: total answered IActivityManager.fgs start timeout: headless process ended (silent bg ANR) {anr_killed} first=1793747180.000\n"
        )
    }

    /// The case as the rows log it: `:fgs` killed and its death logged; `:fgstimeout` started at 10 000 ms, stopped 30 s later (AMC :318), alive 5 s after that and gone at the ANR's end.
    fn passing() -> ForegroundCase {
        ForegroundCase {
            fgs_killed: true,
            fgs_died: true,
            kill_failed: None,
            timeout_start: Some(10_000),
            timeout_pid: Some(77),
            timeout_stop: Some(10_000 + 30_000),
            alive_after_stop: Some(true),
            alive_sampled_at: None,
            gone_after_anr: Some(true),
        }
    }

    #[test]
    fn a_case_as_logged_passes_both_rows() {
        let verdicts = passing().verdicts(&services(1, 1), &notify_calls(true), true);
        assert!(verdicts.iter().all(Result::is_ok), "{verdicts:?}");
    }

    /// The FGS notice's marker is gated before the lifecycle: a desktop without it fails the row by that name, even with the lifecycle as logged.
    #[test]
    fn the_fgs_row_needs_its_notice_on_the_desktop() {
        let without = passing()
            .fgs_verdict(&services(1, 1), &[crate::session_bus::Call::Close(1)], true)
            .map_err(|r| r.why().to_owned())
            .unwrap_err();
        assert!(without.contains("no desktop notice"), "{without}");
        assert!(
            passing()
                .fgs_verdict(&services(1, 1), &notify_calls(true), true)
                .is_ok()
        );
    }

    /// Without the grant the service still runs in the foreground, but its notice must not reach the desktop (NMS :9144-9155).
    #[test]
    fn without_the_grant_the_fgs_notice_is_not_shown() {
        assert!(notify_calls(false).is_empty());
        assert!(
            passing()
                .fgs_verdict(&services(1, 1), &notify_calls(false), false)
                .is_ok()
        );
        let shown = passing()
            .fgs_verdict(&services(1, 1), &notify_calls(true), false)
            .map_err(|r| r.why().to_owned())
            .unwrap_err();
        assert!(
            shown.contains("without the POST_NOTIFICATIONS grant"),
            "{shown}"
        );
    }

    /// The stop is judged within one slack either side of AOSP's 30 s (ActivityManagerConstants :318): both edges pass, a millisecond past either fails.
    #[test]
    fn the_stop_must_come_30_s_after_the_start() {
        let stopped = |after: u64| ForegroundCase {
            timeout_stop: Some(10_000 + after),
            ..passing()
        };
        assert!(stopped(30_000).timeout_verdict(&services(1, 1)).is_ok());
        assert!(stopped(29_000).timeout_verdict(&services(1, 1)).is_ok());
        assert!(stopped(31_000).timeout_verdict(&services(1, 1)).is_ok());
        assert!(stopped(31_001).timeout_verdict(&services(1, 1)).is_err());
        assert!(stopped(28_999).timeout_verdict(&services(1, 1)).is_err());
    }

    /// A sample taken past the earliest ANR end (stop + 9 s) is a measured wait over [stop + 5 s, sampled], bound 4 s (10 s - 1 s - 5 s); one taken before it stays Wrong.
    #[test]
    fn a_late_alive_sample_is_measured() {
        let stop = 10_000 + 30_000;
        let late = ForegroundCase {
            alive_after_stop: Some(false),
            alive_sampled_at: Some(stop + FGS_ANR_DELAY_MS + 1_000),
            ..passing()
        };
        match late.timeout_verdict(&services(1, 1)) {
            Err(RowMiss::Late(m)) => {
                assert_eq!(m.span, Some(Stamps::Wall(stop + 5_000, stop + 11_000)));
                assert_eq!(m.bound, Duration::from_millis(4_000));
            }
            other => panic!("want Late, got {other:?}"),
        }
        let early = ForegroundCase {
            alive_after_stop: Some(false),
            alive_sampled_at: Some(stop + FGS_ALIVE_AFTER_STOP_MS + 100),
            ..passing()
        };
        assert!(matches!(
            early.timeout_verdict(&services(1, 1)),
            Err(RowMiss::Wrong(_))
        ));
    }

    /// The process must run past the ANR's start and end when the ANR is what ends it: alive at +5 s, gone at +11 s (AMC :320 + one slack).
    #[test]
    fn the_process_is_alive_before_the_anr_and_gone_after_it() {
        let alive_at_5 = ForegroundCase {
            alive_after_stop: Some(false),
            ..passing()
        };
        assert!(
            alive_at_5
                .timeout_verdict(&services(1, 1))
                .map_err(|r| r.why().to_owned())
                .unwrap_err()
                .contains("before the ANR")
        );
        let still_there = ForegroundCase {
            gone_after_anr: Some(false),
            ..passing()
        };
        assert!(
            still_there
                .timeout_verdict(&services(1, 1))
                .map_err(|r| r.why().to_owned())
                .unwrap_err()
                .contains("silent bg ANR")
        );
    }

    #[test]
    fn the_anr_count_and_the_foreground_end_count_must_be_seen() {
        assert!(
            passing()
                .timeout_verdict(&services(1, 0))
                .map_err(|r| r.why().to_owned())
                .unwrap_err()
                .contains("silent bg ANR")
        );
        assert!(
            passing()
                .fgs_verdict(&services(0, 1), &notify_calls(true), true)
                .map_err(|r| r.why().to_owned())
                .unwrap_err()
                .contains("foreground state ended")
        );
        assert!(
            passing()
                .fgs_verdict(&services(1, 0), &notify_calls(true), true)
                .is_ok()
        );
    }

    /// A kill waits for its own service's first start result: a longer class name's and a later start's are not it.
    #[test]
    fn the_kill_waits_for_the_first_start_result() {
        let done = |start: &str| {
            let log = format!("services: start {start} done: result 2\n");
            first_start_done(&log, "com.example.atltest", FGS_CLASS)
        };
        assert!(!done(
            "1 of com.example.atltest/com.example.atltest.AtlFgsSilent"
        ));
        assert!(!done("2 of com.example.atltest/com.example.atltest.AtlFgs"));
        assert!(done("1 of com.example.atltest/com.example.atltest.AtlFgs"));
    }

    /// The `fgs` row finishes at its fence, the death line, not at a wall time; without it the row fails by that name.
    #[test]
    fn the_fgs_row_waits_for_the_death() {
        let not_yet = ForegroundCase {
            fgs_died: false,
            ..passing()
        };
        assert!(!not_yet.finished(u64::MAX));
        assert!(matches!(
            not_yet.fgs_verdict(&services(1, 1), &notify_calls(true), true),
            Err(RowMiss::Absent(_))
        ));
        assert!(
            not_yet
                .fgs_verdict(&services(1, 1), &notify_calls(true), true)
                .map_err(|r| r.why().to_owned())
                .unwrap_err()
                .contains("death line")
        );
        assert!(passing().finished(u64::MAX));
    }

    /// The timer runs from the start to the window's end (30 s + 1 s, the ANR's 10 s, two 1 s slacks = 43 s), and the watch waits it out.
    #[test]
    fn the_timer_runs_until_its_window_ends() {
        let timed = ForegroundCase {
            timeout_start: Some(10_000),
            ..ForegroundCase::default()
        };
        assert!(timed.timer_running(10_000 + 42_999));
        assert!(!timed.timer_running(10_000 + 43_000));
        assert!(!ForegroundCase::default().timer_running(10_000));
    }
}

/// What [`judge`] reads besides the run's logs.
struct AppJudge<'a> {
    run: &'a Run,
    /// the STICKY case's state (polled by the watch; judged here)
    sticky: &'a StickyCase,
    /// the FGS rows' state (polled by the watch; judged here)
    foreground: &'a ForegroundCase,
    app_name: &'a str,
    verbose: bool,
    libs: &'a [PathBuf],
    layout: &'a Layout,
    cert: &'a str,
    deferred: &'a [&'a str],
    isa: &'a str,
    /// The fixture ISA's arches.toml `pointer_bits` and first `android_abis` entry ([`identity_failures`]).
    pointer_bits: u32,
    primary_abi: &'a str,
    /// The fixture's ISA is not the host's (a guest run through the bridge).
    foreign: bool,
    scene: &'a Scene,
    activity: &'a str,
    /// Start to marker (or to the give-up).
    elapsed: Duration,
    /// The marker was logged.
    passed: bool,
    atld_exited: bool,
    /// Why there is no marker, for the verdict.
    no_marker: String,
    /// The run's last wait, when it ran late: the marker wait's, or the watch's last progress wait's (only a marked run watches). None: on time, or a remote run (no samples on this host, so the red stands).
    last_late: Option<&'a Miss>,
    /// A run on this host: the children-outside-broker snapshot (None = atld had ended first). None here = a remote UI run, whose checks that read this host
    /// (its /proc, its nice limit, its network) or need the gate's own stop (exit totals) are skipped and named ([`REMOTE_UI_SKIPPED`]).
    local: Option<Option<Vec<String>>>,
    /// What the fake notification service on the run's private bus received ([`NOTIFY_CALLS`]); None = a remote run (no private bus there: atld's tier is none).
    desktop: Option<Vec<crate::session_bus::Call>>,
    /// The run's switch (`--grant-notifications`): the permission request's expected answer ([`permission_failures`]).
    grant_notifications: bool,
    /// The run's switch (`--network-as-wifi`): the wifi, connectivity, features and null-services wants ([`service_want`], [`features_why`]).
    network_as_wifi: bool,
    /// The run's switch (`--follow-desktop-theme`): the uimode want ([`service_want`]).
    follow_desktop_theme: bool,
}

/// The checks a remote UI run (app.rs `remote` with a target display) does not claim, each with why (printed as `app: SKIP`); every other row of the local gate is judged from the logs that came back.
const REMOTE_UI_SKIPPED: [(&str, &str); 4] = [
    REMOTE_SKIPPED[0],
    REMOTE_SKIPPED[1],
    (
        "priority",
        "its want derives from this host's RLIMIT_NICE (atl_broker::granted_nice), not the target's",
    ),
    (
        "connectivity",
        "its want derives from this host's default route and NetworkManager, not the target's",
    ),
];

/// A failing row of [`judge`]: its line never came (`Absent`), or came with a wrong value or failed otherwise (`Wrong`). `Late`: a measured wait ran out its bound ([`late_miss`]).
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowMiss {
    Absent(String),
    Wrong(String),
    Late(Measured),
}

impl RowMiss {
    fn why(&self) -> &str {
        match self {
            Self::Absent(s) | Self::Wrong(s) => s,
            Self::Late(m) => &m.why,
        }
    }
}

/// A declared wait that ran out its bound: its name, its text, the bound, and the span it ran on `span`'s clock (None: no stamps logged).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Measured {
    wait: &'static str,
    why: String,
    bound: Duration,
    span: Option<Stamps>,
}

/// The clock of a measured span's stamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stamps {
    /// logcat wall ms (the app's and services' stamps)
    Wall(u64, u64),
    /// CLOCK_MONOTONIC ns, the samples' clock: the fixture's System.nanoTime (libcore System.c System_nanoTime); atl-broker makes no time namespace
    Mono(i64, i64),
}

/// A late row as the starvation rule's fault: its span on the samples' clock (Wall through [`crate::starvation::wall_span`], Mono as is). No span, no samples, or a span outside them
/// (a clock mismatch lands there): no budget, judged.
fn late_miss(
    m: &Measured,
    samples: Option<&atl_host_load::Samples>,
    need: Option<Duration>,
) -> Miss {
    let span = match m.span {
        None => None,
        Some(Stamps::Wall(from, to)) => crate::starvation::wall_span(samples, from, to),
        Some(Stamps::Mono(from_ns, to_ns)) => samples
            .and_then(atl_host_load::Samples::span)
            .filter(|c| c.from_ns <= from_ns && from_ns <= to_ns && to_ns <= c.to_ns)
            .map(|_| atl_host_load::Span { from_ns, to_ns }),
    };
    Miss::Late {
        name: m.wait.to_owned(),
        why: m.why.clone(),
        budget: span.map(|found| crate::starvation::Budget {
            wait: m.wait.to_owned(),
            bound: m.bound,
            need,
            span: found,
        }),
    }
}

/// The faults the starvation rule weighs for a red run: the late progress wait alone when every failing row is absent (each its consequence); else each row as its fault: a `Late` row its measured wait ([`late_miss`]),
/// the rest `Wrong`, so the red stands (bar a fired timer, which [`crate::starvation::red`] weighs alone).
fn watch_faults(
    rows: &[RowMiss],
    late: Option<&Miss>,
    samples: Option<&atl_host_load::Samples>,
) -> Vec<Miss> {
    match late {
        Some(late @ Miss::Late { .. }) if rows.iter().all(|r| matches!(r, RowMiss::Absent(_))) => {
            vec![late.clone()]
        }
        _ => rows
            .iter()
            .map(|r| match r {
                RowMiss::Late(m) => late_miss(m, samples, wait::derived_need(m.wait)),
                RowMiss::Absent(_) | RowMiss::Wrong(_) => Miss::Wrong(r.why().to_owned()),
            })
            .collect(),
    }
}

/// Files a failing row into judge's lists: an absent line into `absent`, a wrong value into `whys`, a measured late wait into `late`.
fn route(row: RowMiss, whys: &mut Vec<String>, absent: &mut Vec<String>, late: &mut Vec<Measured>) {
    match row {
        RowMiss::Absent(why) => absent.push(why),
        RowMiss::Wrong(why) => whys.push(why),
        RowMiss::Late(m) => late.push(m),
    }
}

/// Whether a red app run may go to the starvation rule: a local run whose atld is up and whose app faults, if any, are all binder waits ([`fault_timed`]). A crash, abort or kill is never excused,
/// whatever binder line stands beside it: the rule's fired timer decides alone (starvation::red), so it must never see such a run.
fn excusable(local: bool, atld_exited: bool, fault: Option<&(String, bool)>) -> bool {
    local && !atld_exited && fault.is_none_or(|(_, timed)| *timed)
}

/// The starvation rule over a red app run ([`excusable`] only), marked or not: `rows` are its failing rows (no marker: an `Absent` row), `late` its last late wait (marker or progress), `app` the
/// app log, whose binder wait lines (starvation.rs TIMERS, `Log::App`) the rule judges as fired timers; a binder fault stays a `Wrong` row, so only its timer can excuse it. Some(exit 4) when the
/// rule excuses the red.
fn rule_red(
    excusable: bool,
    rows: &[RowMiss],
    late: Option<&Miss>,
    app: &str,
    services: &str,
    atld: &str,
    samples: Option<&atl_host_load::Samples>,
) -> Option<ExitCode> {
    if !excusable {
        return None;
    }
    crate::starvation::judge_row_on(
        "app",
        &watch_faults(rows, late, samples),
        app,
        services,
        atld,
        samples,
    )
}

/// The app gate's verdict from a finished run's logs: one judge for a run on this host and a remote UI run.
fn judge(j: &AppJudge) -> Result<ExitCode> {
    let AppJudge {
        run,
        sticky,
        foreground,
        app_name,
        verbose,
        libs,
        layout,
        cert,
        deferred,
        isa,
        pointer_bits,
        primary_abi,
        foreign,
        scene,
        activity,
        elapsed,
        passed,
        atld_exited,
        ref no_marker,
        last_late,
        ref local,
        ref desktop,
        grant_notifications,
        network_as_wifi,
        follow_desktop_theme,
    } = *j;
    let read = atl_diag::logfiles::read;
    let app = read(&run.log(app_name));
    let fault = fault_timed(&app, atld_exited);
    let services_log = read(&run.log("services"));
    if verbose {
        println!("---- app log\n{app}");
    }
    let remote = local.is_none();
    for l in counter_lines(&services_log) {
        println!("app: counter {l}");
    }
    // atld waits for the allocator's ready line before it starts the app, so a started app means a registered allocator; the line is checked anyway, with the allocator's own log as the explanation
    let gralloc_log = read(&run.log("gralloc"));
    let gralloc_ok = gralloc_log.contains("gralloc: ready");
    let cacerts = app
        .lines()
        .find_map(|l| l.split_once(CACERTS).map(|(_, r)| r.to_owned()))
        .unwrap_or_else(|| "FAIL no cacerts line".to_owned());
    let bridge1 = app.lines().find(|l| l.contains(BRIDGE1));
    let bridge1_ok = bridge1.is_some();
    let mut whys = jni_fixture::shape_failures(libs)?;
    // judged_lines rows whose line never came ([`RowMiss::Absent`]); a wait that ran out its bound ([`RowMiss::Late`]); every other why is a wrong value
    let mut absent = Vec::new();
    let mut late = Vec::new();
    if let Some((f, _)) = &fault {
        whys.push(format!("the app faulted: {f}"));
        println!("---- app log (last {TAIL} lines)\n{}", tail(&app, TAIL));
    }
    // no marker: the late marker wait's consequence, so the one rule ([`rule_red`]) weighs it as a marked run's absent rows, behind the same fault guard
    if !passed {
        absent.push(no_marker.clone());
    }
    if passed && !cacerts.starts_with("trusted ") {
        whys.push(format!("CA store: {cacerts}"));
    }
    let atld_log = read(&run.atld_log());
    for l in summary_rows(&atld_log).iter().take(SUMMARY_SHOWN) {
        println!("app: summary {l}");
    }
    for l in block_rows(&atld_log, PROP_SUMMARY_PREFIX)
        .iter()
        .take(SUMMARY_SHOWN)
    {
        println!("app: prop-summary {l}");
    }
    // rows about what the app did need an app that got past onCreate's marker: without it they would fail first and hide the no-marker verdict and its log tails (an ART abort at start showed only as missing services)
    if passed {
        whys.extend(prop_block_failures(&atld_log));
        whys.extend(cas16_failures(&atld_log));
        whys.extend(device_set_failures(&app));
        whys.extend(service_miss_failures(&read(&run.log("servicemanager"))));
    }
    // the STICKY case runs only in the local watch; a remote run has no watch and judges nothing here
    if passed && !remote {
        match sticky.verdict(&atld_log, &services_log, app_name) {
            Ok(pass) => println!("app: pass {pass}"),
            Err(row) => route(row, &mut whys, &mut absent, &mut late),
        }
        match crash_verdict(&services_log, app_name) {
            Ok(pass) => println!("app: pass {pass}"),
            Err(row) => route(row, &mut whys, &mut absent, &mut late),
        }
        // the FGS rows (ForegroundCase) run in the same watch, from their own processes' logs
        for verdict in foreground.verdicts(
            &services_log,
            desktop.as_deref().unwrap_or_default(),
            grant_notifications,
        ) {
            match verdict {
                Ok(pass) => println!("app: pass {pass}"),
                Err(row) => route(row, &mut whys, &mut absent, &mut late),
            }
        }
    }
    if !remote {
        whys.extend(exit_failures(
            passed,
            &services_log,
            &atld_log,
            &read(&run.log("binderd")),
        ));
    }
    match local {
        Some(Some(o)) => {
            println!("app: counter children_outside_broker {}", o.len());
            if !o.is_empty() {
                whys.push(format!("atld children outside the broker: {o:?}"));
            }
        }
        Some(None) if passed => whys.push(
            "children_outside_broker not measured: atld had ended before the snapshot".into(),
        ),
        _ => {}
    }
    let fonts_line = app
        .lines()
        .find_map(|l| l.split_once(FONTS).map(|(_, r)| r.to_owned()));
    if passed {
        whys.extend(
            font_check(layout, fonts_line.as_deref())?
                .into_iter()
                .map(|w| format!("fonts: {w}")),
        );
    }
    let soundpool = app
        .lines()
        .find_map(|l| l.split_once(SOUNDPOOL).map(|(_, r)| r.to_owned()));
    if passed && soundpool.as_deref() != Some("constructed") {
        whys.push(format!("soundpool: want constructed, got {soundpool:?}"));
    }
    // every web-process start WebKit asks for must start: a failed one leaves its view's load waiting with no callback, and a webview row shows it only when WebKit has no other process to use
    if let Some(why) = web_spawn_failure(&app) {
        whys.push(why);
    }
    // a host-derived want (connectivity) is this host's: a remote run skips it (REMOTE_UI_SKIPPED)
    for (service, prefix, want) in SERVICE_LINES
        .iter()
        .filter(|(_, _, w)| !remote || w.is_some())
    {
        let want = service_want(
            service,
            *want,
            grant_notifications,
            network_as_wifi,
            follow_desktop_theme,
        );
        let got = app
            .lines()
            .find_map(|l| l.split_once(prefix).map(|(_, r)| r.to_owned()));
        if passed && got.as_deref() != Some(want.as_str()) {
            whys.push(format!("{service}: want {want:?}, got {got:?}"));
        }
    }
    let facts = if remote {
        HostFacts::of_remote(&run.scratch)
    } else {
        HostFacts::here()
    };
    if passed {
        let served = counters(&services_log);
        for (service, key) in SERVICE_CALLS
            .into_iter()
            .filter(|(_, k)| grant_notifications || !GRANTED_ONLY_CALLS.contains(k))
        {
            if !served
                .iter()
                .any(|c| c.outcome == "answered" && c.api == key && c.count > 0)
            {
                whys.push(format!("{service}: the services did not answer {key}"));
            }
        }
        if !served.iter().any(|c| {
            c.outcome == "unimplemented" && c.api == SYNC_HANDOVER && c.count >= SYNC_REQUESTS
        }) {
            whys.push(format!(
                "content: the services did not take {SYNC_REQUESTS} sync requests to the SyncManager hand-over ({SYNC_HANDOVER})"
            ));
        }
        if let Some(calls) = desktop {
            let want = notify_calls(grant_notifications);
            if *calls != want {
                whys.push(format!(
                    "notification desktop: want {want:?}, got {calls:?}"
                ));
            }
            for &key in notify_counts(grant_notifications) {
                if !served
                    .iter()
                    .any(|c| c.outcome == "answered" && c.api == key && c.count > 0)
                {
                    whys.push(format!("notification: the services did not count {key}"));
                }
            }
            let atld_log = read(&run.atld_log());
            for line in notify_atld_lines(grant_notifications) {
                if !atld_log.contains(line) {
                    whys.push(format!("notification: atld logged no {line:?}"));
                }
            }
        }
    }
    let signatures = app.lines().find_map(|l| {
        l.split_once(SIGNATURES)
            .map(|(_, r)| r.trim_end().to_owned())
    });
    let want = signatures_want(cert);
    if passed && signatures.as_deref() != Some(want.as_str()) {
        whys.push(format!("signatures: want {want:?}, got {signatures:?}"));
    }
    let (prefix, want) = PENDING_INTENT;
    let pending = app
        .lines()
        .find_map(|l| l.split_once(prefix).map(|(_, r)| r.trim_end().to_owned()));
    if passed && pending.as_deref() != Some(want) {
        whys.push(format!("pendingintent: want {want:?}, got {pending:?}"));
    }
    let processes = app.lines().find_map(|l| {
        l.split_once(PROCESSES)
            .map(|(_, r)| r.trim_end().to_owned())
    });
    if passed && processes.as_deref() != Some(PROCESSES_WANT) {
        whys.push(format!(
            "processes: want {PROCESSES_WANT:?}, got {processes:?}"
        ));
    }
    let sysanswers = app.lines().find_map(|l| {
        l.split_once(SYSANSWERS)
            .map(|(_, r)| r.trim_end().to_owned())
    });
    if passed && sysanswers.as_deref() != Some(SYSANSWERS_WANT) {
        whys.push(format!(
            "sysanswers: want {SYSANSWERS_WANT:?}, got {sysanswers:?}"
        ));
    }
    let after = |prefix: &str| {
        app.lines()
            .find_map(|l| l.split_once(prefix).map(|(_, r)| r.trim_end().to_owned()))
    };
    if passed && let Some(why) = settings_why(after(SETTINGS).as_deref()) {
        whys.push(why);
    }
    let (webview_ua, engine_ua) = (after(WEBVIEW_UA), after(WEBVIEW_ENGINE_UA));
    if passed && let Some(why) = webview_ua_why(webview_ua.as_deref(), engine_ua.as_deref()) {
        whys.push(why);
    }
    // every LOG_LINES and FLAG_LINES row, Async ones included: the watch above waited for them, so a missing line here is a real miss
    for line in judged_lines() {
        let got = after(line.prefix);
        let why = match line.want {
            Want::Exact(want) => {
                (got.as_deref() != Some(want)).then(|| format!("want {want:?}, got {got:?}"))
            }
            Want::Prefix(want) => (!got.as_deref().is_some_and(|g| g.starts_with(want)))
                .then(|| format!("want a value starting {want:?}, got {got:?}")),
            Want::Once(want) => once_why(&app, line.prefix, want),
            Want::Host => match facts
                .as_ref()
                .map_err(Clone::clone)
                .and_then(HostFacts::zone_want)
            {
                Err(e) => Some(format!("the run host's facts: {e}")),
                Ok(want) => (got.as_deref() != Some(want.as_str()))
                    .then(|| format!("want {want:?}, got {got:?}")),
            },
        };
        let cookie_late = if line.row == WEBVIEW_COOKIE_WEB.row {
            if let Some((_, us, _)) = got.as_deref().and_then(cookie_web_poll) {
                wait::record(
                    COOKIE_WEB_WAIT,
                    Duration::from_micros(us),
                    Duration::from_micros(COOKIE_POLL_US),
                    None,
                );
            }
            got.as_deref().and_then(cookie_web_late)
        } else {
            None
        };
        if let Some(why) = why.filter(|_| passed) {
            let why = format!("{}: {why}", line.row);
            if let Some(m) = cookie_late {
                late.push(Measured { why, ..m });
            // no line at all (a host-facts error is no absence): what a late watch leaves behind
            } else if got.is_none() && !matches!(line.want, Want::Host if facts.is_err()) {
                absent.push(why);
            } else {
                whys.push(why);
            }
        }
    }
    if passed
        && follow_desktop_theme
        && let Some(why) = once_why(&app, LIVE_NIGHT, LIVE_NIGHT_WANT)
    {
        whys.push(format!("uimode-live: {why}"));
    }
    let features = app
        .lines()
        .find_map(|l| l.split_once(FEATURES).map(|(_, r)| r.trim_end().to_owned()));
    if passed && let Some(why) = features_why(features.as_deref(), network_as_wifi) {
        whys.push(format!("features: {why} (line {features:?})"));
    }
    let priority = app
        .lines()
        .find_map(|l| l.split_once(PRIORITY).map(|(_, r)| r.trim_end().to_owned()));
    if passed && !remote {
        match atl_broker::NiceTiers::host() {
            Ok(tiers) => {
                if let Some(why) = priority_why(priority.as_deref(), tiers) {
                    whys.push(format!("priority ({}): {why}", tiers.describe()));
                }
            }
            Err(e) => whys.push(format!("priority: the host's tiers: {e}")),
        }
    }
    // the row's release: releasePlayer is oneway, so the app sees no error; the audio service's own count shows that the track and the release reached it and were served
    if passed {
        let served = counters(&services_log);
        for method in SOUNDPOOL_CALLS {
            let want = format!("IAudioService.{method}");
            if !served
                .iter()
                .any(|c| c.outcome == "answered" && c.api == want && c.count > 0)
            {
                whys.push(format!(
                    "soundpool: the audio service did not answer {method}"
                ));
            }
        }
    }
    // Happy Jump's MediaPlayer sequence (native_load.rs PLAYER_STEPS): construction and these steps need no service, so a media.player lookup (the wait J1 forbids) fails the row
    if passed {
        whys.extend(player_failures(&app));
        // J1's steps run between its first and last line; the probe starts after them, so its own lookups fall outside
        if mediaplayer_looked_up(&app) {
            whys.push("mediaplayer: the app looked up media.player".to_owned());
        }
        if !app.contains(MEDIAPLAYER_START) {
            whys.push("mediaplayer: start() did not reach the native player".to_owned());
        }
    }
    // media.player through the view (audio P1a): the probe's setDataSource was answered by the served service and returned
    let probe = app.lines().find_map(|l| {
        l.split_once(MEDIA_PLAYER_SERVICE)
            .map(|(_, r)| r.trim_end().to_owned())
    });
    if passed && probe.as_deref() != Some(MEDIA_PLAYER_ANSWERED) {
        whys.push(format!(
            "media.player: want {MEDIA_PLAYER_ANSWERED:?}, got {probe:?}"
        ));
    }
    // media.extractor end to end (l1-sniff): a valid WAV is prepared, started, sought and reset through the served service, by fd and by path; the reset with a seek
    // pending returns within its bound (the in-process notify path, patch 0004)
    if passed {
        for row in round_failures(
            &app,
            MEDIA_WAV,
            "app-mediaplayer-wav-round",
            MEDIA_WAV_ROUNDS,
            MEDIA_ROUND_BOUND_MS,
        )
        .into_iter()
        .chain(round_failures(
            &app,
            MEDIA_RESET,
            "app-mediaplayer-reset-round",
            MEDIA_RESET_ROUNDS,
            MEDIA_ROUND_BOUND_MS,
        )) {
            route(row, &mut whys, &mut absent, &mut late);
        }
    }
    // two players opened in a row (Main.mediaPlayerOpenPair) log no VINTF race: a lookup without ENFORCE_VINTF_MANIFEST logs it
    if passed {
        whys.extend(mediaplayer_open_failures(&app));
    }
    // a startActivity whose resultTo is not the calling package's (Main.java resultToSecurity): the app sees SecurityException, the reply hook counts it
    if passed {
        whys.extend(result_to_security_failures(&app, &services_log));
    }
    if passed {
        whys.extend(dex_load_failures(&services_log));
    }
    // the cross-package starts' callee side (Xpkg.Caller's rows are XPKG_LINES): the peer's own log and the services' refusals
    if passed {
        // PeerTask runs in a process of its own, whose log is its own file
        // (the main process's lines come first: the NoDisplay start's process-start order is read from them)
        let peer_log = read(&run.log(XPKG_PACKAGE))
            + &read(&run.log(XPKG_TASK_PROCESS))
            + &read(&run.log(XPKG_BG_PROCESS));
        whys.extend(xpkg_failures(&peer_log, &services_log));
        whys.extend(xpkg_again_failures(&read(&run.log(XPKG_TASK_PROCESS))));
    }
    // the application context's software-layer limit (Main.drawingCache): 0 hides every software-layer view
    if passed {
        whys.extend(drawing_cache_failures(&app));
    }
    // startActivityForResult round trip (Main.java, ResultChild.java): the result, its order against Main's resume, and the singleTop self-start's cancel
    if passed {
        whys.extend(result_failures(&app));
        whys.extend(permission_failures(&app, grant_notifications));
        whys.extend(identity_failures(&app, isa, pointer_bits, primary_abi));
    }
    if passed && !bridge1_ok {
        whys.push(format!(
            "bridge1: want {BRIDGE1:?}, got {:?}",
            bridge1.or_else(|| app.lines().find(|l| l.contains("AtlTest: bridge1")))
        ));
    }
    let mut es1_compared = None;
    if passed {
        whys.extend(ns_failures(&app, bridge1_ok));
    }
    if passed && bridge1_ok {
        for row in bridge1_call_failures(&app, deferred, foreign, &facts) {
            route(row, &mut whys, &mut absent, &mut late);
        }
        // sigsegvRecover's faults reach the fixture's own handler through the bridge, which reports them first: the report's only gate in a real app process
        if !deferred.contains(&"sigsegvRecover")
            && let Some(why) = sigsegv_report_failure(foreign, &app)
        {
            whys.push(why);
        }
        if !deferred.contains(&"es1Pixels") {
            match es1_pixels(&app, scene) {
                Ok(n) => es1_compared = Some(n),
                Err(why) => whys.push(format!("es1 pixels: {why}")),
            }
        }
    }
    if !deferred.is_empty() {
        println!(
            "app: {isa} under QEMU: not claimed (Q7): {}",
            deferred.join(", ")
        );
    }
    let gate = if remote { "remote app" } else { "app" };
    if remote {
        for (row, why) in REMOTE_UI_SKIPPED {
            println!("app: SKIP {row}: {why}");
        }
    }
    let rows: Vec<RowMiss> = whys
        .into_iter()
        .map(RowMiss::Wrong)
        .chain(absent.into_iter().map(RowMiss::Absent))
        .chain(late.into_iter().map(RowMiss::Late))
        .collect();
    if !rows.is_empty() {
        let whys: Vec<String> = rows.iter().map(|r| r.why().to_owned()).collect();
        for why in &whys {
            println!("app: FAIL {why}");
        }
        if !passed {
            println!("---- atld log\n{}", tail(&atld_log, TAIL));
            if fault.is_none() {
                println!("---- app log (last {TAIL} lines)\n{}", tail(&app, TAIL));
            }
            println!(
                "---- services log (last {TAIL} lines)\n{}",
                tail(&services_log, TAIL)
            );
        }
        // the starvation rule (starvation.rs) on every local red; a run whose atld ended or whose app crashed, aborted or was killed is never excused. The samples are read for a local red only
        let samples = if remote {
            None
        } else {
            crate::starvation::live()
        };
        if let Some(code) = rule_red(
            excusable(!remote, atld_exited, fault.as_ref()),
            &rows,
            last_late,
            &app,
            &services_log,
            &atld_log,
            samples.as_ref(),
        ) {
            return Ok(code);
        }
        println!("{}", crate::verdict::gate(gate, &whys));
        return Ok(ExitCode::FAILURE);
    }
    if passed {
        println!("app: pass {}", bridge1.unwrap_or_default().trim());
    }
    if passed && gralloc_ok {
        println!("app: cacerts {cacerts}");
        println!(
            "app: pass fonts {} = pinned hmtx",
            fonts_line.unwrap_or_default()
        );
        println!(
            "app: pass soundpool {} (the audio service answered {})",
            soundpool.unwrap_or_default(),
            SOUNDPOOL_CALLS.join(", ")
        );
        println!(
            "app: pass mediaplayer {} (no media.player lookup)",
            mediaplayer_steps(&app)
        );
        for (service, _, want) in SERVICE_LINES
            .iter()
            .filter(|(_, _, w)| !remote || w.is_some())
        {
            println!(
                "app: pass {service} {}",
                service_want(
                    service,
                    *want,
                    grant_notifications,
                    network_as_wifi,
                    follow_desktop_theme,
                )
            );
        }
        println!("app: pass processes {PROCESSES_WANT}");
        println!("app: pass sysanswers {SYSANSWERS_WANT}");
        println!(
            "app: pass webview-ua {}",
            webview_ua.as_deref().unwrap_or_default()
        );
        for line in judged_lines() {
            println!(
                "app: pass {} {}",
                line.row,
                after(line.prefix).unwrap_or_default()
            );
        }
        if !remote {
            println!(
                "app: pass priority {} ({})",
                priority.as_deref().unwrap_or_default(),
                atl_broker::NiceTiers::host().map_or_else(|e| e.to_string(), |t| t.describe())
            );
        }
        println!(
            "app: pass features {}",
            features.as_deref().unwrap_or_default()
        );
        println!(
            "app: pass media.player {} (answered through the view; setDataSource returned)",
            probe.unwrap_or_default()
        );
        println!(
            "app: pass mediaplayer-wav {MEDIA_WAV_ROUNDS} rounds (prepare, start, seekTo, reset; fd and path), each within {MEDIA_ROUND_BOUND_MS} ms"
        );
        println!(
            "app: pass mediaplayer-reset {MEDIA_RESET_ROUNDS} resets with a seek pending, each within {MEDIA_ROUND_BOUND_MS} ms"
        );
        println!("app: pass mediaplayer-open two players in a row, no \"{VINTF_RACE}\" line");
        println!(
            "app: pass result {RESULT_CHILD}; {RESULT_CANCELED} before main new intent; permission-request {}",
            permission_want(grant_notifications)
        );
        if let Some(n) = es1_compared {
            println!(
                "app: pass es1 {n} pixels match the scene model (libGLESv1_CM.so through the proxies)"
            );
        }
        println!("app: pass ({activity} Activity.onCreate logged after {elapsed:.1?})");
        println!("app: gralloc registered: {}", gralloc_log.trim());
        // the local gate's ok line is the test runner's; a remote run's verdict line is its own, as the headless subset's
        if remote {
            println!("{}", crate::verdict::gate(gate, &[]));
        }
        return Ok(ExitCode::SUCCESS);
    }
    // a run without a marker has its Absent row, so it ended above
    println!(
        "app: FAIL the allocator did not register:\n{}",
        gralloc_log.trim()
    );
    let why = format!("the allocator did not register: {}", gralloc_log.trim());
    println!("{}", crate::verdict::gate(gate, std::slice::from_ref(&why)));
    Ok(ExitCode::FAILURE)
}

/// A remote run's end: waits for the transfer `child` (atld's limit + the margin), checks it, reads the target's end record. (atld rc, atld ended by itself rather than at the limit, the wait's duration).
fn remote_end(
    rt: &Runtime,
    run: &Run,
    mut child: std::process::Child,
) -> Result<(i32, bool, Duration)> {
    let started = Instant::now();
    let bound = REMOTE_LIMIT + crate::run_apk::TRANSFER_MARGIN;
    let status = crate::run_apk::wait_transfer(&mut child, bound, || {})?.with_context(|| {
        format!(
            "the transfer did not end within {} s and was stopped",
            bound.as_secs()
        )
    })?;
    rt.check_end(status, run)?;
    let (rc, _) = crate::run_apk::end_record(&run.scratch).map_err(anyhow::Error::msg)?;
    let atld_exited = !crate::run_apk::stopped_at_limit(rc);
    println!(
        "app: remote run ended after {:.1?}: atld rc {rc} ({})",
        started.elapsed(),
        if atld_exited {
            "its own end"
        } else {
            "the target's limit"
        }
    );
    Ok((rc, atld_exited, started.elapsed()))
}

/// The headless subset's verdict ([`remote`]) once the transfer `child` ends: the target's end record, then the process start ([`MARKER`]), Main's resume ([`MAIN_RESUMED`]), no fault, the bridge1 rows as the local gate judges them, and the fixture's own ELF checks. The rest is printed as skipped.
#[allow(clippy::too_many_arguments)]
fn remote_verdict(
    rt: &Runtime,
    run: &Run,
    child: std::process::Child,
    app_name: &str,
    libs: &[PathBuf],
    deferred: &[&str],
    foreign: bool,
    scene: &Scene,
) -> Result<ExitCode> {
    let (rc, atld_exited, _) = remote_end(rt, run, child)?;
    let read = atl_diag::logfiles::read;
    let app = read(&run.log(app_name));
    let mut whys = jni_fixture::shape_failures(libs)?;
    let passed = app.lines().any(|l| l.contains(MARKER));
    if passed {
        if !app.contains(MAIN_RESUMED) {
            whys.push(format!("no {MAIN_RESUMED:?} line after onCreate"));
        }
        if let Some(f) = fault(&app, atld_exited) {
            whys.push(format!("the app faulted: {f}"));
        }
        match app.lines().find(|l| l.contains(BRIDGE1)) {
            None => whys.push(format!(
                "bridge1: want {BRIDGE1:?}, got {:?}",
                app.lines().find(|l| l.contains("AtlTest: bridge1"))
            )),
            Some(line) => {
                whys.extend(ns_failures(&app, true));
                let rows = bridge1_call_failures(
                    &app,
                    deferred,
                    foreign,
                    &HostFacts::of_remote(&run.scratch),
                );
                whys.extend(rows.iter().map(|r| r.why().to_owned()));
                if !deferred.contains(&"sigsegvRecover")
                    && let Some(why) = sigsegv_report_failure(foreign, &app)
                {
                    whys.push(why);
                }
                if !deferred.contains(&"es1Pixels")
                    && let Err(why) = es1_pixels(&app, scene)
                {
                    whys.push(format!("es1 pixels: {why}"));
                }
                println!("app: remote {}", line.trim());
            }
        }
    } else {
        whys.push(format!("no {MARKER:?} line (atld rc {rc})"));
        println!("---- atld log\n{}", tail(&read(&run.atld_log()), TAIL));
        println!(
            "---- services log (last {TAIL} lines)\n{}",
            tail(&read(&run.log("services")), TAIL)
        );
    }
    if !whys.is_empty() {
        println!("---- app log (last {TAIL} lines)\n{}", tail(&app, TAIL));
    }
    if !deferred.is_empty() {
        println!("app: under QEMU: not claimed (Q7): {}", deferred.join(", "));
    }
    for (row, why) in REMOTE_SKIPPED {
        println!("app: SKIP {row}: {why}");
    }
    for why in &whys {
        println!("app: FAIL {why}");
    }
    println!("{}", crate::verdict::gate("remote app", &whys));
    Ok(if whys.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The app's first fault up to the watch's end (marker + WINDOW_MS), from the log's start: the app's other threads run before onCreate (hwui's RenderThread made its EGL context 50 ms before the marker when it aborted, round-4 run).
/// No marker -> the whole log (the marker wait ran to its end), offsets from its first line: a crash before a late marker must keep the red from the starvation rule ([`excusable`]).
fn fault(app_log: &str, atld_exited: bool) -> Option<String> {
    fault_timed(app_log, atld_exited).map(|(text, _)| text)
}

/// [`fault`] + whether every fault in that span is a binder wait (window::fault_after_timed): only then may the starvation rule weigh the red ([`excusable`]).
fn fault_timed(app_log: &str, atld_exited: bool) -> Option<(String, bool)> {
    // (offsets told from, window end)
    let (ref_ms, to_ms) = match window::verdict(app_log, MARKER, atld_exited, WINDOW_MS).marker_ms {
        Some(marker_ms) => (marker_ms, marker_ms + WINDOW_MS),
        None => {
            let stamps = || app_log.lines().filter_map(window::line_stamp);
            (stamps().min().unwrap_or(0), stamps().max().unwrap_or(0))
        }
    };
    window::fault_after_timed(app_log, 0, to_ms, ref_ms, atld_exited)
}

/// The key whose exact exit total the fixture forces: `Main.channels()` (run once from onCreate) calls `getNotificationChannel` 3 times, each counted `answered` by the services (notification.rs).
/// 3 is not a power of two, so only the exit total reads 3: a SIGKILLed services process leaves its last power-of-two line, 2.
const FORCED_TOTAL: &str =
    "diag: total answered INotificationManager.getNotificationChannel 3 first=";
/// atld's summary lines (atld main.rs print_summary): `atld: summary <n> keys`, then one row per key.
const SUMMARY_PREFIX: &str = "atld: summary ";
/// atld's line for a system process that ended within its grace after SIGTERM (atld main.rs stop_system).
const SERVICES_STOPPED: &str = "atld: stopped services";
/// binderd's orderly-exit line (atl-binderd main.rs EXIT_LINE), written after its counters.
const BINDERD_EXIT: &str = "binderd: exit";
/// Summary rows the gate prints.
const SUMMARY_SHOWN: usize = 5;

/// atld's prop family block (atld main.rs print_summary, atl_diag::FAMILIES): `atld: prop-summary <n> keys`, then its rows.
const PROP_SUMMARY_PREFIX: &str = "atld: prop-summary ";
/// A property every app run reads unset: libEGL's layer loader reads it at EGL init (frameworks/native/opengl/libs/EGL/egl_layers.cpp `LayerLoader::InitLayers`: `GetProperty("debug.gles.layers", "")`),
/// and ATL's area does not set it (a debug knob, unset on devices too). Its count is a lower bound above the API keys' (x>=64 on the run that found the regression), the case the split exists for.
const PROP_FIXTURE: &str = "debug.gles.layers";

/// The rows of atld's summary block, without its `<n> keys` header.
fn summary_rows(atld_log: &str) -> Vec<&str> {
    block_rows(atld_log, SUMMARY_PREFIX)
}

/// The rows of the atld block whose lines start with `prefix`, without its `<n> keys` header.
fn block_rows<'a>(atld_log: &'a str, prefix: &str) -> Vec<&'a str> {
    atld_log
        .lines()
        .filter_map(|l| l.strip_prefix(prefix))
        .filter(|r| !r.ends_with(" keys"))
        .collect()
}

/// atld's `auto` routing of `--cas16`, `--relaxed-float`, `--code-clear` and `--gl-name`: the peer fixture (appCategory game) starts with all four, the app under test (no category) with none. atld's lines are its spawn's `ATL_CAS16_LOCK`, `ATL_RELAXED_FLOAT`, `ATL_CODE_CLEAR` and `ATL_GL_NAME` entries; what they cause is `qemu-spike`'s and `qemu-gl`'s.
fn cas16_failures(atld: &str) -> Vec<String> {
    [
        format!("cas16 lock {XPKG_PACKAGE}: category Game"),
        format!("cas16 stop {FIXTURE_PACKAGE}: category undefined"),
        format!("relaxed-float on {XPKG_PACKAGE}: category Game"),
        format!("relaxed-float off {FIXTURE_PACKAGE}: category undefined"),
        format!("code-clear on {XPKG_PACKAGE}: category Game"),
        format!("code-clear off {FIXTURE_PACKAGE}: category undefined"),
        format!("gl-name on {XPKG_PACKAGE}: category Game"),
        format!("gl-name off {FIXTURE_PACKAGE}: category undefined"),
    ]
    .into_iter()
    .filter(|want| !atld.lines().any(|l| l.ends_with(want.as_str())))
    .map(|want| format!("engine switch: atld logged no {want:?}"))
    .collect()
}

/// Plan diagnostics-misses S17: the prop block lists `prop:miss` [`PROP_FIXTURE`], and the API block holds no `prop:` row (a family's lower bounds never rank there).
fn prop_block_failures(atld: &str) -> Vec<String> {
    let mut whys = Vec::new();
    let want = format!("{} {PROP_FIXTURE} ", atl_diag::PROP_MISS);
    if !block_rows(atld, PROP_SUMMARY_PREFIX)
        .iter()
        .any(|r| r.starts_with(&want))
    {
        whys.push(format!(
            "`{PROP_SUMMARY_PREFIX}` block lists no `{want}x..` row"
        ));
    }
    let family = format!("{}:", atl_diag::PROP_FAMILY);
    if let Some(r) = summary_rows(atld).iter().find(|r| r.starts_with(&family)) {
        whys.push(format!("the API summary block holds a prop row: {r}"));
    }
    whys
}

/// Properties every device sets that every app process reads at start (plan diagnostics-misses S18, the A024 dump and an ATL Bad Piggies run): apexd, base_system.mk, ATMS retrieveSettings, the display density (atl-property-service).
const DEVICE_SET: [&str; 4] = [
    "apex.all.ready",
    "debug.atrace.tags.enableflags",
    "debug.force_rtl",
    "ro.sf.lcd_density",
];

/// S18: the app's own reads of [`DEVICE_SET`] found a value: its log (atl_diag `prop:miss` lines, raw stderr) names none of them.
fn device_set_failures(app_log: &str) -> Vec<String> {
    DEVICE_SET
        .iter()
        .filter(|name| {
            let key = format!("{} {name} ", atl_diag::PROP_MISS);
            app_log.lines().any(|l| l.contains(&key))
        })
        .map(|name| format!("the app read {name} unset (a device sets it)"))
        .collect()
}

/// A summary row's count (`... x<n> +...`) and whether it is exact (`x>=<n>`: a lower bound).
fn row_count(row: &str) -> Option<(u64, bool)> {
    let (_, rest) = row.rsplit_once(" x")?;
    let n = rest.split(' ').next()?;
    match n.strip_prefix(">=") {
        Some(lower) => Some((lower.parse().ok()?, false)),
        None => Some((n.parse().ok()?, true)),
    }
}

/// The end of the run (plan diagnostics-f4 D4): the services stopped by SIGTERM within their grace and wrote the fixture key's exact total (only checked once the app ran: `ran`); atld printed a
/// summary whose first row is exact and whose rows rank by count; binderd ended in order.
fn exit_failures(ran: bool, services: &str, atld: &str, binderd: &str) -> Vec<String> {
    let mut whys = Vec::new();
    if !atld.lines().any(|l| l == SERVICES_STOPPED) {
        whys.push(format!("no `{SERVICES_STOPPED}` line: the services did not end within their grace after SIGTERM"));
    }
    if ran && !services.lines().any(|l| l.starts_with(FORCED_TOTAL)) {
        whys.push(format!("no `{FORCED_TOTAL}...` line in the services log: no exact exit total for the fixture's key"));
    }
    let rows = summary_rows(atld);
    match rows.first() {
        None => whys.push("atld printed no summary row".to_owned()),
        Some(first) if !row_count(first).is_some_and(|(_, exact)| exact) => {
            whys.push(format!(
                "summary's first row is not an exact count: {first}"
            ));
        }
        Some(_) => {
            let counts: Vec<u64> = rows
                .iter()
                .filter_map(|r| row_count(r))
                .map(|c| c.0)
                .collect();
            if counts.windows(2).any(|w| w[0] < w[1]) {
                whys.push(format!("summary not ranked by count: {counts:?}"));
            }
        }
    }
    if !binderd.lines().any(|l| l.starts_with(BINDERD_EXIT)) {
        whys.push(format!("binderd.log holds no `{BINDERD_EXIT}` line"));
    }
    whys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::stamp_text;

    /// The marker wait late: bound 1000 ms, need 100 ms, span 0.5..1.5 s (starvation.rs `samples::load` intervals).
    fn late_marker() -> Miss {
        Miss::Late {
            name: "app-marker".to_owned(),
            why: format!("no marker after {LIMIT:?}"),
            budget: Some(crate::starvation::Budget {
                wait: "app-marker".to_owned(),
                bound: Duration::from_millis(1000),
                need: Some(Duration::from_millis(100)),
                span: atl_host_load::Span {
                    from_ns: crate::starvation::samples::S / 2,
                    to_ns: 3 * crate::starvation::samples::S / 2,
                },
            }),
        }
    }

    /// Stall 490 ms per 0.5 s interval over the 1 s span: stalled 980 ms, 20 ms left < need 100 ms -> undecided. Quiet (10 ms per interval): judged, the red stands.
    #[test]
    fn a_late_marker_on_a_starved_host_is_undecided() {
        use crate::starvation::{Run, red, samples::load};
        let late = late_marker();
        let starved = load(490, 5, 500);
        assert!(
            red(&Run::cpu("app", Some(&starved)), &[&late], "")
                .is_some_and(|r| r.supply().is_some())
        );
        let quiet = load(10, 5, 500);
        assert_eq!(red(&Run::cpu("app", Some(&quiet)), &[&late], ""), None);
    }

    /// Rows all absent after a late watch: the late wait alone. A wrong row beside them: every row as Wrong. No late wait: every row as Wrong.
    #[test]
    fn absent_rows_after_a_late_watch_are_its_consequence() {
        let late = late_marker();
        let (a, b, w) = (
            "a: want x, got None",
            "b: want y, got None",
            "c: want z, got Some(\"q\")",
        );
        let absent = [RowMiss::Absent(a.to_owned()), RowMiss::Absent(b.to_owned())];
        assert_eq!(watch_faults(&absent, Some(&late), None), vec![late.clone()]);
        let mixed = [RowMiss::Absent(a.to_owned()), RowMiss::Wrong(w.to_owned())];
        assert_eq!(
            watch_faults(&mixed, Some(&late), None),
            vec![Miss::Wrong(a.to_owned()), Miss::Wrong(w.to_owned())]
        );
        assert_eq!(
            watch_faults(&absent, None, None),
            vec![Miss::Wrong(a.to_owned()), Miss::Wrong(b.to_owned())]
        );
    }

    /// A measured late row over the samples: starved (1400 ms span, stalled 1372 ms by hand: 98 % of it, the linear rate of `load(490, ..)`; 28 ms left < need 100 ms) -> undecided;
    /// quiet (no stall) -> judged; no samples, or a span outside them -> no budget -> judged.
    #[test]
    fn a_measured_late_on_a_starved_host_is_undecided() {
        use crate::starvation::{Run, red, samples::load};
        let m = Measured {
            wait: "app-test-wait",
            why: "x".to_owned(),
            bound: Duration::from_millis(1000),
            span: Some(Stamps::Wall(1_000_500, 1_001_900)),
        };
        let need = Some(Duration::from_millis(100));
        let starved = load(490, 5, 500);
        let miss = late_miss(&m, Some(&starved), need);
        assert!(
            red(&Run::cpu("app", Some(&starved)), &[&miss], "")
                .is_some_and(|r| r.supply().is_some())
        );
        let quiet = load(0, 5, 500);
        let miss_quiet = late_miss(&m, Some(&quiet), need);
        assert_eq!(
            red(&Run::cpu("app", Some(&quiet)), &[&miss_quiet], ""),
            None
        );
        let no_samples = late_miss(&m, None, need);
        assert_eq!(red(&Run::cpu("app", None), &[&no_samples], ""), None);
        let outside = Measured {
            span: Some(Stamps::Wall(1_003_000, 1_004_000)),
            ..m
        };
        assert!(matches!(
            late_miss(&outside, Some(&starved), need),
            Miss::Late { budget: None, .. }
        ));
    }

    /// A measured late row beside another failing row: two faults, so the red stands even on a starved host.
    #[test]
    fn a_measured_late_next_to_another_row_stays_red() {
        use crate::starvation::{Run, red, samples::load};
        let m = Measured {
            wait: "app-test-wait",
            why: "x".to_owned(),
            bound: Duration::from_millis(1000),
            span: Some(Stamps::Wall(1_000_500, 1_001_900)),
        };
        let starved = load(490, 5, 500);
        let faults = watch_faults(
            &[RowMiss::Late(m), RowMiss::Wrong("x".to_owned())],
            None,
            Some(&starved),
        );
        assert_eq!(faults.len(), 2, "{faults:?}");
        let refs: Vec<&Miss> = faults.iter().collect();
        assert_eq!(red(&Run::cpu("app", Some(&starved)), &refs, ""), None);
    }

    /// A fired timer rules a red with no late watch: judged on the gate's samples when local and atld is up. A remote run and a dead atld are never excused.
    #[test]
    fn a_fired_timer_rules_a_red_without_a_late_watch() {
        use crate::starvation::samples::load;
        let fired = "1001.600 I services: remove task 7: no destroy within 1s at=1001.500\n";
        let rows = [RowMiss::Wrong("x".to_owned())];
        let starved = load(490, 5, 500);
        let red = |local, atld_exited, samples| {
            rule_red(
                excusable(local, atld_exited, None),
                &rows,
                None,
                "",
                fired,
                "",
                Some(samples),
            )
        };
        assert!(red(true, false, &starved).is_some());
        assert!(red(false, false, &starved).is_none());
        assert!(red(true, true, &starved).is_none());
        assert!(red(true, false, &load(10, 5, 500)).is_none());
    }

    /// A late progress wait the host starved (need 100 ms, 980 ms of its 1 s stalled) excuses an all-absent red alone; a binder wait line in the app log (wall 1001 s = mono 1 s, after the
    /// watch's window, so no app fault) is a fired libbinder timer that decides instead: its need is unset, so it is judged and the red stands.
    #[test]
    fn a_binder_wait_line_rules_the_app_red() {
        use crate::starvation::{Budget, samples::load};
        let starved = load(490, 5, 500);
        let progress = Miss::Late {
            name: "progress".to_owned(),
            why: "no progress within 1s".to_owned(),
            budget: Some(Budget {
                wait: "progress".to_owned(),
                bound: Duration::from_secs(1),
                need: Some(Duration::from_millis(100)),
                span: atl_host_load::Span {
                    from_ns: 0,
                    to_ns: 1_000_000_000,
                },
            }),
        };
        let rows = [RowMiss::Absent("x".to_owned())];
        let red = |app: &str| rule_red(true, &rows, Some(&progress), app, "", "", Some(&starved));
        assert!(red("").is_some(), "the late wait alone is starved");
        let app = line(T - 2 * WINDOW_MS, "I", MARKER)
            + &line(
                T + 1000,
                "W",
                "ServiceManagerCppClient: Waited one second for media.player",
            );
        assert_eq!(
            fault(&app, false),
            None,
            "the binder line is outside the watch"
        );
        assert!(red(&app).is_none());
    }

    /// A binder wait alone inside the watch is a fault the starvation rule may weigh (its timer rules it); a crash beside it makes the run never excused, as an atld exit or a remote run does.
    #[test]
    fn a_crash_next_to_a_binder_wait_is_never_excused() {
        let wait = line(T, "I", MARKER)
            + &line(
                T + 100,
                "W",
                "ServiceManagerCppClient: Waited one second for media.player",
            );
        let alone = fault_timed(&wait, false);
        assert!(alone.as_ref().is_some_and(|(_, timed)| *timed), "{alone:?}");
        assert!(excusable(true, false, alone.as_ref()));
        let crashed = fault_timed(
            &(wait + &line(T + 200, "E", "AndroidRuntime: FATAL EXCEPTION: main")),
            false,
        );
        assert!(
            crashed.as_ref().is_some_and(|(_, timed)| !*timed),
            "{crashed:?}"
        );
        assert!(!excusable(true, false, crashed.as_ref()));
        assert!(!excusable(true, true, alone.as_ref()));
        assert!(!excusable(false, false, alone.as_ref()));
    }

    /// A run with no marker through judge's route: the app log `app` (no marker), its fault as judge rows it, the no-marker `Absent` row, and a late marker wait the host starved (need 100 ms,
    /// 980 ms of its 1 s stalled). Some(exit 4) when the rule excuses the red.
    fn no_marker_red(app: &str) -> Option<ExitCode> {
        use crate::starvation::{Budget, samples::load};
        let late = Miss::Late {
            name: "app-marker".to_owned(),
            why: "no marker within 1s".to_owned(),
            budget: Some(Budget {
                wait: "app-marker".to_owned(),
                bound: Duration::from_secs(1),
                need: Some(Duration::from_millis(100)),
                span: atl_host_load::Span {
                    from_ns: 0,
                    to_ns: 1_000_000_000,
                },
            }),
        };
        let fault = fault_timed(app, false);
        let rows: Vec<RowMiss> = fault
            .iter()
            .map(|(f, _)| RowMiss::Wrong(format!("the app faulted: {f}")))
            .chain([RowMiss::Absent("no marker".to_owned())])
            .collect();
        rule_red(
            excusable(true, false, fault.as_ref()),
            &rows,
            Some(&late),
            app,
            "",
            "",
            Some(&load(490, 5, 500)),
        )
    }

    /// No marker: the starved late marker wait alone is undecided; a crash before it is never excused, whatever the host did.
    #[test]
    fn a_crash_before_a_late_marker_is_never_excused() {
        assert!(
            no_marker_red("").is_some(),
            "the late marker alone is starved"
        );
        let crash = line(T, "E", "AndroidRuntime: FATAL EXCEPTION: main");
        assert!(no_marker_red(&crash).is_none(), "a crash is never excused");
        assert!(
            fault_timed(&crash, false).is_some_and(|(_, timed)| !timed),
            "a crash with no marker is a fault"
        );
    }

    /// No marker: a binder wait line is a fault the starvation rule weighs through its fired timer (libbinder's need is unset, so it is judged and the red stands), not an excuse the starved
    /// late marker grants.
    #[test]
    fn a_binder_wait_with_no_marker_is_ruled_by_its_timer() {
        let wait = line(
            T,
            "W",
            "ServiceManagerCppClient: Waited one second for media.player",
        );
        assert!(no_marker_red(&wait).is_none(), "the binder timer is judged");
        assert!(fault_timed(&wait, false).is_some_and(|(_, timed)| timed));
    }

    /// XBD 8.3: the offset is added to local time to reach UTC, so east of Greenwich is negative; expected seconds = hh*3600 + mm*60 + ss with that sign.
    #[test]
    fn posix_tz_std_offset() {
        for (tz, want) in [
            ("CST-8", Some(-8 * 3600)),
            ("UTC0", Some(0)),
            ("EST5EDT,M3.2.0,M11.1.0", Some(5 * 3600)),
            ("<+0545>-5:45", Some(-(5 * 3600 + 45 * 60))),
            ("<-03>3", Some(3 * 3600)),
            ("XYZ+1:02:03", Some(3600 + 2 * 60 + 3)),
            ("UTC", None),
            ("", None),
            ("ABC1:2:3:4", None),
        ] {
            assert_eq!(posix_std_offset_s(tz), want, "{tz:?}");
        }
        let taipei = HostFacts {
            possible: 1,
            online: 1,
            affinity: 1,
            cpuinfo: String::new(),
            zone: "Asia/Taipei\nCST-8\n".to_owned(),
        };
        // UTC+8 = 8 * 3600 * 1000 ms, libcore's getRawOffset for Asia/Taipei
        assert_eq!(
            taipei.zone_want().as_deref(),
            Ok("id=Asia/Taipei raw=28800000")
        );
    }

    /// glibc reads an empty TZ as UTC without a zone file; the probe says so on any host.
    #[test]
    fn zone_probe_empty_tz_is_utc() {
        let out = std::process::Command::new("sh")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TZ", "")
            .args(["-c", ZONE_SH])
            .output()
            .expect("sh runs");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "UTC\nUTC0\n");
    }

    /// The webview-ua judge: the CDD string from WebKit 2.54's measured default passes; a CTS mismatch, the engine's raw 3-part tokens, a missing engine record and a thrown line fail.
    #[test]
    fn webview_ua_judge() {
        let engine = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/60.5 Safari/605.1.15";
        let good = "Mozilla/5.0 (Linux; Android 16; ATL Build/BP2A.1; wv) AppleWebKit/605.1 (KHTML, like Gecko) Version/4.0 Chrome/300.0.0.0 Safari/605.1";
        let line =
            |cts: &str, ua: &str| format!("cts={cts} release=16|model=ATL|id=BP2A.1 ua={ua}");
        assert_eq!(
            webview_ua_why(Some(&line("true", good)), Some(engine)),
            None
        );
        assert!(webview_ua_why(Some(&line("false", good)), Some(engine)).is_some());
        let raw = good.replace("605.1 ", "605.1.15 ");
        assert!(webview_ua_why(Some(&line("true", &raw)), Some(engine)).is_some());
        assert!(webview_ua_why(Some(&line("true", good)), None).is_some());
        assert!(
            webview_ua_why(
                Some("threw=java.lang.UnsupportedOperationException at=x.y"),
                Some(engine)
            )
            .is_some()
        );
        assert!(webview_ua_why(None, Some(engine)).is_some());
    }

    /// The webview-create-window row's verdict (`Want::Once("ok")`): the one `ok` line passes; absent, a second line, a failure line and an empty value each fail.
    #[test]
    fn webview_create_window_judge() {
        let p = WEBVIEW_CREATE_WINDOW.prefix;
        let ok = "01-01 00:00:00.000 I AtlTest: webview-create-window: ok\n";
        assert_eq!(once_why(ok, p, "ok"), None);
        assert!(once_why("I AtlTest: webview-settings: js=true\n", p, "ok").is_some());
        assert!(once_why(&format!("{ok}{ok}"), p, "ok").is_some());
        assert!(
            once_why(
                "I AtlTest: webview-create-window: fail c1 callback: timed out\n",
                p,
                "ok"
            )
            .is_some()
        );
        assert!(once_why("I AtlTest: webview-create-window: \n", p, "ok").is_some());
    }

    /// The features line: AEP is the host's, so it must equal the app's own GL list (`gl-aep`). The break run (no static files), a GL ES mismatch and a probe that disagrees with the app's GL fail.
    #[test]
    fn features_line_judges_presence_probe_and_gles() {
        // the host GL lists AEP and the device advertises it
        let ok = "landscape=true touchscreen=false aep=true gl-aep=true listed=true gles=0x30002 config=0x30002 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1";
        assert_eq!(features_why(Some(ok), true), None);
        let no_aep = "landscape=true touchscreen=false aep=false gl-aep=false listed=true gles=0x30001 config=0x30001 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1";
        assert_eq!(features_why(Some(no_aep), true), None);
        // the switch-off run: no FEATURE_WIFI
        let off = "landscape=true touchscreen=false aep=false gl-aep=false listed=true gles=0x30001 config=0x30001 wifi=false cameras=0 input=1/2/1/1/1/2 req=1/2/1/1";
        assert_eq!(features_why(Some(off), false), None);
        assert!(features_why(Some(off), true).is_some());
        assert!(features_why(Some(ok), false).is_some());
        for bad in [
            // --features-break: no static permission files
            "landscape=false touchscreen=false aep=false gl-aep=false listed=false gles=0x30002 config=0x30002 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1",
            "landscape=true touchscreen=true aep=false gl-aep=false listed=true gles=0x30002 config=0x30002 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1",
            "landscape=true touchscreen=false aep=false gl-aep=false listed=true gles=0x0 config=0x0 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1",
            "landscape=true touchscreen=false aep=false gl-aep=false listed=true gles=0x30002 config=0x30001 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1",
            // the host GL lists AEP, the device does not advertise it
            "landscape=true touchscreen=false aep=false gl-aep=true listed=true gles=0x30002 config=0x30002 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1",
            // advertised, the app's GL does not list it
            "landscape=true touchscreen=false aep=true gl-aep=false listed=true gles=0x30002 config=0x30002 wifi=true cameras=0 input=1/2/1/1/1/2 req=1/2/1/1",
            // a camera claimed by a device that has none
            "landscape=true touchscreen=false aep=true gl-aep=true listed=true gles=0x30002 config=0x30002 wifi=true cameras=1 input=1/2/1/1/1/2 req=1/2/1/1",
            // input fields left undefined
            "landscape=true touchscreen=false aep=true gl-aep=true listed=true gles=0x30002 config=0x30002 wifi=true cameras=0 input=0/0/0/0/0/0 req=0/0/0/0",
        ] {
            assert!(features_why(Some(bad), true).is_some(), "{bad}");
        }
        assert!(features_why(None, true).is_some());
    }

    /// A good end passes; the break (services SIGKILLed: no stop line, only the power-of-two line 2, lower bounds in the summary, no binderd exit line) fails on each count.
    #[test]
    fn exit_failures_need_totals_summary_and_binderd_exit() {
        let services = "diag: count answered INotificationManager.getNotificationChannel 2 at=1.000\n\
                        diag: total answered INotificationManager.getNotificationChannel 3 first=1.000\n";
        let atld = "atld: stopped services\n\
                    atld: summary 2 keys\n\
                    atld: summary unimplemented I.a x5 +0.100s\n\
                    atld: summary refused-parcel P x>=1 +0.400s\n";
        let binderd = "binderd: exit (0 nonzero counters)\n";
        assert!(exit_failures(true, services, atld, binderd).is_empty());
        let killed_services =
            "diag: count answered INotificationManager.getNotificationChannel 2 at=1.000\n";
        let killed_atld = "atld: services: no exit 2s after SIGTERM: killed\n\
                           atld: summary 1 keys\n\
                           atld: summary unimplemented I.a x>=4 +0.100s\n";
        assert_eq!(
            exit_failures(true, killed_services, killed_atld, "").len(),
            4
        );
        // not ranked
        let unranked =
            "atld: stopped services\natld: summary I.a x1 +0.1s\natld: summary I.b x2 +0.2s\n";
        assert_eq!(exit_failures(true, services, unranked, binderd).len(), 1);
    }

    /// S18: a miss line of a device-set name fails once; another name's miss does not.
    #[test]
    fn device_set_names_read_found() {
        let log = "diag: first prop:miss debug.gles.layers 1 at=1\n";
        assert!(device_set_failures(log).is_empty());
        let log = format!("{log}diag: first prop:miss apex.all.ready 1 at=2\n");
        assert_eq!(device_set_failures(&log).len(), 1);
    }

    /// S17: the fixture's row in the prop block passes; a missing prop block row and a `prop:` row in the API block (the regression's shape) each fail once.
    #[test]
    fn prop_block_holds_the_fixture_and_the_api_block_none() {
        let good = "atld: summary 1 keys\n\
                    atld: summary unimplemented I.a x5 +0.100s\n\
                    atld: prop-summary 1 keys\n\
                    atld: prop-summary prop:miss debug.gles.layers x>=64 +0.200s\n";
        assert!(prop_block_failures(good).is_empty());
        let mixed = "atld: summary 2 keys\n\
                     atld: summary prop:miss debug.gles.layers x>=64 +0.200s\n\
                     atld: summary unimplemented I.a x5 +0.100s\n";
        assert_eq!(prop_block_failures(mixed).len(), 2);
    }

    #[test]
    fn cpu_lists_count_as_the_kernel_documents() {
        // cputopology.rst's forms: one range, a single cpu, ranges and singles mixed (0-3 = 4, 8 = 1, 10-11 = 2)
        assert_eq!(cpu_list_count("0-15\n"), Some(16));
        assert_eq!(cpu_list_count("0"), Some(1));
        assert_eq!(cpu_list_count("0-3,8,10-11"), Some(7));
        assert_eq!(cpu_list_count("3-1"), None);
        assert_eq!(cpu_list_count(""), None);
    }

    #[test]
    fn cpuinfo_features_names_the_isa_line() {
        assert_eq!(
            cpuinfo_features("processor\t: 0\nFeatures\t: fp asimd evtstrm\n"),
            "asimd"
        );
        assert_eq!(
            cpuinfo_features("processor\t: 0\nflags\t\t: fpu sse sse2 avx\n"),
            "sse2"
        );
        assert_eq!(
            cpuinfo_features("processor\t: 0\nflags\t\t: fpu sse\n"),
            "none"
        );
    }

    /// cpuinfoView: one text for Java and native, of the native code's ISA; a difference (the bind missing) or the wrong ISA's word fails.
    #[test]
    fn cpuinfo_view_wants_one_text_of_the_guest_isa() {
        assert_eq!(
            cpuinfo_view_why(Some("same features asimd"), true, "sse2"),
            None
        );
        assert_eq!(
            cpuinfo_view_why(Some("same features sse2"), false, "sse2"),
            None
        );
        // the break: Java reads the host's file, the guest the engine's
        assert!(
            cpuinfo_view_why(
                Some("differs java sse2 guest asimd bytes 9000/800"),
                true,
                "sse2"
            )
            .is_some()
        );
        assert!(cpuinfo_view_why(Some("same features sse2"), true, "sse2").is_some());
        assert!(cpuinfo_view_why(Some("same features none"), true, "sse2").is_some());
        assert!(cpuinfo_view_why(None, true, "sse2").is_some());
    }

    const T: u64 = 1_000_000;

    fn line(at: u64, prio: &str, text: &str) -> String {
        format!(
            "{} 34636.4 2 14 {prio} liblog/Tag: {text}\n",
            stamp_text(at)
        )
    }

    /// Each FIXED Android format passes. Fails: RGBA_FP16 (0x16: a float config as the default request's first, round 6's ANGLE result), the host's 16-bit FIXED layout (visual 0: no format, the driver does not hand it out), RGB_888 (PixelFormat.aidl 0x3, not in the list), a visual that is not a number, a placeholder line, and no line.
    #[test]
    fn first_config_visual_must_be_a_fixed_android_format() {
        for v in FIXED_FORMATS {
            assert_eq!(
                first_config_why(Some(&format!("r=8 g=8 b=8 a=8 visual={v}"))),
                None
            );
        }
        assert!(first_config_why(Some("r=16 g=16 b=16 a=16 visual=22")).is_some());
        assert!(first_config_why(Some("r=16 g=16 b=16 a=16 visual=0")).is_some());
        assert!(first_config_why(Some("r=8 g=8 b=8 a=0 visual=3")).is_some());
        assert!(first_config_why(Some("r=8 g=8 b=8 a=8 visual=x")).is_some());
        assert!(first_config_why(Some("no display")).is_some());
        assert!(first_config_why(None).is_some());
    }

    /// Limit 0 (only BACKGROUND reaches the kernel, one way), a GameMode host's 30 (every ask applied), and the breaks' SecurityException.
    #[test]
    fn priority_judged_against_the_tiers() {
        let at = |h| atl_broker::NiceTiers::for_limit(h, 0);
        let one_way = "start=0 lowest=ok/0 background=ok/10 restore=ok/10 foreground=ok/10 java1=0 java10=0 jit=10";
        assert_eq!(priority_why(Some(one_way), at(0)), None);
        let applied = "start=0 lowest=ok/19 background=ok/10 restore=ok/0 foreground=ok/-2 java1=19 java10=-8 jit=9";
        assert_eq!(priority_why(Some(applied), at(30)), None);
        assert!(priority_why(Some(applied), at(0)).is_some());
        // red: the palette stores the number only (the fake before C3), and the JIT pool keeps nice 0
        let stored_only = "start=0 lowest=ok/19 background=ok/10 restore=ok/0 foreground=ok/-2 java1=0 java10=0 jit=0";
        assert!(priority_why(Some(stored_only), at(30)).is_some());
        // H = 0: nothing applies, the JIT pool's 10 is the one value the rule passes
        let no_grant = "start=0 lowest=ok/0 background=ok/10 restore=ok/10 foreground=ok/10 java1=0 java10=0 jit=10";
        assert_eq!(priority_why(Some(no_grant), at(0)), None);
        let lowest_passed =
            "start=0 lowest=ok/19 background=SecurityException/19 restore=ok/19 foreground=ok/19";
        assert!(priority_why(Some(lowest_passed), at(0)).is_some());
        assert!(priority_why(None, at(0)).is_some());
    }

    #[test]
    fn clean_run_has_no_fault() {
        assert_eq!(fault(&line(T, "I", MARKER), false), None);
    }

    #[test]
    fn abort_before_the_marker_is_a_fault() {
        // the round-4 shape: RenderThread's F line, then the main thread's marker
        let log = line(
            T - 50,
            "F",
            "HWUI: Failed to create context, error = EGL_BAD_ATTRIBUTE",
        ) + &line(T, "I", MARKER);
        assert!(fault(&log, false).is_some_and(|f| f.contains("fatal log line")));
    }

    #[test]
    fn death_inside_the_watch_is_a_fault() {
        assert!(fault(&line(T, "I", MARKER), true).is_some());
        let crash = line(T, "I", MARKER) + &line(T + 100, "E", "FATAL EXCEPTION: main");
        assert!(fault(&crash, false).is_some());
    }

    #[test]
    fn asset_row_matches_the_generated_bytes() {
        // the row's digests, recomputed over the bytes write_assets writes (sha2, not the guest's C SHA-256); seek: atl_jni_test.c's ASSET_SEEK
        let seek = 1_000;
        let bytes = asset_bytes();
        let whole = crate::test_apks::sha256_hex(&bytes);
        let tail = crate::test_apks::sha256_hex(&bytes[seek..]);
        let want = format!(
            "stream {whole} deflated {whole} seek {} {tail} buffer {whole} missing null",
            ASSET_LEN - seek
        );
        let row = BRIDGE1_CALLS
            .iter()
            .find(|(n, _)| *n == "assetProbe")
            .map(|(_, v)| *v);
        assert_eq!(row, Some(want.as_str()));
    }

    #[test]
    fn attached_exit_reads_the_dump() {
        // the dump's shape as the palette's LOG(INFO) prints it (sigquit_check in native_load.rs)
        let dump = "I x: palette_fake.cc:54] ----- pid 7 at 2026-12-26 -----\n\
            I x: palette_fake.cc:54] \"atl-left-attached\" prio=5 tid=9 Native\n\
            I x: palette_fake.cc:54] ----- end 7 -----\n";
        assert_eq!(attached_exit_why(dump), None);
        let cut = dump.replace("----- end 7", "");
        assert!(attached_exit_why(&cut).is_some_and(|w| w.contains("written to its end")));
        let gone = dump.replace("atl-left-attached", "other");
        assert!(attached_exit_why(&gone).is_some_and(|w| w.contains("lacks the ended thread")));
        let running = dump.replace(" Native", " Runnable");
        assert!(attached_exit_why(&running).is_some_and(|w| w.contains("want state Native")));
    }
    /// Main.onCreate's MediaPlayer lines when every call behaves as AOSP's does: start() in Idle throws nothing (android_media_MediaPlayer.cpp _start).
    const SEQUENCE: &str = concat!(
        "AtlTest: mediaplayer: new ok\n",
        "AtlTest: mediaplayer: setLooping ok\n",
        "AtlTest: mediaplayer: setVolume ok\n",
        "AtlTest: mediaplayer: start ok\n",
        "AtlTest: mediaplayer: release ok\n",
    );

    #[test]
    fn mediaplayer_sequence_judged_against_the_steps() {
        assert_eq!(player_failures(SEQUENCE), Vec::<String>::new());
        // start() throwing in Idle is wrong: AOSP's _start throws nothing for INVALID_OPERATION
        let threw = SEQUENCE.replace("start ok", "start java.lang.IllegalStateException: null");
        let why = player_failures(&threw);
        assert!(why.iter().any(|w| w.starts_with("mediaplayer start:")));
        // the libmedia_jni break: `new` throws and no later step is logged, so every step fails
        let broken = "AtlTest: mediaplayer: new java.lang.UnsatisfiedLinkError: dlopen failed\n";
        let why = player_failures(broken);
        assert!(why.iter().any(|w| w.starts_with("mediaplayer new:")));
        assert_eq!(why.len(), PLAYER_STEPS.len());
    }

    #[test]
    fn mediaplayer_open_judged_by_race_line_and_probe_run() {
        assert_eq!(
            mediaplayer_open_failures("AtlTest: mediaplayer-open: pair 2 ms\n"),
            Vec::<String>::new()
        );
        // the old build: the race line is in the log
        let old = "AtlTest: mediaplayer-open: pair 1 ms\n\
                   E ServiceManagement: getService: Potential race detected. The VINTF manifest is not being enforced.\n";
        let why = mediaplayer_open_failures(old);
        assert_eq!(why.len(), 1);
        assert!(why[0].contains("1 \"Potential race detected\" lines"));
        // no pair line at all (the probe never ran) fails too
        assert!(mediaplayer_open_failures("")[0].contains("the probe did not run"));
        // a throwing step is named, the pair still judged
        let threw = "AtlTest: mediaplayer-open: step java.lang.IllegalStateException: x\nAtlTest: mediaplayer-open: pair 40 ms\n";
        let why = mediaplayer_open_failures(threw);
        assert_eq!(why.len(), 1);
        assert!(why[0].starts_with("mediaplayer-open: a step threw"));
    }

    /// One slow round among in-bound ones: exactly one Late over its logged Mono stamps, the later rounds still in order. Its span inside the samples gets a budget; one outside
    /// (a clock mismatch) gets none.
    #[test]
    fn a_slow_round_is_one_late_fault() {
        let app = format!(
            "AtlTest: mediaplayer-wav: round 0 ok 40 ms t0=1 t1=2\n\
             AtlTest: mediaplayer-wav: round 1 ok 40 ms t0=3 t1=4\n\
             AtlTest: mediaplayer-wav: round 2 ok {} ms t0=500000000 t1=1900000000\n\
             AtlTest: mediaplayer-wav: round 3 ok 40 ms t0=5 t1=6\n",
            MEDIA_ROUND_BOUND_MS + 500
        );
        let rows = rounds(&app, MEDIA_WAV, MEDIA_WAV_ROUNDS);
        let [RowMiss::Late(m)] = &rows[..] else {
            panic!("want one Late, got {rows:?}")
        };
        assert_eq!(m.span, Some(Stamps::Mono(500_000_000, 1_900_000_000)));
        assert_eq!(m.bound, Duration::from_millis(MEDIA_ROUND_BOUND_MS));
        let samples = crate::starvation::samples::load(490, 5, 500);
        assert!(matches!(
            late_miss(m, Some(&samples), None),
            Miss::Late {
                budget: Some(_),
                ..
            }
        ));
        let outside = Measured {
            span: Some(Stamps::Mono(500_000_000, 9_000_000_000)),
            ..m.clone()
        };
        assert!(matches!(
            late_miss(&outside, Some(&samples), None),
            Miss::Late { budget: None, .. }
        ));
    }

    /// A slow round logged without stamps: Late, but no span, so no budget (judged).
    #[test]
    fn a_round_without_stamps_has_no_budget() {
        let app = format!(
            "AtlTest: mediaplayer-reset: round 0 ok {} ms\n",
            MEDIA_ROUND_BOUND_MS + 500
        );
        let rows = rounds(&app, MEDIA_RESET, 1);
        let [RowMiss::Late(m)] = &rows[..] else {
            panic!("want one Late, got {rows:?}")
        };
        assert_eq!(m.span, None);
        let samples = crate::starvation::samples::load(490, 5, 500);
        assert!(matches!(
            late_miss(m, Some(&samples), None),
            Miss::Late { budget: None, .. }
        ));
    }

    /// A cookie poll that ran its whole window unseen is measured over t0..t0 + window; one cut short stays Wrong (None).
    #[test]
    fn a_cookie_poll_that_ran_out_is_measured() {
        let m = cookie_web_late(r#"visible=false window-us=5000400 t0=500000000 page="""#)
            .expect("a poll that ran out is Late");
        assert_eq!(
            m.span,
            Some(Stamps::Mono(500_000_000, 500_000_000 + 5_000_400_000))
        );
        assert_eq!(m.bound, Duration::from_micros(COOKIE_POLL_US));
        assert_eq!(
            cookie_web_late(r#"visible=false window-us=1200 t0=500000000 page="""#),
            None
        );
        assert_eq!(
            cookie_web_late(r#"visible=true window-us=5000400 t0=500000000 page="""#),
            None
        );
    }

    /// vsyncFrames' log line as atl_jni_test.c prints it, logcat prefix included.
    fn vsync_line(median: i64, period: i64, first: i64, last: i64, frames: i64) -> String {
        format!(
            " I AtlJniTest: vsyncFrames: median step {median} ns, display period {period} ns, first {first} last {last} frames {frames}\n"
        )
    }

    /// A 60 Hz loop whose 7 steps take 33.3 ms each (median over 5/4 of the period): one Late over its first..last frames, bound 7 steps at 5/4 of the period. Starved on a stalled host (233 ms span, 98 % stalled = 228 ms, 5 ms left < need 117 ms); judged on a quiet one.
    #[test]
    fn a_slow_vsync_median_is_measured() {
        use crate::starvation::{Run, red, samples::load};
        const PERIOD: i64 = 16_666_666;
        let l = vsync_loop(&vsync_line(33_333_333, PERIOD, 500_000_000, 733_333_331, 8))
            .expect("8 frames logged");
        assert_eq!(l.took, Duration::from_nanos(233_333_331));
        let m = vsync_late(&l, "vsync 8 bad 0 cadence 0").expect("a slow median is Late");
        assert_eq!(m.span, Some(Stamps::Mono(500_000_000, 733_333_331)));
        // the spec: 7 steps at 5/4 of the 60 Hz period
        assert_eq!(m.bound, Duration::from_nanos(7 * 16_666_666 * 5 / 4));
        let need = Some(Duration::from_nanos(7 * 16_666_666));
        let starved = load(490, 5, 500);
        let miss = late_miss(&m, Some(&starved), need);
        assert!(
            red(&Run::cpu("app", Some(&starved)), &[&miss], "")
                .is_some_and(|r| r.supply().is_some())
        );
        let quiet = load(0, 5, 500);
        let miss_quiet = late_miss(&m, Some(&quiet), need);
        assert_eq!(
            red(&Run::cpu("app", Some(&quiet)), &[&miss_quiet], ""),
            None
        );
    }

    /// A fast loop (median 8 ms, under 3/4 of the period) is no starvation: the row stays Wrong.
    #[test]
    fn a_fast_vsync_is_judged() {
        let l = vsync_loop(&vsync_line(
            8_000_000,
            16_666_666,
            500_000_000,
            556_000_000,
            8,
        ))
        .expect("8 frames logged");
        assert_eq!(vsync_late(&l, "vsync 8 bad 0 cadence 0"), None);
    }

    /// A loop short of VSYNC_FRAMES (5 here, with a slow median) logs no measured loop: judged.
    #[test]
    fn a_short_vsync_count_is_judged() {
        assert_eq!(
            vsync_loop(&vsync_line(
                33_333_333,
                16_666_666,
                500_000_000,
                633_333_331,
                5
            )),
            None
        );
    }

    /// A slow loop with a bad frame: the defect stays Wrong, starvation does not excuse it.
    #[test]
    fn a_vsync_with_a_bad_frame_is_judged() {
        let l = vsync_loop(&vsync_line(
            33_333_333,
            16_666_666,
            500_000_000,
            733_333_331,
            8,
        ))
        .expect("8 frames logged");
        assert_eq!(vsync_late(&l, "vsync 8 bad 1 cadence 0"), None);
    }

    /// round_failures over `app` with the gate's round bound.
    fn rounds(app: &str, prefix: &str, rounds: usize) -> Vec<RowMiss> {
        round_failures(app, prefix, "app-test-round", rounds, MEDIA_ROUND_BOUND_MS)
    }

    #[test]
    fn media_rounds_judged_in_order_and_bound() {
        let whys = |rows: Vec<RowMiss>| -> Vec<String> {
            rows.iter().map(|r| r.why().to_owned()).collect()
        };
        let ok: String = (0..MEDIA_RESET_ROUNDS)
            .map(|i| format!("AtlTest: mediaplayer-reset: round {i} ok 40 ms\n"))
            .collect();
        assert_eq!(rounds(&ok, MEDIA_RESET, MEDIA_RESET_ROUNDS), vec![]);
        // a reset that never returns: its round is missing and the probe's own line names it
        let frozen = "AtlTest: mediaplayer-reset: round 0 ok 40 ms\nAtlTest: mediaplayer-reset: no answer within 40000 ms at reset\n";
        let rows = rounds(frozen, MEDIA_RESET, MEDIA_RESET_ROUNDS);
        assert!(rows.iter().all(|r| matches!(r, RowMiss::Wrong(_))));
        let why = whys(rows);
        assert!(why.iter().any(|w| w.contains("never returned")));
        assert!(why.iter().any(|w| w.contains("1 of 4 rounds ok")));
        // a round over the bound is Late (done all the same); one that threw is Wrong, named where it stands
        let slow = format!(
            "AtlTest: mediaplayer-reset: round 0 ok {} ms\n",
            MEDIA_ROUND_BOUND_MS + 1
        );
        assert!(matches!(
            rounds(&slow, MEDIA_RESET, 1)[..],
            [RowMiss::Late(_)]
        ));
        let threw =
            "AtlTest: mediaplayer-wav: round 0 prepare java.io.IOException: Prepare failed.\n";
        let why = whys(rounds(threw, MEDIA_WAV, MEDIA_WAV_ROUNDS));
        assert!(
            why.iter()
                .any(|w| w.contains("prepare java.io.IOException"))
        );
        assert!(why.iter().any(|w| w.ends_with("0 of 4 rounds ok")));
        // the WAV probe's worker outlives its bound: the probe names the step the round was in
        let hung = "AtlTest: mediaplayer-wav: round 0 ok 1 ms\nAtlTest: mediaplayer-wav: no answer within 40000 ms at reset\n";
        let why = whys(rounds(hung, MEDIA_WAV, MEDIA_WAV_ROUNDS));
        assert!(
            why.iter()
                .any(|w| w.contains("no answer within 40000 ms at reset: round 1 never returned"))
        );
    }

    #[test]
    fn mediaplayer_lookup_counts_only_inside_the_steps() {
        let steps = "AtlTest: mediaplayer: new ok\nAtlTest: mediaplayer: release ok\n";
        assert!(!mediaplayer_looked_up(steps));
        let inside = "AtlTest: mediaplayer: new ok\nW ServiceManagerCppClient: Waited one second for media.player\nAtlTest: mediaplayer: release ok\n";
        assert!(mediaplayer_looked_up(inside));
        // after the steps: the probe's own wait, not J1's lookup
        let after =
            format!("{steps}W ServiceManagerCppClient: Waited one second for media.player\n");
        assert!(!mediaplayer_looked_up(&after));
    }

    /// The app-log lines atl_jni_es1.c writes for `px`: one `row` line each, in liblog's form.
    fn es1_log(px: &[crate::gl_scene::Pixel], w: usize, h: usize) -> String {
        (0..h)
            .map(|y| {
                let hex: String = (0..w)
                    .flat_map(|x| px[y * w + x].rgba)
                    .map(|b| format!("{b:02x}"))
                    .collect();
                format!(" W liblog/AtlEs1: row {y} {hex}\n")
            })
            .collect()
    }

    #[test]
    fn es1_rows_judge_against_the_scene_model() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/gl-probe/es1-scene.toml");
        let scene = Scene::load(&path).expect("the ES1 scene parses");
        let (w, h) = scene.size();
        let px = scene.expect().expect("the model runs");
        let compared = px.iter().filter(|p| !p.edge).count();
        let log = es1_log(&px, w, h);
        assert_eq!(es1_pixels(&log, &scene), Ok(compared));
        // one flipped pixel inside the flat quad [8,24)^2 is judged and named
        let mut bad = px.clone();
        bad[16 * w + 16].rgba[1] ^= 0x10;
        let why = es1_pixels(&es1_log(&bad, w, h), &scene).expect_err("a flipped pixel fails");
        assert!(why.contains("(16,16)"), "{why}");
        // a row missing from the log has no readback
        let missing: String = log
            .lines()
            .filter(|l| !l.contains("row 63 "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(es1_pixels(&missing, &scene).is_err_and(|e| e.contains("no readback")));
        // a row logged twice is refused
        let first = log.lines().next().expect("a row").to_owned();
        assert_eq!(
            es1_pixels(&format!("{log}{first}\n"), &scene),
            Err("row 0 logged twice".to_owned())
        );
    }

    /// The round trip as Main.java and ResultChild.java log it when AOSP's order holds: the child's result, Main's resume, the self-start's cancel, its new intent.
    const ROUND_TRIP: &str = concat!(
        "AtlTest: onCreate reached\n",
        "AtlTest: implicit-none threw ActivityNotFoundException\n",
        "AtlTest: main resumed\n",
        "AtlTest: calling activity=com.example.atltest.Main package=com.example.atltest\n",
        "AtlTest: result child finishing\n",
        "AtlTest: result request=7 code=-1 extra=atl-result-7\n",
        "AtlTest: main resumed\n",
        "AtlTest: result request=9 code=0 extra=none\n",
        "AtlTest: main new intent\n",
        "AtlTest: permission-request request=11 names=[android.permission.POST_NOTIFICATIONS] results=[-1] self=-1\n",
    );

    /// 1440 x 900 x 4 bytes = 5184000 (ARGB_8888); the pre-fix run logged `app=0` (empty maxBounds).
    #[test]
    fn drawing_cache_is_four_bytes_per_display_pixel() {
        assert!(
            drawing_cache_failures("AtlTest: drawing-cache app=5184000 real=1440x900\n").is_empty()
        );
        assert!(
            drawing_cache_failures("AtlTest: drawing-cache app=0 real=1440x900\n")[0]
                .contains("limit 0")
        );
        assert!(
            drawing_cache_failures("AtlTest: drawing-cache app=0 real=0x0\n")[0]
                .contains("limit 0")
        );
        assert!(drawing_cache_failures("AtlTest: onCreate reached\n")[0].contains("no "));
    }

    #[test]
    fn round_trip_as_logged_passes() {
        assert_eq!(result_failures(ROUND_TRIP), Vec::<String>::new());
    }

    #[test]
    fn round_trip_judged_line_by_line() {
        // no child result (the break): the child's line and the cancel's line are both missing, and so is the new intent
        let broken =
            ROUND_TRIP.replace("AtlTest: result request=7 code=-1 extra=atl-result-7\n", "");
        let why = result_failures(&broken);
        assert!(
            why.iter().any(|w| w.starts_with("result 7: want")),
            "{why:?}"
        );
        // a wrong extra is a wrong value, not a missing line
        let wrong = ROUND_TRIP.replace("extra=atl-result-7", "extra=other");
        assert!(
            result_failures(&wrong)
                .iter()
                .any(|w| w.starts_with("result 7: want"))
        );
        // a cancel with a code other than RESULT_CANCELED is wrong too
        let code = ROUND_TRIP.replace("request=9 code=0", "request=9 code=-1");
        assert!(
            result_failures(&code)
                .iter()
                .any(|w| w.starts_with("result 9: want"))
        );
        // PN1: each run judges its own answer (switch off: the dismissal, on: the grant); an answer with no data is neither
        let empty = ROUND_TRIP.replace(
            PERMISSION_DISMISSED,
            "request=11 names=[] results=[] self=-1",
        );
        assert!(
            !permission_failures(&empty, false).is_empty()
                && !permission_failures(&empty, true).is_empty()
        );
        let granted = ROUND_TRIP.replace(PERMISSION_DISMISSED, PERMISSION_GRANTED_BY_DEFAULT);
        assert!(
            permission_failures(&granted, true).is_empty()
                && !permission_failures(&granted, false).is_empty()
        );
        assert!(
            permission_failures(ROUND_TRIP, false).is_empty()
                && !permission_failures(ROUND_TRIP, true).is_empty()
        );
        // a null caller (getCallingActivity unanswered) and a start that did not throw ANFE are each named
        for (from, to, why) in [
            (
                "activity=com.example.atltest.Main package=com.example.atltest",
                "activity=null package=null",
                "AtlTest: calling: want",
            ),
            (
                "implicit-none threw ActivityNotFoundException",
                "implicit-none started",
                "AtlTest: implicit-none: want",
            ),
        ] {
            let other = ROUND_TRIP.replace(from, to);
            assert!(
                result_failures(&other).iter().any(|w| w.starts_with(why)),
                "{to}"
            );
        }
        // nothing logged after the marker: all six required lines are reported
        // 5: the permission line is judged by permission_failures (PN1), so no entry here for it
        assert_eq!(result_failures("AtlTest: onCreate reached\n").len(), 5);
    }

    /// Lines in the shapes Main.java and atl-diag write; each half missing gives its own reason.
    #[test]
    fn result_to_security_needs_the_throw_and_the_count() {
        let app = "I AtlTest: result-to-security threw SecurityException\n";
        let services =
            "diag: first exception:SECURITY IActivityTaskManager.startActivity 1 at=1.000\n";
        assert!(result_to_security_failures(app, services).is_empty());
        assert_eq!(
            result_to_security_failures("I AtlTest: result-to-security returned 0\n", services)
                .len(),
            1
        );
        assert_eq!(
            result_to_security_failures(
                app,
                "diag: first exception:SECURITY IActivityTaskManager.finishActivity 1 at=1.000\n"
            )
            .len(),
            1
        );
    }

    /// The accepted report's count passes; the refusal the untagged-map bug produced, or no line, fails.
    #[test]
    fn dex_load_needs_the_answered_count() {
        let ok = "diag: first answered IPackageManager.notifyDexLoad (not recorded) 1 at=1.000\n";
        assert!(dex_load_failures(ok).is_empty());
        let refused = "diag: first refused-parcel java.util.Map value 1 at=1.000\n\
                       diag: first status:BAD_VALUE IPackageManager.notifyDexLoad 1 at=1.001\n";
        assert_eq!(dex_load_failures(refused).len(), 1);
        assert_eq!(dex_load_failures("").len(), 1);
    }

    /// xpkg-again: open, present, close, twice, in one process that also shows PeerTask's Task; a refused second open, a reused window and a restarted process each fail.
    #[test]
    fn xpkg_again_needs_a_close_between_two_opens() {
        let base = "AtlPeer: task created pid=1\n\
                    atl-composer: ui: opening the window of task 1\n\
                    atl-composer: ui: task 1 first present after_open_ms=4\n";
        let created = "AtlPeer: again created pid=1\n";
        let shown = "atl-composer: ui: opening the window of task 3 as a child window\n\
                     atl-composer: ui: task 3 first present after_open_ms=5\n";
        let closed = "atl-composer: ui: task 3 closed\n";
        let sheet = format!("{created}{shown}{closed}");
        let full = format!("{base}{sheet}{sheet}atl-composer: ui: task 1 closed\n");
        assert_eq!(xpkg_again_failures(&full), Vec::<String>::new());
        let refused = format!("{base}{sheet}{created}");
        assert_eq!(xpkg_again_failures(&refused).len(), 1);
        let reused = format!("{base}{created}{shown}{created}{closed}");
        assert_eq!(xpkg_again_failures(&reused).len(), 1);
        let restarted = format!("{base}{sheet}{}", sheet.replace("pid=1", "pid=2"));
        assert_eq!(xpkg_again_failures(&restarted).len(), 1);
        assert_eq!(xpkg_again_failures("").len(), 2);
    }

    /// The callee side of the cross-package rows: one process start before the NoDisplay activity, the visible one shown (its window added, one handle answer, one child window, plus the two of the
    /// xpkg-again sheets, the parent applied to each when the host exported a handle, counted unparented when it did not). Each part missing gives its own reason.
    #[test]
    fn xpkg_needs_each_callee_fact() {
        let peer = "I AtlPeer: process created pid=7\n\
                    I AtlPeer: result created pid=7 calling=com.example.atltest\n\
                    I AtlPeer: process created pid=9\n\
                    I AtlPeer: visible created pid=9\n\
                    I AtlPeer: visible resumed\n\
                    I AtlPeer: visible finishing\n\
                    I AtlPeer: sender created\n\
                    I AtlPeer: sender starting\n\
                    I AtlPeer: sender result code=-1 third=atl-third-ok/com.example.atlpeer\n\
                    atl-composer: ui: window parent applied task 3\n\
                    I AtlPeer: process created pid=11\n\
                    I AtlPeer: task created pid=11\n\
                    I AtlPeer: task resumed\n\
                    atl-composer: ui: task 4 first present after_open_ms=1\n\
                    atl-composer: ui: window parent applied task 3\n\
                    atl-composer: ui: window parent applied task 3\n\
                    I AtlPeer: process created pid=13\n\
                    I AtlPeer: bg blocked starting\n\
                    I AtlPeer: bg blocked returned\n\
                    I AtlPeer: bg target created case=visible\n";
        let services = "services: task 3 handle exported\n\
                        services: task 3: child window in pid 9, parent exported\n\
                        services: window add com.example.atlpeer/com.example.atlpeer.PeerVisible type 1 attrs 1x1\n\
                        services: window add com.example.atlpeer/com.example.atlpeer.PeerSender type 1 attrs 1x1\n\
                        services: intent sender start com.example.atltest uid=10123 by uid=10124 pid=9 for Some(\"com.example.atltest/com.example.atltest.Xpkg$Third\") at=1.0\n\
                        services: activity start makes task 4 1x1 for Some((\"com.example.atlpeer\", \"com.example.atlpeer.PeerTask\")) opener=0\n\
                        services: window add com.example.atlpeer/com.example.atlpeer.PeerTask type 1 attrs 1x1\n\
                        services: task 4 to front (opener 0)\n\
                        services: task 3: child window in pid 11, parent exported\n\
                        services: task 3: child window in pid 11, parent exported\n\
                        services: activity start aborted (background activity start blocked (the calling uid has no visible activity)): component=Some((\"com.example.atlpeer\", \"com.example.atlpeer.PeerBgTarget\")) flags=0x10000000 request_code=-1 caller=com.example.atlpeer uid=10124 pid=8 at=1.0\n\
                        services: activity start makes task 5 1x1 for Some((\"com.example.atlpeer\", \"com.example.atlpeer.PeerBgTarget\")) opener=0\n\
                        services: window add com.example.atlpeer/com.example.atlpeer.PeerBgTarget type 1 attrs 1x1\n";
        assert_eq!(xpkg_failures(peer, services), Vec::<String>::new());
        // no window of the visible, sender or new-Task activity, no handle answer, no child window (yet three applied parents), no IntentSender start, no new Task, no abort, no allowed start's Task and window
        assert_eq!(xpkg_failures(peer, "").len(), 11);
        // the blocked background start threw (START_CANCELED made an exception) or reached its target; the abort or the allowed start's Task missing or doubled
        let threw = peer.replace(
            "bg blocked returned",
            "bg uncaught java.lang.SecurityException",
        );
        assert_eq!(xpkg_failures(&threw, services).len(), 2);
        let reached = format!("{peer}I AtlPeer: bg target created case=blocked\n");
        assert_eq!(xpkg_failures(&reached, services).len(), 1);
        let not_aborted = services.replace("activity start aborted", "activity start refused");
        assert_eq!(xpkg_failures(peer, &not_aborted).len(), 1);
        let made = services
            .lines()
            .find(|l| l.contains("makes task 5"))
            .unwrap();
        assert_eq!(xpkg_failures(peer, &format!("{services}{made}\n")).len(), 1);
        // the sender never got its result, or the start reached the services twice, or three child windows opened
        let no_result = peer.replace("sender result code=-1", "sender result code=0");
        assert_eq!(xpkg_failures(&no_result, services).len(), 1);
        let twice_sent = format!("{services}{services}");
        assert!(!xpkg_failures(peer, &twice_sent).is_empty());
        // the visible and the sender activity each open a child window when the first's destroy closed the window before the second started
        let two_windows =
            format!("{services}services: task 3: child window in pid 9, parent exported\n");
        let two_applied = format!("{peer}atl-composer: ui: window parent applied task 3\n");
        assert_eq!(xpkg_failures(&two_applied, &two_windows).len(), 0);
        assert_eq!(xpkg_failures(peer, &two_windows).len(), 1);
        let result_window = format!(
            "{services}services: window add com.example.atlpeer/com.example.atlpeer.PeerResult type 1\n"
        );
        assert_eq!(xpkg_failures(peer, &result_window).len(), 1);
        let refused = format!("{services}services: window refused com.example.atlpeer/x: task 3\n");
        assert_eq!(xpkg_failures(peer, &refused).len(), 1);
        // a handle the host exported but the child never applied
        let unapplied = peer.replace("window parent applied", "window parent unsupported");
        assert_eq!(xpkg_failures(&unapplied, services).len(), 1);
        // no handle: the child is counted unparented, and without that count the row fails
        let none = services
            .replace("handle exported", "handle none")
            .replace("parent exported", "parent none (unparented)");
        assert_eq!(xpkg_failures(&unapplied, &none), Vec::<String>::new());
        assert_eq!(
            xpkg_failures(
                &unapplied,
                &none.replace("parent none (unparented)", "parent ?")
            )
            .len(),
            1
        );
        // the NoDisplay activity without its own process start, and a second process start before it
        let no_start = peer.replacen("I AtlPeer: process created pid=7\n", "", 1);
        assert_eq!(xpkg_failures(&no_start, services).len(), 2);
        let twice = format!("I AtlPeer: process created pid=6\n{peer}");
        assert_eq!(xpkg_failures(&twice, services).len(), 1);
        // the visible activity that died
        let died = format!("{peer}I AtlPeer: visible uncaught java.lang.Error\n");
        assert_eq!(xpkg_failures(&died, services).len(), 1);
        // no peer log at all
        assert!(!xpkg_failures("", services).is_empty());
    }

    /// An app uid's unpublished lookup of the name counts; another name's, and a system process's, do not.
    #[test]
    fn service_miss_needs_the_key() {
        let line = |n: &str, uid: u32| {
            format!("diag: first service:miss {n} uid={uid} (not published) 1 at=100.000\n")
        };
        assert!(service_miss_failures(&line(UNSERVED_NAME, 10_000)).is_empty());
        assert_eq!(service_miss_failures(&line("netstats", 10_000)).len(), 1);
        assert_eq!(service_miss_failures(&line(UNSERVED_NAME, 0)).len(), 1);
        assert_eq!(service_miss_failures("").len(), 1);
    }

    /// The shim's failure line fails the row wherever stderr interleaving puts it on the line (seen mid-line in a run log); a log without one passes.
    #[test]
    fn web_spawn_failure_reads_the_shims_line() {
        let ok =
            "1700000000.100 5.000 2 2 I liblog/AtlTest: webview-page: events=started,finished,\n";
        assert_eq!(web_spawn_failure(ok), None);
        let bad = format!(
            "{ok}flatpak-spawn: failed: pidfd of sandbox 147: No such process (os error 3)\naudio-mix: requested=flatpak-spawn: failed: x\n"
        );
        assert_eq!(
            web_spawn_failure(&bad).as_deref(),
            Some(
                "web-process starts: 2 failed, first \"flatpak-spawn: failed: pidfd of sandbox 147: No such process (os error 3)\""
            )
        );
    }

    #[test]
    fn result_must_precede_main_resume() {
        // the child's result logged after Main resumed is the wrong order (AOSP delivers it before the resume)
        let late = concat!(
            "AtlTest: result child finishing\n",
            "AtlTest: main resumed\n",
            "AtlTest: result request=7 code=-1 extra=atl-result-7\n",
        );
        let why = result_failures(late);
        assert!(
            why.iter()
                .any(|w| w.contains("is not Main's first result or resume")),
            "{why:?}"
        );
    }

    #[test]
    fn cancel_must_precede_new_intent() {
        // the self-start's new intent logged before its cancel is the wrong order (ActivityStarter.java:2469)
        let swapped = ROUND_TRIP.replace(
            "AtlTest: result request=9 code=0 extra=none\nAtlTest: main new intent\n",
            "AtlTest: main new intent\nAtlTest: result request=9 code=0 extra=none\n",
        );
        assert!(
            result_failures(&swapped)
                .iter()
                .any(|w| w.contains("comes after the new intent"))
        );
    }

    /// The watch's stop rule ([`watch_on`]) from its definition: on within WINDOW_MS; after it, on only while a line is missing and the last progress is under the stall.
    #[test]
    fn watch_is_bounded_by_progress() {
        let s = Duration::from_secs;
        let window = Duration::from_millis(WINDOW_MS);
        // x1: the base stall, 30 s (literal)
        let stall = s(30);
        // a crash window is always watched, even with nothing missing
        assert!(watch_on(window / 2, window / 2, false, false, stall));
        // after it: everything logged -> done
        assert!(!watch_on(window + s(1), s(0), false, false, stall));
        // a missing line with recent progress -> on
        assert!(watch_on(window + s(1), stall / 2, true, false, stall));
        // no progress for the stall -> off
        assert!(!watch_on(window + s(1), stall, true, false, stall));
        // the flags-* case: a chain past the old whole-chain budget (30 s since the watch) still advancing 8 s ago -> on
        assert!(watch_on(stall * 3, s(8), true, false, stall));
        // a timer running (fgstimeout's 30 s start timeout) with no step for the stall -> on; its end (not timed) -> off
        assert!(watch_on(stall * 2, stall, true, true, stall));
        assert!(!watch_on(stall * 2, stall, true, false, stall));
        // x3: 90 s (literal). The sticky restart's bound at x3 (32 s after the kill, which is progress) is still watched at 31 s; x1's 30 s stops it before that
        assert!(watch_on(window + s(1), s(31), true, false, s(90)));
        assert!(!watch_on(window + s(1), s(31), true, false, stall));
    }

    #[test]
    fn awaited_lines_are_the_round_trip_and_every_async_row() {
        let asyncs = judged_lines().filter(|l| l.timing == Timing::Async).count();
        // nothing logged -> none of the round trip's last line + the Async rows
        assert_eq!(awaited_logged("", false), (0, 1 + asyncs));
        // a flags chain advancing: each logged row counts once
        let one = format!("{}x\n", FLAG_LINES[0].prefix);
        let two = format!("{one}{}y\n", FLAG_LINES[1].prefix);
        assert_eq!(awaited_logged(&one, false).0, 1);
        assert_eq!(awaited_logged(&two, false).0, 2);
        let all: String = std::iter::once(PERMISSION_REQUEST)
            .chain(judged_lines().map(|l| l.prefix))
            .map(|p| format!("{p}v\n"))
            .collect();
        assert_eq!(awaited_logged(&all, false), (1 + asyncs, 1 + asyncs));
        // the live night line counts only in the run that flips the portal
        assert_eq!(awaited_logged("", true), (0, 2 + asyncs));
        assert_eq!(awaited_logged(&format!("{LIVE_NIGHT}x\n"), true).0, 1);
        assert_eq!(awaited_logged(&format!("{LIVE_NIGHT}x\n"), false).0, 0);
    }
}
