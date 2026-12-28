// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host sides of the guest libc's pthread stubs (NBS `stubs_x86_64.cpp`): guest threads are glibc threads, as NBS makes them host threads.
//! Pass-through to glibc where the ABI is the same (build.rs `HOST_SYMBOLS`, the `Host::Glibc` rows of the binding table): `pthread_key_t` (int), `pthread_getspecific` and `pthread_setspecific` rest on it -- its size gated below. A guest `pthread_attr_t` is bionic's record on every guest: bionic's own `pthread_attr_*` stay in the guest (NBS patches 0012, 0016), read and written here by the generated view ([`AttrView`]).
//! A `pthread_t` is the guest's own handle, the thread's bionic record (thread.rs `THREADS`): every row taking one maps it to glibc's (`pthread_join`, `pthread_detach`, `pthread_gettid_np`, `pthread_getattr_np`, [`BY_HANDLE`]); `pthread_self` and `pthread_equal` are guest bionic and agree with `pthread_create`'s answer.
//! Own host sides (`Shim` rows) where the guest hands host code a guest function: `pthread_create` (start routine on the new thread's guest thread pointer, after attach on a guest stack of the attr's size) and `pthread_key_create` (destructor run by thread.rs `detach`); and `pthread_getattr_np`, whose answer is the guest stack (thread.rs `stack_of`), not glibc's view of the host thread. And `pthread_exit`, which runs bionic's exit steps and ends the start routine's guest call (`Engine::end_call`); `__cxa_thread_atexit_impl` (the thread's guest exit list).

use std::cell::Cell;
use std::ffi::c_void;

use super::record::HostThread;
#[cfg(atl_nb_identity)]
use super::thread::layout::identity;
use super::thread::layout::{qemu, qemu_arm};
use super::{StackReq, call_guest, thread};

// the pass-through set's types
const _: () = {
    assert!(size_of::<libc::pthread_t>() == size_of::<std::ffi::c_long>());
    assert!(size_of::<libc::pthread_key_t>() == size_of::<std::ffi::c_int>());
};
struct Start {
    routine: usize,
    arg: usize,
    stack: StackReq,
    /// thread.rs `prepare`'s record: the guest's handle of the new thread
    record: usize,
}

/// Bionic's `pthread_attr_t` in one guest's view (pthread_types.h): `uint32_t flags; void* stack_base; size_t stack_size; size_t guard_size; int32_t sched_policy; int32_t sched_priority;`, and the values pthread_internal.h gives a fresh one.
struct AttrView {
    flags: usize,
    stack_base: usize,
    stack_size: usize,
    guard_size: usize,
    sched_policy: usize,
    sched_priority: usize,
    /// `PTHREAD_STACK_SIZE_DEFAULT`
    default_stack: usize,
}

/// The process guest's [`AttrView`].
fn attr_view() -> AttrView {
    macro_rules! of {
        ($m:ident) => {{
            use $m::pthread_attr_t as a;
            AttrView {
                flags: a::flags,
                stack_base: a::stack_base,
                stack_size: a::stack_size,
                guard_size: a::guard_size,
                sched_policy: a::sched_policy,
                sched_priority: a::sched_priority,
                default_stack: $m::PTHREAD_STACK_SIZE_DEFAULT as usize,
            }
        }};
    }
    match super::active() {
        #[cfg(atl_nb_identity)]
        super::Active::Identity => of!(identity),
        super::Active::Qemu(super::qemu::Arch::Aarch64) => of!(qemu),
        super::Active::Qemu(super::qemu::Arch::Arm) => of!(qemu_arm),
    }
}

// pthread_internal.h's flag bits, one value in every view
const DETACHED: u32 = qemu::PTHREAD_ATTR_FLAG_DETACHED as u32;
const INHERIT: u32 = qemu::PTHREAD_ATTR_FLAG_INHERIT as u32;
const EXPLICIT: u32 = qemu::PTHREAD_ATTR_FLAG_EXPLICIT as u32;

/// What a guest `pthread_create` attr asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AttrReq {
    stack: StackReq,
    joinable: bool,
    /// the policy and priority to set on the new thread; None: inherited from its creator
    sched: Option<(i32, i32)>,
}

