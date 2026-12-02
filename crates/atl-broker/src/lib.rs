// SPDX-License-Identifier: MIT
//! atl-broker: the one launcher of sandboxed processes (plan Q5), binderd included: [`Broker::start`] runs it in [`Profile::BinderDaemon`] and holds its admin connection; every [`Broker::spawn`] gets its binderd control connection, registered tagged {uid, host pid}.
//! App sandbox (Q5): bubblewrap with a user namespace mapping the process's uid and gid, a pid namespace, a minimal root ([`APP_ROOT_DIRS`] read-only, a private `/tmp`), the caller's mounts over it (`/system`, `/data`, ...),
//! a fresh `/dev` holding the property area at bionic's default path. The stub (atl-sandbox-stub) applies Landlock with the grants bwrap recorded ([`bwrap::Access`]) before the program runs. The app's seccomp filter is [`seccomp`] (bwrap `--seccomp`).
//!
//! Tag pid: the host pid bwrap reports on `--info-fd` (`child-pid`), the namespace's first process, which the broker owns (killing it ends the sandbox: `--unshare-pid` makes it pid 1).
//! Spawns are serialised by a lock in [`Broker`]: the control, info and seccomp fds are made inheritable just before the spawn and closed right after it, and a concurrent spawn would inherit them.
//! [`control`] is how the system services ask atld (which owns the broker) to start and kill processes; [`webspawn`] is the one thing an app may ask for (a WebKit web process).
#![forbid(unsafe_code)]

pub mod adb;
pub mod app_env;
mod cgroup;
pub use atl_specialize::ChildExit;
pub use cgroup::AppGroup;
pub mod control;
pub mod gpu;
pub mod installer_end;
mod seccomp;
pub mod webspawn;
mod zygote;
pub use zygote::{AppProcess, AppSpawn, Zygote, ZygoteSpawn};

pub use seccomp::{
    NiceTiers, death as seccomp_death, deaths as seccomp_deaths, filter as seccomp_filter,
    granted_nice, inet_filter as seccomp_inet_filter, newer as seccomp_newer,
};

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use atl_android_paths::PROPERTY_AREA;
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, pidfd_open, pidfd_send_signal};

/// libbinder's driver-fd variable (atl-binder-driver `CONTROL_ENV`).
pub const CONTROL_ENV: &str = "ATL_BINDER_FD";
/// Android's socket directory in every sandbox; liblog's logd socket lives in it (`/dev/socket/logdw`, logd_writer.cpp).
const SOCKET_DIR: &str = "/dev/socket";
/// The hwbinder device node every Android process sees, and the host node standing in for it (read/write, no binder ioctls).
const HWBINDER: &str = "/dev/hwbinder";
const HOST_NULL: &str = "/dev/null";
use atl_bwrap::{self as bwrap, Access, PROGRAM as BWRAP};

/// One bind mount into the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host: PathBuf,
    /// Absolute path inside the sandbox.
    pub at: PathBuf,
    pub writable: bool,
}

/// A symbolic link in the sandbox (bwrap `--symlink TARGET AT`): `at` links to `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub target: PathBuf,
    /// Absolute path inside the sandbox.
    pub at: PathBuf,
}

/// The pid namespace binderd tags a spawned process with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinderPids {
    /// The host's: it sees every caller's host pid and is seen by its host pid (the system services' view, as system_server shares the apps' namespace on a device).
    Host,
    /// Its sandbox's own: peers in other sandboxes read 0.
    Sandbox,
}

/// What to start.
#[derive(Debug)]
pub struct Spawn {
    /// The process's uid and gid inside its user namespace, and its binderd tag.
    pub uid: u32,
    /// May become binder's context manager (servicemanager only).
    pub context_manager: bool,
    /// The pids its binder peers see, as binderd tags it ([`atl_binderd::server::Server::register`]): [`BinderPids::Sandbox`] for an app process (calls across sandboxes carry calling pid 0,
    /// as the kernel gives between sibling pid namespaces; AttributionSource then takes the pid as unknown instead of refusing a namespace-local one), [`BinderPids::Host`] for atld's system processes.
    pub binder_pids: BinderPids,
    /// Its SELinux context (`u:r:<domain>:<level>`), what init's `seclabel` / zygote's `selinux_android_setcontext` gives the process on a device: binderd hands it to every node that asks for its callers' contexts (`FLAT_BINDER_FLAG_TXN_SECURITY_CTX`). Required; atld picks it (atl_sepolicy::domains, the seapp evaluator for apps).
    pub context: String,
    pub mounts: Vec<Mount>,
    /// Symbolic links made after the mounts (bwrap `--symlink`): the app's `/sdcard`.
    pub links: Vec<Link>,
    /// Host device nodes (or directories of them) the process may open, at the same path in the sandbox, whose `/dev` is otherwise a fresh minimal one (the graphics allocator's `/dev/dri`).
    pub devices: Vec<PathBuf>,
    /// The property area file, mounted read-only at [`PROPERTY_AREA`].
    pub property_area: Option<PathBuf>,
    /// What the app's manifest permissions give ([`rights_of`]). Some: an app process; [`Right::Net`] lets it create AF_INET / AF_INET6 sockets (seccomp) and mounts the host's resolver configuration.
    /// None: not an app (a system service, the shell uid, adbd, a probe run by hand). No manifest means no Landlock grants; AOSP's netd gives such a uid INTERNET by default, so its sockets are not refused.
    pub rights: Option<Vec<Right>>,
    /// The app's desktop identity (`atl.<package>`, atl_launch::app_id) the host gives the web processes it spawns for this process ([`webspawn::AppView::app_id`]); None: a process of no package.
    pub app_id: Option<String>,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// The working directory inside the sandbox (bwrap `--chdir`); None = `/`, as an Android app process has: the broker's own cwd is no app's business, and ART's non-zygote native-bridge init makes `./code_cache` (runtime.cc `PreInitializeNativeBridge(".")`), which landed in the caller's checkout.
    pub cwd: Option<PathBuf>,
    /// The process's fd 0; None = /dev/null. The system services get their [`control`] connection here (an inherited fd would need `unsafe` to adopt; stdin does not).
    pub stdin: Option<OwnedFd>,
    pub stdout: Stdio,
    pub stderr: Stdio,
}

/// stdout and stderr both to `log` (one file: a process's log).
pub fn to_log(log: File) -> io::Result<(Stdio, Stdio)> {
    Ok((log.try_clone()?.into(), log.into()))
}

/// Read-only mounts of a runtime tree at its own paths: `root`, and for each symlink under it the file or directory it resolves to. A staged library is often a link into the build tree, which a sandbox does not otherwise show.
/// Symlinks are not followed while walking; a dangling link is skipped (the loader fails on it, as on a missing library).
pub fn tree_mounts(root: &Path) -> io::Result<Vec<Mount>> {
    let mut mounts = vec![Mount {
        host: root.to_path_buf(),
        at: root.to_path_buf(),
        writable: false,
    }];
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                dirs.push(entry.path());
            } else if ft.is_symlink()
                && let Ok(target) = std::fs::canonicalize(entry.path())
            {
                mounts.push(Mount {
                    host: target.clone(),
                    at: target,
                    writable: false,
                });
            }
        }
    }
    Ok(mounts)
}

/// [`tree_mounts`] of each existing directory of `path` (an LD_LIBRARY_PATH value), and the RUNPATH closure of every ELF in them: a library the runtime dlopens from such a dir loads its own dependencies through its RUNPATH.
pub fn library_path_mounts(path: &OsStr) -> io::Result<Vec<Mount>> {
    let mut mounts = Vec::new();
    let mut elfs = Vec::new();
    for dir in std::env::split_paths(path).filter(|d| d.is_dir()) {
        mounts.extend(tree_mounts(&dir)?);
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let p = if entry.file_type()?.is_symlink() {
                std::fs::canonicalize(entry.path()).unwrap_or_else(|_| entry.path())
            } else {
                entry.path()
            };
            if p.is_file() && is_elf(&p) {
                elfs.push(p);
            }
        }
    }
    mounts.extend(runpath_mounts_of(&elfs)?);
    Ok(mounts)
}

/// Whether `path` starts with the ELF magic. A `.so` under an app's `lib/` without it is data the app reads itself (Unity's `libil2cpp.usym.so`), not a library anything links.
pub fn is_elf(path: &Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF"
}

/// What a sandbox is for: selects its namespaces, its filesystem view and its seccomp program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// An Android process ([`Spawn`]): its uid, the minimal root with the caller's mounts, Landlock-confined by the stub, registered with binderd.
    App,
    /// binderd itself ([`Broker::start`]): every namespace, no capabilities, a root holding only its executable's ELF closure, the [`seccomp::binderd_filter`] allow-list.
    BinderDaemon,
    /// The package installer ([`Broker::spawn_installer`], plan 4b): AOSP's package parse and native-code choice over the caller's package dir and one output dir.
    /// Its own uid ([`INSTALLER_UID`]), no network namespace, not registered with binderd (no binder), the caller's environment alone, the installer allow-list ([`seccomp`]).
    Installer,
    /// AOSP's adbd ([`Broker::spawn_adbd`], plan adbd S2): a user namespace mapped by the setuid helpers ([`adb`]) so its drop_privileges runs unpatched, the host's network (its listener is loopback by property), the app seccomp program, not registered with binderd (S3 gives its shell a binder door).
    Adb,
    /// A WebKit web process an app asked for ([`webspawn`]): built inside the app's mount namespace (bind sources are app paths) as a child of its pid namespace, the app's uid,
    /// no further user namespaces, its own network (loopback only), ipc, uts and session, no `/dev/socket`, `/.flatpak-info` (WebKit's route switch), Landlock over exactly its binds, the app seccomp program with INET refused whatever the app holds (`seccomp::profile_inet`).
    WebProcess,
}

impl Spawn {
    /// Whether the process holds `right` from its manifest (None holds none).
    fn has_right(&self, right: Right) -> bool {
        self.rights.as_deref().unwrap_or_default().contains(&right)
    }

    /// Whether the process may create AF_INET / AF_INET6 sockets: a non-app process may, an app when its manifest gives Net.
    fn inet(&self) -> bool {
        self.rights
            .as_deref()
            .is_none_or(|r| r.contains(&Right::Net))
    }
}

/// The uid and gid binderd runs as inside its user namespace: the overflow id (nobody), which owns nothing binderd could reach.
const BINDERD_ID: u32 = 65534;

/// The installer's appId (plan S10: a dedicated uid, since the package it installs has no uid yet). The first application uid, held back for the installer: package uids start above it.
pub const INSTALLER_UID: u32 = 10_000;

/// A started sandbox.
#[derive(Debug)]
pub struct Process {
    /// The launcher (bwrap or atl-sandbox), the broker's child.
    pub child: Child,
    /// The tag binderd reports as the calling pid.
    pub host_pid: i32,
    /// A pidfd of `host_pid` (pidfd_open(2)), opened at start while the sandbox runs: it names that process, never a later one reusing its pid, and turns readable when it exits.
    pub pidfd: OwnedFd,
}

impl Process {
    /// Whether the sandbox's init has exited, waiting up to `timeout` (`None`: no wait): its pidfd turns readable at exit (pidfd_open(2)).
    pub fn ended(&self, timeout: Option<std::time::Duration>) -> io::Result<bool> {
        let d = timeout.unwrap_or_default();
        let t = rustix::time::Timespec {
            tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(d.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&self.pidfd, PollFlags::IN)];
        Ok(poll(&mut fds, Some(&t))? > 0)
    }

