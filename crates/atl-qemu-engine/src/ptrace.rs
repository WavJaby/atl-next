// SPDX-License-Identifier: AGPL-3.0-or-later
//! Guest ptrace and PR_SET_PTRACER for an app's own process tree (a self-ptrace anti-tamper guard: the main thread names a forked helper its ptracer, the helper attaches to it and waits).
//! QEMU linux-user has no ptrace (ENOSYS) and no PR_SET_PTRACER (EINVAL), so the svc hook ([`crate::trap`]) answers both here, as a pass-through to the host kernel: a guest process is one host process (identity addresses, the host's pids), so the kernel's own tracing and wait statuses are the guest's. Signal numbers differ (QEMU maps the guest's rt signals and SIGABRT onto other host numbers) and are translated with QEMU's tables where one crosses: a signal injected by CONT / DETACH, `si_signo` of GETSIGINFO.
//! The opening is narrow, in three layers:
//! - target: every pid a request names (and a requested ptracer) must live in the caller's cgroup leaf. The broker gives each app one leaf its web processes share, so the check holds the tracer and tracee inside one app, never another app (all apps share one host uid and, on the zygote route, one pid namespace), atld or a host process;
//! - request: only the requests whose meaning does not depend on the tracee's registers. The tracee is a QEMU process whose host registers are not the guest's, so register, single-step, syscall-stop and user-area requests answer EIO; GETSIGINFO is let through (a tracer that forwards signals decides by it; `si_signo` is translated, the rest of the head is one layout on every pair), SETSIGINFO is not (the kernel's answer for an unknown request) instead of host values the guest would misread;
//! - dumpable: `confine` makes every app non-dumpable, and a non-dumpable tracee refuses any tracer. [`set_ptracer`] makes only the calling process dumpable, only when it names a ptracer in its own app. `PR_SET_PTRACER_ANY` names the caller's own process tree, never the uid's other processes (other apps).
//!
//! The pass-through is the raw syscall (argument layout of the kernel's, which the guest's `svc` already uses), so `PTRACE_PEEK*` stores through `data` as the kernel does.

use std::ffi::c_long;

const PTRACE_TRACEME: u64 = 0;
const PTRACE_PEEKTEXT: u64 = 1;
const PTRACE_PEEKDATA: u64 = 2;
const PTRACE_POKETEXT: u64 = 4;
const PTRACE_POKEDATA: u64 = 5;
const PTRACE_CONT: u64 = 7;
const PTRACE_KILL: u64 = 8;
const PTRACE_ATTACH: u64 = 16;
const PTRACE_DETACH: u64 = 17;
const PTRACE_SETOPTIONS: u64 = 0x4200;
const PTRACE_GETEVENTMSG: u64 = 0x4201;
const PTRACE_GETSIGINFO: u64 = 0x4202;
const PTRACE_SEIZE: u64 = 0x4206;
const PTRACE_INTERRUPT: u64 = 0x4207;
const PTRACE_LISTEN: u64 = 0x4208;
/// Yama's `prctl` option.
pub const PR_SET_PTRACER: u64 = 0x5961_6d61;

/// What the policy asks of its surroundings.
pub trait Host {
    /// The caller's app is the pid's cgroup file text; `None` = no such process (or unreadable).
    fn cgroup(&self, pid: i32) -> Option<String>;
    /// QEMU's signal tables: wait statuses reach the guest in its numbering (QEMU translates them), so a signal injected or read here is translated.
    fn to_host_signal(&self, sig: i32) -> i32;
    fn to_target_signal(&self, sig: i32) -> i32;
}

/// The host's `/proc/<pid>/cgroup` and QEMU's signal tables.
#[cfg(feature = "qemu")]
pub struct Live;

#[cfg(feature = "qemu")]
impl Host for Live {
    fn cgroup(&self, pid: i32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
    }

    fn to_host_signal(&self, sig: i32) -> i32 {
        // SAFETY: QEMU's pure table lookup.
        unsafe { (crate::engine::lib().target_to_host_signal)(sig) }
    }

    fn to_target_signal(&self, sig: i32) -> i32 {
        // SAFETY: QEMU's pure table lookup.
        unsafe { (crate::engine::lib().host_to_target_signal)(sig) }
    }
}

fn neg(errno: i32) -> i64 {
    -i64::from(errno)
}

