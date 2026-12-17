// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.net.wifi.WifiInfo (packages/modules/Wifi framework WifiInfo.java writeToParcel / CREATOR), field for field. writeByte is a 4-byte int on the wire; WifiSsid is its byte array
//! (WifiSsid.writeToParcel); SupplicantState goes by enum name. Not modelled, refused when non-empty: information elements (null or empty only), the AP MLD address (null only),
//! affiliated MLO links and vendor data (empty only, never null: the constructor, reset and the copy constructor set empty lists).

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, PartialEq)]
pub struct WifiInfo {
    pub network_id: i32,
    pub rssi: i32,
    pub link_speed: i32,
    pub tx_link_speed: i32,
    pub rx_link_speed: i32,
    pub frequency: i32,
    /// InetAddress.getAddress(); None = no address.
    pub ip_address: Option<Vec<u8>>,
    /// WifiSsid's bytes; None = no WifiSsid (getSSID answers WifiManager.UNKNOWN_SSID).
    pub ssid: Option<Vec<u8>>,
    pub bssid: Option<String>,
    pub mac_address: Option<String>,
    pub metered_hint: bool,
    pub ephemeral: bool,
    pub trusted: bool,
    pub oem_paid: bool,
    pub oem_private: bool,
    pub carrier_merged: bool,
    pub score: i32,
    pub is_usable: bool,
    pub tx_success: i64,
    pub successful_tx_packets_per_second: f64,
    pub tx_retries: i64,
    pub tx_retried_tx_packets_per_second: f64,
    pub tx_bad: i64,
    pub lost_tx_packets_per_second: f64,
    pub rx_success: i64,
    pub successful_rx_packets_per_second: f64,
    /// SupplicantState's name (`COMPLETED`, `DISCONNECTED`, ...).
    pub supplicant_state: String,
    pub osu_ap: bool,
    pub requesting_package_name: Option<String>,
    pub fqdn: Option<String>,
    pub provider_friendly_name: Option<String>,
    pub wifi_standard: i32,
    pub max_supported_tx_link_speed: i32,
    pub max_supported_rx_link_speed: i32,
    pub passpoint_unique_id: Option<String>,
    pub subscription_id: i32,
    /// mInformationElements: false = null, true = an empty list.
    pub information_elements_empty: bool,
    /// IS_PRIMARY_NO_PERMISSION / _FALSE / _TRUE (-1 / 0 / 1); written from S on.
    pub is_primary: i32,
    pub security_type: i32,
    pub restricted: bool,
    pub network_key: Option<String>,
    pub ap_mlo_link_id: i32,
    pub ap_tid_to_link_mapping_negotiation_supported: bool,
}

