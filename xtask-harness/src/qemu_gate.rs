// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test qemu`: the pinned QEMU's `qemu-<target>` (qemu.rs) against ground truth (QEMU bridge plan Q1).
//!
//! Hello: `xtask-harness/testdata/qemu/hello.c`, static bionic for the arch, built by the NDK clang; runs under the executable and must print `hello_expected`, which its C source computes. The version check (qemu::execute) runs ahead of it.
//! atomics (aarch64): `xtask-harness/testdata/qemu/atomics.c`: 4- and 8-byte atomics of several threads lose no update; misaligned compare-and-swap with and without FEAT_LSE2.
//! tbinval (aarch64): `xtask-harness/testdata/qemu/tbinval.c` against the same executable; translated code must follow mprotect/munmap/remap/rewrites of its pages (chained jumps and the lookup patch rely on it).
//! madvise (aarch64): `xtask-harness/testdata/qemu/madvise.c` at `-B 0`: advice on a mapping QEMU did not make is accepted (patch `madvise identity`).
//! procmaps (aarch64): `xtask-harness/testdata/qemu/procmaps.c` at `-B 0`: /proc/self/maps lists guest pages with the permissions the guest asked for, on procfs (patch `proc/self/maps identity`); bionic's `PR_SET_VMA` reaches the kernel (patch `prctl PR_SET_VMA`).
//! procstat (aarch64): `xtask-harness/testdata/qemu/procstat.c` at `-B 0`: fstat, newfstatat, statx, fstatfs and readlinkat answer for the /proc files QEMU synthesises what the kernel answers the same program built for this machine, through dup, fork and a reused number (patch `proc/self/maps identity`).
//! untag (aarch64): `xtask-harness/testdata/qemu/untag.c` at `-B 0`: tagged pointers work, and a fault at an address with bit 55 set shows the guest the address and registers of the exact 3-insn untag (patch `user-mode data untag in 2 insns`).
//! vlen (aarch64): `xtask-harness/testdata/qemu/vlen.c` under CPU models that list vector lengths above the 128-bit register file (`max`, `a64fx`): both give SVE and SME length 16, and `sme128=off`, which would leave only longer streaming lengths, is refused (patch `V registers within 12-bit reach`).
//! fpcall: `xtask-harness/testdata/qemu/fpcall.c`: scalar float instructions keep the guest registers and NZCV that translated code holds in host registers across the helper call, and read none from env (patch `scalar float helpers neither read nor write TCG globals`).
//! fpsr: `xtask-harness/testdata/qemu/fpsr.c`: exact operations leave IXC as the guest wrote it, inexact ones set it, scalar and lanes (patch `use the host FPU with inexact clear`).
//! a64int (aarch64): computed values of the integer, load/store and cryptographic instructions against a model of the Arm ARM, and its coverage of `a64.decode` (qemu_a64int.rs).
//! tcg smoke: the `TCG` programs of the arch's `qemu_target`, each by its meson test `<target>-linux-user-<name>` (QEMU's `tests/tcg/<target>/meson.build`), with that test's pass criterion (exit status, plus the `.ref` diff where it has one); a skipped test is a failure.
//! Output: `<out>/qemu/<target>-linux-user/gate/`, one meson log per tcg program.
//! Break, by hand and reverted: an arches.toml `qemu_target` naming another target turns this gate red.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};

use crate::ndk::NdkTarget;
use crate::qemu::{self, Build, GUEST_API};
use crate::qemu_a64int;
use crate::qemu_rvc;
use crate::verdict::{Failure, Verdict};

