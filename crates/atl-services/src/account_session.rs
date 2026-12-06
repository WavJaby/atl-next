// SPDX-License-Identifier: MIT
//! AccountManagerService.Session (:5003-5450): one call an authenticator answers. The authenticator is bound as the system (bindServiceAsUser, BIND_AUTO_CREATE,
//! :5444-5470); onServiceConnected (:5249) gives its IAccountAuthenticator, called with our IAccountAuthenticatorResponse. onResult (:5314) is checked (checkKeyIntent
//! :5090-5171: a KEY_INTENT must resolve to an activity signed like the authenticator, see `check_key_intent`) and handed to `done`. onError (:5418) and a disconnect (:5262) end the session with
//! REMOTE_EXCEPTION. The binding is removed at every end.
//! Not modelled: the 15-minute timeout (:208, :5295, needs a timer); onRequestContinued (:5413): the intent is returned to the caller, never started here.

use std::sync::{Arc, Mutex, MutexGuard, Weak};

use atl_aidl::aidl::android::accounts::IAccountAuthenticator::IAccountAuthenticator;
use atl_aidl::aidl::android::accounts::IAccountAuthenticatorResponse::{
    BnAccountAuthenticatorResponse, IAccountAuthenticatorResponse,
};
use atl_aidl::aidl::android::app::IServiceConnection::{BnServiceConnection, IServiceConnection};
use atl_parcelables::android::accounts::Account;
use atl_parcelables::android::content::ComponentName;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::content::Intent::Intent;
use atl_parcelables::codecs::android::content::pm::ResolveInfo::Resolved;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_services_types::permission;
use binder::{BinderFeatures, Interface, SpIBinder, Strong, ThreadState};

use crate::activity::ActivityManager;
use crate::package::{resolve_activity, same_signers};
use crate::packages::{PackageTable, Packages};

/// AccountManager.ERROR_CODE_REMOTE_EXCEPTION (AccountManager.java:178).
pub(crate) const ERROR_REMOTE_EXCEPTION: i32 = 1;
/// AccountManager.ERROR_CODE_INVALID_RESPONSE (AccountManager.java:181).
pub(crate) const ERROR_INVALID_RESPONSE: i32 = 5;
/// Intent's class name, the Parcelable class of a KEY_INTENT value.
const INTENT_CLASS: &str = "android.content.Intent";
/// Intent.FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_WRITE_URI_PERMISSION | FLAG_GRANT_PERSISTABLE_URI_PERMISSION | FLAG_GRANT_PREFIX_URI_PERMISSION (0x1, 0x2, 0x40, 0x80):
/// checkKeyIntentParceledCorrectly's prohibitedFlags (:5166-5170).
const PROHIBITED_FLAGS: i32 = 0x1 | 0x2 | 0x40 | 0x80;
/// Context.BIND_AUTO_CREATE.
const BIND_AUTO_CREATE: i64 = 1;
/// AccountManager.KEY_INTENT (AccountManager.java:223).
const KEY_INTENT: &str = "intent";
/// The counter interface of the authenticator's answers (atl-diag `answered`).
const INTERFACE: &str = "IAccountAuthenticatorResponse";

/// The call a session makes once its authenticator is connected: the IAccountAuthenticator method of the same name.
pub(crate) enum Call {
    GetAuthToken {
        account: Account,
        token_type: String,
        options: Bundle,
    },
    GetAuthTokenLabel {
        token_type: String,
    },
    AddAccount {
        account_type: String,
        token_type: Option<String>,
        features: Option<Vec<Option<String>>>,
        options: Bundle,
    },
    HasFeatures {
        account: Account,
        features: Vec<Option<String>>,
    },
}

/// A session's end: the authenticator's Bundle (checked), or the error to relay to the caller.
pub(crate) enum Reply {
    Result(Bundle),
    Error(i32, String),
}

/// Runs once when the session ends; it relays to the caller.
pub(crate) type Done = Box<dyn FnOnce(Reply) + Send>;

/// The authenticator a session binds: the package (checkKeyIntent) and the service class (the component the account service cached).
#[derive(Clone)]
pub(crate) struct Target {
    pub package: String,
    pub class: String,
}

/// The sessions in flight. A session stays here until it ends: its connection and response hold only weak references.
pub(crate) struct Sessions {
    activity: ActivityManager,
    /// checkKeyIntent resolves the authenticator's KEY_INTENT against the installed packages
    packages: Arc<PackageTable>,
    live: Mutex<Vec<Arc<Session>>>,
}

