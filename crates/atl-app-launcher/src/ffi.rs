// SPDX-License-Identifier: AGPL-3.0-or-later
//! The C side: glibc's loader and signal API, the JNI invocation API, liblog and bionic's API, each function typed by the header that declares it (build.rs).
//! Each entry converts to safe values at once; the launcher's logic (`main`, `args`, `log`) stays safe.

use core::ffi::{CStr, c_char, c_int, c_long, c_void};
use std::borrow::Cow;
use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::generated::{
    binder_process, dlfcn, invoked_vm, jni, jni_invocation, lib_names, libdl_android,
    log as liblog, signal, syscall as sys, system_properties, unistd,
};
use crate::log::{self, Level, Record};

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *mut c_char;
    fn syscall(number: c_long, ...) -> c_long;
    fn getpid() -> c_int;
    fn sigfillset(set: *mut signal::__sigset_t) -> c_int;
    fn sigemptyset(set: *mut signal::__sigset_t) -> c_int;
    fn sigaddset(set: *mut signal::__sigset_t, sig: c_int) -> c_int;
    fn sigprocmask(
        how: c_int,
        set: *const signal::__sigset_t,
        old: *mut signal::__sigset_t,
    ) -> c_int;
    fn sigaltstack(stack: *const signal::stack_t, old: *mut signal::stack_t) -> c_int;
}
// the declarations above have the host headers' signatures
const _: dlfcn::dlopen = dlopen;
const _: dlfcn::dlsym = dlsym;
const _: dlfcn::dlerror = dlerror;
const _: unistd::syscall = syscall;
const _: unistd::getpid = getpid;
const _: signal::sigfillset = sigfillset;
const _: signal::sigaltstack = sigaltstack;

/// The runtime's loader library, by soname: dalvikvm links it (art/dalvikvm Android.bp), found on the library path as the converter's staged ART lays it out.
/// Every function the launcher calls is looked up in it and the libraries it links (dlsym on its handle searches them, in load order): libnativehelper's own, liblog's, and the libc provider's (atl-bionic: system properties, libdl_android).
const NATIVEHELPER: &CStr = c"libnativehelper.so";

/// The process's last `dlerror`, or a placeholder.
fn dl_error() -> String {
    // SAFETY: dlerror takes no arguments; its result is null or a NUL-terminated string valid until the next dl call on this thread, copied at once
    let e = unsafe { dlerror() };
    if e.is_null() {
        "(no dlerror)".to_owned()
    } else {
        // SAFETY: non-null: a NUL-terminated string (above)
        unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
    }
}

/// The ART-side functions, resolved once.
pub struct Runtime {
    jni_invocation_create: jni_invocation::JniInvocationCreate,
    jni_invocation_init: jni_invocation::JniInvocationInit,
    create_java_vm: jni::JNI_CreateJavaVM,
    set_logger: liblog::__android_log_set_logger,
    properties_init: system_properties::__system_properties_init,
    set_target_sdk: libdl_android::android_set_application_target_sdk_version,
    property_get: system_properties::__system_property_get,
}

/// `name` in `handle`'s library and its dependencies, as `F`.
///
/// # Safety
/// `F` is the C function-pointer type of `name`; `handle` a live `dlopen` handle.
unsafe fn sym<F: Copy>(handle: *mut c_void, name: &CStr) -> Result<F> {
    const {
        assert!(size_of::<F>() == size_of::<*mut c_void>());
    }
    // SAFETY: a live handle and a NUL-terminated name (caller)
    let p = unsafe { dlsym(handle, name.as_ptr()) };
    ensure!(!p.is_null(), "{}: {}", name.to_string_lossy(), dl_error());
    // SAFETY: a function's address, F its pointer type of the same size (caller, asserted above)
    Ok(unsafe { core::mem::transmute_copy::<*mut c_void, F>(&p) })
}

impl Runtime {
    /// Loads libnativehelper (`RTLD_LOCAL`: libraries ART loads later still bind the same liblog and libc provider, glibc deduplicating by soname; global scope stays glibc + libsigchain, main.rs) and resolves every function.
    pub fn load() -> Result<Self> {
        // SAFETY: a NUL-terminated soname and the header's flag values
        let h = unsafe { dlopen(NATIVEHELPER.as_ptr(), dlfcn::RTLD_NOW | dlfcn::RTLD_LOCAL) };
        ensure!(!h.is_null(), "loading the runtime: {}", dl_error());
        // SAFETY: each F is the generated type of the function of that name (build.rs `IMPORTS`); h is live (never closed)
        unsafe {
            Ok(Runtime {
                jni_invocation_create: sym(h, c"JniInvocationCreate")?,
                jni_invocation_init: sym(h, c"JniInvocationInit")?,
                create_java_vm: sym(h, c"JNI_CreateJavaVM")?,
                set_logger: sym(h, c"__android_log_set_logger")?,
                properties_init: sym(h, c"__system_properties_init")?,
                set_target_sdk: sym(h, c"android_set_application_target_sdk_version")?,
                property_get: sym(h, c"__system_property_get")?,
            })
        }
    }

    /// bionic `__system_properties_init`: true once the process's property area is mapped.
    pub fn has_property_area(&self) -> bool {
        // SAFETY: no arguments; callable any time (bionic maps the area or reports failure)
        unsafe { (self.properties_init)() == 0 }
    }

    /// bionic `__system_property_get`: the value of `name`, None when unset or empty.
    pub fn property(&self, name: &CStr) -> Option<String> {
        let mut value = [0 as c_char; system_properties::PROP_VALUE_MAX as usize];
        // SAFETY: a NUL-terminated name and a buffer of PROP_VALUE_MAX bytes, bionic's contract for `__system_property_get`
        let len = unsafe { (self.property_get)(name.as_ptr(), value.as_mut_ptr()) };
        if len <= 0 {
            return None;
        }
        // SAFETY: bionic wrote a NUL-terminated value into the buffer
        let text = unsafe { CStr::from_ptr(value.as_ptr()) }.to_string_lossy();
        (!text.is_empty()).then(|| text.into_owned())
    }

    /// dalvikvm's start: libnativehelper picks and loads the runtime library (`JniInvocationInit`, null = its default), then `JNI_CreateJavaVM`; the calling thread becomes the main thread.
    pub fn create_vm(&self, options: &[CString]) -> Result<Vm> {
        // SAFETY: no arguments; the instance lives for the process (dalvikvm keeps its JniInvocation until exit)
        let invocation = unsafe { (self.jni_invocation_create)() };
        ensure!(!invocation.is_null(), "JniInvocationCreate failed");
        // SAFETY: a live instance; null library = libnativehelper's default choice
        let ok = unsafe { (self.jni_invocation_init)(invocation, core::ptr::null()) };
        ensure!(ok, "failed to initialize the JNI invocation API");
        let mut opts: Vec<jni::JavaVMOption> = options
            .iter()
            .map(|o| jni::JavaVMOption {
                optionString: o.as_ptr(),
                extraInfo: core::ptr::null_mut(),
            })
            .collect();
        let mut init = jni::JavaVMInitArgs {
            version: jni::JNI_VERSION_1_6,
            nOptions: i32::try_from(opts.len()).context("too many VM options")?,
            options: opts.as_mut_ptr(),
            ignoreUnrecognized: jni::JNI_FALSE as u8,
        };
        let mut vm = core::ptr::null_mut();
        let mut env = core::ptr::null_mut();
        // SAFETY: out-pointers to locals; init and the option strings it points to outlive the call
        let rc =
            unsafe { (self.create_java_vm)(&mut vm, &mut env, (&raw mut init).cast::<c_void>()) };
        ensure!(
            rc == jni::JNI_OK && !vm.is_null() && !env.is_null(),
            "failed to initialize runtime (check log for details): JNI_CreateJavaVM returned {rc}"
        );
        Ok(Vm { vm, env })
    }

    /// Makes `logger` liblog's logger, replacing the one ART's InitLogging installed.
    pub fn install_logger(&self) {
        // SAFETY: a logger of the header's type, valid for the process
        unsafe { (self.set_logger)(Some(logger)) }
    }

    pub fn set_target_sdk(&self, target: i32) {
        // SAFETY: an int; bionic stores it
        unsafe { (self.set_target_sdk)(target) }
    }
}

/// libandroid_runtime by soname, found on the library path as libnativehelper is (app_process links it; the launcher loads it in app mode only). libbinder_ndk is one of its
/// dependencies, so dlsym on its handle finds the binder process API too.
const ANDROID_RUNTIME: &CStr = c"libandroid_runtime.so";

/// App mode's native side (lib.rs 5a, 5b), resolved once.
pub struct AndroidRuntime {
    attach: invoked_vm::AndroidRuntimeAttachInvokedVm,
    start_thread_pool: binder_process::ABinderProcess_startThreadPool,
    zygote_child_launch: unsafe extern "C" fn(*mut usize) -> *const u8,
}

impl AndroidRuntime {
    /// Loads libandroid_runtime (`RTLD_LOCAL`: libraries loaded later reach the same libbinder by soname, as `Runtime::load`) and resolves both functions.
    pub fn load() -> Result<Self> {
        // SAFETY: a NUL-terminated soname and the header's flag values
        let h = unsafe {
            dlopen(
                ANDROID_RUNTIME.as_ptr(),
                dlfcn::RTLD_NOW | dlfcn::RTLD_LOCAL,
            )
        };
        ensure!(!h.is_null(), "loading libandroid_runtime: {}", dl_error());
        // SAFETY: each F is the generated type of the function of that name (build.rs `IMPORTS`); h is live (never closed)
        unsafe {
            Ok(AndroidRuntime {
                attach: sym(h, c"AndroidRuntimeAttachInvokedVm")?,
                start_thread_pool: sym(h, c"ABinderProcess_startThreadPool")?,
                // atl-android-runtime zygote.rs, linked into libandroid_runtime: no header declares it
                zygote_child_launch: sym(h, c"atl_zygote_child_launch")?,
            })
        }
    }

