// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.NativeActivity (AOSP frameworks/base core/jni/android_app_NativeActivity.cpp): the host's `ANativeActivity` is a struct it reads and writes itself, with function pointers it calls, so the guest is given a copy of its own.
//! The create function's down call ([`super::Down::Activity`]) goes through [`adopt`]: a guest block holding the `ANativeActivity` in the guest's layout and its callbacks; the host's callbacks are filled with the functions here, before the guest runs, and each calls the guest's if it set one.
//! `ANativeActivity_*` (native/android/native_activity.cpp) take the guest's address back to the host's struct through [`host_of`]; an address no live activity has is refused and counted, never passed on.
//! On a 32-bit guest, host pointers cross as handles (window, input queue, asset manager) or copies (the paths, the saved state).

use std::sync::{Mutex, OnceLock};

use super::bindings::{self, qemu_arm, qemu_arm64};
use super::dlfcn::Dlfcn;
use super::{Down, active, handles, jni, unsupported};

/// The host's `ANativeActivity` (native_activity.h); LP64, as every host.
#[repr(C)]
struct HostActivity {
    callbacks: *mut [usize; CALLBACKS],
    vm: usize,
    env: usize,
    clazz: usize,
    internal_data_path: usize,
    external_data_path: usize,
    sdk_version: i32,
    /// the guest's own on a device; the host never reads it, so here it names the guest block
    instance: usize,
    asset_manager: usize,
    obb_path: usize,
}

/// The members of `ANativeActivityCallbacks`, in the header's order (build.rs `ACTIVITY_CALLBACKS` checks the names).
const CALLBACKS: usize = 16;
const ON_START: usize = 0;
const ON_RESUME: usize = 1;
const ON_SAVE_INSTANCE_STATE: usize = 2;
const ON_PAUSE: usize = 3;
const ON_STOP: usize = 4;
const ON_DESTROY: usize = 5;
const ON_WINDOW_FOCUS_CHANGED: usize = 6;
const ON_NATIVE_WINDOW_CREATED: usize = 7;
const ON_NATIVE_WINDOW_RESIZED: usize = 8;
const ON_NATIVE_WINDOW_REDRAW_NEEDED: usize = 9;
const ON_NATIVE_WINDOW_DESTROYED: usize = 10;
const ON_INPUT_QUEUE_CREATED: usize = 11;
const ON_INPUT_QUEUE_DESTROYED: usize = 12;
const ON_CONTENT_RECT_CHANGED: usize = 13;
const ON_CONFIGURATION_CHANGED: usize = 14;
const ON_LOW_MEMORY: usize = 15;

// the mirror against the header: the LP64 guest view is the host's (build.rs checks the equal data model)
const _: () = {
    use core::mem::{offset_of, size_of};
    let l = qemu_arm64::ACTIVITY_LAYOUT;
    assert!(size_of::<HostActivity>() as u64 == l[0]);
    assert!(offset_of!(HostActivity, callbacks) as u64 == l[1]);
    assert!(offset_of!(HostActivity, vm) as u64 == l[2]);
    assert!(offset_of!(HostActivity, env) as u64 == l[3]);
    assert!(offset_of!(HostActivity, clazz) as u64 == l[4]);
    assert!(offset_of!(HostActivity, internal_data_path) as u64 == l[5]);
    assert!(offset_of!(HostActivity, external_data_path) as u64 == l[6]);
    assert!(offset_of!(HostActivity, sdk_version) as u64 == l[7]);
    assert!(offset_of!(HostActivity, instance) as u64 == l[8]);
    assert!(offset_of!(HostActivity, asset_manager) as u64 == l[9]);
    assert!(offset_of!(HostActivity, obb_path) as u64 == l[10]);
    assert!(size_of::<[usize; CALLBACKS]>() as u64 == qemu_arm64::ACTIVITY_CALLBACKS_LAYOUT[0]);
};

