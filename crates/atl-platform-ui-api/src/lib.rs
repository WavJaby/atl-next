// SPDX-License-Identifier: AGPL-3.0-or-later
//! The app-process half of the platform layer as traits (plan S1 `atl-platform-ui`; M3 slice 6).
//! * [`Ui`]: the toolkit session; [`DisplayInvoker`] reaches its thread, the display thread, from any other. The implementation starts the display thread at attach and runs the toolkit's own main loop there (display-thread plan D2); app threads, Android's UI thread included, run their Looper apart from it. A compositor ping is answered only after the app's main Looper ran a liveness token ([`LooperPoster`]), so a UI thread that stops polling answers none and the desktop shows its own "not responding" dialog.
//! * [`Window`]: a toplevel the compositor's [`Scene`] is presented into; [`FrameClock`] and [`InputSource`] are the display's vsync and pointer events of that window.
//! * [`audio`]: the PCM output (plan A0): [`audio::AudioHost`] connects to the audio server, [`audio::PcmOutput`] is one stream on it.
//!
//! Sizes cross this boundary in physical pixels with an explicit [`Scale`]; no logical-pixel type exists here, because the compositor's layer stack and the app's buffers are physical and a toolkit's logical unit is an implementation detail of the `-<os>` crate.
//! The traits are shaped by the first implementation (GTK4, atl-platform-ui-linux) and by what slices 5 and 7 need of it; they are reshaped when a second implementation is built (CLAUDE.md "One implementation per concept"). Window callbacks are generic parameters (static dispatch) and `'static`: the implementation keeps them for the window's life and calls them on the display thread.
//! [`abi`] is the same traits as a C ABI, for the platform module a process loads `RTLD_LOCAL` (launcher-ui-module plan S2); the value types its views do not wrap are `#[repr(C)]` here, at their definition.
#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::os::fd::OwnedFd;

// the C ABI's callbacks and views: raw pointers across the module boundary, each turned into safe types at once
#[allow(unsafe_code)]
pub mod abi;
pub mod audio;
pub mod webview;
pub use atl_compositor::scene::Scene;
/// The DRM device a buffer was allocated on (gralloc handle): what [`Ui::attach`] is told the presented buffers must carry.
pub use atl_gralloc::handle::DeviceNumber;
/// The value types the host side shares (a window's monitor is the same type atld reads).
pub use atl_platform_types::{MmSize, Monitor, PhysSize, Rotation, Scale};

/// A position in physical pixels from the window content's top-left corner; fractional because pointers report sub-pixel positions.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysPoint {
    /// Horizontal distance, in physical pixels.
    pub x: f64,
    /// Vertical distance, in physical pixels.
    pub y: f64,
}

/// Why a [`Ui`] or [`Window`] call failed.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    /// The toolkit cannot start: no display to connect to, or the toolkit refused to initialise.
    #[error("display toolkit unavailable: {0}")]
    Unavailable(String),
    /// The call was made from a thread other than the display thread (or the toolkit was started by another thread earlier in the process).
    #[error("not on the display thread")]
    WrongThread,
    /// [`Window::capture`] could not produce pixels (window not realised yet, renderer failure).
    #[error("capture failed: {0}")]
    Capture(String),
}

/// Why [`Window::present`] refused a [`Scene`]; the window keeps showing its previous scene.
#[derive(Debug, thiserror::Error)]
pub enum PresentError {
    /// A quad's buffer cannot be imported (not a gralloc handle, a format/modifier the display cannot import, the toolkit refused the dma-buf).
    #[error("layer {layer_id}: buffer not importable: {reason}")]
    Buffer {
        /// The quad's layer id.
        layer_id: i32,
        /// What is wrong with the buffer.
        reason: String,
    },
}

/// One frame the toolkit painted after a [`Window::present`], or the window's end ([`Window::destroy`]): the buffers no longer shown, which the toolkit read up to then.
#[derive(Debug, Default)]
pub struct Painted {
    /// One per buffer shown before and not in the painted scene; at the window's end, every one left.
    pub releases: Vec<QuadRelease>,
    /// The buffers the painted scene draws, by tier; None when it has no buffer quad (the frame says nothing new).
    pub imports: Option<Imports>,
}

/// How the toolkit draws one buffer, fastest first: the dma-buf imported (nothing copied), the host's GL draws it into a texture (one GPU draw), its pixels are read through memory (a CPU copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportTier {
    /// The dma-buf is imported by the toolkit's renderer itself.
    Dmabuf,
    /// The host's GL draws the dma-buf into an RGBA texture.
    Gl,
    /// The pixels are read through memory and unpacked.
    Memory,
}

