// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Android filesystem layout as an app process sees it inside its sandbox: the one place an Android path literal lives (plan S18 sandbox layout table, first cut), and the variable that names the property area on the host until the sandbox mounts it (`PROPERTY_AREA_ENV`).
//! `xtask check` source rule `android-paths` fails on such a literal anywhere else in the workspace, unless android-paths.toml allows it with a reason; its roots are `ROOTS`.
#![forbid(unsafe_code)]

pub mod env;

/// `ANDROID_ROOT` on a device: the platform partition, bound read-only.
pub const SYSTEM: &str = "/system";
/// The vendor partition (`Environment.getVendorDirectory()`), bound read-only: the GL driver (libEGL's Loader.cpp `/vendor/lib64/egl`), /vendor/build.prop.
pub const VENDOR: &str = "/vendor";
/// The product partition (`Environment.getProductDirectory()`), bound read-only: preinstalled apps under `app/`, `priv-app/` (PackageManager's system scan).
pub const PRODUCT: &str = "/product";
/// The system_ext partition (`Environment.getSystemExtDirectory()`), bound read-only, laid out as [`PRODUCT`].
pub const SYSTEM_EXT: &str = "/system_ext";
/// The metadata partition, bound read-only: of its files ATL has [`ACONFIG_STORAGE`].
pub const METADATA: &str = "/metadata";
/// The compat change lists PlatformCompat reads at boot (CompatConfig.loadConfigFiles), the APEXes' included: ATL has no APEX tree.
pub const COMPAT_CONFIG: &str = "/system/etc/compatconfig";
/// The aconfig storage the platform's flag reader maps (ConfigInfrastructure AconfigPackage.java MAP_PATH, BOOT_PATH): `maps/` and `boot/` files per container.
pub const ACONFIG_STORAGE: &str = "/metadata/aconfig";
/// The platform's native libraries for the process's pointer width (bionic linker's `/system/lib64` in LP64, `/system/lib` in ILP32): libEGL's Loader.cpp `SYSTEM_LIB_PATH`.
pub const SYSTEM_LIB: &str = if cfg!(target_pointer_width = "64") {
    "/system/lib64"
} else {
    "/system/lib"
};
/// The platform's executables.
pub const SYSTEM_BIN: &str = "/system/bin";

/// The compiled SELinux policy's files where a device installs them (Soong `relative_install_path: "selinux"` under each partition's `etc`): seapp rules, service label files; the service access table is ATL's (atl-sepolicy), next to them.
pub const SEAPP_CONTEXTS: &str = "/system/etc/selinux/plat_seapp_contexts";
pub const PLAT_SERVICE_CONTEXTS: &str = "/system/etc/selinux/plat_service_contexts";
pub const SYSTEM_EXT_SERVICE_CONTEXTS: &str = "/system_ext/etc/selinux/system_ext_service_contexts";
pub const SERVICE_ACCESS: &str = "/system/etc/selinux/service_access";
/// The process's own SELinux context (`u:r:<domain>:<level>`), read-only, where a device's kernel answers `/proc/self/attr/current` (the host's procattr holds its own LSM's label, AppArmor on
/// Debian): the broker places it in every sandbox it starts; atl-selinux's getcon reads it.
pub const SELINUX_CONTEXT: &str = "/dev/atl/selinux_context";

/// Guest native libraries of native-bridge ISA `isa` at guest pointer width `pointer_bits`: Soong installs a `native_bridge_supported` module's bridge variant under
/// `lib<bits>/<NativeBridgeRelativePath>` by the module's own width (`lib` for 32-bit, `lib64` for 64-bit), whatever the host's: the guest linker's default search path.
pub fn native_bridge_lib(isa: &str, pointer_bits: u32) -> String {
    native_bridge_lib_in(SYSTEM, isa, pointer_bits)
}

/// [`native_bridge_lib`] under partition `partition` (`SYSTEM`, `VENDOR`, ...): the same Soong layout on any partition (LN6-2's vendor fixture).
pub fn native_bridge_lib_in(partition: &str, isa: &str, pointer_bits: u32) -> String {
    let dir = if pointer_bits == 32 { "lib" } else { "lib64" };
    format!("{partition}/{dir}/{isa}")
}

/// The linker config bionic reads for guest ISA `isa` (`get_ld_config_file_path`: `/system/etc/ld.config.<ABI_STRING>.txt` before `/linkerconfig/ld.config.txt`).
pub fn ld_config_abi(isa: &str) -> String {
    format!("{SYSTEM}/etc/ld.config.{isa}.txt")
}

