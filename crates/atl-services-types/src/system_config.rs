// SPDX-License-Identifier: AGPL-3.0-or-later
//! The system features and shared libraries SystemConfig reads (frameworks/base/services/core/java/com/android/server/SystemConfig.java): PackageManagerService answers `hasSystemFeature` / `getSystemAvailableFeatures` from the features, and resolves each `<uses-library>` against the libraries; and the implicit-broadcast allow list (`allow-implicit-broadcast`), which BroadcastController reads to add INCLUDE_BACKGROUND.
//! Source: every `*.xml` in `<partition>/etc/{sysconfig,permissions}/` of [`PARTITIONS`] (readAllPermissionsFromXml :684-777); each partition's flags allow features, so all count alike. The masked table is allow-implicit-broadcast: only [`IMPLICIT_BROADCAST_PARTITIONS`] keep its rows.
//! Per file (readPermissionsFromXml): the root is `<permissions>` or `<config>` (else the file is refused); `<feature name version>` adds the feature, a repeat keeps the higher version (addFeature :1850);
//! `<library name file dependency>` registers the library, a repeat replaces it (mSharedLibraries.put); `<unavailable-feature name>` removes the feature after every file is read (readAllPermissions :679). Union, max and the final removal commute, so file and directory order (platform.xml last) do not change the set.
//! `<allow-implicit-broadcast action>` adds the action in a masked partition's file, else the row is ignored (readPermissionsFromXml :1195-1208).
//! `<privapp-permissions package>` with `<permission name>` (allow) / `<deny-permission name>` (deny) rows fills the file's partition's privileged-app allowlist ([`PrivappAllowlist`], :1356-1385,
//! readPermissionAllowlist :1980-2015): vendor and odm share one list; oem may not declare one (its rows are ignored, :737-739); a repeat of a permission keeps the last row read.
//! `<allow-in-power-save package>` / `<allow-in-power-save-except-idle package>` (:1069-1095) fill the device-idle system allowlists, only from [`OVERRIDE_APP_RESTRICTIONS_PARTITIONS`].
//! Not modelled: `notLowRam` (only filters when `ro.config.low_ram` is true, which ATL never sets), SKU subdirectories (`ro.boot.product.*.sku` unset), apex dirs (ATL ships no apex permission files), `<apex-library>`.
//! A file AOSP would log and skip (bad root, unparsable XML, a library or allow-list row without name or action) is an error here: every file under these dirs is ATL's own placement, so a bad one is a build bug, not a device quirk.
//! [`permissions_xml`] writes the same format, for the features atld derives from the host at start (vendor partition, as a device's hardware features come from its vendor build).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::packages::Library;

/// The partitions SystemConfig reads, under the runtime root (Environment.getRootDirectory, getVendorDirectory, getOdmDirectory, getOemDirectory, getProductDirectory, getSystemExtDirectory).
pub const PARTITIONS: [&str; 6] = ["system", "vendor", "odm", "oem", "product", "system_ext"];
/// The directories of each partition that hold permission files.
pub const DIRS: [&str; 2] = ["etc/sysconfig", "etc/permissions"];
/// The public native list of the vendor partition (readPublicNativeLibrariesList, SystemConfig.java:2114).
pub const PUBLIC_NATIVE_VENDOR: &str = "vendor/etc/public.libraries.txt";
/// The directories whose `public.libraries-*.txt` files register native libraries (SystemConfig.java:2115-2116); the platform's `public.libraries.txt` is not among them.
pub const PUBLIC_NATIVE_DIRS: [&str; 3] = ["system/etc", "system_ext/etc", "product/etc"];
/// The partitions whose permission files may declare allow-implicit-broadcast (ALLOW_IMPLICIT_BROADCASTS, SystemConfig.java:100): system and system_ext are ALLOW_ALL (:688, :774), product's mask has the bit (:751).
/// Not vendor (:696), odm (:720) or oem (:738): their rows are ignored.
pub const IMPLICIT_BROADCAST_PARTITIONS: [&str; 3] = ["system", "product", "system_ext"];
/// The partitions whose files may declare allow-in-power-save(-except-idle) (ALLOW_OVERRIDE_APP_RESTRICTIONS, :99, read at :890): system and system_ext ALLOW_ALL, product's mask has the bit (:751);
/// vendor (:695-696, DEVICE_INITIAL_SDK_INT above O_MR1), odm and oem lack it, their rows are ignored. Same set as [`IMPLICIT_BROADCAST_PARTITIONS`] by AOSP's masks, kept as its own name: two flags.
pub const OVERRIDE_APP_RESTRICTIONS_PARTITIONS: [&str; 3] = ["system", "product", "system_ext"];

