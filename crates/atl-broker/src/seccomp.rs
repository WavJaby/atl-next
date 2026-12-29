// SPDX-License-Identifier: AGPL-3.0-or-later
//! The sandboxes' seccomp filters, one per [`Profile`]. The launcher installs it (atl-sandbox last before its exec, the plan's `seccomp` field) before the sandboxed program runs, so every thread inherits it.
//! BinderDaemon: a measured allow-list, everything else kills ([`binderd_program`]; derivation in arch.rs).
//! App: the INTERNET rule (socket(AF_INET | AF_INET6) -> EPERM unless the process holds Net, [`inet_rules`]), io_uring_setup -> EACCES, then the thread-priority rule (seccompiler 0.5); every other syscall is allowed.
//! Installer: a measured allow-list like BinderDaemon's ([`arch::INSTALLER_SYSCALLS`]), socket only for AF_UNIX; anything else kills the process.
//! Dexopt: the installer's program plus [`arch::DEXOPT_SYSCALLS`] (atl-artd and the programs it starts).
//! Both allow-lists add newer.rs's rows (calls newer glibc / Rust std / kernels substitute), each answered Allow or ENOSYS per profile: a hand-written prefix returns ENOSYS before seccompiler's
//! program runs (seccompiler 0.5 has one match action per filter). A kill is reported by [`death`]: the parent's error names SIGSYS and the audit record, and counts it per profile.
//! App rule (thread priority, two cases by the host's RLIMIT_NICE hard limit H, [`granted_nice`]; [`NiceTiers`]): the sandbox raises the soft limit to H (atl_specialize `Plan::nice`). H >= 20 ("host-nice"): a nice the kernel accepts from any
//! current value (n >= 20 - H, kernel `can_nice`) reaches it, a lower one is answered 0 and changes nothing. H < 20 ("background-only"): only [`THREAD_PRIORITY_BACKGROUND`] reaches it, one way. getpriority keeps reporting the kernel's real value.
//! Condition defended: Android grants every app RLIMIT_NICE 40/40 (init.rc `setrlimit nice 40 40`), so its apps never see setpriority fail on their own threads; Process.setThreadPriority turns EACCES into
//! SecurityException (android_util_Process.cpp), which kills e.g. Firebase's executor threads and ART's queued-work looper. Hosts grant less (WSL 0, a GameMode host 30). Retires when H >= 40 (the rule then matches nothing).
//! A static rule, not the kernel's "lowering priority is always allowed": seccomp cannot see the current nice. From a floor every request in range succeeds; below H = 20 a single value does, as long as no thread of the app sits above it
//! (10 and 19 both passing would make 19 -> 10 an EACCES).
//! seccomp cannot count: the evidence is the test below and `xtask test app`'s priority row with and without `--no-app-seccomp`, which prints the tier line ([`NiceTiers::describe`]).

mod arch;
pub mod newer;

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Profile;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};

/// setpriority(which, who, prio): the priority is the third argument.
const PRIORITY_ARG: u8 = 2;
/// Bit 31 set: the 32-bit int is negative. A Dword comparison reads the argument's low 32 bits, the int the kernel reads, whatever the upper half holds.
const NEGATIVE: u64 = 0x8000_0000;

/// The kernel's nice range ends (include/linux/sched/prio.h MIN_NICE / MAX_NICE).
const MIN_NICE: i32 = -20;
const MAX_NICE: i32 = 19;
/// The RLIMIT_NICE that allows every nice: 20 - MIN_NICE (kernel `nice_to_rlimit`), what Android's init grants.
const FULL_NICE_LIMIT: u64 = 40;

/// RLIMIT_NICE's hard limit this process (and so every app it starts) is granted, capped at [`FULL_NICE_LIMIT`] (unlimited counts as full).
pub fn granted_nice() -> u64 {
    rustix::process::getrlimit(rustix::process::Resource::Nice)
        .maximum
        .map_or(FULL_NICE_LIMIT, |h| h.min(FULL_NICE_LIMIT))
}

/// android.os.Process THREAD_PRIORITY_BACKGROUND: the nice a non-foreground process is born at, and the one value that reaches the kernel below H = 20.
pub const THREAD_PRIORITY_BACKGROUND: i32 = 10;

/// Which setpriority values reach the kernel ([`NiceTiers::applies`]); the others are answered without effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NiceTiers {
    pub granted: u64,
    /// The nice the filter's builder runs at, which its apps' foreground threads start from.
    own: i32,
}

