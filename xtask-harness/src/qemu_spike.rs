// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test qemu-spike`: the QEMU engine spike (crates/atl-qemu-engine, QEMU bridge plan Q2) against its fixture, then every break.
//!
//! Library: the `--pic` build's own link line for `qemu-<target>` (`ninja -t commands`), linked `-shared` instead, `main` aliased `atl_qemu_user_main` (`--defsym`), QEMU's plugin `--dynamic-list` dropped. No QEMU file is compiled differently: this is D7 with a link-time change only.
//! Fixture: `xtask-harness/testdata/qemu-spike/fixture.c`, static bionic by the NDK clang; QEMU's `main` loads it with `-B <guest base>`. Its binding pool (gate l) is `atl_bridgegen::aarch64::pool_asm` text, assembled by the same clang into the fixture; `check_pool` reads the pool back from the built binary.
//! Harness: `cargo test -p atl-qemu-engine --features qemu --test spike` with `ATL_QEMU_BUILD` (layouts), `ATL_QEMU_SPIKE_SO`, `ATL_QEMU_SPIKE_FIXTURE`, `ATL_QEMU_SIGCHAIN_OBJ` (AOSP libsigchain's object, built here from `art/sigchainlib/sigchain.cc` as-is); its own target dir under the spike dir, so the cfg breaks rebuild only it.
//! Pass: the plain run prints `spike: (x) ok` for every gate and exits 0; each break run leaves its gate without `ok` and exits nonzero.
//! Breaks: `no-p1` relinks with the pin's unpatched `cpu_loop.c` (compiled with the build's own command: P1 removed, nothing else); `no-access-ok` relinks with the pin's `uaccess.c` and `qemu.h` (upstream access_ok: gate (o) red); `whole-range` relinks with access_ok as one range, before the page walk (gate (p) red);`guest-base` runs `-B` [`SHIFTED_BASE`]; `bind-id` links a pool whose slots carry id + 1 (a text edit of the emitted pool, `pool_text`); the rest are atl-qemu-engine build.rs `BREAKS`.
//! Output: `<out>/qemu/<target>-linux-user-pic/spike/`: the libraries, the fixture, one log per run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use atl_bridgegen::{aarch64, engine_abi};
use atl_layout::Layout;
use object::read::archive::ArchiveFile;
use object::{Object, ObjectSection, ObjectSymbol};

use crate::git::git_raw;
use crate::ndk::NdkTarget;
use crate::qemu::{self, Build, GUEST_API};
use crate::rv_qemu::CAS16_LOCK_LINE;
use crate::sources;
use crate::test_apks::sha256_hex;
use crate::unit_use::{self, Echo, Units};
use crate::verdict::{Failure, Verdict};
use crate::{arches, build_state, cross, deps};

mod arm;

/// The guest fixtures' directory: `fixture.c` (aarch64), `fixture_arm.c` (arm, [`arm`]).
const FIXTURE_DIR: &str = "xtask-harness/testdata/qemu-spike";
const FIXTURE_SRC: &str = "xtask-harness/testdata/qemu-spike/fixture.c";
/// The engine `.so`'s file name per arch (`libatl_engine_arm64.so`, plan Q5-1a).
fn engine_name(arch: &str) -> String {
    format!("libatl_engine_{arch}.so")
}
/// P1's call site: the one object the `no-p1` break replaces.
const CPU_LOOP: &str = "linux-user/aarch64/cpu_loop.c";
const UACCESS: &str = "linux-user/uaccess.c";
const QEMU_H: &str = "linux-user/qemu.h";
/// linux-user's `main`, whose `parse_args` patch 0003 stops reading `QEMU_*` variables.
const MAIN_C: &str = "linux-user/main.c";
/// The QEMU option variables the boot gate sets; the engine must ignore them (spike.rs gate (z) checks they are set). `QEMU_CPU=help` read by QEMU lists the models and exits before BOOT.
pub(crate) const QEMU_ENV_PROBE: [(&str, &str); 2] = [("QEMU_CPU", "help"), ("QEMU_STRACE", "1")];
const PACKAGE: &str = "atl-qemu-engine";
/// Gates of tests/refused.rs.
const REFUSED_GATES: &str = "D123456789H";
/// What must turn gates of tests/refused.rs red: the engine break (None: the plain engine with the range refusing aligned words too, so the split pieces are refused), the gate, a text the run must print.
const REFUSED_BREAKS: [(Option<&str>, char, &str); 6] = [
    (Some("no-refused"), '1', "differs from the image"),
    (Some("split-no-mark"), '2', REFUSED_LOOP),
    (Some("split-no-mark"), '5', REFUSED_LOOP),
    (Some("split-no-mark"), '6', REFUSED_LOOP),
    (Some("split-handled"), '4', REFUSED_LOOP),
    (None, '3', "(3) FAIL row 1 split"),
];
/// Seconds one run of tests/refused.rs may take; it needs about 5.
const REFUSED_TIMEOUT_SECS: u32 = 60;
/// tests/refused.rs at its refusal cap.
const REFUSED_LOOP: &str = "refusal cap reached";
const GATES: [char; 25] = [
    'B', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 's', 't',
    'u', 'v', 'w', 'x', 'y', 'H',
];
/// Thunk slots in the fixture's pool, as the NB pool is sized (atl-native-bridge build.rs: stub rows + fixed bindings + JNI slots, rounded to a power of two; 3860 + 6 + 256 > 4096). Gate (l) uses the last slot, 8191.
const POOL_SLOTS: u32 = 8192;
/// The pool's symbol and its alignment (`.p2align 12` in `aarch64::pool_asm`).
const POOL_SYMBOL: &str = "atl_bind_pool";
const POOL_ALIGN: u64 = 1 << 12;
/// Bytes per thunk: two words.
const THUNK_BYTES: u64 = 8;
const POOL_BYTES: u64 = POOL_SLOTS as u64 * THUNK_BYTES;
/// The id offset of the `bind-id` break: every slot carries `slot + POOL_SKEW`.
const POOL_SKEW: u32 = 1;
/// The load/store helpers' object of a QEMU user build (accel/tcg/user-exec.c with ldst_atomicity.c.inc), under the build dir.
const USER_EXEC_O: &str = "libuser.a.p/accel_tcg_user-exec.c.o";
/// The trace event ahead of the `cpu_loop_exit_atomic` of an aligned 16-byte load (`load_atomic16_or_exit`): the compiler drops it exactly where the helper always has a 16-byte atomic.
const ATOM16_EXIT: &str = "_TRACE_LOAD_ATOM16_OR_EXIT_FALLBACK_DSTATE";
/// Names the expected tier to the spike harness (spike.rs gate (z)).
pub(crate) const CPU_TIER_ENV: &str = "ATL_ENGINE_CPU_TIER";
/// Per harness run. A run that outlives it hangs (the fatal path in the module doc: QEMU's `die_with_signal`, a SIGSEGV that sigchain's SIG_DFL revert does not end) and counts as failed.
const RUN_TIMEOUT_SECS: u32 = 240;
/// Whether `timeout` ended the command: 124 when the limit did, 137 when the `-s KILL` both harnesses pass did (timeout(1); run_apk.rs `stopped_at_limit` reads the same two).
fn killed_at_limit(code: Option<i32>) -> bool {
    matches!(code, Some(124 | 137))
}
/// The non-identity guest base of the `guest-base` break: 1 TiB, free in an x86_64 process (PIE and heap sit near 0x55.., mmap near 0x7f..) and page aligned.
/// Not 4096: with any nonzero base QEMU also maps guest page 0 (`pgb_addr_set`), and host 4096 is below `mmap_min_addr` (65536), so QEMU refuses to start and gate (c) is never reached.
const SHIFTED_BASE: &str = "0x10000000000";

#[derive(clap::Args)]
pub struct Args {
    /// arches.toml guest row whose `qemu_target` is driven: arm64 (the full spike) or arm (the arm32 spike, `qemu_spike/arm.rs`).
    #[arg(long, default_value = qemu::DEFAULT_ARCH)]
    pub arch: String,
    /// Out dir (default: as for `xtask qemu`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Only the plain run, no breaks.
    #[arg(long)]
    pub no_breaks: bool,
    /// arches.toml host row the engine runs on (default: the build machine). Another arch builds only the engine `.so` from the cross PIC build (`xtask qemu --pic --host`), gated by exports, the sigaction route and the host's isa gate; the runtime gates run there.
    #[arg(long)]
    pub host: Option<String>,
}

/// A break that compiles one pin file in place of the build's copy. `beside`: pin files written next to it, since a quoted include resolves from the including file's directory first. `whole_range`: the `qemu.h` beside is the build's, with access_ok in its pre-page-walk form, not the pin's.
#[derive(Clone, Copy)]
struct Swap {
    file: &'static str,
    beside: &'static [&'static str],
    whole_range: bool,
}

/// P1 removed: the pin's `cpu_loop.c`.
const NO_P1: Swap = Swap {
    file: CPU_LOOP,
    beside: &[],
    whole_range: false,
};
/// QEMU's option variables read again: the pin's `main.c` (patch 0003 removed; `QEMU_CPU=help` then ends the engine before BOOT).
const ENV_OPTIONS: Swap = Swap {
    file: MAIN_C,
    beside: &[],
    whole_range: false,
};
/// access_ok as upstream: the pin's `uaccess.c`, with the pin's `qemu.h` beside it (`uaccess.c` includes it quoted).
const NO_ACCESS_OK: Swap = Swap {
    file: UACCESS,
    beside: &[QEMU_H],
    whole_range: false,
};
/// access_ok with the identity check as one range (the form before the page walk): the build's `uaccess.c` and `qemu.h`, the latter with [`WHOLE_RANGE_ACCESS_OK`] in place of `access_ok_untagged`. A range straddling a QEMU-known page and host memory fails (gate (p) red).
const WHOLE_RANGE: Swap = Swap {
    file: UACCESS,
    beside: &[QEMU_H],
    whole_range: true,
};
/// The identity check as one range: accepted when no QEMU page covers the range, else the upstream flag check. The page-walk patch replaces it; this text is the break's.
const WHOLE_RANGE_ACCESS_OK: &str = r#"static inline bool access_ok_untagged(int type, abi_ulong addr, abi_ulong size)
{
    bool locked;
    bool unmapped;

    if (size == 0
        ? !guest_addr_valid_untagged(addr)
        : !guest_range_valid_untagged(addr, size)) {
        return false;
    }
    if (guest_base == 0 && size != 0) {
        locked = have_mmap_lock();
        if (!locked) {
            mmap_lock();
        }
        unmapped = page_check_range_empty((vaddr)addr, (vaddr)addr + size - 1);
        if (!locked) {
            mmap_unlock();
        }
        if (unmapped) {
            return true;
        }
    }
    return page_check_range((target_ulong)addr, size, type);
}
"#;

