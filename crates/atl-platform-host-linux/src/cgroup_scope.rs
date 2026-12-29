// SPDX-License-Identifier: AGPL-3.0-or-later
//! A cgroup subtree of this process's own, the systemd way (systemd.io CGROUP_DELEGATION: a program that makes cgroups below its own runs in a unit with `Delegate=yes`; nothing else may write there).
//! Already in a delegated unit (a service with `Delegate=yes`, a `systemd-run --user --scope -p Delegate=yes` scope): kept. Otherwise the user manager moves this process into a transient scope of its own with
//! `Delegate=true` (`StartTransientUnit` with `PIDs`, as podman's rootless `RunUnderSystemdScope` does): no unit file, no root, no host config. Its children started later inherit the scope.
//! The user manager is reached on the user bus at its fixed address `$XDG_RUNTIME_DIR/bus` (sd-bus `bus_set_address_user`, what `systemctl --user` falls back to), not `DBUS_SESSION_BUS_ADDRESS`: that may name another bus (a test's).
//! Not systemd's private socket: its replies carry a well-known name as sender, which zbus refuses as a direct peer's. No user bus or manager: an error naming the address.
//! [`enable_cpu`] then makes the subtree weigh and limit its children: the process moves into a leaf `host` first, as `cpu` or `cpuset` on a cgroup that holds processes leaves its children unjoinable (cgroup v2 no-internal-process rule).

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const NO_UNIT_FOR_PID: &str = "org.freedesktop.systemd1.NoUnitForPID";
/// How long the move may take: the manager answers with a job, and the job moves the pid.
const MOVE_WAIT: Duration = Duration::from_secs(5);
const MOVE_POLL: Duration = Duration::from_millis(5);
/// The cgroup v2 mount.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
/// The leaf this process and every child that is no app process run in once `cpu` is on.
const HOST_LEAF: &str = "host";

/// Where this process's cgroup subtree comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delegation {
    /// The unit it was started in is delegated already.
    Inherited(String),
    /// A transient scope made for it.
    Scope(String),
}

fn err(what: &str, e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{what}: {e}"))
}

/// This process's cgroup v2 path (`0::` line of /proc/self/cgroup).
fn own_cgroup() -> io::Result<String> {
    let text = std::fs::read_to_string("/proc/self/cgroup")?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("/proc/self/cgroup: no cgroup v2 line"))
}

/// The cgroup the app processes' leaves go in, and what those take from its controllers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppCgroups {
    pub dir: PathBuf,
    /// Err: why `cpu` is not on (the tier line's text); the leaves then weigh nothing.
    pub cpu: Result<(), String>,
    /// Ok: the cores a Background leaf is limited to (kernel list format); Err: why `cpuset` is not on (the tier line's text); the leaves then take every core their parent has.
    pub background_cores: Result<String, String>,
}

impl AppCgroups {
    /// atld's own leaf in [`Self::dir`] (`cpu` on): atld, its helpers and every process no app owns.
    pub fn host_dir(&self) -> PathBuf {
        self.dir.join(HOST_LEAF)
    }
}

/// This process's cgroup v2 dir under the mount.
pub fn own_dir() -> io::Result<PathBuf> {
    Ok(Path::new(CGROUP_ROOT).join(own_cgroup()?.trim_start_matches('/')))
}

/// Turns `cpu` and `cpuset` on for the children of this process's cgroup, after moving this process into the leaf [`HOST_LEAF`] of it. Call after [`ensure_delegated`], before any child: children stay where this process is.
/// Each controller is on or off by its own reason: not delegated, or another process in the cgroup (then nothing is moved or written).
pub fn enable_cpu() -> io::Result<AppCgroups> {
    let dir = own_dir()?;
    let (cpu, background_cores) = enable_in(&dir, std::process::id());
    Ok(AppCgroups {
        dir,
        cpu,
        background_cores,
    })
}

