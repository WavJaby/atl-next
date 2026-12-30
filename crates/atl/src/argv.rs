// SPDX-License-Identifier: AGPL-3.0-or-later
//! [`atld_argv`]: the one composition of atld's command line from a [`Tree`] and a [`Session`]. `atl run` and the test harness both call it; the harness appends only its test knobs.

use std::ffi::OsString;
use std::path::PathBuf;

use atl_data_root::holder::{IdleExit, IdleExitArg};
use atl_services_types::compositor_registry::{OverlayMode, TiltKeys};
use atl_specialize::Landlock;

use crate::table::{Input, KEYBOARD_FILES, keyboard_path};
use crate::tree::{Error, Tree};

/// The ad list atld keeps under the cache root (atld ad_block).
pub const AD_LIST_FILE: &str = "ad-hosts.txt";

/// `--block-ads` (atld ad_block): ad domains and their subdomains answer 0.0.0.0 / :: to every app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum BlockAds {
    #[default]
    Off,
    On,
}

impl std::fmt::Display for BlockAds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BlockAds::Off => "off",
            BlockAds::On => "on",
        })
    }
}

/// `--in-app-purchases`: `off` leaves no app a store billing service to bind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum InAppPurchases {
    Off,
    #[default]
    On,
}

impl std::fmt::Display for InAppPurchases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            InAppPurchases::Off => "off",
            InAppPurchases::On => "on",
        })
    }
}

/// What one launch chooses beyond the tree: the product flags of atld, in the order [`atld_argv`] emits them.
#[derive(Clone, Debug)]
pub struct Session {
    /// The desktop adaptations (CLAUDE.md behaviour decision 2): the left mouse button as one finger, Esc as Back, ATL ends with its last app (`--idle-exit`, the one that `atl start` turns off), the host network as Wi-Fi, dark mode following the desktop, held keys tilting the device (`auto`: only a host without an accelerometer).
    /// `block_ads` (off by default) blocks ad hosts; `in_app_purchases` (on by default) off hides the store's billing service.
    pub mouse_touch: bool,
    pub esc_back: bool,
    pub idle_exit: IdleExitArg,
    pub network_as_wifi: bool,
    pub follow_desktop_theme: bool,
    pub tilt_keys: TiltKeys,
    /// The debug overlay's start state (`--debug-overlay`); the chord toggles it at run time either way.
    pub debug_overlay: OverlayMode,
    pub block_ads: BlockAds,
    pub in_app_purchases: InAppPurchases,
    /// The runtime root atld builds (`--root`).
    pub root: PathBuf,
    pub data_root: PathBuf,
    /// atld `--desktop-home`, `DIR` or `none`; None: atld's default, the user's data home.
    pub desktop_home: Option<OsString>,
    /// Hand atld the `flatpak-spawn` shim (the apps' web-process channel); always for a product launch.
    pub flatpak_spawn: bool,
    /// Library dirs after the tree's own on every process's library path (a remote test bundle's libc++).
    pub extra_lib_dirs: Vec<PathBuf>,
    pub log_tags: String,
    pub headless_pointer: Option<String>,
    /// `WxH@hz,dpi,rotation`.
    pub monitor: Option<String>,
    /// The display declared in dp, `WxH`.
    pub declared: Option<String>,
    /// The app processes' UI mode (`gtk`).
    pub ui: Option<String>,
    /// `KEY=VALUE` for every app process.
    pub app_env: Vec<String>,
    /// atld's `--landlock`: `Required`, or `WhenAvailable` (desktop adaptation for kernels without Landlock). `Off` is the zygote's own, not a setting: atld refuses it.
    pub landlock: Landlock,
    pub skip_setup_wizard: bool,
    pub relaunch_after_update: bool,
    pub grant_notifications: bool,
    pub partial_multi_arch: bool,
    /// atld `--package` files (the APKs to install at start).
    pub packages: Vec<PathBuf>,
    /// The package to launch, or `<package>/<class>` for one of its launcher activities.
    pub launch: Option<String>,
}

