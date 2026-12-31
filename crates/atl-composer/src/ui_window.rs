// SPDX-License-Identifier: AGPL-3.0-or-later
//! UI mode's windows (M3 slice 6): one per Task the process shows, each a GTK window on the platform's display thread that shows the compositor's display. The compositor's clock thread publishes each scene into the [`Mailbox`] and
//! asks for a frame; the window's frame clock takes the latest there and presents it, and its paint reports the buffers it stopped drawing back into the mailbox. Nothing the compositor does waits for this
//! thread (maintainer D1, 2026-11-08). Its pointer events reach the input thread ([`Message::Event`]).
//! GTK objects live on the display thread only (the platform module's own thread, started when the toolkit attaches): the launcher's startup attaches the toolkit and [`open`]s the window, showing the Task's starting window. [`install`] keeps the Task's session in a thread-local map of the display thread and wires the window to the compositor. Both run their work there by `call`, so the caller holds only the Send [`OpenWindow`] token; no other thread touches GTK.
//! The window is one Task's toplevel (freeform: the display is the services' answer to the monitor, not this window): one per process that has a Task (none for a provider, service or receiver process), opened at its Task's size and app id (registry TASK_INFO, start.rs) (the app's first traversal waits for a vsync, which this window's frame clock supplies). Its size changes go to the services as the Task's bounds and the monitor it is on as a report (task_reports.rs); the display the services answer (the monitor, or a declared display at the monitor's density) becomes this process's compositor display (Composer::set_display).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use atl_platform_ui::{
    Capture, DisplayInvoker, FrameClock, FrameRequester, InputSource, LooperPoster, PhysSize,
    PlatformUi, PlatformWindow, Ui, UiError, Window, WindowAttributes,
};

use atl_services_types::compositor_registry::{OverlayMode, Splash};
use atl_services_types::display_model::DisplayModel;

use crate::frame_rate::{FrameRate, PERIOD_NS, largest_buffer};
use crate::input::Message;
use crate::mailbox::Mailbox;
use crate::overlay::{self, Overlay};
use crate::splash::StartingWindow;
use crate::start::Process;
use crate::task_reports::TaskReports;

/// One Task's session on the display thread: the process's shared parts (compositor, input thread, toolkit), the Task's mailbox and reports, and its window once wired.
struct Session {
    process: Arc<Process>,
    mailbox: Arc<Mailbox>,
    /// the window's size and monitor changes go here (the Task's bounds and the display in the services)
    reports: Arc<TaskReports>,
    window: Option<Rc<PlatformWindow>>,
    /// CLOSE_TASK came while a Task this one opened had not presented: the window stays, showing its last picture, until that one presents or closes ([`close_task`])
    held: bool,
    /// the window is shown: at its open (the launch window), else at its Task's first content (the frame requester raises it)
    shown: Arc<AtomicBool>,
    /// when [`open`] made the window, for the first present's line
    opened_at: Instant,
    /// the size the services keep for the Task (SET_BOUNDS' reply); None: the app follows the window
    app_size: Option<PhysSize>,
    /// the app's first frame was shown: from then on the window takes `app_size` (the starting window is drawn at the window's size)
    presented: bool,
}

/// What [`open`] keeps of a window on the display thread until [`install`] wires it.
struct Opened {
    window: Rc<PlatformWindow>,
    splash: Option<Rc<StartingWindow>>,
    shown: bool,
    opened_at: Instant,
}

thread_local! {
    /// The installed sessions, by Task number.
    static SESSIONS: RefCell<BTreeMap<i32, Session>> = const { RefCell::new(BTreeMap::new()) };
    /// The windows [`open`] made, on the display thread, by Task, until [`install`] wires each into [`SESSIONS`].
    static OPENED: RefCell<BTreeMap<i32, Opened>> = const { RefCell::new(BTreeMap::new()) };
    /// Tasks CLOSE_TASK named before their window was opened: an OPEN_TASK still on its way opens nothing for them.
    static CLOSED: RefCell<BTreeSet<i32>> = const { RefCell::new(BTreeSet::new()) };
    /// Each Task OPEN_TASK announced whose window has not presented yet -> the Task whose start made it: that one's CLOSE_TASK waits ([`expect`]).
    static AWAITED: RefCell<BTreeMap<i32, i32>> = const { RefCell::new(BTreeMap::new()) };
    /// The Tasks whose window was opened as a child of another process's window and has not presented yet: its first present reports whether the desktop applied the parent.
    static CHILDREN: RefCell<BTreeSet<i32>> = const { RefCell::new(BTreeSet::new()) };
    /// Each Task's debug overlay (overlay.rs), by Task; its entry goes with the window ([`close_now`]), which ends its refresh thread.
    static OVERLAYS: RefCell<BTreeMap<i32, Overlay>> = const { RefCell::new(BTreeMap::new()) };
}