impl NiceTiers {
    pub fn for_limit(granted: u64, own: i32) -> Self {
        NiceTiers {
            granted: granted.min(FULL_NICE_LIMIT),
            own,
        }
    }

    /// The tiers of apps started by this process.
    pub fn host() -> io::Result<Self> {
        let own = rustix::process::getpriority_process(None)?;
        Ok(Self::for_limit(granted_nice(), own))
    }

    /// Kernel `can_nice`: nice n needs RLIMIT_NICE >= 20 - n, so from H = 20 on every nice >= 20 - H is always allowed. None: H < 20, where nothing is.
    fn floor(self) -> Option<i32> {
        (self.granted >= 20)
            .then(|| MAX_NICE + 1 - i32::try_from(self.granted).expect("capped at 40"))
    }

    /// Whether the background value reaches the kernel below H = 20: not from a thread above it, which would get EACCES.
    fn background_applies(self) -> bool {
        self.own <= THREAD_PRIORITY_BACKGROUND
    }

    /// Whether a request for `nice` reaches the kernel.
    pub fn applies(self, nice: i32) -> bool {
        match self.floor() {
            Some(floor) => nice.clamp(MIN_NICE, MAX_NICE) >= floor,
            None => nice == THREAD_PRIORITY_BACKGROUND && self.background_applies(),
        }
    }

    /// The rules matching a priority argument that does not apply (each rule ANDs its conditions, the rules OR); an empty list matches every call; None = no rule (nothing ignored, H = 40).
    /// The argument is compared as the unsigned low 32 bits: negatives are >= 0x8000_0000.
    fn ignored(self) -> io::Result<Option<Vec<SeccompRule>>> {
        let cond = |op, v: u64| {
            SeccompCondition::new(PRIORITY_ARG, SeccompCmpArgLen::Dword, op, v)
                .map_err(io::Error::other)
        };
        let rule = |c: Vec<SeccompCondition>| SeccompRule::new(c).map_err(io::Error::other);
        let negative = || cond(SeccompCmpOp::Ge, NEGATIVE);
        Ok(match self.floor() {
            None if !self.background_applies() => Some(vec![]),
            None => Some(vec![rule(vec![cond(
                SeccompCmpOp::Ne,
                u64::from(THREAD_PRIORITY_BACKGROUND.unsigned_abs()),
            )?])?]),
            Some(0) => Some(vec![rule(vec![negative()?])?]),
            Some(f) if f > MIN_NICE => Some(vec![rule(vec![
                negative()?,
                // two's complement of f as a u32
                cond(SeccompCmpOp::Lt, u64::from(f.cast_unsigned()))?,
            ])?]),
            Some(_) => None,
        })
    }

    /// The tier as one line (the priority row's evidence).
    pub fn describe(self) -> String {
        let (tier, applied) = match self.floor() {
            None if !self.background_applies() => ("baseline", "none".to_owned()),
            None => ("background-only", format!("{THREAD_PRIORITY_BACKGROUND}")),
            Some(f) if f <= MIN_NICE => ("host-nice", "all".to_owned()),
            Some(f) => ("host-nice+baseline", format!(">={f}")),
        };
        format!(
            "tier={tier} granted={} kernel-applies-nice={applied} others-answered-without-effect",
            self.granted
        )
    }
}

/// The INTERNET right of a process of `profile`, given that its app holds INTERNET (`app_inet`). An app process has its app's. The web process never: WebKit's renderer opens no sockets (AOSP's isolated renderer has none; the network process, which the app spawns with its own rights, does the network). adbd always: its shell uid holds INTERNET (platform.xml:177). Binderd, the installer and dexopt: their allow-lists decide, the flag is unused.
pub fn profile_inet(profile: Profile, app_inet: bool) -> bool {
    match profile {
        Profile::App => app_inet,
        Profile::WebProcess | Profile::BinderDaemon | Profile::Installer | Profile::Dexopt => false,
        Profile::Adb => true,
    }
}

/// `profile`'s program for an app holding INTERNET `app_inet`; the process's right is [`profile_inet`]'s.
pub fn program(profile: Profile, app_inet: bool) -> io::Result<BpfProgram> {
    let net = profile_inet(profile, app_inet);
    match profile {
        // the app's program; a web process runs it without INET (profile_inet). Narrowing to WebKit's own seccomp list is a step still to measure.
        Profile::App | Profile::WebProcess | Profile::Adb => app_program(NiceTiers::host()?, net),
        Profile::BinderDaemon => binderd_program(),
        Profile::Installer => installer_program(&[]),
        Profile::Dexopt => installer_program(arch::DEXOPT_SYSCALLS),
    }
}

