// SPDX-License-Identifier: AGPL-3.0-or-later
//! The cdylib's exports (launcher-ui-module plan S2, `atl_platform_ui_api::abi`): a process loads `libatl_platform_ui_linux.so` with `dlopen(RTLD_NOW | RTLD_LOCAL)` and reaches GTK and PipeWire only through [`VTABLE`], so their closure never enters its global symbol scope. Hand-written shims (maintainer O1): one per trait method, each turning the handle and views into the implementation's types and calling it.
//! Handles are `Box`es of the implementation types, made and freed here. No state in a thread-local of this module, so the process's thread-local teardown never reaches a module object it did not drop itself.
//! This copy of `tracing` has none of the process's subscribers: `set_log` (`abi::set_log`, shared with the web engine module) installs one that formats each record and hands it to the process's `LogSink`.

use std::path::Path;

use atl_platform_ui_api::abi::{
    self, AudioHandle, BytesOut, Callback, FillCallback, HandleView, InvokerHandle, MonitorView,
    OverlayRowView, PaintedView, PcmHandle, PosterAbi, RequesterHandle, SceneView, SendCallback,
    Status, Str, StreamIdentityView, Task, TextInputEventView, TextInputHandle, UiHandle, UiVtable,
    WindowAttributesView, WindowHandle,
};
use atl_platform_ui_api::audio::{AudioHost, PcmOutput, PcmSpec, StreamIdentity, StreamVolume};
use atl_platform_ui_api::{
    ContentHints, ContentPurpose, CursorShape, DeviceNumber, DisplayInvoker, FrameClock,
    FrameRequester, FrameTick, InputEvent, InputSource, PhysRect, PhysSize, PresentError,
    PresentTiming, Surrounding, TextInput, Ui, Window,
};

use crate::ui::GtkInvoker;
use crate::window::GtkFrameRequester;
use crate::{GtkTextInput, GtkUi, GtkWindow, PipeWireHost, PipeWireOutput};

/// The module's functions; [`atl_platform_ui_entry`] returns it.
static VTABLE: UiVtable = UiVtable {
    abi: abi::ABI_ID,
    set_log: abi::set_log,
    ui_attach,
    ui_drop,
    ui_invoker,
    invoker_invoke,
    invoker_call,
    invoker_drop,
    window_create,
    window_drop,
    window_text_input,
    window_set_size,
    window_set_app_size,
    window_set_title,
    window_set_cursor,
    window_minimize,
    window_export_handle,
    window_parent_applied,
    window_raise,
    window_destroy,
    window_size,
    window_scale,
    window_is_mapped,
    window_is_size_fixed,
    window_present,
    window_on_painted,
    window_capture,
    window_set_overlay,
    window_on_resize,
    window_on_close_requested,
    window_on_placed,
    window_on_monitor,
    window_request_frame,
    window_frame_requester,
    requester_request,
    requester_drop,
    window_on_tick,
    window_on_presented,
    window_on_events,
    text_focus_in,
    text_focus_out,
    text_reset,
    text_set_content,
    text_set_surrounding,
    text_set_cursor_rect,
    text_on_events,
    audio_connect,
    audio_drop,
    audio_open_output,
    pcm_drop,
    pcm_spec,
    pcm_quantum,
    pcm_set_active,
    pcm_set_volume,
    pcm_rt_fallbacks,
    pcm_underruns,
    sideband_attach,
    sideband_detach,
    sideband_claim,
    sideband_focus,
};

unsafe extern "C" fn sideband_attach(
    key: i32,
    widget: *mut std::ffi::c_void,
    unhandled_key: Callback<i64>,
    press_not_cancelled: Callback<()>,
) {
    use gtk4::glib::translate::FromGlibPtrNone;
    // SAFETY: a live GtkWidget of the same libgtk (the vtable contract); from_glib_none takes our own reference.
    let w: gtk4::Widget =
        unsafe { gtk4::Widget::from_glib_none(widget.cast::<gtk4::ffi::GtkWidget>()) };
    crate::sideband::attach(key, w, unhandled_key, press_not_cancelled);
}

unsafe extern "C" fn sideband_detach(key: i32) {
    crate::sideband::detach(key);
}

unsafe extern "C" fn sideband_claim(key: i32, claim: u32, time_ns: i64) -> u32 {
    atl_platform_ui_api::webview::InputClaim::of(claim)
        .map_or(0, |c| crate::sideband::claim(key, c, time_ns).bits())
}

unsafe extern "C" fn sideband_focus(key: i32, on: bool) {
    crate::sideband::focus(key, on);
}