/// Reads the guest attr `attr`; null = bionic's defaults. A caller-supplied stack (`pthread_attr_setstack`) is sized like any other: guest code runs on the engine's stack, never on the caller's memory.
/// The scheduling follows bionic's `__init_thread`: EXPLICIT sets the attr's, INHERIT the creator's, neither (the default) the attr's when it is not SCHED_NORMAL.
///
/// # Safety
/// `attr` is null or the guest's initialised `pthread_attr_t`.
unsafe fn attr_req(attr: *const u8) -> AttrReq {
    let view = attr_view();
    if attr.is_null() {
        return AttrReq {
            stack: StackReq {
                size: view.default_stack,
                guard: 0,
            },
            joinable: true,
            sched: None,
        };
    }
    // SAFETY: caller contract; the offsets are the guest view's.
    let (flags, size, guard, policy, priority) = unsafe {
        (
            attr.add(view.flags).cast::<u32>().read_unaligned(),
            thread::read_word(attr.add(view.stack_size)),
            thread::read_word(attr.add(view.guard_size)),
            attr.add(view.sched_policy).cast::<i32>().read_unaligned(),
            attr.add(view.sched_priority).cast::<i32>().read_unaligned(),
        )
    };
    let set = flags & EXPLICIT != 0 || (flags & INHERIT == 0 && policy != libc::SCHED_OTHER);
    // deliberate break (`--features break-qt_attr_size`): the attr's size never reaches attach (qemu-thread gate `g`)
    let size = if cfg!(atl_nb_qt_attr_size) { 0 } else { size };
    AttrReq {
        stack: StackReq { size, guard },
        joinable: flags & DETACHED == 0,
        sched: set.then_some((policy, priority)),
    }
}

/// Creates the glibc thread of a guest `pthread_create`: `run(start)` with `req`'s join state and scheduling. Its own stack is glibc's default; the guest stack is attach's business.
fn create_host(req: AttrReq, start: *mut Start) -> Result<libc::pthread_t, i32> {
    let ok = |rc: i32| if rc == 0 { Ok(()) } else { Err(rc) };
    let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
    let at = attr.as_mut_ptr();
    let mut glibc: libc::pthread_t = 0;
    // SAFETY: a local attr, initialised first and destroyed last; `start` is the caller's until `run` takes it.
    unsafe {
        ok(libc::pthread_attr_init(at))?;
        let made = (|| {
            if !req.joinable {
                ok(libc::pthread_attr_setdetachstate(
                    at,
                    libc::PTHREAD_CREATE_DETACHED,
                ))?;
            }
            if let Some((policy, sched_priority)) = req.sched {
                ok(libc::pthread_attr_setinheritsched(
                    at,
                    libc::PTHREAD_EXPLICIT_SCHED,
                ))?;
                ok(libc::pthread_attr_setschedpolicy(at, policy))?;
                ok(libc::pthread_attr_setschedparam(
                    at,
                    &libc::sched_param { sched_priority },
                ))?;
            }
            ok(libc::pthread_create(&mut glibc, at, run, start.cast()))
        })();
        libc::pthread_attr_destroy(at);
        made.map(|()| glibc)
    }
}

unsafe extern "C" {
    /// glibc's (POSIX); the libc crate binds only the setter.
    fn pthread_attr_getdetachstate(attr: *const libc::pthread_attr_t, state: *mut i32) -> i32;
}
/// `int pthread_create(pthread_t*, const pthread_attr_t*, void* (*)(void*), void*)`: a glibc thread whose start routine is the guest's, run after the thread attaches on a guest stack sized by `attr` ([`attr_req`], [`create_host`]).
/// `*thread` is the new thread's bionic record (thread.rs `prepare`), the value its guest `pthread_self` answers, never glibc's handle: every `pthread_t` row maps it back (thread.rs `glibc_of`). Returns once the thread has written its tid, as bionic's `CLONE_PARENT_SETTID` has it at return.
pub(super) extern "C" fn pthread_create(
    thread: *mut libc::pthread_t,
    attr: *const u8,
    routine: usize,
    arg: usize,
) -> i32 {
    // SAFETY: pthread_create's contract: null or an initialised attr.
    let req = unsafe { attr_req(attr) };
    let record = thread::prepare(req.joinable);
    let start = Box::into_raw(Box::new(Start {
        routine,
        arg,
        stack: req.stack,
        record,
    }));
    let glibc = match create_host(req, start) {
        Ok(glibc) => glibc,
        Err(rc) => {
            // SAFETY: not handed to a thread.
            drop(unsafe { Box::from_raw(start) });
            thread::started(record, 0);
            return rc;
        }
    };
    thread::started(record, glibc);
    while thread::tid_of(record).is_some_and(|t| t == 0) {
        std::thread::yield_now();
    }
    // deliberate break (`--features break-qt_handle_glibc`): the guest gets glibc's handle, as before tr-first blocker 4 (qemu-thread gate `q`)
    let handle = if cfg!(atl_nb_qt_handle_glibc) {
        glibc
    } else {
        record as libc::pthread_t
    };
    // SAFETY: the guest's out-parameter, `pthread_t` = long, one guest word (a record address, below 4 GiB on an arm guest: `Active::reserve`).
    unsafe { thread::write_word(thread.cast(), handle as usize) };
    0
}

