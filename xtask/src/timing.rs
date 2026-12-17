// SPDX-License-Identifier: AGPL-3.0-or-later
//! Wall time per step of a multi-step command (`check` steps, `land` stages): shown on each step's own line and as a closing table, so a build or check optimisation is chosen by measured share, not by guess.
//! [`phase`] is the finer clock of one process (the drive-tap gate): exclusive time per named phase, the cargo lock waits inside each, and [`report`] of both.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Steps the `critical:` line names.
const CRITICAL: usize = 3;

/// A duration as `<s>.<tenths>s`: tenths, since steps run from milliseconds to many minutes and the table ranks them, not profiles them.
pub fn secs(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

/// CPU time (user + system) of this process and of every ended descendant its parents waited for: `/proc/self/stat` utime + stime + cutime + cstime (proc_pid_stat(5)). Not counted: a process still running, or one reaped by another than its parent chain (a user systemd unit, a daemon).
pub fn cpu_used() -> Duration {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    cpu_of_stat(&stat, rustix::param::clock_ticks_per_second())
}

/// Zero for an unreadable record: the time is a report, never a verdict.
fn cpu_of_stat(stat: &str, ticks_per_second: u64) -> Duration {
    // comm (field 2) may hold spaces and parentheses: fields count from its last one
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return Duration::ZERO;
    };
    // fields 14..=17; `rest` starts at field 3
    let ticks: u64 = rest
        .split_whitespace()
        .skip(14 - 3)
        .take(4)
        .filter_map(|f| f.parse::<u64>().ok())
        .sum();
    Duration::from_secs_f64(ticks as f64 / ticks_per_second as f64)
}

/// Name prefix of the transient scope a check run lives in (`atl-check-<pid>.scope`, [`enter_check_scope`]).
pub const CHECK_UNIT_PREFIX: &str = "atl-check-";

fn is_check_scope_name(name: &str) -> bool {
    name.starts_with(CHECK_UNIT_PREFIX) && name.ends_with(".scope")
}

/// The cgroup v2 path of `/proc/self/cgroup` text (`0::/a/b`); `/` for the root.
fn cgroup_v2_path(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.strip_prefix("0::"))
}

/// This process's cgroup dir when it is a check scope; None in any other (a job's, the session's, the root).
fn own_check_scope() -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let dir = Path::new("/sys/fs/cgroup").join(cgroup_v2_path(&text)?.trim_start_matches('/'));
    let name = dir.file_name()?.to_str()?;
    is_check_scope_name(name).then_some(dir)
}

/// `usage_usec` (us) of a cgroup's `cpu.stat`: the CPU of everything in it, exited tasks included, since the cgroup was made.
fn usage_usec_of(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
}

/// `check` runs as the main process of its own transient scope (systemd-run --scope keeps the pid): the scope holds this run's processes and no other job's.
/// Returns only when it cannot: the note says why, and the run keeps the rusage measure. A probe first, because exec replaces this process.
#[expect(
    clippy::disallowed_methods,
    reason = "systemd-run moves this xtask driver into the check scope and the exec replaces only the driver, which runs no sandboxed app (clippy.toml); the same exception as atl-host-load scope.rs"
)]
pub fn enter_check_scope() {
    use std::os::unix::process::CommandExt as _;
    if own_check_scope().is_some() {
        return;
    }
    let probe = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
        .output();
    if !probe.is_ok_and(|o| o.status.success()) {
        eprintln!("check: no scope (systemd-run --user --scope failed): cpu from rusage");
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("check: no scope ({e}): cpu from rusage");
            return;
        }
    };
    let unit = format!("{CHECK_UNIT_PREFIX}{}", std::process::id());
    let err = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--unit={unit}"))
        .arg("--")
        .arg(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    eprintln!("check: no scope ({err}): cpu from rusage");
}

/// Which counter a step's CPU is read from, for the run's first line.
pub fn cpu_source() -> String {
    match own_check_scope() {
        Some(dir) => format!(
            "scope {}",
            dir.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
        ),
        None => "rusage (not in a check scope)".to_owned(),
    }
}

/// One reading of a step's CPU counter: the check scope's `usage_usec` (us), or this process's rusage when there is no scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reading {
    Scope(u64),
    Rusage(Duration),
}

