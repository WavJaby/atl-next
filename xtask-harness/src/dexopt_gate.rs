// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test dexopt`: the dexopt helper atl-artd as atld runs it (`atld::dexopt::run`: the broker's dexopt profile and its seccomp filter), over a fixture package (a generated class, [`METHODS`] methods; no signature needed).
//! needed(verify) -> merge of the app's own profile -> dexopt verify -> not needed; needed(speed-profile) -> rewrite from the `.dm` -> dexopt speed-profile (no reference profile before the commit) -> commit -> not needed.
//! Each odex's compiler filter is the asked one, and the profile-compiled one holds more code than the `verify` one (dex2oat silently drops to `verify` on an unusable profile).
//! A truncated `cur` and `ref` profile, which profman rejects, are noted and passed over by `atld::dexopt::compile`, at install and when idle.
//! Then the install half, under atld ([`install`]): the fixture app (testdata/dexopt) says which files of its `oat/` ART mapped -- with an embedded profile `speed-profile`, without one `verify`, `base.odex` mapped in both; dex2oat
//! refusing its command line (`dalvik.vm.dex2oat-flags`) and a time limit too short (`--dexopt-limit-ms`) each leave the app installed and running without an `oat/`.
//! Then the profile half ([`profile_saved`], A5): the app saves `primary.prof` in its `cur` dir while it runs; profman's dump names a method the fixture ran; the app sees only its own profile dirs and may not write `ref` or another app's `cur`.
//! Breaks: `context` (atld `--break-dexopt-context`: a class loader context no app has, so ART does not take the odex); `syscall` (the launching thread installs a filter that kills `fchmod`, which every process of the sandbox inherits: stacked on the dexopt filter, standing for a call missing from it) and `no-dex2oat` (the staged ART root without `bin/dex2oat64`); `profile-option` (atld `--break-profile-option`: no `-Xjitsaveprofilinginfo`) and `profile-readonly` (atld `--break-profile-readonly`: `cur` read-only); the idle stages' own breaks (atld `--break-idle-dexopt`: `no-job`, `no-stale`, `no-cancel`, `no-use-cancel`); each must be red.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl_broker::Broker;
use atl_services_types::dexopt::{
    Command as Call, Location, Plan, PlanApk, Profile, Reply, Source, Target,
};
use atld::dexopt::{self, Paths};

use crate::atld_run::{self, Package, Runtime};
use crate::binder;
use crate::host_art::HostArt;
use crate::verdict;
use crate::wait::{LOOP_POLL, Wait, until_child};
use crate::zygote::dex_jar;

