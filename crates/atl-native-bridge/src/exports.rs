// SPDX-License-Identifier: AGPL-3.0-or-later
//! The C ABI of `libatl_native_bridge.so`: `NativeBridgeItf` and the functions behind its entries.
//! The entry shells are generated from native_bridge.h (build.rs, atl-bridgegen `Table`): each has the header's exact signature and calls the function of the same name below inside `catch_unwind`. The functions below turn raw pointers into safe types at their first line (thin-shell pattern, AGENTS.md); their signatures are checked by the compiler at the shells' calls.
//! `isSupported` classifies, `loadLibrary` / `unloadLibrary` go to the process's guest (loader.rs); the namespace API (v3+) forwards to the guest linker's `__loader_android_*` entries (linker-namespaces LN5): the handles are guest pointers, the errors the guest's text.
//! Names are the header's field names, hence the lint allowance.
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use crate::apk;
use crate::elf::{self, Verdict};
use crate::engine::Down;
use crate::engine::{self, Config};
use crate::generated::{
    NativeBridgeCallbacks, NativeBridgeRuntimeCallbacks, NativeBridgeRuntimeValues,
    kJNICallTypeCriticalNative, kJNICallTypeRegular, native_bridge_namespace_t, siginfo_t,
};
use crate::loader;
use object::elf as obj_elf;

/// The interface version we implement: the pinned header's last entry, `isNativeBridgeFunctionPointer`, is v8's (libnativebridge `IDENTIFY_NATIVELY_BRIDGED_FUNCTION_POINTERS_VERSION`). A header with more entries fails to build here first (a shell without a function below).
pub const VERSION: u32 = 8;

/// What libnativebridge `dlsym`s (`kNativeBridgeInterfaceSymbol`).
#[unsafe(no_mangle)]
pub static NativeBridgeItf: NativeBridgeCallbacks = NativeBridgeCallbacks::shells();

thread_local! {
    /// The last failure on this thread: libnativeloader asks `getError` right after the failing call, on the same thread.
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

fn fail(msg: String) {
    // an interior NUL cannot come from our text; a path cannot contain one
    let c = CString::new(msg).unwrap_or_default();
    LAST_ERROR.with(|e| *e.borrow_mut() = c);
}

/// A refused `initialize`, said where it can be seen: libnativebridge only dlcloses the bridge (no getError call, no log), so the app silently runs without one.
#[allow(
    clippy::print_stderr,
    reason = "the bridge has no logger; the launcher's stderr is the app process's log"
)]
fn refused(msg: &str) {
    eprintln!("{msg}");
}

/// A failed guest load, said where it can be seen: the app log is the attempt's record for run-apk check_delivery. ART logs a failed dlopen at VLOG only, so no other line carries it.
/// Also counted (atl-diag `refused`, key `native-bridge.load:<file>`): apps catch the UnsatisfiedLinkError and die later of a missing native.
#[allow(
    clippy::print_stderr,
    reason = "the bridge has no logger; the launcher's stderr is the app process's log"
)]
fn load_failed(path: &Path, why: &str) {
    eprintln!("atl-native-bridge: load {} failed: {why}", path.display());
    let (key, cause) = load_diag(path, why);
    atl_diag::count_capped(atl_diag::REFUSED, &key, Some(&cause), LOAD_KEYS);
}

/// Distinct `refused` keys before further failed libraries share the overflow key.
const LOAD_KEYS: usize = 64;

/// The count's key and cause: library file name and loader error, no directory.
fn load_diag(path: &Path, why: &str) -> (String, String) {
    let name = path
        .file_name()
        .map_or_else(|| "?".into(), |n| n.to_string_lossy());
    let full = path.to_string_lossy();
    let mut cause = why.replace(full.as_ref(), &name);
    // an `<apk>!/<entry>` error names the apk by itself
    if let Some((apk, _)) = apk::split(&full)
        && let Some((dir, _)) = apk.rsplit_once('/')
    {
        cause = cause.replace(&format!("{dir}/"), "");
    }
    (format!("native-bridge.load:{name}"), cause)
}

