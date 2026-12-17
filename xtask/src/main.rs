// SPDX-License-Identifier: AGPL-3.0-or-later
//! `cargo xtask`: the command line lives in the library (`xtask::cli`).
#![forbid(unsafe_code)]

fn main() -> anyhow::Result<std::process::ExitCode> {
    xtask::cli::main()
}
