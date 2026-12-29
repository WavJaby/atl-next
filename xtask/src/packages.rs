// SPDX-License-Identifier: AGPL-3.0-or-later
//! Workspace packages built after the converter (`xtask native`, `xtask test native-load`): a package naming converter modules in its Cargo.toml (`[package.metadata.atl] converter`, graph.json module directories) is built with its feature `converter` once the build's graph.json `artifacts` hold every one of them; its build script links them from `$ATL_NATIVE_OUT` (atl-bridgegen converter.rs).
//! `[package.metadata.atl.aidl]` asks for an AIDL crate: `include_dirs` (tree-relative import roots), `types` (qualified AIDL names compiled with their import closure), optional `parcelables` (a workspace package with `rust_library`: the crate giving unstructured parcelables and Java-only builtins their Rust types).
//! The converter defines an unstable aidl_interface `<package>-stubs` over them (bp2ninja `-aidl-crates`, aidlcrates.go; a missing dir or type = converter error), every `xtask native` adds its `-rust` rlib and the package's other modules to the goals, and the package links `device/<package>-stubs-rust` (crate `<package>_stubs`) like a `converter` module.
//! `[package.metadata.atl.rust_library]` (`rustlibs`, optional `aconfig`) makes the converter build the package's `src/lib.rs` as rust_library `lib<crate>` with those rustlibs and the package's edition (Soong's `additional_rustlibs` crate of an aidl_interface), the flag dumps of the `aconfig` declarations in its OUT_DIR, and our lints (`lint_flags`, through clippy-driver, never capped); cargo builds it only as an empty library (`#![cfg(...)]`-gated), so it needs no feature. Only an aidl crate's `parcelables` reaches it.
//! The build is the converter's way of linking: cargo's linker is graph.json `link_driver` (rlib link arguments are its arguments), `panic = "abort"` as the converter's device crates (a crate of the other strategy fails the link), release, `target_dir(out)` (a no-op when current).
//! Then clippy, warnings denied, on the same packages and feature: `xtask check` lints without it, so this is where the converter-linked code is linted. `xtask check` step converter-packages runs that clippy plus the packages' unit tests (`check`) against an existing out dir: step test runs without the feature too.
//! Checked after: each executable's DT_NEEDED starts with the package's shared modules in the order named. libsigchain leading the launcher's is what makes ld.so's breadth-first global lookup find its `sigaction` / `signal` before libc's for every library loaded later, as for the converter's dalvikvm.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::unit_use::{self, Echo, Units};
use crate::{arches, provided_gate};

/// The package feature that links converter modules (atl-bridgegen converter.rs `FEATURE`).
const FEATURE: &str = "converter";
/// The environment variable naming the converter's build directory (atl-bridgegen converter.rs `NATIVE_OUT`).
const NATIVE_OUT: &str = "ATL_NATIVE_OUT";
/// Response file in the cargo target dir holding the stage's `-rpath-link` list (`Selection::cargo`).
const RPATH_LINK_FILE: &str = "rpath-link.rsp";
/// Deliberate break: set -> the list goes back into rustflags, so a device-set change must grow a new unit group.
const FLAGS_BREAK: &str = "ATL_CARGO_FLAGS_BREAK";

/// The suffix of a package's AIDL crate interface (`<package>-stubs`; atl-bridgegen converter.rs `AIDL_SUFFIX`): its crate `<package>_stubs` cannot clash with the package's own.
const AIDL_SUFFIX: &str = "-stubs";

/// The converter's aidl_interface name for `package`'s `[package.metadata.atl] aidl` sources (bp2ninja aidlcrates.go); its rlib is `device/<name>-rust`.
fn aidl_interface(package: &str) -> String {
    format!("{package}{AIDL_SUFFIX}")
}

/// A workspace package naming converter modules.
#[derive(Debug, PartialEq)]
pub struct Package {
    pub name: String,
    /// the converter modules it links: `converter`, then its AIDL crate's rlib when it has `aidl`
    pub modules: Vec<String>,
    /// `[package.metadata.atl.aidl]`: its AIDL crate
    pub aidl: Option<AidlSpec>,
    /// its executables (cargo bin targets)
    pub bins: Vec<String>,
    /// `[package.metadata.atl] install_cdylib = true`: its cdylib target's name, installed into `<out>/crates/<package>/lib`, the runtime library path ([`build`]). Other cdylibs (test fixtures) stay in cargo's dir
    pub cdylib: Option<String>,
    /// `[package.metadata.atl] bin_needed`: the converter modules its executables' DT_NEEDED starts with, when not all of them (a loader whose library links the rest: atl-app-launcher); each must be in `modules`
    pub bin_needed: Option<Vec<String>>,
}

/// `[package.metadata.atl.aidl]`.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AidlSpec {
    pub include_dirs: Vec<String>,
    pub types: Vec<String>,
    /// the workspace package (with `rust_library`) giving parcelables their Rust types
    #[serde(default)]
    pub parcelables: Option<String>,
    /// the aidl patch's `--rust_reply_hook`: a function path and the workspace package (with `rust_library`, no rustlibs) defining it
    #[serde(default)]
    pub reply_hook: Option<ReplyHookSpec>,
}

/// `[package.metadata.atl.aidl] reply_hook`.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyHookSpec {
    pub package: String,
    pub path: String,
}

/// A reply hook as bp2ninja `-aidl-crates` takes it (aidlcrates.go AidlReplyHook).
#[derive(Debug, PartialEq, serde::Serialize)]
pub struct ReplyHook {
    pub path: String,
    pub module: String,
    #[serde(rename = "crate")]
    pub crate_name: String,
    pub dir: PathBuf,
    pub edition: String,
    pub lints: Vec<String>,
}

