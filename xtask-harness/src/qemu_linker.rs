// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test qemu-linker`: the QEMU crossing on the real arm64 NB images, three harnesses, each plain then with each of its breaks (QEMU bridge plan Q4-3, Q4-4, Q4-5).
//!
//! Library: the engine `.so` (`qemu_spike::engine_so_file`, QEMU bridge plan Q5-1b), which the core dlopens through its C ABI; the rlib route is retired. Fixtures in `xtask-harness/testdata/qemu-linker/`, built by the NDK clang: `fixture.c` (static, Q4-3), `exe.c` (PIE without libc, the main executable the guest linker loads), `dl_exe.c` (PIE with DT_NEEDED on libc.so and libdl.so, the Q4-5 dlopen executable), `libdep.c` and `libfix.c` (the Q4-5 dlopen'd pair: libfix.so's DT_NEEDED is libdep.so). Boot: the engine boot executable (`qemu::boot_exe`, crates/atl-qemu-boot).
//! Images: `--nb <dir>` is the arm64 NB out dir (`<out>/nb-graph-arm64/nb/arm64`, from `xtask native --host x86_64 --native-bridge arm64 nb:libc nb:native_bridge_guest_linker nb:libnative_bridge_vdso nb:libnative_bridge_guest_libc nb:libdl nb:libm nb:ld-android`): `native_bridge_guest_linker/linker64`, `libnative_bridge_vdso/libnative_bridge_vdso.so`, and the guest library directories `libnative_bridge_guest_libc`, `libdl`, `libm`, `ld-android` that the Q4-5 harness puts on the guest's library path.
//! Harnesses: `cargo test -p atl-native-bridge --test <name>` (each selects the QEMU engine itself), harness-less; each header lists its env and checks.
//! - `qemu_linker` (Q4-3 placement): checks p, r, t, a, s. Breaks (feature `break-<name>`): `qe_site` (the vdso's placeholder search fails closed on call_guest), `qe_nomap` (no page registered: a fetch from a placed site faults), `qe_id` (a binding trap calls its neighbour's host function).
//! - `qemu_start` (Q4-4 linker init): checks s (started), e (entry), t (static TLS), h (get_host_pthread), g (GS base). Breaks: `qe_no_tls` (the static-TLS hook unpatched: the linker's `bl` branches to 0). `qe_guest_base` is retired (Q5-1b): the engine's command line is `-B 0` and the C ABI has no base argument, so there is no nonzero-base run to refuse. The AT_RANDOM break (plan Q4-4 (b)) was never wired: it did not abort (Q4-5 log).
//! - `qemu_dlopen` (Q4-5 guest dlopen): checks s (started), i (the stub libc intercepted stubs), f (the flag the bridge passes is RTLD_NOW of the guest's width), d (dlopen returned a handle), y (dlsym found both functions), c (libfix's constructor saw libdep's relocated value), v (fix_value()). Break: `skip_reloc` (harness-level: the run's libdep.so has DT_ANDROID_RELRSZ zeroed, so its packed RELATIVE relocations are not applied; no product cfg). The AT_RANDOM break was dropped: nothing on this path aborts without AT_RANDOM.
//! - `qemu_main` (phase4-32bit P4b guest main): `main_exe.c`'s main creates and joins a thread, then one that registers thread-exit destructors (`__cxa_thread_atexit_impl`), a key value and a cleanup handler and ends in `pthread_exit`, then one that pops a handler with execute and returns, registers two on the main thread, returns; the guest's exit ends the process through NBS `native_bridge_exit` -> host `exit`. Checks s (started), c (churn), k (host calls through down shells: `fx_cb(int, int64_t, void*)` gets its arguments, a `Down::Handle` callback sees a scoped handle), b (`Down::ReadAt`: a guest `AMediaDataSourceReadAt` fills a host buffer by stores and by a pread; short, empty, error and over-long answers; two threads), n (resolver round in the guest's layout, window count unchanged), e (the host exit ran), v (main's status), d (thread-exit destructors and cleanup handlers once each, bionic's order), r (no host pointer refused). Breaks: `shorty_swap` (the down call's third parameter class flipped: k red), `main_exit_unbound` (the exit stub unprototyped on ILP32, unbound on LP64: the guest's exit traps naming it), `main_tls_dtor_unbound` (no host side for `native_bridge___cxa_thread_atexit_impl`: the worker's registration traps naming it), `dns_keep_list` (freeaddrinfo keeps the list's window block: n red), `exit_skip_cleanup` (thread.rs `run_cleanup` skipped: status 8, v and d red).
//! - `qemu_staged` (Q6-5 staging): the engine `.so` and the boot executable placed as a test image places them (atld_run.rs `qemu_engine_files`) into a stage root; the harness runs in a stage (xtask tree.rs `Stage`) whose `/system` is that root's, and `engine::select` boots from the installed paths, no override. Check b (booted). Break: `no_boot_exe` (harness-level: the stage without the boot executable).
//!
//! Pass: every check prints ok and the run exits 0; each break must turn its run red. Output: `<out>/qemu/<target>-linux-user-pic/qemu-linker/`, one log per run.
//!
//! `--namespace` (linker-namespaces plan LN4b) runs only the linker namespace probe instead, `qemu_dlopen` with ATL_NB_NS (checks in tests/qemu_dlopen/namespace.rs): `--arch` x86_64 on the identity engine (`--nb <out>/nb/x86_64`, logs in `<out>/qemu-linker-ns/x86_64/`), arm64 / arm under QEMU (output as above). Fixtures `ns_lib.c`, one DSO per role, their DT_NEEDED and placement checked before any run. Baseline `default_namespace` (the fixtures in the default namespace, loaded through `__loader_dlopen`): the controls (s r p o m) must pass, the denial rows (x a d) must fail because their library loaded, and (k) because the constructor set the marker.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};
use object::{Object, ObjectSection};

use crate::atld_run;
use crate::ndk::NdkTarget;
use crate::qemu::{self, GUEST_API};
use crate::qemu_spike;
use crate::tree::{Mount, Stage};
use crate::unit_use::{self, Echo, Units};
use crate::verdict::{Failure, Verdict};

const TESTDATA: &str = "xtask-harness/testdata/qemu-linker";
const PACKAGE: &str = "atl-native-bridge";
/// Per harness run. A run that outlives it hangs (a guest fault QEMU does not end) and counts as failed.
const RUN_TIMEOUT_SECS: u32 = 240;
/// Harness-level break (no product cfg): the run's libdep.so has DT_ANDROID_RELRSZ zeroed, so its RELATIVE relocations are not applied.
const SKIP_RELOC: &str = "skip_reloc";

