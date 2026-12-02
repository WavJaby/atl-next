// SPDX-License-Identifier: MIT
//! The exec shape: binary `atl-sandbox`, which the broker spawns for every non-zygote-child process. bwrap's process shape, kept for its consumers (program_host_pid, seccomp_death, the harness's pid and comm filters):
//! H, the outer process (the broker's child), enters the namespaces ([`crate::ns`], plus a new pid namespace), forks C and reports C's host pid on the info fd (`{"child-pid": N}`, bwrap's form), then exits with C's status;
//! C = pid 1, the init, builds the root ([`crate::root`]), forks the program P (pid 2), drops its own capabilities and reaps until P ends, then exits with P's status, or 128+n when signal n killed P;
//! P confines itself ([`crate::confine`]) and execs the program.
//! AOSP init's shape (system/core/init): `Service::Start` forks the service (service.cpp:686-688), whose child enters namespaces and sets ids and caps before `execv` (`RunService` service.cpp:530-581);
//! a pid namespace gets its own init that forks once more and reaps until its child is gone (service_utils.cpp `SetUpPidNamespace` :123-150, from `EnterNamespaces` :253), with /proc remounted (:81).
//! Here the init exits as soon as P ends (bwrap's rule): the namespace's other processes die with it, as they would on a device when the service's init exits.
//! Usage: `atl-sandbox --plan N [--info N] [--block N] -- PROGRAM [ARGS]...`; the plan is a [`Plan`] as JSON (a memfd: read from its start). The program inherits the launcher's environment.
//! Exit: the program's status, 128+n on signal n, [`SETUP_FAILED`] when the sandbox could not be built, [`EXEC_FAILED`] when the program could not be exec'd.

use std::ffi::OsString;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;

use rustix::process::{Pid, Signal, WaitOptions, WaitStatus};

use crate::{Error, IdMap, Plan, Step, confine, ns, root};

/// Exit status when the sandbox cannot be built (bad arguments or plan, a refused step): atl-sandbox-stub's value.
pub const SETUP_FAILED: i32 = 2;
/// Exit status when the program cannot be exec'd (AOSP init's child: service.cpp:696 `_exit(127)`, the shell's "not found").
pub const EXEC_FAILED: i32 = 127;
/// The exit status the program's death by signal n becomes (bwrap, and the shell's convention).
const SIGNAL_BASE: i32 = 128;

/// The launcher's descriptors besides the plan.
pub struct Fds {
    /// Gets `{"child-pid": N}`: the init's host pid; with [`IdMap::External`] first `{"unshared": true}`, once H's maps may be written.
    pub info: Option<OwnedFd>,
    /// [`IdMap::External`]: read until a byte or EOF, once the launching side wrote the maps on H's pid.
    pub block: Option<OwnedFd>,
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
    loop {
        let flag = it.next().ok_or("missing `-- PROGRAM`")?;
        if flag == "--" {
            break;
        }
        let slot = match flag.to_str() {
            Some("--plan") => &mut plan,
            Some("--info") => &mut info,
            Some("--block") => &mut block,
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
    Ok(Args {
        plan,
        fds: Fds { info, block },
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
pub fn run(plan: &Plan, fds: Fds, program: &OsString, args: &[OsString]) -> ! {
    let code = outer(plan, fds, program, args).unwrap_or_else(|e| {
        say(&e);
        SETUP_FAILED
    });
    std::process::exit(code)
}

fn outer(plan: &Plan, fds: Fds, program: &OsString, args: &[OsString]) -> Result<i32, Error> {
    // H dies with its launcher too, and the init with H (bwrap's --die-with-parent kills the whole chain)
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
        let line = format!("{{\"child-pid\": {}}}\n", init.as_raw_nonzero());
        std::fs::File::from(info)
            .write_all(line.as_bytes())
            .step("info fd")?;
    }
    loop {
        match rustix::process::waitpid(Some(init), WaitOptions::empty()) {
            Ok(Some((_, status))) if status.stopped() || status.continued() => {}
            Ok(Some((_, status))) => return Ok(exit_code(status)),
            Ok(None) => {}
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e).step("wait init"),
        }
    }
}

/// C, pid 1 of the new pid namespace: the root, then P, then reaping. Returns only to exit.
fn init_main(plan: &Plan, program: &OsString, args: &[OsString]) -> Result<i32, Error> {
    // the sandbox ends with its launcher: H's death kills the init, and the init's death the namespace (bwrap's --die-with-parent)
    rustix::process::set_parent_process_death_signal(Some(Signal::KILL)).step("pdeathsig")?;
    root::build(plan)?;
    let Some(child) = fork()? else {
        let e = program_main(plan, program, args);
        say(&e);
        std::process::exit(if e.step == "exec" {
            EXEC_FAILED
        } else {
            SETUP_FAILED
        })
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
        if let Some(abi) = confined.landlock_abi {
            say(&format!("landlock abi={abi}"));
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
