// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-app-launcher: starts an app process's runtime -- the one launch path (the broker will run it inside the sandbox; xtask and test harnesses run it now).
//! dalvikvm's start (art/dalvikvm/dalvikvm.cc) through the standard seams only: the JNI invocation API, liblog's logger API, bionic's API. Steps:
//! 0. the signal mask a zygote child inherits: ART's `BlockSignals` set blocked before any thread exists, so `kill -QUIT` reaches the SignalCatcher, which dumps every thread's stack to the app log (`ffi::block_runtime_signals`).
//!    Then what bionic sets up on Android before any code runs: the main thread's alternate signal stack (`ffi::install_signal_stack`), and debuggerd_init's crash-signal disposition, so a crash ends the process with its own signal (`ffi::install_crash_handler`; no tombstone).
//! 1. refuse to start without a property area: bionic's `__system_properties_init` maps `$ATL_PROP_AREA` (atl-android-paths `PROPERTY_AREA_ENV`), else `/dev/__properties__`; without it every property reads unset and the runtime runs on defaults no Android process sees.
//!    Then (step 1b) the process's view of servicemanager (atl-service-view, feature `converter`): libbinder's default service manager, answering the names this process serves itself (its SurfaceFlinger) and forwarding the rest; it must precede any `defaultServiceManager()`.
//!    Then (step 1c) the media services; app mode runs 1c at onZygoteInit ([`AppProcess::start`]), then 5b and 5b'.
//!    Then (step 1d, app mode, UI mode) starts `atl-ui-start` to attach the toolkit and open the Task's starting window (`ro.atl.splash`).
//!    The main thread waits up to 500 ms for first paint before ART boots; `onZygoteInit` later hands it the process parts for compositor bring-up.
//! 2. `JNI_CreateJavaVM` through libnativehelper's JniInvocation, the VM options as dalvikvm takes them (`args`).
//! 3. our logger via `__android_log_set_logger`, after the VM exists: ART's InitLogging (ART_TARGET_LINUX) installs libbase's StderrLogger through the same call (system/libbase/logging.cpp SetLogger), replacing any earlier one. The logger turns each message into a C6 record (`log`); liblog filters before calling it.
//!
//! 3'. app mode: `/dev/socket/logdw` served into the same sink (`logdw`), for the native-bridge guest's own liblog, which writes to logd; at onZygoteInit (`on_zygote_init`).
//! 4. `android_set_application_target_sdk_version` (bionic's compat checks); ART calls it from VMRuntime.setTargetSdkVersion only under ART_TARGET_ANDROID.
//! 5. `main(String[])` of the class, then detach + DestroyJavaVM and `_exit` with dalvikvm's status.
//!
//! App mode (`--app`, an app process the broker starts) replaces step 5 with what zygote's child takes (ZygoteConnection.handleChildProc), app_process's native side included:
//! 5a. libandroid_runtime around this VM (`AndroidRuntimeAttachInvokedVm`, patches/aosp/frameworks/base): the process's AndroidRuntime, its JavaVM, the framework's natives (startReg);
//! 5b. libbinder's thread pool (`ABinderProcess_startThreadPool`, what AppRuntime::onZygoteInit does): after 5a, so its threads are made by javaCreateThreadEtc and attached to the VM, before any Java code can make a binder call;
//! 5b'. the process's SurfaceFlinger (`atl_composer::start`, feature `converter`): the compositor libgui looks up by name, created before any Java code runs and served by the process's service view (step 1b); its UI agent goes to the system process's registry; a process atld did not
//!      give the display property has none and starts without, saying so;
//! 5c'. `AndroidKeyStoreProvider.install()`, what zygote's preload did for every app (ZygoteInit.warmUpJcaProviders): the AndroidKeyStore JCA provider; fatal on an exception, as in zygote;
//! 5c. `ZygoteInit.zygoteInit(targetSdk, no disabled changes, [class, args...], boot class loader)` and the Runnable it returns (RuntimeInit.applicationInit -> `class.main(args)`), as zygote runs it; an app's class is android.app.ActivityThread with `seq=<startSeq>`.
//!
//! Zygote mode (`--zygote`) is app_process's `--zygote` start (frameworks/base/cmds/app_process app_main.cpp, AndroidRuntime::start): steps 0-1 and 3 only, so no thread exists before the first fork (ART PreZygoteFork needs exactly one);
//! the VM made with `-Xzygote` and the native bridge options without an ISA (the bridge loads before fork, each child initialises it for its ISA: ZygoteHooks postForkChild, patches/aosp/art 0008), libandroid_runtime around it (5a), 5c' (the lazy-preload zygote skips ZygoteInit.preload), the window module mapped (`ro.atl.ui=gtk`; load only, no thread),
//! then `ZygoteInit.main([class, args...])` as AndroidRuntime::start passes it. Each forked child runs the onZygoteInit hook (3') on ZygoteInit's child path, returns from main after its own, and ends as dalvikvm does.
//!
//! The library holds all of it, built as cdylib `libatl_app_runtime.so` with one C entry (`ffi::atl_app_main`); the executable (`src/main.rs`, feature `converter`) is its loader, `dlopen`ing it `RTLD_LOCAL`, so no AOSP object enters global scope and host objects loaded later
//! (the UI module) resolve among themselves. The executable needs a link no plain cargo build can make: DT_NEEDED on the converter's libsigchain ahead of libc, as the converter links dalvikvm's device variant, so `sigaction` / `signal` of every library loaded later, in either group,
//! bind to the loader's interposer, which forwards to libsigchain (then lets the native bridge wrap the new handler, loader.rs), and a game engine's or crash reporter's own SIGSEGV handler is chained behind ART's fault handler instead of replacing it. `xtask native` builds both (build.rs says how) and installs the library on the runtime library path (xtask packages.rs).
//! Boundary crate (JNI, `dlopen`): `unsafe` only in `ffi`.
#![deny(unsafe_code)]