/// A step's CPU between two readings. Scope: its delta, plus `rows` (the managed rows' CPU; their scopes sit outside the check scope).
/// Rusage: its delta alone, since rusage already holds the rows it reaped. Mismatched readings: zero, a report never a verdict.
fn cpu_between(start: Reading, end: Reading, rows: Duration) -> Duration {
    match (start, end) {
        (Reading::Scope(a), Reading::Scope(b)) => Duration::from_micros(b.saturating_sub(a)) + rows,
        (Reading::Rusage(a), Reading::Rusage(b)) => b.saturating_sub(a),
        _ => Duration::ZERO,
    }
}

fn read(scope: Option<&Path>) -> Reading {
    scope
        .and_then(|dir| std::fs::read_to_string(dir.join("cpu.stat")).ok())
        .and_then(|stat| usage_usec_of(&stat))
        .map_or_else(|| Reading::Rusage(cpu_used()), Reading::Scope)
}

/// A step's CPU: the check scope's counter when this process is in one, else rusage ([`cpu_used`]).
pub struct CpuMeter {
    scope: Option<PathBuf>,
    start: Reading,
}

impl CpuMeter {
    pub fn start() -> Self {
        let scope = own_check_scope();
        let start = read(scope.as_deref());
        CpuMeter { scope, start }
    }

    /// The CPU since [`CpuMeter::start`], with `rows` (the managed rows the step ran) added in scope mode.
    pub fn stop(&self, rows: Duration) -> Duration {
        cpu_between(self.start, read(self.scope.as_deref()), rows)
    }
}

/// CPU of the managed rows this process ran (a row's workload-leaf counter, `Record.cpu_usec`). Their scopes sit outside the check scope, so a step adds them.
static ROW_CPU_NANOS: AtomicU64 = AtomicU64::new(0);

pub fn note_row_cpu(cpu: Duration) {
    let nanos = u64::try_from(cpu.as_nanos()).unwrap_or(u64::MAX);
    ROW_CPU_NANOS.fetch_add(nanos, Ordering::Relaxed);
}

pub fn row_cpu_so_far() -> Duration {
    Duration::from_nanos(ROW_CPU_NANOS.load(Ordering::Relaxed))
}

/// Pool grants that queued: how many, and their total queue time (enqueue -> grant, build_pool.rs). Summed per grant, so overlapping grants add up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolWaits {
    pub count: u32,
    pub total: Duration,
}

impl PoolWaits {
    /// The grants recorded after `earlier` was read from the same tally.
    pub fn since(self, earlier: PoolWaits) -> PoolWaits {
        PoolWaits {
            count: self.count - earlier.count,
            total: self.total - earlier.total,
        }
    }
}

impl std::ops::Add for PoolWaits {
    type Output = PoolWaits;

    fn add(self, other: PoolWaits) -> PoolWaits {
        PoolWaits {
            count: self.count + other.count,
            total: self.total + other.total,
        }
    }
}

impl std::iter::Sum for PoolWaits {
    fn sum<I: Iterator<Item = PoolWaits>>(iter: I) -> PoolWaits {
        iter.fold(PoolWaits::default(), |a, w| a + w)
    }
}

/// One step: its wall time, the pool grants it queued (build_pool.rs), its CPU time when measured.
struct Step {
    name: String,
    took: Duration,
    wait: Option<PoolWaits>,
    cpu: Option<Duration>,
}

impl Step {
    /// Cores at work on average: CPU time over wall time.
    fn cores(&self, cpu: Duration) -> f64 {
        if self.took.is_zero() {
            return 0.0;
        }
        cpu.as_secs_f64() / self.took.as_secs_f64()
    }
}

/// The steps in run order.
#[derive(Default)]
pub struct Timings(Vec<Step>);

impl Timings {
    pub fn push(&mut self, step: &str, took: Duration) {
        self.0.push(Step {
            name: step.to_owned(),
            took,
            wait: None,
            cpu: None,
        });
    }

    /// A step that made `wait` in pool grants while running `took`, its processes using `cpu`.
    pub fn push_step(&mut self, step: &str, took: Duration, wait: PoolWaits, cpu: Duration) {
        self.0.push(Step {
            name: step.to_owned(),
            took,
            wait: Some(wait),
            cpu: Some(cpu),
        });
    }