/// One harness: its cargo test, the prefix and letters of its check lines, its breaks.
pub(crate) struct Harness {
    pub(crate) test: &'static str,
    pub(crate) prefix: &'static str,
    pub(crate) checks: &'static [&'static str],
    pub(crate) breaks: &'static [&'static str],
}

const HARNESSES: [Harness; 4] = [
    Harness {
        test: "qemu_linker",
        prefix: "qemu-linker",
        checks: &["p", "r", "t", "a", "s"],
        breaks: &["qe_site", "qe_nomap", "qe_id"],
    },
    Harness {
        test: "qemu_start",
        prefix: "qemu-start",
        checks: &["s", "e", "t", "h", "g"],
        breaks: &["qe_no_tls"],
    },
    Harness {
        test: "qemu_dlopen",
        prefix: "qemu-dlopen",
        checks: &["s", "i", "m", "f", "d", "y", "c", "v"],
        breaks: &[SKIP_RELOC],
    },
    Harness {
        test: "qemu_main",
        prefix: "qemu-main",
        checks: &["s", "c", "k", "b", "n", "e", "v", "d", "l", "r"],
        breaks: &[
            "shorty_swap",
            "main_exit_unbound",
            "main_tls_dtor_unbound",
            "dns_keep_list",
            "exit_skip_cleanup",
        ],
    },
];

#[derive(clap::Args)]
pub struct Args {
    /// arches.toml guest row whose `qemu_target` is driven: arm64 (all harnesses) or arm (the linker start and dlopen harnesses; `--nb` then the arm NB out dir, linker `linker`). With `--namespace` also x86_64, the host's own ISA on the identity engine.
    #[arg(long, default_value = qemu::DEFAULT_ARCH)]
    pub arch: String,
    /// Only the linker namespace probe and its baseline.
    #[arg(long)]
    pub namespace: bool,
    /// Only the bridge's namespace callbacks (LN5, LN6-2): libnativeloader's sequence through `NativeBridgeItf` on the cdylib, the guest closure staged at its installed paths; the exempt-list and baseline runs, then the generated-graph run and its `abi_swap` break. The graph runs need a second guest's linker config in the build dir (`xtask native --native-bridge <arch>`).
    #[arg(long)]
    pub callbacks: bool,
    /// Out dir (default: as for `xtask qemu`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// The arm64 NB out dir (`<out>/nb-graph-arm64/nb/arm64`): holds `native_bridge_guest_linker/linker64`, `libnative_bridge_vdso/libnative_bridge_vdso.so`, and the guest libraries `libnative_bridge_guest_libc`, `libdl`, `libm`, `ld-android`.
    #[arg(long)]
    pub nb: PathBuf,
    /// Only the plain runs, no breaks.
    #[arg(long)]
    pub no_breaks: bool,
}

/// arches.toml `pointer_bits` of guest `arch`.
fn pointer_bits(root: &Path, arch: &str) -> Result<u32> {
    crate::arches::load(root)?
        .iter()
        .find(|(isa, _)| **isa == arch)
        .map(|(_, a)| a.pointer_bits)
        .with_context(|| format!("arches.toml has no row {arch}"))
}

/// The guest linker and vdso of the NB out dir `nb`; fails unless they and the stub libc are there.
fn nb_images(nb: &Path, bits: u32) -> Result<(PathBuf, PathBuf)> {
    let linker = nb.join(format!(
        "native_bridge_guest_linker/{}",
        atl_android_paths::native_bridge_exes(bits).0
    ));
    let vdso = nb.join("libnative_bridge_vdso/libnative_bridge_vdso.so");
    let stub_libc = nb.join("libnative_bridge_guest_libc/libc.so");
    ensure!(
        linker.is_file() && vdso.is_file() && stub_libc.is_file(),
        "missing {}, {} or {}: build that guest's NB first (nb:libnative_bridge_guest_libc among its goals)",
        linker.display(),
        vdso.display(),
        stub_libc.display()
    );
    Ok((linker, vdso))
}

