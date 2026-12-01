// SPDX-License-Identifier: MIT
//! The namespaces: user + mount, and net without INTERNET; `uid` mapped onto the caller's own uid and gid (an unprivileged single-line map, no newuidmap).
//! After unshare the process holds every capability in its new user namespace, until confine drops them; no exec happens, so nothing resets them earlier.

use rustix::process::{getgid, getuid};
use rustix::thread::UnshareFlags;

use crate::{Error, Step};

const MAX_USER_NAMESPACES: &str = "/proc/sys/user/max_user_namespaces";

pub(crate) fn enter(uid: u32, net: bool) -> Result<(), Error> {
    let outer_uid = getuid().as_raw();
    let outer_gid = getgid().as_raw();
    let mut flags = UnshareFlags::NEWUSER | UnshareFlags::NEWNS;
    if !net {
        flags |= UnshareFlags::NEWNET;
    }
    #[allow(unsafe_code)]
    // SAFETY: no FILES flag: the fd table stays shared with nothing (the caller is single-threaded after fork), which is the hazard unshare_unsafe names.
    unsafe { rustix::thread::unshare_unsafe(flags) }.step("unshare")?;
    // setgroups must be denied before an unprivileged gid_map (user_namespaces(7))
    std::fs::write("/proc/self/setgroups", "deny").step("setgroups deny")?;
    std::fs::write("/proc/self/uid_map", format!("{uid} {outer_uid} 1")).step("uid_map")?;
    std::fs::write("/proc/self/gid_map", format!("{uid} {outer_gid} 1")).step("gid_map")?;
    // no user namespace below this one: the kernel limit bwrap's `--disable-userns` uses, set in the new namespace while it still holds CAP_SYS_RESOURCE there (later dropped, so it stays);
    // here through the zygote's own /proc, before the new root's binds may remount it read-only
    std::fs::write(MAX_USER_NAMESPACES, "0").step("max_user_namespaces")?;
    Ok(())
}
