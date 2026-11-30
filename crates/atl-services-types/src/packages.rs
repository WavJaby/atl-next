// SPDX-License-Identifier: MIT
//! Package-side plain types shared by atld, the services and xtask: the platform manifest (framework-res's permission definitions and protected broadcasts, a JSON file the host forwards), SystemConfig's shared libraries
//! (`--shared-library`), and the ActivityInfo.screenOrientation values the services name. The installed packages themselves are the services' (atl-services `packages`: the installer's PackageInfo).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// ActivityInfo.SCREEN_ORIENTATION_* (ActivityInfo.java:824-909) that the services and the manifest reader name. `-1` is what an unwritten `screenOrientation` means (PackageParser.java:4457-4459).
pub const SCREEN_ORIENTATION_UNSPECIFIED: i32 = -1;
pub const SCREEN_ORIENTATION_LANDSCAPE: i32 = 0;
pub const SCREEN_ORIENTATION_PORTRAIT: i32 = 1;
pub const SCREEN_ORIENTATION_USER: i32 = 2;
pub const SCREEN_ORIENTATION_BEHIND: i32 = 3;
pub const SCREEN_ORIENTATION_SENSOR: i32 = 4;
pub const SCREEN_ORIENTATION_NOSENSOR: i32 = 5;
pub const SCREEN_ORIENTATION_SENSOR_LANDSCAPE: i32 = 6;
pub const SCREEN_ORIENTATION_SENSOR_PORTRAIT: i32 = 7;
pub const SCREEN_ORIENTATION_REVERSE_LANDSCAPE: i32 = 8;
pub const SCREEN_ORIENTATION_REVERSE_PORTRAIT: i32 = 9;
pub const SCREEN_ORIENTATION_FULL_SENSOR: i32 = 10;
pub const SCREEN_ORIENTATION_USER_LANDSCAPE: i32 = 11;
pub const SCREEN_ORIENTATION_USER_PORTRAIT: i32 = 12;
pub const SCREEN_ORIENTATION_FULL_USER: i32 = 13;
pub const SCREEN_ORIENTATION_LOCKED: i32 = 14;

/// `<permission android:name android:protectionLevel>` (ParsedPermissionUtils): the level as written, base type in the low 4 bits (PermissionInfo.PROTECTION_MASK_BASE). framework-res's list is the
/// install-time grant rule's platform half (permission::install_grants).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecl {
    pub name: String,
    pub protection_level: u32,
}

/// What the services read of framework-res's manifest (package `android`, not scanned as a package: atl-services-types system_packages): what PMS would collect from it at scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformManifest {
    /// `<permission>`s: the install-time grant rule's platform half
    pub permissions: Vec<PermissionDecl>,
    /// `<protected-broadcast android:name>`s (ParsingPackageUtils.parseProtectedBroadcast): PMS.mProtectedBroadcasts' platform part
    pub protected_broadcasts: Vec<String>,
}

/// A shared library as SystemConfig reads it from `<library name file dependency>` (frameworks/base/data/etc/platform.xml: `android.test.runner` depends on `android.test.base:android.test.mock`),
/// or from a public native list (`native`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    /// its jar as the app processes see it; for a native library its soname (SystemConfig.java:2140-2141 passes it as the entry's filename)
    pub file: String,
    /// the libraries it needs, by name: a package that uses it gets them loaded for it too
    pub dependencies: Vec<String>,
    /// SystemConfig's isNative: a public native library (`public.libraries*.txt`), not a jar
    pub native: bool,
}

impl Library {
    /// The command-line form `<name>=<file>[,<dependency>...]` (atld's `--shared-library` and the services'): the name, the file, and the names of the libraries it depends on.
    pub fn parse_arg(s: &str) -> Result<(String, Library), String> {
        let (name, rest) = s
            .split_once('=')
            .ok_or_else(|| format!("{s}: not <name>=<file>[,<dependency>...]"))?;
        let mut parts = rest.split(',');
        let file = parts.next().unwrap_or_default();
        if name.is_empty() || file.is_empty() {
            return Err(format!("{s}: not <name>=<file>[,<dependency>...]"));
        }
        Ok((
            name.to_owned(),
            Library {
                file: file.to_owned(),
                dependencies: parts.map(str::to_owned).collect(),
                native: false,
            },
        ))
    }

    /// [`Library::parse_arg`]'s form of this library, with `file` in place of its own (atld installs the jar elsewhere).
    pub fn to_arg(&self, name: &str, file: &str) -> String {
        std::iter::once(format!("{name}={file}"))
            .chain(self.dependencies.iter().cloned())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// A library a package uses and the ones it depends on ([`used_libraries`]). `native`: the registry entry's isNative (SharedLibraryInfo.isNative); `file` is then the soname.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryNode {
    pub name: String,
    pub file: String,
    pub native: bool,
    pub dependencies: Vec<LibraryNode>,
}

/// Build.VERSION_CODES.R. ENFORCE_NATIVE_SHARED_LIBRARY_DEPENDENCIES is @EnabledAfter(R): native libraries count above targetSdk 30 only (SharedLibrariesImpl.java:102-104, :945-946; Build.java:1241).
const VERSION_CODES_R: i32 = 30;

/// The installed libraries a package uses, each with the libraries it depends on below it: the shape of ApplicationInfo.sharedLibraryInfos (SharedLibraryUtils.findSharedLibraries), which LoadedApk
/// turns into one class loader per library, dependencies as its delegates. `uses` are the `<uses-library>` names in the parse's order; `natives` the `<uses-native-library>` names (required first),
/// collected only above targetSdk R and after the Java ones (SharedLibrariesImpl.java:928-958). A name with no installed library adds nothing; a dependency cycle is cut where it closes.
pub fn used_libraries<'a>(
    libraries: &BTreeMap<String, Library>,
    uses: impl IntoIterator<Item = &'a str>,
    natives: impl IntoIterator<Item = &'a str>,
    target_sdk: i32,
) -> Vec<LibraryNode> {
    let mut names: Vec<&str> = uses.into_iter().collect();
    if target_sdk > VERSION_CODES_R {
        names.extend(natives);
    }
    nodes(libraries, &names, &mut Vec::new())
}

