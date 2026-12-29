// SPDX-License-Identifier: AGPL-3.0-or-later
//! atld's idle compile (AOSP's background dexopt job, BackgroundDexoptJob + ArtManagerLocal.dexoptPackages): while nothing is in use, one installed package at a time, the most recently used first, is compiled by the profile its own use left.
//! The services say which packages there are and how each compiles (control `DexoptQueue`). Something coming into use kills the running helper; its output is a fresh `oat/` built in a stage dir, put in place only when whole and the code unchanged.
//! `--idle-exit 0` runs no job: such a run ends when nothing is in use, as any Linux program.
//! A package whose inputs and `oat/` are as the last finished look left them is skipped without starting a helper.
//! The thread sleeps on a condition variable: nothing is polled while there is no work.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use atl_data_root::Item;
use atl_data_root::holder::IdleExit;
use atl_platform_host::{DesktopNotification, Notifications as _, Urgency, on_mains};
use atl_services_types::dexopt::QueueEntry;
use atld::dexopt;

use crate::exit::IdleClock;
use crate::{Host, code_swap, code_view, log};

/// The job's CPU niceness. The kernel derives the I/O priority from it: best effort, level (nice + 20) / 5 = 6 of 0..7, below every process left at the default.
const NICE: i32 = 10;
/// StorageManager.getStorageLowBytes: 5 % of the volume, at most 500 MiB.
const LOW_PERCENT: u64 = 5;
const LOW_MAX: u64 = 500 << 20;
const NOTIFICATION: &str = "atld:dexopt";
/// The stage dir the compiled files are built in (`vmdl<STAGE>.tmp`, so a killed run's goes with the install stages at the next start): a number no install session has (atld's count from 0, the services' are positive i32).
const STAGE: u32 = u32::MAX;

/// The idle gate's deliberate failures (test only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Break {
    /// no idle compile at all
    #[value(name = "no-job")]
    Job,
    /// compiled files are taken for current whatever they are: only new profile information compiles
    #[value(name = "no-stale")]
    Stale,
    /// something coming into use leaves the running compile alone
    #[value(name = "no-cancel")]
    Cancel,
    /// the services' report of a use leaves the running compile alone (a control request still ends it)
    #[value(name = "no-use-cancel")]
    UseCancel,
}

#[derive(Default)]
pub(crate) struct IdleDexopt {
    state: Mutex<State>,
    wake: Condvar,
    /// kills the running helper
    cancel: AtomicBool,
    pub(crate) broken: Option<Break>,
}

#[derive(Default)]
struct State {
    queue: Vec<QueueEntry>,
    kicked: bool,
    /// no thread takes another pass: the run is ending, or the thread is gone
    quit: bool,
    /// packages whose compile something in use ended, the longest ago first: each goes last in the next pass
    cancelled: Vec<String>,
}

