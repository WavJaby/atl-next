// SPDX-License-Identifier: AGPL-3.0-or-later
//! The exec shape: binary `atl-sandbox`, which the broker spawns for every non-zygote-child process. The process shape kept for its consumers (program_host_pid, seccomp_death, the harness's pid and comm filters):
//! H, the outer process (the broker's child), enters the namespaces ([`crate::ns`], plus a new pid namespace), forks C and reports C's host pid and pidfd on the info fd (`{"child-pid": N}`, [`read_info`]), then exits with C's status;
//! C = pid 1, the init, builds the root ([`crate::root`]), forks the program P (pid 2), drops its own capabilities and reaps until P ends, then exits with P's status, or 128+n when signal n killed P;
//! P confines itself ([`crate::confine`]) and execs the program.
//! AOSP init's shape (system/core/init): `Service::Start` forks the service (service.cpp:686-688), whose child enters namespaces and sets ids and caps before `execv` (`RunService` service.cpp:530-581);
//! a pid namespace gets its own init that forks once more and reaps until its child is gone (service_utils.cpp `SetUpPidNamespace` :123-150, from `EnterNamespaces` :253), with /proc remounted (:81).
//! Here the init exits as soon as P ends (as the former launcher did): the namespace's other processes die with it, as they would on a device when the service's init exits.
//! Joined shape ([`Join`]: a web process inside its app): J, the broker's child, joins the other sandbox's pid namespace and a private copy of its mount view, then forks H, which goes on as above.
//! Usage: `atl-sandbox --plan N [--info N] [--block N] [--join-pid N --join-mnt N [--join-cgroup N]] -- PROGRAM [ARGS]...`; the plan is a [`Plan`] as JSON (a memfd: read from its start). The program inherits the launcher's environment.
//! Exit: the program's status, 128+n on signal n, [`SETUP_FAILED`] when the sandbox could not be built, [`LANDLOCK_NOT_ENFORCED`] when its Landlock ruleset is not enforced, [`EXEC_FAILED`] when the program could not be exec'd; [`describe_exit`] reads them back.

use std::ffi::OsString;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use rustix::process::{Pid, Signal, WaitOptions, WaitStatus};

use crate::{Error, IdMap, Plan, Step, confine, ns, root};

/// Exit status when the sandbox cannot be built (bad arguments or plan, a refused step): the former stub stage's value.
pub const SETUP_FAILED: i32 = 2;
/// Exit status when the Landlock layer is not enforced: the mode is `Required` and the kernel has no Landlock, or the kernel did not enforce the ruleset in any mode ([`confine::NOT_ENFORCED_STEP`]).
/// Its own status so the launching side names the cause from the status alone, not from a log line.
pub const LANDLOCK_NOT_ENFORCED: i32 = 3;
/// Exit status when the program cannot be exec'd (AOSP init's child: service.cpp:696 `_exit(127)`, the shell's "not found").
pub const EXEC_FAILED: i32 = 127;
/// The exit status the program's death by signal n becomes (the shell's convention).
const SIGNAL_BASE: i32 = 128;

/// The exit status of a program's setup that failed at `step`.
fn setup_status(step: &str) -> i32 {
    match step {
        "exec" => EXEC_FAILED,
        confine::NOT_ENFORCED_STEP => LANDLOCK_NOT_ENFORCED,
        _ => SETUP_FAILED,
    }
}

/// What an `atl-sandbox` exit status `code` means, for the error of a launcher that ended: the statuses above by name, 128+n as signal n (a seccomp kill is SIGSYS), any other as the program's own status.
pub fn describe_exit(code: i32) -> String {
    match code {
        SETUP_FAILED => format!(
            "exit status {code}: atl-sandbox could not build the sandbox (its stderr line says which step)"
        ),
        LANDLOCK_NOT_ENFORCED => format!(
            "exit status {code}: Landlock is not enforced (`--landlock required` fails on a kernel without it; `--landlock when-available` starts without that layer)"
        ),
        EXEC_FAILED => format!("exit status {code}: the program could not be exec'd"),
        c if c > SIGNAL_BASE && c < SIGNAL_BASE + 65 => {
            let signal = c - SIGNAL_BASE;
            let seccomp = if signal == libc::SIGSYS {
                " (a seccomp kill: the program called a syscall outside its allow-list)"
            } else {
                ""
            };
            format!("exit status {code}: the program died of signal {signal}{seccomp}")
        }
        c => format!("exit status {c}"),
    }
}