/// A failed namespace entry (create, link, exported lookup), said on stderr with its context; the text itself goes to `getError`.
#[allow(
    clippy::print_stderr,
    reason = "the bridge has no logger; the launcher's stderr is the app process's log"
)]
fn entry_failed(entry: &str, why: &str) {
    eprintln!("atl-native-bridge: {entry} failed: {why}");
}

/// The ELF machine of the process engine's libraries, read once. None (said once, with the reason): `isSupported` takes no library, so glibc's error is the app's.
fn engine_machine() -> Option<obj_elf::Machine> {
    static MACHINE: OnceLock<Option<obj_elf::Machine>> = OnceLock::new();
    *MACHINE.get_or_init(|| {
        engine::active()
            .machine()
            .map_err(|e| {
                entry_failed(
                    "isSupported",
                    &format!("no engine machine, no library is taken: {e}"),
                )
            })
            .ok()
    })
}

/// # Safety
/// `p` is null or a NUL-terminated string valid for the call.
unsafe fn str_arg<'a>(p: *const c_char) -> Option<&'a CStr> {
    // SAFETY: non-null and NUL-terminated per the caller's contract.
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) })
}

/// # Safety
/// `runtime_cbs` is null or the runtime's callbacks, live for the process; `instruction_set` is null or a NUL-terminated string (native_bridge.h).
pub unsafe fn initialize(
    runtime_cbs: *const NativeBridgeRuntimeCallbacks,
    _private_dir: *const c_char,
    instruction_set: *const c_char,
) -> bool {
    // the runtime's shorty lookup: a guest JNI `...V` call reads its va_list by it (engine/jni.rs `set_method_shorty`)
    // SAFETY: caller contract.
    if let Some(f) = unsafe { runtime_cbs.as_ref() }.and_then(|c| c.getMethodShorty) {
        // SAFETY: the same C function, its JNIEnv* and jmethodID taken as words.
        engine::jni::set_method_shorty(unsafe {
            std::mem::transmute::<
                unsafe extern "C" fn(
                    *mut *const crate::generated::JNINativeInterface,
                    *mut crate::generated::_jmethodID,
                ) -> *const c_char,
                engine::jni::MethodShorty,
            >(f)
        });
    }
    // SAFETY: the header's contract for `instruction_set`.
    let isa = unsafe { str_arg(instruction_set) };
    let isa = match isa.map(CStr::to_str).transpose() {
        Ok(isa) => isa,
        Err(_) => {
            fail("initialize: instruction set is not UTF-8".into());
            return false;
        }
    };
    // the app's ISA picks the process's one engine (QEMU bridge plan 2.3): host ISA -> identity, a foreign ISA -> the engine `.so`
    if let Err(e) = engine::select(isa) {
        let msg = format!("atl-native-bridge: initialize: {e}");
        refused(&msg);
        fail(msg);
        return false;
    }
    // ART calls this after FaultManager::Init: its claimed signals get the host-FS entry before any guest code runs, and every later host install is wrapped as it happens
    #[cfg(atl_nb_identity)]
    if !engine::signal::hook_installs() {
        #[allow(
            clippy::print_stderr,
            reason = "the bridge has no logger; the launcher's stderr is the app process's log"
        )]
        {
            eprintln!(
                "atl-native-bridge: no sigaction interposer in the executable: host signal handlers installed from now on stay unwrapped"
            );
        }
    }
    true
}

