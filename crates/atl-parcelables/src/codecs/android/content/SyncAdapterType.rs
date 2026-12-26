// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.SyncAdapterType (SyncAdapterType.java writeToParcel / SyncAdapterType(Parcel)): the elements of IContentService.getSyncAdapterTypes' reply, and what the installer writes per `<sync-adapter>`.
//! Every field is modelled. A key (isKey, newKey) is not parcelable in AOSP and does not exist here.

use crate::parcel::*;
use crate::parts::*;

/// Field order: authority, accountType (String16), userVisible, supportsUploading, isAlwaysSyncable, allowParallelSyncs (int 0/1), settingsActivity, packageName (String16, nullable).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncAdapterType {
    pub authority: Option<String>,
    pub account_type: Option<String>,
    pub user_visible: bool,
    pub supports_uploading: bool,
    pub is_always_syncable: bool,
    pub allow_parallel_syncs: bool,
    pub settings_activity: Option<String>,
    pub package_name: Option<String>,
}

impl Part for SyncAdapterType {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.authority)?;
        w_str16(p, &self.account_type)?;
        w_bool(p, self.user_visible)?;
        w_bool(p, self.supports_uploading)?;
        w_bool(p, self.is_always_syncable)?;
        w_bool(p, self.allow_parallel_syncs)?;
        w_str16(p, &self.settings_activity)?;
        w_str16(p, &self.package_name)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Self {
            authority: r_str16(p)?,
            account_type: r_str16(p)?,
            user_visible: r_bool(p)?,
            supports_uploading: r_bool(p)?,
            is_always_syncable: r_bool(p)?,
            allow_parallel_syncs: r_bool(p)?,
            settings_activity: r_str16(p)?,
            package_name: r_str16(p)?,
        })
    }
}

crate::codec!(SyncAdapterType);
