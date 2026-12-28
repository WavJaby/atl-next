// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cargo xtask cross --arch <name> [--execute] -- <cargo args>`: runs cargo for another arch of arches.toml.
//! The Rust target, the ISA flags (`rustc -C target-feature`), the link driver (the `clang` deps row's binary)
//! and the sysroot (a `sysroot_debs` row, fetched by `xtask deps --fetch`) all come from that arch's
//! `[<arch>.host]` row, so no arch name or flag is written here. Dry run by default: prints the environment and the command.
//! `--target` goes right after the cargo subcommand, so harness arguments after a `--` in the cargo arguments stay theirs.
//! Test binaries land in `target/<triple>/debug/deps/` of the checkout.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};

use crate::unit_use::{self, Echo, Units};
use crate::{arches, deps};

#[derive(clap::Args)]
pub struct Args {
    /// The arch of arches.toml to build for: its `[<arch>.host]` row names the target.
    #[arg(long)]
    arch: String,
    /// Runs cargo. Without it: prints the environment and the command.
    #[arg(long)]
    execute: bool,
    /// Cargo arguments, subcommand first: `test --no-run -p atl-layout`.
    #[arg(last = true, required = true)]
    cargo: Vec<String>,
}

/// The environment cargo runs with, and its arguments.
struct Plan {
    env: Vec<(String, String)>,
    args: Vec<String>,
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let plan = plan(root, &args.arch, &args.cargo)?;
    for (key, value) in &plan.env {
        println!("{key}={value}");
    }
    println!("cargo {}", plan.args.join(" "));
    if !args.execute {
        println!("dry run: --execute runs it");
        return Ok(ExitCode::SUCCESS);
    }
    let mut cargo = crate::cargo_command();
    cargo.current_dir(root).args(&plan.args);
    for (key, value) in &plan.env {
        cargo.env(key, value);
    }
    // only the build-like subcommands take --message-format; the others run unrecorded
    let units = match plan.args.first().map(String::as_str) {
        Some("build" | "check" | "clippy" | "run" | "test" | "bench") => Units::Recorded,
        _ => Units::Plain,
    };
    let status = unit_use::run(&mut cargo, units, Echo::Both)
        .context("running cargo")?
        .status;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// A cross host's cargo target: its rust triple, and the environment cargo runs for it (linker, RUSTFLAGS).
pub struct CargoTarget {
    pub triple: String,
    pub env: Vec<(String, String)>,
    /// The RUSTFLAGS of `env`, one flag per item: for a caller that sets the target's rustflags through `--config` (packages.rs).
    pub rustflags: Vec<String>,
    /// The cc-rs part of `env` (compiler + flags per target): for a caller that sets linker and rustflags itself.
    pub cc_env: Vec<(String, String)>,
}

/// The cargo target of cross host `arch`, once its rows are satisfied. `cross` runs cargo with it; `native` builds the host's crates with it.
pub fn cargo_target(root: &Path, arch: &str) -> Result<CargoTarget> {
    let arches = arches::load(root)?;
    let row = arches::host(&arches, arch)?;
    let host = &row.host;
    let (Some(isa), Some(clang), Some(sysroot), Some(cc)) =
        (&host.isa, &host.clang, &host.sysroot, &host.cc)
    else {
        bail!(
            "{}: [{arch}.host] has no isa, clang, sysroot and cc: not a cross target",
            arches::FILE
        );
    };
    // the cross rows (sysroot, rust std) first: a missing one names its fetch or `rustup target add` command
    let problems = deps::host_rows_problems(root, arch)?;
    ensure!(
        problems.is_empty(),
        "cross host {arch}: {}",
        problems.join("; ")
    );
    let sysroot = deps::sysroot_root(root, sysroot)?;
    let [lib, _] = sysroot_lib_dirs(&sysroot, clang);
    ensure!(lib.is_dir(), "sysroot has no {}", lib.display());
    // RUSTFLAGS is split on whitespace: a path with a space would reach the linker as two arguments.
    ensure!(
        !sysroot.to_string_lossy().contains(char::is_whitespace),
        "sysroot path {} has whitespace",
        sysroot.display()
    );
    // this target's RUSTFLAGS replace CARGO_BUILD_RUSTFLAGS, and its CFLAGS_<triple> the generic CFLAGS (path_maps::cargo_env): the build-path maps ride in both
    let rustflags = format!(
        "{} {}",
        rustflags(&arches::rustc_target_features(isa)?, clang, &sysroot, &lib),
        crate::path_maps::rust_flags(root)?.join(" ")
    );
    // the host's own compiler links its crates, as it links the converter's modules
    let driver = deps::binary(root, cc)?;
    let cxx = host
        .cxx
        .as_ref()
        .with_context(|| format!("{}: [{arch}.host] has no cxx", arches::FILE))?;
    // build scripts compiling C/C++ through cc-rs (link-cplusplus, ...) take the same compiler, target, sysroot and ISA as the converter's modules
    let cflags = format!(
        "--target={clang} --sysroot={} -march={isa} {}",
        sysroot.display(),
        crate::path_maps::clang_flags(root)?.join(" ")
    );
    // C++: the sysroot's libc++, selected as the converter selects it for its host modules (upstream.rs `toolchain_cache`, bp2ninja stl.go); cc-rs links it by CXXSTDLIB
    let libcxx = atl_layout::libcxx_dir(&sysroot)?;
    let cc_env = vec![
        (cc_key("CC", &host.rust), driver.clone()),
        (cc_key("CXX", &host.rust), deps::binary(root, cxx)?),
        (cc_key("CFLAGS", &host.rust), cflags.clone()),
        (
            cc_key("CXXFLAGS", &host.rust),
            format!("{cflags} -nostdinc++ -isystem {}", libcxx.display()),
        ),
        (cc_key("CXXSTDLIB", &host.rust), "c++".to_owned()),
    ];
    let mut cc_env = cc_env;
    // bindgen's libclang (libspa-sys, ...) parses the target's headers: without the sysroot it reads the build machine's /usr/include and misses the target's bits/ headers (bindgen `BINDGEN_EXTRA_CLANG_ARGS_<triple>`)
    cc_env.push((
        cc_key("BINDGEN_EXTRA_CLANG_ARGS", &host.rust),
        format!("--target={clang} --sysroot={}", sysroot.display()),
    ));
    // the pkg-config crate's per-target keys (pkg-config-rs `targeted_env_var`): a set sysroot allows the cross query
    for (k, v) in pkg_config_env(&sysroot, clang) {
        cc_env.push((cc_key(k, &host.rust), v));
    }
    let mut env = vec![
        (env_key(&host.rust, "LINKER"), driver),
        (env_key(&host.rust, "RUSTFLAGS"), rustflags.clone()),
    ];
    env.extend(cc_env.iter().cloned());
    Ok(CargoTarget {
        triple: host.rust.clone(),
        rustflags: rustflags.split_whitespace().map(str::to_owned).collect(),
        env,
        cc_env,
    })
}

/// pkg-config confined to `sysroot` for clang triple `clang`: (PKG_CONFIG_SYSROOT_DIR, PKG_CONFIG_LIBDIR) values; only the sysroot's .pc files are read, every dir answered is under it. Callers also clear PKG_CONFIG_PATH or use per-target keys.
pub fn pkg_config_env(sysroot: &Path, clang: &str) -> [(&'static str, String); 2] {
    [
        ("PKG_CONFIG_SYSROOT_DIR", sysroot.display().to_string()),
        (
            "PKG_CONFIG_LIBDIR",
            format!(
                "{0}/usr/lib/{clang}/pkgconfig:{0}/usr/share/pkgconfig",
                sysroot.display()
            ),
        ),
    ]
}

/// cc-rs's per-target environment key, `<VAR>_<triple with _>` (cc-rs `getenv_with_target_prefixes`).
fn cc_key(var: &str, triple: &str) -> String {
    format!("{var}_{}", triple.replace(['-', '.'], "_"))
}

fn plan(root: &Path, arch: &str, cargo: &[String]) -> Result<Plan> {
    let target = cargo_target(root, arch)?;
    Ok(Plan {
        args: with_target(cargo, &target.triple)?,
        env: target.env,
    })
}

/// `CARGO_TARGET_<TRIPLE>_<SUFFIX>`: cargo's per-target environment key.
fn env_key(triple: &str, suffix: &str) -> String {
    format!(
        "CARGO_TARGET_{}_{suffix}",
        triple.to_ascii_uppercase().replace(['-', '.'], "_")
    )
}

/// A sysroot's library dirs for the clang triple `clang`: `usr/<clang>/lib` (glibc's runtime; cargo_target's -L) and `usr/lib/<clang>` (the multiarch dir). isa_gate resolves DT_NEEDED names in both.
pub fn sysroot_lib_dirs(sysroot: &Path, clang: &str) -> [PathBuf; 2] {
    [
        sysroot.join("usr").join(clang).join("lib"),
        sysroot.join("usr").join("lib").join(clang),
    ]
}

/// The RUSTFLAGS of a cross link: the ISA features for rustc (arches::rustc_target_features), then the clang triple, lld and the sysroot for the linker. Relaxation stays clang's default, as in AOSP (module_flags rows name Android.bp modules, no crate).
fn rustflags(features: &str, clang: &str, sysroot: &Path, lib: &Path) -> String {
    format!(
        "-C target-feature={features} -C link-arg=--target={clang} -C link-arg=-fuse-ld=lld -C link-arg=--sysroot={} -C link-arg=-L{}",
        sysroot.display(),
        lib.display()
    )
}

/// `cargo <subcommand> ...` with `--target <triple>` inserted after the subcommand.
fn with_target(cargo: &[String], triple: &str) -> Result<Vec<String>> {
    ensure!(
        !cargo
            .iter()
            .any(|a| a == "--target" || a.starts_with("--target=")),
        "cross sets --target from arches.toml; drop it from the cargo arguments"
    );
    let mut args = cargo.to_vec();
    args.insert(1, triple.to_owned());
    args.insert(1, "--target".to_owned());
    Ok(args)
}

/// The `crates/` packages holding `arch`-only code: a `src/` file of the package (tracked or new, non-ignored) names `target_arch = "<arch>"`.
/// Found by scan, so no crate list is written; a package with that code in `tests/` only is not named (the step checks lib + bins).
pub fn arch_crates(root: &Path, arch: &str) -> Result<Vec<String>> {
    let tree = crate::spdx::Tree::load(root)?;
    let texts =
        tree.texts(|p| p.starts_with("crates/") && p.contains("/src/") && p.ends_with(".rs"))?;
    let named: Vec<&str> = texts
        .iter()
        .filter(|(_, text)| names_arch(text, arch))
        .map(|(file, _)| *file)
        .collect();
    #[derive(serde::Deserialize)]
    struct Metadata {
        packages: Vec<Manifest>,
    }
    #[derive(serde::Deserialize)]
    struct Manifest {
        name: String,
        manifest_path: PathBuf,
    }
    let json = crate::packages::workspace_metadata(root)?;
    let meta: Metadata = serde_json::from_str(&json).context("parsing cargo metadata")?;
    let packages: Vec<(String, String)> = meta
        .packages
        .into_iter()
        .filter_map(|p| {
            let dir = p
                .manifest_path
                .parent()?
                .strip_prefix(root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            dir.starts_with("crates/").then_some((p.name, dir))
        })
        .collect();
    Ok(owners(&named, &packages))
}

/// Whether `text` holds `target_arch = "<arch>"` (a `cfg` or `cfg!` predicate, spacing free).
fn names_arch(text: &str, arch: &str) -> bool {
    text.match_indices("target_arch").any(|(at, _)| {
        text[at + "target_arch".len()..]
            .trim_start()
            .strip_prefix('=')
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('"'))
            .and_then(|rest| rest.strip_prefix(arch))
            .is_some_and(|rest| rest.starts_with('"'))
    })
}

/// The package owning each file: the one whose dir is the file's longest prefix; sorted, once each.
fn owners(files: &[&str], packages: &[(String, String)]) -> Vec<String> {
    let mut named = std::collections::BTreeSet::new();
    for file in files {
        let owner = packages
            .iter()
            .filter(|(_, dir)| file.starts_with(&format!("{dir}/")))
            .max_by_key(|(_, dir)| dir.len());
        if let Some((name, _)) = owner {
            named.insert(name.clone());
        }
    }
    named.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn env_keys_follow_cargo_naming() {
        assert_eq!(
            env_key("riscv64gc-unknown-linux-gnu", "LINKER"),
            "CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_GNU_LINKER"
        );
    }

    #[test]
    fn arch_cfg_names_the_arch_only() {
        assert!(names_arch(r#"#[cfg(target_arch = "riscv64")]"#, "riscv64"));
        assert!(names_arch(
            r#"if cfg!(target_arch="riscv64") {}"#,
            "riscv64"
        ));
        assert!(names_arch(
            r#"any(target_arch = "x86_64", target_arch = "riscv64")"#,
            "riscv64"
        ));
        assert!(!names_arch(
            r#"#[cfg(target_arch = "riscv64gc")]"#,
            "riscv64"
        ));
        assert!(!names_arch("`target_arch` of the host", "riscv64"));
        assert!(!names_arch(
            r#"cfg(not(target_arch = "x86_64"))"#,
            "riscv64"
        ));
    }

    #[test]
    fn a_file_belongs_to_its_longest_package_dir() {
        let packages = [
            ("atl-native".to_owned(), "crates/atl-native".to_owned()),
            (
                "atl-native-bridge".to_owned(),
                "crates/atl-native-bridge".to_owned(),
            ),
        ];
        let files = [
            "crates/atl-native-bridge/src/engine/dispatch/riscv64.rs",
            "crates/atl-native/src/lib.rs",
            "xtask/src/lib.rs",
        ];
        assert_eq!(
            owners(&files, &packages),
            ["atl-native", "atl-native-bridge"]
        );
    }

    #[test]
    fn rustflags_carry_isa_and_link_driver() {
        let flags = rustflags(
            "+zba,+zbb",
            "riscv64-linux-gnu",
            Path::new("/s"),
            Path::new("/s/usr/riscv64-linux-gnu/lib"),
        );
        assert_eq!(
            flags,
            "-C target-feature=+zba,+zbb -C link-arg=--target=riscv64-linux-gnu -C link-arg=-fuse-ld=lld -C link-arg=--sysroot=/s -C link-arg=-L/s/usr/riscv64-linux-gnu/lib"
        );
    }

    #[test]
    fn target_goes_after_the_subcommand() {
        let cargo: Vec<String> = ["test", "--no-run", "-p", "x", "--", "--ignored"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            with_target(&cargo, "T").unwrap(),
            [
                "test",
                "--target",
                "T",
                "--no-run",
                "-p",
                "x",
                "--",
                "--ignored"
            ]
        );
        assert!(with_target(&["build".to_owned(), "--target=T".to_owned()], "T").is_err());
    }
}
