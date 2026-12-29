// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `content` service (ContentResolver.CONTENT_SERVICE_NAME, ContentResolver.java:3925): the converter's IContentService stub over ContentService.java's observer registry. Which observers
//! hear a notification is observer_rules.rs; this keeps the registrations and dispatches. Dispatch is one onChangeEtc per observer, as ContentService.ObserverCollector.dispatch does, but at once:
//! AOSP delays it for background processes, and ATL has no process states. The sync settings are SyncStorageEngine's (sync_settings.rs) over the installed sync adapters (Packages::sync_adapters). No SyncManager runs: NOTIFY_SYNC_TO_NETWORK is counted; a sync request, from requestSync, sync,
//! syncAsUser or a setting switched on, is checked as AOSP checks it and then counted `unimplemented` at the hand-over; so nothing is ever active or pending and no authority has a status. Periodic syncs and the cancel calls answer UNKNOWN_TRANSACTION. Provider access (ActivityManagerInternal.checkContentProviderAccess) is not checked: the M2 services keep no provider table, so any authority is accepted.
//! A dead observer's death recipient only sets a flag, and its entry leaves on the next read of the list. A recipient must not be dropped inside its own callback: dropping it gives up the
//! callback's cookie.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::content::IContentService::{
    BnContentService, EnforcePermission, IContentService,
};
use atl_aidl::aidl::android::content::ISyncStatusObserver::ISyncStatusObserver;
use atl_aidl::aidl::android::database::IContentObserver::IContentObserver;
use atl_parcelables::android::accounts::Account;
use atl_parcelables::android::content::{
    ComponentName, SyncAdapterType, SyncInfo, SyncRequest, SyncStatusInfo,
};
use atl_parcelables::android::net::Uri;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::content::Intent::Intent;
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, FromIBinder, IBinder, Interface, SpIBinder,
    Status, StatusCode, Strong, ThreadState,
};

use crate::account::Accounts;
use crate::activity::ActivityManager;
use crate::observer_rules::{Watch, segments};
use crate::packages::{PackageTable, Permissions};
use crate::sync_settings::{EndPoint, NOT_SYNCABLE, SYNCABLE, SyncSettings};
use atl_services_types::permission::{self, ROOT_UID, SHELL_UID, SYSTEM_UID};

/// The interface name counters use.
const INTERFACE: &str = "IContentService";
/// ContentResolver.NOTIFY_SYNC_TO_NETWORK (ContentResolver.java:675).
const NOTIFY_SYNC_TO_NETWORK: i32 = 1 << 0;
/// UserHandle.USER_CURRENT (UserHandle.java:61): the caller's user.
const USER_CURRENT: i32 = -2;
/// ContentService.enforceCrossUserPermission's permission for another user, and syncAsUser's for a periodic request.
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
const WRITE_SYNC_SETTINGS: &str = "android.permission.WRITE_SYNC_SETTINGS";
/// ContentResolver.SYNC_VIRTUAL_EXTRAS_EXEMPTION_FLAG (ContentResolver.java:247).
const SYNC_VIRTUAL_EXTRAS_EXEMPTION_FLAG: &str = "v_exemption";
const READ_SYNC_SETTINGS: &str = "android.permission.READ_SYNC_SETTINGS";
const READ_SYNC_STATS: &str = "android.permission.READ_SYNC_STATS";
/// ContentResolver.SYNC_OBSERVER_TYPE_SETTINGS (ContentResolver.java): the listener mask bit of a settings change.
const SYNC_OBSERVER_TYPE_SETTINGS: i32 = 1 << 0;
/// ContentResolver.ACTION_SYNC_CONN_STATUS_CHANGED: the master switch changed.
const ACTION_SYNC_CONN_STATUS_CHANGED: &str = "com.android.sync.SYNC_CONN_STATUS_CHANGED";
/// The first target SDK ContentService checks the account access of (ACCOUNT_ACCESS_CHECK_CHANGE_ID, EnabledAfter S_V2) and the authority access of (AUTHORITY_ACCESS_CHECK_CHANGE_ID, EnabledAfter TIRAMISU).
const ACCOUNT_ACCESS_SDK: i32 = 33;
const AUTHORITY_ACCESS_SDK: i32 = 34;

