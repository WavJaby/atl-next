// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test rv-art --host <riscv64 host>`: the host build's ART (libart, atl-app-launcher) under qemu-user in this build machine, once per CPU model. The CPU-only proof that the build's isa is all ART needs: hand-written asm (nterp, entrypoints) and the JIT's emitted code.
//!
//! Models: `baseline` = the host row's isa as QEMU `rv64i` + exactly its extensions (xtask user_qemu.rs `baseline_cpu`); `--model` adds QEMU `-cpu` strings.
//! Checks, each per model (ART from the host's boot image, no binder: host_art.rs `art_command` with qemu in front):
//! 1. hello: `RvArt hello` prints its line (runtime start, class init interpreted, libcore natives).
//!    boot image: `RvArt image` finds boot.oat mapped, so ART accepted the image the host's dex2oat wrote under qemu (host_art.rs `boot_image`); without it ART only logs and runs imageless. Red: `--break no-image`.
//! 2. nterp: `RvArt loop` with `-Xusejit:false` prints the sum this file recomputes ([`expected_sum`]), and QEMU translated guest code inside libart's `ExecuteNterpImpl..EndExecuteNterpImpl` (`-d in_asm -dfilter`; libart's load address from a `-strace` run, every run under `setarch -R`: with host ASLR qemu-user's guest mmaps move between runs; each filtered run straces too and must see the same address).
//!    Control: `-Xint` (interpret-only: ART's switch interpreter, nterp.cc `CanRuntimeUseNterp`) translates no block there, so the probe responds to nterp use.
//! 4. app odex: the host's dex2oat compiles the fixture's dex ahead as artd does, with `dalvik.vm.isa.<isa>.features` / `.variant` read from the property area the host build's own atl-property-service writes (cross built, run under qemu: the values atld's area holds).
//!    The odex's header may claim only the row's isa (xtask isa_gate.rs), and `RvArt odex` under the model finds it mapped and prints the gate's sum from its code. Without the property dex2oat takes rv64gcv_zba_zbb_zbs: red (`--break no-isa-features` drops it).
//! 3. jit: `RvArt loop` with `-Xusejit:true -verbose:jit` prints the same sum, and ART logged an Optimized compile of `RvArt.hot` (`Compiling method ... kind=Optimized`, `Compilation of ... took`, `JIT added (kind=Optimized)`) and no `Failed to compile`. The baseline code's hotness counter requests that compile: hot() makes a call CHA cannot resolve (RvArt.java `OPS`). A JIT that emits an extension the model lacks ends in SIGILL.
//!
//! Negative control, by hand: a build whose isa has an extension the model lacks must fail check 1 by SIGILL (proves the model lacks it).
//! Limit: the runtime's property area (checks 1-3) comes from the build machine's atl-property-service (its abilist is the build machine's); no check here reads the abilist.
//! Needs: `cargo xtask native --host <host> --for rv-art`; this checkout's build-machine build (Java tools, boot jars); the `qemu-user` and `setarch` deps rows; the host row's sysroot.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};
use object::{Object, ObjectSymbol};

use crate::host_art::{ArtRun, HostArt, JavaFixture, NO_BINDER};
use xtask::user_qemu::UserQemu;

use crate::{arches, verdict};

const CMD: &str = "rv-art";
/// The package of the area check 4 reads dex2oat's flags from.
const PROPERTY_SERVICE: &str = "atl-property-service";
const FIXTURE: &str = "xtask-harness/testdata/rv-art/java";
const CLASS: &str = "RvArt";
/// The fixture's hot method as ART's PrettyMethod names it (the `-verbose:jit` lines).
const HOT: &str = "long RvArt.hot(int)";
/// hot()'s argument (RvArt.java `hot` loop bound): back-edges per call.
const HOT_N: i32 = 10_000;
/// ART's default optimize threshold (runtime/jit/jit_options.cc `kJitDefaultOptimizeThreshold`): the baseline hotness budget, one unit per loop back-edge (`MaybeIncrementHotness`); zero enqueues the Optimized compile.
const OPTIMIZE_THRESHOLD: u32 = 0xffff;
/// Calls of baseline-coded hot() that spend the budget: ceil(OPTIMIZE_THRESHOLD / HOT_N) = 7.
const OPTIMIZE_CALLS: u32 = OPTIMIZE_THRESHOLD.div_ceil(HOT_N as u32);
/// hot()'s calls per loop run (RvArt.java `main`). OPTIMIZE_CALLS of them spend the budget in baseline code; the calls after the Optimized install run the Optimized code. 200 is a margin over OPTIMIZE_CALLS (const assert: REPS > OPTIMIZE_CALLS) for the calls before the baseline install.
const REPS: u32 = 200;
const _: () = assert!(REPS > OPTIMIZE_CALLS);
/// RvArt.java `Xor.apply` / `Add.apply` constants (even / odd i).
const XOR_K: i64 = 0x5bd1_e995;
const ADD_K: i64 = 0x27d4_eb2d;
/// The staged ART root, under the build dir.
const STAGE: &str = "rv-art-art";
/// nterp's code range in libart (nterp.cc `ExecuteNterpImpl` / `EndExecuteNterpImpl`).
const NTERP_START: &str = "ExecuteNterpImpl";
const NTERP_END: &str = "EndExecuteNterpImpl";