impl Session {
    /// The product launch of `root` with `data_root`: the desktop adaptations on, a GTK window, Landlock required, the desktop defaults of atld's own switches.
    pub fn product(root: PathBuf, data_root: PathBuf) -> Session {
        Session {
            mouse_touch: true,
            esc_back: true,
            idle_exit: IdleExitArg::Value(IdleExit::Now),
            network_as_wifi: true,
            follow_desktop_theme: true,
            tilt_keys: TiltKeys::Auto,
            debug_overlay: OverlayMode::Off,
            block_ads: BlockAds::Off,
            in_app_purchases: InAppPurchases::On,
            root,
            data_root,
            desktop_home: None,
            flatpak_spawn: true,
            extra_lib_dirs: Vec::new(),
            log_tags: "*:i".to_owned(),
            headless_pointer: None,
            monitor: None,
            declared: None,
            ui: Some("gtk".to_owned()),
            app_env: Vec::new(),
            landlock: Landlock::Required,
            skip_setup_wizard: true,
            relaunch_after_update: true,
            grant_notifications: true,
            partial_multi_arch: true,
            packages: Vec::new(),
            launch: None,
        }
    }
}

fn flag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// atld's arguments (without the program, `tree.path(Input::Atld)`): the flags of the product launch, one per input the tree holds and per choice of `session`.
/// Optional parts (GPU, keystore, a foreign engine) are emitted when the tree holds their inputs.
pub fn atld_argv(tree: &Tree, session: &Session) -> Result<Vec<OsString>, Error> {
    let mut a: Vec<OsString> = Vec::new();
    let mut put = |parts: &[&std::ffi::OsStr]| a.extend(parts.iter().map(|p| (*p).to_owned()));
    let os = std::ffi::OsStr::new;
    put(&[
        os("--mouse-touch"),
        os(flag(session.mouse_touch)),
        os("--esc-back"),
        os(flag(session.esc_back)),
        os("--idle-exit"),
        os(&session.idle_exit.to_string()),
        os("--network-as-wifi"),
        os(flag(session.network_as_wifi)),
        os("--follow-desktop-theme"),
        os(flag(session.follow_desktop_theme)),
        os("--tilt-keys"),
        os(&session.tilt_keys.to_string()),
        os("--debug-overlay"),
        os(&session.debug_overlay.to_string()),
        os("--block-ads"),
        os(&session.block_ads.to_string()),
        os("--in-app-purchases"),
        os(&session.in_app_purchases.to_string()),
    ]);
    for (host, at) in &tree.placed {
        a.push("--file".into());
        a.push(format!("{}={at}", host.display()).into());
    }
    for (flag, input) in [
        ("--gpu-probe", Input::GpuProbe),
        ("--vk-probe", Input::VkProbe),
        ("--cpuinfo-probe", Input::CpuinfoProbe),
        ("--gralloc", Input::Gralloc),
    ] {
        if let Some(p) = tree.get(input) {
            a.push(flag.into());
            a.push(p.into());
        }
    }
    a.push("--health".into());
    a.push(tree.path(Input::Health)?.into());
    let fragment = |a: &mut Vec<OsString>, input: Input, path: &std::path::Path| {
        let partition = input.vintf_partition().unwrap_or("vendor");
        a.push("--vintf-fragment".into());
        a.push(format!("{partition}={}", path.display()).into());
    };
    fragment(
        &mut a,
        Input::HealthFragment,
        tree.path(Input::HealthFragment)?,
    );
    if let Some(keystore2) = tree.get(Input::Keystore2) {
        a.push("--keystore2".into());
        a.push(keystore2.into());
        a.push("--keymint".into());
        a.push(tree.path(Input::Keymint)?.into());
        for input in [
            Input::Keystore2Fragment,
            Input::KeymintFragment,
            Input::SharedSecretFragment,
            Input::SecureClockFragment,
        ] {
            fragment(&mut a, input, tree.path(input)?);
        }
    }
    a.push("--root".into());
    a.push(session.root.clone().into());
    a.push("--binderd".into());
    a.push(tree.path(Input::Binderd)?.into());
    a.push("--sandbox".into());
    a.push(tree.path(Input::Sandbox)?.into());
    a.push("--data-root".into());
    a.push(session.data_root.clone().into());
    if let Some(home) = &session.desktop_home {
        a.push("--desktop-home".into());
        a.push(home.clone());
    }
    if session.flatpak_spawn {
        a.push("--flatpak-spawn".into());
        a.push(tree.path(Input::FlatpakSpawn)?.into());
    }
    for (flag, input) in [
        ("--servicemanager", Input::Servicemanager),
        ("--services", Input::Services),
        ("--am", Input::Am),
        ("--screencap", Input::Screencap),
        ("--launcher", Input::Launcher),
        ("--installer", Input::Installer),
        ("--installer-class-path", Input::InstallerClassPath),
        ("--artd", Input::Artd),
    ] {
        a.push(flag.into());
        a.push(tree.path(input)?.into());
    }
    // the ART libraries, the NativeBridge core's, the platform module's, the NSS module's, the allocator's mapper (a PathBuf would take an absolute second as a replacement), then the session's own
    let mut lib_path = OsString::from(tree.path(Input::ArtLibDir)?);
    let dirs = [
        Input::NativeBridgeLibDir,
        Input::PlatformModuleDir,
        Input::NssDir,
        Input::MapperDir,
    ]
    .into_iter()
    .filter_map(|i| tree.get(i).map(std::path::Path::as_os_str))
    .chain(session.extra_lib_dirs.iter().map(|d| d.as_os_str()));
    // PlatformModuleDir, NativeBridgeLibDir and NssDir are required
    tree.path(Input::NativeBridgeLibDir)?;
    tree.path(Input::PlatformModuleDir)?;
    tree.path(Input::NssDir)?;
    for dir in dirs {
        lib_path.push(":");
        lib_path.push(dir);
    }
    a.push("--lib-path".into());
    a.push(lib_path);
    for (flag, input) in [
        ("--art-root", Input::ArtRoot),
        ("--build-prop", Input::BuildProp),
        ("--framework-res", Input::FrameworkRes),
        ("--font-data", Input::FontData),
    ] {
        a.push(flag.into());
        a.push(tree.path(input)?.into());
    }
    for (host, at) in &tree.keyboards {
        a.push("--file".into());
        a.push(format!("{}={at}", host.display()).into());
    }
    a.push("--log-tags".into());
    a.push(session.log_tags.clone().into());
    for (flag, value) in [
        ("--headless-pointer", &session.headless_pointer),
        ("--monitor", &session.monitor),
        ("--declare-display", &session.declared),
        ("--ui", &session.ui),
    ] {
        if let Some(v) = value {
            a.push(flag.into());
            a.push(v.into());
        }
    }
    for var in &session.app_env {
        a.push("--app-env".into());
        a.push(var.into());
    }
    a.push("--landlock".into());
    a.push(session.landlock.to_string().into());
    for (flag, value) in [
        ("--skip-setup-wizard", session.skip_setup_wizard),
        ("--relaunch-after-update", session.relaunch_after_update),
        ("--grant-notifications", session.grant_notifications),
        ("--partial-multi-arch", session.partial_multi_arch),
    ] {
        a.push(flag.into());
        a.push(self::flag(value).into());
    }
    for jar in &tree.boot {
        a.push("--boot-jar".into());
        a.push(jar.into());
    }
    for abi in &tree.abis {
        a.push("--abi".into());
        a.push(format!("{}={}", abi.abi, abi.isa).into());
    }
    for package in &session.packages {
        a.push("--package".into());
        a.push(package.into());
    }
    if let Some(p) = &session.launch {
        a.push("--launch".into());
        a.push(p.into());
    }
    Ok(a)
}

/// The keyboard rows of a tree built from `dir` (AOSP's keyboards dir): [`KEYBOARD_FILES`] with their Android paths.
pub fn keyboard_rows(dir: &std::path::Path) -> Vec<(PathBuf, String)> {
    KEYBOARD_FILES
        .iter()
        .map(|(file, below)| (dir.join(file), keyboard_path(file, below)))
        .collect()
}
