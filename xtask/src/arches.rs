// SPDX-License-Identifier: AGPL-3.0-or-later
//! `arches.toml`: the only list of architectures. Column meanings live in that file's header.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::deps;

pub const FILE: &str = "arches.toml";

/// Row key = ART instruction-set string.
pub type Arches = BTreeMap<String, Arch>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arch {
    pub pointer_bits: u32,
    pub soong_arch_variant: Option<String>,
    pub kernel_arch: String,
    /// Records of `asm-<kernel_arch>/asm/ptrace.h` the `<sys/ptrace.h>` shape wrapper declares (atl-bionic build.rs).
    pub uapi_records: Vec<String>,
    pub host: Option<Host>,
    pub guest: Option<Guest>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub rust: String,
    /// The NativeBridge identity crossing exists for this ISA: gates' NB guest is the host's own; else a foreign guest (QEMU).
    #[serde(default)]
    pub identity: bool,
    /// Guest rows whose QEMU engine this host's build ships (`native_bridge_problems`): AOSP's TARGET_NATIVE_BRIDGE_ABI / _2ND_ABI of the board.
    #[serde(default)]
    pub native_bridge: Vec<String>,
    pub meson_cpu_family: String,
    pub debian: String,
    pub archlinux: Option<String>,
    pub soong_prebuilt_os: Option<String>,
    pub isa: Option<String>,
    pub clang: Option<String>,
    pub sysroot: Option<String>,
    /// Newest GLIBC_x.y an output may need (dotted, `2.39`): the glibc of the oldest machine the outputs run on. Required with isa; a native host may set it for its install tree (`cargo xtask dist`).
    pub glibc_floor: Option<String>,
    /// deps.toml rows of the cross compiler (C, C++) and the lld it resolves; required with isa.
    pub cc: Option<String>,
    pub cxx: Option<String>,
    pub lld: Option<String>,
    /// Per-module departures from AOSP's flags on this cross host's product sides, each backed by a measurement; empty = none.
    #[serde(default)]
    pub module_flags: Vec<ModuleFlags>,
    /// `[<arch>.host.variants.<v>]`: further builds of this host's arch at another isa, host name `<arch>-<v>`; every other column is this row's.
    #[serde(default)]
    pub variants: BTreeMap<String, Variant>,
}

/// One host variant: what differs from its `[<arch>.host]` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variant {
    pub isa: String,
}

/// A host build as tools address it: `name` keys out dirs, bases, bundles and `--host`; `arch` (the row key) is what Soong, ART and the guest side see.
#[derive(Debug, Clone)]
pub struct HostRow<'a> {
    pub name: String,
    pub arch_name: &'a str,
    pub arch: &'a Arch,
    /// The arch's `[host]` columns with the variant's applied (variants of a variant: none).
    pub host: Host,
}

/// Every host build: each `[<arch>.host]` row, then its variants.
pub fn hosts(arches: &Arches) -> Vec<HostRow<'_>> {
    let mut out = Vec::new();
    for (arch_name, arch) in arches {
        let Some(base) = &arch.host else { continue };
        let row = |name: String, isa: Option<String>| HostRow {
            name,
            arch_name,
            arch,
            host: Host {
                isa,
                variants: BTreeMap::new(),
                ..base.clone()
            },
        };
        out.push(row(arch_name.clone(), base.isa.clone()));
        for (v, var) in &base.variants {
            out.push(row(format!("{arch_name}-{v}"), Some(var.isa.clone())));
        }
    }
    out
}

/// The host build named `name` (an arch with a `[host]` row, or `<arch>-<variant>`).
pub fn host<'a>(arches: &'a Arches, name: &str) -> Result<HostRow<'a>> {
    find_host(arches, name).with_context(|| format!("{name}: not a host in {FILE}"))
}

/// [`host`], None when no host has that name.
pub fn find_host<'a>(arches: &'a Arches, name: &str) -> Option<HostRow<'a>> {
    hosts(arches).into_iter().find(|h| h.name == name)
}

/// One `[[<arch>.host.module_flags]]` row: extra target flags of one Android.bp module's compiles and link (the converter fails on a module the tree lacks).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleFlags {
    pub module: String,
    pub flags: Vec<String>,
    /// The measurement that makes the departure necessary.
    pub reason: String,
}

/// `module_flags` as the converter's `-host-module-flags` value: `module=flag` pairs, comma-separated, one per flag.
pub fn module_flags_arg(rows: &[ModuleFlags]) -> String {
    rows.iter()
        .flat_map(|r| r.flags.iter().map(move |f| format!("{}={f}", r.module)))
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guest {
    pub android_abis: Vec<String>,
    pub clang: String,
    pub qemu_target: String,
    /// Rust target triple of our guest code (the engine boot executable, atl-qemu-boot); absent = no Rust guest code for this arch yet.
    pub rust: Option<String>,
}

pub fn load(root: &Path) -> Result<Arches> {
    let text =
        std::fs::read_to_string(root.join(FILE)).with_context(|| format!("reading {FILE}"))?;
    parse(&text).with_context(|| format!("in {FILE}"))
}

/// Whether host `host` has the identity engine (`[host] identity`): its own guest runs natively, so its guest is part of its graph. Elsewhere every guest is foreign (QEMU).
pub fn identity(root: &Path, host: &str) -> Result<bool> {
    Ok(find_host(&load(root)?, host).is_some_and(|h| h.host.identity))
}

/// The row of the machine xtask runs on: the `[host]` row whose `rust` triple is rustc's host (`rustc -vV` in `root`, so rust-toolchain.toml's rustc).
pub fn build_machine<'a>(root: &Path, arches: &'a Arches) -> Result<(&'a str, &'a Arch)> {
    let out = std::process::Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()
        .context("running rustc -vV")?;
    ensure!(out.status.success(), "rustc -vV failed");
    let text = String::from_utf8(out.stdout)?;
    let triple = text
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .with_context(|| format!("rustc -vV printed no host line: {text:?}"))?;
    host_row(arches, triple)
}

