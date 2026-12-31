// SPDX-License-Identifier: AGPL-3.0-or-later
//! Starting the compositor of an app process: its two service objects are served under AOSP's names by the process's service view (atl-service-view; libgui looks them up there), and its UI agent (ui_agent.rs)
//! goes to the registry in the system process (atl_services_types::compositor_registry has the protocol). The display comes from the registry (GET_DISPLAY) before the compositor is made; the rest of
//! the process's environment from its own property area, as atld wrote it.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use atl_services_types::compositor_registry::{
    DESCRIPTOR, DESKTOP_INPUT_PROPERTY, DesktopInput, GET_DISPLAY, KEY_MAP, OVERLAY_PROPERTY,
    OverlayMode, POINTER_PROPERTY, REGISTER, SENSOR_STATUS, SERVICE, SURFACE_FLINGER,
    SURFACE_FLINGER_AIDL, SensorStatus, Splash, TASK_HANDLE, TASK_INFO, USAGE,
    decode_sensor_status,
};
use atl_services_types::display_model::{DENSITY_DEFAULT, DisplayModel};
use atl_services_types::usage::Report;
use binder::binder_impl::{Binder, BorrowedParcel, IBinderInternal, TransactionCode};
use binder::{Interface, SpIBinder, StatusCode, Strong, declare_binder_interface};

use atl_compositor::model::CompositorConfig;
use atl_platform_ui::{
    DisplayInvoker, LooperPoster, PhysSize, PlatformUi, Scale, Ui, WindowAttributes,
};

use crate::host::{Composer, ComposerConfig, Presenter, VmHost};
use crate::input::{self, InputSender, Message};
use crate::outbox::Outbox;
use crate::sink::{FirstFrame, ReportSink};
use crate::task_reports::TaskReports;
use crate::ui_window::OpenWindow;
use crate::{service, surface_flinger, ui_agent, ui_window};

/// How long the registry may be missing. atld starts an app process only after the services printed `services: ready`, which follows the registry's addService, so this covers a slow machine, not a race.
const REGISTRY_WAIT: Duration = Duration::from_secs(5);
// Deliberate breaks (a gate failing on purpose) are cargo features `break-<name>` (Cargo.toml), compiled in only by the harness's faulted launcher build (xtask packages.rs `bin_with_breaks`); shipped builds enable none (check source rule env-reads).
/// How often the registry is looked up while it is missing.
const REGISTRY_POLL: Duration = Duration::from_millis(50);

pub(crate) trait IRegistry: Interface {}

declare_binder_interface! {
    IRegistry[DESCRIPTOR] {
        native: BnRegistry(on_transact),
        proxy: BpRegistry,
    }
}

/// The registry lives in the system process; this side only calls it.
fn on_transact(
    _: &dyn IRegistry,
    code: TransactionCode,
    _: &BorrowedParcel<'_>,
    _: &mut BorrowedParcel<'_>,
) -> Result<(), StatusCode> {
    atl_diag::unknown_code("IRegistry", code);
    Err(StatusCode::UNKNOWN_TRANSACTION)
}

impl IRegistry for BpRegistry {}
impl IRegistry for Binder<BnRegistry> {}

/// A system property of the process: None when unset or empty.
fn optional_property(name: &str) -> Result<Option<String>, String> {
    rustutils::system_properties::read(name)
        .map(|v| v.filter(|v| !v.is_empty()))
        .map_err(|e| format!("reading {name}: {e}"))
}

fn registry() -> Result<Strong<dyn IRegistry>, String> {
    let deadline = std::time::Instant::now() + REGISTRY_WAIT;
    loop {
        if let Some(binder) = binder::check_service(SERVICE) {
            return binder
                .into_interface()
                .map_err(|e| format!("{SERVICE}: not the registry: {e}"));
        }
        if std::time::Instant::now() > deadline {
            return Err(format!("{SERVICE}: not registered after {REGISTRY_WAIT:?}"));
        }
        std::thread::sleep(REGISTRY_POLL);
    }
}

