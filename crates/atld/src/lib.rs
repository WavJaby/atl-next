// SPDX-License-Identifier: AGPL-3.0-or-later
//! What atld's daemon (`main.rs`) shares with the gates: the environment of an ART process and the dexopt call ([`dexopt`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use atl_android_paths::env;

pub mod dexopt;

/// ANDROID_ROOT & co. and the library path: the environment of an ART process (the converter's staged ART root `art`); app processes, the installer and the dexopt helper.
pub fn art_env(
    art: &Path,
    lib: &(OsString, OsString),
    log_tags: &OsString,
) -> Vec<(OsString, OsString)> {
    [
        ("ANDROID_ROOT", art.to_path_buf()),
        ("ANDROID_ART_ROOT", art.join("com.android.art")),
        ("ANDROID_I18N_ROOT", art.join("com.android.i18n")),
        ("ANDROID_TZDATA_ROOT", art.join("com.android.tzdata")),
        ("ANDROID_DATA", PathBuf::from(atl_android_paths::DATA)),
        ("LD_BIND_NOW", PathBuf::from("1")),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), v.into_os_string()))
    .chain(
        env::INIT_EXPORTS
            .iter()
            .filter(|(_, _, how)| *how == env::Export::Same)
            .map(|&(k, v, _)| (k, v))
            .chain([("PATH", env::PATH)])
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    )
    .chain([lib.clone(), ("ANDROID_LOG_TAGS".into(), log_tags.clone())])
    .collect()
}
