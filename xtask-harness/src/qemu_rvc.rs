// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test qemu`, check `rvc`: the 16-bit forms the riscv64 engine emits are the assembler's.
//!
//! `testdata/qemu/rvc.c` runs the engine's compressor (`tcg/riscv64/tcg-target-rvc.h.inc`) over a table of instruction words. llvm-mc disassembles each word and assembles the text again with C enabled: its bytes must be the compressor's form, or the word itself where the compressor has none.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::qemu::Build;

const SRC: &str = "xtask-harness/testdata/qemu/rvc.c";

fn output(cmd: &mut Command, stdin: Option<String>) -> Result<String> {
    cmd.stdout(Stdio::piped());
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().with_context(|| format!("running {cmd:?}"))?;
    let writer = stdin
        .zip(child.stdin.take())
        .map(|(text, mut pipe)| std::thread::spawn(move || pipe.write_all(text.as_bytes())));
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "{cmd:?}: {}", out.status);
    if let Some(w) = writer {
        w.join().expect("stdin writer panicked")?;
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// `[0x01,0x02]` of the low `n` bytes of `v`, as llvm-mc writes them.
fn bytes(v: u32, n: usize) -> String {
    let b = v.to_le_bytes();
    let b: Vec<_> = b[..n].iter().map(|b| format!("0x{b:02x}")).collect();
    b.join(",")
}

pub(crate) fn run(root: &Path, b: &Build, gate: &Path) -> Result<String> {
    let driver = gate.join("rvc");
    output(
        Command::new(&b.cc)
            .arg("-O1")
            .arg("-I")
            .arg(b.src.join("tcg/riscv64"))
            .arg(root.join(SRC))
            .arg("-o")
            .arg(&driver),
        None,
    )?;
    let found = output(Command::new(&b.cc).arg("-print-prog-name=llvm-mc"), None)?;
    let mc = found.trim();
    let mut words = Vec::new();
    for line in output(&mut Command::new(&driver), None)?.lines() {
        let (w, c) = line.split_once(' ').context("driver line")?;
        words.push((u32::from_str_radix(w, 16)?, u16::from_str_radix(c, 16)?));
    }
    let input: String = words.iter().map(|&(w, _)| bytes(w, 4) + "\n").collect();
    let asm = output(
        Command::new(mc).args(["--triple=riscv64", "--disassemble", "-M", "no-aliases"]),
        Some(input),
    )?;
    let enc = output(
        Command::new(mc).args(["--triple=riscv64", "--mattr=+c", "--show-encoding"]),
        Some(asm),
    )?;
    let theirs: Vec<_> = enc
        .lines()
        .filter_map(|l| l.split_once("encoding: [")?.1.split_once(']'))
        .map(|(e, _)| e)
        .collect();
    ensure!(
        theirs.len() == words.len(),
        "llvm-mc encoded {} of {} words",
        theirs.len(),
        words.len()
    );
    let mut wrong = Vec::new();
    let mut short = 0;
    for (&(w, c), theirs) in words.iter().zip(&theirs) {
        let ours = if c == 0 {
            bytes(w, 4)
        } else {
            short += 1;
            bytes(c.into(), 2)
        };
        if ours != *theirs {
            wrong.push(format!("{w:08x}: ours [{ours}], llvm-mc [{theirs}]"));
        }
    }
    if !wrong.is_empty() {
        let first = wrong[..wrong.len().min(8)].join("; ");
        bail!("{} of {} words differ: {first}", wrong.len(), words.len());
    }
    Ok(format!("{} words, {short} of them in 16 bits", words.len()))
}