/// The build's `qemu.h` with its `access_ok_untagged` replaced by [`WHOLE_RANGE_ACCESS_OK`] (the function ends at its first `\n}\n`).
fn whole_range_header(src: &Path) -> Result<String> {
    const HEAD: &str = "static inline bool access_ok_untagged(";
    let text =
        std::fs::read_to_string(src.join(QEMU_H)).with_context(|| format!("reading {QEMU_H}"))?;
    ensure!(
        text.matches(HEAD).count() == 1,
        "{QEMU_H}: {HEAD} is not present exactly once"
    );
    let start = text.find(HEAD).context("access_ok_untagged")?;
    let close = text[start..]
        .find("\n}\n")
        .with_context(|| format!("{QEMU_H}: access_ok_untagged has no closing brace"))?;
    let end = start + close + "\n}\n".len();
    Ok(format!(
        "{}{WHOLE_RANGE_ACCESS_OK}{}",
        &text[..start],
        &text[end..]
    ))
}

/// One harness run: which library, guest base and engine break, and the gate it must turn red (None = all green).
struct RunSpec {
    name: &'static str,
    swap: Option<Swap>,
    /// The fixture whose pool slots carry `slot + POOL_SKEW` (the `bind-id` break), not the production pool.
    pool_skew: bool,
    base: &'static str,
    engine_break: Option<&'static str>,
    red: Option<char>,
}