mod args;
#[allow(unsafe_code)]
mod crash;
#[allow(unsafe_code)]
mod ffi;
mod installer;
mod log;
mod logdw;
mod package;
mod trace;

/// Generated by build.rs from the headers that declare what the launcher calls.
#[allow(
    dead_code,
    non_upper_case_globals,
    non_snake_case,
    non_camel_case_types
)]
mod generated {
    pub mod dlfcn {
        include!(concat!(env!("OUT_DIR"), "/dlfcn.rs"));
    }
    pub mod unistd {
        include!(concat!(env!("OUT_DIR"), "/unistd.rs"));
    }
    pub mod signal {
        include!(concat!(env!("OUT_DIR"), "/signal.rs"));
    }
    pub mod syscall {
        include!(concat!(env!("OUT_DIR"), "/syscall.rs"));
    }
    pub mod lib_names {
        include!(concat!(env!("OUT_DIR"), "/lib_names.rs"));
    }
    pub mod jni {
        include!(concat!(env!("OUT_DIR"), "/jni.rs"));
    }
    pub mod jni_invocation {
        include!(concat!(env!("OUT_DIR"), "/jni_invocation.rs"));
    }
    pub mod log {
        include!(concat!(env!("OUT_DIR"), "/log.rs"));
    }
    pub mod system_properties {
        include!(concat!(env!("OUT_DIR"), "/system_properties.rs"));
    }
    pub mod libdl_android {
        include!(concat!(env!("OUT_DIR"), "/libdl_android.rs"));
    }
    pub mod invoked_vm {
        include!(concat!(env!("OUT_DIR"), "/invoked_vm.rs"));
    }
    pub mod binder_process {
        include!(concat!(env!("OUT_DIR"), "/binder_process.rs"));
    }
}

use anyhow::{Context as _, Result, anyhow, bail};

/// The compositor's view of the VM: its threads attached, as a binder thread is, and the activity label lookup through the app's own PackageManager.
#[cfg(feature = "converter")]
struct VmServices(ffi::VmHandle);

#[cfg(feature = "converter")]
impl atl_composer::VmHost for VmServices {
    fn spawn(&self, name: &str, f: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
        self.0.spawn_attached(name, f)
    }

    fn activity_label(&self, package: &str, class: &str) -> Option<String> {
        use std::io::Write;
        match self
            .0
            .on_this_thread(|vm| vm.activity_label(package, class))
        {
            Ok(label) => label,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "atl-app-launcher: label of {package}/{class}: {e:#}"
                );
                None
            }
        }
    }
}

#[cfg(feature = "converter")]
use atl_composer::UiStart;

