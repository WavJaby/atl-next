// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cargo xtask remote install|update|uninstall|status`: a dist tree (`cargo xtask dist`, `install.manifest`) on a host, in a slot (plan remote-install I3/I4).
//! A slot is the tree at one directory of the host's project dir ([`project_dir`]): `install/` (landed builds, what the maintainer plays from) or `run/<checkout>-<arch>/` (one per checkout, what its gates run from); user data lives beside them in `data/`, never inside a slot.
//! The arch is probed on the target, never named: `uname -m` picks the arches.toml rows of that machine, what the target reports of its extensions (`riscv_hwprobe` where the kernel has it, plus the `isa` line of `/proc/cpuinfo`: [`known_extensions`]) must contain the row's ISA closure, and the most capable row wins ([`choose`]); `--arch` only asserts.
//! A tree whose ISA or glibc the target lacks is refused ([`runnable`]); a library the target lacks is reported, never installed ([`gaps`]).
//! Copy = rsync into `<slot>.new` hard-linking unchanged files against the old tree, the manifest verified on the target (`sha256sum -c`) while the live tree stays untouched, then a rename swap under the slot's [`RUN_LOCK`]:
//! a failed or interrupted copy never changes a running install, and rsync's size+mtime quick check cannot leave a wrong file behind (the verify names it; `--checksum` repairs it).
//! Update and uninstall refuse while a process executes a file of the slot (a read-only `/proc/*/exe` scan, nothing is killed) or the lock is held.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, anyhow, bail, ensure};
use atl::{Entry, Input, MANIFEST, Manifest};

use super::{
    Host, REMOVE_TREE_SH, RUN_LOCK, push_lock_sh, sh_quote, size_label, ssh_opts_sh, valid_name,
};
use crate::arches::{self, Arches};
use crate::{dist, out, verdict};

/// Run in an ssh target's home: prints its project dir, home-relative. The host that keeps this project in `~/Projects/atl-next/` (D1: the laptop) has that dir, so every alias of it gets the same answer.
const PROJECT_DIR_SH: &str =
    "if [ -d \"$HOME/Projects/atl-next\" ]; then echo Projects/atl-next; else echo atl-next; fi\n";
pub(super) const INSTALL_DIR: &str = "install";
pub(super) const RUN_DIR: &str = "run";
/// Data roots, one dir each (D3: the persistent Play root is `data/atl-gapps`).
pub(super) const DATA_DIR: &str = "data";
/// A copy is built in `<slot>.new`; the tree it replaces waits in `<slot>.old` for the swap's last step.
const STAGING: &str = ".new";
const RETIRED: &str = ".old";
/// The lock file of a data root (atl-data-root `lock`): held by the atld that runs on it.
pub(super) const DATA_LOCK: &str = ".lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SlotKind {
    /// `<project dir>/install`: landed builds only, replaced only by `remote update`.
    Install,
    /// `<project dir>/run/<checkout>-<arch>`: this checkout's test slot.
    Run,
}

#[derive(clap::Args)]
pub struct TargetArgs {
    /// ssh alias from WSL `~/.ssh/config`, or `local:<absolute dir>` (the dir is the project dir).
    #[arg(long)]
    pub host: String,
    /// Which slot of the host.
    #[arg(long, value_enum, default_value_t = SlotKind::Install)]
    pub slot: SlotKind,
    /// Asserts the tree's arch (an arches.toml `[host]` row or variant): refused when the target cannot run it. Default: the most capable row the probed target runs.
    #[arg(long)]
    pub arch: Option<String>,
}

#[derive(clap::Args)]
pub struct SourceArgs {
    /// The tree to copy (a `cargo xtask dist` output with `install.manifest`, copied out of the command that built it). Default: the tree this command builds for the row the target probes as (`dist::build`, written below the build dir's `dist/<row>`, which the build namespace discards when the command ends).
    #[arg(long)]
    pub tree: Option<PathBuf>,
    /// The native out dir the built tree comes from (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    #[command(flatten)]
    pub with: dist::With,
}

#[derive(clap::Args)]
pub struct CopyArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub source: SourceArgs,
    /// Copies. Without it: prints the plan.
    #[arg(long)]
    pub apply: bool,
    /// rsync compares file contents instead of size and mtime: repairs a file whose rebuild kept both (the target-side verify names such a file).
    #[arg(long)]
    pub checksum: bool,
}

#[derive(clap::Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub source: SourceArgs,
    /// Also builds the tree of this checkout (`dist::build`, minutes) and reports whether the slot is up to date with it; without it only `--tree` is compared.
    #[arg(long)]
    pub build: bool,
}

#[derive(clap::Args)]
pub struct UninstallArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Removes. Without it: prints what would go and what stays.
    #[arg(long)]
    pub execute: bool,
    /// Also removes every data root of the host (`<project dir>/data/*`: the persistent Google root included); needs `--execute` and the install slot. Refused while an atld holds a root's lock.
    #[arg(long)]
    pub purge_data: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Install,
    Update,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Install => "install",
            Mode::Update => "update",
        }
    }
}

/// What a command found and decided: lines to print, failures that make its verdict red. A refusal is an `Err`, not a failure.
#[derive(Debug, Default)]
pub struct Report {
    pub lines: Vec<String>,
    pub fails: Vec<String>,
}

