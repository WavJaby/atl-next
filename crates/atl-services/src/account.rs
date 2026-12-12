// SPDX-License-Identifier: MIT
//! The `account` service (Context.ACCOUNT_SERVICE, services/core/java/com/android/server/accounts/AccountManagerService.java): AccountManager's fetcher is getServiceOrThrow
//! (SystemServiceRegistry.java:349-356), so without it getSystemService(AccountManager.class) is null (LINE's SplashActivity getAccountsByType NPE). SystemServer starts it on every device (:1619).
//! The store is [`crate::account_store`] (accounts, passwords, user data, auth tokens, visibility), one file in the services state dir, written on every change.
//! - getAccountsAsUser (:4584) / getAccountsByTypeForPackage (:4782): the accounts the caller may see ([`AccountService::visible`]: system uid, a stored visibility, the authenticator's
//!   own signer, GET_ACCOUNTS_PRIVILEGED). getAccountsForPackage (:4769): system uid only.
//! - getAuthenticatorTypes (:1685-1727): the authenticators the caller may see (`Packages::visible`); descriptions are the installer's reads (installed.rs `Authenticator`).
//! - Managed types (getTypesForCaller :5975-5995): an authenticator of the type in a package signed like the caller (`managed`; signer match, rotation not modelled). Writes and secret
//!   reads of an unmanaged type throw AOSP's SecurityException; of a managed one they act on the store.
//! - addAccountExplicitly (:495-524), removeAccountExplicitly, setPassword/clearPassword, setUserData, set/peekAuthToken, invalidateAuthToken, setAccountVisibility (:798) and
//!   getAccountVisibility (:627) follow that rule. Broadcasts: LOGIN_ACCOUNTS_CHANGED to registered receivers when the store changed (:233-235, registered-only flags not modelled:
//!   every registered receiver), ACTION_VISIBLE_ACCOUNTS_CHANGED to the packages registered for the type (:1028-1035, REGISTERED_ONLY).
//! - register/unregisterAccountListener (:940-1010): checkPackage, then per (type, package) counts; unregistering one never registered -> IllegalArgumentException.
//!
//! Sessions ([`crate::account_session`]): getAuthToken, addAccount, hasFeatures, getAccountsByFeatures (per-account hasFeatures); updateAppPermission writes the grants the
//! getAuthToken grant check reads. Not modelled: removeAccount, confirmCredentials, updateCredentials, startAddAccountSession and the rest (UNKNOWN_TRANSACTION, counted); the Map codec (addAccountExplicitlyWithVisibility,
//! getAccountsAndVisibilityForPackage: UNKNOWN_TRANSACTION); pre-O GET_ACCOUNTS visibility (no target SDK read here).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::accounts::IAccountManager::{BnAccountManager, IAccountManager};
use atl_aidl::aidl::android::accounts::IAccountManagerResponse::IAccountManagerResponse;
use atl_parcelables::android::accounts::{Account, AuthenticatorDescription};
use atl_parcelables::android::content::ComponentName;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::content::Intent::Intent;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::account_session::{self, Call, Done, ERROR_INVALID_RESPONSE, Reply, Sessions, Target};
use crate::account_store::{
    Entry, Store, VISIBILITY_NOT_VISIBLE, VISIBILITY_UNDEFINED,
    VISIBILITY_USER_MANAGED_NOT_VISIBLE, VISIBILITY_USER_MANAGED_VISIBLE, VISIBILITY_VISIBLE,
};
use crate::activity::ActivityManager;
use crate::package::same_signers;
use crate::packages::{PackageTable, Permissions};

/// The name the answers are counted under (`atl_diag::answered`, the app gate's SERVICE_CALLS).
const ACCOUNT_MANAGER: &str = "IAccountManager";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
const GET_ACCOUNTS_PRIVILEGED: &str = "android.permission.GET_ACCOUNTS_PRIVILEGED";
/// AccountManager.LOGIN_ACCOUNTS_CHANGED_ACTION (AccountManager.java:462) and ACTION_VISIBLE_ACCOUNTS_CHANGED (:487).
const LOGIN_ACCOUNTS_CHANGED: &str = "android.accounts.LOGIN_ACCOUNTS_CHANGED";
const ACTION_VISIBLE_ACCOUNTS_CHANGED: &str = "android.accounts.action.VISIBLE_ACCOUNTS_CHANGED";
/// AccountManager's KEY_* names (AccountManager.java:216-232) and the framework's grant activity (AccountManagerService :3364).
const KEY_ACCOUNT_NAME: &str = "authAccount";
const KEY_ACCOUNT_TYPE: &str = "accountType";
const KEY_AUTHTOKEN: &str = "authtoken";
const KEY_ACCOUNTS: &str = "accounts";
const KEY_BOOLEAN_RESULT: &str = "booleanResult";
const KEY_INTENT: &str = "intent";
/// AccountManager.KEY_CALLER_UID and KEY_CALLER_PID (AccountManager.java:245, :250): the identity of the client, which the service puts into the options the authenticator gets.
const KEY_CALLER_UID: &str = "callerUid";
const KEY_CALLER_PID: &str = "callerPid";
/// AccountManager.KEY_AUTH_TOKEN_LABEL (AccountManager.java:238).
const KEY_AUTH_TOKEN_LABEL: &str = "authTokenLabelKey";
/// Intent.FLAG_ACTIVITY_NEW_TASK.
const FLAG_ACTIVITY_NEW_TASK: i32 = 0x1000_0000;
const ACCOUNT_CLASS: &str = "android.accounts.Account";
const GRANT_ACTIVITY: &str = "android.accounts.GrantCredentialsPermissionActivity";
/// AccountManager.ERROR_CODE_BAD_ARGUMENTS (AccountManager.java:183).
const ERROR_BAD_ARGUMENTS: i32 = 7;

