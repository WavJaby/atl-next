// SPDX-License-Identifier: AGPL-3.0-or-later
//! The account store: AccountManagerService's two databases (AccountsDb.java) with AOSP's schema, through AOSP's own rusqlite (device/librusqlite).
//! `accounts_ce.db` (credential-encrypted: accounts with their password, authtokens, extras; AccountsDb.CeDatabaseHelper :200-248, version 10) is attached as `ceDb` to `accounts_de.db`
//! (device-encrypted: accounts, meta, grants, shared_accounts, debug_table, visibility; DeDatabaseHelper :525-600, version 3), as AccountsDb does, so one transaction spans both.
//! Both files lie below the services' state dir at the AOSP paths ([`atl_android_paths::accounts_ce_db_host`]); no state dir, or a database that cannot be opened: the same schema in memory (counted).
//! The methods are AccountsDb's, named alike; each returns what AccountsDb returns (an id, a count, a flag) and a failed statement is counted, never logged with a value.
//! An account's id is the CE row's autoincrement id and the DE row's `_id` (AccountManagerService.addAccountInternal :1930-1940). Grants are keyed by uid, as AOSP keys them.
//! Not kept: `debug_table` rows (AccountsDb.logRecord; the table is created), `shared_accounts` and `meta` rows (restricted users, authenticator uid map), the pre-N database migration.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

/// The counter label of the store's refusals (atl-diag `refused`).
pub const STORE_DIAG: &str = "account";

/// AccountManager.VISIBILITY_* (AccountManager.java:315-336). "Visible" is 1 and 2 (AccountManagerService.isVisible).
pub const VISIBILITY_UNDEFINED: i32 = 0;
pub const VISIBILITY_VISIBLE: i32 = 1;
pub const VISIBILITY_USER_MANAGED_VISIBLE: i32 = 2;
pub const VISIBILITY_NOT_VISIBLE: i32 = 3;
pub const VISIBILITY_USER_MANAGED_NOT_VISIBLE: i32 = 4;

/// AccountsDb.CE_DATABASE_VERSION and DE_DATABASE_VERSION (AccountsDb.java:58-59): the `user_version` of a database this store made.
const CE_VERSION: i32 = 10;
const DE_VERSION: i32 = 3;

/// The CE schema, AccountsDb.CeDatabaseHelper.onCreate (:210-248) with the `ceDb.` schema name the attached database is created under (sqlite stores the statements without it).
const CE_SCHEMA: &str = "
CREATE TABLE ceDb.accounts ( _id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, type TEXT NOT NULL, password TEXT, UNIQUE(name,type));
CREATE TABLE ceDb.authtokens (  _id INTEGER PRIMARY KEY AUTOINCREMENT,  accounts_id INTEGER NOT NULL, type TEXT NOT NULL,  authtoken TEXT,  UNIQUE (accounts_id,type));
CREATE TABLE ceDb.extras ( _id INTEGER PRIMARY KEY AUTOINCREMENT, accounts_id INTEGER, key TEXT NOT NULL, value TEXT, UNIQUE(accounts_id,key));
CREATE TRIGGER ceDb.accountsDelete DELETE ON accounts BEGIN   DELETE FROM authtokens     WHERE accounts_id=OLD._id ;   DELETE FROM extras     WHERE accounts_id=OLD._id ; END;
";

