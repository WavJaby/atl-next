// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.credentials.PrepareGetCredentialResponseInternal (core/java/android/credentials/PrepareGetCredentialResponseInternal.java writeToParcel): a boolean, `writeArraySet` of the result types, two booleans, the PendingIntent as a typed object.
//! The one result-type set modelled is the empty one (count 0; the Java constructor makes a null set empty): what a service without a provider sends.

use crate::codecs::android::app::PendingIntent::PendingIntent;
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct PrepareGetCredentialResponseInternal {
    pub has_query_api_permission: bool,
    pub has_authentication_results: bool,
    pub has_remote_results: bool,
    pub pending_intent: Option<PendingIntent>,
}

impl Part for PrepareGetCredentialResponseInternal {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bool(p, self.has_query_api_permission)?;
        w_i32(p, 0)?;
        w_bool(p, self.has_authentication_results)?;
        w_bool(p, self.has_remote_results)?;
        w_typed(p, &self.pending_intent)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let has_query_api_permission = r_bool(p)?;
        if r_i32(p)? != 0 {
            return Err(crate::refuse(
                "android.credentials.PrepareGetCredentialResponseInternal.mCredentialResultTypes",
            ));
        }
        Ok(PrepareGetCredentialResponseInternal {
            has_query_api_permission,
            has_authentication_results: r_bool(p)?,
            has_remote_results: r_bool(p)?,
            pending_intent: r_typed(p)?,
        })
    }
}

crate::codec!(PrepareGetCredentialResponseInternal);
