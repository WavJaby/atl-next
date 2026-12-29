// SPDX-License-Identifier: AGPL-3.0-or-later
//! Guest-main gate (phase4-32bit P4b), harness-less: the real guest linker starts `main_exe.c` (PIE on the stub libc); the host calls its `fx_run`, which does what bionic's `__libc_init` does after the start, `exit(main())`. main creates a thread of an explicit attr, joins it, then a thread that registers thread-exit destructors (`__cxa_thread_atexit_impl`, what a C++ `thread_local` compiles to), a key value and a cleanup handler and ends in `pthread_exit`, then one that pops a handler with execute and returns, registers two on the main thread, and returns. The guest's exit runs its `__cxa_finalize`, then NBS's `native_bridge_exit` stub, bound to the host's `exit`: this process ends there, and an `on_exit` handler reports.
//! Env (xtask qemu_linker.rs sets it; unset prints SKIP): ATL_NB_ARCH, ATL_ENGINE_SO, ATL_NB_BOOT, ATL_NB_MAINEXE, ATL_NB_LINKER, ATL_NB_VDSO.
//! Expected values come from main_exe.c, never from the engine: main returns `MAIN_STATUS` 0x2a when the thread round trip held, else the failing step 1..5 (6..9: the workers' exit work; 8 = not "BACK" at the pthread_exit worker's join, 9 = not "DEK" at the returning worker's; break `exit_skip_cleanup` = 8; 11 = not "FG" from the worker whose key destructor registers a thread-exit destructor late, which bionic leaks; 10 = a thread created detached whose `pthread_getattr_np` does not report PTHREAD_CREATE_DETACHED; 12 = `mallopt(M_PURGE, 0)` not 1, 13 = `mallopt` of an option scudo does not know not 0: on an LP64 guest the libc's allocator dispatch reaches the provider's `atl_bionic_mallopt`, on ILP32 the guest's own allocator, both scudo's answers).
//! Checks: (s) started, (c) thread churn before main (tests/common/churn.rs: 2000 `fx_join_one` threads give back every reserve block, heap and resident growth <= 2048 B/thread), (n) the resolver round (`fx_dns`: getaddrinfo walk + free, getnameinfo, gethostbyname/addr, gai_strerror, every field in the guest's own layout) answers 0 twice and leaves the engine's window count where it was ([`resolver`]), (k) host calls through down shells deliver the guest's prototype and a scoped handle ([`callbacks`]), (b) a data source's read fills a host buffer through a guest stand-in ([`reads`]), (e) the guest's exit reached the host's (the handler ran), (v) the status is 0x2a, (d) `fx_events` at the host's exit is [`EVENTS`] (each destructor and cleanup handler once; bionic pthread_exit.cpp order: thread_local destructors in reverse, then cleanup handlers, then key destructors), (l) the late registration (a key destructor's, after the thread-exit list ran) answered 0 without aborting and was counted once, (r) no host pointer refused to a 32-bit guest (`ILP32_REFUSED` = 0). Output `qemu-main: (x) ok` / `(x) FAIL <why>`; the process exits 0 when all pass.
//! A guest call to a trapped stub (break `main_exit_unbound`: no host side for `native_bridge_exit`; break `main_tls_dtor_unbound`: none for `native_bridge___cxa_thread_atexit_impl`) aborts naming it, so (e) never prints.
#![allow(clippy::print_stdout, reason = "test harness output is its verdict")]
#![allow(
    unsafe_code,
    reason = "calls the guest's fx_run through Guest::call and registers an on_exit handler"
)]

use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use atl_native_bridge::engine::{Config, Down, Guest, ILP32_REFUSED, RESERVED, qemu};
use object::{Object, ObjectSymbol};

#[path = "common/churn.rs"]
mod churn;
#[path = "common/provider.rs"]
mod provider;

/// main_exe.c `MAIN_STATUS`.
const MAIN_STATUS: i32 = 0x2a;
/// The churn's first worker argument (any value; main_exe.c `fx_join_one` answers arg + 1).
const JOIN_ARG: usize = 0x1000;

