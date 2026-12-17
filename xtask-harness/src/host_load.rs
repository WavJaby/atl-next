// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test host-load`: the starvation rule (starvation.rs) on a process tree the gate controls, no atld. Each case is its own gate process
//! (`test host-load --case <c>`, its own sampler), pinned to one CPU with `taskset`: its sampler's CPU set is that CPU, so foreign load is what shares it. By hand each case relaunches into
//! its own `atl-gate-<pid>.scope`; in a managed row (check_gates, land) it measures the row's leaf instead, which also holds this gate's waiting parent: the cases run one at a time, so the
//! leaf's own CPU over a case is that case's tree (its `case tree cpu` line splits it out) and the parent's few ms.
//! The case starts a worker (`host-load-child`, in its scope) and waits `host-load-event` for the worker's event line: bound [`BOUND`], need [`NEED`] ([`STARVED_NEED`] when starved).
//! Burners are `host-load-child --role burn` loops pinned to the same CPU, each in its own sibling scope (`systemd-run --user --scope -p CPUWeight=`): at [`STARVE_WEIGHT`] against the
//! case scope's default 100 the weights promise the worker 1 % of the CPU, measured 3-6 % ([`STARVED_SHARE_PCT`]), so its [`STARVED_WORK`] takes seconds; at the default weight ("under load") it gets about half.
//! The burners and the worker run under `setpriv --pdeathsig KILL`: they die with this gate, SIGKILL included. Burners and spinners also stop on their own after [`SPIN_LIMIT`] of wall time.
//!
//! Cases and their expected outcomes ([`Case::expect`]): starved -> undecided (exit 4); no event, no load -> FAIL; worker asleep under load -> FAIL (a sleeper adds no stall);
//! crash under load -> FAIL (a death); wrong value under load -> FAIL; self-inflicted (64 spinners in the case's own scope, no burners) -> FAIL (own CPU, not foreign); late on a quiet host
//! (sleeps past the bound, then works) -> FAIL; pass under equal-weight load -> pass. Without `--case` the gate runs every case and passes when each ends as expected.
//! A case the rule excused on measured foreign stall (the host's own work on the CPU broke the case's premise, e.g. self-inflicted beside a parallel build) judged nothing: the gate is then
//! undecided with that ruling (check_gates reruns it alone), never red and never a pass; any case that ended otherwise unexpected still fails it.
//! A FAIL case must end red with its expected cause on its own stdout line ([`CAUSE_PREFIX`]: `late`, `exited`, `wrong`). Any other exit 1 (a burner or the worker that did not start) fails the row.
//! `--break burner-start` refuses the burners' CPUWeight: every burning case must then fail the gate.
//! `--break leak` leaves a process running in each case: each case must then end in the leftover verdict (main.rs; tests/gate_leftovers.rs runs one case both ways).

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::time::{ClockId, clock_gettime};

use crate::starvation;
use crate::wait::{Miss, Wait, until_child};

/// The worker's CPU work before its event: five USER_HZ ticks, one sampler period.
const WORK: Duration = Duration::from_millis(50);
/// The quiet time the case's wait needs: the work, doubled for the spawn and the log write.
const NEED: Duration = WORK.saturating_mul(2);
/// The case's wait: past the worker's time at an equal share (2 x WORK = 0.1 s, ends well inside), short of its time at the starved share (STARVED_WORK at a few %: seconds).
const BOUND: Duration = Duration::from_millis(1000);
/// The highest CPU share (%) the starved case's worker got over its wait, measured pinned to one CPU as the gate runs it: 3-6 % in 6 runs (event after 799-1455 ms of 50 ms work),
/// not the 1 % its weights promise (wakeup and exec slices). The starved case's constants are derived from it, not from the weights.
const STARVED_SHARE_PCT: u64 = 6;
/// The starved worker's CPU work: late iff its share < STARVED_WORK / BOUND, kept >= 3 x [`STARVED_SHARE_PCT`] so a kernel that grants a few % more still runs it late.
/// 200 ms: late iff share < 20 %, the least whole multiple of WORK past 3 x 6 % = 18 %.
const STARVED_WORK: Duration = WORK.saturating_mul(4);
/// The starved case's need: starved iff stalled > BOUND - STARVED_NEED. A late run's guaranteed margin is STARVED_NEED - own CPU >= STARVED_NEED - STARVED_WORK, kept >= the
/// sampler's error over a span (one SAMPLE_PERIOD per edge, doubled), so a correctly placed stall is never judged by a hair.
/// 400 ms: STARVED_WORK + 4 periods, so starved iff stalled > 600 ms (measured 992-998 ms when the stall was placed right).
const STARVED_NEED: Duration =
    STARVED_WORK.saturating_add(atl_host_load::SAMPLE_PERIOD.saturating_mul(4));
