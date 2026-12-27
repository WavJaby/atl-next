// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-specialize after a real fork (prefork plan P0): each case runs this binary as a zygote-like parent under atl-sandbox (the zygote's plan) -- own user namespace with every capability, own pid namespace, the host's network,
//! the host root read-only, a tmpfs /tmp -- which mounts its own `/proc` with `hidepid=invisible` (as the plan's zygote profile does), forks, and the child specializes and checks what it can reach.
//! Gate = no arguments: every case, one `<case>: pass|FAIL ...` line each. `-- --bench N`: N sequential forks of a 40-bind plan, prints median / p90 / max specialize µs.
//! Zygote mode = `--zygote <case>` (argv from the gate).
//! harness = false: libtest's threads would make the parent multi-threaded, and a fork from a multi-threaded parent is not the zygote's situation.
#![expect(
    clippy::disallowed_types,
    reason = "the gate starts its zygote-like parent under atl-sandbox directly: this is the sandbox's test, not a runtime process"
)]

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use atl_specialize::{FdRole, Grant, IdMap, Mount, Plan, Request, specialize};

const CASES: &[&str] = &[
    "child_sees_only_its_package_dirs",
    "child_without_internet_has_loopback_only",
    "child_runs_as_app_uid",
    "child_cannot_unshare_or_mount_again",
    "child_proc_hides_siblings",
    "child_has_its_files_and_links",
    "child_adopts_its_descriptors",
    "child_has_its_own_devpts",
];
/// The case files' path: neutral, as [`DATA`].
const CONTEXT: &str = "/ctx/context";
const FD_VAR: &str = "AFTER_FORK_FD";
/// Two app uids: AOSP's first application uid (Process.FIRST_APPLICATION_UID = 10000) + app ids 123 / 124, arbitrary.
const UID_A: u32 = 10123;
const UID_B: u32 = 10124;
const STAGE: &str = "/tmp/stage";
const APPS: &str = "/tmp/apps";
/// The packages' dirs in the new root: a neutral path, the test models no Android layout
const DATA: &str = "/pkg";
/// The bench plan's bind count: about an app profile's (root entries + runtime tree + data dirs), not measured from one.
const BENCH_BINDS: usize = 40;
/// errno values (asm-generic/errno-base.h, errno.h): EPERM 1, ENOSPC 28 (user namespace limit reached).
const EPERM: i32 = 1;
const ENOSPC: i32 = 28;

type Check = Result<(), String>;

fn mount(host: impl Into<PathBuf>, at: impl Into<PathBuf>, grant: Grant) -> Mount {
    Mount {
        host: host.into(),
        at: at.into(),
        grant,
    }
}

fn plan(uid: u32, pkg: &str, net: bool, extra: Vec<Mount>) -> Plan {
    let mut mounts = vec![
        mount("/proc", "/proc", Grant::Ro),
        mount("/dev", "/dev", Grant::Rw),
        mount(
            Path::new(APPS).join(pkg),
            Path::new(DATA).join(pkg),
            Grant::Rw,
        ),
    ];
    mounts.extend(extra);
    Plan {
        uid,
        stage: STAGE.into(),
        mounts,
        tmpfs: vec!["/tmp".into()],
        devpts: vec![],
        links: vec![("/self".into(), "/proc/self".into())],
        files: vec![(CONTEXT.into(), "u:r:a:s0".to_owned())],
        net,
        nice: true,
        birth_nice: None,
        seccomp: Some(
            atl_broker::seccomp_filter(atl_broker::Profile::App, net).expect("app seccomp program"),
        ),
        id_map: atl_specialize::IdMap::Single,
        isolate: false,
        new_session: false,
        nested_userns: false,
        keep_caps: 0,
        proc: false,
        landlock: atl_specialize::Landlock::Required,
        cwd: None,
    }
}

fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn names(dir: &str) -> Result<Vec<String>, String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| format!("read_dir {dir}: {e}"))?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    Ok(v)
}

fn errno_of(r: rustix::io::Result<()>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => e.raw_os_error(),
    }
}

/// Forks; the child specializes with `plan`, prints its µs, runs `check`, prints the case line and exits. Returns the child's pid.
fn fork_child(case: &str, plan: &Plan, check: impl FnOnce() -> Check) -> i32 {
    // SAFETY: the zygote-mode process is single-threaded (harness = false, no thread started), so the child may run any code.
    let pid = unsafe { libc::fork() };
    if pid != 0 {
        return pid;
    }
    let t = Instant::now();
    let r = specialize(plan);
    let us = t.elapsed().as_micros();
    let line = match r.map_err(|e| e.to_string()).and_then(|()| check()) {
        Ok(()) => format!("{case}: pass specialize_us={us}"),
        Err(e) => format!("{case}: FAIL {e}"),
    };
    say(&line);
    std::process::exit(if line.contains(": pass") { 0 } else { 1 })
}