/// One registration: the observer's binder, what it watches, and the death link that sets `dead`. The recipient is held here so the link lasts as long as the entry.
struct Entry {
    observer: SpIBinder,
    watch: Watch,
    dead: Arc<AtomicBool>,
    _death: DeathRecipient,
}

fn alive(entry: &Entry) -> bool {
    !entry.dead.load(Ordering::Acquire)
}

/// One status listener (SyncStorageEngine.mChangeListeners, a RemoteCallbackList): who registered it, for which changes.
struct StatusListener {
    observer: Strong<dyn ISyncStatusObserver>,
    uid: u32,
    mask: i32,
    dead: Arc<AtomicBool>,
    _death: DeathRecipient,
}

/// ContentService's mRootNode, flattened: the registrations in the order they were made.
struct ContentService {
    permissions: Arc<Permissions>,
    observers: Mutex<Vec<Entry>>,
    packages: Arc<PackageTable>,
    activity: ActivityManager,
    accounts: Accounts,
    /// shared with the account service's change callback
    settings: Arc<Mutex<SyncSettings>>,
    status_listeners: Mutex<Vec<StatusListener>>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn thrown<T>(code: ExceptionCode, message: &str) -> binder::Result<T> {
    Err(Status::new_exception_str(code, Some(message)))
}

fn calling_user() -> i32 {
    permission::user_id(ThreadState::get_calling_uid()) as i32
}

/// setSyncAutomatically / setIsSyncable / getSyncStatus: `TextUtils.isEmpty(authority)` is an IllegalArgumentException.
fn non_empty(authority: Option<&str>) -> binder::Result<&str> {
    match authority {
        Some(a) if !a.is_empty() => Ok(a),
        _ => thrown(
            ExceptionCode::ILLEGAL_ARGUMENT,
            "Authority must not be empty",
        ),
    }
}

/// An account argument AOSP dereferences.
fn non_null(account: Option<&Account>) -> binder::Result<&Account> {
    match account {
        Some(a) => Ok(a),
        None => thrown(ExceptionCode::NULL_POINTER, "account is null"),
    }
}

fn end_point(user: i32, account: &Account, authority: &str) -> EndPoint {
    EndPoint {
        user,
        name: account.name.clone(),
        account_type: account.r#type.clone(),
        authority: authority.to_owned(),
    }
}

impl Interface for ContentService {}

impl ContentService {
    fn registry(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.observers.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// ContentService.handleIncomingUser for the user a call names. The caller's own user and USER_CURRENT need no permission; another user, or USER_ALL, needs a system or root caller
/// (INTERACT_ACROSS_USERS_FULL's holders here).
fn resolve_user(requested: i32, caller_uid: u32) -> binder::Result<i32> {
    let own = permission::user_id(caller_uid) as i32;
    if requested == USER_CURRENT || requested == own {
        return Ok(own);
    }
    if permission::is_system_or_root(caller_uid) {
        return Ok(requested);
    }
    Err(Status::new_exception_str(
        ExceptionCode::SECURITY,
        Some(format!("uid {caller_uid} may not act for user {requested}")),
    ))
}

impl IContentService for ContentService {
    /// @EnforcePermission: root / system, or a caller whose install-time grants hold the permissions (Permissions::holds, rule A).
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        // the AIDL names a Manifest constant (`READ_SYNC_STATS`); AIDL's Java backend enforces the constant's value
        let perms: Vec<String> = perms
            .iter()
            .map(|p| format!("android.permission.{p}"))
            .collect();
        let perms: Vec<&str> = perms.iter().map(String::as_str).collect();
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), &perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    /// ContentService.registerContentObserver (:365-400). A null URI or observer is an IllegalArgumentException. The death link is set before the registration is kept, so a dead
    /// observer is refused rather than kept.
    fn r#registerContentObserver(
        &self,
        uri: Option<&Uri>,
        notify_for_descendants: bool,
        observer: Option<&Strong<dyn IContentObserver>>,
        user_handle: i32,
        _target_sdk_version: i32,
    ) -> binder::Result<()> {
        let (Some(uri), Some(observer)) = (uri, observer) else {
            atl_diag::refused(INTERFACE, "registerContentObserver (null uri or observer)");
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("You must pass a valid uri and observer".to_owned()),
            ));
        };
        let user = resolve_user(user_handle, ThreadState::get_calling_uid())?;
        let dead = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dead);
        let mut death = DeathRecipient::new(move || flag.store(true, Ordering::Release));
        let mut binder = observer.as_binder();
        binder
            .link_to_death(&mut death)
            .map_err(|_| Status::from(StatusCode::DEAD_OBJECT))?;
        let entry = Entry {
            observer: binder,
            watch: Watch::new(&uri.0, notify_for_descendants, user),
            dead,
            _death: death,
        };
        let mut list = self.registry();
        list.retain(alive);
        list.push(entry);
        Ok(())
    }

    /// ContentService.unregisterContentObserver (:409): every registration of this observer goes.
    fn r#unregisterContentObserver(
        &self,
        observer: Option<&Strong<dyn IContentObserver>>,
    ) -> binder::Result<()> {
        let Some(observer) = observer else {
            atl_diag::refused(INTERFACE, "unregisterContentObserver (null observer)");
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("You must pass a valid observer".to_owned()),
            ));
        };
        let binder = observer.as_binder();
        self.registry().retain(|e| alive(e) && e.observer != binder);
        Ok(())
    }

    /// ContentService.notifyChange (:428-...). Each URI reaches the observers registered at it or above it, for the target user, and each observer gets one onChangeEtc with the URIs it
    /// heard. The notifier hears its own changes only when it asked to. NOTIFY_SYNC_TO_NETWORK would schedule a sync: counted, not kept.
    fn r#notifyChange(
        &self,
        uris: Option<&[Option<Uri>]>,
        observer: Option<&Strong<dyn IContentObserver>>,
        observer_wants_self_notifications: bool,
        flags: i32,
        user_handle: i32,
        _target_sdk_version: i32,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        let target = resolve_user(user_handle, ThreadState::get_calling_uid())?;
        if (flags & NOTIFY_SYNC_TO_NETWORK) != 0 {
            atl_diag::answered(
                INTERFACE,
                "notifyChange sync to network (not kept: no SyncManager)",
            );
        }
        let notifier = observer.map(|o| o.as_binder());
        // (observer, whether it is the notifier, the URIs it hears), in the order each first heard one
        let mut heard: Vec<(SpIBinder, bool, Vec<Uri>)> = Vec::new();
        {
            let mut list = self.registry();
            list.retain(alive);
            for uri in uris.unwrap_or_default() {
                let Some(uri) = uri else {
                    atl_diag::refused(INTERFACE, "notifyChange (null uri)");
                    continue;
                };
                let notified = segments(&uri.0);
                for entry in list.iter() {
                    let self_change = notifier.as_ref() == Some(&entry.observer);
                    if self_change && !observer_wants_self_notifications {
                        continue;
                    }
                    if !entry.watch.hears(&notified, flags, target) {
                        continue;
                    }
                    match heard
                        .iter_mut()
                        .find(|(o, s, _)| *o == entry.observer && *s == self_change)
                    {
                        Some((_, _, got)) => got.push(uri.clone()),
                        None => {
                            heard.push((entry.observer.clone(), self_change, vec![uri.clone()]))
                        }
                    }
                }
            }
        }
        for (observer, self_change, got) in heard {
            let Ok(proxy) = <dyn IContentObserver as FromIBinder>::try_from(observer) else {
                atl_diag::refused(INTERFACE, "notifyChange (not an IContentObserver)");
                continue;
            };
            let got: Vec<Option<Uri>> = got.into_iter().map(Some).collect();
            // oneway: only a dead observer fails here, and its entry leaves on the next read of the list
            let _ = proxy.r#onChangeEtc(self_change, Some(got.as_slice()), flags, target);
        }
        Ok(())
    }

    /// ContentService.requestSync (:610-): the extras must hold only the kinds ContentResolver.validateSyncExtrasBundle allows (an app's Bundle came through ContentResolver.requestSync, which validated it
    /// already), then the shared checks and the (unmodelled) SyncManager.
    fn r#requestSync(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        extras: Option<&Bundle>,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        let user = permission::user_id(ThreadState::get_calling_uid()) as i32;
        if !self.has_access(account, authority) {
            return Ok(());
        }
        self.schedule_sync(user, extras, false)
    }

    /// ContentService.sync (:650): syncAsUser for the caller's own user.
    fn r#sync(
        &self,
        request: Option<&SyncRequest>,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        let user = permission::user_id(ThreadState::get_calling_uid()) as i32;
        self.sync_request(request, user)
    }

    /// ContentService.syncAsUser (:669).
    fn r#syncAsUser(
        &self,
        request: Option<&SyncRequest>,
        user_id: i32,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        self.sync_request(request, user_id)
    }

    fn r#getSyncAdapterTypes(&self) -> binder::Result<Option<Vec<Option<SyncAdapterType>>>> {
        self.r#getSyncAdapterTypesAsUser(calling_user())
    }

    /// SyncManager.getSyncAdapterTypes: the adapters of the packages the caller can see.
    fn r#getSyncAdapterTypesAsUser(
        &self,
        user: i32,
    ) -> binder::Result<Option<Vec<Option<SyncAdapterType>>>> {
        self.enforce_user(user)?;
        let uid = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        let types = packages.sync_adapters().into_iter();
        Ok(Some(
            types
                .filter(|(p, _)| packages.visible(uid, p.name()).is_some())
                .map(|(_, a)| Some(a.clone()))
                .collect(),
        ))
    }

    fn r#getSyncAdapterPackagesForAuthorityAsUser(
        &self,
        authority: Option<&str>,
        user: i32,
    ) -> binder::Result<Option<Vec<Option<String>>>> {
        self.enforce_user(user)?;
        let found = self.adapter_packages(
            authority.unwrap_or_default(),
            ThreadState::get_calling_uid(),
        );
        Ok(Some(found.into_iter().map(Some).collect()))
    }

    fn r#getSyncAdapterPackageAsUser(
        &self,
        account_type: Option<&str>,
        authority: Option<&str>,
        user: i32,
    ) -> binder::Result<Option<String>> {
        self.enforce_user(user)?;
        let (Some(account_type), Some(authority)) = (account_type, authority) else {
            return Ok(None);
        };
        let uid = ThreadState::get_calling_uid();
        Ok(self
            .adapter_package(account_type, authority)
            .filter(|p| self.packages.snapshot().visible(uid, p).is_some()))
    }

    fn r#getSyncAutomatically(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
    ) -> binder::Result<bool> {
        self.r#getSyncAutomaticallyAsUser(account, authority, calling_user())
    }

    fn r#getSyncAutomaticallyAsUser(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        user: i32,
    ) -> binder::Result<bool> {
        self.enforce_user(user)?;
        self.enforce(
            READ_SYNC_SETTINGS,
            "no permission to read the sync settings",
        )?;
        if !self.has_access(account, authority) {
            return Ok(false);
        }
        let settings = locked(&self.settings);
        Ok(match (account, authority) {
            (Some(account), Some(a)) => settings.automatic(&end_point(user, account, a)),
            (Some(_), None) => false,
            (None, a) => settings.any_automatic(user, a),
        })
    }

    fn r#setSyncAutomatically(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        sync: bool,
    ) -> binder::Result<()> {
        self.r#setSyncAutomaticallyAsUser(account, authority, sync, calling_user())
    }

    fn r#setSyncAutomaticallyAsUser(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        sync: bool,
        user: i32,
    ) -> binder::Result<()> {
        let authority = non_empty(authority)?;
        self.enforce(
            WRITE_SYNC_SETTINGS,
            "no permission to write the sync settings",
        )?;
        self.enforce_user(user)?;
        if !self.has_access(account, Some(authority)) {
            return Ok(());
        }
        let at = end_point(user, non_null(account)?, authority);
        if locked(&self.settings).set_automatic(&at, sync) {
            self.setting_changed(&at, sync);
        }
        Ok(())
    }

    fn r#getIsSyncable(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
    ) -> binder::Result<i32> {
        self.r#getIsSyncableAsUser(account, authority, calling_user())
    }

    /// SyncManager.computeSyncable without the account-access and stopped checks: 0 without an adapter for the authority and the account's type, else the stored value.
    /// Its isAppStartModeDisabled check has no counterpart: no app is kept from starting here.
    fn r#getIsSyncableAsUser(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        user: i32,
    ) -> binder::Result<i32> {
        self.enforce_user(user)?;
        self.enforce(
            READ_SYNC_SETTINGS,
            "no permission to read the sync settings",
        )?;
        if !self.has_access(account, authority) {
            return Ok(NOT_SYNCABLE);
        }
        let account = non_null(account)?;
        let Some(authority) = authority else {
            return Ok(NOT_SYNCABLE);
        };
        if self.adapter_package(&account.r#type, authority).is_none() {
            return Ok(NOT_SYNCABLE);
        }
        Ok(locked(&self.settings).syncable(&end_point(user, account, authority)))
    }

    fn r#setIsSyncable(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        syncable: i32,
    ) -> binder::Result<()> {
        self.r#setIsSyncableAsUser(account, authority, syncable, calling_user())
    }

    fn r#setIsSyncableAsUser(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        syncable: i32,
        user: i32,
    ) -> binder::Result<()> {
        let authority = non_empty(authority)?;
        self.enforce_user(user)?;
        self.enforce(
            WRITE_SYNC_SETTINGS,
            "no permission to write the sync settings",
        )?;
        if !self.has_access(account, Some(authority)) {
            return Ok(());
        }
        let at = end_point(user, non_null(account)?, authority);
        if locked(&self.settings).set_syncable(&at, syncable) {
            self.setting_changed(&at, syncable >= SYNCABLE);
        }
        Ok(())
    }

    fn r#getMasterSyncAutomatically(&self) -> binder::Result<bool> {
        self.r#getMasterSyncAutomaticallyAsUser(calling_user())
    }

    fn r#getMasterSyncAutomaticallyAsUser(&self, user: i32) -> binder::Result<bool> {
        self.enforce_user(user)?;
        self.enforce(
            READ_SYNC_SETTINGS,
            "no permission to read the sync settings",
        )?;
        Ok(locked(&self.settings).master(user))
    }

    fn r#setMasterSyncAutomatically(&self, flag: bool) -> binder::Result<()> {
        self.r#setMasterSyncAutomaticallyAsUser(flag, calling_user())
    }

    fn r#setMasterSyncAutomaticallyAsUser(&self, flag: bool, user: i32) -> binder::Result<()> {
        self.enforce_user(user)?;
        self.enforce(
            WRITE_SYNC_SETTINGS,
            "no permission to write the sync settings",
        )?;
        if !locked(&self.settings).set_master(user, flag) {
            return Ok(());
        }
        if flag {
            hand_over(false);
        }
        self.report_change(SYNC_OBSERVER_TYPE_SETTINGS, None, user);
        let changed = Intent {
            action: Some(ACTION_SYNC_CONN_STATUS_CHANGED.to_owned()),
            ..Intent::default()
        };
        self.activity.broadcast_registered(&changed, None);
        Ok(())
    }

    /// No SyncManager, so no sync runs (READ_SYNC_STATS: the stub's @EnforcePermission).
    fn r#isSyncActive(
        &self,
        _account: Option<&Account>,
        _authority: Option<&str>,
        _cname: Option<&ComponentName>,
    ) -> binder::Result<bool> {
        Ok(false)
    }

    fn r#getCurrentSyncs(&self) -> binder::Result<Option<Vec<Option<SyncInfo>>>> {
        self.r#getCurrentSyncsAsUser(calling_user())
    }

    fn r#getCurrentSyncsAsUser(&self, user: i32) -> binder::Result<Option<Vec<Option<SyncInfo>>>> {
        self.enforce_user(user)?;
        self.enforce(READ_SYNC_STATS, "no permission to read the sync stats")?;
        Ok(Some(Vec::new()))
    }

    fn r#getSyncStatus(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        cname: Option<&ComponentName>,
    ) -> binder::Result<Option<SyncStatusInfo>> {
        self.r#getSyncStatusAsUser(account, authority, cname, calling_user())
    }

    /// SyncStorageEngine.getStatusByAuthority: null for an authority no sync was ever scheduled for, which is all of them.
    fn r#getSyncStatusAsUser(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        _cname: Option<&ComponentName>,
        user: i32,
    ) -> binder::Result<Option<SyncStatusInfo>> {
        non_empty(authority)?;
        self.enforce_user(user)?;
        self.enforce(READ_SYNC_STATS, "no permission to read the sync stats")?;
        if account.is_none() && self.has_access(None, authority) {
            return thrown(
                ExceptionCode::ILLEGAL_ARGUMENT,
                "Must call sync status with valid authority",
            );
        }
        Ok(None)
    }

    fn r#isSyncPending(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        cname: Option<&ComponentName>,
    ) -> binder::Result<bool> {
        self.enforce(READ_SYNC_STATS, "no permission to read the sync stats")?;
        self.r#isSyncPendingAsUser(account, authority, cname, calling_user())
    }

    fn r#isSyncPendingAsUser(
        &self,
        account: Option<&Account>,
        authority: Option<&str>,
        _cname: Option<&ComponentName>,
        user: i32,
    ) -> binder::Result<bool> {
        self.enforce_user(user)?;
        if (account.is_none() || authority.is_none()) && self.has_access(account, authority) {
            return thrown(
                ExceptionCode::ILLEGAL_ARGUMENT,
                "Invalid authority specified",
            );
        }
        Ok(false)
    }

    /// RemoteCallbackList.register: a binder registered again keeps one entry, the new one; a dead one is not kept.
    fn r#addStatusChangeListener(
        &self,
        mask: i32,
        callback: Option<&Strong<dyn ISyncStatusObserver>>,
    ) -> binder::Result<()> {
        let Some(callback) = callback else {
            return Ok(());
        };
        let dead = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dead);
        let mut death = DeathRecipient::new(move || flag.store(true, Ordering::Release));
        let mut binder = callback.as_binder();
        if binder.link_to_death(&mut death).is_err() {
            return Ok(());
        }
        let mut list = locked(&self.status_listeners);
        list.retain(|l| !l.dead.load(Ordering::Acquire) && l.observer.as_binder() != binder);
        list.push(StatusListener {
            observer: callback.clone(),
            uid: ThreadState::get_calling_uid(),
            mask,
            dead,
            _death: death,
        });
        Ok(())
    }

    fn r#removeStatusChangeListener(
        &self,
        callback: Option<&Strong<dyn ISyncStatusObserver>>,
    ) -> binder::Result<()> {
        if let Some(callback) = callback {
            let binder = callback.as_binder();
            locked(&self.status_listeners).retain(|l| l.observer.as_binder() != binder);
        }
        Ok(())
    }
}

