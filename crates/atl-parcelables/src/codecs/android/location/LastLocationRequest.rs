// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.location.LastLocationRequest (frameworks/base/location/java/android/location/LastLocationRequest.java writeToParcel): three booleans.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastLocationRequest {
    pub hidden_from_app_ops: bool,
    pub adas_gnss_bypass: bool,
    pub location_settings_ignored: bool,
}

impl Part for LastLocationRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bool(p, self.hidden_from_app_ops)?;
        w_bool(p, self.adas_gnss_bypass)?;
        w_bool(p, self.location_settings_ignored)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(LastLocationRequest {
            hidden_from_app_ops: r_bool(p)?,
            adas_gnss_bypass: r_bool(p)?,
            location_settings_ignored: r_bool(p)?,
        })
    }
}

crate::codec!(LastLocationRequest);
