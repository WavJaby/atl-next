// SPDX-License-Identifier: AGPL-3.0-or-later
//! The guest's per-thread bionic record (plan 4.2 "bionic thread record"): a `pthread_internal_t` and the `bionic_tls` it points to, laid out as build.rs generated from bionic's `pthread_internal.h` / `bionic_tls.h` (atl-bridgegen, guest view).
//! NBS bionic never creates its main thread's record: `__libc_init_main_thread_early` takes `__native_bridge_get_host_pthread()`'s answer as both the TCB's thread record and (in `_late`) the `TLS_SLOT_BIONIC_TLS` value. berberis answers host `pthread_self()` because its host is bionic; ours is glibc, so the engine builds one per host thread.
//! Set here: `tid`, the cached pid (bit-field), `bionic_tls`. Everything else zero, as bionic's own `__allocate_thread` leaves a fresh mapping before `__init_thread` (pthread_create.cpp).
//! Attach: a host thread's first down call (or a guest `pthread_create`'s new thread) gets that record, its own guest static TLS, a `HostThread` and the engine's guest CPU (`Engine::attach`); detach at thread exit (a host key's destructor) runs the guest keys' destructors on guest FS, then frees the TLS and record and detaches the CPU.

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use super::{Active, HostThread, Stack, StackReq, active, call_guest};

/// Generated layouts, one per engine's guest bionic view (`SIZE`, `ALIGN`, one offset per field, `bits::<field>` = (shift, width) of a bit-field, the TLS slot macros): `identity` = the host arch, `qemu` = arm64. tls_defines.h slots differ per arch (x86_64 0..10, arm64 -3..7).
pub(super) mod layout {
    #[allow(clippy::all, dead_code, reason = "generated from bionic's headers")]
    pub mod identity {
        include!(concat!(env!("OUT_DIR"), "/bionic_thread_identity.rs"));
    }
    #[allow(clippy::all, dead_code, reason = "generated from bionic's headers")]
    pub mod qemu {
        include!(concat!(env!("OUT_DIR"), "/bionic_thread_qemu.rs"));
    }
    /// The arm guest's view (ILP32: 4-byte pointers and `size_t`; tls_defines.h `__arm__` slots).
    #[allow(clippy::all, dead_code, reason = "generated from bionic's headers")]
    pub mod qemu_arm {
        include!(concat!(env!("OUT_DIR"), "/bionic_thread_qemu_arm.rs"));
    }
}

/// The guest's pointer (and `size_t`) width in bytes.
fn word() -> usize {
    active().guest_pointer_bits() as usize / 8
}

/// A guest word (pointer or `size_t`) at `p`, zero-extended.
///
/// # Safety
/// `p` holds [`word`] readable bytes.
pub(super) unsafe fn read_word(p: *const u8) -> usize {
    // SAFETY: caller contract.
    unsafe {
        match word() {
            4 => p.cast::<u32>().read_unaligned() as usize,
            _ => p.cast::<u64>().read_unaligned() as usize,
        }
    }
}

/// Writes guest word `v` at `p`; a value wider than the guest word is truncated (only guest addresses are written, which fit by construction: `Active::reserve`).
///
/// # Safety
/// `p` holds [`word`] writable bytes.
pub(super) unsafe fn write_word(p: *mut u8, v: usize) {
    // SAFETY: caller contract.
    unsafe {
        match word() {
            4 => p.cast::<u32>().write_unaligned(v as u32),
            _ => p.cast::<u64>().write_unaligned(v as u64),
        }
    }
}

/// What this file reads of one guest's generated layout: the active engine's ([`abi`]).
#[derive(Clone, Copy)]
struct Abi {
    record_size: usize,
    tid: usize,
    /// `uint32_t cached_pid_ : 31; uint32_t vforked_ : 1;` (pthread_internal.h): both in one `uint32_t` storage unit.
    pid_unit: usize,
    /// (shift, width) of `cached_pid_`
    pid_bits: (u32, u32),
    /// the record's `bionic_tls` pointer field
    bionic_tls: usize,
    tls_size: usize,
    /// the record's `errno_value`: bionic `__errno()` answers its address
    errno: usize,
    /// the record's `cleanup_stack` and `__pthread_cleanup_t`'s prev / routine / arg (pthread.h)
    cleanup: [usize; 4],
    /// `NativeBridgeStaticTlsConfig`: size, tpoff, init_img, tls_slot_thread_id, tls_slot_bionic_tls
    cfg: [usize; 5],
}