/// One package's registration for an account type (UserAccounts.mReceiversForType): its uid (the broadcast's target) and how many times it registered.
#[derive(Debug, Clone, Copy)]
struct Listener {
    uid: u32,
    count: u32,
}

struct AccountService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
    /// account type (None = any) -> package -> registration.
    listeners: Mutex<HashMap<Option<String>, HashMap<String, Listener>>>,
    /// shared with the sessions' done callbacks (a token cached when an authenticator answers)
    store: Arc<Mutex<Store>>,
    sessions: Arc<Sessions>,
}

impl Interface for AccountService {}

fn security(message: String) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

fn illegal_argument(message: &str) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_ARGUMENT, Some(message))
}

fn null_pointer(message: &str) -> Status {
    Status::new_exception_str(ExceptionCode::NULL_POINTER, Some(message))
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The string entries of an extras Bundle: AccountManagerService.addAccountInternal keeps each String extra as user data.
fn string_extras(extras: Option<&Bundle>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (key, value) in extras
        .map(|b| b.entries().unwrap_or_default())
        .unwrap_or_default()
    {
        if let Value::String(Some(text)) = value {
            out.insert(key, text);
        }
    }
    out
}

impl AccountService {
    /// mAppOpsManager.checkPackage(uid, package).
    fn check_package(&self, uid: u32, package: Option<&str>) -> binder::Result<()> {
        self.packages.snapshot().check_package(uid, package)
    }

    /// `userId != UserHandle.getCallingUserId() && callingUid != SYSTEM_UID && !INTERACT_ACROSS_USERS_FULL` (isCrossUser :1729-1735 and the inline copies).
    fn cross_user(&self, uid: u32, user_id: i32) -> bool {
        i64::from(user_id) != i64::from(permission::user_id(uid))
            && uid != permission::SYSTEM_UID
            && !self
                .permissions
                .holds(uid, &[INTERACT_ACROSS_USERS_FULL], false)
    }

    /// isAccountManagedByCaller (:5958-5964): an authenticator of this type is in a package signed like the caller's app (getTypesForCaller, isOtherwisePermitted false).
    fn managed(&self, uid: u32, account_type: &str) -> bool {
        let packages = self.packages.snapshot();
        packages.by_app_id(permission::app_id(uid)).any(|caller| {
            packages.all().iter().any(|p| {
                same_signers(
                    caller.info.signing_info.as_ref(),
                    p.info.signing_info.as_ref(),
                ) && p
                    .authenticators
                    .iter()
                    .any(|a| a.description.r#type.as_deref() == Some(account_type))
            })
        })
    }

    /// `isAccountManagedByCaller || system uid` (the guard of setAccountVisibility :798-810 and getAccountVisibility :630-641).
    fn managed_or_system(&self, uid: u32, account_type: &str) -> bool {
        permission::app_id(uid) == permission::SYSTEM_UID || self.managed(uid, account_type)
    }

    /// resolveAccountVisibility (:701-760) for an account and the package the call comes from: system uid sees everything; a stored visibility decides; an authenticator of the
    /// type's signer sees it; GET_ACCOUNTS_PRIVILEGED sees it; otherwise not (no pre-O GET_ACCOUNTS rule: see the module doc).
    fn visible(&self, uid: u32, package: &str, entry: &Entry) -> bool {
        if permission::app_id(uid) == permission::SYSTEM_UID {
            return true;
        }
        match entry
            .visibility
            .get(package)
            .copied()
            .unwrap_or(VISIBILITY_UNDEFINED)
        {
            VISIBILITY_VISIBLE | VISIBILITY_USER_MANAGED_VISIBLE => return true,
            VISIBILITY_NOT_VISIBLE | VISIBILITY_USER_MANAGED_NOT_VISIBLE => return false,
            _ => {}
        }
        self.managed(uid, &entry.account_type)
            || self
                .permissions
                .holds(uid, &[GET_ACCOUNTS_PRIVILEGED], false)
    }

    /// The accounts of `account_type` (None: any) the caller in `uid`, as `package`, may see, in store order.
    fn visible_accounts(
        &self,
        uid: u32,
        package: &str,
        account_type: Option<&str>,
    ) -> Vec<Option<Account>> {
        locked(&self.store)
            .accounts()
            .iter()
            .filter(|e| account_type.is_none_or(|t| e.account_type == t))
            .filter(|e| self.visible(uid, package, e))
            .map(|e| {
                Some(Account {
                    name: e.name.clone(),
                    r#type: e.account_type.clone(),
                    access_id: None,
                })
            })
            .collect()
    }

    /// Runs `f` on the account (type, name) under the store lock and writes the store when `f` says it changed. None when the account does not exist.
    fn with_account<T>(
        &self,
        account: &Account,
        f: impl FnOnce(&mut Entry) -> (T, bool),
    ) -> Option<T> {
        let mut store = locked(&self.store);
        let entry = store.get_mut(&account.r#type, &account.name)?;
        let (out, changed) = f(entry);
        if changed {
            store.changed();
        }
        Some(out)
    }

    /// The authenticator of `account_type` a session binds: its package and service class, with its description (installed.rs `Authenticator`).
    fn authenticator(&self, account_type: &str) -> Option<(Target, AuthenticatorDescription)> {
        let packages = self.packages.snapshot();
        packages.all().iter().find_map(|p| {
            p.authenticators
                .iter()
                .find(|a| a.description.r#type.as_deref() == Some(account_type))
                .map(|a| {
                    (
                        Target {
                            package: p.info.package_name.clone().unwrap_or_default(),
                            class: a.service.clone(),
                        },
                        a.description.clone(),
                    )
                })
        })
    }

    /// The package the caller's app is (a grant is keyed by package name: uids are reassigned across installs).
    fn package_of(&self, uid: u32) -> Option<String> {
        self.packages
            .snapshot()
            .by_app_id(permission::app_id(uid))
            .next()
            .and_then(|p| p.info.package_name.clone())
    }

    /// permissionIsGranted (:5838-5875): the system, an authenticator signed like the caller, or a grant the user gave the caller's package for the token type.
    /// Not modelled: the privileged-app check (no platform flag read here).
    fn permission_granted(&self, uid: u32, account: &Account, token_type: &str) -> bool {
        if permission::app_id(uid) == permission::SYSTEM_UID || self.managed(uid, &account.r#type) {
            return true;
        }
        let Some(package) = self.package_of(uid) else {
            return false;
        };
        locked(&self.store)
            .get(&account.r#type, &account.name)
            .is_some_and(|e| {
                e.grants
                    .get(token_type)
                    .is_some_and(|packages| packages.contains(&package))
            })
    }

    /// The broadcasts of a store change for `account_type`: LOGIN_ACCOUNTS_CHANGED to the registered receivers, ACTION_VISIBLE_ACCOUNTS_CHANGED to each package registered for
    /// the type (or any type), which then queries its accounts again. Sent after the lock is released.
    fn notify_changed(&self, account_type: &str) {
        let login = Intent {
            action: Some(LOGIN_ACCOUNTS_CHANGED.to_owned()),
            ..Intent::default()
        };
        self.activity.broadcast_registered(&login, None);
        let uids: BTreeSet<u32> = locked(&self.listeners)
            .iter()
            .filter(|(t, _)| t.as_deref().is_none_or(|t| t == account_type))
            .flat_map(|(_, packages)| packages.values().map(|l| l.uid))
            .collect();
        for uid in uids {
            let visible = Intent {
                action: Some(ACTION_VISIBLE_ACCOUNTS_CHANGED.to_owned()),
                ..Intent::default()
            };
            self.activity.broadcast_registered(&visible, Some(uid));
        }
    }
}

impl IAccountManager for AccountService {
    fn r#getAccountsAsUser(
        &self,
        account_type: Option<&str>,
        user_id: i32,
        op_package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<Account>>>> {
        let uid = ThreadState::get_calling_uid();
        self.check_package(uid, op_package_name)?;
        if self.cross_user(uid, user_id) {
            return Err(security(format!(
                "User {} trying to get account for {user_id}",
                permission::user_id(uid)
            )));
        }
        let package = op_package_name.unwrap_or_default();
        let accounts = self.visible_accounts(uid, package, account_type);
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsAsUser");
        Ok(Some(accounts))
    }

    fn r#getAccountsByTypeForPackage(
        &self,
        account_type: Option<&str>,
        package_name: Option<&str>,
        op_package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<Account>>>> {
        let uid = ThreadState::get_calling_uid();
        self.check_package(uid, op_package_name)?;
        let packages = self.packages.snapshot();
        let Some(target) = package_name.and_then(|p| packages.by_name(p)) else {
            atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByTypeForPackage (no package)");
            return Ok(Some(Vec::new()));
        };
        // an unmanaged type shows nothing to a non-system caller (:4782-4795)
        if permission::app_id(uid) != permission::SYSTEM_UID
            && account_type.is_some_and(|t| !self.managed(uid, t))
        {
            atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByTypeForPackage (not managed)");
            return Ok(Some(Vec::new()));
        }
        let name = target.name().to_owned();
        let accounts = self.visible_accounts(target.uid, &name, account_type);
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByTypeForPackage");
        Ok(Some(accounts))
    }

    fn r#getAccountsForPackage(
        &self,
        package_name: Option<&str>,
        uid: i32,
        _op_package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<Account>>>> {
        let caller = ThreadState::get_calling_uid();
        if permission::app_id(caller) != permission::SYSTEM_UID {
            return Err(security(format!(
                "getAccountsForPackage() called from unauthorized uid {caller} with uid={uid}"
            )));
        }
        let uid = u32::try_from(uid).unwrap_or(0);
        let accounts = self.visible_accounts(uid, package_name.unwrap_or_default(), None);
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsForPackage");
        Ok(Some(accounts))
    }

    fn r#getAuthenticatorTypes(
        &self,
        user_id: i32,
    ) -> binder::Result<Option<Vec<Option<AuthenticatorDescription>>>> {
        let uid = ThreadState::get_calling_uid();
        if self.cross_user(uid, user_id) {
            return Err(security(format!(
                "User {} tying to get authenticator types for {user_id}",
                permission::user_id(uid)
            )));
        }
        let packages = self.packages.snapshot();
        let types: Vec<Option<AuthenticatorDescription>> = packages
            .all()
            .iter()
            .filter(|p| packages.visible(uid, p.name()).is_some())
            .flat_map(|p| p.authenticators.iter())
            .map(|a| Some(a.description.clone()))
            .collect();
        atl_diag::answered(ACCOUNT_MANAGER, "getAuthenticatorTypes (cached)");
        Ok(Some(types))
    }

    fn r#addAccountExplicitly(
        &self,
        account: Option<&Account>,
        password: Option<&str>,
        extras: Option<&Bundle>,
        op_package_name: Option<&str>,
    ) -> binder::Result<bool> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid={uid}, package={} cannot explicitly add accounts of type: {}",
                op_package_name.unwrap_or("null"),
                account.r#type
            )));
        }
        let entry = Entry {
            name: account.name.clone(),
            account_type: account.r#type.clone(),
            password: password.map(str::to_owned),
            user_data: string_extras(extras),
            ..Entry::default()
        };
        let added = locked(&self.store).add(entry);
        if added {
            self.notify_changed(&account.r#type);
        }
        Ok(added)
    }

    fn r#removeAccountExplicitly(&self, account: Option<&Account>) -> binder::Result<bool> {
        let Some(account) = account else {
            return Ok(false);
        };
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot explicitly remove accounts of type: {}",
                account.r#type
            )));
        }
        let removed = locked(&self.store).remove(&account.r#type, &account.name);
        if removed {
            self.notify_changed(&account.r#type);
        }
        Ok(removed)
    }

    fn r#getPassword(&self, account: Option<&Account>) -> binder::Result<Option<String>> {
        let account = account.ok_or_else(|| illegal_argument("account is null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot get secrets for accounts of type: {}",
                account.r#type
            )));
        }
        Ok(self
            .with_account(account, |e| (e.password.clone(), false))
            .flatten())
    }

    fn r#getUserData(
        &self,
        account: Option<&Account>,
        key: Option<&str>,
    ) -> binder::Result<Option<String>> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let key = key.ok_or_else(|| null_pointer("key cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot get user data for accounts of type: {}",
                account.r#type
            )));
        }
        Ok(self
            .with_account(account, |e| (e.user_data.get(key).cloned(), false))
            .flatten())
    }

    fn r#setPassword(
        &self,
        account: Option<&Account>,
        password: Option<&str>,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| illegal_argument("account is null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set secrets for accounts of type: {}",
                account.r#type
            )));
        }
        self.with_account(account, |e| {
            e.password = password.map(str::to_owned);
            ((), true)
        });
        Ok(())
    }

    fn r#clearPassword(&self, account: Option<&Account>) -> binder::Result<()> {
        self.r#setPassword(account, None)
    }

    fn r#setUserData(
        &self,
        account: Option<&Account>,
        key: Option<&str>,
        value: Option<&str>,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let key = key.ok_or_else(|| null_pointer("key cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set user data for accounts of type: {}",
                account.r#type
            )));
        }
        self.with_account(account, |e| {
            match value {
                Some(v) => e.user_data.insert(key.to_owned(), v.to_owned()),
                None => e.user_data.remove(key),
            };
            ((), true)
        });
        Ok(())
    }

    fn r#peekAuthToken(
        &self,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
    ) -> binder::Result<Option<String>> {
        let account = account.ok_or_else(|| illegal_argument("account is null"))?;
        let token_type =
            auth_token_type.ok_or_else(|| illegal_argument("authTokenType is null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot peek the authtokens associated with the account type: {}",
                account.r#type
            )));
        }
        Ok(self
            .with_account(account, |e| (e.auth_tokens.get(token_type).cloned(), false))
            .flatten())
    }

    fn r#setAuthToken(
        &self,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
        auth_token: Option<&str>,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| illegal_argument("account is null"))?;
        let token_type =
            auth_token_type.ok_or_else(|| illegal_argument("authTokenType is null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set auth tokens for accounts of type: {}",
                account.r#type
            )));
        }
        self.with_account(account, |e| {
            match auth_token {
                Some(t) => e.auth_tokens.insert(token_type.to_owned(), t.to_owned()),
                None => e.auth_tokens.remove(token_type),
            };
            ((), true)
        });
        Ok(())
    }

    fn r#invalidateAuthToken(
        &self,
        account_type: Option<&str>,
        auth_token: Option<&str>,
    ) -> binder::Result<()> {
        let account_type = account_type.ok_or_else(|| illegal_argument("accountType is null"))?;
        let auth_token = auth_token.ok_or_else(|| illegal_argument("authToken is null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, account_type) {
            return Err(security(format!(
                "uid {uid} cannot invalidate authtokens of accounts of type: {account_type}"
            )));
        }
        let mut store = locked(&self.store);
        let mut changed = false;
        for e in store.entries_of_type_mut(account_type) {
            let before = e.auth_tokens.len();
            e.auth_tokens.retain(|_, t| t != auth_token);
            changed |= e.auth_tokens.len() != before;
        }
        if changed {
            store.changed();
        }
        Ok(())
    }

    fn r#setAccountVisibility(
        &self,
        account: Option<&Account>,
        package_name: Option<&str>,
        new_visibility: i32,
    ) -> binder::Result<bool> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let package = package_name.ok_or_else(|| null_pointer("packageName cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed_or_system(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set visibility for accounts of type: {}",
                account.r#type
            )));
        }
        let updated = self.with_account(account, |e| {
            let changed = e.visibility.get(package) != Some(&new_visibility);
            e.visibility.insert(package.to_owned(), new_visibility);
            (true, changed)
        });
        if updated == Some(true) {
            self.notify_changed(&account.r#type);
        }
        Ok(updated.unwrap_or(false))
    }

    fn r#getAccountVisibility(
        &self,
        account: Option<&Account>,
        package_name: Option<&str>,
    ) -> binder::Result<i32> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let package = package_name.ok_or_else(|| null_pointer("packageName cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed_or_system(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot get visibility for accounts of type: {}",
                account.r#type
            )));
        }
        Ok(self
            .with_account(account, |e| {
                (
                    e.visibility
                        .get(package)
                        .copied()
                        .unwrap_or(VISIBILITY_UNDEFINED),
                    false,
                )
            })
            .unwrap_or(VISIBILITY_UNDEFINED))
    }

    /// getAuthToken (:3048-3270). customTokens (:3093-3099) skips the grant check and the token store. Otherwise: a granted caller gets the stored token (:3134-3145) if any; one
    /// without a grant has the authenticator asked only for the token's label (getAuthTokenLabel :3197-3198) and gets the grant intent (:3209-3221). The authenticator's token answer
    /// is checked and stored for non-custom types (`token_reply`). Not modelled: the custom-token TokenCache (:3147-3172, :3248-3258), the notifyOnAuthFailure notification (:3262).
    fn r#getAuthToken(
        &self,
        response: Option<&Strong<dyn IAccountManagerResponse>>,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
        _notify_on_auth_failure: bool,
        _expect_activity_launch: bool,
        options: Option<&Bundle>,
    ) -> binder::Result<()> {
        let response = response
            .ok_or_else(|| null_pointer("response is null"))?
            .clone();
        let account = account
            .ok_or_else(|| illegal_argument("account is null"))?
            .clone();
        let token_type = auth_token_type
            .ok_or_else(|| illegal_argument("authTokenType is null"))?
            .to_owned();
        let uid = ThreadState::get_calling_uid();
        let pid = ThreadState::get_calling_pid();
        atl_diag::answered(ACCOUNT_MANAGER, "getAuthToken");
        let Some((target, description)) = self.authenticator(&account.r#type) else {
            relay(
                &response,
                Reply::Error(ERROR_BAD_ARGUMENTS, "account type not found".to_owned()),
            );
            return Ok(());
        };
        let custom = description.custom_tokens;
        let granted = custom || self.permission_granted(uid, &account, &token_type);
        if !custom && granted {
            let cached = locked(&self.store)
                .get(&account.r#type, &account.name)
                .and_then(|e| e.auth_tokens.get(&token_type).cloned());
            if let Some(token) = cached {
                relay(&response, Reply::Result(token_bundle(&account, &token)));
                return Ok(());
            }
        }
        let call = if granted {
            account_session::log_options("getAuthToken", "from client", options);
            Call::GetAuthToken {
                account: account.clone(),
                token_type: token_type.clone(),
                options: options_with_caller(options, uid, pid)?,
            }
        } else {
            Call::GetAuthTokenLabel {
                token_type: token_type.clone(),
            }
        };
        let store = self.store.clone();
        let done: Done = Box::new(move |reply| {
            let reply = match reply {
                Reply::Result(bundle) if has_key(&bundle, KEY_AUTH_TOKEN_LABEL) => {
                    match grant_intent() {
                        Ok(intent) => {
                            Reply::Result(Bundle::from_entries([(KEY_INTENT.to_owned(), intent)]))
                        }
                        Err(e) => {
                            Reply::Error(ERROR_INVALID_RESPONSE, format!("grant intent: {e}"))
                        }
                    }
                }
                Reply::Result(bundle) => {
                    token_reply(&store, custom, &account.r#type, &token_type, bundle)
                }
                error => error,
            };
            relay(&response, reply);
        });
        account_session::start(&self.sessions, target, call, done);
        Ok(())
    }

    /// addAccount (:3422-3535): the authenticator's answer goes to the caller as it is (checkKeyIntent applies to a KEY_INTENT it returns).
    fn r#addAccount(
        &self,
        response: Option<&Strong<dyn IAccountManagerResponse>>,
        account_type: Option<&str>,
        auth_token_type: Option<&str>,
        required_features: Option<&[Option<String>]>,
        _expect_activity_launch: bool,
        options: Option<&Bundle>,
    ) -> binder::Result<()> {
        let response = response
            .ok_or_else(|| null_pointer("response is null"))?
            .clone();
        let account_type = account_type
            .ok_or_else(|| illegal_argument("accountType is null"))?
            .to_owned();
        atl_diag::answered(ACCOUNT_MANAGER, "addAccount");
        account_session::log_options("addAccount", "from client", options);
        let options = options_with_caller(
            options,
            ThreadState::get_calling_uid(),
            ThreadState::get_calling_pid(),
        )?;
        let Some((target, _)) = self.authenticator(&account_type) else {
            relay(
                &response,
                Reply::Error(ERROR_BAD_ARGUMENTS, "account type not found".to_owned()),
            );
            return Ok(());
        };
        let call = Call::AddAccount {
            account_type,
            token_type: auth_token_type.map(str::to_owned),
            features: required_features.map(<[_]>::to_vec),
            options,
        };
        account_session::start(&self.sessions, target, call, relay_done(response));
        Ok(())
    }

    /// hasFeatures (:2077-2165): the authenticator answers whether `account` has all `features` (booleanResult).
    fn r#hasFeatures(
        &self,
        response: Option<&Strong<dyn IAccountManagerResponse>>,
        account: Option<&Account>,
        features: Option<&[Option<String>]>,
        _user_id: i32,
        _op_package_name: Option<&str>,
    ) -> binder::Result<()> {
        let response = response
            .ok_or_else(|| null_pointer("response is null"))?
            .clone();
        let account = account
            .ok_or_else(|| illegal_argument("account is null"))?
            .clone();
        atl_diag::answered(ACCOUNT_MANAGER, "hasFeatures");
        let Some((target, _)) = self.authenticator(&account.r#type) else {
            relay(
                &response,
                Reply::Error(ERROR_BAD_ARGUMENTS, "account type not found".to_owned()),
            );
            return Ok(());
        };
        let call = Call::HasFeatures {
            account,
            features: features.map(<[_]>::to_vec).unwrap_or_default(),
        };
        account_session::start(&self.sessions, target, call, relay_done(response));
        Ok(())
    }

    /// getAccountsByFeatures (:4914-4948): the visible accounts of the type, each asked hasFeatures in turn; KEY_ACCOUNTS holds those that answer true.
    fn r#getAccountsByFeatures(
        &self,
        response: Option<&Strong<dyn IAccountManagerResponse>>,
        account_type: Option<&str>,
        features: Option<&[Option<String>]>,
        op_package_name: Option<&str>,
    ) -> binder::Result<()> {
        let response = response
            .ok_or_else(|| null_pointer("response is null"))?
            .clone();
        let uid = ThreadState::get_calling_uid();
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByFeatures");
        let account_type = account_type.ok_or_else(|| illegal_argument("accountType is null"))?;
        let accounts: Vec<Account> = self
            .visible_accounts(uid, op_package_name.unwrap_or_default(), Some(account_type))
            .into_iter()
            .flatten()
            .collect();
        let Some((target, _)) = self.authenticator(account_type) else {
            relay(&response, Reply::Result(accounts_bundle(&[])?));
            return Ok(());
        };
        let features = features.map(<[_]>::to_vec).unwrap_or_default();
        scan_features(
            self.sessions.clone(),
            response,
            Scan {
                target,
                features,
                remaining: accounts,
                matched: Vec::new(),
            },
        );
        Ok(())
    }

    /// updateAppPermission: the grant a user gave the uid's package for a token type (a grant record in the store, read by permission_granted).
    fn r#updateAppPermission(
        &self,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
        uid: i32,
        value: bool,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| null_pointer("account is null"))?;
        let token_type =
            auth_token_type.ok_or_else(|| illegal_argument("authTokenType is null"))?;
        let caller = ThreadState::get_calling_uid();
        if !self.managed_or_system(caller, &account.r#type) {
            return Err(security(format!(
                "uid {caller} cannot update app permissions of account type: {}",
                account.r#type
            )));
        }
        let package = u32::try_from(uid)
            .ok()
            .and_then(|uid| self.package_of(uid))
            .ok_or_else(|| illegal_argument("no package for uid"))?;
        atl_diag::answered(ACCOUNT_MANAGER, "updateAppPermission");
        self.with_account(account, |e| {
            let changed = if value {
                e.grants
                    .entry(token_type.to_owned())
                    .or_default()
                    .insert(package)
            } else {
                e.grants
                    .get_mut(token_type)
                    .is_some_and(|packages| packages.remove(&package))
            };
            ((), changed)
        });
        Ok(())
    }

    fn r#registerAccountListener(
        &self,
        account_types: Option<&[Option<String>]>,
        op_package_name: Option<&str>,
    ) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        self.check_package(uid, op_package_name)?;
        let package = op_package_name.unwrap_or_default().to_owned();
        let types: Vec<Option<String>> = account_types.map_or_else(|| vec![None], <[_]>::to_vec);
        let mut listeners = locked(&self.listeners);
        for t in types {
            listeners
                .entry(t)
                .or_default()
                .entry(package.clone())
                .and_modify(|l| l.count += 1)
                .or_insert(Listener { uid, count: 1 });
        }
        atl_diag::answered(ACCOUNT_MANAGER, "registerAccountListener");
        Ok(())
    }

    fn r#unregisterAccountListener(
        &self,
        account_types: Option<&[Option<String>]>,
        op_package_name: Option<&str>,
    ) -> binder::Result<()> {
        self.check_package(ThreadState::get_calling_uid(), op_package_name)?;
        let package = op_package_name.unwrap_or_default();
        let types: Vec<Option<String>> = account_types.map_or_else(|| vec![None], <[_]>::to_vec);
        let mut listeners = locked(&self.listeners);
        for t in types {
            let receivers = listeners.get_mut(&t);
            let Some(listener) = receivers.and_then(|r| r.get_mut(package)) else {
                return Err(illegal_argument("attempt to unregister wrong receiver"));
            };
            listener.count -= 1;
            if listener.count == 0 {
                listeners.get_mut(&t).map(|r| r.remove(package));
            }
        }
        Ok(())
    }
}

