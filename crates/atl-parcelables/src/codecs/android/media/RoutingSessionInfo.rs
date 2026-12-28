// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.RoutingSessionInfo (RoutingSessionInfo.java writeToParcel:428-446, RoutingSessionInfo(Parcel):149-174), field for field.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

/// UserHandle.USER_NULL: what a null UserHandle is written as (UserHandle.writeToParcel).
const USER_NULL: i32 = -10000;

type Strings = Option<Vec<Option<String>>>;

#[derive(Debug, Clone, Default)]
pub struct RoutingSessionInfo {
    pub original_id: Option<String>,
    pub name: Option<String>,
    pub owner_package: Option<String>,
    pub client_package: Option<String>,
    pub provider_id: Option<String>,
    /// route ids, provider id included
    pub selected_routes: Strings,
    pub selectable_routes: Strings,
    pub deselectable_routes: Strings,
    pub transferable_routes: Strings,
    pub volume_handling: i32,
    pub volume_max: i32,
    pub volume: i32,
    pub control_hints: Option<Bundle>,
    pub is_system_session: bool,
    pub transfer_reason: i32,
    pub transfer_initiator_user: Option<i32>,
    pub transfer_initiator_package: Option<String>,
}

impl Part for RoutingSessionInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.original_id)?;
        w_char_sequence(p, &self.name)?;
        w_str16(p, &self.owner_package)?;
        w_str16(p, &self.client_package)?;
        w_str16(p, &self.provider_id)?;
        w_str16_array(p, &self.selected_routes)?;
        w_str16_array(p, &self.selectable_routes)?;
        w_str16_array(p, &self.deselectable_routes)?;
        w_str16_array(p, &self.transferable_routes)?;
        w_i32(p, self.volume_handling)?;
        w_i32(p, self.volume_max)?;
        w_i32(p, self.volume)?;
        w_bundle(p, &self.control_hints)?;
        w_bool(p, self.is_system_session)?;
        w_i32(p, self.transfer_reason)?;
        w_i32(p, self.transfer_initiator_user.unwrap_or(USER_NULL))?;
        w_str16(p, &self.transfer_initiator_package)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(RoutingSessionInfo {
            original_id: r_str16(p)?,
            name: r_char_sequence(p)?,
            owner_package: r_str16(p)?,
            client_package: r_str16(p)?,
            provider_id: r_str16(p)?,
            selected_routes: r_str16_array(p)?,
            selectable_routes: r_str16_array(p)?,
            deselectable_routes: r_str16_array(p)?,
            transferable_routes: r_str16_array(p)?,
            volume_handling: r_i32(p)?,
            volume_max: r_i32(p)?,
            volume: r_i32(p)?,
            control_hints: r_bundle(p)?,
            is_system_session: r_bool(p)?,
            transfer_reason: r_i32(p)?,
            transfer_initiator_user: Some(r_i32(p)?).filter(|&u| u != USER_NULL),
            transfer_initiator_package: r_str16(p)?,
        })
    }
}

crate::codec!(RoutingSessionInfo);