/// A package with `[package.metadata.atl] rust_library`, as bp2ninja `-aidl-crates` takes it (aidlcrates.go AidlParcelables).
#[derive(Debug, PartialEq, Clone, serde::Serialize)]
pub struct RustLibrary {
    #[serde(skip)]
    pub package: String,
    pub module: String,
    #[serde(rename = "crate")]
    pub crate_name: String,
    pub dir: PathBuf,
    pub edition: String,
    pub rustlibs: Vec<String>,
    /// aconfig_declarations whose flag dumps go into its OUT_DIR
    pub aconfig: Vec<String>,
    /// lint flags: `-D warnings` and the workspace's `[workspace.lints]` (`lint_flags`), as cargo would apply them
    pub lints: Vec<String>,
}

/// `[package.metadata.atl.rust_library]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustLibrarySpec {
    rustlibs: Vec<String>,
    #[serde(default)]
    aconfig: Vec<String>,
}

/// One bp2ninja `-aidl-crates` entry (aidlcrates.go AidlCrate).
#[derive(Debug, PartialEq, serde::Serialize)]
pub struct AidlCrate {
    pub include_dirs: Vec<String>,
    pub types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parcelables: Option<RustLibrary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_hook: Option<ReplyHook>,
}

/// What `cargo metadata --no-deps` says of a package (the fields read here).
#[derive(Deserialize)]
struct MetaPackage {
    name: String,
    features: BTreeMap<String, serde_json::Value>,
    metadata: Option<serde_json::Value>,
    targets: Vec<MetaTarget>,
    #[serde(default)]
    edition: String,
    #[serde(default)]
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct MetaTarget {
    name: String,
    kind: Vec<String>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<MetaPackage>,
}

/// The packages naming converter modules in `cargo metadata` output; one naming them without a `converter` feature is refused (nothing would ever link them).
fn parse_packages(json: &str) -> Result<Vec<Package>> {
    let meta: Metadata = serde_json::from_str(json).context("parsing cargo metadata")?;
    let mut out = Vec::new();
    for p in meta.packages {
        let Some(list) = p
            .metadata
            .as_ref()
            .and_then(|m| m.get("atl"))
            .and_then(|a| a.get(FEATURE))
        else {
            continue;
        };
        let mut modules: Vec<String> = serde_json::from_value(list.clone()).with_context(|| {
            format!(
                "{}: [package.metadata.atl] converter is not a list of strings",
                p.name
            )
        })?;
        ensure!(
            !modules.is_empty(),
            "{}: [package.metadata.atl] converter is empty",
            p.name
        );
        let aidl: Option<AidlSpec> = match p.metadata.as_ref().and_then(|m| m["atl"].get("aidl")) {
            None => None,
            Some(table) => {
                let aidl: AidlSpec = serde_json::from_value(table.clone()).with_context(|| {
                    format!(
                        "{}: [package.metadata.atl.aidl] is not {{ include_dirs, types, parcelables? }}",
                        p.name
                    )
                })?;
                ensure!(
                    !aidl.include_dirs.is_empty() && !aidl.types.is_empty(),
                    "{}: [package.metadata.atl.aidl] include_dirs and types must not be empty",
                    p.name
                );
                modules.push(format!("device/{}-rust", aidl_interface(&p.name)));
                Some(aidl)
            }
        };
        ensure!(
            p.features.contains_key(FEATURE),
            "{}: names converter modules but has no feature `{FEATURE}` to link them under",
            p.name
        );
        let bin_needed: Option<Vec<String>> = match p
            .metadata
            .as_ref()
            .and_then(|m| m["atl"].get("bin_needed"))
        {
            None => None,
            Some(v) => {
                let list: Vec<String> = serde_json::from_value(v.clone()).with_context(|| {
                    format!(
                        "{}: [package.metadata.atl] bin_needed is not a list of strings",
                        p.name
                    )
                })?;
                if let Some(m) = list.iter().find(|m| !modules.contains(m)) {
                    anyhow::bail!(
                        "{}: [package.metadata.atl] bin_needed names {m}, not in its converter list",
                        p.name
                    );
                }
                Some(list)
            }
        };
        let install = p
            .metadata
            .as_ref()
            .and_then(|m| m["atl"].get("install_cdylib"))
            .is_some_and(|v| v.as_bool() == Some(true));
        let cdylib = if install {
            Some(
                p.targets
                    .iter()
                    .find(|t| t.kind.iter().any(|k| k == "cdylib"))
                    .map(|t| t.name.clone())
                    .with_context(|| {
                        format!(
                            "{}: [package.metadata.atl] install_cdylib without a cdylib target",
                            p.name
                        )
                    })?,
            )
        } else {
            None
        };
        let bins = p
            .targets
            .into_iter()
            .filter(|t| t.kind.iter().any(|k| k == "bin"))
            .map(|t| t.name)
            .collect();
        out.push(Package {
            name: p.name,
            modules,
            aidl,
            bins,
            cdylib,
            bin_needed,
        });
    }
    Ok(out)
}

/// rustc / clippy-driver flags of the workspace's lints: `-D warnings` (xtask native's clippy denies them too), then each `[workspace.lints.<tool>]` entry by its level (`deny` -> `-D tool::name`; rustc's own without a prefix).
fn lint_flags(workspace_toml: &str) -> Result<Vec<String>> {
    let t: toml::Table =
        toml::from_str(workspace_toml).context("parsing the workspace Cargo.toml")?;
    let mut out = vec!["-D".to_owned(), "warnings".to_owned()];
    let Some(lints) = t
        .get("workspace")
        .and_then(|w| w.get("lints"))
        .and_then(|l| l.as_table())
    else {
        return Ok(out);
    };
    for (tool, table) in lints {
        for (name, level) in table
            .as_table()
            .context("[workspace.lints.<tool>] is a table")?
        {
            let level = level
                .as_str()
                .or_else(|| level.get("level").and_then(|l| l.as_str()))
                .with_context(|| format!("[workspace.lints.{tool}] {name}: no level"))?;
            let flag = match level {
                "forbid" => "-F",
                "deny" => "-D",
                "warn" => "-W",
                "allow" => "-A",
                other => anyhow::bail!("[workspace.lints.{tool}] {name}: level {other}"),
            };
            let lint = if tool == "rust" {
                name.clone()
            } else {
                format!("{tool}::{name}")
            };
            out.extend([flag.to_owned(), lint]);
        }
    }
    Ok(out)
}

/// The packages with `[package.metadata.atl.rust_library]` (rustlibs may be empty: a reply hook crate), each compiled with `lints`; one without a lib target is refused.
fn parse_rust_libraries(json: &str, lints: &[String]) -> Result<Vec<RustLibrary>> {
    let meta: Metadata = serde_json::from_str(json).context("parsing cargo metadata")?;
    let mut out = Vec::new();
    for p in meta.packages {
        let Some(list) = p
            .metadata
            .as_ref()
            .and_then(|m| m.get("atl"))
            .and_then(|a| a.get("rust_library"))
        else {
            continue;
        };
        let spec: RustLibrarySpec = serde_json::from_value(list.clone()).with_context(|| {
            format!(
                "{}: [package.metadata.atl.rust_library] is not {{ rustlibs, aconfig? }}",
                p.name
            )
        })?;
        let lib = p
            .targets
            .iter()
            .find(|t| t.kind.iter().any(|k| k == "lib"))
            .with_context(|| format!("{}: rust_library but no lib target", p.name))?;
        out.push(RustLibrary {
            module: format!("lib{}", lib.name),
            crate_name: lib.name.clone(),
            dir: p
                .manifest_path
                .parent()
                .context("manifest path has a dir")?
                .to_path_buf(),
            edition: p.edition,
            rustlibs: spec.rustlibs,
            aconfig: spec.aconfig,
            lints: lints.to_vec(),
            package: p.name,
        });
    }
    Ok(out)
}

/// The packages' AIDL crates as bp2ninja `-aidl-crates` takes them (interface name -> crate), and converter goals: their rlibs and the package's other modules, added to every build, so a package with `aidl` links whatever the goals
/// (a stable HAL interface's own `-V<n>-rust` backend is such a module: no goal of the stubs' closure reaches it).
/// A `parcelables` naming no package with `rust_library` is refused.
pub fn aidl_crates(
    packages: &[Package],
    libraries: &[RustLibrary],
) -> Result<(BTreeMap<String, AidlCrate>, Vec<String>)> {
    let mut crates = BTreeMap::new();
    let mut goals: Vec<String> = Vec::new();
    for p in packages {
        // every converter module a package names is a goal of every build, AIDL package or not: the package links it, and the graph.json the gates and `xtask check` read holds it
        for m in &p.modules {
            let goal = m.strip_prefix("device/").unwrap_or(m);
            if !goals.iter().any(|g| g == goal) {
                goals.push(goal.to_owned());
            }
        }
        let Some(a) = &p.aidl else { continue };
        let parcelables = match &a.parcelables {
            None => None,
            Some(name) => Some(
                libraries
                    .iter()
                    .find(|l| &l.package == name)
                    .with_context(|| {
                        format!(
                            "{}: aidl.parcelables {name} is no package with [package.metadata.atl] rust_library",
                            p.name
                        )
                    })?
                    .clone(),
            ),
        };
        let reply_hook = match &a.reply_hook {
            None => None,
            Some(h) => {
                let l = libraries
                    .iter()
                    .find(|l| l.package == h.package)
                    .with_context(|| {
                        format!(
                            "{}: aidl.reply_hook {} is no package with [package.metadata.atl] rust_library",
                            p.name, h.package
                        )
                    })?;
                ensure!(
                    l.rustlibs.is_empty() && l.aconfig.is_empty(),
                    "{}: aidl.reply_hook {} has rustlibs or aconfig; the hook crate is a leaf every aidl crate links",
                    p.name,
                    h.package
                );
                Some(ReplyHook {
                    path: h.path.clone(),
                    module: l.module.clone(),
                    crate_name: l.crate_name.clone(),
                    dir: l.dir.clone(),
                    edition: l.edition.clone(),
                    lints: l.lints.clone(),
                })
            }
        };
        crates.insert(
            aidl_interface(&p.name),
            AidlCrate {
                include_dirs: a.include_dirs.clone(),
                types: a.types.clone(),
                parcelables,
                reply_hook,
            },
        );
    }
    Ok((crates, goals))
}

/// `cargo metadata --no-deps` of checkout `root`.
pub(crate) fn workspace_metadata(root: &Path) -> Result<String> {
    let mut cmd = crate::cargo_command();
    cmd.current_dir(root)
        .args(["metadata", "--no-deps", "--format-version", "1", "--locked"]);
    let out =
        unit_use::run(&mut cmd, Units::Plain, Echo::Nothing).context("running cargo metadata")?;
    ensure!(
        out.status.success(),
        "cargo metadata failed: {}",
        out.stderr
    );
    Ok(out.stdout)
}

/// The workspace packages of checkout `root` naming converter modules.
pub fn workspace_packages(root: &Path) -> Result<Vec<Package>> {
    parse_packages(&workspace_metadata(root)?)
}

/// The AIDL crates of checkout `root`'s packages and their goals (`aidl_crates`), their dirs at the fixed checkout path the converted graph names (`out::canonical`).
pub fn workspace_aidl_crates(root: &Path) -> Result<(BTreeMap<String, AidlCrate>, Vec<String>)> {
    let json = workspace_metadata(root)?;
    let toml_path = root.join("Cargo.toml");
    let lints = lint_flags(
        &std::fs::read_to_string(&toml_path)
            .with_context(|| format!("reading {}", toml_path.display()))?,
    )?;
    let mut libraries = parse_rust_libraries(&json, &lints)?;
    for l in &mut libraries {
        l.dir = crate::out::canonical(&l.dir);
    }
    aidl_crates(&parse_packages(&json)?, &libraries)
}

/// The cargo target dir of the converter's builds (`Selection::cargo`), read back by parcel.rs, compositor.rs.
/// Not `<out>/cargo`: the link driver (`--config target.<triple>.linker`) is checked per unit (`ConfigSettingsChanged`) but is not in the unit hash, so a plain build sharing the dir overwrites the other's fingerprints and every alternation recompiles (measured: 26-38 units per run).
pub fn target_dir(out: &Path) -> PathBuf {
    out.join(TARGET_DIR)
}

/// [`target_dir`]'s name under the out dir (out_prune's roots).
pub const TARGET_DIR: &str = "cargo-converter";
/// [`test_target_dir`]'s name under the out dir (out_prune's roots).
pub const TEST_TARGET_DIR: &str = "cargo-converter-test";
/// [`lint_target_dir`]'s name under the out dir (out_prune's roots).
pub const LINT_TARGET_DIR: &str = "cargo-converter-lint";
/// The cargo target dir of [`bin_with_breaks`] (out_prune's roots): apart from [`target_dir`], whose `release/` executables are the shipped ones a faulted build would overwrite.
pub const FAULT_TARGET_DIR: &str = "cargo-converter-fault";

/// The cargo target dir of the converter packages' clippy (`Selection::lint`), apart from [`target_dir`]: clippy's workspace wrapper changes no unit hash, so in one dir `xtask native`'s build and `xtask check`'s lint
/// rebuilt each other's build scripts and every lib behind them (measured: 36 units in native, 20 in check, on every native -> check alternation of an unchanged tree).
fn lint_target_dir(out: &Path) -> PathBuf {
    out.join(LINT_TARGET_DIR)
}

/// The cargo target dir of the converter packages' unit tests (`Selection::test`), apart from [`target_dir`]: the test build runs under `RUSTC_BOOTSTRAP=1`, which proc-macro2's build script probes
/// (`rerun-if-env-changed`), turning on its nightly cfgs; that changes no unit hash, so in one shared dir clippy and test rebuilt each other's whole proc-macro tree every `xtask check`
/// (measured: 64 then 128 units recompiled on an unchanged build dir, 53 s then 86 s).
fn test_target_dir(out: &Path) -> PathBuf {
    out.join(TEST_TARGET_DIR)
}

/// graph.json, the fields read here (bp2ninja graph.go).
#[derive(Deserialize)]
struct Graph {
    link_driver: String,
    artifacts: BTreeMap<String, Artifact>,
}

#[derive(Deserialize)]
struct Artifact {
    kind: String,
    out: PathBuf,
}

/// The packages whose modules `graph` holds, and for each other one the first module it lacks.
fn select<'a>(
    packages: &'a [Package],
    graph: &Graph,
) -> (Vec<&'a Package>, Vec<(&'a Package, &'a str)>) {
    let mut built = Vec::new();
    let mut skipped = Vec::new();
    for p in packages {
        match p
            .modules
            .iter()
            .find(|m| !graph.artifacts.contains_key(m.as_str()))
        {
            None => built.push(p),
            Some(m) => skipped.push((p, m.as_str())),
        }
    }
    (built, skipped)
}

