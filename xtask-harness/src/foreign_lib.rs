// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test foreign-lib`: an app loads the native library of another package into its own process, as an app does with a provider's code (`createPackageContext(CONTEXT_INCLUDE_CODE | CONTEXT_IGNORE_SECURITY)`, or a class loader of its own over the other APK).
//! Fixture xtask-harness/testdata/foreign-lib: the owner, a system app in /product/priv-app whose libraries are stored in its APK, has a class `Lib` that loads one of them and calls it.
//! The caller runs it through one loader per kind (Main.java), with the libraries in two places:
//! - `stored`: in the owner's APK (loaded by zip path);
//! - `extracted`: copied by the caller to `lib/<isa>/` of its own files (loaded by file path). A dir that names no ABI is not covered: the bridge's path rule (atl-native-bridge `isPathSupported`) leaves it to the host's loader.
//!
//! AOSP decides a load by the loader's namespace (libnativeloader): the search path's ABI, else the parent loader's namespace. A loader that names no library path (`bare`) has a namespace of the app's own ABI, which reaches /data only:
//! its load from the owner's APK is refused by the linker, naming the namespace, and a loader below it that names a path still loads.
//!
//! The caller and the owner carry one ABI: the host's own, or `--fixture-arch`'s, translated (by hand, as `test app`'s: check's rows build no engine).
//! A compressed entry (the owner's library, deflated by the caller into a zip of its own) stays refused, by name.
//!
//! A second run (`code`) reads packages of /data/app: the reader, a system app that may install, opens the APK, the record, a resource and a class of packages installed before it started, installed by it, and updated by it,
//! and of one its `<queries>` leave out: that one answers by its file only (AOSP: the files are world-readable, the package manager decides who hears of them). /data/app is not listed and no data dir shows.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use anyhow::{Result, ensure};
use atl_layout::Layout;

use crate::atld_run::{NativeLibs, Package, Run, Runtime};
use crate::ndk::{NdkTarget, default_ndk};
use crate::tree;
use crate::wait::{LOOP_POLL, Miss, Wait, judge_checks, stopped_at, until_child};
use crate::{arches, host_art, jni_fixture};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// NDK root (default: <workspace>/tools/[`crate::ndk::NDK_DIR`]).
    #[arg(long)]
    ndk: Option<PathBuf>,
    /// The caller's ISA (an arches.toml row; default: the host's, which needs an identity engine).
    #[arg(long)]
    fixture_arch: Option<String>,
    /// Print the caller's whole log.
    #[arg(long, short)]
    verbose: bool,
}

const GATE: &str = "foreign-lib";
const FIXTURE: &str = "xtask-harness/testdata/foreign-lib";
const CALLER: &str = "com.example.atlforeigncaller";
const MODULE: &str = "AtlForeignOwner";
const READER: &str = "com.example.atlforeignreader";
/// The packages the reader reads: `<CODE><name>`.
const CODE: &str = "com.example.atlforeigncode.";
/// The library of loader kind `bare`: the one the caller looks up and deflates.
const LIB: &str = "libatlforeign-bare.so";
/// The first API level with 64-bit ABIs' full NDK and ELF TLS: any level the pinned NDK targets serves, the library uses neither.
const API: u32 = jni_fixture::ELF_TLS_API;
/// One cold start, as system-scan's limit.
const LIMIT: Duration = Duration::from_secs(180);
const TAIL: usize = 30;
const DONE: &str = "AtlForeignLib: done";
/// atl_foreign.c's return value.
const VALUE: &str = "value 4711";
/// Main.java's loaders that must load in both places. Kind `<kind>` loads `libatlforeign-<kind>.so`: ART opens one path in one class loader only.
const KINDS: [&str; 6] = [
    "path",
    "dex",
    "last",
    "app-child",
    "system-child",
    "bare-child",
];
/// The other libraries: the package context's loader, and the loader without a library path.
const OTHERS: [&str; 2] = ["context", "bare"];

/// atl_foreign.c's invocation report as ART answers (java_vm_ext.cc): one vm, the caller's own; a zero-size buffer gets count 0; a second VM is JNI_ERR (-1), 1.1 JNI_EVERSION (-3), default args JNI_ERR.
const INVOCATION: &str = "rc=0 count=1 own=1 past=1 zero-rc=0 zero-count=0 zero-kept=1 second=-1 outs-kept=1 version-1.1=-3 defaults=-1";

