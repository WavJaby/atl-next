// SPDX-License-Identifier: AGPL-3.0-or-later
//! The natives of `com.android.internal.os.Zygote`, `ZygoteCommandBuffer` and `ZygoteInit` (AOSP com_android_internal_os_Zygote.cpp, _ZygoteCommandBuffer.cpp, _ZygoteInit.cpp), replaced in Rust (providers.toml `libandroid_runtime` `srcs`):
//! AOSP's specialization is SELinux, storage mounts, setresuid and its own seccomp in the device's one namespace set; ATL's child builds its sandbox in-process with atl-specialize from a plan atld sends.
//! AOSP's Java (ZygoteInit.main, ZygoteServer, ZygoteConnection, ZygoteArguments) runs as-is above these.
//!
//! The plan channel (prefork plan S3 "request channel"): a `SOCK_SEQPACKET` control socket found as init passes sockets (`ANDROID_SOCKET_<atl_specialize::PLAN_SOCKET>`); each fork reads one plan, in order, before the fork,
//! and refuses one whose uid or nice name is not the request's. atld is ATL's system_server, a SYSTEM_UID peer: its requests take AOSP's `nativeForkRepeatedly` -> `childMain` -> `nativeSpecializeAppProcess` path,
//! the plan carried across the fork in [`FORKED_PLAN`]; `nativeForkAndSpecialize` serves the rest.
//! What only system_server's own fork, child zygotes or the USAP pool use (pool off: ZygoteConfig `USAP_POOL_ENABLED_DEFAULT`) ends the zygote as AOSP's `ZygoteFailure` does, naming why.
//! Boundary module (JNI, fork, signals): the `unsafe` of this crate.
#![allow(unsafe_code)]

use core::ffi::{CStr, c_char, c_int, c_void};
use std::ffi::CString;
use std::io::Write as _;
use std::os::fd::{BorrowedFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};

#[allow(
    dead_code,
    non_upper_case_globals,
    non_snake_case,
    non_camel_case_types,
    clippy::all
)]
mod jni {
    include!(concat!(env!("OUT_DIR"), "/jni.rs"));
}

type Env = *mut *const jni::JNINativeInterface;
/// jni.h's references as the generated table spells them (`void *`).
type JObject = *mut c_void;

/// Calls the JNIEnv function `$f` of `$env`; inside an unsafe block, under that function's JNI contract.
macro_rules! jni_call {
    ($env:expr, $f:ident $(, $arg:expr)* $(,)?) => {{
        let env: Env = $env;
        let f = (**env).$f.expect(concat!("JNIEnv has no ", stringify!($f)));
        f(env $(, $arg)*)
    }};
}

/// Zygote.java's class (global reference) and `callPostForkChildHooks`, cached at registration as AOSP's `gZygoteClass` / `gCallPostForkChildHooks`.
static ZYGOTE_CLASS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static POST_FORK_CHILD: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
/// AOSP `gZygoteSocketFD`: the listening socket, closed in every child forkRepeatedly makes.
static ZYGOTE_SOCKET: AtomicI32 = AtomicI32::new(-1);
/// AOSP `gUsapPoolSocketFD`: closed in every child.
static USAP_POOL_SOCKET: AtomicI32 = AtomicI32::new(-1);
/// The plan channel's zygote end (module doc).
static PLAN_SOCKET: AtomicI32 = AtomicI32::new(-1);
/// AOSP `gSystemServerSocketFd`: the exit channel ([`atl_specialize::EXIT_SOCKET`]), -1 when atld passed none; closed in every child.
static EXIT_SOCKET: AtomicI32 = AtomicI32::new(-1);

/// AOSP `PROCESS_PRIORITY_MAX` / `_DEFAULT` (com_android_internal_os_Zygote.cpp): the forking thread's nice values around a fork.
const PROCESS_PRIORITY_MAX: c_int = -20;
const PROCESS_PRIORITY_DEFAULT: c_int = 0;
/// bionic's MAX_TASK_COMM_LEN - 1 (Zygote.cpp `MAX_NAME_LENGTH`).
const MAX_NAME_LENGTH: usize = 15;
/// cutils sockets.h `ANDROID_SOCKET_ENV_PREFIX`.
const ANDROID_SOCKET_ENV_PREFIX: &str = "ANDROID_SOCKET_";

/// AOSP `ZygoteFailure`: the message on stderr (the process's log) and the VM's fatal error, which aborts.
fn failure(env: Env, msg: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "zygote: {msg}");
    let text = CString::new(msg.replace('\0', " ")).unwrap_or_default();
    // SAFETY: a valid env of this thread; FatalError does not return
    unsafe { jni_call!(env, FatalError, text.as_ptr()) };
    std::process::abort()
}

/// cutils `android_get_control_socket`: the descriptor init (here atld or the gate) passed for `name`.
fn control_socket(name: &str) -> Option<RawFd> {
    std::env::var(format!("{ANDROID_SOCKET_ENV_PREFIX}{name}"))
        .ok()?
        .parse()
        .ok()
}

/// A Java string as Rust's, None for null.
fn string(env: Env, s: JObject) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: `s` is a live jstring of this env; the chars are released before return
    unsafe {
        let p = jni_call!(env, GetStringUTFChars, s, core::ptr::null_mut());
        if p.is_null() {
            failure(env, "GetStringUTFChars failed");
        }
        let out = CStr::from_ptr(p).to_string_lossy().into_owned();
        jni_call!(env, ReleaseStringUTFChars, s, p);
        Some(out)
    }
}

/// A Java `int[]` as a Vec, None for null.
fn ints(env: Env, a: JObject) -> Option<Vec<i32>> {
    if a.is_null() {
        return None;
    }
    // SAFETY: `a` is a live jintArray of this env; the region copy writes exactly its length
    unsafe {
        let len = jni_call!(env, GetArrayLength, a);
        let mut v = vec![0i32; usize::try_from(len).unwrap_or(0)];
        jni_call!(env, GetIntArrayRegion, a, 0, len, v.as_mut_ptr());
        Some(v)
    }
}

/// Zygote.cpp `SigChldHandler`: reaps every exited child and reports each on the exit channel (`sendSigChildStatus`). Only async-signal-safe calls; AOSP's per-child log line needs its async-safe logger, which this process lacks.
extern "C" fn sig_chld(_: c_int, info: *mut libc::siginfo_t, _: *mut c_void) {
    // SAFETY: errno, waitpid and send are async-signal-safe; errno is restored as the handler found it; `info` is the kernel's for this delivery (SA_SIGINFO)
    unsafe {
        let saved = *libc::__errno_location();
        let uid = if info.is_null() { 0 } else { (*info).si_uid() };
        let socket = EXIT_SOCKET.load(Ordering::Relaxed);
        let mut status = 0;
        loop {
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
            if pid <= 0 {
                break;
            }
            if socket >= 0 {
                let m = atl_specialize::ChildExit { pid, uid, status }.encode();
                // non-blocking as AOSP's SOCK_NONBLOCK: a full queue loses the message, never stalls the zygote
                libc::send(
                    socket,
                    m.as_ptr().cast(),
                    m.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                );
            }
        }
        *libc::__errno_location() = saved;
    }
}

