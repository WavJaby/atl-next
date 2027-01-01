// SPDX-License-Identifier: AGPL-3.0-or-later
//! SIGSEGV and SIGBUS: guest faults through a special handler, everything else through the process's user action.
//! [`special`] is a sigchain special handler (AOSP art/sigchainlib `SigchainAction`). In an ART process ART registers it: NativeBridge `getSignalHandler` (native_bridge.h, interface >= 2) answers the bridge's forwarder to this engine's `fault` entry, and `InitializeNativeBridge` (art/runtime/native_bridge_art_interface.cc) adds it with a full `sc_mask` and `SIGCHAIN_ALLOW_NORETURN`, behind ART's FaultManager (fault_handler.cc). The spike harness registers it the same way.
//! Sigchain's `Handler` (sigchain.cc) runs the specials in order, then the user action. A guest fault: [`special`] runs QEMU's handler and claims it. Anything else: declined, so the user action runs.
//! The other core-dump signals (FPE, ILL, QUIT, TRAP), which `signal_init` also takes: [`install`] gives them back to the pre-QEMU action ([`CORE_SIGNALS`] says why that is safe for guest delivery).
//! The user action: QEMU's `signal_init` (linux-user/signal.c) overwrites it with `host_signal_handler` and never chains the old one, and that handler calls `die_from_signal` for a fault it does not own. So [`capture_previous`] before QEMU's `main` records the action the process had, and [`install`] at BOOT, after `signal_init`, takes QEMU's for [`special`] and puts the previous one back.
//! Why a special, not the user action: a host `sigaction(SIGSEGV)` after boot (a game engine, a crash reporter; sigchain records it as the user action) replaces only the user action, so guest faults still reach QEMU, and host faults reach that newer handler as the kernel would deliver them.
//! No-return: QEMU's handler leaves a guest fault by `siglongjmp` into its CPU loop (`cpu_loop_exit_sigsegv`). Without `SIGCHAIN_ALLOW_NORETURN` sigchain sets its per-thread "handling" flag around the special and the longjmp skips the restore, so that thread's later faults skip every special (sigchain.cc 440-470). The mask sigchain sets for the special (`sc_mask`) does not outlive the longjmp: QEMU restores the interrupted mask first (`host_sigsegv_handler`: `sigprocmask(SIG_SETMASK, host_signal_mask(uc))`).
//! A fault is a guest fault when its thread is a guest thread and QEMU's own tests say so, in QEMU's order: `helper_retaddr != 0` (a helper or the translator touching guest memory, accel/tcg/user-exec.c `adjust_signal_pc`); the host pc in the code buffer (`in_code_gen_buffer(pc - tcg_splitwx_diff)`); or a write with SEGV_ACCERR to a guest page with `PAGE_WRITE_ORG`, which QEMU write-protected for translated code.
//! The last case is the one QEMU un-protects (`page_unprotect` invalidates the translations; the host write retries). For any other SEGV_ACCERR write QEMU dies, so only that case is routed.
//! Before a Code fault reaches QEMU, [`refused`] looks for a host access fault: the guest access was legal, the host refused its alignment (a riscv64 hart, for device / PCIe memory). QEMU's `tcg_split_refused` (our patch) translates that guest instruction again with accesses split by alignment and restarts it, so a site is refused once; one it cannot help goes on as any guest fault.
//! Guest threads: every bridge guest thread is a host thread with an attached CPU, registered at attach (attach.rs); the BOOT thread at [`install`]; a raw guest clone (QEMU's own clone path) at its THREAD trap (trap.rs). Detach unregisters. A raw clone that faults before its THREAD trap is classified as a host fault; closing that window needs a QEMU thread-start hook, which is a patch (maintainer decision).
//! `sigaction` route: the plain symbol, the one QEMU's own objects bind to (in the engine `.so` both share one dynamic reference; xtask qemu_spike.rs checks it is undefined there). The process's global lookup binds it: libsigchain's in an ART process, whose launcher lists libsigchain before libc (xtask packages.rs). Engine and QEMU therefore always read and write the same table. Raw syscalls only where sigchain must be bypassed ([`kernel_default`], the fatal unblock).
//! Signal context: atomics, thread-local `Cell`s, data set before install, `in_code_gen_buffer`, `page_get_flags` (QEMU's own handler calls it in the same context; it may take QEMU's mmap lock), `sigaction` and `tcg_split_refused`. Only the last allocates: safe, its fault is synchronous in translated code, so this thread is not inside the allocator (`page_unprotect`'s own argument). [`special`] holds no value with a destructor: QEMU's handler may longjmp over its frame.

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::SEGV_ACCERR;
use crate::attach::{cpu_env, thread_cpu_slot};
use crate::engine::{Guest, helper_retaddr_slot, lib};

