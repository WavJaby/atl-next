// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test native-activity`: an app with no Java whose activity is android.app.NativeActivity runs: its create function (renamed by `android.app.func_name`), the sixteen callbacks of `ANativeActivity`, its fields, and the five `ANativeActivity_*` functions.
//! Fixture xtask-harness/testdata/native-activity (atl_native.c): instance 1 draws, takes a headless pointer and key script, calls the window and keyboard functions on the key's release, then recreates itself; instance 2 reads the saved state and finishes itself.
//! The library's ISA is the host's (the identity engine), or `--fixture-arch`'s, translated: `arm` is run by hand (check builds one guest's engine).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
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
    /// The app library's ISA (an arches.toml row; default: the host's, which needs an identity engine).
    #[arg(long)]
    fixture_arch: Option<String>,
    /// The bridge built to drop the state `onSaveInstanceState` returns (deliberate break): the recreated instance's state check must fail.
    #[arg(long)]
    break_state: bool,
    /// Print the app's whole log.
    #[arg(long, short)]
    verbose: bool,
}

const GATE: &str = "native-activity";
const FIXTURE: &str = "xtask-harness/testdata/native-activity";
const PACKAGE: &str = "com.example.atlnativeactivity";
const LIB: &str = "libatlnative.so";
/// The fixture's log tag, as a line carries it.
const TAG: &str = "AtlNativeActivity: ";
const BREAK: &str = "atl-native-bridge/break-activity_no_state";
/// The first API level with 64-bit ABIs' full NDK and ELF TLS: any level the pinned NDK targets serves.
const API: u32 = jni_fixture::ELF_TLS_API;
/// One cold start, as system-scan's limit.
const LIMIT: Duration = Duration::from_secs(180);
const TAIL: usize = 40;
/// The run's last line: instance 2 was destroyed, which only its `ANativeActivity_finish` brings.
const DONE: &str = "#2 onDestroy";
/// atld `--headless-pointer`: the window made active, one pointer gesture, one press of KEY_A (30).
const SCRIPT: &str = "focus:in wait:500 down:40,50 move:60,70 up:60,70 key-down:30 key-up:30";
/// The bridge's refusals of a host pointer or handle to a 32-bit guest (atl-native-bridge engine dispatch.rs `REFUSED_*`), and of an activity it does not know.
const REFUSALS: [&str; 2] = ["native-bridge.ilp32-", "native-bridge.activity"];

/// What the two instances log, each line a check. Instance 1 lives the whole cycle; instance 2 is its recreation.
/// Fixture's own numbers: the script's positions, AKEYCODE_A = 29 (KeyEvent.java), KEY_UP = 1, AMOTION_EVENT_ACTION_UP = 1 and MOVE = 2, `setLayout(400, 300)`, the 15 bytes of "atl-state-of-1", WINDOW_FORMAT_RGB_565 = 4.
const FACTS: &[&str] = &[
    "#1 onCreate state none",
    "#1 env ok",
    "#1 clazz ok",
    "#1 sdk ok",
    "#1 internal ok",
    "#1 external ok",
    "#1 obb ok",
    "#1 asset ok",
    "#1 onStart",
    "#1 onResume",
    "#1 onInputQueueCreated",
    "#1 onNativeWindowCreated ",
    "#1 draw ok",
    "#1 onContentRectChanged ok",
    "#1 onNativeWindowRedrawNeeded",
    "#1 onWindowFocusChanged 1",
    "#1 motion action 0 at 40,50",
    "#1 motion action 2 at 60,70",
    "#1 motion action 1 at 60,70",
    "#1 key action 0 code 29",
    "#1 key action 1 code 29",
    "#1 functions called",
    "#1 onLowMemory",
    "#1 onConfigurationChanged",
    "#1 jni calls ok",
    "#1 onNativeWindowResized 400x300",
    "#1 attributes keep-screen-on 1 format 4",
    "#1 onPause",
    "#1 onStop",
    "#1 onSaveInstanceState 15",
    "#1 onNativeWindowDestroyed",
    "#1 onInputQueueDestroyed ok",
    "#1 onDestroy",
    "#2 onCreate state saved",
    "#2 onStart",
    "#2 onResume",
    "#2 onNativeWindowCreated ",
    "#2 finish called",
    "#2 onPause",
    "#2 onStop",
    "#2 onDestroy",
];

