// SPDX-License-Identifier: AGPL-3.0-or-later
//! The seccomp target arch of the host this crate is built for and its per-arch rows: seccompiler's arch (its audit value) and binderd's measured allow-list.
//! Numbers are the target's own (libc::SYS_*, per target arch), never another arch's; seccompiler 0.5 checks HOST's audit arch (AUDIT_ARCH_X86_64 / AUDIT_ARCH_RISCV64) first, so a filter built for one arch kills every call on another.
//! riscv64 rows (asm-generic syscall table: no open, access, poll, readlink, unlink, chmod, rename, mkdir, arch_prctl): the x86_64 measurement with each x86-only call swapped for the *at / p* call glibc issues instead (sysdeps/unix/sysv/linux: access -> faccessat, rename -> renameat2, poll -> ppoll, ...); each swap is a cfg pair in the list.
//! riscv64 measured 2026-11-15 (sifive, Ubuntu glibc 2.39, kernel 6.12): a full app-gate run with the filters in log mode under the host's strace -f; every call of the installer and binderd trees is listed. Kill-mode runs added the two riscv64-only installer rows (statx, riscv_flush_icache).
//!
//! BINDERD_SYSCALLS derivation (x86_64, measured 2026-11-06, WSL2 kernel 6.6.87.2; strace is not installed, and RET_LOG lost records to kauditd's printk ratelimit: 1470 suppressed in one run):
//! kill-mode iteration -- binderd's filter = allow the known set, default KILL_PROCESS; each run dies at the first call outside it and the kernel's one audit record (`type=1326 ... syscall=N`, in dmesg) names it; add, rerun, until the workload passes.
//! Workloads: `xtask test binder` (converged after 20 runs), then `test app`, `test parcel`, `test window --stage ime` added nothing. socketpair is not listed here: binderd_program allows it for AF_UNIX only.
//! Since D2-4 (2026-12-02): atl-sandbox's P installs this filter after its own confine (Landlock, no_new_privs, caps) and execs binderd, so the list holds binderd's calls and execve only. The former launch's rows (landlock_*, prctl) and wait4 (the old pid 1) are gone; pid 1 is unfiltered.
//! Kill mode, `test binder`: run 1 died at 444 (landlock_create_ruleset); 445/446 added with it (the next two calls of the same sequence, landlock-0.4.7 compat.rs) and prctl (its PR_SET_NO_NEW_PRIVS before restrict_self, errors.rs); run 2 passed with no record. openat/close of the stub's PathFds were already listed.
//! Not measured, so killed: every path the gates do not reach, e.g. a panic's abort (rt_sigprocmask, tgkill) -- the panic message is written first, the abort ends as SIGSYS instead of SIGABRT.
//! Re-measure after binderd or its Rust/glibc start code changes (a new call ends every gate with "binderd ended"); the procedure needs nothing but the filter and dmesg.
//! Message sizes (2026-11-13, kill mode, same kernel; `xtask test binder` stage `sweep`): a message past two 32 KiB fragments (65536 payload bytes) takes a buffer glibc maps (128 KiB and up), and freeing it is munmap (11). With the list as it was, the sweep's put of 65536 bytes ended at munmap; with munmap, every sweep row passed, both directions and oneway, up to the region limit. madvise (28) was not hit by that sweep, so it is not listed; a new call ends the sweep with dmesg naming it.
//! mremap (2026-11-20, WeChat 8.0.79 startup under run-apk, same kernel): binderd died with `type=1326 ... syscall=25` (rsi 0x21000 -> rdx 0x40000). Caller: binderd's own proto.rs Assembler, whose Vec grows by doubling
//! from the first 32 KiB fragment; realloc of a glibc-mapped chunk is mremap. Whether a step is mapped depends on the heap's history (glibc's dynamic threshold, whether the heap top can extend), so
//! the sweep does not reach it reliably; the unit test seccomp::tests::binderd_list_allows_a_largest_transaction_to_grow_a_mapped_buffer fixes the threshold in its child and is red without mremap.
//! AOSP: servicemanager runs with no seccomp filter; its native-service minijail policies (mediaextractor, mediacodec, mediaswcodec, media.c2-default; x86_64) all list `mremap: 1`.

use seccompiler::TargetArch;

#[cfg(target_arch = "x86_64")]
pub const HOST: TargetArch = TargetArch::x86_64;
#[cfg(target_arch = "riscv64")]
pub const HOST: TargetArch = TargetArch::riscv64;
/// HOST's `seccomp_data.arch` (uapi audit.h: EM_* | __AUDIT_ARCH_64BIT 0x8000_0000 | __AUDIT_ARCH_LE 0x4000_0000; EM_X86_64 62, EM_RISCV 243), for the hand-written ENOSYS prefix (seccomp.rs).
#[cfg(target_arch = "x86_64")]
pub const AUDIT_ARCH: u32 = 62 | 0x8000_0000 | 0x4000_0000;
#[cfg(target_arch = "riscv64")]
pub const AUDIT_ARCH: u32 = 243 | 0x8000_0000 | 0x4000_0000;
#[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
compile_error!(
    "atl-broker's seccomp allow-lists exist for x86_64 (measured) and riscv64 (derived) only: measure this arch (BINDERD_SYSCALLS derivation) before building the broker here"
);