macro_rules! abi {
    ($m:ident) => {{
        use layout::$m::{
            __pthread_cleanup_t as cl, NativeBridgeStaticTlsConfig as c, bionic_tls as t,
            pthread_internal_t as r,
        };
        const _: () = {
            assert!(r::vforked_ == r::cached_pid_);
            assert!(r::bits::cached_pid_.0 + r::bits::cached_pid_.1 <= u32::BITS);
            // `zeroed` hands out whole pages (4 KiB at least): enough for any generated alignment
            assert!(r::ALIGN <= 4096 && t::ALIGN <= 4096);
        };
        Abi {
            record_size: r::SIZE,
            tid: r::tid,
            pid_unit: r::cached_pid_,
            pid_bits: r::bits::cached_pid_,
            bionic_tls: r::bionic_tls,
            tls_size: t::SIZE,
            errno: r::errno_value,
            cleanup: [
                r::cleanup_stack,
                cl::__cleanup_prev,
                cl::__cleanup_routine,
                cl::__cleanup_arg,
            ],
            cfg: [
                c::size,
                c::tpoff,
                c::init_img,
                c::tls_slot_thread_id,
                c::tls_slot_bionic_tls,
            ],
        }
    }};
}

/// The active engine's guest layout.
fn abi() -> Abi {
    match active() {
        #[cfg(atl_nb_identity)]
        Active::Identity => abi!(identity),
        Active::Qemu(super::qemu::Arch::Arm) => abi!(qemu_arm),
        Active::Qemu(super::qemu::Arch::Aarch64) => abi!(qemu),
    }
}

thread_local! {
    static RECORD: Cell<usize> = const { Cell::new(0) };
    /// This thread's crossing record and guest thread pointer, once attached (const-initialised: no TLS destructor, readable inside pthread key destructors).
    static CURRENT: Cell<*mut HostThread> = const { Cell::new(std::ptr::null_mut()) };
}

/// Threads attached (the guest's starting thread included) / detached since process start; `detach` logs both.
pub static ATTACHED: AtomicU32 = AtomicU32::new(0);
pub static DETACHED: AtomicU32 = AtomicU32::new(0);

/// The host key whose destructor detaches a thread at its exit (value = its `HostThread`); created on first attach.
static DETACH_KEY: OnceLock<libc::pthread_key_t> = OnceLock::new();

/// Guest keys with a guest destructor (pthread_key_create's host side): glibc gets the key without one, `detach` runs it on the guest thread pointer.
static GUEST_DTORS: Mutex<Vec<(libc::pthread_key_t, usize)>> = Mutex::new(Vec::new());

/// bionic/glibc `PTHREAD_DESTRUCTOR_ITERATIONS`: rounds over the guest keys at thread exit.
const DTOR_ROUNDS: usize = 4;

/// Records guest key `key`'s destructor (`dtor` = guest code, 0 = none).
pub fn set_guest_dtor(key: libc::pthread_key_t, dtor: usize) {
    if let Ok(mut v) = GUEST_DTORS.lock() {
        v.retain(|&(k, _)| k != key);
        if dtor != 0 {
            v.push((key, dtor));
        }
    }
}

/// One guest thread, by its one guest handle: the bionic record, which guest `pthread_self` reads from the TCB and guest `pthread_create` hands out (intercepts.rs), so `pthread_equal` (guest bionic) holds between the two.
/// Every `pthread_t` row maps the handle to glibc's here ([`glibc_of`]); a guest thread a guest `pthread_create` made and a host thread that attached later (its first down call) are entered alike, the former before glibc starts it ([`prepare`]), the latter at attach.
struct Thread {
    record: usize,
    /// glibc's `pthread_t`; 0 between [`prepare`] and glibc's answer
    glibc: usize,
    stack: Option<Stack>,
    /// Made by a guest `pthread_create`, joinable: its record outlives the thread until join or detach, as bionic's does.
    joinable: bool,
    /// The thread ran its exit (`detach`) while still joinable.
    exited: bool,
}