/// The checks over the app's log: each fact logged (one ending in a space: any line that starts with it), and nothing refused.
fn judge(log: &str) -> Vec<(String, bool)> {
    let said: Vec<&str> = log
        .lines()
        .filter_map(|l| l.split_once(TAG))
        .map(|(_, rest)| rest.trim_end())
        .collect();
    let mut rows: Vec<(String, bool)> = FACTS
        .iter()
        .map(|&f| {
            let found = if f.ends_with(' ') {
                said.iter().any(|l| l.starts_with(f))
            } else {
                said.contains(&f)
            };
            (f.trim_end().to_owned(), found)
        })
        .collect();
    rows.push((
        "the bridge refused no pointer, handle or activity".to_owned(),
        !log.lines().any(|l| REFUSALS.iter().any(|r| l.contains(r))),
    ));
    rows
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let isa = args.fixture_arch.as_deref().unwrap_or(&args.host);
    ensure!(
        isa != args.host || arches::identity(root, &args.host)?,
        "--host {}: no identity engine (arches.toml), so the app needs a foreign --fixture-arch",
        args.host
    );
    // one work dir per ISA: both rows of check_gates.rs run at the same time
    let key = format!("{GATE}-{isa}");
    let rt = Runtime::new(
        root,
        GATE,
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        &key,
        args.verbose,
    )?
    // the fixture draws through ANativeWindow_lock, and the input script starts after its first frame
    .with_gralloc(root)?
    .with_gl_driver(root)?
    .with_headless_pointer(SCRIPT);
    let rt = if isa == args.host {
        rt
    } else {
        rt.with_foreign_engine(root, isa, GATE)?
    };
    let rt = if args.break_state {
        rt.with_native_bridge_break(root, BREAK)?
    } else {
        rt
    };
    let ndk = match &args.ndk {
        Some(p) => p.clone(),
        None => default_ndk(root)?,
    };
    let work = rt.out.join(&key);
    std::fs::create_dir_all(&work)?;
    let t = NdkTarget::new(root, &ndk, isa, API)?;
    let lib = work.join(LIB);
    host_art::exec(
        t.cmd("clang")
            .arg("-shared")
            .args(jni_fixture::CFLAGS)
            .arg(root.join(FIXTURE).join("atl_native.c"))
            .arg(format!("-Wl,-soname,{LIB}"))
            .args(["-landroid", "-llog"])
            .arg("-o")
            .arg(&lib),
        "NDK clang NativeActivity library",
    )?;
    let native = NativeLibs {
        abi: t.abi.clone(),
        libs: vec![lib],
        min_sdk: API,
    };
    let fixture = root.join(FIXTURE);
    let apk = rt.apk.build(
        &fixture,
        &work.join("apk"),
        &[],
        Some(&native),
        Some(&fixture.join("assets")),
    )?;
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(PACKAGE.to_owned()),
        packages: vec![Package::base(apk)],
        shell: None,
        log_tags: "*:i".into(),
    };
    let began = Instant::now();
    let mut atld = rt.start_atld(&run)?;
    let log = run.log(PACKAGE);
    let done_line = |t: &str| t.contains(DONE);
    let done = Wait::log(
        "native-activity-done",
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
        println!("---- app log\n{text}");
    }
    for l in text.lines().filter(|l| l.contains(TAG)) {
        println!("{GATE}: {isa}: {}", l.trim_end());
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
            "{GATE}: pass ({} checks, {isa} app, in {:.1?})",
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
    for (what, text) in [
        ("atld", &atld_text),
        ("services", &services),
        ("app", &text),
    ] {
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

    fn failed(log: &str) -> Vec<String> {
        judge(log)
            .into_iter()
            .filter_map(|(what, ok)| (!ok).then_some(what))
            .collect()
    }

    /// A log that says every fact, the two size lines with a size.
    fn good() -> String {
        FACTS
            .iter()
            .map(|f| {
                let tail = if f.ends_with(' ') { "800x600" } else { "" };
                format!("I {TAG}{f}{tail}\n")
            })
            .collect()
    }

    #[test]
    fn a_good_run_passes() {
        assert_eq!(failed(&good()), Vec::<String>::new());
    }

    #[test]
    fn a_missing_fact_and_a_refusal_fail() {
        let log = good().replace("#2 onCreate state saved", "#2 onCreate state none")
            + "atl-diag: refused native-bridge.activity: x\n";
        assert_eq!(
            failed(&log),
            [
                "#2 onCreate state saved",
                "the bridge refused no pointer, handle or activity"
            ]
        );
    }
}
