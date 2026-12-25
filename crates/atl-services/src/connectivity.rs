// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `connectivity` service (Context.CONNECTIVITY_SERVICE): ConnectivityFrameworkInitializer.registerServiceWrappers builds ConnectivityManager only from this binder; without it
//! getSystemService returns null and apps that never null-check it throw (Cut the Rope's ZSystemInfo.isNetworkAvailable from a native call).
//! The host's default network is the one network agent while it exists. Its netId: NetIdManager.reserveNetId hands out 100, 101, ... (NetIdManager.java:82-89), so a regained network is a new one to the app.
//! No default route -> no agent: the answers of a device with none (null network, metered, no callback).
//! Changes: atld watches the host and answers with its network over the control connection ([`HostNetwork`], [`HostNetworkChange`]). The services never read GIO themselves: inside the sandbox GIO
//! reaches no NetworkManager (DefaultNetwork doc).
//! Proxy: the desktop's HTTP proxy is the network's own (LinkProperties.getHttpProxy, as a Wi-Fi network's setting), so getProxyForNetwork answers it and getGlobalProxy (a device owner's) is null.
//! A change of the default network's proxy is ProxyTracker.setDefaultProxy: the sticky PROXY_CHANGE before the callbacks of the same change; the activity manager tells the processes (updateHttpProxy).
//! Transitions (ConnectivityService, pinned Connectivity module): callbacks AVAILABLE / LOST / CAP_CHANGED / IP_CHANGED, and the sticky CONNECTIVITY_ACTION (sendConnectedBroadcast,
//! sendLegacyNetworkBroadcast DISCONNECTED) with maxManifestReceiverApiLevel M.
//! Network callbacks: requestNetwork of type TRACK_DEFAULT (registerDefaultNetworkCallback) and listenForNetwork (registerNetworkCallback) share one registry: each answers its NetworkRequest, hears the
//! agent only while the agent satisfies the request's capabilities, and is dropped on release or the death of the caller's binder. Messages as ConnectivityService.callCallbackForRequest builds them.
//! Not modelled (counted or silent): other request types, the PendingIntent forms, onLosing (linger) on a default-network switch, blocked reasons (always none),
//! FLAG_RECEIVER_REGISTERED_ONLY_BEFORE_BOOT (S9), EXTRA_INET_CONDITION, delivery groups.
//! Data activity (LegacyNetworkActivityTracker): ConnectivityService marks the default network idle only through netd idle timers on a cellular or Wi-Fi interface, and reports it active again to the listeners.
//! A Linux host has no radio idle state to track (behaviour decision, rule 3), so the default network is always active (mIsDefaultNetworkActive's initial value, which every default-network change without a timer restores), a registered listener is
//! never called, and registering or removing one keeps nothing; the sticky ACTION_DATA_ACTIVITY_CHANGE is never sent. The listener's binder is still typed-read by the stub, whose descriptor is the shipped (jarjar'd) Java one.
//! Known divergence: getNetworkInfo(type) for a type without an agent answers null where AOSP makes a fake DISCONNECTED NetworkInfo (getFilteredNetworkInfoForType -> makeFakeNetworkInfo).

use std::io::{self, Write};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use atl_aidl::aidl::android::net::IConnectivityManager::{
    BnConnectivityManager, IConnectivityManager,
};
use atl_aidl::aidl::android::net::INetworkActivityListener::INetworkActivityListener;
use atl_aidl::aidl::android::os::IMessenger::IMessenger;
use atl_parcelables::android::net::{
    LinkProperties, Network, NetworkCapabilities, NetworkInfo, NetworkRequest, ProxyInfo,
};
use atl_parcelables::android::os::{Bundle, Message, Messenger};
use atl_parcelables::codecs::android::content::Intent::Intent;
use atl_parcelables::codecs::android::net::LinkProperties::{RTN_UNICAST, RouteInfo};
use atl_parcelables::codecs::android::net::NetworkCapabilities::*;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_platform_host::{Connectivity, DefaultNetwork, HostProxy};
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, FromIBinder, IBinder, Interface, SpIBinder,
    Status, Strong, ThreadState,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::packages::{PackageTable, Permissions};