/// The launcher's descriptors besides the plan.
pub struct Fds {
    /// A `SOCK_SEQPACKET` socket, one record per message ([`read_info`]): `{"child-pid": N}`, the init's host pid, carrying the init's pidfd (SCM_RIGHTS); with [`IdMap::External`] first
    /// `{"unshared": true}`, once H's maps may be written.
    pub info: Option<OwnedFd>,
    /// [`IdMap::External`]: read until a byte or EOF, once the launching side wrote the maps on H's pid.
    pub block: Option<OwnedFd>,
    pub join: Option<Join>,
}

/// Another sandbox to start inside (atl-broker webspawn: a web process inside its app). WebKit takes the web process's pid from SCM credentials and asserts it non-zero, which holds only for a pid
/// the app's pid namespace sees; and the plan's binds are paths of the app's view, so nothing the app cannot see is shown. The info line's pid is then one of that pid namespace.
pub struct Join {
    /// The pid namespace the new one is a child of.
    pub pid: OwnedFd,
    /// The mount namespace whose view the plan's sources are paths of.
    pub mnt: OwnedFd,
    /// A cgroup's `cgroup.procs`, opened for writing by the launching side: joined before anything forks, so all the sandbox starts ends with that cgroup.
    pub cgroup: Option<OwnedFd>,
}

/// One parsed command line.
struct Args {
    plan: Plan,
    fds: Fds,
    program: OsString,
    args: Vec<OsString>,
}

fn say(what: &dyn std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "atl-sandbox: {what}");
}

/// Takes descriptor `n` from the command line: it must be open; close-on-exec is set so the program never inherits it.
#[allow(unsafe_code)]
fn adopt(n: &OsString) -> Result<OwnedFd, String> {
    let n: i32 = n
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 2)
        .ok_or_else(|| format!("fd {n:?}: not a descriptor number above 2"))?;
    // SAFETY: probed open below before any use; the launcher owns the descriptors its command line names, nothing else in this single-threaded process holds them
    let fd = unsafe { OwnedFd::from_raw_fd(n) };
    match rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC) {
        Ok(()) => Ok(fd),
        Err(e) => {
            // not open, so not ours to close
            std::mem::forget(fd);
            Err(format!("fd {n}: {e}"))
        }
    }
}

fn parse(mut it: impl Iterator<Item = OsString>) -> Result<Args, String> {
    let (mut plan, mut info, mut block) = (None, None, None);
    let (mut join_pid, mut join_mnt, mut join_cgroup) = (None, None, None);
    loop {
        let flag = it.next().ok_or("missing `-- PROGRAM`")?;
        if flag == "--" {
            break;
        }
        let slot = match flag.to_str() {
            Some("--plan") => &mut plan,
            Some("--info") => &mut info,
            Some("--block") => &mut block,
            Some("--join-pid") => &mut join_pid,
            Some("--join-mnt") => &mut join_mnt,
            Some("--join-cgroup") => &mut join_cgroup,
            _ => return Err(format!("unknown argument {flag:?}")),
        };
        let n = it.next().ok_or_else(|| format!("{flag:?} needs a fd"))?;
        *slot = Some(adopt(&n)?);
    }
    let mut file = std::fs::File::from(plan.ok_or("missing --plan")?);
    let mut json = Vec::new();
    file.rewind()
        .and_then(|_| file.read_to_end(&mut json))
        .map_err(|e| format!("plan fd: {e}"))?;
    let plan: Plan = serde_json::from_slice(&json).map_err(|e| format!("plan: {e}"))?;
    if (plan.id_map == IdMap::External) != block.is_some() {
        return Err("--block goes with external id maps, and only with them".into());
    }
    if block.is_some() && info.is_none() {
        return Err("--block needs --info: the maps' writer waits for its unshared line".into());
    }
    let join = match (join_pid, join_mnt, join_cgroup) {
        (None, None, None) => None,
        (Some(pid), Some(mnt), cgroup) => Some(Join { pid, mnt, cgroup }),
        _ => {
            return Err(
                "--join-pid and --join-mnt go together, --join-cgroup only with them".into(),
            );
        }
    };
    if join.is_some() && block.is_some() {
        return Err("a joined sandbox maps its own ids: no --block".into());
    }
    Ok(Args {
        plan,
        fds: Fds { info, block, join },
        program: it.next().ok_or("missing PROGRAM after --")?,
        args: it.collect(),
    })
}

