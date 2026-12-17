// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test nb-identity`: the identity native-bridge gates g1-g5 (the x86_64 engine, no QEMU), with the env they read taken from this checkout's out dir instead of set by hand.
//!
//! Needs `<out>/nb/x86_64` (the x86_64 NB build) and what `xtask test app` stages: `<out>/app/root/system/lib64/x86_64` (the guest's libc++.so) and `<out>/app/jni-fixture/android-21` (the test libraries). A missing dir fails the run by name.
//! Env per gate: `ATL_NB`, `ATL_NB_LIBCXX`, `ATL_NB_TESTLIB` (the fixture dir, then the NDK sysroot's lib dir with libc++_shared.so, as an APK's `lib/<abi>/` holds them). A break is the cargo feature `break-<name>` (names: atl-native-bridge build.rs `BREAKS`), never an environment variable.
//! Pass: every gate's cargo test exits 0, and g4's crossing band holds (`g4_band`).
//! The band is a wall-clock claim, so its miss is the starvation rule's `Late` over g4's crossing span: undecided (exit 4) on a starved host, red otherwise. Every other fault is judged.
//! Logs: `<out>/nb-identity/<gate>.log`. Default: mutating (cargo builds the gate targets, and each run writes its log).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use atl_host_load::Span;

use crate::arches;
use crate::out;
use crate::starvation::{self, Budget};
use crate::unit_use::{self, Echo, Units};
use crate::verdict::{Failure, Verdict};
use crate::wait::{self, Miss};

pub(crate) const PACKAGE: &str = "atl-native-bridge";
/// The identity gates: harness-less test targets of [`PACKAGE`], no feature.
pub(crate) const GATES: [&str; 5] = ["g1", "g2", "g3", "g4", "g5"];
/// The arches.toml row whose NB build and guest libraries this runs (the identity guest is the host arch).
pub(crate) const ARCH: &str = "x86_64";
const G2: &str = "g2";
/// g2's break: built with feature `break-fork_keep_ids` (build.rs `BREAKS`).
const G2_BREAK: &str = "fork_keep_ids";
const G4: &str = "g4";
/// g4's break: built with feature `break-g4_break` (build.rs `BREAKS`).
const G4_BREAK: &str = "g4_break";
/// Plan bridge1-plan step 3 g4: target < 50 ns per crossing, judged as ratios to the round's baseline (moved here from tests/g4.rs, which prints the ratios).
/// Derivation: the idle reference host's baseline is 5.1 ns; 50 / 5.1 = 9.8, rounded to 10 baselines.
const BAND_BASELINES: f64 = 10.0;
/// The band's wait name: a new name, never reused (the need ledger is per row + name).
const G4_WAIT: &str = "g4-crossings";