/// Runs `f` on the display thread with Task `task`'s wired window, from any thread; nothing when the toolkit is not attached or the Task has no window (headless mode has none).
fn with_window(task: i32, f: impl FnOnce(&PlatformWindow) + Send + 'static) {
    let Some(invoker) = INVOKER.get() else {
        return;
    };
    invoker.invoke(Box::new(move || {
        SESSIONS.with_borrow(|sessions| {
            if let Some(window) = sessions.get(&task).and_then(|s| s.window.as_ref()) {
                f(window);
            }
        });
    }));
}

/// Shows or hides Task `task`'s debug overlay (the chord, input thread); from any thread.
pub fn toggle_overlay(task: i32) {
    with_window(task, move |window| {
        let show = !OVERLAYS.with_borrow(|o| o.get(&task).is_some_and(Overlay::visible));
        set_overlay_shown(task, window, show);
    });
}

/// Shows or hides Task `task`'s overlay on its window `window`, on the display thread. Hidden: the window is told to clear the rows.
fn set_overlay_shown(task: i32, window: &PlatformWindow, show: bool) {
    OVERLAYS.with_borrow_mut(|o| {
        let state = o.entry(task).or_default();
        if show {
            state.show(|| spawn_refresh(task), overlay::gl_driver);
        } else {
            state.hide();
        }
    });
    if show {
        paint_overlay(task, window);
    } else {
        atl_diag::count(overlay::CLEARED, overlay::OVERLAY_API, None);
        window.set_overlay(None);
    }
}

/// The overlay's rows now, on the window; nothing while hidden (no call, B6 of the plan: hidden costs nothing). On the display thread.
fn paint_overlay(task: i32, window: &PlatformWindow) {
    let scale = window.scale().get();
    let rows = OVERLAYS.with_borrow(|o| o.get(&task).and_then(|s| s.rows(Instant::now(), scale)));
    if let Some(rows) = rows {
        atl_diag::count(overlay::PAINTED, overlay::OVERLAY_API, None);
        window.set_overlay(Some(&rows));
    }
}

/// The refresh thread of a shown overlay: each window period it reads the GL driver's report, off the display thread, then asks the display thread to record it and repaint the rows (the idle row needs time, not a frame). Dropping the sender ends it.
/// It also asks for the sensors and the usage once per period, through [`spawn_asks`].
fn spawn_refresh(task: i32) -> mpsc::Sender<()> {
    let (tx, rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let asks = spawn_asks(task);
        let _ = asks.try_send(());
        while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_nanos(PERIOD_NS))
        {
            // full: the last ask is still unanswered, its rows go `n/a` by age
            let _ = asks.try_send(());
            let gl = overlay::gl_driver();
            with_window(task, move |window| {
                OVERLAYS.with_borrow_mut(|o| {
                    if let Some(state) = o.get_mut(&task).filter(|s| s.visible()) {
                        state.record_gl(gl);
                    }
                });
                paint_overlay(task, window);
            });
        }
    });
    tx
}

/// A thread making one SENSOR_STATUS and one USAGE call per message: the calls block without a timeout, so it is off the refresh thread, whose other rows must not wait for the services. The next refresh paints the answer.
fn spawn_asks(task: i32) -> mpsc::SyncSender<()> {
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            let answer = crate::start::sensor_status();
            let tilt_deg = overlay::tilt_deg();
            let usage = crate::start::usage();
            with_window(task, move |_| {
                OVERLAYS.with_borrow_mut(|o| {
                    if let Some(state) = o.get_mut(&task).filter(|s| s.visible()) {
                        state.record_sensors(answer, tilt_deg, Instant::now());
                        state.record_usage(usage, Instant::now());
                    }
                });
            });
        }
    });
    tx
}

/// The display thread's invoker, set at install: other threads' calls into the window go through it.
static INVOKER: OnceLock<<PlatformUi as Ui>::Invoker> = OnceLock::new();

/// The outbox (outbox.rs), set at install with [`INVOKER`]: the binder calls the window's thread starts run there.
static OUTBOX: OnceLock<Arc<dyn LooperPoster>> = OnceLock::new();

/// Android pointer icon `kind` (IInputManager.setPointerIcon, relayed by the services' UI-agent call) as Task `task`'s window's cursor; from any thread. A type with no desktop cursor keeps the current one (cursor.rs).
pub fn set_pointer_icon(task: i32, kind: i32) {
    let Some(shape) = crate::cursor::shape(kind) else {
        return;
    };
    with_window(task, move |window| {
        tracing::info!("atl-composer: ui: cursor type={kind} shape={shape:?}");
        window.set_cursor(shape);
    });
}

/// The services' moveTaskToBack of Task `task` (an unhandled Back on its root activity, UI-agent MINIMIZE): its window is minimized; from any thread. Headless mode has no window.
pub fn minimize(task: i32) {
    with_window(task, PlatformWindow::minimize);
}