/// Without the converter's libraries there is no compositor, so no window to open.
#[cfg(not(feature = "converter"))]
enum UiStart {}

/// Step 5b'. The compositor lives as long as the process (its clock or deliver thread holds it); a start that fails is reported and the app starts without one, and waits at its first libgui call.
/// `window`: UI mode's window (step 1d), which the compositor shows.
#[cfg(feature = "converter")]
fn start_compositor(vm: ffi::VmHandle, window: Option<UiStart>) {
    use std::io::Write;
    if let Err(e) = atl_composer::start(std::sync::Arc::new(VmServices(vm)), window) {
        let _ = writeln!(std::io::stderr(), "atl-app-launcher: no compositor: {e}");
    }
}

#[cfg(not(feature = "converter"))]
fn start_compositor(_vm: ffi::VmHandle, _window: Option<UiStart>) {}

/// The line the hook writes first; the zygote gate counts it per child.
const ZYGOTE_INIT_LINE: &str = "atl-app-launcher: onZygoteInit";

/// The runtime's onZygoteInit (fw/base patch 0003 `InvokedRuntime`), reached from `ZygoteInit.zygoteInit` -> `nativeZygoteInit` in a zygote child (handleChildProc) and in app mode's step 5c alike,
/// on the main thread after AndroidRuntime's attach and before any app code: where AOSP starts a child's process threads (app_main.cpp AppRuntime::onZygoteInit: the binder thread pool).
/// Runs logdw (3') and, in a process with an [`AppProcess`], its threads ([`AppProcess::start`]).
extern "C" fn on_zygote_init() {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "{ZYGOTE_INIT_LINE} pid={}",
        std::process::id()
    );
    // the sandbox set it at the specialization, and nothing has raised a thread of this child yet
    atl_thread_tier::record_birth_nice();
    // before any app code, so the guest's liblog finds the socket on its first write
    if let Err(e) = logdw::start() {
        let _ = writeln!(
            std::io::stderr(),
            "atl-app-launcher: no {}: {e:#}; liblog writes from the native-bridge guest are lost",
            logdw::PATH
        );
    }
    let started = match ZYGOTE.get() {
        Some(zygote) => zygote.start_child(),
        None => APP.get().map_or(Ok(()), AppProcess::start),
    };
    if let Err(e) = started {
        let _ = writeln!(std::io::stderr(), "atl-app-launcher: {e:#}");
        // a hook has no result, and the app must not run without its services; as ProcessState aborts without a driver
        std::process::abort();
    }
}

/// What an app process's threads are started from (onZygoteInit): set before its ZygoteInit runs; a zygote has none.
static APP: std::sync::OnceLock<AppProcess> = std::sync::OnceLock::new();

/// The zygote's own state, kept for its children (each inherits it by the fork); unset in a process that is no zygote.
static ZYGOTE: std::sync::OnceLock<ZygoteProcess> = std::sync::OnceLock::new();

struct ZygoteProcess {
    rt: ffi::Runtime,
    vm: ffi::VmHandle,
    android: ffi::AndroidRuntime,
}

impl ZygoteProcess {
    /// A child's onZygoteInit: what app mode does before and at ZygoteInit, from the request's launcher options (broker `spawn_app`): step 1b, the target SDK, 1d (UI mode), 1c, 5b, 5b'.
    /// UI bring-up is asynchronous: the child starts atl-ui-start and the fast composer path before returning, but ActivityThread need not wait for the window or first placement.
    /// Services gate bindApplication on REGISTER, however long it takes.
    /// A 32-bit guest's process width is not answered here: Build is initialised before the fork, so such an app needs the second zygote (prefork plan P4).
    fn start_child(&self) -> Result<()> {
        let started = std::time::Instant::now();
        let Some(options) = self.android.zygote_child_launch() else {
            return Ok(());
        };
        let launch = args::parse(
            std::iter::once(std::ffi::OsString::from("atl-app-launcher")).chain(options),
        )
        .map_err(|e| anyhow!("launch section: {e}"))?;
        if let Some(isa) = launch.instruction_set.as_deref()
            && pointer_bits(isa) == Some(32)
        {
            bail!("{isa}: a 32-bit app in a 64-bit zygote");
        }
        install_service_view()?;
        self.rt.set_target_sdk(launch.target_sdk);
        let window = if self.rt.property(c"ro.atl.ui").as_deref() == Some("gtk") {
            open_window(&self.rt, started, false)
        } else {
            None
        };
        serve_media_services(&launch)?;
        self.android.start_thread_pool();
        start_compositor(self.vm, window);
        Ok(())
    }
}