/// Zygote.cpp `SetSignalHandlers`: SIGCHLD reaps, SIGHUP is ignored.
fn set_signal_handlers() {
    // SAFETY: plain sigaction calls with zeroed, then filled, structs
    unsafe {
        let mut chld: libc::sigaction = core::mem::zeroed();
        chld.sa_flags = libc::SA_SIGINFO;
        let handler: extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) = sig_chld;
        chld.sa_sigaction = handler as libc::sighandler_t;
        libc::sigaction(libc::SIGCHLD, &chld, core::ptr::null_mut());
        let mut hup: libc::sigaction = core::mem::zeroed();
        hup.sa_sigaction = libc::SIG_IGN;
        libc::sigaction(libc::SIGHUP, &hup, core::ptr::null_mut());
    }
}

/// Zygote.cpp `UnsetChldSignalHandler`.
fn unset_chld_handler() {
    // SAFETY: as above
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(libc::SIGCHLD, &sa, core::ptr::null_mut());
    }
}

/// Blocks (`how` = SIG_BLOCK) or unblocks one signal for this thread (Zygote.cpp `BlockSignal` / `UnblockSignal`).
fn mask(how: c_int, sig: c_int) {
    // SAFETY: a stack sigset filled by sigemptyset / sigaddset
    unsafe {
        let mut set: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::sigprocmask(how, &set, core::ptr::null_mut());
    }
}

/// `setpriority(PRIO_PROCESS, 0, n)`; as in AOSP the result is not checked (a nice below 0 needs CAP_SYS_NICE of the initial user namespace, which a desktop session's zygote lacks).
fn set_priority(n: c_int) {
    // SAFETY: no pointers
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, n) };
}

/// Zygote.cpp `DetachDescriptors`: each descriptor of the parent's sessions becomes /dev/null, so nothing the child does reaches them.
fn detach(env: Env, fds: &[i32]) {
    if fds.is_empty() {
        return;
    }
    // SAFETY: open / dup3 / close on descriptors this process owns
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if null < 0 {
            failure(
                env,
                &format!(
                    "Failed to open /dev/null: {}",
                    std::io::Error::last_os_error()
                ),
            );
        }
        for &fd in fds.iter().filter(|&&fd| fd >= 0) {
            if libc::dup3(null, fd, libc::O_CLOEXEC) < 0 {
                failure(
                    env,
                    &format!(
                        "Failed dup3() on descriptor {fd}: {}",
                        std::io::Error::last_os_error()
                    ),
                );
            }
        }
        libc::close(null);
    }
}

/// Zygote.cpp `SetThreadName`: a long dotted name keeps its last 15 bytes, then the kernel's 15-byte limit.
fn thread_name(name: &str) -> CString {
    let bytes = name.as_bytes();
    let start = if bytes.len() >= MAX_NAME_LENGTH && !name.contains('@') && name.contains('.') {
        bytes.len() - MAX_NAME_LENGTH
    } else {
        0
    };
    let tail: Vec<u8> = bytes[start..]
        .iter()
        .copied()
        .take(MAX_NAME_LENGTH)
        .filter(|&b| b != 0)
        .collect();
    CString::new(tail).unwrap_or_default()
}

/// Zygote.cpp `PreInitializeNativeBridge` at SpecializeCommon: libnativebridge's pre-initialization with the app's data dir, when ART loaded a bridge.
/// The ISA goes as null: the plan's sandbox already holds the app's cpuinfo, as ART's `-Xnative-bridge-app-data-dir` start assumes (patches/aosp/art).
/// Skipped as AOSP skips it (no bridge loaded: NativeBridgeAvailable false); said on stderr when that is a failed load (NativeBridgeError), not an unconfigured bridge.
fn pre_initialize_native_bridge(env: Env, app_data_dir: Option<&str>) {
    // SAFETY: dlopen with RTLD_NOLOAD only finds the copy ART loaded; the symbols have native_bridge.h's C signatures
    unsafe {
        let lib = libc::dlopen(
            c"libnativebridge.so".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_NOLOAD,
        );
        if lib.is_null() {
            let e = libc::dlerror();
            let why = if e.is_null() {
                String::new()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            };
            let _ = writeln!(
                std::io::stderr(),
                "zygote: no native bridge: libnativebridge.so is not loaded ({why})"
            );
            return;
        }
        let available = libc::dlsym(lib, c"NativeBridgeAvailable".as_ptr());
        let error = libc::dlsym(lib, c"NativeBridgeError".as_ptr());
        let pre = libc::dlsym(lib, c"PreInitializeNativeBridge".as_ptr());
        if available.is_null() || error.is_null() || pre.is_null() {
            failure(
                env,
                "libnativebridge lacks NativeBridgeAvailable / NativeBridgeError / PreInitializeNativeBridge",
            );
        }
        let available: extern "C" fn() -> bool = core::mem::transmute(available);
        if !available() {
            let error: extern "C" fn() -> bool = core::mem::transmute(error);
            if error() {
                let _ = writeln!(
                    std::io::stderr(),
                    "zygote: no native bridge: the zygote's load of it failed (NativeBridgeError)"
                );
            }
            return;
        }
        let pre: extern "C" fn(*const c_char, *const c_char) -> bool = core::mem::transmute(pre);
        let dir = CString::new(app_data_dir.unwrap_or(".")).unwrap_or_default();
        if !pre(dir.as_ptr(), core::ptr::null()) {
            failure(env, "PreInitializeNativeBridge failed");
        }
    }
}

/// A request and the descriptors that came with it.
type Received = (atl_specialize::Request, Vec<OwnedFd>);

/// The next plan from the plan channel.
fn recv_plan(env: Env) -> Received {
    let fd = PLAN_SOCKET.load(Ordering::Relaxed);
    if fd < 0 {
        failure(env, "no plan channel (nativeInitNativeState found none)");
    }
    // SAFETY: the channel's descriptor stays open for the zygote's life
    let socket = unsafe { BorrowedFd::borrow_raw(fd) };
    match atl_specialize::recv(socket) {
        Ok(r) => r,
        Err(e) => failure(env, &format!("plan channel: {e}")),
    }
}

/// The next plan, checked against the request's uid and nice name.
fn next_plan(env: Env, uid: i32, nice_name: Option<&str>) -> Received {
    let received = recv_plan(env);
    check_plan(env, &received.0, uid, nice_name);
    received
}

