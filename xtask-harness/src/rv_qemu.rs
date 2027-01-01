// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test rv-qemu --host riscv64`: the riscv64 host's CPU-side checks under qemu-user in this build machine, once per CPU model: the host row's baseline and V models standing in for RVA23 cores (no V hardware is available; sifive's P550 has no V).
//!
//! Models: `baseline` is derived from the host row's `isa` (arches.toml) as QEMU's bare `rv64i` plus exactly the row's extensions, so nothing past the row is on (QEMU's `rv64` default adds zbs, zbc, zicboz, zfa, ...). `--model` adds QEMU `-cpu` strings; default [`V_MODELS`].
//! Which tier a model is, is probed, never read from its name: the probe fixture prints AT_HWCAP and riscv_hwprobe, and every expectation below follows the probed V bit.
//!
//! Checks, each per model:
//! 1. probe (testdata/rv-qemu/isa_probe.c): baseline = AT_HWCAP letters equal the row's single-letter extensions, hwprobe names only extensions the row allows and all its Z extensions.
//!    Then one V instruction: SIGILL without V (the red control: the model matters), `vlenb` = VLEN/8 with it (`vlen=<bits>` from the model string). At least one model must probe V=1 and the baseline V=0.
//! 2. zlib (testdata/rv-qemu/zlib_tier.c, `<out>/device/libz`): adler32 against RFC 1950's definition and a compress/uncompress round trip; the tier zlib took (its own AT_HWCAP probe) equals the probe's, and QEMU's translation log holds V instructions exactly when V=1 (adler32_simd.c is the only V code in the process: isa-tiers.toml).
//! 3. unwind (testdata/rv-qemu/unwind_vlenb.cpp, `<out>/device/libunwindstack`): an unwind from a signal's ucontext, as ART's fatal-signal dump starts one, stores the probed vlenb (0 without V: libunwindstack patch 0002) and reaches `main`.
//! 4. units: the lib unit tests of [`UNIT_CRATES`] cross-built for the host's Rust target (`cross::cargo_target`) and run under the model.
//! 5. engine: the translator's code generator for this host (testdata/rv-qemu/tcg_neon.c, an arm64 guest program, under the host's `qemu-aarch64`: the PIC build whose objects the engine `.so` links): NEON results equal scalar ones. QEMU takes its vector path only where V is probed, so the V models are the ones that exercise it; the log control is check 2's (V instructions exactly with V).
//! 6. misaligned (testdata/rv-qemu/tcg_misaligned.c under the same `qemu-aarch64`, once as it is and once with slow_unaligned.c preloaded, which makes hwprobe rate misaligned access slow): loads, stores and page-boundary faults match a byte-wise reference in both, and the generated code tests addresses for alignment only when rated slow.
//! 7. guest-cpu: the engine `.so` of that PIC build boots through its C ABI (atl-qemu-engine tests/spike.rs `--engine-so`, gates q, z, r) and its guest has the hwcaps of the tier the build calls for (qemu_spike.rs `cpu_tier`). The inverted tier is qemu-spike's, on the build machine.
//! 8. vreg-reach: a fixed loop of scalar and vector loads, stores and arithmetic (testdata/rv-qemu/tcg_vreg.c) under the same `qemu-aarch64`: its host code reaches the V registers, the float status and the thread pointer by the 12-bit offset off env (no `add` of env and a built offset; QEMU patch `V registers within 12-bit reach`).
//! 9. fp2: scalar float operations translated to the host FPU (testdata/rv-qemu/tcg_fp2.c, QEMU patches `guarded f32 ... on the host FPU` and `inline float compare and conversions`): bits and FPSR equal the engine's own helper over operand classes, rounding modes, FZ and DN; and with plain operands no block of those helpers runs, read from the host blocks qemu-user translates.
//! 10. relaxed-float: testdata/rv-qemu/tcg_relaxed.c without and with `-atl-relaxed-float`: equal result bits over ordinary operands, every rounding mode and FZ; estimates within 2^-8.
//! 10. tbinval: the guest program of `test qemu` (testdata/qemu/tbinval.c: translated code follows changes to the guest's pages; return stack cases) under the same `qemu-aarch64`, on the baseline model alone (the return stack has no V code; about a minute a model). The only gate with a host that has the return stack: on x86_64 the `ret-` cases prove the expected results alone.
//!     Every case but `ret-race`: under two emulators its writer can make 16 rewrites or fewer in its 1.5 s, which the case refuses.
//! 11. exclusive (testdata/rv-qemu/tcg_exclusive.c under the same `qemu-aarch64`): ldxp/stxp and casp of 16 bytes, for which this host stops all other threads or, with `-atl-cas16-lock`, takes a lock (run both ways; the engine line is required with the flag and refused without it), lose no plain 8- or 4-byte store and no 8-byte atomic into the same 16 bytes, write nothing when the compare fails or the value stays, wait for no thread asleep in a syscall, and drop the stop or the lock when the access faults; on all cores, then with more threads than cores (QEMU patches `16-byte cmpxchg in place, others stopped` and `16-byte cmpxchg under a hashed lock`).
//! 12. atomics (testdata/qemu/atomics.c, baseline): 4- and 8-byte atomics of several threads, translated inline (QEMU patch `inline 32- and 64-bit cmpxchg and fetch-and-op`); then `a64int` of `test qemu`.
//! 13. pinned (testdata/rv-qemu/tcg_pinned.c, baseline): a fault sees every general register as the faulting insn does and the handler's changes reach the code, on this host, which keeps some in host registers across blocks (QEMU patch `guest registers in host registers`).
//! 14. untag (testdata/rv-qemu/tcg_untag.c, baseline): tagged pointers on every load and store form give the values and writeback of untagged ones, a true fault keeps its signal, code and si_addr with and without a tag, and the engine reports learned sites: plain accesses are translated without the untag here (QEMU patch `plain loads and stores without the untag`).
//! 15. zext (testdata/rv-qemu/tcg_zext.c, a baseline without Zba, so `--host riscv64-gc`): `ldr w; cbz w`, `ldrb; cbz` and `cmp w, w` translate without a zero-extension shift pair (QEMU patch `16/32-bit zero-extensions as one op`).
//!
//! `--break baseline`: QEMU's default `rv64` replaces the derived baseline; check 1 must turn red (extensions past the row).
//! Needs: `cargo xtask native --host riscv64 --for rv-qemu`; the `qemu-user` deps row; the host row's sysroot and compilers; the NDK.
//! Default: mutating (builds the fixtures into `<out>/rv-qemu`, links the runtime libraries there, cross-builds the unit tests into the checkout's target dir, builds the host's `qemu-aarch64` into `<out>/qemu`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use anyhow::{Context, Result, bail, ensure};

use crate::ndk::NdkTarget;
use xtask::user_qemu;

use crate::{arches, cross, deps, qemu, qemu_a64int, qemu_gate, qemu_spike, verdict};

