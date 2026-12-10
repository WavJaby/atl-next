// SPDX-License-Identifier: MIT
//! Machine-wide admission: a weighted pool of CPU slots and memory (GiB). Heavy work holds a [`Grant`] around one leaf (a ninja build, a cargo run) and releases it after.
//! A slot is an exclusive `flock` on `<workspace>/cache/build-pool/cpu-<i>` or `mem-<i>`: the kernel drops it when the holder's file closes, so exit, error, panic and SIGKILL all free it -- no stale-lock cleanup exists or is needed.
//! Waiters queue as tickets in `cache/build-pool/queue/`, served in (tier, arrival) order ([`Tier`]: the maintainer's main checkout, then land, then agents), so a large request is not starved by small ones behind it; a ticket waiting past `starve_after_s` joins the top tier at its arrival. No grant is preempted: priority decides only who is admitted next.
//! A waiter tries again on every slot release or queue change ([`watch`]), not on a clock: the head is served the moment it fits, and its grant (its ticket leaving) wakes the next.
//! Light work takes a free CPU slot at once when the queue head could not use it (`bypass_allowed`); otherwise it queues like heavy work.
//! Reserved slot (maintainer 2026-11-18, option B): one CPU slot beyond `cpu_slots` plus the `light` class's memory carved out of `mem_gib`, taken only by interactive-tier light work ([`try_reserved`]), so the maintainer's play launch never waits behind agents' full natives. Its grant prints `granted the reserved slot` and counts in [`RESERVED_GRANTS`].
//! A grant takes CPU elastically: whole slots up to the class max and the free CPU (`Snapshot::cpu_free`: free slots less running demands' cores), at least its min; the count is the tool's job count (ninja `-j`, cargo `CARGO_BUILD_JOBS`).
//! Nested admission is refused: a thread holding a grant, or a process with a holder among its ancestors, would wait for slots its own holder keeps.
//! Sizes and weights: `[pool]` in `workspace.toml` (ws_config.rs); the defaults and their derivation are on [`Class::default_weight`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::flock::{Flock, Mode};
use crate::timing::PoolWaits;
use anyhow::{Context, Result, bail, ensure};

use crate::ws_config::{self, PoolConfig};

/// Backstop between tries while a request waits: admission is driven by the pool watch ([`watch`]), this bounds a missed or unavailable wakeup and the starvation check's clock.
pub const POLL: Duration = Duration::from_secs(1);

/// Change counter of one pool dir, bumped by its watch thread on every slot release and queue change.
struct Watch {
    changes: Mutex<u64>,
    cv: Condvar,
}

impl Watch {
    fn seen(&self) -> u64 {
        *self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until the counter moves past `seen` or `backstop` passes.
    fn wait_past(&self, seen: u64, backstop: Duration) {
        let guard = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self
            .cv
            .wait_timeout_while(guard, backstop, |n| *n == seen)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// One watch per pool dir per process: an inotify instance per waiter would pass `fs.inotify.max_user_instances` (128) with a test step's ~120 waiting binaries.
static WATCHES: Mutex<BTreeMap<PathBuf, Arc<Watch>>> = Mutex::new(BTreeMap::new());

/// The cross-process wakeup: inotify on the slot dir (`CLOSE_WRITE`: a holder's fd closes after `LOCK_UN`, on exit and SIGKILL alike, so holders of any xtask version wake waiters without cooperating) and on the queue (a ticket added, promoted or removed).
/// Probes and tries lock slots on read-only fds (`CLOSE_NOWRITE`, not watched); a write fd opens only once a whole request is locked ([`hold`]) and closes at its release. So a refused or short try makes no event: a waiter is woken by a release or a queue change, never by its own or a peer's try.
/// Holders of older xtask binaries record each slot as they win it and close those write fds on a short try: their tries still wake waiters here, which then retry without writing.
/// `None` when inotify is unavailable: the waiter falls back to the backstop, logged once per pool dir.
fn watch(dir: &Path, queue: &Path, report: &mut dyn FnMut(&str)) -> Option<Arc<Watch>> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let mut watches = WATCHES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(w) = watches.get(dir) {
        return Some(w.clone());
    }
    let start = || -> std::io::Result<Arc<Watch>> {
        let fd = inotify::init(CreateFlags::CLOEXEC)?;
        inotify::add_watch(&fd, dir, WatchFlags::CLOSE_WRITE)?;
        inotify::add_watch(
            &fd,
            queue,
            WatchFlags::MOVED_TO
                | WatchFlags::MOVED_FROM
                | WatchFlags::DELETE
                | WatchFlags::CLOSE_WRITE,
        )?;
        let w = Arc::new(Watch {
            changes: Mutex::new(0),
            cv: Condvar::new(),
        });
        let bump = w.clone();
        std::thread::Builder::new()
            .name("pool-watch".into())
            .spawn(move || {
                // the events' content is not read: any change is a reason to try again
                let mut buf = [0u8; 4096];
                loop {
                    match rustix::io::read(&fd, &mut buf) {
                        Ok(_) => {
                            *bump.changes.lock().unwrap_or_else(PoisonError::into_inner) += 1;
                            bump.cv.notify_all();
                        }
                        Err(rustix::io::Errno::INTR) => {}
                        Err(_) => return,
                    }
                }
            })?;
        Ok(w)
    };
    match start() {
        Ok(w) => {
            watches.insert(dir.to_path_buf(), w.clone());
            Some(w)
        }
        Err(e) => {
            report(&format!(
                "pool: no watch on {} ({e}): waiting by the {:.1} s backstop",
                dir.display(),
                POLL.as_secs_f64()
            ));
            None
        }
    }
}

/// Upper bound on the ancestor walk: a process tree is a few levels deep; the walk stops at init.
const MAX_DEPTH: usize = 64;

/// What heavy work takes from the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// ninja on a cold or reconfigured graph
    NativeFull,
    /// ninja on a warm graph
    NativeIncr,
    /// one cargo build, test or clippy run
    Cargo,
    /// a runtime gate: the product's processes plus the cargo and JVM work around them
    Harness,
    /// static checks: one CPU slot; bypasses the queue only when the head could not use it (`bypass_allowed`). Held while a check reads the checkouts' git dirs; the migrate quiet window (git_dirs.rs `migrate`) refuses on that hold.
    Light,
    /// a test binary's claim ([`Demand`]): zero weight, each request's own demand replaces it
    Test,
}

impl Class {
    pub const ALL: [Class; 6] = [
        Class::NativeFull,
        Class::NativeIncr,
        Class::Cargo,
        Class::Harness,
        Class::Light,
        Class::Test,
    ];

    /// The name in `workspace.toml` (`[pool.<name>]`) and in every log line.
    pub fn name(self) -> &'static str {
        match self {
            Class::NativeFull => "native-full",
            Class::NativeIncr => "native-incr",
            Class::Cargo => "cargo",
            Class::Harness => "harness",
            Class::Light => "light",
            Class::Test => "test",
        }
    }

    pub fn from_name(name: &str) -> Option<Class> {
        Class::ALL.into_iter().find(|c| c.name() == name)
    }

    /// Default weight on a pool of `cpu_slots`; each value says what it is based on. Overridden per machine by `[pool.<name>]`.
    pub fn default_weight(self, cpu_slots: u32) -> ClassWeight {
        // half the pool, fixed: two full natives run side by side (memory fits two at 7 GiB); a cold build (25-40 min) never holds the whole pool while near-no-op natives queue behind it
        let half = (cpu_slots / 2).max(1);
        // cpu_slots - 1: one slot stays free, so a queued light check is never stuck behind a whole-pool grant (`may_bypass`)
        let all_but_one = cpu_slots.saturating_sub(1).max(1);
        // elastic classes start at 4 slots, or the whole elastic range on a pool smaller than that
        let elastic_min = 4.min(all_but_one);
        match self {
            // ninja on a cold graph: job RSS max 7.0 GB (2026-11-16, filter-data-g1)
            Class::NativeFull => ClassWeight {
                cpu_min: half,
                cpu_max: half,
                mem_gib: 7,
            },
            // ninja on a warm graph: RSS max 1.8 GB, rounded up
            Class::NativeIncr => ClassWeight {
                cpu_min: elastic_min,
                cpu_max: all_but_one,
                mem_gib: 2,
            },
            // one cargo run: check's RSS max 5.4 GB over the whole check (an upper bound per step), rounded up
            Class::Cargo => ClassWeight {
                cpu_min: elastic_min,
                cpu_max: all_but_one,
                mem_gib: 6,
            },
            // a runtime gate: tree VmRSS peak (check_gates.rs `peak=`, sampled lower bound) <= 1.83 GiB over every row but `app` (webview-overlay 1830 MiB, window rows ~1 GiB, atld rows < 0.8 GiB; 2026-11-22, land-speed S0), rounded up
            Class::Harness => ClassWeight {
                cpu_min: 4,
                cpu_max: 6,
                mem_gib: 2,
            },
            // a test claim takes its own demand (acquire_demand); the class weight is zero so the queue's head check sees no fixed claim
            Class::Test => ClassWeight {
                cpu_min: 0,
                cpu_max: 0,
                mem_gib: 0,
            },
            // static checks: no measurable memory, one slot
            Class::Light => ClassWeight {
                cpu_min: 1,
                cpu_max: 1,
                mem_gib: 0,
            },
        }
    }
}

/// What one test binary asks the pool: `mem_gib` whole memory slots it reserves (the holder record on them carries `cores`, so every admission counts it), and `cores` of CPU it is expected to use. CPU is a claim, not a slot: no CPU slot is held; `cpu_fits` checks it against `Snapshot::cpu_free`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Demand {
    pub mem_gib: u32,
    pub cores: f64,
}

/// Soft CPU: `cores` fits the free CPU of `Snapshot::cpu_free`. No idle escape: a claim above the free CPU waits (`try_demand_grant` clamps it to the pool, so an idle pool always fits it).
fn cpu_fits(free: f64, cores: f64) -> bool {
    cores <= free + CPU_EPS
}

/// f64 slack on CPU sums: claims are recorded in full precision (`demand_record`), so only the subtraction rounds.
const CPU_EPS: f64 = 1e-9;

/// Demand grants made by this process, numbered: a holder record names one grant. `snapshot` keys holders by record, so grants that shared one (checkout, pid, class) were counted once.
static DEMAND_GRANTS: AtomicU64 = AtomicU64::new(0);

/// The holder record of a demand: the holder's record, the grant's number and its cores (`record_cores` reads them back). Cores in shortest round-trip form: the snapshot reads back the exact claim.
fn demand_record(who: &Path, cores: f64) -> String {
    let grant = DEMAND_GRANTS.fetch_add(1, Ordering::Relaxed);
    format!(
        "{} grant {grant} cores {cores}",
        holder_record(who, Class::Test.name())
    )
}

/// The cores a holder record carries, `None` for a record of a class claim.
fn record_cores(record: &str) -> Option<f64> {
    record.rsplit_once(" cores ")?.1.parse().ok()
}

/// What one grant takes: CPU slots `cpu_min..=cpu_max` (elastic) and `mem_gib` memory slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassWeight {
    pub cpu_min: u32,
    pub cpu_max: u32,
    pub mem_gib: u32,
}

thread_local! {
    /// The grant this thread holds: its holder record and CPU count. Cleared when the grant drops.
    static HELD: RefCell<Option<(String, u32)>> = const { RefCell::new(None) };
}

/// Slots held until drop. `cpu` is the job count for the tool; `mem_gib` is reserved memory.
#[derive(Debug)]
pub struct Grant {
    /// The class name, or `quiet` for [`try_take_all`].
    pub class: &'static str,
    pub cpu: u32,
    /// CPU slots the pool has in total.
    pub cpu_of: u32,
    pub mem_gib: u32,
    /// The slot files: their locks are the reservation, released at once when the grant drops.
    _files: Slots,
    /// Thread-bound: the grant marker is per thread, so the grant must drop on the thread that made it.
    _thread: PhantomData<*const ()>,
}

impl Drop for Grant {
    fn drop(&mut self) {
        let _ = HELD.try_with(|h| h.borrow_mut().take());
    }
}

/// The CPU count of the grant this thread holds: a tool's job count. `None` outside a grant.
pub fn held_jobs() -> Option<u32> {
    HELD.with(|h| h.borrow().as_ref().map(|(_, cpu)| *cpu))
}

/// Admission tier of a queue ticket: served in (tier, arrival) order. Like a scheduler's nice level, but at admission: the pool admits by slots, so priority decides who is admitted next, never what a running grant gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// The maintainer at the main checkout (a game launch, a native the maintainer waits on).
    Interactive,
    /// The land worktree: its verify gates main for everyone.
    Land,
    /// Every other worktree: agents' builds and checks.
    Agent,
}

impl Tier {
    /// Derived from the checkout, no flag or environment: the main checkout is the maintainer's (agents never build there, project rule), the land worktree is land's, every other checkout an agent's. A path that is no checkout (tests, a broken git dir) is an agent's: no tier is gained by failing.
    pub fn of(who: &Path) -> Tier {
        match crate::out::checkout_id(who).as_deref() {
            Ok(crate::out::MAIN_ID) => Tier::Interactive,
            Ok(crate::out::LAND_ID) => Tier::Land,
            _ => Tier::Agent,
        }
    }