/// The `[host]` row whose `rust` triple is `triple`.
fn host_row<'a>(arches: &'a Arches, triple: &str) -> Result<(&'a str, &'a Arch)> {
    arches
        .iter()
        .find(|(_, a)| a.host.as_ref().is_some_and(|h| h.rust == triple))
        .map(|(name, a)| (name.as_str(), a))
        .with_context(|| format!("no {FILE} [host] row has rust = {triple:?}"))
}

/// What a host of another arch than the build machine is compiled and linked for: its `[host]` row's clang triple, sysroot, isa, rust target, compiler rows (`cc`, `cxx`: deps.toml names) and extra target flags.
#[derive(Debug, PartialEq)]
pub struct CrossTarget {
    pub clang: String,
    pub sysroot: String,
    pub isa: String,
    pub rust: String,
    pub cc: String,
    pub cxx: String,
    pub module_flags: Vec<ModuleFlags>,
}

/// The cross target of host `name` when the build machine is `build` (build_machine's name): None for the build machine itself; another arch needs clang, sysroot, isa, cc and cxx in its row.
pub fn cross_target(name: &str, host: &Host, build: &str) -> Result<Option<CrossTarget>> {
    if name == build {
        return Ok(None);
    }
    match (&host.clang, &host.sysroot, &host.isa, &host.cc, &host.cxx) {
        (Some(clang), Some(sysroot), Some(isa), Some(cc), Some(cxx)) => Ok(Some(CrossTarget {
            clang: clang.clone(),
            sysroot: sysroot.clone(),
            isa: isa.clone(),
            rust: host.rust.clone(),
            cc: cc.clone(),
            cxx: cxx.clone(),
            module_flags: host.module_flags.clone(),
        })),
        _ => bail!(
            "{FILE}: {name} is not the build machine ({build}): a cross host needs clang, sysroot, isa, cc and cxx in its [host] row"
        ),
    }
}

/// The out-dir side holding the native tools a build of host `name` executes (aapt2, aidl), with `build` the build machine's name: bp2ninja `Config.toolSide` (Soong's BuildOSTarget) -- `build/` on a cross host, `host/` on the build machine, where one node serves both.
/// Java tools (d8, apksigner) are jars bp2ninja installs under `host/` on every host (`javaBinary`), so they do not go through this.
pub fn tool_side(name: &str, build: &str) -> &'static str {
    if name == build { "host" } else { "build" }
}

/// Parses and validates arches.toml text (the harness's hand-written rows too).
pub fn parse(text: &str) -> Result<Arches> {
    let arches: Arches = toml::from_str(text)?;
    validate(&arches)?;
    Ok(arches)
}

fn validate(arches: &Arches) -> Result<()> {
    ensure!(!arches.is_empty(), "no arches");
    // an APK ABI must resolve to exactly one arch for the launcher's ABI selection
    let mut abi_owner: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, arch) in arches {
        ensure!(
            matches!(arch.pointer_bits, 32 | 64),
            "{name}: pointer_bits {} is not 32 or 64",
            arch.pointer_bits
        );
        ensure!(
            arch.host.is_some() || arch.guest.is_some(),
            "{name}: neither [{name}.host] nor [{name}.guest]"
        );
        if let Some(host) = &arch.host {
            ensure!(
                host.isa.is_none() || host.glibc_floor.is_some(),
                "{name}: isa without glibc_floor (the outputs' glibc floor)"
            );
            // the toolchain columns are a cross host's: the build machine compiles with deps.toml `clang` / `clang-cxx`
            let toolchain = [&host.cc, &host.cxx, &host.lld];
            ensure!(
                if host.isa.is_some() {
                    toolchain.iter().all(|c| c.is_some())
                } else {
                    toolchain.iter().all(|c| c.is_none()) && host.module_flags.is_empty()
                },
                "{name}: cc, cxx and lld go with isa (a cross host), module_flags only with them"
            );
            for r in &host.module_flags {
                ensure!(
                    !r.module.is_empty() && !r.flags.is_empty() && !r.reason.trim().is_empty(),
                    "{name}: module_flags row {:?}: module, flags and reason must be non-empty",
                    r.module
                );
            }
            if let Some(floor) = &host.glibc_floor {
                dotted_version(floor).with_context(|| format!("{name}: glibc_floor"))?;
            }
            // a variant changes a cross host's isa: the build machine's own isa is rustc's, not a column
            ensure!(
                host.variants.is_empty() || host.isa.is_some(),
                "{name}: variants only on a cross host (one with isa)"
            );
            for (v, var) in &host.variants {
                let full = format!("{name}-{v}");
                ensure!(
                    !v.is_empty()
                        && v.chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
                    "{full}: variant name must be [a-z0-9]+ (it is part of a host name and a directory)"
                );
                ensure!(
                    !arches.contains_key(&full),
                    "{full}: variant host name is also an arch row"
                );
                ensure!(
                    host.isa.as_deref() != Some(var.isa.as_str()),
                    "{full}: same isa as [{name}.host]: not another build"
                );
            }
        }
        if let Some(guest) = &arch.guest {
            ensure!(!guest.android_abis.is_empty(), "{name}: empty android_abis");
            for abi in &guest.android_abis {
                if let Some(other) = abi_owner.insert(abi, name) {
                    bail!("android ABI {abi} listed by both {other} and {name}");
                }
            }
        }
    }
    Ok(())
}

/// bionic's build file, an upstream path; it owns the uapi arch directories.
const BIONIC_LIBC_BP: &str = "aosp/bionic/libc/Android.bp";