/// Every guest thread ([`Thread`]).
static THREADS: Mutex<Vec<Thread>> = Mutex::new(Vec::new());

/// The record a guest `pthread_t` lane names: its low guest word. bionic's `pthread_t` is `long`, so a 32-bit guest's handle reaches the host sign-extended (lane class `widen:s`) once its record lies at or above 2 GiB; the record address is the zero-extended word.
fn record_of(handle: usize) -> usize {
    match word() {
        4 => handle as u32 as usize,
        _ => handle,
    }
}

fn with_thread<R>(handle: usize, f: impl FnOnce(&mut Thread) -> R) -> Option<R> {
    let record = record_of(handle);
    let mut v = THREADS.lock().ok()?;
    v.iter_mut().find(|t| t.record == record).map(f)
}

/// The guest stack of the thread `handle` names; None for a handle of no attached thread.
pub fn stack_of(handle: usize) -> Option<Stack> {
    with_thread(handle, |t| t.stack).flatten()
}

/// Whether `handle` names the calling thread (its record; [`record_of`] for a 32-bit guest's sign-extended handle).
pub fn is_current(handle: usize) -> bool {
    record_of(handle) == current()
}

/// glibc's `pthread_t` of the guest thread `handle`; None for a handle of no guest thread (the row answers ESRCH, as bionic does for an unknown handle).
pub fn glibc_of(handle: usize) -> Option<libc::pthread_t> {
    with_thread(handle, |t| t.glibc as libc::pthread_t).filter(|&g| g != 0)
}

/// The kernel tid of the guest thread `handle` (its record's `tid`, written by the thread itself at start, [`adopt_record`]); None for an unknown handle.
pub fn tid_of(handle: usize) -> Option<i32> {
    with_thread(handle, |_| ())?;
    let handle = record_of(handle);
    let a = abi();
    // SAFETY: a live record of the generated layout (entries are removed before their record is freed); `tid` is `pid_t`, written once by its thread.
    Some(unsafe { std::ptr::read_volatile((handle as *const u8).add(a.tid).cast::<i32>()) })
}

/// A guest `pthread_create`'s record, entered before glibc starts the thread so that its handle is valid from `pthread_create`'s return: the new thread adopts it ([`adopt_record`]). `joinable` from the attr.
pub fn prepare(joinable: bool) -> usize {
    let record = build();
    // the creator's tid until the thread writes its own ([`adopt_record`]); 0 = not started
    // SAFETY: `tid` is the fresh record's `pid_t` field.
    unsafe { std::ptr::write_volatile((record as *mut u8).add(abi().tid).cast::<i32>(), 0) };
    if let Ok(mut v) = THREADS.lock() {
        v.push(Thread {
            record,
            glibc: 0,
            stack: None,
            joinable,
            exited: false,
        });
    }
    record
}

/// glibc's answer for [`prepare`]'s record (`thread` 0: glibc refused, the entry and record go).
pub fn started(record: usize, thread: libc::pthread_t) {
    if thread == 0 {
        forget(record);
        // SAFETY: the record [`prepare`] made; no thread adopted it.
        unsafe { free_record(record) };
        return;
    }
    with_thread(record, |t| t.glibc = thread as usize);
}

/// On the new thread, first: [`prepare`]'s record becomes this thread's, with its tid. Waits for nothing; the creator's [`tid_of`] reads the tid once the thread has run this.
pub fn adopt_record(record: usize) {
    // SAFETY: no arguments.
    let tid = unsafe { libc::gettid() };
    // SAFETY: [`prepare`]'s record, not yet adopted; `tid` is its `pid_t` field.
    unsafe { std::ptr::write_volatile((record as *mut u8).add(abi().tid).cast::<i32>(), tid) };
    RECORD.with(|r| r.set(record));
}