impl Sessions {
    pub(crate) fn new(activity: ActivityManager, packages: Arc<PackageTable>) -> Arc<Sessions> {
        Arc::new(Sessions {
            activity,
            packages,
            live: Mutex::new(Vec::new()),
        })
    }
}

/// Starts `call` on `target`'s authenticator; `done` runs once, when the session ends.
pub(crate) fn start(sessions: &Arc<Sessions>, target: Target, call: Call, done: Done) {
    let session = Arc::new_cyclic(|me| Session {
        me: me.clone(),
        sessions: Arc::downgrade(sessions),
        target,
        call,
        inner: Mutex::new(Inner {
            done: Some(done),
            conn: None,
        }),
    });
    let conn = BnServiceConnection::new_binder(
        Connection {
            session: Arc::downgrade(&session),
        },
        BinderFeatures::default(),
    );
    locked(&session.inner).conn = Some(conn.clone());
    let intent = Intent {
        component: Some(ComponentName {
            package: session.target.package.clone(),
            class: session.target.class.clone(),
        }),
        ..Default::default()
    };
    locked(&sessions.live).push(session.clone());
    if sessions
        .activity
        .bind_service_as_system(&intent, conn, BIND_AUTO_CREATE)
        <= 0
    {
        session.finish(Reply::Error(
            ERROR_REMOTE_EXCEPTION,
            "authenticator bind failed".to_owned(),
        ));
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Inner {
    /// None once the session has ended.
    done: Option<Done>,
    conn: Option<Strong<dyn IServiceConnection>>,
}

struct Session {
    me: Weak<Session>,
    sessions: Weak<Sessions>,
    target: Target,
    call: Call,
    inner: Mutex<Inner>,
}

impl Session {
    /// onServiceConnected -> the call. No service (or a dead one) ends the session.
    fn connected(&self, service: Option<&SpIBinder>, dead: bool) {
        if locked(&self.inner).done.is_none() {
            return;
        }
        let Some(binder) = service.filter(|_| !dead) else {
            return self.finish(Reply::Error(
                ERROR_REMOTE_EXCEPTION,
                // onServiceDisconnected's message (:5266-5267)
                "disconnected".to_owned(),
            ));
        };
        let Ok(auth) = binder.clone().into_interface::<dyn IAccountAuthenticator>() else {
            return self.finish(Reply::Error(
                ERROR_REMOTE_EXCEPTION,
                "service is not an IAccountAuthenticator".to_owned(),
            ));
        };
        let response = BnAccountAuthenticatorResponse::new_binder(
            Response {
                session: self.me.clone(),
            },
            BinderFeatures::default(),
        );
        let sent = match &self.call {
            Call::GetAuthToken {
                account,
                token_type,
                options,
            } => auth.r#getAuthToken(
                Some(&response),
                Some(account),
                Some(token_type.as_str()),
                Some(options),
            ),
            Call::GetAuthTokenLabel { token_type } => {
                auth.r#getAuthTokenLabel(Some(&response), Some(token_type.as_str()))
            }
            Call::AddAccount {
                account_type,
                token_type,
                features,
                options,
            } => auth.r#addAccount(
                Some(&response),
                Some(account_type.as_str()),
                token_type.as_deref(),
                features.as_deref(),
                Some(options),
            ),
            Call::HasFeatures { account, features } => {
                auth.r#hasFeatures(Some(&response), Some(account), Some(features.as_slice()))
            }
        };
        if sent.is_err() {
            self.finish(Reply::Error(
                ERROR_REMOTE_EXCEPTION,
                "authenticator call failed".to_owned(),
            ));
        }
    }

    /// onResult (:5314-5345): a Bundle checkKeyIntent refuses ends the session with ERROR_CODE_INVALID_RESPONSE (:5336-5342). `auth_uid` is the caller of onResult (Binder.getCallingUid).
    fn on_result(&self, bundle: Bundle, auth_uid: u32) {
        let Some(sessions) = self.sessions.upgrade() else {
            return;
        };
        let reply = match check_key_intent(&sessions.packages.snapshot(), auth_uid, bundle) {
            Some(bundle) => Reply::Result(bundle),
            None => Reply::Error(
                ERROR_INVALID_RESPONSE,
                "invalid intent in bundle returned".to_owned(),
            ),
        };
        self.finish(reply);
    }

    /// The end: leave the registry, unbind, run `done`. A second end finds `done` taken and does nothing.
    fn finish(&self, reply: Reply) {
        let (done, conn) = {
            let mut inner = locked(&self.inner);
            (inner.done.take(), inner.conn.take())
        };
        let Some(done) = done else {
            return;
        };
        if let Some(sessions) = self.sessions.upgrade() {
            locked(&sessions.live).retain(|s| !std::ptr::eq(Arc::as_ptr(s), self));
            if let Some(conn) = conn {
                sessions.activity.unbind_service_as_system(conn);
            }
        }
        done(reply);
    }
}

