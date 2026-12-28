// SPDX-License-Identifier: AGPL-3.0-or-later
//! The exec shape (`atl-sandbox`, atl_specialize::exec) as the broker will run it: each case launches `/bin/sh -c SCRIPT` under a plan over the host's `/usr`, reads what the shell prints,
//! and checks the process shape from outside through the info fd and /proc (H = the spawned child, C = init = pid 1, P = the program = pid 2).
#![expect(
    clippy::disallowed_types,
    reason = "a test: it runs the launcher binary under test"
)]
#![expect(
    clippy::unwrap_used,
    reason = "a test: the helpers' failures are the case's"
)]

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use atl_specialize::exec::read_info;
use atl_specialize::{Grant, IdMap, Mount, Plan};

/// Top-level names a merged-/usr host links into `/usr` (or, unmerged, holds as dirs): the shell and its libraries need them.
const ROOT_LIBS: [&str; 6] = ["bin", "sbin", "lib", "lib32", "lib64", "libx32"];
/// The init's comm: the launcher binary's name.
const LAUNCHER: &str = "atl-sandbox";
/// SIGKILL's number (signal(7), every Linux architecture).
const SIGKILL: i32 = 9;
/// How long a case waits for the launcher to reach a state it polls for: far above a launch (S1 measured the former launch at 300-430 ms), only a hang reaches it.
const POLL_LIMIT: Duration = Duration::from_secs(10);