/// The GET_DISPLAY transaction: the display the services answer with now (compositor_registry.rs), the one owner; a process started after a monitor change starts on the changed display.
fn display() -> Result<DisplayModel, String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let data = binder.prepare_transact().map_err(|e| e.to_string())?;
    let reply = binder
        .submit_transact(GET_DISPLAY, data, 0)
        .map_err(|e| format!("get display: {e}"))?;
    let arg: String = reply.read().map_err(|e| format!("get display: {e}"))?;
    // break `stale-display`: the answer is dropped for a fixed start value, as a display pushed at atld's start was
    if cfg!(feature = "break-stale-display") {
        return Ok(DisplayModel::default());
    }
    DisplayModel::parse_arg(&arg)
}

/// The SENSOR_STATUS transaction: the sensor service's sensors now (compositor_registry.rs), for the debug overlay.
pub(crate) fn sensor_status() -> Result<Vec<SensorStatus>, String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let data = binder.prepare_transact().map_err(|e| e.to_string())?;
    let reply = binder
        .submit_transact(SENSOR_STATUS, data, 0)
        .map_err(|e| format!("sensor status: {e}"))?;
    let arg: String = reply.read().map_err(|e| format!("sensor status: {e}"))?;
    decode_sensor_status(&arg)
}

/// The USAGE transaction: the run's use as this app sees it (compositor_registry.rs), for the debug overlay; None before atld's first reading.
pub(crate) fn usage() -> Result<Option<Report>, String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let data = binder.prepare_transact().map_err(|e| e.to_string())?;
    let reply = binder
        .submit_transact(USAGE, data, 0)
        .map_err(|e| format!("usage: {e}"))?;
    let json: String = reply.read().map_err(|e| format!("usage: {e}"))?;
    Report::parse(&json)
}

/// The Task a window opens for: what TASK_INFO answers for the launch Task, with the starting window to show.
pub struct TaskSpec {
    /// the Task's number (tasks.rs TaskId::raw): the window's layer stack, input and reports are keyed by it
    pub task: i32,
    /// the opening size, physical px at `scale`
    pub size: PhysSize,
    pub scale: Scale,
    /// the services hold the display certain (TASK_INFO): no window can report another configuration
    pub certain: bool,
    /// the Task's package: the window's app id and first title
    pub package: String,
    pub splash: Option<Splash>,
    /// the exported handle of the toplevel this window is a child of (another process shows the Task: OPEN_TASK of a callee); None: a window of its own
    pub parent: Option<String>,
    /// shown at its open (the launch window), or at its Task's first content (OPEN_TASK)
    pub showing: ui_window::Showing,
}

/// The launch Task's background bring-up, with an app-mode splash wait shared with the launcher.
pub struct UiStart {
    kind: StartKind,
    painted: Arc<crate::ui_window::PaintedFlag>,
}

/// UI mode at the process's start: a launch window's bring-up thread takes the parts, or the process has no Task and UI mode waits for its first OPEN_TASK ([`Dormant`]).
enum StartKind {
    Window {
        to_start: mpsc::Sender<Handoff>,
        /// TASK_INFO answered certain: register before the window is up. The launch Task
        certain: Option<i32>,
    },
    Dormant(Dormant),
}

/// What UI mode needs of the main thread's start, kept until the process shows its first window: the toolkit attaches then (UI agent OPEN_TASK), on the thread that opens it.
pub(crate) struct Dormant {
    liveness: Box<dyn LooperPoster>,
    buffer_device: Option<atl_platform_ui::DeviceNumber>,
}

/// The process's UI mode, served by its UI agent: headless (no UI mode, or the toolkit failed), waiting for its first window, the launch window still coming up (registered before it: the display
/// is certain), or UI with the shared parts made.
pub(crate) enum UiMode<P = Process> {
    Headless,
    Dormant(Dormant),
    /// the Tasks whose windows were added meanwhile, replayed into their reports at [`UiShared::publish_with`]
    Starting(Vec<i32>),
    Ready(Arc<P>),
}

/// [`UiMode`] as the UI agent's binder threads share it. `P`: [`Process`], or a test's stand-in.
///
/// atl-ui-start holds no lock of ours while it brings the window up: it may wait there for the dynamic loader's lock, held by an app thread.
pub(crate) struct UiShared<P = Process> {
    mode: Mutex<UiMode<P>>,
    /// notified when [`UiMode::Starting`] ends
    started: Condvar,
}

