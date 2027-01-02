// SPDX-License-Identifier: AGPL-3.0-or-later
//! atld, M2 wiring: starts the system the Android way, each process through the broker, then serves the services' process control until the run ends (step 7).
//! 0. a cgroup subtree of its own (atl_platform_host::cgroup_scope): each app process gets a leaf there.
//! 1. the runtime root `--root` (made fresh): `properties` (the property area of the processes started before the probes, atl-property-service), `properties.d/system` (the run's area after the probes: the services', the zygote's and so every app's, the shell command's),
//!    `system/` (build.prop, `framework/` = the boot jars and shared libraries),
//!    `install/` (the installer's frames of each session, read by the services), `log/<process>.log` (each process's stdout + stderr). The data root (`--data-root`, default the user's `$XDG_DATA_HOME/atl`, kept across runs): `apps/<package>/{apk,data,data_de,external}` and `device/data/{system,dalvik-cache}` (`atl-data-root`).
//! 2. the install sessions: each `--package` (its APK files) is a session the services install at their start (maintainer option I, 2026-11-13): they own the package list; atld does installd's
//!    file work on their request (control `Install`: stage under session names (hard links where possible) + run atl-installer in the broker's installer profile; `Commit`: rename each file by its
//!    parsed split (`base.apk`, `split_<name>.apk`), then the dir to `/data/app/<package>`, create the data dirs).
//! 3. atl-binderd, its admin connection on stdin; the broker holds the other end.
//! 4. AOSP servicemanager as uid 1000 (AID_SYSTEM), the one process that may become context manager. With `--health`: AOSP's health HAL (AID_SYSTEM) on the host's power-supply sysfs. With `--keystore2`: AOSP's KeyMint HAL (uid AID_NOBODY), then keystore2 (AID_KEYSTORE) with its database dir.
//! 5. the zygote (AOSP init's `zygote` service: ZygoteInit with BOOTCLASSPATH from the environment, so ART boots from the boot image where `<ANDROID_ROOT>/framework/<isa>` holds one), then atl-system-services as uid 1000 with the packages and,
//!    as its stdin, the process-control connection (atl_broker::control): it starts app processes (ActivityManager's ProcessList) as forks of the zygote and kills them, here. atld waits for its `services: ready`.
//! 6. `--run-class`: a command as uid `--run-uid` (the shell), `am instrument` for example; its exit ends the run.
//! 7. the control socket `<root>/control.sock` (serve_run_control): `stop` ends the run, `start <package>[/<class>]` is a launcher's tap. An app process ending does not end the run: the services see its death.
//!    Bound before any child starts, answered from here on: a connect never races a child's output, an early command waits.
//!    Control `idle-exit <value>` changes `--idle-exit` of this run, `status` answers `ok <idle-exit> <live app processes> <use>` ([`Host::status`]).
//!    `--idle-exit` (default `0` with `--ui`): the run ends once nothing was in use (the services' `Use`, a request in flight) for that long ([`exit`]).
//!
//! 8. the end (`stop`, the last app's end, the command's exit, SIGINT/SIGTERM): app processes SIGKILLed; the services, gralloc, servicemanager and step 4's daemons SIGTERMed (then SIGKILLed after `--stop-grace-ms`); binderd by its admin
//!    connection; then the ranked summary of every process's `diag:` lines on stderr (`atld: summary ...`, print_summary).
//!
//! Exit status: the command's (passed on by its launcher); 0 after `stop` and after the last app's end; 128 + n after signal n; failure when the services exited. Plan: binderd, servicemanager and the services move into this process later; here each is a process, as `xtask test binder` runs them.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use atl_android_paths::valid_package_name;
use atl_android_paths::{
    DATA, DATA_APP, DATA_USER, DATA_USER_DE, DATA_XDG_CACHE, KEYSTORE_DB, METADATA, PROC_CPUINFO,
    PRODUCT, PROFILES_CUR, PROFILES_REF, PROPERTY_AREA, PROPERTY_AREA_ENV, SDCARD, SHARED_STORAGE,
    SYSTEM, SYSTEM_EXT, SYSTEM_FONTS, SYSTEM_FRAMEWORK, VENDOR,
};
use atl_broker::control::{
    self, ProcessGroup, Request, Response, ScanEnd, StagedName, StartRequest,
};
use atl_broker::installer_end::{self, InstallerEnd};
use atl_broker::{
    AppProcess, AppSpawn, BinderPids, Broker, INSTALLER_UID, LeafLimits, Link, Mount, Process,
    Right, Spawn, Zygote, ZygoteSpawn, gpu, to_log, tree_mounts,
};
use atl_data_root::holder::{
    CONTROL_SOCKET, ENDING, INSTALL_READY, IdleExit, IdleExitArg, READY, STOP_GRACE_MS,
};
use atl_gralloc::node::{self, AllocatorTier, NodeSource, UDMABUF_DEVICE};
use atl_gralloc::vintf;
use atl_platform_host::pipewire_context;
use atl_platform_host::wayland_context::{self, AppContext};
use atld::{art_env, dexopt};

/// A process's desktop contexts ([`Host::contexts`]), held until it ends: the compositor and PipeWire serve its sockets exactly while it lives.
type Held = (Option<AppContext>, Option<pipewire_context::AppContext>);

/// PipeWire contexts made this run (the `contexts=<n>` counter of `pipewire: security context applied`).
static PIPEWIRE_CONTEXTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
use atl_platform_host::{
    DesktopNotification, Notifications, PlatformNotifications, Posted, Urgency,
};
use atl_property_service::{LinearTier, Property};
use atl_services_types::compositor_registry::{self, OverlayMode, TiltKeys};
use atl_services_types::dexopt::Plan;
use atl_services_types::display_model::{Declaration, DisplayModel};
use atl_services_types::native_libs::LIB_DIR_NAME;
use atl_services_types::permission::SYSTEM_PROCESS;
use atl_services_types::system_packages;
use clap::Parser;
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

mod ad_block;
mod app_sizes;
mod applog;
mod cacerts;
mod code_swap;
mod code_view;
mod desktop;
mod exit;
mod idle_dexopt;
use exit::{IdleClock, Usage};
mod cas16;
mod game;
mod host_props;
mod inherit;
mod installed_code;
mod package_cache;
mod processes;
mod scan_pool;
mod usage;
use processes::Processes;
use serde::Deserialize;

#[derive(Parser)]
#[command(about, long_about = None)]
struct Args {
    /// Runtime root (removed and made again). Holds atld's private copies of the sandbox helpers (`helpers/`: atl-sandbox, the shim), which run from there: its filesystem must allow exec.
    #[arg(long)]
    root: PathBuf,
    /// The persistent data root, kept across runs: `apps/<package>/{apk,data,data_de,external}` (each package's code, data, device-protected data, Android/data + obb) and `device/data/` (system state, dalvik-cache).
    /// Default: the user's in the desktop's data dir (Linux: `$XDG_DATA_HOME/atl`, else `~/.local/share/atl`), as a native program keeps its data. A fresh device is a new or empty DIR. Must lie outside `--root`, which is removed at start.
    /// At start, package dirs of the old single tree (`device/data/{app,user/0,user_de/0}/<package>`, `device/external/<package>`) are renamed into `apps/<package>/`; a package present in both is not started.
    #[arg(long, value_name = "DIR")]
    data_root: Option<PathBuf>,
    /// Where the installed apps' launcher entries and icons go, in place of the desktop's data home (`$XDG_DATA_HOME`, else `~/.local/share`); `none`: no entries are written.
    #[arg(long, value_name = "DIR|none")]
    desktop_home: Option<OsString>,
    /// The boot's `LauncherSync` removes nothing: the deliberate-failure check of the desktop-entry gate (test only).
    #[arg(long)]
    no_desktop_sync: bool,
    /// atl-binderd executable.
    #[arg(long)]
    binderd: PathBuf,
    /// atl-sandbox executable: the exec-time sandbox launcher every process but the zygote's children runs under (a web process an app asks for, atl_broker::webspawn, joined to the app's).
    #[arg(long)]
    sandbox: PathBuf,
    /// The `flatpak-spawn` shim (crate atl-flatpak-spawn) every app sandbox shows on its PATH: WebKit's route to the apps' web-process channel (atl_broker::webspawn). Omitted: apps get no channel,
    /// and WebKit's own sandbox then cannot start inside theirs (it aborts at the first page load).
    #[arg(long)]
    flatpak_spawn: Option<PathBuf>,
    /// Web processes start with user namespaces below their own and the host's network: the deliberate-failure check of the webview gate's confinement rows (test only).
    #[arg(long, requires = "flatpak_spawn")]
    loose_web_process: bool,
    /// AOSP servicemanager executable.
    #[arg(long)]
    servicemanager: PathBuf,
    /// atl-system-services executable.
    #[arg(long)]
    services: PathBuf,
    /// atl-gralloc-allocator executable: the graphics allocator HAL (`android.hardware.graphics.allocator.IAllocator/default`), started next to the services with `/dev/dri` and declared in the VINTF manifest servicemanager reads.
    /// Omitted: no graphics buffers (headless runs on a host without a DRM device). The mapper library `mapper.atl.so` it names to libui must be in `--lib-path`.
    #[arg(long)]
    gralloc: Option<PathBuf>,
    /// AOSP's default health HAL executable (`android.hardware.health-service.example`, hardware/interfaces/health/aidl/default): `IHealth/default` over BatteryMonitor, run as AID_SYSTEM (its `.rc`) after
    /// servicemanager with the host's power-supply sysfs read-only (atl_broker::power_supply_sysfs); its VINTF fragment comes with `--vintf-fragment`. The battery services' source.
    /// Omitted: no battery services (BatteryManager is null in apps).
    #[arg(long)]
    health: Option<PathBuf>,
    /// AOSP keystore2 executable (system/security): `IKeystoreService/default` and its companion services, run as AID_KEYSTORE with its database dir (atl_android_paths::keystore_db_host) at /data/misc/keystore, after the KeyMint HAL (`--keymint`).
    /// Omitted: no keystore (apps' AndroidKeyStore finds no service).
    #[arg(long, requires = "keymint")]
    keystore2: Option<PathBuf>,
    /// The KeyMint HAL executable keystore2 uses, AOSP's `android.hardware.security.keymint-service.nonsecure`, run as AID_NOBODY as its `.rc` says.
    #[arg(long, requires = "keystore2")]
    keymint: Option<PathBuf>,
    /// A VINTF manifest fragment (repeat): `<partition>=<file>`, partition `system` or `vendor`; placed in `/<partition>/etc/vintf/manifest/`, where libvintf reads a partition's fragments, as Soong installs `vintf_fragment_modules`.
    #[arg(long = "vintf-fragment", value_parser = vintf_fragment)]
    vintf_fragments: Vec<(String, PathBuf)>,
    /// atl-egl-probe executable: with `--gralloc` and `--ui`, run once (`--display-node`) to ask the desktop's Wayland EGL display which GPU it renders on; gralloc and every app then use that node (atl_gralloc::node).
    /// Headless runs, and displays naming no node, take the node by gralloc's own trial, run in the probe (`--trial-node`) before gralloc starts. Then per render path (`--renderer`), which also reports whether the apps' GPUs import a gralloc buffer: gralloc's allocator tier (node::choose_allocator_tier).
    /// Needed whenever `--gralloc` is given.
    #[arg(long)]
    gpu_probe: Option<PathBuf>,
    /// atl-vulkan-driver-probe executable: with `--gralloc`, run after the node choice (`--icds`, every GPU's grant: an ICD must reach its own GPU to decline) to find the run's GPU's Vulkan drivers; every app process gets them as VK_DRIVER_FILES (node::VK_DRIVER_FILES: the desktop's
    /// Vulkan loader and vulkan.atl.so read the same list), an empty dir for none. Then `--loader-check` in the apps' grant and environment proves the host loader honours it before any app starts. Needed whenever `--gralloc` is given.
    #[arg(long)]
    vk_probe: Option<PathBuf>,
    /// Test only: the loader check runs without VK_DRIVER_FILES, the deliberate break of the ICD scoping: on a host with an ICD outside the run's set the check must fail, naming it.
    #[arg(long)]
    break_vk_driver_files: bool,
    /// atl-engine-cpuinfo executable: for each `--abi` ISA whose engine `.so` a `--file` places (atl-android-paths `engine_library`), run once in the sandbox; its stdout, the guest's /proc/cpuinfo as the engine formats it, is cached as `<root>/cpuinfo.<isa>`
    /// and bound read-only over /proc/cpuinfo of every app process of that ISA, so Java and the runtime read what guest code reads (a device binds the bridge's `cpuinfo.<isa>.txt` the same way). Omitted: no bind; host readers see the host's file.
    #[arg(long)]
    cpuinfo_probe: Option<PathBuf>,
    /// atl-app-launcher executable.
    #[arg(long)]
    launcher: PathBuf,
    /// LD_LIBRARY_PATH of every process: the runtime's libraries.
    #[arg(long)]
    lib_path: OsString,
    /// The ART root (ANDROID_ROOT; com.android.art, com.android.i18n, com.android.tzdata below it).
    #[arg(long)]
    art_root: PathBuf,
    /// A boot classpath jar, in order (repeat); mounted as /system/framework/<file name>.
    #[arg(long = "boot-jar", required = true)]
    boot_jars: Vec<PathBuf>,
    /// The framework's resources, /system/framework/framework-res.apk (AssetManager.FRAMEWORK_APK_PATH: every process's system AssetManager).
    #[arg(long)]
    framework_res: PathBuf,
    /// The converter's build.prop: the property area's source, /system/build.prop.
    #[arg(long)]
    build_prop: PathBuf,
    /// AOSP's font data dir (frameworks/base/data/fonts): its alias.json and fallback_order.json, read as-is; the fonts themselves are the desktop's.
    #[arg(long)]
    font_data: PathBuf,
    /// A file of /system, /vendor, /product, /system_ext or /metadata besides the framework's (repeat): `<host path>=<absolute Android path>`, linked there (the GL driver:
    /// /vendor/lib64/egl/<name>; a preinstalled package: /product/app/<Name>/<Name>.apk, scanned at start).
    #[arg(long = "file", value_parser = partition_file)]
    files: Vec<(PathBuf, PathBuf)>,
    /// A package to install (repeat; session i, in uid order, after the preinstalled packages): a JSON file `{"files": [{"split": null|<name>, "path": <host path>}]}`, base first. None: only the
    /// preinstalled packages.
    #[arg(long = "package")]
    packages: Vec<PathBuf>,
    /// atl-installer executable: AOSP's package parse and native-code install in a VM of its own, run in the broker's installer profile on each session's staged dir.
    #[arg(long)]
    installer: PathBuf,
    /// The api-impl dex (its ParsingPackageUtils.Callback forwarder): the installer VM's `-Djava.class.path`.
    #[arg(long)]
    installer_class_path: PathBuf,
    /// atl-artd executable: AOSP's dexopt service, one call per process, run in the broker's dexopt profile.
    #[arg(long)]
    artd: PathBuf,
    /// A device ABI with its instruction set (repeat, preferred first): `<abi>=<isa>` (arches.toml row key); only ABIs the tree can run: they are `ro.product.cpu.abilist*`, the zygote's `--abi-list` and, forwarded to the services, primaryCpuAbi's instruction sets.
    #[arg(long = "abi", required = true)]
    abis: Vec<String>,
    /// liblog's ANDROID_LOG_TAGS for every app process.
    #[arg(long, default_value = "*:i")]
    log_tags: OsString,
    /// A package whose launcher activity (`<package>/<class>`: that one of its launcher activities) the services start once they are up.
    #[arg(long)]
    launch: Option<String>,
    /// The monitor the services start on (`WxH@hz,dpi,rotation`, atl_services_types::display_model), forwarded to atl-system-services; omitted, the desktop's first monitor (atl-platform-host,
    /// DisplayModel::from_monitor). A window's own report replaces it.
    #[arg(long, value_parser = DisplayModel::parse_arg)]
    monitor: Option<DisplayModel>,
    /// The display declared in dp (`WxH`, atl_services_types::display_model `Declaration`): every app sees this size on the monitor's density, whatever the monitor's size. Omitted: the monitor is
    /// the display.
    #[arg(long, value_parser = Declaration::parse_arg)]
    declare_display: Option<Declaration>,
    /// The headless pointer script, `down:x,y move:x,y up:x,y` (atl-composer `input::parse_script`): every app process gets it as `ro.atl.headless.pointer`, and the app injects it after its first frame. Omitted: no input.
    #[arg(long)]
    headless_pointer: Option<String>,
    /// The UI mode of every app process: `gtk` gives each one a GTK window on its main thread (delivered as `ro.atl.ui`, compositor_registry::UI_PROPERTY). Omitted: headless.
    #[arg(long, value_parser = ["gtk"])]
    ui: Option<String>,
    /// atl-am: run as the shell uid for the control command `start` (a startActivity with no caller app). Omitted: `start` is refused.
    #[arg(long)]
    am: Option<PathBuf>,
    /// atl-screencap: run for the control command `capture` (the shell uid, a display capture of an app's window). Omitted: it is refused.
    #[arg(long)]
    screencap: Option<PathBuf>,
    /// A command to run once the services are up, as ActivityThread's sibling `main` class (zygoteInit runs it): the class, then `--run-arg`s. Its exit ends atld.
    #[arg(long, requires_all = ["run_uid", "run_name"])]
    run_class: Option<String>,
    #[arg(long)]
    run_uid: Option<u32>,
    /// The command's log name (`log/<name>.log`).
    #[arg(long)]
    run_name: Option<String>,
    #[arg(long = "run-arg", allow_hyphen_values = true)]
    run_args: Vec<String>,
    /// The dex jar(s) that hold --run-class (repeat): mounted as /system/framework/<file name> and appended to that command's boot classpath (zygoteInit loads the class with the boot class loader).
    #[arg(long = "run-boot-jar")]
    run_boot_jars: Vec<PathBuf>,
    /// Test only: apps start without the thread-priority rule of the app seccomp filter (atl-broker seccomp.rs), the deliberate-failure check of that rule: without it queued-work-looper dies with SecurityException. The INTERNET rules stay.
    #[arg(long)]
    no_app_seccomp: bool,
    /// The sandboxes' Landlock layer (file-access confinement; namespaces and seccomp are on in every mode): `required` fails a start on a kernel without Landlock;
    /// `when-available` (desktop adaptation for kernels built without it or with it off at boot) enforces it where the kernel has it and otherwise starts without it, each such process logging `landlock absent`.
    #[arg(long, default_value = "required")]
    landlock: atl_broker::Landlock,
    /// A variable every app process gets (repeat): `KEY=VALUE`. The only way besides the desktop's forwarded names (atl-broker app_env::APP_ENV) a value reaches an app; e.g. a run's RUST_LOG or GDK_DEBUG. Not the allocator, the probes or the services.
    #[arg(long = "app-env", value_parser = app_env_var)]
    app_env: Vec<(OsString, OsString)>,
    /// How a translated app's 16-byte cmpxchg runs on a host CPU without such an instruction (riscv64; no effect elsewhere): `auto` takes a hashed lock for games (ApplicationInfo's category), `lock` for every app, `stop` stops the other threads, the exact behaviour.
    #[arg(long, value_enum, default_value_t = cas16::Cas16::Auto)]
    cas16: cas16::Cas16,
    /// Whether a translated app's float may differ from a device's in NaN payloads, flags and estimates, for speed (A64 guest on a riscv64 host; no effect elsewhere): `auto` takes the app's `apps.toml` `relaxed_float`, else on for games (ApplicationInfo's category), `on` / `off` for every app.
    #[arg(long, value_enum, default_value_t = atl_launch::AutoSwitch::Auto)]
    relaxed_float: atl_launch::AutoSwitch,
    /// What a translated app's own code reads as the graphics card's name (`glGetString(GL_RENDERER)`), by which games pick their paths: `auto` takes the app's `apps.toml` `gl_name`, else on for games (ApplicationInfo's category); `on` answers `ATL`, `off` the host driver's name, for every app.
    #[arg(long, value_enum, default_value_t = atl_launch::AutoSwitch::Auto)]
    gl_name: atl_launch::AutoSwitch,
    /// Whether a translated app's engine clears its translated code once, when the load has gone quiet, so that code only the load used is not beside the code of play: `auto` for games (ApplicationInfo's category), `on` / `off` for every app.
    #[arg(long, value_enum, default_value_t = atl_launch::AutoSwitch::Auto)]
    code_clear: atl_launch::AutoSwitch,
    /// Test only: each render-path candidate (atl-broker gpu::RENDER_PATHS) is probed without its device nodes, the deliberate break of the render-path choice: the run must fall back to the baseline, naming the probe failure.
    #[arg(long)]
    break_render_path: bool,
    /// Test only: the host features are written without reading the web engine probe (no FEATURE_WEBVIEW): the deliberate break of the probe's join.
    #[arg(long)]
    break_no_join_webview: bool,
    /// Test only: passed to the services (`--no-ime-death-link`), the deliberate break of the ime gate's death sub-gate.
    #[arg(long)]
    no_ime_death_link: bool,
    /// Test only: passed to the services (`--no-new-intent`), the deliberate break of the start-finish stage's new-intent sub-gate.
    #[arg(long)]
    no_new_intent: bool,
    /// Test only: passed to the services (`--no-activity-result`), the deliberate break of the app gate's result sub-gate: starts owe no result.
    #[arg(long)]
    no_activity_result: bool,
    /// Test only: passed to the services (`--hold-attach-launch`), the deliberate break of the app gate's cross-package sub-gate: records waiting for a process of this name are never launched.
    #[arg(long, value_name = "PROCESS")]
    hold_attach_launch: Option<String>,
    /// Test only: passed to the services (`--no-intent-sender-start`), the deliberate break of the app gate's intent-sender row: startActivityIntentSender starts nothing.
    #[arg(long)]
    no_intent_sender_start: bool,
    /// Test only: passed to the services (`--no-back-finish`), the deliberate break of the dialog gate's back sub-gate.
    #[arg(long)]
    no_back_finish: bool,
    /// Test only: passed to the services (`--no-close-task`), the deliberate break of the tasks stage's Task-close message.
    #[arg(long)]
    no_close_task: bool,
    /// Test only: passed to the services (`--no-bind-service`), the deliberate break of the app gate's bound-service and jobscheduler lines: every bindService answers 0.
    #[arg(long)]
    no_bind_service: bool,
    /// Test only: passed to the services (`--no-job-runner`), the deliberate break of the app gate's jobscheduler line: jobs are stored, never run.
    #[arg(long)]
    no_job_runner: bool,
    /// Test only: passed to the services (`--no-account-add`), the deliberate break of the app gate's account rows: no account is added.
    #[arg(long)]
    no_account_add: bool,
    /// Test only: passed to the services (`--invalidate-owner-check`), the deliberate break of the app gate's invalidate row: invalidateAuthToken refuses a non-authenticator caller.
    #[arg(long)]
    invalidate_owner_check: bool,
    /// What an unhandled Back on an app's root activity does, passed to the services: `minimize` (the window is minimized, the app keeps running; Android 12+) or `close` (the app's window closes).
    #[arg(long, value_parser = ["minimize", "close"], default_value = "minimize")]
    root_back: String,
    /// Which windows an activity's fixed-orientation request reshapes, passed to the services: `every` (a portrait request turns a landscape window portrait, resizeable apps included) or
    /// `unresizeable` (AOSP desktop windowing: only non-resizeable activities).
    #[arg(long, value_parser = ["every", "unresizeable"], default_value = "every")]
    orientation_reshape: String,
    /// Size compat for games, passed to the services: `on` keeps the opening size of a fixed-shape game a resize would relaunch and scales its picture into the window; `off` is AOSP.
    #[arg(long, value_parser = ["on", "off"], default_value = "on")]
    game_size_compat: String,
    /// Test only: passed to the services (`--no-sensor-service`), the deliberate break of the sensors gate's empty stage.
    #[arg(long)]
    no_sensor_service: bool,
    /// Test only: passed to the services (`--omit-service <name>`, repeat), the deliberate break of the app gate's line for that service.
    #[arg(long)]
    omit_service: Vec<String>,
    /// Desktop adaptation: while an app window has focus, held Left / Right (or A / D) tilt the device for accelerometer games, injected as accelerometer data (sensorservice HAL bypass injection); the keys still reach the app.
    /// `auto` (default): the host's real accelerometer when it lists one (a laptop's display accelerometer), the key tilt only on a host without; `on`: the key tilt always, the injected accelerometer then replaces a real one for every app of this atld session; `off`: exact AOSP, no emulation, the real accelerometers as the host lists them.
    /// The value is required: `--tilt-keys on`, not a bare flag; the old `true` / `false` are refused.
    #[arg(long, value_name = "auto|on|off", default_value_t = TiltKeys::Auto)]
    tilt_keys: TiltKeys,
    /// Desktop adaptation: the debug overlay's start state in every app's window (atl-composer `overlay`: fps, render size, scale), drawn outside the app's surfaces. `on` shows it from the start; `off` (default) starts hidden; the chord Right Shift + F12 toggles it either way.
    /// Passed as `ro.atl.overlay`; the value is required (`--debug-overlay on`).
    #[arg(long, value_name = "off|on", default_value_t = OverlayMode::Off)]
    debug_overlay: OverlayMode,
    /// Desktop adaptation: `on` blocks ads: every app with INTERNET reads the host's hosts file followed by the ad hosts of AdAway's list (downloaded at start when missing or a week old), at 0.0.0.0 and ::.
    /// `off` (default): the host's names as they are. The value is required (`--block-ads on`).
    #[arg(long, value_name = "off|on", default_value_t = atl::BlockAds::Off)]
    block_ads: atl::BlockAds,
    /// `off`: no app finds a store's billing service, so no payment sheet opens; `on` (default): as the store provides them.
    #[arg(long, value_name = "on|off", default_value_t = atl::InAppPurchases::On)]
    in_app_purchases: atl::InAppPurchases,
    /// Desktop adaptation: the left mouse button is one finger, its press / drag / release reach the app as touchscreen events (hover and the other buttons stay the mouse's). AOSP has no such conversion and touch-only games ignore the mouse.
    /// On by default, so touch-only apps are usable with a mouse; `--mouse-touch false` is exact AOSP input.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    mouse_touch: bool,
    /// Desktop adaptation: an app whose theme follows the system (DayNight / MODE_NIGHT_FOLLOW_SYSTEM) is dark when the desktop prefers dark: the global configuration's night bits are the desktop's colour scheme
    /// (the settings portal's `org.freedesktop.appearance` `color-scheme`), as read at atld's start; none or an unreachable portal reads as light. AOSP's UiModeManager then answers MODE_NIGHT_AUTO.
    /// On by default; `--follow-desktop-theme false` is exact AOSP's default, a configuration that is always UI_MODE_NIGHT_NO.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    follow_desktop_theme: bool,
    /// Desktop adaptation: an Esc the app leaves unhandled falls back to Back (the keyboard's key map gains ESCAPE `base: fallback BACK`; KeyCharacterMap.getFallbackAction), as a desktop keyboard has no Back key. Pinned AOSP maps plain Esc to nothing.
    /// On by default; `--esc-back false` is exact AOSP's map. Passed to the services, which serve the map.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    esc_back: bool,
    /// Desktop adaptation: the device has Wi-Fi (FEATURE_WIFI, so the `wifi` service runs) and the host's default network, wired or not, is shown to apps as one connected Wi-Fi network
    /// (TYPE_WIFI / TRANSPORT_WIFI, SSID and BSSID redacted). Many apps and stores require Wi-Fi or call WifiManager without a null check.
    /// On by default; `--network-as-wifi false` is exact AOSP for a device without Wi-Fi: no feature, no `wifi` service, the host's network as Ethernet.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    network_as_wifi: bool,
    /// Desktop adaptation: when the run ends by itself (status 0). `0`: as soon as nothing is in use (no window, foreground service, install or instrumentation run, no control request in flight);
    /// `<duration>` (`90s`, `30m`, `2h`): once nothing was in use for that long; `never`: only on `stop`, the `--run-class` command's exit or the services' exit, as AOSP's system_server outlives its apps;
    /// `setting`: the user's `[background] idle_exit` in `apps.toml`. Default: `0` with `--ui`, `never` headless. Control `idle-exit <value>` changes it while the run goes on.
    #[arg(long, value_name = "0|DURATION|never|setting")]
    idle_exit: Option<IdleExitArg>,
    /// Desktop adaptation (the services' headless end rule, plan "Linux conventions"): a process nothing holds (no window, service, receiver, provider) ends this many ms after its last
    /// holding change, once its uid is idle. Default 60000 = AOSP's BACKGROUND_SETTLE_TIME (ActivityManagerConstants.java:253), so a cold start lives one settle period. Passed to the services.
    #[arg(long, default_value_t = 60_000)]
    empty_process_grace_ms: u64,
    /// Desktop adaptation (M29): a window's close ends its processes' services with no restart. `false` = AOSP: the services of a killed process restart when STICKY (killServicesLocked allowRestart).
    /// Passed to the services.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    window_close_stops_services: bool,
    /// Desktop adaptation: a package whose live activity its own update killed (a store updating itself, an app updated while on screen) has its launcher started again once the update is
    /// published. `false` = AOSP: it stays stopped until the user starts it. Passed to the services.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    relaunch_after_update: bool,
    /// Desktop adaptation (OD5): POST_NOTIFICATIONS starts granted (GRANTED_BY_DEFAULT) for each runtime-model app whose permission state is created (boot, install). `false` = AOSP: denied until the user grants it.
    /// Passed to the services; a switch flipped later does not change states already made.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    grant_notifications: bool,
    /// Desktop adaptation: first-boot setup is AOSP's Provision's, which sets DEVICE_PROVISIONED and USER_SETUP_COMPLETE with no question asked; a vendor setup wizard (a phone's out-of-box
    /// screens, e.g. from an imported GApps set) is not started as the boot's HOME. `false` = AOSP: the HOME activity of the highest priority, the wizard included. Passed to the services.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    skip_setup_wizard: bool,
    /// Desktop adaptation: a multi-arch package (`android:multiArch`) installs with the native libraries it has for each ABI width, as AOSP does below target SDK 35. A package imported for another CPU (an arm64 GApps set on an x86_64 host, run through the native bridge) carries none of the host's libraries,
    /// which AOSP's `forceMultiArchNativeLibsMatch` rule (target SDK 35+: `INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS`, -131) assumes a store serves. `false` = AOSP: refused. Passed to every installer run (installs, boot rescans, scans).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    partial_multi_arch: bool,
    /// Decision D2 (per-app "start at login", default off): a package named here gets LOCKED_BOOT_COMPLETED and BOOT_COMPLETED when the services start (repeat). A package not named is
    /// opted out for this run. Passed to the services.
    #[arg(long = "autostart", value_name = "PACKAGE")]
    autostart: Vec<String>,
    /// Key tilt knob (refused with `--tilt-keys off`): the angle a held key reaches, degrees (default: atl-services `TiltConfig::default`).
    #[arg(long)]
    tilt_max_deg: Option<f32>,
    /// Key tilt knob (refused with `--tilt-keys off`): ms from level to the full angle and back.
    #[arg(long)]
    tilt_ramp_ms: Option<u32>,
    /// Key tilt knob (refused with `--tilt-keys off`): the injected events' period, ms.
    #[arg(long)]
    tilt_period_ms: Option<u32>,
    /// Test only, key tilt knob (refused with `--tilt-keys off`): each app's tilt injects a 90 deg probe reading until its first focus (atl-services `TiltConfig::probe_unfocused`), the misbehaving injector of the sensors gate's focus sub-gate.
    #[arg(long)]
    tilt_probe_unfocused: bool,
    /// Test only: passed to the services (`--no-sensor-focus-check`), the deliberate break of the sensors gate's focus sub-gate.
    #[arg(long)]
    no_sensor_focus_check: bool,
    /// Test only: apps start with `--no-audio-service` (their launcher serves neither AudioFlinger nor AudioPolicyService), the deliberate break of the audio gate.
    #[arg(long)]
    no_audio_service: bool,
    /// Test only: apps start with `--break-cblk` (their AudioFlinger's tracks get a control block one buffer short), the audio gate's second break.
    #[arg(long)]
    break_cblk: bool,
    /// Test only: apps start with `--no-media-player-service` (their launcher serves no media.player), the deliberate break of the media player gate.
    #[arg(long)]
    no_media_player_service: bool,
    /// Test only: apps start with `--break-mix` (their AudioFlinger's mixer plays silence), the audio gate's third break.
    #[arg(long)]
    break_mix: bool,
    /// Test only: the install compile writes a class loader context no app has, so ART rejects the compiled code (the dexopt gate's break).
    #[arg(long)]
    break_dexopt_context: bool,
    /// Test only: the zygote starts without `-Xjitsaveprofilinginfo`, so no app saves its profile (the dexopt gate's first profile break).
    #[arg(long)]
    break_profile_option: bool,
    /// Test only: every app's `cur` profile dir is read-only, so its saver cannot write `primary.prof` (the dexopt gate's second profile break).
    #[arg(long)]
    break_profile_readonly: bool,
    /// How long one install's compile may take, ms, all APKs together; the default is artd's own limit for one dex2oat (installs wait on one lane).
    #[arg(long, default_value_t = DEXOPT_LIMIT_MS)]
    dexopt_limit_ms: u64,
    /// Test only: the idle compile misbehaves (the dexopt gate's breaks).
    #[arg(long, value_enum)]
    break_idle_dexopt: Option<idle_dexopt::Break>,
    /// How long, ms, each system process (the services, gralloc, servicemanager, binderd) gets at the run's end between its stop request (SIGTERM; binderd: its admin connection closed) and
    /// SIGKILL: what it takes to write its exit totals (`diag: total`) and end. App processes are SIGKILLed, as AOSP kills them. The C4 config's CLI layer: no TOML layer exists yet.
    #[arg(long, default_value_t = STOP_GRACE_MS)]
    stop_grace_ms: u64,
    /// C4 `prop_diag.max_keys`: distinct `prop:` keys each process counts before further unknown names count `prop:overflow keys` (atl_diag::count_capped); every process reads it as
    /// `ro.atl.diag.prop-max-keys` (atl_diag::PROP_MAX_KEYS_PROPERTY).
    #[arg(long, default_value_t = atl_diag::PROP_MAX_KEYS_DEFAULT)]
    prop_diag_max_keys: usize,
    /// C4 `prop_diag.summary_rows`: rows of the `atld: prop-summary` block (the full list stays in each process's log).
    #[arg(long, default_value_t = PROP_SUMMARY_ROWS)]
    prop_diag_summary_rows: usize,
    /// App log capture (atld applog, journald's `RateLimitIntervalSec=`; also each liblog daemon's logdw log: keystore2, the KeyMint HAL): the window, ms, of `--log-rate-burst`.
    #[arg(long, default_value_t = applog::RATE_INTERVAL_MS_DEFAULT)]
    log_rate_interval_ms: u64,
    /// App log capture (journald's `RateLimitBurst=`): lines an app process may log per window; the rest is dropped and counted. 0: no rate limit.
    #[arg(long, default_value_t = applog::RATE_BURST_DEFAULT)]
    log_rate_burst: u64,
    /// App log capture (journald's `SystemMaxUse=`): bytes an app process's log may hold: 1/4 head (`<name>.log`), the rest a tail ring (`<name>.log.1` newest .. `.4`) whose oldest segment is
    /// retired and counted when a new one starts. 0: no bound.
    #[arg(long, default_value_t = applog::MAX_BYTES_DEFAULT)]
    log_max_bytes: u64,
}