/// # Safety
/// `libpath` is null or a NUL-terminated string (native_bridge.h).
pub unsafe fn loadLibrary(libpath: *const c_char, _flag: i32) -> *mut c_void {
    // SAFETY: the header's contract for `libpath`.
    let Some(path) = (unsafe { str_arg(libpath) }) else {
        fail("loadLibrary: null path".into());
        return std::ptr::null_mut();
    };
    let path = Path::new(OsStr::from_bytes(path.to_bytes()));
    // an `<apk>!/<entry>` the guest linker would refuse: refused here by name
    if let Err(e) = path.to_str().map_or(Ok(()), |p| {
        apk::check_mappable(p, engine::image::page() as u64)
    }) {
        load_failed(path, &e);
        fail(format!("atl-native-bridge: {e}"));
        return std::ptr::null_mut();
    }
    match loader::load(path, &Config::installed) {
        Ok(h) => h as *mut c_void,
        Err(e) => {
            load_failed(path, &e);
            fail(format!("atl-native-bridge: {e}"));
            std::ptr::null_mut()
        }
    }
}

/// Pre-v7 entry, not called by ART 16: the Regular call type (as berberis forwards it).
///
/// # Safety
/// `name` is null or a NUL-terminated string (native_bridge.h).
pub unsafe fn getTrampoline(
    handle: *mut c_void,
    name: *const c_char,
    shorty: *const c_char,
    len: u32,
) -> *mut c_void {
    // SAFETY: same contract.
    unsafe { getTrampolineWithJNICallType(handle, name, shorty, len, kJNICallTypeRegular) }
}

/// The shorty a NativeActivity's create function is placed by: `void (ANativeActivity*, void* savedState, size_t savedStateSize)`, the size a pointer-wide word (native_activity.h).
const ACTIVITY_SHORTY: &[u8] = b"VLLL";

/// Whether a lookup with no shorty is one of AOSP's other native loaders', not a NativeActivity's: the Vulkan loader's layer entry points (libvulkan layers_extensions.cpp: `vk*` and `<layer>Get{Instance,Device}ProcAddr`) and the GLES layer loader's (libEGL egl_layers.h: `AndroidGLESLayer_*`). The bridge gives them no trampoline.
fn loader_lookup(name: &[u8]) -> bool {
    name.starts_with(b"vk")
        || name.ends_with(b"GetInstanceProcAddr")
        || name.ends_with(b"GetDeviceProcAddr")
        || name.starts_with(b"AndroidGLESLayer_")
}

/// What a guest function's first argument is, and the shorty it is placed by. ART calls `JNI_OnLoad` and `JNI_OnUnload` with a JavaVM (java_vm_ext.cc, through the trampoline lookup with no shorty); `@CriticalNative` methods get no env; every other method, a JNIEnv.
/// A named lookup with no shorty that is none of those is a NativeActivity's create function, whose name the app chooses (`android.app.func_name`; android_app_NativeActivity.cpp loadNativeCode_native).
fn down_kind<'s>(
    name: Option<&CStr>,
    shorty: Option<&'s [u8]>,
    jni_call_type: u32,
) -> (Down, Option<&'s [u8]>) {
    if name == Some(c"JNI_OnLoad") || name == Some(c"JNI_OnUnload") {
        (Down::Vm, shorty)
    } else if shorty.is_none() && name.is_some_and(|n| !loader_lookup(n.to_bytes())) {
        (Down::Activity, Some(ACTIVITY_SHORTY))
    } else if jni_call_type == kJNICallTypeCriticalNative {
        (Down::Plain, shorty)
    } else {
        (Down::Env, shorty)
    }
}

/// The JNI shorty of a method as ART passes it, or None. ART's `JNI_OnLoad` and `JNI_OnUnload` lookups pass NULL; the lookup of a method passes its shorty with `len` 0, so the string is read to its NUL.
///
/// # Safety
/// `shorty` is null or a NUL-terminated string (native_bridge.h).
unsafe fn shorty_arg(shorty: *const c_char) -> Option<Vec<u8>> {
    // SAFETY: the header's contract.
    (!shorty.is_null()).then(|| unsafe { CStr::from_ptr(shorty) }.to_bytes().to_vec())
}

/// The trampoline of guest function `f` (looked up as `name`, if it was), or null with the reason for `getError`.
fn trampoline(f: usize, name: Option<&CStr>, kind: Down, shorty: Option<&[u8]>) -> *mut c_void {
    loader::trampoline(f, name, kind, shorty)
        .map_err(fail)
        .map_or(std::ptr::null_mut(), |t| t as *mut c_void)
}