impl<P> UiShared<P> {
    pub(crate) fn new(mode: UiMode<P>) -> Arc<Self> {
        Arc::new(UiShared {
            mode: Mutex::new(mode),
            started: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, UiMode<P>> {
        self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The mode once the launch window is up or has failed: a call on a window that is not installed yet would be lost.
    fn lock_started(&self) -> MutexGuard<'_, UiMode<P>> {
        // break `starting-answers-none`: a call during the bring-up finds no UI
        if cfg!(feature = "break-starting-answers-none") {
            return self.lock();
        }
        self.started
            .wait_while(self.lock(), |m| matches!(m, UiMode::Starting(_)))
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The process's shared UI parts when they exist, waiting out [`UiMode::Starting`].
    pub(crate) fn ready(&self) -> Option<Arc<P>> {
        match &*self.lock_started() {
            UiMode::Ready(p) => Some(Arc::clone(p)),
            _ => None,
        }
    }

    /// Ends [`UiMode::Starting`] with `parts` (None: the bring-up failed, headless), `added` hearing of each window added meanwhile. Any other mode stays.
    fn publish_with(&self, parts: Option<Arc<P>>, added: impl Fn(&P, i32)) {
        let mut mode = self.lock();
        let UiMode::Starting(tasks) = &*mode else {
            return;
        };
        *mode = match parts {
            Some(p) => {
                tasks.iter().for_each(|&task| added(&p, task));
                UiMode::Ready(p)
            }
            None => UiMode::Headless,
        };
        self.started.notify_all();
    }
}

impl UiShared {
    /// A window of Task `task` was added: its reports hear of it, at once or when they exist. Never waits.
    pub(crate) fn window_added(&self, task: i32) {
        let process = match &mut *self.lock() {
            UiMode::Starting(tasks) => return tasks.push(task),
            UiMode::Ready(p) => Arc::clone(p),
            _ => return,
        };
        process.window_added(task);
    }

    /// A first window is coming: a dormant compositor switches to UI mode now (its ticks publish into mailboxes, [`Composer::enter_ui_mode`]), on the caller's thread. False: headless.
    pub(crate) fn enter(&self, composer: &Composer) -> bool {
        match &*self.lock() {
            UiMode::Headless => false,
            UiMode::Dormant(_) => {
                composer.enter_ui_mode();
                true
            }
            UiMode::Starting(_) | UiMode::Ready(_) => true,
        }
    }

    /// The shared UI parts, made on first use (the toolkit attaches, the outbox and input method start); the calls of several windows wait on the one that makes them. A failed attach leaves the process headless.
    pub(crate) fn process(
        &self,
        host: &dyn VmHost,
        composer: &Arc<Composer>,
        input: &InputSender<Message>,
    ) -> Result<Arc<Process>, String> {
        let mut mode = self.lock_started();
        match std::mem::replace(&mut *mode, UiMode::Headless) {
            UiMode::Ready(p) => {
                *mode = UiMode::Ready(Arc::clone(&p));
                Ok(p)
            }
            UiMode::Dormant(d) => {
                let toolkit = Arc::new(
                    PlatformUi::attach(d.liveness, d.buffer_device)
                        .map_err(|e| format!("ui toolkit attach: {e}"))?,
                );
                let process = shared_parts(host, composer, input, toolkit)?;
                *mode = UiMode::Ready(Arc::clone(&process));
                Ok(process)
            }
            UiMode::Headless | UiMode::Starting(_) => Err("headless: no UI mode".to_owned()),
        }
    }
}

/// The parts every Task window of a UI-mode process shares, around the attached `toolkit`.
fn shared_parts(
    host: &dyn VmHost,
    composer: &Arc<Composer>,
    input: &InputSender<Message>,
    toolkit: Arc<PlatformUi>,
) -> Result<Arc<Process>, String> {
    let outbox: Arc<dyn LooperPoster> = Arc::new(Outbox::spawn(host)?);
    // the display thread composes and hands over every frame: on the frame chain from the attach
    toolkit
        .invoker()
        .invoke(Box::new(atl_thread_tier::join_frame_chain));
    let input_method = atl_ime::new_binder(Arc::new(toolkit.invoker()), Arc::clone(&outbox));
    Ok(Arc::new(Process {
        composer: Arc::clone(composer),
        input: input.clone(),
        outbox,
        input_method,
        toolkit,
        reports: Mutex::default(),
    }))
}

/// TASK_HANDLE: the xdg-foreign handle of Task `task`'s window (None: none), the answer to the UI agent's EXPORT_TASK (compositor_registry.rs).
pub(crate) fn task_handle(task: i32, handle: Option<&str>) -> Result<(), String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let mut data = binder.prepare_transact().map_err(|e| e.to_string())?;
    data.write(&task).map_err(|e| e.to_string())?;
    data.write(&handle).map_err(|e| e.to_string())?;
    binder
        .submit_transact(TASK_HANDLE, data, 0)
        .map_err(|e| format!("task handle: {e}"))?;
    Ok(())
}

impl UiStart {
    /// Waits up to `timeout` for the launch window's first paint or an open failure.
    pub fn wait_painted(&self, timeout: Duration) -> bool {
        self.painted.wait(timeout)
    }
}

/// What every Task window of a UI-mode process shares, made once at the compositor's start: the compositor, the input thread's sender, the outbox (outbox.rs), the in-app input method and the toolkit
/// (kept attached for the process). Its windows' reports, by Task, so the UI agent reaches them.
pub struct Process {
    pub(crate) composer: Arc<Composer>,
    pub(crate) input: InputSender<Message>,
    pub(crate) outbox: Arc<dyn LooperPoster>,
    /// the app's IInputMethod (atl-ime), IMMS-lite binds it (UI agent INPUT_METHOD)
    pub(crate) input_method: SpIBinder,
    toolkit: Arc<PlatformUi>,
    reports: Mutex<BTreeMap<i32, Arc<TaskReports>>>,
}

impl Process {
    /// The toolkit every Task window of the process opens on ([`open`]).
    pub fn toolkit(&self) -> &Arc<PlatformUi> {
        &self.toolkit
    }

    /// A window of Task `task` was added (UI agent WINDOW_SURFACE or INPUT_SERVER): its reports hear of it. A Task with no window brought up has none.
    pub(crate) fn window_added(&self, task: i32) {
        let reports = self
            .reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&task)
            .cloned();
        if let Some(reports) = reports {
            reports.window_added();
        }
    }

    /// Task task's window closed (ui_window close_task): its reports go.
    pub(crate) fn task_closed(&self, task: i32) {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task);
    }
}

/// Physical pixels per desktop logical pixel at `dpi`: 1 dp is 1 logical pixel. The one conversion (a per-app density multiplier would divide here).
pub(crate) fn window_scale(dpi: i32) -> Option<Scale> {
    Scale::new(f64::from(dpi) / f64::from(DENSITY_DEFAULT))
}

/// The TASK_INFO transaction: the size this process's window opens at, its scale, its Task's package, number and splash. None for a process with no Task (empty package). With a Task the size and the number must be positive.
fn task_info() -> Result<Option<TaskSpec>, String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let data = binder.prepare_transact().map_err(|e| e.to_string())?;
    let reply = binder
        .submit_transact(TASK_INFO, data, 0)
        .map_err(|e| format!("task info: {e}"))?;
    let width: i32 = reply.read().map_err(|e| format!("task info width: {e}"))?;
    let height: i32 = reply.read().map_err(|e| format!("task info height: {e}"))?;
    let dpi: i32 = reply.read().map_err(|e| format!("task info dpi: {e}"))?;
    let package: String = reply
        .read()
        .map_err(|e| format!("task info package: {e}"))?;
    let task: i32 = reply.read().map_err(|e| format!("task info task: {e}"))?;
    let certain: bool = reply
        .read()
        .map_err(|e| format!("task info certain: {e}"))?;
    if package.is_empty() {
        return Ok(None);
    }
    let splash = (|| -> Result<_, StatusCode> {
        if !reply.read::<bool>()? {
            return Ok(None);
        }
        let background: i32 = reply.read()?;
        Ok(Some(Splash {
            background: background as u32,
            icon_dp: reply.read()?,
            icon: reply.read()?,
        }))
    })()
    .map_err(|e| format!("task info splash: {e}"))?;
    let side = |v: i32| u32::try_from(v).ok().filter(|v| *v > 0);
    match (side(width), side(height), window_scale(dpi)) {
        (Some(width), Some(height), Some(scale)) if task > 0 => Ok(Some(TaskSpec {
            task,
            size: PhysSize { width, height },
            scale,
            certain,
            package,
            splash,
            parent: None,
            showing: ui_window::Showing::AtOpen,
        })),
        _ => Err(format!(
            "task info task {task} {width}x{height} at {dpi} dpi: not a Task and size"
        )),
    }
}