/// A getAccountsByFeatures scan: the authenticator, the features asked, the accounts still to ask and those that answered true.
struct Scan {
    target: Target,
    features: Vec<Option<String>>,
    remaining: Vec<Account>,
    matched: Vec<Account>,
}

/// Asks the next account's hasFeatures; the last answer ends the scan with KEY_ACCOUNTS of the matches.
fn scan_features(
    sessions: Arc<Sessions>,
    response: Strong<dyn IAccountManagerResponse>,
    mut scan: Scan,
) {
    if scan.remaining.is_empty() {
        relay(
            &response,
            match accounts_bundle(&scan.matched) {
                Ok(bundle) => Reply::Result(bundle),
                Err(e) => Reply::Error(ERROR_BAD_ARGUMENTS, format!("accounts: {e}")),
            },
        );
        return;
    }
    let account = scan.remaining.remove(0);
    let call = Call::HasFeatures {
        account: account.clone(),
        features: scan.features.clone(),
    };
    let target = scan.target.clone();
    let next = sessions.clone();
    let done: Done = Box::new(move |reply| match reply {
        Reply::Result(bundle) => {
            if bundle_flag(&bundle, KEY_BOOLEAN_RESULT) {
                scan.matched.push(account);
            }
            scan_features(next, response, scan);
        }
        error => relay(&response, error),
    });
    account_session::start(&sessions, target, call, done);
}

