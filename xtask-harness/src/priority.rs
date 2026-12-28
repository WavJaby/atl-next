// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test priority`: the thread tiers (atl-thread-tier, libutils' clamp) on a running app (xtask-harness/testdata/priority) that draws every frame and streams a tone, in a window of its own on a headless labwc.
//! Every thread's nice is read from `/proc` while the app is in front, after `focus:out`, and after `focus:in` again. `--h0` starts the run with RLIMIT_NICE 0: everything reads 0.
//! `--born-background` runs the same app in a process a service started first (born at nice 10): its unraised threads read 10, the sound and frame threads still reach their tiers (front phase only).
//! `--load` then runs one nice-0 busy loop per CPU and prints the app's late frames and the sound output's underruns, a measurement with no verdict (on WSL2 late frames spread more between runs than the breaks move them, and nothing underruns); `--break-sound` / `--break-frame` first put those threads back at 0 from outside.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::process::{Pid, Resource, Rlimit, setpriority_process, setrlimit};

use crate::atld_run::{Package, Run, Runtime};
use crate::audio_pcm::Routing;
use crate::manifest;
use crate::nested_wayland::{GATE_OUTPUT, NestedCompositor};

const FIXTURE: &str = "xtask-harness/testdata/priority";
const LIMIT: Duration = Duration::from_secs(90);
/// The script, from the first frame: in front, then not, then in front for the rest of the run.
const SCRIPT: &str = "focus:in wait:15000 focus:out wait:6000 focus:in";
const LOAD: Duration = Duration::from_secs(10);

/// The threads between the app's mixed samples and the audio server, by `comm`.
const SOUND: [&str; 4] = ["atl-pcm-output", "atl-pcm", "data-loop.0", "AudioTrack"];
/// The frame chain inside the app; atl-binderd is its own process.
const FRAME: [&str; 2] = ["atl-display", "RenderThread"];
const BINDERD: &str = "atl-binderd";
/// The `--born-background` process's suffix, which its main thread's `comm` keeps.
const LATE: &str = ":late";

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Start the run with RLIMIT_NICE 0, the host that grants nothing: every thread must read 0.
    #[arg(long)]
    h0: bool,
    /// The app's window opens in a process that was started for no activity.
    #[arg(long, conflicts_with = "h0")]
    born_background: bool,
    /// Then busy loops on every CPU: late frames and sound underruns are printed, not judged.
    #[arg(long)]
    load: bool,
    /// Break for --load: the sound threads go back to nice 0 first.
    #[arg(long)]
    break_sound: bool,
    /// Break for --load: the frame chain goes back to nice 0 first.
    #[arg(long)]
    break_frame: bool,
    /// Print the whole app log.
    #[arg(long, short)]
    verbose: bool,
}

/// Every thread of atld's descendants: `comm` -> (tid, nice).
type Threads = BTreeMap<String, Vec<(i32, i32)>>;

/// `/proc/<..>/stat`'s fields after the `comm`, which may hold anything but ends at the last `)`.
fn stat_fields(path: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(path).ok()?;
    let (_, rest) = text.rsplit_once(") ")?;
    Some(rest.split(' ').map(str::to_owned).collect())
}

/// With `process`, only the processes whose main thread's `comm` ends with it, and binderd.
fn threads(root: u32, process: Option<&str>) -> Threads {
    // proc(5) stat, counted from the field after the comm: 1 is the parent pid, 16 the nice
    let parents: BTreeMap<u32, u32> = fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let fields = stat_fields(Path::new(&format!("/proc/{pid}/stat")))?;
            Some((pid, fields.get(1)?.parse().ok()?))
        })
        .collect();
    let below = |mut pid: u32| {
        while let Some(&parent) = parents.get(&pid) {
            if parent == root {
                return true;
            }
            pid = parent;
        }
        false
    };
    let mut all = Threads::new();
    let wanted = |pid: u32| {
        process.is_none_or(|suffix| {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|c| c.trim_end().ends_with(suffix) || c.trim_end() == BINDERD)
        })
    };
    for &pid in parents.keys().filter(|&&p| below(p) && wanted(p)) {
        for task in fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let dir = task.path();
            let tid = task.file_name().to_str().and_then(|t| t.parse().ok());
            let comm = fs::read_to_string(dir.join("comm")).ok();
            let nice = stat_fields(&dir.join("stat")).and_then(|f| f.get(16)?.parse().ok());
            if let (Some(tid), Some(comm), Some(nice)) = (tid, comm, nice) {
                all.entry(comm.trim_end().to_owned())
                    .or_default()
                    .push((tid, nice));
            }
        }
    }
    all
}

