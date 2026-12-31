// SPDX-License-Identifier: AGPL-3.0-or-later
//! The environment an Android process sees: init's exports and which names of a host process are ATL's or the desktop's own.

/// How a row of init.environ.rc.in reaches our processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Export {
    /// Set as AOSP sets it: true in the app's mounts.
    Same,
    /// The runtime sets it to where that root is in our mounts (atld `art_env`).
    Runtime,
    /// Not set: the path is not in the app's view.
    Absent,
}

/// init.environ.rc.in's exports at the pin, in file order: (name, AOSP's value, how we give it). `xtask test foreign-lib` compares names and values with the file.
pub const INIT_EXPORTS: &[(&str, &str, Export)] = &[
    ("ANDROID_BOOTLOGO", "1", Export::Same),
    ("ANDROID_ROOT", "/system", Export::Runtime),
    ("ANDROID_ASSETS", "/system/app", Export::Absent),
    ("ANDROID_DATA", "/data", Export::Runtime),
    ("ANDROID_STORAGE", "/storage", Export::Same),
    ("ANDROID_ART_ROOT", "/apex/com.android.art", Export::Runtime),
    (
        "ANDROID_I18N_ROOT",
        "/apex/com.android.i18n",
        Export::Runtime,
    ),
    (
        "ANDROID_TZDATA_ROOT",
        "/apex/com.android.tzdata",
        Export::Runtime,
    ),
    ("EXTERNAL_STORAGE", "/sdcard", Export::Same),
    ("ASEC_MOUNTPOINT", "/mnt/asec", Export::Absent),
];

/// PATH as init's second stage sets it (bionic paths.h `_PATH_DEFPATH`).
pub const PATH: &str = "/product/bin:/apex/com.android.runtime/bin:/apex/com.android.art/bin:/apex/com.android.virt/bin:/system_ext/bin:/system/bin:/system/xbin:/odm/bin:/vendor/bin:/vendor/xbin";

/// Whether `name` is ATL's or the desktop's own: a device's app never has it, so it does not enter the guest's environment, and a later change of it on either side is not carried over.
pub fn is_host_only(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "ATL_",
        "RUST_",
        "LD_",
        "LC_",
        "XDG_",
        "WAYLAND_",
        "GDK_",
        "GSK_",
        "GTK_",
        "MESA_",
        "DRI_",
        "PIPEWIRE_",
        "XCURSOR_",
        "FONTCONFIG_",
        "__GL",
        "__EGL",
        "__NV",
        "__VK",
        "ANDROID_SOCKET_atl_",
    ];
    matches!(name, "LANG" | "LANGUAGE") || PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Android's names pass, ATL's, the loader's and the desktop's do not.
    #[test]
    fn host_only_names() {
        for n in [
            "PATH",
            "TMPDIR",
            "ANDROID_DATA",
            "EXTERNAL_STORAGE",
            "BOOTCLASSPATH",
            "LDAP",
        ] {
            assert!(!is_host_only(n), "{n}");
        }
        for n in [
            "ATL_PROP_AREA",
            "RUST_LOG",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LANG",
            "WAYLAND_DISPLAY",
            "__EGL_VENDOR_LIBRARY_DIRS",
        ] {
            assert!(is_host_only(n), "{n}");
        }
    }
}