const SIGNALS: [c_int; 2] = [libc::SIGSEGV, libc::SIGBUS];
/// QEMU's `PAGE_WRITE_ORG` (include/exec/page-protection.h): the page is writable for the guest; QEMU clears the host write permission while it holds translated code.
const PAGE_WRITE_ORG: c_int = 0x0010;

/// The other host signals `signal_init` takes: `core_dump_signal` minus SEGV/BUS, mapped 1:1. Not SIGABRT: QEMU remaps the guest's to a host realtime signal (`signal_table_init`) and installs on that, leaving host SIGABRT alone.
/// QEMU needs none of them on a host thread, and its handler there loads `get_task_state(thread_cpu)` with `thread_cpu` NULL before anything else (`host_signal_handler`), so a host `ud2` / `__builtin_trap` died by SIGSEGV instead of SIGILL. [`install`] gives them back to the process.
/// Guest delivery does not use these host actions: guest ILL/FPE/TRAP from translated code are CPU exceptions queued by the cpu loop (`force_sig`), host ones with `si_code > 0` were `die_from_signal` anyway, and a guest `sigaction` for any of them re-installs QEMU's handler for that host signal (`do_sigaction`).
const CORE_SIGNALS: [c_int; 4] = [libc::SIGFPE, libc::SIGILL, libc::SIGQUIT, libc::SIGTRAP];

/// Per signal (index as the signal list it was taken for): a sigaction record.
struct Actions<const N: usize>([libc::sigaction; N]);

// SAFETY: sigaction records hold handler addresses and masks only; written once before any reader.
unsafe impl<const N: usize> Sync for Actions<N> {}
// SAFETY: as for Sync.
unsafe impl<const N: usize> Send for Actions<N> {}

/// The user action before QEMU's `main`; [`install`] restores it.
static PREVIOUS: OnceLock<Actions<2>> = OnceLock::new();
/// As [`PREVIOUS`], for [`CORE_SIGNALS`].
static PREVIOUS_CORE: OnceLock<Actions<4>> = OnceLock::new();
/// QEMU's handlers as `signal_init` installed them; [`special`] runs them for guest faults. Set at [`install`]: until then [`special`] declines everything.
static QEMU: OnceLock<Actions<2>> = OnceLock::new();
/// `helper_retaddr` of the BOOT thread: the only slot the `boot-only` break reads.
static BOOT_SLOT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// This thread's `helper_retaddr` instance (dlsym ran on this thread); 0 for a thread that is not a guest thread.
    static SLOT: Cell<usize> = const { Cell::new(0) };
    /// This thread's `thread_cpu` instance, resolved at [`register_thread`] so the fault path never runs dlsym; 0 for a thread that is not a guest thread.
    static CPU_SLOT: Cell<usize> = const { Cell::new(0) };
}

/// Why a fault belongs to QEMU (module doc order).
#[derive(Clone, Copy)]
enum Reason {
    Helper,
    Code,
    Accerr,
}

/// Faults [`special`] saw so far, by the reason they were classified as guest faults, and those it declined.
#[derive(Clone, Copy, Debug, Default)]
pub struct Routed {
    /// `helper_retaddr != 0`: a fault in a QEMU helper, or in the translator's fetch.
    pub helper: u64,
    /// The host pc in the code buffer: a fault in translated code.
    pub code: u64,
    /// A write to a write-protected translated-code page: QEMU un-protects it and the write retries.
    pub accerr: u64,
    /// A host access fault in translated code ([`refused`]) after which the guest instruction was translated again and restarted: the guest never sees it. Not counted in `code`.
    pub refused_marked: u64,
    /// One that splitting cannot help: delivered as a guest fault, counted in `code` too.
    pub refused_delivered: u64,
    /// Not a guest fault: passed on to the user action (or ended as the kernel would, [`host_disposition`]).
    pub host: u64,
}

