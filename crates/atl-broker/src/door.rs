// SPDX-License-Identifier: AGPL-3.0-or-later
//! The binder door of adbd's sandbox (plan adbd S3): `adb shell` children are not registered with binderd (adbd is not, and its shell is whatever it forks), so each opens a binder connection of its own through a socket at [`DOOR`]
//! (`atl-binder-driver`'s `connect()` when it inherits no `ATL_BINDER_FD`). The BROKER listens, not binderd: binderd sits in a pid namespace of its own, where SO_PEERCRED reads 0 for the adb sandbox's processes; the broker, in the host's, reads their host pid.
//! A connection is accepted, its peer checked to live in adbd's pid namespace, and registered with binderd as `{uid, host pid, sandboxed, shell context}` over the admin connection with the accepted fd as the control connection; the peer's queued Hello is answered once it is registered.
//! A sandboxed tag gives the peer pid 0 to every other sandbox, as for an app: services in the host namespace read the real host pid. The thread ends when adbd's init exits.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Weak};

use atl_binderd::server::Registration;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::net::{
    AddressFamily, SocketAddrUnix, SocketFlags, SocketType, accept_with, bind, listen, socket_with,
    sockopt::socket_peercred,
};

use crate::{Mount, other};

/// The door's path inside the adb sandbox (`atl_binder_wire::proto::DOOR`, the path `connect()` falls back to).
pub use atl_binderd::server::DOOR;

/// The `atl_diag` interface of the door's counters: `answered` per registered peer, `refused <why>` per peer turned away.
const INTERFACE: &str = "BinderDoor";

/// The broker's admin connection to binderd: one request/answer pair at a time, whoever asks (a spawn, the zygote route, the door's thread).
pub(crate) struct Admin {
    fd: OwnedFd,
    call: Mutex<()>,
}

impl Admin {
    pub(crate) fn new(fd: OwnedFd) -> Self {
        Admin {
            fd,
            call: Mutex::new(()),
        }
    }

    /// Registers the process whose control connection is `control` ([`atl_binderd::server::register`]).
    pub(crate) fn register(&self, control: BorrowedFd<'_>, r: &Registration) -> Result<(), Errno> {
        // a panic elsewhere leaves nothing half-done here: the guard only pairs a send with its answer
        let _pair = self.call.lock().unwrap_or_else(|e| e.into_inner());
        atl_binderd::server::register(self.fd.as_fd(), control, r)
    }

    /// Both directions of the connection shut down: binderd ends ([`crate::Broker::close_admin`]).
    pub(crate) fn shutdown(&self) -> io::Result<()> {
        rustix::net::shutdown(&self.fd, rustix::net::Shutdown::Both).map_err(io::Error::from)
    }
}

/// The door's listening socket at host path `path` (a SEQPACKET socket, mode 0600: the shell's namespace uid maps to the owner).
pub(crate) fn listener(path: &Path) -> io::Result<OwnedFd> {
    // a stale file of an earlier run: the caller's dir is its own, so the path is ours to take
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    bind(&fd, &SocketAddrUnix::new(path)?)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listen(&fd, 16)?;
    Ok(fd)
}

/// The mount that shows the door at [`DOOR`]: read-only (a socket file connects on a read-only mount).
pub(crate) fn mount(host: &Path) -> Mount {
    Mount {
        host: host.to_path_buf(),
        at: PathBuf::from(DOOR),
        writable: false,
    }
}

/// What the thread registers every peer as: adbd's own identity.
pub(crate) struct Tag {
    pub uid: u32,
    pub context: String,
}

/// Whether processes `a` and `b` live in the same pid namespace (the device and inode of their `/proc/<pid>/ns/pid`).
fn same_pid_ns(a: i32, b: i32) -> io::Result<bool> {
    let id = |pid: i32| -> io::Result<(u64, u64)> {
        let m = std::fs::metadata(format!("/proc/{pid}/ns/pid"))?;
        Ok((m.dev(), m.ino()))
    };
    Ok(id(a)? == id(b)?)
}