    /// The ticket name's prefix: names sort as (tier, arrival) for every reader. An agent's name is the pre-tier format (`<nanos:020>-...`, today `01...`) unchanged, so agent tickets of xtask binaries older than tiers interleave with new ones by arrival; `0-` and `0.` sort before any `01...`. ! Never give agents a prefix that sorts after digits: old binaries' later tickets would then pass every new agent ticket until promotion.
    fn prefix(self) -> &'static str {
        match self {
            Tier::Interactive => "0-",
            Tier::Land => "0.",
            Tier::Agent => "",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Tier::Interactive => "interactive",
            Tier::Land => "land",
            Tier::Agent => "agent",
        }
    }
}

/// Grants admitted ahead of an earlier-arrived live ticket (by tier or by promotion), and tickets promoted for waiting past `starve_after_s`, in this process: the counters the log lines carry.
pub static ADMITTED_AHEAD: AtomicU64 = AtomicU64::new(0);
pub static PROMOTED: AtomicU64 = AtomicU64::new(0);
/// Grants of the reserved interactive slot in this process ([`try_reserved`]).
pub static RESERVED_GRANTS: AtomicU64 = AtomicU64::new(0);
/// Queue time of the grants that queued, per pool dir, in this process. One write per queued grant, in [`wait_place`]; a step's share is a difference of two reads ([`pool_waits_so_far`]).
static POOL_WAITS: Mutex<BTreeMap<PathBuf, PoolWaits>> = Mutex::new(BTreeMap::new());

/// The queued grants of workspace `ws`'s pool in this process so far.
pub fn pool_waits_so_far(ws: &Path) -> PoolWaits {
    let tally = POOL_WAITS.lock().unwrap_or_else(PoisonError::into_inner);
    tally.get(&dir(ws)).copied().unwrap_or_default()
}

/// The one write per queued grant: the queue time its grant line printed.
fn record_pool_wait(pool_dir: &Path, took: Duration) {
    let mut tally = POOL_WAITS.lock().unwrap_or_else(PoisonError::into_inner);
    let waits = tally.entry(pool_dir.to_path_buf()).or_default();
    waits.count += 1;
    waits.total += took;
}

/// Takes `class` for checkout `who` in workspace `ws`, waiting its turn ([`Tier::of`] `who`). Prints the wait once (`pool: ...`) and the grant when it waited.
pub fn acquire(ws: &Path, who: &Path, class: Class) -> Result<Grant> {
    acquire_with(ws, who, class, Tier::of(who), POLL, &mut |line| {
        println!("{line}")
    })
}

/// [`acquire`], its `pool: ...` lines on stderr: for a caller whose stdout is a verdict channel (check_gates.rs: the gates step's stdout leads check's failure text).
pub fn acquire_quiet_stdout(ws: &Path, who: &Path, class: Class) -> Result<Grant> {
    acquire_with(ws, who, class, Tier::of(who), POLL, &mut |line| {
        eprintln!("{line}")
    })
}

/// [`acquire`] split at the queue: [`enqueue`] takes the place now, [`Queued::wait`] waits for its grant on the thread that will hold it. The queue serves places in the order they were taken, so the caller's order is the pool's order.
pub struct Queued {
    pool: PoolConfig,
    dir: PathBuf,
    queue: PathBuf,
    class: Class,
    tier: Tier,
    w: ClassWeight,
    record: String,
    /// `None` for light: it queues only when it would take a slot the head needs (`bypass_allowed`)
    ticket: Option<Ticket>,
    /// a test claim's demand ([`acquire_demand`]); `None` for a class
    demand: Option<Demand>,
    /// the wait's start: `after N s` and the starvation bound count from here
    started: Instant,
}

/// Takes `class`'s place for checkout `who` in workspace `ws` without waiting ([`Tier::of`] `who`). Dropped unwaited, the place leaves the queue.
pub fn enqueue(ws: &Path, who: &Path, class: Class) -> Result<Queued> {
    enqueue_with(ws, who, class, Tier::of(who), None)
}

/// Takes `d` for checkout `who` in workspace `ws`, waiting its turn in the queue ([`enqueue_demand`]): memory slots as `d` says, CPU as a soft claim ([`cpu_fits`]).
pub fn acquire_demand(ws: &Path, who: &Path, d: Demand) -> Result<Grant> {
    enqueue_demand(ws, who, d)?.wait(POLL, &mut |line| eprintln!("{line}"))
}

/// Takes `d`'s place for checkout `who` in workspace `ws` without waiting ([`Tier::of`] `who`): the queue serves places in the order taken, as for the classes. A demand larger than the pool's shared memory is refused, and so is one reserving no memory: its cores live only in its memory slots' holder records.
pub fn enqueue_demand(ws: &Path, who: &Path, d: Demand) -> Result<Queued> {
    ensure!(
        d.mem_gib >= 1,
        "pool: a demand reserves at least 1 GiB (its cores are seen only through its memory slots)"
    );
    enqueue_with(ws, who, Class::Test, Tier::of(who), Some(d))
}

fn enqueue_with(
    ws: &Path,
    who: &Path,
    class: Class,
    tier: Tier,
    demand: Option<Demand>,
) -> Result<Queued> {
    let pool = ws_config::load(ws)?.pool;
    let w = match demand {
        Some(d) => ClassWeight {
            cpu_min: 0,
            cpu_max: 0,
            mem_gib: d.mem_gib,
        },
        None => pool.classes[&class],
    };
    fits(&pool, class, w)?;
    let dir = dir(ws);
    let queue = dir.join("queue");
    std::fs::create_dir_all(&queue).with_context(|| format!("creating {}", queue.display()))?;
    check_nesting(&pool, &dir)?;
    let record = match demand {
        Some(d) => demand_record(who, d.cores),
        None => holder_record(who, class.name()),
    };
    // heavy work queues at once; light queues only when it would take a slot the head needs (`bypass_allowed`)
    let ticket = match class {
        Class::Light => None,
        _ => Some(Ticket::new(&queue, std::process::id(), class, tier)?),
    };
    Ok(Queued {
        pool,
        dir,
        queue,
        class,
        tier,
        w,
        record,
        ticket,
        demand,
        started: Instant::now(),
    })
}

fn acquire_with(
    ws: &Path,
    who: &Path,
    class: Class,
    tier: Tier,
    poll: Duration,
    report: &mut dyn FnMut(&str),
) -> Result<Grant> {
    enqueue_with(ws, who, class, tier, None)?.wait(poll, report)
}

impl Queued {
    /// Waits for the grant on the calling thread, which holds it: `poll` between tries, `report` gets each `pool:` line.
    pub fn wait(self, poll: Duration, report: &mut dyn FnMut(&str)) -> Result<Grant> {
        wait_place(self, poll, report)
    }
}

fn wait_place(queued: Queued, poll: Duration, report: &mut dyn FnMut(&str)) -> Result<Grant> {
    let Queued {
        pool,
        dir,
        queue,
        class,
        tier,
        w,
        record,
        mut ticket,
        demand,
        started,
    } = queued;
    let starve_after = Duration::from_secs(pool.starve_after_s.value.into());
    let mut waited = false;
    // the one grant constructor: a grant that queued writes its queue time here, the value its grant line printed
    let grant =
        |cpu: u32, mem_gib: u32, queued: Option<Duration>, files: Vec<Slot>, record: String| {
            HELD.with(|h| *h.borrow_mut() = Some((record, cpu)));
            if let Some(took) = queued {
                record_pool_wait(&dir, took);
            }
            Grant {
                class: class.name(),
                cpu,
                cpu_of: pool.cpu_slots.value,
                mem_gib,
                _files: Slots {
                    dir: dir.clone(),
                    files,
                },
                _thread: PhantomData,
            }
        };
    let watch = watch(&dir, &queue, report);
    loop {
        // read before the try: a change during it moves the counter, so the wait below returns at once
        let seen = watch.as_ref().map_or(0, |w| w.seen());
        // the reserved slot first: it exists for this request, and taking it leaves the shared slots to the queue
        if class == Class::Light
            && tier == Tier::Interactive
            && let Some(files) = try_reserved(&dir, &pool, &record)?
        {
            let n = RESERVED_GRANTS.fetch_add(1, Ordering::Relaxed) + 1;
            let queued = waited.then(|| started.elapsed());
            report(&format!(
                "pool: light tier interactive granted the reserved slot cpu 1 mem {} after {:.1} s (reserved_grants={n})",
                w.mem_gib,
                queued.unwrap_or_default().as_secs_f64()
            ));
            drop(ticket);
            return Ok(grant(1, w.mem_gib, queued, files, record));
        }
        // starvation bound: a ticket waiting past it joins the top tier at its arrival, so later interactive tickets queue behind it
        if let Some(t) = &mut ticket
            && t.tier != Tier::Interactive
            && started.elapsed() >= starve_after
        {
            t.promote(&queue)?;
            PROMOTED.fetch_add(1, Ordering::Relaxed);
            report(&format!(
                "pool: {} ticket promoted from tier {} after {:.1} s (starve_after_s {})",
                class.name(),
                tier.name(),
                started.elapsed().as_secs_f64(),
                pool.starve_after_s.value
            ));
        }
        let tickets = live_tickets(&queue)?;
        let queue_state = if let Some(t) = &ticket {
            Some(queue_position(&tickets, &t.name))
        } else if bypass_allowed(&dir, &pool, &tickets, report)? {
            None
        } else {
            ticket = Some(Ticket::new(&queue, std::process::id(), class, tier)?);
            continue;
        };
        // the head gathers; nobody behind it is served: queue order holds among tickets that fit (the gates lane starts its longest row first), and a grant removes the head's ticket, which wakes the next at once
        if queue_state.is_none_or(|(ahead, _)| ahead == 0)
            && let Some((cpu, files)) = granted(&dir, &pool, w, demand, &record)?
        {
            if let Some(t) = &ticket {
                let passed = passed_earlier(&tickets, &t.name);
                if passed > 0 {
                    ADMITTED_AHEAD.fetch_add(1, Ordering::Relaxed);
                    report(&format!(
                        "pool: {} tier {} admitted ahead of {passed} earlier ticket(s)",
                        class.name(),
                        t.tier.name()
                    ));
                }
            }
            let queued = waited.then(|| started.elapsed());
            if let Some(took) = queued {
                report(&format!(
                    "pool: {} granted cpu {cpu} mem {} after {:.1} s",
                    class.name(),
                    w.mem_gib,
                    took.as_secs_f64()
                ));
            }
            drop(ticket);
            return Ok(grant(cpu, w.mem_gib, queued, files, record));
        }
        if !waited {
            waited = true;
            let snap = snapshot(&dir, &pool)?;
            report(&wait_line(class, w, &pool, &snap, queue_state));
        }
        match &watch {
            Some(w) => w.wait_past(seen, poll),
            None => std::thread::sleep(poll),
        }
    }
}

/// Every slot of the pool without waiting: a quiet window (no leaf build runs while it is held). `Err(line)` names the holders when any slot is taken; the slots taken are released again. A running demand holds memory slots, so its cores refuse the window too.
pub fn try_take_all(ws: &Path, who: &Path) -> Result<std::result::Result<Grant, String>> {
    let pool = ws_config::load(ws)?.pool;
    let dir = dir(ws);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    check_nesting(&pool, &dir)?;
    let record = holder_record(who, "quiet");
    let _try = release_lock(&dir, Mode::Shared)?;
    let Some(locked) = try_lock_all(all_slots(&dir, &pool))? else {
        let snap = snapshot(&dir, &pool)?;
        return Ok(Err(format!(
            "pool: quiet window refused; held: {}",
            snap.held_list()
        )));
    };
    let files = hold(locked, &record)?;
    let cpu = pool.cpu_slots.value;
    HELD.with(|h| *h.borrow_mut() = Some((record, cpu)));
    Ok(Ok(Grant {
        class: "quiet",
        cpu,
        cpu_of: cpu,
        mem_gib: pool.mem_gib.value,
        _files: Slots { dir, files },
        _thread: PhantomData,
    }))
}

/// The grant of an undecided gate row's rerun: every slot (`quiet`) when the pool is idle, else the row's demand `d`, waiting its turn. The refusal (`pool: quiet window refused`) goes to stderr.
pub fn acquire_rerun(ws: &Path, who: &Path, d: Demand) -> Result<Grant> {
    match try_take_all(ws, who)? {
        Ok(quiet) => Ok(quiet),
        Err(held) => {
            eprintln!("{held}");
            acquire_demand(ws, who, d)
        }
    }
}

/// The demands' budget of workspace `ws`: the shared memory GiB a demand may reserve, and the CPU slots (`[pool]`).
pub fn demand_budget(ws: &Path) -> Result<(u32, u32)> {
    let pool = ws_config::load(ws)?.pool;
    Ok((shared_mem(&pool), pool.cpu_slots.value))
}

/// The CPU slots a class's grant claims at least (`[pool.<class>]` cpu_min): a runtime gate row's CPU claim never goes below the harness share (check_gates.rs `plan_of`).
pub fn class_cpu_min(ws: &Path, class: Class) -> Result<u32> {
    Ok(ws_config::load(ws)?.pool.classes[&class].cpu_min)
}

/// The pool directory of workspace `ws`.
pub fn dir(ws: &Path) -> PathBuf {
    ws.join("cache").join("build-pool")
}

fn slot(dir: &Path, kind: &str, index: u32) -> PathBuf {
    dir.join(format!("{kind}-{index}"))
}

