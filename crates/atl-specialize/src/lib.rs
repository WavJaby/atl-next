// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-specialize: the one sandbox builder, two shapes over the same steps. A freshly forked zygote child specializes in-process, without exec ([`specialize`]; prefork plan S3, AOSP's `SpecializeCommon`, com_android_internal_os_Zygote.cpp);
//! every other process goes through the `atl-sandbox` launcher, which splits the steps over an outer process, a pid-1 init and the program ([`exec`]; AOSP init `Service::Start`).
//! Order: own user + mount (+ net without INTERNET) namespaces with the app uid mapped onto the zygote's ([`ns`]); a tmpfs root holding only the plan's binds, then `pivot_root` ([`root`]);
//! no further user namespaces, not dumpable, RLIMIT_NICE, Landlock over exactly the binds, every capability dropped, the app seccomp program last ([`confine`]).
//! Caller contract: the process is single-threaded (right after fork), its mount view is the zygote's, and that view's `/proc` was mounted by the zygote itself (so `/proc/sys` is not under a read-only cover).
#![deny(unsafe_code)]

mod confine;
pub mod exec;
mod ns;
mod root;

use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::path::PathBuf;

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::{Deserialize, Serialize};

/// The plan channel's control-socket name: the zygote finds its end as init passes sockets, in `ANDROID_SOCKET_<name>` (cutils sockets.h `ANDROID_SOCKET_ENV_PREFIX`), next to `zygote` and `usap_pool_primary`.
pub const PLAN_SOCKET: &str = "atl_zygote_plan";

/// One fork request's plan, sent on the plan channel (a `SOCK_SEQPACKET` socket, one message each) before its AOSP argument list goes to the zygote socket: the zygote reads them in order, one per fork, and refuses a plan whose `uid` and `nice_name` are not the request's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// The request's `--nice-name`.
    pub nice_name: String,
    pub plan: Plan,
    /// The process's own environment variables, over the zygote's.
    pub env: Vec<(String, String)>,
    /// What each descriptor sent with the request becomes in the child, in the order sent.
    pub fds: Vec<FdRole>,
    /// The app process's launcher options (atl-app-launcher `args`: `--target-sdk=`, `--instruction-set=`, `--package=`, `--pipewire-socket=`, the media flags), the form an exec'd launcher takes them in, so one parser reads both;
    /// the launcher's onZygoteInit hook starts the process's services from them. None: a child with no launcher services (no binder).
    pub launch: Option<Vec<String>>,
}

/// A descriptor's use in the child: an exec'd process inherits these, a forked one gets them by the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FdRole {
    Stdout,
    Stderr,
    /// Kept open, its number in this environment variable, close-on-exec clear.
    Env(String),
    /// A cgroup's `cgroup.procs`, opened for writing by the broker: the process moves itself there before anything else and closes it (AOSP SpecializeCommon `createProcessGroup`),
    /// so every process it starts later is in that cgroup. The move is checked against the opener's credentials (kernel 5.16+), so it needs no right of the child's own.
    Cgroup,
}

/// The control-socket name of the zygote's exit channel (as [`PLAN_SOCKET`]): a connected `SOCK_DGRAM` socket on which the zygote reports each child it reaps, AOSP's unsolicited zygote socket
/// (com_android_internal_os_Zygote.cpp `sendSigChildStatus`, which sends to ProcessList's `/data/system/unsolzygotesocket`; ATL's zygote has no path to system_server's data, so atld passes a connected end).
pub const EXIT_SOCKET: &str = "atl_zygote_exits";

/// AOSP `UNSOLICITED_ZYGOTE_MESSAGE_TYPE_SIGCHLD`.
const MESSAGE_TYPE_SIGCHLD: u32 = 1;

/// One reaped child, AOSP's `UnsolicitedZygoteMessageSigChld`: pid in the zygote's pid namespace, `si_uid` of the SIGCHLD, the wait status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildExit {
    pub pid: i32,
    pub uid: u32,
    pub status: i32,
}