/// Every row's `kernel_arch` is the `asm-` directory bionic's `libc_uapi_headers` exports for that
/// (Soong) arch, in the bionic checkout `layout` resolves. Needs the fetched tree: build scripts parse that uapi, so nothing builds without it.
pub fn check_kernel_arch(layout: &atl_layout::Layout, arches: &Arches) -> Result<()> {
    let path = layout.locate(Path::new(BIONIC_LIBC_BP)).dir;
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "reading {}: run `cargo xtask fetch --execute`",
            path.display()
        )
    })?;
    kernel_arch_matches(&text, arches).with_context(|| format!("{FILE} vs {}", path.display()))
}

/// Every row's `uapi_records` are declared by its `asm-<kernel_arch>/asm/ptrace.h` in the bionic checkout `layout` resolves (`struct <name> {`).
/// Needs the fetched tree, as check_kernel_arch does.
pub fn check_uapi_records(layout: &atl_layout::Layout, arches: &Arches) -> Result<()> {
    for (name, arch) in arches {
        let rel = format!(
            "aosp/bionic/libc/kernel/uapi/asm-{}/asm/ptrace.h",
            arch.kernel_arch
        );
        let path = layout.locate(Path::new(&rel)).dir;
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "reading {}: run `cargo xtask fetch --execute`",
                path.display()
            )
        })?;
        for record in &arch.uapi_records {
            ensure!(
                text.contains(&format!("struct {record} {{")),
                "{name}: uapi_records names {record}, which {} does not declare",
                path.display()
            );
        }
    }
    Ok(())
}

fn kernel_arch_matches(android_bp: &str, arches: &Arches) -> Result<()> {
    let start = android_bp
        .find("name: \"libc_uapi_headers\"")
        .context("no libc_uapi_headers module")?;
    // a module ends at the first closing brace in column 0
    let block = &android_bp[start..];
    let block = &block[..block.find("\n}").unwrap_or(block.len())];
    let flat: String = block.chars().filter(|c| !c.is_whitespace()).collect();
    for (name, arch) in arches {
        let entry = format!(
            "{name}:{{export_system_include_dirs:[\"kernel/uapi/asm-{}\"],}}",
            arch.kernel_arch
        );
        ensure!(
            flat.contains(&entry),
            "{name}: kernel_arch {} is not what libc_uapi_headers exports for {name}",
            arch.kernel_arch
        );
    }
    Ok(())
}

/// Soong's config, an upstream path: PrebuiltOS names the prebuilts directories.
const SOONG_CONFIG_GO: &str = "aosp/build/soong/android/config.go";
/// Tree-relative directory of the prebuilt build tools, one subdirectory per PrebuiltOS.
const BUILD_TOOLS: &str = "prebuilts/build-tools";
/// The converter's Java tools in AOSP tree `tree` for PrebuiltOS `os`: the JDK home and the prebuilt build tools' bin (soong_zip, ...), as Soong's ANDROID_JAVA_HOME and prebuilt Go tools. `jdk` is deps.toml row `jdk`'s AOSP path (Soong's prebuilts/jdk/jdk21, one subdirectory per PrebuiltOS).
pub fn java_tools(tree: &Path, os: &str, jdk: &str) -> (PathBuf, PathBuf) {
    (
        tree.join(jdk).join(os),
        tree.join(BUILD_TOOLS).join(os).join("bin"),
    )
}

/// `rv64gc_zba_zbb` -> `["zba", "zbb"]`: the extensions past the base, which the Rust target fixes (`rv64gc`).
pub fn isa_extensions(isa: &str) -> Result<Vec<String>> {
    let mut parts = isa.split('_');
    ensure!(
        parts.next() == Some("rv64gc"),
        "isa `{isa}`: the base must be rv64gc, the riscv64gc Rust target's base"
    );
    let extensions: Vec<String> = parts.map(str::to_owned).collect();
    for e in &extensions {
        ensure!(
            e.starts_with('z')
                && e.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
            "isa `{isa}`: `{e}` is not a Z extension"
        );
    }
    Ok(extensions)
}

/// `rv64gc_zba_zbb` -> `+zba,+zbb`: the rustc `-C target-feature` list of `isa` (empty for the base alone). One derivation for cross::cargo_target and the converter's `-host-rust-features`.
pub fn rustc_target_features(isa: &str) -> Result<String> {
    Ok(isa_extensions(isa)?
        .iter()
        .map(|e| format!("+{e}"))
        .collect::<Vec<_>>()
        .join(","))
}

/// The extensions an `isa` row allows, implied ones included: `rv64gc_zba_zbb` -> a c d f i m zaamo zalrsc zba zbb zca zcd zicsr zifencei zmmul.
/// The base is the riscv64gc Rust target's (G = IMAFD_Zicsr_Zifencei, plus C); the implications are the RISC-V unprivileged ISA's. rv64 only: zcf (C with F) is an rv32 rule.
pub fn isa_closure(isa: &str) -> Result<BTreeSet<String>> {
    const BASE: [&str; 8] = ["i", "m", "a", "f", "d", "c", "zicsr", "zifencei"];
    let mut set: BTreeSet<String> = BASE.iter().map(|e| e.to_string()).collect();
    set.extend(isa_extensions(isa)?);
    Ok(close_extensions(set))
}

/// `set` plus every extension the RISC-V unprivileged ISA implies for it (a CPU's reported list is closed the same way: the kernel's `isa` line omits implied ones).
pub fn close_extensions(mut set: BTreeSet<String>) -> BTreeSet<String> {
    const IMPLIED: [(&[&str], &[&str]); 6] = [
        (&["m"], &["zmmul"]),
        (&["a"], &["zaamo", "zalrsc"]),
        (&["f"], &["zicsr"]),
        (&["d"], &["f"]),
        (&["c"], &["zca"]),
        (&["c", "d"], &["zcd"]),
    ];
    loop {
        let before = set.len();
        for (premises, implied) in IMPLIED {
            if premises.iter().all(|p| set.contains(*p)) {
                set.extend(implied.iter().map(|e| e.to_string()));
            }
        }
        if set.len() == before {
            return set;
        }
    }
}