/// main_exe.c's ELF entry and its `fx_run`, `fx_join_one`, `fx_events` and `fx_dns` symbol values (the load bias is entry - e_entry).
static EXPECTED: OnceLock<(u64, u64, u64, u64, u64)> = OnceLock::new();
/// Check (n)'s result, read by the exit handler.
static DNS_OK: AtomicBool = AtomicBool::new(false);
/// The guest address of main_exe.c `fx_events` (symbol + load bias), set before fx_run; read by the exit handler.
static EVENTS_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// main_exe.c's thread-exit record at the host's exit: the pthread_exit worker's "BACK" and the returning worker's "DEK" (main checked both, status 8 / 9 otherwise), then the main thread's two destructors in reverse registration, once each: "nm".
const EVENTS: &[u8] = b"BACKDEKFGnm";
/// The atl-diag key of a thread-exit destructor registered after the thread's list was finalized (main_exe.c `late_dtor`: one, leaked as bionic leaks it; intercepts.rs `cxa_thread_atexit_impl`).
const LATE_KEY: (&str, &str) = (
    atl_diag::ANSWERED,
    "native-bridge.thread-exit-after-finalize",
);
/// Check (c)'s result, read by the exit handler.
static CHURN_OK: AtomicBool = AtomicBool::new(false);
/// Check (k)'s result, read by the exit handler.
static CB_OK: AtomicBool = AtomicBool::new(false);
/// main_exe.c `fx_cb`, `fx_cbh`, `fx_seen` symbol values.
static CB_SYMS: OnceLock<(u64, u64, u64)> = OnceLock::new();
/// Check (b)'s result, read by the exit handler.
static READ_OK: AtomicBool = AtomicBool::new(false);
/// main_exe.c `fx_read` symbol value.
static READ_SYM: OnceLock<u64> = OnceLock::new();
/// Check (k)'s arguments: a negative `int` (sign kept through r0), an `int64_t` whose halves differ (an AAPCS32 pair in the wrong order or slot shows), user data below 4 GiB (the guest's own pointer), and a host object above 4 GiB that must reach the guest as a handle.
const CB_ARGS: (i32, i64, usize, usize, usize) = (
    -7,
    0x1122_3344_5566_7788,
    0x1234_5678,
    0x7f00_dead_0000,
    0x0bad_cafe,
);
/// The handle type check (k)'s `Down::Handle` shell issues (a tag only, handles.rs).
const CB_HANDLE_TY: &str = "fx-callback-object";

unsafe extern "C" {
    /// glibc: runs at `exit` with its status, before the process ends.
    fn on_exit(f: extern "C" fn(i32, *mut c_void), arg: *mut c_void) -> i32;
}

fn guest_arch() -> qemu::Arch {
    std::env::var("ATL_NB_ARCH")
        .ok()
        .and_then(|a| qemu::Arch::of_isa(&a))
        .unwrap_or(qemu::Arch::Aarch64)
}

fn check(letter: char, result: Result<(), String>) -> bool {
    match &result {
        Ok(()) => println!("qemu-main: ({letter}) ok"),
        Err(why) => println!("qemu-main: ({letter}) FAIL {why}"),
    }
    let _ = std::io::stdout().flush();
    result.is_ok()
}

/// The host exit the guest's reached: the checks, then the process's own status (0 = all ok), replacing the guest's.
extern "C" fn at_exit(status: i32, _: *mut c_void) {
    let refused = ILP32_REFUSED.load(Ordering::Relaxed);
    println!("qemu-main: values status {status:#x} ilp32 refused {refused}");
    // exact `diag: total` lines (refused native-bridge.ilp32-* keys among them) for the gate's ILP32_REFUSED line (qemu_linker.rs `refused_line`)
    atl_diag::flush_totals();
    let mut ok = CHURN_OK.load(Ordering::Relaxed)
        && DNS_OK.load(Ordering::Relaxed)
        && CB_OK.load(Ordering::Relaxed)
        && READ_OK.load(Ordering::Relaxed);
    ok &= check('e', Ok(()));
    ok &= check(
        'v',
        if status == MAIN_STATUS {
            Ok(())
        } else {
            Err(format!(
                "exit status {status:#x}, expected {MAIN_STATUS:#x} (1..5: main_exe.c thread step that failed)"
            ))
        },
    );
    // glibc's exit runs the thread-exit destructors (__call_tls_dtors) before on_exit handlers, so the main thread's have run by now
    let at = EVENTS_AT.load(Ordering::Relaxed);
    // SAFETY: fx_events, a 16-byte guest array in this address space (guest addresses are host addresses), NUL-terminated by its spare byte.
    let events = unsafe { std::ffi::CStr::from_ptr(at as *const libc::c_char) }.to_bytes();
    ok &= check(
        'd',
        if events == EVENTS {
            Ok(())
        } else {
            Err(format!(
                "thread-exit destructors ran {:?}, expected {:?}",
                String::from_utf8_lossy(events),
                String::from_utf8_lossy(EVENTS)
            ))
        },
    );
    let late = atl_diag::counts()
        .into_iter()
        .find(|(o, a, _)| (o.as_str(), a.as_str()) == LATE_KEY)
        .map_or(0, |(_, _, n)| n);
    ok &= check(
        'l',
        if late == 1 {
            Ok(())
        } else {
            Err(format!(
                "{late} late thread-exit registrations counted, expected 1 (main_exe.c late_dtor)"
            ))
        },
    );
    ok &= check(
        'r',
        if refused == 0 {
            Ok(())
        } else {
            Err(format!("{refused} host pointers refused"))
        },
    );
    // SAFETY: ends the process at once; nothing after the guest's exit needs to run.
    unsafe { libc::_exit(i32::from(!ok)) }
}

