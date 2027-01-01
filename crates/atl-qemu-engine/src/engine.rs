// SPDX-License-Identifier: AGPL-3.0-or-later
//! Library load, QEMU's `main`, and guest calls on the CPU state P1's hook hands over.

#[cfg(atl_qe_ret_stub_local)]
use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
#[cfg(not(feature = "engine-so"))]
use std::path::Path;
#[cfg(not(atl_qe_ret_stub_local))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use atl_engine_api::{AtlLanes, LANE_STACK};

use crate::layout::CPUArchState as Env;

/// What reached the host from the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trap {
    /// The bootstrap trap: the guest's x0. The answer becomes the guest's x0 (its exit status in the spike fixture).
    Boot(u64),
    /// A host call: the guest's x0..x7. The answer becomes the guest's x0.
    Call([u64; 8]),
    /// A binding thunk (`svc #(BIND | id)`, the pool of atl-bridgegen's `aarch64` emitter): the id and the guest's x0..x7. The answer becomes the guest's x0.
    Bind { id: u32, args: [u64; 8] },
    /// A value reported for a gate: the guest's x0. The answer is ignored.
    Report(u64),
}

/// The host side of every trap. Runs on the guest thread inside QEMU's `cpu_loop`; may call [`Guest::call`].
pub type OnTrap = fn(Guest, Trap) -> u64;

type MainFn = unsafe extern "C" fn(c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;
type CpuLoopFn = unsafe extern "C" fn(*mut c_void);
pub(crate) type InCodeGenBufferFn = unsafe extern "C" fn(*const c_void) -> bool;
pub(crate) type PageGetFlagsFn = unsafe extern "C" fn(u64) -> c_int;
pub(crate) type PageSetFlagsFn = unsafe extern "C" fn(u64, u64, c_int, c_int);
pub(crate) type MmapLockFn = unsafe extern "C" fn();
/// `bool cpu_restore_state(CPUState *cpu, uintptr_t host_pc)` (accel/tcg/translate-all.c): restores the CPU's guest pc from a host pc in translated code; false when it cannot.
pub(crate) type CpuRestoreStateFn = unsafe extern "C" fn(*mut u8, usize) -> bool;
/// `MMUAccessType adjust_signal_pc(uintptr_t *pc, bool is_write)` (accel/tcg/user-exec.c): QEMU's choice of the pc for a host fault. Its access-type result is not needed.
pub(crate) type AdjustSignalPcFn = unsafe extern "C" fn(*mut usize, bool) -> c_int;
/// `void atl_pinned_from_signal(CPUState *cpu, void *puc)` (linux-user/signal.c, our patch): env gets the guest registers translated code keeps in host registers.
pub(crate) type PinnedFromSignalFn = unsafe extern "C" fn(*mut u8, *mut c_void);
/// `bool tcg_split_refused(CPUState *cpu, sigset_t *old_set, uintptr_t host_pc)` (accel/tcg/user-exec.c, our patch): no return when it handled the refusal.
pub(crate) type SplitRefusedFn = unsafe extern "C" fn(*mut u8, *mut c_void, usize) -> bool;
#[cfg(feature = "engine-so")]
/// `void fork_start(void)` (linux-user/main.c): stops every guest CPU, takes QEMU's locks across a fork.
pub(crate) type ForkStartFn = unsafe extern "C" fn();
#[cfg(feature = "engine-so")]
/// `void fork_end(pid_t)` (linux-user/main.c): releases them; in the child (0) only the calling thread's CPU stays.
pub(crate) type ForkEndFn = unsafe extern "C" fn(libc::pid_t);
/// `int host_to_target_signal(int)` / `int target_to_host_signal(int)` (linux-user/signal.c): QEMU's signal number tables (the guest's rt signals sit above the host's glibc-reserved ones, SIGABRT has its own host number).
pub(crate) type SignalMapFn = unsafe extern "C" fn(c_int) -> c_int;
/// The running-trap word of the calling thread (include/user/cpu_loop.h, our patch): `uint32_t atl_trap_enter(void)`, `bool atl_trap_leave(uint32_t)`, `bool atl_trap_end(void)`.
pub(crate) type TrapEnterFn = unsafe extern "C" fn() -> u32;
pub(crate) type TrapLeaveFn = unsafe extern "C" fn(u32) -> bool;
pub(crate) type TrapEndFn = unsafe extern "C" fn() -> bool;

/// QEMU's user-mode page flags (include/exec/page-protection.h:12-16), the `set` argument of [`Guest::map_pages`].
pub mod page {
    pub const READ: i32 = 0x1;
    pub const WRITE: i32 = 0x2;
    pub const EXEC: i32 = 0x4;
    /// The page is mapped for the guest; a page without it is unmapped and a fetch from it faults.
    pub const VALID: i32 = 0x8;
}

/// The library's entry points and data, resolved once by [`run`].
pub(crate) struct Lib {
    cpu_loop: CpuLoopFn,
    pub(crate) in_code_gen_buffer: InCodeGenBufferFn,
    /// `tcg_splitwx_diff` (tcg.h): rw minus rx address of the code buffer; 0 without split w^x.
    pub(crate) splitwx_diff: &'static isize,
    /// `guest_base` (QEMU `main.c`, set by `-B`): host = guest + guest_base.
    pub(crate) guest_base: &'static usize,
    /// `guest_addr_max` (linux-user/main.c): the highest guest address (`h2g_valid`, include/user/guest-host.h).
    pub(crate) guest_addr_max: &'static usize,
    /// `fork_start` / `fork_end` (linux-user/main.c), QEMU's own fork bracket (do_fork).
    #[cfg(feature = "engine-so")]
    pub(crate) fork_start: ForkStartFn,
    #[cfg(feature = "engine-so")]
    pub(crate) fork_end: ForkEndFn,
    /// `page_get_flags` (accel/tcg/user-exec.c): the QEMU page flags of a guest address.
    pub(crate) page_get_flags: PageGetFlagsFn,
    /// `page_set_flags(start, last, set, clear)` (accel/tcg/user-exec.c): `last` inclusive, needs the mmap lock.
    pub(crate) page_set_flags: PageSetFlagsFn,
    /// `mmap_lock` / `mmap_unlock` (linux-user/mmap.c): the lock `page_set_flags` asserts.
    pub(crate) mmap_lock: MmapLockFn,
    pub(crate) mmap_unlock: MmapLockFn,
    /// `cpu_restore_state` (accel/tcg/translate-all.c): the guest pc of a host pc in translated code ([`crate::signal::fault_host_pc`]).
    #[cfg_attr(
        not(feature = "engine-so"),
        allow(
            dead_code,
            reason = "read by the C ABI's fault_pc only (lib.rs, engine-so)"
        )
    )]
    pub(crate) cpu_restore_state: CpuRestoreStateFn,
    /// `adjust_signal_pc` (accel/tcg/user-exec.c): QEMU's pc choice for a host fault, as its own handler makes it.
    #[cfg_attr(
        not(feature = "engine-so"),
        allow(
            dead_code,
            reason = "read by the C ABI's fault_pc only (lib.rs, engine-so)"
        )
    )]
    pub(crate) adjust_signal_pc: AdjustSignalPcFn,
    /// `tcg_split_refused` (accel/tcg/user-exec.c): translate the refused guest insn again with split accesses ([`crate::signal`]).
    pub(crate) split_refused: SplitRefusedFn,
    /// `atl_pinned_from_signal` (linux-user/signal.c): before a fault path that unwinds without QEMU's own handler ([`crate::signal`]).
    pub(crate) pinned_from_signal: PinnedFromSignalFn,
    /// `host_to_target_signal` (linux-user/signal.c): a signal number as the guest sees it (ptrace.rs: wait statuses carry these, QEMU translates them).
    pub(crate) host_to_target_signal: SignalMapFn,
    /// `target_to_host_signal` (linux-user/signal.c): the inverse, for a signal the guest hands the kernel (ptrace.rs).
    pub(crate) target_to_host_signal: SignalMapFn,
    /// What a host-attached CPU needs from linux-user (attach.rs).
    pub(crate) thread: crate::attach::Api,
    pub(crate) trap_enter: TrapEnterFn,
    pub(crate) trap_leave: TrapLeaveFn,
    /// Marks the innermost running trap of this thread ([`crate::trap::end_call`]); false when none runs.
    #[cfg_attr(
        not(feature = "engine-so"),
        allow(
            dead_code,
            reason = "read by the C ABI's end_call only (lib.rs, engine-so)"
        )
    )]
    pub(crate) trap_end: TrapEndFn,

    /// Handle of the QEMU library (the spike's, or this engine `.so`): `helper_retaddr` and `thread_cpu` are dlsym'd on it later.
    pub(crate) handle: usize,
    pub(crate) on_trap: OnTrap,
}