extern "C" fn run(start: *mut c_void) -> *mut c_void {
    // SAFETY: the box `pthread_create` made for this thread.
    let Start {
        routine,
        arg,
        stack,
        record,
    } = *unsafe { Box::from_raw(start.cast::<Start>()) };
    thread::adopt_record(record);
    let ht = thread::attach_with(stack);
    ROUTINE.with(|r| r.set(true));
    // deliberate break (`--features break-qt_routine_arg`): the routine gets the wrong argument (qemu-thread gate)
    let arg = if cfg!(atl_nb_qt_routine_arg) {
        arg + 1
    } else {
        arg
    };
    // SAFETY: the guest's `void* (*)(void*)`, this thread's record.
    let value = unsafe { call_guest(&mut *ht, routine, arg, 0, 0, 0) };
    // bionic's start routine return is `pthread_exit(routine(arg))` (pthread_create.cpp `__pthread_start`); a guest pthread_exit already did this inside its call and left nothing
    // SAFETY: this thread's record.
    unsafe { exit_work(&mut *ht) };
    value as *mut c_void
}

/// bionic pthread_exit.cpp's first two steps on the calling thread, on the guest stack as it stands: the thread-exit list (`__cxa_thread_finalize`, [`finalize_thread_dtors`]), then the cleanup handlers (thread.rs `run_cleanup`). Key destructors follow at the host thread's exit (thread.rs `detach`), then the guest stack goes.
/// # Safety
/// `ht` is this thread's record, its engine CPU attached.
unsafe fn exit_work(ht: &mut HostThread) {
    // SAFETY: caller contract.
    unsafe {
        finalize_thread_dtors(ht);
        thread::run_cleanup(ht);
    }
}

thread_local! {
    /// This thread runs a guest `pthread_create` start routine ([`run`]): the one place a guest `pthread_exit` can end.
    static ROUTINE: Cell<bool> = const { Cell::new(false) };
}

/// `void pthread_exit(void*)`: ends the start routine's guest call at once with `value` as its result (`Engine::end_call`), so [`run`] returns it to glibc, whose join reports it; the host thread then exits as after a plain return.
/// bionic's order (pthread_exit.cpp): `__cxa_thread_finalize`, cleanup handlers, `pthread_key_clean_all`, then the stack goes. Here the first two run in [`exit_work`] before the call ends, nested in the guest's pthread_exit so the frames holding the handlers are live (after the call ends the next guest call starts at the stack top and overwrites them); key destructors and the stack follow at the host thread's exit (thread.rs `detach`).
/// Only from the routine's own guest call on a [`run`] thread (the engine refuses a nested one: it would skip host frames between the calls); a host thread that merely attached has no routine to end. Both abort, named.
pub(super) extern "C" fn pthread_exit(value: usize) {
    if !ROUTINE.with(Cell::get) {
        super::unsupported("guest pthread_exit outside a guest thread's start routine");
    }
    // deliberate break (`--features break-qt_exit_resume`): the call is not ended, so the guest resumes after its noreturn pthread_exit (qemu-thread gate `x`)
    if cfg!(atl_nb_qt_exit_resume) {
        return;
    }
    let ht = thread::attach_current();
    // SAFETY: this thread's record (a run thread attached before its routine), called from the guest's pthread_exit crossing; nothing here needs a drop.
    let ended = unsafe {
        exit_work(&mut *ht);
        super::active().end_call(&mut *ht, value)
    };
    if let Err(e) = ended {
        super::unsupported(&format!("guest pthread_exit: {e}"));
    }
}

/// A guest thread-exit destructor and its object.
struct ThreadDtor {
    dtor: usize,
    obj: usize,
}