struct AppProcess {
    launch: args::Launch,
    vm: ffi::VmHandle,
    android: ffi::AndroidRuntime,
    /// step 1d's, taken by the compositor
    window: std::sync::Mutex<Option<UiStart>>,
}

impl AppProcess {
    /// Steps 1c, 5b, 5b' in AppRuntime::onZygoteInit's place (app_main.cpp).
    /// The media services are AOSP's separate audioserver / mediaserver / media.extractor processes, in this process here: found by the same names.
    fn start(&self) -> Result<()> {
        serve_media_services(&self.launch)?;
        self.android.start_thread_pool();
        let window = self.window.lock().unwrap_or_else(|e| e.into_inner()).take();
        start_compositor(self.vm, window);
        Ok(())
    }
}

/// AndroidRuntime (5a) around `vm` with the onZygoteInit hook, or without it under `--break-zygote-init-hook`; the loaded runtime for 5b.
fn attach_runtime(launch: &args::Launch, vm: &ffi::Vm) -> Result<ffi::AndroidRuntime> {
    let hook: Option<unsafe extern "C" fn()> =
        (!launch.break_zygote_init_hook).then_some(on_zygote_init as unsafe extern "C" fn());
    let android = ffi::AndroidRuntime::load()?;
    android.attach(vm, hook)?;
    Ok(android)
}

/// How long step 1d waits for the starting window's first paint before ART boots anyway: the desktop maps and paints a new toplevel within a few frames,
/// so this bounds only a desktop that never maps it (a hidden workspace), which must not delay the app's start by more than a blink. Not an Android value: AOSP's system_server draws the splash in another process.
#[cfg(feature = "converter")]
const SPLASH_PAINT_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Step 1d. UI mode starts `atl-ui-start` before ART; that worker attaches the toolkit and opens the Task's starting window. Main prepares the Looper/liveness poster first and waits up to `SPLASH_PAINT_WAIT` for first paint.
/// The worker later installs the process and waits for placement before REGISTER; if paint is slow, ART proceeds while bring-up continues.
/// A process with no Task, or a window that fails to open, gets none (said on stderr) and runs as headless.
#[cfg(feature = "converter")]
fn open_window(
    rt: &ffi::Runtime,
    started: std::time::Instant,
    wait_painted: bool,
) -> Option<UiStart> {
    use std::io::Write;
    let opened = atl_composer::open_window(started, || {
        let name = std::ffi::CString::new(atl_gralloc::node::RENDER_NODE_PROPERTY)
            .map_err(|error| error.to_string())?;
        start_ui(rt.property(&name)).map_err(|error| format!("{error:#}"))
    })
    .map_err(|error| anyhow!(error));
    let window = match opened {
        Ok(Some(window)) => window,
        Ok(None) => return None,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "atl-app-launcher: no UI mode: {e:#}");
            return None;
        }
    };
    if wait_painted && !window.wait_painted(SPLASH_PAINT_WAIT) {
        let _ = writeln!(
            std::io::stderr(),
            "splash: not painted within {} ms; ART boots",
            SPLASH_PAINT_WAIT.as_millis()
        );
    }
    Some(window)
}

#[cfg(not(feature = "converter"))]
fn open_window(
    _rt: &ffi::Runtime,
    _started: std::time::Instant,
    _wait_painted: bool,
) -> Option<UiStart> {
    None
}

/// Step 1b. The process's view of servicemanager (atl-service-view), before `JNI_CreateJavaVM`: nothing has called libbinder's `defaultServiceManager()` yet (the launcher reaches libbinder only from step 5b on),
/// and libbinder aborts if the view comes after it. Every process gets it; one that never asks for a service never opens the driver.
#[cfg(feature = "converter")]
fn install_service_view() -> Result<()> {
    atl_service_view::install().map_err(|e| anyhow!(e))
}

#[cfg(not(feature = "converter"))]
fn install_service_view() -> Result<()> {
    Ok(())
}

