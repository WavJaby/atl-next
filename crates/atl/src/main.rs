// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl: run Android apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;

use anyhow::{Context, Result};
use atl::run::{Target, install_root, plan};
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
        /// The sandboxes' Landlock layer (file-access confinement; namespaces and seccomp are on in every mode): `required` fails a start on a kernel without Landlock;
        /// `when-available` (desktop adaptation for kernels built without it or with it off at boot) enforces it where the kernel has it and otherwise starts without it.
        #[arg(long, default_value = "required")]
        landlock: Landlock,
        /// Desktop adaptation: held Left / Right (or A / D) tilt the device for accelerometer games, injected as accelerometer data. On by default; while on it wins over a real accelerometer.
        /// `--tilt-keys false` is exact AOSP: no emulation, the real accelerometers as the host lists them.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        tilt_keys: bool,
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
            landlock,
            tilt_keys,
            target,
            splits,
        } => {
            let target = Target::parse(&target, &splits)?;
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            let (atld, argv) = plan(&install_root()?, &data_root, &target, landlock, tilt_keys)?;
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

    /// `atl run --tilt-keys`: on by default, `false` turns it off.
    #[test]
    fn tilt_keys_are_on_unless_turned_off() {
        let tilt = |args: &[&str]| {
            let args = Args::try_parse_from(["atl", "run"].iter().chain(args)).expect("parses");
            let Command::Run { tilt_keys, .. } = args.command;
            tilt_keys
        };
        assert!(tilt(&["org.example.app"]));
        assert!(tilt(&["--tilt-keys", "true", "org.example.app"]));
        assert!(!tilt(&["--tilt-keys", "false", "org.example.app"]));
    }
}