/// Guest executables of native-bridge ISA `isa` (`bin/<NativeBridgeRelativePath>`): its linker and app_process ([`native_bridge_exes`]).
pub fn native_bridge_bin(isa: &str) -> String {
    format!("{SYSTEM_BIN}/{isa}")
}

/// File names of the guest linker and main executable at guest pointer width `pointer_bits`, as Soong installs them: NBS linker `stem: "linker"` and NBS `native_bridge_guest_app_process` `stem: "app_process"`, each with only a lib64 `suffix: "64"` (their Android.bp; unlike the host app_process, NBS's has no lib32 suffix).
pub fn native_bridge_exes(pointer_bits: u32) -> (&'static str, &'static str) {
    if pointer_bits == 32 {
        ("linker", "app_process")
    } else {
        ("linker64", "app_process64")
    }
}

/// The translating engine `.so` for guest ISA `isa` (a host library, C ABI `atl_engine`): the NB core dlopens it when ART's `initialize` names a foreign ISA. ART hands `initialize` only an app-private directory, so the location is fixed here.
pub fn engine_library(isa: &str) -> String {
    format!("{SYSTEM_LIB}/libatl_engine_{isa}.so")
}

/// The engine's boot executable for guest ISA `isa`: a static guest executable whose first instruction raises BOOT, run by [`engine_library`]'s engine at start; a guest binary, so beside the guest's `linker64`.
pub fn engine_boot(isa: &str) -> String {
    format!("{}/atl_engine_boot", native_bridge_bin(isa))
}

/// The CPU description a native-bridge app's host-side readers (Java, the runtime) see; a device bind-mounts the bridge's `cpuinfo.<isa>.txt` over it (libnativebridge `MountCpuinfo`), here the broker binds atld's guest cpuinfo ([`engine_cpuinfo`]).
pub const PROC_CPUINFO: &str = "/proc/cpuinfo";

/// The engine's cpuinfo probe for guest ISA `isa`: a static guest executable that copies the guest's `/proc/cpuinfo` (the engine's own formatter) to stdout; atld runs it once through [`engine_library`] and binds the output over translated apps' `/proc/cpuinfo`.
pub fn engine_cpuinfo(isa: &str) -> String {
    format!("{}/atl_engine_cpuinfo", native_bridge_bin(isa))
}

