// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `media_router` service: AOSP MediaRouterService (frameworks/base services/core/java/com/android/server/media), the legacy MediaRouter client calls.
//! There is no route provider (no Wi-Fi display, Cast or Bluetooth), so discovery, selection and volume requests of a client change nothing: AOSP's providers are what act on them. A MediaRouter2 is told of one route and one session, AOSP's default route (the built-in speaker) as an app without MODIFY_AUDIO_ROUTING
//! sees them (MediaRouter2ServiceImpl). Manager and proxy-router calls are refused at AOSP's permission check.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::media::IMediaRouter2::IMediaRouter2;
use atl_aidl::aidl::android::media::IMediaRouter2Manager::IMediaRouter2Manager;
use atl_aidl::aidl::android::media::IMediaRouterClient::IMediaRouterClient;
use atl_aidl::aidl::android::media::IMediaRouterService::{
    BnMediaRouterService, IMediaRouterService,
};
use atl_parcelables::android::media::{
    MediaRoute2Info, MediaRouterClientState, RouteDiscoveryPreference, RouteListingPreference,
    RoutingSessionInfo,
};
use atl_parcelables::android::os::{Bundle, UserHandle};
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status,
    StatusCode, Strong, ThreadState,
};

use crate::audio::VolumeControl;
use crate::packages::{PackageTable, Permissions};
use crate::user::incoming_user;

/// SystemMediaRoute2Provider's component: its unique id (MediaRoute2Provider).
const PROVIDER: &str = "com.android.server.media/.SystemMediaRoute2Provider";
/// MediaRoute2Info.ROUTE_ID_DEFAULT and SystemMediaRoute2Provider.SYSTEM_SESSION_ID.
const DEFAULT_ROUTE: &str = "DEFAULT_ROUTE";
const SYSTEM_SESSION: &str = "SYSTEM_SESSION";
/// R.string.default_audio_route_name of the phone product.
const ROUTE_NAME: &str = "Phone";
/// MediaRoute2Info.FEATURE_*, in LegacyDeviceRouteController's order.
const FEATURES: [&str; 3] = [
    "android.media.route.feature.LIVE_AUDIO",
    "android.media.route.feature.LIVE_VIDEO",
    "android.media.route.feature.LOCAL_PLAYBACK",
];
const TYPE_BUILTIN_SPEAKER: i32 = 2;
/// MediaRoute2Info.Builder's default, FLAG_ROUTING_TYPE_REMOTE: the device route does not set it.
const ROUTING_TYPE_REMOTE: i32 = 4;
const CONNECTION_STATE_CONNECTED: i32 = 2;
const PLAYBACK_VOLUME_FIXED: i32 = 0;
const PLAYBACK_VOLUME_VARIABLE: i32 = 1;
const STREAM_MUSIC: i32 = 3;
/// MediaRouter2.SCANNING_STATE_*.
const SCANNING_STATES: std::ops::RangeInclusive<i32> = 0..=2;
const SCANNING_FULL: i32 = 2;
const MEDIA_CONTENT_CONTROL: &str = "android.permission.MEDIA_CONTENT_CONTROL";
const MEDIA_ROUTING_CONTROL: &str = "android.permission.MEDIA_ROUTING_CONTROL";

fn strings(all: &[&str]) -> Option<Vec<Option<String>>> {
    Some(all.iter().map(|&s| Some(s.to_owned())).collect())
}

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
    volumes: Arc<VolumeControl>,
    state: Mutex<State>,
}

/// The service: a cheap handle, shared by the binder and the audio service's playback report.
#[derive(Clone)]
pub struct MediaRouter(Arc<Inner>);