    /// `critical: ` and the three longest steps: wall, CPU, cores, pool wait. A long step at few cores is the machine left idle.
    pub fn critical(&self) -> String {
        let mut rows: Vec<&Step> = self.0.iter().collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.took));
        let shown: Vec<String> = rows
            .iter()
            .take(CRITICAL)
            .map(|r| {
                let mut text = format!("{} {}", r.name, secs(r.took));
                if let Some(cpu) = r.cpu {
                    text.push_str(&format!(" (cpu {}, {:.1} cores)", secs(cpu), r.cores(cpu)));
                }
                if let Some(w) = r.wait.filter(|w| !w.total.is_zero()) {
                    text.push_str(&format!(" wait {}", secs(w.total)));
                }
                text
            })
            .collect();
        format!("critical: {}", shown.join(", "))
    }

    /// `<cmd> times:` then one row per step, longest first (ties keep run order): name, seconds, share of the total; then the total.
    /// With CPU recorded: the step's CPU seconds and its cores at work.
    /// With pool waits recorded: a `wait` column (the step's queue time) and a `pool waits: <n>, <s>` line (grants queued, their queue time).
    /// A class step's clock starts at its grant (check.rs), so its wait is outside its seconds; gates and test hold grants inside their work, so their seconds include it.
    pub fn table(&self, cmd: &str) -> String {
        let total: Duration = self.0.iter().map(|r| r.took).sum();
        let pooled = self.0.iter().any(|r| r.wait.is_some());
        let mut rows: Vec<&Step> = self.0.iter().collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.took));
        let width = rows
            .iter()
            .map(|r| r.name.len())
            .max()
            .unwrap_or(0)
            .max("total".len());
        let mut out = format!("{cmd} times:\n");
        for step in rows {
            let Step { name, took, .. } = step;
            let share = if total.is_zero() {
                0.0
            } else {
                100.0 * took.as_secs_f64() / total.as_secs_f64()
            };
            out.push_str(&format!(
                "  {name:<width$} {:>8} {share:>5.1}%",
                secs(*took)
            ));
            if let Some(cpu) = step.cpu {
                out.push_str(&format!(
                    " cpu {:>8} {:>4.1} cores",
                    secs(cpu),
                    step.cores(cpu)
                ));
            }
            if let Some(w) = step.wait.filter(|w| !w.total.is_zero()) {
                out.push_str(&format!(" wait {}", secs(w.total)));
            }
            out.push('\n');
        }
        out.push_str(&format!("  {:<width$} {:>8}\n", "total", secs(total)));
        if pooled {
            let waits: PoolWaits = self.0.iter().filter_map(|r| r.wait).sum();
            out.push_str(&format!(
                "{cmd} pool waits: {}, {}\n",
                waits.count,
                secs(waits.total)
            ));
        }
        out
    }
}

/// The open phases of this process, and each phase name's totals.
struct Clock {
    frames: Vec<Frame>,
    rows: BTreeMap<String, Row>,
    waits: BTreeMap<String, Wait>,
}

struct Frame {
    name: String,
    started: Instant,
    /// Time of the phases nested in this one, closed or added.
    nested: Duration,
}

#[derive(Default)]
struct Row {
    /// Time not inside a nested phase: the rows sum to the outermost phase's wall time.
    exclusive: Duration,
    /// Time including nested phases: overlaps other rows when `composite`.
    inclusive: Duration,
    count: u32,
    composite: bool,
    /// Lock waits that ended inside this phase (part of its exclusive time).
    waited: Duration,
}

#[derive(Default)]
struct Wait {
    count: u32,
    total: Duration,
    longest: Duration,
    /// The holder named by the last announced wait on this lock.
    holder: Option<String>,
}

impl Clock {
    const fn new() -> Self {
        Clock {
            frames: Vec::new(),
            rows: BTreeMap::new(),
            waits: BTreeMap::new(),
        }
    }

    fn enter(&mut self, name: &str, at: Instant) {
        self.frames.push(Frame {
            name: name.to_owned(),
            started: at,
            nested: Duration::ZERO,
        });
    }

