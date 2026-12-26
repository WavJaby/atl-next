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
//! One run per caller ABI: the host's own (an identity host) and each 64-bit guest the host translates. The caller and the owner carry that ABI only.
//! A compressed entry (the owner's library, deflated by the caller into a zip of its own) stays refused, by name.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use atl_layout::Layout;

use crate::atld_run::{NativeLibs, Package, Run, Runtime};
use crate::ndk::{NdkTarget, default_ndk};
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
    /// Run this caller ISA alone (an arches.toml row; default: the host's where it has an identity engine, then each 64-bit guest of its `native_bridge`).
    #[arg(long)]
    fixture_arch: Option<String>,
    /// Print the caller's whole log.
    #[arg(long, short)]
    verbose: bool,
}

const GATE: &str = "foreign-lib";
const FIXTURE: &str = "xtask-harness/testdata/foreign-lib";
const CALLER: &str = "com.example.atlforeigncaller";
const OWNER: &str = "com.example.atlforeignowner";
const MODULE: &str = "AtlForeignOwner";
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

/// The caller ISAs of a host: its own where the identity engine runs it, then its 64-bit guests.
fn isas(root: &Path, host: &str) -> Result<Vec<String>> {
    let rows = arches::load(root)?;
    let row = arches::find_host(&rows, host)
        .with_context(|| format!("--host {host}: no arches.toml row with [host]"))?;
    let own = arches::identity(root, host)?.then(|| row.arch_name.to_owned());
    let guests = rows
        .get(row.arch_name)
        .and_then(|a| a.host.as_ref())
        .map(|h| h.native_bridge.clone())
        .unwrap_or_default();
    Ok(own
        .into_iter()
        .chain(guests)
        .filter(|isa| rows.get(isa).is_some_and(|a| a.pointer_bits == 64))
        .collect())
}

/// The text after `AtlForeignLib: <what>` on its log line.
fn answer<'a>(log: &'a str, what: &str) -> Option<&'a str> {
    let key = format!("AtlForeignLib: {what}");
    log.lines()
        .find_map(|l| l.split_once(key.as_str()))
        .map(|(_, rest)| rest.trim())
}

/// The checks over the caller's log; `abi` = the APKs' ABI directory, `apk` = the owner's path.
fn judge(log: &str, abi: &str, apk: &str) -> Vec<(String, bool)> {
    let mut rows = vec![(
        "the owner's library is found in its APK".to_owned(),
        answer(log, "library ") == Some(&format!("{apk}!/lib/{abi}/{LIB}")),
    )];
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

/// One caller ISA's run.
fn arm(root: &Path, args: &Args, isa: &str) -> Result<ExitCode> {
    let rt = Runtime::new(
        root,
        GATE,
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        GATE,
        args.verbose,
    )?;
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
    let row = format!("{GATE} {isa}");
    let began = Instant::now();
    let mut atld = rt.start_atld(&run)?;
    let log = run.log(CALLER);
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
        println!("---- caller log\n{text}");
    }
    for l in text.lines().filter(|l| l.contains("AtlForeignLib: ")) {
        println!("{row}: {}", l.trim_end());
    }
    let checks = judge(&text, &t.abi, &at);
    let checks: Vec<(&str, bool)> = checks.iter().map(|(w, ok)| (w.as_str(), *ok)).collect();
    let mut whys = match &outcome {
        Err(late @ Miss::Late { .. }) => stopped_at(&row, &checks, late),
        _ => judge_checks(&row, &checks),
    };
    if let Err(gone @ Miss::Exited { .. }) = &outcome {
        whys.push(gone.text());
    }
    if whys.is_empty() {
        println!(
            "{row}: pass ({} checks in {:.1?})",
            checks.len(),
            began.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let (services, atld_text) = (read(&run.log("services")), read(&run.atld_log()));
    // the starvation rule (starvation.rs): a late done line the host starved; a run whose atld exited is never excused
    if let Err(late @ Miss::Late { .. }) = &outcome
        && let Some(code) =
            crate::starvation::judge_row(&row, std::slice::from_ref(late), &services, &atld_text)
    {
        return Ok(code);
    }
    for (what, text) in [
        ("atld", &atld_text),
        ("services", &services),
        ("caller", &text),
    ] {
        let lines: Vec<&str> = text.lines().collect();
        println!(
            "---- {what} log (last {TAIL})\n{}",
            lines[lines.len().saturating_sub(TAIL)..].join("\n")
        );
    }
    println!("{}", crate::verdict::gate(&row, &whys));
    Ok(ExitCode::FAILURE)
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let isas = match &args.fixture_arch {
        Some(isa) => vec![isa.clone()],
        None => isas(root, &args.host)?,
    };
    ensure!(
        !isas.is_empty(),
        "--host {}: runs no 64-bit guest",
        args.host
    );
    let codes = isas
        .iter()
        .map(|isa| arm(root, args, isa))
        .collect::<Result<Vec<_>>>()?;
    Ok(crate::system_scan::worst(&codes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APK: &str = "/product/priv-app/AtlForeignOwner/AtlForeignOwner.apk";
    /// The caller's lines of a good arm64 run.
    const GOOD: &str = r#"library /product/priv-app/AtlForeignOwner/AtlForeignOwner.apk!/lib/arm64-v8a/libatlforeign-bare.so
stored context: value 4711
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
}