impl IdleDexopt {
    pub(crate) fn new(broken: Option<Break>) -> Self {
        Self {
            broken,
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Something came into use. Called under the clock lock, as the job's go-ahead is given.
    pub(crate) fn cancel(&self) {
        if self.broken != Some(Break::Cancel) {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The services' report of a use. Called under the clock lock.
    pub(crate) fn used(&self) {
        if self.broken != Some(Break::UseCancel) {
            self.cancel();
        }
    }

    /// Nothing is in use: look for work, and hold the run's end back until that is done. Called under the clock lock.
    pub(crate) fn idle_began(&self, clock: &mut IdleClock) {
        let mut state = self.state();
        if state.quit
            || state.queue.is_empty()
            || self.broken == Some(Break::Job)
            || clock.policy() == IdleExit::Now
        {
            return;
        }
        clock.set_hold(true);
        state.kicked = true;
        self.wake.notify_one();
    }

    /// Ends the thread, a running helper killed. Under the clock lock: a go-ahead is given wholly before this or not at all.
    pub(crate) fn quit(&self, _clock: &IdleClock) {
        self.state().quit = true;
        self.cancel.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }
}

/// Ends a pass's hold on the run's end, unless a new idle period began meanwhile. A panic ends it for good: no thread is left to.
struct Release<'a> {
    idle: &'a IdleDexopt,
    clock: &'a Mutex<IdleClock>,
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.idle.state();
        state.quit |= std::thread::panicking();
        if state.quit || !state.kicked {
            clock.set_hold(false);
        }
    }
}

/// The job's thread, until [`IdleDexopt::quit`].
pub(crate) fn run(host: Arc<Host>) {
    // this thread's own, inherited by every helper it starts and dex2oat below them
    if let Err(e) = rustix::process::setpriority_process(None, NICE) {
        log(format_args!("idle dexopt: priority not lowered: {e}"));
    }
    let idle = &host.idle_dexopt;
    loop {
        {
            let mut state = idle.state();
            while !state.kicked && !state.quit {
                state = idle.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.quit {
                return;
            }
            state.kicked = false;
        }
        let _release = Release {
            idle,
            clock: &host.clock,
        };
        host.dexopt_pass();
    }
}

impl Host {
    /// Request `DexoptQueue`.
    pub(crate) fn dexopt_queue(&self, replace: bool, packages: Vec<QueueEntry>) {
        let mut clock = self.clock();
        {
            let mut state = self.idle_dexopt.state();
            if replace {
                state.queue.clear();
            }
            state.queue.extend(packages);
        }
        if clock.idle() {
            self.idle_dexopt.idle_began(&mut clock);
        }
    }

    /// One package may be worked on now: nothing in use, mains power, disk not low. Gives the helper its go-ahead.
    fn dexopt_may_go(&self) -> bool {
        {
            let clock = self.clock();
            // the policy may have changed to `0` under the pass
            if self.ending.load(Ordering::Acquire)
                || !clock.idle()
                || clock.policy() == IdleExit::Now
            {
                return false;
            }
            self.idle_dexopt.cancel.store(false, Ordering::Relaxed);
        }
        if !on_mains() {
            log(format_args!("idle dexopt: not on battery power"));
            return false;
        }
        match storage_low(&self.root.data_root) {
            Ok(false) => true,
            Ok(true) => {
                log(format_args!("idle dexopt: not while storage is low"));
                false
            }
            Err(e) => {
                log(format_args!("idle dexopt: {e:#}"));
                false
            }
        }
    }

    /// One pass over the queue: what needs a compile, then those compiles.
    fn dexopt_pass(&self) {
        let (mut queue, cancelled) = {
            let state = self.idle_dexopt.state();
            (state.queue.clone(), state.cancelled.clone())
        };
        by_last_use(&mut queue, &cancelled, |p| {
            fs::metadata(atl_data_root::dexopt_used_file(&self.root.cache_root, p))
                .and_then(|m| m.modified())
                .ok()
        });
        let start = Instant::now();
        let starts = dexopt::helper_starts();
        let mut work = Vec::new();
        for entry in &queue {
            if !self.dexopt_may_go() {
                return;
            }
            if self.idle_compile(entry, true) {
                work.push(entry);
            }
        }
        log(format_args!(
            "idle dexopt: surveyed {} packages in {} ms, {} helper starts, {} to compile",
            queue.len(),
            start.elapsed().as_millis(),
            dexopt::helper_starts() - starts,
            work.len()
        ));
        let mut posted = false;
        for (i, entry) in work.iter().enumerate() {
            if !self.dexopt_may_go() {
                break;
            }
            posted |= self.dexopt_notify(&entry.package, i + 1, work.len());
            self.idle_compile(entry, false);
            // a run whose idle time is over waits for one compile, not for the rest
            let mut clock = self.clock();
            if clock.expired(Instant::now()) {
                clock.set_hold(false);
            }
        }
        if posted && let Err(e) = self.notifications.withdraw(NOTIFICATION) {
            log(format_args!("idle dexopt: notification: {e}"));
        }
    }

    fn dexopt_notify(&self, package: &str, nth: usize, of: usize) -> bool {
        let posted = atl_platform_types::app_id(package)
            .map_err(anyhow::Error::from)
            .and_then(|app_id| {
                let n = DesktopNotification {
                    app_name: "ATL".to_owned(),
                    app_id,
                    summary: format!("Optimising apps {nth}/{of}"),
                    body: package.to_owned(),
                    urgency: Urgency::Low,
                    resident: true,
                    silent: true,
                };
                Ok(self.notifications.post(NOTIFICATION, &n)?)
            });
        match posted {
            Ok(_) => true,
            Err(e) => {
                log(format_args!("idle dexopt: notification: {e:#}"));
                false
            }
        }
    }

    /// Surveys (`dry`) or compiles one package: true = it has work to do, or was compiled. What a finished look found, nothing to do and a failure of its own (not a cancel, not a code change under it) included, is remembered.
    fn idle_compile(&self, entry: &QueueEntry, dry: bool) -> bool {
        let package = entry.package.as_str();
        let installed = self
            .installd
            .committed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(package)
            .is_some_and(|c| !c.system);
        if !installed || self.unmigrated.contains(package) {
            return false;
        }
        let seen = self.installd.code_changes.seen(package);
        let code_dir = self.root.package(package, Item::Apk);
        let fresh = self
            .root
            .data()
            .join("app")
            .join(atl_broker::control::staging_name(STAGE));
        let record = atl_data_root::dexopt_record_file(&self.root.cache_root, package);
        // read before the compile: an input that changes under it is seen the next time
        let inputs = self.dexopt_inputs(entry, &code_dir);
        if fs::read_to_string(&record)
            .is_ok_and(|old| old == inputs.clone() + &oat_state(&code_dir))
        {
            return false;
        }
        // the outcome stands until an input or `oat/` changes
        let settle = || {
            self.idle_dexopt.state().cancelled.retain(|p| p != package);
            let written = record
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| fs::write(&record, inputs.clone() + &oat_state(&code_dir)));
            if let Err(e) = written {
                log(format_args!("idle dexopt: {}: {e}", record.display()));
            }
        };
        let start = Instant::now();
        let done = self.idle_compile_into(entry, &code_dir, &fresh, seen, dry);
        // what is left there: the survey's links, a killed run's files, or the replaced oat/
        if let Err(e) = fs::remove_dir_all(&fresh)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log(format_args!("idle dexopt: {}: {e}", fresh.display()));
        }
        match done {
            Ok(Done::Nothing) => {
                settle();
                false
            }
            Ok(Done::Work(_)) if dry => true,
            Ok(Done::Work(filters)) => {
                log(format_args!(
                    "idle dexopt: {package} compiled in {} ms: {filters}",
                    start.elapsed().as_millis()
                ));
                settle();
                true
            }
            Ok(Done::Dropped) => false,
            Err(_) if self.idle_dexopt.cancel.load(Ordering::Relaxed) => {
                log(format_args!("idle dexopt: {package}: cancelled"));
                if !dry {
                    let cancelled = &mut self.idle_dexopt.state().cancelled;
                    cancelled.retain(|p| p != package);
                    cancelled.push(package.to_owned());
                }
                false
            }
            Err(e) if self.installd.code_changes.seen(package) != seen => {
                log(format_args!(
                    "idle dexopt: {package}: its code changed: {e:#}"
                ));
                false
            }
            Err(e) => {
                log(format_args!("idle dexopt: {package} not compiled: {e:#}"));
                settle();
                false
            }
        }
    }

    /// One look at `entry`, its output in `fresh`, swapped in unless `dry`.
    fn idle_compile_into(
        &self,
        entry: &QueueEntry,
        code_dir: &Path,
        fresh: &Path,
        seen: u64,
        dry: bool,
    ) -> Result<Done> {
        let (package, plan) = (entry.package.as_str(), &entry.plan);
        match fs::remove_dir_all(fresh) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", fresh.display()));
            }
            _ => {}
        }
        let oat = code_dir.join("oat");
        // the current files of this ISA as hard links: artd writes beside a file and renames, never into one. Another ISA's are left behind
        fs::create_dir_all(fresh)?;
        if oat.join(&plan.isa).is_dir() {
            code_view::link_tree(&oat.join(&plan.isa), &fresh.join(&plan.isa))?;
        }
        let other_isa = fs::read_dir(&oat).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.file_name() != plan.isa.as_str())
        });
        let code = plan
            .apks
            .iter()
            .flat_map(|a| {
                let dm = dexopt::dm_name(&a.name);
                let has_dm = code_dir.join(&dm).is_file();
                [Some(a.name.clone()), has_dm.then_some(dm)]
            })
            .flatten()
            .map(|name| {
                let host = code_dir.join(&name);
                (name, host)
            })
            .collect();
        let libraries = plan
            .libraries
            .iter()
            .map(|at| Ok((self.shown_file(at)?, at.clone())))
            .collect::<Result<Vec<_>>>()?;
        let paths = self.dexopt_paths(package, code, fresh.to_owned(), libraries)?;
        let job = dexopt::Job {
            reason: "bg-dexopt",
            idle: true,
            dry,
            stale: self.idle_dexopt.broken != Some(Break::Stale),
        };
        let done = dexopt::compile(
            &self.broker,
            &paths,
            plan,
            &job,
            self.installd.dexopt_limit,
            &self.idle_dexopt.cancel,
            &|note| log(format_args!("idle dexopt: {package}: {note}")),
        )?;
        if done.filters.is_empty() && !other_isa {
            return Ok(Done::Nothing);
        }
        let filters = done
            .filters
            .iter()
            .map(|(apk, filter)| format!("{apk} {filter}"))
            .collect::<Vec<_>>()
            .join(", ");
        if dry {
            return Ok(Done::Work(filters));
        }
        let swapped = self
            .installd
            .code_changes
            .unchanged(package, seen, || -> Result<()> {
                swap_oat(&self.root.data_root, package, fresh)?;
                self.commit_profiles(package, done.pending);
                Ok(())
            });
        match swapped {
            Some(swapped) => swapped.map(|()| Done::Work(filters)),
            None => {
                log(format_args!(
                    "idle dexopt: {package}: its code changed meanwhile, the compiled files are dropped"
                ));
                Ok(Done::Dropped)
            }
        }
    }

    /// What a compile of `entry` reads that can change its outcome, `oat/` apart: its plan, the APKs and `.dm`s, the app's profiles, the libraries and boot jars, atld (its seccomp list), the helper and the programs it starts.
    fn dexopt_inputs(&self, entry: &QueueEntry, code_dir: &Path) -> String {
        let plan = &entry.plan;
        let mut files: BTreeSet<PathBuf> = plan
            .apks
            .iter()
            .flat_map(|a| [a.name.clone(), dexopt::dm_name(&a.name)])
            .map(|name| code_dir.join(name))
            .chain(self.installd.boot_jars.iter().cloned())
            .chain(
                plan.libraries
                    .iter()
                    .filter_map(|at| self.shown_file(at).ok()),
            )
            .chain(["art_exec", "dex2oat64", "profman"].map(|p| self.art_root.join("bin").join(p)))
            .chain([self.installd.artd.clone(), PathBuf::from("/proc/self/exe")])
            .collect();
        let cur = atl_data_root::profile_cur_dir(&self.root.cache_root, &entry.package);
        files.extend(
            fs::read_dir(cur)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path()),
        );
        let mut text = format!("{plan:?}\n");
        for file in files {
            stamp(&mut text, &file);
        }
        text
    }
}