    /// SIGKILL to the sandbox's init (pid 1 of its pid namespace, so every process in it dies with it) through its pidfd: a sandbox that already ended is left alone (ESRCH), and no other process can receive it.
    pub fn kill(&self) -> io::Result<()> {
        match pidfd_send_signal(&self.pidfd, Signal::KILL) {
            Err(rustix::io::Errno::SRCH) => Ok(()),
            r => r.map_err(io::Error::from),
        }
    }

    /// Stops the sandbox the Linux way: SIGTERM to its program (the init's one child; the init, pid 1 of its namespace, ignores a signal it has no handler for, and ends when its child does), then
    /// [`Process::kill`] once `grace` passes without the init ending. An ended sandbox is not signalled. Returns whether it ended within `grace` (false: killed).
    pub fn terminate(&self, grace: std::time::Duration) -> io::Result<bool> {
        if self.ended(None)? {
            return Ok(true);
        }
        // the init's one child, read while the init runs (pidfd not readable just above)
        let child = program_host_pid(self.host_pid)?;
        let pid =
            Pid::from_raw(child).ok_or_else(|| other(format!("{child}: not a process id")))?;
        kill_process(pid, Signal::TERM)?;
        if self.ended(Some(grace))? {
            return Ok(true);
        }
        self.kill()?;
        Ok(false)
    }
}

/// An entry of the host's `/` and how the sandbox shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootEntry {
    Dir(String),
    Symlink { name: String, target: PathBuf },
}

/// The host directories an app sandbox shows, read-only at their own paths: `usr` (libraries, binaries, `usr/share`) and `etc` (the loader's cache, locale and config files).
/// Nothing else of the host is shown: no `home` (the user's files), `run`, `var`, `opt`, `mnt`. `/tmp`, `/proc` and `/dev` are the sandbox's own.
/// A row is a grant: add one only with the gate that needs it.
pub const APP_ROOT_DIRS: &[&str] = &["usr", "etc"];

/// bwrap's argv limit: bubblewrap.c's "Exceeded maximum number of arguments", counted over bwrap's own arguments and the program's.
pub const BWRAP_MAX_ARGS: usize = 9000;

/// Where every app sandbox binds the stub that bwrap execs first (the broker's own path, not a host path).
pub const SANDBOX_STUB_AT: &str = "/.atl-sandbox-stub";

/// The host's `/` as an app sandbox shows it: the directories in [`APP_ROOT_DIRS`], and every symlink (`lib` -> `usr/lib`, ...) recreated as it is.
pub fn host_root() -> io::Result<Vec<RootEntry>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir("/")? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let ft = e.file_type()?;
        if ft.is_symlink() {
            v.push(RootEntry::Symlink {
                target: std::fs::read_link(e.path())?,
                name,
            });
        } else if ft.is_dir() && APP_ROOT_DIRS.contains(&name.as_str()) {
            v.push(RootEntry::Dir(name));
        }
    }
    v.sort_by(|a, b| key(a).cmp(key(b)));
    Ok(v)
}

fn key(e: &RootEntry) -> &str {
    match e {
        RootEntry::Dir(n) | RootEntry::Symlink { name: n, .. } => n,
    }
}

/// The desktop's variables an app process inherits (app_env::APP_ENV), as the broker has them.
fn host_env() -> Vec<(OsString, OsString)> {
    app_env::forwarded(|k| std::env::var_os(k))
}

/// Whether the host root's entry `name` is left out of `spawn`'s view: `/dev` and `/proc` are made fresh, and a mount or link at exactly its path replaces it (adb's /bin -> /system/bin); a mount below it is bound over it, after it.
fn covered(spawn: &Spawn, name: &str) -> bool {
    let at = Path::new("/").join(name);
    name == "dev"
        || name == "proc"
        || spawn.mounts.iter().any(|m| m.at == at)
        || spawn.links.iter().any(|l| l.at == at)
}

/// `spawn`'s view over `root`: the host's root entries it does not cover, its mounts, links, devices and property area.
fn bind_view(a: &mut bwrap::Args, spawn: &Spawn, root: &[RootEntry]) {
    for e in root.iter().filter(|e| !covered(spawn, key(e))) {
        match e {
            RootEntry::Dir(n) => {
                let p = format!("/{n}");
                a.ro_bind(&p, &p);
            }
            RootEntry::Symlink { name, target } => {
                a.symlink(target, format!("/{name}"));
            }
        }
    }
    for m in &spawn.mounts {
        a.mount(&m.host, &m.at, m.writable);
    }
    for l in &spawn.links {
        a.symlink(&l.target, &l.at);
    }
    for d in &spawn.devices {
        a.dev_bind(d, d);
    }
    if let Some(area) = &spawn.property_area {
        a.ro_bind(area, PROPERTY_AREA);
    }
}

/// The sandbox's bwrap arguments for `spawn` in `profile` over `root` (up to and including `--`), info on fd `info_fd`, the seccomp program on `seccomp_fd` when given, and the stub `stub` and the program bound read-only to be exec'd.
/// Returns the grants with them: every bind and fresh mount, which `stub_args` turns into the stub's Landlock rules, so no path is visible without one.
/// A root entry a mount covers (its first path component) is left out, as are `/dev` and `/proc`, which the sandbox gets fresh.
pub fn bwrap_args(
    spawn: &Spawn,
    profile: Profile,
    root: &[RootEntry],
    stub: &Path,
    info_fd: i32,
    seccomp_fd: Option<i32>,
) -> (Vec<OsString>, Vec<(Access, PathBuf)>) {
    let mut a = bwrap::Args::new();
    a.unshare_user();
    if profile == Profile::Adb {
        // the maps come from newuidmap/newgidmap (adb.rs), the ids with them; the caller adds --userns-block-fd
        for cap in adb::ADBD_CAPS {
            a.cap_add(cap);
        }
    } else {
        a.ids(spawn.uid);
    }
    a.unshare_pid()
        .die_with_parent()
        .info_fd(info_fd)
        .tmpfs("/")
        .dev("/dev")
        .grant(Access::Rw, "/dev");
    if profile != Profile::WebProcess {
        // init's /dev/socket (first_stage_init.cpp `mkdir("/dev/socket", 0755)`): the process's own liblog sink binds `logdw` there (atl-app-launcher logdw.rs); a web process is no Android process
        a.dir(SOCKET_DIR);
    }
    if !matches!(profile, Profile::WebProcess | Profile::Installer) {
        // a device's binderfs always has hwbinder; libhidl decides "no hwservicemanager" (NoHwServiceManager) only after access(/dev/hwbinder, R|W) succeeds and returns null without it
        // (ServiceManagement.cpp defaultServiceManager1_2), which getAllHalInstanceNames dereferences (keystore2's shared-secret negotiation). Nothing opens it: hwservicemanager is not installed.
        a.dev_bind(HOST_NULL, HWBINDER);
    }
    a.proc("/proc").grant(Access::Ro, "/proc");
    if profile != Profile::Installer {
        // the app's private /tmp; the installer writes nowhere but its output dir
        a.tmpfs("/tmp").grant(Access::Rw, "/tmp");
    }
    if profile == Profile::Installer {
        // no network: a namespace with loopback only; no controlling terminal
        a.unshare_net().new_session();
    }
    if profile == Profile::WebProcess {
        // flatpak-spawn --sandbox --no-network: loopback only; no user namespaces of its own (WebKit's own sandbox denies CLONE_NEWUSER too); nothing of the app's ipc, hostname or terminal
        a.disable_userns()
            .unshare_net()
            .unshare_ipc_uts_cgroup()
            .new_session();
    }
    if let Some(fd) = seccomp_fd {
        a.seccomp(fd);
    }
    bind_view(&mut a, spawn, root);
    // last: a directory mounted after these would shadow the files. The stub is exec'd by bwrap before it restricts itself, the program by the stub after: both read-only.
    // The stub sits at SANDBOX_STUB_AT, which no host mount can cover (its host path lies under build trees that other mounts show).
    a.ro_bind(stub, SANDBOX_STUB_AT);
    a.ro_bind(&spawn.program, &spawn.program);
    // the cwd defaults to `/`: the caller's directory is not necessarily shown in the sandbox
    a.chdir(spawn.cwd.as_deref().unwrap_or(Path::new("/")));
    let grants = a.grants().to_vec();
    (a.end(), grants)
}

/// binderd's plan ([`Profile::BinderDaemon`]): `files` (its executable's ELF closure, [`elf_closure`]) read-only at their own paths on an empty root (tmpfs at `stage`), Landlock over exactly those.
/// Its own user namespace as nobody (65534), every namespace but net (its admin socket is stdin), a new session, no capability, no /proc or /dev: its only fds are the admin socket, stderr, and the sockets it creates or receives.
fn binderd_plan(files: &[PathBuf], stage: &Path) -> io::Result<atl_specialize::Plan> {
    Ok(atl_specialize::Plan {
        uid: BINDERD_ID,
        id_map: atl_specialize::IdMap::Single,
        stage: stage.to_owned(),
        mounts: files
            .iter()
            .map(|f| atl_specialize::Mount {
                host: f.clone(),
                at: f.clone(),
                grant: atl_specialize::Grant::Ro,
            })
            .collect(),
        tmpfs: vec![],
        devpts: vec![],
        links: vec![],
        files: vec![],
        net: false,
        isolate: true,
        new_session: true,
        nested_userns: false,
        keep_caps: 0,
        proc: false,
        nice: false,
        landlock: true,
        seccomp: Some(seccomp::filter(Profile::BinderDaemon, true)?),
        cwd: None,
    })
}

/// The sandbox stub's argv after its path: each grant as `--ro` / `--rw` / `--device` PATH, then `-- program`. The stub restricts itself with Landlock to exactly those grants and execs `program`, which inherits the domain.
pub fn stub_args(grants: &[(Access, PathBuf)], program: &Path) -> Vec<OsString> {
    let mut v = Vec::with_capacity(grants.len() * 2 + 2);
    for (access, path) in grants {
        v.push(
            match access {
                Access::Ro => "--ro",
                Access::Rw => "--rw",
                Access::Dev => "--device",
            }
            .into(),
        );
        v.push(path.into());
    }
    v.push("--".into());
    v.push(program.into());
    v
}

/// Where a plan's fixed binds come from in the launching side's view: the broker's for an exec'd sandbox, the zygote's for its child.
pub(crate) struct Sources<'a> {
    /// The empty dir the new root's tmpfs is mounted on.
    pub stage: &'a Path,
    /// What `/dev/hwbinder` binds; None: no node (installer).
    pub hwbinder: Option<&'a Path>,
    /// The property area file; None: none bound.
    pub area: Option<&'a Path>,
}