/// The text after `AtlForeignLib: <what>` on its log line.
fn answer<'a>(log: &'a str, what: &str) -> Option<&'a str> {
    let key = format!("AtlForeignLib: {what}");
    log.lines()
        .find_map(|l| l.split_once(key.as_str()))
        .map(|(_, rest)| rest.trim())
}

/// The checks over the caller's log; `abi` = the APKs' ABI directory, `apk` = the owner's path.
/// The owner library's view of the environment (Lib.environment): AOSP's exports, Java's values and later changes both ways, nothing of ATL's or the loader's.
fn judge_environ(log: &str) -> Vec<(String, bool)> {
    let mut rows: Vec<_> = [
        ("EXTERNAL_STORAGE", atl_android_paths::SDCARD),
        ("ANDROID_DATA", atl_android_paths::DATA),
        ("ANDROID_ROOT", "Java's directory"),
        ("TMPDIR", "Java's directory"),
        ("java setenv", "1 null"),
        ("native setenv", "2 null"),
        ("hidden", "none"),
    ]
    .into_iter()
    .map(|(name, want)| {
        (
            format!("environment, {name}: {want}"),
            answer(log, &format!("env {name}: ")) == Some(want),
        )
    })
    .collect();
    rows.push((
        "environment: a guest getenv miss is logged by name".to_owned(),
        log.contains("diag: first getenv:miss FOREIGN_UNSET "),
    ));
    rows
}

/// atl-android-paths `env::INIT_EXPORTS` is init.environ.rc.in's exports at the pin.
fn init_exports_row(root: &Path) -> Result<(String, bool)> {
    let rc = tree::shared_tree(&Layout::of(root)?).join("system/core/rootdir/init.environ.rc.in");
    let text = std::fs::read_to_string(&rc).with_context(|| format!("reading {}", rc.display()))?;
    let theirs: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("export ")?.split_once(' '))
        .collect();
    let ours: Vec<(&str, &str)> = atl_android_paths::env::INIT_EXPORTS
        .iter()
        .map(|&(k, v, _)| (k, v))
        .collect();
    Ok((
        "environment: the export table is init.environ.rc.in's".to_owned(),
        theirs == ours,
    ))
}

fn judge(log: &str, abi: &str, apk: &str) -> Vec<(String, bool)> {
    let mut rows = vec![(
        "the owner's library is found in its APK".to_owned(),
        answer(log, "library ") == Some(&format!("{apk}!/lib/{abi}/{LIB}")),
    )];
    rows.push((
        "libnativehelper's invocation API answers as ART's".to_owned(),
        answer(log, "invocation: ") == Some(INVOCATION),
    ));
    let loads = ["stored context".to_owned(), "extracted bare".to_owned()]
        .into_iter()
        .chain(
            ["stored", "extracted"]
                .into_iter()
                .flat_map(|place| KINDS.map(|k| format!("{place} {k}"))),
        );
    for load in loads {
        rows.push((
            format!("{load}: the library loads and answers"),
            answer(log, &format!("{load}: ")) == Some(VALUE),
        ));
    }
    // bionic linker.cpp load_library: a path outside an isolated namespace's search and permitted paths
    rows.push((
        "stored bare: refused by the app's linker, outside the namespace's paths".to_owned(),
        answer(log, "stored bare: ").is_some_and(|a| {
            a.starts_with("failed java.lang.UnsatisfiedLinkError: ")
                && a.contains("is not accessible for the namespace \"clns-")
        }),
    ));
    rows.push((
        "a compressed entry is refused by name".to_owned(),
        answer(log, "stored compressed: ").is_some_and(|a| {
            a.starts_with("failed java.lang.UnsatisfiedLinkError: ")
                && a.contains(&format!("entry lib/{abi}/{LIB} is compressed"))
        }),
    ));
    rows
}

