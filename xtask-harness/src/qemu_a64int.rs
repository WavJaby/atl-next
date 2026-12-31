// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test qemu`, check `a64int` (aarch64): the integer, load/store and cryptographic instructions compute what the Arm ARM says.
//!
//! One fixture, `xtask-harness/testdata/qemu/a64int.c`, built twice: for the guest it executes each case, for the build machine it interprets the same words with a model written from the Arm ARM's pseudocode (`a64int_model.h`). The model first checks itself against published vectors and compiler builtins. Then both print one digest per row (results, NZCV, conditions, memory), which must be equal: once with QEMU's defaults, once with one instruction per block, where the optimiser sees no neighbours.
//! Coverage: every pattern line of the pinned `a64.decode` outside its Advanced SIMD sections matches a word the fixture runs, or its name is in [`LEFT_OUT`] with the reason; a pattern a QEMU update adds is neither, and fails here.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::ndk::NdkTarget;
use crate::qemu::{Build, GUEST_API};

const SRC: &str = "xtask-harness/testdata/qemu/a64int.c";
const SELFTEST_OK: &str = "a64int selftest: ok\n";
const DECODE: &str = "target/arm/tcg/a64.decode";
/// Headings of the FP and vector part of a64.decode: not integer results, out of this check but for [`VECTOR_WANTED`].
const VECTOR_SECTIONS: &str = "### Advanced SIMD";
/// The cryptographic instructions that sit in those sections.
const VECTOR_WANTED: [&str; 2] = ["PMULL_p8", "PMULL_p64"];

/// Patterns with no case here, by reason.
const LEFT_OUT: &[(&str, &[&str])] = &[
    (
        "the value depends on a key EL0 cannot read; tcg:pauth-1 runs it",
        &["PACGA"],
    ),
    (
        "pointer authentication joined to a branch, a load or a hint; the sign, authenticate and strip steps are covered by PACIA..XPACD",
        &[
            "BRAZ",
            "BLRAZ",
            "RETA",
            "BRA",
            "BLRA",
            "LDRA",
            "XPACLRI",
            "PACIA1716",
            "PACIB1716",
            "AUTIA1716",
            "AUTIB1716",
            "PACIAZ",
            "PACIASP",
            "PACIBZ",
            "PACIBSP",
            "AUTIAZ",
            "AUTIASP",
            "AUTIBZ",
            "AUTIBSP",
        ],
    ),
    (
        "no result: a hint, a barrier or a wait",
        &[
            "NOP", "YIELD", "WFE", "WFI", "SEV", "SEVL", "ESB", "WFET", "WFIT", "DSB_DMB",
            "DSB_nXS", "ISB", "SB",
        ],
    ),
    (
        "system registers and exceptions, not a computed value",
        &[
            "ERET",
            "ERETA",
            "MSR_i_UAO",
            "MSR_i_PAN",
            "MSR_i_SPSEL",
            "MSR_i_SBSS",
            "MSR_i_DIT",
            "MSR_i_TCO",
            "MSR_i_DAIFSET",
            "MSR_i_DAIFCLEAR",
            "MSR_i_ALLINT",
            "MSR_i_SVCR",
            "SYS",
            "SVC",
            "HVC",
            "SMC",
            "BRK",
            "HLT",
        ],
    ),
    (
        "needs memory mapped with tags (PROT_MTE); tcg:mte-1 covers the tag checks",
        &[
            "STGP", "STZGM", "STG", "LDG", "STZG", "STGM", "ST2G", "LDGM", "STZ2G",
        ],
    ),
    (
        "a feature neither guest CPU of the engine has: FEAT_CMPBR, FEAT_GCS, FEAT_LSE128, FEAT_MOPS",
        &[
            "CB_cond",
            "CB_cond_imm",
            "GCSB",
            "GCSSTR",
            "CHKFEAT",
            "LDCLRP",
            "LDSETP",
            "SWPP",
            "SETP",
            "SETM",
            "SETE",
            "SETGP",
            "SETGM",
            "SETGE",
            "CPYFP",
            "CPYFM",
            "CPYFE",
            "CPYP",
            "CPYM",
            "CPYE",
        ],
    ),
    (
        "vector structure loads and stores: element order, not integer results",
        &[
            "ST_mult",
            "LD_mult",
            "ST_single",
            "LD_single",
            "LD_single_repl",
        ],
    ),
];

/// One pattern line of a decodetree file: the bits it fixes, its format's included.
struct Pattern {
    name: String,
    mask: u32,
    value: u32,
}