const CMD: &str = "rv-qemu";
const FIXTURES: &str = "xtask-harness/testdata/rv-qemu";
/// QEMU `-cpu` strings of the V tier: RVA23U64, the profile of the RVA23 cores ATL may meet (SiFive P800 series "fully compliant with RVA23", 2x128b VLEN, sifive.com/cores/performance-p870 read 2026-11-19; AOSP riscv64 devices),
/// at VLEN 128 (RVA23's minimum, Zvl128b, and the P800 series' width) and 256 (a wider core, so code that reads vlenb sees a second value).
const V_MODELS: [&str; 2] = ["rva23u64,vlen=128", "rva23u64,vlen=256"];
/// Crates holding `target_arch = "riscv64"` code whose lib unit tests run in one user process. Not atl-broker: its seccomp and namespace tests need the kernel (qemu-user answers seccomp with ENOSYS) and its closure test reads the loader at the build machine's /lib.
const UNIT_CRATES: [&str; 2] = ["atl-property-service", "atl-native-bridge"];
/// The guest of check 5: the translated ISA whose engine the riscv64 gates run.
const GUEST: &str = "arm64";
/// The case of check 10's program that two emulators cannot run dependably.
const TBINVAL_SKIP: &str = "ret-race";
/// The inline forms the atomics fixture must be translated to (`-d out_asm`).
const ATOMIC_INSNS: [&str; 7] = [
    "lr.w.aq.rl",
    "lr.d.aq.rl",
    "sc.d.rl",
    "amoadd.d.aq.rl",
    "amoor.w.aq.rl",
    "amoxor.d.aq.rl",
    "amoswap.w.aq.rl",
];
/// Limit of one run of check 11 or 13, `timeout` seconds; check 11's two phases take 3 s each, check 13 ends at once.
const EXCLUSIVE_TIMEOUT_SECS: &str = "60";
/// What the engine prints when `-atl-cas16-lock` is in effect.
pub(crate) const CAS16_LOCK_LINE: &str = "atl-engine: cas16 lock";
/// SIGILL: how a core without V answers the probe's vsetvli.
const SIGILL: i32 = 4;

#[derive(clap::Args)]
pub struct Args {
    /// The host arch: an arches.toml row with `[host]` and an rv64 `isa`.
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir for --host).
    #[arg(long)]
    out: Option<PathBuf>,
    /// QEMU `-cpu` strings run besides the derived baseline (default: RVA23U64 at VLEN 128 and 256).
    #[arg(long = "model")]
    models: Vec<String>,
    /// Deliberate break that must turn the gate red: `baseline` runs QEMU's default `rv64` as the baseline.
    #[arg(long, value_parser = ["baseline"])]
    r#break: Option<String>,
    /// Print each command and its full output.
    #[arg(long)]
    verbose: bool,
}

/// A CPU model: the label lines carry, and the `-cpu` string.
struct Model {
    label: String,
    cpu: String,
    baseline: bool,
}

/// The host row's cross toolchain and the run environment of its outputs.
struct Toolchain {
    cc: String,
    cxx: String,
    /// `--target --sysroot -march -fuse-ld=lld`: the converter's host modules' own.
    flags: Vec<String>,
    libcxx: PathBuf,
    /// QEMU's `-L`: the prefix the interpreter path (/lib/ld-linux-riscv64-lp64d.so.1) and glibc's absolute loads resolve under.
    prefix: PathBuf,
    /// The sysroot's multiarch dir (libc++, libunwind): on every run's library path.
    multiarch: PathBuf,
}