/// ConnectivityService.enforceAccessPermission: every query below needs it.
const ACCESS_NETWORK_STATE: &str = "android.permission.ACCESS_NETWORK_STATE";
/// hasWifiNetworkListenPermission: this one replaces ACCESS_NETWORK_STATE for a listen on Wi-Fi alone.
const ACCESS_WIFI_STATE: &str = "android.permission.ACCESS_WIFI_STATE";
/// restrictBackgroundRequestForCaller: its holders may see background networks.
const CHANGE_NETWORK_STATE: &str = "android.permission.CHANGE_NETWORK_STATE";
/// hasSettingsPermission: either one.
const SETTINGS_PERMISSIONS: [&str; 2] = [
    "android.permission.NETWORK_SETTINGS",
    "android.permission.MAINLINE_NETWORK_STACK",
];
const SIGNAL_STRENGTH_WAKEUP: &str = "android.permission.NETWORK_SIGNAL_STRENGTH_WAKEUP";
/// RequestInfoPerUidCounter(MAX_NETWORK_REQUESTS_PER_UID - 1) and the system uid's (ConnectivityService.java:501-505, :1851-1854): registrations one uid may hold.
const MAX_REQUESTS_PER_UID: usize = 99;
const MAX_REQUESTS_SYSTEM_UID: usize = 249;
const SYSTEM_UID: u32 = 1000;
/// ConnectivityManager.Errors.TOO_MANY_REQUESTS (:4486).
const TOO_MANY_REQUESTS: i32 = 1;
/// ConnectivityManager.TYPE_NONE: a listen request has no legacy type.
const TYPE_NONE: i32 = -1;
/// NetworkCapabilities.NET_ENTERPRISE_ID_1.
const NET_ENTERPRISE_ID_1: u32 = 1;
/// NetIdManager.MIN_NET_ID (NetIdManager.java:43): the first netId ConnectivityService gives an agent.
const MIN_NET_ID: i32 = 100;
/// ConnectivityManager.TYPE_WIFI / TYPE_ETHERNET, the legacy types the Wi-Fi and Ethernet agents declare (ClientModeImpl, EthernetNetworkFactory).
const TYPE_WIFI: i32 = 1;
const TYPE_ETHERNET: i32 = 9;
/// NetworkRequest.Type ordinals (NetworkRequest.java:235-244) and names.
const TRACK_DEFAULT: i32 = 2;
const TRACK_DEFAULT_NAME: &str = "TRACK_DEFAULT";
const LISTEN_NAME: &str = "LISTEN";
/// ConnectivityManager.CALLBACK_* (ConnectivityManager.java:4504-4516).
const CALLBACK_AVAILABLE: i32 = 2;
const CALLBACK_LOST: i32 = 4;
const CALLBACK_CAP_CHANGED: i32 = 6;
const CALLBACK_IP_CHANGED: i32 = 7;
/// ConnectivityManager.CONNECTIVITY_ACTION (:172) and its extras: EXTRA_NETWORK_INFO (:213), EXTRA_NETWORK_TYPE (:224), EXTRA_NO_CONNECTIVITY (:250).
const CONNECTIVITY_ACTION: &str = "android.net.conn.CONNECTIVITY_CHANGE";
const EXTRA_NETWORK_INFO: &str = "networkInfo";
const EXTRA_NETWORK_TYPE: &str = "networkType";
const EXTRA_NO_CONNECTIVITY: &str = "noConnectivity";
/// Proxy.PROXY_CHANGE_ACTION and EXTRA_PROXY_INFO (android.net.Proxy).
pub const PROXY_CHANGE_ACTION: &str = "android.intent.action.PROXY_CHANGE";
const EXTRA_PROXY_INFO: &str = "android.intent.extra.PROXY_INFO";
/// Intent.FLAG_RECEIVER_REPLACE_PENDING; its companion FLAG_RECEIVER_REGISTERED_ONLY_BEFORE_BOOT is not modelled (module doc).
const FLAG_RECEIVER_REPLACE_PENDING: i32 = 0x2000_0000;
/// ConnectivityService.sendStickyBroadcast: BroadcastOptions.setMaxManifestReceiverApiLevel(Build.VERSION_CODES.M) for CONNECTIVITY_ACTION (ConnectivityService.java:4071-4075).
pub const CONNECTIVITY_MAX_MANIFEST_API: i32 = 23;
/// The diagnostics interface name (`atl_diag::answered`).
const CM: &str = "IConnectivityManager";

/// Sends `intent` as a sticky broadcast to every user as the system, with maxManifestReceiverApiLevel `Some(level)` (None = no limit): the activity manager's dispatch.
pub type StickyBroadcast = Arc<dyn Fn(&Intent, Option<i32>) + Send + Sync>;
/// The host's default network as `DefaultNetwork::to_arg` writes it (atld's answer to the control request `Network`); None = no default route.
pub type HostNetwork = Arc<dyn Fn() -> io::Result<Option<String>> + Send + Sync>;
/// Blocks until the host's default network is not the given [`HostNetwork`] answer, then returns the new one (control request `NetworkChange`); an error = the run is ending.
pub type HostNetworkChange =
    Box<dyn Fn(Option<String>) -> io::Result<Option<String>> + Send + Sync>;
/// Receives the host's default network's capabilities (None = no default network) at each change and once at start. Called outside the state lock, before the apps' callbacks of
/// the same change, in the order of the changes (see [`Shared::apply`]): the job scheduler's network input.
pub type NetworkListener = Arc<dyn Fn(Option<NetworkCapabilities>) + Send + Sync>;

/// The one agent: the host's default network as the app sees it.
#[derive(Clone)]
struct Agent {
    net_id: i32,
    /// The host's network it was built from: the transitions compare against it.
    source: DefaultNetwork,
    info: NetworkInfo,
    capabilities: NetworkCapabilities,
    link: LinkProperties,
    metered: bool,
}

