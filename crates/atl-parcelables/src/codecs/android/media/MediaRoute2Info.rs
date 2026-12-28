// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.MediaRoute2Info (MediaRoute2Info.java writeToParcel:1171-1197, MediaRoute2Info(Parcel):673-702), field for field.
//! The icon (a Uri) is only ever null here: a route with one is refused on read.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

const URI: &str = "android.net.Uri";

pub type Strings = Option<Vec<Option<String>>>;

#[derive(Debug, Clone, Default)]
pub struct MediaRoute2Info {
    /// the provider-local id; MediaRoute2Info.getId() puts the provider id before it
    pub id: Option<String>,
    pub name: Option<String>,
    pub features: Strings,
    /// MediaRoute2Info.TYPE_*
    pub route_type: i32,
    /// FLAG_ROUTING_TYPE_*
    pub routing_types: i32,
    pub is_system: bool,
    pub description: Option<String>,
    pub connection_state: i32,
    pub client_package: Option<String>,
    pub provider_package: Option<String>,
    /// PLAYBACK_VOLUME_*
    pub volume_handling: i32,
    pub volume_max: i32,
    pub volume: i32,
    pub address: Option<String>,
    pub deduplication_ids: Strings,
    pub extras: Option<Bundle>,
    pub provider_id: Option<String>,
    pub visibility_restricted: bool,
    pub allowed_packages: Strings,
    pub required_permissions: Vec<Strings>,
    /// SUITABILITY_STATUS_*
    pub suitability: i32,
}

impl Part for MediaRoute2Info {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.id)?;
        w_char_sequence(p, &self.name)?;
        w_str16_array(p, &self.features)?;
        w_i32(p, self.route_type)?;
        w_i32(p, self.routing_types)?;
        w_bool(p, self.is_system)?;
        w_class(p, None)?;
        w_char_sequence(p, &self.description)?;
        w_i32(p, self.connection_state)?;
        w_str16(p, &self.client_package)?;
        w_str16(p, &self.provider_package)?;
        w_i32(p, self.volume_handling)?;
        w_i32(p, self.volume_max)?;
        w_i32(p, self.volume)?;
        w_str16(p, &self.address)?;
        w_str16_array(p, &self.deduplication_ids)?;
        w_bundle(p, &self.extras)?;
        w_str16(p, &self.provider_id)?;
        w_bool(p, self.visibility_restricted)?;
        w_str8_array(p, &self.allowed_packages)?;
        w_i32(p, len_i32(self.required_permissions.len())?)?;
        for set in &self.required_permissions {
            w_str8_array(p, set)?;
        }
        w_i32(p, self.suitability)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let id = r_str16(p)?;
        let name = r_char_sequence(p)?;
        let features = r_str16_array(p)?;
        let route_type = r_i32(p)?;
        let routing_types = r_i32(p)?;
        let is_system = r_bool(p)?;
        // no name matches: any non-null icon is refused
        r_class(p, "", URI)?;
        let description = r_char_sequence(p)?;
        let connection_state = r_i32(p)?;
        let client_package = r_str16(p)?;
        let provider_package = r_str16(p)?;
        let volume_handling = r_i32(p)?;
        let volume_max = r_i32(p)?;
        let volume = r_i32(p)?;
        let address = r_str16(p)?;
        let deduplication_ids = r_str16_array(p)?;
        let extras = r_bundle(p)?;
        let provider_id = r_str16(p)?;
        let visibility_restricted = r_bool(p)?;
        let allowed_packages = r_str8_array(p)?;
        // a hostile count fails at the first set read past the data, so nothing is sized from it
        let sets = r_i32(p)?;
        let mut required_permissions = Vec::new();
        for _ in 0..sets {
            required_permissions.push(r_str8_array(p)?);
        }
        Ok(MediaRoute2Info {
            id,
            name,
            features,
            route_type,
            routing_types,
            is_system,
            description,
            connection_state,
            client_package,
            provider_package,
            volume_handling,
            volume_max,
            volume,
            address,
            deduplication_ids,
            extras,
            provider_id,
            visibility_restricted,
            allowed_packages,
            required_permissions,
            suitability: r_i32(p)?,
        })
    }
}

crate::codec!(MediaRoute2Info);