/// The plan of `spawn` (its mounts completed) in `profile` ([`Profile::App`] or [`Profile::Installer`]) over `root`: the shared view ([`zygote::view`]), its own pid namespace and fresh /proc, the context file,
/// `seccomp` installed last, Landlock over exactly the plan's paths, no capabilities, no user namespaces below its own. App: the host's network (INTERNET is the seccomp rule's), init's `/dev/socket`, a private `/tmp`.
/// Installer: loopback only, a new session, no hwbinder node, no `/tmp` (it writes nowhere but its output dir).
fn plan_of(
    spawn: &Spawn,
    profile: Profile,
    root: &[RootEntry],
    src: &Sources<'_>,
    seccomp: Vec<u8>,
    nice: bool,
) -> atl_specialize::Plan {
    let installer = profile == Profile::Installer;
    let hwbinder = if installer { None } else { src.hwbinder };
    let (mounts, links) = zygote::view(spawn, root, hwbinder, src.area);
    // /dev a tmpfs of its own, as bwrap's `--dev`: the process lists it (gralloc reads /dev/dri for its nodes) and the bound nodes sit in it;
    // init's /dev/socket (first_stage_init.cpp `mkdir("/dev/socket", 0755)`): the process's own liblog sink binds `logdw` there (atl-app-launcher logdw.rs)
    let tmpfs: &[&str] = if installer {
        &["/dev", "/dev/shm", SOCKET_DIR]
    } else {
        &["/dev", "/tmp", "/dev/shm", SOCKET_DIR]
    };
    atl_specialize::Plan {
        uid: spawn.uid,
        id_map: atl_specialize::IdMap::Single,
        stage: src.stage.to_owned(),
        mounts,
        tmpfs: tmpfs.iter().map(PathBuf::from).collect(),
        devpts: vec!["/dev/pts".into()],
        links,
        files: vec![(
            atl_android_paths::SELINUX_CONTEXT.into(),
            format!("{}\n", spawn.context),
        )],
        net: !installer,
        isolate: false,
        new_session: installer,
        nested_userns: false,
        keep_caps: 0,
        proc: true,
        nice,
        landlock: true,
        seccomp: Some(seccomp),
        cwd: spawn.cwd.clone(),
    }
}

/// One row per manifest permission: what it gives the app process. `Net` is the only network row (AF_INET / AF_INET6 socket creation, seccomp.rs; the resolver configuration).
/// `RecordAudio` / `Camera` are not the broker's: atld's PipeWire permission manager grants the process's PipeWire client the audio / video sources (atl-platform-host-linux pipewire_context).
pub const PERMISSION_RIGHTS: &[(&str, Right)] = &[
    ("android.permission.INTERNET", Right::Net),
    ("android.permission.RECORD_AUDIO", Right::RecordAudio),
    ("android.permission.CAMERA", Right::Camera),
];

/// What a process's permissions give (PERMISSION_RIGHTS rows, in table order).
pub fn rights_of<S: AsRef<str>>(permissions: &[S]) -> Vec<Right> {
    PERMISSION_RIGHTS
        .iter()
        .filter(|(p, _)| permissions.iter().any(|g| g.as_ref() == *p))
        .map(|(_, r)| *r)
        .collect()
}

/// A right a manifest permission gives an app process beyond its mounts (see [`Spawn::rights`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Right {
    /// AF_INET / AF_INET6 socket creation (the seccomp INTERNET rule, seccomp.rs), and the host's resolver configuration (`resolver_view`).
    Net,
    /// The desktop's audio sources through the process's PipeWire security context (atld grants them).
    RecordAudio,
    /// The desktop's video sources through the process's PipeWire security context (atld grants them).
    Camera,
}

/// The files `program` needs to start: itself, its interpreter (PT_INTERP, at the path it names), and every DT_NEEDED library, transitively, found in the interpreter's canonical directory (the loader's default search path holds it; no other is consulted).
/// A library that is not there fails: a sandbox missing it would end binderd at start with only the loader's message.
pub fn elf_closure(program: &Path) -> io::Result<Vec<PathBuf>> {
    let (interp, mut needed) = elf_deps(program)?;
    let interp = interp.ok_or_else(|| other(format!("{}: no PT_INTERP", program.display())))?;
    let dir = std::fs::canonicalize(&interp)?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| other(format!("{}: no directory", interp.display())))?;
    let mut files = vec![program.to_path_buf(), interp];
    while let Some(name) = needed.pop() {
        let lib = dir.join(&name);
        if files.contains(&lib) {
            continue;
        }
        if !lib.is_file() {
            return Err(other(format!(
                "{}: {name} is not in {}",
                program.display(),
                dir.display()
            )));
        }
        needed.extend(elf_deps(&lib)?.1);
        files.push(lib);
    }
    Ok(files)
}

/// `path`'s PT_INTERP and DT_NEEDED names; 32- and 64-bit ELF (an arm32 game's libraries are ELFCLASS32).
pub fn elf_deps(path: &Path) -> io::Result<(Option<PathBuf>, Vec<String>)> {
    elf_deps_in(path, &std::fs::read(path)?)
}

/// [`elf_deps`] of an ELF image already in memory (a zip entry); `path` names it in errors.
pub fn elf_deps_in(path: &Path, data: &[u8]) -> io::Result<(Option<PathBuf>, Vec<String>)> {
    // e_ident[EI_CLASS] (EI_CLASS = 4) is ELFCLASS32 = 1 or ELFCLASS64 = 2 (ELF spec, e_ident layout)
    match data.get(4) {
        Some(1) => elf_deps_of::<object::elf::FileHeader32<object::Endianness>>(path, data),
        _ => elf_deps_of::<object::elf::FileHeader64<object::Endianness>>(path, data),
    }
}

fn elf_deps_of<Elf: object::read::elf::FileHeader<Endian = object::Endianness>>(
    path: &Path,
    data: &[u8],
) -> io::Result<(Option<PathBuf>, Vec<String>)> {
    use object::read::elf::{Dyn, ElfFile, ProgramHeader};
    let elf = ElfFile::<Elf>::parse(data).map_err(|e| other(format!("{}: {e}", path.display())))?;
    let endian = elf.endian();
    let bad = |e: object::Error| other(format!("{}: {e}", path.display()));
    let mut interp = None;
    for ph in elf.elf_program_headers() {
        if let Some(bytes) = ph.interpreter(endian, data).map_err(bad)? {
            interp = Some(PathBuf::from(OsStr::from_bytes(bytes)));
        }
    }
    let mut needed = Vec::new();
    let sections = elf.elf_section_table();
    if let Some((dynamic, link)) = sections.dynamic(endian, data).map_err(bad)? {
        let strings = sections.strings(endian, data, link).map_err(bad)?;
        for d in dynamic {
            if d.tag(endian) == object::elf::DT_NEEDED {
                let name = d.string(endian, strings).map_err(bad)?;
                needed.push(String::from_utf8_lossy(name).into_owned());
            }
        }
    }
    Ok((interp, needed))
}

/// `path`'s search entries for its own DT_NEEDED: DT_RUNPATH, or DT_RPATH when it has no RUNPATH.
fn elf_runpath(path: &Path) -> io::Result<Vec<String>> {
    use object::read::elf::{Dyn, ElfFile64};
    let data = std::fs::read(path)?;
    let elf = ElfFile64::<object::Endianness>::parse(&*data)
        .map_err(|e| other(format!("{}: {e}", path.display())))?;
    let endian = elf.endian();
    let bad = |e: object::Error| other(format!("{}: {e}", path.display()));
    let sections = elf.elf_section_table();
    let (mut runpath, mut rpath) = (Vec::new(), Vec::new());
    if let Some((dynamic, link)) = sections.dynamic(endian, &*data).map_err(bad)? {
        let strings = sections.strings(endian, &*data, link).map_err(bad)?;
        for d in dynamic {
            let tag = d.tag(endian);
            if tag == object::elf::DT_RUNPATH || tag == object::elf::DT_RPATH {
                let text =
                    String::from_utf8_lossy(d.string(endian, strings).map_err(bad)?).into_owned();
                let list = if tag == object::elf::DT_RUNPATH {
                    &mut runpath
                } else {
                    &mut rpath
                };
                list.extend(text.split(':').filter(|s| !s.is_empty()).map(str::to_owned));
            }
        }
    }
    Ok(if runpath.is_empty() { rpath } else { runpath })
}

/// The sysfs a process with DRM nodes `devices` (nodes, or dirs of them) reads, and no more: libdrm (drmGetDevice2, xf86drm.c) and the host GL driver's loader (Mesa's loader.c) resolve a node's `/sys/dev/char/<major>:<minor>` link into its device's dir under `/sys/devices` and read its `uevent`, PCI ids and `subsystem` link name there;
/// `/sys/class/drm/<node>` is the same link by name. Returns that device dir read-only at its own path, and the two links recreated as the host has them. Without them the host driver falls back to the render node alone, whose dumb buffers EACCES.
pub fn drm_sysfs(devices: &[PathBuf]) -> io::Result<(Vec<Mount>, Vec<Link>)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let mut nodes = Vec::new();
    for d in devices {
        if d.is_dir() {
            for e in std::fs::read_dir(d)? {
                nodes.push(e?.path());
            }
        } else {
            nodes.push(d.clone());
        }
    }
    let mut dirs = std::collections::BTreeSet::new();
    let mut links = Vec::new();
    for n in nodes {
        let meta = std::fs::metadata(&n)?;
        if !meta.file_type().is_char_device() {
            continue;
        }
        let rdev = meta.rdev();
        let by_id = PathBuf::from(format!(
            "/sys/dev/char/{}:{}",
            rustix::fs::major(rdev),
            rustix::fs::minor(rdev)
        ));
        let Ok(target) = std::fs::read_link(&by_id) else {
            continue;
        };
        let node_dir = std::fs::canonicalize(&by_id)?;
        // .../<device>/drm/<node>: the device's dir holds what libdrm reads; a node outside a drm/ dir is shown alone
        let dev_dir = match node_dir.parent() {
            Some(p) if p.file_name() == Some(OsStr::new("drm")) => {
                p.parent().unwrap_or(p).to_path_buf()
            }
            _ => node_dir.clone(),
        };
        dirs.insert(dev_dir);
        links.push(Link { target, at: by_id });
        if let Some(name) = node_dir.file_name() {
            let by_name = Path::new("/sys/class/drm").join(name);
            if let Ok(target) = std::fs::read_link(&by_name) {
                links.push(Link {
                    target,
                    at: by_name,
                });
            }
        }
    }
    // + each device's driver module state (`<device>/driver/module` -> /sys/module/<m>/initstate): NVIDIA's EGL declines its GPU without reading it (measured: laptop, nvidia 615.78, Wayland offload falls back to Mesa);
    // the file, not the module dir, whose parameters are none of a process's business
    let states: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|d| std::fs::canonicalize(d.join("driver/module")).ok())
        .map(|m| m.join("initstate"))
        .filter(|f| f.is_file())
        .collect();
    let mounts = dirs
        .into_iter()
        .chain(states)
        .map(|d| Mount {
            host: d.clone(),
            at: d,
            writable: false,
        })
        .collect();
    Ok((mounts, links))
}

/// The power-supply class dir AOSP's BatteryMonitor (healthd) scans: each entry is a link into its supply's device dir, whose `type`, `online`, `capacity`, `status` ... it reads.
pub const POWER_SUPPLY_SYSFS: &str = "/sys/class/power_supply";

/// Every per-supply attribute AOSP's BatteryMonitor reads (system/core healthd/BatteryMonitor.cpp, each `"%s/%s/<attr>"`; pin 7c348c9): the health HAL's whole view of a supply.
/// Not here, on purpose: `serial_number` (a stable hardware identifier no app may get; BatteryMonitor::getSerialNumber answers none anyway), `uevent` (repeats every attribute,
/// POWER_SUPPLY_SERIAL_NUMBER included), `manufacturer`, `model_name` and the rest -- unread by the HAL, so absent changes no answer.
pub const BATTERY_MONITOR_ATTRS: [&str; 28] = [
    "capacity",
    "capacity_level",
    "charge_counter",
    "charge_full",
    "charge_full_design",
    "charging_policy",
    "charging_state",
    "current_avg",
    "current_max",
    "current_now",
    "cycle_count",
    "first_usage_date",
    "health",
    "health_index",
    "health_status",
    "is_dock",
    "manufacturing_date",
    "online",
    "present",
    "scope",
    "state_of_health",
    "status",
    "technology",
    "temp",
    "time_to_full_now",
    "type",
    "voltage_max",
    "voltage_now",
];