/// The checks over the reader's log (testdata/foreign-lib/reader). A device: base.apk is 0644 in a 0755 dir, so any app opens a path it knows; the package manager alone decides who hears of the package.
fn judge_code(log: &str) -> Vec<(String, bool)> {
    let is = |what: &str, want: &str| answer(log, &format!("{what}: ")) == Some(want);
    let mut rows = Vec::new();
    // STATUS_SUCCESS; the message is Android's own
    for install in ["after install", "updated install"] {
        rows.push((
            format!("{install}: done while the reader runs"),
            answer(log, &format!("{install}: ")).is_some_and(|a| a.starts_with("0 ")),
        ));
    }
    rows.push((
        "after: no code before its install".to_owned(),
        is("after absent", "false"),
    ));
    rows.push((
        "outdated file: version 1 before the update".to_owned(),
        is("outdated file", "1"),
    ));
    for (phase, package, version) in [
        ("before", "before", "1"),
        ("after", "after", "1"),
        ("updated", "updated", "2"),
    ] {
        let record = format!("{version} /data/app/{CODE}{package}/base.apk");
        for (way, want) in [
            ("file", version),
            ("record", &record),
            ("resource", version),
            ("class", version),
        ] {
            rows.push((
                format!("{phase} {way}: version {version}"),
                is(&format!("{phase} {way}"), want),
            ));
        }
    }
    rows.push((
        "hidden file: opens at its known path".to_owned(),
        is("hidden file", "1"),
    ));
    for way in ["record", "resource", "class"] {
        rows.push((
            format!("hidden {way}: the package manager does not name it"),
            answer(log, &format!("hidden {way}: ")).is_some_and(|a| {
                a.starts_with("failed android.content.pm.PackageManager$NameNotFoundException")
            }),
        ));
    }
    // AOSP init.rc: /data/app is 0771 system:system, an app may pass it and not list it
    rows.push((
        "the dir of the installed packages is not listed".to_owned(),
        is("list", "refused"),
    ));
    rows.push((
        "another package's data dir stays hidden".to_owned(),
        is("data", "false"),
    ));
    rows.push((
        "another package's code is not writable".to_owned(),
        answer(log, "write: ")
            .is_some_and(|a| a.starts_with("failed java.io.FileNotFoundException")),
    ));
    rows
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let isa = args.fixture_arch.as_deref().unwrap_or(&args.host);
    ensure!(
        isa != args.host || arches::identity(root, &args.host)?,
        "--host {}: no identity engine (arches.toml), so the caller needs a foreign --fixture-arch",
        args.host
    );
    Ok(crate::system_scan::worst(&[
        library_run(root, args, isa)?,
        code_run(root, args)?,
    ]))
}

fn runtime(root: &Path, args: &Args) -> Result<Runtime> {
    Runtime::new(
        root,
        GATE,
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        GATE,
        args.verbose,
    )
}

/// The caller's run: the owner's library through each loader.
fn library_run(root: &Path, args: &Args, isa: &str) -> Result<ExitCode> {
    let rt = runtime(root, args)?;
    let rt = if isa == args.host {
        rt
    } else {
        rt.with_foreign_engine(root, isa, GATE)?
    };
    let ndk = match &args.ndk {
        Some(p) => p.clone(),
        None => default_ndk(root)?,
    };
    let work = rt.out.join(GATE).join(isa);
    std::fs::create_dir_all(&work)?;
    let t = NdkTarget::new(root, &ndk, isa, API)?;
    let mut libs = Vec::new();
    for kind in KINDS.into_iter().chain(OTHERS) {
        let name = format!("libatlforeign-{kind}.so");
        let lib = work.join(&name);
        host_art::exec(
            t.cmd("clang")
                .arg("-shared")
                .args(jni_fixture::CFLAGS)
                .arg(root.join(FIXTURE).join("atl_foreign.c"))
                .arg(format!("-Wl,-soname,{name}"))
                .arg("-ldl")
                .arg("-o")
                .arg(&lib),
            "NDK clang foreign library",
        )?;
        libs.push(lib);
    }
    let native = NativeLibs {
        abi: t.abi.clone(),
        libs,
        min_sdk: API,
    };
    let build = |src: &Path, name: &str| {
        rt.apk
            .build(src, &work.join(name), &[], Some(&native), None)
    };
    let caller = build(&root.join(FIXTURE).join("caller"), "caller")?;
    let owner = build(&root.join(FIXTURE).join("owner"), "owner")?;
    let at = format!(
        "{}/priv-app/{MODULE}/{MODULE}.apk",
        atl_android_paths::PRODUCT
    );
    let rt = rt.with_fixture_file(owner, &at);
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(CALLER.to_owned()),
        packages: vec![Package::base(caller)],
        shell: None,
        log_tags: "*:d".into(),
    };
    let exports = init_exports_row(root)?;
    drive(&rt, &run, CALLER, &format!("{isa} caller"), args, |log| {
        let mut rows = judge(log, &t.abi, &at);
        rows.extend(judge_environ(log));
        rows.push(exports.clone());
        rows
    })
}

