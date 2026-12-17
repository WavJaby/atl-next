// SPDX-License-Identifier: AGPL-3.0-or-later
//! With feature `converter` (`xtask native` turns it on): links the converter's libbinder_rs and libatl_parcelables (Cargo.toml `[package.metadata.atl]`); without it only the plain-Rust modules build.

use std::path::PathBuf;

use anyhow::Result;
use atl_bridgegen::converter;

fn main() -> Result<()> {
    // the converter list is read from Cargo.toml: a changed list must rerun this script (link_package's own rerun lines turn off cargo's whole-package default)
    println!("cargo::rerun-if-changed=Cargo.toml");
    // libbinder_rs's declare_binder_interface! (token.rs, settings.rs) tests these cfgs in the expanding crate (libs/binder/rust/src/binder.rs); unset here, as for a host build
    println!("cargo::rustc-check-cfg=cfg(android_vndk, android_ndk)");
    if std::env::var_os("CARGO_FEATURE_CONVERTER").is_none() {
        return Ok(());
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    for l in converter::link_package(&manifest)? {
        println!("{l}");
    }
    Ok(())
}