/// The services' wanted size of Task `task` (UI agent RESIZE, an orientation request's reshape) as its window's requested content size, physical px; from any thread. The compositor decides: the size it
/// grants reaches the services as the Task's bounds through the window's size reports (task_reports.rs), the one route a size change takes. The size now is reported again at once: a size-compat
/// Task already has its new size there, and the reply carries it even when the desktop refuses the resize (a maximised window). Logged as `atl-composer: ui: resize <w>x<h>`.
pub fn resize(task: i32, width: u32, height: u32) {
    with_window(task, move |window| {
        tracing::info!("atl-composer: ui: resize {width}x{height}");
        window.set_size(PhysSize { width, height });
    });
    let Some(invoker) = INVOKER.get() else {
        return;
    };
    invoker.invoke(Box::new(move || {
        SESSIONS.with_borrow(|sessions| {
            if let Some((reports, window)) = sessions
                .get(&task)
                .and_then(|s| Some((&s.reports, s.window.as_ref()?)))
            {
                reports.submit_size(window.size(), window.scale());
            }
        });
    }));
}

/// The size the services keep for Task `task` (size compat), None when the app follows the window; from any thread. Applied from the app's first frame on.
pub(crate) fn set_app_size(task: i32, size: Option<PhysSize>) {
    let Some(invoker) = INVOKER.get() else {
        return;
    };
    invoker.invoke(Box::new(move || {
        let window = SESSIONS.with_borrow_mut(|sessions| {
            let session = sessions.get_mut(&task)?;
            let changed = std::mem::replace(&mut session.app_size, size) != size;
            (changed && session.presented)
                .then(|| session.window.clone())
                .flatten()
        });
        if let Some(window) = window {
            window.set_app_size(size);
        }
    }));
}

/// Task `task`'s title (UI agent TASK_TITLE) as its window's title; from any thread. Logged as `atl-composer: ui: title "<title>"`. Headless mode has no window.
pub fn set_title(task: i32, title: String) {
    with_window(task, move |window| {
        tracing::info!("atl-composer: ui: title {title:?}");
        window.set_title(&title);
    });
}

/// The one receipt of every OPEN_TASK of Task `task` (`opener` 0: none), from the binder thread, before the window's bring-up starts: a trampoline's CLOSE_TASK follows OPEN_TASK within ms, and the
/// display thread runs both in their binder order ([`receive_open`]).
pub(crate) fn expect(ui: &PlatformUi, task: i32, opener: i32) {
    ui.invoker()
        .invoke(Box::new(move || receive_open(task, opener)));
}

/// [`expect`]'s work, on the display thread. Removes `task` from [`CLOSED`]: a Task shown again after its window closed gets one (a CLOSE_TASK after this still inserts it, so the race
/// stays guarded). `opener` > 0: its window is held at its CLOSE_TASK from here until `task`'s presents, closes or fails ([`abandoned`]). A Task that has its window, or left, is not awaited.
fn receive_open(task: i32, opener: i32) {
    CLOSED.with_borrow_mut(|c| c.remove(&task));
    let known = OPENED.with_borrow(|o| o.contains_key(&task))
        || SESSIONS.with_borrow(|s| s.contains_key(&task));
    if opener > 0 && !known {
        AWAITED.with_borrow_mut(|a| a.insert(task, opener));
    }
}

/// Whether CLOSE_TASK named Task `task` after its last receipt, so its window must not open: refused, logged and counted (never silent). On the display thread.
fn closed_before_open(task: i32) -> bool {
    if !CLOSED.with_borrow(|c| c.contains(&task)) {
        return false;
    }
    tracing::info!("atl-composer: ui: task {task} not opened: closed before its window opened");
    atl_diag::count("ui-window", "open-task", Some("refused closed"));
    true
}

/// Task `task`'s window could not be brought up: nothing waits for it.
pub(crate) fn abandoned(ui: &PlatformUi, task: i32) {
    ui.invoker().invoke(Box::new(move || settled(task)));
}

/// Nothing waits for Task `task`'s window any more (it presented, closed or failed): each held window without another awaited successor closes. On the display thread, with no session borrowed.
fn settled(task: i32) {
    AWAITED.with_borrow_mut(|a| a.remove(&task));
    let released: Vec<i32> = SESSIONS.with_borrow(|sessions| {
        sessions
            .iter()
            .filter(|(t, s)| s.held && awaited_successor(**t).is_none())
            .map(|(t, _)| *t)
            .collect()
    });
    for held in released {
        close_now(held);
    }
}

/// CLOSE_TASK of Task `task` (it left, its process lives on), from any thread. A window whose Task opened another that has not presented yet stays, held, until that one presents or closes;
/// any other closes at once (multi-task-windows S3). A Task with no window yet opens none. Logged as `atl-composer: ui: task <n> close held for task <m>` and `atl-composer: ui: task <n> closed`.
pub fn close_task(task: i32) {
    let Some(invoker) = INVOKER.get() else {
        return;
    };
    invoker.invoke(Box::new(move || close_on_display(task)));
}