/// [`abi::Entry`]: the static vtable; starts nothing.
#[unsafe(no_mangle)]
pub extern "C" fn atl_platform_ui_entry() -> *const UiVtable {
    &VTABLE
}

/// A handle as the implementation object it boxes.
///
/// # Safety
/// `h` came from `Box::into_raw` of a `T` here and has not been dropped.
unsafe fn obj<'a, H, T>(h: *mut H) -> &'a T {
    // SAFETY: the caller's contract.
    unsafe { &*h.cast::<T>() }
}

fn into_handle<T, H>(t: T) -> *mut H {
    Box::into_raw(Box::new(t)).cast()
}

/// # Safety
/// As [`obj`]; the handle is not used again.
unsafe fn drop_handle<H, T>(h: *mut H) {
    // SAFETY: the caller's contract.
    drop(unsafe { Box::from_raw(h.cast::<T>()) });
}

/// Writes `text` to the call's error sink and returns `kind`.
///
/// # Safety
/// `err` is the sink the caller lent for this call (or null).
unsafe fn fail(err: *mut BytesOut, (kind, text): (Status, String)) -> Status {
    // SAFETY: the caller's contract.
    unsafe { BytesOut::put_to(err, text.as_bytes()) };
    kind
}

unsafe extern "C" fn ui_attach(
    liveness: PosterAbi,
    device: u32,
    has_device: bool,
    out: *mut *mut UiHandle,
    err: *mut BytesOut,
) -> Status {
    let device = has_device.then_some(DeviceNumber(device));
    match GtkUi::attach(Box::new(liveness), device) {
        Ok(ui) => {
            tracing::info!(target: "atl-platform-ui", "atl-platform-ui: module attached: GTK {}.{}.{} on thread {}", gtk4::major_version(), gtk4::minor_version(), gtk4::micro_version(), crate::ui::DISPLAY_THREAD);
            // SAFETY: `out` is the caller's out-parameter for this call.
            unsafe { *out = into_handle(ui) };
            abi::OK
        }
        // SAFETY: `err` is the caller's sink.
        Err(e) => unsafe { fail(err, abi::ui_error_parts(&e)) },
    }
}

unsafe extern "C" fn ui_drop(ui: *mut UiHandle) {
    // SAFETY: a handle `ui_attach` made, dropped once by its proxy.
    unsafe { drop_handle::<_, GtkUi>(ui) }
}

unsafe extern "C" fn ui_invoker(ui: *mut UiHandle) -> *mut InvokerHandle {
    // SAFETY: a live handle of `ui_attach`.
    into_handle(unsafe { obj::<_, GtkUi>(ui) }.invoker())
}

unsafe extern "C" fn invoker_invoke(invoker: *mut InvokerHandle, task: Task) {
    // SAFETY: a live handle of `ui_invoker`; GtkInvoker is Send + Sync, so any thread may call.
    unsafe { obj::<_, GtkInvoker>(invoker) }.invoke(Box::new(move || task.run()));
}

unsafe extern "C" fn invoker_call(invoker: *mut InvokerHandle, task: Task) -> bool {
    // SAFETY: a live handle of `ui_invoker`; GtkInvoker is Send + Sync, so any thread may call.
    unsafe { obj::<_, GtkInvoker>(invoker) }.call(Box::new(move || task.run()))
}

unsafe extern "C" fn invoker_drop(invoker: *mut InvokerHandle) {
    // SAFETY: a handle of `ui_invoker`, dropped once.
    unsafe { drop_handle::<_, GtkInvoker>(invoker) }
}

unsafe extern "C" fn window_create(
    ui: *mut UiHandle,
    attributes: *const WindowAttributesView,
    out: *mut *mut WindowHandle,
    err: *mut BytesOut,
) -> Status {
    // SAFETY: a live session handle; `attributes` borrowed for this call.
    let (ui, attributes) = unsafe { (obj::<_, GtkUi>(ui), (*attributes).get()) };
    match GtkWindow::create(ui, &attributes) {
        Ok(w) => {
            // SAFETY: the caller's out-parameter.
            unsafe { *out = into_handle(w) };
            abi::OK
        }
        // SAFETY: the caller's sink.
        Err(e) => unsafe { fail(err, abi::ui_error_parts(&e)) },
    }
}

/// # Safety
/// A live handle of `window_create`.
unsafe fn win<'a>(w: *mut WindowHandle) -> &'a GtkWindow {
    // SAFETY: the caller's contract.
    unsafe { obj(w) }
}