/// `prop_diag.summary_rows` default [est]: one terminal screen beside the API block; the device diff (plan S18) reads the logs, not this block.
const PROP_SUMMARY_ROWS: usize = 20;

/// Android uids (system/core/libcutils/include/private/android_filesystem_config.h): AID_SYSTEM, AID_KEYSTORE (keystore2.rc `user keystore`), AID_SHELL, AID_NOBODY (the KeyMint HAL's .rc `user nobody`).
const AID_SYSTEM: u32 = 1000;
const AID_KEYSTORE: u32 = 1017;
const AID_SHELL: u32 = 2000;
const AID_NOBODY: u32 = 9999;
/// The installer's context: AOSP parses packages in system_server (PackageManagerService); the installer holds no binder, so only its own view of itself could read it.
const INSTALLER_CONTEXT: &str = atl_sepolicy::domains::SYSTEM_SERVER;

/// The host file a `--file` row places at the Android path `at`. `files`: the rows as [`partition_file`] keeps them, the Android path relative to `/`.
fn placed_file<'a>(files: &'a [(PathBuf, PathBuf)], at: &str) -> Result<&'a Path> {
    files
        .iter()
        .find(|(_, a)| Path::new("/").join(a) == Path::new(at))
        .map(|(host, _)| host.as_path())
        .with_context(|| format!("no --file places {at}"))
}

/// The image's plat_seapp_contexts (a `--file` at atl_android_paths::SEAPP_CONTEXTS, from the converter's sepolicy goal): every app process's context comes from it, so a run without it does not start.
fn load_seapp(files: &[(PathBuf, PathBuf)]) -> Result<atl_sepolicy::Seapp> {
    let host = placed_file(files, atl_android_paths::SEAPP_CONTEXTS)?;
    let text =
        std::fs::read_to_string(host).with_context(|| format!("reading {}", host.display()))?;
    Ok(atl_sepolicy::Seapp::parse(&text)?)
}

/// How often the run checks that the services still run while it waits for its end: a dead services process is noticed within this.
const SERVICES_POLL: Duration = Duration::from_millis(200);
/// What atl-system-services prints once registered.
const READY_LINE: &str = "services: ready";
/// What atl-gralloc-allocator prints once registered: `gralloc: ready (<DRM node>)`.
const GRALLOC_READY_LINE: &str = "gralloc: ready";
/// framework-res's installed name in /system/framework (AssetManager.FRAMEWORK_APK_PATH_DEVICE).
const FRAMEWORK_RES: &str = "framework-res.apk";
/// The target SDK of a process that is not an app (the shell's `am`): 0 = the platform's level, bionic's own meaning (atl-app-launcher args).
const PLATFORM_SDK: i32 = 0;

fn log(msg: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "atld: {msg}");
}

/// A desktop monitor as [`DisplayModel::from_monitor`].
fn monitor_model(m: &atl_platform_host::Monitor) -> DisplayModel {
    DisplayModel::from_monitor(
        m.size.width,
        m.size.height,
        m.refresh_hz,
        m.scale.get(),
        m.rotation.quarter_turns(),
        m.physical_mm.map(|mm| (mm.width, mm.height)),
    )
}

/// The desktop's monitors in DisplayModel's argument form, logged.
fn monitor_args(monitors: &[atl_platform_host::Monitor]) -> Vec<String> {
    let args: Vec<String> = monitors.iter().map(|m| monitor_model(m).to_arg()).collect();
    log(format_args!(
        "display: desktop monitors [{}]",
        args.join(" ")
    ));
    if monitors.iter().any(|m| m.physical_mm.is_none()) {
        log(format_args!(
            "display: a monitor reports no panel size: physical dpi = density"
        ));
    }
    args
}

/// The desktop's monitors now and followed for the run (atl-platform-host). No desktop: none listed, never changing, and atld says why.
fn host_monitors(
    source: &impl atl_platform_host::MonitorSource,
) -> std::io::Result<Arc<FollowedMonitors>> {
    let (changes_tx, changes) = channel();
    let first = source.follow(changes_tx).unwrap_or_else(|e| {
        log(format_args!("display: {e}; no monitor listed"));
        Vec::new()
    });
    let monitors = Arc::new(FollowedMonitors::new(monitor_args(&first)));
    let pump = Arc::clone(&monitors);
    std::thread::Builder::new()
        .name("monitors-pump".into())
        .spawn(move || {
            for now in changes {
                pump.set(monitor_args(&now));
            }
        })?;
    Ok(monitors)
}

/// The monitor the services start on without `--monitor`: the first listed (Wayland has no primary), else the default.
/// A start value only: a window's own monitor replaces it (registry REPORT_MONITOR), as does a change every monitor agrees on with no window open.
fn start_monitor(listed: &[String]) -> DisplayModel {
    let model = listed
        .first()
        .and_then(|m| DisplayModel::parse_arg(m).ok())
        .unwrap_or_else(|| {
            log(format_args!("display: the default display"));
            DisplayModel::default()
        });
    log(format_args!("display: start {}", model.to_arg()));
    model
}

/// A host value the services follow: the value now and the wait for its next change (one blocked lane thread per waiting services call).
struct Followed<T> {
    state: Mutex<FollowedState<T>>,
    changed: std::sync::Condvar,
}

struct FollowedState<T> {
    value: T,
    /// the run is ending: no waiter waits any more
    closed: bool,
}

/// The desktop's dark/light preference ([`Request::NightChange`]).
type DesktopNight = Followed<bool>;
/// The host's default network ([`Request::Network`], [`Request::NetworkChange`]).
type FollowedNetwork = Followed<Option<atl_platform_host::DefaultNetwork>>;
/// The desktop's monitors, each in DisplayModel's argument form ([`Request::MonitorsChange`]).
type FollowedMonitors = Followed<Vec<String>>;

