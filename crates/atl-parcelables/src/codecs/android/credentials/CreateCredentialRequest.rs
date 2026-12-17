// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.credentials.CreateCredentialRequest (core/java/android/credentials/CreateCredentialRequest.java writeToParcel / CreateCredentialRequest(Parcel)): type String8, two Bundles, two booleans, the origin String8.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct CreateCredentialRequest {
    pub credential_type: Option<String>,
    pub credential_data: Option<Bundle>,
    pub candidate_query_data: Option<Bundle>,
    pub system_provider_required: bool,
    pub always_send_app_info_to_provider: bool,
    pub origin: Option<String>,
}

impl Part for CreateCredentialRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.credential_type)?;
        w_bundle(p, &self.credential_data)?;
        w_bundle(p, &self.candidate_query_data)?;
        w_bool(p, self.system_provider_required)?;
        w_bool(p, self.always_send_app_info_to_provider)?;
        w_str8(p, &self.origin)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(CreateCredentialRequest {
            credential_type: r_str8(p)?,
            credential_data: r_bundle(p)?,
            candidate_query_data: r_bundle(p)?,
            system_provider_required: r_bool(p)?,
            always_send_app_info_to_provider: r_bool(p)?,
            origin: r_str8(p)?,
        })
    }
}

crate::codec!(CreateCredentialRequest);