/// The syscall's result in the kernel's convention: the value or a negated errno.
fn raw(nr: c_long, args: [u64; 4]) -> i64 {
    // SAFETY: a plain syscall with the guest's own arguments: the guest passes host-identity addresses, and the kernel validates them (EFAULT) as it does for the guest's own `svc`.
    let r: i64 = unsafe { libc::syscall(nr, args[0], args[1], args[2], args[3]) };
    if r == -1 {
        neg(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        r
    }
}

/// Whether `pid` is in the caller's app: both cgroup files readable and equal.
fn same_app(cg: &dyn Host, pid: i32) -> Result<(), i64> {
    // SAFETY: getpid has no preconditions.
    let own = cg.cgroup(unsafe { libc::getpid() });
    match (own, cg.cgroup(pid)) {
        (Some(a), Some(b)) if a == b => Ok(()),
        (_, None) => Err(neg(libc::ESRCH)),
        _ => Err(neg(libc::EPERM)),
    }
}

/// The guest's `ptrace(request, pid, addr, data)`. `pid` is the kernel's `pid_t` (the low 32 bits of the register).
pub fn ptrace(cg: &dyn Host, request: u64, pid: u64, addr: u64, data: u64) -> i64 {
    let pid = pid as u32 as i32;
    match request {
        PTRACE_TRACEME => {
            // SAFETY: getppid has no preconditions.
            let parent = unsafe { libc::getppid() };
            if let Err(e) = same_app(cg, parent) {
                return e;
            }
        }
        PTRACE_PEEKTEXT | PTRACE_PEEKDATA | PTRACE_POKETEXT | PTRACE_POKEDATA | PTRACE_CONT
        | PTRACE_KILL | PTRACE_ATTACH | PTRACE_DETACH | PTRACE_SETOPTIONS | PTRACE_GETEVENTMSG
        | PTRACE_GETSIGINFO | PTRACE_SEIZE | PTRACE_INTERRUPT | PTRACE_LISTEN => {
            if pid <= 0 {
                return neg(libc::ESRCH);
            }
            if let Err(e) = same_app(cg, pid) {
                return e;
            }
        }
        _ => return neg(libc::EIO),
    }
    // a signal rides in `data` of CONT / DETACH, in the guest's numbering
    let data = match request {
        PTRACE_CONT | PTRACE_DETACH if data != 0 => cg.to_host_signal(data as i32) as u64,
        _ => data,
    };
    let r = raw(libc::SYS_ptrace, [request, pid as u64, addr, data]);
    if request == PTRACE_GETSIGINFO && r == 0 {
        // SAFETY: the kernel just wrote a siginfo at `data` (identity addresses); `si_signo` is its first int, replaced by the guest's number for it.
        unsafe {
            let signo = data as *mut i32;
            signo.write_unaligned(cg.to_target_signal(signo.read_unaligned()));
        }
    }
    r
}

/// The guest's `prctl(PR_SET_PTRACER, pid)`: `pid` 0 clears the consent; a pid names the one process allowed to attach, which must be in the caller's app.
/// Yama, where the kernel has it, enforces the named tracer itself. Where it has not (EINVAL), ptrace needs only a dumpable tracee, which this call makes, so the call is answered 0.
pub fn set_ptracer(cg: &dyn Host, arg2: u64) -> i64 {
    let pid = arg2 as u32 as i32;
    // ANY: the caller itself, i.e. its own process tree (Yama lets a named tracer's descendants attach). On Android an app domain may ptrace only itself (sepolicy `untrusted_app_all self:process ptrace`), so ANY never reaches another app there either.
    let pid = if pid == -1 {
        // SAFETY: getpid has no preconditions.
        unsafe { libc::getpid() }
    } else {
        pid
    };
    if pid != 0 {
        if pid < 0 {
            return neg(libc::EINVAL);
        }
        match same_app(cg, pid) {
            Ok(()) => {}
            // hidepid hides a process the caller may not ptrace: a helper forked before the caller made itself dumpable is non-dumpable, so its /proc entry is invisible although it exists
            // the consent names a pid, no more: the tracer still has to pass the kernel's userns check and this module's cgroup check at its own request, so existence is all this call can ask
            Err(e) if e == neg(libc::ESRCH) => {
                // SAFETY: kill with signal 0 only tests the pid.
                let alive = unsafe { libc::kill(pid, 0) } == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
                if !alive {
                    return neg(libc::EINVAL);
                }
            }
            Err(e) => return e,
        }
        // SAFETY: prctl(PR_SET_DUMPABLE, 1) on the calling process; no pointers.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
    }
    // SAFETY: prctl(PR_SET_PTRACER, pid): a pid or 0, no pointers.
    let r = unsafe { libc::prctl(PR_SET_PTRACER as i32, c_long::from(pid), 0, 0, 0) };
    if r == 0 {
        return 0;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EINVAL) => 0,
        Some(e) => neg(e),
        None => neg(libc::EIO),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A fixed cgroup table; pid 0 stands for the caller's own pid.
    struct Table(HashMap<i32, &'static str>);

    impl Host for Table {
        fn to_host_signal(&self, sig: i32) -> i32 {
            sig
        }

        fn to_target_signal(&self, sig: i32) -> i32 {
            sig
        }

        fn cgroup(&self, pid: i32) -> Option<String> {
            // SAFETY: getpid has no preconditions.
            let own = unsafe { libc::getpid() };
            let key = if pid == own { 0 } else { pid };
            self.0.get(&key).map(|s| (*s).to_owned())
        }
    }

    /// The real /proc, identity signal numbers (no QEMU in a unit test).
    struct Plain;

    impl Host for Plain {
        fn cgroup(&self, pid: i32) -> Option<String> {
            std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
        }

        fn to_host_signal(&self, sig: i32) -> i32 {
            sig
        }

        fn to_target_signal(&self, sig: i32) -> i32 {
            sig
        }
    }

    fn table(entries: &[(i32, &'static str)]) -> Table {
        Table(entries.iter().copied().collect())
    }

    // pid 4242 is unused by any live process we rely on: reaching the kernel for it would answer ESRCH, never EPERM, so EPERM proves the check refused before the syscall.
    const FAR: i32 = 4_194_000;

    #[test]
    fn a_process_outside_the_callers_app_is_refused_before_the_syscall() {
        let cg = table(&[(0, "0::/app/a"), (FAR, "0::/app/b")]);
        for req in [
            PTRACE_ATTACH,
            PTRACE_SEIZE,
            PTRACE_CONT,
            PTRACE_DETACH,
            PTRACE_PEEKDATA,
        ] {
            assert_eq!(
                ptrace(&cg, req, FAR as u64, 0, 0),
                -i64::from(libc::EPERM),
                "request {req}"
            );
        }
        assert_eq!(set_ptracer(&cg, FAR as u64), -i64::from(libc::EPERM));
    }

    #[test]
    fn a_pid_nobody_reads_is_gone() {
        let cg = table(&[(0, "0::/app/a")]);
        assert_eq!(
            ptrace(&cg, PTRACE_ATTACH, FAR as u64, 0, 0),
            -i64::from(libc::ESRCH)
        );
        assert_eq!(set_ptracer(&cg, FAR as u64), -i64::from(libc::EINVAL));
        assert_eq!(ptrace(&cg, PTRACE_ATTACH, 0, 0, 0), -i64::from(libc::ESRCH));
    }

    #[test]
    fn requests_that_read_the_hosts_registers_are_refused() {
        let cg = table(&[(0, "0::/app/a"), (FAR, "0::/app/a")]);
        // arm64 / generic: GETREGSET 0x4204, SETREGSET 0x4205, SINGLESTEP 9, SYSCALL 24, PEEKUSER 3, POKEUSER 6, x86_64's GETREGS 12
        for req in [0x4204, 0x4205, 9, 24, 3, 6, 12, 0xdead] {
            assert_eq!(
                ptrace(&cg, req, FAR as u64, 0, 0),
                -i64::from(libc::EIO),
                "request {req:#x}"
            );
        }
    }

    #[test]
    fn a_negative_ptracer_is_refused() {
        let cg = table(&[(0, "0::/app/a")]);
        assert_eq!(set_ptracer(&cg, 0xffff_fffe), -i64::from(libc::EINVAL));
    }

    /// PR_SET_PTRACER_ANY, then the caller's own forked child attaches to it: 0 on Android (same uid, dumpable tracee, sepolicy's self ptrace). In a forked helper, so the test process is never the tracee; its exit status is the failed step.
    #[test]
    fn ptracer_any_lets_the_callers_child_attach() {
        // SAFETY: fork in a test; the helper runs the steps below and _exits.
        let helper = unsafe { libc::fork() };
        if helper == 0 {
            let step = if set_ptracer(&Plain, u64::MAX) != 0 {
                1
            } else {
                // SAFETY: as above.
                let child = unsafe { libc::fork() };
                if child == 0 {
                    // SAFETY: getppid / waitpid / _exit, no memory but the local status.
                    unsafe {
                        let parent = libc::getppid();
                        let mut st = 0;
                        if ptrace(&Plain, PTRACE_ATTACH, parent as u64, 0, 0) != 0 {
                            libc::_exit(2);
                        }
                        libc::waitpid(parent, &mut st, libc::__WALL);
                        libc::_exit(if ptrace(&Plain, PTRACE_DETACH, parent as u64, 0, 0) == 0 {
                            0
                        } else {
                            3
                        });
                    }
                }
                let mut st = 0;
                // SAFETY: this helper's own child, a local status.
                unsafe { libc::waitpid(child, &mut st, 0) };
                libc::WEXITSTATUS(st)
            };
            // SAFETY: ends the helper.
            unsafe { libc::_exit(step) };
        }
        let mut st = 0;
        // SAFETY: the test's own child, a local status.
        unsafe { libc::waitpid(helper, &mut st, 0) };
        assert_eq!(
            libc::WEXITSTATUS(st),
            0,
            "1 set_ptracer, 2 attach, 3 detach"
        );
    }

    /// After PR_SET_PTRACER_ANY a process outside the caller's tree is still refused: by this module's cgroup check whatever Yama says, and by Yama for a process of the same uid that is no descendant. In a forked helper; its exit status is the failed step.
    #[test]
    fn ptracer_any_keeps_other_apps_out() {
        // Yama's documented scopes (Documentation/admin-guide/LSM/Yama.rst): 1 and above refuse a non-descendant
        let yama = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .is_ok_and(|s| s.trim() != "0");
        // SAFETY: fork in a test; the child only consents and pauses until killed.
        let app = unsafe { libc::fork() };
        if app == 0 {
            // SAFETY: raise / pause / _exit, no memory.
            unsafe {
                if set_ptracer(&Plain, u64::MAX) != 0 {
                    libc::_exit(1);
                }
                libc::raise(libc::SIGSTOP);
                loop {
                    libc::pause();
                }
            }
        }
        let mut st = 0;
        // SAFETY: the test's own child, a local status: returns once it consented and stopped.
        unsafe { libc::waitpid(app, &mut st, libc::WUNTRACED) };
        assert!(libc::WIFSTOPPED(st), "consent refused, status {st:#x}");
        // SAFETY: fork in a test; the sibling only tries to attach and _exits.
        let other = unsafe { libc::fork() };
        if other == 0 {
            let foreign = table(&[(0, "0::/app/b"), (app, "0::/app/a")]);
            let step =
                if ptrace(&foreign, PTRACE_ATTACH, app as u64, 0, 0) != -i64::from(libc::EPERM) {
                    1
                } else if yama
                    && ptrace(&Plain, PTRACE_ATTACH, app as u64, 0, 0) != -i64::from(libc::EPERM)
                {
                    2
                } else {
                    0
                };
            // SAFETY: ends the sibling.
            unsafe { libc::_exit(step) };
        }
        // SAFETY: the test's own children, a local status.
        unsafe {
            libc::waitpid(other, &mut st, 0);
            libc::kill(app, libc::SIGKILL);
            libc::waitpid(app, std::ptr::null_mut(), 0);
        }
        assert_eq!(
            libc::WEXITSTATUS(st),
            0,
            "1 another app's cgroup, 2 a non-descendant"
        );
    }

    /// A forked child of the test is in the test's cgroup: attach, wait for the stop, continue, detach all reach the kernel and work. Skips where the host denies ptrace outright (a container's seccomp).
    #[test]
    fn the_app_tree_attaches_waits_and_continues() {
        // SAFETY: fork in a test; the child only pauses until killed (async-signal-safe).
        let child = unsafe { libc::fork() };
        if child == 0 {
            loop {
                // SAFETY: pause has no preconditions.
                unsafe { libc::pause() };
            }
        }
        assert!(child > 0);
        let cg = Plain;
        let attach = ptrace(&cg, PTRACE_ATTACH, child as u64, 0, 0);
        if attach == -i64::from(libc::EPERM) || attach == -i64::from(libc::ENOSYS) {
            // SAFETY: kill and waitpid on our own child.
            unsafe {
                libc::kill(child, libc::SIGKILL);
                libc::waitpid(child, std::ptr::null_mut(), 0);
            }
            return;
        }
        assert_eq!(attach, 0);
        let mut status = 0;
        // SAFETY: waitpid on the traced child with a valid status pointer.
        let w = unsafe { libc::waitpid(child, &mut status, libc::__WALL) };
        assert_eq!(w, child);
        assert!(
            libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGSTOP,
            "status {status:#x}"
        );
        assert_eq!(ptrace(&cg, PTRACE_CONT, child as u64, 0, 0), 0);
        // the child is running again: a further stop needs a signal
        // SAFETY: signal to our own child.
        unsafe { libc::kill(child, libc::SIGUSR1) };
        // SAFETY: as above.
        let w = unsafe { libc::waitpid(child, &mut status, libc::__WALL) };
        assert_eq!(w, child);
        assert!(
            libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGUSR1,
            "status {status:#x}"
        );
        assert_eq!(
            ptrace(&cg, PTRACE_DETACH, child as u64, 0, libc::SIGKILL as u64),
            0
        );
        // SAFETY: reap our child (SIGKILL delivered at the detach).
        unsafe { libc::waitpid(child, &mut status, 0) };
        assert!(libc::WIFSIGNALED(status));
    }
}