/// What a look at a package came to.
enum Done {
    Nothing,
    /// the code changed under the compile: its result is gone
    Dropped,
    /// what was compiled, or (a survey) would be
    Work(String),
}

/// One line: the file's size and modification time, zeros where there is none.
fn stamp(text: &mut String, file: &Path) {
    let at = fs::metadata(file)
        .map(|m| (m.len(), m.mtime(), m.mtime_nsec()))
        .unwrap_or_default();
    let _ = writeln!(text, "{} {at:?}", file.display());
}

/// The files of `code_dir`'s `oat/`, stamped.
fn oat_state(code_dir: &Path) -> String {
    let mut files = BTreeSet::new();
    let mut dirs = vec![code_dir.join("oat")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(entry.path());
            } else {
                files.insert(entry.path());
            }
        }
    }
    let mut text = String::new();
    for file in files {
        stamp(&mut text, &file);
    }
    text
}

/// Puts `fresh` in place as `package`'s `oat/`, in its code dir and in the view. Running processes keep the files they mapped. The replaced tree is left at `fresh`.
fn swap_oat(data_root: &Path, package: &str, fresh: &Path) -> Result<()> {
    let oat = atl_data_root::package_dir(data_root, package, Item::Apk).join("oat");
    code_swap::replace(fresh, &oat)?;
    code_view::replace_oat(data_root, package, &oat)
}