/// binderd's syscalls besides socketpair, by role: socket I/O (its whole job), memory, start-up (ld.so + glibc + Rust std; execve is the call that starts it, the filter being installed before), std's signal set-up, exit.
pub const BINDERD_SYSCALLS: &[i64] = &[
    // socket I/O and fds
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_close,
    libc::SYS_sendmsg,
    libc::SYS_recvmsg,
    // poll / ppoll: kept, not for binderd's own loop (now epoll): atl-specialize's binderd_domain runs its stand-in under this filter and issues poll (x86_64 audit, 2026-12-29)
    #[cfg(target_arch = "x86_64")]
    libc::SYS_poll,
    libc::SYS_ppoll,
    libc::SYS_fcntl,
    // readiness: one level-triggered epoll set (server.rs). rustix 1.1 without linux_5_11 issues epoll_pwait for every wait (timeout None = -1) and epoll_create1 / epoll_ctl on both arches
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    libc::SYS_epoll_pwait,
    // memory
    libc::SYS_mmap,
    libc::SYS_mprotect,
    libc::SYS_brk,
    // free of a buffer glibc mapped (a message past 65536 bytes; header, 2026-11-13 sweep)
    libc::SYS_munmap,
    // growth of a glibc-mapped reassembly buffer = realloc -> mremap (a large transaction; AOSP's native-service policies allow it; header, 2026-11-20)
    libc::SYS_mremap,
    // start-up: the loader opening its closure, glibc and std init
    libc::SYS_execve,
    libc::SYS_openat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_access,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_faccessat,
    libc::SYS_fstat,
    libc::SYS_newfstatat,
    libc::SYS_pread64,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_arch_prctl,
    libc::SYS_set_tid_address,
    // set_robust_list, rseq (measured here): newer.rs rows, with their answer per profile
    libc::SYS_prlimit64,
    libc::SYS_getrandom,
    libc::SYS_rt_sigaction,
    libc::SYS_sigaltstack,
    // exit
    libc::SYS_exit_group,
];

/// riscv64 uapi asm/unistd.h: __NR_riscv_flush_icache = __NR_arch_specific_syscall (244) + 15; libc 0.2 does not export it.
#[cfg(target_arch = "riscv64")]
const SYS_RISCV_FLUSH_ICACHE: i64 = 244 + 15;

