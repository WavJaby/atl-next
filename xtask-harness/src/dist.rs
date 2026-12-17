// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cargo xtask dist --host <h>`: writes the install tree `<out>/dist/<h>/` (plan remote-install RI2a): the product's executables, the runtime's libraries, ART and the data, laid out as the install table says (`atl::Input::rel`), plus `install.manifest` (`atl::Manifest`).
//! The tree is composed by the harness's [`Runtime`] ([`Runtime::tree`], the user-launch configuration of `run-apk`), so the files an install holds are the files a run uses.
//! Every file is copied (a link to a file is resolved, so the tree holds no path of the build dir); a link to a directory stays a relative link inside the tree, the sandbox-only absolute links of `atl::ABSOLUTE_LINKS` stay as they are, any other link fails.
//! Every host ELF is stripped with `llvm-strip --strip-all`, a guest file ([`keeps_symbols`]) with `--strip-debug` only (the unstripped file, symbols intact, kept at `<out>/dist/<h>.symbols/<path>`); an absolute run path of the build dir is rewritten in place to a `$ORIGIN`-relative path to the ART library dir.
//! The manifest's `need` rows are the NEEDED sonames no file of the tree provides (the host's libraries); its `glibc` row is the newest `GLIBC_` any file needs, held to arches.toml `glibc_floor`.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail, ensure};
use atl::{
    ABSOLUTE_LINKS, BOOT_DIR, Entry, FILES_DIR, Input, Kind, MANIFEST, Manifest, PRODUCT_BINS, Tree,
};

use crate::atld_run::Runtime;
use crate::dist_elf;
use crate::gate_build::{self, Group};
use crate::remote;

/// Suffix of the directory a tree is written into before it replaces the old one: a failed run never leaves a half tree under the real name.
const PARTIAL: &str = ".partial";

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the tree is built for it from `--out`.
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, aapt2, d8 (default: this checkout's build dir).
    #[arg(long)]
    java_out: Option<PathBuf>,
    #[command(flatten)]
    with: With,
    /// Print the stripping and staging detail.
    #[arg(short, long)]
    verbose: bool,
}

/// The optional components of a tree (`--with`), shared by every command that builds one.
#[derive(clap::Args, Clone, Default)]
pub struct With {
    /// An optional component of the tree, repeatable: `engine-<isa>` adds the QEMU engine and the guest of foreign guest `<isa>` (an arches.toml `native_bridge` entry of the host row; its graph is built by `cargo xtask native --host <h> --native-bridge <isa> --for dist`). Default: none; `remote update` and `remote status --build` keep the engines of the installed tree. Given, it is exactly that set.
    #[arg(long = "with", value_name = "COMPONENT")]
    pub names: Vec<String>,
}

/// The prefix of an engine component name (`engine-arm64`).
const ENGINE: &str = "engine-";

/// The name of the component that adds foreign guest `isa`.
pub fn engine_component(isa: &str) -> String {
    format!("{ENGINE}{isa}")
}

/// The foreign guest ISAs `with` names, each once, in order: every name is `engine-<isa>` of an ISA in the row's `native_bridge`.
pub fn engine_isas(row: &xtask::arches::HostRow, with: &With) -> Result<Vec<String>> {
    let mut isas: Vec<String> = Vec::new();
    for name in &with.names {
        let isa = name
            .strip_prefix(ENGINE)
            .filter(|isa| row.host.native_bridge.iter().any(|b| b == isa))
            .with_context(|| {
                let known: Vec<String> = row
                    .host
                    .native_bridge
                    .iter()
                    .map(|isa| engine_component(isa))
                    .collect();
                format!(
                    "--with {name}: host `{}` has no such component (known: {})",
                    row.name,
                    if known.is_empty() {
                        "none".to_owned()
                    } else {
                        known.join(", ")
                    }
                )
            })?;
        if !isas.iter().any(|i| i == isa) {
            isas.push(isa.to_owned());
        }
    }
    Ok(isas)
}

impl Args {
    /// The arguments of a tree built for `host` by another command (the dist gate, remote install).
    pub fn new(
        host: &str,
        out: Option<PathBuf>,
        java_out: Option<PathBuf>,
        with: With,
        verbose: bool,
    ) -> Args {
        Args {
            host: host.to_owned(),
            out,
            java_out,
            with,
            verbose,
        }
    }
}

/// Where a tree entry comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(PathBuf),
    Dir(PathBuf),
}

/// One thing the tree holds: `dest` is a path in the install root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub dest: String,
    pub src: Source,
}

impl Item {
    fn file(dest: impl Into<String>, src: &Path) -> Item {
        Item {
            dest: dest.into(),
            src: Source::File(src.to_owned()),
        }
    }
}

