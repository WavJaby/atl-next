// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `media_router` service: AOSP MediaRouterService (frameworks/base services/core/java/com/android/server/media), the legacy MediaRouter client calls.
//! There is no route provider (no Wi-Fi display, Cast or Bluetooth), so discovery, selection and volume requests of a client change nothing: AOSP's providers are what act on them.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::media::IMediaRouterClient::IMediaRouterClient;
use atl_aidl::aidl::android::media::IMediaRouterService::{
    BnMediaRouterService, IMediaRouterService,
};
use atl_parcelables::android::media::MediaRouterClientState;
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status, Strong,
    ThreadState,
};

use crate::packages::{PackageTable, Permissions};
use crate::user::incoming_user;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // a poisoned lock still holds plain records
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn status(code: ExceptionCode, why: &str) -> Status {
    Status::new_exception_str(code, Some(why))
}

/// A registered binder: its owner's uid and the death link, unlinked on drop.
struct Client {
    uid: u32,
    binder: SpIBinder,
    recipient: DeathRecipient,
}

impl Drop for Client {
    fn drop(&mut self) {
        // a dead binder refuses the unlink: nothing is left to undo
        let _ = self.binder.unlink_to_death(&mut self.recipient);
    }
}

#[derive(Default)]
struct State {
    clients: Vec<Client>,
    /// uids with a started player (AudioPlayerStateMonitor)
    playing: HashSet<u32>,
}

struct Inner {
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    state: Mutex<State>,
}

/// The service: a cheap handle, shared by the binder and the audio service's playback report.
#[derive(Clone)]
pub struct MediaRouter(Arc<Inner>);

impl MediaRouter {
    pub fn new(permissions: Arc<Permissions>, packages: Arc<PackageTable>) -> Self {
        MediaRouter(Arc::new(Inner {
            permissions,
            packages,
            state: Mutex::default(),
        }))
    }

    pub fn binder(&self) -> SpIBinder {
        BnMediaRouterService::new_binder(self.clone(), BinderFeatures::default()).as_binder()
    }

    /// The audio service's started players, (piid, uid) each.
    pub fn playback_changed(&self, started: &[(i32, u32)]) {
        lock(&self.0.state).playing = started.iter().map(|&(_, uid)| uid).collect();
    }

    /// MediaRouterService.registerClientAsUser: the package is the caller's, the user its own unless it may cross users; a binder registers once.
    fn register_client(
        &self,
        uid: u32,
        binder: SpIBinder,
        package: Option<&str>,
        user: i32,
    ) -> binder::Result<()> {
        self.0.packages.snapshot().check_package(uid, package)?;
        incoming_user(&self.0.permissions, "registerClientAsUser", uid, user)?;
        if lock(&self.0.state)
            .clients
            .iter()
            .any(|c| c.binder == binder)
        {
            return Ok(());
        }
        let (service, gone) = (Arc::downgrade(&self.0), binder.clone());
        let mut recipient = DeathRecipient::new(move || {
            if let Some(inner) = service.upgrade() {
                remove(&inner, &gone);
            }
        });
        let mut linked = binder.clone();
        linked.link_to_death(&mut recipient).map_err(|_| {
            status(
                ExceptionCode::ILLEGAL_STATE,
                "Media router client died prematurely.",
            )
        })?;
        lock(&self.0.state).clients.push(Client {
            uid,
            binder: linked,
            recipient,
        });
        Ok(())
    }

    fn unregister_client(&self, binder: &SpIBinder) {
        remove(&self.0, binder);
    }

    fn playback_active(&self, binder: &SpIBinder) -> bool {
        let st = lock(&self.0.state);
        st.clients
            .iter()
            .any(|c| &c.binder == binder && st.playing.contains(&c.uid))
    }
}

/// Forgets `binder`'s record; its link drops outside the lock (an obituary may be delivering).
fn remove(inner: &Inner, binder: &SpIBinder) {
    let gone = {
        let mut st = lock(&inner.state);
        st.clients
            .iter()
            .position(|c| &c.binder == binder)
            .map(|i| st.clients.remove(i))
    };
    drop(gone);
}

fn client_binder(client: Option<&Strong<dyn IMediaRouterClient>>) -> binder::Result<SpIBinder> {
    client
        .map(|c| c.as_binder())
        .ok_or_else(|| status(ExceptionCode::NULL_POINTER, "null client"))
}

impl Interface for MediaRouter {}

impl IMediaRouterService for MediaRouter {
    fn r#registerClientAsUser(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
        package: Option<&str>,
        user: i32,
    ) -> binder::Result<()> {
        let binder = client_binder(client)?;
        self.register_client(ThreadState::get_calling_uid(), binder, package, user)
    }

    fn r#unregisterClient(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
    ) -> binder::Result<()> {
        self.unregister_client(&client_binder(client)?);
        Ok(())
    }

    /// CONFIGURE_WIFI_DISPLAY only; a group of clients is told of a route a provider selects, and there is none.
    fn r#registerClientGroupId(
        &self,
        _client: Option<&Strong<dyn IMediaRouterClient>>,
        _group: Option<&str>,
    ) -> binder::Result<()> {
        Ok(())
    }

    /// Null for a client without CONFIGURE_WIFI_DISPLAY, and for one with it until a provider publishes state.
    fn r#getState(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
    ) -> binder::Result<Option<MediaRouterClientState>> {
        client_binder(client)?;
        Ok(None)
    }

    fn r#isPlaybackActive(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
    ) -> binder::Result<bool> {
        Ok(self.playback_active(&client_binder(client)?))
    }

    /// No Bluetooth audio device exists to switch to.
    fn r#setBluetoothA2dpOn(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
        _on: bool,
    ) -> binder::Result<()> {
        client
            .map(drop)
            .ok_or_else(|| status(ExceptionCode::ILLEGAL_ARGUMENT, "client must not be null"))
    }

    fn r#setDiscoveryRequest(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
        _route_types: i32,
        _active_scan: bool,
    ) -> binder::Result<()> {
        client_binder(client).map(drop)
    }

    fn r#setSelectedRoute(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
        _route: Option<&str>,
        _explicit: bool,
    ) -> binder::Result<()> {
        client_binder(client).map(drop)
    }

    fn r#requestSetVolume(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
        route: Option<&str>,
        _volume: i32,
    ) -> binder::Result<()> {
        route.ok_or_else(|| status(ExceptionCode::NULL_POINTER, "routeId must not be null"))?;
        client_binder(client).map(drop)
    }

    fn r#requestUpdateVolume(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
        route: Option<&str>,
        _direction: i32,
    ) -> binder::Result<()> {
        route.ok_or_else(|| status(ExceptionCode::NULL_POINTER, "routeId must not be null"))?;
        client_binder(client).map(drop)
    }
}