/// The reply to the caller: onResult / onError of its IAccountManagerResponse. A failed binder call is dropped (the caller is gone).
fn relay(response: &Strong<dyn IAccountManagerResponse>, reply: Reply) {
    match reply {
        Reply::Result(bundle) => {
            let _ = response.r#onResult(Some(&bundle));
        }
        Reply::Error(code, message) => {
            let _ = response.r#onError(code, Some(&message));
        }
    }
}

fn relay_done(response: Strong<dyn IAccountManagerResponse>) -> Done {
    Box::new(move |reply| relay(&response, reply))
}

/// The options an authenticator is called with: the client's (or a new Bundle) plus its identity, as addAccountAndLogMetrics (:3520-3523) and getAuthToken (:3120-3121) put it.
/// Authenticators read it to know who asks (`callerUid`, `callerPid`). The client's own entries go on unchanged, binder and descriptor objects included.
fn options_with_caller(options: Option<&Bundle>, uid: u32, pid: i32) -> binder::Result<Bundle> {
    let mut options = options.cloned().unwrap_or_else(empty_bundle);
    options.put(KEY_CALLER_UID, Value::Int(uid as i32))?;
    options.put(KEY_CALLER_PID, Value::Int(pid))?;
    Ok(options)
}

fn empty_bundle() -> Bundle {
    Bundle::from_entries(std::iter::empty())
}

