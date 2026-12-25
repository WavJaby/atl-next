// SPDX-License-Identifier: AGPL-3.0-or-later
//! packages.xml's role (AOSP Settings.writeLPr: `<version>` Settings.java:2838, `<shared-user>` :2875, `<updated-package>` :3166): per package name its appId, code path, longVersionCode, flags,
//! private flags, signer digests; per shared user name its appId. One file, `system/packages.json` in the data root (the services' `--system-dir`), version 1, written through [`state_file::save`] after every publish.
//! `updated`: the hidden copy of an updated system package (SP4-2). `fingerprint`: `<version fingerprint>`, the partitions' fingerprint ([`partitions_fingerprint`]) of the run that wrote the file.
//! Load drops a /data entry atld no longer lists (its base APK is gone: PMS forgets such a package): its appId is then not registered ([`crate::app_id::AppIds::from_settings`]).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::install_source::InstallSource;
use crate::state_file;

/// The file's name in the services' state dir.
pub const FILE: &str = "packages.json";
const VERSION: u32 = 1;
const DIAG: &str = "packages";

/// One installed package's stored identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub app_id: u32,
    /// The Android code dir the package was installed at (`/data/app/<name>` or its partition dir).
    pub code_path: String,
    pub long_version_code: i64,
    pub flags: i64,
    pub private_flags: i64,
    /// Lowercase hex SHA-256 of each current signer cert (packages.xml `<sigs>`; [`crate::package::signer_digests`]).
    pub signers: Vec<String>,
    /// Who installed it (Settings.writePackageLPr :3265-3344); absent = InstallSource.EMPTY, as in a file from before the field.
    #[serde(default, skip_serializing_if = "InstallSource::is_empty")]
    pub install_source: InstallSource,
}

/// The stored identity of every package and shared user; `BTreeMap` keeps the file's order stable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageSettings {
    pub packages: BTreeMap<String, Entry>,
    pub shared_users: BTreeMap<String, u32>,
    /// `<updated-package>` (Settings.java:3166): the hidden system copy of each updated system package (code path, version, signers). An update installed over it is `packages`' entry.
    #[serde(default)]
    pub updated: BTreeMap<String, Entry>,
    /// `<version fingerprint>` (Settings.java VersionInfo.fingerprint): [`partitions_fingerprint`] when the file was written. None (a file from before it) reads as current, as AOSP's
    /// readLPw forceCurrent()s a missing internal version (Settings.java:3548).
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// PackagePartitions SYSTEM_PARTITIONS' names, in its order: each contributes `ro.<name>.build.fingerprint` to [`partitions_fingerprint`].
pub const SYSTEM_PARTITIONS: [&str; 6] =
    ["system", "vendor", "odm", "oem", "product", "system_ext"];