static LIB: OnceLock<Lib> = OnceLock::new();

pub(crate) fn lib() -> &'static Lib {
    LIB.get().expect("atl-qemu-engine: start() not called")
}

/// The guest's `svc #RET` stub, from its BOOT trap (x1): guest calls return there. One address for the process: the boot executable's code is mapped for every CPU.
#[cfg(not(atl_qe_ret_stub_local))]
static RET_STUB: AtomicU64 = AtomicU64::new(0);

#[cfg(not(atl_qe_ret_stub_local))]
fn ret_stub() -> u64 {
    RET_STUB.load(Ordering::Acquire)
}

#[cfg(not(atl_qe_ret_stub_local))]
fn set_ret_stub(addr: u64) {
    RET_STUB.store(addr, Ordering::Release);
}

// break `ret-stub-local` (gate m): the stub is known on the BOOT thread only
#[cfg(atl_qe_ret_stub_local)]
thread_local! {
    static RET_STUB: Cell<u64> = const { Cell::new(0) };
}

#[cfg(atl_qe_ret_stub_local)]
fn ret_stub() -> u64 {
    RET_STUB.with(Cell::get)
}

#[cfg(atl_qe_ret_stub_local)]
fn set_ret_stub(addr: u64) {
    RET_STUB.with(|s| s.set(addr));
}

/// QEMU's symbol `name` in the library behind `handle`: dlsym in the spike's library (rlib build), the linked address in the engine `.so` ([`linked`]). The TLS names are dlsym'd on `handle` in both builds.
#[cfg(not(feature = "engine-so"))]
pub(crate) fn sym(handle: usize, name: &CStr) -> Result<*mut c_void, String> {
    dlsym(handle, name)
}

#[cfg(feature = "engine-so")]
pub(crate) fn sym(handle: usize, name: &CStr) -> Result<*mut c_void, String> {
    if name == c"thread_cpu" || name == c"helper_retaddr" {
        return dlsym(handle, name);
    }
    linked(name.to_bytes())
        .ok_or_else(|| format!("{}: not linked into the engine", name.to_string_lossy()))
}

/// dlsym of `name` in `handle`, or the dlerror text.
fn dlsym(handle: usize, name: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: handle came from dlopen (or dladdr + RTLD_NOLOAD) and is never closed; name is NUL-terminated.
    let p = unsafe { libc::dlsym(handle as *mut c_void, name.as_ptr()) };
    if p.is_null() {
        Err(format!("{}: {}", name.to_string_lossy(), dlerror()))
    } else {
        Ok(p)
    }
}