impl MediaRouter {
    pub fn new(
        permissions: Arc<Permissions>,
        packages: Arc<PackageTable>,
        volumes: Arc<VolumeControl>,
    ) -> Self {
        MediaRouter(Arc::new(Inner {
            permissions,
            packages,
            volumes,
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

    /// Records `binder` under `uid` until it unregisters or dies; false when it is already registered.
    fn register(&self, uid: u32, binder: SpIBinder) -> binder::Result<bool> {
        if self.registered(&binder) {
            return Ok(false);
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
                "Media router died prematurely.",
            )
        })?;
        lock(&self.0.state).clients.push(Client {
            uid,
            binder: linked,
            recipient,
        });
        Ok(true)
    }

    fn registered(&self, binder: &SpIBinder) -> bool {
        lock(&self.0.state)
            .clients
            .iter()
            .any(|c| &c.binder == binder)
    }

    /// The one system route, its volume `uid`'s STREAM_MUSIC.
    fn default_route(&self, uid: u32) -> MediaRoute2Info {
        let (max, volume) = self.0.volumes.max_and_index(uid, STREAM_MUSIC);
        MediaRoute2Info {
            id: Some(DEFAULT_ROUTE.to_owned()),
            name: Some(ROUTE_NAME.to_owned()),
            features: strings(&FEATURES),
            route_type: TYPE_BUILTIN_SPEAKER,
            routing_types: ROUTING_TYPE_REMOTE,
            is_system: true,
            connection_state: CONNECTION_STATE_CONNECTED,
            volume_handling: PLAYBACK_VOLUME_VARIABLE,
            volume_max: max,
            volume,
            deduplication_ids: strings(&[]),
            provider_id: Some(PROVIDER.to_owned()),
            allowed_packages: strings(&[]),
            ..MediaRoute2Info::default()
        }
    }

    /// enforcePrivilegedRoutingPermissions; no manager is served, so a holder gets an unimplemented method's answer.
    fn refuse_manager(&self) -> Status {
        let uid = ThreadState::get_calling_uid();
        if self
            .0
            .permissions
            .holds(uid, &[MEDIA_CONTENT_CONTROL, MEDIA_ROUTING_CONTROL], true)
        {
            return Status::from(StatusCode::UNKNOWN_TRANSACTION);
        }
        status(
            ExceptionCode::SECURITY,
            "Must hold MEDIA_CONTENT_CONTROL or MEDIA_ROUTING_CONTROL",
        )
    }

    fn playback_active(&self, binder: &SpIBinder) -> bool {
        let st = lock(&self.0.state);
        st.clients
            .iter()
            .any(|c| &c.binder == binder && st.playing.contains(&c.uid))
    }
}

/// SystemMediaRoute2Provider's default session for `client` (null to getSystemSessionInfo, empty in callbacks).
fn default_session(client: Option<&str>) -> RoutingSessionInfo {
    RoutingSessionInfo {
        original_id: Some(SYSTEM_SESSION.to_owned()),
        client_package: client.map(str::to_owned),
        provider_id: Some(PROVIDER.to_owned()),
        selected_routes: Some(vec![Some(format!("{PROVIDER}:{DEFAULT_ROUTE}"))]),
        selectable_routes: strings(&[]),
        deselectable_routes: strings(&[]),
        transferable_routes: strings(&[]),
        volume_handling: PLAYBACK_VOLUME_FIXED,
        is_system_session: true,
        ..RoutingSessionInfo::default()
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

fn router_binder(router: Option<&Strong<dyn IMediaRouter2>>) -> binder::Result<SpIBinder> {
    router
        .map(|r| r.as_binder())
        .ok_or_else(|| status(ExceptionCode::NULL_POINTER, "router must not be null"))
}

fn required<T>(value: Option<T>, what: &str) -> binder::Result<T> {
    value.ok_or_else(|| {
        status(
            ExceptionCode::NULL_POINTER,
            &format!("{what} must not be null"),
        )
    })
}

fn session_id(id: Option<&str>) -> binder::Result<()> {
    match id {
        Some(id) if !id.is_empty() => Ok(()),
        _ => Err(status(
            ExceptionCode::ILLEGAL_ARGUMENT,
            "uniqueSessionId must not be empty",
        )),
    }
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
        let uid = ThreadState::get_calling_uid();
        self.0.packages.snapshot().check_package(uid, package)?;
        incoming_user(&self.0.permissions, "registerClientAsUser", uid, user)?;
        self.register(uid, binder).map(drop)
    }

    fn r#unregisterClient(
        &self,
        client: Option<&Strong<dyn IMediaRouterClient>>,
    ) -> binder::Result<()> {
        remove(&self.0, &client_binder(client)?);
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

    fn r#getSystemRoutes(
        &self,
        _caller: Option<&str>,
        _proxy: bool,
    ) -> binder::Result<Option<Vec<Option<MediaRoute2Info>>>> {
        let uid = ThreadState::get_calling_uid();
        Ok(Some(vec![Some(self.default_route(uid))]))
    }

    fn r#getSystemSessionInfo(&self) -> binder::Result<Option<RoutingSessionInfo>> {
        Ok(Some(default_session(None)))
    }

    fn r#getSystemSessionInfoForPackage(
        &self,
        _caller: Option<&str>,
        target: Option<&str>,
    ) -> binder::Result<Option<RoutingSessionInfo>> {
        Ok(Some(default_session(target)))
    }