/// The KEY_ACCOUNTS Bundle (Parcelable[] of Account).
fn accounts_bundle(accounts: &[Account]) -> binder::Result<Bundle> {
    let value = Value::parcelable_array(ACCOUNT_CLASS, accounts)?;
    Ok(Bundle::from_entries([(KEY_ACCOUNTS.to_owned(), value)]))
}

/// The KEY_INTENT of the framework's grant activity (newGrantCredentialsPermissionIntent :3364-3385, startInNewTask: FLAG_ACTIVITY_NEW_TASK). Not modelled: the extras and the
/// category: EXTRAS_RESPONSE is the live session's binder, which an object-free Bundle body cannot hold, and there is no grant UI to answer it (brief: no grant UI of our own).
fn grant_intent() -> binder::Result<Value> {
    let intent = Intent {
        component: Some(ComponentName {
            package: "android".to_owned(),
            class: GRANT_ACTIVITY.to_owned(),
        }),
        flags: FLAG_ACTIVITY_NEW_TASK,
        ..Default::default()
    };
    Ok(Value::parcelable("android.content.Intent", &intent)?)
}

/// Whether the Bundle lists `key` (Bundle.containsKey); an unlistable Bundle has none.
fn has_key(bundle: &Bundle, key: &str) -> bool {
    bundle
        .entries()
        .is_ok_and(|entries| entries.iter().any(|(k, _)| k == key))
}