/// QEMU's symbols as the engine `.so` links them. The version script keeps them local, so dlsym cannot find them; the link resolves them. The declared types are placeholders: only addresses are taken, and the users cast them to their C prototypes (`Lib`, attach.rs `Api`).
#[cfg(feature = "engine-so")]
mod linked_syms {
    unsafe extern "C" {
        pub(super) fn atl_qemu_user_main();
        pub(super) fn cpu_loop();
        pub(super) fn in_code_gen_buffer();
        pub(super) fn page_get_flags();
        pub(super) fn page_set_flags();
        pub(super) fn mmap_lock();
        pub(super) fn mmap_unlock();
        pub(super) fn cpu_copy();
        pub(super) fn process_queued_cpu_work();
        pub(super) fn init_task_state();
        pub(super) fn task_settid();
        pub(super) fn rcu_register_thread();
        pub(super) fn rcu_unregister_thread();
        pub(super) fn tcg_register_thread();
        pub(super) fn object_unparent();
        pub(super) fn object_unref();
        pub(super) fn tcg_cflags_has();
        pub(super) fn tcg_cflags_set();
        pub(super) fn tb_flush__exclusive_or_serial();
        pub(super) fn do_sigaltstack();
        pub(super) fn target_mmap();
        pub(super) fn target_munmap();
        pub(super) fn cpu_restore_state();
        pub(super) fn adjust_signal_pc();
        pub(super) fn tcg_split_refused();
        pub(super) fn atl_pinned_from_signal();
        pub(super) fn host_to_target_signal();
        pub(super) fn target_to_host_signal();
        pub(super) fn atl_trap_enter();
        pub(super) fn atl_trap_leave();
        pub(super) fn atl_trap_end();
        pub(super) fn fork_start();
        pub(super) fn fork_end();
        pub(super) static tcg_splitwx_diff: isize;
        pub(super) static guest_base: usize;
        pub(super) static guest_addr_max: usize;
    }
}

/// The address of a linked QEMU symbol, or None for a name the engine does not link.
#[cfg(feature = "engine-so")]
fn linked(name: &[u8]) -> Option<*mut c_void> {
    use linked_syms as s;
    let p: *const () = match name {
        b"atl_qemu_user_main" => s::atl_qemu_user_main as *const (),
        b"cpu_loop" => s::cpu_loop as *const (),
        b"in_code_gen_buffer" => s::in_code_gen_buffer as *const (),
        b"page_get_flags" => s::page_get_flags as *const (),
        b"page_set_flags" => s::page_set_flags as *const (),
        b"mmap_lock" => s::mmap_lock as *const (),
        b"mmap_unlock" => s::mmap_unlock as *const (),
        b"cpu_copy" => s::cpu_copy as *const (),
        b"process_queued_cpu_work" => s::process_queued_cpu_work as *const (),
        b"init_task_state" => s::init_task_state as *const (),
        b"task_settid" => s::task_settid as *const (),
        b"rcu_register_thread" => s::rcu_register_thread as *const (),
        b"rcu_unregister_thread" => s::rcu_unregister_thread as *const (),
        b"tcg_register_thread" => s::tcg_register_thread as *const (),
        b"object_unparent" => s::object_unparent as *const (),
        b"object_unref" => s::object_unref as *const (),
        b"tcg_cflags_has" => s::tcg_cflags_has as *const (),
        b"tcg_cflags_set" => s::tcg_cflags_set as *const (),
        b"tb_flush__exclusive_or_serial" => s::tb_flush__exclusive_or_serial as *const (),
        b"do_sigaltstack" => s::do_sigaltstack as *const (),
        b"target_mmap" => s::target_mmap as *const (),
        b"target_munmap" => s::target_munmap as *const (),
        b"cpu_restore_state" => s::cpu_restore_state as *const (),
        b"adjust_signal_pc" => s::adjust_signal_pc as *const (),
        b"tcg_split_refused" => s::tcg_split_refused as *const (),
        b"atl_pinned_from_signal" => s::atl_pinned_from_signal as *const (),
        b"host_to_target_signal" => s::host_to_target_signal as *const (),
        b"target_to_host_signal" => s::target_to_host_signal as *const (),
        b"atl_trap_enter" => s::atl_trap_enter as *const (),
        b"atl_trap_leave" => s::atl_trap_leave as *const (),
        b"atl_trap_end" => s::atl_trap_end as *const (),
        b"fork_start" => s::fork_start as *const (),
        b"fork_end" => s::fork_end as *const (),
        b"tcg_splitwx_diff" => return Some(&raw const s::tcg_splitwx_diff as *mut c_void),
        b"guest_base" => return Some(&raw const s::guest_base as *mut c_void),
        b"guest_addr_max" => return Some(&raw const s::guest_addr_max as *mut c_void),
        _ => return None,
    };
    Some(p as *mut c_void)
}

/// This `.so`'s own handle: dladdr of a function here, then dlopen RTLD_NOLOAD (the object is already loaded; the handle only names it). The TLS names are dlsym'd on it.
#[cfg(feature = "engine-so")]
fn self_handle() -> Result<usize, String> {
    let here = self_handle as *const () as *const c_void;
    // SAFETY: a zeroed Dl_info is a valid out-parameter; `here` is a function of this object.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::dladdr(here, &mut info) } == 0 || info.dli_fname.is_null() {
        return Err("engine: dladdr finds no object".to_owned());
    }
    // SAFETY: dli_fname is the NUL-terminated path of this loaded object; RTLD_NOLOAD loads nothing new.
    let handle = unsafe { libc::dlopen(info.dli_fname, libc::RTLD_NOW | libc::RTLD_NOLOAD) };
    if handle.is_null() {
        return Err(format!("dlopen (this engine): {}", dlerror()));
    }
    Ok(handle as usize)
}