/// libEGL's Loader.cpp `VENDOR_LIB_EGL_DIR` for the process's pointer width: where it looks for `lib{EGL,GLESv1_CM,GLESv2}_<ro.hardware.egl>.so`.
pub const VENDOR_EGL: &str = if cfg!(target_pointer_width = "64") {
    "/vendor/lib64/egl"
} else {
    "/vendor/lib/egl"
};
/// The GL driver's three files in [`VENDOR_EGL`], Loader.cpp's `lib<kind>_<ro.hardware.egl>.so` with `ro.hardware.egl=atl`: the driver (atl-egl-driver) as the EGL library and again as the ES2 library (same file, so the dynamic loader maps it once), ANGLE's ES1 library as the ES1 one.
pub const GL_DRIVER_EGL: &str = "libEGL_atl.so";
pub const GL_DRIVER_GLES2: &str = "libGLESv2_atl.so";
pub const GL_DRIVER_GLES1: &str = "libGLESv1_CM_atl.so";
/// ANGLE's EGL library, where Loader.cpp opens the ANGLE driver (`SYSTEM_LIB_PATH`): the driver's ES1 contexts run on it (atl-egl-driver es1.rs).
pub const ANGLE_EGL: &str = if cfg!(target_pointer_width = "64") {
    "/system/lib64/libEGL_angle.so"
} else {
    "/system/lib/libEGL_angle.so"
};
/// The vendor partition's properties (`ro.hardware.egl`), joined into the property area.
pub const VENDOR_BUILD_PROP: &str = "/vendor/build.prop";
/// Framework jars and their libraries (`Environment.getRootDirectory()/framework`).
pub const SYSTEM_FRAMEWORK: &str = "/system/framework";
/// The system fonts (SystemFonts.DEVICE_FONT_DIR); the desktop's font dirs are bound read-only at `<k>/` below it.
pub const SYSTEM_FONTS: &str = "/system/fonts";
/// The CA store Conscrypt's `TrustedCertificateStore` reads (`$ANDROID_ROOT/etc/security/cacerts`).
pub const SYSTEM_CACERTS: &str = "/system/etc/security/cacerts";
/// AOSP's OTA verification certificate archive (`/system/etc/security/otacerts.zip`).
pub const SYSTEM_OTACERTS: &str = "/system/etc/security/otacerts.zip";
/// AOSP's key layout for a keyboard with no own files (`KeyMap::load`'s `Generic` fallback under `$ANDROID_ROOT/usr/keylayout`), where the environment links it.
pub const SYSTEM_GENERIC_KEY_LAYOUT: &str = "/system/usr/keylayout/Generic.kl";
/// `ANDROID_DATA`: per-app install and data dirs, bound writable.
pub const DATA: &str = "/data";
/// Installed packages (`Environment.getDataAppDirectory`): `<DATA_APP>/<package>/base.apk`.
pub const DATA_APP: &str = "/data/app";
/// The system data dir (`Environment.getDataSystemDirectory`): dataDir of package `android` (PackageInfoUtils.initForUser :1062-1068).
pub const DATA_SYSTEM: &str = "/data/system";
/// Credential-encrypted user data (`Environment.getDataUserCeDirectory`): `<DATA_USER>/<user>/<package>`.
pub const DATA_USER: &str = "/data/user";
/// Device-encrypted user data (`Environment.getDataUserDeDirectory`): `<DATA_USER_DE>/<user>/<package>`.
pub const DATA_USER_DE: &str = "/data/user_de";
/// No AOSP path: the XDG cache home of an app process (atld sets `XDG_CACHE_HOME` to it; its writable mount). It is `<passwd home>/.cache` with home = [`DATA`], the dir Mesa disk_cache_os.c and GLib g_get_user_cache_dir
/// resolved with no variable set, so their caches are where they were; fontconfig's writable cache is `fontconfig/` under it.
/// An app on a device cannot list /data (0771 system:system) and finds nothing under this name.
pub const DATA_XDG_CACHE: &str = "/data/.cache";
/// The current profiles of user 0 (`Environment.getDataProfilesDeDirectory`): `<PROFILES_CUR>/<package>/primary.prof` is the app's own, written by its ART saver (AOSP LoadedApk.registerAppInfoToArt).
pub const PROFILES_CUR: &str = "/data/misc/profiles/cur/0";
/// The reference profiles (`Environment.getDataRefProfilesDePackageDirectory`): `<PROFILES_REF>/<package>`; read-only for the app (AOSP: group-readable, only the shared app gid reads it).
pub const PROFILES_REF: &str = "/data/misc/profiles/ref";
/// keystore2's database dir (keystore2.rc: `/system/bin/keystore2 /data/misc/keystore`), its argv[1].
pub const KEYSTORE_DB: &str = "/data/misc/keystore";
/// Host dir under a data root that atld binds at [`KEYSTORE_DB`] in keystore2's sandbox only: outside `device/data`, so no app sandbox's /data reaches it.
pub fn keystore_db_host(data_root: &std::path::Path) -> std::path::PathBuf {
    data_root.join("system").join("keystore")
}
/// AccountManagerService's credential-encrypted database dir (`Environment.getDataSystemCeDirectory(user)`, AccountsDb.CE_DATABASE_NAME): `<DATA_SYSTEM_CE>/<user>/accounts_ce.db`.
pub const DATA_SYSTEM_CE: &str = "/data/system_ce";
/// Its device-encrypted database dir (`Environment.getDataSystemDeDirectory(user)`, AccountsDb.DE_DATABASE_NAME): `<DATA_SYSTEM_DE>/<user>/accounts_de.db`.
pub const DATA_SYSTEM_DE: &str = "/data/system_de";
/// Host path of the account service's CE database for `user` under the services' state dir (`--system-dir`, no app sandbox sees it): the AOSP path below the state dir.
pub fn accounts_ce_db_host(system_dir: &std::path::Path, user: u32) -> std::path::PathBuf {
    host_below(system_dir, DATA_SYSTEM_CE, user, "accounts_ce.db")
}
/// Host path of the account service's DE database for `user`, see [`accounts_ce_db_host`].
pub fn accounts_de_db_host(system_dir: &std::path::Path, user: u32) -> std::path::PathBuf {
    host_below(system_dir, DATA_SYSTEM_DE, user, "accounts_de.db")
}
fn host_below(
    system_dir: &std::path::Path,
    android_dir: &str,
    user: u32,
    file: &str,
) -> std::path::PathBuf {
    let rel = android_dir.trim_start_matches("/data/");
    system_dir.join(rel).join(user.to_string()).join(file)
}
/// bionic's default property area path (`__system_properties_init` without `$ATL_PROP_AREA`): the sandbox's `/dev` is the broker's own, so the area is mounted there and no variable is needed.
pub const PROPERTY_AREA: &str = "/dev/__properties__";
/// The variable naming the property area file a process maps instead of `PROPERTY_AREA` (`ATL_PROP_AREA`): whoever starts the process sets it until the sandbox mounts the area there. The one definition: atl-bionic reads it, the launcher names it, atl-property-service prints it.
pub const PROPERTY_AREA_ENV: &str = "ATL_PROP_AREA";
/// The shared storage root (Environment's external storage, the path the mount service reports for the emulated primary): app_spawn mounts each package's Android/data and Android/obb under it.
pub const SHARED_STORAGE: &str = "/storage/emulated/0";
/// The legacy external storage link, pointing at `SHARED_STORAGE`.
pub const SDCARD: &str = "/sdcard";

