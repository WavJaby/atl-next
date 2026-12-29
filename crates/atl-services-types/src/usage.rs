// SPDX-License-Identifier: AGPL-3.0-or-later
//! CPU, RAM, VRAM and GPU use of the run for the debug overlay (plan debug-overlay.md S5), in three scopes that partition the run: `app` (every process of the asking app's package, web processes included),
//! `background` (every process of any other app: Google's services, any other app left running) and `atl` (every process no app owns: atld, its helpers, the zygote, the binder daemons). atld takes the readings (atld usage.rs); the composer only draws a [`Report`].
//! Everything here is pure (text and values in, values out).
//! CPU: percent of one core, shown as cores in use of the machine's. `app` is its leaves' `cpu.stat` `usage_usec`; `atl` the usage of atld's leaf (`host`) and of Android's `system` process's leaf (ATL's own services);
//! `background` is the run's total less those two. The total keeps the time of a process that ended (its leaf goes, the parent's counter keeps the time), so `background` keeps it too; summing the other apps' leaves would drop it.
//! The `system` process's leaf ends with that process: from then its time is in `background` (the total keeps it, `atl` no longer sees it). Off-host `cpu` (no leaf `cpu.stat`): every CPU rate is n/a with the reason ([`Report::cpu_off`]).
//! RAM: PSS (`smaps_rollup`), so a page shared inside a scope counts once, a page shared with processes outside it in its share; swapped pages are not counted.
//! VRAM: DRM fdinfo `drm-resident-vram*` / `-local*` (else `drm-memory-*`) of each client once; system memory the GPU uses (gtt, system) is not VRAM. A buffer two clients share counts in both (fdinfo has no buffer identity).
//! GPU: per (device, engine), the sum over the scope's DRM clients of busy-ns delta / (elapsed x capacity). A client is counted once however many fds or processes show it (drm-usage-stats.rst: `drm-client-id` is per `drm_file`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// A client's key: `drm-client-id`, with `drm-pdev` when the id is unique per device only.
pub type ClientKey = (Option<String>, u64);

/// The DRM keys of one fdinfo text.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Fd {
    pub driver: String,
    pub pdev: Option<String>,
    pub client: Option<u64>,
    /// `drm-engine-<keystr>`: busy ns, cumulative.
    pub engines: BTreeMap<String, u64>,
    /// `drm-engine-capacity-<keystr>`; an engine without one has capacity 1.
    pub capacity: BTreeMap<String, u64>,
    /// Bytes resident in the VRAM regions; None: the text names none.
    pub vram: Option<u64>,
}