const RUNS: &[RunSpec] = &[
    RunSpec {
        name: "plain",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: None,
        red: None,
    },
    RunSpec {
        name: "no-p1",
        swap: Some(NO_P1),
        pool_skew: false,
        base: "0",
        engine_break: None,
        // without P1 no trap reaches the host, BOOT included: the process ends inside the boot
        red: Some('B'),
    },
    RunSpec {
        name: "no-access-ok",
        swap: Some(NO_ACCESS_OK),
        pool_skew: false,
        base: "0",
        engine_break: None,
        red: Some('o'),
    },
    RunSpec {
        name: "whole-range",
        swap: Some(WHOLE_RANGE),
        pool_skew: false,
        base: "0",
        engine_break: None,
        red: Some('p'),
    },
    RunSpec {
        name: "ret-reg",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("ret-reg"),
        red: Some('a'),
    },
    RunSpec {
        name: "guest-base",
        swap: None,
        pool_skew: false,
        base: SHIFTED_BASE,
        engine_break: None,
        red: Some('c'),
    },
    RunSpec {
        name: "fault-route",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("fault-route"),
        red: Some('d'),
    },
    RunSpec {
        name: "no-fault-report",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-fault-report"),
        red: Some('d'),
    },
    RunSpec {
        name: "chain-order",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("chain-order"),
        red: Some('e'),
    },
    RunSpec {
        name: "drop-accerr",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("drop-accerr"),
        red: Some('f'),
    },
    RunSpec {
        name: "boot-only",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("boot-only"),
        red: Some('g'),
    },
    // gate (i)'s child hangs (observed): QEMU's own threads take the kill, the faulting thread sleeps in sigsuspend; spike.rs `CHILD_DEADLINE` kills it
    RunSpec {
        name: "no-fatal",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-fatal"),
        red: Some('i'),
    },
    // gate (k)'s child re-faults under SIG_IGN until spike.rs `CHILD_DEADLINE` kills it
    RunSpec {
        name: "ign-loop",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("ign-loop"),
        red: Some('k'),
    },
    // gate (l): the bit-14 decode lets the bind thunk's svc reach QEMU's syscall path (getpid), so no bind trap arrives
    RunSpec {
        name: "bind-decode",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("bind-decode"),
        red: Some('l'),
    },
    // gate (l): every pool slot carries the next id, so the trap names the wrong binding
    RunSpec {
        name: "bind-id",
        swap: None,
        pool_skew: true,
        base: "0",
        engine_break: None,
        red: Some('l'),
    },
    // gate (u), the first gate with concurrent attached threads (it runs before (m)): they all run on the boot CPU's one state
    RunSpec {
        name: "shared-cpu",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("shared-cpu"),
        red: Some('u'),
    },
    // gate (n), the first attach (its creator thread): lock_user reads a NULL thread_cpu
    RunSpec {
        name: "skip-thread-cpu",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("skip-thread-cpu"),
        red: Some('n'),
    },
    // gate (n), the first attach: the attached thread's first translation runs with a NULL tcg_ctx
    RunSpec {
        name: "skip-tcg",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("skip-tcg"),
        red: Some('n'),
    },
    // gate (m): an attached thread has no return stub, so its first guest call asserts
    RunSpec {
        name: "ret-stub-local",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("ret-stub-local"),
        red: Some('m'),
    },
    // gate (s): every attached CPU runs on one guest stack, so the last filler's words replace the others'
    RunSpec {
        name: "shared-stack",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("shared-stack"),
        red: Some('s'),
    },
    // gate (t): the guard page is ordinary stack memory, so the store below the stack succeeds
    RunSpec {
        name: "no-guard",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-guard"),
        red: Some('t'),
    },
    // gate (u): a child attached while the parent runs copies the parent's live CPU and sp, so its frames sit outside its own stack
    RunSpec {
        name: "copy-caller",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("copy-caller"),
        red: Some('u'),
    },
    // gate (x): QEMU's handler stays the user action, so the host fault after the guest one dies in its die_from_signal instead of reaching the previous action
    RunSpec {
        name: "no-restore",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-restore"),
        red: Some('x'),
    },
    // gate (y): guest faults go through the user action, which the child's later sigaction replaces
    RunSpec {
        name: "user-route",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("user-route"),
        red: Some('y'),
    },
    // gate (w): the host thread's ud2 reaches QEMU's handler, which reads its NULL thread_cpu: the child dies by SIGSEGV, not SIGILL
    RunSpec {
        name: "no-core-restore",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-core-restore"),
        red: Some('w'),
    },
    // gate (e): the special registered without SIGCHAIN_ALLOW_NORETURN: after gate (d)'s guest fault longjmps out, the boot thread's faults skip both specials; (e)'s child reaches the previous action with no special call ("ran before the special handler"), and gate (f)'s host write then ends the run in the previous handler
    RunSpec {
        name: "no-noreturn",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-noreturn"),
        red: Some('e'),
    },
    // gate (v): no guest alternate stack, so the SA_ONSTACK handler for the overflow cannot run and QEMU kills the child
    RunSpec {
        name: "no-altstack",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("no-altstack"),
        red: Some('v'),
    },
    // gate (v): one alternate stack for every CPU, so the two threads' ranges overlap
    RunSpec {
        name: "shared-altstack",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("shared-altstack"),
        red: Some('v'),
    },
    // gate (v): an 8 KiB alternate stack, not bionic's 32 KiB
    RunSpec {
        name: "small-altstack",
        swap: None,
        pool_skew: false,
        base: "0",
        engine_break: Some("small-altstack"),
        red: Some('v'),
    },
];

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let b = qemu::plan_on(
        root,
        &args.arch,
        args.host.as_deref(),
        args.out.as_deref(),
        true,
    )?;
    qemu::objects(root, &b)?;
    if let Some(c) = &b.cross {
        return cross_engine_so(root, &b, c);
    }
    // arm32 guests: their own spike (phase 4 P1); no engine `.so` until engine ABI 4.0
    if b.target == "arm" {
        return Ok(if arm::run(root, &b, args.no_breaks)? {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let dir = b.dir.join("spike");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let so = link(&b, &dir.join("libqemu-spike.so"), None)?;
    let plain = fixture(root, &b, &dir, "fixture", 0)?;
    let skewed = fixture(root, &b, &dir, "fixture-skew", POOL_SKEW)?;
    let sigchain = sigchain(root, &dir)?;
    let runs: Vec<&RunSpec> = RUNS
        .iter()
        .filter(|r| !args.no_breaks || r.red.is_none())
        .collect();
    let mut fails = Vec::new();
    engine_so(root, &b, &dir, args.no_breaks, &mut fails)?;
    if let Err(e) = check_pool(&plain) {
        fails.push(Failure::step("pool", format!("{e:#}")));
    }
    for spec in &runs {
        let lib = match spec.swap {
            Some(swap) => unpatched(root, &b, &dir, spec.name, swap)?,
            None => so.clone(),
        };
        let fx = if spec.pool_skew { &skewed } else { &plain };
        if let Err(e) = harness(root, &b, &dir, spec, &lib, fx, &sigchain) {
            fails.push(Failure::step(spec.name, format!("{e:#}")));
        }
    }
    let verdict = Verdict {
        cmd: "qemu-spike",
        total: Some((runs.len(), "runs")),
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

/// The executable's link command, as words (meson writes it unquoted).
fn link_words(b: &Build) -> Result<Vec<String>> {
    let out = Command::new(&b.ninja)
        .arg("-C")
        .arg(b.build_dir())
        .args(["-t", "commands", &b.exe_name()])
        .output()
        .context("ninja -t commands")?;
    ensure!(
        out.status.success(),
        "ninja -t commands {} failed",
        b.exe_name()
    );
    let text = String::from_utf8(out.stdout)?;
    let line = text.lines().last().context("no link command")?;
    ensure!(
        !line.contains('\''),
        "quoted link command, not handled: {line}"
    );
    Ok(line.split_whitespace().map(str::to_owned).collect())
}

/// Links the PIC build's objects into `so`, `replace` = (object, substitute) swapped in.
pub(crate) fn link(b: &Build, so: &Path, replace: Option<(&str, &Path)>) -> Result<PathBuf> {
    link_with(b, so, replace, &[])
}

/// [`link`] with `extra` words after the objects (the engine `.so`'s archive, version script and libraries).
fn link_with(
    b: &Build,
    so: &Path,
    replace: Option<(&str, &Path)>,
    extra: &[String],
) -> Result<PathBuf> {
    run_link(&mut link_command(b, so, replace, extra)?, so)?;
    Ok(so.to_owned())
}

/// The command [`link_with`] runs, in the build dir.
fn link_command(
    b: &Build,
    so: &Path,
    replace: Option<(&str, &Path)>,
    extra: &[String],
) -> Result<Command> {
    let words = link_words(b)?;
    let mut cmd = Command::new(&words[0]);
    let mut it = words[1..].iter();
    let mut replaced = false;
    while let Some(w) = it.next() {
        match w.as_str() {
            "-o" => {
                it.next();
                cmd.arg("-shared").arg("-o").arg(so);
            }
            // QEMU's plugin export list: a shared library exports its defaults
            "-Xlinker" => {
                let next = it.next().context("-Xlinker without argument")?;
                ensure!(
                    next.starts_with("--dynamic-list="),
                    "unexpected -Xlinker {next}"
                );
            }
            "-pie" => bail!("PIE link line: the PIC build is configured with --disable-pie"),
            o if replace.is_some_and(|(obj, _)| o == obj) => {
                cmd.arg(replace.map(|(_, p)| p).context("replace")?);
                replaced = true;
            }
            o => {
                cmd.arg(o);
            }
        }
    }
    ensure!(
        replace.is_none() || replaced,
        "{:?}: not in the link line",
        replace.map(|r| r.0)
    );
    cmd.args(extra)
        .arg("-Wl,--defsym=atl_qemu_user_main=main")
        .current_dir(b.build_dir());
    Ok(cmd)
}

/// Runs `cmd`, the link of `so`; its output goes to `<so>.link.log`.
fn run_link(cmd: &mut Command, so: &Path) -> Result<()> {
    let log = so.with_extension("link.log");
    let out = cmd.output().context("linking the spike library")?;
    std::fs::write(&log, [out.stdout, out.stderr].concat())?;
    ensure!(out.status.success(), "link failed, log {}", log.display());
    Ok(())
}

/// [`run_link`] unless `so` is what this same link left. Returns whether it linked.
/// The stamp `<so>.inputs` holds the link's identity ([`link_identity`]), the sha256 of every file the linker read and of `so`. Contents, not mtimes: a base refresh or a copied build dir gives old files new times and other files old ones.
/// Protocol of qemu.rs `configure`: removed before the work, written after it, so an interrupted link has no stamp; `so`'s own hash refuses a file another link wrote over it.
/// `cmd` runs in `cwd`; `--dependency-file` (GNU ld and lld) names what was read, C runtime and system libraries included.
fn link_if_changed(cmd: &mut Command, cwd: &Path, so: &Path) -> Result<bool> {
    let dep = so.with_extension("link.d");
    cmd.arg(format!("-Wl,--dependency-file={}", dep.display()))
        .current_dir(cwd);
    let identity = link_identity(cmd, cwd)?;
    let stamp = so.with_extension("inputs");
    if let Ok(old) = std::fs::read_to_string(&stamp)
        // a listed file that is gone is a changed input
        && link_stamp(&identity, &stamped_inputs(&old), cwd, so).is_ok_and(|now| now == old)
    {
        return Ok(false);
    }
    for f in [&stamp, &dep] {
        match std::fs::remove_file(f) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", f.display()));
            }
            _ => {}
        }
    }
    run_link(cmd, so)?;
    let read = std::fs::read_to_string(&dep)
        .with_context(|| format!("the linker wrote no {}", dep.display()))?;
    let inputs = with_thin_members(dependencies(&read), cwd)?;
    std::fs::write(&stamp, link_stamp(&identity, &inputs, cwd, so)?)
        .with_context(|| format!("writing {}", stamp.display()))?;
    Ok(true)
}

/// A link's command line, and the versions its compiler driver and the linker that driver picks print.
fn link_identity(cmd: &Command, cwd: &Path) -> Result<String> {
    let version = |args: &[&OsStr]| -> Result<String> {
        let out = Command::new(cmd.get_program())
            .args(args)
            .current_dir(cwd)
            .output()
            .context("asking the link's tools for their versions")?;
        ensure!(
            out.status.success(),
            "the link's --version failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let args: Vec<&OsStr> = cmd.get_args().collect();
    // the linker answers --version and exits before it opens a file
    let linker = [args.as_slice(), &[OsStr::new("-Wl,--version")]].concat();
    Ok(format!(
        "{:?} {args:?}\n{}{}",
        cmd.get_program(),
        version(&[OsStr::new("--version")])?,
        version(&linker)?
    ))
}

/// Starts a stamp's input line, `input <sha256> <path>`; its last line is `output <sha256>`, so a cut-off stamp never equals a whole one.
const STAMP_INPUT: &str = "input ";

/// The stamp of a link: `identity`, then `inputs` (relative ones from `cwd`) and `so` as they are now.
fn link_stamp(identity: &str, inputs: &BTreeSet<String>, cwd: &Path, so: &Path) -> Result<String> {
    let sha = |path: &Path| -> Result<String> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(sha256_hex(&data))
    };
    let mut text = identity.to_owned();
    for i in inputs {
        text.push_str(&format!("{STAMP_INPUT}{} {i}\n", sha(&cwd.join(i))?));
    }
    text.push_str(&format!("output {}\n", sha(so)?));
    Ok(text)
}

/// The input paths a stamp lists.
fn stamped_inputs(stamp: &str) -> BTreeSet<String> {
    stamp
        .lines()
        .filter_map(|l| l.strip_prefix(STAMP_INPUT)?.split_once(' '))
        .map(|(_, path)| path.to_owned())
        .collect()
}

/// The prerequisites of a linker's `--dependency-file`: its first rule, one per continued line (the rest are empty rules, one per file).
fn dependencies(text: &str) -> BTreeSet<String> {
    text.lines()
        .skip(1)
        .take_while(|l| !l.is_empty())
        .map(|l| l.trim_end_matches('\\').trim().to_owned())
        .collect()
}

/// `files` and the members of the thin archives among them: a thin archive holds only its members' names and symbols (QEMU's are thin), and the linkers report the archive alone.
fn with_thin_members(mut files: BTreeSet<String>, cwd: &Path) -> Result<BTreeSet<String>> {
    let mut members = Vec::new();
    for f in &files {
        let path = cwd.join(f);
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        if !data.starts_with(&object::archive::THIN_MAGIC) {
            continue;
        }
        let archive = ArchiveFile::parse(&*data).with_context(|| format!("parsing {f}"))?;
        for m in archive.members() {
            let m = m.with_context(|| format!("a member of {f}"))?;
            let name = std::str::from_utf8(m.name()).with_context(|| format!("members of {f}"))?;
            // named relative to the archive
            let at = Path::new(f).with_file_name(name);
            members.push(at.to_str().context("member path")?.to_owned());
        }
    }
    files.extend(members);
    Ok(files)
}

/// The library with `swap.file` compiled from the pin in place of the build's copy ([`swap_object`]).
fn unpatched(root: &Path, b: &Build, dir: &Path, name: &str, swap: Swap) -> Result<PathBuf> {
    let (output, obj) = swap_object(root, b, dir, name, swap)?;
    link(
        b,
        &dir.join(format!("libqemu-spike-{name}.so")),
        Some((&output, &obj)),
    )
}

/// `swap.file` compiled from the pin by the build's own command for that file: (the build's object it replaces, the new object). The pin's `swap.beside` files go into the same directory.
fn swap_object(
    root: &Path,
    b: &Build,
    dir: &Path,
    name: &str,
    swap: Swap,
) -> Result<(String, PathBuf)> {
    let pin = sources::load(root)?
        .git
        .get(qemu::UPSTREAM)
        .context("no [qemu] pin")?
        .commit
        .clone();
    let flat = dir.join(name);
    std::fs::create_dir_all(&flat).with_context(|| format!("creating {}", flat.display()))?;
    for rel in std::iter::once(swap.file).chain(swap.beside.iter().copied()) {
        let text = if swap.whole_range && rel == QEMU_H {
            whole_range_header(&b.src)?
        } else {
            git_raw(&b.src, &["show", &format!("{pin}:{rel}")])?
        };
        std::fs::write(flat.join(basename(rel)?), text)?;
    }
    let src = flat.join(basename(swap.file)?);
    compile_as(b, dir, name, swap.file, &src)
}

/// `src` compiled by the build's own command for its file `rel`, into `<dir>/<name>/swapped.o`: (the build's object it replaces, the new object). Log `<dir>/<name>.log`.
fn compile_as(
    b: &Build,
    dir: &Path,
    name: &str,
    rel: &str,
    src: &Path,
) -> Result<(String, PathBuf)> {
    let flat = dir.join(name);
    std::fs::create_dir_all(&flat).with_context(|| format!("creating {}", flat.display()))?;
    let db_path = b.build_dir().join("compile_commands.json");
    let db: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&db_path)?)?;
    let entry = db
        .as_array()
        .context("compile_commands.json: not an array")?
        .iter()
        .find(|e| e["file"].as_str().is_some_and(|f| f.ends_with(rel)))
        .with_context(|| format!("no {rel} entry"))?;
    let (Some(command), Some(file), Some(output)) = (
        entry["command"].as_str(),
        entry["file"].as_str(),
        entry["output"].as_str(),
    ) else {
        bail!("{rel} entry lacks command/file/output");
    };
    let obj = flat.join("swapped.o");
    // the copy sits in another directory: `-iquote` the original's, so its `#include "x.h"` still finds siblings first (linux-user/trace.h before the top-level one)
    let home = Path::new(file)
        .parent()
        .with_context(|| format!("{file}: no directory"))?;
    let cmd = format!(
        "{} -iquote {}",
        command
            .replace(output, &obj.display().to_string())
            .replace(file, &src.display().to_string()),
        home.display()
    );
    let log = dir.join(format!("{name}.log"));
    let out = Command::new("sh")
        .args(["-c", &cmd])
        .current_dir(b.build_dir())
        .output()
        .with_context(|| format!("compiling the {name} swap"))?;
    std::fs::write(&log, [out.stdout, out.stderr].concat())?;
    ensure!(
        out.status.success(),
        "{name} swap failed to compile, log {}",
        log.display()
    );
    Ok((output.to_owned(), obj))
}

fn basename(path: &str) -> Result<&str> {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{path}: no file name"))
}

/// The fixture pool's text for `skew`: slot k carries binding `k + skew`. Skew 0 is `aarch64::pool_asm` as emitted; any other skew is a text edit of it: one entry longer, its first `skew` entries (two `.inst` lines each) dropped.
fn pool_text(skew: u32) -> Result<String> {
    let text = aarch64::pool_asm(POOL_SLOTS + skew);
    if skew == 0 {
        return Ok(text);
    }
    let mut lines: Vec<&str> = text.lines().collect();
    let label = lines
        .iter()
        .position(|l| *l == "atl_bind_pool:")
        .context("pool text has no label")?;
    let first = label + 1;
    lines.drain(first..first + 2 * usize::try_from(skew)?);
    Ok(lines.join("\n") + "\n")
}

/// The guest fixture `name` (static bionic): fixture.c plus the thunk pool, whose slot k carries binding `k + skew`. The pool is emitted text, assembled by the same NDK clang; no assembly is written by hand.
fn fixture(root: &Path, b: &Build, dir: &Path, name: &str, skew: u32) -> Result<PathBuf> {
    let ndk = crate::ndk::default_ndk(root)?;
    let target = NdkTarget::new(root, &ndk, &b.arch, GUEST_API)?;
    let pool_src = dir.join(format!("{name}-pool.s"));
    std::fs::write(&pool_src, pool_text(skew)?)
        .with_context(|| format!("writing {}", pool_src.display()))?;
    let pool_obj = dir.join(format!("{name}-pool.o"));
    let status = target
        .cmd("clang")
        .args(["-c", "-o"])
        .arg(&pool_obj)
        .arg(&pool_src)
        .status()
        .context("running the NDK clang on the pool")?;
    ensure!(
        status.success(),
        "NDK clang failed on {}",
        pool_src.display()
    );
    target.static_exe(&[&root.join(FIXTURE_SRC), &pool_obj], &dir.join(name))
}

/// The built fixture's pool, read back from its own symbol table: `atl_bind_pool` is page aligned and `POOL_BYTES` long, and slot k holds `aarch64::place_words(k)` (`svc #(BIND | k); ret`).
/// This checks what the assembler and linker made of the emitted text. The encodings themselves are literal in atl-bridgegen's unit tests.
fn check_pool(bin: &Path) -> Result<()> {
    let data = std::fs::read(bin).with_context(|| format!("reading {}", bin.display()))?;
    let file = object::File::parse(&*data).with_context(|| format!("parsing {}", bin.display()))?;
    let sym = file
        .symbols()
        .find(|s| s.name() == Ok(POOL_SYMBOL))
        .with_context(|| format!("{}: no {POOL_SYMBOL} in .symtab", bin.display()))?;
    ensure!(
        sym.address() % POOL_ALIGN == 0,
        "{POOL_SYMBOL} at {:#x}: not page aligned",
        sym.address()
    );
    ensure!(
        sym.size() == POOL_BYTES,
        "{POOL_SYMBOL}: {} bytes, expected {POOL_BYTES}",
        sym.size()
    );
    let bytes = file
        .sections()
        .find_map(|s| s.data_range(sym.address(), sym.size()).ok().flatten())
        .with_context(|| format!("{POOL_SYMBOL} is in no section"))?;
    let (thunks, _) = bytes.as_chunks::<{ THUNK_BYTES as usize }>();
    for (slot, thunk) in thunks.iter().enumerate() {
        let word = |at: usize| {
            u32::from_le_bytes([thunk[at], thunk[at + 1], thunk[at + 2], thunk[at + 3]])
        };
        let got = [word(0), word(4)];
        let want = aarch64::place_words(u32::try_from(slot)?);
        ensure!(got == want, "slot {slot}: {got:08x?}, expected {want:08x?}");
    }
    Ok(())
}

/// AOSP's libsigchain object (art/sigchainlib/sigchain.cc) built as-is for the host: the chain ART installs its fault handlers on. Build config only: the file uses CHAR_BIT and numeric_limits without including their headers, which bionic and libc++ supply transitively and glibc with libstdc++ does not.
fn sigchain(root: &Path, dir: &Path) -> Result<PathBuf> {
    let src = Layout::of(root)?
        .src()
        .join("aosp")
        .join("art")
        .join("sigchainlib");
    let cc = deps::binary(root, "clang")?;
    let obj = dir.join("sigchain.o");
    let status = Command::new(&cc)
        .args([
            "-x",
            "c++",
            "-std=gnu++17",
            "-O1",
            "-fPIC",
            "-Wall",
            "-Wno-unused-function",
            "-include",
            "limits.h",
            "-include",
            "limits",
            "-I",
        ])
        .arg(&src)
        .arg("-c")
        .arg(src.join("sigchain.cc"))
        .arg("-o")
        .arg(&obj)
        .status()
        .context("running clang on sigchain.cc")?;
    ensure!(
        status.success(),
        "clang failed on {}",
        src.join("sigchain.cc").display()
    );
    Ok(obj)
}

/// The engine `.so` (QEMU bridge plan Q5-1a): atl-qemu-engine's `engine-so` build (the C ABI, as a staticlib) linked with the PIC build's objects into `libatl_engine_<arch>.so`, the version script keeping `atl_engine` and the TLS exports.
/// Gates: the defined dynamic symbols are exactly those names; `sigaction` and `sigprocmask` are undefined references ([`sigaction_gate`]); the C ABI boots the Q4-4 boot executable, its AT_ENTRY equals llvm-readelf's e_entry, and BOOT maps and attaches (D9); the guest's hwcaps are the profile of the tier this build calls for ([`cpu_tier`]) with [`QEMU_ENV_PROBE`] set (spike gate (z)). Breaks: a TLS export dropped (exports gate red); the table at major + 1 (the host refuses it: boot gate red); the boot env published after BOOT, or create returning before BOOT (boot gate red); no `-cpu` (`cpu-max`: (z) red); the tier predicate inverted (`cpu-tier`: (z) red for this build's tier, green for the other, so every host pins both tiers); the pin's `main.c` linked in ([`ENV_OPTIONS`]: QEMU reads `QEMU_CPU=help` and exits before BOOT, boot gate red); the boot executable without its BOOT svc (`qemu::SKIP_BOOT`: boot gate red, its error printed); the engine built in the dev profile (`profile-dev`: [`profile_gate`] red, its error printed). Every engine build runs [`profile_gate`], so no gate ships or tests a dev engine.
fn engine_so(
    root: &Path,
    b: &Build,
    dir: &Path,
    no_breaks: bool,
    fails: &mut Vec<Failure>,
) -> Result<()> {
    let out = dir.join("engine");
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let boot = qemu::boot_exe(root, b, &out)?;
    let entry = llvm_entry(&boot)?;
    let expected: BTreeSet<String> = std::iter::once(engine_abi::TABLE)
        .chain(engine_abi::TLS_EXPORTS.iter().copied())
        .map(str::to_owned)
        .collect();
    let staticlib = engine_staticlib(root, b, &out, "plain", None)?;
    let so = engine_link(
        b,
        &staticlib,
        &out,
        &engine_name(&b.arch),
        engine_abi::TLS_EXPORTS,
    )?;
    if let Err(e) = exports_gate(&so, &expected) {
        fails.push(Failure::step("engine-so exports", format!("{e:#}")));
    }
    if let Err(e) = sigaction_gate(&so) {
        fails.push(Failure::step("engine-so sigaction", format!("{e:#}")));
    }
    if let Err(e) = boot_gate(root, b, &out, "plain", &so, &boot, entry) {
        fails.push(Failure::step("engine-so boot", format!("{e:#}")));
    }
    let tier = cpu_tier(b)?;
    let native = |mode: Option<&str>| {
        let mut cmd = boot_probe_cmd(root, b, &out, &so, &boot, entry, Some(tier));
        cmd.envs(mode.map(|m| (HOST_MODE_ENV, m)));
        cmd
    };
    if let Err(e) = host_flags_gate(&out, cfg!(target_arch = "riscv64"), &native) {
        fails.push(Failure::step("engine-so host-flags", format!("{e:#}")));
    }
    if no_breaks {
        return Ok(());
    }
    let short = engine_link(
        b,
        &staticlib,
        &out,
        "drop-tls.so",
        &engine_abi::TLS_EXPORTS[1..],
    )?;
    if exports_gate(&short, &expected).is_ok() {
        fails.push(Failure::step(
            "engine-so break drop-tls",
            "exports gate green without thread_cpu".to_owned(),
        ));
    }
    let next = engine_staticlib(root, b, &out, "major-next", Some("abi-major-next"))?;
    let refused = engine_link(b, &next, &out, "major-next.so", engine_abi::TLS_EXPORTS)?;
    if boot_gate(root, b, &out, "major-next", &refused, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break abi-major-next",
            "the host accepted a table at major + 1".to_owned(),
        ));
    }
    let late = engine_staticlib(root, b, &out, "boot-late", Some("boot-late"))?;
    let late = engine_link(b, &late, &out, "boot-late.so", engine_abi::TLS_EXPORTS)?;
    if boot_gate(root, b, &out, "boot-late", &late, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break boot-late",
            "the boot gate is green with the boot env published after BOOT's callback".to_owned(),
        ));
    }
    let cpu_max = engine_staticlib(root, b, &out, "cpu-max", Some("cpu-max"))?;
    let cpu_max = engine_link(b, &cpu_max, &out, "cpu-max.so", engine_abi::TLS_EXPORTS)?;
    if boot_gate(root, b, &out, "cpu-max", &cpu_max, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break cpu-max",
            "the boot gate is green with QEMU's default CPU".to_owned(),
        ));
    }
    let other = cpu_tier(b)?.other();
    let inverted = engine_staticlib(root, b, &out, "cpu-tier", Some("cpu-tier"))?;
    let inverted = engine_link(b, &inverted, &out, "cpu-tier.so", engine_abi::TLS_EXPORTS)?;
    if boot_gate(root, b, &out, "cpu-tier", &inverted, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break cpu-tier",
            "the boot gate is green with the tier predicate inverted".to_owned(),
        ));
    }
    if let Err(e) = boot_gate_of(
        root,
        b,
        &out,
        "cpu-tier-other",
        &inverted,
        &boot,
        entry,
        &['q', 'z', 'r'],
        Some(other),
    ) {
        fails.push(Failure::step(
            &format!("engine-so tier {}", other.name()),
            format!("{e:#}"),
        ));
    }
    let (main_o, env_obj) = swap_object(root, b, &out, "env-options", ENV_OPTIONS)?;
    let env_so = engine_link_swapped(
        b,
        &staticlib,
        &out,
        "env-options.so",
        engine_abi::TLS_EXPORTS,
        Some((&main_o, &env_obj)),
    )?;
    if boot_gate(root, b, &out, "env-options", &env_so, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break env-options",
            "the boot gate is green with QEMU reading its QEMU_* variables".to_owned(),
        ));
    }
    let nojoin = engine_staticlib(root, b, &out, "no-boot-join", Some("no-boot-join"))?;
    let nojoin = engine_link(b, &nojoin, &out, "no-boot-join.so", engine_abi::TLS_EXPORTS)?;
    if boot_gate(root, b, &out, "no-boot-join", &nojoin, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break no-boot-join",
            "the boot gate is green with create returning before BOOT".to_owned(),
        ));
    }
    let nodrain = engine_staticlib(root, b, &out, "no-init-drain", Some("no-init-drain"))?;
    let nodrain = engine_link(
        b,
        &nodrain,
        &out,
        "no-init-drain.so",
        engine_abi::TLS_EXPORTS,
    )?;
    if boot_gate(root, b, &out, "no-init-drain", &nodrain, &boot, entry).is_ok() {
        fails.push(Failure::step(
            "engine-so break no-init-drain",
            "the boot gate is green with attach skipping the copy's queued work".to_owned(),
        ));
    }
    // the engine built in cargo's dev profile: the profile gate must refuse it by the profile, not by some other build failure
    match engine_staticlib_dev(root, b, &out) {
        Ok(_) => fails.push(Failure::step(
            "engine-so break profile-dev",
            "the profile gate is green with the engine built in the dev profile".to_owned(),
        )),
        Err(e) if format!("{e:#}").contains(PROFILE_REFUSED) => {
            println!("qemu-spike: break profile-dev red: {e:#}");
        }
        Err(e) => fails.push(Failure::step(
            "engine-so break profile-dev",
            format!("the dev build failed, not the profile gate: {e:#}"),
        )),
    }
    // the plain engine with a boot executable that never traps BOOT: the host never attaches
    let skip = qemu::boot_exe_break(root, b, &out.join("skip-boot"), Some(qemu::SKIP_BOOT))?;
    match boot_gate(root, b, &out, "skip-boot", &so, &skip, llvm_entry(&skip)?) {
        Ok(()) => fails.push(Failure::step(
            "engine-so break skip-boot",
            "the boot gate is green with the boot executable skipping BOOT".to_owned(),
        )),
        Err(e) => println!("qemu-spike: break skip-boot red: {e:#}"),
    }
    Ok(())
}