const CMD: &str = "dexopt";
const PACKAGE: &str = "atl.dexopt";
/// The fixture's class, as a profile names it.
const CLASS: &str = "Latl/dexopt/Fixture;";
/// The fixture's methods, all in the profile: profman writes a merge only for 100 new methods or more (art/profman/profile_assistant.cc `kMinNewMethodsForCompilation`).
const METHODS: usize = 200;
/// How long one call may run: a wedged helper fails the gate, it does not hang it.
const LIMIT: Duration = Duration::from_secs(300);
const TARGET_SDK: i32 = 35;
const FIXTURE: &str = "xtask-harness/testdata/dexopt";
const APP: &str = "com.example.atldexopt";
/// The fixture app's cold start, as `xtask test app`'s limit.
const APP_LIMIT: Duration = Duration::from_secs(180);
/// A5: the app's own `primary.prof`, written at the app's SIGUSR1 (ProfileSaver::ForceProcessProfiles); the wait is for that write only.
const PROFILE_LIMIT: Duration = Duration::from_secs(60);

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`).
    #[arg(long)]
    host: String,
    /// Java pipeline build directory (default: this checkout's build dir).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Native build directory (default: this checkout's build dir).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Deliberate break that must turn the gate red: `syscall`, `no-dex2oat`, `context`.
    #[arg(long, value_parser = ["no-job", "no-stale", "no-cancel", "no-use-cancel", "syscall", "no-dex2oat", "context", "profile-option", "profile-readonly"])]
    r#break: Option<String>,
    /// Print each reply.
    #[arg(long)]
    verbose: bool,
}

struct Run<'a> {
    broker: &'a Broker,
    paths: Paths,
    isa: String,
    kill_fchmod: bool,
    verbose: bool,
}

impl Run<'_> {
    fn call(&self, command: &Call) -> Result<Reply> {
        let run = || {
            dexopt::run(
                self.broker,
                &self.paths,
                command,
                LIMIT,
                &AtomicBool::new(false),
            )
        };
        let reply = if self.kill_fchmod {
            // a thread of its own: the filter stays on it and on what it starts
            std::thread::scope(|s| {
                s.spawn(|| {
                    kill_fchmod()?;
                    run()
                })
                .join()
            })
            .map_err(|_| anyhow::anyhow!("the launching thread panicked"))?
        } else {
            run()
        }?;
        if self.verbose {
            println!("{CMD}: {reply:?}");
        }
        Ok(reply)
    }

    fn target(&self, filter: &str) -> Target {
        Target {
            dex: dexopt::shown(PACKAGE, "base.apk"),
            isa: self.isa.clone(),
            filter: filter.to_owned(),
            context: "PCL[]".to_owned(),
        }
    }

    /// `getDexoptNeeded` answers `want`; when not needed, from the artifacts beside the dex.
    fn needed(&self, filter: &str, want: bool) -> Result<()> {
        match self.call(&Call::Needed(self.target(filter)))? {
            Reply::Needed {
                needed, location, ..
            } if needed == want && (want || location == Location::NextToDex) => Ok(()),
            r => bail!("needed({filter}): {r:?}, want needed={want}"),
        }
    }

    /// Compiles with `filter` and returns the odex's code bytes, once its compiler filter is the asked one.
    fn compile(&self, filter: &str, profile: Option<Profile>, dm: bool) -> Result<u64> {
        let reply = self.call(&Call::Dexopt {
            target: self.target(filter),
            package: PACKAGE.to_owned(),
            profile,
            dm,
            input_vdex: false,
            reason: "install".to_owned(),
            target_sdk: TARGET_SDK,
            background: false,
            debuggable: false,
            app_image: filter == "speed-profile",
        })?;
        ensure!(
            matches!(
                reply,
                Reply::Dexopt {
                    cancelled: false,
                    ..
                }
            ),
            "dexopt({filter}): {reply:?}"
        );
        let odex = self.paths.oat_dir.join(&self.isa).join("base.odex");
        let data = std::fs::read(&odex).with_context(|| format!("reading {}", odex.display()))?;
        let (got, code) =
            xtask::isa_gate::oat_summary(&data).with_context(|| format!("{}", odex.display()))?;
        ensure!(
            got.as_deref() == Some(filter),
            "dexopt({filter}): the odex's compiler filter is {got:?}"
        );
        Ok(code)
    }

    /// A call past its limit is killed, and no `*.tmp` stays.
    fn killed_at_the_limit(&self) -> Result<()> {
        let command = Call::Dexopt {
            target: self.target("speed"),
            package: PACKAGE.to_owned(),
            profile: None,
            dm: false,
            input_vdex: false,
            reason: "install".to_owned(),
            target_sdk: TARGET_SDK,
            background: false,
            debuggable: false,
            app_image: false,
        };
        let why = dexopt::run(
            self.broker,
            &self.paths,
            &command,
            Duration::from_millis(1),
            &AtomicBool::new(false),
        )
        .err()
        .map(|e| format!("{e:#}"));
        ensure!(
            why.as_deref().is_some_and(|w| w.contains("time limit")),
            "a 1 ms limit: {why:?}"
        );
        for dir in [
            self.paths.oat_dir.join(&self.isa),
            self.paths.ref_dir.clone(),
        ] {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                ensure!(
                    path.extension().is_none_or(|e| e != "tmp"),
                    "{} is left after the kill",
                    path.display()
                );
            }
        }
        Ok(())
    }

    /// A boot classpath other than the one the files were compiled against: ART wants them made again (what a new framework image is to the idle compile).
    fn stale(&mut self) -> Result<()> {
        self.needed("speed-profile", false)?;
        let jar = self.paths.boot.pop().context("no boot jar")?;
        let answer = self.needed("speed-profile", true);
        self.paths.boot.push(jar);
        answer.context("another boot classpath")?;
        println!("{CMD}: another boot classpath: the compiled files are stale");
        Ok(())
    }

    /// A `cur` and a `ref` profile cut short, which profman rejects: each is noted and passed over, at install and when idle, and the package still compiles.
    fn rejected_profiles(&self) -> Result<()> {
        let reference = self.paths.ref_dir.join("primary.prof");
        let whole = std::fs::read(&reference)?;
        let cut = &whole[..whole.len() / 2];
        std::fs::write(&reference, cut)?;
        std::fs::write(self.paths.cur_dir.join("primary.prof"), cut)?;
        let plan = Plan {
            isa: self.isa.clone(),
            target_sdk: TARGET_SDK,
            debuggable: false,
            verify_only: false,
            apks: vec![PlanApk {
                name: "base.apk".to_owned(),
                context: "PCL[]".to_owned(),
            }],
            libraries: Vec::new(),
        };
        let idle = dexopt::Job {
            reason: "bg-dexopt",
            idle: true,
            dry: false,
            stale: true,
        };
        for (job, noted) in [
            (&dexopt::INSTALL, &["the reference profile is not used"][..]),
            (
                &idle,
                &[
                    "the reference profile is not used",
                    "the app's profile is not merged",
                ],
            ),
        ] {
            let notes = RefCell::new(String::new());
            dexopt::compile(
                self.broker,
                &self.paths,
                &plan,
                job,
                LIMIT,
                &AtomicBool::new(false),
                &|note| {
                    notes.borrow_mut().push_str(note);
                    notes.borrow_mut().push('\n');
                },
            )
            .with_context(|| format!("truncated profiles, the {} compile", job.reason))?;
            let notes = notes.into_inner();
            for want in noted {
                ensure!(
                    notes.contains(want),
                    "truncated profiles, the {} compile: no {want:?} note: {notes}",
                    job.reason
                );
            }
        }
        println!("{CMD}: truncated cur and ref profiles: noted, the package compiles");
        Ok(())
    }

    fn scenario(&self) -> Result<()> {
        self.needed("verify", true)?;
        let merged = self.call(&Call::Merge {
            package: PACKAGE.to_owned(),
            dex: dexopt::shown(PACKAGE, "base.apk"),
            base: None,
        })?;
        ensure!(
            matches!(merged, Reply::Merge { tmp: Some(_) }),
            "merge of the app's profile: {merged:?}"
        );
        let verify = self.compile("verify", None, false)?;
        self.needed("verify", false)?;
        self.needed("speed-profile", true)?;
        let id = match self.call(&Call::Rewrite {
            package: PACKAGE.to_owned(),
            dex: dexopt::shown(PACKAGE, "base.apk"),
            source: Source::Dm,
        })? {
            Reply::Rewrite(id) => id,
            r => bail!("rewrite of the .dm's profile: {r:?}"),
        };
        let speed = self.compile("speed-profile", Some(Profile::Tmp(id.clone())), true)?;
        let reference = self.paths.ref_dir.join("primary.prof");
        ensure!(!reference.exists(), "a reference profile before the commit");
        let committed = self.call(&Call::Commit {
            package: PACKAGE.to_owned(),
            dex: dexopt::shown(PACKAGE, "base.apk"),
            id,
        })?;
        ensure!(committed == Reply::Commit, "commit: {committed:?}");
        ensure!(reference.is_file(), "no reference profile after the commit");
        self.needed("speed-profile", false)?;
        let usable = self.call(&Call::Usable {
            package: PACKAGE.to_owned(),
            dex: dexopt::shown(PACKAGE, "base.apk"),
        })?;
        ensure!(usable == Reply::Usable(true), "usable: {usable:?}");
        self.killed_at_the_limit()?;
        ensure!(
            speed > verify,
            "speed-profile odex holds {speed} bytes of code, the verify one {verify}"
        );
        println!("{CMD}: odex code verify {verify} bytes, speed-profile {speed} bytes");
        Ok(())
    }
}

/// Makes this thread and what it starts die (SIGSYS) on `fchmod`; every other call passes.
fn kill_fchmod() -> Result<()> {
    let arch = std::env::consts::ARCH
        .try_into()
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let filter = seccompiler::SeccompFilter::new(
        BTreeMap::from([(rustix_fchmod(), vec![])]),
        seccompiler::SeccompAction::Allow,
        seccompiler::SeccompAction::KillProcess,
        arch,
    )
    .context("the break's filter")?;
    let program: seccompiler::BpfProgram = filter.try_into().context("the break's program")?;
    seccompiler::apply_filter(&program).context("installing the break's filter")
}

/// fchmod's number on the host this harness is built for (x86_64, else the generic table).
fn rustix_fchmod() -> i64 {
    if cfg!(target_arch = "x86_64") { 91 } else { 52 }
}

/// Writes the fixture's source below `dir`: [`METHODS`] methods with a loop each, so that compiling them by profile yields code a `verify` odex does not hold.
fn source(dir: &Path) -> Result<()> {
    let methods: String = (0..METHODS)
        .map(|i| {
            format!("public static int m{i}(int[] v) {{ int t = {i}; for (int x : v) {{ t = t * 31 + x; }} return t; }}\n")
        })
        .collect();
    std::fs::create_dir_all(dir)?;
    std::fs::write(
        dir.join("Fixture.java"),
        format!("package atl.dexopt;\npublic class Fixture {{\n{methods}}}\n"),
    )?;
    Ok(())
}

/// The APK (the fixture's dex), its `.dm` (a profile naming the fixture's class and methods) and the same profile as the app's own current one.
fn package(host: &HostArt, dex: &Path, work: &Path) -> Result<(PathBuf, PathBuf)> {
    let (code, cur) = (work.join("app"), work.join("cur"));
    std::fs::create_dir_all(&code)?;
    std::fs::create_dir_all(&cur)?;
    let apk = dex_jar(dex, &code.join("base.apk"))?;
    let text = work.join("profile.txt");
    let methods: String = (0..METHODS)
        .map(|i| format!("HSP{CLASS}->m{i}([I)I\n"))
        .collect();
    std::fs::write(&text, format!("{methods}{CLASS}\n"))?;
    let profile = cur.join("primary.prof");
    let out = Command::new(host.art.join("bin/profman"))
        .env("LD_LIBRARY_PATH", &host.lib_path)
        .env("ANDROID_ROOT", &host.art)
        .env("ANDROID_LOG_TAGS", "*:e")
        .arg(format!("--create-profile-from={}", text.display()))
        .arg(format!("--apk={}", apk.display()))
        .arg("--dex-location=base.apk")
        .arg(format!("--reference-profile-file={}", profile.display()))
        .output()
        .context("running profman")?;
    ensure!(
        out.status.success(),
        "profman: {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let mut dm = zip::ZipWriter::new(std::fs::File::create(code.join("base.dm"))?);
    dm.start_file("primary.prof", zip::write::SimpleFileOptions::default())?;
    std::io::Write::write_all(&mut dm, &std::fs::read(&profile)?)?;
    dm.finish()?;
    Ok((code, cur))
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let out = xtask::build_state::gate_out(root, args.out.as_deref(), &args.host, CMD)?;
    let property_service = crate::gate_build::property_service(root, &out)?;
    let mut host = HostArt::new(
        root,
        &args.host,
        args.java_out.as_deref(),
        &out,
        "dexopt-art",
        &property_service,
        args.verbose,
    )?;
    // the product's ART root holds the boot image dex2oat compiles against
    host.use_boot_image(root, &out, &args.host)?;
    let helper = xtask::packages::bin(root, &out, "atl-artd", "atl-artd")?;
    let work = out.join(CMD);
    let java = out.join(format!("{CMD}-java"));
    source(&java)?;
    let fixture = host.compile(&java, &work)?;
    let (code_dir, cur_dir) = package(&host, &fixture.dex, &work)?;
    if args.r#break.as_deref() == Some("no-dex2oat") {
        std::fs::remove_file(host.art.join("bin/dex2oat64"))?;
    }
    let arches = crate::arches::load(root)?;
    let isa = crate::arches::host(&arches, &args.host)?
        .arch_name
        .to_owned();
    let log = work.join("artd.log");
    let (broker, _binderd) = binder::start_binderd(root, &out, &work.join("binderd.log"))?;
    let mut run = Run {
        broker: &broker,
        paths: Paths {
            helper,
            art_root: host.art.clone(),
            lib: (
                "LD_LIBRARY_PATH".into(),
                host.lib_path.clone().into_os_string(),
            ),
            log_tags: "*:i".into(),
            boot: host.boot.clone(),
            property_area: PathBuf::from(&fixture.area.1),
            package: PACKAGE.to_owned(),
            code: ["base.apk", "base.dm"]
                .into_iter()
                .map(|n| (n.to_owned(), code_dir.join(n)))
                .collect(),
            oat_dir: code_dir.join("oat"),
            libraries: Vec::new(),
            ref_dir: work.join("ref"),
            cur_dir,
            log: log.clone(),
        },
        isa,
        kill_fchmod: args.r#break.as_deref() == Some("syscall"),
        verbose: args.verbose,
    };
    let helper_half = if args.r#break.as_deref() == Some("context") {
        Ok(())
    } else {
        run.scenario()
            .and_then(|()| run.stale())
            .and_then(|()| run.rejected_profiles())
    };
    let fails: Vec<String> = helper_half
        .and_then(|()| {
            drop(_binderd);
            install(root, args, &out)
        })
        .err()
        .map(|e| format!("{e:#}"))
        .into_iter()
        .collect();
    println!("{}", verdict::gate(CMD, &fails));
    Ok(if fails.is_empty() {
        ExitCode::SUCCESS
    } else {
        println!("{CMD}: log {}", log.display());
        ExitCode::FAILURE
    })
}

/// One install of `apk` on a fresh root and the app's own report: its `AtlDexopt:` line and atld's line about the compile.
fn installed(
    rt: &Runtime,
    work: &Path,
    name: &str,
    apk: &Path,
    saved: Option<Duration>,
) -> Result<(String, String)> {
    let run = atld_run::Run {
        root: work.join(name).join("root"),
        scratch: work.join(name).join("scratch"),
        launch: Some(APP.to_owned()),
        packages: vec![Package::base(apk.to_owned())],
        shell: None,
        log_tags: "*:i".into(),
    };
    let mut atld = rt.start_atld(&run)?;
    let log = run.log(APP);
    let said = |t: &str| t.contains("AtlDexopt: oat=");
    let done = Wait::log(
        "dexopt-app",
        format!("{name}: no AtlDexopt line within {APP_LIMIT:?}"),
        APP_LIMIT,
        &log,
        &said,
    )
    .every(LOOP_POLL);
    let outcome = until_child(&done, &mut atld);
    // A5: the app must stay alive until its saver has written its profile, so the wait runs before the kill
    let saved = match (&outcome, saved) {
        (Ok(_), Some(limit)) => Some(wait_saved(&profile_path(&run.root), limit)),
        _ => None,
    };
    let _ = atld.kill();
    atld.wait()?;
    let atld_log = atl_diag::logfiles::read(&run.atld_log());
    if let Err(miss) = outcome {
        bail!("{name}: {miss:?}; atld log {}", run.atld_log().display());
    }
    if let Some(Err(miss)) = saved {
        bail!("{name}: {miss:#}; atld log {}", run.atld_log().display());
    }
    let line = |text: &str, part: &str| {
        text.lines()
            .find(|l| l.contains(part))
            .map(str::to_owned)
            .with_context(|| format!("{name}: no {part:?} line"))
    };
    Ok((
        line(&atl_diag::logfiles::read(&log), "AtlDexopt: oat=")?,
        line(&atld_log, &format!("{APP} ")).and_then(|_| line(&atld_log, "compiled"))?,
    ))
}

/// The fixture's `primary.prof` under the run root `root` (the app's `cur` dir, atl_data_root::profile_cur_dir).
fn profile_path(root: &Path) -> PathBuf {
    // atld's data root of a run is `<root>.data` ([`Runtime`]: a fresh data root beside the run's root)
    let data = root.with_extension("data");
    atl_data_root::profile_cur_dir(&atl_data_root::cache_root(&data), APP).join("primary.prof")
}

/// The saver's file is there and not empty.
fn wait_saved(path: &Path, limit: Duration) -> Result<()> {
    let until = std::time::Instant::now() + limit;
    while std::time::Instant::now() < until {
        if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    bail!("no {} within {limit:?}", path.display())
}

/// A5: the app saves its own profile while it runs. Its report names the profile dirs it sees and may write; the saved file names a method the fixture ran.
fn profile_saved(rt: &Runtime, work: &Path, name: &str, apk: &Path) -> Result<()> {
    installed(rt, work, name, apk, Some(PROFILE_LIMIT))?;
    let log = work
        .join(name)
        .join("root")
        .join("log")
        .join(format!("{APP}.log"));
    let report = atl_diag::logfiles::read(&log);
    let line = report
        .lines()
        .find(|l| l.contains("AtlDexopt: profile "))
        .with_context(|| format!("{name}: no profile line"))?;
    // other=denied: the other package's dir is not in this app's view, so the open fails with ENOENT (not a permission denial), and other_visible=false
    for want in [
        "own=true",
        "other_visible=false",
        "ref=denied",
        "other=denied (/data/misc/profiles/cur/0/com.example.other/primary.prof: open failed: ENOENT",
    ] {
        ensure!(line.contains(want), "{name}: want {want:?}: {line}");
    }
    let path = profile_path(&work.join(name).join("root"));
    let dump = Command::new(rt.art.art.join("bin/profman"))
        .env("LD_LIBRARY_PATH", &rt.art.lib_path)
        .env("ANDROID_ROOT", &rt.art.art)
        .env("ANDROID_LOG_TAGS", "*:e")
        // by name: `--dump-only` prints method indices
        .arg("--dump-classes-and-methods")
        .arg(format!("--apk={}", apk.display()))
        .arg("--dex-location=base.apk")
        .arg(format!("--profile-file={}", path.display()))
        .output()
        .context("running profman")?;
    ensure!(dump.status.success(), "{name}: profman: {}", dump.status);
    let text = String::from_utf8_lossy(&dump.stdout);
    ensure!(
        text.contains("Main;->hot"),
        "{name}: the profile names no method the app ran: {}",
        text.chars().take(400).collect::<String>()
    );
    println!(
        "{CMD}: {name}: primary.prof names the fixture's methods; ref and other apps' dirs denied"
    );
    Ok(())
}

/// The install half.
fn install(root: &Path, args: &Args, out: &Path) -> Result<()> {
    let runtime = || {
        Runtime::new(
            root,
            CMD,
            &args.host,
            args.out.as_deref(),
            args.java_out.as_deref(),
            CMD,
            args.verbose,
        )
    };
    let rt = runtime()?;
    // not below the helper half's work dir, which each run wipes: atld's roots hold dirs only atld's own clearing removes
    let work = out.join(format!("{CMD}-install"));
    let fixture = root.join(FIXTURE);
    // the APK dirs are not the runs' ( names those by scenario)
    let plain = rt
        .apk
        .build(&fixture, &work.join("apk-plain"), &[], None, None)?;
    // the same classes.dex, so the profile made from the plain APK names the profiled one's code
    let assets = work.join("assets");
    std::fs::create_dir_all(assets.join("art-profile"))?;
    let text = work.join("app-profile.txt");
    let class = "Lcom/example/atldexopt/Main;";
    std::fs::write(
        &text,
        format!("HSP{class}->onCreate(Landroid/os/Bundle;)V\n{class}\n"),
    )?;
    let out_profile = assets.join("art-profile/baseline.prof");
    let made = Command::new(rt.art.art.join("bin/profman"))
        .env("LD_LIBRARY_PATH", &rt.art.lib_path)
        .env("ANDROID_ROOT", &rt.art.art)
        .env("ANDROID_LOG_TAGS", "*:e")
        .arg(format!("--create-profile-from={}", text.display()))
        .arg(format!("--apk={}", plain.display()))
        .arg("--dex-location=base.apk")
        .arg(format!(
            "--reference-profile-file={}",
            out_profile.display()
        ))
        .output()
        .context("running profman")?;
    ensure!(
        made.status.success(),
        "profman: {}: {}",
        made.status,
        String::from_utf8_lossy(&made.stderr)
    );
    let profiled = rt.apk.build(
        &fixture,
        &work.join("apk-profiled"),
        &[],
        None,
        Some(&assets),
    )?;

    let compiled = |name: &str, rt: &Runtime, apk: &Path, filter: &str| -> Result<()> {
        let (app, atld) = installed(rt, &work, name, apk, None)?;
        ensure!(
            atld.contains(&format!("base.apk {filter}")),
            "{name}: want {filter}: {atld}"
        );
        ensure!(
            app.contains("oat=true") && app.contains("base.odex"),
            "{name}: base.odex is not mapped: {app}"
        );
        println!("{CMD}: {name}: {filter}, mapped");
        Ok(())
    };
    let uncompiled = |name: &str, rt: &Runtime, why: &str| -> Result<()> {
        let (app, atld) = installed(rt, &work, name, &profiled, None)?;
        ensure!(
            atld.contains("not compiled ahead") && atld.contains(why),
            "{name}: want a compile that failed with {why:?}: {atld}"
        );
        ensure!(app.contains("oat=false"), "{name}: an oat/ is left: {app}");
        println!("{CMD}: {name}: installed and run without oat/");
        Ok(())
    };
    if args.r#break.as_deref() == Some("context") {
        let rt = rt.with_atld_args(&["--break-dexopt-context"]);
        return compiled("context", &rt, &profiled, "speed-profile");
    }
    // the idle compile's breaks run its stages alone, expected red
    if let Some(broken @ ("no-job" | "no-stale" | "no-cancel" | "no-use-cancel")) =
        args.r#break.as_deref()
    {
        return idle_compile(runtime()?, &work, &fixture, Some(broken));
    }
    // A5: the breaks run the profile half alone, expected red
    let saver_rt = runtime()?;
    let profile_break = match args.r#break.as_deref() {
        Some("profile-option") => Some("--break-profile-option"),
        Some("profile-readonly") => Some("--break-profile-readonly"),
        _ => None,
    };
    if let Some(flag) = profile_break {
        return profile_saved(
            &saver_rt.with_atld_args(&[flag]),
            &work,
            "profile-break",
            &plain,
        );
    }
    profile_saved(&saver_rt, &work, "profile", &plain)?;
    compiled("profiled", &rt, &profiled, "speed-profile")?;
    compiled("plain", &rt, &plain, "verify")?;
    let failing = runtime()?.with_build_prop_line(
        &work.join("flags"),
        "dalvik.vm.dex2oat-flags=--atl-no-such-flag",
    )?;
    uncompiled("dex2oat-fails", &failing, "dex2oat")?;
    // shorter than one helper process's start
    let limited = runtime()?.with_atld_args(&["--dexopt-limit-ms", "20"]);
    uncompiled("time-limit", &limited, "time limit")?;
    idle_compile(runtime()?, &work, &fixture, None)
}

/// The filler methods of the idle stages' APK: what profman needs a profile to name (100 new ones or more) and more.
const FILLER: usize = 400;

/// The APK of the idle stages (the fixture with a class of [`FILLER`] methods it never calls) and a profile naming them, as the app's own use would leave one.
fn filler(rt: &Runtime, work: &Path, fixture: &Path) -> Result<(PathBuf, PathBuf)> {
    let copy = work.join("idle-fixture");
    let java = copy.join("java/com/example/atldexopt");
    std::fs::create_dir_all(&java)?;
    for file in [
        "AndroidManifest.xml",
        "java/com/example/atldexopt/Main.java",
    ] {
        std::fs::copy(fixture.join(file), copy.join(file))?;
    }
    let methods: String = (0..FILLER)
        .map(|i| {
            format!("static int m{i}(int[] v) {{ int t = {i}; for (int x : v) {{ t = t * 31 + x; }} return t; }}\n")
        })
        .collect();
    std::fs::write(
        java.join("Filler.java"),
        format!("package com.example.atldexopt;\nclass Filler {{\n{methods}}}\n"),
    )?;
    let apk = rt
        .apk
        .build(&copy, &work.join("apk-idle"), &[], None, None)?;
    let class = "Lcom/example/atldexopt/Filler;";
    let text = work.join("filler-profile.txt");
    let lines: String = (0..FILLER)
        .map(|i| format!("HSP{class}->m{i}([I)I\n"))
        .collect();
    std::fs::write(&text, format!("{lines}{class}\n"))?;
    let profile = work.join("filler.prof");
    let made = Command::new(rt.art.art.join("bin/profman"))
        .env("LD_LIBRARY_PATH", &rt.art.lib_path)
        .env("ANDROID_ROOT", &rt.art.art)
        .env("ANDROID_LOG_TAGS", "*:e")
        .arg(format!("--create-profile-from={}", text.display()))
        .arg(format!("--apk={}", apk.display()))
        .arg("--dex-location=base.apk")
        .arg(format!("--reference-profile-file={}", profile.display()))
        .output()
        .context("running profman")?;
    ensure!(made.status.success(), "profman: {}", made.status);
    Ok((apk, profile))
}

/// The host pid of a `dex2oat64` below process `ancestor`.
fn dex2oat_below(ancestor: u32) -> Option<u32> {
    let parent = |pid: u32| -> Option<(String, u32)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (head, tail) = stat.rsplit_once(") ")?;
        let comm = head.split_once('(')?.1.to_owned();
        Some((comm, tail.split(' ').nth(1)?.parse().ok()?))
    };
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .find(|&pid| {
            let Some((comm, mut up)) = parent(pid) else {
                return false;
            };
            if !comm.starts_with("dex2oat") {
                return false;
            }
            while up > 1 && up != ancestor {
                up = parent(up).map_or(0, |(_, next)| next);
            }
            up == ancestor
        })
}

/// A running dex2oat below atld, stopped where it is so that it cannot end by itself.
struct HeldDex2oat(u32, rustix::process::Pid);

impl HeldDex2oat {
    /// Waits for one and stops it, checking its nice value.
    fn stop_next(atld: u32) -> Result<Self> {
        let dex2oat = awaited("dex2oat", IDLE_LIMIT, || dex2oat_below(atld))?;
        let pid = rustix::process::Pid::from_raw(i32::try_from(dex2oat)?).context("pid 0")?;
        rustix::process::kill_process(pid, rustix::process::Signal::STOP)?;
        let stat = std::fs::read_to_string(format!("/proc/{dex2oat}/stat"))?;
        let nice = stat
            .rsplit_once(") ")
            .and_then(|(_, t)| t.split(' ').nth(16))
            .context("no nice")?;
        ensure!(nice == "10", "idle: dex2oat runs at nice {nice}");
        Ok(Self(dex2oat, pid))
    }

    /// Its end, at most [`FRONT_LIMIT`] from now; milliseconds. Left running again where it does not end.
    fn gone(&self) -> Result<u128> {
        let start = Instant::now();
        let gone = awaited("end of dex2oat", FRONT_LIMIT, || {
            (!Path::new(&format!("/proc/{}", self.0)).exists()).then(|| start.elapsed())
        });
        if gone.is_err() {
            let _ = rustix::process::kill_process(self.1, rustix::process::Signal::CONT);
        }
        Ok(gone?.as_millis())
    }
}

/// Two builds of one boot jar with different classes: an APK is a jar ART reads.
fn boot_jars(rt: &Runtime, work: &Path) -> Result<(PathBuf, PathBuf)> {
    let build = |name: &str| -> Result<PathBuf> {
        let source = work.join(name);
        let java = source.join("java/atl/gate");
        std::fs::create_dir_all(&java)?;
        std::fs::write(
            source.join("AndroidManifest.xml"),
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"atl.gate.boot\"><uses-sdk android:minSdkVersion=\"21\" /><application android:hasCode=\"true\" /></manifest>\n",
        )?;
        std::fs::write(
            java.join("Boot.java"),
            format!(
                "package atl.gate;\npublic class Boot {{ public static void {name}() {{}} }}\n"
            )
            .replace('-', "_"),
        )?;
        rt.apk
            .build(&source, &work.join(format!("apk-{name}")), &[], None, None)
    };
    Ok((build("boot-one")?, build("boot-two")?))
}

/// Waits until `get` answers, at most `limit`.
fn awaited<T>(what: &str, limit: Duration, mut get: impl FnMut() -> Option<T>) -> Result<T> {
    let until = Instant::now() + limit;
    loop {
        if let Some(found) = get() {
            return Ok(found);
        }
        ensure!(Instant::now() < until, "idle: no {what} within {limit:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The `index`-th line of `log` holding `part`, once it is there.
fn nth_line(log: &Path, part: &str, index: usize) -> Result<String> {
    awaited(
        &format!("{part:?} line in {}", log.display()),
        IDLE_LIMIT,
        || {
            atl_diag::logfiles::read(log)
                .lines()
                .filter(|l| l.contains(part))
                .nth(index)
                .map(str::to_owned)
        },
    )
}

/// How long the idle compile may take to say what it did.
const IDLE_LIMIT: Duration = Duration::from_secs(60);
/// How long a running dex2oat may outlive the start of an app.
const FRONT_LIMIT: Duration = Duration::from_secs(1);

/// The idle compile: (1) installed without a profile (`verify`), run, idle with a profile of its own -> `speed-profile`; (2) a start while dex2oat runs ends it at once, and so does a use only the services report (the app, from the
/// background, starts a foreground service); (3) the next run starts no helper for the unchanged package; (4) a boot jar with other content -> compiled again; (5) the run after maps the new base.odex; (6) compiled code gone -> made again.
fn idle_compile(rt: Runtime, work: &Path, fixture: &Path, broken: Option<&str>) -> Result<()> {
    let (apk, profile) = filler(&rt, work, fixture)?;
    let data = work.join("idle-data");
    // a data root keeps AOSP's modes, which a plain removal refuses
    if data.exists() {
        xtask::out::remove_tree(&data)?;
    }
    // one boot jar of this gate's own, so that its content can change between runs
    let (boot_jar, changed_jar) = boot_jars(&rt, work)?;
    let jar = work.join("atl-gate-boot.jar");
    std::fs::copy(&boot_jar, &jar)?;
    let jar_arg = jar.to_string_lossy().into_owned();
    let mut atld_args = vec!["--boot-jar", jar_arg.as_str()];
    if let Some(broken) = broken {
        atld_args.extend(["--break-idle-dexopt", broken]);
    }
    let rt = rt.with_atld_args(&atld_args).with_data_root(&data);
    let odex = atl_data_root::package_dir(&data, APP, atl_data_root::Item::Apk)
        .join("oat")
        .join(std::env::consts::ARCH)
        .join("base.odex");
    let inode = || std::fs::metadata(&odex).map(|m| m.ino());
    let run = |name: &str, launch: bool| atld_run::Run {
        root: work.join(name).join("root"),
        scratch: work.join(name).join("scratch"),
        launch: launch.then(|| APP.to_owned()),
        packages: vec![Package::base(apk.clone())],
        shell: None,
        log_tags: "*:i".into(),
    };
    let compiled = format!("idle dexopt: {APP} compiled");

    let first = run("idle", true);
    let mut atld = rt.start_atld(&first)?;
    let outcome = (|| -> Result<u64> {
        nth_line(&first.log(APP), "AtlDexopt: oat=", 0)?;
        ensure!(
            nth_line(&first.atld_log(), "compiled in", 0)?.contains("base.apk verify"),
            "idle: not installed as verify"
        );
        let installed = inode()?;
        let cur = atl_data_root::profile_cur_dir(&atl_data_root::cache_root(&data), APP);
        std::fs::copy(&profile, cur.join("primary.prof"))?;
        // a new idle period: the app comes and goes
        first.control(&format!("start {APP}"))?;
        let held = HeldDex2oat::stop_next(atld.id())?;
        let ms = std::thread::scope(|s| {
            let asked = s.spawn(|| first.control(&format!("start {APP}")));
            let gone = held.gone();
            asked
                .join()
                .map_err(|_| anyhow::anyhow!("idle: the start"))??;
            gone
        })
        .context("an app in front left dex2oat running")?;
        println!(
            "{CMD}: idle: an app in front, dex2oat (nice 10) gone {ms} ms after the start was asked"
        );
        // no control request: told by a file, the app sets an alarm that starts a foreground service after it has gone
        let files = atl_data_root::package_dir(&data, APP, atl_data_root::Item::Data).join("files");
        std::fs::write(files.join("use"), "")
            .with_context(|| format!("writing {}", files.join("use").display()))?;
        first.control(&format!("start {APP}"))?;
        let held = HeldDex2oat::stop_next(atld.id())?;
        nth_line(&first.atld_log(), "in use: foreground service", 0)?;
        let ms = held
            .gone()
            .context("a use the services reported left dex2oat running")?;
        println!(
            "{CMD}: idle: a foreground service from the background, dex2oat gone {ms} ms after"
        );
        // the app has gone again: the job takes the package up anew
        let line = nth_line(&first.atld_log(), &compiled, 0)?;
        ensure!(line.contains("base.apk speed-profile"), "idle: {line}");
        ensure!(
            inode()? != installed,
            "idle: base.odex is the installed one"
        );
        println!(
            "{CMD}: idle: {}",
            line.split_once("idle dexopt: ").map_or("", |p| p.1)
        );
        Ok(inode()?)
    })();
    let _ = atld.kill();
    atld.wait()?;
    let new = outcome.with_context(|| format!("atld log {}", first.atld_log().display()))?;

    let unchanged = run("idle-unchanged", false);
    let mut atld = rt.start_atld(&unchanged)?;
    let surveyed = nth_line(&unchanged.atld_log(), "idle dexopt: surveyed", 0);
    let _ = atld.kill();
    atld.wait()?;
    let surveyed = surveyed?;
    ensure!(
        surveyed.ends_with(" 0 helper starts, 0 to compile"),
        "idle: a second look at an unchanged package: {surveyed}"
    );
    println!("{CMD}: idle: the next run starts no helper for the unchanged package");

    std::fs::copy(&changed_jar, &jar)?;
    let changed = run("idle-new-boot", false);
    let mut atld = rt.start_atld(&changed)?;
    let outcome = (|| -> Result<u64> {
        let surveyed = nth_line(&changed.atld_log(), "idle dexopt: surveyed", 0)?;
        ensure!(
            surveyed.ends_with(" 1 to compile"),
            "idle: another boot jar, and the survey finds nothing stale: {surveyed}"
        );
        let line = nth_line(&changed.atld_log(), &compiled, 0)?;
        ensure!(
            inode()? != new,
            "idle: base.odex is the one for the old boot jar: {line}"
        );
        println!("{CMD}: idle: a changed boot jar, the package is compiled again");
        Ok(inode()?)
    })();
    let _ = atld.kill();
    atld.wait()?;
    let new = outcome.with_context(|| format!("atld log {}", changed.atld_log().display()))?;

    let second = run("idle-again", true);
    let mut atld = rt.start_atld(&second)?;
    let outcome = (|| -> Result<()> {
        let mapped = nth_line(&second.log(APP), "AtlDexopt: odex-inode=", 0)?;
        ensure!(
            mapped.trim_end().ends_with(&format!("odex-inode={new}")),
            "idle: the next start does not map the new base.odex (inode {new}): {mapped}"
        );
        let surveyed = nth_line(&second.atld_log(), "idle dexopt: surveyed", 0)?;
        ensure!(surveyed.ends_with(" 0 to compile"), "idle: {surveyed}");
        println!(
            "{CMD}: idle: the next run maps it; {}",
            surveyed.split_once("idle dexopt: ").map_or("", |p| p.1)
        );
        std::fs::remove_file(&odex)?;
        second.control(&format!("start {APP}"))?;
        let line = nth_line(&second.atld_log(), &compiled, 0)?;
        ensure!(odex.is_file(), "idle: no base.odex again: {line}");
        println!("{CMD}: idle: a removed base.odex is made again");
        Ok(())
    })();
    let _ = atld.kill();
    atld.wait()?;
    outcome.with_context(|| format!("atld log {}", second.atld_log().display()))
}
