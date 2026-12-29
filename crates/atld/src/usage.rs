// SPDX-License-Identifier: AGPL-3.0-or-later
//! The run's one usage reader for the debug overlays (atl-services-types `usage`): only atld sees every process of the run.
//! It reads only when asked: an ask wakes the reader thread and is answered with what it last measured, so no overlay shown means nothing read, and many overlays cost one reading per period.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use atl_services_types::usage::{
    self, Baselines, Leaf, Measured, Process, Report, Snapshot, parse_fdinfo, parse_pss,
    parse_usage_usec,
};

/// Readings closer than this are one (the overlays ask once a second each).
const MIN_PERIOD: Duration = Duration::from_millis(900);
/// Baselines older than this are dropped: no overlay asked in between, and a rate over the gap is not "now".
const STALE: Duration = Duration::from_secs(3);
/// A process's full reading (PSS, which walks the page tables, and every fdinfo entry) is repeated after this long; between, its PSS is kept and only its known DRM fds are read.
const RAM_PERIOD: Duration = Duration::from_secs(5);
/// Who a cgroup leaf belongs to: an app's package, or ATL's own services (atld's `host` leaf, the system process's leaf). A leaf in neither is no member's.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Owner {
    App(String),
    Atl,
}

/// Each cgroup leaf and its owner, now: the app processes' leaves (one per process, gone at its exit) and the ATL leaves that are not `host`.
pub(crate) type Apps = Box<dyn Fn() -> BTreeMap<PathBuf, Owner> + Send>;

type Latest = Arc<Mutex<Option<(Instant, Measured)>>>;

pub(crate) struct Meter {
    ask: mpsc::SyncSender<()>,
    latest: Latest,
    /// Why the cgroup `cpu` controller is off (every CPU rate n/a with this reason); None when it is on.
    cpu_off: Option<String>,
}

impl Meter {
    /// `run`: the cgroup that holds the whole run (atl_platform_host cgroup_scope `AppCgroups::dir`; not atld's own cgroup, which holds no app once `cpu` is on);
    /// `host`: atld's own leaf in it, which is ATL's (`AppCgroups::host_dir`).
    pub(crate) fn new(
        apps: Apps,
        run: PathBuf,
        host: PathBuf,
        cpu_off: Option<String>,
    ) -> std::io::Result<Self> {
        let (ask, asks) = mpsc::sync_channel::<()>(1);
        let latest = Latest::default();
        let out = Arc::clone(&latest);
        std::thread::Builder::new()
            .name("usage".into())
            .spawn(move || read_on_ask(&asks, &apps, &run, &host, &out))?;
        Ok(Self {
            ask,
            latest,
            cpu_off,
        })
    }

    /// Asks for a reading and answers the last one as app `package` sees it; None before the first, or when the last is stale.
    pub(crate) fn report(&self, package: &str) -> Option<Report> {
        // full: a reading is already due
        let _ = self.ask.try_send(());
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .as_ref()
            .filter(|(at, _)| at.elapsed() < STALE)
            .map(|(_, m)| Report {
                cpu_off: self.cpu_off.clone(),
                ..m.report(package)
            })
    }
}

