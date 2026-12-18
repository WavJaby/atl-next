// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.storage.VolumeInfo (os/storage/VolumeInfo.java writeToParcel, VolumeInfo(Parcel)), field for field: what IStorageManager.getVolumes returns.
//! `disk` (a DiskInfo behind a presence flag) is not modelled: refused on read and unrepresentable on write.

use crate::parcel::*;
use crate::parts::*;

/// android.os.storage.VolumeInfo without a disk.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VolumeInfo {
    pub id: Option<String>,
    /// VolumeInfo.TYPE_*
    pub r#type: i32,
    pub part_guid: Option<String>,
    /// VolumeInfo.MOUNT_FLAG_*
    pub mount_flags: i32,
    pub mount_user_id: i32,
    /// VolumeInfo.STATE_*
    pub state: i32,
    pub fs_type: Option<String>,
    pub fs_uuid: Option<String>,
    pub fs_label: Option<String>,
    pub path: Option<String>,
    pub internal_path: Option<String>,
}

impl Part for VolumeInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.id)?;
        w_i32(p, self.r#type)?;
        w_bool(p, false)?;
        w_str8(p, &self.part_guid)?;
        w_i32(p, self.mount_flags)?;
        w_i32(p, self.mount_user_id)?;
        w_i32(p, self.state)?;
        w_str8(p, &self.fs_type)?;
        w_str8(p, &self.fs_uuid)?;
        w_str8(p, &self.fs_label)?;
        w_str8(p, &self.path)?;
        w_str8(p, &self.internal_path)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let id = r_str8(p)?;
        let r#type = r_i32(p)?;
        if r_bool(p)? {
            return Err(crate::refuse(
                "android.os.storage.VolumeInfo.disk: DiskInfo (not modelled)",
            ));
        }
        Ok(VolumeInfo {
            id,
            r#type,
            part_guid: r_str8(p)?,
            mount_flags: r_i32(p)?,
            mount_user_id: r_i32(p)?,
            state: r_i32(p)?,
            fs_type: r_str8(p)?,
            fs_uuid: r_str8(p)?,
            fs_label: r_str8(p)?,
            path: r_str8(p)?,
            internal_path: r_str8(p)?,
        })
    }
}

crate::codec!(VolumeInfo);