/// socket(domain, type, protocol) and socketpair(domain, type, protocol, sv): the domain is the first argument.
const DOMAIN_ARG: u8 = 0;
/// setsockopt(fd, level, optname, optval, optlen)
const LEVEL_ARG: u8 = 1;
const OPTNAME_ARG: u8 = 2;

/// binderd's filter: an allow-list ([`arch::BINDERD_SYSCALLS`], measured), socketpair only for AF_UNIX, anything else kills the process (SECCOMP_RET_KILL_PROCESS: the run then fails on "binderd ended", never on a half-working daemon).
fn binderd_program() -> io::Result<BpfProgram> {
    allow_list(
        arch::BINDERD_SYSCALLS,
        |r| r.binderd,
        &[libc::SYS_socketpair],
        [],
    )
}

/// The installer's filter: an allow-list ([`arch::INSTALLER_SYSCALLS`], measured the same way), socket only for AF_UNIX (its namespace has no network to reach anyway), setsockopt only for SOL_SOCKET SO_SNDBUF
/// (`--launcher-icons`: the first `Resources.getDrawableForDensity` sizes an AF_UNIX socket's buffer, measured x86_64 2026-12-17), anything else kills the process. `more`: further calls allowed with any arguments (dexopt's).
fn installer_program(more: &[i64]) -> io::Result<BpfProgram> {
    let option = |arg, value: i32| {
        SeccompCondition::new(
            arg,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            u64::from(value.unsigned_abs()),
        )
        .map_err(io::Error::other)
    };
    let sndbuf = SeccompRule::new(vec![
        option(LEVEL_ARG, libc::SOL_SOCKET)?,
        option(OPTNAME_ARG, libc::SO_SNDBUF)?,
    ])
    .map_err(io::Error::other)?;
    allow_list(
        &[arch::INSTALLER_SYSCALLS, more].concat(),
        |r| r.installer,
        &[libc::SYS_socket],
        [(libc::SYS_setsockopt, vec![sndbuf])],
    )
}

/// Classic BPF opcodes (uapi bpf_common.h): BPF_LD (0) | BPF_W (0) | BPF_ABS (0x20); BPF_JMP (5) | BPF_JEQ (0x10) | BPF_K (0); BPF_RET (6) | BPF_K (0). And `struct seccomp_data`'s offsets of nr and arch.
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_RET_K: u16 = 0x06;
const DATA_NR: u32 = 0;
const DATA_ARCH: u32 = 4;

/// Instructions that answer each of `calls` with ENOSYS and fall through for every other call: arch check first (another arch's numbers mean other calls; kill, as seccompiler's own check does).
fn enosys_prefix(calls: &[i64]) -> io::Result<BpfProgram> {
    let ins = |code, jt, jf, k| seccompiler::sock_filter { code, jt, jf, k };
    let mut p = vec![
        ins(BPF_LD_W_ABS, 0, 0, DATA_ARCH),
        ins(BPF_JEQ_K, 1, 0, arch::AUDIT_ARCH),
        ins(BPF_RET_K, 0, 0, libc::SECCOMP_RET_KILL_PROCESS),
        ins(BPF_LD_W_ABS, 0, 0, DATA_NR),
    ];
    let enosys = libc::SECCOMP_RET_ERRNO | u32::try_from(libc::ENOSYS).map_err(io::Error::other)?;
    for &call in calls {
        let nr = u32::try_from(call).map_err(io::Error::other)?;
        p.push(ins(BPF_JEQ_K, 0, 1, nr));
        p.push(ins(BPF_RET_K, 0, 0, enosys));
    }
    Ok(p)
}

/// An allow-list program: `calls` and the newer.rs rows `answer` allows run with any arguments, each of `unix_only` only when its domain is AF_UNIX, each of `narrowed` only under its rules, the rows it answers ENOSYS get ENOSYS, every other call kills the process.
fn allow_list(
    calls: &[i64],
    answer: fn(&newer::Row) -> newer::Answer,
    unix_only: &[i64],
    narrowed: impl IntoIterator<Item = (i64, Vec<SeccompRule>)>,
) -> io::Result<BpfProgram> {
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = calls
        .iter()
        .copied()
        .chain(newer::calls(answer, newer::Answer::Allow))
        .map(|n| (n, vec![]))
        .collect();
    for &call in unix_only {
        let unix = SeccompCondition::new(
            DOMAIN_ARG,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            u64::from(libc::AF_UNIX.unsigned_abs()),
        )
        .map_err(io::Error::other)?;
        rules.insert(
            call,
            vec![SeccompRule::new(vec![unix]).map_err(io::Error::other)?],
        );
    }
    rules.extend(narrowed);
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::KillProcess,
        SeccompAction::Allow,
        arch::HOST,
    )
    .map_err(io::Error::other)?;
    let program: BpfProgram = filter.try_into().map_err(io::Error::other)?;
    let mut p = enosys_prefix(&newer::calls(answer, newer::Answer::Enosys))?;
    p.extend(program);
    Ok(p)
}