/// The `atl-sandbox` binary: parses its command line and runs [`run`].
pub fn main() -> ! {
    match parse(std::env::args_os().skip(1)) {
        Ok(a) => run(&a.plan, a.fds, &a.program, &a.args),
        Err(e) => {
            say(&e);
            std::process::exit(SETUP_FAILED)
        }
    }
}

/// A wait status as an exit status: the code, or 128+n for signal n.
fn exit_code(status: WaitStatus) -> i32 {
    match (status.exit_status(), status.terminating_signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => SIGNAL_BASE + signal,
        (None, None) => SETUP_FAILED,
    }
}

/// fork(2). The launcher is single-threaded (its own main, no thread started), so either side may run any code.
#[allow(unsafe_code)]
fn fork() -> Result<Option<Pid>, Error> {
    // SAFETY: single-threaded caller, see above
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()).step("fork"),
        0 => Ok(None),
        n => Ok(Pid::from_raw(n)),
    }
}

/// Runs `program` with `args` in `plan`'s sandbox and exits with its status. H's part; C and P never return either.
pub fn run(plan: &Plan, mut fds: Fds, program: &OsString, args: &[OsString]) -> ! {
    let code = match fds.join.take() {
        None => outer(plan, fds, program, args),
        Some(j) => joined(plan, j, fds, program, args),
    }
    .unwrap_or_else(|e| {
        say(&e);
        SETUP_FAILED
    });
    std::process::exit(code)
}

/// linux/nsfs.h `NS_GET_USERNS` = `_IO(0xb7, 0x1)`: a new fd of the user namespace owning a namespace.
const NS_GET_USERNS: libc::c_ulong = 0xb701;

/// The user namespace owning namespace `ns` (ioctl_ns(2)).
#[allow(unsafe_code)]
fn owner_userns(ns: &OwnedFd) -> Result<OwnedFd, Error> {
    use std::os::fd::AsRawFd;
    // SAFETY: NS_GET_USERNS takes no argument and returns a new fd or -1; `ns` is open for the call's duration
    let r = unsafe { libc::ioctl(ns.as_raw_fd(), NS_GET_USERNS) };
    if r < 0 {
        return Err(std::io::Error::last_os_error()).step("NS_GET_USERNS");
    }
    // SAFETY: a successful NS_GET_USERNS returns a new fd this process now owns
    Ok(unsafe { OwnedFd::from_raw_fd(r) })
}

/// J, the launcher of a sandbox inside another ([`Join`]): joins its cgroup, the user namespace owning its pid namespace (which setns(pid) needs: CAP_SYS_ADMIN over the owner, pidns_install),
/// the pid namespace, and a private copy of its mount view ([`private_view`]); then forks H, which goes on as [`outer`] does, so H's new pid namespace is a child of the joined one.
/// H, not J: setns(pid) moves only J's children (pid_namespaces(7)), and J itself may not create a pid namespace (copy_pid_ns: EINVAL while pid_for_children is not its own).
/// Single-threaded, which setns(CLONE_NEWUSER) needs. J holds every capability over the joined namespaces while it waits; H's unshare and P's confine end them for the sandbox.
fn joined(
    plan: &Plan,
    j: Join,
    fds: Fds,
    program: &OsString,
    args: &[OsString],
) -> Result<i32, Error> {
    rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).step("pdeathsig")?;
    if let Some(cgroup) = &j.cgroup {
        // "0" = the writing process (cgroup v2 cgroup.procs), before any fork: every process of the sandbox is born in it
        rustix::io::write(cgroup, b"0").step("join cgroup")?;
    }
    let owner = owner_userns(&j.pid)?;
    rustix::thread::move_into_link_name_space(
        owner.as_fd(),
        Some(rustix::thread::LinkNameSpaceType::User),
    )
    .step("join the pid namespace's owner")?;
    rustix::thread::move_into_link_name_space(
        j.pid.as_fd(),
        Some(rustix::thread::LinkNameSpaceType::ProcessID),
    )
    .step("join pid namespace")?;
    private_view(&j.mnt, &owner)?;
    drop((j, owner));
    let Some(h) = fork()? else {
        let code = outer(plan, fds, program, args).unwrap_or_else(|e| {
            say(&e);
            SETUP_FAILED
        });
        std::process::exit(code)
    };
    drop(fds);
    wait_for(h, "wait outer")
}