    /// `AndroidRuntimeAttachInvokedVm` for `vm`, with argv's memory as app_main computes it (computeArgBlockSize: argv[0] to the end of the last argument), which setArgv0 rewrites
    /// to the process name. argv[0] is glibc's `program_invocation_name`; the arguments are contiguous there, each NUL-terminated.
    /// `on_zygote_init`: what the runtime's onZygoteInit runs (patch 0003; lib.rs `on_zygote_init`), None: nothing.
    pub fn attach(&self, vm: &Vm, on_zygote_init: Option<unsafe extern "C" fn()>) -> Result<()> {
        let soname = CString::new(lib_names::LIBC_SO).context("libc soname")?;
        // SAFETY: a NUL-terminated soname and the header's flag values; RTLD_NOLOAD only finds the libc already mapped
        let libc = unsafe { dlopen(soname.as_ptr(), dlfcn::RTLD_LAZY | dlfcn::RTLD_NOLOAD) };
        ensure!(!libc.is_null(), "finding libc: {}", dl_error());
        // SAFETY: a live handle and a NUL-terminated name
        let name = unsafe { dlsym(libc, c"program_invocation_name".as_ptr()) };
        ensure!(!name.is_null(), "program_invocation_name: {}", dl_error());
        // SAFETY: glibc's `char *program_invocation_name`, set to argv[0] before main
        let start = unsafe { *name.cast::<*mut c_char>() };
        ensure!(!start.is_null(), "no argv[0]");
        let len: usize = std::env::args_os().map(|a| a.len() + 1).sum();
        // SAFETY: the main thread's JNIEnv, as the patch's declaration takes it (its own JNIEnv type, the same jni.h); the argument block is argv's, writable for the process's life
        let rc = unsafe { (self.attach)(vm.env.cast(), start, len, on_zygote_init) };
        ensure!(
            rc == 0,
            "AndroidRuntimeAttachInvokedVm returned {rc} (startReg failed?)"
        );
        Ok(())
    }

    /// This zygote child's launcher options (atl-android-runtime `atl_zygote_child_launch`); None in a process without them.
    pub fn zygote_child_launch(&self) -> Option<Vec<std::ffi::OsString>> {
        use std::os::unix::ffi::OsStringExt;
        let mut len = 0;
        // SAFETY: a writable out pointer, the function's contract
        let p = unsafe { (self.zygote_child_launch)(&mut len) };
        if p.is_null() {
            return None;
        }
        // SAFETY: the callee's bytes, `len` of them, never changed and valid for the process's life
        let bytes = unsafe { core::slice::from_raw_parts(p, len) };
        Some(
            bytes
                .split_inclusive(|&b| b == 0)
                .map(|o| o.strip_suffix(b"\0").unwrap_or(o))
                .map(|o| std::ffi::OsString::from_vec(o.to_vec()))
                .collect(),
        )
    }

    /// libbinder's thread pool (AppRuntime::onZygoteInit); idempotent in libbinder.
    pub fn start_thread_pool(&self) {
        // SAFETY: no arguments; the process's binder state is libbinder's own
        unsafe { (self.start_thread_pool)() }
    }
}

/// liblog's logger: the message as a C6 record, written whole. liblog filtered it already (`log` module).
extern "C" fn logger(message: *const liblog::__android_log_message) {
    // SAFETY: liblog passes its message, valid for this call, or null
    let Some(m) = (unsafe { message.as_ref() }) else {
        return;
    };
    let text = |p: *const c_char| -> Option<Cow<'_, str>> {
        // SAFETY: liblog's strings are NUL-terminated and live for this call
        (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy())
    };
    let tag = text(m.tag);
    let file = text(m.file);
    let body = text(m.message);
    let monotonic = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    log::write(&Record {
        monotonic: core::time::Duration::new(
            u64::try_from(monotonic.tv_sec).unwrap_or(0),
            u32::try_from(monotonic.tv_nsec).unwrap_or(0),
        ),
        realtime: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default(),
        pid: std::process::id(),
        tid: rustix::thread::gettid().as_raw_nonzero().get(),
        source: log::LIBLOG,
        tag: tag.as_deref().unwrap_or(""),
        level: Level::from_priority(m.priority),
        location: file.as_deref().map(|f| (f, m.line)),
        message: body.as_deref().unwrap_or(""),
    });
}

type Env = *mut *const jni::JNINativeInterface;
/// jni.h's reference and method-ID types as the generated table spells them (references are `void *` there).
pub(crate) type JClass = *mut c_void;
pub(crate) type JString = *mut c_void;
pub(crate) type JMethod = *mut jni::_jmethodID;
pub(crate) type JField = *mut jni::_jfieldID;
pub(crate) type JObject = *mut c_void;
pub(crate) use jni::jvalue as JValue;

/// Calls the JNIEnv function `$f` of `$env` with the rest as arguments; inside an unsafe block, under that function's JNI contract.
macro_rules! jni_call {
    ($env:expr, $f:ident $(, $arg:expr)* $(,)?) => {{
        let env: Env = $env;
        let f = (**env).$f.expect(concat!("JNIEnv has no ", stringify!($f)));
        f(env $(, $arg)*)
    }};
}

/// A created VM and its main thread's JNIEnv.
pub struct Vm {
    vm: *mut *const jni::JNIInvokeInterface,
    env: Env,
}

/// The created VM's `JavaVM*`, which any thread may use (JNI invocation API: a JavaVM is shared between threads, a JNIEnv is not). Only the compositor's threads (feature `converter`) use it.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "converter"), allow(dead_code))]
pub struct VmHandle(*mut *const jni::JNIInvokeInterface);

// SAFETY: the JNI specification makes the JavaVM pointer valid and usable on every thread for the VM's life, which is the process's
unsafe impl Send for VmHandle {}
// SAFETY: as above: the invocation interface is thread-safe
unsafe impl Sync for VmHandle {}

#[cfg(feature = "converter")]
impl VmHandle {
    /// The pointer; a method so a closure captures the whole (Send) handle, not its raw field.
    fn raw(self) -> *mut *const jni::JNIInvokeInterface {
        self.0
    }

    /// Runs `f` on a new thread called `name` that is attached to the VM (`AttachCurrentThread`, as libandroid_runtime's javaCreateThreadEtc makes a binder thread), detached when `f` returns.
    /// Native code that calls back into Java (libgui's SurfaceControl listeners) finds the JNIEnv of the thread it runs on.
    pub fn spawn_attached(self, name: &str, f: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let vm = self.raw();
                let mut env: Env = core::ptr::null_mut();
                // SAFETY: the VM's own invoke table, valid for the process's life
                let (attach, detach) =
                    unsafe { ((**vm).AttachCurrentThread, (**vm).DetachCurrentThread) };
                let (Some(attach), Some(detach)) = (attach, detach) else {
                    let _ = writeln!(
                        std::io::stderr(),
                        "atl-app-launcher: the VM has no AttachCurrentThread"
                    );
                    return;
                };
                // SAFETY: a live VM, a writable out pointer, no thread arguments (a null name and group)
                if unsafe { attach(vm, &mut env, core::ptr::null_mut()) } != jni::JNI_OK {
                    let _ = writeln!(
                        std::io::stderr(),
                        "atl-app-launcher: AttachCurrentThread failed for {:?}",
                        std::thread::current().name()
                    );
                    return;
                }
                f();
                // SAFETY: attached above, from this thread
                unsafe { detach(vm) };
            })
            .map(|_| ())
    }

    /// Runs `f` with a [`Vm`] view of the calling thread's JNIEnv (`GetEnv`), inside a local frame: a native thread such as a binder thread has no Java frame that would free its local
    /// references. Fails on a thread not attached to the VM. The view's helpers say "the main thread's env"; here it is this thread's, which JNI allows for every call they make.
    pub fn on_this_thread<T>(self, f: impl FnOnce(&Vm) -> Result<T>) -> Result<T> {
        let vm = self.raw();
        let mut env: *mut c_void = core::ptr::null_mut();
        // SAFETY: the VM's own invoke table, valid for the process's life
        let get_env = unsafe { (**vm).GetEnv }.context("the VM has no GetEnv")?;
        // SAFETY: a live VM and a writable out pointer
        let rc = unsafe { get_env(vm, &mut env, jni::JNI_VERSION_1_6) };
        ensure!(
            rc == jni::JNI_OK && !env.is_null(),
            "thread not attached to the VM (GetEnv {rc})"
        );
        let view = Vm {
            vm,
            env: env.cast(),
        };
        view.frame(|| f(&view))
    }
}

const EXIT_FAILURE: i32 = 1;

/// A package dir or APK file as AOSP's PackageLite describes it (`Vm::parse_lite`): the PackageLite object `install_natives` reads (the split names reach the output in the PackageInfo).
/// `lite` is a local reference of the main thread: valid until the VM is shut down, so the caller drops this first.
pub struct Cluster<'vm> {
    vm: &'vm Vm,
    lite: JObject,
}

/// AOSP's install-path decision for a package's native code (`Cluster::install_natives`).
pub struct Natives {
    /// `primaryCpuAbi`; None without native code.
    pub primary_abi: Option<String>,
    /// The dir the primary ABI's libraries were copied to; None when nothing was copied: no native code, or `extractNativeLibs` false (the libraries load from the APK).
    pub lib_dir: Option<PathBuf>,
    /// `secondaryCpuAbi`: the other width's ABI of a multi-arch package that carries both; None otherwise.
    pub secondary_abi: Option<String>,
    /// The dir the secondary ABI's libraries were copied to, as `lib_dir`.
    pub secondary_lib_dir: Option<PathBuf>,
}

impl Natives {
    /// No native code: no ABI, nothing copied.
    fn none() -> Natives {
        Natives {
            primary_abi: None,
            lib_dir: None,
            secondary_abi: None,
            secondary_lib_dir: None,
        }
    }
}

/// PackageManager install codes of the native path (core/java/android/content/pm/PackageManager.java: 2104, 2122, 2258, 2485, 2518, 2528, 2660).
const INSTALL_SUCCEEDED: i32 = 1;
const INSTALL_FAILED_INVALID_APK: i32 = -2;
const INSTALL_FAILED_CPU_ABI_INCOMPATIBLE: i32 = -16;
const INSTALL_FAILED_INTERNAL_ERROR: i32 = -110;
const INSTALL_FAILED_NO_MATCHING_ABIS: i32 = -113;
const NO_NATIVE_LIBRARIES: i32 = -114;
const INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS: i32 = -131;
/// `Build.VERSION_CODES.VANILLA_ICE_CREAM`: the first target SDK whose multi-arch package must match every natively supported ABI (derivePackageAbi:391-393).
const VANILLA_ICE_CREAM: i32 = 35;

/// The installer's error for an install code of the native path.
fn native_error(code: i32) -> anyhow::Error {
    let name = match code {
        INSTALL_FAILED_INVALID_APK => "INSTALL_FAILED_INVALID_APK",
        INSTALL_FAILED_CPU_ABI_INCOMPATIBLE => "INSTALL_FAILED_CPU_ABI_INCOMPATIBLE",
        INSTALL_FAILED_INTERNAL_ERROR => "INSTALL_FAILED_INTERNAL_ERROR",
        INSTALL_FAILED_NO_MATCHING_ABIS => "INSTALL_FAILED_NO_MATCHING_ABIS",
        INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS => {
            "INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS"
        }
        _ => "unnamed",
    };
    anyhow!("native error {code}: {name}")
}