/// Most recently used first; the never used after them, by name. Those in `cancelled` go behind all others, in its order: a long compile starves none.
fn by_last_use(
    queue: &mut [QueueEntry],
    cancelled: &[String],
    used: impl Fn(&str) -> Option<SystemTime>,
) {
    queue.sort_by_cached_key(|e| {
        (
            cancelled.iter().position(|p| *p == e.package),
            std::cmp::Reverse(used(&e.package)),
            e.package.clone(),
        )
    });
}

fn storage_low(data_root: &Path) -> Result<bool> {
    let v = rustix::fs::statvfs(data_root)
        .with_context(|| format!("statvfs {}", data_root.display()))?;
    Ok(v.f_bavail * v.f_frsize < low_bytes(v.f_blocks * v.f_frsize))
}

fn low_bytes(total: u64) -> u64 {
    (total / 100 * LOW_PERCENT).min(LOW_MAX)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use atl_services_types::dexopt::Plan;

    use super::*;
    use crate::code_swap::CodeChanges;

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("a parent")).expect("the dirs");
        fs::write(path, text).expect("the file");
    }

    /// A compile of the old code is dropped after an update's commit or a removal, in the code dir and in the view; with neither, both get the new files.
    #[test]
    fn compiled_files_go_in_only_while_the_code_stands() {
        let root = std::env::temp_dir().join(format!("atld-idle-swap-{}", std::process::id()));
        for case in ["commit", "removal", "none"] {
            let _ = fs::remove_dir_all(&root);
            let code = atl_data_root::package_dir(&root, "p.q", Item::Apk);
            put(&code.join("base.apk"), "old apk");
            put(&code.join("oat/x86_64/base.odex"), "old odex");
            code_view::rebuild(&root, &["p.q".to_owned()]).expect("the view");
            let changes = CodeChanges::default();
            let seen = changes.seen("p.q");
            let fresh = root.join("stage");
            put(&fresh.join("x86_64/base.odex"), "compiled");
            match case {
                "commit" => {
                    let _changing = changes.change("p.q");
                    let staged = root.join("staged");
                    put(&staged.join("base.apk"), "new apk");
                    put(&staged.join("oat/x86_64/base.odex"), "new odex");
                    code_view::prepare(&root, "p.q", &staged).expect("prepare");
                    code_swap::replace(&staged, &code).expect("the update");
                    code_view::publish(&root, "p.q").expect("publish");
                }
                "removal" => {
                    let _changing = changes.change("p.q");
                    fs::remove_dir_all(&code).expect("the code goes");
                    code_view::withdraw(&root, "p.q").expect("withdraw");
                }
                _ => {}
            }
            let swapped = changes.unchanged("p.q", seen, || swap_oat(&root, "p.q", &fresh));
            let odex = |dir: &Path| fs::read_to_string(dir.join("oat/x86_64/base.odex")).ok();
            let view = code_view::shown(&root).join("p.q");
            let (expected, ran) = match case {
                "commit" => (Some("new odex"), false),
                "removal" => (None, false),
                _ => (Some("compiled"), true),
            };
            assert_eq!(swapped.is_some(), ran, "{case}");
            assert_eq!(odex(&code).as_deref(), expected, "{case}: the code dir");
            assert_eq!(odex(&view).as_deref(), expected, "{case}: the view");
        }
        fs::remove_dir_all(&root).expect("removing the data root");
    }

    fn entry(package: &str) -> QueueEntry {
        QueueEntry {
            package: package.to_owned(),
            plan: Plan {
                isa: "x86_64".to_owned(),
                target_sdk: 35,
                debuggable: false,
                verify_only: false,
                apks: Vec::new(),
                libraries: Vec::new(),
            },
        }
    }

    #[test]
    fn the_last_used_package_compiles_first_and_a_cancelled_one_last() {
        let at = |s| UNIX_EPOCH + Duration::from_secs(s);
        let order = |cancelled: &[&str]| -> Vec<String> {
            let mut queue = ["d.never", "b.old", "a.never", "c.new"].map(entry);
            let cancelled: Vec<String> = cancelled.iter().map(|&p| p.to_owned()).collect();
            by_last_use(&mut queue, &cancelled, |p| match p {
                "b.old" => Some(at(1)),
                "c.new" => Some(at(2)),
                _ => None,
            });
            queue.into_iter().map(|e| e.package).collect()
        };
        assert_eq!(order(&[]), ["c.new", "b.old", "a.never", "d.never"]);
        assert_eq!(
            order(&["d.never", "c.new"]),
            ["b.old", "a.never", "d.never", "c.new"]
        );
    }

    /// An idle period of a queue: held for, except where the run ends at once.
    fn idle_job(policy: IdleExit) -> (IdleDexopt, Mutex<IdleClock>) {
        let idle = IdleDexopt::new(None);
        idle.state().queue.push(entry("p.q"));
        let mut clock = IdleClock::new(policy);
        assert!(clock.used(None, Instant::now()));
        idle.idle_began(&mut clock);
        (idle, Mutex::new(clock))
    }

    #[test]
    fn a_run_that_ends_at_once_has_no_job() {
        let (idle, clock) = idle_job(IdleExit::Now);
        assert!(!idle.state().kicked);
        assert!(clock.lock().expect("the clock").due(Instant::now()));
    }

    #[test]
    fn a_panicked_pass_holds_nothing() {
        let (idle, clock) = idle_job(IdleExit::After(Duration::ZERO));
        assert!(
            !clock.lock().expect("the clock").due(Instant::now()),
            "held"
        );
        let pass = std::thread::scope(|s| {
            s.spawn(|| {
                let _release = Release {
                    idle: &idle,
                    clock: &clock,
                };
                panic!("a pass that panics");
            })
            .join()
        });
        assert!(pass.is_err());
        let mut clock = clock.lock().expect("the clock");
        assert!(clock.due(Instant::now()), "the hold is gone");
        idle.idle_began(&mut clock);
        assert!(clock.due(Instant::now()), "and no new one is taken");
    }

    /// 5 % of a 4 GiB volume, 500 MiB of a large one.
    #[test]
    fn storage_is_low_below_aosps_threshold() {
        assert_eq!(low_bytes(100 << 22), 20 << 20);
        assert_eq!(low_bytes(1 << 40), 500 << 20);
    }
}