/// `2.39` -> `[2, 39]`: a dotted numeric version (glibc_floor, and the GLIBC_ names), compared as a vector.
pub fn dotted_version(text: &str) -> Result<Vec<u32>> {
    text.split('.')
        .map(|part| part.parse::<u32>())
        .collect::<std::result::Result<Vec<u32>, _>>()
        .with_context(|| format!("`{text}` is not a dotted version"))
}

/// The cross columns of every host row that has them: `isa` extensions are rustc target features of its Rust
/// target, `clang` is a triple clang accepts with the arch name as its arch part, and `sysroot` names a `sysroot_debs` row.
pub fn check_cross(root: &Path, arches: &Arches) -> Result<()> {
    for row in hosts(arches) {
        let (name, host) = (&row.name, &row.host);
        if let Some(isa) = &host.isa {
            let features = rustc_features(root, &host.rust)?;
            for e in isa_extensions(isa)? {
                ensure!(
                    features.contains(&e),
                    "{FILE}: {name}: isa extension `{e}` is not a rustc target feature of {}",
                    host.rust
                );
            }
        }
        if let Some(triple) = &host.clang {
            // the host's own compiler (cc row) where it names one, else the build machine's
            let cc = deps::binary(root, host.cc.as_deref().unwrap_or("clang"))?;
            let out = Command::new(&cc)
                .arg(format!("--target={triple}"))
                .arg("-print-target-triple")
                .output()
                .with_context(|| format!("running {cc} -print-target-triple"))?;
            ensure!(
                out.status.success() && triple.split('-').next() == Some(row.arch_name),
                "{FILE}: {name}: {cc} does not accept {triple} as a target with arch {}",
                row.arch_name
            );
            // module_flags: the compiler takes each row's flags for the triple as used flags (an unused or unknown one fails under -Werror)
            for r in &host.module_flags {
                let out = Command::new(&cc)
                    .arg(format!("--target={triple}"))
                    .args(&r.flags)
                    .args(["-Werror", "-x", "c", "-c", "/dev/null", "-o", "/dev/null"])
                    .output()
                    .with_context(|| format!("running {cc} with module_flags"))?;
                ensure!(
                    out.status.success(),
                    "{FILE}: {name}: {cc} --target={triple} rejects module_flags {} {:?}: {}",
                    r.module,
                    r.flags,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
        if let (Some(cc), Some(cxx), Some(lld)) = (&host.cc, &host.cxx, &host.lld) {
            check_toolchain(root, name, cc, cxx, lld)?;
        }
        if let Some(sysroot) = &host.sysroot {
            let row =
                deps::row(root, sysroot).with_context(|| format!("{FILE}: {name}: sysroot"))?;
            ensure!(
                row.sysroot_debs.is_some(),
                "{FILE}: {name}: sysroot {sysroot} is not a sysroot_debs row in deps.toml"
            );
        }
    }
    Ok(())
}

/// A cross host's toolchain rows: `cxx` is the C++ driver of `cc`'s install (same bin dir once symlinks resolve), and the ld.lld `cc -fuse-ld=lld` runs is row `lld`'s binary.
/// The last one is what makes the lld row honest: clang searches its own bin dir first, so the linker follows the compiler, not PATH.
fn check_toolchain(root: &Path, name: &str, cc: &str, cxx: &str, lld: &str) -> Result<()> {
    let resolve = |row: &str| -> Result<PathBuf> {
        let bin = deps::binary(root, row).with_context(|| format!("{FILE}: {name}: {row}"))?;
        on_path(&bin)
            .with_context(|| format!("{FILE}: {name}: `{bin}` (deps.toml {row}) is not on PATH"))
    };
    let (cc_path, cxx_path, lld_path) = (resolve(cc)?, resolve(cxx)?, resolve(lld)?);
    ensure!(
        cc_path.parent() == cxx_path.parent(),
        "{FILE}: {name}: cxx {} is not in cc's install {}",
        cxx_path.display(),
        cc_path.display()
    );
    let out = Command::new(&cc_path)
        .args(["-fuse-ld=lld", "-print-prog-name=ld.lld"])
        .output()
        .with_context(|| format!("running {} -print-prog-name=ld.lld", cc_path.display()))?;
    let linker = PathBuf::from(String::from_utf8(out.stdout)?.trim());
    ensure!(
        out.status.success() && linker.canonicalize().ok().as_ref() == Some(&lld_path),
        "{FILE}: {name}: cc runs ld.lld {}, not lld row {lld}'s {}",
        linker.display(),
        lld_path.display()
    );
    Ok(())
}

/// The canonical path of executable `bin`: as given when it has a `/`, else the first PATH entry holding it.
pub fn on_path(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        return Path::new(bin).canonicalize().ok();
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
}

/// Every guest row's `rust` is a target rustc knows (`rustc --print target-list`) whose `target_arch` (`rustc --print cfg`) is the row's `qemu_target` (the CPU QEMU runs it on). Not the triple's first word: `armv7-linux-androideabi` is target_arch `arm`.
pub fn check_guest_rust(root: &Path, arches: &Arches) -> Result<()> {
    let out = Command::new("rustc")
        .current_dir(root)
        .args(["--print", "target-list"])
        .output()
        .context("running rustc --print target-list")?;
    ensure!(out.status.success(), "rustc --print target-list failed");
    let targets = String::from_utf8_lossy(&out.stdout);
    for (name, guest) in arches
        .iter()
        .filter_map(|(n, a)| Some((n, a.guest.as_ref()?)))
    {
        let Some(rust) = &guest.rust else { continue };
        ensure!(
            targets.lines().any(|t| t == rust),
            "{FILE}: {name}: guest rust {rust} is not a rustc target"
        );
        let arch = rustc_target_arch(root, rust)?;
        ensure!(
            arch == guest.qemu_target,
            "{FILE}: {name}: guest rust {rust} (target_arch {arch}) does not run on qemu_target {}",
            guest.qemu_target
        );
    }
    Ok(())
}

/// `target_arch` of `triple`: the `target_arch="..."` line of `rustc --print cfg --target <triple>`.
fn rustc_target_arch(root: &Path, triple: &str) -> Result<String> {
    let out = Command::new("rustc")
        .current_dir(root)
        .args(["--print", "cfg", "--target", triple])
        .output()
        .context("running rustc --print cfg")?;
    ensure!(
        out.status.success(),
        "rustc --print cfg --target {triple}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    target_arch_of(&String::from_utf8_lossy(&out.stdout))
        .with_context(|| format!("rustc --print cfg --target {triple}: no target_arch"))
}

fn target_arch_of(cfg: &str) -> Option<String> {
    cfg.lines()
        .find_map(|l| l.strip_prefix("target_arch=\""))
        .and_then(|v| v.strip_suffix('"'))
        .map(str::to_owned)
}

/// The Rust target triple of guest arch `name`: its `[<name>.guest]` `rust` column.
pub fn guest_rust<'a>(arches: &'a Arches, name: &str) -> Result<&'a str> {
    arches
        .get(name)
        .and_then(|a| a.guest.as_ref())
        .and_then(|g| g.rust.as_deref())
        .with_context(|| format!("{FILE}: {name} has no [{name}.guest] rust triple"))
}

/// The target features rustc lists for `triple`: the first word of each indented feature line of `rustc --print target-features`.
fn rustc_features(root: &Path, triple: &str) -> Result<BTreeSet<String>> {
    let out = Command::new("rustc")
        .current_dir(root)
        .args(["--print", "target-features", "--target", triple])
        .output()
        .context("running rustc --print target-features")?;
    ensure!(
        out.status.success(),
        "rustc --print target-features --target {triple}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("    "))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect())
}

/// The QEMU linux-user target of guest arch `name`: its `qemu_target` column (`aarch64` for `<target>-linux-user`).
pub fn qemu_target<'a>(arches: &'a Arches, name: &str) -> Result<&'a str> {
    let arch = arches
        .get(name)
        .with_context(|| format!("{FILE}: no arch {name}"))?;
    let guest = arch
        .guest
        .as_ref()
        .with_context(|| format!("{FILE}: {name} has no [{name}.guest] row"))?;
    Ok(&guest.qemu_target)
}

/// Every guest row's `qemu_target` is a linux-user target of the pinned QEMU: `configs/targets/<it>-linux-user.mak` in the checkout `layout` resolves.
pub fn check_qemu_target(layout: &atl_layout::Layout, arches: &Arches) -> Result<()> {
    let configs = layout
        .locate(Path::new(crate::qemu::UPSTREAM))
        .dir
        .join("configs/targets");
    for (name, arch) in arches {
        let Some(guest) = &arch.guest else {
            continue;
        };
        let mak = configs.join(format!("{}-linux-user.mak", guest.qemu_target));
        ensure!(
            mak.is_file(),
            "{FILE}: {name}: qemu_target {} has no {} (not a linux-user target of the pinned QEMU)",
            guest.qemu_target,
            mak.display()
        );
    }
    Ok(())
}

/// The repo file whose `Arch` rows name the QEMU engines: one `isa: "<row key>"` literal per guest ISA the engine runs.
const ENGINE_FILE: &str = "crates/atl-native-bridge/src/engine/qemu/arch.rs";

/// The guest ISAs the QEMU engine runs: the `isa: "..."` literals of [`ENGINE_FILE`]. Fails on none (the file moved or changed shape).
pub fn engine_isas(text: &str) -> Result<BTreeSet<String>> {
    let isas: BTreeSet<String> = text
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("isa: \"")?;
            Some(rest.split('"').next()?.to_owned())
        })
        .collect();
    ensure!(
        !isas.is_empty(),
        "{ENGINE_FILE}: no `isa: \"..\"` engine row"
    );
    Ok(isas)
}

