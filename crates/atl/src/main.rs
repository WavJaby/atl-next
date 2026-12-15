// SPDX-License-Identifier: MIT
//! atl: run Android apps (crate docs in lib.rs).
#![forbid(unsafe_code)]

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;

use anyhow::{Context, Result};
use atl::run::{Target, install_root, plan};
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
            target,
            splits,
        } => {
            let target = Target::parse(&target, &splits)?;
            let data_root = atl_data_root::resolve(data_root.as_deref())?;
            let (atld, argv) = plan(&install_root()?, &data_root, &target)?;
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
