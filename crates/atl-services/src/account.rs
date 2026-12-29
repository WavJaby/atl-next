// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `account` service (Context.ACCOUNT_SERVICE, services/core/java/com/android/server/accounts/AccountManagerService.java): AccountManager's fetcher is getServiceOrThrow
//! (SystemServiceRegistry.java:349-356), so without it getSystemService(AccountManager.class) is null (LINE's SplashActivity getAccountsByType NPE). SystemServer starts it on every device (:1619).
//! The store is [`crate::account_store`]: AccountsDb's schema in the CE / DE databases of user 0 at the AOSP paths below the services' state dir; every method here reads and writes it directly (AOSP's caches are speed only).
//! - Caller rule (isAccountManagedByCaller :5958-5964, getTypesForCaller :5975-5995): the caller's app is signed like a package that declares an authenticator of the type (`managed`; signer match, rotation not modelled). Writes and secret
//!   reads of an unmanaged type throw AOSP's SecurityException; of a managed one they act on the store. invalidateAuthToken (:2629) is the exception: AOSP checks no caller there (Play invalidates com.google tokens).
//! - Visibility (resolveAccountVisibility :701-760, `resolve_visibility`): a VISIBILITY_* value, never undefined. getAccountsAsUser (:4584) / getAccountsByTypeForPackage (:4782) / getAccountsForPackage (:4769) keep the accounts it
//!   makes visible (filterAccounts :6300; the managed-not-visible ones too for the two `ForPackage` calls); getAccountsAndVisibilityForPackage (:527) and getPackagesAndVisibilityForAccount (:583) answer the Maps.
//! - addAccountExplicitly / addAccountExplicitlyWithVisibility (:495-524, addAccountInternal :1904), removeAccountExplicitly, removeAccountAsUser (:2334, a RemoveAccountSession), setPassword/clearPassword (:2824, drops the tokens),
//!   setUserData, set/peekAuthToken, invalidateAuthToken, set/getAccountVisibility (:798, :631), updateAppPermission (:6168, system only). Broadcasts as AOSP sends them: ACTION_VISIBLE_ACCOUNTS_CHANGED to each listener package that can
//!   see the account (notifyPackage :1010-1030, REGISTERED_ONLY), LOGIN_ACCOUNTS_CHANGED when the store changed (:1103; registered-only flags not modelled: every registered receiver).
//! - register/unregisterAccountListener (:940-1010): checkPackage, then per (type, package) counts; unregistering one never registered -> IllegalArgumentException.
//!
//! Sessions ([`crate::account_session`]): getAuthToken, addAccount, hasFeatures, getAccountsByFeatures (per-account hasFeatures), removeAccountAsUser (getAccountRemovalAllowed).
//! Not modelled: confirmCredentials, updateCredentials, startAddAccountSession and the rest (UNKNOWN_TRANSACTION, counted); ACTION_ACCOUNT_REMOVED (no manifest-receiver query), profile / device owner, user restrictions and device policy on
//! add / remove (user 0 has none here), restricted-user shared accounts, notifications, token caches, Account.accessId, the purge of grants and visibility on a package removal, validateAccounts when an authenticator goes,
//! app-op revocation in the permission checks.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::accounts::IAccountManager::{BnAccountManager, IAccountManager};
use atl_aidl::aidl::android::accounts::IAccountManagerResponse::IAccountManagerResponse;
use atl_parcelables::android::accounts::{Account, AuthenticatorDescription};
use atl_parcelables::android::content::ComponentName;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::content::Intent::Intent;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_parcelables::codecs::java::util::Map::Value as MapValue;
use atl_parcelables::java::util::Map;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::account_session::{self, Call, Done, ERROR_INVALID_RESPONSE, Reply, Sessions, Target};
use crate::account_store::{
    Store, VISIBILITY_NOT_VISIBLE, VISIBILITY_UNDEFINED, VISIBILITY_USER_MANAGED_NOT_VISIBLE,
    VISIBILITY_USER_MANAGED_VISIBLE, VISIBILITY_VISIBLE,
};
use crate::activity::{ActivityManager, log};
use crate::packages::{PackageTable, Permissions};
use crate::signing::AUTH;

/// The name the answers are counted under (`atl_diag::answered`, the app gate's SERVICE_CALLS).
const ACCOUNT_MANAGER: &str = "IAccountManager";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
const GET_ACCOUNTS: &str = "android.permission.GET_ACCOUNTS";
const GET_ACCOUNTS_PRIVILEGED: &str = "android.permission.GET_ACCOUNTS_PRIVILEGED";
const READ_CONTACTS: &str = "android.permission.READ_CONTACTS";
const WRITE_CONTACTS: &str = "android.permission.WRITE_CONTACTS";
/// AccountManager.LOGIN_ACCOUNTS_CHANGED_ACTION (AccountManager.java:462) and ACTION_VISIBLE_ACCOUNTS_CHANGED (:487).
const LOGIN_ACCOUNTS_CHANGED: &str = "android.accounts.LOGIN_ACCOUNTS_CHANGED";
const ACTION_VISIBLE_ACCOUNTS_CHANGED: &str = "android.accounts.action.VISIBLE_ACCOUNTS_CHANGED";
/// AccountManager.PACKAGE_NAME_KEY_LEGACY_VISIBLE and _NOT_VISIBLE (AccountManager.java:506-509): the stored values that stand for every app the account type does not name.
const PACKAGE_NAME_KEY_LEGACY_VISIBLE: &str = "android:accounts:key_legacy_visible";
const PACKAGE_NAME_KEY_LEGACY_NOT_VISIBLE: &str = "android:accounts:key_legacy_not_visible";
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
/// addAccountInternal's limits (:1911-1917, :1936): a name or type longer than 200 chars, more than 100 accounts on the device.
const MAX_NAME_LENGTH: usize = 200;
const MAX_ACCOUNTS: usize = 100;
/// Build.VERSION_CODES.O and TIRAMISU: isPreOApplication (:809-830) and ENFORCE_PACKAGE_VISIBILITY_FILTERING's EnabledAfter (:229).
const SDK_O: i32 = 26;
const SDK_TIRAMISU: i32 = 33;
/// The one user: the store's databases are user 0's.
const USER: u32 = 0;