/// One ABI of a multi-arch package's choice: its name and, when its libraries were extracted, their dir `lib_root/<isa>`.
struct Pick {
    abi: String,
    dir: Option<PathBuf>,
}

/// `NativeLibraryHelper` over one package's handle: the derive step's two calls and the library dir they fill.
struct Derive<'a> {
    vm: &'a Vm,
    helper: JClass,
    handle: JObject,
    lib_root: Option<&'a Path>,
}

impl Derive<'_> {
    /// `findSupportedAbi(handle, list)`: the index of the first ABI of `list` the package carries (or a negative install code).
    fn find(&self, list: JObject) -> Result<i32> {
        let vm = self.vm;
        let find = vm.method(
            self.helper,
            c"findSupportedAbi",
            c"(Lcom/android/internal/content/NativeLibraryHelper$Handle;[Ljava/lang/String;)I",
            true,
        )?;
        vm.call_static_int(
            self.helper,
            find,
            &[jni::jvalue { l: self.handle }, jni::jvalue { l: list }],
            "findSupportedAbi",
        )
    }

    /// `copyNativeBinariesForSupportedAbi(handle, lib_root, list, isa-specific subdirs, not incremental)`: finds the ABI as `find` does, copies its libraries to `lib_root/<isa>`, returns its index.
    fn copy(&self, list: JObject) -> Result<i32> {
        let vm = self.vm;
        let copy = vm.method(
            self.helper,
            c"copyNativeBinariesForSupportedAbi",
            c"(Lcom/android/internal/content/NativeLibraryHelper$Handle;Ljava/io/File;[Ljava/lang/String;ZZ)I",
            true,
        )?;
        let root = vm.file(self.lib_root.context("no library root to copy into")?)?;
        vm.call_static_int(
            self.helper,
            copy,
            &[
                jni::jvalue { l: self.handle },
                jni::jvalue { l: root },
                jni::jvalue { l: list },
                jni::jvalue { z: 1 },
                jni::jvalue { z: 0 },
            ],
            "copyNativeBinariesForSupportedAbi",
        )
    }

    /// The library dir of the ABI `list[index]`: `lib_root/<isa>` (deriveNativeLibraryPaths).
    fn lib_dir(&self, list: JObject, index: i32) -> Result<PathBuf> {
        let vm = self.vm;
        let abi = vm.array_get(list, index)?;
        let isa = self.instruction_set(abi)?;
        Ok(self
            .lib_root
            .context("no library root")?
            .join(vm.string(isa)?.context("null instruction set")?))
    }

    /// `VMRuntime.getInstructionSet(abi)`.
    fn instruction_set(&self, abi: JObject) -> Result<JObject> {
        let vm = self.vm;
        let runtime = vm.find_class(c"dalvik/system/VMRuntime")?;
        let isa_of = vm.method(
            runtime,
            c"getInstructionSet",
            c"(Ljava/lang/String;)Ljava/lang/String;",
            true,
        )?;
        vm.call_static_object(
            runtime,
            isa_of,
            &[jni::jvalue { l: abi }],
            "VMRuntime.getInstructionSet",
        )
    }

    /// The derive step's ABI index for `list` (derivePackageAbi:420-433, 538-545): `copy` with `extract`, else `find`.
    /// `installed` (the boot scan of an installed package, no copy at all): `find` alone, and `copy` only when the chosen ABI's dir is missing.
    fn choose(&self, list: JObject, extract: bool, installed: bool) -> Result<i32> {
        match (extract, installed) {
            (false, _) => self.find(list),
            (true, false) => self.copy(list),
            (true, true) => {
                let found = self.find(list)?;
                if found >= 0 && !self.lib_dir(list, found)?.is_dir() {
                    self.copy(list)
                } else {
                    Ok(found)
                }
            }
        }
    }

    /// `getNativelySupportedAbis(list)` (PackageAbiHelperImpl:317-331): the ABIs of `list` whose instruction set has no `ro.dalvik.vm.isa.<isa>` property, which a native bridge sets for an ISA it emulates.
    fn natively_supported(&self, list: JObject) -> Result<JObject> {
        let vm = self.vm;
        let props = vm.find_class(c"android/os/SystemProperties")?;
        let get = vm.method(
            props,
            c"get",
            c"(Ljava/lang/String;)Ljava/lang/String;",
            true,
        )?;
        let mut kept = Vec::new();
        for i in 0..vm.array_len(list)? {
            let abi = vm.array_get(list, i)?;
            let isa = vm.string(self.instruction_set(abi)?)?.context("null ISA")?;
            let key = vm.new_string(&format!("ro.dalvik.vm.isa.{isa}"))?;
            let translated = vm.call_static_object(
                props,
                get,
                &[jni::jvalue { l: key }],
                "SystemProperties.get",
            )?;
            if vm.string(translated)?.is_none_or(|t| t.is_empty()) {
                kept.push(CString::new(vm.string(abi)?.context("null ABI name")?)?);
            }
        }
        vm.string_array(kept.iter().map(CString::as_c_str))
            .map_err(|e| anyhow!(e))
    }
}