/// [`close_task`]'s work, on the display thread.
fn close_on_display(task: i32) {
    let opening = OPENED.with_borrow(|o| o.contains_key(&task));
    let installed = SESSIONS.with_borrow(|s| s.contains_key(&task));
    if !opening && !installed {
        CLOSED.with_borrow_mut(|c| c.insert(task));
        tracing::info!("atl-composer: ui: task {task} closed before its window opened");
        settled(task);
        return;
    }
    // break `close-no-hold`: CLOSE_TASK acts at once, whether a successor has presented or not
    let successor = if cfg!(feature = "break-close-no-hold") {
        None
    } else {
        SESSIONS.with_borrow_mut(|sessions| {
            let successor = awaited_successor(task)?;
            sessions.get_mut(&task)?.held = true;
            Some(successor)
        })
    };
    match successor {
        Some(successor) => {
            tracing::info!("atl-composer: ui: task {task} close held for task {successor}");
        }
        None => close_now(task),
    }
}

/// A Task `task` opened whose window has not presented yet.
fn awaited_successor(task: i32) -> Option<i32> {
    AWAITED.with_borrow(|a| a.iter().find(|(_, o)| **o == task).map(|(t, _)| *t))
}

/// Destroys Task `task`'s window and drops its session, then closes each held window no successor holds any more. On the display thread, with no session borrowed.
fn close_now(task: i32) {
    CLOSED.with_borrow_mut(|c| c.insert(task));
    if let Some(opened) = OPENED.with_borrow_mut(|o| o.remove(&task)) {
        opened.window.destroy();
    }
    let session = SESSIONS.with_borrow_mut(|s| s.remove(&task));
    OVERLAYS.with_borrow_mut(|o| o.remove(&task));
    if let Some(session) = session {
        // its buffers go back in this call through on_painted (wire), with their read fences
        if let Some(window) = &session.window {
            window.destroy();
        }
        session.mailbox.closed();
        if let Some(stack) = crate::host::task_stack(task) {
            session.process.composer.window_closed(stack);
        }
        session.process.task_closed(task);
        tracing::info!("atl-composer: ui: task {task} closed");
    }
    // the in-app input method follows the newest window left (atl-ime keeps one)
    let newest = SESSIONS.with_borrow(|s| s.values().rev().find_map(|s| s.window.clone()));
    if let Some(window) = newest {
        atl_ime::attach(window);
    }
    settled(task);
}

/// Task `task`'s window was given its first scene of the app: logged. A window held for it closes at the paint that commits that scene ([`wire`] on_painted), so the desktop never shows neither.
fn first_present(task: i32) {
    let kept = SESSIONS.with_borrow_mut(|sessions| {
        let session = sessions.get_mut(&task)?;
        session.presented = true;
        Some((session.window.clone()?, session.app_size?))
    });
    if let Some((window, size)) = kept {
        window.set_app_size(Some(size));
    }
    SESSIONS.with_borrow(|sessions| {
        if let Some(session) = sessions.get(&task) {
            tracing::info!(
                "atl-composer: ui: task {task} first present after_open_ms={}",
                session.opened_at.elapsed().as_millis()
            );
            // a child window (it was given a host window's handle): the desktop's answer, read once the window is mapped: capability, never an environment name
            if CHILDREN.with_borrow_mut(|c| c.remove(&task)) {
                let applied = session.window.as_ref().is_some_and(|w| w.parent_applied());
                let outcome = if applied { "applied" } else { "unsupported" };
                atl_diag::count("xpkg-window", "window-parent", Some(outcome));
                tracing::info!("atl-composer: ui: window parent {outcome} task {task}");
            }
        }
    });
}

/// Exports Task `task`'s window for another process to be a child of (UI agent EXPORT_TASK): `answer` gets the xdg-foreign handle on the display thread, None when the window does not exist (yet) or the
/// desktop gives none. The Task's host window has content by the time a callee starts, but an unmapped one has no toplevel to export: None, counted by the services as an unparented child.
pub(crate) fn export_handle(task: i32, answer: impl FnOnce(Option<String>) + Send + 'static) {
    let Some(invoker) = INVOKER.get() else {
        answer(None);
        return;
    };
    invoker.invoke(Box::new(move || {
        let window = SESSIONS.with_borrow(|s| s.get(&task).and_then(|s| s.window.clone()));
        match window {
            Some(window) => window.export_handle(answer),
            None => answer(None),
        }
    }));
}

/// The desktop asked to close Task `task`'s window: a held window's Task no longer exists in the services, so the window goes here (true); else the services remove the Task (false).
fn close_if_held(task: i32) -> bool {
    let held = SESSIONS.with_borrow(|s| s.get(&task).is_some_and(|s| s.held));
    if held {
        close_now(task);
    }
    held
}

/// Shows Task `task`'s hidden window at its first content and asks for the tick that takes it; on the display thread.
fn show_at_first_content(task: i32) {
    let window = SESSIONS.with_borrow(|s| s.get(&task).and_then(|s| s.window.clone()));
    if let Some(window) = window {
        tracing::info!("atl-composer: ui: task {task} shown at its first content");
        window.raise();
        window.request_frame();
    }
}

