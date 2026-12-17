// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.net.NetworkTemplate (Connectivity framework-t/src/android/net/NetworkTemplate.java writeToParcel / NetworkTemplate(Parcel)): the match rule, subscriber ids, Wi-Fi network keys and the four filters.

use crate::parcel::*;
use crate::parts::Part;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkTemplate {
    pub match_rule: i32,
    pub subscriber_ids: Option<Vec<Option<String>>>,
    pub wifi_network_keys: Option<Vec<Option<String>>>,
    pub metered: i32,
    pub roaming: i32,
    pub default_network: i32,
    pub rat_type: i32,
    pub oem_managed: i32,
}

impl Part for NetworkTemplate {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.match_rule)?;
        w_str16_array(p, &self.subscriber_ids)?;
        w_str16_array(p, &self.wifi_network_keys)?;
        w_i32(p, self.metered)?;
        w_i32(p, self.roaming)?;
        w_i32(p, self.default_network)?;
        w_i32(p, self.rat_type)?;
        w_i32(p, self.oem_managed)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(NetworkTemplate {
            match_rule: r_i32(p)?,
            subscriber_ids: r_str16_array(p)?,
            wifi_network_keys: r_str16_array(p)?,
            metered: r_i32(p)?,
            roaming: r_i32(p)?,
            default_network: r_i32(p)?,
            rat_type: r_i32(p)?,
            oem_managed: r_i32(p)?,
        })
    }
}

crate::codec!(NetworkTemplate);