/// A lock that a panic elsewhere poisoned is still a lock: its guard is what [`fork`] holds across the fork.
fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// bionic `__clone_for_fork` (fork.cpp) on a glibc host: `fork()` from the calling thread, which alone survives in the child. Parent: the child's pid, or -1 with the guest's errno set. Child: 0, its record carries its own tid and cached pid (bionic's `clone(CLONE_CHILD_SETTID, &self->tid)` and `set_cached_pid(gettid())`), and every other thread's entry is gone (their records stay as bionic's own thread list leaves them, but no handle maps to a glibc thread that no longer exists).
/// This file's locks are held across the fork, so the child never inherits one that another thread held; the engine's bracket (`Active::around_fork`) gives the child one guest CPU and free engine locks. Bridge state outside this file (JNI handle tables, the symbol-handle cache) is not held: the child is expected to `exec` or `_exit` before it crosses to any of it.
pub fn fork() -> i32 {
    let record = current();
    let mut threads = locked(&THREADS);
    let _dtors = locked(&GUEST_DTORS);
    let _tls = locked(&STATIC_TLS);
    // errno read before `fork_end` can overwrite it
    let mut errno = 0;
    // the engine's bracket last: a CPU `fork_start` waits for may be waiting on one of the locks above
    let pid = active().around_fork(|| {
        // SAFETY: plain fork of a multi-threaded process; the child continues in guest code that, as after any fork, only runs until `exec` / `_exit`.
        let pid = unsafe { libc::fork() };
        if pid == -1 {
            errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        }
        pid
    });
    match pid {
        // deliberate break (`--features break-fork_keep_ids`): the child keeps the parent's tid and cached pid (g2 `forkIds`)
        0 if cfg!(atl_nb_fork_keep_ids) => {}
        0 => {
            threads.retain(|t| t.record == record);
            // SAFETY: plain syscall without arguments.
            let tid = unsafe { libc::gettid() };
            let a = abi();
            let (shift, width) = a.pid_bits;
            let mask = ((1u32 << width) - 1) << shift;
            // SAFETY: this thread's live record of the generated layout (`build`): `tid` is `pid_t`, the pid unit a `uint32_t` whose other bit (`vforked_`) stays.
            unsafe {
                let rec = record as *mut u8;
                rec.add(a.tid).cast::<i32>().write_volatile(tid);
                let unit = rec.add(a.pid_unit).cast::<u32>();
                unit.write_volatile(
                    (unit.read_volatile() & !mask) | (((tid as u32) << shift) & mask),
                );
            }
        }
        -1 => set_guest_errno(errno),
        _ => {}
    }
    pid
}

/// Join's end (intercepts.rs `pthread_join` after glibc's): the thread has exited, its record goes.
pub fn joined(handle: usize) {
    let handle = record_of(handle);
    if forget(handle) {
        // SAFETY: the entry is gone and its thread has exited (glibc joined it), so nothing reads the record.
        unsafe { free_record(handle) };
    }
}

/// Detach (intercepts.rs `pthread_detach` after glibc's): an exited thread's record goes now, a running one's at its exit.
pub fn detached(handle: usize) {
    let gone = with_thread(handle, |t| {
        t.joinable = false;
        t.exited
    });
    if gone == Some(true) {
        joined(handle);
    }
}

/// Removes `handle`'s entry; whether it was there.
fn forget(handle: usize) -> bool {
    THREADS.lock().is_ok_and(|mut v| {
        let n = v.len();
        v.retain(|t| t.record != handle);
        v.len() != n
    })
}

/// Makes `ht` the calling thread's record (the thread that started the guest: its TCB came from `Guest::start`, its CPU from `Engine::start`).
pub fn adopt(ht: *mut HostThread) {
    let stack = active()
        .attach(StackReq::default())
        .unwrap_or_else(|e| super::unsupported(&e));
    adopt_on(ht, stack);
}

fn adopt_on(ht: *mut HostThread, stack: Stack) {
    // SAFETY: `ht` is this thread's record, leaked until its detach; no other borrow is live.
    unsafe { (*ht).set_stack(stack) };
    let record = current();
    // SAFETY: no arguments.
    let glibc = unsafe { libc::pthread_self() } as usize;
    if let Ok(mut v) = THREADS.lock() {
        match v.iter_mut().find(|t| t.record == record) {
            // a guest pthread_create's thread: its creator may not have stored glibc's answer yet
            Some(t) => {
                t.glibc = glibc;
                t.stack = Some(stack);
            }
            None => v.push(Thread {
                record,
                glibc,
                stack: Some(stack),
                joinable: false,
                exited: false,
            }),
        }
    }
    CURRENT.with(|c| c.set(ht));
    ATTACHED.fetch_add(1, Ordering::Relaxed);
    register_detach(ht);
}