/// A painted frame's buffers, counted per [`ImportTier`]. A frame with a buffer quad counts at least one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Imports {
    /// Buffers imported as dma-bufs.
    pub dmabuf: u32,
    /// Buffers drawn by the host's GL.
    pub gl: u32,
    /// Buffers read through memory.
    pub memory: u32,
}

impl Imports {
    /// The counts of `tiers`, one per buffer.
    pub fn of(tiers: impl IntoIterator<Item = ImportTier>) -> Self {
        let mut counts = Self::default();
        for tier in tiers {
            let count = match tier {
                ImportTier::Dmabuf => &mut counts.dmabuf,
                ImportTier::Gl => &mut counts.gl,
                ImportTier::Memory => &mut counts.memory,
            };
            *count += 1;
        }
        counts
    }
}

/// A buffer the toolkit stopped showing: the producer may reuse it once `release_fence` signals (`None` = now).
#[derive(Debug)]
pub struct QuadRelease {
    /// The quad's layer id.
    pub layer_id: i32,
    /// The buffer's `GraphicBuffer::id`.
    pub buffer_key: u64,
    /// Signals when the toolkit's GPU reads of the buffer are done.
    pub release_fence: Option<OwnedFd>,
}

/// The toolkit session. Its objects live on the display thread, and every operation on them either hops there ([`DisplayInvoker`]) or is refused off it ([`UiError::WrongThread`]); the session handle itself is plain data, so it may move to and be shared with app threads.
pub trait Ui: Sized + Send + Sync {
    /// The handle that runs work on the display thread from any thread.
    type Invoker: DisplayInvoker;

    /// Starts the display thread, starts the toolkit there and runs its main loop on it for the process's life; returns once the toolkit has started (or failed to). Called once per process, before any app code can reach the toolkit; never per window.
    /// `liveness`: the app's main Looper, where the toolkit posts its liveness token: a compositor ping is answered only after that Looper ran the token (display-thread plan D3), so a blocked main thread answers none and the desktop shows its own "not responding" dialog.
    /// `buffer_device`: the run's gralloc node (st_rdev); every presented buffer must have been allocated there, others are refused by name. None (no gralloc in this process): every buffer is refused.
    fn attach(
        liveness: Box<dyn LooperPoster>,
        buffer_device: Option<DeviceNumber>,
    ) -> Result<Self, UiError>;

    /// A handle that runs closures on the display thread, from any thread.
    fn invoker(&self) -> Self::Invoker;
}

/// The one way into the display thread (display-thread plan D2 "one seam"): from any thread, work queued ([`invoke`](DisplayInvoker::invoke)) or run and waited for ([`call`](DisplayInvoker::call); typed form [`call`](crate::call)).
pub trait DisplayInvoker: Send + Sync + 'static {
    /// Queues `f`; it runs on the display thread at its next main-loop pass, in queue order.
    fn invoke(&self, f: Box<dyn FnOnce() + Send>);

    /// Runs `f` on the display thread and returns once it has run: from another thread it is queued as [`invoke`](DisplayInvoker::invoke) queues and waited for; on the display thread itself it runs inline (the module logs `display: call on display`).
    /// False: `f` was dropped unrun (the display thread's loop ended). Never from a thread the display thread waits on (D2 rule B1: the display thread waits on no app thread, so an app thread may call).
    fn call(&self, f: Box<dyn FnOnce() + Send>) -> bool;
}

/// [`DisplayInvoker::call`] with a result: `f`'s value, computed on the display thread; None when `f` was dropped unrun.
pub fn call<R: Send + 'static>(
    invoker: &(impl DisplayInvoker + ?Sized),
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let put = std::sync::Arc::clone(&slot);
    let ran = invoker.call(Box::new(move || {
        let value = f();
        *put.lock().unwrap_or_else(|p| p.into_inner()) = Some(value);
    }));
    let value = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    value.filter(|_| ran)
}

/// A pointer cursor, by the CSS cursor names desktop toolkits share (the set Android's pointer icon types name).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShape {
    /// The arrow.
    Default,
    /// No cursor shown.
    None,
    /// A context menu is available.
    ContextMenu,
    /// A link or a clickable control (a hand).
    Pointer,
    /// Help is available.
    Help,
    /// Busy.
    Wait,
    /// A table cell.
    Cell,
    /// Precise selection.
    Crosshair,
    /// Text that can be selected or edited.
    Text,
    /// Vertical text.
    VerticalText,
    /// A drag would make an alias.
    Alias,
    /// A drag would copy.
    Copy,
    /// The drop target refuses.
    NoDrop,
    /// Scrollable in any direction.
    AllScroll,
    /// Resize east-west.
    EwResize,
    /// Resize north-south.
    NsResize,
    /// Resize along the "/" diagonal.
    NeswResize,
    /// Resize along the "\" diagonal.
    NwseResize,
    /// Zoom in.
    ZoomIn,
    /// Zoom out.
    ZoomOut,
    /// Can be grabbed.
    Grab,
    /// Being grabbed.
    Grabbing,
}