/// Whether captures can be served: UI mode attached the toolkit (a headless compositor has no window to read back).
pub fn available() -> bool {
    INVOKER.get().is_some()
}

/// Serves one capture of the newest Task's window (the highest number: GET_COMPOSER names the newest launch's process) on the display thread: reads the scene the clock published and not yet taken, offscreen and pinned (never presented; the picture shown when there is none), and calls `answer` with the picture (or why there is none) on the
/// outbox: the answer allocates a buffer and replies to the listener, binder calls the window's thread does not make (outbox.rs). The clock is not asked for a frame: the caller polls, and the next publish presents as usual.
pub fn capture(answer: Box<dyn FnOnce(Result<Capture, UiError>) + Send>) {
    let (Some(invoker), Some(outbox)) = (INVOKER.get(), OUTBOX.get()) else {
        return;
    };
    let outbox = Arc::clone(outbox);
    invoker.invoke(Box::new(move || {
        let answer = move |picture| outbox.post(Box::new(move || answer(picture)));
        SESSIONS.with_borrow(|sessions| {
            let Some((_, session)) = sessions.last_key_value() else {
                return answer(Err(UiError::Capture("no window session".to_owned())));
            };
            let Some(window) = session.window.as_ref() else {
                return answer(Err(UiError::Capture("the window is not open".to_owned())));
            };
            // pinned, never taken: the window keeps showing what it showed, and the pin's buffers go back at the unpin (no paint follows a capture)
            let pin = session.mailbox.pin();
            let picture = window.capture(pin.as_ref().map(|pin| &pin.scene));
            if let Some(pin) = pin {
                session.mailbox.unpin(pin);
            }
            answer(picture);
        });
    }));
}

/// The launch Task's window on the display thread, opened by atl-ui-start and wired into the composer before REGISTER.
/// A Send token: the window stays in OPENED; atl-ui-start holds it while UiStart owns the separate paint-wait flag.
pub struct OpenWindow {
    /// the Task the window shows (its number)
    task: i32,
    /// the process's toolkit, the window's display thread; taken by [`install`], Some until then
    ui: Option<Arc<PlatformUi>>,
    /// the launcher's start: the origin of the `splash:` lines' `after=`
    started: Instant,
}

// The token crosses from atl-ui-start to the display thread, and the window must not: checked at compile time.
const _: fn() = || {
    fn send<T: Send>() {}
    send::<OpenWindow>();
    // compiles only while PlatformWindow is not Send (both impls would apply to a Send type, and the `_` would be ambiguous)
    trait AmbiguousIfSend<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    struct IsSend;
    impl<T: ?Sized + Send> AmbiguousIfSend<IsSend> for T {}
    let _ = <PlatformWindow as AmbiguousIfSend<_>>::check;
};

/// The splash's first paint, set once on the display thread and waited for on the launcher main thread.
pub(crate) struct PaintedFlag {
    set: Mutex<bool>,
    cv: Condvar,
}

impl PaintedFlag {
    pub(crate) fn new() -> Self {
        Self {
            set: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    /// Sets the flag; true the first time.
    pub(crate) fn set(&self) -> bool {
        let mut set = self.set.lock().unwrap_or_else(|p| p.into_inner());
        let first = !*set;
        *set = true;
        self.cv.notify_all();
        first
    }

    /// Waits up to `timeout` for the flag; whether it is set.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let set = self.set.lock().unwrap_or_else(|p| p.into_inner());
        let (set, _) = self
            .cv
            .wait_timeout_while(set, timeout, |set| !*set)
            .unwrap_or_else(|p| p.into_inner());
        *set
    }
}

/// The Task the window shows.
impl OpenWindow {
    pub(crate) fn task(&self) -> i32 {
        self.task
    }

    /// The toolkit the window was opened on; None once installed.
    pub(crate) fn toolkit(&self) -> Option<Arc<PlatformUi>> {
        self.ui.clone()
    }
}

/// A token dropped before [`install`] (the compositor failed to start) destroys its window on the display thread.
impl Drop for OpenWindow {
    fn drop(&mut self) {
        if let Some(ui) = &self.ui {
            let task = self.task;
            ui.invoker().invoke(Box::new(move || {
                if let Some(opened) = OPENED.with_borrow_mut(|o| o.remove(&task)) {
                    opened.window.destroy();
                }
            }));
        }
    }
}

/// ms since `started`, for the `splash:` lines.
fn after_ms(started: Instant) -> u128 {
    started.elapsed().as_millis()
}

/// How a Task's window comes on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Showing {
    /// at its open: the launch window, which shows the starting window before ART boots
    AtOpen,
    /// at its Task's first content (a window OPEN_TASK opens): it is never shown blank
    AtFirstContent,
}

/// What [`open`] shows in a new window and whom it tells of it.
pub(crate) struct Opening {
    /// the starting window; `started`: the origin of the `splash:` lines
    pub splash: Option<Splash>,
    pub started: Instant,
    pub painted: Arc<PaintedFlag>,
    /// the services hold the first launch for the window's first size (task_reports.rs send_first_size)
    pub first_size: bool,
}