/// The sonames DT_NEEDED of `package`'s executables must start with: its shared modules' file names (of `bin_needed` when given), in the order named. A module linked by path (not `lib<name>.so`, atl-bridgegen converter.rs) is a link argument, after std's libraries: it leads nothing.
fn leading_needed(package: &Package, graph: &Graph) -> Result<Vec<String>> {
    package
        .bin_needed
        .as_ref()
        .unwrap_or(&package.modules)
        .iter()
        .filter_map(|m| graph.artifacts.get(m).filter(|a| a.kind == "shared"))
        .map(|a| {
            a.out
                .file_name()
                .and_then(|f| f.to_str())
                .map(str::to_owned)
                .with_context(|| format!("{}: no file name", a.out.display()))
        })
        .filter(|name| name.as_ref().map_or(true, |n| n.starts_with("lib")))
        .collect()
}

/// `needed` (DT_NEEDED in order) starts with the entries of `leading` the link kept, in order. Under rustc's `--as-needed` lld keeps only a module the link references (ld.bfd also counts an earlier library's references): a dropped one still loads through the library that needs it,
/// and an interposer stays, since it resolves the references (libsigchain's sigaction before libc's). Stable rustc has no positional `--no-as-needed` (the `as-needed` modifier and `-l link-arg` are nightly).
fn check_needed(bin: &Path, needed: &[String], leading: &[String]) -> Result<()> {
    let kept: Vec<&String> = leading.iter().filter(|m| needed.contains(m)).collect();
    ensure!(
        needed.iter().take(kept.len()).eq(kept.iter().copied()),
        "{}: DT_NEEDED {needed:?} does not start with {kept:?} (of {leading:?})",
        bin.display()
    );
    Ok(())
}