/// The install root's items for `tree`: its inputs at their table places, `bins` (cargo binary, path in the root), the boot jars below [`BOOT_DIR`], the placed and keyboard files below [`FILES_DIR`] and `runtimes` (file, name) in the ART library dir.
pub fn plan(
    tree: &Tree,
    bins: &[(PathBuf, &str)],
    runtimes: &[(PathBuf, String)],
) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    let art_lib = Input::ArtLibDir.rel();
    for (input, path) in tree.paths() {
        if input == Input::ArtLibDir {
            // part of the ART root's copy: the same directory, or the tree would hold it twice
            let sub = art_lib
                .strip_prefix(&format!("{}/", Input::ArtRoot.rel()))
                .with_context(|| format!("{art_lib} is not below {}", Input::ArtRoot.rel()))?;
            let art = tree.path(Input::ArtRoot)?;
            ensure!(
                path == art.join(sub),
                "{input}: {} is not {sub} of the ART root {}",
                path.display(),
                art.display()
            );
            continue;
        }
        items.push(Item {
            dest: input.rel().to_owned(),
            src: match input.kind() {
                Kind::File => Source::File(path.to_owned()),
                Kind::Dir => Source::Dir(path.to_owned()),
            },
        });
    }
    for (bin, rel) in bins {
        items.push(Item::file(*rel, bin));
    }
    for jar in &tree.boot {
        items.push(Item::file(format!("{BOOT_DIR}/{}", file_name(jar)?), jar));
    }
    for (host, android) in tree.placed.iter().chain(&tree.keyboards) {
        let rest = android.strip_prefix('/').with_context(|| {
            format!(
                "placed file {}: `{android}` is not an absolute Android path",
                host.display()
            )
        })?;
        items.push(Item::file(format!("{FILES_DIR}/{rest}"), host));
    }
    for (file, name) in runtimes {
        items.push(Item::file(format!("{art_lib}/{name}"), file));
    }
    Ok(items)
}

fn file_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{}: no UTF-8 file name", path.display()))
}

/// What the manifest declares beyond the files, and the tools the writer runs.
pub struct Spec<'a> {
    pub arch: &'a str,
    pub isa: &'a str,
    /// arches.toml `glibc_floor`, dotted: no file of the tree may need a newer `GLIBC_`.
    pub glibc_floor: Option<&'a str>,
    pub components: Vec<String>,
    /// `abi=isa` rows.
    pub abis: Vec<String>,
    pub boot: Vec<String>,
    /// `llvm-strip`.
    pub strip: &'a Path,
    /// Judges the resolved source of every copied file (test-only outputs never ship).
    pub refuse: &'a dyn Fn(&Path) -> Result<()>,
}

/// `<path>` + `suffix` as a sibling name.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Writes `items` as the install root `dest` (its unstripped ELF files into `symbols`) and returns its manifest.
/// The old `dest` is replaced only by a finished tree, and only if it is one (it holds the manifest): anything else there is somebody's, and refused.
pub fn write(items: &[Item], spec: &Spec, dest: &Path, symbols: &Path) -> Result<Manifest> {
    let (stage, stage_symbols) = (sibling(dest, PARTIAL), sibling(symbols, PARTIAL));
    for old in [&stage, &stage_symbols] {
        if old.exists() {
            std::fs::remove_dir_all(old).with_context(|| format!("removing {}", old.display()))?;
        }
    }
    ensure!(
        !dest.exists() || dest.join(MANIFEST).is_file(),
        "{} exists and is no install tree (no {MANIFEST}): remove it by hand",
        dest.display()
    );
    for dir in [&stage, &stage_symbols] {
        std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    }
    let mut copy = Staged {
        root: &stage,
        refuse: spec.refuse,
        files: Vec::new(),
        links: Vec::new(),
    };
    for item in items {
        match &item.src {
            Source::File(src) => copy.file(src, &item.dest)?,
            Source::Dir(src) => copy.dir(src, src, &item.dest)?,
        }
    }
    let manifest = finish(copy, spec, &stage_symbols)?;
    std::fs::write(stage.join(MANIFEST), manifest.render())
        .with_context(|| format!("writing {MANIFEST}"))?;
    for (stage, real) in [(&stage, dest), (&stage_symbols, symbols)] {
        if real.exists() {
            std::fs::remove_dir_all(real)
                .with_context(|| format!("removing {}", real.display()))?;
        }
        std::fs::rename(stage, real)
            .with_context(|| format!("moving {} to {}", stage.display(), real.display()))?;
    }
    Ok(manifest)
}

