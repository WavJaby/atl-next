// SPDX-License-Identifier: AGPL-3.0-or-later
//! The per-user package state PMS keeps beside the install (AOSP PackageUserState): today the component enabled overrides of user 0, set by IPackageManager.setComponentEnabledSetting and read by
//! every resolution through [`is_enabled`] (Packages::enabled).
//! Persisted as one file the services own, `package-state.json` in the services' state dir (atld `--system-dir`), in [`state_file`]'s envelope (versioned, temp-then-rename, missing/unreadable =
//! default). Entries of packages no longer installed are dropped by [`PackageUserStates::prune`] (the package was removed: PMS forgets its settings). Per package too: the installed longVersionCode (install.rs) and the boot opt-in (D2).
//! The application's state (AOSP PackageUserState.enabledState) is stored beside the components': a whole-application entry of setComponentEnabledSettings sets it. DEFAULT, the usual, leaves the manifest's `<application android:enabled>` to decide.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::state_file;

/// PackageManager.COMPONENT_ENABLED_STATE_* (PackageManager.java).
pub const COMPONENT_ENABLED_STATE_DEFAULT: i32 = 0;
pub const COMPONENT_ENABLED_STATE_ENABLED: i32 = 1;
pub const COMPONENT_ENABLED_STATE_DISABLED: i32 = 2;
pub const COMPONENT_ENABLED_STATE_DISABLED_USER: i32 = 3;
pub const COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED: i32 = 4;
/// PackageManager.MATCH_DISABLED_COMPONENTS: isEnabled answers true whatever the state.
pub const MATCH_DISABLED_COMPONENTS: i64 = 0x200;
/// The file in the state dir, and the format version this build reads and writes.
const FILE: &str = "package-state.json";
const VERSION: u32 = 1;
/// The diag interface the store's counts go under.
const DIAG: &str = "package-state";

/// PackageManager.MATCH_DISABLED_UNTIL_USED_COMPONENTS (PackageManager.java:1186): DISABLED_UNTIL_USED applications match.
pub const MATCH_DISABLED_UNTIL_USED_COMPONENTS: i64 = 0x8000;

/// PackageUserStateUtils.isEnabled (pm/pkg/PackageUserStateUtils.java:146-185) with no quarantine: MATCH_DISABLED_COMPONENTS matches all. The application's state `app` first: DISABLED /
/// DISABLED_USER off; DISABLED_UNTIL_USED off unless MATCH_DISABLED_UNTIL_USED_COMPONENTS, then as DEFAULT; DEFAULT off when the manifest's `<application>` is disabled; ENABLED passes whatever the
/// manifest says. Then the component's override (`state`, ENABLED / DISABLED / DEFAULT), else its manifest `android:enabled`.
pub fn is_enabled(
    package_enabled: bool,
    component_enabled: bool,
    app: i32,
    state: i32,
    flags: i64,
) -> bool {
    if flags & MATCH_DISABLED_COMPONENTS != 0 {
        return true;
    }
    match app {
        COMPONENT_ENABLED_STATE_DISABLED | COMPONENT_ENABLED_STATE_DISABLED_USER => return false,
        COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED
            if flags & MATCH_DISABLED_UNTIL_USED_COMPONENTS == 0 =>
        {
            return false;
        }
        COMPONENT_ENABLED_STATE_DEFAULT | COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED
            if !package_enabled =>
        {
            return false;
        }
        _ => {}
    }
    match state {
        COMPONENT_ENABLED_STATE_ENABLED => true,
        COMPONENT_ENABLED_STATE_DISABLED => false,
        _ => component_enabled,
    }
}

/// One package's record: its overrides (PackageUserStateImpl mEnabledComponents / mDisabledComponents, a class in at most one set) and the boot opt-in. The installed version is packages.xml data (package_settings.rs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Overrides {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    enabled: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    disabled: BTreeSet<String>,
    /// D2: the boot broadcasts reach this package at start (per-app "start at login", default off).
    #[serde(default, skip_serializing_if = "is_off")]
    autostart: bool,
    /// PackageUserState.enabledState of the application (COMPONENT_ENABLED_STATE_*); DEFAULT = not stored.
    #[serde(default, skip_serializing_if = "is_default_state")]
    application: i32,
}

fn is_off(on: &bool) -> bool {
    !on
}

fn is_default_state(state: &i32) -> bool {
    *state == COMPONENT_ENABLED_STATE_DEFAULT
}

impl Overrides {
    fn is_empty(&self) -> bool {
        self.enabled.is_empty()
            && self.disabled.is_empty()
            && !self.autostart
            && is_default_state(&self.application)
    }
}

