// SPDX-License-Identifier: AGPL-3.0-or-later
//! The build-path prefix maps of every compile that ends up in a shipped binary (`cargo xtask dist`): one table, rendered for the converter's C/C++ and Rust compiles (bp2ninja `-path-map`), for cargo's rustc and for cc-rs build scripts.
//! Strings the compilers embed (`__FILE__`, assert and panic locations, DWARF) would otherwise name the build machine's home; the dist gate (xtask-harness dist_gate.rs) fails on any file that does.
//! Soong needs none: it compiles from the tree root with relative paths and maps only `/proc/self/cwd`. This build names absolute paths, so the prefixes are mapped instead.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, ensure};
use atl_layout::Layout;

/// What the workspace maps to: `<workspace>/src/aosp/...` -> `/atl/src/aosp/...`, `<workspace>/out/build/...` -> `/atl/out/build/...`.
const WORKSPACE_TO: &str = "/atl";
/// What cargo's home (registry sources) maps to.
const CARGO_TO: &str = "/cargo";

/// One prefix map, of every C/C++/assembler and Rust compile.
#[derive(Debug, PartialEq, Eq)]
pub struct Map {
    pub from: PathBuf,
    pub to: &'static str,
}

/// The table, general first and specific last: clang and rustc let the last matching pair win.
/// ! No row names the checkout: flags enter every cargo fingerprint and compiler-cache key, so a per-checkout one recompiles every unit of a base in each new checkout. The workspace row covers the checkouts below it:
/// the converter's edges name `out::CHECKOUT` (one string in every checkout), cargo compiles our crates by relative paths, and what is left (cc-rs C++, debug info's directory) reads `/atl/wt/<task>`, no build machine path either.
pub fn table(workspace: &Path, cargo_home: Option<&Path>) -> Result<Vec<Map>> {
    let mut maps = vec![Map {
        from: workspace.to_owned(),
        to: WORKSPACE_TO,
    }];
    if let Some(home) = cargo_home {
        // C too: cc-rs build scripts compile registry C++ (cxx's cxx.cc), whose `__FILE__` names it
        maps.push(Map {
            from: home.to_owned(),
            to: CARGO_TO,
        });
    }
    // flags are whitespace-split lists (RUSTFLAGS, CFLAGS): a path with a space would reach the compiler as two arguments
    for m in &maps {
        ensure!(
            !m.from.to_string_lossy().contains(char::is_whitespace),
            "path map source {} has whitespace",
            m.from.display()
        );
    }
    Ok(maps)
}

/// The table of the workspace of the checkout at `root`.
pub fn of(root: &Path) -> Result<Vec<Map>> {
    let layout = Layout::of(root)?;
    table(
        layout.workspace(),
        crate::cargo_lock::cargo_home().as_deref(),
    )
}

/// The table's `FROM=TO` pairs, each after `flag`.
fn flags(root: &Path, flag: &str) -> Result<Vec<String>> {
    Ok(of(root)?
        .iter()
        .map(|m| format!("{flag}{}={}", m.from.display(), m.to))
        .collect())
}

/// The converter's `-path-map FROM=TO` arguments (bp2ninja pathmap.go), for its C/C++ and Rust compiles.
pub fn converter_args(root: &Path) -> Result<Vec<String>> {
    Ok(flags(root, "")?
        .into_iter()
        .flat_map(|p| ["-path-map".to_owned(), p])
        .collect())
}

/// `-ffile-prefix-map` flags of a C/C++ compile outside the converter (cc-rs build scripts, CMake, meson).
pub fn clang_flags(root: &Path) -> Result<Vec<String>> {
    flags(root, "-ffile-prefix-map=")
}

/// `--remap-path-prefix` flags of a cargo rustc compile.
pub fn rust_flags(root: &Path) -> Result<Vec<String>> {
    flags(root, "--remap-path-prefix=")
}

/// The environment of a cargo build of shipped code: `CARGO_BUILD_RUSTFLAGS` (cargo's lowest-precedence rustflags: a target's own `RUSTFLAGS` / `target.<triple>.rustflags` replaces it, so those carry [`rust_flags`] themselves: cross.rs, packages.rs) and the cc-rs / cmake-rs flags of build scripts.
pub fn cargo_env(root: &Path) -> Result<[(&'static str, String); 3]> {
    let c = clang_flags(root)?.join(" ");
    Ok([
        ("CARGO_BUILD_RUSTFLAGS", rust_flags(root)?.join(" ")),
        ("CFLAGS", c.clone()),
        ("CXXFLAGS", c),
    ])
}

/// [`cargo_env`] on `cmd`.
pub fn apply(cmd: &mut Command, root: &Path) -> Result<()> {
    cmd.envs(cargo_env(root)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Order is the contract: the last matching pair wins in both compilers.
    #[test]
    fn table_is_general_first() {
        let maps = table(Path::new("/h/atl-next"), Some(Path::new("/h/.cargo"))).expect("a table");
        let rows: Vec<_> = maps.iter().map(|m| (m.from.as_path(), m.to)).collect();
        assert_eq!(
            rows,
            [
                (Path::new("/h/atl-next"), "/atl"),
                (Path::new("/h/.cargo"), "/cargo"),
            ]
        );
    }

    /// Every rendered flag is equal in two checkouts of one workspace: a flag naming the checkout makes each cargo unit and cache key its own.
    #[test]
    fn flags_are_equal_in_every_checkout() {
        let (main, wt) = crate::tests::repo_and_worktree("path-maps");
        assert_eq!(
            cargo_env(&main).expect("main"),
            cargo_env(&wt).expect("worktree")
        );
        assert_eq!(
            converter_args(&main).expect("main"),
            converter_args(&wt).expect("worktree")
        );
        std::fs::remove_dir_all(main.parent().expect("the test's dir")).expect("cleanup");
    }

    #[test]
    fn whitespace_in_a_source_is_refused() {
        let err = table(Path::new("/h/my work"), None).expect_err("whitespace");
        assert!(err.to_string().contains("whitespace"), "{err}");
    }
}