/// A burner scope's CPUWeight when it starves the case: cgroup v2's maximum, against the case scope's default 100, so the case gets 100 / 10100 = 1 % of the shared CPU.
pub(crate) const STARVE_WEIGHT: u32 = 10_000;
/// The default CPUWeight (systemd): an equal share.
const EQUAL_WEIGHT: u32 = 100;
/// The line a burner writes on its stdout (a pipe) as it starts to spin, after its scope and exec: the worker starts only then, since an unstarted burner leaves the worker its CPU.
const BURNING: &str = "burning";
/// The late case's worker sleeps past the bound by half of it before it works.
const LATE_SLEEP: Duration = BOUND.saturating_add(BOUND.checked_div(2).expect("2 is not 0"));
/// Spinner threads in the self-inflicted case. The worker shares one CPU with them, so its work ends after (64 + 1) x WORK = 3.25 s, past the bound; 20 is the least that reaches it.
const SPINNERS: usize = 64;
/// The worker's event and the value it carries; the wrong case logs another value.
const EVENT: &str = "host-load: event value=";
const VALUE: u32 = 42;
/// The stdout line a red case prints with the typed cause of its judged red (`late`, `exited`, `wrong`); the gate compares it with the case's expected cause.
const CAUSE_PREFIX: &str = "host-load-cause: ";
/// The stdout line per burner: its pid (systemd-run execs the burner in its scope, so the pid is the burner's). tests/host_load_orphans.rs reads it.
const BURNER_PREFIX: &str = "host-load: burner pid ";
/// The longest a burner or spinner spins of its own accord. The gate ends them (Burners drop; PDEATHSIG when it dies); this bounds a leak when neither runs. A case lasts about 2 s, so 30 s is far past any case.
const SPIN_LIMIT: Duration = Duration::from_secs(30);

#[derive(clap::Args)]
pub struct Args {
    /// Run one case in this process (the gate runs each case so, pinned to one CPU); without it every case runs and is compared with its expected outcome.
    #[arg(long, value_enum, hide = true)]
    case: Option<Case>,
    /// Break the gate on purpose: `burner-start` refuses the burners' CPUWeight, so every case that burns ends with a setup error and the gate goes red; `leak` leaves a process running in each case, so each case ends red.
    #[arg(long = "break", value_enum)]
    break_: Option<Break>,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Starved,
    NoEvent,
    AsleepUnderLoad,
    CrashUnderLoad,
    WrongUnderLoad,
    SelfInflicted,
    LateQuiet,
    PassUnderLoad,
}

/// A case's outcome: pass, the undecided verdict (exit 4), or red (exit 1) with the cause its child printed (`Cause`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pass,
    Fail(Cause),
    Undecided,
}

/// The kind of miss a judged red ends on (`Miss`): what a case expects, and what its child prints as [`CAUSE_PREFIX`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    Late,
    Exited,
    Wrong,
}

impl Cause {
    fn word(self) -> &'static str {
        match self {
            Self::Late => "late",
            Self::Exited => "exited",
            Self::Wrong => "wrong",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [Self::Late, Self::Exited, Self::Wrong]
            .into_iter()
            .find(|c| c.word() == word)
    }

    /// The cause of a judged miss; None for `NotReached`, which is never a case's own red.
    fn of(miss: &Miss) -> Option<Self> {
        match miss {
            Miss::Late { .. } => Some(Self::Late),
            Miss::Exited { .. } => Some(Self::Exited),
            Miss::Wrong(_) => Some(Self::Wrong),
            Miss::NotReached { .. } => None,
        }
    }
}

/// A deliberate break of the gate (`--break`), to show its rows red.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Break {
    /// The burners do not start: systemd-run refuses their CPUWeight, so each ends at once.
    BurnerStart,
    /// A `sleep` outlives the case: the gate's leftover check (main.rs) must turn it red.
    Leak,
}