/// Ends the zygote when `request` is not for the request with `uid` and `nice_name`.
fn check_plan(env: Env, request: &atl_specialize::Request, uid: i32, nice_name: Option<&str>) {
    if u32::try_from(uid).ok() != Some(request.plan.uid)
        || nice_name != Some(request.nice_name.as_str())
    {
        failure(
            env,
            &format!(
                "plan for uid {} '{}' does not match the request: uid {uid} '{}'",
                request.plan.uid,
                request.nice_name,
                nice_name.unwrap_or("")
            ),
        );
    }
}

/// The plan of the fork in progress, read by the parent before the fork; the child's copy is what `nativeSpecializeAppProcess` specializes with (AOSP's child path for a SYSTEM_UID peer: forkSimpleApps -> childMain -> specializeAppProcess).
static FORKED_PLAN: Mutex<Option<Received>> = Mutex::new(None);

/// This child's launcher options ([`atl_specialize::Request::launch`]), each NUL-terminated, in order; set once, by specialize_common.
static LAUNCH: OnceLock<Vec<u8>> = OnceLock::new();

/// The launcher options of this zygote child, for atl-app-launcher's onZygoteInit hook (found by dlsym): the bytes ([`LAUNCH`]), their count in `*len`; null in a process that is no zygote child or whose request had none. Valid for the process's life.
///
/// # Safety
/// `len` is a valid pointer to a `usize`.
// SAFETY: a name nothing else in the process defines
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atl_zygote_child_launch(len: *mut usize) -> *const u8 {
    let Some(bytes) = LAUNCH.get() else {
        return core::ptr::null();
    };
    // SAFETY: the caller's contract
    unsafe { *len = bytes.len() };
    bytes.as_ptr()
}

/// Zygote.cpp `ForkCommon` (non-system_server): the fork with SIGCHLD blocked around it; the child's copies of `close` become /dev/null. Returns fork's result.
/// Every child also loses the plan channel (ATL's: only the zygote reads plans).
fn fork_common(env: Env, close: &[i32]) -> i32 {
    set_priority(PROCESS_PRIORITY_MAX);
    set_signal_handlers();
    mask(libc::SIG_BLOCK, libc::SIGCHLD);
    // SAFETY: the zygote is single-threaded here (ZygoteHooks.preFork stopped the daemons; ART checks it); the child runs only native code of this module until Java resumes
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        set_priority(PROCESS_PRIORITY_MAX);
        let mut all = close.to_vec();
        all.push(PLAN_SOCKET.load(Ordering::Relaxed));
        // AOSP's child resets gSystemServerSocketFd and closes it (Zygote.cpp ForkCommon, fds_to_close)
        let exits = EXIT_SOCKET.swap(-1, Ordering::Relaxed);
        if exits >= 0 {
            all.push(exits);
        }
        detach(env, &all);
    } else if pid < 0 {
        let _ = writeln!(
            std::io::stderr(),
            "zygote: Failed to fork child process: {}",
            std::io::Error::last_os_error()
        );
    }
    mask(libc::SIG_UNBLOCK, libc::SIGCHLD);
    if pid != 0 {
        set_priority(PROCESS_PRIORITY_DEFAULT);
    }
    pid
}

/// Zygote.cpp `SpecializeCommon`, the specialization by atl-specialize: the request's environment and descriptors, sandbox, native bridge, thread name, post-fork hooks.
fn specialize_common(
    env: Env,
    (request, fds): Received,
    nice: Option<&str>,
    data_dir: Option<&str>,
    runtime_flags: i32,
    is_child_zygote: u8,
    instruction_set: JObject,
) {
    if let Err(e) = atl_specialize::adopt(&request, fds)
        .and_then(|()| atl_specialize::specialize(&request.plan))
    {
        failure(env, &e.to_string());
    }
    if let Some(launch) = &request.launch {
        let mut bytes = Vec::new();
        for option in launch {
            bytes.extend_from_slice(option.as_bytes());
            bytes.push(0);
        }
        if LAUNCH.set(bytes).is_err() {
            failure(env, "a second launch section in one process");
        }
    }
    pre_initialize_native_bridge(env, data_dir);
    if let Some(n) = nice {
        let name = thread_name(n);
        // SAFETY: the current thread and a NUL-terminated name of at most 15 bytes
        unsafe { libc::pthread_setname_np(libc::pthread_self(), name.as_ptr()) };
    }
    unset_chld_handler();
    // SAFETY: the class and method cached at registration; arguments as callPostForkChildHooks(IZZLjava/lang/String;)V
    unsafe {
        jni_call!(
            env,
            CallStaticVoidMethod,
            ZYGOTE_CLASS.load(Ordering::Relaxed),
            POST_FORK_CHILD.load(Ordering::Relaxed).cast(),
            runtime_flags,
            0 as c_int,
            c_int::from(is_child_zygote),
            instruction_set
        );
    }
    // back to the launch plan's value, which the sandbox set and AOSP's DEFAULT would erase
    set_priority(request.plan.birth_nice.unwrap_or(PROCESS_PRIORITY_DEFAULT));
    // SAFETY: this thread's env
    if unsafe { jni_call!(env, ExceptionCheck) } != 0 {
        failure(env, "Error calling post fork hooks.");
    }
}

/// Zygote.cpp `nativeForkAndSpecialize` = `ForkCommon` + `SpecializeCommon`: ZygoteConnection's path for a request forkSimpleApps does not take.
#[allow(clippy::too_many_arguments)]
extern "C" fn native_fork_and_specialize(
    env: Env,
    _class: JObject,
    uid: i32,
    _gid: i32,
    _gids: JObject,
    runtime_flags: i32,
    _rlimits: JObject,
    _mount_external: i32,
    _se_info: JObject,
    nice_name: JObject,
    fds_to_close: JObject,
    _fds_to_ignore: JObject,
    is_child_zygote: u8,
    instruction_set: JObject,
    app_data_dir: JObject,
    _is_top_app: u8,
    _pkg_data_info_list: JObject,
    _allowlisted_data_info_list: JObject,
    _mount_data_dirs: u8,
    _mount_storage_dirs: u8,
    _mount_sysprop_overrides: u8,
) -> i32 {
    if is_child_zygote != 0 {
        failure(
            env,
            "child zygotes (app / webview zygote) are not part of ATL",
        );
    }
    let Some(mut close) = ints(env, fds_to_close) else {
        failure(env, "Zygote received a null fds_to_close vector.");
    };
    close.push(USAP_POOL_SOCKET.load(Ordering::Relaxed));
    let nice = string(env, nice_name);
    let data_dir = string(env, app_data_dir);
    let plan = next_plan(env, uid, nice.as_deref());
    let pid = fork_common(env, &close);
    if pid != 0 {
        return pid;
    }
    specialize_common(
        env,
        plan,
        nice.as_deref(),
        data_dir.as_deref(),
        runtime_flags,
        is_child_zygote,
        instruction_set,
    );
    0
}