fn dlerror() -> String {
    // SAFETY: dlerror returns null or a NUL-terminated thread-local string.
    let e = unsafe { libc::dlerror() };
    if e.is_null() {
        "no dlerror".to_owned()
    } else {
        // SAFETY: non-null, NUL-terminated (above).
        unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
    }
}

/// `helper_retaddr` (QEMU `__thread`, nonzero while a helper or the translator touches guest memory) of the calling thread.
pub(crate) fn helper_retaddr_slot() -> Result<*const usize, String> {
    // dlsym of a __thread symbol answers the calling thread's instance
    sym(lib().handle, c"helper_retaddr").map(|p| p as *const usize)
}

/// Host stack of the boot helper thread: 8 MiB, the main thread's usual RLIMIT_STACK, which QEMU's `main` expects to run on (and the BOOT callback runs on top of it).
const BOOT_STACK: usize = 8 << 20;

/// Where the boot stands: the creator in [`start`] waits until the helper leaves `Pending`.
enum BootState {
    Pending,
    /// BOOT ran: the callback's answer and the boot CPU (`CPUArchState *`).
    Ready {
        answer: u64,
        env: usize,
    },
    /// The helper ended without BOOT: why.
    Ended(String),
}

static BOOT: (Mutex<BootState>, Condvar) = (Mutex::new(BootState::Pending), Condvar::new());

fn publish(state: BootState) {
    let (m, c) = &BOOT;
    *m.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = state;
    c.notify_all();
}

/// The engine after BOOT: QEMU's boot thread is parked in its BOOT trap for the life of the process; host threads become guest CPUs with [`Booted::attach`].
pub struct Booted {
    answer: u64,
    boot_env: usize,
    helper: std::thread::JoinHandle<()>,
}

impl Booted {
    /// What the BOOT callback answered.
    pub fn answer(&self) -> u64 {
        self.answer
    }

    /// Whether the boot helper thread still exists (parked after BOOT). It never ends while the process runs.
    pub fn helper_parked(&self) -> bool {
        !self.helper.is_finished()
    }

    /// The calling host thread gets its own guest CPU, a copy of the boot CPU as linux-user's clone makes one. Detached when the [`crate::Cpu`] drops, on this thread.
    pub fn attach(&self) -> Result<crate::Cpu, String> {
        self.attach_sized(0, 0)
    }

    /// [`Self::attach`] on a guest stack of `size` bytes above a `guard` (rounded up to pages; 0 = default: 1 MiB, one page).
    pub fn attach_sized(&self, size: usize, guard: usize) -> Result<crate::Cpu, String> {
        crate::attach::attach(self.boot_env, size, guard)
    }
}