/// Path roots that make a string literal an Android path for the gate: a literal equal to one or below one (`<root>/...`). Covers partitions not laid out yet, so their first use comes here too.
pub const ROOTS: &[&str] = &[
    "/system",
    "/system_ext",
    "/vendor",
    "/odm",
    "/product",
    "/metadata",
    "/apex",
    "/data",
    "/dev/__properties__",
    "/storage",
    "/sdcard",
    "/mnt",
];

/// A package name as atld's commit accepts it, and the only form run-apk builds paths from: ASCII letters, digits, `.` and `_`, not starting with `.`. Empty is no name.
pub fn valid_package_name(package: &str) -> bool {
    !package.is_empty()
        && package
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        && !package.starts_with('.')
}

/// Whether a staged file at Android path `at` (absolute or partition-relative) must be a regular file, not a link: a `<partition>/etc/` config, as on a device. Its readers open it O_NOFOLLOW, so a link
/// is ELOOP: libnativeloader's public lists (aborts), the bionic linker's ld.config (linker_config.cpp `ReadFileToString` without follow_symlinks: the default namespace config instead).
/// Anything else stays a link: a copied ANGLE ES1 library no longer finds its siblings (app gate es1Version 0).
pub fn staged_as_file(at: &std::path::Path) -> bool {
    at.components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .nth(1)
        .is_some_and(|c| c.as_os_str() == "etc")
}

#[cfg(test)]
mod tests {
    use super::{
        VENDOR, ld_config_abi, native_bridge_exes, native_bridge_lib, native_bridge_lib_in,
        staged_as_file, valid_package_name,
    };
    use std::path::Path;

    /// The partition's own `etc` dir only, absolute or relative; a deeper `etc` or a lib is a link.
    #[test]
    fn only_partition_etc_files_are_staged_as_files() {
        for f in [
            "/system/etc/ld.config.x86_64.txt",
            "system/etc/public.libraries.txt",
            "/vendor/etc/vintf/manifest.xml",
        ] {
            assert!(staged_as_file(Path::new(f)), "{f}");
        }
        for l in [
            "/system/lib64/libc++.so",
            "/system/lib64/etc/x",
            "/etc",
            "system",
        ] {
            assert!(!staged_as_file(Path::new(l)), "{l}");
        }
    }

    /// Soong's install names (frameworks/libs/native_bridge_support android_api/linker and app_process Android.bp): `stem` + the lib64-only `suffix: "64"`; no lib32 suffix on either.
    #[test]
    fn guest_exes_take_soong_install_names() {
        assert_eq!(native_bridge_exes(64), ("linker64", "app_process64"));
        assert_eq!(native_bridge_exes(32), ("linker", "app_process"));
    }

    /// Literal paths: `lib` for 32-bit, `lib64` for 64-bit, the ISA dir last, on the system and on any partition; the config is named by the ABI string.
    #[test]
    fn native_bridge_dirs_take_the_soong_layout() {
        assert_eq!(native_bridge_lib("arm64", 64), "/system/lib64/arm64");
        assert_eq!(native_bridge_lib("arm", 32), "/system/lib/arm");
        assert_eq!(
            native_bridge_lib_in(VENDOR, "x86_64", 64),
            "/vendor/lib64/x86_64"
        );
        assert_eq!(native_bridge_lib_in(VENDOR, "arm", 32), "/vendor/lib/arm");
        assert_eq!(
            ld_config_abi("riscv64"),
            "/system/etc/ld.config.riscv64.txt"
        );
    }

    /// Each example is one clause of the rule: charset, leading `.`, separator, empty, non-ASCII.
    #[test]
    fn package_names_follow_the_commit_rule() {
        for ok in ["com.example.app", "a", "A_b.c1", "x..y"] {
            assert!(valid_package_name(ok), "{ok:?} is a package name");
        }
        for bad in [
            "",
            ".",
            "..",
            ".x",
            "/home/u/proj",
            "../x",
            "a/b",
            "a b",
            "a-b",
            "a\u{e9}",
            "a\0",
        ] {
            assert!(!valid_package_name(bad), "{bad:?} is no package name");
        }
    }
}