/// One package's registration for an account type (UserAccounts.mReceiversForType): how many times it registered.
#[derive(Debug, Clone, Copy)]
struct Listener {
    count: u32,
}

/// checkPackageSignature's answer (:5927-5956): the authenticator's own uid, a signature match, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signature {
    UidMatch,
    Match,
    Mismatch,
}

struct Core {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
    /// account type (None = any) -> package -> registration.
    listeners: Mutex<HashMap<Option<String>, HashMap<String, Listener>>>,
    /// shared with the sessions' done callbacks (a token cached when an authenticator answers)
    store: Arc<Mutex<Store>>,
    sessions: Arc<Sessions>,
    changed: Mutex<Vec<Arc<Changed>>>,
    /// false: the test-only break `--no-account-add`, every add answers false and stores nothing
    adds: bool,
    /// true: the test-only break `--invalidate-owner-check`, invalidateAuthToken refuses a caller that does not manage the type (the check AOSP does not have)
    invalidate_owner_check: bool,
}

/// The account state the other services ask (AccountManagerInternal, AccountManager from system_server) and the `account` binder's: [`Accounts::binder`].
#[derive(Clone)]
pub struct Accounts(Arc<Core>);

/// Told after the account list may have changed: what LOGIN_ACCOUNTS_CHANGED tells a system_server receiver. Called without the store's lock.
type Changed = Box<dyn Fn() + Send + Sync>;

/// The binder object; its state is [`Core`], which the sessions' callbacks hold too.
struct AccountService(Arc<Core>);

impl std::ops::Deref for AccountService {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.0
    }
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

/// An account name for the log: the first character and the length, never the name (it is an address).
fn masked(name: &str) -> String {
    let first = name.chars().next().map(String::from).unwrap_or_default();
    format!("{first}*({})", name.chars().count())
}

/// Java's String.length() (UTF-16 units).
fn java_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// AccountManagerService.isVisible (:834).
fn is_visible(visibility: i32) -> bool {
    visibility == VISIBILITY_VISIBLE || visibility == VISIBILITY_USER_MANAGED_VISIBLE
}

fn plain(account: &Account) -> Account {
    Account {
        name: account.name.clone(),
        r#type: account.r#type.clone(),
        access_id: None,
    }
}