/// Why `conn`'s peer is turned away, else its host pid: only a process of adbd's pid namespace (`init`'s) may register.
fn peer_of(conn: BorrowedFd<'_>, init: i32) -> Result<i32, &'static str> {
    let pid = socket_peercred(conn)
        .map_err(|_| "no peer credentials")?
        .pid
        .as_raw_nonzero()
        .get();
    match same_pid_ns(pid, init) {
        Ok(true) => Ok(pid),
        Ok(false) => Err("peer outside adbd's pid namespace"),
        Err(_) => Err("peer namespace unreadable"),
    }
}

/// Serves `listener` until `init_pidfd` (adbd's init) turns readable, then removes `path`. A peer that fails a check or its registration is dropped (its connection closes, the driver's connect fails).
/// `admin` is weak: a dropped Broker ends binderd even while adbd runs.
pub(crate) fn serve(
    listener: OwnedFd,
    path: PathBuf,
    init: i32,
    init_pidfd: OwnedFd,
    admin: Weak<Admin>,
    tag: Tag,
) {
    loop {
        let mut fds = [
            PollFd::new(&listener, PollFlags::IN),
            PollFd::new(&init_pidfd, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Err(Errno::INTR) => continue,
            Err(_) => break,
            Ok(_) => {}
        }
        if !fds[1].revents().is_empty() {
            break;
        }
        if fds[0].revents().is_empty() {
            continue;
        }
        let Ok(conn) = accept_with(&listener, SocketFlags::CLOEXEC) else {
            continue;
        };
        let registered = peer_of(conn.as_fd(), init).and_then(|pid| {
            let admin = admin.upgrade().ok_or("broker gone")?;
            admin
                .register(
                    conn.as_fd(),
                    &Registration {
                        uid: tag.uid,
                        host_pid: pid,
                        sandboxed: true,
                        context_manager: false,
                        context: tag.context.clone(),
                    },
                )
                .map_err(|_| "binderd refused the registration")
        });
        match registered {
            Ok(()) => atl_diag::answered(INTERFACE, "registered"),
            Err(why) => atl_diag::refused(INTERFACE, why),
        };
    }
    let _ = std::fs::remove_file(path);
}

/// The error of a door that cannot start.
pub(crate) fn start_error(path: &Path, e: io::Error) -> io::Error {
    other(format!("binder door {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_shares_its_own_pid_namespace() {
        let me = i32::try_from(std::process::id()).unwrap();
        assert!(same_pid_ns(me, me).unwrap());
        // pid 1's namespace is this one's unless the test runs in a container of its own; the self case above is the check, the missing pid the error
        assert!(same_pid_ns(me, i32::MAX).is_err());
    }

    /// The door is a read-only bind of the socket file at the path the driver connects to.
    #[test]
    fn the_door_mount_is_read_only_at_the_driver_path() {
        let m = mount(Path::new("/run/x/door"));
        assert_eq!(m.at, Path::new("/dev/socket/atl_binder"));
        assert_eq!(m.host, Path::new("/run/x/door"));
        assert!(!m.writable);
    }

    /// A listener is a socket file of mode 0600 that a connection reaches; a stale file is replaced.
    #[test]
    fn listener_binds_a_private_socket_and_replaces_a_stale_file() {
        let dir = std::env::temp_dir().join(format!("door-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("door");
        std::fs::write(&path, b"stale").unwrap();
        let l = listener(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        let c = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::connect(&c, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        let conn = accept_with(&l, SocketFlags::CLOEXEC).unwrap();
        // the peer is this process: same namespace as the "init" (itself)
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!(peer_of(conn.as_fd(), me), Ok(me));
        // a peer judged against another namespace's init is turned away (i32::MAX names no process)
        assert!(peer_of(conn.as_fd(), i32::MAX).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