impl Agent {
    /// The agent of `n` under netId `net_id`. Capabilities: those an Ethernet / Wi-Fi agent declares (INTERNET, NOT_ROAMING, NOT_CONGESTED, NOT_SUSPENDED; NOT_METERED unless metered) on top of the constructor's defaults,
    /// plus what ConnectivityService mixes in for a default network (FOREGROUND, NOT_VCN_MANAGED) and its validation result: VALIDATED for full connectivity, CAPTIVE_PORTAL behind a portal, neither when limited.
    /// Owner, administrator and requestor fields stay unset: networkCapabilitiesRestrictedForCallerPermissions clears them for an unprivileged caller.
    /// Transport: the device's, not the host link's. `as_wifi` (the device has FEATURE_WIFI, atld `--network-as-wifi`) -> the Wi-Fi agent ClientModeImpl registers; else the Ethernet agent
    /// EthernetNetworkFactory registers, also over a host Wi-Fi link (a device without the Wi-Fi feature has no Wi-Fi transport).
    fn of(n: &DefaultNetwork, net_id: i32, as_wifi: bool) -> Agent {
        let mut nc = NetworkCapabilities::new();
        nc.capabilities |= bits(&[
            NET_CAPABILITY_INTERNET,
            NET_CAPABILITY_NOT_ROAMING,
            NET_CAPABILITY_FOREGROUND,
            NET_CAPABILITY_NOT_CONGESTED,
            NET_CAPABILITY_NOT_SUSPENDED,
            NET_CAPABILITY_NOT_VCN_MANAGED,
        ]);
        if !n.metered {
            nc.capabilities |= bits(&[NET_CAPABILITY_NOT_METERED]);
        }
        nc.capabilities |= match n.connectivity {
            Connectivity::Full => bits(&[NET_CAPABILITY_VALIDATED]),
            Connectivity::Portal => bits(&[NET_CAPABILITY_CAPTIVE_PORTAL]),
            Connectivity::Limited => 0,
        };
        let (transport, network_type, type_name, extra_info) = if as_wifi {
            // ClientModeImpl's NetworkAgentConfig: TYPE_WIFI, NETWORKTYPE "WIFI", no legacy extra info
            (TRANSPORT_WIFI, TYPE_WIFI, "WIFI", None)
        } else {
            // EthernetNetworkFactory: legacy extra info = the interface's hardware address
            (
                TRANSPORT_ETHERNET,
                TYPE_ETHERNET,
                "Ethernet",
                n.hw_address.clone(),
            )
        };
        nc.transports = bits(&[transport]);
        let routes = n
            .gateways
            .iter()
            .map(|gw| RouteInfo {
                destination: match gw {
                    IpAddr::V4(_) => (IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                    IpAddr::V6(_) => (IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
                },
                gateway: Some(*gw),
                interface: Some(n.interface.clone()),
                route_type: RTN_UNICAST,
                mtu: 0,
            })
            .collect();
        Agent {
            net_id,
            source: n.clone(),
            // NetworkAgent.markConnected: CONNECTED with no reason; NetworkAgentConfig's legacy subtype name defaults to ""
            info: NetworkInfo {
                network_type,
                subtype: 0,
                type_name: Some(type_name.to_owned()),
                subtype_name: Some(String::new()),
                state: "CONNECTED".to_owned(),
                detailed_state: "CONNECTED".to_owned(),
                is_failover: false,
                is_available: true,
                is_roaming: false,
                reason: None,
                extra_info,
            },
            capabilities: nc,
            link: LinkProperties {
                interface_name: Some(n.interface.clone()),
                dnses: n.dns.clone(),
                domains: n.search.clone(),
                mtu: n.mtu.and_then(|m| i32::try_from(m).ok()).unwrap_or(0),
                routes,
                http_proxy: n.proxy.as_ref().map(proxy_info),
                ..LinkProperties::default()
            },
            metered: n.metered,
        }
    }
}

/// ProxyInfo.buildDirectProxy of the host's proxy.
fn proxy_info(p: &HostProxy) -> ProxyInfo {
    ProxyInfo {
        host: p.host.clone(),
        port: p.port.into(),
        exclusions: p.exclusions.clone(),
    }
}

/// ProxyTracker.sendProxyBroadcast's intent; no proxy = `buildDirectProxy("", 0, [])`.
fn proxy_change(proxy: Option<&ProxyInfo>) -> binder::Result<Intent> {
    let none = ProxyInfo {
        host: String::new(),
        port: 0,
        exclusions: Vec::new(),
    };
    Ok(Intent {
        action: Some(PROXY_CHANGE_ACTION.to_owned()),
        flags: FLAG_RECEIVER_REPLACE_PENDING,
        extras: Some(Bundle::from_entries(vec![(
            EXTRA_PROXY_INFO.to_owned(),
            Value::parcelable("android.net.ProxyInfo", proxy.unwrap_or(&none))?,
        )])),
        ..Intent::default()
    })
}

/// What the transitions read and write under one lock.
struct State {
    agent: Option<Agent>,
    /// NetIdManager.mLastNetId: the last netId reserved (MIN_NET_ID - 1 before the first).
    last_net_id: i32,
}

/// One registered NetworkCallback: ConnectivityService's NetworkRequestInfo.
struct Registration {
    uid: u32,
    request: NetworkRequest,
    /// Where its callbacks go.
    messenger: SpIBinder,
    /// Releases the registration when the caller's binder dies; unlinked by dropping.
    _death: Option<ClientDeath>,
}

/// A death link on a caller's binder. The proxy is held with it: libbinder unlinks every recipient when a proxy's last strong reference drops, and the death is then never told.
struct ClientDeath {
    _recipient: DeathRecipient,
    _client: SpIBinder,
}

/// NetworkCapabilities.satisfiedByNetworkCapabilities of `want` against our agent's `have`. The agent names no uid set, owner or requestor, so satisfiedByUids and satisfiedByRequestor always hold;
/// no specifier crosses the parcel codec.
fn satisfies(have: &NetworkCapabilities, want: &NetworkCapabilities) -> bool {
    have.capabilities & want.capabilities == want.capabilities
        && have.capabilities & want.forbidden == 0
        && (want.transports == 0 || have.transports & want.transports != 0)
        && want.link_up_kbps <= have.link_up_kbps
        && want.link_down_kbps <= have.link_down_kbps
        && (have.enterprise_id & want.enterprise_id == want.enterprise_id
            || (have.enterprise_id == 0 && want.enterprise_id == 1 << NET_ENTERPRISE_ID_1))
        && want.signal_strength <= have.signal_strength
        && (want.ssid.is_none() || want.ssid == have.ssid)
        && (want.sub_ids.is_empty() || have.sub_ids.iter().any(|s| want.sub_ids.contains(s)))
        && want.reservation_id == have.reservation_id
}

/// The callbacks a request wanting `want` hears when the agent goes from `old` to `new`, in order: (code, whether it is about `new`).
/// A network it did not match before is AVAILABLE, one it no longer matches is LOST; a replaced network is the new AVAILABLE then the old LOST.
fn transition(
    want: &NetworkCapabilities,
    old: Option<&Agent>,
    new: Option<&Agent>,
) -> Vec<(i32, bool)> {
    let old = old.filter(|a| satisfies(&a.capabilities, want));
    let new = new.filter(|a| satisfies(&a.capabilities, want));
    match (old, new) {
        (None, None) => Vec::new(),
        (None, Some(_)) => vec![(CALLBACK_AVAILABLE, true)],
        (Some(_), None) => vec![(CALLBACK_LOST, false)],
        (Some(o), Some(n)) if o.net_id != n.net_id => {
            vec![(CALLBACK_AVAILABLE, true), (CALLBACK_LOST, false)]
        }
        (Some(o), Some(n)) => {
            let mut out = Vec::new();
            if o.capabilities != n.capabilities {
                out.push((CALLBACK_CAP_CHANGED, true));
            }
            if o.link != n.link {
                out.push((CALLBACK_IP_CHANGED, true));
            }
            out
        }
    }
}

/// RequestInfoPerUidCounter.incrementCountOrThrow: `held` registrations leave room for one more of `uid`.
fn within_limit(uid: u32, held: usize) -> binder::Result<()> {
    let max = if uid == SYSTEM_UID {
        MAX_REQUESTS_SYSTEM_UID
    } else {
        MAX_REQUESTS_PER_UID
    };
    if held < max {
        return Ok(());
    }
    Err(Status::new_service_specific_error_str(
        TOO_MANY_REQUESTS,
        Some(format!("Uid {uid} exceeded its allotted requests limit")),
    ))
}

/// The service's state, shared by the binder and the watch thread.
struct Shared {
    permissions: Arc<Permissions>,
    state: Mutex<State>,
    /// ConnectivityService.mNextNetworkRequestId.
    next_request_id: AtomicI32,
    /// The registered callbacks.
    requests: Mutex<Vec<Registration>>,
    packages: Arc<PackageTable>,
    sticky: StickyBroadcast,
    /// Orders each change with its deliveries (listener, callbacks, sticky): held across apply and publish, never inside `state` or `requests`.
    order: Mutex<()>,
    listener: NetworkListener,
    /// The device has FEATURE_WIFI: the agent is the Wi-Fi one (Agent::of).
    as_wifi: bool,
}

/// The current agent's host network, read by the wifi service (wifi.rs): the one network both services present, no second probe.
#[derive(Clone)]
pub struct NetworkView(Arc<Shared>);

impl NetworkView {
    /// The host network the agent was built from; None = no agent (no default route).
    pub fn current(&self) -> Option<DefaultNetwork> {
        self.0.agent().map(|a| a.source)
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Logs to the services' stderr with the `connectivity:` prefix.
fn note(msg: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "connectivity: {msg}");
}

/// The entries of CALLBACK_AVAILABLE (callCallbackForRequest): capabilities, link properties, and a null LocalNetworkInfo (no local network).
fn available_entries(a: &Agent) -> binder::Result<Vec<(String, Value)>> {
    let mut entries = cap_entries(&a.capabilities)?;
    entries.extend(link_entries(&a.link)?);
    entries.push(("LocalNetworkInfo".to_owned(), Value::Null));
    Ok(entries)
}

/// The NetworkCapabilities entry of CALLBACK_AVAILABLE and CALLBACK_CAP_CHANGED.
fn cap_entries(c: &NetworkCapabilities) -> binder::Result<Vec<(String, Value)>> {
    Ok(vec![(
        "NetworkCapabilities".to_owned(),
        Value::parcelable("android.net.NetworkCapabilities", c)?,
    )])
}

/// The LinkProperties entry of CALLBACK_AVAILABLE and CALLBACK_IP_CHANGED.
fn link_entries(l: &LinkProperties) -> binder::Result<Vec<(String, Value)>> {
    Ok(vec![(
        "LinkProperties".to_owned(),
        Value::parcelable("android.net.LinkProperties", l)?,
    )])
}

/// callCallbackForRequest: the common Bundle (NetworkRequest, Network) plus `extra`, sent to the request's Messenger as `code` (arg1 = blocked reasons: none).
fn send_callback(
    request: &NetworkRequest,
    messenger: &SpIBinder,
    code: i32,
    net_id: i32,
    extra: binder::Result<Vec<(String, Value)>>,
) {
    let bundle = (|| -> binder::Result<Bundle> {
        let mut entries = vec![
            (
                "NetworkRequest".to_owned(),
                Value::parcelable("android.net.NetworkRequest", request)?,
            ),
            (
                "Network".to_owned(),
                Value::parcelable("android.net.Network", &Network { net_id })?,
            ),
        ];
        entries.extend(extra?);
        Ok(Bundle::from_entries(entries))
    })();
    let sent = bundle.and_then(|b| {
        let client = <dyn IMessenger as FromIBinder>::try_from(messenger.clone())?;
        client.send(Some(&Message::new(code, 0, b)))
    });
    // a dead client is ConnectivityService's "may occur naturally in the race of binder death": logged, not thrown
    if let Err(e) = sent {
        note(format_args!(
            "callback {code} for request {} not sent: {e}",
            request.request_id
        ));
    }
}

/// The CONNECTIVITY_ACTION intent (ConnectivityService.makeGeneralIntent, sendLegacyNetworkBroadcast): EXTRA_NETWORK_INFO, EXTRA_NETWORK_TYPE, and EXTRA_NO_CONNECTIVITY when the default network went away.
fn connectivity_action(info: &NetworkInfo, no_connectivity: bool) -> binder::Result<Intent> {
    let mut entries = vec![
        (
            EXTRA_NETWORK_INFO.to_owned(),
            Value::parcelable("android.net.NetworkInfo", info)?,
        ),
        (EXTRA_NETWORK_TYPE.to_owned(), Value::Int(info.network_type)),
    ];
    if no_connectivity {
        entries.push((EXTRA_NO_CONNECTIVITY.to_owned(), Value::Bool(true)));
    }
    Ok(Intent {
        action: Some(CONNECTIVITY_ACTION.to_owned()),
        extras: Some(Bundle::from_entries(entries)),
        ..Intent::default()
    })
}

impl Shared {
    fn agent(&self) -> Option<Agent> {
        locked(&self.state).agent.clone()
    }

    fn sticky_send(&self, intent: binder::Result<Intent>) {
        // AOSP's U+ delivery group policy (applyMostRecentPolicyForConnectivityAction, ConnectivityService.java:4095-4103) and EXTRA_INET_CONDITION are not sent: counted
        atl_diag::answered(CM, "delivery group policy not modelled");
        atl_diag::answered(CM, "EXTRA_INET_CONDITION not sent");
        match intent {
            Ok(intent) => (self.sticky)(&intent, Some(CONNECTIVITY_MAX_MANIFEST_API)),
            Err(e) => note(format_args!("CONNECTIVITY_ACTION not built: {e}")),
        }
    }

    /// The current snapshot to the listener, in the order of the changes: declares the network input even when the first host read failed.
    fn publish(&self) {
        let _order = locked(&self.order);
        (self.listener)(self.agent().map(|a| a.capabilities));
    }

    /// Applies the host's answer; an unreadable one keeps the current agent.
    fn take(&self, answer: Option<&str>) {
        match answer.map(DefaultNetwork::parse_arg).transpose() {
            Ok(next) => self.apply(next),
            Err(e) => note(format_args!("host network answer unreadable: {e}")),
        }
    }

    /// ConnectivityService's transitions for the host's network becoming `next` (module doc). The same network changing its link or capabilities keeps its netId.
    fn apply(&self, next: Option<DefaultNetwork>) {
        let _order = locked(&self.order);
        let (old, new) = {
            let mut st = locked(&self.state);
            let old = st.agent.clone();
            let new = match (&old, next) {
                (Some(o), Some(n)) if o.source == n => return,
                (Some(o), Some(n)) if o.source.interface == n.interface => {
                    Some(Agent::of(&n, o.net_id, self.as_wifi))
                }
                (_, Some(n)) => {
                    st.last_net_id += 1;
                    Some(Agent::of(&n, st.last_net_id, self.as_wifi))
                }
                (_, None) => None,
            };
            st.agent = new.clone();
            (old, new)
        };
        // the listener before the callbacks: an app that hears this change must find the job scheduler's input already moved
        (self.listener)(new.as_ref().map(|a| a.capabilities.clone()));
        // makeDefaultNetwork / updateLinkProperties: setDefaultProxy, which stays silent on an unchanged proxy
        let proxy = |a: &Option<Agent>| a.as_ref().and_then(|a| a.link.http_proxy.clone());
        let now = proxy(&new);
        if proxy(&old) != now {
            match proxy_change(now.as_ref()) {
                Ok(intent) => (self.sticky)(&intent, None),
                Err(e) => note(format_args!("PROXY_CHANGE not built: {e}")),
            }
        }
        let requests: Vec<(NetworkRequest, SpIBinder)> = locked(&self.requests)
            .iter()
            .map(|r| (r.request.clone(), r.messenger.clone()))
            .collect();
        for (request, messenger) in &requests {
            for (code, about_new) in transition(&request.capabilities, old.as_ref(), new.as_ref()) {
                let agent = if about_new { &new } else { &old };
                if let Some(agent) = agent {
                    send_agent_callback(request, messenger, code, agent);
                }
            }
        }
        match (old, new) {
            (None, Some(n)) => self.sticky_send(connectivity_action(&n.info, false)),
            (Some(o), None) => {
                let mut info = o.info.clone();
                info.state = "DISCONNECTED".to_owned();
                info.detailed_state = "DISCONNECTED".to_owned();
                self.sticky_send(connectivity_action(&info, true));
            }
            (Some(o), Some(n)) if o.net_id != n.net_id => {
                atl_diag::answered(CM, "default network switch: onLosing not modelled");
                self.sticky_send(connectivity_action(&n.info, false));
            }
            _ => {}
        }
    }

    /// Files `request` for the calling uid (trackUidAndRegisterNetworkRequest): counted against its limit, tied to the life of `client`, and told of the agent at once when it matches.
    fn register(
        self: &Arc<Self>,
        uid: u32,
        request: NetworkRequest,
        messenger: &SpIBinder,
        client: Option<&SpIBinder>,
    ) -> binder::Result<NetworkRequest> {
        // under `order`: no change is delivered between the registration and its first callback
        let _order = locked(&self.order);
        let mut requests = locked(&self.requests);
        within_limit(uid, requests.iter().filter(|r| r.uid == uid).count())?;
        let mut death = None;
        if let Some(mut client) = client.cloned().filter(|c| c.is_remote()) {
            let weak: Weak<Shared> = Arc::downgrade(self);
            let id = request.request_id;
            let mut recipient = DeathRecipient::new(move || {
                if let Some(shared) = weak.upgrade() {
                    locked(&shared.requests).retain(|r| r.request.request_id != id);
                }
            });
            // NetworkRequestInfo.linkDeathRecipient: a binder already dead releases the request at once
            if client.link_to_death(&mut recipient).is_err() {
                return Ok(request);
            }
            death = Some(ClientDeath {
                _recipient: recipient,
                _client: client,
            });
        }
        requests.push(Registration {
            uid,
            request: request.clone(),
            messenger: messenger.clone(),
            _death: death,
        });
        drop(requests);
        // oneway: ConnectivityManager holds sCallbacks while this call runs, so its handler finds the request registered when the message arrives
        if let Some(agent) = self
            .agent()
            .filter(|a| satisfies(&a.capabilities, &request.capabilities))
        {
            send_agent_callback(&request, messenger, CALLBACK_AVAILABLE, &agent);
        }
        Ok(request)
    }
}

/// `code` about `agent`, with the entries that code carries.
fn send_agent_callback(request: &NetworkRequest, messenger: &SpIBinder, code: i32, agent: &Agent) {
    let extra = match code {
        CALLBACK_AVAILABLE => available_entries(agent),
        CALLBACK_CAP_CHANGED => cap_entries(&agent.capabilities),
        CALLBACK_IP_CHANGED => link_entries(&agent.link),
        _ => Ok(Vec::new()),
    };
    send_callback(request, messenger, code, agent.net_id, extra);
}

struct ConnectivityService {
    shared: Arc<Shared>,
}

impl ConnectivityService {
    /// ConnectivityService.enforceAccessPermission (enforceCallingOrSelfPermission -> SecurityException).
    fn enforce_access(&self, method: &str) -> binder::Result<()> {
        if self.shared.permissions.holds(
            ThreadState::get_calling_uid(),
            &[ACCESS_NETWORK_STATE],
            false,
        ) {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {ACCESS_NETWORK_STATE}")),
        ))
    }

    /// The checks of listenForNetwork, in its order, and the capabilities it files: `asked` restricted to what the caller may name.
    fn listen_capabilities(
        &self,
        uid: u32,
        asked: &NetworkCapabilities,
        package: Option<&str>,
    ) -> binder::Result<NetworkCapabilities> {
        let holds = |names: &[&str]| self.shared.permissions.holds(uid, names, false);
        let settings = SETTINGS_PERMISSIONS.iter().any(|p| holds(&[p]));
        if asked.transports != bits(&[TRANSPORT_WIFI]) || !holds(&[ACCESS_WIFI_STATE]) {
            self.enforce_access("listenForNetwork")?;
        }
        let security = |what: &str| {
            Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "Insufficient permissions to request a specific {what}"
                )),
            )
        };
        if asked.ssid.is_some() && !settings {
            return Err(security("SSID"));
        }
        if asked.signal_strength != SIGNAL_STRENGTH_UNSPECIFIED
            && !settings
            && !holds(&[SIGNAL_STRENGTH_WAKEUP])
        {
            return Err(security("signal strength"));
        }
        self.shared
            .packages
            .snapshot()
            .check_package(uid, package)?;
        let illegal = |what: &str| {
            Status::new_exception_str(ExceptionCode::ILLEGAL_ARGUMENT, Some(what.to_owned()))
        };
        if asked.private_dns_broken {
            return Err(illegal("Can't request broken private DNS"));
        }
        if !asked.allowed_uids.is_empty() {
            return Err(illegal("Can't request access UIDs"));
        }
        let mut nc = asked.clone();
        // restrictRequestUidsForCallerAndSetRequestorInfo
        if !settings && nc.uids.is_some() {
            nc.uids = Some(vec![UidRange {
                start: uid as i32,
                stop: uid as i32,
            }]);
        }
        nc.requestor_uid = uid as i32;
        nc.requestor_package_name = package.map(str::to_owned);
        nc.administrator_uids = Vec::new();
        nc.owner_uid = INVALID_UID;
        if !holds(&[CHANGE_NETWORK_STATE]) {
            nc.capabilities |= bits(&[NET_CAPABILITY_FOREGROUND]);
        }
        Ok(nc)
    }

    fn next_request_id(&self) -> i32 {
        self.shared.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    fn network(&self) -> Option<Network> {
        self.shared.agent().map(|a| Network { net_id: a.net_id })
    }

    /// The agent `n` names, if it is the current one.
    fn agent_of(&self, n: Option<&Network>) -> Option<Agent> {
        let n = n?;
        self.shared.agent().filter(|a| a.net_id == n.net_id)
    }
}