static HELPER_FAULTS: AtomicU64 = AtomicU64::new(0);
static CODE_FAULTS: AtomicU64 = AtomicU64::new(0);
static ACCERR_FAULTS: AtomicU64 = AtomicU64::new(0);
static REFUSED_MARKED: AtomicU64 = AtomicU64::new(0);
static REFUSED_DELIVERED: AtomicU64 = AtomicU64::new(0);
static HOST_FAULTS: AtomicU64 = AtomicU64::new(0);

/// The C host's `fault_report` + its ctx, set by `create` before QEMU runs; unset for an in-process Rust host (no report).
static FAULT_REPORT: OnceLock<FaultReport> = OnceLock::new();

struct FaultReport {
    ctx: *mut c_void,
    report: atl_engine_api::FaultReportFn,
}

// SAFETY: the ABI's contract: the host keeps ctx and the callback valid until the process ends; never mutated after create.
unsafe impl Send for FaultReport {}
// SAFETY: as for Send.
unsafe impl Sync for FaultReport {}

/// Records the host's fault report (capi `create`); a second call keeps the first (create refuses a second engine anyway).
pub fn set_fault_report(ctx: *mut c_void, report: atl_engine_api::FaultReportFn) {
    let _ = FAULT_REPORT.set(FaultReport { ctx, report });
}

/// Faults routed so far.
pub fn routed() -> Routed {
    Routed {
        helper: HELPER_FAULTS.load(Ordering::Relaxed),
        code: CODE_FAULTS.load(Ordering::Relaxed),
        accerr: ACCERR_FAULTS.load(Ordering::Relaxed),
        refused_marked: REFUSED_MARKED.load(Ordering::Relaxed),
        refused_delivered: REFUSED_DELIVERED.load(Ordering::Relaxed),
        host: HOST_FAULTS.load(Ordering::Relaxed),
    }
}

/// The current action for `sig` (under sigchain: its user-action record); None if `sigaction` fails.
fn current(sig: c_int) -> Option<libc::sigaction> {
    // SAFETY: a zeroed sigaction is a valid out buffer.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: query only (null new action); old is a valid out pointer.
    (unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) } == 0).then_some(old)
}

fn query(sig: c_int) -> libc::sigaction {
    current(sig).unwrap_or_else(|| panic!("sigaction({sig}) query failed"))
}

/// Records the process's current actions for [`SIGNALS`] and [`CORE_SIGNALS`]. Before QEMU's `main` ([`crate::run`]).
pub(crate) fn capture_previous() {
    let _ = PREVIOUS.set(Actions(SIGNALS.map(query)));
    let _ = PREVIOUS_CORE.set(Actions(CORE_SIGNALS.map(query)));
}

/// Registers the calling thread as a guest thread. Its `helper_retaddr` is resolved on this thread, so it is this thread's instance. Returns the slot.
pub(crate) fn register_thread() -> usize {
    let slot = helper_retaddr_slot().expect("QEMU library exports helper_retaddr") as usize;
    SLOT.with(|s| s.set(slot));
    let cpu_slot = thread_cpu_slot().expect("QEMU library exports thread_cpu") as usize;
    CPU_SLOT.with(|s| s.set(cpu_slot));
    slot
}

/// The calling thread is no guest thread any more (its CPU is detached): its faults are host faults.
pub(crate) fn unregister_thread() {
    SLOT.with(|s| s.set(0));
    CPU_SLOT.with(|s| s.set(0));
}