    /// The output switcher is SystemUI's.
    fn r#showMediaOutputSwitcherWithRouter2(&self, _package: Option<&str>) -> binder::Result<bool> {
        Ok(false)
    }

    fn r#registerRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        package: Option<&str>,
    ) -> binder::Result<()> {
        let binder = router_binder(router)?;
        if package.is_none_or(str::is_empty) {
            return Err(status(
                ExceptionCode::ILLEGAL_ARGUMENT,
                "packageName must not be empty",
            ));
        }
        let uid = ThreadState::get_calling_uid();
        if self.register(uid, binder)?
            && let Some(router) = router
        {
            let routes = [Some(self.default_route(uid))];
            let session = default_session(Some(""));
            match router.r#notifyRouterRegistered(Some(&routes), Some(&session)) {
                Ok(()) => atl_diag::sent("IMediaRouter2", "notifyRouterRegistered"),
                Err(_) => atl_diag::refused("IMediaRouter2", "notifyRouterRegistered"),
            };
        }
        Ok(())
    }

    fn r#unregisterRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
    ) -> binder::Result<()> {
        remove(&self.0, &router_binder(router)?);
        Ok(())
    }

    fn r#updateScanningStateWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        state: i32,
    ) -> binder::Result<()> {
        let binder = router_binder(router)?;
        if !SCANNING_STATES.contains(&state) {
            return Err(status(
                ExceptionCode::ILLEGAL_ARGUMENT,
                "Scanning state is not valid",
            ));
        }
        let uid = ThreadState::get_calling_uid();
        if state == SCANNING_FULL
            && self.registered(&binder)
            && !self
                .0
                .permissions
                .holds(uid, &[MEDIA_ROUTING_CONTROL, MEDIA_CONTENT_CONTROL], true)
        {
            return Err(status(
                ExceptionCode::SECURITY,
                "Screen off scan requires MEDIA_ROUTING_CONTROL",
            ));
        }
        Ok(())
    }

    fn r#setDiscoveryRequestWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        preference: Option<&RouteDiscoveryPreference>,
    ) -> binder::Result<()> {
        router_binder(router)?;
        required(preference, "preference").map(drop)
    }

    /// A non-null preference has no codec: it is for the output switcher.
    fn r#setRouteListingPreference(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        _preference: Option<&RouteListingPreference>,
    ) -> binder::Result<()> {
        router_binder(router).map(drop)
    }

    /// SystemMediaRoute2Provider.setRouteVolume acts on the selected device route's id only, never DEFAULT_ROUTE, which is all such an app is told of.
    fn r#setRouteVolumeWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        route: Option<&MediaRoute2Info>,
        _volume: i32,
    ) -> binder::Result<()> {
        router_binder(router)?;
        required(route, "route").map(drop)
    }

    /// The default route answers with the default session (SystemMediaRoute2Provider.requestCreateSession); no other route has a provider, and no manager exists to have asked.
    fn r#requestCreateSessionWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        request: i32,
        manager_request: i64,
        old: Option<&RoutingSessionInfo>,
        route: Option<&MediaRoute2Info>,
        _hints: Option<&Bundle>,
    ) -> binder::Result<()> {
        let binder = router_binder(router)?;
        required(old, "oldSession")?;
        let route = required(route, "route")?;
        let Some(router) = router.filter(|_| self.registered(&binder)) else {
            return Ok(());
        };
        let ours = manager_request == 0
            && route.id.as_deref() == Some(DEFAULT_ROUTE)
            && route.provider_id.as_deref() == Some(PROVIDER);
        let session = ours.then(|| default_session(Some("")));
        match router.r#notifySessionCreated(request, session.as_ref()) {
            Ok(()) => atl_diag::sent("IMediaRouter2", "notifySessionCreated"),
            Err(_) => atl_diag::refused("IMediaRouter2", "notifySessionCreated"),
        };
        Ok(())
    }

    /// The system provider groups no routes, and there is no other provider.
    fn r#selectRouteWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        session: Option<&str>,
        route: Option<&MediaRoute2Info>,
    ) -> binder::Result<()> {
        router_binder(router)?;
        required(route, "route")?;
        session_id(session)
    }

    fn r#deselectRouteWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        session: Option<&str>,
        route: Option<&MediaRoute2Info>,
    ) -> binder::Result<()> {
        router_binder(router)?;
        required(route, "route")?;
        session_id(session)
    }

    fn r#transferToRouteWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        session: Option<&str>,
        route: Option<&MediaRoute2Info>,
    ) -> binder::Result<()> {
        router_binder(router)?;
        required(route, "route")?;
        session_id(session)
    }

    fn r#setSessionVolumeWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        session: Option<&str>,
        _volume: i32,
    ) -> binder::Result<()> {
        router_binder(router)?;
        session_id(session)
    }

    fn r#releaseSessionWithRouter2(
        &self,
        router: Option<&Strong<dyn IMediaRouter2>>,
        session: Option<&str>,
    ) -> binder::Result<()> {
        router_binder(router)?;
        session_id(session)
    }

    fn r#registerManager(
        &self,
        _manager: Option<&Strong<dyn IMediaRouter2Manager>>,
        _package: Option<&str>,
    ) -> binder::Result<()> {
        Err(self.refuse_manager())
    }

    fn r#registerProxyRouter(
        &self,
        _manager: Option<&Strong<dyn IMediaRouter2Manager>>,
        _package: Option<&str>,
        _target: Option<&str>,
        _user: Option<&UserHandle>,
    ) -> binder::Result<()> {
        Err(self.refuse_manager())
    }
}