/// What SystemConfig reads from the permission files: the features, the shared libraries and the implicit-broadcast allow list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemConfig {
    pub features: Features,
    /// name -> the library's jar and dependencies (SystemConfig's SharedLibraryEntry).
    pub libraries: BTreeMap<String, Library>,
    /// SystemConfig.getAllowImplicitBroadcasts: an implicit broadcast of one of these actions gets INCLUDE_BACKGROUND when sent (BroadcastController.java:1101-1107).
    pub implicit_broadcasts: BTreeSet<String>,
    /// SystemConfig.getPermissionAllowlist's privileged-app lists.
    pub privapp: PrivappAllowlist,
    /// SystemConfig.getAllowInPowerSave (`<allow-in-power-save package>`): DeviceIdleController's system allowlist (:2656-2675), which AMS reads as mDeviceIdleAllowlist.
    pub power_save: BTreeSet<String>,
    /// SystemConfig.getAllowInPowerSaveExceptIdle (`<allow-in-power-save-except-idle package>`, :2639-2655).
    pub power_save_except_idle: BTreeSet<String>,
}

/// The privileged-app allowlists (PermissionAllowlist's system / vendor / product / system_ext privileged-app maps): (list, package) -> permission -> allowed (true) or denied (false).
/// List names: [`ALLOWLIST_PARTITIONS`]; a package's list is its own partition's ([`allowlist_of`]), so a file of one partition cannot grant to another's apps (:1358-1361).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivappAllowlist(BTreeMap<(String, String), BTreeMap<String, bool>>);

/// The lists a privapp-permissions row may land in: system, vendor (also odm's files), product, system_ext. Oem's flag lacks ALLOW_PRIVAPP_PERMISSIONS (:737-739).
pub const ALLOWLIST_PARTITIONS: [&str; 4] = ["system", "vendor", "product", "system_ext"];

/// The list a permission file of `partition` fills; None: the partition may not declare one (oem).
fn allowlist_partition(partition: &str) -> Option<&'static str> {
    match partition {
        "vendor" | "odm" => Some("vendor"),
        "oem" => None,
        p => ALLOWLIST_PARTITIONS.iter().copied().find(|a| *a == p),
    }
}

/// getPrivilegedPermissionAllowlistState (PermissionManagerServiceImpl :3321-3355): the list of a package with ApplicationInfo `private_flags`: product, system_ext, else system.
/// Vendor and odm packages are not scanned here (system_packages::PARTITIONS), so their branch never applies.
pub fn allowlist_of(private_flags: i32) -> &'static str {
    use crate::system_packages::{PRIVATE_FLAG_PRODUCT, PRIVATE_FLAG_SYSTEM_EXT};
    if private_flags & PRIVATE_FLAG_PRODUCT != 0 {
        "product"
    } else if private_flags & PRIVATE_FLAG_SYSTEM_EXT != 0 {
        "system_ext"
    } else {
        "system"
    }
}

impl PrivappAllowlist {
    /// The allowlist state of `permission` for `package` in `list`: Some(true) allowed, Some(false) denied, None absent.
    pub fn state(&self, list: &str, package: &str, permission: &str) -> Option<bool> {
        self.0
            .get(&(list.to_owned(), package.to_owned()))
            .and_then(|m| m.get(permission).copied())
    }

    fn insert(&mut self, list: &str, package: &str, permission: &str, allowed: bool) {
        self.0
            .entry((list.to_owned(), package.to_owned()))
            .or_default()
            .insert(permission.to_owned(), allowed);
    }
}

