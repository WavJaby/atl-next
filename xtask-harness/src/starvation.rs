// SPDX-License-Identifier: AGPL-3.0-or-later
//! The gates' one starvation rule: a miss is `undecided` (exit 4, neither pass nor fail) only when the host provably took the margin its bound assumed.
//! Every other miss is judged: the default is red. Two supplies, one outcome:
//! - CPU ([`Budget`]): a measured span and its bound (a declared wait's `Miss::Late`, a fired timer, a composer frame loop, a window's slow cadence, a spawn->window span). Starved when the span ran out its bound (`elapsed >= bound`) and `elapsed(span) - stalled(span) < need`: what the host left of the span was less than a quiet run needs; a wait or timer has `elapsed` = its bound, so it counts as out. A span inside its bound is judged on any host: one rule for every CPU budget.
//!   `stalled` is the gate's own cgroup stall, counted only where foreign CPU covers its own (atl-host-load `Samples::stalled`), so a sleeping deadlock (no stall) or a runaway inside the gate (own CPU) stays red.
//!   `need` unset (not measured on a quiet host) = judged; no samples (no scope, a remote run's miss) = unknown = judged.
//! - GPU ([`Render`]): a sub-check whose bound assumes the window renders within an interval (slow-display held / replaced, ui-block commits). Starved when the median of the paint lines' longest
//!   renders after the marker exceeds the interval and a render covering the sub-check's span does too, both from the window's own `render_us` (GSK render + swap, measured by the window itself,
//!   so no defect under test lengthens it without the GPU being slow).
//!   Only the outcomes starvation can produce are unjudged ([`Fakes`]).
//! - Product timers ([`TIMERS`]): a red whose services or app log holds a fired timer is judged by that timer, as a wait with `bound = period` over `[fire - period, fire]` (the fire's stamp: `at=` or the logcat stamp, [`Log`]).
//!   A timer that did not lose its margin makes the red real; a fired line without `at=` is unknown, so judged.
//!
//! Each judgement prints one `starvation: ` line (stage, what, outcome, measures) and one `starvation-ruling: ` JSON line (xtask harness.rs `Ruling`); an undecided verdict prints `starvation-verdict: `.
//! Logs count how often the rule fires and refuses; the parent reads the JSON, never the wording.

use std::process::ExitCode;
use std::time::Duration;

use atl_host_load::{Samples, Span};
use atl_services_types::hw_timeouts::{
    HwTimeouts, KILL_TASK_PROCESSES_TIMEOUT, PENDING_COLD_START_ABANDON_BASE_MS,
    PROC_START_TIMEOUT_BASE_MS,
};
use xtask::harness::{RULING_PREFIX, Ruling, Supply, VERDICT_PREFIX};

use crate::composer::word;
use crate::wait::Miss;
use crate::window::{Sub, line_stamp};

/// The platform's per-second paint line (atl-platform-ui-linux paint_stats.rs): `ms=` the time it covers, `render_us=mean/max`.
const PAINT: &str = "atl-platform-ui: paint ";

/// The stamps (ms) of the first lines holding `from` and `to`; None without both.
pub(crate) fn span(app: &str, from: &str, to: &str) -> Option<(u64, u64)> {
    let stamp = |marker: &str| {
        app.lines()
            .find(|l| l.contains(marker))
            .and_then(line_stamp)
    };
    Some((stamp(from)?, stamp(to)?))
}

/// Each paint line's stamp (ms), the time it covers (ms) and its longest render (us).
fn paints(app: &str) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
    app.lines().filter(|l| l.contains(PAINT)).filter_map(|l| {
        let at = line_stamp(l)?;
        let ms = word(l, "ms")?.parse().ok()?;
        let max = word(l, "render_us")?.split_once('/')?.1.parse().ok()?;
        Some((at, ms, max))
    })
}

/// The longest window render (us) among the paint lines covering any part of `[start, end]` (log stamps, ms). A line covers `[stamp - ms, stamp]`: its counts are deltas since the previous line,
/// which on a starved host comes seconds later (3 s lines measured at load 10), so a span shorter than that holds no stamped line at all and only the covering line measures it. None without one.
pub(crate) fn render_max_us(app: &str, (start, end): (u64, u64)) -> Option<u64> {
    paints(app)
        .filter(|&(at, ms, _)| at >= start && at.saturating_sub(ms) <= end)
        .map(|(_, _, max)| max)
        .max()
}

/// The host's render over the run: median and max (us) of the paint lines' longest renders stamped at or after `from` (ms), and their count. The first paints (startup: shader compiles, first
/// texture uploads, 1.3 s median on a free GPU) come before the marker, so they do not count. None without a paint line.
pub(crate) fn host_render_us(app: &str, from: u64) -> Option<(u64, u64, usize)> {
    let mut v: Vec<u64> = paints(app)
        .filter(|&(at, _, _)| at >= from)
        .map(|(_, _, max)| max)
        .collect();
    v.sort_unstable();
    // lower median: an even count takes the smaller middle value, so a starved verdict needs at least half the lines over
    let median = *v.get(v.len().checked_sub(1)? / 2)?;
    Some((median, *v.last()?, v.len()))
}

/// Which outcomes of a timed sub-check host starvation can produce, so which it leaves unjudged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fakes {
    /// Only a fail: starvation only removes what the bound counts (ui-block commits, a late wait), so a pass stands.
    Fail,
    /// Both: starvation moves the count either way (slow-display held: expired holds post more, a starved producer posts less).
    Both,
}

/// The render interval a GPU-timed sub-check assumes: `limit_us` over `span` (log stamps, ms; None: no span found, so judged). `limit` names it in the reason, e.g. `hold bound 100 ms`.
pub struct Render {
    pub limit_us: f64,
    pub limit: String,
    pub span: Option<(u64, u64)>,
}

/// A CPU budget over a measured `span` (CLOCK_MONOTONIC ns): the wait `wait` had `bound`, which the rule reads: a span shorter than it is judged ([`cpu`]). A quiet host needs `need` (None: not measured yet, so judged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    pub(crate) wait: String,
    pub(crate) bound: Duration,
    pub(crate) need: Option<Duration>,
    pub(crate) span: Span,
}