/// `cpu` and `cpuset` are separate writes to `cgroup.subtree_control`: a missing one leaves the other on.
fn enable_in(dir: &Path, pid: u32) -> (Result<(), String>, Result<String, String>) {
    let controllers = match read(dir, "cgroup.controllers") {
        Ok(text) => text,
        Err(why) => return (Err(why.to_string()), Err(why.to_string())),
    };
    let delegated = |name: &str| controllers.split_whitespace().any(|c| c == name);
    let not_delegated = |name: &str| {
        format!(
            "{name} is not delegated to {} (controllers: {})",
            dir.display(),
            controllers.trim()
        )
    };
    let (cpu, cpuset) = (delegated("cpu"), delegated("cpuset"));
    if !cpu && !cpuset {
        return (Err(not_delegated("cpu")), Err(not_delegated("cpuset")));
    }
    if let Err(why) = move_to_host(dir, pid) {
        let why = why.to_string();
        return (Err(why.clone()), Err(why));
    }
    let cpu = if cpu {
        put(&dir.join("cgroup.subtree_control"), "+cpu").map_err(|e| e.to_string())
    } else {
        Err(not_delegated("cpu"))
    };
    let cores = if cpuset {
        background_cores_on(dir).map_err(|e| e.to_string())
    } else {
        Err(not_delegated("cpuset"))
    };
    (cpu, cores)
}

/// Moves this process into [`HOST_LEAF`] of `dir`, so `dir` can enable controllers: refused, nothing written, when another process is left in it.
fn move_to_host(dir: &Path, pid: u32) -> io::Result<()> {
    let own = pid.to_string();
    let others: Vec<String> = read(dir, "cgroup.procs")?
        .lines()
        .filter(|l| *l != own)
        .map(str::to_owned)
        .collect();
    if !others.is_empty() {
        return Err(io::Error::other(format!(
            "{} holds other processes (pids {}): controllers cannot be enabled beside them",
            dir.display(),
            others.join(", ")
        )));
    }
    let leaf = dir.join(HOST_LEAF);
    std::fs::create_dir(&leaf).map_err(|e| err(&format!("{}", leaf.display()), e))?;
    put(&leaf.join("cgroup.procs"), &own)
}

/// Enables `cpuset` in `dir` and returns the list a Background leaf gets: the cores of `dir`'s `cpuset.cpus.effective`, the last of them ([`background_share`]).
/// The effective set is read first: it exists only where the parent enables `cpuset`, which `cgroup.controllers` lists.
fn background_cores_on(dir: &Path) -> io::Result<String> {
    let cores = parse_list(&read(dir, "cpuset.cpus.effective")?)?;
    let list = format_list(background_share(&cores));
    put(&dir.join("cgroup.subtree_control"), "+cpuset")?;
    Ok(list)
}

/// The last `max(1, n / 4)` of the `n` cores (sorted): a Background leaf's share, a quarter of the host and never none.
fn background_share(cores: &[u32]) -> &[u32] {
    let keep = (cores.len() / 4).max(1);
    &cores[cores.len().saturating_sub(keep)..]
}

/// A kernel list (`0-2,5`, as in `cpuset.cpus`) as its sorted cores.
fn parse_list(text: &str) -> io::Result<Vec<u32>> {
    let bad = || io::Error::other(format!("not a cpu list: {:?}", text.trim()));
    let mut cores = Vec::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let (lo, hi) = match part.split_once('-') {
            Some((lo, hi)) => (lo, hi),
            None => (part, part),
        };
        let lo: u32 = lo.trim().parse().map_err(|_| bad())?;
        let hi: u32 = hi.trim().parse().map_err(|_| bad())?;
        if lo > hi {
            return Err(bad());
        }
        cores.extend(lo..=hi);
    }
    if cores.is_empty() {
        return Err(bad());
    }
    cores.sort_unstable();
    cores.dedup();
    Ok(cores)
}

