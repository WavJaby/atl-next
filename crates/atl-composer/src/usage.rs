// SPDX-License-Identifier: AGPL-3.0-or-later
//! The app's own CPU, memory and GPU use for the debug overlay (plan debug-overlay.md S5); overlay.rs draws the rows.
//! `self` is the composer's process: the app's process, or the QEMU process of a translated app. Counted: its threads (`/proc/self/stat` is the whole thread group) and its own DRM fds (an fd passed in counts). Not counted: its children, the other processes of its pid namespace, the allocator service.
//! Parsing and the rate math are pure (text and values in, values out); [`read_self`] is the only IO, and runs only while the overlay is visible (ui_window.rs `spawn_refresh`).
//! GPU: per (device, engine), the sum over the process's DRM clients of busy-ns delta / (elapsed x capacity). A client is counted once however many fds show it (drm-usage-stats.rst: `drm-client-id` is per `drm_file`).

use std::collections::BTreeMap;
use std::fs;
use std::time::Instant;

/// A client's key: `drm-client-id`, with `drm-pdev` when the id is unique per device only.
pub type ClientKey = (Option<String>, u64);

/// One DRM client of this process: its device name (`drm-pdev`, else `drm-driver`) and its engines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub device: String,
    /// `drm-engine-<keystr>`: busy ns, cumulative.
    pub engines: BTreeMap<String, u64>,
    /// `drm-engine-capacity-<keystr>`; an engine without one has capacity 1.
    pub capacity: BTreeMap<String, u64>,
}

/// The DRM keys of one fdinfo text.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Fd {
    pub driver: String,
    pub pdev: Option<String>,
    pub client: Option<u64>,
    pub engines: BTreeMap<String, u64>,
    pub capacity: BTreeMap<String, u64>,
}

/// What the DRM fds of the process show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drm {
    /// No DRM fd: the process uses no DRM device (WSL's /dev/dxg has no fdinfo).
    NoFd,
    /// DRM fds, but none with a client id and engine keys.
    NoEngines,
    Clients(BTreeMap<ClientKey, Client>),
}

/// `/proc/<pid>/stat`: utime + stime in ticks (USER_HZ), and the resident set in pages.
#[derive(Debug, PartialEq, Eq)]
pub struct Stat {
    pub ticks: u64,
    pub rss_pages: u64,
}

/// One reading of the process's counters.
#[derive(Debug, Clone)]
pub struct Reading {
    pub at: Instant,
    pub ticks: u64,
    pub rss_bytes: u64,
    pub drm: Drm,
}

/// A counter's rate over one period. `Pct` is percent of the counter's unit: one core for CPU, one engine's capacity for GPU.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rate {
    /// No earlier value to take it from: the first reading, or a client new since the last one.
    Waiting,
    /// The counter went back: this period is refused, the earlier value kept.
    Refused,
    Pct(f64),
}

/// One (device, engine): the sum over the process's clients on it.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineRate {
    pub device: String,
    pub engine: String,
    pub rate: Rate,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Gpu {
    NoFd,
    NoEngines,
    Engines(Vec<EngineRate>),
}

/// The process's usage over the last period. `Waiting`: no earlier reading. `Gone`: its stat cannot be read.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Usage {
    #[default]
    Waiting,
    Gone,
    Read {
        cpu: Rate,
        rss_bytes: u64,
        gpu: Gpu,
    },
}

/// A counter: the process's CPU ticks, or one client's engine.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Counter {
    Cpu,
    Engine(ClientKey, String),
}

/// Each counter's last accepted value and the instant it was read at.
pub type Baselines = BTreeMap<Counter, (u64, Instant)>;

/// proc(5) fields 14 utime, 15 stime, 24 rss. `comm` (field 2) may hold spaces and `)`: the fields start after the last `)`, field 3 being the first word.
pub fn parse_stat(text: &str) -> Option<Stat> {
    let rest = text.get(text.rfind(')')? + 1..)?;
    let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
    // field n is fields[n - 3]
    let field = |n: usize| fields.get(n - 3)?.parse::<u64>().ok();
    Some(Stat {
        ticks: field(14)?.checked_add(field(15)?)?,
        rss_pages: field(24)?,
    })
}

/// One fdinfo text: None when the fd is not a DRM fd (no `drm-driver`). Lines are `key:\tvalue`; `drm-engine-<k>` is `<uint> ns`, `drm-engine-capacity-<k>` is `<uint>`; other keys are ignored.
pub fn parse_fdinfo(text: &str) -> Option<Fd> {
    let mut fd = Fd::default();
    let mut drm = false;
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
    drm.then_some(fd)
}