/// Boots QEMU on a helper thread: it loads `library` and runs QEMU's `main` with `argv` (argv[0] first) and this process's environment. The guest's BOOT trap runs `on_trap(Boot)` on that thread, publishes the answer, and parks the thread for good: QEMU's `main` never returns to a library caller (linux-user/main.c runs `cpu_loop` last), so this needs no QEMU change.
/// Returns once BOOT ran, or with why the helper ended without it. Call once per process. dlopen runs on the helper too, so QEMU's constructors (RCU's thread registration) belong to the thread that runs `main`.
#[cfg(not(feature = "engine-so"))]
pub fn start(library: &Path, argv: &[&str], on_trap: OnTrap) -> Result<Booted, String> {
    let path = CString::new(library.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    let args = c_args(argv)?;
    boot_on_helper(move || run_spike(&path, &args, on_trap))
}

/// The target's guest registers and calls (build.rs `TARGETS`, cfg `atl_qe_guest`).
#[cfg_attr(atl_qe_guest = "arm", path = "engine/arm.rs")]
#[cfg_attr(not(atl_qe_guest = "arm"), path = "engine/aarch64.rs")]
mod target;

/// The `-cpu` value this engine starts QEMU with, None = QEMU's default.
#[cfg(feature = "engine-so")]
pub(crate) use target::guest_cpu;

/// `-atl-code-clear BLOCKS,MS,FEW` (QEMU patch 0046) of a host that asked for the clear: after 50,000 translated blocks, the first 5 s or more with fewer than 300 new ones per 5 s.
/// Measured on Temple Run, riscv64: its load translates about 250,000 blocks and almost nothing new from there on; 50,000 is well into the load and far past what an idle start translates, and this rule cleared at 54 to 56 s, in the load's tail, 5 % of the code still to come.
#[cfg(feature = "engine-so")]
const CODE_CLEAR_WHEN: &str = "50000,5000,300";

/// The engine `.so`'s start (C ABI `create`): QEMU is linked into this object, so the helper runs its `main` on this object's own symbols. The command line is the engine's: `-B 0` is identity addresses (guest = host, the ABI's `map`), the target's [`guest_cpu`], `-atl-cas16-lock` when the host asked for it, `-atl-relaxed-float` likewise on a riscv64 host with an A64 guest alone, `-atl-code-clear` [`CODE_CLEAR_WHEN`] when the host asked for it, and the host names only `boot_exe`. QEMU's `QEMU_*` option variables are not read (QEMU patch 0003): argv is the whole configuration.
/// RCU: QEMU's constructor (util/rcu.c `rcu_init`) registers the thread that ran it -- in a QEMU executable the thread that runs `main`, here the host's loading thread ([`on_loader_thread`]). That thread is moved to the helper: unregistered here, registered there before `main`, as the spike's helper is. Left registered, a later attach on the loading thread registers it twice, the registry becomes a cycle, the next grace period never ends, and QEMU's prefork handler blocks every fork in the process.
/// Call on the loading thread ([`on_loader_thread`]; C ABI `create` refuses any other).
#[cfg(feature = "engine-so")]
pub(crate) fn start_linked(
    boot_exe: &str,
    host_flags: u32,
    on_trap: OnTrap,
) -> Result<Booted, String> {
    let cas16_lock = host_flags & atl_engine_api::HOST_CAS16_LOCK != 0;
    let relaxed_float = cfg!(all(target_arch = "riscv64", not(atl_qe_guest = "arm")))
        && host_flags & atl_engine_api::HOST_RELAXED_FLOAT != 0;
    let code_clear = host_flags & atl_engine_api::HOST_CODE_CLEAR != 0;
    let argv: Vec<&str> = [target::ARGV0, "-B", "0"]
        .into_iter()
        .chain(guest_cpu().into_iter().flat_map(|cpu| ["-cpu", cpu]))
        .chain(cas16_lock.then_some("-atl-cas16-lock"))
        .chain(relaxed_float.then_some("-atl-relaxed-float"))
        .chain(
            code_clear
                .then_some(["-atl-code-clear", CODE_CLEAR_WHEN])
                .into_iter()
                .flatten(),
        )
        .chain([boot_exe])
        .collect();
    let args = c_args(&argv)?;
    // break rcu-twice (qemu-abi check f): the loading thread stays registered and the helper is not
    #[cfg(not(atl_qe_rcu_twice))]
    // SAFETY: QEMU's `void rcu_unregister_thread(void)` on the thread its constructor registered (checked above).
    unsafe {
        linked_syms::rcu_unregister_thread()
    };
    boot_on_helper(move || {
        #[cfg(not(atl_qe_rcu_twice))]
        // SAFETY: QEMU's `void rcu_register_thread(void)` on the fresh helper, which nothing registered.
        unsafe {
            linked_syms::rcu_register_thread()
        };
        run_main(self_handle()?, &args, on_trap)
    })
}

/// The thread that ran this object's initialisers (dlopen's caller), recorded by [`record_loader`]; 0 before.
#[cfg(feature = "engine-so")]
static LOADER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// An initialiser of this object: every initialiser of one dlopen runs on its caller, QEMU's `rcu_init` too, so this names the thread QEMU's RCU registered, whatever their order.
#[cfg(feature = "engine-so")]
extern "C" fn record_loader() {
    // SAFETY: gettid has no preconditions.
    LOADER.store(unsafe { libc::gettid() }, Ordering::Relaxed);
}

#[cfg(feature = "engine-so")]
#[used]
#[unsafe(link_section = ".init_array")]
static RECORD_LOADER: extern "C" fn() = record_loader;

/// Whether the calling thread loaded this object (and so is in QEMU's RCU registry until [`start_linked`]).
#[cfg(feature = "engine-so")]
pub(crate) fn on_loader_thread() -> bool {
    // SAFETY: as in record_loader.
    LOADER.load(Ordering::Relaxed) == unsafe { libc::gettid() }
}

fn c_args(argv: &[&str]) -> Result<Vec<CString>, String> {
    argv.iter()
        .map(|a| CString::new(*a).map_err(|e| e.to_string()))
        .collect()
}

/// Spawns the boot helper on `body`, then waits for BOOT (or for the helper to end without it).
fn boot_on_helper(
    body: impl FnOnce() -> Result<i32, String> + Send + 'static,
) -> Result<Booted, String> {
    let helper = std::thread::Builder::new()
        .name("qemu-boot".to_owned())
        .stack_size(BOOT_STACK)
        .spawn(move || {
            let why = match body() {
                Ok(status) => format!("QEMU main returned {status} without BOOT"),
                Err(e) => e,
            };
            publish(BootState::Ended(why));
        })
        .map_err(|e| format!("spawning the boot helper: {e}"))?;
    let (m, c) = &BOOT;
    let mut state = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // break no-boot-join (gate q): the creator returns without waiting for BOOT
    while matches!(*state, BootState::Pending) && !cfg!(atl_qe_no_boot_join) {
        state = c
            .wait(state)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    match &*state {
        BootState::Ready { answer, env } => Ok(Booted {
            answer: *answer,
            boot_env: *env,
            helper,
        }),
        BootState::Ended(why) => Err(why.clone()),
        BootState::Pending if cfg!(atl_qe_no_boot_join) => Ok(Booted {
            answer: 0,
            boot_env: 0,
            helper,
        }),
        BootState::Pending => unreachable!("loop above"),
    }
}

/// The boot CPU's `CPUArchState *`, published when BOOT is entered and before its callback: from then on the callback may map and attach (D9). Once per process.
static BOOT_ENV: OnceLock<usize> = OnceLock::new();

/// The boot CPU that [`crate::attach`] copies from; None before BOOT.
#[cfg(feature = "engine-so")]
pub(crate) fn boot_env() -> Option<usize> {
    BOOT_ENV.get().copied()
}

/// The BOOT trap, on the boot helper: fault chain, parallel code, the callback, then the answer to [`start`] and a park that never ends.
pub(crate) fn boot(g: Guest) -> ! {
    set_ret_stub(g.arg(1));
    crate::signal::install();
    crate::attach::parallel(g.env.cast());
    // break boot-late (gate q): the env is published after the callback, so map and attach inside BOOT fail
    #[cfg(not(atl_qe_boot_late))]
    let _ = BOOT_ENV.set(g.env as usize);
    let answer = (lib().on_trap)(g, Trap::Boot(g.arg(0)));
    #[cfg(atl_qe_boot_late)]
    let _ = BOOT_ENV.set(g.env as usize);
    publish(BootState::Ready {
        answer,
        env: g.env as usize,
    });
    // the boot CPU stays outside `cpu_exec` (the hook runs between `cpu_exec_end` and the next start), so QEMU's exclusive sections never wait for it
    loop {
        std::thread::park();
    }
}

/// The spike's helper body: dlopen `path` (its initialisers run on this thread), then [`run_main`]. P1's `atl_svc_hook` binds to the test executable's own definition, which build.rs exports to the global scope.
#[cfg(not(feature = "engine-so"))]
fn run_spike(path: &CStr, args: &[CString], on_trap: OnTrap) -> Result<i32, String> {
    // RTLD_LOCAL: P1's call to `atl_svc_hook` still binds to the executable's exported definition
    // SAFETY: path is NUL-terminated; the library's initialisers are QEMU's own (QOM type registration).
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!("dlopen {}: {}", path.to_string_lossy(), dlerror()));
    }
    run_main(handle as usize, args, on_trap)
}

