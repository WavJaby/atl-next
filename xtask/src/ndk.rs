// SPDX-License-Identifier: AGPL-3.0-or-later
//! The NDK's clang, as an app's CMake / ndk-build drives it: what the JNI fixtures (xtask-harness) and the QEMU gate's guest programs (qemu.rs) compile with.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use atl_layout::Layout;

use crate::arches;

/// The NDK release the fixtures are built with (maintainer decision D1, bridge-1 plan); `--ndk` overrides.
pub const NDK_DIR: &str = "android-ndk-r30";

/// The NDK's llvm prebuilt dir for this build machine.
pub fn toolchain(ndk: &Path) -> PathBuf {
    ndk.join("toolchains/llvm/prebuilt/linux-x86_64")
}

/// Field `field` of APK ABI `abi` in the NDK's own `meta/abis.json`.
fn abi_meta(ndk: &Path, abi: &str, field: &str) -> Result<serde_json::Value> {
    let meta = ndk.join("meta/abis.json");
    let text =
        std::fs::read_to_string(&meta).with_context(|| format!("reading {}", meta.display()))?;
    let abis: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", meta.display()))?;
    abis.get(abi)
        .and_then(|a| a.get(field))
        .cloned()
        .with_context(|| format!("{}: no `{field}` for ABI {abi}", meta.display()))
}

/// The NDK sysroot's lib dir of APK ABI `abi` (libc++_shared.so): `sysroot/usr/lib/<triple>`, the triple the NDK's own `meta/abis.json` names for that ABI -- not the clang triple (armeabi-v7a: `arm-linux-androideabi`, clang `armv7a-linux-androideabi`).
pub fn sysroot_lib(ndk: &Path, abi: &str) -> Result<PathBuf> {
    let triple = abi_meta(ndk, abi, "triple")?;
    let triple = triple
        .as_str()
        .context("abis.json: `triple` is no string")?;
    Ok(toolchain(ndk).join("sysroot/usr/lib").join(triple))
}

/// The lowest API level the NDK builds APK ABI `abi` for (`min_os_version`; riscv64: 37).
pub fn min_api(ndk: &Path, abi: &str) -> Result<u32> {
    let level = abi_meta(ndk, abi, "min_os_version")?;
    let level = level
        .as_u64()
        .context("abis.json: `min_os_version` is no number")?;
    Ok(u32::try_from(level)?)
}

/// The default NDK root.
pub fn default_ndk(root: &Path) -> Result<PathBuf> {
    Ok(Layout::of(root)?.workspace().join("tools").join(NDK_DIR))
}

/// NDK clang for one guest arch at one API level, as an app's CMake/ndk-build drives it: `--target=<arches.toml clang triple><api>`.
pub struct NdkTarget {
    bin: PathBuf,
    target: String,
    /// `<triple><api>-clang` in the NDK's bin: the same compiler as `cmd("clang")`, as a wrapper that names its target.
    wrapper: PathBuf,
    /// The arch's `lib/<abi>/` name in an APK: its first arches.toml `android_abis` entry.
    pub abi: String,
    /// The NDK sysroot's per-triple lib dir (libc++_shared.so).
    pub sysroot_lib: PathBuf,
}

impl NdkTarget {
    pub fn new(root: &Path, ndk: &Path, arch: &str, api: u32) -> Result<NdkTarget> {
        let arches = arches::load(root)?;
        let guest = arches
            .get(arch)
            .and_then(|a| a.guest.as_ref())
            .with_context(|| format!("arches.toml has no [{arch}.guest] row"))?;
        let tc = toolchain(ndk);
        let abi = guest
            .android_abis
            .first()
            .cloned()
            .with_context(|| format!("arches.toml [{arch}.guest] has no android_abis"))?;
        Ok(NdkTarget {
            bin: tc.join("bin"),
            target: format!("--target={}{api}", guest.clang),
            wrapper: tc.join("bin").join(format!("{}{api}-clang", guest.clang)),
            sysroot_lib: sysroot_lib(ndk, &abi)?,
            abi,
        })
    }

    /// `tool` (`clang` / `clang++`) with the target set.
    pub fn cmd(&self, tool: &str) -> Command {
        let mut c = Command::new(self.bin.join(tool));
        c.arg(&self.target);
        c
    }

    /// `srcs` (C sources and objects) linked into the static guest executable `bin` (`-static -O1 -Wall -Werror`): the QEMU gates' fixture form, as `qemu-linker`'s boot executable.
    pub fn static_exe(&self, srcs: &[&Path], bin: &Path) -> Result<PathBuf> {
        let status = self
            .cmd("clang")
            .args(["-static", "-O1", "-Wall", "-Werror", "-o"])
            .arg(bin)
            .args(srcs)
            .status()
            .context("running the NDK clang")?;
        anyhow::ensure!(status.success(), "NDK clang failed on {srcs:?}");
        Ok(bin.to_path_buf())
    }

    /// The per-API clang wrapper (`<triple><api>-clang`): a compiler that needs no `--target` argument, for tools that take a bare compiler path.
    pub fn wrapper(&self) -> &Path {
        &self.wrapper
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ABI keys a sysroot dir by the NDK's own `triple`, not by the clang triple: the two entries are NDK r30 `meta/abis.json`'s, verbatim in the fields read.
    #[test]
    fn sysroot_lib_follows_the_ndk_triple() {
        let ndk = std::env::temp_dir().join(format!("atl-ndk-abis-{}", std::process::id()));
        std::fs::create_dir_all(ndk.join("meta")).expect("temp ndk");
        std::fs::write(
            ndk.join("meta/abis.json"),
            r#"{"armeabi-v7a": {"triple": "arm-linux-androideabi", "llvm_triple": "armv7-none-linux-androideabi"},
               "arm64-v8a": {"triple": "aarch64-linux-android"},
               "riscv64": {"triple": "riscv64-linux-android", "min_os_version": 37}}"#,
        )
        .expect("abis.json");
        let lib = |abi| {
            sysroot_lib(&ndk, abi).map(|p| p.strip_prefix(toolchain(&ndk)).map(Path::to_path_buf))
        };
        assert_eq!(
            lib("armeabi-v7a")
                .expect("arm")
                .expect("under the toolchain"),
            Path::new("sysroot/usr/lib/arm-linux-androideabi")
        );
        assert_eq!(
            lib("arm64-v8a")
                .expect("arm64")
                .expect("under the toolchain"),
            Path::new("sysroot/usr/lib/aarch64-linux-android")
        );
        assert!(lib("mips").is_err());
        assert_eq!(min_api(&ndk, "riscv64").expect("riscv64"), 37);
        assert!(min_api(&ndk, "arm64-v8a").is_err());
        std::fs::remove_dir_all(&ndk).expect("cleanup");
    }
}