/// The calling thread's record, attaching it first on a default guest stack ([`attach_with`]).
pub fn attach_current() -> *mut HostThread {
    attach_with(StackReq::default())
}

/// The calling thread's record, attaching it first: the engine's guest CPU on a stack sized by `req` (`Engine::attach`; `req` unused if already attached), guest static TLS (`alloc_static_tls`, the TCB words) and a crossing record. Aborts if no guest runs (a down stub exists only for a loaded library, so a guest does).
pub fn attach_with(req: StackReq) -> *mut HostThread {
    let cur = CURRENT.with(Cell::get);
    if !cur.is_null() {
        return cur;
    }
    let stack = active()
        .attach(req)
        .unwrap_or_else(|e| super::unsupported(&e));
    let ht = static_tls()
        .ok_or_else(|| "attach: no guest static TLS (guest not started)".to_owned())
        .and_then(|t| alloc_static_tls(&t))
        .map(|tp| {
            let ht: *mut HostThread = HostThread::leak();
            // SAFETY: `tp` is a fresh guest TCB inside static TLS; `ht` is leaked until this thread's detach, after which no guest code runs on `tp`.
            unsafe {
                active().init_tcb(tp, ht);
                (*ht).set_guest_tp(tp);
            }
            ht
        })
        .unwrap_or_else(|e| super::unsupported(&e));
    adopt_on(ht, stack);
    ht
}

fn register_detach(ht: *mut HostThread) {
    let key = *DETACH_KEY.get_or_init(|| {
        let mut k: libc::pthread_key_t = 0;
        // SAFETY: `k` is written by glibc; `detach` follows the destructor signature.
        if unsafe { libc::pthread_key_create(&mut k, Some(detach)) } != 0 {
            super::unsupported("attach: pthread_key_create for the detach key failed");
        }
        k
    });
    // SAFETY: a key of this process; the value is only read back by `detach`.
    unsafe { libc::pthread_setspecific(key, ht.cast()) };
}

/// Thread exit (the detach key's destructor, host thread pointer): the guest keys' destructors on the guest thread pointer, then the thread's guest TLS, records and crossing record are freed.
extern "C" fn detach(value: *mut libc::c_void) {
    let ht = value.cast::<HostThread>();
    for _ in 0..DTOR_ROUNDS {
        let dtors = GUEST_DTORS.lock().map(|v| v.clone()).unwrap_or_default();
        let mut ran = false;
        for (key, dtor) in dtors {
            // SAFETY: keys from the guest's (intercepted) pthread_key_create, values its own.
            let v = unsafe { libc::pthread_getspecific(key) };
            if v.is_null() {
                continue;
            }
            ran = true;
            // deliberate break (`--features break-qt_skip_dtor`): the guest destructor never runs (qemu-thread gate)
            if cfg!(atl_nb_qt_skip_dtor) {
                continue;
            }
            // SAFETY: as above; `dtor` is the guest's `void (*)(void*)`, `ht` this thread's record, and this thread's engine CPU is still attached (`Engine::detach` comes last).
            unsafe {
                libc::pthread_setspecific(key, std::ptr::null());
                call_guest(&mut *ht, dtor, v as usize, 0, 0, 0);
            }
        }
        if !ran {
            break;
        }
    }
    // SAFETY: `ht` was leaked by attach for this thread, which runs no guest code after its destructors; its guest TLS block was `alloc_static_tls`'s.
    unsafe {
        let tp = (*ht).guest_tp();
        if let Some(t) = static_tls()
            && tp != 0
        {
            active().release(tp - t.tpoff, t.size);
        }
        drop(Box::from_raw(ht));
    }
    // a joinable guest thread keeps its record and entry for join / detach (its handle stays valid); any other thread's go now
    let record = RECORD.with(|r| r.replace(0));
    let keep = record != 0
        && with_thread(record, |t| {
            t.stack = None;
            t.exited = true;
            t.joinable
        }) == Some(true);
    if record != 0 && !keep {
        forget(record);
        // SAFETY: this thread's record, which runs no more guest code; its entry is gone.
        unsafe { free_record(record) };
    }
    CURRENT.with(|c| c.set(std::ptr::null_mut()));
    active().detach();
    let d = DETACHED.fetch_add(1, Ordering::Relaxed) + 1;
    // the process's log (atl-broker), which the thread gates parse: one write(2) per line -- eprintln! writes each format piece separately, and another thread's log write landed between them (torn line, gate red)
    let line = format!(
        "atl-native-bridge: thread detached (attached {}, detached {d})\n",
        ATTACHED.load(Ordering::Relaxed)
    );
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
}