/// Runs closures on one Looper's thread, posted from any thread: the toolkit -> Looper form of the display seam (display-thread plan D2 `post`). The process implements it over its Looper (atl-looper `Poster`); the toolkit only posts.
pub trait LooperPoster: Send + Sync {
    /// Queues `f` to run on the Looper's thread inside its poll, after every earlier post. Once that Looper's thread has ended, `f` is dropped unrun (the implementation counts it).
    fn post(&self, f: Box<dyn FnOnce() + Send>);
}

/// What a new window asks for.
#[derive(Clone, Debug)]
pub struct WindowAttributes {
    /// Title in the window chrome.
    pub title: String,
    /// The toplevel's application id, an opaque string the desktop reads as the app's identity (`atl.<package>`). Named before the window's first commit, so the desktop sees it when it maps the window; None keeps the toolkit's default.
    pub app_id: Option<String>,
    /// Content size requested; the compositor may grant another.
    pub size: PhysSize,
    /// The scale `size` is expressed in: the window opens at `size` / `scale` logical pixels whatever scale its output turns out to have.
    pub scale: Scale,
    /// The handle another process's window gave [`Window::export_handle`]: the new window is that window's child (the desktop stacks it over the parent and closes it with it), set when the toplevel is
    /// made (Wayland xdg-foreign `import_toplevel` + `set_parent_of`). A desktop that cannot (no xdg-foreign, a stale handle) leaves a standalone window: [`Window::parent_applied`] says which.
    pub parent: Option<String>,
}

/// One line of a desktop-only debug overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayRow {
    /// The metric name.
    pub label: String,
    /// The metric value.
    pub text: String,
}

/// A toplevel window whose content is the compositor's [`Scene`]. The window chrome is the toolkit's; `size` always means the content area inside it.
pub trait Window: FrameClock + InputSource + Sized {
    /// The session this window lives in.
    type Ui: Ui;
    /// The window's connection to the desktop's input method.
    type TextInput: TextInput;

    /// The window's one text input: idle until [`TextInput::focus_in`].
    fn text_input(&self) -> &Self::TextInput;

    /// Creates the window hidden: no toplevel exists on the desktop until [`raise`](Window::raise). A hidden window has no frame clock: a requested tick runs once it is shown.
    fn create(ui: &Self::Ui, attributes: &WindowAttributes) -> Result<Self, UiError>;

    /// Shows the window (the first call maps it, some main-loop passes later, see [`is_mapped`](Window::is_mapped)) and asks the desktop to bring it to the front: a hint the desktop's focus policy may
    /// ignore (Wayland xdg-activation).
    fn raise(&self);

    /// Destroys the toplevel: it leaves the desktop. Within this call [`on_painted`](Window::on_painted) runs once more, with every buffer the window still had and its read fence; no callback runs after it. Later calls on the window do nothing visible.
    fn destroy(&self);

    /// Asks for a content size. A request, not a command: the shell decides.
    fn set_size(&self, size: PhysSize);

    /// Keeps the app's picture at `size` whatever the content's (size compat): shown through [`Fit`], scaled and centred between black bars; None: the app follows the window.
    /// Every other coordinate of this trait and of the window's input and text input stays the app's: scenes, events (what starts in a bar is not delivered), the cursor rect, [`capture`](Window::capture).
    /// [`size`](Window::size) and [`on_resize`](Window::on_resize) keep reporting the content's.
    fn set_app_size(&self, size: Option<PhysSize>);

    /// Sets the title shown in the window chrome.
    fn set_title(&self, title: &str);

    /// Sets the cursor shown while the pointer is over the content.
    fn set_cursor(&self, shape: CursorShape);

    /// Asks the desktop to minimize (iconify) the window; the app keeps running. A request: the shell may ignore it, and gives no answer (Wayland `xdg_toplevel.set_minimized`).
    fn minimize(&self);

    /// The content size now: what the compositor granted once mapped, else what was asked for.
    fn size(&self) -> PhysSize;

    /// Physical pixels per logical pixel of the output the window is on.
    fn scale(&self) -> Scale;

    /// The window is on screen: the compositor has configured it and a frame can be shown.
    fn is_mapped(&self) -> bool;