/// `handle` is the QEMU library (the spike's, or this engine `.so`): resolve its symbols, run QEMU's `main`. Returns `main`'s status if it returns.
fn run_main(handle: usize, args: &[CString], on_trap: OnTrap) -> Result<i32, String> {
    let main = sym(handle, c"atl_qemu_user_main")?;
    let cpu_loop = sym(handle, c"cpu_loop")?;
    let in_cgb = sym(handle, c"in_code_gen_buffer")?;
    let splitwx = sym(handle, c"tcg_splitwx_diff")?;
    let guest_base = sym(handle, c"guest_base")?;
    let guest_addr_max = sym(handle, c"guest_addr_max")?;
    let page_get_flags = sym(handle, c"page_get_flags")?;
    let page_set_flags = sym(handle, c"page_set_flags")?;
    let mmap_lock = sym(handle, c"mmap_lock")?;
    let mmap_unlock = sym(handle, c"mmap_unlock")?;
    let cpu_restore_state = sym(handle, c"cpu_restore_state")?;
    let adjust_signal_pc = sym(handle, c"adjust_signal_pc")?;
    let split_refused = sym(handle, c"tcg_split_refused")?;
    let pinned_from_signal = sym(handle, c"atl_pinned_from_signal")?;
    let host_to_target_signal = sym(handle, c"host_to_target_signal")?;
    let target_to_host_signal = sym(handle, c"target_to_host_signal")?;
    let trap_enter = sym(handle, c"atl_trap_enter")?;
    let trap_leave = sym(handle, c"atl_trap_leave")?;
    let trap_end = sym(handle, c"atl_trap_end")?;
    #[cfg(feature = "engine-so")]
    let fork_start = sym(handle, c"fork_start")?;
    #[cfg(feature = "engine-so")]
    let fork_end = sym(handle, c"fork_end")?;
    let lib = Lib {
        // SAFETY: cpu_loop is `void cpu_loop(CPUArchState *)` (include/user/cpu_loop.h with P1).
        cpu_loop: unsafe { std::mem::transmute::<*mut c_void, CpuLoopFn>(cpu_loop) },
        // SAFETY: `bool in_code_gen_buffer(const void *)` (include/tcg/tcg.h).
        in_code_gen_buffer: unsafe {
            std::mem::transmute::<*mut c_void, InCodeGenBufferFn>(in_cgb)
        },
        // SAFETY: `extern uintptr_t tcg_splitwx_diff` (tcg.h, signed use there), a global of the never-closed library.
        splitwx_diff: unsafe { &*(splitwx as *const isize) },
        // SAFETY: `uintptr_t guest_base` (common-user/probe-guest-base.c), a global of the never-closed library.
        guest_base: unsafe { &*(guest_base as *const usize) },
        // SAFETY: `unsigned long guest_addr_max`, a global of the never-closed library.
        guest_addr_max: unsafe { &*(guest_addr_max as *const usize) },
        // SAFETY: `int page_get_flags(vaddr)` (include/user/page-protection.h).
        page_get_flags: unsafe {
            std::mem::transmute::<*mut c_void, PageGetFlagsFn>(page_get_flags)
        },
        // SAFETY: `void page_set_flags(vaddr start, vaddr last, int set, int clear)` (include/user/page-protection.h).
        page_set_flags: unsafe {
            std::mem::transmute::<*mut c_void, PageSetFlagsFn>(page_set_flags)
        },
        // SAFETY: `void mmap_lock(void)` (linux-user/mmap.c, declared include/exec/mmap-lock.h).
        mmap_lock: unsafe { std::mem::transmute::<*mut c_void, MmapLockFn>(mmap_lock) },
        // SAFETY: `void mmap_unlock(void)`, as mmap_lock.
        mmap_unlock: unsafe { std::mem::transmute::<*mut c_void, MmapLockFn>(mmap_unlock) },
        // SAFETY: `bool cpu_restore_state(CPUState *, uintptr_t)` (accel/tcg/translate-all.c), the 2-argument form of this QEMU.
        cpu_restore_state: unsafe {
            std::mem::transmute::<*mut c_void, CpuRestoreStateFn>(cpu_restore_state)
        },
        // SAFETY: `MMUAccessType adjust_signal_pc(uintptr_t *, bool)` (accel/tcg/user-exec.c).
        adjust_signal_pc: unsafe {
            std::mem::transmute::<*mut c_void, AdjustSignalPcFn>(adjust_signal_pc)
        },
        // SAFETY: `bool tcg_split_refused(CPUState *, sigset_t *, uintptr_t)` (accel/tcg/user-exec.c).
        split_refused: unsafe { std::mem::transmute::<*mut c_void, SplitRefusedFn>(split_refused) },
        // SAFETY: `void atl_pinned_from_signal(CPUState *, void *)` (linux-user/signal.c).
        pinned_from_signal: unsafe {
            std::mem::transmute::<*mut c_void, PinnedFromSignalFn>(pinned_from_signal)
        },
        // SAFETY: `int host_to_target_signal(int)` (linux-user/signal.c).
        host_to_target_signal: unsafe {
            std::mem::transmute::<*mut c_void, SignalMapFn>(host_to_target_signal)
        },
        // SAFETY: `int target_to_host_signal(int)` (linux-user/signal.c).
        target_to_host_signal: unsafe {
            std::mem::transmute::<*mut c_void, SignalMapFn>(target_to_host_signal)
        },
        // SAFETY: `uint32_t atl_trap_enter(void)` (linux-user/main.c, our patch).
        trap_enter: unsafe { std::mem::transmute::<*mut c_void, TrapEnterFn>(trap_enter) },
        // SAFETY: `bool atl_trap_leave(uint32_t)` (linux-user/main.c, our patch).
        trap_leave: unsafe { std::mem::transmute::<*mut c_void, TrapLeaveFn>(trap_leave) },
        // SAFETY: `bool atl_trap_end(void)` (linux-user/main.c, our patch).
        trap_end: unsafe { std::mem::transmute::<*mut c_void, TrapEndFn>(trap_end) },
        // SAFETY: `void fork_start(void)` (linux-user/user-internals.h).
        #[cfg(feature = "engine-so")]
        fork_start: unsafe { std::mem::transmute::<*mut c_void, ForkStartFn>(fork_start) },
        // SAFETY: `void fork_end(pid_t)`, as fork_start.
        #[cfg(feature = "engine-so")]
        fork_end: unsafe { std::mem::transmute::<*mut c_void, ForkEndFn>(fork_end) },
        thread: crate::attach::Api::resolve(handle)?,
        handle,
        on_trap,
    };
    LIB.set(lib)
        .map_err(|_| "atl-qemu-engine: start() called twice".to_owned())?;
    crate::signal::capture_previous();
    let mut ptrs: Vec<*mut c_char> = args.iter().map(|a| a.as_ptr().cast_mut()).collect();
    ptrs.push(std::ptr::null_mut());
    let argc = c_int::try_from(args.len()).map_err(|e| e.to_string())?;
    // SAFETY: `int main(int, char **, char **)` (linux-user/main.c); argv is NULL-terminated and outlives the call, environ is the process's.
    let main = unsafe { std::mem::transmute::<*mut c_void, MainFn>(main) };
    // SAFETY: as above.
    Ok(unsafe { main(argc, ptrs.as_mut_ptr(), process_environ()) })
}