impl Break {
    fn name(self) -> &'static str {
        match self {
            Self::BurnerStart => "burner-start",
            Self::Leak => "leak",
        }
    }
}

impl Case {
    const ALL: [Self; 8] = [
        Self::Starved,
        Self::NoEvent,
        Self::AsleepUnderLoad,
        Self::CrashUnderLoad,
        Self::WrongUnderLoad,
        Self::SelfInflicted,
        Self::LateQuiet,
        Self::PassUnderLoad,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Starved => "starved",
            Self::NoEvent => "no-event",
            Self::AsleepUnderLoad => "asleep-under-load",
            Self::CrashUnderLoad => "crash-under-load",
            Self::WrongUnderLoad => "wrong-under-load",
            Self::SelfInflicted => "self-inflicted",
            Self::LateQuiet => "late-quiet",
            Self::PassUnderLoad => "pass-under-load",
        }
    }

    /// The outcome the case must end with: the undecided verdict, a pass, or a red with the cause the case is built to produce.
    fn expect(self) -> Outcome {
        match self {
            Self::Starved => Outcome::Undecided,
            Self::PassUnderLoad => Outcome::Pass,
            Self::NoEvent | Self::AsleepUnderLoad | Self::SelfInflicted | Self::LateQuiet => {
                Outcome::Fail(Cause::Late)
            }
            Self::CrashUnderLoad => Outcome::Fail(Cause::Exited),
            Self::WrongUnderLoad => Outcome::Fail(Cause::Wrong),
        }
    }

    /// The burners' weight, None without burners.
    fn burners(self) -> Option<u32> {
        match self {
            Self::Starved => Some(STARVE_WEIGHT),
            // equal weight, not starving: at 1 % the worker's own start (exec, abort, a write) and the case's 50 ms log poll wait for the CPU long enough to run out the 1 s bound,
            // so the run is starved by the rule's own measure and does not test a death, a wrong value or a sleeper
            Self::AsleepUnderLoad
            | Self::CrashUnderLoad
            | Self::WrongUnderLoad
            | Self::PassUnderLoad => Some(EQUAL_WEIGHT),
            Self::NoEvent | Self::SelfInflicted | Self::LateQuiet => None,
        }
    }

    /// The quiet time the case's wait needs.
    fn need(self) -> Duration {
        match self {
            Self::Starved => STARVED_NEED,
            _ => NEED,
        }
    }

    fn role(self) -> Role {
        match self {
            Self::Starved => Role::StarvedWork,
            Self::PassUnderLoad => Role::Work,
            Self::NoEvent | Self::AsleepUnderLoad => Role::Silent,
            Self::CrashUnderLoad => Role::Die,
            Self::WrongUnderLoad => Role::Wrong,
            Self::SelfInflicted => Role::Spin,
            Self::LateQuiet => Role::Late,
        }
    }
}

/// What a `host-load-child` process does.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// [`WORK`] of CPU, then the event.
    Work,
    /// [`STARVED_WORK`] of CPU, then the event.
    StarvedWork,
    /// Never logs: sleeps.
    Silent,
    /// Dies of SIGKILL at once. Not abort(): SIGABRT is a core-dump signal, and a host with `kernel.print-fatal-signals=1` (WSL's default) has the dying task print its registers to the
    /// console first, flushing every pending kernel line (other gates' crashes) to a slow console (hvc0): measured 1.3 s of the task's own CPU, past the bound. SIGKILL is never printed.
    Die,
    /// Logs the event with a wrong value at once.
    Wrong,
    /// Sleeps [`LATE_SLEEP`], then works.
    Late,
    /// Starts [`SPINNERS`] spinning threads, then works.
    Spin,
    /// Spins forever (a burner).
    Burn,
}

#[derive(clap::Args)]
pub struct ChildArgs {
    #[arg(long, value_enum)]
    role: Role,
    /// Where the event line goes.
    #[arg(long)]
    log: Option<PathBuf>,
}