/// A sub-check whose bound assumes a supply: the window's render (`gpu`), the host's CPU over a declared wait (`cpu`), or both. Neither: judged.
pub struct Timed {
    pub sub: Sub,
    pub gpu: Option<Render>,
    pub cpu: Option<Budget>,
    pub fakes: Fakes,
}

/// A timed sub-check the rule left unjudged: name, its starved ruling, the result as measured (shown, judging nothing).
pub type Undecided = (&'static str, Ruling, Result<String, String>);

/// What the rule reads besides the sub-checks: the stage's name, the app log and the marker's stamp (GPU), and the gate's samples (CPU; None: unknown).
/// `hw`: the run's multiplier for the scaled product timers (None: atld logged none). `subject`: the gate's own timer line: a services line containing it is no fired timer of this run.
pub(crate) struct Run<'a> {
    pub(crate) stage: &'a str,
    pub(crate) app: &'a str,
    pub(crate) from: u64,
    pub(crate) samples: Option<&'a Samples>,
    pub(crate) hw: Option<HwTimeouts>,
    pub(crate) subject: Option<&'a str>,
}

impl<'a> Run<'a> {
    /// A run judged on CPU only (no window paint lines): rows other than `window`.
    pub(crate) fn cpu(stage: &'a str, samples: Option<&'a Samples>) -> Self {
        Self {
            stage,
            app: "",
            from: 0,
            samples,
            hw: None,
            subject: None,
        }
    }
}

/// The GPU form: the ruling on `t` when it is starved on this run, None when judged. `host`: the run's median render (us), None without paint lines.
fn gpu_starved(app: &str, host: Option<u64>, t: &Timed, render: &Render) -> Option<Ruling> {
    let faked = match t.fakes {
        Fakes::Fail => t.sub.1.is_err(),
        Fakes::Both => true,
    };
    let host = host.filter(|&m| faked && m as f64 > render.limit_us)?;
    let reached = render_max_us(app, render.span?).filter(|&r| r as f64 > render.limit_us)?;
    Some(Ruling::starved(
        Supply::Gpu,
        format!(
            "window render median {} ms, max {} ms in the phase > {}",
            host / 1000,
            reached / 1000,
            render.limit
        ),
    ))
}

/// A measured span's length: the wait's `took` (0 for a reversed span).
pub(crate) fn elapsed(span: Span) -> Duration {
    Duration::from_nanos(u64::try_from(span.to_ns.saturating_sub(span.from_ns)).unwrap_or(0))
}

/// The CPU rule over a measured span: starved when the span ran out its bound (`took >= bound`, `took` = [`elapsed`]) and `took - stalled(span) < need`.
/// A span inside its bound is judged on any host: a stall cannot have made it late. The text names wait, took, bound, need and stall; unknown when nothing was measured.
pub(crate) fn cpu(b: &Budget, samples: Option<&Samples>) -> Ruling {
    let Some(samples) = samples else {
        return Ruling::unknown(format!("{}: no gate scope samples", b.wait));
    };
    let Some(stalled_us) = samples.stalled(b.span) else {
        return Ruling::unknown(format!("{}: the samples do not cover the wait", b.wait));
    };
    let stalled = Duration::from_micros(stalled_us);
    let took = elapsed(b.span);
    let need = b
        .need
        .map_or_else(|| "unset".to_owned(), |n| format!("{} ms", n.as_millis()));
    let text = format!(
        "{} took {} ms bound {} ms need {need} stalled {} ms",
        b.wait,
        took.as_millis(),
        b.bound.as_millis(),
        stalled.as_millis()
    );
    match b.need {
        Some(need) if took >= b.bound && took.saturating_sub(stalled) < need => {
            Ruling::starved(Supply::Cpu, text)
        }
        _ => Ruling::judged(text),
    }
}

/// Splits a stage's timed sub-checks into judged ones and the ones host starvation left unjudged; prints the judgement lines ([`print_ruling`]) of each unjudged or CPU-refused sub-check.
pub fn apply(run: &Run, timed: Vec<Timed>) -> (Vec<Sub>, Vec<Undecided>) {
    let host = host_render_us(run.app, run.from).map(|(median, _, _)| median);
    let (mut judged, mut undecided) = (Vec::new(), Vec::new());
    for t in timed {
        let gpu = t
            .gpu
            .as_ref()
            .and_then(|r| gpu_starved(run.app, host, &t, r));
        // a late wait only fails: a pass that ran inside its bound stands
        let cpu = match (&t.cpu, &t.sub.1) {
            (Some(b), Err(_)) if gpu.is_none() => {
                let ruling = cpu(b, run.samples);
                if ruling.supply().is_some() {
                    Some(ruling)
                } else {
                    print_ruling(run.stage, "late", None, &ruling);
                    None
                }
            }
            _ => None,
        };
        match gpu.or(cpu) {
            Some(ruling) => {
                let was = if t.sub.1.is_ok() { "pass" } else { "FAIL" };
                print_ruling(run.stage, t.sub.0, Some(was), &ruling);
                undecided.push((t.sub.0, ruling, t.sub.1));
            }
            None => judged.push(t.sub),
        }
    }
    (judged, undecided)
}

/// One judgement's two lines: the human `starvation:` line (`was`: a starved sub-check's pass/FAIL) and the machine `starvation-ruling:` line the gate's parent reads back (check_gates.rs, harness `rulings`).
fn print_ruling(stage: &str, what: &str, was: Option<&str>, ruling: &Ruling) {
    let was = was.map_or_else(String::new, |w| format!(" {w}"));
    println!(
        "starvation: {stage} {what}{was} -> {}: {ruling}",
        ruling.judgement.word()
    );
    println!(
        "{RULING_PREFIX}{}",
        serde_json::to_string(ruling).expect("a ruling serializes")
    );
}

/// A product timer's period: AOSP's constant (`Fixed`), or a base the product scales by the run's `ro.hw_timeout_multiplier` (`Scaled`, hw_timeouts.rs).
pub(crate) enum Period {
    Fixed(Duration),
    /// the base in ms, scaled by [`HwTimeouts::scale`]
    Scaled(u64),
}