fn nices(threads: &Threads, comm: &str) -> BTreeSet<i32> {
    threads
        .get(comm)
        .into_iter()
        .flatten()
        .map(|&(_, nice)| nice)
        .collect()
}

/// The nices judged for `comm`. A frame-chain name is also carried by the threads that thread started (they inherit its comm, and whatever nice it had then), so only the chain's own thread counts: the oldest, i.e. the lowest tid.
fn judged(threads: &Threads, comm: &str) -> BTreeSet<i32> {
    if !FRAME.contains(&comm) {
        return nices(threads, comm);
    }
    threads
        .get(comm)
        .into_iter()
        .flatten()
        .min_by_key(|&&(tid, _)| tid)
        .map(|&(_, nice)| nice)
        .into_iter()
        .collect()
}

/// Waits until `atl-display` reads `nice` and every sound thread exists; the threads then (at `limit`, whatever they read).
fn at_display_nice(atld: u32, process: Option<&str>, nice: i32, limit: Instant) -> Threads {
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = threads(atld, process);
        let ready = SOUND.iter().all(|c| now.contains_key(*c))
            && judged(&now, "atl-display") == BTreeSet::from([nice]);
        if ready || Instant::now() > limit {
            // the members of the chain are raised one syscall after another: read once more
            std::thread::sleep(Duration::from_millis(500));
            return threads(atld, process);
        }
    }
}

/// One verdict per named thread: every thread of that name reads `want`.
fn check(phase: &str, threads: &Threads, want: &[(&str, i32)]) -> bool {
    let mut ok = true;
    for &(comm, nice) in want {
        let got = judged(threads, comm);
        let pass = got == BTreeSet::from([nice]);
        ok &= pass;
        println!(
            "priority: {phase} {comm}: {} {got:?}, want {nice}",
            if pass { "pass" } else { "FAIL" }
        );
    }
    ok
}

/// The sum of `key=N` over the app log's counters lines.
fn sum(log: &str, key: &str) -> u64 {
    log.lines()
        .filter(|l| l.contains("audio-mix: "))
        .flat_map(str::split_whitespace)
        .filter_map(|w| w.strip_prefix(key)?.strip_prefix('=')?.parse::<u64>().ok())
        .sum()
}

/// The last `prio: frames=N late=N` line.
fn frames(log: &str) -> Option<(u64, u64)> {
    let line = log.lines().rev().find(|l| l.contains("prio: frames="))?;
    let value = |key: &str| {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key)?.parse().ok())
    };
    Some((value("frames=")?, value("late=")?))
}

struct Burners(Vec<Child>);

