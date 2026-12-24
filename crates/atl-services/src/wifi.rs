// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `wifi` service (Context.WIFI_SERVICE): IWifiManager as WifiServiceImpl (packages/modules/Wifi service) answers an app. Registered only on a device with FEATURE_WIFI, as SystemServer starts
//! WifiService only then (startOtherServices); atld's `--network-as-wifi` (desktop adaptation, default on) adds the feature, and without it there is no service and WifiManager is null, as on AOSP.
//! The radio is always enabled (WIFI_STATE_ENABLED). The connection is the connectivity service's agent ([`NetworkView`]: the host's default network, no second probe): connected while it exists.
//! Identities are always redacted as for a caller without location access (behaviour decision: the host's SSID and BSSID are the user's location): SSID unknown, BSSID and MAC
//! WifiInfo.DEFAULT_MAC_ADDRESS, network id -1. Signal and rate: the host link has neither in AOSP's terms, so RSSI = WifiManager's MAX_RSSI (the weakest level calculateSignalLevel counts as full)
//! and link speed / frequency = WifiInfo's own "unknown" values.
//! Scans: an app never passes enforceCanAccessScanResults (location off), so getScanResults answers null (WifiManager turns it into an empty list) and startScan false.
//! Multicast locks: WifiMulticastLockManager's list (uid, binder, tag), released on release or the holder's death; enabled while any is held (the active/inactive owner split is not modelled).
//! Wi-Fi locks: WifiLockManager's list by binder; they hold nothing on the host.
//! Not modelled: setWifiEnabled answers false for every app (AOSP lets an app below Q toggle the radio; the host's radio is not ours), the sticky WIFI_STATE_CHANGED / NETWORK_STATE_CHANGED
//! broadcasts, listeners and callbacks, the connection's IP address (null), addOrUpdateNetwork (its WifiConfiguration has no codec: refused before it reaches here, where AOSP answers -1 from Q).

use std::sync::{Arc, Mutex, MutexGuard, Weak};

use atl_aidl::aidl::android::net::wifi::IWifiManager::{BnWifiManager, IWifiManager};
use atl_parcelables::android::os::{Bundle, WorkSource};
use atl_parcelables::codecs::android::net::wifi::WifiInfo::WifiInfo;
use atl_parcelables::com::android::modules::utils::ParceledListSlice;
use atl_platform_host::DefaultNetwork;
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status,
    ThreadState,
};

use crate::connectivity::NetworkView;
use crate::packages::{PackageTable, Permissions};

/// WifiServiceImpl.enforceAccessPermission.
const ACCESS_WIFI_STATE: &str = "android.permission.ACCESS_WIFI_STATE";
/// enforceChangePermission (after AppOpsManager.checkPackage; the CHANGE_WIFI_STATE app op is not noted).
const CHANGE_WIFI_STATE: &str = "android.permission.CHANGE_WIFI_STATE";
/// enforceMulticastChangePermission.
const CHANGE_WIFI_MULTICAST_STATE: &str = "android.permission.CHANGE_WIFI_MULTICAST_STATE";
/// acquireWifiLock / releaseWifiLock.
const WAKE_LOCK: &str = "android.permission.WAKE_LOCK";
/// checkNetworkSettingsPermission, checkNetworkSetupWizardPermission: their holders keep the fields REDACT_FOR_NETWORK_SETTINGS clears.
const NETWORK_SETTINGS: [&str; 2] = [
    "android.permission.NETWORK_SETTINGS",
    "android.permission.NETWORK_SETUP_WIZARD",
];
/// WifiManager.WIFI_STATE_ENABLED.
const WIFI_STATE_ENABLED: i32 = 3;
/// WifiManager.MAX_RSSI (WifiManager.java :1925): the weakest RSSI calculateSignalLevel reports as the top level.
const MAX_RSSI: i32 = -55;
/// WifiInfo.INVALID_RSSI, LINK_SPEED_UNKNOWN, UNKNOWN_FREQUENCY (WifiInfo.java :155, :241, :158).
const INVALID_RSSI: i32 = -127;
const LINK_SPEED_UNKNOWN: i32 = -1;
const UNKNOWN_FREQUENCY: i32 = -1;
/// WifiInfo.DEFAULT_MAC_ADDRESS (:100): what a redacted BSSID or MAC reads.
const DEFAULT_MAC_ADDRESS: &str = "02:00:00:00:00:00";
/// WifiConfiguration.INVALID_NETWORK_ID.
const INVALID_NETWORK_ID: i32 = -1;
/// WifiInfo IS_PRIMARY_NO_PERMISSION / _FALSE / _TRUE (:208-212).
const IS_PRIMARY_NO_PERMISSION: i32 = -1;
const IS_PRIMARY_FALSE: i32 = 0;
const IS_PRIMARY_TRUE: i32 = 1;
/// SubscriptionManager.INVALID_SUBSCRIPTION_ID; MloLink.INVALID_MLO_LINK_ID.
const INVALID_SUBSCRIPTION_ID: i32 = -1;
const INVALID_MLO_LINK_ID: i32 = -1;
/// WifiManager.WIFI_MODE_FULL .. WIFI_MODE_FULL_LOW_LATENCY: WifiLockManager.isValidLockMode's set.
const WIFI_MODES: std::ops::RangeInclusive<i32> = 1..=4;

