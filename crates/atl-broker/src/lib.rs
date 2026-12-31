// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-broker: the one launcher of sandboxed processes (plan Q5), binderd included: [`Broker::start`] runs it in [`Profile::BinderDaemon`] and holds its admin connection; every [`Broker::spawn`] gets its binderd control connection, registered tagged {uid, host pid}.
//! Every sandbox is an atl-sandbox launch (atl_specialize::exec) of a plan built here ([`plan_of`]): a user namespace mapping the process's uid and gid, a pid namespace, a minimal root ([`APP_ROOT_DIRS`] read-only, a private `/tmp`),
//! the caller's mounts over it (`/system`, `/data`, ...), a fresh `/dev` holding the property area at bionic's default path, Landlock over exactly those paths, the profile's [`seccomp`] program last.
//!
//! Tag pid: the host pid atl-sandbox reports on its info fd (`child-pid`), the namespace's first process (pid 1, the init), which the broker owns: killing it ends the sandbox.
//! Spawns are serialised by a lock in [`Broker`]: the control, info and plan fds are made inheritable just before the spawn and closed right after it, and a concurrent spawn would inherit them.
//! [`control`] is how the system services ask atld (which owns the broker) to start and kill processes; [`webspawn`] is the one thing an app may ask for (a WebKit web process).
#![forbid(unsafe_code)]

pub mod adb;
pub mod app_env;
pub mod ca_trust;
mod cgroup;
pub use atl_specialize::{ChildExit, Landlock};
pub use cgroup::{AppGroup, LeafLimits};
pub mod control;
mod door;
pub use door::DOOR;
pub mod gpu;
pub mod installer_end;
mod seccomp;
pub mod webspawn;
mod zygote;
pub use zygote::{AppProcess, AppSpawn, Zygote, ZygoteSpawn};

pub use seccomp::{
    NiceTiers, THREAD_PRIORITY_BACKGROUND, death as seccomp_death, deaths as seccomp_deaths,
    filter as seccomp_filter, granted_nice, inet_filter as seccomp_inet_filter,
    newer as seccomp_newer,
};

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use rustix::process::{Pid, Signal, kill_process, pidfd_send_signal};

/// libbinder's driver-fd variable (atl-binder-driver `CONTROL_ENV`).
pub const CONTROL_ENV: &str = "ATL_BINDER_FD";
/// Android's socket directory in every sandbox; liblog's logd socket lives in it (`/dev/socket/logdw`, logd_writer.cpp).
const SOCKET_DIR: &str = "/dev/socket";
/// The hwbinder device node every Android process sees, and the host node standing in for it (read/write, no binder ioctls).
const HWBINDER: &str = "/dev/hwbinder";
const HOST_NULL: &str = "/dev/null";

/// One bind mount into the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host: PathBuf,
    /// Absolute path inside the sandbox.
    pub at: PathBuf,
    pub writable: bool,
}

/// A symbolic link in the sandbox: `at` links to `target`.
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
    /// The host dir holding every installed package's code, shown at [`atl_android_paths::DATA_APP`] ([`atl_specialize::Grant::Search`]): what is put into it later shows too. The mounts may cover entries of it.
    pub code_view: Option<PathBuf>,
    pub mounts: Vec<Mount>,
    /// Symbolic links made after the mounts: the app's `/sdcard`.
    pub links: Vec<Link>,
    /// Host device nodes (or directories of them) the process may open, at the same path in the sandbox, whose `/dev` is otherwise a fresh minimal one (the graphics allocator's `/dev/dri`).
    pub devices: Vec<PathBuf>,
    /// The property area file, mounted read-only at [`atl_android_paths::PROPERTY_AREA`].
    pub property_area: Option<PathBuf>,
    /// What the app's manifest permissions give ([`rights_of`]). Some: an app process; [`Right::Net`] lets it create AF_INET / AF_INET6 sockets (seccomp) and mounts the host's resolver configuration.
    /// None: not an app (a system service, the shell uid, adbd, a probe run by hand). No manifest means no Landlock grants; AOSP's netd gives such a uid INTERNET by default, so its sockets are not refused.
    pub rights: Option<Vec<Right>>,
    /// The app's desktop identity (`atl.<package>`, atl_platform_types::app_id) the host gives the web processes it spawns for this process ([`webspawn::AppView::app_id`]); None: a process of no package.
    pub app_id: Option<String>,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// The working directory inside the sandbox; None = `/`, as an Android app process has: the broker's own cwd is no app's business, and ART's non-zygote native-bridge init makes `./code_cache` (runtime.cc `PreInitializeNativeBridge(".")`), which landed in the caller's checkout.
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
    /// An Android process ([`Spawn`]): its uid, the minimal root with the caller's mounts, Landlock over exactly them, registered with binderd.
    App,
    /// binderd itself ([`Broker::start`]): every namespace, no capabilities, a root holding only its executable's ELF closure, the [`seccomp::binderd_filter`] allow-list.
    BinderDaemon,
    /// The package installer ([`Broker::spawn_installer`], plan 4b): AOSP's package parse and native-code choice over the caller's package dir and one output dir.
    /// Its own uid ([`INSTALLER_UID`]), no network namespace, not registered with binderd (no binder), the caller's environment alone, the installer allow-list ([`seccomp`]).
    Installer,
    /// The dexopt helper ([`Broker::spawn_dexopt`]): atl-artd and the ART programs it starts, over one package's code and profile dirs. As [`Profile::Installer`] (uid, namespaces, plan), with its own allow-list.
    Dexopt,
    /// AOSP's adbd ([`Broker::spawn_adbd`], plan adbd S2): a user namespace mapped by the setuid helpers ([`adb`]) so its drop_privileges runs unpatched, the host's network (its listener is loopback by property), the app seccomp program, not registered with binderd itself: its shell processes register through the binder door ([`door`]).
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
    /// The launcher (atl-sandbox), the broker's child.
    pub child: Child,
    /// The tag binderd reports as the calling pid.
    pub host_pid: i32,
    /// A pidfd of `host_pid` (pidfd_open(2)), opened by the launcher, its parent, before it could reap it ([`start_sandbox`]): it names that process, never a later one reusing its pid, also
    /// when the program ended before the spawn returned, and turns readable when it exits.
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

    /// How the sandbox ended, waiting up to `grace` for it to: its launcher's exit status as [`atl_specialize::exec::describe_exit`] names it (a refused Landlock layer, a failed setup step, a program's signal), or the signal that ended the launcher itself.
    /// Reaps the launcher. `None`: still running after `grace`.
    pub fn end_cause(&mut self, grace: std::time::Duration) -> io::Result<Option<String>> {
        use std::os::unix::process::ExitStatusExt as _;
        if !self.ended(Some(grace))? {
            return Ok(None);
        }
        let status = self.child.wait()?;
        Ok(Some(match (status.code(), status.signal()) {
            (Some(code), _) => atl_specialize::exec::describe_exit(code),
            (None, Some(signal)) => format!("its launcher died of signal {signal}"),
            (None, None) => status.to_string(),
        }))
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

/// The nice of an app's web processes: the normal 0 while a page covers the app's window, where hard limit `h` lets a process come back from the background (kernel `can_nice`); else the background.
fn web_nice(covers: bool, h: u64) -> i32 {
    // nice 0 needs RLIMIT_NICE 20 - 0
    if covers && h >= 20 {
        0
    } else {
        THREAD_PRIORITY_BACKGROUND
    }
}

/// The pid of `pidfd`'s process in this /proc's namespace (proc_pid_fdinfo(5) `Pid:`); -1 once it was reaped.
fn pidfd_pid(pidfd: &OwnedFd) -> io::Result<i32> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:")?.trim().parse().ok())
        .ok_or_else(|| other("fdinfo of a pidfd without its pid"))
}

/// Whether the pidfd's process ends within `d`.
fn ends_within(pidfd: &OwnedFd, d: std::time::Duration) -> io::Result<bool> {
    let t = rustix::time::Timespec {
        tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(d.subsec_nanos()),
    };
    let mut fds = [PollFd::new(pidfd, PollFlags::IN)];
    Ok(poll(&mut fds, Some(&t))? > 0)
}