/// The Bundle of a token served from the cache (KEY_ACCOUNT_NAME, KEY_ACCOUNT_TYPE, KEY_AUTHTOKEN).
fn token_bundle(account: &Account, token: &str) -> Bundle {
    Bundle::from_strings(&[
        (KEY_ACCOUNT_NAME, account.name.as_str()),
        (KEY_ACCOUNT_TYPE, account.r#type.as_str()),
        (KEY_AUTHTOKEN, token),
    ])
}

/// The getAuthToken session's onResult for a token answer (:3223-3247): a KEY_AUTHTOKEN needs a non-empty KEY_ACCOUNT_NAME and a KEY_ACCOUNT_TYPE equal to the asked type, else
/// ERROR_CODE_INVALID_RESPONSE; for non-custom types it is stored under the answer's account (saveAuthTokenToDatabase :2705). An answer without a token passes as it is.
fn token_reply(
    store: &Mutex<Store>,
    custom: bool,
    account_type: &str,
    token_type: &str,
    bundle: Bundle,
) -> Reply {
    let texts = bundle.texts().unwrap_or_default();
    let text = |key: &str| {
        texts
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.clone())
    };
    let Some(token) = text(KEY_AUTHTOKEN) else {
        return Reply::Result(bundle);
    };
    let (name, kind) = (
        text(KEY_ACCOUNT_NAME).unwrap_or_default(),
        text(KEY_ACCOUNT_TYPE).unwrap_or_default(),
    );
    if name.is_empty() || kind.is_empty() {
        return Reply::Error(
            ERROR_INVALID_RESPONSE,
            "the type and name should not be empty".to_owned(),
        );
    }
    if kind != account_type {
        return Reply::Error(ERROR_INVALID_RESPONSE, "incorrect account type".to_owned());
    }
    if !custom {
        let mut store = locked(store);
        if let Some(entry) = store.get_mut(&kind, &name) {
            entry.auth_tokens.insert(token_type.to_owned(), token);
            store.changed();
        }
    }
    Reply::Result(bundle)
}

