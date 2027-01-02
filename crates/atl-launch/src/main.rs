// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-launch: run an ATL app on the chosen GPU, set an app's GPU and launcher-entry preferences (re-rendering its entries), import the user's own Google apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

// Binary-only, like every `google-apps` path: no app process may link the lib, whose data-root -> platform-host-linux (gtk4, pipewire) link would join the app's host closure (launcher-closure red, 2026-12-10). Do not move it into lib.rs.
mod google_apps;

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use atl_launch::{AutoSwitch, Gpu, Settings, argv, exec};
use atl_platform_host::{LauncherEntries, LauncherPrefs, PlatformLauncherEntries, user_config_dir};
use atl_platform_types::app_id;
use atl_system_import::GOOGLE_SIGNERS;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run CMD on the chosen GPU. `default`: unchanged. `discrete`: through `switcherooctl launch` (the desktop's offload env); fails, naming it, when switcherooctl is absent.
    Run {
        #[arg(long, value_enum, default_value_t = Gpu::Default)]
        gpu: Gpu,
        /// The ATL command to run, after `--`.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<OsString>,
    },
    /// Store PACKAGE's GPU preference in SETTINGS (TOML, `[apps."<package>"] gpu = ...`), then re-render its launcher entries: `PrefersNonDefaultGPU=true` on `discrete`, a hint that launchers ignoring it (many wlroots/Hyprland ones) leave on the default GPU.
    SetGpu {
        #[command(flatten)]
        store: Store,
        package: String,
        #[arg(value_enum)]
        gpu: Gpu,
    },
    /// Store whether PACKAGE gets a launcher entry (`[apps."<package>"] desktop_entry = ...`; `[desktop] entries = false` turns all off), then apply it: `off` removes its entries at once, `on` writes them from the record the last install left. A package never installed has no record: its entries appear when atld installs or starts it.
    SetDesktopEntry {
        #[command(flatten)]
        store: Store,
        package: String,
        #[arg(value_enum)]
        state: Switch,
    },
    /// Store PACKAGE's relaxed float (`[apps."<package>"] relaxed_float = ...`): faster float whose NaN payloads, flags and estimates may differ from a device's (riscv64 hosts; no effect elsewhere). `auto` (on for games) removes the setting. Applies to processes started afterwards.
    SetRelaxedFloat {
        #[command(flatten)]
        file: SettingsFile,
        package: String,
        #[arg(value_enum)]
        value: AutoSwitch,
    },
    /// Store PACKAGE's GL renderer name (`[apps."<package>"] gl_name = ...`): `on`, its own code reads `ATL` instead of the graphics card's name, so a game that picks its paths by that name (Unity: unpacking ETC2 pictures itself) takes the general one; `off`, the card's name. `auto` (on for games) removes the setting. Applies to processes started afterwards.
    SetGlName {
        #[command(flatten)]
        file: SettingsFile,
        package: String,
        #[arg(value_enum)]
        value: AutoSwitch,
    },
    /// User-supplied Google apps (uncertified): the guided setup, or import a GApps package you already have, show it, or remove it. Nothing is downloaded.
    GoogleApps {
        #[command(subcommand)]
        command: GoogleAppsCmd,
    },
}