/// The DRM clients behind fdinfo texts. Fds of one client (same `drm-pdev` and `drm-client-id`) count once: the first fd's values (the kernel repeats the client's counters on each).
/// A DRM fd without a client id or engine keys is not counted: its fds cannot be told apart from another client's.
pub fn clients<'a>(texts: impl IntoIterator<Item = &'a str>) -> Drm {
    let mut seen_fd = false;
    let mut found = BTreeMap::new();
    for text in texts {
        let Some(fd) = parse_fdinfo(text) else {
            continue;
        };
        seen_fd = true;
        let Some(id) = fd.client.filter(|_| !fd.engines.is_empty()) else {
            continue;
        };
        let device = fd.pdev.clone().unwrap_or_else(|| fd.driver.clone());
        found.entry((fd.pdev, id)).or_insert(Client {
            device,
            engines: fd.engines,
            capacity: fd.capacity,
        });
    }
    if !found.is_empty() {
        Drm::Clients(found)
    } else if seen_fd {
        Drm::NoEngines
    } else {
        Drm::NoFd
    }
}

/// The process's counters now, from `/proc/self`. None when its stat cannot be read or parsed: the process is gone.
/// An unreadable fdinfo is skipped (its fd is not counted), not a gone process.
pub fn read_self() -> Option<Reading> {
    let at = Instant::now();
    let stat = parse_stat(&fs::read_to_string("/proc/self/stat").ok()?)?;
    let texts: Vec<String> = fs::read_dir("/proc/self/fdinfo")
        .into_iter()
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.ok()?.path()).ok())
        .collect();
    Some(Reading {
        at,
        ticks: stat.ticks,
        rss_bytes: stat.rss_pages * rustix::param::page_size() as u64,
        drm: clients(texts.iter().map(String::as_str)),
    })
}

/// Busy ns per CPU tick: a tick is 1 / USER_HZ s.
fn ns_per_tick() -> f64 {
    1e9 / rustix::param::clock_ticks_per_second() as f64
}

/// The usage over the period ending at `now`, and the baselines for the next period. `None` (the process is gone) drops every baseline.
/// A counter that went back keeps its earlier value and instant (drm-usage-stats: stay with the larger previous value until a monotonic update). A counter absent from `now` drops out.
pub fn advance(base: &Baselines, now: Option<&Reading>) -> (Usage, Baselines) {
    let Some(now) = now else {
        return (Usage::Gone, Baselines::new());
    };
    let mut next = Baselines::new();
    let cpu = step(
        base,
        &mut next,
        Counter::Cpu,
        now.ticks,
        now.at,
        ns_per_tick(),
    );
    let gpu = match &now.drm {
        Drm::NoFd => Gpu::NoFd,
        Drm::NoEngines => Gpu::NoEngines,
        Drm::Clients(clients) => {
            let mut groups: BTreeMap<(String, String), Rate> = BTreeMap::new();
            for (key, client) in clients {
                for (engine, &busy) in &client.engines {
                    // capacity 0 is not allowed (drm-usage-stats): the engine is not measured
                    let capacity = client.capacity.get(engine).copied().unwrap_or(1);
                    if capacity == 0 {
                        continue;
                    }
                    let counter = Counter::Engine(key.clone(), engine.clone());
                    let rate = step(
                        base,
                        &mut next,
                        counter,
                        busy,
                        now.at,
                        1.0 / capacity as f64,
                    );
                    let group = groups
                        .entry((client.device.clone(), engine.clone()))
                        .or_insert(Rate::Waiting);
                    *group = combine(*group, rate);
                }
            }
            if groups.is_empty() {
                Gpu::NoEngines
            } else {
                Gpu::Engines(
                    groups
                        .into_iter()
                        .map(|((device, engine), rate)| EngineRate {
                            device,
                            engine,
                            rate,
                        })
                        .collect(),
                )
            }
        }
    };
    (
        Usage::Read {
            cpu,
            rss_bytes: now.rss_bytes,
            gpu,
        },
        next,
    )
}

/// One counter against its baseline: `Pct` = delta x weight / elapsed x 100. `weight` = unit ns per count (CPU: ns per tick; GPU: 1 / capacity).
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