thread_local! {
    /// The calling thread's guest thread-exit list (bionic's `__cxa_thread_finalize` list), in registration order. Const-initialised; its Rust destructor is registered with glibc before this thread's [`run_thread_dtors`] entry, so it runs after it (glibc runs the list in reverse).
    static THREAD_DTORS: std::cell::RefCell<Vec<ThreadDtor>> = const { std::cell::RefCell::new(Vec::new()) };
    /// [`run_thread_dtors`] is on glibc's thread-exit list for this thread.
    static DTORS_HOOKED: Cell<bool> = const { Cell::new(false) };
}

/// bionic `__cxa_thread_finalize`: runs the calling thread's guest thread-exit entries in reverse registration until none is left (an entry a destructor adds runs too).
/// # Safety
/// `ht` is this thread's record, its engine CPU attached.
unsafe fn finalize_thread_dtors(ht: &mut HostThread) {
    while let Some(ThreadDtor { dtor, obj }) = THREAD_DTORS
        .try_with(|v| v.borrow_mut().pop())
        .ok()
        .flatten()
    {
        // SAFETY: the guest's `void (*)(void*)` and its argument, on this thread's record.
        unsafe { call_guest(ht, dtor, obj, 0, 0, 0) };
    }
}

unsafe extern "C" {
    /// glibc (GLIBC_2.18): appends to the calling thread's thread-exit list, which glibc runs in reverse at thread exit and at `exit` (`__call_tls_dtors`), before key destructors and `atexit` handlers; `dso` (an address inside a loaded object) keeps that object loaded while entries are pending.
    fn __cxa_thread_atexit_impl(
        dtor: unsafe extern "C" fn(*mut c_void),
        obj: *mut c_void,
        dso: *mut c_void,
    ) -> i32;
}

/// An address inside this library: the `dso` of the glibc entry, so glibc pins this library (which holds [`run_thread_dtors`]) while it is pending.
static DSO_ANCHOR: u8 = 0;

/// `int native_bridge___cxa_thread_atexit_impl(void (*)(void*), void*, void*)` (NBS guest libc `__cxa_thread_atexit_impl.cpp` hands its `WrappedFn` here; the guest wrapper pins the guest DSO itself): appends to this thread's guest list ([`THREAD_DTORS`]), which bionic's pthread_exit runs first ([`exit_work`]); on the thread's first entry, [`run_thread_dtors`] goes on the host's thread-exit list (`__cxa_thread_atexit_impl`, under this library's DSO handle) for the threads that end without exit_work: host threads that attached, and the main thread, whose entries run in the host `exit` after the guest's `__cxa_finalize` (the deviation NBS exit.c documents).
/// A registration after this thread's list was destroyed (a guest key destructor, run by thread.rs `detach` after glibc's thread-exit list): never run and answered 0, as bionic leaks an entry added after its `__cxa_thread_finalize` (pthread_exit.cpp runs it before the key destructors); counted.
pub(super) extern "C" fn cxa_thread_atexit_impl(dtor: usize, obj: usize, _dso: usize) -> i32 {
    // first: the list's own Rust destructor registers here, before the glibc entry below, so glibc (reverse order) runs that entry while the list still lives
    if THREAD_DTORS
        .try_with(|v| v.borrow_mut().push(ThreadDtor { dtor, obj }))
        .is_err()
    {
        atl_diag::answered("native-bridge", "thread-exit-after-finalize");
        return 0;
    }
    if !DTORS_HOOKED.with(Cell::get) {
        // SAFETY: `run_thread_dtors` ignores its argument; DSO_ANCHOR lies in this library.
        let rc = unsafe {
            __cxa_thread_atexit_impl(
                run_thread_dtors,
                std::ptr::null_mut(),
                (&raw const DSO_ANCHOR).cast_mut().cast(),
            )
        };
        if rc != 0 {
            THREAD_DTORS.with(|v| v.borrow_mut().pop());
            return rc;
        }
        DTORS_HOOKED.with(|h| h.set(true));
    }
    0
}

/// glibc's thread-exit call, on the exiting thread before its key destructors: the guest list still pending ([`finalize_thread_dtors`]), on this thread's guest thread pointer, still attached (`detach` is a key destructor).
unsafe extern "C" fn run_thread_dtors(_: *mut c_void) {
    // SAFETY: this thread's record.
    unsafe { finalize_thread_dtors(&mut *thread::attach_current()) };
}