/// Check (n): main_exe.c `fx_dns` answers 0 twice, and the engine's window count after the second equals the count before it (the first makes the once-per-process gai_strerror copy and this thread's hostent block, which the second replaces in place). Break `dns_keep_list`: freeaddrinfo keeps its block, the count grows by the round's two lists.
fn resolver(guest: &mut Guest, fx_dns: usize) -> Result<(), String> {
    // SAFETY: fx_dns() takes no arguments and answers a failure bit set.
    let first = unsafe { guest.call(fx_dns, 0, 0, 0) };
    let before = RESERVED.load(Ordering::Relaxed);
    // SAFETY: as above.
    let second = unsafe { guest.call(fx_dns, 0, 0, 0) };
    let after = RESERVED.load(Ordering::Relaxed);
    println!("qemu-main: values dns {first:#x} {second:#x} windows {before} -> {after}");
    if first != 0 || second != 0 {
        return Err(format!(
            "fx_dns answered {first:#x} then {second:#x} (main_exe.c / resolver.h bits)"
        ));
    }
    if after != before {
        return Err(format!(
            "window count {before} -> {after} across one resolver round (a guest copy not given back)"
        ));
    }
    Ok(())
}

/// Check (k): host calls through down shells (engine `Active::down`, what an NDK row hands the host for a guest callback, build.rs `ILP32_CALLBACKS`). `fx_cb(int, int64_t, void*)` with the guest's shorty `VIJL` gets [`CB_ARGS`] exactly (break `shorty_swap`: the first parameter's class flipped, red). `fx_cbh(obj, data)` through a `Down::Handle` shell twice: the guest sees a non-zero handle below 2^31, not the host address, a different one per call, and none stays live after the callback returns (choreographer.h: frame callback data valid only during the callback).
fn callbacks(bias: u64) -> Result<(), String> {
    let &(fx_cb, fx_cbh, fx_seen) = CB_SYMS.get().ok_or("no symbols")?;
    let seen = bias.wrapping_add(fx_seen) as *const u64;
    let read = |k: usize| {
        // SAFETY: main_exe.c fx_seen, five u64 in this address space (guest addresses are host addresses).
        unsafe { seen.add(k).read_volatile() }
    };
    let (a, b, p, obj, data) = CB_ARGS;
    let engine = atl_native_bridge::engine::active();
    let plain = engine.down(
        bias.wrapping_add(fx_cb) as usize,
        Down::Plain,
        Some(b"VIJL"),
    )?;
    // SAFETY: the down shell of fx_cb, called with its prototype.
    let f: extern "C" fn(i32, i64, usize) = unsafe { std::mem::transmute(plain) };
    f(a, b, p);
    let got = (read(0) as i64, read(1) as i64, read(2) as usize);
    println!(
        "qemu-main: values cb {:#x} {:#x} {:#x}",
        got.0, got.1, got.2
    );
    if got != (i64::from(a), b, p) {
        return Err(format!(
            "fx_cb got {got:#x?}, sent ({a}, {b:#x}, {p:#x}) (main_exe.c)"
        ));
    }
    let scoped = engine.down(
        bias.wrapping_add(fx_cbh) as usize,
        Down::Handle(CB_HANDLE_TY),
        Some(b"VLL"),
    )?;
    // SAFETY: the down shell of fx_cbh, called with its prototype.
    let g: extern "C" fn(usize, usize) = unsafe { std::mem::transmute(scoped) };
    let live = || {
        atl_native_bridge::engine::handles::live()
            .into_iter()
            .find(|(t, _)| *t == CB_HANDLE_TY)
            .map_or(0, |(_, n)| n)
    };
    let mut handles = Vec::new();
    for _ in 0..2 {
        g(obj, data);
        let (h, d) = (read(3), read(4) as usize);
        println!("qemu-main: values cbh {h:#x} {d:#x} live {}", live());
        if h == 0 || h >= 1 << 31 || h == obj as u64 & 0xffff_ffff || d != data {
            return Err(format!(
                "fx_cbh got ({h:#x}, {d:#x}) for host object {obj:#x}: expected a handle and {data:#x}"
            ));
        }
        if live() != 0 {
            return Err(format!(
                "{} callback handles live after the callback returned",
                live()
            ));
        }
        handles.push(h);
    }
    if handles[0] == handles[1] {
        return Err(format!(
            "the freed handle {:#x} was issued again unchanged",
            handles[0]
        ));
    }
    Ok(())
}

