// SPDX-License-Identifier: AGPL-3.0-or-later
#![cfg(atl_nb_identity)]
//! Spike gate g4 (bridge-1 route N): crossing cost. RUNS rounds of CALLS calls each; per round the three loops run back to back, so a load change moves all of them together:
//! - baseline: a guest loop (`g4_guest_loop`, run on a stand-in guest TCB) calls `base_target`, an empty host function (loop + indirect call, no crossing);
//! - guest->host: the same guest loop calls an engine thunk (`identity::bind`) bound to `crossed_target`: shadow-stack push, FS switch both ways;
//! - host->guest: a host loop calls `identity::Identity`'s `Engine::call` on an empty guest function: FS switch both ways.
//!
//! The judged figures are per-round ratios to that round's baseline: guest->host net (g2h - baseline) / baseline, and host->guest / baseline. The verdict takes the median round of each: a ratio has no one-sided error, so the minimum is not the estimate (foreign load slows the baseline in the same round).
//! Reports median and min-max ns per call over the rounds, and whether the CPU has FSGSBASE (without it the engine refuses to start).
//! Gate: FS restored, and the host target ran exactly RUNS x CALLS times, the baseline target too. Prints the machine line `g4-crossing:` (the two ratios, the ns minima for information, and the crossing span on CLOCK_MONOTONIC).
//! The band (ratios, nb_identity.rs `band`) is judged by `xtask test nb-identity`, which reads that line and has the third outcome: a starved host there is undecided, not red. `cargo test` has none, so this binary judges no timing.
//! Deliberate break: `--features break-g4_break` adds SYSCALLS_IN_BREAK `getppid` syscalls to the crossed path only -> guest->host must leave the band.
//! Timing is wall clock on an uncontrolled host (WSL2 here): a band, not a measurement of record; run in release (`--release`) for numbers worth reporting.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a harness-less gate: its verdict lines are its output"
)]

mod common;

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use atl_native_bridge::engine::{Engine, HostThread, Tp, identity};

/// Plan: 10 runs x 1e7 calls.
const RUNS: usize = 10;
const CALLS: usize = 10_000_000;
/// Words of the stand-in guest TCB (as g1 stage 0).
const FAKE_TCB_WORDS: usize = 64;
/// The break's syscalls per host call: one syscall is ~50-100 ns on x86_64 with mitigations, so 4 put guest->host well past the band (BAND_BASELINES x baseline).
#[cfg(atl_g4_break)]
const SYSCALLS_IN_BREAK: usize = 4;

std::arch::global_asm!(
    ".text",
    // g4_guest_loop(n, f): calls f() n times; callee-saved only, no TLS
    ".globl g4_guest_loop",
    "g4_guest_loop:",
    "    push %rbx",
    "    push %r12",
    "    sub $8, %rsp",
    "    mov %rdi, %rbx",
    "    mov %rsi, %r12",
    "1:  call *%r12",
    "    dec %rbx",
    "    jnz 1b",
    "    add $8, %rsp",
    "    pop %r12",
    "    pop %rbx",
    "    ret",
    ".globl g4_guest_empty",
    "g4_guest_empty:",
    "    ret",
    options(att_syntax)
);

unsafe extern "C" {
    fn g4_guest_loop(n: usize, f: usize);
    fn g4_guest_empty();
}

/// Calls of the crossed target (g2h only). base_target counts apart, so the exact-count check sees each path alone.
static HOST_CALLS: AtomicU64 = AtomicU64::new(0);
static BASE_CALLS: AtomicU64 = AtomicU64::new(0);