impl<T: Clone + PartialEq> Followed<T> {
    fn new(value: T) -> Self {
        Followed {
            state: Mutex::new(FollowedState {
                value,
                closed: false,
            }),
            changed: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FollowedState<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self) -> T {
        self.lock().value.clone()
    }

    fn set(&self, value: T) {
        self.lock().value = value;
        self.changed.notify_all();
    }

    /// The run is ending: every wait returns `None`, so the control connection's lane ends with it instead of holding the teardown for its grace.
    fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// Blocks until the value differs from `seen`, then returns it; `None` once the run is ending.
    fn wait_change(&self, seen: T) -> Option<T> {
        let mut state = self.lock();
        while !state.closed && state.value == seen {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        (!state.closed).then(|| state.value.clone())
    }
}

/// `--follow-desktop-theme`: the services' `--desktop-night` arguments (none when off: the services keep AOSP's night and the portal is not asked) and the live preference when the later changes can be followed.
/// The watch starts before the read that seeds the value (a change in between would be missed); a pump thread feeds each change to the returned [`DesktopNight`].
/// A portal that is not there or answers nothing usable is no preference = light (AOSP's default) without live changes, said once here; there is no retry.
fn desktop_night(
    follow: bool,
    source: &impl atl_platform_host::ColorSchemeSource,
) -> (Vec<OsString>, Option<Arc<DesktopNight>>) {
    if !follow {
        return (Vec::new(), None);
    }
    let (changes_tx, changes) = channel();
    let watched = source.watch(changes_tx);
    let scheme = match source.color_scheme() {
        Ok(scheme) => scheme,
        Err(e) => {
            log(format_args!("color scheme: {e}; no preference, light"));
            return (night_args(false), None);
        }
    };
    log(format_args!("color scheme: {scheme:?}"));
    let night = Arc::new(DesktopNight::new(scheme.is_dark()));
    let live = match watched {
        Ok(()) => {
            let pump = Arc::clone(&night);
            std::thread::Builder::new()
                .name("color-scheme-pump".into())
                .spawn(move || {
                    for scheme in changes {
                        log(format_args!("color scheme: {scheme:?}"));
                        pump.set(scheme.is_dark());
                    }
                })
                .map_err(|e| log(format_args!("color scheme: no watch thread: {e}")))
                .is_ok()
        }
        Err(e) => {
            log(format_args!(
                "color scheme: {e}; later changes are not followed"
            ));
            false
        }
    };
    (night_args(scheme.is_dark()), live.then_some(night))
}

/// The services' `--desktop-night` arguments.
fn night_args(dark: bool) -> Vec<OsString> {
    vec![
        "--desktop-night".into(),
        if dark { "dark" } else { "light" }.into(),
    ]
}

/// NetworkMonitor.INITIAL_REEVALUATE_DELAY_MS and MAX_REEVALUATE_DELAY_MS: the wait after a failed validation, doubled each time.
const REEVALUATE_FIRST: Duration = Duration::from_secs(1);
const REEVALUATE_MAX: Duration = Duration::from_secs(10 * 60);

/// The host's default network, read here (outside every sandbox, as a native program reads it: GIO reaches NetworkManager) for the system services, and followed for the run.
/// The first value is the default route's network, read before this returns. Without a route the host may still reach the Internet through its HTTP proxy: that network appears once a request through the proxy
/// succeeded ([`follow_network`]), never from the setting alone. The watch starts before the first read, so no change is missed. Unreadable = none, said so.
fn host_network(
    source: impl atl_platform_host::NetworkSource + 'static,
) -> std::io::Result<Arc<FollowedNetwork>> {
    let (changed_tx, changed) = channel();
    if let Err(e) = source.watch(changed_tx) {
        log(format_args!("network: {e}; later changes are not followed"));
    }
    let network = Arc::new(FollowedNetwork::new(routed_network(&source)));
    let followed = Arc::clone(&network);
    std::thread::Builder::new()
        .name("host-network".into())
        .spawn(move || follow_network(&source, &changed, &followed, REEVALUATE_FIRST))?;
    Ok(network)
}

fn routed_network(
    source: &impl atl_platform_host::NetworkSource,
) -> Option<atl_platform_host::DefaultNetwork> {
    source.default_network().unwrap_or_else(|e| {
        log(format_args!("network: {e}; no default network"));
        None
    })
}

/// Keeps `network` the host's: read again at each change. Without a default route the proxy is asked: a success stands until the next change (as a validated network's does in AOSP),
/// a failure is no network and is tried again after `first`, doubled up to [`REEVALUATE_MAX`]. Ends when the watch ends, or with the process.
fn follow_network(
    source: &impl atl_platform_host::NetworkSource,
    changed: &std::sync::mpsc::Receiver<()>,
    network: &FollowedNetwork,
    first: Duration,
) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut delay = first;
    loop {
        let mut retry = false;
        let now = routed_network(source).or_else(|| {
            source.proxy_network().unwrap_or_else(|e| {
                log(format_args!(
                    "network: {e}; no network, next try in {delay:?}"
                ));
                retry = true;
                None
            })
        });
        network.set(now);
        let woken = if retry {
            changed.recv_timeout(delay)
        } else {
            changed.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match woken {
            Ok(()) => {
                delay = first;
                while changed.try_recv().is_ok() {}
            }
            Err(RecvTimeoutError::Timeout) => delay = (delay * 2).min(REEVALUATE_MAX),
            // no watch: a proxy may still come up
            Err(RecvTimeoutError::Disconnected) if retry => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(REEVALUATE_MAX);
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// A package to install, as xtask writes it: one install session.
#[derive(Deserialize)]
struct PackageSource {
    /// base first
    files: Vec<PackageFile>,
}

/// One APK of a session. Which file is the base and what each split is called comes from the installer's parse, not from here.
#[derive(Deserialize, Clone)]
struct PackageFile {
    path: PathBuf,
}

impl PackageFile {
    /// Its session name: the source's file name, as `pm install-multiple` writes each file (PackageManagerShellCommand.doWriteSplits). It must end in `.apk`: the cluster parse sees only those
    /// (ApkLiteParseUtils.isApkFile), so another name would be dropped without a word.
    fn session_name(&self) -> Result<String> {
        let name = self
            .path
            .file_name()
            .with_context(|| format!("{}: no file name", self.path.display()))?
            .to_string_lossy()
            .into_owned();
        ensure!(
            name.ends_with(".apk"),
            "{name}: a session file must end in .apk"
        );
        Ok(name)
    }
}

/// Puts `from` at `to` without a second copy where the filesystem allows: a hard link, else a copy (another filesystem). The staged dir is mounted read-only into the installer, so nothing
/// it runs (AOSP's hole punching in the APK among it) can change the linked source.
fn stage_file(from: &Path, to: &Path) -> Result<()> {
    if std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to).with_context(|| format!("staging {}", from.display()))?;
    Ok(())
}

/// `FileUtils.isValidExtFilename` as PackageInstallerSession applies it to a target name: non-empty, not `.`/`..`, no NUL or `/`.
fn valid_ext_filename(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['\0', '/'])
}

/// The kernel log of a daemon whose libbase logs there (servicemanager: main.cpp `InitLogging(argv, KernelLogger)`, so every ALOG and LOG of it goes to the kernel log). init's
/// `file /dev/kmsg w` hands the daemon an fd in `ANDROID_FILE__dev_kmsg` (libbase logging.cpp `OpenKmsg`, any O_WRONLY fd); here that fd is the process's stderr, a pipe atld reads into `log`
/// as logcat lines ([`kernel_line`]), stamped when read; servicemanager's null lookups become counted `diag:` lines instead ([`LookupMisses`]).
fn kernel_log_to_log(spawn: &mut Spawn, log: &Path) -> Result<std::thread::JoinHandle<()>> {
    let (reader, writer) = std::io::pipe().context("kernel log pipe")?;
    let out = std::fs::OpenOptions::new().append(true).open(log)?;
    spawn.stdout = writer.try_clone()?.into();
    spawn.stderr = writer.into();
    spawn
        .env
        .push(("ANDROID_FILE__dev_kmsg".into(), STDERR_FD.into()));
    std::thread::Builder::new()
        .name("kmsg".into())
        .spawn(move || {
            let mut out = out;
            let mut misses = LookupMisses::default();
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let text = match lookup_miss(&line) {
                    Some(miss) => misses.count(&miss),
                    None => Some(kernel_line(&line)),
                };
                if let Some(text) = text {
                    let _ = out.write_all(text.as_bytes());
                }
            }
            // the daemon ended: its lookups' exact totals, as a process that counts its own writes them on an orderly exit
            for total in atl_diag::total_lines(atl_diag::SERVICE_MISS) {
                let _ = writeln!(out, "{total}");
            }
        })
        .context("kernel log thread")
}

/// Distinct `service:miss` keys counted before further ones count `service:miss:overflow keys`: any app can look up names of its own making [est: AOSP's SystemServiceRegistry names under 200].
const LOOKUP_MISS_MAX_KEYS: usize = 1024;

/// A null lookup as the patched servicemanager logs it (patches/aosp/frameworks/native 0013 `logLookupMiss`): `ATL lookup miss uid=<uid> (<why>) name=<name>`.
#[derive(Debug, PartialEq, Eq)]
struct LookupMiss {
    /// the counter's api field: `<name> uid=<uid> (<why>)`
    key: String,
    /// waitForService's lookup, which asks again every second until the name is registered
    waiting: bool,
}

/// `line` of the kernel log pipe as a [`LookupMiss`], if it is one.
fn lookup_miss(line: &str) -> Option<LookupMiss> {
    let (_, message) = line.split_once(": ")?;
    let rest = message.strip_prefix("ATL lookup miss uid=")?;
    let (uid, rest) = rest.split_once(" (")?;
    let (why, name) = rest.split_once(") name=")?;
    Some(LookupMiss {
        key: format!("{name} uid={uid} ({why})"),
        waiting: why.ends_with(", waiting"),
    })
}

/// Counts null lookups; a waiting one once per key.
#[derive(Default)]
struct LookupMisses {
    waited: BTreeSet<String>,
}

impl LookupMisses {
    /// The log line `miss` is due, if any.
    fn count(&mut self, miss: &LookupMiss) -> Option<String> {
        if miss.waiting {
            if self.waited.contains(&miss.key) || self.waited.len() >= LOOKUP_MISS_MAX_KEYS {
                return None;
            }
            self.waited.insert(miss.key.clone());
        }
        atl_diag::count_line(atl_diag::SERVICE_MISS, &miss.key, LOOKUP_MISS_MAX_KEYS)
            .map(|l| format!("{l}\n"))
    }
}

/// The logd write socket of a daemon that logs through liblog (keystore2, the KeyMint HAL: android_logger): on Android logd listens at /dev/socket/logdw; here atld binds one per daemon at `sock`
/// (atl-services-types `serve_logdw`, the app launcher's receiver), bound at that path in the daemon's sandbox, and appends each record to `log` as a logcat line. Environment only, no daemon change.
/// Written through the app log's bound ([`bounded_copier`]: rate window, byte budget, drops counted), as an app can make these daemons log at will (keystore2 logs every error it answers but
/// KEY_NOT_FOUND, error.rs `into_logged_binder`). The copier runs as long as atld: the socket never closes.
fn logdw_to_log(
    mounts: &mut Vec<Mount>,
    sock: &Path,
    name: &str,
    log: &Path,
    limits: applog::Limits,
) -> Result<()> {
    let (out, _copier) = bounded_copier(name, log, limits)?;
    atl_services_types::logcat::serve_logdw(sock, move |line| {
        let _ = (&out).write_all(line.as_bytes());
    })?;
    mounts.push(Mount {
        host: sock.to_owned(),
        at: atl_services_types::logcat::LOGDW.into(),
        // connect(2) on a socket file needs write access to it
        writable: true,
    });
    Ok(())
}

/// A pipe whose read end a thread copies into `log` + its tail ring (appended) under `limits` ([`applog`]); a drop also gives one atld line, `log <name>: suppressed ...`, when the pipe ends.
fn bounded_copier(
    name: &str,
    path: &Path,
    limits: applog::Limits,
) -> Result<(std::io::PipeWriter, std::thread::JoinHandle<()>)> {
    let (reader, writer) = std::io::pipe().context("log pipe")?;
    let mut out = applog::Files::open(path)?;
    let name = name.to_owned();
    let copier = std::thread::Builder::new()
        .name("app-log".into())
        .spawn(move || {
            match applog::copy_bounded(BufReader::new(reader), &mut out, limits, Instant::now) {
                Ok(d) if d.lines > 0 => log(format_args!(
                    "log {name}: suppressed {} lines ({} bytes)",
                    d.lines, d.bytes
                )),
                Ok(_) => {}
                Err(e) => log(format_args!("log {name}: {e}")),
            }
        })
        .context("log copier thread")?;
    Ok((writer, copier))
}

/// The log bounds of `--log-rate-*` / `--log-max-bytes` ([`applog::Limits`]).
fn log_limits(a: &Args) -> applog::Limits {
    applog::Limits {
        rate: (a.log_rate_burst > 0).then(|| {
            (
                Duration::from_millis(a.log_rate_interval_ms),
                a.log_rate_burst,
            )
        }),
        size: (a.log_max_bytes > 0).then(|| applog::Size::of_budget(a.log_max_bytes)),
    }
}

/// stderr's fd number, the `ANDROID_FILE__dev_kmsg` value of [`kernel_log_to_log`].
const STDERR_FD: &str = "2";

/// One line of a [`kernel_log_to_log`] pipe: KernelLogLine's `<level>tag: message` (libbase logging.cpp) as a logcat line (atl-services-types `logcat::format`, source `kmsg`, pid 0: the pipe
/// carries no sender), stamped now; any other line (a sandbox's, a crash's) kept as written.
fn kernel_line(line: &str) -> String {
    use atl_services_types::logcat::{self, Level, Record};
    let parsed = line.strip_prefix('<').and_then(|rest| {
        let (level, rest) = rest.split_once('>')?;
        let (tag, message) = rest.split_once(": ")?;
        Some((level.parse::<u8>().ok()?, tag, message))
    });
    let Some((level, tag, message)) = parsed else {
        return format!("{line}\n");
    };
    // the inverse of KernelLogLine's kLogSeverityToKernelLogLevel: VERBOSE and DEBUG -> 7, INFO 6, WARNING 4, ERROR 3, FATAL 2
    let level = match level {
        7 => Level::Debug,
        6 | 5 => Level::Info,
        4 => Level::Warn,
        3 => Level::Error,
        _ => Level::Fatal,
    };
    logcat::format(&Record {
        monotonic: logcat::monotonic_now(),
        realtime: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default(),
        pid: 0,
        tid: 0,
        source: "kmsg",
        tag,
        level,
        location: None,
        message,
    })
}

/// The runtime root's layout: `root` is removed and made again at start; `data_root` (`--data-root`, `atl-data-root`) is kept across runs.
struct Root {
    root: PathBuf,
    data_root: PathBuf,
    /// What can be made again, beside `data_root` ([`atl_data_root::cache_root`]).
    cache_root: PathBuf,
}

impl Root {
    fn system(&self) -> PathBuf {
        self.root.join("system")
    }
    fn vendor(&self) -> PathBuf {
        self.root.join("vendor")
    }
    /// Every partition of [`FILE_PARTITIONS`], each at `/<name>`: host dir and Android path.
    fn partitions(&self) -> [(PathBuf, &'static str); FILE_PARTITIONS.len()] {
        FILE_PARTITIONS.map(|at| (self.root.join(at.trim_start_matches('/')), at))
    }
    /// The partitions holding preinstalled packages beside /system (atl-services-types `system_packages`), each at `/<name>`: host dir and Android path.
    fn package_partitions(&self) -> [(PathBuf, &'static str); 2] {
        [
            (self.root.join("product"), PRODUCT),
            (self.root.join("system_ext"), SYSTEM_EXT),
        ]
    }
    /// /data's state not kept per package: `system/`, `dalvik-cache/`, install staging.
    fn data(&self) -> PathBuf {
        atl_data_root::device_data(&self.data_root)
    }
    /// `package`'s dir `item` (`apps/<package>/<item>`).
    fn package(&self, package: &str, item: atl_data_root::Item) -> PathBuf {
        atl_data_root::package_dir(&self.data_root, package, item)
    }
    fn properties(&self) -> PathBuf {
        self.root.join("properties")
    }
    /// The run's area after the probes: the services', the zygote's (so every app process's) and the shell command's.
    fn run_properties(&self) -> PathBuf {
        self.root.join("properties.d").join("system")
    }
    fn log(&self, name: &str) -> PathBuf {
        self.root.join("log").join(format!("{name}.log"))
    }
    /// The empty dir every atl-sandbox launch mounts its root on (atl_broker `Broker::start`).
    fn stage(&self) -> PathBuf {
        self.root.join("stage")
    }
    /// atld's private copies of the helper executables the broker binds or runs ([`pin_helper`]).
    fn helpers(&self) -> PathBuf {
        self.root.join("helpers")
    }
}

/// A private copy of helper executable `exe` in `dir` (under the runtime root, which only this atld uses), for the broker to bind and run for atld's whole life.
/// Why: a bind mount pins the dentry it was made from, and every app's sandbox binds the shim again from the zygote's view (atl_broker zygote.rs); once the host file is replaced
/// (a rebuild re-linking it, a package upgrade) that dentry is unlinked and the kernel refuses the bind (ENOENT), so the app never starts. A file nobody else writes stays linked.
fn pin_helper(dir: &Path, exe: &Path) -> Result<PathBuf> {
    let name = exe
        .file_name()
        .with_context(|| format!("{}: no file name", exe.display()))?;
    std::fs::create_dir_all(dir)?;
    let at = dir.join(name);
    // fs::copy keeps the mode bits (executable)
    std::fs::copy(exe, &at)
        .with_context(|| format!("pinning {} at {}", exe.display(), at.display()))?;
    Ok(at)
}

/// `/system/framework/<file name of host>`: a link to `host` (the host's tree is visible in the sandbox), the sandbox path of the file.
fn link_into_framework(r: &Root, host: &Path) -> Result<String> {
    let name = host
        .file_name()
        .with_context(|| format!("{}: no file name", host.display()))?;
    let at = r.system().join("framework").join(name);
    ensure!(
        !at.exists(),
        "two framework files named {}",
        name.to_string_lossy()
    );
    std::os::unix::fs::symlink(std::path::absolute(host)?, &at)?;
    Ok(format!("{SYSTEM_FRAMEWORK}/{}", name.to_string_lossy()))
}

/// The system CA store below /system (cacerts.rs); the staged ART root's `etc/security/cacerts` links to it.
const CACERTS: &str = "etc/security/cacerts";
/// The LLNDK list below /system on a device without VNDK (public_libraries.cpp `kLlndkLibrariesNoVndkFile`).
const LLNDK_LIBRARIES: &str = "etc/llndk.libraries.txt";

/// The system font list from the desktop's (atl-fonts): `/system/etc/font_fallback.xml` (SystemFonts.FONTS_XML) and the legacy `/system/etc/fonts.xml`, each face named `<k>/<file>` below /system/fonts.
/// Returns the host dirs of the faces: dir k is bound read-only at /system/fonts/<k> into every app (empty mount points made here, since /system is read-only inside).
/// No sans-serif on the desktop fails the start: Typeface.setSystemFontMap needs DEFAULT_FAMILY.
/// Logs what the desktop lacks: one line per fallback group with a missing face (install hint), then the counted `diag` line (atl-fonts report).
fn font_layout(a: &Args, r: &Root) -> Result<Vec<PathBuf>> {
    let data = |f: &str| {
        let p = a.font_data.join(f);
        std::fs::read_to_string(&p).with_context(|| p.display().to_string())
    };
    let table = atl_fonts_table::Table::parse(atl_fonts_table::FONTS_TOML)?;
    let src = atl_platform_host::PlatformFonts::new()?;
    let model = atl_fonts::build(
        &src,
        &atl_fonts::FileReader,
        &table,
        atl_fonts_table::parse_aliases(&data("alias.json")?)?,
        &atl_fonts_table::parse_order(&data("fallback_order.json")?)?,
    )?;
    for line in atl_fonts::report(
        &model,
        &atl_fonts_table::groups(atl_fonts_table::DEPS_TOML)?,
    ) {
        log(format_args!("fonts: {line}"));
    }
    let etc = r.system().join("etc");
    std::fs::create_dir_all(&etc)?;
    std::fs::write(etc.join("font_fallback.xml"), model.font_fallback_xml())?;
    std::fs::write(etc.join("fonts.xml"), model.fonts_xml())?;
    for k in 0..model.dirs.len() {
        std::fs::create_dir_all(r.system().join("fonts").join(k.to_string()))?;
    }
    Ok(model.dirs)
}

/// fontconfig's paths a UI app reads (atl_platform_host::app_access), read-only at their own paths.
fn font_mounts() -> Result<Vec<Mount>> {
    Ok(atl_platform_host::app_access::fontconfig_paths()?
        .iter()
        .map(|p| ro_at_own_path(p))
        .collect())
}

/// What atld's own display probes (atl-egl-probe, before any app) read from the desktop: the compositor socket as-is ([`probe_socket`]) and [`font_mounts`]; no app code runs in them, so no security context.
fn desktop_mounts(ui: bool) -> Result<Vec<Mount>> {
    let socket = probe_socket(atl_platform_host::app_access::wayland_socket(), ui)?;
    Ok(socket.into_iter().chain(font_mounts()?).collect())
}

/// The display probes' compositor socket. A UI run without one is an error: it cannot show a window. A headless run's renderer probe asks the display too, and `no Wayland display` is one of its answers (node::choose_allocator_tier).
fn probe_socket(socket: Option<PathBuf>, ui: bool) -> Result<Option<Mount>> {
    if ui && socket.is_none() {
        bail!("--ui: no compositor socket (WAYLAND_DISPLAY / XDG_RUNTIME_DIR)");
    }
    Ok(socket.as_deref().map(ro_at_own_path))
}

/// The compositor a UI run's apps connect to: its socket (atl_platform_host::app_access::wayland_socket) and, where it offers `wp_security_context_manager_v1`, the per-process contexts an app connects through instead
/// (its sandbox shows its context socket at the compositor socket's path; the compositor withholds its privileged globals from it). Without the protocol the app sees the socket as-is.
struct Wayland {
    socket: PathBuf,
    contexts: Option<wayland_context::Contexts>,
}

impl Wayland {
    /// Probes the compositor once; logs `wayland: security context available|unavailable (<reason>)`. No compositor socket is an error: a UI run without one cannot show a window.
    fn probe() -> Result<Self> {
        let socket = atl_platform_host::app_access::wayland_socket()
            .context("--ui: no compositor socket (WAYLAND_DISPLAY / XDG_RUNTIME_DIR)")?;
        let contexts = match wayland_context::Contexts::probe(&socket) {
            wayland_context::Probe::Available(c) => {
                log(format_args!(
                    "wayland: security context available (engine {})",
                    wayland_context::SANDBOX_ENGINE
                ));
                Some(c)
            }
            wayland_context::Probe::Unavailable(why) => {
                log(format_args!(
                    "wayland: security context unavailable ({why}): apps get the compositor socket as-is"
                ));
                None
            }
        };
        Ok(Self { socket, contexts })
    }
}

/// The desktop's PipeWire as apps reach it: its socket (atl_platform_host::app_access::pipewire_socket) and, where PipeWire offers SecurityContext, atld's permission manager: each app process
/// gets its own context socket at the PipeWire socket's path, never the socket itself (pipewire_context module doc: tiers enforced / write-restricted).
struct PipeWire {
    socket: PathBuf,
    manager: Option<pipewire_context::Manager>,
}

impl PipeWire {
    /// Probes PipeWire once; logs `pipewire: security context available tier=<tier> (...)|unavailable (<reason>)`. None: no PipeWire socket (apps' tracks fail).
    fn probe() -> Option<Self> {
        let socket = atl_platform_host::app_access::pipewire_socket()?;
        let manager = match pipewire_context::Manager::start(&socket) {
            pipewire_context::Probe::Available(m) => {
                let observed = m.probe().observed();
                match m.tier() {
                    pipewire_context::Tier::Enforced => log(format_args!(
                        "pipewire: security context available tier=enforced {observed} (session manager grants context clients nothing; atld grants own objects, sinks, sources by RECORD_AUDIO/CAMERA)"
                    )),
                    pipewire_context::Tier::WriteRestricted => log(format_args!(
                        "pipewire: security context available tier=write-restricted {observed} (session manager grants the probe client's access value something; apps use pipewire.access=restricted, proven read without write/metadata: capture not restricted)"
                    )),
                }
                Some(m)
            }
            pipewire_context::Probe::Unavailable(why) => {
                log(format_args!(
                    "pipewire: security context unavailable ({why}): apps get the PipeWire socket as-is (whole graph, capture, write)"
                ));
                None
            }
        };
        Some(Self { socket, manager })
    }
}

/// /system/framework/<name> of each boot jar, the boot classpath as the sandbox sees it; /system's CA store from the distro bundle.
/// `files`: every file placed in the root, the `--file` rows and the partition sources (`partitions`), each (host, path below the root).
fn system_layout(a: &Args, r: &Root, files: &[(PathBuf, PathBuf)]) -> Result<Vec<String>> {
    let framework = r.system().join("framework");
    std::fs::create_dir_all(&framework)?;
    // every partition exists, empty or not: each is bound into the sandboxes
    for (host, _) in r.partitions() {
        std::fs::create_dir_all(host)?;
    }
    std::fs::copy(&a.build_prop, r.system().join("build.prop"))?;
    // AOSP generates it from the LLNDK modules; libnativeloader reads it for every product/vendor-domain classloader namespace (public_libraries.cpp kLlndkLibrariesNoVndkFile) and aborts
    // without it. Empty: no LLNDK row is a guest provider yet, and host namespaces do not enforce.
    std::fs::create_dir_all(r.system().join("etc"))?;
    std::fs::write(r.system().join(LLNDK_LIBRARIES), "")?;
    std::os::unix::fs::symlink(
        std::path::absolute(&a.framework_res)?,
        framework.join(FRAMEWORK_RES),
    )?;
    let boot = a
        .boot_jars
        .iter()
        .map(|jar| link_into_framework(r, jar))
        .collect::<Result<Vec<_>>>()?;
    cacerts::write_store(&cacerts::distro_bundle()?, &r.system().join(CACERTS))?;
    for (host, rel) in files {
        let at = r.root.join(rel);
        ensure!(!at.exists(), "two files at {}", at.display());
        std::fs::create_dir_all(at.parent().context("a path below a partition")?)?;
        if atl_android_paths::staged_as_file(rel) {
            stage_file(host, &at)?;
        } else {
            std::os::unix::fs::symlink(std::path::absolute(host)?, &at)?;
        }
    }
    Ok(boot)
}

/// The VINTF manifests servicemanager reads (libvintf's default paths): `/system/etc/vintf/manifest.xml` (framework) and `/vendor/etc/vintf/manifest.xml` (device), which declares the graphics HALs when `--gralloc` is given.
/// servicemanager refuses to register an undeclared @VintfStability service and answers `isDeclared` from these (libui checks it before it loads the mapper).
fn vintf_layout(a: &Args, r: &Root) -> Result<()> {
    for (dir, kind, hals) in [
        (r.system(), "framework", String::new()),
        (
            r.vendor(),
            "device",
            if a.gralloc.is_some() {
                vintf::device_hals()
            } else {
                String::new()
            },
        ),
    ] {
        let d = dir.join("etc/vintf");
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join("manifest.xml"), vintf::manifest(kind, &hals))?;
    }
    for (partition, file) in &a.vintf_fragments {
        let dir = r.root.join(partition).join("etc/vintf/manifest");
        std::fs::create_dir_all(&dir)?;
        let name = file
            .file_name()
            .with_context(|| format!("--vintf-fragment {}: no file name", file.display()))?;
        std::fs::copy(file, dir.join(name))
            .with_context(|| format!("--vintf-fragment {}", file.display()))?;
    }
    Ok(())
}

/// `--vintf-fragment`'s `<partition>=<file>`: the partitions whose fragments servicemanager's libvintf reads here (system: framework manifest, vendor: device manifest).
fn vintf_fragment(s: &str) -> Result<(String, PathBuf), String> {
    match s.split_once('=') {
        Some((p @ ("system" | "vendor"), f)) if !f.is_empty() => Ok((p.to_owned(), f.into())),
        _ => Err(format!("{s:?}: want system=<file> or vendor=<file>")),
    }
}

/// The vendor permission file atld writes with the features it derives from this host and the desktop settings (atl_services_types::system_config format); the services read it with the
/// partitions' other permission files (`--partitions`). The vendor partition, as a device's hardware features come from its vendor build.
const HOST_FEATURES_FILE: &str = "etc/permissions/atl_host_hardware.xml";
/// AOSP's frameworks/native/data/etc/android.hardware.touchscreen.xml: a touchscreen, which also offers faketouch.
const FEATURES_TOUCHSCREEN: [(&str, i32); 2] = [
    ("android.hardware.touchscreen", 0),
    ("android.hardware.faketouch", 0),
];
/// PackageManager.FEATURE_OPENGLES_EXTENSION_PACK (frameworks/native/data/etc/android.hardware.opengles.aep.xml).
const FEATURE_OPENGLES_AEP: (&str, i32) = ("android.hardware.opengles.aep", 0);
/// PackageManager.FEATURE_WEBVIEW (frameworks/native/data/etc/android.software.webview.xml): declared when the web engine module loads (the `webview-probe` process, webview plan S6); absent -> apps
/// get AOSP's no-WebView device (getProvider throws UnsupportedOperationException). The provider package ships with every runtime; without the feature AOSP never asks for it.
const FEATURE_WEBVIEW: (&str, i32) = ("android.software.webview", 0);
/// PackageManager.FEATURE_WIFI (frameworks/native/data/etc/android.hardware.wifi.xml): `--network-as-wifi`. The services start `wifi` and present the network as Wi-Fi from it alone.
const FEATURE_WIFI: (&str, i32) = ("android.hardware.wifi", 0);
/// PackageManager.FEATURE_SENSOR_ACCELEROMETER (frameworks/native/data/etc/android.hardware.sensor.accelerometer.xml): declared exactly when the run has an accelerometer ([`accelerometer_source`]: the host's or the key tilt's), so hasSystemFeature and <uses-feature> filtering agree with what SensorManager lists.
const FEATURE_SENSOR_ACCELEROMETER: (&str, i32) = ("android.hardware.sensor.accelerometer", 0);
/// atld's first argument that makes it the web engine probe instead of a run: load the module (atl_platform_ui::probe_web_engine), say why on stderr, exit 0 when it loaded. atld starts it through
/// the broker with the apps' library path, so the module resolves as an app's first WebView call resolves it, and GTK never loads into atld.
const PROBE_WEB_ENGINE: &str = "--probe-web-engine";

/// The [`PROBE_WEB_ENGINE`] process.
fn probe_web_engine_main() -> ExitCode {
    match atl_platform_ui::probe_web_engine() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(format_args!("webview-probe: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// The device's extension pack and GLES version for a probed host GL, both the host's: AOSP keeps one device-wide list and the driver answers per context (gl-honesty M74 D1). The version is unset unless GL_VERSION is GLES's.
fn device_gl(gl_version: &str, aep: bool) -> (bool, Option<Property>) {
    (aep, atl_property_service::gles_version(gl_version))
}

/// Writes [`HOST_FEATURES_FILE`] (also when empty: the file says which run found nothing) and logs `features: host <names>`.
fn host_features_layout(r: &Root, features: &[(&str, i32)]) -> Result<()> {
    let path = r.vendor().join(HOST_FEATURES_FILE);
    ensure!(!path.exists(), "two files at {}", path.display());
    std::fs::create_dir_all(path.parent().context("a file below etc")?)?;
    std::fs::write(
        &path,
        atl_services_types::system_config::permissions_xml(features)?,
    )?;
    let names: Vec<&str> = features.iter().map(|(n, _)| *n).collect();
    log(format_args!("features: host [{}]", names.join(" ")));
    Ok(())
}

/// The root's partitions, /system first: `--file` may place files in them; each exists in every root, empty or not, and is bound read-only into every app sandbox (Root::partitions).
const FILE_PARTITIONS: [&str; 5] = [SYSTEM, VENDOR, PRODUCT, SYSTEM_EXT, METADATA];

/// `--app-env`'s `KEY=VALUE`; the key non-empty.
fn app_env_var(s: &str) -> Result<(OsString, OsString), String> {
    match s.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.into(), v.into())),
        _ => Err(format!("{s}: not KEY=VALUE")),
    }
}

/// The XDG cache home every app process gets: DATA_XDG_CACHE, the package's writable xdg_cache mount. It is the dir Mesa and GLib already resolve to with no variable set (`<passwd home>/.cache`, home = DATA),
/// so existing shader caches stay valid; fontconfig's writable cache goes there too, and a first start's font scan is kept for the next start.
/// Explicit entry only, never a name in atl-broker APP_ENV: the desktop's own cache home is not forwarded.
fn app_cache_home_env() -> (OsString, OsString) {
    ("XDG_CACHE_HOME".into(), DATA_XDG_CACHE.into())
}

/// GTK's renderer variable, which atld sets for the apps only on a display with no GPU path ([`gsk_tier`]).
const GSK_RENDERER: &str = "GSK_RENDERER";

/// Which GTK renderer the apps run, decided once from the display probe's GL renderer.
#[derive(Debug, PartialEq, Eq)]
enum GskTier {
    /// the harness's `--app-env` names GSK_RENDERER: its value wins
    Explicit,
    /// the display draws on a Mesa CPU rasterizer: GTK's GL and Vulkan renderers would JIT their shaders on the CPU (30 s on rv64 for the first frame, past the 15 s bind deadline), so `GSK_RENDERER=cairo`
    Cairo,
    /// GTK picks its own
    Default,
}

fn gsk_tier(display_renderer: Option<&str>, explicit: &[(OsString, OsString)]) -> GskTier {
    if explicit.iter().any(|(k, _)| k == GSK_RENDERER) {
        GskTier::Explicit
    } else if display_renderer.is_some_and(node::is_software_renderer) {
        GskTier::Cairo
    } else {
        GskTier::Default
    }
}

/// `--file`'s `<host path>=<absolute path below a FILE_PARTITIONS partition>` -> (host, path relative to the root).
fn partition_file(s: &str) -> Result<(PathBuf, PathBuf), String> {
    let (host, at) = s
        .split_once('=')
        .ok_or_else(|| format!("{s}: not <host path>=<partition path>"))?;
    let rel = Path::new(at)
        .strip_prefix("/")
        .map_err(|_| format!("{at}: not an absolute path"))?;
    let below = rel.components().count() > 1
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        && rel.components().next().is_some_and(|p| {
            FILE_PARTITIONS
                .iter()
                .any(|f| p.as_os_str() == f.trim_start_matches('/'))
        });
    if !below {
        return Err(format!(
            "{at}: not a file path below a partition ({})",
            FILE_PARTITIONS.join(", ")
        ));
    }
    Ok((PathBuf::from(host), rel.to_path_buf()))
}

/// The options of every installer run, before its paths: `--partial-multi-arch` when the desktop adaptation is on (atld `--partial-multi-arch`), then the VM options (boot classpath of `boot_jars`, the api-impl dex `class_path`).
fn installer_options(
    boot_jars: &[PathBuf],
    class_path: &Path,
    partial_multi_arch: bool,
) -> Vec<OsString> {
    let boot = boot_jars
        .iter()
        .map(|j| j.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    partial_multi_arch
        .then(|| "--partial-multi-arch".to_owned())
        .into_iter()
        .chain([
            format!("-Xbootclasspath:{boot}"),
            format!("-Xbootclasspath-locations:{boot}"),
            "-Xnoimage-dex2oat".to_owned(),
            format!("-Djava.class.path={}", class_path.display()),
        ])
        .map(OsString::from)
        .collect()
}

/// installd's file work for the services' install (maintainer option I): the sessions' files, the installer's view, and what was staged and committed.
struct Installd {
    /// session i's files, base first (`--package` i)
    sessions: Vec<Vec<PackageFile>>,
    installer: PathBuf,
    /// atl-artd and the boot classpath's jars it compiles against
    artd: PathBuf,
    boot_jars: Vec<PathBuf>,
    break_dexopt_context: bool,
    dexopt_limit: Duration,
    /// what the idle compile may not swap over
    code_changes: code_swap::CodeChanges,
    /// every installer run's options (`installer_options`): the desktop adaptation switches, then the VM options + `-Djava.class.path` (the api-impl dex)
    options: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    /// read-only, every installer run: the ART root, boot jars, api-impl dex at their own paths
    mounts: Vec<Mount>,
    /// a session's installer view besides `mounts`: framework-res alone at its Android path
    session_mounts: Vec<Mount>,
    /// a system scan's installer view besides `mounts`: /system, /product, /system_ext read-only at their Android paths and the host files their links name at their own
    scan_mounts: Vec<Mount>,
    /// the installed /data packages passed as `--data-package` (installed_code::data_packages): the only `/data/app/<name>` dirs a `ScanMany` may name
    data_packages: BTreeSet<String>,
    /// the boot scan's parses of earlier starts
    cache: package_cache::PackageCache,
    /// what every installer run reads besides its package ([`package_cache::runtime_inputs`]); None: it could not be read, no parse is cached this start
    runtime: Option<String>,
    /// staged sessions -> the uid they were staged for, and where
    staged: Mutex<BTreeMap<u32, Staged>>,
    /// scanned package dirs (Android paths) the installer parsed, not yet committed
    scanned: Mutex<BTreeSet<String>>,
    /// committed packages: what a start request may name
    committed: Mutex<BTreeMap<String, Committed>>,
}

/// One staged session; `in_place`: the installed package whose code it equals (installed_code.rs), parsed where it lies instead of in a staging dir.
#[derive(Clone, PartialEq, Eq)]
struct Staged {
    in_place: Option<String>,
    /// reference profiles its compile wrote, committed after the code swap
    profiles: Vec<dexopt::Pending>,
}

const DEXOPT_LIMIT_MS: u64 = 570_000;

/// One committed package: its uid, whether its code lies in a partition (a system scan) rather than /data/app, and that code dir's Android path.
#[derive(Clone)]
struct Committed {
    uid: u32,
    system: bool,
    code: String,
}

/// PackageInstallerSession's uniform naming in `dir`: each staged `.apk` file renamed to its `names` entry. Every staged APK is named exactly once and every target is `base.apk` or
/// `split_<name>.apk` with a valid name; otherwise nothing is renamed. A staged `<stem>.dm` moves with its APK ([`dex_metadata`]). Session names end in `.apk` and target names are distinct, but a session file may already carry a target's name: the renames go
/// through a temporary name each, so no rename lands on a file still to be moved.
fn rename_staged(dir: &Path, names: &[StagedName]) -> Result<()> {
    let mut staged = BTreeSet::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type()?.is_file() && name.ends_with(".apk") {
            staged.insert(name);
        }
    }
    let named: BTreeSet<&str> = names.iter().map(|n| n.staged.as_str()).collect();
    ensure!(
        named.len() == names.len() && named == staged.iter().map(String::as_str).collect(),
        "commit names {named:?}, staged {staged:?}: not every staged APK once"
    );
    let targets: BTreeSet<&str> = names.iter().map(|n| n.name.as_str()).collect();
    ensure!(
        targets.len() == names.len(),
        "two staged APKs under one name"
    );
    for n in names {
        let split = n
            .name
            .strip_prefix("split_")
            .and_then(|s| s.strip_suffix(".apk"));
        ensure!(
            n.name == "base.apk"
                || (split.is_some_and(valid_ext_filename) && valid_ext_filename(&n.name)),
            "{:?}: not base.apk or split_<name>.apk",
            n.name
        );
    }
    let moves: Vec<(String, String)> = names
        .iter()
        .map(|n| (n.staged.clone(), n.name.clone()))
        .chain(dex_metadata(dir, names))
        .collect();
    let sources: BTreeSet<&str> = moves.iter().map(|(from, _)| from.as_str()).collect();
    for (_, to) in &moves {
        ensure!(
            !dir.join(to).exists() || sources.contains(to.as_str()),
            "{to}: staged already"
        );
    }
    let tmp = |i: usize| dir.join(format!(".rename-{i}"));
    for (i, (from, _)) in moves.iter().enumerate() {
        std::fs::rename(dir.join(from), tmp(i))?;
    }
    for (i, (_, to)) in moves.iter().enumerate() {
        std::fs::rename(tmp(i), dir.join(to))?;
    }
    Ok(())
}

/// AOSP maybeStageDexMetadataLocked: a staged `<stem>.dm` beside `<stem>.apk` takes the APK's commit name (`base.dm` beside `base.apk`). Returns (staged, commit) pairs; a dm beside no APK
/// keeps its name. Staged names end in `.apk` (checked by the caller).
fn dex_metadata(dir: &Path, names: &[StagedName]) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|n| {
            let staged = format!("{}.dm", n.staged.strip_suffix(".apk")?);
            dir.join(&staged).is_file().then(|| {
                let commit = format!("{}.dm", n.name.trim_end_matches(".apk"));
                (staged, commit)
            })
        })
        .collect()
}

/// Removes the staging dirs a killed run left in `app` (device/data/app): `vmdl<sessionId>.tmp`, as PackageInstallerService.reconcileStagesLocked (:419). Returns how many went.
fn remove_stale_stages(app: &Path) -> Result<usize> {
    let entries = match std::fs::read_dir(app) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // only a session's own name (staging_name): a package may be called vmdl<word>.tmp
        if name
            .strip_prefix("vmdl")
            .and_then(|n| n.strip_suffix(".tmp"))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        {
            let path = entry.path();
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("removing the stage {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

impl Host {
    /// Request `Install`: stages session `session` (copies, AOSP names) and runs the installer over it in its profile; the frames file. A session with no `--package` files is one the services staged
    /// (an app's PackageInstaller session): the dir is run as it is. A failed run removes the staging dir; its error carries the installer's stderr, a parse verdict answers `Refused`.
    /// A session equal to an installed package's code (installed_code.rs) is not staged: the installer runs over that code dir where it lies, its native-library root the package's own, with
    /// `--installed` (PMS's boot scan: parse, the install's ABI, no library copied). Log `install skipped: unchanged`.
    fn install(&self, session: u32) -> Result<Response> {
        let i = &self.installd;
        let files = i.sessions.get(usize::try_from(session)?);
        ensure!(
            !i.staged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&session),
            "session {session}: already staged"
        );
        let in_place = match files {
            Some(files) => {
                let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
                installed_code::unchanged(&self.root.data_root, &paths)?
            }
            // an app's session is never parsed in place: a running replace must not parse the dir it replaces
            None => None,
        };
        let (host_dir, at) = match &in_place {
            Some(p) => {
                log(format_args!(
                    "install session {session}: install skipped: unchanged ({p}'s installed code, parsed in place)"
                ));
                (
                    self.root.package(p, atl_data_root::Item::Apk),
                    Path::new(DATA_APP).join(p),
                )
            }
            None => {
                let name = atl_broker::control::staging_name(session);
                let host_dir = self.root.data().join("app").join(&name);
                match files {
                    Some(_) => std::fs::create_dir_all(&host_dir)?,
                    None => ensure!(host_dir.is_dir(), "session {session}: no such session"),
                }
                (host_dir, Path::new(DATA_APP).join(name))
            }
        };
        let staged = (|| -> Result<Response> {
            if in_place.is_none() {
                for f in files.into_iter().flatten() {
                    stage_file(&f.path, &host_dir.join(f.session_name()?))?;
                }
            }
            self.run_session_installer(session, &host_dir, &at, in_place.is_some())
        })();
        match staged {
            Ok(answer @ Response::Staged { .. }) => {
                i.staged.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    session,
                    Staged {
                        in_place,
                        profiles: Vec::new(),
                    },
                );
                Ok(answer)
            }
            // the installer's verdict: nothing is staged any more
            Ok(refused) => {
                if in_place.is_none() {
                    let _ = std::fs::remove_dir_all(&host_dir);
                }
                Ok(refused)
            }
            Err(e) => {
                // an installed package's code stays: only a staging dir is this session's own
                if in_place.is_none() {
                    let _ = std::fs::remove_dir_all(&host_dir);
                }
                Err(e)
            }
        }
    }

    /// Request `Inherit`: the installed files of `package` that session `session` keeps are linked into its staging dir ([`inherit::inherit`]), ahead of its `Install`. Nothing is staged yet: a refusal
    /// leaves the dir to the services, which remove their stage after every commit.
    fn inherit(&self, session: u32, package: &str) -> Result<Response> {
        ensure!(
            valid_package_name(package),
            "{package:?}: not a package name"
        );
        ensure!(
            !self
                .installd
                .staged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&session),
            "session {session}: already staged"
        );
        let stage = self
            .root
            .data()
            .join("app")
            .join(atl_broker::control::staging_name(session));
        ensure!(stage.is_dir(), "session {session}: no such session");
        let installed = self.root.package(package, atl_data_root::Item::Apk);
        match inherit::inherit(&stage, &installed, package)? {
            inherit::Inherit::Linked(names) => {
                log(format_args!(
                    "install session {session}: inherits {package}'s {}",
                    names.join(", ")
                ));
                Ok(Response::Inherited)
            }
            inherit::Inherit::Refused(message) => {
                log(format_args!(
                    "install session {session}: inherit refused: {message}"
                ));
                Ok(Response::Refused { message })
            }
        }
    }

    /// The installer over session `session`'s code at `host_dir` (Android path `at`), its native-library root `<at>/lib` writable; `installed`: the boot-scan mode (`--installed`, no library copied).
    /// The frames file; a failed run's error carries the installer's stderr.
    fn run_session_installer(
        &self,
        session: u32,
        host_dir: &Path,
        at: &Path,
        installed: bool,
    ) -> Result<Response> {
        let i = &self.installd;
        let lib = LIB_DIR_NAME;
        {
            // parsed in place: the installed code's own path, so its stamp is the one its entries carry
            let icons = self.icon_option(&at.to_string_lossy(), host_dir, !installed)?;
            std::fs::create_dir_all(host_dir.join(lib))?;
            let install_dir = self.root.root.join("install");
            let frames = install_dir.join(format!("{session}.frames"));
            let log_path = self.root.log(&format!("installer-{session}"));
            let spawn = Spawn {
                uid: INSTALLER_UID,
                context_manager: false,
                code_view: None,
                binder_pids: BinderPids::Sandbox,
                context: INSTALLER_CONTEXT.to_owned(),
                mounts: i
                    .mounts
                    .iter()
                    .chain(&i.session_mounts)
                    .cloned()
                    .chain([
                        Mount {
                            host: host_dir.to_owned(),
                            at: at.to_owned(),
                            writable: false,
                        },
                        // the native-library root, the one writable path (NativeLibraryHelper copies into it)
                        Mount {
                            host: host_dir.join(lib),
                            at: at.join(lib),
                            writable: true,
                        },
                    ])
                    .collect(),
                links: vec![],
                devices: vec![],
                property_area: Some(self.root.properties()),
                rights: None,
                app_id: None,
                program: i.installer.clone(),
                // in place: the installer's boot-scan mode, no library copied
                args: installed
                    .then(|| OsString::from("--installed"))
                    .into_iter()
                    .chain(icons)
                    .chain(i.options.iter().cloned())
                    .chain([at.as_os_str().to_owned(), at.join(lib).into_os_string()])
                    .collect(),
                env: i.env.clone(),
                cwd: None,
                stdin: None,
                stdout: std::fs::File::create(&frames)?.into(),
                stderr: std::fs::File::create(&log_path)?.into(),
            };
            let start = Instant::now();
            let mut p = self
                .broker
                .spawn_installer(spawn)
                .with_context(|| format!("starting {}", i.installer.display()))?;
            let status = p.child.wait()?;
            let stderr = std::fs::read_to_string(&log_path).unwrap_or_default();
            match InstallerEnd::of(&status, &stderr, &i.installer) {
                InstallerEnd::Parsed => {}
                InstallerEnd::Refused(verdict) => {
                    let message = format!(
                        "session {session}: {}: {verdict}",
                        installer_end::head(&status)
                    );
                    log(format_args!("install session {session}: refused {message}"));
                    return Ok(Response::Refused { message });
                }
                InstallerEnd::Failed(text) => bail!("session {session}: {text}"),
            }
            log(format_args!(
                "install session {session}: installer {} ms",
                start.elapsed().as_millis()
            ));
            Ok(Response::Staged {
                frames: frames.to_string_lossy().into_owned(),
            })
        }
    }

    /// Request `Abandon`: staged session `session` was refused by the services (`refusal`, logged as the user line, e.g. a boot downgrade naming both versionCodes): its staging dir goes,
    /// then its staged entry (a session parsed in place keeps the installed code).
    /// The dir goes first: a failed removal keeps the entry, so a second Abandon retries. Abandon runs on the installer lane, so no other request changes the entry between the two lock sections.
    fn abandon(&self, session: u32, refusal: &str) -> Result<()> {
        let i = &self.installd;
        let in_place = i
            .staged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session)
            .with_context(|| format!("session {session}: not staged"))?
            .in_place
            .is_some();
        if !in_place {
            let dir = self
                .root
                .data()
                .join("app")
                .join(atl_broker::control::staging_name(session));
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("removing the staging dir {}", dir.display()))?;
        }
        i.staged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session);
        log(format_args!("install session {session}: refused {refusal}"));
        Ok(())
    }

    /// Request `Dexopt`: compiles staged session `session` into its staging dir's `oat/` ([`dexopt::compile`]), the files shown under the names the commit gives them. A session parsed in place is installed code already.
    /// A failure or the time limit is one log line and no `oat/`: the install goes on.
    fn dexopt(
        &self,
        session: u32,
        package: &str,
        names: &[StagedName],
        mut plan: Plan,
    ) -> Result<()> {
        ensure!(
            valid_package_name(package),
            "{package:?}: not a package name"
        );
        let i = &self.installd;
        let in_place = match i
            .staged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session)
        {
            Some(s) => s.in_place.is_some(),
            None => bail!("session {session}: not staged"),
        };
        if in_place {
            return Ok(());
        }
        if i.break_dexopt_context {
            for apk in &mut plan.apks {
                apk.context = "DLC[]".to_owned();
            }
        }
        let stage = self
            .root
            .data()
            .join("app")
            .join(atl_broker::control::staging_name(session));
        let start = Instant::now();
        let compiled = (|| -> Result<dexopt::Compiled> {
            let code = names
                .iter()
                .map(|n| (n.staged.clone(), n.name.clone()))
                .chain(dex_metadata(&stage, names))
                .map(|(from, to)| {
                    ensure!(
                        Path::new(&from).file_name() == Some(from.as_ref()),
                        "{from:?}: not a file name"
                    );
                    Ok((to, stage.join(from)))
                })
                .collect::<Result<Vec<_>>>()?;
            let libraries = plan
                .libraries
                .iter()
                .map(|at| Ok((self.shown_file(at)?, at.clone())))
                .collect::<Result<Vec<_>>>()?;
            let paths = self.dexopt_paths(package, code, stage.join("oat"), libraries)?;
            dexopt::compile(
                &self.broker,
                &paths,
                &plan,
                &dexopt::INSTALL,
                i.dexopt_limit,
                &AtomicBool::new(false),
                &|note| log(format_args!("install session {session}: {package}: {note}")),
            )
        })();
        match compiled {
            Ok(done) => {
                let filters: Vec<String> = done
                    .filters
                    .iter()
                    .map(|(apk, filter)| format!("{apk} {filter}"))
                    .collect();
                log(format_args!(
                    "install session {session}: {package} compiled in {} ms: {}",
                    start.elapsed().as_millis(),
                    filters.join(", ")
                ));
                if let Some(s) = i
                    .staged
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&session)
                {
                    s.profiles = done.pending;
                }
            }
            Err(e) => {
                log(format_args!(
                    "install session {session}: {package} not compiled ahead: {e:#}"
                ));
                match std::fs::remove_dir_all(stage.join("oat")) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(e).context("removing the half-written oat/");
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The host file behind Android path `at` of a partition (a shared library's jar), as the system scan's view shows it.
    fn shown_file(&self, at: &str) -> Result<PathBuf> {
        self.installd
            .scan_mounts
            .iter()
            .find_map(|m| Some(m.host.join(Path::new(at).strip_prefix(&m.at).ok()?)))
            .with_context(|| format!("{at}: in no partition"))
    }

    /// The dexopt helper's host files for `package` ([`dexopt::Paths`]).
    fn dexopt_paths(
        &self,
        package: &str,
        code: Vec<(String, PathBuf)>,
        oat_dir: PathBuf,
        libraries: Vec<(PathBuf, String)>,
    ) -> Result<dexopt::Paths> {
        let i = &self.installd;
        let (cur_dir, ref_dir) = self.profile_dirs(package)?;
        Ok(dexopt::Paths {
            helper: i.artd.clone(),
            art_root: self.art_root.clone(),
            lib: self.lib.clone(),
            log_tags: self.log_tags.clone(),
            boot: i.boot_jars.clone(),
            property_area: self.root.properties(),
            package: package.to_owned(),
            code,
            oat_dir,
            libraries,
            ref_dir,
            cur_dir,
            log: self.root.log(&format!("dexopt-{package}")),
        })
    }

    /// Makes the profiles `package`'s install compiled by its reference ones, after the code swap: a crash between the two leaves the old reference profile (ART refuses it where it no longer matches) and a tmp file the
    /// next compile removes. A failure is a log line.
    fn commit_profiles(&self, package: &str, profiles: Vec<dexopt::Pending>) {
        for p in profiles {
            let done = self
                .dexopt_paths(
                    package,
                    Vec::new(),
                    self.root
                        .package(package, atl_data_root::Item::Apk)
                        .join("oat"),
                    Vec::new(),
                )
                .and_then(|paths| {
                    dexopt::run(
                        &self.broker,
                        &paths,
                        &atl_services_types::dexopt::Command::Commit {
                            package: package.to_owned(),
                            dex: p.dex,
                            id: p.id,
                        },
                        self.installd.dexopt_limit,
                        &AtomicBool::new(false),
                    )
                });
            if let Err(e) = done {
                log(format_args!(
                    "installed {package}: its reference profile is not kept: {e:#}"
                ));
            }
        }
    }

    /// Request `Commit`: session `session` becomes `/data/app/<package>` as uid `uid` (PackageInstallerSession's rename), with its data dirs (installd createAppData) and external dirs.
    /// The swap ([`code_swap::replace`]) is the commit point. An error before it leaves the installed code, the table and the permissions as they were: the staging dir and the staged entry go.
    /// An update waits until every process of the package is reaped (`Processes::wait_gone`): a `Kill` only signals.
    /// Order: wait_gone -> rename -> create_app_data -> swap. No unit test (Host has no seam for installd); the broadcast gate covers it.
    fn commit(&self, session: u32, package: &str, uid: u32, names: &[StagedName]) -> Result<()> {
        let i = &self.installd;
        let (in_place, profiles) = match i
            .staged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session)
        {
            Some(s) => (s.in_place.clone(), s.profiles.clone()),
            None => bail!("session {session}: not staged"),
        };
        let staged_dir = self
            .root
            .data()
            .join("app")
            .join(atl_broker::control::staging_name(session));
        // held to the end: the code, its view and the reference profiles change together
        let _changing = i.code_changes.change(package);
        let swap = (|| -> Result<bool> {
            ensure!(
                valid_package_name(package),
                "{package:?}: not a package name"
            );
            ensure!(
                uid > INSTALLER_UID,
                "uid {uid}: at or below the installer's ({INSTALLER_UID}); package uids start above it"
            );
            // the tables are checked and updated under their locks, the file work between them under none. Only the lane writes them, one item at a time: no other commit or scan runs
            // between this check and the insert. A start reads `committed` on the serving thread and sees the package only after the insert, when its files and data dirs are in place
            let installed = i
                .committed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(package)
                .cloned();
            // an update: the same package at the same uid, a system package's included (its scan committed it; install.rs `update` checks the signer)
            ensure!(
                installed.is_none_or(|c| c.uid == uid),
                "{package}: already installed"
            );
            match in_place.as_deref() {
                // the installed code is the parse's: its files already carry the AOSP names the parse gives
                Some(p) => {
                    ensure!(
                        p == package,
                        "session {session}: equals {p}'s code but parsed as {package}"
                    );
                    ensure!(
                        names.iter().all(|n| n.staged == n.name),
                        "session {session}: {package}'s installed names differ from the parse's"
                    );
                    self.create_app_data(package)?;
                    Ok(false)
                }
                None => {
                    self.processes.wait_gone(package, REAP_WAIT)?;
                    rename_staged(&staged_dir, names)?;
                    self.create_app_data(package)?;
                    code_view::prepare(&self.root.data_root, package, &staged_dir)?;
                    // the data root keeps the code across runs: the new code replaces an earlier install's, and the old code goes to the staging dir in the same syscall
                    code_swap::replace(
                        &staged_dir,
                        &self.root.package(package, atl_data_root::Item::Apk),
                    )
                }
            }
        })();
        i.staged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session);
        let replaced = match swap {
            Ok(replaced) => replaced,
            Err(e) => {
                // an installed package's code (in place) stays: only a staging dir is this session's own
                if in_place.is_none() {
                    let _ = std::fs::remove_dir_all(&staged_dir);
                }
                return Err(e);
            }
        };
        // past the commit point: a failure leaves the other apps the old code until the next start, the install stands
        if in_place.is_none()
            && let Err(e) = code_view::publish(&self.root.data_root, package)
        {
            log(format_args!(
                "installed {package}: other apps do not see its new code: {e:#}"
            ));
        }
        self.commit_profiles(package, profiles);
        // the swap is done: the replaced code, if there was any, is at the staging dir
        if replaced {
            std::fs::remove_dir_all(&staged_dir).unwrap_or_else(|e| {
                log(format_args!(
                    "installed {package}: the replaced code at {} is not removed: {e}",
                    staged_dir.display()
                ));
            });
        }
        i.committed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                package.to_owned(),
                Committed {
                    uid,
                    system: false,
                    code: format!("{DATA_APP}/{package}"),
                },
            );
        log(format_args!("installed {package}: uid {uid}"));
        Ok(())
    }

    /// Request `ScanMany`: [`Host::scan`] of every dir, several at once ([`scan_pool`]); a dir's failure is its own end.
    fn scan_many(&self, dirs: &[String]) -> Response {
        let start = Instant::now();
        let scans = scan_pool::in_order(dirs, scan_pool::width(), |dir| {
            self.scan(dir).unwrap_or_else(|e| {
                log(format_args!("control request failed: {e:#}"));
                let message = format!("{e:#}");
                (ScanEnd::Failed { message }, false)
            })
        });
        let hits = scans.iter().filter(|(_, hit)| *hit).count();
        log(format_args!(
            "package scan: {} dirs, {hits} cached, {} ms",
            dirs.len(),
            start.elapsed().as_millis()
        ));
        control::scanned(scans.into_iter().map(|(end, _)| end).collect())
    }

    /// Runs the installer over package dir `dir` (an Android path) where it lies: a preinstalled dir atl-services-types `system_packages::scan` finds in the root (parse only, no
    /// native-library root), or `/data/app/<name>` of a listed installed package (the boot-scan mode `--installed`, as an unchanged session: the install's ABI, no library copied).
    /// A package the installer would read as at its last parse is served from the cache ([`package_cache`]), no installer started.
    /// The answer is the installer's end ([`InstallerEnd::scan_end`]): the frames file, the parse verdict (`Refused`), or a failure naming the package; and whether the cache served it.
    fn scan(&self, dir: &str) -> Result<(ScanEnd, bool)> {
        let i = &self.installd;
        let data = dir
            .strip_prefix(DATA_APP)
            .and_then(|n| n.strip_prefix('/'))
            .filter(|n| i.data_packages.contains(*n));
        let (tag, host_dir, mounts, args): (String, PathBuf, Vec<Mount>, Vec<OsString>) = match data
        {
            Some(name) => {
                let host_dir = self.root.package(name, atl_data_root::Item::Apk);
                let lib = Path::new(dir).join(LIB_DIR_NAME);
                std::fs::create_dir_all(host_dir.join(LIB_DIR_NAME))?;
                (
                    format!("data-{name}"),
                    host_dir.clone(),
                    i.mounts
                        .iter()
                        .chain(&i.session_mounts)
                        .cloned()
                        .chain([
                            Mount {
                                host: host_dir.clone(),
                                at: dir.into(),
                                writable: false,
                            },
                            // the native-library root as an unchanged session's (run_session_installer); `--installed` copies nothing into it
                            Mount {
                                host: host_dir.join(LIB_DIR_NAME),
                                at: lib.clone(),
                                writable: true,
                            },
                        ])
                        .collect(),
                    [OsString::from("--installed")]
                        .into_iter()
                        .chain(i.options.iter().cloned())
                        .chain([OsString::from(dir), lib.into_os_string()])
                        .collect(),
                )
            }
            None => {
                let found = system_packages::scan(&self.root.root)?;
                let index = found
                    .dirs
                    .iter()
                    .position(|d| d.android_path() == dir)
                    .with_context(|| {
                        format!("{dir}: not a preinstalled package dir nor a listed /data package")
                    })?;
                (
                    index.to_string(),
                    self.code_dir(dir),
                    i.mounts.iter().chain(&i.scan_mounts).cloned().collect(),
                    i.options
                        .iter()
                        .cloned()
                        .chain([OsString::from(dir)])
                        .collect(),
                )
            }
        };
        let icons = self.icon_option(dir, &host_dir, false)?;
        let key = i.runtime.as_deref().and_then(|runtime| {
            let args = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            package_cache::Key::of(dir, args, runtime, &host_dir)
                .inspect_err(|e| log(format_args!("scan {dir}: not cached: {e:#}")))
                .ok()
        });
        let icon_arg = icons.as_ref().map(|o| o.to_string_lossy());
        let frames = self
            .root
            .root
            .join("install")
            .join(format!("scan-{tag}.frames"));
        let (end, hit) = i
            .cache
            .scan(key.as_ref(), icon_arg.as_deref(), &frames, || {
                let log_path = self.root.log(&format!("installer-scan-{tag}"));
                let spawn = Spawn {
                    uid: INSTALLER_UID,
                    context_manager: false,
                    code_view: None,
                    binder_pids: BinderPids::Sandbox,
                    context: INSTALLER_CONTEXT.to_owned(),
                    mounts,
                    links: vec![],
                    devices: vec![],
                    property_area: Some(self.root.properties()),
                    rights: None,
                    app_id: None,
                    program: i.installer.clone(),
                    args: icons.iter().cloned().chain(args).collect(),
                    env: i.env.clone(),
                    cwd: None,
                    stdin: None,
                    stdout: std::fs::File::create(&frames)?.into(),
                    stderr: std::fs::File::create(&log_path)?.into(),
                };
                let start = Instant::now();
                let mut p = self
                    .broker
                    .spawn_installer(spawn)
                    .with_context(|| format!("starting {}", i.installer.display()))?;
                let status = p.child.wait()?;
                let stderr = std::fs::read_to_string(&log_path).unwrap_or_default();
                let end = InstallerEnd::of(&status, &stderr, &i.installer);
                if end == InstallerEnd::Parsed {
                    log(format_args!(
                        "scan {dir}: installer {} ms",
                        start.elapsed().as_millis()
                    ));
                }
                Ok(end)
            })?;
        if end == InstallerEnd::Parsed {
            i.scanned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(dir.to_owned());
        }
        Ok((end.scan_end(dir, &frames.to_string_lossy()), hit))
    }

    /// Request `ScanCommit`: scanned `dir` is package `package` of `uid`: its data dirs and external dirs (installd createAppData, as for any package); no ES1 fact (no native-library root).
    /// Unlike a session's commit, a system uid is accepted: a system package of a predefined shared user runs as that user's fixed uid (android.uid.system = 1000), and only the runtime's
    /// read-only partitions are scanned. Root and the installer's uid stay refused.
    fn scan_commit(&self, dir: &str, package: &str, uid: u32) -> Result<()> {
        ensure!(
            uid != atl_services_types::permission::ROOT_UID && uid != INSTALLER_UID,
            "uid {uid}: root or the installer's ({INSTALLER_UID}); no package runs as either"
        );
        ensure!(
            valid_package_name(package),
            "{package:?}: not a package name"
        );
        let i = &self.installd;
        ensure!(
            i.scanned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(dir),
            "{dir}: not scanned"
        );
        // the same split as `commit`: the lane is the only writer of `committed`
        let on_data = dir.starts_with(&format!("{DATA_APP}/"));
        let scanned_as = i
            .committed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(package)
            .cloned();
        // a /data copy may replace the system copy of its name at the same uid: the update the boot scan kept (install.rs `scan`); anything else is a duplicate
        let updates_system = on_data
            && scanned_as
                .as_ref()
                .is_some_and(|c| c.system && c.uid == uid);
        ensure!(
            scanned_as.is_none() || updates_system,
            "{package}: already installed"
        );
        // a /data package is its dir's name at an application uid, as a session's commit; a later session of it is an update (`system: false`)
        if on_data {
            ensure!(
                dir.strip_prefix(DATA_APP).and_then(|n| n.strip_prefix('/')) == Some(package),
                "{dir}: parsed as {package}"
            );
            ensure!(
                uid > INSTALLER_UID,
                "uid {uid}: at or below the installer's ({INSTALLER_UID}); package uids start above it"
            );
        }
        // AOSP makes no app data dir for `android` (its dataDir is /data/system, PackageInfoUtils.initForUser)
        if package != atl_services_types::permission::PLATFORM_PACKAGE {
            self.create_app_data(package)?;
        }
        i.committed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                package.to_owned(),
                Committed {
                    uid,
                    system: !on_data,
                    code: dir.to_owned(),
                },
            );
        log(format_args!("scanned {package}: uid {uid}, code {dir}"));
        Ok(())
    }

    /// Request `RemoveCode` (installd rmPackageDir): the /data code of `package` goes, its data dirs stay. Only the boot scan asks (install.rs `scan`), so nothing runs from it.
    fn remove_code(&self, package: &str) -> Result<()> {
        ensure!(
            valid_package_name(package),
            "{package:?}: not a package name"
        );
        let dir = self.root.package(package, atl_data_root::Item::Apk);
        let _changing = self.installd.code_changes.change(package);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
            log(format_args!("removed code of {package}"));
        }
        code_view::withdraw(&self.root.data_root, package)?;
        Ok(())
    }

    /// Request `ClearCodeCache` (installd clearAppData, FLAG_CLEAR_CODE_CACHE_ONLY, CE + DE: delete_dir_contents): the entries of `code_cache` in the package's data dirs go, the dirs stay;
    /// a symlink goes itself, never its target. Only the boot scan asks (PMS's upgrade), before any process of the package runs.
    fn clear_code_cache(&self, package: &str) -> Result<()> {
        ensure!(
            valid_package_name(package),
            "{package:?}: not a package name"
        );
        let mut removed = 0;
        for item in [atl_data_root::Item::Data, atl_data_root::Item::DataDe] {
            let dir = self.root.package(package, item).join("code_cache");
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
            };
            for entry in entries {
                let path = entry?.path();
                if std::fs::symlink_metadata(&path)?.is_dir() {
                    std::fs::remove_dir_all(&path)?;
                } else {
                    std::fs::remove_file(&path)?;
                }
                removed += 1;
            }
        }
        log(format_args!(
            "cleared code cache of {package}: {removed} entries"
        ));
        Ok(())
    }

    /// installd createAppData: the package's data dirs and its external dirs.
    fn create_app_data(&self, package: &str) -> Result<()> {
        use atl_data_root::Item;
        for item in [Item::Data, Item::DataDe] {
            std::fs::create_dir_all(self.root.package(package, item))?;
        }
        for d in ["data", "obb"] {
            std::fs::create_dir_all(self.root.package(package, Item::External).join(d))?;
        }
        Ok(())
    }
}