    fn exit(&mut self, at: Instant) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        let took = at.saturating_duration_since(frame.started);
        let row = self.rows.entry(frame.name).or_default();
        row.exclusive += took.saturating_sub(frame.nested);
        row.inclusive += took;
        row.count += 1;
        row.composite |= !frame.nested.is_zero();
        if let Some(parent) = self.frames.last_mut() {
            parent.nested += took;
        }
    }

    /// An interval of `took` inside the open phase, for a span no call wraps: boot and watch of a run, measured between two marks.
    fn add(&mut self, name: &str, took: Duration) {
        let row = self.rows.entry(name.to_owned()).or_default();
        row.exclusive += took;
        row.inclusive += took;
        row.count += 1;
        if let Some(parent) = self.frames.last_mut() {
            parent.nested += took;
        }
    }

    fn wait(&mut self, what: &str, took: Duration, holder: Option<String>) {
        let wait = self.waits.entry(what.to_owned()).or_default();
        wait.count += 1;
        wait.total += took;
        wait.longest = wait.longest.max(took);
        if holder.is_some() {
            wait.holder = holder;
        }
        if let Some(frame) = self.frames.last() {
            self.rows.entry(frame.name.clone()).or_default().waited += took;
        }
    }

    fn render(&self, cmd: &str) -> String {
        let mut table = Timings::default();
        for (name, row) in &self.rows {
            let mut label = format!("{name} (x{}", row.count);
            if !row.waited.is_zero() {
                label.push_str(&format!(", lock wait {}", secs(row.waited)));
            }
            label.push(')');
            table.push(&label, row.exclusive);
        }
        let mut out = table.table(cmd);
        let composite: Vec<String> = self
            .rows
            .iter()
            .filter(|(_, row)| row.composite)
            .map(|(name, row)| format!("{name} {} (x{})", secs(row.inclusive), row.count))
            .collect();
        if !composite.is_empty() {
            out.push_str(&format!("{cmd} inclusive: {}\n", composite.join(", ")));
        }
        for (what, wait) in &self.waits {
            out.push_str(&format!(
                "{cmd} lock wait: {what}: {} x{}, longest {}",
                secs(wait.total),
                wait.count,
                secs(wait.longest)
            ));
            if let Some(holder) = &wait.holder {
                out.push_str(&format!(", last announced holder {holder}"));
            }
            out.push('\n');
        }
        out
    }
}

static CLOCK: Mutex<Clock> = Mutex::new(Clock::new());