impl Interface for ConnectivityService {}

/// RemoteCallbackList.register / unregister (a null callback: `callback.asBinder()` throws NullPointerException).
fn listener_present(
    l: Option<&Strong<dyn INetworkActivityListener>>,
    method: &str,
) -> binder::Result<()> {
    match l {
        Some(_) => Ok(()),
        None => Err(Status::new_exception_str(
            ExceptionCode::NULL_POINTER,
            Some(format!("{method}: null INetworkActivityListener")),
        )),
    }
}

impl IConnectivityManager for ConnectivityService {
    /// getActiveNetworkInfo -> getFilteredNetworkInfo of the default network: its NetworkInfo (nothing blocks it), null without one.
    fn r#getActiveNetworkInfo(&self) -> binder::Result<Option<NetworkInfo>> {
        self.enforce_access("getActiveNetworkInfo")?;
        Ok(self.shared.agent().map(|a| a.info))
    }

    fn r#getActiveNetworkInfoForUid(
        &self,
        _uid: i32,
        _ignore_blocked: bool,
    ) -> binder::Result<Option<NetworkInfo>> {
        self.enforce_access("getActiveNetworkInfoForUid")?;
        Ok(self.shared.agent().map(|a| a.info))
    }

    /// getNetworkInfoForUid, behind ConnectivityManager.getNetworkInfo(Network): the NetworkInfo of `network` (nothing blocks a uid), null for a network that is not ours.
    fn r#getNetworkInfoForUid(
        &self,
        network: Option<&Network>,
        _uid: i32,
        _ignore_blocked: bool,
    ) -> binder::Result<Option<NetworkInfo>> {
        self.enforce_access("getNetworkInfoForUid")?;
        Ok(self.agent_of(network).map(|a| a.info))
    }

    /// getNetworkInfo(type): the agent's NetworkInfo when its legacy type is `network_type` (see the module doc's divergence otherwise).
    fn r#getNetworkInfo(&self, network_type: i32) -> binder::Result<Option<NetworkInfo>> {
        self.enforce_access("getNetworkInfo")?;
        Ok(self
            .shared
            .agent()
            .filter(|a| a.info.network_type == network_type)
            .map(|a| a.info))
    }

    /// getActiveNetwork -> getActiveNetworkForUidInternal: the default network, null without one.
    fn r#getActiveNetwork(&self) -> binder::Result<Option<Network>> {
        self.enforce_access("getActiveNetwork")?;
        Ok(self.network())
    }

    fn r#getActiveNetworkForUid(
        &self,
        _uid: i32,
        _ignore_blocked: bool,
    ) -> binder::Result<Option<Network>> {
        self.enforce_access("getActiveNetworkForUid")?;
        Ok(self.network())
    }

    fn r#getNetworkForType(&self, network_type: i32) -> binder::Result<Option<Network>> {
        self.enforce_access("getNetworkForType")?;
        Ok(self
            .shared
            .agent()
            .filter(|a| a.info.network_type == network_type)
            .map(|a| Network { net_id: a.net_id }))
    }

    /// getAllNetworks: one entry per agent.
    fn r#getAllNetworks(&self) -> binder::Result<Option<Vec<Option<Network>>>> {
        self.enforce_access("getAllNetworks")?;
        Ok(Some(self.network().into_iter().map(Some).collect()))
    }

    /// getNetworkCapabilities: the agent's, restricted for the caller (see Agent::of); null for a network that is not ours.
    fn r#getNetworkCapabilities(
        &self,
        network: Option<&Network>,
        _package: Option<&str>,
        _tag: Option<&str>,
    ) -> binder::Result<Option<NetworkCapabilities>> {
        self.enforce_access("getNetworkCapabilities")?;
        Ok(self.agent_of(network).map(|a| a.capabilities))
    }

    fn r#getLinkProperties(
        &self,
        network: Option<&Network>,
    ) -> binder::Result<Option<LinkProperties>> {
        self.enforce_access("getLinkProperties")?;
        Ok(self.agent_of(network).map(|a| a.link))
    }

    fn r#getActiveLinkProperties(&self) -> binder::Result<Option<LinkProperties>> {
        self.enforce_access("getActiveLinkProperties")?;
        Ok(self.shared.agent().map(|a| a.link))
    }

    /// getProxyForNetwork (ConnectivityService.java:7291): the global proxy (none here), else `network`'s own, the default network's for null; no permission check.
    fn r#getProxyForNetwork(&self, network: Option<&Network>) -> binder::Result<Option<ProxyInfo>> {
        let agent = match network {
            None => self.shared.agent(),
            some => self.agent_of(some),
        };
        Ok(agent.and_then(|a| a.link.http_proxy))
    }

    /// getGlobalProxy: set by a device owner only (ProxyTracker.mGlobalProxy), so null.
    fn r#getGlobalProxy(&self) -> binder::Result<Option<ProxyInfo>> {
        Ok(None)
    }

    /// isActiveNetworkMetered: the agent's metered state; no active network -> true ("the most conservative value").
    fn r#isActiveNetworkMetered(&self) -> binder::Result<bool> {
        self.enforce_access("isActiveNetworkMetered")?;
        Ok(self.shared.agent().is_none_or(|a| a.metered))
    }

    /// listenForNetwork (registerNetworkCallback): a LISTEN request, which hears every network that satisfies it; here that is the one agent or none.
    fn r#listenForNetwork(
        &self,
        capabilities: Option<&NetworkCapabilities>,
        messenger: Option<&Messenger>,
        binder: Option<&SpIBinder>,
        _callback_flags: i32,
        package: Option<&str>,
        _tag: Option<&str>,
        _declared_methods: i32,
    ) -> binder::Result<Option<NetworkRequest>> {
        let (Some(capabilities), Some(messenger)) = (capabilities, messenger) else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("listenForNetwork: null NetworkCapabilities or Messenger"),
            ));
        };
        let uid = ThreadState::get_calling_uid();
        let request = NetworkRequest {
            capabilities: self.listen_capabilities(uid, capabilities, package)?,
            legacy_type: TYPE_NONE,
            request_id: self.next_request_id(),
            request_type: LISTEN_NAME.to_owned(),
        };
        self.shared
            .register(uid, request, &messenger.target, binder)
            .map(Some)
    }

    /// getEnabledConnectivityManagerFeatures: none of the flagged ones. Without USE_DECLARED_METHODS_FOR_CALLBACKS the client declares every method and is sent every callback.
    fn r#getEnabledConnectivityManagerFeatures(&self) -> binder::Result<i64> {
        Ok(0)
    }

    /// requestNetwork, TRACK_DEFAULT only (registerDefaultNetworkCallback): copyDefaultNetworkCapabilitiesForUid's capabilities (the default request's: INTERNET, NOT_VCN_MANAGED, constructor defaults without NOT_VPN)
    /// for the caller's uid, with the requestor set (restrictRequestUidsForCallerAndSetRequestorInfo); then CALLBACK_AVAILABLE when there is a default network.
    fn r#requestNetwork(
        &self,
        _as_uid: i32,
        _capabilities: Option<&NetworkCapabilities>,
        req_type: i32,
        messenger: Option<&Messenger>,
        _timeout: i32,
        binder: Option<&SpIBinder>,
        legacy: i32,
        _callback_flags: i32,
        package: Option<&str>,
        _tag: Option<&str>,
        _declared_methods: i32,
    ) -> binder::Result<Option<NetworkRequest>> {
        if req_type != TRACK_DEFAULT {
            // an unimplemented sub-case: the reply hook counts requestNetwork `unimplemented` with this cause
            atl_diag::set_cause("type other than TRACK_DEFAULT");
            return Err(binder::StatusCode::UNKNOWN_TRANSACTION.into());
        }
        self.enforce_access("requestNetwork")?;
        let Some(messenger) = messenger else {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("requestNetwork: null Messenger"),
            ));
        };
        let uid = ThreadState::get_calling_uid() as i32;
        let mut nc = NetworkCapabilities::new();
        nc.capabilities |= bits(&[NET_CAPABILITY_INTERNET, NET_CAPABILITY_NOT_VCN_MANAGED]);
        nc.capabilities &= !bits(&[NET_CAPABILITY_NOT_VPN]);
        nc.uids = Some(vec![UidRange {
            start: uid,
            stop: uid,
        }]);
        nc.requestor_uid = uid;
        nc.requestor_package_name = package.map(str::to_owned);
        let request = NetworkRequest {
            capabilities: nc,
            legacy_type: legacy,
            request_id: self.next_request_id(),
            request_type: TRACK_DEFAULT_NAME.to_owned(),
        };
        self.shared
            .register(uid as u32, request, &messenger.target, binder)
            .map(Some)
    }

    /// registerNetworkActivityListener (ConnectivityService.java:4197): RemoteCallbackList.register, no permission check; a null listener is the NullPointerException `register` throws.
    /// Nothing is kept: the default network never goes idle here (module doc), so the listener would never be called.
    fn r#registerNetworkActivityListener(
        &self,
        l: Option<&Strong<dyn INetworkActivityListener>>,
    ) -> binder::Result<()> {
        listener_present(l, "registerNetworkActivityListener")
    }

    /// unregisterNetworkActivityListener (:4205): RemoteCallbackList.unregister, which also takes a null listener as a NullPointerException.
    fn r#unregisterNetworkActivityListener(
        &self,
        l: Option<&Strong<dyn INetworkActivityListener>>,
    ) -> binder::Result<()> {
        listener_present(l, "unregisterNetworkActivityListener")
    }

    /// isDefaultNetworkActive (:4213): mIsDefaultNetworkActive, true at start and whenever the default network changes without an idle timer; no timer is ever set here (module doc).
    fn r#isDefaultNetworkActive(&self) -> binder::Result<bool> {
        Ok(true)
    }

    /// releaseNetworkRequest: forgets the caller's own request, or any for the system uid (getNriForAppRequest). No UNAVAIL callback: AOSP sends none on release.
    fn r#releaseNetworkRequest(&self, request: Option<&NetworkRequest>) -> binder::Result<()> {
        if let Some(r) = request {
            let uid = ThreadState::get_calling_uid();
            locked(&self.shared.requests).retain(|have| {
                have.request.request_id != r.request_id || (uid != SYSTEM_UID && uid != have.uid)
            });
        }
        Ok(())
    }
}