/// The guest's layouts, by its pointer width.
#[derive(Clone, Copy)]
struct Layout {
    /// size, then the offset of each member of `ANativeActivity`, in the header's order
    activity: &'static [u64; 11],
    /// size, then the offset of each callback
    callbacks: &'static [u64; CALLBACKS + 1],
    /// bytes of a pointer and of a `size_t`
    word: usize,
}

impl Layout {
    fn of(pointer_bits: u32) -> Layout {
        if pointer_bits == 32 {
            Layout {
                activity: &qemu_arm::ACTIVITY_LAYOUT,
                callbacks: &qemu_arm::ACTIVITY_CALLBACKS_LAYOUT,
                word: 4,
            }
        } else {
            Layout {
                activity: &qemu_arm64::ACTIVITY_LAYOUT,
                callbacks: &qemu_arm64::ACTIVITY_CALLBACKS_LAYOUT,
                word: 8,
            }
        }
    }

    fn guest() -> Layout {
        Layout::of(active().guest_pointer_bits())
    }

    /// The block's offsets after the activity: its callbacks, an `ARect` (four `int32_t`), a `size_t`; then its length.
    fn block(self) -> [usize; 4] {
        let callbacks = (self.activity[0] as usize).next_multiple_of(8);
        let rect = (callbacks + self.callbacks[0] as usize).next_multiple_of(8);
        let size = rect + 16;
        [callbacks, rect, size, size + 8]
    }
}

/// Live activities: (guest block, host struct).
static LIVE: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

