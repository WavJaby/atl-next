// SPDX-License-Identifier: MIT
//! The new root: a tmpfs on the stage dir, the plan's binds from the zygote's view (recursive: the zygote's mounts are locked in the new user namespace, and a locked tree binds only whole), fresh tmpfs dirs and devpts instances, then `pivot_root` and the old root detached.
//! A read-only bind is remounted with the source's locked flags kept (nosuid, nodev, noexec, atime): a remount that clears one is refused (EPERM) in a user namespace.

use std::fs;
use std::path::{Path, PathBuf};

use rustix::fs::StatVfsMountFlags as Vfs;
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};

use crate::{Error, Grant, Plan, Step};

/// Where the old root sits between `pivot_root` and its detach.
const OLD_ROOT: &str = ".old-root";
/// Where [`Plan::proc`] mounts its procfs.
pub(crate) const PROC: &str = "/proc";

fn inside(stage: &Path, at: &Path) -> PathBuf {
    stage.join(at.strip_prefix("/").unwrap_or(at))
}

/// The mount flags of `path`'s mount that a bind remount must repeat.
fn kept_flags(path: &Path) -> rustix::io::Result<MountFlags> {
    let f = rustix::fs::statvfs(path)?.f_flag;
    let mut m = MountFlags::empty();
    for (v, mf) in [
        (Vfs::NOSUID, MountFlags::NOSUID),
        (Vfs::NODEV, MountFlags::NODEV),
        (Vfs::NOEXEC, MountFlags::NOEXEC),
        (Vfs::NOATIME, MountFlags::NOATIME),
        (Vfs::NODIRATIME, MountFlags::NODIRATIME),
        (Vfs::RELATIME, MountFlags::RELATIME),
    ] {
        if f.contains(v) {
            m |= mf;
        }
    }
    Ok(m)
}

pub(crate) fn build(plan: &Plan) -> Result<(), Error> {
    let stage = plan.stage.as_path();
    // nothing below propagates back to the zygote's view
    rustix::mount::mount_change(
        "/",
        MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
    )
    .step("make / private")?;
    rustix::mount::mount(
        "tmpfs",
        stage,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        c"mode=0755",
    )
    .step("root tmpfs")?;
    if plan.proc {
        // first, as bwrap's `--proc` before its binds: a file bound over a /proc entry (atld's guest cpuinfo) then covers the kernel's, not the reverse.
        // The caller's own pid namespace's procfs, owned by the new user namespace (AOSP init SetUpMountNamespace remounts /proc the same way, service_utils.cpp:81)
        let target = inside(stage, Path::new(PROC));
        fs::create_dir_all(&target).step("proc dir")?;
        rustix::mount::mount(
            "proc",
            &target,
            "proc",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"",
        )
        .step("proc")?;
    }
    for m in &plan.mounts {
        let target = inside(stage, &m.at);
        if m.host.is_dir() {
            fs::create_dir_all(&target).step("bind target dir")?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).step("bind target parent")?;
            }
            // an earlier bind may show the file already (read-only, or the app's own): created only when missing, never truncated
            if fs::symlink_metadata(&target).is_err() {
                fs::File::create(&target).step("bind target file")?;
            }
        }
        // the source named: a missing one is a path the zygote's view lacks
        rustix::mount::mount_bind_recursive(&m.host, &target)
            .map_err(|e| {
                let e = std::io::Error::from(e);
                std::io::Error::new(e.kind(), format!("{}: {e}", m.host.display()))
            })
            .step("bind")?;
        if m.grant == Grant::Ro {
            let flags = kept_flags(&target).step("statvfs bind")?;
            rustix::mount::mount_remount(
                &target,
                MountFlags::BIND | MountFlags::RDONLY | flags,
                "",
            )
            .step("remount bind ro")?;
        }
    }
    for t in &plan.tmpfs {
        let target = inside(stage, t);
        fs::create_dir_all(&target).step("tmpfs dir")?;
        rustix::mount::mount(
            "tmpfs",
            &target,
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV,
            c"mode=1777",
        )
        .step("tmpfs")?;
    }
    for d in &plan.devpts {
        let target = inside(stage, d);
        fs::create_dir_all(&target).step("devpts dir")?;
        // bwrap's `--dev` options (bubblewrap.c SETUP_MOUNT_DEV): no tty group in the namespace, so no gid=
        rustix::mount::mount(
            "devpts",
            &target,
            "devpts",
            MountFlags::NOSUID | MountFlags::NOEXEC,
            c"newinstance,ptmxmode=0666,mode=620",
        )
        .step("devpts")?;
    }
    for (at, content) in &plan.files {
        let target = inside(stage, at);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).step("file parent")?;
        }
        fs::write(&target, content).step("file")?;
    }
    for (at, to) in &plan.links {
        let target = inside(stage, at);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).step("link parent")?;
        }
        std::os::unix::fs::symlink(to, &target).step("link")?;
    }
    let old = stage.join(OLD_ROOT);
    fs::create_dir(&old).step("old root dir")?;
    rustix::process::pivot_root(stage, &old).step("pivot_root")?;
    std::env::set_current_dir("/").step("chdir /")?;
    let old = Path::new("/").join(OLD_ROOT);
    rustix::mount::unmount(&old, UnmountFlags::DETACH).step("detach old root")?;
    fs::remove_dir(&old).step("remove old root dir")?;
    // the root tmpfs itself read-only: only binds and tmpfs dirs are writable
    let flags = kept_flags(Path::new("/")).step("statvfs /")?;
    rustix::mount::mount_remount("/", MountFlags::RDONLY | flags, "").step("remount / ro")?;
    if let Some(cwd) = &plan.cwd {
        std::env::set_current_dir(cwd).step("chdir cwd")?;
    }
    Ok(())
}
