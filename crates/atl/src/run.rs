// SPDX-License-Identifier: AGPL-3.0-or-later
//! `atl run <package[/class] | file.apk [splits...]>` and `atl start`: the launch of an install root's atld, where none holds the data root yet ([`crate::attach`]).
//! The runtime root and the package file live in `<data root>/run/`: the data root's lock admits one atld, so the dir is never shared.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use atl_data_root::holder::{IdleExit, IdleExitArg};
use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
use atl_specialize::Landlock;
use serde::Serialize;

use crate::argv::{BlockAds, InAppPurchases, Session, atld_argv};
use crate::table::Input;
use crate::tree::Tree;

/// What `atl run` was asked to start.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// An installed package (the data root already holds it): its launcher activity, or the one `class` names (fully qualified; the entry of an app's second or later launcher activity).
    Package {
        package: String,
        class: Option<String>,
    },
    /// An APK (base first, then its splits): installed or updated at start, then launched.
    Apk {
        files: Vec<PathBuf>,
        package: String,
    },
}

impl Target {
    /// `what` is a package name, `<package>/<class>` (a class starting with `.` is relative to the package, as ComponentName.unflattenFromString reads it), or the base APK; `splits` follow a base APK only.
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
        let (package, class) = match what.split_once('/') {
            Some((package, class)) => (package, Some(class)),
            None => (what, None),
        };
        ensure!(
            atl_android_paths::valid_package_name(package) && class.is_none_or(valid_class),
            "`{what}` is neither a package name, a <package>/<class> nor an APK file"
        );
        ensure!(
            splits.is_empty(),
            "split APKs follow a base APK, not a package name"
        );
        Ok(Target::Package {
            package: package.to_owned(),
            class: class.map(|c| match c.strip_prefix('.') {
                Some(rest) => format!("{package}.{rest}"),
                None => c.to_owned(),
            }),
        })
    }

    /// What is launched, as atld's `--launch` and its control command `start` take it: `<package>` or `<package>/<class>`.
    pub fn launch(&self) -> String {
        match self {
            Target::Package {
                package,
                class: Some(class),
            } => format!("{package}/{class}"),
            Target::Package { package, .. } | Target::Apk { package, .. } => package.clone(),
        }
    }
}

/// A class name as one word of the control line: dotted names, none empty but the first (`.Main`), no space, control character or `/`. Whether the package has it is the services' answer.
fn valid_class(class: &str) -> bool {
    let names = class.strip_prefix('.').unwrap_or(class);
    names.split('.').all(|n| !n.is_empty())
        && !names
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/')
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

/// What one of the client's commands has atld do at its start.
#[derive(Clone, Copy, Debug)]
pub enum Launch<'a> {
    /// `atl run`: the target starts, and atld ends with the last app.
    Run(&'a Target),
    /// `atl start`: nothing is launched; atld ends by the value, None: by the user's setting.
    Background(Option<IdleExit>),
}

/// The options that are atld's own, fixed at its start: the same ones for `atl run` and `atl start`, and a running atld cannot take them.
#[derive(Clone, Debug, clap::Args)]
pub struct StartSettings {
    /// Where the installed apps' launcher entries and icons go, in place of the desktop's data home (`$XDG_DATA_HOME`, else `~/.local/share`); `none`: no entries are written.
    #[arg(long, value_name = "DIR|none")]
    pub desktop_home: Option<std::ffi::OsString>,
    /// The sandboxes' Landlock layer (file-access confinement; namespaces and seccomp are on in every mode): `required` fails a start on a kernel without Landlock;
    /// `when-available` (desktop adaptation for kernels built without it or with it off at boot) enforces it where the kernel has it and otherwise starts without it.
    #[arg(long, default_value = "required")]
    pub landlock: Landlock,
    /// Desktop adaptation: held Left / Right (or A / D) tilt the device for accelerometer games, injected as accelerometer data. `auto` (default): the host's real accelerometer when it has one, the key tilt only on a host without;
    /// `on`: the key tilt always, replacing a real accelerometer; `off`: exact AOSP, no emulation, the real accelerometers as the host lists them. The value is required (`--tilt-keys on`); the old `true` / `false` are refused.
    #[arg(long, value_name = "auto|on|off", default_value_t = TiltKeys::Auto)]
    pub tilt_keys: TiltKeys,
    /// Desktop adaptation: a floating debug overlay (fps, render size, the window's scale) drawn by the desktop window outside the app's surfaces; the app does not see it.
    /// `on` shows it from the start; `off` (default) starts hidden. Right Shift + F12 toggles it in either case; F12 is swallowed by the desktop, so the app never gets it. The value is required (`--debug-overlay on`).
    #[arg(long, value_name = "off|on", default_value_t = OverlayMode::Off)]
    pub debug_overlay: OverlayMode,
    /// Desktop adaptation: ad hosts answer 0.0.0.0 / :: to every app with INTERNET, so ads do not load; `off` (default): the host's names as they are.
    /// `on` downloads HaGeZi's Multi LIGHT list of domains (each with its subdomains) at start (when missing or a week old). Ads from the host that serves the content stay; an ad that pays a reward pays none. The value is required (`--block-ads on`).
    #[arg(long, value_name = "off|on", default_value_t = BlockAds::Off)]
    pub block_ads: BlockAds,
    /// `off`: no app finds a store's billing service (BillingClient reports BILLING_UNAVAILABLE), so a tap cannot open a payment sheet; `on` (default): purchases work as the store provides them.
    /// Licence checks are not touched. The value is required (`--in-app-purchases off`).
    #[arg(long, value_name = "on|off", default_value_t = InAppPurchases::On)]
    pub in_app_purchases: InAppPurchases,
}

impl Default for StartSettings {
    /// The command line's defaults.
    fn default() -> Self {
        Self {
            desktop_home: None,
            landlock: Landlock::Required,
            tilt_keys: TiltKeys::Auto,
            debug_overlay: OverlayMode::Off,
            block_ads: BlockAds::Off,
            in_app_purchases: InAppPurchases::On,
        }
    }
}

/// atld's program and arguments for `launch` on the install root `install` with `data_root` and `settings`: stamps the data root, writes the package file, composes the command.
pub fn plan(
    install: &Path,
    data_root: &Path,
    settings: &StartSettings,
    launch: Launch<'_>,
) -> Result<(PathBuf, Vec<std::ffi::OsString>)> {
    let tree = Tree::at_root(install)?;
    atl_data_root::stamp(data_root)?;
    let run_root = atl_data_root::run_root(data_root);
    // beside the runtime root, which atld wipes
    let run_dir = run_root.parent().unwrap_or(data_root);
    std::fs::create_dir_all(run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    let mut session = Session::product(run_root.clone(), data_root.to_path_buf());
    session.desktop_home = settings.desktop_home.clone();
    session.landlock = settings.landlock;
    session.tilt_keys = settings.tilt_keys;
    session.debug_overlay = settings.debug_overlay;
    session.block_ads = settings.block_ads;
    session.in_app_purchases = settings.in_app_purchases;
    let target = match launch {
        Launch::Run(target) => {
            session.launch = Some(target.launch());
            Some(target)
        }
        Launch::Background(idle_exit) => {
            session.idle_exit = idle_exit.map_or(IdleExitArg::Setting, IdleExitArg::Value);
            None
        }
    };
    if let Some(Target::Apk { files, .. }) = target {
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