/// Every slot file, the reserved ones included (nesting check, quiet window).
fn all_slots(dir: &Path, pool: &PoolConfig) -> Vec<PathBuf> {
    (1..=pool.cpu_slots.value)
        .map(|i| slot(dir, "cpu", i))
        .chain((1..=shared_mem(pool)).map(|i| slot(dir, "mem", i)))
        .chain(reserved_slots(dir, pool))
        .collect()
}

/// The reserved interactive slot's files: one CPU slot beyond `cpu_slots`, and the `light` class's `mem_gib` memory slots, carved out of `mem_gib` (the memory budget is the WSL cap, so it is not raised).
fn reserved_slots(dir: &Path, pool: &PoolConfig) -> Vec<PathBuf> {
    std::iter::once(slot(dir, "cpu-interactive", 1))
        .chain((1..=reserved_mem(pool)).map(|i| slot(dir, "mem-interactive", i)))
        .collect()
}

fn reserved_mem(pool: &PoolConfig) -> u32 {
    pool.classes[&Class::Light].mem_gib
}

/// Memory slots every class shares: `mem_gib` less the reserved slot's.
fn shared_mem(pool: &PoolConfig) -> u32 {
    pool.mem_gib.value.saturating_sub(reserved_mem(pool))
}

/// Every reserved file at once, or none; only interactive light asks (`acquire_with`).
fn try_reserved(dir: &Path, pool: &PoolConfig, record: &str) -> Result<Option<Vec<Slot>>> {
    let _try = release_lock(dir, Mode::Shared)?;
    let Some(locked) = try_lock_all(reserved_slots(dir, pool))? else {
        return Ok(None);
    };
    Ok(Some(hold(locked, record)?))
}

/// Locks every slot of `paths`, or none ([`Locked`]: a refusal writes nothing).
fn try_lock_all(paths: Vec<PathBuf>) -> Result<Option<Vec<Locked>>> {
    let mut locked = Vec::new();
    for path in paths {
        match try_lock(&path)? {
            Some(l) => locked.push(l),
            None => return Ok(None),
        }
    }
    Ok(Some(locked))
}

fn holder_record(who: &Path, class: &str) -> String {
    format!("{} pid {} class {class}", who.display(), std::process::id())
}

/// The pid a holder record names: `<who> pid <pid> class <class>`.
fn record_pid(record: &str) -> Option<u32> {
    record
        .rsplit_once(" class ")?
        .0
        .rsplit_once(" pid ")?
        .1
        .parse()
        .ok()
}

fn fits(pool: &PoolConfig, class: Class, w: ClassWeight) -> Result<()> {
    ensure!(
        w.cpu_min <= pool.cpu_slots.value,
        "pool: class {} needs cpu_min {} but the pool has {} CPU slots ([pool] cpu_slots)",
        class.name(),
        w.cpu_min,
        pool.cpu_slots.value
    );
    ensure!(
        w.mem_gib <= shared_mem(pool),
        "pool: class {} reserves {} GiB but the pool shares {} ([pool] mem_gib less the reserved slot's light mem_gib)",
        class.name(),
        w.mem_gib,
        shared_mem(pool)
    );
    Ok(())
}

/// Refuses an acquire made by a thread that holds a grant, or by a process with a holder among its ancestors: that waiter would wait for slots its own holder keeps.
fn check_nesting(pool: &PoolConfig, dir: &Path) -> Result<()> {
    if let Some((rec, _)) = HELD.with(|h| h.borrow().clone()) {
        bail!("pool: nested admission refused (held by {rec})");
    }
    let ancestors = ancestors();
    if ancestors.is_empty() {
        return Ok(());
    }
    for path in all_slots(dir, pool) {
        if let Some(rec) = probe(&path)?
            && record_pid(&rec).is_some_and(|pid| ancestors.contains(&pid))
        {
            bail!("pool: nested admission refused (held by {rec})");
        }
    }
    Ok(())
}

/// Parent pids up to init, from `/proc` (Linux).
fn ancestors() -> Vec<u32> {
    let mut out = Vec::new();
    let mut pid = std::process::id();
    while out.len() < MAX_DEPTH {
        let Some(ppid) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| parent_pid(&s))
        else {
            break;
        };
        if ppid <= 1 {
            break;
        }
        out.push(ppid);
        pid = ppid;
    }
    out
}

/// The ppid field of a `/proc/<pid>/stat` line; the command name is in parentheses and may hold spaces or `)`.
fn parent_pid(stat: &str) -> Option<u32> {
    let after = stat.get(stat.rfind(')')? + 2..)?;
    after.split_whitespace().nth(1)?.parse().ok()
}

/// One queue entry ([`crate::ticket`]): named by tier, then arrival, so names sort in (tier, arrival) order; the payload is the class name.
struct Ticket {
    t: crate::ticket::Ticket,
    name: String,
    tier: Tier,
}

impl Ticket {
    fn new(queue: &Path, pid: u32, class: Class, tier: Tier) -> Result<Ticket> {
        let t = crate::ticket::Ticket::new(queue, tier.prefix(), pid, class.name())?;
        Ok(Ticket {
            name: t.name.clone(),
            t,
            tier,
        })
    }

    /// Moves the ticket into the top tier, keeping its arrival.
    fn promote(&mut self, queue: &Path) -> Result<()> {
        let name = format!("{}{}", Tier::Interactive.prefix(), arrival(&self.name));
        self.t.rename(queue, name.clone())?;
        self.name = name;
        self.tier = Tier::Interactive;
        Ok(())
    }
}

/// A ticket name without its tier prefix: `<nanos>-<pid>-<seq>`, the arrival order. An agent's name is all arrival.
fn arrival(name: &str) -> &str {
    [Tier::Interactive, Tier::Land]
        .into_iter()
        .find_map(|t| name.strip_prefix(t.prefix()))
        .unwrap_or(name)
}

/// Live tickets that arrived before `me` but sort after it: the ones a grant to `me` passes.
fn passed_earlier<T>(tickets: &[(String, T)], me: &str) -> usize {
    tickets
        .iter()
        .filter(|(name, _)| name.as_str() > me && arrival(name) < arrival(me))
        .count()
}

/// The live tickets, oldest first, each with the class its waiter wrote (`None` when unreadable or unknown).
fn live_tickets(queue: &Path) -> Result<Vec<(String, Option<Class>)>> {
    Ok(crate::ticket::live(queue)?
        .into_iter()
        .map(|(name, payload)| (name, Class::from_name(&payload)))
        .collect())
}

/// (live tickets ordered before `me`, all live tickets); `me` is a ticket's file name.
fn queue_position<T>(tickets: &[(String, T)], me: &str) -> (usize, usize) {
    crate::ticket::position(tickets, me)
}

/// One slot's exclusive lock, no holder record yet: the reservation while a try gathers its whole request. Taken on a read-only fd, so dropping it (a try short of its request) closes no write fd and makes no wake event ([`watch`]).
struct Locked {
    path: PathBuf,
    lock: Flock,
}

/// Locks one slot without waiting; writes nothing ([`Locked`]). The only write is a slot file's first creation, once per file's life.
fn try_lock(path: &Path) -> Result<Option<Locked>> {
    let open_ro = || OpenOptions::new().read(true).open(path);
    let file = match open_ro() {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // a slot's first use: one write close, once per slot file's life
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .with_context(|| format!("creating {}", path.display()))?;
            open_ro()
        }
        other => other,
    }
    .with_context(|| format!("opening {}", path.display()))?;
    Ok(Flock::try_take(file, Mode::Exclusive)
        .with_context(|| format!("flock {}", path.display()))?
        .map(|lock| Locked {
            path: path.to_owned(),
            lock,
        }))
}

/// Turns a whole request's locks into held slots: writes `record` into each through a second, writable fd, kept open until release ([`Slot`]). Called only once every slot of the request is locked, so a try that cannot be granted whole writes nothing.
/// Closing that write fd is the pool's wake event ([`watch`]): a grant makes one per slot at its release, a refused or short try none -- waiters never wake each other (nor themselves) in a loop.
/// A reader may see a record half-written or the previous holder's until this runs, which costs a garbled wait line or a briefly overstated demand, nothing else.
fn hold(locked: Vec<Locked>, record: &str) -> Result<Vec<Slot>> {
    locked
        .into_iter()
        .map(|Locked { path, lock }| {
            let mut rec = OpenOptions::new()
                .write(true)
                .open(&path)
                .with_context(|| format!("opening {}", path.display()))?;
            rec.set_len(0)?;
            rec.write_all(record.as_bytes())?;
            Ok(Slot {
                _lock: lock,
                _record: rec,
            })
        })
        .collect()
}

/// A grant's slots. Released under the pool's release lock held exclusive ([`release_lock`]): a try holds it shared around its snapshot and takes, so it sees the grant whole or gone, never half released
/// (a waiter woken by the first freed slot sized its grant on the partial free CPU: a 15-slot cargo release gave the next harness cpu 4-5 instead of 6). A kill leaves the closes to the kernel, unlocked.
#[derive(Debug)]
struct Slots {
    dir: PathBuf,
    files: Vec<Slot>,
}

impl Drop for Slots {
    fn drop(&mut self) {
        // open, never create: a release must not leave a file behind in a pool dir being removed (the try that made this grant created the lock). No lock (dir gone, flock error): the slots still free, one by one
        let _release = OpenOptions::new()
            .read(true)
            .open(self.dir.join(RELEASE_LOCK))
            .ok()
            .and_then(|f| Flock::take(f, Mode::Exclusive).ok());
        self.files.clear();
    }
}

const RELEASE_LOCK: &str = "release.lock";

/// The pool-wide release lock [`RELEASE_LOCK`] in `mode`, blocking, made on first use (tries only: [`Slots`] never creates it). Opened read-only like a slot ([`try_lock`]): a write close is the pool's wake event, so only its first use makes one.
fn release_lock(dir: &Path, mode: Mode) -> Result<Flock> {
    let path = dir.join(RELEASE_LOCK);
    let open_ro = || OpenOptions::new().read(true).open(&path);
    let file = match open_ro() {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            open_ro()
        }
        other => other,
    }
    .with_context(|| format!("opening {}", path.display()))?;
    Flock::take(file, mode).with_context(|| format!("flock {}", path.display()))
}

/// One held slot. Field order is drop order: the lock is released first, then the writable fd closes, so the wake event comes after the slot is free (on SIGKILL the kernel closes fds in fd order, the lock's fd first; a reorder costs one backstop).
#[derive(Debug)]
struct Slot {
    _lock: Flock,
    _record: File,
}

/// `Some(holder record)` when a holder has the slot, `None` when it is free. Takes nothing.
fn probe(path: &Path) -> Result<Option<String>> {
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    match Flock::try_take(file, Mode::Shared)
        .with_context(|| format!("flock {}", path.display()))?
    {
        Some(_free) => Ok(None),
        None => Ok(Some(
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .trim()
                .to_owned(),
        )),
    }
}

/// Locks up to `want` free slots of `kind` (1..=`count`), in index order, appending to `locked`; returns how many it got.
fn lock_up_to(
    dir: &Path,
    kind: &str,
    count: u32,
    want: u32,
    locked: &mut Vec<Locked>,
) -> Result<u32> {
    let mut got = 0;
    for i in 1..=count {
        if got == want {
            break;
        }
        if let Some(l) = try_lock(&slot(dir, kind, i))? {
            locked.push(l);
            got += 1;
        }
    }
    Ok(got)
}

/// The whole request at once, or nothing: `mem_gib` memory slots, then CPU slots up to `cpu_max` and the free CPU (`Snapshot::class_cpu`), at least `cpu_min`. Slots are locked first and recorded only once the request is whole ([`hold`]); a short try drops its locks, writing nothing.
fn try_grant(
    dir: &Path,
    pool: &PoolConfig,
    w: ClassWeight,
    record: &str,
) -> Result<Option<(u32, Vec<Slot>)>> {
    // one snapshot before any take: running demands' cores come off the free slots
    let cap = w.cpu_max.min(snapshot(dir, pool)?.class_cpu());
    let mut locked = Vec::new();
    if lock_up_to(dir, "mem", shared_mem(pool), w.mem_gib, &mut locked)? < w.mem_gib {
        return Ok(None);
    }
    let cpu = lock_up_to(dir, "cpu", pool.cpu_slots.value, cap, &mut locked)?;
    if cpu < w.cpu_min {
        return Ok(None);
    }
    Ok(Some((cpu, hold(locked, record)?)))
}

/// One attempt's grant: a class's whole request ([`try_grant`]), or a demand's ([`try_demand_grant`]).
fn granted(
    dir: &Path,
    pool: &PoolConfig,
    w: ClassWeight,
    demand: Option<Demand>,
    record: &str,
) -> Result<Option<(u32, Vec<Slot>)>> {
    let _try = release_lock(dir, Mode::Shared)?;
    match demand {
        Some(d) => try_demand_grant(dir, pool, d, record),
        None => try_grant(dir, pool, w, record),
    }
}

/// The memory slots at once when the claim fits the free CPU (`cpu_fits` on `Snapshot::cpu_free`, one snapshot). A claim above the pool is clamped to it. The CPU count is the clamped cores rounded up (the tool's job count); no CPU slot is held.
fn try_demand_grant(
    dir: &Path,
    pool: &PoolConfig,
    d: Demand,
    record: &str,
) -> Result<Option<(u32, Vec<Slot>)>> {
    let snap = snapshot(dir, pool)?;
    let cores = d.cores.min(f64::from(pool.cpu_slots.value));
    if !cpu_fits(snap.cpu_free(), cores) {
        return Ok(None);
    }
    Ok(try_demand(dir, pool, d, record)?.map(|files| (cores.ceil().max(1.0) as u32, files)))
}