/// Runs the check; the summary line says what was compared.
pub fn run(root: &Path, b: &Build, engine: &dyn Fn() -> Command, gate: &Path) -> Result<String> {
    let src = root.join(SRC);
    let model = gate.join("a64int-model");
    let warn = ["-O2", "-Wall", "-Wextra", "-Werror", "-o"];
    let cc = crate::deps::binary(root, "clang")?;
    let status = Command::new(&cc)
        .args(warn)
        .args([&model, &src])
        .status()
        .with_context(|| format!("running {cc}"))?;
    ensure!(status.success(), "{cc} failed on {SRC} (model)");
    let guest = gate.join("a64int");
    let ndk = crate::ndk::default_ndk(root)?;
    let status = NdkTarget::new(root, &ndk, &b.arch, GUEST_API)?
        .cmd("clang")
        .arg("-static")
        .args(warn)
        .args([&guest, &src])
        .status()
        .context("running the NDK clang")?;
    ensure!(status.success(), "NDK clang failed on {SRC}");

    let selftest = stdout(Command::new(&model).arg("selftest"))?;
    ensure!(selftest == SELFTEST_OK, "the model is wrong: {selftest}");
    let decode = b.src.join(DECODE);
    let text = std::fs::read_to_string(&decode)
        .with_context(|| format!("reading {}", decode.display()))?;
    let words = stdout(Command::new(&model).arg("words"))?;
    let coverage = coverage(&patterns(&text)?, &hex_words(&words)?)?;

    let want = stdout(&mut Command::new(&model))?;
    // side by side: the second takes several times as long. "mt" (the guest starts an idle thread first) makes the translator emit its atomic forms: without it no atomic row reaches them
    let modes: [(&[&str], &[&str]); 3] = [(&[], &[]), (&["-one-insn-per-tb"], &[]), (&[], &["mt"])];
    let mut runs = Vec::new();
    for (mode, guest_args) in modes {
        let child = engine()
            .args(mode)
            .arg(&guest)
            .args(guest_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("running the guest")?;
        runs.push((
            (mode, guest_args),
            std::thread::spawn(move || child.wait_with_output()),
        ));
    }
    let mut wrong = Vec::new();
    for ((mode, guest_args), run) in runs {
        let out = run.join().expect("the waiting thread does not panic")?;
        if let Err(e) = compare(&want, &out) {
            let detail = match e.row {
                Some(row) => first_case(engine, mode, guest_args, &guest, &model, &row)?,
                None => String::new(),
            };
            wrong.push(format!("{mode:?}{guest_args:?}: {}{detail}", e.what));
        }
    }
    ensure!(wrong.is_empty(), "{}", wrong.join("; "));
    Ok(format!("{} rows, {coverage}", want.lines().count()))
}

fn stdout(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?}: {}, {}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

struct Mismatch {
    what: String,
    /// The first row whose digests differ.
    row: Option<String>,
}

/// The guest's lines against the model's.
fn compare(want: &str, out: &Output) -> Result<(), Mismatch> {
    let got = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let bad: Vec<&str> = want
        .lines()
        .zip(got.lines())
        .filter(|(w, g)| w != g)
        .filter_map(|(w, _)| w.split(' ').next())
        .collect();
    if let Some(row) = bad.first() {
        return Err(Mismatch {
            what: format!("wrong values in {}", bad.join(", ")),
            row: Some((*row).to_owned()),
        });
    }
    if !out.status.success() || got != want || !err.is_empty() {
        return Err(Mismatch {
            what: format!(
                "guest {}, {} of {} rows, stderr {err:?}",
                out.status,
                got.lines().count(),
                want.lines().count()
            ),
            row: None,
        });
    }
    Ok(())
}

/// The first case of `row` the two sides disagree on, in full: words (`>` before the first one run), inputs, results.
fn first_case(
    engine: &dyn Fn() -> Command,
    mode: &[&str],
    guest_args: &[&str],
    guest: &Path,
    model: &Path,
    row: &str,
) -> Result<String> {
    let args = ["dump", row];
    // the guest may die on the way: what it printed up to there counts
    let got = engine()
        .args(mode)
        .arg(guest)
        .args(guest_args)
        .args(args)
        .output()?
        .stdout;
    let got = String::from_utf8_lossy(&got);
    let want = stdout(Command::new(model).args(args))?;
    let first = want.lines().zip(got.lines()).find(|(w, g)| w != g);
    Ok(first.map_or(String::new(), |(w, g)| {
        format!("; first case of {row}: model {w} | guest {g}")
    }))
}

fn hex_words(text: &str) -> Result<BTreeSet<u32>> {
    text.lines()
        .map(|l| u32::from_str_radix(l, 16).with_context(|| format!("not a word: {l}")))
        .collect()
}

/// The pattern lines of `text` in this check's scope.
fn patterns(text: &str) -> Result<Vec<Pattern>> {
    let mut formats: Vec<Pattern> = Vec::new();
    let mut out = Vec::new();
    let mut vector = false;
    for line in text.replace("\\\n", " ").lines() {
        if line.starts_with("###") {
            vector = line.starts_with(VECTOR_SECTIONS);
        }
        let line = line.split('#').next().unwrap_or_default();
        let mut tokens = line.split_whitespace();
        let Some(name) = tokens.next() else { continue };
        if name.starts_with(['%', '&', '{', '}', '[', ']']) {
            continue;
        }
        let mut p = Pattern {
            name: name.to_owned(),
            mask: 0,
            value: 0,
        };
        let mut width = 0;
        for t in tokens {
            if let Some(f) = t.strip_prefix('@') {
                let f = formats.iter().find(|x| x.name[1..] == *f);
                let f = f.with_context(|| format!("{name}: unknown format {t}"))?;
                p.mask |= f.mask;
                p.value |= f.value;
            } else if t.bytes().all(|c| b"01.-".contains(&c)) {
                for c in t.bytes() {
                    let bit = 1u32.checked_shl(31 - width).context("over 32 bits")?;
                    p.mask |= if matches!(c, b'0' | b'1') { bit } else { 0 };
                    p.value |= if c == b'1' { bit } else { 0 };
                    width += 1;
                }
            } else if let Some((_, n)) = t.split_once(':').filter(|_| !t.contains('=')) {
                width += n.trim_start_matches('s').parse::<u32>()?;
            }
        }
        ensure!(width == 32, "{name}: {width} bits in `{line}`");
        if name.starts_with('@') {
            formats.push(p);
        } else if !vector || VECTOR_WANTED.contains(&name) {
            out.push(p);
        }
    }
    for name in VECTOR_WANTED {
        ensure!(out.iter().any(|p| p.name == name), "no pattern {name}");
    }
    Ok(out)
}

/// Every pattern line is matched by a word that runs, or left out by name; [`LEFT_OUT`] holds no name without need.
fn coverage(patterns: &[Pattern], words: &BTreeSet<u32>) -> Result<String> {
    let left: BTreeSet<&str> = LEFT_OUT.iter().flat_map(|(_, n)| *n).copied().collect();
    let runs = |p: &Pattern| words.iter().any(|w| w & p.mask == p.value);
    let (covered, rest): (Vec<_>, Vec<_>) = patterns.iter().partition(|p| runs(p));
    let missing: BTreeSet<&str> = rest
        .iter()
        .map(|p| p.name.as_str())
        .filter(|n| !left.contains(n))
        .collect();
    if !missing.is_empty() {
        let names = Vec::from_iter(missing).join(", ");
        bail!(
            "{DECODE} patterns without a case: {names} (add a row to {SRC} or a reason to LEFT_OUT)"
        );
    }
    let unneeded: Vec<&str> = left
        .iter()
        .filter(|n| !rest.iter().any(|p| p.name == **n))
        .copied()
        .collect();
    ensure!(
        unneeded.is_empty(),
        "LEFT_OUT names covered or unknown patterns: {}",
        unneeded.join(", ")
    );
    Ok(format!(
        "{} of {} patterns covered, {} left out",
        covered.len(),
        patterns.len(),
        rest.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A format's fixed bits count; ADD_i is `add w/x, #imm, lsl #12` (Arm ARM, ADD (immediate): bits 30..23 = 0010_0010, sh [22] = 1, here from the format).
    #[test]
    fn a_pattern_takes_its_formats_bits() {
        let text = "%imm 5:5\n@f sf:1 .. ...... 1 imm:12 rn:5 \\\n rd:5 &x\nADD . 00 100010 . ............ ..... ..... @f # note\n### Advanced SIMD copy\nDUP 0 q:1 ------------------------------ x=1\nPMULL_p8 00000000000000000000000000000000\nPMULL_p64 11111111111111111111111111111111\n";
        let p = patterns(text).expect("parses");
        let names: Vec<&str> = p.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["ADD", "PMULL_p8", "PMULL_p64"]);
        assert_eq!((p[0].mask, p[0].value), (0x7fc0_0000, 0x1140_0000));
    }

    #[test]
    fn a_new_pattern_is_reported() {
        let new = Pattern {
            name: "NEW".to_owned(),
            mask: !0,
            value: 7,
        };
        let e = coverage(&[new], &BTreeSet::from([6])).expect_err("not covered");
        assert!(e.to_string().contains("without a case: NEW"));
    }
}