/// Every host's `native_bridge` lists guest rows other than its own, once each, whose ISA the engine runs (`engines`).
/// A name without an engine would be advertised in ro.product.cpu.abilist with nothing to run it.
pub fn native_bridge_problems(arches: &Arches, engines: &BTreeSet<String>) -> Result<()> {
    for (name, arch) in arches {
        let Some(host) = &arch.host else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for guest in &host.native_bridge {
            ensure!(
                guest != name,
                "{FILE}: {name}: native_bridge lists its own row"
            );
            ensure!(
                seen.insert(guest),
                "{FILE}: {name}: native_bridge lists {guest} twice"
            );
            let row = arches
                .get(guest)
                .with_context(|| format!("{FILE}: {name}: native_bridge {guest}: no such row"))?;
            ensure!(
                row.guest.is_some(),
                "{FILE}: {name}: native_bridge {guest}: no [{guest}.guest] row"
            );
            ensure!(
                engines.contains(guest),
                "{FILE}: {name}: native_bridge {guest}: no QEMU engine for ISA {guest} ({ENGINE_FILE})"
            );
        }
    }
    Ok(())
}

/// [`native_bridge_problems`] with the engines read from [`ENGINE_FILE`] under `root`.
pub fn check_native_bridge(root: &Path, arches: &Arches) -> Result<()> {
    let path = root.join(ENGINE_FILE);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    native_bridge_problems(arches, &engine_isas(&text)?)
}

