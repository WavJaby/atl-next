// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl: run Android apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;

use anyhow::{Context, Result};
use atl::attach::{Attach, Waits, attach};
use atl::run::{Target, install_root, plan};
use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
use atl_specialize::Landlock;
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};

#[derive(Parser)]
#[command(version = atl::VERSION, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start an app: an installed PACKAGE, or an APK (installed or updated first, then launched). An installed one joins the apps already running on the data root, or comes to front there; an APK, and the settings below, need a data root nothing runs on.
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
        /// A package name, `<package>/<class>` (one of its launcher activities), or the base APK file.
        target: String,
        /// The base APK's split APKs.
        splits: Vec<PathBuf>,
    },
}

/// The options that are atld's own, fixed at its start: a running one cannot take them.
const START_SETTINGS: [&str; 4] = ["desktop_home", "landlock", "tilt_keys", "debug_overlay"];

/// The [`START_SETTINGS`] named on the command line (a default does not count), as typed.
fn given(run: &ArgMatches) -> Vec<String> {
    START_SETTINGS
        .iter()
        .filter(|id| run.value_source(id) == Some(ValueSource::CommandLine))
        .map(|id| format!("--{}", id.replace('_', "-")))
        .collect()
}

fn main() -> Result<()> {
    let matches = Args::command().get_matches();
    let given = matches
        .subcommand_matches("run")
        .map(given)
        .unwrap_or_default();
    match Args::from_arg_matches(&matches)
        .unwrap_or_else(|e| e.exit())
        .command
    {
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
            if let Attach::Started(reply) = attach(&data_root, &target, &given, Waits::ATLD)? {
                writeln!(std::io::stdout(), "atl: joined the running atld: {reply}")?;
                return Ok(());
            }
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

    /// Only what the command line names counts as given: the entry's own command names nothing, a default is not a choice.
    #[test]
    fn given_names_the_start_settings_typed() {
        let of = |args: &[&str]| {
            let m = Args::command()
                .try_get_matches_from(["atl", "run"].iter().chain(args))
                .unwrap();
            given(m.subcommand_matches("run").unwrap())
        };
        assert!(of(&["--data-root", "/r", "org.example.app"]).is_empty());
        assert_eq!(
            of(&[
                "--debug-overlay",
                "off",
                "--tilt-keys",
                "on",
                "--landlock",
                "required",
                "--desktop-home",
                "none",
                "org.example.app"
            ]),
            [
                "--desktop-home",
                "--landlock",
                "--tilt-keys",
                "--debug-overlay"
            ]
        );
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
