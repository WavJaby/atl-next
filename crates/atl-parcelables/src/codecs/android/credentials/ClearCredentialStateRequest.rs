// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.credentials.ClearCredentialStateRequest (core/java/android/credentials/ClearCredentialStateRequest.java writeToParcel): the data Bundle.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct ClearCredentialStateRequest {
    pub data: Option<Bundle>,
}

impl Part for ClearCredentialStateRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bundle(p, &self.data)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ClearCredentialStateRequest { data: r_bundle(p)? })
    }
}

crate::codec!(ClearCredentialStateRequest);