/// Every `soong_prebuilt_os` is a value Soong's PrebuiltOS returns on Linux, and `prebuilts/build-tools/<it>/bin` exists in the checkout `layout`
/// resolves. Which row gets which value (PrebuiltOS keys on Go's GOARCH, a name this table does not carry) is not checked.
pub fn check_prebuilt_os(layout: &atl_layout::Layout, arches: &Arches) -> Result<()> {
    let path = layout.locate(Path::new(SOONG_CONFIG_GO)).dir;
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "reading {}: run `cargo xtask fetch --execute`",
            path.display()
        )
    })?;
    let known =
        linux_prebuilt_os(&text).with_context(|| format!("{FILE} vs {}", path.display()))?;
    let tools = layout.locate(&Path::new("aosp").join(BUILD_TOOLS)).dir;
    for (name, host) in arches
        .iter()
        .filter_map(|(n, a)| Some((n, a.host.as_ref()?)))
    {
        let Some(os) = &host.soong_prebuilt_os else {
            continue;
        };
        ensure!(
            known.contains(os),
            "{FILE}: {name}: soong_prebuilt_os {os} is not a Linux PrebuiltOS of {} ({known:?})",
            path.display()
        );
        let bin = tools.join(os).join("bin");
        ensure!(
            bin.is_dir(),
            "{FILE}: {name}: soong_prebuilt_os {os}: {} does not exist",
            bin.display()
        );
    }
    Ok(())
}