/// Sorted cores as a kernel list: runs as `a-b`, the rest separated by commas (`1,3-4`).
fn format_list(cores: &[u32]) -> String {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &c in cores {
        match runs.last_mut() {
            Some((_, hi)) if *hi + 1 == c => *hi = c,
            _ => runs.push((c, c)),
        }
    }
    runs.iter()
        .map(|&(lo, hi)| {
            if lo == hi {
                lo.to_string()
            } else {
                format!("{lo}-{hi}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn read(dir: &Path, name: &str) -> io::Result<String> {
    let path = dir.join(name);
    std::fs::read_to_string(&path).map_err(|e| err(&format!("{}", path.display()), e))
}

fn put(path: &Path, text: &str) -> io::Result<()> {
    std::fs::write(path, text).map_err(|e| err(&format!("{}", path.display()), e))
}

/// The systemd interface carrying `Delegate` for a unit of this name's type; slices and the rest have none.
fn delegate_interface(unit: &str) -> Option<&'static str> {
    if unit.ends_with(".scope") {
        Some("org.freedesktop.systemd1.Scope")
    } else if unit.ends_with(".service") {
        Some("org.freedesktop.systemd1.Service")
    } else {
        None
    }
}

fn call(
    bus: &Connection,
    path: &str,
    iface: &str,
    method: &str,
    body: &(impl zbus::export::serde::Serialize + zbus::Type),
) -> io::Result<zbus::Message> {
    zbus::block_on(bus.call_method(Some(SYSTEMD), path, Some(iface), method, body))
        .map_err(|e| err(&format!("systemd {method}"), e))
}

fn property(bus: &Connection, path: &str, iface: &str, name: &str) -> io::Result<OwnedVariant> {
    call(bus, path, PROPERTIES, "Get", &(iface, name))?
        .body()
        .deserialize::<OwnedVariant>()
        .map_err(|e| err(name, e))
}

/// The uid EXTERNAL authentication names: `euid` as the parent user namespace sees it (`uid_map` lines `inside outside count`), which is what the bus daemon reads from SO_PEERCRED.
/// Without it a process in a user namespace of its own (`unshare -Ur`: uid 0 inside) sends 0 and is rejected. One level only: a bus two namespaces up is out of reach of `uid_map`.
fn bus_uid(uid_map: &str, euid: u32) -> u32 {
    uid_map
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().map(str::parse::<u32>);
            Some((f.next()?.ok()?, f.next()?.ok()?, f.next()?.ok()?))
        })
        .find(|&(inside, _, count)| euid.checked_sub(inside).is_some_and(|o| o < count))
        .map_or(euid, |(inside, outside, _)| outside + (euid - inside))
}

/// The user manager's unit holding `pid`; None for a pid outside the manager's tree (systemd `NoUnitForPID`: a shell of the system manager's -- WSL's /init.scope, an ssh or tty
/// session-N.scope, cron), which the manager still moves into a scope of its own (`systemd-run --user --scope` does the same from there).
fn unit_of(bus: &Connection, pid: u32) -> io::Result<Option<OwnedObjectPath>> {
    match zbus::block_on(bus.call_method(
        Some(SYSTEMD),
        SYSTEMD_PATH,
        Some(MANAGER),
        "GetUnitByPID",
        &(pid,),
    )) {
        Ok(reply) => reply
            .body()
            .deserialize()
            .map(Some)
            .map_err(|e| err("GetUnitByPID", e)),
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == NO_UNIT_FOR_PID => Ok(None),
        Err(e) => Err(err("systemd GetUnitByPID", e)),
    }
}

/// The user manager's bus (see the module doc).
fn user_bus() -> io::Result<Connection> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR unset: no user bus"))?;
    let address = format!("unix:path={}/bus", runtime.to_string_lossy());
    zbus::block_on(
        zbus::connection::Builder::address(address.as_str())
            .user_id(bus_uid(
                &std::fs::read_to_string("/proc/self/uid_map")?,
                rustix::process::geteuid().as_raw(),
            ))
            .build(),
    )
    .map_err(|e| err(&format!("the user bus {address}"), e))
}