fn wait(pid: i32) -> bool {
    let mut status = 0;
    // SAFETY: plain waitpid on our own child, status is a valid out pointer.
    let r = unsafe { libc::waitpid(pid, &raw mut status, 0) };
    r == pid && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
}

fn sees_only_its_package_dirs() -> Check {
    // by path, not by listing: Landlock grants no ReadDir on `/` or `/pkg` (as the zygote's sandbox), while lookup needs no right
    for p in ["/pkg/a", "/dev/null", "/proc/self", "/tmp"] {
        if !Path::new(p).exists() {
            return Err(format!("{p} missing"));
        }
    }
    // the sibling's dir, the zygote's view of every package, and host trees the plan does not bind
    for p in ["/pkg/b", APPS, "/usr", "/etc", "/home"] {
        if Path::new(p).exists() {
            return Err(format!("{p} visible"));
        }
    }
    std::fs::write(Path::new(DATA).join("a/f"), "x").map_err(|e| format!("write own dir: {e}"))?;
    if !names("/tmp")?.is_empty() {
        return Err("/tmp is not fresh".into());
    }
    match std::fs::write("/new", "x") {
        Ok(()) => Err("root is writable".into()),
        Err(_) => Ok(()),
    }
}

fn net_devs() -> Result<Vec<String>, String> {
    let text =
        std::fs::read_to_string("/proc/net/dev").map_err(|e| format!("/proc/net/dev: {e}"))?;
    Ok(text
        .lines()
        .skip(2)
        .filter_map(|l| l.split(':').next())
        .map(|n| n.trim().to_string())
        .collect())
}

fn loopback_only() -> Check {
    let devs = net_devs()?;
    if devs != ["lo"] {
        return Err(format!("interfaces {devs:?}, want [\"lo\"]"));
    }
    // an up loopback has its local route (the kernel's inetdev_event adds 127.0.0.1/8 at NETDEV_UP)
    let routes =
        std::fs::read_to_string("/proc/net/fib_trie").map_err(|e| format!("fib_trie: {e}"))?;
    if !routes.contains("127.0.0.1") {
        return Err("lo is down".into());
    }
    match std::net::UdpSocket::bind("127.0.0.1:0") {
        Ok(_) => Err("AF_INET socket created without INTERNET".into()),
        Err(e) if e.raw_os_error() == Some(EPERM) => Ok(()),
        Err(e) => Err(format!("AF_INET socket: {e}, want EPERM")),
    }
}

fn with_internet() -> Check {
    let devs = net_devs()?;
    if devs.len() < 2 {
        return Err(format!(
            "interfaces {devs:?}: the host's network expected with INTERNET"
        ));
    }
    std::net::UdpSocket::bind("127.0.0.1:0")
        .map(|_| ())
        .map_err(|e| format!("AF_INET socket with INTERNET: {e}"))
}

fn status_field(name: &str) -> Result<String, String> {
    let s = std::fs::read_to_string("/proc/self/status").map_err(|e| format!("status: {e}"))?;
    s.lines()
        .find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_string()))
        .ok_or_else(|| format!("no {name} in status"))
}

fn runs_as_app_uid() -> Check {
    let ids = (
        rustix::process::getuid().as_raw(),
        rustix::process::geteuid().as_raw(),
        rustix::process::getgid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    if ids != (UID_A, UID_A, UID_A, UID_A) {
        return Err(format!("uid/euid/gid/egid {ids:?}, want {UID_A}"));
    }
    for (field, want) in [
        ("CapInh:", "0000000000000000"),
        ("CapPrm:", "0000000000000000"),
        ("CapEff:", "0000000000000000"),
        ("CapBnd:", "0000000000000000"),
        ("CapAmb:", "0000000000000000"),
        ("NoNewPrivs:", "1"),
        // 2 = SECCOMP_MODE_FILTER
        ("Seccomp:", "2"),
    ] {
        let got = status_field(field)?;
        if got != want {
            return Err(format!("{field} {got}, want {want}"));
        }
    }
    Ok(())
}

fn cannot_unshare_or_mount_again() -> Check {
    use rustix::thread::UnshareFlags;
    // SAFETY: no FILES flag; the child is single-threaded.
    let user = errno_of(unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWUSER) });
    if user != ENOSPC {
        return Err(format!(
            "unshare(NEWUSER) errno {user}, want ENOSPC {ENOSPC}"
        ));
    }
    // SAFETY: as above.
    let ns = errno_of(unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWNS) });
    if ns != EPERM {
        return Err(format!("unshare(NEWNS) errno {ns}, want EPERM"));
    }
    let m = errno_of(rustix::mount::mount(
        "tmpfs",
        "/tmp",
        "tmpfs",
        rustix::mount::MountFlags::empty(),
        None,
    ));
    if m != EPERM {
        return Err(format!("mount tmpfs errno {m}, want EPERM"));
    }
    Ok(())
}

