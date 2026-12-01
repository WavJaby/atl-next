// SPDX-License-Identifier: MIT
//! atl-specialize: turns a freshly forked child of a zygote into an app sandbox, in-process, without exec (prefork plan S3 "sandbox builder"; AOSP's `SpecializeCommon`, com_android_internal_os_Zygote.cpp).
//! Order: own user + mount (+ net without INTERNET) namespaces with the app uid mapped onto the zygote's ([`ns`]); a tmpfs root holding only the plan's binds, then `pivot_root` ([`root`]);
//! no further user namespaces, not dumpable, RLIMIT_NICE, Landlock over exactly the binds, every capability dropped, the app seccomp program last ([`confine`]).
//! Caller contract: the process is single-threaded (right after fork), its mount view is the zygote's, and that view's `/proc` was mounted by the zygote itself (so `/proc/sys` is not bwrap's read-only cover).
#![deny(unsafe_code)]

mod confine;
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

/// What the process may do under a bind, as Landlock rights (atl-sandbox-stub's `--ro` / `--rw` / `--device`); `Ro` binds are also remounted read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grant {
    /// read, list, execute
    Ro,
    /// Ro plus write, create, remove, rename
    Rw,
    /// Rw plus the device ioctls
    Device,
}

/// What one app process becomes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    /// The uid and gid inside the new user namespace, mapped onto the zygote's own (the appId model: every app uid is one host uid).
    pub uid: u32,
    /// An empty directory in the zygote's view the new root's tmpfs is mounted on.
    pub stage: PathBuf,
    pub mounts: Vec<Mount>,
    /// Fresh tmpfs mounts (writable, granted Rw) at these absolute paths of the new root.
    pub tmpfs: Vec<PathBuf>,
    /// Symlinks of the new root: the link's path and its target.
    pub links: Vec<(PathBuf, PathBuf)>,
    /// Small files of the new root's own tmpfs (read-only with it, granted Ro): path and content.
    pub files: Vec<(PathBuf, String)>,
    /// The app holds INTERNET: keeps the zygote's network namespace; without it a new one with only loopback.
    pub net: bool,
    /// Raise the soft RLIMIT_NICE to the hard limit (atl-broker `NiceTiers`).
    pub nice: bool,
    /// The seccomp program as atl-broker's `seccomp_filter` bytes (`struct sock_filter` array, host byte order), installed last.
    pub seccomp: Vec<u8>,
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
    ns::enter(plan.uid, plan.net)?;
    root::build(plan)?;
    confine::confine(plan)
}
