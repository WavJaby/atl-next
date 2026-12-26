// SPDX-License-Identifier: AGPL-3.0-or-later
//! The sync settings as SyncStorageEngine.java keeps them: per (user, account, authority) whether it is syncable and syncs automatically, and per user the master switch.
//! Plain data and rules; content.rs has the checks, the sync requests and the listeners. A change is written at once (AOSP: accounts.xml, writeAccountInfoLocked); sync status and periodic syncs are not settings.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::state_file;

/// AuthorityInfo.NOT_INITIALIZED: no one has said whether the authority is syncable.
pub const NOT_INITIALIZED: i32 = -1;
/// AuthorityInfo.NOT_SYNCABLE.
pub const NOT_SYNCABLE: i32 = 0;
/// AuthorityInfo.SYNCABLE.
pub const SYNCABLE: i32 = 1;

/// config_syncstorageengine_masterSyncAutomatically (core/res/res/values/config.xml).
const DEFAULT_MASTER: bool = true;
const FILE: &str = "sync_settings.json";
const VERSION: u32 = 1;
const DIAG: &str = "sync_settings";

/// SyncStorageEngine.EndPoint without its wildcards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndPoint {
    pub user: i32,
    pub name: String,
    pub account_type: String,
    pub authority: String,
}

/// SyncStorageEngine.AuthorityInfo's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    target: EndPoint,
    enabled: bool,
    syncable: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    /// (user, on), only the users who set it. Not a map: state_file's flattened envelope cannot read integer keys back
    master: Vec<(i32, bool)>,
    authorities: Vec<Record>,
}

/// The settings and their file (None: in memory only).
#[derive(Debug, Default)]
pub struct SyncSettings {
    file: Option<PathBuf>,
    state: State,
}

impl SyncSettings {
    /// The settings stored below the services' state dir. A record `valid` refuses is dropped (parseAuthority: its account or its provider is gone).
    pub fn load(system_dir: Option<&std::path::Path>, valid: impl Fn(&EndPoint) -> bool) -> Self {
        let file = system_dir.map(|d| d.join(FILE));
        let state = file
            .as_deref()
            .and_then(|f| state_file::load(f, VERSION, DIAG))
            .unwrap_or_default();
        let mut settings = SyncSettings { file, state };
        settings.retain(valid);
        settings
    }

    fn save(&self) {
        if let Some(file) = &self.file
            && state_file::save(file, VERSION, &self.state).is_err()
        {
            atl_diag::refused(DIAG, "save: not written, the settings stand in memory");
        }
    }

    fn record(&self, at: &EndPoint) -> Option<&Record> {
        self.state.authorities.iter().find(|r| r.target == *at)
    }

    /// getOrCreateAuthorityLocked with AuthorityInfo's defaults, `set` on it, and the write when `set` says it changed something. Returns that.
    fn change(&mut self, at: &EndPoint, set: impl FnOnce(&mut Record) -> bool) -> bool {
        let i = match self.state.authorities.iter().position(|r| r.target == *at) {
            Some(i) => i,
            None => {
                self.state.authorities.push(Record {
                    target: at.clone(),
                    enabled: false,
                    syncable: NOT_INITIALIZED,
                });
                self.state.authorities.len() - 1
            }
        };
        let changed = set(&mut self.state.authorities[i]);
        if changed {
            self.save();
        }
        changed
    }

    /// getIsSyncable of one authority, before the adapter check.
    pub fn syncable(&self, at: &EndPoint) -> i32 {
        self.record(at).map_or(NOT_INITIALIZED, |r| r.syncable)
    }

    /// setIsSyncable with ContentService.normalizeSyncable. Whether it changed.
    pub fn set_syncable(&mut self, at: &EndPoint, syncable: i32) -> bool {
        let value = match syncable {
            0 => NOT_SYNCABLE,
            1.. => SYNCABLE,
            _ => NOT_INITIALIZED,
        };
        self.change(at, |r| std::mem::replace(&mut r.syncable, value) != value)
    }