/// The KEY_MAP transaction: input device `device_id`'s key map in Parcel form, as the input service serves it (compositor_registry.rs KEY_MAP); empty for an unknown device.
pub(crate) fn key_map(device_id: i32) -> Result<Vec<u8>, String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let mut data = binder.prepare_transact().map_err(|e| e.to_string())?;
    data.write(&device_id).map_err(|e| e.to_string())?;
    let reply = binder
        .submit_transact(KEY_MAP, data, 0)
        .map_err(|e| format!("key map {device_id}: {e}"))?;
    reply
        .read()
        .map_err(|e| format!("key map {device_id}: {e}"))
}

/// The REGISTER transaction: the UI agent, then the compositor (GET_COMPOSER hands it to the shell).
fn register(ui_agent: &SpIBinder, composer: &SpIBinder) -> Result<(), String> {
    let proxy = registry()?;
    let binder = proxy.as_binder();
    let mut data = binder.prepare_transact().map_err(|e| e.to_string())?;
    data.write(ui_agent).map_err(|e| e.to_string())?;
    data.write(composer).map_err(|e| e.to_string())?;
    binder
        .submit_transact(REGISTER, data, 0)
        .map_err(|e| format!("register: {e}"))?;
    Ok(())
}

/// Starts UI bring-up after main-thread TASK_INFO and Looper preparation; toolkit attach and open run on `atl-ui-start`.
pub fn open_window(
    started: Instant,
    prepare_ui: impl FnOnce() -> Result<
        (Box<dyn LooperPoster>, Option<atl_platform_ui::DeviceNumber>),
        String,
    >,
) -> Result<Option<UiStart>, String> {
    let spec = task_info()?;
    let (liveness, buffer_device) = prepare_ui()?;
    let painted = Arc::new(crate::ui_window::PaintedFlag::new());
    let Some(spec) = spec else {
        // no Task at the start (a callee of another package, a provider's process): UI mode waits for its first OPEN_TASK, the toolkit attaches then. The Looper and liveness poster are ready now, before Java
        painted.set();
        return Ok(Some(UiStart {
            kind: StartKind::Dormant(Dormant {
                liveness,
                buffer_device,
            }),
            painted,
        }));
    };
    // break `display-always-certain`: TASK_INFO's answer is ignored, so an app off atld's start monitor binds there and relaunches; break `always-wait-settled`: REGISTER always waits for the window
    let certain = ((spec.certain || cfg!(feature = "break-display-always-certain"))
        && !cfg!(feature = "break-always-wait-settled"))
    .then_some(spec.task);
    let thread_painted = Arc::clone(&painted);
    let (to_start, handoff) = mpsc::channel();
    std::thread::Builder::new()
        .name("atl-ui-start".to_owned())
        .spawn(move || {
            let opened = match PlatformUi::attach(liveness, buffer_device) {
                Ok(ui) => open(&Arc::new(ui), spec, started, Arc::clone(&thread_painted)),
                Err(error) => Err(format!("ui toolkit attach: {error}")),
            };
            let opened = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    thread_painted.set();
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr(), "atl-app-launcher: no UI mode: {error}");
                    None
                }
            };
            let result = match handoff.recv() {
                Ok(Handoff::Unregistered(parts)) => {
                    finish(parts, opened.map_or(Start::Headless, Start::Window))
                }
                Ok(Handoff::Registered(starting)) => starting.complete(opened),
                Err(_) => return,
            };
            if let Err(error) = result {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "atl-app-launcher: no compositor: {error}"
                );
            }
        })
        .map_err(|error| format!("spawning atl-ui-start: {error}"))?;
    Ok(Some(UiStart {
        kind: StartKind::Window { to_start, certain },
        painted,
    }))
}

