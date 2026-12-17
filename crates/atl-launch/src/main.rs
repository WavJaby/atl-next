// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-launch: run an ATL app on the chosen GPU, set an app's GPU preference, write its `.desktop` entry, import the user's own Google apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

// Binary-only, like every `google-apps` path: the lib is linked into app processes and atld (atl-app-launcher, atl-composer, atld use `app_id`), and this module's
// data-root -> platform-host-linux (gtk4, pipewire) link would join their host closure (launcher-closure step red, 2026-12-10). Do not move it into lib.rs.
mod google_apps;

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use atl_launch::{DesktopApp, Gpu, Settings, argv, desktop_entry, desktop_file_name, exec};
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
    /// Store PACKAGE's GPU preference in SETTINGS (TOML, `[apps."<package>"] gpu = ...`).
    SetGpu {
        #[arg(long)]
        settings: PathBuf,
        package: String,
        #[arg(value_enum)]
        gpu: Gpu,
    },
    /// Write `<out>/atl.<package>.desktop`; `PrefersNonDefaultGPU=true` when SETTINGS has the package on `discrete`. A hint: launchers that ignore it (many wlroots/Hyprland ones) start it on the default GPU.
    Desktop {
        #[arg(long)]
        settings: PathBuf,
        /// Directory of the entry, e.g. `~/.local/share/applications`.
        #[arg(long)]
        out: PathBuf,
        /// The entry's display name.
        #[arg(long)]
        name: String,
        package: String,
        /// The command the entry runs, after `--` (written as `atl-launch run -- CMD`).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// User-supplied Google apps (uncertified): the guided setup, or import a GApps package you already have, show it, or remove it. Nothing is downloaded.
    GoogleApps {
        #[command(subcommand)]
        command: GoogleAppsCmd,
    },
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
            settings,
            package,
            gpu,
        } => {
            desktop_file_name(&package)?;
            let mut s = Settings::load(&settings)?;
            s.set_gpu(&package, gpu);
            s.save(&settings)
        }
        Command::Desktop {
            settings,
            out,
            name,
            package,
            cmd,
        } => {
            let gpu = Settings::load(&settings)?.gpu(&package);
            let exec: Vec<String> = ["atl-launch", "run", "--"]
                .iter()
                .map(|s| (*s).to_owned())
                .chain(cmd)
                .collect();
            let entry = desktop_entry(&DesktopApp {
                package: &package,
                name: &name,
                exec: &exec,
                gpu,
            })?;
            std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
            let path = out.join(desktop_file_name(&package)?);
            std::fs::write(&path, entry).with_context(|| format!("writing {}", path.display()))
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
