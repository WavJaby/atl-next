// SPDX-License-Identifier: MIT
//! packages.xml's role (AOSP Settings.writeLPr: `<version>` Settings.java:2838, `<shared-user>` :2875, `<updated-package>` :3166): per package name its appId, code path, longVersionCode, flags,
//! private flags; per shared user name its appId. One file, `system/packages.json` in the data root (the services' `--system-dir`), version 1, written through [`state_file::save`] after every publish.
//! Not yet stored: signer digests (SP4-1 follow-up), the fingerprint (SP4-4), updated system packages (SP4-2).
//! Load drops a /data entry whose base APK is gone (PMS forgets such a package): its appId is then not registered ([`crate::app_id::AppIds::from_settings`]).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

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
}

/// The stored identity of every package and shared user; `BTreeMap` keeps the file's order stable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageSettings {
    pub packages: BTreeMap<String, Entry>,
    pub shared_users: BTreeMap<String, u32>,
}

impl PackageSettings {
    /// Missing or unreadable file -> empty (state_file logs the latter). `apps` = `<data root>/apps`: a /data entry whose `<apps>/<name>/apk/base.apk` is gone is dropped.
    pub fn load(file: &Path, apps: &Path) -> Self {
        let mut s: Self = state_file::load(file, VERSION, DIAG).unwrap_or_default();
        // a /data package's code dir is `<DATA_APP>/<name>`, its base APK `<apps>/<name>/apk/base.apk` on the host
        s.packages.retain(
            |name, e| match e.code_path.strip_prefix(atl_android_paths::DATA_APP) {
                Some(rest) if rest.starts_with('/') => {
                    apps.join(name).join("apk").join("base.apk").is_file()
                }
                _ => true,
            },
        );
        s
    }

    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        state_file::save(file, VERSION, self)
    }
}

/// The highest app uid keystore2 holds a key for (`persistent.keyentry`, domain APP = 0 (Domain.aidl), namespace = caller uid) in the root's
/// `persistent.sqlite` (`keystore_db_host`). None = no database or no app-domain row. Read-only: the root is never written.
/// `namespace >= 10000` not `BETWEEN ..19999`: the floor only rises, so an app uid above 19999 cannot slip under it.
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
        }
    }

    /// A /data package keeps its entry while its base APK is there; a system entry needs no file.
    #[test]
    fn round_trip_keeps_present_entries() {
        let d = scratch("round");
        let apps = d.join("apps");
        let apk = apps.join("com.a").join("apk");
        std::fs::create_dir_all(&apk).expect("apk dir");
        std::fs::write(apk.join("base.apk"), b"x").expect("base");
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
        assert_eq!(PackageSettings::load(&file, &apps), s);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn missing_file_is_empty() {
        let d = scratch("missing");
        assert_eq!(
            PackageSettings::load(&d.join(FILE), &d.join("apps")),
            PackageSettings::default()
        );
        std::fs::remove_dir_all(&d).ok();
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
        let back = PackageSettings::load(&file, &d.join("apps"));
        assert!(!back.packages.contains_key("com.gone"));
        assert_eq!(back.packages.get("com.sys").map(|e| e.app_id), Some(10_002));
        std::fs::remove_dir_all(&d).ok();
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
}
