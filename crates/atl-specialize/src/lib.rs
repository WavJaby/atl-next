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
use std::path::PathBuf;

/// One recursive bind from the zygote's view into the new root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Path in the zygote's view.
    pub host: PathBuf,
    /// Absolute path in the new root.
    pub at: PathBuf,
    pub grant: Grant,
}

/// What the process may do under a bind, as Landlock rights (atl-sandbox-stub's `--ro` / `--rw` / `--device`); `Ro` binds are also remounted read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    /// read, list, execute
    Ro,
    /// Ro plus write, create, remove, rename
    Rw,
    /// Rw plus the device ioctls
    Device,
}

/// What one app process becomes.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The uid and gid inside the new user namespace, mapped onto the zygote's own (the appId model: every app uid is one host uid).
    pub uid: u32,
    /// An empty directory in the zygote's view the new root's tmpfs is mounted on.
    pub stage: PathBuf,
    pub mounts: Vec<Mount>,
    /// Fresh tmpfs mounts (writable, granted Rw) at these absolute paths of the new root.
    pub tmpfs: Vec<PathBuf>,
    /// The app holds INTERNET: keeps the zygote's network namespace; without it a new one with only (down) loopback.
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
    root::build(&plan.stage, &plan.mounts, &plan.tmpfs)?;
    confine::confine(plan)
}