/// At BOOT, after QEMU's `signal_init`, on the guest thread: registers the BOOT thread, takes QEMU's handlers for [`special`] and restores the previous user action.
pub(crate) fn install() {
    if QEMU.get().is_some() {
        return;
    }
    let previous = &PREVIOUS.get().expect("capture_previous before install").0;
    BOOT_SLOT.store(register_thread(), Ordering::Release);
    let qemu = SIGNALS.map(query);
    for (act, sig) in qemu.iter().zip(SIGNALS) {
        // deliver calls it as a three-argument function
        assert!(
            act.sa_flags & libc::SA_SIGINFO != 0 && act.sa_sigaction > libc::SIG_IGN,
            "signal {sig}: QEMU's handler is no SA_SIGINFO function"
        );
    }
    if QEMU.set(Actions(qemu)).is_err() {
        return;
    }
    // break `no-core-restore` (gate w): QEMU's handler keeps the core-dump signals, so a host trap (SIGILL) on a thread with no CPU dies inside it by SIGSEGV
    if !cfg!(atl_qe_no_core_restore) {
        let core = &PREVIOUS_CORE
            .get()
            .expect("capture_previous before install")
            .0;
        for (act, sig) in core.iter().zip(CORE_SIGNALS) {
            // SAFETY: act is a complete record from the capture query.
            let rc = unsafe { libc::sigaction(sig, act, std::ptr::null_mut()) };
            assert_eq!(rc, 0, "sigaction({sig}) restore failed");
        }
    }
    // break `no-restore` (gates e, x): QEMU's handler stays the user action, so host faults reach its die_from_signal; break `user-route` (gate y) keeps it too, as the guest route
    if cfg!(atl_qe_no_restore) || cfg!(atl_qe_user_route) {
        return;
    }
    for (act, sig) in previous.iter().zip(SIGNALS) {
        // SAFETY: act is a complete record from the capture query.
        let rc = unsafe { libc::sigaction(sig, act, std::ptr::null_mut()) };
        assert_eq!(rc, 0, "sigaction({sig}) restore failed");
    }
}

// QEMU's host decode (src/host_signal.c, build.rs): host_signal_pc / host_signal_write / host_signal_mask of the build's host-signal.h, so every QEMU host arch is covered by QEMU's own code
unsafe extern "C" {
    fn atl_host_signal_pc(uc: *mut c_void) -> usize;
    fn atl_host_signal_write(info: *mut libc::siginfo_t, uc: *mut c_void) -> bool;
    fn atl_host_signal_mask(uc: *mut c_void) -> *mut c_void;
}

fn host_pc(uc: *mut c_void) -> usize {
    // SAFETY: the kernel's ucontext for this signal (SA_SIGINFO third argument).
    unsafe { atl_host_signal_pc(uc) }
}

/// ABI 4.3 `fault_pc`: the host address of the guest pc a fault on this thread interrupted, the pc QEMU's own handler restores (`adjust_signal_pc`, then `cpu_restore_state`). 0 when this thread has no guest CPU or the host pc is not in translated code. Signal context; restores the guest CPU's pc as QEMU's handler does, and leaves the rest to it.
#[cfg_attr(
    not(feature = "engine-so"),
    allow(dead_code, reason = "the C ABI's fault_pc (lib.rs, engine-so)")
)]
pub(crate) fn fault_host_pc(uc: *mut c_void) -> usize {
    let slot = CPU_SLOT.with(Cell::get) as *const *mut u8;
    if slot.is_null() {
        return 0;
    }
    // SAFETY: this thread's thread_cpu instance (register_thread), a plain pointer word.
    let cpu = unsafe { *slot };
    if cpu.is_null() {
        return 0;
    }
    let l = lib();
    let mut pc = host_pc(uc);
    // SAFETY: QEMU's own pc choice for this fault (reads helper_retaddr on this thread, writes pc); is_write only selects the access type it returns.
    unsafe { (l.adjust_signal_pc)(&mut pc, false) };
    // SAFETY: cpu is this thread's CPU; a pc outside the code buffer is declined (false).
    if !unsafe { (l.cpu_restore_state)(cpu, pc) } {
        return 0;
    }
    let guest = Guest::new(cpu_env(cpu).cast());
    guest.host_addr(guest.pc())
}