/// Opens Task `task`'s window on the display thread of `ui` (by `call`, from any app thread), before it is wired to the compositor, and presents its starting window. With no `splash`, the window opens empty and logs splash: none (no spec). The window frame clock is not wired to anything until install. showing: shown now, or hidden until its first content.
/// None: the Task has its window already (brought to front if shown), or CLOSE_TASK named it before.
pub(crate) fn open(
    ui: Arc<PlatformUi>,
    task: i32,
    showing: Showing,
    attributes: WindowAttributes,
    opening: Opening,
) -> Result<Option<OpenWindow>, String> {
    let invoker = ui.invoker();
    let failed = Arc::clone(&opening.painted);
    match atl_platform_ui::call(&invoker, move || {
        open_on_display(ui, task, showing, &attributes, opening)
    }) {
        Some(Ok(opened)) => {
            if opened.is_none() {
                failed.set();
            }
            Ok(opened)
        }
        Some(Err(error)) => {
            failed.set();
            Err(error)
        }
        None => {
            failed.set();
            Err("ui window: the display thread ended".to_owned())
        }
    }
}

/// The starting window at the content's new `size` and the window's scale now, on the display thread.
fn repaint(window: &PlatformWindow, splash: &StartingWindow, size: PhysSize) {
    if let Err(e) = window.present(&splash.scene(size, window.scale().get())) {
        tracing::warn!(
            "splash: not repainted at {}x{}: {e}",
            size.width,
            size.height
        );
    }
}

/// Brings Task `task`'s window to front when it is open and shown; true when the Task has a window (opened or installed). On the display thread.
fn raise_existing(task: i32) -> bool {
    if OPENED.with_borrow(|o| o.contains_key(&task)) {
        return true;
    }
    let shown = SESSIONS.with_borrow(|s| {
        s.get(&task)
            .map(|s| s.window.clone().filter(|_| s.shown.load(Ordering::Acquire)))
    });
    match shown {
        None => false,
        Some(window) => {
            if let Some(window) = window {
                tracing::info!("atl-composer: ui: task {task} to front");
                window.raise();
            }
            true
        }
    }
}

/// [`open`]'s work, on the display thread: the window goes to [`OPENED`], the token back to the caller.
fn open_on_display(
    ui: Arc<PlatformUi>,
    task: i32,
    showing: Showing,
    attributes: &WindowAttributes,
    opening: Opening,
) -> Result<Option<OpenWindow>, String> {
    let Opening {
        splash,
        started,
        painted,
        first_size,
    } = opening;
    if raise_existing(task) || closed_before_open(task) {
        painted.set();
        return Ok(None);
    }
    tracing::info!(
        "atl-composer: ui: opening the window of task {task}{}",
        if attributes.parent.is_some() {
            " as a child window"
        } else {
            ""
        }
    );
    if attributes.parent.is_some() {
        CHILDREN.with_borrow_mut(|c| c.insert(task));
    }
    let window =
        Rc::new(PlatformWindow::create(&ui, attributes).map_err(|e| format!("ui window: {e}"))?);
    let shown = showing == Showing::AtOpen;
    if shown {
        window.raise();
    }
    let splash = splash.map(|s| Rc::new(StartingWindow::from(s)));
    // the window's first layout, ahead of its first paint (seconds on a slow driver): the services hold the first launch for it; `wire` replaces this. Once: each send has its own thread, so a second could overtake the first, and a later size is the TaskReports'
    let first_size = Cell::new(first_size);
    let report_size = move |size: PhysSize| {
        if first_size.take() {
            crate::task_reports::send_first_size(task, Some(size));
        }
    };
    match &splash {
        Some(splash) => {
            window
                .present(&splash.scene(attributes.size, attributes.scale.get()))
                .map_err(|e| format!("splash present: {e}"))?;
            // the desktop may grant another size or scale, now or before the compositor exists; `wire` replaces this
            let (shown, repainted) = (Rc::downgrade(&window), Rc::clone(splash));
            window.on_resize(move |size| {
                report_size(size);
                if let Some(window) = shown.upgrade() {
                    repaint(&window, &repainted, size);
                }
            });
            let described = splash.describe();
            let done = Arc::clone(&painted);
            window.on_painted(move |_| {
                if done.set() {
                    tracing::info!("splash: shown after={} {described}", after_ms(started),);
                }
            });
            window.request_frame();
        }
        None => {
            atl_diag::count("splash", "none", Some("no spec"));
            tracing::info!("splash: none (no spec)");
            painted.set();
            window.on_resize(report_size);
        }
    }
    OPENED.with_borrow_mut(|opened| {
        opened.insert(
            task,
            Opened {
                window,
                splash,
                shown,
                opened_at: Instant::now(),
            },
        )
    });
    Ok(Some(OpenWindow {
        task,
        ui: Some(ui),
        started,
    }))
}