impl Report {
    fn say(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    fn fail(&mut self, line: impl Into<String>) {
        let line = line.into();
        self.lines.push(format!("FAIL {line}"));
        self.fails.push(line);
    }
}

/// The project dir of `host`: home-relative over ssh, as the target answers ([`PROJECT_DIR_SH`]); the directory itself for `local:`.
pub(super) fn project_dir(host: &Host) -> Result<String> {
    match host {
        Host::Ssh(_) => {
            host.reach()?;
            Ok(host.run_script(PROJECT_DIR_SH)?.trim().to_owned())
        }
        Host::Local(dir) => Ok(dir.display().to_string()),
    }
}

/// The slot's dir under the project dir.
fn slot_rel(kind: SlotKind, checkout: &str, arch: &str) -> Result<String> {
    Ok(match kind {
        SlotKind::Install => INSTALL_DIR.to_owned(),
        SlotKind::Run => {
            let name = format!("{checkout}-{arch}");
            ensure!(
                valid_name(&name),
                "run slot name `{name}` is not a dir name"
            );
            format!("{RUN_DIR}/{name}")
        }
    })
}

/// A host and the arches table its trees are chosen from.
pub struct Ctx<'a> {
    pub(super) host: Host,
    arches: &'a Arches,
    pub(super) project: String,
}

