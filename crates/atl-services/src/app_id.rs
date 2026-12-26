// SPDX-License-Identifier: AGPL-3.0-or-later
//! The one appId allocator: AOSP's AppIdSettingMap (frameworks/base services/core/java/com/android/server/pm/AppIdSettingMap.java) for application ids. System and /data packages share one
//! pool; an id is handed out as `acquireAndRegisterNewAppId` does -- the lowest unregistered id >= `mFirstAvailableAppId` (FIRST_APPLICATION_UID at start), none past LAST_APPLICATION_UID.
//! `removeSetting` frees an id but raises `mFirstAvailableAppId` to id + 1, so within one run a freed id below that mark is not handed out again (a later boot, rebuilding from packages.xml, may).
//! Our installer's uid ([`atl_broker::INSTALLER_UID`]) is registered at construction like any taken id, not skipped by a second rule.

use std::collections::BTreeMap;

use atl_services_types::permission::{FIRST_APPLICATION_UID, LAST_APPLICATION_UID, SYSTEM_UID};

use crate::package_settings::PackageSettings;

/// The shared users PackageManagerService's constructor adds before any scan (PackageManagerService.java:2048-2065 addSharedUserLPw), with their fixed system uids. Rows are added when a
/// scanned package first declares one; the rest of AOSP's list (phone, log, nfc, bluetooth, shell, se, networkstack, uwb) has no package here yet.
const PREDEFINED_SHARED_USERS: &[(&str, u32)] = &[("android.uid.system", SYSTEM_UID)];

/// Registered application ids (AppIdSettingMap's mNonSystemSettings, index = id - FIRST_APPLICATION_UID) and the first id a new acquire may take; and the shared users (Settings.mSharedUsers).
pub struct AppIds {
    taken: Vec<bool>,
    first_available: u32,
    shared: BTreeMap<String, u32>,
}

impl Default for AppIds {
    fn default() -> Self {
        Self::new()
    }
}

impl AppIds {
    /// The pool at start: only the installer's id taken.
    pub fn new() -> Self {
        let mut ids = Self {
            taken: Vec::new(),
            first_available: FIRST_APPLICATION_UID,
            shared: PREDEFINED_SHARED_USERS
                .iter()
                .map(|&(n, id)| (n.to_owned(), id))
                .collect(),
        };
        let installer = ids.register(atl_broker::INSTALLER_UID);
        debug_assert!(installer, "fresh pool");
        ids
    }

    /// Settings.getSharedUserLPw(name, create = true): the shared user's id; a name first seen gets a new application id (acquireAndRegisterNewAppId), later packages of it share that id.
    /// None when the pool is exhausted. Not modelled: the signature check that a package joining a shared user is signed like its members (ReconcilePackageUtils).
    pub fn shared_user(&mut self, name: &str) -> Option<u32> {
        if let Some(&id) = self.shared.get(name) {
            return Some(id);
        }
        let id = self.acquire()?;
        self.shared.insert(name.to_owned(), id);
        Some(id)
    }

    /// registerExistingAppId: false when `id` is not an application id or is already registered.
    pub fn register(&mut self, id: u32) -> bool {
        let Some(i) = Self::index(id) else {
            return false;
        };
        if i >= self.taken.len() {
            self.taken.resize(i + 1, false);
        }
        !std::mem::replace(&mut self.taken[i], true)
    }

    /// acquireAndRegisterNewAppId: the new id, or None when the pool is exhausted.
    pub fn acquire(&mut self) -> Option<u32> {
        let from = Self::index(self.first_available)?;
        let i = match self.taken.iter().skip(from).position(|t| !t) {
            Some(free) => from + free,
            None => self.taken.len().max(from),
        };
        let id = FIRST_APPLICATION_UID + u32::try_from(i).ok()?;
        self.register(id).then_some(id)
    }

    /// removeSetting: frees `id`; the next acquire starts above it (setFirstAvailableAppId).
    pub fn release(&mut self, id: u32) {
        if let Some(t) = Self::index(id).and_then(|i| self.taken.get_mut(i)) {
            *t = false;
        }
        self.first_available = self.first_available.max(id + 1);
    }

    /// The pool a boot starts from (AOSP AppIdSettingMap rebuilt from packages.xml, Settings.readLPw): the installer's id, then every stored id and shared user, taken as stored.
    /// `first_available` stays FIRST_APPLICATION_UID (AOSP does not persist it).
    pub fn from_settings(s: &PackageSettings) -> Self {
        let mut ids = Self::new();
        for e in s.packages.values() {
            ids.register(e.app_id);
        }
        for (name, &id) in &s.shared_users {
            ids.register(id);
            ids.shared.insert(name.clone(), id);
        }
        ids
    }

    /// Takes 10001..=`top` as registered: the M2 floor of [`legacy_floor`]. The installer's 10000 is already taken.
    pub fn reserve_through(&mut self, top: u32) {
        for id in FIRST_APPLICATION_UID + 1..=top {
            self.register(id);
        }
    }

    /// The highest taken application id (at least the installer's 10000).
    pub fn highest_taken(&self) -> u32 {
        let i = self.taken.iter().rposition(|&t| t).unwrap_or(0);
        FIRST_APPLICATION_UID + u32::try_from(i).unwrap_or(0)
    }

    fn index(id: u32) -> Option<usize> {
        (FIRST_APPLICATION_UID..=LAST_APPLICATION_UID)
            .contains(&id)
            .then(|| (id - FIRST_APPLICATION_UID) as usize)
    }
}