/// The file's shape inside [`state_file`]'s envelope.
#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    packages: BTreeMap<String, Overrides>,
}

/// User 0's package state, and where it is saved (None: kept in memory only, as for a services instance given no state dir).
#[derive(Debug, Default)]
pub struct PackageUserStates {
    file: Option<PathBuf>,
    packages: Mutex<BTreeMap<String, Overrides>>,
    /// `--in-app-purchases off`: billing services read as disabled ([`crate::packages::Packages::service_enabled`]). This run's setting, never saved.
    purchases_off: bool,
}

impl PackageUserStates {
    /// This state for a run with in-app purchases `on`, or off.
    pub fn with_in_app_purchases(mut self, on: bool) -> Self {
        self.purchases_off = !on;
        self
    }

    pub fn in_app_purchases(&self) -> bool {
        !self.purchases_off
    }

    /// The state saved in `dir` (entries are dropped by [`Self::prune`] after the install). A missing file is the empty state; an unreadable one (I/O, JSON, another version) is the empty state, counted and logged
    /// (the next save replaces it).
    pub fn load(dir: &Path) -> Self {
        let file = dir.join(FILE);
        let packages = state_file::load::<Stored>(&file, VERSION, DIAG)
            .map_or_else(BTreeMap::new, |s| s.packages);
        PackageUserStates {
            file: Some(file),
            packages: Mutex::new(packages),
            purchases_off: false,
        }
    }

    /// Drops the records of packages `installed` denies: PMS forgets a removed package's settings. Run once the install step has the package list.
    pub fn prune(&self, installed: impl Fn(&str) -> bool) {
        let mut packages = self.packages();
        let gone: Vec<String> = packages
            .keys()
            .filter(|p| !installed(p.as_str()))
            .cloned()
            .collect();
        for p in gone {
            packages.remove(&p);
            atl_diag::answered(DIAG, "load: entry of a package not installed dropped");
            log(&format!("{p} is not installed: its state dropped"));
        }
    }

    /// D2: whether the boot broadcasts reach `package` at start.
    pub fn autostart(&self, package: &str) -> bool {
        self.packages().get(package).is_some_and(|o| o.autostart)
    }

    /// Sets the boot opt-in to exactly `packages`: the atld `--autostart` setting is per run, so every other package is opted out.
    pub fn set_autostart(&self, packages: &[String]) {
        let mut map = self.packages();
        for o in map.values_mut() {
            o.autostart = false;
        }
        for p in packages {
            map.entry(p.clone()).or_default().autostart = true;
        }
        map.retain(|_, o| !o.is_empty());
    }