/// The power-supply sysfs the health HAL reads, and no more of /sys: each `/sys/class/power_supply/<name>` link recreated as the host has it, and of the supply's device dir (the link's target)
/// only the [`BATTERY_MONITOR_ATTRS`] files it has, each read-only at its own path -- never the whole dir (its `serial_number` and `uevent` carry the battery's serial).
/// A host without supplies gives nothing (BatteryMonitor's no-battery answer). Given to the health HAL's sandbox only (atld `--health`).
pub fn power_supply_sysfs() -> io::Result<(Vec<Mount>, Vec<Link>)> {
    power_supply_view(Path::new(POWER_SUPPLY_SYSFS))
}

/// [`power_supply_sysfs`] of the class dir `class`.
fn power_supply_view(class: &Path) -> io::Result<(Vec<Mount>, Vec<Link>)> {
    let (mut mounts, mut links) = (Vec::new(), Vec::new());
    let entries = match std::fs::read_dir(class) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((mounts, links)),
        Err(e) => return Err(e),
    };
    for e in entries {
        let at = e?.path();
        let Ok(target) = std::fs::read_link(&at) else {
            continue;
        };
        let dir = std::fs::canonicalize(&at)?;
        for attr in BATTERY_MONITOR_ATTRS {
            let file = dir.join(attr);
            if file.is_file() {
                mounts.push(Mount {
                    host: file.clone(),
                    at: file,
                    writable: false,
                });
            }
        }
        links.push(Link { target, at });
    }
    Ok((mounts, links))
}

/// Read-only mounts of what `program`'s loader finds through RUNPATH: each object's own RUNPATH dirs ([`tree_mounts`]) and the DT_NEEDED libraries in them, followed in turn (a RUNPATH serves only the object that has it).
/// `$ORIGIN` is the object's directory. LD_LIBRARY_PATH's dirs are the caller's environment (its Spawn env); the default search path is the interpreter's directory ([`elf_closure`]).
pub fn runpath_mounts(program: &Path) -> io::Result<Vec<Mount>> {
    runpath_mounts_of(&[program.to_path_buf()])
}

/// [`runpath_mounts`] of each of `roots`, one set: what each loads through RUNPATH, transitively.
pub fn runpath_mounts_of(roots: &[PathBuf]) -> io::Result<Vec<Mount>> {
    let mut mounts = Vec::new();
    let mut dirs = std::collections::BTreeSet::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut queue = roots.to_vec();
    while let Some(obj) = queue.pop() {
        if !seen.insert(obj.clone()) {
            continue;
        }
        let origin = obj
            .parent()
            .unwrap_or(Path::new("/"))
            .to_string_lossy()
            .into_owned();
        // not a 64-bit ELF: not loadable by this sandbox's loader path, so nothing to follow
        let Ok((_, needed)) = elf_deps(&obj) else {
            continue;
        };
        for entry in elf_runpath(&obj)? {
            let dir = PathBuf::from(entry.replace("$ORIGIN", &origin));
            if !dir.is_dir() {
                continue;
            }
            if dirs.insert(dir.clone()) {
                mounts.extend(tree_mounts(&dir)?);
            }
            queue.extend(
                needed
                    .iter()
                    .map(|n| dir.join(n))
                    .filter(|lib| lib.is_file()),
            );
        }
    }
    Ok(mounts)
}

/// `child-pid` of bwrap's `--info-fd` JSON (`{"child-pid": N, ...}`, bwrap.c).
pub fn child_pid(info: &[u8]) -> Option<i32> {
    let v: serde_json::Value = serde_json::from_slice(info).ok()?;
    i32::try_from(v.get("child-pid")?.as_i64()?).ok()
}

/// The host pid of the program of the sandbox whose init is `host_pid`: the launcher's init (atl-sandbox's or bwrap's, pid 1) forks the program as its one child (pid 2).
/// Read from the kernel: the init's children (`/proc/<pid>/task/<pid>/children`).
pub fn program_host_pid(host_pid: i32) -> io::Result<i32> {
    let children = fs::read_to_string(format!("/proc/{host_pid}/task/{host_pid}/children"))?;
    match children.split_whitespace().collect::<Vec<_>>()[..] {
        [one] => one
            .parse()
            .map_err(|_| other(format!("sandbox {host_pid}: child {one:?} is not a pid"))),
        ref all => Err(other(format!(
            "sandbox {host_pid}: init has children {all:?}, want one"
        ))),
    }
}

/// The last pid of a `/proc/<pid>/status` `NSpid:` line: the pid in the process's own namespace (proc(5)).
fn innermost_pid(status: &str) -> Option<i32> {
    let line = status.lines().find_map(|l| l.strip_prefix("NSpid:"))?;
    line.split_whitespace().last()?.parse().ok()
}

/// The broker's side of binderd: its admin connection. Dropping it closes the connection, which ends binderd.
pub struct Broker {
    admin: OwnedFd,
    /// Held across a spawn: the fds made inheritable for it must not reach another spawn's child. Shared with the web-process channels' threads, whose starts inherit fds too.
    spawning: Arc<Mutex<()>>,
    /// Whether apps get the thread-priority rule of the app seccomp filter (seccomp.rs); off only for the `--no-app-seccomp` check. The INTERNET rules are on regardless.
    app_seccomp: bool,
    /// The sandbox stub every app process runs under (bwrap execs it, it restricts itself and execs the program).
    stub: PathBuf,
    /// atl-sandbox, the exec-time launcher ([`launch_sandbox`]): every process but binderd, adbd and web processes runs under it.
    sandbox: PathBuf,
    /// An empty dir of the broker's own each launch mounts its root on, inside its own mount namespace: launches never see each other's ([`Sources::stage`]).
    stage: PathBuf,
    /// The web-process channel's host side ([`Broker::with_webspawn`]); None: app sandboxes get no channel, no shim and no `/.flatpak-info`.
    webspawn: Option<WebSpawnHost>,
}

/// What [`webspawn`] takes from the host: atl-sandbox-join (host side), the `flatpak-spawn` shim (shown in every app sandbox at [`webspawn::SHIM_AT`]), and the PulseAudio-protocol socket
/// `share-sound` grants (atl_platform_host::app_access::pulse_socket; None = the host has none, the grant gives nothing and is counted so).
#[derive(Debug, Clone)]
pub struct WebSpawnHost {
    pub join: PathBuf,
    pub shim: PathBuf,
    pub pulse: Option<PathBuf>,
}

/// What a web-process channel's thread needs of the broker.
struct WebSpawner {
    web: WebSpawnHost,
    app_seccomp: bool,
    spawning: Arc<Mutex<()>>,
    /// The app's leaf's `cgroup.procs` (zygote route): each web process joins it, as it shares no pid namespace of the app's own to die with.
    cgroup: Option<OwnedFd>,
}

/// The pid and mount namespaces of the process `host_pid`, for atl-sandbox-join; the caller makes sure `host_pid` still names its process after the open.
/// Gives an app's pid and mount namespaces when a web process starts ([`Broker::serve_webspawn`]).
type AppNamespaces = Box<dyn Fn() -> io::Result<(OwnedFd, OwnedFd)> + Send>;

fn app_namespaces(host_pid: i32) -> io::Result<(OwnedFd, OwnedFd)> {
    let ns = |kind: &str| File::open(format!("/proc/{host_pid}/ns/{kind}")).map(OwnedFd::from);
    Ok((ns("pid")?, ns("mnt")?))
}

fn other(what: impl std::fmt::Display) -> io::Error {
    io::Error::other(what.to_string())
}

/// One bwrap run ([`launch`], [`run_bwrap`]): its arguments up to `--`, then the program; `env` its whole environment (bwrap adds PWD); `inherit` = the fds the child alone gets (cleared close-on-exec just before the spawn, closed right after it).
struct Launch<'a> {
    bwrap_args: Vec<OsString>,
    program: &'a Path,
    args: &'a [OsString],
    env: Vec<(OsString, OsString)>,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
}

/// A sandbox bwrap runs as the broker's child: [`run_bwrap`] with no stage, so the pid bwrap reports is a host pid, and its pidfd is opened at once (the init runs: it waits for its child).
fn launch(l: Launch<'_>, info_r: io::PipeReader, inherit: Vec<OwnedFd>) -> io::Result<Process> {
    let (mut child, host_pid) = run_bwrap(None, l, info_r, inherit)?;
    let opened = Pid::from_raw(host_pid)
        .ok_or_else(|| other(format!("{host_pid}: not a process id")))
        .and_then(|p| pidfd_open(p, PidfdFlags::empty()).map_err(io::Error::from));
    match opened {
        Ok(pidfd) => Ok(Process {
            child,
            host_pid,
            pidfd,
        }),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(other(format!("pidfd of sandbox {host_pid}: {e}")))
        }
    }
}

/// Runs `l`: bwrap itself, or `via` (a stage that runs bwrap for us: atl-sandbox-join and its options, up to its `--`). Returns the spawned child and the pid bwrap reports on `info_r`, which is
/// a pid of the pid namespace bwrap runs in: the host's without `via`; with atl-sandbox-join the app's, which no host call may take as a host pid (pidfd_open of it fails with ESRCH or names an
/// unrelated host process), so a staged run is never a [`Process`].
fn run_bwrap(
    via: Option<Vec<OsString>>,
    l: Launch<'_>,
    info_r: io::PipeReader,
    inherit: Vec<OwnedFd>,
) -> io::Result<(Child, i32)> {
    for fd in &inherit {
        fcntl_setfd(fd, FdFlags::empty())?;
    }
    // bwrap refuses an argv longer than this and then reports the program's exec as failed: say so here
    let argc = l.bwrap_args.len() + 1 + l.args.len();
    if argc > BWRAP_MAX_ARGS {
        return Err(other(format!(
            "{argc} arguments for bwrap, which accepts {BWRAP_MAX_ARGS} (bubblewrap.c): the sandbox shows too many paths"
        )));
    }
    // bwrap found through the broker's PATH: std resolves a bare name through the child's PATH when the child's environment sets one (adbd's is init's /system/bin:...)
    let bwrap = host_program(BWRAP)?;
    #[expect(
        clippy::disallowed_types,
        reason = "the one launcher of the runtime: every process atld starts is a bwrap run built here"
    )]
    let mut cmd = match via {
        Some(via) => {
            let (stage, opts) = via.split_first().ok_or_else(|| other("empty via"))?;
            let mut c = std::process::Command::new(stage);
            c.args(opts).arg(&bwrap);
            c
        }
        None => std::process::Command::new(&bwrap),
    };
    cmd.env_clear()
        .args(&l.bwrap_args)
        .arg(l.program)
        .args(l.args)
        .envs(l.env)
        .stdin(l.stdin)
        .stdout(l.stdout)
        .stderr(l.stderr);
    let child = cmd.spawn();
    drop(inherit);
    let mut child = child.map_err(|e| other(format!("starting {BWRAP}: {e}")))?;
    match read_info(info_r) {
        Ok(pid) => Ok((child, pid)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

/// One atl-sandbox run ([`launch_sandbox`]): the program, its arguments and whole environment (the launcher passes it on), its stdio.
struct SandboxLaunch<'a> {
    plan: &'a atl_specialize::Plan,
    program: &'a Path,
    args: &'a [OsString],
    env: Vec<(OsString, OsString)>,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
}

/// Runs `l` under atl-sandbox `sandbox` as the broker's child (atl_specialize::exec's shape: the reported init is a host pid, its pidfd opened at once). `inherit`: the fds the program alone gets, as [`run_bwrap`].
/// Single id maps only: the launcher writes its own (no `--block`; an external-map plan is refused by atl-sandbox).
fn launch_sandbox(
    sandbox: &Path,
    l: SandboxLaunch<'_>,
    inherit: Vec<OwnedFd>,
) -> io::Result<Process> {
    let plan = memfd_of(&serde_json::to_vec(l.plan).map_err(io::Error::other)?)?;
    let (info_r, info_w) = io::pipe()?;
    let own: [OsString; 4] = [
        "--plan".into(),
        plan.as_raw_fd().to_string().into(),
        "--info".into(),
        info_w.as_raw_fd().to_string().into(),
    ];
    let mut inherit = inherit;
    inherit.extend([plan, OwnedFd::from(info_w)]);
    for fd in &inherit {
        fcntl_setfd(fd, FdFlags::empty())?;
    }
    #[expect(
        clippy::disallowed_types,
        reason = "the broker's launcher of atl-sandbox: the sandbox is built in the child, from the plan"
    )]
    let child = std::process::Command::new(sandbox)
        .env_clear()
        .args(own)
        .arg("--")
        .arg(l.program)
        .args(l.args)
        .envs(l.env)
        .stdin(l.stdin)
        .stdout(l.stdout)
        .stderr(l.stderr)
        .spawn();
    drop(inherit);
    let mut child = child.map_err(|e| other(format!("starting {}: {e}", sandbox.display())))?;
    let started = (|| {
        let host_pid = read_info(info_r)?;
        let pid = Pid::from_raw(host_pid)
            .ok_or_else(|| other(format!("{host_pid}: not a process id")))?;
        let pidfd = pidfd_open(pid, PidfdFlags::empty())
            .map_err(|e| other(format!("pidfd of sandbox {host_pid}: {e}")))?;
        Ok::<_, io::Error>((host_pid, pidfd))
    })();
    match started {
        Ok((host_pid, pidfd)) => Ok(Process {
            child,
            host_pid,
            pidfd,
        }),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

/// `name`'s path in the broker's own PATH (the first directory holding it).
fn host_program(name: &str) -> io::Result<PathBuf> {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| other(format!("{name} is not in the broker's PATH")))
}