/// The launcher (atl-sandbox) ends with 128 + the signal when its program dies by one (observed: the installer's SIGSYS as exit 159); a process killed outside a launcher reports the signal itself.
const SIGNAL_EXIT_BASE: i32 = 128;

/// Seccomp kills per profile this process saw ([`death`]), indexed by [`profile_index`].
static DEATHS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn profile_index(profile: Profile) -> usize {
    match profile {
        Profile::App => 0,
        Profile::BinderDaemon => 1,
        Profile::Installer => 2,
        Profile::Adb => 3,
        Profile::WebProcess => 4,
        Profile::Dexopt => 5,
    }
}

/// Whether `status` of a process sandboxed in `profile` is a seccomp kill (SIGSYS, directly or as the launcher's 128 + SIGSYS): then counts it and returns the line naming it and where the denied call is recorded.
/// The filter's action is SECCOMP_RET_KILL_PROCESS, which the kernel logs by default (`/proc/sys/kernel/seccomp/actions_logged` holds kill_process) as an audit record naming the call; the parent cannot
/// learn the number otherwise (the kill leaves no handler to run, and the launcher execs the program, so no handler of ours survives).
pub fn death(profile: Profile, status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    let sys = status.signal() == Some(libc::SIGSYS)
        || status.code() == Some(SIGNAL_EXIT_BASE + libc::SIGSYS);
    if !sys {
        return None;
    }
    let n = DEATHS[profile_index(profile)].fetch_add(1, Ordering::Relaxed) + 1;
    Some(format!(
        "seccomp: {profile:?} sandbox killed by its seccomp filter (SIGSYS, {status}; seccomp deaths {profile:?}={n}): the denied call is the kernel audit record \
         `type=1326 ... sig=31 ... syscall=<nr>` for this program (`journalctl -k` or dmesg); allow-lists and their answers: atl-broker seccomp/arch.rs, seccomp/newer.rs"
    ))
}

/// Seccomp kills counted for `profile` so far ([`death`]).
pub fn deaths(profile: Profile) -> u64 {
    DEATHS[profile_index(profile)].load(Ordering::Relaxed)
}

/// The app filter: [`inet_rules`], then seccompiler's program: setpriority of a value `tiers` does not apply returns 0 (`SECCOMP_RET_ERRNO` with errno 0, the kernel's return value -0), every other call is allowed.
fn app_program(tiers: NiceTiers, net: bool) -> io::Result<BpfProgram> {
    let rules: BTreeMap<i64, Vec<SeccompRule>> = tiers
        .ignored()?
        .map(|r| (libc::SYS_setpriority, r))
        .into_iter()
        .collect();
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(0),
        arch::HOST,
    )
    .map_err(io::Error::other)?;
    let program: BpfProgram = filter.try_into().map_err(io::Error::other)?;
    let mut p = inet_rules(net)?;
    p.extend(program);
    Ok(p)
}

/// The app filter without the thread-priority rule (atld `--no-app-seccomp`): [`inet_rules`] and every other call allowed. The INTERNET right is kept: it is not part of the check the switch drops.
pub fn inet_filter(profile: Profile, app_inet: bool) -> io::Result<Vec<u8>> {
    let mut p = inet_rules(profile_inet(profile, app_inet))?;
    p.push(seccompiler::sock_filter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: libc::SECCOMP_RET_ALLOW,
    });
    Ok(bytes(&p))
}

/// `x32` syscall numbers on x86_64 carry bit 30; the kernel's x32 ABI would pass a call under that number past a rule keyed on the plain one. Other arches' numbers never have it.
const X32_BIT: u32 = 0x4000_0000;
/// seccomp_data.args[0]'s low 32 bits (little-endian: every arch here): socket(2)'s domain, which the kernel reads as an int.
const DATA_ARG0: u32 = 16;