impl ChildExit {
    /// The message's size: header (type) + pid, uid, status, native-endian 32-bit fields, as AOSP's struct.
    pub const LEN: usize = 16;

    /// The message bytes. Allocation-free: the zygote sends it from its SIGCHLD handler.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0..4].copy_from_slice(&MESSAGE_TYPE_SIGCHLD.to_ne_bytes());
        b[4..8].copy_from_slice(&self.pid.to_ne_bytes());
        b[8..12].copy_from_slice(&self.uid.to_ne_bytes());
        b[12..16].copy_from_slice(&self.status.to_ne_bytes());
        b
    }

    /// AOSP `nativeParseSigChld`: None for any other length or type.
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b: &[u8; Self::LEN] = b.try_into().ok()?;
        let word = |i: usize| [b[i], b[i + 1], b[i + 2], b[i + 3]];
        (u32::from_ne_bytes(word(0)) == MESSAGE_TYPE_SIGCHLD).then(|| Self {
            pid: i32::from_ne_bytes(word(4)),
            uid: u32::from_ne_bytes(word(8)),
            status: i32::from_ne_bytes(word(12)),
        })
    }
}

/// The largest message [`recv`] takes: far above a plan's size (tens of binds + a seccomp program of a few KiB, as JSON).
const MAX_REQUEST: usize = 1 << 20;

/// The most descriptors one request carries: stdout, stderr and a few named by a variable; a request with more is refused on both ends.
const MAX_FDS: usize = 8;

/// Sends `request` and its descriptors (one per `request.fds`) as one message on the plan channel.
pub fn send(socket: impl AsFd, request: &Request, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    if fds.len() != request.fds.len() || fds.len() > MAX_FDS {
        return Err(io::Error::other(format!(
            "{} descriptors for {} roles (at most {MAX_FDS})",
            fds.len(),
            request.fds.len()
        )));
    }
    let bytes = serde_json::to_vec(request).map_err(io::Error::other)?;
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    // an empty SCM_RIGHTS is refused (EINVAL)
    if !fds.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other("descriptors over the control buffer"));
    }
    let n = sendmsg(
        socket,
        &[io::IoSlice::new(&bytes)],
        &mut ancillary,
        SendFlags::empty(),
    )?;
    if n != bytes.len() {
        return Err(io::Error::other(format!(
            "plan channel took {n} of {} bytes",
            bytes.len()
        )));
    }
    Ok(())
}

/// Receives the next request and its descriptors (close-on-exec) from the plan channel; blocks until one comes. A closed channel, a truncated message or a descriptor count other than the roles' is an error.
pub fn recv(socket: impl AsFd) -> io::Result<(Request, Vec<OwnedFd>)> {
    let mut buf = vec![0u8; MAX_REQUEST];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let got = recvmsg(
        socket,
        &mut [io::IoSliceMut::new(&mut buf)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let fds: Vec<OwnedFd> = ancillary
        .drain()
        .filter_map(|m| match m {
            RecvAncillaryMessage::ScmRights(fds) => Some(fds),
            _ => None,
        })
        .flatten()
        .collect();
    if got.bytes == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    if got
        .flags
        .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(io::Error::other(format!(
            "plan message over {MAX_REQUEST} bytes or {MAX_FDS} descriptors"
        )));
    }
    let request: Request = serde_json::from_slice(&buf[..got.bytes]).map_err(io::Error::other)?;
    if fds.len() != request.fds.len() {
        return Err(io::Error::other(format!(
            "{} descriptors for {} roles",
            fds.len(),
            request.fds.len()
        )));
    }
    Ok((request, fds))
}

/// Gives the calling process (a fresh, single-threaded fork) the request's environment and descriptors; before [`specialize`], so a failure there is said on the process's own stderr.
#[allow(unsafe_code)]
pub fn adopt(request: &Request, fds: Vec<OwnedFd>) -> Result<(), Error> {
    for (k, v) in &request.env {
        // SAFETY: single-threaded, this function's caller contract: no other thread reads the environment
        unsafe { std::env::set_var(k, v) };
    }
    for (role, fd) in request.fds.iter().zip(fds) {
        match role {
            // "0": the writing process (cgroup v2 cgroup.procs); single-threaded, so its whole thread group
            FdRole::Cgroup => rustix::io::write(&fd, b"0").map(drop).step("join cgroup")?,
            FdRole::Stdout => rustix::stdio::dup2_stdout(&fd).step("stdout")?,
            FdRole::Stderr => rustix::stdio::dup2_stderr(&fd).step("stderr")?,
            FdRole::Env(name) => {
                rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::empty()).step("fd flags")?;
                // SAFETY: as above
                unsafe { std::env::set_var(name, fd.into_raw_fd().to_string()) };
            }
        }
    }
    Ok(())
}

