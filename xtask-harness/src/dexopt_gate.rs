// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test dexopt`: the dexopt helper atl-artd as atld runs it (`atld::dexopt::run`: the broker's dexopt profile and its seccomp filter), over a fixture package (a generated class, [`METHODS`] methods; no signature needed).
//! needed(verify) -> merge of the app's own profile -> dexopt verify -> not needed; needed(speed-profile) -> rewrite from the `.dm` -> dexopt speed-profile (no reference profile before the commit) -> commit -> not needed.
//! Each odex's compiler filter is the asked one, and the profile-compiled one holds more code than the `verify` one (dex2oat silently drops to `verify` on an unusable profile).
//! Then the install half, under atld ([`install`]): the fixture app (testdata/dexopt) says which files of its `oat/` ART mapped -- with an embedded profile `speed-profile`, without one `verify`, `base.odex` mapped in both; dex2oat
//! refusing its command line (`dalvik.vm.dex2oat-flags`) and a time limit too short (`--dexopt-limit-ms`) each leave the app installed and running without an `oat/`.
//! Then the profile half ([`profile_saved`], A5): the app saves `primary.prof` in its `cur` dir while it runs; profman's dump names a method the fixture ran; the app sees only its own profile dirs and may not write `ref` or another app's `cur`.
//! Breaks: `context` (atld `--break-dexopt-context`: a class loader context no app has, so ART does not take the odex); `syscall` (the launching thread installs a filter that kills `fchmod`, which every process of the sandbox inherits: stacked on the dexopt filter, standing for a call missing from it) and `no-dex2oat` (the staged ART root without `bin/dex2oat64`); `profile-option` (atld `--break-profile-option`: no `-Xjitsaveprofilinginfo`) and `profile-readonly` (atld `--break-profile-readonly`: `cur` read-only); each must be red.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use atl_broker::Broker;
use atl_services_types::dexopt::{Command as Call, Location, Profile, Reply, Source, Target};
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
    #[arg(long, value_parser = ["syscall", "no-dex2oat", "context", "profile-option", "profile-readonly"])]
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
    let run = Run {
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
    uncompiled("time-limit", &limited, "time limit")
}