/// One package built: its executables.
pub struct Built {
    pub package: String,
    pub bins: Vec<PathBuf>,
}

/// The converter packages of `out`'s graph.json, and the cargo invocation that builds and lints them: one shape for `build` and `lint`, so clippy sees the code as built (feature on, the converter's rlibs found).
struct Selection<'a> {
    root: &'a Path,
    out: &'a Path,
    /// cargo's target dir of `build` ([`target_dir`]), the one `xtask native` builds in; `lint` and `test` have their own
    target: PathBuf,
    graph: Graph,
    selected: Vec<&'a Package>,
    /// each package the graph lacks a module of, with that module
    skipped: Vec<(&'a Package, &'a str)>,
    /// the Rust target triple of the out dir's host (cargo's linker config key): the build machine's, or a cross host's (native.rs `cross_host_of`)
    triple: String,
    /// a cross host's cargo target (cross.rs): `--target` and its rustflags (ISA features, sysroot); None on the build machine
    cross: Option<crate::cross::CargoTarget>,
}

impl<'a> Selection<'a> {
    fn new(root: &'a Path, out: &'a Path, packages: &'a [Package]) -> Result<Self> {
        let graph_file = out.join("graph.json");
        let graph: Graph = serde_json::from_str(
            &std::fs::read_to_string(&graph_file)
                .with_context(|| format!("reading {}", graph_file.display()))?,
        )
        .with_context(|| format!("parsing {}", graph_file.display()))?;
        let (selected, skipped) = select(packages, &graph);
        let arches = arches::load(root)?;
        let (_, machine) = arches::build_machine(root, &arches)?;
        let cross = crate::native::cross_host_of(root, out)?
            .map(|host| crate::cross::cargo_target(root, &host))
            .transpose()?;
        let triple = match &cross {
            Some(c) => c.triple.clone(),
            None => machine
                .host
                .as_ref()
                .context("the build machine's row is a [host] row")?
                .rust
                .clone(),
        };
        Ok(Self {
            root,
            out,
            target: target_dir(out),
            graph,
            selected,
            skipped,
            triple,
            cross,
        })
    }