/// Keeps the Task's session on the display thread that opened `opened` (by `call`, from any app thread: returns once it is installed, so the window is wired before the caller goes on) and wires the window to
/// `process`'s compositor through the Task's `mailbox` (of layer `stack`): from here the compositor's scenes replace the starting window.
pub(crate) fn install(
    opened: OpenWindow,
    process: Arc<Process>,
    stack: u32,
    mailbox: Arc<Mailbox>,
    reports: Arc<TaskReports>,
) -> Result<(), String> {
    let Some(ui) = opened.toolkit() else {
        return Err("ui window install: the window was installed before".to_owned());
    };
    let ran = ui.invoker().call(Box::new(move || {
        install_on_display(opened, process, stack, mailbox, reports)
    }));
    if ran {
        Ok(())
    } else {
        Err("ui window install: the display thread ended".to_owned())
    }
}

/// [`install`]'s work, on the display thread.
fn install_on_display(
    mut opened: OpenWindow,
    process: Arc<Process>,
    stack: u32,
    mailbox: Arc<Mailbox>,
    reports: Arc<TaskReports>,
) {
    let (Some(ui), task, started) = (opened.ui.take(), opened.task, opened.started) else {
        return;
    };
    drop(opened);
    let Some(opened) = OPENED.with_borrow_mut(|o| o.remove(&task)) else {
        // CLOSE_TASK came between the open and this install: nothing to wire
        tracing::info!("atl-composer: ui: task {task} has no opened window to install");
        process.task_closed(task);
        return;
    };
    // before the invoker: `available` reads the invoker, and `capture` needs both
    let _ = OUTBOX.set(Arc::clone(&process.outbox));
    let _ = INVOKER.set(ui.invoker());
    let shown = Arc::new(AtomicBool::new(opened.shown));
    SESSIONS.with_borrow_mut(|sessions| {
        sessions.entry(task).or_insert(Session {
            process,
            mailbox,
            reports,
            window: None,
            held: false,
            shown: Arc::clone(&shown),
            opened_at: opened.opened_at,
            app_size: None,
            presented: false,
        });
    });
    let splash = opened.splash.map(|s| (s, started));
    wire(task, stack, opened.window, splash, shown);
}