/// The reader's run: packages of /data/app installed before it started, by itself while it runs, updated while it runs, and one its queries do not name.
fn code_run(root: &Path, args: &Args) -> Result<ExitCode> {
    let rt = runtime(root, args)?;
    let work = rt.out.join(GATE).join("code");
    std::fs::create_dir_all(&work)?;
    let build = |name: &str, version: &str| -> Result<PathBuf> {
        let source = work.join(format!("{name}-{version}-source"));
        if source.exists() {
            std::fs::remove_dir_all(&source)?;
        }
        crate::broadcast::copy_tree(&root.join(FIXTURE).join("code"), &source)?;
        for file in [
            "AndroidManifest.xml",
            "res/values/strings.xml",
            "java/com/example/atlforeigncode/Code.java",
        ] {
            let file = source.join(file);
            let text = std::fs::read_to_string(&file)?;
            ensure!(text.contains("VERSION"), "{}: no VERSION", file.display());
            std::fs::write(
                &file,
                text.replace("VERSION", version).replace("NAME", name),
            )?;
        }
        rt.apk.build(
            &source,
            &work.join(format!("{name}-{version}")),
            &[],
            None,
            None,
        )
    };
    let assets = work.join("assets");
    std::fs::create_dir_all(&assets)?;
    std::fs::copy(build("after", "1")?, assets.join("after.apk"))?;
    std::fs::copy(build("updated", "2")?, assets.join("updated2.apk"))?;
    let packages = vec![
        Package::base(build("before", "1")?),
        Package::base(build("hidden", "1")?),
        Package::base(build("updated", "1")?),
    ];
    let source = root.join(FIXTURE).join("reader");
    let reader = rt
        .apk
        .build(&source, &work.join("reader"), &[], None, Some(&assets))?;
    let product = atl_android_paths::PRODUCT;
    let rt = rt
        .with_fixture_file(
            reader,
            &format!("{product}/priv-app/AtlForeignReader/AtlForeignReader.apk"),
        )
        .with_fixture_file(
            source.join("privapp-permissions.xml"),
            &format!("{product}/etc/permissions/privapp-permissions-atl-foreign.xml"),
        );
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(READER.to_owned()),
        packages,
        shell: None,
        log_tags: "*:i".into(),
    };
    drive(&rt, &run, READER, "code reader", args, judge_code)
}