/// Waits for the sandbox init `init` to fork its program and returns the program's pid here. An error once the init ends first.
fn await_program(init: &OwnedFd) -> io::Result<i32> {
    let host = pidfd_pid(init)?;
    loop {
        // no event for another process's fork: look again shortly, the init's end waking at once
        match program_host_pid(host) {
            Ok(program) => return Ok(program),
            Err(e) if ends_within(init, std::time::Duration::from_millis(1))? => return Err(e),
            Err(_) => {}
        }
    }
}

/// A running web process: the process groups of its launcher and of its program (which starts its own session), alive while its init is.
struct WebProcess {
    launcher: i32,
    program: i32,
    init: OwnedFd,
}

impl WebProcess {
    /// Every thread of both groups to `nice`. The launcher's group first: a program not yet in its own session is still in it.
    fn renice(&self, nice: i32) {
        // 0 needs the target's soft RLIMIT_NICE at 20, and a program not yet confined still has atld's soft limit: raise it here, so a report landing between fork and confine holds
        if nice == 0 {
            let h = Some(granted_nice());
            for pid in [self.launcher, self.program] {
                let limit = rustix::process::Rlimit {
                    current: h,
                    maximum: h,
                };
                let _ = rustix::process::prlimit(
                    Pid::from_raw(pid),
                    rustix::process::Resource::Nice,
                    limit,
                );
            }
        }
        for group in [self.launcher, self.program] {
            // a group that ended, or a host that refuses, leaves the process as it was
            let _ = rustix::process::setpriority_pgrp(Pid::from_raw(group), nice);
        }
    }
}

/// One app's web-process channel, on its thread.
struct WebChannel {
    spawner: WebSpawner,
    app: webspawn::AppView,
    ns: AppNamespaces,
    /// The app's last report: a web process started while it holds starts at its value.
    covers: bool,
    live: Vec<WebProcess>,
}

impl WebChannel {
    fn prune(&mut self) {
        self.live
            .retain(|w| !ends_within(&w.init, std::time::Duration::ZERO).unwrap_or(true));
    }
}

impl webspawn::Handler for WebChannel {
    fn start(&mut self, plan: &webspawn::Plan, fds: [OwnedFd; 3]) -> webspawn::Reply {
        self.prune();
        let started = (self.ns)()
            .and_then(|(pidns, mntns)| self.spawner.start(&self.app, plan, &pidns, &mntns, fds));
        match started {
            Ok((pid, web)) => {
                // None: the sandbox ended before its program was seen; its waiter names the failure
                if let Some(web) = web {
                    web.renice(web_nice(self.covers, granted_nice()));
                    self.live.push(web);
                }
                webspawn::Reply::Started { pid }
            }
            Err(e) => webspawn::Reply::Failed {
                message: e.to_string(),
            },
        }
    }

    fn covers(&mut self, covers: bool) {
        self.covers = covers;
        self.prune();
        let nice = web_nice(covers, granted_nice());
        for web in &self.live {
            web.renice(nice);
        }
    }
}

/// binderd's plan ([`Profile::BinderDaemon`]): `files` (its executable's ELF closure, [`elf_closure`]) read-only at their own paths on an empty root (tmpfs at `stage`), Landlock over exactly those.
/// Its own user namespace as nobody (65534), every namespace but net (its admin socket is stdin), a new session, no capability, no /proc or /dev: its only fds are the admin socket, stderr, and the sockets it creates or receives.
fn binderd_plan(
    files: &[PathBuf],
    stage: &Path,
    landlock: atl_specialize::Landlock,
) -> io::Result<atl_specialize::Plan> {
    // every frame's transactions cross binderd: the frame chain's tier, for the process's life (one daemon serves every app)
    let birth_nice = atl_thread_tier::Tier::FrameChain.nice_for(atl_thread_tier::granted());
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
        nice: birth_nice.is_some(),
        birth_nice,
        landlock,
        seccomp: Some(seccomp::filter(Profile::BinderDaemon, true)?),
        cwd: None,
    })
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

const PASSWD: &str = "/etc/passwd";

/// An app process's `/etc/passwd`, in place of the host's accounts: its own entry as bionic's getpwuid answers for an app uid (grp_pwd.cpp app_id_to_passwd, print_app_name_from_uid: `u<user>_a<n>` / `_i<n>`, home `/data`, `/bin/sh`); None below the app ids.
/// Host libraries resolve the home through it, HOME being unset as on a device (init clears its environment): p11-kit fails its whole module load without one, so an Arch GnuTLS holds no CA roots and every HTTPS load fails.
fn app_passwd(uid: u32) -> Option<String> {
    // android_filesystem_config.h
    const AID_USER_OFFSET: u32 = 100_000;
    const AID_APP_START: u32 = 10_000;
    const AID_ISOLATED_START: u32 = 90_000;
    let (user, app) = (uid / AID_USER_OFFSET, uid % AID_USER_OFFSET);
    let (kind, n) = if app >= AID_ISOLATED_START {
        ('i', app - AID_ISOLATED_START)
    } else {
        ('a', app.checked_sub(AID_APP_START)?)
    };
    let home = atl_android_paths::DATA;
    Some(format!("u{user}_{kind}{n}:x:{uid}:{uid}::{home}:/bin/sh\n"))
}

/// The plan of `spawn` (its mounts completed) in `profile` ([`Profile::App`], [`Profile::Installer`], [`Profile::Dexopt`], [`Profile::WebProcess`]) over `root`: the shared view ([`zygote::view`]), its own pid namespace and fresh /proc,
/// `seccomp` installed last, Landlock over exactly the plan's paths, no capabilities, no user namespaces below its own. App: the context file, the host's network (INTERNET is the seccomp rule's),
/// init's `/dev/socket`, a private `/tmp`; an app uid in any profile: its own `/etc/passwd` ([`app_passwd`]). Installer and dexopt: the context file, loopback only, a new session, no hwbinder node, no `/tmp` (they write nowhere but their output dirs).
/// Web process (flatpak-spawn `--sandbox --no-network`): no Android process, so no context file, `/dev/socket` or hwbinder; `/.flatpak-info` (WebKit's route switch, [`webspawn::FLATPAK_INFO`]),
/// loopback only, its own ipc, uts and cgroup namespaces and session, a private `/tmp`.
fn plan_of(
    spawn: &Spawn,
    profile: Profile,
    root: &[RootEntry],
    src: &Sources<'_>,
    seccomp: Vec<u8>,
    nice: bool,
    landlock: atl_specialize::Landlock,
) -> atl_specialize::Plan {
    let installer = matches!(profile, Profile::Installer | Profile::Dexopt);
    let web = profile == Profile::WebProcess;
    // a device's binderfs always has hwbinder; libhidl decides "no hwservicemanager" (NoHwServiceManager) only after access(/dev/hwbinder, R|W) succeeds and returns null without it
    // (ServiceManagement.cpp defaultServiceManager1_2), which getAllHalInstanceNames dereferences (keystore2's shared-secret negotiation). Nothing opens it: hwservicemanager is not installed.
    let hwbinder = if installer || web { None } else { src.hwbinder };
    let (mounts, links) = zygote::view(spawn, root, hwbinder, src.area);
    // /dev a tmpfs of its own, as the `--dev` layout: the process lists it (gralloc reads /dev/dri for its nodes) and the bound nodes sit in it;
    // init's /dev/socket (first_stage_init.cpp `mkdir("/dev/socket", 0755)`): the process's own liblog sink binds `logdw` there (atl-app-launcher logdw.rs)
    let tmpfs: &[&str] = if installer {
        &["/dev", "/dev/shm", SOCKET_DIR]
    } else if web {
        &["/dev", "/tmp", "/dev/shm"]
    } else {
        &["/dev", "/tmp", "/dev/shm", SOCKET_DIR]
    };
    let file = if web {
        (webspawn::FLATPAK_INFO.into(), String::new())
    } else {
        (
            atl_android_paths::SELINUX_CONTEXT.into(),
            format!("{}\n", spawn.context),
        )
    };
    let mut files = vec![file];
    files.extend(app_passwd(spawn.uid).map(|line| (PathBuf::from(PASSWD), line)));
    atl_specialize::Plan {
        uid: spawn.uid,
        id_map: atl_specialize::IdMap::Single,
        stage: src.stage.to_owned(),
        mounts,
        tmpfs: tmpfs.iter().map(PathBuf::from).collect(),
        devpts: vec!["/dev/pts".into()],
        links,
        files,
        net: !installer && !web,
        isolate: web,
        new_session: installer || web,
        nested_userns: false,
        keep_caps: 0,
        proc: true,
        nice,
        // none, web processes included: theirs changes while they run, set from outside ([`WebProcess::renice`])
        birth_nice: None,
        landlock,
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
    /// AF_INET / AF_INET6 socket creation (the seccomp INTERNET rule, seccomp.rs), and the host's resolver configuration (`chain_view`).
    Net,
    /// The desktop's audio sources through the process's PipeWire security context (atld grants them).
    RecordAudio,
    /// The desktop's video sources through the process's PipeWire security context (atld grants them).
    Camera,
}

/// The files `program` needs to start: itself, its interpreter (PT_INTERP, at the path it names), and every DT_NEEDED library, transitively, found in the loader's own system search path (`loader_dirs`; no other is consulted).
/// A library that is not there fails: a sandbox missing it would end binderd at start with only the loader's message.
pub fn elf_closure(program: &Path) -> io::Result<Vec<PathBuf>> {
    let (interp, mut needed) = elf_deps(program)?;
    let interp = interp.ok_or_else(|| other(format!("{}: no PT_INTERP", program.display())))?;
    let dirs = loader_dirs(&interp)?;
    let mut files = vec![program.to_path_buf(), interp.clone()];
    while let Some(name) = needed.pop() {
        // glibc: a NEEDED naming the loader is the loader (libc.so.6 lists its own ld.so)
        if interp.file_name() == Some(OsStr::new(&name)) {
            continue;
        }
        let Some(lib) = find_in(&dirs, &name) else {
            return Err(lib_not_found(program, &name, &dirs));
        };
        if files.contains(&lib) {
            continue;
        }
        needed.extend(elf_deps(&lib)?.1);
        files.push(lib);
    }
    Ok(files)
}

/// The first of `dirs` holding a file `name`.
fn find_in(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())
}