fn clock() -> MutexGuard<'static, Clock> {
    CLOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` as phase `name`: its wall time less the phases it nests is `name`'s exclusive time.
pub fn phase<T>(name: &str, f: impl FnOnce() -> T) -> T {
    clock().enter(name, Instant::now());
    let out = f();
    clock().exit(Instant::now());
    out
}

/// Adds `took` to phase `name` as an interval inside the open phase.
pub fn add(name: &str, took: Duration) {
    clock().add(name, took);
}

/// A lock wait of `took` on `what` (cargo's name for the lock), counted in the open phase; `holder` when it was announced.
pub fn record_wait(what: &str, took: Duration, holder: Option<String>) {
    clock().wait(what, took, holder);
}

/// This process's phase report: `<cmd> times:` (the exclusive rows, summing to the outermost phase), then the composite phases' inclusive times and each lock's waits.
pub fn report(cmd: &str) -> String {
    clock().render(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_longest_first_with_their_share() {
        let mut t = Timings::default();
        t.push("fmt", Duration::from_millis(1_000));
        t.push("clippy", Duration::from_millis(3_000));
        t.push("spdx", Duration::from_millis(0));
        // shares by hand: 3/4 = 75 %, 1/4 = 25 %, 0
        let want = "check times:\n  clippy     3.0s  75.0%\n  fmt        1.0s  25.0%\n  spdx       0.0s   0.0%\n  total      4.0s\n";
        assert_eq!(t.table("check"), want);
    }

    #[test]
    fn pool_waits_count_grants_and_sum_their_queue_time_across_steps() {
        let mut t = Timings::default();
        let ms = Duration::from_millis;
        t.push_step(
            "test",
            ms(3_000),
            PoolWaits {
                count: 3,
                total: ms(2_000),
            },
            ms(36_000),
        );
        t.push_step(
            "fmt",
            ms(1_000),
            PoolWaits {
                count: 1,
                total: ms(500),
            },
            ms(500),
        );
        // seconds as pushed: shares 3/4 and 1/4; cores 36/3 and 0.5/1; grants 3 + 1 = 4 (counted per grant, not per step); queue time 2.0 + 0.5 = 2.5 s; name column width 5 ("total")
        let want = "check times:\n  test      3.0s  75.0% cpu    36.0s 12.0 cores wait 2.0s\n  fmt       1.0s  25.0% cpu     0.5s  0.5 cores wait 0.5s\n  total     4.0s\ncheck pool waits: 4, 2.5s\n";
        assert_eq!(t.table("check"), want);
    }

    #[test]
    fn the_critical_line_names_the_three_longest() {
        let mut t = Timings::default();
        let s = Duration::from_secs;
        t.push_step("fmt", s(1), PoolWaits::default(), s(1));
        t.push_step(
            "gates",
            s(200),
            PoolWaits {
                count: 2,
                total: s(7),
            },
            s(400),
        );
        t.push_step("test", s(40), PoolWaits::default(), s(50));
        t.push_step("tables", s(20), PoolWaits::default(), s(160));
        assert_eq!(
            t.critical(),
            "critical: gates 200.0s (cpu 400.0s, 2.0 cores) wait 7.0s, test 40.0s (cpu 50.0s, 1.2 cores), tables 20.0s (cpu 160.0s, 8.0 cores)"
        );
    }

    /// cgroup v2 `cpu.stat` (kernel layout, hand-written): `usage_usec` is the first counter here; the line is read by key.
    #[test]
    fn a_cgroup_reads_its_usage_usec() {
        let stat = "usage_usec 11537\nuser_usec 9000\nsystem_usec 2537\n";
        assert_eq!(usage_usec_of(stat), Some(11_537));
        assert_eq!(usage_usec_of("user_usec 9000\n"), None);
    }

    #[test]
    fn only_an_atl_check_scope_is_the_check_cgroup() {
        assert!(is_check_scope_name("atl-check-42.scope"));
        // the WSL session's cgroup, a job's and a gate's scope are not the run's own
        assert!(!is_check_scope_name("init.scope"));
        assert!(!is_check_scope_name("atl-job-cpp.scope"));
        assert!(!is_check_scope_name("atl-gate-42.scope"));
        let path =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/atl-check-42.scope\n";
        assert_eq!(
            cgroup_v2_path(path),
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice/atl-check-42.scope")
        );
        assert_eq!(cgroup_v2_path("0::/init.scope\n"), Some("/init.scope"));
    }

    /// Scope readings are microseconds of the scope's counter; a step in scope mode adds its rows, rusage mode does not (rusage holds the rows it reaped).
    #[test]
    fn a_step_in_the_check_scope_adds_its_rows_and_rusage_does_not() {
        let s = Duration::from_secs;
        // scope: 1.0 s -> 4.5 s of the run's own processes = 3.5 s, plus 2 s of managed rows
        assert_eq!(
            cpu_between(Reading::Scope(1_000_000), Reading::Scope(4_500_000), s(2)),
            Duration::from_millis(5_500)
        );
        // rusage: 2 s -> 3 s = 1 s; the 9 s of rows are inside that delta already
        assert_eq!(
            cpu_between(Reading::Rusage(s(2)), Reading::Rusage(s(3)), s(9)),
            s(1)
        );
        // readings from different counters never add up
        assert_eq!(
            cpu_between(Reading::Scope(5), Reading::Rusage(s(1)), s(1)),
            Duration::ZERO
        );
    }

    /// proc_pid_stat(5): fields 14..=17 are utime stime cutime cstime; a comm with a space and a parenthesis does not shift them.
    #[test]
    fn cpu_is_own_and_waited_for_time() {
        let stat = "7 (a) b) S 1 7 7 0 -1 0 0 0 0 0 100 20 3000 400 20 0 1 0 99 0";
        // 3520 ticks at 100 a second
        assert_eq!(cpu_of_stat(stat, 100), Duration::from_millis(35_200));
    }

    #[test]
    fn an_empty_run_has_a_zero_total() {
        assert_eq!(
            Timings::default().table("land"),
            "land times:\n  total     0.0s\n"
        );
    }

    #[test]
    fn nested_phases_count_only_their_own_time() {
        let t0 = Instant::now();
        let mut c = Clock::new();
        c.enter("outer", t0);
        c.enter("inner", t0 + Duration::from_secs(1));
        c.exit(t0 + Duration::from_secs(3));
        c.add("span", Duration::from_millis(500));
        c.exit(t0 + Duration::from_secs(5));
        assert_eq!(c.rows["inner"].exclusive, Duration::from_secs(2));
        assert_eq!(c.rows["span"].exclusive, Duration::from_millis(500));
        // 5 s outer, less inner (2 s) and the span (0.5 s)
        assert_eq!(c.rows["outer"].exclusive, Duration::from_millis(2_500));
        assert_eq!(c.rows["outer"].inclusive, Duration::from_secs(5));
        assert!(c.rows["outer"].composite);
    }

    #[test]
    fn a_lock_wait_counts_in_its_open_phase_and_is_listed_last() {
        let t0 = Instant::now();
        let mut c = Clock::new();
        c.enter("drive: run-apk", t0);
        c.wait(
            "package cache",
            Duration::from_secs(4),
            Some("pid 9 cargo build".to_owned()),
        );
        c.exit(t0 + Duration::from_secs(10));
        let text = c.render("drive-tap");
        assert!(
            text.contains("drive: run-apk (x1, lock wait 4.0s)"),
            "{text}"
        );
        assert!(
            text.ends_with(
                "drive-tap lock wait: package cache: 4.0s x1, longest 4.0s, last announced holder pid 9 cargo build\n"
            ),
            "{text}"
        );
    }
}