impl Broker {
    /// Starts binderd (`program`) on atl-sandbox `sandbox` in [`Profile::BinderDaemon`] ([`binderd_plan`]) with its admin connection on stdin and its stderr (counters) to `log`, and the broker over the other end of that connection.
    /// Dropping the Broker closes admin, which ends binderd; the returned process is the launcher, which exits with binderd's status.
    /// `stub` (atl-sandbox-stub) is only kept for adbd and the web process, which still launch through it (D2-5/D2-6). `stage`: the root's mount point, made here and kept empty (no bind source may lie under it).
    pub fn start(
        program: &Path,
        stub: &Path,
        sandbox: &Path,
        stage: &Path,
        log: File,
    ) -> io::Result<(Broker, Process)> {
        fs::create_dir_all(stage)?;
        let (admin, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let plan = binderd_plan(&elf_closure(program)?, stage)?;
        let process = launch_sandbox(
            sandbox,
            SandboxLaunch {
                plan: &plan,
                program,
                args: &[],
                // binderd reads no variable
                env: vec![],
                stdin: theirs.into(),
                stdout: Stdio::null(),
                stderr: log.into(),
            },
            vec![],
        )
        .map_err(|e| other(format!("starting binderd {}: {e}", program.display())))?;
        Ok((Broker::new(admin, stub, sandbox, stage), process))
    }

    /// The broker's own view as a plan's bind sources: host `/dev/null` behind `/dev/hwbinder`, the spawn's property area.
    fn sources<'a>(&'a self, spawn: &'a Spawn) -> Sources<'a> {
        Sources {
            stage: &self.stage,
            hwbinder: Some(Path::new(HOST_NULL)),
            area: spawn.property_area.as_deref(),
        }
    }

    /// Ends binderd the way its admin contract says (atl-binderd main: it exits on a closed admin connection and prints its counters), while threads still hold this Broker: shuts the
    /// connection down for both directions. Spawns after it fail.
    pub fn close_admin(&self) -> io::Result<()> {
        rustix::net::shutdown(&self.admin, rustix::net::Shutdown::Both).map_err(io::Error::from)
    }

    fn new(admin: OwnedFd, stub: &Path, sandbox: &Path, stage: &Path) -> Self {
        Broker {
            admin,
            spawning: Arc::new(Mutex::new(())),
            app_seccomp: true,
            stub: stub.to_path_buf(),
            sandbox: sandbox.to_path_buf(),
            stage: stage.to_path_buf(),
            webspawn: None,
        }
    }

    /// App sandboxes get the web-process channel ([`webspawn`]): the shim, `/.flatpak-info` and the channel together, never one without the others (with `/.flatpak-info` and a
    /// failing `flatpak-spawn` probe WebKit starts its web process unsandboxed: ProcessLauncherGLib's fallback branch).
    pub fn with_webspawn(mut self, web: WebSpawnHost) -> Self {
        self.webspawn = Some(web);
        self
    }

    /// Apps start without the thread-priority rule of the seccomp filter: the deliberate-failure check of that rule (atld `--no-app-seccomp`, test only). Their INTERNET rules stay.
    pub fn without_app_seccomp(mut self) -> Self {
        self.app_seccomp = false;
        self
    }

    /// Starts `spawn` under atl-sandbox ([`plan_of`], [`Profile::App`]) and registers its control connection with binderd once the launcher reports the init's host pid.
    pub fn spawn(&self, mut spawn: Spawn) -> io::Result<Process> {
        // a panic elsewhere leaves nothing half-done here: the guard only orders spawns
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        spawn.mounts.extend(self.web_mounts());
        complete_mounts(&mut spawn)?;
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let inet = spawn.inet();
        // the web-process channel's view of this app, before the spawn's fields move
        let view = self.web_view(&spawn, inet);
        // the app seccomp program with the thread-priority tiers (seccomp.rs NiceTiers): the launcher raises the soft RLIMIT_NICE to the hard one
        let seccomp = app_seccomp(Profile::App, inet, self.app_seccomp)?;
        let mut plan = plan_of(
            &spawn,
            Profile::App,
            &host_root()?,
            &self.sources(&spawn),
            seccomp,
            self.app_seccomp,
        );
        // the desktop's variables the sandbox reads (app_env::APP_ENV), then the spawn's own (later winning on a clash); nothing else of atld's environment
        let mut env = host_env();
        env.extend(spawn.env);
        env.push((CONTROL_ENV.into(), theirs.as_raw_fd().to_string().into()));
        let mut inherit: Vec<OwnedFd> = vec![theirs];
        // the web-process channel: the app's end, the shim on PATH, an empty /.flatpak-info
        let mut broker_end = None;
        if self.webspawn.is_some() {
            let (ours, app_end) = socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )?;
            plan.files
                .push((webspawn::FLATPAK_INFO.into(), String::new()));
            env.push(("PATH".into(), webspawn::APP_PATH.into()));
            env.push((
                webspawn::FD_ENV.into(),
                app_end.as_raw_fd().to_string().into(),
            ));
            inherit.push(app_end);
            broker_end = Some(ours);
        }
        let Process {
            child,
            host_pid,
            pidfd,
        } = launch_sandbox(
            &self.sandbox,
            SandboxLaunch {
                plan: &plan,
                program: &spawn.program,
                args: &spawn.args,
                env,
                stdin: spawn.stdin.map_or_else(Stdio::null, Stdio::from),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
            },
            inherit,
        )?;
        atl_binderd::server::register(
            self.admin.as_fd(),
            ours.as_fd(),
            &atl_binderd::server::Registration {
                uid: spawn.uid,
                host_pid,
                sandboxed: spawn.binder_pids == BinderPids::Sandbox,
                context_manager: spawn.context_manager,
                context: spawn.context,
            },
        )
        .map_err(|e| registration_error(host_pid, e))?;
        if let (Some(channel), Some(web)) = (broker_end, &self.webspawn) {
            // opened while the broker's own child holds the sandbox: no pid reuse can redirect a start
            let (pidns, mntns) = app_namespaces(host_pid)?;
            let ns: AppNamespaces = Box::new(move || Ok((pidns.try_clone()?, mntns.try_clone()?)));
            self.serve_webspawn(channel, view, host_pid, ns, None, web.clone())?;
        }
        Ok(Process {
            child,
            host_pid,
            pidfd,
        })
    }

    /// What every app view adds for the web-process channel: the shim, and share-sound's socket (the web sandbox is built from the app's view, so the app's view shows it too, at its own path,
    /// read-only as the PipeWire socket; connect needs no write to the mount). None without the channel.
    fn web_mounts(&self) -> Vec<Mount> {
        let Some(web) = &self.webspawn else {
            return vec![];
        };
        let mut v = vec![Mount {
            host: web.shim.clone(),
            at: webspawn::SHIM_AT.into(),
            writable: false,
        }];
        v.extend(web.pulse.iter().map(|p| Mount {
            host: p.clone(),
            at: p.clone(),
            writable: false,
        }));
        v
    }

    /// The web-process channel's view of the app `spawn` describes (its mounts completed).
    fn web_view(&self, spawn: &Spawn, inet: bool) -> webspawn::AppView {
        webspawn::AppView {
            uid: spawn.uid,
            context: spawn.context.clone(),
            devices: spawn.devices.clone(),
            writable: spawn
                .mounts
                .iter()
                .filter(|m| m.writable)
                .cloned()
                .collect(),
            pulse: self.webspawn.as_ref().and_then(|w| w.pulse.clone()),
            app_id: spawn.app_id.clone(),
            inet,
        }
    }

    /// Serves an app's web-process channel on a thread of its own until the app's end closes. `ns`: gives the app's pid and mount namespaces ([`app_namespaces`]) at each start, when the app runs its own code
    /// (a zygote child unshares its mount namespace after the zygote's reply); `cgroup`: the app's leaf's `cgroup.procs` ([`cgroup::AppGroup`]), which each web process joins; `label`: the app's host pid, for the thread's name.
    fn serve_webspawn(
        &self,
        channel: OwnedFd,
        app: webspawn::AppView,
        label: i32,
        ns: AppNamespaces,
        cgroup: Option<OwnedFd>,
        web: WebSpawnHost,
    ) -> io::Result<()> {
        let spawner = WebSpawner {
            web,
            app_seccomp: self.app_seccomp,
            spawning: Arc::clone(&self.spawning),
            cgroup,
        };
        std::thread::Builder::new()
            .name(format!("webspawn-{label}"))
            .spawn(move || {
                let _ = webspawn::serve(&channel, &app, |plan, fds| {
                    match ns()
                        .and_then(|(pidns, mntns)| spawner.start(&app, plan, &pidns, &mntns, fds))
                    {
                        Ok(pid) => webspawn::Reply::Started { pid },
                        Err(e) => webspawn::Reply::Failed {
                            message: e.to_string(),
                        },
                    }
                });
            })?;
        Ok(())
    }
}