/// The values `func (c *config) PrebuiltOS()` returns in its `case "linux":` arm.
fn linux_prebuilt_os(config_go: &str) -> Result<Vec<String>> {
    let start = config_go
        .find("func (c *config) PrebuiltOS() string {")
        .context("no PrebuiltOS")?;
    let body = &config_go[start..];
    let body = &body[..body.find("\n}").unwrap_or(body.len())];
    let linux = body
        .split_once("case \"linux\":")
        .context("PrebuiltOS has no linux case")?
        .1;
    // the linux arm ends at the next GOOS case, the first `case` indented one tab like it
    let linux = &linux[..linux.find("\n\tcase ").unwrap_or(linux.len())];
    let out: Vec<String> = linux
        .split("return \"")
        .skip(1)
        .filter_map(|s| s.split_once('"').map(|(v, _)| v.to_owned()))
        .collect();
    ensure!(!out.is_empty(), "PrebuiltOS returns nothing for linux");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{
        engine_isas, host_row, kernel_arch_matches, linux_prebuilt_os, native_bridge_problems,
        parse, qemu_target, target_arch_of,
    };

    #[test]
    fn host_row_by_rust_triple() {
        let host = |t: &str| format!("rust = \"{t}\"\nmeson_cpu_family = \"m\"\ndebian = \"d\"\n");
        let arches = parse(&format!(
            "[a]\npointer_bits = 64\n{K}[a.host]\n{}\n[b]\npointer_bits = 64\n{K}[b.host]\n{}\n[c]\npointer_bits = 32\n{K}[c.guest]\n{GUEST}",
            host("ta"),
            host("tb")
        ))
        .unwrap();
        assert_eq!(host_row(&arches, "tb").unwrap().0, "b");
        // a guest-only row or an unknown triple: no row
        assert!(host_row(&arches, "tc").is_err());
    }

    #[test]
    fn prebuilt_os_from_soong() {
        // build/soong/android/config.go's shape: GOOS switch, linux arm switching on GOARCH
        let go = "func (c *config) PrebuiltOS() string {\n\tswitch runtime.GOOS {\n\tcase \"linux\":\n\t\tswitch runtime.GOARCH {\n\t\tcase \"amd64\":\n\t\t\treturn \"linux-x86\"\n\t\tcase \"arm64\":\n\t\t\treturn \"linux-arm64\"\n\t\tdefault:\n\t\t\tpanic(1)\n\t\t}\n\tcase \"darwin\":\n\t\treturn \"darwin-x86\"\n\t}\n}\n";
        assert_eq!(linux_prebuilt_os(go).unwrap(), ["linux-x86", "linux-arm64"]);
        assert!(linux_prebuilt_os("func other() {}").is_err());
    }

    #[test]
    fn isa_extensions_past_the_rv64gc_base() {
        assert_eq!(
            super::isa_extensions("rv64gc_zba_zbb").unwrap(),
            ["zba", "zbb"]
        );
        assert!(super::isa_extensions("rv64gcv_zba_zbb").is_err());
        assert!(super::isa_extensions("rv64gc_v").is_err());
        assert!(super::isa_extensions("rv64gc_Zba").is_err());
        assert_eq!(
            super::rustc_target_features("rv64gc_zba_zbb").unwrap(),
            "+zba,+zbb"
        );
        assert_eq!(super::rustc_target_features("rv64gc").unwrap(), "");
    }

    #[test]
    fn isa_closure_adds_the_implied_extensions() {
        // written from the ISA manual's rules (G, M, A, F, D, C), not computed by isa_closure
        let want = [
            "a", "c", "d", "f", "i", "m", "zaamo", "zalrsc", "zba", "zbb", "zca", "zcd", "zicsr",
            "zifencei", "zmmul",
        ];
        let got: Vec<String> = super::isa_closure("rv64gc_zba_zbb")
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn dotted_versions_compare_as_vectors() {
        assert_eq!(super::dotted_version("2.39").unwrap(), [2, 39]);
        assert!(super::dotted_version("2.41").unwrap() > super::dotted_version("2.39").unwrap());
        assert!(super::dotted_version("2.").is_err());
    }

    #[test]
    fn tool_side_is_build_only_off_the_build_machine() {
        // bp2ninja Config.toolSide: Build when HostCross is set (host != build machine), else Host
        assert_eq!(super::tool_side("x86_64", "x86_64"), "host");
        assert_eq!(super::tool_side("riscv64", "x86_64"), "build");
    }

    fn hwui_row() -> super::ModuleFlags {
        super::ModuleFlags {
            module: "libhwui".into(),
            flags: vec!["-mno-relax".into()],
            reason: "r".into(),
        }
    }

    #[test]
    fn cross_target_needs_its_columns_off_the_build_machine() {
        let row = |clang: Option<&str>, sysroot: Option<&str>, isa: Option<&str>| super::Host {
            rust: "t".into(),
            identity: false,
            native_bridge: Vec::new(),
            meson_cpu_family: "m".into(),
            debian: "d".into(),
            archlinux: None,
            soong_prebuilt_os: None,
            isa: isa.map(Into::into),
            clang: clang.map(Into::into),
            sysroot: sysroot.map(Into::into),
            glibc_floor: None,
            cc: isa.map(|_| "cc-row".into()),
            cxx: isa.map(|_| "cxx-row".into()),
            lld: isa.map(|_| "lld-row".into()),
            module_flags: isa.map(|_| vec![hwui_row()]).unwrap_or_default(),
            variants: Default::default(),
        };
        // the build machine's own row is native, whatever it lists
        assert_eq!(
            super::cross_target("x86_64", &row(None, None, None), "x86_64").unwrap(),
            None
        );
        // another arch takes its row's clang, sysroot and isa
        let riscv = row(
            Some("riscv64-linux-gnu"),
            Some("riscv64-sysroot"),
            Some("rv64gc_zba_zbb"),
        );
        assert_eq!(
            super::cross_target("riscv64", &riscv, "x86_64").unwrap(),
            Some(super::CrossTarget {
                clang: "riscv64-linux-gnu".into(),
                sysroot: "riscv64-sysroot".into(),
                isa: "rv64gc_zba_zbb".into(),
                rust: "t".into(),
                cc: "cc-row".into(),
                cxx: "cxx-row".into(),
                module_flags: vec![hwui_row()],
            })
        );
        assert_eq!(
            super::module_flags_arg(&[hwui_row(), hwui_row()]),
            "libhwui=-mno-relax,libhwui=-mno-relax"
        );
        // a cross row without its compiler: an error, never the build machine's compiler
        let mut no_cc = row(Some("c"), Some("s"), Some("rv64gc"));
        no_cc.cc = None;
        assert!(super::cross_target("riscv64", &no_cc, "x86_64").is_err());
        // another arch with no or a partial row: an error, never the build machine's flags
        assert!(super::cross_target("arm64", &row(None, None, None), "x86_64").is_err());
        assert!(
            super::cross_target("riscv64", &row(Some("c"), None, Some("rv64gc")), "x86_64")
                .is_err()
        );
    }

    const GUEST: &str = "android_abis = [\"x\"]\nclang = \"c\"\nqemu_target = \"q\"\n";
    const K: &str = "kernel_arch = \"k\"\nuapi_records = [\"r\"]\n";

    #[test]
    fn kernel_arch_against_bionic() {
        let bp = "cc_library_headers {\n    name: \"libc_uapi_headers\",\n    arch: {\n        a: {\n            export_system_include_dirs: [\"kernel/uapi/asm-ka\"],\n        },\n    },\n}\n\ncc_library_headers {\n    name: \"other\",\n    arch: {\n        a: {\n            export_system_include_dirs: [\"kernel/uapi/asm-wrong\"],\n        },\n    },\n}\n";
        let row = |k: &str| {
            parse(&format!(
                "[a]\npointer_bits = 32\nkernel_arch = \"{k}\"\nuapi_records = [\"r\"]\n[a.guest]\n{GUEST}"
            ))
            .unwrap()
        };
        kernel_arch_matches(bp, &row("ka")).unwrap();
        // another module's block does not count
        assert!(kernel_arch_matches(bp, &row("wrong")).is_err());
    }

    fn err(text: &str) -> String {
        format!("{:#}", parse(text).expect_err("should be rejected"))
    }

    #[test]
    fn minimal_guest_row() {
        let arches = parse(&format!("[a]\npointer_bits = 32\n{K}[a.guest]\n{GUEST}")).unwrap();
        assert_eq!(arches["a"].pointer_bits, 32);
        assert!(arches["a"].host.is_none());
    }

    /// rustc's `--print cfg` lines (format: rustc book, "Conditional compilation"; armv7-linux-androideabi prints `target_arch="arm"`).
    #[test]
    fn target_arch_from_rustc_cfg() {
        let cfg =
            "debug_assertions\ntarget_abi=\"eabi\"\ntarget_arch=\"arm\"\ntarget_os=\"android\"\n";
        assert_eq!(target_arch_of(cfg).as_deref(), Some("arm"));
        assert_eq!(target_arch_of("target_os=\"linux\"\n"), None);
    }

    #[test]
    fn qemu_target_is_the_guest_column() {
        let arches = parse(&format!(
            "[a]\npointer_bits = 64\n{K}[a.guest]\nandroid_abis = [\"x\"]\nclang = \"c\"\nqemu_target = \"aarch64\"\n[b]\npointer_bits = 64\n{K}[b.host]\nrust = \"t\"\nmeson_cpu_family = \"m\"\ndebian = \"d\"\n"
        ))
        .unwrap();
        assert_eq!(qemu_target(&arches, "a").unwrap(), "aarch64");
        // a host-only row has no QEMU target, an unknown name no row
        assert!(qemu_target(&arches, "b").is_err());
        assert!(qemu_target(&arches, "c").is_err());
    }

    #[test]
    fn native_bridge_names_a_guest_row_with_an_engine() {
        // arch.rs's engine rows as written: one `isa:` literal per Row
        let engines = engine_isas(
            "const AARCH64: Row = Row {\n    isa: \"arm64\",\n    pointer_bits: 64,\n};\nconst ARM: Row = Row { isa: \"arm\", pointer_bits: 32 };\n",
        )
        .unwrap();
        assert_eq!(
            engines.iter().map(String::as_str).collect::<Vec<_>>(),
            ["arm", "arm64"]
        );
        assert!(engine_isas("struct Row { isa: &'static str }").is_err());
        // riscv64 host with the given native_bridge; guests arm64, x86 (no engine), riscv64 (its own row)
        let text = |bridge: &str| {
            parse(&format!(
                "[arm64]\npointer_bits = 64\n{K}[arm64.guest]\nandroid_abis = [\"arm64-v8a\"]\nclang = \"c\"\nqemu_target = \"aarch64\"\n[x86]\npointer_bits = 32\n{K}[x86.guest]\nandroid_abis = [\"x86\"]\nclang = \"c\"\nqemu_target = \"i386\"\n[riscv64]\npointer_bits = 64\n{K}[riscv64.host]\nrust = \"t\"\nmeson_cpu_family = \"m\"\ndebian = \"d\"\nnative_bridge = [{bridge}]\n[riscv64.guest]\nandroid_abis = [\"riscv64\"]\nclang = \"c\"\nqemu_target = \"riscv64\"\n"
            ))
            .unwrap()
        };
        native_bridge_problems(&text("\"arm64\""), &engines).unwrap();
        native_bridge_problems(&text(""), &engines).unwrap();
        // x86 is a guest row, but no engine runs it
        assert!(native_bridge_problems(&text("\"x86\""), &engines).is_err());
        // no such row, its own row, a repeat
        assert!(native_bridge_problems(&text("\"mips\""), &engines).is_err());
        assert!(native_bridge_problems(&text("\"riscv64\""), &engines).is_err());
        assert!(native_bridge_problems(&text("\"arm64\", \"arm64\""), &engines).is_err());
    }

    #[test]
    fn row_without_role() {
        assert!(err(&format!("[a]\npointer_bits = 64\n{K}")).contains("neither"));
    }

    #[test]
    fn uapi_records_column_is_required() {
        let text = format!("[a]\npointer_bits = 32\nkernel_arch = \"k\"\n[a.guest]\n{GUEST}");
        assert!(err(&text).contains("uapi_records"));
    }

    #[test]
    fn odd_pointer_width() {
        let text = format!("[a]\npointer_bits = 48\n{K}[a.guest]\n{GUEST}");
        assert!(err(&text).contains("pointer_bits 48"));
    }

    #[test]
    fn unknown_column() {
        let text = format!("[a]\npointer_bits = 64\n{K}priority = 1\n[a.guest]\n{GUEST}");
        assert!(err(&text).contains("unknown field `priority`"));
    }

    #[test]
    fn abi_in_two_rows() {
        let text = format!(
            "[a]\npointer_bits = 64\n{K}[a.guest]\n{GUEST}[b]\npointer_bits = 64\n{K}[b.guest]\n{GUEST}"
        );
        assert!(err(&text).contains("listed by both a and b"));
    }

    #[test]
    fn toolchain_columns_go_with_isa() {
        let host = "[a]\npointer_bits = 64\nkernel_arch = \"k\"\nuapi_records = [\"r\"]\n[a.host]\nrust = \"t\"\nmeson_cpu_family = \"m\"\ndebian = \"d\"\n";
        let cross = "isa = \"rv64gc\"\nglibc_floor = \"2.39\"\n";
        let tc = "cc = \"c\"\ncxx = \"x\"\nlld = \"l\"\n";
        let row = |reason: &str| {
            format!(
                "[[a.host.module_flags]]\nmodule = \"m\"\nflags = [\"-mno-relax\"]\nreason = \"{reason}\"\n"
            )
        };
        parse(&format!("{host}{cross}{tc}{}", row("measured"))).unwrap();
        assert!(err(&format!("{host}{cross}{tc}{}", row(" "))).contains("must be non-empty"));
        // a cross host without its compiler rows
        assert!(err(&format!("{host}{cross}")).contains("cc, cxx and lld go with isa"));
        // the build machine (no isa) takes deps.toml clang: no toolchain columns, no module_flags
        assert!(err(&format!("{host}{tc}")).contains("go with isa"));
        assert!(err(&format!("{host}{}", row("m"))).contains("go with isa"));
    }

    #[test]
    fn variant_is_a_second_host_of_the_arch() {
        let host = "[a]\npointer_bits = 64\nkernel_arch = \"k\"\nuapi_records = [\"r\"]\n[a.host]\nrust = \"t\"\nmeson_cpu_family = \"m\"\ndebian = \"d\"\n";
        let cross = "isa = \"rv64gc_zba_zbb\"\nglibc_floor = \"2.39\"\nclang = \"a-l\"\nsysroot = \"s\"\ncc = \"c\"\ncxx = \"x\"\nlld = \"l\"\n";
        let variant = |v: &str, isa: &str| format!("[a.host.variants.{v}]\nisa = \"{isa}\"\n");
        let arches = parse(&format!("{host}{cross}{}", variant("gc", "rv64gc"))).unwrap();
        let names: Vec<String> = super::hosts(&arches).into_iter().map(|h| h.name).collect();
        assert_eq!(names, ["a", "a-gc"]);
        let gc = super::host(&arches, "a-gc").unwrap();
        // the variant's isa, every other column the row's; Soong and the guest side see the arch
        assert_eq!(
            (gc.arch_name, gc.host.isa.as_deref(), gc.host.cc.as_deref()),
            ("a", Some("rv64gc"), Some("c"))
        );
        assert_eq!(
            super::host(&arches, "a").unwrap().host.isa.as_deref(),
            Some("rv64gc_zba_zbb")
        );
        assert!(super::host(&arches, "a-zz").is_err());
        let gc_target = super::cross_target("a-gc", &gc.host, "b").unwrap().unwrap();
        assert_eq!(gc_target.isa, "rv64gc");
        // refused: a variant of the build machine, the row's own isa, a name that is no directory-safe word
        assert!(
            err(&format!("{host}{}", variant("gc", "rv64gc"))).contains("only on a cross host")
        );
        assert!(
            err(&format!("{host}{cross}{}", variant("gc", "rv64gc_zba_zbb"))).contains("same isa")
        );
        assert!(err(&format!("{host}{cross}{}", variant("G_c", "rv64gc"))).contains("[a-z0-9]+"));
    }
}