impl<'a> Ctx<'a> {
    /// Reaches an ssh host: its project dir is asked of it.
    pub fn new(host: Host, arches: &'a Arches) -> Result<Ctx<'a>> {
        let project = project_dir(&host)?;
        Ok(Ctx {
            host,
            arches,
            project,
        })
    }

    /// `host:<project dir>/<rel>`, as the reports name a place.
    fn place(&self, rel: &str) -> String {
        format!("{}:{}/{rel}", self.host.label(), self.project)
    }

    fn script(&self, template: &str, extra: &[(&str, &str)]) -> Result<String> {
        let mut pairs = vec![("@P@", sh_quote(&self.project))];
        pairs.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
        self.host.run_script(&fill(template, &pairs))
    }

    fn state(&self, rel: &str) -> Result<State> {
        Ok(parse_state(&self.script(
            STATE_SH,
            &[
                ("@R@", &sh_quote(rel)),
                ("@NEW@", STAGING),
                ("@OLD@", RETIRED),
                ("@LIVE@", LIVE_SH),
            ],
        )?))
    }

    /// The target's machine, ISA line and glibc ([`PROBE_SH`]).
    pub fn facts(&self) -> Result<Facts> {
        parse_facts(&self.host.run_script(PROBE_SH)?)
    }

    /// The sonames of `needs` the target's loader cannot resolve, one line each ([`gaps`] on the live slot).
    fn gaps(&self, needs: &[String]) -> Result<Vec<String>> {
        if needs.is_empty() {
            return Ok(Vec::new());
        }
        let words: Vec<String> = needs.iter().map(|n| sh_quote(n)).collect();
        let text = self.script(NEEDS_SH, &[("@NEEDS@", &words.join(" "))])?;
        Ok(parse_gaps(&text))
    }

    /// Copies `tree` (whose manifest is `manifest`) into slot `rel`: [`Mode::Install`] needs an empty slot, [`Mode::Update`] an installed one. `apply` false: the plan only.
    fn copy(
        &self,
        mode: Mode,
        tree: &Path,
        manifest: &Manifest,
        rel: &str,
        apply: bool,
        checksum: bool,
    ) -> Result<Report> {
        self.host.reach()?;
        let place = self.place(rel);
        let state = self.state(rel)?;
        ensure!(
            state.entries == 0 || state.manifest,
            "{place} holds files but no {MANIFEST}: not an install tree, refused (nothing is removed unasked)"
        );
        match mode {
            Mode::Install => ensure!(
                !state.manifest,
                "{place} is installed: `remote update` replaces it"
            ),
            Mode::Update => ensure!(
                state.manifest,
                "{place} is not installed: `remote install` makes it"
            ),
        }
        state.refuse_if_in_use(&place, mode.name())?;
        let mut report = Report::default();
        let (files, links, bytes) = shape(manifest);
        let id = manifest.tree_id();
        let what = format!(
            "tree {} ({}, isa {}, components {}, {files} files, {links} links, {})",
            &id[..12.min(id.len())],
            manifest.arch,
            manifest.isa,
            manifest.components.join(","),
            size_label(Some(bytes / 1024))
        );
        if !apply {
            report.say(format!(
                "remote {} {}: dry run: would copy {what} into {place}{STAGING}/ (unchanged files hard-linked against {place}), verify it there against {MANIFEST} and swap it in; --apply copies",
                mode.name(),
                self.host.label()
            ));
            return Ok(report);
        }
        self.rsync(tree, rel, checksum)?;
        let manifest_sha = atl::manifest::sha256_hex(
            &std::fs::read(tree.join(MANIFEST)).with_context(|| format!("reading {MANIFEST}"))?,
        );
        let outcome = parse_commit(&self.script(
            COMMIT_SH,
            &[
                ("@R@", &sh_quote(rel)),
                ("@NEW@", STAGING),
                ("@OLD@", RETIRED),
                ("@LIVE@", LIVE_SH),
                ("@VERIFY@", VERIFY_SH),
                ("@SHA@", &sh_quote(&manifest_sha)),
            ],
        )?);
        if outcome.busy {
            bail!("{place}: busy, a run, check or another copy holds its {RUN_LOCK}");
        }
        State::in_use(&outcome.live, &place, mode.name())?;
        if !outcome.bad.is_empty() {
            bail!(
                "{place}{STAGING}: the copy does not match its {MANIFEST} on the target ({}); the live tree is untouched. A file rebuilt with the same size and mtime passes rsync's quick check: rerun with --checksum",
                list_some(&outcome.bad)
            );
        }
        ensure!(
            outcome.swapped,
            "{place}: the swap did not finish (the old tree is in place or in {place}{RETIRED}): {}",
            outcome.other.join("; ")
        );
        report.say(format!(
            "remote {} {}: copied {what} into {place}; {} files and {} links verified on the target",
            mode.name(),
            self.host.label(),
            outcome.files,
            outcome.links
        ));
        for gap in self.gaps(&manifest.needs)? {
            report.fail(format!("{place}: {gap}"));
        }
        Ok(report)
    }

    /// rsync of the tree into `<slot>.new` on the host, under the slot's lock (the receiving side takes it: [`push_lock_sh`]).
    fn rsync(&self, tree: &Path, rel: &str, checksum: bool) -> Result<()> {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let mut args: Vec<String> = vec![
            "-a".into(),
            "--delete".into(),
            format!("--link-dest=../{name}"),
        ];
        if checksum {
            args.push("--checksum".into());
        }
        let src = format!("{}/", tree.display());
        let slot = format!("{}/{rel}", self.project);
        let out = match &self.host {
            Host::Ssh(alias) => Command::new("rsync")
                .args(&args)
                .args(["-e", &format!("ssh {}", ssh_opts_sh())])
                .arg(format!("--rsync-path={}", push_lock_sh(&slot)))
                .arg(&src)
                .arg(format!("{alias}:{slot}{STAGING}/"))
                .stderr(Stdio::piped())
                .output(),
            Host::Local(_) => Command::new("sh")
                .args(["-c", &format!("{} \"$@\"", push_lock_sh(&slot)), "sh"])
                .args(&args)
                .arg(&src)
                .arg(format!("{slot}{STAGING}/"))
                .stderr(Stdio::piped())
                .output(),
        }
        .context("running rsync")?;
        let err = String::from_utf8_lossy(&out.stderr);
        ensure!(
            out.status.success(),
            "rsync to {} failed: {}: {}",
            self.place(rel),
            out.status,
            err.trim()
        );
        Ok(())
    }

    /// The manifest of the tree installed in slot `rel` (read on the target); the inner error is a manifest that does not parse.
    pub(super) fn installed(
        &self,
        rel: &str,
    ) -> Result<std::result::Result<Manifest, atl::manifest::Error>> {
        let text = self.script(CAT_SH, &[("@R@", &sh_quote(rel))])?;
        Ok(Manifest::parse(Path::new(MANIFEST), &text))
    }

    /// The slot's state, its tree verified against its own manifest on the target, its running processes, its library gaps, and (with `source`) whether the build dir's dist is the same tree.
    fn status(&self, rel: &str, source: &dyn Fn(&Manifest) -> Option<Manifest>) -> Result<Report> {
        self.host.reach()?;
        let place = self.place(rel);
        let mut report = Report::default();
        let state = self.state(rel)?;
        for left in &state.leftovers {
            report.say(format!(
                "{place}: leftover {left} of an interrupted copy (`remote update` replaces it)"
            ));
        }
        if !state.manifest {
            report.fail(format!("{place}: not installed (no {MANIFEST})"));
            return Ok(report);
        }
        let installed = match self.installed(rel)? {
            Ok(m) => m,
            Err(e) => {
                report.fail(format!("{place}: {e}"));
                return Ok(report);
            }
        };
        let id = installed.tree_id();
        let (files, links, bytes) = shape(&installed);
        report.say(format!(
            "remote status {}: {place}: tree {id}, {} isa {}, glibc {}, components {}, {files} files, {links} links, {}",
            self.host.label(),
            installed.arch,
            installed.isa,
            installed.glibc,
            installed.components.join(","),
            size_label(Some(bytes / 1024))
        ));
        let verified = parse_commit(&self.script(
            VERIFY_RUN_SH,
            &[("@R@", &sh_quote(rel)), ("@VERIFY@", VERIFY_SH)],
        )?);
        for bad in &verified.bad {
            report.fail(format!("{place}: {bad}: does not match {MANIFEST}"));
        }
        if verified.bad.is_empty() {
            report.say(format!(
                "verify: {} files and {} links match {MANIFEST} (sha256sum -c on the target)",
                verified.files, verified.links
            ));
        }
        let atld = state
            .dir
            .as_deref()
            .map(|abs| format!("{abs}/{}", Input::Atld.rel()));
        let running: Vec<u32> = state
            .live
            .iter()
            .filter(|(_, exe)| atld.as_deref().is_some_and(|a| exe.starts_with(a)))
            .map(|(pid, _)| *pid)
            .collect();
        report.say(match (running.is_empty(), state.live.len()) {
            (true, 0) => "atld: not running from this tree".to_owned(),
            (true, n) => {
                format!("atld: not running; {n} other process(es) execute files of the tree")
            }
            (false, _) => format!("atld: running (pid {})", join_pids(&running)),
        });
        if state.busy {
            report.say(format!("{RUN_LOCK}: held by a run, check or copy"));
        }
        match source(&installed) {
            None => report.say("build dir: not compared (`--build` builds this checkout's tree, `--tree <dir>` names one)".to_owned()),
            Some(built) if built.tree_id() == id => {
                report.say("build dir: up to date (same tree id)".to_owned());
            }
            Some(built) => report.say(format!(
                "build dir: stale, {} file(s) differ from the build dir's dist (tree {})",
                differing(&installed, &built),
                built.tree_id()
            )),
        }
        for gap in self.gaps(&installed.needs)? {
            report.fail(format!("{place}: {gap}"));
        }
        Ok(report)
    }

    /// Removes the slot's tree (data is kept); with `purge` also every data root. Dry run unless `execute`.
    fn uninstall(&self, kind: SlotKind, rel: &str, execute: bool, purge: bool) -> Result<Report> {
        ensure!(
            !purge || execute,
            "--purge-data removes user data: it needs --execute"
        );
        ensure!(
            !purge || kind == SlotKind::Install,
            "--purge-data goes with the install slot (the data roots belong to the host, not to a test slot)"
        );
        self.host.reach()?;
        let place = self.place(rel);
        let state = self.state(rel)?;
        state.refuse_if_in_use(&place, "uninstall")?;
        let roots = parse_roots(&self.script(ROOTS_SH, &[("@DATA@", DATA_DIR)])?);
        if purge {
            if let Some(held) = roots.iter().find(|r| r.busy) {
                bail!(
                    "data root {}/{DATA_DIR}/{}: an atld holds its lock, nothing is removed",
                    self.project,
                    held.name
                );
            }
            if let Some(odd) = roots.iter().find(|r| !valid_name(&r.name)) {
                bail!(
                    "data root `{}` is not a plain dir name: nothing is removed",
                    odd.name
                );
            }
        }
        let mut report = Report::default();
        let had = state.dir.is_some() || !state.leftovers.is_empty();
        let verb = if execute { "removed" } else { "would remove" };
        if had {
            report.say(format!("{verb} {place}"));
        } else {
            report.say(format!("{place}: nothing to remove"));
        }
        for r in &roots {
            report.say(format!(
                "data root {}/{DATA_DIR}/{} {}: {}",
                self.project,
                r.name,
                size_label(r.kib),
                if purge { verb } else { "kept" }
            ));
        }
        if !execute {
            report.say(
                "dry run (--execute removes; --purge-data with it also removes the data roots)"
                    .to_owned(),
            );
            return Ok(report);
        }
        let done = self.script(
            REMOVE_SH,
            &[
                ("@R@", &sh_quote(rel)),
                ("@NEW@", STAGING),
                ("@OLD@", RETIRED),
                ("@LIVE@", LIVE_SH),
            ],
        )?;
        ensure!(
            done.lines().any(|l| l == "removed"),
            "{place}: not removed ({})",
            done.trim().replace('\n', "; ")
        );
        if purge {
            let names: Vec<&str> = roots.iter().map(|r| r.name.as_str()).collect();
            let mut script = String::new();
            for name in &names {
                let (dir, lock) = (
                    sh_quote(&format!("{DATA_DIR}/{name}")),
                    sh_quote(&format!("{DATA_DIR}/{name}/{DATA_LOCK}")),
                );
                script.push_str(&format!(
                    "if flock -n -E 75 {lock} sh -c '{REMOVE_TREE_SH}' sh {dir}; then echo \"purged {name}\"; else echo \"busy {name}\"; fi\n"
                ));
            }
            let out = self.script(&format!("cd @P@ || exit 2\n{script}exit 0\n"), &[])?;
            for name in names {
                ensure!(
                    out.lines().any(|l| l == format!("purged {name}")),
                    "data root {name}: not removed (an atld took its lock meanwhile)"
                );
            }
        }
        Ok(report)
    }
}

/// `@KEY@` -> value, in order.
fn fill(template: &str, pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .fold(template.to_owned(), |text, (k, v)| text.replace(k, v))
}

/// (files, links, bytes of the files).
fn shape(m: &Manifest) -> (usize, usize, u64) {
    m.entries.iter().fold((0, 0, 0), |(f, l, b), e| match e {
        Entry::File { size, .. } => (f + 1, l, b + size),
        Entry::Link { .. } => (f, l + 1, b),
    })
}

/// Paths whose row differs between two trees, or that only one has.
fn differing(a: &Manifest, b: &Manifest) -> usize {
    let rows = |m: &Manifest| -> BTreeMap<String, Entry> {
        m.entries
            .iter()
            .map(|e| (e.path().to_owned(), e.clone()))
            .collect()
    };
    let (x, y) = (rows(a), rows(b));
    x.keys()
        .chain(y.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|p| x.get(*p) != y.get(*p))
        .count()
}

fn join_pids(pids: &[u32]) -> String {
    pids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn list_some(items: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut s = items
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > SHOWN {
        s.push_str(&format!(", and {} more", items.len() - SHOWN));
    }
    s
}

// ---- the target's facts and the choice of a tree ----

/// What the target answers ([`PROBE_SH`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// `uname -m`.
    pub machine: String,
    /// The `isa` line of `/proc/cpuinfo` (riscv kernels print it), if any. A kernel lists only the extensions it recognizes, so absence proves nothing (kernel `Documentation/arch/riscv/uabi.rst`).
    pub isa: Option<String>,
    /// `riscv_hwprobe` (riscv, Linux 6.4+), if the target answers it.
    pub hwprobe: Option<Hwprobe>,
    /// The target's glibc (`getconf GNU_LIBC_VERSION`), if it answers.
    pub glibc: Option<String>,
}

/// The two `riscv_hwprobe` keys that carry the extensions a tree's ISA closure can need (kernel `Documentation/arch/riscv/hwprobe.rst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hwprobe {
    /// `RISCV_HWPROBE_KEY_BASE_BEHAVIOR` (3).
    pub base: u64,
    /// `RISCV_HWPROBE_KEY_IMA_EXT_0` (4).
    pub ext0: u64,
}