    /// The shell fixes the content size now (xdg_toplevel state maximized, fullscreen or tiled: the configure's size is binding, xdg-shell.xml): [`set_size`](Window::set_size) is not honoured until that state
    /// ends, and the content keeps the configured size. Otherwise (a floating window) the request is the window's own size to set.
    fn is_size_fixed(&self) -> bool;

    /// Shows `scene` (quad coordinates are physical pixels of the content area; every acquire fence has signalled: the compositor latches only those), replacing the previous one; takes effect at the next frame.
    /// The toolkit reads the buffers on its GPU while it paints, and keeps every buffer of the shown scene until a later scene replaces it: [`on_painted`](Window::on_painted) reports when it stops.
    fn present(&self, scene: &Scene) -> Result<(), PresentError>;

    /// Calls `on_painted` once after each frame the toolkit painted following a present (the frame clock's after-paint) and once at [`destroy`](Window::destroy), replacing the previous callback. Nothing painted, no call: a hidden window keeps its buffers.
    fn on_painted<F: FnMut(Painted) + 'static>(&self, on_painted: F);

    /// The window content as the toolkit's renderer draws it, read back offscreen: `scene` (the caller's copy, read within the call), or None: the picture now shown (the platform's screenshot: `UiAutomation.takeScreenshot`, tests).
    /// Renders offscreen only: presents, shows and releases nothing, so the shown scene and its buffers stay as they were.
    fn capture(&self, scene: Option<&Scene>) -> Result<Capture, UiError>;

    /// Replaces the desktop-only overlay rows; None or an empty slice hides it. The rows are excluded from capture.
    fn set_overlay(&self, rows: Option<&[OverlayRow]>);

    /// Calls `on_resize` with the content's size in physical pixels once it has one, then on each change. A tiling compositor resizes every window: the content follows the window, and the caller re-lays out and presents at the new size.
    fn on_resize<F: FnMut(PhysSize) + 'static>(&self, on_resize: F);

    /// Calls `on_monitor` with the monitor the window is on once it is on one, then each time it moves to another or that monitor's mode, rate or scale changes. On two monitors at once, the one entered last counts.
    fn on_monitor<F: FnMut(Monitor) + 'static>(&self, on_monitor: F);

    /// Calls `on_close_requested` each time the desktop asks to close the window (its close button, a shortcut; Wayland `xdg_toplevel.close`), replacing the previous callback.
    /// The toolkit never closes the window itself: the caller removes it (Android ends the Task and its process).
    fn on_close_requested<F: FnMut() + 'static>(&self, on_close_requested: F);

    /// Calls `on_placed` once the desktop has answered the window's first commit (Wayland: a `wl_display.sync` after it returned): every monitor entry that commit brought was reported to
    /// [`Window::on_monitor`] before it. No entry by then: the window is on no monitor now (a hidden workspace) and reports one when it enters. Called at once if that already happened.
    fn on_placed<F: FnMut() + 'static>(&self, on_placed: F);

    /// Asks the desktop for a handle other processes name this toplevel by (a [`WindowAttributes::parent`] of their windows); `on_handle` gets it once, or None when the desktop cannot export (Wayland: no
    /// xdg-foreign exporter, or the toplevel is not made yet: before the first [`raise`](Window::raise)). The handle lives until the window is destroyed.
    fn export_handle<F: FnOnce(Option<String>) + 'static>(&self, on_handle: F);

    /// This window's [`WindowAttributes::parent`] was applied by the desktop. False: no parent was asked, the toplevel is not made yet, or the desktop could not (the window is standalone).
    fn parent_applied(&self) -> bool;
}

/// Window content pixels, as [`Window::capture`] returns them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    /// Extent in physical pixels.
    pub size: PhysSize,
    /// `size.width * size.height` pixels of 4 bytes each in memory order R, G, B, A (premultiplied alpha), rows top to bottom with no padding.
    pub rgba: Vec<u8>,
}

/// One frame callback of the display's clock.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTick {
    /// Start of the frame on the monotonic clock (`CLOCK_MONOTONIC`), in nanoseconds: the vsync timestamp the app's `Choreographer` and the compositor's event thread are fed.
    pub time_ns: u64,
}

/// One frame the display showed, as the compositor's presentation feedback reports it (UI mode). The compositor's vsync model takes its phase only from [`PresentSource::Vsync`] samples.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentTiming {
    /// When the frame reached the display, on the monotonic clock (`CLOCK_MONOTONIC`), in nanoseconds; converted when the host stamps another clock ([`PresentSource::OtherClock`]).
    pub time_ns: i64,
    /// The display's refresh period at that frame, in nanoseconds; 0 when the host does not say (wp_presentation: "0 if unknown").
    pub refresh_ns: i64,
    /// What `time_ns` is.
    pub source: PresentSource,
}