impl ContentService {
    /// A SyncRequest as syncAsUser takes it: the cross-user check, then the extras and the request kind (a periodic one needs WRITE_SYNC_SETTINGS).
    fn sync_request(&self, request: Option<&SyncRequest>, user_id: i32) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        if permission::user_id(uid) as i32 != user_id
            && !self
                .permissions
                .holds(uid, &[INTERACT_ACROSS_USERS_FULL], false)
        {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "no permission to request sync as user: {user_id}: uid {uid} lacks {INTERACT_ACROSS_USERS_FULL}"
                )),
            ));
        }
        let Some(request) = request else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("syncAsUser: null SyncRequest"),
            ));
        };
        if !self.has_access(
            request.account_to_sync.as_ref(),
            request.authority.as_deref(),
        ) {
            return Ok(());
        }
        if request.is_periodic && !self.permissions.holds(uid, &[WRITE_SYNC_SETTINGS], false) {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "no permission to write the sync settings: uid {uid} lacks {WRITE_SYNC_SETTINGS}"
                )),
            ));
        }
        self.schedule_sync(user_id, request.extras.as_ref(), request.is_periodic)
    }

    /// What follows the access checks in ContentService: validateExtras (the exemption flag is for root, shell and system) and the hand-over. An extras body the codec cannot walk to its end counts as carrying the flag.
    fn schedule_sync(
        &self,
        _user_id: i32,
        extras: Option<&Bundle>,
        periodic: bool,
    ) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let exempt = extras.is_some_and(may_hold_exemption);
        if exempt && uid != ROOT_UID && uid != SHELL_UID && uid != SYSTEM_UID {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some("Invalid extras specified."),
            ));
        }
        hand_over(periodic);
        Ok(())
    }

    fn enforce(&self, permission: &str, what: &str) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        if self.permissions.holds(uid, &[permission], false) {
            return Ok(());
        }
        thrown(
            ExceptionCode::SECURITY,
            &format!("{what}: uid {uid} lacks {permission}"),
        )
    }

    /// enforceCrossUserPermission.
    fn enforce_user(&self, user: i32) -> binder::Result<()> {
        if calling_user() == user {
            return Ok(());
        }
        self.enforce(
            INTERACT_ACROSS_USERS_FULL,
            &format!("no permission for the sync settings of user {user}"),
        )
    }

    /// hasAccountAccess && hasAuthorityAccess for the caller: null or empty arguments pass; each check applies from its target SDK on (a compat change is on for a uid when every package of it targets that SDK, and for a
    /// uid without packages). A refused getter answers its negative value, a refused setter or request returns quietly.
    fn has_access(&self, account: Option<&Account>, authority: Option<&str>) -> bool {
        let uid = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        let sdk = packages
            .by_app_id(permission::app_id(uid))
            .map(|p| p.app().target_sdk_version)
            .min()
            .unwrap_or(i32::MAX);
        if let Some(account) = account
            && sdk >= ACCOUNT_ACCESS_SDK
            && !self.accounts.has_access(account, uid)
        {
            return false;
        }
        match authority {
            Some(a) if !a.is_empty() && sdk >= AUTHORITY_ACCESS_SDK => {
                !self.adapter_packages(a, uid).is_empty()
            }
            _ => true,
        }
    }

    /// SyncManager.getSyncAdapterPackagesForAuthorityAsUser: the packages `uid` can see that sync `authority`.
    fn adapter_packages(&self, authority: &str, uid: u32) -> Vec<String> {
        let packages = self.packages.snapshot();
        packages
            .sync_adapters()
            .into_iter()
            .filter(|(_, a)| a.authority.as_deref() == Some(authority))
            .filter(|(p, _)| packages.visible(uid, p.name()).is_some())
            .map(|(p, _)| p.name().to_owned())
            .collect()
    }

    /// The package of the adapter for (account type, authority).
    fn adapter_package(&self, account_type: &str, authority: &str) -> Option<String> {
        self.packages
            .snapshot()
            .sync_adapters()
            .into_iter()
            .find(|(_, a)| {
                a.authority.as_deref() == Some(authority)
                    && a.account_type.as_deref() == Some(account_type)
            })
            .map(|(p, _)| p.name().to_owned())
    }

    /// SyncStorageEngine.reportChange: each listener of the user that asked for `which` and can see `package`, the changed setting's adapter package (None: no filter).
    fn report_change(&self, which: i32, package: Option<&str>, user: i32) {
        let packages = self.packages.snapshot();
        let told: Vec<Strong<dyn ISyncStatusObserver>> = {
            let mut list = locked(&self.status_listeners);
            list.retain(|l| !l.dead.load(Ordering::Acquire));
            list.iter()
                .filter(|l| l.mask & which != 0 && permission::user_id(l.uid) as i32 == user)
                .filter(|l| package.is_none_or(|p| packages.visible(l.uid, p).is_some()))
                .map(|l| l.observer.clone())
                .collect()
        };
        for observer in told {
            // oneway: only a dead listener fails here, and it leaves on the next read of the list
            let _ = observer.r#onStatusChanged(which);
        }
    }

    /// The end of a changed per-authority setting: the sync request when it was switched on, then the listeners.
    fn setting_changed(&self, at: &EndPoint, on: bool) {
        if on {
            hand_over(false);
        }
        let package = self.adapter_package(&at.account_type, &at.authority);
        self.report_change(SYNC_OBSERVER_TYPE_SETTINGS, package.as_deref(), at.user);
    }
}