/// # Safety
/// `libpath` is null or a NUL-terminated string (native_bridge.h).
pub unsafe fn isSupported(libpath: *const c_char) -> bool {
    // SAFETY: the header's contract for `libpath`.
    let Some(path) = (unsafe { str_arg(libpath) }) else {
        return false;
    };
    let Some(machine) = engine_machine() else {
        return false;
    };
    let Ok(path) = path.to_str() else {
        return false;
    };
    apk::read(path).is_ok_and(|data| elf::classify(&data, machine) == Verdict::Bridged)
}

pub unsafe fn getAppEnv(_instruction_set: *const c_char) -> *const NativeBridgeRuntimeValues {
    std::ptr::null()
}

pub unsafe fn isCompatibleWith(bridge_version: u32) -> bool {
    bridge_version <= VERSION
}

/// ART asks for every signal after `initialize` (native_bridge_art_interface.cc `InitializeNativeBridge`, interface >= 2) and registers each answer as a sigchain special with a full mask and `SIGCHAIN_ALLOW_NORETURN`.
pub unsafe fn getSignalHandler(
    signal: i32,
) -> Option<unsafe extern "C" fn(i32, *mut siginfo_t, *mut c_void) -> bool> {
    engine::active().signal_handler(signal)
}

/// Guest `dlclose`; 0 or -1 with the text for `getError`.
pub unsafe fn unloadLibrary(handle: *mut c_void) -> i32 {
    match loader::unload(handle as usize) {
        Ok(()) => 0,
        Err(e) => {
            fail(format!("atl-native-bridge: {e}"));
            -1
        }
    }
}

/// The thread's last failure text; empty when none (libnativeloader `strdup`s it, so never null).
pub unsafe fn getError() -> *const c_char {
    LAST_ERROR.with(|e| e.borrow().as_ptr())
}

/// The ABI directory name of guest ISA `isa` (AOSP `Build.SUPPORTED_ABIS`; the rows of atl-property-service abilist.rs).
fn abi_of(isa: &str) -> Option<&'static str> {
    match isa {
        "x86_64" => Some("x86_64"),
        "arm64" => Some("arm64-v8a"),
        "arm" => Some("armeabi-v7a"),
        _ => None,
    }
}

/// Whether one `:`-separated entry of a library path names the guest's own ABI dir: a `lib/<isa>` component pair, or a zip entry `!/lib/<abi>`. Whole components only (Berberis's `strstr` would match `/lib/arm` in `/lib/arm64`).
fn names_own_dir(entry: &str, isa: &str, abi: &str) -> bool {
    let dir = entry
        .split('/')
        .collect::<Vec<_>>()
        .windows(2)
        .any(|w| w == ["lib", isa]);
    let zip = entry.split("!/").skip(1).any(|tail| {
        tail.strip_prefix("lib/")
            .is_some_and(|rest| rest.split('/').next() == Some(abi))
    });
    dir || zip
}

/// libnativeloader asks before it creates a namespace (`NativeBridgeIsPathSupported` on the app's search paths): true when an entry names the selected engine's own ABI dir. Never starts the guest.
///
/// # Safety
/// `library_path` is NULL or NUL-terminated (native_bridge.h).
pub unsafe fn isPathSupported(library_path: *const c_char) -> bool {
    // SAFETY: the header's contract for `library_path`.
    let Some(paths) = (unsafe { str_arg(library_path) }).and_then(|p| p.to_str().ok()) else {
        return false;
    };
    let isa = engine::active().guest_isa();
    let Some(abi) = abi_of(isa) else {
        return false;
    };
    paths.split(':').any(|e| names_own_dir(e, isa, abi))
}

pub unsafe fn unused_initAnonymousNamespace(_a: *const c_char, _b: *const c_char) -> bool {
    false
}