/// Session.checkKeyIntent (:5090-5132) with checkKeyIntentParceledCorrectly (:5142-5171): the Bundle to relay, or None to refuse it. No KEY_INTENT (or a null one) passes as it is.
/// A KEY_INTENT must decode as an Intent, carry no FLAG_GRANT_*_URI_PERMISSION flag, resolve to an activity (resolveActivityAsUser as the system, flags 0, the authenticator's user), have no
/// `content` scheme, and that activity's package must be signed like the authenticator (hasSignatureCapability: same signers, no lineage, see `same_signers`). The intent is then made
/// explicit to the resolved activity and put back. A Bundle the codec cannot list is refused (counted): its KEY_INTENT cannot be checked.
/// Not modelled: isExportedSystemActivity (:5173-5182, the framework's own account activities); the empty ClipData AOSP sets (the Intent codec has no clipData).
fn check_key_intent(packages: &Packages, auth_uid: u32, mut bundle: Bundle) -> Option<Bundle> {
    let Ok(entries) = bundle.entries() else {
        atl_diag::refused(INTERFACE, "onResult (a Bundle checkKeyIntent cannot read)");
        return None;
    };
    let Some((_, value)) = entries.iter().find(|(key, _)| key == KEY_INTENT) else {
        return Some(bundle);
    };
    if matches!(value, Value::Null) {
        return Some(bundle);
    }
    let mut intent: Intent = value.as_parcelable(INTENT_CLASS).ok().flatten()?;
    if intent.flags & PROHIBITED_FLAGS != 0 {
        return None;
    }
    let found = resolve_activity(
        packages,
        permission::SYSTEM_UID,
        &intent,
        intent.r#type.as_deref(),
        0,
        permission::user_id(auth_uid) as i32,
    )?;
    let Resolved::Activity(activity) = found.info else {
        return None;
    };
    if intent
        .data
        .as_deref()
        .is_some_and(|d| d.starts_with("content:"))
    {
        return None;
    }
    let item = activity.component.item;
    let (package, class) = (item.package_name?, item.name?);
    let target = packages.by_name(&package)?;
    let signed_like = packages
        .by_app_id(permission::app_id(auth_uid))
        .any(|auth| {
            same_signers(
                auth.info.signing_info.as_ref(),
                target.info.signing_info.as_ref(),
            )
        });
    if !signed_like {
        // AOSP logs it (:5119-5124); counted here
        atl_diag::refused(
            INTERFACE,
            "onResult (KEY_INTENT outside the authenticator's signer)",
        );
        return None;
    }
    intent.component = Some(ComponentName { package, class });
    bundle
        .put(KEY_INTENT, Value::parcelable(INTENT_CLASS, &intent).ok()?)
        .ok()?;
    Some(bundle)
}

/// The ServiceConnection of one session (JobServiceContext's style: a weak reference to the session).
struct Connection {
    session: Weak<Session>,
}

impl Interface for Connection {}

impl IServiceConnection for Connection {
    fn r#connected(
        &self,
        _name: Option<&ComponentName>,
        service: Option<&SpIBinder>,
        dead: bool,
    ) -> binder::Result<()> {
        if let Some(session) = self.session.upgrade() {
            session.connected(service, dead);
        }
        Ok(())
    }
}

/// The IAccountAuthenticatorResponse the authenticator calls back; a call after the session ended is ignored.
struct Response {
    session: Weak<Session>,
}

impl Interface for Response {}

impl IAccountAuthenticatorResponse for Response {
    fn r#onResult(&self, value: Option<&Bundle>) -> binder::Result<()> {
        if let Some(session) = self.session.upgrade() {
            let bundle = value
                .cloned()
                .unwrap_or_else(|| Bundle::from_entries(std::iter::empty()));
            session.on_result(bundle, ThreadState::get_calling_uid());
        }
        Ok(())
    }

    fn r#onRequestContinued(&self) -> binder::Result<()> {
        Ok(())
    }

    fn r#onError(&self, error_code: i32, error_message: Option<&str>) -> binder::Result<()> {
        if let Some(session) = self.session.upgrade() {
            session.finish(Reply::Error(
                error_code,
                error_message.unwrap_or_default().to_owned(),
            ));
        }
        Ok(())
    }
}