/// The INTERNET rule and io_uring's, hand-written: seccompiler 0.5 has one match action per filter, and these answer EPERM and EACCES. Leads every app filter.
/// io_uring_setup -> EACCES for every app process (AOSP app_neverallows.te: no anon_inode, so no IORING_OP_SOCKET around the socket rule). Without `net`, socket(AF_INET | AF_INET6, ...)
/// -> EPERM: AOSP's netd cgroup check, loopback included, answered before any address exists. AF_UNIX and the other domains pass. Calls the rules do not match fall through.
fn inet_rules(net: bool) -> io::Result<BpfProgram> {
    let ins = |code: u16, jt: u8, jf: u8, k: u32| seccompiler::sock_filter { code, jt, jf, k };
    let errno = |e: i32| libc::SECCOMP_RET_ERRNO | u32::try_from(e).expect("a positive errno");
    let mut p = vec![
        ins(BPF_LD_W_ABS, 0, 0, DATA_ARCH),
        ins(BPF_JEQ_K, 1, 0, arch::AUDIT_ARCH),
        ins(BPF_RET_K, 0, 0, libc::SECCOMP_RET_KILL_PROCESS),
        ins(BPF_LD_W_ABS, 0, 0, DATA_NR),
    ];
    p.extend(row(
        libc::SYS_io_uring_setup,
        &[ins(BPF_RET_K, 0, 0, errno(libc::EACCES))],
    )?);
    if !net {
        let body = [
            ins(BPF_LD_W_ABS, 0, 0, DATA_ARG0),
            ins(BPF_JEQ_K, 1, 0, libc::AF_INET.unsigned_abs()),
            ins(BPF_JEQ_K, 0, 1, libc::AF_INET6.unsigned_abs()),
            ins(BPF_RET_K, 0, 0, errno(libc::EPERM)),
        ];
        p.extend(row(libc::SYS_socket, &body)?);
    }
    Ok(p)
}

/// The rule for `call` and its x32 number: a header per number (equal -> the body; none left -> past the body), then `body`. Each number is tested on its own, so a
/// `jt` counts the headers left below it, and the last header's `jf` skips the body.
fn row(call: i64, body: &[seccompiler::sock_filter]) -> io::Result<Vec<seccompiler::sock_filter>> {
    let nr = u32::try_from(call).map_err(io::Error::other)?;
    let numbers = [nr, nr | X32_BIT];
    let body_len = u8::try_from(body.len()).map_err(io::Error::other)?;
    let mut rows = Vec::with_capacity(numbers.len() + body.len());
    for (i, k) in numbers.iter().enumerate() {
        let to_body = u8::try_from(numbers.len() - i - 1).map_err(io::Error::other)?;
        let past_body = if i + 1 == numbers.len() { body_len } else { 0 };
        rows.push(seccompiler::sock_filter {
            code: BPF_JEQ_K,
            jt: to_body,
            jf: past_body,
            k: *k,
        });
    }
    rows.extend_from_slice(body);
    Ok(rows)
}

/// `profile`'s filter as the bytes the plan's `seccomp` field carries: a `struct sock_filter` array in host byte order (code u16, jt u8, jf u8, k u32). `app_inet`: see [`program`].
pub fn filter(profile: Profile, app_inet: bool) -> io::Result<Vec<u8>> {
    Ok(bytes(&program(profile, app_inet)?))
}

fn bytes(program: &[seccompiler::sock_filter]) -> Vec<u8> {
    program
        .iter()
        .flat_map(|i| {
            let mut bytes = Vec::with_capacity(8);
            bytes.extend(i.code.to_ne_bytes());
            bytes.push(i.jt);
            bytes.push(i.jf);
            bytes.extend(i.k.to_ne_bytes());
            bytes
        })
        .collect()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "a test: the probe re-runs this test binary unfiltered"
)]
mod tests {
    use super::*;
    use rustix::process::{
        Resource, Rlimit, getpriority_process, getrlimit, setpriority_process, setrlimit,
    };
    use std::collections::HashMap;
    use std::io::Write;
    use std::process::Command;

    /// The probe runs in a child process: the filter binds the thread that applies it, and the test harness must not be filtered.
    const MODE_ENV: &str = "ATL_SECCOMP_PROBE";
    /// The probe's requests, the app row's sequence (Firebase's executor, ART's HandlerThread): THREAD_PRIORITY_BACKGROUND (10), back to the start value, THREAD_PRIORITY_FOREGROUND (-2).
    const BACKGROUND: i32 = THREAD_PRIORITY_BACKGROUND;
    /// THREAD_PRIORITY_LOWEST: asked before BACKGROUND, which must still succeed.
    const LOWEST: i32 = 19;
    const FOREGROUND: i32 = -2;

