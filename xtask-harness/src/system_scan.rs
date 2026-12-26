// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test system-scan`: a preinstalled package (plan system-packages SP2). Fixture xtask-harness/testdata/system-scan, placed by atld `--file` at `/product/app/AtlSystemScan/AtlSystemScan.apk`
//! and launched; checks are lines of its log (tag AtlSystemScan) and of the services' log:
//! - the services' scan accepted the fixture beside the platform packages every run places (`scan: <n> system packages, 0 skipped`, n = `Runtime::platform_packages` (framework-res included) + 1);
//! - PackageManager's ApplicationInfo of it has FLAG_SYSTEM and its sourceDir is the /product path (the parse's own name, not `base.apk`);
//! - its sandbox reads that file (the product partition is bound into every app) and a write there fails EROFS (bound read-only);
//! - row `platform`: package `android` (framework-res, scanned from /system/framework) is uid 1000, FLAG_SYSTEM, at that path, signed by the platform role (`getPackageInfo("android", GET_SIGNING_CERTIFICATES)` in the fixture).
//! - row `signature` (`signature_arm`): a platform-signed fixture (java/platform-fixture) holds package android's signature permission GRANT_RUNTIME_PERMISSIONS; a testkey-signed control does not.
//! - row `privapp` (`privapp_arm`): the same fixture in /product/priv-app holds android's signature|privileged CHANGE_COMPONENT_ENABLED_STATE only by the product privapp allowlist, and with it MANAGE_ROLLBACKS reads the rollback service (no rollbacks, a commit reported unavailable) and MANAGE_TIME_AND_ZONE_DETECTION the time and time zone capabilities; no row fails the start.
//! - row `install-session` (`install_session_arm`): a store in /product/priv-app (testdata/session-installer) reads another app's process state, usage history and storage sizes while it is on screen
//!   (testdata/usage-target), abandons one PackageInstaller session, installs a base + split APK through another, hears
//!   PACKAGE_ADDED and STATUS_SUCCESS, and the installed app, started as the desktop's launcher does (atld control `start`), runs with its split. Then, with the store on screen, it updates the installed
//!   app, is refused a downgrade, and updates itself (a system package): only its processes end, the run goes on, run-apk's app-ended rule stays false, and the new version runs from /data/app.
//!   The store, on screen when its update stopped it, is relaunched; a second run with `--relaunch-after-update false` leaves it stopped until control `start`.
//! - row `user-partition` (`user_partition_arm`, plan u1a): the privapp row's fixture and allowlist, as plain copies under a fresh data root's `partitions/product` (no `--file`), are scanned,
//!   pass the privapp checks, and the sandbox write fails EROFS; a deny-permission run of the same package does not hold the privileged permission; a file under `partitions/vendor/`, and a path given by both `--file` and the source, each stop atld at start.
//! - row `setup-wizard` (`setup_wizard_arm`): a vendor setup wizard fixture (privileged, HOME priority 5) beside AOSP's Provision (priority 1). Default: Provision is HOME-started and both its settings read 1; `--skip-setup-wizard false`: the wizard is.
//!
//! - row `foreign-abi` (same run): the placed APK's only native library is arm64-v8a, and the class loader finds it inside the APK, so the scan chose that ABI as PMS's does
//!   (ScanPackageUtils -> derivePackageAbi; a system app's libraries are not extracted).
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
//!
//! The rescan arm ([`rescan`], installer-scan S3): three starts on one data root, the fixture in /product (the root's `partitions/`) and the other package's code in /data/app, one staged runtime (staging copies files anew, which the cache takes for a changed runtime). Start 1 parses every package. Start 2
//! finds nothing changed: no installer starts, and the package table is start 1's. Start 3 has neither package's dir: both are gone, whatever the package cache holds. `--break-no-package-cache`
//! removes the cache before start 2: its installer check must fail.
//!
//! The updated-system row (SP4-2, [`updated_system`]): five runs on one data root, the system copy v1 (or v9 in run 5) placed by `--file`; the update checks are the module
//! doc of [`updated_system`]. Versions are the fixture's manifest with its versionCode rewritten in scratch; v3 is signed by another key.
//! Rows `store-lost` ([`store_lost`]: the update's store row lost) and `preinstalled` ([`preinstalled`]: a system copy arriving over a /data install; mismatch / newer / older) and `parse-fail` ([`parse_fail`]: a corrupt /data and system copy) use the same versions.
//!
//! The upgrade row (SP4-4, [`upgrade`]): a changed partitions fingerprint empties every package's code cache at boot.
//! - row `import` (`import_arm`, plan U1b): the user-supplied Google apps import of the privapp fixture as a GApps-shaped zip and directory: the shipped Google set refuses it, the platform set
//!   imports it and the next start passes the privapp checks; remove; microG, locked-root, layout and vending refusals/controls.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use atl_layout::Layout;
use atl_system_import::{Fingerprint, GOOGLE_SIGNERS, Imported, Unverified};

use crate::app::kill_pid;
use crate::atld_run::{NativeLibs, Package, Run, Runtime, Signer};
use crate::keys;
use crate::signing;
use crate::wait::{
    Check, Fence, LOOP_POLL, Miss, Step, Steps, Wait, judge_checks, read_checks, stopped_at,
    until_child,
};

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
    /// Leave the stored fingerprint unchanged before the upgrade row's third run (deliberate break): no upgrade, so its upgrade and code cache checks must fail.
    #[arg(long)]
    break_no_clear: bool,
    /// Remove the package cache before the rescan arm's second start (deliberate break): every package is parsed again, so its no-installer check must fail.
    #[arg(long)]
    break_no_package_cache: bool,
    /// Run the rescan arm alone: its two scan times are the package cache's measurement.
    #[arg(long)]
    only_rescan: bool,
    /// List the import row's stand-in ABI among the device's (deliberate break): its check that a package built for none of them is refused must fail.
    #[arg(long)]
    break_import_abi: bool,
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

const FOREIGN_ABI: &str = "arm64-v8a";
const READ: &str = "AtlSystemScan: read zip";
const EROFS: &str = "AtlSystemScan: write EROFS";
const DONE: &str = "AtlSystemScan: done";
/// Row `signature`: the platform-role fixture (java/platform-fixture, product/app) and the testkey control (java/signing-fixture, a session install beside it).
const PLATFORM_MODULE: &str = "AtlPlatformFixture";
const FIXTURE_PACKAGE: &str = "org.atl.platformfixture";
const PLATFORM_DONE: &str = "AtlPlatformFixture: done";
const CONTROL_MODULE: &str = "AtlSigningFixture";
const CONTROL_PACKAGE: &str = "org.atl.signingfixture";
/// An APK `lib/<abi>/` name no device runs.
const UNRUN_ABI: &str = "atl-no-such-abi";
/// GRANT_RUNTIME_PERMISSIONS: signature|installer|verifier (core/res/AndroidManifest.xml:6407-6408).
const PERMISSION: &str = "android.permission.GRANT_RUNTIME_PERMISSIONS";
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
    if args.only_rescan {
        return rescan(root, args, &work, &apk);
    }
    // the launch row's copy also carries a library of another ABI than the host's (a name only: nothing loads it)
    let foreign = {
        let rt = fixture_runtime(root, args)?;
        let lib = work.join("libatlscanprobe.so");
        std::fs::create_dir_all(&work)?;
        std::fs::write(&lib, b"not loaded")?;
        let native = NativeLibs {
            abi: FOREIGN_ABI.into(),
            libs: vec![lib],
            min_sdk: 24,
        };
        rt.apk.build(
            &root.join(FIXTURE),
            &work.join("app-foreign"),
            &[],
            Some(&native),
            None,
        )?
    };
    let codes = [
        launch_arm(root, args, &work, &foreign)?,
        signature_arm(root, args, &work)?,
        privapp_arm(root, args, &work)?,
        install_session_arm(root, args, &work)?,
        setup_wizard_arm(root, args, &work)?,
        user_partition_arm(root, args, &work)?,
        import_arm(root, args, &work)?,
        persistent_system(root, args, &work, &apk)?,
        persistent_data(root, args, &work, &apk)?,
        identity(root, args, &work, &apk)?,
        rescan(root, args, &work, &apk)?,
        updated_system(root, args, &work)?,
        upgrade(root, args, &work, &apk)?,
    ];
    Ok(worst(&codes))
}

/// Combines the arms' codes: any FAILURE is red; else an undecided arm (neither pass nor fail) outranks pass and yields to fail, so a starved arm is never dropped.
pub(crate) fn worst(codes: &[ExitCode]) -> ExitCode {
    if codes.contains(&ExitCode::FAILURE) {
        return ExitCode::FAILURE;
    }
    let undecided = ExitCode::from(crate::verdict::UNDECIDED_EXIT);
    if codes.contains(&undecided) {
        return undecided;
    }
    ExitCode::SUCCESS
}