/// `Pss:` of `/proc/<pid>/smaps_rollup`, bytes.
pub fn parse_pss(text: &str) -> Option<u64> {
    let kb = text.lines().find_map(|l| l.strip_prefix("Pss:"))?;
    let kb: u64 = kb.split_ascii_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

/// `usage_usec` of a cgroup v2 `cpu.stat`.
pub fn parse_usage_usec(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

/// A memory value: `<uint> [KiB|MiB]`, bytes by default (drm-usage-stats.rst).
fn parse_size(value: &str) -> Option<u64> {
    let mut words = value.split_ascii_whitespace();
    let n: u64 = words.next()?.parse().ok()?;
    let unit = match words.next() {
        None => 1,
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some(_) => return None,
    };
    n.checked_mul(unit)
}

/// VRAM region names: amdgpu `vram`, xe `vram<n>`, i915 `local<n>`.
fn is_vram(region: &str) -> bool {
    region.starts_with("vram") || region.starts_with("local")
}

/// One fdinfo text: None when the fd is not a DRM fd (no `drm-driver`). Lines are `key:\tvalue`; `drm-engine-<k>` is `<uint> ns`, `drm-engine-capacity-<k>` is `<uint>`; other keys are ignored.
pub fn parse_fdinfo(text: &str) -> Option<Fd> {
    let mut fd = Fd::default();
    let mut drm = false;
    // per region; `drm-memory-` is amdgpu's deprecated alias of `drm-resident-`, used only where resident is missing
    let mut resident = BTreeMap::new();
    let mut memory = BTreeMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if let Some(name) = key.strip_prefix("drm-engine-capacity-") {
            if let Ok(capacity) = value.parse() {
                fd.capacity.insert(name.to_owned(), capacity);
            }
        } else if let Some(name) = key.strip_prefix("drm-engine-") {
            let mut words = value.split_ascii_whitespace();
            let busy = words.next().and_then(|v| v.parse::<u64>().ok());
            if let (Some(busy), None | Some("ns")) = (busy, words.next()) {
                fd.engines.insert(name.to_owned(), busy);
            }
        } else if let Some(region) = key.strip_prefix("drm-resident-") {
            if let (true, Some(n)) = (is_vram(region), parse_size(value)) {
                resident.insert(region, n);
            }
        } else if let Some(region) = key.strip_prefix("drm-memory-") {
            if let (true, Some(n)) = (is_vram(region), parse_size(value)) {
                memory.insert(region, n);
            }
        } else {
            match key {
                "drm-driver" => {
                    fd.driver = value.to_owned();
                    drm = true;
                }
                "drm-pdev" => fd.pdev = Some(value.to_owned()),
                "drm-client-id" => fd.client = value.parse().ok(),
                _ => {}
            }
        }
    }
    memory.append(&mut resident);
    fd.vram = (!memory.is_empty()).then(|| memory.values().sum());
    drm.then_some(fd)
}

/// One live process of the run.
#[derive(Debug, Clone, Default)]
pub struct Process {
    pub pid: u32,
    /// The package whose cgroup leaf holds it; None: a process of the run outside every app.
    pub app: Option<String>,
    /// PSS bytes.
    pub ram: u64,
    /// The fdinfo texts of its DRM fds, found in `/proc/<pid>/fdinfo` (not `fd`: an app is not dumpable, so its fd dir is unreadable).
    pub drm: Vec<String>,
}

/// One app process's cgroup leaf.
#[derive(Debug, Clone)]
pub struct Leaf {
    pub dir: String,
    pub app: String,
    pub usage_usec: u64,
}

/// One reading of the run's counters.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub at: Instant,
    /// The machine's cores.
    pub cores: u32,
    /// The `usage_usec` of the leaves no app owns (atld's `host` leaf, the system process's leaf): every process no app owns. None: none of them is readable.
    pub atl_usec: Option<u64>,
    /// The whole subtree's `usage_usec`.
    pub total_usec: Option<u64>,
    /// How long the cgroup counters took to read: each is skewed by up to `cores` x this span of CPU time.
    pub span: Duration,
    pub leaves: Vec<Leaf>,
    pub processes: Vec<Process>,
}

/// A counter's rate over one period. `Pct` is percent of the counter's unit: one core for CPU, one engine's capacity for GPU.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Rate {
    /// No earlier value to take it from: the first reading, or a counter new since the last one.
    Waiting,
    /// The counter went back or could not be read: this period is refused, the earlier value kept.
    Refused,
    Pct(f64),
}

/// One (device, engine): the sum over the scope's clients on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineRate {
    pub device: String,
    pub engine: String,
    pub rate: Rate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Gpu {
    /// No DRM fd in the scope (WSL's /dev/dxg has no fdinfo).
    NoFd,
    /// DRM fds, but none with a client id and engine keys.
    NoEngines,
    Engines(Vec<EngineRate>),
}

/// One scope's use over the last period.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    pub cpu: Rate,
    pub ram_bytes: u64,
    /// None: no client of the scope names a VRAM region ([`Gpu::NoFd`]: no DRM fdinfo at all).
    pub vram_bytes: Option<u64>,
    pub gpu: Gpu,
}

/// What one overlay draws.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// The machine's cores.
    pub cores: u32,
    /// The asking app's package.
    pub app: Scope,
    /// Every process no app owns: atld, the services, the zygote, the binder daemons.
    pub atl: Scope,
    /// Every process of an app other than the asking one.
    pub background: Scope,
    /// Why the cgroup `cpu` controller is off on this host: every CPU rate is then n/a with this reason. None: the CPU rates are measured.
    pub cpu_off: Option<String>,
}