/// Where the preferences live and whose launcher entries a change re-renders.
#[derive(clap::Args)]
struct Store {
    #[command(flatten)]
    file: SettingsFile,
    /// A data root whose entries are re-rendered, repeatable (default: the user's ATL data root and the `google-apps` one).
    #[arg(long)]
    data_root: Vec<PathBuf>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Switch {
    On,
    Off,
}

/// Where the preferences live.
#[derive(clap::Args)]
struct SettingsFile {
    /// The settings file (default: `apps.toml` in ATL's config dir, `$XDG_CONFIG_HOME/atl`).
    #[arg(long)]
    settings: Option<PathBuf>,
}

impl SettingsFile {
    fn path(&self) -> Result<PathBuf> {
        match &self.settings {
            Some(p) => Ok(p.clone()),
            None => Ok(user_config_dir()
                .context("no default settings file: neither XDG_CONFIG_HOME nor HOME names an absolute dir; pass --settings")?
                .join("apps.toml")),
        }
    }
}

impl Store {
    /// Re-renders PACKAGE's entries in every root that holds a record of it, under `settings`. No data home -> no desktop to write to.
    fn apply(&self, settings: &Settings, package: &str) -> Result<()> {
        let Some(entries) = PlatformLauncherEntries::user() else {
            return Ok(());
        };
        let prefs = LauncherPrefs {
            enabled: settings.desktop_entry(package),
            discrete_gpu: settings.gpu(package) == Gpu::Discrete,
        };
        let roots = if self.data_root.is_empty() {
            vec![google_apps::data_root(None)?, atl_data_root::resolve(None)?]
        } else {
            self.data_root
                .iter()
                .map(|r| atl_data_root::resolve(Some(r)))
                .collect::<Result<_>>()?
        };
        for root in roots {
            entries.apply(&root, package, prefs)?;
        }
        Ok(())
    }
}

/// The data root every `google-apps` subcommand works on.
#[derive(clap::Args)]
struct GoogleAppsRoot {
    /// The data root (default: `atl-gapps` beside the user's ATL data root, e.g. `~/.local/share/atl-gapps`, kept apart from the ATL root).
    #[arg(long)]
    data_root: Option<PathBuf>,
}

impl GoogleAppsRoot {
    fn resolve(&self) -> Result<PathBuf> {
        google_apps::data_root(self.data_root.as_deref())
    }
}

#[derive(Subcommand)]
enum GoogleAppsCmd {
    /// Map PATH (a GApps zip or directory: `system/product/**`, `system/system_ext/**`) into the data root's partitions. Refused unless every APK is signed by Google's certificate, while microG is installed, and while atld holds the data root.
    Import {
        path: PathBuf,
        #[command(flatten)]
        root: GoogleAppsRoot,
    },
    /// Remove the import (`partitions/`). The next atld start has no Google apps.
    Remove {
        #[command(flatten)]
        root: GoogleAppsRoot,
    },
    /// List the files of the import below the data root's partitions; `none` when absent.
    Status {
        #[command(flatten)]
        root: GoogleAppsRoot,
    },
    /// The guided step: what works and what will not, the terms (accepted by typing), where to get a package (you download it), the import of the file you name, then how to start Play Store and register the device. Nothing is downloaded.
    Setup {
        #[command(flatten)]
        root: GoogleAppsRoot,
        /// Non-interactive runs only (stdin not a terminal; refused in a terminal): `google-licence-uncertified-device` accepts the terms the run prints: Google's apps are licensed by Google, not by ATL; you obtained the package yourself; the device is uncertified, so integrity-gated apps refuse.
        #[arg(long, value_name = "WHAT", requires = "package")]
        acknowledge: Option<String>,
        /// With --acknowledge: the package file you downloaded.
        #[arg(long, requires = "acknowledge")]
        package: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    match Args::parse().command {
        Command::Run { gpu, cmd } => Err(exec(&argv(gpu, &cmd)?).into()),
        Command::GoogleApps { command } => google_apps(command),
        Command::SetGpu {
            store,
            package,
            gpu,
        } => {
            app_id(&package)?;
            let path = store.file.path()?;
            let mut s = Settings::load(&path)?;
            s.set_gpu(&package, gpu);
            s.save(&path)?;
            store.apply(&s, &package)
        }
        Command::SetDesktopEntry {
            store,
            package,
            state,
        } => {
            app_id(&package)?;
            let path = store.file.path()?;
            let mut s = Settings::load(&path)?;
            s.set_desktop_entry(&package, matches!(state, Switch::On));
            s.save(&path)?;
            store.apply(&s, &package)
        }
        Command::SetRelaxedFloat {
            file,
            package,
            value,
        } => {
            app_id(&package)?;
            let path = file.path()?;
            let mut s = Settings::load(&path)?;
            s.set_relaxed_float(&package, value);
            s.save(&path)
        }
        Command::SetGlName {
            file,
            package,
            value,
        } => {
            app_id(&package)?;
            let path = file.path()?;
            let mut s = Settings::load(&path)?;
            s.set_gl_name(&package, value);
            s.save(&path)
        }
    }
}

/// The ABIs of the install this binary is part of, preferred first: install.manifest's `abi` rows, what `atl run` passes atld as `--abi` (so its abilist).
/// A build dir holds no such list: `import` and `setup` refuse there.
fn install_abis() -> Result<Vec<String>> {
    let root = atl::run::install_root()?;
    let manifest = atl::Manifest::read(&root).context(
        "google-apps import and setup check the package against the ABIs of an ATL install: run <install>/bin/atl-launch (`cargo xtask dist` builds one)",
    )?;
    Ok(manifest
        .device_abis(&root)?
        .into_iter()
        .map(|a| a.abi)
        .collect())
}

/// `google-apps`: the user-supplied (uncertified) Google apps. The shipped command binds [`GOOGLE_SIGNERS`]; there is no flag, file or variable that changes the set.
fn google_apps(command: GoogleAppsCmd) -> Result<()> {
    let mut out = std::io::stdout();
    match command {
        GoogleAppsCmd::Import { path, root } => {
            let abis = install_abis()?;
            let abis: Vec<&str> = abis.iter().map(String::as_str).collect();
            let root = root.resolve()?;
            let imported = atl_system_import::import(&path, &root, GOOGLE_SIGNERS, &abis)?;
            for s in &imported.placed {
                writeln!(out, "signer {} trusted yes {}", s.sha256, s.path)?;
            }
            for s in &imported.skipped {
                writeln!(out, "{}", s.line())?;
            }
            writeln!(
                out,
                "user-supplied Google apps (uncertified): imported into {}",
                root.display()
            )?;
        }
        GoogleAppsCmd::Remove { root } => {
            let root = root.resolve()?;
            let removed = atl_system_import::remove(&root)?;
            let what = if removed {
                "removed"
            } else {
                "nothing to remove"
            };
            writeln!(out, "user-supplied Google apps (uncertified): {what}")?;
        }
        GoogleAppsCmd::Status { root } => {
            let root = root.resolve()?;
            let files = atl_system_import::status(&root)?;
            if files.is_empty() {
                writeln!(out, "user-supplied Google apps (uncertified): none")?;
            }
            for f in files {
                writeln!(out, "{f}")?;
            }
        }
        GoogleAppsCmd::Setup {
            root,
            acknowledge,
            package,
        } => {
            let stdin = std::io::stdin();
            let consent = google_apps::consent(acknowledge.zip(package), stdin.is_terminal())?;
            let abis = install_abis()?;
            let abis: Vec<&str> = abis.iter().map(String::as_str).collect();
            let root = root.resolve()?;
            google_apps::setup(
                &consent,
                &root,
                GOOGLE_SIGNERS,
                &abis,
                &mut stdin.lock(),
                &mut out,
            )?;
        }
    }
    Ok(())
}