#[derive(clap::Args)]
pub struct Args {
    /// Native out dir holding `nb/x86_64` and `app/` (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/x86_64).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Deliberate break: g4 built with `break-g4_break` (syscalls on the crossed path): the band must fail.
    #[arg(long)]
    pub break_g4: bool,
    /// Deliberate break: g2 built with `break-fork_keep_ids` (the forked child keeps the parent's tid and cached pid): the fork row must fail.
    #[arg(long)]
    pub break_fork: bool,
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let out = out::out_dir(root, args.out.as_deref())?;
    let env = identity_env(root, &out, out.join("app/jni-fixture/android-21"))?;
    let dir = out.join("nb-identity");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut fails = Vec::new();
    // the faults the starvation rule weighs: one Late (g4's band) alone is excused
    let mut faults: Vec<Miss> = Vec::new();
    for gate in GATES {
        let brk = match gate {
            G4 if args.break_g4 => Some(G4_BREAK),
            G2 if args.break_fork => Some(G2_BREAK),
            _ => None,
        };
        match gate_run(root, &dir, &env, gate, brk) {
            Ok(stdout) if gate == G4 => match g4_band(&stdout) {
                Ok(text) => println!("g4 band: {text}"),
                Err(miss) => {
                    fails.push(Failure::step(gate, miss.text()));
                    faults.push(miss);
                }
            },
            Ok(_) => {}
            Err(e) => {
                fails.push(Failure::step(gate, format!("{e:#}")));
                faults.push(Miss::Wrong(format!("{e:#}")));
            }
        }
    }
    let judged = if faults.is_empty() {
        None
    } else {
        starvation::judge_row("nb-identity", &faults, "", "")
    };
    if let Some(code) = judged {
        return Ok(code);
    }
    let verdict = Verdict {
        cmd: "nb-identity",
        total: Some((GATES.len(), "gates")),
        skipped: Vec::new(),
        failures: fails,
    };
    println!("{}", verdict.line());
    Ok(if verdict.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The env the gates read, from `out`, with `fixture` as the test library dir. Each named dir must exist: a missing one names the step that stages it.
pub(crate) fn identity_env(
    root: &Path,
    out: &Path,
    fixture: PathBuf,
) -> Result<Vec<(&'static str, OsString)>> {
    let nb = out.join(format!("nb/{ARCH}"));
    let libcxx = out.join(format!("app/root/system/lib64/{ARCH}"));
    for dir in [&nb, &libcxx, &fixture] {
        ensure!(
            dir.is_dir(),
            "missing {}: build the {ARCH} NB and run `xtask test app` (it stages app/)",
            dir.display()
        );
    }
    let ndk = crate::ndk::default_ndk(root)?;
    let abi = arches::load(root)?
        .get(ARCH)
        .and_then(|a| a.guest.as_ref())
        .and_then(|g| g.android_abis.first().cloned())
        .with_context(|| format!("arches.toml has no [{ARCH}.guest] android_abis"))?;
    let sysroot_lib = crate::ndk::sysroot_lib(&ndk, &abi)?;
    let testlib = std::env::join_paths([fixture, sysroot_lib])
        .context("ATL_NB_TESTLIB: a path holds the separator")?;
    Ok(vec![
        ("ATL_NB", nb.into_os_string()),
        ("ATL_NB_LIBCXX", libcxx.into_os_string()),
        ("ATL_NB_TESTLIB", testlib),
    ])
}

/// One gate: its test executable (gate_build.rs `test_bin`, built by check's prebuild, or the `brk` break's build) run under `env` from the package dir, as `cargo test` runs it; log to `dir/<gate>.log`; a nonzero exit fails it. Ok: its stdout.
fn gate_run(
    root: &Path,
    dir: &Path,
    env: &[(&'static str, OsString)],
    gate: &str,
    brk: Option<&str>,
) -> Result<String> {
    let exe = crate::gate_build::test_bin(root, PACKAGE, gate, brk)?;
    let mut cmd = Command::new(exe);
    cmd.envs(env.iter().map(|(k, v)| (*k, v)))
        .current_dir(root.join("crates").join(PACKAGE));
    let run =
        unit_use::run(&mut cmd, Units::Plain, Echo::Nothing).context("running the gate's test")?;
    let log = dir.join(format!("{gate}.log"));
    std::fs::write(
        &log,
        [run.stdout.as_bytes(), run.stderr.as_bytes()].concat(),
    )?;
    ensure!(
        run.status.success(),
        "{gate} exited {}, log {}",
        run.status,
        log.display()
    );
    Ok(run.stdout)
}

/// g4's crossing figures and its span (CLOCK_MONOTONIC ns), as tests/g4.rs prints them: `g4-crossing: runs= calls= base_ns= g2h_ns= h2g_ns= g2h_ratio= h2g_ratio= from_ns= to_ns=`.
/// The ratios (median round per direction) are judged; the ns minima are information.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Crossing {
    runs: u64,
    calls: u64,
    base: f64,
    g2h: f64,
    h2g: f64,
    g2h_ratio: f64,
    h2g_ratio: f64,
    from: i64,
    to: i64,
}

impl Crossing {
    fn span(&self) -> Span {
        Span {
            from_ns: self.from,
            to_ns: self.to,
        }
    }
}

/// The `g4-crossing:` line of g4's stdout; None when absent or a field does not parse.
fn crossing(stdout: &str) -> Option<Crossing> {
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("g4-crossing: "))?;
    let field = |key: &str| {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
    };
    Some(Crossing {
        runs: field("runs")?.parse().ok()?,
        calls: field("calls")?.parse().ok()?,
        base: field("base_ns")?.parse().ok()?,
        g2h: field("g2h_ns")?.parse().ok()?,
        h2g: field("h2g_ns")?.parse().ok()?,
        g2h_ratio: field("g2h_ratio")?.parse().ok()?,
        h2g_ratio: field("h2g_ratio")?.parse().ok()?,
        from: field("from_ns")?.parse().ok()?,
        to: field("to_ns")?.parse().ok()?,
    })
}

/// The band: guest->host net and host->guest, each the median round's ratio to the baseline, both < [`BAND_BASELINES`]. Ok: the measures; Err: the text naming the miss.
/// The ns minima ride along for the reader; the verdict is the ratios.
fn band(c: &Crossing) -> Result<String, String> {
    let ns = format!(
        "(min ns: baseline {:.2}, guest->host {:.2}, host->guest {:.2})",
        c.base, c.g2h, c.h2g
    );
    if c.g2h_ratio >= BAND_BASELINES || c.h2g_ratio >= BAND_BASELINES {
        Err(format!(
            "outside the band: guest->host net {:.2} baselines, host->guest {:.2} baselines, band < {BAND_BASELINES} baselines {ns}",
            c.g2h_ratio, c.h2g_ratio
        ))
    } else {
        Ok(format!(
            "net {:.2} baselines, host->guest {:.2} baselines, band < {BAND_BASELINES} baselines {ns}",
            c.g2h_ratio, c.h2g_ratio
        ))
    }
}

/// g4's band from its exit-0 stdout. Ok: the measures. Err: `Late` over the crossing span when the band misses (starvation rule), `Wrong` when g4 printed no crossing line.
/// Records the wait on every evaluation (pass or fail). Bound: a round with every loop at the band edge takes baseline (1) + guest->host (1 + BAND_BASELINES) + host->guest (BAND_BASELINES) = 2 + 2 x BAND_BASELINES baselines per call, x runs x calls, at the baseline minimum; text only.
fn g4_band(stdout: &str) -> Result<String, Miss> {
    let c =
        crossing(stdout).ok_or_else(|| Miss::Wrong("g4 printed no crossing line".to_owned()))?;
    let bound = Duration::from_nanos(
        (c.runs as f64 * c.calls as f64 * c.base * (2.0 + 2.0 * BAND_BASELINES)) as u64,
    );
    let took = starvation::elapsed(c.span());
    let need = wait::derived_need(G4_WAIT);
    wait::record(G4_WAIT, took, bound, need);
    band(&c).map_err(|why| Miss::Late {
        name: G4_WAIT.to_owned(),
        why,
        budget: Some(Budget {
            wait: G4_WAIT.to_owned(),
            bound,
            need,
            span: c.span(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::starvation::samples::load;
    use crate::starvation::{Run, red};

    /// A band miss over 0.5..1.5 s (took 1 s) with need 100 ms: the s6-app test shape. Hand Budget (the test's need, not a product one).
    fn band_miss() -> Miss {
        Miss::Late {
            name: G4_WAIT.to_owned(),
            why: "outside the band: guest->host net 59.00 ns".to_owned(),
            budget: Some(Budget {
                wait: G4_WAIT.to_owned(),
                bound: Duration::from_secs(1),
                need: Some(Duration::from_millis(100)),
                span: Span {
                    from_ns: 500_000_000,
                    to_ns: 1_500_000_000,
                },
            }),
        }
    }

    #[test]
    fn the_crossing_line_round_trips() {
        let out = "g4: FSGSBASE yes; ...\ng4-crossing: runs=10 calls=10000000 base_ns=4.50 g2h_ns=30.00 h2g_ns=20.25 g2h_ratio=2.5000 h2g_ratio=4.5000 from_ns=1000000000 to_ns=2000000000\n";
        assert_eq!(
            crossing(out),
            Some(Crossing {
                runs: 10,
                calls: 10_000_000,
                base: 4.5,
                g2h: 30.0,
                h2g: 20.25,
                g2h_ratio: 2.5,
                h2g_ratio: 4.5,
                from: 1_000_000_000,
                to: 2_000_000_000,
            })
        );
        assert_eq!(crossing("g4: FSGSBASE yes\n"), None);
    }

    #[test]
    fn a_band_miss_on_a_starved_host_is_undecided() {
        let miss = band_miss();
        let starved = load(490, 5, 500);
        assert!(
            red(&Run::cpu(G4, Some(&starved)), &[&miss], "").is_some(),
            "starved host: undecided (Some)"
        );
        let quiet = load(0, 5, 500);
        assert!(
            red(&Run::cpu(G4, Some(&quiet)), &[&miss], "").is_none(),
            "quiet host: the red stands (None)"
        );
    }

    #[test]
    fn a_band_miss_beside_another_gate_failure_is_judged() {
        let miss = band_miss();
        let wrong = Miss::Wrong("g1 exited 1".to_owned());
        let starved = load(490, 5, 500);
        assert!(
            red(&Run::cpu(G4, Some(&starved)), &[&miss, &wrong], "").is_none(),
            "two faults: no excuse, the red stands (None)"
        );
    }

    #[test]
    fn a_slow_host_to_guest_leaves_the_band() {
        let slow_h2g = Crossing {
            runs: 10,
            calls: 10_000_000,
            base: 4.5,
            g2h: 34.5,
            h2g: 52.25,
            g2h_ratio: 3.0,
            h2g_ratio: 11.5,
            from: 0,
            to: 1,
        };
        assert!(band(&slow_h2g).is_err(), "h2g ratio 11.5 >= 10 baselines");
        let slow_g2h = Crossing {
            g2h_ratio: 10.5,
            h2g_ratio: 2.0,
            ..slow_h2g
        };
        assert!(
            band(&slow_g2h).is_err(),
            "g2h net ratio 10.5 >= 10 baselines"
        );
        let inside = Crossing {
            g2h_ratio: 3.0,
            h2g_ratio: 9.5,
            ..slow_h2g
        };
        assert!(band(&inside).is_ok(), "both under 10 baselines");
    }
}