fn lib_not_found(program: &Path, name: &str, dirs: &[PathBuf]) -> io::Error {
    let dirs: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
    other(format!(
        "{}: {name} is not in {}",
        program.display(),
        dirs.join(", ")
    ))
}

/// The loader's default search path: the system dirs of `interp --help` (glibc >= 2.33), cached per interpreter.
/// Runs `interp`, not a read: `elf_closure` inputs must be trusted binaries.
fn loader_dirs(interp: &Path) -> io::Result<Vec<PathBuf>> {
    static CACHE: Mutex<std::collections::BTreeMap<PathBuf, Vec<PathBuf>>> =
        Mutex::new(std::collections::BTreeMap::new());
    let cached = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(interp)
        .cloned();
    if let Some(dirs) = cached {
        return Ok(dirs);
    }
    // the host's own loader, --help only: unsandboxed by design (env cleared, LC_ALL=C; no app starts)
    let out = runtime_command(
        interp,
        vec!["--help".into()],
        vec![("LC_ALL".into(), "C".into())],
    )
    .output()
    .map_err(|e| other(format!("{}: --help: {e}", interp.display())))?;
    let dirs = match parse_system_search_path(&String::from_utf8_lossy(&out.stdout)) {
        Some(dirs) if out.status.success() => dirs,
        _ => {
            return Err(other(format!(
                "{}: --help: no system search path",
                interp.display()
            )));
        }
    };
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(interp.to_path_buf(), dirs.clone());
    Ok(dirs)
}

/// The `(system search path)` dirs under a loader's "Shared library search path:" heading, up to its blank line.
fn parse_system_search_path(help: &str) -> Option<Vec<PathBuf>> {
    let dirs: Vec<PathBuf> = help
        .lines()
        .skip_while(|l| *l != "Shared library search path:")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.trim_start().strip_suffix(" (system search path)"))
        .map(PathBuf::from)
        .collect();
    (!dirs.is_empty()).then_some(dirs)
}

/// What the loader reads from one ELF file's headers ([`elf_info`]).
#[derive(Debug, Default, PartialEq, Eq)]
struct ElfInfo {
    /// PT_INTERP.
    interp: Option<PathBuf>,
    /// DT_NEEDED names, in order.
    needed: Vec<String>,
    /// The search entries for the object's own DT_NEEDED: DT_RUNPATH, or DT_RPATH when it has no RUNPATH.
    runpath: Vec<String>,
    /// ELFCLASS64. The sandbox's loader path follows 64-bit objects only.
    elf64: bool,
}

/// `path`'s PT_INTERP and DT_NEEDED names; 32- and 64-bit ELF (an arm32 game's libraries are ELFCLASS32).
pub fn elf_deps(path: &Path) -> io::Result<(Option<PathBuf>, Vec<String>)> {
    let info = elf_info(path)?;
    Ok((info.interp, info.needed))
}

/// [`elf_deps`] of an ELF image already in memory (a zip entry); `path` names it in errors.
pub fn elf_deps_in(path: &Path, data: &[u8]) -> io::Result<(Option<PathBuf>, Vec<String>)> {
    let info = elf_info_of(path, data)?;
    Ok((info.interp, info.needed))
}

/// `path`'s [`ElfInfo`], read through a [`object::read::ReadCache`]: the header tables and strings only, not the whole file (libLLVM is 137 MB).
fn elf_info(path: &Path) -> io::Result<ElfInfo> {
    let cache = object::read::ReadCache::new(File::open(path)?);
    elf_info_of(path, &cache)
}

/// The [`ElfInfo`] of `data`, 32- or 64-bit by e_ident[EI_CLASS] (EI_CLASS = 4: ELFCLASS32 = 1, ELFCLASS64 = 2; ELF spec).
/// `path` names the image in errors.
fn elf_info_of<'data, R: object::ReadRef<'data>>(path: &Path, data: R) -> io::Result<ElfInfo> {
    let class = data
        .read_bytes_at(4, 1)
        .ok()
        .and_then(|b| b.first().copied());
    let elf64 = class != Some(1);
    let mut info = if elf64 {
        elf_info_class::<object::elf::FileHeader64<object::Endianness>, R>(path, data)?
    } else {
        elf_info_class::<object::elf::FileHeader32<object::Endianness>, R>(path, data)?
    };
    info.elf64 = elf64;
    Ok(info)
}

fn elf_info_class<'data, Elf, R>(path: &Path, data: R) -> io::Result<ElfInfo>
where
    Elf: object::read::elf::FileHeader<Endian = object::Endianness>,
    R: object::ReadRef<'data>,
{
    use object::read::elf::{Dyn, ElfFile, ProgramHeader};
    let elf =
        ElfFile::<Elf, R>::parse(data).map_err(|e| other(format!("{}: {e}", path.display())))?;
    let endian = elf.endian();
    let bad = |e: object::Error| other(format!("{}: {e}", path.display()));
    let mut info = ElfInfo::default();
    for ph in elf.elf_program_headers() {
        if let Some(bytes) = ph.interpreter(endian, data).map_err(bad)? {
            info.interp = Some(PathBuf::from(OsStr::from_bytes(bytes)));
        }
    }
    let sections = elf.elf_section_table();
    if let Some((dynamic, link)) = sections.dynamic(endian, data).map_err(bad)? {
        let strings = sections.strings(endian, data, link).map_err(bad)?;
        let (mut runpath, mut rpath) = (Vec::new(), Vec::new());
        for d in dynamic {
            let tag = d.tag(endian);
            if tag == object::elf::DT_NEEDED {
                let name = d.string(endian, strings).map_err(bad)?;
                info.needed.push(String::from_utf8_lossy(name).into_owned());
            } else if tag == object::elf::DT_RUNPATH || tag == object::elf::DT_RPATH {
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
        info.runpath = if runpath.is_empty() { rpath } else { runpath };
    }
    Ok(info)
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
/// `$ORIGIN` is the object's directory. LD_LIBRARY_PATH's dirs are the caller's environment (its Spawn env); the default search path is the loader's own (`loader_dirs`, used by [`elf_closure`]).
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
        // one parse for the object's DT_NEEDED and its search entries; not a 64-bit ELF or not an ELF: not loadable by this sandbox's loader path, so nothing to follow
        let Ok(info) = elf_info(&obj) else {
            continue;
        };
        if !info.elf64 {
            continue;
        }
        let origin = obj
            .parent()
            .unwrap_or(Path::new("/"))
            .to_string_lossy()
            .into_owned();
        for entry in &info.runpath {
            let dir = PathBuf::from(entry.replace("$ORIGIN", &origin));
            if !dir.is_dir() {
                continue;
            }
            if dirs.insert(dir.clone()) {
                mounts.extend(tree_mounts(&dir)?);
            }
            queue.extend(
                info.needed
                    .iter()
                    .map(|n| dir.join(n))
                    .filter(|lib| lib.is_file()),
            );
        }
    }
    Ok(mounts)
}

/// `child-pid` of an atl-sandbox info line (`{"child-pid": N}`, which may carry more keys).
pub fn child_pid(info: &[u8]) -> Option<i32> {
    let v: serde_json::Value = serde_json::from_slice(info).ok()?;
    i32::try_from(v.get("child-pid")?.as_i64()?).ok()
}

/// The host pid of the program of the sandbox whose init is `host_pid`: atl-sandbox's init (pid 1) forks the program as its one child (pid 2).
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
    admin: Arc<door::Admin>,
    /// Held across a spawn: the fds made inheritable for it must not reach another spawn's child. Shared with the web-process channels' threads, whose starts inherit fds too.
    spawning: Arc<Mutex<()>>,
    /// Whether apps get the thread-priority rule of the app seccomp filter (seccomp.rs); off only for the `--no-app-seccomp` check. The INTERNET rules are on regardless.
    app_seccomp: bool,
    /// The Landlock layer of every sandbox but the zygote's (atld `--landlock`).
    landlock: atl_specialize::Landlock,
    /// atl-sandbox, the exec-time launcher ([`launch_sandbox`]): every process but the zygote's children runs under it, web processes joined to their app's ([`WebSpawner::start`]).
    sandbox: PathBuf,
    /// An empty dir of the broker's own each launch mounts its root on, inside its own mount namespace: launches never see each other's ([`Sources::stage`]).
    stage: PathBuf,
    /// The web-process channel's host side ([`Broker::with_webspawn`]); None: app sandboxes get no channel, no shim and no `/.flatpak-info`.
    webspawn: Option<WebSpawnHost>,
    /// Web processes start with a loose plan: user namespaces below their own and the host's network ([`Broker::with_loose_web_processes`], the webview gate's break only).
    loose_web: bool,
}