    pub fn automatic(&self, at: &EndPoint) -> bool {
        self.record(at).is_some_and(|r| r.enabled)
    }

    /// getSyncAutomatically without an account: any account's record of `authority` (None: of any authority).
    pub fn any_automatic(&self, user: i32, authority: Option<&str>) -> bool {
        self.state.authorities.iter().any(|r| {
            r.enabled && r.target.user == user && authority.is_none_or(|a| r.target.authority == a)
        })
    }

    /// Whether it changed.
    pub fn set_automatic(&mut self, at: &EndPoint, on: bool) -> bool {
        self.change(at, |r| std::mem::replace(&mut r.enabled, on) != on)
    }

    fn stored_master(&self, user: i32) -> Option<bool> {
        let mut all = self.state.master.iter();
        all.find(|(u, _)| *u == user).map(|(_, on)| *on)
    }

    pub fn master(&self, user: i32) -> bool {
        self.stored_master(user).unwrap_or(DEFAULT_MASTER)
    }

    /// Whether it changed: the first set counts, also of the default's own value (AOSP compares with the stored Boolean, null before it).
    pub fn set_master(&mut self, user: i32, on: bool) -> bool {
        let changed = self.stored_master(user) != Some(on);
        if changed {
            self.state.master.retain(|(u, _)| *u != user);
            self.state.master.push((user, on));
            self.save();
        }
        changed
    }

    /// Keeps the records `keep` accepts (removeStaleAccounts: the accounts that still exist).
    pub fn retain(&mut self, keep: impl Fn(&EndPoint) -> bool) {
        let before = self.state.authorities.len();
        self.state.authorities.retain(|r| keep(&r.target));
        if self.state.authorities.len() != before {
            self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(name: &str) -> EndPoint {
        EndPoint {
            user: 0,
            name: name.to_owned(),
            account_type: "org.t".to_owned(),
            authority: "org.a".to_owned(),
        }
    }

    /// config.xml's config_syncstorageengine_masterSyncAutomatically (true).
    #[test]
    fn master_default() {
        assert!(SyncSettings::default().master(0));
    }

    /// AuthorityInfo.defaultInitialisation: -1, disabled.
    #[test]
    fn authority_defaults() {
        let s = SyncSettings::default();
        assert_eq!(s.syncable(&at("a")), -1);
        assert!(!s.automatic(&at("a")));
    }

    /// Setting a value that is already there is no change: no write, no sync request, no listener call.
    #[test]
    fn an_unchanged_value_is_no_change() {
        let mut s = SyncSettings::default();
        assert!(!s.set_syncable(&at("a"), -7));
        assert!(s.set_syncable(&at("a"), 5));
        assert_eq!(s.syncable(&at("a")), 1);
        assert!(!s.set_syncable(&at("a"), 1));
        assert!(!s.set_automatic(&at("a"), false));
        assert!(s.set_automatic(&at("a"), true));
        assert!(!s.set_automatic(&at("a"), true));
        assert!(s.set_master(0, true));
        assert!(!s.set_master(0, true));
        assert!(s.any_automatic(0, None) && s.any_automatic(0, Some("org.a")));
        assert!(!s.any_automatic(0, Some("org.b")) && !s.any_automatic(10, None));
    }

    #[test]
    fn a_reload_keeps_the_values_of_valid_records() {
        let dir = std::env::temp_dir().join(format!("atl-sync-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = SyncSettings::load(Some(&dir), |_| true);
        for name in ["kept", "gone"] {
            s.set_syncable(&at(name), 1);
            s.set_automatic(&at(name), true);
        }
        s.set_master(0, false);
        let s = SyncSettings::load(Some(&dir), |e| e.name == "kept");
        assert_eq!(
            (s.syncable(&at("kept")), s.automatic(&at("kept"))),
            (1, true)
        );
        assert_eq!(
            (s.syncable(&at("gone")), s.automatic(&at("gone"))),
            (-1, false)
        );
        assert!(!s.master(0));
        // the drop itself is written
        let s = SyncSettings::load(Some(&dir), |_| true);
        assert_eq!(s.syncable(&at("gone")), -1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