/// What a presentation time stands for, as the host declares it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentSource {
    /// A display vsync, stamped on `CLOCK_MONOTONIC` (Wayland: `wp_presentation_feedback.presented` kind `vsync` and `wp_presentation.clock_id` = CLOCK_MONOTONIC): a phase the vsync grid may sit on.
    Vsync,
    /// The host does not say the time is a vsync (no `vsync` kind): when it composited, by its own timer or at the commit; not a display phase.
    NotVsync,
    /// A vsync on a clock other than `CLOCK_MONOTONIC`, converted at receipt: not exact enough to be the phase.
    OtherClock,
}

/// [`FrameClock::request_frame`] from another thread.
pub trait FrameRequester: Send + Sync + 'static {
    /// Asks the window's clock for one tick.
    fn request_frame(&self);
}

/// The display's frame clock for one window: one callback per requested frame, paced by the compositor (Wayland frame callbacks), so a hidden window gets none.
pub trait FrameClock {
    /// What [`frame_requester`](FrameClock::frame_requester) hands out.
    type Requester: FrameRequester;

    /// Asks for one tick; ticks stop again until the next request (`Choreographer.postFrameCallback`'s one-shot shape). Requests before the tick coalesce into it.
    fn request_frame(&self);

    /// A handle that requests a tick from any thread (the compositor's clock thread after it published a scene); the tick still runs on this window's thread. It names the window weakly: once the window is gone, a request does nothing.
    fn frame_requester(&self) -> Self::Requester;

    /// Sets the callback run on each tick, replacing the previous one. A tick means "you may present now": the caller presents the latest scene it has, if any; the compositor's own clock (vsync, latch,
    /// releases) never waits for a tick.
    fn on_tick<F: FnMut(FrameTick) + 'static>(&self, on_tick: F);

    /// Sets the callback run for each frame this window presented that the display has shown, in order, replacing the previous one. A frame whose feedback never comes is not reported.
    fn on_presented<F: FnMut(PresentTiming) + 'static>(&self, on_presented: F);
}

/// A pointer button.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    /// Left, or the touch contact: `BUTTON_PRIMARY`.
    Primary,
    /// Middle: `BUTTON_TERTIARY`.
    Middle,
    /// Right: `BUTTON_SECONDARY`.
    Secondary,
    /// Any other button, by the toolkit's number.
    Other(u32),
}

/// What a pointer did.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerPhase {
    /// A button went down.
    Down(PointerButton),
    /// A button went up.
    Up(PointerButton),
    /// The pointer moved.
    Move,
    /// The pointer came over the window content.
    Enter,
    /// The pointer left the window content; the position is the last one it had there.
    Leave,
    /// The desktop took the pointer while a button was held (an interactive move or resize, a popup's grab): no release will follow. The position is the last one over the content.
    Cancel,
}

/// One pointer event.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerEvent {
    /// What happened.
    pub phase: PointerPhase,
    /// Where, in physical pixels of the window content.
    pub position: PhysPoint,
    /// Event time in nanoseconds of CLOCK_MONOTONIC, the base and unit of AOSP's MotionEvent/KeyEvent times (InputMessage eventTime, SystemClock.uptimeNanos); a backend translates its toolkit's clock (a compositor's own base) onto it.
    pub time_ns: i64,
}

/// What a scroll did. Deltas follow the toolkit's convention: positive scrolls toward the end of the content (down, right); the compositor has already applied the desktop's natural-scrolling setting.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollKind {
    /// A wheel turned, in notches (fractional for high-resolution wheels).
    Wheel {
        /// Horizontal notches.
        dx: f64,
        /// Vertical notches.
        dy: f64,
    },
    /// Fingers moved on a touchpad (a continuous scroll), in physical pixels.
    Swipe {
        /// Horizontal distance.
        dx: f64,
        /// Vertical distance.
        dy: f64,
    },
    /// The fingers of a [`ScrollKind::Swipe`] sequence lifted.
    SwipeEnd,
}

/// One scroll event, at the pointer.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollEvent {
    /// What happened.
    pub kind: ScrollKind,
    /// The pointer position, in physical pixels of the window content.
    pub position: PhysPoint,
    /// Event time in nanoseconds of CLOCK_MONOTONIC (as [`PointerEvent::time_ns`]).
    pub time_ns: i64,
}

/// What a touch contact did.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    /// The contact touched down.
    Down,
    /// The contact moved.
    Move,
    /// The contact lifted.
    Up,
    /// The toolkit or compositor took the contact away (a desktop gesture claimed it): the touch sequence is void.
    Cancel,
}