impl Report {
    /// USAGE's reply text; None: `null`, no reading yet.
    pub fn parse(json: &str) -> Result<Option<Report>, String> {
        serde_json::from_str(json).map_err(|e| format!("usage report: {e}"))
    }
}

/// A counter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Counter {
    Atl,
    Total,
    Leaf(String),
    Engine(ClientKey, String),
}

/// Each counter's last accepted value and the instant it was read at.
pub type Baselines = BTreeMap<Counter, (u64, Instant)>;

/// One DRM client with its rates.
#[derive(Debug, Clone)]
struct Client {
    device: String,
    engines: Vec<(String, Rate)>,
    vram: Option<u64>,
}

/// A process's part in the scopes.
#[derive(Debug, Clone)]
struct Member {
    app: Option<String>,
    ram: u64,
    clients: BTreeSet<ClientKey>,
    drm: bool,
}

/// A snapshot measured against the one before: what every app's [`Report`] is cut from.
#[derive(Debug, Clone)]
pub struct Measured {
    cores: u32,
    atl: Rate,
    total: Rate,
    /// Percent of a core: how far below zero `background` may come from reading skew (see [`Snapshot::span`]); further below it is refused.
    skew: f64,
    leaves: Vec<(String, Rate)>,
    members: Vec<Member>,
    clients: BTreeMap<ClientKey, Client>,
}

/// The rates over the period ending at `now`, and the baselines for the next period.
/// A counter that went back keeps its earlier value and instant (drm-usage-stats: stay with the larger previous value until a monotonic update). A counter absent from `now` drops out.
pub fn advance(base: &Baselines, now: &Snapshot) -> (Measured, Baselines) {
    let mut next = Baselines::new();
    let mut cpu = |counter, value: Option<u64>, weight| match value {
        Some(v) => step(base, &mut next, counter, v, now.at, weight),
        None => Rate::Refused,
    };
    let atl = cpu(Counter::Atl, now.atl_usec, 1e3);
    let total = cpu(Counter::Total, now.total_usec, 1e3);
    let leaves = now
        .leaves
        .iter()
        .map(|l| {
            let rate = cpu(Counter::Leaf(l.dir.clone()), Some(l.usage_usec), 1e3);
            (l.app.clone(), rate)
        })
        .collect();
    // the skew bound: `cores` x the read span, as a share of this period
    let skew = base.get(&Counter::Total).map_or(0.0, |&(_, since)| {
        let period = now.at.saturating_duration_since(since).as_secs_f64();
        if period > 0.0 {
            100.0 * f64::from(now.cores) * now.span.as_secs_f64() / period
        } else {
            0.0
        }
    });

    let mut clients = BTreeMap::new();
    let mut members = Vec::with_capacity(now.processes.len());
    for p in &now.processes {
        let mut held = BTreeSet::new();
        let mut drm = false;
        for fd in p.drm.iter().filter_map(|t| parse_fdinfo(t)) {
            drm = true;
            // without a client id and engine or memory keys, one client's fds cannot be told from another's
            let Some(id) = fd
                .client
                .filter(|_| !fd.engines.is_empty() || fd.vram.is_some())
            else {
                continue;
            };
            let key = (fd.pdev.clone(), id);
            held.insert(key.clone());
            if clients.contains_key(&key) {
                continue;
            }
            let engines = fd
                .engines
                .iter()
                .filter_map(|(engine, &busy)| {
                    // capacity 0 is not allowed (drm-usage-stats): the engine is not measured
                    let capacity = fd.capacity.get(engine).copied().unwrap_or(1);
                    (capacity != 0).then(|| {
                        let counter = Counter::Engine(key.clone(), engine.clone());
                        let weight = 1.0 / capacity as f64;
                        let rate = step(base, &mut next, counter, busy, now.at, weight);
                        (engine.clone(), rate)
                    })
                })
                .collect();
            let device = fd.pdev.unwrap_or(fd.driver);
            clients.insert(
                key,
                Client {
                    device,
                    engines,
                    vram: fd.vram,
                },
            );
        }
        members.push(Member {
            app: p.app.clone(),
            ram: p.ram,
            clients: held,
            drm,
        });
    }
    let measured = Measured {
        cores: now.cores,
        atl,
        total,
        skew,
        leaves,
        members,
        clients,
    };
    (measured, next)
}

