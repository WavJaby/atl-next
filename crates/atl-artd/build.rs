// SPDX-License-Identifier: AGPL-3.0-or-later
//! With feature `converter`: compiles the pinned art/artd sources (artd.cc, file_utils.cc, path_utils.cc; upstream, not copied) and the wrapper with the argv of `device/artd`'s own compiles.

use std::path::PathBuf;

use anyhow::{Context, Result};
use atl_bridgegen::buildscript::Upstreams;
use atl_bridgegen::converter::{self, Converter};

fn main() -> Result<()> {
    println!("cargo::rerun-if-changed=Cargo.toml");
    println!("cargo::rerun-if-changed=src/main.rs");
    println!("cargo::rerun-if-changed=wrap");
    if std::env::var_os("CARGO_FEATURE_CONVERTER").is_none() {
        return Ok(());
    }
    let manifest =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").context("CARGO_MANIFEST_DIR")?);
    let checkout = manifest
        .parent()
        .and_then(|p| p.parent())
        .context("checkout root")?;
    let artd = Upstreams::of(checkout)?.path("aosp/art/artd");
    let out = Converter::from_env()?;
    let mut build = cxx_build::bridge("src/main.rs");
    build
        .cpp(true)
        .compiler(&out.link_driver)
        .no_default_flags(true)
        .include(&manifest)
        .include(&artd)
        .file("wrap/service.cpp");
    for f in ["artd.cc", "file_utils.cc", "path_utils.cc"] {
        build.file(artd.join(f));
    }
    for flag in &out.artifact("device/artd")?.cxx {
        build.flag(flag);
    }
    build.compile("atl_artd_cxx");
    for line in converter::link_package(&manifest)? {
        println!("{line}");
    }
    println!("cargo::rustc-link-lib=dylib=c++");
    Ok(())
}
