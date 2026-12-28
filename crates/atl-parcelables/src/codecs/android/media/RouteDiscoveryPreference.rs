// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.RouteDiscoveryPreference (RouteDiscoveryPreference.java writeToParcel:177-183, RouteDiscoveryPreference(Parcel):93-99).

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

type Strings = Option<Vec<Option<String>>>;

#[derive(Debug, Clone, Default)]
pub struct RouteDiscoveryPreference {
    pub preferred_features: Strings,
    pub package_order: Strings,
    pub allowed_packages: Strings,
    pub active_scan: bool,
    pub extras: Option<Bundle>,
}

impl Part for RouteDiscoveryPreference {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16_array(p, &self.preferred_features)?;
        w_str16_array(p, &self.package_order)?;
        w_str16_array(p, &self.allowed_packages)?;
        w_bool(p, self.active_scan)?;
        w_bundle(p, &self.extras)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(RouteDiscoveryPreference {
            preferred_features: r_str16_array(p)?,
            package_order: r_str16_array(p)?,
            allowed_packages: r_str16_array(p)?,
            active_scan: r_bool(p)?,
            extras: r_bundle(p)?,
        })
    }
}

crate::codec!(RouteDiscoveryPreference);