/// The hello program: a repo fixture, a stand-in for an NDK-built app executable (CLAUDE.md, C/C++ test fixtures).
const HELLO_SRC: &str = "xtask-harness/testdata/qemu/hello.c";
/// The translation-cache fixture (aarch64): mprotect, munmap, remap and rewrite of code pages.
pub(crate) const TBINVAL_SRC: &str = "xtask-harness/testdata/qemu/tbinval.c";
pub(crate) const TBINVAL_OK: &str = "tbinval: ok\n";
/// The one clear of the code buffer (`-atl-code-clear`, aarch64).
const CODE_CLEAR_SRC: &str = "xtask-harness/testdata/qemu/code_clear.c";
const CODE_CLEAR_OK: &str = "code-clear: ok\n";
/// Small thresholds for the check: the clear after 1000 blocks, at a span of 500 ms with under 100 new.
const CODE_CLEAR_WHEN: &str = "1000,500,100";
pub(crate) const ATOMICS_SRC: &str = "xtask-harness/testdata/qemu/atomics.c";
pub(crate) const ATOMICS_OK: &str = "atomics: ok\n";
/// madvise on a host mapping under identity mapping.
const MADVISE_SRC: &str = "xtask-harness/testdata/qemu/madvise.c";
const MADVISE_OK: &str = "madvise: ok\n";
/// /proc/self/maps under identity mapping.
const PROCMAPS_SRC: &str = "xtask-harness/testdata/qemu/procmaps.c";
const PROCMAPS_OK: &str = "procmaps: ok\n";
/// The 2-insn data untag: the guest judges and prints `UNTAG_OK` itself.
const UNTAG_SRC: &str = "xtask-harness/testdata/qemu/untag.c";
const UNTAG_OK: &str = "untag: PASS\n";
/// Vector lengths of CPU models that list longer ones than the register file holds: `-cpu` model, expected line (16 bytes = 128 bits; a64fx has no SME).
const VLEN_SRC: &str = "xtask-harness/testdata/qemu/vlen.c";
const VLEN_MODELS: [(&str, &str); 2] = [
    ("max", "vlen: sve=16 sme=16\n"),
    ("a64fx", "vlen: sve=16 sme=0\n"),
];
/// Scalar float instructions against registers and flags held across the helper call; arm64 and arm.
const FPCALL_SRC: &str = "xtask-harness/testdata/qemu/fpcall.c";
const FPCALL_OK: &str = "fpcall: ok\n";
/// The guest's inexact flag, written 1 or 0, after exact and inexact operations; arm64 and arm.
const FPSR_SRC: &str = "xtask-harness/testdata/qemu/fpsr.c";
const FPSR_OK: &str = "fpsr: ok\n";
/// The stat family on descriptors of /proc files; the expected output is the native build's.
const PROCSTAT_SRC: &str = "xtask-harness/testdata/qemu/procstat.c";
/// Its stdout for `target`: the printf of hello.c (which prints the compiler's arch macro), with sum(1..=100) = 5050 (Gauss's formula, not the program's output).
fn hello_expected(target: &str) -> String {
    format!("hello from static {target}: sum=5050\n")
}

/// util-linux argv (program first, closing `--` last) giving the guest a PID namespace of its own, ended with the stage: LP32 bionic aborts at startup when its thread id is above 65535 ("32-bit pthread_mutex_t only supports pids <= 65535", measured with pids 133253 and 1042196), and a desktop's pid_max is far higher; an app process gets the same from its sandbox. Used for every target: one path, harmless for LP64.
/// No mounts, so no tree::Stage: the caller's uid mapped onto itself is enough for a pid namespace.
pub(crate) fn small_pids_argv() -> Vec<std::ffi::OsString> {
    [
        "unshare",
        "--user",
        "--map-current-user",
        "--pid",
        "--fork",
        "--kill-child",
        "--",
    ]
    .map(Into::into)
    .to_vec()
}

/// Per `qemu_target`: QEMU's tests/tcg programs run here (each by its meson test; each passes on the pin with the NDK guest compiler), and those that fail on the pin, reported as skipped rather than run (each goes back into the run list when its condition clears).
struct Tcg {
    target: &'static str,
    smoke: &'static [&'static str],
    known_red: &'static [&'static str],
}

