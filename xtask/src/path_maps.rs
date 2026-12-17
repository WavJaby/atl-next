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
/// What the checkout maps to: the main checkout and every worktree look the same in the binary.
const CHECKOUT_TO: &str = "/atl/repo";

/// One prefix map; `c` = also applied to C/C++/assembler compiles.
/// The C side never carries the checkout map: it differs per task, so a per-checkout flag would make every compiler-cache key differ between checkouts, and the C sources (AOSP, upstreams, the generated tree, registry crates) lie under the workspace's shared dirs or cargo's home.
#[derive(Debug, PartialEq, Eq)]
pub struct Map {
    pub from: PathBuf,
    pub to: &'static str,
    pub c: bool,
}

/// The table, general first and specific last: clang and rustc let the last matching pair win, so the checkout (inside the workspace) overrides the workspace map.
pub fn table(workspace: &Path, cargo_home: Option<&Path>, checkout: &Path) -> Result<Vec<Map>> {
    let mut maps = vec![Map {
        from: workspace.to_owned(),
        to: WORKSPACE_TO,
        c: true,
    }];
    if let Some(home) = cargo_home {
        // C too: cc-rs build scripts compile registry C++ (cxx's cxx.cc), whose `__FILE__` names it; one path per machine, so the cache keys stay equal across checkouts
        maps.push(Map {
            from: home.to_owned(),
            to: CARGO_TO,
            c: true,
        });
    }
    maps.push(Map {
        from: checkout.to_owned(),
        to: CHECKOUT_TO,
        c: false,
    });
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

/// The table of the checkout at `root`.
pub fn of(root: &Path) -> Result<Vec<Map>> {
    let layout = Layout::of(root)?;
    table(
        layout.workspace(),
        crate::cargo_lock::cargo_home().as_deref(),
        root,
    )
}

fn pair(m: &Map) -> String {
    format!("{}={}", m.from.display(), m.to)
}

/// The converter's `-path-map FROM=TO` arguments (bp2ninja pathmap.go): the C-side maps, which its Rust compiles take too (AOSP's Rust modules); never the checkout's.
pub fn converter_args(root: &Path) -> Result<Vec<String>> {
    Ok(of(root)?
        .iter()
        .filter(|m| m.c)
        .flat_map(|m| ["-path-map".to_owned(), pair(m)])
        .collect())
}

/// `-ffile-prefix-map` flags of a C/C++ compile outside the converter (cc-rs build scripts, CMake, meson).
pub fn clang_flags(root: &Path) -> Result<Vec<String>> {
    Ok(of(root)?
        .iter()
        .filter(|m| m.c)
        .map(|m| format!("-ffile-prefix-map={}", pair(m)))
        .collect())
}

/// `--remap-path-prefix` flags of a rustc compile: the whole table.
pub fn rust_flags(root: &Path) -> Result<Vec<String>> {
    Ok(of(root)?
        .iter()
        .map(|m| format!("--remap-path-prefix={}", pair(m)))
        .collect())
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

    fn sample() -> Vec<Map> {
        table(
            Path::new("/h/atl-next"),
            Some(Path::new("/h/.cargo")),
            Path::new("/h/atl-next/wt/task"),
        )
        .expect("a table")
    }

    /// Order is the contract: the last matching pair wins in both compilers, so the checkout (inside the workspace) comes after it.
    #[test]
    fn table_is_general_first() {
        let from: Vec<_> = sample().iter().map(|m| m.from.clone()).collect();
        assert_eq!(
            from,
            [
                Path::new("/h/atl-next"),
                Path::new("/h/.cargo"),
                Path::new("/h/atl-next/wt/task")
            ]
        );
    }

    /// The C side carries the maps every checkout shares (compiler-cache keys stay equal across checkouts), never the checkout's; Rust carries all three.
    #[test]
    fn c_side_has_no_checkout_map() {
        let maps = sample();
        let c: Vec<_> = maps.iter().filter(|m| m.c).map(pair).collect();
        assert_eq!(c, ["/h/atl-next=/atl", "/h/.cargo=/cargo"]);
        let rust: Vec<_> = maps.iter().map(pair).collect();
        assert_eq!(
            rust,
            [
                "/h/atl-next=/atl",
                "/h/.cargo=/cargo",
                "/h/atl-next/wt/task=/atl/repo"
            ]
        );
    }

    #[test]
    fn whitespace_in_a_source_is_refused() {
        let err = table(Path::new("/h/my work"), None, Path::new("/h/my work/repo"))
            .expect_err("whitespace");
        assert!(err.to_string().contains("whitespace"), "{err}");
    }
}