/// The engine `.so` of a cross PIC build (riscv64 plan v2 C0): linked as [`engine_so_file`] links it, then the static gates only -- exports, the sigaction route, the host's isa gate (`qemu::isa_gate_cross`) and the spike harness's cross build ([`cross_test_bin`]); the boot gate runs that harness on the host.
fn cross_engine_so(root: &Path, b: &Build, c: &qemu::Cross) -> Result<ExitCode> {
    let out = b.dir.join("spike/engine");
    let so = engine_so_file(root, b, &out)?;
    let expected: BTreeSet<String> = std::iter::once(engine_abi::TABLE)
        .chain(engine_abi::TLS_EXPORTS.iter().copied())
        .map(str::to_owned)
        .collect();
    let mut fails = Vec::new();
    if let Err(e) = exports_gate(&so, &expected) {
        fails.push(Failure::step("engine-so exports", format!("{e:#}")));
    }
    if let Err(e) = sigaction_gate(&so) {
        fails.push(Failure::step("engine-so sigaction", format!("{e:#}")));
    }
    if let Err(e) = qemu::isa_gate_cross(root, c, &so, "engine-so") {
        fails.push(Failure::step("engine-so isa", format!("{e:#}")));
    }
    println!("qemu-spike: engine .so for {}: {}", c.host, so.display());
    match cross_test_bin(root, b, c, "spike") {
        Ok(bin) => {
            println!(
                "qemu-spike: spike harness for {}: {}",
                c.host,
                bin.display()
            );
            if let Err(e) = cross_host_flags_gate(root, b, c, &bin, &so, &out) {
                fails.push(Failure::step("engine-so host-flags", format!("{e:#}")));
            }
        }
        Err(e) => fails.push(Failure::step("spike harness build", format!("{e:#}"))),
    }
    fails.extend(refused_gates(root, b, c, &so, &out));
    let verdict = Verdict {
        cmd: "qemu-spike",
        total: Some((5 + 1 + REFUSED_BREAKS.len(), "gates")),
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

/// qemu-user's `-E` argument for `k` = the path `v`.
fn env_arg(k: &str, v: &Path) -> String {
    format!("{k}={}", v.display())
}

/// qemu-user on the host row's baseline CPU with the cross sysroot, killed after the given seconds: the command up to the guest's own `-E` variables and binary.
fn user_qemu(root: &Path, c: &qemu::Cross) -> Result<impl Fn(u32) -> Command + Sync + use<>> {
    let [lib, multiarch] = cross::sysroot_lib_dirs(&c.sysroot, &c.clang);
    let qemu = deps::binary(root, "qemu-user")?;
    let cpu = xtask::user_qemu::baseline_cpu(&arches::isa_closure(&c.isa)?);
    let sysroot = lib.parent().context("sysroot lib dir")?.to_path_buf();
    Ok(move |timeout_secs: u32| {
        let mut cmd = Command::new("timeout");
        cmd.args(["-s", "KILL", &timeout_secs.to_string()])
            .arg(&qemu)
            .args(["-cpu", &cpu])
            .arg("-L")
            .arg(&sysroot)
            .args(["-E", &env_arg("LD_LIBRARY_PATH", &multiarch)]);
        cmd
    })
}

/// [`host_flags_gate`] on the cross build: the spike harness under qemu-user, where a riscv64 engine has the modes.
fn cross_host_flags_gate(
    root: &Path,
    b: &Build,
    c: &qemu::Cross,
    bin: &Path,
    so: &Path,
    out: &Path,
) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let boot = qemu::boot_exe(root, b, out)?;
    let entry = llvm_entry(&boot)?;
    let tier = cpu_tier(b)?;
    let user = user_qemu(root, c)?;
    let run = |mode: Option<&str>| {
        let mut cmd = user(REFUSED_TIMEOUT_SECS);
        cmd.args(["-E", &env_arg("ATL_ENGINE_SO", so)])
            .args(["-E", &env_arg("ATL_ENGINE_BOOT", &boot)])
            .args(["-E", &format!("ATL_ENGINE_ENTRY={entry:#x}")])
            .args(["-E", &format!("{CPU_TIER_ENV}={}", tier.name())]);
        for (k, v) in QEMU_ENV_PROBE {
            cmd.args(["-E", &format!("{k}={v}")]);
        }
        if let Some(m) = mode {
            cmd.args(["-E", &format!("{HOST_MODE_ENV}={m}")]);
        }
        cmd.arg(bin).arg("--engine-so");
        cmd
    };
    let riscv = cross::cargo_target(root, &c.host)?
        .triple
        .starts_with("riscv64");
    host_flags_gate(out, riscv, &run)
}

/// tests/refused.rs under qemu-user on the host row's baseline CPU: a range that refuses misaligned accesses (testdata/qemu-spike/refused.c is the guest side), every gate on `so`, then each of [`REFUSED_BREAKS`]. The runs are independent processes and run side by side.
fn refused_gates(root: &Path, b: &Build, c: &qemu::Cross, so: &Path, out: &Path) -> Vec<Failure> {
    let run = || -> Result<Vec<Failure>> {
        let dir = b.dir.join("spike");
        let bin = cross_test_bin(root, b, c, "refused")?;
        let guest = dir.join("refused-guest");
        let ndk = crate::ndk::default_ndk(root)?;
        let status = NdkTarget::new(root, &ndk, &b.arch, GUEST_API)?
            .cmd("clang")
            .args(["-static", "-nostdlib", "-O1", "-Wall", "-Werror", "-o"])
            .arg(&guest)
            .arg(root.join(FIXTURE_DIR).join("refused.c"))
            .status()
            .context("running the NDK clang")?;
        ensure!(status.success(), "NDK clang failed on refused.c");
        let mut engines: BTreeMap<&str, PathBuf> = BTreeMap::new();
        for brk in REFUSED_BREAKS.iter().filter_map(|(brk, ..)| *brk) {
            if !engines.contains_key(brk) {
                engines.insert(brk, engine_so_break(root, b, out, brk)?);
            }
        }
        let user = user_qemu(root, c)?;
        let command = |so: &Path| {
            let mut cmd = user(REFUSED_TIMEOUT_SECS);
            cmd.args(["-E", &env_arg("ATL_ENGINE_SO", so)])
                .args(["-E", &env_arg("ATL_REFUSED_FIXTURE", &guest)]);
            cmd
        };
        // the run's log text, and whether it exited 0
        let finish = |mut cmd: Command, name: &str| -> Result<(String, bool, PathBuf)> {
            let o = cmd.arg(&bin).output().context("running the refused gate")?;
            let log = dir.join(format!("refused-{name}.log"));
            std::fs::write(&log, [o.stdout.as_slice(), o.stderr.as_slice()].concat())?;
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            Ok((text, o.status.success(), log))
        };
        let ok = |text: &str, g: char| text.lines().any(|l| l == format!("refused: ({g}) ok"));
        let plain = || -> Result<()> {
            let (text, pass, log) = finish(command(so), "plain")?;
            ensure!(
                pass && REFUSED_GATES.chars().all(|g| ok(&text, g)),
                "not every gate ok, log {}",
                log.display()
            );
            Ok(())
        };
        let red = |(brk, gate, says): (Option<&str>, char, &str)| -> Result<()> {
            let mut cmd = command(brk.map_or(so, |b| &engines[b]));
            cmd.args(["-E", &format!("ATL_REFUSED_ONLY={gate}")]);
            if brk.is_none() {
                cmd.args(["-E", "ATL_REFUSED_WORD=1"]);
            }
            let (text, pass, log) = finish(cmd, &format!("{}-{gate}", brk.unwrap_or("word")))?;
            ensure!(
                !pass && !ok(&text, gate) && text.contains(says),
                "break left gate ({gate}) ok, or red for another reason, log {}",
                log.display()
            );
            Ok(())
        };
        Ok(std::thread::scope(|s| {
            let (plain, red) = (&plain, &red);
            let mut runs = vec![("refused".to_owned(), s.spawn(plain))];
            for row in REFUSED_BREAKS {
                let name = format!("refused break {} gate {}", row.0.unwrap_or("word"), row.1);
                runs.push((name, s.spawn(move || red(row))));
            }
            runs.into_iter()
                .filter_map(|(name, run)| {
                    let e = run.join().expect("a gate thread panicked").err()?;
                    Some(Failure::step(&name, format!("{e:#}")))
                })
                .collect()
        }))
    };
    run().unwrap_or_else(|e| vec![Failure::step("refused", format!("{e:#}"))])
}

/// The engine harness tests/`test`.rs compiled and linked for the cross host, not run. Returns the test executable.
pub(crate) fn cross_test_bin(
    root: &Path,
    b: &Build,
    c: &qemu::Cross,
    test: &str,
) -> Result<PathBuf> {
    let target = cross::cargo_target(root, &c.host)?;
    let out = b.dir.join("spike");
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args([
        "test",
        "--locked",
        "--no-run",
        "--target",
        &target.triple,
        "-p",
        PACKAGE,
        "--features",
        "qemu",
        "--test",
        test,
        "--target-dir",
    ])
    .arg(out.join("cargo"))
    .env("ATL_QEMU_BUILD", b.build_dir())
    .env_remove("ATL_QEMU_ENGINE_BREAK")
    .env_remove("ATL_QEMU_SIGCHAIN_OBJ")
    .envs(target.env.iter().map(|(k, v)| (k, v)))
    .current_dir(root);
    let o = cmd
        .output()
        .context("running cargo test --no-run (cross)")?;
    let log = out.join(format!("cross-{test}.log"));
    std::fs::write(&log, [o.stdout.as_slice(), o.stderr.as_slice()].concat())?;
    ensure!(
        o.status.success(),
        "{test} build failed, log {}",
        log.display()
    );
    // cargo prints `Executable tests/<test>.rs (<path>)` on stderr
    String::from_utf8_lossy(&o.stderr)
        .lines()
        .find_map(|l| {
            let (_, rest) = l.split_once(&format!("Executable tests/{test}.rs ("))?;
            rest.strip_suffix(')').map(PathBuf::from)
        })
        .with_context(|| format!("no {test} executable named, log {}", log.display()))
}

/// The engine `.so` of build `b` in `out` (QEMU bridge plan Q5-1b): the plain staticlib linked with the PIC objects, exporting `atl_engine` and the TLS names. The file the core dlopens (`ATL_ENGINE_SO` in the gates).
/// Linked only when an input changed ([`link_if_changed`]): every run-apk of a translated app comes here, and the LTO link takes most of a minute.
pub(crate) fn engine_so_file(root: &Path, b: &Build, out: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let staticlib = engine_staticlib(root, b, out, "plain", None)?;
    let name = engine_name(&b.arch);
    let so = out.join(&name);
    let extra = engine_words(&staticlib, out, &name, engine_abi::TLS_EXPORTS)?;
    let started = Instant::now();
    let linked = link_if_changed(
        &mut link_command(b, &so, None, &extra)?,
        &b.build_dir(),
        &so,
    )?;
    println!(
        "qemu: {name} {} ({:.1} s)",
        if linked {
            "linked"
        } else {
            "unchanged: not linked"
        },
        started.elapsed().as_secs_f64()
    );
    Ok(so)
}

/// The engine `.so` with break `brk` (atl-qemu-engine build.rs `BREAKS`) as `out/<brk>.so`, linked as [`engine_so_file`] links the plain one. Same `out` as the plain build: the cargo target dir is shared, so only the engine crate rebuilds.
pub(crate) fn engine_so_break(root: &Path, b: &Build, out: &Path, brk: &str) -> Result<PathBuf> {
    let staticlib = engine_staticlib(root, b, out, brk, Some(brk))?;
    engine_link(
        b,
        &staticlib,
        out,
        &format!("{brk}.so"),
        engine_abi::TLS_EXPORTS,
    )
}

/// The engine's staticlib (`libatl_qemu_engine.a`) built with feature `engine-so`; `brk` selects a break's cfg. Copied to `out` under `tag`, so later builds do not overwrite it.
/// Built with the product profile every shipped crate uses ([`build_state::NATIVE_PROFILE`]): the dev build ran the guest->host trap path unoptimised, 1.2-2x slower fps and 12-19 % longer loads on k3 (measured A/B, engine crate at opt-level 3).
fn engine_staticlib(
    root: &Path,
    b: &Build,
    out: &Path,
    tag: &str,
    brk: Option<&str>,
) -> Result<PathBuf> {
    engine_staticlib_in(root, b, out, tag, brk, build_state::NATIVE_PROFILE)
}

/// The `profile-dev` break's staticlib: [`engine_staticlib`] under cargo's `dev` profile, which [`profile_gate`] must refuse. Nothing else builds the engine in another profile.
fn engine_staticlib_dev(root: &Path, b: &Build, out: &Path) -> Result<PathBuf> {
    engine_staticlib_in(root, b, out, "profile-dev", None, "dev")
}

/// The gate: cargo's last line of the engine build `log` names profile `want` (`Finished \`release\` profile [optimized] ...`). The profile of the build is recorded by cargo itself; a dev build (`Finished \`dev\` profile [unoptimized + debuginfo]`) or a changed line format is red.
fn profile_gate(log: &str, want: &str) -> Result<()> {
    let finished = log
        .lines()
        .rev()
        .find_map(|l| l.trim_start().strip_prefix("Finished "))
        .context("no `Finished` line in the engine build's log")?;
    let prefix = format!("`{want}` profile ");
    ensure!(
        finished.starts_with(&prefix),
        "cargo's last line is `Finished {finished}`: the engine was built {PROFILE_REFUSED} (`{want}`)"
    );
    Ok(())
}

/// What [`profile_gate`] says it refused: the dev break's red must carry it, so a build failure is not read as the gate.
const PROFILE_REFUSED: &str = "not with the profile every shipped crate uses";

/// [`engine_staticlib`] with cargo profile `profile`: cargo names the output dir `debug` for `dev` and `release` for `release`, and [`profile_gate`] judges the log against [`build_state::NATIVE_PROFILE`] either way.
fn engine_staticlib_in(
    root: &Path,
    b: &Build,
    out: &Path,
    tag: &str,
    brk: Option<&str>,
    profile: &str,
) -> Result<PathBuf> {
    let target = out.join("cargo-so");
    // a cross PIC build links Rust compiled for its host: `--target` puts the output under `<target>/<triple>/`
    let rust_target = b.cross.as_ref().map(|c| c.rust.as_str());
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args([
        "rustc",
        "--locked",
        "--profile",
        profile,
        "-p",
        PACKAGE,
        "--features",
        "qemu,engine-so",
        "--lib",
        "--crate-type",
        "staticlib",
        "--target-dir",
    ])
    .arg(&target)
    .env("ATL_QEMU_BUILD", b.build_dir())
    .current_dir(root);
    // the engine `.so` ships in the install tree: its Rust and the C of its build scripts must not name this machine
    xtask::path_maps::apply(&mut cmd, root)?;
    if let Some(t) = rust_target {
        cmd.args(["--target", t]);
    }
    match brk {
        Some(x) => cmd.env("ATL_QEMU_ENGINE_BREAK", x),
        None => cmd.env_remove("ATL_QEMU_ENGINE_BREAK"),
    };
    let o = cmd
        .output()
        .context("running cargo rustc (engine staticlib)")?;
    let log = out.join(format!("staticlib-{tag}.log"));
    std::fs::write(&log, [o.stdout.as_slice(), o.stderr.as_slice()].concat())?;
    ensure!(
        o.status.success(),
        "engine staticlib ({tag}) failed, log {}",
        log.display()
    );
    profile_gate(
        &String::from_utf8_lossy(&o.stderr),
        build_state::NATIVE_PROFILE,
    )
    .with_context(|| format!("engine staticlib ({tag}), log {}", log.display()))?;
    let kept = out.join(format!("libatl_qemu_engine-{tag}.a"));
    let built = match rust_target {
        Some(t) => target.join(t),
        None => target,
    };
    // cargo's output dir for the dev profile is `debug`, for any other the profile's name
    let dir = if profile == "dev" { "debug" } else { profile };
    std::fs::copy(built.join(dir).join("libatl_qemu_engine.a"), &kept)
        .with_context(|| format!("keeping {}", kept.display()))?;
    Ok(kept)
}

/// Links the PIC build's objects with `staticlib` into `out/name`, exporting `atl_engine` and `exports` only (the version script is written beside it). `-u` keeps the table and the P1 hook in the link: QEMU's object sees the hook as weak until the archive member is pulled.
fn engine_link(
    b: &Build,
    staticlib: &Path,
    out: &Path,
    name: &str,
    exports: &[&str],
) -> Result<PathBuf> {
    engine_link_swapped(b, staticlib, out, name, exports, None)
}

/// [`engine_link`] with `replace` = (the build's object, its stand-in), as [`link`].
fn engine_link_swapped(
    b: &Build,
    staticlib: &Path,
    out: &Path,
    name: &str,
    exports: &[&str],
    replace: Option<(&str, &Path)>,
) -> Result<PathBuf> {
    let extra = engine_words(staticlib, out, name, exports)?;
    link_with(b, &out.join(name), replace, &extra)
}

/// The words an engine link of `out/name` adds to QEMU's; writes the version script they name.
fn engine_words(staticlib: &Path, out: &Path, name: &str, exports: &[&str]) -> Result<Vec<String>> {
    let map = out.join(format!("{name}.map"));
    std::fs::write(&map, engine_abi::version_script(exports))
        .with_context(|| format!("writing {}", map.display()))?;
    let mut extra = vec![
        "-Wl,-u,atl_engine".to_owned(),
        "-Wl,-u,atl_svc_hook".to_owned(),
        "-Wl,-u,atl_svc_direct".to_owned(),
        format!("-Wl,--version-script={}", map.display()),
        staticlib.display().to_string(),
    ];
    // the Rust standard library's native dependencies (`rustc --print native-static-libs` on linux-gnu)
    extra.extend(["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl"].map(str::to_owned));
    Ok(extra)
}

/// The nm gate: the library's defined dynamic symbols are exactly `expected`.
fn exports_gate(so: &Path, expected: &BTreeSet<String>) -> Result<()> {
    let data = std::fs::read(so).with_context(|| format!("reading {}", so.display()))?;
    let file = object::File::parse(&*data).with_context(|| format!("parsing {}", so.display()))?;
    let mut got = BTreeSet::new();
    for sym in file.dynamic_symbols() {
        if !sym.is_undefined() {
            got.insert(sym.name().context("dynamic symbol name")?.to_owned());
        }
    }
    ensure!(
        &got == expected,
        "defined dynamic symbols {got:?}, expected {expected:?}"
    );
    Ok(())
}

/// The signal-table route (Q7-1, R-Q7-2): `sigaction` and `sigprocmask` are undefined dynamic references of the engine `.so`, one per name for QEMU's objects and the engine's Rust alike, so the process's global lookup binds both to the same object (libsigchain in an ART process, whose launcher lists it before libc: packages.rs). A definition inside the `.so`, or no reference, would split or bypass that route.
fn sigaction_gate(so: &Path) -> Result<()> {
    let data = std::fs::read(so).with_context(|| format!("reading {}", so.display()))?;
    let file = object::File::parse(&*data).with_context(|| format!("parsing {}", so.display()))?;
    for name in ["sigaction", "sigprocmask"] {
        let undefined = file
            .dynamic_symbols()
            .filter(|s| s.name() == Ok(name))
            .map(|s| s.is_undefined())
            .collect::<Vec<_>>();
        ensure!(
            undefined == [true],
            "{name}: dynamic symbol entries {undefined:?} (true = undefined), expected one undefined reference"
        );
    }
    Ok(())
}

/// e_entry as `llvm-readelf -h` prints it: the expected value, read without the engine.
pub(crate) fn llvm_entry(bin: &Path) -> Result<u64> {
    let out = Command::new("llvm-readelf")
        .arg("-h")
        .arg(bin)
        .output()
        .context("running llvm-readelf")?;
    ensure!(
        out.status.success(),
        "llvm-readelf -h {} failed",
        bin.display()
    );
    let text = String::from_utf8(out.stdout)?;
    let hex = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Entry point address:"))
        .map(str::trim)
        .context("llvm-readelf: no `Entry point address` line")?;
    u64::from_str_radix(hex.trim_start_matches("0x"), 16).with_context(|| format!("entry {hex}"))
}

/// The boot gate: the spike harness in its own process (`--engine-so`) loads `so` through the C ABI and boots `boot`; its AT_ENTRY must be `entry`.
fn boot_gate(
    root: &Path,
    b: &Build,
    out: &Path,
    tag: &str,
    so: &Path,
    boot: &Path,
    entry: u64,
) -> Result<()> {
    let tier = cpu_tier(b)?;
    boot_gate_of(
        root,
        b,
        out,
        tag,
        so,
        boot,
        entry,
        &['q', 'z', 'r'],
        Some(tier),
    )
}

/// The arm64 guest CPU tiers, as gate (z) names them (spike.rs `profile`).
#[derive(Clone, Copy)]
pub(crate) enum CpuTier {
    Lse2,
    Base,
}

impl CpuTier {
    pub(crate) fn name(self) -> &'static str {
        match self {
            CpuTier::Lse2 => "lse2",
            CpuTier::Base => "base",
        }
    }

    fn other(self) -> CpuTier {
        match self {
            CpuTier::Lse2 => CpuTier::Base,
            CpuTier::Base => CpuTier::Lse2,
        }
    }
}

