// SPDX-License-Identifier: AGPL-3.0-or-later
//! The zygote route (prefork plan S3): the zygote in its own sandbox under atl-sandbox ([`zygote_plan`]), and an app process as its fork, specialized in-process (atl-specialize) from the plan built here out of the same view an app gets ([`program_view`] once per zygote, [`complete_with`],[`host_root`], [`covered`]).
//! Wire: the plan and its descriptors on the plan channel, then the arguments on the zygote socket in ZygoteProcess's form (ZygoteProcess.java zygoteSendArgsAndGetResult); the zygote reads one plan per fork, in order, so one request runs at a time.
//! Each child joins a cgroup leaf of its own ([`AppGroup`]), which its web processes ([`crate::webspawn`]) join too: children share the zygote's pid namespace, so the leaf is what ends an app.
//! The zygote reaps its children and reports each exit on the exit channel ([`Zygote::recv_exit`]), as AOSP's zygote does to system_server.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use atl_android_paths::{DATA_APP, PROPERTY_AREA};
use atl_specialize::{ChildExit, FdRole, Grant, Plan, Request};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{AddressFamily, RecvFlags, SocketFlags, SocketType, recv, socketpair};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use crate::{
    AppGroup, BinderPids, Broker, CONTROL_ENV, HOST_NULL, HWBINDER, Link, Mount, Process, Profile,
    RESOLV_CONF, Right, RootEntry, SOCKET_DIR, SandboxLaunch, Sources, Spawn, app_namespaces,
    app_seccomp, chain_view, complete_with, covered, host_env, host_root, innermost_pid,
    launch_sandbox, other, plan_of, program_host_pid, program_view, registration_error, webspawn,
};

/// The empty directory of the zygote's view each child mounts its new root on (its own mount namespace, so all share it).
pub(crate) const STAGE: &str = "/.atl-stage";
/// Process.SYSTEM_UID: the only peer ZygoteConnection serves (ZygoteConnection.java:95); the broker has system_server's role.
const SYSTEM_UID: u32 = 1000;
/// cutils sockets.h `ANDROID_SOCKET_ENV_PREFIX`: how init passes a service its sockets.
const ANDROID_SOCKET_ENV_PREFIX: &str = "ANDROID_SOCKET_";
/// The nodes of the `--dev` layout a child sees, each its own bind: `/dev` itself is the child's, so nothing written there reaches another app. `pts` is a devpts instance of the child's own ([`plan`]).
const DEV_NODES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];
/// The links of the `--dev` layout (bubblewrap.c setup_newroot SETUP_MOUNT_DEV).
const DEV_LINKS: [(&str, &str); 5] = [
    ("fd", "/proc/self/fd"),
    ("stdin", "/proc/self/fd/0"),
    ("stdout", "/proc/self/fd/1"),
    ("stderr", "/proc/self/fd/2"),
    ("ptmx", "pts/ptmx"),
];

/// What to start the zygote from. `mounts` is its view, and a child's bind sources are paths of that view, so it shows every host path a later [`AppSpawn`] binds, at that same path (writable where any child's is).
#[derive(Debug)]
pub struct ZygoteSpawn {
    pub mounts: Vec<Mount>,
    /// Device nodes its children may be given.
    pub devices: Vec<PathBuf>,
    /// The run's property area: the zygote maps it, children inherit the mapping.
    pub property_area: PathBuf,
    /// atl-app-launcher, its arguments (`--zygote` ...) and environment.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// A host directory of the caller's own for the zygote's sockets.
    pub sockets: PathBuf,
    pub stdout: Stdio,
    pub stderr: Stdio,
}

/// A running zygote.
#[derive(Debug)]
pub struct Zygote {
    pub process: Process,
    socket: PathBuf,
    plans: OwnedFd,
    /// Held from a plan's send to its reply: the zygote reads plans in fork order.
    order: Mutex<()>,
    view: ChildView,
    /// The exit channel's broker end ([`atl_specialize::EXIT_SOCKET`]).
    exits: OwnedFd,
}