/// The DE schema, AccountsDb.DeDatabaseHelper.onCreate (:525-600).
const DE_SCHEMA: &str = "
CREATE TABLE accounts ( _id INTEGER PRIMARY KEY, name TEXT NOT NULL, type TEXT NOT NULL, previous_name TEXT, last_password_entry_time_millis_epoch INTEGER DEFAULT 0, UNIQUE(name,type));
CREATE TABLE meta ( key TEXT PRIMARY KEY NOT NULL, value TEXT);
CREATE TABLE grants (  accounts_id INTEGER NOT NULL, auth_token_type STRING NOT NULL,  uid INTEGER NOT NULL,  UNIQUE (accounts_id,auth_token_type,uid));
CREATE TABLE shared_accounts ( _id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, type TEXT NOT NULL, UNIQUE(name,type));
CREATE TRIGGER accountsDelete DELETE ON accounts BEGIN   DELETE FROM grants     WHERE accounts_id=OLD._id ; END;
CREATE TABLE debug_table ( _id INTEGER,action_type TEXT NOT NULL, time DATETIME,caller_uid INTEGER NOT NULL,table_name TEXT NOT NULL,primary_key INTEGER PRIMARY KEY);
CREATE INDEX timestamp_index ON debug_table (time);
CREATE TABLE visibility ( accounts_id INTEGER NOT NULL, _package TEXT NOT NULL, value INTEGER, PRIMARY KEY(accounts_id,_package));
CREATE TRIGGER accountsDeleteVisibility DELETE ON accounts BEGIN   DELETE FROM visibility     WHERE accounts_id=OLD._id ; END;
";

/// One DE account row: its id, name and type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub id: i64,
    pub name: String,
    pub account_type: String,
}

/// An authtoken row `findAuthtokenForAllAccounts` found: its id, the account's name and the token type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRow {
    pub id: i64,
    pub name: String,
    pub token_type: String,
}

/// The two databases of user 0.
pub struct Store {
    conn: Connection,
}