/// One touch contact event.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchEvent {
    /// What happened.
    pub phase: TouchPhase,
    /// The contact: the lowest id no other down contact holds, from its Down to its Up or Cancel (the numbering Android's pointer ids use, TouchInputMapper).
    pub id: u32,
    /// Where, in physical pixels of the window content.
    pub position: PhysPoint,
    /// Event time in nanoseconds of CLOCK_MONOTONIC (as [`PointerEvent::time_ns`]).
    pub time_ns: i64,
}

/// One physical key press or release of the window's keyboard. No keysym or text: characters come from the Android key map, composed text from `TextInput`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyEvent {
    /// Pressed (`true`) or released. A press of a key already down is the desktop's key repeat.
    pub down: bool,
    /// Linux input event code (`input-event-codes.h`, KEY_A = 30): the identity AOSP `.kl` key layouts key on. A non-Linux backend maps its scancodes to it.
    pub scan_code: u32,
    /// The keyboard's lock states at this event.
    pub locks: Locks,
    /// Event time in nanoseconds of CLOCK_MONOTONIC (as [`PointerEvent::time_ns`]).
    pub time_ns: i64,
}

/// Lock states of a keyboard.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Locks {
    /// Caps Lock on.
    pub caps: bool,
    /// Num Lock on.
    pub num: bool,
    /// Scroll Lock on.
    pub scroll: bool,
}

/// An input event of a window.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    /// Mouse or touchpad pointer. Stylus and gamepads are added by the slice that first consumes them.
    Pointer(PointerEvent),
    /// A key of the window's keyboard, while the window has keyboard focus.
    Key(KeyEvent),
    /// A touchscreen contact.
    Touch(TouchEvent),
    /// The window gained (`true`) or lost keyboard focus (the desktop's active toplevel). Android's window focus follows it; on loss, held keys are cancelled by their consumer.
    Focus(bool),
    /// Wheel or touchpad scrolling.
    Scroll(ScrollEvent),
}

/// The input of one window.
pub trait InputSource {
    /// Sets the callback run for each event, replacing the previous one. Focus is a state, not an edge: a window already focused reports `Focus(true)` to the new callback first, so a callback set after the activation still learns it.
    fn on_events<F: FnMut(InputEvent) + 'static>(&self, on_event: F);
}

/// A rectangle in physical pixels of the window content, origin top-left.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PhysRect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Extent to the right.
    pub width: f64,
    /// Extent down.
    pub height: f64,
}

/// How the app's picture lies in the window content when their sizes differ ([`Window::set_app_size`]): scaled by min(W/w, H/h), centred, black bars on the rest.
/// The one place content pixels and app pixels meet. The scale is kept as a ratio of integers, so a point on an edge has one answer in both directions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fit(Option<Picture>);

/// content = `offset` + app * `num` / `den`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Picture {
    app: PhysSize,
    num: u32,
    den: u32,
    x: u32,
    y: u32,
}

impl Fit {
    /// The fit of an `app`-sized picture in `content`. Identity without an app size, or while either has no area.
    pub fn new(app: Option<PhysSize>, content: PhysSize) -> Self {
        let area = |s: PhysSize| s.width > 0 && s.height > 0;
        let Some(app) = app.filter(|a| area(*a) && area(content)) else {
            return Self(None);
        };
        let (w, h) = (u64::from(app.width), u64::from(app.height));
        let (cw, ch) = (u64::from(content.width), u64::from(content.height));
        // whole-pixel offsets (floor): a picture at scale 1 stays sharp
        let half = |spare: u64, den: u64| u32::try_from(spare / (2 * den)).unwrap_or(u32::MAX);
        Self(Some(if cw * h <= ch * w {
            Picture {
                app,
                num: content.width,
                den: app.width,
                x: 0,
                y: half(ch * w - h * cw, w),
            }
        } else {
            Picture {
                app,
                num: content.height,
                den: app.height,
                x: half(cw * h - w * ch, h),
                y: 0,
            }
        }))
    }

    /// The app size fitted; None: identity.
    pub fn app(&self) -> Option<PhysSize> {
        self.0.map(|p| p.app)
    }

    /// Content pixels per app pixel.
    pub fn scale(&self) -> f64 {
        self.0.map_or(1.0, |p| f64::from(p.num) / f64::from(p.den))
    }

    /// Where the app's (0, 0) lies in the content.
    pub fn offset(&self) -> PhysPoint {
        self.0.map_or(PhysPoint { x: 0.0, y: 0.0 }, |p| PhysPoint {
            x: f64::from(p.x),
            y: f64::from(p.y),
        })
    }

    /// `content` as an app point, outside the picture too (a gesture that left it goes on).
    pub fn to_app(&self, content: PhysPoint) -> PhysPoint {
        self.0.map_or(content, |p| {
            let back = |v: f64, at: u32| (v - f64::from(at)) * f64::from(p.den) / f64::from(p.num);
            PhysPoint {
                x: back(content.x, p.x),
                y: back(content.y, p.y),
            }
        })
    }