/// Where a timer's fire line is, and so its stamp: `Services` = the services log, text after `services: `, the `at=` stamp; `App` = the app log, whole line, the logcat stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Log {
    Services,
    App,
}

/// A product timer a gate can trip: the line when it fires, its period, the time it needs on a quiet host, and the log the line is in.
pub(crate) struct Timer {
    pub(crate) name: &'static str,
    pub(crate) fired: &'static str,
    pub(crate) period: Period,
    pub(crate) need: Need,
    pub(crate) log: Log,
}

/// A timer's need on a quiet host: a measured constant, the derived need of the declared wait that times the same span on every run (wait.rs `derived_need`), or none (judged).
pub(crate) enum Need {
    Fixed(Duration),
    Learned(&'static str),
    Unset,
}

impl Need {
    /// This run's need: None when unset or the ledger has not learned it yet.
    fn of(&self) -> Option<Duration> {
        match self {
            Self::Fixed(d) => Some(*d),
            Self::Learned(wait) => crate::wait::derived_need(wait),
            Self::Unset => None,
        }
    }
}

/// The product's timers whose firing the services log names (atl-services). Periods are the product's own constants (hw_timeouts.rs), `Scaled` where the product scales them by the run's multiplier; `need` only where kept runs measured it.
pub(crate) const TIMERS: &[Timer] = &[
    // activity.rs `remove task N: no destroy within 1s`. Fixed: neither AOSP nor the product scales it, so 1 s on a x2 host too. need: the largest remove -> kill of 9 kept runs (load not recorded);
    // fewer than the 20 quiet passes a derived need takes (gate_need.rs), and the timer is no declared wait, so the need ledger has no sample of it
    Timer {
        name: "removeTask kill 1s",
        fired: ": no destroy within ",
        period: Period::Fixed(KILL_TASK_PROCESSES_TIMEOUT),
        need: Need::Fixed(Duration::from_millis(25)),
        log: Log::Services,
    },
    // activity.rs PROC_START_TIMEOUT_MS / active_services.rs process_start_timed_out. need: the start -> attach time every run records ([`record_attaches`]), learned in the ledger
    Timer {
        name: "process start 10s",
        fired: "failed to attach: start timeout",
        period: Period::Scaled(PROC_START_TIMEOUT_BASE_MS),
        need: Need::Learned(APP_ATTACH),
        log: Log::Services,
    },
    // broadcasts_am.rs: a cold start the dispatcher stops waiting for
    Timer {
        name: "cold-start abandon 300s",
        fired: "abandoned: not attached within",
        period: Period::Scaled(PENDING_COLD_START_ABANDON_BASE_MS),
        need: Need::Unset,
        log: Log::Services,
    },
    // libbinder IServiceManager.cpp `waitForService` (pinned src/aosp/frameworks/native/libs/binder/IServiceManager.cpp :727): each round `mCv.wait_for(lock, 1s)`, logs on its timeout,
    // so a line = a fired 1 s timer over [stamp - 1 s, stamp]. Fixed: libbinder's constant. need None: a quiet run never fires it, so no quiet sample exists (as `process start 10s`)
    Timer {
        name: "binder waitForService 1s",
        fired: crate::window::UNSERVED_WAIT,
        period: Period::Fixed(Duration::from_secs(1)),
        need: Need::Unset,
        log: Log::App,
    },
];

/// The declared wait timing a process's start -> attach: its learned need is the `process start 10s` timer's ([`Need::Learned`]).
pub(crate) const APP_ATTACH: &str = "app-attach";
/// atl-services' attach line (activity.rs `attached_line`): `process <name> (pid N) attached took=<ms> at=<s.ms>`.
pub(crate) const ATTACHED: &str = ") attached took=";

/// The `took` of each attach line in `services`, with the start timer's period this run as its bound. None: no multiplier (no `hw timeouts` line), so the bound is unknown.
fn attaches(services: &str, hw: Option<HwTimeouts>) -> Option<Vec<(Duration, Duration)>> {
    let bound = Duration::from_millis(hw?.scale(PROC_START_TIMEOUT_BASE_MS));
    Some(
        services
            .lines()
            .filter(|l| l.contains(ATTACHED))
            .filter_map(|l| word(l, "took")?.parse().ok())
            .map(|ms| (Duration::from_millis(ms), bound))
            .collect(),
    )
}

/// Records each attach of the run as the declared wait [`APP_ATTACH`] (`wait::record`): the samples the ledger learns the start timer's need from. `atld_log` names the multiplier.
pub(crate) fn record_attaches(services: &str, atld_log: &str) {
    for (took, bound) in attaches(services, hw_of(atld_log)).unwrap_or_default() {
        crate::wait::record(APP_ATTACH, took, bound, None);
    }
}

impl Timer {
    /// The period in this run: AOSP's constant, or the scaled base x the run's multiplier. Err when a scaled period has no multiplier (no `hw timeouts` line): unknown, so judged.
    fn period_of(&self, hw: Option<HwTimeouts>) -> Result<Duration, String> {
        match self.period {
            Period::Fixed(d) => Ok(d),
            Period::Scaled(base) => hw
                .map(|h| Duration::from_millis(h.scale(base)))
                .ok_or_else(|| format!("{}: the atld log has no `hw timeouts` line", self.name)),
        }
    }
}

/// The run's multiplier from atld's `hw timeouts: xN (<source>)` line (atld main.rs `hw_multiplier`); the last such line. None when the log has none.
pub(crate) fn hw_of(atld_log: &str) -> Option<HwTimeouts> {
    atld_log
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("hw timeouts: x")?;
            HwTimeouts::parse_arg(rest.split(' ').next()?).ok()
        })
        .next_back()
}

/// The fire's wall stamp (ns since the epoch) from the line's `at=<s>.<ms>` (atl_diag::wall_stamp). None without one.
fn fire_wall_ns(line: &str) -> Option<i64> {
    let at = word(line, "at")?;
    let (s, ms) = at.split_once('.')?;
    Some(s.parse::<i64>().ok()? * 1_000_000_000 + ms.parse::<i64>().ok()? * 1_000_000)
}

