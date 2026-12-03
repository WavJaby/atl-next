// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/pm/PackageMonitorCallbackHelper.java
//! IPackageManager.registerPackageMonitorCallback's callbacks (PackageManagerService.java:6547-6559 -> PackageMonitorCallbackHelper): each kept with its user and uid until unregistered or
//! its binder dies (RemoteCallbackList). A package event reaches each callback as `sendResult(Bundle{EXTRA_PACKAGE_MONITOR_CALLBACK_RESULT: intent})` (invokeCallback :276-285).
//! Events: what the services broadcast of the allowed actions (isAllowedCallbackAction :183-195): S3's PACKAGE_CHANGED (BroadcastHelper.java:987) and the boot publish's ADDED / REMOVED.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use atl_aidl::aidl::android::os::IRemoteCallback::IRemoteCallback;
use atl_parcelables::android::content::Intent;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::os::Bundle::Value;
use binder::{DeathRecipient, IBinder, SpIBinder, Strong};

/// PackageManager.EXTRA_PACKAGE_MONITOR_CALLBACK_RESULT (PackageManager.java:2985).
pub const EXTRA_RESULT: &str = "android.content.pm.extra.EXTRA_PACKAGE_MONITOR_CALLBACK_RESULT";
/// Intent.EXTRA_USER_HANDLE: doNotifyCallbacksByAction puts the user on every intent (:218).
const EXTRA_USER_HANDLE: &str = "android.intent.extra.user_handle";
/// UserHandle.USER_ALL / USER_CURRENT; the one user is 0 (handleIncomingUser resolves CURRENT to it).
const USER_ALL: i32 = -1;
const USER_CURRENT: i32 = -2;
const USER_SYSTEM: i32 = 0;
/// Process.SYSTEM_UID's app id: such a registrant passes every allow list (:238 isSameApp).
const SYSTEM_APP_ID: u32 = 1000;
const PER_USER_RANGE: u32 = 100_000;

/// isAllowedCallbackAction (:183-195).
const ALLOWED: [&str; 11] = [
    "android.intent.action.PACKAGE_ADDED",
    "android.intent.action.PACKAGE_REMOVED",
    "android.intent.action.PACKAGE_CHANGED",
    "android.intent.action.UID_REMOVED",
    "android.intent.action.PACKAGES_SUSPENDED",
    "android.intent.action.PACKAGES_UNSUSPENDED",
    "android.intent.action.EXTERNAL_APPLICATIONS_AVAILABLE",
    "android.intent.action.EXTERNAL_APPLICATIONS_UNAVAILABLE",
    "android.intent.action.PACKAGE_DATA_CLEARED",
    "android.intent.action.PACKAGE_RESTARTED",
    "android.intent.action.PACKAGE_UNSTOPPED",
];

/// One callback's delivery; the binder form is [`Strong<dyn IRemoteCallback>`], tests record.
pub trait Callback: Send + Sync {
    fn send(&self, data: &Bundle);
    /// identity for unregister (RemoteCallbackList keys by asBinder)
    fn key(&self) -> SpIBinder;
}

impl Callback for Strong<dyn IRemoteCallback> {
    fn send(&self, data: &Bundle) {
        // oneway; a dead callback is dropped by its death link (RemoteCallbackList), invokeCallback ignores the RemoteException
        let _ = self.sendResult(Some(data));
    }
    fn key(&self) -> SpIBinder {
        self.as_binder()
    }
}

struct Entry {
    callback: Arc<dyn Callback>,
    user: i32,
    uid: u32,
    registration: u64,
    _death: Option<DeathRecipient>,
}

#[derive(Default)]
struct Table {
    entries: Vec<Entry>,
    registrations: u64,
}

/// PackageMonitorCallbackHelper.mCallbacks.
#[derive(Default)]
pub struct PackageMonitors {
    table: Arc<Mutex<Table>>,
}