/// `d.mem_gib` memory slots at once, or none: locked first, recorded only when all are held ([`hold`]); a lock that loses a race leaves the try short, and its locks drop unwritten.
fn try_demand(dir: &Path, pool: &PoolConfig, d: Demand, record: &str) -> Result<Option<Vec<Slot>>> {
    let mut locked = Vec::new();
    if lock_up_to(dir, "mem", shared_mem(pool), d.mem_gib, &mut locked)? < d.mem_gib {
        return Ok(None);
    }
    Ok(Some(hold(locked, record)?))
}

/// What the pool holds right now: free slots per kind, and holders by record.
#[derive(Debug, Default)]
struct Snapshot {
    free_cpu: u32,
    free_mem: u32,
    /// holder record -> (CPU slots, memory slots)
    held: BTreeMap<String, (u32, u32)>,
}

impl Snapshot {
    /// The running demands' cores: each holder record once, however many memory slots it holds.
    fn running_cores(&self) -> f64 {
        self.held.keys().filter_map(|rec| record_cores(rec)).sum()
    }

    /// Free CPU for admission: free CPU slots less the running demands' cores. The one reader of held CPU: class grants (`try_grant`), demand fits (`try_demand_grant`), light's bypass (`may_bypass`) and the wait line read it.
    fn cpu_free(&self) -> f64 {
        f64::from(self.free_cpu) - self.running_cores()
    }

    /// Whole CPU slots a class grant may take: `cpu_free`, floored.
    fn class_cpu(&self) -> u32 {
        (self.cpu_free() + CPU_EPS).floor().max(0.0) as u32
    }