impl WebSpawner {
    /// Starts `plan` for `app` in [`Profile::WebProcess`] through atl-sandbox-join (`pidns`, `mntns`: the app's): bwrap runs inside the app's mount namespace, so every path below is an app path.
    /// `fds`: WebKit's socket (kept at its number, which becomes the web process's argv[2]), stdout, stderr. Returns the pid bwrap reports, in the app's pid namespace.
    fn start(
        &self,
        app: &webspawn::AppView,
        plan: &webspawn::Plan,
        pidns: &OwnedFd,
        mntns: &OwnedFd,
        fds: [OwnedFd; 3],
    ) -> io::Result<i32> {
        let [socket, stdout, stderr] = fds;
        // the app's log, for the line naming a web sandbox that failed (below)
        let mut report = File::from(stderr.try_clone()?);
        let bwrap = host_program(BWRAP)?;
        // bwrap is exec'd inside the app's view, which shows the host's /usr and /etc only
        if !APP_ROOT_DIRS
            .iter()
            .any(|d| bwrap.starts_with(Path::new("/").join(d)))
        {
            return Err(other(format!(
                "{} is outside what an app sandbox shows",
                bwrap.display()
            )));
        }
        let mut spawn = Spawn {
            uid: app.uid,
            context_manager: false,
            binder_pids: BinderPids::Sandbox,
            context: app.context.clone(),
            mounts: plan
                .expose
                .iter()
                .cloned()
                .chain(plan.pulse.iter().map(|p| Mount {
                    host: p.clone(),
                    at: p.clone(),
                    writable: false,
                }))
                .collect(),
            links: vec![],
            devices: if plan.gpu {
                app.devices.clone()
            } else {
                vec![]
            },
            property_area: None,
            // the web process's grants stay as they were (no resolver view); its seccomp program refuses INET whatever the app holds (`seccomp::profile_inet`)
            rights: Some(vec![]),
            app_id: None,
            program: plan.program.clone(),
            args: vec![],
            env: plan.env.clone(),
            cwd: None,
            stdin: None,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        complete_mounts(&mut spawn)?;
        let (info_r, info_w) = io::pipe()?;
        let seccomp = Some(app_seccomp_memfd(
            Profile::WebProcess,
            app.inet,
            self.app_seccomp,
        )?);
        // the stub as the app's view shows it: its host path is not in that view
        let (mut bwrap_args, mut grants) = bwrap_args(
            &spawn,
            Profile::WebProcess,
            &host_root()?,
            Path::new(SANDBOX_STUB_AT),
            info_w.as_raw_fd(),
            seccomp.as_ref().map(AsRawFd::as_raw_fd),
        );
        let info = flatpak_info(&mut bwrap_args, &mut grants)?;
        // the namespace has loopback only; the seccomp program refuses INET (`seccomp::profile_inet`)
        let mut args = stub_args(&grants, &spawn.program);
        args.extend([
            OsString::from(&plan.identifier),
            socket.as_raw_fd().to_string().into(),
        ]);
        // per-start copies: launch clears close-on-exec on what it inherits and closes it after the spawn, and the channel keeps the originals
        let (pidns, mntns) = (pidns.try_clone()?, mntns.try_clone()?);
        let mut via = vec![
            self.web.join.clone().into_os_string(),
            "--pidns".into(),
            pidns.as_raw_fd().to_string().into(),
            "--mntns".into(),
            mntns.as_raw_fd().to_string().into(),
        ];
        let cgroup = self.cgroup.as_ref().map(OwnedFd::try_clone).transpose()?;
        if let Some(c) = &cgroup {
            via.extend(["--cgroup".into(), c.as_raw_fd().to_string().into()]);
        }
        via.push("--".into());
        let mut inherit: Vec<OwnedFd> = vec![socket, info_w.into(), pidns, mntns, info];
        inherit.extend(seccomp);
        inherit.extend(cgroup);
        let (mut child, app_pid) = run_bwrap(
            Some(via),
            Launch {
                bwrap_args,
                program: Path::new(SANDBOX_STUB_AT),
                args: &args,
                env: spawn.env,
                stdin: Stdio::null(),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
            },
            info_r,
            inherit,
        )?;
        // atl-sandbox-join waits for bwrap, which ends with the web process (its socket closed, or the app's pid namespace gone: killed, which bwrap reports as code 128 + signal).
        // A code 1..=127 is a failure: bwrap's own (1, after its line naming why, e.g. a bind it could not make), join's, or the web process's; WebKit then reports only that it got no
        // credentials, so this line ties the two together in the app's log.
        let identifier = plan.identifier.clone();
        std::thread::Builder::new()
            .name(format!("webproc-{app_pid}"))
            .spawn(move || {
                if let Ok(status) = child.wait()
                    && let Some(code) = status.code().filter(|c| (1..128).contains(c))
                {
                    let _ = io::Write::write_all(
                        &mut report,
                        format!("atl-broker: web process {identifier} (pid {app_pid}): its sandbox exited with code {code} (bwrap's or atl-sandbox-join's line above names why)\n").as_bytes(),
                    );
                }
            })?;
        Ok(app_pid)
    }
}

impl Broker {
    /// Starts the installer (plan 4b) in [`Profile::Installer`]: `spawn` runs as [`INSTALLER_UID`] and asks for nothing the profile does not give ([`installer_refusal`]).
    /// Its environment is `spawn.env` alone (no desktop variables, no app env), and it is not registered with binderd: an installer has no binder.
    pub fn spawn_installer(&self, mut spawn: Spawn) -> io::Result<Process> {
        if let Some(why) = installer_refusal(&spawn) {
            return Err(other(format!("installer spawn refused: {why}")));
        }
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        complete_mounts(&mut spawn)?;
        // the seccomp allow-list passes only AF_UNIX sockets (any other kills), and the namespace has no network anyway
        let plan = plan_of(
            &spawn,
            Profile::Installer,
            &host_root()?,
            &self.sources(&spawn),
            seccomp::filter(Profile::Installer, true)?,
            false,
        );
        launch_sandbox(
            &self.sandbox,
            SandboxLaunch {
                plan: &plan,
                program: &spawn.program,
                args: &spawn.args,
                env: spawn.env,
                stdin: spawn.stdin.map_or_else(Stdio::null, Stdio::from),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
            },
            vec![],
        )
    }
}

impl Broker {
    /// Starts adbd in [`Profile::Adb`]: bwrap blocks its first process until `maps` are written into the new user namespace ([`adb::write_maps`] on the reported pid), then runs the stub and adbd (its seccomp program allows INET: it listens on TCP) as namespace [`adb::AID_SHELL`] with [`adb::ADBD_CAPS`].
    /// `spawn.uid` must be AID_SHELL (the id the maps give the caller); its environment is `spawn.env` alone (init's, as adbd's on a device); no binderd registration. Maps that fail to write end the sandbox.
    pub fn spawn_adbd(&self, mut spawn: Spawn, maps: &adb::IdMaps) -> io::Result<Process> {
        if spawn.uid != adb::AID_SHELL || spawn.context_manager || !spawn.devices.is_empty() {
            return Err(other(
                "adbd spawn refused: uid must be AID_SHELL, no context manager, no devices",
            ));
        }
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        complete_mounts(&mut spawn)?;
        let (info_r, info_w) = io::pipe()?;
        let (block_r, mut block_w) = io::pipe()?;
        let seccomp = seccomp_memfd(Profile::Adb, true)?;
        let (mut bwrap_args, mut grants) = bwrap_args(
            &spawn,
            Profile::Adb,
            &host_root()?,
            &self.stub,
            info_w.as_raw_fd(),
            Some(seccomp.as_raw_fd()),
        );
        let context = context_file(&mut bwrap_args, &mut grants, &spawn.context)?;
        let mut block = bwrap::Args::new();
        block.userns_block_fd(block_r.as_raw_fd());
        bwrap_args.splice(0..0, block.options());
        let mut args = stub_args(&grants, &spawn.program);
        args.extend(spawn.args.iter().cloned());
        let process = launch(
            Launch {
                bwrap_args,
                program: Path::new(SANDBOX_STUB_AT),
                args: &args,
                env: spawn.env,
                stdin: spawn.stdin.map_or_else(Stdio::null, Stdio::from),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
            },
            info_r,
            vec![info_w.into(), block_r.into(), seccomp, context],
        )?;
        if let Err(e) = adb::write_maps(process.host_pid, maps) {
            let _ = process.kill();
            return Err(e);
        }
        // readable = maps written: bwrap's first process goes on
        block_w.write_all(b"1")?;
        Ok(process)
    }
}

/// Why [`Broker::spawn_installer`] refuses `spawn`: what the installer profile does not give (its uid, devices, rights, links, the context-manager role), else None.
fn installer_refusal(spawn: &Spawn) -> Option<&'static str> {
    if spawn.uid != INSTALLER_UID {
        Some("uid is not INSTALLER_UID")
    } else if !spawn.devices.is_empty() {
        Some("devices: the installer has no device nodes")
    } else if !spawn.rights.as_deref().unwrap_or_default().is_empty() {
        Some("rights: the installer has no manifest right, network included")
    } else if !spawn.links.is_empty() {
        Some("links: the installer's view is mounts only")
    } else if spawn.context_manager {
        Some("context manager: the installer has no binder")
    } else {
        None
    }
}

/// The CPU topology dir, shown read-only to every sandbox: Android lets every domain read it (sepolicy domain.te `r_dir_file(domain, sysfs_devices_system_cpu)`, isolated apps included).
/// bionic's sysconf(_SC_NPROCESSORS_CONF/ONLN) reads its `possible` / `online` and answers 1 without them (sysinfo.cpp), so an engine sizing its worker pool by them ran one worker.
pub const CPU_SYSFS: &str = "/sys/devices/system/cpu";

/// What every sandbox shows beyond its caller's mounts: its program's part ([`program_mounts`]), its own ([`complete_with`]) and, with INTERNET, the host's resolver configuration where /etc links it
/// out of the shown root ([`resolver_view`]), read at each spawn: the chain moves with the network (the zygote route's copy: zygote.rs `resolver_files`).
fn complete_mounts(spawn: &mut Spawn) -> io::Result<()> {
    let program = program_mounts(&spawn.program, &spawn.env)?;
    complete_with(spawn, &program)?;
    if spawn.has_right(Right::Net) {
        let (mounts, links) = resolver_view(Path::new(RESOLV_CONF))?;
        spawn.mounts.extend(mounts);
        spawn.links.extend(links);
    }
    Ok(())
}

/// What a sandbox shows for its program and environment alone, the same for every process started from them: the libraries its loader finds through RUNPATH, the CPU topology ([`CPU_SYSFS`]), the trees of its LD_LIBRARY_PATH.
fn program_mounts(program: &Path, env: &[(OsString, OsString)]) -> io::Result<Vec<Mount>> {
    let mut mounts = runpath_mounts(program)?;
    mounts.push(Mount {
        host: PathBuf::from(CPU_SYSFS),
        at: PathBuf::from(CPU_SYSFS),
        writable: false,
    });
    // a library the loader finds in LD_LIBRARY_PATH loads its own RUNPATH dirs too (library_path_mounts)
    for (k, v) in env {
        if k == "LD_LIBRARY_PATH" {
            mounts.extend(library_path_mounts(v)?);
        }
    }
    Ok(mounts)
}

/// `spawn`'s view over `program` (its [`program_mounts`]): with the sysfs of its DRM nodes.
/// A path the root already shows read-only at the same place, or one already mounted, is dropped.
fn complete_with(spawn: &mut Spawn, program: &[Mount]) -> io::Result<()> {
    spawn.mounts.extend_from_slice(program);
    // the sysfs of its DRM nodes only (drm_sysfs)
    let (sys_mounts, sys_links) = drm_sysfs(&spawn.devices)?;
    spawn.mounts.extend(sys_mounts);
    spawn.links.extend(sys_links);
    let mut seen = std::collections::BTreeSet::new();
    spawn.mounts.retain(|m| {
        let in_root = m.host == m.at
            && APP_ROOT_DIRS
                .iter()
                .any(|d| m.at.starts_with(Path::new("/").join(d)));
        !in_root && seen.insert((m.host.clone(), m.at.clone(), m.writable))
    });
    Ok(())
}