/// The ABI name of an `--abi` row `<abi>=<isa>`.
fn abi_name(row: &str) -> &str {
    row.split_once('=').map_or(row, |(abi, _)| abi)
}

/// Writes the default property area (system processes map it) and returns the properties it holds, to which each app process's area adds its own.
/// Sources as init's property service loads them: /system/build.prop, then /vendor/build.prop when `--file` places one (the device's: `ro.hardware.egl`), then the host's vendor props (`host_vendor`).
/// `tier`: the Codec2 linear allocator tier the host supports (atl_property_service::LinearTier::probe); its properties go into the set.
fn property_area(
    a: &Args,
    r: &Root,
    files: &[(PathBuf, PathBuf)],
    tier: LinearTier,
    host_vendor: &[Property],
) -> Result<Vec<Property>> {
    let mut text = std::fs::read_to_string(&a.build_prop)
        .with_context(|| format!("reading {}", a.build_prop.display()))?;
    let vendor = Path::new("vendor/build.prop");
    if let Some((host, _)) = files.iter().find(|(_, at)| at == vendor) {
        text.push('\n');
        text += &std::fs::read_to_string(host)
            .with_context(|| format!("reading {}", host.display()))?;
    }
    // ro.product.cpu.abilist* state what this tree runs: the `--abi` list, the zygote's and the services' too
    let abis: Vec<&str> = a.abis.iter().map(|a| abi_name(a)).collect();
    let mut props = host_props::apply(
        atl_property_service::defaults(&text, tier, &abis)?,
        host_vendor,
    );
    props.push((
        atl_diag::PROP_MAX_KEYS_PROPERTY.to_owned(),
        a.prop_diag_max_keys.to_string(),
    ));
    std::fs::write(r.properties(), atl_property_service::area(&props)?)?;
    std::fs::create_dir(r.root.join("properties.d"))?;
    Ok(props)
}

/// The system uid's process named [`SYSTEM_PROCESS`]: system_server's own process on AOSP (app_context's `system_server` domain).
fn is_system_server(uid: u32, name: &str) -> bool {
    atl_services_types::permission::app_id(uid) == AID_SYSTEM && name == SYSTEM_PROCESS
}

/// What each app process's leaf takes from atld's subtree: weights where `cpu` is on, the Background cores where `cpuset` is on ([`LeafLimits`]).
fn leaf_limits(cgroups: &atl_platform_host::cgroup_scope::AppCgroups) -> LeafLimits {
    LeafLimits {
        weights: cgroups.cpu.is_ok(),
        background_cores: cgroups.background_cores.as_ref().ok().cloned(),
    }
}

/// Each live app process's cgroup leaf and owner, for the usage reader: the system process's leaf is ATL's.
fn usage_apps(processes: &Arc<Processes<AppRecord>>) -> usage::Apps {
    let processes = Arc::clone(processes);
    Box::new(move || {
        let mut owners = BTreeMap::new();
        processes.each(|_, _, app| {
            let owner = if app.system_server {
                usage::Owner::Atl
            } else {
                usage::Owner::App(app.package.clone())
            };
            owners.insert(app.process.group.dir().to_owned(), owner);
        });
        owners
    })
}

/// A live app process: the zygote's child and its desktop contexts, held until its exit message ([`Host::app_ended`]).
struct AppRecord {
    process: AppProcess,
    package: String,
    /// The system uid's process named [`SYSTEM_PROCESS`]: system_server's own process (see [`Host::app_context`]), ATL's services in the usage scopes.
    system_server: bool,
    _held: Held,
}

/// What every app process and the shell's command see: /system with the desktop's font dirs inside it (font_layout), the other partitions, the runtime's shared host paths, with `--ui` the desktop's (`desktop_ro`).
/// The other partitions as on Android: libEGL loads the GL driver from /vendor into the app, a system app's code in /product is readable by every app (WebView's CONTEXT_INCLUDE_CODE loads the provider's dex),
/// the platform's flag reader maps /metadata/aconfig. A package's own directories come with its start ([`Host::package_mounts`]).
fn app_view(
    root: &Root,
    fonts: &[PathBuf],
    shared_ro: &[Mount],
    desktop_ro: &[Mount],
) -> Vec<Mount> {
    let at = |host: PathBuf, at: PathBuf| Mount {
        host,
        at,
        writable: false,
    };
    std::iter::once(at(root.system(), SYSTEM.into()))
        .chain(
            fonts
                .iter()
                .enumerate()
                .map(|(k, host)| at(host.clone(), Path::new(SYSTEM_FONTS).join(k.to_string()))),
        )
        .chain(
            root.partitions()
                .into_iter()
                .filter(|(_, p)| *p != SYSTEM)
                .map(|(host, p)| at(host, p.into())),
        )
        .chain(shared_ro.iter().cloned())
        .chain(desktop_ro.iter().cloned())
        .collect()
}

/// What the zygote is started from ([`start_zygote`]).
struct ZygoteSetup<'a> {
    /// The app processes' view ([`app_view`]).
    app_view: &'a [Mount],
    /// The boot classpath as the sandbox sees it.
    boot: &'a [String],
    abis: &'a [String],
    devices: &'a [PathBuf],
    /// Host paths a child's per-app binds come from beyond the view: the packages' dirs, /data/system, the guest cpuinfo files, the desktop context sockets' dirs.
    sources: Vec<Mount>,
    env: Vec<(OsString, OsString)>,
    /// `-Xjitsaveprofilinginfo`: every app process saves its profile ([`start_zygote`]); off only under the dexopt gate's break.
    save_profiles: bool,
}

/// Starts the zygote, as init starts AOSP's `zygote` service before system_server (init.zygote64.rc: `app_process64 -Xzygote /system/bin --zygote --start-system-server --socket-name=zygote`;
/// atld has system_server's role, so no `--start-system-server`). Its environment carries BOOTCLASSPATH as init exports it (derive_classpath.cpp WriteClasspathExports -> init.rc `load_exports`),
/// with no `-Xbootclasspath`: ART then boots from the default image location (parsed_options.cc), `<ANDROID_ROOT>/framework/<isa>/boot.art`, or without an image where none is there (`-Xnoimage-dex2oat`: never compiled in process).
/// Locations = the image's dex locations, `/system/framework/<jar>`. Its view = the app processes' view, plus each per-app bind's host source at its own path (a child binds from the zygote's view).
/// Lazy preload, as the zygote gate's: the full preload needs Cronet.
fn start_zygote(r: &Root, broker: &Broker, launcher: &Path, s: ZygoteSetup<'_>) -> Result<Zygote> {
    let boot = s.boot.join(":");
    let abi_list = s
        .abis
        .iter()
        .map(|a| abi_name(a))
        .collect::<Vec<_>>()
        .join(",");
    // AOSP AndroidRuntime.cpp startVm adds it unconditionally; the saver writes each app's profile to its `cur` dir (apps/<pkg>/profiles/cur). Its
    // saver tuning is ART's defaults: `dalvik.vm.ps-*` properties are unset in the property area, so no `-Xps-*` option is passed.
    let saver = s.save_profiles.then_some("-Xjitsaveprofilinginfo");
    // H < 20: the app seccomp rule passes only nice 10 (atl-broker NiceTiers), so the JIT pool asks for 10 instead of its default 9, which would be answered 0
    let jit_nice = atl_broker::NiceTiers::host()
        .ok()
        .filter(|t| t.granted < 20)
        .map(|_| "-Xjitpthreadpriority:10");
    let args: Vec<OsString> = [
        "--zygote".to_owned(),
        format!("-Xbootclasspath-locations:{boot}"),
        "-Xnoimage-dex2oat".to_owned(),
    ]
    .into_iter()
    .chain(saver.map(str::to_owned))
    .chain(jit_nice.map(str::to_owned))
    .chain([
        "com.android.internal.os.ZygoteInit".to_owned(),
        format!("--abi-list={abi_list}"),
        "--enable-lazy-preload".to_owned(),
        "--socket-name=zygote".to_owned(),
    ])
    .map(OsString::from)
    .collect();
    let mut mounts = s.app_view.to_vec();
    mounts.extend(
        s.app_view
            .iter()
            .filter(|m| m.host != m.at)
            .map(|m| ro_at_own_path(&m.host)),
    );
    mounts.extend(s.sources);
    let sockets = r.root.join("zygote");
    std::fs::create_dir_all(&sockets)?;
    let (stdout, stderr) = to_log(std::fs::File::create(r.log("zygote"))?)?;
    let zygote = broker
        .start_zygote(ZygoteSpawn {
            mounts,
            devices: s.devices.to_vec(),
            property_area: r.run_properties(),
            program: launcher.to_owned(),
            args,
            env: s
                .env
                .into_iter()
                .chain([(OsString::from("BOOTCLASSPATH"), OsString::from(&boot))])
                .collect(),
            sockets,
            stdout,
            stderr,
        })
        .context("starting the zygote")?;
    log(format_args!("zygote: host pid {}", zygote.process.host_pid));
    Ok(zygote)
}

/// How long one wait for a zygote exit message lasts: the exit thread checks between waits whether atld still runs.
const EXIT_POLL: Duration = Duration::from_millis(500);

/// Reads the zygote's exit messages until atld's host is gone or the channel fails ([`Host::app_ended`]).
fn serve_app_exits(host: std::sync::Weak<Host>) {
    while let Some(h) = host.upgrade() {
        match h.zygote.recv_exit(EXIT_POLL) {
            Ok(Some(exit)) => h.app_ended(exit.pid, exit.status),
            Ok(None) => {}
            Err(e) => {
                log(format_args!("zygote exit channel: {e}"));
                return;
            }
        }
    }
}

/// What spawning a process takes beyond the process itself: everything the apps share, and the table of the processes the services started.
struct Host {
    /// The image's plat_seapp_contexts: each app process's context ([`Host::app_context`]).
    seapp: atl_sepolicy::Seapp,
    broker: Broker,
    root: Root,
    launcher: PathBuf,
    lib: (OsString, OsString),
    log_tags: OsString,
    art_root: PathBuf,
    /// the boot classpath as the sandbox sees it
    boot: Vec<String>,
    /// What every app process and the shell's command see ([`app_view`]).
    app_view: Vec<Mount>,
    /// Where each app process's cgroup leaf goes, and whether it takes a CPU weight.
    cgroups: atl_platform_host::cgroup_scope::AppCgroups,
    /// The zygote every app process is forked from ([`start_zygote`]).
    zygote: Zygote,
    /// Its launcher's pidfd: readable once the zygote is gone, which ends the run (every app process was its child).
    zygote_ended: std::os::fd::OwnedFd,
    /// test only: each app's launcher gets `--no-audio-service` (the audio gate's break)
    no_audio_service: bool,
    /// test only: each app's launcher gets `--break-cblk` (the audio gate's second break)
    break_cblk: bool,
    /// test only: each app's launcher gets `--no-media-player-service` (the media player gate's break)
    no_media_player_service: bool,
    /// test only: each app's launcher gets `--break-mix` (the audio gate's third break)
    break_mix: bool,
    /// test only: every app's `cur` profile dir is mounted read-only, so its saver cannot write (the dexopt gate's second profile break)
    break_profile_readonly: bool,
    /// the live app processes: the zygote's children the services started and may kill, by host pid (binderd tags them with it)
    processes: Arc<Processes<AppRecord>>,
    /// the debug overlays' usage reader
    meter: usage::Meter,
    /// `--idle-exit`, resolved (control `idle-exit` replaces it), and since when nothing is in use. `ending` is set under its lock when the clock ends the run, so a request either restarts it or finds the run ending
    clock: Mutex<IdleClock>,
    /// why the run ends: the `--run-class` command's exit or an explicit stop
    done: Sender<End>,
    /// set once the run's end has begun: from then an app's death is atld's own teardown, and a `start` is answered [`ENDING`]
    ending: AtomicBool,
    /// the desktop's dark/light preference the services follow while apps run (`--follow-desktop-theme` and a portal that watches); None = the lane answers an error
    night: Option<Arc<DesktopNight>>,
    /// the host's default network, followed for the run
    network: Arc<FollowedNetwork>,
    /// the desktop's monitors, followed for the run
    monitors: Arc<FollowedMonitors>,
    /// atl-am (`--am`): what the control command `start` runs
    am: Option<PathBuf>,
    /// atl-screencap (`--screencap`): what the control command `capture` runs
    screencap: Option<PathBuf>,
    /// With `--ui`: the compositor an app's GTK side connects to. Headless: None.
    wayland: Option<Wayland>,
    /// The desktop's PipeWire ([`PipeWire`]): every app process gets its context socket (or, without SecurityContext, the socket as-is) read-only at the socket's path and names that path to its launcher
    /// (`--pipewire-socket`). None: no server, and the apps' tracks fail.
    pipewire: Option<PipeWire>,
    /// The device nodes each app process may open: the run's GPU's class and the heap tier's heap (`run`).
    app_devices: Vec<PathBuf>,
    /// Variables only app processes get, after the runtime's own: the chosen render path's ([`choose_render_path`]), then `--app-env` (later wins). Never the allocator's or the services'.
    app_env: Vec<(OsString, OsString)>,
    /// `--cas16`.
    cas16: cas16::Cas16,
    /// `--relaxed-float`.
    relaxed_float: atl_launch::AutoSwitch,
    /// `--gl-name`.
    gl_name: atl_launch::AutoSwitch,
    /// `--code-clear`.
    code_clear: atl_launch::AutoSwitch,
    /// The guest cpuinfo of each translated ISA (`--cpuinfo-probe`): bound over /proc/cpuinfo of that ISA's app processes ([`cpuinfo_mount`]).
    cpuinfo: BTreeMap<String, PathBuf>,
    /// installd's role: the sessions' files, the installer, what is staged and installed (an app process mounts its package's own directories, package_mounts).
    installd: Installd,
    /// When the services' first app process started (wall-clock ms): the summary's first-seen offsets count from it.
    first_app_ms: OnceLock<u64>,
    /// The bounds of an app process's log capture ([`Host::bounded_log`]).
    log_limits: applog::Limits,
    /// The app processes' log copiers: joined at the run's end, before the summary reads the logs.
    app_logs: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// The desktop's notification service: the services' `Notify` / `Withdraw` requests land here (notifications plan N2: the sandboxed services have no session bus).
    notifications: PlatformNotifications,
    /// The idle compile's queue and cancel flag.
    idle_dexopt: idle_dexopt::IdleDexopt,
    /// The desktop's launcher entries of this data root's apps.
    desktop: desktop::Desktop,
    /// test only: false = `LauncherSync` removes nothing
    desktop_sync: bool,
    /// Packages whose post found no notification service, logged once each.
    unshown: Mutex<BTreeSet<String>>,
    /// Packages [`atl_data_root::migrate`] refused (data in both trees): never started this run.
    unmigrated: BTreeSet<String>,
}

/// `package`'s credential-encrypted data dir of user 0 as the app sees it (ApplicationInfo.dataDir, `/data/user/0/<package>`): writable in its sandbox ([`Host::package_mounts`]).
fn app_data_dir(package: &str) -> String {
    format!("{DATA_USER}/0/{package}")
}