/// `int pthread_key_create(pthread_key_t*, void (*)(void*))`: glibc's key without a destructor; the guest's is stored here and runs at thread exit (thread.rs `detach`). The store is the same under QEMU; the destructor crosses on the exiting thread (thread.rs `detach`).
pub(super) extern "C" fn pthread_key_create(key: *mut libc::pthread_key_t, dtor: usize) -> i32 {
    // SAFETY: `key` is the guest's, same ABI (gated above).
    let rc = unsafe { libc::pthread_key_create(key, None) };
    if rc == 0 {
        // SAFETY: written by glibc just now.
        thread::set_guest_dtor(unsafe { *key }, dtor);
    }
    rc
}

/// Whether the guest thread `handle` is detached, from glibc's join state (a guest `pthread_create` with a detached attr and a guest `pthread_detach` both reach glibc's): bionic's pthread_getattr_np reports its own join state the same way. The calling thread asks glibc by `pthread_self` (a new thread can ask before its creator recorded glibc's handle, thread.rs `started`). False for another thread glibc has no handle for yet.
fn is_detached(handle: usize) -> bool {
    let g = if thread::is_current(handle) {
        // SAFETY: no preconditions.
        unsafe { libc::pthread_self() }
    } else {
        match thread::glibc_of(handle) {
            Some(g) => g,
            None => return false,
        }
    };
    let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `g` is a live glibc thread (the guest holds its handle); `attr` is ours, destroyed after its one read.
    unsafe {
        if libc::pthread_getattr_np(g, attr.as_mut_ptr()) != 0 {
            return false;
        }
        let mut state = libc::PTHREAD_CREATE_JOINABLE;
        pthread_attr_getdetachstate(attr.as_ptr(), &mut state);
        libc::pthread_attr_destroy(attr.as_mut_ptr());
        state == libc::PTHREAD_CREATE_DETACHED
    }
}

/// `int pthread_getattr_np(pthread_t, pthread_attr_t*)`: `attr` initialised and set to the stack the thread's guest code runs on (bionic's contract: sp inside `[base, base + size)`, guard size below), and to the thread's join state ([`is_detached`]), for either handle the guest holds (its `pthread_self` record or its `pthread_create` out-handle; thread.rs `stack_of`), SCHED_NORMAL (0) at priority 0. ESRCH for a handle of no attached thread.
pub(super) extern "C" fn pthread_getattr_np(thread: libc::pthread_t, attr: *mut u8) -> i32 {
    let Some(s) = thread::stack_of(thread as usize) else {
        return libc::ESRCH;
    };
    let flags = if is_detached(thread as usize) {
        DETACHED
    } else {
        0
    };
    let view = attr_view();
    // SAFETY: the guest's attr, its own bionic record: offsets from its generated view, `size_t` and pointers one guest word (guest stack addresses and sizes fit one: `Active::reserve`).
    unsafe {
        for (off, v) in [
            (view.flags, flags),
            (view.sched_policy, 0),
            (view.sched_priority, 0),
        ] {
            attr.add(off).cast::<u32>().write_unaligned(v);
        }
        for (off, v) in [
            (view.stack_base, s.base),
            (view.stack_size, s.len),
            (view.guard_size, s.guard),
        ] {
            thread::write_word(attr.add(off), v);
        }
    }
    0
}
/// `int pthread_join(pthread_t, void**)`: glibc's join of the handle's thread, then its record goes (thread.rs `joined`). ESRCH for a handle of no guest thread.
pub(super) extern "C" fn pthread_join(handle: usize, value: *mut *mut c_void) -> i32 {
    let Some(glibc) = thread::glibc_of(handle) else {
        return libc::ESRCH;
    };
    let mut result: *mut c_void = std::ptr::null_mut();
    // SAFETY: a guest thread's glibc handle; `result` a local.
    let rc = unsafe { libc::pthread_join(glibc, &mut result) };
    if rc == 0 {
        thread::joined(handle);
        if !value.is_null() {
            // SAFETY: the guest's `void**`, one guest word; the routine's result is a guest value of that width (`run`).
            unsafe { thread::write_word(value.cast(), result as usize) };
        }
    }
    rc
}

/// `int pthread_detach(pthread_t)`: glibc's detach, then the record goes at the thread's exit, or now if it exited (thread.rs `detached`).
pub(super) extern "C" fn pthread_detach(handle: usize) -> i32 {
    let Some(glibc) = thread::glibc_of(handle) else {
        return libc::ESRCH;
    };
    // SAFETY: a guest thread's glibc handle.
    let rc = unsafe { libc::pthread_detach(glibc) };
    if rc == 0 {
        thread::detached(handle);
    }
    rc
}

