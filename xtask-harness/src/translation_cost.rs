// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test translation-cost`: what translation costs, by kind of work. One C source of CPU workloads (xtask-harness/testdata/translation-cost/src/workloads.c), built by one NDK clang with one set of flags for two sides:
//! - translated: an arm64 library in an APK, run by ATL's QEMU engine;
//! - native: a static program of the host's own ABI, started directly. ATL loads no app library of a riscv64 host's own ISA (arches.toml `identity`), so the program stands in for one: same source, compiler, flags and libc, no ATL around it.
//!
//! GL workloads (src/gl.c, raylib's rlgl) time the whole path: app code, GL crossing, driver. Same library and flags in the app (rendering offscreen, then showing it in its window) and in a second native program, a dynamic glibc one (gl_main.c) that loads the host's EGL and GLES, offscreen only.
//!
//! The gate runs both sides on this machine and compares results only: every workload prints one line and its checksum must be equal on both sides; a GL workload's offscreen pixels too, exactly, which holds because both sides must name the same GL driver. Times are printed, never judged.
//! `--break-result` builds the arm64 side with one CPU result and one GL colour changed: the gate must fail.
//!
//! The speed run is for a board, on demand: `--pack DIR` builds two APKs (arm64 with NEON, arm64 without any 4-float vectors) and the two host programs; each prints its lines where it runs; `--table LOG..` reads them and prints the tables.
//! The one difference the flags cannot remove: arm64 has NEON, rv64gc has no vector unit. The scalar APK tells that effect from translation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use atl_layout::Layout;