/// A Bool value under `key` (booleanResult).
fn bundle_flag(bundle: &Bundle, key: &str) -> bool {
    bundle.entries().is_ok_and(|entries| {
        entries
            .iter()
            .any(|(k, v)| k == key && matches!(v, Value::Bool(true)))
    })
}

/// The `account` binder, for `addService`. `system_dir` is the services state dir (None: the accounts stand in memory only); `activity` sends the change broadcasts.
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
    system_dir: Option<PathBuf>,
) -> SpIBinder {
    let sessions = Sessions::new(activity.clone(), packages.clone());
    BnAccountManager::new_binder(
        AccountService {
            packages,
            permissions,
            activity,
            listeners: Mutex::new(HashMap::new()),
            store: Arc::new(Mutex::new(Store::load(system_dir.as_deref()))),
            sessions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// addAccountAndLogMetrics (:3520-3523): the options an authenticator gets carry the client's own entries plus its uid and pid (ints). Values are the call's own arguments.
    #[test]
    fn authenticator_options_carry_the_callers_identity() {
        let client = Bundle::from_strings(&[("androidPackageName", "com.example.client")]);
        let got = options_with_caller(Some(&client), 10_003, 4242).expect("extended");
        let entries: std::collections::BTreeMap<_, _> =
            got.entries().expect("entries").into_iter().collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries["callerUid"], Value::Int(10_003));
        assert_eq!(entries["callerPid"], Value::Int(4242));
        assert_eq!(
            entries["androidPackageName"],
            Value::String(Some("com.example.client".to_owned()))
        );
        // no options at all (a null Bundle): a new one holding the identity
        let bare = options_with_caller(None, 1000, 7).expect("extended");
        assert_eq!(bare.entries().expect("entries").len(), 2);
    }
}
