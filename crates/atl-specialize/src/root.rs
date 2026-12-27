// SPDX-License-Identifier: AGPL-3.0-or-later
//! The new root: a tmpfs on the stage dir; a fresh procfs, tmpfs dirs, devpts instances and the plan's binds from the zygote's view, ancestors before descendants ([`ordered`]; binds recursive: the zygote's mounts are locked in the new user namespace, and a locked tree binds only whole);
//! then `pivot_root` and the old root detached.
//! A read-only bind is remounted with the source's locked flags kept (nosuid, nodev, noexec, atime): a remount that clears one is refused (EPERM) in a user namespace.

use std::fs;
use std::path::{Path, PathBuf};

use rustix::fs::StatVfsMountFlags as Vfs;
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};

use crate::{Error, Grant, Plan, Step};

/// Where the old root sits between `pivot_root` and its detach.
const OLD_ROOT: &str = ".old-root";
/// Where a [`Plan::files`] content sits when a bind already shows a file at its path.
const ASIDE: &str = ".atl-files";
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
    for op in ordered(plan) {
        match op {
            Op::Proc => {
                // the caller's own pid namespace's procfs, owned by the new user namespace (AOSP init SetUpMountNamespace remounts /proc the same way, service_utils.cpp:81)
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
            Op::Tmpfs(t) => {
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
            Op::Devpts(d) => {
                let target = inside(stage, d);
                fs::create_dir_all(&target).step("devpts dir")?;
                // The `--dev` options (bubblewrap.c SETUP_MOUNT_DEV): no tty group in the namespace, so no gid=
                rustix::mount::mount(
                    "devpts",
                    &target,
                    "devpts",
                    MountFlags::NOSUID | MountFlags::NOEXEC,
                    c"newinstance,ptmxmode=0666,mode=620",
                )
                .step("devpts")?;
            }
            Op::Bind(m) => bind(stage, m)?,
        }
    }
    files_and_links(plan, stage)?;
    finish(plan, stage)
}

/// One mount of the new root.
enum Op<'a> {
    Proc,
    Tmpfs(&'a Path),
    Devpts(&'a Path),
    Bind(&'a crate::Mount),
}

/// Every mount, a target's ancestors before it (stable sort by path depth; at one depth fresh filesystems before binds, binds in plan order): a mount never hides a deeper one.
/// So a file bound over a /proc entry (atld's guest cpuinfo) covers the fresh procfs's, nodes bound into a /dev tmpfs sit in a dir the process may list, a devpts instance covers a bound /dev's.
fn ordered(plan: &Plan) -> Vec<Op<'_>> {
    let proc = plan.proc.then_some(Op::Proc);
    let mut ops: Vec<Op<'_>> = proc
        .into_iter()
        .chain(plan.tmpfs.iter().map(|t| Op::Tmpfs(t)))
        .chain(plan.devpts.iter().map(|d| Op::Devpts(d)))
        .chain(plan.mounts.iter().map(Op::Bind))
        .collect();
    ops.sort_by_key(|op| {
        match op {
            Op::Proc => Path::new(PROC),
            Op::Tmpfs(p) | Op::Devpts(p) => p,
            Op::Bind(m) => m.at.as_path(),
        }
        .components()
        .count()
    });
    ops
}

/// One recursive bind, remounted read-only for [`Grant::Ro`] and [`Grant::Search`].
fn bind(stage: &Path, m: &crate::Mount) -> Result<(), Error> {
    {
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
        if matches!(m.grant, Grant::Ro | Grant::Search) {
            let flags = kept_flags(&target).step("statvfs bind")?;
            rustix::mount::mount_remount(
                &target,
                MountFlags::BIND | MountFlags::RDONLY | flags,
                "",
            )
            .step("remount bind ro")?;
        }
    }
    Ok(())
}

/// The plan's files and links, written on the root tmpfs. A file a bind already shows (the host's `/etc/passwd` under a bound `/etc`) cannot be written there: the content sits in [`ASIDE`] and is bound over it.
fn files_and_links(plan: &Plan, stage: &Path) -> Result<(), Error> {
    for (i, (at, content)) in plan.files.iter().enumerate() {
        let target = inside(stage, at);
        if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
            let dir = stage.join(ASIDE);
            fs::create_dir_all(&dir).step("file aside dir")?;
            let host = dir.join(i.to_string());
            fs::write(&host, content).step("file aside")?;
            bind(
                stage,
                &crate::Mount {
                    host,
                    at: at.clone(),
                    grant: Grant::Ro,
                },
            )?;
            continue;
        }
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
    Ok(())
}

/// `pivot_root` into `stage`, the old root detached, the root tmpfs read-only, the plan's cwd.
fn finish(plan: &Plan, stage: &Path) -> Result<(), Error> {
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