/// The resolver configuration glibc's stub resolver reads (resolv.h `_PATH_RESCONF`), which the guest's and ART's getaddrinfo reach through the host libc.
pub const RESOLV_CONF: &str = "/etc/resolv.conf";

/// What makes `path` resolve inside the sandbox as on the host when it is a symlink chain leaving the shown root (systemd-resolved: `-> /run/systemd/resolve/stub-resolv.conf`; WSL: `-> /mnt/wsl/resolv.conf`):
/// every hop outside [`APP_ROOT_DIRS`] that is a link becomes the same link, the final file a read-only mount at its own path. Each hop's parent is canonicalised, so a linked directory (`/var/run -> /run`) is followed too.
/// Nothing for a path the root already shows whole, and nothing when the chain dangles on the host or loops (more than 40 hops, the kernel's MAXSYMLINKS): the host has no resolver file then, and neither does the app.
fn resolver_view(path: &Path) -> io::Result<(Vec<Mount>, Vec<Link>)> {
    let shown = |p: &Path| {
        APP_ROOT_DIRS
            .iter()
            .any(|d| p.starts_with(Path::new("/").join(d)))
    };
    let mut mounts = Vec::new();
    let mut links = Vec::new();
    let mut hop = path.to_path_buf();
    for _ in 0..40 {
        let (Some(parent), Some(name)) = (hop.parent(), hop.file_name()) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let here = match fs::canonicalize(parent) {
            Ok(dir) => dir.join(name),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
            Err(e) => return Err(e),
        };
        let meta = match fs::symlink_metadata(&here) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
            Err(e) => return Err(e),
        };
        if !meta.file_type().is_symlink() {
            if !shown(&here) {
                mounts.push(Mount {
                    host: here.clone(),
                    at: here,
                    writable: false,
                });
            }
            return Ok((mounts, links));
        }
        let target = fs::read_link(&here)?;
        if !shown(&here) {
            links.push(Link {
                target: target.clone(),
                at: here.clone(),
            });
        }
        hop = here.parent().unwrap_or(Path::new("/")).join(target);
    }
    Ok((Vec::new(), Vec::new()))
}

/// A failed registration of `host_pid`: a closed admin connection (EPIPE / ECONNRESET on the SEQPACKET socket) means binderd has ended -- killed by its seccomp filter, crashed, or exited -- and its log says which.
fn registration_error(host_pid: i32, e: impl Into<io::Error>) -> io::Error {
    let e: io::Error = e.into();
    match e.kind() {
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => other(format!(
            "binderd ended (its admin connection is closed) before pid {host_pid} could register: see binderd's log; a SIGSYS end is its seccomp allow-list"
        )),
        _ => other(format!("registering pid {host_pid} with binderd: {e}")),
    }
}

/// An empty `/.flatpak-info` ([`webspawn::FLATPAK_INFO`]) from a memfd, spliced before the `--` closing `bwrap_args` and granted read-only; the memfd is the caller's to inherit.
/// Each sandbox gets its own: a web sandbox cannot bind the app's copy (bwrap's data file lives on a tmpfs detached with its old root: the bind fails ENOENT, measured).
fn flatpak_info(
    bwrap_args: &mut Vec<OsString>,
    grants: &mut Vec<(Access, PathBuf)>,
) -> io::Result<OwnedFd> {
    let info = memfd_create("atl-flatpak-info", MemfdFlags::CLOEXEC)?;
    let mut data = bwrap::Args::new();
    data.ro_bind_data(info.as_raw_fd(), webspawn::FLATPAK_INFO);
    grants.extend(data.grants().iter().cloned());
    let at = bwrap_args.len() - 1;
    bwrap_args.splice(at..at, data.options());
    Ok(info)
}

/// The sandbox's SELinux context file (`atl_android_paths::SELINUX_CONTEXT`, read by atl-selinux's getcon): `context` in a memfd, rewound, bound read-only by `--ro-bind-data` spliced before
/// bwrap's `--`, its grant added. Every Android process the broker starts gets one, as every process on a device has a context.
fn context_file(
    bwrap_args: &mut Vec<OsString>,
    grants: &mut Vec<(Access, PathBuf)>,
    context: &str,
) -> io::Result<OwnedFd> {
    let mut file = File::from(memfd_create("atl-selinux-context", MemfdFlags::CLOEXEC)?);
    writeln!(file, "{context}")?;
    file.rewind()?;
    let mut data = bwrap::Args::new();
    data.ro_bind_data(file.as_raw_fd(), atl_android_paths::SELINUX_CONTEXT);
    grants.extend(data.grants().iter().cloned());
    let at = bwrap_args.len() - 1;
    bwrap_args.splice(at..at, data.options());
    Ok(file.into())
}

/// `profile`'s seccomp program in a memfd, rewound: bwrap reads it from `--seccomp`. `app_inet`: the app holds INTERNET ([`seccomp::filter`] gives the process's right).
fn seccomp_memfd(profile: Profile, app_inet: bool) -> io::Result<OwnedFd> {
    memfd_of(&seccomp::filter(profile, app_inet)?)
}

/// An app profile's program: the full app program, or with `priority` off (`--no-app-seccomp`) the INTERNET rules alone ([`seccomp::inet_filter`]). `app_inet`: the app holds INTERNET.
fn app_seccomp(profile: Profile, app_inet: bool, priority: bool) -> io::Result<Vec<u8>> {
    if priority {
        seccomp::filter(profile, app_inet)
    } else {
        seccomp::inet_filter(profile, app_inet)
    }
}

/// [`app_seccomp`] in a memfd, rewound, for bwrap's `--seccomp`.
fn app_seccomp_memfd(profile: Profile, app_inet: bool, priority: bool) -> io::Result<OwnedFd> {
    memfd_of(&app_seccomp(profile, app_inet, priority)?)
}

/// The bytes in a memfd, rewound.
fn memfd_of(bytes: &[u8]) -> io::Result<OwnedFd> {
    let mut file = File::from(memfd_create("atl-seccomp", MemfdFlags::CLOEXEC)?);
    file.write_all(bytes)?;
    file.rewind()?;
    Ok(file.into())
}