    /// `content` is on the picture, not on a bar: left and top edges in, right and bottom out. Always true for identity.
    pub fn contains(&self, content: PhysPoint) -> bool {
        self.0.is_none_or(|p| {
            let at = self.to_app(content);
            (0.0..f64::from(p.app.width)).contains(&at.x)
                && (0.0..f64::from(p.app.height)).contains(&at.y)
        })
    }

    /// An app rectangle in content pixels.
    pub fn rect_to_content(&self, app: PhysRect) -> PhysRect {
        let (scale, offset) = (self.scale(), self.offset());
        PhysRect {
            x: offset.x + app.x * scale,
            y: offset.y + app.y * scale,
            width: app.width * scale,
            height: app.height * scale,
        }
    }
}

/// What a text field holds, for the input method's choice of layout and behaviour (GTK `GtkInputPurpose`, text-input v3 `content_purpose`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContentPurpose {
    /// Any text.
    #[default]
    FreeForm,
    /// Letters only.
    Alpha,
    /// Digits only.
    Digits,
    /// A number, with sign and separators.
    Number,
    /// A phone number.
    Phone,
    /// A URL.
    Url,
    /// An e-mail address.
    Email,
    /// A person's name.
    Name,
    /// A hidden password.
    Password,
    /// A hidden numeric PIN.
    Pin,
    /// A terminal's input.
    Terminal,
}

/// How the input method should treat the text, as independent bits (GTK `GtkInputHints`); combine with `|`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContentHints(u32);

impl ContentHints {
    /// No hint.
    pub const NONE: Self = Self(0);
    /// Check spelling.
    pub const SPELLCHECK: Self = Self(1 << 0);
    /// Do not check spelling.
    pub const NO_SPELLCHECK: Self = Self(1 << 1);
    /// Offer word completion.
    pub const WORD_COMPLETION: Self = Self(1 << 2);
    /// Prefer lowercase.
    pub const LOWERCASE: Self = Self(1 << 3);
    /// Every character uppercase.
    pub const UPPERCASE_CHARS: Self = Self(1 << 4);
    /// Each word capitalised.
    pub const UPPERCASE_WORDS: Self = Self(1 << 5);
    /// Each sentence capitalised.
    pub const UPPERCASE_SENTENCES: Self = Self(1 << 6);
    /// Do not show an on-screen keyboard.
    pub const INHIBIT_OSK: Self = Self(1 << 7);
    /// Vertical text.
    pub const VERTICAL_WRITING: Self = Self(1 << 8);
    /// Offer emoji.
    pub const EMOJI: Self = Self(1 << 9);
    /// Do not offer emoji.
    pub const NO_EMOJI: Self = Self(1 << 10);
    /// Sensitive content: the input method should not learn or store it.
    pub const PRIVATE: Self = Self(1 << 11);

    /// Every bit of `other` is set here.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for ContentHints {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// The text around the cursor, as the input method reads it for context. Byte indices into `text` (UTF-8), each on a char boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Surrounding {
    /// The text, usually the paragraph around the cursor.
    pub text: String,
    /// Cursor position.
    pub cursor_byte: usize,
    /// The selection's other end; equal to `cursor_byte` without a selection.
    pub anchor_byte: usize,
}

/// What the input method asks of the focused field. Units are the toolkit's (GTK `GtkIMContext` signals); converting them to Android's is the consumer's (atl-ime `units`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    /// The composing text changed: show `text` (UTF-8) as uncommitted, cursor `cursor_chars` chars into it. An empty `text` clears it.
    Preedit {
        /// The composing text.
        text: String,
        /// Cursor offset in chars (Unicode scalar values) from the start of `text`.
        cursor_chars: usize,
    },
    /// Composing ended; the preedit is gone (a [`Commit`](TextInputEvent::Commit) may carry its result).
    PreeditEnd,
    /// Insert this text at the cursor, replacing the preedit.
    Commit(String),
    /// Delete `n_chars` chars starting `offset_chars` chars from the cursor (negative = before it).
    DeleteSurrounding {
        /// Start, in chars relative to the cursor.
        offset_chars: i32,
        /// Length in chars.
        n_chars: u32,
    },
}

