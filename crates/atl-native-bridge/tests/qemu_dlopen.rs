// SPDX-License-Identifier: AGPL-3.0-or-later
//! Q4-5 gate (QEMU bridge plan Q4-5), harness-less: the guest's dlopen path under QEMU. The real arm64 guest linker starts the main executable (`dl_exe.c`, PIE with DT_NEEDED on libc.so and libdl.so); `libc.so` resolves to the stub libc, whose constructor intercepts its stubs. After the start the host calls the executable's functions through the crossing: its `dlopen("libfix.so")` loads a guest library whose DT_NEEDED is `libdep.so`, and `fix_value()` runs through both.
//! Env (xtask qemu_linker.rs sets it; unset prints SKIP): ATL_ENGINE_SO (the engine `.so`), ATL_NB_BOOT (the engine boot executable, crates/atl-qemu-boot), ATL_NB_DLEXE (dl_exe.c, PIE), ATL_NB_DLLIBS (the directory holding libfix.so and libdep.so; break `skip_reloc` passes a copy of libdep.so with DT_ANDROID_RELRSZ zeroed, so its RELATIVE relocations are not applied), ATL_NB_LINKER, ATL_NB_VDSO (the arm64 NB images, `<nb>/libnative_bridge_guest_libc` among the guest library directories).
//! Expected values come from the fixtures' C source, never from the engine: libdep.c `table[1]` = 0x51a2 (dep_value, through the RELATIVE relocation of `self_addr`); libfix.c fix_ctor = dep_value() = 0x51a2 (run by the constructor after libdep's), fix_value() = dep_value() + 0x10 = 0x51b2. The function addresses come from the executable's ELF symbol table (`object`) plus the load bias (entry - e_entry).
//! Checks: (s) started, (i) the stub libc intercepted at least one stub (vdso BOUND > 0), (m) the guest's malloc(64) answered a block -- on a 32-bit guest below 4 GiB with no host pointer refused (`ILP32_REFUSED` = 0) --,(f) the flag the bridge passes is RTLD_NOW of this guest's width (dlfcn.h), (d) dlopen returned a handle, (y) dlsym found fix_value and fix_ctor_value, (c) libfix's constructor saw 0x51a2, (v) fix_value() = 0x51b2.
//! Output: `qemu-dlopen: (x) ok` per check, `(x) FAIL <why>` otherwise; exit 0 when all pass. A start error prints `qemu-dlopen: (s) FAIL <error>`.
//! With ATL_NB_NS set (xtask `--namespace`) the same start runs the linker namespace probe instead (qemu_dlopen/namespace.rs: checks, `qemu-ns:` lines, ATL_NB_DLLIBS layout). Its ATL_NB_ARCH may also name the host ISA: the identity engine, without ATL_ENGINE_SO / ATL_NB_BOOT.
#![allow(clippy::print_stdout, reason = "test harness output is its verdict")]
#![allow(
    unsafe_code,
    reason = "calls the guest's functions through Guest::call and reads the guest's dlerror string at its identity address"
)]

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use atl_native_bridge::engine::dlfcn::Dlfcn;
use atl_native_bridge::engine::{self, Active, Config, Guest, ILP32_REFUSED, qemu, vdso};
use object::{Object, ObjectSymbol};

mod common;

#[path = "qemu_dlopen/namespace.rs"]
mod namespace;

/// The dl_exe.c functions the host calls, in the order `SYMBOLS` lists them.
const SYMBOLS: [&str; 5] = [
    "fx_open",
    "fx_fix_value",
    "fx_fix_ctor_value",
    "fx_dlerror",
    "fx_malloc",
];
/// libdep.c `table[1]`, the value dep_value() returns when its RELATIVE relocation was applied.
const DEP_VALUE: u64 = 0x51a2;
/// libfix.c `fix_value() = dep_value() + 0x10`.
const FIX_OFFSET: u64 = 0x10;

/// What the checks compare against: the executable's entry and the addresses of its functions, relative to its load bias.
struct Expected {
    e_entry: u64,
    /// Symbol values, in `SYMBOLS` then [`namespace::SYMBOLS`] order.
    values: Vec<u64>,
}
static EXPECTED: OnceLock<Expected> = OnceLock::new();