/// A stage dir of its own per case: launches run in parallel.
fn stage(case: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("atl-sandbox-{}-{case}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// `/usr` read-only and the host's top-level library links, a fresh /tmp and /proc; no Landlock, no seccomp (the cases that test those turn them on).
fn plan(case: &str) -> Plan {
    let mut mounts = vec![Mount {
        host: "/usr".into(),
        at: "/usr".into(),
        grant: Grant::Ro,
    }];
    let mut links = Vec::new();
    for name in ROOT_LIBS {
        let p = Path::new("/").join(name);
        match std::fs::read_link(&p) {
            Ok(to) => links.push((p, to)),
            Err(_) if p.is_dir() => mounts.push(Mount {
                host: p.clone(),
                at: p,
                grant: Grant::Ro,
            }),
            Err(_) => {}
        }
    }
    Plan {
        uid: 0,
        id_map: IdMap::Single,
        stage: stage(case),
        mounts,
        tmpfs: vec!["/tmp".into()],
        devpts: vec![],
        links,
        files: vec![],
        net: true,
        isolate: false,
        new_session: false,
        nested_userns: false,
        keep_caps: 0,
        proc: true,
        nice: false,
        birth_nice: None,
        landlock: atl_specialize::Landlock::Off,
        seccomp: None,
        cwd: None,
    }
}

/// A descriptor the launcher inherits: close-on-exec cleared on our copy (the launcher sets it again on its own).
fn inheritable(fd: &impl AsFd) {
    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty()).unwrap();
}

struct Launch {
    child: Child,
    info: OwnedFd,
}

impl Launch {
    /// The init's host pid, from the info fd.
    fn init_pid(&mut self) -> i32 {
        self.init().0
    }

    /// The init's host pid and the pidfd its record carries.
    fn init(&mut self) -> (i32, OwnedFd) {
        let (line, fds) = match read_info(&self.info) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                // every holder of the info fd ended: the launcher's line says why
                let mut err = String::new();
                let _ =
                    std::io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut err);
                panic!("the launcher ended before its info line: {err}");
            }
            r => r.unwrap(),
        };
        let v: serde_json::Value =
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("info {line:?}: {e}"));
        let [pidfd] = <[OwnedFd; 1]>::try_from(fds)
            .unwrap_or_else(|fds| panic!("info {line:?}: {} descriptors, want 1", fds.len()));
        (
            i32::try_from(v["child-pid"].as_i64().unwrap()).unwrap(),
            pidfd,
        )
    }

    /// Lets the script's `read` go on, then its stdout and exit code.
    fn finish(mut self) -> (String, Option<i32>, String) {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let out = self.child.wait_with_output().unwrap();
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// Launches `/bin/sh -c script` under `plan`; `fds`: further descriptor flags (`--block`, `--join-*`) and their fds.
fn launch(plan: &Plan, script: &str, fds: &[(&str, std::os::fd::BorrowedFd<'_>)]) -> Launch {
    // an earlier run of the same plan removed it; a joined launch's stage is a path of the joined view
    if !fds.iter().any(|(f, _)| f.starts_with("--join")) {
        std::fs::create_dir_all(&plan.stage).unwrap();
    }
    let memfd = rustix::fs::memfd_create("plan", rustix::fs::MemfdFlags::empty()).unwrap();
    rustix::io::write(&memfd, &serde_json::to_vec(plan).unwrap()).unwrap();
    let (info_r, info_w) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::SEQPACKET,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    inheritable(&info_w);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_atl-sandbox"));
    cmd.arg("--plan")
        .arg(memfd.as_raw_fd().to_string())
        .arg("--info")
        .arg(info_w.as_raw_fd().to_string());
    for (flag, fd) in fds {
        inheritable(fd);
        cmd.arg(flag).arg(fd.as_raw_fd().to_string());
    }
    let child = cmd
        .args(["--", "/bin/sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // ours closed: EOF on the info socket then means the launcher's copies are gone too
    drop(info_w);
    Launch {
        child,
        info: info_r,
    }
}

fn run(plan: &Plan, script: &str) -> (String, Option<i32>, String) {
    let l = launch(plan, script, &[]);
    let r = l.finish();
    let _ = std::fs::remove_dir(&plan.stage);
    r
}

fn status_field(pid: i32, name: &str) -> String {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_owned()))
        .unwrap_or_else(|| panic!("no {name} for {pid}"))
}

fn children(pid: i32) -> Vec<i32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect()
}

fn ns(pid: &str, kind: &str) -> PathBuf {
    std::fs::read_link(format!("/proc/{pid}/ns/{kind}")).unwrap()
}

#[test]
fn program_sees_only_its_binds() {
    let p = plan("binds");
    let (out, code, err) = run(
        &p,
        "for x in /usr/bin/sh /tmp /proc/self; do test -e $x || echo missing $x; done; \
         for x in /etc /home /root /var /dev; do test -e $x && echo visible $x; done; \
         touch /tmp/w || echo tmp-ro; touch /w 2>/tmp/e && echo root-rw; echo done",
    );
    assert_eq!((out.as_str(), code), ("done\n", Some(0)), "{err}");
}

#[test]
fn program_is_pid_2_under_its_init() {
    let p = plan("pid");
    let mut l = launch(&p, "echo $$; cat /proc/1/comm; read x", &[]);
    let h = i32::try_from(l.child.id()).unwrap();
    let c = l.init_pid();
    // C: H's child, pid 1 in its own namespace
    assert_eq!(status_field(c, "PPid:"), h.to_string());
    assert_eq!(status_field(c, "NSpid:"), format!("{c}\t1"));
    assert_ne!(ns(&c.to_string(), "pid"), ns("self", "pid"));
    // P: C's one child, pid 2 (the shell waits in `read`, so it is alive)
    let deadline = Instant::now() + POLL_LIMIT;
    let kids = loop {
        let k = children(c);
        if !k.is_empty() || Instant::now() > deadline {
            break k;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let [prog] = kids[..] else {
        panic!("init children {kids:?}, want one")
    };
    assert_eq!(status_field(prog, "NSpid:"), format!("{prog}\t2"));
    let (out, code, err) = l.finish();
    let _ = std::fs::remove_dir(&p.stage);
    assert_eq!(
        (out.as_str(), code),
        (format!("2\n{LAUNCHER}\n").as_str(), Some(0)),
        "{err}"
    );
}

#[test]
fn broker_finds_the_program_under_the_init() {
    let p = plan("program-pid");
    let mut l = launch(&p, "read x", &[]);
    let c = l.init_pid();
    let deadline = Instant::now() + POLL_LIMIT;
    let kids = loop {
        let k = children(c);
        if !k.is_empty() || Instant::now() > deadline {
            break k;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let found = atl_broker::program_host_pid(c);
    let (_, code, err) = l.finish();
    let _ = std::fs::remove_dir(&p.stage);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(vec![found.unwrap()], kids);
}

/// A file bound over a /proc entry (atld's guest cpuinfo) covers the fresh procfs's file, as a fresh `--proc` before its binds did.
#[test]
fn proc_file_bind_covers_the_fresh_proc() {
    let mut p = plan("proc-file");
    let file = p.stage.with_extension("cpuinfo");
    std::fs::write(&file, "guest cpuinfo\n").unwrap();
    p.mounts.push(Mount {
        host: file.clone(),
        at: "/proc/cpuinfo".into(),
        grant: Grant::Ro,
    });
    let (out, code, err) = run(&p, "cat /proc/cpuinfo | head -1");
    let _ = std::fs::remove_file(&file);
    assert_eq!((out.as_str(), code), ("guest cpuinfo\n", Some(0)), "{err}");
}

/// The stage dir a joined launch mounts its root on: a dir of the joined view (the outer sandbox's tmpfs), holding no bind source.
const JOIN_STAGE: &str = "/join-stage";

/// The zygote route's app a web process starts in (arm64-app-trap): its pid namespace owned by the zygote's user namespace, its mount namespace by the app's own (a child of that), a file bound
/// over /proc/cpuinfo in its view (atld's guest cpuinfo). Built here as an outer sandbox allowing nested user namespaces (the zygote) whose program unshares user + mount, not pid, and binds the file.
/// A `--join-pid` / `--join-mnt` launch must start inside: its init's pid one of the app's pid namespace (the info line), its view the app's without the overmount (a fresh procfs under one is
/// refused: mount_too_revealing), confined as a web process: no user namespace below its own, loopback only.
#[test]
fn join_starts_inside_a_child_userns_view() {
    let mut zygote = plan("join-zygote");
    zygote.nested_userns = true;
    // the zygote's own (atl-broker zygote_plan): every capability, which the app's root map needs (CAP_SETFCAP over the parent, user_namespaces(7))
    zygote.keep_caps = u64::MAX;
    zygote.tmpfs.push(JOIN_STAGE.into());
    let mut app = launch(
        &zygote,
        "echo guest > /tmp/cpuinfo && exec unshare --user --map-root-user --mount sh -c \
         'mount --bind /tmp/cpuinfo /proc/cpuinfo && echo ready && read x'",
        &[],
    );
    let init = app.init_pid();
    let mut ready = String::new();
    BufReader::new(app.child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    if ready != "ready\n" {
        let (_, code, err) = app.finish();
        panic!("the app did not start ({code:?}): {err}");
    }
    let [app_pid] = children(init)[..] else {
        panic!("zygote init children {:?}, want one", children(init))
    };
    // the shape under test: pid namespace owner != mount namespace owner
    let pidns = std::fs::File::open(format!("/proc/{app_pid}/ns/pid")).unwrap();
    let mntns = std::fs::File::open(format!("/proc/{app_pid}/ns/mnt")).unwrap();
    let mut web = plan("join-web");
    let _ = std::fs::remove_dir(&web.stage);
    web.stage = JOIN_STAGE.into();
    web.net = false;
    web.isolate = true;
    web.new_session = true;
    let mut l = launch(
        &web,
        "head -c 6 /proc/cpuinfo; echo; echo pid=$$; \
         unshare --user true 2>/dev/null && echo userns-made || echo userns-refused; \
         tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' '; read x",
        &[("--join-pid", pidns.as_fd()), ("--join-mnt", mntns.as_fd())],
    );
    let j = i32::try_from(l.child.id()).unwrap();
    let reported = l.init_pid();
    // J -> H -> C: C's pids from here down are host, the app's namespace (the reported one), its own (1)
    let deadline = Instant::now() + POLL_LIMIT;
    let c = loop {
        if let [h] = children(j)[..]
            && let [c] = children(h)[..]
        {
            break c;
        }
        assert!(Instant::now() < deadline, "no J -> H -> C chain under {j}");
        std::thread::sleep(Duration::from_millis(5));
    };
    let nspid = status_field(c, "NSpid:");
    let (out, code, err) = l.finish();
    let _ = app.finish();
    let _ = std::fs::remove_dir(&zygote.stage);
    assert_eq!(nspid, format!("{c}\t{reported}\t1"), "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        (&lines[1..], code),
        (&["pid=2", "userns-refused", "lo"][..], Some(0)),
        "{out}{err}"
    );
    assert_ne!(
        lines[0], "guest",
        "the app's cpuinfo overmount reached the program"
    );
}

/// The launcher, the init's parent, sends the init's pidfd with its pid: it names the init even when the whole sandbox ended (init reaped) before the reader got to the record, the order a loaded
/// broker hit (land-q329 sandbox gate: its own pidfd_open of the reported pid came after the reap, ESRCH).
#[test]
fn info_pidfd_names_an_init_reaped_before_the_record_is_read() {
    let p = plan("pidfd");
    let mut l = launch(&p, "exit 0", &[]);
    let status = l.child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    let (pid, pidfd) = l.init();
    // control: the order reproduced; a pidfd_open by the reader now finds no such process (pid not reused within the case: pid_max far above the launches between)
    assert_eq!(
        rustix::process::pidfd_open(
            rustix::process::Pid::from_raw(pid).unwrap(),
            rustix::process::PidfdFlags::empty()
        )
        .err(),
        Some(rustix::io::Errno::SRCH),
        "the reported pid still names a process: the init was not reaped"
    );
    // readable = the process it names has exited (pidfd_open(2))
    let mut poll = [rustix::event::PollFd::new(
        &pidfd,
        rustix::event::PollFlags::IN,
    )];
    let zero = rustix::event::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(rustix::event::poll(&mut poll, Some(&zero)).unwrap(), 1);
    let _ = std::fs::remove_dir(&p.stage);
}

#[test]
fn killed_program_exits_128_plus_signal() {
    let p = plan("kill");
    assert_eq!(
        run(&p, "exit 3").1,
        Some(3),
        "control: a plain exit code passes through"
    );
    let (_, code, err) = run(&p, "kill -KILL $$");
    assert_eq!(code, Some(128 + SIGKILL), "{err}");
}

impl Launch {
    /// The next info line, or a panic after [`POLL_LIMIT`]: a launcher that never writes it hangs the case otherwise.
    fn info_line(&mut self) -> String {
        let mut poll = [rustix::event::PollFd::new(
            &self.info,
            rustix::event::PollFlags::IN,
        )];
        let limit = rustix::event::Timespec::try_from(POLL_LIMIT).unwrap();
        let n = rustix::event::poll(&mut poll, Some(&limit)).unwrap();
        assert!(n > 0, "no info line within {POLL_LIMIT:?}");
        read_info(&self.info).unwrap().0
    }
}

/// External maps: H says it unshared on the info fd before it blocks (the maps' writer waits for that line), then the init's pid as usual.
fn external(
    mut p: Plan,
    uid: u32,
    script: &str,
    write_maps: impl FnOnce(&str),
) -> (String, Option<i32>, String) {
    p.id_map = IdMap::External;
    p.uid = uid;
    let (block_r, mut block_w) = std::io::pipe().unwrap();
    let block_r = OwnedFd::from(block_r);
    let mut l = launch(&p, script, &[("--block", block_r.as_fd())]);
    drop(block_r);
    let h = l.child.id().to_string();
    let first = l.info_line();
    assert_eq!(
        first,
        "{\"unshared\": true}
"
    );
    assert_ne!(
        ns(&h, "user"),
        ns("self", "user"),
        "signalled before unshare"
    );
    // unshared and unmapped: no init yet
    assert_eq!(children(h.parse().unwrap()), Vec::<i32>::new());
    write_maps(&h);
    block_w.write_all(b"x").unwrap();
    assert!(l.info_line().contains("child-pid"));
    let r = l.finish();
    let _ = std::fs::remove_dir(&p.stage);
    r
}

#[test]
fn external_maps_signal_then_wait_for_the_block_fd() {
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    let (out, code, err) = external(plan("external"), 0, "id -u; id -g", |h| {
        std::fs::write(format!("/proc/{h}/setgroups"), "deny").unwrap();
        std::fs::write(format!("/proc/{h}/uid_map"), format!("0 {uid} 1")).unwrap();
        std::fs::write(format!("/proc/{h}/gid_map"), format!("0 {gid} 1")).unwrap();
    });
    assert_eq!(
        (out.as_str(), code),
        (
            "0
0
",
            Some(0)
        ),
        "{err}"
    );
}

/// adbd's shape: H is root in its namespace, the program switches to `uid` and keeps `keep_caps` (AOSP adbd keeps CAP_SETUID/SETGID among others, then drops).
/// Two mapped ids need setuid newuidmap/newgidmap writing from a namespace that maps host root; xtask's tree namespace does not (D2-7 moves `test` out of it): run with `--ignored` outside.
#[test]
#[ignore = "needs newuidmap with host root mapped; xtask's tree namespace lacks it until D2-7"]
fn external_maps_switch_uid_keeping_caps() {
    const CAP_NET_RAW: u32 = 13;
    const APP_UID: u32 = 1000;
    let me = rustix::process::getuid().as_raw();
    let gme = rustix::process::getgid().as_raw();
    let sub = |file: &str| -> u32 {
        let name = std::env::var("USER").unwrap();
        let text = std::fs::read_to_string(file).unwrap();
        let line = text
            .lines()
            .find(|l| l.starts_with(&format!("{name}:")))
            .unwrap();
        line.split(':').nth(1).unwrap().parse().unwrap()
    };
    let (su, sg) = (sub("/etc/subuid"), sub("/etc/subgid"));
    let script = "id -u; grep CapEff /proc/self/status";
    let write_maps = |h: &str| {
        for (tool, own, base) in [("newuidmap", me, su), ("newgidmap", gme, sg)] {
            let st = Command::new(tool)
                .args([
                    h,
                    "0",
                    &own.to_string(),
                    "1",
                    &APP_UID.to_string(),
                    &base.to_string(),
                    "1",
                ])
                .status()
                .unwrap();
            assert!(st.success(), "{tool} failed");
        }
    };
    let mut p = plan("keepcaps");
    p.keep_caps = 1 << CAP_NET_RAW;
    let (out, code, err) = external(p, APP_UID, script, write_maps);
    assert_eq!(
        (out.as_str(), code),
        (
            "1000
CapEff:	0000000000002000
",
            Some(0)
        ),
        "{err}"
    );
}

#[test]
fn binderd_shape_has_no_proc_or_dev() {
    let mut p = plan("binderd");
    p.proc = false;
    p.isolate = true;
    p.net = false;
    p.new_session = true;
    p.uid = 65534;
    let mut l = launch(
        &p,
        "test -e /proc/self && echo proc; test -e /dev/null && echo dev; id -u; read x; echo done",
        &[],
    );
    let c = l.init_pid().to_string();
    for kind in ["ipc", "uts", "cgroup", "net", "mnt", "user"] {
        assert_ne!(ns(&c, kind), ns("self", kind), "{kind} namespace shared");
    }
    let (out, code, err) = l.finish();
    let _ = std::fs::remove_dir(&p.stage);
    assert_eq!((out.as_str(), code), ("65534\ndone\n", Some(0)), "{err}");
}

#[test]
fn unbound_path_refused_by_landlock() {
    let script = "if ls / >/tmp/o 2>&1; then echo listed; else echo refused; fi; test -x /usr/bin/sh && echo exec";
    let control = plan("landlock-off");
    assert_eq!(
        run(&control, script).0,
        "listed\nexec\n",
        "control: without Landlock `/` lists"
    );
    let mut p = plan("landlock");
    p.landlock = atl_specialize::Landlock::Required;
    let (out, code, err) = run(&p, script);
    assert_eq!((out.as_str(), code), ("refused\nexec\n", Some(0)), "{err}");
    assert!(err.contains("atl-sandbox: landlock abi="), "{err}");
}

#[test]
fn seccomp_applies_to_the_program_not_the_init() {
    let mut p = plan("seccomp");
    p.seccomp = Some(atl_broker::seccomp_filter(atl_broker::Profile::App, true).unwrap());
    let (out, code, err) = run(&p, "grep Seccomp: /proc/1/status /proc/self/status");
    // 0 = SECCOMP_MODE_DISABLED, 2 = SECCOMP_MODE_FILTER (proc(5))
    assert_eq!(
        (out.as_str(), code),
        (
            "/proc/1/status:Seccomp:\t0\n/proc/self/status:Seccomp:\t2\n",
            Some(0)
        ),
        "{err}"
    );
}
