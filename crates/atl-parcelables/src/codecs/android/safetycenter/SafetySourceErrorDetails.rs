// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.safetycenter.SafetySourceErrorDetails (framework-s/java/android/safetycenter/SafetySourceErrorDetails.java writeToParcel): its SafetyEvent as a typed object.

use super::SafetyEvent::SafetyEvent;
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SafetySourceErrorDetails {
    pub safety_event: Option<SafetyEvent>,
}

impl Part for SafetySourceErrorDetails {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed(p, &self.safety_event)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(SafetySourceErrorDetails {
            safety_event: r_typed(p)?,
        })
    }
}

crate::codec!(SafetySourceErrorDetails);