/// Opens the toplevel of Task `spec.task` on `ui`'s display thread (by `call`, from any app thread but that one), at its size, so its first bounds report changes nothing, with the app id named before
/// its first commit, showing its starting window. Nothing is wired to the compositor until [`bring_up`]. `started`: the origin of the `splash:` lines.
pub(crate) fn open(
    ui: &Arc<PlatformUi>,
    spec: TaskSpec,
    started: Instant,
    painted: Arc<crate::ui_window::PaintedFlag>,
) -> Result<Option<OpenWindow>, String> {
    // Titled by the package until the first activity's setTaskDescription (onApplyThemeResource, in its create) brings the task label (UI agent TASK_TITLE): resolving that needs the app's Java side.
    let attributes = WindowAttributes {
        title: spec.package.clone(),
        app_id: Some(atl_platform_types::app_id(&spec.package).map_err(|e| e.to_string())?),
        size: spec.size,
        scale: spec.scale,
        parent: spec.parent.clone(),
    };
    ui_window::open(
        Arc::clone(ui),
        spec.task,
        spec.showing,
        attributes,
        ui_window::Opening {
            splash: spec.splash,
            started,
            painted,
            first_size: spec.certain,
        },
    )
}

/// Installs the window `opened` in `process`: its Task's mailbox and reports, its session on the display thread, wired to the compositor (from here its scenes replace the starting window).
/// Blocks until installed on the display thread; runs on atl-ui-start, never on the display thread or outbox. Returns reports for wait_settled.
pub fn bring_up(process: &Arc<Process>, opened: OpenWindow) -> Result<Arc<TaskReports>, String> {
    let task = opened.task();
    let stack = crate::host::task_stack(task)
        .ok_or_else(|| format!("ui window: task {task} is no Task"))?;
    let mailbox = process
        .composer
        .mailbox(stack)
        .ok_or_else(|| "ui window: the composer has no mailboxes".to_owned())?;
    let reports = TaskReports::new(
        task,
        Arc::clone(&process.outbox),
        Arc::clone(&process.composer),
    );
    process
        .reports
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(task, Arc::clone(&reports));
    ui_window::install(
        opened,
        Arc::clone(process),
        stack,
        mailbox,
        Arc::clone(&reports),
    )?;
    Ok(reports)
}