    /// Prints one line: the start nice, then per request whether it succeeded (`ok` or `err:<errno>`) and the nice after it. Run as a child with MODE_ENV set; a no-op otherwise.
    /// `filtered` first raises the soft limit to the hard one, as the stub does for an app.
    #[test]
    fn probe() {
        let Some(mode) = std::env::var_os(MODE_ENV) else {
            return;
        };
        if mode.to_str() == Some("installer") {
            installer_probe();
            return;
        }
        if mode.to_str() == Some("binderd-grow") {
            binderd_grow_probe();
            return;
        }
        if mode.to_str() == Some("binderd-epoll") {
            binderd_epoll_probe();
            return;
        }
        if mode.to_str() == Some("filtered") {
            let hard = getrlimit(Resource::Nice).maximum;
            setrlimit(
                Resource::Nice,
                Rlimit {
                    current: hard,
                    maximum: hard,
                },
            )
            .expect("soft = hard");
            seccompiler::apply_filter(&program(Profile::App, true).expect("program"))
                .expect("apply_filter");
        }
        let outcome = |r: rustix::io::Result<()>| match r {
            Ok(()) => "ok".to_owned(),
            Err(e) => format!("err:{}", e.raw_os_error()),
        };
        let before = getpriority_process(None).expect("getpriority");
        let mut line = format!("probe: mode={} before={before}", mode.to_string_lossy());
        for (name, nice) in [
            ("lowest", LOWEST),
            ("background", BACKGROUND),
            ("restore", before),
            ("foreground", FOREGROUND),
        ] {
            let r = outcome(setpriority_process(None, nice));
            let after = getpriority_process(None).expect("getpriority");
            line += &format!(" {name}={r} after_{name}={after}");
        }
        // stdout, not print!: the workspace denies print_stdout (logging goes through tracing)
        let _ = writeln!(std::io::stdout(), "{line}");
    }

    /// Under the installer filter, std file calls whose glibc syscall differs per arch (x86_64 mkdir / rename / unlink, riscv64 mkdirat / renameat2 / unlinkat) in DIR_ENV, then clock_nanosleep (ART's seqlock sleep, arch.rs item 5); prints `probe: mode=installer done=1` only if the kernel let all of them through.
    fn installer_probe() {
        let dir = std::path::PathBuf::from(std::env::var_os(DIR_ENV).expect("the probe dir"));
        seccompiler::apply_filter(&program(Profile::Installer, true).expect("program"))
            .expect("apply_filter");
        std::fs::create_dir(dir.join("d")).expect("mkdir");
        std::fs::File::create(dir.join("a")).expect("openat");
        std::fs::rename(dir.join("a"), dir.join("b")).expect("rename");
        std::fs::remove_file(dir.join("b")).expect("unlink");
        // clock_nanosleep(CLOCK_REALTIME, 0, 1 us): the call ART's seqlock sleep ends in (arch.rs item 5)
        let nap = rustix::thread::clock_nanosleep_relative(
            rustix::thread::ClockId::Realtime,
            &rustix::thread::Timespec {
                tv_sec: 0,
                tv_nsec: 1_000,
            },
        );
        assert!(
            matches!(nap, rustix::thread::NanosleepRelativeResult::Ok),
            "clock_nanosleep: {nap:?}"
        );
        // ld.so's `$ORIGIN` lookup of a relocatable tree (arch.rs item 6)
        let exe = rustix::fs::readlinkat(rustix::fs::CWD, "/proc/self/exe", Vec::new());
        assert!(exe.is_ok(), "readlinkat /proc/self/exe: {exe:?}");
        let _ = writeln!(std::io::stdout(), "probe: mode=installer done=1");
    }

    const DIR_ENV: &str = "ATL_SECCOMP_PROBE_DIR";

    /// The largest transaction an app can send: one sync transaction fills at most the binder region, libbinder's BINDER_VM_SIZE = 1 MiB - 2 pages (ProcessState.cpp), which binderd enforces
    /// (binder_sweep's put limit sits at it). binderd reassembles it with atl-binder-wire's proto::Assembler, whose Vec grows by doubling from the first fragment: the full-size message takes every growth
    /// step a smaller one does.
    const LARGEST_TRANSACTION: usize = (1 << 20) - 2 * 4096;
    /// atl-binder-wire proto.rs FRAGMENT (32 KiB); the first fragment carries the u64 length prefix. Restated, not imported: modules.toml keeps binder-wire behind atl-binderd's export.
    const FRAGMENT: usize = 32 * 1024;
    /// glibc's mmap threshold for the probe child, fixed (a set tunable turns off the dynamic raise after the first mapped free): the Assembler's 64 KiB -> 128 KiB step is then a mapped chunk and the
    /// next growth reallocs it, i.e. mremap. With the default (dynamic, 128 KiB) threshold whether that happens depends on the heap's history (a fresh binderd under WeChat: mremap 0x21000 -> 0x40000;
    /// a binderd whose heap top can extend: no mremap), so a gate without the fixed threshold does not reach it reliably. Test environment only: binderd's own env is empty (Broker::start).
    const FIXED_MMAP_THRESHOLD: &str = "glibc.malloc.mmap_threshold=65536";