fn process_environ() -> *mut *mut c_char {
    unsafe extern "C" {
        static mut environ: *mut *mut c_char;
    }
    // SAFETY: glibc's process environment pointer, read once here.
    unsafe { environ }
}

/// `page_set_flags(start, last, set, clear)` over `[start, start + len)` under QEMU's mmap lock. `clear` with `VALID` unmaps the range (QEMU's own munmap does the same, linux-user/mmap.c).
pub(crate) fn set_pages(start: usize, len: usize, set: i32, clear: i32) -> Result<(), String> {
    let last = start
        .checked_add(len)
        .and_then(|end| end.checked_sub(1))
        .map(|last| last as u64)
        .ok_or("set_pages: empty or wrapping range")?;
    let lib = lib();
    // QEMU asserts `last <= guest_addr_max`; refuse here instead of aborting in its assert
    if last > *lib.guest_addr_max as u64 {
        return Err(format!(
            "set_pages {start:#x}+{len:#x}: beyond guest_addr_max {:#x}",
            *lib.guest_addr_max
        ));
    }
    // SAFETY: the mmap lock and `page_set_flags` are QEMU's own (linux-user/mmap.c, accel/tcg/user-exec.c); QEMU's page table is live once `lib()` is set and BOOT ran, and the range is within `guest_addr_max`.
    unsafe {
        (lib.mmap_lock)();
        (lib.page_set_flags)(start as u64, last, set, clear);
        (lib.mmap_unlock)();
    }
    Ok(())
}

/// The stack word at `p`, zero-extended. Aligned (every AAPCS sp) is one load: `read_unaligned` alone is byte loads on a host without fast unaligned access (riscv64).
///
/// # Safety
/// `p` is readable for one word.
unsafe fn load(p: *const target::StackWord) -> u64 {
    // SAFETY: the caller's; the aligned read only where p is.
    let w: target::StackWord = unsafe {
        if p.is_aligned() {
            p.read()
        } else {
            p.read_unaligned()
        }
    };
    w as u64
}

/// The guest CPU as P1's hook received it (`CPUArchState *`), valid while the hook runs.
#[derive(Clone, Copy, Debug)]
pub struct Guest {
    env: *mut u8,
}

impl Guest {
    pub(crate) fn new(env: *mut c_void) -> Self {
        Self { env: env.cast() }
    }

    /// The C ABI's name of this CPU's running trap (`atl_trap`): its CPU state.
    #[cfg(feature = "engine-so")]
    pub(crate) fn trap_token(&self) -> *mut atl_engine_api::AtlTrap {
        self.env.cast()
    }

    /// The CPU behind a token [`Guest::trap_token`] made.
    #[cfg(feature = "engine-so")]
    pub(crate) fn from_trap_token(trap: *mut atl_engine_api::AtlTrap) -> Self {
        Self { env: trap.cast() }
    }