/// The tier build `b`'s engine must run: base where QEMU's compiled helper still holds the exit of an aligned 16-byte load ([`ATOM16_EXIT`]), lse2 where the compiler removed it. Read from the object the engine links, so not the engine's predicate asked twice.
/// The PIC build's objects are LLVM bitcode (`--enable-lto`), so the build's own compiler first lowers this one to ELF: another LLVM major's tools may not read it (riscv64 compiles with a newer clang than the `llvm` row). `-O0`: lowering only, no pass that could drop a reference the bitcode holds.
/// Not the linked `.so`: there the reference is inlined away and the event's variable stays defined on every tier.
/// A host whose 16-byte atomics QEMU tests at run time (loongarch64) would keep the exit; none is a host row.
pub(crate) fn cpu_tier(b: &Build) -> Result<CpuTier> {
    let path = b.build_dir().join(USER_EXEC_O);
    let dir = b.dir.join("spike");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let elf = dir.join("cpu-tier.o");
    let mut cmd = match &b.cross {
        None => Command::new(&b.cc),
        Some(c) => {
            let mut cmd = Command::new(&c.cc);
            cmd.arg(format!("--target={}", c.clang))
                .arg(format!("-march={}", c.isa));
            cmd
        }
    };
    let out = cmd
        .args(["-O0", "-c", "-x", "ir"])
        .arg(&path)
        .arg("-o")
        .arg(&elf)
        .output()
        .with_context(|| format!("lowering {}", path.display()))?;
    ensure!(
        out.status.success(),
        "lowering {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let data = std::fs::read(&elf).with_context(|| format!("reading {}", elf.display()))?;
    let file = object::File::parse(&*data).with_context(|| format!("parsing {}", elf.display()))?;
    tier_of(file.symbols().filter_map(|s| s.name().ok()))
        .with_context(|| path.display().to_string())
}

/// [`cpu_tier`] of the helpers' symbol names.
fn tier_of<'a>(symbols: impl Iterator<Item = &'a str>) -> Result<CpuTier> {
    let names: BTreeSet<&str> = symbols.collect();
    ensure!(
        names.contains("helper_ld16_mmu"),
        "no helper_ld16_mmu: not the load/store helpers"
    );
    Ok(if names.contains(ATOM16_EXIT) {
        CpuTier::Base
    } else {
        CpuTier::Lse2
    })
}

