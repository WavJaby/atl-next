// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl: run Android apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use atl::attach::{Attach, Status, Waits, attach, set_idle_exit, status, stop};
use atl::run::{Launch, StartSettings, Target, install_root, plan};
use atl_data_root::holder::{IdleExit, IdleExitArg};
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
        #[command(flatten)]
        settings: StartSettings,
        /// A package name, `<package>/<class>` (one of its launcher activities), or the base APK file.
        target: String,
        /// The base APK's split APKs.
        splits: Vec<PathBuf>,
    },
    /// Run ATL in the background, with no window: apps started later join it, and it stays after the last one closes. Stays in the foreground of this terminal, with the log on it (Ctrl-C ends it).
    /// On a data root ATL already runs on, it only sets the running one's `--idle-exit`.
    Start {
        #[arg(long)]
        data_root: Option<PathBuf>,
        /// How long ATL stays with nothing in use (no window, foreground service or install): `30m`, `2h`, or `never` (until `atl stop`); `0` would end it at once.
        /// Without it: `[background] idle_exit` in `apps.toml`, default 2h.
        #[arg(long, value_name = "DURATION|never")]
        idle_exit: Option<IdleExit>,
        #[command(flatten)]
        settings: StartSettings,
    },
    /// End the ATL running on the data root and wait until it has; never kills it.
    Stop {
        #[arg(long)]
        data_root: Option<PathBuf>,
    },
    /// Whether ATL runs on the data root: its pid, when it ends, and its app processes. Exit status 3 when none runs.
    Status {
        #[arg(long)]
        data_root: Option<PathBuf>,
    },
}

/// `atl status` where no atld holds the root, as `systemctl status` of a stopped unit.
const NOT_RUNNING_STATUS: u8 = 3;

/// The options that are atld's own, fixed at its start: a running one cannot take them.
const START_SETTINGS: [&str; 6] = [
    "desktop_home",
    "landlock",
    "tilt_keys",
    "debug_overlay",
    "block_ads",
    "in_app_purchases",
];

/// The [`START_SETTINGS`] named on the command line (a default does not count), as typed.
fn given(run: &ArgMatches) -> Vec<String> {
    START_SETTINGS
        .iter()
        .filter(|id| run.value_source(id) == Some(ValueSource::CommandLine))
        .map(|id| format!("--{}", id.replace('_', "-")))
        .collect()
}

fn main() -> Result<ExitCode> {
    let matches = Args::command().get_matches();
    let given = matches
        .subcommand()
        .filter(|(name, _)| matches!(*name, "run" | "start"))
        .map(|(_, m)| given(m))
        .unwrap_or_default();
    let mut out = std::io::stdout();
    match Args::from_arg_matches(&matches)
        .unwrap_or_else(|e| e.exit())
        .command
    {
        Command::Run {
            data_root,
            settings,
            target,
            splits,
        } => {
            let target = Target::parse(&target, &splits)?;
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            if let Attach::Started(reply) = attach(&data_root, &target, &given, Waits::ATLD)? {
                writeln!(out, "atl: joined the running atld: {reply}")?;
                return Ok(ExitCode::SUCCESS);
            }
            launch(&data_root, &settings, Launch::Run(&target))
        }
        Command::Start {
            data_root,
            idle_exit,
            settings,
        } => {
            ensure!(
                idle_exit != Some(IdleExit::Now),
                "`atl start --idle-exit 0` would end ATL at once"
            );
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            let value = idle_exit.map_or(IdleExitArg::Setting, IdleExitArg::Value);
            if let Some((pid, now)) = set_idle_exit(&data_root, value, &given, Waits::ATLD)? {
                writeln!(out, "atl: atld pid {pid} runs already: idle-exit {now}")?;
                return Ok(ExitCode::SUCCESS);
            }
            launch(&data_root, &settings, Launch::Background(idle_exit))
        }
        Command::Stop { data_root } => {
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            match stop(&data_root, Waits::ATLD)? {
                Some(pid) => writeln!(out, "atl: stopped atld pid {pid}")?,
                None => writeln!(out, "atl: not running")?,
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Status { data_root } => {
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            let status = status(&data_root, Waits::ATLD)?;
            writeln!(out, "atl: {status}")?;
            Ok(if status == Status::NotRunning {
                ExitCode::from(NOT_RUNNING_STATUS)
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}

/// Becomes the atld of `what` on the free `data_root`; returns only on failure.
fn launch(data_root: &Path, settings: &StartSettings, what: Launch<'_>) -> Result<ExitCode> {
    let (atld, argv) = plan(&install_root()?, data_root, settings, what)?;
    Err(exec(&atld, argv)).with_context(|| format!("starting {}", atld.display()))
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
    use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
    use atl_specialize::Landlock;

    use super::*;

    fn landlock_of(args: &[&str]) -> Result<Landlock, clap::Error> {
        let args = Args::try_parse_from(["atl", "run"].into_iter().chain(args.iter().copied()))?;
        let Command::Run { settings, .. } = args.command else {
            unreachable!("`run` parsed")
        };
        Ok(settings.landlock)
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
            let Command::Run { settings, .. } = args.command else {
                unreachable!("`run` parsed")
            };
            Ok::<_, clap::Error>(settings.tilt_keys)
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
            let Command::Run { settings, .. } = args.command else {
                unreachable!("`run` parsed")
            };
            Ok::<_, clap::Error>(settings.debug_overlay)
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

    /// `atl start`: no value by default (the user's setting); a duration, `never`, and `0` (which the command refuses) parse. `stop` and `status` take `--data-root` alone.
    #[test]
    fn start_stop_status_parse() {
        let idle = |args: &[&str]| {
            let args = Args::try_parse_from(["atl", "start"].iter().chain(args))?;
            let Command::Start { idle_exit, .. } = args.command else {
                unreachable!("`start` parsed")
            };
            Ok::<_, clap::Error>(idle_exit)
        };
        let secs = |n| Some(IdleExit::After(std::time::Duration::from_secs(n)));
        assert_eq!(idle(&[]).unwrap(), None);
        for (value, want) in [
            ("never", Some(IdleExit::Never)),
            ("0", Some(IdleExit::Now)),
            ("0s", Some(IdleExit::Now)),
            ("90s", secs(90)),
            ("30m", secs(1800)),
            ("2h", secs(7200)),
        ] {
            assert_eq!(idle(&["--idle-exit", value]).unwrap(), want, "{value}");
        }
        for bad in ["600", "always", "+5s", "1.5h", "h", "setting"] {
            let e = idle(&["--idle-exit", bad]).unwrap_err().to_string();
            assert!(
                e.contains("expected `0`, `never` or a duration"),
                "{bad}: {e}"
            );
        }
        assert!(idle(&["org.example.app"]).is_err());
        for command in ["stop", "status"] {
            assert!(Args::try_parse_from(["atl", command, "--data-root", "/r"]).is_ok());
            assert!(Args::try_parse_from(["atl", command, "--landlock", "required"]).is_err());
        }
        let m = Args::command()
            .try_get_matches_from(["atl", "start", "--landlock", "required"])
            .unwrap();
        assert_eq!(
            given(m.subcommand_matches("start").unwrap()),
            ["--landlock"]
        );
    }
}