/// Reads bwrap's info until it parses: bwrap writes it once the sandbox's first process exists; EOF before that = bwrap failed (its stderr is in the log).
fn read_info(mut f: io::PipeReader) -> io::Result<i32> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = f.read(&mut chunk)?;
        if n == 0 {
            return Err(other(format!(
                "the launcher ({BWRAP} or atl-sandbox) ended before reporting its child: {:?}",
                OsStr::from_bytes(&buf)
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pid) = child_pid(&buf) {
            return Ok(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_android_paths::{DATA, PROC_CPUINFO, SDCARD, SHARED_STORAGE, SYSTEM};

    /// `spawn`'s atl-sandbox plan in `profile` as the broker builds it, over `root`, seccomp program `[0; 8]`, nice on.
    fn plan_for(sp: &Spawn, profile: Profile, root: &[RootEntry]) -> atl_specialize::Plan {
        let src = Sources {
            stage: Path::new("/s"),
            hwbinder: Some(Path::new(HOST_NULL)),
            area: sp.property_area.as_deref(),
        };
        plan_of(sp, profile, root, &src, vec![0; 8], true)
    }

    /// A plan's binds as (sandbox path, grant), in mount order.
    fn binds(p: &atl_specialize::Plan) -> Vec<(String, atl_specialize::Grant)> {
        p.mounts
            .iter()
            .map(|m| (m.at.display().to_string(), m.grant))
            .collect()
    }

    /// A file mount over a /proc entry (atld's guest cpuinfo for a translated app) is a read-only bind beside a fresh procfs (atl_specialize's root mounts the procfs before every bind).
    #[test]
    fn proc_file_mount_beside_the_fresh_proc() {
        let mut sp = spawn();
        sp.mounts.push(Mount {
            host: "/r/cpuinfo.arm64".into(),
            at: PROC_CPUINFO.into(),
            writable: false,
        });
        let p = plan_for(&sp, Profile::App, &[]);
        assert!(p.proc);
        assert!(binds(&p).contains(&(PROC_CPUINFO.into(), atl_specialize::Grant::Ro)));
    }

    /// Spawn.links become the plan's links after `/dev`'s: the app's /sdcard -> the shared storage root.
    #[test]
    fn links_follow_the_dev_links() {
        let mut sp = spawn();
        sp.links.push(Link {
            target: SHARED_STORAGE.into(),
            at: SDCARD.into(),
        });
        let p = plan_for(&sp, Profile::App, &[]);
        assert_eq!(
            p.links.last(),
            Some(&(PathBuf::from(SDCARD), PathBuf::from(SHARED_STORAGE)))
        );
        assert!(
            p.links
                .contains(&("/dev/fd".into(), "/proc/self/fd".into()))
        );
    }

    fn spawn() -> Spawn {
        Spawn {
            uid: 10_123,
            context_manager: false,
            binder_pids: BinderPids::Sandbox,
            context: "u:r:untrusted_app:s0:c123,c256,c512,c768".into(),
            mounts: vec![
                Mount {
                    host: "/r/system".into(),
                    at: SYSTEM.into(),
                    writable: false,
                },
                Mount {
                    host: "/r/data".into(),
                    at: DATA.into(),
                    writable: true,
                },
            ],
            links: vec![],
            devices: vec!["/dev/dri".into()],
            property_area: Some("/r/properties".into()),
            rights: Some(vec![]),
            app_id: None,
            program: "/bin/true".into(),
            args: vec![],
            env: vec![],
            cwd: None,
            stdin: None,
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        }
    }

    fn s(a: &[OsString]) -> Vec<String> {
        a.iter().map(|x| x.to_string_lossy().into_owned()).collect()
    }

    /// Golden plan of Profile::App, written from the profile: bwrap's `--dev` nodes and the hwbinder node from host /dev/null; the root's dirs read-only, its symlinks recreated; the mounts, the device nodes,
    /// the area at bionic's path, the program read-only; fresh /proc, a private /tmp, /dev/shm and init's /dev/socket; the host's network, the context file, Landlock, no caps, no nested userns, cwd `/`.
    #[test]
    fn app_plan_shape() {
        use atl_specialize::Grant::{Device, Ro, Rw};
        // host_root's rows for this test: etc and usr (APP_ROOT_DIRS), lib -> usr/lib, sorted by name
        let root = vec![
            RootEntry::Dir("etc".into()),
            RootEntry::Symlink {
                name: "lib".into(),
                target: "usr/lib".into(),
            },
            RootEntry::Dir("usr".into()),
        ];
        let p = plan_for(&spawn(), Profile::App, &root);
        let want: Vec<(&str, atl_specialize::Grant)> = vec![
            ("/dev/null", Rw),
            ("/dev/zero", Rw),
            ("/dev/full", Rw),
            ("/dev/random", Rw),
            ("/dev/urandom", Rw),
            ("/dev/tty", Rw),
            (HWBINDER, Rw),
            ("/etc", Ro),
            ("/usr", Ro),
            (SYSTEM, Ro),
            (DATA, Rw),
            ("/dev/dri", Device),
            (PROPERTY_AREA, Ro),
            ("/bin/true", Ro),
        ];
        assert_eq!(
            binds(&p),
            want.iter()
                .map(|(a, g)| ((*a).to_owned(), *g))
                .collect::<Vec<_>>()
        );
        assert_eq!(p.mounts[6].host, Path::new(HOST_NULL));
        assert!(p.links.contains(&("/lib".into(), "usr/lib".into())));
        assert_eq!(
            p.tmpfs,
            [
                Path::new("/dev"),
                Path::new("/tmp"),
                Path::new("/dev/shm"),
                Path::new(SOCKET_DIR)
            ]
        );
        assert_eq!(p.devpts, [Path::new("/dev/pts")]);
        assert_eq!(
            p.files,
            [(
                PathBuf::from(atl_android_paths::SELINUX_CONTEXT),
                "u:r:untrusted_app:s0:c123,c256,c512,c768\n".to_owned()
            )]
        );
        assert_eq!((p.uid, p.stage.as_path()), (10_123, Path::new("/s")));
        assert!(p.proc && p.net && p.nice && p.landlock && p.seccomp.is_some());
        assert!(!p.isolate && !p.new_session && !p.nested_userns && p.keep_caps == 0);
        assert_eq!(p.cwd, None);
    }

    /// A mount below a root dir is bound over it, after it: the root dir stays bound (the covered check is exact-path only).
    #[test]
    fn nested_mount_keeps_the_root_dir() {
        let mut sp = spawn();
        sp.mounts.push(Mount {
            host: "/r/fonts".into(),
            at: "/usr/share/fonts".into(),
            writable: false,
        });
        let b = binds(&plan_for(
            &sp,
            Profile::App,
            &[RootEntry::Dir("usr".into())],
        ));
        let at = |p: &str| b.iter().position(|(a, _)| a == p);
        assert!(
            matches!((at("/usr"), at("/usr/share/fonts")), (Some(u), Some(f)) if u < f),
            "{b:?}"
        );
    }

    /// binderd's plan (Profile::BinderDaemon, plan F1.2 B.3), written from its spec: every namespace but net, its own user namespace as nobody (65534), its own session, no capabilities, no /proc or /dev;
    /// an empty root holding only the given files read-only at their paths; Landlock; the seccomp program (always: no unfiltered binderd).
    #[test]
    fn binderd_plan_shape() {
        let files: Vec<PathBuf> = vec!["/b/atl-binderd".into(), "/lib64/ld.so".into()];
        let p = binderd_plan(&files, Path::new("/s")).expect("plan");
        assert_eq!(
            (p.uid, p.id_map),
            (BINDERD_ID, atl_specialize::IdMap::Single)
        );
        assert!(p.isolate && p.new_session && p.landlock && p.seccomp.is_some());
        assert!(!p.net && !p.nested_userns && !p.proc && !p.nice && p.keep_caps == 0);
        assert!(
            p.cwd.is_none()
                && p.tmpfs.is_empty()
                && p.devpts.is_empty()
                && p.links.is_empty()
                && p.files.is_empty()
        );
        let mounts: Vec<_> = p
            .mounts
            .iter()
            .map(|m| (m.host.clone(), m.at.clone(), m.grant))
            .collect();
        let want: Vec<_> = files
            .iter()
            .map(|f| (f.clone(), f.clone(), atl_specialize::Grant::Ro))
            .collect();
        assert_eq!(mounts, want);
    }

    /// R7-4: a synthetic supply carrying a known serial in `serial_number` and `uevent` (as a host battery does): the HAL's view holds the link and only BatteryMonitor's attributes,
    /// file by file; no mounted path is a dir, none is the serial's file, no mounted content contains the serial.
    #[test]
    fn power_supply_view_withholds_the_serial() {
        const SERIAL: &str = "ATLSERIAL0123456";
        let dir = std::env::temp_dir().join(format!("atl-broker-psy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dev = dir.join("devices/BAT0/power_supply/BAT0");
        fs::create_dir_all(&dev).expect("device dir");
        fs::create_dir_all(dir.join("class")).expect("class dir");
        let dir = fs::canonicalize(&dir).expect("canonical test dir");
        let dev = dir.join("devices/BAT0/power_supply/BAT0");
        for (f, v) in [
            ("type", "Battery\n".to_owned()),
            ("capacity", "87\n".to_owned()),
            ("status", "Discharging\n".to_owned()),
            ("manufacturer", "ACME\n".to_owned()),
            ("model_name", "B1\n".to_owned()),
            ("serial_number", format!("{SERIAL}\n")),
            (
                "uevent",
                format!("POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_SERIAL_NUMBER={SERIAL}\n"),
            ),
        ] {
            fs::write(dev.join(f), v).expect("attr");
        }
        std::os::unix::fs::symlink("../devices/BAT0/power_supply/BAT0", dir.join("class/BAT0"))
            .expect("link");
        let (mounts, links) = power_supply_view(&dir.join("class")).expect("view");
        assert_eq!(
            links,
            [Link {
                target: "../devices/BAT0/power_supply/BAT0".into(),
                at: dir.join("class/BAT0")
            }]
        );
        let mut got: Vec<_> = mounts
            .iter()
            .map(|m| {
                m.at.strip_prefix(&dev)
                    .expect("under the device dir")
                    .to_owned()
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            [PathBuf::from("capacity"), "status".into(), "type".into()]
        );
        for m in &mounts {
            assert!(!m.writable && m.host == m.at && m.host.is_file(), "{m:?}");
            assert!(
                !fs::read_to_string(&m.host).expect("read").contains(SERIAL),
                "{m:?} carries the serial"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A chain leaving the root: each link outside it recreated as written, the file mounted read-only at its own path; a dangling chain and a file the root shows give nothing.
    #[test]
    fn resolver_view_follows_the_chain() {
        let dir = std::env::temp_dir().join(format!("atl-broker-resolv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).expect("test dir");
        let dir = fs::canonicalize(&dir).expect("canonical test dir");
        fs::write(dir.join("sub/c"), "nameserver 192.0.2.1\n").expect("file");
        std::os::unix::fs::symlink("b", dir.join("a")).expect("link a");
        std::os::unix::fs::symlink("sub/c", dir.join("b")).expect("link b");
        std::os::unix::fs::symlink("gone", dir.join("dangling")).expect("link");
        let (mounts, links) = resolver_view(&dir.join("a")).expect("view");
        assert_eq!(
            links,
            [
                Link {
                    target: "b".into(),
                    at: dir.join("a")
                },
                Link {
                    target: "sub/c".into(),
                    at: dir.join("b")
                }
            ]
        );
        assert_eq!(
            mounts,
            [Mount {
                host: dir.join("sub/c"),
                at: dir.join("sub/c"),
                writable: false
            }]
        );
        assert_eq!(
            resolver_view(&dir.join("dangling")).expect("view"),
            (vec![], vec![])
        );
        assert_eq!(
            resolver_view(Path::new("/etc/passwd")).expect("view"),
            (vec![], vec![])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Golden plan of Profile::Installer, written from its spec: the installer's uid, a network namespace of its own (loopback only), its own session, the seccomp program; no hwbinder node, no /tmp;
    /// then the root, the caller's mounts and the program as the app plan gives them. No devices, no property area here: the spawn gives none.
    #[test]
    fn installer_plan_shape() {
        use atl_specialize::Grant::{Ro, Rw};
        let mut sp = spawn();
        sp.uid = INSTALLER_UID;
        sp.devices.clear();
        sp.property_area = None;
        let p = plan_for(&sp, Profile::Installer, &[RootEntry::Dir("usr".into())]);
        let dev =
            ["null", "zero", "full", "random", "urandom", "tty"].map(|n| (format!("/dev/{n}"), Rw));
        let mut want: Vec<(String, atl_specialize::Grant)> = dev.into();
        want.extend(
            [("/usr", Ro), (SYSTEM, Ro), (DATA, Rw), ("/bin/true", Ro)]
                .map(|(a, g)| (a.to_owned(), g)),
        );
        assert_eq!(binds(&p), want);
        assert_eq!(
            p.tmpfs,
            [
                Path::new("/dev"),
                Path::new("/dev/shm"),
                Path::new(SOCKET_DIR)
            ]
        );
        assert_eq!(p.uid, INSTALLER_UID);
        assert!(p.proc && !p.net && p.new_session && p.landlock && p.seccomp.is_some());
    }

    /// The installer profile refuses what it does not give: another uid, a device, a manifest right, a link, the context-manager role. The spawn it accepts has none of them.
    #[test]
    fn installer_refuses_what_it_does_not_give() {
        let mut sp = spawn();
        assert!(
            installer_refusal(&sp).is_some(),
            "uid 10123 is not the installer's"
        );
        sp.uid = INSTALLER_UID;
        sp.devices.clear();
        sp.property_area = None;
        assert_eq!(installer_refusal(&sp), None);
        sp.devices.push("/dev/dri".into());
        assert!(installer_refusal(&sp).is_some());
        sp.devices.clear();
        sp.rights = Some(vec![Right::Net]);
        assert!(installer_refusal(&sp).is_some());
        sp.rights = None;
        sp.links.push(Link {
            target: "/x".into(),
            at: "/y".into(),
        });
        assert!(installer_refusal(&sp).is_some());
        sp.links.clear();
        sp.context_manager = true;
        assert!(installer_refusal(&sp).is_some());
    }

    /// The stub's argv: each grant as its flag and path, then `--` and the program (atl-sandbox-stub's usage line).
    #[test]
    fn stub_argv() {
        let grants: Vec<(Access, PathBuf)> = vec![
            (Access::Ro, "/b/atl-binderd".into()),
            (Access::Rw, "/rw/x".into()),
            (Access::Dev, "/dev/dri".into()),
        ];
        assert_eq!(
            s(&stub_args(&grants, Path::new("/b/atl-binderd"))).join(" "),
            "--ro /b/atl-binderd --rw /rw/x --device /dev/dri -- /b/atl-binderd"
        );
        // INTERNET is one table row; no permission gives no right
        assert_eq!(
            rights_of(&["android.permission.INTERNET"]),
            vec![Right::Net]
        );
        assert!(rights_of::<&str>(&[]).is_empty());
    }

    /// The closure of this test binary (dynamically linked like binderd): itself first, then the interpreter its PT_INTERP names, and glibc's libc.so.6 (every glibc program needs it) from the interpreter's directory.
    #[test]
    fn closure_holds_loader_and_libc() {
        let exe = std::env::current_exe().unwrap();
        let files = elf_closure(&exe).unwrap();
        assert_eq!(files[0], exe);
        let interp = &files[1];
        assert!(interp.is_absolute() && interp.is_file(), "{interp:?}");
        let dir = std::fs::canonicalize(interp).unwrap();
        let libc = dir.parent().unwrap().join("libc.so.6");
        assert!(files.contains(&libc), "{files:?}");
        // a library missing from that directory fails instead of yielding a sandbox binderd cannot start in
        assert!(elf_closure(Path::new("/nonexistent")).is_err());
    }

    #[test]
    fn nspid() {
        // proc(5): host pid first, the process's own namespace last
        assert_eq!(
            innermost_pid("Name:\tapp_process\nPid:\t1113415\nNSpid:\t1113415\t2\nNSpgid:\t1\n"),
            Some(2)
        );
        assert_eq!(innermost_pid("NSpid:\t77\n"), Some(77));
        assert_eq!(innermost_pid("Pid:\t77\n"), None);
    }

    #[test]
    fn info_fd() {
        // bwrap.c writes `{\n    "child-pid": N` and, with --unshare-user / --unshare-pid, namespace ids after it
        assert_eq!(
            child_pid(b"{\n    \"child-pid\": 4242,\n    \"cgroup-namespace\": 1\n}\n"),
            Some(4242)
        );
        assert_eq!(child_pid(b"{\n    \"child-pid\": 42"), None);
        assert_eq!(child_pid(b"{}"), None);
    }
}
