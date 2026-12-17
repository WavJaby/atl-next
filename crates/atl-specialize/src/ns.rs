// SPDX-License-Identifier: AGPL-3.0-or-later
//! The namespaces: user + mount, net without INTERNET, ipc + uts + cgroup when isolated, pid in the exec shape. `uid` mapped onto the caller's own uid and gid (an unprivileged single-line map),
//! or by the launching side while the launcher blocks ([`crate::IdMap::External`]).
//! After unshare the process holds every capability in its new user namespace, until confine drops them; no exec happens, so nothing resets them earlier.

use std::os::fd::BorrowedFd;

use rustix::process::{getgid, getuid};
use rustix::thread::UnshareFlags;

use crate::{Error, IdMap, Plan, Step};

const MAX_USER_NAMESPACES: &str = "/proc/sys/user/max_user_namespaces";

/// The exec shape's extras: a new pid namespace (moves only the caller's children, pid_namespaces(7)), and the fd an external map writer unblocks.
pub(crate) struct Exec<'a> {
    pub block: Option<BorrowedFd<'a>>,
    /// Gets `{"unshared": true}` before the block: the writer's cue that H's maps exist to write.
    pub info: Option<BorrowedFd<'a>>,
}

pub(crate) fn enter(plan: &Plan, exec: Option<Exec<'_>>) -> Result<(), Error> {
    let outer_uid = getuid().as_raw();
    let outer_gid = getgid().as_raw();
    let mut flags = UnshareFlags::NEWUSER | UnshareFlags::NEWNS;
    if !plan.net {
        flags |= UnshareFlags::NEWNET;
    }
    if plan.isolate {
        flags |= UnshareFlags::NEWIPC | UnshareFlags::NEWUTS | UnshareFlags::NEWCGROUP;
    }
    if exec.is_some() {
        flags |= UnshareFlags::NEWPID;
    }
    #[allow(unsafe_code)]
    // SAFETY: no FILES flag: the fd table stays shared with nothing (the caller is single-threaded), which is the hazard unshare_unsafe names.
    unsafe { rustix::thread::unshare_unsafe(flags) }.step("unshare")?;
    match plan.id_map {
        IdMap::Single => {
            // setgroups must be denied before an unprivileged gid_map (user_namespaces(7))
            std::fs::write("/proc/self/setgroups", "deny").step("setgroups deny")?;
            std::fs::write("/proc/self/uid_map", format!("{} {outer_uid} 1", plan.uid))
                .step("uid_map")?;
            std::fs::write("/proc/self/gid_map", format!("{} {outer_gid} 1", plan.uid))
                .step("gid_map")?;
        }
        IdMap::External => {
            let block = exec.as_ref().and_then(|e| e.block).ok_or_else(|| Error {
                step: "block fd",
                source: std::io::Error::other("external id maps need a block fd"),
            })?;
            let info = exec.as_ref().and_then(|e| e.info).ok_or_else(|| Error {
                step: "info fd",
                source: std::io::Error::other("external id maps need an info fd"),
            })?;
            rustix::io::write(
                info,
                b"{\"unshared\": true}
",
            )
            .step("info fd")?;
            // one byte (or EOF) once the writer is done; until then the namespace has no ids, so nothing else may run
            let mut byte = [0u8; 1];
            rustix::io::read(block, &mut byte).step("block fd")?;
        }
    }
    // no user namespace below this one: the kernel limit a `--disable-userns` flag sets, set in the new namespace while it still holds CAP_SYS_RESOURCE there (later dropped, so it stays);
    // the sysctl table is the caller's user namespace's whichever procfs is used (ucount.c set_lookup), here the caller's /proc before the new root may hide it
    if !plan.nested_userns {
        std::fs::write(MAX_USER_NAMESPACES, "0").step("max_user_namespaces")?;
    }
    if !plan.net {
        loopback_up().step("lo up")?;
    }
    Ok(())
}

/// Brings the new network namespace's `lo` up (netdevice(7) SIOCSIFFLAGS; the namespace is fresh, so its flags are none to keep), as an Android device's always is; CAP_NET_ADMIN over it is the new user namespace's.
#[allow(unsafe_code)]
fn loopback_up() -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let socket = rustix::net::socket_with(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::DGRAM,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )?;
    // SAFETY: ifreq is plain C data, valid as zeroes
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in req.ifr_name.iter_mut().zip(b"lo") {
        *to = *from as libc::c_char;
    }
    req.ifr_ifru.ifru_flags = libc::IFF_UP as libc::c_short;
    // SAFETY: an open socket and a live ifreq, SIOCSIFFLAGS's argument
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS, &raw const req) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