fn has_its_files_and_links() -> Check {
    let got = std::fs::read_to_string(CONTEXT).map_err(|e| format!("{CONTEXT}: {e}"))?;
    if got != "u:r:a:s0" {
        return Err(format!("{CONTEXT}: {got:?}"));
    }
    if std::fs::write(CONTEXT, "x").is_ok() {
        return Err(format!("{CONTEXT} is writable"));
    }
    match std::fs::read_link("/self") {
        Ok(to) if to == Path::new("/proc/self") => Ok(()),
        other => Err(format!("/self: {other:?}")),
    }
}

/// The request with one named descriptor (a pipe's write end) over a plan channel, adopted in a fork: the child writes to the number its variable names, and has the request's variable.
fn adopts_its_descriptors(case: &str) -> Result<bool, String> {
    let io = |e: std::io::Error| e.to_string();
    let (ours, zygote) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::SEQPACKET,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|e| e.to_string())?;
    let (mut r, w) = std::io::pipe().map_err(io)?;
    let request = Request {
        nice_name: "a".into(),
        plan: plan(UID_A, "a", true, vec![]),
        env: vec![("AFTER_FORK_VAR".into(), "v".into())],
        fds: vec![FdRole::Env(FD_VAR.into())],
        launch: None,
    };
    if atl_specialize::send(&ours, &request, &[]).is_ok() {
        return Err("a request without its descriptor was sent".into());
    }
    atl_specialize::send(&ours, &request, &[w.as_fd()]).map_err(io)?;
    drop(w);
    let (request, fds) = atl_specialize::recv(&zygote).map_err(io)?;
    let plan = request.plan.clone();
    // SAFETY: single-threaded zygote mode, as fork_child
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        let line = match atl_specialize::adopt(&request, fds)
            .and_then(|()| specialize(&plan))
            .map_err(|e| e.to_string())
            .and_then(|()| {
                let n = std::env::var(FD_VAR).map_err(|e| e.to_string())?;
                let var = std::env::var("AFTER_FORK_VAR").map_err(|e| e.to_string())?;
                let n: i32 = n.parse().map_err(|_| format!("fd {n}"))?;
                // SAFETY: the number this process was given for this pipe
                let mut f = unsafe { std::fs::File::from_raw_fd(n) };
                f.write_all(var.as_bytes()).map_err(|e| e.to_string())
            }) {
            Ok(()) => format!("{case}: pass"),
            Err(e) => format!("{case}: FAIL {e}"),
        };
        say(&line);
        std::process::exit(0);
    }
    drop(fds);
    let mut got = String::new();
    r.read_to_string(&mut got).map_err(io)?;
    if got != "v" {
        return Err(format!("the pipe got {got:?}, want \"v\""));
    }
    Ok(wait(pid))
}

/// The zygote's terminals are not listed, and the child can open a terminal of its own.
fn own_devpts() -> Check {
    let before = names("/dev/pts")?;
    if before != ["ptmx"] {
        return Err(format!("/dev/pts lists {before:?}, want only ptmx"));
    }
    // held: a closed master frees its terminal
    let _master = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ptmx")
        .map_err(|e| format!("/dev/ptmx: {e}"))?;
    let after = names("/dev/pts")?;
    if after != ["0", "ptmx"] {
        return Err(format!("after an open /dev/pts lists {after:?}"));
    }
    Ok(())
}

fn hides(sibling: i32) -> Check {
    let own = std::process::id().to_string();
    let pids: Vec<String> = names("/proc")?
        .into_iter()
        .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    if !pids.contains(&own) {
        return Err(format!("own pid {own} not in /proc {pids:?}"));
    }
    let s = sibling.to_string();
    if pids.contains(&s) || Path::new("/proc").join(&s).exists() {
        return Err(format!("sibling {s} visible in /proc {pids:?}"));
    }
    Ok(())
}