/// One recursive bind from the zygote's view into the new root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// Path in the zygote's view.
    pub host: PathBuf,
    /// Absolute path in the new root.
    pub at: PathBuf,
    pub grant: Grant,
}

/// What the process may do under a bind, as Landlock rights (`Grant::Search` / `Ro` / `Rw` / `Device`); `Search` and `Ro` binds are also remounted read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grant {
    /// read and execute a file whose path is known, no listing: a dir whose entries' names tell something (/data/app, 0771 system:system on a device)
    Search,
    /// read, list, execute
    Ro,
    /// Ro plus write, create, remove, rename
    Rw,
    /// Rw plus the device ioctls
    Device,
}

/// How the new user namespace's ids get mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdMap {
    /// `uid` (and the same gid) onto the caller's own, one line each, written by the process itself (unprivileged).
    Single,
    /// Written by the launching side (setuid `newuidmap`, multi-id): the launcher blocks on its block fd until then, then switches to `uid`. Exec shape only.
    External,
}

/// The Landlock layer of a plan. Namespaces and seccomp are not affected by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Landlock {
    /// No Landlock: a process that confines its own children (the zygote).
    Off,
    /// Enforced; a kernel without it (or a ruleset it does not enforce) fails the start.
    Required,
    /// Enforced where the kernel has Landlock; a kernel built without it or with it off at boot skips this layer only, logged as absent. A not-enforced ruleset still fails.
    /// Desktop adaptation for vendor kernels without CONFIG_SECURITY_LANDLOCK (atld `--landlock when-available`).
    WhenAvailable,
}

impl std::str::FromStr for Landlock {
    type Err = String;

    /// The setting's values: `required`, `when-available` (`off` is the zygote's own, not a setting).
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "required" => Ok(Landlock::Required),
            "when-available" => Ok(Landlock::WhenAvailable),
            _ => Err(format!(
                "{s:?}: landlock mode is `required` or `when-available`"
            )),
        }
    }
}

/// The setting's value as [`FromStr`](std::str::FromStr) reads it; `off` for the zygote's.
impl fmt::Display for Landlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Landlock::Off => "off",
            Landlock::Required => "required",
            Landlock::WhenAvailable => "when-available",
        })
    }
}