/// Counts a failed statement under `what` (a fixed text: sqlite's message can name a column, never a value) and gives None.
fn failed<T>(what: &'static str, result: rusqlite::Result<T>) -> Option<T> {
    match result {
        Ok(v) => Some(v),
        Err(e) => {
            atl_diag::refused(STORE_DIAG, what);
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!("services: account store: {what}: {e}\n"),
            );
            None
        }
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Store {
    /// The store of `user` below `system_dir` (None: in memory). A database that cannot be opened or created leaves the accounts in memory only, counted.
    pub fn open(system_dir: Option<&Path>, user: u32) -> Store {
        if let Some(dir) = system_dir {
            let de = atl_android_paths::accounts_de_db_host(dir, user);
            let ce = atl_android_paths::accounts_ce_db_host(dir, user);
            match Store::open_files(&de, &ce) {
                Ok(store) => return store,
                Err(e) => {
                    atl_diag::refused(STORE_DIAG, "open: accounts stand in memory");
                    let _ = std::io::Write::write_fmt(
                        &mut std::io::stderr(),
                        format_args!(
                            "services: account store {} not opened, accounts stand in memory: {e}\n",
                            de.display()
                        ),
                    );
                }
            }
        }
        Store::memory()
    }

    fn memory() -> Store {
        let conn = Connection::open_in_memory().expect("an in-memory sqlite database opens");
        Store::attach(conn, ":memory:").expect("the account schema is valid")
    }

    fn open_files(de: &Path, ce: &Path) -> Result<Store, String> {
        for file in [de, ce] {
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
        }
        let conn = Connection::open(de).map_err(|e| e.to_string())?;
        let ce = ce.to_str().ok_or("path is not UTF-8")?;
        Store::attach(conn, ce).map_err(|e| e.to_string())
    }

    /// `conn` is the DE database; `ce` the CE database's path, attached as `ceDb`. A database with no `user_version` is new: its schema is created.
    fn attach(conn: Connection, ce: &str) -> rusqlite::Result<Store> {
        conn.execute("ATTACH DATABASE ?1 AS ceDb", [ce])?;
        for (schema, expected, create) in [
            ("", DE_VERSION, DE_SCHEMA),
            ("ceDb.", CE_VERSION, CE_SCHEMA),
        ] {
            let found: i32 =
                conn.query_row(&format!("PRAGMA {schema}user_version"), [], |r| r.get(0))?;
            if found == 0 {
                conn.execute_batch(&format!(
                    "BEGIN;{create}PRAGMA {schema}user_version={expected};COMMIT;"
                ))?;
            } else if found != expected {
                atl_diag::refused(STORE_DIAG, "open: schema version differs from AOSP's");
            }
        }
        Ok(Store { conn })
    }

    /// AccountsDb's beginTransaction ... setTransactionSuccessful ... endTransaction: `f` runs between; `Some` commits, `None` rolls back.
    pub fn atomically<T>(&self, f: impl FnOnce(&Store) -> Option<T>) -> Option<T> {
        failed("begin", self.conn.execute_batch("BEGIN"))?;
        match f(self) {
            Some(v) => failed("commit", self.conn.execute_batch("COMMIT")).map(|()| v),
            None => {
                let _ = self.conn.execute_batch("ROLLBACK");
                None
            }
        }
    }

    fn rows<T, P: rusqlite::Params>(
        &self,
        sql: &str,
        params: P,
        map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<Vec<T>> {
        self.conn.prepare(sql)?.query_map(params, map)?.collect()
    }

    /// findDeAccountId: the account's id in the DE table.
    pub fn find_de_account_id(&self, name: &str, account_type: &str) -> Option<i64> {
        failed(
            "find_de_account_id",
            self.conn
                .query_row(
                    "SELECT _id FROM accounts WHERE name=?1 AND type=?2",
                    params![name, account_type],
                    |r| r.get(0),
                )
                .optional(),
        )
        .flatten()
    }

    /// findCeAccountId.
    pub fn find_ce_account_id(&self, name: &str, account_type: &str) -> Option<i64> {
        failed(
            "find_ce_account_id",
            self.conn
                .query_row(
                    "SELECT _id FROM ceDb.accounts WHERE name=?1 AND type=?2",
                    params![name, account_type],
                    |r| r.get(0),
                )
                .optional(),
        )
        .flatten()
    }

    /// findAllDeAccounts: every account, by id.
    pub fn find_all_de_accounts(&self) -> Vec<AccountRow> {
        failed(
            "find_all_de_accounts",
            self.rows(
                "SELECT _id, type, name FROM accounts ORDER BY _id",
                [],
                |r| {
                    Ok(AccountRow {
                        id: r.get(0)?,
                        account_type: r.get(1)?,
                        name: r.get(2)?,
                    })
                },
            ),
        )
        .unwrap_or_default()
    }

    /// insertCeAccount: the new id, None when the insert failed (the (name, type) pair exists).
    pub fn insert_ce_account(
        &self,
        name: &str,
        account_type: &str,
        password: Option<&str>,
    ) -> Option<i64> {
        failed(
            "insert_ce_account",
            self.conn.execute(
                "INSERT INTO ceDb.accounts (name, type, password) VALUES (?1, ?2, ?3)",
                params![name, account_type, password],
            ),
        )?;
        Some(self.conn.last_insert_rowid())
    }

    /// insertDeAccount: the DE row with the CE row's id and the time of the add.
    pub fn insert_de_account(&self, id: i64, name: &str, account_type: &str) -> bool {
        failed(
            "insert_de_account",
            self.conn.execute(
                "INSERT INTO accounts (_id, name, type, last_password_entry_time_millis_epoch) VALUES (?1, ?2, ?3, ?4)",
                params![id, name, account_type, now_millis()],
            ),
        )
        .is_some()
    }

    /// deleteDeAccount: the triggers drop the account's grants and visibility.
    pub fn delete_de_account(&self, id: i64) -> bool {
        failed(
            "delete_de_account",
            self.conn.execute("DELETE FROM accounts WHERE _id=?1", [id]),
        )
        .is_some_and(|n| n > 0)
    }

    /// deleteCeAccount: the triggers drop the account's authtokens and extras.
    pub fn delete_ce_account(&self, id: i64) -> bool {
        failed(
            "delete_ce_account",
            self.conn
                .execute("DELETE FROM ceDb.accounts WHERE _id=?1", [id]),
        )
        .is_some_and(|n| n > 0)
    }

    /// findAccountPasswordByNameAndType.
    pub fn password(&self, name: &str, account_type: &str) -> Option<String> {
        failed(
            "password",
            self.conn
                .query_row(
                    "SELECT password FROM ceDb.accounts WHERE name=?1 AND type=?2",
                    params![name, account_type],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional(),
        )
        .flatten()
        .flatten()
    }

    /// updateCeAccountPassword.
    pub fn update_ce_account_password(&self, id: i64, password: Option<&str>) -> bool {
        failed(
            "update_ce_account_password",
            self.conn.execute(
                "UPDATE ceDb.accounts SET password=?1 WHERE _id=?2",
                params![password, id],
            ),
        )
        .is_some_and(|n| n > 0)
    }

    /// The token of (name, type) for `token_type` (findAuthTokensByAccount's entry).
    pub fn auth_token(&self, name: &str, account_type: &str, token_type: &str) -> Option<String> {
        failed(
            "auth_token",
            self.conn
                .query_row(
                    "SELECT authtoken FROM ceDb.authtokens WHERE accounts_id=(SELECT _id FROM ceDb.accounts WHERE name=?1 AND type=?2) AND type=?3",
                    params![name, account_type, token_type],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional(),
        )
        .flatten()
        .flatten()
    }

    /// deleteAuthtokensByAccountIdAndType.
    pub fn delete_authtokens_by_account_id_and_type(&self, id: i64, token_type: &str) -> bool {
        failed(
            "delete_authtokens_by_account_id_and_type",
            self.conn.execute(
                "DELETE FROM ceDb.authtokens WHERE accounts_id=?1 AND type=?2",
                params![id, token_type],
            ),
        )
        .is_some_and(|n| n > 0)
    }

    /// deleteAuthTokensByAccountId.
    pub fn delete_auth_tokens_by_account_id(&self, id: i64) -> bool {
        failed(
            "delete_auth_tokens_by_account_id",
            self.conn
                .execute("DELETE FROM ceDb.authtokens WHERE accounts_id=?1", [id]),
        )
        .is_some_and(|n| n > 0)
    }

    /// insertAuthToken.
    pub fn insert_auth_token(&self, id: i64, token_type: &str, token: Option<&str>) -> bool {
        failed(
            "insert_auth_token",
            self.conn.execute(
                "INSERT INTO ceDb.authtokens (accounts_id, type, authtoken) VALUES (?1, ?2, ?3)",
                params![id, token_type, token],
            ),
        )
        .is_some()
    }

    /// findAuthtokenForAllAccounts: the tokens of accounts of `account_type` that equal `token`.
    pub fn find_authtoken_for_all_accounts(
        &self,
        account_type: &str,
        token: &str,
    ) -> Vec<TokenRow> {
        failed(
            "find_authtoken_for_all_accounts",
            self.rows(
                "SELECT ceDb.authtokens._id, ceDb.accounts.name, ceDb.authtokens.type FROM ceDb.accounts JOIN ceDb.authtokens ON ceDb.accounts._id = ceDb.authtokens.accounts_id WHERE ceDb.authtokens.authtoken = ?1 AND ceDb.accounts.type = ?2",
                params![token, account_type],
                |r| {
                    Ok(TokenRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        token_type: r.get(2)?,
                    })
                },
            ),
        )
        .unwrap_or_default()
    }

    /// deleteAuthToken.
    pub fn delete_auth_token(&self, token_id: i64) -> bool {
        failed(
            "delete_auth_token",
            self.conn
                .execute("DELETE FROM ceDb.authtokens WHERE _id=?1", [token_id]),
        )
        .is_some_and(|n| n > 0)
    }

    /// findExtrasIdByAccountId.
    pub fn find_extras_id_by_account_id(&self, id: i64, key: &str) -> Option<i64> {
        failed(
            "find_extras_id_by_account_id",
            self.conn
                .query_row(
                    "SELECT _id FROM ceDb.extras WHERE accounts_id=?1 AND key=?2",
                    params![id, key],
                    |r| r.get(0),
                )
                .optional(),
        )
        .flatten()
    }

    /// insertExtra: a null value stays NULL.
    pub fn insert_extra(&self, id: i64, key: &str, value: Option<&str>) -> bool {
        failed(
            "insert_extra",
            self.conn.execute(
                "INSERT INTO ceDb.extras (key, accounts_id, value) VALUES (?1, ?2, ?3)",
                params![key, id, value],
            ),
        )
        .is_some()
    }

    /// updateExtra: exactly one row changed.
    pub fn update_extra(&self, extras_id: i64, value: Option<&str>) -> bool {
        failed(
            "update_extra",
            self.conn.execute(
                "UPDATE ceDb.extras SET value=?1 WHERE _id=?2",
                params![value, extras_id],
            ),
        )
        .is_some_and(|n| n == 1)
    }

    /// The user-data value of (name, type) for `key` (findUserExtrasForAccount's entry).
    pub fn user_data(&self, name: &str, account_type: &str, key: &str) -> Option<String> {
        failed(
            "user_data",
            self.conn
                .query_row(
                    "SELECT value FROM ceDb.extras WHERE accounts_id=(SELECT _id FROM ceDb.accounts WHERE name=?1 AND type=?2) AND key=?3",
                    params![name, account_type, key],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional(),
        )
        .flatten()
        .flatten()
    }

    /// insertGrant: false when the grant exists (UNIQUE).
    pub fn insert_grant(&self, id: i64, token_type: &str, uid: u32) -> bool {
        self.conn
            .execute(
                "INSERT INTO grants (accounts_id, auth_token_type, uid) VALUES (?1, ?2, ?3)",
                params![id, token_type, i64::from(uid)],
            )
            .is_ok()
    }

    /// deleteGrantsByAccountIdAuthTokenTypeAndUid.
    pub fn delete_grants_by_account_id_auth_token_type_and_uid(
        &self,
        id: i64,
        token_type: &str,
        uid: u32,
    ) -> bool {
        failed(
            "delete_grants",
            self.conn.execute(
                "DELETE FROM grants WHERE accounts_id=?1 AND auth_token_type=?2 AND uid=?3",
                params![id, token_type, i64::from(uid)],
            ),
        )
        .is_some_and(|n| n > 0)
    }

    /// deleteGrantsByUid.
    pub fn delete_grants_by_uid(&self, uid: u32) -> bool {
        failed(
            "delete_grants_by_uid",
            self.conn
                .execute("DELETE FROM grants WHERE uid=?1", [i64::from(uid)]),
        )
        .is_some_and(|n| n > 0)
    }

    /// findAllUidGrants: the uids that hold a grant.
    pub fn find_all_uid_grants(&self) -> Vec<u32> {
        failed(
            "find_all_uid_grants",
            self.rows("SELECT DISTINCT uid FROM grants", [], |r| {
                r.get::<_, i64>(0)
            }),
        )
        .unwrap_or_default()
        .into_iter()
        .filter_map(|u| u32::try_from(u).ok())
        .collect()
    }

    /// findMatchingGrantsCount (token type given) or findMatchingGrantsCountAnyToken (None).
    pub fn matching_grants_count(
        &self,
        uid: u32,
        token_type: Option<&str>,
        name: &str,
        account_type: &str,
    ) -> i64 {
        let uid = i64::from(uid);
        let count = match token_type {
            Some(t) => self.conn.query_row(
                "SELECT COUNT(*) FROM grants, accounts WHERE accounts_id=_id AND uid=?1 AND auth_token_type=?2 AND name=?3 AND type=?4",
                params![uid, t, name, account_type],
                |r| r.get(0),
            ),
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM grants, accounts WHERE accounts_id=_id AND uid=?1 AND name=?2 AND type=?3",
                params![uid, name, account_type],
                |r| r.get(0),
            ),
        };
        failed("matching_grants_count", count).unwrap_or(0)
    }

    /// setAccountVisibility (AccountsDb): the value for (account id, package), replacing one.
    pub fn set_account_visibility(&self, id: i64, package: &str, visibility: i32) -> bool {
        failed(
            "set_account_visibility",
            self.conn.execute(
                "INSERT OR REPLACE INTO visibility (accounts_id, _package, value) VALUES (?1, ?2, ?3)",
                params![id, package, visibility],
            ),
        )
        .is_some()
    }

    /// findAccountVisibility: the stored value, None when none is stored.
    pub fn find_account_visibility(&self, id: i64, package: &str) -> Option<i32> {
        failed(
            "find_account_visibility",
            self.conn
                .query_row(
                    "SELECT value FROM visibility WHERE accounts_id=?1 AND _package=?2",
                    params![id, package],
                    |r| r.get(0),
                )
                .optional(),
        )
        .flatten()
    }

    /// findAllVisibilityValuesForAccount: package -> stored value.
    pub fn find_all_visibility_values_for_account(
        &self,
        name: &str,
        account_type: &str,
    ) -> Vec<(String, i32)> {
        failed(
            "find_all_visibility_values_for_account",
            self.rows(
                "SELECT _package, value FROM visibility WHERE accounts_id=(SELECT _id FROM accounts WHERE name=?1 AND type=?2) ORDER BY _package",
                params![name, account_type],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ),
        )
        .unwrap_or_default()
    }

    /// deleteAccountVisibilityForPackage.
    pub fn delete_account_visibility_for_package(&self, package: &str) -> bool {
        failed(
            "delete_account_visibility_for_package",
            self.conn
                .execute("DELETE FROM visibility WHERE _package=?1", [package]),
        )
        .is_some_and(|n| n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: &str = "org.atl.fixture.account";

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("atl-account-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// An account added the way addAccountInternal does: CE row, then DE row with its id.
    fn add(s: &Store, name: &str) -> i64 {
        let id = s.insert_ce_account(name, KIND, Some("pw")).expect("ce row");
        assert!(s.insert_de_account(id, name, KIND));
        id
    }

    #[test]
    fn schema_is_aosps_and_versions_are_set() {
        let s = Store::memory();
        let tables = |schema: &str| -> Vec<String> {
            s.rows(
                &format!("SELECT name FROM {schema}sqlite_master WHERE type IN ('table','trigger') AND name NOT LIKE 'sqlite_%' ORDER BY name"),
                [],
                |r| r.get(0),
            )
            .expect("master")
        };
        assert_eq!(
            tables("ceDb."),
            ["accounts", "accountsDelete", "authtokens", "extras"]
        );
        assert_eq!(
            tables(""),
            [
                "accounts",
                "accountsDelete",
                "accountsDeleteVisibility",
                "debug_table",
                "grants",
                "meta",
                "shared_accounts",
                "visibility"
            ]
        );
        let v = |schema: &str| -> i32 {
            s.conn
                .query_row(&format!("PRAGMA {schema}user_version"), [], |r| r.get(0))
                .expect("version")
        };
        assert_eq!((v("ceDb."), v("")), (10, 3));
    }

    #[test]
    fn add_find_and_unique() {
        let s = Store::memory();
        let id = add(&s, "a");
        assert_eq!(s.find_ce_account_id("a", KIND), Some(id));
        assert_eq!(s.find_de_account_id("a", KIND), Some(id));
        assert_eq!(s.find_de_account_id("b", KIND), None);
        assert!(
            s.insert_ce_account("a", KIND, None).is_none(),
            "(name, type) is unique"
        );
        let second = add(&s, "b");
        assert!(second > id);
        let all = s.find_all_de_accounts();
        assert_eq!(
            all.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn deleting_the_rows_cascades_through_the_triggers() {
        let s = Store::memory();
        let id = add(&s, "a");
        assert!(s.insert_auth_token(id, "t", Some("tok")));
        assert!(s.insert_extra(id, "k", Some("v")));
        assert!(s.insert_grant(id, "t", 10_050));
        assert!(!s.insert_grant(id, "t", 10_050), "a grant is unique");
        assert!(s.set_account_visibility(id, "org.x", VISIBILITY_VISIBLE));
        assert_eq!(s.auth_token("a", KIND, "t").as_deref(), Some("tok"));
        assert_eq!(s.user_data("a", KIND, "k").as_deref(), Some("v"));
        assert_eq!(s.matching_grants_count(10_050, Some("t"), "a", KIND), 1);
        assert_eq!(s.matching_grants_count(10_050, None, "a", KIND), 1);
        assert_eq!(s.matching_grants_count(10_051, None, "a", KIND), 0);
        assert!(s.delete_de_account(id));
        assert!(s.delete_ce_account(id));
        assert_eq!(s.auth_token("a", KIND, "t"), None);
        assert_eq!(s.user_data("a", KIND, "k"), None);
        assert!(s.find_all_uid_grants().is_empty());
        assert_eq!(s.find_account_visibility(id, "org.x"), None);
        assert_eq!(s.password("a", KIND), None);
    }

    #[test]
    fn password_tokens_extras_and_visibility_rows() {
        let s = Store::memory();
        let id = add(&s, "a");
        assert_eq!(s.password("a", KIND).as_deref(), Some("pw"));
        assert!(s.update_ce_account_password(id, None));
        assert_eq!(s.password("a", KIND), None);
        // saveAuthTokenToDatabase: the old token of the type goes, the new one is inserted
        assert!(s.insert_auth_token(id, "t", Some("one")));
        s.delete_authtokens_by_account_id_and_type(id, "t");
        assert!(s.insert_auth_token(id, "t", Some("two")));
        assert_eq!(s.auth_token("a", KIND, "t").as_deref(), Some("two"));
        let found = s.find_authtoken_for_all_accounts(KIND, "two");
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].name.as_str(), found[0].token_type.as_str()),
            ("a", "t")
        );
        assert!(s.delete_auth_token(found[0].id));
        assert_eq!(s.auth_token("a", KIND, "t"), None);
        // an extra with no value stays NULL; update changes one row
        assert!(s.insert_extra(id, "k", None));
        assert_eq!(s.user_data("a", KIND, "k"), None);
        let extras = s.find_extras_id_by_account_id(id, "k").expect("extras id");
        assert!(s.update_extra(extras, Some("v")));
        assert_eq!(s.user_data("a", KIND, "k").as_deref(), Some("v"));
        assert!(
            !s.insert_extra(id, "k", Some("again")),
            "(account, key) is unique"
        );
        // visibility replaces
        assert!(s.set_account_visibility(id, "org.x", VISIBILITY_NOT_VISIBLE));
        assert!(s.set_account_visibility(id, "org.x", VISIBILITY_VISIBLE));
        assert_eq!(
            s.find_account_visibility(id, "org.x"),
            Some(VISIBILITY_VISIBLE)
        );
        assert!(s.set_account_visibility(id, "org.y", VISIBILITY_USER_MANAGED_VISIBLE));
        assert_eq!(
            s.find_all_visibility_values_for_account("a", KIND),
            [("org.x".to_owned(), 1), ("org.y".to_owned(), 2)]
        );
        assert!(s.delete_account_visibility_for_package("org.x"));
        assert_eq!(s.find_account_visibility(id, "org.x"), None);
    }

    #[test]
    fn a_rolled_back_transaction_leaves_nothing() {
        let s = Store::memory();
        let r: Option<()> = s.atomically(|s| {
            add(s, "a");
            None
        });
        assert!(r.is_none());
        assert_eq!(s.find_de_account_id("a", KIND), None);
        assert!(s.atomically(|s| Some(add(s, "a"))).is_some());
        assert!(s.find_de_account_id("a", KIND).is_some());
    }

    #[test]
    fn the_files_keep_the_accounts_across_a_restart() {
        let dir = scratch("restart");
        {
            let s = Store::open(Some(&dir), 0);
            let id = add(&s, "a");
            assert!(s.set_account_visibility(id, "org.x", VISIBILITY_VISIBLE));
            assert!(s.insert_auth_token(id, "t", Some("tok")));
        }
        assert!(
            atl_android_paths::accounts_ce_db_host(&dir, 0).ends_with("system_ce/0/accounts_ce.db")
        );
        assert!(
            atl_android_paths::accounts_de_db_host(&dir, 0).ends_with("system_de/0/accounts_de.db")
        );
        let again = Store::open(Some(&dir), 0);
        let id = again.find_de_account_id("a", KIND).expect("kept");
        assert_eq!(again.password("a", KIND).as_deref(), Some("pw"));
        assert_eq!(
            again.find_account_visibility(id, "org.x"),
            Some(VISIBILITY_VISIBLE)
        );
        assert_eq!(again.auth_token("a", KIND, "t").as_deref(), Some("tok"));
        assert!(again.delete_de_account(id) && again.delete_ce_account(id));
        drop(again);
        assert!(Store::open(Some(&dir), 0).find_all_de_accounts().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
