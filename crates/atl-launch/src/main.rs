// SPDX-License-Identifier: MIT
//! atl-launch: run an ATL app on the chosen GPU, set an app's GPU preference, write its `.desktop` entry, import the user's own Google apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write;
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
    /// User-supplied Google apps (uncertified): import a GApps package you already have, show it, or remove it. Nothing is downloaded.
    GoogleApps {
        #[command(subcommand)]
        command: GoogleAppsCmd,
    },
}

#[derive(Subcommand)]
enum GoogleAppsCmd {
    /// Map PATH (a GApps zip or directory: `system/product/**`, `system/system_ext/**`) into the data root's partitions. Refused unless every APK is signed by Google's certificate, while microG is installed, and while atld holds the data root.
    Import {
        path: PathBuf,
        /// The data root (default: the user's ATL data root).
        #[arg(long)]
        data_root: Option<PathBuf>,
    },
    /// Remove the import (`partitions/`). The next atld start has no Google apps.
    Remove {
        #[arg(long)]
        data_root: Option<PathBuf>,
    },
    /// List the files of the import below the data root's partitions; `none` when absent.
    Status {
        #[arg(long)]
        data_root: Option<PathBuf>,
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

/// `google-apps`: the user-supplied (uncertified) Google apps. The shipped command binds [`GOOGLE_SIGNERS`]; there is no flag, file or variable that changes the set.
fn google_apps(command: GoogleAppsCmd) -> Result<()> {
    let mut out = std::io::stdout();
    match command {
        GoogleAppsCmd::Import { path, data_root } => {
            let root = atl_data_root::resolve(data_root.as_deref())?;
            for s in atl_system_import::import(&path, &root, GOOGLE_SIGNERS)? {
                writeln!(out, "signer {} trusted yes {}", s.sha256, s.path)?;
            }
            writeln!(
                out,
                "user-supplied Google apps (uncertified): imported into {}",
                root.display()
            )?;
        }
        GoogleAppsCmd::Remove { data_root } => {
            let root = atl_data_root::resolve(data_root.as_deref())?;
            let removed = atl_system_import::remove(&root)?;
            let what = if removed {
                "removed"
            } else {
                "nothing to remove"
            };
            writeln!(out, "user-supplied Google apps (uncertified): {what}")?;
        }
        GoogleAppsCmd::Status { data_root } => {
            let root = atl_data_root::resolve(data_root.as_deref())?;
            let files = atl_system_import::status(&root)?;
            if files.is_empty() {
                writeln!(out, "user-supplied Google apps (uncertified): none")?;
            }
            for f in files {
                writeln!(out, "{f}")?;
            }
        }
    }
    Ok(())
}
