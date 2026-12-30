// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test zygote` (prefork plan P1): AOSP's ZygoteInit under atl-app-launcher `--zygote` on the converter's ART forks app children through ATL's Zygote natives (atl-android-runtime zygote.rs);
//! each child specializes with atl-specialize from the plan this gate sends on the plan channel, runs AOSP's child path (ZygoteConnection.handleChildProc -> ZygoteInit.zygoteInit) and reaches the fixture's main.
//! The zygote runs as atld starts it (plan S3 zygote profile), under atl-sandbox ([`zygote_plan`]): its own user namespace with the caller's uid mapped to SYSTEM_UID (so the caller is a system_server peer) and every capability, its own pid namespace, the host root read-only, its work dir writable;
//! its sockets come as init passes them (`ANDROID_SOCKET_zygote`, `_usap_pool_primary`, `_atl_zygote_plan`), the requests in ZygoteProcess's wire form.
//!
//! Checks, two children of two app uids:
//! 0. each runs the launcher's onZygoteInit hook (fw/base patch 0003 `InvokedRuntime::onZygoteInit`, reached through ZygoteInit.zygoteInit -> nativeZygoteInit): its line with the child's pid;
//! 1. each reaches main: its line, with `ZygoteInit.main` as the bottom frame (the zygote's stack, AOSP's), its pid = the pid the zygote replied, its uid = the request's, one ppid for both;
//! 2. the native bridge stays loaded for the host ISA under `-Xforce-nb-testing` (patches/aosp/art 0008: without it postForkChild unloads it);
//! 3. measured: request -> main per child (the plan written -> the child's System.nanoTime, one clock).
//! 4. stage `broker_spawn_app_uses_the_zygote` (zygote/app.rs): the broker forks an installed package's process from its own zygote, to bindApplication.
//! 5. stage `startup-order` (zygote/app.rs): the same in UI mode; the starting window is painted before bindApplication; before its first fork the zygote has the window module mapped (`zygote_preload`, app-start-early D1; `--break no-preload`). Break (`--break window`): no `ro.atl.ui`; the stage must fail.
//!
//! Break (`--break thread`): the launcher starts a thread before the VM; ART's PreZygoteFork must refuse the fork, and no child may reach main.
//! Break (`--break hook`): the launcher attaches AndroidRuntime without the hook (`--break-zygote-init-hook`); check 0 must fail for both children.
//! Break (`--break stdio`): the requests carry no descriptors; no child's line is in its own log, so every child must fail.
//! Logs: `<out>/zygote/zygote.{out,err}` (`zygote-break.*`, `zygote-break-hook.*` for the breaks), each child's own `zygote-<tag>.log` (its stdout and stderr, the plan's descriptors).

mod app;

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use atl_specialize::{FdRole, Grant, Mount, Plan, Request};

use crate::host_art::HostArt;
use crate::verdict;