/// Step 1c. The media services this process serves through the view, right after it is installed, found by name in-process: AudioFlinger and AudioPolicyService (atl-audioflinger, `media.audio_flinger` / `media.audio_policy`), the Codec2 store (atl-codec-store, `IComponentStore/default`, which AOSP's Codec2 client walks to) and the resource manager (atl-resource-manager, `media.resource_manager`, which MediaCodec waits for), the extractor service (atl-media-extractors, `media.extractor`, which MediaPlayer's setDataSource waits for; made here at launch, since its constructor loads the plugins that the in-process MediaExtractorFactory reads; skipped under `--no-media-extractor-service`, the extractor gate's break), and the media player service (atl-media-player, `media.player`, which MediaPlayer's native calls wait for; skipped under `--no-media-player-service`, the media player gate's break).
/// The PCM output opens on its first use (atl-audioflinger), so the audio server is named here only: an unreachable server does not fail the launch. The server is atld's grant (`--pipewire-socket`), the stream's app atld's `--package`.
#[cfg(feature = "converter")]
fn serve_media_services(launch: &args::Launch) -> Result<()> {
    tracing::info!("{}", atl_thread_tier::describe(atl_thread_tier::granted()));
    if !launch.no_audio_service {
        // the stream carries the app's desktop identity (its window's app_id)
        let id = launch
            .package
            .as_deref()
            .map(atl_platform_types::app_id)
            .transpose()?;
        let identity = id
            .as_deref()
            .map(|id| atl_platform_ui::audio::StreamIdentity { id });
        atl_audioflinger::serve(
            launch.pipewire_socket.as_deref(),
            identity,
            atl_audioflinger::Options {
                break_cblk: launch.break_cblk,
                break_mix: launch.break_mix,
            },
        )
        .map_err(|e| anyhow!(e))?;
    }
    atl_codec_store::serve().map_err(|e| anyhow!(e))?;
    atl_resource_manager::serve().map_err(|e| anyhow!(e))?;
    if !launch.no_media_extractor_service {
        atl_media_extractors::serve().map_err(|e| anyhow!(e))?;
    }
    if !launch.no_media_player_service {
        atl_media_player::serve().map_err(|e| anyhow!(e))?;
    }
    Ok(())
}

#[cfg(not(feature = "converter"))]
fn serve_media_services(_launch: &args::Launch) -> Result<()> {
    Ok(())
}

/// Step 5b''. UI mode (`ro.atl.ui=gtk`, atld `--ui gtk`): the main thread prepares its Looper before Java (its MessageQueue adopts it; the liveness poster needs it now).
/// `atl-ui-start` attaches the toolkit and runs GTK's main loop on the display thread. The liveness poster targets the main Looper: the toolkit answers a compositor ping only after a main Looper pass (D3), so a blocked main thread answers none.
/// `gralloc_node`: the run's node (`ro.atl.gpu.render_node`), whose device number every presented buffer must carry; unset: no gralloc, the window refuses every buffer.
#[cfg_attr(not(feature = "converter"), allow(dead_code))]
fn start_ui(
    gralloc_node: Option<String>,
) -> Result<(
    Box<dyn atl_platform_ui::LooperPoster>,
    Option<atl_platform_ui::DeviceNumber>,
)> {
    let device = gralloc_node
        .map(|n| {
            atl_gralloc::node::device_number(std::path::Path::new(&n))
                .with_context(|| format!("gralloc node {n}"))
        })
        .transpose()?;
    let main_looper = atl_looper::LooperApi::load()?.prepare_looper()?;
    let liveness = atl_looper::Poster::attach(&main_looper)?;
    Ok((Box::new(MainPoster(liveness)), device))
}

/// The main thread's `post` executor as the platform's liveness poster: the toolkit's liveness token runs in the main Looper's poll, as AOSP's input events do.
struct MainPoster(atl_looper::Poster);

impl atl_platform_ui::LooperPoster for MainPoster {
    fn post(&self, f: Box<dyn FnOnce() + Send>) {
        self.0.post(f);
    }
}