/// aarch64 `fcvt`: FP16 flag lines differ from `fcvt.ref`, same with gcc and clang hosts; cleared when the guest toolchain explains it (bionic fenv suspected, not verified). `gcsstr`: guest SIGSEGV; cleared when it passes.
/// aarch64 `test-mmap`..`vma-pthread`: the multiarch mmap/mprotect/signal programs that guard the invalidation invariant of QEMU's user-mode lookup patch; `test-xpage-chain` is upstream's test of direct jumps chained across pages.
/// arm: the arm-specific programs of tests/tcg/arm/meson.build that build with the NDK clang; the 32-bit guest exercises patch 0006 (no reservation at -B 0, narrow mmap holes).
const TCG: &[Tcg] = &[
    Tcg {
        target: "aarch64",
        smoke: &[
            "pcalign-a64",
            "lse2-fault",
            "test-2248",
            "test-2150",
            "dcpop",
            "dcpodp",
            "bti-1",
            "bti-2",
            "bti-3",
            "sysregs",
            "test-aes",
            "sve-ioctls",
            "pauth-1",
            "mte-1",
            "test-mmap",
            "prot-none",
            "segfault",
            "sigbus",
            "sigreturn-sigmask",
            "munmap-pthread",
            "vma-pthread",
            "test-xpage-chain",
            "signals",
            "tb-link",
        ],
        known_red: &["fcvt", "gcsstr"],
    },
    Tcg {
        target: "arm",
        smoke: &[
            "hello-arm",
            "pcalign-a32",
            "issue4448",
            "test-arm-opt-ror",
            "commpage",
        ],
        known_red: &[],
    },
];