/// The copying half of [`write`]: what it put into the stage dir.
struct Staged<'a> {
    root: &'a Path,
    refuse: &'a dyn Fn(&Path) -> Result<()>,
    /// Paths (in the root) of the regular files.
    files: Vec<String>,
    /// (path in the root, target text).
    links: Vec<(String, String)>,
}

impl Staged<'_> {
    fn file(&mut self, src: &Path, rel: &str) -> Result<()> {
        let to = self.root.join(rel);
        ensure!(
            to.symlink_metadata().is_err(),
            "{rel}: two sources (the second is {})",
            src.display()
        );
        let real = std::fs::canonicalize(src)
            .with_context(|| format!("{}: not readable", src.display()))?;
        (self.refuse)(&real)?;
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("making {}", parent.display()))?;
        }
        std::fs::copy(&real, &to)
            .with_context(|| format!("copying {} to {rel}", real.display()))?;
        // build outputs may be read-only: the edits below write the copy
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&to)?.permissions());
        std::fs::set_permissions(
            &to,
            std::os::unix::fs::PermissionsExt::from_mode(mode | 0o200),
        )?;
        self.files.push(rel.to_owned());
        Ok(())
    }

    /// Copies directory `cur` of the source tree rooted at `root` to `rel`.
    fn dir(&mut self, root: &Path, cur: &Path, rel: &str) -> Result<()> {
        std::fs::create_dir_all(self.root.join(rel)).with_context(|| format!("making {rel}"))?;
        let mut entries = std::fs::read_dir(cur)
            .with_context(|| format!("reading {}", cur.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let name = file_name(&path)?;
            let rel = format!("{rel}/{name}");
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                self.link(root, &path, &rel)?;
            } else if kind.is_dir() {
                self.dir(root, &path, &rel)?;
            } else if kind.is_file() {
                self.file(&path, &rel)?;
            } else {
                bail!("{}: not a file, directory or link", path.display());
            }
        }
        Ok(())
    }

    fn link(&mut self, root: &Path, path: &Path, rel: &str) -> Result<()> {
        let target =
            std::fs::read_link(path).with_context(|| format!("reading link {}", path.display()))?;
        let text = target
            .to_str()
            .with_context(|| format!("{}: link target is not UTF-8", path.display()))?;
        if ABSOLUTE_LINKS
            .iter()
            .any(|(at, to)| *at == rel && *to == text)
        {
            return self.symlink(&target, rel);
        }
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() => self.file(path, rel),
            Ok(m) if m.is_dir() => {
                let inside = path.parent().is_some_and(|dir| {
                    target.is_relative() && normal(&dir.join(&target)).starts_with(normal(root))
                });
                ensure!(
                    inside,
                    "{}: a link to the directory {text}, which leaves the tree it is copied from ({}): only a relative link inside the tree can stay a link",
                    path.display(),
                    root.display()
                );
                self.symlink(&target, rel)
            }
            Ok(_) => bail!(
                "{}: a link to something that is no file or directory",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
                "{}: a link to {text}, which does not exist (only {} may point outside the tree)",
                path.display(),
                ABSOLUTE_LINKS.map(|(at, _)| at).join(", ")
            ),
            Err(e) => {
                Err(e).with_context(|| format!("{}: reading the link's target", path.display()))
            }
        }
    }

    fn symlink(&mut self, target: &Path, rel: &str) -> Result<()> {
        let to = self.root.join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(target, &to).with_context(|| format!("linking {rel}"))?;
        self.links
            .push((rel.to_owned(), target.to_string_lossy().into_owned()));
        Ok(())
    }
}