/// The service's binder, registered with `addService`, and its watch. The host's network is read at start, then followed by one waiting call at a time.
/// `host` and `change` ask atld; `sticky` sends the CONNECTIVITY_ACTION broadcasts through the activity manager; `listener` gets the network at each change and once at start (subscribe, then snapshot);
/// `as_wifi`: the device has FEATURE_WIFI (Agent::of). Also returns the agent's view for the wifi service.
pub fn start(
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    host: HostNetwork,
    change: HostNetworkChange,
    sticky: StickyBroadcast,
    listener: NetworkListener,
    as_wifi: bool,
) -> io::Result<(SpIBinder, NetworkView)> {
    let shared = Arc::new(Shared {
        permissions,
        state: Mutex::new(State {
            agent: None,
            last_net_id: MIN_NET_ID - 1,
        }),
        next_request_id: AtomicI32::new(1),
        requests: Mutex::new(Vec::new()),
        packages,
        sticky,
        order: Mutex::new(()),
        listener,
        as_wifi,
    });
    let mut seen = host().unwrap_or_else(|e| {
        note(format_args!("host network request failed: {e}"));
        None
    });
    shared.take(seen.as_deref());
    shared.publish();
    let follower = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("connectivity-watch".into())
        .spawn(move || {
            loop {
                match change(seen.clone()) {
                    Ok(next) => {
                        follower.take(next.as_deref());
                        seen = next;
                    }
                    Err(e) => return note(format_args!("host network watch ends: {e}")),
                }
            }
        })?;
    let view = NetworkView(Arc::clone(&shared));
    Ok((
        BnConnectivityManager::new_binder(
            ConnectivityService { shared },
            BinderFeatures::default(),
        )
        .as_binder(),
        view,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(connectivity: Connectivity) -> DefaultNetwork {
        DefaultNetwork {
            interface: "eth0".to_owned(),
            hw_address: Some("02:00:00:00:00:01".to_owned()),
            gateways: Vec::new(),
            dns: Vec::new(),
            search: None,
            mtu: Some(1500),
            metered: false,
            connectivity,
            proxy: None,
        }
    }

    /// What NetworkRequest.Builder asks for with `capabilities` added to the defaults.
    fn want(capabilities: &[u32]) -> NetworkCapabilities {
        let mut nc = NetworkCapabilities::new();
        nc.capabilities |= bits(capabilities);
        nc
    }

    /// The transport is the device's (FEATURE_WIFI), whatever the host link is: the same wired host is the Wi-Fi agent (ClientModeImpl: TYPE_WIFI "WIFI", no extra info) with the feature,
    /// the Ethernet agent (EthernetNetworkFactory: TYPE_ETHERNET "Ethernet", extra info = hardware address) without.
    #[test]
    fn the_transport_follows_the_wifi_feature() {
        let wifi = Agent::of(&host(Connectivity::Full), 100, true);
        assert_eq!(wifi.capabilities.transports, 1 << 1);
        assert_eq!(wifi.info.network_type, 1);
        assert_eq!(wifi.info.type_name.as_deref(), Some("WIFI"));
        assert_eq!(wifi.info.extra_info, None);
        let ethernet = Agent::of(&host(Connectivity::Full), 100, false);
        assert_eq!(ethernet.capabilities.transports, 1 << 3);
        assert_eq!(ethernet.info.network_type, 9);
        assert_eq!(ethernet.info.type_name.as_deref(), Some("Ethernet"));
        assert_eq!(
            ethernet.info.extra_info.as_deref(),
            Some("02:00:00:00:00:01")
        );
    }

    /// The host's proxy is the network's: LinkProperties carries it, a proxy change alone is IP_CHANGED (LinkProperties.equals reads mHttpProxy), and none is null.
    #[test]
    fn the_host_proxy_is_the_networks_proxy() {
        let without = Agent::of(&host(Connectivity::Full), 100, false);
        assert_eq!(without.link.http_proxy, None);
        let with = Agent::of(
            &DefaultNetwork {
                proxy: Some(HostProxy {
                    host: "127.0.0.1".into(),
                    port: 3128,
                    exclusions: vec!["localhost".into()],
                }),
                ..host(Connectivity::Full)
            },
            100,
            false,
        );
        assert_eq!(
            with.link.http_proxy,
            Some(ProxyInfo {
                host: "127.0.0.1".into(),
                port: 3128,
                exclusions: vec!["localhost".into()],
            })
        );
        let internet = want(&[NET_CAPABILITY_INTERNET]);
        assert_eq!(
            transition(&internet, Some(&without), Some(&with)),
            [(CALLBACK_IP_CHANGED, true)]
        );
    }

    #[test]
    fn a_listen_matches_by_capability_and_transport() {
        let have = Agent::of(&host(Connectivity::Full), 100, false).capabilities;
        assert!(satisfies(&have, &want(&[NET_CAPABILITY_INTERNET])));
        assert!(satisfies(&have, &want(&[NET_CAPABILITY_VALIDATED])));
        assert!(!satisfies(&have, &want(&[NET_CAPABILITY_CAPTIVE_PORTAL])));
        let mut wifi = want(&[]);
        wifi.transports = bits(&[TRANSPORT_WIFI]);
        assert!(!satisfies(&have, &wifi));
        wifi.transports = bits(&[TRANSPORT_WIFI, TRANSPORT_ETHERNET]);
        assert!(satisfies(&have, &wifi));
        let mut unmetered_forbidden = want(&[]);
        unmetered_forbidden.forbidden = bits(&[NET_CAPABILITY_NOT_METERED]);
        assert!(!satisfies(&have, &unmetered_forbidden));
    }

    #[test]
    fn a_request_hears_only_the_networks_it_matches() {
        let full = Agent::of(&host(Connectivity::Full), 100, false);
        let limited = Agent::of(&host(Connectivity::Limited), 100, false);
        let replaced = Agent::of(&host(Connectivity::Full), 101, false);
        let internet = want(&[NET_CAPABILITY_INTERNET]);
        let validated = want(&[NET_CAPABILITY_VALIDATED]);
        assert_eq!(transition(&validated, None, Some(&limited)), []);
        assert_eq!(
            transition(&validated, Some(&limited), Some(&full)),
            [(CALLBACK_AVAILABLE, true)]
        );
        assert_eq!(
            transition(&validated, Some(&full), Some(&limited)),
            [(CALLBACK_LOST, false)]
        );
        assert_eq!(
            transition(&internet, Some(&full), Some(&limited)),
            [(CALLBACK_CAP_CHANGED, true)]
        );
        assert_eq!(
            transition(&internet, Some(&full), Some(&replaced)),
            [(CALLBACK_AVAILABLE, true), (CALLBACK_LOST, false)]
        );
        assert_eq!(transition(&validated, Some(&limited), None), []);
    }

    #[test]
    fn a_uid_holds_at_most_99_requests() {
        assert!(within_limit(10_001, 98).is_ok());
        let refused = within_limit(10_001, 99).expect_err("the 100th");
        assert_eq!(refused.service_specific_error(), TOO_MANY_REQUESTS);
        assert!(within_limit(SYSTEM_UID, 248).is_ok());
        assert!(within_limit(SYSTEM_UID, 249).is_err());
    }
}