/// The hand-over of a sync request to the SyncManager, which does not run: counted, nothing is scheduled.
fn hand_over(periodic: bool) {
    atl_diag::unimplemented_api!(&format!(
        "{INTERFACE}.{} (no SyncManager)",
        if periodic {
            "updateOrAddPeriodicSync"
        } else {
            "scheduleSync"
        }
    ));
}

/// A new content service binder. `system_dir`: where the settings are stored (None: in memory only).
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
    accounts: Accounts,
    system_dir: Option<&Path>,
) -> SpIBinder {
    let exists = |all: &[Account], at: &EndPoint| {
        all.iter()
            .any(|a| a.name == at.name && a.r#type == at.account_type)
    };
    let settings = {
        let (all, packages) = (accounts.all(), packages.snapshot());
        SyncSettings::load(system_dir, |at| {
            exists(&all, at) && packages.has_provider(&at.authority)
        })
    };
    let settings = Arc::new(Mutex::new(settings));
    // SyncManager.updateRunningAccounts on LOGIN_ACCOUNTS_CHANGED: SyncStorageEngine.removeStaleAccounts
    accounts.on_changed({
        let (settings, accounts) = (Arc::clone(&settings), accounts.clone());
        move || {
            // the list is read under the settings' lock: of two changes at once the later list is applied last
            let mut settings = locked(&settings);
            let all = accounts.all();
            settings.retain(|at| exists(&all, at));
        }
    });
    BnContentService::new_binder(
        ContentService {
            permissions,
            observers: Mutex::new(Vec::new()),
            packages,
            activity,
            accounts,
            settings,
            status_listeners: Mutex::new(Vec::new()),
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

/// Whether sync extras carry the exemption flag, or could: true unless every entry was read and none is the flag.
fn may_hold_exemption(extras: &Bundle) -> bool {
    !extras.texts().is_ok_and(|t| {
        t.lost.is_none()
            && t.entries
                .iter()
                .all(|(k, _)| k != SYNC_VIRTUAL_EXTRAS_EXEMPTION_FLAG)
    })
}

#[cfg(test)]
mod tests {
    use binder::binder_impl::Parcel;

    use super::*;

    /// Extras of one entry under `key`, of writeValue kind 99 (no modelled form: the walk stops at it).
    fn unreadable(key: &str) -> Bundle {
        let mut p = Parcel::new();
        p.write(&1i32).expect("not null");
        let at = p.get_data_position();
        p.write(&0i32).expect("length");
        p.write(&atl_parcelables::codecs::android::os::Bundle::BUNDLE_MAGIC)
            .expect("magic");
        let start = p.get_data_position();
        p.write(&1i32).expect("count");
        p.write(&Some(key.to_owned())).expect("key");
        p.write(&99i32).expect("kind");
        let end = p.get_data_position();
        p.write(&0i32).expect("mHasIntent");
        p.set_data_position_checked(at).expect("seek");
        p.write(&(end - start)).expect("length");
        p.set_data_position_checked(0).expect("seek");
        p.read().expect("a Bundle")
    }

    #[test]
    fn exemption_flag_cannot_hide_behind_an_unreadable_value() {
        assert!(may_hold_exemption(&unreadable("a")));
        assert!(!may_hold_exemption(&Bundle::from_strings(&[("a", "b")])));
        assert!(may_hold_exemption(&Bundle::from_strings(&[(
            SYNC_VIRTUAL_EXTRAS_EXEMPTION_FLAG,
            "b"
        )])));
    }
}
