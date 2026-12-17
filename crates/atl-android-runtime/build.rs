// SPDX-License-Identifier: AGPL-3.0-or-later
//! Generates `OUT_DIR/jni.rs` with atl-bridgegen from libnativehelper's jni.h, for the target cargo builds for, twice and failing unless byte-identical: the JNIEnv function table and the records the zygote natives use (`zygote`), with clang's layout asserted, so a header change fails the build, not a run.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use atl_bridgegen::buildscript::{self, Upstreams};
use atl_bridgegen::{Lang, Source, Target};

const JNI_H: &str = "libnativehelper/include_jni/jni.h";

fn main() -> Result<()> {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let checkout = buildscript::checkout(&manifest)?;
    let up = Upstreams::of(&checkout)?;
    let arches = checkout.join("arches.toml");
    let host = buildscript::host_arch(
        &std::fs::read_to_string(&arches)?,
        &std::env::var("TARGET")?,
    )?;
    let target = Target {
        arch: host.arch.clone(),
        triple: buildscript::clang_triple_from_cargo()?,
        args: Vec::new(),
    };
    let path = up.file(&format!("aosp/{JNI_H}"))?;
    let generate = || -> Result<String> {
        let src = Source {
            path: &path,
            lang: Lang::C,
            also: &[],
            macros: &["JNI_OK", "JNI_FALSE", "JNI_TRUE"],
        };
        let iface = atl_bridgegen::interface("jni", JNI_H, &src, std::slice::from_ref(&target))?;
        atl_bridgegen::rust::import_module(
            &iface,
            &host.arch,
            &[],
            &["JNINativeInterface", "JNINativeMethod", "jvalue"],
        )
    };
    let code = generate()?;
    ensure!(
        code == generate()?,
        "atl-bridgegen output differs between two runs on the same input"
    );
    std::fs::write(
        PathBuf::from(std::env::var("OUT_DIR")?).join("jni.rs"),
        code,
    )?;
    let mut rerun = vec![arches];
    rerun.extend(up.rerun_paths("aosp/libnativehelper/include_jni"));
    for p in rerun {
        buildscript::rerun_if_changed(&p);
    }
    Ok(())
}