/// PackagePartitions.FINGERPRINT: SystemProperties.digestOf over `ro.<partition>.build.fingerprint` of each system partition + `ro.build.fingerprint`, keys sorted, each fed as
/// `key=value\n`, an unset property as empty (`get` -> None). Lowercase hex SHA-256, where AOSP's is SHA-1: the digest is never app-visible, only compared with the stored one.
/// A failed read fails it: a guessed value would read as an upgrade.
pub fn partitions_fingerprint<E>(
    get: impl Fn(&str) -> Result<Option<String>, E>,
) -> Result<String, E> {
    use sha2::{Digest, Sha256};
    let mut keys: Vec<String> = SYSTEM_PARTITIONS
        .iter()
        .map(|p| format!("ro.{p}.build.fingerprint"))
        .collect();
    keys.push("ro.build.fingerprint".to_owned());
    keys.sort();
    let mut digest = Sha256::new();
    for key in &keys {
        digest.update(format!("{key}={}\n", get(key)?.unwrap_or_default()));
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

impl PackageSettings {
    /// PMS's upgrade check (PackageManagerService.java:2242-2246, :2406): records `current` as the stored fingerprint and answers the one it replaces when they differ (an upgrade);
    /// None for an equal one, or none stored (first boot or an older file: readLPw's forceCurrent, no upgrade).
    pub fn take_upgrade(&mut self, current: &str) -> Option<String> {
        match self.fingerprint.replace(current.to_owned()) {
            Some(old) if old != current => Some(old),
            _ => None,
        }
    }

    /// Missing or unreadable file -> empty (state_file logs the latter). `data` = the /data packages whose code atld holds (`--data-package`: `apps/<name>/apk` with a base APK); a stored
    /// /data entry not among them is dropped. atld lists them: the services' sandbox does not see `apps/`.
    pub fn load(file: &Path, data: &[String]) -> Self {
        let mut s: Self = state_file::load(file, VERSION, DIAG).unwrap_or_default();
        let mut gone = Vec::new();
        s.packages.retain(|name, e| {
            let kept = match e.code_path.strip_prefix(atl_android_paths::DATA_APP) {
                Some(rest) if rest.starts_with('/') => data.contains(name),
                _ => true,
            };
            if !kept {
                gone.push(name.clone());
            }
            kept
        });
        // the hidden system copy of a dropped update stands again (install::scan): that package is still installed
        gone.retain(|n| !s.updated.contains_key(n));
        for name in &gone {
            s.package_gone(name);
        }
        s
    }

    /// Settings.removeInstallerPackageStatus: `name` is uninstalled, so no package keeps it as its installer.
    pub fn package_gone(&mut self, name: &str) {
        for e in self.packages.values_mut().chain(self.updated.values_mut()) {
            e.install_source.package_gone(name);
        }
    }

    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        state_file::save(file, VERSION, self)
    }
}

/// The highest app uid keystore2 holds a key for (`persistent.keyentry`, domain APP = 0 (Domain.aidl), namespace = caller uid) in the root's
/// `persistent.sqlite` (`keystore_db_host`). None = no database or no app-domain row. Read-only: the root is never written.
/// `namespace >= 10000` not `BETWEEN ..19999`: the floor only rises, so an app uid above 19999 cannot slip under it.
/// Journal: keystore2 sets none (rollback journal) -> plain ro open works on atld's ro bind; a hot journal or a WAL DB it cannot recover there is Err (loud).
/// Plain build (no `converter`): no reader; a present database is Err, so the caller refuses to assign ids rather than guess.
pub fn keystore_top(data_root: &Path) -> Result<Option<u32>, String> {
    let db = atl_android_paths::keystore_db_host(data_root);
    if !db.exists() {
        return Ok(None);
    }
    keystore_top_in(&db)
}

#[cfg(feature = "converter")]
fn keystore_top_in(db: &Path) -> Result<Option<u32>, String> {
    use rusqlite::{Connection, OpenFlags};
    let fail = |e: rusqlite::Error| format!("keystore db {}: {e}", db.display());
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(fail)?;
    // MAX over no matching row is NULL -> None
    let top: Option<i64> = conn
        .query_row(
            "SELECT MAX(namespace) FROM keyentry WHERE domain = 0 AND namespace >= 10000",
            [],
            |r| r.get(0),
        )
        .map_err(fail)?;
    top.map(|t| {
        u32::try_from(t)
            .map_err(|_| format!("keystore db {}: namespace {t} out of range", db.display()))
    })
    .transpose()
}

#[cfg(not(feature = "converter"))]
fn keystore_top_in(db: &Path) -> Result<Option<u32>, String> {
    Err(format!(
        "keystore db {}: present, but this build has no SQLite reader (the converter build has one)",
        db.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_android_paths::{DATA_APP, PRODUCT};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("atl-pkgset-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    fn entry(app_id: u32, code_path: &str) -> Entry {
        Entry {
            app_id,
            code_path: code_path.to_owned(),
            long_version_code: (1_i64 << 32) | 7,
            flags: 1,
            private_flags: 0,
            signers: vec!["00ff".to_owned()],
            install_source: InstallSource::default(),
        }
    }

    /// A /data package keeps its entry while atld lists it; a system entry needs no listing.
    #[test]
    fn round_trip_keeps_present_entries() {
        let d = scratch("round");
        let listed = ["com.a".to_owned()];
        let mut s = PackageSettings::default();
        s.packages
            .insert("com.a".into(), entry(10_001, &format!("{DATA_APP}/com.a")));
        s.packages.insert(
            "com.sys".into(),
            entry(10_002, &format!("{PRODUCT}/app/Sys")),
        );
        s.shared_users.insert("android.uid.shared".into(), 10_003);
        let file = d.join(FILE);
        s.save(&file).expect("save");
        assert_eq!(PackageSettings::load(&file, &listed), s);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn missing_file_is_empty() {
        let d = scratch("missing");
        assert_eq!(
            PackageSettings::load(&d.join(FILE), &[]),
            PackageSettings::default()
        );
        std::fs::remove_dir_all(&d).ok();
    }

    /// A restart keeps a store's install source; once the store's code is gone the source names it as the uninstalled initiator only.
    #[test]
    fn install_source_survives_a_restart_and_its_installer() {
        let d = scratch("source");
        let store = Some("com.store".to_owned());
        let source = InstallSource {
            initiating: store.clone(),
            initiating_signing: Some(crate::install_source::Signing {
                certificates: Some(vec!["0aff".to_owned()]),
                scheme_version: 3,
                public_keys: Some(vec![None, Some(vec![1, -2])]),
                past_certificates: None,
            }),
            originating: Some("com.sys".to_owned()),
            installer: store,
            package_source: 2,
            ..InstallSource::default()
        };
        let mut s = PackageSettings::default();
        let mut app = entry(10_002, &format!("{DATA_APP}/com.app"));
        app.install_source = source.clone();
        s.packages.insert("com.app".into(), app);
        s.packages.insert(
            "com.store".into(),
            entry(10_001, &format!("{DATA_APP}/com.store")),
        );
        let file = d.join(FILE);
        s.save(&file).expect("save");
        let both = ["com.app".to_owned(), "com.store".to_owned()];
        let back = PackageSettings::load(&file, &both);
        assert_eq!(back.packages["com.app"].install_source, source);
        let back = PackageSettings::load(&file, &both[..1]);
        assert_eq!(
            back.packages["com.app"].install_source,
            InstallSource {
                installer: None,
                initiating_uninstalled: true,
                ..source
            }
        );
        std::fs::remove_dir_all(&d).ok();
    }

    /// A row written before the field: no installer is claimed.
    #[test]
    fn a_row_without_a_source_is_empty() {
        let row = r#"{"app_id":10001,"code_path":"/data/app/a","long_version_code":1,"flags":0,"private_flags":0,"signers":[]}"#;
        let e: Entry = serde_json::from_str(row).expect("row");
        assert!(e.install_source.is_empty());
        assert_eq!(serde_json::to_string(&e).expect("json"), row);
    }

    /// The /data entry whose base APK is gone is dropped (its id is then free); the system entry stays.
    #[test]
    fn entry_whose_code_is_gone_is_dropped() {
        let d = scratch("gone");
        let mut s = PackageSettings::default();
        s.packages.insert(
            "com.gone".into(),
            entry(10_001, &format!("{DATA_APP}/com.gone")),
        );
        s.packages.insert(
            "com.sys".into(),
            entry(10_002, &format!("{PRODUCT}/app/Sys")),
        );
        let file = d.join(FILE);
        s.save(&file).expect("save");
        let back = PackageSettings::load(&file, &[]);
        assert!(!back.packages.contains_key("com.gone"));
        assert_eq!(back.packages.get("com.sys").map(|e| e.app_id), Some(10_002));
        std::fs::remove_dir_all(&d).ok();
    }

    /// No stored fingerprint (first boot, an older file) is no upgrade; an equal one neither; another one is, answered once, then the new value is stored.
    #[test]
    fn take_upgrade_follows_pms() {
        let mut s = PackageSettings::default();
        assert_eq!(s.take_upgrade("a"), None);
        assert_eq!(s.fingerprint.as_deref(), Some("a"));
        assert_eq!(s.take_upgrade("a"), None);
        assert_eq!(s.take_upgrade("b"), Some("a".to_owned()));
        assert_eq!(s.fingerprint.as_deref(), Some("b"));
    }

    /// A file written before the field loads with no fingerprint.
    #[test]
    fn file_without_fingerprint_loads_none() {
        let d = scratch("nofp");
        let file = d.join(FILE);
        std::fs::write(&file, r#"{"version":1,"packages":{},"shared_users":{}}"#).expect("plant");
        assert_eq!(PackageSettings::load(&file, &[]).fingerprint, None);
        std::fs::remove_dir_all(&d).ok();
    }

    /// `printf 'ro.build.fingerprint=f\nro.odm.build.fingerprint=\nro.oem.build.fingerprint=\nro.product.build.fingerprint=\nro.system.build.fingerprint=\nro.system_ext.build.fingerprint=\nro.vendor.build.fingerprint=\n' | sha256sum`
    const EXPECTED_FP: &str = "eff65661fb306d615cb67f7bd813c844d9c91c9856b7634b4e559b6e0731d5e4";

    /// Expected: SHA-256 of the sorted `key=value\n` lines, computed independently (EXPECTED_FP), here with only ro.build.fingerprint set.
    #[test]
    fn partitions_fingerprint_digests_sorted_keys() {
        let got = partitions_fingerprint(|k| {
            Ok::<_, ()>((k == "ro.build.fingerprint").then(|| "f".to_owned()))
        });
        assert_eq!(got.as_deref(), Ok(EXPECTED_FP));
        // any partition's value moves it
        assert_ne!(
            partitions_fingerprint(|k| Ok::<_, ()>(Some(k.to_owned()))).as_deref(),
            Ok(EXPECTED_FP)
        );
        // a failed read is no fingerprint
        assert_eq!(
            partitions_fingerprint(|_| Err::<Option<String>, _>(7)),
            Err(7)
        );
    }

    /// No keystore database: no key was ever made, so no floor (a fresh root has none either).
    #[test]
    fn keystore_top_without_database_is_none() {
        let d = scratch("ks-absent");
        assert_eq!(keystore_top(&d), Ok(None));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A database this build cannot read is an error, never "no keys": a guessed floor could hand out an id keystore2 keys by.
    #[test]
    fn keystore_top_unreadable_database_is_an_error() {
        let d = scratch("ks-garbage");
        let db = atl_android_paths::keystore_db_host(&d);
        std::fs::create_dir_all(db.parent().expect("keystore dir")).expect("keystore dir");
        std::fs::write(&db, b"not an sqlite database, but long enough to be read").expect("plant");
        assert!(keystore_top(&d).is_err());
        std::fs::remove_dir_all(&d).ok();
    }

    /// Only app-domain rows count: the SELINUX (domain 2) row and the system uid (9000) do not raise the floor.
    #[cfg(feature = "converter")]
    #[test]
    fn keystore_top_is_the_highest_app_namespace() {
        let d = scratch("ks-top");
        let db = atl_android_paths::keystore_db_host(&d);
        std::fs::create_dir_all(db.parent().expect("keystore dir")).expect("keystore dir");
        let c = rusqlite::Connection::open(&db).expect("create");
        c.execute_batch(
            "CREATE TABLE keyentry (id INTEGER PRIMARY KEY, key_type INTEGER, domain INTEGER, namespace INTEGER);
             INSERT INTO keyentry (key_type, domain, namespace) VALUES (0, 0, 10004), (0, 0, 10007), (0, 2, 20000), (0, 0, 9000);",
        )
        .expect("rows");
        drop(c);
        assert_eq!(keystore_top(&d), Ok(Some(10_007)));
        std::fs::remove_dir_all(&d).ok();
    }

    /// keystore DB in journal `mode` (PRAGMA journal_mode) inside a dir it cannot write (atld's ro bind) -> (scratch, keystore_top).
    #[cfg(feature = "converter")]
    fn read_only_keystore(
        tag: &str,
        mode: &str,
    ) -> (std::path::PathBuf, Result<Option<u32>, String>) {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch(tag);
        let db = atl_android_paths::keystore_db_host(&d);
        let dir = db.parent().expect("keystore dir").to_owned();
        std::fs::create_dir_all(&dir).expect("keystore dir");
        let c = rusqlite::Connection::open(&db).expect("create");
        let got: String = c
            .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |r| r.get(0))
            .expect("mode");
        assert_eq!(got, mode.to_lowercase());
        c.execute_batch(
            "CREATE TABLE keyentry (id INTEGER PRIMARY KEY, key_type INTEGER, domain INTEGER, namespace INTEGER);
             INSERT INTO keyentry (key_type, domain, namespace) VALUES (0, 0, 10005);",
        )
        .expect("rows");
        drop(c); // last close checkpoints WAL and removes -wal/-shm
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("ro dir");
        let r = keystore_top(&d);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("rw dir");
        (d, r)
    }

    /// keystore2 sets no journal_mode (database.rs make_connection; AOSP sqlite has no WAL default) -> rollback journal; reads through a ro bind.
    #[cfg(feature = "converter")]
    #[test]
    fn keystore_top_reads_a_rollback_journal_database_in_a_read_only_dir() {
        let (d, r) = read_only_keystore("ks-ro-delete", "DELETE");
        assert_eq!(r, Ok(Some(10_005)));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A WAL database (not what keystore2 writes) in a ro dir: the right top or an error, never a silent "no keys".
    #[cfg(feature = "converter")]
    #[test]
    fn keystore_top_of_a_wal_database_in_a_read_only_dir_is_right_or_loud() {
        let (d, r) = read_only_keystore("ks-ro-wal", "WAL");
        assert!(matches!(r, Ok(Some(10_005)) | Err(_)), "{r:?}");
        std::fs::remove_dir_all(&d).ok();
    }
}
