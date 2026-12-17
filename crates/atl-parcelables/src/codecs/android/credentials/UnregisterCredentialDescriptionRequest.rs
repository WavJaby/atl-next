// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.credentials.UnregisterCredentialDescriptionRequest (core/java/android/credentials/UnregisterCredentialDescriptionRequest.java writeToParcel): the same wire as the register request.

use crate::codecs::android::credentials::RegisterCredentialDescriptionRequest::CredentialDescription;
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct UnregisterCredentialDescriptionRequest {
    pub descriptions: Option<Vec<Option<CredentialDescription>>>,
}

impl Part for UnregisterCredentialDescriptionRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed_list(p, &self.descriptions)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(UnregisterCredentialDescriptionRequest {
            descriptions: r_typed_list(p)?,
        })
    }
}

crate::codec!(UnregisterCredentialDescriptionRequest);