/// `RISCV_HWPROBE_BASE_BEHAVIOR_IMA`: rv64ima.
const HWPROBE_BASE_IMA: u64 = 1 << 0;
/// `RISCV_HWPROBE_KEY_IMA_EXT_0` bits -> the extensions they name (uapi `asm/hwprobe.h`: IMA_FD 0, IMA_C 1, IMA_V 2, EXT_ZBA 3, EXT_ZBB 4, EXT_ZBS 5).
const HWPROBE_EXT0: [(u64, &[&str]); 6] = [
    (1 << 0, &["f", "d"]),
    (1 << 1, &["c"]),
    (1 << 2, &["v"]),
    (1 << 3, &["zba"]),
    (1 << 4, &["zbb"]),
    (1 << 5, &["zbs"]),
];

/// The riscv64 `riscv_hwprobe` (syscall 258, a riscv number: only asked on a riscv64 machine) of the two keys, through perl's `syscall` (perl-base, on every Debian/Ubuntu target): nothing printed where the kernel lacks the syscall (ENOSYS before 6.4) or perl is missing, so the `isa` line alone decides there. A key the kernel does not know comes back with key -1 and prints nothing.
const PROBE_SH: &str = r#"echo "machine $(uname -m)"
sed -n 's/^isa[[:space:]]*:[[:space:]]*/isa /p' /proc/cpuinfo 2>/dev/null | head -n 1
if [ "$(uname -m)" = riscv64 ] && command -v perl >/dev/null 2>&1; then
  perl -e '$p = pack("qQqQ", 3, 0, 4, 0); syscall(258, $p, 2, 0, 0, 0) == 0 or exit; @a = unpack("qQqQ", $p); printf "hwprobe-base %x\n", $a[1] if $a[0] == 3; printf "hwprobe-ext0 %x\n", $a[3] if $a[2] == 4' 2>/dev/null