/// bionic pthread_exit.cpp's cleanup step: pops and runs each handler left on the guest record's `cleanup_stack` (LIFO; guest bionic's own `__pthread_cleanup_push` / `_pop` link them, NBS patch 0013).
/// Called by intercepts.rs `exit_work` after the thread-exit list, while the guest frames holding the handlers are live (inside the guest's pthread_exit; after a return a well-formed routine left none, as on bionic); key destructors follow in [`detach`].
/// # Safety
/// `ht` is the calling thread's record, its engine CPU attached.
pub(super) unsafe fn run_cleanup(ht: &mut HostThread) {
    let record = RECORD.with(Cell::get);
    // deliberate break (`--features break-exit_skip_cleanup`): cleanup handlers never run (qemu-linker gate, qemu_main status 8)
    if record == 0 || cfg!(atl_nb_exit_skip_cleanup) {
        return;
    }
    let [stack, prev, routine, arg] = abi().cleanup;
    let top = (record + stack) as *mut u8;
    loop {
        // SAFETY: the live record of this thread; each `c` a guest `__pthread_cleanup_t` its frames still hold (see above).
        unsafe {
            let c = read_word(top);
            if c == 0 {
                break;
            }
            let c = c as *const u8;
            write_word(top, read_word(c.add(prev)));
            let f = read_word(c.add(routine));
            if f != 0 {
                call_guest(ht, f, read_word(c.add(arg)), 0, 0, 0);
            }
        }
    }
}

/// # Safety
/// `rec` came from [`build`] and nothing reads it after.
unsafe fn free_record(rec: usize) {
    let a = abi();
    // SAFETY: `rec` and its `bionic_tls` were allocated by `build` with these sizes (the engine is chosen once per process).
    let tls = unsafe { read_word((rec as *const u8).add(a.bionic_tls)) };
    active().release(tls, a.tls_size);
    active().release(rec, a.record_size);
}

/// The calling host thread's record, built on first use (a guest `pthread_create`'s thread adopted [`prepare`]'s first); freed at the thread's exit, or for a joinable guest thread at join / detach.
pub fn current() -> usize {
    RECORD.with(|r| {
        if r.get() == 0 {
            r.set(build());
        }
        r.get()
    })
}

/// Sets the calling thread's guest errno, as a bionic function does before it fails (`errno` is `*__errno()`, the thread record's `errno_value`; the record is the one guest `__get_thread()` reads, [`current`]).
pub fn set_guest_errno(value: i32) {
    let at = current() + abi().errno;
    // SAFETY: `at` is the int field of this thread's live record (window memory the guest also writes).
    unsafe { (at as *mut i32).write_unaligned(value) };
}

/// The guest's static-TLS description (`NativeBridgeStaticTlsConfig`), as the linker reported it.
#[derive(Clone, Copy, Debug)]
pub struct StaticTls {
    /// Bytes of one thread's static TLS, a multiple of its alignment (at most a page).
    pub size: usize,
    /// Thread pointer - start of the block.
    pub tpoff: usize,
    /// `size` bytes the block starts as (TLS segments' images, the TCB's DTV and stack guard).
    pub init_img: usize,
    pub slot_thread_id: i32,
    pub slot_bionic_tls: i32,
}

static STATIC_TLS: std::sync::Mutex<Option<StaticTls>> = std::sync::Mutex::new(None);

/// What the linker reported (`__native_bridge_config_static_tls`, NBS `__libc_init_main_thread_final`); None before.
pub fn static_tls() -> Option<StaticTls> {
    STATIC_TLS.lock().ok().and_then(|g| *g)
}