extern "C" fn native_init_native_state(env: Env, _class: JObject, is_primary: u8) {
    let (zygote, usap) = if is_primary != 0 {
        ("zygote", "usap_pool_primary")
    } else {
        ("zygote_secondary", "usap_pool_secondary")
    };
    ZYGOTE_SOCKET.store(control_socket(zygote).unwrap_or(-1), Ordering::Relaxed);
    USAP_POOL_SOCKET.store(control_socket(usap).unwrap_or(-1), Ordering::Relaxed);
    // AOSP initUnsolSocketToSystemServer (Zygote.cpp nativeInitNativeState): optional, as AOSP's zygote runs on when its socket cannot be made
    EXIT_SOCKET.store(
        control_socket(atl_specialize::EXIT_SOCKET).unwrap_or(-1),
        Ordering::Relaxed,
    );
    match control_socket(atl_specialize::PLAN_SOCKET) {
        Some(fd) => PLAN_SOCKET.store(fd, Ordering::Relaxed),
        None => failure(
            env,
            &format!(
                "no plan channel: {ANDROID_SOCKET_ENV_PREFIX}{} unset",
                atl_specialize::PLAN_SOCKET
            ),
        ),
    }
}

extern "C" fn native_fork_system_server(
    env: Env,
    _: JObject,
    _: i32,
    _: i32,
    _: JObject,
    _: i32,
    _: JObject,
    _: i64,
    _: i64,
) -> i32 {
    failure(env, "no system_server fork: atld is ATL's system_server")
}

/// AOSP keeps a table of descriptors allowed across fork (`FileDescriptorTable`) and aborts on others; ATL's child gets only what the plan binds, so no table is kept: nothing to allow.
extern "C" fn native_allow_file_across_fork(_: Env, _: JObject, _: JObject) {}

/// AOSP: bionic's zygote-child malloc options (`M_SET_ZYGOTE_CHILD`, `M_DECAY_TIME`); glibc's malloc has neither.
extern "C" fn native_pre_application_init(_: Env, _: JObject) {}

extern "C" fn native_install_seccomp_uid_gid_filter(env: Env, _: JObject, _: i32, _: i32) {
    failure(
        env,
        "the uid/gid seccomp filter is system_server's; ATL has none",
    )
}

extern "C" fn native_fork_app(
    env: Env,
    _: JObject,
    _: i32,
    _: i32,
    _: JObject,
    _: u8,
    _: u8,
) -> i32 {
    failure(
        env,
        "the USAP pool is off in ATL (ZygoteConfig USAP_POOL_ENABLED_DEFAULT)",
    )
}

/// @CriticalNative: no env. The pool is off: no entry is ever added.
extern "C" fn native_add_usap_table_entry(_: i32, _: i32) {
    let _ = writeln!(
        std::io::stderr(),
        "zygote: USAP table entry with the pool off"
    );
    std::process::abort()
}

/// @CriticalNative: no env. No pool, so no entry to remove.
extern "C" fn native_remove_usap_table_entry(_: i32) -> u8 {
    0
}

/// Zygote.cpp `nativeSpecializeAppProcess` = `SpecializeCommon`, in a child `nativeForkRepeatedly` made (Zygote.childMain): specializes with the plan read for this fork, checked again against the parsed request.
#[allow(clippy::too_many_arguments)]
extern "C" fn native_specialize_app_process(
    env: Env,
    _class: JObject,
    uid: i32,
    _gid: i32,
    _gids: JObject,
    runtime_flags: i32,
    _rlimits: JObject,
    _mount_external: i32,
    _se_info: JObject,
    nice_name: JObject,
    is_child_zygote: u8,
    instruction_set: JObject,
    app_data_dir: JObject,
    _is_top_app: u8,
    _pkg_data_info_list: JObject,
    _allowlisted_data_info_list: JObject,
    _mount_data_dirs: u8,
    _mount_storage_dirs: u8,
    _mount_sysprop_overrides: u8,
) {
    if is_child_zygote != 0 {
        failure(
            env,
            "child zygotes (app / webview zygote) are not part of ATL",
        );
    }
    let Some(plan) = FORKED_PLAN.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        failure(
            env,
            "specialization without a forked plan: the USAP pool and child zygotes are not in ATL",
        );
    };
    let nice = string(env, nice_name);
    check_plan(env, &plan.0, uid, nice.as_deref());
    let data_dir = string(env, app_data_dir);
    specialize_common(
        env,
        plan,
        nice.as_deref(),
        data_dir.as_deref(),
        runtime_flags,
        is_child_zygote,
        instruction_set,
    );
}

extern "C" fn native_get_usap_pipe_fds(env: Env, _: JObject) -> JObject {
    // SAFETY: this thread's env
    unsafe { jni_call!(env, NewIntArray, 0) }
}

extern "C" fn native_get_usap_pool_event_fd(_: Env, _: JObject) -> i32 {
    -1
}

extern "C" fn native_get_usap_pool_count(_: Env, _: JObject) -> i32 {
    0
}

extern "C" fn native_empty_usap_pool(_: Env, _: JObject) {}

extern "C" fn native_block_sig_term(_: Env, _: JObject) {
    mask(libc::SIG_BLOCK, libc::SIGTERM);
}

extern "C" fn native_unblock_sig_term(_: Env, _: JObject) {
    mask(libc::SIG_UNBLOCK, libc::SIGTERM);
}

extern "C" fn native_boost_usap_priority(_: Env, _: JObject) {
    set_priority(PROCESS_PRIORITY_MAX);
}

/// Zygote.cpp `nativeParseSigChld`: `out` = pid, uid, status of one exit-channel message ([`atl_specialize::ChildExit`]); returns 3, or -1 for anything else (AOSP's answer to bad input).
extern "C" fn native_parse_sig_chld(
    env: Env,
    _: JObject,
    input: JObject,
    len: i32,
    out: JObject,
) -> i32 {
    if input.is_null() || out.is_null() {
        return -1;
    }
    let Ok(n) = usize::try_from(len) else {
        return -1;
    };
    if n != atl_specialize::ChildExit::LEN {
        return -1;
    }
    let mut bytes = [0i8; atl_specialize::ChildExit::LEN];
    // SAFETY: live arrays of this env; the region copies are bounded by the checked lengths (a short array raises, as AOSP's IllegalArgumentException)
    unsafe {
        if jni_call!(env, GetArrayLength, input) < len || jni_call!(env, GetArrayLength, out) != 3 {
            return -1;
        }
        jni_call!(env, GetByteArrayRegion, input, 0, len, bytes.as_mut_ptr());
        let bytes = bytes.map(|b| b.to_ne_bytes()[0]);
        let Some(e) = atl_specialize::ChildExit::parse(&bytes) else {
            return -1;
        };
        let v = [e.pid, e.uid.cast_signed(), e.status];
        jni_call!(env, SetIntArrayRegion, out, 0, 3, v.as_ptr());
    }
    3
}

