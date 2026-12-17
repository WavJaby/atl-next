// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.location.GnssCapabilities (frameworks/base/location/java/android/location/GnssCapabilities.java writeToParcel): flags and an empty signal-type list; this host has no GNSS manager.

use crate::parcel::*;
use crate::parts::*;
use crate::refuse;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GnssCapabilities {
    pub top_flags: i32,
    pub is_adr_capability_known: bool,
    pub measurement_corrections_flags: i32,
    pub power_flags: i32,
}

impl Part for GnssCapabilities {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.top_flags)?;
        w_bool(p, self.is_adr_capability_known)?;
        w_i32(p, self.measurement_corrections_flags)?;
        w_i32(p, self.power_flags)?;
        w_i32(p, 0)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let value = GnssCapabilities {
            top_flags: r_i32(p)?,
            is_adr_capability_known: r_bool(p)?,
            measurement_corrections_flags: r_i32(p)?,
            power_flags: r_i32(p)?,
        };
        if r_i32(p)? != 0 {
            return Err(refuse(
                "android.location.GnssCapabilities: non-empty signal types",
            ));
        }
        Ok(value)
    }
}

crate::codec!(GnssCapabilities);
