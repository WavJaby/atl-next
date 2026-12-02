// SPDX-License-Identifier: MIT
//! `xtask test system-scan`: a preinstalled package (plan system-packages SP2). Fixture xtask-harness/testdata/system-scan, placed by atld `--file` at `/product/app/AtlSystemScan/AtlSystemScan.apk`
//! and launched; checks are lines of its log (tag AtlSystemScan) and of the services' log:
//! - the services' scan accepted the fixture beside the platform packages every run places (`scan: <n> system packages, 0 skipped`, n = `Runtime::platform_packages` (framework-res included) + 1);
//! - PackageManager's ApplicationInfo of it has FLAG_SYSTEM and its sourceDir is the /product path (the parse's own name, not `base.apk`);
//! - its sandbox reads that file (the product partition is bound into every app) and a write there fails EROFS (bound read-only);
//! - row `platform`: package `android` (framework-res, scanned from /system/framework) is uid 1000, FLAG_SYSTEM, at that path, signed by the platform role (`getPackageInfo("android", GET_SIGNING_CERTIFICATES)` in the fixture).
//!
//! `--break-as-session` installs the same APK as an install session instead (not placed): the FLAG_SYSTEM, sourceDir and EROFS checks must fail.
//!
//! The persistent arms (plan play-g8) run the same manifest (persistent) with no launch, so only the services' own starts reach the app:
//! - system (placed in /product, FLAG_SYSTEM): one start at boot with no Activity; its host pid killed, then a new start; a daemon stop after that starts nothing;
//! - data (an install session, FLAG_SYSTEM off): the boot pass starts nothing; a launch starts it, it ends, and no restart follows.
//!
//! The identity arm (shared-atld P7): three runs on one data root R. Run 1 installs A and B as sessions; run 2 gives no session: A and B are there (the /data boot scan) at run 1's uids;
//! run 3 gives B then A: the same uids. Uids are read from atld's log (`installed|scanned <pkg>: uid N`), never predicted. Lock row: a second atld on R while run 2 holds it exits non-zero
//! naming the holder's pid. `--break-no-store` removes R's `system/packages.json` after run 1: run 2's uids must differ.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Result;
use atl_layout::Layout;

use crate::app::kill_pid;
use crate::atld_run::{Package, Run, Runtime};
use crate::keys;
use crate::signing;
use crate::wait::{LOOP_POLL, Miss, Wait, judge_checks, stopped_at, until_child};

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
    /// Install the fixture as a session instead of placing it in /product (deliberate break): the system, sourceDir and EROFS checks must fail.
    #[arg(long)]
    break_as_session: bool,
    /// Remove the stored package settings after the identity arm's first run (deliberate break): its uid checks must fail.
    #[arg(long)]
    break_no_store: bool,
    /// Print the app's whole log.
    #[arg(long, short)]
    verbose: bool,
}

const FIXTURE: &str = "xtask-harness/testdata/system-scan";
const PACKAGE: &str = "com.example.atlsystemscan";
/// Soong's install dir name of the module (`<partition>/app/<Name>/<Name>.apk`, build/soong/java/app.go installPath).
const MODULE: &str = "AtlSystemScan";
/// A cold start (ART without a boot image interprets framework.jar's class init), as `xtask test app`'s limit.
const LIMIT: Duration = Duration::from_secs(180);
const TAIL: usize = 30;
/// Process.SYSTEM_UID (AOSP): the uid of package android (framework-res) and of its shared user android.uid.system.
const SYSTEM_UID: u32 = 1000;

const READ: &str = "AtlSystemScan: read zip";
const EROFS: &str = "AtlSystemScan: write EROFS";
const DONE: &str = "AtlSystemScan: done";
/// Application.onCreate of the fixture (AtlApp.java): one line per process start, after its attach.
const APP_CREATE: &str = "AtlSystemScan: app create";
/// The launcher Activity's onCreate (Main.java): a window or Task of the app exists only if it ran.
const MAIN_CREATE: &str = "AtlSystemScan: main create";
/// The services' log line that ends the boot's persistent start pass (activity.rs `start_persistent_apps`).
const BOOT_PASS: &str = "persistent: start pass done";
/// The services' log lines of a persistent start and of a persistent restart (activity.rs), by package.
const AUTOSTART: &str = "persistent start";
const RESTART: &str = "persistent restart";

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn fixture_runtime(root: &Path, args: &Args) -> Result<Runtime> {
    Runtime::new(
        root,
        "system-scan",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "system-scan",
        args.verbose,
    )
}