/// The `--abi` ISAs (`<abi>=<isa>`) whose engine `.so` a `--file` places at atl-android-paths `engine_library`: the translated ISAs, each probed once for its guest cpuinfo. Sorted, once each.
/// `files` as [`partition_file`] parses them: Android paths relative to `/`.
fn staged_engines(abis: &[String], files: &[(PathBuf, PathBuf)]) -> Vec<String> {
    abis.iter()
        .filter_map(|a| a.split_once('=').map(|(_, isa)| isa.to_owned()))
        .filter(|isa| {
            let engine = PathBuf::from(atl_android_paths::engine_library(isa));
            files
                .iter()
                .any(|(_, at)| Path::new("/").join(at) == engine)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The guest cpuinfo bind of an app process of `instruction_set`: its cached file read-only at /proc/cpuinfo when that ISA was probed ([`staged_engines`]); none for the host ISA or a process of no package.
fn cpuinfo_mount(
    cpuinfo: &BTreeMap<String, PathBuf>,
    instruction_set: Option<&str>,
) -> Option<Mount> {
    instruction_set
        .and_then(|isa| cpuinfo.get(isa))
        .map(|host| Mount {
            host: host.clone(),
            at: PROC_CPUINFO.into(),
            writable: false,
        })
}

/// A host path read-only at the same path in the sandbox: the runtime's shared host paths name themselves in both trees.
fn ro_at_own_path(p: &Path) -> Mount {
    Mount {
        host: p.to_path_buf(),
        at: p.to_path_buf(),
        writable: false,
    }
}

/// Why a run ends. An app process ending is not one: the services observe it (its binder death) and the run goes on, as system_server outlives its apps.
enum End {
    /// the `--run-class` command exited
    Command(ExitStatus),
    /// the control command `stop`
    Stop,
    /// the services exited: nothing can run any more
    Services(ExitStatus),
    /// nothing was in use for `--idle-exit`: a normal end, as `stop`
    Idle(IdleExit),
    /// atld got SIGINT or SIGTERM (its number): the run stops as after `stop`
    Signal(i32),
    /// the zygote exited: no app process can start, and the ones there were its children (AOSP: system_server restarts with the zygote)
    Zygote,
}

impl End {
    /// The reason of the `run ends:` line.
    fn reason(&self) -> String {
        match self {
            Self::Command(s) => format!("the command exited ({s})"),
            Self::Stop => "control `stop`".to_owned(),
            Self::Services(s) => format!("the services exited ({s})"),
            Self::Idle(policy) => format!("nothing in use (--idle-exit {policy})"),
            Self::Signal(n) => format!("signal {n}"),
            Self::Zygote => "the zygote exited".to_owned(),
        }
    }
}

impl Host {
    /// stdout + stderr of an app process: one pipe atld copies into `log/<name>.log` + its tail ring (appended) under [`Host::log_limits`] ([`applog`]); a drop also gives one atld line when the
    /// pipe ends.
    fn bounded_log(&self, name: &str) -> Result<(OwnedFd, OwnedFd)> {
        let (writer, copier) = bounded_copier(name, &self.root.log(name), self.log_limits)?;
        self.app_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(copier);
        Ok((writer.try_clone()?.into(), writer.into()))
    }

    fn art_env(&self) -> Vec<(OsString, OsString)> {
        art_env(&self.art_root, &self.lib, &self.log_tags)
    }

    /// The context of a process atld starts as an app process or the shell's command, keyed on what the process hosts: an app uid's from plat_seapp_contexts ([`atl_sepolicy::Seapp::app_context`]; seinfo `default`);
    /// the system uid's process named [`SYSTEM_PROCESS`] (SettingsProvider's `android:process="system"`) is system_server's own process on AOSP -> `system_server`; any other system uid package
    /// process (shared user android.uid.system, platform-signed) `system_app` (`user=system seinfo=platform domain=system_app`); the shell's commands (`--run-class` as AID_SHELL) `shell`.
    fn app_context(
        &self,
        uid: u32,
        name: &str,
        target_sdk: i32,
        privileged: bool,
    ) -> Result<String> {
        match atl_services_types::permission::app_id(uid) {
            AID_SYSTEM if is_system_server(uid, name) => {
                Ok(atl_sepolicy::domains::SYSTEM_SERVER.to_owned())
            }
            AID_SYSTEM => Ok(atl_sepolicy::domains::SYSTEM_APP.to_owned()),
            AID_SHELL => Ok(atl_sepolicy::domains::SHELL.to_owned()),
            _ => self
                .seapp
                .app_context(atl_sepolicy::AppFacts {
                    uid,
                    name,
                    target_sdk,
                    privileged,
                })
                .with_context(|| format!("uid {uid}: no plat_seapp_contexts rule gives a domain")),
        }
    }

    /// The desktop sockets of the process `name`: with `--ui` its view shows the compositor socket's path; where the compositor has security contexts, that path is this process's own context socket.
    /// Likewise the PipeWire socket's path shows this process's PipeWire context where PipeWire has SecurityContext; `rights` (the process's [`Right`]s) decide its audio / video source grants.
    /// The contexts are returned for the caller to hold while the process lives.
    fn contexts(
        &self,
        name: &str,
        app_id: Option<&str>,
        rights: &[Right],
    ) -> Result<(Vec<Mount>, Held)> {
        let (pipewire_mount, pipewire) = match &self.pipewire {
            None => (None, None),
            Some(PipeWire {
                socket,
                manager: None,
            }) => (Some(ro_at_own_path(socket)), None),
            Some(PipeWire {
                socket,
                manager: Some(m),
            }) => {
                let grants = pipewire_context::Grants {
                    record_audio: rights.contains(&Right::RecordAudio),
                    camera: rights.contains(&Right::Camera),
                };
                let ctx = m
                    .create(app_id, grants)
                    .with_context(|| format!("{name}: PipeWire security context"))?;
                let n = PIPEWIRE_CONTEXTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                match m.tier() {
                    pipewire_context::Tier::Enforced => log(format_args!(
                        "pipewire: security context applied tier=enforced ({name}: record_audio={} camera={}) contexts={n}",
                        grants.record_audio, grants.camera
                    )),
                    pipewire_context::Tier::WriteRestricted => log(format_args!(
                        "pipewire: security context applied tier=write-restricted (capture not restricted: session manager grants read to restricted clients) ({name}) contexts={n}"
                    )),
                }
                let m = Mount {
                    host: ctx.socket().to_path_buf(),
                    at: socket.clone(),
                    writable: false,
                };
                (Some(m), Some(ctx))
            }
        };
        let (wayland_mount, wayland) = match &self.wayland {
            None => (None, None),
            Some(Wayland {
                socket,
                contexts: None,
            }) => (Some(ro_at_own_path(socket)), None),
            Some(Wayland {
                socket,
                contexts: Some(c),
            }) => {
                let ctx = c
                    .create(app_id)
                    .with_context(|| format!("{name}: Wayland security context"))?;
                log(format_args!("wayland: security context applied ({name})"));
                let m = Mount {
                    host: ctx.socket().to_path_buf(),
                    at: socket.clone(),
                    writable: false,
                };
                (Some(m), Some(ctx))
            }
        };
        Ok((
            wayland_mount.into_iter().chain(pipewire_mount).collect(),
            (wayland, pipewire),
        ))
    }

    /// atl-app-launcher's own options for a process of `package` (None: the shell's command, which runs the runtime's own ISA): app mode, the target SDK, the ISA as zygote args carry it, the PipeWire socket, the test breaks.
    fn launch_options(
        &self,
        target_sdk: i32,
        instruction_set: Option<&str>,
        package: Option<&str>,
    ) -> Vec<String> {
        [format!("--target-sdk={target_sdk}"), "--app".to_owned()]
            .into_iter()
            .chain(instruction_set.map(|isa| format!("--instruction-set={isa}")))
            .chain(package.map(|p| format!("--package={p}")))
            .chain(
                self.pipewire
                    .iter()
                    .map(|p| format!("--pipewire-socket={}", p.socket.display())),
            )
            .chain(
                self.no_audio_service
                    .then(|| "--no-audio-service".to_owned()),
            )
            .chain(self.break_cblk.then(|| "--break-cblk".to_owned()))
            .chain(
                self.no_media_player_service
                    .then(|| "--no-media-player-service".to_owned()),
            )
            .chain(self.break_mix.then(|| "--break-mix".to_owned()))
            .collect()
    }

    /// The `--run-class` command: the launcher running `class` as `uid` (the shell's), exec'd in the sandbox with the app processes' view and the run's property area, not a zygote child (on a device the shell's
    /// `app_process` is no zygote fork either). Its log is `log/<name>.log`. `boot`: the boot classpath plus the run's own jars.
    fn run_class_spawn(
        &self,
        uid: u32,
        name: &str,
        boot: &[String],
        class: &str,
        args: &[String],
    ) -> Result<(Spawn, Held)> {
        let (sockets, held) = self.contexts(name, None, &[])?;
        let boot = boot.join(":");
        let launcher_args: Vec<OsString> = self
            .launch_options(PLATFORM_SDK, None, None)
            .into_iter()
            .chain([
                format!("-Xbootclasspath:{boot}"),
                format!("-Xbootclasspath-locations:{boot}"),
                "-Xnoimage-dex2oat".to_owned(),
                class.to_owned(),
            ])
            .chain(args.iter().cloned())
            .map(OsString::from)
            .collect();
        let (stdout, stderr) = self.bounded_log(name)?;
        Ok((
            Spawn {
                uid,
                context_manager: false,
                code_view: Some(code_view::shown(&self.root.data_root)),
                binder_pids: BinderPids::Sandbox,
                context: self.app_context(uid, name, PLATFORM_SDK, false)?,
                mounts: self.app_view.iter().cloned().chain(sockets).collect(),
                links: vec![],
                devices: self.app_devices.clone(),
                property_area: Some(self.root.run_properties()),
                // no package: it keeps INTERNET as a non-app process
                rights: None,
                app_id: None,
                program: self.launcher.clone(),
                args: launcher_args,
                env: self
                    .art_env()
                    .into_iter()
                    .chain(self.app_env.iter().cloned())
                    .collect(),
                cwd: None,
                stdin: None,
                stdout: stdout.into(),
                stderr: stderr.into(),
            },
            held,
        ))
    }

    /// A package's own directories (as commit made them): its APKs and native libraries read-only at /data/app/<package> (a `system` package's code is in its partition, bound for every app; the others' code is the
    /// code view's, code_view.rs, below this bind, which adds the right to list),
    /// its data and device-protected data read-write. Never the whole /data. Host side: the package's `apps/<package>/{apk,data,data_de}` (`atl-data-root`).
    fn package_mounts(&self, package: &str, system: bool) -> Vec<Mount> {
        use atl_data_root::Item;
        let code = (!system).then(|| (Item::Apk, format!("{DATA_APP}/{package}"), false));
        code.into_iter()
            .chain([
                (Item::Data, app_data_dir(package), true),
                (Item::DataDe, format!("{DATA_USER_DE}/0/{package}"), true),
            ])
            .map(|(item, at, writable)| Mount {
                host: self.root.package(package, item),
                at: PathBuf::from(at),
                writable,
            })
            .collect()
    }

    /// The package's own XDG cache home ([`atl_data_root::xdg_cache_dir`]) at the path its host libraries derive with no variable set, so the app's environment stays a device's: Mesa's shader cache first of all.
    /// Never another package's: a driver runs the code it finds there. Made here, not at install: the user may delete the cache root at any time. AOSP keeps the driver's blob cache in the app's device-protected
    /// `cache` dir (ActivityThread -> HardwareRenderer.setupDiskCache): it outlives an update and goes with the app's cache and data; Mesa's keys hold the driver's build id, so an old entry is never a wrong one.
    fn xdg_cache(&self, package: &str) -> Result<Mount> {
        let host = atl_data_root::xdg_cache_dir(&self.root.cache_root, package);
        std::fs::create_dir_all(&host).with_context(|| format!("creating {}", host.display()))?;
        Ok(Mount {
            host,
            at: DATA_XDG_CACHE.into(),
            writable: true,
        })
    }

    /// The one path rule of a package's profiles, host side: the app mounts ([`Self::profiles`]) and dexopt's current and reference profiles ([`Self::dexopt_paths`]) both come from here.
    fn profile_dirs(&self, package: &str) -> Result<(PathBuf, PathBuf)> {
        atl_data_root::prepare_profiles(&self.root.cache_root, package)
    }

    /// The package's profile dirs under the cache root ([`atl_data_root::prepare_profiles`]), made here like [`Self::xdg_cache`]: `cur` writable at `PROFILES_CUR/<package>` (the app's saver
    /// writes `primary.prof` there), `ref` read-only at `PROFILES_REF/<package>` (AOSP: the app reads the reference profile, never writes it). Both are the package's own; no other package sees them.
    fn profiles(&self, package: &str) -> Result<[Mount; 2]> {
        let (cur, rf) = self.profile_dirs(package)?;
        // the idle compile's order: the last used first
        let used = atl_data_root::dexopt_used_file(&self.root.cache_root, package);
        if let Err(e) = std::fs::File::create(&used).and_then(|f| f.set_modified(SystemTime::now()))
        {
            log(format_args!("{}: {e}", used.display()));
        }
        Ok([
            Mount {
                host: cur,
                at: PathBuf::from(format!("{PROFILES_CUR}/{package}")),
                writable: !self.break_profile_readonly,
            },
            Mount {
                host: rf,
                at: PathBuf::from(format!("{PROFILES_REF}/{package}")),
                writable: false,
            },
        ])
    }

    /// A package's own external dirs (`apps/<package>/external/{data,obb}`), bound at Android/{data,obb}/<package> under the shared storage root, with /sdcard linked to that root: no permission needed,
    /// never the root itself (plan Storage/SAF).
    fn external_storage(&self, package: &str) -> ([Mount; 2], Link) {
        let external = self.root.package(package, atl_data_root::Item::External);
        let shared = PathBuf::from(SHARED_STORAGE);
        (
            ["data", "obb"].map(|d| Mount {
                host: external.join(d),
                at: shared.join("Android").join(d).join(package),
                writable: true,
            }),
            Link {
                target: shared,
                at: SDCARD.into(),
            },
        )
    }

    /// Starts the `--run-class` command; a thread reaps it, and its end is the run's (`done`). `held`: its security contexts ([`Host::contexts`]), held until it is reaped.
    fn start_command(self: &Arc<Self>, spawn: Spawn, held: Held) -> Result<i32> {
        let Process {
            mut child,
            host_pid,
            ..
        } = self.broker.spawn(spawn)?;
        let host = Arc::clone(self);
        std::thread::Builder::new()
            .name(format!("reap-{host_pid}"))
            .spawn(move || {
                let status = child.wait();
                drop(held);
                match status {
                    Ok(status) => {
                        // The sandbox's pid 1 reports a child killed by signal N as exit 128 + N
                        match status.code().filter(|c| *c > 128) {
                            Some(c) => log(format_args!(
                                "process {host_pid} ended: {status} (signal {})",
                                c - 128
                            )),
                            None => log(format_args!("process {host_pid} ended: {status}")),
                        }
                        let _ = host.done.send(End::Command(status));
                    }
                    Err(e) => log(format_args!("waiting for process {host_pid}: {e}")),
                }
            })?;
        Ok(host_pid)
    }

    /// The zygote reaped a child (its exit message, [`Zygote::recv_exit`]): the message's uid is the zygote's own (every app uid maps onto it), so the app is found by pid, as AOSP's
    /// AppExitInfoTracker.handleZygoteSigChld (AppExitInfoTracker.java:367, from ProcessList.handleZygoteMessages :5484) and ProcessList.noteAppKill (`mPidsSelfLocked.get(pid)`, :5688) key on it.
    /// Anything left in its cgroup leaf (a web process) is killed with it and the leaf removed (ProcessList.killProcessGroup): nothing an app started outlives it.
    /// `pid`: in the zygote's namespace; `wait_status`: as waitpid gives it.
    fn app_ended(&self, pid: i32, wait_status: i32) {
        let Some((host_pid, killed, app)) = self.processes.ended(|a| a.process.pid == pid) else {
            log(format_args!(
                "zygote child {pid} ended (status {wait_status:#x}): not an app process atld started"
            ));
            return;
        };
        let status = <ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(wait_status);
        log(format_args!("process {host_pid} ended: {status}"));
        if !killed && !self.ending.load(Ordering::Acquire) {
            // names the app: a start that dies before its first frame leaves no window, only this line
            log(format_args!(
                "{}: process {host_pid} ended by itself: {status}",
                app.package
            ));
        }
        // who asked: the services' kill (`killed process`) and the run's end (`left at the end`) have their lines; any other signal came from no part of ATL
        if !killed
            && !self.ending.load(Ordering::Acquire)
            && std::os::unix::process::ExitStatusExt::signal(&status).is_some()
        {
            log(format_args!(
                "process {host_pid}: the signal was not asked for by the services or atld: the process itself, another process, or the kernel"
            ));
        }
        if let Err(e) = app.process.group.end() {
            log(format_args!("process {host_pid}: its cgroup leaf: {e}"));
        }
    }

    /// The services' start request: ProcessList.startProcessLocked's Process.start, as a fork of the zygote.
    fn start_app(self: &Arc<Self>, req: &StartRequest) -> Result<i32> {
        let Committed { uid, system, .. } = self
            .installd
            .committed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&req.package)
            .cloned()
            .with_context(|| format!("{}: not an installed package", req.package))?;
        ensure!(
            uid == req.uid,
            "{}: installed as uid {uid}, asked for {}",
            req.package,
            req.uid
        );
        ensure!(
            !self.unmigrated.contains(&req.package),
            "{}: not started: its data is in both the old device tree and apps/{} under {} (not merged); move or remove one copy",
            req.package,
            req.package,
            self.root.data_root.display()
        );
        let name = &req.process_name;
        let app_id = atl_platform_types::app_id(&req.package)?;
        let (sockets, held) = self.contexts(name, Some(&app_id), &req.rights)?;
        let (external, sdcard) = self.external_storage(&req.package);
        let mut mounts: Vec<Mount> = self.app_view.iter().cloned().chain(sockets).collect();
        // a translated app's host readers see the guest's CPU, as on a device (libnativebridge MountCpuinfo); bound after the fresh /proc
        mounts.extend(cpuinfo_mount(&self.cpuinfo, Some(&req.instruction_set)));
        mounts.extend(external);
        mounts.extend(self.package_mounts(&req.package, system));
        mounts.push(self.xdg_cache(&req.package)?);
        mounts.extend(self.profiles(&req.package)?);
        // /data/system is the system uid's (init.rc `mkdir /data/system 0775 system system`): a process of that uid (SettingsProvider, shared user android.uid.system) writes its state
        // there (Environment.getUserSystemDirectory: /data/system/users/<user>); no other uid sees it. The zygote's view has it ([`start_zygote`]).
        if atl_services_types::permission::app_id(req.uid) == AID_SYSTEM {
            mounts.push(Mount {
                host: self.root.data().join("system"),
                at: PathBuf::from(format!("{DATA}/system")),
                writable: true,
            });
        }
        let (stdout, stderr) = self.bounded_log(name)?;
        let (cas16_lock, cas16_why) = self.cas16.resolve(req.category, req.flags);
        let cas16_mode = if cas16_lock.is_some() { "lock" } else { "stop" };
        let settings = self.desktop.settings()?;
        let (relaxed, relaxed_why) = game::stored_entry(
            atl_engine_api::RELAXED_FLOAT_ENV,
            "--relaxed-float",
            self.relaxed_float,
            settings.relaxed_float(&req.package),
            req.category,
            req.flags,
        );
        let relaxed_mode = if relaxed.is_some() { "on" } else { "off" };
        let (gl_name, gl_name_why) = game::stored_entry(
            atl_engine_api::GL_NAME_ENV,
            "--gl-name",
            self.gl_name,
            settings.gl_name(&req.package),
            req.category,
            req.flags,
        );
        let gl_name_mode = if gl_name.is_some() { "on" } else { "off" };
        let (clear, clear_why) = game::entry(
            atl_engine_api::CODE_CLEAR_ENV,
            game::forced(self.code_clear, "--code-clear"),
            req.category,
            req.flags,
        );
        let clear_mode = if clear.is_some() { "on" } else { "off" };
        let app = AppSpawn {
            uid: req.uid,
            nice_name: name.clone(),
            background: req.background,
            cgroup_parent: self.cgroups.dir.clone(),
            cgroup_limits: leaf_limits(&self.cgroups),
            context: self.app_context(req.uid, name, req.target_sdk, req.privileged)?,
            code_view: Some(code_view::shown(&self.root.data_root)),
            mounts,
            links: vec![sdcard],
            devices: self.app_devices.clone(),
            rights: req.rights.clone(),
            launch: self.launch_options(
                req.target_sdk,
                Some(&req.instruction_set),
                Some(&req.package),
            ),
            target_sdk: req.target_sdk,
            disabled_compat_changes: req.disabled_compat_changes.clone(),
            instruction_set: req.instruction_set.clone(),
            // ART's native bridge gets it as zygote's specialization hands it (patches/aosp/art 0003: its code cache there); ignored when no bridge is loaded
            app_data_dir: app_data_dir(&req.package),
            class: req.entry_point.clone(),
            args: req.args.clone(),
            // the runtime's own variables are the zygote's already; the library path is the zygote's (the broker adds it)
            env: self
                .art_env()
                .into_iter()
                .filter(|(k, _)| *k != self.lib.0)
                .chain(cas16_lock)
                .chain(relaxed)
                .chain(gl_name)
                .chain(clear)
                .chain(self.app_env.iter().cloned())
                .collect(),
            app_id: Some(app_id),
            stdout,
            stderr,
        };
        // the registry is held across the fork: the exit message of a child that dies at once finds its record
        let system_server = is_system_server(req.uid, name);
        let pid = self.processes.start(&req.package, || {
            let process = self.broker.spawn_app(&self.zygote, app)?;
            anyhow::Ok((
                process.host_pid,
                AppRecord {
                    process,
                    package: req.package.clone(),
                    system_server,
                    _held: held,
                },
            ))
        })?;
        let _ = self.first_app_ms.set(wall_ms());
        log(format_args!(
            "started {} (package {}): uid {}, host pid {pid}",
            req.process_name, req.package, req.uid
        ));
        log(format_args!("cas16 {cas16_mode} {name}: {cas16_why}"));
        log(format_args!(
            "relaxed-float {relaxed_mode} {name}: {relaxed_why}"
        ));
        log(format_args!("code-clear {clear_mode} {name}: {clear_why}"));
        log(format_args!("gl-name {gl_name_mode} {name}: {gl_name_why}"));
        Ok(pid)
    }

    /// The services' kill request: only for a process they started. `Processes::kill` marks it dying with the signal; the zygote reports the exit a moment later.
    fn kill(&self, pid: i32) -> Result<()> {
        self.processes
            .kill(pid, |a| a.process.kill())
            .with_context(|| format!("pid {pid} is not a live process the services started"))??;
        log(format_args!("killed process {pid}"));
        Ok(())
    }

    /// The services' program-pid request: only for a process they started. Its pid as it sees itself (Process.myPid): its pid in the zygote's namespace.
    fn program_pid(&self, pid: i32) -> Result<i32> {
        self.processes
            .controlled(pid, |a| a.process.pid)
            .with_context(|| format!("pid {pid} is not a live process the services started"))
    }

    /// The services' group change: the weight and cores of the process's cgroup leaf, each where its controller is on ([`atl_platform_host::cgroup_scope::enable_cpu`]).
    fn set_process_group(&self, pid: i32, group: ProcessGroup) -> Result<()> {
        if leaf_limits(&self.cgroups).is_off() {
            return Ok(());
        }
        self.processes
            .controlled(pid, |a| a.process.group.set_group(group))
            .with_context(|| format!("pid {pid} is not a live process the services started"))??;
        Ok(())
    }

    /// The run's use as the app of process `pid` sees it (usage.rs).
    fn usage(&self, pid: i32) -> Result<Response> {
        let mut package = None;
        self.processes.each(|host_pid, _, app| {
            if host_pid == pid {
                package = Some(app.package.clone());
            }
        });
        let package = package.with_context(|| format!("pid {pid} is not a live app process"))?;
        let report = serde_json::to_string(&self.meter.report(&package))?;
        Ok(Response::Usage { report })
    }

    /// Kills every live app process (the run's end), as AOSP kills an app process: its cgroup leaf, then removes the leaves once empty (their exit messages may not come: the zygote ends too).
    fn kill_apps(&self) {
        self.processes.each(|pid, killed, app| {
            // a killed one is dying already: its exit message has not come yet
            if !killed {
                log(format_args!("left at the end: {pid}"));
            }
            let _ = app.process.kill();
        });
        self.processes.each(|pid, _, app| {
            if let Err(e) = app.process.group.end() {
                log(format_args!("process {pid}: its cgroup leaf: {e}"));
            }
        });
    }

    /// Whether the zygote is gone.
    fn zygote_ended(&self) -> Result<bool> {
        let mut fds = [rustix::event::PollFd::new(
            &self.zygote_ended,
            rustix::event::PollFlags::IN,
        )];
        Ok(rustix::event::poll(&mut fds, Some(&rustix::event::Timespec::default()))? != 0)
    }

    fn clock(&self) -> std::sync::MutexGuard<'_, IdleClock> {
        self.clock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The services' `Use`: what is in use now, logged when it changes (the harness reads the `nothing in use` line).
    fn used(&self, holder: Option<String>) {
        if self.ending.load(Ordering::Acquire) {
            // atld's own teardown ends what was in use
            return;
        }
        let mut clock = self.clock();
        match &holder {
            Some(h) => log(format_args!("in use: {h}")),
            None => log(format_args!("{}", idle_line(clock.policy()))),
        }
        if holder.is_some() {
            self.idle_dexopt.used();
        }
        if clock.used(holder, Instant::now()) {
            self.idle_dexopt.idle_began(&mut clock);
        }
    }

    /// The main loop's question: the policy when the run ends now. From a Some on, the run is ending.
    fn idle_end(&self) -> Option<IdleExit> {
        let clock = self.clock();
        clock.due(Instant::now()).then(|| {
            // under the clock lock: a later `idle-exit` or `start` must not be told it stays
            self.ending.store(true, Ordering::Release);
            clock.policy()
        })
    }

    /// Control `stop`: the end has begun before its `ok` goes out, not when the main loop wakes, so a `start` sent after that `ok` is answered [`ENDING`]. Under the clock lock, as [`Host::idle_end`].
    fn stop(&self) {
        let _clock = self.clock();
        self.ending.store(true, Ordering::Release);
        let _ = self.done.send(End::Stop);
    }

    /// Runs `answer` as a request in flight: in use until it returns. [`ENDING`] once the run's end has begun.
    fn request(&self, answer: impl FnOnce() -> String) -> String {
        {
            let mut clock = self.clock();
            if self.ending.load(Ordering::Acquire) {
                return ENDING.to_owned();
            }
            clock.begin_request(Instant::now());
            self.idle_dexopt.cancel();
        }
        let reply = answer();
        let mut clock = self.clock();
        if clock.end_request(Instant::now()) {
            self.idle_dexopt.idle_began(&mut clock);
        }
        reply
    }

    /// Control `idle-exit <value>`: `ok <the value now in force>`.
    fn set_idle_exit(&self, value: &str) -> String {
        match value
            .parse::<IdleExitArg>()
            .map_err(anyhow::Error::msg)
            .and_then(resolve_idle_exit)
        {
            Ok(value) => {
                self.clock().set_policy(value);
                format!("ok {value}")
            }
            Err(e) => format!("error idle-exit {e:#}"),
        }
    }

    /// Control `status`: `ok <idle-exit> <app processes alive, a killed one not counted>`, then `in-use <holder>`, or `idle` with the seconds left when the run ends by itself.
    fn status(&self) -> String {
        let mut apps = 0;
        self.processes
            .each(|_, killed, _| apps += usize::from(!killed));
        let clock = self.clock();
        let usage = match clock.usage(Instant::now()) {
            Usage::InUse(holder) => format!("in-use {holder}"),
            Usage::Idle(None) => "idle".to_owned(),
            // the second begun counts: `ends in 0s` is never told of a run that goes on
            Usage::Idle(Some(left)) => {
                format!(
                    "idle {}",
                    left.as_secs() + u64::from(left.subsec_nanos() > 0)
                )
            }
        };
        format!("ok {} {apps} {usage}", clock.policy())
    }
}

/// The policy `value` stands for: `setting` reads the user's `apps.toml`.
fn resolve_idle_exit(value: IdleExitArg) -> Result<IdleExit> {
    match value {
        IdleExitArg::Value(v) => Ok(v),
        IdleExitArg::Setting => desktop::idle_exit_setting(),
    }
}

/// What atld logs when nothing is in use any more.
fn idle_line(policy: IdleExit) -> String {
    let what = match policy {
        IdleExit::Now => "ends".to_owned(),
        IdleExit::After(_) => format!("ends in {policy}"),
        IdleExit::Never => "goes on".to_owned(),
    };
    format!("nothing in use: the run {what} (--idle-exit {policy})")
}

/// How long `Commit` waits for the processes of an updated package to be reaped ([`Processes::wait_gone`]; the launcher reports a death a moment after it). 2 s is a loaded machine's margin.
const REAP_WAIT: Duration = Duration::from_secs(2);

impl Host {
    /// The control command `start <package>[/<class>]`: atl-am as the shell uid (AID_SHELL), a startActivity with no caller app; waits for it. Its reply line, `ok <am line>` or `error <why>`.
    fn am_start(&self, component: &str) -> String {
        let Some(am) = &self.am else {
            return "error atld has no --am".to_owned();
        };
        let log = self.root.log("am");
        let spawn = || -> Result<Spawn> {
            let (stdout, stderr) =
                to_log(OpenOptions::new().create(true).append(true).open(&log)?)?;
            Ok(Spawn {
                uid: AID_SHELL,
                context_manager: false,
                code_view: None,
                binder_pids: BinderPids::Host,
                context: atl_sepolicy::domains::SHELL.to_owned(),
                mounts: vec![],
                links: vec![],
                devices: vec![],
                property_area: Some(self.root.properties()),
                rights: None,
                app_id: None,
                program: am.clone(),
                args: vec!["start".into(), component.into()],
                env: vec![self.lib.clone()],
                cwd: None,
                stdin: None,
                stdout,
                stderr,
            })
        };
        let outcome = spawn()
            .and_then(|s| Ok(self.broker.spawn(s)?))
            .and_then(|mut p| Ok(p.child.wait()?));
        let last = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .rev()
            .find(|l| l.starts_with("am: "))
            .unwrap_or("")
            .to_owned();
        match outcome {
            Ok(s) if s.success() => format!("ok {last}"),
            Ok(s) => format!("error atl-am {s}: {last}"),
            Err(e) => format!("error {e:#}"),
        }
    }

    /// The control command `capture <package> <out>`: the package's window picture, RGBA rows, is written to `out` by atl-screencap run as the shell uid; waits for it.
    /// Reply `ok <screencap line>` or `error <why>`.
    fn capture(&self, args: &str) -> String {
        match args.split_once(' ') {
            Some((package, out)) if !package.is_empty() && !out.is_empty() => {
                let reply = self.screencap(package, out);
                log(format_args!("control: capture {package}: {reply}"));
                reply
            }
            _ => "error capture takes <package> <out>".to_owned(),
        }
    }

    fn screencap(&self, package: &str, out: &str) -> String {
        let Some(screencap) = &self.screencap else {
            return "error atld has no --screencap".to_owned();
        };
        let log = self.root.log("screencap");
        let spawn = || -> Result<Spawn> {
            // the picture is stdout, the file opened here (the sandbox has no mount of `out`); the log is stderr
            let (_, stderr) = to_log(OpenOptions::new().create(true).append(true).open(&log)?)?;
            Ok(Spawn {
                uid: AID_SHELL,
                context_manager: false,
                code_view: None,
                binder_pids: BinderPids::Host,
                context: atl_sepolicy::domains::SHELL.to_owned(),
                mounts: vec![],
                links: vec![],
                devices: vec![],
                property_area: Some(self.root.properties()),
                rights: None,
                app_id: None,
                program: screencap.clone(),
                args: vec![package.into()],
                env: vec![self.lib.clone()],
                cwd: None,
                stdin: None,
                stdout: std::fs::File::create(out)?.into(),
                stderr,
            })
        };
        let outcome = spawn()
            .and_then(|s| Ok(self.broker.spawn(s)?))
            .and_then(|mut p| Ok(p.child.wait()?));
        let last = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .rev()
            .find(|l| l.starts_with("screencap: "))
            .unwrap_or("")
            .to_owned();
        match outcome {
            Ok(s) if s.success() => format!("ok {last}"),
            Ok(s) => format!("error atl-screencap {s}: {last}"),
            Err(e) => format!("error {e:#}"),
        }
    }
}

/// `start`'s reply: [`ENDING`] once the run's end has begun, also when it began under the start and failed it (its services went away): the client then waits for the root and starts an atld of its own.
fn start_reply(ending: impl Fn() -> bool, start: impl FnOnce() -> String) -> String {
    if ending() {
        return ENDING.to_owned();
    }
    let reply = start();
    if reply.starts_with("error") && ending() {
        return ENDING.to_owned();
    }
    reply
}

/// The run's control socket, `<root>/control.sock` (maintainer decision 2026-11-06: the run ends on an explicit stop, not with an app): one command line per connection, one reply line.
/// `stop` ends the run (reply `ok`); `idle-exit <0|never>` and `status` ([`Host::set_idle_exit`], [`Host::status`]); `start <package>[/<class>]` starts an activity as `am start` does ([`Host::am_start`]; [`ENDING`] once the run's end has begun); `capture <package> <out>` writes the package's window picture to `out` ([`Host::capture`]). Anything else: `error unknown command`.
fn serve_run_control(host: Arc<Host>, listener: UnixListener) {
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let mut line = String::new();
        if BufReader::new(&conn).read_line(&mut line).is_err() {
            continue;
        }
        let line = line.trim();
        let reply = match line.split_once(' ').unwrap_or((line, "")) {
            ("stop", "") => {
                log(format_args!("control: stop"));
                host.stop();
                "ok".to_owned()
            }
            ("start", component) if !component.is_empty() => {
                let reply = host.request(|| {
                    start_reply(
                        || host.ending.load(Ordering::Acquire),
                        || host.am_start(component),
                    )
                });
                log(format_args!("control: start {component}: {reply}"));
                reply
            }
            ("idle-exit", value) if !value.is_empty() => {
                let reply = host.request(|| host.set_idle_exit(value));
                log(format_args!("control: idle-exit {value}: {reply}"));
                reply
            }
            ("status", "") => host.status(),
            ("capture", rest) => host.capture(rest),
            _ => "error unknown command".to_owned(),
        };
        let _ = writeln!(conn, "{reply}");
    }
}

impl Host {
    /// Shows `package`'s notification `key` through the desktop's service. A tier change is logged as it is seen; a post with no service is logged once per package (the services count each).
    fn notify(
        &self,
        package: &str,
        key: &str,
        content: control::NotificationContent,
    ) -> Result<control::NotifyOutcome> {
        let before = self.notifications.tier();
        let n = DesktopNotification {
            // no package label reaches atld yet: the package names the source (notifications plan N3 wants the label)
            app_name: package.to_owned(),
            app_id: atl_platform_types::app_id(package)?,
            summary: content.summary,
            body: content.body,
            urgency: match content.urgency {
                control::NotificationUrgency::Low => Urgency::Low,
                control::NotificationUrgency::Normal => Urgency::Normal,
            },
            resident: content.resident,
            silent: content.silent,
        };
        let posted = self.notifications.post(key, &n)?;
        let after = self.notifications.tier();
        if after != before {
            log(format_args!("notification: tier {}", after.label()));
        }
        Ok(match posted {
            Posted::Shown => control::NotifyOutcome::Shown,
            Posted::Updated => control::NotifyOutcome::Updated,
            Posted::NoService => {
                let mut unshown = self.unshown.lock().unwrap_or_else(|e| e.into_inner());
                if unshown.insert(package.to_owned()) {
                    log(format_args!(
                        "notification: not shown: no notification service ({package})"
                    ));
                }
                control::NotifyOutcome::NoService
            }
        })
    }

    /// The host dir of package code at Android path `code`: /data/app's is the data root's, a partition's lies in the runtime root.
    fn code_dir(&self, code: &str) -> PathBuf {
        match code
            .strip_prefix(DATA_APP)
            .and_then(|n| n.strip_prefix('/'))
        {
            Some(name) => self.root.package(name, atl_data_root::Item::Apk),
            None => self.root.root.join(code.trim_start_matches('/')),
        }
    }

    /// Control `LauncherEntries`: the entry carries the installed code's stamp, what a later start compares to skip the icons' render.
    fn launcher_entries(
        &self,
        package: &str,
        app: (i32, i32),
        entries: Vec<control::LauncherActivityEntry>,
    ) -> Result<()> {
        let code = self
            .installd
            .committed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(package)
            .map(|c| c.code.clone())
            .with_context(|| format!("{package}: not an installed package"))?;
        let stamp = installed_code::stamp(&code, &self.code_dir(&code))?;
        self.desktop.publish(
            &atl_data_root::system_dir(&self.root.data_root),
            package,
            stamp,
            app,
            entries,
        )
    }

    /// The installer's `--launcher-icons` argument for the code at Android path `code`, when its icons are not installed (`fresh`: new code, always drawn).
    fn icon_option(&self, code: &str, host_dir: &Path, fresh: bool) -> Result<Option<OsString>> {
        let draw = if fresh {
            self.desktop.enabled()
        } else {
            self.desktop
                .needs_icons(&installed_code::stamp(code, host_dir)?)
        };
        Ok(draw.then(|| {
            log(format_args!("desktop: render icons: {code}"));
            format!("--launcher-icons={}", desktop::ICON_PX).into()
        }))
    }

    /// Withdraws notification `key`; whether one of it was shown.
    fn withdraw(&self, key: &str) -> Result<bool> {
        Ok(self.notifications.withdraw(key)?)
    }
}

/// The control connection's server: installer requests (installd's file work) run on the installer lane, the night, the network and the monitors wait on a lane each, every other request on this thread, in arrival order.
fn serve_control(host: Arc<Host>, fd: std::os::fd::OwnedFd) {
    let result = control::serve_lanes(
        fd,
        answerer(Arc::clone(&host)),
        answerer(Arc::clone(&host)),
        answerer(Arc::clone(&host)),
        answerer(Arc::clone(&host)),
        answerer(host),
    );
    if let Err(e) = result {
        log(format_args!("process control ended: {e}"));
    }
}

/// One control request answered on `host`: a failure is an `Error` reply and a log line. Each thread gets its own instance.
fn answerer(host: Arc<Host>) -> impl FnMut(Request) -> Response + Send + 'static {
    move |request| {
        let outcome = match request {
            Request::Usage { pid } => host.usage(pid),
            Request::Start(req) => host.start_app(&req).map(|pid| Response::Started { pid }),
            Request::Kill { pid } => host.kill(pid).map(|()| Response::Killed),
            Request::ProgramPid { pid } => host
                .program_pid(pid)
                .map(|pid| Response::ProgramPid { pid }),
            Request::SetProcessGroup { pid, group } => {
                host.set_process_group(pid, group).map(|()| Response::Noted)
            }
            Request::Install { session } => host.install(session),
            Request::Inherit { session, package } => host.inherit(session, &package),
            Request::Commit {
                session,
                package,
                uid,
                names,
            } => host
                .commit(session, &package, uid, &names)
                .map(|()| Response::Committed),
            Request::Dexopt {
                session,
                package,
                names,
                plan,
            } => host
                .dexopt(session, &package, &names, plan)
                .map(|()| Response::Dexopted),
            Request::Abandon { session, refusal } => host
                .abandon(session, &refusal)
                .map(|()| Response::Abandoned),
            Request::ScanMany { dirs } => Ok(host.scan_many(&dirs)),
            Request::ScanCommit { dir, package, uid } => host
                .scan_commit(&dir, &package, uid)
                .map(|()| Response::Committed),
            Request::RemoveCode { package } => {
                host.remove_code(&package).map(|()| Response::CodeRemoved)
            }
            Request::ClearCodeCache { package } => host
                .clear_code_cache(&package)
                .map(|()| Response::CodeCacheCleared),
            Request::Notify {
                package,
                key,
                content,
            } => host
                .notify(&package, &key, content)
                .map(|outcome| Response::Notified { outcome }),
            Request::Withdraw { key } => host
                .withdraw(&key)
                .map(|shown| Response::Withdrawn { shown }),
            Request::LauncherEntries {
                package,
                category,
                flags,
                entries,
            } => host
                .launcher_entries(&package, (category, flags), entries)
                .map(|()| Response::Noted),
            Request::DexoptQueue { replace, packages } => {
                host.dexopt_queue(replace, packages);
                Ok(Response::Noted)
            }
            Request::LauncherSync { packages } => if host.desktop_sync {
                host.desktop.sync(&packages)
            } else {
                Ok(())
            }
            .map(|()| Response::Noted),
            Request::Use { holder } => {
                host.used(holder);
                Ok(Response::Noted)
            }
            Request::Network => Ok(Response::Network {
                network: host.network.get().map(|n| n.to_arg()),
            }),
            Request::NetworkChange { seen } => seen
                .as_deref()
                .map(atl_platform_host::DefaultNetwork::parse_arg)
                .transpose()
                .map(|seen| match host.network.wait_change(seen) {
                    Some(now) => Response::Network {
                        network: now.map(|n| n.to_arg()),
                    },
                    // the run is ending: not a failure to log
                    None => Response::Error {
                        message: "the run is ending".into(),
                    },
                })
                .map_err(anyhow::Error::msg),
            Request::NightChange { seen_dark } => match &host.night {
                Some(night) => Ok(night.wait_change(seen_dark).map_or_else(
                    // the run is ending: not a failure to log
                    || Response::Error {
                        message: "the run is ending".into(),
                    },
                    |dark| Response::Night { dark },
                )),
                None => Err(anyhow::anyhow!(
                    "the desktop's colour scheme is not followed"
                )),
            },
            Request::MonitorsChange { seen } => match host.monitors.wait_change(seen) {
                Some(monitors) => Ok(Response::Monitors { monitors }),
                // the run is ending: not a failure to log
                None => Ok(Response::Error {
                    message: "the run is ending".into(),
                }),
            },
            Request::DiskSpace => app_sizes::disk_space(&host.root.data_root)
                .map(|(total, free)| Response::DiskSpace { total, free }),
            Request::AppSize { packages } => {
                app_sizes::app_size(&host.root.data_root, &host.root.cache_root, &packages)
                    .map(|sizes| Response::Sizes { sizes })
            }
            Request::UserSize => app_sizes::user_size(&host.root.data_root, &host.root.cache_root)
                .map(|sizes| Response::Sizes { sizes }),
        };
        outcome.unwrap_or_else(|e| {
            log(format_args!("control request failed: {e:#}"));
            Response::Error {
                message: format!("{e:#}"),
            }
        })
    }
}

/// The node in gralloc's ready line (`gralloc: ready (<node>)`).
fn gralloc_node(log: &str) -> Option<String> {
    let rest = log
        .lines()
        .find_map(|l| l.strip_prefix(GRALLOC_READY_LINE))?;
    let node = rest.trim().strip_prefix('(')?.strip_suffix(')')?;
    Some(node.to_owned())
}