impl SystemConfig {
    /// Every permission file under `root`'s partitions; a missing partition or directory adds nothing (SystemConfig.readPermissions skips it).
    pub fn read(root: &Path) -> Result<SystemConfig> {
        let mut acc = Accumulator {
            root: Some(root.to_owned()),
            ..Accumulator::default()
        };
        for part in PARTITIONS {
            for dir in DIRS {
                let d = root.join(part).join(dir);
                let Ok(entries) = std::fs::read_dir(&d) else {
                    continue;
                };
                let mut files = Vec::new();
                for e in entries {
                    let path = e?.path();
                    // readPermissions: only regular `.xml` files (metadata follows the symlinks atld places)
                    if path.extension().is_none_or(|x| x != "xml") || !path.is_file() {
                        continue;
                    }
                    files.push(path);
                }
                // readPermissions reads etc/permissions/platform.xml after the directory's other files, so its rows win (SystemConfig.java:817-830)
                files.sort_by_key(|p| p.ends_with("etc/permissions/platform.xml"));
                for path in files {
                    let text = read_text(&path)?;
                    acc.file(&text, part)
                        .with_context(|| format!("permission file {}", path.display()))?;
                }
            }
        }
        // readPublicNativeLibrariesList runs after every XML file (SystemConfig.java:667): its entries replace a same-named library
        let vendor = root.join(PUBLIC_NATIVE_VENDOR);
        if vendor.is_file() {
            acc.public_native(&read_text(&vendor)?);
        }
        for dir in PUBLIC_NATIVE_DIRS {
            // a missing folder adds nothing (SystemConfig.java:2117-2120 logs it and goes on)
            let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
                continue;
            };
            for e in entries {
                let path = e?.path();
                let public = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("public.libraries-") && n.ends_with(".txt"));
                if public && path.is_file() {
                    acc.public_native(&read_text(&path)?);
                }
            }
        }
        Ok(acc.finish())
    }

    /// The set from file texts, each a system-partition file (ALLOW_ALL), as [`SystemConfig::read`] combines them.
    pub fn from_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> Result<SystemConfig> {
        let mut acc = Accumulator::default();
        for t in texts {
            acc.file(t, "system")?;
        }
        Ok(acc.finish())
    }
}

/// A permission or public list file's text. An unreadable one is an error: every file under these dirs is ATL's own placement.
fn read_text(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

/// The available features: name -> version (FeatureInfo.version; 0 when the file gives none).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Features(BTreeMap<String, i32>);

impl Features {
    /// Every permission file under `root`'s partitions (see [`SystemConfig::read`]).
    pub fn read(root: &Path) -> Result<Features> {
        Ok(SystemConfig::read(root)?.features)
    }

    /// The set from file texts, as [`Features::read`] combines them.
    pub fn from_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> Result<Features> {
        Ok(SystemConfig::from_texts(texts)?.features)
    }

    /// PackageManagerService.hasSystemFeature:2954: present at `version` or higher.
    pub fn has(&self, name: &str, version: i32) -> bool {
        self.0.get(name).is_some_and(|v| *v >= version)
    }

    /// (name, version) in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, i32)> {
        self.0.iter().map(|(n, v)| (n.as_str(), *v))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Default)]
struct Accumulator {
    /// the partitions' root, under which a `<library file>` must exist; None for [`SystemConfig::from_texts`], which has no files
    root: Option<PathBuf>,
    available: BTreeMap<String, i32>,
    unavailable: BTreeSet<String>,
    libraries: BTreeMap<String, Library>,
    implicit_broadcasts: BTreeSet<String>,
    privapp: PrivappAllowlist,
    power_save: BTreeSet<String>,
    power_save_except_idle: BTreeSet<String>,
}