/// The engine `.so` boot probe (tests/spike.rs `--engine-so`) of `so` on `boot`, green when it exits 0 and prints `spike: (g) ok` for every gate of `gates` (an arm build has no (z) and no tier: its CPU model is open).
#[allow(
    clippy::too_many_arguments,
    reason = "boot_gate's inputs plus the gate list"
)]
pub(super) fn boot_gate_of(
    root: &Path,
    b: &Build,
    out: &Path,
    tag: &str,
    so: &Path,
    boot: &Path,
    entry: u64,
    gates: &[char],
    tier: Option<CpuTier>,
) -> Result<()> {
    let o = boot_probe_cmd(root, b, out, so, boot, entry, tier)
        .output()
        .context("running cargo test --test spike --engine-so")?;
    let log = out.join(format!("boot-{tag}.log"));
    std::fs::write(&log, [o.stdout.as_slice(), o.stderr.as_slice()].concat())?;
    let text = String::from_utf8_lossy(&o.stdout);
    ensure!(
        o.status.success()
            && gates
                .iter()
                .all(|g| text.lines().any(|l| l == format!("spike: ({g}) ok"))),
        "engine boot gate ({tag}) not ok ({}), log {}",
        o.status,
        log.display()
    );
    Ok(())
}

/// `cargo test --test spike -- --engine-so` on `so` for the build host.
fn boot_probe_cmd(
    root: &Path,
    b: &Build,
    out: &Path,
    so: &Path,
    boot: &Path,
    entry: u64,
    tier: Option<CpuTier>,
) -> Command {
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args([
        "test",
        "--locked",
        "-p",
        PACKAGE,
        "--features",
        "qemu",
        "--test",
        "spike",
        "--target-dir",
    ])
    .arg(out.join("cargo"))
    .args(["--", "--engine-so"])
    .env("ATL_QEMU_BUILD", b.build_dir())
    .env("ATL_ENGINE_SO", so)
    .env("ATL_ENGINE_BOOT", boot)
    .env("ATL_ENGINE_ENTRY", format!("{entry:#x}"))
    .envs(QEMU_ENV_PROBE)
    .envs(tier.map(|t| (CPU_TIER_ENV, t.name())))
    .current_dir(root);
    cmd
}