fn live<R>(f: impl FnOnce(&mut Vec<(usize, usize)>) -> R) -> R {
    f(&mut LIVE.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Writes the guest word at `at`.
///
/// # Safety
/// `at` is `word` writable bytes of a guest block.
unsafe fn put(at: usize, value: usize, word: usize) {
    // SAFETY: caller contract.
    unsafe {
        if word == 4 {
            (at as *mut u32).write_unaligned(value as u32);
        } else {
            (at as *mut u64).write_unaligned(value as u64);
        }
    }
}

/// The guest word at `at`.
///
/// # Safety
/// `at` is `word` readable bytes of a guest block.
unsafe fn get(at: usize, word: usize) -> usize {
    // SAFETY: caller contract.
    unsafe {
        if word == 4 {
            (at as *const u32).read_unaligned() as usize
        } else {
            (at as *const u64).read_unaligned() as usize
        }
    }
}

/// The handle a 32-bit guest knows host object `host` by; a 64-bit guest takes the address.
fn object(ty: &'static str, host: usize, bits: u32) -> usize {
    if bits != 32 {
        return host;
    }
    handles::to_guest(ty, host).map_or_else(
        || {
            refused(&format!("{ty}: handle table full"));
            0
        },
        |h| h as usize,
    )
}

fn refused(why: &str) {
    atl_diag::count(atl_diag::REFUSED, "native-bridge.activity", Some(why));
}

/// The create function's first argument: host `ANativeActivity*` `host` -> the guest's copy, with the host's callbacks filled.
pub(super) fn adopt(host: usize) -> usize {
    let layout = Layout::guest();
    let bits = active().guest_pointer_bits();
    let [callbacks_at, _, _, len] = layout.block();
    let at = active()
        .reserve(len, (libc::PROT_READ | libc::PROT_WRITE) as u32)
        .unwrap_or_else(|e| unsupported(&format!("NativeActivity: no guest memory: {e}")));
    // SAFETY: `host` is the `NativeCode` the framework passes its create function: it starts with an `ANativeActivity`, live until onDestroy returns.
    let h = unsafe { &mut *(host as *mut HostActivity) };
    let path = |p: usize| {
        if bits != 32 {
            return p;
        }
        // SAFETY: the activity's paths are NULL or NUL-terminated strings (native_activity.h).
        unsafe { handles::intern(p) }.unwrap_or_else(|| {
            refused("path: no guest memory");
            0
        })
    };
    let values = [
        at + callbacks_at,
        jni::guest_vm(h.vm),
        jni::guest_env(h.env),
        h.clazz,
        path(h.internal_data_path),
        path(h.external_data_path),
        h.sdk_version as usize,
        0,
        object("AAssetManager", h.asset_manager, bits),
        path(h.obb_path),
    ];
    // SAFETY: a fresh block of `len` bytes; each member lies inside its activity part, `sdkVersion` (the seventh) being an `int32_t` for every guest.
    unsafe {
        std::ptr::write_bytes(at as *mut u8, 0, len);
        for (i, v) in values.into_iter().enumerate() {
            let word = if i == 6 { 4 } else { layout.word };
            put(at + layout.activity[i + 1] as usize, v, word);
        }
    }
    let ours: [usize; CALLBACKS] = [
        on_start as *const () as usize,
        on_resume as *const () as usize,
        on_save_instance_state as *const () as usize,
        on_pause as *const () as usize,
        on_stop as *const () as usize,
        on_destroy as *const () as usize,
        on_window_focus_changed as *const () as usize,
        on_native_window_created as *const () as usize,
        on_native_window_resized as *const () as usize,
        on_native_window_redraw_needed as *const () as usize,
        on_native_window_destroyed as *const () as usize,
        on_input_queue_created as *const () as usize,
        on_input_queue_destroyed as *const () as usize,
        on_content_rect_changed as *const () as usize,
        on_configuration_changed as *const () as usize,
        on_low_memory as *const () as usize,
    ];
    // SAFETY: the framework points `callbacks` at its own zeroed `ANativeActivityCallbacks` before it calls the create function.
    unsafe { *h.callbacks = ours };
    h.instance = at;
    live(|l| l.push((at, host)));
    at
}

/// The guest's callback `k` of host activity `host` as a host function, with the guest's address of the activity; None when the guest left it NULL.
fn guest(
    host: usize,
    k: usize,
    shorty: &[u8],
) -> Option<(extern "C" fn(usize, usize) -> usize, usize)> {
    let layout = Layout::guest();
    // SAFETY: the framework calls a callback with the activity `adopt` filled, live until onDestroy returns.
    let at = unsafe { (*(host as *const HostActivity)).instance };
    let [callbacks_at, ..] = layout.block();
    // SAFETY: the block's callbacks, `word` bytes each.
    let target = unsafe {
        get(
            at + callbacks_at + layout.callbacks[k + 1] as usize,
            layout.word,
        )
    };
    if target == 0 {
        return None;
    }
    match active().down(target, Down::Plain, Some(shorty)) {
        // SAFETY: a down shell takes the guest function's arguments, at most the two passed here, and ignores a register its shorty does not name.
        Ok(f) => Some((
            unsafe { std::mem::transmute::<usize, extern "C" fn(usize, usize) -> usize>(f) },
            at,
        )),
        Err(e) => {
            refused(&format!("callback {k}: {e}"));
            None
        }
    }
}

/// A callback whose only argument is the activity.
fn plain(host: usize, k: usize) {
    if let Some((f, at)) = guest(host, k, b"VL") {
        f(at, 0);
    }
}

extern "C" fn on_start(a: usize) {
    plain(a, ON_START);
}

extern "C" fn on_resume(a: usize) {
    plain(a, ON_RESUME);
}

extern "C" fn on_pause(a: usize) {
    plain(a, ON_PAUSE);
}

extern "C" fn on_stop(a: usize) {
    plain(a, ON_STOP);
}

extern "C" fn on_configuration_changed(a: usize) {
    plain(a, ON_CONFIGURATION_CHANGED);
}

extern "C" fn on_low_memory(a: usize) {
    plain(a, ON_LOW_MEMORY);
}

extern "C" fn on_window_focus_changed(a: usize, focused: i32) {
    if let Some((f, at)) = guest(a, ON_WINDOW_FOCUS_CHANGED, b"VLI") {
        f(at, focused as usize);
    }
}

/// A callback given a window or an input queue.
fn with_object(host: usize, k: usize, ty: &'static str, o: usize) {
    if let Some((f, at)) = guest(host, k, b"VLL") {
        f(at, object(ty, o, active().guest_pointer_bits()));
    }
}

extern "C" fn on_native_window_created(a: usize, window: usize) {
    with_object(a, ON_NATIVE_WINDOW_CREATED, "ANativeWindow", window);
}

extern "C" fn on_native_window_resized(a: usize, window: usize) {
    with_object(a, ON_NATIVE_WINDOW_RESIZED, "ANativeWindow", window);
}

extern "C" fn on_native_window_redraw_needed(a: usize, window: usize) {
    with_object(a, ON_NATIVE_WINDOW_REDRAW_NEEDED, "ANativeWindow", window);
}

extern "C" fn on_native_window_destroyed(a: usize, window: usize) {
    with_object(a, ON_NATIVE_WINDOW_DESTROYED, "ANativeWindow", window);
}

extern "C" fn on_input_queue_created(a: usize, queue: usize) {
    with_object(a, ON_INPUT_QUEUE_CREATED, "AInputQueue", queue);
}

extern "C" fn on_input_queue_destroyed(a: usize, queue: usize) {
    with_object(a, ON_INPUT_QUEUE_DESTROYED, "AInputQueue", queue);
    // the framework disposes of the queue after this: its handle ends with it
    if active().guest_pointer_bits() == 32
        && let Some(h) = handles::to_guest("AInputQueue", queue)
    {
        handles::release(h as usize);
    }
}

extern "C" fn on_content_rect_changed(a: usize, rect: *const [i32; 4]) {
    if let Some((f, at)) = guest(a, ON_CONTENT_RECT_CHANGED, b"VLL") {
        let [_, rect_at, ..] = Layout::guest().block();
        // SAFETY: the framework passes an `ARect` for the call; the block holds room for one.
        unsafe { ((at + rect_at) as *mut [i32; 4]).write(*rect) };
        f(at, at + rect_at);
    }
}

extern "C" fn on_save_instance_state(a: usize, out_size: *mut usize) -> usize {
    // SAFETY: the framework passes its `size_t len`.
    unsafe { *out_size = 0 };
    let Some((f, at)) = guest(a, ON_SAVE_INSTANCE_STATE, b"LLL") else {
        return 0;
    };
    let layout = Layout::guest();
    let [_, _, size_at, _] = layout.block();
    // SAFETY: the block's `size_t`.
    unsafe { put(at + size_at, 0, layout.word) };
    let state = f(at, at + size_at);
    // SAFETY: as above.
    let len = unsafe { get(at + size_at, layout.word) };
    // break `activity_no_state` (native-activity gate): the guest's state is dropped, so the recreated activity gets none
    if cfg!(atl_nb_activity_no_state) || state == 0 {
        return 0;
    }
    // the framework copies `len` bytes and calls `free` on the pointer (android_app_NativeActivity.cpp onSaveInstanceState_native). A 64-bit guest's `malloc` is the host's (build.rs `HOST_SYMBOLS`);
    // a 32-bit guest keeps bionic's own (NBS patch 0012), so the host gets a copy of its own and the guest's block goes back to the guest
    let state = if active().guest_pointer_bits() == 32 {
        // SAFETY: a plain allocation, freed by the framework.
        let copy = unsafe { libc::malloc(len.max(1)) }.cast::<u8>();
        if copy.is_null() {
            return 0;
        }
        // SAFETY: the guest names `len` bytes at `state`; `copy` holds as many.
        unsafe { std::ptr::copy_nonoverlapping(state as *const u8, copy, len) };
        guest_free(state);
        copy as usize
    } else {
        state
    };
    // SAFETY: as above.
    unsafe { *out_size = len };
    state
}

/// The guest libc's `free`.
fn guest_free(p: usize) {
    static FREE: OnceLock<Option<usize>> = OnceLock::new();
    let free = FREE.get_or_init(|| {
        let global = Dlfcn::for_bits(active().guest_pointer_bits()).rtld_default;
        let f = crate::loader::symbol(global, c"free")?;
        active().down(f, Down::Plain, Some(b"VL")).ok()
    });
    match *free {
        // SAFETY: a down shell of the guest's `void free(void*)`.
        Some(f) => unsafe { std::mem::transmute::<usize, extern "C" fn(usize)>(f)(p) },
        None => refused("saved state: no guest free, the block is kept"),
    }
}

extern "C" fn on_destroy(a: usize) {
    plain(a, ON_DESTROY);
    // SAFETY: the framework's destructor calls this with the live activity, its last callback.
    let at = unsafe { (*(a as *const HostActivity)).instance };
    live(|l| l.retain(|&(g, _)| g != at));
    let [.., len] = Layout::guest().block();
    active().release(at, len);
}

/// The host struct of the live activity whose guest copy is at `activity`, for `function`; else the refusal.
fn host_of(activity: usize, function: &str) -> Option<usize> {
    let host = live(|l| l.iter().find(|&&(g, _)| g == activity).map(|&(_, h)| h));
    if host.is_none() {
        refused(&format!("{function}: no activity at {activity:#x}"));
    }
    host
}

/// Host export `name` of libandroid.
fn export(name: &str) -> usize {
    bindings::system_symbol("libandroid.so", name)
        .unwrap_or_else(|| unsupported(&format!("{name}: no host libandroid")))
}

/// Calls libandroid's `name` on the host struct of `activity` with two integer arguments (a function of fewer reads fewer registers).
fn call(activity: usize, name: &str, a: u32, b: u32) {
    if let Some(host) = host_of(activity, name) {
        // SAFETY: libandroid's `name` takes the activity and at most two 32-bit integers.
        unsafe {
            std::mem::transmute::<usize, unsafe extern "C" fn(usize, u32, u32)>(export(name))(
                host, a, b,
            );
        }
    }
}

pub(super) extern "C" fn finish(activity: usize) {
    call(activity, "ANativeActivity_finish", 0, 0);
}

pub(super) extern "C" fn set_window_format(activity: usize, format: u32) {
    call(activity, "ANativeActivity_setWindowFormat", format, 0);
}

pub(super) extern "C" fn set_window_flags(activity: usize, add: u32, remove: u32) {
    call(activity, "ANativeActivity_setWindowFlags", add, remove);
}

pub(super) extern "C" fn show_soft_input(activity: usize, flags: u32) {
    call(activity, "ANativeActivity_showSoftInput", flags, 0);
}

pub(super) extern "C" fn hide_soft_input(activity: usize, flags: u32) {
    call(activity, "ANativeActivity_hideSoftInput", flags, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// native_activity.h under each data model, by hand: members of one pointer each and one `int`, naturally aligned (AAPCS32, AAPCS64); the callbacks sixteen pointers.
    #[test]
    fn guest_layouts_follow_the_data_model() {
        let arm = Layout::of(32);
        assert_eq!(*arm.activity, [40, 0, 4, 8, 12, 16, 20, 24, 28, 32, 36]);
        let lp64 = Layout::of(64);
        assert_eq!(*lp64.activity, [80, 0, 8, 16, 24, 32, 40, 48, 56, 64, 72]);
        for (l, word) in [(arm, 4u64), (lp64, 8)] {
            assert_eq!(l.callbacks[0], 16 * word);
            for k in 0..16u64 {
                assert_eq!(l.callbacks[k as usize + 1], k * word);
            }
        }
    }

    #[test]
    fn a_block_holds_its_parts_apart() {
        for bits in [32, 64] {
            let l = Layout::of(bits);
            let [callbacks, rect, size, len] = l.block();
            assert!(callbacks >= l.activity[0] as usize);
            assert!(rect >= callbacks + l.callbacks[0] as usize);
            assert_eq!((size - rect, len - size), (16, 8));
        }
    }
}