impl Accumulator {
    /// One file of `partition` (a [`PARTITIONS`] name): its flags decide the allow-implicit-broadcast ([`IMPLICIT_BROADCAST_PARTITIONS`]) and privapp-permissions rows.
    fn file(&mut self, text: &str, partition: &str) -> Result<()> {
        let implicit_allowed = IMPLICIT_BROADCAST_PARTITIONS.contains(&partition);
        let privapp_list = allowlist_partition(partition);
        let override_allowed = OVERRIDE_APP_RESTRICTIONS_PARTITIONS.contains(&partition);
        let doc = roxmltree::Document::parse(text)?;
        let root = doc.root_element();
        let tag = root.tag_name().name();
        if tag != "permissions" && tag != "config" {
            bail!("root <{tag}>, expected <permissions> or <config>");
        }
        for e in root.children().filter(roxmltree::Node::is_element) {
            match e.tag_name().name() {
                "feature" => {
                    let name = e.attribute("name").context("<feature> without name")?;
                    // XmlUtils.readIntAttribute: absent or not an int -> the default 0
                    let version = e
                        .attribute("version")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let v = self.available.entry(name.to_owned()).or_insert(version);
                    *v = (*v).max(version);
                }
                "unavailable-feature" => {
                    let name = e
                        .attribute("name")
                        .context("<unavailable-feature> without name")?;
                    self.unavailable.insert(name.to_owned());
                }
                "library" => {
                    let name = e.attribute("name").context("<library> without name")?;
                    let file = e
                        .attribute("file")
                        .with_context(|| format!("<library {name}> without file"))?;
                    // readPermissionsFromXml :1002-1010: a library whose file does not exist is ignored (platform.xml names jars a product may not install)
                    if let Some(root) = &self.root
                        && !root.join(file.trim_start_matches('/')).exists()
                    {
                        continue;
                    }
                    // readPermissionsFromXml: `dependency` is colon-separated library names
                    let dependencies = e
                        .attribute("dependency")
                        .unwrap_or_default()
                        .split(':')
                        .filter(|d| !d.is_empty())
                        .map(str::to_owned)
                        .collect();
                    self.libraries.insert(
                        name.to_owned(),
                        Library {
                            file: file.to_owned(),
                            dependencies,
                            native: false,
                        },
                    );
                }
                // readPermissionsFromXml :1195-1208: without the flag the row falls to `_`, which skips it (AOSP logs and skips)
                "allow-implicit-broadcast" if implicit_allowed => {
                    let action = e
                        .attribute("action")
                        .context("<allow-implicit-broadcast> without action")?;
                    self.implicit_broadcasts.insert(action.to_owned());
                }
                // readPermissionsFromXml :1069-1095: a row of a partition without the flag is logged and skipped (`_`)
                tag @ ("allow-in-power-save" | "allow-in-power-save-except-idle")
                    if override_allowed =>
                {
                    let package = e
                        .attribute("package")
                        .with_context(|| format!("<{tag}> without package"))?;
                    let set = if tag == "allow-in-power-save" {
                        &mut self.power_save
                    } else {
                        &mut self.power_save_except_idle
                    };
                    set.insert(package.to_owned());
                }
                "privapp-permissions" => {
                    let Some(list) = privapp_list else {
                        continue;
                    };
                    let package = e
                        .attribute("package")
                        .filter(|p| !p.is_empty())
                        .context("<privapp-permissions> without package")?;
                    for row in e.children().filter(roxmltree::Node::is_element) {
                        let allowed = match row.tag_name().name() {
                            "permission" => true,
                            "deny-permission" => false,
                            // readPermissionAllowlist skips other tags
                            _ => continue,
                        };
                        let name = row
                            .attribute("name")
                            .filter(|n| !n.is_empty())
                            .with_context(|| {
                                format!("<privapp-permissions {package}>: a row without name")
                            })?;
                        self.privapp.insert(list, package, name, allowed);
                    }
                }
                // permissions, ...: other SystemConfig tables; allow-implicit-broadcast rows of a partition without the flag
                _ => {}
            }
        }
        Ok(())
    }

    /// SystemConfig.readPublicLibrariesListFile (:2131-2150): one `<soname> [abi]` per line, `#` comments and empty lines skipped; the soname is the first token.
    /// Its entry is native with no dependencies, and its filename is the soname (SharedLibraryEntry(soname, soname, [], true)).
    fn public_native(&mut self, text: &str) {
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let soname = line.trim().split(' ').next().unwrap_or_default();
            self.libraries.insert(
                soname.to_owned(),
                Library {
                    file: soname.to_owned(),
                    dependencies: Vec::new(),
                    native: true,
                },
            );
        }
    }

    fn finish(mut self) -> SystemConfig {
        for name in &self.unavailable {
            self.available.remove(name);
        }
        SystemConfig {
            features: Features(self.available),
            libraries: self.libraries,
            implicit_broadcasts: self.implicit_broadcasts,
            privapp: self.privapp,
            power_save: self.power_save,
            power_save_except_idle: self.power_save_except_idle,
        }
    }
}