/// A down shell of `fx_read`, called as NdkMediaDataSource.cpp calls a data source's `readAt`.
type ReadAt = extern "C" fn(usize, i64, *mut u8, usize) -> isize;

/// The host buffer's size in check (b), and the sentinel around it.
const READ_LEN: usize = 16;
const SENTINEL: u8 = 0x5a;

/// One read of `READ_LEN` bytes from `offset` by mode `mode` (main_exe.c `fx_read`) into a sentinel-filled host buffer with a guard after it: the answer, and the buffer with its guard.
fn read_at(f: ReadAt, mode: usize, offset: i64) -> (isize, Vec<u8>) {
    let mut buffer = vec![SENTINEL; 2 * READ_LEN];
    let got = f(mode, offset, buffer.as_mut_ptr(), READ_LEN);
    (got, buffer)
}

/// The first `n` bytes `from`, `from + 1`, ..., then the sentinel.
fn expected(from: u8, n: usize) -> Vec<u8> {
    let mut v = vec![SENTINEL; 2 * READ_LEN];
    for (k, b) in v.iter_mut().enumerate().take(n) {
        *b = from.wrapping_add(k as u8);
    }
    v
}

/// Check (b): an `AMediaDataSourceReadAt` through a `Down::ReadAt` shell (what `AMediaDataSource_setReadAt` hands the host), the host buffer in host memory: the guest's bytes arrive whether it stores them or a syscall writes them; only the bytes it answers for, never more than the buffer; 0 and -1 copy nothing and arrive as sent; a 64-bit offset arrives whole; two threads at once get their own bytes; every stand-in buffer is given back.
fn reads(bias: u64) -> Result<(), String> {
    let &fx_read = READ_SYM.get().ok_or("no symbol")?;
    let engine = atl_native_bridge::engine::active();
    let shell = engine.down(
        bias.wrapping_add(fx_read) as usize,
        Down::ReadAt,
        Some(b"NLJLU"),
    )?;
    // SAFETY: the down shell of fx_read, called with its prototype.
    let f: ReadAt = unsafe { std::mem::transmute(shell) };
    // (mode, offset, answer, first byte, bytes copied)
    let cases: [(usize, i64, isize, u8, usize); 6] = [
        // 0x1_0000_0007: a byte pattern from the low half, which a truncated offset would share, so the syscall case below carries the other check
        (0, 0x1_0000_0007, 16, 7, 16),
        (1, 5, 16, 5, 16),
        (2, 40, 3, 40, 3),
        (3, 0, 0, 0, 0),
        (4, 0, -1, 0, 0),
        (5, 100, 26, 100, 16),
    ];
    // the first call on a thread makes its guest record (windows of its own): count from after it
    read_at(f, 3, 0);
    let windows = RESERVED.load(Ordering::Relaxed);
    for (mode, offset, answer, first, copied) in cases {
        let (got, buffer) = read_at(f, mode, offset);
        println!("qemu-main: values read mode {mode} answered {got}");
        if got != answer || buffer != expected(first, copied) {
            return Err(format!(
                "mode {mode}: answered {got} (expected {answer}), buffer {buffer:02x?}"
            ));
        }
    }
    // a read past the end of the 64-byte file: the syscall's own 0
    let (got, buffer) = read_at(f, 1, 0x1_0000_0000);
    if got != 0 || buffer != expected(0, 0) {
        return Err(format!(
            "a pread at offset 2^32 answered {got}, expected 0 (the offset's high half lost?)"
        ));
    }
    let after = RESERVED.load(Ordering::Relaxed);
    if after != windows {
        return Err(format!(
            "window count {windows} -> {after} across the reads"
        ));
    }
    let bad = std::thread::scope(|s| {
        [10u8, 200]
            .map(|first| {
                s.spawn(move || {
                    (0..200)
                        .filter(|_| {
                            let (got, buffer) = read_at(f, 0, i64::from(first));
                            got != 16 || buffer != expected(first, 16)
                        })
                        .count()
                })
            })
            .map(|t| t.join().unwrap_or(200))
    });
    if bad != [0, 0] {
        return Err(format!(
            "two threads at once: {bad:?} of 200 reads wrong each"
        ));
    }
    Ok(())
}