/// Waits until `child`'s `log` holds `line`; fails when it exits first (naming its log, which says why) or after `limit`.
fn wait_ready(
    child: &mut Child,
    log: &Path,
    line: &str,
    what: &str,
    limit: Duration,
) -> Result<()> {
    let start = Instant::now();
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.contains(line) {
            return Ok(());
        }
        if let Some(s) = child.try_wait()? {
            bail!(
                "{what} exited {s}:\n{}\n(log {})",
                text.trim(),
                log.display()
            );
        }
        if start.elapsed() > limit {
            bail!("{what} not ready after {limit:?} (log {})", log.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The accelerometer the run's apps get: `--tilt-keys` and whether the host lists one now (the same listing the services' sensor source reads, [`atl_platform_host::PlatformSensors`]). The one place that decides; the injection, the tilt property and the sensor-hardware feature read its answer.
fn accelerometer_source(a: &Args) -> compositor_registry::AccelerometerSource {
    use atl_platform_host::Sensors as _;
    let real = atl_platform_host::PlatformSensors::default()
        .accelerometers()
        .len();
    let source = a.tilt_keys.source(real > 0);
    log(format_args!(
        "sensors: accelerometer {source:?} (--tilt-keys {}, host lists {real})",
        a.tilt_keys
    ));
    source
}

/// The sensor-hardware feature of `source`: declared for a real or injected accelerometer, absent for none.
fn accelerometer_feature(
    source: compositor_registry::AccelerometerSource,
) -> Option<(&'static str, i32)> {
    (source != compositor_registry::AccelerometerSource::None)
        .then_some(FEATURE_SENSOR_ACCELEROMETER)
}

/// The run's key tilt: Some where `source` is the key tilt. The knobs are refused by the setting, not by the host: with `--tilt-keys off` (a usage error that does not depend on the machine's sensors; clap's `requires` cannot say it: the default does not count as given), while `auto` on a host with an accelerometer takes and ignores them.
fn tilt_config(
    a: &Args,
    source: compositor_registry::AccelerometerSource,
) -> Result<Option<compositor_registry::TiltConfig>> {
    if a.tilt_keys == TiltKeys::Off {
        ensure!(
            a.tilt_max_deg.is_none()
                && a.tilt_ramp_ms.is_none()
                && a.tilt_period_ms.is_none()
                && !a.tilt_probe_unfocused,
            "--tilt-max-deg, --tilt-ramp-ms, --tilt-period-ms and --tilt-probe-unfocused set the key tilt: not with --tilt-keys off"
        );
    }
    if source != compositor_registry::AccelerometerSource::Keys {
        return Ok(None);
    }
    let d = compositor_registry::TiltConfig::default();
    Ok(Some(compositor_registry::TiltConfig {
        max_deg: a.tilt_max_deg.unwrap_or(d.max_deg),
        ramp_ms: a.tilt_ramp_ms.unwrap_or(d.ramp_ms),
        period_ms: a.tilt_period_ms.unwrap_or(d.period_ms),
        probe_unfocused: a.tilt_probe_unfocused,
    }))
}
/// The planned GPU node: (node, how chosen, the display's modifier lists, the display probe's renderer or why it named no node).
type Planned = (String, NodeSource, Vec<(u32, Vec<u64>)>, String);

/// The render path's app environment and whether the apps' GPUs import a gralloc buffer.
type RenderPath = (Vec<(OsString, OsString)>, Option<node::Imports>);

/// A system process's spawn description (name, program, args, context manager, stdin).
type SystemSpawn<'a> = dyn Fn(&str, &Path, Vec<OsString>, bool, Option<std::os::fd::OwnedFd>) -> Result<Spawn>
    + Sync
    + 'a;

/// A probe thread's result; its panic goes on in this thread.
fn joined<T>(probe: std::thread::ScopedJoinHandle<'_, T>) -> T {
    probe
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// The guest cpuinfo of each translated ISA ([`staged_engines`]), in a file of the run's root.
fn probe_cpuinfo(
    a: &Args,
    r: &Root,
    broker: &Broker,
    system_spawn: &SystemSpawn<'_>,
    placed: &[(PathBuf, PathBuf)],
) -> Result<BTreeMap<String, PathBuf>> {
    let mut cpuinfo = BTreeMap::new();
    if let Some(probe) = &a.cpuinfo_probe {
        for isa in staged_engines(&a.abis, placed) {
            let name = format!("cpuinfo-probe-{isa}");
            let cached = r.root.join(format!("cpuinfo.{isa}"));
            let mut spawn = system_spawn(&name, probe, vec![isa.clone().into()], false, None)?;
            spawn.mounts.push(Mount {
                host: r.system(),
                at: SYSTEM.into(),
                writable: false,
            });
            spawn.stdout = std::fs::File::create(&cached)?.into();
            let status = broker
                .spawn(spawn)
                .with_context(|| format!("starting {}", probe.display()))?
                .child
                .wait()?;
            let len = std::fs::metadata(&cached)?.len();
            ensure!(
                status.success() && len > 0,
                "{} {isa} exited {status} after {len} bytes:\n{}",
                probe.display(),
                std::fs::read_to_string(r.log(&name))?.trim()
            );
            log(format_args!("cpuinfo-probe: {isa} {len} bytes"));
            cpuinfo.insert(isa, cached);
        }
    }
    Ok(cpuinfo)
}

/// The run's GPU node (None without `--gralloc`) and the display probe's GL renderer (None: no display probe ran; the apps' GTK renderer follows it, gsk_tier).
fn probe_gpu_node(
    a: &Args,
    r: &Root,
    broker: &Broker,
    system_spawn: &SystemSpawn<'_>,
) -> Result<(Option<Planned>, Option<String>)> {
    let mut planned: Option<Planned> = None;
    let mut display_renderer: Option<String> = None;
    if a.gralloc.is_some() {
        let Some(probe) = &a.gpu_probe else {
            bail!("--gralloc needs --gpu-probe (atl-egl-probe)");
        };
        let display_node = match (&a.ui, &a.gpu_probe) {
            (None, _) => Err("headless run".to_owned()),
            (Some(_), None) => bail!("--gralloc with --ui needs --gpu-probe (atl-egl-probe)"),
            (Some(_), Some(probe)) => {
                let mut spawn = system_spawn(
                    "gpu-probe",
                    probe,
                    vec!["--display-node".into()],
                    false,
                    None,
                )?;
                spawn.context = atl_sepolicy::domains::GRAPHICS_ALLOCATOR.to_owned();
                // every GPU's class: the probe asks which one the display picks, and NVIDIA's EGL opens its nodes even to decline
                spawn.devices = gpu::all_device_classes().context("the GPUs' device nodes")?;
                log(format_args!("gpu-probe: devices {:?}", spawn.devices));
                spawn.mounts.extend(desktop_mounts(true)?);
                let mut p = broker
                    .spawn(spawn)
                    .with_context(|| format!("starting {}", probe.display()))?;
                let status = p.child.wait()?;
                let text = std::fs::read_to_string(r.log("gpu-probe"))?;
                let (node, renderer) = node::parse_display_line(&text)
                    .filter(|_| status.success())
                    .with_context(|| {
                        format!(
                            "{} --display-node exited {status}:\n{}",
                            probe.display(),
                            text.trim()
                        )
                    })?;
                let modifiers = node::parse_modifiers_lines(&text);
                display_renderer = Some(renderer.clone());
                node.map(|n| (n, renderer.clone(), modifiers))
                    .ok_or(format!("renderer {renderer}"))
            }
        };
        planned = Some(match display_node {
            Ok((n, renderer, modifiers)) => (n, NodeSource::Display, modifiers, renderer),
            Err(why) => {
                // gralloc's own trial (atl_gralloc_service Backend::start), in the probe, with the grant the trial needs: every GPU
                let mut spawn =
                    system_spawn("gpu-trial", probe, vec!["--trial-node".into()], false, None)?;
                spawn.context = atl_sepolicy::domains::GRAPHICS_ALLOCATOR.to_owned();
                spawn.devices = gpu::all_device_classes().context("the GPUs' device nodes")?;
                let mut p = broker
                    .spawn(spawn)
                    .with_context(|| format!("starting {}", probe.display()))?;
                let status = p.child.wait()?;
                let text = std::fs::read_to_string(r.log("gpu-trial"))?;
                let n = node::parse_trial_line(&text)
                    .filter(|_| status.success())
                    .with_context(|| {
                        format!(
                            "{} --trial-node exited {status}:\n{}",
                            probe.display(),
                            text.trim()
                        )
                    })?;
                (n, NodeSource::Trial, vec![], why)
            }
        });
    }
    Ok((planned, display_renderer))
}

/// The run's GPU's Vulkan drivers (node::VkIcds) with the probe that named them: AOSP's device has one Vulkan driver, its GPU's; every manifest is tried in its own child, so an ICD that aborts without its GPU is excluded and named.
fn probe_vk_icds(
    a: &Args,
    r: &Root,
    broker: &Broker,
    system_spawn: &SystemSpawn<'_>,
    gpu: Option<(String, NodeSource)>,
) -> Result<Option<(PathBuf, node::VkIcds)>> {
    match (gpu, &a.vk_probe) {
        (None, _) => Ok(None),
        (Some(_), None) => bail!("--gralloc needs --vk-probe (atl-vulkan-driver-probe)"),
        (Some((n, source)), Some(probe)) => {
            let mut spawn = system_spawn(
                "vk-icds",
                probe,
                vec![
                    "--icds".into(),
                    "--node".into(),
                    n.into(),
                    "--node-source".into(),
                    source.name().into(),
                ],
                false,
                None,
            )?;
            spawn.context = atl_sepolicy::domains::GRAPHICS_ALLOCATOR.to_owned();
            spawn.devices = gpu::all_device_classes().context("the GPUs' device nodes")?;
            let mut p = broker
                .spawn(spawn)
                .with_context(|| format!("starting {}", probe.display()))?;
            let status = p.child.wait()?;
            let text = std::fs::read_to_string(r.log("vk-icds"))?;
            let icds = node::parse_vk_icds_line(&text)
                .filter(|_| status.success())
                .with_context(|| {
                    format!(
                        "{} --icds exited {status}:\n{}",
                        probe.display(),
                        text.trim()
                    )
                })?;
            Ok(Some((probe.clone(), icds)))
        }
    }
}

/// The render path of the run's GPU and what its GL reports: adds the path's device nodes to `app_devices`, the GLES features and version to `host_features` and `defaults`; returns the path's app environment and whether
/// the apps' GPUs import a gralloc buffer (node::IMPORT_LINE).
#[expect(
    clippy::too_many_arguments,
    reason = "one probe: what it reads and the three lists it adds to"
)]
fn probe_render_path(
    a: &Args,
    r: &Root,
    broker: &Broker,
    system_spawn: &SystemSpawn<'_>,
    planned: Option<&Planned>,
    udmabuf: &std::result::Result<(), String>,
    app_devices: &mut Vec<PathBuf>,
    host_features: &mut Vec<(&str, i32)>,
    defaults: &mut Vec<Property>,
) -> Result<RenderPath> {
    let mut app_env = Vec::new();
    // whether the apps' GPUs import a gralloc buffer, as the probe of the path that runs reports it (node::IMPORT_LINE): gralloc's allocator tier
    let mut imports = None;
    if let (Some((n, ..)), Some(probe)) = (planned, &a.gpu_probe) {
        let probe_renderer = |name: &str,
                              devices: Vec<PathBuf>,
                              env: Vec<(OsString, OsString)>|
         -> Result<
            std::result::Result<(atl_gralloc::node::Renderer, Option<node::Imports>), String>,
        > {
            let mut spawn = system_spawn(
                name,
                probe,
                vec!["--renderer".into(), "--render".into(), n.into()],
                false,
                None,
            )?;
            spawn.context = atl_sepolicy::domains::GRAPHICS_ALLOCATOR.to_owned();
            spawn.devices = devices;
            if udmabuf.is_ok() {
                spawn.devices.push(PathBuf::from(UDMABUF_DEVICE));
            }
            // as arguments, not the probe's environment: it allocates its import buffer before setting them, as the allocator (without them) does
            for (k, v) in env {
                let mut kv = k;
                kv.push("=");
                kv.push(v);
                spawn.args.push("--render-env".into());
                spawn.args.push(kv);
            }
            spawn.mounts.extend(desktop_mounts(a.ui.is_some())?);
            let mut p = broker
                .spawn(spawn)
                .with_context(|| format!("starting {}", probe.display()))?;
            let status = p.child.wait()?;
            let text = std::fs::read_to_string(r.log(name))?;
            Ok(atl_gralloc::node::parse_renderer_line(&text)
                .filter(|_| status.success())
                .map(|rend| (rend, node::parse_import_lines(&text)))
                .ok_or_else(|| format!("probe exited {status}: {}", text.trim())))
        };
        let candidates = gpu::render_paths();
        // probed even without candidates: its GL_VERSION is what the apps get on the baseline (ro.opengles.version)
        let baseline = probe_renderer("gpu-render-baseline", app_devices.clone(), vec![])?;
        let chosen = if candidates.is_empty() {
            Err("no kernel render path offered".to_owned())
        } else {
            let mut chosen = Err(format!("baseline {baseline:?}"));
            for path in candidates {
                let mut devices = app_devices.clone();
                if !a.break_render_path {
                    devices.extend(path.nodes.iter().map(PathBuf::from));
                }
                let env: Vec<(OsString, OsString)> = path
                    .env
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect();
                let name = format!("gpu-render-{}", path.module);
                match (probe_renderer(&name, devices, env.clone())?, &baseline) {
                    (Ok(rend), Ok(base)) if rend.0.renderer != base.0.renderer => {
                        chosen = Ok((path, rend, env));
                        break;
                    }
                    (Ok(rend), _) => {
                        chosen = Err(format!(
                            "{}: renders on the baseline's {}",
                            path.module, rend.0.renderer
                        ))
                    }
                    (Err(e), _) => chosen = Err(format!("{}: {e}", path.module)),
                }
            }
            chosen
        };
        // what the GL of the path that runs reports; None when no probe answered
        let ran = match chosen {
            Ok((path, (rend, imp), env)) => {
                log(format_args!(
                    "gpu-render: path {} (renderer {}, {})",
                    path.module, rend.renderer, rend.version
                ));
                app_devices.extend(path.nodes.iter().map(PathBuf::from));
                app_env = env;
                imports = imp;
                Some(rend)
            }
            Err(why) => {
                log(format_args!("gpu-render: path baseline ({why})"));
                baseline.ok().map(|(rend, imp)| {
                    imports = imp;
                    rend
                })
            }
        };
        // the extension pack (a device with it declares the feature, CDD 7.1.4.1, as its vendor permission file does) and the GLES version of the path that runs (the vendor build.prop's, on Android); unset when no probe answered or the string is not GLES's; both via device_gl
        let advertised = ran.as_ref().map(|r| (r, device_gl(&r.version, r.aep)));
        match advertised {
            Some((r, (aep, gles))) => {
                if aep {
                    host_features.push(FEATURE_OPENGLES_AEP);
                }
                match gles {
                    Some(prop) => {
                        log(format_args!(
                            "gles: {}={} ({}) renderer {:?} node {n}",
                            prop.0, prop.1, r.version, r.renderer
                        ));
                        defaults.push(prop);
                    }
                    None => log(format_args!(
                        "gles: unset (GL_VERSION {:?} not GLES)",
                        r.version
                    )),
                }
            }
            None => log(format_args!("gles: unset (no renderer probed)")),
        }
        // the apps draw on a CPU rasterizer while the host has a real GPU render node: the run is slow for a reason the node choice can fix (a trial that landed on a node with no EGL device); `error:` lines are what the log tools count
        if let Some(r) = &ran
            && node::is_software_renderer(&r.renderer)
            && let Some(gpu) =
                node::real_render_node(Path::new("/dev/dri"), Path::new(node::SYS_DRM))
        {
            log(format_args!(
                "error: gles: the apps render on software renderer {:?} (node {n}) while {} is a real GPU render node",
                r.renderer,
                gpu.display()
            ));
        }
    }
    Ok((app_env, imports))
}

/// What the start's probes and the zygote boot give the rest of [`run`].
struct Booted {
    sm: Process,
    sm_log: std::thread::JoinHandle<()>,
    daemons: Vec<(&'static str, Process)>,
    zygote: Zygote,
    zygote_ended: std::os::fd::OwnedFd,
    gralloc: Option<Process>,
    cpuinfo: BTreeMap<String, PathBuf>,
    view: Vec<Mount>,
    app_devices: Vec<PathBuf>,
    app_env: Vec<(OsString, OsString)>,
    wayland: Option<Wayland>,
    pipewire: Option<PipeWire>,
    hw: atl_services_types::hw_timeouts::HwTimeouts,
    desktop_input: compositor_registry::DesktopInput,
    system_area: PathBuf,
    data_packages: Vec<String>,
}

/// Starts gralloc on node `n` with allocator tier `want` (node::choose_allocator_tier); the udmabuf device is bound only for a udmabuf tier. On the main thread only: the sandbox dies with the thread that started it (atl-specialize pdeathsig), and gralloc lives as long as the run.
fn start_gralloc(
    broker: &Broker,
    system_spawn: &SystemSpawn<'_>,
    program: &Path,
    n: &str,
    modifiers: &[(u32, Vec<u64>)],
    want: AllocatorTier,
) -> Result<Process> {
    let mut spawn = system_spawn(
        "gralloc",
        program,
        vec![
            "--drm-node".into(),
            n.into(),
            "--allocator-tier".into(),
            want.name().into(),
        ],
        false,
        None,
    )?;
    spawn.context = atl_sepolicy::domains::GRAPHICS_ALLOCATOR.to_owned();
    for (fourcc, mods) in modifiers {
        let arg = node::modifier_arg(*fourcc, mods);
        // own prefix: `gpu:` is the one node line the run-apk gate reads
        log(format_args!("gpu-modifiers: {arg} (probe)"));
        // which modifier tier GPU-only buffers of this fourcc take: explicit, implicit (node::with_implicit) or none (refused)
        log(format_args!(
            "modifier tier {} {}",
            node::fourcc_name(*fourcc),
            node::modifier_tier_name(mods)
        ));
        spawn.args.push("--modifiers".into());
        spawn.args.push(arg.into());
    }
    spawn.devices = gpu::device_class(Path::new(n)).context("gralloc's device nodes")?;
    if want != AllocatorTier::Gbm {
        spawn.devices.push(PathBuf::from(UDMABUF_DEVICE));
    }
    broker
        .spawn(spawn)
        .context("starting atl-gralloc-allocator")
}

/// The host's WebView capability: the web engine module loads in a process with the apps' library path (PROBE_WEB_ENGINE). Logs why not.
fn probe_web_engine(r: &Root, broker: &Broker, system_spawn: &SystemSpawn<'_>) -> Result<bool> {
    let name = "webview-probe";
    let exe = std::env::current_exe().context("atld's own path")?;
    let spawn = system_spawn(name, &exe, vec![PROBE_WEB_ENGINE.into()], false, None)?;
    let mut p = broker
        .spawn(spawn)
        .with_context(|| format!("starting {name}"))?;
    let status = p.child.wait()?;
    if !status.success() {
        let text = std::fs::read_to_string(r.log(name))?;
        log(format_args!(
            "webview: no engine ({status}: {})",
            text.trim()
        ));
    }
    Ok(status.success())
}

fn run(a: &Args) -> Result<ExitCode> {
    let started_ms = wall_ms();
    // a usage error: before anything is made or locked
    let accelerometer = accelerometer_source(a);
    let tilt = tilt_config(a, accelerometer)?;
    // first, before any thread or child: they share the subtree the app processes' cgroup leaves go in (atl_broker AppGroup)
    match atl_platform_host::cgroup_scope::ensure_delegated()
        .context("a delegated cgroup for the app processes' leaves")?
    {
        atl_platform_host::cgroup_scope::Delegation::Inherited(unit) => {
            log(format_args!("cgroup: delegated unit {unit}"));
        }
        atl_platform_host::cgroup_scope::Delegation::Scope(scope) => {
            log(format_args!("cgroup: moved into delegated scope {scope}"));
        }
    }
    let cgroups = atl_platform_host::cgroup_scope::enable_cpu()
        .context("reading the app processes' cgroup")?;
    match &cgroups.cpu {
        Ok(()) => log(format_args!(
            "cgroup: cpu weights on: an app process in the background weighs a ninth of one in front"
        )),
        Err(why) => log(format_args!("cgroup: cpu weights off: {why}")),
    }
    match &cgroups.background_cores {
        Ok(cores) => log(format_args!("cgroup: background cores on: {cores}")),
        Err(why) => log(format_args!("cgroup: background cores off: {why}")),
    }
    let root = std::path::absolute(&a.root)?;
    let data_root = atl_data_root::resolve(a.data_root.as_deref())?;
    ensure!(
        !data_root.starts_with(&root),
        "--data-root {}: inside --root {}, which is removed at start",
        data_root.display(),
        root.display()
    );
    log(format_args!("data root {}", data_root.display()));
    // one atld per data root, for this run's life (shared-atld T3): before anything in the root is read or moved
    let _data_root_lock = atl_data_root::lock(&data_root)?;
    // before anything installs or creates package dirs: the old tree's package dirs move into apps/<package>/
    let migration = atl_data_root::migrate(&data_root)?;
    let _checkin_dir = atl_data_root::prepare_checkin(&data_root)?;
    for (package, items) in &migration.moved {
        log(format_args!(
            "migrate {package}: {items:?} -> apps/{package}"
        ));
    }
    for (package, items) in &migration.refused {
        log(format_args!(
            "migrate {package}: refused, {items:?} in both device/ and apps/{package} (not merged; the package will not start)"
        ));
    }
    if !migration.moved.is_empty() || !migration.refused.is_empty() {
        log(format_args!(
            "migrate: {} packages moved, {} refused",
            migration.moved.len(),
            migration.refused.len()
        ));
    }
    let unmigrated: BTreeSet<String> = migration.refused.into_iter().map(|(p, _)| p).collect();
    if a.root.exists() {
        std::fs::remove_dir_all(&a.root)?;
    }
    let cache_root = atl_data_root::cache_root(&data_root);
    let r = Root {
        root,
        data_root,
        cache_root,
    };
    // the per-user partition sources (`<data root>/partitions/{product,system_ext}`) join the `--file` rows: every reader takes this one list, and their dir is bound read-only once
    let mut placed = a.files.clone();
    placed.extend(atl_data_root::partitions(&r.data_root)?);
    let partitions_dir = Some(atl_data_root::partitions_dir(&r.data_root)).filter(|d| d.is_dir());
    std::fs::create_dir_all(r.root.join("log"))?;
    // bound before any child exists, served after the last one is ready: whatever line a caller waits on, a connect then succeeds. Binding after `wait_ready` raced callers that acted on the services' or an app's lines
    let control_path = r.root.join(CONTROL_SOCKET);
    let listener = UnixListener::bind(&control_path)
        .with_context(|| format!("binding {}", control_path.display()))?;
    // a staging dir a killed run left is no install's: the device data outlives the run, so they go before any service starts
    let stale = remove_stale_stages(&r.data().join("app"))?;
    log(format_args!(
        "install stages from a killed run: {stale} removed"
    ));
    let tier = LinearTier::probe();
    log(format_args!("linear allocator tier {}", tier.name()));
    // the host's own vendor props, applied over the bundled ones in property_area; a refused line is logged, the rest stands
    let host_vendor = host_props::read(Path::new(host_props::HOST_VENDOR_PROP));
    for m in &host_vendor.refused {
        log(format_args!("{}: {m}", host_props::HOST_VENDOR_PROP));
    }
    let mut defaults = property_area(a, &r, &placed, tier, &host_vendor.props)?;
    // the installer's property area as written: the probes below add to the run's area only
    let installer_props: Vec<String> = defaults.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let fingerprint = atl_services_types::partitions_fingerprint::partitions_fingerprint(|key| {
        Ok::<_, std::convert::Infallible>(
            defaults
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone()),
        )
    })?;
    let boot = system_layout(a, &r, &placed)?;
    vintf_layout(a, &r)?;
    let run_boot = a
        .run_boot_jars
        .iter()
        .map(|jar| link_into_framework(&r, jar))
        .collect::<Result<Vec<_>>>()?;
    std::fs::create_dir_all(r.data().join("dalvik-cache"))?;
    // the install sessions: their files stay where xtask put them until staged; the installer's frames go to install/ for the services
    let install_dir = r.root.join("install");
    std::fs::create_dir_all(&install_dir)?;
    let mut sessions = Vec::new();
    let mut session_args: Vec<OsString> = Vec::new();
    for (i, file) in a.packages.iter().enumerate() {
        let text =
            std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let source: PackageSource =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
        let names = source
            .files
            .iter()
            .map(PackageFile::session_name)
            .collect::<Result<BTreeSet<_>>>()?;
        ensure!(
            !source.files.is_empty() && names.len() == source.files.len(),
            "{}: no files, or two with one file name (a session holds each name once)",
            file.display()
        );
        session_args.extend(["--session".into(), i.to_string().into()]);
        sessions.push(source.files);
    }
    let sandbox = pin_helper(&r.helpers(), &a.sandbox)?;
    let (broker, mut binderd) = Broker::start(
        &a.binderd,
        &sandbox,
        &r.stage(),
        std::fs::File::create(r.log("binderd"))?,
        a.landlock,
    )?;
    let broker = if a.no_app_seccomp {
        broker.without_app_seccomp()
    } else {
        broker
    };
    let broker = if a.loose_web_process {
        broker.with_loose_web_processes()
    } else {
        broker
    };
    let broker = match &a.flatpak_spawn {
        Some(shim) => {
            // the web process's share-sound socket, found as libpulse finds its server (PULSE_SERVER, then the runtime dir's pulse/native)
            let pulse = atl_platform_host::app_access::pulse_socket();
            let from = atl_platform_host::app_access::pulse_socket_source();
            match &pulse {
                Some(p) => log(format_args!(
                    "web process sound: pulse socket {} (from {from})",
                    p.display()
                )),
                None => log(format_args!(
                    "web process sound: no pulse socket (from {from}; share-sound grants nothing)"
                )),
            }
            // pinned as the launcher is: a replaced host file would leave a moment with no file (a failed bind) or a version beside a running atld it was not built with
            broker.with_webspawn(atl_broker::WebSpawnHost {
                shim: pin_helper(&r.helpers(), shim)?,
                pulse,
            })
        }
        None => broker,
    };
    let lib = (OsString::from("LD_LIBRARY_PATH"), a.lib_path.clone());
    // what the runtime's environment and partitions name, read-only at the same paths in every process: the LD_LIBRARY_PATH dirs and the ART root, and the host files
    // /system and /vendor link to (boot jars, framework-res, shared libraries, --file sources)
    let mut shared_ro: Vec<Mount> = atl_broker::library_path_mounts(&a.lib_path)?;
    shared_ro.extend(atl_broker::tree_mounts(&a.art_root)?);
    let art_and_libraries: Vec<PathBuf> = shared_ro.iter().map(|m| m.host.clone()).collect();
    // by host path, read-only: the system dir's keyboard maps (--keychars, under it)
    let system_dir = r.system();
    let linked: Vec<&Path> = std::iter::once(a.framework_res.as_path())
        .chain(std::iter::once(system_dir.as_path()))
        .chain(a.boot_jars.iter().map(PathBuf::as_path))
        .chain(a.run_boot_jars.iter().map(PathBuf::as_path))
        .chain(a.files.iter().map(|(host, _)| host.as_path()))
        .chain(partitions_dir.as_deref())
        .collect();
    shared_ro.extend(linked.into_iter().map(ro_at_own_path));
    let system_spawn = |name: &str,
                        program: &Path,
                        args: Vec<OsString>,
                        cm: bool,
                        stdin: Option<std::os::fd::OwnedFd>|
     -> Result<Spawn> {
        let (stdout, stderr) = to_log(std::fs::File::create(r.log(name))?)?;
        Ok(Spawn {
            uid: AID_SYSTEM,
            context_manager: cm,
            code_view: None,
            binder_pids: BinderPids::Host,
            // system_server's: atl-system-services and the probes doing system_server's work (ABI choice, WebView provider); a HAL or daemon sets its own domain, as it sets its uid
            context: atl_sepolicy::domains::SYSTEM_SERVER.to_owned(),
            // the VINTF manifests and every partition's service_contexts (libselinux android.c: /system, /system_ext, /product, /vendor) are servicemanager's alone to read; the others
            // reach HALs and services through it
            mounts: shared_ro
                .iter()
                .cloned()
                .chain(if cm {
                    [(SYSTEM, r.system()), (VENDOR, r.vendor())]
                        .into_iter()
                        .chain(r.package_partitions().map(|(host, at)| (at, host)))
                        .map(|(at, host)| Mount {
                            host,
                            at: PathBuf::from(at),
                            writable: false,
                        })
                        .collect::<Vec<Mount>>()
                } else {
                    vec![]
                })
                .collect(),
            links: vec![],
            devices: vec![],
            property_area: Some(r.properties()),
            rights: None,
            app_id: None,
            program: program.to_owned(),
            args,
            env: vec![lib.clone()],
            cwd: None,
            stdin,
            stdout,
            stderr,
        })
    };
    let (control_ours, control_theirs) = socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let (done_tx, done_rx): (Sender<End>, Receiver<End>) = channel();
    // SIGINT (a terminal's Ctrl-C) and SIGTERM (a supervisor, `timeout`) end the run as `stop` does, so the system processes still stop in order and write their totals
    {
        let mut signals = Signals::new([SIGINT, SIGTERM]).context("SIGINT/SIGTERM handler")?;
        let done = done_tx.clone();
        std::thread::Builder::new()
            .name("run-signals".into())
            .spawn(move || {
                if let Some(sig) = signals.forever().next() {
                    let _ = done.send(End::Signal(sig));
                }
            })?;
    }
    // the monitor the services start on; they apply the declaration themselves (DisplayModel::of) and own the display from then on, so app processes ask them for it (registry GET_DISPLAY)
    let monitors =
        host_monitors(&atl_platform_host::PlatformMonitors).context("monitors thread")?;
    let desktop_monitors = monitors.get();
    let monitor = a
        .monitor
        .unwrap_or_else(|| start_monitor(&desktop_monitors));
    // its density, as a device's vendor build.prop states its panel's (DisplayMetrics DENSITY_DEVICE); into the services' and the apps' areas below. A declaration keeps the monitor's dpi (DisplayModel::of)
    defaults.push(atl_property_service::lcd_density(monitor.dpi));
    // the desktop's UI language (LC_MESSAGES, atl_platform_host::ui_locale): the apps' persist.sys.locale and the services' --locale; none: AOSP's en-US
    let locale = atl_platform_host::ui_locale();
    log(format_args!(
        "locale: {}",
        locale.as_deref().unwrap_or("none, en-US")
    ));
    if let Some(tag) = &locale {
        defaults.push(atl_property_service::persist_locale(tag));
    }
    // the desktop's time zone (TZ, else /etc/localtime: atl_platform_host::time_zone): the apps' persist.sys.timezone; none: AOSP's GMT
    let zone = atl_platform_host::time_zone();
    log(format_args!(
        "timezone: {}",
        zone.as_deref().unwrap_or("none, GMT")
    ));
    if let Some(id) = &zone {
        defaults.push(atl_property_service::persist_timezone(id));
    }
    // the host's name for itself (PRETTY_HOSTNAME, else the static hostname: atl_platform_host::device_name): persist.sys.device_name, the default of Settings.Global device_name when the provider first creates a data root's settings; none: AOSP's Build.MODEL ("ATL")
    let device_name = atl_platform_host::device_name();
    log(format_args!(
        "device name: {}",
        device_name.as_deref().unwrap_or("none, Build.MODEL")
    ));
    if let Some(name) = &device_name {
        defaults.push(atl_property_service::persist_device_name(name));
    }
    // the start probes that do not wait for each other run beside each other; the zygote starts once its inputs are joined, gralloc and the web engine probe beside its boot
    let system_spawn: &SystemSpawn<'_> = &system_spawn;
    let booted = std::thread::scope(|scope| -> Result<_> {
        let (r, broker, placed) = (&r, &broker, &placed);
        let fonts = scope.spawn(move || font_layout(a, r));
        let ads =
            match a.block_ads {
                atl::BlockAds::Off => None,
                atl::BlockAds::On => Some(scope.spawn(move || {
                    ad_block::AdBlock::start(r.root.join("block-ads"), &r.cache_root)
                })),
            };
        let mut sm_spawn = system_spawn("servicemanager", &a.servicemanager, vec![], true, None)?;
        sm_spawn.context = atl_sepolicy::domains::SERVICEMANAGER.to_owned();
        let sm_log = kernel_log_to_log(&mut sm_spawn, &r.log("servicemanager"))?;
        // the first registration with binderd: a binderd that ended at its own start (a refused Landlock layer, a failed setup step, a seccomp kill) shows here, and its end names the cause
        let sm = broker
            .spawn(sm_spawn)
            .map_err(|e| startup_error(e, &mut binderd, Duration::from_millis(a.stop_grace_ms)))
            .context("starting servicemanager")?;
        log(format_args!("servicemanager: host pid {}", sm.host_pid));
        // the daemons servicemanager's clients reach, in init's order: the HALs (hal / early_hal classes), then keystore2 (class main); each logs through its own logdw socket
        let mut daemons = Vec::new();
        let sockets = r.root.join("logdw");
        std::fs::create_dir_all(&sockets)?;
        let limits = log_limits(a);
        // the health HAL (its .rc: `user system`), the battery services' source: the host's power-supply sysfs read-only, nothing else of /sys (atl_broker::power_supply_sysfs)
        if let Some(health) = &a.health {
            let mut hal = system_spawn("health", health, vec![], false, None)?;
            hal.context = atl_sepolicy::domains::HEALTH.to_owned();
            logdw_to_log(
                &mut hal.mounts,
                &sockets.join("health"),
                "health",
                &r.log("health"),
                limits,
            )?;
            let (mounts, links) =
                atl_broker::power_supply_sysfs().context("the host's power-supply sysfs")?;
            hal.mounts.extend(mounts);
            hal.links.extend(links);
            daemons.push((
                "health",
                broker.spawn(hal).context("starting the health HAL")?,
            ));
        }
        // the KeyMint HAL, then keystore2 on it (init's order: early_hal before keystore2's class main); keystore2 alone holds its database dir
        if let (Some(keystore2), Some(keymint)) = (&a.keystore2, &a.keymint) {
            let mut hal = system_spawn("keymint", keymint, vec![], false, None)?;
            hal.uid = AID_NOBODY;
            hal.context = atl_sepolicy::domains::KEYMINT.to_owned();
            logdw_to_log(
                &mut hal.mounts,
                &sockets.join("keymint"),
                "keymint",
                &r.log("keymint"),
                limits,
            )?;
            daemons.push((
                "keymint",
                broker.spawn(hal).context("starting the KeyMint HAL")?,
            ));
            let db = atl_android_paths::keystore_db_host(&r.data_root);
            std::fs::create_dir_all(&db)?;
            std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o700))?;
            let mut ks = system_spawn(
                "keystore2",
                keystore2,
                vec![KEYSTORE_DB.into()],
                false,
                None,
            )?;
            ks.uid = AID_KEYSTORE;
            ks.context = atl_sepolicy::domains::KEYSTORE.to_owned();
            logdw_to_log(
                &mut ks.mounts,
                &sockets.join("keystore2"),
                "keystore2",
                &r.log("keystore2"),
                limits,
            )?;
            ks.mounts.push(Mount {
                host: db,
                at: KEYSTORE_DB.into(),
                writable: true,
            });
            // the caller checks read the service access table (patches/aosp/system/security 0001, cfg atl_no_selinux): the compiled policy's keystore2 rows
            ks.mounts.push(Mount {
                host: placed_file(&a.files, atl_android_paths::SERVICE_ACCESS)?.to_owned(),
                at: atl_android_paths::SERVICE_ACCESS.into(),
                writable: false,
            });
            daemons.push(("keystore2", broker.spawn(ks).context("starting keystore2")?));
        }
        for (name, p) in &daemons {
            log(format_args!("{name}: host pid {}", p.host_pid));
        }
        // the guest cpuinfo before any app can start: the probe under the installed engine, with /system as apps see it
        let cpuinfo = scope.spawn(move || probe_cpuinfo(a, r, broker, system_spawn, placed));
        // the run's GPU node before gralloc and the zygote: the display's node, else gralloc's trial run in the probe
        let (planned, display_renderer) = probe_gpu_node(a, r, broker, system_spawn)?;
        let gpu: Option<(String, NodeSource)> =
            planned.as_ref().map(|(n, source, ..)| (n.clone(), *source));
        let vk_icds = {
            let gpu = gpu.clone();
            scope.spawn(move || probe_vk_icds(a, r, broker, system_spawn, gpu))
        };
        // the run's GPU's device class (gpu::device_class), as AOSP grants an app gpu_device per device (system/sepolicy private/app.te:393): the host EGL driver renders into, and imports, the gralloc dmabufs through them;
        // without them it falls back to the software device, which cannot import a window's buffers. No gralloc: no chosen GPU, every GPU's class.
        // + the DMABUF system heap on the heap tier only (narrowest grant): Codec2 allocates linear blocks from it in the app process
        let mut app_devices = match &planned {
            Some((n, ..)) => gpu::device_class(Path::new(n)),
            None => gpu::all_device_classes(),
        }
        .context("the apps' device nodes")?;
        if tier == LinearTier::DmaBufHeap {
            app_devices.push(PathBuf::from(atl_property_service::DMA_HEAP_SYSTEM));
        }
        // the render path: baseline (Mesa's default on the run's GPU) unless a kernel-offered candidate initialises and renders on something else (gpu::RENDER_PATHS); one `gpu-render: path` line records which ran
        // the system features this host gives the apps (HOST_FEATURES_FILE): what the probes find and the desktop adaptations make true
        let mut host_features: Vec<(&str, i32)> = Vec::new();
        if a.ui.is_some() && a.mouse_touch {
            // the left button is one finger on SOURCE_TOUCHSCREEN: a single-touch screen, as AOSP's android.hardware.touchscreen.xml declares it (no multitouch: one pointer)
            host_features.extend(FEATURES_TOUCHSCREEN);
        }
        if a.network_as_wifi {
            host_features.push(FEATURE_WIFI);
        }
        host_features.extend(accelerometer_feature(accelerometer));
        // gralloc's udmabuf device: bound into the import probe when it opens, into gralloc only when its tier uses it
        let udmabuf = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(UDMABUF_DEVICE)
            .map(drop)
            .map_err(|e| format!("{UDMABUF_DEVICE}: {e}"));
        let (mut app_env, imports) = probe_render_path(
            a,
            r,
            broker,
            system_spawn,
            planned.as_ref(),
            &udmabuf,
            &mut app_devices,
            &mut host_features,
            &mut defaults,
        )?;
        let vk_icds = joined(vk_icds)?;
        // the apps' VK_DRIVER_FILES (after the render path: its env replaces app_env, its nodes join the grant the loader check runs in): the set's manifests, or for none an empty dir every app sees
        // (the loader spec's folder form: no reliance on an empty value's meaning); the loader check in the apps' grant and environment before any app
        let mut vk_mounts = Vec::new();
        if let Some((probe, icds)) = &vk_icds {
            let text = std::fs::read_to_string(r.log("vk-icds"))?;
            for line in text.lines().filter(|l| l.starts_with("vk-icd: ")) {
                log(format_args!("gpu-vulkan: {line}"));
            }
            let value: OsString = if icds.manifests.is_empty() {
                let empty = r.root.join("vk-no-icd");
                std::fs::create_dir_all(&empty)?;
                ensure!(
                    std::fs::read_dir(&empty)?.next().is_none(),
                    "{} is not empty",
                    empty.display()
                );
                vk_mounts.push(ro_at_own_path(&empty));
                empty.into()
            } else {
                icds.manifests.join(":").into()
            };
            let mut spawn = system_spawn(
                "vk-loader",
                probe,
                vec![
                    "--loader-check".into(),
                    "--expect-devices".into(),
                    icds.devices.to_string().into(),
                ],
                false,
                None,
            )?;
            spawn.context = atl_sepolicy::domains::GRAPHICS_ALLOCATOR.to_owned();
            spawn.devices = app_devices.clone();
            spawn.mounts.extend(vk_mounts.iter().cloned());
            spawn.env.extend(app_env.iter().cloned());
            if !a.break_vk_driver_files {
                spawn
                    .env
                    .push((node::VK_DRIVER_FILES.into(), value.clone()));
            }
            let mut p = broker
                .spawn(spawn)
                .with_context(|| format!("starting {}", probe.display()))?;
            let status = p.child.wait()?;
            let text = std::fs::read_to_string(r.log("vk-loader"))?;
            let verdict = text
                .lines()
                .rev()
                .find_map(|l| l.strip_prefix(node::VK_LOADER_LINE))
                .map(str::trim);
            let names: Vec<String> = icds
                .manifests
                .iter()
                .map(|m| {
                    Path::new(m)
                        .file_name()
                        .map_or_else(|| m.clone(), |f| f.to_string_lossy().into_owned())
                })
                .collect();
            match verdict {
                Some(v) if status.success() => log(format_args!(
                    "gpu-vulkan: icds [{}] tier {}; loader {v}",
                    names.join(", "),
                    icds.tier
                )),
                _ => bail!(
                    "gpu-vulkan: icds [{}] tier {}: the Vulkan loader check failed ({status}), apps would load drivers outside the run's set:\n{}",
                    names.join(", "),
                    icds.tier,
                    text.trim()
                ),
            }
            app_env.push((node::VK_DRIVER_FILES.into(), value));
        }
        // gralloc and the web engine probe run while the zygote boots; both are waited for before the services start
        let gralloc = match (&a.gralloc, planned) {
            (Some(program), Some((n, _, modifiers, renderer))) => {
                let (want, why) = node::choose_allocator_tier(imports.as_ref(), udmabuf);
                let process = start_gralloc(broker, system_spawn, program, &n, &modifiers, want)?;
                Some((process, n, renderer, want, why))
            }
            _ => None,
        };
        let webview = scope.spawn(move || probe_web_engine(r, broker, system_spawn));
        // the desktop input adaptations (`--mouse-touch`, `--tilt-keys`): the apps' `ro.atl.desktop-input`, the services' `--desktop-input`
        let desktop_input = compositor_registry::DesktopInput {
            mouse_touch: a.mouse_touch,
            esc_back: a.esc_back,
            tilt,
        };
        // the run's area, one for every process started from here (AOSP: one property service): the defaults with what the probes above added (ActivityTaskManagerService reads ro.opengles.version),
        // and the run's settings the app processes read: the input script (`--headless-pointer`), the UI mode, the desktop input, the GPU node and how it was chosen. The display is not here: the
        // compositor asks the services (registry GET_DISPLAY), which own it. The processes started before the probes keep the first area.
        defaults.extend(
            a.headless_pointer
                .iter()
                .map(|s| (compositor_registry::POINTER_PROPERTY.to_owned(), s.clone()))
                .chain(
                    a.ui.iter()
                        .map(|m| (compositor_registry::UI_PROPERTY.to_owned(), m.clone())),
                )
                .chain([(
                    compositor_registry::DESKTOP_INPUT_PROPERTY.to_owned(),
                    desktop_input.to_arg(),
                )])
                .chain([(
                    compositor_registry::OVERLAY_PROPERTY.to_owned(),
                    a.debug_overlay.to_string(),
                )])
                .chain(gpu.iter().flat_map(|(n, source): &(String, NodeSource)| {
                    [
                        (node::RENDER_NODE_PROPERTY.to_owned(), n.clone()),
                        (
                            node::NODE_SOURCE_PROPERTY.to_owned(),
                            source.name().to_owned(),
                        ),
                    ]
                })),
        );
        let system_area = r.run_properties();
        std::fs::write(&system_area, atl_property_service::area(&defaults)?)?;
        // AOSP's ro.hw_timeout_multiplier (Build.java:1744): the services scale their timers by it; the host file's value, when set, is the one in `defaults`
        let (hw, source) = host_props::hw_multiplier(&defaults, &host_vendor.props);
        log(format_args!("hw timeouts: x{} {source}", hw.to_arg()));
        if a.ui.is_some() {
            let shown = display_renderer.as_deref().unwrap_or("not probed");
            match gsk_tier(display_renderer.as_deref(), &a.app_env) {
                GskTier::Explicit => {
                    log(format_args!("gtk-renderer: {GSK_RENDERER} from --app-env"))
                }
                GskTier::Cairo => {
                    app_env.push((GSK_RENDERER.into(), "cairo".into()));
                    log(format_args!(
                        "gtk-renderer: cairo (display renderer {shown} is a CPU rasterizer)"
                    ));
                }
                GskTier::Default => log(format_args!(
                    "gtk-renderer: GTK's choice (display renderer {shown})"
                )),
            }
        }
        app_env.push(app_cache_home_env());
        app_env.extend(a.app_env.iter().cloned());
        log(format_args!("apps' devices {app_devices:?}"));
        let fonts = joined(fonts)?;
        let desktop_ro = if a.ui.is_some() {
            font_mounts()?
        } else {
            vec![]
        };
        let wayland = a.ui.is_some().then(Wayland::probe).transpose()?;
        let pipewire = PipeWire::probe();
        let mut view = app_view(r, &fonts, &shared_ro, &desktop_ro);
        // the empty VK_DRIVER_FILES dir of a run whose GPU has no Vulkan driver
        view.extend(vk_mounts);
        match ads {
            None => log(format_args!("block-ads: off")),
            Some(ads) => {
                if let Some(b) = joined(ads)? {
                    view.extend(b.mounts());
                }
            }
        }
        // the host sources of the per-app binds, at their own paths in the zygote's view: the packages' dirs and cache dirs (writable), /data/system, the guest cpuinfo files, the sockets an app sees at the desktop's socket paths
        let packages_dir = r.data_root.join("apps");
        // read before the services start: their sessions add packages only after the boot scan
        let data_packages = installed_code::data_packages(&r.data_root);
        code_view::rebuild(&r.data_root, &data_packages)?;
        let data_system = r.data().join("system");
        let caches_dir = r.cache_root.join("apps");
        for d in [&packages_dir, &caches_dir, &data_system] {
            std::fs::create_dir_all(d)?;
        }
        let mut sources: Vec<Mount> = [packages_dir, caches_dir, data_system]
            .into_iter()
            .map(|d| Mount {
                host: d.clone(),
                at: d,
                writable: true,
            })
            .collect();
        sources.push(ro_at_own_path(&code_view::shown(&r.data_root)));
        let cpuinfo = joined(cpuinfo)?;
        sources.extend(cpuinfo.values().map(|f| ro_at_own_path(f)));
        if let Some(w) = &wayland {
            sources.push(ro_at_own_path(&w.socket));
            sources.extend(w.contexts.as_ref().map(|c| ro_at_own_path(c.dir())));
        }
        if let Some(p) = &pipewire {
            sources.push(ro_at_own_path(&p.socket));
            sources.extend(p.manager.as_ref().map(|m| ro_at_own_path(m.dir())));
        }
        let zygote = start_zygote(
            r,
            broker,
            &a.launcher,
            ZygoteSetup {
                app_view: &view,
                boot: &boot,
                abis: &a.abis,
                devices: &app_devices,
                sources,
                // --app-env too: app processes are zygote forks, and a variable the loader reads at process start (LD_DEBUG, LD_PRELOAD) reaches them only through the zygote's own start
                env: art_env(&a.art_root, &lib, &a.log_tags)
                    .into_iter()
                    .chain(a.app_env.iter().cloned())
                    .collect(),
                save_profiles: !a.break_profile_option,
            },
        )?;
        let zygote_ended = rustix::process::pidfd_open(
            rustix::process::Pid::from_raw(zygote.process.host_pid).context("the zygote's pid")?,
            rustix::process::PidfdFlags::empty(),
        )?;
        let gralloc = match gralloc {
            Some((mut p, n, renderer, want, why)) => {
                wait_ready(
                    &mut p.child,
                    &r.log("gralloc"),
                    GRALLOC_READY_LINE,
                    "atl-gralloc-allocator",
                    READY,
                )?;
                let text = std::fs::read_to_string(r.log("gralloc"))?;
                let allocated =
                    gralloc_node(&text).context("gralloc's ready line names no node")?;
                // the tier gralloc runs (a udmabuf request that does not allocate falls back to gbm and says why)
                let (ran, fallback) = node::parse_tier_line(&text)
                    .context("gralloc printed no allocator tier line")?;
                let why = if ran == want {
                    why
                } else {
                    format!("{why}; {fallback}")
                };
                log(format_args!("{}", node::tier_line(ran, &why)));
                log(format_args!("gralloc ready"));
                ensure!(
                    allocated == n,
                    "gralloc allocates on {allocated}, the probe chose {n}"
                );
                match gpu.map(|(_, source)| source) {
                    Some(NodeSource::Display) => {
                        log(format_args!("gpu: node {n} (display, renderer {renderer})"));
                    }
                    Some(NodeSource::Trial) => log(format_args!(
                        "gpu: display reports no node ({renderer}); allocator node {n} by trial"
                    )),
                    None => {}
                }
                Some(p)
            }
            None => None,
        };
        // --break-no-join-webview: the features are written without the probe's result
        if !a.break_no_join_webview && joined(webview)? {
            host_features.push(FEATURE_WEBVIEW);
        }
        host_features_layout(r, &host_features)?;
        Ok(Booted {
            sm,
            sm_log,
            daemons,
            zygote,
            zygote_ended,
            gralloc,
            cpuinfo,
            view,
            app_devices,
            app_env,
            wayland,
            pipewire,
            hw,
            desktop_input,
            system_area,
            data_packages,
        })
    })?;
    let Booted {
        mut sm,
        sm_log,
        mut daemons,
        zygote,
        zygote_ended,
        mut gralloc,
        cpuinfo,
        view,
        app_devices,
        app_env,
        wayland,
        pipewire,
        hw,
        desktop_input,
        system_area,
        data_packages,
    } = booted;
    // the desktop's colour scheme, read here (outside every sandbox: the session bus's settings portal) before the services start, so the first configuration is right; the control server below answers its changes
    let (night_arguments, night) = desktop_night(
        a.follow_desktop_theme,
        &atl_platform_host::PlatformColorScheme,
    );
    anyhow::ensure!(
        a.artd.is_file(),
        "--artd {}: no such file",
        a.artd.display()
    );
    let installer_env: Vec<(OsString, OsString)> = art_env(&a.art_root, &lib, &a.log_tags)
        .into_iter()
        .chain([(PROPERTY_AREA_ENV.into(), PROPERTY_AREA.into())])
        .collect();
    let cache = package_cache::PackageCache::open(&r.data_root, &fingerprint);
    // the installer's whole view but the packages: its environment, the property area, its program with the libraries it finds, the ART root, the jars, framework-res and its overlays
    let runtime = {
        let start = Instant::now();
        let runtime = package_cache::runtime_inputs(
            installer_env
                .iter()
                .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
                .chain(installer_props),
            [&a.installer, &a.installer_class_path, &a.framework_res]
                .into_iter()
                .chain(&a.boot_jars)
                .chain(&art_and_libraries)
                .map(|p| (p.clone(), p.clone()))
                // static overlays of `android` (OverlayConfig, read by the first AssetManager): a system scan's view shows them
                .chain(
                    std::iter::once((r.system(), SYSTEM))
                        .chain(r.package_partitions())
                        .map(|(host, at)| (Path::new(at).join("overlay"), host.join("overlay")))
                        .filter(|(_, host)| host.exists()),
                ),
        )
        .inspect_err(|e| log(format_args!("package cache: off: {e:#}")))
        .ok();
        log(format_args!(
            "package cache: runtime read in {} ms",
            start.elapsed().as_millis()
        ));
        runtime
    };
    let processes = Arc::new(Processes::default());
    let meter = usage::Meter::new(
        usage_apps(&processes),
        cgroups.dir.clone(),
        cgroups.host_dir(),
        cgroups.cpu.as_ref().err().cloned(),
    )?;
    let host = Arc::new(Host {
        cgroups,
        seapp: load_seapp(&placed)?,
        app_env,
        cas16: a.cas16,
        relaxed_float: a.relaxed_float,
        gl_name: a.gl_name,
        code_clear: a.code_clear,
        app_devices,
        cpuinfo,
        broker,
        launcher: a.launcher.clone(),
        lib: lib.clone(),
        log_tags: a.log_tags.clone(),
        art_root: a.art_root.clone(),
        boot,
        app_view: view,
        zygote,
        zygote_ended,
        no_audio_service: a.no_audio_service,
        break_cblk: a.break_cblk,
        no_media_player_service: a.no_media_player_service,
        break_mix: a.break_mix,
        break_profile_readonly: a.break_profile_readonly,
        meter,
        processes,
        clock: Mutex::new(IdleClock::new(resolve_idle_exit(a.idle_exit.unwrap_or(
            IdleExitArg::Value(if a.ui.is_some() {
                IdleExit::Now
            } else {
                IdleExit::Never
            }),
        ))?)),
        done: done_tx,
        ending: AtomicBool::new(false),
        night,
        network: host_network(atl_platform_host::PlatformNetwork).context("host-network thread")?,
        monitors,
        am: a.am.clone(),
        screencap: a.screencap.clone(),
        wayland,
        pipewire,
        first_app_ms: OnceLock::new(),
        log_limits: log_limits(a),
        app_logs: Mutex::new(Vec::new()),
        notifications: {
            let n = PlatformNotifications::connect();
            log(format_args!("notification: tier {}", n.tier().label()));
            n
        },
        desktop: {
            let desktop = desktop::Desktop::new(
                a.desktop_home.as_deref(),
                &r.data_root,
                atl::client_beside(&std::env::current_exe().context("atld's own path")?),
            )?;
            // ATL's own two entries need no service: written at every start
            if let Err(e) = desktop.publish_atl() {
                log(format_args!("desktop: ATL's entries: {e:#}"));
            }
            desktop
        },
        desktop_sync: !a.no_desktop_sync,
        idle_dexopt: idle_dexopt::IdleDexopt::new(a.break_idle_dexopt),
        unshown: Mutex::new(BTreeSet::new()),
        unmigrated,
        installd: Installd {
            sessions,
            installer: a.installer.clone(),
            artd: a.artd.clone(),
            boot_jars: a.boot_jars.clone(),
            break_dexopt_context: a.break_dexopt_context,
            dexopt_limit: Duration::from_millis(a.dexopt_limit_ms),
            code_changes: code_swap::CodeChanges::default(),
            options: installer_options(&a.boot_jars, &a.installer_class_path, a.partial_multi_arch),
            // ART's environment with the property area at bionic's default path, where the profile mounts it (as the app profile does)
            env: installer_env,
            mounts: {
                let mut m = tree_mounts(&a.art_root)?;
                m.extend(
                    a.boot_jars
                        .iter()
                        .chain([&a.installer_class_path])
                        .map(|p| ro_at_own_path(p)),
                );
                m
            },
            session_mounts: vec![Mount {
                host: a.framework_res.clone(),
                at: Path::new(SYSTEM_FRAMEWORK).join(FRAMEWORK_RES),
                writable: false,
            }],
            // /system whole (its framework-res link resolves to the host file, bound at its own path), the package partitions, the `--file` sources their links name
            scan_mounts: std::iter::once((r.system(), SYSTEM))
                .chain(r.package_partitions())
                .map(|(host, at)| Mount {
                    host,
                    at: at.into(),
                    writable: false,
                })
                .chain(std::iter::once(ro_at_own_path(&a.framework_res)))
                .chain(a.files.iter().map(|(host, _)| ro_at_own_path(host)))
                .chain(partitions_dir.as_deref().map(ro_at_own_path))
                .collect(),
            data_packages: data_packages.iter().cloned().collect(),
            cache,
            runtime,
            staged: Mutex::new(BTreeMap::new()),
            scanned: Mutex::new(BTreeSet::new()),
            committed: Mutex::new(BTreeMap::new()),
        },
        root: Root {
            root: r.root.clone(),
            data_root: r.data_root.clone(),
            cache_root: r.cache_root.clone(),
        },
    });
    // the control server answers from the moment the services exist: a start request may come with their first breath (--launch)
    // the connection ends with the services (their end closes): the teardown waits for its serving side and lane within the stop grace
    let (control_ended, control_done) = std::sync::mpsc::channel::<()>();
    {
        let host = Arc::downgrade(&host);
        std::thread::Builder::new()
            .name("app-exits".into())
            .spawn(move || serve_app_exits(host))?;
    }
    {
        let host = Arc::clone(&host);
        std::thread::Builder::new()
            .name("process-control".into())
            .spawn(move || {
                serve_control(host, control_ours);
                let _ = control_ended.send(());
            })?;
    }
    let idle_job = {
        let host = Arc::clone(&host);
        std::thread::Builder::new()
            .name("idle-dexopt".into())
            .spawn(move || idle_dexopt::run(host))?
    };
    // the services install the sessions at their start (atl_services::install): the files through the control socket, the rest by argument
    let mut services_args: Vec<OsString> = session_args;
    for abi in &a.abis {
        services_args.extend(["--abi".into(), abi.into()]);
    }
    if let Some(p) = &a.launch {
        services_args.extend(["--launch".into(), p.into()]);
    }
    services_args.extend(["--monitor".into(), monitor.to_arg().into()]);
    for m in &desktop_monitors {
        services_args.extend(["--desktop-monitor".into(), m.into()]);
    }
    if let Some(declared) = a.declare_display {
        services_args.extend(["--declare-display".into(), declared.to_arg().into()]);
    }
    services_args.extend(["--hw-timeout-multiplier".into(), hw.to_arg().into()]);
    if let Some(tag) = &locale {
        services_args.extend(["--locale".into(), tag.into()]);
    }
    services_args.extend(night_arguments);
    if a.no_ime_death_link {
        services_args.push("--no-ime-death-link".into());
    }
    if a.no_new_intent {
        services_args.push("--no-new-intent".into());
    }
    if a.no_activity_result {
        services_args.push("--no-activity-result".into());
    }
    if let Some(process) = &a.hold_attach_launch {
        services_args.extend(["--hold-attach-launch".into(), process.into()]);
    }
    if a.no_intent_sender_start {
        services_args.push("--no-intent-sender-start".into());
    }
    if a.no_back_finish {
        services_args.push("--no-back-finish".into());
    }
    if a.no_close_task {
        services_args.push("--no-close-task".into());
    }
    if a.no_bind_service {
        services_args.push("--no-bind-service".into());
    }
    if a.no_job_runner {
        services_args.push("--no-job-runner".into());
    }
    if a.no_account_add {
        services_args.push("--no-account-add".into());
    }
    if a.invalidate_owner_check {
        services_args.push("--invalidate-owner-check".into());
    }
    services_args.push("--root-back".into());
    services_args.push(a.root_back.clone().into());
    services_args.push("--orientation-reshape".into());
    services_args.push(a.orientation_reshape.clone().into());
    services_args.push("--game-size-compat".into());
    services_args.push(a.game_size_compat.clone().into());
    services_args.extend([
        "--empty-process-grace-ms".into(),
        a.empty_process_grace_ms.to_string().into(),
    ]);
    services_args.extend([
        "--window-close-stops-services".into(),
        a.window_close_stops_services.to_string().into(),
    ]);
    services_args.extend([
        "--relaunch-after-update".into(),
        a.relaunch_after_update.to_string().into(),
    ]);
    services_args.extend([
        "--grant-notifications".into(),
        a.grant_notifications.to_string().into(),
    ]);
    services_args.extend([
        "--skip-setup-wizard".into(),
        a.skip_setup_wizard.to_string().into(),
    ]);
    if a.in_app_purchases == atl::InAppPurchases::Off {
        log(format_args!("in-app-purchases: off"));
        services_args.extend(["--in-app-purchases".into(), "false".into()]);
    }
    for package in &a.autostart {
        services_args.extend(["--autostart".into(), package.clone().into()]);
    }
    if a.no_sensor_service {
        services_args.push("--no-sensor-service".into());
    }
    for s in &a.omit_service {
        services_args.extend(["--omit-service".into(), s.into()]);
    }
    if accelerometer == compositor_registry::AccelerometerSource::Keys {
        services_args.extend([
            "--sensor-injection".into(),
            atl_services_wire::sensor::TILT_INJECTOR_PACKAGE.into(),
        ]);
    }
    if a.no_sensor_focus_check {
        services_args.push("--no-sensor-focus-check".into());
    }
    // the same adaptations the app processes get (`ro.atl.desktop-input`): the input service serves the keyboard map they select
    services_args.extend(["--desktop-input".into(), desktop_input.to_arg().into()]);
    // the key maps and layout are /system files (`--file`, usr/keychars, usr/keylayout); the services read them where they lie in the root
    services_args.extend([
        "--keychars".into(),
        r.system().join("usr/keychars").into_os_string(),
        "--keylayout".into(),
        r.system().join("usr/keylayout/Generic.kl").into_os_string(),
    ]);
    // SystemConfig's permission files lie in the root's partitions: system (mounted for every process) and vendor (HOST_FEATURES_FILE and `--file` placements), by host path
    services_args.extend(["--partitions".into(), r.root.clone().into_os_string()]);
    // the services' own state (shortcut_service, package_state), kept across runs in the data root and writable by them alone
    let system_dir = atl_data_root::system_dir(&r.data_root);
    std::fs::create_dir_all(&system_dir)?;
    services_args.extend(["--system-dir".into(), system_dir.clone().into_os_string()]);
    // /data/app's host dir: an app's install sessions are staged there (made above, remove_stale_stages)
    let stage_dir = r.data().join("app");
    std::fs::create_dir_all(&stage_dir)?;
    services_args.extend(["--stage-dir".into(), stage_dir.clone().into_os_string()]);
    // the installed /data packages, scanned in place by the services after the system packages (PMS's boot order)
    for p in &data_packages {
        services_args.extend(["--data-package".into(), p.into()]);
    }
    let mut services_spawn = system_spawn(
        "services",
        &a.services,
        services_args,
        false,
        Some(control_theirs),
    )?;
    services_spawn.property_area = Some(system_area);
    // what the install reads by host path: the sessions' manifests and the installer's frames, the platform's permission definitions
    services_spawn.mounts.push(ro_at_own_path(&install_dir));
    services_spawn.mounts.push(ro_at_own_path(&r.vendor()));
    // M2: a pre-P7 root (installed /data packages, no packages.json) has its id floor read from keystore2's database (atl_services::package_settings::keystore_top), read-only
    let keystore_db = atl_android_paths::keystore_db_host(&r.data_root);
    if !data_packages.is_empty()
        && !system_dir.join("packages.json").exists()
        && let Some(dir) = keystore_db.parent().filter(|_| keystore_db.exists())
    {
        services_spawn.mounts.push(ro_at_own_path(dir));
    }
    services_spawn.mounts.push(Mount {
        host: system_dir.clone(),
        at: system_dir,
        writable: true,
    });
    services_spawn.mounts.push(Mount {
        host: stage_dir.clone(),
        at: stage_dir,
        writable: true,
    });
    // the system scan lists the package partitions' priv-app/ and app/ dirs (atl-services-types system_packages) where they lie in the root
    for (host, _) in r.package_partitions() {
        services_spawn.mounts.push(ro_at_own_path(&host));
    }
    // sensorservice's source reads the machine's accelerometers (PlatformSensors), which the minimal root does not show: their sysfs and udev entries read-only, their char devices bound (the buffered tier)
    let sensors = atl_platform_host::PlatformSensors::default();
    let sensor_paths = sensors.read_paths();
    log(format_args!("services: sensor paths {sensor_paths:?}"));
    services_spawn
        .mounts
        .extend(sensor_paths.iter().map(|p| ro_at_own_path(p)));
    let sensor_devices = sensors.device_paths();
    log(format_args!("services: sensor devices {sensor_devices:?}"));
    services_spawn.devices.extend(sensor_devices);
    let mut services = host
        .broker
        .spawn(services_spawn)
        .context("starting atl-system-services")?;
    wait_ready(
        &mut services.child,
        &r.log("services"),
        READY_LINE,
        "atl-system-services",
        // one installer run per session and per preinstalled package dir
        READY
            + INSTALL_READY
                * u32::try_from(a.packages.len() + system_packages::scan(&r.root)?.dirs.len())?,
    )?;
    log(format_args!("services ready"));

    if let (Some(class), Some(uid), Some(name)) = (&a.run_class, a.run_uid, &a.run_name) {
        let boot: Vec<String> = host.boot.iter().cloned().chain(run_boot).collect();
        let (spawn, held) = host.run_class_spawn(uid, name, &boot, class, &a.run_args)?;
        let pid = host.start_command(spawn, held)?;
        log(format_args!("{name}: uid {uid}, host pid {pid}: {class}"));
    }
    // served once everything above is up: a `start` reaches running services (a command sent earlier has waited in the listen backlog)
    {
        let host = Arc::clone(&host);
        std::thread::Builder::new()
            .name("run-control".into())
            .spawn(move || serve_run_control(host, listener))?;
    }
    log(format_args!("control: {}", control_path.display()));
    // system daemons that exit before the run's end: one line + a `system:died` diag count each, the run's status fails; a daemon is not restarted (an orderly stop never happens mid-run)
    let mut died: Vec<(&'static str, ExitStatus)> = Vec::new();
    let end = loop {
        match done_rx.recv_timeout(SERVICES_POLL) {
            Ok(end) => break end,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(s) = services.child.try_wait()? {
                    break End::Services(s);
                }
                if host.zygote_ended()? {
                    break End::Zygote;
                }
                reap_died(
                    system_processes(&mut sm, gralloc.as_mut(), &mut daemons),
                    &mut died,
                )?;
                if let Some(policy) = host.idle_end() {
                    break End::Idle(policy);
                }
            }
            Err(RecvTimeoutError::Disconnected) => bail!("the run's end channel closed"),
        }
    };
    // the run's end has begun: from here an app's death is the teardown's (kill_apps below), and the idle compile stops
    {
        let clock = host.clock();
        host.ending.store(true, Ordering::Release);
        host.idle_dexopt.quit(&clock);
    }
    // the services' night, network and monitor waits hold a control lane each: end them, else the teardown waits the whole grace for the connection
    host.monitors.close();
    if let Some(night) = &host.night {
        night.close();
    }
    host.network.close();
    if idle_job.join().is_err() {
        log(format_args!("idle dexopt: its thread panicked"));
    }
    // why the run ends, one line on every exit path (an error's is main's): run-apk forwards it
    log(format_args!("{RUN_ENDS}{}", end.reason()));
    // a daemon that died after the last poll still gets its verdict, and is not stopped below
    reap_died(
        system_processes(&mut sm, gralloc.as_mut(), &mut daemons),
        &mut died,
    )?;
    let code = match &end {
        End::Command(status) => {
            log(format_args!("command ended: {status}"));
            status.code()
        }
        End::Stop | End::Idle(_) => Some(0),
        End::Services(status) => {
            log(format_args!("services ended: {status}"));
            None
        }
        End::Signal(sig) => {
            log(format_args!("signal {sig}: stopping"));
            None
        }
        End::Zygote => {
            log(format_args!("zygote ended: no app process can start"));
            None
        }
    };
    // what the services started dies with the run, SIGKILLed as AOSP kills an app process; then the system processes stop the Linux way (SIGTERM, the grace, SIGKILL; maintainer decision 3), each
    // writing its exit totals, and binderd last, by its admin connection, printing its own counters
    let grace = Duration::from_millis(a.stop_grace_ms);
    host.kill_apps();
    // its children are gone; the zygote goes with the system processes
    let _ = host.zygote.process.kill();
    // a daemon seen dead mid-run was reaped already: nothing to stop
    let mut stopping = system_processes(&mut sm, gralloc.as_mut(), &mut daemons);
    stopping.retain(|(name, _)| !died.iter().any(|(n, _)| n == name));
    stopping.push(("services", &mut services));
    std::thread::scope(|s| {
        for (name, p) in stopping {
            s.spawn(move || stop_system(name, p, grace));
        }
    });
    // the lane's item in progress finishes within the grace; queued items are not run once the connection has ended (serve_lanes)
    match control_done.recv_timeout(grace) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => log(format_args!(
            "process control: the installer lane did not finish within {grace:?}: its item is cut at exit"
        )),
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
    }
    for (name, status) in &died {
        log(format_args!(
            "verdict: system process {name} died during the run: {status}"
        ));
    }
    if let Err(e) = host.broker.close_admin() {
        log(format_args!("binderd: closing its admin connection: {e}"));
    }
    let deadline = Instant::now() + grace;
    loop {
        if binderd.child.try_wait()?.is_some() {
            log(format_args!("stopped binderd"));
            break;
        }
        if Instant::now() >= deadline {
            log(format_args!(
                "binderd: no exit {grace:?} after its admin connection closed: killed"
            ));
            let _ = binderd.kill();
            let _ = binderd.child.wait();
            break;
        }
        std::thread::sleep(STOP_POLL);
    }
    let since = host.first_app_ms.get().copied().unwrap_or(started_ms);
    // the copiers of the app logs and of servicemanager's end at their pipes' EOF (those processes ended above); the summary reads what they wrote
    let mut copiers = std::mem::take(&mut *host.app_logs.lock().unwrap_or_else(|e| e.into_inner()));
    copiers.push(sm_log);
    let deadline = Instant::now() + grace;
    for c in copiers {
        while !c.is_finished() && Instant::now() < deadline {
            std::thread::sleep(STOP_POLL);
        }
        if c.is_finished() {
            let _ = c.join();
        } else {
            log(format_args!(
                "a log copier still runs {grace:?} after the end: its log may be cut"
            ));
        }
    }
    drop(host);
    // the C4 row cap of each family block (atl_diag::FAMILIES)
    let prop_rows = a.prop_diag_summary_rows;
    print_summary(&r.root.join("log"), since, |fam| match fam {
        atl_diag::PROP_FAMILY => prop_rows,
        _ => usize::MAX,
    });
    Ok(match (end, code) {
        // a signal's conventional status (128 + its number), as a shell reports a process it ended
        (End::Signal(sig), _) => {
            u8::try_from(SIGNAL_STATUS_BASE + sig).map_or(ExitCode::FAILURE, ExitCode::from)
        }
        (_, Some(0)) if died.is_empty() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    })
}