/// A permission file declaring `features` ((name, version); version 0 is written as no attribute, as AOSP's own files do). Names are Java identifiers and dots: nothing to escape, checked.
pub fn permissions_xml(features: &[(&str, i32)]) -> Result<String> {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<permissions>\n");
    for (name, version) in features {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        {
            bail!("feature name {name:?}: not a feature name");
        }
        if *version == 0 {
            s.push_str(&format!("    <feature name=\"{name}\" />\n"));
        } else {
            s.push_str(&format!(
                "    <feature name=\"{name}\" version=\"{version}\" />\n"
            ));
        }
    }
    s.push_str("</permissions>\n");
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AOSP's android.hardware.touchscreen.xml body (frameworks/native/data/etc), license header dropped.
    const TOUCHSCREEN: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!-- comment -->
<permissions>
    <feature name="android.hardware.touchscreen" />
    <feature name="android.hardware.faketouch" />
</permissions>"#;

    /// org.apache.http.legacy's permission file as Soong's sdkLibraryXml writes it (build/soong/java/sdk_library_internal.go:875-922, from external/apache-http's java_sdk_library).
    const APACHE_HTTP_LEGACY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!-- Copyright (C) 2018 The Android Open Source Project

    Licensed under the Apache License, Version 2.0 (the "License");
    you may not use this file except in compliance with the License.
    You may obtain a copy of the License at

        http://www.apache.org/licenses/LICENSE-2.0

    Unless required by applicable law or agreed to in writing, software
    distributed under the License is distributed on an "AS IS" BASIS,
    WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
    See the License for the specific language governing permissions and
    limitations under the License.
-->
<permissions>
    <library
        name="org.apache.http.legacy"
        file="/system/framework/org.apache.http.legacy.jar"
    />
</permissions>
"#;

    #[test]
    fn aosp_file_reads_its_features() {
        let f = Features::from_texts([TOUCHSCREEN]).unwrap();
        assert_eq!(
            f.iter().collect::<Vec<_>>(),
            [
                ("android.hardware.faketouch", 0),
                ("android.hardware.touchscreen", 0)
            ]
        );
        assert!(f.has("android.hardware.touchscreen", 0));
        // hasSystemFeature(name, 1) on a version-0 feature: false (0 >= 1 fails)
        assert!(!f.has("android.hardware.touchscreen", 1));
        assert!(!f.has("android.hardware.touchscreen.multitouch", 0));
    }

    /// Vulkan level files as a device ships two (level-0 and level-1): the higher version stays, whichever file comes first.
    #[test]
    fn repeat_keeps_the_higher_version_in_any_order() {
        let l0 = r#"<permissions><feature name="android.hardware.vulkan.level" version="0" /></permissions>"#;
        let l1 = r#"<permissions><feature name="android.hardware.vulkan.level" version="1" /></permissions>"#;
        for texts in [[l0, l1], [l1, l0]] {
            let f = Features::from_texts(texts).unwrap();
            assert!(f.has("android.hardware.vulkan.level", 1));
            assert!(!f.has("android.hardware.vulkan.level", 2));
        }
    }

    #[test]
    fn unavailable_removes_after_all_files_and_bad_version_is_zero() {
        let drop = r#"<config><unavailable-feature name="android.hardware.faketouch" /></config>"#;
        let bad = r#"<permissions><feature name="x.y" version="one" /></permissions>"#;
        // the removal comes first in file order and still wins
        let f = Features::from_texts([drop, TOUCHSCREEN, bad]).unwrap();
        assert!(!f.has("android.hardware.faketouch", 0));
        assert!(f.has("android.hardware.touchscreen", 0));
        assert!(f.has("x.y", 0) && !f.has("x.y", 1));
    }

    #[test]
    fn foreign_root_and_nameless_feature_are_refused() {
        assert!(Features::from_texts(["<manifest><feature name=\"a\"/></manifest>"]).is_err());
        assert!(Features::from_texts(["<permissions><feature /></permissions>"]).is_err());
        assert!(Features::from_texts(["<permissions>"]).is_err());
    }

    #[test]
    fn written_file_reads_back() {
        let text =
            permissions_xml(&[("android.hardware.opengles.aep", 0), ("a.level", 2)]).unwrap();
        let f = Features::from_texts([text.as_str()]).unwrap();
        assert_eq!(
            f.iter().collect::<Vec<_>>(),
            [("a.level", 2), ("android.hardware.opengles.aep", 0)]
        );
        assert!(permissions_xml(&[("a\" />", 0)]).is_err());
    }

    /// The <library> row Soong's permission file declares registers the library under its name, at its file, with no dependency.
    #[test]
    fn library_row_registers_the_library() {
        let c = SystemConfig::from_texts([APACHE_HTTP_LEGACY]).unwrap();
        assert_eq!(
            c.libraries.get("org.apache.http.legacy"),
            Some(&Library {
                file: "/system/framework/org.apache.http.legacy.jar".into(),
                dependencies: Vec::new(),
                native: false,
            })
        );
        assert!(c.features.is_empty());
    }

    /// platform.xml's android.test.runner row (frameworks/base/data/etc/platform.xml:334-336): `dependency` is colon-separated, in order.
    #[test]
    fn dependency_attribute_lists_the_dependencies_in_order() {
        let text = r#"<permissions>
    <library name="android.test.runner"
            file="/system/framework/android.test.runner.jar"
            dependency="android.test.base:android.test.mock" />
</permissions>"#;
        let c = SystemConfig::from_texts([text]).unwrap();
        assert_eq!(
            c.libraries["android.test.runner"].dependencies,
            ["android.test.base", "android.test.mock"]
        );
    }

    /// A library row without its name or its file is refused: SystemConfig would log and skip it, and ATL's own files make that a build bug.
    #[test]
    fn library_without_name_or_file_is_refused() {
        assert!(
            SystemConfig::from_texts([r#"<permissions><library file="/f.jar" /></permissions>"#])
                .is_err()
        );
        assert!(
            SystemConfig::from_texts([r#"<permissions><library name="a" /></permissions>"#])
                .is_err()
        );
    }

    /// An allow-list row names its action (AOSP's `<allow-implicit-broadcast action=...>`, framework-sysconfig.xml:22); one without it is refused, a build bug here.
    #[test]
    fn implicit_broadcast_row_names_its_action() {
        let c = SystemConfig::from_texts([
            r#"<config><allow-implicit-broadcast action="a.b" /></config>"#,
        ])
        .unwrap();
        assert_eq!(
            c.implicit_broadcasts
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a.b"]
        );
        assert!(
            SystemConfig::from_texts([r#"<config><allow-implicit-broadcast /></config>"#]).is_err()
        );
    }

    /// The allow list follows each partition's mask (SystemConfig.java:100, :688-777): system, product and system_ext keep their rows; vendor, odm and oem drop theirs.
    #[test]
    fn implicit_broadcast_rows_count_in_the_masked_partitions_only() {
        let root =
            std::env::temp_dir().join(format!("atl-system-config-implicit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (part, action) in [
            ("system", "x.system"),
            ("system_ext", "x.system_ext"),
            ("product", "x.product"),
            ("vendor", "x.vendor"),
            ("odm", "x.odm"),
            ("oem", "x.oem"),
        ] {
            let dir = root.join(part).join("etc/sysconfig");
            std::fs::create_dir_all(&dir).unwrap();
            let row = format!(r#"<config><allow-implicit-broadcast action="{action}" /></config>"#);
            std::fs::write(dir.join("allow.xml"), row).unwrap();
        }
        let c = SystemConfig::read(&root).unwrap();
        assert_eq!(
            c.implicit_broadcasts
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["x.product", "x.system", "x.system_ext"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// privapp-permissions rows (SystemConfig :1356-1385, readPermissionAllowlist): allow and deny per (list, package); each partition its own list, odm into vendor's, oem's ignored;
    /// a row without package or name is refused (a build bug here).
    #[test]
    fn privapp_rows_fill_their_partitions_list() {
        let root =
            std::env::temp_dir().join(format!("atl-system-config-privapp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for part in ["system", "product", "system_ext", "odm", "oem"] {
            let dir = root.join(part).join("etc/permissions");
            std::fs::create_dir_all(&dir).unwrap();
            let row = format!(
                r#"<permissions><privapp-permissions package="org.p"><permission name="a.{part}"/><deny-permission name="d.{part}"/><other/></privapp-permissions></permissions>"#
            );
            std::fs::write(dir.join("privapp.xml"), row).unwrap();
        }
        let c = SystemConfig::read(&root).unwrap();
        let s = |list, perm| c.privapp.state(list, "org.p", perm);
        assert_eq!(s("system", "a.system"), Some(true));
        assert_eq!(s("system", "d.system"), Some(false));
        assert_eq!(s("product", "a.product"), Some(true));
        assert_eq!(s("system_ext", "d.system_ext"), Some(false));
        assert_eq!(s("vendor", "a.odm"), Some(true));
        // a product file grants nothing in the system list; oem rows are not read
        assert_eq!(s("system", "a.product"), None);
        assert!(ALLOWLIST_PARTITIONS.iter().all(|l| s(l, "a.oem").is_none()));
        assert_eq!(c.privapp.state("system", "org.q", "a.system"), None);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(SystemConfig::from_texts([
            r#"<permissions><privapp-permissions><permission name="a"/></privapp-permissions></permissions>"#
        ])
        .is_err());
        assert!(SystemConfig::from_texts([
            r#"<permissions><privapp-permissions package="p"><deny-permission/></privapp-permissions></permissions>"#
        ])
        .is_err());
    }

    /// allow-in-power-save(-except-idle) rows (SystemConfig :1069-1095): read only from partitions with ALLOW_OVERRIDE_APP_RESTRICTIONS (system, product, system_ext; :695-696, :749-751);
    /// vendor, odm and oem rows are skipped; a row without package is refused (a build bug here).
    #[test]
    fn power_save_rows_only_from_override_partitions() {
        let root =
            std::env::temp_dir().join(format!("atl-system-config-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for part in PARTITIONS {
            let dir = root.join(part).join("etc/sysconfig");
            std::fs::create_dir_all(&dir).unwrap();
            let row = format!(
                r#"<config><allow-in-power-save package="p.{part}"/><allow-in-power-save-except-idle package="e.{part}"/></config>"#
            );
            std::fs::write(dir.join("power.xml"), row).unwrap();
        }
        let c = SystemConfig::read(&root).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let names = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            names(&c.power_save),
            ["p.product", "p.system", "p.system_ext"]
        );
        assert_eq!(
            names(&c.power_save_except_idle),
            ["e.product", "e.system", "e.system_ext"]
        );
        assert!(SystemConfig::from_texts([r#"<config><allow-in-power-save/></config>"#]).is_err());
    }

    /// getPrivilegedPermissionAllowlistState's list by partition flag (ApplicationInfo PRIVATE_FLAG_PRODUCT 1<<19, PRIVATE_FLAG_SYSTEM_EXT 1<<21).
    #[test]
    fn package_list_follows_its_partition_flag() {
        assert_eq!(allowlist_of(0), "system");
        assert_eq!(allowlist_of(1 << 3), "system");
        assert_eq!(allowlist_of(1 << 19 | 1 << 3), "product");
        assert_eq!(allowlist_of(1 << 21), "system_ext");
    }

    /// The directory walk: partitions and both dirs, non-xml files and missing partitions skipped.
    #[test]
    fn read_walks_the_partitions() {
        let root = std::env::temp_dir().join(format!("atl-system-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sys = root.join("system/etc/permissions");
        let ven = root.join("vendor/etc/sysconfig");
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::create_dir_all(&ven).unwrap();
        std::fs::write(sys.join("android.hardware.touchscreen.xml"), TOUCHSCREEN).unwrap();
        std::fs::write(sys.join("org.apache.http.legacy.xml"), APACHE_HTTP_LEGACY).unwrap();
        let framework = root.join("system/framework");
        std::fs::create_dir_all(&framework).unwrap();
        for jar in ["org.apache.http.legacy.jar", "a.jar", "b.jar"] {
            std::fs::write(framework.join(jar), "").unwrap();
        }
        // a row whose jar is not there is ignored; platform.xml is read last, whatever the directory order, so its dependency wins
        std::fs::write(
            sys.join("platform.xml"),
            r#"<permissions><library name="a" file="/system/framework/a.jar" dependency="b"/><library name="b" file="/system/framework/b.jar"/><library name="gone" file="/system/framework/gone.jar"/></permissions>"#,
        )
        .unwrap();
        for name in ["a", "zz"] {
            std::fs::write(
                sys.join(format!("{name}.xml")),
                r#"<permissions><library name="a" file="/system/framework/a.jar"/></permissions>"#,
            )
            .unwrap();
        }
        std::fs::write(sys.join("notes.txt"), "<not xml").unwrap();
        std::fs::write(
            ven.join("atl.xml"),
            permissions_xml(&[("android.hardware.opengles.aep", 0)]).unwrap(),
        )
        .unwrap();
        let c = SystemConfig::read(&root).unwrap();
        assert_eq!(c.features.len(), 3);
        assert!(c.features.has("android.hardware.opengles.aep", 0));
        assert_eq!(
            c.libraries.keys().collect::<Vec<_>>(),
            ["a", "b", "org.apache.http.legacy"]
        );
        assert_eq!(c.libraries["a"].dependencies, ["b"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// SystemConfig.readPublicNativeLibrariesList (SystemConfig.java:2113-2150): `/vendor/etc/public.libraries.txt` and `public.libraries-*.txt` in system, system_ext and product register
    /// native libraries by the first token of each line (comments and blank lines skipped); the platform's `public.libraries.txt` and other `*.txt` names do not.
    #[test]
    fn public_native_lists_register_native_libraries() {
        let root =
            std::env::temp_dir().join(format!("atl-system-config-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["vendor/etc", "system/etc", "system_ext/etc", "product/etc"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("vendor/etc/public.libraries.txt"),
            "libvendor.so\n# a comment\n\nlibvendor2.so arm64\n",
        )
        .unwrap();
        std::fs::write(
            root.join("system/etc/public.libraries-acme.txt"),
            "libacme.so\n",
        )
        .unwrap();
        std::fs::write(
            root.join("system_ext/etc/public.libraries-ext.txt"),
            "libext.so\n",
        )
        .unwrap();
        std::fs::write(
            root.join("product/etc/public.libraries-prod.txt"),
            "libprod.so\n",
        )
        .unwrap();
        std::fs::write(
            root.join("system/etc/public.libraries.txt"),
            "libplatform.so\n",
        )
        .unwrap();
        std::fs::write(root.join("system/etc/foo-acme.txt"), "libfoo.so\n").unwrap();
        // a permission file's row of the same name: the public list is read after it and replaces it (SystemConfig.java:667)
        std::fs::create_dir_all(root.join("system/etc/permissions")).unwrap();
        std::fs::write(
            root.join("system/etc/permissions/dual.xml"),
            r#"<permissions><library name="libacme.so" file="/system/framework/acme.jar"/></permissions>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("system/framework")).unwrap();
        std::fs::write(root.join("system/framework/acme.jar"), "").unwrap();
        let c = SystemConfig::read(&root).unwrap();
        assert_eq!(
            c.libraries.keys().collect::<Vec<_>>(),
            [
                "libacme.so",
                "libext.so",
                "libprod.so",
                "libvendor.so",
                "libvendor2.so"
            ]
        );
        // a native entry: its filename is the soname, no dependencies (SystemConfig.java:2140-2141)
        assert_eq!(
            c.libraries["libvendor2.so"],
            Library {
                file: "libvendor2.so".into(),
                dependencies: Vec::new(),
                native: true,
            }
        );
        assert_eq!(
            c.libraries["libacme.so"],
            Library {
                file: "libacme.so".into(),
                dependencies: Vec::new(),
                native: true,
            }
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