const CMD: &str = "zygote";
const FIXTURE: &str = "xtask-harness/testdata/zygote/java";
const CLASS: &str = "ZygoteHello";
/// Process.java FIRST_APPLICATION_UID: the children are apps 1 and 2.
const FIRST_APPLICATION_UID: u32 = 10000;
/// Process.java SYSTEM_UID: the only peer ZygoteConnection serves.
const SYSTEM_UID: u32 = 1000;
/// The child's bottom frame: ZygoteInit.main runs the child's caller (ZygoteInit.java main).
const BOTTOM: &str = "com.android.internal.os.ZygoteInit.main";
/// How long the zygote may take from start to the first reply: VM boot + ZygoteInit's preload (interpreted with --no-image); well above the measured run, so a hang ends the gate, not a slow host.
const BOOT_LIMIT: Duration = Duration::from_secs(300);
/// The launcher's onZygoteInit hook line (atl-app-launcher lib.rs `ZYGOTE_INIT_LINE`), followed by ` pid=<pid>`.
const HOOK_LINE: &str = "atl-app-launcher: onZygoteInit";
/// How long a forked child may take to print its line after the reply.
const MAIN_LIMIT: Duration = Duration::from_secs(60);

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`).
    #[arg(long)]
    host: String,
    /// Java pipeline build directory (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Native build directory (default: this checkout's build dir).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Deliberate break that must turn the gate red: `thread`, `hook`, `stdio`, `window`, `no-preload`.
    #[arg(long, value_parser = ["thread", "hook", "stdio", "window", "no-preload"])]
    r#break: Option<String>,
    /// Boot the zygote without the boot image (A/B baseline; default boots from it, as AOSP's zygote).
    #[arg(long)]
    no_image: bool,
    /// Print the zygote's command and its output.
    #[arg(long)]
    verbose: bool,
}

/// One child's line (ZygoteHello.java).
struct Hello {
    nanos: u64,
    bottom: String,
    pid: String,
    ppid: String,
    uid: String,
    bridge: bool,
}

fn parse(line: &str) -> Option<(String, Hello)> {
    // RuntimeInit.redirectLogStreams sends System.out to liblog: the line may carry a log record's prefix
    let rest = line.split_once("zygote-hello: ")?.1;
    let field = |k: &str| {
        rest.split(' ')
            .find_map(|w| w.strip_prefix(&format!("{k}=")))
            .map(str::to_owned)
    };
    Some((
        field("tag")?,
        Hello {
            nanos: field("nanos")?.parse().ok()?,
            bottom: field("bottom")?,
            pid: field("pid")?,
            ppid: field("ppid")?,
            uid: field("uid")?,
            bridge: field("bridge")? == "true",
        },
    ))
}

/// `dex` stored as `classes.dex` in the jar `jar`, the form of a boot class path entry.
pub(crate) fn dex_jar(dex: &Path, jar: &Path) -> Result<PathBuf> {
    let mut z = zip::ZipWriter::new(std::fs::File::create(jar)?);
    z.start_file(
        "classes.dex",
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )?;
    z.write_all(&std::fs::read(dex)?)?;
    z.finish()?;
    Ok(jar.to_path_buf())
}

/// CLOCK_MONOTONIC in ns: Java's System.nanoTime clock.
fn monotonic_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    u64::try_from(t.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(t.tv_nsec).unwrap_or(0)
}

/// A descriptor the zygote inherits: close-on-exec cleared.
fn inherit(fd: &(impl AsFd + AsRawFd)) -> Result<i32> {
    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
    Ok(fd.as_raw_fd())
}

/// The child's sandbox: the host's system dirs and the build dirs read-only (ART, the boot class path, the fixture), the work dir writable, /dev and the zygote's /proc, no network, the app seccomp program.
fn plan(uid: u32, work: &Path, build: &[PathBuf]) -> Result<Plan> {
    let mut mounts = vec![
        Mount {
            host: "/proc".into(),
            at: "/proc".into(),
            grant: Grant::Ro,
        },
        Mount {
            host: "/dev".into(),
            at: "/dev".into(),
            grant: Grant::Rw,
        },
        Mount {
            host: work.into(),
            at: work.into(),
            grant: Grant::Rw,
        },
    ];
    // merged-/usr hosts make /lib, /lib64, /bin symlinks: only real dirs are bound
    for d in ["/usr", "/etc", "/lib", "/lib64", "/bin"] {
        if std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()) {
            mounts.push(Mount {
                host: d.into(),
                at: d.into(),
                grant: Grant::Ro,
            });
        }
    }
    for b in build {
        if !mounts.iter().any(|m| m.host == *b) {
            mounts.push(Mount {
                host: b.into(),
                at: b.into(),
                grant: Grant::Ro,
            });
        }
    }
    Ok(Plan {
        uid,
        stage: work.join("stage"),
        mounts,
        // /dev/socket: each child's own, as its liblog sink binds logdw there (the zygote's /dev is one bind all children share)
        tmpfs: vec!["/tmp".into(), "/dev/socket".into()],
        devpts: vec![],
        links: vec![],
        files: vec![],
        net: false,
        nice: true,
        birth_nice: None,
        seccomp: Some(
            atl_broker::seccomp_filter(atl_broker::Profile::App, false)
                .context("app seccomp program")?,
        ),
        id_map: atl_specialize::IdMap::Single,
        isolate: false,
        new_session: false,
        nested_userns: false,
        keep_caps: 0,
        proc: false,
        landlock: atl_specialize::Landlock::Required,
        cwd: None,
    })
}

/// ZygoteProcess.zygoteSendArgsAndGetResult's wire form: the count, then one argument per line.
fn command(args: &[String]) -> String {
    let mut s = format!("{}\n", args.len());
    for a in args {
        s.push_str(a);
        s.push('\n');
    }
    s
}

/// One fork request: the plan on the plan channel, then the arguments on a new session; the replied pid (ZygoteConnection.handleParentProc: int pid, boolean usingWrapper).
/// The request's fixed parts: the zygote's sockets, the ISA, the work dir (app data dir and stage), the build dirs every plan binds read-only.
struct Target<'a> {
    socket: &'a Path,
    plans: &'a OwnedFd,
    isa: &'a str,
    work: &'a Path,
    build: &'a [PathBuf],
    /// false under `--break stdio`
    stdio: bool,
}

/// The log of the child `tag`: its stdout and stderr, sent with its plan.
fn child_log(work: &Path, tag: &str) -> PathBuf {
    work.join(format!("zygote-{tag}.log"))
}

fn request(t: &Target<'_>, uid: u32, tag: &str, limit: Duration) -> Result<i32> {
    let (zygote, plans, isa, data) = (t.socket, t.plans, t.isa, t.work);
    let nice = format!("zygote.hello.{tag}");
    // the child's own log, as atld gives each app process one
    let log = std::fs::File::create(child_log(data, tag))?;
    let own = [log.as_fd(), log.as_fd()];
    atl_specialize::send(
        plans,
        &Request {
            nice_name: nice.clone(),
            plan: plan(uid, data, t.build)?,
            env: vec![],
            fds: if t.stdio {
                vec![FdRole::Stdout, FdRole::Stderr]
            } else {
                vec![]
            },
            launch: None,
        },
        if t.stdio { &own } else { &[] },
    )
    .context("plan channel")?;
    let mut s = UnixStream::connect(zygote).context("connecting to the zygote socket")?;
    s.set_read_timeout(Some(limit))?;
    let args = [
        "--runtime-args".to_owned(),
        format!("--setuid={uid}"),
        format!("--setgid={uid}"),
        "--runtime-flags=0".to_owned(),
        "--target-sdk-version=34".to_owned(),
        format!("--nice-name={nice}"),
        format!("--instruction-set={isa}"),
        format!("--app-data-dir={}", data.display()),
        CLASS.to_owned(),
        tag.to_owned(),
    ];
    s.write_all(command(&args).as_bytes())?;
    let mut reply = [0u8; 5];
    s.read_exact(&mut reply).context("the zygote's reply")?;
    Ok(i32::from_be_bytes([reply[0], reply[1], reply[2], reply[3]]))
}

/// The zygote started as the module doc says; its stdout and stderr in `<work>/<name>.{out,err}`.
struct Zygote {
    child: Child,
    out: PathBuf,
    err: PathBuf,
    socket: PathBuf,
    plans: OwnedFd,
}

/// The zygote's own sandbox (atl-sandbox, built on `stage`): every host root entry read-only but /proc, /dev and /tmp, which it gets as its own (procfs of its pid namespace, the `--dev` layout, a tmpfs),
/// its work dir writable; every capability, user namespaces below its own, the caller's network. As a `--ro-bind / /` view, without the host's /proc.
fn zygote_plan(work: &Path, stage: &Path) -> Result<Plan> {
    let (mut mounts, mut links) = (Vec::new(), Vec::new());
    for e in std::fs::read_dir("/")? {
        let e = e?;
        let path = e.path();
        if ["/proc", "/dev", "/tmp"]
            .iter()
            .any(|p| path == Path::new(p))
        {
            continue;
        }
        let kind = e.file_type()?;
        if kind.is_symlink() {
            links.push((path.clone(), std::fs::read_link(&path)?));
        } else if kind.is_dir() {
            mounts.push(Mount {
                host: path.clone(),
                at: path,
                grant: Grant::Ro,
            });
        }
    }
    // The `--dev` layout (bubblewrap.c SETUP_MOUNT_DEV): the nodes, links and a devpts of its own; /dev/socket exists so a child's tmpfs there needs no write to this /dev (read-only with the root)
    for n in ["null", "zero", "full", "random", "urandom", "tty"] {
        let p = Path::new("/dev").join(n);
        mounts.push(Mount {
            host: p.clone(),
            at: p,
            grant: Grant::Device,
        });
    }
    for (n, to) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("ptmx", "pts/ptmx"),
    ] {
        links.push((Path::new("/dev").join(n), to.into()));
    }
    mounts.push(Mount {
        host: work.into(),
        at: work.into(),
        grant: Grant::Rw,
    });
    Ok(Plan {
        uid: SYSTEM_UID,
        id_map: atl_specialize::IdMap::Single,
        stage: stage.into(),
        mounts,
        tmpfs: ["/tmp", "/dev/shm", "/dev/socket"]
            .map(PathBuf::from)
            .into(),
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

#[expect(
    clippy::too_many_arguments,
    reason = "the gate's fixed parts and one zygote's own"
)]
fn start(
    sandbox: &Path,
    host: &HostArt,
    fixture: &crate::host_art::JavaFixture,
    work: &Path,
    name: &str,
    abi: &str,
    breaks: &[&str],
    verbose: bool,
) -> Result<Zygote> {
    let socket = work.join(format!("{name}.sock"));
    let usap = work.join(format!("{name}-usap.sock"));
    for p in [&socket, &usap] {
        let _ = std::fs::remove_file(p);
    }
    let listener = UnixListener::bind(&socket)?;
    let usap_listener = UnixListener::bind(&usap)?;
    let (plans, zygote_plans) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::SEQPACKET,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )?;
    let own: Vec<&str> = std::iter::once("--zygote")
        .chain(breaks.iter().copied())
        .collect();
    let mut art = host.art_command(
        &host.launcher,
        &own,
        &fixture.work.join("data"),
        (&fixture.area.0, &fixture.area.1),
    );
    // the bridge options come from the default area's ro.dalvik.vm.native.bridge (launcher zygote mode); the library is on the library path
    art.arg("com.android.internal.os.ZygoteInit")
        .arg(format!("--abi-list={abi}"))
    // AOSP's lazy-preload zygote (the secondary zygote's mode): the full preload stops at HttpEngine.preload, whose Cronet library ATL does not build (release flag android.net.http.preload_httpengine_in_zygote); this gate is about fork -> main
    .arg("--enable-lazy-preload")
        .arg("--socket-name=zygote")
        .env("ANDROID_SOCKET_zygote", inherit(&listener)?.to_string())
        .env(
            "ANDROID_SOCKET_usap_pool_primary",
            inherit(&usap_listener)?.to_string(),
        )
        .env(
            format!("ANDROID_SOCKET_{}", atl_specialize::PLAN_SOCKET),
            inherit(&zygote_plans)?.to_string(),
        );
    // ZygoteConnection.<init> (ZygoteConnection.java:95) serves only a Process.SYSTEM_UID peer: system_server, whose role atld (here the gate) has.
    // An unprivileged user namespace maps one host uid, so the zygote and its peer share it; mapped to SYSTEM_UID, SO_PEERCRED reads the peer as system_server (the check stays as AOSP's).
    // The launcher writes that one-line map on its own namespace: one level, so that namespace owns the pid namespace and the zygote's own /proc mount works.
    let stage = work.join(format!("{name}-root"));
    std::fs::create_dir_all(&stage)?;
    let plan = {
        let json = serde_json::to_vec(&zygote_plan(work, &stage)?)?;
        let mut f = std::fs::File::from(rustix::fs::memfd_create(
            "atl-zygote-plan",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        f.write_all(&json)?;
        OwnedFd::from(f)
    };
    let mut cmd = Command::new(sandbox);
    cmd.arg("--plan")
        .arg(inherit(&plan)?.to_string())
        .arg("--")
        .arg(art.get_program())
        .args(art.get_args());
    for (k, v) in art.get_envs() {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let out = work.join(format!("{name}.out"));
    let err = work.join(format!("{name}.err"));
    cmd.stdin(Stdio::null())
        .stdout(std::fs::File::create(&out)?)
        .stderr(std::fs::File::create(&err)?);
    if verbose {
        println!("---- {cmd:?}");
    }
    let child = cmd.spawn().context("starting the zygote")?;
    // only the zygote holds its ends now: a zygote that died refuses the connection instead of leaving a request unanswered
    drop((listener, usap_listener, zygote_plans, plan));
    Ok(Zygote {
        child,
        out,
        err,
        socket,
        plans,
    })
}

impl Zygote {
    fn stop(mut self) -> Result<(String, String)> {
        let _ = self.child.kill();
        self.child.wait()?;
        Ok((
            std::fs::read_to_string(&self.out)?,
            std::fs::read_to_string(&self.err)?,
        ))
    }
}

/// Each child's line in its own log once every tag has one, or what came by `limit`. A line elsewhere (the zygote's output) does not count: the request's descriptors must be the child's stdout and stderr.
fn wait_lines(work: &Path, tags: &[&str], limit: Duration) -> Vec<(String, Hello)> {
    let until = Instant::now() + limit;
    loop {
        let lines: Vec<(String, Hello)> = tags
            .iter()
            .filter_map(|tag| {
                let text = std::fs::read_to_string(child_log(work, tag)).unwrap_or_default();
                text.lines().filter_map(parse).find(|(t, _)| t == tag)
            })
            .collect();
        if tags.iter().all(|t| lines.iter().any(|(tag, _)| tag == t)) || Instant::now() > until {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let out = crate::build_state::gate_out(root, args.out.as_deref(), &args.host, CMD)?;
    let property_service = crate::gate_build::property_service(root, &out)?;
    let mut host = HostArt::new(
        root,
        &args.host,
        args.java_out.as_deref(),
        &out,
        "zygote-art",
        &property_service,
        args.verbose,
    )?;
    let built = crate::gate_build::ensure(root, &out, &[crate::gate_build::Group::Release])?;
    let nb_dir = built.staged_dir(crate::gate_build::NB_ISA_DIR);
    let sandbox = built.bin("atl-sandbox");
    host.lib_path = PathBuf::from(
        std::env::join_paths([&host.lib_path, &nb_dir]).context("joining the library path")?,
    );
    if !args.no_image {
        host.use_boot_image(root, &out, &args.host)?;
    }
    let work = out.join(CMD);
    let fixture = host.compile(&root.join(FIXTURE), &work)?;
    // ZygoteInit's child path loads main through the boot class loader (ZygoteConnection.handleChildProc: no class loader): the fixture joins the boot class path, as a jar (libcore opens every entry as a zip for its resources)
    host.boot
        .push(dex_jar(&fixture.dex, &work.join("zygote-hello.jar"))?);
    std::fs::create_dir_all(work.join("stage"))?;
    let arch = crate::arches::load(root)?;
    let row = crate::arches::host(&arch, &args.host)?;
    // the ART instruction set is the arches.toml row key (zygote's `--instruction-set`, app-isa-zygote S3)
    let isa = row.arch_name.to_owned();
    let abi = row
        .arch
        .guest
        .as_ref()
        .and_then(|g| g.android_abis.first().cloned())
        .context("arches.toml host row has no android_abis")?;
    let mut build: Vec<PathBuf> = vec![out.clone(), nb_dir.clone()];
    build.extend(
        host.boot
            .iter()
            .filter_map(|b| b.parent().map(Path::to_path_buf)),
    );
    let stdio = args.r#break.as_deref() != Some("stdio");
    fn target<'a>(
        z: &'a Zygote,
        isa: &'a str,
        work: &'a Path,
        build: &'a [PathBuf],
        stdio: bool,
    ) -> Target<'a> {
        Target {
            socket: &z.socket,
            plans: &z.plans,
            isa,
            work,
            build,
            stdio,
        }
    }

    let mut fails = Vec::new();
    if args.r#break.as_deref() == Some("thread") {
        let z = start(
            &sandbox,
            &host,
            &fixture,
            &work,
            "zygote-break",
            &abi,
            &["--break-thread-before-fork"],
            args.verbose,
        )?;
        let replied = request(
            &target(&z, &isa, &work, &build, stdio),
            FIRST_APPLICATION_UID + 1,
            "break",
            BOOT_LIMIT,
        );
        let lines = wait_lines(&work, &["break"], Duration::from_secs(2));
        let (_, err) = z.stop()?;
        let refused = err
            .lines()
            .find(|l| l.contains("single-threaded") || l.contains("single threaded"));
        match (refused, lines.is_empty()) {
            (Some(l), true) => println!(
                "break thread: PASS refused: {} (reply: {replied:?})",
                l.trim()
            ),
            _ => {
                let msg = format!(
                    "break thread: fork not refused (children: {}, reply {replied:?})",
                    lines.len()
                );
                println!("{msg}");
                fails.push(msg);
            }
        }
    } else {
        let (name, breaks): (&str, &[&str]) = if args.r#break.as_deref() == Some("hook") {
            ("zygote-break-hook", &["--break-zygote-init-hook"])
        } else {
            ("zygote", &[])
        };
        let booting = Instant::now();
        let z = start(
            &sandbox,
            &host,
            &fixture,
            &work,
            name,
            &abi,
            breaks,
            args.verbose,
        )?;
        let mut sent = Vec::new();
        for (i, tag) in ["child-1", "child-2"].into_iter().enumerate() {
            let uid = FIRST_APPLICATION_UID + 1 + i as u32;
            let t0 = monotonic_ns();
            let limit = if i == 0 { BOOT_LIMIT } else { MAIN_LIMIT };
            match request(&target(&z, &isa, &work, &build, stdio), uid, tag, limit) {
                Ok(pid) => {
                    if i == 0 {
                        // the first reply waits for the zygote's boot + preload (its socket is bound before start)
                        println!(
                            "zygote boot: start->first reply {:.1} ms (image {})",
                            booting.elapsed().as_secs_f64() * 1e3,
                            !args.no_image
                        );
                    }
                    sent.push((tag, uid, t0, pid))
                }
                Err(e) => fails.push(format!("{tag}: request: {e:#}")),
            }
        }
        let tags: Vec<&str> = sent.iter().map(|s| s.0).collect();
        let lines = wait_lines(&work, &tags, MAIN_LIMIT);
        let (zout, zerr) = z.stop()?;
        if args.verbose {
            println!("{zout}{zerr}");
        }
        let mut ppids = Vec::new();
        for (tag, uid, t0, pid) in &sent {
            let Some((_, h)) = lines.iter().find(|(t, _)| t == tag) else {
                fails.push(format!(
                    "{tag}: no main line (pid {pid}); zygote stderr tail: {}",
                    zerr.lines().last().unwrap_or("")
                ));
                continue;
            };
            let mut bad = Vec::new();
            let own = std::fs::read_to_string(child_log(&work, tag)).unwrap_or_default();
            if !own.contains(&format!("{HOOK_LINE} pid={pid}\n")) {
                bad.push(format!(
                    "no onZygoteInit hook line (`{HOOK_LINE} pid={pid}`)"
                ));
            }
            if h.bottom != BOTTOM {
                bad.push(format!("bottom frame {} (want {BOTTOM})", h.bottom));
            }
            if h.pid != pid.to_string() {
                bad.push(format!("pid {} (zygote replied {pid})", h.pid));
            }
            if h.uid != uid.to_string() {
                bad.push(format!("uid {} (want {uid})", h.uid));
            }
            if !h.bridge {
                bad.push("native bridge unloaded (art 0008)".to_owned());
            }
            ppids.push(h.ppid.clone());
            let ms = h.nanos.saturating_sub(*t0) as f64 / 1e6;
            if bad.is_empty() {
                println!(
                    "{tag}: PASS onZygoteInit hook ran, main reached, request->main {ms:.1} ms (pid {pid}, uid {uid}, ppid {}, bridge kept)",
                    h.ppid
                );
            } else {
                let msg = format!("{tag}: {}", bad.join("; "));
                println!("{msg}");
                fails.push(msg);
            }
        }
        ppids.dedup();
        if ppids.len() > 1 {
            fails.push(format!("children have different parents: {ppids:?}"));
        }
        let mut modes = Vec::new();
        if args.r#break.is_none() {
            modes.push(app::Mode::Headless);
        }
        if matches!(
            args.r#break.as_deref(),
            None | Some("window" | "no-preload")
        ) {
            modes.push(app::Mode::Window {
                broken: args.r#break.as_deref() == Some("window"),
                no_preload: args.r#break.as_deref() == Some("no-preload"),
            });
        }
        for mode in modes {
            fails.extend(app::run(
                root, &out, &args.host, &host, &fixture, &abi, mode,
            )?);
        }
    }
    if !fails.is_empty() && args.r#break.as_deref() != Some("thread") {
        for f in &fails {
            println!("FAIL {f}");
        }
    }
    println!("{}", verdict::gate(CMD, &fails));
    Ok(if fails.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_is_count_then_lines() {
        assert_eq!(command(&["--a".into(), "b".into()]), "2\n--a\nb\n");
    }

    #[test]
    fn hello_line_parses() {
        let (tag, h) = parse(
            "1.0 2 2 I liblog/System.out: zygote-hello: tag=child-1 nanos=12 bottom=a.B.main pid=3 ppid=2 uid=10001 bridge=true",
        )
        .unwrap();
        assert_eq!(
            (
                tag.as_str(),
                h.nanos,
                h.bottom.as_str(),
                h.pid.as_str(),
                h.ppid.as_str(),
                h.uid.as_str(),
                h.bridge
            ),
            ("child-1", 12, "a.B.main", "3", "2", "10001", true)
        );
        assert!(parse("other").is_none());
    }
}