impl Zygote {
    /// The next child the zygote reaped (AOSP ProcessList `handleZygoteMessages`): its pid in the zygote's namespace ([`AppProcess::pid`]), uid, wait status. None when `timeout` passes first.
    pub fn recv_exit(&self, timeout: Duration) -> io::Result<Option<ChildExit>> {
        let ts = Timespec::try_from(timeout).map_err(|_| other("timeout out of range"))?;
        let mut fds = [PollFd::new(&self.exits, PollFlags::IN)];
        if poll(&mut fds, Some(&ts))? == 0 {
            return Ok(None);
        }
        // one byte more than a message: a longer datagram is not one and is dropped, as AOSP's parse does
        let mut buf = [0u8; ChildExit::LEN + 1];
        let (n, _) = recv(&self.exits, &mut buf, RecvFlags::DONTWAIT)?;
        Ok(ChildExit::parse(&buf[..n.min(buf.len())]))
    }
}

/// What every child of a zygote runs and sees for it: fixed at the zygote's start. A child maps the zygote's libraries and its binds' sources are paths of the zygote's view, so the library walk of a start cannot change while the zygote lives.
#[derive(Debug)]
struct ChildView {
    program: PathBuf,
    lib_path: Option<(OsString, OsString)>,
    shown: (Vec<Mount>, Vec<Link>),
}

impl ChildView {
    fn new(program: &Path, env: &[(OsString, OsString)]) -> io::Result<Self> {
        Ok(Self {
            program: program.to_owned(),
            lib_path: env.iter().find(|(k, _)| k == "LD_LIBRARY_PATH").cloned(),
            shown: program_view(program, env)?,
        })
    }

    /// The per-app part of a child's view; its own LD_LIBRARY_PATH is not walked, as the loader read the zygote's at its exec.
    fn complete(&self, spawn: &mut Spawn) -> io::Result<()> {
        // the zygote's libraries are mapped already; those a child loads later come from its library path
        spawn.env.extend(self.lib_path.clone());
        complete_with(spawn, &self.shown)
    }
}

/// An app process to fork from a zygote: ProcessList's `Process.start` arguments and its sandbox.
#[derive(Debug)]
pub struct AppSpawn {
    pub uid: u32,
    pub nice_name: String,
    /// Started for no activity: born at [`crate::THREAD_PRIORITY_BACKGROUND`].
    pub background: bool,
    /// The cgroup its leaf is made in ([`AppGroup`]).
    pub cgroup_parent: PathBuf,
    /// What the leaf takes from the controllers ([`crate::LeafLimits`]).
    pub cgroup_limits: crate::LeafLimits,
    /// Its SELinux context ([`Spawn::context`]).
    pub context: String,
    /// [`Spawn::code_view`].
    pub code_view: Option<PathBuf>,
    pub mounts: Vec<Mount>,
    pub links: Vec<Link>,
    pub devices: Vec<PathBuf>,
    pub rights: Vec<Right>,
    /// atl-app-launcher's options for an app process ([`Request::launch`]).
    pub launch: Vec<String>,
    pub target_sdk: i32,
    pub disabled_compat_changes: Vec<i64>,
    pub instruction_set: String,
    pub app_data_dir: String,
    /// The entry point and its arguments.
    pub class: String,
    pub args: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
    /// Its desktop identity for the web processes it asks for ([`Spawn::app_id`]).
    pub app_id: Option<String>,
    pub stdout: OwnedFd,
    pub stderr: OwnedFd,
}

/// An app process the zygote forked: the zygote's child, not the broker's; its exit comes on [`Zygote::recv_exit`].
#[derive(Debug)]
pub struct AppProcess {
    /// The tag binderd reports as the calling pid.
    pub host_pid: i32,
    /// Its pid in the zygote's pid namespace: its own Process.myPid().
    pub pid: i32,
    /// Names that process, never a later one with its pid; readable once it exits.
    pub pidfd: OwnedFd,
    /// Its cgroup leaf: it and every process it started (web processes included).
    pub group: AppGroup,
}

impl AppProcess {
    /// SIGKILL to the leaf (AOSP ProcessList.killProcessGroup), and to the process through its pidfd: it joins the leaf as its first step after the fork, so the pidfd covers a kill before that.
    pub fn kill(&self) -> io::Result<()> {
        let leaf = self.group.kill();
        match pidfd_send_signal(&self.pidfd, Signal::KILL) {
            Err(rustix::io::Errno::SRCH) => leaf,
            r => leaf.and(r.map_err(io::Error::from)),
        }
    }
}