impl Measured {
    /// The three scopes as app `package` sees them. Each process is in exactly one scope; a DRM client is counted in the first scope that holds it (app, background, atl).
    pub fn report(&self, package: &str) -> Report {
        let app_cpu = self
            .leaves
            .iter()
            .filter(|(app, _)| app == package)
            .map(|&(_, rate)| rate)
            .reduce(combine)
            .unwrap_or(Rate::Waiting);
        let app: Vec<&Member> = self.members_where(|a| a == Some(package));
        let background: Vec<&Member> = self.members_where(|a| a.is_some_and(|a| a != package));
        let atl: Vec<&Member> = self.members_where(|a| a.is_none());
        let app_keys = client_keys(&app, &BTreeSet::new());
        let background_keys = client_keys(&background, &app_keys);
        let atl_keys = client_keys(&atl, &(&app_keys | &background_keys));
        Report {
            cores: self.cores,
            app: self.scope(app_cpu, &app, &app_keys),
            background: self.scope(
                background_rate(self.total, self.atl, app_cpu, self.skew),
                &background,
                &background_keys,
            ),
            atl: self.scope(self.atl, &atl, &atl_keys),
            cpu_off: None,
        }
    }

    fn members_where(&self, holds: impl Fn(Option<&str>) -> bool) -> Vec<&Member> {
        self.members
            .iter()
            .filter(|m| holds(m.app.as_deref()))
            .collect()
    }

    fn scope(&self, cpu: Rate, members: &[&Member], keys: &BTreeSet<&ClientKey>) -> Scope {
        let mut groups: BTreeMap<(&str, &str), Rate> = BTreeMap::new();
        let mut vram = None;
        for client in keys.iter().filter_map(|k| self.clients.get(*k)) {
            if let Some(bytes) = client.vram {
                *vram.get_or_insert(0) += bytes;
            }
            for (engine, rate) in &client.engines {
                let group = groups
                    .entry((&client.device, engine))
                    .or_insert(Rate::Waiting);
                *group = combine(*group, *rate);
            }
        }
        let gpu = if !groups.is_empty() {
            Gpu::Engines(
                groups
                    .into_iter()
                    .map(|((device, engine), rate)| EngineRate {
                        device: device.to_owned(),
                        engine: engine.to_owned(),
                        rate,
                    })
                    .collect(),
            )
        } else if members.iter().any(|m| m.drm) {
            Gpu::NoEngines
        } else {
            Gpu::NoFd
        };
        Scope {
            cpu,
            ram_bytes: members.iter().map(|m| m.ram).sum(),
            vram_bytes: vram,
            gpu,
        }
    }
}

/// One counter against its baseline: `Pct` = delta x weight / elapsed ns x 100. `weight` = ns per count (GPU: 1 / capacity).
fn step(
    base: &Baselines,
    next: &mut Baselines,
    counter: Counter,
    value: u64,
    at: Instant,
    weight: f64,
) -> Rate {
    let Some(&(was, since)) = base.get(&counter) else {
        next.insert(counter, (value, at));
        return Rate::Waiting;
    };
    let Some(delta) = value.checked_sub(was) else {
        next.insert(counter, (was, since));
        return Rate::Refused;
    };
    next.insert(counter, (value, at));
    let elapsed_ns = at.saturating_duration_since(since).as_nanos() as f64;
    if elapsed_ns <= 0.0 {
        return Rate::Waiting;
    }
    Rate::Pct(delta as f64 * weight / elapsed_ns * 100.0)
}