/// Helpers behind the scalar f32 operations the engine has inline.
const FP2_HELPERS: [&str; 33] = [
    "helper_vfp_adds",
    "helper_vfp_subs",
    "helper_vfp_muls",
    "helper_vfp_cmps_a64",
    "helper_vfp_cmpes_a64",
    "helper_vfp_tos",
    "helper_vfp_tou",
    "helper_vfp_sqtos",
    "helper_vfp_uqtos",
    "helper_vfp_fcvtds",
    "helper_vfp_fcvtsd",
    "helper_set_rmode",
    "helper_gvec_fadd_s",
    "helper_gvec_fsub_s",
    "helper_gvec_fmul_s",
    "helper_gvec_fmul_idx_s",
    "helper_gvec_fmax_s",
    "helper_gvec_fmin_s",
    "helper_gvec_fmaxnum_s",
    "helper_gvec_fminnum_s",
    "helper_gvec_fmaxp_s",
    "helper_gvec_fminp_s",
    "helper_gvec_fmaxnump_s",
    "helper_gvec_fminnump_s",
    "helper_vfp_sqtod",
    "helper_vfp_uqtod",
    "helper_gvec_fceq_s",
    "helper_gvec_fcge_s",
    "helper_gvec_fcgt_s",
    "helper_gvec_vcvt_sf",
    "helper_gvec_vcvt_uf",
    "helper_gvec_vcvt_sd",
    "helper_gvec_vcvt_ud",
];

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let arches_table = arches::load(root)?;
    let row = arches::host(&arches_table, &args.host)?;
    let host = &row.host;
    let (Some(isa), Some(clang), Some(sysroot), Some(cc), Some(cxx)) =
        (&host.isa, &host.clang, &host.sysroot, &host.cc, &host.cxx)
    else {
        bail!(
            "[{}.host] has no isa, clang, sysroot, cc and cxx: not a cross host",
            args.host
        );
    };
    let closure = arches::isa_closure(isa)?;
    let out = crate::build_state::gate_out(root, args.out.as_deref(), &args.host, CMD)?;
    let qemu = deps::binary(root, user_qemu::QEMU_ROW)?;
    let sysroot = deps::sysroot_root(root, sysroot)?;
    let [lib, multiarch] = cross::sysroot_lib_dirs(&sysroot, clang);
    let tc = Toolchain {
        cc: deps::binary(root, cc)?,
        cxx: deps::binary(root, cxx)?,
        flags: vec![
            format!("--target={clang}"),
            format!("--sysroot={}", sysroot.display()),
            format!("-march={isa}"),
            "-fuse-ld=lld".to_owned(),
        ],
        libcxx: atl_layout::libcxx_dir(&sysroot)?,
        prefix: lib.parent().context("sysroot lib dir")?.to_owned(),
        multiarch,
    };

    let work = out.join(CMD);
    if work.exists() {
        std::fs::remove_dir_all(&work)?;
    }
    let libs = work.join("lib");
    std::fs::create_dir_all(&libs)?;
    for f in crate::host_art::runtime_libs(&out)? {
        let name = f.file_name().context("a file name")?;
        std::os::unix::fs::symlink(&f, libs.join(name))?;
    }
    let lib_path = format!("{}:{}", libs.display(), tc.multiarch.display());
    let tree = crate::tree::shared_tree(&atl_layout::Layout::of(root)?);
    let fx = root.join(FIXTURES);
    let probe = work.join("isa_probe");
    tc.compile_c(&fx.join("isa_probe.c"), &probe, &[])?;
    let zlib = work.join("zlib_tier");
    tc.compile_c(
        &fx.join("zlib_tier.c"),
        &zlib,
        &[
            format!("-I{}", tree.join("external/zlib").display()),
            format!("-L{}", out.join("device/libz").display()),
            "-lz".to_owned(),
        ],
    )?;
    let unwind = work.join("unwind_vlenb");
    tc.compile_cxx(
        &fx.join("unwind_vlenb.cpp"),
        &unwind,
        &[
            format!(
                "-I{}",
                tree.join("system/unwinding/libunwindstack/include")
                    .display()
            ),
            format!("-I{}", tree.join("system/libbase/include").display()),
            format!("-L{}", out.join("device/libunwindstack").display()),
            "-lunwindstack".to_owned(),
            // libunwindstack's own DT_NEEDED (libbase, liblog, ...) resolve at run time from the library path, not at this link
            "-Wl,--allow-shlib-undefined".to_owned(),
        ],
    )?;
    let units = unit_tests(root, &args.host)?;
    let build = qemu::plan_on(root, GUEST, Some(&args.host), args.out.as_deref(), true)?;
    let engine = qemu::execute(root, &build)?;
    let guest_cpu = GuestCpu::build(root, &build)?;
    let ndk = crate::ndk::default_ndk(root)?;
    let neon = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_neon.c")], &work.join("tcg_neon"))?;
    let misaligned = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?.static_exe(
        &[&fx.join("tcg_misaligned.c")],
        &work.join("tcg_misaligned"),
    )?;
    let vreg = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_vreg.c")], &work.join("tcg_vreg"))?;
    let fp2 = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_fp2.c")], &work.join("tcg_fp2"))?;
    let relaxed = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_relaxed.c")], &work.join("tcg_relaxed"))?;
    let tbinval = qemu_gate::build_guest(root, &build, &work, qemu_gate::TBINVAL_SRC, "tbinval")?;
    let atomics = qemu_gate::build_guest(root, &build, &work, qemu_gate::ATOMICS_SRC, "atomics")?;
    let exclusive = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_exclusive.c")], &work.join("tcg_exclusive"))?;
    let pinned = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_pinned.c")], &work.join("tcg_pinned"))?;
    let untag = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_untag.c")], &work.join("tcg_untag"))?;
    let zext = NdkTarget::new(root, &ndk, GUEST, qemu::GUEST_API)?
        .static_exe(&[&fx.join("tcg_zext.c")], &work.join("tcg_zext"))?;
    let slow_unaligned = work.join("slow_unaligned.so");
    tc.compile_c(
        &fx.join("slow_unaligned.c"),
        &slow_unaligned,
        &["-shared", "-fPIC", "-ldl"].map(str::to_owned),
    )?;

    let baseline_cpu = match args.r#break.as_deref() {
        Some("baseline") => "rv64".to_owned(),
        _ => user_qemu::baseline_cpu(&closure),
    };
    let mut models = vec![Model {
        label: format!("baseline {isa}"),
        cpu: baseline_cpu,
        baseline: true,
    }];
    let extra: Vec<String> = if args.models.is_empty() {
        V_MODELS.iter().map(|m| m.to_string()).collect()
    } else {
        args.models.clone()
    };
    models.extend(extra.into_iter().map(|cpu| Model {
        label: cpu.clone(),
        cpu,
        baseline: false,
    }));

    let run = Runner {
        qemu,
        prefix: tc.prefix.clone(),
        lib_path,
        verbose: args.verbose,
    };
    let mut fails = Vec::new();
    let mut tiers = Vec::new();
    for model in &models {
        println!("model {}: -cpu {}", model.label, model.cpu);
        let mut model_fails = Vec::new();
        let mut check = |name: &str, r: Result<String, String>| match r {
            Ok(detail) => println!("  {name}: PASS {detail}"),
            Err(e) => {
                println!("  {name}: FAIL {e}");
                model_fails.push(format!("[{}] {name}: {e}", model.label));
            }
        };
        let probed = run.probe(model, &probe)?;
        let v = probed.as_ref().ok().map(|p| p.v);
        check(
            "probe",
            probed
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|p| probe_result(p, model, &closure, isa)),
        );
        if let Ok(p) = &probed {
            tiers.push((model.baseline, p.v));
            check("zlib", run.zlib(model, &zlib, &work, p.v)?);
            check("unwind", run.unwind(model, &unwind, p.vlenb)?);
            check("engine", run.engine(model, &engine, &neon, &work, p.v)?);
            check(
                "misaligned",
                run.misaligned(model, &engine, &misaligned, &slow_unaligned, &work)?,
            );
            check("vreg-reach", run.vreg_reach(model, &engine, &vreg, &work)?);
            check("fp2", run.fp2(model, &engine, &fp2, &work)?);
            check("relaxed-float", run.relaxed(model, &engine, &relaxed)?);
            if model.baseline {
                check("tbinval", run.tbinval(model, &engine, &tbinval)?);
                check("atomics", run.atomics(model, &engine, &atomics, &work)?);
                check("pinned", run.pinned(model, &engine, &pinned)?);
                check("untag", run.untag(model, &engine, &untag)?);
                if !closure.contains("zba") {
                    check("zext", run.zext(model, &engine, &zext, &work)?);
                }
                let guest = || {
                    let mut cmd = run.command(model, None);
                    cmd.arg(&engine);
                    cmd
                };
                check(
                    "a64int",
                    qemu_a64int::run(root, &build, &guest, &work).map_err(|e| format!("{e:#}")),
                );
            }
            check(
                "exclusive",
                run.exclusive(model, &engine, &exclusive, &work)?,
            );
            check("guest-cpu", run.guest_cpu(model, &guest_cpu)?);
        }
        for (name, exe) in &units {
            check(&format!("units {name}"), run.units(model, exe)?);
        }
        let tier = v.map_or("?".to_owned(), |v| format!("V={}", u8::from(v)));
        println!(
            "{}",
            verdict::gate(&format!("{CMD}[{} {tier}]", model.label), &model_fails)
        );
        fails.extend(model_fails);
    }
    // both tiers covered: else the run proved nothing about the other
    if !tiers.iter().any(|&(baseline, v)| baseline && !v) {
        fails.push("no baseline model probed V=0".to_owned());
    }
    if !tiers.iter().any(|&(_, v)| v) {
        fails.push("no model probed V=1: the V tier ran nowhere".to_owned());
    }
    println!("{}", verdict::gate(CMD, &fails));
    Ok(if fails.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// What the probe fixture printed.
#[derive(Debug)]
struct Probe {
    hwcap: String,
    hwprobe: BTreeSet<String>,
    v: bool,
    /// None: the V instruction did not run.
    vlenb: Option<u64>,
    signal: Option<i32>,
}

/// Check 1's verdict for `p` under `model`; `closure` / `isa` are the host row's.
fn probe_result(
    p: &Probe,
    model: &Model,
    closure: &BTreeSet<String>,
    isa: &str,
) -> Result<String, String> {
    let shown = format!(
        "hwcap {} hwprobe {}",
        p.hwcap,
        p.hwprobe.iter().cloned().collect::<Vec<_>>().join(" ")
    );
    if model.baseline {
        let letters: String = closure
            .iter()
            .filter(|e| e.len() == 1)
            .map(String::as_str)
            .collect();
        let mut hwcap: Vec<char> = p.hwcap.chars().collect();
        hwcap.sort_unstable();
        let hwcap: String = hwcap.into_iter().collect();
        if hwcap != letters {
            return Err(format!(
                "AT_HWCAP letters {hwcap}, the row {isa} has {letters}"
            ));
        }
        // hwprobe names F+D as one bit, `fd`
        let allowed = |e: &String| e == "fd" || closure.contains(e);
        let extra: Vec<&String> = p.hwprobe.iter().filter(|e| !allowed(e)).collect();
        if !extra.is_empty() {
            return Err(format!("hwprobe reports {extra:?}, past the row {isa}"));
        }
        let rows_z = arches::isa_extensions(isa).map_err(|e| e.to_string())?;
        let missing: Vec<&String> = rows_z.iter().filter(|e| !p.hwprobe.contains(*e)).collect();
        if !missing.is_empty() {
            return Err(format!("hwprobe lacks {missing:?} of the row {isa}"));
        }
    }
    if p.v != p.hwprobe.contains("v") {
        return Err(format!("AT_HWCAP and hwprobe disagree on V: {shown}"));
    }
    match (p.v, p.vlenb, p.signal) {
        (false, None, Some(SIGILL)) => Ok(format!("V=0, vsetvli -> SIGILL; {shown}")),
        (false, _, _) => Err(format!(
            "no V probed, but the V instruction did not raise SIGILL (vlenb {:?}, signal {:?}); {shown}",
            p.vlenb, p.signal
        )),
        (true, Some(vlenb), None) => match model_vlen(&model.cpu) {
            Some(bits) if vlenb * 8 != bits => Err(format!(
                "vlenb {vlenb}, the model's vlen={bits} means {}",
                bits / 8
            )),
            _ if vlenb == 0 => Err("vlenb 0 with V".to_owned()),
            _ => Ok(format!("V=1, vlenb {vlenb}; {shown}")),
        },
        (true, _, _) => Err(format!(
            "V probed, but the V instruction did not run (signal {:?}); {shown}",
            p.signal
        )),
    }
}

/// `vlen=<bits>` of a QEMU `-cpu` string.
fn model_vlen(cpu: &str) -> Option<u64> {
    cpu.split(',')
        .find_map(|p| p.strip_prefix("vlen=")?.parse().ok())
}

impl Toolchain {
    fn compile_c(&self, src: &Path, exe: &Path, extra: &[String]) -> Result<()> {
        let mut cmd = Command::new(&self.cc);
        cmd.args(&self.flags)
            .args(["-O1", "-g", "-Wall", "-Werror"])
            .arg(src)
            .arg("-o")
            .arg(exe)
            .args(extra);
        crate::host_art::exec(&mut cmd, &format!("compiling {}", src.display()))
    }

    fn compile_cxx(&self, src: &Path, exe: &Path, extra: &[String]) -> Result<()> {
        let mut cmd = Command::new(&self.cxx);
        cmd.args(&self.flags)
            .args([
                "-O1",
                "-g",
                "-Wall",
                "-Werror",
                "-std=c++20",
                "-stdlib=libc++",
                "-nostdinc++",
                "-isystem",
            ])
            .arg(&self.libcxx)
            .arg(src)
            .arg("-o")
            .arg(exe)
            .args(extra);
        crate::host_art::exec(&mut cmd, &format!("compiling {}", src.display()))
    }
}

/// The lib unit-test executables of [`UNIT_CRATES`] for `host`'s Rust target: (crate, executable).
fn unit_tests(root: &Path, host: &str) -> Result<Vec<(String, PathBuf)>> {
    let target = cross::cargo_target(root, host)?;
    let mut cmd = crate::cargo_command();
    cmd.current_dir(root)
        .args([
            "test",
            "--no-run",
            "--lib",
            "--message-format=json",
            "--target",
            &target.triple,
        ])
        .envs(target.env.iter().map(|(k, v)| (k, v)));
    for c in UNIT_CRATES {
        cmd.args(["-p", c]);
    }
    let output = cmd.output().context("running cargo test --no-run")?;
    ensure!(
        output.status.success(),
        "cargo test --no-run for {}: {}\n{}",
        target.triple,
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let mut exes = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg["reason"] != "compiler-artifact" || msg["profile"]["test"] != true {
            continue;
        }
        if let Some(exe) = msg["executable"].as_str() {
            let name = msg["target"]["name"]
                .as_str()
                .unwrap_or("?")
                .replace('_', "-");
            exes.push((name, PathBuf::from(exe)));
        }
    }
    ensure!(
        exes.len() == UNIT_CRATES.len(),
        "cargo built {} unit-test executables for {:?}, expected one each",
        exes.len(),
        UNIT_CRATES
    );
    Ok(exes)
}

/// Check 6's files: the spike harness for the host, the engine `.so`, its boot executable (with the entry llvm-readelf names) and the tier expected.
struct GuestCpu {
    spike: PathBuf,
    so: PathBuf,
    boot: PathBuf,
    entry: u64,
    tier: qemu_spike::CpuTier,
}

impl GuestCpu {
    fn build(root: &Path, b: &qemu::Build) -> Result<GuestCpu> {
        let cross = b.cross.as_ref().context("check 6: not a cross PIC build")?;
        let out = b.dir.join("spike/engine");
        let so = qemu_spike::engine_so_file(root, b, &out)?;
        let boot = qemu::boot_exe(root, b, &out)?;
        Ok(GuestCpu {
            spike: qemu_spike::cross_test_bin(root, b, cross, "spike")?,
            entry: qemu_spike::llvm_entry(&boot)?,
            so,
            boot,
            tier: qemu_spike::cpu_tier(b)?,
        })
    }
}

/// How a fixture runs under qemu-user.
struct Runner {
    qemu: String,
    prefix: PathBuf,
    lib_path: String,
    verbose: bool,
}

impl Runner {
    fn command(&self, model: &Model, log: Option<&Path>) -> Command {
        let mut cmd = Command::new(&self.qemu);
        cmd.arg("-cpu")
            .arg(&model.cpu)
            .arg("-L")
            .arg(&self.prefix)
            .arg("-E")
            .arg(format!("LD_LIBRARY_PATH={}", self.lib_path));
        if let Some(log) = log {
            // every translated block's guest instructions, each block once
            cmd.args(["-d", "in_asm", "-D"]).arg(log);
        }
        cmd
    }

    fn output(&self, mut cmd: Command, what: &str) -> Result<Output> {
        let output = cmd
            .output()
            .with_context(|| format!("running {what} under qemu-user"))?;
        if self.verbose {
            println!(
                "  $ {cmd:?}\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output)
    }

    fn probe(&self, model: &Model, exe: &Path) -> Result<Result<Probe, String>> {
        let mut cmd = self.command(model, None);
        cmd.arg(exe);
        let output = self.output(cmd, "the probe")?;
        Ok(parse_probe(&output))
    }

    fn zlib(
        &self,
        model: &Model,
        exe: &Path,
        work: &Path,
        v: bool,
    ) -> Result<Result<String, String>> {
        let log = work.join(format!("zlib-{}.asm", model.cpu.replace([',', '='], "-")));
        let mut cmd = self.command(model, Some(&log));
        cmd.arg(exe);
        let output = self.output(cmd, "the zlib check")?;
        let asm = std::fs::read_to_string(&log).unwrap_or_default();
        Ok(zlib_result(&output, &asm, v))
    }

    fn unwind(
        &self,
        model: &Model,
        exe: &Path,
        vlenb: Option<u64>,
    ) -> Result<Result<String, String>> {
        let mut cmd = self.command(model, None);
        cmd.arg(exe);
        let output = self.output(cmd, "the unwind check")?;
        Ok(unwind_result(&output, vlenb.unwrap_or(0)))
    }

    fn engine(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        work: &Path,
        v: bool,
    ) -> Result<Result<String, String>> {
        let log = work.join(format!("engine-{}.asm", model.cpu.replace([',', '='], "-")));
        let mut cmd = self.command(model, Some(&log));
        cmd.arg(engine).arg(guest);
        let output = self.output(cmd, "the engine check")?;
        let asm = std::fs::read_to_string(&log).unwrap_or_default();
        Ok(engine_result(&output, &asm, v))
    }

    fn misaligned(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        slow_unaligned: &Path,
        work: &Path,
    ) -> Result<Result<String, String>> {
        let mut runs = Vec::new();
        for slow in [false, true] {
            let log = work.join(format!(
                "misaligned-{}-{slow}.asm",
                model.cpu.replace([',', '='], "-")
            ));
            let mut cmd = self.command(model, None);
            if slow {
                cmd.arg("-E")
                    .arg(format!("LD_PRELOAD={}", slow_unaligned.display()));
            }
            // the engine's guest CPU on a host without 16-byte atomics
            cmd.arg(engine)
                .args(["-cpu", "cortex-a76", "-d", "out_asm", "-D"])
                .arg(&log)
                .arg(guest);
            let output = self.output(cmd, "the misaligned check")?;
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let asm = std::fs::read_to_string(&log).unwrap_or_default();
            runs.push((output.status.success(), text, alignment_tests(&asm)));
        }
        Ok(misaligned_result(&runs))
    }

    fn vreg_reach(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        work: &Path,
    ) -> Result<Result<String, String>> {
        let log = work.join(format!("vreg-{}.asm", model.cpu.replace([',', '='], "-")));
        let mut cmd = self.command(model, None);
        cmd.arg(engine)
            .args(["-cpu", "cortex-a76", "-d", "out_asm", "-D"])
            .arg(&log)
            .arg(guest);
        let output = self.output(cmd, "the vreg-reach check")?;
        let asm = std::fs::read_to_string(&log).unwrap_or_default();
        Ok(vreg_result(&output, &asm))
    }

    fn fp2(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        work: &Path,
    ) -> Result<Result<String, String>> {
        let mut cmd = self.command(model, None);
        cmd.arg(engine).args(["-cpu", "cortex-a76"]).arg(guest);
        let cases = self.output(cmd, "the fp2 check")?;
        let log = work.join(format!("fp2-{}.asm", model.cpu.replace([',', '='], "-")));
        let mut cmd = self.command(model, Some(&log));
        cmd.arg(engine)
            .args(["-cpu", "cortex-a76"])
            .arg(guest)
            .arg("plain");
        let plain = self.output(cmd, "the fp2 plain run")?;
        let asm = std::fs::read_to_string(&log).unwrap_or_default();
        Ok(fp2_result(&cases, &plain, &asm))
    }

    fn relaxed(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
    ) -> Result<Result<String, String>> {
        let mut cmd = self.command(model, None);
        cmd.arg(engine).args(["-cpu", "cortex-a76"]).arg(guest);
        let exact = self.output(cmd, "the exact float run")?;
        let mut cmd = self.command(model, None);
        cmd.arg(engine)
            .args(["-cpu", "cortex-a76", "-atl-relaxed-float"])
            .arg(guest);
        let relaxed = self.output(cmd, "the relaxed float run")?;
        Ok(relaxed_result(&exact, &relaxed))
    }

    fn tbinval(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
    ) -> Result<Result<String, String>> {
        // the default guest cpu: the FPCR.AH and BTI cases need its features
        let mut cmd = self.command(model, None);
        cmd.arg(engine).arg(guest).arg(format!("-{TBINVAL_SKIP}"));
        let start = std::time::Instant::now();
        let output = self.output(cmd, "tbinval")?;
        Ok(tbinval_result(&output).map(|()| {
            format!(
                "every case but {TBINVAL_SKIP}, {:.0} s",
                start.elapsed().as_secs_f64()
            )
        }))
    }

    /// Check 12: the atomics fixture on both CPU kinds, and the insns its blocks were translated to.
    fn zext(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        work: &Path,
    ) -> Result<Result<String, String>> {
        let log = work.join("zext.asm");
        let mut cmd = self.command(model, None);
        cmd.arg(engine)
            .args(["-cpu", "cortex-a76", "-d", "out_asm", "-D"])
            .arg(&log)
            .arg(guest);
        let output = self.output(cmd, "the zext check")?;
        let asm = std::fs::read_to_string(&log).unwrap_or_default();
        Ok(zext_result(&output, &asm))
    }

    fn atomics(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        work: &Path,
    ) -> Result<Result<String, String>> {
        let log = work.join("atomics.asm");
        for cpu in ["max", "neoverse-n1"] {
            let mut cmd = self.command(model, None);
            cmd.arg(engine)
                .args(["-cpu", cpu, "-d", "out_asm", "-D"])
                .arg(&log)
                .arg(guest);
            let output = self.output(cmd, "the atomics check")?;
            if !output.status.success() || output.stdout != qemu_gate::ATOMICS_OK.as_bytes() {
                return Ok(Err(format!(
                    "-cpu {cpu}: {}, {}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout).trim_end()
                )));
            }
            let asm = std::fs::read_to_string(&log)
                .with_context(|| format!("reading {}", log.display()))?;
            let missing: Vec<&str> = ATOMIC_INSNS
                .into_iter()
                .filter(|i| !asm.contains(i))
                .collect();
            if !missing.is_empty() {
                return Ok(Err(format!(
                    "-cpu {cpu}: no {} in the translated code",
                    missing.join(", ")
                )));
            }
        }
        Ok(Ok("max and neoverse-n1, inline forms seen".to_owned()))
    }

    /// Check 11: once as it is (the others are stopped), once with `-atl-cas16-lock`, each in its own work dir.
    fn exclusive(
        &self,
        model: &Model,
        engine: &Path,
        guest: &Path,
        work: &Path,
    ) -> Result<Result<String, String>> {
        let mut details = Vec::new();
        for (mode, lock) in [("stop", false), ("lock", true)] {
            let dir = work.join(format!(
                "exclusive-{mode}-{}",
                model.cpu.replace([',', '='], "-")
            ));
            std::fs::create_dir_all(&dir)?;
            // a missed wake-up or a lock never dropped shows as a hang
            let mut cmd = Command::new("timeout");
            cmd.args(["-s", "KILL", EXCLUSIVE_TIMEOUT_SECS]);
            let inner = self.command(model, None);
            cmd.arg(inner.get_program()).args(inner.get_args());
            cmd.arg(engine);
            if lock {
                cmd.arg("-atl-cas16-lock");
            }
            cmd.args(["-cpu", "cortex-a76"])
                .arg(guest)
                .current_dir(&dir);
            let output = self.output(cmd, "the exclusive check")?;
            match exclusive_result(&output, lock) {
                Ok(detail) => details.push(format!("{mode}: {detail}")),
                Err(e) => return Ok(Err(format!("{mode}: {e}"))),
            }
        }
        Ok(Ok(details.join("; ")))
    }

    /// Check 13: the fixture judges itself. A register lost at a fault can also loop there: `timeout`.
    fn pinned(&self, model: &Model, engine: &Path, guest: &Path) -> Result<Result<String, String>> {
        let mut cmd = Command::new("timeout");
        cmd.args(["-s", "KILL", EXCLUSIVE_TIMEOUT_SECS]);
        let inner = self.command(model, None);
        cmd.arg(inner.get_program()).args(inner.get_args());
        cmd.arg(engine).arg(guest);
        let output = self.output(cmd, "the pinned check")?;
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(if output.status.success() && text == "tcg_pinned ok\n" {
            Ok("x0-x30, sp at a store, load and fetch fault".to_owned())
        } else {
            Err(format!(
                "{}: {}",
                output.status,
                text.lines().next().unwrap_or("no output")
            ))
        })
    }

    /// Check 14: the fixture judges itself; the engine line shows a site was learned, so the plain accesses ran untagged first.
    fn untag(&self, model: &Model, engine: &Path, guest: &Path) -> Result<Result<String, String>> {
        let mut cmd = Command::new("timeout");
        cmd.args(["-s", "KILL", EXCLUSIVE_TIMEOUT_SECS]);
        let inner = self.command(model, None);
        cmd.arg(inner.get_program()).args(inner.get_args());
        cmd.arg(engine).arg(guest);
        let output = self.output(cmd, "the untag check")?;
        let text = String::from_utf8_lossy(&output.stdout);
        let learned =
            String::from_utf8_lossy(&output.stderr).contains("atl-engine: untag sites learned");
        Ok(
            match (output.status.success() && text == "tcg_untag ok\n", learned) {
                (true, true) => {
                    Ok("tagged and true faults on every form, racing threads".to_owned())
                }
                (true, false) => Err("no site learned: the accesses were not untagged".to_owned()),
                (false, _) => Err(format!(
                    "{}: {}",
                    output.status,
                    text.lines().next().unwrap_or("no output")
                )),
            },
        )
    }

    fn guest_cpu(&self, model: &Model, g: &GuestCpu) -> Result<Result<String, String>> {
        let mut cmd = self.command(model, None);
        // `-E`: qemu-user reads QEMU_* itself from its own environment; these are the engine's probe
        let mut env = |k: &str, v: &dyn std::fmt::Display| {
            cmd.arg("-E").arg(format!("{k}={v}"));
        };
        for (k, v) in qemu_spike::QEMU_ENV_PROBE {
            env(k, &v);
        }
        env(qemu_spike::CPU_TIER_ENV, &g.tier.name());
        env("ATL_ENGINE_SO", &g.so.display());
        env("ATL_ENGINE_BOOT", &g.boot.display());
        env("ATL_ENGINE_ENTRY", &format_args!("{:#x}", g.entry));
        cmd.arg(&g.spike).arg("--engine-so");
        let output = self.output(cmd, "the guest-cpu check")?;
        Ok(guest_cpu_result(&output, g.tier.name()))
    }

    fn units(&self, model: &Model, exe: &Path) -> Result<Result<String, String>> {
        let mut cmd = self.command(model, None);
        cmd.arg(exe).arg("-q");
        let output = self.output(cmd, "unit tests")?;
        let text = String::from_utf8_lossy(&output.stdout);
        let summary = text
            .lines()
            .rev()
            .find(|l| l.starts_with("test result:"))
            .unwrap_or("no test result line")
            .trim()
            .to_owned();
        if output.status.success() {
            return Ok(Ok(summary));
        }
        let failed: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim().strip_suffix(" --- FAILED"))
            .collect();
        Ok(Err(format!("{summary}; failed: {}", failed.join(", "))))
    }
}

fn parse_probe(output: &Output) -> Result<Probe, String> {
    use std::os::unix::process::ExitStatusExt;
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(' ').map(str::trim))
    };
    let hwcap =
        field("hwcap").ok_or_else(|| format!("no hwcap line ({}): {text}", output.status))?;
    let hwprobe =
        field("hwprobe").ok_or_else(|| format!("no hwprobe line ({}): {text}", output.status))?;
    if hwprobe.starts_with("unavailable") {
        return Err(format!("riscv_hwprobe {hwprobe}"));
    }
    Ok(Probe {
        hwcap: hwcap.to_owned(),
        hwprobe: hwprobe.split_whitespace().map(str::to_owned).collect(),
        v: hwcap.contains('v'),
        vlenb: field("vlenb").and_then(|v| v.parse().ok()),
        signal: output.status.signal(),
    })
}