/// Heap tagging (MTE, TBI) is a bionic malloc feature; glibc's has none.
extern "C" fn native_supports_memory_tagging(_: Env, _: JObject) -> u8 {
    0
}

extern "C" fn native_supports_tagged_pointers(_: Env, _: JObject) -> u8 {
    0
}

/// `M_HEAP_TAGGING_LEVEL_NONE`.
extern "C" fn native_current_tagging_level(_: Env, _: JObject) -> i32 {
    0
}

/// The preload descriptor allowlist belongs to AOSP's `FileDescriptorTable` (see native_allow_file_across_fork): none kept.
extern "C" fn native_mark_opened_files_before_preload(_: Env, _: JObject) {}

extern "C" fn native_allow_files_opened_by_preload(_: Env, _: JObject) {}

/// ZygoteCommandBuffer.cpp `MAX_COMMAND_BYTES`.
const MAX_COMMAND_BYTES: usize = 32768;
/// ZygoteCommandBuffer.cpp `NICE_NAME_BYTES`: the recorded nice name keeps at most 127 bytes.
const NICE_NAME_BYTES: usize = 128;
/// ZygoteCommandBuffer.cpp `buffersAllocd`: one live buffer per process.
static BUFFER_LIVE: AtomicBool = AtomicBool::new(false);
/// The arguments isSimpleForkCommand reads values of.
const SETUID: &[u8] = b"--setuid=";
const SETGID: &[u8] = b"--setgid=";
const NICE_NAME: &[u8] = b"--nice-name=";

/// ZygoteCommandBuffer.cpp `digitsVal`: decimal digits only, no sign, within i32; -1 otherwise.
fn digits_val(s: &[u8]) -> i32 {
    let mut r: i32 = 0;
    for &b in s {
        if !b.is_ascii_digit() {
            return -1;
        }
        r = match r
            .checked_mul(10)
            .and_then(|r| r.checked_add(i32::from(b - b'0')))
        {
            Some(r) => r,
            None => return -1,
        };
    }
    r
}

/// ZygoteCommandBuffer.cpp `haveWrapProperty`: a `wrap.<nice name>` system property exists (the app wants a wrapper process, which only the Java path starts).
/// The property API is bionic's, which atl-bionic provides in this process; without it the zygote cannot answer, so it ends.
fn have_wrap_property(env: Env, nice: &str) -> bool {
    let Ok(name) = CString::new(format!("wrap.{nice}")) else {
        return false;
    };
    // SAFETY: dlsym on the global scope; the symbol has bionic's `const prop_info* __system_property_find(const char*)` signature
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, c"__system_property_find".as_ptr());
        if f.is_null() {
            failure(env, "__system_property_find not loaded (atl-bionic)");
        }
        let f: extern "C" fn(*const c_char) -> *const c_void = core::mem::transmute(f);
        !f(name.as_ptr()).is_null()
    }
}

/// SO_PEERCRED's uid of `fd` (ZygoteCommandBuffer.cpp `getSocketPeerUid`).
fn peer_uid(env: Env, fd: RawFd) -> u32 {
    let mut cred: libc::ucred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = core::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into `cred`
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc == -1 || len as usize != core::mem::size_of::<libc::ucred>() {
        failure(
            env,
            &format!(
                "Failed to get socket credentials, {}",
                std::io::Error::last_os_error()
            ),
        );
    }
    cred.uid
}

/// `getsockopt` / `setsockopt` of a `timeval` option (the session socket's timeouts).
fn timeout(fd: RawFd, opt: c_int, set: Option<libc::timeval>) -> std::io::Result<libc::timeval> {
    let mut tv = set.unwrap_or(libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    });
    let mut len = core::mem::size_of::<libc::timeval>() as libc::socklen_t;
    // SAFETY: the option value is a timeval of `len` bytes
    let rc = unsafe {
        if set.is_some() {
            libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&raw const tv).cast(), len)
        } else {
            libc::getsockopt(fd, libc::SOL_SOCKET, opt, (&raw mut tv).cast(), &mut len)
        }
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(tv)
}

/// ZygoteCommandBuffer.cpp `NativeCommandBuffer`: the command's lines as read from the session socket.
struct CommandBuffer {
    fd: RawFd,
    buf: Vec<u8>,
    end: usize,
    next: usize,
    lines_left: i64,
    /// `mNiceName`: the last simple fork command's nice name.
    nice_name: String,
}

impl CommandBuffer {
    /// `readLine`: the next line (without its newline), reading as needed; None at EOF or a full buffer.
    fn read_line(&mut self, env: Env) -> Option<(usize, usize)> {
        let start = self.next;
        loop {
            if self.next == self.end {
                if self.end == MAX_COMMAND_BYTES {
                    return None;
                }
                if self.fd == -1 {
                    failure(
                        env,
                        "ZygoteCommandBuffer.readLine attempted to read from mFd -1",
                    );
                }
                let n = loop {
                    // SAFETY: reading into the buffer's free tail
                    let n = unsafe {
                        libc::read(
                            self.fd,
                            self.buf[self.end..].as_mut_ptr().cast(),
                            MAX_COMMAND_BYTES - self.end,
                        )
                    };
                    if n < 0
                        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                    {
                        continue;
                    }
                    break n;
                };
                if n == 0 {
                    return None;
                }
                let Ok(n) = usize::try_from(n) else {
                    failure(
                        env,
                        &format!(
                            "session socket read failed: {}",
                            std::io::Error::last_os_error()
                        ),
                    );
                };
                if n == MAX_COMMAND_BYTES - self.end {
                    failure(env, "ZygoteCommandBuffer overflowed: command too long");
                }
                self.end += n;
            }
            match self.buf[self.next..self.end]
                .iter()
                .position(|&b| b == b'\n')
            {
                None => self.next = self.end,
                Some(i) => {
                    let nl = self.next + i;
                    self.next = nl + 1;
                    self.lines_left -= 1;
                    if self.lines_left < 0 {
                        failure(
                            env,
                            "ZygoteCommandBuffer.readLine attempted to read past end of command",
                        );
                    }
                    return Some((start, nl));
                }
            }
        }
    }

    /// `getCount`: the first line's argument count; 0 at EOF.
    fn count(&mut self, env: Env) -> i32 {
        self.lines_left = 1;
        let Some((s, e)) = self.read_line(env) else {
            return 0;
        };
        // atol: leading digits, else 0
        let text = String::from_utf8_lossy(&self.buf[s..e]);
        let digits: String = text
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let n: i64 = digits.parse().unwrap_or(0);
        if n <= 0 || n >= (MAX_COMMAND_BYTES / 2) as i64 {
            failure(env, &format!("Unreasonable argument count {n}"));
        }
        self.lines_left = n;
        n as i32
    }