/// Makes sure this process may make cgroups below its own (see the module doc). Call before starting any thread or child that should share the subtree.
pub fn ensure_delegated() -> io::Result<Delegation> {
    let bus = user_bus()?;
    let pid = std::process::id();
    if let Some(unit) = unit_of(&bus, pid)? {
        let id = String::try_from(property(
            &bus,
            unit.as_str(),
            "org.freedesktop.systemd1.Unit",
            "Id",
        )?)
        .map_err(|e| err("Id", e))?;
        if let Some(iface) = delegate_interface(&id)
            && bool::try_from(property(&bus, unit.as_str(), iface, "Delegate")?)
                .map_err(|e| err("Delegate", e))?
        {
            return Ok(Delegation::Inherited(id));
        }
    }
    let scope = format!("atld-{pid}.scope");
    let props: Vec<(&str, Variant<'_>)> = vec![
        ("Description", Variant::from("atld")),
        ("PIDs", Variant::from(vec![pid])),
        ("Delegate", Variant::from(true)),
    ];
    let aux: Vec<(&str, Vec<(&str, Variant<'_>)>)> = vec![];
    call(
        &bus,
        SYSTEMD_PATH,
        MANAGER,
        "StartTransientUnit",
        &(scope.as_str(), "fail", props, aux),
    )?;
    // the reply is the job; the move is done when the cgroup file names the scope
    let deadline = Instant::now() + MOVE_WAIT;
    loop {
        if own_cgroup()?.ends_with(&format!("/{scope}")) {
            return Ok(Delegation::Scope(scope));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "systemd did not move pid {pid} into {scope} within {MOVE_WAIT:?}"
            )));
        }
        std::thread::sleep(MOVE_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// pid 1 is the system manager's, outside the user manager's tree (the case of an atld started from a WSL or ssh shell): no unit, so ensure_delegated makes a scope instead of failing.
    /// Needs the user bus, as every gate starting atld does.
    #[test]
    fn a_pid_outside_the_user_manager_has_no_unit() {
        let bus = user_bus().expect("the user bus");
        assert_eq!(unit_of(&bus, 1).expect("GetUnitByPID of pid 1"), None);
    }

    /// A directory of plain files standing for a cgroup: what [`enable_cpu_in`] reads and leaves behind. Removed on drop.
    struct Fake(PathBuf);

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `effective` is the parent's `cpuset.cpus.effective`, read by the cpuset path.
    fn cgroup(tag: &str, controllers: &str, procs: &str, effective: &str) -> Fake {
        let dir = std::env::temp_dir().join(format!("atl-cgroup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("fake cgroup");
        std::fs::write(dir.join("cgroup.controllers"), controllers).expect("controllers");
        std::fs::write(dir.join("cgroup.procs"), procs).expect("procs");
        std::fs::write(dir.join("cpuset.cpus.effective"), effective).expect("effective");
        Fake(dir)
    }

    fn untouched(dir: &Path) -> bool {
        !dir.join(HOST_LEAF).exists() && !dir.join("cgroup.subtree_control").exists()
    }

    fn subtree(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("cgroup.subtree_control")).expect("subtree_control")
    }

    /// Both delegated, 16 cores: atld moves into `host`; the last write to `subtree_control` is `+cpuset` (after `+cpu`); the list is the top four cores.
    #[test]
    fn cpu_and_cpuset_are_enabled_from_the_host_leaf() {
        let dir = cgroup("on", "cpu cpuset memory pids\n", "42\n", "0-15\n");
        let (cpu, cores) = enable_in(&dir.0, 42);
        assert_eq!(cpu, Ok(()));
        assert_eq!(cores, Ok("12-15".to_owned()));
        assert_eq!(
            std::fs::read_to_string(dir.0.join("host/cgroup.procs")).expect("host"),
            "42"
        );
        assert_eq!(subtree(&dir.0), "+cpuset");
    }

    /// `cpuset` missing: the weights come on alone, and the reason names `cpuset`.
    #[test]
    fn without_cpuset_the_weights_stay_on() {
        let dir = cgroup("nocpuset", "cpu memory pids\n", "42\n", "0-3\n");
        let (cpu, cores) = enable_in(&dir.0, 42);
        assert_eq!(cpu, Ok(()));
        let why = cores.expect_err("no cpuset");
        assert!(why.starts_with("cpuset is not delegated to "), "{why}");
        assert_eq!(subtree(&dir.0), "+cpu");
    }

    /// `cpu` missing: `cpuset` still comes on (its own write), and the `cpu` reason is returned.
    #[test]
    fn without_cpu_cpuset_still_comes_on() {
        let dir = cgroup("nocpu", "cpuset memory pids\n", "42\n", "0-3\n");
        let (cpu, cores) = enable_in(&dir.0, 42);
        let why = cpu.expect_err("no cpu");
        assert!(why.starts_with("cpu is not delegated to "), "{why}");
        assert_eq!(cores, Ok("3".to_owned()));
        assert_eq!(subtree(&dir.0), "+cpuset");
    }

    #[test]
    fn with_neither_nothing_is_written() {
        let dir = cgroup("neither", "memory pids\n", "42\n", "0-3\n");
        let (cpu, cores) = enable_in(&dir.0, 42);
        assert!(
            cpu.expect_err("no cpu")
                .starts_with("cpu is not delegated to ")
        );
        assert!(
            cores
                .expect_err("no cpuset")
                .starts_with("cpuset is not delegated to ")
        );
        assert!(untouched(&dir.0));
    }

    #[test]
    fn a_process_left_in_the_parent_refuses_and_writes_nothing() {
        let dir = cgroup("trap", "cpu cpuset memory pids\n", "7\n42\n", "0-3\n");
        let (cpu, cores) = enable_in(&dir.0, 42);
        for r in [cpu.map(|_| ()), cores.map(|_| ())] {
            let e = r.expect_err("the trap");
            assert!(e.contains("holds other processes (pids 7)"), "{e}");
        }
        assert!(untouched(&dir.0));
    }

    /// Background list from the parent's cores: the last `n / 4` (at least one), counted from the parsed list, so a gap counts as nothing.
    #[test]
    fn background_list_is_a_quarter_of_the_cores_the_last_ones() {
        let cores = |text: &str| background_share(&parse_list(text).expect("list")).to_vec();
        assert_eq!(cores("0\n"), vec![0]); // 1 core: max(1, 0)
        assert_eq!(cores("0-3\n"), vec![3]); // 4 cores: 1
        assert_eq!(cores("0-5\n"), vec![5]); // 6 cores: 6 / 4 = 1
        assert_eq!(cores("0-15\n"), vec![12, 13, 14, 15]); // 16 cores: 4
        assert_eq!(cores("0-2,5\n"), vec![5]); // 4 cores with a gap: the last one
        assert_eq!(format_list(&cores("0-15\n")), "12-15");
        assert_eq!(format_list(&cores("0-2,5,7-9\n")), "9"); // 7 cores: 1
    }

    #[test]
    fn the_kernel_list_parses_to_sorted_cores() {
        assert_eq!(parse_list("0-2,5\n").expect("list"), vec![0, 1, 2, 5]);
        assert_eq!(parse_list("3\n").expect("list"), vec![3]);
        assert_eq!(parse_list("6,0-1\n").expect("list"), vec![0, 1, 6]);
        assert!(parse_list("\n").is_err());
        assert!(parse_list("2-\n").is_err());
        assert!(parse_list("5-2\n").is_err());
    }

    #[test]
    fn a_list_formats_in_runs() {
        assert_eq!(format_list(&[0]), "0");
        assert_eq!(format_list(&[1, 3, 4]), "1,3-4");
        assert_eq!(format_list(&[12, 13, 14, 15]), "12-15");
    }

    #[test]
    fn only_scopes_and_services_carry_delegate() {
        assert!(delegate_interface("run-r1.scope").is_some());
        assert!(delegate_interface("atld.service").is_some());
        assert_eq!(delegate_interface("app.slice"), None);
    }

    /// `unshare -Ur` by uid 1000: inside 0 is outside 1000; the initial namespace's identity map and an unmapped uid keep the uid.
    #[test]
    fn the_bus_sees_the_parent_namespace_uid() {
        assert_eq!(bus_uid("         0       1000          1\n", 0), 1000);
        assert_eq!(bus_uid("         0          0 4294967295\n", 1000), 1000);
        assert_eq!(bus_uid("0 100000 1000\n1000 1000 1\n", 1000), 1000);
        assert_eq!(bus_uid("0 100000 65536\n", 5), 100005);
        assert_eq!(bus_uid("", 7), 7);
    }
}