/// The worker and burner process (`xtask-harness host-load-child`): runs its role; never returns for `silent`, `burn`.
pub fn child(args: &ChildArgs) -> Result<ExitCode> {
    let event = |value: u32| -> Result<ExitCode> {
        let log = args.log.as_ref().context("--log")?;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)?;
        writeln!(f, "{EVENT}{value}")?;
        Ok(ExitCode::SUCCESS)
    };
    match args.role {
        Role::Work => {
            spend(WORK);
            event(VALUE)
        }
        Role::StarvedWork => {
            spend(STARVED_WORK);
            event(VALUE)
        }
        Role::Late => {
            std::thread::sleep(LATE_SLEEP);
            spend(WORK);
            event(VALUE)
        }
        Role::Spin => {
            for _ in 0..SPINNERS {
                std::thread::spawn(|| spin_for(SPIN_LIMIT));
            }
            spend(WORK);
            event(VALUE)
        }
        Role::Wrong => event(VALUE - 1),
        Role::Die => {
            let _ = rustix::process::kill_process(
                rustix::process::getpid(),
                rustix::process::Signal::KILL,
            );
            unreachable!("SIGKILL to this process returned")
        }
        Role::Silent => loop {
            std::thread::sleep(Duration::from_secs(3600));
        },
        Role::Burn => {
            println!("{BURNING}");
            spin_for(SPIN_LIMIT);
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Busy until this thread has run `cpu` (its own CPU clock, so time it waited for the CPU does not count).
fn spend(cpu: Duration) {
    let ran = || {
        let t = clock_gettime(ClockId::ThreadCPUTime);
        Duration::new(t.tv_sec.unsigned_abs(), t.tv_nsec as u32)
    };
    let start = ran();
    while ran().saturating_sub(start) < cpu {
        std::hint::spin_loop();
    }
}

/// This process's CPU and its reaped children's (`/proc/self/stat` utime+stime, cutime+cstime; USER_HZ 100). Read once the worker is reaped and before the burners are: the children's part is the worker's.
fn tree_cpu() -> Option<(Duration, Duration)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // fields after the `(comm)`: state is field 3, utime 14 .. cstime 17
    let f: Vec<u64> = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .skip(11)
        .take(4)
        .map(|v| v.parse().ok())
        .collect::<Option<_>>()?;
    let ms = |ticks: u64| Duration::from_millis(ticks * 10);
    Some((ms(f[0] + f[1]), ms(f[2] + f[3])))
}

/// Busy for `limit` of wall time: a spinner's own bound (see [`SPIN_LIMIT`]).
fn spin_for(limit: Duration) {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

/// Burner loops, each pinned to one CPU in its own sibling scope at one weight; killed on drop. A shared scope would split its weight over its CPUs, so each burner has its own.
pub(crate) struct Burners(Vec<Child>);

impl Burners {
    pub(crate) fn start(cpus: &[u32], weight: u32, brk: Option<Break>) -> Result<Self> {
        // CPUWeight 0 is outside systemd's 1..=10000: systemd-run refuses it and the burner ends at once, as with no scope
        let weight = if brk == Some(Break::BurnerStart) {
            0
        } else {
            weight
        };
        let exe = std::env::current_exe().context("the harness's own path")?;
        let mut burners = Self(Vec::new());
        for cpu in cpus {
            // setpriv: the burner dies with this gate (PDEATHSIG, SIGKILL included); exec keeps the pid, so the burner is the pid the scope reports
            let child = Command::new("systemd-run")
                .args(atl_host_load::USER_SCOPE_ARGS)
                .arg(format!("--property=CPUWeight={weight}"))
                .args([
                    "--",
                    "setpriv",
                    "--pdeathsig",
                    "KILL",
                    "--",
                    "taskset",
                    "-c",
                    &cpu.to_string(),
                ])
                .arg(&exe)
                .args(["host-load-child", "--role", "burn"])
                .stdout(Stdio::piped())
                .spawn()
                .context("systemd-run burner")?;
            burners.0.push(child);
        }
        for b in &mut burners.0 {
            // a burner that could not start closes the pipe without the line; systemd-run's own D-Bus timeout ends a start the manager never answers
            let out = b.stdout.take().context("the burner's stdout pipe")?;
            let mut line = String::new();
            BufReader::new(out).read_line(&mut line)?;
            if line.trim_end() != BURNING {
                let status = b.wait()?;
                anyhow::bail!("a burner ended at once ({status}): no scope with CPUWeight here");
            }
        }
        for b in &burners.0 {
            println!("{BURNER_PREFIX}{}", b.id());
        }
        println!(
            "host-load: {} burner(s) at CPUWeight={weight} on cpu {cpus:?}",
            cpus.len()
        );
        Ok(burners)
    }
}

impl Drop for Burners {
    fn drop(&mut self) {
        for b in &mut self.0 {
            let _ = b.kill();
            let _ = b.wait();
        }
    }
}

pub fn run(args: &Args) -> Result<ExitCode> {
    match args.case {
        Some(case) => one(case, args.break_),
        None => every(args.break_),
    }
}

/// Every case in its own pinned gate process, each compared with its expected outcome.
fn every(brk: Option<Break>) -> Result<ExitCode> {
    let cpu = *atl_host_load::allowed_cpus()
        .context("this process's CPU set")?
        .last()
        .context("an empty CPU set")?;
    let exe = std::env::current_exe().context("the harness's own path")?;
    let mut fails = Vec::new();
    let mut undecided = Vec::new();
    for case in Case::ALL {
        let mut child = Command::new("taskset");
        child.args(["-c", &cpu.to_string()]);
        child
            .arg(&exe)
            .args(["test", "host-load", "--case", case.name()]);
        if let Some(b) = brk {
            child.args(["--break", b.name()]);
        }
        let out = child
            .output()
            .with_context(|| format!("taskset {}", case.name()))?;
        // indented: the case's own `host-load:` verdict is not this gate's (check_gates reads the gate's lines)
        for line in String::from_utf8_lossy(&out.stdout)
            .lines()
            .chain(String::from_utf8_lossy(&out.stderr).lines())
        {
            println!("  {line}");
        }
        let got = match out.status.code() {
            Some(0) => Some(Outcome::Pass),
            // a red names its judged cause on its own line; a red without one (a burner or the worker did not start) matches no expectation
            Some(1) => printed_cause(&out.stdout).map(Outcome::Fail),
            Some(c) if c == i32::from(crate::verdict::UNDECIDED_EXIT) => Some(Outcome::Undecided),
            _ => None,
        };
        let want = case.expect();
        if got == Some(want) {
            println!("host-load: case {} {want:?} as expected", case.name());
        } else if got == Some(Outcome::Undecided)
            && let Ok(Some(ruling)) =
                xtask::harness::undecided_verdict(&String::from_utf8_lossy(&out.stdout))
        {
            // the rule excused the case's wait on its measured foreign stall: the host broke the case's premise, so it judged nothing (neither its red nor a pass)
            println!(
                "host-load: case {} undecided, want {want:?}: {ruling}",
                case.name()
            );
            undecided.push((case, ruling));
        } else {
            fails.push(format!(
                "case {}: want {want:?}, got {:?} ({})",
                case.name(),
                got,
                out.status
            ));
        }
    }
    if fails.is_empty()
        && let Some((case, ruling)) = undecided.first()
    {
        // every other case ended as expected; check_gates reruns an undecided row alone
        return Ok(starvation::undecided(
            "host-load",
            &format!("case {}", case.name()),
            ruling,
        ));
    }
    if fails.is_empty() {
        println!(
            "host-load: pass ({} cases on cpu {cpu}: a starved wait is undecided, every real red stays red)",
            Case::ALL.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", crate::verdict::gate("host-load", &fails));
    Ok(ExitCode::FAILURE)
}

/// The cause a case's child printed on its [`CAUSE_PREFIX`] line; None when it printed none.
fn printed_cause(stdout: &[u8]) -> Option<Cause> {
    String::from_utf8_lossy(stdout)
        .lines()
        .find_map(|l| l.strip_prefix(CAUSE_PREFIX))
        .and_then(Cause::from_word)
}

/// One case in this (pinned) gate process.
fn one(case: Case, brk: Option<Break>) -> Result<ExitCode> {
    let cpus = atl_host_load::allowed_cpus().context("this process's CPU set")?;
    let dir = std::env::temp_dir().join(format!("atl-host-load-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let log = dir.join("worker.log");
    let result = judge(case, &cpus, &log, brk);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn judge(case: Case, cpus: &[u32], log: &Path, brk: Option<Break>) -> Result<ExitCode> {
    let burners = case
        .burners()
        .map(|weight| Burners::start(cpus, weight, brk))
        .transpose()?;
    if brk == Some(Break::Leak) {
        // ends by itself, well past the leftover check's settle (10 s)
        let leak = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("sleep")?;
        std::mem::forget(leak);
    }
    let exe = std::env::current_exe().context("the harness's own path")?;
    // setpriv: the worker dies with this gate too (PDEATHSIG), so a killed gate leaves no spinner
    let mut worker = Command::new("setpriv")
        .args(["--pdeathsig", "KILL", "--"])
        .arg(exe)
        .arg("host-load-child")
        .args(["--role", role_name(case.role())])
        .arg("--log")
        .arg(log)
        .spawn()
        .context("host-load-child")?;
    let want = |t: &str| t.contains(EVENT);
    let mut wait = Wait::log(
        "host-load-event",
        format!("no event within {BOUND:?}"),
        BOUND,
        log,
        &want,
    );
    wait.need = Some(case.need());
    let started = Instant::now();
    let outcome = until_child(&wait, &mut worker);
    let waited = started.elapsed();
    let _ = worker.kill();
    let _ = worker.wait();
    // the case's own tree, apart from the row leaf's counters (a managed row's leaf holds this gate's parent too): an excess here is the case's, not the host's
    if let Some((own, reaped)) = tree_cpu() {
        println!(
            "host-load: case tree cpu: gate {} ms, worker {} ms",
            own.as_millis(),
            reaped.as_millis()
        );
        // the starved worker's share of its wait: a kernel that moves it past STARVED_SHARE_PCT shows here (USER_HZ ticks, so +-10 ms)
        if case == Case::Starved {
            println!(
                "host-load: case starved share={}% (worker {} ms over {} ms of wait; measured <= {STARVED_SHARE_PCT}%)",
                reaped.as_millis() * 100 / waited.as_millis().max(1),
                reaped.as_millis(),
                waited.as_millis()
            );
        }
    }
    // the burners starve this process too (its sampler, its judge): the samples past the wait come once they end
    drop(burners);
    let fault = match outcome {
        Ok(_) => {
            let text = atl_diag::logfiles::read(log);
            let want = format!("{EVENT}{VALUE}");
            if text.contains(&want) {
                println!("host-load: pass {} ({})", case.name(), text.trim());
                return Ok(ExitCode::SUCCESS);
            }
            Miss::Wrong(format!("want `{want}`, got `{}`", text.trim()))
        }
        Err(miss) => miss,
    };
    let samples = starvation::live();
    let run = starvation::Run::cpu(case.name(), samples.as_ref());
    if let Some(why) = starvation::red(&run, &[&fault], "") {
        return Ok(starvation::undecided("host-load", case.name(), &why));
    }
    // no published sampler (no scope): a late wait's red is not the rule's judgement, so it cannot be the case's expected red
    if samples.is_none() && matches!(fault, Miss::Late { .. }) {
        anyhow::bail!(
            "{}: no gate sampler (no scope): its late wait cannot be judged on this host",
            case.name()
        );
    }
    if let Some(cause) = Cause::of(&fault) {
        println!("{CAUSE_PREFIX}{}", cause.word());
    }
    println!(
        "{}",
        crate::verdict::gate("host-load", &[format!("{}: {}", case.name(), fault.text())])
    );
    Ok(ExitCode::FAILURE)
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Work => "work",
        Role::StarvedWork => "starved-work",
        Role::Silent => "silent",
        Role::Die => "die",
        Role::Wrong => "wrong",
        Role::Late => "late",
        Role::Spin => "spin",
        Role::Burn => "burn",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_host_load::SAMPLE_PERIOD;

    /// The starved case judged far from both thresholds: its need margin covers the sampler's span error twice (one period per edge), and its work stays late at 3 x the highest share measured.
    #[test]
    fn the_starved_case_margins_exceed_the_samplers_error() {
        let margin = STARVED_NEED.saturating_sub(STARVED_WORK);
        let error = SAMPLE_PERIOD * 2;
        assert!(
            margin >= error * 2,
            "need margin {margin:?} < 2 x sampler error {error:?}"
        );
        let late_below_pct = (STARVED_WORK.as_millis() * 100 / BOUND.as_millis()) as u64;
        assert!(
            late_below_pct >= 3 * STARVED_SHARE_PCT,
            "late only below {late_below_pct} % share, want >= 3 x {STARVED_SHARE_PCT} %"
        );
    }
}