/// `path` with `.` and `..` resolved by text (the source may not exist at the place a link points to).
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Strips and patches every ELF of the copy, digests every file, and derives the manifest's `need` and `glibc` rows.
fn finish(copy: Staged, spec: &Spec, symbols: &Path) -> Result<Manifest> {
    let floor = spec
        .glibc_floor
        .map(|f| xtask::arches::dotted_version(f).with_context(|| format!("glibc_floor `{f}`")))
        .transpose()?;
    let lib_dir = Input::ArtLibDir.rel();
    let mut entries = Vec::new();
    let mut provided = BTreeSet::new();
    let mut needed = BTreeSet::new();
    let mut newest: Option<(Vec<u32>, String)> = None;
    for rel in &copy.files {
        let path = copy.root.join(rel);
        let mut data = std::fs::read(&path).with_context(|| format!("reading {rel}"))?;
        provided.insert(rel.rsplit('/').next().unwrap_or(rel).to_owned());
        if dist_elf::is_elf(&data) {
            if let Some(facts) = dist_elf::facts(&data).with_context(|| format!("{rel}: ELF"))? {
                if let Some(runpath) = facts.runpath.as_ref().filter(|r| r.is_absolute()) {
                    let new = dist_elf::relative_runpath(rel, lib_dir)?;
                    dist_elf::set_runpath(&mut data, runpath, &new).with_context(|| rel.clone())?;
                    std::fs::write(&path, &data)?;
                }
                provided.extend(facts.soname);
                needed.extend(facts.needed);
                if let Some((v, by)) = facts.glibc
                    && newest.as_ref().is_none_or(|(n, _)| v > *n)
                {
                    if let Some(floor) = floor.as_ref() {
                        ensure!(
                            v <= *floor,
                            "{rel}: {by} needs glibc {} above glibc_floor {} (arches.toml)",
                            xtask::isa_gate::dotted(&v),
                            xtask::isa_gate::dotted(floor)
                        );
                    }
                    newest = Some((v, format!("{by} of {rel}")));
                }
            }
            let kept = symbols.join(rel);
            if let Some(parent) = kept.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&kept, &data).with_context(|| format!("keeping symbols of {rel}"))?;
            strip(spec.strip, &path, keeps_symbols(rel)).with_context(|| rel.clone())?;
            data = std::fs::read(&path)?;
        }
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path)?.permissions());
        entries.push(Entry::File {
            sha256: atl::manifest::sha256_hex(&data),
            size: data.len() as u64,
            executable: mode & 0o111 != 0,
            path: rel.clone(),
        });
    }
    for (path, target) in &copy.links {
        provided.insert(path.rsplit('/').next().unwrap_or(path).to_owned());
        entries.push(Entry::Link {
            path: path.clone(),
            target: target.clone(),
        });
    }
    Ok(Manifest {
        arch: spec.arch.to_owned(),
        isa: spec.isa.to_owned(),
        glibc: newest.map_or_else(|| "0".to_owned(), |(v, _)| xtask::isa_gate::dotted(&v)),
        components: spec.components.clone(),
        abis: spec.abis.clone(),
        boot: spec.boot.clone(),
        needs: needed.difference(&provided).cloned().collect(),
        entries,
    })
}