use crate::atld_run::{ApkTools, NativeLibs, Package, Run, Runtime};
use crate::ndk::{self, NdkTarget};
use crate::wait::{LOOP_POLL, Miss, Wait, judge_checks, stopped_at, until_child};
use crate::{arches, host_art, out};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`, or a variant): the gate's --out, and the ABI of the native program.
    #[arg(long, required_unless_present = "table")]
    host: Option<String>,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Timed frames of each workload on both sides.
    #[arg(long, default_value_t = GATE_FRAMES, value_parser = clap::value_parser!(u32).range(1..))]
    frames: u32,
    /// Builds the speed run's files into DIR and runs nothing: `translated-simd.apk`, `translated-scalar.apk`, `native` (for --host).
    #[arg(long, value_name = "DIR", conflicts_with_all = ["table", "break_result"])]
    pack: Option<PathBuf>,
    /// Reads the workload lines of these logs (the native program's output, the APKs' app logs) and prints the table: native ms, translated ms, factor. Fails when a workload's checksums differ.
    #[arg(long, value_name = "LOG", num_args = 1.., conflicts_with = "break_result")]
    table: Vec<PathBuf>,
    /// The arm64 side computes one workload's result differently (deliberate break): its checksum check must fail.
    #[arg(long)]
    break_result: bool,
    /// Print the app's whole log.
    #[arg(long, short)]
    verbose: bool,
}

const GATE: &str = "translation-cost";
const FIXTURE: &str = "xtask-harness/testdata/translation-cost";
const PACKAGE: &str = "com.example.atltranslationcost";
/// `System.loadLibrary` in Main.java.
const LIB: &str = "libatl-translation-cost.so";
/// The translated side's arches.toml row (check's prebuild prepares its QEMU engine, gate_build.rs `qemu_engine`).
pub const GUEST: &str = "arm64";
/// The API level of the arm64 library: ATL runs apps of any level, this is the one the other window fixtures declare.
const MIN_SDK: u32 = 28;
/// Enough for the translator's code of every frame to be reused; the results are what counts.
const GATE_FRAMES: u32 = 20;
/// workloads.c's table, then gl.c's, in order.
const WORKLOADS: [&str; 8] = [
    "anim", "skin", "cull", "calls", "jobs", "gl-skin", "gl-draws", "gl-mixed",
];
/// gl.c's line naming the GL driver: the images of the two sides are compared exactly, so it must be one driver.
const RENDERER: &str = "gl renderer=";
/// Upstream directories of the GL workloads' headers: raylib's rlgl and its GLES loader, and AOSP's Khronos headers (EGL, KHR), one set for both sides.
const GL_INCLUDES: [&str; 2] = ["raylib/src", "aosp/frameworks/native/opengl/include"];
const DONE: &str = "workloads done";
/// A cold start (ART without a boot image interprets framework.jar's class init), as `xtask test app`'s limit: a hang bound, no speed check.
const LIMIT: Duration = Duration::from_secs(180);
const TAIL: usize = 30;

/// The flags of both sides: an NDK release build's `-O2`, no `-ffast-math`. `-ffp-contract=off`: clang fuses `a * b + c` by default where the ISA has it (arm64, rv64gc) and x86_64 has not, so results would differ; Unity's hot animation code holds no fused operation either.
const CFLAGS: [&str; 8] = [
    "-O2",
    "-ffp-contract=off",
    "-std=c17",
    "-D_GNU_SOURCE",
    "-Wall",
    "-Wextra",
    "-Werror",
    "-fvisibility=hidden",
];
/// The scalar arm64 build: no vectors in the source, none made by the compiler.
const SCALAR: [&str; 3] = ["-DWL_SCALAR", "-fno-vectorize", "-fno-slp-vectorize"];
/// The arm64 library only: 16-byte atomics as inline ldxp/stxp, as Unity's library has them, not the run-time choice between them and LSE.
const EXCLUSIVES: &str = "-mno-outline-atomics";

/// One `workload ...` line.
#[derive(Debug, Clone, PartialEq)]
struct Line {
    name: String,
    abi: String,
    build: String,
    frames: u32,
    cpu_us: f64,
    wall_us: f64,
    sum: String,
    /// GL workloads only.
    gpu: Option<Gpu>,
}

#[derive(Debug, Clone, PartialEq)]
struct Gpu {
    gl_cpu_us: f64,
    gpu_us: f64,
    img: String,
}

/// The workload lines of a program's output or an app's log (each behind liblog's prefix there). A line that names a workload but lacks a field is an error: a cut log must not read as a shorter one.
fn lines(text: &str) -> Result<Vec<Line>> {
    text.lines()
        .filter_map(|l| Some((l, l.split_once("workload ")?.1)))
        .map(|(whole, rest)| {
            let (name, fields) = rest.split_once(' ').unwrap_or((rest, ""));
            let fields: BTreeMap<&str, &str> = fields
                .split_whitespace()
                .filter_map(|f| f.split_once('='))
                .collect();
            let get = |k: &str| {
                fields
                    .get(k)
                    .copied()
                    .with_context(|| format!("no `{k}` in the line {whole:?}"))
            };
            Ok(Line {
                name: name.to_owned(),
                abi: get("abi")?.to_owned(),
                build: get("build")?.to_owned(),
                frames: get("frames")?.parse()?,
                cpu_us: get("cpu_us")?.parse()?,
                wall_us: get("wall_us")?.parse()?,
                sum: get("sum")?.to_owned(),
                gpu: name
                    .starts_with("gl-")
                    .then(|| -> Result<Gpu> {
                        Ok(Gpu {
                            gl_cpu_us: get("gl_cpu_us")?.parse()?,
                            gpu_us: get("gpu_us")?.parse()?,
                            img: get("img")?.to_owned(),
                        })
                    })
                    .transpose()?,
            })
        })
        .collect()
}

/// The gate's checks: each side ran every workload once with the same frames, under its ABI, and the checksums are equal.
fn judge(native: &[Line], translated: &[Line], abi: &str, guest_abi: &str) -> Vec<(String, bool)> {
    let mut rows = Vec::new();
    for name in WORKLOADS {
        let of = |side: &[Line], abi: &str| -> Option<Line> {
            let mut hits = side.iter().filter(|l| l.name == name && l.abi == abi);
            let one = hits.next().cloned();
            one.filter(|_| hits.next().is_none())
        };
        let (n, t) = (of(native, abi), of(translated, guest_abi));
        rows.push((
            format!("{name}: one {abi} line of the program"),
            n.is_some(),
        ));
        rows.push((
            format!("{name}: one {guest_abi} line of the app"),
            t.is_some(),
        ));
        if let (Some(n), Some(t)) = (n, t) {
            rows.push((
                format!(
                    "{name}: results equal ({} {}, {} {})",
                    n.abi, n.sum, t.abi, t.sum
                ),
                n.frames == t.frames && n.sum == t.sum,
            ));
            if let (Some(a), Some(b)) = (&n.gpu, &t.gpu) {
                rows.push((
                    format!("{name}: images equal ({}, {})", a.img, b.img),
                    a.img == b.img,
                ));
            }
        }
    }
    rows
}

/// The table over the lines of one native run and any arm64 runs (the mean of several runs of one build), and the workloads whose checksums differ. CPU time per frame: jobs' includes its workers'.
fn table(all: &[Line], guest_abi: &str) -> Result<(String, Vec<String>)> {
    let mean = |name: &str, side: &dyn Fn(&Line) -> bool, of: fn(&Line) -> f64| -> Option<f64> {
        let v: Vec<f64> = all
            .iter()
            .filter(|l| l.name == name && side(l))
            .map(of)
            .collect();
        (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64 / 1e3)
    };
    let ms = |v: Option<f64>| v.map_or("-".to_owned(), |v| format!("{v:.3}"));
    let by = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) if b > 0.0 => format!("{:.1}", a / b),
        _ => "-".to_owned(),
    };
    let native = |l: &Line| l.abi != guest_abi;
    let simd = |l: &Line| l.abi == guest_abi && l.build == "simd";
    let scalar = |l: &Line| l.abi == guest_abi && l.build == "scalar";
    let mut names: Vec<&str> = Vec::new();
    for l in all {
        if !names.contains(&l.name.as_str()) {
            names.push(&l.name);
        }
    }
    ensure!(!names.is_empty(), "no `workload` line in the logs");
    let mut text = String::from(
        "| workload | native cpu ms | translated cpu ms | factor | translated scalar cpu ms | factor | wall factor |\n| --- | --- | --- | --- | --- | --- | --- |\n",
    );
    let mut differ = Vec::new();
    for name in names {
        let (n, t, s) = (
            mean(name, &native, |l| l.cpu_us),
            mean(name, &simd, |l| l.cpu_us),
            mean(name, &scalar, |l| l.cpu_us),
        );
        let wall = by(
            mean(name, &simd, |l| l.wall_us),
            mean(name, &native, |l| l.wall_us),
        );
        text.push_str(&format!(
            "| {name} | {} | {} | {} | {} | {} | {wall} |\n",
            ms(n),
            ms(t),
            by(t, n),
            ms(s),
            by(s, n)
        ));
        let mut runs = all.iter().filter(|l| l.name == name);
        let of = |l: &Line| {
            (
                l.frames,
                l.sum.clone(),
                l.gpu.as_ref().map(|g| g.img.clone()),
            )
        };
        let first = runs.next().map(of);
        if runs.any(|l| Some(of(l)) != first) {
            differ.push(name.to_owned());
        }
    }
    text.push_str(&gl_table(all, guest_abi));
    Ok((text, differ))
}

/// Where a GL workload's frame goes, per side (native, translated, translated scalar; means): CPU in GL calls (crossing + driver on the app thread), GPU finish, and the whole frame (wall + finish) with its factor over native. Empty without GL lines.
fn gl_table(all: &[Line], guest_abi: &str) -> String {
    let mut names: Vec<&str> = Vec::new();
    for l in all.iter().filter(|l| l.gpu.is_some()) {
        if !names.contains(&l.name.as_str()) {
            names.push(&l.name);
        }
    }
    if names.is_empty() {
        return String::new();
    }
    let mut text = String::from(
        "\n| GL workload | side | app cpu ms | in GL calls cpu ms | wall ms | gpu finish ms | frame ms | frame factor |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for name in names {
        let mut base = None;
        for (side, build, native) in [
            ("native", "simd", true),
            ("translated", "simd", false),
            ("translated scalar", "scalar", false),
        ] {
            let v: Vec<(&Line, &Gpu)> = all
                .iter()
                .filter(|l| {
                    l.name == name && (l.abi != guest_abi) == native && (native || l.build == build)
                })
                .filter_map(|l| Some((l, l.gpu.as_ref()?)))
                .collect();
            if v.is_empty() {
                continue;
            }
            let mean = |of: &dyn Fn(&(&Line, &Gpu)) -> f64| {
                v.iter().map(of).sum::<f64>() / v.len() as f64 / 1e3
            };
            let cpu = mean(&|(l, _)| l.cpu_us);
            let gl = mean(&|(_, g)| g.gl_cpu_us);
            let wall = mean(&|(l, _)| l.wall_us);
            let finish = mean(&|(_, g)| g.gpu_us);
            let frame = wall + finish;
            if native {
                base = Some(frame);
            }
            let factor = base.map_or("-".to_owned(), |b| format!("{:.1}", frame / b));
            text.push_str(&format!(
                "| {name} | {side} | {:.3} | {gl:.3} | {wall:.3} | {finish:.3} | {frame:.3} | {factor} |\n",
                cpu - gl
            ));
        }
    }
    text
}

/// The compiler for `arch` at the lowest level both it and [`MIN_SDK`] allow, and that level.
fn target(root: &Path, arch: &str) -> Result<(NdkTarget, u32)> {
    let ndk = ndk::default_ndk(root)?;
    let abi = NdkTarget::new(root, &ndk, arch, MIN_SDK)?.abi;
    let api = MIN_SDK.max(ndk::min_api(&ndk, &abi)?);
    Ok((NdkTarget::new(root, &ndk, arch, api)?, api))
}

/// The native side: a static program for `arch` (an arches.toml key) at `bin`.
fn program(root: &Path, arch: &str, frames: u32, bin: &Path) -> Result<String> {
    let (t, _) = target(root, arch)?;
    let src = root.join(FIXTURE).join("src");
    host_art::exec(
        t.cmd("clang")
            .arg("-static")
            .args(CFLAGS)
            .arg(format!("-DWL_FRAMES={frames}"))
            .args([src.join("workloads.c"), src.join("main.c")])
            .arg("-o")
            .arg(bin)
            .arg("-latomic"),
        "NDK clang translation-cost program",
    )?;
    Ok(t.abi)
}

/// `-isystem` for the GL workloads' headers (third-party code: its warnings are not ours).
fn gl_includes(root: &Path) -> Result<Vec<std::ffi::OsString>> {
    let layout = Layout::of(root)?;
    Ok(GL_INCLUDES
        .iter()
        .flat_map(|d| ["-isystem".into(), layout.locate(Path::new(d)).dir.into()])
        .collect())
}

/// The GL workloads' native side: a dynamic glibc program for `arch` at `bin` (the host's EGL and GLES are glibc libraries: a static bionic program cannot load them). Same compiler and flags as [`program`].
fn gl_program(root: &Path, arch: &str, frames: u32, bin: &Path) -> Result<()> {
    let (t, _) = target(root, arch)?;
    let arches = arches::load(root)?;
    let (build, _) = arches::build_machine(root, &arches)?;
    let src = root.join(FIXTURE).join("src");
    let mut cc = t.cmd("clang");
    // the last --target wins over the NDK wrapper's android one
    cc.arg(format!("--target={arch}-linux-gnu"))
        .arg("-fuse-ld=lld");
    if arch != build {
        let row = arches::find_host(&arches, arch)
            .and_then(|h| h.host.sysroot.clone())
            .with_context(|| format!("arches.toml [{arch}.host] has no sysroot"))?;
        cc.arg(format!(
            "--sysroot={}",
            xtask::deps::sysroot_root(root, &row)?.display()
        ));
    }
    host_art::exec(
        cc.args(CFLAGS)
            .arg(format!("-DWL_FRAMES={frames}"))
            .args(gl_includes(root)?)
            .args([
                src.join("workloads.c"),
                src.join("gl.c"),
                src.join("gl_main.c"),
            ])
            .arg("-o")
            .arg(bin)
            // the .so by name: the NDK's own Android libatomic.a would win `-latomic`
            .args(["-lm", "-ldl", "-lpthread", "-l:libatomic.so.1"]),
        "NDK clang translation-cost GL program",
    )
}

/// Runs `bin` with `env` and answers its output.
fn output(bin: &Path, env: &[(&str, &str)]) -> Result<String> {
    let done = Command::new(bin)
        .envs(env.iter().copied())
        .output()
        .with_context(|| format!("running {}", bin.display()))?;
    ensure!(done.status.success(), "{}: {}", bin.display(), done.status);
    Ok(String::from_utf8(done.stdout)?)
}

/// The GL program's output on the app's driver `wanted`: as this process's environment picks it, else with a render path's variables (atl-broker's table: atld gives apps those where its probe finds that GPU).
fn output_on(bin: &Path, wanted: Option<&str>) -> Result<String> {
    let mut text = output(bin, &[])?;
    for path in atl_broker::gpu::render_paths() {
        if wanted.is_none() || renderer(&text) == wanted {
            break;
        }
        text = output(bin, path.env)?;
    }
    Ok(text)
}

/// The GL driver a side's lines name.
fn renderer(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|l| Some(l.split_once(RENDERER)?.1.trim()))
}

/// The arm64 app library, built into `dir` with `extra` flags.
fn library(root: &Path, frames: u32, dir: &Path, extra: &[&str]) -> Result<NativeLibs> {
    let (t, min_sdk) = target(root, GUEST)?;
    let src = root.join(FIXTURE).join("src");
    std::fs::create_dir_all(dir)?;
    let lib = dir.join(LIB);
    host_art::exec(
        t.cmd("clang")
            .args(["-shared", "-fPIC"])
            .args(CFLAGS)
            .arg(EXCLUSIVES)
            .args(extra)
            .arg(format!("-DWL_FRAMES={frames}"))
            .args(gl_includes(root)?)
            .args([src.join("workloads.c"), src.join("gl.c"), src.join("app.c")])
            .arg(format!("-Wl,-soname,{LIB}"))
            .arg("-o")
            .arg(&lib)
            .args(["-llog", "-landroid", "-ldl", "-lm"]),
        "NDK clang translation-cost library",
    )?;
    Ok(NativeLibs {
        abi: t.abi,
        libs: vec![lib],
        min_sdk,
    })
}

/// The APK around `libs`, built in `work`.
fn apk(root: &Path, tools: &ApkTools, libs: &NativeLibs, work: &Path) -> Result<PathBuf> {
    tools.build(&root.join(FIXTURE), work, &[], Some(libs), None)
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if !args.table.is_empty() {
        return print_table(root, &args.table);
    }
    let host = args.host.as_deref().context("--host is required")?;
    let arches = arches::load(root)?;
    let arch = arches::find_host(&arches, host)
        .with_context(|| format!("--host {host}: not a host of arches.toml"))?
        .arch_name
        .to_owned();
    if let Some(dir) = &args.pack {
        let (build, _) = arches::build_machine(root, &arches)?;
        return pack(root, args, build, &arch, dir);
    }
    gate(root, args, host, &arch)
}

fn print_table(root: &Path, logs: &[PathBuf]) -> Result<ExitCode> {
    let mut all = Vec::new();
    let mut drivers = std::collections::BTreeSet::new();
    for log in logs {
        let text =
            std::fs::read_to_string(log).with_context(|| format!("reading {}", log.display()))?;
        ensure!(
            text.contains(DONE),
            "{}: no {DONE:?} line: the run did not finish",
            log.display()
        );
        all.extend(lines(&text).with_context(|| log.display().to_string())?);
        drivers.extend(renderer(&text).map(str::to_owned));
    }
    let (text, differ) = table(&all, &target(root, GUEST)?.0.abi)?;
    print!("{text}");
    if drivers.len() > 1 {
        println!("translation-cost: the logs name different GL drivers: {drivers:?}");
    }
    if differ.is_empty() && drivers.len() <= 1 {
        return Ok(ExitCode::SUCCESS);
    }
    if !differ.is_empty() {
        println!("translation-cost: results differ: {}", differ.join(", "));
    }
    Ok(ExitCode::FAILURE)
}

fn pack(root: &Path, args: &Args, build: &str, arch: &str, dir: &Path) -> Result<ExitCode> {
    // the APK's tools run here whatever the board: the build machine's build dir
    let out = out::out_dir(root, args.out.as_deref())?;
    let java_out = out::out_dir(root, args.java_out.as_deref())?;
    let tools = ApkTools::new(root, build, &out, &java_out)?;
    std::fs::create_dir_all(dir)?;
    let work = out.join(GATE).join("pack");
    for (name, extra) in [("simd", &[][..]), ("scalar", &SCALAR[..])] {
        let libs = library(root, args.frames, &work.join(format!("{name}-lib")), extra)?;
        let built = apk(root, &tools, &libs, &work.join(name))?;
        let to = dir.join(format!("translated-{name}.apk"));
        std::fs::copy(&built, &to)?;
        println!("translation-cost: {}", to.display());
    }
    let bin = dir.join("native");
    let abi = program(root, arch, args.frames, &bin)?;
    println!(
        "translation-cost: {} ({abi}, {} frames)",
        bin.display(),
        args.frames
    );
    let gl = dir.join("native-gl");
    gl_program(root, arch, args.frames, &gl)?;
    println!("translation-cost: {}", gl.display());
    Ok(ExitCode::SUCCESS)
}

fn gate(root: &Path, args: &Args, host: &str, arch: &str) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let rt = Runtime::new(
        root,
        GATE,
        host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        GATE,
        args.verbose,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?
    .with_foreign_engine(root, GUEST, GATE)?;
    let work = rt.out.join(GATE);
    std::fs::create_dir_all(&work)?;
    let began = Instant::now();

    let bin = work.join("native");
    let abi = program(root, arch, args.frames, &bin)?;
    let mut native = output(&bin, &[])?;
    let gl = work.join("native-gl");
    gl_program(root, arch, args.frames, &gl)?;

    let broken: &[&str] = if args.break_result {
        &["-DWL_BREAK"]
    } else {
        &[]
    };
    let libs = library(root, args.frames, &work.join("lib"), broken)?;
    let guest_abi = libs.abi.clone();
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(PACKAGE.to_owned()),
        packages: vec![Package::base(apk(root, &rt.apk, &libs, &work.join("apk"))?)],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let log = run.log(PACKAGE);
    let done_line = |t: &str| t.contains(DONE);
    let done = Wait::log(
        "translation-cost-done",
        format!("no {DONE:?} line within {LIMIT:?}"),
        LIMIT,
        &log,
        &done_line,
    )
    .every(LOOP_POLL);
    let outcome = until_child(&done, &mut atld);
    if !matches!(&outcome, Err(Miss::Exited { .. })) {
        let _ = atld.kill();
        atld.wait()?;
    }
    let read = atl_diag::logfiles::read;
    let app = read(&log);
    if args.verbose {
        println!("---- app log\n{app}");
    }
    native += &output_on(&gl, renderer(&app))?;
    let drivers = (renderer(&native), renderer(&app));
    let (native, translated) = (lines(&native)?, lines(&app)?);
    let mut checks = judge(&native, &translated, &abi, &guest_abi);
    checks.push((
        format!("one GL driver on both sides ({drivers:?})"),
        drivers.0.is_some() && drivers.0 == drivers.1,
    ));
    let rows: Vec<(&str, bool)> = checks.iter().map(|(w, ok)| (w.as_str(), *ok)).collect();
    if let Err(miss) = &outcome {
        let whys = match miss {
            late @ Miss::Late { .. } => stopped_at(GATE, &rows, late),
            other => vec![other.text()],
        };
        let (services, atld_text) = (read(&run.log("services")), read(&run.atld_log()));
        // the starvation rule (starvation.rs): a late done line the host starved; a run whose atld exited is never excused
        if matches!(miss, Miss::Late { .. })
            && let Some(code) = crate::starvation::judge_row(
                GATE,
                std::slice::from_ref(miss),
                &services,
                &atld_text,
            )
        {
            return Ok(code);
        }
        for (what, text) in [("app", &app), ("atld", &atld_text), ("services", &services)] {
            let l: Vec<&str> = text.lines().collect();
            println!(
                "---- {what} log (last {TAIL})\n{}",
                l[l.len().saturating_sub(TAIL)..].join("\n")
            );
        }
        println!("{}", crate::verdict::gate(GATE, &whys));
        return Ok(ExitCode::FAILURE);
    }
    let all: Vec<Line> = native.into_iter().chain(translated).collect();
    print!("{}", table(&all, &guest_abi)?.0);
    let whys = judge_checks(GATE, &rows);
    if whys.is_empty() {
        println!(
            "translation-cost: pass ({} checks in {:.1?}; times are not judged)",
            rows.len(),
            began.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", crate::verdict::gate(GATE, &whys));
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(abi: &str, build: &str, cpu: f64, sum: &str) -> String {
        WORKLOADS
            .iter()
            .map(|n| {
                format!(
                    "I AtlTranslationCost: workload {n} abi={abi} build={build} frames=20 cpu_us={cpu:.1} wall_us={cpu:.1} wall_p50_us=1.0 sum={sum}{}\n",
                    if n.starts_with("gl-") {
                        " gl_cpu_us=1000.0 gpu_us=500.0 img=00000001"
                    } else {
                        ""
                    }
                )
            })
            .collect()
    }

    fn failed(native: &str, app: &str) -> usize {
        let l = |t| lines(t).expect("lines");
        judge(&l(native), &l(app), "x86_64", "arm64-v8a")
            .iter()
            .filter(|(_, ok)| !ok)
            .count()
    }

    #[test]
    fn a_changed_result_a_missing_line_and_a_wrong_abi_fail() {
        let native = side("x86_64", "simd", 10.0, "0000abcd");
        let app = side("arm64-v8a", "simd", 80.0, "0000abcd");
        assert_eq!(failed(&native, &app), 0);
        assert_eq!(failed(&native, &app.replacen("abcd", "abce", 1)), 1);
        assert_eq!(
            failed(&native, &app.replacen("frames=20", "frames=21", 1)),
            1
        );
        let cut: String = app.lines().skip(1).map(|l| format!("{l}\n")).collect();
        assert_eq!(failed(&native, &cut), 1);
        assert_eq!(
            failed(&native, &app.replacen("img=00000001", "img=00000002", 1)),
            1
        );
        // the host's own library ran instead of the translated one
        assert_eq!(failed(&native, &native), WORKLOADS.len());
        assert!(lines("I AtlTranslationCost: workload anim abi=arm64-v8a build=si").is_err());
    }

    #[test]
    fn the_table_divides_cpu_time_and_names_a_differing_result() {
        let text = side("riscv64", "simd", 2000.0, "1")
            + &side("arm64-v8a", "simd", 9000.0, "1")
            + &side("arm64-v8a", "scalar", 5000.0, "1");
        let all = lines(&text).expect("lines");
        let (t, differ) = table(&all, "arm64-v8a").expect("table");
        assert!(
            t.contains("| anim | 2.000 | 9.000 | 4.5 | 5.000 | 2.5 | 4.5 |"),
            "{t}"
        );
        assert!(differ.is_empty());
        // wall 9000 + finish 500 over 2000 + 500; 8000 of the translated CPU are the app's own
        assert!(
            t.contains("| gl-skin | translated | 8.000 | 1.000 | 9.000 | 0.500 | 9.500 | 3.8 |"),
            "{t}"
        );
        let all = lines(&text.replacen("sum=1", "sum=2", 1)).expect("lines");
        assert_eq!(table(&all, "arm64-v8a").expect("table").1, ["anim"]);
    }
}