#[derive(clap::Args)]
pub struct Args {
    /// arches.toml guest row whose `qemu_target` is tested.
    #[arg(long, default_value = qemu::DEFAULT_ARCH)]
    pub arch: String,
    /// Out dir (default: as for `xtask qemu`).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let b = qemu::plan(root, &args.arch, args.out.as_deref(), false)?;
    let tcg_set = TCG.iter().find(|t| t.target == b.target).with_context(|| {
        format!(
            "no tcg smoke list for qemu_target `{}` (qemu_gate.rs TCG)",
            b.target
        )
    })?;
    let exe = qemu::execute(root, &b)?;
    let gate = b.dir.join("gate");
    std::fs::create_dir_all(&gate).with_context(|| format!("creating {}", gate.display()))?;
    let mut fails = Vec::new();
    // the version check (qemu::execute), the hello program, fpcall, fpsr, tbinval, madvise, procmaps, procstat, untag, vlen, a64int, rvc and code-clear where the target has them, and each smoke program
    let aarch64 = b.target == "aarch64";
    let checks = 4 + 10 * usize::from(aarch64) + tcg_set.smoke.len();
    if let Err(e) = hello(root, &b, &exe, &gate) {
        fails.push(Failure::step("hello", format!("{e:#}")));
    }
    if let Err(e) = guest_program(root, &b, &exe, &[], &gate, FPCALL_SRC, "fpcall", FPCALL_OK) {
        fails.push(Failure::step("fpcall", format!("{e:#}")));
    }
    if let Err(e) = guest_program(root, &b, &exe, &[], &gate, FPSR_SRC, "fpsr", FPSR_OK) {
        fails.push(Failure::step("fpsr", format!("{e:#}")));
    }
    if aarch64 {
        if let Err(e) = tbinval_run(root, &b, &exe, &gate) {
            fails.push(Failure::step("tbinval", format!("{e:#}")));
        }
        if let Err(e) = code_clear(root, &b, &exe, &gate) {
            fails.push(Failure::step("code-clear", format!("{e:#}")));
        }
        match qemu_rvc::run(root, &b, &gate) {
            Ok(line) => println!("rvc: {line}"),
            Err(e) => fails.push(Failure::step("rvc", format!("{e:#}"))),
        }
        // LSE2 and, on a CPU without it, the alignment fault
        for cpu in ["max", "neoverse-n1"] {
            let args = ["-cpu", cpu];
            if let Err(e) = guest_program(
                root,
                &b,
                &exe,
                &args,
                &gate,
                ATOMICS_SRC,
                "atomics",
                ATOMICS_OK,
            ) {
                fails.push(Failure::step("atomics", format!("-cpu {cpu}: {e:#}")));
            }
        }
        match qemu_a64int::run(root, &b, &|| Command::new(&exe), &gate) {
            Ok(line) => println!("a64int: {line}"),
            Err(e) => fails.push(Failure::step("a64int", format!("{e:#}"))),
        }
        // `unimp`: a prctl or syscall QEMU does not know is a line on stderr, which guest_program refuses
        let identity = ["-B", "0", "-d", "unimp"];
        for (src, name, want) in [
            (MADVISE_SRC, "madvise", MADVISE_OK),
            (PROCMAPS_SRC, "procmaps", PROCMAPS_OK),
            (UNTAG_SRC, "untag", UNTAG_OK),
        ] {
            if let Err(e) = guest_program(root, &b, &exe, &identity, &gate, src, name, want) {
                fails.push(Failure::step(name, format!("{e:#}")));
            }
        }
        if let Err(e) = procstat(root, &b, &exe, &identity, &gate) {
            fails.push(Failure::step("procstat", format!("{e:#}")));
        }
        if let Err(e) = vlen(root, &b, &exe, &gate) {
            fails.push(Failure::step("vlen", format!("{e:#}")));
        }
    }
    for name in tcg_set.smoke {
        if let Err(e) = tcg(&b, &gate, name) {
            fails.push(Failure::step(&format!("tcg:{name}"), format!("{e:#}")));
        }
    }
    let verdict = Verdict {
        cmd: "qemu-gate",
        total: Some((checks, "checks")),
        skipped: tcg_set.known_red.to_vec(),
        failures: fails,
    };
    println!("{}", verdict.line());
    Ok(if verdict.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Builds the hello program for the arch's bionic and checks what `exe` prints for it.
fn hello(root: &Path, b: &Build, exe: &Path, gate: &Path) -> Result<()> {
    let want = hello_expected(&b.target);
    guest_program(root, b, exe, &[], gate, HELLO_SRC, "hello", &want)
}

/// Guest page-permission and code-change checks (`TBINVAL_SRC`): cached translations must follow mprotect, munmap, remap and rewrites; the guest prints `TBINVAL_OK` itself.
fn tbinval_run(root: &Path, b: &Build, exe: &Path, gate: &Path) -> Result<()> {
    guest_program(root, b, exe, &[], gate, TBINVAL_SRC, "tbinval", TBINVAL_OK)?;
    // once more with a code buffer of 4 MiB: full flushes with the jump cache in use. An engine that keeps an entry over one can hang
    let mut small = small_pids();
    small
        .args(["timeout", "--signal=KILL", "120"])
        .arg(exe)
        .args(["-tb-size", "4"])
        .arg(gate.join("tbinval"))
        .arg("lookup-full");
    let got = stdout_of(&mut small)?;
    ensure!(
        got == TBINVAL_OK,
        "-tb-size 4: stdout {got:?}, expected {TBINVAL_OK:?}"
    );
    Ok(())
}

/// `CODE_CLEAR_SRC`, whose load is followed by quiet twice: the code buffer is cleared at the first quiet and never again, and every call still answers its number. With a buffer the load overflows, a full buffer has cleared already and the quiet brings no clear.
fn code_clear(root: &Path, b: &Build, exe: &Path, gate: &Path) -> Result<()> {
    let bin = build_guest(root, b, gate, CODE_CLEAR_SRC, "code-clear")?;
    for (tb_size, load, clears) in [(None, "3000", 1), (Some("4"), "20000", 0)] {
        let mut cmd = small_pids();
        cmd.args(["timeout", "--signal=KILL", "120"])
            .arg(exe)
            .args(["-atl-code-clear", CODE_CLEAR_WHEN]);
        if let Some(mib) = tb_size {
            cmd.args(["-tb-size", mib]);
        }
        let out = cmd
            .arg(&bin)
            .arg(load)
            .output()
            .with_context(|| format!("running {cmd:?}"))?;
        let err = String::from_utf8_lossy(&out.stderr);
        ensure!(
            out.status.success() && out.stdout == CODE_CLEAR_OK.as_bytes(),
            "{cmd:?}: {}, stdout {:?}, stderr {err:?}",
            out.status,
            String::from_utf8_lossy(&out.stdout)
        );
        // the clear line, its numbers aside, and where it falls among the guest's marks
        let got: Vec<&str> = err
            .lines()
            .map(|l| match l.split_once(" at ") {
                Some((head, _)) if head == "atl-engine: code cleared" => head,
                _ => l,
            })
            .collect();
        let mut want = vec![
            "atl-engine: code clear armed",
            "load",
            "quiet",
            "play",
            "end",
        ];
        if clears == 1 {
            want.insert(3, "atl-engine: code cleared");
        }
        ensure!(got == want, "{cmd:?}: stderr {got:?}, expected {want:?}");
    }
    Ok(())
}

/// [`VLEN_MODELS`] print their line, and a model left with only longer streaming lengths (`sme128=off`) is refused.
fn vlen(root: &Path, b: &Build, exe: &Path, gate: &Path) -> Result<()> {
    for (model, want) in VLEN_MODELS {
        guest_program(root, b, exe, &["-cpu", model], gate, VLEN_SRC, "vlen", want)
            .with_context(|| format!("-cpu {model}"))?;
    }
    let out = small_pids()
        .arg(exe)
        .args(["-cpu", "max,sme128=off"])
        .arg(gate.join("vlen"))
        .output()
        .context("running -cpu max,sme128=off")?;
    ensure!(
        !out.status.success() && out.stdout.is_empty(),
        "-cpu max,sme128=off ran: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    Ok(())
}

/// Builds `src` (a repo fixture) static for the arch's bionic as `gate/<name>` and checks that `exe` with `qemu_args` runs it to exit 0 printing exactly `want` and nothing on stderr.
#[allow(
    clippy::too_many_arguments,
    reason = "one fixture's whole description; each caller names its own"
)]
fn guest_program(
    root: &Path,
    b: &Build,
    exe: &Path,
    qemu_args: &[&str],
    gate: &Path,
    src: &str,
    name: &str,
    want: &str,
) -> Result<()> {
    let bin = build_guest(root, b, gate, src, name)?;
    let got = stdout_of(small_pids().arg(exe).args(qemu_args).arg(&bin))?;
    ensure!(got == want, "stdout {got:?}, expected {want:?}");
    Ok(())
}

/// Builds `src` (a repo fixture) static for the arch's bionic as `gate/<name>`.
pub(crate) fn build_guest(
    root: &Path,
    b: &Build,
    gate: &Path,
    src: &str,
    name: &str,
) -> Result<PathBuf> {
    let ndk = crate::ndk::default_ndk(root)?;
    let bin = gate.join(name);
    let src = root.join(src);
    let status = NdkTarget::new(root, &ndk, &b.arch, GUEST_API)?
        .cmd("clang")
        .args(["-static", "-O2", "-Wall", "-Werror", "-o"])
        .arg(&bin)
        .arg(&src)
        .status()
        .context("running the NDK clang")?;
    ensure!(status.success(), "NDK clang failed on {}", src.display());
    Ok(bin)
}

/// Runs `cmd` to exit 0 with nothing on stderr; its stdout.
fn stdout_of(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    let got = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(
        out.status.success(),
        "{cmd:?}: {}, stdout {got:?}, stderr {err:?}",
        out.status
    );
    ensure!(err.is_empty(), "stderr {err:?}, expected none");
    Ok(got)
}

/// `PROCSTAT_SRC` for the guest prints what its native build prints. Both run without `small_pids`: in a pid namespace that keeps this machine's /proc, getpid() is not the number /proc knows the process by, and QEMU then synthesises only the maps files.
fn procstat(root: &Path, b: &Build, exe: &Path, qemu_args: &[&str], gate: &Path) -> Result<()> {
    let native = gate.join("procstat-native");
    let status = Command::new("clang-19")
        .args(["-O2", "-Wall", "-Werror", "-o"])
        .arg(&native)
        .arg(root.join(PROCSTAT_SRC))
        .status()
        .context("running clang-19")?;
    ensure!(status.success(), "clang-19 failed on {PROCSTAT_SRC}");
    let guest = build_guest(root, b, gate, PROCSTAT_SRC, "procstat")?;
    let want = stdout_of(&mut Command::new(&native))?;
    let got = stdout_of(Command::new(exe).args(qemu_args).arg(&guest))?;
    same_answers(&want, &got)
}

/// Fails with every line of `got` that is not `want`'s, each under its heading (the last line without an indent).
fn same_answers(want: &str, got: &str) -> Result<()> {
    let mut heading = "";
    let mut diffs = Vec::new();
    for (w, g) in want.lines().zip(got.lines()) {
        if !w.starts_with(' ') {
            heading = w;
        }
        if w != g {
            diffs.push(format!(
                "{heading}: kernel `{}`, guest `{}`",
                w.trim(),
                g.trim()
            ));
        }
    }
    let (w, g) = (want.lines().count(), got.lines().count());
    ensure!(
        w == g && w > 0 && diffs.is_empty(),
        "{} of {w} lines differ, {g} printed: {}",
        diffs.len(),
        diffs.join("; ")
    );
    Ok(())
}

/// A command running [`small_pids_argv`]; append the program and its arguments.
fn small_pids() -> Command {
    let argv = small_pids_argv();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd
}

/// Runs one tcg program by its meson test (meson builds it first, with `b`'s ninja); the output goes to `gate/tcg-<name>.log`. meson exits 0 for a skipped test, so the count of passed ones decides.
fn tcg(b: &Build, gate: &Path, name: &str) -> Result<()> {
    let test = format!("{}-{name}", b.name());
    let out = small_pids()
        .current_dir(b.build_dir())
        .env("NINJA", &b.ninja)
        .arg("pyvenv/bin/meson")
        .args(["test", "--print-errorlogs", "--logbase"])
        .arg(format!("tcg-{name}"))
        .arg(&test)
        .output()
        .with_context(|| format!("running meson test in {}", b.build_dir().display()))?;
    let log = gate.join(format!("tcg-{name}.log"));
    let text = [out.stdout, out.stderr].concat();
    std::fs::write(&log, &text).with_context(|| format!("writing {}", log.display()))?;
    ensure!(
        out.status.success() && passed(&String::from_utf8_lossy(&text)) == Some(1),
        "meson test {test}: {}, not one passed test, log {}",
        out.status,
        log.display()
    );
    Ok(())
}

/// The `Ok:` count of meson's test summary.
fn passed(text: &str) -> Option<u32> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("Ok:"))?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::{passed, same_answers};

    #[test]
    fn a_differing_or_missing_answer_is_named() {
        let want = "maps\n  fstat: size=0\n";
        assert!(same_answers(want, want).is_ok());
        let e = same_answers(want, "maps\n  fstat: size=9\n").unwrap_err();
        assert_eq!(
            e.to_string(),
            "1 of 2 lines differ, 2 printed: maps: kernel `fstat: size=0`, guest `fstat: size=9`"
        );
        assert!(same_answers(want, "maps\n").is_err());
        assert!(same_answers("", "").is_err());
    }

    #[test]
    fn a_skipped_test_is_not_a_passed_one() {
        assert_eq!(
            passed("1/1 x OK 0.1s\n\nOk:                1\nFail:              0\n"),
            Some(1)
        );
        assert_eq!(
            passed("Ok:                0\nSkipped:           1\n"),
            Some(0)
        );
        assert_eq!(passed("Skipped:           1\n"), None);
    }
}