/// The installer's syscalls (x86_64, 2026-11-13, WSL2 kernel 6.6.87.2), derived by measurement:
/// 1. gdb `catch syscall` census of the installer's gate paths: the union of 57 numbers. alto's run was cut at 900 s (8.4 M stops) before its native copy; `feature` ran to its end (56 numbers); the others ended early.
/// 2. Kill-mode gate runs: alto's native copy makes calls no census reached: unlink (87), chmod (90), fsync (74), utimensat (280), fallocate (285), rename (82). Each run ended at the first unlisted call (SIGSYS, the call named by dmesg `type=1326`).
/// 3. The sandbox's own start-up: execve (59) only. wait4 (61) and the Landlock calls (444-446) came from binderd's list while the old pid 1 and the stub ran under it; dropped 2026-12-02 (dead under atl-sandbox).
/// 4. Kill-mode app-gate run after the install path gained certificate collection (ParsingPackageUtils.getSigningDetails -> ApkSignatureVerifier.verify): getsockopt (55), named by dmesg `type=1326`.
/// 5. Billing gate run (2026-11-24, same kernel) killed by its own filter: clock_nanosleep (230), named by dmesg's audit record (SIGSYS, sig=31). Caller: ART's 16-byte dex-cache pair seqlock (AOSP art/runtime/base/atomic_pair.h) spins 10 000 times, then NanoSleep(5000) -> glibc nanosleep = clock_nanosleep(CLOCK_REALTIME, 0, ...); nanosleep (35) is not listed.
///    Rare (inferred): the reader spins its 10 000 only while the slot's writer is descheduled mid-update; CPU contention makes that likelier. The census and the kill-mode gate runs never reached it. No cfg: libc gives the number per arch (riscv64 not measured).
/// 6. Dist tree run (2026-12-16, x86_64, glibc 2.41): the extracted tree's atl-installer has RUNPATH `$ORIGIN/../art/lib64` (dist rewrites the build dir's absolute one), and ld.so resolves `$ORIGIN` at exec, under this filter, with `readlinkat(AT_FDCWD, "/proc/self/exe")` (strace of the binary; kernel audit syscall=267, SIGSYS). x86_64 had only readlink (89); readlinkat is now listed on both arches. The build dir's absolute RUNPATH never reached it.
///
/// 7. Installer runs after the palette's real priorities (ART Thread::SetNativePriority -> PaletteSchedSetPriority reads the nice before it writes): getpriority (141) killed the installer, named by dmesg `type=1326` (32 records, sig=31, 2026-12-30). Reads a nice only.
///
/// The measurement gave 68 numbers (items 1-4), 69 with item 5, 70 on x86_64 with item 6, 71 with item 7; four of them (clone3, set_robust_list, rseq, membarrier) are newer.rs rows, which add statx and faccessat2 as Allow. socket(2) is absent from it: seccomp.rs allows it for AF_UNIX only. setpriority(2) is measured (ART's thread priorities); no EACCES from it reached the gate's stderr.
///
/// Final evidence (items 1-4): the installer gate green in kill mode with 0 denials in dmesg on three runs. Re-measure after installer, ART or glibc start-up code changes: a new call ends the run with SIGSYS, and dmesg names it.
pub const INSTALLER_SYSCALLS: &[i64] = &[
    // file and socket I/O (socket itself: AF_UNIX only, binderd-style rule in seccomp.rs); riscv64: open -> the openat already listed
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_writev,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_open,
    libc::SYS_openat,
    libc::SYS_close,
    libc::SYS_fstat,
    libc::SYS_newfstatat,
    // statx (riscv64 measured 2026-11-15: the first call after exec, statx(openat("/", O_PATH), ".", TYPE|INO|MNT_ID); x86_64 laptop 2026-11-18): a newer.rs row
    libc::SYS_lseek,
    libc::SYS_pread64,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_access,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_faccessat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_readlink,
    // both arches (item 6): glibc 2.41 ld.so expands `$ORIGIN` with readlinkat(AT_FDCWD, "/proc/self/exe")
    libc::SYS_readlinkat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_unlink,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_unlinkat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chmod,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_fchmodat,
    libc::SYS_fallocate,
    libc::SYS_fsync,
    libc::SYS_utimensat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_rename,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_renameat2,
    libc::SYS_getdents64,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_mkdir,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_mkdirat,
    libc::SYS_ftruncate,
    libc::SYS_getcwd,
    libc::SYS_statfs,
    libc::SYS_fstatfs,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_poll,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_ppoll,
    libc::SYS_fcntl,
    libc::SYS_ioctl,
    libc::SYS_connect,
    libc::SYS_getsockopt,
    // memory
    libc::SYS_mmap,
    libc::SYS_mprotect,
    libc::SYS_munmap,
    libc::SYS_mincore,
    libc::SYS_brk,
    libc::SYS_madvise,
    libc::SYS_memfd_create,
    libc::SYS_userfaultfd,
    // threads, signals, ids, priority
    // clone3, set_robust_list, rseq, membarrier (measured here): newer.rs rows
    libc::SYS_futex,
    libc::SYS_sched_yield,
    libc::SYS_sched_getaffinity,
    libc::SYS_setpriority,
    libc::SYS_getpriority,
    libc::SYS_set_tid_address,
    // riscv64 measured (sifive 2026-11-15, the run after statx): ART's code writes flush the icache by syscall; x86 icache is coherent, no counterpart
    #[cfg(target_arch = "riscv64")]
    SYS_RISCV_FLUSH_ICACHE,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigtimedwait,
    libc::SYS_sigaltstack,
    libc::SYS_tgkill,
    libc::SYS_restart_syscall,
    libc::SYS_gettid,
    libc::SYS_getpid,
    libc::SYS_getuid,
    libc::SYS_uname,
    libc::SYS_prlimit64,
    libc::SYS_getrandom,
    libc::SYS_clock_gettime,
    // ART's seqlock sleep (derivation item 5); no cfg
    libc::SYS_clock_nanosleep,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_arch_prctl,
    libc::SYS_prctl,
    libc::SYS_exit,
    libc::SYS_exit_group,
    // the sandbox's start-up: exec of the program (atl-sandbox's P installs the filter just before it)
    libc::SYS_execve,
];

/// What the dexopt helper's tree (atl-artd -> art_exec -> dex2oat64 / profman) calls beyond [`INSTALLER_SYSCALLS`] and the newer.rs rows: fork/exec of the programs and their supervision (clone, setpgid, pidfd_open, waitid), art_exec's capability drop (capget, capset), artd's output files (chown, fchmod, fdatasync, flock) and dex2oat's (msync; pwrite64 for an app image).
/// x86_64: strace of the helper and its children doing needed, dexopt, merge, rewrite, commit (2026-12-29, glibc 2.41). riscv64: the same names from the generic table (chown -> fchownat), not measured.
/// socket(2) stays AF_UNIX only. `kill` is not listed: atld cancels by killing the sandbox from outside.
pub const DEXOPT_SYSCALLS: &[i64] = &[
    libc::SYS_capget,
    libc::SYS_capset,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chown,
    #[cfg(target_arch = "riscv64")]
    libc::SYS_fchownat,
    libc::SYS_clone,
    libc::SYS_fchmod,
    libc::SYS_fdatasync,
    libc::SYS_flock,
    libc::SYS_msync,
    libc::SYS_pidfd_open,
    libc::SYS_pwrite64,
    libc::SYS_setpgid,
    libc::SYS_waitid,
];