/// AndroidRuntime::startVm's NativeBridge option from `ro.dalvik.vm.native.bridge` (unset, empty or "0": none), plus `-Xforce-nb-testing`: a non-zygote ART unloads the bridge unless forced
/// (runtime.cc `InitNonZygoteOrPostFork` action kUnload), and our app processes are not zygote forks; bridge 1 runs same-ISA bionic code through it (bridge-1 plan section 2, R4).
/// With `isa` (`--instruction-set`, every app process) also `-Xnative-bridge-isa:<isa>` (patches/aosp/art 0003), host ISA included: ART hands it to the bridge's `initialize`, which picks identity or a
/// translator, the one route the app's ISA takes. No bridge: no option (ART would refuse a foreign ISA with nothing to run it).
/// A 32-bit ISA also gets `-Xopaque-jni-ids:true`: method and field ids become small indices (ART `JniIdType::kIndices`) instead of 64-bit `ArtMethod*` / `ArtField*`, so the guest's 32-bit word holds them; ART fixes the id type at VM creation, before any app code. 64-bit apps keep ART's default, as AOSP's.
fn native_bridge_options(property: Option<String>, isa: Option<&str>) -> Vec<std::ffi::CString> {
    match property {
        Some(lib) if !lib.is_empty() && lib != "0" => [
            format!("-XX:NativeBridge={lib}"),
            "-Xforce-nb-testing".to_owned(),
        ]
        .into_iter()
        .chain(isa.map(|isa| format!("-Xnative-bridge-isa:{isa}")))
        .chain((isa.and_then(pointer_bits) == Some(32)).then(|| "-Xopaque-jni-ids:true".to_owned()))
        .filter_map(|o| std::ffi::CString::new(o).ok())
        .collect(),
        _ => Vec::new(),
    }
}

include!(concat!(env!("OUT_DIR"), "/isa_pointer_bits.rs"));

/// The pointer width of ART instruction set `isa` (arches.toml `pointer_bits`), None for an ISA no row names.
fn pointer_bits(isa: &str) -> Option<u32> {
    ISA_POINTER_BITS
        .iter()
        .find(|(name, _)| *name == isa)
        .map(|&(_, bits)| bits)
}

/// Steps 0 and 1: the signal setup bionic makes, ART's functions, and the refusal to start without a property area. Every process this library runs (app, installer) starts so.
fn load_runtime() -> Result<ffi::Runtime> {
    ffi::block_runtime_signals()?;
    ffi::install_signal_stack()?;
    ffi::install_crash_handler()?;
    let rt = ffi::Runtime::load()?;
    if !rt.has_property_area() {
        bail!(
            "no system property area: neither ${} nor /dev/__properties__ is a bionic property area (the broker or the harness writes one; atl-property-service)",
            atl_android_paths::PROPERTY_AREA_ENV
        );
    }
    Ok(rt)
}

/// A failure is reported and left to each child, which loads it again and says why it has no UI mode.
fn preload_window_module() {
    use std::io::Write;
    let started = std::time::Instant::now();
    let line = match atl_platform_ui::preload_module() {
        Ok(path) => format!(
            "window module preloaded in {} ms: {path}",
            started.elapsed().as_millis()
        ),
        Err(e) => format!("window module not preloaded: {e}"),
    };
    let _ = writeln!(std::io::stderr(), "atl-app-launcher: {line}");
}

/// Zygote mode (module doc).
fn run_zygote(launch: &args::Launch, rt: ffi::Runtime) -> Result<i32> {
    // the zygote's own /proc (prefork plan S3 zygote profile): its pid namespace's, other apps' entries hidden; mounted here, not by the launcher, so /proc/sys is writable where each child's specialization writes
    {
        use rustix::mount::MountFlags;
        rustix::mount::mount(
            "proc",
            "/proc",
            "proc",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"hidepid=invisible",
        )
        .context(
            "mounting the zygote's /proc (the zygote runs in its own user and pid namespace)",
        )?;
    }
    if launch.break_thread_before_fork {
        std::thread::Builder::new()
            .name("break-fork".into())
            .spawn(|| {
                loop {
                    std::thread::park();
                }
            })
            .context("starting the break thread")?;
    }
    let mut vm_options = launch.vm_options.clone();
    vm_options.push(c"-Xzygote".to_owned());
    vm_options.extend(native_bridge_options(
        rt.property(c"ro.dalvik.vm.native.bridge"),
        None,
    ));
    let vm = rt.create_vm(&vm_options)?;
    rt.install_logger();
    let Some(class) = &launch.class else {
        bail!("Class name required");
    };
    let android = attach_runtime(launch, &vm)?;
    // the lazy-preload zygote's share of ZygoteInit.preload (5c'), inherited by every child as on AOSP
    vm.install_keystore_provider().map_err(|e| anyhow!(e))?;
    // preloadSharedLibraries / maybePreloadGraphicsDriver (ZygoteInit.java): map the window module before the first fork, as an app has its libraries from AOSP's preload
    if !launch.break_no_preload && rt.property(c"ro.atl.ui").as_deref() == Some("gtk") {
        preload_window_module();
    }
    ZYGOTE.get_or_init(|| ZygoteProcess {
        rt,
        vm: vm.handle(),
        android,
    });
    // AndroidRuntime::start: the class name is main's first argument (ZygoteInit.main reads options from index 1)
    let args: Vec<std::ffi::CString> = std::iter::once(std::ffi::CString::new(class.as_str())?)
        .chain(launch.args.iter().cloned())
        .collect();
    let rc = vm.run_main(class, &args);
    vm.shut_down()?;
    Ok(rc)
}