fn zygote(case: &str, arg: Option<&str>) -> Result<bool, String> {
    rustix::mount::mount(
        "proc",
        "/proc",
        "proc",
        rustix::mount::MountFlags::NOSUID
            | rustix::mount::MountFlags::NODEV
            | rustix::mount::MountFlags::NOEXEC,
        c"hidepid=invisible",
    )
    .map_err(|e| format!("zygote proc mount: {e}"))?;
    for d in [STAGE, &format!("{APPS}/a"), &format!("{APPS}/b")] {
        std::fs::create_dir_all(d).map_err(|e| format!("{d}: {e}"))?;
    }
    let ok = match case {
        "child_sees_only_its_package_dirs" => wait(fork_child(
            case,
            &plan(UID_A, "a", true, vec![]),
            sees_only_its_package_dirs,
        )),
        "child_without_internet_has_loopback_only" => {
            let without = wait(fork_child(
                case,
                &plan(UID_A, "a", false, vec![]),
                loopback_only,
            ));
            let with = wait(fork_child(
                "control_with_internet",
                &plan(UID_A, "a", true, vec![]),
                with_internet,
            ));
            without && with
        }
        "child_runs_as_app_uid" => wait(fork_child(
            case,
            &plan(UID_A, "a", true, vec![]),
            runs_as_app_uid,
        )),
        "child_cannot_unshare_or_mount_again" => wait(fork_child(
            case,
            &plan(UID_A, "a", true, vec![]),
            cannot_unshare_or_mount_again,
        )),
        "child_has_its_files_and_links" => wait(fork_child(
            case,
            &plan(UID_A, "a", true, vec![]),
            has_its_files_and_links,
        )),
        "child_adopts_its_descriptors" => adopts_its_descriptors(case)?,
        "child_has_its_own_devpts" => {
            // a terminal of the zygote's instance, held open: a child sharing that instance lists it
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/pts/ptmx")
                .map_err(|e| format!("zygote ptmx: {e}"))?;
            let mut p = plan(UID_A, "a", true, vec![]);
            p.devpts.push("/dev/pts".into());
            let ok = wait(fork_child(case, &p, own_devpts));
            drop(held);
            ok
        }
        "child_proc_hides_siblings" => {
            let (mut ready_r, mut ready_w) = std::io::pipe().map_err(|e| e.to_string())?;
            // the sibling holds its own copy of hold_w (fork), so it waits for a byte, not for EOF
            let (mut hold_r, mut hold_w) = std::io::pipe().map_err(|e| e.to_string())?;
            let b = fork_child("sibling", &plan(UID_B, "b", true, vec![]), move || {
                let _ = ready_w.write_all(b"r");
                drop(ready_w);
                let mut buf = [0u8; 1];
                let _ = hold_r.read_exact(&mut buf);
                Ok(())
            });
            let mut buf = [0u8; 1];
            ready_r
                .read_exact(&mut buf)
                .map_err(|e| format!("sibling never ready: {e}"))?;
            let a = wait(fork_child(
                case,
                &plan(UID_A, "a", true, vec![]),
                move || hides(b),
            ));
            let _ = hold_w.write_all(b"x");
            wait(b) && a
        }
        "bench" => {
            let n: usize = arg.and_then(|a| a.parse().ok()).unwrap_or(20);
            let extra = bench_binds()?;
            let mut ok = true;
            for _ in 0..n {
                ok &= wait(fork_child(
                    "bench",
                    &plan(UID_A, "a", false, extra.clone()),
                    || Ok(()),
                ));
            }
            ok
        }
        _ => return Err(format!("unknown case {case}")),
    };
    Ok(ok)
}

/// Ro binds filling the bench plan to [`BENCH_BINDS`]: `/etc`, then `/usr/share/*` dirs at their own paths.
fn bench_binds() -> Result<Vec<Mount>, String> {
    let mut v = vec![mount("/etc", "/etc", Grant::Ro)];
    for n in names("/usr/share")? {
        let p = Path::new("/usr/share").join(n);
        // fixed plan size: 3 base mounts + these
        if v.len() + 3 >= BENCH_BINDS {
            break;
        }
        if p.is_dir() {
            v.push(mount(&p, &p, Grant::Ro));
        }
    }
    Ok(v)
}

/// The `--dev` nodes of the zygote-like parent (each a bind of the host's node, in a tmpfs /dev of its own), and its links.
const DEV_NODES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];
const DEV_LINKS: [(&str, &str); 5] = [
    ("fd", "/proc/self/fd"),
    ("stdin", "/proc/self/fd/0"),
    ("stdout", "/proc/self/fd/1"),
    ("stderr", "/proc/self/fd/2"),
    ("ptmx", "pts/ptmx"),
];