/// ZygoteProcess's wire form: the count, then one argument per line; an argument with a line break would be more than one, so it is refused, as ZygoteProcess does.
fn command(args: &[String]) -> io::Result<String> {
    let mut s = format!("{}\n", args.len());
    for a in args {
        if a.contains(['\n', '\r', '\0']) {
            return Err(other(format!("{a:?}: a line break in a zygote argument")));
        }
        s.push_str(a);
        s.push('\n');
    }
    Ok(s)
}

fn own(p: &Path, grant: Grant) -> atl_specialize::Mount {
    atl_specialize::Mount {
        host: p.to_owned(),
        at: p.to_owned(),
        grant,
    }
}

/// The sandbox plan of zygote child `spawn` (its mounts completed) over `root`: an exec'd app's plan ([`crate::plan_of`]) with the zygote's view as bind sources, and what a fork differs in.
fn plan(
    spawn: &Spawn,
    root: &[RootEntry],
    seccomp: Vec<u8>,
    nice: bool,
    landlock: atl_specialize::Landlock,
) -> Plan {
    let src = Sources {
        stage: Path::new(STAGE),
        hwbinder: Some(Path::new(HWBINDER)),
        area: Some(Path::new(PROPERTY_AREA)),
    };
    let mut plan = plan_of(spawn, Profile::App, root, &src, seccomp, nice, landlock);
    // no pid namespace of its own: the zygote's hidepid /proc, writable as a plain procfs (a web process's launcher writes its uid_map and max_user_namespaces through it; what the app's uid may not write stays refused by procfs itself)
    plan.proc = false;
    plan.mounts.insert(0, own(Path::new("/proc"), Grant::Rw));
    // the zygote keeps the broker's network: a child without INTERNET leaves it
    plan.net = spawn.has_right(Right::Net);
    // the zygote's cwd is no app's business
    plan.cwd = None;
    plan
}

/// The zygote's sandbox (prefork plan S3 "zygote's own sandbox"), run by atl-sandbox: every capability in a user namespace that maps the broker's uid and gid to SYSTEM_UID, its own pid namespace and /proc,
/// the view its children's binds come from, the broker's own network namespace (a child without INTERNET leaves it), and user namespaces below its own (each child unshares one).
/// As AOSP: init.zygote64.rc gives zygote no `namespace net` / `enter_namespace net` (service_parser.cpp ParseNamespace, ParseEnterNamespace), so zygote, its children and system_server share init's.
/// No Landlock, no seccomp and no binder of its own: it runs framework code only, and each child confines itself (atl-specialize) before any app code.
/// The map is one level, written by the launcher itself (unprivileged: one host uid), so the zygote and the broker share a host uid and SO_PEERCRED reads the broker as system_server;
/// a uid switch in a second user namespace would not own the pid namespace, and the zygote's own /proc mount then fails (EPERM).
/// `stage` is an empty host directory the launcher builds the root on; [`STAGE`] is the zygote's own, for its children.
fn zygote_plan(spawn: &Spawn, root: &[RootEntry], stage: &Path) -> Plan {
    let area = spawn
        .property_area
        .as_deref()
        .unwrap_or(Path::new(PROPERTY_AREA));
    let (mounts, links) = view(spawn, root, Some(Path::new(HOST_NULL)), Some(area));
    Plan {
        uid: SYSTEM_UID,
        id_map: atl_specialize::IdMap::Single,
        stage: stage.to_owned(),
        mounts,
        tmpfs: ["/tmp", "/dev/shm", SOCKET_DIR, STAGE]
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
    }
}