fi
v=$(getconf GNU_LIBC_VERSION 2>/dev/null)
[ -n "$v" ] && echo "glibc ${v#glibc }"
exit 0
"#;

pub fn parse_facts(text: &str) -> Result<Facts> {
    let find = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| v.trim().to_owned())
    };
    let hex = |key: &str| -> Result<Option<u64>> {
        find(key)
            .map(|v| u64::from_str_radix(&v, 16).with_context(|| format!("`{key}{v}`: not hex")))
            .transpose()
    };
    Ok(Facts {
        machine: find("machine ").context("the target's `uname -m` printed nothing")?,
        isa: find("isa "),
        hwprobe: hex("hwprobe-base ")?
            .zip(hex("hwprobe-ext0 ")?)
            .map(|(base, ext0)| Hwprobe { base, ext0 }),
        glibc: find("glibc "),
    })
}

/// What a Linux riscv target has beyond the extensions its report names. Zicsr and Zifencei follow from `i`: the kernel is built with both (arch/riscv/Makefile adds `_zicsr_zifencei` to its `-march`), so hardware that boots it has them, and a kernel whose `isa` line predates the Z-extension listing (6.1 prints `rv64imafdc`) cannot name them. `uabi.rst`: "the absence of an extension in these lines does not necessarily mean the hardware does not support that feature". Zba, Zbb and the rest are never assumed: no report of them, no proof.
fn host_closure(mut set: BTreeSet<String>) -> BTreeSet<String> {
    if set.contains("i") {
        set.extend(["zicsr", "zifencei"].map(str::to_owned));
    }
    arches::close_extensions(set)
}

/// The extensions a `/proc/cpuinfo` `isa` line names, `g` expanded and implied ones added ([`host_closure`]): `rv64imafdc_zicntr_zba_zbb` -> i m a f d c zicntr zba zbb zmmul ...
pub fn host_extensions(isa: &str) -> Result<BTreeSet<String>> {
    let isa = isa.trim().to_ascii_lowercase();
    let rest = isa
        .strip_prefix("rv64")
        .with_context(|| format!("isa `{isa}`: not an rv64 string"))?;
    let mut parts = rest.split('_');
    let mut set = BTreeSet::new();
    for c in parts.next().unwrap_or_default().chars() {
        if c == 'g' {
            set.extend(["i", "m", "a", "f", "d"].map(str::to_owned));
        } else {
            set.insert(c.to_string());
        }
    }
    set.extend(parts.filter(|p| !p.is_empty()).map(str::to_owned));
    Ok(host_closure(set))
}

/// The extensions `riscv_hwprobe` reports, closed like [`host_extensions`].
pub fn hwprobe_extensions(h: Hwprobe) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if h.base & HWPROBE_BASE_IMA != 0 {
        set.extend(["i", "m", "a"].map(str::to_owned));
    }
    for (bit, names) in HWPROBE_EXT0 {
        if h.ext0 & bit != 0 {
            set.extend(names.iter().map(|n| (*n).to_owned()));
        }
    }
    host_closure(set)
}

/// What the target proves it has: `riscv_hwprobe` and the `isa` line together, each only adds (a kernel without hwprobe still has its line, and a line that omits an extension the hwprobe reports loses to it).
fn known_extensions(facts: &Facts) -> Result<BTreeSet<String>> {
    ensure!(
        facts.isa.is_some() || facts.hwprobe.is_some(),
        "the target answers neither riscv_hwprobe nor an `isa` line in /proc/cpuinfo: cannot show that it runs this ISA tier"
    );
    let mut set = BTreeSet::new();
    if let Some(isa) = &facts.isa {
        set.extend(host_extensions(isa)?);
    }
    if let Some(h) = facts.hwprobe {
        set.extend(hwprobe_extensions(h));
    }
    Ok(host_closure(set))
}

/// The extensions of `need` the target lacks ([`known_extensions`]); a tier with extensions needs a report: without one nothing proves the tree would not fault.
fn missing(need: &BTreeSet<String>, facts: &Facts) -> Result<BTreeSet<String>> {
    if need.is_empty() {
        return Ok(BTreeSet::new());
    }
    Ok(need
        .difference(&known_extensions(facts)?)
        .cloned()
        .collect())
}

/// The ISA closure a host row's tree needs: its `isa` column's, or none (x86_64, arm64: the machine alone).
fn need_of(isa: Option<&str>) -> Result<BTreeSet<String>> {
    isa.map_or_else(|| Ok(BTreeSet::new()), arches::isa_closure)
}