/// The line naming why atld ends (`atld: run ends: <reason>`).
const RUN_ENDS: &str = "run ends: ";

/// atld's diag outcome for a system daemon that exited before the run's end (api = its name, cause = its status).
const SYSTEM_DIED: &str = "system:died";

/// A system process that failed to start, with how binderd's sandbox ended when it did (waiting up to `grace`, the run's stop grace: a closed admin connection is how a spawn learns of binderd's end, and its exit follows within it).
/// Otherwise the spawn's own error: binderd is running and the failure is the process's.
fn startup_error(e: std::io::Error, binderd: &mut Process, grace: Duration) -> anyhow::Error {
    match binderd.end_cause(grace) {
        Ok(Some(cause)) => {
            anyhow::anyhow!("binderd's sandbox ended with {cause}; the spawn said: {e}")
        }
        _ => e.into(),
    }
}

/// Every system daemon atld started except the services (whose exit ends the run): servicemanager, gralloc, step 4's daemons (health HAL, the keystore pair).
fn system_processes<'a>(
    sm: &'a mut Process,
    gralloc: Option<&'a mut Process>,
    daemons: &'a mut [(&'static str, Process)],
) -> Vec<(&'static str, &'a mut Process)> {
    let mut v = vec![("servicemanager", sm)];
    v.extend(gralloc.map(|p| ("gralloc", p)));
    v.extend(daemons.iter_mut().map(|(n, p)| (*n, p)));
    v
}