/// What one sandboxed process becomes: a zygote child ([`specialize`]) or an exec'd program ([`exec::run`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    /// The uid and gid inside the new user namespace; with [`IdMap::Single`] mapped onto the caller's own (the appId model: every app uid is one host uid).
    pub uid: u32,
    pub id_map: IdMap,
    /// An empty directory in the zygote's view the new root's tmpfs is mounted on.
    pub stage: PathBuf,
    pub mounts: Vec<Mount>,
    /// Fresh tmpfs mounts (writable, granted Rw) at these absolute paths of the new root.
    pub tmpfs: Vec<PathBuf>,
    /// Fresh devpts instances (`newinstance`, granted Rw) at these paths, after the binds: no app sees another's `/dev/pts/N` (the `--dev` layout mounts one per sandbox the same way).
    pub devpts: Vec<PathBuf>,
    /// Symlinks of the new root: the link's path and its target.
    pub links: Vec<(PathBuf, PathBuf)>,
    /// Small files of the new root's own tmpfs (read-only with it, granted Ro): path and content.
    pub files: Vec<(PathBuf, String)>,
    /// The app holds INTERNET: keeps the zygote's network namespace; without it a new one with only loopback.
    pub net: bool,
    /// New ipc, uts and cgroup namespaces too.
    pub isolate: bool,
    /// A new session (setsid) before the program runs: no controlling terminal.
    pub new_session: bool,
    /// The process may create user namespaces below its own (the zygote: its children unshare); otherwise `max_user_namespaces` = 0 in the new one.
    pub nested_userns: bool,
    /// Capabilities kept (bit n = capability n) in the new user namespace, also across exec (ambient); every other one is dropped.
    pub keep_caps: u64,
    /// A fresh procfs at `/proc` (granted Rw). Needs the process's own pid namespace: exec shape only.
    pub proc: bool,
    /// Raise the soft RLIMIT_NICE to the hard limit (atl-broker `NiceTiers`).
    pub nice: bool,
    /// The nice the process starts at, set before the seccomp filter (needs `nice`); None: the launcher's. Best effort: a refusal never fails the start.
    pub birth_nice: Option<i32>,
    /// Landlock over exactly the plan's paths; off only for a process that confines its own children (the zygote).
    pub landlock: Landlock,
    /// The seccomp program as atl-broker's `seccomp_filter` bytes (`struct sock_filter` array, host byte order), installed last; None: no filter.
    pub seccomp: Option<Vec<u8>>,
    /// Working directory in the new root; None: `/`.
    pub cwd: Option<PathBuf>,
}

/// The step that failed and the kernel's answer: the errno is what a feasibility report needs.
#[derive(Debug)]
pub struct Error {
    pub step: &'static str,
    pub source: io::Error,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "specialize {}: {} (errno {})",
            self.step,
            self.source,
            self.source.raw_os_error().unwrap_or(0)
        )
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Tags an io result with its step.
pub(crate) trait Step<T> {
    fn step(self, step: &'static str) -> Result<T, Error>;
}

impl<T, E: Into<io::Error>> Step<T> for Result<T, E> {
    fn step(self, step: &'static str) -> Result<T, Error> {
        self.map_err(|e| Error {
            step,
            source: e.into(),
        })
    }
}

/// Specializes the calling process into `plan`'s sandbox. On error the process is half-built: the caller exits.
pub fn specialize(plan: &Plan) -> Result<(), Error> {
    if plan.id_map != IdMap::Single || plan.proc {
        return Err(Error {
            step: "plan",
            source: io::Error::other("external id maps and a fresh /proc need the exec shape"),
        });
    }
    ns::enter(plan, None)?;
    root::build(plan)?;
    if plan.new_session {
        rustix::process::setsid().step("setsid")?;
    }
    let confined = confine::confine(plan)?;
    if confined.landlock == confine::Effect::Absent {
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            format!("atl-specialize: {}\n", confine::ABSENT_LINE).as_bytes(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ChildExit, Landlock};

    #[test]
    fn landlock_modes_parse_and_off_is_no_setting() {
        assert_eq!("required".parse::<Landlock>(), Ok(Landlock::Required));
        assert_eq!(
            "when-available".parse::<Landlock>(),
            Ok(Landlock::WhenAvailable)
        );
        assert!("off".parse::<Landlock>().is_err());
        assert!("Required".parse::<Landlock>().is_err());
        assert_eq!(Landlock::WhenAvailable.to_string(), "when-available");
        assert_eq!(Landlock::Required.to_string(), "required");
    }

    #[test]
    fn a_child_exit_round_trips_and_nothing_else_parses() {
        let e = ChildExit {
            pid: 7,
            uid: 10_123,
            status: 9,
        };
        assert_eq!(ChildExit::parse(&e.encode()), Some(e));
        assert_eq!(ChildExit::parse(&e.encode()[..12]), None);
        let mut other = e.encode();
        other[0] = 0;
        assert_eq!(ChildExit::parse(&other), None);
    }
}