    fn packages(&self) -> MutexGuard<'_, BTreeMap<String, Overrides>> {
        self.packages.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The number of overrides held (the start log's count).
    pub fn len(&self) -> usize {
        self.packages()
            .values()
            .map(|o| {
                o.enabled.len() + o.disabled.len() + usize::from(!is_default_state(&o.application))
            })
            .sum()
    }

    /// PackageUserState.enabledState of `package`'s application: DEFAULT when none is stored.
    pub fn application(&self, package: &str) -> i32 {
        self.packages()
            .get(package)
            .map_or(COMPONENT_ENABLED_STATE_DEFAULT, |o| o.application)
    }

    /// PackageSetting.setEnabled (setEnabledSettingInternalLocked's package branch): stores `state` as the application's; answers whether it changed. Any state is stored, as AOSP does.
    pub fn set_application(&self, package: &str, state: i32) -> bool {
        let mut packages = self.packages();
        let o = packages.entry(package.to_owned()).or_default();
        let changed = o.application != state;
        o.application = state;
        if o.is_empty() {
            packages.remove(package);
        }
        changed
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// PackageSetting.getCurrentEnabledStateLPr: ENABLED or DISABLED when overridden, else DEFAULT.
    pub fn component(&self, package: &str, class: &str) -> i32 {
        match self.packages().get(package) {
            Some(o) if o.enabled.contains(class) => COMPONENT_ENABLED_STATE_ENABLED,
            Some(o) if o.disabled.contains(class) => COMPONENT_ENABLED_STATE_DISABLED,
            _ => COMPONENT_ENABLED_STATE_DEFAULT,
        }
    }

    /// setEnabledSettingInternalLocked for a component (PackageManagerService.java:4164-4180 -> PackageSetting enable/disable/restoreComponentLPw :1212-1244): ENABLED moves `class` to the enabled set,
    /// DISABLED to the disabled set, DEFAULT removes it from both. Answers whether anything changed; any other state changes nothing (AOSP logs it and answers false).
    pub fn set_component(&self, package: &str, class: &str, state: i32) -> bool {
        let mut packages = self.packages();
        let o = packages.entry(package.to_owned()).or_default();
        let changed = match state {
            COMPONENT_ENABLED_STATE_ENABLED => {
                o.disabled.remove(class) | o.enabled.insert(class.to_owned())
            }
            COMPONENT_ENABLED_STATE_DISABLED => {
                o.enabled.remove(class) | o.disabled.insert(class.to_owned())
            }
            COMPONENT_ENABLED_STATE_DEFAULT => o.enabled.remove(class) | o.disabled.remove(class),
            _ => false,
        };
        if o.is_empty() {
            packages.remove(package);
        }
        changed
    }

    /// PackageSetting.restoreComponentSettings (:1246, IPH :590-596): an override of a component `package` no longer has (`has` false) goes; the others keep theirs.
    pub fn retain_components(&self, package: &str, has: impl Fn(&str) -> bool) {
        let mut packages = self.packages();
        if let Some(o) = packages.get_mut(package) {
            o.enabled.retain(|c| has(c));
            o.disabled.retain(|c| has(c));
            if o.is_empty() {
                packages.remove(package);
            }
        }
    }

    /// Writes the state (Settings.writePackageRestrictionsLPr's role) through [`state_file::save`]. AOSP defers the write unless SYNCHRONOUS; here every change is written before the call returns (one
    /// small file), which keeps SYNCHRONOUS's guarantee for every caller. In memory only (no file): nothing to do.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        // Concurrent savers of this instance serialize on this guard through the rename: keep it bound across state_file::save (an innocent `let s = self.packages().clone();` refactor drops it silently).
        let packages = self.packages();
        state_file::save(
            file,
            VERSION,
            &Stored {
                packages: packages.clone(),
            },
        )
    }
}

fn log(msg: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "services: package state: {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("atl-package-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    /// PackageUserStateUtils.isEnabled's rows, each expected value worked from the AOSP order (not from the function): (app state, manifest <application> enabled, component state,
    /// manifest component enabled, flags, expected). The application's state comes first; ENABLED passes a disabled manifest `<application>`.
    #[test]
    fn is_enabled_table() {
        use COMPONENT_ENABLED_STATE_DEFAULT as DEF;
        use COMPONENT_ENABLED_STATE_DISABLED as DIS;
        use COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED as UNTIL;
        use COMPONENT_ENABLED_STATE_DISABLED_USER as USER;
        use COMPONENT_ENABLED_STATE_ENABLED as ON;
        let until = MATCH_DISABLED_UNTIL_USED_COMPONENTS;
        let rows: [(i32, bool, i32, bool, i64, bool); 14] = [
            (DIS, true, ON, true, 0, false),
            (USER, true, ON, true, 0, false),
            (UNTIL, true, DEF, true, 0, false),
            (UNTIL, true, DEF, true, until, true),
            (UNTIL, false, DEF, true, until, false),
            (DEF, false, ON, true, 0, false),
            (DEF, false, DEF, true, 0, false),
            (ON, false, DEF, true, 0, true),
            (ON, false, DIS, true, 0, false),
            (DEF, true, ON, false, 0, true),
            (DEF, true, DIS, true, 0, false),
            (DEF, true, DEF, false, 0, false),
            (DEF, true, DEF, true, 0, true),
            (DIS, true, ON, true, MATCH_DISABLED_COMPONENTS, true),
        ];
        for (app, pkg, comp, manifest, flags, want) in rows {
            assert_eq!(
                is_enabled(pkg, manifest, app, comp, flags),
                want,
                "app {app} pkg {pkg} comp {comp} manifest {manifest} flags {flags:#x}"
            );
        }
    }

    /// PackageSetting.setEnabled: a change answers true, a repeat false; DEFAULT clears the stored state (nothing is kept), and the other states are all stored.
    #[test]
    fn set_application_transitions() {
        let s = PackageUserStates::default();
        assert_eq!(s.application("p"), COMPONENT_ENABLED_STATE_DEFAULT);
        assert!(s.set_application("p", COMPONENT_ENABLED_STATE_DISABLED_USER));
        assert!(!s.set_application("p", COMPONENT_ENABLED_STATE_DISABLED_USER));
        assert_eq!(s.application("p"), COMPONENT_ENABLED_STATE_DISABLED_USER);
        assert_eq!(s.len(), 1);
        assert!(s.set_application("p", COMPONENT_ENABLED_STATE_DEFAULT));
        assert_eq!(s.application("p"), COMPONENT_ENABLED_STATE_DEFAULT);
        assert!(s.is_empty());
    }

    /// enable/disable/restoreComponentLPw: a change answers true, a repeat false; DEFAULT clears either override; DISABLED_USER on a component changes nothing (setEnabledSettingInternalLocked's default case).
    #[test]
    fn set_component_transitions() {
        let s = PackageUserStates::default();
        assert_eq!(s.component("p", "C"), COMPONENT_ENABLED_STATE_DEFAULT);
        assert!(s.set_component("p", "C", COMPONENT_ENABLED_STATE_DISABLED));
        assert!(!s.set_component("p", "C", COMPONENT_ENABLED_STATE_DISABLED));
        assert_eq!(s.component("p", "C"), COMPONENT_ENABLED_STATE_DISABLED);
        assert!(s.set_component("p", "C", COMPONENT_ENABLED_STATE_ENABLED));
        assert_eq!(s.component("p", "C"), COMPONENT_ENABLED_STATE_ENABLED);
        assert!(s.set_component("p", "C", COMPONENT_ENABLED_STATE_DEFAULT));
        assert!(!s.set_component("p", "C", COMPONENT_ENABLED_STATE_DEFAULT));
        assert_eq!(s.component("p", "C"), COMPONENT_ENABLED_STATE_DEFAULT);
        assert!(!s.set_component("p", "C", COMPONENT_ENABLED_STATE_DISABLED_USER));
        assert!(s.is_empty());
    }

    /// save -> load reads back each override; a package `installed` denies is dropped; the old file is replaced whole (no temp file left).
    #[test]
    fn save_load_round_trip() {
        let dir = scratch("round-trip");
        let s = PackageUserStates::load(&dir);
        assert!(s.is_empty());
        s.set_component("a", "A1", COMPONENT_ENABLED_STATE_DISABLED);
        s.set_component("a", "A2", COMPONENT_ENABLED_STATE_ENABLED);
        s.set_component("gone", "G", COMPONENT_ENABLED_STATE_DISABLED);
        s.save().expect("save");
        assert!(!dir.join("package-state.json.tmp").exists());
        let back = PackageUserStates::load(&dir);
        back.prune(|p| p != "gone");
        assert_eq!(back.component("a", "A1"), COMPONENT_ENABLED_STATE_DISABLED);
        assert_eq!(back.component("a", "A2"), COMPONENT_ENABLED_STATE_ENABLED);
        assert_eq!(back.component("gone", "G"), COMPONENT_ENABLED_STATE_DEFAULT);
        assert_eq!(back.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The boot opt-in survives a save; `set_autostart` opts out every other package; a record holding only it is kept by a component reset.
    #[test]
    fn autostart_round_trip_and_prune() {
        let dir = scratch("autostart");
        let s = PackageUserStates::load(&dir);
        s.set_autostart(&["a".to_owned()]);
        assert!(s.set_component("a", "A", COMPONENT_ENABLED_STATE_DISABLED));
        assert!(s.set_component("a", "A", COMPONENT_ENABLED_STATE_DEFAULT));
        s.save().expect("save");
        let back = PackageUserStates::load(&dir);
        assert!(back.autostart("a"));
        assert!(!back.autostart("b"));
        back.set_autostart(&["b".to_owned()]);
        assert!(!back.autostart("a"));
        assert!(back.autostart("b"));
        back.prune(|p| p == "b");
        assert!(back.autostart("b"));
        assert!(!back.autostart("a"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt file and a file of another version both load as the default state (counted), and the next save replaces them with a readable one.
    #[test]
    fn unreadable_file_is_default_state() {
        let dir = scratch("unreadable");
        std::fs::write(dir.join(FILE), b"{ not json").expect("plant");
        let refusals = || {
            atl_diag::counts()
                .into_iter()
                .find(|(_, api, _)| api == "package-state.load: unreadable file, default state")
                .map_or(0, |(_, _, n)| n)
        };
        let before = refusals();
        let s = PackageUserStates::load(&dir);
        assert!(s.is_empty());
        assert_eq!(refusals(), before + 1);
        std::fs::write(
            dir.join(FILE),
            br#"{"version":99,"packages":{"a":{"disabled":["A"]}}}"#,
        )
        .expect("plant");
        let s = PackageUserStates::load(&dir);
        assert_eq!(s.component("a", "A"), COMPONENT_ENABLED_STATE_DEFAULT);
        assert_eq!(refusals(), before + 2);
        s.set_component("a", "A", COMPONENT_ENABLED_STATE_DISABLED);
        s.save().expect("save");
        assert_eq!(
            PackageUserStates::load(&dir).component("a", "A"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
