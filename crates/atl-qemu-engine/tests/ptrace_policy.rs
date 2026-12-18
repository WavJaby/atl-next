// SPDX-License-Identifier: AGPL-3.0-or-later
//! The guest-ptrace passthrough's app boundary against a live kernel: a process of another cgroup (another app) is refused before the syscall and stays untraced, a process of the caller's cgroup (its own app) is attached.
//! The cgroup table is a fake (a test cannot create cgroups); the target is a real forked process, so a refusal is the policy's and not the kernel's (the kernel would allow a same-uid child).

use atl_qemu_engine::ptrace::{Host, ptrace, set_ptracer};

const PTRACE_ATTACH: u64 = 16;
const PTRACE_SEIZE: u64 = 0x4206;
const PTRACE_DETACH: u64 = 17;
const PTRACE_CONT: u64 = 7;
const PTRACE_GETSIGINFO: u64 = 0x4202;
const PTRACE_SETSIGINFO: u64 = 0x4203;
const PTRACE_PEEKDATA: u64 = 2;

/// The guest's number for SIGUSR2 in these tests (QEMU's tables map guest and host numbers apart).
const GUEST_USR2: i32 = 50;

/// Every process is in `0::/app/a`, except `other`, which is in `0::/app/b`. The guest numbers SIGUSR2 as [`GUEST_USR2`].
struct Apps {
    other: i32,
}

impl Host for Apps {
    fn cgroup(&self, pid: i32) -> Option<String> {
        std::fs::metadata(format!("/proc/{pid}")).ok()?;
        Some(
            if pid == self.other {
                "0::/app/b"
            } else {
                "0::/app/a"
            }
            .to_owned(),
        )
    }

    fn to_host_signal(&self, sig: i32) -> i32 {
        if sig == GUEST_USR2 {
            libc::SIGUSR2
        } else {
            sig
        }
    }

    fn to_target_signal(&self, sig: i32) -> i32 {
        if sig == libc::SIGUSR2 {
            GUEST_USR2
        } else {
            sig
        }
    }
}

/// Waits for the child's next state change (a stop, or its end) and returns its wait status.
fn wait_stop(child: &Child, status: &mut i32) {
    // SAFETY: waitpid on our own traced child with a valid status pointer.
    let pid = unsafe { libc::waitpid(child.0, status, libc::__WALL) };
    assert_eq!(pid, child.0);
}

/// A forked child that sleeps until killed; reaped on drop.
struct Child(i32);

impl Child {
    fn spawn() -> Self {
        // SAFETY: fork in a test; the child only pauses (async-signal-safe) until killed.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            loop {
                // SAFETY: pause has no preconditions.
                unsafe { libc::pause() };
            }
        }
        assert!(pid > 0, "fork");
        Self(pid)
    }

    fn tracer(&self) -> i32 {
        let status =
            std::fs::read_to_string(format!("/proc/{}/status", self.0)).expect("child status");
        status
            .lines()
            .find_map(|l| l.strip_prefix("TracerPid:"))
            .and_then(|v| v.trim().parse().ok())
            .expect("TracerPid line")
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // SAFETY: kill and waitpid on our own child.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}

#[test]
fn another_apps_process_is_refused_and_stays_untraced() {
    let child = Child::spawn();
    let host = Apps { other: child.0 };
    let pid = child.0 as u64;
    for request in [PTRACE_ATTACH, PTRACE_SEIZE, PTRACE_PEEKDATA, PTRACE_DETACH] {
        assert_eq!(
            ptrace(&host, request, pid, 0, 0),
            -i64::from(libc::EPERM),
            "request {request:#x}"
        );
    }
    assert_eq!(
        set_ptracer(&host, pid),
        -i64::from(libc::EPERM),
        "PR_SET_PTRACER names another app"
    );
    assert_eq!(child.tracer(), 0, "the kernel never saw a request");
}

#[test]
fn the_callers_own_app_is_attached() {
    let child = Child::spawn();
    let host = Apps { other: 0 };
    let attach = ptrace(&host, PTRACE_ATTACH, child.0 as u64, 0, 0);
    if attach == -i64::from(libc::EPERM) || attach == -i64::from(libc::ENOSYS) {
        // the host denies ptrace outright (a container's seccomp, Yama scope 3)
        return;
    }
    assert_eq!(attach, 0);
    // SAFETY: gettid has no preconditions: the tracer is the calling thread.
    assert_eq!(child.tracer(), unsafe { libc::gettid() });
    let mut status = 0;
    wait_stop(&child, &mut status);
    assert_eq!(ptrace(&host, PTRACE_DETACH, child.0 as u64, 0, 0), 0);
    assert_eq!(child.tracer(), 0);
}

extern "C" fn exit_seven(_: libc::c_int) {
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(7) }
}

/// A signal the guest injects (CONT's data) reaches the tracee under the host's number, and `si_signo` of the stop that holds it reads back under the guest's.
#[test]
fn injected_signals_and_siginfo_use_the_guests_numbers() {
    // SAFETY: a handler that only calls _exit, inherited by the child.
    unsafe { libc::signal(libc::SIGUSR2, exit_seven as *const () as libc::sighandler_t) };
    let child = Child::spawn();
    let host = Apps { other: 0 };
    let pid = child.0 as u64;
    let attach = ptrace(&host, PTRACE_ATTACH, pid, 0, 0);
    if attach == -i64::from(libc::EPERM) || attach == -i64::from(libc::ENOSYS) {
        return;
    }
    assert_eq!(attach, 0);
    let mut status = 0;
    wait_stop(&child, &mut status);
    assert_eq!(ptrace(&host, PTRACE_CONT, pid, 0, 0), 0);
    // SAFETY: a signal to our own child; the tracer sees it before the child does.
    unsafe { libc::kill(child.0, libc::SIGUSR2) };
    wait_stop(&child, &mut status);
    assert!(
        libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGUSR2,
        "status {status:#x}"
    );
    let mut info = [0_i32; 32];
    assert_eq!(
        ptrace(&host, PTRACE_GETSIGINFO, pid, 0, info.as_mut_ptr() as u64),
        0
    );
    assert_eq!(
        info[0], GUEST_USR2,
        "si_signo reads in the guest's numbering"
    );
    assert_eq!(
        ptrace(&host, PTRACE_SETSIGINFO, pid, 0, info.as_mut_ptr() as u64),
        -i64::from(libc::EIO)
    );
    // the guest hands the signal back under its own number: the child's handler runs only when it reaches the kernel as SIGUSR2
    assert_eq!(ptrace(&host, PTRACE_CONT, pid, 0, GUEST_USR2 as u64), 0);
    wait_stop(&child, &mut status);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 7,
        "status {status:#x}"
    );
}