/// Hands the fast process parts to the UI bring-up thread, or finishes inline when there is no launch Task. A certain display registers here first, so the app binds while the window comes up.
pub fn start(host: Arc<dyn VmHost>, window: Option<UiStart>) -> Result<Arc<Composer>, String> {
    let parts = prepare_start(host)?;
    let composer = Arc::clone(&parts.composer);
    match window.map(|w| w.kind) {
        Some(StartKind::Window { to_start, certain }) => {
            let handoff = if let Some(task) = certain {
                Handoff::Registered(register_starting(parts, task)?)
            } else {
                Handoff::Unregistered(parts)
            };
            if let Err(error) = to_start.send(handoff) {
                tracing::warn!(
                    "atl-composer: ui: bring-up thread ended before handoff; finishing without a window"
                );
                match error.0 {
                    Handoff::Unregistered(parts) => finish(parts, Start::Headless)?,
                    Handoff::Registered(starting) => starting.complete(None)?,
                }
            }
        }
        Some(StartKind::Dormant(dormant)) => finish(parts, Start::Dormant(dormant))?,
        None => finish(parts, Start::Headless)?,
    }
    Ok(composer)
}

/// What the main thread gives atl-ui-start: the parts to finish with, or (certain display) the registered process waiting for its window.
enum Handoff {
    Unregistered(StartParts),
    Registered(Starting),
}

/// A process registered with its UI agent in [`UiMode::Starting`]. Dropped without [`Starting::complete`] succeeding, it ends headless: no caller waits for good.
struct Starting {
    host: Arc<dyn VmHost>,
    composer: Arc<Composer>,
    input: InputSender<Message>,
    ui: Arc<UiShared>,
    /// the launch Task while no window of it is installed: the services hold its launch until a size, or none
    unsized_task: Option<i32>,
}

impl Starting {
    /// Brings `window` up (None: it did not open) and publishes the result. The window's monitor report waits for its placement (task_reports.rs); nothing else waits for it.
    fn complete(mut self, window: Option<OpenWindow>) -> Result<(), String> {
        let Some(window) = window else {
            return Ok(());
        };
        let (process, _) = install_window(&*self.host, &self.composer, &self.input, window)?;
        self.unsized_task = None;
        self.ui.publish_with(Some(process), Process::window_added);
        Ok(())
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.ui.publish_with(None, Process::window_added);
        if let Some(task) = self.unsized_task {
            crate::task_reports::send_first_size(task, None);
        }
    }
}