/// Joins a private copy of the mount view `mnt` with every mount below `/proc` detached. Private: an unmount in a shared peer would reach the joined sandbox's view.
/// Detached: a fresh procfs in a new user namespace is refused while the view's procfs has something mounted over an entry (mount_too_revealing), e.g. atld's guest cpuinfo; the program is host code,
/// so the host's entries are its truth.
/// The copy is made by a helper K in the user namespace owning `mnt`: a copy made from any other user namespace locks every mount (MNT_LOCKED, so nothing under one can show), and a locked mount
/// cannot be unmounted (EINVAL). That is the zygote route: the app's pid namespace is owned by the zygote's user namespace (`joined`, J's now), its mount namespace by the app's own, a child of it.
/// J stays in `joined` (H's user namespace must be a child of it: create_pid_namespace; the app's own refuses one below it), joins K's copy (setns(pidfd), CAP_SYS_ADMIN over the child), ends K.
fn private_view(mnt: &OwnedFd, joined: &OwnedFd) -> Result<(), Error> {
    let owner = owner_userns(mnt)?;
    let same = {
        let (a, b) = (
            rustix::fs::fstat(&owner).step("fstat")?,
            rustix::fs::fstat(joined).step("fstat")?,
        );
        (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
    };
    let Some(k) = fork()? else {
        let r = (|| {
            rustix::process::set_parent_process_death_signal(Some(Signal::KILL))
                .step("pdeathsig")?;
            // setns into the caller's own user namespace is EINVAL
            if !same {
                rustix::thread::move_into_link_name_space(
                    owner.as_fd(),
                    Some(rustix::thread::LinkNameSpaceType::User),
                )
                .step("join the view's owner")?;
            }
            rustix::thread::move_into_link_name_space(
                mnt.as_fd(),
                Some(rustix::thread::LinkNameSpaceType::Mount),
            )
            .step("join the view")?;
            detach_proc_mounts()
        })();
        if let Err(e) = r {
            say(&e);
            std::process::exit(SETUP_FAILED)
        }
        // stopped = the copy is ready; J joins it, then kills this process
        let _ = rustix::process::kill_process(rustix::process::getpid(), Signal::STOP);
        std::process::exit(0)
    };
    let ready = match rustix::process::waitpid(Some(k), WaitOptions::UNTRACED) {
        Ok(Some((_, s))) => s.stopped(),
        _ => false,
    };
    let joined_copy = if ready {
        rustix::process::pidfd_open(k, rustix::process::PidfdFlags::empty())
            .and_then(|fd| {
                rustix::thread::move_into_thread_name_spaces(
                    fd.as_fd(),
                    rustix::thread::ThreadNameSpaceType::MOUNT,
                )
            })
            .step("join the private view")
    } else {
        // its line above names why
        Err(std::io::Error::other(
            "the view's helper ended before its copy was made",
        ))
        .step("private view")
    };
    let _ = rustix::process::kill_process(k, Signal::KILL);
    let _ = wait_for(k, "reap view helper");
    joined_copy
}

/// The copy of the current view, made private, with every mount below `/proc` detached, deepest first.
fn detach_proc_mounts() -> Result<(), Error> {
    #[allow(unsafe_code)]
    // SAFETY: no FILES flag: the fd table stays shared with nothing (single-threaded caller)
    unsafe { rustix::thread::unshare_unsafe(rustix::thread::UnshareFlags::NEWNS) }
        .step("unshare mount namespace")?;
    rustix::mount::mount_change(
        "/",
        rustix::mount::MountPropagationFlags::PRIVATE | rustix::mount::MountPropagationFlags::REC,
    )
    .step("make the copy private")?;
    let info = std::fs::read_to_string("/proc/self/mountinfo").step("mountinfo")?;
    let mut below: Vec<String> = info
        .lines()
        .filter_map(|l| l.split(' ').nth(4).map(unescape))
        .filter(|p| p.starts_with("/proc/"))
        .collect();
    // deepest first, and a point mounted twice comes off twice
    below.sort_by_key(|p| std::cmp::Reverse(p.matches('/').count()));
    for p in below {
        if let Err(e) = rustix::mount::unmount(p.as_str(), rustix::mount::UnmountFlags::DETACH) {
            say(&format!("detaching {p}"));
            return Err(e).step("detach a mount below /proc");
        }
    }
    Ok(())
}

/// A mountinfo path field: space, tab, newline and backslash are written as `\ooo` octal (proc_pid_mountinfo(5), the kernel's mangle()).
fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match (b[i], oct) {
            (b'\\', Some(d)) => {
                out.push(d.iter().fold(0u8, |n, c| n.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Waits for `pid` (H, or the init) and returns its status as an exit status.
fn wait_for(pid: Pid, step: &'static str) -> Result<i32, Error> {
    loop {
        match rustix::process::waitpid(Some(pid), WaitOptions::empty()) {
            Ok(Some((_, status))) if status.stopped() || status.continued() => {}
            Ok(Some((_, status))) => return Ok(exit_code(status)),
            Ok(None) => {}
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e).step(step),
        }
    }
}

fn outer(plan: &Plan, fds: Fds, program: &OsString, args: &[OsString]) -> Result<i32, Error> {
    // H dies with its launcher too, and the init with H (die-with-parent: the whole chain dies with its launcher)
    rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).step("pdeathsig")?;
    ns::enter(
        plan,
        Some(ns::Exec {
            block: fds.block.as_ref().map(AsFd::as_fd),
            info: fds.info.as_ref().map(AsFd::as_fd),
        }),
    )?;
    drop(fds.block);
    let Some(init) = fork()? else {
        drop(fds.info);
        let code = init_main(plan, program, args).unwrap_or_else(|e| {
            say(&e);
            SETUP_FAILED
        });
        std::process::exit(code)
    };
    if let Some(info) = fds.info {
        // opened here, by the init's parent, before any wait: an unreaped child's pid cannot be freed, so the pidfd names the init however soon it ends.
        // A pidfd_open by the launching side after this line raced the reap (ESRCH, or a reused pid's process).
        let pidfd = rustix::process::pidfd_open(init, rustix::process::PidfdFlags::empty())
            .step("init pidfd")?;
        let line = format!("{{\"child-pid\": {}}}\n", init.as_raw_nonzero());
        send_info(&info, line.as_bytes(), pidfd.as_fd()).step("info fd")?;
    }
    wait_for(init, "wait init")
}

/// Sends one info record carrying `fd`.
fn send_info(info: impl AsFd, record: &[u8], fd: BorrowedFd<'_>) -> std::io::Result<()> {
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let fds = [fd];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(std::io::Error::other("pidfd over the control buffer"));
    }
    let n = sendmsg(
        info,
        &[std::io::IoSlice::new(record)],
        &mut ancillary,
        SendFlags::empty(),
    )?;
    if n == record.len() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "info took {n} of {} bytes",
            record.len()
        )))
    }
}