/// The environment variable [`host_flags_gate`] picks the probe's host with.
const HOST_MODE_ENV: &str = "ATL_SPIKE_HOST";

/// What the engine prints when `-atl-relaxed-float` is in effect.
const RELAXED_FLOAT_LINE: &str = "atl-engine: relaxed float";

/// What the engine prints when `-atl-code-clear` is in effect.
const CODE_CLEAR_LINE: &str = "atl-engine: code clear armed";

/// The `atl_host.flags` rows of the boot probe (spike.rs `host_mode`): each switch's engine line shows iff the host asked for it and the engine has it: the first two on a `riscv` host only (this gate's guest is A64; elsewhere never, by design), the code clear on every host. `run` gives the probe with the mode's variable set.
fn host_flags_gate(dir: &Path, riscv: bool, run: &dyn Fn(Option<&str>) -> Command) -> Result<()> {
    let switches = [
        ("lock", CAS16_LOCK_LINE, riscv),
        ("relaxed", RELAXED_FLOAT_LINE, riscv),
        ("clear", CODE_CLEAR_LINE, true),
    ];
    for mode in [
        None,
        Some("lock"),
        Some("relaxed"),
        Some("clear"),
        Some("old"),
    ] {
        let name = mode.unwrap_or("plain");
        let o = run(mode).output().context("running the host-flags probe")?;
        let log = dir.join(format!("host-flags-{name}.log"));
        std::fs::write(&log, [o.stdout.as_slice(), o.stderr.as_slice()].concat())?;
        let booted = String::from_utf8_lossy(&o.stdout)
            .lines()
            .any(|l| l == "spike: (q) ok");
        let err = String::from_utf8_lossy(&o.stderr);
        ensure!(
            o.status.success() && booted,
            "host-flags {name}: {}, booted {booted}, log {}",
            o.status,
            log.display()
        );
        for (switch, engine_line, has) in switches {
            let said = err.lines().any(|l| l == engine_line);
            let want = has && mode == Some(switch);
            let line = |p: bool| if p { "printed" } else { "absent" };
            ensure!(
                said == want,
                "host-flags {name}: `{engine_line}` {} (expected {}), log {}",
                line(said),
                line(want),
                log.display()
            );
            println!(
                "qemu-spike: host-flags {name}: `{engine_line}` {}",
                line(said)
            );
        }
    }
    Ok(())
}