/// The timer's budget over `[fire - period, fire]` on the samples' clock. Err: why it is unknown.
fn fired_budget(
    t: &Timer,
    line: &str,
    samples: Option<&Samples>,
    hw: Option<HwTimeouts>,
) -> Result<Budget, String> {
    let wall = match t.log {
        Log::Services => {
            fire_wall_ns(line).ok_or_else(|| format!("{}: fired line has no at= stamp", t.name))?
        }
        Log::App => line_stamp(line)
            .and_then(|ms| i64::try_from(ms).ok()?.checked_mul(1_000_000))
            .ok_or_else(|| format!("{}: fired line has no logcat stamp", t.name))?,
    };
    let period = t.period_of(hw)?;
    let to_ns = samples
        .and_then(|s| s.monotonic_of(wall))
        .ok_or_else(|| format!("{}: no gate scope samples", t.name))?;
    let period_ns = i64::try_from(period.as_nanos()).unwrap_or(i64::MAX);
    Ok(Budget {
        wait: t.name.to_owned(),
        bound: period,
        need: t.need.of(),
        span: Span {
            from_ns: to_ns - period_ns,
            to_ns,
        },
    })
}

/// A wall-clock span (ms, the logcat clock) on the samples' CLOCK_MONOTONIC, through [`Samples::monotonic_of`] as [`fired_budget`] maps its fire. None without samples or when an end falls outside them (no budget: judged).
pub(crate) fn wall_span(
    samples: Option<&Samples>,
    from_wall_ms: u64,
    to_wall_ms: u64,
) -> Option<Span> {
    let samples = samples?;
    let mono =
        |wall_ms: u64| samples.monotonic_of(i64::try_from(wall_ms).ok()?.checked_mul(1_000_000)?);
    let found = Span {
        from_ns: mono(from_wall_ms)?,
        to_ns: mono(to_wall_ms)?,
    };
    let covered = samples.span()?;
    (covered.from_ns <= found.from_ns && found.to_ns <= covered.to_ns).then_some(found)
}

/// A red run's verdict under the rule: Some(starved ruling) when it is undecided, None when the red stands. `faults`: the run's failing checks (not `not reached`). `services`: the services log.
/// - A fired product timer decides alone (a death or a late answer it caused follows from it): undecided only when every fired timer lost its margin.
/// - Else the run is undecided only when its one fault is a late declared wait whose budget the host took: a second failing check is no consequence of that wait, so the red stands.
pub(crate) fn red(run: &Run, faults: &[&Miss], services: &str) -> Option<Ruling> {
    red_on(run, faults, services, TIMERS)
}

/// [`red`] over the timer table `timers` ([`TIMERS`] in every gate; a test gives a measured `need` to a timer whose real one is unset).
pub(crate) fn red_on(
    run: &Run,
    faults: &[&Miss],
    services: &str,
    timers: &[Timer],
) -> Option<Ruling> {
    let services_fired = services
        .lines()
        .filter(|l| !run.subject.is_some_and(|s| l.contains(s)))
        .filter_map(|l| {
            let text = l.split_once("services: ")?.1;
            timers
                .iter()
                .find(|t| t.log == Log::Services && text.contains(t.fired))
                .map(|t| (t, l))
        });
    // app lines from the run's start to the log's end (Run has no end)
    let app_fired = run
        .app
        .lines()
        .filter(|l| line_stamp(l).is_some_and(|t| t >= run.from))
        .filter_map(|l| {
            timers
                .iter()
                .find(|t| t.log == Log::App && l.contains(t.fired))
                .map(|t| (t, l))
        });
    let fired: Vec<(&Timer, &str)> = services_fired.chain(app_fired).collect();
    if !fired.is_empty() {
        let mut verdict = None;
        for (t, line) in fired {
            let answer = match fired_budget(t, line, run.samples, run.hw) {
                Ok(b) => cpu(&b, run.samples),
                Err(e) => Ruling::unknown(e),
            };
            print_ruling(run.stage, "timer", None, &answer);
            // a judged or unknown timer refuses the excuse: the red stands
            answer.supply()?;
            verdict.get_or_insert(answer);
        }
        return verdict;
    }
    let [Miss::Late { name, why, budget }] = faults else {
        return None;
    };
    let Some(budget) = budget.clone() else {
        print_ruling(
            run.stage,
            "late",
            None,
            &Ruling::unknown(format!("{name}: no budget (a remote or undeclared wait)")),
        );
        return None;
    };
    let timed = Timed {
        sub: ("wait", Err(why.clone())),
        gpu: None,
        cpu: Some(budget),
        fakes: Fakes::Fail,
    };
    let (_, undecided) = apply(run, vec![timed]);
    undecided.into_iter().next().map(|(_, ruling, _)| ruling)
}

/// The gate's live samples through now: what [`red`] reads in the gate process (atl-host-load `live`).
pub(crate) fn live() -> Option<Samples> {
    atl_host_load::live(atl_host_load::monotonic_ns())
}

/// A row's red under the rule (rows judged on CPU only): prints the undecided verdict and returns exit 4 when [`red`] excuses `faults`; None when the red stands. The caller never passes
/// a run whose atld exited (a death is never excused).
pub(crate) fn judge_row(
    cmd: &str,
    faults: &[Miss],
    services: &str,
    atld_log: &str,
) -> Option<ExitCode> {
    judge_row_on(cmd, faults, "", services, atld_log, live().as_ref())
}

/// [`judge_row`] over the samples the caller read (app.rs reads them once per judge) and the app log `app`, whose `Log::App` timer lines from its start count as fired timers ([`red`]).
/// A caller passing `app` never passes a run whose app crashed, aborted or was killed: a fired timer decides alone.
pub(crate) fn judge_row_on(
    cmd: &str,
    faults: &[Miss],
    app: &str,
    services: &str,
    atld_log: &str,
    samples: Option<&Samples>,
) -> Option<ExitCode> {
    let faults: Vec<&Miss> = faults.iter().collect();
    let run = Run {
        app,
        hw: hw_of(atld_log),
        ..Run::cpu(cmd, samples)
    };
    let ruling = red(&run, &faults, services)?;
    Some(undecided(cmd, cmd, &ruling))
}