/// What [`webspawn`] takes from the host: the `flatpak-spawn` shim (shown in every app sandbox at [`webspawn::SHIM_AT`]), and the PulseAudio-protocol socket
/// `share-sound` grants (atl_platform_host::app_access::pulse_socket; None = the host has none, the grant gives nothing and is counted so).
#[derive(Debug, Clone)]
pub struct WebSpawnHost {
    pub shim: PathBuf,
    pub pulse: Option<PathBuf>,
}

/// What a web-process channel's thread needs of the broker.
struct WebSpawner {
    sandbox: PathBuf,
    app_seccomp: bool,
    landlock: atl_specialize::Landlock,
    loose: bool,
    spawning: Arc<Mutex<()>>,
    /// The app's leaf's `cgroup.procs` (zygote route): each web process joins it, as it shares no pid namespace of the app's own to die with.
    cgroup: Option<OwnedFd>,
}

/// The pid and mount namespaces of the process `host_pid`, for atl-sandbox's `--join-pid` / `--join-mnt`; the caller makes sure `host_pid` still names its process after the open.
/// Gives an app's pid and mount namespaces when a web process starts ([`Broker::serve_webspawn`]).
type AppNamespaces = Box<dyn Fn() -> io::Result<(OwnedFd, OwnedFd)> + Send>;

fn app_namespaces(host_pid: i32) -> io::Result<(OwnedFd, OwnedFd)> {
    let ns = |kind: &str| File::open(format!("/proc/{host_pid}/ns/{kind}")).map(OwnedFd::from);
    Ok((ns("pid")?, ns("mnt")?))
}

fn other(what: impl std::fmt::Display) -> io::Error {
    io::Error::other(what.to_string())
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
    /// A process group of the launcher's own, to renice it as one (web processes); else the broker's, whose terminal's Ctrl-C reaches it.
    own_group: bool,
}

/// Runs `l` under atl-sandbox `sandbox` as the broker's child (atl_specialize::exec's shape: the reported init is a host pid, its pidfd sent along by the launcher).
/// `inherit`: the fds the program alone gets (cleared close-on-exec just before the spawn, closed right after it).
/// `maps`: an [`atl_specialize::IdMap::External`] plan's; the launcher gets `--block`, reports `{"unshared": true}`, and goes on once they are written on its pid ([`adb::write_maps`]).
fn launch_sandbox(
    sandbox: &Path,
    l: SandboxLaunch<'_>,
    inherit: Vec<OwnedFd>,
    maps: Option<&adb::IdMaps>,
) -> io::Result<Process> {
    let (child, host_pid, pidfd) = start_sandbox(sandbox, l, inherit, vec![], maps)?;
    Ok(Process {
        child,
        host_pid,
        pidfd,
    })
}

/// The broker's one spawn point (plan Q5, F1.2): atl-sandbox and the loader probe start their child from this command.
/// `env` replaces the whole environment; the caller sets stdio, then spawns or runs it.
#[expect(
    clippy::disallowed_types,
    reason = "the broker's one spawn point (plan Q5, F1.2): atl-sandbox launches and the loader probe"
)]
fn runtime_command(
    program: &Path,
    argv: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_clear().args(argv).envs(env);
    cmd
}