/// Records the linker's report. `config` points at a `NativeBridgeStaticTlsConfig` the guest keeps alive for the call; its `init_img` for the process.
///
/// # Safety
/// `config` must point at a complete `NativeBridgeStaticTlsConfig` of the generated layout.
pub unsafe fn configure(config: *const u8) {
    let [size, tpoff, init_img, slot_thread_id, slot_bionic_tls] = abi().cfg;
    // SAFETY: caller contract; offsets and field types per the generated layout (`size_t`, `size_t`, `const void*` = guest words, `int`, `int`).
    let t = unsafe {
        StaticTls {
            size: read_word(config.add(size)),
            tpoff: read_word(config.add(tpoff)),
            init_img: read_word(config.add(init_img)),
            slot_thread_id: config.add(slot_thread_id).cast::<i32>().read(),
            slot_bionic_tls: config.add(slot_bionic_tls).cast::<i32>().read(),
        }
    };
    if let Ok(mut g) = STATIC_TLS.lock() {
        *g = Some(t);
    }
}

/// The calling thread's guest static TLS, as bionic's `__allocate_thread` + `__init_tcb` make one (pthread_create.cpp): `init_img` copied, the thread-id slot = this thread's record, the bionic-TLS slot = its `bionic_tls`. Returns the thread pointer; the arch's own TCB words (x86 self pointer) are `Active::init_tcb`'s. Leaked: the thread's for its life.
/// Slots are guest words ([`word`]); the block comes from `Active::reserve`, so a 32-bit guest can address it.
pub fn alloc_static_tls(t: &StaticTls) -> Result<usize, String> {
    if t.tpoff > t.size || t.size == 0 {
        return Err(format!(
            "static TLS: tpoff {:#x} outside size {:#x}",
            t.tpoff, t.size
        ));
    }
    let w = word() as isize;
    for slot in [t.slot_thread_id, t.slot_bionic_tls] {
        let at = t.tpoff as isize + slot as isize * w;
        if at < 0 || at + w > t.size as isize {
            return Err(format!("static TLS: slot {slot} outside the block"));
        }
    }
    let block = zeroed(t.size) as *mut u8;
    let rec = current();
    // SAFETY: `init_img` holds `size` bytes (NBS `new char[layout.size()]`); `block` is `size` fresh bytes. Slots are guest words at `tp + i * word` inside the block (bionic's TCB lies inside static TLS, `offset_bionic_tcb`); `bionic_tls` is a pointer field of the record built by `build`.
    unsafe {
        std::ptr::copy_nonoverlapping(t.init_img as *const u8, block, t.size);
        let tp = block.add(t.tpoff);
        let tls = read_word((rec as *const u8).add(abi().bionic_tls));
        write_word(tp.offset(t.slot_thread_id as isize * w), rec);
        write_word(tp.offset(t.slot_bionic_tls as isize * w), tls);
        Ok(tp as usize)
    }
}

/// `size` fresh zeroed bytes the guest can address (`Active::reserve`, page aligned: above every generated alignment).
fn zeroed(size: usize) -> usize {
    active()
        .reserve(size, (libc::PROT_READ | libc::PROT_WRITE) as u32)
        .unwrap_or_else(|e| super::unsupported(&format!("bionic thread record: {e}")))
}

fn build() -> usize {
    let a = abi();
    let tls = zeroed(a.tls_size);
    let rec = zeroed(a.record_size) as *mut u8;
    // SAFETY: plain syscalls without arguments.
    let (tid, pid) = unsafe { (libc::gettid(), libc::getpid()) };
    let (shift, width) = a.pid_bits;
    let mask = (1u32 << width) - 1;
    let pid_bits = (pid as u32 & mask) << shift;
    // SAFETY: offsets inside `rec` (record_size bytes) per the generated layout; `tid` is `pid_t` (i32), the pid unit `uint32_t`, `bionic_tls` a pointer; each at its natural alignment there (clang's layout).
    unsafe {
        rec.add(a.tid).cast::<i32>().write(tid);
        rec.add(a.pid_unit).cast::<u32>().write(pid_bits);
        write_word(rec.add(a.bionic_tls), tls);
    }
    rec as usize
}
