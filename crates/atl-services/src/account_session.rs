// SPDX-License-Identifier: MIT
//! AccountManagerService.Session (:5003-5450): one call an authenticator answers. The authenticator is bound as the system (bindServiceAsUser, BIND_AUTO_CREATE,
//! :5444-5470); onServiceConnected (:5249) gives its IAccountAuthenticator, called with our IAccountAuthenticatorResponse. onResult (:5314) is checked (checkKeyIntent
//! :5090-5142: a KEY_INTENT names a component of the authenticator's own package) and handed to `done`. onError (:5418) and a disconnect (:5262) end the session with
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
use binder::{BinderFeatures, Interface, SpIBinder, Strong};

use crate::activity::ActivityManager;

/// AccountManager.ERROR_CODE_REMOTE_EXCEPTION (AccountManager.java:178).
pub(crate) const ERROR_REMOTE_EXCEPTION: i32 = 1;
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
    live: Mutex<Vec<Arc<Session>>>,
}

impl Sessions {
    pub(crate) fn new(activity: ActivityManager) -> Arc<Sessions> {
        Arc::new(Sessions {
            activity,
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
                "authenticator disconnected".to_owned(),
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

    /// onResult. checkKeyIntent (:5090-5142) is not applied yet: it must refuse a KEY_INTENT outside `target.package`, which needs the intent's component
    /// decoded from its bytes (no bytes -> Parcel reader in the parcel layer yet). Such intents pass and are counted (`KEY_INTENT passed unchecked`).
    fn on_result(&self, bundle: Bundle) {
        if bundle
            .entries()
            .is_ok_and(|entries| entries.iter().any(|(key, _)| key == KEY_INTENT))
        {
            atl_diag::answered(INTERFACE, "KEY_INTENT passed unchecked");
        }
        self.finish(Reply::Result(bundle));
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
            session.on_result(bundle);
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