unsafe extern "C" fn window_drop(w: *mut WindowHandle) {
    // SAFETY: a handle of `window_create`, dropped once (its text input handle dies with it).
    unsafe { drop_handle::<_, GtkWindow>(w) }
}

unsafe extern "C" fn window_text_input(w: *mut WindowHandle) -> *mut TextInputHandle {
    // SAFETY: a live window; the text input is a field of the boxed window, so the pointer lives as long as the window.
    std::ptr::from_ref(unsafe { win(w) }.text_input())
        .cast_mut()
        .cast()
}

unsafe extern "C" fn window_set_size(w: *mut WindowHandle, size: PhysSize) {
    // SAFETY: a live window.
    unsafe { win(w) }.set_size(size)
}

unsafe extern "C" fn window_set_app_size(w: *mut WindowHandle, size: PhysSize) {
    let size = (size.width > 0 && size.height > 0).then_some(size);
    // SAFETY: a live window.
    unsafe { win(w) }.set_app_size(size)
}

unsafe extern "C" fn window_set_title(w: *mut WindowHandle, title: Str) {
    // SAFETY: a live window; `title` borrowed for this call.
    unsafe { win(w).set_title(&title.get()) }
}

unsafe extern "C" fn window_set_cursor(w: *mut WindowHandle, shape: CursorShape) {
    // SAFETY: a live window.
    unsafe { win(w) }.set_cursor(shape)
}

unsafe extern "C" fn window_minimize(w: *mut WindowHandle) {
    // SAFETY: a live window.
    unsafe { win(w) }.minimize()
}

unsafe extern "C" fn window_raise(w: *mut WindowHandle) {
    // SAFETY: a live window.
    unsafe { win(w) }.raise()
}

unsafe extern "C" fn window_destroy(w: *mut WindowHandle) {
    // SAFETY: a live window.
    unsafe { win(w) }.destroy()
}

unsafe extern "C" fn window_size(w: *mut WindowHandle) -> PhysSize {
    // SAFETY: a live window.
    unsafe { win(w) }.size()
}

unsafe extern "C" fn window_scale(w: *mut WindowHandle) -> f64 {
    // SAFETY: a live window.
    unsafe { win(w) }.scale().get()
}

unsafe extern "C" fn window_is_mapped(w: *mut WindowHandle) -> bool {
    // SAFETY: a live window.
    unsafe { win(w) }.is_mapped()
}

unsafe extern "C" fn window_is_size_fixed(w: *mut WindowHandle) -> bool {
    // SAFETY: a live window.
    unsafe { win(w) }.is_size_fixed()
}

unsafe extern "C" fn window_present(
    w: *mut WindowHandle,
    scene: *const SceneView,
    layer_id: *mut i32,
    err: *mut BytesOut,
) -> Status {
    // SAFETY: a live window; the scene view and its arrays are borrowed for this call.
    let (w, scene) = unsafe { (win(w), (*scene).get()) };
    match w.present(&scene) {
        Ok(()) => abi::OK,
        Err(PresentError::Buffer {
            layer_id: id,
            reason,
        }) => {
            // SAFETY: the caller's out-parameter and sink.
            unsafe {
                *layer_id = id;
                fail(err, (1, reason))
            }
        }
    }
}

unsafe extern "C" fn window_on_painted(w: *mut WindowHandle, mut f: Callback<PaintedView>) {
    let mut storage = Vec::new();
    // SAFETY: a live window.
    unsafe { win(w) }.on_painted(move |p| {
        let view = PaintedView::of(p, &mut storage);
        f.call(&view);
    })
}

unsafe extern "C" fn window_capture(
    w: *mut WindowHandle,
    scene: *const SceneView,
    size: *mut PhysSize,
    pixels: *mut BytesOut,
    err: *mut BytesOut,
) -> Status {
    // SAFETY: a live window; a non-null scene view is borrowed for this call.
    let (w, scene) = unsafe { (win(w), (!scene.is_null()).then(|| (*scene).get())) };
    match w.capture(scene.as_ref()) {
        Ok(c) => {
            // SAFETY: the caller's out-parameter and sink.
            unsafe {
                *size = c.size;
                BytesOut::put_to(pixels, &c.rgba);
            }
            abi::OK
        }
        // SAFETY: the caller's sink.
        Err(e) => unsafe { fail(err, abi::ui_error_parts(&e)) },
    }
}