/// Records each daemon of `processes` whose sandbox has ended (its pidfd: exact, no pid reuse) and has no entry in `died` yet: one line + a `system:died` diag count, its launcher reaped for the status.
fn reap_died(
    processes: Vec<(&'static str, &mut Process)>,
    died: &mut Vec<(&'static str, ExitStatus)>,
) -> Result<()> {
    for (name, p) in processes {
        if died.iter().any(|(n, _)| *n == name) || !p.ended(None)? {
            continue;
        }
        // the sandbox's init exited: its launcher, the parent, exits with it
        let s = p.child.wait()?;
        log(format_args!("system process {name} died: {s}"));
        atl_diag::count(SYSTEM_DIED, name, Some(&s.to_string()));
        died.push((name, s));
    }
    Ok(())
}

/// A shell's exit status for a process a signal ended: this plus the signal's number.
const SIGNAL_STATUS_BASE: i32 = 128;
/// Poll step while binderd ends: short against the grace.
const STOP_POLL: Duration = Duration::from_millis(10);

/// Stops one system process at the run's end ([`Process::terminate`]: SIGTERM, `grace`, SIGKILL, through its pidfd: a sandbox that ended is never signalled) and reaps its launcher; one line says which
/// ended it.
fn stop_system(name: &str, p: &mut Process, grace: Duration) {
    match p.terminate(grace) {
        Ok(true) => log(format_args!("stopped {name}")),
        Ok(false) => log(format_args!(
            "{name}: no exit {grace:?} after SIGTERM: killed"
        )),
        Err(e) => {
            log(format_args!("{name}: SIGTERM: {e}: killed"));
            let _ = p.kill();
        }
    }
    let _ = p.child.wait();
}

/// The run's ranked API outcomes (atl_diag::summary over every process's log, first-seen as offset from `since_ms`): `atld: summary <n> keys`, then one `atld: summary <row>` line per key, most hits first.
/// Then one block per atl_diag::FAMILIES member, `atld: <family>-summary <n> keys` and its first `rows_of(family)` rows: a family's keys never enter the API block.
/// Read after every system process stopped, so their counts are exact; app processes were SIGKILLed, so theirs read `x>=n`.
fn print_summary(log_dir: &Path, since_ms: u64, rows_of: impl Fn(&str) -> usize) {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(log_dir)
        .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    paths.retain(|p| p.extension().is_some_and(|x| x == "log"));
    paths.sort();
    // head + tail ring: a process's exit totals sit in its newest tail segment
    let logs: Vec<String> = paths.iter().map(|p| atl_diag::logfiles::read(p)).collect();
    let rows = atl_diag::summary::summary(&logs, since_ms, None);
    log(format_args!("summary {} keys", rows.len()));
    for row in rows {
        log(format_args!("summary {row}"));
    }
    for fam in atl_diag::FAMILIES {
        let rows = atl_diag::summary::summary(&logs, since_ms, Some(fam));
        log(format_args!("{fam}-summary {} keys", rows.len()));
        for row in rows.iter().take(rows_of(fam)) {
            log(format_args!("{fam}-summary {row}"));
        }
    }
}

/// Wall-clock ms since the epoch, the clock of the `diag:` lines' stamps (atl_diag::wall_stamp).
fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn main() -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == PROBE_WEB_ENGINE)
    {
        return probe_web_engine_main();
    }
    let a = Args::parse();
    match run(&a) {
        Ok(c) => c,
        Err(e) => {
            log(format_args!("{RUN_ENDS}error: {e:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The apps' XDG_CACHE_HOME names the dir their xdg_cache mount is at (DATA_XDG_CACHE), so a library's cache dir stays the one it had with no variable set.
    #[test]
    fn app_cache_home_names_the_xdg_cache_mount() {
        let (key, value) = app_cache_home_env();
        assert_eq!(key, "XDG_CACHE_HOME");
        assert_eq!(value, DATA_XDG_CACHE);
    }

    /// Every installer run gets the adaptation switch ahead of its VM options when on (the default), and none when off: exact AOSP.
    #[test]
    fn installer_options_carry_the_partial_multi_arch_switch() {
        let jars = [PathBuf::from("/a.jar"), PathBuf::from("/b.jar")];
        let dex = Path::new("/api.dex");
        let on = installer_options(&jars, dex, true);
        let off = installer_options(&jars, dex, false);
        assert_eq!(on[0], "--partial-multi-arch");
        assert_eq!(on[1..], off[..]);
        assert_eq!(off[0], "-Xbootclasspath:/a.jar:/b.jar");
        assert_eq!(off.last().expect("options"), "-Djava.class.path=/api.dex");
    }

    /// QiLai's Xvnc display (measured): llvmpipe -> cairo; a GPU display, a display never probed and WSL's d3d12 (GPU, no node) -> GTK's choice; the harness's own GSK_RENDERER wins on both.
    #[test]
    fn gtk_renderer_follows_the_display_and_the_harness_wins() {
        let ngl = [("GSK_RENDERER".into(), "ngl".into())];
        let other = [("RUST_LOG".into(), "info".into())];
        let cpu = Some("llvmpipe (LLVM 21.1.8, 128 bits)");
        assert_eq!(gsk_tier(cpu, &[]), GskTier::Cairo);
        assert_eq!(gsk_tier(cpu, &other), GskTier::Cairo);
        assert_eq!(gsk_tier(cpu, &ngl), GskTier::Explicit);
        let d3d12 = Some("D3D12 (NVIDIA GeForce RTX 4070 Laptop GPU)");
        assert_eq!(gsk_tier(d3d12, &[]), GskTier::Default);
        assert_eq!(gsk_tier(d3d12, &ngl), GskTier::Explicit);
        assert_eq!(gsk_tier(None, &[]), GskTier::Default);
    }

    /// A stand-in daemon: `sh -c script`, its own pid as `host_pid` (no sandbox: the pidfd logic is the same).
    fn daemon(script: &str) -> Process {
        #[expect(
            clippy::disallowed_types,
            reason = "a test's stand-in daemon, not a sandbox"
        )]
        let child = std::process::Command::new("sh")
            .args(["-c", script])
            .spawn()
            .expect("sh");
        let host_pid = i32::try_from(child.id()).expect("pid");
        let pid = rustix::process::Pid::from_raw(host_pid).expect("pid");
        let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
            .expect("pidfd_open");
        Process {
            child,
            host_pid,
            pidfd,
        }
    }

    /// A pinned helper outlives the replacement of its source the way cargo's uplift and a package upgrade replace it (a new file renamed over the old name): the copy keeps the bytes
    /// and mode it was pinned with and is a different file from the new source, so nothing done to the source's name reaches what the broker binds.
    #[test]
    fn pinned_helper_survives_source_replacement() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("atld-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let src = dir.join("atl-sandbox");
        std::fs::write(&src, b"v1").expect("write");
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let pinned = pin_helper(&dir.join("helpers"), &src).expect("pin");
        assert_eq!(pinned, dir.join("helpers/atl-sandbox"));
        let next = dir.join("next");
        std::fs::write(&next, b"v2").expect("write");
        std::fs::rename(&next, &src).expect("rename over");
        assert_eq!(std::fs::read(&pinned).expect("read"), b"v1");
        let meta = std::fs::metadata(&pinned).expect("stat");
        // 0o755: the mode the source had when pinned
        assert_eq!(meta.mode() & 0o777, 0o755);
        assert_ne!(meta.ino(), std::fs::metadata(&src).expect("stat").ino());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// R7-8: a daemon's logdw records go through the app log's rate bound. Burst 3 per 300 ms window: of 10 records sent at once the log keeps the first 3 (the rule: `burst` lines per window,
    /// journald's RateLimitBurst), and the first record of the next window brings the window's note counting the other 7.
    #[test]
    fn logdw_log_is_rate_bounded() {
        let dir = std::env::temp_dir().join(format!("atld-logdw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let (sock, log_path) = (dir.join("ks"), dir.join("keystore2.log"));
        let window = Duration::from_millis(300);
        let limits = applog::Limits {
            rate: Some((window, 3)),
            size: None,
        };
        let mut mounts = Vec::new();
        logdw_to_log(&mut mounts, &sock, "keystore2", &log_path, limits).expect("logdw");
        assert_eq!(mounts.len(), 1);
        // a datagram as liblog's logd_writer.cpp builds it: log id, tid u16, sec u32, nsec u32, then priority (6 = ANDROID_LOG_ERROR) + tag NUL + message NUL
        let entry = |msg: &str| {
            let mut d = vec![0u8];
            d.extend_from_slice(&7u16.to_le_bytes());
            d.extend_from_slice(&1_762_000_000u32.to_le_bytes());
            d.extend_from_slice(&0u32.to_le_bytes());
            d.push(6);
            d.extend_from_slice(b"keystore2\0");
            d.extend_from_slice(msg.as_bytes());
            d.push(0);
            d
        };
        let sender = std::os::unix::net::UnixDatagram::unbound().expect("socket");
        let records = |text: &str| {
            text.lines()
                .filter(|l| l.contains("liblog/keystore2: e"))
                .count()
        };
        let read_until = |want: usize| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let text = std::fs::read_to_string(&log_path).unwrap_or_default();
                if records(&text) >= want || Instant::now() > deadline {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        for n in 0..10 {
            sender
                .send_to(&entry(&format!("e{n}")), &sock)
                .expect("send");
        }
        let text = read_until(3);
        std::thread::sleep(window * 2);
        sender.send_to(&entry("e10"), &sock).expect("send");
        let after = read_until(4);
        assert_eq!(records(&text), 3, "{text}");
        assert!(after.contains("atld-log: suppressed 7 lines"), "{after}");
        assert!(after.contains("liblog/keystore2: e10"), "{after}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R7-7: a daemon that exits after the run's last poll gets its verdict from the end-of-run pass, once, with its status (3: the `exit 3` it ran); a live one gets none; the end's stop of the
    /// dead one signals nothing (its pidfd says it ended: no signal can reach a process reusing its pid).
    #[test]
    fn reap_died_after_last_poll() {
        let mut dead = daemon("exit 3");
        let mut alive = daemon("exec sleep 30");
        assert!(dead.ended(Some(Duration::from_secs(10))).expect("poll"));
        let mut died = Vec::new();
        for _ in 0..2 {
            reap_died(
                vec![("keystore2", &mut dead), ("keymint", &mut alive)],
                &mut died,
            )
            .expect("reap");
        }
        assert_eq!(died.len(), 1);
        assert_eq!(died[0].0, "keystore2");
        assert_eq!(died[0].1.code(), Some(3));
        assert!(dead.terminate(Duration::ZERO).expect("terminate"));
        alive.kill().expect("kill");
        assert!(alive.child.wait().expect("wait").code().is_none());
    }

    /// Fragments go to the two partitions servicemanager reads; anything else is refused.
    #[test]
    fn vintf_fragment_arg() {
        assert_eq!(
            vintf_fragment("vendor=/t/k.xml"),
            Ok(("vendor".to_owned(), PathBuf::from("/t/k.xml")))
        );
        for bad in ["odm=/t/k.xml", "system=", "/t/k.xml"] {
            assert!(vintf_fragment(bad).is_err(), "{bad}");
        }
    }

    /// The device's extension pack and GLES version are the host's (no ceiling, gl-honesty H3); the version is encoded major << 16 | minor (GLES_VERSION).
    #[test]
    fn device_gl_is_the_hosts() {
        // ES 3.2 with the pack (sifive): both kept
        assert_eq!(
            device_gl("OpenGL ES 3.2 Mesa 22.3.5", true),
            (
                true,
                Some((
                    "ro.opengles.version".to_owned(),
                    ((3 << 16) | 2).to_string()
                ))
            )
        );
        // ES 3.1 without the pack (WSL D3D12): unchanged
        assert_eq!(
            device_gl("OpenGL ES 3.1 Mesa 25.0.7-2", false),
            (
                false,
                Some((
                    "ro.opengles.version".to_owned(),
                    ((3 << 16) | 1).to_string()
                ))
            )
        );
        // ES 2.0: unchanged
        assert_eq!(
            device_gl("OpenGL ES 2.0", false),
            (
                false,
                Some(("ro.opengles.version".to_owned(), (2 << 16).to_string()))
            )
        );
        // not a GLES string: unset
        assert_eq!(device_gl("4.6 (Core Profile)", true), (true, None));
    }

    /// KernelLogLine's shape (`<6>` = INFO, libbase logging.cpp) becomes a stamped logcat line atl-diag reads; other lines pass unchanged.
    #[test]
    fn kernel_lines_become_logcat_lines() {
        let l = kernel_line("<6>servicemanager: Caller(pid=9) Since 'x' could not be found");
        assert!(
            l.ends_with(" I kmsg/servicemanager: Caller(pid=9) Since 'x' could not be found\n"),
            "{l}"
        );
        let stamp = l.split(' ').next().unwrap();
        assert!(atl_diag::summary::parse_stamp(stamp).is_some(), "{l}");
        assert!(kernel_line("<4>t: w").contains(" W kmsg/t: w"));
        assert_eq!(
            kernel_line("atl-sandbox: landlock abi=3"),
            "atl-sandbox: landlock abi=3\n"
        );
    }

    /// The patched servicemanager's line, as libbase writes it to the kernel log, becomes one counted `diag:` line; a waiting lookup repeats every second and counts once; other lines are no miss.
    #[test]
    fn lookup_misses_count_by_name_and_uid() {
        let miss = lookup_miss(
            "<6>servicemanager: ATL lookup miss uid=10000 (not published) name=atl.none",
        )
        .expect("a miss line");
        let mut misses = LookupMisses::default();
        let first = misses.count(&miss).expect("the first hit logs");
        assert!(
            first.starts_with("diag: first service:miss atl.none uid=10000 (not published) 1 at="),
            "{first}"
        );
        let waiting = lookup_miss(
            "<6>servicemanager: ATL lookup miss uid=10000 (not published, waiting) name=atl.none",
        )
        .expect("a miss line");
        assert!(waiting.waiting && !miss.waiting);
        assert!(misses.count(&waiting).is_some());
        assert_eq!(misses.count(&waiting), None);
        assert_eq!(misses.count(&waiting), None);
        let totals = atl_diag::total_lines(atl_diag::SERVICE_MISS);
        for why in ["(not published)", "(not published, waiting)"] {
            let want = format!("diag: total service:miss atl.none uid=10000 {why} 1 first=");
            assert!(totals.iter().any(|l| l.starts_with(&want)), "{totals:?}");
        }
        assert_eq!(
            lookup_miss("<6>servicemanager: Since 'x' could not be found"),
            None
        );
    }

    /// A fresh dir holding `files` (each content = its name) and a `lib/` dir, under the system temp dir.
    fn staged(test: &str, files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("atld-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(LIB_DIR_NAME)).expect("dir");
        for f in files {
            std::fs::write(dir.join(f), f).expect("file");
        }
        dir
    }

    fn name(staged: &str, name: &str) -> StagedName {
        StagedName {
            staged: staged.into(),
            name: name.into(),
        }
    }

    /// The sorted names of the files in `dir` (the lib dir of [`staged`] is no file).
    fn names_of(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("dir")
            .map(|e| e.expect("entry"))
            .filter(|e| e.file_type().expect("type").is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A killed run's staging dir is swept at start; a package dir in the same place is not.
    #[test]
    fn a_killed_runs_stage_is_removed_and_nothing_else() {
        let app = std::env::temp_dir().join(format!("atld-stale-stages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&app);
        std::fs::create_dir_all(app.join("vmdl7.tmp")).expect("a killed run's stage");
        std::fs::write(app.join("vmdl7.tmp/base.apk"), "x").expect("its file");
        std::fs::create_dir_all(app.join("com.example.kept")).expect("a package dir");
        std::fs::create_dir_all(app.join("vmdltools.tmp")).expect("a package of a like name");
        assert_eq!(
            remove_stale_stages(&app).expect("the sweep"),
            1,
            "one stage is left by the killed run"
        );
        assert!(!app.join("vmdl7.tmp").exists(), "the stage is gone");
        assert!(
            app.join("com.example.kept").is_dir(),
            "the package dir stays"
        );
        assert!(
            app.join("vmdltools.tmp").is_dir(),
            "a name that is no session's stays"
        );
        std::fs::remove_dir_all(&app).expect("cleanup");
    }

    /// Files staged under source names, one of which already carries another file's target name: each ends under its parsed name with its own bytes.
    #[test]
    fn staged_files_take_their_parsed_names() {
        let dir = staged("rename", &["a.apk", "split_x.apk"]);
        let names = [
            name("a.apk", "split_x.apk"),
            name("split_x.apk", "base.apk"),
        ];
        rename_staged(&dir, &names).expect("renamed");
        assert_eq!(
            std::fs::read_to_string(dir.join("split_x.apk")).expect("split"),
            "a.apk"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("base.apk")).expect("base"),
            "split_x.apk"
        );
        assert!(!dir.join("a.apk").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// A staged `<stem>.dm` moves with `<stem>.apk` under the APK's commit name (AOSP maybeStageDexMetadataLocked): a two-file session ends `base.apk` + `base.dm`.
    /// A dm beside no APK keeps its name.
    #[test]
    fn dex_metadata_takes_its_apks_name() {
        let dir = staged("dm", &["x.apk", "x.dm", "lone.dm"]);
        rename_staged(&dir, &[name("x.apk", "base.apk")]).expect("renamed");
        assert_eq!(
            names_of(&dir),
            ["base.apk", "base.dm", "lone.dm"],
            "the pair moves, the lone dm stays"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("base.dm")).expect("dm"),
            "x.dm"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// A dm of a name already taken by another staged file is refused before any rename.
    #[test]
    fn dex_metadata_does_not_overwrite_a_staged_file() {
        let dir = staged("dm-clash", &["x.apk", "x.dm", "base.dm"]);
        assert!(rename_staged(&dir, &[name("x.apk", "base.apk")]).is_err());
        assert!(dir.join("x.apk").exists() && dir.join("x.dm").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// Break: a staged APK the names leave out, or a target outside AOSP's two forms, is refused before any rename.
    #[test]
    fn incomplete_or_foreign_names_rename_nothing() {
        let dir = staged("refuse", &["a.apk", "b.apk"]);
        assert!(rename_staged(&dir, &[name("a.apk", "base.apk")]).is_err());
        assert!(
            rename_staged(
                &dir,
                &[name("a.apk", "base.apk"), name("b.apk", "other.apk")]
            )
            .is_err()
        );
        assert!(
            rename_staged(
                &dir,
                &[name("a.apk", "base.apk"), name("b.apk", "split_.apk")]
            )
            .is_err()
        );
        assert!(dir.join("a.apk").exists() && dir.join("b.apk").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// A headless run on a target without a compositor (an ssh host with no session) still starts: only a UI run needs the socket. With one, both kinds show it at its own path, read-only.
    #[test]
    fn only_a_ui_run_needs_the_compositor_socket() {
        let socket = PathBuf::from("/run/user/1/wayland-0");
        for ui in [false, true] {
            let m = probe_socket(Some(socket.clone()), ui)
                .expect("socket")
                .expect("mount");
            assert!(m.host == socket && m.at == socket && !m.writable);
        }
        assert!(probe_socket(None, true).is_err());
        assert_eq!(probe_socket(None, false).expect("headless"), None);
    }

    #[test]
    fn gralloc_node_is_the_ready_lines_parenthesis() {
        // the allocator's stderr: its counters line, then the ready line (atl-gralloc-allocator main)
        let log = "gralloc: counters allocate=0\ngralloc: ready (/dev/dri/renderD128)\n";
        assert_eq!(gralloc_node(log).as_deref(), Some("/dev/dri/renderD128"));
        assert_eq!(gralloc_node("gralloc: ready\n"), None);
    }

    /// Only an ISA whose engine `.so` is placed is probed: the host ISA (identity, no engine) and an ISA with no engine file are not; an ABI pair sharing one ISA probes it once. Files as `--file` parses them.
    #[test]
    fn cpuinfo_probe_runs_for_staged_engines_only() {
        let abis = ["x86_64=x86_64", "arm64-v8a=arm64", "armeabi-v7a=arm"].map(String::from);
        let engine = |isa: &str| {
            partition_file(&format!(
                "/out/libatl_engine.so={}",
                atl_android_paths::engine_library(isa)
            ))
            .expect("engine --file")
        };
        let other = partition_file("/out/x=/vendor/lib64/egl/x.so").expect("other --file");
        assert_eq!(
            staged_engines(&abis, &[other.clone(), engine("arm64")]),
            ["arm64"]
        );
        assert!(staged_engines(&abis, &[other]).is_empty());
        let twice = ["arm64-v8a=arm64", "arm64-v8a-hwasan=arm64"].map(String::from);
        assert_eq!(staged_engines(&twice, &[engine("arm64")]), ["arm64"]);
    }

    /// `--file` places files below the root's partitions, /metadata (a device's partition for the flag storage, AconfigPackage.java MAP_PATH) among them, and nowhere else; a partition itself is no file.
    #[test]
    fn file_places_below_the_partitions_only() {
        let at = format!("{}/maps/c.package.map", atl_android_paths::ACONFIG_STORAGE);
        assert_eq!(
            partition_file(&format!("/out/x={at}")).expect("a /metadata --file"),
            (
                PathBuf::from("/out/x"),
                PathBuf::from("metadata/aconfig/maps/c.package.map")
            )
        );
        let escape = format!("{METADATA}/../{}", "etc/x");
        for outside in [METADATA, "/etc/x", &format!("{DATA}/x"), &escape] {
            assert!(
                partition_file(&format!("/out/x={outside}")).is_err(),
                "{outside}"
            );
        }
    }

    /// A probed ISA's app process gets its cached file read-only at /proc/cpuinfo; the host ISA and a process of no package get none.
    #[test]
    fn cpuinfo_mount_only_for_a_probed_isa() {
        let cpuinfo = BTreeMap::from([("arm64".to_owned(), PathBuf::from("/r/cpuinfo.arm64"))]);
        assert_eq!(
            cpuinfo_mount(&cpuinfo, Some("arm64")),
            Some(Mount {
                host: "/r/cpuinfo.arm64".into(),
                at: PROC_CPUINFO.into(),
                writable: false,
            })
        );
        assert_eq!(cpuinfo_mount(&cpuinfo, Some("x86_64")), None);
        assert_eq!(cpuinfo_mount(&cpuinfo, None), None);
    }

    /// `start` answers `ending`, and starts nothing, once the end has begun; a start the end overtook too; a refusal of a run that goes on, and a start that made it, keep their own reply.
    #[test]
    fn a_start_on_an_ending_run_answers_ending() {
        let ran = std::cell::Cell::new(false);
        let start = |reply: &'static str| {
            let ran = &ran;
            move || {
                ran.set(true);
                reply.to_owned()
            }
        };
        assert_eq!(start_reply(|| true, start("ok")), "ending");
        assert!(!ran.get());
        assert_eq!(start_reply(|| ran.get(), start("error atl-am")), "ending");
        assert!(ran.get());
        assert_eq!(start_reply(|| false, start("error atl-am")), "error atl-am");
        ran.set(false);
        assert_eq!(start_reply(|| ran.get(), start("ok am")), "ok am");
    }

    /// `extra` after every argument atld requires.
    fn parse(extra: &[&str]) -> Args {
        try_parse(extra).expect("parses")
    }

    fn try_parse(extra: &[&str]) -> Result<Args, clap::Error> {
        use clap::CommandFactory as _;
        let mut argv = vec!["atld".to_owned()];
        for arg in Args::command().get_arguments() {
            if arg.is_required_set() {
                let long = arg.get_long().expect("a long name");
                argv.extend([format!("--{long}"), "x=y".to_owned()]);
            }
        }
        argv.extend(extra.iter().map(|a| (*a).to_owned()));
        Args::try_parse_from(argv)
    }

    /// The accelerometer feature (name from AOSP's android.hardware.sensor.accelerometer.xml) is declared for a real and for the injected accelerometer, never for none; and through `--tilt-keys` x host listing, it is there exactly when a sensor is.
    #[test]
    fn accelerometer_feature_follows_the_source() {
        use compositor_registry::AccelerometerSource::{Keys, None as NoSource, Real};
        let name = ("android.hardware.sensor.accelerometer", 0);
        assert_eq!(accelerometer_feature(Real), Some(name));
        assert_eq!(accelerometer_feature(Keys), Some(name));
        assert_eq!(accelerometer_feature(NoSource), None);
        for (mode, real, want) in [
            ("auto", false, true),
            ("auto", true, true),
            ("on", false, true),
            ("on", true, true),
            ("off", false, false),
            ("off", true, true),
        ] {
            let a = parse(&["--tilt-keys", mode]);
            assert_eq!(
                accelerometer_feature(a.tilt_keys.source(real)).is_some(),
                want,
                "--tilt-keys {mode} real={real}"
            );
        }
    }

    /// `--follow-desktop-theme` (default on) hands the services the desktop's colour scheme: dark only for "prefer dark" (portal value 1), light for no preference, prefer light and an unreachable portal; off hands nothing and never asks the portal.
    #[test]
    fn desktop_night_follows_the_setting_and_the_portal() {
        use atl_platform_host::{ColorScheme, ColorSchemeError};
        assert!(parse(&[]).follow_desktop_theme);
        assert!(
            !parse(&["--follow-desktop-theme", "false"]).follow_desktop_theme,
            "the value is required and `false` clears it"
        );
        let night = |follow, read: Result<ColorScheme, ColorSchemeError>| {
            let (args, live) = desktop_night(follow, &FakeScheme::new(read));
            let args = args
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            (args, live.is_some())
        };
        assert_eq!(
            night(true, Ok(ColorScheme::PreferDark)),
            (vec!["--desktop-night".into(), "dark".into()], true)
        );
        for light in [ColorScheme::NoPreference, ColorScheme::PreferLight] {
            assert_eq!(
                night(true, Ok(light)),
                (vec!["--desktop-night".into(), "light".into()], true)
            );
        }
        // an unreachable portal: light, and no live lane
        assert_eq!(
            night(true, Err(ColorSchemeError("no portal".into()))),
            (vec!["--desktop-night".into(), "light".into()], false)
        );
        let (off, live) = desktop_night(false, &PanicScheme);
        assert!(
            off.is_empty() && live.is_none(),
            "the portal is not asked when the setting is off"
        );
    }

    /// A source that reads `read` and keeps the watch's sender, so a test sends the changes.
    struct FakeScheme {
        read: Result<atl_platform_host::ColorScheme, String>,
        watch_fails: bool,
        sender: Mutex<Option<Sender<atl_platform_host::ColorScheme>>>,
    }

    impl FakeScheme {
        fn new(
            read: Result<atl_platform_host::ColorScheme, atl_platform_host::ColorSchemeError>,
        ) -> Self {
            FakeScheme {
                read: read.map_err(|e| e.0),
                watch_fails: false,
                sender: Mutex::new(None),
            }
        }
    }

    impl atl_platform_host::ColorSchemeSource for FakeScheme {
        fn color_scheme(
            &self,
        ) -> Result<atl_platform_host::ColorScheme, atl_platform_host::ColorSchemeError> {
            self.read
                .clone()
                .map_err(atl_platform_host::ColorSchemeError)
        }

        fn watch(
            &self,
            changed: Sender<atl_platform_host::ColorScheme>,
        ) -> Result<(), atl_platform_host::ColorSchemeError> {
            if self.watch_fails {
                return Err(atl_platform_host::ColorSchemeError("no watch".into()));
            }
            *self.sender.lock().expect("sender") = Some(changed);
            Ok(())
        }
    }

    struct PanicScheme;

    impl atl_platform_host::ColorSchemeSource for PanicScheme {
        fn color_scheme(
            &self,
        ) -> Result<atl_platform_host::ColorScheme, atl_platform_host::ColorSchemeError> {
            panic!("asked")
        }

        fn watch(
            &self,
            _: Sender<atl_platform_host::ColorScheme>,
        ) -> Result<(), atl_platform_host::ColorSchemeError> {
            panic!("asked")
        }
    }

    /// A host with no default route: `proxy` answers each proxy request in turn (None = refused), `route` is the default network.
    struct FakeNetwork {
        route: Option<atl_platform_host::DefaultNetwork>,
        proxy: Mutex<Vec<Option<atl_platform_host::DefaultNetwork>>>,
    }

    impl atl_platform_host::NetworkSource for FakeNetwork {
        fn default_network(
            &self,
        ) -> Result<Option<atl_platform_host::DefaultNetwork>, atl_platform_host::NetworkError>
        {
            Ok(self.route.clone())
        }
        fn proxy_network(
            &self,
        ) -> Result<Option<atl_platform_host::DefaultNetwork>, atl_platform_host::NetworkError>
        {
            match self.proxy.lock().expect("unshared").pop() {
                Some(Some(n)) => Ok(Some(n)),
                Some(None) => Err(atl_platform_host::NetworkError("refused".into())),
                None => panic!("asked once more than expected"),
            }
        }
        fn watch(
            &self,
            _: std::sync::mpsc::Sender<()>,
        ) -> Result<(), atl_platform_host::NetworkError> {
            Ok(())
        }
    }

    fn a_network(interface: &str) -> atl_platform_host::DefaultNetwork {
        atl_platform_host::DefaultNetwork {
            interface: interface.into(),
            hw_address: None,
            mtu: None,
            gateways: Vec::new(),
            dns: Vec::new(),
            search: None,
            connectivity: atl_platform_host::Connectivity::Full,
            metered: false,
            proxy: None,
        }
    }

    /// Two refused requests are no network, the third's answer is one, and it stands without another request; a routed host never asks the proxy.
    #[test]
    fn a_proxy_only_host_is_online_after_a_request_succeeded() {
        let follow = |source: FakeNetwork| {
            let network = FollowedNetwork::new(routed_network(&source));
            let first = network.get();
            // no change ever comes; the closed channel ends the loop once nothing is left to retry
            let (_, changed) = channel();
            follow_network(&source, &changed, &network, Duration::from_millis(1));
            (first, network.get())
        };
        let refused = FakeNetwork {
            route: None,
            proxy: Mutex::new(vec![Some(a_network("lo")), None, None]),
        };
        assert_eq!(follow(refused), (None, Some(a_network("lo"))));
        let routed = FakeNetwork {
            route: Some(a_network("eth0")),
            proxy: Mutex::new(Vec::new()),
        };
        assert_eq!(
            follow(routed),
            (Some(a_network("eth0")), Some(a_network("eth0")))
        );
    }

    /// A portal change reaches the waiting services call: a wait returns the new value (at once when it already differs), and the run's end releases a wait with none.
    #[test]
    fn a_portal_change_answers_the_night_wait_and_the_end_releases_it() {
        use atl_platform_host::ColorScheme;
        let source = FakeScheme::new(Ok(ColorScheme::NoPreference));
        let (_, night) = desktop_night(true, &source);
        let night = night.expect("the watch runs");
        let waiter = {
            let night = Arc::clone(&night);
            std::thread::spawn(move || night.wait_change(false))
        };
        let sender = source
            .sender
            .lock()
            .expect("sender")
            .clone()
            .expect("watched");
        sender.send(ColorScheme::PreferDark).expect("change");
        assert_eq!(waiter.join().expect("waiter"), Some(true));
        // a wait on a value the desktop has already left returns at once
        assert_eq!(night.wait_change(false), Some(true));
        let waiter = {
            let night = Arc::clone(&night);
            std::thread::spawn(move || night.wait_change(true))
        };
        night.close();
        assert_eq!(waiter.join().expect("waiter"), None);
        assert_eq!(night.wait_change(false), None, "closed stays closed");
        // a watch that cannot start: the scheme is read, no lane
        let mut no_watch = FakeScheme::new(Ok(ColorScheme::PreferDark));
        no_watch.watch_fails = true;
        let (args, live) = desktop_night(true, &no_watch);
        assert_eq!(args, ["--desktop-night", "dark"]);
        assert!(live.is_none());
    }

    /// The key tilt follows `--tilt-keys` (default `auto`) and whether the host lists an accelerometer; its knobs are refused by `off`, whatever the host has. Defaults: 30 deg, 250 ms, 20 ms (TiltConfig).
    #[test]
    fn key_tilt_follows_the_setting_and_the_host_sensor() {
        // (argv, host lists an accelerometer) -> the tilt the run gets
        let tilt = |extra: &[&str], real: bool| {
            let a = parse(extra);
            tilt_config(&a, a.tilt_keys.source(real))
                .map(|t| t.map(|t| (t.max_deg, t.ramp_ms, t.period_ms, t.probe_unfocused)))
        };
        let default = Some((30.0, 250, 20, false));
        // the default is auto: keys only without a real sensor
        assert_eq!(parse(&[]).tilt_keys, TiltKeys::Auto);
        for (mode, real, want) in [
            (&[][..], false, default),
            (&[], true, None),
            (&["--tilt-keys", "auto"], false, default),
            (&["--tilt-keys", "auto"], true, None),
            (&["--tilt-keys", "on"], false, default),
            (&["--tilt-keys", "on"], true, default),
            (&["--tilt-keys", "off"], false, None),
            (&["--tilt-keys", "off"], true, None),
        ] {
            assert_eq!(tilt(mode, real).unwrap(), want, "{mode:?} real={real}");
        }
        assert_eq!(
            tilt(&["--tilt-max-deg", "45", "--tilt-ramp-ms", "100"], false).unwrap(),
            Some((45.0, 100, 20, false))
        );
        // auto with a real sensor takes the knobs and ignores them: the setting decides the error, not the machine
        assert_eq!(tilt(&["--tilt-max-deg", "45"], true).unwrap(), None);
        for knob in [
            &["--tilt-max-deg", "45"][..],
            &["--tilt-ramp-ms", "100"],
            &["--tilt-period-ms", "10"],
            &["--tilt-probe-unfocused"],
        ] {
            let off = [&["--tilt-keys", "off"][..], knob].concat();
            for real in [false, true] {
                assert!(tilt(&off, real).is_err(), "{knob:?} real={real}");
            }
        }
        // the old boolean spelling is refused
        for old in ["true", "false"] {
            assert!(try_parse(&["--tilt-keys", old]).is_err(), "{old}");
        }
    }
}