/// V instructions in a QEMU `in_asm` log: the configuration ones and every `v`-mnemonic with a vector operand.
fn v_instructions(asm: &str) -> usize {
    asm.lines()
        .filter(|l| {
            let mut words = l.split_whitespace().skip_while(|w| !w.ends_with(':'));
            // `0x...:  <encoding>  <mnemonic> <operands>`
            let _ = words.next();
            let _ = words.next();
            let (Some(op), Some(args)) = (words.next(), words.next()) else {
                return false;
            };
            op.starts_with("vset")
                || (op.starts_with('v')
                    && args.starts_with('v')
                    && args[1..].starts_with(|c: char| c.is_ascii_digit()))
        })
        .count()
}

fn zlib_result(output: &Output, asm: &str, v: bool) -> Result<String, String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let tier = text
        .lines()
        .find_map(|l| l.strip_prefix("tier v="))
        .map(str::trim);
    if tier != Some(if v { "1" } else { "0" }) {
        return Err(format!(
            "zlib's tier {tier:?}, the probe's V={} ({})",
            u8::from(v),
            output.status
        ));
    }
    if !output.status.success() {
        let bad: Vec<&str> = text
            .lines()
            .filter(|l| !l.ends_with(" ok") && !l.starts_with("tier"))
            .collect();
        return Err(format!("{} ({})", bad.join("; "), output.status));
    }
    let n = v_instructions(asm);
    match (v, n) {
        (true, 0) => Err(
            "V tier probed, but QEMU translated no V instruction: adler32_simd did not run"
                .to_owned(),
        ),
        (false, n) if n > 0 => Err(format!("no V, yet {n} V instructions translated")),
        _ => Ok(format!(
            "tier V={}, {} V instructions translated, {}",
            u8::from(v),
            n,
            text.lines()
                .filter(|l| l.ends_with(" ok"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Tests of an address against 8-byte alignment in the generated code: `andi ..,7` then `bnez`.
fn alignment_tests(asm: &str) -> usize {
    let lines: Vec<&str> = asm.lines().collect();
    lines
        .windows(2)
        .filter(|w| {
            w[0].contains(" andi ") && w[0].trim_end().ends_with(",7") && w[1].contains(" bnez ")
        })
        .count()
}

/// Check 6, over the runs where the host rates misaligned access fast, then slow: the guest's reference checks pass in both, and only the slow one makes the generated code test addresses (the fast one holds the tests the guest code itself asks for).
fn misaligned_result(runs: &[(bool, String, usize)]) -> Result<String, String> {
    for (rating, (ok, text, _)) in ["fast", "slow"].iter().zip(runs) {
        if !ok || !text.trim_end().ends_with(" 0 failures") {
            let first = text.lines().take(3).collect::<Vec<_>>().join("; ");
            return Err(format!("rated {rating}: {first}"));
        }
    }
    let [(_, verdict, fast), (_, _, slow)] = runs else {
        return Err("two runs expected".to_owned());
    };
    if slow <= fast {
        return Err(format!(
            "{slow} alignment tests rated slow, {fast} rated fast: nothing was split"
        ));
    }
    Ok(format!(
        "{}; alignment tests {fast} rated fast, {slow} rated slow",
        verdict.trim_end()
    ))
}

/// Check 8: the fixture's results are right, and the host code of the guest instructions in the range it printed reaches env by immediate offset only.
/// A QEMU `out_asm` log heads each guest instruction's host code with `-- guest addr 0x<pc>`; a block's slow paths follow `-- tb slow paths`.
/// An offset past 12 bits shows as `add` of env (s0) and a register holding the offset built by `lui`.
fn vreg_result(output: &Output, asm: &str) -> Result<String, String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let range = text.lines().find_map(|l| {
        let (begin, end) = l.strip_prefix("range 0x")?.split_once(" 0x")?;
        Some(u64::from_str_radix(begin, 16).ok()?..u64::from_str_radix(end, 16).ok()?)
    });
    let (Some(range), true) = (range, output.status.success() && text.contains("vreg ok")) else {
        return Err(format!("the fixture failed: {}", text.trim_end()));
    };
    let mut inside = false;
    let mut seen = BTreeSet::new();
    let (mut direct, mut far) = (0usize, Vec::new());
    for line in asm.lines() {
        if let Some(header) = line.trim_start().strip_prefix("-- ") {
            let pc = header
                .strip_prefix("guest addr 0x")
                .and_then(|h| h.split_whitespace().next())
                .and_then(|h| u64::from_str_radix(h, 16).ok());
            inside = pc.is_some_and(|pc| range.contains(&pc));
            seen.extend(pc.filter(|pc| range.contains(pc)));
        } else if inside {
            // address, encoding, mnemonic, operands
            let mut words = line.split_whitespace().skip(2);
            let (mnemonic, operands) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            if operands.ends_with("(s0)") {
                direct += 1;
            }
            if mnemonic == "add" && operands.split(',').skip(1).any(|r| r == "s0") {
                far.push(line.trim().to_owned());
            }
        }
    }
    let insns = (range.end - range.start) / 4;
    if seen.len() as u64 != insns {
        return Err(format!(
            "the log holds {} of the loop's {insns} guest instructions",
            seen.len()
        ));
    }
    if direct == 0 {
        return Err("no access off env in the loop's host code: the log was not read".to_owned());
    }
    if let Some(first) = far.first() {
        return Err(format!(
            "{} env offsets built in a register, first: {first}",
            far.len()
        ));
    }
    Ok(format!(
        "{insns} guest instructions, {direct} accesses by immediate offset off env, none built in a register"
    ))
}

/// Check 15: the fixture is right and no `slli`/`srli` by 32 or 48 is in the host code of its range.
fn zext_result(output: &Output, asm: &str) -> Result<String, String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let range = text.lines().find_map(|l| {
        let (begin, end) = l.strip_prefix("range 0x")?.split_once(" 0x")?;
        Some(u64::from_str_radix(begin, 16).ok()?..u64::from_str_radix(end, 16).ok()?)
    });
    let (Some(range), true) = (range, output.status.success() && text.contains("zext ok")) else {
        return Err(format!("the fixture failed: {}", text.trim_end()));
    };
    let mut inside = false;
    let mut seen = BTreeSet::new();
    let mut shifts = 0usize;
    for line in asm.lines() {
        if let Some(header) = line.trim_start().strip_prefix("-- ") {
            let pc = header
                .strip_prefix("guest addr 0x")
                .and_then(|h| h.split_whitespace().next())
                .and_then(|h| u64::from_str_radix(h, 16).ok());
            inside = pc.is_some_and(|pc| range.contains(&pc));
            seen.extend(pc.filter(|pc| range.contains(pc)));
        } else if inside {
            let mut words = line.split_whitespace().skip(2);
            let (mnemonic, operands) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            if matches!(mnemonic, "slli" | "srli")
                && (operands.ends_with(",32") || operands.ends_with(",48"))
            {
                shifts += 1;
            }
        }
    }
    let insns = (range.end - range.start) / 4;
    if seen.len() as u64 != insns {
        return Err(format!(
            "the log holds {} of the {insns} guest instructions",
            seen.len()
        ));
    }
    if shifts != 0 {
        return Err(format!(
            "{shifts} zero-extension shifts in {insns} guest instructions"
        ));
    }
    Ok(format!(
        "{insns} guest instructions, no zero-extension shift"
    ))
}

/// Check 10: both runs end in `relaxed ok` (estimates within their bound) and print the same hash lines.
fn relaxed_result(exact: &Output, relaxed: &Output) -> Result<String, String> {
    let text = |o: &Output| String::from_utf8_lossy(&o.stdout).into_owned();
    let (want, got) = (text(exact), text(relaxed));
    for (run, out, o) in [("exact", &want, exact), ("relaxed", &got, relaxed)] {
        let last = out.lines().last().unwrap_or("no output");
        if !o.status.success() || last != "relaxed ok" {
            return Err(format!("{run} run: {}: {last}", o.status));
        }
    }
    let differ: Vec<&str> = want
        .lines()
        .zip(got.lines())
        .filter(|(w, g)| w != g)
        .map(|(_, g)| g)
        .collect();
    if !differ.is_empty() || want.lines().count() != got.lines().count() {
        return Err(format!(
            "{} lines differ with -atl-relaxed-float: {}",
            differ.len(),
            differ.join("; ")
        ));
    }
    Ok(format!("{} lines equal", want.lines().count() - 1))
}

/// Check 9: every case agrees with the helper; `asm` (host blocks of the plain run) names no helper of an inline operation, and names the division helper the program calls, else the log would prove nothing.
fn fp2_result(cases: &Output, plain: &Output, asm: &str) -> Result<String, String> {
    let text = String::from_utf8_lossy(&cases.stdout);
    let last = text.lines().last().unwrap_or("no output").to_owned();
    if !cases.status.success() || !last.starts_with("fp2 ok") {
        let first = text.lines().next().unwrap_or_default();
        return Err(format!("{}: {last}; first: {first}", cases.status));
    }
    if !plain.status.success() {
        return Err(format!("plain run: {}", plain.status));
    }
    let blocks = |helper: &str| asm.lines().filter(|l| l.contains(helper)).count();
    if blocks("helper_vfp_divs") == 0 {
        return Err("plain run: the log names no helper_vfp_divs, which it calls".to_owned());
    }
    for helper in FP2_HELPERS {
        let n = blocks(helper);
        if n > 0 {
            return Err(format!("plain run: {n} block(s) of {helper} ran"));
        }
    }
    Ok(last)
}

/// Check 10: the program ran every case and said so.
fn tbinval_result(output: &Output) -> Result<(), String> {
    let text = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && text == qemu_gate::TBINVAL_OK {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "{}: {} {}",
        output.status,
        text.lines().next().unwrap_or("no output"),
        stderr.lines().last().unwrap_or_default()
    ))
}

/// Check 11: the fixture judges itself; its phase lines hold the counts.
fn exclusive_result(output: &Output, lock: bool) -> Result<String, String> {
    let engine_line = String::from_utf8_lossy(&output.stderr)
        .lines()
        .any(|l| l == CAS16_LOCK_LINE);
    if engine_line != lock {
        return Err(format!(
            "{}: the engine line `{CAS16_LOCK_LINE}` {}",
            output.status,
            if lock { "is missing" } else { "is there" }
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().collect();
    match lines.split_last() {
        Some((&"exclusive: ok", phases)) if output.status.success() => Ok(phases.join("; ")),
        _ => Err(format!("{}: {}", output.status, lines.join("; "))),
    }
}

/// Check 5: every fixture line `ok`, and the engine's generated code holds V instructions exactly when V=1 (`in_asm` logs the blocks the outer QEMU translates, the inner one's generated code among them).
fn engine_result(output: &Output, asm: &str, v: bool) -> Result<String, String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let (ok, bad): (Vec<&str>, Vec<&str>) = text.lines().partition(|l| l.ends_with(" ok"));
    if !output.status.success() || !bad.is_empty() || ok.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{} of {} checks ok; {} ({}) {}",
            ok.len(),
            ok.len() + bad.len(),
            bad.join(", "),
            output.status,
            stderr.lines().last().unwrap_or_default()
        ));
    }
    match (v, v_instructions(asm)) {
        (true, 0) => {
            Err("V probed, but no V instruction ran: the vector path was not taken".to_owned())
        }
        (false, n) if n > 0 => Err(format!("no V, yet {n} V instructions translated")),
        (_, n) => Ok(format!(
            "{} checks ok, {n} V instructions translated",
            ok.len()
        )),
    }
}

fn guest_cpu_result(output: &Output, tier: &str) -> Result<String, String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let red: Vec<&str> = ["spike: (q) ok", "spike: (z) ok", "spike: (r) ok"]
        .into_iter()
        .filter(|want| !text.lines().any(|l| l == *want))
        .collect();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find_map(|l| l.strip_prefix("atl-engine: guest cpu "));
    match (output.status.success() && red.is_empty(), line) {
        (true, Some(cpu)) => Ok(format!("tier {tier}: {cpu}")),
        _ => Err(format!(
            "tier {tier}: missing {red:?}, tier line {line:?} ({}); {} {}",
            output.status,
            text.lines().last().unwrap_or_default(),
            stderr.lines().last().unwrap_or_default()
        )),
    }
}