/// Connects the window to Task `task`'s session (its root in layer stack `stack`), once, on the display thread. `splash`: the starting window on show, repainted at a resize until the app's first present, and the launcher's start for that present's `splash: replaced` line.
/// `raised` false: the window is hidden until the clock's first publish into its mailbox, which raises it (an unrealised window has no frame clock, so only a shown one ticks and takes a scene).
fn wire(
    task: i32,
    stack: u32,
    window: Rc<PlatformWindow>,
    splash: Option<(Rc<StartingWindow>, Instant)>,
    raised: Arc<AtomicBool>,
) {
    let mut first_content = None;
    let splash = Rc::new(RefCell::new(splash));
    SESSIONS.with_borrow_mut(|sessions| {
        let Some(session) = sessions.get_mut(&task) else {
            return;
        };
        if session.window.is_some() {
            return;
        }
        let input = session.process.input.clone();
        window.on_events(move |event| {
            // an error means the input thread is gone: the process is ending
            let _ = input.send(Message::Event(task, event));
        });
        let shown = Rc::clone(&window);
        let replaced = Rc::clone(&splash);
        // the scripted pointer (run-apk --pointer) starts at the first present, as the headless one at its first frame
        let first_frame = session.process.input.clone();
        let mailbox = Arc::clone(&session.mailbox);
        let composer = Arc::clone(&session.process.composer);
        let mut tick_count = 0u32;
        let mut rate = FrameRate::default();
        let requester = window.frame_requester();
        let request: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if raised.swap(true, Ordering::AcqRel) {
                requester.request_frame();
            } else if let Some(invoker) = INVOKER.get() {
                invoker.invoke(Box::new(move || show_at_first_content(task)));
            }
        });
        session
            .process
            .composer
            .set_frame_requester(stack, Arc::clone(&request));
        // a scene published before the requester was set asked no one
        if session.mailbox.pending() {
            first_content = Some(request);
        }
        window.on_tick(move |tick| {
            let time_ns = tick.time_ns;
            if let Some(taken) = mailbox.take() {
                // per frame: the first and each power-of-two count (M60 R2); the `composer: fps` line is the per-second summary
                let n = rate.total() + 1;
                if n.is_power_of_two() {
                    tracing::debug!("atl-composer: ui: present n={n} time_ns={time_ns}");
                }
                let buffer = largest_buffer(&taken.scene);
                let sizes = match shown.present(&taken.scene) {
                    Ok(()) => {
                        let size = shown.size();
                        Some((buffer, (size.width, size.height)))
                    }
                    Err(e) => {
                        tracing::warn!("atl-composer: ui present: {e}");
                        mailbox.refused(taken);
                        composer.presenter_reported();
                        None
                    }
                };
                let first = sizes.is_some() && rate.total() == 0;
                if let Some(second) = rate.record(time_ns, mailbox.stats().taken, sizes) {
                    tracing::info!("{}", second.line());
                    OVERLAYS.with_borrow_mut(|o| {
                        o.entry(task).or_default().record(second, Instant::now())
                    });
                    paint_overlay(task, &shown);
                }
                if first {
                    if let Some((_, started)) = replaced.take() {
                        tracing::info!("splash: replaced after={}", after_ms(started));
                    }
                    let _ = first_frame.send(Message::FirstFrame(task));
                    first_present(task);
                }
            }
            if tick_count == 0 {
                tracing::info!("atl-composer: ui: first frame mapped={}", shown.is_mapped());
            }
            tick_count += 1;
        });
        // a paint ends the GPU reads of the buffers it stopped showing: they leave the hold set with their read fences (none = export failed, reusable now), and the clock releases them
        let reports = Arc::clone(&session.mailbox);
        let composer = Arc::clone(&session.process.composer);
        let mut first_paint = true;
        window.on_painted(move |p| {
            // the overlay's import row: the painted frame's tiers, on this display thread (overlay.rs); a frame without a buffer says nothing new
            if let Some(imports) = p.imports {
                OVERLAYS.with_borrow_mut(|o| o.entry(task).or_default().record_imports(imports));
            }
            reports.released(
                p.releases
                    .into_iter()
                    .map(|r| (r.buffer_key, r.release_fence)),
            );
            composer.presenter_reported();
            if std::mem::take(&mut first_paint) {
                settled(task);
            }
        });
        // the presented frames' timings (the display's feedback) choose the clock's vsync source tier; vsync-marked ones are its phase
        let presented = Arc::clone(&session.process.composer);
        window.on_presented(move |sample| presented.on_presented(sample));
        let sizes = Arc::clone(&session.reports);
        // with the scale the size was measured at: task_reports converts it to the services' display at the send
        let measured = Rc::downgrade(&window);
        window.on_resize(move |size| {
            if let Some(w) = measured.upgrade() {
                sizes.submit_size(size, w.scale());
                if let Some((splash, _)) = &*splash.borrow() {
                    repaint(&w, splash, size);
                }
            }
        });
        // the desktop closing the window is the Shell removing its Task (REMOVE_TASK, task_reports.rs); a held window's Task is gone already, so it closes here
        let closes = Arc::clone(&session.reports);
        window.on_close_requested(move || {
            if !close_if_held(task) {
                closes.submit_remove_task();
            }
        });
        // the monitor goes to the services; their reply is this process's display (its vsync interval, SurfaceFlinger's display info), taken in task_reports.rs
        let monitors = Arc::clone(&session.reports);
        window.on_monitor(move |m| {
            let model = DisplayModel::from_monitor(
                m.size.width,
                m.size.height,
                m.refresh_hz,
                m.scale.get(),
                m.rotation.quarter_turns(),
                m.physical_mm.map(|mm| (mm.width, mm.height)),
            );
            monitors.submit_monitor(model);
        });
        // after on_monitor: a placement already answered replays at once, behind the monitor the window is on
        let placed = Arc::clone(&session.reports);
        window.on_placed(move || placed.placed());
        // a hidden window has no frame clock: this request waits for its realise, which replays it (atl-platform-ui-linux window.rs wire_frame_clock)
        window.request_frame();
        // the in-app input method's desktop side: the newest window's TextInput (its calls on the editor's connection go to the outbox, atl-ime field.rs)
        atl_ime::attach(Rc::clone(&window));
        // `ro.atl.overlay=on` (overlay.rs): shown from the window's start; the chord toggles it either way
        if overlay::mode() == OverlayMode::On {
            set_overlay_shown(task, &window, true);
        }
        session.window = Some(window);
    });
    if let Some(request) = first_content {
        request();
    }
}

// The bookkeeping of the open/close race, without a display: a window needs the toolkit, so the windows themselves are the gate rows' business (app.rs xpkg-again).
#[cfg(test)]
mod tests {
    use super::*;

    /// Open, close while its bring-up still runs (the close is the race CLOSED guards): the open is refused.
    #[test]
    fn close_before_open_refuses_it() {
        receive_open(2, 0);
        close_on_display(2);
        assert!(closed_before_open(2));
    }

    /// Open, close, open again (a sheet shown again after its window closed): the second receipt lets the window open.
    #[test]
    fn open_close_open_opens_again() {
        receive_open(2, 0);
        close_on_display(2);
        receive_open(2, 0);
        assert!(!closed_before_open(2));
    }

    /// A close after the second receipt still refuses: the receipt only undoes the close that came before it.
    #[test]
    fn close_after_reopen_refuses_again() {
        receive_open(2, 0);
        close_on_display(2);
        receive_open(2, 0);
        close_on_display(2);
        assert!(closed_before_open(2));
    }

    /// The opener's window is held for an awaited Task, and released when that Task closes before its window opened.
    #[test]
    fn opener_held_until_its_successor_settles() {
        receive_open(3, 2);
        assert_eq!(awaited_successor(2), Some(3));
        close_on_display(3);
        assert_eq!(awaited_successor(2), None);
    }
}
