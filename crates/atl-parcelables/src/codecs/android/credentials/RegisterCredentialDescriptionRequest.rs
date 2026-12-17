// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.credentials.RegisterCredentialDescriptionRequest (core/java/android/credentials/RegisterCredentialDescriptionRequest.java writeToParcel): a typed list of CredentialDescriptions.
//! One CredentialDescription (CredentialDescription.java writeToParcel): type String8, the element keys as a String list, the CredentialEntries as a typed list. An entry carries a Slice, which has no codec: only a description without entries is read.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct RegisterCredentialDescriptionRequest {
    pub descriptions: Option<Vec<Option<CredentialDescription>>>,
}

#[derive(Debug, Clone, Default)]
pub struct CredentialDescription {
    pub credential_type: Option<String>,
    pub element_keys: Option<Vec<Option<String>>>,
}

impl Part for CredentialDescription {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.credential_type)?;
        w_str16_array(p, &self.element_keys)?;
        w_i32(p, 0)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let description = CredentialDescription {
            credential_type: r_str8(p)?,
            element_keys: r_str16_array(p)?,
        };
        if r_i32(p)? != 0 {
            return Err(crate::refuse(
                "android.credentials.CredentialDescription.mCredentialEntries",
            ));
        }
        Ok(description)
    }
}

impl Part for RegisterCredentialDescriptionRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed_list(p, &self.descriptions)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(RegisterCredentialDescriptionRequest {
            descriptions: r_typed_list(p)?,
        })
    }
}

crate::codec!(RegisterCredentialDescriptionRequest);