    /// Under binderd's filter, grows a buffer as proto::Assembler::push does (the first fragment's bytes `to_vec`, then `extend_from_slice` per fragment) to LARGEST_TRANSACTION; prints
    /// `probe: mode=binderd-grow done=1` only if the kernel let every call through.
    fn binderd_grow_probe() {
        let frag = vec![0u8; FRAGMENT];
        seccompiler::apply_filter(&program(Profile::BinderDaemon, true).expect("program"))
            .expect("apply_filter");
        let mut msg = frag[8..].to_vec();
        while msg.len() < LARGEST_TRANSACTION {
            let n = FRAGMENT.min(LARGEST_TRANSACTION - msg.len());
            msg.extend_from_slice(&frag[..n]);
        }
        let _ = writeln!(
            std::io::stdout(),
            "probe: mode=binderd-grow done={}",
            u8::from(msg.len() == LARGEST_TRANSACTION)
        );
    }

    /// Under binderd's filter, one epoll round as server.rs makes it: create, add, modify, wait with a zero timeout, delete; prints `probe: mode=binderd-epoll done=1` only if the kernel let every call through.
    fn binderd_epoll_probe() {
        use rustix::event::epoll::{self, CreateFlags, Event, EventData, EventFlags};
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        let (ours, _peer) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        seccompiler::apply_filter(&program(Profile::BinderDaemon, true).expect("program"))
            .expect("apply_filter");
        let ep = epoll::create(CreateFlags::CLOEXEC).expect("epoll_create1");
        epoll::add(&ep, &ours, EventData::new_u64(7), EventFlags::IN).expect("epoll_ctl ADD");
        epoll::modify(
            &ep,
            &ours,
            EventData::new_u64(7),
            EventFlags::IN | EventFlags::OUT,
        )
        .expect("epoll_ctl MOD");
        let mut events = [Event {
            flags: EventFlags::empty(),
            data: EventData::new_u64(0),
        }; 4];
        let zero = rustix::time::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let n = epoll::wait(&ep, &mut events[..], Some(&zero)).expect("epoll_pwait");
        epoll::delete(&ep, &ours).expect("epoll_ctl DEL");
        let _ = writeln!(
            std::io::stdout(),
            "probe: mode=binderd-epoll done={}",
            u8::from(n == 1)
        );
    }

    /// binderd's epoll round (server.rs) is on its list. Break-check: without SYS_epoll_pwait in BINDERD_SYSCALLS -> no probe line (SIGSYS).
    #[test]
    fn binderd_list_allows_the_epoll_loop() {
        let line = run_probe("binderd-epoll");
        assert_eq!(line["done"], "1");
    }

    /// Growth of a glibc-mapped reassembly buffer is mremap, which binderd's list must hold. Break-checked on x86_64 2026-11-20: without SYS_mremap in BINDERD_SYSCALLS -> no probe line (SIGSYS).
    #[test]
    fn binderd_list_allows_a_largest_transaction_to_grow_a_mapped_buffer() {
        let line = run_probe_in(
            "binderd-grow",
            &[("GLIBC_TUNABLES", std::ffi::OsStr::new(FIXED_MMAP_THRESHOLD))],
        );
        assert_eq!(line["done"], "1");
    }