/// `pid_t pthread_gettid_np(pthread_t)` (bionic-only, glibc before 2.42 has none): the record's tid; -1 for a handle of no guest thread (bionic answers -1 for an exited one's 0 too, as here once the thread is gone).
pub(super) extern "C" fn pthread_gettid_np(handle: usize) -> i32 {
    thread::tid_of(handle).filter(|&t| t != 0).unwrap_or(-1)
}

/// `int __clone_for_fork(void)`: the clone step of the guest bionic's `fork()` (NBS makes it a stub; bionic's own runs the atfork handlers around it and, in the child, its fdsan / fdtrack reset). Host `fork()`, as a native Linux program's: the host libraries' atfork handlers run (QEMU's RCU prefork among them), the child is the calling thread alone. Its answer is bionic's: the child's pid in the parent, 0 in the child, -1 with errno set.
pub(super) extern "C" fn clone_for_fork() -> i32 {
    thread::fork()
}

/// The glibc rows whose first parameter is a `pthread_t` and that leave the thread's life alone: the handle mapped (thread.rs `glibc_of`), the rest passed as they are. Every such function takes at most three more int lanes (`pthread_sigqueue`'s `union sigval` is one, an INTEGER-class union in SysV and one register in AAPCS64) and answers an `int` errno.
pub(super) const BY_HANDLE: [&str; 8] = [
    "pthread_getcpuclockid",
    "pthread_getname_np",
    "pthread_getschedparam",
    "pthread_kill",
    "pthread_setname_np",
    "pthread_setschedparam",
    "pthread_setschedprio",
    "pthread_sigqueue",
];

/// Host side of `BY_HANDLE[I]`: glibc's function on the handle's glibc `pthread_t`; ESRCH for a handle of no guest thread.
extern "C" fn by_handle<const I: usize>(handle: usize, a: usize, b: usize, c: usize) -> i32 {
    type F = unsafe extern "C" fn(libc::pthread_t, usize, usize, usize) -> i32;
    let Some(glibc) = thread::glibc_of(handle) else {
        return libc::ESRCH;
    };
    let f = super::bindings::glibc_symbol(BY_HANDLE[I])
        .unwrap_or_else(|| super::unsupported(&format!("glibc lacks {}", BY_HANDLE[I])));
    // SAFETY: glibc's export of that name, whose prototype is a pthread_t then at most three int lanes (BY_HANDLE's doc); lanes it does not take are ignored.
    let f: F = unsafe { std::mem::transmute(f) };
    // SAFETY: as above; the lanes are the guest's arguments, same ABI as glibc's (bionic and glibc agree on these prototypes on LP64).
    unsafe { f(glibc, a, b, c) }
}

const BY_HANDLE_FNS: [extern "C" fn(usize, usize, usize, usize) -> i32; 8] = [
    by_handle::<0>,
    by_handle::<1>,
    by_handle::<2>,
    by_handle::<3>,
    by_handle::<4>,
    by_handle::<5>,
    by_handle::<6>,
    by_handle::<7>,
];

/// The host side of `BY_HANDLE` row `name`, else None.
pub(super) fn by_handle_fn(name: &str) -> Option<usize> {
    let i = BY_HANDLE.iter().position(|n| *n == name)?;
    Some(BY_HANDLE_FNS[i] as usize)
}

pub(super) extern "C" fn pthread_key_delete(key: libc::pthread_key_t) -> i32 {
    thread::set_guest_dtor(key, 0);
    // SAFETY: a key of this process.
    unsafe { libc::pthread_key_delete(key) }
}

#[cfg(test)]
mod tests {
    use super::qemu_arm::pthread_attr_t as a;

    /// Expected from bionic's `bits/pthread_types.h` ILP32 branch, field order `uint32_t flags; void* stack_base; size_t stack_size; size_t guard_size; int32_t sched_policy; int32_t sched_priority;` (no `__reserved`, LP64 only): six 4-byte AAPCS32 fields, no padding, 24 bytes.
    #[test]
    fn bionic_arm_pthread_attr_t_is_six_words() {
        assert_eq!(
            [
                a::flags,
                a::stack_base,
                a::stack_size,
                a::guard_size,
                a::sched_policy,
                a::sched_priority
            ],
            [0, 4, 8, 12, 16, 20]
        );
        assert_eq!((a::SIZE, a::ALIGN), (24, 4));
    }
}