/// WifiInfo after reset() (WifiInfo.java :522-565): the state ClientModeImpl keeps while disconnected.
fn reset_info() -> WifiInfo {
    WifiInfo {
        network_id: INVALID_NETWORK_ID,
        rssi: INVALID_RSSI,
        link_speed: LINK_SPEED_UNKNOWN,
        tx_link_speed: LINK_SPEED_UNKNOWN,
        rx_link_speed: LINK_SPEED_UNKNOWN,
        frequency: UNKNOWN_FREQUENCY,
        ip_address: None,
        ssid: None,
        bssid: None,
        mac_address: None,
        metered_hint: false,
        ephemeral: false,
        trusted: false,
        oem_paid: false,
        oem_private: false,
        carrier_merged: false,
        score: 0,
        is_usable: true,
        tx_success: 0,
        successful_tx_packets_per_second: 0.0,
        tx_retries: 0,
        tx_retried_tx_packets_per_second: 0.0,
        tx_bad: 0,
        lost_tx_packets_per_second: 0.0,
        rx_success: 0,
        successful_rx_packets_per_second: 0.0,
        supplicant_state: "DISCONNECTED".to_owned(),
        osu_ap: false,
        requesting_package_name: None,
        fqdn: None,
        provider_friendly_name: None,
        wifi_standard: 0,
        max_supported_tx_link_speed: LINK_SPEED_UNKNOWN,
        max_supported_rx_link_speed: LINK_SPEED_UNKNOWN,
        passpoint_unique_id: None,
        subscription_id: INVALID_SUBSCRIPTION_ID,
        information_elements_empty: false,
        is_primary: IS_PRIMARY_FALSE,
        security_type: -1,
        restricted: false,
        network_key: None,
        ap_mlo_link_id: INVALID_MLO_LINK_ID,
        ap_tid_to_link_mapping_negotiation_supported: false,
    }
}

/// The primary connection's WifiInfo for `network` (None = disconnected), copied with the redactions getConnectionInfo applies (WifiInfo(source, redactions), :586-658):
/// location always (which also clears the MAC, so LOCAL_MAC_ADDRESS never keeps it); network settings unless `keep_settings`.
fn connection_info(network: Option<&DefaultNetwork>, keep_settings: bool) -> WifiInfo {
    let mut info = reset_info();
    if let Some(n) = network {
        info.supplicant_state = "COMPLETED".to_owned();
        info.rssi = MAX_RSSI;
        info.metered_hint = n.metered;
        info.is_primary = IS_PRIMARY_TRUE;
    }
    // REDACT_FOR_ACCESS_FINE_LOCATION
    info.bssid = Some(DEFAULT_MAC_ADDRESS.to_owned());
    info.ssid = None;
    info.network_id = INVALID_NETWORK_ID;
    info.fqdn = None;
    info.provider_friendly_name = None;
    info.passpoint_unique_id = None;
    info.network_key = None;
    info.information_elements_empty = false;
    info.mac_address = Some(DEFAULT_MAC_ADDRESS.to_owned());
    if !keep_settings {
        info.requesting_package_name = None;
        info.is_primary = IS_PRIMARY_NO_PERMISSION;
    }
    info
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A death link on a holder's binder, held with the proxy (libbinder unlinks every recipient when a proxy's last strong reference drops).
struct Death {
    _recipient: DeathRecipient,
    _client: SpIBinder,
}

/// WifiMulticastLockManager.Multicaster.
struct Multicaster {
    uid: u32,
    binder: SpIBinder,
    tag: Option<String>,
    _death: Option<Death>,
}

/// WifiLockManager.WifiLock (the fields kept).
struct WifiLock {
    binder: SpIBinder,
    _death: Option<Death>,
}

/// The lock lists, shared with the death recipients.
#[derive(Default)]
struct Locks {
    multicasters: Mutex<Vec<Multicaster>>,
    wifi_locks: Mutex<Vec<WifiLock>>,
}

/// Links `on_death` to `client`'s death. None for a local binder (it cannot die apart from us); Err when it is already dead.
fn link_death(
    client: &SpIBinder,
    on_death: impl Fn() + Send + Sync + 'static,
) -> Result<Option<Death>, ()> {
    if !client.is_remote() {
        return Ok(None);
    }
    let mut client = client.clone();
    let mut recipient = DeathRecipient::new(on_death);
    client.link_to_death(&mut recipient).map_err(|_| ())?;
    Ok(Some(Death {
        _recipient: recipient,
        _client: client,
    }))
}

