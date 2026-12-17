// SPDX-License-Identifier: AGPL-3.0-or-later
//! With feature `converter` (`xtask native` turns it on): links the converter's libnativewindow (Cargo.toml `[package.metadata.atl]`). Without it nothing.

use std::path::PathBuf;

use anyhow::Result;
use atl_bridgegen::converter;

fn main() -> Result<()> {
    if std::env::var_os("CARGO_FEATURE_CONVERTER").is_none() {
        return Ok(());
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    for l in converter::link_package(&manifest)? {
        println!("{l}");
    }
    Ok(())
}
