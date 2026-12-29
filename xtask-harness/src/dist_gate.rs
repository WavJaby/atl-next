// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cargo xtask test dist --host <h>`: the install tree `cargo xtask dist` writes holds what a copy to another machine needs and nothing of this one (plan remote-install RI2a).
//! [`verify`] reads the written tree back and fails on any of: a file holding a path of this machine (the home directory, the workspace, the checkout), an absolute run path or one not `$ORIGIN`-relative, a `GLIBC_` newer than arches.toml `glibc_floor`, an ELF that still has `.symtab` or `.debug_*`, a link that is absolute (but `atl::ABSOLUTE_LINKS`), leaves the tree or dangles, a NEEDED soname that neither the tree nor the build machine's system libraries provide, and any difference between the tree and its `install.manifest` (files, digests, sizes, modes, links, `need` and `glibc` rows).
//! A cross row's tree (`riscv64`, `riscv64-gc`) is also held to its row: the manifest names the row's arch and isa, every ELF outside [`FILES_DIR`] is RISC-V, every riscv64 ELF anywhere (the guest files too) claims only the row's ISA (isa-tiers.toml lets a tier module's product claim more), and a needed soname is judged against the riscv64 sysroot's libraries. Its runtime half is skipped: riscv64 code cannot run here.
//! `--break unstripped|abs-link|leak|isa` damages the written tree the one way each check exists for: the gate must go red naming the damage. `--break idle-exit|art-program` are the runtime half's: a running atld is not told to stay; the ART programs are started without the tree's ART libraries.
//! The runtime half also starts each program atl-artd execs (`lib/atl/art/bin/`) from the tree: they run only at an app's install, so a library missing for one of them shows in no other step.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail, ensure};
use atl::{ABSOLUTE_LINKS, Entry, Input, MANIFEST, Manifest};