/// libnativeloader's `Create` (`native_loader_namespace.cpp`): the guest linker's namespace as a handle; NULL with the guest's text on refusal. A NULL parent is the guest's default namespace.
///
/// # Safety
/// Each string is NULL or NUL-terminated; `parent_ns` is a handle of this bridge or NULL (native_bridge.h).
pub unsafe fn createNamespace(
    name: *const c_char,
    ld_library_path: *const c_char,
    default_library_path: *const c_char,
    ty: u64,
    permitted_when_isolated_path: *const c_char,
    parent_ns: *mut native_bridge_namespace_t,
) -> *mut native_bridge_namespace_t {
    // SAFETY: the header's contract for each string.
    let (name, ld, default, permitted) = unsafe {
        (
            str_arg(name),
            str_arg(ld_library_path),
            str_arg(default_library_path),
            str_arg(permitted_when_isolated_path),
        )
    };
    let Some(name) = name else {
        fail("createNamespace: null name".into());
        return std::ptr::null_mut();
    };
    let parent = (!parent_ns.is_null()).then_some(parent_ns as usize);
    match loader::create_namespace(name, ld, default, ty, permitted, parent, &Config::installed) {
        Ok(ns) => ns as *mut native_bridge_namespace_t,
        Err(e) => {
            entry_failed("createNamespace", &e);
            fail(e);
            std::ptr::null_mut()
        }
    }
}

/// libnativeloader's `Link`: the guest links `from` to `to` (NULL: the default namespace) for the listed sonames.
///
/// # Safety
/// `from` and `to` are handles of this bridge (`to` may be NULL); `shared_libs_sonames` is NULL or NUL-terminated (native_bridge.h).
pub unsafe fn linkNamespaces(
    from: *mut native_bridge_namespace_t,
    to: *mut native_bridge_namespace_t,
    shared_libs_sonames: *const c_char,
) -> bool {
    // SAFETY: the header's contract for `shared_libs_sonames`.
    let sonames = unsafe { str_arg(shared_libs_sonames) };
    if from.is_null() {
        fail("linkNamespaces: null namespace".into());
        return false;
    }
    let to = (!to.is_null()).then_some(to as usize);
    match loader::link_namespaces(from as usize, to, sonames, &Config::installed) {
        Ok(()) => true,
        Err(e) => {
            entry_failed("linkNamespaces", &e);
            fail(e);
            false
        }
    }
}

/// libnativeloader's `Load` (`NativeBridgeLoadLibraryExt(lib, RTLD_NOW, ns)`): the guest's namespace load; NULL `ns` is the default namespace. The guest's `RTLD_NOW` applies, whatever flag ART passes.
///
/// # Safety
/// As `loadLibrary`; `ns` is a handle of this bridge or NULL.
pub unsafe fn loadLibraryExt(
    libpath: *const c_char,
    _flag: i32,
    ns: *mut native_bridge_namespace_t,
) -> *mut c_void {
    // SAFETY: the header's contract for `libpath`.
    let Some(path) = (unsafe { str_arg(libpath) }) else {
        fail("loadLibraryExt: null path".into());
        return std::ptr::null_mut();
    };
    let path = Path::new(OsStr::from_bytes(path.to_bytes()));
    // an `<apk>!/<entry>` the guest linker would refuse: refused here by name, as `loadLibrary` does
    if let Err(e) = path.to_str().map_or(Ok(()), |p| {
        apk::check_mappable(p, engine::image::page() as u64)
    }) {
        load_failed(path, &e);
        fail(e);
        return std::ptr::null_mut();
    }
    let ns = (!ns.is_null()).then_some(ns as usize);
    match loader::load_in(path, ns, &Config::installed) {
        Ok(h) => h as *mut c_void,
        Err(e) => {
            load_failed(path, &e);
            fail(e);
            std::ptr::null_mut()
        }
    }
}

/// `getVendorNamespace` is the exported `sphal` (libnativebridge answers it through `getExportedNamespace` below v5).
///
/// # Safety
/// No arguments (native_bridge.h).
pub unsafe fn getVendorNamespace() -> *mut native_bridge_namespace_t {
    // SAFETY: a NUL-terminated literal.
    unsafe { getExportedNamespace(c"sphal".as_ptr()) }
}