/// Runs `run` until `app` logs [`DONE`], then prints the verdict of `judge` over its log.
fn drive(
    rt: &Runtime,
    run: &Run,
    app: &str,
    who: &str,
    args: &Args,
    judge: impl Fn(&str) -> Vec<(String, bool)>,
) -> Result<ExitCode> {
    let began = Instant::now();
    let mut atld = rt.start_atld(run)?;
    let log = run.log(app);
    let done_line = |t: &str| t.contains(DONE);
    let done = Wait::log(
        "foreign-lib-done",
        format!("no {DONE:?} line within {LIMIT:?}"),
        LIMIT,
        &log,
        &done_line,
    )
    .every(LOOP_POLL);
    let outcome = until_child(&done, &mut atld);
    if !matches!(outcome, Err(Miss::Exited { .. })) {
        let _ = atld.kill();
        atld.wait()?;
    }
    let read = atl_diag::logfiles::read;
    let text = read(&log);
    if args.verbose {
        println!("---- {who} log\n{text}");
    }
    for l in text.lines().filter(|l| l.contains("AtlForeignLib: ")) {
        println!("{GATE}: {who}: {}", l.trim_end());
    }
    let checks = judge(&text);
    let checks: Vec<(&str, bool)> = checks.iter().map(|(w, ok)| (w.as_str(), *ok)).collect();
    let mut whys = match &outcome {
        Err(late @ Miss::Late { .. }) => stopped_at(GATE, &checks, late),
        _ => judge_checks(GATE, &checks),
    };
    if let Err(gone @ Miss::Exited { .. }) = &outcome {
        whys.push(gone.text());
    }
    if whys.is_empty() {
        println!(
            "{GATE}: pass ({} checks, {who}, in {:.1?})",
            checks.len(),
            began.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let (services, atld_text) = (read(&run.log("services")), read(&run.atld_log()));
    // the starvation rule (starvation.rs): a late done line the host starved; a run whose atld exited is never excused
    if let Err(late @ Miss::Late { .. }) = &outcome
        && let Some(code) =
            crate::starvation::judge_row(GATE, std::slice::from_ref(late), &services, &atld_text)
    {
        return Ok(code);
    }
    for (what, text) in [("atld", &atld_text), ("services", &services), (who, &text)] {
        let lines: Vec<&str> = text.lines().collect();
        println!(
            "---- {what} log (last {TAIL})\n{}",
            lines[lines.len().saturating_sub(TAIL)..].join("\n")
        );
    }
    println!("{}", crate::verdict::gate(GATE, &whys));
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's path stands in as `APK`: any path serves the parser.
    const APK: &str = "owner.apk";
    /// The caller's lines of a good arm64 run.
    const GOOD: &str = r#"library owner.apk!/lib/arm64-v8a/libatlforeign-bare.so
stored context: value 4711
invocation: rc=0 count=1 own=1 past=1 zero-rc=0 zero-count=0 zero-kept=1 second=-1 outs-kept=1 version-1.1=-3 defaults=-1
stored path: value 4711
stored dex: value 4711
stored last: value 4711
stored app-child: value 4711
stored system-child: value 4711
stored bare: failed java.lang.UnsatisfiedLinkError: dlopen failed: library "/x" needed or dlopened by "/y" is not accessible for the namespace "clns-7"
stored bare-child: value 4711
extracted path: value 4711
extracted dex: value 4711
extracted last: value 4711
extracted app-child: value 4711
extracted system-child: value 4711
extracted bare: value 4711
extracted bare-child: value 4711
stored compressed: failed java.lang.UnsatisfiedLinkError: /z: entry lib/arm64-v8a/libatlforeign-bare.so is compressed (Deflated)"#;
    /// glibc's answer to a zip path: the load went to the host's loader.
    const GLIBC: &str = "failed java.lang.UnsatisfiedLinkError: /z: cannot open shared object file: No such file or directory";

    /// The failing checks when the lines starting with a key of `changed` answer [`GLIBC`].
    fn failed(changed: &[&str]) -> Vec<String> {
        let log: Vec<String> = GOOD
            .lines()
            .map(|l| match changed.iter().find(|k| l.starts_with(**k)) {
                Some(k) => format!("I AtlForeignLib: {k}{GLIBC}"),
                None => format!("I AtlForeignLib: {l}"),
            })
            .collect();
        judge(&log.join("\n"), "arm64-v8a", APK)
            .into_iter()
            .filter_map(|(what, ok)| (!ok).then_some(what))
            .collect()
    }

    #[test]
    fn a_good_run_passes() {
        assert_eq!(failed(&[]), Vec::<String>::new());
    }

    /// The host loader's text is neither an answer nor a refusal by name.
    #[test]
    fn a_host_load_fails_each_check() {
        assert_eq!(
            failed(&[
                "stored bare: ",
                "stored bare-child: ",
                "stored compressed: "
            ]),
            [
                "stored bare-child: the library loads and answers",
                "stored bare: refused by the app's linker, outside the namespace's paths",
                "a compressed entry is refused by name"
            ]
        );
    }

    /// The reader's lines of a good run.
    const READ: &str = "before file: 1
before record: 1 /data/app/com.example.atlforeigncode.before/base.apk
before resource: 1
before class: 1
after absent: false
after install: 0 INSTALL_SUCCEEDED
after file: 1
after record: 1 /data/app/com.example.atlforeigncode.after/base.apk
after resource: 1
after class: 1
outdated file: 1
updated install: 0 INSTALL_SUCCEEDED
updated file: 2
updated record: 2 /data/app/com.example.atlforeigncode.updated/base.apk
updated resource: 2
updated class: 2
hidden file: 1
hidden record: failed android.content.pm.PackageManager$NameNotFoundException: com.example.atlforeigncode.hidden
hidden resource: failed android.content.pm.PackageManager$NameNotFoundException: Application package com.example.atlforeigncode.hidden not found
hidden class: failed android.content.pm.PackageManager$NameNotFoundException: Application package com.example.atlforeigncode.hidden not found
list: refused
data: false
write: failed java.io.FileNotFoundException: /data/app/com.example.atlforeigncode.before/base.apk: open failed: EROFS (Read-only file system)";

    /// Every line of the reader is judged: a good run passes, and a line with another answer fails exactly one check.
    #[test]
    fn each_line_of_the_reader_has_its_check() {
        let failed = |changed: Option<&str>| {
            let log: Vec<String> = READ
                .lines()
                .map(|l| match l.split_once(": ") {
                    Some((what, _)) if changed == Some(what) => {
                        format!("I AtlForeignLib: {what}: other")
                    }
                    _ => format!("I AtlForeignLib: {l}"),
                })
                .collect();
            judge_code(&log.join("\n"))
                .iter()
                .filter(|(_, ok)| !ok)
                .count()
        };
        assert_eq!(failed(None), 0);
        for line in READ.lines() {
            let what = line.split_once(": ").expect("a line").0;
            assert_eq!(failed(Some(what)), 1, "{what}");
        }
    }
}