/// One harness run; Ok when it ends as `spec` says.
fn harness(
    root: &Path,
    b: &Build,
    dir: &Path,
    spec: &RunSpec,
    so: &Path,
    fixture: &Path,
    sigchain: &Path,
) -> Result<()> {
    // `timeout -s KILL` kills the run's whole process group and exits 137 (not 124): see `killed_at_limit`
    let mut cmd = Command::new("timeout");
    cmd.args(["-s", "KILL"])
        .arg(RUN_TIMEOUT_SECS.to_string())
        .arg(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args([
        "test",
        "--locked",
        "-p",
        PACKAGE,
        "--features",
        "qemu",
        "--test",
        "spike",
        "--target-dir",
    ])
    .arg(dir.join("cargo"))
    .args(["--", "--guest-base", spec.base])
    .env("ATL_QEMU_BUILD", b.build_dir())
    .env("ATL_QEMU_SPIKE_SO", so)
    .env("ATL_QEMU_SPIKE_FIXTURE", fixture)
    .env("ATL_QEMU_SIGCHAIN_OBJ", sigchain)
    .current_dir(root);
    if let Some(g) = spec.red {
        cmd.args(["--first", g.encode_utf8(&mut [0; 4])]);
    }
    match spec.engine_break {
        Some(x) => cmd.env("ATL_QEMU_ENGINE_BREAK", x),
        None => cmd.env_remove("ATL_QEMU_ENGINE_BREAK"),
    };
    let run =
        unit_use::run(&mut cmd, Units::Recorded, Echo::Nothing).context("running cargo test")?;
    let log = dir.join(format!("{}.log", spec.name));
    std::fs::write(
        &log,
        [run.stdout.as_bytes(), run.stderr.as_bytes()].concat(),
    )?;
    let hung = killed_at_limit(run.status.code());
    if hung {
        println!(
            "qemu-spike: {} hung, killed after {RUN_TIMEOUT_SECS} s (log {})",
            spec.name,
            log.display()
        );
    }
    let text = &run.stdout;
    let ok = |g: char| text.lines().any(|l| l == format!("spike: ({g}) ok"));
    match spec.red {
        None => {
            let red: Vec<char> = GATES.into_iter().filter(|g| !ok(*g)).collect();
            ensure!(
                red.is_empty() && run.status.success(),
                "gates {red:?} not ok ({}{}), log {}",
                run.status,
                if hung { ", hung" } else { "" },
                log.display()
            );
        }
        Some(g) => {
            if let Err(why) = break_red(text, g, run.status.success()) {
                bail!(
                    "{why}{}, log {}",
                    if hung { " (hung)" } else { "" },
                    log.display()
                );
            }
        }
    }
    Ok(())
}

/// A break run counts as red only when its target gate failed, printed no `ok`, and the run exited nonzero. Failed = its own `spike: (<g>) FAIL` line (spike.rs), or the process ended inside the gate: `spike: (<g>) run` is the last run marker and nothing judged `g` (QEMU's kill or the pre-QEMU handler's `_exit` leaves no line to print).
/// Missing ok + nonzero exit alone is not enough: a crash or hang before the gate ran (boot, an earlier gate) looks the same and says nothing about gate `g`.
fn break_red(stdout: &str, g: char, exit_ok: bool) -> Result<(), String> {
    let ok = format!("spike: ({g}) ok");
    let fail = format!("spike: ({g}) FAIL");
    if stdout.lines().any(|l| l == ok) {
        return Err(format!("break left gate ({g}) ok"));
    }
    let last_run = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("spike: (")?.strip_suffix(") run"))
        .next_back();
    let died_inside = last_run == Some(g.encode_utf8(&mut [0; 4]));
    if !died_inside && !stdout.lines().any(|l| l.starts_with(&fail)) {
        return Err(format!(
            "break printed no `{fail}` line and did not end inside gate ({g}): never judged"
        ));
    }
    if exit_ok {
        return Err("break run exited 0".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::{break_red, killed_at_limit, link_if_changed, profile_gate, tier_of};

    /// A real link of the engine link's shape: an object, a thin archive, a full archive and a version script, through a driver script. An unchanged second call does not link, an input rewritten with the same bytes neither; each input kind changed links, and so does an interrupted link's leftover.
    #[test]
    fn a_link_runs_only_when_an_input_changed() {
        let dir = std::env::temp_dir().join(format!("xtask-relink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("thin.p")).unwrap();
        let sh = |line: &str| {
            let out = Command::new("sh")
                .args(["-ec", line])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{line}: {out:?}");
        };
        let compile = |name: &str, value: u32| {
            sh(&format!(
                "echo 'int {name}(void) {{ return {value}; }}' | cc -fPIC -x c -c -o thin.p/{name}.o -"
            ));
        };
        // the driver logs each link it runs; `tail` is its last act
        let driver = |version: &str, tail: &str| {
            atl_exec_fixture::write_exe(
                &dir.join("driver"),
                &format!(
                    "#!/bin/sh\ncase \"$*\" in\n--version) echo {version}; exit 0;;\n*-Wl,--version) exec cc \"$@\";;\nesac\necho link >> links\n{tail}\n"
                ),
            );
        };
        const LINKS: &str = "exec cc \"$@\"";
        let so = dir.join("lib.so");
        let try_link = |flag: &str| {
            let mut cmd = Command::new(dir.join("driver"));
            cmd.args(["-shared", "-o"]).arg(&so).args([
                "obj.o",
                "-Wl,-u,member",
                "thin.a",
                "-Wl,-u,full",
                "full.a",
                "-Wl,--version-script=v.map",
                flag,
            ]);
            link_if_changed(&mut cmd, &dir, &so)
        };
        let link = |flag: &str| try_link(flag).unwrap();
        for name in ["obj", "member", "full"] {
            compile(name, 1);
        }
        sh("cp thin.p/obj.o obj.o; ar rcT thin.a thin.p/member.o; ar rc full.a thin.p/full.o");
        std::fs::write(dir.join("v.map"), "{ global: obj; local: *; };").unwrap();
        driver("one", LINKS);

        let o1 = "-Wl,-O1";
        assert!(link(o1), "never linked");
        assert!(!link(o1), "unchanged");
        // the same bytes with a new mtime, as a copied or refreshed build dir has
        sh("cp obj.o t; mv t obj.o; touch obj.o thin.a full.a v.map");
        assert!(!link(o1), "same contents");

        // other bytes with the old mtime
        compile("obj", 2);
        sh("touch -r obj.o thin.p/obj.o; mv thin.p/obj.o obj.o");
        assert!(link(o1), "object");
        compile("member", 2);
        assert!(
            link(o1),
            "a thin archive's member: the archive's bytes are the same"
        );
        compile("full", 2);
        sh("ar rc full.a thin.p/full.o");
        assert!(link(o1), "archive");
        std::fs::write(dir.join("v.map"), "{ global: member; local: *; };").unwrap();
        assert!(link(o1), "version script");
        let o2 = "-Wl,-O2";
        assert!(link(o2), "flag");
        driver("two", LINKS);
        assert!(link(o2), "driver version");
        std::fs::remove_file(&so).unwrap();
        assert!(link(o2), "output gone");
        std::fs::write(&so, "another link's").unwrap();
        assert!(link(o2), "output overwritten");
        assert!(!link(o2), "unchanged after all of them");

        // killed with a partial output on disk, then the good driver again
        compile("obj", 3);
        sh("mv thin.p/obj.o obj.o");
        driver("two", "echo partial > lib.so; kill -9 $$");
        assert!(try_link(o2).is_err());
        assert_eq!(std::fs::read(&so).unwrap(), b"partial\n");
        driver("two", LINKS);
        assert!(link(o2), "interrupted");
        // a stamp cut off in its writing
        let stamp = dir.join("lib.inputs");
        let text = std::fs::read_to_string(&stamp).unwrap();
        for lines in [1, text.lines().count() / 2, text.lines().count() - 1] {
            let cut: String = text.split_inclusive('\n').take(lines).collect();
            std::fs::write(&stamp, cut).unwrap();
            assert!(link(o2), "stamp cut to {lines} lines");
        }
        assert!(!link(o2));
        // 1 first + 8 changes + the killed one + its redo + 3 cut stamps
        let links = std::fs::read_to_string(dir.join("links")).unwrap();
        assert_eq!(links.lines().count(), 14);
        // the C runtime is an input too, though no word of the command names it
        assert!(text.lines().any(|l| {
            l.starts_with("input ") && Path::new(l).file_name().is_some_and(|n| n == "crti.o")
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Cargo's own `Finished` line names the profile; only the product profile passes, and a log without the line is red.
    #[test]
    fn profile_gate_reads_cargos_finished_line() {
        let release =
            "   Compiling x v0.0.0\n    Finished `release` profile [optimized] target(s) in 3.1s\n";
        let dev = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.4s\n";
        assert!(profile_gate(release, "release").is_ok());
        assert!(profile_gate(dev, "release").is_err());
        assert!(profile_gate("warning: x\n", "release").is_err());
    }

    /// The names the x86_64 (lse2) and riscv64 (base) helpers hold; another file's symbols are no answer.
    #[test]
    fn tier_follows_the_16_byte_load_exit() {
        let lse2 = ["_TRACE_STORE_ATOM16_FALLBACK_DSTATE", "helper_ld16_mmu"];
        let base = [
            "_TRACE_LOAD_ATOM16_OR_EXIT_FALLBACK_DSTATE",
            "helper_ld16_mmu",
        ];
        assert_eq!(tier_of(lse2.into_iter()).unwrap().name(), "lse2");
        assert_eq!(tier_of(base.into_iter()).unwrap().name(), "base");
        assert!(tier_of(base[..1].iter().copied()).is_err());
        assert!(tier_of(std::iter::empty()).is_err());
    }

    /// Red needs gate (e)'s own FAIL line: a boot crash printing nothing for (e) is not a red (e).
    #[test]
    fn break_is_red_only_with_its_gates_fail_line() {
        let judged = "spike: (a) ok\nspike: (e) FAIL order: special ran second\n";
        assert_eq!(break_red(judged, 'e', false), Ok(()));
        // crashed before (e) ran: no ok, nonzero exit, but no FAIL line either
        let crashed = "spike: (a) ok\nspike: FAIL boot: no answer\n";
        assert!(
            break_red(crashed, 'e', false)
                .unwrap_err()
                .contains("never judged")
        );
        // another gate's FAIL does not stand in for (e)
        assert!(break_red("spike: (h) FAIL x\n", 'e', false).is_err());
        // the (v) child's line is not the gate's own
        assert!(break_red("spike: (v) child FAIL thread 0: x\n", 'v', false).is_err());
        assert!(break_red("spike: (e) ok\nspike: (e) FAIL x\n", 'e', false).is_err());
        assert!(
            break_red(judged, 'e', true)
                .unwrap_err()
                .contains("exited 0")
        );
        // the process ended inside (e): its run marker is the last one
        let died = "spike: (a) run\nspike: (a) ok\nspike: (e) run\n";
        assert_eq!(break_red(died, 'e', false), Ok(()));
        // ended inside a later gate: (e) passed, or was never reached
        assert!(break_red("spike: (e) run\nspike: (h) run\n", 'e', false).is_err());
        assert!(break_red("spike: (a) run\n", 'e', false).is_err());
    }

    /// timeout(1): 124 at the limit, 137 for `-s KILL` (128 + SIGKILL 9); any other status is the command's own.
    #[test]
    fn timeout_kill_counts_as_hung() {
        assert!(killed_at_limit(Some(124)));
        assert!(killed_at_limit(Some(137)));
        assert!(!killed_at_limit(Some(0)));
        assert!(!killed_at_limit(Some(1)));
        assert!(!killed_at_limit(Some(134)));
        assert!(!killed_at_limit(None));
    }
}