/// Spawns atl-sandbox `sandbox` running `l` and returns it with the pid its info record reports and the pidfd it carries: the init's, in the pid namespace the launcher forks it in (the broker's,
/// or a joined one's). The launcher, the init's parent, opens that pidfd before it can reap the init, so it names the init even when the program has already ended.
/// `flags`: descriptor flags beyond the plan's and the info's (`--join-*`), each fd inherited by the launcher; `inherit` and `maps` as [`launch_sandbox`].
fn start_sandbox(
    sandbox: &Path,
    l: SandboxLaunch<'_>,
    inherit: Vec<OwnedFd>,
    flags: Vec<(&str, OwnedFd)>,
    maps: Option<&adb::IdMaps>,
) -> io::Result<(Child, i32, OwnedFd)> {
    let plan = memfd_of(&serde_json::to_vec(l.plan).map_err(io::Error::other)?)?;
    let (info_r, info_w) = socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let mut own: Vec<OsString> = vec![
        "--plan".into(),
        plan.as_raw_fd().to_string().into(),
        "--info".into(),
        info_w.as_raw_fd().to_string().into(),
    ];
    let mut inherit = inherit;
    for (flag, fd) in flags {
        own.extend([flag.into(), fd.as_raw_fd().to_string().into()]);
        inherit.push(fd);
    }
    let block_w = match maps {
        Some(_) => {
            let (block_r, block_w) = io::pipe()?;
            own.extend(["--block".into(), block_r.as_raw_fd().to_string().into()]);
            inherit.push(block_r.into());
            Some(block_w)
        }
        None => None,
    };
    inherit.extend([plan, info_w]);
    for fd in &inherit {
        fcntl_setfd(fd, FdFlags::empty())?;
    }
    own.extend(["--".into(), l.program.as_os_str().to_owned()]);
    own.extend_from_slice(l.args);
    let mut command = runtime_command(sandbox, own, l.env);
    if l.own_group {
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    let child = command
        .stdin(l.stdin)
        .stdout(l.stdout)
        .stderr(l.stderr)
        .spawn();
    drop(inherit);
    let mut child = child.map_err(|e| other(format!("starting {}: {e}", sandbox.display())))?;
    let started = (|| {
        if let (Some(maps), Some(mut block_w)) = (maps, block_w) {
            let (line, _) = info_record(&info_r)?;
            if !line.contains("\"unshared\"") {
                return Err(other(format!(
                    "atl-sandbox: {line:?}, want the unshared line"
                )));
            }
            let h = i32::try_from(child.id()).map_err(io::Error::other)?;
            adb::write_maps(h, maps)?;
            // a byte = maps written: the launcher goes on
            block_w.write_all(b"1")?;
        }
        let (line, fds) = info_record(&info_r)?;
        let pid = child_pid(line.as_bytes())
            .ok_or_else(|| other(format!("atl-sandbox info {line:?}")))?;
        let [pidfd] = <[OwnedFd; 1]>::try_from(fds).map_err(|fds| {
            other(format!(
                "atl-sandbox info {line:?}: {} descriptors, want the init's pidfd",
                fds.len()
            ))
        })?;
        Ok((pid, pidfd))
    })();
    match started {
        Ok((pid, pidfd)) => Ok((child, pid, pidfd)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

impl Broker {
    /// Starts binderd (`program`) on atl-sandbox `sandbox` in [`Profile::BinderDaemon`] ([`binderd_plan`]) with its admin connection on stdin and its stderr (counters) to `log`, and the broker over the other end of that connection.
    /// Dropping the Broker closes admin, which ends binderd; the returned process is the launcher, which exits with binderd's status.
    /// `stage`: the root's mount point, made here and kept empty (no bind source may lie under it). `landlock`: the Landlock layer of binderd and every later sandbox but the zygote's.
    pub fn start(
        program: &Path,
        sandbox: &Path,
        stage: &Path,
        log: File,
        landlock: atl_specialize::Landlock,
    ) -> io::Result<(Broker, Process)> {
        fs::create_dir_all(stage)?;
        let (admin, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let plan = binderd_plan(&elf_closure(program)?, stage, landlock)?;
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
                own_group: false,
            },
            vec![],
            None,
        )
        .map_err(|e| other(format!("starting binderd {}: {e}", program.display())))?;
        Ok((Broker::new(admin, sandbox, stage, landlock), process))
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
        self.admin.shutdown()
    }

    fn new(
        admin: OwnedFd,
        sandbox: &Path,
        stage: &Path,
        landlock: atl_specialize::Landlock,
    ) -> Self {
        Broker {
            admin: Arc::new(door::Admin::new(admin)),
            spawning: Arc::new(Mutex::new(())),
            app_seccomp: true,
            landlock,
            sandbox: sandbox.to_path_buf(),
            stage: stage.to_path_buf(),
            webspawn: None,
            loose_web: false,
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

    /// Web processes start with user namespaces below their own and the host's network: the deliberate-failure check of the web sandbox's confinement rows (atld `--loose-web-process`, test only).
    pub fn with_loose_web_processes(mut self) -> Self {
        self.loose_web = true;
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
            self.landlock,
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
                own_group: false,
            },
            inherit,
            None,
        )?;
        self.admin
            .register(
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
        if let (Some(channel), Some(_)) = (broker_end, &self.webspawn) {
            // opened while the broker's own child holds the sandbox: no pid reuse can redirect a start
            let (pidns, mntns) = app_namespaces(host_pid)?;
            let ns: AppNamespaces = Box::new(move || Ok((pidns.try_clone()?, mntns.try_clone()?)));
            self.serve_webspawn(channel, view, host_pid, ns, None)?;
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
    ) -> io::Result<()> {
        let view = app.clone();
        let mut web = WebChannel {
            spawner: WebSpawner {
                sandbox: self.sandbox.clone(),
                app_seccomp: self.app_seccomp,
                landlock: self.landlock,
                loose: self.loose_web,
                spawning: Arc::clone(&self.spawning),
                cgroup,
            },
            app,
            ns,
            covers: false,
            live: vec![],
        };
        std::thread::Builder::new()
            .name(format!("webspawn-{label}"))
            .spawn(move || {
                let _ = webspawn::serve(&channel, &view, &mut web);
            })?;
        Ok(())
    }
}

impl WebSpawner {
    /// Starts `plan` for `app` in [`Profile::WebProcess`] ([`plan_of`]) on atl-sandbox joined to the app (`pidns`, `mntns`: the app's; atl_specialize::exec `Join`): the sandbox is built from the
    /// app's view, so every path below is an app path, as a child pid namespace of the app's. `fds`: WebKit's socket (kept at its number, which becomes the web process's argv[2]), stdout, stderr.
    /// Returns the pid the launcher reports, in the app's pid namespace, and the running process once its program is forked.
    fn start(
        &self,
        app: &webspawn::AppView,
        plan: &webspawn::Plan,
        pidns: &OwnedFd,
        mntns: &OwnedFd,
        fds: [OwnedFd; 3],
    ) -> io::Result<(i32, Option<WebProcess>)> {
        let [socket, stdout, stderr] = fds;
        // the app's log, for the line naming a web sandbox that failed (below)
        let mut report = File::from(stderr.try_clone()?);
        let mut spawn = Spawn {
            uid: app.uid,
            context_manager: false,
            code_view: None,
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
        let one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        complete_mounts(&mut spawn)?;
        // the namespace has loopback only; the seccomp program refuses INET (`seccomp::profile_inet`)
        let seccomp = app_seccomp(Profile::WebProcess, app.inet, self.app_seccomp)?;
        // the stage: a dir of every view with the web channel (the shim's), holding nothing a web plan binds; mounted over in the launcher's own mount namespace only
        let src = Sources {
            stage: Path::new(webspawn::SHIM_DIR),
            hwbinder: None,
            area: None,
        };
        let mut sandbox_plan = plan_of(
            &spawn,
            Profile::WebProcess,
            &host_root()?,
            &src,
            seccomp,
            // the soft limit at the hard one: the way back from the background
            true,
            self.landlock,
        );
        if self.loose {
            sandbox_plan.nested_userns = true;
            sandbox_plan.net = true;
        }
        let args = [
            OsString::from(&plan.identifier),
            socket.as_raw_fd().to_string().into(),
        ];
        // per-start copies: the launch closes what it inherits after the spawn, and the channel keeps the originals
        let mut join = vec![
            ("--join-pid", pidns.try_clone()?),
            ("--join-mnt", mntns.try_clone()?),
        ];
        if let Some(c) = &self.cgroup {
            join.push(("--join-cgroup", c.try_clone()?));
        }
        // the web process's lifetime is its launcher's (waited below)
        let (mut child, app_pid, init) = start_sandbox(
            &self.sandbox,
            SandboxLaunch {
                plan: &sandbox_plan,
                program: &spawn.program,
                args: &args,
                env: spawn.env,
                stdin: Stdio::null(),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
                own_group: true,
            },
            vec![socket],
            join,
            None,
        )?;
        // other starts need not wait for this program's fork
        drop(one_at_a_time);
        let launcher = i32::try_from(child.id()).map_err(io::Error::other)?;
        // the launcher waits for the web process (it ends with its socket closed, or with the app's pid namespace: killed, which the launcher reports as code 128 + signal).
        // A code 1..=127 is a failure: the launcher's own (2, after its line naming why, e.g. a bind it could not make; 127: no exec) or the web process's; WebKit then reports only that it
        // got no credentials, so this line ties the two together in the app's log.
        let identifier = plan.identifier.clone();
        std::thread::Builder::new()
            .name(format!("webproc-{app_pid}"))
            .spawn(move || {
                if let Ok(status) = child.wait()
                    && let Some(code) = status.code().filter(|c| (1..128).contains(c))
                {
                    let _ = io::Write::write_all(
                        &mut report,
                        format!("atl-broker: web process {identifier} (pid {app_pid}): its sandbox exited with code {code} (atl-sandbox's line above names why)\n").as_bytes(),
                    );
                }
            })?;
        let web = await_program(&init).ok().map(|program| WebProcess {
            launcher,
            program,
            init,
        });
        Ok((app_pid, web))
    }
}

impl Broker {
    /// Starts the installer (plan 4b) in [`Profile::Installer`]: `spawn` runs as [`INSTALLER_UID`] and asks for nothing the profile does not give ([`installer_refusal`]).
    /// Its environment is `spawn.env` alone (no desktop variables, no app env), and it is not registered with binderd: an installer has no binder.
    pub fn spawn_installer(&self, spawn: Spawn) -> io::Result<Process> {
        self.spawn_confined(Profile::Installer, spawn)
    }

    /// Starts the dexopt helper (atl-artd) in [`Profile::Dexopt`]: what [`Broker::spawn_installer`] gives and refuses, under the dexopt allow-list.
    pub fn spawn_dexopt(&self, spawn: Spawn) -> io::Result<Process> {
        self.spawn_confined(Profile::Dexopt, spawn)
    }

    fn spawn_confined(&self, profile: Profile, mut spawn: Spawn) -> io::Result<Process> {
        if let Some(why) = installer_refusal(&spawn) {
            return Err(other(format!("{profile:?} spawn refused: {why}")));
        }
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        complete_mounts(&mut spawn)?;
        // the allow-list passes only AF_UNIX sockets (any other kills), and the namespace has no network anyway
        let plan = plan_of(
            &spawn,
            profile,
            &host_root()?,
            &self.sources(&spawn),
            seccomp::filter(profile, true)?,
            false,
            self.landlock,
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
                own_group: false,
            },
            vec![],
            None,
        )
    }
}

impl Broker {
    /// Starts adbd in [`Profile::Adb`] on atl-sandbox with external id maps: the launcher blocks after its unshare until `maps` are written ([`adb::write_maps`] on the launcher's own pid), then runs adbd
    /// (its seccomp program allows INET: it listens on TCP) as namespace [`adb::AID_SHELL`] keeping [`adb::ADBD_CAPS`]. The app view otherwise ([`plan_of`]: own pid namespace, /proc, Landlock).
    /// `spawn.uid` must be AID_SHELL (the id the maps give the caller); its environment is `spawn.env` alone (init's, as adbd's on a device); adbd itself is not registered with binderd. Maps that fail to write end the sandbox.
    /// `door`: a host path in a private directory, where the broker listens and shows the socket at [`DOOR`]: each process of adbd's pid namespace that connects there (`adb shell` children) is registered with binderd as `spawn.uid` in `spawn.context`,
    /// until adbd's init exits ([`door`] module).
    pub fn spawn_adbd(
        &self,
        mut spawn: Spawn,
        maps: &adb::IdMaps,
        door: &Path,
    ) -> io::Result<Process> {
        if spawn.uid != adb::AID_SHELL || spawn.context_manager || !spawn.devices.is_empty() {
            return Err(other(
                "adbd spawn refused: uid must be AID_SHELL, no context manager, no devices",
            ));
        }
        let listener = door::listener(door).map_err(|e| door::start_error(door, e))?;
        spawn.mounts.push(door::mount(door));
        let tag = door::Tag {
            uid: spawn.uid,
            context: spawn.context.clone(),
        };
        let _one_at_a_time = self.spawning.lock().unwrap_or_else(|e| e.into_inner());
        complete_mounts(&mut spawn)?;
        let mut plan = plan_of(
            &spawn,
            Profile::Adb,
            &host_root()?,
            &self.sources(&spawn),
            seccomp::filter(Profile::Adb, true)?,
            false,
            self.landlock,
        );
        plan.id_map = atl_specialize::IdMap::External;
        plan.keep_caps = adb::ADBD_CAPS;
        let process = launch_sandbox(
            &self.sandbox,
            SandboxLaunch {
                plan: &plan,
                program: &spawn.program,
                args: &spawn.args,
                env: spawn.env,
                stdin: spawn.stdin.map_or_else(Stdio::null, Stdio::from),
                stdout: spawn.stdout,
                stderr: spawn.stderr,
                own_group: false,
            },
            vec![],
            Some(maps),
        )?;
        let (init, pidfd, path, admin) = (
            process.host_pid,
            process.pidfd.try_clone()?,
            door.to_path_buf(),
            Arc::downgrade(&self.admin),
        );
        std::thread::Builder::new()
            .name("binder-door".into())
            .spawn(move || door::serve(listener, path, init, pidfd, admin, tag))
            .map_err(|e| {
                let _ = process.kill();
                door::start_error(door, e)
            })?;
        Ok(process)
    }
}

/// Why [`Broker::spawn_installer`] and [`Broker::spawn_dexopt`] refuse `spawn`: what their profiles do not give (its uid, devices, rights, links, the context-manager role), else None.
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

/// What every sandbox shows beyond its caller's mounts: its program's part ([`program_view`]), its own ([`complete_with`]) and, with INTERNET, the host's resolver configuration where /etc links it
/// out of the shown root ([`chain_view`]), read at each spawn: the chain moves with the network (the zygote route's copy: zygote.rs `resolver_files`).
fn complete_mounts(spawn: &mut Spawn) -> io::Result<()> {
    let program = program_view(&spawn.program, &spawn.env)?;
    complete_with(spawn, &program)?;
    if spawn.has_right(Right::Net) {
        let (mounts, links) = chain_view(Path::new(RESOLV_CONF))?;
        spawn.mounts.extend(mounts);
        spawn.links.extend(links);
    }
    Ok(())
}

/// What a sandbox shows for its program and environment alone, the same for every process started from them: the libraries its loader finds through RUNPATH, the CPU topology ([`CPU_SYSFS`]), the trees of its LD_LIBRARY_PATH,
/// and the host's CA roots where `/etc` links them out of the shown root ([`ca_trust::view`]).
fn program_view(
    program: &Path,
    env: &[(OsString, OsString)],
) -> io::Result<(Vec<Mount>, Vec<Link>)> {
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
    let (ca_mounts, links) = ca_trust::view(ca_trust::LOCATIONS)?;
    mounts.extend(ca_mounts);
    Ok((mounts, links))
}

/// `spawn`'s view over `program` (its [`program_view`]): with the sysfs of its DRM nodes.
/// A path the root already shows read-only at the same place, or one already mounted, is dropped.
fn complete_with(spawn: &mut Spawn, (mounts, links): &(Vec<Mount>, Vec<Link>)) -> io::Result<()> {
    spawn.mounts.extend_from_slice(mounts);
    spawn.links.extend_from_slice(links);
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

/// What makes `path` resolve inside the sandbox as on the host when it is a symlink chain leaving the shown root (systemd-resolved: `-> /run/systemd/resolve/stub-resolv.conf`; WSL: `-> /mnt/wsl/resolv.conf`; openSUSE's CA dir, [`ca_trust`]):
/// every hop outside [`APP_ROOT_DIRS`] that is a link becomes the same link, the final file or dir a read-only mount at its own path. Each hop's parent is canonicalised, so a linked directory (`/var/run -> /run`) is followed too.
/// Nothing for a path the root already shows whole, and nothing when the chain dangles on the host or loops (more than 40 hops, the kernel's MAXSYMLINKS): the host has no such file then, and neither does the app.
fn chain_view(path: &Path) -> io::Result<(Vec<Mount>, Vec<Link>)> {
    let shown = |p: &Path| {
        APP_ROOT_DIRS
            .iter()
            .any(|d| p.starts_with(Path::new("/").join(d)))
    };
    // a chain this user may not follow is as good as absent: no host program of theirs reads it either, and it must not stop every spawn
    let absent = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
        )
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
            Err(e) if absent(&e) => return Ok((Vec::new(), Vec::new())),
            Err(e) => return Err(e),
        };
        let meta = match fs::symlink_metadata(&here) {
            Ok(m) => m,
            Err(e) if absent(&e) => return Ok((Vec::new(), Vec::new())),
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

/// A failed registration of `host_pid`: a closed admin connection (EPIPE / ECONNRESET on the SEQPACKET socket) means binderd has ended -- killed by its seccomp filter, crashed, refused its Landlock layer, or exited. The error cannot say which: the caller that holds binderd's [`Process`] asks [`Process::end_cause`].
fn registration_error(host_pid: i32, e: impl Into<io::Error>) -> io::Error {
    let e: io::Error = e.into();
    match e.kind() {
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => other(format!(
            "binderd ended (its admin connection is closed) before pid {host_pid} could register: see binderd's log"
        )),
        _ => other(format!("registering pid {host_pid} with binderd: {e}")),
    }
}

/// An app profile's program: the full app program, or with `priority` off (`--no-app-seccomp`) the INTERNET rules alone ([`seccomp::inet_filter`]). `app_inet`: the app holds INTERNET.
fn app_seccomp(profile: Profile, app_inet: bool, priority: bool) -> io::Result<Vec<u8>> {
    if priority {
        seccomp::filter(profile, app_inet)
    } else {
        seccomp::inet_filter(profile, app_inet)
    }
}

/// The bytes in a memfd, rewound.
fn memfd_of(bytes: &[u8]) -> io::Result<OwnedFd> {
    let mut file = File::from(memfd_create("atl-plan", MemfdFlags::CLOEXEC)?);
    file.write_all(bytes)?;
    file.rewind()?;
    Ok(file.into())
}

/// One record of atl-sandbox's info and its descriptors ([`atl_specialize::exec::read_info`]); EOF first = the launcher failed (its stderr is in the log).
fn info_record(info: impl AsFd) -> io::Result<(String, Vec<OwnedFd>)> {
    atl_specialize::exec::read_info(info).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => {
            other("atl-sandbox ended before reporting its child (its line above names why)")
        }
        _ => e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_android_paths::{DATA, PROC_CPUINFO, PROPERTY_AREA, SDCARD, SHARED_STORAGE, SYSTEM};

    /// A stand-in for a started sandbox: `script` under sh as the launcher, its pidfd taken at once as the launcher side does.
    fn launcher_running(script: &str) -> Process {
        let child = runtime_command(
            Path::new("/bin/sh"),
            vec!["-c".into(), script.into()],
            vec![],
        )
        .spawn()
        .expect("sh");
        let host_pid = i32::try_from(child.id()).expect("pid");
        let pid = Pid::from_raw(host_pid).expect("pid");
        let pidfd =
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).expect("pidfd");
        Process {
            child,
            host_pid,
            pidfd,
        }
    }

    /// `end_cause` names how a sandbox ended from its launcher's status: the refused Landlock layer by its own status, a setup failure, a signal that ended the launcher; a sandbox still running says nothing.
    /// Break: reading the status as a plain "exit status N" (no `describe_exit`) fails the first row.
    #[test]
    fn end_cause_names_the_launchers_status() {
        let grace = std::time::Duration::from_secs(10);
        let cause = |script: &str| {
            launcher_running(script)
                .end_cause(grace)
                .expect("wait")
                .expect("ended")
        };
        let landlock = cause("exit 3");
        assert!(
            landlock.contains("exit status 3") && landlock.contains("Landlock is not enforced"),
            "{landlock}"
        );
        let setup = cause("exit 2");
        assert!(setup.contains("could not build the sandbox"), "{setup}");
        let seccomp = cause("exit 159");
        assert!(
            seccomp.contains("signal 31") && seccomp.contains("seccomp"),
            "{seccomp}"
        );
        let killed = cause("kill -9 $$");
        assert_eq!(killed, "its launcher died of signal 9");
        let mut running = launcher_running("exec sleep 30");
        assert_eq!(
            running
                .end_cause(std::time::Duration::from_millis(20))
                .expect("wait"),
            None
        );
        running.kill().expect("kill");
        assert!(running.end_cause(grace).expect("wait").is_some());
    }

    /// `spawn`'s atl-sandbox plan in `profile` as the broker builds it, over `root`, seccomp program `[0; 8]`, nice on.
    fn plan_for(sp: &Spawn, profile: Profile, root: &[RootEntry]) -> atl_specialize::Plan {
        let src = Sources {
            stage: Path::new("/s"),
            hwbinder: Some(Path::new(HOST_NULL)),
            area: sp.property_area.as_deref(),
        };
        plan_of(
            sp,
            profile,
            root,
            &src,
            vec![0; 8],
            true,
            atl_specialize::Landlock::Required,
        )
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
            code_view: None,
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

    /// Golden plan of Profile::App, written from the profile: the `--dev` nodes and the hwbinder node from host /dev/null; the root's dirs read-only, its symlinks recreated; the mounts, the device nodes,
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
            [
                (
                    PathBuf::from(atl_android_paths::SELINUX_CONTEXT),
                    "u:r:untrusted_app:s0:c123,c256,c512,c768\n".to_owned()
                ),
                (
                    PathBuf::from("/etc/passwd"),
                    "u0_a123:x:10123:10123::/data:/bin/sh\n".to_owned()
                ),
            ]
        );
        assert_eq!((p.uid, p.stage.as_path()), (10_123, Path::new("/s")));
        assert!(
            p.proc
                && p.net
                && p.nice
                && p.landlock == atl_specialize::Landlock::Required
                && p.seccomp.is_some()
        );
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
        let p = binderd_plan(&files, Path::new("/s"), atl_specialize::Landlock::Required)
            .expect("plan");
        assert_eq!(
            (p.uid, p.id_map),
            (BINDERD_ID, atl_specialize::IdMap::Single)
        );
        assert!(
            p.isolate
                && p.new_session
                && p.landlock == atl_specialize::Landlock::Required
                && p.seccomp.is_some()
        );
        assert!(!p.net && !p.nested_userns && !p.proc && p.keep_caps == 0);
        // the soft limit is raised only to give binderd its birth nice
        assert_eq!(p.nice, p.birth_nice.is_some());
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
    fn chain_view_follows_the_chain() {
        let name = format!("atl-broker-resolver-view-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).expect("test dir");
        let dir = fs::canonicalize(&dir).expect("canonical test dir");
        fs::write(dir.join("sub/c"), "nameserver 192.0.2.1\n").expect("file");
        std::os::unix::fs::symlink("b", dir.join("a")).expect("link a");
        std::os::unix::fs::symlink("sub/c", dir.join("b")).expect("link b");
        std::os::unix::fs::symlink("gone", dir.join("dangling")).expect("link");
        let (mounts, links) = chain_view(&dir.join("a")).expect("view");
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
            chain_view(&dir.join("dangling")).expect("view"),
            (vec![], vec![])
        );
        assert_eq!(
            chain_view(Path::new("/etc/passwd")).expect("view"),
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
        assert!(
            p.proc
                && !p.net
                && p.new_session
                && p.landlock == atl_specialize::Landlock::Required
                && p.seccomp.is_some()
        );
    }

    /// Golden plan of Profile::WebProcess, written from flatpak-spawn `--sandbox --no-network` (webspawn.rs): the app's uid, no hwbinder node, no `/dev/socket`, no context file but an empty
    /// `/.flatpak-info`; a private `/tmp`; loopback only, its own ipc, uts and cgroup namespaces and session, no user namespace below its own, Landlock, no caps.
    #[test]
    fn web_plan_shape() {
        use atl_specialize::Grant::{Device, Ro, Rw};
        let mut sp = spawn();
        sp.property_area = None;
        let p = plan_for(&sp, Profile::WebProcess, &[RootEntry::Dir("usr".into())]);
        let dev =
            ["null", "zero", "full", "random", "urandom", "tty"].map(|n| (format!("/dev/{n}"), Rw));
        let mut want: Vec<(String, atl_specialize::Grant)> = dev.into();
        want.extend(
            [
                ("/usr", Ro),
                (SYSTEM, Ro),
                (DATA, Rw),
                ("/dev/dri", Device),
                ("/bin/true", Ro),
            ]
            .map(|(a, g)| (a.to_owned(), g)),
        );
        assert_eq!(binds(&p), want);
        assert_eq!(
            p.tmpfs,
            [Path::new("/dev"), Path::new("/tmp"), Path::new("/dev/shm")]
        );
        assert_eq!(
            p.files,
            [
                (PathBuf::from(webspawn::FLATPAK_INFO), String::new()),
                (
                    PathBuf::from("/etc/passwd"),
                    "u0_a123:x:10123:10123::/data:/bin/sh\n".to_owned()
                ),
            ]
        );
        assert_eq!(p.uid, 10_123);
        assert!(p.proc && !p.net && p.isolate && p.new_session && !p.nested_userns);
        // soft limit at the hard one, no birth value: the broker sets it while the process runs
        assert_eq!((p.nice, p.birth_nice), (true, None));
        assert!(
            p.landlock == atl_specialize::Landlock::Required
                && p.keep_caps == 0
                && p.seccomp.is_some()
        );
    }

    /// Covering -> normal only where H >= 20 allows the way back (kernel `can_nice`: nice 0 needs limit 20); else, and uncovered, the background 10.
    #[test]
    fn web_nice_table() {
        for (covers, h, want) in [
            (true, 0, 10),
            (true, 20, 0),
            (true, 30, 0),
            (false, 0, 10),
            (false, 20, 10),
            (false, 30, 10),
        ] {
            assert_eq!(web_nice(covers, h), want, "covers={covers} H={h}");
        }
    }

    /// A covering report before the program confined (soft RLIMIT_NICE still low) still brings it to 0: the order forced on a child at soft 0, nice 10.
    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "a test: a real child stands in for a web process"
    )]
    fn renice_raises_the_targets_soft_limit() {
        use rustix::process::{Resource, Rlimit};
        use std::os::unix::process::CommandExt;
        let h = granted_nice();
        if h < 20 {
            return; // no way back on this host
        }
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let id = i32::try_from(child.id()).unwrap();
        let pid = Pid::from_raw(id);
        rustix::process::prlimit(
            pid,
            Resource::Nice,
            Rlimit {
                current: Some(0),
                maximum: Some(h),
            },
        )
        .unwrap();
        rustix::process::setpriority_process(pid, THREAD_PRIORITY_BACKGROUND).unwrap();
        let init = rustix::process::pidfd_open(pid.unwrap(), rustix::process::PidfdFlags::empty())
            .unwrap();
        WebProcess {
            launcher: id,
            program: id,
            init,
        }
        .renice(0);
        let nice = rustix::process::getpriority_process(pid).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(nice, 0);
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

    #[test]
    fn internet_is_the_net_right() {
        // INTERNET is one table row; no permission gives no right
        assert_eq!(
            rights_of(&["android.permission.INTERNET"]),
            vec![Right::Net]
        );
        assert!(rights_of::<&str>(&[]).is_empty());
    }

    /// The closure of this test binary (dynamically linked like binderd): itself first, then the interpreter its PT_INTERP names, and glibc's libc.so.6 (every glibc program needs it) from the loader's dirs; the loader is listed once (libc.so.6 NEEDs it by name).
    #[test]
    fn closure_holds_loader_and_libc() {
        let exe = std::env::current_exe().unwrap();
        let files = elf_closure(&exe).unwrap();
        assert_eq!(files[0], exe);
        let interp = &files[1];
        assert!(interp.is_absolute() && interp.is_file(), "{interp:?}");
        // compared by file identity: the loader's dirs may spell one differently (usrmerge: /lib -> usr/lib)
        let ids: Vec<PathBuf> = files
            .iter()
            .map(|f| std::fs::canonicalize(f).unwrap())
            .collect();
        let dir = std::fs::canonicalize(interp).unwrap();
        assert!(
            ids.contains(&dir.parent().unwrap().join("libc.so.6")),
            "{ids:?}"
        );
        assert_eq!(ids.iter().filter(|f| **f == dir).count(), 1, "{ids:?}");
        // no program, no closure
        assert!(elf_closure(Path::new("/nonexistent")).is_err());
    }

    /// Each loader sample's `(system search path)` dirs (hand-typed expectations); a help without that section gives None.
    #[test]
    fn loader_help_system_dirs() {
        let debian = include_str!("../testdata/ld-help-debian-x86_64.txt");
        let want = [
            "/lib/x86_64-linux-gnu",
            "/usr/lib/x86_64-linux-gnu",
            "/lib",
            "/usr/lib",
        ];
        assert_eq!(
            parse_system_search_path(debian).unwrap(),
            want.map(PathBuf::from)
        );
        let suse = include_str!("../testdata/ld-help-opensuse-riscv64.txt");
        let want = ["/lib64/lp64d", "/usr/lib64/lp64d"];
        assert_eq!(
            parse_system_search_path(suse).unwrap(),
            want.map(PathBuf::from)
        );
        assert_eq!(parse_system_search_path("Usage: ld.so\n"), None);
        // the section is there, but no entry is a system dir
        assert_eq!(
            parse_system_search_path("Shared library search path:\n  /opt/x (hwcaps)\n\n"),
            None
        );
    }

    #[test]
    fn loader_dirs_needs_a_search_path() {
        // /bin/true's --help has no loader section; a missing program fails to spawn
        assert!(loader_dirs(Path::new("/bin/true")).is_err());
        assert!(loader_dirs(Path::new("/nonexistent")).is_err());
    }

    #[test]
    fn library_in_first_loader_dir() {
        let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let dirs = [PathBuf::from("/nonexistent-dir"), testdata.clone()];
        let sample = "ld-help-debian-x86_64.txt";
        assert_eq!(find_in(&dirs, sample), Some(testdata.join(sample)));
        assert_eq!(find_in(&dirs, "absent.so"), None);
    }

    #[test]
    fn missing_library_names_searched_dirs() {
        let dirs = [PathBuf::from("/lib"), PathBuf::from("/usr/lib")];
        let e = lib_not_found(Path::new("/app/bin"), "libfoo.so.1", &dirs);
        assert_eq!(
            e.to_string(),
            "/app/bin: libfoo.so.1 is not in /lib, /usr/lib"
        );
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
        // atl-sandbox's info line (exec.rs): a JSON object; keys other than child-pid may follow
        assert_eq!(
            child_pid(b"{\"child-pid\": 4242, \"unshared\": true}\n"),
            Some(4242)
        );
        assert_eq!(child_pid(b"{\n    \"child-pid\": 42"), None);
        assert_eq!(child_pid(b"{}"), None);
    }

    /// A 32-bit little-endian ET_DYN image with one DT_NEEDED and one DT_RUNPATH, built byte by byte: the header, a dynamic table, its string table and three section headers.
    fn elf32_image(needed: &str, runpath: &str) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let needed_at = strtab.len() as u32;
        strtab.extend_from_slice(needed.as_bytes());
        strtab.push(0);
        let runpath_at = strtab.len() as u32;
        strtab.extend_from_slice(runpath.as_bytes());
        strtab.push(0);
        // DT_NEEDED = 1, DT_RUNPATH = 29, DT_NULL = 0
        let dynamic = [(1u32, needed_at), (29, runpath_at), (0, 0)];
        let dyn_at = 52u32;
        let str_at = dyn_at + 8 * dynamic.len() as u32;
        let sh_at = (str_at + strtab.len() as u32 + 3) & !3;
        let mut out = b"\x7fELF\x01\x01\x01".to_vec();
        out.resize(16, 0);
        let put16 = |o: &mut Vec<u8>, v: u16| o.extend_from_slice(&v.to_le_bytes());
        let put32 = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());
        put16(&mut out, 3); // e_type ET_DYN
        put16(&mut out, 40); // e_machine EM_ARM
        put32(&mut out, 1); // e_version
        put32(&mut out, 0); // e_entry
        put32(&mut out, 0); // e_phoff
        put32(&mut out, sh_at); // e_shoff
        put32(&mut out, 0); // e_flags
        put16(&mut out, 52); // e_ehsize
        put16(&mut out, 32); // e_phentsize
        put16(&mut out, 0); // e_phnum
        put16(&mut out, 40); // e_shentsize
        put16(&mut out, 3); // e_shnum
        put16(&mut out, 2); // e_shstrndx: the string table (section names are never read)
        for (tag, val) in dynamic {
            put32(&mut out, tag);
            put32(&mut out, val);
        }
        out.extend_from_slice(&strtab);
        out.resize(out.len() + (4 - out.len() % 4) % 4, 0);
        // section headers: null, SHT_DYNAMIC (link = the string table), SHT_STRTAB
        out.extend_from_slice(&[0u8; 40]);
        for (ty, offset, size, link, entsize) in [
            (6u32, dyn_at, 8 * dynamic.len() as u32, 2u32, 8u32),
            (3, str_at, strtab.len() as u32, 0, 0),
        ] {
            put32(&mut out, 0); // sh_name
            put32(&mut out, ty); // sh_type
            put32(&mut out, 0); // sh_flags
            put32(&mut out, 0); // sh_addr
            put32(&mut out, offset); // sh_offset
            put32(&mut out, size); // sh_size
            put32(&mut out, link); // sh_link
            put32(&mut out, 0); // sh_info
            put32(&mut out, 4); // sh_addralign
            put32(&mut out, entsize); // sh_entsize
        }
        out
    }

    /// The header tables read through the cache equal the in-memory parse of the same file; this test binary is a 64-bit PIE with an interpreter.
    #[test]
    fn elf_info_through_the_cache_matches_the_image() {
        let exe = std::env::current_exe().expect("test binary");
        let info = elf_info(&exe).expect("elf_info");
        let image = fs::read(&exe).expect("read test binary");
        assert_eq!(info, elf_info_of(&exe, &image[..]).expect("in memory"));
        assert!(info.elf64 && info.interp.is_some());
    }

    /// A 32-bit object: DT_NEEDED and DT_RUNPATH read as for 64-bit, and `elf_deps_in` gives the same names.
    #[test]
    fn elf_info_reads_32_bit_objects() {
        let image = elf32_image("libfoo.so", "$ORIGIN/lib:/opt/x");
        let info = elf_info_of(Path::new("arm.so"), &image[..]).expect("32-bit ELF");
        assert_eq!(
            info,
            ElfInfo {
                interp: None,
                needed: vec!["libfoo.so".into()],
                runpath: vec!["$ORIGIN/lib".into(), "/opt/x".into()],
                elf64: false,
            }
        );
        let (interp, needed) = elf_deps_in(Path::new("arm.so"), &image).expect("elf_deps_in");
        assert_eq!((interp, needed), (None, vec!["libfoo.so".to_string()]));
    }
}