/// M2 (A7, manager 2026-11-25): the top id a root with `apps/*` but no packages.json (pre-P7) reserves, so no new id is one it may have used. `apps` = count of `apps/*` dirs.
/// A pre-P7 run acquired in this order: the system scan's packages and shared users, then its sessions. `system_top` = the highest id after this boot's system scan, which acquires
/// in the same order, so floor = max(system_top + apps, keystore_top); ids 10001..=floor are taken, the next acquire is floor + 1.
/// `keystore_top`: the highest app uid keystore2 holds a key for (`keyentry.namespace`, domain APP = 0, in `persistent.sqlite`).
pub fn legacy_floor(system_top: u32, apps: u32, keystore_top: Option<u32>) -> u32 {
    (system_top + apps).max(keystore_top.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected ids follow from the rule alone: pool 10000..=19999 (Process.java), 10000 = the installer's (atl_broker::INSTALLER_UID), lowest free first.

    #[test]
    fn first_ids_skip_only_the_installer() {
        let mut ids = AppIds::new();
        assert_eq!(ids.acquire(), Some(10_001));
        assert_eq!(ids.acquire(), Some(10_002));
    }

    #[test]
    fn a_registered_id_is_taken_and_a_gap_below_it_is_filled() {
        let mut ids = AppIds::new();
        assert!(ids.register(10_003));
        assert!(!ids.register(10_003), "duplicate refused");
        assert!(!ids.register(1_000), "not an application id");
        assert_eq!(ids.acquire(), Some(10_001));
        assert_eq!(ids.acquire(), Some(10_002));
        assert_eq!(ids.acquire(), Some(10_004));
    }

    /// AOSP removeSetting: the freed id is not reused in the same run; ids above it are.
    #[test]
    fn released_id_is_not_reused_within_a_run() {
        let mut ids = AppIds::new();
        let a = ids.acquire().unwrap(); // 10001
        let b = ids.acquire().unwrap(); // 10002
        ids.release(a);
        assert_eq!(ids.acquire(), Some(10_003));
        ids.release(b);
        assert_eq!(ids.acquire(), Some(10_004));
    }

    #[test]
    fn exhausted_pool_gives_none() {
        let mut ids = AppIds::new();
        // 10000 taken + 9999 acquires fill 10000..=19999
        for want in 10_001..=19_999 {
            assert_eq!(ids.acquire(), Some(want));
        }
        assert_eq!(ids.acquire(), None);
    }

    /// android.uid.system is Process.SYSTEM_UID (1000, Process.java) before any scan; a new shared user takes one application id, shared by its later packages.
    #[test]
    fn shared_users_share_one_id() {
        let mut ids = AppIds::new();
        assert_eq!(ids.shared_user("android.uid.system"), Some(1_000));
        assert_eq!(ids.shared_user("com.example.shared"), Some(10_001));
        assert_eq!(ids.shared_user("com.example.shared"), Some(10_001));
        assert_eq!(ids.acquire(), Some(10_002));
    }

    /// Stored ids are registered as taken: 10003 is skipped; a shared user's id 1000 is not an application id, so it takes no pool slot.
    #[test]
    fn from_settings_registers_stored_ids() {
        let mut s = PackageSettings::default();
        s.packages.insert(
            "com.a".into(),
            crate::package_settings::Entry {
                app_id: 10_003,
                code_path: format!("{}/com.a", atl_android_paths::DATA_APP),
                long_version_code: 1,
                flags: 0,
                private_flags: 0,
                signers: Vec::new(),
                past_signers: Vec::new(),
                install_source: Default::default(),
            },
        );
        s.shared_users.insert("android.uid.system".into(), 1_000);
        let mut ids = AppIds::from_settings(&s);
        assert_eq!(ids.shared_user("android.uid.system"), Some(1_000));
        assert_eq!(ids.acquire(), Some(10_001));
        assert_eq!(ids.acquire(), Some(10_002));
        assert_eq!(ids.acquire(), Some(10_004));
    }

    /// M2 with no keystore key: 3 `apps/*` dirs reserve 10001..=10003, so the first new id is 10004.
    #[test]
    fn legacy_root_with_three_apps_starts_at_10004() {
        let mut ids = AppIds::new();
        ids.reserve_through(legacy_floor(ids.highest_taken(), 3, None));
        assert_eq!(ids.acquire(), Some(10_004));
    }

    /// M2: system-scan acquirers come first (a pre-P7 run's order): 2 of them (10001, 10002) + 3 apps -> 10003..=10005 reserved, first new id 10006.
    #[test]
    fn legacy_floor_counts_the_system_scans_ids() {
        let mut ids = AppIds::new();
        ids.acquire();
        ids.shared_user("com.example.shared");
        assert_eq!(ids.highest_taken(), 10_002);
        ids.reserve_through(legacy_floor(ids.highest_taken(), 3, None));
        assert_eq!(ids.acquire(), Some(10_006));
    }

    /// M2 keystore part: a keystore top of 10003 (= 10000 + 2 + 1) with 2 apps must give no id <= 10003.
    #[test]
    fn keystore_top_above_the_app_count_raises_the_floor() {
        let mut ids = AppIds::new();
        ids.reserve_through(legacy_floor(ids.highest_taken(), 2, Some(10_003)));
        assert_eq!(ids.acquire(), Some(10_004));
    }

    /// Break check: an allocator that hands out a taken id (here the installer's) fails here, since `register` refuses it and `acquire` would return None or a duplicate.
    #[test]
    fn never_hands_out_a_taken_id() {
        let mut ids = AppIds::new();
        let mut seen = std::collections::BTreeSet::from([atl_broker::INSTALLER_UID]);
        for _ in 0..100 {
            let id = ids.acquire().unwrap();
            assert!(seen.insert(id), "id {id} handed out twice");
        }
    }
}