/// UI mode and REGISTER on the main thread, the window still coming up.
fn register_starting(parts: StartParts, task: i32) -> Result<Starting, String> {
    let StartParts {
        host,
        composer,
        input,
        registered_composer,
    } = parts;
    composer
        .start(&*host, Presenter::Window)
        .map_err(|e| format!("frame clock thread: {e}"))?;
    let starting = Starting {
        ui: UiShared::new(UiMode::Starting(Vec::new())),
        host,
        composer,
        input,
        unsized_task: Some(task),
    };
    tracing::info!("atl-composer: ui: display certain: registering before the window");
    let ui_agent = ui_agent::new_binder(
        Arc::clone(&starting.composer),
        starting.input.clone(),
        Arc::clone(&starting.ui),
        Arc::clone(&starting.host),
    );
    register(&ui_agent, &registered_composer)?;
    Ok(starting)
}

/// The shared parts around the launch window's toolkit, the window brought up in them.
fn install_window(
    host: &dyn VmHost,
    composer: &Arc<Composer>,
    input: &InputSender<Message>,
    window: OpenWindow,
) -> Result<(Arc<Process>, Arc<TaskReports>), String> {
    let toolkit = window
        .toolkit()
        .ok_or_else(|| "ui window: already installed".to_owned())?;
    let process = shared_parts(host, composer, input, toolkit)?;
    let reports = bring_up(&process, window)?;
    Ok((process, reports))
}

/// How [`finish`] starts the process's UI mode: with the launch window opened, waiting for the first window, or none.
enum Start {
    Window(OpenWindow),
    Dormant(Dormant),
    Headless,
}

struct StartParts {
    host: Arc<dyn VmHost>,
    composer: Arc<Composer>,
    input: InputSender<Message>,
    registered_composer: SpIBinder,
}

/// GET_DISPLAY, input, Composer::new, tilt and service-view names; no host-toolkit work.
fn prepare_start(host: Arc<dyn VmHost>) -> Result<StartParts, String> {
    // asked at this process's start, not atld's: a monitor report since then changed the services' display
    let display = display()?;
    // the gates read the start display here: task_reports logs only a later change (set_display)
    let start_arg = display.to_arg();
    tracing::info!("atl-composer: ui: display {}", start_arg);
    let script = match optional_property(POINTER_PROPERTY)? {
        Some(script) => input::parse_script(&script)?,
        None => Vec::new(),
    };
    // break `input-no-wake`: the input loop is never woken by a send (input::spawn): messages queue, and the loop sleeps through them
    let wake_enabled = !cfg!(feature = "break-input-no-wake");
    let desktop_input = match optional_property(DESKTOP_INPUT_PROPERTY)? {
        Some(arg) => DesktopInput::parse_arg(&arg)?,
        None => DesktopInput::default(),
    };
    let overlay = match optional_property(OVERLAY_PROPERTY)? {
        Some(arg) => arg.parse::<OverlayMode>()?,
        None => OverlayMode::default(),
    };
    let tilt = desktop_input
        .tilt
        .map(|config| Arc::new(crate::tilt::SharedTilt::new(config)));
    crate::overlay::init(overlay, tilt.clone());
    let input_tx = input::spawn(
        script,
        wake_enabled,
        tilt.clone(),
        desktop_input.mouse_touch,
    )?;
    let composer = Composer::new(ComposerConfig {
        display,
        compositor: CompositorConfig {
            // break `one-stack`: every root layer is in the oldest root's stack; break `z-order`: siblings ignore their z; break `queue`: no queued buffer is latched; break `handle-hold`: queued transactions do not keep their layers
            layer_stacks: !cfg!(feature = "break-one-stack"),
            z_order: !cfg!(feature = "break-z-order"),
            latch_buffers: !cfg!(feature = "break-queue"),
            hold_handles: !cfg!(feature = "break-handle-hold"),
            ..Default::default()
        },
        // break `post-draw`: the window service's forwarded post-draw Transactions are dropped; break `ignore-hold`: a shown buffer is released at the latch that replaces it;
        // break `no-backpressure`: every tick latches, whether the window took the last scene or not
        post_draw: !cfg!(feature = "break-post-draw"),
        hold_shown: !cfg!(feature = "break-ignore-hold"),
        backpressure: !cfg!(feature = "break-no-backpressure"),
    });
    if let Some(tilt) = tilt {
        // the rotation read at each step: a monitor report turns the display under a held tilt
        let composer = Arc::clone(&composer);
        crate::tilt::spawn(tilt, move || composer.display().rotation)?;
    }
    let surface_flinger = surface_flinger::new_binder(Arc::clone(&composer));
    let surface_flinger_aidl = service::new_binder(Arc::clone(&composer));
    let registered_composer = surface_flinger_aidl.clone();
    if cfg!(feature = "break-no-serve") {
        // break `no-serve` (xtask composer `--break-view`): the binders die with this frame, nothing serves the names, so libgui's lookup must fail the gate
        drop((surface_flinger, surface_flinger_aidl));
    } else {
        atl_service_view::serve(SURFACE_FLINGER, surface_flinger)?;
        atl_service_view::serve(SURFACE_FLINGER_AIDL, surface_flinger_aidl)?;
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "composer: serving {SURFACE_FLINGER}, {SURFACE_FLINGER_AIDL} in-process"
        );
    }
    Ok(StartParts {
        host,
        composer,
        input: input_tx,
        registered_composer,
    })
}

