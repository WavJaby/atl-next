// SPDX-License-Identifier: MIT
//! The `content` service (ContentResolver.CONTENT_SERVICE_NAME, ContentResolver.java:3925): the converter's IContentService stub over ContentService.java's observer registry. Which observers
//! hear a notification is observer_rules.rs; this keeps the registrations and dispatches. Dispatch is one onChangeEtc per observer, as ContentService.ObserverCollector.dispatch does, but at once:
//! AOSP delays it for background processes, and ATL has no process states. Sync is not kept (the SyncManager does not run): NOTIFY_SYNC_TO_NETWORK is counted, the three requests (requestSync, sync,
//! syncAsUser) are validated as ContentService validates them and then counted `unimplemented` at the hand-over to the SyncManager, and every other sync method answers UNKNOWN_TRANSACTION. Provider access (ActivityManagerInternal.checkContentProviderAccess) is not checked: the M2 services keep no provider table, so any authority is accepted.
//! A dead observer's death recipient only sets a flag, and its entry leaves on the next read of the list. A recipient must not be dropped inside its own callback: dropping it gives up the
//! callback's cookie.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::content::IContentService::{
    BnContentService, EnforcePermission, IContentService,
};
use atl_aidl::aidl::android::database::IContentObserver::IContentObserver;
use atl_parcelables::android::accounts::Account;
use atl_parcelables::android::content::SyncRequest;
use atl_parcelables::android::net::Uri;
use atl_parcelables::android::os::Bundle;
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, FromIBinder, IBinder, Interface, SpIBinder,
    Status, StatusCode, Strong, ThreadState,
};

use crate::observer_rules::{Watch, segments};
use crate::packages::Permissions;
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

/// ContentService's mRootNode, flattened: the registrations in the order they were made.
struct ContentService {
    permissions: Arc<Permissions>,
    observers: Mutex<Vec<Entry>>,
    /// The test-only break `--net-sync-errors`: the sync requests answer BAD_VALUE, the status an undecodable SyncRequest answered.
    net_sync_errors: bool,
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
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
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
        _account: Option<&Account>,
        _authority: Option<&str>,
        extras: Option<&Bundle>,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        let user = permission::user_id(ThreadState::get_calling_uid()) as i32;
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
        if request.is_periodic
            && !self
                .permissions
                .holds(uid, &[WRITE_SYNC_SETTINGS], false)
        {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "no permission to write the sync settings: uid {uid} lacks {WRITE_SYNC_SETTINGS}"
                )),
            ));
        }
        self.schedule_sync(user_id, request.extras.as_ref(), request.is_periodic)
    }

    /// What follows hasAccountAccess / hasAuthorityAccess in ContentService: validateExtras (the exemption flag is for root, shell and system) and the hand-over to the SyncManager, which does not run: counted, nothing is
    /// scheduled. The two access checks only decide whether the SyncManager sees the request (a refusal returns quietly), so an engine-less service leaves them out. An extras body the codec cannot walk skips the flag check.
    fn schedule_sync(
        &self,
        _user_id: i32,
        extras: Option<&Bundle>,
        periodic: bool,
    ) -> binder::Result<()> {
        if self.net_sync_errors {
            return Err(StatusCode::BAD_VALUE.into());
        }
        let uid = ThreadState::get_calling_uid();
        let exempt = extras.is_some_and(|b| {
            b.texts()
                .is_ok_and(|keys| keys.iter().any(|(k, _)| k == SYNC_VIRTUAL_EXTRAS_EXEMPTION_FLAG))
        });
        if exempt && uid != ROOT_UID && uid != SHELL_UID && uid != SYSTEM_UID {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some("Invalid extras specified."),
            ));
        }
        atl_diag::unimplemented_api!(&format!(
            "{INTERFACE}.{} (no SyncManager)",
            if periodic {
                "updateOrAddPeriodicSync"
            } else {
                "scheduleSync"
            }
        ));
        Ok(())
    }
}

/// A new content service binder.
pub fn new_binder(permissions: Arc<Permissions>, net_sync_errors: bool) -> SpIBinder {
    BnContentService::new_binder(
        ContentService {
            permissions,
            observers: Mutex::new(Vec::new()),
            net_sync_errors,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