/// A run with no launch: the only starts are the services' own (the persistent starts and restarts).
fn launch_free(work: &Path, name: &str, packages: Vec<Package>) -> Run {
    let dir = work.join(name);
    Run {
        root: dir.join("root"),
        scratch: dir.join("scratch"),
        launch: None,
        packages,
        libraries: vec![],
        shell: None,
        log_tags: "*:i".into(),
    }
}

/// atld's host pids of PACKAGE's starts, in order (`started <process> (package <pkg>): uid <n>, host pid <pid>`).
fn started_pids(atld_log: &str) -> Vec<i32> {
    let who = format!("(package {PACKAGE})");
    atld_log
        .lines()
        .filter(|l| l.contains("started ") && l.contains(&who))
        .filter_map(|l| l.rsplit("host pid ").next()?.trim().parse().ok())
        .collect()
}

/// atld logged that host pid `pid` ended.
fn ended(atld_log: &str, pid: i32) -> bool {
    atld_log
        .lines()
        .any(|l| l.contains(&format!("process {pid} ended")))
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let (work, apk) = {
        let rt = fixture_runtime(root, args)?;
        let work = rt.out.join("system-scan");
        let apk = rt
            .apk
            .build(&root.join(FIXTURE), &work.join("app"), &[], None, None)?;
        (work, apk)
    };
    let mut code = launch_arm(root, args, &work, &apk)?;
    if persistent_system(root, args, &work, &apk)? == ExitCode::FAILURE {
        code = ExitCode::FAILURE;
    }
    if persistent_data(root, args, &work, &apk)? == ExitCode::FAILURE {
        code = ExitCode::FAILURE;
    }
    if identity(root, args, &work, &apk)? == ExitCode::FAILURE {
        code = ExitCode::FAILURE;
    }
    Ok(code)
}

/// The second package of the identity arm (any fixture with another package name).
const OTHER_FIXTURE: &str = "xtask-harness/testdata/provider";
const OTHER_PACKAGE: &str = "com.example.atlprovider";

/// The uid atld last gave `package` in `atld_log`: a commit (`installed <pkg>: uid N`) or a boot scan (`scanned <pkg>: uid N, code ...`).
fn uid_of(atld_log: &str, package: &str) -> Option<u32> {
    let (installed, scanned) = (
        format!("installed {package}: uid "),
        format!("scanned {package}: uid "),
    );
    atld_log.lines().rev().find_map(|l| {
        let rest = l
            .split_once(&installed)
            .or_else(|| l.split_once(&scanned))?
            .1;
        rest.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    })
}

/// framework-res's package, scanned with the system packages (its shared user android.uid.system).
const PLATFORM_PACKAGE: &str = "android";

/// One identity run's uids of A and B, its `during` verdict, and `android`'s uid.
type RunUids = (Option<u32>, Option<u32>, bool, Option<u32>);

/// One identity run on data root `data`: starts atld with `packages`, waits for `services: ready`; `during` runs while it is up. The uids of both packages and of `android`, then atld stopped.
fn identity_run(
    rt: Runtime,
    work: &Path,
    name: &str,
    packages: Vec<Package>,
    during: impl FnOnce() -> bool,
) -> Result<RunUids> {
    let run = launch_free(work, name, packages);
    let mut atld = rt.start_atld(&run)?;
    let services = run.log("services");
    let is_ready = |t: &str| t.contains("services: ready");
    let ready = Wait::log(
        "system-scan-identity-ready",
        format!("no services: ready within {LIMIT:?}"),
        LIMIT,
        &services,
        &is_ready,
    )
    .every(LOOP_POLL);
    let up = until_child(&ready, &mut atld).is_ok();
    let extra = up && during();
    let _ = run.stop(&mut atld)?;
    let log = std::fs::read_to_string(run.atld_log()).unwrap_or_default();
    Ok((
        uid_of(&log, PACKAGE),
        uid_of(&log, OTHER_PACKAGE),
        extra,
        uid_of(&log, PLATFORM_PACKAGE),
    ))
}