    fn held_list(&self) -> String {
        if self.held.is_empty() {
            return "none".to_owned();
        }
        self.held
            .iter()
            .map(|(rec, (cpu, mem))| format!("{rec} cpu {cpu} mem {mem}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Light may take a free CPU slot past the queue head only when the head could not use it: its memory is short, or it still keeps `cpu_min` free after the take.
fn may_bypass(head: ClassWeight, snap: &Snapshot) -> bool {
    head.mem_gib > snap.free_mem || snap.class_cpu() > head.cpu_min
}

/// Times this process queued light behind a head ticket whose class it could not read (`bypass_allowed`); printed in that line.
static UNKNOWN_HEAD_FIFO: AtomicU64 = AtomicU64::new(0);

/// Light may bypass the queue with no queue, or when `may_bypass` holds against the head's class.
/// An unknown head class makes light queue (FIFO is always safe), logged and counted. Not unrepresentable: tickets are files shared by every checkout's xtask, so a head written by another version may name a class this one lacks.
fn bypass_allowed(
    dir: &Path,
    pool: &PoolConfig,
    tickets: &[(String, Option<Class>)],
    report: &mut dyn FnMut(&str),
) -> Result<bool> {
    let Some((name, head)) = tickets.first() else {
        return Ok(true);
    };
    let Some(class) = head else {
        let n = UNKNOWN_HEAD_FIFO.fetch_add(1, Ordering::Relaxed) + 1;
        report(&format!(
            "pool: light queues FIFO: head ticket {name} has a class this xtask cannot read (unknown_head_fifo={n})"
        ));
        return Ok(false);
    };
    Ok(may_bypass(pool.classes[class], &snapshot(dir, pool)?))
}

fn snapshot(dir: &Path, pool: &PoolConfig) -> Result<Snapshot> {
    let mut s = Snapshot::default();
    for i in 1..=pool.cpu_slots.value {
        match probe(&slot(dir, "cpu", i))? {
            None => s.free_cpu += 1,
            Some(rec) => s.held.entry(rec).or_default().0 += 1,
        }
    }
    for i in 1..=shared_mem(pool) {
        match probe(&slot(dir, "mem", i))? {
            None => s.free_mem += 1,
            Some(rec) => s.held.entry(rec).or_default().1 += 1,
        }
    }
    // the reserved slot's holder is listed (`reserved`), its files never counted free: no shared request can use them
    if let Some(rec) = probe(&slot(dir, "cpu-interactive", 1))? {
        s.held.entry(format!("{rec} reserved")).or_default().0 += 1;
    }
    for i in 1..=reserved_mem(pool) {
        if let Some(rec) = probe(&slot(dir, "mem-interactive", i))? {
            s.held.entry(format!("{rec} reserved")).or_default().1 += 1;
        }
    }
    Ok(s)
}

fn wait_line(
    class: Class,
    w: ClassWeight,
    pool: &PoolConfig,
    snap: &Snapshot,
    queue: Option<(usize, usize)>,
) -> String {
    let queue = match queue {
        Some((ahead, queued)) => format!("queue {queued} ({ahead} ahead)"),
        None => "queue bypassed".to_owned(),
    };
    format!(
        "pool: {} wants cpu >={} mem {} GiB, free cpu {}/{} mem {}/{}, {queue}; held: {}",
        class.name(),
        w.cpu_min,
        w.mem_gib,
        snap.class_cpu(),
        pool.cpu_slots.value,
        snap.free_mem,
        shared_mem(pool),
        snap.held_list()
    )
}

/// Per-build-dir lock `<workspace>/cache/build-pool/ws-<id>.lock`. Every process that resolves build dir `id` (`out::out_dir`) holds it shared until it exits; making, deleting and pruning the dir take it exclusive, so a dir is never changed under a build. Freed by the kernel on exit or SIGKILL, like the slots.
/// Covers only xtask processes: cargo runs that xtask does not wrap are invisible to it.
pub fn dir_lock_path(ws: &Path, id: &str) -> PathBuf {
    dir(ws).join(format!("ws-{id}.lock"))
}

/// A held dir lock; dropping it (or the process dying) releases it.
#[derive(Debug)]
pub struct DirLock {
    _held: Flock,
}

fn open_dir_lock(ws: &Path, id: &str) -> Result<(PathBuf, File)> {
    let p = dir_lock_path(ws, id);
    std::fs::create_dir_all(dir(ws)).with_context(|| format!("creating {}", dir(ws).display()))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&p)
        .with_context(|| format!("opening {}", p.display()))?;
    Ok((p, file))
}

/// Takes `op` on `id`'s lock; when it would block, `on_wait` runs once and the call waits.
fn take_dir(ws: &Path, id: &str, shared: bool, on_wait: impl FnOnce()) -> Result<DirLock> {
    let (p, file) = open_dir_lock(ws, id)?;
    let mode = if shared {
        Mode::Shared
    } else {
        Mode::Exclusive
    };
    // a probe that fails leaves the lock untaken, so the file is reopened for the wait
    if let Some(held) =
        Flock::try_take(file, mode).with_context(|| format!("flock {}", p.display()))?
    {
        return Ok(DirLock { _held: held });
    }
    on_wait();
    let (p, file) = open_dir_lock(ws, id)?;
    let held = Flock::take(file, mode).with_context(|| format!("flock {}", p.display()))?;
    Ok(DirLock { _held: held })
}

/// Shared hold on build dir `id`: any number of builds at once; waits (after `on_wait`) only while the dir is being made, deleted or pruned.
pub fn hold_dir(ws: &Path, id: &str, on_wait: impl FnOnce()) -> Result<DirLock> {
    take_dir(ws, id, true, on_wait)
}

/// Exclusive hold on build dir `id` for making it: waits (after `on_wait`) for every holder.
pub fn lock_dir(ws: &Path, id: &str, on_wait: impl FnOnce()) -> Result<DirLock> {
    take_dir(ws, id, false, on_wait)
}

/// Exclusive hold on build dir `id`, without waiting: `None` when a build holds it or another prune runs.
pub fn try_lock_dir(ws: &Path, id: &str) -> Result<Option<DirLock>> {
    let (p, file) = open_dir_lock(ws, id)?;
    Ok(Flock::try_take(file, Mode::Exclusive)
        .with_context(|| format!("flock {}", p.display()))?
        .map(|held| DirLock { _held: held }))
}

#[cfg(test)]
mod demand_tests {
    use super::*;

    /// A pool of `cpu` slots and `mem` GiB under workspace `name`, its pool dir made.
    fn pool(name: &str, cpu: u32, mem: u32) -> (PathBuf, PoolConfig) {
        let ws =
            std::env::temp_dir().join(format!("build-pool-demand-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).expect("workspace");
        std::fs::write(
            ws.join("workspace.toml"),
            format!("[pool]\ncpu_slots = {cpu}\nmem_gib = {mem}\n"),
        )
        .expect("workspace.toml");
        std::fs::create_dir_all(dir(&ws)).expect("pool dir");
        let pool = ws_config::load(&ws).expect("config").pool;
        (ws, pool)
    }

    /// The CPU claim is checked against the free CPU alone, busy or idle: an exact fit fits, a claim above it waits (no idle escape). The float sum is exact within CPU_EPS.
    /// Derivation: 4 free admits 1 and 4 cores, refuses 4.5 and 9; 16 - 7.84 = 8.16 by hand.
    #[test]
    fn a_demand_fits_the_free_cpu_only() {
        assert!(cpu_fits(4.0, 1.0));
        assert!(cpu_fits(4.0, 4.0), "exact fit");
        assert!(!cpu_fits(4.0, 4.5), "4.5 cores on 4 free wait");
        assert!(!cpu_fits(4.0, 9.0), "9 cores on 4 free wait");
        assert!(
            cpu_fits(16.0 - 7.84, 8.16),
            "16 - 7.84 = 8.16 free: exact fit"
        );
    }

    /// A demand takes whole GiB slots or none: a refused demand leaves no partial hold, so the next smaller one still fits.
    #[test]
    fn a_demand_takes_whole_gib_slots_or_none() {
        let (ws, pool) = pool("slots", 4, 10);
        let dir = dir(&ws);
        let d = |mem_gib, cores| Demand { mem_gib, cores };
        let six = try_demand(&dir, &pool, d(6, 1.0), "a")
            .expect("probe")
            .expect("6 fits 10");
        let five = try_demand(&dir, &pool, d(5, 1.0), "b").expect("probe");
        assert!(five.is_none(), "6 + 5 cannot");
        let four = try_demand(&dir, &pool, d(4, 1.0), "c").expect("probe");
        assert!(four.is_some(), "6 + 4 fit: the refused 5 held nothing");
        drop((six, four));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// The holder record carries the demand's cores; a snapshot reads them back, once per holder however many slots it holds.
    #[test]
    fn a_demand_holders_cores_read_back() {
        let (ws, pool) = pool("cores", 4, 10);
        let dir = dir(&ws);
        let record = demand_record(Path::new("/nowhere/checkout"), 3.5);
        assert_eq!(record_cores(&record), Some(3.5));
        let held = try_demand(
            &dir,
            &pool,
            Demand {
                mem_gib: 2,
                cores: 3.5,
            },
            &record,
        )
        .expect("probe")
        .expect("2 fits");
        let snap = snapshot(&dir, &pool).expect("snapshot");
        assert_eq!(snap.running_cores(), 3.5);
        drop(held);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// Two demands of one checkout in one process are two holders: the snapshot counts both cores. (Records named by checkout, pid and class alone made them one holder, so the CPU target never saw the second.)
    #[test]
    fn two_demands_of_one_checkout_count_twice() {
        let (ws, pool) = pool("two-demands", 8, 10);
        let dir = dir(&ws);
        let who = Path::new("/nowhere/checkout");
        let (first, second) = (demand_record(who, 3.5), demand_record(who, 3.5));
        let held = [
            try_demand(
                &dir,
                &pool,
                Demand {
                    mem_gib: 2,
                    cores: 3.5,
                },
                &first,
            )
            .expect("probe")
            .expect("2 fits"),
            try_demand(
                &dir,
                &pool,
                Demand {
                    mem_gib: 2,
                    cores: 3.5,
                },
                &second,
            )
            .expect("probe")
            .expect("2 more fit"),
        ];
        let snap = snapshot(&dir, &pool).expect("snapshot");
        assert_eq!(snap.running_cores(), 7.0);
        drop(held);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// One accounting, demand -> class: a running demand's cores come off the CPU a class grant takes. 16 slots less 7.5 cores leave 8.5: a class wanting up to 15 takes 8, one needing 9 waits.
    #[test]
    fn a_demand_holding_cores_cuts_a_class_grant() {
        let (ws, pool) = pool("demand-cuts-class", 16, 10);
        let dir = dir(&ws);
        let held = try_demand(
            &dir,
            &pool,
            Demand {
                mem_gib: 1,
                cores: 7.5,
            },
            &demand_record(Path::new("/nowhere/checkout"), 7.5),
        )
        .expect("probe")
        .expect("1 GiB fits");
        let (cpu, files) = try_grant(
            &dir,
            &pool,
            ClassWeight {
                cpu_min: 4,
                cpu_max: 15,
                mem_gib: 0,
            },
            "class",
        )
        .expect("probe")
        .expect("4 slots fit 8.5 free");
        assert_eq!(cpu, 8, "16 - 7.5 = 8.5 free: 8 whole slots");
        drop(files);
        let refused = try_grant(
            &dir,
            &pool,
            ClassWeight {
                cpu_min: 9,
                cpu_max: 15,
                mem_gib: 0,
            },
            "wide",
        )
        .expect("probe");
        assert!(refused.is_none(), "9 whole slots do not fit 8.5 free");
        drop(held);
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// One accounting, class -> demand: a demand fits only the CPU the running classes leave, with or without a running demand (the old idle escape let a 7-core demand fit beside 10 class slots). 16 - 10 = 6: 7 cores are refused, 6 fit exactly.
    #[test]
    fn a_class_grant_cuts_what_a_demand_fits() {
        let (ws, pool) = pool("class-cuts-demand", 16, 10);
        let dir = dir(&ws);
        let (cpu, class) = try_grant(
            &dir,
            &pool,
            ClassWeight {
                cpu_min: 10,
                cpu_max: 10,
                mem_gib: 0,
            },
            "class",
        )
        .expect("probe")
        .expect("10 slots fit 16");
        assert_eq!(cpu, 10);
        let fit = |cores: f64| {
            try_demand_grant(
                &dir,
                &pool,
                Demand { mem_gib: 1, cores },
                &demand_record(Path::new("/nowhere/demand"), cores),
            )
            .expect("probe")
        };
        assert!(fit(7.0).is_none(), "16 - 10 = 6 free: 7 cores do not fit");
        let exact = fit(6.0).expect("6 cores fit 6 free");
        drop(exact);
        drop(class);
        assert!(fit(7.0).is_some(), "with the classes gone, 7 cores fit 16");
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// A demand's cores are seen only through its memory slots (holder records), so a demand reserving no memory would be invisible to every admission: refused at enqueue.
    #[test]
    fn a_demand_without_memory_is_refused() {
        let (ws, _pool) = pool("no-mem", 16, 10);
        let refused = enqueue_demand(
            &ws,
            Path::new("zero"),
            Demand {
                mem_gib: 0,
                cores: 4.0,
            },
        );
        assert!(
            refused.is_err(),
            "0 GiB demand: its 4 cores would be invisible"
        );
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    const FAST: Duration = Duration::from_millis(20);
    /// Long enough that a waiter which should block has polled many times (FAST x 25).
    const STILL_WAITING: Duration = Duration::from_millis(500);
    /// Upper bound on any wait a test expects to end.
    const WAIT: Duration = Duration::from_secs(10);
    /// How long a holder keeps its slots after a waiter queued: the waiter's queue time is at least this.
    const HOLD: Duration = Duration::from_millis(100);

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-pool-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A workspace dir with `workspace.toml` = `toml` (absent when None), so the weights come from the file.
    fn scratch_ws(name: &str, toml: Option<&str>) -> PathBuf {
        let d = scratch(name);
        std::fs::create_dir_all(&d).unwrap();
        if let Some(t) = toml {
            std::fs::write(d.join(ws_config::FILE), t).unwrap();
        }
        d
    }

    /// A thread that takes `class` as `who`, reports each wait line and then its grant, and holds the grant until `release` is sent (or dropped).
    struct Contender {
        waits: mpsc::Receiver<String>,
        granted: mpsc::Receiver<String>,
        release: mpsc::Sender<()>,
    }

    fn contender(ws: &Path, who: &'static str, class: Class) -> Contender {
        contender_at(ws, who, class, Tier::Agent)
    }

    fn contender_at(ws: &Path, who: &'static str, class: Class, tier: Tier) -> Contender {
        let (wtx, waits) = mpsc::channel();
        let (gtx, granted) = mpsc::channel();
        let (release, rrx) = mpsc::channel::<()>();
        let ws = ws.to_owned();
        std::thread::spawn(move || {
            let grant = acquire_with(&ws, Path::new(who), class, tier, FAST, &mut |line| {
                let _ = wtx.send(line.to_owned());
            })
            .expect("acquire");
            let _ = gtx.send(format!("cpu {} mem {}", grant.cpu, grant.mem_gib));
            let _ = rrx.recv();
            drop(grant);
        });
        Contender {
            waits,
            granted,
            release,
        }
    }

    /// A thread that takes a 1-core demand as checkout `who`, reports its grant as `mem N`, and holds it until `release` is sent (or dropped).
    fn demand_contender(ws: &Path, who: &'static str, mem_gib: u32) -> Contender {
        demand_contender_of(
            ws,
            who,
            Demand {
                mem_gib,
                cores: 1.0,
            },
        )
    }

    /// [`demand_contender`] for the demand given: its cores are the test's.
    fn demand_contender_of(ws: &Path, who: &'static str, d: Demand) -> Contender {
        let (_no_waits, waits) = mpsc::channel();
        let (gtx, granted) = mpsc::channel();
        let (release, rrx) = mpsc::channel::<()>();
        let ws = ws.to_owned();
        std::thread::spawn(move || {
            let grant = acquire_demand(&ws, Path::new(who), d).expect("acquire_demand");
            let _ = gtx.send(format!("mem {}", grant.mem_gib));
            let _ = rrx.recv();
            drop(grant);
        });
        Contender {
            waits,
            granted,
            release,
        }
    }

    /// Backstop for the admission tests below: a grant that took one would arrive no earlier than this after the change that allowed it.
    const BACKSTOP: Duration = Duration::from_secs(5);

    fn one_gib() -> Demand {
        Demand {
            mem_gib: 1,
            cores: 1.0,
        }
    }

    /// Waits for `place` on a thread with the `BACKSTOP` backstop: sends `()` on its first refusal, then the instant of its grant, and holds the grant until `release` is dropped.
    fn waiter(
        place: Queued,
        release: mpsc::Receiver<()>,
    ) -> (mpsc::Receiver<()>, mpsc::Receiver<Instant>) {
        let (refused_tx, refused) = mpsc::channel();
        let (gtx, granted) = mpsc::channel();
        std::thread::spawn(move || {
            let grant = place
                .wait(BACKSTOP, &mut |_| {
                    let _ = refused_tx.send(());
                })
                .expect("granted");
            let _ = gtx.send(Instant::now());
            let _ = release.recv();
            drop(grant);
        });
        (refused, granted)
    }

    /// A release wakes every waiter at once, and all that fit are admitted together: N one-GiB waiters queued behind a whole-pool holder are all granted before one backstop has passed since the release.
    /// Derivation: the event path has no timed wait, so the bound is the backstop itself; a polled or head-only pool grants the first waiter only after one backstop.
    #[test]
    fn a_release_admits_every_fitting_waiter_without_a_backstop() {
        const N: usize = 8;
        let ws = scratch_ws(
            "release-wakes",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"),
        );
        let holder = demand_contender(&ws, "holder", 20);
        assert_eq!(holder.granted.recv_timeout(WAIT).expect("holder"), "mem 20");
        // places first, in order, as the test step queues its binaries
        let places: Vec<Queued> = (0..N)
            .map(|_| enqueue_demand(&ws, Path::new("waiter"), one_gib()).expect("place"))
            .collect();
        // each waiter holds until the test ends: all N are granted side by side
        let mut release = Vec::new();
        let mut waiters = Vec::new();
        for place in places {
            let (tx, rx) = mpsc::channel();
            release.push(tx);
            waiters.push(waiter(place, rx));
        }
        for (refused, _) in &waiters {
            refused.recv_timeout(WAIT).expect("each waiter queued");
        }
        let released = Instant::now();
        holder.release.send(()).expect("holder holds");
        for (_, granted) in &waiters {
            let at = granted
                .recv_timeout(BACKSTOP + WAIT)
                .expect("every waiter granted");
            let took = at.duration_since(released);
            assert!(took < BACKSTOP, "granted {took:?} after the release");
        }
        drop(release);
    }

    /// The `CLOSE_WRITE` events on `dir`'s files (the pool's slot-dir wake event, [`watch`]) over `window`, each as `file (mask 0x..)`: a failing assertion names the file that was written.
    fn close_writes_over(dir: &Path, window: Duration) -> Vec<String> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(&fd, dir, WatchFlags::CLOSE_WRITE).unwrap();
        std::thread::sleep(window);
        let mut events = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match rustix::io::read(&fd, &mut buf) {
                Ok(n) => {
                    // struct inotify_event: wd, mask, cookie, len (4 x u32), then `len` name bytes (NUL-padded)
                    let mut at = 0;
                    while at + 16 <= n {
                        let mask = u32::from_ne_bytes(buf[at + 4..at + 8].try_into().unwrap());
                        let len =
                            u32::from_ne_bytes(buf[at + 12..at + 16].try_into().unwrap()) as usize;
                        let name = String::from_utf8_lossy(&buf[at + 16..at + 16 + len]);
                        events.push(format!("{} (mask {mask:#x})", name.trim_end_matches('\0')));
                        at += 16 + len;
                    }
                }
                Err(rustix::io::Errno::AGAIN) => return events,
                Err(e) => panic!("reading inotify: {e}"),
            }
        }
    }

    /// A waiter whose request fits only in part writes nothing while it waits: no slot-file write closes over the window, whether memory or CPU is short, through its event wakes and its backstop tries alike.
    /// Expected 0: no grant or release happens in the window, and those are the only slot-file write closes a pool makes ([`hold`], [`Slot`]). A try that wrote each slot it won and released a short take made one per won slot per try, and woke itself again (root-writer fatrace: 15-23 k/s).
    #[test]
    fn a_short_try_writes_no_slot_file() {
        let ws = scratch_ws("short-try", Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"));
        let pool = dir(&ws);
        // memory short: 15 of 20 GiB held, native-full wants 7 (5 free: a short take of 5)
        let holder = demand_contender(&ws, "holder", 15);
        assert_eq!(holder.granted.recv_timeout(WAIT).unwrap(), "mem 15");
        let waiters: Vec<Contender> = (0..3)
            .map(|_| contender(&ws, "waiter", Class::NativeFull))
            .collect();
        for w in &waiters {
            w.waits.recv_timeout(WAIT).expect("each waiter queued");
        }
        let events = close_writes_over(&pool, STILL_WAITING);
        assert_eq!(
            events.len(),
            0,
            "slot-file write closes while memory is short: {events:?}"
        );
        holder.release.send(()).unwrap();
        // 2 of 3 fit after the release (16 CPU / 8, 20 GiB / 7); which ones is arrival order, not spawn order
        let deadline = Instant::now() + WAIT;
        let mut granted = 0;
        while granted < 2 && Instant::now() < deadline {
            granted += waiters
                .iter()
                .filter(|w| w.granted.try_recv().is_ok())
                .count();
            std::thread::sleep(FAST);
        }
        assert_eq!(granted, 2, "waiters granted after the release");
        drop(waiters);

        // CPU short: cargo holds 15 of 16 CPU slots, native-full's cpu_min is 8 (memory fits: a short take of 7 GiB + 1 CPU)
        let ws = scratch_ws(
            "short-try-cpu",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"),
        );
        let pool = dir(&ws);
        let cargo = contender(&ws, "cargo", Class::Cargo);
        assert_eq!(cargo.granted.recv_timeout(WAIT).unwrap(), "cpu 15 mem 6");
        let native = contender(&ws, "native", Class::NativeFull);
        native.waits.recv_timeout(WAIT).expect("the native queued");
        let events = close_writes_over(&pool, STILL_WAITING);
        assert_eq!(
            events.len(),
            0,
            "slot-file write closes while CPU is short: {events:?}"
        );
        cargo.release.send(()).unwrap();
        assert_eq!(native.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        native.release.send(()).unwrap();
    }

    /// A refused quiet window writes no slot file: it locks every slot before recording any.
    #[test]
    fn a_refused_quiet_window_writes_no_slot_file() {
        let ws = scratch_ws(
            "quiet-short",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"),
        );
        let holder = demand_contender(&ws, "holder", 1);
        assert_eq!(holder.granted.recv_timeout(WAIT).unwrap(), "mem 1");
        let pool = dir(&ws);
        // the first try creates the CPU slot files (one write close each, once per file's life)
        assert!(try_take_all(&ws, Path::new("quiet")).unwrap().is_err());
        let tries = std::thread::spawn({
            let ws = ws.clone();
            move || {
                let start = Instant::now();
                while start.elapsed() < STILL_WAITING {
                    assert!(try_take_all(&ws, Path::new("quiet")).unwrap().is_err());
                }
            }
        });
        let events = close_writes_over(&pool, STILL_WAITING);
        tries.join().unwrap();
        assert_eq!(
            events.len(),
            0,
            "slot-file write closes from refused quiet windows: {events:?}"
        );
        holder.release.send(()).unwrap();
    }

    /// Queue order holds among tickets that all fit (the gates lane takes its longest row's place first): A, B, C queued in that order and waited for in reverse, each later one refused before the earlier one starts, are granted A, B, C.
    /// Order is read from the pool, not from clocks taken after `wait` returns (thread scheduling reorders those): when a ticket is granted, every earlier one already holds its slot.
    #[test]
    fn tickets_that_fit_are_granted_in_queue_order() {
        let ws = scratch_ws("fit-order", Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"));
        let names = ["a", "b", "c"];
        let places: Vec<Queued> = names
            .into_iter()
            .map(|who| enqueue_demand(&ws, Path::new(who), one_gib()).expect("place"))
            .collect();
        let mut release = Vec::new();
        let mut granted = Vec::new();
        for place in places.into_iter().rev() {
            let (tx, rx) = mpsc::channel::<()>();
            release.push(tx);
            let (refused_tx, refused) = mpsc::channel();
            let (gtx, holders) = mpsc::channel::<Vec<String>>();
            let ws = ws.clone();
            std::thread::spawn(move || {
                let grant = place
                    .wait(BACKSTOP, &mut |_| {
                        let _ = refused_tx.send(());
                    })
                    .expect("granted");
                let pool = ws_config::load(&ws).unwrap().pool;
                let snap = snapshot(&dir(&ws), &pool).unwrap();
                let _ = gtx.send(snap.held.into_keys().collect());
                let _ = rx.recv();
                drop(grant);
            });
            // A, the head, is granted on its first try; B and C must be refused first (they fit, but are behind)
            if granted.len() < 2 {
                refused
                    .recv_timeout(WAIT)
                    .expect("a later ticket waits for the earlier");
            }
            granted.push(holders);
        }
        // granted[0] is C's, granted[2] A's
        for (i, holders) in granted.iter().rev().enumerate() {
            let held = holders.recv_timeout(BACKSTOP).expect("granted");
            for earlier in &names[..i] {
                assert!(
                    held.iter()
                        .any(|r| r.starts_with(&format!("{earlier} pid "))),
                    "{} granted before {earlier}: held {held:?}",
                    names[i]
                );
            }
        }
        drop(release);
    }

    /// A ticket behind one that does not fit waits, though it would fit itself (the starvation guarantee).
    #[test]
    fn a_fitting_ticket_waits_behind_a_blocked_one() {
        let ws = scratch_ws(
            "behind-blocked",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"),
        );
        let holder = demand_contender(&ws, "holder", 19);
        assert_eq!(holder.granted.recv_timeout(WAIT).expect("holder"), "mem 19");
        let big = enqueue_demand(
            &ws,
            Path::new("big"),
            Demand {
                mem_gib: 2,
                cores: 1.0,
            },
        )
        .expect("big's place");
        let small = enqueue_demand(&ws, Path::new("small"), one_gib()).expect("small's place");
        let (release, rrx) = mpsc::channel();
        let (refused, granted) = waiter(small, rrx);
        refused.recv_timeout(WAIT).expect("small queued");
        assert!(
            granted.recv_timeout(STILL_WAITING).is_err(),
            "small took the GiB the blocked ticket ahead waits for"
        );
        drop(big);
        granted
            .recv_timeout(BACKSTOP)
            .expect("served once the blocked ticket left");
        drop(release);
        drop(holder);
    }

    /// Queue order, blocked on CPU: a ticket behind a head that cannot fit waits, though it would fit by itself. 16 slots less 15 held cores leave 1 free: a 4-core head waits, and a 1-core ticket behind it, which fits that 1, still waits. Both are served once the holder leaves.
    /// Derivation: 16 - 15 = 1; 4 > 1 blocks the head; 1 <= 1 fits the ticket behind.
    #[test]
    fn a_fitting_ticket_waits_behind_a_head_blocked_on_cpu() {
        let ws = scratch_ws("behind-cpu", Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"));
        let holder = demand_contender_of(
            &ws,
            "holder",
            Demand {
                mem_gib: 1,
                cores: 15.0,
            },
        );
        assert_eq!(holder.granted.recv_timeout(WAIT).expect("holder"), "mem 1");
        let head = enqueue_demand(
            &ws,
            Path::new("head"),
            Demand {
                mem_gib: 1,
                cores: 4.0,
            },
        )
        .expect("head's place");
        let behind = enqueue_demand(
            &ws,
            Path::new("behind"),
            Demand {
                mem_gib: 1,
                cores: 1.0,
            },
        )
        .expect("behind's place");
        let (head_release, head_rx) = mpsc::channel();
        let (head_refused, head_granted) = waiter(head, head_rx);
        head_refused.recv_timeout(WAIT).expect("head queued");
        let (behind_release, behind_rx) = mpsc::channel();
        let (behind_refused, behind_granted) = waiter(behind, behind_rx);
        behind_refused.recv_timeout(WAIT).expect("behind queued");
        assert!(
            behind_granted.recv_timeout(STILL_WAITING).is_err(),
            "the 1-core ticket took the CPU its blocked head waits for"
        );
        drop(holder);
        head_granted
            .recv_timeout(BACKSTOP + WAIT)
            .expect("head served once the holder left");
        behind_granted
            .recv_timeout(BACKSTOP + WAIT)
            .expect("behind served once the head is");
        drop((head_release, behind_release));
        std::fs::remove_dir_all(&ws).expect("cleanup");
    }

    /// A queued demand grant adds its queue time to the pool's tally, and its grant line prints that same value; a grant that finds the slots free adds nothing.
    /// The waiter's place is taken before the holder lets go, so the waiter is refused once (it queued) before the hold; each count is hand-written.
    #[test]
    fn a_queued_demand_grant_is_counted_with_the_time_its_line_prints() {
        let ws = scratch_ws(
            "queued-demand",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 10\n"),
        );
        let before = pool_waits_so_far(&ws);
        let holder = demand_contender(&ws, "holder", 10);
        assert_eq!(
            holder.granted.recv_timeout(WAIT).expect("holder granted"),
            "mem 10"
        );
        let place = enqueue_demand(
            &ws,
            Path::new("waiter"),
            Demand {
                mem_gib: 5,
                cores: 1.0,
            },
        )
        .expect("waiter's place");
        let (refused_tx, refused) = mpsc::channel::<()>();
        let (done_tx, done) = mpsc::channel::<Vec<String>>();
        let waiter = std::thread::spawn(move || {
            let mut lines = Vec::new();
            let mut refused_once = false;
            let grant = place
                .wait(FAST, &mut |line: &str| {
                    if !refused_once {
                        refused_once = true;
                        let _ = refused_tx.send(());
                    }
                    lines.push(line.to_owned());
                })
                .expect("waiter granted");
            drop(grant);
            let _ = done_tx.send(lines);
        });
        refused
            .recv_timeout(WAIT)
            .expect("the waiter was refused once, so it queued");
        std::thread::sleep(HOLD);
        holder.release.send(()).expect("holder still holds");
        let lines = done.recv_timeout(WAIT).expect("the waiter's lines");
        waiter.join().expect("waiter thread");
        let queued = pool_waits_so_far(&ws).since(before);
        // hand-written: one queued grant, kept back by the holder for at least HOLD
        assert_eq!(queued.count, 1, "{queued:?}");
        assert!(queued.total >= HOLD, "{queued:?}");
        let granted = lines
            .iter()
            .find(|l| l.starts_with("pool: test granted"))
            .expect("the grant line");
        assert!(
            granted.ends_with(&format!("after {:.1} s", queued.total.as_secs_f64())),
            "{granted} vs {queued:?}"
        );
        let quiet = pool_waits_so_far(&ws);
        let free = acquire_demand(
            &ws,
            Path::new("free"),
            Demand {
                mem_gib: 5,
                cores: 1.0,
            },
        )
        .expect("a free pool grants at once");
        assert_eq!(pool_waits_so_far(&ws).since(quiet), PoolWaits::default());
        drop(free);
    }

    /// A build's class grant that queued is counted in the same tally, and its grant line prints the value the tally holds (hand-written: one queued grant, held back at least HOLD).
    #[test]
    fn a_queued_class_grant_is_counted_with_the_time_its_line_prints() {
        let ws = scratch_ws(
            "queued-class",
            Some(
                "[pool]\ncpu_slots = 2\nmem_gib = 1\n[pool.cargo]\ncpu_min = 1\ncpu_max = 1\nmem_gib = 1\n",
            ),
        );
        let before = pool_waits_so_far(&ws);
        let holder = contender(&ws, "holder", Class::Cargo);
        assert_eq!(
            holder.granted.recv_timeout(WAIT).expect("holder granted"),
            "cpu 1 mem 1"
        );
        let waiter = contender(&ws, "waiter", Class::Cargo);
        let line = waiter.waits.recv_timeout(WAIT).expect("the waiter queued");
        assert!(line.contains("cargo wants cpu >=1 mem 1 GiB"), "{line}");
        std::thread::sleep(HOLD);
        holder.release.send(()).expect("holder still holds");
        assert_eq!(
            waiter.granted.recv_timeout(WAIT).expect("waiter granted"),
            "cpu 1 mem 1"
        );
        let queued = pool_waits_so_far(&ws).since(before);
        assert_eq!(queued.count, 1, "{queued:?}");
        assert!(queued.total >= HOLD, "{queued:?}");
        let granted = waiter
            .waits
            .try_iter()
            .find(|l| l.starts_with("pool: cargo granted"))
            .expect("the grant line");
        assert!(
            granted.ends_with(&format!("after {:.1} s", queued.total.as_secs_f64())),
            "{granted} vs {queued:?}"
        );
        waiter.release.send(()).expect("waiter still holds");
    }

    /// Two checkouts share one pool's memory: a holds 6 GiB of 10, so b's 5 GiB waits (6 + 5 > 10) and is granted once a releases. Neither claim is refused.
    #[test]
    fn two_checkouts_share_the_memory_and_interleave() {
        let ws = scratch_ws(
            "two-checkouts",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 10\n"),
        );
        let a = demand_contender(&ws, "wt/a", 6);
        assert_eq!(a.granted.recv_timeout(WAIT).expect("a is granted"), "mem 6");
        let b = demand_contender(&ws, "wt/b", 5);
        assert!(
            b.granted.recv_timeout(STILL_WAITING).is_err(),
            "b's 5 GiB ran past a's 6 of 10"
        );
        a.release.send(()).unwrap();
        assert_eq!(
            b.granted.recv_timeout(WAIT).expect("b is granted after a"),
            "mem 5"
        );
        b.release.send(()).unwrap();
    }

    /// Every build's shared hold keeps prune out of its dir and no other: prune gets dir a only after the last hold is gone; dir b was never held.
    #[test]
    fn prune_waits_for_every_build_hold() {
        let dir = scratch("dir-lock");
        let first = hold_dir(&dir, "a", || panic!("uncontended hold waited")).unwrap();
        let second = hold_dir(&dir, "a", || panic!("a second build waited")).unwrap();
        assert!(
            try_lock_dir(&dir, "a").unwrap().is_none(),
            "builds hold dir a, prune got it"
        );
        drop(first);
        assert!(
            try_lock_dir(&dir, "a").unwrap().is_none(),
            "one build still holds dir a"
        );
        drop(second);
        assert!(
            try_lock_dir(&dir, "a").unwrap().is_some(),
            "no build left, prune must get dir a"
        );
        assert!(
            try_lock_dir(&dir, "b").unwrap().is_some(),
            "dir b has no holder"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A build that starts while prune holds its dir reports the wait once, then runs after prune.
    #[test]
    fn build_waits_for_a_running_prune() {
        let dir = scratch("dir-prune-first");
        let prune = try_lock_dir(&dir, "a").unwrap().expect("free dir");
        let (wtx, wrx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let d = dir.clone();
        let build = std::thread::spawn(move || {
            let hold = hold_dir(&d, "a", || wtx.send(()).unwrap()).unwrap();
            tx.send(()).unwrap();
            drop(hold);
        });
        wrx.recv_timeout(STILL_WAITING)
            .expect("build did not report the wait");
        assert!(
            rx.recv_timeout(STILL_WAITING).is_err(),
            "build ran while prune held the dir"
        );
        drop(prune);
        rx.recv_timeout(STILL_WAITING * 4)
            .expect("build did not get the dir after prune");
        build.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Heavy waiters are granted in arrival order: each one's wait line means its ticket is queued before the next one arrives, and no later waiter is granted before an earlier one released. Cargo stands in for the heavy classes; light queues only when it would take the head's slot (the next tests).
    #[test]
    fn waiters_are_served_in_arrival_order() {
        let ws = scratch_ws(
            "fifo",
            Some(
                "[pool]\ncpu_slots = 1\nmem_gib = 1\n[pool.cargo]\ncpu_min = 1\ncpu_max = 1\nmem_gib = 0\n",
            ),
        );
        let holder = acquire_with(
            &ws,
            Path::new("holder"),
            Class::Cargo,
            Tier::Agent,
            FAST,
            &mut |_| panic!("holder waited"),
        )
        .unwrap();
        let mut queued = Vec::new();
        for who in ["a", "b", "c"] {
            let c = contender(&ws, who, Class::Cargo);
            let line = c.waits.recv_timeout(WAIT).expect("no wait line");
            assert!(line.contains("cargo wants cpu >=1 mem 0 GiB"), "{line}");
            queued.push(c);
        }
        drop(holder);
        for (i, c) in queued.iter().enumerate() {
            c.granted
                .recv_timeout(WAIT)
                .unwrap_or_else(|_| panic!("waiter {i} was not granted in turn"));
            for later in &queued[i + 1..] {
                assert!(
                    later.granted.try_recv().is_err(),
                    "a later waiter got a slot before waiter {i} released"
                );
            }
            c.release.send(()).unwrap();
        }
    }

    /// Light takes a free CPU slot while a heavy request queues ahead of it: the heavy head waits for memory the holder keeps, and light gets the slot the head cannot use. With no slot free, light waits (queue bypassed) and runs when one frees, still ahead of the heavy head.
    #[test]
    fn light_takes_a_free_slot_past_a_queued_heavy_request() {
        let ws = scratch_ws(
            "light-bypass",
            Some(
                "[pool]\ncpu_slots = 2\nmem_gib = 1\n[pool.cargo]\ncpu_min = 1\ncpu_max = 1\nmem_gib = 1\n",
            ),
        );
        let holder = contender(&ws, "holder", Class::Cargo);
        assert_eq!(holder.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 1");
        let heavy = contender(&ws, "heavy", Class::Cargo);
        let line = heavy
            .waits
            .recv_timeout(WAIT)
            .expect("the heavy request did not wait");
        assert!(line.contains("cargo wants cpu >=1 mem 1 GiB"), "{line}");
        // a CPU slot is free and the queued heavy request cannot use it (no memory)
        let light = contender(&ws, "light", Class::Light);
        assert_eq!(light.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 0");
        assert!(
            light.waits.try_recv().is_err(),
            "light waited with a slot free"
        );
        // no slot free now: light waits, its line names no queue position
        let light2 = contender(&ws, "light2", Class::Light);
        let line = light2
            .waits
            .recv_timeout(WAIT)
            .expect("light2 did not wait with no slot free");
        assert!(
            line.contains("light wants cpu >=1 mem 0 GiB") && line.contains("queue bypassed"),
            "{line}"
        );
        light.release.send(()).unwrap();
        assert_eq!(light2.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 0");
        light2.release.send(()).unwrap();
        holder.release.send(()).unwrap();
        assert_eq!(heavy.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 1");
        heavy.release.send(()).unwrap();
    }

    /// Pool of 1 CPU + 2 GiB, light weighted 1 GiB: an agent's cargo holds the only shared CPU and the 1 shared GiB, an agent cargo queues. Interactive light is still granted at once, from the reserved slot (cpu 1 + light's 1 GiB); a second interactive light finds it held and waits.
    #[test]
    fn interactive_light_takes_the_reserved_slot_on_a_full_pool() {
        let ws = scratch_ws(
            "reserved-fires",
            Some(
                "[pool]\ncpu_slots = 1\nmem_gib = 2\n[pool.cargo]\ncpu_min = 1\ncpu_max = 1\nmem_gib = 1\n[pool.light]\nmem_gib = 1\n",
            ),
        );
        let holder = contender(&ws, "holder", Class::Cargo);
        assert_eq!(holder.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 1");
        let heavy = contender(&ws, "heavy", Class::Cargo);
        heavy.waits.recv_timeout(WAIT).expect("heavy did not queue");
        let before = RESERVED_GRANTS.load(Ordering::Relaxed);
        let play = contender_at(&ws, "play", Class::Light, Tier::Interactive);
        assert_eq!(play.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 1");
        let line = play.waits.recv_timeout(WAIT).expect("no slot-kind line");
        assert!(
            line.contains("granted the reserved slot cpu 1 mem 1"),
            "{line}"
        );
        assert!(RESERVED_GRANTS.load(Ordering::Relaxed) > before);
        let play2 = contender_at(&ws, "play2", Class::Light, Tier::Interactive);
        let line = play2.waits.recv_timeout(WAIT).expect("play2 did not wait");
        assert!(
            line.contains("light wants cpu >=1") && line.contains("play pid"),
            "{line}"
        );
        play.release.send(()).unwrap();
        assert_eq!(play2.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 1");
        for c in [play2, holder, heavy] {
            c.release.send(()).unwrap();
        }
    }

    /// The reserved slot is free and the shared CPU held: agent-tier light and interactive-tier cargo both wait (neither takes the reserved slot), and both run once the holder releases.
    #[test]
    fn only_interactive_light_may_take_the_reserved_slot() {
        let ws = scratch_ws(
            "reserved-refused",
            Some(
                "[pool]\ncpu_slots = 1\nmem_gib = 1\n[pool.cargo]\ncpu_min = 1\ncpu_max = 1\nmem_gib = 0\n",
            ),
        );
        let holder = contender(&ws, "holder", Class::Cargo);
        assert_eq!(holder.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 0");
        let agent_light = contender(&ws, "agent-light", Class::Light);
        let line = agent_light
            .waits
            .recv_timeout(WAIT)
            .expect("agent light did not wait");
        assert!(line.contains("light wants"), "{line}");
        let owner_cargo = contender_at(&ws, "owner-cargo", Class::Cargo, Tier::Interactive);
        let line = owner_cargo
            .waits
            .recv_timeout(WAIT)
            .expect("interactive cargo did not wait");
        assert!(line.contains("cargo wants"), "{line}");
        std::thread::sleep(STILL_WAITING);
        assert!(
            agent_light.granted.try_recv().is_err(),
            "agent light took the reserved slot"
        );
        assert!(
            owner_cargo.granted.try_recv().is_err(),
            "interactive cargo took the reserved slot"
        );
        assert!(
            probe(&slot(&dir(&ws), "cpu-interactive", 1))
                .unwrap()
                .is_none(),
            "reserved slot held"
        );
        holder.release.send(()).unwrap();
        // one CPU: the two run one after the other
        let first = [&agent_light, &owner_cargo]
            .into_iter()
            .position(|c| c.granted.recv_timeout(STILL_WAITING).is_ok());
        let first = first.expect("neither ran after the release");
        let (done, next) = if first == 0 {
            (agent_light, owner_cargo)
        } else {
            (owner_cargo, agent_light)
        };
        done.release.send(()).unwrap();
        next.granted
            .recv_timeout(WAIT)
            .expect("the second did not run");
        next.release.send(()).unwrap();
    }

    /// Three light streams keep churning while a heavy head needs both CPU slots: the head must be granted within HEAD_BOUND.
    /// Light taking every freed slot starves it, since the head needs two free at one poll.
    #[test]
    fn light_stream_does_not_starve_a_heavy_head() {
        use std::sync::{Arc, atomic::AtomicBool};
        /// One slot hold per light step, long against a stream's re-entry gap (a few ms in a debug build: config load, probes), so a freed slot is almost never still free at the head's poll.
        const HOLD: Duration = Duration::from_millis(500);
        /// One hold plus a poll is the head's real need; the bound is generous, so the test fails on starvation, not on a slow host.
        const HEAD_BOUND: Duration = Duration::from_secs(5);
        let ws = scratch_ws(
            "light-stream",
            Some(
                "[pool]\ncpu_slots = 2\nmem_gib = 2\n[pool.cargo]\ncpu_min = 2\ncpu_max = 2\nmem_gib = 1\n",
            ),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let streams: Vec<_> = (0..3)
            .map(|i| {
                let (ws, stop) = (ws.clone(), Arc::clone(&stop));
                let who = format!("stream-{i}");
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let grant = acquire_with(
                            &ws,
                            Path::new(&who),
                            Class::Light,
                            Tier::Agent,
                            FAST,
                            &mut |_| {},
                        )
                        .expect("light acquire");
                        std::thread::sleep(HOLD);
                        drop(grant);
                    }
                })
            })
            .collect();
        std::thread::sleep(STILL_WAITING);
        let head = contender(&ws, "head", Class::Cargo);
        let granted = head.granted.recv_timeout(HEAD_BOUND);
        stop.store(true, Ordering::Relaxed);
        // a release sent before the grant makes the head drop its grant at once, so no stream waits on it
        let _ = head.release.send(());
        for s in streams {
            s.join().unwrap();
        }
        assert!(
            granted.is_ok(),
            "the heavy head was not granted within {HEAD_BOUND:?} while light streams ran"
        );
    }

    /// The bypass rule: light may take a slot past a head only while the head keeps its `cpu_min` free, or the head lacks memory anyway. Expected values follow the rule.
    #[test]
    fn light_bypass_keeps_the_head_grantable() {
        let head = ClassWeight {
            cpu_min: 4,
            cpu_max: 8,
            mem_gib: 7,
        };
        let snap = |free_cpu, free_mem| Snapshot {
            free_cpu,
            free_mem,
            held: BTreeMap::new(),
        };
        // memory ready: one slot may go only while 4 stay free
        assert!(may_bypass(head, &snap(5, 7)));
        assert!(!may_bypass(head, &snap(4, 7)));
        // memory short: the head cannot be granted anyway
        assert!(may_bypass(head, &snap(1, 6)));
    }

    /// Ticket names sort as (tier, arrival): a later interactive ticket before an earlier land one, both before agents; agent tickets (the pre-tier format, which old binaries still write) interleave by arrival whichever binary wrote them.
    #[test]
    fn tickets_order_by_tier_then_arrival() {
        let agent_new_early = "01794900000000000001-0000000001-0000000000";
        let land_mid = "0.01794900000000000002-0000000002-0000000000";
        let interactive_late = "0-01794900000000000003-0000000003-0000000000";
        let agent_old_later = "01794900000000000004-0000000004-0000000000";
        let mut names = vec![agent_old_later, agent_new_early, land_mid, interactive_late];
        names.sort();
        assert_eq!(
            names,
            [interactive_late, land_mid, agent_new_early, agent_old_later]
        );
        let tickets: Vec<(String, Option<Class>)> =
            names.iter().map(|n| ((*n).to_owned(), None)).collect();
        assert_eq!(queue_position(&tickets, interactive_late), (0, 4));
        assert_eq!(queue_position(&tickets, agent_old_later), (3, 4));
        // interactive passes the two that arrived before it (land, early agent); land passes the early agent; agents pass none
        assert_eq!(passed_earlier(&tickets, interactive_late), 2);
        assert_eq!(passed_earlier(&tickets, land_mid), 1);
        assert_eq!(passed_earlier(&tickets, agent_new_early), 0);
        assert_eq!(arrival(interactive_late), &interactive_late[2..]);
        assert_eq!(arrival(land_mid), &land_mid[2..]);
        assert_eq!(arrival(agent_new_early), agent_new_early);
    }

    /// Mixed classes: an interactive cargo request that arrives after an agent's native-full ticket is admitted first once slots free, says so, and the agent's full native waits on.
    #[test]
    fn interactive_ticket_is_admitted_ahead_of_an_earlier_agent() {
        let ws = scratch_ws(
            "tier-ahead",
            Some(
                "[pool]\ncpu_slots = 8\nmem_gib = 8\n[pool.native-full]\ncpu_min = 8\ncpu_max = 8\nmem_gib = 7\n[pool.cargo]\ncpu_min = 4\ncpu_max = 4\nmem_gib = 1\n",
            ),
        );
        let blocker = contender(&ws, "blocker", Class::NativeFull);
        assert_eq!(blocker.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        let agent = contender(&ws, "agent", Class::NativeFull);
        agent
            .waits
            .recv_timeout(WAIT)
            .expect("the agent did not queue");
        let owner = contender_at(&ws, "owner", Class::Cargo, Tier::Interactive);
        owner
            .waits
            .recv_timeout(WAIT)
            .expect("the owner did not wait for the blocker");
        blocker.release.send(()).unwrap();
        assert_eq!(owner.granted.recv_timeout(WAIT).unwrap(), "cpu 4 mem 1");
        let lines: Vec<String> = owner.waits.try_iter().collect();
        assert!(
            lines
                .iter()
                .any(|l| l == "pool: cargo tier interactive admitted ahead of 1 earlier ticket(s)"),
            "{lines:?}"
        );
        assert!(
            agent.granted.recv_timeout(STILL_WAITING).is_err(),
            "the agent took cpu the owner holds"
        );
        owner.release.send(()).unwrap();
        assert_eq!(agent.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
    }

    /// Starvation bound: an agent ticket stuck behind an interactive ticket that never leaves (a waiter that gathers nothing) is promoted after `starve_after_s`, then heads the queue by its earlier arrival and is granted.
    #[test]
    fn a_starved_agent_ticket_is_promoted_and_granted() {
        let ws = scratch_ws(
            "tier-starve",
            Some(
                "[pool]\ncpu_slots = 4\nmem_gib = 4\nstarve_after_s = 1\n[pool.cargo]\ncpu_min = 1\ncpu_max = 4\nmem_gib = 1\n",
            ),
        );
        let queue = dir(&ws).join("queue");
        // all slots held so the agent queues first, then a later interactive ticket heads the queue
        let pool = ws_config::load(&ws).unwrap().pool;
        let all = ClassWeight {
            cpu_min: 4,
            cpu_max: 4,
            mem_gib: 4,
        };
        std::fs::create_dir_all(&queue).unwrap();
        let (_, held) = try_grant(&dir(&ws), &pool, all, "holder pid 1 class test")
            .unwrap()
            .expect("empty pool");
        let agent = contender(&ws, "agent", Class::Cargo);
        agent
            .waits
            .recv_timeout(WAIT)
            .expect("the agent did not queue");
        let stuck = Ticket::new(&queue, 1, Class::NativeFull, Tier::Interactive).unwrap();
        // the agent wakes on the new ticket and reads the queue while the slots are still held: a try begun before `stuck` existed must not meet the freed slots
        std::thread::sleep(STILL_WAITING);
        drop(held);
        let lines: Vec<String> = std::iter::from_fn(|| agent.waits.recv_timeout(WAIT).ok())
            .take_while(|l| !l.contains("promoted"))
            .collect();
        assert!(
            !lines.iter().any(|l| l.contains("granted")),
            "granted before promotion: {lines:?}"
        );
        agent
            .granted
            .recv_timeout(WAIT)
            .expect("promoted ticket not granted");
        drop(stuck);
    }

    /// A live head ticket naming a class this xtask lacks (another version's): light queues FIFO, and the fallback logs and counts.
    #[test]
    fn unknown_head_class_queues_light_and_is_counted() {
        let ws = scratch_ws("unknown-head", Some("[pool]\ncpu_slots = 2\nmem_gib = 2\n"));
        let pool = ws_config::load(&ws).expect("config").pool;
        let dir = dir(&ws);
        let queue = dir.join("queue");
        std::fs::create_dir_all(&queue).expect("queue dir");
        let path = queue.join("00000000000000000001-0000000001-0000000000");
        std::fs::write(&path, "retired-class").expect("ticket");
        let file = OpenOptions::new().read(true).open(&path).expect("open");
        let _waiter = Flock::try_take(file, Mode::Exclusive)
            .expect("flock")
            .expect("free");
        let tickets = live_tickets(&queue).expect("tickets");
        assert_eq!(tickets.len(), 1);
        assert_eq!(tickets[0].1, None);
        let before = UNKNOWN_HEAD_FIFO.load(Ordering::Relaxed);
        let mut lines = Vec::new();
        let allowed = bypass_allowed(&dir, &pool, &tickets, &mut |l| lines.push(l.to_owned()))
            .expect("bypass_allowed");
        assert!(!allowed, "light bypassed an unknown head");
        assert_eq!(UNKNOWN_HEAD_FIFO.load(Ordering::Relaxed), before + 1);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("light queues FIFO"), "{}", lines[0]);
    }

    /// Memory admits two full natives (7 GiB each of 20) and not a third; the third's wait line names the memory.
    #[test]
    fn memory_admits_two_full_natives_and_the_third_waits() {
        // 32 slots, native-full pinned at 8 so that CPU is not the limit (the default would be 16 each)
        let ws = scratch_ws(
            "mem-two",
            Some(
                "[pool]\ncpu_slots = 32\nmem_gib = 20\n[pool.native-full]\ncpu_min = 8\ncpu_max = 8\nmem_gib = 7\n",
            ),
        );
        let a = contender(&ws, "a", Class::NativeFull);
        assert_eq!(a.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        let b = contender(&ws, "b", Class::NativeFull);
        assert_eq!(b.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        let c = contender(&ws, "c", Class::NativeFull);
        let line = c
            .waits
            .recv_timeout(WAIT)
            .expect("the third native did not wait");
        assert!(
            line.contains("native-full wants cpu >=8 mem 7 GiB"),
            "{line}"
        );
        assert_eq!(
            line.matches("class native-full cpu 8 mem 7").count(),
            2,
            "{line}"
        );
        assert!(
            c.granted.recv_timeout(STILL_WAITING).is_err(),
            "the third native ran past the memory"
        );
        a.release.send(()).unwrap();
        assert_eq!(c.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        b.release.send(()).unwrap();
        c.release.send(()).unwrap();
    }

    /// Default weights on 16 slots: native-full is 8..8 (half), so two full natives run side by side and a third waits on CPU with every slot held.
    #[test]
    fn default_weights_run_two_full_natives_side_by_side() {
        let ws = scratch_ws("halves", Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"));
        let a = contender(&ws, "a", Class::NativeFull);
        assert_eq!(a.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        let b = contender(&ws, "b", Class::NativeFull);
        assert_eq!(b.granted.recv_timeout(WAIT).unwrap(), "cpu 8 mem 7");
        let c = contender(&ws, "c", Class::NativeFull);
        let line = c
            .waits
            .recv_timeout(WAIT)
            .expect("the third native did not wait");
        assert!(line.contains("free cpu 0/16"), "{line}");
        a.release.send(()).unwrap();
        assert!(
            c.granted.recv_timeout(WAIT).is_ok(),
            "third native never ran"
        );
        b.release.send(()).unwrap();
        c.release.send(()).unwrap();
    }

    /// Each class takes its weight: cargo gets every free slot up to its default max (16 - 1 = 15) and 6 GiB; harness is capped at its max of 6 CPU slots.
    #[test]
    fn class_weights_size_the_grant() {
        let ws = scratch_ws("weights", Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"));
        let cargo = contender(&ws, "cargo", Class::Cargo);
        assert_eq!(cargo.granted.recv_timeout(WAIT).unwrap(), "cpu 15 mem 6");
        cargo.release.send(()).unwrap();
        let harness = contender(&ws, "harness", Class::Harness);
        assert_eq!(harness.granted.recv_timeout(WAIT).unwrap(), "cpu 6 mem 2");
        harness.release.send(()).unwrap();
    }

    /// A grant is sized on a release done, never half done: with 3 of a 15-slot holder's CPU slots freed under the release lock, free CPU is 4 = harness cpu_min, and a grant then would be `cpu 4`.
    /// The harness waits through the release and gets its max of 6 after it.
    #[test]
    fn a_grant_waits_out_a_release_in_progress() {
        let ws = scratch_ws(
            "half-release",
            Some("[pool]\ncpu_slots = 16\nmem_gib = 20\n"),
        );
        let pool = dir(&ws);
        std::fs::create_dir_all(&pool).unwrap();
        let locked = (1..=15)
            .map(|i| try_lock(&slot(&pool, "cpu", i)).unwrap().unwrap())
            .collect();
        let mut held = hold(locked, "holder").unwrap();
        let releasing = release_lock(&pool, Mode::Exclusive).unwrap();
        held.truncate(12);
        let harness = contender(&ws, "harness", Class::Harness);
        // a grant here is the bug; its absence can only pass late, never fail a correct pool
        assert!(
            harness.granted.recv_timeout(HOLD).is_err(),
            "granted on a half release"
        );
        drop(held);
        drop(releasing);
        assert_eq!(harness.granted.recv_timeout(WAIT).unwrap(), "cpu 6 mem 2");
        harness.release.send(()).unwrap();
    }

    #[test]
    fn same_thread_acquire_under_a_grant_is_refused() {
        let ws = scratch_ws("nest-thread", Some(CONFIG_ONE_CPU));
        let who = Path::new("nest");
        let grant = acquire_with(&ws, who, Class::Light, Tier::Agent, FAST, &mut |_| {
            panic!("waited")
        })
        .unwrap();
        assert_eq!(held_jobs(), Some(1));
        let e = acquire_with(&ws, who, Class::Light, Tier::Agent, FAST, &mut |_| {
            panic!("waited")
        })
        .expect_err("a nested acquire must be refused");
        assert!(
            format!("{e:#}").contains("nested admission refused"),
            "{e:#}"
        );
        drop(grant);
        assert_eq!(held_jobs(), None);
        acquire_with(&ws, who, Class::Light, Tier::Agent, FAST, &mut |_| {
            panic!("waited")
        })
        .expect("admitted again after the release");
    }

    /// Places taken on one thread are served in the order taken, whichever thread waits: the second place's waiter is spawned first. The holder records its turn before it releases the only slot, so the order is exact.
    #[test]
    fn queued_places_are_served_in_the_order_taken() {
        let ws = scratch_ws("queued-order", Some(CONFIG_ONE_CPU));
        let who = ws.join("checkout");
        let first = enqueue(&ws, &who, Class::Cargo).expect("first place");
        let second = enqueue(&ws, &who, Class::Cargo).expect("second place");
        let served = std::sync::Mutex::new(Vec::new());
        let serve = |place: Queued, name: &'static str| {
            let grant = place.wait(FAST, &mut |_: &str| {}).expect("grant");
            served.lock().expect("served").push(name);
            std::thread::sleep(Duration::from_millis(50));
            drop(grant);
        };
        std::thread::scope(|s| {
            s.spawn(|| serve(second, "second"));
            s.spawn(|| serve(first, "first"));
        });
        assert_eq!(served.into_inner().expect("served"), ["first", "second"]);
    }

    const CONFIG_ONE_CPU: &str = "[pool]\ncpu_slots = 1\nmem_gib = 20\n";

    // A helper rename breaks the function reference; the filter follows the identifier.
    macro_rules! child_test {
        ($test:ident, $ws:expr) => {{
            let _: fn() = $test;
            let (_, module) = module_path!().split_once("::").unwrap();
            run_child_test(&format!("{module}::{}", stringify!($test)), $ws);
        }};
    }

    fn run_child_test(name: &str, ws: &Path) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", name, "--format", "pretty"])
            .env("POOL_TEST_WS", ws)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{name}: {}\n{stdout}\n{stderr}",
            out.status
        );
        assert!(
            stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed;")),
            "{name}: expected one passing case\n{stdout}\n{stderr}"
        );
    }

    // Break: a nonexistent exact path exits 0 after running zero cases.
    #[test]
    #[should_panic(expected = "expected one passing case")]
    fn child_test_rejects_an_empty_match() {
        run_child_test("build_pool::tests::missing_helper", Path::new(""));
    }

    /// Holder process: takes a grant, then runs `helper_nested` as its child while holding it. The child's acquire must be refused.
    #[test]
    #[ignore = "run by ancestor_holder_refuses_a_nested_acquire"]
    fn helper_holder() {
        let ws = PathBuf::from(std::env::var_os("POOL_TEST_WS").expect("set by the test"));
        let _grant = acquire_with(
            &ws,
            Path::new("holder"),
            Class::Light,
            Tier::Agent,
            FAST,
            &mut |_| panic!("holder waited"),
        )
        .unwrap();
        child_test!(helper_nested, &ws);
    }

    #[test]
    #[ignore = "run by helper_holder"]
    fn helper_nested() {
        let ws = PathBuf::from(std::env::var_os("POOL_TEST_WS").expect("set by the test"));
        let e = acquire_with(
            &ws,
            Path::new("nested"),
            Class::Light,
            Tier::Agent,
            FAST,
            &mut |_| panic!("nested waited"),
        )
        .expect_err("a child of the holder must be refused");
        assert!(
            format!("{e:#}").contains("nested admission refused"),
            "{e:#}"
        );
    }

    #[test]
    fn ancestor_holder_refuses_a_nested_acquire() {
        let ws = scratch_ws("nest-ancestor", Some(CONFIG_ONE_CPU));
        child_test!(helper_holder, &ws);
    }

    /// The quiet window takes every slot, and is refused (naming the holder) while one is held.
    #[test]
    fn quiet_window_needs_every_slot() {
        let ws = scratch_ws("quiet", Some("[pool]\ncpu_slots = 2\nmem_gib = 2\n"));
        let who = Path::new("quiet-test");
        let quiet = try_take_all(&ws, who)
            .unwrap()
            .expect("an idle pool is quiet");
        assert_eq!((quiet.cpu, quiet.mem_gib), (2, 2));
        drop(quiet);
        let c = contender(&ws, "held", Class::Light);
        assert_eq!(c.granted.recv_timeout(WAIT).unwrap(), "cpu 1 mem 0");
        let refused = try_take_all(&ws, who)
            .unwrap()
            .expect_err("a held slot must refuse the quiet window");
        assert!(
            refused.contains("quiet window refused") && refused.contains("held pid"),
            "{refused}"
        );
        c.release.send(()).unwrap();
    }

    #[test]
    fn class_larger_than_the_pool_is_refused_not_waited_for() {
        // defaults always fit cpu_slots (half the slots): an override asks for more than the pool has
        let ws = scratch_ws(
            "fits",
            Some(
                "[pool]\ncpu_slots = 4\nmem_gib = 20\n[pool.native-full]\ncpu_min = 8\ncpu_max = 8\n",
            ),
        );
        let e = acquire_with(
            &ws,
            Path::new("big"),
            Class::NativeFull,
            Tier::Agent,
            FAST,
            &mut |_| panic!("waited"),
        )
        .expect_err("must refuse");
        assert!(
            format!("{e:#}").contains("needs cpu_min 8 but the pool has 4"),
            "{e:#}"
        );
    }

    #[test]
    fn parent_pid_reads_the_field_after_the_command_name() {
        assert_eq!(parent_pid("123 (a) b) S 45 0 0"), Some(45));
        assert_eq!(parent_pid("7 (xtask) R 1 7 7"), Some(1));
        assert_eq!(record_pid("/ws pid 42 class native-full"), Some(42));
        assert_eq!(
            record_pid("/ws/with pid 9 in it pid 42 class cargo"),
            Some(42)
        );
    }

    /// The process group of a test's holder (`process_group(0)`), killed with every member at drop. The test SIGKILLs the holder and its `sleep` outlives it: that sleep would hold the ram mount lock of the namespace the test runs in until the namespace ends.
    struct Group(i32);

    impl Drop for Group {
        fn drop(&mut self) {
            if let Some(pid) = rustix::process::Pid::from_raw(self.0) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
    }

    /// A holder killed with SIGKILL frees its slot: the lock goes with its file. The holder is flock(1) (util-linux), another process.
    #[test]
    fn killed_holder_frees_its_slot() {
        let dir = scratch("killed");
        std::fs::create_dir_all(&dir).unwrap();
        let cpu1 = slot(&dir, "cpu", 1);
        // -o: the lock fd is not passed to sleep, so flock(1) alone holds it
        let mut child = Command::new("flock")
            .arg("-o")
            .arg(&cpu1)
            .args(["sleep", "60"])
            // its own group: the sleep left behind when flock is killed is in it, and `Group` kills it at the test's end
            .process_group(0)
            .stdout(Stdio::null())
            // the orphaned sleep must not hold the test binary's stderr open (a piped `cargo test` would wait 60 s)
            .stderr(Stdio::null())
            .spawn()
            .expect("flock(1) from util-linux");
        let _group = Group(i32::try_from(child.id()).expect("a pid fits i32"));
        // wait until the child holds it
        let held = (0..250).any(|_| {
            std::thread::sleep(FAST);
            try_lock(&cpu1).unwrap().is_none()
        });
        assert!(held, "flock(1) never took the slot");
        assert!(try_lock(&cpu1).unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        let freed = (0..250).any(|_| {
            std::thread::sleep(FAST);
            try_lock(&cpu1).unwrap().is_some()
        });
        assert!(freed, "the killed holder's slot stayed held");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