/// A chain table's checks over the recorded steps ([`Check::chain`]): `(what, ok)` for [`judge_checks`] and their faults ([`read_checks`]).
fn chain_checks<'a>(
    table: &[(&'a str, &[&'a str])],
    steps: &Steps,
) -> (Vec<(&'a str, bool)>, Vec<Miss>) {
    let checks: Vec<Check<'a>> = table
        .iter()
        .map(|&(what, chain)| Check::chain(what, chain, steps))
        .collect();
    read_checks(&checks)
}

/// The fixture's own lines (Main.java): `AtlSystemScan: <field> <value>`.
fn field(kind: &str) -> String {
    format!("AtlSystemScan: {kind} ")
}

/// This gate's claims over the generic [`Check`]: the fixture's value lines, the services' scan verdict, uids.
impl<'a> Check<'a> {
    /// The fixture's `<kind> ...` line holding `want` ([`field`]).
    fn app(self, fences: &[&'a Fence], app: &str, kind: &str, want: &str) -> Self {
        self.line(fences, app, &field(kind), want)
    }

    /// The services' scan verdict for PACKAGE (`System package <verdict>; name: <pkg>`): another verdict is wrong, none is missing.
    fn verdict(self, fences: &[&'a Fence], services: &str, verdict: &str) -> Self {
        let name = format!("; name: {PACKAGE}");
        let present = services
            .lines()
            .any(|l| l.contains("System package ") && l.contains(&name));
        self.need(fences, present).clean(
            !present || services.contains(&format!("System package {verdict}; name: {PACKAGE}")),
        )
    }

    /// The system copy at `version` stands: not updated, sourceDir in /product.
    fn system_copy(self, fences: &[&'a Fence], app: &str, version: &str) -> Self {
        self.app(fences, app, "version", version)
            .app(fences, app, "updated", "updated false")
            .app(
                fences,
                app,
                "system",
                &format!("system true source {}", system_path()),
            )
    }

    /// v2 runs as the update of the system copy: FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP, sourceDir in /data.
    fn update_on(self, fences: &[&'a Fence], app: &str) -> Self {
        self.app(fences, app, "version", "version 2")
            .app(fences, app, "updated", "updated true")
            .app(fences, app, "system", "system true")
            .app(
                fences,
                app,
                "system",
                &format!("source /data/app/{PACKAGE}/base.apk"),
            )
    }

    /// A uid read from the atld log of `fence`'s run: a need of that run.
    fn uid(self, fence: &'a Fence, uid: Option<u32>) -> Self {
        self.need(&[fence], uid.is_some())
    }

    /// Two uids that must match: different when both are there is wrong; a missing one is a need of its own run ([`Check::uid`]).
    fn same(self, a: Option<u32>, b: Option<u32>) -> Self {
        self.clean(!matches!((a, b), (Some(x), Some(y)) if x != y))
    }
}

/// Logs of several runs as one text (the starvation rule reads a row's services and atld logs).
fn joined<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    texts.into_iter().collect::<Vec<_>>().join("\n")
}

/// The services' upgrade line (PackageManagerService.java:2246, system_services.rs).
const UPGRADING: &str = "Upgrading from";

/// The upgrade row (SP4-4): three runs on one data root R. Run 1 installs the fixture (first boot: no upgrade); the gate then places a marker in its `data/code_cache` and
/// `data_de/code_cache` and one in `data/files`. Run 2, stored fingerprint unchanged: no upgrade, every marker stays. The gate then sets R's stored fingerprint to another value;
/// run 3 is an upgrade: the line, both code cache markers gone (their dirs kept), the files marker kept. `--break-no-clear` leaves the stored fingerprint as it is: run 3's checks must fail.
fn upgrade(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let dir = work.join("upgrade");
    let data = dir.join("data");
    if data.exists() {
        xtask::out::remove_tree(&data)?;
    }
    std::fs::create_dir_all(&data)?;
    let rt = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
    let app = data.join("apps").join(PACKAGE);
    let caches = [
        app.join("data/code_cache/sp4-4-marker"),
        app.join("data_de/code_cache/sp4-4-marker"),
    ];
    let kept = app.join("data/files/sp4-4-marker");
    let first = identity_run(
        &rt()?,
        &dir,
        "run1",
        vec![Package::base(apk.to_path_buf())],
        || true,
    )?;
    for f in caches.iter().chain([&kept]) {
        std::fs::create_dir_all(f.parent().expect("marker dir"))?;
        std::fs::write(f, b"sp4-4")?;
    }
    let second = identity_run(&rt()?, &dir, "run2", vec![], || true)?;
    let after_run2 = caches.iter().chain([&kept]).all(|f| f.exists());
    if !args.break_no_clear {
        let file = data.join("system").join("packages.json");
        let mut json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
        ensure!(
            json.get("fingerprint").is_some_and(|v| v.is_string()),
            "{}: no stored fingerprint",
            file.display()
        );
        json["fingerprint"] = "a fingerprint of another build".into();
        std::fs::write(&file, serde_json::to_vec_pretty(&json)?)?;
    }
    let third = identity_run(&rt()?, &dir, "run3", vec![], || true)?;
    let runs = [&first, &second, &third];
    let (f1, f3) = (&first.fence, &third.fence);
    let checks = [
        Check::new("run 1 installs the fixture, no upgrade (first boot)")
            .uid(f1, first.a)
            .clean(!first.services.contains(UPGRADING)),
        Check::new("run 2 (stored fingerprint unchanged): no upgrade, every marker stays")
            .clean(!second.services.contains(UPGRADING) && after_run2),
        Check::new("run 3 (stored fingerprint changed): Upgrading from").said(
            &[f3],
            &third.services,
            UPGRADING,
        ),
        Check::new("run 3 empties both code caches, keeping their dirs").clean(
            caches
                .iter()
                .all(|f| !f.exists() && f.parent().is_some_and(Path::is_dir)),
        ),
        Check::new("run 3 keeps the files/ marker").clean(kept.exists()),
    ];
    Ok(judge_read("upgrade", &checks, &dir, &runs.map(IdRun::logs)))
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

/// What one identity run left: the uids atld gave A, B and `android`, its `during` verdict (None: its fence missed, so it did not run), its `services: ready` fence and its logs.
struct IdRun {
    a: Option<u32>,
    b: Option<u32>,
    android: Option<u32>,
    during: Option<bool>,
    fence: Fence,
    services: String,
    atld: String,
}

impl IdRun {
    fn logs(&self) -> (&str, &str) {
        (&self.services, &self.atld)
    }
}

/// One identity run on data root `data`: starts atld with `packages`, waits for `services: ready`; `during` runs while it is up. The uids of both packages and of `android`, then atld stopped.
fn identity_run(
    rt: &Runtime,
    work: &Path,
    name: &str,
    packages: Vec<Package>,
    during: impl FnOnce() -> bool,
) -> Result<IdRun> {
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
    let done = until_child(&ready, &mut atld);
    let during = done.is_ok().then(during);
    let _ = run.stop(&mut atld)?;
    let read = atl_diag::logfiles::read;
    let atld_text = read(&run.atld_log());
    Ok(IdRun {
        a: uid_of(&atld_text, PACKAGE),
        b: uid_of(&atld_text, OTHER_PACKAGE),
        android: uid_of(&atld_text, PLATFORM_PACKAGE),
        during,
        fence: Fence {
            run: name.to_owned(),
            done,
        },
        services: read(&services),
        atld: atld_text,
    })
}

/// Run `r` has uids for A and B (each a need of its run).
fn both<'a>(what: &'a str, r: &'a IdRun) -> Check<'a> {
    Check::new(what).uid(&r.fence, r.a).uid(&r.fence, r.b)
}

/// Run `r` has A and B at run `first`'s uids: a uid missing is its run's need, a different one is wrong.
fn keeps<'a>(what: &'a str, first: &'a IdRun, r: &'a IdRun) -> Check<'a> {
    both(what, first)
        .uid(&r.fence, r.a)
        .uid(&r.fence, r.b)
        .same(r.a, first.a)
        .same(r.b, first.b)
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
        xtask::out::remove_tree(&data)?;
    }
    std::fs::create_dir_all(&data)?;
    let a = || Package::base(apk.to_path_buf());
    let b = || Package::base(other.clone());
    let rt = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
    let first = identity_run(&rt()?, &dir, "run1", vec![a(), b()], || true)?;
    if args.break_no_store {
        std::fs::remove_file(data.join("system").join("packages.json"))?;
    }
    // while run 2 holds R: a second atld on R must exit non-zero naming the holder's pid (the pid atld wrote into R/.lock)
    let mut lock_why = String::new();
    let second = identity_run(&rt()?, &dir, "run2", vec![], || {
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
    let third = identity_run(&rt()?, &dir, "run3", vec![b(), a()], || true)?;
    println!(
        "system-scan: identity uids run1 {:?} run2 {:?} run3 {:?}; android {:?}",
        (first.a, first.b),
        (second.a, second.b),
        (third.a, third.b),
        (first.android, second.android, third.android)
    );
    let checks = [
        Check::new("the platform package android keeps its uid in every run")
            .uid(&first.fence, first.android)
            .uid(&second.fence, second.android)
            .uid(&third.fence, third.android)
            .same(second.android, first.android)
            .same(third.android, first.android),
        both("run 1 installs A and B", &first),
        both(
            "run 2 (no session) has A and B: the /data boot scan",
            &second,
        ),
        keeps("run 2 keeps run 1's uids", &first, &second),
        keeps("run 3 (B then A) keeps run 1's uids", &first, &third),
    ];
    let runs = [&first, &second, &third];
    let identity = judge_read("identity", &checks, &dir, &runs.map(IdRun::logs));
    // the probe runs only behind run 2's fence; its own miss is a hang guard (Wrong)
    let lock = [
        Check::new("a second atld on the data root exits naming the holder's pid")
            .need(&[&second.fence], second.during.is_some())
            .clean(second.during != Some(false)),
    ];
    if second.during != Some(true) {
        println!("system-scan lock: {lock_why}");
    }
    let lock = judge_read("lock", &lock, &dir, &[second.logs()]);
    Ok(worst(&[identity, lock]))
}

/// Copies the tree `from` to `to` (a fixture version is made from the fixture in scratch, never in the repo).
/// One rescan start: its identity-run record, the installer runs its boot scan made (one log each) and the package settings it left.
struct Rescan {
    run: IdRun,
    installers: usize,
    settings: String,
}

/// The rescan arm (module doc).
fn rescan(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let other = fixture_runtime(root, args)?.apk.build(
        &root.join(OTHER_FIXTURE),
        &work.join("rescan-other"),
        &[],
        None,
        None,
    )?;
    let dir = work.join("rescan");
    let at = system_path();
    let at = at.trim_start_matches('/');
    let data = partition_data(&dir, "persistent", &[(apk, at)])?;
    let rt = fixture_runtime(root, args)?.with_data_root(&data);
    let start = |name: &str| -> Result<Rescan> {
        let run = identity_run(&rt, &dir, name, vec![], || true)?;
        let mut installers = 0;
        for e in std::fs::read_dir(dir.join(name).join("root").join("log"))? {
            installers += usize::from(
                e?.file_name()
                    .to_string_lossy()
                    .starts_with("installer-scan-"),
            );
        }
        let line = run.atld.lines().find(|l| l.contains("package scan: "));
        println!(
            "system-scan rescan {name}: {installers} installer runs; {}",
            line.unwrap_or("no package scan line")
        );
        let settings =
            std::fs::read_to_string(atl_data_root::system_dir(&data).join("packages.json"))?;
        Ok(Rescan {
            run,
            installers,
            settings,
        })
    };
    let code = atl_data_root::package_dir(&data, OTHER_PACKAGE, atl_data_root::Item::Apk);
    std::fs::create_dir_all(&code)?;
    std::fs::copy(&other, code.join("base.apk"))?;
    let first = start("first")?;
    if args.break_no_package_cache {
        std::fs::remove_dir_all(atl_data_root::package_cache_dir(&data))?;
    }
    let second = start("second")?;
    std::fs::remove_dir_all(&code)?;
    std::fs::remove_file(atl_data_root::partitions_dir(&data).join(at))?;
    let gone = start("gone")?;
    let named = |r: &Rescan, p: &str| r.settings.contains(&format!("\"{p}\""));
    let checks = [
        both("the first start parses both packages", &first.run).clean(first.installers > 1),
        Check::new("a start over unchanged packages runs no installer")
            .need(&[&second.run.fence], second.run.fence.done.is_ok())
            .clean(second.installers == 0),
        keeps(
            "that start has the package table of the start before it",
            &first.run,
            &second.run,
        )
        .clean(second.settings == first.settings),
        Check::new("a package whose dir is gone is gone, nothing else is")
            .uid(&gone.run.fence, gone.run.android)
            .same(gone.run.android, first.run.android)
            .clean(gone.run.a.is_none() && gone.run.b.is_none())
            .clean(!named(&gone, OTHER_PACKAGE) && named(&gone, PLATFORM_PACKAGE)),
    ];
    let runs = [&first, &second, &gone];
    Ok(judge_read(
        "rescan",
        &checks,
        &dir,
        &runs.map(|r| r.run.logs()),
    ))
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dst = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &dst)?;
        } else {
            std::fs::copy(e.path(), dst)?;
        }
    }
    Ok(())
}

/// The fixture at `version` (its manifest's versionCode), built signed by `signer` (None: the debug key).
fn version_apk(
    root: &Path,
    rt: &Runtime,
    work: &Path,
    version: u32,
    signer: Option<&Signer>,
) -> Result<PathBuf> {
    let src = work.join("updated").join(format!("src-v{version}"));
    if src.exists() {
        std::fs::remove_dir_all(&src)?;
    }
    copy_tree(&root.join(FIXTURE), &src)?;
    let manifest = src.join("AndroidManifest.xml");
    let text = std::fs::read_to_string(&manifest)?;
    ensure!(
        text.contains("android:versionCode=\"1\""),
        "{}: no versionCode 1 to set",
        manifest.display()
    );
    std::fs::write(
        &manifest,
        text.replace(
            "android:versionCode=\"1\"",
            &format!("android:versionCode=\"{version}\""),
        ),
    )?;
    let out = work.join("updated").join(format!("apk-v{version}"));
    match signer {
        Some(s) => rt.apk.build_signed(s, &src, &out, &[], None, None, &[]),
        None => rt.apk.build(&src, &out, &[], None, None),
    }
}

/// What one updated-row run left: the app's log, atld's log, the services' log, and its done-line fence.
struct Left {
    app: String,
    atld: String,
    services: String,
    fence: Fence,
}

impl Left {
    fn logs(&self) -> (&str, &str) {
        (&self.services, &self.atld)
    }
}

/// One updated-row run on data root `data` with the system copy `system` (if any) placed in /product: launches the fixture, waits for its done line, stops atld.
fn updated_run(
    rt: Runtime,
    work: &Path,
    name: &str,
    packages: Vec<Package>,
    system: Option<&Path>,
) -> Result<Left> {
    let rt = match system {
        Some(s) => rt.with_fixture_file(s.to_path_buf(), &system_path()),
        None => rt,
    };
    let dir = work.join("updated").join(name);
    let run = Run {
        root: dir.join("root"),
        scratch: dir.join("scratch"),
        launch: Some(PACKAGE.to_owned()),
        packages,
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let done_line = |t: &str| t.contains(DONE);
    let app = run.log(PACKAGE);
    let done = Wait::log(
        "system-scan-updated-done",
        format!("no {DONE:?} line within {LIMIT:?}"),
        LIMIT,
        &app,
        &done_line,
    )
    .every(LOOP_POLL);
    // the done line fences the run: a check missing a line this run should have written is this miss's consequence (Late: the starvation rule weighs it; Exited: never excused), a wrong one an event ([`Check`])
    let done = until_child(&done, &mut atld);
    let _ = run.stop(&mut atld)?;
    let read = atl_diag::logfiles::read;
    Ok(Left {
        app: read(&run.log(PACKAGE)),
        atld: read(&run.atld_log()),
        services: read(&run.log("services")),
        fence: Fence {
            run: name.to_owned(),
            done,
        },
    })
}

/// The fixture's product path (the system arm's).
fn system_path() -> String {
    format!("{}/app/{MODULE}/{MODULE}.apk", atl_android_paths::PRODUCT)
}

/// The updated-system row (SP4-2, module doc): fixture versions 1 and 2 (the system key), 3 (another key) and 9 (system), one data root R, the system copy v1 placed by `--file` in
/// runs 1-4 and v9 in run 5. Run 2 installs v2 as an update over the system copy; run 3 gives no session and keeps it; run 4 refuses v3 (INSTALL_FAILED_UPDATE_INCOMPATIBLE) and starts v2;
/// run 5 finds a newer system copy: the /data update goes, the app's data dir (the marker file of run 1) stays.
fn updated_system(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    let rt = fixture_runtime(root, args)?;
    let other = rt.apk.signer.with_keystore(
        &rt.apk.jdk,
        &work.join("updated").join("other.keystore"),
        "CN=ATL other key",
    )?;
    let v = Versions {
        v1: version_apk(root, &rt, work, 1, None)?,
        v2: version_apk(root, &rt, work, 2, None)?,
        v3: version_apk(root, &rt, work, 3, Some(&other))?,
        v9: version_apk(root, &rt, work, 9, None)?,
    };
    let codes = [
        updated_row(root, args, work, &v)?,
        store_lost(root, args, work, &v)?,
        preinstalled(root, args, work, &v)?,
        parse_fail(root, args, work, &v)?,
    ];
    Ok(worst(&codes))
}

/// The fixture versions of the updated-system rows: v1, v2, v9 by the system (debug) key, v3 by another key.
struct Versions {
    v1: PathBuf,
    v2: PathBuf,
    v3: PathBuf,
    v9: PathBuf,
}

/// A fresh, empty data root `work/updated/<name>`.
fn fresh_data(work: &Path, name: &str) -> Result<PathBuf> {
    let data = work.join("updated").join(name);
    if data.exists() {
        xtask::out::remove_tree(&data)?;
    }
    std::fs::create_dir_all(&data)?;
    Ok(data)
}

/// The /data code dir atld keeps for PACKAGE under data root `data`.
fn data_apk(data: &Path) -> PathBuf {
    data.join("apps").join(PACKAGE).join("apk")
}

/// Row `store-lost` (SP4-2b): run 1 installs v2 as an update over the system copy v1; R's `system/packages.json` is then removed; run 2 (no session, v1 placed) has no updated row.
/// AOSP: no settings -> the system copy scans as a new system package; the /data copy is a duplicate (assertPackageIsValid :4669-4673, INSTALL_FAILED_DUPLICATE_PACKAGE) and,
/// not a system dir, its code is deleted (installPackagesFromDir :3884-3890 "Deleting invalid package at"); its data dir is not touched.
fn store_lost(root: &Path, args: &Args, work: &Path, v: &Versions) -> Result<ExitCode> {
    let data = fresh_data(work, "store-lost-data")?;
    let rt = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
    let r1 = updated_run(
        rt()?,
        work,
        "store-lost-run1",
        vec![Package::base(v.v2.clone())],
        Some(&v.v1),
    )?;
    std::fs::remove_file(data.join("system").join("packages.json"))?;
    let r2 = updated_run(rt()?, work, "store-lost-run2", vec![], Some(&v.v1))?;
    let checks = store_lost_checks(&r1, &r2, !data_apk(&data).exists());
    Ok(judge_read(
        "store-lost",
        &checks,
        &work.join("updated"),
        &[r1.logs(), r2.logs()],
    ))
}

/// Row `store-lost`'s checks over its two runs; `code_gone`: R's /data code dir is gone after run 2.
fn store_lost_checks<'a>(r1: &'a Left, r2: &'a Left, code_gone: bool) -> [Check<'a>; 3] {
    let (f1, f2) = (&r1.fence, &r2.fence);
    [
        Check::new("run 1 installs v2 as the update of the system copy")
            .app(&[f1], &r1.app, "version", "version 2")
            .app(&[f1], &r1.app, "updated", "updated true"),
        Check::new(
            "run 2 (store lost): the system copy v1 stands, not updated, sourceDir in /product",
        )
        .system_copy(&[f2], &r2.app, "version 1"),
        Check::new(
            "run 2: the /data copy is a duplicate, its code deleted (Deleting invalid package), the data dir's marker stays",
        )
        .said(
            &[f2],
            &r2.services,
            &format!("Deleting invalid package at /data/app/{PACKAGE}"),
        )
        .clean(code_gone)
        .app(&[f2], &r2.app, "marker", "marker kept"),
    ]
}

/// Row `parse-fail`: run 1 installs v1 on /data (no system copy); its base.apk and a system copy (v1, placed in run 2) are then truncated to half; run 2 gives no session.
/// AOSP installPackagesFromDir (:3870-3890): both fail to parse; the /data dir's code is deleted ("Deleting invalid package at"), the system one is not (SCAN_AS_SYSTEM); the scan goes on.
fn parse_fail(root: &Path, args: &Args, work: &Path, v: &Versions) -> Result<ExitCode> {
    let data = fresh_data(work, "parse-fail-data")?;
    let rt = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
    let r1 = updated_run(
        rt()?,
        work,
        "parse-fail-run1",
        vec![Package::base(v.v1.clone())],
        None,
    )?;
    let truncate = |from: &Path, to: &Path| -> Result<()> {
        let bytes = std::fs::read(from)?;
        std::fs::write(to, &bytes[..bytes.len() / 2])?;
        Ok(())
    };
    let base = data_apk(&data).join("base.apk");
    let installed = base.exists();
    truncate(&base, &base)?;
    let system = work.join("updated").join("parse-fail-system.apk");
    truncate(&v.v1, &system)?;
    let r2 = updated_run(rt()?, work, "parse-fail-run2", vec![], Some(&system))?;
    let data_dir = format!("{}/{PACKAGE}", atl_android_paths::DATA_APP);
    let (f1, f2) = (&r1.fence, &r2.fence);
    let checks = [
        Check::new("run 1 installs v1 on /data")
            .app(&[f1], &r1.app, "version", "version 1")
            .clean(installed),
        Check::new(
            "run 2: the /data copy fails to parse, its code deleted (Deleting invalid package)",
        )
        .said(
            &[f2],
            &r2.services,
            &format!("scan {data_dir}: skipped: failed to parse"),
        )
        .said(
            &[f2],
            &r2.services,
            &format!("Deleting invalid package at {data_dir}"),
        )
        .clean(!data_apk(&data).exists()),
        Check::new(
            "run 2: the system copy fails to parse and is not deleted; the scan goes on (2 skipped)",
        )
        .said(&[f2], &r2.services, "skipped: failed to parse")
        .clean(!r2.services.contains(&format!(
            "Deleting invalid package at {}",
            atl_android_paths::PRODUCT
        )))
        // the scan's summary (`scan: <n> system packages, <m> skipped`): another count is wrong
        .line(
            &[f2],
            &r2.services,
            "system packages, ",
            "system packages, 2 skipped",
        ),
    ];
    Ok(judge_read(
        "parse-fail",
        &checks,
        &work.join("updated"),
        &[r1.logs(), r2.logs()],
    ))
}

/// Row `preinstalled` (SP4-2b, microG over an existing install): run 1 installs a /data copy with no system copy; run 2 places a system copy of the same name (addForInitLI
/// scanSystemPackageLI :4397-4459, the /data row not a system one). Cases: mismatch (v3 of another key on /data, v1 system: signature mismatch, the /data package goes),
/// newer (v1 on /data, v2 system: enabled, the /data code goes, data kept), older (v2 on /data, v1 system: the system copy hidden, the /data copy scans as its update).
fn preinstalled(root: &Path, args: &Args, work: &Path, v: &Versions) -> Result<ExitCode> {
    // a case's run 1 (the /data install) fences its run 2 too: a run-2 line missing after a late run 1 is that miss's consequence
    let case = |name: &str, on_data: &Path, system: &Path| -> Result<(Left, Left, PathBuf)> {
        let data = fresh_data(work, &format!("pre-{name}-data"))?;
        let rt = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
        let r1 = updated_run(
            rt()?,
            work,
            &format!("pre-{name}-run1"),
            vec![Package::base(on_data.to_path_buf())],
            None,
        )?;
        let r2 = updated_run(
            rt()?,
            work,
            &format!("pre-{name}-run2"),
            vec![],
            Some(system),
        )?;
        Ok((r1, r2, data))
    };
    let (mismatch1, mismatch, mismatch_data) = case("mismatch", &v.v3, &v.v1)?;
    let (newer1, newer, newer_data) = case("newer", &v.v1, &v.v2)?;
    let (older1, older, older_data) = case("older", &v.v2, &v.v1)?;
    let fm = [&mismatch1.fence, &mismatch.fence];
    let fnew = [&newer1.fence, &newer.fence];
    let fo = [&older1.fence, &older.fence];
    let checks = [
        Check::new(
            "mismatch: System package signature mismatch, the /data code goes, the system copy v1 stands",
        )
        .verdict(&fm, &mismatch.services, "signature mismatch")
        .clean(!data_apk(&mismatch_data).exists())
        .system_copy(&fm, &mismatch.app, "version 1"),
        Check::new(
            "newer: System package enabled, the /data code goes, the system copy v2 stands, the data dir's marker stays",
        )
        .verdict(&fnew, &newer.services, "enabled")
        .clean(!data_apk(&newer_data).exists())
        .system_copy(&fnew, &newer.app, "version 2")
        .app(&fnew, &newer.app, "marker", "marker kept"),
        Check::new(
            "older: System package disabled, the /data v2 runs as the update (FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP, sourceDir in /data)",
        )
        .verdict(&fo, &older.services, "disabled")
        .clean(data_apk(&older_data).exists())
        .app(&fo, &older.app, "version", "version 2")
        .app(&fo, &older.app, "updated", "updated true")
        .app(
            &fo,
            &older.app,
            "system",
            &format!("system true source /data/app/{PACKAGE}/base.apk"),
        )
        .app(&fo, &older.app, "marker", "marker kept"),
    ];
    let runs = [&mismatch1, &mismatch, &newer1, &newer, &older1, &older];
    Ok(judge_read(
        "preinstalled",
        &checks,
        &work.join("updated"),
        &runs.map(Left::logs),
    ))
}

/// The updated-system row proper (module doc).
fn updated_row(root: &Path, args: &Args, work: &Path, v: &Versions) -> Result<ExitCode> {
    let data = fresh_data(work, "data")?;
    let fresh = || -> Result<Runtime> { Ok(fixture_runtime(root, args)?.with_data_root(&data)) };
    let (v1, v9) = (Some(v.v1.as_path()), Some(v.v9.as_path()));
    let r1 = updated_run(fresh()?, work, "run1", vec![], v1)?;
    let r2 = updated_run(
        fresh()?,
        work,
        "run2",
        vec![Package::base(v.v2.clone())],
        v1,
    )?;
    let r3 = updated_run(fresh()?, work, "run3", vec![], v1)?;
    let r4 = updated_run(
        fresh()?,
        work,
        "run4",
        vec![Package::base(v.v3.clone())],
        v1,
    )?;
    let r5 = updated_run(fresh()?, work, "run5", vec![], v9)?;
    let (u1, u2, u3, u5) = (
        uid_of(&r1.atld, PACKAGE),
        uid_of(&r2.atld, PACKAGE),
        uid_of(&r3.atld, PACKAGE),
        uid_of(&r5.atld, PACKAGE),
    );
    let (f1, f2, f3, f4, f5) = (&r1.fence, &r2.fence, &r3.fence, &r4.fence, &r5.fence);
    let checks = [
        Check::new("run 1 scans the system copy at version 1, not updated")
            .app(&[f1], &r1.app, "version", "version 1")
            .app(&[f1], &r1.app, "updated", "updated false")
            .uid(f1, u1),
        Check::new(
            "run 2 installs v2 over the system copy: FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP, sourceDir in /data, run 1's uid",
        )
        .update_on(&[f2], &r2.app)
        .uid(f2, u2)
        .uid(f1, u1)
        .same(u2, u1),
        Check::new("run 3 (no session) keeps the update: as run 2, run 1's uid")
            .update_on(&[f3], &r3.app)
            .app(&[f3], &r3.app, "marker", "marker kept")
            .uid(f3, u3)
            .uid(f1, u1)
            .same(u3, u1),
        Check::new(
            "run 4 refuses v3 of another key (INSTALL_FAILED_UPDATE_INCOMPATIBLE) and the start goes on at v2",
        )
        .said(&[f4], &r4.atld, "INSTALL_FAILED_UPDATE_INCOMPATIBLE")
        .update_on(&[f4], &r4.app),
        Check::new(
            "run 5 (v9 in /product): System package updated, the /data code goes, sourceDir in /product, not updated, the data dir's marker stays",
        )
        .verdict(&[f5], &r5.services, "updated")
        .app(&[f5], &r5.app, "version", "version 9")
        .app(&[f5], &r5.app, "updated", "updated false")
        .app(&[f5], &r5.app, "system", &format!("source {}", system_path()))
        .app(&[f5], &r5.app, "marker", "marker kept")
        .clean(!data_apk(&data).exists())
        .uid(f5, u5)
        .uid(f1, u1)
        .same(u5, u1),
    ];
    println!("system-scan: updated-system uids run1 {u1:?} run2 {u2:?} run3 {u3:?} run5 {u5:?}");
    let runs = [&r1, &r2, &r3, &r4, &r5];
    Ok(judge_read(
        "updated-system",
        &checks,
        &work.join("updated"),
        &runs.map(Left::logs),
    ))
}

/// A row's verdict without a single run's log tails (the identity runs' logs are under `dir`). A failing row is first offered to `excuse` (the starvation rule): Some(code) is the verdict.
fn judge_rows(
    arm: &str,
    checks: &[(&str, bool)],
    dir: &Path,
    excuse: impl FnOnce() -> Option<ExitCode>,
) -> ExitCode {
    let row = format!("system-scan {arm}");
    let whys = judge_checks(&row, checks);
    if whys.is_empty() {
        println!("system-scan: {arm} pass ({} checks)", checks.len());
        return ExitCode::SUCCESS;
    }
    if let Some(code) = excuse() {
        return code;
    }
    println!("system-scan {arm}: logs under {}", dir.display());
    println!("{}", crate::verdict::gate(&row, &whys));
    ExitCode::FAILURE
}

/// A row of log-reading checks ([`Check`]): a failing row goes to the starvation rule with its checks' faults ([`read_checks`]), unless a fence's child exited (a death is never excused).
/// `logs`: `(services, atld)` of each of the row's runs.
fn judge_read(arm: &str, checks: &[Check], dir: &Path, logs: &[(&str, &str)]) -> ExitCode {
    let (plain, faults) = read_checks(checks);
    judge_rows(arm, &plain, dir, || {
        if faults.iter().any(|m| matches!(m, Miss::Exited { .. })) {
            return None;
        }
        crate::starvation::judge_row(
            &format!("system-scan {arm}"),
            &faults,
            &joined(logs.iter().map(|l| l.0)),
            &joined(logs.iter().map(|l| l.1)),
        )
    })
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
    let library = format!("AtlSystemScan: library {at}!/lib/{FOREIGN_ABI}/libatlscanprobe.so");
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
        (
            "row foreign-abi: the class loader finds the APK's arm64-v8a library",
            args.break_as_session || text.contains(&library),
        ),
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

/// Row `signature` (system-packages SP5-2): package android's signature permission GRANT_RUNTIME_PERMISSIONS is granted to a package signed like android (the platform role) and not to
/// a testkey-signed one (AOSP shouldGrantPermissionBySignature :3359-3384; expected values from that rule). The platform fixture (java/platform-fixture) is placed in /product and launched;
/// the control (java/signing-fixture, same permission request) is installed beside it. Its own permission check and a check of the control by name are log lines of the fixture.
fn signature_arm(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    let rt = fixture_runtime(root, args)?;
    let platform = rt
        .out
        .join("partitions/product/app")
        .join(PLATFORM_MODULE)
        .join(format!("{PLATFORM_MODULE}.apk"));
    let control = rt
        .out
        .join("partitions/system/app")
        .join(CONTROL_MODULE)
        .join(format!("{CONTROL_MODULE}.apk"));
    ensure!(
        platform.is_file() && control.is_file(),
        "missing input {} or {} (xtask native builds goals {PLATFORM_MODULE}, {CONTROL_MODULE})",
        platform.display(),
        control.display()
    );
    let at = format!(
        "{}/app/{PLATFORM_MODULE}/{PLATFORM_MODULE}.apk",
        atl_android_paths::PRODUCT
    );
    let rt = rt.with_fixture_file(platform, &at);
    let arm = work.join("signature");
    let run = Run {
        root: arm.join("root"),
        scratch: arm.join("scratch"),
        launch: Some(FIXTURE_PACKAGE.to_owned()),
        packages: vec![Package::base(control)],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let read = atl_diag::logfiles::read;
    let log = run.log(FIXTURE_PACKAGE);
    let start = Instant::now();
    let done_line = |t: &str| t.contains(PLATFORM_DONE);
    let done = Wait::log(
        "system-scan-signature-done",
        format!("no {PLATFORM_DONE:?} line within {LIMIT:?}"),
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
    if args.verbose {
        println!("---- signature app log\n{text}");
    }
    let checks = [
        (
            "the control (testkey) is installed beside the platform fixture",
            text.contains(&format!(
                "{PLATFORM_MODULE}: control installed {CONTROL_PACKAGE}"
            )),
        ),
        (
            "row signature: the platform-signed fixture holds package android's signature permission",
            text.contains(&format!("{PLATFORM_MODULE}: self {PERMISSION} GRANTED")),
        ),
        (
            "row signature: not privileged (product/app), it holds android's signature|privileged permission by its signer (the allowlist passes a non-privileged package)",
            text.contains(&format!("{PLATFORM_MODULE}: self {PRIVILEGED} GRANTED")),
        ),
        (
            "row signature: the testkey-signed control does not hold it",
            text.contains(&format!("{PLATFORM_MODULE}: control {PERMISSION} DENIED")),
        ),
    ];
    let mut whys = match &outcome {
        Err(late @ Miss::Late { .. }) => stopped_at("system-scan signature", &checks, late),
        _ => judge_checks("system-scan signature", &checks),
    };
    if whys.is_empty() {
        println!(
            "system-scan signature: pass ({} checks in {:.1?})",
            checks.len(),
            start.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if ended.is_none() {
        let faults: Vec<Miss> = match &outcome {
            Err(late @ Miss::Late { .. }) => vec![late.clone()],
            _ => whys.iter().cloned().map(Miss::Wrong).collect(),
        };
        let services = read(&run.log("services"));
        if let Some(code) = crate::starvation::judge_row(
            "system-scan signature",
            &faults,
            &services,
            &read(&run.atld_log()),
        ) {
            return Ok(code);
        }
    }
    if let Some(e) = ended {
        whys.push(format!("atld exited {e}"));
    }
    println!("---- atld log\n{}", tail(&read(&run.atld_log()), TAIL));
    println!("---- app log (last {TAIL})\n{}", tail(&text, TAIL));
    println!("{}", crate::verdict::gate("system-scan signature", &whys));
    Ok(ExitCode::FAILURE)
}

/// Row `privapp`: the fixture's allowlist file (java/platform-fixture), placed at the product partition's permission dir.
const PRIVAPP_FILE: &str = "java/platform-fixture/privapp-permissions-atl-fixture.xml";
/// CHANGE_COMPONENT_ENABLED_STATE: signature|privileged|role, package android's (core/res/AndroidManifest.xml:6402-6403).
const PRIVILEGED: &str = "android.permission.CHANGE_COMPONENT_ENABLED_STATE";
/// The services' start failure on an allowlist violation (PermissionManagerServiceImpl :4394-4397's text).
const VIOLATION: &str = "Signature|privileged permissions not in privapp-permissions allowlist";

/// What a privapp run left: whether atld exited before the fixture's done line, and the app, services and atld logs.
struct PrivappLeft {
    exited: bool,
    app: String,
    logs: String,
}

/// One privapp run: `apk` placed as /product/priv-app/AtlPlatformFixture, `allowlist` (a file text) at /product/etc/permissions/, launched; waits for the done line or atld's exit.
fn privapp_run(
    root: &Path,
    args: &Args,
    work: &Path,
    name: &str,
    apk: &Path,
    allowlist: Option<&str>,
) -> Result<PrivappLeft> {
    let dir = work.join("privapp").join(name);
    std::fs::create_dir_all(&dir)?;
    let at = format!(
        "{}/priv-app/{PLATFORM_MODULE}/{PLATFORM_MODULE}.apk",
        atl_android_paths::PRODUCT
    );
    let mut rt = fixture_runtime(root, args)?.with_fixture_file(apk.to_path_buf(), &at);
    if let Some(text) = allowlist {
        let file = dir.join("privapp-permissions-atl-fixture.xml");
        std::fs::write(&file, text)?;
        rt = rt.with_fixture_file(
            file,
            &format!(
                "{}/etc/permissions/privapp-permissions-atl-fixture.xml",
                atl_android_paths::PRODUCT
            ),
        );
    }
    privapp_start(rt, &dir)
}

/// Starts atld on `rt` with the fixture launched and waits for its done line or its exit; the run's root and scratch lie under `dir`.
fn privapp_start(rt: Runtime, dir: &Path) -> Result<PrivappLeft> {
    let run = Run {
        root: dir.join("root"),
        scratch: dir.join("scratch"),
        launch: Some(FIXTURE_PACKAGE.to_owned()),
        packages: vec![],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let log = run.log(FIXTURE_PACKAGE);
    let done_line = |t: &str| t.contains(PLATFORM_DONE);
    let done = Wait::log(
        "system-scan-privapp-done",
        format!("no {PLATFORM_DONE:?} line within {LIMIT:?}"),
        LIMIT,
        &log,
        &done_line,
    )
    .every(LOOP_POLL);
    let outcome = until_child(&done, &mut atld);
    let exited = matches!(outcome, Err(Miss::Exited { .. }));
    if !exited {
        let _ = atld.kill();
        atld.wait()?;
    }
    let read = atl_diag::logfiles::read;
    Ok(PrivappLeft {
        exited,
        app: read(&log),
        logs: format!("{}\n{}", read(&run.log("services")), read(&run.atld_log())),
    })
}

/// Row `install-session` (PackageInstallerSession, G9): the lines are AOSP's for a privileged installer -- no confirmation, STATUS_SUCCESS (0) with the installed package, a `.apk`-less file name accepted,
/// an abandoned session gone; the calls a store makes between its writes and its commit (checksums, app metadata, the data loader query) answered, their files installed beside the APKs.
/// Updates (AOSP InstallPackageHelper): a downgrade of a non-debuggable app is STATUS_FAILURE_INVALID (4); a system package's update lives in /data/app with FLAG_UPDATED_SYSTEM_APP beside FLAG_SYSTEM.
fn install_session_arm(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    const STORE: &str = "com.example.atlsessioninstaller";
    const TARGET: &str = "com.example.atlsessiontarget";
    const WATCHED: &str = "com.example.atlusagetarget";
    let rt = fixture_runtime(root, args)?;
    let dir = work.join("install-session");
    let fixtures = root.join("xtask-harness/testdata");
    let build = |name: &str, assets: Option<&Path>| {
        rt.apk
            .build(&fixtures.join(name), &dir.join(name), &[], None, assets)
    };
    // the fixture with its versionCode rewritten to 2, built apart from version 1
    let build_v2 = |name: &str| -> Result<PathBuf> {
        let source = dir.join(format!("{name}-v2-source"));
        let _ = std::fs::remove_dir_all(&source);
        crate::broadcast::copy_tree(&fixtures.join(name), &source)?;
        let manifest = source.join("AndroidManifest.xml");
        let text = std::fs::read_to_string(&manifest)?;
        let v2 = text.replace("android:versionCode=\"1\"", "android:versionCode=\"2\"");
        ensure!(v2 != text, "{}: no versionCode 1", manifest.display());
        std::fs::write(&manifest, v2)?;
        rt.apk
            .build(&source, &dir.join(format!("{name}-v2")), &[], None, None)
    };
    let assets = dir.join("assets");
    std::fs::create_dir_all(&assets)?;
    std::fs::copy(build("session-target", None)?, assets.join("base.apk"))?;
    std::fs::copy(build("session-split", None)?, assets.join("split.apk"))?;
    std::fs::copy(
        build("session-split-more", None)?,
        assets.join("split-more.apk"),
    )?;
    std::fs::copy(build_v2("session-target")?, assets.join("target2.apk"))?;
    std::fs::copy(build_v2("session-installer")?, assets.join("self2.apk"))?;
    let store = build("session-installer", Some(&assets))?;
    let watched = build("usage-target", None)?;
    // the store is an activity, so its app needs a window (without one ActivityManager ends it) and hwui a GL driver
    let nested = crate::nested_wayland::NestedCompositor::start(&dir.join("nested"))?;
    let rt = fixture_runtime(root, args)?
        .with_gralloc(root)?
        .with_gl_driver(root)?
        .with_ui("gtk")
        .with_wayland(&nested.socket)
        .with_fixture_file(
            watched,
            &format!(
                "{}/app/AtlUsageTarget/AtlUsageTarget.apk",
                atl_android_paths::PRODUCT
            ),
        )
        .with_fixture_file(
            store,
            &format!(
                "{}/priv-app/AtlSessionStore/AtlSessionStore.apk",
                atl_android_paths::PRODUCT
            ),
        )
        .with_fixture_file(
            fixtures.join("session-installer/privapp-permissions.xml"),
            &format!(
                "{}/etc/permissions/privapp-permissions-atl-session.xml",
                atl_android_paths::PRODUCT
            ),
        );
    let run = Run {
        root: dir.join("root"),
        scratch: dir.join("scratch"),
        launch: Some(STORE.to_owned()),
        packages: vec![],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    // the status and the broadcast reach the store on their own queues; the inherit session (a split added to the installed app, then its abandon) follows the first status and ends the store's install work, so the app starts after it
    let store_log = run.log(STORE);
    let told = |t: &str| {
        t.contains("AtlSession: added ")
            && t.contains("AtlSession: status=")
            && t.contains("AtlSession: inherit abandon=")
    };
    let _ = until_child(
        &Wait::log(
            "system-scan-install-session-status",
            "the store heard no status and PACKAGE_ADDED".to_owned(),
            LIMIT,
            &store_log,
            &told,
        )
        .every(LOOP_POLL),
        &mut atld,
    );
    // another app on screen and gone, as the store reads it (testdata/session-installer Usage)
    let watching = |t: &str| t.contains("AtlSession: usage watching");
    let watched_read = |t: &str| t.contains("AtlSession: usage stats ");
    let mut outcome = until_child(
        &Wait::log(
            "system-scan-install-session-usage-watching",
            format!("the store did not watch within {LIMIT:?}"),
            LIMIT,
            &store_log,
            &watching,
        )
        .every(LOOP_POLL),
        &mut atld,
    )
    .is_ok()
        && run.control(&format!("start {WATCHED}/.Main")).is_ok()
        && until_child(
            &Wait::log(
                "system-scan-install-session-usage",
                format!("the store did not read the usage of {WATCHED} within {LIMIT:?}"),
                LIMIT,
                &store_log,
                &watched_read,
            )
            .every(LOOP_POLL),
            &mut atld,
        )
        .is_ok();
    // the desktop's launcher starts it: a store's own start of another package's activity in a new task is not modelled (activity_start.rs)
    let log = run.log(TARGET);
    let started = |t: &str| t.contains("AtlSessionTarget: started");
    let done = Wait::log(
        "system-scan-install-session",
        format!("the installed app did not start within {LIMIT:?}"),
        LIMIT,
        &log,
        &started,
    )
    .every(LOOP_POLL);
    outcome &= run.control(&format!("start {TARGET}/.Main")).is_ok()
        && until_child(&done, &mut atld).is_ok();
    // the store's updates, on screen (the installed app starts them, testdata/session-target): the last one kills the store
    let services_log = run.log("services");
    let published = |t: &str| t.contains(&format!(": installed {STORE}"));
    outcome &= until_child(
        &Wait::log(
            "system-scan-install-session-self-update",
            format!("the store's own update was not published within {LIMIT:?}"),
            LIMIT,
            &services_log,
            &published,
        )
        .every(LOOP_POLL),
        &mut atld,
    )
    .is_ok();
    // the store was on screen when its update stopped it: the desktop default starts it again, with no `control start`
    // its last line: the run stops right after, and the rows below read the version line before it too
    let updated = |t: &str| t.contains("AtlSession: updated storage");
    outcome &= until_child(
        &Wait::log(
            "system-scan-install-session-relaunch",
            format!("the updated store was not started again within {LIMIT:?}"),
            LIMIT,
            &store_log,
            &updated,
        )
        .every(LOOP_POLL),
        &mut atld,
    )
    .is_ok();
    let alive = atld.try_wait()?.is_none();
    let app_ended = run.app_ended();
    run.stop(&mut atld)?;
    let read = atl_diag::logfiles::read;
    let relaunch = format!("relaunching {STORE}: its update stopped a live activity");
    let relaunched = read(&services_log).contains(&relaunch);

    // switch off (AOSP): the same self-update leaves the store stopped, and the desktop's launcher starts it
    let rt = rt.without_relaunch_after_update();
    let off = Run {
        root: dir.join("root-off"),
        scratch: dir.join("scratch-off"),
        launch: Some(STORE.to_owned()),
        packages: vec![],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&off)?;
    let off_store_log = off.log(STORE);
    let off_services_log = off.log("services");
    let installed_target = until_child(
        &Wait::log(
            "system-scan-install-session-off-status",
            "the store heard no status and PACKAGE_ADDED".to_owned(),
            LIMIT,
            &off_store_log,
            &told,
        )
        .every(LOOP_POLL),
        &mut atld,
    )
    .is_ok();
    // the relaunch, were there one, is logged before the publish line
    let left_stopped = installed_target
        && off.control(&format!("start {TARGET}/.Main")).is_ok()
        && until_child(
            &Wait::log(
                "system-scan-install-session-off-self-update",
                format!("the store's own update was not published within {LIMIT:?}"),
                LIMIT,
                &off_services_log,
                &published,
            )
            .every(LOOP_POLL),
            &mut atld,
        )
        .is_ok()
        && !read(&off_services_log).contains(&relaunch)
        && atld.try_wait()?.is_none();
    let started_by_hand = left_stopped
        && off.control(&format!("start {STORE}/.Main")).is_ok()
        && until_child(
            &Wait::log(
                "system-scan-install-session-off-updated",
                format!("the updated store did not start within {LIMIT:?}"),
                LIMIT,
                &off_store_log,
                &updated,
            )
            .every(LOOP_POLL),
            &mut atld,
        )
        .is_ok();
    off.stop(&mut atld)?;
    drop(nested);
    let (store, target) = (read(&store_log), read(&log));
    let watched = read(&run.log(WATCHED));
    let hash = |name: &str| -> Result<String> {
        Ok(crate::test_apks::sha256_hex(&std::fs::read(
            assets.join(name),
        )?))
    };
    let files = format!(
        "AtlSessionTarget: files base={} split={}",
        hash("base.apk")?,
        hash("split-more.apk")?
    );
    let checks = [
        (
            "an app on screen is PROCESS_STATE_TOP to another",
            &store,
            "AtlSession: usage on screen state=2",
        ),
        (
            "and no longer once it left",
            &store,
            "AtlSession: usage left the screen",
        ),
        (
            "usage events: resumed, paused, stopped",
            &store,
            "AtlSession: usage events=[1, 2, 23]",
        ),
        (
            "usage stats of the time on screen",
            &store,
            "AtlSession: usage stats foreground=true used=true",
        ),
        (
            "a store reads another app's storage sizes",
            &store,
            "AtlSession: storage disk=true cache=true data=true systemApk=0 user=true",
        ),
        (
            "without PACKAGE_USAGE_STATS an app reads its own storage sizes only",
            &watched,
            "AtlUsageTarget: storage self=true other=denied",
        ),
        (
            "without PACKAGE_USAGE_STATS an app reads its own events only",
            &watched,
            "AtlUsageTarget: all=false self=true",
        ),
        (
            "abandoned session is gone",
            &store,
            "AtlSession: abandoned info=null",
        ),
        (
            "staged names",
            &store,
            "AtlSession: names [base, split_extra.apk]",
        ),
        (
            "data loader params of a plain session",
            &store,
            "AtlSession: loader=null",
        ),
        (
            "PACKAGE_ADDED",
            &store,
            "AtlSession: added com.example.atlsessiontarget",
        ),
        (
            "commit status",
            &store,
            "AtlSession: status=0 package=com.example.atlsessiontarget message=INSTALL_SUCCEEDED",
        ),
        (
            "a MODE_INHERIT_EXISTING session commits",
            &store,
            "AtlSession: inherit status=0 package=com.example.atlsessiontarget message=INSTALL_SUCCEEDED",
        ),
        (
            "and the package holds the inherited split beside the installed one",
            &store,
            "AtlSession: inherit splits=[extra, more]",
        ),
        (
            "the owner's abandon of the finished session succeeds",
            &store,
            "AtlSession: inherit abandon=ok",
        ),
        (
            "installed app starts with its splits",
            &target,
            "AtlSessionTarget: started splits=[extra, more]",
        ),
        (
            "the base is kept and the split is the session's file, byte for byte (the store's assets, hashed here)",
            &target,
            files.as_str(),
        ),
        (
            "and runs the inherited split's code",
            &target,
            "AtlSessionTarget: split code=inherited-split-code",
        ),
        (
            "checksums and app metadata installed",
            &target,
            "AtlSessionTarget: digests=40,40 metadata=true",
        ),
        (
            "the installed app reads the store as its installer",
            &target,
            "AtlSessionTarget: installer=com.example.atlsessioninstaller installing=com.example.atlsessioninstaller initiating=com.example.atlsessioninstaller signers=1",
        ),
        (
            "update of an installed app",
            &store,
            "AtlSession: update target status=0",
        ),
        (
            "a downgrade is refused with AOSP's status",
            &store,
            "AtlSession: update downgrade status=4 message=INSTALL_FAILED_VERSION_DOWNGRADE",
        ),
        (
            "a system package's update runs from /data/app",
            &store,
            "AtlSession: updated version=2 system=true updatedSystem=true code=/data/app/com.example.atlsessioninstaller/",
        ),
        (
            "and its /data code is measured",
            &store,
            "AtlSession: updated storage code=true apk=true",
        ),
    ];
    let mut ok = outcome;
    for (what, held) in [
        ("the run goes on after a self-update", alive),
        ("a self-update is not the app's end (run-apk)", !app_ended),
        ("an app its own update stopped is relaunched", relaunched),
        (
            "--relaunch-after-update false leaves it stopped",
            left_stopped,
        ),
        ("and the desktop's launcher starts it", started_by_hand),
    ] {
        ok &= held;
        println!(
            "system-scan: row install-session: {what}: {}",
            if held { "ok" } else { "FAILED" }
        );
    }
    for (what, text, line) in checks {
        let held = text.contains(line);
        ok &= held;
        println!(
            "system-scan: row install-session: {what}: {}",
            if held { "ok" } else { "FAILED" }
        );
    }
    if !ok {
        println!(
            "system-scan: row install-session: logs under {}",
            run.root.join("log").display()
        );
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The fixture's netstats lines, `device` the answer to the device summary; the per-uid summary and its own uid's history are empty for every caller.
fn netstats_lines(app: &str, device: &str) -> bool {
    [
        format!("netstats device {device}"),
        "netstats summary buckets=false".into(),
        "netstats own buckets=false".into(),
    ]
    .iter()
    .all(|l| app.contains(&format!("{PLATFORM_MODULE}: {l}")))
}

/// The fixture's TimeManager answers for a user 0 holder of MANAGE_TIME_AND_ZONE_DETECTION on a device whose clock and zone the host owns, as fragments of each answer's toString: AOSP's ConfigurationInternal
/// (timedetector, timezonedetector) without automatic detection and with the user not allowed to set either (10 not supported, 20 not allowed), the configurations at their settings' defaults.
fn time_detection_answered(app: &str) -> bool {
    let line = |method: &str, fragments: &[&str]| {
        let start = format!("{PLATFORM_MODULE}: {method} ");
        app.lines()
            .any(|l| l.contains(&start) && fragments.iter().all(|f| l.contains(f)))
    };
    line(
        "getTimeCapabilitiesAndConfig",
        &[
            "TimeCapabilities{mUserHandle=UserHandle{0}, mConfigureAutoDetectionEnabledCapability=10, mSetManualTimeCapability=20}",
            "autoDetectionEnabled=true",
        ],
    ) && line(
        "getTimeZoneCapabilitiesAndConfig",
        &[
            "TimeZoneDetectorStatus{mDetectorStatus=NOT_SUPPORTED, mTelephonyTimeZoneAlgorithmStatus=TelephonyTimeZoneAlgorithmStatus{mAlgorithmStatus=NOT_SUPPORTED}, ",
            "LocationTimeZoneAlgorithmStatus{mAlgorithmStatus=NOT_SUPPORTED, mPrimaryProviderStatus=NOT_PRESENT, mPrimaryProviderReportedStatus=null, mSecondaryProviderStatus=NOT_PRESENT, mSecondaryProviderReportedStatus=null}",
            "mUserHandle=UserHandle{0}, mConfigureAutoDetectionEnabledCapability=10, mUseLocationEnabled=true, mConfigureGeoDetectionEnabledCapability=10, mSetManualTimeZoneCapability=20, mConfigureNotificationsEnabledCapability=10}",
            "autoDetectionEnabled=true",
            "geoDetectionEnabled=false",
            "notificationsEnabled=true",
        ],
    )
}

/// Row `privapp` (system-packages SP5-3): android's signature|privileged CHANGE_COMPONENT_ENABLED_STATE for the fixture in /product/priv-app, by the product privapp allowlist under
/// ro.control_privapp_permissions=enforce (expected values from AOSP restorePermissionState :2767-2772 and checkPrivilegedPermissionAllowlist :3262-3317): allowed -> GRANTED for the platform-signed
/// build (signer rule) and the debug-key build (privileged branch only); denied -> DENIED for both (the allowlist gates both); no row -> the services fail to start, naming package and permission.
fn privapp_arm(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    let rt = fixture_runtime(root, args)?;
    let platform = rt
        .out
        .join("partitions/product/app")
        .join(PLATFORM_MODULE)
        .join(format!("{PLATFORM_MODULE}.apk"));
    ensure!(
        platform.is_file(),
        "missing input {} (xtask native builds goal {PLATFORM_MODULE})",
        platform.display()
    );
    // the same sources signed by the harness's debug key: not android's signer
    let other = rt.apk.build(
        &root.join("java/platform-fixture"),
        &work.join("privapp").join("apk-debug-key"),
        &[],
        None,
        None,
    )?;
    let allow = std::fs::read_to_string(root.join(PRIVAPP_FILE))?;
    ensure!(
        allow.contains("<permission name="),
        "{PRIVAPP_FILE}: no <permission> row"
    );
    let deny = allow.replace("<permission name=", "<deny-permission name=");
    let verdict = |left: &PrivappLeft, v: &str| {
        !left.exited
            && left
                .app
                .contains(&format!("{PLATFORM_MODULE}: self {PRIVILEGED} {v}"))
    };
    let mut checks: Vec<(String, bool)> = Vec::new();
    for (signer, apk) in [("platform", platform.as_path()), ("debug-key", &other)] {
        let left = privapp_run(
            root,
            args,
            work,
            &format!("allow-{signer}"),
            apk,
            Some(&allow),
        )?;
        checks.push((
            format!("row privapp: allowlisted, {signer}-signed priv-app holds {PRIVILEGED}"),
            verdict(&left, "GRANTED"),
        ));
        // RollbackManagerServiceImpl for a MANAGE_ROLLBACKS holder on a device with no rollbacks: empty lists, a test-only call refused, a commit reported unavailable (status 2)
        checks.push((
            format!("row privapp: {signer}-signed priv-app reads no rollbacks and a commit is reported unavailable"),
            !left.exited
                && [
                    "rollback available=0 committed=0",
                    "rollback reload SecurityException",
                    "rollback status 2 Rollback unavailable",
                ]
                .iter()
                .all(|l| left.app.contains(&format!("{PLATFORM_MODULE}: {l}"))),
        ));
        // NetworkStatsAccess: GET_USAGE_STATS at its default with PACKAGE_USAGE_STATS granted reads the device summary of a device with no traffic
        checks.push((
            format!("row privapp: {signer}-signed priv-app reads an empty netstats device summary"),
            !left.exited && netstats_lines(&left.app, "rx=0 tx=0 uid=-1"),
        ));
        checks.push((
            format!("row privapp: {signer}-signed priv-app reads the time and time zone capabilities: no detection, not settable"),
            !left.exited && time_detection_answered(&left.app),
        ));
        let left = privapp_run(
            root,
            args,
            work,
            &format!("deny-{signer}"),
            apk,
            Some(&deny),
        )?;
        checks.push((
            format!(
                "row privapp: deny-permission, {signer}-signed priv-app does not hold {PRIVILEGED}"
            ),
            verdict(&left, "DENIED"),
        ));
        checks.push((
            format!("row privapp: deny-permission, {signer}-signed priv-app is refused the rollback lists"),
            !left.exited
                && left
                    .app
                    .contains(&format!("{PLATFORM_MODULE}: rollback SecurityException")),
        ));
        checks.push((
            format!("row privapp: deny-permission, {signer}-signed priv-app is refused the netstats device summary, not its own uid's"),
            !left.exited && netstats_lines(&left.app, "SecurityException"),
        ));
        checks.push((
            format!("row privapp: deny-permission, {signer}-signed priv-app is refused the time and time zone capabilities"),
            !left.exited
                && ["getTimeCapabilitiesAndConfig", "getTimeZoneCapabilitiesAndConfig"]
                    .iter()
                    .all(|m| {
                        left.app
                            .contains(&format!("{PLATFORM_MODULE}: {m} SecurityException"))
                    }),
        ));
    }
    let left = privapp_run(root, args, work, "none-platform", &platform, None)?;
    let named = left
        .logs
        .lines()
        .any(|l| l.contains(VIOLATION) && l.contains(FIXTURE_PACKAGE) && l.contains(PRIVILEGED));
    checks.push((
        "row privapp: no allowlist row -> the services fail to start, naming package and permission".into(),
        named && !left.app.contains(PLATFORM_DONE),
    ));
    let checks: Vec<(&str, bool)> = checks.iter().map(|(n, ok)| (n.as_str(), *ok)).collect();
    Ok(judge_rows(
        "privapp",
        &checks,
        &work.join("privapp"),
        || None,
    ))
}

/// Row `setup-wizard`: fixture, its package and its lines.
const WIZARD_FIXTURE: &str = "xtask-harness/testdata/setup-wizard";
const WIZARD_MODULE: &str = "AtlSetupWizard";
const WIZARD_PACKAGE: &str = "com.example.atlsetupwizard";
const WIZARD_STARTED: &str = "AtlSetupWizard: wizard started";
const WIZARD_PROVISIONED: &str = "AtlSetupWizard: provisioned: device=1 setup=1";

/// Row `setup-wizard` (the first-boot adaptation, atld `--skip-setup-wizard`): two fresh roots with the same two HOME candidates, the fixture wizard (system_ext/priv-app, priority 5) and
/// AOSP's Provision (priority 1). Default: the wizard is skipped, Provision is HOME-started and the launched fixture reads both settings 1. Off: AOSP's priority order starts the wizard.
fn setup_wizard_arm(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    let dir = work.join("setup-wizard");
    let apk = fixture_runtime(root, args)?.apk.build(
        &root.join(WIZARD_FIXTURE),
        &dir.join("apk"),
        &[],
        None,
        None,
    )?;
    let at = format!(
        "{}/priv-app/{WIZARD_MODULE}/{WIZARD_MODULE}.apk",
        atl_android_paths::SYSTEM_EXT
    );
    // (arm, the switch, the app launched, the line of its log that ends the run)
    let run =
        |arm: &str, skip: bool, launch: Option<&str>, done: &str| -> Result<(String, String)> {
            // Provision's window renders: unlike the other rows' fixtures it needs the GL driver, or it aborts before it writes its settings
            let mut rt = fixture_runtime(root, args)?
                .with_gralloc(root)?
                .with_gl_driver(root)?
                .with_fixture_file(apk.clone(), &at);
            if !skip {
                rt = rt.without_skip_setup_wizard();
            }
            let mut run = launch_free(&dir, arm, vec![]);
            run.launch = launch.map(str::to_owned);
            let mut atld = rt.start_atld(&run)?;
            let log = run.log(WIZARD_PACKAGE);
            let done_line = |t: &str| t.contains(done);
            let outcome = until_child(
                &Wait::log(
                    "system-scan-setup-wizard-done",
                    format!("no {done:?} line within {LIMIT:?}"),
                    LIMIT,
                    &log,
                    &done_line,
                )
                .every(LOOP_POLL),
                &mut atld,
            );
            if !matches!(outcome, Err(Miss::Exited { .. })) {
                let _ = atld.kill();
                atld.wait()?;
            }
            let read = atl_diag::logfiles::read;
            Ok((read(&log), read(&run.log("services"))))
        };
    let (app, services) = run("skip", true, Some(WIZARD_PACKAGE), WIZARD_PROVISIONED)?;
    let (off_app, off_services) = run("off", false, None, WIZARD_STARTED)?;
    let skipped = format!("home: setup wizard {WIZARD_PACKAGE} skipped");
    let wizard_home = format!("home start {WIZARD_PACKAGE}");
    let provision_home = "home start com.android.provision";
    let checks = [
        (
            "row setup-wizard: default: both of Provision's settings read 1",
            app.contains(WIZARD_PROVISIONED),
        ),
        (
            "row setup-wizard: default: the wizard is skipped and Provision is HOME-started",
            services.contains(&skipped) && services.contains(provision_home),
        ),
        (
            "row setup-wizard: default: the wizard never starts",
            !app.contains(WIZARD_STARTED),
        ),
        (
            "row setup-wizard: off: the higher-priority wizard is HOME-started, not Provision",
            off_services.contains(&wizard_home)
                && off_app.contains(WIZARD_STARTED)
                && !off_services.contains(provision_home),
        ),
    ];
    Ok(judge_rows("setup-wizard", &checks, &dir, || None))
}

/// A fresh data root `dir/<name>/data` (emptied first) holding `files` (host file, path below `partitions/`) as plain copies: the per-user partition sources atld scans.
fn partition_data(dir: &Path, name: &str, files: &[(&Path, &str)]) -> Result<PathBuf> {
    let data = dir.join(name).join("data");
    if data.exists() {
        xtask::out::remove_tree(&data)?;
    }
    for (host, rel) in files {
        let at = data.join("partitions").join(rel);
        std::fs::create_dir_all(at.parent().context("a file below partitions")?)?;
        std::fs::copy(host, &at)
            .with_context(|| format!("copying {} to {}", host.display(), at.display()))?;
    }
    Ok(data)
}

/// Row `user-partition` (plan u1a, D-G3 a): row `privapp`'s fixture and allowlist as a per-user partition source, plain copies in a fresh data root's `partitions/product`, no `--file`.
/// atld places them in the runtime root's /product, and the privapp checks hold for them: scanned beside the platform packages; FLAG_SYSTEM and a sourceDir in /product; the allowlisted
/// privileged permission GRANTED (the grant needs the privileged flag, and the product sourceDir is the partition; the fixture cannot read privateFlags, a hidden API); no allowlist
/// violation; a sandbox write to the sourceDir fails EROFS. Controls: a file under `partitions/vendor/` stops atld at start, the log naming it; the same path given by a `--file` row
/// and by the source stops atld at start (`two files at`). The deny run (the allowlist row as `<deny-permission>`) leaves the permission DENIED: placement grants nothing the allowlist does not.
fn user_partition_arm(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    let rt = fixture_runtime(root, args)?;
    let platform = rt
        .out
        .join("partitions/product/app")
        .join(PLATFORM_MODULE)
        .join(format!("{PLATFORM_MODULE}.apk"));
    ensure!(
        platform.is_file(),
        "missing input {} (xtask native builds goal {PLATFORM_MODULE})",
        platform.display()
    );
    let scanned = format!(
        "scan: {} system packages, 0 skipped",
        rt.platform_packages() + 1
    );
    let allow = root.join(PRIVAPP_FILE);
    let apk_rel = format!("product/priv-app/{PLATFORM_MODULE}/{PLATFORM_MODULE}.apk");
    let allow_rel = "product/etc/permissions/privapp-permissions-atl-fixture.xml";
    let at = format!(
        "{}/priv-app/{PLATFORM_MODULE}/{PLATFORM_MODULE}.apk",
        atl_android_paths::PRODUCT
    );
    let dir = work.join("user-partition");
    let source = [
        (platform.as_path(), apk_rel.as_str()),
        (allow.as_path(), allow_rel),
    ];
    let data = partition_data(&dir, "source", &source)?;
    let left = privapp_start(rt.with_data_root(&data), &dir.join("source"))?;
    let mut checks: Vec<(String, bool)> = vec![
        (
            "row user-partition: the services scanned the fixture beside the platform packages"
                .into(),
            left.logs.contains(&scanned),
        ),
        (
            "row user-partition: FLAG_SYSTEM, sourceDir in /product".into(),
            left.app
                .contains(&format!("{PLATFORM_MODULE}: system true source {at}")),
        ),
        (
            format!(
                "row user-partition: allowlisted, platform-signed partition package holds {PRIVILEGED}"
            ),
            left.app
                .contains(&format!("{PLATFORM_MODULE}: self {PRIVILEGED} GRANTED")),
        ),
        (
            "row user-partition: no allowlist violation".into(),
            !left
                .logs
                .lines()
                .any(|l| l.contains(VIOLATION) && l.contains(FIXTURE_PACKAGE)),
        ),
        (
            "row user-partition: a sandbox write to the sourceDir fails EROFS".into(),
            left.app
                .contains(&format!("{PLATFORM_MODULE}: write EROFS")),
        ),
        (
            "row user-partition: the fixture runs to its done line".into(),
            !left.exited && left.app.contains(PLATFORM_DONE),
        ),
    ];
    // negative arm: privapp's deny run on the partition (the allowlist row as <deny-permission>): the same package does not hold the privileged permission
    let deny_allow = dir.join("deny-allowlist.xml");
    let deny_text =
        std::fs::read_to_string(&allow)?.replace("<permission name=", "<deny-permission name=");
    std::fs::write(&deny_allow, deny_text)?;
    let deny = partition_data(
        &dir,
        "deny",
        &[
            (platform.as_path(), apk_rel.as_str()),
            (deny_allow.as_path(), allow_rel),
        ],
    )?;
    let denied = privapp_start(
        fixture_runtime(root, args)?.with_data_root(&deny),
        &dir.join("deny"),
    )?;
    checks.push((
        format!(
            "row user-partition: a deny-permission row, the same package does not hold {PRIVILEGED}"
        ),
        !denied.exited
            && denied
                .app
                .contains(&format!("{PLATFORM_MODULE}: self {PRIVILEGED} DENIED")),
    ));
    // control 1: a file under partitions/vendor/ (no partition source) stops atld at start, and the log names the file
    let vendor_rel = "vendor/etc/permissions/atl-vendor-probe.xml";
    let vendor = partition_data(&dir, "vendor", &[(allow.as_path(), vendor_rel)])?;
    let vendor_file = vendor.join("partitions").join(vendor_rel);
    let refused = privapp_start(
        fixture_runtime(root, args)?.with_data_root(&vendor),
        &dir.join("vendor"),
    )?;
    checks.push((
        "row user-partition: a file under partitions/vendor/ stops atld at start, naming it".into(),
        refused.exited && refused.logs.contains(&vendor_file.display().to_string()),
    ));
    // control 2: the same path given by a --file row and by the source stops atld at start
    let dup = partition_data(&dir, "dup", &source)?;
    let rt = fixture_runtime(root, args)?
        .with_fixture_file(platform.clone(), &at)
        .with_data_root(&dup);
    let twice = privapp_start(rt, &dir.join("dup"))?;
    checks.push((
        "row user-partition: a path given by --file and by the source stops atld at start (two files at)".into(),
        twice.exited && twice.logs.contains("two files at ") && twice.logs.contains(&apk_rel),
    ));
    let checks: Vec<(&str, bool)> = checks.iter().map(|(n, ok)| (n.as_str(), *ok)).collect();
    Ok(judge_rows("user-partition", &checks, &dir, || None))
}

/// Row `import` (plan U1b, D-G3 a, D-G5, D-G6): the user-supplied Google apps import (atl-system-import) of the privapp fixture as a GApps-shaped layout (`system/product/...`, installer noise: META-INF, top-level build.prop and toybox),
/// as a directory and as a zip. Checks: the shipped Google set skips the platform-signed APK (non-core), listing it with its SHA-256, and an APK with no readable signer, listing it with the reason; a core-named APK under another key refuses, writing nothing; the platform set imports one APK, `trusted yes`;
/// the next start passes row `user-partition`'s privapp checks; remove deletes `partitions/` and the next start scans one package fewer; a testkey copy renamed `com.google.android.gms`,
/// installed as a session by atld, makes the import refuse `microG installed`; an atld holding the root refuses it naming its pid; an entry under `system/app/` refuses, naming it;
/// the billing stub is not placed beside an import and is placed without one (control). The expected digest is openssl's over the role's certificate, not the code under test's.
fn import_arm(root: &Path, args: &Args, work: &Path) -> Result<ExitCode> {
    const MICROG: &str = "com.google.android.gms";
    let rt = fixture_runtime(root, args)?;
    let platform = rt
        .out
        .join("partitions/product/app")
        .join(PLATFORM_MODULE)
        .join(format!("{PLATFORM_MODULE}.apk"));
    ensure!(
        platform.is_file(),
        "missing input {} (xtask native builds goal {PLATFORM_MODULE})",
        platform.display()
    );
    let dir = work.join("import");
    std::fs::create_dir_all(&dir)?;
    let apk_rel = format!("product/priv-app/{PLATFORM_MODULE}/{PLATFORM_MODULE}.apk");
    let allow_rel = "product/etc/permissions/privapp-permissions-atl-fixture.xml";
    // the flashable zip's installer files: skipped by the import, never read
    let [cert, update_binary, build_prop, toybox] =
        ["CERT.RSA", "update-binary", "build.prop", "toybox"].map(|n| dir.join(n));
    for f in [&cert, &update_binary, &build_prop, &toybox] {
        std::fs::write(f, b"installer noise: never read")?;
    }
    // the GApps layout: (path in the package, host file)
    let layout = [
        (format!("system/{apk_rel}"), platform.clone()),
        (format!("system/{allow_rel}"), root.join(PRIVAPP_FILE)),
        ("META-INF/CERT.RSA".to_owned(), cert),
        (
            "META-INF/com/google/android/update-binary".to_owned(),
            update_binary,
        ),
        ("build.prop".to_owned(), build_prop),
        ("toybox".to_owned(), toybox),
    ];
    let tree = dir.join("tree");
    write_tree(&tree, &layout)?;
    let zip = dir.join("gapps.zip");
    write_zip(&zip, &layout)?;
    let platform_sha = signing::role_digest(&keys::dev_dir(&Layout::of(root)?), "platform")?;
    let platform_fp = fingerprint_of(&platform_sha)?;
    let at = format!(
        "{}/priv-app/{PLATFORM_MODULE}/{PLATFORM_MODULE}.apk",
        atl_android_paths::PRODUCT
    );
    let scanned = format!(
        "scan: {} system packages, 0 skipped",
        rt.platform_packages() + 1
    );
    let base_scan = format!(
        "scan: {} system packages, 0 skipped",
        rt.platform_packages()
    );
    let mut checks: Vec<(String, bool)> = Vec::new();
    let board = atl_property_service::board_abis();

    // a non-core app is not the Google set's: skipped and listed, its dir not placed
    let skipped_data = fresh_data_dir(&dir, "skipped")?;
    let skipped = atl_system_import::import(&tree, &skipped_data, GOOGLE_SIGNERS, &board)?;
    checks.push((
        format!("row import: the Google set skips the non-core platform-signed APK, listing it with its SHA-256 {platform_sha}"),
        skipped.placed.is_empty()
            && matches!(skipped.skipped.as_slice(), [s] if s.path == apk_rel
                && matches!(&s.why, Unverified::NotGoogle { sha256 } if *sha256 == platform_sha)),
    ));
    // an APK no signer can be read from (no signing block) is not verified either: skipped with its reason, the platform APK still skipped
    let unsigned_rel = "product/app/Unsigned/Unsigned.apk";
    let unsigned_src = dir.join("unsigned.apk");
    std::fs::write(&unsigned_src, b"no signing block: not a signed APK")?;
    let mut with_unsigned = layout.to_vec();
    with_unsigned.push((format!("system/{unsigned_rel}"), unsigned_src));
    let tree_unsigned = dir.join("tree-unsigned");
    write_tree(&tree_unsigned, &with_unsigned)?;
    let unsigned_data = fresh_data_dir(&dir, "unsigned")?;
    let unsigned =
        atl_system_import::import(&tree_unsigned, &unsigned_data, GOOGLE_SIGNERS, &board);
    checks.push((
        "row import: an APK no signer can be read from is skipped and listed with its reason, the Google set's refusal not applied to a non-core APK".into(),
        matches!(&unsigned, Ok(i) if i.placed.is_empty() && i.skipped.len() == 2
            && i.skipped.iter().any(|s| s.path == unsigned_rel && matches!(&s.why, Unverified::NoSigner { .. }))
            && i.skipped.iter().any(|s| s.path == apk_rel && matches!(s.why, Unverified::NotGoogle { .. }))),
    ));
    checks.push((
        "row import: the skipped unsigned APK's dir is not placed".into(),
        !unsigned_data
            .join("partitions/product/app/Unsigned")
            .exists(),
    ));
    checks.push((
        "row import: the skipped APK's dir is not placed".into(),
        !skipped_data
            .join("partitions")
            .join(format!("product/priv-app/{PLATFORM_MODULE}"))
            .exists(),
    ));

    let good = fresh_data_dir(&dir, "good")?;
    let signed = atl_system_import::import(&zip, &good, &[platform_fp], &board);
    checks.push((
        "row import: the platform set imports the zip: one APK placed, its signer line trusted yes, none skipped".into(),
        matches!(&signed, Ok(i) if i.skipped.is_empty()
            && matches!(i.placed.as_slice(), [s] if s.path == apk_rel && s.sha256 == platform_sha)),
    ));
    let started = privapp_start(
        fixture_runtime(root, args)?.with_data_root(&good),
        &dir.join("good-start"),
    )?;
    checks.push((
        format!(
            "row import: the next start scans the import beside the platform packages ({scanned})"
        ),
        started.logs.contains(&scanned),
    ));
    checks.push((
        "row import: FLAG_SYSTEM, sourceDir in /product".into(),
        started
            .app
            .contains(&format!("{PLATFORM_MODULE}: system true source {at}")),
    ));
    checks.push((
        format!("row import: the allowlisted, platform-signed import holds {PRIVILEGED}"),
        started
            .app
            .contains(&format!("{PLATFORM_MODULE}: self {PRIVILEGED} GRANTED")),
    ));
    checks.push((
        "row import: the fixture runs to its done line".into(),
        !started.exited && started.app.contains(PLATFORM_DONE),
    ));

    let removed = atl_system_import::remove(&good)?;
    checks.push((
        "row import: remove deletes partitions/".into(),
        removed && !good.join("partitions").exists(),
    ));
    let after = identity_run(
        &fixture_runtime(root, args)?.with_data_root(&good),
        &dir,
        "import-removed",
        vec![],
        || true,
    )?;
    let after_logs = format!("{}{}", after.services, after.atld);
    checks.push((
        "row import: the start after remove scans no import".into(),
        after_logs.contains(&base_scan) && !after_logs.contains(&scanned),
    ));

    let mg_src = dir.join("microg-src");
    if mg_src.exists() {
        std::fs::remove_dir_all(&mg_src)?;
    }
    copy_tree(&root.join(FIXTURE), &mg_src)?;
    let manifest = mg_src.join("AndroidManifest.xml");
    let text = std::fs::read_to_string(&manifest)?;
    let from = format!("package=\"{PACKAGE}\"");
    ensure!(text.contains(&from), "{}: no {from}", manifest.display());
    std::fs::write(
        &manifest,
        text.replace(&from, &format!("package=\"{MICROG}\"")),
    )?;
    let mg_apk = rt
        .apk
        .build(&mg_src, &dir.join("microg-build"), &[], None, None)?;
    // a core app under the test key is not Google-signed: refused, naming it, writing nothing
    let core_tree = dir.join("core-tree");
    write_tree(
        &core_tree,
        &[(
            format!("system/product/priv-app/{MICROG}/{MICROG}.apk"),
            mg_apk.clone(),
        )],
    )?;
    let core_data = fresh_data_dir(&dir, "core")?;
    let core_msg = failure(&atl_system_import::import(
        &core_tree,
        &core_data,
        GOOGLE_SIGNERS,
        &board,
    ));
    checks.push((
        format!("row import: the Google set refuses the core app {MICROG} signed by another key, naming it and its SHA-256, writing nothing"),
        core_msg.contains("not Google-signed (signer sha256 ")
            && core_msg.contains(&format!("product/priv-app/{MICROG}/{MICROG}.apk"))
            && !core_data.join("partitions").exists(),
    ));
    let mg_apk_copy = dir.join("testkey.apk");
    std::fs::copy(&mg_apk, &mg_apk_copy)?;
    let mg_data = fresh_data_dir(&dir, "microg")?;
    let mg = identity_run(
        &fixture_runtime(root, args)?.with_data_root(&mg_data),
        &dir,
        "import-microg",
        vec![Package::base(mg_apk)],
        || true,
    )?;
    checks.push((
        format!("row import: a testkey copy named {MICROG} is installed by atld"),
        uid_of(&mg.atld, MICROG).is_some(),
    ));
    let mg_refused = atl_system_import::import(&zip, &mg_data, &[platform_fp], &board);
    let msg = failure(&mg_refused);
    checks.push((
        "row import: microG installed refuses the import, naming the package, writing nothing"
            .into(),
        msg.contains("microG installed")
            && msg.contains(MICROG)
            && !mg_data.join("partitions").exists(),
    ));

    let locked_data = fresh_data_dir(&dir, "locked")?;
    let locked = identity_run(
        &fixture_runtime(root, args)?.with_data_root(&locked_data),
        &dir,
        "import-locked",
        vec![],
        || {
            let holder = std::fs::read_to_string(locked_data.join(".lock")).unwrap_or_default();
            let holder = holder.trim();
            let msg = failure(&atl_system_import::import(
                &zip,
                &locked_data,
                &[platform_fp],
                &board,
            ));
            !holder.is_empty()
                && msg.contains(&format!("in use by atld pid {holder}"))
                && !locked_data.join("partitions").exists()
        },
    )?;
    checks.push((
        "row import: an atld holding the root refuses the import, naming its pid".into(),
        locked.during == Some(true),
    ));

    let bad_tree = dir.join("bad-tree");
    write_tree(
        &bad_tree,
        &[("system/app/Bad/Bad.apk".to_owned(), platform.clone())],
    )?;
    let bad_data = fresh_data_dir(&dir, "bad")?;
    let msg = failure(&atl_system_import::import(
        &bad_tree,
        &bad_data,
        &[platform_fp],
        &board,
    ));
    checks.push((
        "row import: an entry under system/ outside product, system_ext and addon.d refuses, naming it, writing nothing".into(),
        msg.contains("system/app/Bad/Bad.apk") && !bad_data.join("partitions").exists(),
    ));

    let with_import = fresh_data_dir(&dir, "vending")?;
    atl_system_import::import(&zip, &with_import, &[platform_fp], &board)?;
    let with = fixture_runtime(root, args)?
        .with_data_root(&with_import)
        .with_billing_unavailable()?;
    checks.push((
        "row import: with an import present the billing stub is not placed".into(),
        !with.places_vending(),
    ));
    let without = fixture_runtime(root, args)?
        .with_data_root(&fresh_data_dir(&dir, "no-import")?)
        .with_billing_unavailable()?;
    checks.push((
        "row import: without an import the billing stub is placed (control)".into(),
        without.places_vending(),
    ));

    // native code for no ABI of the device: a testkey copy with a library under a made-up ABI, its signer the trusted set
    let native_apk = dir.join("native.apk");
    std::fs::copy(&mg_apk_copy, &native_apk)?;
    let mut z = zip::ZipWriter::new_append(
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(&native_apk)?,
    )?;
    z.start_file(
        format!("lib/{UNRUN_ABI}/libstandin.so"),
        zip::write::SimpleFileOptions::default(),
    )?;
    z.write_all(b"stand-in library")?;
    z.finish()?;
    rt.apk.signer.sign(&native_apk)?;
    let cert = std::fs::read(&native_apk)?;
    let native_fp = fingerprint_of(&atl::manifest::sha256_hex(
        atl_system_import::apk_sig::signing_certificate(&cert)?,
    ))?;
    let native_tree = dir.join("native-tree");
    write_tree(
        &native_tree,
        &[(
            "system/product/app/Native/Native.apk".to_owned(),
            native_apk,
        )],
    )?;
    let native_data = fresh_data_dir(&dir, "native")?;
    let mut device = board.clone();
    if args.break_import_abi {
        device.push(UNRUN_ABI);
    }
    let msg = failure(&atl_system_import::import(
        &native_tree,
        &native_data,
        &[native_fp],
        &device,
    ));
    checks.push((
        "row import: a package whose native code is for no ABI of the device refuses, naming both, writing nothing".into(),
        msg.contains(&format!("its native code is built for {UNRUN_ABI} only")) && !native_data.join("partitions").exists(),
    ));

    let checks: Vec<(&str, bool)> = checks.iter().map(|(n, ok)| (n.as_str(), *ok)).collect();
    Ok(judge_rows("import", &checks, &dir, || None))
}

/// `dir/<name>/data`, emptied: a fresh data root for one import row.
fn fresh_data_dir(dir: &Path, name: &str) -> Result<PathBuf> {
    let data = dir.join(name).join("data");
    if data.exists() {
        xtask::out::remove_tree(&data)?;
    }
    std::fs::create_dir_all(&data)?;
    Ok(data)
}

/// The GApps-shaped layout as a directory: each (path in the package, host file) copied to `tree`, emptied first.
fn write_tree(tree: &Path, layout: &[(String, PathBuf)]) -> Result<()> {
    if tree.exists() {
        std::fs::remove_dir_all(tree)?;
    }
    for (name, host) in layout {
        let at = tree.join(name);
        std::fs::create_dir_all(at.parent().context("a layout file has a parent dir")?)?;
        std::fs::copy(host, &at)
            .with_context(|| format!("copying {} to {}", host.display(), at.display()))?;
    }
    Ok(())
}

/// The same layout as a zip (deflated), entries named as in the package.
fn write_zip(zip_path: &Path, layout: &[(String, PathBuf)]) -> Result<()> {
    let mut z = zip::ZipWriter::new(std::fs::File::create(zip_path)?);
    for (name, host) in layout {
        z.start_file(name.as_str(), zip::write::SimpleFileOptions::default())?;
        z.write_all(&std::fs::read(host)?)?;
    }
    z.finish()?;
    Ok(())
}

/// A lowercase hex SHA-256 (openssl's `-r` digest) as bytes.
fn fingerprint_of(hex: &str) -> Result<Fingerprint> {
    ensure!(hex.len() == 64, "{hex}: not a SHA-256 digest");
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)?;
    }
    Ok(out)
}

/// The refusal text of an import; empty when it was accepted.
fn failure(result: &Result<Imported>) -> String {
    result
        .as_ref()
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default()
}

/// The system arm: the fixture in /product (FLAG_SYSTEM, nonprivileged), no launch. One start at boot with no Activity; its host pid killed, then a new start, logged as a persistent
/// restart; a daemon stop after that starts nothing.
fn persistent_system(root: &Path, args: &Args, work: &Path, apk: &Path) -> Result<ExitCode> {
    let at = format!("{}/app/{MODULE}/{MODULE}.apk", atl_android_paths::PRODUCT);
    let rt = fixture_runtime(root, args)?.with_fixture_file(apk.to_path_buf(), &at);
    let run = launch_free(work, "persistent-system", vec![]);
    let mut atld = rt.start_atld(&run)?;
    let (app, atld_log, services) = (run.log(PACKAGE), run.atld_log(), run.log("services"));
    let read = atl_diag::logfiles::read;
    let mut steps = Steps::default();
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
    steps.set(
        "system-scan-services-first-line",
        Step::of(until_child(&first_line, &mut atld)),
    );
    steps.gated("accepts", "system-scan-services-first-line", || {
        Step::from_bool(run.control_accepts())
    });
    println!(
        "system-scan: control probe: accepts={}, services ready={}",
        steps.ok("accepts"),
        read(&services).contains("services: ready")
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
    steps.set(
        "system-scan-autostart",
        Step::of(until_child(&autostart, &mut atld)),
    );
    let first = started_pids(&std::fs::read_to_string(&atld_log).unwrap_or_default());
    steps.gated("count", "system-scan-autostart", || {
        Step::from_bool(first.len() == 1 && read(&app).matches(APP_CREATE).count() == 1)
    });
    steps.set(
        "no-window",
        Step::from_bool(!read(&app).contains(MAIN_CREATE)),
    );
    steps.gated("kill", "count", || match first.first() {
        Some(&pid) => Step::from_bool(kill_pid(pid).is_ok()),
        None => Step::Failed,
    });
    let two_starts = |t: &str| started_pids(t).len() > 1;
    let restart = Wait::log(
        "system-scan-restart",
        format!("no second start within {LIMIT:?}"),
        LIMIT,
        &atld_log,
        &two_starts,
    )
    .every(LOOP_POLL);
    steps.gated("system-scan-restart", "kill", || {
        Step::of(until_child(&restart, &mut atld))
    });
    steps.gated("restart-line", "system-scan-restart", || {
        Step::from_bool(read(&services).contains(&format!("{RESTART} {PACKAGE}")))
    });
    // the daemon's stop: atld's `stop`, then the log after its stop line must hold no start
    let _ = run.stop(&mut atld)?;
    let log = std::fs::read_to_string(&atld_log).unwrap_or_default();
    steps.gated("after-stop", "system-scan-autostart", || {
        Step::from_bool(
            log.split_once("control: stop")
                .is_some_and(|(_, after)| started_pids(after).is_empty()),
        )
    });
    judge_arm("persistent-system", SYSTEM_CHECKS, &steps, &run, &services)
}

/// The system arm's checks: each text with its chain of step names (a wait's name, or a plain step). A check holds when every step of its chain holds.
const SYSTEM_CHECKS: &[(&str, &[&str])] = &[
    (
        "the control socket accepts at the services' first line",
        &["system-scan-services-first-line", "accepts"],
    ),
    (
        "autostart: one start at boot, its onCreate once",
        &["system-scan-autostart", "count"],
    ),
    ("no window or Task: no Activity was created", &["no-window"]),
    (
        "the exact host pid of that start was killed",
        &["system-scan-autostart", "count", "kill"],
    ),
    (
        "restart: a new process, logged as a persistent restart",
        &[
            "system-scan-autostart",
            "count",
            "kill",
            "system-scan-restart",
            "restart-line",
        ],
    ),
    (
        "daemon stop: no start after the stop",
        &["system-scan-autostart", "after-stop"],
    ),
];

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
    let read = atl_diag::logfiles::read;
    let mut steps = Steps::default();
    let boot_pass = |t: &str| t.contains(BOOT_PASS);
    let pass = Wait::log(
        "system-scan-boot-pass",
        format!("no {BOOT_PASS:?} line within {LIMIT:?}"),
        LIMIT,
        &services,
        &boot_pass,
    )
    .every(LOOP_POLL);
    steps.set(
        "system-scan-boot-pass",
        Step::of(until_child(&pass, &mut atld)),
    );
    steps.gated("no-autostart", "system-scan-boot-pass", || {
        Step::from_bool(!read(&services).contains(&format!("{AUTOSTART} {PACKAGE}")))
    });
    steps.gated("control-start", "system-scan-boot-pass", || {
        Step::from_bool(run.control(&format!("start {PACKAGE}/.Main")).is_ok())
    });
    let has_create = |t: &str| t.contains(APP_CREATE);
    let launched = Wait::log(
        "system-scan-launch",
        format!("no {APP_CREATE:?} line within {LIMIT:?}"),
        LIMIT,
        &app,
        &has_create,
    )
    .every(LOOP_POLL);
    steps.gated("system-scan-launch", "control-start", || {
        Step::of(until_child(&launched, &mut atld))
    });
    match started_pids(&std::fs::read_to_string(&atld_log).unwrap_or_default())
        .last()
        .copied()
    {
        Some(pid) => {
            let want_end = move |t: &str| ended(t, pid);
            let finish = Wait::log(
                "system-scan-end",
                format!("host pid {pid} did not end within {LIMIT:?}"),
                LIMIT,
                &atld_log,
                &want_end,
            )
            .every(LOOP_POLL);
            steps.set("system-scan-end", Step::of(until_child(&finish, &mut atld)));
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
            steps.set("system-scan-died", Step::of(until_child(&died, &mut atld)));
            let starts =
                started_pids(&std::fs::read_to_string(&atld_log).unwrap_or_default()).len();
            steps.set(
                "quiet",
                Step::from_bool(
                    starts == 1 && !read(&services).contains(&format!("{RESTART} {PACKAGE}")),
                ),
            );
        }
        None => {
            steps.set("system-scan-end", Step::Skipped);
            steps.set("system-scan-died", Step::Skipped);
            steps.set("quiet", Step::Skipped);
        }
    }
    let _ = run.stop(&mut atld)?;
    judge_arm("persistent-data", DATA_CHECKS, &steps, &run, &services)
}

/// The data arm's checks (chains as [`SYSTEM_CHECKS`]).
const DATA_CHECKS: &[(&str, &[&str])] = &[
    (
        "no autostart: the boot pass starts no /data package",
        &["system-scan-boot-pass", "no-autostart"],
    ),
    (
        "a launch starts the /data app",
        &[
            "system-scan-boot-pass",
            "control-start",
            "system-scan-launch",
        ],
    ),
    (
        "the ended /data app is not restarted",
        &[
            "system-scan-boot-pass",
            "control-start",
            "system-scan-launch",
            "system-scan-end",
            "system-scan-died",
            "quiet",
        ],
    ),
];

/// Prints the arm's verdict: pass, or the failing checks with the tails of atld's, the app's and the services' logs. A failing run is judged by the starvation rule first
/// (faults = the chains' causes); a run whose atld or watched child exited is never excused.
fn judge_arm(
    arm: &str,
    table: &[(&str, &[&str])],
    steps: &Steps,
    run: &Run,
    services: &Path,
) -> Result<ExitCode> {
    let row = format!("system-scan {arm}");
    let (checks, faults) = chain_checks(table, steps);
    let whys = judge_checks(&row, &checks);
    if whys.is_empty() {
        println!("system-scan: {arm} pass ({} checks)", checks.len());
        return Ok(ExitCode::SUCCESS);
    }
    let read = atl_diag::logfiles::read;
    let atld_text = read(&run.atld_log());
    let exited = faults
        .iter()
        .any(|miss| matches!(miss, Miss::Exited { .. }));
    let judged = if exited {
        None
    } else {
        crate::starvation::judge_row(&row, &faults, &read(services), &atld_text)
    };
    if let Some(code) = judged {
        return Ok(code);
    }
    println!("---- atld log\n{}", tail(&atld_text, TAIL));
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

#[cfg(test)]
mod tests {
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use atl_host_load::Span;

    use super::{
        DATA_CHECKS, Fence, Left, SYSTEM_CHECKS, Step, Steps, chain_checks, read_checks,
        store_lost_checks, worst,
    };
    use crate::starvation::samples::{S, load};
    use crate::starvation::{Budget, Run, red};
    use crate::wait::Miss;

    /// A late wait over [0.5 s, 1.5 s] of a 1 s bound, needing 100 ms quiet.
    fn late(name: &str) -> Miss {
        Miss::Late {
            name: name.to_owned(),
            why: format!("{name} late"),
            budget: Some(Budget {
                wait: name.to_owned(),
                bound: Duration::from_secs(1),
                need: Some(Duration::from_millis(100)),
                span: Span {
                    from_ns: S / 2,
                    to_ns: S * 3 / 2,
                },
            }),
        }
    }

    /// A system arm's steps with everything but its autostart holding (the kill, count and restart steps unrecorded: Skipped).
    fn system_steps(autostart: Step) -> Steps {
        let mut steps = Steps::default();
        steps.set("system-scan-services-first-line", Step::Ok);
        steps.set("accepts", Step::Ok);
        steps.set("system-scan-autostart", autostart);
        steps.set("no-window", Step::Ok);
        steps.set("after-stop", Step::Ok);
        steps
    }

    /// One store-lost run: its app log, its services log, its done fence (None: on time).
    fn left(run: &str, app: &str, services: &str, late_done: Option<Miss>) -> Left {
        Left {
            app: app.to_owned(),
            atld: String::new(),
            services: services.to_owned(),
            fence: Fence {
                run: run.to_owned(),
                done: late_done.map_or(Ok(Instant::now()), Err),
            },
        }
    }

    /// Run 1 of store-lost on time with every line it needs.
    fn store_lost_run1() -> Left {
        left(
            "store-lost-run1",
            "AtlSystemScan: version 2\nAtlSystemScan: updated true\nAtlSystemScan: done",
            "",
            None,
        )
    }

    const DONE_WAIT: &str = "system-scan-updated-done";

    #[test]
    fn a_late_run_with_its_version_line_missing_is_one_fault() {
        let done = late(DONE_WAIT);
        let r1 = store_lost_run1();
        // run 2 stopped at its bound before the app wrote anything; its code dir is gone (state as wanted)
        let r2 = left("store-lost-run2", "", "", Some(done.clone()));
        let (checks, faults) = read_checks(&store_lost_checks(&r1, &r2, true));
        assert_eq!(
            checks.iter().map(|c| c.1).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(faults, vec![done.clone()]);
        let faults: Vec<&Miss> = faults.iter().collect();
        assert!(
            red(
                &Run::cpu("system-scan store-lost", Some(&load(490, 5, 500))),
                &faults,
                ""
            )
            .is_some(),
            "the late run 2 on a starved host is undecided"
        );
    }

    #[test]
    fn a_wrong_version_before_a_late_done_is_judged() {
        let done = late(DONE_WAIT);
        let r1 = store_lost_run1();
        // run 2 wrote its version line (v2: the update kept, AOSP-wrong after the store is lost), then its done line came late
        let r2 = left(
            "store-lost-run2",
            "AtlSystemScan: version 2",
            "",
            Some(done.clone()),
        );
        let (_, faults) = read_checks(&store_lost_checks(&r1, &r2, true));
        assert!(
            faults.iter().any(|m| matches!(m, Miss::Wrong(_))),
            "{faults:?}"
        );
        let faults: Vec<&Miss> = faults.iter().collect();
        assert_eq!(
            red(
                &Run::cpu("system-scan store-lost", Some(&load(490, 5, 500))),
                &faults,
                ""
            ),
            None,
            "a present wrong value is an event: the red stands on a starved host"
        );
    }

    #[test]
    fn two_late_runs_are_two_faults() {
        // one wait, two runs: the same name and budget, two instances
        let done = late(DONE_WAIT);
        let r1 = left("store-lost-run1", "", "", Some(done.clone()));
        let r2 = left("store-lost-run2", "", "", Some(done.clone()));
        let (_, faults) = read_checks(&store_lost_checks(&r1, &r2, true));
        assert_eq!(faults, vec![done.clone(), done]);
    }

    #[test]
    fn an_undecided_arm_is_not_dropped() {
        let undecided = ExitCode::from(crate::verdict::UNDECIDED_EXIT);
        assert_eq!(worst(&[ExitCode::SUCCESS, undecided]), undecided);
        assert_eq!(worst(&[undecided, ExitCode::FAILURE]), ExitCode::FAILURE);
        assert_eq!(
            worst(&[ExitCode::SUCCESS, ExitCode::SUCCESS]),
            ExitCode::SUCCESS
        );
    }

    #[test]
    fn a_late_autostart_alone_is_one_fault() {
        let wait = late("system-scan-autostart");
        let (_, faults) = chain_checks(SYSTEM_CHECKS, &system_steps(Step::Missed(wait.clone())));
        assert_eq!(faults, vec![wait.clone()]);
        assert!(
            red(
                &Run::cpu("system-scan persistent-system", Some(&load(490, 5, 500))),
                &[&wait],
                ""
            )
            .is_some(),
            "the late autostart on a starved host is undecided"
        );
        assert_eq!(
            red(
                &Run::cpu("system-scan persistent-system", Some(&load(0, 5, 500))),
                &[&wait],
                ""
            ),
            None,
            "the same late autostart on a quiet host stays red"
        );
        // a failed kill behind an ok autostart: one Wrong, shared by the kill and the restart checks
        let mut steps = system_steps(Step::Ok);
        steps.set("count", Step::Ok);
        steps.set("kill", Step::Failed);
        let (_, faults) = chain_checks(SYSTEM_CHECKS, &steps);
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert!(matches!(faults[0], Miss::Wrong(_)));
        // a failed no-window beside it: two faults
        steps.set("no-window", Step::Failed);
        let (_, faults) = chain_checks(SYSTEM_CHECKS, &steps);
        assert_eq!(faults.len(), 2, "{faults:?}");
    }

    #[test]
    fn a_data_app_end_after_a_late_launch_is_one_fault() {
        let launch = late("system-scan-launch");
        let mut steps = Steps::default();
        steps.set("system-scan-boot-pass", Step::Ok);
        steps.set("no-autostart", Step::Ok);
        steps.set("control-start", Step::Ok);
        steps.set("system-scan-launch", Step::Missed(launch.clone()));
        let (_, faults) = chain_checks(DATA_CHECKS, &steps);
        assert_eq!(faults, vec![launch]);
    }
}