unsafe extern "C" fn window_set_overlay(
    w: *mut WindowHandle,
    rows: *const OverlayRowView,
    len: usize,
) {
    let rows = if len == 0 {
        Vec::new()
    } else {
        // SAFETY: the caller lends live row views for this call.
        unsafe { std::slice::from_raw_parts(rows, len) }
            .iter()
            // SAFETY: the caller keeps both strings alive for this call.
            .map(|row| unsafe { row.get() })
            .collect()
    };
    // SAFETY: a live window; the implementation copies rows before this call ends.
    unsafe { win(w) }.set_overlay(Some(&rows));
}

unsafe extern "C" fn window_on_resize(w: *mut WindowHandle, mut f: Callback<PhysSize>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_resize(move |s| f.call(&s))
}

unsafe extern "C" fn window_on_monitor(w: *mut WindowHandle, mut f: Callback<MonitorView>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_monitor(move |m| f.call(&MonitorView::of(&m)))
}

unsafe extern "C" fn window_on_close_requested(w: *mut WindowHandle, mut f: Callback<()>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_close_requested(move || f.call(&()))
}

unsafe extern "C" fn window_on_placed(w: *mut WindowHandle, mut f: Callback<()>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_placed(move || f.call(&()))
}

unsafe extern "C" fn window_export_handle(w: *mut WindowHandle, mut f: Callback<HandleView>) {
    // SAFETY: a live window.
    unsafe { win(w) }.export_handle(move |h| f.call(&HandleView::of(h.as_deref())))
}

unsafe extern "C" fn window_parent_applied(w: *mut WindowHandle) -> bool {
    // SAFETY: a live window.
    unsafe { win(w) }.parent_applied()
}

unsafe extern "C" fn window_request_frame(w: *mut WindowHandle) {
    // SAFETY: a live window.
    unsafe { win(w) }.request_frame()
}

unsafe extern "C" fn window_frame_requester(w: *mut WindowHandle) -> *mut RequesterHandle {
    // SAFETY: a live window.
    into_handle(unsafe { win(w) }.frame_requester())
}

unsafe extern "C" fn requester_request(r: *mut RequesterHandle) {
    // SAFETY: a live handle of `window_frame_requester`; the requester is Send + Sync, so any thread may call.
    unsafe { obj::<_, GtkFrameRequester>(r) }.request_frame()
}

unsafe extern "C" fn requester_drop(r: *mut RequesterHandle) {
    // SAFETY: a handle of `window_frame_requester`, dropped once.
    unsafe { drop_handle::<_, GtkFrameRequester>(r) }
}

unsafe extern "C" fn window_on_tick(w: *mut WindowHandle, mut f: Callback<FrameTick>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_tick(move |t| f.call(&t))
}

unsafe extern "C" fn window_on_presented(w: *mut WindowHandle, mut f: Callback<PresentTiming>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_presented(move |t| f.call(&t))
}

unsafe extern "C" fn window_on_events(w: *mut WindowHandle, mut f: Callback<InputEvent>) {
    // SAFETY: a live window.
    unsafe { win(w) }.on_events(move |e| f.call(&e))
}

/// # Safety
/// A live handle of `window_text_input` (its window alive).
unsafe fn text<'a>(t: *mut TextInputHandle) -> &'a GtkTextInput {
    // SAFETY: the caller's contract.
    unsafe { &*t.cast::<GtkTextInput>() }
}

unsafe extern "C" fn text_focus_in(t: *mut TextInputHandle) {
    // SAFETY: a live text input.
    unsafe { text(t) }.focus_in()
}

unsafe extern "C" fn text_focus_out(t: *mut TextInputHandle) {
    // SAFETY: a live text input.
    unsafe { text(t) }.focus_out()
}

unsafe extern "C" fn text_reset(t: *mut TextInputHandle) {
    // SAFETY: a live text input.
    unsafe { text(t) }.reset()
}

unsafe extern "C" fn text_set_content(
    t: *mut TextInputHandle,
    purpose: ContentPurpose,
    hints: ContentHints,
) {
    // SAFETY: a live text input.
    unsafe { text(t) }.set_content(purpose, hints)
}

unsafe extern "C" fn text_set_surrounding(
    t: *mut TextInputHandle,
    surrounding: Str,
    cursor: usize,
    anchor: usize,
) {
    // SAFETY: a live text input; the text borrowed for this call.
    let (t, s) = unsafe { (text(t), surrounding.get().into_owned()) };
    t.set_surrounding(&Surrounding {
        text: s,
        cursor_byte: cursor,
        anchor_byte: anchor,
    })
}