/// Prints the undecided verdict: the human line `<cmd>: undecided <stage>: <ruling>` and the machine `starvation-verdict:` line the gate's parent reads (check_gates.rs). Returns exit 4.
/// `starved`: a ruling with a supply, as [`red`] and [`apply`] return.
pub(crate) fn undecided(cmd: &str, stage: &str, starved: &Ruling) -> ExitCode {
    println!(
        "{cmd}: {}{stage}: {starved}",
        crate::verdict::UNDECIDED_WORD
    );
    println!(
        "{VERDICT_PREFIX}{}",
        serde_json::to_string(starved).expect("a ruling serializes")
    );
    ExitCode::from(crate::verdict::UNDECIDED_EXIT)
}

/// Synthetic gate samples for the rule's tests, here and in the gates that route a timed check to it.
#[cfg(test)]
pub(crate) mod samples {
    use atl_host_load::{GateReading, Sample, Samples};

    pub(crate) const S: i64 = 1_000_000_000;

    /// Samples every 0.5 s over 0..2 s; each interval the gate stalls `stall_ms` and runs `own_ms`, with `busy_ms` busy CPU on its set. Wall 1000 s at mono 0.
    pub(crate) fn load(stall_ms: u64, own_ms: u64, busy_ms: u64) -> Samples {
        load_for(4, stall_ms, own_ms, busy_ms)
    }

