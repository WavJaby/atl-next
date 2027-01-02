// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-launch: how a user starts an ATL app on the GPU they chose. ATL selects no GPU and reads no GPU env var: the desktop decides.
//! - `default`: the command runs unchanged, on the desktop's default GPU.
//! - `discrete`: from a terminal the command is re-executed through `switcherooctl launch` (switcheroo-control), which applies the desktop's own offload env for the non-default GPU;
//!   from a desktop launcher the app's `.desktop` entry carries `PrefersNonDefaultGPU=true` (Desktop Entry spec 1.4) and the launcher applies it. No switcherooctl -> [`LaunchError::NoSwitcheroo`], never a silent fallback.
//! - the per-app preferences live in one TOML file ([`Settings`]); the launcher entries (platform-host `LauncherEntries`, written by atld on install) are rendered from it, and `set-gpu` / `set-desktop-entry` re-render them.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use atl_data_root::holder::IdleExit;
use serde::{Deserialize, Serialize};

/// switcheroo-control's CLI. `launch [--gpu N] CMD...` runs CMD with the env switcheroo publishes for GPU N, default the first non-default GPU [recall: switcherooctl(1); source fetch was blocked].
pub const SWITCHEROOCTL: &str = "switcherooctl";

/// The GPU an app runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Gpu {
    /// The desktop's default GPU: nothing changes.
    #[default]
    Default,
    /// The desktop's non-default (discrete) GPU, chosen by the desktop's own mechanism.
    Discrete,
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error(
        "--gpu=discrete needs `switcherooctl` (switcheroo-control) on PATH, which applies the desktop's offload env; it is not installed. Install switcheroo-control, or run the command with the GPU driver's own offload variables set (NVIDIA: __NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia __VK_LAYER_NV_optimus=NVIDIA_only; Mesa: DRI_PRIME=1) and --gpu=default"
    )]
    NoSwitcheroo,
    #[error("no command given")]
    NoCommand,
    #[error("cannot execute {program:?}: {source}")]
    Exec {
        program: OsString,
        source: std::io::Error,
    },
}

/// The argv that runs `cmd` on `gpu`.
pub fn argv(gpu: Gpu, cmd: &[OsString]) -> Result<Vec<OsString>, LaunchError> {
    if cmd.is_empty() {
        return Err(LaunchError::NoCommand);
    }
    Ok(match gpu {
        Gpu::Default => cmd.to_vec(),
        Gpu::Discrete => [OsString::from(SWITCHEROOCTL), OsString::from("launch")]
            .into_iter()
            .chain(cmd.iter().cloned())
            .collect(),
    })
}

/// Replaces the process with `argv`; returns only on failure. A missing switcherooctl is the named error, any other failure names the program.
#[expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "the user's launcher runs before any sandbox: it execs atld (the broker's host) or switcherooctl, never an app process"
)]
pub fn exec(argv: &[OsString]) -> LaunchError {
    use std::os::unix::process::CommandExt;
    let Some((program, args)) = argv.split_first() else {
        return LaunchError::NoCommand;
    };
    let source = std::process::Command::new(program).args(args).exec();
    if program == SWITCHEROOCTL && source.kind() == std::io::ErrorKind::NotFound {
        return LaunchError::NoSwitcheroo;
    }
    LaunchError::Exec {
        program: program.clone(),
        source,
    }
}

/// Per-app preferences, keyed by package name: `[apps."<package>"] gpu = "discrete"`, `desktop_entry = false`, `relaxed_float = true`, `gl_name = false`; and `[desktop] entries = false` for all apps. A package not listed runs on `default`, gets a launcher entry and has relaxed float if it is a game.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub desktop: DesktopSettings,
    #[serde(default)]
    pub apps: BTreeMap<String, AppSettings>,
    #[serde(default, skip_serializing_if = "BackgroundSettings::is_default")]
    pub background: BackgroundSettings,
}

/// `[background]`: ATL started with no app (`atl start`).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundSettings {
    /// How long it stays with nothing in use: `30m`, `2h`, or `never`. Default 2 h (desktop adaptation: mail arrives for a while, a forgotten ATL does not stay).
    #[serde(
        default = "idle_exit_default",
        serialize_with = "write_idle_exit",
        deserialize_with = "read_idle_exit"
    )]
    pub idle_exit: IdleExit,
}

impl BackgroundSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for BackgroundSettings {
    fn default() -> Self {
        Self {
            idle_exit: idle_exit_default(),
        }
    }
}

fn idle_exit_default() -> IdleExit {
    IdleExit::After(Duration::from_secs(2 * 60 * 60))
}