#[derive(clap::Args)]
pub struct Args {
    /// The host: an arches.toml riscv64 `[host]` row or one of its variants (`riscv64-gc`).
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir for --host).
    #[arg(long)]
    out: Option<PathBuf>,
    /// The build-machine build holding the Java tools and boot jars (default: this checkout's build dir).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Deliberate break that must turn the gate red: `no-image` runs without the generated boot image, `no-isa-features` compiles the app without the property's ISA features.
    #[arg(long, value_parser = ["no-image", "no-isa-features"])]
    r#break: Option<String>,
    /// QEMU `-cpu` strings run besides the derived baseline.
    #[arg(long = "model")]
    models: Vec<String>,
    /// Print each command and its full output.
    #[arg(long)]
    verbose: bool,
}

/// What every run of one model shares.
struct Runner<'a> {
    art: &'a HostArt,
    fixture: &'a JavaFixture,
    qemu: UserQemu,
    lib_path: String,
    work: PathBuf,
}

impl Runner<'_> {
    /// `RvArt <mode>` under the model with VM options `vm`; `qemu` = extra QEMU options before the guest program.
    fn run(&self, qemu: &[String], vm: &[&str], mode: &[&str]) -> Result<ArtRun> {
        let mut own = self.qemu.words(qemu);
        own.push(self.art.launcher.display().to_string());
        own.extend(NO_BINDER.iter().map(|s| s.to_string()));
        let own: Vec<&str> = own.iter().map(String::as_str).collect();
        let fx = self.fixture;
        let mut cmd: Command = self.art.art_command(
            Path::new(own[0]),
            &own[1..],
            &fx.work.join("data"),
            (&fx.area.0, &fx.area.1),
        );
        // qemu-user is static: the guest reads the library path; the sysroot's multiarch dir holds libc++ and libunwind
        cmd.env("LD_LIBRARY_PATH", &self.lib_path)
            .args(vm)
            .arg("-cp")
            .arg(&fx.dex)
            .arg(CLASS)
            .args(mode);
        self.art.run(&mut cmd)
    }

    /// libart's load address: the first mmap of the fd its openat returned, from a `-strace` run of `hello`.
    fn libart_base(&self) -> Result<std::result::Result<u64, String>> {
        let run = self.run(&["-strace".to_owned()], &[], &["hello"])?;
        Ok(libart_base(&run.stderr).ok_or_else(|| {
            format!(
                "no libart openat + mmap in -strace output ({})",
                run.failure()
            )
        }))
    }

    /// The run with QEMU logging each translated block inside `range` (absolute guest addresses, libart at `base`); the number of blocks logged.
    /// The run straces too: a libart base other than `base` (layout not reproduced) is an error, not a count.
    fn blocks_in(
        &self,
        base: u64,
        range: (u64, u64),
        tag: &str,
        vm: &[&str],
        mode: &[&str],
    ) -> Result<(ArtRun, std::result::Result<usize, String>)> {
        let log = self.work.join(format!("{tag}.in_asm"));
        let qemu = vec![
            "-strace".to_owned(),
            "-d".to_owned(),
            "in_asm".to_owned(),
            "-D".to_owned(),
            log.display().to_string(),
            "-dfilter".to_owned(),
            format!("{:#x}+{:#x}", range.0, range.1 - range.0),
        ];
        let run = self.run(&qemu, vm, mode)?;
        // with -D, qemu writes the -strace lines into the log too (qemu_log), unfiltered by -dfilter
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let seen = libart_base(&text);
        if seen != Some(base) {
            let err = format!(
                "{tag}: libart at {seen:x?}, not {base:#x} as in the -strace run: layout not reproduced"
            );
            return Ok((run, Err(err)));
        }
        Ok((
            run,
            Ok(text.lines().filter(|l| l.starts_with("IN:")).count()),
        ))
    }
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let arches_table = arches::load(root)?;
    let row = arches::host(&arches_table, &args.host)?;
    let emulator = UserQemu::of(root, &row)?;
    let isa = row.host.isa.as_deref().context("a cross host has an isa")?;
    let out = crate::build_state::gate_out(root, args.out.as_deref(), &args.host, CMD)?;
    let java_out = crate::out::out_dir(root, args.java_out.as_deref())?;
    let property_service = crate::host_art::build_property_service(root, &java_out.join("cargo"))?;
    let mut art = HostArt::new(
        root,
        &args.host,
        Some(&java_out),
        &out,
        STAGE,
        &property_service,
        args.verbose,
    )?;
    // every check runs as the zygote does: from the host's own boot image
    art.use_boot_image(root, &out, &args.host)?;
    if args.r#break.as_deref() == Some("no-image") {
        std::fs::remove_dir_all(out.join(STAGE).join("framework"))?;
    }
    let work = out.join(CMD);
    let fixture = art.compile(&root.join(FIXTURE), &work)?;
    let lib_path = emulator.lib_path(&art.lib_path);
    let nterp = nterp_range(&out.join("device/libart/libart.so"))?;
    let expected = format!("rv-art sum {}", expected_sum());

    let (odex, claim_fails) = app_odex(root, &out, &art, &emulator, &row, &fixture, args)?;
    let mut models = vec![(format!("baseline {isa}"), emulator.cpu.clone())];
    models.extend(args.models.iter().map(|m| (m.clone(), m.clone())));
    let mut fails = claim_fails;
    for (label, cpu) in &models {
        println!("model {label}: -cpu {cpu}");
        let run = Runner {
            art: &art,
            fixture: &fixture,
            qemu: emulator.with_cpu(cpu),
            lib_path: lib_path.clone(),
            work: work.clone(),
        };
        let mut model_fails = Vec::new();
        let mut check = |name: &str, r: std::result::Result<String, String>| match r {
            Ok(detail) => println!("  {name}: PASS {detail}"),
            Err(e) => {
                println!("  {name}: FAIL {e}");
                model_fails.push(format!("[{label}] {name}: {e}"));
            }
        };
        let hello = run.run(&[], &[], &["hello"])?;
        check("hello", printed(&hello, "rv-art hello"));
        let image = run.run(&[], &[], &["image"])?;
        check("boot image", printed(&image, "rv-art image true"));
        let loop_args = ["loop", &REPS.to_string()].map(str::to_owned);
        let loop_args: Vec<&str> = loop_args.iter().map(String::as_str).collect();
        match run.libart_base()? {
            Err(e) => check("nterp", Err(e)),
            Ok(base) => {
                let range = (base + nterp.0, base + nterp.1);
                let (on, on_blocks) =
                    run.blocks_in(base, range, "nterp", &["-Xusejit:false"], &loop_args)?;
                let (int, int_blocks) =
                    run.blocks_in(base, range, "xint", &["-Xint"], &["hello"])?;
                check(
                    "nterp",
                    on_blocks.and_then(|on_n| {
                        int_blocks.and_then(|int_n| {
                            nterp_result(
                                &printed(&on, &expected),
                                on_n,
                                &printed(&int, "rv-art hello"),
                                int_n,
                            )
                        })
                    }),
                );
            }
        }
        let odex_run = run.run(&[], &["-Xusejit:false"], &["odex", &REPS.to_string()])?;
        check(
            "app odex",
            printed(&odex_run, &format!("rv-art odex {odex} mapped true"))
                .and_then(|_| printed(&odex_run, &expected)),
        );
        let jit = run.run(&[], &["-Xusejit:true", "-verbose:jit"], &loop_args)?;
        check(
            "jit",
            printed(&jit, &expected).and_then(|_| jit_result(&jit.stderr)),
        );
        println!(
            "{}",
            verdict::gate(&format!("{CMD}[{label}]"), &model_fails)
        );
        fails.extend(model_fails);
    }
    println!("{}", verdict::gate(CMD, &fails));
    Ok(if fails.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Check 4's compile: the fixture's odex beside its dex, its claim judged against the row's isa; (the odex's file name, the claim's failures).
fn app_odex(
    root: &Path,
    out: &Path,
    art: &HostArt,
    emulator: &UserQemu,
    row: &arches::HostRow<'_>,
    fixture: &JavaFixture,
    args: &Args,
) -> Result<(String, Vec<String>)> {
    let (mut build, release) = xtask::cdylib::release_build(root, out, &[PROPERTY_SERVICE])?;
    let status = build.status().context("running cargo build")?;
    ensure!(
        status.success(),
        "building {PROPERTY_SERVICE} for {}",
        row.name
    );
    let area = fixture.work.join("host-properties");
    let made = emulator
        .command(&release.join(PROPERTY_SERVICE), &art.lib_path)
        .arg("--build-prop")
        .arg(&art.build_prop)
        .args(["--linear-tier", "dmabuf-heap", "--out"])
        .arg(&area)
        .output()
        .context("running the host's atl-property-service")?;
    ensure!(
        made.status.success(),
        "{PROPERTY_SERVICE} under qemu: {}: {}",
        made.status,
        String::from_utf8_lossy(&made.stderr)
    );
    let props = atl_property_service::entries(&std::fs::read(&area)?)?;
    let prop = |name: &str| {
        let full = format!("dalvik.vm.isa.{}.{name}", row.arch_name);
        props
            .iter()
            .find(|(n, v)| *n == full && !v.is_empty())
            .map(|(_, v)| v.clone())
    };
    let dir = fixture.dex.parent().context("the dex has a dir")?;
    let stem = fixture.dex.file_stem().context("the dex has a name")?;
    let name = format!("{}.odex", stem.to_string_lossy());
    let oat_dir = dir.join("oat").join(row.arch_name);
    std::fs::create_dir_all(&oat_dir)?;
    let odex = oat_dir.join(&name);
    // a file left by an earlier run must not answer for this one
    if odex.exists() {
        std::fs::remove_file(&odex)?;
    }
    let mut cmd = art.app_dex2oat(out, emulator, &fixture.work.join("data"));
    cmd.arg(format!("--instruction-set={}", row.arch_name));
    // AOSP artd (AddCompilerConfigFlags): each flag only when its property is set
    let features = match args.r#break.as_deref() {
        Some("no-isa-features") => None,
        _ => prop("features"),
    };
    if let Some(f) = &features {
        cmd.arg(format!("--instruction-set-features={f}"));
    }
    if let Some(v) = prop("variant") {
        cmd.arg(format!("--instruction-set-variant={v}"));
    }
    cmd.arg("--compiler-filter=speed")
        .arg("--class-loader-context=PCL[]")
        .arg(format!("--dex-file={}", fixture.dex.display()))
        .arg(format!("--dex-location={}", fixture.dex.display()))
        .arg(format!("--oat-file={}", odex.display()));
    let done = cmd.output().context("running the host's dex2oat")?;
    ensure!(
        done.status.success() && odex.is_file(),
        "dex2oat: {}: {}",
        done.status,
        String::from_utf8_lossy(&done.stderr)
    );
    let judged = xtask::isa_gate::check_tree_file(
        &name,
        &name,
        &std::fs::read(&odex)?,
        &row.host,
        &xtask::isa_tiers::load(root)?,
    )?
    .context("the odex is no riscv64 ELF")?;
    let claim = judged.claim.context("the odex claims no ISA")?;
    let shown = features.as_deref().unwrap_or("unset");
    if judged.violations.is_empty() {
        println!("app odex claim: PASS {claim} (features {shown})");
    } else {
        println!(
            "app odex claim: FAIL {} (features {shown})",
            judged.violations.join("; ")
        );
    }
    let fails = judged
        .violations
        .into_iter()
        .map(|v| format!("app odex: {v}"))
        .collect();
    Ok((name, fails))
}