struct WifiService {
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    network: NetworkView,
    locks: Arc<Locks>,
}

impl WifiService {
    fn holds(&self, uid: u32, permissions: &[&str]) -> bool {
        self.permissions.holds(uid, permissions, true)
    }

    /// Context.enforceCallingOrSelfPermission: SecurityException.
    fn enforce(&self, method: &str, permission: &str) -> binder::Result<u32> {
        let uid = ThreadState::get_calling_uid();
        if self.holds(uid, &[permission]) {
            return Ok(uid);
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission}")),
        ))
    }

    /// enforceChangePermission: checkPackage, then NETWORK_SETTINGS or CHANGE_WIFI_STATE.
    fn enforce_change(&self, method: &str, package: Option<&str>) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        self.packages.snapshot().check_package(uid, package)?;
        if self.holds(uid, &NETWORK_SETTINGS[..1]) {
            return Ok(());
        }
        self.enforce(method, CHANGE_WIFI_STATE).map(|_| ())
    }
}

fn null_pointer(msg: &str) -> Status {
    Status::new_exception_str(ExceptionCode::NULL_POINTER, Some(msg.to_owned()))
}

impl Interface for WifiService {}

impl IWifiManager for WifiService {
    /// getWifiEnabledState: the radio is always on.
    fn r#getWifiEnabledState(&self) -> binder::Result<i32> {
        self.enforce("getWifiEnabledState", ACCESS_WIFI_STATE)?;
        Ok(WIFI_STATE_ENABLED)
    }

    /// getConnectionInfo (WifiServiceImpl.java :4973): the primary connection, redacted for the caller (module doc).
    fn r#getConnectionInfo(
        &self,
        calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
    ) -> binder::Result<Option<WifiInfo>> {
        let uid = self.enforce("getConnectionInfo", ACCESS_WIFI_STATE)?;
        self.packages
            .snapshot()
            .check_package(uid, calling_package)?;
        Ok(Some(connection_info(
            self.network.current().as_ref(),
            self.holds(uid, &NETWORK_SETTINGS),
        )))
    }

    /// getScanResults (:5057): enforceCanAccessScanResults fails (location off) -> null.
    fn r#getScanResults(
        &self,
        _calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
    ) -> binder::Result<Option<ParceledListSlice>> {
        self.enforce("getScanResults", ACCESS_WIFI_STATE)?;
        Ok(None)
    }

    /// startScan (:1176): the change check, then the scan-results check fails -> false.
    fn r#startScan(
        &self,
        package_name: Option<&str>,
        _feature_id: Option<&str>,
    ) -> binder::Result<bool> {
        self.enforce_change("startScan", package_name)?;
        Ok(false)
    }

    /// setWifiEnabled (:1569): the change check, then false (module doc).
    fn r#setWifiEnabled(&self, package_name: Option<&str>, _enable: bool) -> binder::Result<bool> {
        self.enforce_change("setWifiEnabled", package_name)?;
        atl_diag::answered("IWifiManager", "setWifiEnabled refused (host radio)");
        Ok(false)
    }

    /// isMulticastEnabled: any multicast lock held.
    fn r#isMulticastEnabled(&self) -> binder::Result<bool> {
        self.enforce("isMulticastEnabled", ACCESS_WIFI_STATE)?;
        Ok(!locked(&self.locks.multicasters).is_empty())
    }

    /// acquireMulticastLock -> WifiMulticastLockManager.acquireLock: one more entry, linked to the holder's death.
    fn r#acquireMulticastLock(
        &self,
        binder: Option<&SpIBinder>,
        lock_tag: Option<&str>,
        _attribution_tag: Option<&str>,
        _package_name: Option<&str>,
    ) -> binder::Result<()> {
        let uid = self.enforce("acquireMulticastLock", CHANGE_WIFI_MULTICAST_STATE)?;
        let binder = binder.ok_or_else(|| null_pointer("acquireMulticastLock: null binder"))?;
        let weak: Weak<Locks> = Arc::downgrade(&self.locks);
        let dead = binder.clone();
        // Multicaster.binderDied: releases this holder's entry
        let death = link_death(binder, move || {
            if let Some(locks) = weak.upgrade() {
                let mut m = locked(&locks.multicasters);
                if let Some(i) = m.iter().position(|e| e.binder == dead) {
                    m.remove(i);
                }
            }
        });
        let Ok(death) = death else {
            return Ok(());
        };
        locked(&self.locks.multicasters).push(Multicaster {
            uid,
            binder: binder.clone(),
            tag: lock_tag.map(str::to_owned),
            _death: death,
        });
        Ok(())
    }

    /// releaseMulticastLock -> releaseLock: the newest entry of this uid, tag and binder.
    fn r#releaseMulticastLock(
        &self,
        binder: Option<&SpIBinder>,
        lock_tag: Option<&str>,
    ) -> binder::Result<()> {
        let uid = self.enforce("releaseMulticastLock", CHANGE_WIFI_MULTICAST_STATE)?;
        let mut m = locked(&self.locks.multicasters);
        if let Some(i) = m.iter().rposition(|e| {
            e.uid == uid && e.tag.as_deref() == lock_tag && Some(&e.binder) == binder
        }) {
            m.remove(i);
        }
        Ok(())
    }

    /// acquireWifiLock (:6108) -> WifiLockManager.addLock: false when the binder already holds one.
    fn r#acquireWifiLock(
        &self,
        binder: Option<&SpIBinder>,
        lock_mode: i32,
        _tag: Option<&str>,
        _ws: Option<&WorkSource>,
        package_name: Option<&str>,
        _extras: Option<&Bundle>,
    ) -> binder::Result<bool> {
        if package_name.is_none() {
            return Err(null_pointer("Package name should not be null"));
        }
        self.enforce("acquireWifiLock", WAKE_LOCK)?;
        if !WIFI_MODES.contains(&lock_mode) {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("lockMode ={lock_mode}")),
            ));
        }
        let binder = binder.ok_or_else(|| null_pointer("acquireWifiLock: null binder"))?;
        let mut held = locked(&self.locks.wifi_locks);
        if held.iter().any(|l| &l.binder == binder) {
            return Ok(false);
        }
        let weak: Weak<Locks> = Arc::downgrade(&self.locks);
        let dead = binder.clone();
        // WifiLock.binderDied: releases it
        let Ok(death) = link_death(binder, move || {
            if let Some(locks) = weak.upgrade() {
                locked(&locks.wifi_locks).retain(|l| l.binder != dead);
            }
        }) else {
            return Ok(false);
        };
        held.push(WifiLock {
            binder: binder.clone(),
            _death: death,
        });
        Ok(true)
    }

    /// releaseWifiLock -> releaseLock: false when the binder holds none.
    fn r#releaseWifiLock(&self, binder: Option<&SpIBinder>) -> binder::Result<bool> {
        self.enforce("releaseWifiLock", WAKE_LOCK)?;
        let mut held = locked(&self.locks.wifi_locks);
        let Some(i) = held.iter().position(|l| Some(&l.binder) == binder) else {
            return Ok(false);
        };
        held.remove(i);
        Ok(true)
    }
}