fn write_idle_exit<S: serde::Serializer>(v: &IdleExit, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(v)
}

fn read_idle_exit<'de, D: serde::Deserializer<'de>>(d: D) -> Result<IdleExit, D::Error> {
    use serde::de::Error;
    let text = String::deserialize(d)?;
    match text.parse().map_err(D::Error::custom)? {
        IdleExit::Now => Err(D::Error::custom(format!(
            "idle_exit `{text}` would end ATL at once"
        ))),
        v => Ok(v),
    }
}

/// `[desktop]`: ATL's launcher entries as a whole.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSettings {
    /// Write a launcher entry (+ icon) per installed app; false leaves the desktop alone. Default true (desktop adaptation, CLAUDE.md decision 2).
    #[serde(default = "yes")]
    pub entries: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self { entries: true }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub gpu: Gpu,
    /// This app's launcher entry; false = none for this app. Stored only when false.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub desktop_entry: bool,
    /// This app's relaxed float; absent = by its category (on for games). Stored only when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relaxed_float: Option<bool>,
    /// Whether this app's own code reads `ATL` as the graphics card's name; absent = by its category (on for games). Stored only when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gl_name: Option<bool>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            gpu: Gpu::Default,
            desktop_entry: true,
            relaxed_float: None,
            gl_name: None,
        }
    }
}

/// `auto` / `on` / `off` of a per-app switch, as atld's `--relaxed-float`, `--gl-name` and `--code-clear` and `atl-launch set-relaxed-float` / `set-gl-name` take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AutoSwitch {
    /// By what is more specific: the app's setting where one is stored, else on for games.
    Auto,
    On,
    Off,
}