/// A file below [`FILES_DIR`] is the guest's own filesystem (placed by `--file`), not host code: the engine reads the guest linker's local `__dl_*` hooks from its `.symtab` (native-bridge `Image::symbol`), so only its debug sections go.
pub fn keeps_symbols(rel: &str) -> bool {
    rel.strip_prefix(FILES_DIR)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn strip(tool: &Path, file: &Path, keep_symtab: bool) -> Result<()> {
    let flag = if keep_symtab {
        "--strip-debug"
    } else {
        "--strip-all"
    };
    let out = Command::new(tool)
        .arg(flag)
        .arg(file)
        .output()
        .with_context(|| format!("running {}", tool.display()))?;
    ensure!(
        out.status.success(),
        "{} {flag}: {}: {}",
        tool.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// `llvm-strip` of the build machine's LLVM, never the runtime's: a cross host's runtimes dir (its sysroot's LLVM) holds a binary of the host's ISA, which cannot run here, and `llvm-strip` reads any target.
fn strip_tool() -> Result<PathBuf> {
    let tool = Path::new(remote::LLVM_LIB_DIR)
        .parent()
        .context("the LLVM dir has no parent")?
        .join("bin/llvm-strip");
    ensure!(
        tool.is_file(),
        "{} missing: install llvm-19",
        tool.display()
    );
    Ok(tool)
}

/// A tree written by [`build`].
pub struct Built {
    /// The install root.
    pub dest: PathBuf,
    /// The unstripped ELF files, at the same relative paths.
    pub symbols: PathBuf,
    pub manifest: Manifest,
    /// arches.toml `glibc_floor` of the host row, dotted.
    pub glibc_floor: Option<String>,
    /// The runtime the tree was composed by (its build dir, LLVM dir).
    pub rt: Runtime,
}

/// Composes the user-launch runtime of `args` and writes its install tree below `<out>/dist/<host>`.
pub fn build(root: &Path, args: &Args) -> Result<Built> {
    let arches = xtask::arches::load(root)?;
    let row = xtask::arches::host(&arches, &args.host)?;
    let engines = engine_isas(&row, &args.with)?;
    let mut rt = Runtime::new(
        root,
        "dist",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "dist",
        args.verbose,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?
    .with_keystore(root)?
    .for_user_launch();
    for isa in &engines {
        rt = rt.with_foreign_engine(root, isa, "dist")?;
    }
    let mut tree = rt.tree();
    // a foreign ISA's guest is declared only with its engine component (`--with engine-<isa>`)
    tree.abis
        .retain(|a| a.isa == row.arch_name || engines.contains(&a.isa));
    let built = gate_build::ensure(root, &rt.out, &[Group::Release])?;
    let bins: Vec<(PathBuf, &str)> = PRODUCT_BINS
        .iter()
        .map(|(bin, rel)| (built.bin(bin), *rel))
        .collect();
    let mut runtimes = Vec::new();
    for (soname, file) in remote::LLVM_RUNTIMES {
        let src = rt.llvm_lib().join(file);
        let got = xtask::provided_gate::exported(&src)?.soname;
        ensure!(
            got == soname,
            "{} has SONAME `{got}`, expected `{soname}`",
            src.display()
        );
        runtimes.push((src, soname.to_owned()));
    }
    let items = plan(&tree, &bins, &runtimes)?;
    let staged: Vec<&Path> = items
        .iter()
        .map(|i| match &i.src {
            Source::File(p) | Source::Dir(p) => p.as_path(),
        })
        .collect();
    rt.refuse_test_only(&staged)?;
    let strip = strip_tool()?;
    let refuse = |p: &Path| rt.refuse_test_only(&[p]);
    let spec = Spec {
        arch: &row.name,
        isa: row.host.isa.as_deref().unwrap_or(row.arch_name),
        glibc_floor: row.host.glibc_floor.as_deref(),
        components: tree
            .components()
            .iter()
            .map(|c| c.name().to_owned())
            .collect(),
        abis: tree
            .abis
            .iter()
            .map(|a| format!("{}={}", a.abi, a.isa))
            .collect(),
        boot: tree
            .boot
            .iter()
            .map(|j| file_name(j).map(str::to_owned))
            .collect::<Result<_>>()?,
        strip: &strip,
        refuse: &refuse,
    };
    let dist = rt.out.join("dist");
    let dest = dist.join(&args.host);
    let symbols = dist.join(format!("{}.symbols", args.host));
    let manifest = write(&items, &spec, &dest, &symbols)?;
    Ok(Built {
        dest,
        symbols,
        manifest,
        glibc_floor: row.host.glibc_floor.clone(),
        rt,
    })
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let b = build(root, args)?;
    println!(
        "dist: ok {} tree {} ({} entries, glibc {}, {} host libraries needed)",
        b.dest.display(),
        b.manifest.tree_id(),
        b.manifest.entries.len(),
        b.manifest.glibc,
        b.manifest.needs.len()
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist_elf::fixture;

    /// A scratch dir removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("xtask-dist-{tag}-{}", std::process::id()));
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

    /// A strip that appends `!` and its mode (`all` or `debug`) to its file, so the test sees which files were stripped how.
    fn fake_strip(dir: &Scratch) -> PathBuf {
        let path = dir.0.join("fake-strip");
        atl_exec_fixture::write_exe(
            &path,
            "#!/bin/sh\nprintf '!%s' \"${1#--strip-}\" >> \"$2\"\n",
        );
        path
    }

    fn spec<'a>(strip: &'a Path, refuse: &'a dyn Fn(&Path) -> Result<()>) -> Spec<'a> {
        Spec {
            arch: "x86_64",
            isa: "x86_64",
            glibc_floor: None,
            components: vec!["base".into()],
            abis: vec!["x86_64=x86_64".into()],
            boot: vec!["core-oj.jar".into()],
            strip,
            refuse,
        }
    }

    fn allow(_: &Path) -> Result<()> {
        Ok(())
    }

    fn entry<'a>(m: &'a Manifest, path: &str) -> &'a Entry {
        m.entries
            .iter()
            .find(|e| e.path() == path)
            .unwrap_or_else(|| panic!("no row {path}"))
    }

    /// Every input of the table (the components named) as a file or a directory holding one file below `src`.
    fn table_tree(src: &Scratch, components: &[atl::Component]) -> Tree {
        Tree::from_sources(components, |input| {
            let path = src.0.join("in").join(input.rel());
            match input.kind() {
                Kind::File => {
                    src.put(&format!("in/{}", input.rel()), b"data");
                }
                Kind::Dir => {
                    src.put(&format!("in/{}/f", input.rel()), b"data");
                }
            }
            Some(path)
        })
        .unwrap()
    }

    #[test]
    fn a_tree_from_the_table_reads_back_through_at_root() {
        let src = Scratch::new("table");
        let mut tree = table_tree(&src, &[atl::Component::Base]);
        let jar = src.put("jars/core-oj.jar", b"jar");
        tree.boot = vec![jar];
        let kl = src.put("kb/Generic.kl", b"layout");
        tree.keyboards = vec![(kl, "/system/usr/keylayout/Generic.kl".into())];
        let font = src.put("platform/a.xml", b"<a/>");
        tree.placed = vec![(font, "/system/etc/a.xml".into())];
        tree.abis = vec![atl::Abi {
            abi: "x86_64".into(),
            isa: "x86_64".into(),
        }];
        let atl_bin = src.put("cargo/atl", b"#!");
        let launch = src.put("cargo/atl-launch", b"#!");
        let bins = vec![(atl_bin, "bin/atl"), (launch, "bin/atl-launch")];
        let items = plan(&tree, &bins, &[]).unwrap();
        let dest = src.0.join("out/dist/x86_64");
        let symbols = src.0.join("out/dist/x86_64.symbols");
        let strip = fake_strip(&src);
        write(&items, &spec(&strip, &allow), &dest, &symbols).unwrap();
        let back = Tree::at_root(&dest).unwrap();
        assert_eq!(back.components(), [atl::Component::Base]);
        assert_eq!(back.boot, [dest.join("lib/atl/boot/core-oj.jar")]);
        assert_eq!(
            back.placed,
            [(
                dest.join("share/atl/files/system/etc/a.xml"),
                "/system/etc/a.xml".to_owned()
            )]
        );
        assert_eq!(back.keyboards.len(), 1);
        assert_eq!(back.abis, tree.abis);
        // the ART library dir is the ART root's `lib64`: copied once, below the root
        assert!(dest.join("lib/atl/art/f").is_file());
        assert!(dest.join("bin/atl").is_file());
        let m = Manifest::read(&dest).unwrap();
        assert_eq!(m.arch, "x86_64");
        assert!(m.entries.iter().all(|e| !e.path().starts_with("/")));
    }

    #[test]
    fn files_links_and_the_sandbox_link_are_copied_as_the_table_says() {
        let src = Scratch::new("links");
        let root = src.0.join("art");
        src.put("art/lib64/libreal.so.1", b"real");
        src.put("elsewhere/libout.so", b"outside");
        std::fs::create_dir_all(root.join("etc/security")).unwrap();
        use std::os::unix::fs::symlink;
        // a link to a file outside the tree is resolved: the copy holds its bytes
        symlink(
            src.0.join("elsewhere/libout.so"),
            root.join("lib64/libout.so"),
        )
        .unwrap();
        // a relative link to a file is resolved too
        symlink("libreal.so.1", root.join("lib64/libreal.so")).unwrap();
        // a relative directory link inside the tree stays a link
        symlink(".", root.join("com.android.art")).unwrap();
        symlink(
            "/system/etc/security/cacerts",
            root.join("etc/security/cacerts"),
        )
        .unwrap();
        let items = [Item {
            dest: "lib/atl/art".into(),
            src: Source::Dir(root),
        }];
        let dest = src.0.join("d");
        let strip = fake_strip(&src);
        let m = write(&items, &spec(&strip, &allow), &dest, &src.0.join("s")).unwrap();
        let file = |p: &str| match entry(&m, p) {
            Entry::File { sha256, size, .. } => (sha256.clone(), *size),
            e => panic!("{e:?}"),
        };
        assert_eq!(
            file("lib/atl/art/lib64/libout.so"),
            (atl::manifest::sha256_hex(b"outside"), 7)
        );
        assert_eq!(file("lib/atl/art/lib64/libreal.so").1, 4);
        assert!(!dest.join("lib/atl/art/lib64/libout.so").is_symlink());
        assert_eq!(
            entry(&m, "lib/atl/art/com.android.art"),
            &Entry::Link {
                path: "lib/atl/art/com.android.art".into(),
                target: ".".into()
            }
        );
        assert_eq!(
            entry(&m, "lib/atl/art/etc/security/cacerts"),
            &Entry::Link {
                path: "lib/atl/art/etc/security/cacerts".into(),
                target: "/system/etc/security/cacerts".into()
            }
        );
    }

    #[test]
    fn a_link_that_leaves_the_tree_fails_naming_it() {
        let src = Scratch::new("escape");
        let root = src.0.join("art");
        std::fs::create_dir_all(root.join("lib64")).unwrap();
        std::fs::create_dir_all(src.0.join("elsewhere")).unwrap();
        use std::os::unix::fs::symlink;
        symlink(src.0.join("elsewhere"), root.join("lib64/out")).unwrap();
        let items = [Item {
            dest: "lib/atl/art".into(),
            src: Source::Dir(root.clone()),
        }];
        let strip = fake_strip(&src);
        let err = write(
            &items,
            &spec(&strip, &allow),
            &src.0.join("d"),
            &src.0.join("s"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("lib64/out") && err.contains("leaves the tree"),
            "{err}"
        );
        // a relative link out of the tree, by `..`, is the same
        std::fs::remove_file(root.join("lib64/out")).unwrap();
        symlink("../../elsewhere", root.join("lib64/out")).unwrap();
        let err = write(
            &items,
            &spec(&strip, &allow),
            &src.0.join("d"),
            &src.0.join("s"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("leaves the tree"), "{err}");
        assert!(
            !src.0.join("d").exists(),
            "a failed run leaves no tree under the real name"
        );
    }

    #[test]
    fn an_absolute_link_the_table_does_not_name_fails() {
        let src = Scratch::new("absolute");
        let root = src.0.join("art");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink("/system/etc/other", root.join("other")).unwrap();
        let items = [Item {
            dest: "lib/atl/art".into(),
            src: Source::Dir(root),
        }];
        let strip = fake_strip(&src);
        let err = write(
            &items,
            &spec(&strip, &allow),
            &src.0.join("d"),
            &src.0.join("s"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("does not exist") && err.contains("other"),
            "{err}"
        );
    }

    #[test]
    fn elf_files_are_stripped_with_symbols_kept_and_their_run_path_is_relative() {
        let src = Scratch::new("elf");
        let lib = fixture::lib(
            &["libc.so.6", "libgtk-4.so.1", "libown.so.1"],
            None,
            Some("/ws/out/build/art/lib64:/ws/out/build/lib"),
        );
        let own = fixture::lib(&["libc.so.6"], Some("libown.so.1"), None);
        let exe = src.put("b/atl-installer", &lib);
        let so = src.put("b/libown.so", &own);
        let text = src.put("b/script.sh", b"#!/bin/sh\n");
        let guest = src.put("b/linker64", &own);
        let items = [
            Item::file("share/atl/files/system/bin/x86_64/linker64", &guest),
            Item::file("lib/atl/bin/atl-installer", &exe),
            Item::file("lib/atl/art/lib64/libown.so", &so),
            Item::file("share/atl/script.sh", &text),
        ];
        let (dest, symbols) = (src.0.join("d"), src.0.join("s"));
        let strip = fake_strip(&src);
        let m = write(&items, &spec(&strip, &allow), &dest, &symbols).unwrap();
        // stripped: the fake appended its mark; the script is no ELF and untouched
        assert!(
            std::fs::read(dest.join("lib/atl/bin/atl-installer"))
                .unwrap()
                .ends_with(b"!all")
        );
        // a guest file keeps its symbol table: the engine reads the linker's hooks from it
        assert!(
            std::fs::read(dest.join("share/atl/files/system/bin/x86_64/linker64"))
                .unwrap()
                .ends_with(b"!debug")
        );
        assert!(keeps_symbols("share/atl/files/system/bin/x86_64/linker64"));
        assert!(!keeps_symbols("share/atl/files-x/a") && !keeps_symbols("lib/atl/bin/atl"));
        assert_eq!(
            std::fs::read(dest.join("share/atl/script.sh")).unwrap(),
            b"#!/bin/sh\n"
        );
        assert!(!symbols.join("share/atl/script.sh").exists());
        // the kept copy is the unstripped file with the new run path
        let kept = std::fs::read(symbols.join("lib/atl/bin/atl-installer")).unwrap();
        let f = dist_elf::facts(&kept).unwrap().unwrap();
        assert_eq!(f.runpath.unwrap().text, "$ORIGIN/../art/lib64");
        assert!(!kept.ends_with(b"!all"));
        // the manifest digests the stripped bytes
        let Entry::File { sha256, size, .. } = entry(&m, "lib/atl/bin/atl-installer") else {
            panic!()
        };
        let on_disk = std::fs::read(dest.join("lib/atl/bin/atl-installer")).unwrap();
        assert_eq!(
            (sha256.clone(), *size),
            (atl::manifest::sha256_hex(&on_disk), on_disk.len() as u64)
        );
        // libown.so.1 is the tree's own (by SONAME); the others come from the host
        assert_eq!(m.needs, ["libc.so.6", "libgtk-4.so.1"]);
    }

    #[test]
    fn the_newest_glibc_need_is_held_to_the_floor() {
        // the test binary itself is a glibc program: its newest GLIBC_ need is the tree's
        let exe = std::env::current_exe().unwrap();
        let data = std::fs::read(&exe).unwrap();
        let (newest, _) = dist_elf::facts(&data).unwrap().unwrap().glibc.unwrap();
        let src = Scratch::new("glibc");
        let items = [Item::file("bin/tool", &exe)];
        let strip = fake_strip(&src);
        let mut s = spec(&strip, &allow);
        let m = write(&items, &s, &src.0.join("d"), &src.0.join("s")).unwrap();
        assert_eq!(m.glibc, xtask::isa_gate::dotted(&newest));
        // a floor one minor version below fails naming the file
        let mut below = newest.clone();
        below[1] -= 1;
        let floor = xtask::isa_gate::dotted(&below);
        s.glibc_floor = Some(&floor);
        let err = write(&items, &s, &src.0.join("d2"), &src.0.join("s2"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("bin/tool") && err.contains("above glibc_floor"),
            "{err}"
        );
        // the floor itself passes
        let at = xtask::isa_gate::dotted(&newest);
        s.glibc_floor = Some(&at);
        write(&items, &s, &src.0.join("d3"), &src.0.join("s3")).unwrap();
    }

    #[test]
    fn a_test_only_source_is_refused() {
        let src = Scratch::new("testonly");
        let bad = src.put("device/probe/probe", b"x");
        let items = [Item::file("bin/probe", &bad)];
        let strip = fake_strip(&src);
        let refuse = |p: &Path| -> Result<()> {
            ensure!(
                !p.ends_with("device/probe/probe"),
                "{}: a test-only output",
                p.display()
            );
            Ok(())
        };
        let err = write(
            &items,
            &spec(&strip, &refuse),
            &src.0.join("d"),
            &src.0.join("s"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("a test-only output"), "{err}");
    }

    #[test]
    fn two_sources_for_one_path_fail_and_a_foreign_dir_is_not_replaced() {
        let src = Scratch::new("clash");
        let a = src.put("a/x", b"1");
        let b = src.put("b/x", b"2");
        let strip = fake_strip(&src);
        let items = [Item::file("bin/x", &a), Item::file("bin/x", &b)];
        let err = write(
            &items,
            &spec(&strip, &allow),
            &src.0.join("d"),
            &src.0.join("s"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("two sources"), "{err}");
        // a directory that is no install tree stays
        let mine = src.0.join("mine");
        src.put("mine/notes", b"keep");
        let err = write(&items[..1], &spec(&strip, &allow), &mine, &src.0.join("s"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no install tree"), "{err}");
        assert!(mine.join("notes").is_file());
    }

    #[test]
    fn a_second_write_replaces_the_first() {
        let src = Scratch::new("again");
        let a = src.put("a/x", b"1");
        let strip = fake_strip(&src);
        let (dest, symbols) = (src.0.join("d"), src.0.join("s"));
        let first = write(
            &[Item::file("bin/x", &a), Item::file("bin/gone", &a)],
            &spec(&strip, &allow),
            &dest,
            &symbols,
        )
        .unwrap();
        let second = write(
            &[Item::file("bin/x", &a)],
            &spec(&strip, &allow),
            &dest,
            &symbols,
        )
        .unwrap();
        assert_ne!(first.tree_id(), second.tree_id());
        assert!(!dest.join("bin/gone").exists());
        assert!(!sibling(&dest, PARTIAL).exists());
    }

    /// The foreign ISAs `--with <names>` selects on host `host` of the repo's arches.toml.
    fn engines(host: &str, names: &[&str]) -> Result<Vec<String>> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root");
        let arches = xtask::arches::load(root).unwrap();
        let row = xtask::arches::host(&arches, host).unwrap();
        let with = With {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        };
        engine_isas(&row, &with)
    }

    #[test]
    fn with_names_the_engines_of_the_rows_native_bridge_once_each() {
        assert_eq!(engines("riscv64", &[]).unwrap(), Vec::<String>::new());
        assert_eq!(engines("riscv64", &["engine-arm64"]).unwrap(), ["arm64"]);
        assert_eq!(engines("riscv64-gc", &["engine-arm64"]).unwrap(), ["arm64"]);
        assert_eq!(
            engines("x86_64", &["engine-arm", "engine-arm64", "engine-arm"]).unwrap(),
            ["arm", "arm64"]
        );
    }

    #[test]
    fn a_component_the_row_does_not_have_is_named_with_the_known_ones() {
        let err = engines("riscv64", &["engine-arm"]).unwrap_err().to_string();
        assert!(
            err.contains(
                "--with engine-arm: host `riscv64` has no such component (known: engine-arm64)"
            ),
            "{err}"
        );
        // the isa without its component prefix, and a name of no component at all
        assert!(engines("riscv64", &["arm64"]).is_err());
        assert!(engines("riscv64", &["gapps"]).is_err());
        let err = engines("arm64", &["engine-arm64"]).unwrap_err().to_string();
        assert!(err.contains("(known: none)"), "{err}");
    }
}