/// Ok when `run` exited 0 and printed `line`; else why not (a signal named: SIGILL is the missing-extension answer).
fn printed(run: &ArtRun, line: &str) -> std::result::Result<String, String> {
    if run.ok && run.stdout.lines().any(|l| l.trim() == line) {
        Ok(format!("`{line}`"))
    } else if let Some(sig) = run.signal {
        Err(format!(
            "signal {sig}{} ({})",
            if sig == 4 { " SIGILL" } else { "" },
            run.failure()
        ))
    } else {
        Err(format!("no `{line}` in stdout: {}", run.failure()))
    }
}

/// Check 2: the nterp run printed the sum with blocks in nterp's range, the -Xint control ran with none there.
fn nterp_result(
    on: &std::result::Result<String, String>,
    on_blocks: usize,
    int: &std::result::Result<String, String>,
    int_blocks: usize,
) -> std::result::Result<String, String> {
    let on = on.as_ref().map_err(|e| format!("-Xusejit:false: {e}"))?;
    int.as_ref().map_err(|e| format!("-Xint control: {e}"))?;
    ensure_blocks(on_blocks, int_blocks)?;
    Ok(format!(
        "{on}, {on_blocks} translated blocks in nterp; -Xint control 0"
    ))
}

fn ensure_blocks(on: usize, int: usize) -> std::result::Result<(), String> {
    if on == 0 {
        return Err(
            "-Xusejit:false translated no block in nterp's range: nterp did not run".to_owned(),
        );
    }
    if int != 0 {
        return Err(format!(
            "-Xint control translated {int} blocks in nterp's range: the probe does not tell nterp from the switch interpreter"
        ));
    }
    Ok(())
}