impl Cluster<'_> {
    /// Installer slice M2: the native code of this package dir on AOSP's install path, `PackageAbiHelperImpl.derivePackageAbi` (called at InstallPackageHelper.java:1952).
    /// `Handle.create(lite)`; the device's `Build.SUPPORTED_ABIS` (RenderScript bitcode on a 64-bit device: the 32-bit list, derivePackageAbi:481-494); with `extractNativeLibs` `copyNativeBinariesForSupportedAbi` into `lib_root/<isa>` (it finds the ABI and returns its index), else `findSupportedAbi` alone.
    /// A multi-arch package derives both widths (`derive_multi_arch`: the 64-bit list's ABI is primary, the 32-bit list's secondary, swapped by `use32bitAbi`).
    /// No `lib_root`: a system copy as PMS's system scan derives it (ScanPackageUtils -> derivePackageAbi with `extractLibs` false, shouldExtractLibs): nothing is copied or checked for copying, the ABIs are the APK's.
    /// `lib_root` stands for AOSP's cluster `<codePath>/lib` (deriveNativeLibraryPaths:209); its parent must exist (createNativeLibrarySubdir makes one level).
    /// A no-match is `native error -113: INSTALL_FAILED_NO_MATCHING_ABIS`; a Java exception is described on stderr.
    /// `partial_multi_arch` (desktop adaptation, atld `--partial-multi-arch`): a multi-arch package does not have to match every natively supported ABI, whatever its target SDK (`derive_multi_arch`); off = AOSP.
    /// `installed`: the dir is an installed package's code and `lib_root` its library root, as PMS's boot scan sees it without SCAN_FIRST_BOOT_OR_UPGRADE (ScanPackageUtils:156-175, 342-349): no copy at
    /// all, the ABI the install chose (`findSupportedAbi`: the choice `copyNativeBinariesForSupportedAbi` makes before copying). Re-copying would rewrite every ELF library on ext4, where the copy's
    /// hole punching (NativeLibraryHelper.cpp extractNativeLibFromApk -> punchHolesInElf64) moves its mtime past the zip's, so isFileDifferent never matches it again. If the chosen ABI's dir is
    /// missing (the device's ABI list changed since the install: AOSP's upgrade, which derives again), the derive copy runs.
    pub fn install_natives(
        &self,
        lib_root: Option<&Path>,
        installed: bool,
        partial_multi_arch: bool,
    ) -> Result<Natives> {
        let vm = self.vm;
        let lite = vm.find_class(c"android/content/pm/parsing/PackageLite")?;
        let is_multi_arch = vm.method(lite, c"isMultiArch", c"()Z", false)?;
        let multi_arch = vm.call_bool(self.lite, is_multi_arch, "PackageLite.isMultiArch")?;
        let is_extract = vm.method(lite, c"isExtractNativeLibs", c"()Z", false)?;
        // shouldExtractLibs (derivePackageAbi:536-545): not a library, extractNativeLibs requested, and not a system app's own copy (no `lib_root`)
        let library = self.is_library(lite)?;
        let extract = lib_root.is_some()
            && !library
            && vm.call_bool(self.lite, is_extract, "PackageLite.isExtractNativeLibs")?;

        let handle_class =
            vm.find_class(c"com/android/internal/content/NativeLibraryHelper$Handle")?;
        let create = vm.method(
            handle_class,
            c"create",
            c"(Landroid/content/pm/parsing/PackageLite;)Lcom/android/internal/content/NativeLibraryHelper$Handle;",
            true,
        )?;
        let close = vm.method(handle_class, c"close", c"()V", false)?;
        let handle = NativeHandle {
            vm,
            obj: vm.call_static_object(
                handle_class,
                create,
                &[jni::jvalue { l: self.lite }],
                "NativeLibraryHelper.Handle.create",
            )?,
            close,
        };

        let helper = vm.find_class(c"com/android/internal/content/NativeLibraryHelper")?;
        // The session's step first (PackageInstallerSession.extractNativeLibraries:4512): copyNativeBinariesWithOverride(handle, <stage>/lib, no override, not incremental). With extractNativeLibs=false it
        // copies nothing and refuses compressed or non-page-aligned libraries (NativeLibraryHelper.cpp copyFileIfChanged) -> INSTALL_FAILED_INVALID_APK. Its hole punching in the APK fails on the
        // read-only staged mount and only warns there (as AOSP's does where punching fails), so a staged hard link never changes its source. The derive step below finds the copies unchanged.
        // A multi-arch handle copies both widths' libraries (NativeLibraryHelper:392-421).
        let with_override = vm.method(
            helper,
            c"copyNativeBinariesWithOverride",
            c"(Lcom/android/internal/content/NativeLibraryHelper$Handle;Ljava/io/File;Ljava/lang/String;Z)I",
            true,
        )?;
        if let Some(lib_root) = lib_root.filter(|_| !installed) {
            let session_root = vm.file(lib_root)?;
            let session = vm.call_static_int(
                helper,
                with_override,
                &[
                    jni::jvalue { l: handle.obj },
                    jni::jvalue { l: session_root },
                    jni::jvalue {
                        l: core::ptr::null_mut(),
                    },
                    jni::jvalue { z: 0 },
                ],
                "copyNativeBinariesWithOverride",
            )?;
            if session != INSTALL_SUCCEEDED {
                return Err(native_error(session));
            }
        }
        let build = vm.find_class(c"android/os/Build")?;
        let string_array = c"[Ljava/lang/String;";
        let abis = vm.static_object_field(build, c"SUPPORTED_ABIS", string_array)?;
        let abis32 = vm.static_object_field(build, c"SUPPORTED_32_BIT_ABIS", string_array)?;
        let abis64 = vm.static_object_field(build, c"SUPPORTED_64_BIT_ABIS", string_array)?;
        let derive = Derive {
            vm,
            helper,
            handle: handle.obj,
            lib_root,
        };
        if multi_arch {
            return self.derive_multi_arch(
                &derive,
                lite,
                [abis32, abis64],
                (extract, installed),
                partial_multi_arch,
            );
        }
        let has_rs = vm.method(
            helper,
            c"hasRenderscriptBitcode",
            c"(Lcom/android/internal/content/NativeLibraryHelper$Handle;)Z",
            true,
        )?;
        // derivePackageAbi:481-494: RenderScript bitcode on a 64-bit device runs as 32-bit
        let (list, rs_override) = if vm.array_len(abis64)? > 0
            && vm.call_static_bool(
                helper,
                has_rs,
                &[jni::jvalue { l: handle.obj }],
                "hasRenderscriptBitcode",
            )? {
            if vm.array_len(abis32)? == 0 {
                return Err(native_error(INSTALL_FAILED_CPU_ABI_INCOMPATIBLE));
            }
            (abis32, true)
        } else {
            (abis, false)
        };

        let copy = derive.choose(list, extract, installed)?;
        if copy < 0 && copy != NO_NATIVE_LIBRARIES {
            return Err(native_error(copy));
        }
        if copy >= 0 {
            // derivePackageAbi:508-512: a library with native code must be multi-arch
            if library {
                return Err(native_error(INSTALL_FAILED_INTERNAL_ERROR)
                    .context("Shared library with native libs must be multiarch"));
            }
            let abi = vm.array_get(list, copy)?;
            let primary_abi = vm.string(abi)?.context("null ABI name")?;
            let lib_dir = if extract {
                Some(derive.lib_dir(list, copy)?)
            } else {
                None
            };
            return Ok(Natives {
                primary_abi: Some(primary_abi),
                lib_dir,
                ..Natives::none()
            });
        }
        if rs_override {
            // no native code, RenderScript: abiList[0] (derivePackageAbi:522-523)
            let first = vm.array_get(list, 0)?;
            return Ok(Natives {
                primary_abi: Some(vm.string(first)?.context("null ABI name")?),
                ..Natives::none()
            });
        }
        Ok(Natives::none())
    }

    /// `AndroidPackageUtils.isLibrary` over the lite: an SDK library, a static library, or any `<library>` the manifest declares (ApkLiteParseUtils:651-695 fills these three).
    fn is_library(&self, lite: JClass) -> Result<bool> {
        let vm = self.vm;
        for name in [c"isIsSdkLibrary", c"isIsStaticLibrary"] {
            let is = vm.method(lite, name, c"()Z", false)?;
            if vm.call_bool(self.lite, is, "PackageLite library flag")? {
                return Ok(true);
            }
        }
        let declared = vm.method(lite, c"getDeclaredLibraries", c"()Ljava/util/List;", false)?;
        let list = vm.call_object(self.lite, declared, &[], "PackageLite.getDeclaredLibraries")?;
        let list_class = vm.find_class(c"java/util/List")?;
        let is_empty = vm.method(list_class, c"isEmpty", c"()Z", false)?;
        Ok(!vm.call_bool(list, is_empty, "List.isEmpty")?)
    }

    /// The multi-arch branch of derivePackageAbi (:387-475): the 32-bit and the 64-bit list each choose their ABI (copying its libraries with `extract`), the 64-bit one is primary, the 32-bit one secondary,
    /// and `use32bitAbi` swaps them. `lists` = [32-bit, 64-bit] `Build.SUPPORTED_*_BIT_ABIS`; `mode` = (extract, installed) as `Derive::choose`.
    /// `Flags.forceMultiArchNativeLibsMatch` (aconfig, fixed read-only, ENABLED in every pinned release) with a target SDK of 35 or more narrows the lists to the natively supported ABIs and refuses a package that matches
    /// none of one list that has any (-131); below that, or with the flag off, a list with no match is not an error. No `cpuAbiOverride` exists here, so the override's exemption never applies.
    /// `partial_multi_arch` (desktop adaptation): the match is never forced, as with the flag off. A user-supplied package for another CPU (an arm64 GApps set on an x86_64 host) carries none of the host's libraries, which the rule assumes a store serves.
    fn derive_multi_arch(
        &self,
        derive: &Derive,
        lite: JClass,
        lists: [JObject; 2],
        (extract, installed): (bool, bool),
        partial_multi_arch: bool,
    ) -> Result<Natives> {
        let vm = self.vm;
        let target_sdk = vm.method(lite, c"getTargetSdk", c"()I", false)?;
        let target_sdk = vm.call_int(self.lite, target_sdk, &[], "PackageLite.getTargetSdk")?;
        let use_32bit = vm.method(lite, c"isUse32bitAbi", c"()Z", false)?;
        let use_32bit = vm.call_bool(self.lite, use_32bit, "PackageLite.isUse32bitAbi")?;
        // the framework dex holds the aconfig flag classes repackaged under `hidden_from_bootclasspath` (its own callers reference that name), never at `android/content/pm/Flags`
        let force_match = !partial_multi_arch && target_sdk >= VANILLA_ICE_CREAM && {
            let flags = vm.find_class(
                c"com/android/internal/hidden_from_bootclasspath/android/content/pm/Flags",
            )?;
            let force = vm.method(flags, c"forceMultiArchNativeLibsMatch", c"()Z", true)?;
            vm.call_static_bool(flags, force, &[], "Flags.forceMultiArchNativeLibsMatch")?
        };
        let [abis32, abis64] = lists;
        let (supported32, supported64) = if force_match {
            (
                derive.natively_supported(abis32)?,
                derive.natively_supported(abis64)?,
            )
        } else {
            (abis32, abis64)
        };
        // derivePackageAbi:405-475 for one list; `maybeThrowExceptionForMultiArchCopy` is the two refusals
        let pick = |list: JObject, bits: u32| -> Result<Option<Pick>> {
            let supported = vm.array_len(list)? > 0;
            let found = if supported {
                derive.choose(list, extract, installed)?
            } else {
                NO_NATIVE_LIBRARIES
            };
            if found < 0 && found != NO_NATIVE_LIBRARIES && found != INSTALL_FAILED_NO_MATCHING_ABIS
            {
                return Err(native_error(found).context(format!(
                    "Error unpackaging {bits} bit native libs for multiarch app."
                )));
            }
            if found == INSTALL_FAILED_NO_MATCHING_ABIS && force_match && supported {
                return Err(
                    native_error(INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS).context(
                        "The multiArch app's native libs don't support all the natively supported ABIs of the device.",
                    ),
                );
            }
            if found < 0 {
                return Ok(None);
            }
            let abi = vm.string(vm.array_get(list, found)?)?;
            Ok(Some(Pick {
                abi: abi.context("null ABI name")?,
                dir: extract.then(|| derive.lib_dir(list, found)).transpose()?,
            }))
        };
        let abi32 = pick(supported32, 32)?;
        let abi64 = pick(supported64, 64)?;
        let (primary, secondary) = match (abi64, abi32) {
            (Some(a64), Some(a32)) if use_32bit => (a32, Some(a64)),
            (Some(a64), Some(a32)) => (a64, Some(a32)),
            (Some(only), None) | (None, Some(only)) => (only, None),
            (None, None) => return Ok(Natives::none()),
        };
        Ok(Natives {
            primary_abi: Some(primary.abi),
            lib_dir: primary.dir,
            secondary_abi: secondary.as_ref().map(|s| s.abi.clone()),
            secondary_lib_dir: secondary.and_then(|s| s.dir),
        })
    }
}

/// A `NativeLibraryHelper.Handle`, closed when it goes out of scope (AOSP's callers close it with `IoUtils.closeQuietly`).
struct NativeHandle<'vm> {
    vm: &'vm Vm,
    obj: JObject,
    close: JMethod,
}

impl Drop for NativeHandle<'_> {
    fn drop(&mut self) {
        // a close that fails leaves an exception `check` clears; a destructor has nowhere to report it
        let _ = self.vm.call_void(self.obj, self.close, "Handle.close");
    }
}

impl Vm {
    /// dalvikvm `InvokeMain`: `class.main(args)` if public, static, `([Ljava/lang/String;)V`; the exit status (0, or 1 on any failure or an uncaught exception).
    /// Messages are dalvikvm's, on stderr, followed by the pending exception (`ExceptionDescribe`).
    pub fn run_main(&self, class: &str, args: &[CString]) -> i32 {
        let fail = |what: String| {
            let _ = writeln!(std::io::stderr(), "{what}");
            // SAFETY: the main thread's env; describing a pending exception (or none) is always allowed
            unsafe { jni_call!(self.env, ExceptionDescribe) };
            EXIT_FAILURE
        };
        let Ok(name) = CString::new(class.replace('.', "/")) else {
            return fail(format!("Unable to locate class '{class}'"));
        };
        let array = match self.string_array(args.iter().map(CString::as_c_str)) {
            Ok(a) => a,
            Err(e) => return fail(e),
        };
        // SAFETY: JNI calls on the main thread's env with NUL-terminated names and the references they return; each result is checked before use
        unsafe {
            let klass = jni_call!(self.env, FindClass, name.as_ptr());
            if klass.is_null() {
                return fail(format!(
                    "Unable to locate class '{}'",
                    name.to_string_lossy()
                ));
            }
            let main = jni_call!(
                self.env,
                GetStaticMethodID,
                klass,
                c"main".as_ptr(),
                c"([Ljava/lang/String;)V".as_ptr()
            );
            if main.is_null() {
                return fail(format!(
                    "Unable to find static main(String[]) in '{}'",
                    name.to_string_lossy()
                ));
            }
            // JNI does not refuse a private method: check public as dalvikvm does, through Method.getModifiers
            let reflected = jni_call!(
                self.env,
                ToReflectedMethod,
                klass,
                main,
                jni::JNI_FALSE as u8
            );
            let method = jni_call!(self.env, FindClass, c"java/lang/reflect/Method".as_ptr());
            if reflected.is_null() || method.is_null() {
                return fail("Failed to get reflected method".to_owned());
            }
            let get = jni_call!(
                self.env,
                GetMethodID,
                method,
                c"getModifiers".as_ptr(),
                c"()I".as_ptr()
            );
            if get.is_null() {
                return fail("Failed to find java.lang.reflect.Method.getModifiers".to_owned());
            }
            // java.lang.reflect.Modifier.PUBLIC
            const PUBLIC: i32 = 0x0001;
            if jni_call!(self.env, CallIntMethodA, reflected, get, core::ptr::null()) & PUBLIC == 0
            {
                return fail(format!(
                    "Sorry, main() is not public in '{}'",
                    name.to_string_lossy()
                ));
            }
            let argv = [jni::jvalue { l: array }];
            jni_call!(self.env, CallStaticVoidMethodA, klass, main, argv.as_ptr());
            // detaching logs an uncaught exception and clears it: check before
            if jni_call!(self.env, ExceptionCheck) != 0 {
                EXIT_FAILURE
            } else {
                0
            }
        }
    }