/// The clients of `members` not in `claimed` (a client belongs to the first scope that holds it).
fn client_keys<'a>(
    members: &[&'a Member],
    claimed: &BTreeSet<&'a ClientKey>,
) -> BTreeSet<&'a ClientKey> {
    members
        .iter()
        .flat_map(|m| m.clients.iter())
        .filter(|k| !claimed.contains(k))
        .collect()
}

/// `background` = the run's total less atl's leaf less the asking app's, so every other app's process counts, one that ended included.
/// The counters are read at slightly different times, so the rest can dip below zero by the read's skew: up to `skew` percent of a core (plus the two subtractions' rounding) is taken as 0, further below is refused, never clamped.
fn background_rate(total: Rate, atl: Rate, app: Rate, skew: f64) -> Rate {
    match (total, atl, app) {
        (Rate::Refused, _, _) | (_, Rate::Refused, _) | (_, _, Rate::Refused) => Rate::Refused,
        (Rate::Pct(t), Rate::Pct(a), Rate::Pct(p)) => {
            let rest = t - a - p;
            let rounding = 2.0 * f64::EPSILON * (t + a + p);
            if rest >= 0.0 {
                Rate::Pct(rest)
            } else if rest >= -(skew + rounding) {
                Rate::Pct(0.0)
            } else {
                Rate::Refused
            }
        }
        _ => Rate::Waiting,
    }
}