fn host_is_write(info: *mut libc::siginfo_t, uc: *mut c_void) -> bool {
    // SAFETY: the kernel's siginfo and ucontext of this delivery; riscv64's decode reads the faulting instruction at the pc, which is mapped since it just executed.
    unsafe { atl_host_signal_write(info, uc) }
}

/// A write with SEGV_ACCERR to a guest page that QEMU write-protected for translated code. QEMU's `host_sigsegv_handler` un-protects it and the write retries. The preconditions are QEMU's (is_write, is_valid, SEGV_ACCERR); the flag is `page_unprotect`'s own test.
fn is_tb_write(info: *mut libc::siginfo_t, uc: *mut c_void) -> bool {
    // SAFETY: the kernel's siginfo of this delivery.
    let (code, addr) = unsafe { ((*info).si_code, (*info).si_addr() as usize) };
    if code != SEGV_ACCERR || !host_is_write(info, uc) {
        return false;
    }
    let l = lib();
    let guest = addr.wrapping_sub(*l.guest_base);
    // h2g_valid (include/user/guest-host.h): the address lies in the guest space
    if guest > *l.guest_addr_max {
        return false;
    }
    // SAFETY: page_get_flags takes a guest address and answers 0 for one it does not track.
    let flags = unsafe { (l.page_get_flags)(guest as u64) };
    flags & PAGE_WRITE_ORG != 0
}

/// Why a fault belongs to QEMU, or None. A thread that is not a guest thread never belongs to QEMU: QEMU's handler would read `thread_cpu`, which is NULL there.
fn classify(info: *mut libc::siginfo_t, uc: *mut c_void) -> Option<Reason> {
    let slot = if cfg!(atl_qe_boot_only) {
        BOOT_SLOT.load(Ordering::Acquire)
    } else {
        SLOT.with(Cell::get)
    };
    if slot == 0 {
        return None;
    }
    // SAFETY: slot is a guest thread's helper_retaddr instance, read on that thread: a plain word.
    if unsafe { (slot as *const usize).read_volatile() } != 0 {
        return Some(Reason::Helper);
    }
    let pc = host_pc(uc) as isize - *lib().splitwx_diff;
    // SAFETY: in_code_gen_buffer only compares p against the buffer bounds.
    if unsafe { (lib().in_code_gen_buffer)(pc as *const c_void) } {
        return Some(Reason::Code);
    }
    // break `drop-accerr` (gate f): the write-protected page's fault is declined
    (!cfg!(atl_qe_drop_accerr) && is_tb_write(info, uc)).then_some(Reason::Accerr)
}

/// Runs QEMU's handler `act` (an SA_SIGINFO function, checked at [`install`]) as the kernel would have. It returns (a retried write) or longjmps into the CPU loop.
fn deliver(act: &libc::sigaction, sig: c_int, info: *mut libc::siginfo_t, uc: *mut c_void) {
    // SAFETY: an SA_SIGINFO handler takes (int, siginfo_t *, void *); install checked the flag and that it is a function.
    let f: extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) =
        unsafe { std::mem::transmute(act.sa_sigaction) };
    f(sig, info, uc);
}

/// Kernel SIG_DFL for `sig`, bypassing sigchain: its `sigaction` only records the action while the signal is claimed, so the kernel would keep the chain's handler. Zeroed kernel `struct sigaction` (handler, flags, restorer, mask) = SIG_DFL, no flags, empty mask.
fn kernel_default(sig: c_int) {
    let dfl = [0u64; 4];
    // SAFETY: raw rt_sigaction(sig, &dfl, NULL, 8); dfl is a kernel sigaction, 8 the kernel sigset size.
    unsafe {
        libc::syscall(
            libc::SYS_rt_sigaction,
            libc::c_long::from(sig),
            dfl.as_ptr(),
            std::ptr::null::<u64>(),
            8usize,
        )
    };
}