/// saveAuthTokenToDatabase (:2705-2740): replaces the account's token of the type; false for an account the store does not hold.
pub(crate) fn save_auth_token(
    store: &Mutex<Store>,
    account: &Account,
    token_type: &str,
    token: Option<&str>,
) -> bool {
    locked(store)
        .atomically(|s| {
            let id = s.find_de_account_id(&account.name, &account.r#type)?;
            s.delete_authtokens_by_account_id_and_type(id, token_type);
            s.insert_auth_token(id, token_type, token).then_some(())
        })
        .is_some()
}

impl Core {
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

    fn is_system(uid: u32) -> bool {
        permission::app_id(uid) == permission::SYSTEM_UID
    }

    /// checkPackageSignature (:5927-5956) for the app of `uid` against the authenticators of `account_type`: the first one of its uid or with hasSignatureCapability(authenticator, caller, AUTH) decides.
    fn signature(&self, uid: u32, account_type: &str) -> Signature {
        let packages = self.packages.snapshot();
        packages
            .all()
            .iter()
            .filter(|p| {
                p.authenticators
                    .iter()
                    .any(|a| a.description.r#type.as_deref() == Some(account_type))
            })
            .find_map(|p| {
                if p.uid == uid {
                    Some(Signature::UidMatch)
                } else if packages.has_signature_capability(p.uid, uid, AUTH) {
                    Some(Signature::Match)
                } else {
                    None
                }
            })
            .unwrap_or(Signature::Mismatch)
    }

    /// isAccountManagedByCaller (:5958-5964): an authenticator of this type is in a package signed like the caller's app (getTypesForCaller, isOtherwisePermitted false).
    fn managed(&self, uid: u32, account_type: &str) -> bool {
        self.signature(uid, account_type) != Signature::Mismatch
    }

    /// `isAccountManagedByCaller || system uid` (the guard of setAccountVisibility :798-810 and getAccountVisibility :631-641).
    fn managed_or_system(&self, uid: u32, account_type: &str) -> bool {
        Core::is_system(uid) || self.managed(uid, account_type)
    }

    /// The account types of every installed authenticator (getTypesForCaller with isOtherwisePermitted), once each, in install order.
    fn authenticator_types(&self) -> Vec<String> {
        let packages = self.packages.snapshot();
        let mut seen = HashSet::new();
        packages
            .all()
            .iter()
            .flat_map(|p| p.authenticators.iter())
            .filter_map(|a| a.description.r#type.clone())
            .filter(|t| seen.insert(t.clone()))
            .collect()
    }

    /// The types the caller manages (getTypesManagedByCaller :5971), or every type for the system (getTypesForCaller's isOtherwisePermitted).
    fn types_for_caller(&self, uid: u32, otherwise_permitted: bool) -> Vec<String> {
        self.authenticator_types()
            .into_iter()
            .filter(|t| otherwise_permitted || self.managed(uid, t))
            .collect()
    }

    fn package_uid(&self, package: &str) -> Option<u32> {
        self.packages.snapshot().by_name(package).map(|p| p.uid)
    }

    /// canCallerAccessPackage (:6152-6166): a caller targeting above TIRAMISU sees the packages the package filter lets it see, any other caller every installed package.
    fn can_caller_access_package(&self, target: &str, caller: u32) -> bool {
        let packages = self.packages.snapshot();
        let sdk = packages
            .by_app_id(permission::app_id(caller))
            .next()
            .map_or(0, |p| p.app().target_sdk_version);
        if sdk > SDK_TIRAMISU {
            packages.visible(caller, target).is_some()
        } else {
            packages.by_name(target).is_some()
        }
    }

    /// isPermittedForPackage (:5755-5775) for one permission, by the package's uid (the app-op check is not modelled).
    fn permitted_for_package(&self, uid: u32, permission: &str) -> bool {
        self.permissions.holds(uid, &[permission], false)
    }

    /// accountTypeManagesContacts (:5900-5921): the type's authenticator package may write contacts.
    fn type_manages_contacts(&self, account_type: &str) -> bool {
        let packages = self.packages.snapshot();
        packages
            .all()
            .iter()
            .find(|p| {
                p.authenticators
                    .iter()
                    .any(|a| a.description.r#type.as_deref() == Some(account_type))
            })
            .is_some_and(|p| self.permitted_for_package(p.uid, WRITE_CONTACTS))
    }

    /// getAccountVisibilityFromCache: the stored value of (account, package), VISIBILITY_UNDEFINED when none is stored.
    fn stored_visibility(store: &Store, account: &Account, package: &str) -> i32 {
        store
            .find_de_account_id(&account.name, &account.r#type)
            .and_then(|id| store.find_account_visibility(id, package))
            .unwrap_or(VISIBILITY_UNDEFINED)
    }

    /// resolveAccountVisibility (:701-760): never VISIBILITY_UNDEFINED. A package that is not installed is not visible; the system and the account's own authenticator see it; a stored value decides; otherwise a signature match,
    /// a pre-O app holding GET_ACCOUNTS, READ_CONTACTS for a contacts authenticator or GET_ACCOUNTS_PRIVILEGED fall back to the legacy visible value (user managed visible by default), everything else to the legacy not-visible value.
    /// Not modelled: a profile or device owner (visible by default).
    fn resolve_visibility(&self, store: &Store, account: &Account, package: &str) -> i32 {
        self.visibility_and_reason(store, account, package).0
    }

    /// [`Core::resolve_visibility`] with what decided it, for the log.
    fn visibility_and_reason(
        &self,
        store: &Store,
        account: &Account,
        package: &str,
    ) -> (i32, &'static str) {
        let packages = self.packages.snapshot();
        let Some(target) = packages.by_name(package) else {
            return (VISIBILITY_NOT_VISIBLE, "not installed");
        };
        let uid = target.uid;
        let sdk = target.app().target_sdk_version;
        drop(packages);
        if Core::is_system(uid) {
            return (VISIBILITY_VISIBLE, "system");
        }
        let signature = self.signature(uid, &account.r#type);
        if signature == Signature::UidMatch {
            return (VISIBILITY_VISIBLE, "uid");
        }
        let stored = Core::stored_visibility(store, account, package);
        if stored != VISIBILITY_UNDEFINED {
            return (stored, "stored");
        }
        let privileged = self.permitted_for_package(uid, GET_ACCOUNTS_PRIVILEGED);
        let pre_o = sdk < SDK_O;
        let permitted = (pre_o && self.permitted_for_package(uid, GET_ACCOUNTS))
            || (self.permitted_for_package(uid, READ_CONTACTS)
                && self.type_manages_contacts(&account.r#type))
            || privileged;
        let reason = match signature {
            Signature::Mismatch if permitted => "permission",
            Signature::Mismatch => "none",
            _ => "signer",
        };
        let (key, default) = if reason == "none" {
            (
                PACKAGE_NAME_KEY_LEGACY_NOT_VISIBLE,
                VISIBILITY_USER_MANAGED_NOT_VISIBLE,
            )
        } else {
            (
                PACKAGE_NAME_KEY_LEGACY_VISIBLE,
                VISIBILITY_USER_MANAGED_VISIBLE,
            )
        };
        match Core::stored_visibility(store, account, key) {
            VISIBILITY_UNDEFINED => (default, reason),
            value => (value, "stored"),
        }
    }

    /// The accounts of one type (None: every authenticator type), by id, with the visibility `resolve_visibility` gives them for `package`.
    fn accounts_with_visibility(
        &self,
        store: &Store,
        package: &str,
        types: &[String],
    ) -> Vec<(Account, (i32, &'static str))> {
        let rows = store.find_all_de_accounts();
        types
            .iter()
            .flat_map(|t| rows.iter().filter(move |r| &r.account_type == t))
            .map(|r| {
                let account = Account {
                    name: r.name.clone(),
                    r#type: r.account_type.clone(),
                    access_id: None,
                };
                let visibility = self.visibility_and_reason(store, &account, package);
                (account, visibility)
            })
            .collect()
    }

    /// filterAccounts (:6300-6325): the visible ones, and the user-managed-not-visible ones when `include_managed_not_visible`. `call` and `uid` are the log's: who asked, how many accounts of
    /// the types it sees and why, never which.
    fn visible_accounts(
        &self,
        call: &str,
        uid: u32,
        package: &str,
        types: &[String],
        include_managed_not_visible: bool,
    ) -> Vec<Account> {
        let store = locked(&self.store);
        let all = self.accounts_with_visibility(&store, package, types);
        let total = all.len();
        let reasons: BTreeSet<&str> = all.iter().map(|(_, (_, reason))| *reason).collect();
        let visible: Vec<Account> = all
            .into_iter()
            .filter(|(_, (v, _))| {
                is_visible(*v)
                    || (include_managed_not_visible && *v == VISIBILITY_USER_MANAGED_NOT_VISIBLE)
            })
            .map(|(a, _)| a)
            .collect();
        log(format_args!(
            "account {call}: uid {uid} package {package} types {types:?}: {} of {total} visible {reasons:?}",
            visible.len()
        ));
        visible
    }

    /// getAccountsAsUserForPackage (:4616-4668): `package_uid` is the package a framework activity asks for; when the caller is the system or manages the type, the accounts are those of that package.
    fn accounts_as_user_for_package(
        &self,
        account_type: Option<&str>,
        user_id: i32,
        calling_package: &str,
        package_uid: Option<u32>,
        op_package: &str,
        include_managed_not_visible: bool,
    ) -> binder::Result<Vec<Account>> {
        let uid = ThreadState::get_calling_uid();
        if self.cross_user(uid, user_id) {
            return Err(security(format!(
                "User {} trying to get account for {user_id}",
                permission::user_id(uid)
            )));
        }
        let for_package = package_uid.is_some()
            && (Core::is_system(uid) || account_type.is_some_and(|t| self.managed(uid, t)));
        let package = if for_package {
            calling_package
        } else {
            op_package
        };
        let visible_types = self.authenticator_types();
        if visible_types.is_empty()
            || account_type.is_some_and(|t| !visible_types.iter().any(|v| v == t))
        {
            log(format_args!(
                "account getAccounts: uid {uid} package {package} type {account_type:?}: no authenticator"
            ));
            return Ok(Vec::new());
        }
        let types = match account_type {
            Some(t) => vec![t.to_owned()],
            None => visible_types,
        };
        Ok(self.visible_accounts(
            "getAccounts",
            uid,
            package,
            &types,
            include_managed_not_visible,
        ))
    }

    /// The packages listening for `account` (its type or any type) with the visibility they have (getRequestingPackages :1043-1055).
    fn requesting_packages(&self, store: &Store, account: &Account) -> Vec<(String, i32)> {
        let mut packages: Vec<String> = {
            let listeners = locked(&self.listeners);
            [Some(account.r#type.clone()), None]
                .iter()
                .filter_map(|t| listeners.get(t))
                .flat_map(|receivers| receivers.keys().cloned())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        packages.sort();
        packages
            .into_iter()
            .map(|p| {
                let visibility = self.resolve_visibility(store, account, &p);
                (p, visibility)
            })
            .collect()
    }

    /// notifyPackage (:1020-1030): ACTION_VISIBLE_ACCOUNTS_CHANGED to the package's registered receivers.
    fn notify_package(&self, package: &str) {
        let Some(uid) = self.package_uid(package) else {
            return;
        };
        log(format_args!(
            "account: notifying package {package} of a visibility change"
        ));
        let intent = Intent {
            action: Some(ACTION_VISIBLE_ACCOUNTS_CHANGED.to_owned()),
            package: Some(package.to_owned()),
            ..Intent::default()
        };
        self.activity.broadcast_registered(&intent, Some(uid));
    }

    /// sendAccountsChangedBroadcast (:1103-1110).
    fn send_accounts_changed(&self, account_type: &str, use_case: &str) {
        log(format_args!(
            "account: type {account_type} changed ({use_case}), sending {LOGIN_ACCOUNTS_CHANGED}"
        ));
        let login = Intent {
            action: Some(LOGIN_ACCOUNTS_CHANGED.to_owned()),
            ..Intent::default()
        };
        self.activity.broadcast_registered(&login, None);
        let changed: Vec<Arc<Changed>> = locked(&self.changed).clone();
        for told in changed {
            told();
        }
    }

    /// sendNotificationAccountUpdated (:1010-1019): every listening package that does not see the account as not visible.
    fn send_notification_account_updated(&self, account: &Account) {
        let packages = {
            let store = locked(&self.store);
            self.requesting_packages(&store, account)
        };
        for (package, visibility) in packages {
            if visibility != VISIBILITY_NOT_VISIBLE
                && visibility != VISIBILITY_USER_MANAGED_NOT_VISIBLE
            {
                self.notify_package(&package);
            }
        }
    }

    /// updateAccountVisibilityLocked (:900-921): the stored value of (account, package); false for an account the store does not hold.
    fn update_account_visibility(
        store: &Store,
        account: &Account,
        package: &str,
        visibility: i32,
    ) -> bool {
        store
            .find_de_account_id(&account.name, &account.r#type)
            .is_some_and(|id| store.set_account_visibility(id, package, visibility))
    }

    /// setAccountVisibility without notification (:853-868, notify false: only addAccountInternal): the special keys pass, a package the caller cannot see does not.
    fn set_account_visibility_silent(
        &self,
        store: &Store,
        account: &Account,
        package: &str,
        visibility: i32,
        caller: u32,
    ) -> bool {
        let special = package == PACKAGE_NAME_KEY_LEGACY_VISIBLE
            || package == PACKAGE_NAME_KEY_LEGACY_NOT_VISIBLE;
        if !special && !self.can_caller_access_package(package, caller) {
            return false;
        }
        Core::update_account_visibility(store, account, package, visibility)
    }

    /// setAccountVisibility (:838-898) with notification: who saw the account before is read first, the packages whose sight changed are told after the store is written.
    fn set_account_visibility_notify(
        &self,
        account: &Account,
        package: &str,
        visibility: i32,
        caller: u32,
    ) -> bool {
        let special = package == PACKAGE_NAME_KEY_LEGACY_VISIBLE
            || package == PACKAGE_NAME_KEY_LEGACY_NOT_VISIBLE;
        let (changed_for, notify) = {
            let store = locked(&self.store);
            let before = if special {
                self.requesting_packages(&store, account)
            } else {
                if !self.can_caller_access_package(package, caller) {
                    return false;
                }
                vec![(
                    package.to_owned(),
                    self.resolve_visibility(&store, account, package),
                )]
            };
            let unchanged = store
                .find_de_account_id(&account.name, &account.r#type)
                .and_then(|id| store.find_account_visibility(id, package))
                == Some(visibility);
            if !Core::update_account_visibility(&store, account, package, visibility) {
                return false;
            }
            // AOSP asks the visibility of `package` (not of each listed package) in the loop (:889-891)
            let current = self.resolve_visibility(&store, account, package);
            let changed_for: Vec<String> = before
                .into_iter()
                .filter(|(_, old)| is_visible(*old) != is_visible(current))
                .map(|(p, _)| p)
                .collect();
            (changed_for, !unchanged)
        };
        if notify {
            for p in &changed_for {
                self.notify_package(p);
            }
            self.send_accounts_changed(&account.r#type, "setAccountVisibility");
        }
        true
    }

    /// addAccountInternal (:1904-1998): one transaction for the account, its extras (every key of the Bundle: a value that is no String is stored NULL, Bundle.getString) and its visibility map.
    fn add_account_internal(
        &self,
        account: &Account,
        password: Option<&str>,
        extras: Option<&Bundle>,
        caller: u32,
        visibility: &[(String, i32)],
    ) -> bool {
        if java_len(&account.name) > MAX_NAME_LENGTH || java_len(&account.r#type) > MAX_NAME_LENGTH
        {
            log(format_args!(
                "account: not added, name or type longer than {MAX_NAME_LENGTH}"
            ));
            return false;
        }
        let extras: Vec<(String, Option<String>)> =
            extras.map_or_else(Vec::new, |b| b.texts().unwrap_or_default().entries);
        let added = locked(&self.store)
            .atomically(|s| {
                if s.find_ce_account_id(&account.name, &account.r#type)
                    .is_some()
                {
                    log(format_args!(
                        "account: {} {} not added, it exists",
                        account.r#type,
                        masked(&account.name)
                    ));
                    return None;
                }
                if s.find_all_de_accounts().len() > MAX_ACCOUNTS {
                    log(format_args!(
                        "account: not added, more than {MAX_ACCOUNTS} accounts exist"
                    ));
                    return None;
                }
                let id = s.insert_ce_account(&account.name, &account.r#type, password)?;
                s.insert_de_account(id, &account.name, &account.r#type)
                    .then_some(())?;
                for (key, value) in &extras {
                    s.insert_extra(id, key, value.as_deref()).then_some(())?;
                }
                for (package, v) in visibility {
                    self.set_account_visibility_silent(s, account, package, *v, caller);
                }
                Some(())
            })
            .is_some();
        if added {
            log(format_args!(
                "account: added {} {} with {} extras keys {:?} and {} visibility entries",
                account.r#type,
                masked(&account.name),
                extras.len(),
                extras.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
                visibility.len()
            ));
            self.send_notification_account_updated(account);
            self.send_accounts_changed(&account.r#type, "addAccount");
        }
        added
    }

    /// removeAccountInternal (:2527-2640): the DE row (its grants and visibility go with it) and the CE row (tokens, extras) in one transaction; the packages that saw it are told after.
    fn remove_account_internal(&self, account: &Account) -> bool {
        let (changed, seen_by) = {
            let store = locked(&self.store);
            let packages = self.requesting_packages(&store, account);
            let changed = store
                .atomically(|s| {
                    let mut changed = false;
                    if let Some(id) = s.find_de_account_id(&account.name, &account.r#type) {
                        changed = s.delete_de_account(id);
                    }
                    if let Some(id) = s.find_ce_account_id(&account.name, &account.r#type) {
                        s.delete_ce_account(id);
                    }
                    Some(changed)
                })
                .unwrap_or(false);
            (changed, packages)
        };
        if changed {
            log(format_args!(
                "account: removed {} {}",
                account.r#type,
                masked(&account.name)
            ));
            for (package, visibility) in seen_by {
                if is_visible(visibility) {
                    self.notify_package(&package);
                }
            }
            self.send_accounts_changed(&account.r#type, "removeAccount");
        }
        changed
    }

    /// setPasswordInternal (:2824-2870): the password and every token of the account are replaced in one transaction; a change that happened is told.
    fn set_password_internal(&self, account: &Account, password: Option<&str>) {
        let changed = locked(&self.store)
            .atomically(|s| {
                let id = s.find_de_account_id(&account.name, &account.r#type)?;
                s.update_ce_account_password(id, password);
                s.delete_auth_tokens_by_account_id(id);
                Some(())
            })
            .is_some();
        if changed {
            self.send_notification_account_updated(account);
            self.send_accounts_changed(&account.r#type, "setPassword");
        }
    }

    /// permissionIsGranted (:5838-5875): the system, an authenticator signed like the caller, or a grant the user gave the caller's uid for the token type (None: any). Not modelled: the privileged-app check.
    fn permission_granted(&self, uid: u32, account: &Account, token_type: Option<&str>) -> bool {
        if Core::is_system(uid) || self.managed(uid, &account.r#type) {
            return true;
        }
        locked(&self.store).matching_grants_count(uid, token_type, &account.name, &account.r#type)
            > 0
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
}

/// The (package, visibility) pairs of a raw `Map` argument: String keys, Integer values (`Map<String, Integer>`); an entry of another shape is skipped.
fn visibility_entries(map: Option<&Map>) -> Vec<(String, i32)> {
    map.map(|m| {
        m.entries
            .iter()
            .filter_map(|(k, v)| match (k, v) {
                (MapValue::String(Some(k)), MapValue::Integer(v)) => Some((k.clone(), *v)),
                _ => None,
            })
            .collect()
    })
    .unwrap_or_default()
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
        let package = op_package_name.unwrap_or_default();
        let accounts = self.accounts_as_user_for_package(
            account_type,
            user_id,
            package,
            None,
            package,
            false,
        )?;
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsAsUser");
        Ok(Some(accounts.into_iter().map(Some).collect()))
    }

    fn r#getAccountsByTypeForPackage(
        &self,
        account_type: Option<&str>,
        package_name: Option<&str>,
        op_package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<Account>>>> {
        let uid = ThreadState::get_calling_uid();
        self.check_package(uid, op_package_name)?;
        let package = package_name.unwrap_or_default();
        let Some(package_uid) = self.package_uid(package) else {
            atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByTypeForPackage (no package)");
            return Ok(Some(Vec::new()));
        };
        let system = Core::is_system(uid);
        // an unmanaged type shows nothing to a non-system caller (:4782-4795)
        if !system && account_type.is_some_and(|t| !self.managed(uid, t)) {
            atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByTypeForPackage (not managed)");
            return Ok(Some(Vec::new()));
        }
        let include_managed_not_visible = system || account_type.is_some();
        let accounts = self.accounts_as_user_for_package(
            account_type,
            i32::try_from(permission::user_id(uid)).unwrap_or(0),
            package,
            Some(package_uid),
            op_package_name.unwrap_or_default(),
            include_managed_not_visible,
        )?;
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByTypeForPackage");
        Ok(Some(accounts.into_iter().map(Some).collect()))
    }

    fn r#getAccountsForPackage(
        &self,
        package_name: Option<&str>,
        uid: i32,
        op_package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<Account>>>> {
        let caller = ThreadState::get_calling_uid();
        if !Core::is_system(caller) {
            return Err(security(format!(
                "getAccountsForPackage() called from unauthorized uid {caller} with uid={uid}"
            )));
        }
        let accounts = self.accounts_as_user_for_package(
            None,
            i32::try_from(permission::user_id(caller)).unwrap_or(0),
            package_name.unwrap_or_default(),
            u32::try_from(uid).ok(),
            op_package_name.unwrap_or_default(),
            true,
        )?;
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsForPackage");
        Ok(Some(accounts.into_iter().map(Some).collect()))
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
        self.r#addAccountExplicitlyWithVisibility(account, password, extras, None, op_package_name)
    }

    fn r#addAccountExplicitlyWithVisibility(
        &self,
        account: Option<&Account>,
        password: Option<&str>,
        extras: Option<&Bundle>,
        visibility: Option<&Map>,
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
        atl_diag::answered(ACCOUNT_MANAGER, "addAccountExplicitlyWithVisibility");
        if !self.adds {
            log(format_args!("account: add dropped (--no-account-add)"));
            return Ok(false);
        }
        let visibility = visibility_entries(visibility);
        Ok(self.add_account_internal(account, password, extras, uid, &visibility))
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
        atl_diag::answered(ACCOUNT_MANAGER, "removeAccountExplicitly");
        Ok(self.remove_account_internal(account))
    }

    /// removeAccountAsUser (:2334-2430): the caller must manage the type or be the system (a profile owner and the REMOVE_ACCOUNTS split are not modelled); the authenticator is asked getAccountRemovalAllowed and
    /// the account goes when it answers booleanResult true without a KEY_INTENT (RemoveAccountSession.onResult :2493-2515); its answer is the caller's.
    fn r#removeAccountAsUser(
        &self,
        response: Option<&Strong<dyn IAccountManagerResponse>>,
        account: Option<&Account>,
        _expect_activity_launch: bool,
        user_id: i32,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| illegal_argument("account cannot be null"))?;
        let response = response
            .ok_or_else(|| illegal_argument("response cannot be null"))?
            .clone();
        let uid = ThreadState::get_calling_uid();
        if self.cross_user(uid, user_id) {
            return Err(security(format!(
                "User {} tying remove account for {user_id}",
                permission::user_id(uid)
            )));
        }
        if !self.managed_or_system(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot remove accounts of type: {}",
                account.r#type
            )));
        }
        atl_diag::answered(ACCOUNT_MANAGER, "removeAccountAsUser");
        let Some((target, _)) = self.authenticator(&account.r#type) else {
            relay(
                &response,
                Reply::Error(ERROR_BAD_ARGUMENTS, "account type not found".to_owned()),
            );
            return Ok(());
        };
        let account = plain(account);
        let core = self.0.clone();
        let asked = account.clone();
        let done: Done = Box::new(move |reply| {
            if let Reply::Result(bundle) = &reply
                && has_key(bundle, KEY_BOOLEAN_RESULT)
                && !has_key(bundle, KEY_INTENT)
                && bundle_flag(bundle, KEY_BOOLEAN_RESULT)
            {
                core.remove_account_internal(&asked);
            }
            relay(&response, reply);
        });
        account_session::start(
            &self.sessions,
            target,
            Call::RemoveAccount { account },
            done,
        );
        Ok(())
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
        Ok(locked(&self.store).password(&account.name, &account.r#type))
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
        Ok(locked(&self.store).user_data(&account.name, &account.r#type, key))
    }

    fn r#setPassword(
        &self,
        account: Option<&Account>,
        password: Option<&str>,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set secrets for accounts of type: {}",
                account.r#type
            )));
        }
        self.set_password_internal(account, password);
        Ok(())
    }

    fn r#clearPassword(&self, account: Option<&Account>) -> binder::Result<()> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot clear passwords for accounts of type: {}",
                account.r#type
            )));
        }
        self.set_password_internal(account, None);
        Ok(())
    }

    fn r#setUserData(
        &self,
        account: Option<&Account>,
        key: Option<&str>,
        value: Option<&str>,
    ) -> binder::Result<()> {
        let key = key.ok_or_else(|| illegal_argument("key is null"))?;
        let account = account.ok_or_else(|| illegal_argument("account is null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set user data for accounts of type: {}",
                account.r#type
            )));
        }
        // setUserdataInternal (:2944-2975): an unknown account changes nothing; the extra is inserted, or updated when the key exists
        log(format_args!(
            "account: setUserData key {key} on {}",
            masked(&account.name)
        ));
        locked(&self.store).atomically(|s| {
            let id = s.find_de_account_id(&account.name, &account.r#type)?;
            match s.find_extras_id_by_account_id(id, key) {
                Some(extras) => s.update_extra(extras, value).then_some(()),
                None => s.insert_extra(id, key, value).then_some(()),
            }
        });
        Ok(())
    }

    fn r#peekAuthToken(
        &self,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
    ) -> binder::Result<Option<String>> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let token_type =
            auth_token_type.ok_or_else(|| null_pointer("authTokenType cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot peek the authtokens associated with accounts of type: {}",
                account.r#type
            )));
        }
        Ok(locked(&self.store).auth_token(&account.name, &account.r#type, token_type))
    }

    fn r#setAuthToken(
        &self,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
        auth_token: Option<&str>,
    ) -> binder::Result<()> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let token_type =
            auth_token_type.ok_or_else(|| null_pointer("authTokenType cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot set auth tokens associated with accounts of type: {}",
                account.r#type
            )));
        }
        save_auth_token(&self.store, account, token_type, auth_token);
        Ok(())
    }

    fn r#invalidateAuthToken(
        &self,
        account_type: Option<&str>,
        auth_token: Option<&str>,
    ) -> binder::Result<()> {
        let account_type =
            account_type.ok_or_else(|| null_pointer("accountType cannot be null"))?;
        let auth_token = auth_token.ok_or_else(|| null_pointer("authToken cannot be null"))?;
        // AOSP (:2629-2660) checks no caller: any app invalidates a token it holds, for accounts of any type
        let uid = ThreadState::get_calling_uid();
        if self.invalidate_owner_check && !self.managed(uid, account_type) {
            return Err(security(format!(
                "uid {uid} cannot invalidate authtokens of accounts of type: {account_type}"
            )));
        }
        locked(&self.store).atomically(|s| {
            for row in s.find_authtoken_for_all_accounts(account_type, auth_token) {
                s.delete_auth_token(row.id);
            }
            Some(())
        });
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
                "uid {uid} cannot get secrets for accounts of type: {}",
                account.r#type
            )));
        }
        Ok(self.set_account_visibility_notify(account, package, new_visibility, uid))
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
                "uid {uid} cannot get secrets for accounts of type: {}",
                account.r#type
            )));
        }
        let store = locked(&self.store);
        // the two legacy keys answer their stored value, else the user-managed default (:645-659)
        for (key, default) in [
            (
                PACKAGE_NAME_KEY_LEGACY_VISIBLE,
                VISIBILITY_USER_MANAGED_VISIBLE,
            ),
            (
                PACKAGE_NAME_KEY_LEGACY_NOT_VISIBLE,
                VISIBILITY_USER_MANAGED_NOT_VISIBLE,
            ),
        ] {
            if package == key {
                return Ok(match Core::stored_visibility(&store, account, key) {
                    VISIBILITY_UNDEFINED => default,
                    value => value,
                });
            }
        }
        if !self.can_caller_access_package(package, uid) {
            return Ok(VISIBILITY_NOT_VISIBLE);
        }
        Ok(self.resolve_visibility(&store, account, package))
    }

    /// getAccountsAndVisibilityForPackage (:527-556): the system for every type, a caller for the types it manages; `account_type` None is the system's alone.
    fn r#getAccountsAndVisibilityForPackage(
        &self,
        package_name: Option<&str>,
        account_type: Option<&str>,
    ) -> binder::Result<Option<Map>> {
        let uid = ThreadState::get_calling_uid();
        let package = package_name.unwrap_or_default();
        let system = Core::is_system(uid);
        let managed_types = self.types_for_caller(uid, system);
        if account_type.is_some_and(|t| !managed_types.iter().any(|m| m == t))
            || (account_type.is_none() && !system)
        {
            return Err(security(format!(
                "getAccountsAndVisibilityForPackage() called from unauthorized uid {uid} with packageName={package}"
            )));
        }
        let types = match account_type {
            Some(t) => vec![t.to_owned()],
            None => managed_types,
        };
        let mut map = Map::default();
        if !self.can_caller_access_package(package, uid) {
            log(format_args!(
                "account: getAccountsAndVisibilityForPackage: package {package} not found"
            ));
        } else {
            let store = locked(&self.store);
            for (account, (visibility, _)) in self.accounts_with_visibility(&store, package, &types)
            {
                map.entries
                    .push((MapValue::Account(account), MapValue::Integer(visibility)));
            }
        }
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsAndVisibilityForPackage");
        Ok(Some(map))
    }

    /// getPackagesAndVisibilityForAccount (:583-607): the values stored for the account, package -> value.
    fn r#getPackagesAndVisibilityForAccount(
        &self,
        account: Option<&Account>,
    ) -> binder::Result<Option<Map>> {
        let account = account.ok_or_else(|| null_pointer("account cannot be null"))?;
        let uid = ThreadState::get_calling_uid();
        if !self.managed_or_system(uid, &account.r#type) {
            return Err(security(format!(
                "uid {uid} cannot get secrets for account {}",
                masked(&account.name)
            )));
        }
        let values = locked(&self.store)
            .find_all_visibility_values_for_account(&account.name, &account.r#type);
        atl_diag::answered(ACCOUNT_MANAGER, "getPackagesAndVisibilityForAccount");
        Ok(Some(Map {
            entries: values
                .into_iter()
                .map(|(p, v)| (MapValue::String(Some(p)), MapValue::Integer(v)))
                .collect(),
        }))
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
        let granted = custom || self.permission_granted(uid, &account, Some(&token_type));
        if !custom && granted {
            let cached =
                locked(&self.store).auth_token(&account.name, &account.r#type, &token_type);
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
        let features = features.map(<[_]>::to_vec).unwrap_or_default();
        let call = Call::HasFeatures {
            account,
            features: features.clone(),
        };
        let uid = ThreadState::get_calling_uid();
        let done: Done = Box::new(move |reply| {
            log_features("hasFeatures", Some(uid), &features, &reply);
            relay(&response, reply);
        });
        account_session::start(&self.sessions, target, call, done);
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
        atl_diag::answered(ACCOUNT_MANAGER, "getAccountsByFeatures");
        let account_type = account_type.ok_or_else(|| illegal_argument("accountType is null"))?;
        let accounts = if self.authenticator_types().iter().any(|t| t == account_type) {
            self.visible_accounts(
                "getAccountsByFeatures",
                ThreadState::get_calling_uid(),
                op_package_name.unwrap_or_default(),
                &[account_type.to_owned()],
                false,
            )
        } else {
            Vec::new()
        };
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

    /// updateAppPermission (:6168-6182): the system alone; a grant is a row for (account, token type, uid), read by `permission_granted`.
    fn r#updateAppPermission(
        &self,
        account: Option<&Account>,
        auth_token_type: Option<&str>,
        uid: i32,
        value: bool,
    ) -> binder::Result<()> {
        let caller = ThreadState::get_calling_uid();
        if !Core::is_system(caller) {
            return Err(security(String::new()));
        }
        let (Some(account), Some(token_type), Ok(uid)) =
            (account, auth_token_type, u32::try_from(uid))
        else {
            log(format_args!(
                "account: updateAppPermission called with invalid arguments"
            ));
            return Ok(());
        };
        atl_diag::answered(ACCOUNT_MANAGER, "updateAppPermission");
        let store = locked(&self.store);
        if let Some(id) = store.find_de_account_id(&account.name, &account.r#type) {
            if value {
                store.insert_grant(id, token_type, uid);
            } else {
                store.delete_grants_by_account_id_auth_token_type_and_uid(id, token_type, uid);
            }
        }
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
                .or_insert(Listener { count: 1 });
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
    let done: Done = Box::new(move |reply| {
        log_features("getAccountsByFeatures", None, &scan.features, &reply);
        match reply {
            Reply::Result(bundle) => {
                if bundle_flag(&bundle, KEY_BOOLEAN_RESULT) {
                    scan.matched.push(account);
                }
                scan_features(next, response, scan);
            }
            error => relay(&response, error),
        }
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
    let texts = bundle.texts().unwrap_or_default().entries;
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
        let account = Account {
            name,
            r#type: kind,
            access_id: None,
        };
        save_auth_token(store, &account, token_type, Some(&token));
    }
    Reply::Result(bundle)
}

/// What an authenticator answered to a hasFeatures session: the feature names and the boolean, not the account. An error is the session's own line.
fn log_features(call: &str, uid: Option<u32>, features: &[Option<String>], reply: &Reply) {
    if let Reply::Result(bundle) = reply {
        let features: Vec<&str> = features.iter().flatten().map(String::as_str).collect();
        log(format_args!(
            "account {call}: uid {uid:?} features {features:?}: {}",
            bundle_flag(bundle, KEY_BOOLEAN_RESULT)
        ));
    }
}

/// A Bool value under `key` (booleanResult).
fn bundle_flag(bundle: &Bundle, key: &str) -> bool {
    bundle.entries().is_ok_and(|entries| {
        entries
            .iter()
            .any(|(k, v)| k == key && matches!(v, Value::Bool(true)))
    })
}

impl Accounts {
    /// AccountManagerInternal.hasAccountAccess(account, uid) (AccountManagerService.java:4271-4292), for the uid's package with the oldest target SDK: any token grant, or a visibility the user or the authenticator gave.
    pub fn has_access(&self, account: &Account, uid: u32) -> bool {
        let packages = self.0.packages.snapshot();
        let Some(package) = packages
            .by_app_id(permission::app_id(uid))
            .min_by_key(|p| p.app().target_sdk_version)
        else {
            return false;
        };
        self.0.permission_granted(uid, account, None)
            || is_visible(self.0.resolve_visibility(
                &locked(&self.0.store),
                account,
                package.name(),
            ))
    }

    /// Every account of the user (AccountManager.getAccountsAsUser as the system).
    pub fn all(&self) -> Vec<Account> {
        locked(&self.0.store)
            .find_all_de_accounts()
            .into_iter()
            .map(|r| Account {
                name: r.name,
                r#type: r.account_type,
                access_id: None,
            })
            .collect()
    }

    /// `told` runs after each LOGIN_ACCOUNTS_CHANGED.
    pub fn on_changed(&self, told: impl Fn() + Send + Sync + 'static) {
        locked(&self.0.changed).push(Arc::new(Box::new(told)));
    }

    /// The `account` binder, for `addService`.
    pub fn binder(&self) -> SpIBinder {
        BnAccountManager::new_binder(
            AccountService(Arc::clone(&self.0)),
            BinderFeatures::default(),
        )
        .as_binder()
    }
}

/// The accounts. `system_dir` is the services state dir the databases lie below (None: the accounts stand in memory only); `activity` sends the change broadcasts.
pub fn new(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
    system_dir: Option<PathBuf>,
    adds: bool,
    invalidate_owner_check: bool,
) -> Accounts {
    let sessions = Sessions::new(activity.clone(), packages.clone());
    Accounts(Arc::new(Core {
        packages,
        permissions,
        activity,
        listeners: Mutex::new(HashMap::new()),
        store: Arc::new(Mutex::new(Store::open(system_dir.as_deref(), USER))),
        sessions,
        adds,
        invalidate_owner_check,
        changed: Mutex::new(Vec::new()),
    }))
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

    /// The visibility Map an app hands addAccountExplicitlyWithVisibility: String -> Integer entries are read, any other shape is skipped (expected values are the entries written here).
    #[test]
    fn visibility_map_entries_read_string_to_integer_only() {
        let map = Map {
            entries: vec![
                (
                    MapValue::String(Some("org.a".to_owned())),
                    MapValue::Integer(1),
                ),
                (
                    MapValue::String(Some("org.b".to_owned())),
                    MapValue::Integer(3),
                ),
                (MapValue::String(Some("org.c".to_owned())), MapValue::Null),
                (MapValue::Null, MapValue::Integer(2)),
            ],
        };
        assert_eq!(
            visibility_entries(Some(&map)),
            [("org.a".to_owned(), 1), ("org.b".to_owned(), 3)]
        );
        assert!(visibility_entries(None).is_empty());
    }

    #[test]
    fn masked_names_show_no_name() {
        assert_eq!(masked("someone@example.test"), "s*(20)");
        assert_eq!(masked(""), "*(0)");
    }

    #[test]
    fn java_length_counts_utf16_units() {
        assert_eq!(java_len("abc"), 3);
        assert_eq!(java_len("\u{1F600}"), 2);
    }
}