fn unwind_result(output: &Output, vlenb: u64) -> Result<String, String> {
    let text = String::from_utf8_lossy(&output.stdout);
    let got = text
        .lines()
        .find_map(|l| l.strip_prefix("vlenb "))
        .map(str::trim);
    let frames = text
        .lines()
        .find(|l| l.starts_with("frames "))
        .unwrap_or("no frames line");
    if got != Some(vlenb.to_string().as_str()) {
        return Err(format!(
            "unwinder vlenb {got:?}, the probe's {vlenb} ({}); {frames}",
            output.status
        ));
    }
    if !output.status.success() {
        return Err(format!("{frames} ({})", output.status));
    }
    Ok(format!("vlenb {vlenb}, {frames}"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;

    fn out(stdout: &str, status: ExitStatus) -> Output {
        Output {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn model(cpu: &str, baseline: bool) -> Model {
        Model {
            label: cpu.to_owned(),
            cpu: cpu.to_owned(),
            baseline,
        }
    }

    const ISA: &str = "rv64gc_zba_zbb";

    /// Lines as the fixture printed them under QEMU 10.0.13 on 2026-11-19 (baseline, QEMU's `rv64`, rva23u64 vlen=128).
    #[test]
    fn probe_judges_the_tier_by_what_it_probed() {
        let closure = arches::isa_closure(ISA).unwrap();
        let sigill = ExitStatus::from_raw(SIGILL);
        let base = parse_probe(&out("hwcap acdfim\nhwprobe fd c zba zbb\n", sigill)).unwrap();
        assert!(probe_result(&base, &model("b", true), &closure, ISA).is_ok());
        // QEMU's default rv64 as the baseline (--break baseline): extensions past the row
        let wide = parse_probe(&out(
            "hwcap acdfim\nhwprobe fd c zba zbb zbs zicboz zbc zihintntl zfa\n",
            sigill,
        ))
        .unwrap();
        let e = probe_result(&wide, &model("rv64", true), &closure, ISA).unwrap_err();
        assert!(e.contains("past the row"), "{e}");
        // a model without V whose vsetvli ran: the control did not fire
        let ran = parse_probe(&out(
            "hwcap acdfim\nhwprobe fd c zba zbb\nvlenb 16\n",
            ExitStatus::from_raw(0),
        ))
        .unwrap();
        assert!(probe_result(&ran, &model("b", true), &closure, ISA).is_err());
        let v = parse_probe(&out(
            "hwcap acdfimv\nhwprobe fd c v zba zbb zbs\nvlenb 16\n",
            ExitStatus::from_raw(0),
        ))
        .unwrap();
        assert!(probe_result(&v, &model("rva23u64,vlen=128", false), &closure, ISA).is_ok());
        let e = probe_result(&v, &model("rva23u64,vlen=256", false), &closure, ISA).unwrap_err();
        assert!(e.contains("vlen=256"), "{e}");
    }

    /// `in_asm` lines as QEMU 10.0.13 prints them; a scalar `vsub`-like name without a vector operand is not counted.
    #[test]
    fn v_instructions_counts_vector_ops_only() {
        let asm = "0x00007f1c2a3b4c10:  0c0072d7          vsetvli                 t0,zero,e8,m1,ta,ma\n0x00007f1c2a3b4c14:  02058407          vle8.v                  v8,(a1)\n0x00007f1c2a3b4c18:  00b50533          add                     a0,a0,a1\n";
        assert_eq!(v_instructions(asm), 2);
        assert_eq!(v_instructions(""), 0);
    }

    #[test]
    fn zlib_needs_v_code_exactly_with_v() {
        let ok = out(
            "tier v=1\nadler32 11 sizes ok\nroundtrip 11 sizes ok\n",
            ExitStatus::from_raw(0),
        );
        let asm = "0x10:  0c0072d7          vsetvli                 t0,zero,e8,m1,ta,ma\n";
        assert!(zlib_result(&ok, asm, true).is_ok());
        assert!(
            zlib_result(&ok, "", true)
                .unwrap_err()
                .contains("no V instruction")
        );
        assert!(zlib_result(&ok, asm, false).is_err());
    }

    #[test]
    fn misaligned_needs_the_split_and_clean_checks() {
        let asm = "0x0:  0074ff13          andi                    t5,s1,7\n\
                   0x4:  060f1e63          bnez                    t5,124\n\
                   0x8:  0004b903          ld                      s2,0(s1)\n\
                   0xc:  0014ff13          andi                    t5,s1,1\n\
                   0x10: 060f1e63          bnez                    t5,124\n";
        assert_eq!(alignment_tests(asm), 1);
        let ok = "misaligned: 2 checks, 0 failures".to_owned();
        let bad = "FAIL: ldr x +1\nmisaligned: 2 checks, 1 failures".to_owned();
        assert!(misaligned_result(&[(true, ok.clone(), 0), (true, ok.clone(), 9)]).is_ok());
        assert!(misaligned_result(&[(true, ok.clone(), 3), (true, ok.clone(), 3)]).is_err());
        assert!(misaligned_result(&[(true, ok.clone(), 0), (false, bad, 9)]).is_err());
    }

    /// `out_asm` lines in the shape QEMU prints for a riscv64 host.
    #[test]
    fn vreg_needs_every_instruction_and_no_built_offset() {
        let ran = out("range 0x400 0x408\nvreg ok\n", ExitStatus::default());
        let log = |second: &str| {
            format!(
                "OUT: [size=64]\n  -- guest addr 0x0000000000000400 + tb prologue\n0x7f00:  2a04b603          ld              a2,672(s0)\n  -- guest addr 0x0000000000000404\n0x7f04:  {second}\n  -- tb slow paths + alignment\n0x7f08:  9fa2              add             t6,t6,s0\n"
            )
        };
        assert!(vreg_result(&ran, &log("28c43823          sd              a2,656(s0)")).is_ok());
        let far = vreg_result(&ran, &log("9fa2              add             t6,t6,s0"));
        assert!(far.unwrap_err().contains("built in a register"));
        let short = vreg_result(&ran, "  -- guest addr 0x0000000000000400\n");
        assert!(short.unwrap_err().contains("1 of the loop's 2"));
    }

    #[test]
    fn fp2_needs_agreement_and_no_helper() {
        let ok = || ExitStatus::default();
        let cases = out("fp2 ok, 9 cases, 0 wrong\n", ok());
        let plain = out("fp2 plain 0\n", ok());
        let div = "IN: target_arm_helper_vfp_divs\n";
        assert!(fp2_result(&cases, &plain, div).is_ok());
        assert!(fp2_result(&cases, &plain, "").is_err());
        let ran = format!("{div}IN: target_arm_helper_vfp_muls\n");
        assert!(fp2_result(&cases, &plain, &ran).is_err());
        let wrong = out("fp2 wrong, 9 cases, 1 wrong\n", ok());
        assert!(fp2_result(&wrong, &plain, div).is_err());
    }

    #[test]
    fn tbinval_needs_the_ok_line_and_exit_0() {
        let ok = "tbinval: ok
";
        assert!(tbinval_result(&out(ok, ExitStatus::from_raw(0))).is_ok());
        assert!(tbinval_result(&out(ok, ExitStatus::from_raw(1 << 8))).is_err());
        let failed = out(
            "tbinval: FAIL ret-deep
",
            ExitStatus::from_raw(1 << 8),
        );
        assert!(
            tbinval_result(&failed)
                .unwrap_err()
                .contains("FAIL ret-deep")
        );
        // died before its line
        assert!(tbinval_result(&out("", ExitStatus::from_raw(0))).is_err());
    }

    #[test]
    fn engine_needs_every_check_and_v_code_exactly_with_v() {
        let exit = |code: i32| ExitStatus::from_raw(code << 8);
        let asm = "0x10:  0c0072d7          vsetvli                 t0,zero,e8,m1,ta,ma
";
        let good = out(
            "orr.8h ok
strrchr ok
",
            exit(0),
        );
        assert!(engine_result(&good, asm, true).is_ok());
        assert!(engine_result(&good, "", false).is_ok());
        assert!(engine_result(&good, "", true).is_err());
        assert!(engine_result(&good, asm, false).is_err());
        // the unpatched backend on a core with V
        let wrong = out(
            "orr.8h wrong
strrchr ok
",
            exit(1),
        );
        assert!(
            engine_result(&wrong, asm, true)
                .unwrap_err()
                .contains("orr.8h wrong")
        );
        // died before its first line
        assert!(engine_result(&out("", exit(0)), asm, true).is_err());
    }

    #[test]
    fn exclusive_needs_the_engine_line_exactly_in_lock_mode() {
        let run = |stderr: &str, ok: &str| {
            let mut o = out(ok, ExitStatus::from_raw(0));
            o.stderr = stderr.as_bytes().to_vec();
            o
        };
        let line = "atl-engine: cas16 lock\n";
        assert!(exclusive_result(&run(line, "exclusive: ok\n"), true).is_ok());
        assert!(exclusive_result(&run("", "exclusive: ok\n"), false).is_ok());
        assert!(exclusive_result(&run("", "exclusive: ok\n"), true).is_err());
        assert!(exclusive_result(&run(line, "exclusive: ok\n"), false).is_err());
        assert!(exclusive_result(&run(line, "exclusive: FAIL\n"), true).is_err());
    }

    #[test]
    fn unwind_needs_the_probed_vlenb_and_main() {
        let good = out("vlenb 0\nframes 7 main at #3\n", ExitStatus::from_raw(0));
        assert!(unwind_result(&good, 0).is_ok());
        assert!(unwind_result(&good, 16).is_err());
        // before patch 0002 on a core without V: SIGILL inside the handler, nothing printed
        let died = out("", ExitStatus::from_raw(SIGILL));
        assert!(unwind_result(&died, 0).is_err());
    }
}