    /// cargo's output dir of a `--release` build in `target`: `<target>/<triple>/release` for a cross host.
    fn release(&self, target: &Path) -> PathBuf {
        match &self.cross {
            Some(c) => target.join(&c.triple).join("release"),
            None => target.join("release"),
        }
    }

    fn names(&self) -> String {
        self.selected
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// cargo `sub` on the selected packages
    /// Links resolve the needs of converter libraries through the stage's dirs (crate::stage_env::lib_env) as `-rpath-link`, link time only: those libraries carry no runpath (runpath_gate), and ld.bfd, unlike the converter's lld, wants every needed library's own needs found.
    /// One global flag, not per-module build-script lines: `rustc-link-arg` reaches only its own package's links, never a dependent's.
    /// The list goes through a response file the link driver expands: rustflags enter every unit's hash, so the list itself in them kept a whole new unit tree per device set.
    /// cargo does not track the file, on purpose: -rpath-link only resolves needs at link time, nothing of it reaches the output, and a changed linked module reruns the build script (`link_lines`), so that relink reads the list written here.
    fn cargo(&self, sub: &str, target: &Path) -> Result<std::process::Command> {
        let stage = crate::stage_env::lib_env(self.out)?
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>()
            .join(":");
        let rpath_link = format!("-Wl,-rpath-link,{stage}");
        let rsp = target.join(RPATH_LINK_FILE);
        std::fs::create_dir_all(target).with_context(|| target.display().to_string())?;
        std::fs::write(&rsp, &rpath_link).with_context(|| rsp.display().to_string())?;
        let link_arg = if std::env::var_os(FLAGS_BREAK).is_some() {
            rpath_link
        } else {
            format!("@{}", rsp.display())
        };
        let mut cmd = crate::cargo_command();
        cmd.current_dir(self.root)
            .args([sub, "--release", "--locked"])
            .arg("--target-dir")
            .arg(target);
        for p in &self.selected {
            cmd.args([
                "-p",
                &p.name,
                "--features",
                &format!("{}/{FEATURE}", p.name),
            ]);
        }
        // a cross host's flags (cross.rs `rustflags`: ISA features, link target, sysroot) lead; one --config array, as an env RUSTFLAGS beside it would merge by cargo's precedence rules
        let mut flags: Vec<String> = match &self.cross {
            Some(c) => {
                cmd.args(["--target", &c.triple])
                    .envs(c.cc_env.iter().cloned());
                c.rustflags.clone()
            }
            None => Vec::new(),
        };
        flags.push(format!("-Clink-arg={link_arg}"));
        // the target's rustflags replace CARGO_BUILD_RUSTFLAGS, so the maps ride in this array; the env gives build scripts' C compiles theirs
        flags.extend(crate::path_maps::rust_flags(self.root)?);
        crate::path_maps::apply(&mut cmd, self.root)?;
        cmd.args(["--config", "profile.release.panic=\"abort\""])
            .args([
                "--config",
                &format!("target.{}.linker={:?}", self.triple, self.graph.link_driver),
            ])
            .args([
                "--config",
                &format!("target.{}.rustflags={flags:?}", self.triple),
            ])
            .env(NATIVE_OUT, self.out);
        Ok(cmd)
    }

    /// The code behind feature `converter` is linted where it is built (`xtask check` step clippy runs without the feature).
    fn lint(&self) -> Result<()> {
        let status = crate::unit_use::status(
            self.cargo("clippy", &lint_target_dir(self.out))?
                .args(["--lib", "--bins", "--", "-D", "warnings"]),
        )
        .context("running cargo clippy (converter packages)")?;
        ensure!(status.success(), "clippy on {} failed", self.names());
        Ok(())
    }

    /// Unit tests with feature `converter` on: `xtask check` step test runs without it, so `#[cfg(test)]` code in converter-gated modules (atl-services `package`, ...) runs only here.
    /// Same flags as `build`, its own target dir ([`test_target_dir`]). The converter's rlibs are device crates, built panic=abort, and stable libtest links only unwinding crates, so tests run with
    /// `-Z panic-abort-tests` as Soong builds device rust tests (build/soong/rust/test.go `compilerFlags`, under its global RUSTC_BOOTSTRAP). The bootstrap is set for this test build only:
    /// `build` and the clippy steps stay on stable, so an unstable feature in our code still fails there.
    /// Test binaries run in the stage's library environment (crate::stage_env::lib_env), as every runtime process: converter device libraries carry no runpath (runpath_gate), so their own needs are found only there.
    fn test(&self) -> Result<()> {
        let status = crate::unit_use::status(
            self.cargo("test", &test_target_dir(self.out))?
                .args(["-Z", "panic-abort-tests", "--lib", "--bins"])
                .env("RUSTC_BOOTSTRAP", "1")
                .envs(crate::stage_env::lib_env(self.out)?),
        )
        .context("running cargo test (converter packages)")?;
        ensure!(status.success(), "tests of {} failed", self.names());
        Ok(())
    }
}

/// Builds every package of `root` whose converter modules `out`'s graph.json holds (printing the others with the module they lack) and checks their executables; what was built.
pub fn build(root: &Path, out: &Path) -> Result<Vec<Built>> {
    // a gate row's converter products are the prebuild's (prebuilt.rs): a build here would be a cargo call inside a row
    ensure!(
        crate::prebuilt::installed().is_none(),
        "converter build inside a gate row: check's prebuild builds it (gate_build.rs `Group::Converter`)"
    );
    let packages = crate::timing::phase("packages::metadata", || workspace_packages(root))?;
    let sel = crate::timing::phase("packages::select", || Selection::new(root, out, &packages))?;
    for (p, m) in &sel.skipped {
        println!(
            "native: package {} not built: the goals' closure lacks {m}",
            p.name
        );
    }
    if sel.selected.is_empty() {
        return Ok(Vec::new());
    }
    let status = crate::timing::phase("packages::cargo build", || {
        crate::unit_use::status(&mut sel.cargo("build", &sel.target)?)
            .context("running cargo build (converter packages)")
    })?;
    ensure!(status.success(), "building {} failed", sel.names());
    crate::timing::phase("packages::clippy", || sel.lint())?;
    let mut built = Vec::new();
    for p in sel.selected.iter().copied() {
        let leading = leading_needed(p, &sel.graph)?;
        let mut bins = Vec::new();
        for b in &p.bins {
            let bin = sel.release(&sel.target).join(b);
            check_needed(&bin, &provided_gate::needed(&bin)?, &leading)?;
            bins.push(bin);
        }
        if let Some(lib) = &p.cdylib {
            install_cdylib(&sel.release(&sel.target), sel.out, &p.name, lib)?;
        }
        built.push(Built {
            package: p.name.clone(),
            bins,
        });
    }
    Ok(built)
}

/// Copies cdylib `lib<lib>.so` of `package` from cargo's `release` dir to `<out>/crates/<package>/lib`, the dir every runtime library path holds (host_art `stage_art`, stage_env `lib_env`): a loader `dlopen`s it by name as Android's linker finds a library.
/// A copy, not a link: the runpath gate and the stage read it there, and cargo rewrites its own output in place.
/// Copied to a per-process tmp, then renamed: running app processes map this file (check's parallel gates rebuild packages while other gates' apps run), and an in-place copy changed
/// its pages under them (system_server SIGSEGV in `create_vm` at a garbage address).
fn install_cdylib(release: &Path, out: &Path, package: &str, lib: &str) -> Result<PathBuf> {
    let file = format!("lib{lib}.so");
    let dir = out.join("crates").join(package).join("lib");
    std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    let to = dir.join(&file);
    let tmp = dir.join(format!(".{file}.{}.tmp", std::process::id()));
    std::fs::copy(release.join(&file), &tmp)
        .with_context(|| format!("installing {} to {}", file, tmp.display()))?;
    std::fs::rename(&tmp, &to).with_context(|| format!("installing {}", to.display()))?;
    Ok(to)
}

/// `xtask check` step converter-packages: clippy (as `build` lints them) then unit tests on the converter packages of `out`'s graph.json. Returns the packages it could not check, each with the
/// module the graph lacks (a build dir behind the checkout): the converter feature links converter outputs, so without them nothing compiles those modules, and `check` names
/// the step skipped rather than reporting it passed.
pub fn check(root: &Path, out: &Path) -> Result<Vec<String>> {
    let packages = workspace_packages(root)?;
    let sel = Selection::new(root, out, &packages)?;
    let unlinted = sel
        .skipped
        .iter()
        .map(|(p, m)| format!("{} (the graph lacks {m})", p.name))
        .collect();
    if !sel.selected.is_empty() {
        sel.lint()?;
        sel.test()?;
    }
    Ok(unlinted)
}

/// Executable `bin` of `package`, built as `build` builds it; fails when the graph lacks the package's modules.
pub fn bin(root: &Path, out: &Path, package: &str, bin: &str) -> Result<PathBuf> {
    if let Some(path) = crate::prebuilt::lookup(&format!("converter/{package}/{bin}"))? {
        return Ok(path);
    }
    crate::timing::phase("packages::bin", || build(root, out))?
        .into_iter()
        .find(|b| b.package == package)
        .with_context(|| {
            format!(
                "{package} not built: its converter modules are not in {}",
                out.display()
            )
        })?
        .bins
        .into_iter()
        .find(|b| b.file_name().is_some_and(|f| f == bin))
        .with_context(|| format!("{package} has no executable {bin}"))
}

/// `package` built as [`build`] builds it plus cargo `features` (deliberate breaks, `<crate>/break-<name>` of any crate in its graph), into [`FAULT_TARGET_DIR`]: a gate's red run. Each feature's
/// crate is selected too (cargo takes `<crate>/<feature>` only for a selected package or its direct dependency; one invocation unifies the feature into `package`'s graph). Returns cargo's output dir
/// (its executables and `lib<name>.so`); nothing is installed, so nothing faulted ships.
pub fn build_with_breaks(
    root: &Path,
    out: &Path,
    package: &str,
    features: &[String],
) -> Result<PathBuf> {
    ensure!(
        crate::prebuilt::installed().is_none(),
        "a faulted converter build inside a gate row: not in the prebuilt record"
    );
    ensure!(
        !features.is_empty(),
        "a faulted build names its breaks: use `bin` for the shipped one"
    );
    let packages = workspace_packages(root)?;
    let mut sel = Selection::new(root, out, &packages)?;
    let crates: Vec<&str> = features
        .iter()
        .filter_map(|f| f.split_once('/'))
        .map(|(c, _)| c)
        .collect();
    sel.selected
        .retain(|p| p.name == package || crates.contains(&p.name.as_str()));
    ensure!(
        sel.selected.iter().any(|p| p.name == package),
        "{package} not built: its converter modules are not in {}",
        out.display()
    );
    let target = out.join(FAULT_TARGET_DIR);
    let mut cmd = sel.cargo("build", &target)?;
    for f in features {
        cmd.args(["--features", f]);
    }
    let status = crate::timing::phase("packages::cargo build (faulted)", || {
        crate::unit_use::status(&mut cmd).context("running cargo build (faulted)")
    })?;
    ensure!(
        status.success(),
        "building {package} with {} failed",
        features.join(", ")
    );
    Ok(sel.release(&target))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cargo metadata's package shape (format-version 1), the fields read; `features` / `targets` as cargo prints them.
    fn meta(packages: &[serde_json::Value]) -> String {
        serde_json::json!({ "packages": packages, "version": 1 }).to_string()
    }

    fn pkg(
        name: &str,
        metadata: serde_json::Value,
        features: &[&str],
        bins: &[&str],
    ) -> serde_json::Value {
        let mut targets: Vec<serde_json::Value> =
            vec![serde_json::json!({ "name": name, "kind": ["lib"] })];
        targets.extend(
            bins.iter()
                .map(|b| serde_json::json!({ "name": b, "kind": ["bin"] })),
        );
        serde_json::json!({
            "name": name,
            "features": features.iter().map(|f| (f.to_string(), serde_json::json!([]))).collect::<BTreeMap<_, _>>(),
            "metadata": metadata,
            "targets": targets,
        })
    }

    /// Packages with the list are found with their executables; others ignored; a list without the feature, an empty list or one of non-strings is refused.
    #[test]
    fn packages_from_metadata() {
        let list = serde_json::json!({ "atl": { "converter": ["device/libsigchain"] } });
        let json = meta(&[
            pkg("launcher", list.clone(), &["converter"], &["launcher"]),
            pkg("plain", serde_json::Value::Null, &[], &["plain"]),
        ]);
        assert_eq!(
            parse_packages(&json).unwrap(),
            [Package {
                name: "launcher".into(),
                modules: vec!["device/libsigchain".into()],
                aidl: None,
                bins: vec!["launcher".into()],
                cdylib: None,
                bin_needed: None,
            }]
        );
        // install_cdylib names the cdylib target (the loader's runtime); without it a cdylib is not installed; bin_needed must name converter modules
        let loader = serde_json::json!({ "atl": { "converter": ["device/libsigchain", "device/libx"], "bin_needed": ["device/libsigchain"], "install_cdylib": true } });
        let mut rt = pkg("launcher", loader, &["converter"], &["launcher"]);
        rt["targets"][0] = serde_json::json!({ "name": "launcher_rt", "kind": ["cdylib"] });
        let parsed = parse_packages(&meta(&[rt.clone()])).unwrap();
        assert_eq!(parsed[0].cdylib.as_deref(), Some("launcher_rt"));
        let mut fixture = rt.clone();
        fixture["metadata"]["atl"]["install_cdylib"] = serde_json::json!(false);
        assert_eq!(parse_packages(&meta(&[fixture])).unwrap()[0].cdylib, None);
        let mut no_target = rt;
        no_target["targets"][0] = serde_json::json!({ "name": "launcher", "kind": ["lib"] });
        let err = parse_packages(&meta(&[no_target])).unwrap_err();
        assert!(format!("{err:#}").contains("install_cdylib without a cdylib target"));
        assert_eq!(
            parsed[0].bin_needed.as_deref(),
            Some(&["device/libsigchain".to_owned()][..])
        );
        let stray = serde_json::json!({ "atl": { "converter": ["device/libx"], "bin_needed": ["device/libsigchain"] } });
        let err = parse_packages(&meta(&[pkg("l", stray, &["converter"], &[])])).unwrap_err();
        assert!(format!("{err:#}").contains("not in its converter list"));
        // `aidl` adds the package's AIDL crate: a module to link and an -aidl-crates entry + goal; `parcelables` resolves to the rust_library package
        let with_aidl = serde_json::json!({ "atl": { "converter": ["device/libbinder_rs"], "aidl": { "include_dirs": ["i"], "types": ["a.IFoo"], "parcelables": "lib-p" } } });
        let mut lib_p = pkg(
            "lib-p",
            serde_json::json!({ "atl": { "rust_library": { "rustlibs": ["libbinder_rs"], "aconfig": ["f-aconfig"] } } }),
            &[],
            &[],
        );
        lib_p["targets"][0]["name"] = "lib_p".into();
        lib_p["edition"] = "2024".into();
        lib_p["manifest_path"] = "/w/crates/lib-p/Cargo.toml".into();
        let json = meta(&[pkg("p", with_aidl, &["converter"], &[]), lib_p]);
        let parsed = parse_packages(&json).unwrap();
        assert_eq!(
            parsed[0].modules,
            ["device/libbinder_rs", "device/p-stubs-rust"]
        );
        let lints = vec!["-D".to_owned(), "warnings".to_owned()];
        let libs = parse_rust_libraries(&json, &lints).unwrap();
        assert_eq!(
            (libs[0].aconfig.as_slice(), libs[0].lints.as_slice()),
            (["f-aconfig".to_owned()].as_slice(), lints.as_slice())
        );
        let (crates, goals) = aidl_crates(&parsed, &libs).unwrap();
        let p = crates["p-stubs"].parcelables.as_ref().unwrap();
        assert_eq!(
            (
                p.module.as_str(),
                p.crate_name.as_str(),
                p.dir.as_path(),
                p.edition.as_str()
            ),
            ("liblib_p", "lib_p", Path::new("/w/crates/lib-p"), "2024")
        );
        assert_eq!(crates["p-stubs"].types, ["a.IFoo"]);
        assert_eq!(goals, ["libbinder_rs", "p-stubs-rust"]);
        // parcelables naming a package without rust_library
        let e = aidl_crates(&parsed, &[]).unwrap_err();
        assert!(format!("{e:#}").contains("no package with [package.metadata.atl] rust_library"));
        // reply_hook resolves to a leaf rust_library package; one with rustlibs is refused
        let hooked = |lib: &str| serde_json::json!({ "atl": { "converter": ["device/libbinder_rs"], "aidl": { "include_dirs": ["i"], "types": ["a.IFoo"], "reply_hook": { "package": lib, "path": "d::reply" } } } });
        let mut lib_d = pkg(
            "lib-d",
            serde_json::json!({ "atl": { "rust_library": { "rustlibs": [] } } }),
            &[],
            &[],
        );
        lib_d["targets"][0]["name"] = "lib_d".into();
        lib_d["manifest_path"] = "/w/crates/lib-d/Cargo.toml".into();
        let json = meta(&[pkg("q", hooked("lib-d"), &["converter"], &[]), lib_d]);
        let libs = parse_rust_libraries(&json, &lints).unwrap();
        let (crates, _) = aidl_crates(&parse_packages(&json).unwrap(), &libs).unwrap();
        let h = crates["q-stubs"].reply_hook.as_ref().unwrap();
        assert_eq!(
            (h.path.as_str(), h.module.as_str()),
            ("d::reply", "liblib_d")
        );
        let mut lib_p = pkg(
            "lib-p",
            serde_json::json!({ "atl": { "rust_library": { "rustlibs": ["libbinder_rs"] } } }),
            &[],
            &[],
        );
        lib_p["manifest_path"] = "/w/crates/lib-p/Cargo.toml".into();
        let json = meta(&[pkg("q", hooked("lib-p"), &["converter"], &[]), lib_p]);
        let e = aidl_crates(
            &parse_packages(&json).unwrap(),
            &parse_rust_libraries(&json, &lints).unwrap(),
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("the hook crate is a leaf"));
        let rl = |v: serde_json::Value| {
            format!(
                "{:#}",
                parse_rust_libraries(
                    &meta(&[pkg(
                        "x",
                        serde_json::json!({ "atl": { "rust_library": v } }),
                        &[],
                        &[]
                    )]),
                    &lints
                )
                .unwrap_err()
            )
        };
        assert!(rl(serde_json::json!(["libbinder_rs"])).contains("is not { rustlibs"));
        assert!(
            rl(serde_json::json!({ "rustlibs": ["a"], "typo": 1 })).contains("is not { rustlibs")
        );
        // lint flags: -D warnings first, then each workspace lint by level and tool
        let flags = lint_flags("[workspace.lints.clippy]\nunwrap_used = \"deny\"\n[workspace.lints.rust]\nunsafe_op_in_unsafe_fn = { level = \"warn\" }\n").unwrap();
        assert_eq!(
            flags,
            [
                "-D",
                "warnings",
                "-D",
                "clippy::unwrap_used",
                "-W",
                "unsafe_op_in_unsafe_fn"
            ]
        );
        let err = |p: serde_json::Value| format!("{:#}", parse_packages(&meta(&[p])).unwrap_err());
        assert!(err(pkg("x", list, &[], &[])).contains("no feature `converter`"));
        assert!(
            err(pkg(
                "x",
                serde_json::json!({ "atl": { "converter": [] } }),
                &["converter"],
                &[]
            ))
            .contains("empty")
        );
        assert!(
            err(pkg(
                "x",
                serde_json::json!({ "atl": { "converter": [1] } }),
                &["converter"],
                &[]
            ))
            .contains("list of strings")
        );
        assert!(
            err(pkg(
                "x",
                serde_json::json!({ "atl": { "converter": ["device/a"], "aidl": { "include_dirs": [], "types": ["a.B"] } } }),
                &["converter"],
                &[]
            ))
            .contains("must not be empty")
        );
        assert!(
            err(pkg(
                "x",
                serde_json::json!({ "atl": { "converter": ["device/a"], "aidl": [":libbinder_aidl"] } }),
                &["converter"],
                &[]
            ))
            .contains("is not { include_dirs")
        );
    }

    fn graph() -> Graph {
        serde_json::from_value(serde_json::json!({
            "link_driver": "clang++-19",
            "artifacts": {
                "device/libsigchain": { "kind": "shared", "out": "/o/device/libsigchain/libsigchain.so" },
                "device/libbinder_rs": { "kind": "rlib", "out": "/o/device/libbinder_rs/libbinder.rlib", "crate": "binder" }
            }
        }))
        .unwrap()
    }

    /// Built only when the graph holds every module named; the leading DT_NEEDED entries are the shared modules only, in order.
    #[test]
    fn selection_and_leading_needed() {
        let p = |name: &str, modules: &[&str]| Package {
            name: name.into(),
            modules: modules.iter().map(|m| (*m).to_owned()).collect(),
            aidl: None,
            bins: Vec::new(),
            cdylib: None,
            bin_needed: None,
        };
        let packages = [
            p("a", &["device/libsigchain", "device/libbinder_rs"]),
            p("b", &["device/libbinder_rs", "device/libgone"]),
        ];
        let g = graph();
        let (built, skipped) = select(&packages, &g);
        assert_eq!(
            built.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
        assert_eq!(
            skipped
                .iter()
                .map(|(p, m)| (p.name.as_str(), *m))
                .collect::<Vec<_>>(),
            [("b", "device/libgone")]
        );
        assert_eq!(
            leading_needed(&packages[0], &g).unwrap(),
            ["libsigchain.so"]
        );
        // bin_needed replaces the module list: a loader leading with none of them
        let loader = Package {
            bin_needed: Some(Vec::new()),
            ..p("a", &["device/libsigchain", "device/libbinder_rs"])
        };
        assert!(leading_needed(&loader, &g).unwrap().is_empty());
    }

    /// The DT_NEEDED check fires when the shared module is not first (as when it is linked by `link-arg`, after std's -lc).
    #[test]
    fn needed_order() {
        let bin = Path::new("/b");
        let lead = ["libsigchain.so".to_owned()];
        assert!(check_needed(bin, &["libsigchain.so".into(), "libc.so.6".into()], &lead).is_ok());
        let err =
            check_needed(bin, &["libc.so.6".into(), "libsigchain.so".into()], &lead).unwrap_err();
        assert!(format!("{err:#}").contains("does not start with"));
        assert!(check_needed(bin, &["libc.so.6".into()], &[]).is_ok());
        // lld dropped the unreferenced libutils: the kept two still lead, in order
        let three = ["libinput.so", "libbinder.so", "libutils.so"].map(str::to_owned);
        let kept = ["libinput.so", "libbinder.so", "libc.so.6"].map(str::to_owned);
        assert!(check_needed(bin, &kept, &three).is_ok());
        let swapped = ["libbinder.so", "libinput.so", "libc.so.6"].map(str::to_owned);
        assert!(check_needed(bin, &swapped, &three).is_err());
    }
}