fn read_on_ask(asks: &mpsc::Receiver<()>, apps: &Apps, run: &Path, host: &Path, out: &Latest) {
    let mut base = Baselines::new();
    let mut seen = BTreeMap::new();
    let mut last: Option<Instant> = None;
    let mut logged = false;
    while asks.recv().is_ok() {
        if last.is_some_and(|at| at.elapsed() < MIN_PERIOD) {
            continue;
        }
        if last.is_some_and(|at| at.elapsed() > STALE) {
            base.clear();
            seen.clear();
        }
        let started = Instant::now();
        let mut owners = apps();
        owners.insert(host.to_path_buf(), Owner::Atl);
        let (snapshot, cost) = read(run, &owners, &mut seen);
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

/// Each DRM fd of a process, from its `fdinfo` dir: every entry when `known` is None (a full scan), else only the fd numbers `known` holds.
/// Returns each DRM fd's number and fdinfo text; a number that is gone, or no longer a DRM fd, is left out.
/// Not `/proc/<pid>/fd`: an app is not dumpable, so that dir is root's and atld cannot list it, while `fdinfo` stays readable.
fn drm_fds(dir: &Path, known: Option<&[u32]>) -> Vec<(u32, String)> {
    let fds: Vec<u32> = match known {
        Some(known) => known.to_vec(),
        None => fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect(),
    };
    fds.into_iter()
        .filter_map(|fd| {
            let text = fs::read_to_string(dir.join(fd.to_string())).ok()?;
            parse_fdinfo(&text).is_some().then_some((fd, text))
        })
        .collect()
}

/// What a process's reading keeps between periods: its PSS and its DRM fd numbers, as of the full reading at `at`.
#[derive(Clone)]
struct Seen {
    at: Instant,
    pss: u64,
    drm: Vec<u32>,
}

/// One process under `proc` (`/proc`): its PSS and the fdinfo texts of its DRM fds. A full reading (PSS and every fd) when `seen` has no entry or it is older than RAM_PERIOD; else the cached PSS and only the cached fd numbers.
/// None: no PSS, the process ended (or the kernel lacks the file).
fn process_reading(
    proc: &Path,
    pid: u32,
    seen: &mut BTreeMap<u32, Seen>,
    now: Instant,
    cost: &mut Cost,
) -> Option<(u64, Vec<String>)> {
    let dir = proc.join(pid.to_string());
    let cached = seen
        .get(&pid)
        .filter(|s| now.saturating_duration_since(s.at) < RAM_PERIOD)
        .cloned();
    let (entry, drm) = match cached {
        Some(entry) => {
            let started = Instant::now();
            let drm = drm_fds(&dir.join("fdinfo"), Some(&entry.drm));
            cost.drm += started.elapsed();
            (entry, drm)
        }
        None => {
            let started = Instant::now();
            let pss = fs::read_to_string(dir.join("smaps_rollup"))
                .ok()
                .and_then(|t| parse_pss(&t));
            cost.pss += started.elapsed();
            let pss = pss?;
            cost.pss_read += 1;
            let started = Instant::now();
            let drm = drm_fds(&dir.join("fdinfo"), None);
            cost.drm += started.elapsed();
            (
                Seen {
                    at: now,
                    pss,
                    drm: Vec::new(),
                },
                drm,
            )
        }
    };
    let pss = entry.pss;
    seen.insert(
        pid,
        Seen {
            drm: drm.iter().map(|&(fd, _)| fd).collect(),
            ..entry
        },
    );
    Some((pss, drm.into_iter().map(|(_, text)| text).collect()))
}

/// The run below cgroup `dir`. A process or leaf that ends during the reading is left out. `owners`: each leaf's owner (see [`Owner`]); `seen`: each pid's cache (see [`Seen`]).
/// The cgroup counters (the run's total, each leaf's `usage_usec`) are read first in one block, no PSS walk inside it: the block's span is their skew (usage::Snapshot::span).
fn read(
    dir: &Path,
    owners: &BTreeMap<PathBuf, Owner>,
    seen: &mut BTreeMap<u32, Seen>,
) -> (Snapshot, Cost) {
    let at = Instant::now();
    let block = Instant::now();
    let total_usec = usage_usec(dir);
    let mut dirs = Vec::new();
    subtree(dir, &mut dirs);
    let mut leaves = Vec::new();
    let mut atl_usec: Option<u64> = None;
    for group in &dirs {
        let (Some(owner), Some(usage_usec)) = (owners.get(group), usage_usec(group)) else {
            continue;
        };
        match owner {
            Owner::App(app) => leaves.push(Leaf {
                dir: group.display().to_string(),
                app: app.clone(),
                usage_usec,
            }),
            Owner::Atl => *atl_usec.get_or_insert(0) += usage_usec,
        }
    }
    let span = block.elapsed();
    let mut cost = Cost::default();
    let mut processes = Vec::new();
    for group in &dirs {
        let app = match owners.get(group) {
            Some(Owner::App(app)) => Some(app.clone()),
            _ => None,
        };
        let procs = fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default();
        for pid in procs.lines().filter_map(|l| l.parse::<u32>().ok()) {
            let Some((ram, drm)) = process_reading(Path::new("/proc"), pid, seen, at, &mut cost)
            else {
                continue;
            };
            processes.push(Process {
                pid,
                app: app.clone(),
                ram,
                drm,
            });
        }
    }
    seen.retain(|pid, _| processes.iter().any(|p| p.pid == *pid));
    let snapshot = Snapshot {
        at,
        cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
        atl_usec,
        total_usec,
        span,
        leaves,
        processes,
    };
    (snapshot, cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DRM fd's fdinfo text; `id` is its client id, so a test tells the fds apart by text.
    fn drm(id: u32) -> String {
        format!("pos:\t0\ndrm-driver:\tamdgpu\ndrm-client-id:\t{id}\n")
    }

    const NOT_DRM: &str = "pos:\t0\nflags:\t02\n";

    /// A fresh fake `/proc` for `test`; the test removes it.
    fn proc_dir(test: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("atld-usage-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("the fake proc");
        root
    }

    /// Process `pid` with PSS `kb` and its fdinfo entries (`fd`, text).
    fn process(root: &Path, pid: u32, kb: u64, fds: &[(u32, String)]) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(dir.join("fdinfo")).expect("the fdinfo dir");
        fs::write(dir.join("smaps_rollup"), format!("Pss:     {kb} kB\n")).expect("the rollup");
        for (fd, text) in fds {
            fs::write(dir.join("fdinfo").join(fd.to_string()), text).expect("the fd");
        }
    }

    fn put_fd(root: &Path, pid: u32, fd: u32, text: &str) {
        fs::write(
            root.join(pid.to_string())
                .join("fdinfo")
                .join(fd.to_string()),
            text,
        )
        .expect("the fd");
    }

    fn read_pid(
        root: &Path,
        pid: u32,
        seen: &mut BTreeMap<u32, Seen>,
        at: Instant,
    ) -> Option<(u64, Vec<String>)> {
        process_reading(root, pid, seen, at, &mut Cost::default())
    }

    /// The full scan finds the DRM fds among the others; a new process is read at its first reading.
    #[test]
    fn full_scan_finds_drm_fds_among_others() {
        let root = proc_dir("scan");
        process(
            &root,
            10,
            512,
            &[
                (0, NOT_DRM.into()),
                (3, drm(3)),
                (5, drm(5)),
                (9, NOT_DRM.into()),
            ],
        );
        let mut seen = BTreeMap::new();
        let (pss, mut texts) = read_pid(&root, 10, &mut seen, Instant::now()).expect("a reading");
        texts.sort();
        assert_eq!(pss, 512 * 1024);
        assert_eq!(texts, vec![drm(3), drm(5)]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Between full scans only the known fd numbers are read: an fd that appeared is seen at the next full scan, not before.
    #[test]
    fn new_drm_fd_appears_at_the_next_full_scan() {
        let root = proc_dir("new-fd");
        process(&root, 10, 512, &[(3, drm(3))]);
        let mut seen = BTreeMap::new();
        let t0 = Instant::now();
        read_pid(&root, 10, &mut seen, t0);
        put_fd(&root, 10, 6, &drm(6));
        let (_, texts) =
            read_pid(&root, 10, &mut seen, t0 + Duration::from_secs(1)).expect("a reading");
        assert_eq!(texts, vec![drm(3)]);
        let (_, mut texts) = read_pid(&root, 10, &mut seen, t0 + RAM_PERIOD).expect("a reading");
        texts.sort();
        assert_eq!(texts, vec![drm(3), drm(6)]);
        let _ = fs::remove_dir_all(&root);
    }

    /// A known fd that is closed drops out, and so does a known number reused by a fd that is not DRM; both are gone from the cache too.
    #[test]
    fn closed_or_reused_known_fd_drops() {
        let root = proc_dir("drop");
        process(&root, 10, 512, &[(3, drm(3)), (5, drm(5)), (7, drm(7))]);
        let mut seen = BTreeMap::new();
        let t0 = Instant::now();
        read_pid(&root, 10, &mut seen, t0);
        fs::remove_file(root.join("10/fdinfo/3")).expect("close fd 3");
        put_fd(&root, 10, 5, NOT_DRM);
        let (_, texts) =
            read_pid(&root, 10, &mut seen, t0 + Duration::from_secs(1)).expect("a reading");
        assert_eq!(texts, vec![drm(7)]);
        assert_eq!(seen[&10].drm, vec![7]);
        let _ = fs::remove_dir_all(&root);
    }

    /// PSS is kept from the full reading until the next one: a changed rollup shows only after RAM_PERIOD.
    #[test]
    fn pss_is_kept_between_full_readings() {
        let root = proc_dir("pss");
        process(&root, 10, 512, &[]);
        let mut seen = BTreeMap::new();
        let t0 = Instant::now();
        read_pid(&root, 10, &mut seen, t0);
        fs::write(root.join("10/smaps_rollup"), "Pss:     1024 kB\n").expect("the rollup");
        let (pss, _) =
            read_pid(&root, 10, &mut seen, t0 + Duration::from_secs(1)).expect("a reading");
        assert_eq!(pss, 512 * 1024);
        let (pss, _) = read_pid(&root, 10, &mut seen, t0 + RAM_PERIOD).expect("a reading");
        assert_eq!(pss, 1024 * 1024);
        let _ = fs::remove_dir_all(&root);
    }

    /// A process with no rollup (ended) has no reading and no cache entry.
    #[test]
    fn ended_process_has_no_reading() {
        let root = proc_dir("ended");
        let mut seen = BTreeMap::new();
        assert!(read_pid(&root, 10, &mut seen, Instant::now()).is_none());
        assert!(!seen.contains_key(&10));
        let _ = fs::remove_dir_all(&root);
    }
}