/// Ends the process by `sig` from inside the handler: kernel default, unblock, re-send to this thread, which delivers on the way out.
fn die_by(sig: c_int) {
    kernel_default(sig);
    let set = 1u64 << (sig - 1);
    // SAFETY: raw rt_sigprocmask(SIG_UNBLOCK, &set, NULL, 8) on this thread; set is one kernel sigset word. The chain's sigprocmask would strip the claimed signal from the mask.
    unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            libc::c_long::from(libc::SIG_UNBLOCK),
            &raw const set,
            std::ptr::null::<u64>(),
            8usize,
        )
    };
    // SAFETY: tgkill to this thread: unblocked now, so it is delivered on the way out of the handler, with the kernel default (process exit).
    unsafe {
        libc::syscall(
            libc::SYS_tgkill,
            libc::c_long::from(libc::getpid()),
            libc::c_long::from(libc::gettid()),
            libc::c_long::from(sig),
        )
    };
}

/// A signal that is not the engine's, where sigchain's handling of the user action differs from the kernel's; true when handled here. Otherwise false: sigchain runs the user action.
/// SIG_DFL and a process-sent signal (`si_code <= SI_USER`): QEMU's fatal path `die_with_signal` (linux-user/signal.c) does `sigaction(sig, SIG_DFL)`, `kill(getpid(), sig)`, `sigsuspend`; sigchain's SIG_DFL branch reverts the kernel action and returns, which consumes the signal (exit 1 on one thread, a sleep forever on several). Ended here by the signal, as the kernel would.
/// SIG_IGN and a kernel fault: the kernel cannot ignore a synchronous fault and ends the process; sigchain's SIG_IGN return re-runs the instruction forever. Set to the kernel default, so the re-run ends it.
fn host_disposition(sig: c_int, info: *mut libc::siginfo_t) -> bool {
    // SAFETY: the kernel's siginfo of this delivery.
    let code = unsafe { (*info).si_code };
    let Some(user) = current(sig) else {
        return false;
    };
    match user.sa_sigaction {
        // break `no-fatal` (gates i, j): the kill is left to sigchain's SIG_DFL revert
        libc::SIG_DFL if code <= libc::SI_USER && !cfg!(atl_qe_no_fatal) => {
            die_by(sig);
            true
        }
        // break `ign-loop` (gate k): sigchain's SIG_IGN return re-faults forever
        libc::SIG_IGN if code > libc::SI_USER && !cfg!(atl_qe_ign_loop) => {
            kernel_default(sig);
            true
        }
        _ => false,
    }
}

/// A host access fault: SEGV_ACCERR with the instruction's own address as si_addr. riscv64 Linux reports a refused access so (arch/riscv/kernel/traps.c `do_trap_error` with `regs->epc`), a page fault with the data address.
fn refused(info: *mut libc::siginfo_t, uc: *mut c_void) -> bool {
    // SAFETY: the kernel's siginfo of this delivery.
    let (code, addr) = unsafe { ((*info).si_code, (*info).si_addr() as usize) };
    code == SEGV_ACCERR && addr == host_pc(uc)
}

/// A refused access of translated code: QEMU translates its guest instruction again with split accesses and restarts it by longjmp. Returns when that cannot help: the site is split already, the host refuses the access itself.
/// The counter moves first (no code runs after the longjmp) and is taken back on return; the first refusal leaves a stderr line (async-signal-safe write), so a run log shows the path was taken.
fn split_refused(uc: *mut c_void) {
    let l = lib();
    // SAFETY: this thread's thread_cpu instance (register_thread), a plain pointer word; a Code fault is on a guest thread, its CPU running.
    let cpu = unsafe { *(CPU_SLOT.with(Cell::get) as *const *mut u8) };
    // SAFETY: this thread's CPU and this delivery's ucontext; both paths below unwind without QEMU's handler, which would do this.
    unsafe { (l.pinned_from_signal)(cpu, uc) };
    let mut pc = host_pc(uc);
    // SAFETY: QEMU's own pc choice for this fault (fault_host_pc).
    unsafe { (l.adjust_signal_pc)(&mut pc, false) };
    if REFUSED_MARKED.fetch_add(1, Ordering::Relaxed) == 0 {
        let line = b"atl-qemu-engine: host access fault on a misaligned access in translated code, instruction translated again with split accesses (first; later ones not logged)\n";
        // SAFETY: write(2) of a static buffer to fd 2.
        unsafe { libc::write(2, line.as_ptr().cast(), line.len()) };
    }
    // SAFETY: this delivery's ucontext; the mask points into it.
    let mask = unsafe { atl_host_signal_mask(uc) };
    // break `split-no-mark` (refused gates 2, 5, 6): the instruction restarts from the same block and is refused for ever
    #[cfg(all(atl_qe_split_no_mark, feature = "engine-so"))]
    {
        unsafe extern "C" {
            fn cpu_loop_exit_noexc(cpu: *mut u8) -> !;
        }
        // SAFETY: as tcg_split_refused leaves: guest state restored, the interrupted mask, then QEMU's longjmp.
        unsafe {
            (l.cpu_restore_state)(cpu, pc);
            libc::sigprocmask(libc::SIG_SETMASK, mask.cast(), std::ptr::null_mut());
            cpu_loop_exit_noexc(cpu)
        }
    }
    #[cfg(not(all(atl_qe_split_no_mark, feature = "engine-so")))]
    {
        // SAFETY: cpu is this thread's running CPU, mask the interrupted mask, pc as adjust_signal_pc left it; the frames the longjmp skips (this, special) hold no destructor.
        unsafe { (l.split_refused)(cpu, mask, pc) };
        REFUSED_MARKED.fetch_sub(1, Ordering::Relaxed);
        REFUSED_DELIVERED.fetch_add(1, Ordering::Relaxed);
    }
}