fn run(argv: Vec<std::ffi::OsString>) -> Result<i32> {
    let started = std::time::Instant::now();
    let launch = args::parse(argv).map_err(|e| anyhow!(e))?;
    let rt = load_runtime()?;
    if launch.zygote {
        return run_zygote(&launch, rt);
    }
    install_service_view()?;
    if !launch.app {
        // no ZygoteInit runs, so no onZygoteInit
        serve_media_services(&launch)?;
    }
    // Start the UI worker before ART and wait at most 500 ms for its first paint; onZygoteInit hands it composer parts later.
    let window = if launch.app && rt.property(c"ro.atl.ui").as_deref() == Some("gtk") {
        open_window(&rt, started, true)
    } else {
        None
    };
    let mut vm_options = launch.vm_options.clone();
    if launch.app {
        vm_options.extend(native_bridge_options(
            rt.property(c"ro.dalvik.vm.native.bridge"),
            launch.instruction_set.as_deref(),
        ));
    }
    let vm = rt.create_vm(&vm_options)?;
    rt.install_logger();
    rt.set_target_sdk(launch.target_sdk);
    let Some(class) = launch.class.clone() else {
        bail!("Class name required");
    };
    let rc = if launch.app {
        // before AndroidRuntime's attach, which initialises Build (measured: after it, CPU_ABI came from the 64-bit list)
        if let Some(isa) = launch.instruction_set.as_deref() {
            vm.answer_process_width(isa)?;
        }
        let android = attach_runtime(&launch, &vm)?;
        let app = APP.get_or_init(|| AppProcess {
            launch,
            vm: vm.handle(),
            android,
            window: std::sync::Mutex::new(window),
        });
        vm.run_zygote_init(app.launch.target_sdk, &class, &app.launch.args)
    } else {
        vm.run_main(&class, &launch.args)
    };
    vm.shut_down()?;
    Ok(rc)
}

/// The launcher's whole run, from the process's arguments to its exit status (`ffi::atl_app_main`, the C entry).
fn main(argv: Vec<std::ffi::OsString>) -> i32 {
    trace::install();
    match run(argv) {
        Ok(rc) => rc,
        Err(e) => {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "atl-app-launcher: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod nb_tests {
    use super::native_bridge_options;

    #[test]
    fn native_bridge_option_follows_the_property() {
        let o = native_bridge_options(Some("libx.so".into()), None);
        assert_eq!(
            o,
            [
                c"-XX:NativeBridge=libx.so".to_owned(),
                c"-Xforce-nb-testing".to_owned()
            ]
        );
        let o = native_bridge_options(Some("libx.so".into()), Some("arm64"));
        assert_eq!(o.last().unwrap().as_c_str(), c"-Xnative-bridge-isa:arm64");
        assert_eq!(o.len(), 3);
        // arches.toml: arm and x86 are the 32-bit rows
        for isa in ["arm", "x86"] {
            let o = native_bridge_options(Some("libx.so".into()), Some(isa));
            assert_eq!(o.last().unwrap().as_c_str(), c"-Xopaque-jni-ids:true");
            assert_eq!(o.len(), 4, "{isa}");
        }
        assert!(native_bridge_options(Some("0".into()), Some("arm64")).is_empty());
        assert!(native_bridge_options(Some(String::new()), None).is_empty());
        assert!(native_bridge_options(None, Some("x86_64")).is_empty());
    }
}
