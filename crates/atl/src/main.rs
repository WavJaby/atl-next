// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl: run Android apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;

use anyhow::{Context, Result};
use atl::run::{Target, install_root, plan};
use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
use atl_specialize::Landlock;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version = atl::VERSION, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start an app: an installed PACKAGE, or an APK (installed or updated first, then launched).
    Run {
        /// The data root (default `$XDG_DATA_HOME/atl`): the installed apps and their data; the same root keeps them across runs.
        #[arg(long)]
        data_root: Option<PathBuf>,
        /// Where the installed apps' launcher entries and icons go, in place of the desktop's data home (`$XDG_DATA_HOME`, else `~/.local/share`); `none`: no entries are written.
        #[arg(long, value_name = "DIR|none")]
        desktop_home: Option<OsString>,
        /// The sandboxes' Landlock layer (file-access confinement; namespaces and seccomp are on in every mode): `required` fails a start on a kernel without Landlock;
        /// `when-available` (desktop adaptation for kernels built without it or with it off at boot) enforces it where the kernel has it and otherwise starts without it.
        #[arg(long, default_value = "required")]
        landlock: Landlock,
        /// Desktop adaptation: held Left / Right (or A / D) tilt the device for accelerometer games, injected as accelerometer data. `auto` (default): the host's real accelerometer when it has one, the key tilt only on a host without;
        /// `on`: the key tilt always, replacing a real accelerometer; `off`: exact AOSP, no emulation, the real accelerometers as the host lists them. The value is required (`--tilt-keys on`); the old `true` / `false` are refused.
        #[arg(long, value_name = "auto|on|off", default_value_t = TiltKeys::Auto)]
        tilt_keys: TiltKeys,
        /// Desktop adaptation: a floating debug overlay (fps, render size, the window's scale) drawn by the desktop window outside the app's surfaces; the app does not see it.
        /// `on` shows it from the start; `off` (default) starts hidden. Right Shift + F12 toggles it in either case; F12 is swallowed by the desktop, so the app never gets it. The value is required (`--debug-overlay on`).
        #[arg(long, value_name = "off|on", default_value_t = OverlayMode::Off)]
        debug_overlay: OverlayMode,
        /// A package name, or the base APK file.
        target: String,
        /// The base APK's split APKs.
        splits: Vec<PathBuf>,
    },
}

fn main() -> Result<()> {
    match Args::parse().command {
        Command::Run {
            data_root,
            desktop_home,
            landlock,
            tilt_keys,
            debug_overlay,
            target,
            splits,
        } => {
            let target = Target::parse(&target, &splits)?;
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            let (atld, argv) = plan(
                &install_root()?,
                &data_root,
                desktop_home,
                &target,
                landlock,
                tilt_keys,
                debug_overlay,
            )?;
            Err(exec(&atld, argv)).with_context(|| format!("starting {}", atld.display()))
        }
    }
}

/// Replaces this process with atld (its exit status is the run's); returns only on failure.
#[expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "the user's launcher runs before any sandbox: it execs atld (the broker's host), never an app process"
)]
fn exec(atld: &std::path::Path, argv: Vec<std::ffi::OsString>) -> std::io::Error {
    std::process::Command::new(atld).args(argv).exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn landlock_of(args: &[&str]) -> Result<Landlock, clap::Error> {
        let args = Args::try_parse_from(["atl", "run"].into_iter().chain(args.iter().copied()))?;
        let Command::Run { landlock, .. } = args.command;
        Ok(landlock)
    }

    /// `atl run --landlock`: the default stays `required`, `when-available` is the one other setting; `off` (the zygote's own mode) and anything else is a usage error naming the values.
    #[test]
    fn landlock_option_defaults_to_required_and_takes_when_available() {
        assert_eq!(
            landlock_of(&["org.example.app"]).unwrap(),
            Landlock::Required
        );
        assert_eq!(
            landlock_of(&["--landlock", "required", "org.example.app"]).unwrap(),
            Landlock::Required
        );
        assert_eq!(
            landlock_of(&["--landlock", "when-available", "org.example.app"]).unwrap(),
            Landlock::WhenAvailable
        );
        for bad in ["off", "best-effort", ""] {
            let err = landlock_of(&["--landlock", bad, "org.example.app"])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("`required` or `when-available`"),
                "{bad}: {err}"
            );
        }
    }

    /// `atl run --tilt-keys`: `auto` by default, `on` and `off` by name; the old booleans are refused.
    #[test]
    fn tilt_keys_default_to_auto() {
        let tilt = |args: &[&str]| {
            let args = Args::try_parse_from(["atl", "run"].iter().chain(args))?;
            let Command::Run { tilt_keys, .. } = args.command;
            Ok::<_, clap::Error>(tilt_keys)
        };
        assert_eq!(tilt(&["org.example.app"]).unwrap(), TiltKeys::Auto);
        assert_eq!(
            tilt(&["--tilt-keys", "auto", "org.example.app"]).unwrap(),
            TiltKeys::Auto
        );
        assert_eq!(
            tilt(&["--tilt-keys", "on", "org.example.app"]).unwrap(),
            TiltKeys::On
        );
        assert_eq!(
            tilt(&["--tilt-keys", "off", "org.example.app"]).unwrap(),
            TiltKeys::Off
        );
        assert!(tilt(&["--tilt-keys", "true", "org.example.app"]).is_err());
        assert!(tilt(&["--tilt-keys", "false", "org.example.app"]).is_err());
    }

    /// `atl run --debug-overlay`: `off` by default, `on` by name; a bare flag or a boolean is refused.
    #[test]
    fn debug_overlay_defaults_to_off() {
        let overlay = |args: &[&str]| {
            let args = Args::try_parse_from(["atl", "run"].iter().chain(args))?;
            let Command::Run { debug_overlay, .. } = args.command;
            Ok::<_, clap::Error>(debug_overlay)
        };
        assert_eq!(overlay(&["org.example.app"]).unwrap(), OverlayMode::Off);
        assert_eq!(
            overlay(&["--debug-overlay", "off", "org.example.app"]).unwrap(),
            OverlayMode::Off
        );
        assert_eq!(
            overlay(&["--debug-overlay", "on", "org.example.app"]).unwrap(),
            OverlayMode::On
        );
        assert!(overlay(&["--debug-overlay", "true", "org.example.app"]).is_err());
        assert!(overlay(&["--debug-overlay", "org.example.app"]).is_err());
    }
}