/// The identity and lock rows (module doc).
fn identity(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let other = fixture_runtime(root, args)?.apk.build(
        &root.join(OTHER_FIXTURE),
        &work.join("other-app"),
        &[],
        None,
        None,
    )?;
    let dir = work.join("identity");
    let data = dir.join("data");
    if data.exists() {
        std::fs::remove_dir_all(&data)?;
    }
    std::fs::create_dir_all(&data)?;
    let a = || Package::base(apk.to_path_buf());
    let b = || Package::base(other.clone());
    let rt = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
    let first = identity_run(rt()?, &dir, "run1", vec![a(), b()], || true)?;
    if args.break_no_store {
        std::fs::remove_file(data.join("system").join("packages.json"))?;
    }
    // while run 2 holds R: a second atld on R must exit non-zero naming the holder's pid (the pid atld wrote into R/.lock)
    let mut lock_why = String::new();
    let second = identity_run(rt()?, &dir, "run2", vec![], || {
        let holder = std::fs::read_to_string(data.join(".lock")).unwrap_or_default();
        let probe = launch_free(&dir, "lock-probe", vec![]);
        let refused = match rt().and_then(|r| r.start_atld(&probe)) {
            // bounded: an atld without the lock (main before P7) runs on, so an unbounded wait hangs the gate
            Ok(mut c) => {
                let exit = Wait::exit(
                    "system-scan-lock-probe",
                    "the second atld still runs",
                    LIMIT,
                    LOOP_POLL,
                );
                match until_child(&exit, &mut c) {
                    Ok(_) => c.wait().is_ok_and(|s| !s.success()),
                    Err(miss) => {
                        lock_why = miss.text();
                        let _ = probe.stop(&mut c);
                        false
                    }
                }
            }
            Err(e) => {
                lock_why = format!("{e:#}");
                false
            }
        };
        let log = std::fs::read_to_string(probe.atld_log()).unwrap_or_default();
        let named = !holder.trim().is_empty() && log.contains(&format!("pid {}", holder.trim()));
        if !(refused && named) {
            lock_why = format!(
                "{lock_why} refused={refused} holder={holder:?}; {}",
                tail(&log, 5)
            );
        }
        refused && named
    })?;
    let third = identity_run(rt()?, &dir, "run3", vec![b(), a()], || true)?;
    println!(
        "system-scan: identity uids run1 {:?} run2 {:?} run3 {:?}; android {:?}",
        (first.0, first.1),
        (second.0, second.1),
        (third.0, third.1),
        (first.3, second.3, third.3)
    );
    let both = |r: &RunUids| r.0.is_some() && r.1.is_some();
    let checks = [
        (
            "the platform package android keeps its uid in every run",
            first.3.is_some() && second.3 == first.3 && third.3 == first.3,
        ),
        ("run 1 installs A and B", both(&first)),
        (
            "run 2 (no session) has A and B: the /data boot scan",
            both(&second),
        ),
        (
            "run 2 keeps run 1's uids",
            both(&first) && (second.0, second.1) == (first.0, first.1),
        ),
        (
            "run 3 (B then A) keeps run 1's uids",
            both(&first) && (third.0, third.1) == (first.0, first.1),
        ),
    ];
    let mut code = judge_rows("identity", &checks, &dir);
    let lock = [(
        "a second atld on the data root exits naming the holder's pid",
        second.2,
    )];
    if !second.2 {
        println!("system-scan lock: {lock_why}");
    }
    if judge_rows("lock", &lock, &dir) == ExitCode::FAILURE {
        code = ExitCode::FAILURE;
    }
    Ok(code)
}