/// `dl_exe.c` for the guest, against the pinned bionic `<android/dlext.h>`.
fn dl_exe_build(root: &Path, target: &NdkTarget, bin: &Path) -> Result<PathBuf> {
    let header = atl_layout::Layout::of(root)?
        .locate(Path::new("aosp/bionic/libc/include/android/dlext.h"))
        .dir;
    let define = format!("-DATL_DLEXT_H=\"{}\"", header.display());
    guest_build(
        root,
        target,
        "dl_exe",
        bin,
        &["-fPIE", "-pie", define.as_str()],
        &["-ldl"],
    )
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.namespace {
        return namespace(root, args);
    }
    if args.callbacks {
        return callbacks(root, args);
    }
    let b = qemu::plan(root, &args.arch, args.out.as_deref(), true)?;
    qemu::objects(root, &b)?;
    let dir = b.dir.join("qemu-linker");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let so = qemu_spike::engine_so_file(root, &b, &dir.join("engine"))?;
    let bits = pointer_bits(root, &args.arch)?;
    // a 32-bit guest (phase4-32bit P4a/P4b) runs the linker start and the dlopen harness: the placement harness checks aarch64 words; the staged boot goes through `engine::select`, which refuses arm until P5
    let wide = bits == 64;
    let (linker, vdso) = nb_images(&args.nb, bits)?;
    let ndk = crate::ndk::default_ndk(root)?;
    let target = NdkTarget::new(root, &ndk, &b.arch, GUEST_API)?;
    // the placement fixture is aarch64 asm: built for the placement harness only
    let fixture = if wide {
        guest_build(
            root,
            &target,
            "fixture",
            &dir.join("fixture"),
            &["-static"],
            &[],
        )?
    } else {
        PathBuf::new()
    };
    let boot = qemu::boot_exe(root, &b, &dir)?;
    let exe = guest_build(
        root,
        &target,
        "exe",
        &dir.join("exe"),
        &["-nostdlib", "-fPIE", "-pie"],
        &[],
    )?;
    let dl_exe = dl_exe_build(root, &target, &dir.join("dl_exe"))?;
    let main_exe = guest_build(
        root,
        &target,
        "main_exe",
        &dir.join("main_exe"),
        &["-fPIE", "-pie"],
        &[],
    )?;
    // the dlopen pair: the plain run loads libdep.so from `plain`; break skip_reloc loads a copy with its RELATIVE relocations removed from `skipped`
    let plain = dir.join("dlopen-libs");
    let skipped = dir.join("dlopen-libs-skip-reloc");
    for d in [&plain, &skipped] {
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    let libdep = guest_build(
        root,
        &target,
        "libdep",
        &plain.join("libdep.so"),
        &["-shared", "-fPIC", "-nostdlib", "-Wl,-soname,libdep.so"],
        &[],
    )?;
    let link_dir = format!("-L{}", plain.display());
    let libfix = guest_build(
        root,
        &target,
        "libfix",
        &plain.join("libfix.so"),
        &[
            "-shared",
            "-fPIC",
            "-nostdlib",
            "-Wl,-soname,libfix.so",
            link_dir.as_str(),
        ],
        &["-ldep"],
    )?;
    skip_relative(&libdep, &skipped.join("libdep.so"))?;
    std::fs::copy(&libfix, skipped.join("libfix.so"))
        .with_context(|| format!("copying {}", libfix.display()))?;
    let isa = PathBuf::from(&args.arch);
    let env: [(&str, &Path); 9] = [
        ("ATL_NB_MAINEXE", &main_exe),
        ("ATL_NB_ARCH", &isa),
        ("ATL_ENGINE_SO", &so),
        ("ATL_QEMU_SPIKE_FIXTURE", &fixture),
        ("ATL_NB_BOOT", &boot),
        ("ATL_NB_EXE", &exe),
        ("ATL_NB_DLEXE", &dl_exe),
        ("ATL_NB_LINKER", &linker),
        ("ATL_NB_VDSO", &vdso),
    ];
    let mut fails = Vec::new();
    let mut total = 0;
    for h in HARNESSES.iter().filter(|h| wide || h.test != "qemu_linker") {
        let mut runs: Vec<Option<&str>> = vec![None];
        if !args.no_breaks {
            runs.extend(h.breaks.iter().map(|b| Some(*b)));
        }
        for brk in runs {
            total += 1;
            let name = format!("{}-{}", h.test, brk.unwrap_or("plain"));
            let dllibs = if brk == Some(SKIP_RELOC) {
                &skipped
            } else {
                &plain
            };
            if let Err(e) = harness(root, &dir, h, &env, dllibs, brk, &name) {
                fails.push(Failure::step(&name, format!("{e:#}")));
            }
        }
    }
    let mut runs: Vec<Option<&str>> = if wide { vec![None] } else { Vec::new() };
    if wide && !args.no_breaks {
        runs.extend(STAGED.breaks.iter().map(|b| Some(*b)));
    }
    for brk in runs {
        total += 1;
        let name = format!("{}-{}", STAGED.test, brk.unwrap_or("plain"));
        if let Err(e) = staged(root, &dir, &b.arch, &so, &boot, brk, &name) {
            fails.push(Failure::step(&name, format!("{e:#}")));
        }
    }
    let verdict = Verdict {
        cmd: "qemu-linker",
        total: Some((total, "runs")),
        skipped: Vec::new(),
        failures: fails,
    };
    println!("{}", verdict.line());
    println!("{}", refused_line(&dir));
    Ok(if verdict.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The namespace probe's fixture dirs (tests/qemu_dlopen/namespace.rs `DIRS`).
const NS_DIRS: [&str; 4] = ["provider", "app-ld", "app-default", "permitted"];

/// One `ns_lib.c` build: role, its dir in [`NS_DIRS`], soname `lib<name>.so`, and the fixtures it needs (its whole DT_NEEDED).
struct NsLib {
    role: &'static str,
    dir: &'static str,
    name: &'static str,
    needs: &'static [&'static str],
}

/// In link order: each after what it needs.
const NS_LIBS: [NsLib; 6] = [
    NsLib {
        role: "PRIVATE",
        dir: "provider",
        name: "ns_private",
        needs: &[],
    },
    NsLib {
        role: "PUBLIC",
        dir: "provider",
        name: "ns_public",
        needs: &["ns_private"],
    },
    NsLib {
        role: "SIBLING",
        dir: "app-default",
        name: "ns_sibling",
        needs: &[],
    },
    NsLib {
        role: "OWN",
        dir: "app-ld",
        name: "ns_own",
        needs: &["ns_sibling"],
    },
    NsLib {
        role: "PERMITTED",
        dir: "permitted",
        name: "ns_permitted",
        needs: &[],
    },
    NsLib {
        role: "NEEDS",
        dir: "app-ld",
        name: "ns_needs",
        needs: &["ns_own", "ns_private"],
    },
];

/// Builds [`NS_LIBS`] into a fresh `libs`, then checks what the probe's rows rest on: each DSO's DT_NEEDED is exactly its row's, and the private library exists in the provider dir alone.
fn ns_libs(root: &Path, target: &NdkTarget, libs: &Path) -> Result<()> {
    if libs.exists() {
        std::fs::remove_dir_all(libs).with_context(|| format!("removing {}", libs.display()))?;
    }
    for d in NS_DIRS {
        let d = libs.join(d);
        std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
    }
    for lib in &NS_LIBS {
        let out = libs.join(lib.dir).join(format!("lib{}.so", lib.name));
        let mut flags = vec![
            "-shared".to_owned(),
            "-fPIC".to_owned(),
            "-nostdlib".to_owned(),
            format!("-Wl,-soname,lib{}.so", lib.name),
            format!("-DNS_{}", lib.role),
        ];
        flags.extend(
            NS_DIRS
                .iter()
                .map(|d| format!("-L{}", libs.join(d).display())),
        );
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        let needs: Vec<String> = lib.needs.iter().map(|n| format!("-l{n}")).collect();
        let needs: Vec<&str> = needs.iter().map(String::as_str).collect();
        guest_build(root, target, "ns_lib", &out, &flags, &needs)?;
        let mut got = crate::jni_fixture::shape(&out)?.needed;
        got.sort();
        let want: Vec<String> = lib.needs.iter().map(|n| format!("lib{n}.so")).collect();
        ensure!(
            got == want,
            "{}: DT_NEEDED {got:?}, expected {want:?}",
            out.display()
        );
    }
    for d in NS_DIRS {
        ensure!(
            libs.join(d).join("libns_private.so").is_file() == (d == "provider"),
            "{}: libns_private.so must be in the provider dir alone",
            libs.join(d).display()
        );
    }
    Ok(())
}

/// Harness-level baseline of the namespace probe (module doc).
const DEFAULT_NAMESPACE: &str = "default_namespace";
/// The namespace probe: `qemu_dlopen` with ATL_NB_NS.
const NAMESPACE: Harness = Harness {
    test: "qemu_dlopen",
    prefix: "qemu-ns",
    checks: &["s", "r", "n", "p", "o", "m", "x", "a", "d", "k", "t"],
    breaks: &[DEFAULT_NAMESPACE],
};

/// `--namespace`: the probe, then its baseline, each in its own process.
/// The run dir of a linker probe (`identity_sub` under the out dir for the host's own ISA, else `qemu_sub` under the QEMU build) and, for a foreign ISA, its engine `.so` and boot executable. The host's own ISA runs on the identity engine: no QEMU build, no boot executable.
fn probe_env(
    root: &Path,
    args: &Args,
    identity_sub: &str,
    qemu_sub: &str,
) -> Result<(PathBuf, Option<(PathBuf, PathBuf)>)> {
    if args.arch == std::env::consts::ARCH {
        let out = crate::out::out_dir(root, args.out.as_deref())?;
        let dir = out.join(identity_sub).join(&args.arch);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        return Ok((dir, None));
    }
    let b = qemu::plan(root, &args.arch, args.out.as_deref(), true)?;
    qemu::objects(root, &b)?;
    let dir = b.dir.join(qemu_sub);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let so = qemu_spike::engine_so_file(root, &b, &dir.join("engine"))?;
    let boot = qemu::boot_exe(root, &b, &dir)?;
    Ok((dir, Some((so, boot))))
}

fn namespace(root: &Path, args: &Args) -> Result<ExitCode> {
    let identity = args.arch == std::env::consts::ARCH;
    let (dir, engine) = probe_env(root, args, "qemu-linker-ns", "qemu-linker")?;
    let (linker, vdso) = nb_images(&args.nb, pointer_bits(root, &args.arch)?)?;
    let ndk = crate::ndk::default_ndk(root)?;
    let target = NdkTarget::new(root, &ndk, &args.arch, GUEST_API)?;
    let dl_exe = dl_exe_build(root, &target, &dir.join("ns_dl_exe"))?;
    let libs = dir.join("ns-libs");
    ns_libs(root, &target, &libs)?;
    let isa = PathBuf::from(&args.arch);
    let route = format!(
        "qemu-ns: route {} {}",
        if identity { "identity" } else { "qemu" },
        args.arch
    );
    let mut runs: Vec<Option<&str>> = vec![None];
    if !args.no_breaks {
        runs.extend(NAMESPACE.breaks.iter().map(|b| Some(*b)));
    }
    let mut fails = Vec::new();
    let total = runs.len();
    for brk in runs {
        let name = format!("qemu_ns-{}", brk.unwrap_or("plain"));
        let mode = PathBuf::from(if brk.is_some() { "default" } else { "scoped" });
        let mut env: Vec<(&str, &Path)> = vec![
            ("ATL_NB_ARCH", &isa),
            ("ATL_NB_NS", &mode),
            ("ATL_NB_DLEXE", &dl_exe),
            ("ATL_NB_LINKER", &linker),
            ("ATL_NB_VDSO", &vdso),
        ];
        if let Some((so, boot)) = &engine {
            env.push(("ATL_ENGINE_SO", so));
            env.push(("ATL_NB_BOOT", boot));
        }
        let r = harness(root, &dir, &NAMESPACE, &env, &libs, brk, &name)
            .and_then(|()| ns_rows(&dir.join(format!("{name}.log")), &route, brk.is_some()));
        if let Err(e) = r {
            fails.push(Failure::step(&name, format!("{e:#}")));
        }
    }
    let verdict = Verdict {
        cmd: "qemu-linker",
        total: Some((total, "runs")),
        skipped: Vec::new(),
        failures: fails,
    };
    println!("{}", verdict.line());
    Ok(if verdict.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Harness-level baseline of the callbacks probe (module doc of tests/nb_callbacks.rs, mode `default_entry`).
const DEFAULT_ENTRY: &str = "default_entry";
/// Harness-level break of the graph runs (LN6-2): the own linker config is replaced by another ABI's.
const ABI_SWAP: &str = "abi_swap";
/// The app's `lib/<isa>/`, the link-only `libcutils` stub and the vendor fixture's dir of the callbacks fixtures, under the run dir.
const CB_APP: &str = "cb-app";
const CB_STUB: &str = "cb-stub";
const CB_VENDOR: &str = "cb-vendor";
/// The vendor fixture (`ns_lib.c` role SIBLING, LN6-2): staged in the vendor partition's NB lib dir for the graph runs.
const VENDOR_LIB: &str = "libns_vendor.so";
/// The bridge's namespace callbacks (`nb_callbacks`, mode `ns`): every row of the plain run.
const CALLBACKS: Harness = Harness {
    test: "nb_callbacks",
    prefix: "nb-callbacks",
    checks: &["i", "e", "n", "p", "o", "x", "a", "d", "k", "t"],
    breaks: &[DEFAULT_ENTRY],
};
/// The exempt-list runs (mode `exempt`, SDK 23 and 24): row n and row y.
const CALLBACKS_EXEMPT: Harness = Harness {
    test: "nb_callbacks",
    prefix: "nb-callbacks",
    checks: &["n", "y"],
    breaks: &[],
};
/// The generated graph (LN6-2, mode `graph`): the exported names, the app namespace under the graph's parent, `default` isolated, a load through `sphal`.
const CALLBACKS_GRAPH: Harness = Harness {
    test: "nb_callbacks",
    prefix: "nb-callbacks",
    checks: &["e2", "n", "p", "o", "x", "a", "d", "k", "t", "g", "v"],
    breaks: &[ABI_SWAP],
};

/// `--callbacks` (LN5, LN6-2): libnativeloader's Android-branch sequence on the bridge cdylib's `NativeBridgeItf` (tests/nb_callbacks.rs). The guest closure is staged at its installed paths in a stage root, so `Config::installed` finds it as on a device.
/// Config-free stage: the plain probe at SDK 24, the exempt list at SDK 23 and 24, the red baseline (`default_entry`: `loadLibrary`, no namespace).
/// Graph stages: `graph` (every built guest's `ld.config.<arch>.txt` at its path, the vendor fixture) and its break `abi_swap` (own config replaced by another ABI's).
fn callbacks(root: &Path, args: &Args) -> Result<ExitCode> {
    let isa = args.arch.as_str();
    let (dir, engine) = probe_env(root, args, "qemu-linker-cb", "qemu-linker-cb")?;
    let bits = pointer_bits(root, isa)?;
    nb_images(&args.nb, bits)?;
    // `--nb` is `<graph>/nb/<arch>` (the layout of `native::nb_module_dir`)
    let graph = args
        .nb
        .parent()
        .and_then(Path::parent)
        .context("--nb is not <graph>/nb/<arch>")?;
    let mut files = atld_run::nb_guest_files(graph, isa, bits)?;
    if let Some((so, boot)) = &engine {
        files.extend(atld_run::qemu_engine_files(isa, so, boot));
    }
    let out = crate::out::out_dir(root, args.out.as_deref())?;
    // the config-free stage: no linker config is staged, as in LN5
    let plain = dir.join("cb-root");
    stage_files(&plain, &files)?;
    // LP32 bionic aborts above tid 65535: a PID namespace of the run's own, as `small_pids_argv` gives the other harnesses
    let plain_wrap = system_wrap_with(&plain, true)?;
    let lib = crate::cdylib::stage(
        root,
        &out,
        PACKAGE,
        "nb-callbacks",
        atl_native_bridge::LIBRARY,
    )?
    .join(atl_native_bridge::LIBRARY);
    // the bionic provider is the host build's, whichever ISA the guest is (a foreign graph holds none)
    let provider = out.join("crates/atl-bionic/lib/libatl_bionic.so.0.0.0");
    let app = dir.join(CB_APP).join("lib").join(isa);
    let ndk = crate::ndk::default_ndk(root)?;
    let target = NdkTarget::new(root, &ndk, isa, GUEST_API)?;
    cb_libs(
        root,
        &target,
        &app,
        &dir.join(CB_STUB),
        &dir.join(CB_VENDOR),
    )?;
    let pinned = atl_layout::Layout::of(root)?
        .src()
        .join("aosp")
        .join(crate::host_art::PUBLIC_LIBRARIES.0);
    ensure!(
        pinned.is_file(),
        "missing {} (xtask fetch)",
        pinned.display()
    );
    // the bytes stage_art writes where libnativeloader reads them (ANDROID_ROOT/etc/public.libraries.txt): host_art `staged_public_list` over the pinned file
    let public = dir.join("public.libraries.txt");
    std::fs::write(
        &public,
        crate::host_art::staged_public_list(&std::fs::read_to_string(&pinned)?),
    )?;
    println!(
        "nb-callbacks: ATL_NB_CB_PUBLIC {} (staged)",
        public.display()
    );
    // the graph stages (LN6-2): every built guest's linker config at its path, the own one the bionic reads; `abi_swap` stages another ABI's config at the own path
    let host = std::env::consts::ARCH;
    let own = atld_run::nb_linker_config_row(graph, isa)?;
    let others = other_graphs(root, &out, host, isa)?;
    let partner = others
        .iter()
        .min_by_key(|(_, other_bits, _)| *other_bits != bits)
        .with_context(|| no_partner(&out, host))?;
    let partner_src = atld_run::nb_linker_config_row(&partner.2, &partner.0)?.0;
    let mut rows = vec![own.clone()];
    for (other, _, other_graph) in &others {
        rows.push(atld_run::nb_linker_config_row(other_graph, other)?);
    }
    let vendor = (
        dir.join(CB_VENDOR).join(VENDOR_LIB),
        format!(
            "{}/{VENDOR_LIB}",
            atl_android_paths::native_bridge_lib_in(atl_android_paths::VENDOR, isa, bits)
        ),
    );
    let mut swap_rows = rows.clone();
    swap_rows[0] = (partner_src, own.1.clone());
    let graph_files: Vec<(PathBuf, String)> = files
        .iter()
        .cloned()
        .chain(rows)
        .chain([vendor.clone()])
        .collect();
    let swap_files: Vec<(PathBuf, String)> = files
        .iter()
        .cloned()
        .chain(swap_rows)
        .chain([vendor])
        .collect();
    let graph_stage = dir.join("cb-root-graph");
    let swap_stage = dir.join("cb-root-swap");
    stage_files(&graph_stage, &graph_files)?;
    stage_files(&swap_stage, &swap_files)?;
    let graph_wrap = system_wrap_with(&graph_stage, true)?;
    let swap_wrap = system_wrap_with(&swap_stage, true)?;
    let identity = if args.arch == std::env::consts::ARCH {
        "identity"
    } else {
        "qemu"
    };
    let route = format!("nb-callbacks: route {identity} {isa}");
    // (run name, harness, mode, SDK, break, the stage's wrapper)
    type CbRun<'a> = (
        &'a str,
        &'a Harness,
        &'a str,
        u32,
        Option<&'a str>,
        &'a [OsString],
    );
    let runs: [CbRun<'_>; 6] = [
        (
            "callbacks",
            &CALLBACKS,
            "ns",
            24,
            None,
            plain_wrap.as_slice(),
        ),
        (
            "exempt23",
            &CALLBACKS_EXEMPT,
            "exempt",
            23,
            None,
            plain_wrap.as_slice(),
        ),
        (
            "exempt24",
            &CALLBACKS_EXEMPT,
            "exempt",
            24,
            None,
            plain_wrap.as_slice(),
        ),
        (
            "default_entry",
            &CALLBACKS,
            "default_entry",
            24,
            Some(DEFAULT_ENTRY),
            plain_wrap.as_slice(),
        ),
        (
            "graph",
            &CALLBACKS_GRAPH,
            "graph",
            24,
            None,
            graph_wrap.as_slice(),
        ),
        (
            "abi_swap",
            &CALLBACKS_GRAPH,
            "graph",
            24,
            Some(ABI_SWAP),
            swap_wrap.as_slice(),
        ),
    ];
    let (isa_path, lib, app, public, provider) = (PathBuf::from(isa), lib, app, public, provider);
    let mut fails = Vec::new();
    let mut total = 0;
    for (name, h, mode, sdk, brk, wrap) in runs {
        if brk.is_some() && args.no_breaks {
            continue;
        }
        total += 1;
        let run_name = format!("nb_callbacks-{name}");
        let (mode_path, sdk_path) = (PathBuf::from(mode), PathBuf::from(sdk.to_string()));
        let env: Vec<(&str, &Path)> = vec![
            ("ATL_NB_ARCH", isa_path.as_path()),
            ("ATL_NB_CB_PROVIDER", provider.as_path()),
            ("ATL_NB_CB_LIB", lib.as_path()),
            ("ATL_NB_CB_APP", app.as_path()),
            ("ATL_NB_CB_PUBLIC", public.as_path()),
            ("ATL_NB_CB_MODE", mode_path.as_path()),
            ("ATL_NB_CB_SDK", sdk_path.as_path()),
        ];
        let r = harness_in(root, &dir, h, &env, &dir.join(CB_APP), brk, &run_name, wrap)
            .and_then(|()| cb_rows(&dir.join(format!("{run_name}.log")), &route, mode, brk));
        if let Err(e) = r {
            // the run's rows go to the job's output: its log is in the build dir, which only xtask sees
            let log = dir.join(format!("{run_name}.log"));
            if let Ok(text) = std::fs::read_to_string(&log) {
                for l in text.lines().filter(|l| l.starts_with("nb-callbacks:")) {
                    println!("{l}");
                }
            }
            fails.push(Failure::step(&run_name, format!("{e:#}")));
        }
    }
    let verdict = Verdict {
        cmd: "qemu-linker",
        total: Some((total, "runs")),
        skipped: Vec::new(),
        failures: fails,
    };
    println!("{}", verdict.line());
    Ok(if verdict.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Stages `files` (source, installed path) under `stage`, replacing an earlier stage there.
fn stage_files(stage: &Path, files: &[(PathBuf, String)]) -> Result<()> {
    if stage.exists() {
        std::fs::remove_dir_all(stage).with_context(|| format!("removing {}", stage.display()))?;
    }
    for (src, android) in files {
        let at = stage.join(android.trim_start_matches('/'));
        let parent = at.parent().context("staged path has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        std::fs::copy(src, &at)
            .with_context(|| format!("copying {} to {}", src.display(), at.display()))?;
    }
    Ok(())
}

/// The other guests whose graph dir holds a linker config (`native::graph_dir` per arches.toml `[guest]`): (arch, pointer bits, graph dir).
/// The graph runs need a second guest's linker config and `out` holds none: `<arch>` stands for any other guest of the host.
fn no_partner(out: &Path, host: &str) -> String {
    crate::build_state::hint(
        host,
        "app",
        Some("<arch>"),
        format!(
            "no other guest's linker config under {}: the graph runs need another ABI; build one",
            out.display()
        ),
    )
}

fn other_graphs(
    root: &Path,
    out: &Path,
    host: &str,
    isa: &str,
) -> Result<Vec<(String, u32, PathBuf)>> {
    let mut found = Vec::new();
    for (arch, row) in crate::arches::load(root)?.iter() {
        if arch == isa || row.guest.is_none() {
            continue;
        }
        let graph = crate::native::graph_dir(out, host, arch);
        if atld_run::linker_config_file(&graph, arch).is_file() {
            found.push((arch.clone(), row.pointer_bits, graph));
        }
    }
    Ok(found)
}

/// The callbacks fixtures (LN5): the app's `lib/<isa>/` holds own, sibling and needs (DT_NEEDED own and `libcutils.so`); the platform's `libcutils.so` is a link-only stub in `stub` (never shipped); the vendor fixture (LN6-2, role SIBLING) in `vendor`. Each DT_NEEDED is checked before any run.
fn cb_libs(root: &Path, target: &NdkTarget, app: &Path, stub: &Path, vendor: &Path) -> Result<()> {
    for d in [app, stub, vendor] {
        if d.exists() {
            std::fs::remove_dir_all(d).with_context(|| format!("removing {}", d.display()))?;
        }
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    cb_lib(root, target, stub, "cutils", "PRIVATE", &[], &[])?;
    cb_lib(root, target, vendor, "ns_vendor", "SIBLING", &[], &[])?;
    cb_lib(root, target, app, "ns_sibling", "SIBLING", &[], &[app])?;
    cb_lib(root, target, app, "ns_own", "OWN", &["ns_sibling"], &[app])?;
    cb_lib(
        root,
        target,
        app,
        "ns_needs",
        "NEEDS_CUTILS",
        &["ns_own", "cutils"],
        &[app, stub],
    )
}

/// `ns_lib.c` role `role` as `lib<name>.so` in `dir`, linked with the `-L` dirs `search` and the sonames `needs` (`--no-as-needed`, so a DT_NEEDED the role never references stays); its DT_NEEDED is checked.
fn cb_lib(
    root: &Path,
    target: &NdkTarget,
    dir: &Path,
    name: &str,
    role: &str,
    needs: &[&str],
    search: &[&Path],
) -> Result<()> {
    let bin = dir.join(format!("lib{name}.so"));
    let mut flags = vec![
        "-shared".to_owned(),
        "-fPIC".to_owned(),
        "-nostdlib".to_owned(),
        format!("-Wl,-soname,lib{name}.so"),
        format!("-DNS_{role}"),
    ];
    flags.extend(search.iter().map(|d| format!("-L{}", d.display())));
    let mut libs: Vec<String> = needs.iter().map(|n| format!("-l{n}")).collect();
    if !libs.is_empty() {
        libs.insert(0, "-Wl,--no-as-needed".to_owned());
    }
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    let libs: Vec<&str> = libs.iter().map(String::as_str).collect();
    guest_build(root, target, "ns_lib", &bin, &flags, &libs)?;
    let mut got = crate::jni_fixture::shape(&bin)?.needed;
    got.sort();
    let mut want: Vec<String> = needs.iter().map(|n| format!("lib{n}.so")).collect();
    want.sort();
    ensure!(
        got == want,
        "{}: DT_NEEDED {got:?}, expected {want:?}",
        bin.display()
    );
    Ok(())
}

/// What one callbacks run's log must hold beyond the harness verdict: the route, and in the baseline the controls passing and each denial failing for its own reason (loaded, or the own marker set).
fn cb_rows(log: &Path, route: &str, mode: &str, brk: Option<&str>) -> Result<()> {
    let text =
        std::fs::read_to_string(log).with_context(|| format!("reading {}", log.display()))?;
    let mut want = vec![route.to_owned()];
    if mode == DEFAULT_ENTRY {
        want.extend(['p', 'o'].map(|c| format!("nb-callbacks: ({c}) ok")));
        want.extend(['x', 'a', 'd'].map(|c| format!("nb-callbacks: ({c}) FAIL loaded ")));
        want.push("nb-callbacks: (k) FAIL own marker 1, expected 0".to_owned());
    }
    if brk == Some(ABI_SWAP) {
        // the swapped config names the same namespaces, so (e2) holds; the vendor library is missing from the swapped search path, so (v) fails for its own reason
        want.push("nb-callbacks: (e2) ok".to_owned());
        ensure!(
            text.lines()
                .any(|l| l.starts_with("nb-callbacks: (v) FAIL ") && l.contains("not found")),
            "no `(v) FAIL ... not found` row, log {}",
            log.display()
        );
    }
    for w in want {
        ensure!(
            text.lines().any(|l| l.starts_with(&w)),
            "no line `{w}`, log {}",
            log.display()
        );
    }
    Ok(())
}

/// What one namespace run's log must hold beyond the harness verdict: the requested route, and in the baseline the controls passing and each denial row failing for its own reason.
fn ns_rows(log: &Path, route: &str, baseline: bool) -> Result<()> {
    let text =
        std::fs::read_to_string(log).with_context(|| format!("reading {}", log.display()))?;
    let mut want = vec![route.to_owned()];
    if baseline {
        want.extend(['s', 'r', 'p', 'o', 'm'].map(|c| format!("qemu-ns: ({c}) ok")));
        want.extend(['x', 'a', 'd'].map(|c| format!("qemu-ns: ({c}) FAIL loaded ")));
        want.push("qemu-ns: (k) FAIL own marker 1, expected 0".to_owned());
    }
    for w in want {
        ensure!(
            text.lines().any(|l| l.starts_with(&w)),
            "no line `{w}`, log {}",
            log.display()
        );
    }
    Ok(())
}

/// `<TESTDATA>/<stem>.c` built for the guest by the NDK clang: `flags` before the source, `libs` after it, output `bin`.
pub(crate) fn guest_build(
    root: &Path,
    target: &NdkTarget,
    stem: &str,
    bin: &Path,
    flags: &[&str],
    libs: &[&str],
) -> Result<PathBuf> {
    let src = root.join(TESTDATA).join(format!("{stem}.c"));
    let status = target
        .cmd("clang")
        .args(flags)
        .args(["-O1", "-Wall", "-Werror", "-o"])
        .arg(bin)
        .arg(&src)
        .args(libs)
        .status()
        .context("running the NDK clang")?;
    ensure!(status.success(), "NDK clang failed on {}", src.display());
    Ok(bin.to_path_buf())
}

/// DT_ANDROID_RELRSZ: the byte size of the packed (RELR) relocation table; the NDK's lld packs a shared library's RELATIVE relocations into it by default (`llvm-readelf -d`). A dynamic entry is d_tag + d_val, two words of the ELF class: Elf64_Dyn 16 bytes, Elf32_Dyn 8 (little-endian).
const DT_ANDROID_RELRSZ: u64 = 0x6fff_e001;

/// `so` copied to `out` with DT_ANDROID_RELRSZ zeroed: the guest linker reads no packed relocation, so the RELATIVE class is skipped (break `skip_reloc`). Fails unless exactly one such entry exists, so a break that changed nothing cannot pass as a plain run.
fn skip_relative(so: &Path, out: &Path) -> Result<()> {
    let mut bytes = std::fs::read(so).with_context(|| format!("reading {}", so.display()))?;
    let (dynamic, word) = {
        let elf =
            object::File::parse(&*bytes).with_context(|| format!("parsing {}", so.display()))?;
        let word = if elf.is_64() { 8 } else { 4 };
        let range = elf
            .section_by_name(".dynamic")
            .and_then(|s| s.file_range())
            .with_context(|| format!("{}: no .dynamic section", so.display()))?;
        (range, word)
    };
    let (dyn_at, dyn_len) = (dynamic.0 as usize, dynamic.1 as usize);
    let mut zeroed = 0;
    for at in (dyn_at..dyn_at + dyn_len).step_by(2 * word) {
        let slot = bytes
            .get_mut(at..at + 2 * word)
            .context(".dynamic entry past the file")?;
        let mut tag = [0u8; 8];
        tag[..word].copy_from_slice(&slot[..word]);
        if u64::from_le_bytes(tag) == DT_ANDROID_RELRSZ {
            slot[word..].fill(0);
            zeroed += 1;
        }
    }
    ensure!(
        zeroed == 1,
        "{}: {zeroed} DT_ANDROID_RELRSZ entries, expected one (not a packed library?)",
        so.display()
    );
    std::fs::write(out, &bytes).with_context(|| format!("writing {}", out.display()))
}

/// Harness-level break of `qemu_staged`: the stage leaves the boot executable out.
const NO_BOOT_EXE: &str = "no_boot_exe";
/// Breaks that change the run's files, not the product build: never enabled as a `break-<name>` feature.
const HARNESS_BREAKS: [&str; 5] = [
    SKIP_RELOC,
    NO_BOOT_EXE,
    DEFAULT_NAMESPACE,
    DEFAULT_ENTRY,
    ABI_SWAP,
];
/// The Q6-5 staged boot (module doc).
const STAGED: Harness = Harness {
    test: "qemu_staged",
    prefix: "qemu-staged",
    checks: &["b"],
    breaks: &[NO_BOOT_EXE],
};

/// One `qemu_staged` run: `<dir>/<name>-root` holds the test image's engine files at their Android paths (the boot executable left out under [`NO_BOOT_EXE`]); the harness runs in a stage with that root's `/system` as `/system` and the host's top-level entries as they are.
fn staged(
    root: &Path,
    dir: &Path,
    isa: &str,
    so: &Path,
    boot: &Path,
    brk: Option<&str>,
    name: &str,
) -> Result<()> {
    let stage = dir.join(format!("{name}-root"));
    if stage.exists() {
        std::fs::remove_dir_all(&stage).with_context(|| format!("removing {}", stage.display()))?;
    }
    let skip = atl_android_paths::engine_boot(isa);
    for (src, android) in atld_run::qemu_engine_files(isa, so, boot) {
        if brk == Some(NO_BOOT_EXE) && android == skip {
            continue;
        }
        let at = stage.join(android.trim_start_matches('/'));
        let parent = at.parent().context("staged path has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        std::fs::copy(&src, &at)
            .with_context(|| format!("copying {} to {}", src.display(), at.display()))?;
    }
    let wrap = system_wrap(&stage)?;
    let env: [(&str, &Path); 1] = [("ATL_NB_STAGED", Path::new("1"))];
    harness_in(root, dir, &STAGED, &env, dir, brk, name, &wrap)
}

/// A tree::Stage argv (program first, no `--` of its own) for a command that must see `<stage>/system` as `/system` and the host's other top-level entries as they are.
pub(crate) fn system_wrap(stage: &Path) -> Result<Vec<OsString>> {
    system_wrap_with(stage, false)
}

/// [`system_wrap`], with `unshare_pid` when set: the command gets a PID namespace of its own (LP32 bionic needs thread ids below 65535, as `qemu_gate::small_pids_argv` gives the other harnesses).
/// No `--`: unit_use inserts cargo's --message-format before the first `--` it finds, which must be cargo's.
pub(crate) fn system_wrap_with(stage: &Path, unshare_pid: bool) -> Result<Vec<OsString>> {
    Stage::argv(&system_stage(stage, unshare_pid)?)
}

/// The stage of [`system_wrap_with`]: a tmpfs root `<stage>.root` (so /system can be made on it) holding every host top-level entry as it is
/// (bound recursively, devices included: cargo, sccache; a symlink as a symlink) except those the stage replaces, then the stage's top-level dirs read-only at their names (`system` as `/system`, `vendor`, LN6-2), chrooted there.
fn system_stage(stage: &Path, unshare_pid: bool) -> Result<Stage> {
    let host = Path::new("/");
    let mut tops = Vec::new();
    for entry in std::fs::read_dir(stage).with_context(|| format!("listing {}", stage.display()))? {
        tops.push(entry?.file_name());
    }
    tops.sort();
    ensure!(
        tops.iter()
            .any(|t| t == OsStr::new(atl_android_paths::SYSTEM.trim_start_matches('/'))),
        "{} has no system/",
        stage.display()
    );
    let root = stage.with_extension("root");
    std::fs::create_dir_all(&root).with_context(|| format!("making {}", root.display()))?;
    let mut mounts = vec![Mount::Tmpfs(root.clone())];
    let mut hosts: Vec<PathBuf> = std::fs::read_dir(host)
        .with_context(|| format!("listing {}", host.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    hosts.sort();
    for path in hosts {
        let name = path.file_name().context("a top-level entry has no name")?;
        if tops.iter().any(|t| t == name) {
            continue;
        }
        let at = root.join(name);
        mounts.push(match std::fs::read_link(&path) {
            Ok(target) => Mount::Symlink { target, link: at },
            Err(_) => Mount::Bind {
                src: path.clone(),
                dst: at,
                ro: false,
            },
        });
    }
    for top in &tops {
        mounts.push(Mount::Bind {
            src: stage.join(top),
            dst: root.join(top),
            ro: true,
        });
    }
    Ok(Stage {
        mounts,
        pid: unshare_pid,
        wd: Some(std::env::current_dir()?),
        root: Some(root),
        ..Stage::default()
    })
}

/// atl-diag api prefix of a host pointer refused to a 32-bit guest (native-bridge dispatch.rs `REFUSED_*`): `report_refused` counts each report once in `ILP32_REFUSED` too, so (r) and this line's sum read the same quantity.
const ILP32_REFUSED_PREFIX: &str = "native-bridge.ilp32-";

/// The plain runs of the harnesses that read `ILP32_REFUSED` (qemu_main, qemu_dlopen), whose logs carry their exact `diag: total` lines.
const REFUSED_RUNS: [&str; 2] = ["qemu_main-plain", "qemu_dlopen-plain"];

/// The host pointers refused to the guest in the plain runs, from their atl-diag counters: `qemu-linker: ilp32-refused <sum> <run>=<n>... [<key> x<n> cause=<last cause>]...`, printed beside the verdict so each run's count is read without opening a log. A run whose log is missing reads `<run>=-`.
fn refused_line(dir: &Path) -> String {
    let mut sum = 0;
    let mut runs = Vec::new();
    let mut keys = Vec::new();
    for run in REFUSED_RUNS {
        let Ok(log) = std::fs::read_to_string(dir.join(format!("{run}.log"))) else {
            runs.push(format!("{run}=-"));
            continue;
        };
        let events: Vec<_> = atl_diag::summary::events(&log)
            .into_iter()
            .filter(|e| {
                e.counter.outcome == atl_diag::REFUSED
                    && e.counter.api.starts_with(ILP32_REFUSED_PREFIX)
            })
            .collect();
        let mut n = 0;
        for c in atl_diag::summary::totals(&events) {
            n += c.count;
            let cause = events
                .iter()
                .rev()
                .find_map(|e| {
                    (e.counter.api == c.api)
                        .then_some(e.cause.as_deref())
                        .flatten()
                })
                .unwrap_or("-");
            keys.push(format!(
                "{run}: {} cause={cause}",
                atl_diag::summary::show(&c)
            ));
        }
        sum += n;
        runs.push(format!("{run}={n}"));
    }
    let keys = if keys.is_empty() {
        String::new()
    } else {
        format!(" [{}]", keys.join("; "))
    };
    format!("qemu-linker: ilp32-refused {sum} {}{keys}", runs.join(" "))
}

/// One harness run: plain (every check ok, exit 0) or a break (not every check ok, and a nonzero exit). `dllibs` is the guest library directory of `qemu_dlopen` (ATL_NB_DLLIBS).
/// In a PID namespace of its own (qemu_gate.rs `small_pids_argv`: LP32 bionic aborts on a tid above 65535; one path, harmless for LP64).
pub(crate) fn harness(
    root: &Path,
    dir: &Path,
    h: &Harness,
    env: &[(&str, &Path)],
    dllibs: &Path,
    brk: Option<&str>,
    name: &str,
) -> Result<()> {
    let mut wrap = crate::qemu_gate::small_pids_argv();
    // drop the closing `--`: unit_use inserts cargo's --message-format before the first `--`
    ensure!(
        wrap.pop().as_deref() == Some(OsStr::new("--")),
        "small_pids_argv did not close with --"
    );
    harness_in(root, dir, h, env, dllibs, brk, name, &wrap)
}

/// [`harness`] with `wrap` (a command and its arguments, e.g. a stage's) run around cargo.
#[expect(
    clippy::too_many_arguments,
    reason = "harness's arguments plus the wrapper"
)]
pub(crate) fn harness_in(
    root: &Path,
    dir: &Path,
    h: &Harness,
    env: &[(&str, &Path)],
    dllibs: &Path,
    brk: Option<&str>,
    name: &str,
    wrap: &[OsString],
) -> Result<()> {
    // `timeout -s KILL` kills the run's whole process group and exits 137 (not 124): a hung run is a failed run either way
    let mut cmd = Command::new("timeout");
    cmd.args(["-s", "KILL"])
        .arg(RUN_TIMEOUT_SECS.to_string())
        .args(wrap)
        .arg(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    // a harness-level break changes the fixture files, not the product build; a break the harness does not list (an engine break, run by hand) leaves the native build plain
    let feature = match brk {
        Some(b) if !HARNESS_BREAKS.contains(&b) && h.breaks.contains(&b) => {
            Some(format!("break-{b}"))
        }
        _ => None,
    };
    let mut args = vec!["test", "--locked", "-p", PACKAGE];
    if let Some(f) = &feature {
        args.extend(["--features", f.as_str()]);
    }
    args.extend(["--test", h.test, "--target-dir"]);
    cmd.args(args)
        .arg(dir.join("cargo"))
        .args(["--"])
        .envs(env.iter().copied())
        .env("ATL_NB_DLLIBS", dllibs)
        .current_dir(root);
    let run =
        unit_use::run(&mut cmd, Units::Recorded, Echo::Nothing).context("running cargo test")?;
    let log = dir.join(format!("{name}.log"));
    std::fs::write(
        &log,
        [run.stdout.as_bytes(), run.stderr.as_bytes()].concat(),
    )?;
    let text = &run.stdout;
    let ok = |c: &str| text.lines().any(|l| l == format!("{}: ({c}) ok", h.prefix));
    match brk {
        None => {
            let red: Vec<&str> = h.checks.iter().copied().filter(|&c| !ok(c)).collect();
            ensure!(
                red.is_empty() && run.status.success(),
                "checks {red:?} not ok ({}), log {}",
                run.status,
                log.display()
            );
        }
        Some(_) => {
            ensure!(
                !h.checks.iter().all(|&c| ok(c)),
                "break left every check ok, log {}",
                log.display()
            );
            ensure!(
                !run.status.success(),
                "break run exited 0, log {}",
                log.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_partner_names_the_guest_command() {
        let msg = no_partner(Path::new("/o"), "x86_64");
        assert_eq!(
            msg,
            "no other guest's linker config under /o: the graph runs need another ABI; build one: run `cargo xtask native --host x86_64 --native-bridge <arch> --for app`"
        );
    }
}
