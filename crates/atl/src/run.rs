// SPDX-License-Identifier: AGPL-3.0-or-later
//! `atl run <package | file.apk [splits...]>`: the launch of an install root's atld.
//! The runtime root and the package file live in `<data root>/run/`: the data root's lock admits one atld, so the dir is never shared.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
use atl_specialize::Landlock;
use serde::Serialize;

use crate::argv::{Session, atld_argv};
use crate::table::Input;
use crate::tree::Tree;

/// What `atl run` was asked to start.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// An installed package (the data root already holds it).
    Package(String),
    /// An APK (base first, then its splits): installed or updated at start, then launched.
    Apk {
        files: Vec<PathBuf>,
        package: String,
    },
}

impl Target {
    /// `what` is a package name, or the base APK; `splits` follow a base APK only.
    pub fn parse(what: &str, splits: &[PathBuf]) -> Result<Target> {
        let path = Path::new(what);
        if what.ends_with(".apk") || path.is_file() {
            let package = apk_package(path)?;
            let mut files = vec![std::path::absolute(path)?];
            for s in splits {
                files.push(std::path::absolute(s)?);
            }
            return Ok(Target::Apk { files, package });
        }
        ensure!(
            atl_android_paths::valid_package_name(what),
            "`{what}` is neither a package name nor an APK file"
        );
        ensure!(
            splits.is_empty(),
            "split APKs follow a base APK, not a package name"
        );
        Ok(Target::Package(what.to_owned()))
    }

    pub fn package(&self) -> &str {
        match self {
            Target::Package(p) => p,
            Target::Apk { package, .. } => package,
        }
    }
}

/// The package name of an APK: its AndroidManifest.xml's `<manifest package>`.
fn apk_package(apk: &Path) -> Result<String> {
    let file = std::fs::File::open(apk).with_context(|| format!("opening {}", apk.display()))?;
    let mut zip =
        zip::ZipArchive::new(file).with_context(|| format!("{}: not an APK", apk.display()))?;
    let mut manifest = Vec::new();
    zip.by_name("AndroidManifest.xml")
        .with_context(|| format!("{}: no AndroidManifest.xml", apk.display()))?
        .read_to_end(&mut manifest)?;
    atl_apk_sig::manifest_package(&manifest).with_context(|| format!("{}: manifest", apk.display()))
}

/// atld's `--package` file.
#[derive(Serialize)]
struct PackageSource {
    files: Vec<PackageFile>,
}

#[derive(Serialize)]
struct PackageFile {
    path: PathBuf,
}

/// atld's program and arguments for `target` on the install root `install` with `data_root`, the desktop home `desktop_home` (`atl run --desktop-home`), the Landlock layer `landlock` (`atl run --landlock`), the key tilt `tilt_keys` (`atl run --tilt-keys`) and the debug overlay's start state `debug_overlay` (`atl run --debug-overlay`): stamps the data root, writes the package file, composes the command.
pub fn plan(
    install: &Path,
    data_root: &Path,
    desktop_home: Option<std::ffi::OsString>,
    target: &Target,
    landlock: Landlock,
    tilt_keys: TiltKeys,
    debug_overlay: OverlayMode,
) -> Result<(PathBuf, Vec<std::ffi::OsString>)> {
    let tree = Tree::at_root(install)?;
    atl_data_root::stamp(data_root)?;
    let run_dir = data_root.join("run");
    std::fs::create_dir_all(&run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    let mut session = Session::product(run_dir.join("root"), data_root.to_path_buf());
    session.desktop_home = desktop_home;
    session.landlock = landlock;
    session.tilt_keys = tilt_keys;
    session.debug_overlay = debug_overlay;
    session.launch = Some(target.package().to_owned());
    if let Target::Apk { files, .. } = target {
        let file = run_dir.join("package-0.json");
        let source = PackageSource {
            files: files
                .iter()
                .map(|path| PackageFile { path: path.clone() })
                .collect(),
        };
        std::fs::write(&file, serde_json::to_vec_pretty(&source)?)
            .with_context(|| format!("writing {}", file.display()))?;
        session.packages.push(file);
    }
    let atld = tree.path(Input::Atld)?.to_path_buf();
    Ok((atld, atld_argv(&tree, &session)?))
}

/// The install root of the running `atl`: `<root>/bin/atl`.
pub fn install_root() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("the atl binary's path")?;
    match exe.parent().and_then(Path::parent) {
        Some(root) => Ok(root.to_path_buf()),
        None => bail!("{}: not below an install root's bin/", exe.display()),
    }
}
