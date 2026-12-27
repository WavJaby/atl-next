// SPDX-License-Identifier: AGPL-3.0-or-later
//! The run's one usage reader for the debug overlays (atl-services-types `usage`): only atld sees every process of the run.
//! It reads only when asked: an ask wakes the reader thread and is answered with what it last measured, so no overlay shown means nothing read, and many overlays cost one reading per period.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use atl_services_types::usage::{
    self, Baselines, Leaf, Measured, Process, Report, Snapshot, parse_pss, parse_usage_usec,
};
use rustix::time::{ClockId, clock_gettime};

/// Readings closer than this are one (the overlays ask once a second each).
const MIN_PERIOD: Duration = Duration::from_millis(900);
/// Baselines older than this are dropped: no overlay asked in between, and a rate over the gap is not "now".
const STALE: Duration = Duration::from_secs(3);
/// PSS walks the page tables (the reading's cost): a process's is read again after this long.
const RAM_PERIOD: Duration = Duration::from_secs(5);
/// The cgroup v2 mount.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Each app process's cgroup leaf and package, now.
pub(crate) type Apps = Box<dyn Fn() -> BTreeMap<PathBuf, String> + Send>;

type Latest = Arc<Mutex<Option<(Instant, Measured)>>>;

pub(crate) struct Meter {
    ask: mpsc::SyncSender<()>,
    latest: Latest,
}

impl Meter {
    pub(crate) fn new(apps: Apps) -> std::io::Result<Self> {
        let (ask, asks) = mpsc::sync_channel::<()>(1);
        let latest = Latest::default();
        let out = Arc::clone(&latest);
        std::thread::Builder::new()
            .name("usage".into())
            .spawn(move || read_on_ask(&asks, &apps, &out))?;
        Ok(Self { ask, latest })
    }

    /// Asks for a reading and answers the last one as app `package` sees it; None before the first, or when the last is stale.
    pub(crate) fn report(&self, package: &str) -> Option<Report> {
        // full: a reading is already due
        let _ = self.ask.try_send(());
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .as_ref()
            .filter(|(at, _)| at.elapsed() < STALE)
            .map(|(_, m)| m.report(package))
    }
}

fn read_on_ask(asks: &mpsc::Receiver<()>, apps: &Apps, out: &Latest) {
    let mut base = Baselines::new();
    let mut ram = BTreeMap::new();
    let mut last: Option<Instant> = None;
    let mut logged = false;
    while asks.recv().is_ok() {
        if last.is_some_and(|at| at.elapsed() < MIN_PERIOD) {
            continue;
        }
        if last.is_some_and(|at| at.elapsed() > STALE) {
            base.clear();
            ram.clear();
        }
        let started = Instant::now();
        let dir = match own_cgroup() {
            Ok(dir) => dir,
            Err(e) => {
                crate::log(format_args!("usage: no reading: own cgroup: {e}"));
                continue;
            }
        };
        let (snapshot, cost) = read(&dir, &apps(), &mut ram);
        let (measured, next) = usage::advance(&base, &snapshot);
        base = next;
        last = Some(snapshot.at);
        *out.lock().unwrap_or_else(|e| e.into_inner()) = Some((snapshot.at, measured));
        if !logged {
            logged = true;
            crate::log(format_args!(
                "usage: first reading: {} processes, {:.1} ms (pss {:.1} ms for {}, drm fds {:.1} ms)",
                snapshot.processes.len(),
                millis(started.elapsed()),
                millis(cost.pss),
                cost.pss_read,
                millis(cost.drm),
            ));
        }
        tracing_cost(started.elapsed(), &cost);
    }
}

/// Every later reading's cost, for measuring on a slow board.
fn tracing_cost(total: Duration, cost: &Cost) {
    if cost.pss_read > 0 {
        crate::log(format_args!(
            "usage: reading {:.1} ms (pss {:.1} ms for {}, drm fds {:.1} ms)",
            millis(total),
            millis(cost.pss),
            cost.pss_read,
            millis(cost.drm),
        ));
    }
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn own_cgroup() -> std::io::Result<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup")?;
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| std::io::Error::other("no cgroup v2 line"))?;
    Ok(Path::new(CGROUP_ROOT).join(path.trim_start_matches('/')))
}

/// `dir` and every cgroup below it.
fn subtree(dir: &Path, into: &mut Vec<PathBuf>) {
    into.push(dir.to_owned());
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            subtree(&entry.path(), into);
        }
    }
}

fn usage_usec(dir: &Path) -> Option<u64> {
    parse_usage_usec(&fs::read_to_string(dir.join("cpu.stat")).ok()?)
}

#[derive(Default)]
struct Cost {
    pss: Duration,
    pss_read: usize,
    drm: Duration,
}

/// The fdinfo texts of the DRM fds of `pid`: the links name the node, so other fds cost one readlink.
fn drm_fds(pid: u32) -> Vec<String> {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|fd| fs::read_link(fd.path()).is_ok_and(|to| to.starts_with("/dev/dri")))
        .filter_map(|fd| {
            let name = fd.file_name();
            fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", name.to_str()?)).ok()
        })
        .collect()
}

/// The run below cgroup `dir`, atld's own. A process or leaf that ends during the reading is left out. `ram`: each pid's last PSS and when it was read.
fn read(
    dir: &Path,
    apps: &BTreeMap<PathBuf, String>,
    ram: &mut BTreeMap<u32, (Instant, u64)>,
) -> (Snapshot, Cost) {
    let at = Instant::now();
    let atld_pid = std::process::id();
    // atld's CPU and the run's total, read together on the scheduler clock: `all` >= `atld` then holds (the stat file's ticks are 10 ms steps, and the loop below takes time)
    let atld_cpu = clock_gettime(ClockId::ProcessCPUTime);
    let atld_cpu_ns = u64::try_from(atld_cpu.tv_sec)
        .ok()
        .zip(u64::try_from(atld_cpu.tv_nsec).ok())
        .map(|(s, ns)| s * 1_000_000_000 + ns);
    let total_usec = usage_usec(dir);
    let mut cost = Cost::default();
    let mut dirs = Vec::new();
    subtree(dir, &mut dirs);
    let mut leaves = Vec::new();
    let mut processes = Vec::new();
    for group in dirs {
        let app = apps.get(&group);
        if let (Some(app), Some(usage_usec)) = (app, usage_usec(&group)) {
            leaves.push(Leaf {
                dir: group.display().to_string(),
                app: app.clone(),
                usage_usec,
            });
        }
        let procs = fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default();
        for pid in procs.lines().filter_map(|l| l.parse::<u32>().ok()) {
            let cached = ram
                .get(&pid)
                .filter(|(read, _)| read.elapsed() < RAM_PERIOD);
            let pss = match cached {
                Some(&(_, pss)) => pss,
                None => {
                    let started = Instant::now();
                    let pss = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                        .ok()
                        .and_then(|t| parse_pss(&t));
                    cost.pss += started.elapsed();
                    // an ended process, or a kernel without the file
                    let Some(pss) = pss else {
                        continue;
                    };
                    cost.pss_read += 1;
                    ram.insert(pid, (at, pss));
                    pss
                }
            };
            let started = Instant::now();
            let drm = drm_fds(pid);
            cost.drm += started.elapsed();
            processes.push(Process {
                pid,
                app: app.cloned(),
                ram: pss,
                drm,
            });
        }
    }
    ram.retain(|pid, _| processes.iter().any(|p| p.pid == *pid));
    let snapshot = Snapshot {
        at,
        atld_pid,
        cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
        atld_cpu_ns,
        total_usec,
        leaves,
        processes,
    };
    (snapshot, cost)
}