/// Check 3's log part: an Optimized compile of hot() was requested, finished and committed; no compile of hot() failed.
fn jit_result(stderr: &str) -> std::result::Result<String, String> {
    let has = |what: &str| stderr.lines().any(|l| l.contains(what));
    let compiling = format!("Compiling method {HOT}");
    let optimized = format!("{compiling} kind=Optimized");
    let committed = format!("JIT added (kind=Optimized) {HOT}@");
    if has(&format!("Failed to compile method {HOT}")) {
        return Err(format!("ART logged a failed compilation of {HOT}"));
    }
    if !has(&optimized) || !has(&format!("Compilation of {HOT} took")) || !has(&committed) {
        return Err(format!(
            "no Optimized compile of {HOT}: want `{optimized}`, `Compilation of {HOT} took` and `{committed}` in -verbose:jit output"
        ));
    }
    let kinds: BTreeSet<&str> = stderr
        .lines()
        .filter(|l| l.contains(&compiling))
        .filter_map(|l| l.split("kind=").nth(1))
        .map(str::trim)
        .collect();
    Ok(format!(
        "{HOT} compiled ({})",
        kinds.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

/// libart's load address from qemu `-strace` lines: `openat(...libart.so...) = <fd>`, then the first `mmap(...,<fd>,0) = <addr>`.
fn libart_base(strace: &str) -> Option<u64> {
    let mut fd: Option<String> = None;
    for line in strace.lines() {
        match &fd {
            None if line.contains("openat(") && line.contains("/libart.so\"") => {
                fd = line
                    .rsplit_once(" = ")
                    .map(|(_, v)| v.trim().to_owned())
                    .filter(|v| !v.starts_with('-'));
            }
            Some(f) if line.contains("mmap(") && line.contains(&format!(",{f},0)")) => {
                let addr = line.rsplit_once(" = ")?.1.trim();
                return u64::from_str_radix(addr.trim_start_matches("0x"), 16).ok();
            }
            _ => {}
        }
    }
    None
}

/// nterp's [start, end) as offsets in libart (its symbol table; lld links the first PT_LOAD at vaddr 0, so offset = vaddr).
fn nterp_range(libart: &Path) -> Result<(u64, u64)> {
    let data = std::fs::read(libart).with_context(|| format!("reading {}", libart.display()))?;
    let file =
        object::File::parse(&*data).with_context(|| format!("parsing {}", libart.display()))?;
    let find = |name: &str| {
        file.symbols()
            .chain(file.dynamic_symbols())
            .find(|s| s.name() == Ok(name))
            .map(|s| s.address())
            .with_context(|| format!("{}: no symbol {name}", libart.display()))
    };
    let (start, end) = (find(NTERP_START)?, find(NTERP_END)?);
    ensure!(
        start < end,
        "{}: {NTERP_START} {start:#x} not below {NTERP_END} {end:#x}",
        libart.display()
    );
    Ok((start, end))
}

/// The loop run's printed sum: RvArt.java `main` over `hot`, in Java's wrapping long arithmetic.
fn expected_sum() -> i64 {
    (0..REPS).fold(0i64, |r, _| r.wrapping_add(hot(HOT_N)))
}

/// RvArt.java `hot`, transcribed: `>>>` = logical shift, `+=`/`*` wrap, `Integer.bitCount` = count_ones, `OPS[i & 1].apply` = Xor (even i) / Add (odd i).
fn hot(n: i32) -> i64 {
    let mut a = [0i64; 64];
    let mut s: i64 = 0;
    for i in 0..n {
        let li = i64::from(i);
        s = s.wrapping_add(li.wrapping_mul(li) ^ ((s as u64 >> 3) as i64));
        s = s.rotate_left(7).wrapping_add(i64::from(i.count_ones()));
        let k = (i & 63) as usize;
        a[k] = a[k].wrapping_add(s.max(li).wrapping_sub(s.min(-li)));
        s = if (i & 1) == 0 {
            s ^ XOR_K
        } else {
            s.wrapping_add(ADD_K)
        };
    }
    s ^ a.iter().fold(0, |t, v| t ^ v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libart_base_from_qemu_strace() {
        let log = "10 openat(AT_FDCWD,\"/o/lib64/libc++.so\",O_RDONLY|O_CLOEXEC) = 3\n10 mmap(NULL,4096,PROT_READ,MAP_PRIVATE,3,0) = 0x0000002000000000\n10 openat(AT_FDCWD,\"/o/lib64/libart.so\",O_RDONLY|O_CLOEXEC) = 4\n10 read(4,0x1,832) = 832\n10 mmap(NULL,4096,PROT_READ,MAP_PRIVATE,3,0) = 0x0000002000100000\n10 mmap(NULL,9999,PROT_READ,MAP_PRIVATE|MAP_DENYWRITE,4,0) = 0x0000002000200000\n";
        assert_eq!(libart_base(log), Some(0x2000200000));
        // a failed open has no base
        assert_eq!(
            libart_base("1 openat(AT_FDCWD,\"/o/libart.so\",O_RDONLY) = -1 errno=2\n"),
            None
        );
    }

    #[test]
    fn nterp_probe_must_respond() {
        assert!(ensure_blocks(5, 0).is_ok());
        assert!(ensure_blocks(0, 0).unwrap_err().contains("did not run"));
        assert!(ensure_blocks(5, 1).unwrap_err().contains("does not tell"));
    }

    #[test]
    fn jit_lines() {
        let baseline = format!(
            "I jit: Compiling method {HOT} kind=Baseline\nI jit: JIT added (kind=Baseline) {HOT}@0x7fffdcab1028 ccache_size=3680B\n"
        );
        let optimized = format!(
            "I jit: Compiling method {HOT} kind=Optimized\nI jit: Compilation of {HOT} took 3ms\nI jit: JIT added (kind=Optimized) {HOT}@0x7fffdcab2000 ccache_size=4000B\n"
        );
        assert_eq!(
            jit_result(&format!("{baseline}{optimized}")).unwrap(),
            format!("{HOT} compiled (Baseline, Optimized)")
        );
        // the pre-fixture shape: a Baseline request that ART commits as Optimized is no Optimized compile
        assert!(
            jit_result(&format!(
                "I jit: Compiling method {HOT} kind=Baseline\nI jit: Compilation of {HOT} took 3ms\nI jit: JIT added (kind=Optimized) {HOT}@0x7fffdcab1028 ccache_size=3680B\n"
            ))
            .is_err()
        );
        assert!(jit_result("nothing").is_err());
        assert!(
            jit_result(&format!(
                "{baseline}{optimized}Failed to compile method {HOT} kind=Optimized\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn hot_matches_hand_steps() {
        // hot(1) by hand: i=0: s = 0, rotl 0 + 0 = 0, a[0] += 0; even i: s = 0 ^ 0x5bd1e995; result = s ^ 0.
        assert_eq!(hot(1), 0x5bd1_e995);
        // hot(2) by hand: i=0 as above; i=1: s = 0x5bd1e995 + (1 ^ (s >>> 3)) = 1733043912, rotl7 + 1 = 221829620737,
        // a[1] = 221829620738, odd i: s = 222497885998; result = s ^ a[1] = 0x6bfb2b2c. Also shell 64-bit arithmetic (not this code).
        assert_eq!(hot(2), 0x6bfb_2b2c);
    }
}
