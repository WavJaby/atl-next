// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.location.provider.ProviderProperties (frameworks/base/location/java/android/location/provider/ProviderProperties.java writeToParcel): seven booleans, power usage, accuracy.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderProperties {
    pub has_network_requirement: bool,
    pub has_satellite_requirement: bool,
    pub has_cell_requirement: bool,
    pub has_monetary_cost: bool,
    pub has_altitude_support: bool,
    pub has_speed_support: bool,
    pub has_bearing_support: bool,
    pub power_usage: i32,
    pub accuracy: i32,
}

impl Part for ProviderProperties {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bool(p, self.has_network_requirement)?;
        w_bool(p, self.has_satellite_requirement)?;
        w_bool(p, self.has_cell_requirement)?;
        w_bool(p, self.has_monetary_cost)?;
        w_bool(p, self.has_altitude_support)?;
        w_bool(p, self.has_speed_support)?;
        w_bool(p, self.has_bearing_support)?;
        w_i32(p, self.power_usage)?;
        w_i32(p, self.accuracy)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ProviderProperties {
            has_network_requirement: r_bool(p)?,
            has_satellite_requirement: r_bool(p)?,
            has_cell_requirement: r_bool(p)?,
            has_monetary_cost: r_bool(p)?,
            has_altitude_support: r_bool(p)?,
            has_speed_support: r_bool(p)?,
            has_bearing_support: r_bool(p)?,
            power_usage: r_i32(p)?,
            accuracy: r_i32(p)?,
        })
    }
}

crate::codec!(ProviderProperties);