/// Two parts of one sum: measured ones add up; one still waiting adds nothing yet; a refused one refuses the sum.
fn combine(acc: Rate, rate: Rate) -> Rate {
    match (acc, rate) {
        (Rate::Refused, _) | (_, Rate::Refused) => Rate::Refused,
        (Rate::Pct(a), Rate::Pct(b)) => Rate::Pct(a + b),
        (Rate::Pct(a), Rate::Waiting) | (Rate::Waiting, Rate::Pct(a)) => Rate::Pct(a),
        (Rate::Waiting, Rate::Waiting) => Rate::Waiting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const PDEV: &str = "0000:03:00.0";
    const MIB: u64 = 1 << 20;

    /// An amdgpu fd of client `id` with `gfx` busy ns on a capacity-2 engine, 4 MiB of VRAM (the alias key says 8: ignored) and 16 MiB of GTT.
    fn amd(id: u64, gfx: u64) -> String {
        format!(
            "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-pdev:\t{PDEV}\ndrm-client-id:\t{id}\ndrm-engine-gfx:\t{gfx} ns\ndrm-engine-capacity-gfx:\t2\ndrm-memory-vram:\t8192 KiB\ndrm-resident-vram:\t4 MiB\ndrm-resident-gtt:\t16 MiB\n"
        )
    }

    fn process(pid: u32, app: Option<&str>, ram_mib: u64, drm: &[String]) -> Process {
        Process {
            pid,
            app: app.map(str::to_owned),
            ram: ram_mib * MIB,
            drm: drm.to_vec(),
        }
    }

    fn leaf(dir: &str, app: &str, usage_usec: u64) -> Leaf {
        Leaf {
            dir: dir.to_owned(),
            app: app.to_owned(),
            usage_usec,
        }
    }

    /// A reading on 4 cores: no ATL leaf, total 0, a read span of 0 (no skew).
    fn snapshot(at: Instant, leaves: Vec<Leaf>, processes: Vec<Process>) -> Snapshot {
        Snapshot {
            at,
            cores: 4,
            atl_usec: Some(0),
            total_usec: Some(0),
            span: Duration::ZERO,
            leaves,
            processes,
        }
    }

    fn gfx(scope: &Scope) -> Rate {
        match &scope.gpu {
            Gpu::Engines(rows) => rows.iter().find(|r| r.engine == "gfx").unwrap().rate,
            other => panic!("{other:?}"),
        }
    }

    fn assert_pct(rate: Rate, want: f64) {
        match rate {
            Rate::Pct(p) => assert!((p - want).abs() < 1e-9, "{p} != {want}"),
            other => panic!("{other:?} is not a percentage"),
        }
    }

    #[test]
    fn pss_and_cpu_stat_lines() {
        let rollup = "55d0-7ffd ---p 00000000 00:00 0 [rollup]\nRss:     900 kB\nPss:     512 kB\nPss_Anon: 1 kB\n";
        assert_eq!(parse_pss(rollup), Some(512 * 1024));
        assert_eq!(
            parse_usage_usec("usage_usec 1234\nuser_usec 1000\n"),
            Some(1234)
        );
    }

    /// Resident VRAM wins over amdgpu's alias, GTT and i915's stolen memory are not VRAM, and an fd without a region names none.
    #[test]
    fn fdinfo_keys_of_a_drm_fd() {
        let fd = parse_fdinfo(&amd(42, 7)).expect("a DRM fd");
        assert_eq!(fd.pdev.as_deref(), Some(PDEV));
        assert_eq!(fd.client, Some(42));
        assert_eq!(fd.engines, BTreeMap::from([("gfx".to_owned(), 7)]));
        assert_eq!(fd.vram, Some(4 * MIB));
        let shmem =
            "drm-driver:\ti915\ndrm-resident-system0:\t9 MiB\ndrm-resident-stolen-local0:\t1 MiB\n";
        assert_eq!(parse_fdinfo(shmem).unwrap().vram, None);
        assert_eq!(parse_fdinfo("pos:\t0\nflags:\t02\n"), None);
    }

    /// Two readings one second apart: `app` leaf `a` 0.5 s and `b` 0.25 s, ATL's leaf 0.1 s, the run's total 0.85 s (what the leaves hold).
    fn one_second(
        procs: Vec<Process>,
        leaves: (u64, u64),
        atl_usec: u64,
        total_usec: u64,
    ) -> Measured {
        let t0 = Instant::now();
        let mut first = snapshot(
            t0,
            vec![leaf("l1", "a", 0), leaf("l2", "b", 0)],
            procs.clone(),
        );
        first.atl_usec = Some(0);
        let (_, base) = advance(&Baselines::new(), &first);
        let mut second = snapshot(
            t0 + Duration::from_secs(1),
            vec![leaf("l1", "a", leaves.0), leaf("l2", "b", leaves.1)],
            procs,
        );
        second.atl_usec = Some(atl_usec);
        second.total_usec = Some(total_usec);
        advance(&base, &second).0
    }

    /// Each process in exactly one scope: `a` is the asking app (two processes), `b` another app, ATL's processes have no app; the three CPU rates add up to the run's total, RAM and VRAM likewise.
    #[test]
    fn scopes_partition_the_run() {
        let procs = vec![
            process(1, None, 10, &[]),
            process(2, None, 5, &[]),
            process(10, Some("a"), 100, &[amd(7, 0)]),
            process(11, Some("a"), 50, &[amd(8, 0)]),
            process(20, Some("b"), 200, &[amd(9, 0)]),
        ];
        let r = one_second(procs, (500_000, 250_000), 100_000, 850_000).report("a");
        assert_pct(r.app.cpu, 50.0);
        assert_pct(r.atl.cpu, 10.0);
        assert_pct(r.background.cpu, 25.0);
        let total_cpu = [&r.app, &r.atl, &r.background]
            .iter()
            .map(|s| match s.cpu {
                Rate::Pct(p) => p,
                other => panic!("{other:?}"),
            })
            .sum::<f64>();
        assert_pct(Rate::Pct(total_cpu), 85.0);
        assert_eq!(
            [r.app.ram_bytes, r.atl.ram_bytes, r.background.ram_bytes],
            [150 * MIB, 15 * MIB, 200 * MIB]
        );
        assert_eq!(r.app.vram_bytes, Some(8 * MIB));
        assert_eq!(r.atl.vram_bytes, None);
        assert_eq!(r.background.vram_bytes, Some(4 * MIB));
        assert_eq!(r.atl.gpu, Gpu::NoFd);
        assert_eq!(r.cpu_off, None);
    }

    /// Two other apps, each with its own leaf, both land in `background`; the asking app's view of them is the same whichever app asks.
    #[test]
    fn two_other_apps_both_land_in_background() {
        let procs = vec![
            process(10, Some("a"), 100, &[]),
            process(20, Some("b"), 40, &[amd(9, 0)]),
            process(30, Some("c"), 60, &[]),
        ];
        let t0 = Instant::now();
        let at = |secs, leaves: Vec<Leaf>, total| {
            let mut s = snapshot(t0 + Duration::from_secs(secs), leaves, procs.clone());
            s.total_usec = Some(total);
            s
        };
        let first = at(
            0,
            vec![leaf("l1", "a", 0), leaf("l2", "b", 0), leaf("l3", "c", 0)],
            0,
        );
        let (_, base) = advance(&Baselines::new(), &first);
        let second = at(
            1,
            vec![
                leaf("l1", "a", 0),
                leaf("l2", "b", 100_000),
                leaf("l3", "c", 200_000),
            ],
            300_000,
        );
        let (measured, _) = advance(&base, &second);
        let r = measured.report("a");
        assert_pct(r.background.cpu, 30.0);
        assert_eq!(r.background.ram_bytes, 100 * MIB);
        assert_eq!(r.app.ram_bytes, 100 * MIB);
        assert_eq!(r.background.vram_bytes, Some(4 * MIB));
        assert_pct(measured.report("b").background.cpu, 20.0);
    }

    /// No other app running: `background` is 0, a measured 0% and not n/a (the counters agree to the rounding of the subtraction).
    #[test]
    fn no_other_app_shows_zero_background() {
        let procs = vec![process(1, None, 10, &[]), process(10, Some("a"), 100, &[])];
        let r = one_second(procs, (300_000, 0), 100_000, 400_000).report("a");
        assert_pct(r.background.cpu, 0.0);
        assert_eq!(r.background.ram_bytes, 0);
    }

    /// An ended background process keeps its time: its leaf is gone at the second reading, the run's total still holds the 0.5 s it burned.
    #[test]
    fn an_ended_background_process_keeps_its_time() {
        let t0 = Instant::now();
        let mut first = snapshot(
            t0,
            vec![leaf("l1", "a", 0), leaf("l2", "b", 0)],
            vec![
                process(10, Some("a"), 100, &[]),
                process(20, Some("b"), 50, &[]),
            ],
        );
        first.total_usec = Some(0);
        let (_, base) = advance(&Baselines::new(), &first);
        let mut second = snapshot(
            t0 + Duration::from_secs(1),
            vec![leaf("l1", "a", 100_000)],
            vec![process(10, Some("a"), 100, &[])],
        );
        second.total_usec = Some(600_000);
        let r = advance(&base, &second).0.report("a");
        assert_pct(r.app.cpu, 10.0);
        assert_pct(r.background.cpu, 50.0);
        assert_eq!(r.background.ram_bytes, 0, "the ended process is no member");
    }

    /// Read skew: the residual dips below zero by the reading's skew (4 cores x 10 ms over 1 s = 4% of a core) and is 0; 5% below is refused.
    #[test]
    fn skew_inside_the_bound_is_zero_beyond_it_refused() {
        let t0 = Instant::now();
        let at = |secs, span_ms, app_usec, total_usec| {
            let mut s = snapshot(
                t0 + Duration::from_secs(secs),
                vec![leaf("l1", "a", app_usec)],
                vec![process(10, Some("a"), 100, &[])],
            );
            s.total_usec = Some(total_usec);
            s.span = Duration::from_millis(span_ms);
            s
        };
        // app 30%, total 27%: the rest is -3%, inside 4%
        let (_, base) = advance(&Baselines::new(), &at(0, 0, 0, 0));
        let (inside, _) = advance(&base, &at(1, 10, 300_000, 270_000));
        assert_pct(inside.report("a").background.cpu, 0.0);
        // app 30%, total 25%: the rest is -5%, beyond 4%
        let (_, base) = advance(&Baselines::new(), &at(0, 0, 0, 0));
        let (beyond, _) = advance(&base, &at(1, 10, 300_000, 250_000));
        assert_eq!(beyond.report("a").background.cpu, Rate::Refused);
    }

    /// One client held by two processes (a passed fd) and twice by each: counted once, in VRAM and in the engine rate (0.5 s busy on capacity 2 in 1 s = 25%).
    #[test]
    fn a_client_in_two_processes_counts_once() {
        let t0 = Instant::now();
        let at = |t, busy| {
            let fds = [amd(42, busy), amd(42, busy)];
            snapshot(
                t,
                vec![],
                vec![
                    process(10, Some("a"), 1, &fds),
                    process(11, Some("a"), 1, &fds),
                ],
            )
        };
        let (_, base) = advance(&Baselines::new(), &at(t0, 0));
        let (measured, _) = advance(&base, &at(t0 + Duration::from_secs(1), 500_000_000));
        let r = measured.report("a");
        assert_pct(gfx(&r.app), 25.0);
        assert_eq!(r.app.vram_bytes, Some(4 * MIB));
        assert_eq!(
            r.background.vram_bytes, None,
            "the client is the app's, not counted again"
        );
    }

    /// A process and its leaf gone between readings: its leaf's counter drops out, the rest is measured as before. Its burn is in the run's total, so the period it ended in counts in `background` (0.35 s of the 0.6 s).
    #[test]
    fn a_process_that_ends_between_readings() {
        let t0 = Instant::now();
        let mut first = snapshot(
            t0,
            vec![leaf("l1", "a", 1_000_000), leaf("l2", "a", 2_000_000)],
            vec![
                process(10, Some("a"), 100, &[amd(42, 0)]),
                process(11, Some("a"), 50, &[amd(43, 9_000_000_000)]),
            ],
        );
        first.total_usec = Some(3_000_000);
        let (_, base) = advance(&Baselines::new(), &first);
        let mut second = snapshot(
            t0 + Duration::from_secs(1),
            vec![leaf("l1", "a", 1_250_000)],
            vec![process(10, Some("a"), 100, &[amd(42, 500_000_000)])],
        );
        second.total_usec = Some(3_600_000);
        let (measured, next) = advance(&base, &second);
        let r = measured.report("a");
        assert_pct(r.app.cpu, 25.0);
        assert_pct(r.background.cpu, 35.0);
        assert_pct(gfx(&r.app), 25.0);
        assert_eq!(r.app.ram_bytes, 100 * MIB);
        assert!(!next.contains_key(&Counter::Leaf("l2".to_owned())));
    }

    /// A counter that went back is refused for its period and the earlier value held: the next period is measured from it (100 -> 300 ms of ATL CPU over 2 s = 10%).
    #[test]
    fn backwards_counter_is_refused_then_held() {
        let t0 = Instant::now();
        let at = |secs, usec| {
            let mut s = snapshot(t0 + Duration::from_secs(secs), vec![], vec![]);
            s.atl_usec = Some(usec);
            s
        };
        let (_, base) = advance(&Baselines::new(), &at(0, 100_000));
        let (back, base) = advance(&base, &at(1, 50_000));
        assert_eq!(back.report("a").atl.cpu, Rate::Refused);
        let (on, _) = advance(&base, &at(2, 300_000));
        assert_pct(on.report("a").atl.cpu, 10.0);
    }

    /// DRM fds without usage keys: `NoEngines`, not a 0% engine; no DRM fd at all: `NoFd`.
    #[test]
    fn gpu_without_usage_keys_is_not_a_measure() {
        let no_keys = "drm-driver:\tnvidia-drm\ndrm-pdev:\t0000:01:00.0\n".to_owned();
        let s = snapshot(
            Instant::now(),
            vec![],
            vec![process(10, Some("a"), 1, &[no_keys])],
        );
        let (measured, _) = advance(&Baselines::new(), &s);
        assert_eq!(measured.report("a").app.gpu, Gpu::NoEngines);
        assert_eq!(measured.report("b").app.gpu, Gpu::NoFd);
    }
}