/// The service's binder, registered as `wifi` on a device with FEATURE_WIFI; `network` is the connectivity service's agent.
pub fn new_binder(
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    network: NetworkView,
) -> SpIBinder {
    BnWifiManager::new_binder(
        WifiService {
            permissions,
            packages,
            network,
            locks: Arc::new(Locks::default()),
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_platform_host::Connectivity;

    fn wired(metered: bool) -> DefaultNetwork {
        DefaultNetwork {
            interface: "eth0".to_owned(),
            hw_address: Some("aa:bb:cc:dd:ee:ff".to_owned()),
            mtu: Some(1500),
            gateways: Vec::new(),
            dns: Vec::new(),
            search: None,
            connectivity: Connectivity::Full,
            metered,
            proxy: None,
        }
    }

    /// An app's view of a connected host: COMPLETED, full signal, unknown rate and band, every identity redacted (WifiInfo copy constructor with all three redactions).
    #[test]
    fn a_connected_host_is_a_redacted_wifi_connection() {
        let info = connection_info(Some(&wired(true)), false);
        assert_eq!(info.supplicant_state, "COMPLETED");
        assert_eq!(info.rssi, -55);
        assert_eq!((info.link_speed, info.frequency), (-1, -1));
        assert!(info.metered_hint);
        assert_eq!(info.ssid, None);
        assert_eq!(info.bssid.as_deref(), Some("02:00:00:00:00:00"));
        assert_eq!(info.mac_address.as_deref(), Some("02:00:00:00:00:00"));
        assert_eq!(info.network_id, -1);
        assert_eq!(info.is_primary, -1);
        // a NETWORK_SETTINGS holder sees the primary flag
        assert_eq!(connection_info(Some(&wired(false)), true).is_primary, 1);
    }

    /// No default network: reset()'s values (DISCONNECTED, INVALID_RSSI), still redacted.
    #[test]
    fn no_host_network_is_disconnected() {
        let info = connection_info(None, false);
        assert_eq!(info.supplicant_state, "DISCONNECTED");
        assert_eq!(info.rssi, -127);
        assert_eq!(info.bssid.as_deref(), Some("02:00:00:00:00:00"));
        assert_eq!(info.is_primary, -1);
    }
}