impl Drop for Burners {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn load(args: &Args, atld: u32, app_log: &Path) -> Result<()> {
    let now = threads(atld, args.born_background.then_some(LATE));
    let mut broken: Vec<&str> = Vec::new();
    if args.break_sound {
        broken.extend(SOUND);
    }
    if args.break_frame {
        broken.extend(FRAME);
        broken.push(BINDERD);
    }
    for comm in &broken {
        for &(tid, _) in now.get(*comm).into_iter().flatten() {
            setpriority_process(Pid::from_raw(tid), 0).with_context(|| format!("renice {comm}"))?;
        }
        println!("priority: load: break: {comm} at 0");
    }
    let read = atl_diag::logfiles::read;
    let cpus = std::thread::available_parallelism()?.get();
    let before = read(app_log);
    let burners = Burners(
        (0..cpus)
            .map(|_| {
                Command::new("sh")
                    .args(["-c", "while :; do :; done"])
                    .spawn()
            })
            .collect::<std::io::Result<_>>()?,
    );
    std::thread::sleep(LOAD);
    drop(burners);
    // the app's once-a-second lines that cover the load's last second
    std::thread::sleep(Duration::from_millis(1500));
    let after = read(app_log);
    let (f0, l0) = frames(&before).context("no frame line before the load")?;
    let (f1, l1) = frames(&after).context("no frame line after the load")?;
    let counted = |key| sum(&after, key).saturating_sub(sum(&before, key));
    let (output, track) = (counted("underruns"), counted("track_underruns"));
    let (drawn, late) = (f1.saturating_sub(f0), l1.saturating_sub(l0));
    println!(
        "priority: load: {cpus} busy loops {LOAD:?}: frames={drawn} late={late} underruns={output} track_underruns={track}"
    );
    anyhow::ensure!(drawn > 0, "the app drew no frame under the load");
    Ok(())
}

fn drive(args: &Args, run: &Run, atld: u32, package: &str) -> Result<bool> {
    let process = args.born_background.then_some(LATE);
    let app_log = run.log(&format!("{package}{}", process.unwrap_or_default()));
    // what nothing raised reads
    let base = if args.born_background { 10 } else { 0 };
    let limit = Instant::now() + LIMIT;
    // RenderThread::threadLoop's own -4 comes back when the app leaves the front
    let (sound, frame, hwui) = if args.h0 { (0, 0, 0) } else { (-10, -8, -4) };
    let want = |display: i32, render: i32| {
        let mut rows: Vec<(&str, i32)> = SOUND.iter().map(|&c| (c, sound)).collect();
        rows.extend([
            ("atl-display", display),
            ("RenderThread", render),
            (BINDERD, frame),
            ("PrioWriter", base),
        ]);
        rows
    };
    let front = at_display_nice(atld, process, frame, limit);
    let mut ok = check("front", &front, &want(frame, frame));
    // the headless pointer script runs in the first window's process (Boot's under --born-background), so only the front phase is judged there
    if !args.h0 && !args.born_background {
        let back = at_display_nice(atld, process, base, limit);
        ok &= check("back", &back, &want(base, hwui));
        let again = at_display_nice(atld, process, frame, limit);
        ok &= check("front again", &again, &want(frame, frame));
    }
    let asked = atl_diag::logfiles::read(&app_log).lines().find_map(|l| {
        l.split_once("prio: asked=")
            .map(|(_, r)| r.trim().to_owned())
    });
    // THREAD_PRIORITY_URGENT_AUDIO is -19; under limit 30 it becomes -10
    let want_asked = format!("-19 reads={sound}");
    let pass = asked.as_deref() == Some(want_asked.as_str());
    println!(
        "priority: URGENT_AUDIO: {} {asked:?}, want {want_asked}",
        if pass { "pass" } else { "FAIL" }
    );
    ok &= pass;
    if args.load {
        load(args, atld, &app_log)?;
    }
    Ok(ok)
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.h0 {
        // irreversible for this process and everything it starts: the host without the grant
        setrlimit(
            Resource::Nice,
            Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        )?;
    }
    let rt = Runtime::new(
        root,
        "priority",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "priority",
        args.verbose,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?;
    let work = rt.out.join("priority");
    let apk = rt
        .apk
        .build(&root.join(FIXTURE), &work.join("apk"), &[], None, None)?;
    let package = manifest::read(&rt.apk.aapt2, &apk)?.name;
    let nested = NestedCompositor::start_with(&work.join("nested"), &[GATE_OUTPUT])?;
    let routing = Routing::setup(&format!("atl-priority-{}", std::process::id()))?;
    let rt = rt
        .with_ui("gtk")
        .with_wayland(&nested.socket)
        .with_headless_pointer(SCRIPT)
        .with_audio_routing(&routing);
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: (!args.born_background).then(|| package.clone()),
        packages: vec![Package::base(apk)],
        shell: None,
        log_tags: "*:i".to_owned(),
    };
    let mut atld = rt.start_atld(&run)?;
    if args.born_background {
        let up = Instant::now() + LIMIT;
        while !run.control_accepts() && atld.try_wait()?.is_none() && Instant::now() < up {
            std::thread::sleep(Duration::from_millis(100));
        }
        let reply = run.control(&format!("start {package}/{package}.Boot"))?;
        anyhow::ensure!(reply.starts_with("ok"), "atld refused the start: {reply}");
    }
    let verdict = drive(args, &run, atld.id(), &package);
    if atld.try_wait()?.is_none() {
        run.stop(&mut atld)?;
    }
    drop(routing);
    let ok = verdict?;
    let app = atl_diag::logfiles::read(&run.log(&package));
    for line in app
        .lines()
        .filter(|l| args.verbose || l.contains("thread tiers: ") || (!ok && l.contains("prio:")))
    {
        println!("{line}");
    }
    println!("priority: {}", if ok { "ok" } else { "FAILED" });
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
