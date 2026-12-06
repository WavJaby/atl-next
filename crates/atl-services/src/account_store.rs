// SPDX-License-Identifier: MIT
//! The account store (AccountManagerService's accounts DB, AccountsDb.java): the accounts a managing authenticator added, per account its password, user data, cached auth tokens and
//! visibility per package name. One file, `accounts.json` in the services state dir (atld `--system-dir`), in [`state_file`]'s envelope, written after every change. Accounts are keyed by
//! (type, name), never by a uid. Missing or unreadable file = no accounts (state_file counts it).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::state_file;

const STORE_FILE: &str = "accounts.json";
const STORE_VERSION: u32 = 1;
/// The counter label of the store's refusals (atl-diag `refused`).
pub const STORE_DIAG: &str = "account";

/// AccountManager.VISIBILITY_* (AccountManager.java:315-336). Only these are stored; "visible" is 1 and 2 (AccountManagerService.isVisible).
pub const VISIBILITY_UNDEFINED: i32 = 0;
pub const VISIBILITY_VISIBLE: i32 = 1;
pub const VISIBILITY_USER_MANAGED_VISIBLE: i32 = 2;
pub const VISIBILITY_NOT_VISIBLE: i32 = 3;
pub const VISIBILITY_USER_MANAGED_NOT_VISIBLE: i32 = 4;

/// One account and its state. `visibility`: package name -> VISIBILITY_*; a package absent from it is undefined.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub account_type: String,
    pub password: Option<String>,
    pub user_data: BTreeMap<String, String>,
    /// token type -> token (AccountsDb authtokens table)
    pub auth_tokens: BTreeMap<String, String>,
    pub visibility: BTreeMap<String, i32>,
    /// AccountsDb grants: token type -> packages the user let use the account's token (keyed by package name, not uid: uids are reassigned across installs).
    #[serde(default)]
    pub grants: BTreeMap<String, BTreeSet<String>>,
}

/// The store's content: the explicit schema of version 1 (a change bumps STORE_VERSION).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    accounts: Vec<Entry>,
}

/// The accounts in memory, written to the state file on every change. `file` None: memory only (no state dir).
#[derive(Debug, Default)]
pub struct Store {
    file: Option<PathBuf>,
    accounts: Vec<Entry>,
}

impl Store {
    /// The store the state dir holds (or the empty store). A missing file is no accounts; an unreadable one is none too, counted by state_file.
    pub fn load(dir: Option<&Path>) -> Store {
        let file = dir.map(|d| d.join(STORE_FILE));
        let accounts = file
            .as_deref()
            .and_then(|f| state_file::load::<Stored>(f, STORE_VERSION, STORE_DIAG))
            .map(|s| s.accounts)
            .unwrap_or_default();
        Store { file, accounts }
    }

    pub fn accounts(&self) -> &[Entry] {
        &self.accounts
    }

    pub fn get(&self, account_type: &str, name: &str) -> Option<&Entry> {
        self.accounts
            .iter()
            .find(|e| e.account_type == account_type && e.name == name)
    }

    pub fn get_mut(&mut self, account_type: &str, name: &str) -> Option<&mut Entry> {
        self.accounts
            .iter_mut()
            .find(|e| e.account_type == account_type && e.name == name)
    }

    /// The accounts of one type, for a change to all of them; call [`Store::changed`] after a change.
    pub fn entries_of_type_mut<'a>(
        &'a mut self,
        account_type: &'a str,
    ) -> impl Iterator<Item = &'a mut Entry> {
        self.accounts
            .iter_mut()
            .filter(move |e| e.account_type == account_type)
    }

    /// Adds `entry`; false (nothing written) when an account of its (type, name) exists (addAccountInternal's failure answer).
    pub fn add(&mut self, entry: Entry) -> bool {
        if self.get(&entry.account_type, &entry.name).is_some() {
            return false;
        }
        self.accounts.push(entry);
        self.persist();
        true
    }

    /// Removes the account; false when there was none (nothing written).
    pub fn remove(&mut self, account_type: &str, name: &str) -> bool {
        let before = self.accounts.len();
        self.accounts
            .retain(|e| !(e.account_type == account_type && e.name == name));
        let removed = self.accounts.len() != before;
        if removed {
            self.persist();
        }
        removed
    }

    /// Call after changing an entry through [`Store::get_mut`]: the new state is written.
    pub fn changed(&mut self) {
        self.persist();
    }

    /// Writes the store (state_file: temp, fsync, rename). A failed write is counted and logged; the state stands in memory.
    fn persist(&self) {
        let Some(file) = self.file.as_deref() else {
            return;
        };
        let stored = Stored {
            accounts: self.accounts.clone(),
        };
        if let Err(e) = state_file::save(file, STORE_VERSION, &stored) {
            atl_diag::refused(
                STORE_DIAG,
                "save: not written, the accounts stand in memory",
            );
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!(
                    "services: account store {} not written: {e}\n",
                    file.display()
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.to_owned(),
            account_type: "org.atl.fixture.account".to_owned(),
            password: Some("pw".to_owned()),
            ..Entry::default()
        }
    }

    #[test]
    fn add_remove_and_restart_keep_state() {
        let dir = std::env::temp_dir().join(format!("atl-account-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Store::load(Some(&dir));
        assert!(s.accounts().is_empty());
        assert!(s.add(entry("a")));
        assert!(!s.add(entry("a")), "same (type, name) is not added twice");
        s.get_mut("org.atl.fixture.account", "a")
            .expect("a")
            .visibility
            .insert("org.x".to_owned(), VISIBILITY_VISIBLE);
        s.changed();
        let again = Store::load(Some(&dir));
        let got = again.get("org.atl.fixture.account", "a").expect("kept");
        assert_eq!(got.password.as_deref(), Some("pw"));
        assert_eq!(got.visibility.get("org.x"), Some(&VISIBILITY_VISIBLE));
        let mut again = again;
        assert!(again.remove("org.atl.fixture.account", "a"));
        assert!(Store::load(Some(&dir)).accounts().is_empty());
    }
}