    /// A `String[]` of `items`; the message of the step that failed otherwise.
    fn string_array<'a>(
        &self,
        items: impl ExactSizeIterator<Item = &'a CStr>,
    ) -> Result<*mut c_void, String> {
        let len = i32::try_from(items.len()).map_err(|_| "too many arguments".to_owned())?;
        // SAFETY: JNI calls on the main thread's env with NUL-terminated strings and the references they return; each result is checked before use
        unsafe {
            let string = jni_call!(self.env, FindClass, c"java/lang/String".as_ptr());
            if string.is_null() {
                return Err("Failed to find class java.lang.String".to_owned());
            }
            let array = jni_call!(self.env, NewObjectArray, len, string, core::ptr::null_mut());
            if array.is_null() {
                return Err("Failed to create the argument array".to_owned());
            }
            for (i, a) in (0..len).zip(items) {
                let s = jni_call!(self.env, NewStringUTF, a.as_ptr());
                if s.is_null() {
                    return Err("Failed to create an argument string".to_owned());
                }
                jni_call!(self.env, SetObjectArrayElement, array, i, s);
                jni_call!(self.env, DeleteLocalRef, s);
            }
            Ok(array)
        }
    }

    /// `AndroidKeyStoreProvider.install()`: zygote's preload installs the AndroidKeyStore JCA provider every app inherits (ZygoteInit.warmUpJcaProviders); its warm-up loop only shares work
    /// across forks, so skipped. A failure is fatal, as in zygote; its exception is described here.
    pub fn install_keystore_provider(&self) -> Result<(), String> {
        // SAFETY: JNI calls on this thread's env with NUL-terminated names and signatures, and the references they return; each result is checked before use
        unsafe {
            let provider = jni_call!(
                self.env,
                FindClass,
                c"android/security/keystore2/AndroidKeyStoreProvider".as_ptr()
            );
            if provider.is_null() {
                return Err(
                    "Unable to locate class 'android/security/keystore2/AndroidKeyStoreProvider'"
                        .into(),
                );
            }
            let install = jni_call!(
                self.env,
                GetStaticMethodID,
                provider,
                c"install".as_ptr(),
                c"()V".as_ptr()
            );
            if install.is_null() {
                return Err("Unable to find AndroidKeyStoreProvider.install".into());
            }
            jni_call!(
                self.env,
                CallStaticVoidMethodA,
                provider,
                install,
                core::ptr::null()
            );
            if jni_call!(self.env, ExceptionCheck) != 0 {
                jni_call!(self.env, ExceptionDescribe);
                return Err("AndroidKeyStoreProvider.install failed".into());
            }
            jni_call!(self.env, DeleteLocalRef, provider);
        }
        Ok(())
    }

    /// App mode's Java start (lib.rs 5c), as zygote's child: `ZygoteInit.zygoteInit(targetSdk, new long[0], [class, args...], null).run()`. The exit status as `run_main`'s: an app's
    /// ActivityThread.main loops until the process ends, so a return is a failure (its "Main thread loop unexpectedly exited" exception, or an earlier one).
    pub fn run_zygote_init(&self, target_sdk: i32, class: &str, args: &[CString]) -> i32 {
        let fail = |what: String| {
            let _ = writeln!(std::io::stderr(), "{what}");
            // SAFETY: the main thread's env; describing a pending exception (or none) is always allowed
            unsafe { jni_call!(self.env, ExceptionDescribe) };
            EXIT_FAILURE
        };
        let Ok(class) = CString::new(class) else {
            return fail(format!("class name with a NUL byte: {class}"));
        };
        let argv = match self.string_array(
            core::iter::once(class.as_c_str())
                .chain(args.iter().map(CString::as_c_str))
                .collect::<Vec<_>>()
                .into_iter(),
        ) {
            Ok(a) => a,
            Err(e) => return fail(e),
        };
        if let Err(e) = self.install_keystore_provider() {
            return fail(e);
        }
        // SAFETY: JNI calls on the main thread's env with NUL-terminated names and signatures, and the references they return; each result is checked before use
        unsafe {
            let zygote_init = jni_call!(
                self.env,
                FindClass,
                c"com/android/internal/os/ZygoteInit".as_ptr()
            );
            if zygote_init.is_null() {
                return fail("Unable to locate class 'com/android/internal/os/ZygoteInit'".into());
            }
            let init = jni_call!(
                self.env,
                GetStaticMethodID,
                zygote_init,
                c"zygoteInit".as_ptr(),
                c"(I[J[Ljava/lang/String;Ljava/lang/ClassLoader;)Ljava/lang/Runnable;".as_ptr()
            );
            if init.is_null() {
                return fail("Unable to find ZygoteInit.zygoteInit".into());
            }
            let disabled = jni_call!(self.env, NewLongArray, 0);
            if disabled.is_null() {
                return fail("Failed to create the disabled-changes array".into());
            }
            let init_args = [
                jni::jvalue { i: target_sdk },
                jni::jvalue { l: disabled },
                jni::jvalue { l: argv },
                jni::jvalue {
                    l: core::ptr::null_mut(),
                },
            ];
            let runnable = jni_call!(
                self.env,
                CallStaticObjectMethodA,
                zygote_init,
                init,
                init_args.as_ptr()
            );
            if jni_call!(self.env, ExceptionCheck) != 0 || runnable.is_null() {
                return fail("ZygoteInit.zygoteInit failed".into());
            }
            let runnable_class = jni_call!(self.env, FindClass, c"java/lang/Runnable".as_ptr());
            if runnable_class.is_null() {
                return fail("Unable to locate class 'java/lang/Runnable'".into());
            }
            let run = jni_call!(
                self.env,
                GetMethodID,
                runnable_class,
                c"run".as_ptr(),
                c"()V".as_ptr()
            );
            if run.is_null() {
                return fail("Unable to find Runnable.run".into());
            }
            jni_call!(self.env, CallVoidMethodA, runnable, run, core::ptr::null());
            if jni_call!(self.env, ExceptionCheck) != 0 {
                return fail(format!("{} ended", class.to_string_lossy()));
            }
        }
        0
    }

    /// A pending Java exception, described on stderr (`ExceptionDescribe`) and cleared, as an error naming `what`.
    fn check(&self, what: &str) -> Result<()> {
        // SAFETY: the main thread's env; checking, describing and clearing are allowed with an exception pending
        unsafe {
            if jni_call!(self.env, ExceptionCheck) != 0 {
                jni_call!(self.env, ExceptionDescribe);
                jni_call!(self.env, ExceptionClear);
                bail!("{what}: Java exception (described on stderr)");
            }
        }
        Ok(())
    }

    pub(crate) fn find_class(&self, name: &CStr) -> Result<JClass> {
        // SAFETY: the main thread's env, a NUL-terminated class name
        let c = unsafe { jni_call!(self.env, FindClass, name.as_ptr()) };
        self.check(&format!("FindClass {}", name.to_string_lossy()))?;
        ensure!(!c.is_null(), "no class {}", name.to_string_lossy());
        Ok(c)
    }

    /// The method `name` + `sig` of `class`: static when `is_static`.
    pub(crate) fn method(
        &self,
        class: JClass,
        name: &CStr,
        sig: &CStr,
        is_static: bool,
    ) -> Result<JMethod> {
        // SAFETY: the main thread's env, a live class reference, NUL-terminated name and signature
        let m = unsafe {
            if is_static {
                jni_call!(
                    self.env,
                    GetStaticMethodID,
                    class,
                    name.as_ptr(),
                    sig.as_ptr()
                )
            } else {
                jni_call!(self.env, GetMethodID, class, name.as_ptr(), sig.as_ptr())
            }
        };
        self.check(&format!(
            "method {}{}",
            name.to_string_lossy(),
            sig.to_string_lossy()
        ))?;
        ensure!(!m.is_null(), "no method {}", name.to_string_lossy());
        Ok(m)
    }

    /// A Java `String` as UTF-8; null -> None.
    pub(crate) fn string(&self, s: JString) -> Result<Option<String>> {
        if s.is_null() {
            return Ok(None);
        }
        // SAFETY: a live String reference; the chars are released below, after the copy
        unsafe {
            let chars = jni_call!(self.env, GetStringUTFChars, s, core::ptr::null_mut());
            ensure!(!chars.is_null(), "GetStringUTFChars failed");
            let text = CStr::from_ptr(chars).to_string_lossy().into_owned();
            jni_call!(self.env, ReleaseStringUTFChars, s, chars);
            Ok(Some(text))
        }
    }

    /// The static object field `name` (type `sig`) of `class`.
    pub(crate) fn static_object_field(
        &self,
        class: JClass,
        name: &CStr,
        sig: &CStr,
    ) -> Result<JObject> {
        let what = format!("field {}", name.to_string_lossy());
        // SAFETY: the main thread's env, a live class reference, NUL-terminated name and signature
        let field: JField = unsafe {
            jni_call!(
                self.env,
                GetStaticFieldID,
                class,
                name.as_ptr(),
                sig.as_ptr()
            )
        };
        self.check(&what)?;
        ensure!(!field.is_null(), "no field {}", name.to_string_lossy());
        // SAFETY: `field` is the static field of `class` just resolved, read on the same env
        let value = unsafe { jni_call!(self.env, GetStaticObjectField, class, field) };
        self.check(&what)?;
        Ok(value)
    }

    /// `class.method(args)`: a static method returning an int.
    fn call_static_int(
        &self,
        class: JClass,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<i32> {
        // SAFETY: the main thread's env; `method` is a static method of `class` whose signature `args` match
        let value =
            unsafe { jni_call!(self.env, CallStaticIntMethodA, class, method, args.as_ptr()) };
        self.check(what)?;
        Ok(value)
    }

    /// As `call_static_int`, returning a boolean.
    fn call_static_bool(
        &self,
        class: JClass,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<bool> {
        // SAFETY: as `call_static_int`
        let value = unsafe {
            jni_call!(
                self.env,
                CallStaticBooleanMethodA,
                class,
                method,
                args.as_ptr()
            )
        };
        self.check(what)?;
        Ok(value != 0)
    }

    /// What a process of app ISA `isa` observes of its own width. AOSP runs a 32-bit app in a 32-bit zygote, where `VMRuntime.is64Bit()` (so `Process.is64Bit()`, Process.java:852) answers false and Build's static block takes `CPU_ABI` / `CPU_ABI2` from `SUPPORTED_32_BIT_ABIS` (Build.java:320-326); `SUPPORTED_ABIS` is `ro.product.cpu.abilist` in either width.
    /// Here ART is the host's 64-bit runtime, so when AOSP's own `VMRuntime.is64BitInstructionSet(isa)` says 32-bit, `is64Bit` is registered again to answer false, before zygoteInit and so before app code; a 64-bit ISA keeps ART's answer. Not through the bridge's `getAppEnv` (libnativebridge `SetupEnvironment`, which also sets `os.arch`): ART calls it inside JNI_CreateJavaVM, before AndroidRuntime registers the natives Build's static block needs.
    pub fn answer_process_width(&self, isa: &str) -> Result<()> {
        let runtime = self.find_class(c"dalvik/system/VMRuntime")?;
        let of_isa = self.method(
            runtime,
            c"is64BitInstructionSet",
            c"(Ljava/lang/String;)Z",
            true,
        )?;
        let name = self.new_string(isa)?;
        if self.call_static_bool(
            runtime,
            of_isa,
            &[jni::jvalue { l: name }],
            "VMRuntime.is64BitInstructionSet",
        )? {
            return Ok(());
        }
        extern "C" fn is_64bit_false(_env: Env, _this: JObject) -> u8 {
            0
        }
        let method = jni::JNINativeMethod {
            name: c"is64Bit".as_ptr().cast_mut(),
            signature: c"()Z".as_ptr().cast_mut(),
            fnPtr: is_64bit_false as *mut c_void,
        };
        // SAFETY: the main thread's env, a live class reference, one entry whose function matches `()Z` on an instance (env, this)
        let rc = unsafe { jni_call!(self.env, RegisterNatives, runtime, &method, 1) };
        self.check("RegisterNatives VMRuntime.is64Bit")?;
        ensure!(rc == 0, "RegisterNatives VMRuntime.is64Bit: {rc}");
        Ok(())
    }

    /// As `call_static_int`, returning an object.
    pub(crate) fn call_static_object(
        &self,
        class: JClass,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<JObject> {
        // SAFETY: as `call_static_int`
        let value = unsafe {
            jni_call!(
                self.env,
                CallStaticObjectMethodA,
                class,
                method,
                args.as_ptr()
            )
        };
        self.check(what)?;
        Ok(value)
    }

    /// `obj.method()`: an instance method with no arguments, returning a boolean.
    pub(crate) fn call_bool(&self, obj: JObject, method: JMethod, what: &str) -> Result<bool> {
        let none = core::ptr::null::<jni::jvalue>();
        // SAFETY: the main thread's env, a live object of the method's class, no arguments
        let value = unsafe { jni_call!(self.env, CallBooleanMethodA, obj, method, none) };
        self.check(what)?;
        Ok(value != 0)
    }

    /// `obj.method(args)`: an instance method returning a boolean.
    pub(crate) fn call_bool_with(
        &self,
        obj: JObject,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<bool> {
        // SAFETY: as `call_object`
        let value = unsafe { jni_call!(self.env, CallBooleanMethodA, obj, method, args.as_ptr()) };
        self.check(what)?;
        Ok(value != 0)
    }

    /// `obj.method()`: an instance method with no arguments, returning void.
    pub(crate) fn call_void(&self, obj: JObject, method: JMethod, what: &str) -> Result<()> {
        let none = core::ptr::null::<jni::jvalue>();
        // SAFETY: as `call_bool`
        unsafe { jni_call!(self.env, CallVoidMethodA, obj, method, none) };
        self.check(what)
    }

    /// `obj.method(args)`: an instance method returning an object.
    pub(crate) fn call_object(
        &self,
        obj: JObject,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<JObject> {
        // SAFETY: the main thread's env, a live object of the method's class, `args` matching its signature
        let value = unsafe { jni_call!(self.env, CallObjectMethodA, obj, method, args.as_ptr()) };
        self.check(what)?;
        Ok(value)
    }

    /// `obj.method(args)`: an instance method returning an int.
    pub(crate) fn call_int(
        &self,
        obj: JObject,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<i32> {
        // SAFETY: as `call_object`
        let value = unsafe { jni_call!(self.env, CallIntMethodA, obj, method, args.as_ptr()) };
        self.check(what)?;
        Ok(value)
    }

    /// The instance field `name` (type `sig`) of `class`.
    pub(crate) fn field(&self, class: JClass, name: &CStr, sig: &CStr) -> Result<JField> {
        // SAFETY: the main thread's env, a live class reference, NUL-terminated name and signature
        let field: JField =
            unsafe { jni_call!(self.env, GetFieldID, class, name.as_ptr(), sig.as_ptr()) };
        self.check(&format!("field {}", name.to_string_lossy()))?;
        ensure!(!field.is_null(), "no field {}", name.to_string_lossy());
        Ok(field)
    }

    /// The object value of `field` in `obj`.
    pub(crate) fn object_field(&self, obj: JObject, field: JField) -> Result<JObject> {
        ensure!(!obj.is_null(), "field read on null");
        // SAFETY: a live object whose class declares `field` (resolved by `field` on that class), read on the same env
        let value = unsafe { jni_call!(self.env, GetObjectField, obj, field) };
        self.check("object field")?;
        Ok(value)
    }

    /// The `int` value of `field` in `obj`.
    pub(crate) fn int_field(&self, obj: JObject, field: JField) -> Result<i32> {
        ensure!(!obj.is_null(), "field read on null");
        // SAFETY: as `object_field`; the caller resolved `field` with type `I`
        let value = unsafe { jni_call!(self.env, GetIntField, obj, field) };
        self.check("int field")?;
        Ok(value)
    }

    /// The `boolean` value of `field` in `obj`.
    pub(crate) fn bool_field(&self, obj: JObject, field: JField) -> Result<bool> {
        ensure!(!obj.is_null(), "field read on null");
        // SAFETY: as `object_field`; the caller resolved `field` with type `Z`
        let value = unsafe { jni_call!(self.env, GetBooleanField, obj, field) };
        self.check("boolean field")?;
        Ok(value != 0)
    }

    /// Sets the object `field` of `obj` to `value`.
    pub(crate) fn set_object_field(
        &self,
        obj: JObject,
        field: JField,
        value: JObject,
    ) -> Result<()> {
        ensure!(!obj.is_null(), "field write on null");
        // SAFETY: as `object_field`; `value` is null or a live reference of the field's type (the caller resolved `field` with that type)
        unsafe { jni_call!(self.env, SetObjectField, obj, field, value) };
        self.check("set object field")
    }

    /// A Java `String` of `text`.
    pub(crate) fn new_string(&self, text: &str) -> Result<JObject> {
        let text = CString::new(text).context("string with a NUL")?;
        // SAFETY: the main thread's env, a NUL-terminated string
        let s = unsafe { jni_call!(self.env, NewStringUTF, text.as_ptr()) };
        self.check("NewStringUTF")?;
        ensure!(!s.is_null(), "NewStringUTF: null");
        Ok(s)
    }

    /// `obj.method(args)`: an instance method returning void.
    pub(crate) fn call_void_with(
        &self,
        obj: JObject,
        method: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<()> {
        // SAFETY: as `call_object`
        unsafe { jni_call!(self.env, CallVoidMethodA, obj, method, args.as_ptr()) };
        self.check(what)
    }

    /// The bytes of a Java `byte[]`.
    pub(crate) fn bytes(&self, array: JObject) -> Result<Vec<u8>> {
        ensure!(!array.is_null(), "null byte[]");
        let len = usize::try_from(self.array_len(array)?).context("byte[] length")?;
        let mut buf = vec![0u8; len];
        // SAFETY: the main thread's env, a live byte[] of `len` elements; the region [0, len) is the array's and `buf` holds `len` bytes
        unsafe {
            jni_call!(
                self.env,
                GetByteArrayRegion,
                array,
                0,
                len as i32,
                buf.as_mut_ptr().cast()
            )
        };
        self.check("GetByteArrayRegion")?;
        Ok(buf)
    }

    /// `obj instanceof class`; false for null.
    pub(crate) fn is_instance(&self, obj: JObject, class: JClass) -> bool {
        // SAFETY: the main thread's env, a live reference and a live class; JNI answers true for null, which is excluded
        !obj.is_null() && unsafe { jni_call!(self.env, IsInstanceOf, obj, class) } != 0
    }

    /// An `int[]` of `items`.
    pub(crate) fn new_ints(&self, items: &[i32]) -> Result<JObject> {
        let len = i32::try_from(items.len()).context("int[] length")?;
        // SAFETY: the main thread's env; the region [0, len) is the new array's and `items` holds `len` ints
        let array = unsafe {
            let array = jni_call!(self.env, NewIntArray, len);
            if !array.is_null() {
                jni_call!(self.env, SetIntArrayRegion, array, 0, len, items.as_ptr());
            }
            array
        };
        self.check("new int[]")?;
        ensure!(!array.is_null(), "NewIntArray: null");
        Ok(array)
    }

    /// The elements of an `int[]`.
    pub(crate) fn ints(&self, array: JObject) -> Result<Vec<i32>> {
        let len = self.array_len(array)?;
        let mut buf = vec![0i32; usize::try_from(len).context("int[] length")?];
        // SAFETY: the main thread's env, a live int[] of `len` elements; `buf` holds as many
        unsafe { jni_call!(self.env, GetIntArrayRegion, array, 0, len, buf.as_mut_ptr()) };
        self.check("GetIntArrayRegion")?;
        Ok(buf)
    }

    /// `new class(args)` through the constructor `init`.
    pub(crate) fn new_object(
        &self,
        class: JClass,
        init: JMethod,
        args: &[jni::jvalue],
        what: &str,
    ) -> Result<JObject> {
        // SAFETY: the main thread's env, a constructor of `class`, `args` matching its signature
        let value = unsafe { jni_call!(self.env, NewObjectA, class, init, args.as_ptr()) };
        self.check(what)?;
        ensure!(!value.is_null(), "{what}: null");
        Ok(value)
    }

    /// A `String[]` of `items`.
    pub(crate) fn strings(&self, items: &[String]) -> Result<JObject> {
        let items = items
            .iter()
            .map(|s| CString::new(s.as_str()))
            .collect::<Result<Vec<_>, _>>()
            .context("string with a NUL")?;
        self.string_array(items.iter().map(CString::as_c_str))
            .map_err(|e| anyhow!(e))
    }

    /// `f` inside a JNI local frame (`PushLocalFrame` / `PopLocalFrame`): the local references it makes are freed when it returns, so a walk over many objects stays within the local table.
    pub(crate) fn frame<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        /// Locals one frame is sized for; ART grows the table past it when needed.
        const LOCALS: i32 = 32;
        // SAFETY: the main thread's env; the frame pushed here is popped below on every path
        let pushed = unsafe { jni_call!(self.env, PushLocalFrame, LOCALS) };
        ensure!(pushed == 0, "PushLocalFrame failed");
        let result = f();
        // SAFETY: pops the frame pushed above; no reference made inside it is used after (`f`'s values are Rust values)
        unsafe { jni_call!(self.env, PopLocalFrame, core::ptr::null_mut()) };
        result
    }

    /// The length of a Java array.
    pub(crate) fn array_len(&self, array: JObject) -> Result<i32> {
        // SAFETY: the main thread's env and a live array reference
        Ok(unsafe { jni_call!(self.env, GetArrayLength, array) })
    }

    /// Element `index` of an object array.
    pub(crate) fn array_get(&self, array: JObject, index: i32) -> Result<JObject> {
        ensure!(
            (0..self.array_len(array)?).contains(&index),
            "array index {index} out of range"
        );
        // SAFETY: the main thread's env, a live object array, an index below its length
        let element = unsafe { jni_call!(self.env, GetObjectArrayElement, array, index) };
        self.check("array element")?;
        Ok(element)
    }

    /// `new File(path)`.
    pub(crate) fn file(&self, path: &Path) -> Result<JObject> {
        let text = CString::new(path.as_os_str().as_encoded_bytes()).context("path with a NUL")?;
        let class = self.find_class(c"java/io/File")?;
        let init = self.method(class, c"<init>", c"(Ljava/lang/String;)V", false)?;
        // SAFETY: the main thread's env, a NUL-terminated path, File's String constructor
        unsafe {
            let jpath = jni_call!(self.env, NewStringUTF, text.as_ptr());
            self.check("NewStringUTF")?;
            let file = jni_call!(
                self.env,
                NewObjectA,
                class,
                init,
                [jni::jvalue { l: jpath }].as_ptr()
            );
            self.check("new File")?;
            Ok(file)
        }
    }

    /// `ParseTypeImpl.forParsingWithoutPlatformCompat().reset()`, the ParseInput of every installer parse: no IPlatformCompat service in this process; a deferred error's change counts as enabled by targetSdk alone,
    /// which is PlatformCompat's default answer for a targetSdk-gated change without an override (ParseTypeImpl.java:71-79).
    pub(crate) fn parse_input(&self) -> Result<JObject> {
        let parse_type = self.find_class(c"android/content/pm/parsing/result/ParseTypeImpl")?;
        let for_parsing = self.method(
            parse_type,
            c"forParsingWithoutPlatformCompat",
            c"()Landroid/content/pm/parsing/result/ParseTypeImpl;",
            true,
        )?;
        let reset = self.method(
            parse_type,
            c"reset",
            c"()Landroid/content/pm/parsing/result/ParseInput;",
            false,
        )?;
        let input = self.call_static_object(
            parse_type,
            for_parsing,
            &[],
            "ParseTypeImpl.forParsingWithoutPlatformCompat",
        )?;
        self.call_object(input, reset, &[], "ParseTypeImpl.reset")
    }

    /// A ParseResult's value; an error result -> `parse error <code>: <message>` (PackageManager INSTALL_PARSE_FAILED_* code). `what` names the call that returned it.
    pub(crate) fn parse_result(&self, result: JObject, what: &str) -> Result<JObject> {
        ensure!(!result.is_null(), "{what} returned null");
        let class = self.find_class(c"android/content/pm/parsing/result/ParseResult")?;
        let is_error = self.method(class, c"isError", c"()Z", false)?;
        if self.call_bool(result, is_error, "ParseResult.isError")? {
            let error_code = self.method(class, c"getErrorCode", c"()I", false)?;
            let error_message =
                self.method(class, c"getErrorMessage", c"()Ljava/lang/String;", false)?;
            let code = self.call_int(result, error_code, &[], "ParseResult.getErrorCode")?;
            let message =
                self.call_object(result, error_message, &[], "ParseResult.getErrorMessage")?;
            bail!(
                "parse error {code}: {}",
                self.string(message)?.unwrap_or_default()
            );
        }
        let get_result = self.method(class, c"getResult", c"()Ljava/lang/Object;", false)?;
        let value = self.call_object(result, get_result, &[], "ParseResult.getResult")?;
        ensure!(!value.is_null(), "{what}: ParseResult holds no value");
        Ok(value)
    }

    /// Installer slice M1: `ApkLiteParseUtils.parsePackageLite(parse_input(), new File(path), 0)`, PMS's own dispatch: a dir is a cluster (every APK in it, through ApkAssets; a split whose
    /// package or versionCode differs is refused), a file one monolithic APK (framework-res, scanned in place at /system/framework).
    /// Flags 0: no certificates collected. An error result as `parse_result`'s.
    pub fn parse_lite(&self, path: &Path) -> Result<Cluster<'_>> {
        let file = self.file(path)?;
        let utils = self.find_class(c"android/content/pm/parsing/ApkLiteParseUtils")?;
        let parse = self.method(
            utils,
            c"parsePackageLite",
            c"(Landroid/content/pm/parsing/result/ParseInput;Ljava/io/File;I)Landroid/content/pm/parsing/result/ParseResult;",
            true,
        )?;
        let input = self.parse_input()?;
        let args = [
            jni::jvalue { l: input },
            jni::jvalue { l: file },
            jni::jvalue { i: 0 },
        ];
        let result =
            self.call_static_object(utils, parse, &args, "ApkLiteParseUtils.parsePackageLite")?;
        let lite = self.parse_result(result, "ApkLiteParseUtils.parsePackageLite")?;
        Ok(Cluster { vm: self, lite })
    }

    /// What recents shows for a task without a TaskDescription label (Launcher3 TaskIconCache, recall: not in the pinned tree): `ActivityThread.currentApplication().getPackageManager()`
    /// `.getActivityInfo(new ComponentName(package, class), 0).loadLabel(pm).toString()`. ComponentInfo.loadUnsafeLabel (ComponentInfo.java:124-146): the activity's label, else the application's, else
    /// the class name, resource labels through pm.getText in the app's configuration (its locale). None before the app is bound (no Application yet).
    #[cfg(feature = "converter")]
    pub fn activity_label(&self, package: &str, class: &str) -> Result<Option<String>> {
        let thread = self.find_class(c"android/app/ActivityThread")?;
        let current = self.method(
            thread,
            c"currentApplication",
            c"()Landroid/app/Application;",
            true,
        )?;
        let app =
            self.call_static_object(thread, current, &[], "ActivityThread.currentApplication")?;
        if app.is_null() {
            return Ok(None);
        }
        let context = self.find_class(c"android/content/Context")?;
        let get_pm = self.method(
            context,
            c"getPackageManager",
            c"()Landroid/content/pm/PackageManager;",
            false,
        )?;
        let pm = self.call_object(app, get_pm, &[], "Context.getPackageManager")?;
        let name_class = self.find_class(c"android/content/ComponentName")?;
        let init = self.method(
            name_class,
            c"<init>",
            c"(Ljava/lang/String;Ljava/lang/String;)V",
            false,
        )?;
        let args = [
            jni::jvalue {
                l: self.new_string(package)?,
            },
            jni::jvalue {
                l: self.new_string(class)?,
            },
        ];
        let component = self.new_object(name_class, init, &args, "new ComponentName")?;
        let pm_class = self.find_class(c"android/content/pm/PackageManager")?;
        let get_info = self.method(
            pm_class,
            c"getActivityInfo",
            c"(Landroid/content/ComponentName;I)Landroid/content/pm/ActivityInfo;",
            false,
        )?;
        let args = [jni::jvalue { l: component }, jni::jvalue { i: 0 }];
        let info = self.call_object(pm, get_info, &args, "PackageManager.getActivityInfo")?;
        let item = self.find_class(c"android/content/pm/PackageItemInfo")?;
        let load = self.method(
            item,
            c"loadLabel",
            c"(Landroid/content/pm/PackageManager;)Ljava/lang/CharSequence;",
            false,
        )?;
        let label = self.call_object(
            info,
            load,
            &[jni::jvalue { l: pm }],
            "PackageItemInfo.loadLabel",
        )?;
        if label.is_null() {
            return Ok(None);
        }
        let object = self.find_class(c"java/lang/Object")?;
        let to_string = self.method(object, c"toString", c"()Ljava/lang/String;", false)?;
        let text = self.call_object(label, to_string, &[], "CharSequence.toString")?;
        self.string(text)
    }

    /// The VM, for threads other than this one.
    pub fn handle(&self) -> VmHandle {
        VmHandle(self.vm)
    }

    /// dalvikvm's end (release builds): detach the main thread, destroy the VM; false if either fails.
    pub fn shut_down(self) -> Result<()> {
        // SAFETY: the VM's own invoke table, called from the thread that created it, once
        unsafe {
            let detach = (**self.vm)
                .DetachCurrentThread
                .context("no DetachCurrentThread")?;
            if detach(self.vm) != jni::JNI_OK {
                bail!("unable to detach main thread");
            }
            let destroy = (**self.vm).DestroyJavaVM.context("no DestroyJavaVM")?;
            if destroy(self.vm) != 0 {
                bail!("runtime did not shut down cleanly");
            }
        }
        Ok(())
    }
}

// ---- crash signals: what debuggerd's handler does for the process's own outcome

/// bionic's alternate signal stack size above its guard page (libc/bionic/pthread_internal.h `SIGNAL_STACK_SIZE_WITHOUT_GUARD`): 32 KiB on LP64, 16 KiB otherwise.
const SIGNAL_STACK: usize = if usize::BITS == 64 {
    32 * 1024
} else {
    16 * 1024
};

/// The main thread's alternate signal stack as bionic sets it up for every thread (pthread_create.cpp `__init_alternate_signal_stack`): [`SIGNAL_STACK`] above a PROT_NONE guard page, mapped for the process's life.
/// Why: device-variant ART sets up no signal stack of its own (thread_linux.cc refuses under ART_TARGET_ANDROID, bionic has one), and its handlers run SA_ONSTACK. The one present is Rust std's (SIGSTKSZ, 8 KiB), which ART's unexpected-signal dump (libunwindstack) overflows: a SIGSEGV inside the dump, and ART `_exit(1)`s on the reentry (measured 2026-11-02).
/// Only this thread: glibc gives the threads ART starts none, so their handlers run on the thread's own stack.
pub fn install_signal_stack() -> Result<()> {
    let guard = rustix::param::page_size();
    // SAFETY: a fresh private anonymous mapping, no address hint; nothing else refers to it
    let base = unsafe {
        rustix::mm::mmap_anonymous(
            core::ptr::null_mut(),
            guard + SIGNAL_STACK,
            rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
            rustix::mm::MapFlags::PRIVATE,
        )
    }
    .context("mapping the signal stack")?;
    // SAFETY: the first page of the mapping just made, which nothing uses
    unsafe { rustix::mm::mprotect(base, guard, rustix::mm::MprotectFlags::empty()) }
        .context("guarding the signal stack")?;
    let stack = signal::stack_t {
        ss_sp: base.cast::<u8>().wrapping_add(guard).cast(),
        ss_flags: 0,
        ss_size: SIGNAL_STACK,
    };
    // SAFETY: the stack is mapped read-write for the process's life (never unmapped); the previous one is not asked for
    let rc = unsafe { sigaltstack(&stack, core::ptr::null_mut()) };
    ensure!(rc == 0, "sigaltstack failed");
    Ok(())
}

/// The set ART's `Runtime::BlockSignals` (art/runtime/runtime.cc) blocks on the thread that creates the VM: SIGQUIT and SIGUSR1 belong to its SignalCatcher thread (`sigwait`: thread dump, GC), SIGPIPE is ignored by blocking.
const RUNTIME_SIGNALS: [c_int; 3] = [signal::SIGPIPE, signal::SIGQUIT, signal::SIGUSR1];

/// Blocks [`RUNTIME_SIGNALS`] on the calling thread before any other thread exists, so every thread inherits the mask, as every thread of an AOSP app process does (zygote ran `BlockSignals` before forking it, single-threaded).
/// Why: the launcher starts threads before `JNI_CreateJavaVM` (audio output, the window's toolkit); with SIGQUIT unblocked there the kernel delivered `kill -QUIT` to one of them, whose default action ended the process instead of the SignalCatcher dumping every thread's stack (measured 2026-11-17).
/// A thread that unblocks one of them later takes deliveries away from the catcher, as on Android.
/// An inherited SIG_IGN (a shell's background job) needs no reset: Linux never discards a signal the target thread blocks (kernel `sig_ignored`), so it stays pending for `sigwait` (measured 2026-11-17, native-load stage 11 under `trap '' QUIT`).
pub fn block_runtime_signals() -> Result<()> {
    let mut set = signal::__sigset_t { __val: [0; _] };
    // SAFETY: a valid set to initialise
    let rc = unsafe { sigemptyset(&mut set) };
    ensure!(rc == 0, "sigemptyset failed");
    for sig in RUNTIME_SIGNALS {
        // SAFETY: an initialised set and a valid signal number
        let rc = unsafe { sigaddset(&mut set, sig) };
        ensure!(rc == 0, "sigaddset({sig}) failed");
    }
    // SAFETY: an initialised set; the old mask is not asked for. libsigchain's sigprocmask passes signals it has not claimed through unchanged
    let rc = unsafe { sigprocmask(signal::SIG_BLOCK, &set, core::ptr::null_mut()) };
    ensure!(rc == 0, "sigprocmask failed");
    Ok(())
}

/// The signals AOSP's `debuggerd_init` registers its handler for on a process that has not disabled it (system/core/debuggerd/include/debuggerd/handler.h `debuggerd_register_handlers`), which bionic's linker runs before any app code.
/// Not `BIONIC_SIGNAL_DEBUGGER` (bionic `__SIGRTMIN + 3`): it asks for a dump, never ends the process, and is a real-time signal an app may use under glibc (libdebuggerd_client never sends it here: it fails at the tombstoned connect first).
const CRASH_SIGNALS: [c_int; 8] = [
    signal::SIGABRT,
    signal::SIGBUS,
    signal::SIGFPE,
    signal::SIGILL,
    signal::SIGSEGV,
    signal::SIGSTKFLT,
    signal::SIGSYS,
    signal::SIGTRAP,
];

/// libc's own `sigaction`, below libsigchain; set before the handler is installed, never changed.
static LIBC_SIGACTION: OnceLock<signal::sigaction_fn> = OnceLock::new();

/// Installs [`on_crash`] for [`CRASH_SIGNALS`] with debuggerd_init's flags and mask: the action ART finds as the old one.
/// Why: ART's device-variant runtime (art/runtime/runtime_android.cc, active when `ANDROID_ROOT != "/system"`) installs HandleUnexpectedSignalAndroid for these signals, which logs and then calls the previous action's `sa_sigaction` unconditionally.
/// On Android that is debuggerd's; with none, glibc's SIG_DFL is a null pointer, and an abort ends in a jump to address 0 -> SIGSEGV instead of SIGABRT.
/// Installed through libc's `sigaction`, not libsigchain's: on Android debuggerd lives in the linker, whose libc calls never pass through libsigchain; before the VM exists the two set the same kernel action anyway.
pub fn install_crash_handler() -> Result<()> {
    let soname = CString::new(lib_names::LIBC_SO).context("libc soname")?;
    // SAFETY: a NUL-terminated soname and the header's flag values; RTLD_NOLOAD only finds the libc already mapped
    let libc = unsafe { dlopen(soname.as_ptr(), dlfcn::RTLD_LAZY | dlfcn::RTLD_NOLOAD) };
    ensure!(!libc.is_null(), "finding libc: {}", dl_error());
    // SAFETY: sigaction_fn is the header's type of libc's sigaction; the handle is live (libc is never unloaded)
    let libc_sigaction: signal::sigaction_fn = unsafe { sym(libc, c"sigaction")? };
    let libc_sigaction = *LIBC_SIGACTION.get_or_init(|| libc_sigaction);
    let mut action = signal::sigaction {
        __sigaction_handler: signal::sigaction___sigaction_handler {
            sa_sigaction: Some(on_crash),
        },
        sa_mask: signal::__sigset_t { __val: [0; _] },
        // debuggerd_init: SA_RESTART | SA_SIGINFO | SA_ONSTACK (stack overflows reach it on the alternate stack); its SA_EXPOSE_TAGBITS only adds MTE tag bits to si_addr, which nothing here reads
        sa_flags: signal::SA_RESTART | signal::SA_SIGINFO | signal::SA_ONSTACK,
        sa_restorer: None,
    };
    // debuggerd_init blocks every signal while its handler runs
    // SAFETY: a valid set to fill
    let filled = unsafe { sigfillset(&mut action.sa_mask) };
    ensure!(filled == 0, "sigfillset failed");
    for sig in CRASH_SIGNALS {
        // SAFETY: a valid signal number and an initialised action whose handler has the SA_SIGINFO signature; the old action is not asked for
        let rc = unsafe { libc_sigaction(sig, &action, core::ptr::null_mut()) };
        ensure!(rc == 0, "sigaction({sig}) failed");
    }
    Ok(())
}

/// debuggerd's `resend_signal` for a crash: the signal's action back to SIG_DFL, then the same signal with the same siginfo queued to this thread (`rt_tgsigqueueinfo`), so the process dies of it and a parent's `waitpid` sees it.
/// The queued signal is blocked (the full mask) until the handler returns, and so is the faulting one when ART's handler chains here; on return it is delivered under SIG_DFL.
/// Before the resend, `crash::report` writes one line (signal, fault address, thread, frames): the line a crash used to leave out when no ART handler ran first.
/// Not done: the tombstone. debuggerd forks crash_dump and writes through tombstoned; this host has neither.
/// Async-signal-safe only: libc's sigaction, getpid, gettid (a raw syscall) and syscall. errno is not restored as debuggerd does: no interrupted code runs after the resent signal is delivered.
extern "C" fn on_crash(sig: c_int, info: *mut signal::siginfo_t, _context: *mut c_void) {
    // set before any handler was installed: always present
    let Some(libc_sigaction) = LIBC_SIGACTION.get() else {
        return;
    };
    // SAFETY: `info` is the kernel's siginfo for this delivery (SA_SIGINFO), valid for the call
    unsafe { crate::crash::report(sig, info.cast_const().cast()) };
    let default = signal::sigaction {
        // SIG_DFL is the null handler
        __sigaction_handler: signal::sigaction___sigaction_handler { sa_handler: None },
        sa_mask: signal::__sigset_t { __val: [0; _] },
        sa_flags: 0,
        sa_restorer: None,
    };
    let tid = rustix::thread::gettid().as_raw_nonzero().get();
    // SAFETY: a valid signal number and action. info is the kernel's (SA_SIGINFO; ART's handler passes on its own): rt_tgsigqueueinfo to the calling thread accepts it whatever its si_code
    unsafe {
        libc_sigaction(sig, &default, core::ptr::null_mut());
        syscall(
            c_long::from(sys::SYS_rt_tgsigqueueinfo),
            c_long::from(getpid()),
            c_long::from(tid),
            c_long::from(sig),
            info,
        );
    }
}

/// The runtime's one C entry, what the loader executable calls (main.rs): the process's argv -> its exit status, which the loader ends the process with (`_exit`, ART's FastExit).
/// This library's std buffers its own stdout: flushed here, the loader's std cannot.
///
/// # Safety
/// `argv` holds `argc` NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atl_app_main(argc: c_int, argv: *const *const c_char) -> c_int {
    // SAFETY: the caller's contract, passed on
    let status = crate::main(unsafe { c_args(argc, argv) });
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    status
}

/// The installer's C entry (bin/atl-installer.rs loads it as atl-app-launcher loads `atl_app_main`), with the same contract.
///
/// # Safety
/// `argv` holds `argc` NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atl_installer_main(argc: c_int, argv: *const *const c_char) -> c_int {
    // SAFETY: the caller's contract, passed on
    let status = crate::installer::main(unsafe { c_args(argc, argv) });
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    status
}

/// A C entry's argv as `OsString`s.
///
/// # Safety
/// `argv` holds `argc` NUL-terminated strings.
unsafe fn c_args(argc: c_int, argv: *const *const c_char) -> Vec<std::ffi::OsString> {
    (0..usize::try_from(argc).unwrap_or(0))
        .map(|i| {
            // SAFETY: the caller's contract: argc strings, each NUL-terminated
            let a = unsafe { CStr::from_ptr(*argv.add(i)) };
            std::ffi::OsString::from_vec(a.to_bytes().to_vec())
        })
        .collect()
}