    /// [`load`] over 0..`intervals` x 0.5 s.
    pub(crate) fn load_for(intervals: u64, stall_ms: u64, own_ms: u64, busy_ms: u64) -> Samples {
        Samples(
            (0..=intervals)
                .map(|i| Sample {
                    at_ns: i as i64 * S / 2,
                    wall_ns: 1000 * S + i as i64 * S / 2,
                    gate: Some(GateReading {
                        stall_us: i * stall_ms * 1000,
                        usage_us: i * own_ms * 1000,
                    }),
                    busy_us: Some(i * busy_ms * 1000),
                    ..Default::default()
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_host_load::{GateReading, Sample};
    use xtask::harness::Judgement;

    /// The start timer as the table has it, with a learned need of 1 s (a test cannot install the ledger).
    fn start_timer_learned() -> [Timer; 1] {
        let real = TIMERS
            .iter()
            .find(|t| t.name == "process start 10s")
            .expect("the start timer row");
        [Timer {
            name: real.name,
            fired: real.fired,
            period: Period::Scaled(PROC_START_TIMEOUT_BASE_MS),
            need: Need::Fixed(Duration::from_secs(1)),
            log: real.log,
        }]
    }

    /// A no-resume run (no fault, run_apk `excusable`) whose start timer fired at 11 s over 0..12 s of samples (x1: span [1 s, 11 s]). Starved (stall 490 of each 500 ms: 200 ms left < need
    /// 1 s): undecided. Quiet: judged. Need unset (the ledger has not learned it, the real row in a test): judged on the starved host too.
    #[test]
    fn a_start_timeout_on_a_starved_host_is_undecided() {
        let services =
            "1011.000 I services: process p (pid 9) failed to attach: start timeout at=1011.000\n";
        let atld = "atld: hw timeouts: x1 (default)\n";
        let run_on = |samples| Run {
            hw: hw_of(atld),
            ..Run::cpu("drive-tap", Some(samples))
        };
        let starved = samples::load_for(24, 490, 5, 500);
        let ruling = red_on(&run_on(&starved), &[], services, &start_timer_learned())
            .expect("a starved start timeout is undecided");
        assert_eq!(ruling.judgement, Judgement::Starved(Supply::Cpu));
        let quiet = samples::load_for(24, 0, 5, 500);
        assert_eq!(
            red_on(&run_on(&quiet), &[], services, &start_timer_learned()),
            None
        );
        assert_eq!(red(&run_on(&starved), &[], services), None);
    }

    /// An attach line is a sample of the start timer's need: took as logged, bound = the scaled period; no multiplier, no record.
    #[test]
    fn an_attach_line_records_the_start_wait() {
        let services = "1001.000 I services: process p (pid 9) attached took=812 at=1001.000\n1001.100 I services: ready\n";
        let x2 = HwTimeouts::parse_arg("2").ok();
        assert_eq!(
            attaches(services, x2),
            Some(vec![(Duration::from_millis(812), Duration::from_secs(20))])
        );
        assert_eq!(attaches(services, None), None);
    }

    /// A paint line at `at` s covering `ms` with longest render `max_us`.
    fn paint(at: &str, ms: u64, max_us: u64) -> String {
        format!("{at}  INFO atl-platform-ui: paint ms={ms} render_us=1/{max_us}\n")
    }

    fn timed(ok: bool, fakes: Fakes, span: Option<(u64, u64)>) -> Timed {
        let r = if ok {
            Ok("x".to_owned())
        } else {
            Err("x".to_owned())
        };
        Timed {
            sub: ("s", r),
            gpu: Some(Render {
                limit_us: 100_000.0,
                limit: "bound 100 ms".to_owned(),
                span,
            }),
            cpu: None,
            fakes,
        }
    }

    fn window(app: &str) -> Run<'_> {
        Run {
            stage: "stage",
            app,
            from: 0,
            samples: None,
            hw: None,
            subject: None,
        }
    }

    /// A paint line covers `[stamp - ms, stamp]`: over the span 10.000..12.000 s, a line at 13.000 s with ms=3000 (10..13 s) and one at 10.500 s with ms=1000 count, their max 900 us; lines at 9.000 s
    /// (ms=1000: 8..9 s) and 15.000 s (ms=2000: 13..15 s) do not. No covering line: None.
    #[test]
    fn a_paint_line_counts_where_its_span_covers() {
        let app = [
            paint("9.000", 1000, 5000),
            paint("10.500", 1000, 700),
            paint("13.000", 3000, 900),
            paint("15.000", 2000, 8000),
        ]
        .concat();
        assert_eq!(render_max_us(&app, (10_000, 12_000)), Some(900));
        assert_eq!(
            render_max_us(&paint("9.000", 1000, 5000), (10_000, 12_000)),
            None
        );
    }

    /// Median and max after the marker at 2 s: the 1.000 s startup line (3 s render) does not count; 4 lines 50/150/150/400 ms -> lower median 150 ms, max 400 ms.
    #[test]
    fn host_render_skips_startup() {
        let app = [
            paint("1.000", 1000, 3_000_000),
            paint("3.000", 1000, 50_000),
            paint("4.000", 1000, 150_000),
            paint("5.000", 1000, 150_000),
            paint("6.000", 1000, 400_000),
        ]
        .concat();
        assert_eq!(host_render_us(&app, 2_000), Some((150_000, 400_000, 4)));
        assert_eq!(host_render_us("", 0), None);
    }

    /// Bound 100 ms, phase 3..5 s. Unjudged only when the median after the marker AND a render covering the phase both exceed it: a spike in the phase with a fast median (a healthy host's
    /// hiccup), or a slow median with fast phase renders, stay judged; 100 ms exactly is not over. Fakes::Fail keeps a pass judged even when starved; Fakes::Both does not; no span: judged.
    #[test]
    fn unjudged_only_when_the_host_and_the_phase_are_starved() {
        let starved_app = [
            paint("3.000", 1000, 300_000),
            paint("4.000", 1000, 300_000),
            paint("5.000", 1000, 300_000),
        ]
        .concat();
        let spike = [
            paint("3.000", 1000, 10_000),
            paint("4.000", 1000, 300_000),
            paint("5.000", 1000, 10_000),
            paint("8.000", 1000, 10_000),
        ]
        .concat();
        let slow_elsewhere = [
            paint("2.000", 500, 10_000),
            paint("5.000", 3000, 90_000),
            paint("8.000", 1000, 300_000),
            paint("9.000", 1000, 300_000),
            paint("10.000", 1000, 300_000),
        ]
        .concat();
        let exact = [paint("3.000", 1000, 100_000), paint("4.000", 1000, 100_000)].concat();
        let phase = Some((3_000, 5_000));
        let run = |app: &str, t| apply(&window(app), vec![t]);
        let (j, u) = run(&starved_app, timed(false, Fakes::Fail, phase));
        assert!(j.is_empty());
        assert_eq!(
            u[0].1,
            Ruling::starved(
                Supply::Gpu,
                "window render median 300 ms, max 300 ms in the phase > bound 100 ms"
            )
        );
        for app in [&spike, &slow_elsewhere, &exact] {
            assert_eq!(
                run(app, timed(false, Fakes::Fail, phase)).1.len(),
                0,
                "{app}"
            );
        }
        assert_eq!(
            run(&starved_app, timed(true, Fakes::Fail, phase)).1.len(),
            0
        );
        assert_eq!(
            run(&starved_app, timed(true, Fakes::Both, phase)).1.len(),
            1
        );
        assert_eq!(
            run(&starved_app, timed(false, Fakes::Both, None)).1.len(),
            0
        );
    }

    use samples::{S, load};

    fn budget(need_ms: Option<u64>) -> Budget {
        Budget {
            wait: "event".to_owned(),
            bound: Duration::from_millis(1000),
            need: need_ms.map(Duration::from_millis),
            span: Span {
                from_ns: S / 2,
                to_ns: 3 * S / 2,
            },
        }
    }

    /// Bound 1 s, need 100 ms, span 0.5..1.5 s (two 0.5 s intervals). Stall 480 ms per interval with foreign >= own: stalled 960 ms, 40 ms left < 100 ms: starved.
    /// Stall 400 ms per interval: 200 ms left >= need: judged. Exactly need left (450 ms per interval: 100 ms) is not less: judged. Need unset: judged whatever the stall.
    /// A runaway (own CPU over foreign) counts no stall: judged. No samples, or samples short of the span: unknown.
    #[test]
    fn a_late_wait_is_starved_only_when_the_host_took_its_margin() {
        let starved = cpu(&budget(Some(100)), Some(&load(480, 5, 500)));
        assert_eq!(
            starved,
            Ruling::starved(
                Supply::Cpu,
                "event took 1000 ms bound 1000 ms need 100 ms stalled 960 ms"
            )
        );
        let judged = |b: Budget, s: Option<&Samples>| cpu(&b, s).judgement;
        assert_eq!(
            judged(budget(Some(100)), Some(&load(400, 5, 500))),
            Judgement::Judged
        );
        assert_eq!(
            judged(budget(Some(100)), Some(&load(450, 5, 500))),
            Judgement::Judged
        );
        assert_eq!(
            judged(budget(Some(100)), Some(&load(480, 400, 500))),
            Judgement::Judged
        );
        let unset = cpu(&budget(None), Some(&load(480, 5, 500)));
        assert_eq!(unset.judgement, Judgement::Judged);
        assert!(unset.text.contains("need unset"), "{}", unset.text);
        assert_eq!(judged(budget(Some(100)), None), Judgement::Unknown);
        let short = Samples(load(480, 5, 500).0[..2].to_vec());
        assert_eq!(judged(budget(Some(100)), Some(&short)), Judgement::Unknown);
    }

    /// Two samples at the span's ends: the gate's stall rises by `stall_ms` over it, its own CPU not at all, the host busy the whole span (foreign >= own: the stall counts).
    fn over(span: Span, stall_ms: u64) -> Samples {
        let sample = |ns: i64, stall_us: u64, busy_us: u64| Sample {
            at_ns: ns,
            wall_ns: 1000 * S + ns,
            gate: Some(GateReading {
                stall_us,
                usage_us: 0,
            }),
            busy_us: Some(busy_us),
            ..Default::default()
        };
        let busy_us = u64::try_from(span.to_ns - span.from_ns).expect("a span runs forward") / 1000;
        Samples(vec![
            sample(span.from_ns, 0, 0),
            sample(span.to_ns, stall_ms * 1000, busy_us),
        ])
    }

    /// S4 run 5's measured span: 533 ms, need 483 (a quiet run's took), bound 488. A 15 ms stall leaves 518 ms of the span unexplained, over the need: judged. A 60 ms stall leaves 473 < 483: starved.
    #[test]
    fn a_measured_span_is_excused_only_by_a_stall_that_explains_it() {
        let span = Span {
            from_ns: S / 2,
            to_ns: S / 2 + 533_000_000,
        };
        let budget = Budget {
            wait: "composer-frame-loop".to_owned(),
            bound: Duration::from_millis(488),
            need: Some(Duration::from_millis(483)),
            span,
        };
        assert_eq!(
            cpu(&budget, Some(&over(span, 15))).judgement,
            Judgement::Judged
        );
        let starved = cpu(&budget, Some(&over(span, 60)));
        assert_eq!(starved.judgement, Judgement::Starved(Supply::Cpu));
        assert!(starved.text.contains("took 533 ms"), "{}", starved.text);
    }

    /// The overrun clause: a span inside its bound (700 ms of bound 1 s) is judged on a starved host, where 680 of its 700 ms stalled leaves 20 ms < need 100 ms.
    /// Starved there was the old rule's false excuse: the host's stall cannot make an on-time span late.
    #[test]
    fn a_span_inside_its_bound_is_judged_on_a_starved_host() {
        let inside = Span {
            from_ns: S / 2,
            to_ns: S / 2 + 700_000_000,
        };
        let b = Budget {
            span: inside,
            ..budget(Some(100))
        };
        assert_eq!(
            cpu(&b, Some(&over(inside, 680))).judgement,
            Judgement::Judged
        );
    }

    /// The overrun clause reaches a span exactly its bound (`>=`): a declared wait's or fired timer's span is its bound by construction, so it is starved as before.
    /// 960 of its 1000 ms stalled leaves 40 ms < need 100 ms.
    #[test]
    fn a_span_exactly_its_bound_is_starved_on_a_starved_host() {
        let exact = Span {
            from_ns: S / 2,
            to_ns: S / 2 + 1_000_000_000,
        };
        let b = Budget {
            span: exact,
            ..budget(Some(100))
        };
        assert_eq!(
            cpu(&b, Some(&over(exact, 960))).judgement,
            Judgement::Starved(Supply::Cpu)
        );
    }

    /// The overrun clause for a span past its bound (1200 ms of bound 1 s): 1150 of its 1200 ms stalled leaves 50 ms < need 100 ms -> starved.
    #[test]
    fn a_span_that_ran_out_its_bound_is_starved_on_a_starved_host() {
        let out = Span {
            from_ns: S / 2,
            to_ns: S / 2 + 1_200_000_000,
        };
        let b = Budget {
            span: out,
            ..budget(Some(100))
        };
        assert_eq!(
            cpu(&b, Some(&over(out, 1150))).judgement,
            Judgement::Starved(Supply::Cpu)
        );
    }

    fn late(budget: Option<Budget>) -> Miss {
        Miss::Late {
            name: "event".to_owned(),
            why: "no event within 1s".to_owned(),
            budget,
        }
    }

    /// One fault, a late wait whose budget the host took: undecided. A second fault, a death, a late wait without a budget (remote): the red stands.
    #[test]
    fn a_red_is_undecided_only_when_its_one_fault_is_a_starved_late_wait() {
        let samples = load(480, 5, 500);
        let run = Run::cpu("host-load", Some(&samples));
        let starved = late(Some(budget(Some(100))));
        assert_eq!(
            red(&run, &[&starved], ""),
            Some(Ruling::starved(
                Supply::Cpu,
                "event took 1000 ms bound 1000 ms need 100 ms stalled 960 ms"
            ))
        );
        let wrong = Miss::Wrong("picture differs".to_owned());
        assert_eq!(red(&run, &[&starved, &wrong], ""), None);
        let died = Miss::Exited {
            name: "event".to_owned(),
            status: "signal: 6".to_owned(),
        };
        assert_eq!(red(&run, &[&died], ""), None);
        assert_eq!(red(&run, &[&late(None)], ""), None);
        assert_eq!(red(&run, &[], ""), None);
    }

    /// A fired timer decides the red alone. The 1 s kill timer fired at wall 1001.5 s = mono 1.5 s, over 0.5..1.5 s: stalled 980 ms of its 1 s, 20 ms left < need 25 ms: undecided, naming the timer, even with a
    /// wrong check beside it (the kill caused it). On a quiet host (stall 10 ms per interval) it is judged and the red stands. Without `at=`: unknown, the red stands.
    #[test]
    fn a_fired_timer_is_judged_over_its_own_period() {
        let fired = "1001.600 I services: remove task 7: no destroy within 1s at=1001.500\n";
        let wrong = Miss::Wrong("ended: the process outlived the close".to_owned());
        let starved = load(490, 5, 500);
        assert_eq!(
            red(&Run::cpu("capture", Some(&starved)), &[&wrong], fired),
            Some(Ruling::starved(
                Supply::Cpu,
                "removeTask kill 1s took 1000 ms bound 1000 ms need 25 ms stalled 980 ms"
            ))
        );
        let quiet = load(10, 5, 500);
        assert_eq!(
            red(&Run::cpu("capture", Some(&quiet)), &[&wrong], fired),
            None
        );
        let unstamped = "1001.600 I services: remove task 7: no destroy within 1s\n";
        assert_eq!(
            red(&Run::cpu("capture", Some(&starved)), &[&wrong], unstamped),
            None
        );
    }

    /// `at=` is atl_diag::wall_stamp's `<s>.<ms>`.
    #[test]
    fn fire_stamp_reads_wall_ms() {
        assert_eq!(
            fire_wall_ns("services: x at=1001.050"),
            Some(1001 * S + 50_000_000)
        );
        assert_eq!(fire_wall_ns("services: x"), None);
    }

    /// The last `hw timeouts: xN` line of atld's log; none without one.
    #[test]
    fn the_multiplier_is_the_last_hw_timeouts_line() {
        assert_eq!(
            hw_of("atld: hw timeouts: x2 (host file)\n"),
            HwTimeouts::parse_arg("2").ok()
        );
        assert_eq!(
            hw_of("atld: hw timeouts: x3 (host file)\natld: hw timeouts: x1 (default)\n"),
            Some(HwTimeouts::default())
        );
        assert_eq!(hw_of("atld: started\n"), None);
    }

    /// A scaled period is the base x the run's multiplier; the kill timer (AOSP's constant) needs none. A scaled period without the multiplier is unknown.
    #[test]
    fn scaled_timers_take_the_runs_multiplier() {
        let samples = load(0, 0, 0);
        let row = |name: &str| TIMERS.iter().find(|t| t.name == name).expect("a table row");
        let start =
            "1001.600 I services: process p (pid 9) failed to attach: start timeout at=1001.500";
        let x2 = HwTimeouts::parse_arg("2").ok();
        let b = fired_budget(row("process start 10s"), start, Some(&samples), x2)
            .expect("stamped line, multiplier known");
        assert_eq!(b.bound, Duration::from_secs(20));
        assert_eq!(b.span.to_ns - b.span.from_ns, 20 * S);
        assert!(fired_budget(row("process start 10s"), start, Some(&samples), None).is_err());
        let kill = "1001.600 I services: remove task 7: no destroy within 1s at=1001.500";
        let b = fired_budget(row("removeTask kill 1s"), kill, Some(&samples), None)
            .expect("the fixed period needs no multiplier");
        assert_eq!(b.bound, Duration::from_secs(1));
    }

    /// The gate's own timer line is no fired timer of its run. The other task's line lies outside the samples (unknown, judged), so only the exclusion lets the starved line decide.
    #[test]
    fn the_gates_own_timer_line_is_no_fired_timer_of_its_run() {
        let starved = load(490, 5, 500);
        let services = "1001.600 I services: remove task 1: no destroy within 1s at=1001.500\n1002.100 I services: remove task 2: no destroy within 1s at=1002.050\n";
        let wrong = Miss::Wrong("ended: killed by the timeout".to_owned());
        assert_eq!(
            red(&Run::cpu("capture", Some(&starved)), &[&wrong], services),
            None
        );
        let own = Run {
            subject: Some("remove task 2: no destroy within "),
            ..Run::cpu("capture", Some(&starved))
        };
        assert_eq!(
            red(&own, &[&wrong], services),
            Some(Ruling::starved(
                Supply::Cpu,
                "removeTask kill 1s took 1000 ms bound 1000 ms need 25 ms stalled 980 ms"
            ))
        );
    }

    /// An app-log timer's fire is the line's logcat stamp: wall 1001 s -> mono 1 s, span [0, 1 s].
    #[test]
    fn an_app_timer_line_spans_the_second_before_it() {
        let t = Timer {
            name: "app timer",
            fired: crate::window::UNSERVED_WAIT,
            period: Period::Fixed(Duration::from_secs(1)),
            need: Need::Fixed(Duration::from_millis(100)),
            log: Log::App,
        };
        let line = format!(
            "{} 1 2 I ServiceManager: Waited one second for x",
            crate::window::stamp_text(1_001_000)
        );
        let starved = load(490, 5, 500);
        let b = fired_budget(&t, &line, Some(&starved), None).expect("a stamped app line");
        assert_eq!((b.span.from_ns, b.span.to_ns), (0, S));
        assert!(cpu(&b, Some(&starved)).supply().is_some());
        let quiet = load(0, 5, 500);
        let b = fired_budget(&t, &line, Some(&quiet), None).expect("a stamped app line");
        assert_eq!(cpu(&b, Some(&quiet)).supply(), None);
    }

    /// A binder wait line in the app log decides alone: its need is unset, so the timer is judged and the red stands although the one late wait alone is starved.
    #[test]
    fn a_binder_wait_line_rules_the_red_alone() {
        let starved = load(490, 5, 500);
        let late = Miss::Late {
            name: "w".to_owned(),
            why: "w late".to_owned(),
            budget: Some(Budget {
                wait: "w".to_owned(),
                bound: Duration::from_secs(1),
                need: Some(Duration::from_millis(100)),
                span: Span {
                    from_ns: 0,
                    to_ns: S,
                },
            }),
        };
        let quiet_app = Run {
            app: "",
            ..Run::cpu("window", Some(&starved))
        };
        assert!(
            red(&quiet_app, &[&late], "").is_some(),
            "the late wait alone is starved"
        );
        let app = format!(
            "{} 1 2 I ServiceManager: Waited one second for android.os.IFoo\n",
            crate::window::stamp_text(1_001_000)
        );
        let run = Run {
            app: &app,
            from: 0,
            ..Run::cpu("window", Some(&starved))
        };
        assert_eq!(red(&run, &[&late], ""), None);
    }

    /// Every row's text is in the product's own log call, so a reworded line fails here instead of never matching.
    #[test]
    fn table_texts_are_the_products() {
        let sources = [
            include_str!("../../crates/atl-services/src/activity.rs"),
            include_str!("../../crates/atl-services/src/active_services.rs"),
            include_str!("../../crates/atl-services/src/broadcasts_am.rs"),
        ];
        // comments and the sources' own tests are no log call
        let logs = |text: &str| {
            sources
                .iter()
                .filter_map(|s| s.split("\n#[cfg(test)]\nmod ").next())
                .flat_map(str::lines)
                .any(|l| !l.trim_start().starts_with("//") && l.contains(text))
        };
        assert!(logs(ATTACHED), "no product source logs `{ATTACHED}`");
        // an app-log timer's line is libbinder's, not atl-services'
        for t in TIMERS.iter().filter(|t| t.log == Log::Services) {
            assert!(
                logs(t.fired),
                "{}: no product source logs `{}`",
                t.name,
                t.fired
            );
        }
    }

    /// The table's text against lines the product printed (testdata/timers/services.log, copied from runs): a stamped kill line and an unstamped start-timeout line. No run has printed the cold-start abandon line.
    #[test]
    fn table_texts_match_lines_the_product_printed() {
        let log = include_str!("../testdata/timers/services.log");
        for name in ["removeTask kill 1s", "process start 10s"] {
            let t = TIMERS.iter().find(|t| t.name == name).expect("a table row");
            assert!(
                log.lines().any(|l| l.contains(t.fired)),
                "{name}: no product line"
            );
        }
        let kill = log
            .lines()
            .find(|l| l.contains(": no destroy within "))
            .expect("the kill line");
        assert!(
            fire_wall_ns(kill).is_some(),
            "the stamped kill line parses: {kill}"
        );
    }
}
