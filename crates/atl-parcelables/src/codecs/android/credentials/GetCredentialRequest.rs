// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.credentials.GetCredentialRequest (core/java/android/credentials/GetCredentialRequest.java writeToParcel / GetCredentialRequest(Parcel)): the CredentialOptions as a typed list, the data Bundle, a boolean, the origin String8.
//! One CredentialOption (CredentialOption.java writeToParcel): type String8, two Bundles, a boolean, then `writeArraySet` of the allowed providers' ComponentNames:
//! the count (-1 = null) and per element writeValue: VAL_PARCELABLE, the value's byte length, then writeParcelable's class name String16 and ComponentName.writeToParcel.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

/// Parcel.VAL_PARCELABLE (Parcel.java).
const VAL_PARCELABLE: i32 = 4;
const COMPONENT_NAME: &str = "android.content.ComponentName";

#[derive(Debug, Clone, Default)]
pub struct GetCredentialRequest {
    pub options: Option<Vec<Option<CredentialOption>>>,
    pub data: Option<Bundle>,
    pub always_send_app_info_to_provider: bool,
    pub origin: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CredentialOption {
    pub credential_type: Option<String>,
    pub retrieval_data: Option<Bundle>,
    pub candidate_query_data: Option<Bundle>,
    pub system_provider_required: bool,
    pub allowed_providers: Option<Vec<ComponentName>>,
}

/// A String16's size in a Parcel: the length word, then the UTF-16 units and their terminator padded to 4.
fn str16_size(s: &str) -> usize {
    4 + ((s.encode_utf16().count() + 1) * 2).next_multiple_of(4)
}

fn w_provider(p: &mut In<'_>, c: &ComponentName) -> Result<()> {
    w_i32(p, VAL_PARCELABLE)?;
    let length = str16_size(COMPONENT_NAME) + str16_size(&c.package) + str16_size(&c.class);
    w_i32(p, len_i32(length)?)?;
    w_str16(p, &Some(COMPONENT_NAME.to_owned()))?;
    w_component(p, &Some(c.clone()))
}

fn r_provider(p: &In<'_>) -> Result<ComponentName> {
    let refused =
        || crate::refuse("android.credentials.CredentialOption.mAllowedProviders (element)");
    if r_i32(p)? != VAL_PARCELABLE {
        return Err(refused());
    }
    let _length = r_i32(p)?;
    if r_str16(p)?.as_deref() != Some(COMPONENT_NAME) {
        return Err(refused());
    }
    r_component(p)?.ok_or_else(refused)
}

impl Part for CredentialOption {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.credential_type)?;
        w_bundle(p, &self.retrieval_data)?;
        w_bundle(p, &self.candidate_query_data)?;
        w_bool(p, self.system_provider_required)?;
        match &self.allowed_providers {
            None => w_i32(p, -1),
            Some(providers) => {
                w_i32(p, len_i32(providers.len())?)?;
                providers.iter().try_for_each(|c| w_provider(p, c))
            }
        }
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(CredentialOption {
            credential_type: r_str8(p)?,
            retrieval_data: r_bundle(p)?,
            candidate_query_data: r_bundle(p)?,
            system_provider_required: r_bool(p)?,
            allowed_providers: {
                let count = r_i32(p)?;
                if count < 0 {
                    None
                } else {
                    Some((0..count).map(|_| r_provider(p)).collect::<Result<_>>()?)
                }
            },
        })
    }
}

impl Part for GetCredentialRequest {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed_list(p, &self.options)?;
        w_bundle(p, &self.data)?;
        w_bool(p, self.always_send_app_info_to_provider)?;
        w_str8(p, &self.origin)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(GetCredentialRequest {
            options: r_typed_list(p)?,
            data: r_bundle(p)?,
            always_send_app_info_to_provider: r_bool(p)?,
            origin: r_str8(p)?,
        })
    }
}

crate::codec!(GetCredentialRequest);