impl Part for WifiInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.network_id)?;
        w_i32(p, self.rssi)?;
        w_i32(p, self.link_speed)?;
        w_i32(p, self.tx_link_speed)?;
        w_i32(p, self.rx_link_speed)?;
        w_i32(p, self.frequency)?;
        w_present(p, self.ip_address.is_some())?;
        if let Some(a) = &self.ip_address {
            w_bytes(p, Some(a))?;
        }
        w_present(p, self.ssid.is_some())?;
        if let Some(s) = &self.ssid {
            w_bytes(p, Some(s))?;
        }
        w_str16(p, &self.bssid)?;
        w_str16(p, &self.mac_address)?;
        w_bool(p, self.metered_hint)?;
        w_bool(p, self.ephemeral)?;
        w_bool(p, self.trusted)?;
        w_bool(p, self.oem_paid)?;
        w_bool(p, self.oem_private)?;
        w_bool(p, self.carrier_merged)?;
        w_i32(p, self.score)?;
        w_bool(p, self.is_usable)?;
        w_i64(p, self.tx_success)?;
        w_f64(p, self.successful_tx_packets_per_second)?;
        w_i64(p, self.tx_retries)?;
        w_f64(p, self.tx_retried_tx_packets_per_second)?;
        w_i64(p, self.tx_bad)?;
        w_f64(p, self.lost_tx_packets_per_second)?;
        w_i64(p, self.rx_success)?;
        w_f64(p, self.successful_rx_packets_per_second)?;
        w_str16(p, &Some(self.supplicant_state.clone()))?;
        w_bool(p, self.osu_ap)?;
        w_str16(p, &self.requesting_package_name)?;
        w_str16(p, &self.fqdn)?;
        w_str16(p, &self.provider_friendly_name)?;
        w_i32(p, self.wifi_standard)?;
        w_i32(p, self.max_supported_tx_link_speed)?;
        w_i32(p, self.max_supported_rx_link_speed)?;
        w_str16(p, &self.passpoint_unique_id)?;
        w_i32(p, self.subscription_id)?;
        w_i32(
            p,
            if self.information_elements_empty {
                0
            } else {
                -1
            },
        )?;
        w_i32(p, self.is_primary)?;
        w_i32(p, self.security_type)?;
        w_bool(p, self.restricted)?;
        w_str16(p, &self.network_key)?;
        // writeParcelable(null MacAddress): the null class name alone
        w_class(p, None)?;
        w_i32(p, self.ap_mlo_link_id)?;
        // writeTypedList(empty affiliated MLO links), writeList(empty vendor data): the count 0
        w_i32(p, 0)?;
        w_bool(p, self.ap_tid_to_link_mapping_negotiation_supported)?;
        w_i32(p, 0)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let network_id = r_i32(p)?;
        let rssi = r_i32(p)?;
        let link_speed = r_i32(p)?;
        let tx_link_speed = r_i32(p)?;
        let rx_link_speed = r_i32(p)?;
        let frequency = r_i32(p)?;
        // CREATOR: `readByte() == 1`, then createByteArray
        let ip_address = if r_i32(p)? == 1 { r_bytes(p)? } else { None };
        let ssid = if r_i32(p)? == 1 {
            let Some(bytes) = r_bytes(p)? else {
                return Err(crate::refuse("android.net.wifi.WifiSsid (null bytes)"));
            };
            Some(bytes)
        } else {
            None
        };
        let bssid = r_str16(p)?;
        let mac_address = r_str16(p)?;
        let metered_hint = r_bool(p)?;
        let ephemeral = r_bool(p)?;
        let trusted = r_bool(p)?;
        let oem_paid = r_bool(p)?;
        let oem_private = r_bool(p)?;
        let carrier_merged = r_bool(p)?;
        let score = r_i32(p)?;
        let is_usable = r_bool(p)?;
        let tx_success = r_i64(p)?;
        let successful_tx_packets_per_second = r_f64(p)?;
        let tx_retries = r_i64(p)?;
        let tx_retried_tx_packets_per_second = r_f64(p)?;
        let tx_bad = r_i64(p)?;
        let lost_tx_packets_per_second = r_f64(p)?;
        let rx_success = r_i64(p)?;
        let successful_rx_packets_per_second = r_f64(p)?;
        // SupplicantState.valueOf(null) throws: the writer never sends one
        let Some(supplicant_state) = r_str16(p)? else {
            return Err(crate::refuse(
                "android.net.wifi.WifiInfo (null SupplicantState)",
            ));
        };
        let osu_ap = r_bool(p)?;
        let requesting_package_name = r_str16(p)?;
        let fqdn = r_str16(p)?;
        let provider_friendly_name = r_str16(p)?;
        let wifi_standard = r_i32(p)?;
        let max_supported_tx_link_speed = r_i32(p)?;
        let max_supported_rx_link_speed = r_i32(p)?;
        let passpoint_unique_id = r_str16(p)?;
        let subscription_id = r_i32(p)?;
        let information_elements_empty =
            r_absent_array(p, "android.net.wifi.ScanResult$InformationElement")? == 0;
        let is_primary = r_i32(p)?;
        let security_type = r_i32(p)?;
        let restricted = r_bool(p)?;
        let network_key = r_str16(p)?;
        if r_class(p, "android.net.MacAddress", "android.net.MacAddress")?.is_some() {
            return Err(crate::refuse("android.net.MacAddress"));
        }
        let ap_mlo_link_id = r_i32(p)?;
        if r_i32(p)? != 0 {
            return Err(crate::refuse("android.net.wifi.MloLink"));
        }
        let ap_tid_to_link_mapping_negotiation_supported = r_bool(p)?;
        if r_i32(p)? != 0 {
            return Err(crate::refuse("android.net.wifi.OuiKeyedData"));
        }
        Ok(WifiInfo {
            network_id,
            rssi,
            link_speed,
            tx_link_speed,
            rx_link_speed,
            frequency,
            ip_address,
            ssid,
            bssid,
            mac_address,
            metered_hint,
            ephemeral,
            trusted,
            oem_paid,
            oem_private,
            carrier_merged,
            score,
            is_usable,
            tx_success,
            successful_tx_packets_per_second,
            tx_retries,
            tx_retried_tx_packets_per_second,
            tx_bad,
            lost_tx_packets_per_second,
            rx_success,
            successful_rx_packets_per_second,
            supplicant_state,
            osu_ap,
            requesting_package_name,
            fqdn,
            provider_friendly_name,
            wifi_standard,
            max_supported_tx_link_speed,
            max_supported_rx_link_speed,
            passpoint_unique_id,
            subscription_id,
            information_elements_empty,
            is_primary,
            security_type,
            restricted,
            network_key,
            ap_mlo_link_id,
            ap_tid_to_link_mapping_negotiation_supported,
        })
    }
}

crate::codec!(WifiInfo);