impl AutoSwitch {
    /// What a per-app setting holds for it: `auto` is no setting.
    fn stored(self) -> Option<bool> {
        match self {
            Self::Auto => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl Settings {
    /// Reads `path`; a missing file is the empty settings.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        use anyhow::Context;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(path, toml::to_string(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn gpu(&self, package: &str) -> Gpu {
        self.apps.get(package).map(|a| a.gpu).unwrap_or_default()
    }

    pub fn set_gpu(&mut self, package: &str, gpu: Gpu) {
        self.apps.entry(package.to_owned()).or_default().gpu = gpu;
    }

    /// Does `package` get a launcher entry: the global switch and its own.
    pub fn desktop_entry(&self, package: &str) -> bool {
        self.desktop.entries && self.apps.get(package).is_none_or(|a| a.desktop_entry)
    }

    pub fn set_desktop_entry(&mut self, package: &str, on: bool) {
        self.apps
            .entry(package.to_owned())
            .or_default()
            .desktop_entry = on;
    }

    /// `package`'s own relaxed float setting; None: by its category.
    pub fn relaxed_float(&self, package: &str) -> Option<bool> {
        self.apps.get(package).and_then(|a| a.relaxed_float)
    }

    pub fn set_relaxed_float(&mut self, package: &str, value: AutoSwitch) {
        self.apps
            .entry(package.to_owned())
            .or_default()
            .relaxed_float = value.stored();
    }

    /// `package`'s own GL renderer name setting; None: by its category.
    pub fn gl_name(&self, package: &str) -> Option<bool> {
        self.apps.get(package).and_then(|a| a.gl_name)
    }

    pub fn set_gl_name(&mut self, package: &str, value: AutoSwitch) {
        self.apps.entry(package.to_owned()).or_default().gl_name = value.stored();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn default_runs_the_command_unchanged() {
        assert_eq!(
            argv(Gpu::Default, &os(&["atld", "--root", "r"])).unwrap(),
            os(&["atld", "--root", "r"])
        );
    }

    #[test]
    fn discrete_goes_through_switcherooctl_launch() {
        assert_eq!(
            argv(Gpu::Discrete, &os(&["atld", "--root", "r"])).unwrap(),
            os(&["switcherooctl", "launch", "atld", "--root", "r"])
        );
    }

    #[test]
    fn empty_command_is_refused() {
        assert!(matches!(
            argv(Gpu::Discrete, &[]),
            Err(LaunchError::NoCommand)
        ));
    }

    // missing switcherooctl and the exec argv with a stub on PATH: tests/cli.rs (needs its own PATH, so a child process)

    #[test]
    fn other_exec_failures_name_the_program() {
        let e = exec(&os(&["/nonexistent/atld"]));
        assert!(matches!(e, LaunchError::Exec { .. }), "{e}");
    }

    #[test]
    fn settings_round_trip_and_default() {
        let dir = std::env::temp_dir().join(format!("atl-launch-settings-{}", std::process::id()));
        let path = dir.join("apps.toml");
        let mut s = Settings::load(&path).unwrap();
        assert_eq!(s.gpu("com.example.game"), Gpu::Default);
        s.set_gpu("com.example.game", Gpu::Discrete);
        s.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        // the stored form is the documented one: [apps."<package>"] gpu = "discrete"
        assert!(
            text.contains("[apps.\"com.example.game\"]") && text.contains("gpu = \"discrete\""),
            "{text}"
        );
        assert_eq!(
            Settings::load(&path).unwrap().gpu("com.example.game"),
            Gpu::Discrete
        );
        assert_eq!(
            Settings::load(&path).unwrap().gpu("com.example.other"),
            Gpu::Default
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_background_idle_exit_defaults_to_two_hours_and_is_never_zero() {
        let read = |text: &str| toml::from_str::<Settings>(text).map(|s| s.background.idle_exit);
        let hours = |n: u64| IdleExit::After(Duration::from_secs(n * 3600));
        assert_eq!(read("").unwrap(), hours(2));
        assert_eq!(read("[background]\n").unwrap(), hours(2));
        assert_eq!(
            read("[background]\nidle_exit = \"3h\"\n").unwrap(),
            hours(3)
        );
        assert_eq!(
            read("[background]\nidle_exit = \"never\"\n").unwrap(),
            IdleExit::Never
        );
        for bad in ["\"0\"", "\"0m\"", "\"2\"", "2"] {
            assert!(
                read(&format!("[background]\nidle_exit = {bad}\n")).is_err(),
                "{bad}"
            );
        }
        let mut s = Settings::default();
        assert!(!toml::to_string(&s).unwrap().contains("background"));
        s.background.idle_exit = IdleExit::Never;
        assert!(
            toml::to_string(&s)
                .unwrap()
                .contains("idle_exit = \"never\"")
        );
    }

    #[test]
    fn relaxed_float_setting_round_trips_and_a_default_is_not_stored() {
        let mut s = Settings::default();
        for (value, stored, line) in [
            (AutoSwitch::On, Some(true), Some("relaxed_float = true")),
            (AutoSwitch::Off, Some(false), Some("relaxed_float = false")),
            (AutoSwitch::Auto, None, None),
        ] {
            s.set_relaxed_float("com.example.game", value);
            let text = toml::to_string(&s).unwrap();
            match line {
                Some(line) => assert!(text.contains(line), "{text}"),
                None => assert!(!text.contains("relaxed_float"), "{text}"),
            }
            let read: Settings = toml::from_str(&text).unwrap();
            assert_eq!(read.relaxed_float("com.example.game"), stored, "{text}");
            assert_eq!(read.relaxed_float("com.example.other"), None);
        }
    }

    #[test]
    fn gl_name_setting_round_trips_and_a_default_is_not_stored() {
        let mut s = Settings::default();
        for (value, stored, line) in [
            (AutoSwitch::On, Some(true), Some("gl_name = true")),
            (AutoSwitch::Off, Some(false), Some("gl_name = false")),
            (AutoSwitch::Auto, None, None),
        ] {
            s.set_gl_name("com.example.game", value);
            let text = toml::to_string(&s).unwrap();
            match line {
                Some(line) => assert!(text.contains(line), "{text}"),
                None => assert!(!text.contains("gl_name"), "{text}"),
            }
            let read: Settings = toml::from_str(&text).unwrap();
            assert_eq!(read.gl_name("com.example.game"), stored, "{text}");
            assert_eq!(read.gl_name("com.example.other"), None);
        }
    }

    #[test]
    fn desktop_entry_setting_is_global_and_per_app() {
        let mut s: Settings = toml::from_str("").unwrap();
        assert!(s.desktop_entry("com.example.game"));
        s.set_desktop_entry("com.example.game", false);
        assert!(!s.desktop_entry("com.example.game"));
        assert!(s.desktop_entry("com.example.other"));
        // the stored form is the documented one, and a default value is not stored
        let text = toml::to_string(&s).unwrap();
        assert!(text.contains("desktop_entry = false"), "{text}");
        s.set_desktop_entry("com.example.game", true);
        assert!(!toml::to_string(&s).unwrap().contains("desktop_entry"));
        let off: Settings = toml::from_str("[desktop]\nentries = false\n").unwrap();
        assert!(!off.desktop_entry("com.example.other"));
        assert!(
            toml::to_string(&Settings::default())
                .unwrap()
                .contains("entries = true")
        );
    }
}