/// The host build to install on the target: among the rows of its machine, the most capable whose ISA closure the target contains. `asked` (`--arch`) must be such a row.
pub fn choose(arches: &Arches, facts: &Facts, asked: Option<&str>) -> Result<String> {
    let rows: Vec<_> = arches::hosts(arches)
        .into_iter()
        .filter(|h| h.host.meson_cpu_family == facts.machine)
        .collect();
    ensure!(
        !rows.is_empty(),
        "no arches.toml host builds for the target's machine `{}`",
        facts.machine
    );
    if let Some(name) = asked {
        let row = rows.iter().find(|h| h.name == name).with_context(|| {
            format!(
                "--arch {name}: not a build for machine `{}` (its rows: {})",
                facts.machine,
                rows.iter()
                    .map(|h| h.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        let lacks = missing(&need_of(row.host.isa.as_deref())?, facts)?;
        ensure!(
            lacks.is_empty(),
            "--arch {name}: its isa {} needs {} which the target lacks (the tree would fault with SIGILL)",
            row.host.isa.as_deref().unwrap_or_default(),
            lacks.into_iter().collect::<Vec<_>>().join(", ")
        );
        return Ok(name.to_owned());
    }
    let mut best: Option<(usize, String)> = None;
    let mut refusals: Vec<String> = Vec::new();
    for row in &rows {
        let need = need_of(row.host.isa.as_deref())?;
        let lacks = missing(&need, facts)?;
        if lacks.is_empty() {
            if best.as_ref().is_none_or(|(n, _)| need.len() > *n) {
                best = Some((need.len(), row.name.clone()));
            }
        } else {
            refusals.push(format!(
                "{} (isa {}) needs {}",
                row.name,
                row.host.isa.as_deref().unwrap_or_default(),
                lacks.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    best.map(|(_, name)| name)
        .with_context(|| format!("no host build runs on this target: {}", refusals.join("; ")))
}

/// Refuses a tree the target cannot run: another machine, an ISA beyond its `isa` line, a glibc newer than its own.
pub fn runnable(arches: &Arches, m: &Manifest, facts: &Facts) -> Result<()> {
    let row = arches::find_host(arches, &m.arch).with_context(|| {
        format!(
            "the tree is for `{}`: not a host build in arches.toml",
            m.arch
        )
    })?;
    ensure!(
        row.host.meson_cpu_family == facts.machine,
        "the tree is for `{}` ({} machine), the target is `{}`: refused",
        m.arch,
        row.host.meson_cpu_family,
        facts.machine
    );
    if row.host.isa.is_some() {
        let lacks = missing(&arches::isa_closure(&m.isa)?, facts)?;
        ensure!(
            lacks.is_empty(),
            "the tree's isa {} needs {} which the target's isa line lacks: refused (it would fault with SIGILL)",
            m.isa,
            lacks.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    if let (false, Some(host)) = (m.glibc.is_empty(), facts.glibc.as_deref()) {
        ensure!(
            arches::dotted_version(&m.glibc)? <= arches::dotted_version(host)?,
            "the tree needs GLIBC_{}, the target has {host}: refused",
            m.glibc
        );
    }
    Ok(())
}

// ---- target-side scripts: `@KEY@` slots are filled by `fill`, every path comes through `sh_quote` ----

/// Prints `live <pid> <exe>` for each process whose executable lies under `$abs` (a read-only `/proc` scan; processes of other users hide their exe), and sets `live=1`.
const LIVE_SH: &str = "live=0\nfor e in /proc/[0-9]*/exe; do t=$(readlink \"$e\" 2>/dev/null) || continue; case $t in \"$abs\"/*) p=${e#/proc/}; echo \"live ${p%%/*} $t\"; live=1;; esac; done\n";

/// `verify [expected manifest sha256]` in a tree dir: `bad <path>` per file whose sha256 differs (`sha256sum -c` over the manifest's file rows), per link that is not its row's target, and for a manifest other than `expected`; then `checked <files> <links>` and the manifest's own sha256.
const VERIFY_SH: &str = r#"verify() {
  if [ ! -f install.manifest ]; then echo "bad install.manifest"; return 0; fi
  sum=$(sha256sum install.manifest | cut -d' ' -f1)
  echo "manifest $sum"
  if [ -n "$1" ] && [ "$sum" != "$1" ]; then echo "bad install.manifest"; fi
  awk '$1=="file"{p=$5; for(i=6;i<=NF;i++)p=p" "$i; print $2"  "p}' install.manifest | sha256sum -c 2>&1 | sed -n 's/^\(.*\): FAILED.*$/bad \1/p'
  awk '$1=="link"{t=$3; for(i=4;i<=NF;i++)t=t" "$i; print $2"\t"t}' install.manifest | while IFS=$(printf '\t') read -r p t; do [ "$(readlink -- "$p" 2>/dev/null)" = "$t" ] || echo "bad $p"; done
  echo "checked $(awk '$1=="file"' install.manifest | wc -l | tr -d ' ') $(awk '$1=="link"' install.manifest | wc -l | tr -d ' ')"
}
"#;

const STATE_SH: &str = r#"cd @P@ 2>/dev/null || { echo nodir; exit 0; }
if [ -d @R@ ]; then
  abs=$(cd @R@ && pwd -P); echo "dir $abs"
  echo "entries $(ls -A @R@ | grep -vcxF .run.lock)"
  [ -f @R@/install.manifest ] && echo manifest
  if [ -e @R@/.run.lock ] && ! flock -n @R@/.run.lock true; then echo busy; fi
  @LIVE@
fi
for s in @R@@NEW@ @R@@OLD@; do [ -e "$s" ] && echo "leftover $s"; done
exit 0
"#;

const CAT_SH: &str = "cd @P@ || exit 2\ncat @R@/install.manifest\n";

/// `status`'s verify: the slot's tree against its manifest, no expected manifest (its tree id is checked where it is parsed).
const VERIFY_RUN_SH: &str = "cd @P@ || exit 2\n@VERIFY@cd @R@ || exit 2\nverify ''\nexit 0\n";

/// The copy's last step, under the old tree's lock: nothing runs from the slot, the staging dir verifies, then the swap. Prints what it found; exit 0 whatever it found.
const COMMIT_SH: &str = r#"cd @P@ || exit 2
exec 9>>@R@/.run.lock
flock -n 9 || { echo busy; exit 0; }
abs=$(cd @R@ && pwd -P)
@LIVE@[ "$live" = 0 ] || exit 0
@VERIFY@out=$(cd @R@@NEW@ && verify @SHA@)
printf '%s\n' "$out"
if printf '%s\n' "$out" | grep -q '^bad '; then exit 0; fi
rm -rf @R@@OLD@
if [ -e @R@ ]; then mv @R@ @R@@OLD@ || { echo swap-failed; exit 0; }; fi
mv @R@@NEW@ @R@ || { echo swap-failed; mv @R@@OLD@ @R@; exit 0; }
rm -rf @R@@OLD@
echo swapped
exit 0
"#;

/// The sonames of `@NEEDS@` the dynamic loader's cache lacks: `missing <soname>`, or `unavailable` when the target has no readable `ldconfig -p`.
const NEEDS_SH: &str = r#"ld=$(command -v ldconfig 2>/dev/null)
if [ -z "$ld" ]; then for c in /sbin/ldconfig /usr/sbin/ldconfig; do [ -x "$c" ] && ld=$c && break; done; fi
have=""
[ -n "$ld" ] && have=$("$ld" -p 2>/dev/null | awk 'NF>=2{print $1}')
if [ -z "$have" ]; then echo unavailable; exit 0; fi
for n in @NEEDS@; do printf '%s\n' "$have" | grep -qxF -- "$n" || echo "missing $n"; done
exit 0
"#;

const ROOTS_SH: &str = r#"cd @P@ 2>/dev/null || exit 0
for d in @DATA@/*/; do
  [ -d "$d" ] || continue
  n=${d%/}; n=${n#@DATA@/}
  kb=$(du -sk -- "$d" 2>/dev/null | cut -f1)
  busy=free
  if [ -e "$d.lock" ] && ! flock -n "$d.lock" true; then busy=busy; fi
  printf 'root\t%s\t%s\t%s\n' "$n" "${kb:-?}" "$busy"
done
exit 0
"#;

const REMOVE_SH: &str = r#"cd @P@ 2>/dev/null || { echo removed; exit 0; }
if [ -d @R@ ]; then
  exec 9>>@R@/.run.lock
  flock -n 9 || { echo busy; exit 0; }
  abs=$(cd @R@ && pwd -P)
  @LIVE@  [ "$live" = 0 ] || exit 0
fi
chmod -R u+rwX -- @R@ @R@@NEW@ @R@@OLD@ 2>/dev/null
rm -rf -- @R@ @R@@OLD@ @R@@NEW@ && echo removed
exit 0
"#;

// ---- what the scripts print ----

#[derive(Debug, Default, PartialEq, Eq)]
struct State {
    dir: Option<String>,
    entries: usize,
    manifest: bool,
    busy: bool,
    live: Vec<(u32, String)>,
    leftovers: Vec<String>,
}

fn parse_state(text: &str) -> State {
    let mut s = State::default();
    for line in text.lines() {
        if let Some(d) = line.strip_prefix("dir ") {
            s.dir = Some(d.to_owned());
        } else if let Some(n) = line.strip_prefix("entries ") {
            s.entries = n.trim().parse().unwrap_or(0);
        } else if line == "manifest" {
            s.manifest = true;
        } else if line == "busy" {
            s.busy = true;
        } else if let Some(l) = line.strip_prefix("live ") {
            if let Some((pid, exe)) = l.split_once(' ')
                && let Ok(pid) = pid.parse()
            {
                s.live.push((pid, exe.to_owned()));
            }
        } else if let Some(l) = line.strip_prefix("leftover ") {
            s.leftovers.push(l.to_owned());
        }
    }
    s
}

impl State {
    fn refuse_if_in_use(&self, place: &str, what: &str) -> Result<()> {
        ensure!(
            !self.busy,
            "{place}: refused, busy: a run, check or copy holds its {RUN_LOCK}"
        );
        State::in_use(&self.live, place, what)
    }

    fn in_use(live: &[(u32, String)], place: &str, what: &str) -> Result<()> {
        ensure!(
            live.is_empty(),
            "{place}: {what} refused, {} process(es) execute files of the slot ({}); stop them first, nothing is killed",
            live.len(),
            live.iter()
                .take(3)
                .map(|(pid, exe)| format!("pid {pid} {exe}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(())
    }
}

/// [`COMMIT_SH`]'s and [`VERIFY_RUN_SH`]'s lines.
#[derive(Debug, Default)]
struct Commit {
    busy: bool,
    live: Vec<(u32, String)>,
    bad: Vec<String>,
    files: usize,
    links: usize,
    swapped: bool,
    other: Vec<String>,
}

fn parse_commit(text: &str) -> Commit {
    let mut c = Commit::default();
    for line in text.lines() {
        if line == "busy" {
            c.busy = true;
        } else if line == "swapped" {
            c.swapped = true;
        } else if let Some(p) = line.strip_prefix("bad ") {
            c.bad.push(p.to_owned());
        } else if let Some(l) = line.strip_prefix("live ") {
            if let Some((pid, exe)) = l.split_once(' ')
                && let Ok(pid) = pid.parse()
            {
                c.live.push((pid, exe.to_owned()));
            }
        } else if let Some(n) = line.strip_prefix("checked ") {
            let mut it = n.split(' ').map(|x| x.parse().unwrap_or(0));
            (c.files, c.links) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
        } else if !line.starts_with("manifest ") {
            c.other.push(line.to_owned());
        }
    }
    c
}

fn parse_gaps(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            if let Some(n) = l.strip_prefix("missing ") {
                Some(format!(
                    "library gap: {n} is not in the target's loader cache (the host must provide it; nothing is installed)"
                ))
            } else if l == "unavailable" {
                Some("library check unavailable: the target has no readable `ldconfig -p`".to_owned())
            } else {
                None
            }
        })
        .collect()
}

struct Root {
    name: String,
    kib: Option<u64>,
    busy: bool,
}

fn parse_roots(text: &str) -> Vec<Root> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            match f.as_slice() {
                ["root", name, kib, busy] => Some(Root {
                    name: (*name).to_owned(),
                    kib: kib.parse().ok(),
                    busy: *busy == "busy",
                }),
                _ => None,
            }
        })
        .collect()
}

// ---- commands ----

/// The tree of `row` built from this checkout's build dir. It exists only inside the command that builds it (the build namespace's ram delta is discarded afterwards): one tree location, `dist::build`'s own.
fn build_tree(
    root: &Path,
    source: &SourceArgs,
    row: &str,
    with: dist::With,
) -> Result<(PathBuf, Manifest)> {
    let built = dist::build(
        root,
        &dist::Args::new(row, source.out.clone(), None, with, false),
    )?;
    Ok((built.dest, built.manifest))
}

/// The components a build must hold for a tree already installed as `installed`: `--with` as given, else its engines (`engine-<isa>` per foreign ISA among its ABIs): a rebuild never silently drops a component of the installed tree.
fn components_for(arches: &Arches, asked: &dist::With, installed: &Manifest) -> Result<dist::With> {
    if !asked.names.is_empty() {
        return Ok(asked.clone());
    }
    let own = arches::host(arches, &installed.arch)?.arch_name;
    let foreign: BTreeSet<&str> = installed
        .abis
        .iter()
        .filter_map(|line| line.split_once('=').map(|(_, isa)| isa))
        .filter(|isa| *isa != own)
        .collect();
    Ok(dist::With {
        names: foreign.into_iter().map(dist::engine_component).collect(),
    })
}

/// The tree a command copies: `--tree` as it is, else the one built now for the row the target probes as; an update's build keeps the components of the tree installed in the slot ([`components_for`]). Its manifest is checked against the target ([`runnable`]) and `--arch`.
fn resolve_tree(
    root: &Path,
    ctx: &Ctx,
    facts: &Facts,
    target: &TargetArgs,
    source: &SourceArgs,
    mode: Mode,
) -> Result<(PathBuf, Manifest)> {
    let (tree, manifest) = if let Some(dir) = &source.tree {
        let m = Manifest::read(dir).map_err(|e| anyhow!("--tree: {e}"))?;
        if let Some(asked) = &target.arch {
            ensure!(
                *asked == m.arch,
                "--arch {asked}: the tree {} is for `{}`",
                dir.display(),
                m.arch
            );
        }
        (dir.clone(), m)
    } else {
        let row = choose(ctx.arches, facts, target.arch.as_deref())?;
        let mut with = source.with.clone();
        if mode == Mode::Update {
            let rel = slot_rel(target.slot, &out::checkout_id(root)?, &row)?;
            // a slot without a tree is `copy`'s refusal to name
            if ctx.state(&rel)?.manifest {
                let installed = ctx
                    .installed(&rel)?
                    .map_err(|e| anyhow!("{}: {e}", ctx.place(&rel)))?;
                with = components_for(ctx.arches, &source.with, &installed)?;
            }
        }
        build_tree(root, source, &row, with)?
    };
    runnable(ctx.arches, &manifest, facts)?;
    Ok((tree, manifest))
}

fn finish(cmd: &str, report: &Report) -> ExitCode {
    for l in &report.lines {
        println!("{l}");
    }
    println!("{}", verdict::gate(&format!("remote {cmd}"), &report.fails));
    if report.fails.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub fn copy_cmd(root: &Path, a: &CopyArgs, update: bool) -> Result<ExitCode> {
    let arches = arches::load(root)?;
    let ctx = Ctx::new(Host::parse(&a.target.host)?, &arches)?;
    let mode = if update { Mode::Update } else { Mode::Install };
    ctx.host.reach()?;
    let facts = ctx.facts()?;
    let (tree, manifest) = resolve_tree(root, &ctx, &facts, &a.target, &a.source, mode)?;
    let rel = slot_rel(a.target.slot, &out::checkout_id(root)?, &manifest.arch)?;
    let report = ctx.copy(mode, &tree, &manifest, &rel, a.apply, a.checksum)?;
    Ok(finish(mode.name(), &report))
}

/// The slot dir of a command that has no tree: the install slot needs no arch, a run slot takes the asked one or the probed one.
fn slot_of(root: &Path, ctx: &Ctx, target: &TargetArgs) -> Result<String> {
    if target.slot == SlotKind::Install {
        return slot_rel(SlotKind::Install, "", "");
    }
    let arch = choose(ctx.arches, &ctx.facts()?, target.arch.as_deref())?;
    slot_rel(SlotKind::Run, &out::checkout_id(root)?, &arch)
}

pub fn status_cmd(root: &Path, a: &StatusArgs) -> Result<ExitCode> {
    let arches = arches::load(root)?;
    let ctx = Ctx::new(Host::parse(&a.target.host)?, &arches)?;
    let rel = slot_of(root, &ctx, &a.target)?;
    let built = |installed: &Manifest| match (&a.source.tree, a.build) {
        (Some(dir), _) => Manifest::read(dir).ok(),
        (None, true) => components_for(&arches, &a.source.with, installed)
            .and_then(|with| build_tree(root, &a.source, &installed.arch, with))
            .ok()
            .map(|(_, m)| m),
        (None, false) => None,
    };
    let mut report = ctx.status(&rel, &built)?;
    if a.target.slot == SlotKind::Install {
        report.lines.extend(super::play::status_lines(&ctx)?);
    }
    Ok(finish("status", &report))
}

pub fn uninstall_cmd(root: &Path, a: &UninstallArgs) -> Result<ExitCode> {
    let arches = arches::load(root)?;
    let ctx = Ctx::new(Host::parse(&a.target.host)?, &arches)?;
    let rel = slot_of(root, &ctx, &a.target)?;
    let report = ctx.uninstall(a.target.slot, &rel, a.execute, a.purge_data)?;
    Ok(finish("uninstall", &report))
}

#[cfg(test)]
mod tests;