    fn reg(&self, offset: usize) -> u64 {
        // SAFETY: env is the live CPUArchState (hook contract); offset is a u64 field from its clang layout.
        unsafe { self.env.add(offset).cast::<u64>().read() }
    }

    fn set_reg(&self, offset: usize, v: u64) {
        // SAFETY: as in reg.
        unsafe { self.env.add(offset).cast::<u64>().write(v) }
    }

    /// The whole CPU state, for [`Guest::restore`] after a nested call.
    fn save(&self) -> Vec<u8> {
        let mut saved = vec![0u8; Env::SIZE];
        // SAFETY: env is a live CPUArchState of Env::SIZE bytes (clang layout); saved is that long.
        unsafe { std::ptr::copy_nonoverlapping(self.env, saved.as_mut_ptr(), Env::SIZE) };
        saved
    }

    fn restore(&self, saved: &[u8]) {
        assert_eq!(saved.len(), Env::SIZE);
        // SAFETY: as for the save.
        unsafe { std::ptr::copy_nonoverlapping(saved.as_ptr(), self.env, Env::SIZE) };
    }

    /// QEMU's `cpu_loop` on this CPU until the guest reaches its return stub.
    fn run(&self) {
        // SAFETY: cpu_loop on this thread's CPU; P1 makes it return when the guest reaches `svc #RET` (trap.rs).
        unsafe { (lib().cpu_loop)(self.env.cast()) };
    }

    /// The host address of guest address `addr` (`g2h`: plus `guest_base`; identity at `-B 0`).
    pub fn host_addr(&self, addr: u64) -> usize {
        (addr as usize).wrapping_add(*lib().guest_base)
    }

    /// QEMU's page flags (`page::*`) for guest address `addr`; 0 = not mapped for the guest, so syscalls on it fail `access_ok`.
    pub fn page_flags(&self, addr: u64) -> i32 {
        // SAFETY: page_get_flags takes any guest address and answers 0 for one it does not track.
        unsafe { (lib().page_get_flags)(addr) }
    }

    /// The words at the guest's sp where a call's stack arguments sit: [`LANE_STACK`] of the target's stack word size, zero-extended. A word not wholly on pages the guest can read is 0: a trap reads the whole window, which may run past the stack's end or onto its guard.
    #[cfg_attr(
        not(feature = "engine-so"),
        allow(dead_code, reason = "the C ABI's trap only")
    )]
    pub(crate) fn stack_window(&self) -> [u64; LANE_STACK] {
        let mut words = [0; LANE_STACK];
        let at = self.host_addr(self.sp()) as *const target::StackWord;
        for i in self.stack_readable() {
            // SAFETY: stack_readable's words lie on pages the guest can read, so their host addresses are readable (identity).
            words[i] = unsafe { load(at.wrapping_add(i)) };
        }
        words
    }

    /// Word `i` (0..[`LANE_STACK`]) of [`Guest::stack_window`]; `None` when the guest cannot read it.
    pub fn stack_word(&self, i: usize) -> Option<u64> {
        assert!(i < LANE_STACK, "stack word {i}");
        let at = self.host_addr(self.sp()) as *const target::StackWord;
        // SAFETY: as in stack_window.
        (self.stack_readable().contains(&i)).then(|| unsafe { load(at.wrapping_add(i)) })
    }

    /// The words of the stack window the guest can read. READ, not VALID: a guest PROT_NONE mapping (a stack guard) is VALID, and a load from it is a host fault here, not the guest's.
    fn stack_readable(&self) -> std::ops::Range<usize> {
        crate::stack_window::mapped_words(self.sp(), size_of::<target::StackWord>(), |addr| {
            addr <= *lib().guest_addr_max as u64 && self.page_flags(addr) & page::READ != 0
        })
    }

    /// Marks the guest pages of `[start, start + len)` as mapped with `flags` (`page::*`, `VALID` added here), identity: guest address = host address (`guest_base` 0). Host memory outside this table is unmapped to the guest, so a fetch from a page not marked faults.
    /// Needs QEMU booted (its page table is live from `main`); any thread, which takes the mmap lock. Before the first guest fetch from the range.
    pub fn map_pages(&self, start: usize, len: usize, flags: i32) -> Result<(), String> {
        set_pages(start, len, flags | page::VALID, 0)
    }

    /// Calls guest function `f` with `args` in the integer argument registers and returns the answer register, on the interrupted code's thread pointer. As [`Guest::call_on`].
    pub fn call(&self, f: u64, args: &[u64]) -> u64 {
        self.call_on(self.tp(), f, args).0
    }

    /// Calls guest function `f` with `args` in the integer argument lanes on thread pointer `tp`; returns the answer and the thread pointer it returned with. The integer lanes of the target's `call_lanes` (aarch64: x0..x7; arm: r0..r3, the rest is not passed).
    pub fn call_on(&self, tp: u64, f: u64, args: &[u64]) -> (u64, u64) {
        assert!(args.len() <= 8, "{} arguments, 8 lanes only", args.len());
        let mut lanes = AtlLanes::default();
        lanes.regs[..args.len()].copy_from_slice(args);
        let tp_out = self.call_lanes(tp, f, &mut lanes, &[]);
        (lanes.ret[0], tp_out)
    }

    /// Whether guest and host addresses are the same (`guest_base` 0, `-B 0`). Not merely a convenience: with a nonzero base TCG on an x86_64 host sets GS to it (tcg/x86_64/tcg-target.c.inc, `ARCH_SET_GS`), which ART owns on every thread.
    pub fn identity(&self) -> bool {
        *lib().guest_base == 0
    }
}