unsafe extern "C" fn text_set_cursor_rect(t: *mut TextInputHandle, rect: PhysRect) {
    // SAFETY: a live text input.
    unsafe { text(t) }.set_cursor_rect(rect)
}

unsafe extern "C" fn text_on_events(t: *mut TextInputHandle, mut f: Callback<TextInputEventView>) {
    // SAFETY: a live text input.
    unsafe { text(t) }.on_events(move |e| f.call(&TextInputEventView::of(&e)))
}

unsafe extern "C" fn audio_connect(
    remote: Str,
    identity: StreamIdentityView,
    out: *mut *mut AudioHandle,
    err: *mut BytesOut,
) -> Status {
    // SAFETY: borrowed for this call.
    let remote = unsafe { remote.get() }.into_owned();
    // SAFETY: borrowed for this call.
    let identity = unsafe { identity.get() };
    let identity = identity.as_deref().map(|id| StreamIdentity { id });
    match PipeWireHost::connect(Path::new(&remote), identity) {
        Ok(h) => {
            // SAFETY: the caller's out-parameter.
            unsafe { *out = into_handle(h) };
            abi::OK
        }
        // SAFETY: the caller's sink.
        Err(e) => unsafe { fail(err, abi::audio_error_parts(&e)) },
    }
}

unsafe extern "C" fn audio_drop(a: *mut AudioHandle) {
    // SAFETY: a handle of `audio_connect`, dropped once.
    unsafe { drop_handle::<_, PipeWireHost>(a) }
}

unsafe extern "C" fn audio_open_output(
    a: *mut AudioHandle,
    want: PcmSpec,
    mut fill: FillCallback,
    mut on_volume: SendCallback<StreamVolume>,
    out: *mut *mut PcmHandle,
    err: *mut BytesOut,
) -> Status {
    // SAFETY: a live connection.
    match unsafe { obj::<_, PipeWireHost>(a) }.open_output(
        want,
        move |buf| fill.fill(buf),
        move |v| on_volume.call(&v),
    ) {
        Ok(o) => {
            // SAFETY: the caller's out-parameter.
            unsafe { *out = into_handle(o) };
            abi::OK
        }
        // SAFETY: the caller's sink.
        Err(e) => unsafe { fail(err, abi::audio_error_parts(&e)) },
    }
}

/// # Safety
/// A live handle of `audio_open_output`.
unsafe fn pcm<'a>(p: *mut PcmHandle) -> &'a PipeWireOutput {
    // SAFETY: the caller's contract.
    unsafe { obj(p) }
}

unsafe extern "C" fn pcm_drop(p: *mut PcmHandle) {
    // SAFETY: a handle of `audio_open_output`, dropped once.
    unsafe { drop_handle::<_, PipeWireOutput>(p) }
}

unsafe extern "C" fn pcm_spec(p: *mut PcmHandle) -> PcmSpec {
    // SAFETY: a live output.
    unsafe { pcm(p) }.spec()
}

unsafe extern "C" fn pcm_quantum(p: *mut PcmHandle) -> u32 {
    // SAFETY: a live output.
    unsafe { pcm(p) }.quantum()
}

unsafe extern "C" fn pcm_set_active(p: *mut PcmHandle, on: bool, err: *mut BytesOut) -> Status {
    // SAFETY: a live output.
    match unsafe { pcm(p) }.set_active(on) {
        Ok(()) => abi::OK,
        // SAFETY: the caller's sink.
        Err(e) => unsafe { fail(err, abi::audio_error_parts(&e)) },
    }
}

unsafe extern "C" fn pcm_set_volume(
    p: *mut PcmHandle,
    volume: StreamVolume,
    err: *mut BytesOut,
) -> Status {
    // SAFETY: a live output.
    match unsafe { pcm(p) }.set_volume(volume) {
        Ok(()) => abi::OK,
        // SAFETY: the caller's sink.
        Err(e) => unsafe { fail(err, abi::audio_error_parts(&e)) },
    }
}

unsafe extern "C" fn pcm_rt_fallbacks(p: *mut PcmHandle) -> u64 {
    // SAFETY: a live output.
    unsafe { pcm(p) }.rt_fallbacks()
}

unsafe extern "C" fn pcm_underruns(p: *mut PcmHandle) -> u64 {
    // SAFETY: a live output.
    unsafe { pcm(p) }.underruns()
}

/// The handles that cross threads box Send + Sync objects, as the traits require (the session's is the `Ui` trait's own bound).
#[allow(dead_code)]
fn crossing_threads() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<GtkInvoker>();
    send_sync::<GtkFrameRequester>();
}
