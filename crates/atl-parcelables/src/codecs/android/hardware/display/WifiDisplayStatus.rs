// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.hardware.display.WifiDisplayStatus (frameworks/base/core/java/android/hardware/display/WifiDisplayStatus.java writeToParcel / CREATOR), the record
//! IDisplayManager.getWifiDisplayStatus returns: int featureState, int scanState, int activeDisplayState, activeDisplay (int presence flag, then WifiDisplay),
//! WifiDisplay[] (int count, then each record), then WifiDisplaySessionInfo.writeToParcel (int client, int sessionId, writeString group, passphrase, IP).
//! Only the status without wifi displays is modelled: a present activeDisplay or a non-empty displays array is refused (no WifiDisplay codec).

use crate::parcel::*;
use crate::parts::Part;
use crate::refuse;

/// WifiDisplaySessionInfo's fields; Default = its no-argument constructor `(true, 0, "", "", "")`.
#[derive(Debug, Clone, PartialEq)]
pub struct WifiDisplaySessionInfo {
    pub client: bool,
    pub session_id: i32,
    pub group_id: Option<String>,
    pub passphrase: Option<String>,
    pub ip: Option<String>,
}

impl Default for WifiDisplaySessionInfo {
    fn default() -> Self {
        Self {
            client: true,
            session_id: 0,
            group_id: Some(String::new()),
            passphrase: Some(String::new()),
            ip: Some(String::new()),
        }
    }
}

/// WifiDisplayStatus without displays; Default = `new WifiDisplayStatus()`: FEATURE_STATE_UNAVAILABLE, SCAN_STATE_NOT_SCANNING, DISPLAY_STATE_NOT_CONNECTED (all 0),
/// no active display, WifiDisplay.EMPTY_ARRAY, a default session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WifiDisplayStatus {
    pub feature_state: i32,
    pub scan_state: i32,
    pub active_display_state: i32,
    pub session: WifiDisplaySessionInfo,
}

impl Part for WifiDisplayStatus {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.feature_state)?;
        w_i32(p, self.scan_state)?;
        w_i32(p, self.active_display_state)?;
        w_present(p, false)?; // activeDisplay
        w_i32(p, 0)?; // displays.length
        let s = &self.session;
        w_i32(p, i32::from(s.client))?;
        w_i32(p, s.session_id)?;
        w_str16(p, &s.group_id)?;
        w_str16(p, &s.passphrase)?;
        w_str16(p, &s.ip)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let feature_state = r_i32(p)?;
        let scan_state = r_i32(p)?;
        let active_display_state = r_i32(p)?;
        r_absent(
            p,
            "android.hardware.display.WifiDisplayStatus.activeDisplay",
        )?;
        // CREATOR: newArray(readInt()), so a negative count throws in Java; only 0 is modelled
        if r_i32(p)? != 0 {
            return Err(refuse(
                "android.hardware.display.WifiDisplayStatus.displays",
            ));
        }
        let session = WifiDisplaySessionInfo {
            client: r_i32(p)? != 0,
            session_id: r_i32(p)?,
            group_id: r_str16(p)?,
            passphrase: r_str16(p)?,
            ip: r_str16(p)?,
        };
        Ok(Self {
            feature_state,
            scan_state,
            active_display_state,
            session,
        })
    }
}

crate::codec!(WifiDisplayStatus);