use crate::dist::{self, Built};
use crate::dist_elf;
use crate::dist_run;
use crate::remote;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`).
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory (default: this checkout's build dir).
    #[arg(long)]
    java_out: Option<PathBuf>,
    #[command(flatten)]
    with: dist::With,
    /// Deliberate failure: damages the written tree one way; the gate must go red naming it.
    #[arg(long, value_enum)]
    r#break: Option<Break>,
    /// Print every check's count, and the host libraries the tree needs.
    #[arg(short, long)]
    verbose: bool,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Break {
    /// One unstripped ELF file (the symbols copy of a tree file) put back in the tree.
    Unstripped,
    /// One link naming an absolute path.
    AbsLink,
    /// One file holding the workspace path.
    Leak,
    /// One host riscv64 ELF whose `Tag_RISCV_arch` claims V (cross hosts only).
    Isa,
    /// Runtime half: the atld started by `atl run` gets no `atl start`, so its window's close ends it.
    IdleExit,
    /// Runtime half: the ART programs get no library path.
    ArtProgram,
}

/// What [`verify`] judges a tree by.
pub struct Judge<'a> {
    /// arches.toml `glibc_floor`, dotted.
    pub floor: Option<&'a str>,
    /// Paths of the build machine no shipped file may hold.
    pub needles: &'a [String],
    /// Whether a soname the tree does not provide is a library of the host system.
    pub host_lib: &'a dyn Fn(&str) -> bool,
    /// Whether a file name in the ART library dir is an output of the build's current graph: the tree holds the closure of this build, never a leftover of an earlier goal set.
    pub produced: &'a dyn Fn(&str) -> bool,
    /// The row's name: the manifest's `arch`.
    pub arch: &'a str,
    /// The row's isa tag: the manifest's `isa`.
    pub isa: &'a str,
    /// The `e_machine` the host's own code has ([`xtask::isa_gate::host_machine`]); an ELF below [`FILES_DIR`] (the guest's own filesystem) may be any machine.
    pub machine: u16,
    /// Cross rows only: the rules a riscv64 file is read against. A native row has none.
    pub rules: Option<Rules<'a>>,
}

/// What holds a riscv64 file of the tree to its row.
pub struct Rules<'a> {
    pub host: &'a xtask::arches::Host,
    pub tiers: &'a xtask::isa_tiers::Tiers,
}

/// What a tree holds, and what is wrong with it.
#[derive(Debug, Default)]
pub struct Report {
    pub violations: Vec<String>,
    pub files: usize,
    pub elfs: usize,
    pub links: usize,
    /// The sonames no file of the tree provides, from the files themselves.
    pub needs: BTreeSet<String>,
    /// The `Tag_RISCV_arch` strings of the tree's riscv64 files (cross rows).
    pub isas: BTreeSet<String>,
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let built = dist::build(
        root,
        &dist::Args::new(
            &args.host,
            args.out.clone(),
            args.java_out.clone(),
            args.with.clone(),
            args.verbose,
        ),
    )?;
    if let Some(brk) = args.r#break {
        damage(&built, brk)?;
    }
    let layout = atl_layout::Layout::of(root)?;
    let mut needles: Vec<String> = vec![layout.workspace().display().to_string()];
    needles.extend(root.to_str().map(str::to_owned));
    needles.extend(std::env::home_dir().map(|h| h.display().to_string()));
    let arches = xtask::arches::load(root)?;
    let row = xtask::arches::host(&arches, &args.host)?;
    // a cross row's tree is read against the riscv64 sysroot's libraries and the row's isa, not this machine's loader cache
    let tiers = xtask::isa_tiers::load(root)?;
    let cross = row.host.isa.is_some();
    let host = if cross {
        xtask::isa_gate::sysroot_names(&xtask::isa_gate::sysroot_dirs(root, &row.host)?)?
    } else {
        host_libraries()?
    };
    // read from graph.json and the build dir again, not from what the writer planned
    let mut current: BTreeSet<String> = xtask::host_art::runtime_libs(&built.rt.out)?
        .iter()
        .filter_map(|f| f.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .collect();
    current.extend(
        remote::LLVM_RUNTIMES
            .iter()
            .map(|(soname, _)| (*soname).to_owned()),
    );
    let judge = Judge {
        floor: built.glibc_floor.as_deref(),
        needles: &needles,
        host_lib: &|soname| host.contains(soname),
        produced: &|name| current.contains(name),
        arch: &row.name,
        isa: row.host.isa.as_deref().unwrap_or(row.arch_name),
        machine: xtask::isa_gate::host_machine(&row.host)?,
        rules: cross.then_some(Rules {
            host: &row.host,
            tiers: &tiers,
        }),
    };
    let report = verify(&built.dest, &judge)?;
    let isas = report.isas.iter().cloned().collect::<Vec<_>>().join(" | ");
    if args.verbose {
        println!(
            "dist: {} files ({} ELF), {} links, host libraries: {}",
            report.files,
            report.elfs,
            report.links,
            report.needs.iter().cloned().collect::<Vec<_>>().join(" ")
        );
    }
    if report.violations.is_empty() {
        println!(
            "dist: ok {} tree {} ({} files, {} ELF stripped, {} links, glibc {}, {} host libraries{})",
            built.dest.display(),
            built.manifest.tree_id(),
            report.files,
            report.elfs,
            report.links,
            built.manifest.glibc,
            report.needs.len(),
            if cross {
                format!(", isa [{isas}]")
            } else {
                String::new()
            }
        );
        // a deliberately damaged tree is judged by the read-back alone
        if args
            .r#break
            .is_some_and(|b| !matches!(b, Break::IdleExit | Break::ArtProgram))
        {
            return Ok(ExitCode::SUCCESS);
        }
        if cross {
            println!(
                "dist: runtime skipped: {} code cannot run on this machine (covered by the RI5 host runs and the rvvm exec smoke)",
                args.host
            );
            return Ok(ExitCode::SUCCESS);
        }
        if let Err(e) = art_programs(&built.dest, args.r#break == Some(Break::ArtProgram)) {
            println!("dist: runtime FAILED {e:#}");
            return Ok(ExitCode::FAILURE);
        }
        let verdict = dist_run::run(root, &built, args.r#break == Some(Break::IdleExit))?;
        if verdict.ok {
            println!("dist: runtime ok {}", verdict.line);
            return Ok(ExitCode::SUCCESS);
        }
        println!("dist: runtime FAILED {}", verdict.line);
        return Ok(ExitCode::FAILURE);
    }
    for v in &report.violations {
        println!("dist: {v}");
    }
    println!(
        "dist: FAILED {} violations in {}",
        report.violations.len(),
        built.dest.display()
    );
    Ok(ExitCode::FAILURE)
}

/// Starts each program of the tree's ART `bin/` with no argument and every symbol bound at load: each then refuses its command line, which it reaches only with all its libraries found.
fn art_programs(tree: &Path, no_libraries: bool) -> Result<()> {
    let art = tree.join("lib/atl/art");
    let lib = if no_libraries {
        PathBuf::new()
    } else {
        art.join("lib64")
    };
    for program in ["art_exec", "dex2oat64", "profman"] {
        let out = Command::new(art.join("bin").join(program))
            .env_clear()
            .envs([("ANDROID_ROOT", &art), ("LD_LIBRARY_PATH", &lib)])
            .env("ANDROID_ART_ROOT", art.join("com.android.art"))
            .env("ANDROID_I18N_ROOT", art.join("com.android.i18n"))
            .env("ANDROID_TZDATA_ROOT", art.join("com.android.tzdata"))
            .env("LD_BIND_NOW", "1")
            .output()
            .with_context(|| format!("starting the tree's {program}"))?;
        let text = String::from_utf8_lossy(&out.stderr);
        // 127 is ld.so's own exit
        ensure!(
            out.status.code() != Some(127),
            "the tree's {program} does not load: {}",
            text.trim()
        );
    }
    Ok(())
}

/// The deliberate damage of `--break`.
fn damage(built: &Built, brk: Break) -> Result<()> {
    match brk {
        Break::Unstripped => {
            let mut elfs = Vec::new();
            files_below(&built.symbols, &built.symbols, &mut elfs)?;
            let rel = elfs
                .iter()
                .find(|r| !dist::keeps_symbols(r))
                .context("no host ELF file with kept symbols to put back")?;
            std::fs::copy(built.symbols.join(rel), built.dest.join(rel))?;
        }
        Break::AbsLink => {
            std::os::unix::fs::symlink("/usr/lib", built.dest.join("lib/atl/break-link"))?;
        }
        Break::Leak => {
            let path = built.dest.join("lib/atl/break-leak.txt");
            std::fs::write(path, built.rt.out.display().to_string())?;
        }
        Break::IdleExit | Break::ArtProgram => {}
        Break::Isa => {
            let mut files = Vec::new();
            files_below(&built.dest, &built.dest, &mut files)?;
            for rel in files.iter().filter(|r| !dist::keeps_symbols(r)) {
                let path = built.dest.join(rel);
                let mut data = std::fs::read(&path)?;
                if break_isa(&mut data)? {
                    std::fs::write(&path, data)?;
                    return Ok(());
                }
            }
            bail!(
                "--break isa: no host riscv64 ELF of the tree claims the C extension (an x86_64 tree has none)"
            );
        }
    }
    Ok(())
}

/// Rewrites the C extension of `data`'s `Tag_RISCV_arch` (`_c2p0`) to V (`_v1p0`), in place and at the same length; false when the file is no riscv64 ELF or claims no C.
fn break_isa(data: &mut [u8]) -> Result<bool> {
    let Some(claim) = xtask::isa_gate::riscv_claim(data)? else {
        return Ok(false);
    };
    let Some(at) = claim.find("_c2p0") else {
        return Ok(false);
    };
    let claim = claim.as_bytes();
    let Some(start) = data.windows(claim.len()).position(|w| w == claim) else {
        bail!(
            "the claim `{}` is not in the file bytes",
            String::from_utf8_lossy(claim)
        );
    };
    data[start + at..start + at + "_c2p0".len()].copy_from_slice(b"_v1p0");
    Ok(true)
}

fn files_below(root: &Path, cur: &Path, out: &mut Vec<String>) -> Result<()> {
    let mut entries = std::fs::read_dir(cur)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for e in entries {
        let kind = e.file_type()?;
        if kind.is_dir() {
            files_below(root, &e.path(), out)?;
        } else if kind.is_file() {
            out.push(
                e.path()
                    .strip_prefix(root)?
                    .to_str()
                    .context("path is not UTF-8")?
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// The sonames the build machine's loader cache knows (`ldconfig -p`): the system libraries a copy of the tree finds on a machine with the same packages.
fn host_libraries() -> Result<BTreeSet<String>> {
    let tool = ["ldconfig", "/sbin/ldconfig", "/usr/sbin/ldconfig"]
        .into_iter()
        .find(|t| {
            Command::new(t)
                .arg("-V")
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .context("ldconfig not found")?;
    let out = Command::new(tool)
        .arg("-p")
        .output()
        .context("ldconfig -p")?;
    ensure!(out.status.success(), "ldconfig -p: {}", out.status);
    Ok(parse_ldconfig(&String::from_utf8_lossy(&out.stdout)))
}

/// The sonames of `ldconfig -p`'s lines (`\tlibc.so.6 (libc6,x86-64) => /lib/...`).
fn parse_ldconfig(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix('\t'))
        .filter_map(|l| l.split_once(" (").map(|(name, _)| name.to_owned()))
        .collect()
}

/// Reads the install tree `tree` and judges it ([`Judge`]); a tree that cannot be read is an error, a tree that is wrong is a report with violations.
pub fn verify(tree: &Path, judge: &Judge) -> Result<Report> {
    let floor = judge
        .floor
        .map(|f| xtask::arches::dotted_version(f).with_context(|| format!("glibc_floor `{f}`")))
        .transpose()?;
    let manifest = Manifest::read(tree).with_context(|| format!("reading {MANIFEST}"))?;
    let mut r = Report::default();
    if manifest.arch != judge.arch || manifest.isa != judge.isa {
        r.violations.push(format!(
            "{MANIFEST}: arch {} isa {}, but the row is arch {} isa {}",
            manifest.arch, manifest.isa, judge.arch, judge.isa
        ));
    }
    let mut seen_files: BTreeMap<String, (String, u64, bool)> = BTreeMap::new();
    let mut seen_links: BTreeMap<String, String> = BTreeMap::new();
    let mut provided = BTreeSet::new();
    let mut needed = BTreeSet::new();
    let mut newest: Option<Vec<u32>> = None;
    let mut all = Vec::new();
    walk(tree, tree, &mut all)?;
    for (rel, kind) in &all {
        let path = tree.join(rel);
        match kind {
            Kind::Link => {
                r.links += 1;
                let target = std::fs::read_link(&path)?;
                let text = target.to_string_lossy().into_owned();
                provided.insert(name_of(rel).to_owned());
                if target.is_absolute() {
                    if !ABSOLUTE_LINKS
                        .iter()
                        .any(|(at, to)| at == rel && *to == text)
                    {
                        r.violations
                            .push(format!("{rel}: an absolute link to {text}"));
                    }
                } else {
                    let parent = rel.rsplit_once('/').map_or("", |(p, _)| p);
                    match inside(parent, &text) {
                        None => r
                            .violations
                            .push(format!("{rel}: the link to {text} leaves the tree")),
                        Some(to) if !tree.join(&to).exists() => r.violations.push(format!(
                            "{rel}: the link to {text} dangles ({to} is absent)"
                        )),
                        Some(_) => {}
                    }
                }
                seen_links.insert(rel.clone(), text);
            }
            Kind::File => {
                r.files += 1;
                let data = std::fs::read(&path).with_context(|| format!("reading {rel}"))?;
                let mode = std::os::unix::fs::PermissionsExt::mode(
                    &std::fs::metadata(&path)?.permissions(),
                );
                seen_files.insert(
                    rel.clone(),
                    (
                        atl::manifest::sha256_hex(&data),
                        data.len() as u64,
                        mode & 0o111 != 0,
                    ),
                );
                provided.insert(name_of(rel).to_owned());
                if rel.rsplit_once('/').map(|(dir, _)| dir) == Some(Input::ArtLibDir.rel())
                    && !(judge.produced)(name_of(rel))
                {
                    r.violations.push(format!(
                        "{rel}: not an output of the current build graph (a leftover of an earlier build)"
                    ));
                }
                for needle in judge.needles.iter().filter(|n| !n.is_empty()) {
                    if contains(&data, needle.as_bytes()) {
                        r.violations.push(format!("{rel}: holds the path {needle}"));
                    }
                }
                if !dist_elf::is_elf(&data) {
                    continue;
                }
                if let Some(machine) = xtask::isa_gate::elf_machine(&data)
                    && machine != judge.machine
                    && !dist::keeps_symbols(rel)
                {
                    r.violations.push(format!(
                        "{rel}: {} code, but the tree is for {}",
                        xtask::isa_gate::machine_label(machine),
                        xtask::isa_gate::machine_label(judge.machine)
                    ));
                }
                if let Some(rules) = &judge.rules
                    && let Some(file) = xtask::isa_gate::check_tree_file(
                        rel,
                        &tier_name(rel),
                        &data,
                        rules.host,
                        rules.tiers,
                    )?
                {
                    r.violations.extend(file.violations);
                    r.isas.extend(file.claim);
                }
                if let Some(section) = dist_elf::unstripped(&data, dist::keeps_symbols(rel)) {
                    r.violations
                        .push(format!("{rel}: not stripped (section {section})"));
                }
                let Some(facts) = dist_elf::facts(&data).with_context(|| format!("{rel}: ELF"))?
                else {
                    continue;
                };
                r.elfs += 1;
                if let Some(run) = &facts.runpath {
                    if run.is_absolute() {
                        r.violations
                            .push(format!("{rel}: an absolute run path {}", run.text));
                    } else if !run.text.split(':').all(|d| d.starts_with("$ORIGIN")) {
                        r.violations
                            .push(format!("{rel}: a run path outside $ORIGIN: {}", run.text));
                    }
                }
                if let Some((v, by)) = facts.glibc {
                    if let Some(floor) = floor.as_ref()
                        && v > *floor
                    {
                        r.violations.push(format!(
                            "{rel}: {by} needs glibc {} above the floor {}",
                            xtask::isa_gate::dotted(&v),
                            xtask::isa_gate::dotted(floor)
                        ));
                    }
                    if newest.as_ref().is_none_or(|n| v > *n) {
                        newest = Some(v);
                    }
                }
                provided.extend(facts.soname);
                needed.extend(facts.needed);
            }
        }
    }
    r.needs = needed.difference(&provided).cloned().collect();
    for soname in &r.needs {
        if !(judge.host_lib)(soname) {
            r.violations.push(format!(
                "{soname}: needed, but neither the tree nor the host system provides it"
            ));
        }
    }
    compare(
        &manifest,
        &seen_files,
        &seen_links,
        &r.needs,
        newest.as_deref(),
        &mut r.violations,
    );
    Ok(r)
}

/// The tree against its manifest.
fn compare(
    m: &Manifest,
    files: &BTreeMap<String, (String, u64, bool)>,
    links: &BTreeMap<String, String>,
    needs: &BTreeSet<String>,
    newest: Option<&[u32]>,
    out: &mut Vec<String>,
) {
    let mut declared = BTreeSet::new();
    for e in &m.entries {
        declared.insert(e.path());
        match e {
            Entry::File {
                sha256,
                size,
                executable,
                path,
            } => match files.get(path) {
                None => out.push(format!("{path}: in {MANIFEST}, missing from the tree")),
                Some((got, got_size, got_exec)) => {
                    if got != sha256 || got_size != size {
                        out.push(format!("{path}: differs from its {MANIFEST} digest"));
                    }
                    if got_exec != executable {
                        out.push(format!(
                            "{path}: its executable bit differs from {MANIFEST}"
                        ));
                    }
                }
            },
            Entry::Link { path, target } => match links.get(path) {
                None => out.push(format!("{path}: in {MANIFEST}, missing from the tree")),
                Some(got) if got != target => {
                    out.push(format!("{path}: links to {got}, {MANIFEST} says {target}"));
                }
                Some(_) => {}
            },
        }
    }
    for path in files.keys().chain(links.keys()) {
        if !declared.contains(path.as_str()) && path != MANIFEST {
            out.push(format!("{path}: in the tree, not in {MANIFEST}"));
        }
    }
    let manifest_needs: BTreeSet<&String> = m.needs.iter().collect();
    if manifest_needs != needs.iter().collect() {
        out.push(format!(
            "{MANIFEST}: need rows [{}] differ from what the files need [{}]",
            m.needs.join(" "),
            needs.iter().cloned().collect::<Vec<_>>().join(" ")
        ));
    }
    let want = newest.map_or_else(|| "0".to_owned(), xtask::isa_gate::dotted);
    if m.glibc != want {
        out.push(format!(
            "{MANIFEST}: glibc {} but the files need {want}",
            m.glibc
        ));
    }
}

#[derive(Clone, Copy)]
enum Kind {
    File,
    Link,
}

/// Every file and link below `cur`, as paths relative to `root`, in name order (the manifest's own file is left out).
fn walk(root: &Path, cur: &Path, out: &mut Vec<(String, Kind)>) -> Result<()> {
    let mut entries = std::fs::read_dir(cur)
        .with_context(|| format!("reading {}", cur.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for e in entries {
        let kind = e.file_type()?;
        let path = e.path();
        let rel = path
            .strip_prefix(root)?
            .to_str()
            .with_context(|| format!("{}: not UTF-8", path.display()))?
            .to_owned();
        if kind.is_symlink() {
            out.push((rel, Kind::Link));
        } else if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() {
            if rel != MANIFEST {
                out.push((rel, Kind::File));
            }
        } else {
            bail!("{}: not a file, directory or link", path.display());
        }
    }
    Ok(())
}

fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// The name isa-tiers.toml knows a tree file by: a library of the ART library dir is the device product `device/<module>/<file>` of the module named like it (`libz.so` -> `device/libz/libz.so`); any other file is its own path (no row names it).
fn tier_name(rel: &str) -> String {
    let (dir, file) = rel.rsplit_once('/').unwrap_or(("", rel));
    match file.strip_suffix(".so") {
        Some(module) if dir == Input::ArtLibDir.rel() => format!("device/{module}/{file}"),
        _ => rel.to_owned(),
    }
}

/// The tree path a relative link `target` in directory `parent` names, by text; None when it climbs out of the tree.
fn inside(parent: &str, target: &str) -> Option<String> {
    let mut parts: Vec<&str> = parent.split('/').filter(|p| !p.is_empty()).collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Whether `hay` holds `needle`.
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let mut at = 0;
    while let Some(p) = hay[at..].iter().position(|&b| b == first) {
        let start = at + p + 1;
        if hay.get(start..start + rest.len()) == Some(rest) {
            return true;
        }
        at = start;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::{Item, Source, Spec};
    use crate::dist_elf::fixture;

    const EM_X86_64: u16 = 62;
    const EM_RISCV: u16 = 243;
    /// What clang writes for the `riscv64` row (`rv64gc_zba_zbb`).
    const ROW_CLAIM: &str = "rv64i2p1_m2p0_a2p1_f2p2_d2p2_c2p0_zicsr2p0_zifencei2p0_zmmul1p0_zaamo1p0_zalrsc1p0_zba1p0_zbb1p0";

    /// A scratch dir removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("xtask-dist-gate-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn put(&self, rel: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file(dest: &str, src: PathBuf) -> Item {
        Item {
            dest: dest.to_owned(),
            src: Source::File(src),
        }
    }

    /// Writes `items` as a tree (the strip tool does nothing: a file stays as the fixture made it) and returns its root.
    fn write_tree(dir: &Scratch, items: &[Item]) -> PathBuf {
        write_tree_for(dir, items, "x86_64", "x86_64")
    }

    fn write_tree_for(dir: &Scratch, items: &[Item], arch: &str, isa: &str) -> PathBuf {
        let strip = dir.0.join("no-strip");
        atl_exec_fixture::write_exe(&strip, "#!/bin/sh\nexit 0\n");
        let allow = |_: &Path| Ok(());
        let spec = Spec {
            arch,
            isa,
            glibc_floor: None,
            components: vec![],
            abis: vec![],
            boot: vec![],
            strip: &strip,
            refuse: &allow,
        };
        let dest = dir.0.join("tree");
        dist::write(items, &spec, &dest, &dir.0.join("symbols")).unwrap();
        dest
    }

    /// A good tree: a library of its own soname needing the host's libc, a program needing it, a data file and a relative link.
    fn good(dir: &Scratch) -> PathBuf {
        let lib = dir.put(
            "in/libx.so",
            &fixture::lib(&["libc.so.6"], Some("libx.so.1"), None),
        );
        let prog = dir.put(
            "in/prog",
            &fixture::lib(
                &["libx.so.1", "libc.so.6"],
                None,
                Some("$ORIGIN/../art/lib64"),
            ),
        );
        let data = dir.put("in/data.txt", b"nothing of this machine");
        let tree = write_tree(
            dir,
            &[
                file("lib/atl/art/lib64/libx.so", lib),
                file("lib/atl/bin/prog", prog),
                file("share/atl/data.txt", data),
            ],
        );
        std::os::unix::fs::symlink("data.txt", tree.join("share/atl/alias.txt")).unwrap();
        // the link is part of the tree the writer made: rewrite the manifest with it
        let mut m = Manifest::read(&tree).unwrap();
        m.entries.push(Entry::Link {
            path: "share/atl/alias.txt".into(),
            target: "data.txt".into(),
        });
        std::fs::write(tree.join(MANIFEST), m.render()).unwrap();
        tree
    }

    fn judge_with<'a>(needles: &'a [String], host: &'a dyn Fn(&str) -> bool) -> Judge<'a> {
        Judge {
            floor: Some("2.39"),
            needles,
            host_lib: host,
            produced: &|name| name != "libstale.so",
            arch: "x86_64",
            isa: "x86_64",
            machine: EM_X86_64,
            rules: None,
        }
    }

    fn libc_only(soname: &str) -> bool {
        soname == "libc.so.6"
    }

    fn violations(tree: &Path, needles: &[String]) -> Vec<String> {
        verify(tree, &judge_with(needles, &libc_only))
            .unwrap()
            .violations
    }

    fn only(found: &[String], part: &str) {
        assert!(
            found.iter().any(|v| v.contains(part)),
            "no violation with `{part}` in {found:?}"
        );
    }

    #[test]
    fn contains_finds_a_needle_at_every_place_and_not_a_near_miss() {
        assert!(contains(b"/home/u/x", b"/home/u"));
        assert!(contains(b"ab/home/u", b"/home/u"));
        assert!(contains(b"//home/u", b"/home/u"));
        assert!(!contains(b"/home/", b"/home/u"));
        assert!(!contains(b"/home/v/home/", b"/home/u"));
    }

    #[test]
    fn inside_resolves_by_text_and_refuses_a_climb_out() {
        assert_eq!(inside("lib/atl", "../x/y").as_deref(), Some("lib/x/y"));
        assert_eq!(inside("a/b", ".").as_deref(), Some("a/b"));
        assert_eq!(inside("a", "../../x"), None);
        assert_eq!(inside("", "x/./y").as_deref(), Some("x/y"));
    }

    #[test]
    fn ldconfig_lines_give_their_sonames() {
        let text = "2 libs found in cache `/etc/ld.so.cache'\n\tlibc.so.6 (libc6,x86-64) => /lib/x86_64-linux-gnu/libc.so.6\n\tld-linux-x86-64.so.2 (ELF) => /lib64/ld-linux-x86-64.so.2\n";
        assert_eq!(
            parse_ldconfig(text).into_iter().collect::<Vec<_>>(),
            ["ld-linux-x86-64.so.2", "libc.so.6"]
        );
    }

    #[test]
    fn a_good_tree_has_no_violation_and_reports_the_host_libraries_it_needs() {
        let dir = Scratch::new("good");
        let tree = good(&dir);
        let needles = ["/home/builder".to_owned()];
        let r = verify(&tree, &judge_with(&needles, &libc_only)).unwrap();
        assert_eq!(r.violations, Vec::<String>::new());
        assert_eq!((r.files, r.elfs, r.links), (3, 2, 1));
        assert_eq!(r.needs.into_iter().collect::<Vec<_>>(), ["libc.so.6"]);
    }

    #[test]
    fn a_library_the_current_graph_does_not_build_is_named() {
        let dir = Scratch::new("stale");
        let tree = good(&dir);
        std::fs::copy(
            tree.join("lib/atl/art/lib64/libx.so"),
            tree.join("lib/atl/art/lib64/libstale.so"),
        )
        .unwrap();
        let found = violations(&tree, &[]);
        only(
            &found,
            "lib/atl/art/lib64/libstale.so: not an output of the current build graph",
        );
        assert!(
            !found.iter().any(|v| v.contains("libx.so: not an output")),
            "{found:?}"
        );
    }

    #[test]
    fn an_unstripped_file_is_named() {
        let dir = Scratch::new("unstripped");
        let tree = good(&dir);
        let bad = fixture::lib_unstripped(&["libc.so.6"], Some("libx.so.1"));
        std::fs::write(tree.join("lib/atl/art/lib64/libx.so"), bad).unwrap();
        let found = violations(&tree, &[]);
        only(
            &found,
            "lib/atl/art/lib64/libx.so: not stripped (section .symtab)",
        );
    }

    #[test]
    fn a_guest_file_may_keep_its_symbol_table_but_not_debug_sections() {
        let dir = Scratch::new("guest");
        let tree = good(&dir);
        let at = tree.join("share/atl/files/system/bin/x86_64");
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(
            at.join("linker64"),
            fixture::lib_section(&["libc.so.6"], None, ".symtab"),
        )
        .unwrap();
        std::fs::write(
            at.join("debug64"),
            fixture::lib_section(&["libc.so.6"], None, ".debug_info"),
        )
        .unwrap();
        let mut m = Manifest::read(&tree).unwrap();
        for name in ["linker64", "debug64"] {
            let data = std::fs::read(at.join(name)).unwrap();
            m.entries.push(Entry::File {
                sha256: atl::manifest::sha256_hex(&data),
                size: data.len() as u64,
                executable: false,
                path: format!("share/atl/files/system/bin/x86_64/{name}"),
            });
        }
        std::fs::write(tree.join(MANIFEST), m.render()).unwrap();
        only(
            &violations(&tree, &[]),
            "share/atl/files/system/bin/x86_64/debug64: not stripped (section .debug_info)",
        );
    }

    #[test]
    fn a_path_of_the_build_machine_is_named() {
        let dir = Scratch::new("leak");
        let tree = good(&dir);
        std::fs::write(
            tree.join("share/atl/data.txt"),
            b"x /home/builder/atl-next/out y",
        )
        .unwrap();
        let found = violations(&tree, &["/home/builder".to_owned()]);
        only(&found, "share/atl/data.txt: holds the path /home/builder");
    }

    #[test]
    fn an_absolute_link_is_named_and_the_sandbox_link_is_not() {
        let dir = Scratch::new("abs");
        let tree = good(&dir);
        std::os::unix::fs::symlink("/usr/lib", tree.join("share/atl/abs")).unwrap();
        only(
            &violations(&tree, &[]),
            "share/atl/abs: an absolute link to /usr/lib",
        );
        // the one the table names is judged by path and target
        let (at, to) = ABSOLUTE_LINKS[0];
        std::fs::create_dir_all(tree.join(at).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(to, tree.join(at)).unwrap();
        let found = violations(&tree, &[]);
        assert!(
            !found
                .iter()
                .any(|v| v.contains(&format!("an absolute link to {to}"))),
            "{found:?}"
        );
    }

    #[test]
    fn a_link_out_of_the_tree_or_to_nothing_is_named() {
        let dir = Scratch::new("links");
        let tree = good(&dir);
        std::os::unix::fs::symlink("../../../outside", tree.join("share/atl/up")).unwrap();
        std::os::unix::fs::symlink("gone.txt", tree.join("share/atl/dangling")).unwrap();
        let found = violations(&tree, &[]);
        only(
            &found,
            "share/atl/up: the link to ../../../outside leaves the tree",
        );
        only(&found, "share/atl/dangling: the link to gone.txt dangles");
    }

    #[test]
    fn a_run_path_must_be_origin_relative() {
        let dir = Scratch::new("runpath");
        let tree = good(&dir);
        let bad = fixture::lib(&["libc.so.6"], None, Some("/home/builder/out/lib64"));
        std::fs::write(tree.join("lib/atl/bin/prog"), bad).unwrap();
        only(
            &violations(&tree, &[]),
            "lib/atl/bin/prog: an absolute run path /home/builder/out/lib64",
        );
        let bad = fixture::lib(&["libc.so.6"], None, Some("lib64"));
        std::fs::write(tree.join("lib/atl/bin/prog"), bad).unwrap();
        only(
            &violations(&tree, &[]),
            "lib/atl/bin/prog: a run path outside $ORIGIN: lib64",
        );
    }

    #[test]
    fn a_library_nobody_provides_is_named() {
        let dir = Scratch::new("need");
        let tree = good(&dir);
        let bad = fixture::lib(&["libc.so.6", "libbuilt-here.so"], None, None);
        std::fs::write(tree.join("lib/atl/bin/prog"), bad).unwrap();
        only(
            &violations(&tree, &[]),
            "libbuilt-here.so: needed, but neither the tree nor the host system provides it",
        );
    }

    #[test]
    fn a_glibc_need_above_the_floor_is_named() {
        // the test binary is a glibc program; a floor 0.1 under its newest need is exceeded
        let exe = std::env::current_exe().unwrap();
        let (newest, _) = dist_elf::facts(&std::fs::read(&exe).unwrap())
            .unwrap()
            .unwrap()
            .glibc
            .unwrap();
        let dir = Scratch::new("glibc");
        let tree = write_tree(&dir, &[file("bin/tool", exe)]);
        let mut below = newest.clone();
        *below.last_mut().unwrap() -= 1;
        let floor = xtask::isa_gate::dotted(&below);
        let r = verify(
            &tree,
            &Judge {
                floor: Some(&floor),
                needles: &[],
                host_lib: &|_| true,
                produced: &|_| true,
                arch: "x86_64",
                isa: "x86_64",
                machine: EM_X86_64,
                rules: None,
            },
        )
        .unwrap();
        only(&r.violations, "bin/tool: ");
        only(&r.violations, &format!("above the floor {floor}"));
    }

    /// The `riscv64` row and the tier table as the repo has them.
    fn riscv_rows() -> (xtask::arches::Host, xtask::isa_tiers::Tiers) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root");
        let arches = xtask::arches::load(root).unwrap();
        let row = xtask::arches::host(&arches, "riscv64").unwrap();
        (row.host, xtask::isa_tiers::load(root).unwrap())
    }

    /// The violations of a riscv64 tree of `files` (dest, ELF bytes) read as the `riscv64` row.
    fn riscv_violations(tag: &str, files: &[(&str, Vec<u8>)], arch: &str) -> Vec<String> {
        let dir = Scratch::new(tag);
        let items: Vec<Item> = files
            .iter()
            .map(|(dest, data)| file(dest, dir.put(&format!("in/{dest}"), data)))
            .collect();
        let tree = write_tree_for(&dir, &items, "riscv64", "rv64gc_zba_zbb");
        let (host, tiers) = riscv_rows();
        let judge = Judge {
            floor: None,
            needles: &[],
            host_lib: &libc_only,
            produced: &|_| true,
            arch,
            isa: "rv64gc_zba_zbb",
            machine: EM_RISCV,
            rules: Some(Rules {
                host: &host,
                tiers: &tiers,
            }),
        };
        verify(&tree, &judge).unwrap().violations
    }

    fn riscv(claim: Option<&str>) -> Vec<u8> {
        fixture::riscv(&["libc.so.6"], None, claim)
    }

    #[test]
    fn a_riscv_tree_within_its_row_has_no_violation() {
        let vector = "rv64i2p1_m2p0_a2p1_f2p2_d2p2_c2p0_v1p0_zicsr2p0_zifencei2p0_zba1p0_zbb1p0_zvl128b1p0_zve64d1p0_zve64f1p0_zve64x1p0_zve32f1p0_zve32x1p0_zvl64b1p0_zvl32b1p0";
        let found = riscv_violations(
            "rv-good",
            &[
                ("lib/atl/bin/prog", riscv(Some(ROW_CLAIM))),
                // the tier module's product may claim V
                ("lib/atl/art/lib64/libz.so", riscv(Some(vector))),
                (
                    "share/atl/files/system/lib64/libguest.so",
                    riscv(Some(ROW_CLAIM)),
                ),
            ],
            "riscv64",
        );
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn a_riscv_file_claiming_more_than_the_row_is_named_in_the_guest_files_too() {
        let wide = "rv64i2p1_m2p0_a2p1_f2p2_d2p2_c2p0_zicsr2p0_zifencei2p0_zba1p0_zbb1p0_zbs1p0";
        let found = riscv_violations(
            "rv-wide",
            &[
                ("lib/atl/bin/prog", riscv(Some(wide))),
                (
                    "share/atl/files/system/lib64/libguest.so",
                    riscv(Some(wide)),
                ),
                ("lib/atl/art/lib64/libm.so", riscv(None)),
            ],
            "riscv64",
        );
        only(&found, "lib/atl/bin/prog: Tag_RISCV_arch");
        only(&found, "extension `zbs` is outside isa `rv64gc_zba_zbb`");
        only(
            &found,
            "share/atl/files/system/lib64/libguest.so: Tag_RISCV_arch",
        );
        only(&found, "lib/atl/art/lib64/libm.so: no Tag_RISCV_arch");
    }

    #[test]
    fn host_code_of_another_machine_is_named_outside_the_guest_files() {
        let x86 = fixture::lib(&["libc.so.6"], None, None);
        let found = riscv_violations(
            "rv-machine",
            &[
                ("lib/atl/bin/prog", riscv(Some(ROW_CLAIM))),
                ("lib/atl/bin/stray", x86.clone()),
                ("share/atl/files/system/bin/x86_64/linker64", x86),
            ],
            "riscv64",
        );
        only(
            &found,
            "lib/atl/bin/stray: x86-64 code, but the tree is for RISC-V",
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_manifest_of_another_row_is_named() {
        let found = riscv_violations(
            "rv-row",
            &[("lib/atl/bin/prog", riscv(Some(ROW_CLAIM)))],
            "riscv64-gc",
        );
        only(
            &found,
            "install.manifest: arch riscv64 isa rv64gc_zba_zbb, but the row is arch riscv64-gc isa rv64gc_zba_zbb",
        );
    }

    #[test]
    fn libraries_of_the_art_dir_are_named_as_the_tier_table_names_products() {
        assert_eq!(
            tier_name("lib/atl/art/lib64/libz.so"),
            "device/libz/libz.so"
        );
        assert_eq!(tier_name("lib/atl/bin/libz.so"), "lib/atl/bin/libz.so");
        assert_eq!(
            tier_name("lib/atl/art/lib64/libz.so.1"),
            "lib/atl/art/lib64/libz.so.1"
        );
    }

    #[test]
    fn break_isa_gives_a_file_the_v_extension_at_the_same_length() {
        let mut data = riscv(Some(ROW_CLAIM));
        let before = data.len();
        assert!(break_isa(&mut data).unwrap());
        assert_eq!(data.len(), before);
        let claim = xtask::isa_gate::riscv_claim(&data).unwrap().unwrap();
        assert_eq!(claim, ROW_CLAIM.replace("_c2p0", "_v1p0"));
        let (host, tiers) = riscv_rows();
        let file = xtask::isa_gate::check_tree_file("lib/a.so", "lib/a.so", &data, &host, &tiers)
            .unwrap()
            .unwrap();
        only(
            &file.violations,
            "extension `v` is outside isa `rv64gc_zba_zbb`",
        );
        // no riscv64 file, no claim of C: nothing to break
        assert!(!break_isa(&mut fixture::lib(&[], None, None)).unwrap());
        assert!(!break_isa(&mut riscv(None)).unwrap());
        assert!(!break_isa(&mut riscv(Some("rv64i2p1_m2p0"))).unwrap());
    }

    #[test]
    fn the_tree_must_equal_its_manifest() {
        let dir = Scratch::new("manifest");
        let tree = good(&dir);
        std::fs::write(tree.join("share/atl/data.txt"), b"changed").unwrap();
        std::fs::write(tree.join("share/atl/extra.txt"), b"new").unwrap();
        std::fs::remove_file(tree.join("lib/atl/bin/prog")).unwrap();
        let found = violations(&tree, &[]);
        only(
            &found,
            "share/atl/data.txt: differs from its install.manifest digest",
        );
        only(
            &found,
            "share/atl/extra.txt: in the tree, not in install.manifest",
        );
        only(
            &found,
            "lib/atl/bin/prog: in install.manifest, missing from the tree",
        );
    }
}