/// Starts the presenter, wires the launch window, waits for its settled display, and registers the UI agent.
fn finish(parts: StartParts, start: Start) -> Result<(), String> {
    let StartParts {
        host,
        composer,
        input: input_tx,
        registered_composer,
    } = parts;
    let threads: &dyn VmHost = &*host;
    let ui = if let Start::Window(window) = start {
        composer
            .start(threads, Presenter::Window)
            .map_err(|e| format!("frame clock thread: {e}"))?;
        let (process, reports) = install_window(threads, &composer, &input_tx, window)?;
        let waited = Instant::now();
        reports.wait_settled();
        tracing::info!(
            "atl-composer: ui: display settled after {} us: {}",
            waited.elapsed().as_micros(),
            composer.display().to_arg()
        );
        UiMode::Ready(process)
    } else {
        let first_frame = input_tx.clone();
        composer
            .start(
                threads,
                Presenter::Sink(Box::new(FirstFrame::new(
                    ReportSink(std::io::stderr()),
                    move |task| {
                        let _ = first_frame.send(Message::FirstFrame(task));
                    },
                ))),
            )
            .map_err(|e| format!("frame clock thread: {e}"))?;
        match start {
            Start::Dormant(dormant) => UiMode::Dormant(dormant),
            _ => UiMode::Headless,
        }
    };
    let ui_agent = ui_agent::new_binder(
        Arc::clone(&composer),
        input_tx,
        UiShared::new(ui),
        Arc::clone(&host),
    );
    register(&ui_agent, &registered_composer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gate S1b (c): a call that needs the parts, made while the window comes up, gets them; windows added meanwhile are heard before it goes on.
    #[test]
    fn a_call_during_the_bring_up_waits_for_the_parts() {
        let ui: Arc<UiShared<u32>> = UiShared::new(UiMode::Starting(vec![3]));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let call = {
            let (ui, heard) = (Arc::clone(&ui), Arc::clone(&heard));
            std::thread::spawn(move || (ui.ready(), heard.lock().unwrap().clone()))
        };
        // long enough for the call to be answered when it does not wait
        std::thread::sleep(Duration::from_millis(100));
        ui.publish_with(Some(Arc::new(7)), |_, task| {
            heard.lock().unwrap().push(task)
        });
        let (parts, heard) = call.join().unwrap();
        assert_eq!(parts.as_deref(), Some(&7));
        assert_eq!(heard, [3]);
    }

    /// A failed bring-up ends the wait with no parts.
    #[test]
    fn a_failed_bring_up_ends_the_wait() {
        let ui: Arc<UiShared<u32>> = UiShared::new(UiMode::Starting(Vec::new()));
        let call = {
            let ui = Arc::clone(&ui);
            std::thread::spawn(move || ui.ready())
        };
        ui.publish_with(None, |_, _| {});
        assert_eq!(call.join().unwrap(), None);
        assert!(matches!(*ui.lock(), UiMode::Headless));
    }
}