fn started(r: Result<Guest, String>) -> u64 {
    let Some(&(e_entry, fx_run, fx_join_one, fx_events, fx_dns)) = EXPECTED.get() else {
        return 2;
    };
    let mut guest = match r {
        Ok(g) => g,
        Err(e) => {
            check('s', Err(e));
            return 1;
        }
    };
    check('s', Ok(()));
    let bias = (guest.exe_entry as u64).wrapping_sub(e_entry);
    let run = bias.wrapping_add(fx_run) as usize;
    let join_one = bias.wrapping_add(fx_join_one) as usize;
    EVENTS_AT.store(bias.wrapping_add(fx_events) as usize, Ordering::Relaxed);
    // the churn before main: a failure here is printed, and the process status reports it (`CHURN_OK`)
    let c = check(
        'c',
        churn::churn(&mut guest, "qemu-main", |guest, k| {
            let arg = JOIN_ARG + k;
            // SAFETY: fx_join_one(arg) creates one guest thread and joins it.
            let got = unsafe { guest.call(join_one, arg, 0, 0) };
            if got == arg + 1 {
                Ok(())
            } else {
                Err(format!("thread {k}: fx_join_one({arg:#x}) = {got:#x}"))
            }
        }),
    );
    CHURN_OK.store(c, Ordering::Relaxed);
    CB_OK.store(check('k', callbacks(bias)), Ordering::Relaxed);
    READ_OK.store(check('b', reads(bias)), Ordering::Relaxed);
    let n = check(
        'n',
        resolver(&mut guest, bias.wrapping_add(fx_dns) as usize),
    );
    DNS_OK.store(n, Ordering::Relaxed);
    // SAFETY: registers a handler of the right signature; arg unused.
    unsafe { on_exit(at_exit, std::ptr::null_mut()) };
    // SAFETY: `run` is the executable's fx_run (no arguments, never returns: it exits).
    unsafe { guest.call(run, 0, 0, 0) };
    println!("qemu-main: (e) FAIL the guest's exit returned");
    1
}

fn main() -> ExitCode {
    let vars = [
        "ATL_ENGINE_SO",
        "ATL_NB_BOOT",
        "ATL_NB_MAINEXE",
        "ATL_NB_LINKER",
        "ATL_NB_VDSO",
    ]
    .map(|k| std::env::var_os(k).map(PathBuf::from));
    let [Some(so), Some(boot), Some(exe), Some(linker), Some(vdso)] = vars else {
        println!(
            "qemu-main: SKIP (ATL_ENGINE_SO / ATL_NB_BOOT / ATL_NB_MAINEXE / ATL_NB_LINKER / ATL_NB_VDSO unset)"
        );
        return ExitCode::SUCCESS;
    };
    let expected = std::fs::read(&exe)
        .map_err(|e| e.to_string())
        .and_then(|bytes| {
            let elf = object::File::parse(&*bytes).map_err(|e| e.to_string())?;
            let sym = |want: &str| {
                elf.symbols()
                    .find(|s| s.name().is_ok_and(|n| n == want))
                    .map(|s| s.address())
                    .ok_or(format!("no symbol {want}"))
            };
            Ok((
                elf.entry(),
                sym("fx_run")?,
                sym("fx_join_one")?,
                sym("fx_events")?,
                sym("fx_dns")?,
            ))
            .and_then(|x| {
                let _ = CB_SYMS.set((sym("fx_cb")?, sym("fx_cbh")?, sym("fx_seen")?));
                let _ = READ_SYM.set(sym("fx_read")?);
                Ok(x)
            })
        });
    match expected {
        Ok(x) => {
            let _ = EXPECTED.set(x);
        }
        Err(e) => {
            println!("qemu-main: FAIL fixture {}: {e}", exe.display());
            return ExitCode::from(2);
        }
    }
    // the NB directory: <nb>/native_bridge_guest_linker/linker{64,}; the stub libc beside it
    let nb = linker
        .parent()
        .and_then(std::path::Path::parent)
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let cfg = Config {
        linker,
        vdso,
        exe,
        library_path: vec![
            nb.join("libnative_bridge_guest_libc"),
            nb.join("libdl"),
            nb.join("ld-android"),
            nb.join("libm"),
        ],
    };
    if let Err(e) = provider::load_provider(&nb) {
        println!("qemu-main: FAIL {e}");
        return ExitCode::from(2);
    }
    let r = qemu::run(guest_arch(), &so, &boot, cfg, started);
    println!("qemu-main: FAIL QEMU main returned {r:?}");
    ExitCode::from(2)
}