fn lock(t: &Mutex<Table>) -> MutexGuard<'_, Table> {
    // a poisoned table still holds whole entries
    t.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PackageMonitors {
    /// registerPackageMonitorCallback: RemoteCallbackList.register, which keeps one entry per binder (a second register of the same binder replaces its user and uid) and refuses a binder already dead.
    pub fn register(&self, callback: Arc<dyn Callback>, user: i32, uid: u32) -> binder::Result<()> {
        let user = if user == USER_CURRENT {
            USER_SYSTEM
        } else {
            user
        };
        let mut binder = callback.key();
        let registration = {
            let mut t = lock(&self.table);
            t.registrations += 1;
            t.registrations
        };
        let death = if binder.is_remote() {
            let weak: Weak<Mutex<Table>> = Arc::downgrade(&self.table);
            let mut death = DeathRecipient::new(move || {
                if let Some(t) = weak.upgrade() {
                    lock(&t).entries.retain(|e| e.registration != registration);
                }
            });
            binder.link_to_death(&mut death)?;
            Some(death)
        } else {
            None
        };
        let mut t = lock(&self.table);
        t.entries.retain(|e| e.callback.key() != binder);
        t.entries.push(Entry {
            callback,
            user,
            uid,
            registration,
            _death: death,
        });
        Ok(())
    }

    /// unregisterPackageMonitorCallback: RemoteCallbackList.unregister by binder.
    pub fn unregister(&self, binder: &SpIBinder) {
        lock(&self.table)
            .entries
            .retain(|e| e.callback.key() != *binder);
    }

    /// notifyPackageMonitor for user 0 (:144-173, doNotifyCallbacksByAction :204-224, doNotifyCallbacks :226-274): an allowed action goes, EXTRA_USER_HANDLE 0 added, to every callback of
    /// user 0 or USER_ALL whose uid `allowed` admits (the package's visibility allow list; a system-uid registrant always passes). The calls are made outside the lock.
    pub fn notify(&self, intent: &Intent, allowed: impl Fn(u32) -> bool) {
        let action = intent.action.as_deref().unwrap_or_default();
        if !ALLOWED.contains(&action) {
            return;
        }
        let targets: Vec<Arc<dyn Callback>> = lock(&self.table)
            .entries
            .iter()
            .filter(|e| e.user == USER_ALL || e.user == USER_SYSTEM)
            .filter(|e| e.uid % PER_USER_RANGE == SYSTEM_APP_ID || allowed(e.uid))
            .map(|e| Arc::clone(&e.callback))
            .collect();
        if targets.is_empty() {
            return;
        }
        let mut intent = intent.clone();
        let mut extras = intent.extras.take().unwrap_or_default();
        if extras
            .put_all(&Bundle::from_entries([(
                EXTRA_USER_HANDLE.to_owned(),
                Value::Int(USER_SYSTEM),
            )]))
            .is_err()
        {
            atl_diag::refused("IPackageManager", "package monitor: extras with objects");
            return;
        }
        intent.extras = Some(extras);
        let data = match Value::parcelable("android.content.Intent", &intent) {
            Ok(v) => Bundle::from_entries([(EXTRA_RESULT.to_owned(), v)]),
            Err(_) => {
                atl_diag::refused("IPackageManager", "package monitor: intent not encoded");
                return;
            }
        };
        for t in targets {
            t.send(&data);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        lock(&self.table).entries.len()
    }
}

/// A recording [`Callback`] for tests here and in crate::package.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use binder::{BinderFeatures, Interface};

    /// A local binder standing for one callback's identity.
    struct Dummy;
    impl Interface for Dummy {}
    impl IRemoteCallback for Dummy {
        fn r#sendResult(&self, _data: Option<&Bundle>) -> binder::Result<()> {
            Ok(())
        }
    }

    pub(crate) struct Recorder {
        pub(crate) binder: SpIBinder,
        pub(crate) got: Mutex<Vec<Bundle>>,
    }

    impl Recorder {
        pub(crate) fn new() -> Arc<Recorder> {
            let b = atl_aidl::aidl::android::os::IRemoteCallback::BnRemoteCallback::new_binder(
                Dummy,
                BinderFeatures::default(),
            );
            Arc::new(Recorder {
                binder: b.as_binder(),
                got: Mutex::new(Vec::new()),
            })
        }
        pub(crate) fn count(&self) -> usize {
            self.got.lock().expect("got").len()
        }
    }

    impl Callback for Recorder {
        fn send(&self, data: &Bundle) {
            self.got.lock().expect("got").push(data.clone());
        }
        fn key(&self) -> SpIBinder {
            self.binder.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::Recorder;
    use super::*;

    fn intent(action: &str) -> Intent {
        Intent {
            action: Some(action.to_owned()),
            data: Some("package:a".to_owned()),
            ..Intent::default()
        }
    }

    /// Allowed actions reach user 0 and USER_ALL registrants the allow list admits; a system-uid registrant passes it; another user and other actions get nothing.
    #[test]
    fn delivers_allowed_actions_to_admitted_registrants() {
        let m = PackageMonitors::default();
        let (seen, hidden, all, system, other_user) = (
            Recorder::new(),
            Recorder::new(),
            Recorder::new(),
            Recorder::new(),
            Recorder::new(),
        );
        m.register(seen.clone(), 0, 10_001).expect("register");
        m.register(hidden.clone(), 0, 10_002).expect("register");
        m.register(all.clone(), USER_ALL, 10_003).expect("register");
        m.register(system.clone(), 0, 1000).expect("register");
        m.register(other_user.clone(), 10, 10_001)
            .expect("register");
        let admit = |uid: u32| uid != 10_002;
        m.notify(&intent("android.intent.action.PACKAGE_CHANGED"), admit);
        m.notify(&intent("android.intent.action.PACKAGE_REPLACED"), admit);
        assert_eq!(
            [&seen, &hidden, &all, &system, &other_user].map(|r| r.count()),
            [1, 0, 1, 1, 0]
        );
        let entries = seen.got.lock().expect("got")[0].entries().expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, EXTRA_RESULT);
    }

    /// One entry per binder (a second register replaces it); unregister removes it.
    #[test]
    fn register_is_per_binder_and_unregister_removes() {
        let m = PackageMonitors::default();
        let r = Recorder::new();
        m.register(r.clone(), 0, 10_001).expect("register");
        m.register(r.clone(), USER_CURRENT, 10_001)
            .expect("register");
        assert_eq!(m.len(), 1);
        m.notify(&intent("android.intent.action.PACKAGE_ADDED"), |_| true);
        assert_eq!(r.count(), 1);
        m.unregister(&r.binder);
        assert_eq!(m.len(), 0);
    }
}