/// The guest's exported namespace `name` (`system`, `default`, `sphal`): its handle, or NULL. NULL with an empty text when the guest exports none.
///
/// # Safety
/// `name` is NULL or NUL-terminated (native_bridge.h).
pub unsafe fn getExportedNamespace(name: *const c_char) -> *mut native_bridge_namespace_t {
    // SAFETY: the header's contract for `name`.
    let Some(name) = (unsafe { str_arg(name) }) else {
        fail("getExportedNamespace: null name".into());
        return std::ptr::null_mut();
    };
    match loader::exported_namespace(name, &Config::installed) {
        Ok(0) => {
            fail(String::new());
            std::ptr::null_mut()
        }
        Ok(ns) => ns as *mut native_bridge_namespace_t,
        Err(e) => {
            entry_failed("getExportedNamespace", &e);
            fail(e);
            std::ptr::null_mut()
        }
    }
}

pub unsafe fn preZygoteFork() {}

/// Guest `dlsym` -> a down trampoline whose crossing hands the guest its own env/vm (engine/jni.rs) and places the arguments by the shorty (QEMU: dispatch.rs `down_params`; identity passes them through).
///
/// # Safety
/// `name` is null or a NUL-terminated string, `shorty` null or NUL-terminated (native_bridge.h).
pub unsafe fn getTrampolineWithJNICallType(
    handle: *mut c_void,
    name: *const c_char,
    shorty: *const c_char,
    _len: u32,
    jni_call_type: u32,
) -> *mut c_void {
    // SAFETY: the header's contract.
    let Some(name) = (unsafe { str_arg(name) }) else {
        return std::ptr::null_mut();
    };
    // SAFETY: the header's contract.
    let shorty = unsafe { shorty_arg(shorty) };
    loader::symbol(handle as usize, name).map_or(std::ptr::null_mut(), |f| {
        let (kind, shorty) = down_kind(Some(name), shorty.as_deref(), jni_call_type);
        trampoline(f, Some(name), kind, shorty)
    })
}

/// `RegisterNatives` with a guest pointer (jni_internal.cc, after `isNativeBridgeFunctionPointer`): the same trampoline as a looked-up method.
///
/// # Safety
/// `shorty` is null or NUL-terminated (native_bridge.h).
pub unsafe fn getTrampolineForFunctionPointer(
    method: *const c_void,
    shorty: *const c_char,
    _len: u32,
    jni_call_type: u32,
) -> *mut c_void {
    // SAFETY: the header's contract.
    let shorty = unsafe { shorty_arg(shorty) };
    let (kind, shorty) = down_kind(None, shorty.as_deref(), jni_call_type);
    trampoline(method as usize, None, kind, shorty)
}