/// `spawn`'s view over `root` as a plan's binds and links, every source a path of the launching side's view: the `--dev` nodes, `/dev/hwbinder` from `hwbinder`, the root entries no mount covers,
/// the mounts, devices, the property area from `area`, and the program (last); no /proc. The one view builder of every atl-sandbox plan and zygote child.
pub(crate) fn view(
    spawn: &Spawn,
    root: &[RootEntry],
    hwbinder: Option<&Path>,
    area: Option<&Path>,
) -> (Vec<atl_specialize::Mount>, Vec<PlanLink>) {
    let mut mounts: Vec<atl_specialize::Mount> = DEV_NODES
        .iter()
        .map(|n| own(&Path::new("/dev").join(n), Grant::Rw))
        .collect();
    // a device's binderfs always has hwbinder; libhidl decides "no hwservicemanager" (NoHwServiceManager) only after access(/dev/hwbinder, R|W) succeeds and returns null without it
    // (ServiceManagement.cpp defaultServiceManager1_2), which getAllHalInstanceNames dereferences (keystore2's shared-secret negotiation). Nothing opens it: hwservicemanager is not installed.
    mounts.extend(hwbinder.map(|h| atl_specialize::Mount {
        host: h.to_owned(),
        at: HWBINDER.into(),
        grant: Grant::Rw,
    }));
    let mut links: Vec<(PathBuf, PathBuf)> = DEV_LINKS
        .iter()
        .map(|(n, to)| (Path::new("/dev").join(n), PathBuf::from(to)))
        .collect();
    for e in root.iter().filter(|e| !covered(spawn, crate::key(e))) {
        match e {
            RootEntry::Dir(n) => mounts.push(own(&Path::new("/").join(n), Grant::Ro)),
            RootEntry::Symlink { name, target } => {
                links.push((Path::new("/").join(name), target.clone()));
            }
        }
    }
    mounts.extend(spawn.code_view.iter().map(|v| atl_specialize::Mount {
        host: v.clone(),
        at: DATA_APP.into(),
        grant: Grant::Search,
    }));
    mounts.extend(spawn.mounts.iter().map(|m| atl_specialize::Mount {
        host: m.host.clone(),
        at: m.at.clone(),
        grant: if m.writable { Grant::Rw } else { Grant::Ro },
    }));
    mounts.extend(spawn.devices.iter().map(|d| own(d, Grant::Device)));
    mounts.extend(area.map(|a| atl_specialize::Mount {
        host: a.to_owned(),
        at: PROPERTY_AREA.into(),
        grant: Grant::Ro,
    }));
    // last: the program at its own path; without its Landlock rule the child cannot open /proc/self/exe (EACCES), where the native bridge reads the host machine
    mounts.push(own(&spawn.program, Grant::Ro));
    links.extend(spawn.links.iter().map(|l| (l.at.clone(), l.target.clone())));
    (mounts, links)
}

/// A [`Plan::files`] entry: path and content.
type PlanFile = (PathBuf, String);
/// A [`Plan::links`] entry: the link's path and its target.
type PlanLink = (PathBuf, PathBuf);

/// INTERNET on the zygote route: the resolver chain of `conf` as it is at this spawn ([`chain_view`]), its links and its final files as the plan's own files, read now.
/// Not binds: a bind's source is a path of the zygote's view, which holds the chain as it was at the zygote's start, so a chain that moved since (another network) would be missing.
/// A copy at the start is what an app's file bind gives too when the host replaces the file by rename (systemd-resolved, NetworkManager).
fn resolver_files(conf: &Path) -> io::Result<(Vec<PlanFile>, Vec<PlanLink>)> {
    let (mounts, links) = chain_view(conf)?;
    let files = mounts
        .into_iter()
        .map(|m| Ok((m.at, fs::read_to_string(&m.host)?)))
        .collect::<io::Result<_>>()?;
    Ok((files, links.into_iter().map(|l| (l.at, l.target)).collect()))
}

/// The host pid of `zygote`'s child whose pid in its own namespace is `pid`, and its pidfd; the pid is read again after the pidfd is open, so the descriptor names that process.
fn child_of(zygote: i32, pid: i32) -> io::Result<(i32, OwnedFd)> {
    let children = fs::read_to_string(format!("/proc/{zygote}/task/{zygote}/children"))?;
    let is = |host: i32| {
        fs::read_to_string(format!("/proc/{host}/status"))
            .is_ok_and(|s| innermost_pid(&s) == Some(pid))
    };
    let gone = || {
        other(format!(
            "zygote child {pid} ended at once (its log says why)"
        ))
    };
    let host = children
        .split_whitespace()
        .filter_map(|c| c.parse().ok())
        .find(|&c| is(c))
        .ok_or_else(gone)?;
    let fd = pidfd_open(Pid::from_raw(host).ok_or_else(gone)?, PidfdFlags::empty())?;
    if is(host) {
        Ok((host, fd))
    } else {
        Err(gone())
    }
}