/// The largest info record [`read_info`] takes; a record is one short JSON line.
const MAX_INFO: usize = 256;

/// The next record of the launcher's info socket ([`Fds::info`]) and the descriptors it carries (close-on-exec): the child-pid record carries the init's pidfd.
/// Blocks until one comes; EOF (`UnexpectedEof`) once every holder of the launcher's end is gone, e.g. the launcher ended before its record (its stderr line names why).
pub fn read_info(info: impl AsFd) -> std::io::Result<(String, Vec<OwnedFd>)> {
    let mut buf = [0u8; MAX_INFO];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let got = recvmsg(
        info,
        &mut [std::io::IoSliceMut::new(&mut buf)],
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
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    }
    if got
        .flags
        .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(std::io::Error::other(format!(
            "info record over {MAX_INFO} bytes or 1 descriptor"
        )));
    }
    Ok((String::from_utf8_lossy(&buf[..got.bytes]).into_owned(), fds))
}

/// C, pid 1 of the new pid namespace: the root, then P, then reaping. Returns only to exit.
fn init_main(plan: &Plan, program: &OsString, args: &[OsString]) -> Result<i32, Error> {
    // the sandbox ends with its launcher: H's death kills the init, and the init's death the namespace (die-with-parent)
    rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).step("pdeathsig")?;
    root::build(plan)?;
    let Some(child) = fork()? else {
        let e = program_main(plan, program, args);
        say(&e);
        std::process::exit(setup_status(e.step))
    };
    // the init runs nothing of the program's: it keeps no capability and gains none
    rustix::thread::set_no_new_privs(true).step("init no_new_privs")?;
    confine::drop_capabilities(0)?;
    loop {
        match rustix::process::wait(WaitOptions::empty()) {
            Ok(Some((pid, status))) if pid == child => return Ok(exit_code(status)),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e).step("reap"),
        }
    }
}

