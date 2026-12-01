// SPDX-License-Identifier: MIT
//! The natives of `com.android.internal.os.Zygote`, `ZygoteCommandBuffer` and `ZygoteInit` (AOSP com_android_internal_os_Zygote.cpp, _ZygoteCommandBuffer.cpp, _ZygoteInit.cpp), replaced in Rust (providers.toml `libandroid_runtime` `srcs`):
//! AOSP's specialization is SELinux, storage mounts, setresuid and its own seccomp in the device's one namespace set; ATL's child builds its sandbox in-process with atl-specialize from a plan atld sends.
//! AOSP's Java (ZygoteInit.main, ZygoteServer, ZygoteConnection, ZygoteArguments) runs as-is above these.
//!
//! The plan channel (prefork plan S3 "request channel"): a `SOCK_SEQPACKET` control socket found as init passes sockets (`ANDROID_SOCKET_<atl_specialize::PLAN_SOCKET>`); `nativeForkAndSpecialize` reads one plan per request,
//! in order, before the fork, and refuses one whose uid or nice name is not the request's.
//! What only system_server, child zygotes or the USAP pool use (pool off: ZygoteConfig `USAP_POOL_ENABLED_DEFAULT`; atld is ATL's system_server and never a SYSTEM_UID peer) ends the zygote as AOSP's `ZygoteFailure` does, naming why.
//! Boundary module (JNI, fork, signals): the `unsafe` of this crate.
#![allow(unsafe_code)]

use core::ffi::{CStr, c_char, c_int, c_void};
use std::ffi::CString;
use std::io::Write as _;
use std::os::fd::{BorrowedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};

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
/// AOSP `gUsapPoolSocketFD`: closed in every child.
static USAP_POOL_SOCKET: AtomicI32 = AtomicI32::new(-1);
/// The plan channel's zygote end (module doc).
static PLAN_SOCKET: AtomicI32 = AtomicI32::new(-1);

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

/// Zygote.cpp `SigChldHandler`: reaps every exited child. Only async-signal-safe calls; AOSP's per-child log line needs its async-safe logger, which this process lacks.
extern "C" fn sig_chld(_: c_int, _: *mut libc::siginfo_t, _: *mut c_void) {
    // SAFETY: errno and waitpid are async-signal-safe; errno is restored as the handler found it
    unsafe {
        let saved = *libc::__errno_location();
        let mut status = 0;
        while libc::waitpid(-1, &mut status, libc::WNOHANG) > 0 {}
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
fn pre_initialize_native_bridge(env: Env, app_data_dir: Option<&str>) {
    // SAFETY: dlopen with RTLD_NOLOAD only finds the copy ART loaded; the symbols have native_bridge.h's C signatures
    unsafe {
        let lib = libc::dlopen(
            c"libnativebridge.so".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_NOLOAD,
        );
        if lib.is_null() {
            return;
        }
        let available = libc::dlsym(lib, c"NativeBridgeAvailable".as_ptr());
        let pre = libc::dlsym(lib, c"PreInitializeNativeBridge".as_ptr());
        if available.is_null() || pre.is_null() {
            failure(
                env,
                "libnativebridge lacks NativeBridgeAvailable / PreInitializeNativeBridge",
            );
        }
        let available: extern "C" fn() -> bool = core::mem::transmute(available);
        if !available() {
            return;
        }
        let pre: extern "C" fn(*const c_char, *const c_char) -> bool = core::mem::transmute(pre);
        let dir = CString::new(app_data_dir.unwrap_or(".")).unwrap_or_default();
        if !pre(dir.as_ptr(), core::ptr::null()) {
            failure(env, "PreInitializeNativeBridge failed");
        }
    }
}

/// The plan for this request from the plan channel, checked against the request's uid and nice name.
fn next_plan(env: Env, uid: i32, nice_name: Option<&str>) -> atl_specialize::Plan {
    let fd = PLAN_SOCKET.load(Ordering::Relaxed);
    if fd < 0 {
        failure(env, "no plan channel (nativeInitNativeState found none)");
    }
    // SAFETY: the channel's descriptor stays open for the zygote's life
    let socket = unsafe { BorrowedFd::borrow_raw(fd) };
    let request = match atl_specialize::recv(socket) {
        Ok(r) => r,
        Err(e) => failure(env, &format!("plan channel: {e}")),
    };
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
    request.plan
}

/// Zygote.cpp `nativeForkAndSpecialize` = `ForkCommon` + `SpecializeCommon`, specialization by atl-specialize.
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

    // ForkCommon
    set_priority(PROCESS_PRIORITY_MAX);
    set_signal_handlers();
    mask(libc::SIG_BLOCK, libc::SIGCHLD);
    // SAFETY: the zygote is single-threaded here (ZygoteHooks.preFork stopped the daemons; ART checks it); the child runs only this function's code until Java resumes
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        set_priority(PROCESS_PRIORITY_MAX);
        detach(env, &close);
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
        return pid;
    }

    // SpecializeCommon
    if let Err(e) = atl_specialize::specialize(&plan) {
        failure(env, &e.to_string());
    }
    pre_initialize_native_bridge(env, data_dir.as_deref());
    if let Some(n) = &nice {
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
    set_priority(PROCESS_PRIORITY_DEFAULT);
    // SAFETY: this thread's env
    if unsafe { jni_call!(env, ExceptionCheck) } != 0 {
        failure(env, "Error calling post fork hooks.");
    }
    0
}

extern "C" fn native_init_native_state(env: Env, _class: JObject, is_primary: u8) {
    let usap = if is_primary != 0 {
        "usap_pool_primary"
    } else {
        "usap_pool_secondary"
    };
    USAP_POOL_SOCKET.store(control_socket(usap).unwrap_or(-1), Ordering::Relaxed);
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

#[allow(clippy::too_many_arguments)]
extern "C" fn native_specialize_app_process(
    env: Env,
    _: JObject,
    _: i32,
    _: i32,
    _: JObject,
    _: i32,
    _: JObject,
    _: i32,
    _: JObject,
    _: JObject,
    _: u8,
    _: JObject,
    _: JObject,
    _: u8,
    _: JObject,
    _: JObject,
    _: u8,
    _: u8,
    _: u8,
) {
    failure(
        env,
        "specialization without fork is the USAP pool's and child zygotes'; neither is in ATL",
    )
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

/// AOSP parses system_server's unsolicited SIGCHLD messages; ATL's zygote has no such socket: -1 = not a message (AOSP's answer to bad input).
extern "C" fn native_parse_sig_chld(_: Env, _: JObject, _: JObject, _: i32, _: JObject) -> i32 {
    -1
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
/// ZygoteCommandBuffer.cpp `buffersAllocd`: one live buffer per process.
static BUFFER_LIVE: AtomicBool = AtomicBool::new(false);

/// ZygoteCommandBuffer.cpp `NativeCommandBuffer`: the command's lines as read from the session socket.
struct CommandBuffer {
    fd: RawFd,
    buf: Vec<u8>,
    end: usize,
    next: usize,
    lines_left: i64,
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
    while b.lines_left > 0 {
        b.read_line(env);
    }
    b.next = 0;
}

extern "C" fn cb_get_count(env: Env, _: JObject, handle: i64) -> i32 {
    buffer(handle).count(env)
}

extern "C" fn cb_fork_repeatedly(
    env: Env,
    _: JObject,
    _: i64,
    _: i32,
    _: i32,
    _: i32,
    _: JObject,
) -> u8 {
    failure(
        env,
        "forkRepeatedly serves a SYSTEM_UID peer; atld never is one",
    )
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