impl Broker {
    /// Starts the zygote. Returns at once: its sockets are bound here, so a first [`Broker::spawn_app`] waits for its boot.
    pub fn start_zygote(&self, z: ZygoteSpawn) -> io::Result<Zygote> {
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        let socket = z.sockets.join("zygote");
        let usap = z.sockets.join("usap_pool_primary");
        for p in [&socket, &usap] {
            if let Err(e) = fs::remove_file(p)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        let listener = OwnedFd::from(UnixListener::bind(&socket)?);
        let usap_listener = OwnedFd::from(UnixListener::bind(&usap)?);
        let (plans, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        // datagrams, as AOSP's unsolicited socket: one message per reaped child
        let (exits, exits_theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::DGRAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let mut mounts = z.mounts;
        // a child's binds come from this view: the web channel's shim and socket at their own paths
        mounts.extend(self.web_mounts().into_iter().map(|m| Mount {
            at: m.host.clone(),
            ..m
        }));
        let mut spawn = Spawn {
            uid: SYSTEM_UID,
            context_manager: false,
            code_view: None,
            binder_pids: BinderPids::Sandbox,
            context: String::new(),
            mounts,
            links: vec![],
            devices: z.devices,
            property_area: Some(z.property_area),
            rights: None,
            app_id: None,
            program: z.program,
            args: z.args,
            env: z.env,
            cwd: None,
            stdin: None,
            stdout: z.stdout,
            stderr: z.stderr,
        };
        let view = ChildView::new(&spawn.program, &spawn.env)?;
        complete_with(&mut spawn, &view.shown)?;
        let plan = zygote_plan(&spawn, &host_root()?, &self.stage);
        let mut env = spawn.env;
        for (name, fd) in [
            ("zygote", &listener),
            ("usap_pool_primary", &usap_listener),
            (atl_specialize::PLAN_SOCKET, &theirs),
            (atl_specialize::EXIT_SOCKET, &exits_theirs),
        ] {
            env.push((
                format!("{ANDROID_SOCKET_ENV_PREFIX}{name}").into(),
                fd.as_raw_fd().to_string().into(),
            ));
        }
        let process = launch_sandbox(
            &self.sandbox,
            SandboxLaunch {
                plan: &plan,
                program: &spawn.program,
                args: &spawn.args,
                env,
                stdin: Stdio::null(),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
                own_group: false,
            },
            // only the zygote keeps its ends: one that died refuses the connection instead of leaving a request unanswered
            vec![listener, usap_listener, theirs, exits_theirs],
            None,
        )
        .map_err(|e| other(format!("the zygote's sandbox: {e}")))?;
        Ok(Zygote {
            process,
            socket,
            plans,
            order: Mutex::new(()),
            view,
            exits,
        })
    }

    /// Starts `app` as a fork of `zygote` and registers its control connection with binderd.
    pub fn spawn_app(&self, zygote: &Zygote, app: AppSpawn) -> io::Result<AppProcess> {
        // what an exec'd launcher would be given, so the view is completed by the same functions
        let mut spawn = Spawn {
            uid: app.uid,
            context_manager: false,
            code_view: app.code_view,
            binder_pids: BinderPids::Sandbox,
            context: app.context,
            mounts: app.mounts,
            links: app.links,
            devices: app.devices,
            property_area: None,
            rights: Some(app.rights),
            app_id: app.app_id,
            program: zygote.view.program.clone(),
            args: vec![],
            env: app.env,
            cwd: None,
            stdin: None,
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        spawn.mounts.extend(self.web_mounts());
        zygote.view.complete(&mut spawn)?;
        let inet = spawn.inet();
        let program = app_seccomp(Profile::App, inet, self.app_seccomp)?;
        let mut plan = plan(
            &spawn,
            &host_root()?,
            program,
            self.app_seccomp,
            self.landlock,
        );
        plan.birth_nice = app.background.then_some(crate::THREAD_PRIORITY_BACKGROUND);
        let group = AppGroup::new(&app.cgroup_parent, app.cgroup_limits.clone())?;
        let mut fds = vec![
            FdRole::Cgroup,
            FdRole::Stdout,
            FdRole::Stderr,
            FdRole::Env(CONTROL_ENV.into()),
        ];
        // the web-process channel (as Broker::spawn gives it): the app's end, the shim on PATH, an empty /.flatpak-info
        let web = match &self.webspawn {
            Some(_) => {
                let (ours, app_end) = socketpair(
                    AddressFamily::UNIX,
                    SocketType::SEQPACKET,
                    SocketFlags::CLOEXEC,
                    None,
                )?;
                spawn.env.push(("PATH".into(), webspawn::APP_PATH.into()));
                plan.files
                    .push((webspawn::FLATPAK_INFO.into(), String::new()));
                fds.push(FdRole::Env(webspawn::FD_ENV.into()));
                Some((ours, app_end, self.web_view(&spawn, inet)))
            }
            None => None,
        };
        if inet {
            let (files, links) = resolver_files(Path::new(RESOLV_CONF))?;
            plan.files.extend(files);
            plan.links.extend(links);
        }
        let mut env = Vec::new();
        for (k, v) in host_env().into_iter().chain(spawn.env) {
            let text = |s: OsString| {
                s.into_string()
                    .map_err(|s| other(format!("{s:?}: not UTF-8 in an app's environment")))
            };
            env.push((text(k)?, text(v)?));
        }
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let mut args = vec![
            "--runtime-args".to_owned(),
            format!("--setuid={}", app.uid),
            format!("--setgid={}", app.uid),
            "--runtime-flags=0".to_owned(),
            format!("--target-sdk-version={}", app.target_sdk),
            format!("--nice-name={}", app.nice_name),
            format!("--instruction-set={}", app.instruction_set),
            format!("--app-data-dir={}", app.app_data_dir),
        ];
        // startViaZygote (ZygoteProcess.java) omits an empty list
        if !app.disabled_compat_changes.is_empty() {
            let ids: Vec<String> = app
                .disabled_compat_changes
                .iter()
                .map(i64::to_string)
                .collect();
            args.push(format!("--disabled-compat-changes={}", ids.join(",")));
        }
        args.push(app.class);
        args.extend(app.args);
        // checked before the plan is sent: a plan with no request would be the next request's
        let command = command(&args)?;
        let request = Request {
            nice_name: app.nice_name,
            plan,
            env,
            fds,
            launch: Some(app.launch),
        };
        let procs = group.procs()?;
        let mut sent = vec![
            procs.as_fd(),
            app.stdout.as_fd(),
            app.stderr.as_fd(),
            theirs.as_fd(),
        ];
        if let Some((_, app_end, ..)) = &web {
            sent.push(app_end.as_fd());
        }
        let pid = {
            let _in_order = zygote.order.lock().unwrap_or_else(|e| e.into_inner());
            let mut s = UnixStream::connect(&zygote.socket)
                .map_err(|e| other(format!("connecting to the zygote: {e}")))?;
            atl_specialize::send(&zygote.plans, &request, &sent)?;
            s.write_all(command.as_bytes())?;
            // ZygoteConnection.handleParentProc: int pid, boolean usingWrapper
            let mut reply = [0u8; 5];
            s.read_exact(&mut reply)
                .map_err(|e| other(format!("the zygote's reply (its log says why): {e}")))?;
            i32::from_be_bytes([reply[0], reply[1], reply[2], reply[3]])
        };
        if pid <= 0 {
            return Err(other(format!("the zygote replied pid {pid}")));
        }
        let (host_pid, pidfd) = child_of(program_host_pid(zygote.process.host_pid)?, pid)?;
        let process = AppProcess {
            host_pid,
            pid,
            pidfd,
            group,
        };
        if let Err(e) = self.admin.register(
            ours.as_fd(),
            &atl_binderd::server::Registration {
                uid: spawn.uid,
                host_pid,
                sandboxed: true,
                context_manager: false,
                context: spawn.context,
            },
        ) {
            let _ = process.kill();
            return Err(registration_error(host_pid, e));
        }
        if let Some((ours, _app_end, view)) = web {
            let served = (|| {
                // opened at each start, not here: the child unshares its mount namespace after the zygote's reply, and a web process asked for runs app code, which runs only after that.
                // The namespaces named by pid, then the pidfd asked whether that process still lives: a pid reused in between is refused.
                let pidfd = process.pidfd.try_clone()?;
                let ns: crate::AppNamespaces = Box::new(move || {
                    let ns = app_namespaces(host_pid)?;
                    let mut alive = [PollFd::new(&pidfd, PollFlags::IN)];
                    if poll(&mut alive, Some(&Timespec::default()))? != 0 {
                        return Err(other(format!("app {host_pid} has ended")));
                    }
                    Ok(ns)
                });
                let procs = process.group.procs()?;
                self.serve_webspawn(ours, view, host_pid, ns, Some(procs))
            })();
            if let Err(e) = served {
                let _ = process.kill();
                return Err(e);
            }
        }
        Ok(process)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The library walk runs at the zygote's start only: a library that comes later is in no child's view (it is not in the zygote's either, which the binds come from), while a child's own mounts are.
    #[test]
    fn a_childs_library_mounts_are_the_zygotes() {
        let dir = std::env::temp_dir().join(format!("atl-broker-view-{}", std::process::id()));
        let libs = dir.join("lib");
        fs::create_dir_all(&libs).unwrap();
        let link = |name: &str| {
            let real = dir.join(name);
            fs::write(&real, "").unwrap();
            std::os::unix::fs::symlink(&real, libs.join(name)).unwrap();
            real
        };
        let early = link("early.so");
        let env = [("LD_LIBRARY_PATH".into(), libs.clone().into_os_string())];
        let view = ChildView::new(Path::new("/bin/true"), &env).unwrap();
        let late = link("late.so");
        let own = dir.join("own");
        let mut spawn = Spawn {
            uid: 10_123,
            context_manager: false,
            code_view: None,
            binder_pids: BinderPids::Sandbox,
            context: String::new(),
            mounts: vec![Mount {
                host: own.clone(),
                at: own.clone(),
                writable: true,
            }],
            links: vec![],
            devices: vec![],
            property_area: None,
            rights: Some(vec![]),
            app_id: None,
            program: view.program.clone(),
            args: vec![],
            env: vec![],
            cwd: None,
            stdin: None,
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        view.complete(&mut spawn).unwrap();
        let shown = |p: &Path| spawn.mounts.iter().any(|m| m.host == p);
        let got = [shown(&early), shown(&own), shown(&late)];
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, [true, true, false], "early, own, late");
        assert!(spawn.env.contains(&env[0]));
    }

    /// The host's chain moves between two spawns (another link target, as a network change makes it): each spawn gets the file the chain names then, with its content.
    #[test]
    fn a_moved_resolver_chain_reaches_the_next_spawn() {
        let name = format!("atl-broker-resolver-moved-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        let (one, two) = (dir.join("one"), dir.join("two"));
        fs::create_dir_all(&one).unwrap();
        fs::create_dir_all(&two).unwrap();
        fs::write(one.join("r"), "nameserver 1\n").unwrap();
        fs::write(two.join("r"), "nameserver 2\n").unwrap();
        let conf = dir.join("conf");
        std::os::unix::fs::symlink(one.join("r"), &conf).unwrap();
        let first = resolver_files(&conf);
        fs::remove_file(&conf).unwrap();
        std::os::unix::fs::symlink(two.join("r"), &conf).unwrap();
        let second = resolver_files(&conf);
        fs::remove_dir_all(&dir).unwrap();
        let (files, links) = first.unwrap();
        assert_eq!(files, [(one.join("r"), "nameserver 1\n".to_owned())]);
        assert_eq!(links, [(conf.clone(), one.join("r"))]);
        let (files, links) = second.unwrap();
        assert_eq!(files, [(two.join("r"), "nameserver 2\n".to_owned())]);
        assert_eq!(links, [(conf, two.join("r"))]);
    }

    #[test]
    fn a_zygote_argument_is_one_line() {
        assert_eq!(command(&["--a".into(), "b".into()]).unwrap(), "2\n--a\nb\n");
        // an embedded line would be a second argument, e.g. another --setuid
        assert!(command(&["--nice-name=x\n--setuid=1000".into()]).is_err());
    }
}