/// Whether `method` is guest code: inside an object the guest linker loaded.
pub unsafe fn isNativeBridgeFunctionPointer(method: *const c_void) -> bool {
    // deliberate break of gate 4.4: ART then registers the guest pointer as host code
    if cfg!(atl_nb_nbfp_false) {
        return false;
    }
    loader::is_guest_code(method as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NativeActivity's lookup, by the NDK's default name and by an app's own; ART's and the loaders' lookups with no shorty stay what they were.
    #[test]
    fn a_named_lookup_with_no_shorty_is_a_native_activity() {
        let kind = |name: &CStr| down_kind(Some(name), None, kJNICallTypeRegular);
        for name in [c"ANativeActivity_onCreate", c"atl_activity_create"] {
            assert_eq!(kind(name), (Down::Activity, Some(&b"VLLL"[..])));
        }
        assert_eq!(kind(c"JNI_OnLoad"), (Down::Vm, None));
        assert_eq!(kind(c"JNI_OnUnload"), (Down::Vm, None));
        for name in [
            c"vkEnumerateInstanceLayerProperties",
            c"VK_LAYER_xGetInstanceProcAddr",
            c"VK_LAYER_xGetDeviceProcAddr",
            c"AndroidGLESLayer_Initialize",
        ] {
            assert_eq!(kind(name), (Down::Env, None));
        }
        assert_eq!(
            down_kind(None, Some(b"V"), kJNICallTypeRegular),
            (Down::Env, Some(&b"V"[..]))
        );
    }

    #[test]
    fn load_diag_names_no_directory() {
        let (key, cause) = load_diag(
            Path::new("/d/app/x/base.apk!/lib/x86_64/liba.so"),
            "/d/app/x/base.apk: entry lib/x86_64/liba.so is compressed",
        );
        assert_eq!(key, "native-bridge.load:liba.so");
        assert_eq!(cause, "base.apk: entry lib/x86_64/liba.so is compressed");
        let (_, cause) = load_diag(
            Path::new("/d/lib/libb.so"),
            "guest dlopen /d/lib/libb.so: dlopen failed: cannot locate symbol \"f\" referenced by \"/d/lib/libb.so\"...",
        );
        assert_eq!(
            cause,
            "guest dlopen libb.so: dlopen failed: cannot locate symbol \"f\" referenced by \"libb.so\"..."
        );
    }

    #[test]
    fn table_routes_without_a_guest() {
        let itf = &NativeBridgeItf;
        assert_eq!(itf.version, VERSION);
        let path = c"/data/app/lib/x86_64/libatl-jni-test.so";
        // SAFETY: entries called with valid NUL-terminated strings, as libnativeloader does.
        unsafe {
            assert!(itf.isCompatibleWith.unwrap()(3));
            assert!(!itf.isCompatibleWith.unwrap()(VERSION + 1));
            // identity wraps host handlers at install, no sigchain special; a host without identity defaults to QEMU, whose fault entry handles SIGSEGV (riscv64 under qemu-user, rv-qemu)
            assert_eq!(
                itf.getSignalHandler.unwrap()(libc::SIGSEGV).is_some(),
                !cfg!(atl_nb_identity)
            );
            // no guest installed on a build host: the start fails and says why
            assert!(itf.loadLibrary.unwrap()(path.as_ptr(), 2).is_null());
            let err = CStr::from_ptr(itf.getError.unwrap()()).to_str().unwrap();
            assert!(err.contains("guest start failed"), "{err}");
            // a glibc object (this test binary) is not ours
            assert!(!itf.isSupported.unwrap()(c"/proc/self/exe".as_ptr()));
            assert!(!itf.isSupported.unwrap()(std::ptr::null()));
        }
    }

    #[test]
    fn library_path_names_the_own_abi_dir() {
        // literal AOSP layouts: the own dir (both forms) is true; the sibling width and "" are false
        assert!(names_own_dir("app/lib/x86_64", "x86_64", "x86_64"));
        assert!(names_own_dir("app/lib/arm64", "arm64", "arm64-v8a"));
        assert!(names_own_dir(
            "app/base.apk!/lib/arm64-v8a",
            "arm64",
            "arm64-v8a"
        ));
        assert!(!names_own_dir("app/lib/arm", "arm64", "arm64-v8a"));
        assert!(!names_own_dir("app/lib/arm64", "arm", "armeabi-v7a"));
        assert!(!names_own_dir("", "x86_64", "x86_64"));
        // LN7-1: the system WebView provider's classloader path under identity (LN7-0 U3, product-clns-2): its old `<code>/lib/<isa>` dir is claimed, its platform lib dir is not
        assert!(names_own_dir(
            "/product/app/webview/lib/x86_64",
            "x86_64",
            "x86_64"
        ));
        assert!(
            !"/system/lib64:/product/lib64:/system/product/lib64"
                .split(':')
                .any(|e| names_own_dir(e, "x86_64", "x86_64"))
        );
        assert_eq!(abi_of("arm64"), Some("arm64-v8a"));
        assert_eq!(abi_of("riscv64"), None);
    }
}
