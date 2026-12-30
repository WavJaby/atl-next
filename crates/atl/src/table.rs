// SPDX-License-Identifier: AGPL-3.0-or-later
//! The install table: every host path atld reads as one [`Input`], with its place in an install root and the [`Component`] that carries it.
//! The install root is `bin/{atl,atl-launch}`, `lib/atl/**` (executables, ART, libraries) and `share/atl/**` (data); `cargo xtask dist` writes it from this table and [`crate::Tree::at_root`] reads it.

use std::fmt;

/// An installable part: `Base` is always there; the others are optional parts a tree may lack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Component {
    Base,
    /// The graphics allocator HAL, the mapper library and the GPU and Vulkan probes (`--gralloc`, `--gpu-probe`, `--vk-probe`).
    Gpu,
    /// keystore2, the KeyMint HAL and their VINTF fragments.
    Keystore,
    /// The guest CPU info source of a foreign ISA's engine (`--cpuinfo-probe`).
    Engine,
}

impl Component {
    pub const ALL: [Component; 4] = [
        Component::Base,
        Component::Gpu,
        Component::Keystore,
        Component::Engine,
    ];

    /// The name in `share/atl/components`.
    pub fn name(self) -> &'static str {
        match self {
            Component::Base => "base",
            Component::Gpu => "gpu",
            Component::Keystore => "keystore",
            Component::Engine => "engine",
        }
    }

    pub fn from_name(name: &str) -> Option<Component> {
        Component::ALL.into_iter().find(|c| c.name() == name)
    }
}

/// Whether an input is one file or a directory (a library dir, the fonts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// One host path atld is given. The harness maps each to its build-dir path ([`crate::Tree::from_sources`]); an install root holds it at [`Input::rel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Input {
    Atld,
    Binderd,
    Sandbox,
    FlatpakSpawn,
    Servicemanager,
    Services,
    Am,
    Screencap,
    Installer,
    /// The api-impl dex the installer runs from (`--installer-class-path`).
    InstallerClassPath,
    /// The dexopt helper (`--artd`), which starts the ART root's `bin/` programs.
    Artd,
    Launcher,
    ArtRoot,
    /// `<art root>/lib64`: the ART runtime's libraries.
    ArtLibDir,
    /// The NativeBridge core's directory (ART of every app process opens it by name).
    NativeBridgeLibDir,
    /// The platform module's directory (`libatl_platform_ui_linux.so`, which the app launcher's facade opens by name).
    PlatformModuleDir,
    /// The NSS module's directory (`libnss_atlblock.so.2`, which glibc opens by name in an app under `--block-ads on`).
    NssDir,
    FrameworkRes,
    BuildProp,
    /// atld's `--font-data`: AOSP's font tables.
    FontData,
    Health,
    HealthFragment,
    GpuProbe,
    VkProbe,
    Gralloc,
    /// The directory of `mapper.atl.so`.
    MapperDir,
    Keystore2,
    Keymint,
    Keystore2Fragment,
    KeymintFragment,
    SharedSecretFragment,
    SecureClockFragment,
    CpuinfoProbe,
}

impl Input {
    /// Every input, in the order [`crate::Tree`] lists a missing one.
    pub const ALL: [Input; 33] = [
        Input::Atld,
        Input::Binderd,
        Input::Sandbox,
        Input::FlatpakSpawn,
        Input::Servicemanager,
        Input::Services,
        Input::Am,
        Input::Screencap,
        Input::Installer,
        Input::InstallerClassPath,
        Input::Artd,
        Input::Launcher,
        Input::ArtRoot,
        Input::ArtLibDir,
        Input::NativeBridgeLibDir,
        Input::PlatformModuleDir,
        Input::NssDir,
        Input::FrameworkRes,
        Input::BuildProp,
        Input::FontData,
        Input::Health,
        Input::HealthFragment,
        Input::GpuProbe,
        Input::VkProbe,
        Input::Gralloc,
        Input::MapperDir,
        Input::Keystore2,
        Input::Keymint,
        Input::Keystore2Fragment,
        Input::KeymintFragment,
        Input::SharedSecretFragment,
        Input::SecureClockFragment,
        Input::CpuinfoProbe,
    ];

    pub fn component(self) -> Component {
        match self {
            Input::GpuProbe | Input::VkProbe | Input::Gralloc | Input::MapperDir => Component::Gpu,
            Input::Keystore2
            | Input::Keymint
            | Input::Keystore2Fragment
            | Input::KeymintFragment
            | Input::SharedSecretFragment
            | Input::SecureClockFragment => Component::Keystore,
            Input::CpuinfoProbe => Component::Engine,
            _ => Component::Base,
        }
    }

    pub fn kind(self) -> Kind {
        match self {
            Input::ArtRoot
            | Input::ArtLibDir
            | Input::NativeBridgeLibDir
            | Input::PlatformModuleDir
            | Input::NssDir
            | Input::FontData
            | Input::MapperDir => Kind::Dir,
            _ => Kind::File,
        }
    }