/// A namespace probe run (ATL_NB_NS).
struct Namespace {
    mode: namespace::Mode,
    pointer_bits: u32,
    exe: PathBuf,
    libs: PathBuf,
}
static NAMESPACE: OnceLock<Namespace> = OnceLock::new();

/// The guest arch the harness drives: `ATL_NB_ARCH` (an arches.toml ISA, xtask `--arch`), arm64 when unset.
fn guest_arch() -> qemu::Arch {
    std::env::var("ATL_NB_ARCH")
        .ok()
        .and_then(|a| qemu::Arch::of_isa(&a))
        .unwrap_or(qemu::Arch::Aarch64)
}

fn check(letter: char, result: Result<(), String>) -> bool {
    match result {
        Ok(()) => {
            println!("qemu-dlopen: ({letter}) ok");
            true
        }
        Err(why) => {
            println!("qemu-dlopen: ({letter}) FAIL {why}");
            false
        }
    }
}

fn expected(exe: &Path) -> Result<Expected, String> {
    let bytes = std::fs::read(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    let elf = object::File::parse(&*bytes).map_err(|e| e.to_string())?;
    let mut values = Vec::new();
    for want in SYMBOLS.into_iter().chain(namespace::SYMBOLS) {
        let sym = elf
            .symbols()
            .find(|s| s.name().is_ok_and(|n| n == want))
            .ok_or_else(|| format!("{}: no symbol {want}", exe.display()))?;
        values.push(sym.address());
    }
    Ok(Expected {
        e_entry: elf.entry(),
        values,
    })
}

/// The guest's NUL-terminated `dlerror()` text, or the empty string. Read at its identity address (guest allocations are host addresses).
fn dl_error(guest: &mut Guest, dlerror: usize) -> String {
    // SAFETY: `dlerror` is the executable's `fx_dlerror` (no arguments); the string it returns lives in the linker's allocator, at an identity address the host reads.
    let p = unsafe { guest.call(dlerror, 0, 0, 0) };
    if p == 0 {
        return String::new();
    }
    // SAFETY: `p` is the NUL-terminated message dlerror returned (see above).
    unsafe { CStr::from_ptr(p as *const c_char) }
        .to_string_lossy()
        .into_owned()
}

/// (f) The flag the bridge passes to every guest dlopen is bionic's `RTLD_NOW` for this guest's width (`libc/include/dlfcn.h`): 0x0 on LP32 (the `!__LP64__` block, lines 211-220, where 0x2 is RTLD_GLOBAL), 0x2 on LP64 (line 191). The expected values are the header's, not `Dlfcn::for_bits`'s.
fn flag_value(pointer_bits: u32) -> Result<(), String> {
    let want = if pointer_bits == 32 { 0x0 } else { 0x2 };
    let got = Dlfcn::for_bits(pointer_bits).rtld_now;
    if got == want {
        return Ok(());
    }
    Err(format!(
        "RTLD_NOW {got:#x} for a {pointer_bits}-bit guest, dlfcn.h gives {want:#x}"
    ))
}

#[path = "common/provider.rs"]
mod provider;
use provider::load_provider;

/// BOOT's continuation: the started guest (or its error) against the expected values. The answer is the boot executable's exit status.
fn started(r: Result<Guest, String>) -> u64 {
    let Some(x) = EXPECTED.get() else {
        return 2;
    };
    let mut guest = match r {
        Ok(g) => g,
        Err(e) => {
            println!("qemu-dlopen: (s) FAIL {e}");
            return 1;
        }
    };
    let bias = (guest.exe_entry as u64).wrapping_sub(x.e_entry);
    let addr = |i: usize| bias.wrapping_add(x.values[i]) as usize;
    if let Some(ns) = NAMESPACE.get() {
        let active = engine::active();
        let route = match active {
            Active::Qemu(_) => "qemu",
            #[allow(unreachable_patterns, reason = "a core without the identity engine")]
            _ => "identity",
        };
        println!("qemu-ns: route {route} {}", active.guest_isa());
        println!("qemu-ns: (s) ok");
        let first = SYMBOLS.len();
        let helpers = namespace::Helpers {
            alloc: addr(first),
            extinfo: addr(first + 1),
            errno: addr(first + 2),
        };
        let ok = namespace::run(guest, helpers, ns.mode, ns.pointer_bits, &ns.exe, &ns.libs);
        return u64::from(!ok);
    }
    println!("qemu-dlopen: (s) ok");
    let (open, fix_value, ctor_value, dlerror, malloc) =
        (addr(0), addr(1), addr(2), addr(3), addr(4));
    let bound = vdso::BOUND.load(Ordering::Relaxed);
    let unbound = vdso::UNBOUND.load(Ordering::Relaxed);

    // SAFETY: `malloc` is the executable's fx_malloc (no arguments): malloc(64) on the guest.
    let block = unsafe { guest.call(malloc, 0, 0, 0) } as u64;
    // SAFETY: `open` is the executable's fx_open (no arguments): dlopen("libfix.so", RTLD_NOW) on the guest.
    let handle = unsafe { guest.call(open, 0, 0, 0) };
    let refused = ILP32_REFUSED.load(Ordering::Relaxed);
    let mut ok = true;
    ok &= check(
        'i',
        if bound > 0 {
            Ok(())
        } else {
            Err("no stub intercepted: the stub libc's constructor did not run".into())
        },
    );
    // a 32-bit guest's heap is its own allocator's (NBS patch 0012), below 4 GiB, and no host pointer result was refused on the way (dispatch.rs `ilp32_narrow`); an aarch64 guest's block may be the host's
    let wide = guest_arch().pointer_bits() == 64;
    ok &= check(
        'm',
        if block != 0 && (wide || block <= u64::from(u32::MAX)) && refused == 0 {
            Ok(())
        } else {
            Err(format!(
                "malloc(64) = {block:#x}, host pointers refused {refused}"
            ))
        },
    );
    ok &= check('f', flag_value(guest_arch().pointer_bits()));
    ok &= check(
        'd',
        if handle != 0 {
            Ok(())
        } else {
            Err(format!(
                "dlopen(libfix.so) returned NULL: {}",
                dl_error(&mut guest, dlerror)
            ))
        },
    );
    // SAFETY: `fix_value` and `ctor_value` are the executable's dlsym helpers, called with the handle dlopen returned (or 0, which dlsym answers with NULL).
    let (fix_fn, ctor_fn) = unsafe {
        (
            guest.call(fix_value, handle, 0, 0),
            guest.call(ctor_value, handle, 0, 0),
        )
    };
    ok &= check(
        'y',
        if fix_fn != 0 && ctor_fn != 0 {
            Ok(())
        } else {
            Err(format!(
                "dlsym: fix_value {fix_fn:#x}, fix_ctor_value {ctor_fn:#x}: {}",
                dl_error(&mut guest, dlerror)
            ))
        },
    );
    let (ctor, value) = if fix_fn != 0 && ctor_fn != 0 {
        // SAFETY: both are the guest's own functions of libfix.so (no arguments), returned by dlsym above.
        unsafe {
            (
                guest.call(ctor_fn, 0, 0, 0) as u64,
                guest.call(fix_fn, 0, 0, 0) as u64,
            )
        }
    } else {
        (0, 0)
    };
    println!(
        "qemu-dlopen: values handle {handle:#x} ctor {ctor:#x} value {value:#x} malloc {block:#x} stubs bound {bound} unbound {unbound} ilp32 refused {refused}"
    );
    // exact `diag: total` lines (refused native-bridge.ilp32-* keys among them) for the gate's ILP32_REFUSED line (qemu_linker.rs `refused_line`)
    atl_diag::flush_totals();
    ok &= check(
        'c',
        if ctor == DEP_VALUE {
            Ok(())
        } else {
            Err(format!(
                "fix_ctor {ctor:#x}, expected {DEP_VALUE:#x} (libdep's relocated value)"
            ))
        },
    );
    ok &= check(
        'v',
        if value == DEP_VALUE + FIX_OFFSET {
            Ok(())
        } else {
            Err(format!(
                "fix_value() {value:#x}, expected {:#x}",
                DEP_VALUE + FIX_OFFSET
            ))
        },
    );
    u64::from(!ok)
}

fn main() -> ExitCode {
    let var = |k| std::env::var_os(k).map(PathBuf::from);
    let mode = match std::env::var("ATL_NB_NS") {
        Ok(s) => match namespace::Mode::parse(&s) {
            Some(m) => Some(m),
            None => {
                println!("qemu-dlopen: FAIL ATL_NB_NS={s}: not a mode");
                return ExitCode::from(2);
            }
        },
        Err(_) => None,
    };
    let isa = std::env::var("ATL_NB_ARCH").ok();
    // the namespace probe's identity route boots no engine library
    let identity = mode.is_some() && isa.as_deref() == Some(std::env::consts::ARCH);
    let engine = ["ATL_ENGINE_SO", "ATL_NB_BOOT"].map(var);
    let vars = [
        "ATL_NB_DLEXE",
        "ATL_NB_DLLIBS",
        "ATL_NB_LINKER",
        "ATL_NB_VDSO",
    ]
    .map(var);
    let ([Some(exe), Some(dllibs), Some(linker), Some(vdso_path)], true) =
        (vars, identity || engine.iter().all(Option::is_some))
    else {
        println!(
            "qemu-dlopen: SKIP (ATL_ENGINE_SO / ATL_NB_BOOT / ATL_NB_DLEXE / ATL_NB_DLLIBS / ATL_NB_LINKER / ATL_NB_VDSO unset)"
        );
        return ExitCode::SUCCESS;
    };
    match expected(&exe) {
        Ok(x) => {
            let _ = EXPECTED.set(x);
        }
        Err(e) => {
            println!("qemu-dlopen: FAIL fixture: {e}");
            return ExitCode::from(2);
        }
    }
    // the NB directory: the linker is at <nb>/native_bridge_guest_linker/linker{64,}; the stub libc, libdl, ld-android and libm sit beside it
    let nb = linker
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    // what the default namespace searches before the guest libraries: the fixtures, except in a scoped run, where only the created namespaces may find them
    let mut library_path = match mode {
        None => vec![dllibs.clone()],
        Some(namespace::Mode::Default) => namespace::DIRS.map(|d| dllibs.join(d)).to_vec(),
        Some(namespace::Mode::Scoped) => Vec::new(),
    };
    library_path
        .extend(["libnative_bridge_guest_libc", "libdl", "ld-android", "libm"].map(|d| nb.join(d)));
    if let Some(mode) = mode {
        let pointer_bits = match &isa {
            Some(a) if !identity => qemu::Arch::of_isa(a).map(qemu::Arch::pointer_bits),
            Some(_) => Some(usize::BITS),
            None => None,
        };
        let Some(pointer_bits) = pointer_bits else {
            println!(
                "qemu-dlopen: FAIL ATL_NB_ARCH={isa:?}: the namespace probe needs a guest ISA"
            );
            return ExitCode::from(2);
        };
        let _ = NAMESPACE.set(Namespace {
            mode,
            pointer_bits,
            exe: exe.clone(),
            libs: dllibs,
        });
    }
    let cfg = Config {
        linker,
        vdso: vdso_path,
        exe,
        library_path,
    };
    if let Err(e) = load_provider(&nb) {
        println!("qemu-dlopen: FAIL {e}");
        return ExitCode::from(2);
    }
    if identity {
        let guest = engine::select(isa.as_deref()).and_then(|_| Guest::start(&cfg));
        return ExitCode::from(u8::try_from(started(guest)).unwrap_or(u8::MAX));
    }
    let [Some(so), Some(boot)] = engine else {
        return ExitCode::from(2);
    };
    let r = qemu::run(guest_arch(), &so, &boot, cfg, started);
    println!("qemu-dlopen: FAIL QEMU main returned {r:?}");
    ExitCode::from(2)
}