/// One window's connection to the desktop's input method (fcitx5, IBus, an on-screen keyboard): the focused Android text field's half of it. All calls on the display thread.
/// The input method asks for the surrounding text whenever it wants; the implementation answers with the last [`set_surrounding`](TextInput::set_surrounding), so the caller only reports changes.
pub trait TextInput {
    /// A text field gained focus: the input method may start composing for it.
    fn focus_in(&self);
    /// The text field lost focus: composing stops and the input method is released.
    fn focus_out(&self);
    /// The field's text changed outside the input method: the composing state is dropped.
    fn reset(&self);
    /// What the field holds.
    fn set_content(&self, purpose: ContentPurpose, hints: ContentHints);
    /// The text around the cursor, now.
    fn set_surrounding(&self, surrounding: &Surrounding);
    /// Where the cursor is in the window content, for the input method's candidate popup.
    fn set_cursor_rect(&self, rect: PhysRect);
    /// Sets the callback run for each input-method event, replacing the previous one.
    fn on_events<F: FnMut(TextInputEvent) + 'static>(&self, on_event: F);
}

#[cfg(test)]
mod tests {
    use super::{DisplayInvoker, Fit, PhysPoint, PhysRect, PhysSize};

    fn size(width: u32, height: u32) -> PhysSize {
        PhysSize { width, height }
    }

    fn at(x: f64, y: f64) -> PhysPoint {
        PhysPoint { x, y }
    }

    /// By hand: 750x900 in 1440x900 -> min(1.92, 1) = 1, (1440 - 750) / 2 = 345; in 1920x1080 -> min(2.56, 1.2), (1920 - 900) / 2 = 510; 960x540 in 1920x1200 -> min(2, 2.22), (1200 - 1080) / 2 = 60.
    #[test]
    fn the_picture_is_scaled_to_the_tighter_axis_and_centred() {
        let tall = Fit::new(Some(size(750, 900)), size(1440, 900));
        assert_eq!((tall.scale(), tall.offset()), (1.0, at(345.0, 0.0)));
        let grown = Fit::new(Some(size(750, 900)), size(1920, 1080));
        assert_eq!((grown.scale(), grown.offset()), (1.2, at(510.0, 0.0)));
        let wide = Fit::new(Some(size(960, 540)), size(1920, 1200));
        assert_eq!((wide.scale(), wide.offset()), (2.0, at(0.0, 60.0)));
        for identity in [
            Fit::new(None, size(1920, 1080)),
            Fit::new(Some(size(750, 900)), size(0, 0)),
        ] {
            assert_eq!((identity.scale(), identity.offset()), (1.0, at(0.0, 0.0)));
            assert_eq!(identity.to_app(at(-3.0, 7.0)), at(-3.0, 7.0));
            assert!(identity.contains(at(-3.0, 7.0)));
        }
    }

    /// Scale 1.2 (6/5), picture columns [510, 1410): 509 and 1410 are bars, 1409 is app 899 * 5 / 6 = 749.17 < 750.
    #[test]
    fn forward_and_inverse_agree_at_the_picture_edges() {
        let fit = Fit::new(Some(size(750, 900)), size(1920, 1080));
        assert!(!fit.contains(at(509.0, 10.0)));
        assert!(fit.contains(at(510.0, 0.0)));
        assert_eq!(fit.to_app(at(510.0, 0.0)), at(0.0, 0.0));
        assert!(fit.contains(at(1409.0, 1079.0)));
        assert!(!fit.contains(at(1410.0, 10.0)));
        assert!(!fit.contains(at(600.0, 1080.0)));
        // the app's right and bottom edge lands on the first bar column
        let whole = fit.rect_to_content(PhysRect {
            x: 0.0,
            y: 0.0,
            width: 750.0,
            height: 900.0,
        });
        assert_eq!(
            (whole.x, whole.x + whole.width, whole.height),
            (510.0, 1410.0, 1080.0)
        );
        assert_eq!(fit.to_app(at(1410.0, 1080.0)), at(750.0, 900.0));
    }

    /// A display thread that runs each call on a thread of its own and waits for it (`run`), or drops it unrun (an ended loop).
    struct Threaded {
        run: bool,
    }

    impl DisplayInvoker for Threaded {
        fn invoke(&self, f: Box<dyn FnOnce() + Send>) {
            drop(f);
        }

        fn call(&self, f: Box<dyn FnOnce() + Send>) -> bool {
            let run = self.run;
            std::thread::spawn(move || if run { f() } else { drop(f) })
                .join()
                .expect("call thread");
            run
        }
    }

    #[test]
    fn call_returns_the_value_computed_on_the_display_thread() {
        let caller = std::thread::current().id();
        let got = super::call(&Threaded { run: true }, move || {
            std::thread::current().id() != caller
        });
        assert_eq!(got, Some(true));
    }

    #[test]
    fn call_dropped_unrun_is_none() {
        assert_eq!(super::call(&Threaded { run: false }, || 1), None);
    }
}