    /// `reset`: the next read starts again at the command's count line.
    fn reset(&mut self) {
        self.next = 0;
    }

    /// `readAllLines`: the rest of the current command buffered, nothing past it read.
    fn read_all_lines(&mut self, env: Env) {
        while self.lines_left > 0 {
            self.read_line(env);
        }
    }

    /// `clear`: empty, for the next command.
    fn clear(&mut self) {
        self.reset();
        self.nice_name.clear();
        self.end = 0;
    }

    /// The buffered command's arguments (count line skipped), as far as buffered.
    fn args(&self) -> impl Iterator<Item = &[u8]> {
        let mut lines = self.buf[..self.end].split(|&b| b == b'\n');
        let count = lines
            .next()
            .and_then(|l| std::str::from_utf8(l).ok())
            .and_then(|l| l.trim().parse::<usize>().ok())
            .unwrap_or(0);
        lines.take(count)
    }

    /// The buffered command's `--setuid=` and `--nice-name=` values: what its plan is checked against.
    fn ids(&self) -> (i32, Option<String>) {
        let mut uid = -1;
        let mut nice = None;
        for a in self.args() {
            if let Some(v) = a.strip_prefix(SETUID) {
                uid = digits_val(v);
            } else if let Some(v) = a.strip_prefix(NICE_NAME) {
                nice = Some(String::from_utf8_lossy(v).into_owned());
            }
        }
        (uid, nice)
    }

    /// `isSimpleForkCommand` (ZygoteCommandBuffer.cpp): from after the count line, whether the command is an app fork forkRepeatedly may serve:
    /// `--runtime-args`, `--setuid` >= `min_uid` and `--setgid` present; no `--invoke-with`, `--start-child-zygote`, `--capabilities`, nor a `wrap.<nice name>` property. Records the nice name.
    fn is_simple_fork_command(&mut self, env: Env, min_uid: i32) -> bool {
        if self.lines_left <= 0 || self.lines_left >= (MAX_COMMAND_BYTES / 2) as i64 {
            return false;
        }
        let (mut setuid, mut setgid, mut runtime_args) = (false, false, false);
        while self.lines_left > 0 {
            let Some((s, e)) = self.read_line(env) else {
                return false;
            };
            let arg = &self.buf[s..e];
            if arg == b"--runtime-args" {
                runtime_args = true;
            } else if let Some(v) = arg.strip_prefix(NICE_NAME) {
                let v = &v[..v.len().min(NICE_NAME_BYTES - 1)];
                self.nice_name = String::from_utf8_lossy(v).into_owned();
                if have_wrap_property(env, &self.nice_name) {
                    return false;
                }
            } else if arg == b"--invoke-with"
                || arg == b"--start-child-zygote"
                || arg.starts_with(b"--capabilities")
            {
                return false;
            } else if let Some(v) = arg.strip_prefix(SETUID) {
                if digits_val(v) < min_uid {
                    return false;
                }
                setuid = true;
            } else if let Some(v) = arg.strip_prefix(SETGID) {
                if digits_val(v) == -1 {
                    return false;
                }
                setgid = true;
            }
        }
        runtime_args && setuid && setgid
    }

    /// `insert`: a line appended to a socket-less buffer.
    fn insert(&mut self, env: Env, line: &[u8]) {
        if self.end + line.len() >= MAX_COMMAND_BYTES {
            failure(env, "ZygoteCommandBuffer insert past its size");
        }
        self.buf[self.end..self.end + line.len()].copy_from_slice(line);
        self.buf[self.end + line.len()] = b'\n';
        self.end += line.len() + 1;
    }
}

/// The buffer behind a `long` handle from `getNativeBuffer`.
fn buffer<'a>(handle: i64) -> &'a mut CommandBuffer {
    // SAFETY: Java passes back the pointer getNativeBuffer returned until freeNativeBuffer; the one buffer is used by the one zygote thread
    unsafe { &mut *(handle as usize as *mut CommandBuffer) }
}

extern "C" fn cb_get_native_buffer(env: Env, _: JObject, fd: i32) -> i64 {
    if BUFFER_LIVE.swap(true, Ordering::Relaxed) {
        failure(env, "a second ZygoteCommandBuffer while one is live");
    }
    let b = Box::new(CommandBuffer {
        fd,
        buf: vec![0; MAX_COMMAND_BYTES],
        end: 0,
        next: 0,
        lines_left: 0,
        nice_name: String::new(),
    });
    Box::into_raw(b) as usize as i64
}

extern "C" fn cb_free_native_buffer(env: Env, _: JObject, handle: i64) {
    if !BUFFER_LIVE.swap(false, Ordering::Relaxed) {
        failure(env, "freeNativeBuffer without a live buffer");
    }
    // SAFETY: the pointer cb_get_native_buffer made, freed once (BUFFER_LIVE)
    drop(unsafe { Box::from_raw(handle as usize as *mut CommandBuffer) });
}

extern "C" fn cb_insert(env: Env, _: JObject, handle: i64, line: JObject) {
    let text = string(env, line).unwrap_or_default();
    buffer(handle).insert(env, text.as_bytes());
}

extern "C" fn cb_next_arg(env: Env, _: JObject, handle: i64) -> JObject {
    let b = buffer(handle);
    let Some((s, e)) = b.read_line(env) else {
        failure(env, "Incomplete zygote command");
    };
    let line = CString::new(b.buf[s..e].to_vec()).unwrap_or_default();
    // SAFETY: this thread's env, a NUL-terminated string
    unsafe { jni_call!(env, NewStringUTF, line.as_ptr()) }
}

extern "C" fn cb_read_fully_and_reset(env: Env, _: JObject, handle: i64) {
    let b = buffer(handle);
    b.read_all_lines(env);
    b.reset();
}

extern "C" fn cb_get_count(env: Env, _: JObject, handle: i64) -> i32 {
    buffer(handle).count(env)
}