/// The rate of one (device, engine) from its clients: measured clients add up; a client still waiting adds nothing yet; a refused one refuses the sum.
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

    /// A stat line whose comm holds a space and a `)`: fields 14 and 15 are 4500 and 1500 ticks, field 24 is 12345 pages.
    const STAT: &str = "4242 (atl (app) v2) S 1 4242 4242 0 -1 4194560 100 0 0 0 4500 1500 0 0 20 0 42 0 123456 1234567890 12345 18446744073709551615 0 0 0";

    /// An amdgpu fd of client `id` with `gfx` busy ns on a capacity-2 engine, plus a memory key and a non-engine key that must be ignored.
    fn amd(id: u64, gfx: u64) -> String {
        format!(
            "pos:\t0\nflags:\t02100002\nmnt_id:\t27\nino:\t1234\ndrm-driver:\tamdgpu\ndrm-pdev:\t{PDEV}\ndrm-client-id:\t{id}\ndrm-engine-gfx:\t{gfx} ns\ndrm-engine-compute:\t0 ns\ndrm-engine-capacity-gfx:\t2\ndrm-memory-vram:\t1024 KiB\n"
        )
    }

    fn reading(at: Instant, ticks: u64, texts: &[String]) -> Reading {
        Reading {
            at,
            ticks,
            rss_bytes: 1 << 20,
            drm: clients(texts.iter().map(String::as_str)),
        }
    }

    fn pct(rate: Rate) -> f64 {
        match rate {
            Rate::Pct(p) => p,
            other => panic!("{other:?} is not a percentage"),
        }
    }

    fn assert_pct(rate: Rate, want: f64) {
        assert!((pct(rate) - want).abs() < 1e-9, "{rate:?} != {want}%");
    }

    fn gpu_of(usage: &Usage) -> &Gpu {
        match usage {
            Usage::Read { gpu, .. } => gpu,
            other => panic!("no reading: {other:?}"),
        }
    }

    /// The `gfx` row's rate. Rows are sorted by engine name, so `rows[0]` is `compute`.
    fn gfx(usage: &Usage) -> Rate {
        match gpu_of(usage) {
            Gpu::Engines(rows) => rows
                .iter()
                .find(|r| r.engine == "gfx")
                .map(|r| r.rate)
                .expect("a gfx row"),
            other => panic!("{other:?}"),
        }
    }

    fn cpu_of(usage: &Usage) -> Rate {
        match usage {
            Usage::Read { cpu, .. } => *cpu,
            other => panic!("no reading: {other:?}"),
        }
    }

    /// utime 4500 + stime 1500 ticks; rss 12345 pages, the comm's `)` and spaces do not shift the fields.
    #[test]
    fn stat_fields_after_the_comm() {
        assert_eq!(
            parse_stat(STAT),
            Some(Stat {
                ticks: 6000,
                rss_pages: 12345
            })
        );
    }

    #[test]
    fn stat_missing_fields_is_none() {
        assert_eq!(parse_stat("4242 (atl) S 1 2"), None);
        assert_eq!(parse_stat("no parenthesis at all"), None);
    }

    /// The amdgpu keys: device from pdev, engines as ns, the capacity line apart from the engine lines.
    #[test]
    fn fdinfo_keys_of_a_drm_fd() {
        let fd = parse_fdinfo(&amd(42, 1_000_000_000)).expect("a DRM fd");
        assert_eq!(fd.driver, "amdgpu");
        assert_eq!(fd.pdev.as_deref(), Some(PDEV));
        assert_eq!(fd.client, Some(42));
        assert_eq!(
            fd.engines,
            BTreeMap::from([("gfx".to_owned(), 1_000_000_000), ("compute".to_owned(), 0)])
        );
        assert_eq!(fd.capacity, BTreeMap::from([("gfx".to_owned(), 2)]));
    }

    #[test]
    fn a_plain_fd_is_not_drm() {
        assert_eq!(parse_fdinfo("pos:\t0\nflags:\t02\nmnt_id:\t12\n"), None);
    }

    /// Two fds of client 42 (a dup) count once; client 43 is a second client.
    #[test]
    fn shared_client_counts_once() {
        let dup = [amd(42, 1), amd(42, 1)];
        match clients(dup.iter().map(String::as_str)) {
            Drm::Clients(found) => assert_eq!(found.len(), 1),
            other => panic!("{other:?}"),
        }
        let two = [amd(42, 1), amd(43, 1)];
        match clients(two.iter().map(String::as_str)) {
            Drm::Clients(found) => assert_eq!(found.len(), 2),
            other => panic!("{other:?}"),
        }
    }

    /// gfx +1 s of busy time in 1 s on a capacity-2 engine is 50%; counted twice (the dup) it would read 100%.
    #[test]
    fn shared_client_is_not_doubled_in_the_rate() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let (_, base) = advance(
            &Baselines::new(),
            Some(&reading(t0, 0, &[amd(42, 0), amd(42, 0)])),
        );
        let (usage, _) = advance(
            &base,
            Some(&reading(
                t1,
                0,
                &[amd(42, 1_000_000_000), amd(42, 1_000_000_000)],
            )),
        );
        assert_pct(gfx(&usage), 50.0);
    }

    /// CPU: 50 ticks (0.5 s) in 1 s is 50% of one core. GPU: 0.5 s busy on a capacity-2 engine in 1 s is 25%.
    #[test]
    fn cpu_and_gpu_percent_from_deltas() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let (_, base) = advance(
            &Baselines::new(),
            Some(&reading(t0, 1000, &[amd(42, 1_000_000_000)])),
        );
        let (usage, _) = advance(&base, Some(&reading(t1, 1050, &[amd(42, 1_500_000_000)])));
        assert_pct(cpu_of(&usage), 50.0);
        assert_pct(gfx(&usage), 25.0);
        let Usage::Read { rss_bytes, .. } = usage else {
            panic!("no reading")
        };
        assert_eq!(rss_bytes, 1 << 20);
    }

    /// Two clients on one engine: their busy time adds (25% + 25% = 50%), one row.
    #[test]
    fn clients_on_one_engine_add_up() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let before = [amd(42, 0), amd(43, 0)];
        let after = [amd(42, 500_000_000), amd(43, 500_000_000)];
        let (_, base) = advance(&Baselines::new(), Some(&reading(t0, 0, &before)));
        let (usage, _) = advance(&base, Some(&reading(t1, 0, &after)));
        assert_pct(gfx(&usage), 50.0);
    }

    /// A client new since the last reading adds nothing yet: the old client's 25% alone.
    #[test]
    fn new_client_waits_for_its_second_reading() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let (_, base) = advance(&Baselines::new(), Some(&reading(t0, 0, &[amd(42, 0)])));
        let (usage, _) = advance(
            &base,
            Some(&reading(
                t1,
                0,
                &[amd(42, 500_000_000), amd(43, 9_000_000_000)],
            )),
        );
        assert_pct(gfx(&usage), 25.0);
    }

    /// A counter that went back is refused for its period, and the earlier larger value is held: the next period is measured from it (t0 -> t2).
    /// Hand-derived: CPU 1000 -> 1100 ticks in 2 s = 1 s CPU / 2 s = 50%; GPU 2e9 -> 2.2e9 ns on capacity 2 in 2 s = 0.1e9 / 2e9 = 5%.
    /// Resetting the baseline to the refused value would read 200% (CPU: 200 ticks in 1 s) and 70% (GPU).
    #[test]
    fn backwards_counter_is_refused_then_held() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);
        let (_, base) = advance(
            &Baselines::new(),
            Some(&reading(t0, 1000, &[amd(42, 2_000_000_000)])),
        );
        let (back, base) = advance(&base, Some(&reading(t1, 900, &[amd(42, 1_500_000_000)])));
        assert_eq!(cpu_of(&back), Rate::Refused);
        assert_eq!(gfx(&back), Rate::Refused);
        let (usage, _) = advance(&base, Some(&reading(t2, 1100, &[amd(42, 2_200_000_000)])));
        assert_pct(cpu_of(&usage), 50.0);
        assert_pct(gfx(&usage), 5.0);
    }

    /// A gone process has no rates and no baselines: the next reading waits, it does not measure from the old one.
    #[test]
    fn gone_process_drops_its_baselines() {
        let t0 = Instant::now();
        let (_, base) = advance(&Baselines::new(), Some(&reading(t0, 1000, &[amd(42, 0)])));
        let (gone, base) = advance(&base, None);
        assert_eq!(gone, Usage::Gone);
        assert!(base.is_empty());
        let (back, _) = advance(
            &base,
            Some(&reading(t0 + Duration::from_secs(1), 1050, &[amd(42, 0)])),
        );
        assert_eq!(cpu_of(&back), Rate::Waiting);
    }

    /// No DRM fd: `NoFd`. DRM fds without engine keys: `NoEngines`. Neither is a 0% engine.
    #[test]
    fn gpu_without_usage_keys_is_not_a_measure() {
        let t0 = Instant::now();
        let plain = reading(t0, 0, &["pos:\t0\n".to_owned()]);
        assert_eq!(plain.drm, Drm::NoFd);
        let (usage, _) = advance(&Baselines::new(), Some(&plain));
        assert_eq!(gpu_of(&usage), &Gpu::NoFd);
        let no_keys = "drm-driver:\tnvidia-drm\ndrm-pdev:\t0000:01:00.0\n";
        let (usage, _) = advance(
            &Baselines::new(),
            Some(&reading(t0, 0, &[no_keys.to_owned()])),
        );
        assert_eq!(gpu_of(&usage), &Gpu::NoEngines);
    }

    /// On Linux the test process reads itself: its RSS is set, and a 300 ms spin adds CPU ticks (30 at USER_HZ 100; 5 is the floor on a loaded host).
    #[test]
    fn reads_this_process() {
        let before = read_self().expect("own stat");
        assert!(before.rss_bytes > 0);
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            std::hint::black_box(0u64);
        }
        let after = read_self().expect("own stat");
        assert!(
            after.ticks.saturating_sub(before.ticks) >= 5,
            "{} -> {}",
            before.ticks,
            after.ticks
        );
    }
}
