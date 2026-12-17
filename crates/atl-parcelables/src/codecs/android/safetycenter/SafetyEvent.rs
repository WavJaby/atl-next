// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.safetycenter.SafetyEvent (packages/modules/Permission framework-s/java/android/safetycenter/SafetyEvent.java writeToParcel): the type int, then three nullable Strings (refresh broadcast id, issue id, issue action id).

use crate::parcel::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SafetyEvent {
    pub event_type: i32,
    pub refresh_broadcast_id: Option<String>,
    pub safety_source_issue_id: Option<String>,
    pub safety_source_issue_action_id: Option<String>,
}

impl crate::parts::Part for SafetyEvent {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.event_type)?;
        w_str16(p, &self.refresh_broadcast_id)?;
        w_str16(p, &self.safety_source_issue_id)?;
        w_str16(p, &self.safety_source_issue_action_id)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(SafetyEvent {
            event_type: r_i32(p)?,
            refresh_broadcast_id: r_str16(p)?,
            safety_source_issue_id: r_str16(p)?,
            safety_source_issue_action_id: r_str16(p)?,
        })
    }
}

crate::codec!(SafetyEvent);