/// A row's verdict without a single run's log tails (the identity runs' logs are under `dir`).
fn judge_rows(arm: &str, checks: &[(&str, bool)], dir: &Path) -> ExitCode {
    let row = format!("system-scan {arm}");
    let whys = judge_checks(&row, checks);
    if whys.is_empty() {
        println!("system-scan: {arm} pass ({} checks)", checks.len());
        return ExitCode::SUCCESS;
    }
    println!("system-scan {arm}: logs under {}", dir.display());
    println!("{}", crate::verdict::gate(&row, &whys));
    ExitCode::FAILURE
}

fn launch_arm(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let rt = fixture_runtime(root, args)?;
    // the platform packages, plus the fixture placed beside them
    let scanned = format!(
        "scan: {} system packages, 0 skipped",
        rt.platform_packages() + 1
    );
    let at = format!("{}/app/{MODULE}/{MODULE}.apk", atl_android_paths::PRODUCT);
    let (rt, packages) = if args.break_as_session {
        (rt, vec![Package::base(apk.to_path_buf())])
    } else {
        (rt.with_fixture_file(apk.to_path_buf(), &at), vec![])
    };
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(PACKAGE.to_owned()),
        packages,
        libraries: vec![],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let read = atl_diag::logfiles::read;
    let log = run.log(PACKAGE);
    let start = Instant::now();
    let done_line = |t: &str| t.contains(DONE);
    let done = Wait::log(
        "system-scan-done",
        format!("no {DONE:?} line within {LIMIT:?}"),
        LIMIT,
        &log,
        &done_line,
    )
    .every(LOOP_POLL);
    let outcome = until_child(&done, &mut atld);
    let ended = match &outcome {
        Err(Miss::Exited { status, .. }) => Some(status.clone()),
        _ => None,
    };
    if ended.is_none() {
        let _ = atld.kill();
        atld.wait()?;
    }
    let text = read(&log);
    let services = read(&run.log("services"));
    if args.verbose {
        println!("---- app log\n{text}");
    }
    let identity = format!("AtlSystemScan: system true source {at}");
    // package android: framework-res scanned from /system/framework as the system uid, FLAG_SYSTEM, signed by the platform role's certificate
    let keys = keys::dev_dir(&Layout::of(root)?);
    let framework = format!(
        "AtlSystemScan: platform uid {SYSTEM_UID} system true source /system/framework/framework-res.apk signer {}",
        signing::role_digest(&keys, "platform")?
    );
    let checks = [
        (
            "the services scanned the fixture beside the platform packages",
            args.break_as_session || services.contains(&scanned),
        ),
        (
            "PackageManager: FLAG_SYSTEM, sourceDir in /product",
            text.contains(&identity),
        ),
        (
            "row platform: package android is framework-res in /system/framework (uid 1000, FLAG_SYSTEM, the platform signer)",
            text.contains(&framework),
        ),
        ("the app sandbox reads the APK", text.contains(READ)),
        ("a write there fails EROFS", text.contains(EROFS)),
    ];
    let mut whys = match &outcome {
        Err(late @ Miss::Late { .. }) => stopped_at("system-scan", &checks, late),
        _ => judge_checks("system-scan", &checks),
    };
    if whys.is_empty() {
        println!(
            "system-scan: pass ({} checks in {:.1?})",
            checks.len(),
            start.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    // the starvation rule (starvation.rs): a late done-line wait or a fired product timer the host starved; a run whose atld exited is never excused
    if ended.is_none() {
        let faults: Vec<Miss> = match &outcome {
            Err(late @ Miss::Late { .. }) => vec![late.clone()],
            _ => whys.iter().cloned().map(Miss::Wrong).collect(),
        };
        let services = read(&run.log("services"));
        if let Some(code) =
            crate::starvation::judge_row("system-scan", &faults, &services, &read(&run.atld_log()))
        {
            return Ok(code);
        }
    }
    if let Some(e) = ended {
        whys.push(format!("atld exited {e}"));
    }
    println!("---- atld log\n{}", tail(&read(&run.atld_log()), TAIL));
    println!("---- app log (last {TAIL})\n{}", tail(&text, TAIL));
    println!("---- services log (last {TAIL})\n{}", tail(&services, TAIL));
    println!("{}", crate::verdict::gate("system-scan", &whys));
    Ok(ExitCode::FAILURE)
}

/// The system arm: the fixture in /product (FLAG_SYSTEM, nonprivileged), no launch. One start at boot with no Activity; its host pid killed, then a new start, logged as a persistent
/// restart; a daemon stop after that starts nothing.
fn persistent_system(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let at = format!("{}/app/{MODULE}/{MODULE}.apk", atl_android_paths::PRODUCT);
    let rt = fixture_runtime(root, args)?.with_fixture_file(apk.to_path_buf(), &at);
    let run = launch_free(work, "persistent-system", vec![]);
    let mut atld = rt.start_atld(&run)?;
    let (app, atld_log, services) = (run.log(PACKAGE), run.atld_log(), run.log("services"));
    // control readiness has one meaning: the socket takes connections before any child of atld can print a line a harness waits on
    let spoke = |t: &str| !t.is_empty();
    let first_line = Wait::log(
        "system-scan-services-first-line",
        format!("no services line within {LIMIT:?}"),
        LIMIT,
        &services,
        &spoke,
    )
    .every(crate::wait::POLL);
    let accepts = until_child(&first_line, &mut atld).is_ok() && run.control_accepts();
    println!(
        "system-scan: control probe: accepts={accepts}, services ready={}",
        atl_diag::logfiles::read(&services).contains("services: ready")
    );
    let has_create = |t: &str| t.contains(APP_CREATE);
    let autostart = Wait::log(
        "system-scan-autostart",
        format!("no {APP_CREATE:?} line within {LIMIT:?}"),
        LIMIT,
        &app,
        &has_create,
    )
    .every(LOOP_POLL);
    let booted = until_child(&autostart, &mut atld).is_ok();
    let first = started_pids(&std::fs::read_to_string(&atld_log).unwrap_or_default());
    let single = booted
        && first.len() == 1
        && atl_diag::logfiles::read(&app).matches(APP_CREATE).count() == 1;
    let mut checks = vec![
        (
            "the control socket accepts at the services' first line",
            accepts,
        ),
        ("autostart: one start at boot, its onCreate once", single),
        (
            "no window or Task: no Activity was created",
            !atl_diag::logfiles::read(&app).contains(MAIN_CREATE),
        ),
    ];
    let killed = match first.first() {
        Some(&pid) if single => kill_pid(pid).map_err(|e| format!("kill {pid}: {e}")),
        _ => Err("no single start to kill".to_owned()),
    };
    checks.push((
        "the exact host pid of that start was killed",
        killed.is_ok(),
    ));
    let two_starts = |t: &str| started_pids(t).len() > 1;
    let restart = Wait::log(
        "system-scan-restart",
        format!("no second start within {LIMIT:?}"),
        LIMIT,
        &atld_log,
        &two_starts,
    )
    .every(LOOP_POLL);
    let restarted = killed.is_ok() && until_child(&restart, &mut atld).is_ok();
    checks.push((
        "restart: a new process, logged as a persistent restart",
        restarted && atl_diag::logfiles::read(&services).contains(&format!("{RESTART} {PACKAGE}")),
    ));
    // the daemon's stop: atld's `stop`, then the log after its stop line must hold no start
    let _ = run.stop(&mut atld)?;
    let log = std::fs::read_to_string(&atld_log).unwrap_or_default();
    let after_stop = log
        .split_once("control: stop")
        .is_some_and(|(_, after)| started_pids(after).is_empty());
    checks.push(("daemon stop: no start after the stop", booted && after_stop));
    judge_arm("persistent-system", &checks, &run, &services)
}

/// The data arm: the same APK as an install session (FLAG_SYSTEM off), so its persistent flag is dropped at the scan. The boot pass starts nothing for it; a launch starts it; it ends and
/// no restart follows.
fn persistent_data(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let rt = fixture_runtime(root, args)?;
    let run = launch_free(
        work,
        "persistent-data",
        vec![Package::base(apk.to_path_buf())],
    );
    let mut atld = rt.start_atld(&run)?;
    let (app, atld_log, services) = (run.log(PACKAGE), run.atld_log(), run.log("services"));
    let boot_pass = |t: &str| t.contains(BOOT_PASS);
    let pass = Wait::log(
        "system-scan-boot-pass",
        format!("no {BOOT_PASS:?} line within {LIMIT:?}"),
        LIMIT,
        &services,
        &boot_pass,
    )
    .every(LOOP_POLL);
    let booted = until_child(&pass, &mut atld).is_ok();
    let autostarted =
        atl_diag::logfiles::read(&services).contains(&format!("{AUTOSTART} {PACKAGE}"));
    let mut checks = vec![(
        "no autostart: the boot pass starts no /data package",
        booted && !autostarted,
    )];
    let launch = booted && run.control(&format!("start {PACKAGE}/.Main")).is_ok();
    let has_create = |t: &str| t.contains(APP_CREATE);
    let launched = Wait::log(
        "system-scan-launch",
        format!("no {APP_CREATE:?} line within {LIMIT:?}"),
        LIMIT,
        &app,
        &has_create,
    )
    .every(LOOP_POLL);
    let started = launch && until_child(&launched, &mut atld).is_ok();
    checks.push(("a launch starts the /data app", started));
    let mut ended_then_quiet = false;
    if let Some(pid) = started_pids(&std::fs::read_to_string(&atld_log).unwrap_or_default())
        .last()
        .copied()
    {
        let want_end = move |t: &str| ended(t, pid);
        let finish = Wait::log(
            "system-scan-end",
            format!("host pid {pid} did not end within {LIMIT:?}"),
            LIMIT,
            &atld_log,
            &want_end,
        )
        .every(LOOP_POLL);
        let did_end = until_child(&finish, &mut atld).is_ok();
        // the services' death line: app_died logs any restart before it, so once the line is there the decision is in both logs (no timed quiet window)
        let is_died =
            |t: &str| t.contains(&format!("process {PACKAGE} (pid ")) && t.contains(") died");
        let died = Wait::log(
            "system-scan-died",
            format!("no death line for {PACKAGE} within {LIMIT:?}"),
            LIMIT,
            &services,
            &is_died,
        )
        .every(LOOP_POLL);
        let services_done = until_child(&died, &mut atld).is_ok();
        ended_then_quiet = started
            && did_end
            && services_done
            && started_pids(&std::fs::read_to_string(&atld_log).unwrap_or_default()).len() == 1
            && !atl_diag::logfiles::read(&services).contains(&format!("{RESTART} {PACKAGE}"));
    }
    checks.push(("the ended /data app is not restarted", ended_then_quiet));
    let _ = run.stop(&mut atld)?;
    judge_arm("persistent-data", &checks, &run, &services)
}

/// Prints the arm's verdict: pass, or the failing checks with the tails of atld's, the app's and the services' logs.
fn judge_arm(arm: &str, checks: &[(&str, bool)], run: &Run, services: &Path) -> Result<ExitCode> {
    let row = format!("system-scan {arm}");
    let whys = judge_checks(&row, checks);
    if whys.is_empty() {
        println!("system-scan: {arm} pass ({} checks)", checks.len());
        return Ok(ExitCode::SUCCESS);
    }
    let read = atl_diag::logfiles::read;
    println!("---- atld log\n{}", tail(&read(&run.atld_log()), TAIL));
    println!(
        "---- app log (last {TAIL})\n{}",
        tail(&read(&run.log(PACKAGE)), TAIL)
    );
    println!(
        "---- services log (last {TAIL})\n{}",
        tail(&read(services), TAIL)
    );
    println!("{}", crate::verdict::gate(&row, &whys));
    Ok(ExitCode::FAILURE)
}