/// P, pid 2: session, ids, confinement, exec. Returns only the error that stopped it.
fn program_main(plan: &Plan, program: &OsString, args: &[OsString]) -> Error {
    let r = (|| {
        if plan.new_session {
            rustix::process::setsid().step("setsid")?;
        }
        if plan.id_map == IdMap::External && rustix::process::getuid().as_raw() != plan.uid {
            // the maps' writer made H whoever its maps say; the program is `uid`, its kept capabilities surviving the switch
            rustix::thread::set_keep_capabilities(true).step("keep caps")?;
            let gid = rustix::process::Gid::from_raw(plan.uid);
            let uid = rustix::process::Uid::from_raw(plan.uid);
            rustix::thread::set_thread_res_gid(gid, gid, gid).step("setresgid")?;
            rustix::thread::set_thread_res_uid(uid, uid, uid).step("setresuid")?;
            // 0 -> nonzero clears effective (capabilities(7)); confine's bounding-set drop needs CAP_SETPCAP effective, so raise permitted back
            let sets = rustix::thread::capabilities(None).step("capget")?;
            rustix::thread::set_capabilities(
                None,
                rustix::thread::CapabilitySets {
                    effective: sets.permitted,
                    ..sets
                },
            )
            .step("capset effective")?;
        }
        let confined = confine::confine(plan)?;
        match confined.landlock {
            confine::Effect::Abi(abi) => say(&format!("landlock abi={abi}")),
            confine::Effect::Absent => say(&confine::ABSENT_LINE),
            confine::Effect::Off => {}
        }
        Ok::<(), Error>(())
    })();
    if let Err(e) = r {
        return e;
    }
    #[expect(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "the sandbox's own last step: it replaces itself with the program, inside the sandbox it built"
    )]
    let e = std::process::Command::new(program).args(args).exec();
    Error {
        step: "exec",
        source: std::io::Error::new(e.kind(), format!("{}: {e}", program.to_string_lossy())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused Landlock enforcement has its own status; a failed exec and any other failed step keep theirs. Break: mapping the enforce step to SETUP_FAILED fails the first row.
    #[test]
    fn a_setup_step_picks_its_exit_status() {
        for (step, want) in [
            ("landlock enforce", 3),
            ("exec", 127),
            ("landlock rule", 2),
            ("capset effective", 2),
        ] {
            assert_eq!(setup_status(step), want, "{step}");
        }
        assert_eq!(
            setup_status(confine::NOT_ENFORCED_STEP),
            LANDLOCK_NOT_ENFORCED
        );
    }

    /// The description names each status and a signal's number; a seccomp kill (SIGSYS, 31 on every arch we ship) says so, another signal does not.
    #[test]
    fn describe_exit_names_the_status_or_the_signal() {
        let d = describe_exit(2);
        assert!(
            d.starts_with("exit status 2:") && d.contains("could not build"),
            "{d}"
        );
        let d = describe_exit(3);
        assert!(
            d.contains("Landlock is not enforced") && d.contains("when-available"),
            "{d}"
        );
        let d = describe_exit(127);
        assert!(d.contains("exec"), "{d}");
        let d = describe_exit(128 + 31);
        assert!(d.contains("signal 31") && d.contains("seccomp"), "{d}");
        let d = describe_exit(128 + 9);
        assert!(d.contains("signal 9") && !d.contains("seccomp"), "{d}");
        assert_eq!(describe_exit(0), "exit status 0");
        assert_eq!(describe_exit(42), "exit status 42");
    }
}