fn nodes<'a>(
    libraries: &'a BTreeMap<String, Library>,
    names: &[&'a str],
    path: &mut Vec<&'a str>,
) -> Vec<LibraryNode> {
    let mut out = Vec::new();
    for &name in names {
        let Some((key, lib)) = libraries.get_key_value(name) else {
            continue;
        };
        if path.contains(&key.as_str()) {
            continue;
        }
        path.push(key);
        let deps: Vec<&str> = lib.dependencies.iter().map(String::as_str).collect();
        out.push(LibraryNode {
            name: name.to_owned(),
            file: lib.file.clone(),
            native: lib.native,
            dependencies: nodes(libraries, &deps, path),
        });
        path.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn used_libraries_follow_the_list_and_carry_their_dependencies() {
        let lib = |file: &str, deps: &[&str]| Library {
            file: file.into(),
            dependencies: deps.iter().map(|d| (*d).to_owned()).collect(),
            native: false,
        };
        let libraries = BTreeMap::from([
            ("runner".to_owned(), lib("/f/runner.jar", &["base", "mock"])),
            ("base".to_owned(), lib("/f/base.jar", &[])),
            ("mock".to_owned(), lib("/f/mock.jar", &[])),
            // a cycle is cut where it closes
            ("a".to_owned(), lib("/f/a.jar", &["b"])),
            ("b".to_owned(), lib("/f/b.jar", &["a"])),
        ]);
        let node = |name: &str, file: &str, dependencies: Vec<LibraryNode>| LibraryNode {
            name: name.into(),
            file: file.into(),
            native: false,
            dependencies,
        };
        // list order; "absent" names no installed library and adds nothing
        assert_eq!(
            used_libraries(&libraries, ["runner", "absent", "base", "a"], [], 34),
            vec![
                node(
                    "runner",
                    "/f/runner.jar",
                    vec![
                        node("base", "/f/base.jar", vec![]),
                        node("mock", "/f/mock.jar", vec![])
                    ]
                ),
                node("base", "/f/base.jar", vec![]),
                node("a", "/f/a.jar", vec![node("b", "/f/b.jar", vec![])]),
            ]
        );
    }

    /// SharedLibrariesImpl.java:928-958: native names follow the Java ones; a native name counts above targetSdk 30 only (:945-946, @EnabledAfter(R)).
    #[test]
    fn native_libraries_follow_the_java_ones_above_r() {
        let libraries = BTreeMap::from([
            (
                "runner".to_owned(),
                Library {
                    file: "/f/runner.jar".into(),
                    dependencies: Vec::new(),
                    native: false,
                },
            ),
            (
                "libatlext.atltest.so".to_owned(),
                Library {
                    file: "libatlext.atltest.so".into(),
                    dependencies: Vec::new(),
                    native: true,
                },
            ),
        ]);
        let java = LibraryNode {
            name: "runner".into(),
            file: "/f/runner.jar".into(),
            native: false,
            dependencies: Vec::new(),
        };
        let native = LibraryNode {
            name: "libatlext.atltest.so".into(),
            file: "libatlext.atltest.so".into(),
            native: true,
            dependencies: Vec::new(),
        };
        // "libatlabsent.atltest.so" names no installed library and adds nothing
        assert_eq!(
            used_libraries(
                &libraries,
                ["runner"],
                ["libatlext.atltest.so", "libatlabsent.atltest.so"],
                36
            ),
            vec![java.clone(), native]
        );
        // targetSdk 30 is not above R: no native library is collected
        assert_eq!(
            used_libraries(&libraries, ["runner"], ["libatlext.atltest.so"], 30),
            vec![java]
        );
    }

    #[test]
    fn library_arguments() {
        let (name, lib) =
            Library::parse_arg("android.test.runner=/f/r.jar,android.test.base,android.test.mock")
                .expect("parse");
        assert_eq!(name, "android.test.runner");
        assert_eq!(lib.file, "/f/r.jar");
        assert_eq!(lib.dependencies, ["android.test.base", "android.test.mock"]);
        assert_eq!(
            lib.to_arg(
                &name,
                &format!("{}/r.jar", atl_android_paths::SYSTEM_FRAMEWORK)
            ),
            "android.test.runner=/system/framework/r.jar,android.test.base,android.test.mock"
        );
        assert_eq!(
            Library::parse_arg("x=/y.jar")
                .expect("parse")
                .1
                .dependencies,
            Vec::<String>::new()
        );
        for bad in ["x", "=y", "x=", "x=,dep"] {
            assert!(Library::parse_arg(bad).is_err(), "{bad}");
        }
    }
}