extern "C" fn host_target() {
    HOST_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// The baseline's empty host function: one atomic add, as host_target's, so the crossing's host call and the baseline pay the same.
extern "C" fn base_target() {
    BASE_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// What the thunk reaches: host_target, plus the break's syscalls (only on the crossed path, so the baseline does not cancel them).
extern "C" fn crossed_target() {
    #[cfg(atl_g4_break)]
    for _ in 0..SYSCALLS_IN_BREAK {
        // SAFETY: getppid has no preconditions.
        unsafe { libc::syscall(libc::SYS_getppid) };
    }
    host_target();
}

/// ns per call of `f()` running `CALLS` calls.
fn timed(f: impl FnOnce()) -> f64 {
    let t = Instant::now();
    f();
    t.elapsed().as_nanos() as f64 / CALLS as f64
}

/// (median, min, max).
fn stats(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(f64::total_cmp);
    let m = (v[RUNS / 2 - 1] + v[RUNS / 2]) / 2.0;
    (m, v[0], v[RUNS - 1])
}

fn run() -> Result<String, String> {
    if !identity::supported() {
        return Err("FSGSBASE: no (the engine cannot cross)".into());
    }
    let host = identity::fs_base();
    let tcb = Box::leak(vec![0usize; FAKE_TCB_WORDS].into_boxed_slice()).as_mut_ptr() as usize;
    let ht = HostThread::leak();
    // SAFETY: a leaked FAKE_TCB_WORDS-word stand-in TCB (bionic's: 11 words); the record is leaked.
    unsafe { identity::init_tcb(tcb, &raw mut *ht) };
    let thunk = identity::bind(crossed_target as *const () as usize).ok_or("no free thunk")?;
    let target = base_target as *const () as usize;
    let lp = g4_guest_loop as *const () as usize;
    let empty = g4_guest_empty as *const () as usize;
    // one round: (baseline, guest->host, host->guest) ns per call, back to back
    // the crossing span: from before the first round to after the last, on the samples' clock
    let mut rounds = Vec::with_capacity(RUNS);
    let from = atl_host_load::monotonic_ns();
    for _ in 0..RUNS {
        let base = timed(|| {
            // SAFETY: the guest loop touches no TLS; base_target, called on the guest FS, only does an atomic add.
            unsafe { identity::Identity.call(ht, Tp::Guest(tcb), lp, &[CALLS, target, 0, 0]) };
        });
        let g2h = timed(|| {
            // SAFETY: as above; the thunk crosses back to crossed_target on the host FS.
            unsafe { identity::Identity.call(ht, Tp::Guest(tcb), lp, &[CALLS, thunk, 0, 0]) };
        });
        let h2g = timed(|| {
            for _ in 0..CALLS {
                // SAFETY: the empty guest fn touches nothing.
                unsafe { identity::Identity.call(ht, Tp::Guest(tcb), empty, &[0; 4]) };
            }
        });
        rounds.push((base, g2h, h2g));
    }
    let to = atl_host_load::monotonic_ns();
    if identity::fs_base() != host {
        // SAFETY: this thread's own thread pointer, read above.
        unsafe { identity::set_fs_base(host) };
        return Err("FS not host after the runs".into());
    }
    let calls = HOST_CALLS.load(Ordering::Relaxed);
    if calls != (RUNS * CALLS) as u64 {
        return Err(format!(
            "host target ran {calls} times, want {}",
            RUNS * CALLS
        ));
    }
    let base_calls = BASE_CALLS.load(Ordering::Relaxed);
    if base_calls != (RUNS * CALLS) as u64 {
        return Err(format!(
            "base target ran {base_calls} times, want {}",
            RUNS * CALLS
        ));
    }
    let base = stats(rounds.iter().map(|r| r.0).collect());
    let g2h = stats(rounds.iter().map(|r| r.1).collect());
    let h2g = stats(rounds.iter().map(|r| r.2).collect());
    // the judged figures: the median round's ratio per direction
    let net_ratio = stats(rounds.iter().map(|r| (r.1 - r.0) / r.0).collect()).0;
    let h2g_ratio = stats(rounds.iter().map(|r| r.2 / r.0).collect()).0;
    println!(
        "g4: FSGSBASE yes; {RUNS} rounds x {CALLS}: baseline loop+call median {:.2} ns ({:.2}-{:.2}); guest->host median {:.2} ns ({:.2}-{:.2}); host->guest median {:.2} ns ({:.2}-{:.2}); per round, median: net/baseline {net_ratio:.2}, host->guest/baseline {h2g_ratio:.2}",
        base.0, base.1, base.2, g2h.0, g2h.1, g2h.2, h2g.0, h2g.1, h2g.2
    );
    println!(
        "g4-crossing: runs={RUNS} calls={CALLS} base_ns={:.2} g2h_ns={:.2} h2g_ns={:.2} g2h_ratio={net_ratio:.4} h2g_ratio={h2g_ratio:.4} from_ns={from} to_ns={to}",
        base.1, g2h.1, h2g.1
    );
    Ok(format!(
        "net {net_ratio:.2} baselines, host->guest {h2g_ratio:.2} baselines (medians of {RUNS} rounds; band: xtask test nb-identity)"
    ))
}

fn main() -> ExitCode {
    let mut v = common::Verdict::new("g4");
    v.stage(Some(run().map(|m| println!("g4: {m}"))));
    v.finish()
}