fn count(reason: Reason) {
    let counter = match reason {
        Reason::Helper => &HELPER_FAULTS,
        Reason::Code => &CODE_FAULTS,
        Reason::Accerr => &ACCERR_FAULTS,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// The special handler for SIGSEGV and SIGBUS (`art::SigchainAction::sc_sigaction`): true when the engine took the signal. A guest fault goes to QEMU's handler, which may not return; anything else is declined unless [`host_disposition`] ends it. Declines everything before [`install`].
#[allow(
    clippy::not_unsafe_ptr_arg_deref,
    reason = "a sigchain special handler: info / uc are the kernel's for this delivery, never a Rust caller's"
)]
pub extern "C" fn special(sig: c_int, info: *mut libc::siginfo_t, uc: *mut c_void) -> bool {
    let Some(qemu) = QEMU.get() else {
        return false;
    };
    let Some(i) = SIGNALS.iter().position(|&s| s == sig) else {
        return false;
    };
    // break `fault-route` (gate d): no guest fault reaches QEMU; break `user-route` (gate y): guest faults go to the user action, which keeps QEMU's handler (install)
    let reason = if cfg!(atl_qe_fault_route) || cfg!(atl_qe_user_route) {
        None
    } else {
        classify(info, uc)
    };
    if let Some(reason) = reason {
        // break `no-refused` (refused gate 1): the refusal is delivered to the guest
        if matches!(reason, Reason::Code) && !cfg!(atl_qe_no_refused) && refused(info, uc) {
            split_refused(uc);
            // break `split-handled` (refused gate 4): a refusal QEMU could not help counts as handled, so the access is refused for ever
            if cfg!(atl_qe_split_handled) {
                return true;
            }
        }
        count(reason);
        // a guest fault leaves a report before QEMU takes the guest's action (a crash handler re-raising with SIG_DFL leaves no ART dump); not Accerr: an internal translated-code page unprotect, no guest signal. break `no-fault-report` (gate s1) skips it.
        if !matches!(reason, Reason::Accerr)
            && !cfg!(atl_qe_no_fault_report)
            && let Some(r) = FAULT_REPORT.get()
        {
            // SAFETY: the host's callback and ctx (ABI: async-signal-safe, returns); info / uc are this delivery's.
            unsafe { (r.report)(r.ctx, sig, info.cast(), uc) };
        }
        deliver(&qemu.0[i], sig, info, uc);
        return true;
    }
    // break `chain-order` (gate e): every fault, host ones too, goes to QEMU
    if cfg!(atl_qe_chain_order) {
        deliver(&qemu.0[i], sig, info, uc);
        return true;
    }
    HOST_FAULTS.fetch_add(1, Ordering::Relaxed);
    host_disposition(sig, info)
}