    /// The path in an install root.
    pub fn rel(self) -> &'static str {
        match self {
            Input::Atld => "lib/atl/bin/atld",
            Input::Binderd => "lib/atl/bin/atl-binderd",
            Input::Sandbox => "lib/atl/bin/atl-sandbox",
            Input::FlatpakSpawn => "lib/atl/bin/atl-flatpak-spawn",
            Input::Servicemanager => "lib/atl/bin/servicemanager",
            Input::Services => "lib/atl/bin/atl-system-services",
            Input::Am => "lib/atl/bin/atl-am",
            Input::Screencap => "lib/atl/bin/atl-screencap",
            Input::Installer => "lib/atl/bin/atl-installer",
            Input::InstallerClassPath => "lib/atl/api-impl/classes.dex",
            Input::Artd => "lib/atl/bin/atl-artd",
            Input::Launcher => "lib/atl/bin/atl-app-launcher",
            Input::ArtRoot => "lib/atl/art",
            Input::ArtLibDir => "lib/atl/art/lib64",
            Input::NativeBridgeLibDir => "lib/atl/native-bridge/lib",
            Input::PlatformModuleDir => "lib/atl/ui-module/lib",
            Input::NssDir => "lib/atl/nss/lib",
            Input::FrameworkRes => "share/atl/framework-res.apk",
            Input::BuildProp => "share/atl/build.prop",
            Input::FontData => "share/atl/fonts",
            Input::Health => "lib/atl/bin/android.hardware.health-service.example",
            Input::HealthFragment => "share/atl/vintf/health.xml",
            Input::GpuProbe => "lib/atl/bin/atl-egl-probe",
            Input::VkProbe => "lib/atl/bin/atl-vulkan-driver-probe",
            Input::Gralloc => "lib/atl/bin/atl-gralloc-allocator",
            Input::MapperDir => "lib/atl/gralloc/lib",
            Input::Keystore2 => "lib/atl/bin/keystore2",
            Input::Keymint => "lib/atl/bin/android.hardware.security.keymint-service.nonsecure",
            Input::Keystore2Fragment => "share/atl/vintf/keystore2.xml",
            Input::KeymintFragment => "share/atl/vintf/keymint.xml",
            Input::SharedSecretFragment => "share/atl/vintf/sharedsecret.xml",
            Input::SecureClockFragment => "share/atl/vintf/secureclock.xml",
            Input::CpuinfoProbe => "lib/atl/bin/atl-engine-cpuinfo",
        }
    }

    /// The partition a VINTF fragment input is declared in (`--vintf-fragment <partition>=<file>`); None for any other input.
    pub fn vintf_partition(self) -> Option<&'static str> {
        match self {
            Input::HealthFragment
            | Input::KeymintFragment
            | Input::SharedSecretFragment
            | Input::SecureClockFragment => Some("vendor"),
            Input::Keystore2Fragment => Some("system"),
            _ => None,
        }
    }
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} ({})", self.rel())
    }
}

/// The install root's declaration of itself ([`crate::Manifest`]): its components, the device ABIs, the boot jars' order, the `--file` placements and every file's digest.
pub const MANIFEST: &str = "install.manifest";
/// Where the boot jars the manifest names live.
pub const BOOT_DIR: &str = "lib/atl/boot";
/// The directory of the `--file` placements (`<files>/<android path>`): the manifest's rows below it.
pub const FILES_DIR: &str = "share/atl/files";

/// The product's own executables, which atld does not read: (cargo binary, path in an install root). The user runs `bin/atl`; `bin/atl-launch` is the desktop-entry and GPU-choice binary.
pub const PRODUCT_BINS: [(&str, &str); 2] = [("atl", "bin/atl"), ("atl-launch", "bin/atl-launch")];

/// The symlinks of an install root that name an absolute path, which exists only inside the app sandbox: (path in the root, target). Every other link is relative and stays inside the root (the dist gate).
pub const ABSOLUTE_LINKS: [(&str, &str); 1] = [(
    "lib/atl/art/etc/security/cacerts",
    atl_android_paths::SYSTEM_CACERTS,
)];

/// AOSP's keyboard files (`frameworks/base/data/keyboards`) and where each goes below /system (AOSP's own places: InputDevice.cpp getInputDeviceConfigurationFilePathByName): the input service loads the `.kcm` maps through atl-libinput at start, the app's input thread the `.kl` layout.
pub const KEYBOARD_FILES: [(&str, &str); 3] = [
    ("Virtual.kcm", "usr/keychars"),
    ("Generic.kcm", "usr/keychars"),
    ("Generic.kl", "usr/keylayout"),
];

/// The Android path of a keyboard file.
pub fn keyboard_path(file: &str, dir: &str) -> String {
    format!("{}/{dir}/{file}", atl_android_paths::SYSTEM)
}

/// The `atl` client that goes with the atld at `atld`: `<root>/bin/atl` when atld sits at its place in an install root, else the one beside it (a build dir).
pub fn client_beside(atld: &std::path::Path) -> std::path::PathBuf {
    let place = std::path::Path::new(Input::Atld.rel());
    match atld
        .ends_with(place)
        .then(|| atld.ancestors().nth(place.components().count()))
        .flatten()
    {
        Some(root) => root.join(PRODUCT_BINS[0].1),
        None => atld.with_file_name(PRODUCT_BINS[0].0),
    }
}