/// One fork of `nativeForkRepeatedly`: the buffered command's plan read, the fork (Zygote.cpp `forkApp` with known args: the zygote, USAP pool and session sockets closed in the child). The child keeps the plan in [`FORKED_PLAN`].
fn fork_app(env: Env, b: &CommandBuffer) -> i32 {
    let (uid, nice) = b.ids();
    let received = recv_plan(env);
    check_plan(env, &received.0, uid, nice.as_deref());
    *FORKED_PLAN.lock().unwrap_or_else(|e| e.into_inner()) = Some(received);
    let close = [
        ZYGOTE_SOCKET.load(Ordering::Relaxed),
        USAP_POOL_SOCKET.load(Ordering::Relaxed),
        b.fd,
    ];
    let pid = fork_common(env, &close);
    if pid != 0 {
        // the parent's copy is spent, its descriptors with it (a child's log pipe ends when the child does): the next fork reads its own
        FORKED_PLAN.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
    pid
}

/// ZygoteCommandBuffer.cpp `nativeForkRepeatedly` (Zygote.forkSimpleApps, a SYSTEM_UID peer with the pool off): fork the buffered command, reply its pid on the session socket, and repeat while the next command on this
/// or a new session of the same peer uid is a simple fork. true in each child (Java runs childMain); false in the parent with the command it cannot serve buffered and reset.
extern "C" fn cb_fork_repeatedly(
    env: Env,
    _: JObject,
    handle: i64,
    zygote_socket: i32,
    expected_uid: i32,
    min_uid: i32,
    _first_nice_name: JObject,
) -> u8 {
    let b = buffer(handle);
    let session = b.fd;
    let Ok(tv) = timeout(session, libc::SO_RCVTIMEO, None) else {
        failure(env, "Failed to retrieve session socket timeout");
    };
    if i64::from(peer_uid(env, session)) != i64::from(expected_uid) {
        return 0;
    }
    loop {
        b.read_all_lines(env);
        b.reset();
        let pid = fork_app(env, b);
        if pid == 0 {
            return 1;
        }
        // the parent's reply: big-endian pid, then "not wrapped"
        let mut reply = [0u8; 5];
        reply[..4].copy_from_slice(&pid.to_be_bytes());
        let n = loop {
            // SAFETY: writing the 5-byte reply to the session socket
            let n = unsafe { libc::write(session, reply.as_ptr().cast(), reply.len()) };
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break n;
        };
        if n != 5 {
            failure(
                env,
                &format!("Pid write error {n}: {}", std::io::Error::last_os_error()),
            );
        }
        next_session(env, b, zygote_socket, expected_uid, tv);
        if !b.is_simple_fork_command(env, min_uid) {
            break;
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "zygote: forkRepeatedly terminated due to non-simple command"
    );
    b.reset();
    0
}

/// `nativeForkRepeatedly`'s wait for the next command: on the session socket, or on a new connection of the same peer uid that takes the session's descriptor number (so Java's ZygoteConnection stays valid).
/// Returns with the next command's count read.
fn next_session(
    env: Env,
    b: &mut CommandBuffer,
    zygote_socket: RawFd,
    expected_uid: i32,
    tv: libc::timeval,
) {
    let session = b.fd;
    loop {
        let mut valid = true;
        b.clear();
        let mut fds = [
            libc::pollfd {
                fd: zygote_socket,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: session,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = loop {
            // SAFETY: two pollfds on the stack
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break rc;
        };
        if rc < 0 {
            failure(
                env,
                &format!("Poll failed: {}", std::io::Error::last_os_error()),
            );
        }
        if fds[1].revents & libc::POLLIN != 0 {
            if b.count(env) != 0 {
                return;
            }
            // session disconnected
            valid = false;
            // SAFETY: the session descriptor, reused below by dup2
            unsafe { libc::close(session) };
        } else if rc == 0 || fds[0].revents & libc::POLLIN == 0 {
            failure(
                env,
                &format!("Poll returned with no descriptors ready! Poll returned {rc}"),
            );
        }
        let new_fd = loop {
            // SAFETY: accept on the listening socket, no address wanted
            let fd = unsafe {
                libc::accept(zygote_socket, core::ptr::null_mut(), core::ptr::null_mut())
            };
            if fd == -1 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                failure(
                    env,
                    &format!(
                        "Accept({zygote_socket}) failed: {}",
                        std::io::Error::last_os_error()
                    ),
                );
            }
            if i64::from(peer_uid(env, fd)) != i64::from(expected_uid) {
                let _ = writeln!(
                    std::io::stderr(),
                    "zygote: Dropping new connection with a mismatched uid"
                );
                // SAFETY: the connection just accepted
                unsafe { libc::close(fd) };
                if valid {
                    break -1;
                }
                continue;
            }
            if valid {
                // SAFETY: the old session, replaced by dup2 below
                unsafe { libc::close(session) };
            }
            break fd;
        };
        if new_fd == -1 {
            continue;
        }
        if new_fd != session {
            // SAFETY: moves the new connection onto the session's number, then drops the extra descriptor
            unsafe {
                if libc::dup2(new_fd, session) != session {
                    failure(
                        env,
                        &format!(
                            "Failed to move fd {new_fd} to {session}: {}",
                            std::io::Error::last_os_error()
                        ),
                    );
                }
                libc::close(new_fd);
            }
        }
        for opt in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
            if let Err(e) = timeout(session, opt, Some(tv)) {
                failure(
                    env,
                    &format!("Failed to set timeout for socket {session}: {e}"),
                );
            }
        }
    }
}

/// AOSP preloads Android's HALs in the zygote; an ATL process has none.
extern "C" fn native_preload_app_process_hals(_: Env, _: JObject) {}

/// AOSP loads the GL driver before fork; a Linux GPU driver starts threads when loaded, and a zygote with threads cannot fork (ART PreZygoteFork): each child loads its own.
extern "C" fn native_preload_graphics_driver(_: Env, _: JObject) {}

/// One RegisterNatives row: name, signature, function.
type Row = (&'static CStr, &'static CStr, *mut c_void);

/// RegisterNatives of `rows` on `class`; 0 or the negative JNI result AndroidRuntime.cpp's start-up treats as failure.
fn register(env: Env, class: &CStr, rows: &[Row]) -> c_int {
    let methods: Vec<jni::JNINativeMethod> = rows
        .iter()
        .map(|(name, sig, f)| jni::JNINativeMethod {
            name: name.as_ptr().cast_mut(),
            signature: sig.as_ptr().cast_mut(),
            fnPtr: *f,
        })
        .collect();
    // SAFETY: this thread's env; the rows' names and signatures are static strings and every function has the signature its row names
    unsafe {
        let c = jni_call!(env, FindClass, class.as_ptr());
        if c.is_null() {
            return -1;
        }
        let rc = jni_call!(
            env,
            RegisterNatives,
            c,
            methods.as_ptr(),
            methods.len() as c_int
        );
        jni_call!(env, DeleteLocalRef, c);
        rc
    }
}

/// `register_com_android_internal_os_Zygote`: the natives plus the cached class and `callPostForkChildHooks`.
pub(crate) fn register_zygote(env: Env) -> c_int {
    const CLASS: &CStr = c"com/android/internal/os/Zygote";
    // SAFETY: this thread's env; results checked
    unsafe {
        let c = jni_call!(env, FindClass, CLASS.as_ptr());
        if c.is_null() {
            return -1;
        }
        let global = jni_call!(env, NewGlobalRef, c);
        let m = jni_call!(
            env,
            GetStaticMethodID,
            c,
            c"callPostForkChildHooks".as_ptr(),
            c"(IZZLjava/lang/String;)V".as_ptr()
        );
        jni_call!(env, DeleteLocalRef, c);
        if global.is_null() || m.is_null() {
            return -1;
        }
        ZYGOTE_CLASS.store(global, Ordering::Relaxed);
        POST_FORK_CHILD.store(m.cast(), Ordering::Relaxed);
    }
    register(
        env,
        CLASS,
        &[
            (
                c"nativeForkAndSpecialize",
                c"(II[II[[IILjava/lang/String;Ljava/lang/String;[I[IZLjava/lang/String;Ljava/lang/String;Z[Ljava/lang/String;[Ljava/lang/String;ZZZ)I",
                native_fork_and_specialize as *mut c_void,
            ),
            (c"nativeForkSystemServer", c"(II[II[[IJJ)I", native_fork_system_server as *mut c_void),
            (c"nativeAllowFileAcrossFork", c"(Ljava/lang/String;)V", native_allow_file_across_fork as *mut c_void),
            (c"nativePreApplicationInit", c"()V", native_pre_application_init as *mut c_void),
            (c"nativeInstallSeccompUidGidFilter", c"(II)V", native_install_seccomp_uid_gid_filter as *mut c_void),
            (c"nativeForkApp", c"(II[IZZ)I", native_fork_app as *mut c_void),
            (c"nativeAddUsapTableEntry", c"(II)V", native_add_usap_table_entry as *mut c_void),
            (
                c"nativeSpecializeAppProcess",
                c"(II[II[[IILjava/lang/String;Ljava/lang/String;ZLjava/lang/String;Ljava/lang/String;Z[Ljava/lang/String;[Ljava/lang/String;ZZZ)V",
                native_specialize_app_process as *mut c_void,
            ),
            (c"nativeInitNativeState", c"(Z)V", native_init_native_state as *mut c_void),
            (c"nativeGetUsapPipeFDs", c"()[I", native_get_usap_pipe_fds as *mut c_void),
            (c"nativeRemoveUsapTableEntry", c"(I)Z", native_remove_usap_table_entry as *mut c_void),
            (c"nativeGetUsapPoolEventFD", c"()I", native_get_usap_pool_event_fd as *mut c_void),
            (c"nativeGetUsapPoolCount", c"()I", native_get_usap_pool_count as *mut c_void),
            (c"nativeEmptyUsapPool", c"()V", native_empty_usap_pool as *mut c_void),
            (c"nativeBlockSigTerm", c"()V", native_block_sig_term as *mut c_void),
            (c"nativeUnblockSigTerm", c"()V", native_unblock_sig_term as *mut c_void),
            (c"nativeBoostUsapPriority", c"()V", native_boost_usap_priority as *mut c_void),
            (c"nativeParseSigChld", c"([BI[I)I", native_parse_sig_chld as *mut c_void),
            (c"nativeSupportsMemoryTagging", c"()Z", native_supports_memory_tagging as *mut c_void),
            (c"nativeSupportsTaggedPointers", c"()Z", native_supports_tagged_pointers as *mut c_void),
            (c"nativeCurrentTaggingLevel", c"()I", native_current_tagging_level as *mut c_void),
            (c"nativeMarkOpenedFilesBeforePreload", c"()V", native_mark_opened_files_before_preload as *mut c_void),
            (c"nativeAllowFilesOpenedByPreload", c"()V", native_allow_files_opened_by_preload as *mut c_void),
        ],
    )
}

/// `register_com_android_internal_os_ZygoteCommandBuffer`.
pub(crate) fn register_command_buffer(env: Env) -> c_int {
    register(
        env,
        c"com/android/internal/os/ZygoteCommandBuffer",
        &[
            (
                c"getNativeBuffer",
                c"(I)J",
                cb_get_native_buffer as *mut c_void,
            ),
            (
                c"freeNativeBuffer",
                c"(J)V",
                cb_free_native_buffer as *mut c_void,
            ),
            (
                c"insert",
                c"(JLjava/lang/String;)V",
                cb_insert as *mut c_void,
            ),
            (
                c"nativeNextArg",
                c"(J)Ljava/lang/String;",
                cb_next_arg as *mut c_void,
            ),
            (
                c"nativeReadFullyAndReset",
                c"(J)V",
                cb_read_fully_and_reset as *mut c_void,
            ),
            (c"nativeGetCount", c"(J)I", cb_get_count as *mut c_void),
            (
                c"nativeForkRepeatedly",
                c"(JIIILjava/lang/String;)Z",
                cb_fork_repeatedly as *mut c_void,
            ),
        ],
    )
}

/// `register_com_android_internal_os_ZygoteInit`.
pub(crate) fn register_zygote_init(env: Env) -> c_int {
    register(
        env,
        c"com/android/internal/os/ZygoteInit",
        &[
            (
                c"nativePreloadAppProcessHALs",
                c"()V",
                native_preload_app_process_hals as *mut c_void,
            ),
            (
                c"nativePreloadGraphicsDriver",
                c"()V",
                native_preload_graphics_driver as *mut c_void,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_val_is_picky() {
        // ZygoteCommandBuffer.cpp digitsVal: digits only, no sign, i32 range
        assert_eq!(digits_val(b"10001"), 10001);
        assert_eq!(digits_val(b"-1"), -1);
        assert_eq!(digits_val(b"12a"), -1);
        assert_eq!(digits_val(b"2147483647"), i32::MAX);
        assert_eq!(digits_val(b"2147483648"), -1);
    }

    #[test]
    fn ids_read_the_buffered_command_only() {
        let text = b"3\n--setuid=10001\n--nice-name=a.b\nMain\n2\n--setuid=7\n";
        let mut buf = vec![0; MAX_COMMAND_BYTES];
        buf[..text.len()].copy_from_slice(text);
        let b = CommandBuffer {
            fd: -1,
            buf,
            end: text.len(),
            next: 0,
            lines_left: 0,
            nice_name: String::new(),
        };
        assert_eq!(b.ids(), (10001, Some("a.b".to_owned())));
    }

    #[test]
    fn thread_name_follows_set_thread_name() {
        // Zygote.cpp SetThreadName: >= 15 bytes, dotted, no '@' -> the last 15 bytes
        assert_eq!(
            thread_name("com.example.longpackage").as_bytes(),
            b"ple.longpackage"
        );
        assert_eq!(thread_name("short.name").as_bytes(), b"short.name");
        // with '@' the head is kept, cut at 15
        assert_eq!(
            thread_name("com.example.app@1234").as_bytes(),
            b"com.example.app"
        );
    }
}