    /// The allow-list holds this arch's numbers for the calls glibc makes here: a number from another arch's table (or a missing swap in arch.rs) leaves the call unlisted, and the kernel kills the child before its line.
    /// Break-checked on x86_64 2026-11-15: x86 rows with SYS_renameat2 in place of SYS_rename -> no probe line (SIGSYS).
    /// Break-checked on x86_64 2026-11-24: without SYS_clock_nanosleep (arch.rs item 5) -> no probe line (SIGSYS).
    /// Break-checked on x86_64 2026-12-16: without SYS_readlinkat (arch.rs item 6) -> no probe line (SIGSYS).
    #[test]
    fn installer_list_matches_this_arch_glibc_calls() {
        let dir = std::env::temp_dir().join(format!("atl-seccomp-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("probe dir");
        let line = run_probe_in("installer", &[(DIR_ENV, dir.as_os_str())]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(line["done"], "1");
    }

    fn run_probe(mode: &str) -> HashMap<String, String> {
        run_probe_in(mode, &[])
    }

    fn run_probe_in(mode: &str, env: &[(&str, &std::ffi::OsStr)]) -> HashMap<String, String> {
        let exe = std::env::current_exe().expect("the test binary");
        let out = Command::new(exe)
            .envs(env.iter().copied())
            .args([
                "--exact",
                "seccomp::tests::probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MODE_ENV, mode)
            .output()
            .expect("the probe child");
        let text = String::from_utf8_lossy(&out.stdout);
        // libtest writes `test <name> ... ` without a newline before the probe's own line, so the probe text is not at the line's start
        let line = text
            .lines()
            .find_map(|l| l.split_once("probe: ").map(|(_, rest)| rest))
            .unwrap_or_else(|| panic!("no probe line in {text}"));
        line.split_whitespace()
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    /// Filtered: every request succeeds; a nice at or above the tiers' floor takes effect, a lower one leaves the nice as it was (getpriority reads the kernel's value).
    /// Unfiltered (the break): restoring the start value after BACKGROUND lowers nice, which the kernel refuses with EACCES (`err:13`, the SecurityException's cause) unless the soft limit allows it.
    #[test]
    fn requests_below_the_granted_limit_succeed_without_effect_and_fail_without_the_filter() {
        let tiers = NiceTiers::host().expect("tiers");
        let filtered = run_probe("filtered");
        let mut nice: i32 = filtered["before"].parse().expect("a nice");
        let start = nice;
        for (name, want) in [
            ("lowest", LOWEST),
            ("background", BACKGROUND),
            ("restore", start),
            ("foreground", FOREGROUND),
        ] {
            assert_eq!(filtered[name], "ok", "{name}: {filtered:?}");
            if tiers.applies(want) {
                nice = want;
            }
            assert_eq!(
                filtered[&format!("after_{name}")],
                nice.to_string(),
                "{name}"
            );
        }

        let plain = run_probe("plain");
        let soft = getrlimit(Resource::Nice).current.unwrap_or(FULL_NICE_LIMIT);
        let allowed = |n: i32| u64::try_from(MAX_NICE + 1 - n).is_ok_and(|need| soft >= need);
        assert_eq!(plain["lowest"], "ok");
        // from LOWEST, BACKGROUND is already a raise
        if allowed(BACKGROUND) {
            assert_eq!(plain["background"], "ok");
        } else {
            assert_eq!(plain["background"], format!("err:{}", libc::EACCES));
            assert_eq!(plain["after_background"], LOWEST.to_string());
        }
    }

    /// From H = 20 the floor is kernel `can_nice`'s 20 - H (a GameMode host's 30 applies -10..19, Android's 40 all and needs no rule); below, only BACKGROUND, and nothing from a builder above it.
    #[test]
    fn tiers_follow_the_kernel_limit_formula() {
        let applied = |h, own| {
            let t = NiceTiers::for_limit(h, own);
            (-20..=19).filter(|&n| t.applies(n)).collect::<Vec<_>>()
        };
        for h in [0, 1, 19] {
            assert_eq!(applied(h, 0), [10]);
            assert_eq!(applied(h, 10), [10]);
            assert!(applied(h, 11).is_empty());
        }
        assert_eq!(applied(20, 0), (0..=19).collect::<Vec<_>>());
        assert_eq!(applied(30, 0), (-10..=19).collect::<Vec<_>>());
        assert_eq!(applied(40, 0), (-20..=19).collect::<Vec<_>>());
        assert_eq!(
            NiceTiers::for_limit(u64::MAX, 0),
            NiceTiers::for_limit(40, 0)
        );
        assert!(
            NiceTiers::for_limit(40, 0)
                .ignored()
                .expect("rules")
                .is_none()
        );
        for h in [0, 1, 19, 20, 21, 30, 39, 40] {
            app_program(NiceTiers::for_limit(h, 0), true).expect("a program per limit");
        }
    }

    /// The launcher reads whole `sock_filter` instructions: the bytes are the program's instruction count times the struct's size.
    #[test]
    fn filter_bytes_are_whole_instructions() {
        let program = program(Profile::App, true).expect("program");
        let bytes = filter(Profile::App, true).expect("bytes");
        assert!(!program.is_empty());
        assert_eq!(
            bytes.len(),
            program.len() * std::mem::size_of::<seccompiler::sock_filter>()
        );
        assert_eq!(std::mem::size_of::<seccompiler::sock_filter>(), 8);
    }
}