/// The zygote-like parent's plan: uid 0 in its own user namespace with every capability (the zygote profile), its own pid namespace and procfs (the zygote mounts `hidepid` over it), the host's network, host root read-only, tmpfs /tmp, nested user namespaces allowed.
fn parent_plan() -> Result<Plan, String> {
    let stage = std::env::temp_dir().join(format!("after-fork-{}", std::process::id()));
    std::fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    let mut mounts = Vec::new();
    let mut links = Vec::new();
    for entry in std::fs::read_dir("/").map_err(|e| format!("/: {e}"))? {
        let p = entry.map_err(|e| format!("/: {e}"))?.path();
        if matches!(p.to_str(), Some("/proc" | "/dev" | "/tmp")) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        if meta.file_type().is_symlink() {
            let to = std::fs::read_link(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            links.push((p, to));
        } else {
            mounts.push(mount(&p, &p, Grant::Ro));
        }
    }
    for node in DEV_NODES {
        let p = Path::new("/dev").join(node);
        mounts.push(mount(&p, &p, Grant::Rw));
    }
    for (name, to) in DEV_LINKS {
        links.push((Path::new("/dev").join(name), PathBuf::from(to)));
    }
    Ok(Plan {
        uid: 0,
        id_map: IdMap::Single,
        stage,
        mounts,
        tmpfs: vec!["/tmp".into(), "/dev".into()],
        devpts: vec!["/dev/pts".into()],
        links,
        files: vec![],
        net: true,
        isolate: false,
        new_session: false,
        nested_userns: true,
        keep_caps: u64::MAX,
        proc: true,
        nice: false,
        birth_nice: None,
        landlock: atl_specialize::Landlock::Off,
        seccomp: None,
        cwd: None,
    })
}

/// The zygote-like parent under atl-sandbox: the plan on a memfd (`--plan`), then this binary in zygote mode.
fn run_zygote(case: &str, arg: Option<&str>) -> Result<(bool, String), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let plan = parent_plan()?;
    let memfd = rustix::fs::memfd_create("plan", rustix::fs::MemfdFlags::empty())
        .map_err(|e| format!("memfd: {e}"))?;
    rustix::io::write(
        &memfd,
        &serde_json::to_vec(&plan).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("plan: {e}"))?;
    // the launcher reads the plan from this fd: our copy is inherited, not close-on-exec
    rustix::io::fcntl_setfd(&memfd, rustix::io::FdFlags::empty())
        .map_err(|e| format!("plan fd: {e}"))?;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_atl-sandbox"));
    cmd.arg("--plan")
        .arg(memfd.as_raw_fd().to_string())
        .arg("--")
        .arg(exe)
        .arg("--zygote")
        .arg(case);
    if let Some(x) = arg {
        cmd.arg(x);
    }
    let out = cmd
        .env_clear()
        .output()
        .map_err(|e| format!("atl-sandbox: {e}"))?;
    let _ = std::fs::remove_dir(&plan.stage);
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn gate() -> Result<bool, String> {
    let mut all = true;
    for case in CASES {
        let (ok, text) = run_zygote(case, None)?;
        let pass = ok
            && text
                .lines()
                .any(|l| l.starts_with(&format!("{case}: pass")));
        all &= pass;
        for l in text.lines() {
            say(l);
        }
        if !pass {
            say(&format!("{case}: FAIL (zygote exit ok={ok})"));
        }
    }
    Ok(all)
}

fn bench(n: &str) -> Result<bool, String> {
    let (ok, text) = run_zygote("bench", Some(n))?;
    let mut us: Vec<u64> = text
        .lines()
        .filter_map(|l| l.split("specialize_us=").nth(1))
        .filter_map(|v| v.trim().parse().ok())
        .collect();
    us.sort_unstable();
    if !ok || us.is_empty() {
        say(&text);
        return Ok(false);
    }
    let at = |q: usize| us[(us.len() - 1) * q / 100];
    say(&format!(
        "bench: n={} binds={BENCH_BINDS} specialize_us median={} p90={} max={} min={}",
        us.len(),
        at(50),
        at(90),
        at(100),
        at(0)
    ));
    Ok(true)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("--zygote") => match args.get(1) {
            Some(case) => zygote(case, args.get(2).map(String::as_str)),
            None => Err("--zygote needs a case".into()),
        },
        Some("--bench") => bench(args.get(1).map_or("20", String::as_str)),
        _ => gate(),
    };
    match r {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            say(&format!("after_fork: FAILED: {e}"));
            ExitCode::FAILURE
        }
    }
}
