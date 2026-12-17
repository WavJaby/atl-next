// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.usage.StorageStats (StorageStats.java writeToParcel / StorageStats(Parcel)): the reply of IStorageStatsManager's package, uid and user queries.
//! Wire: String8 package (null for a uid or user query), user, uid, then ten longs: code, data, cache, dexopt, reference profile, current profile, apk, lib, dm, external cache.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StorageStats {
    pub package_name: Option<String>,
    pub user_handle: i32,
    pub uid: i32,
    pub code_bytes: i64,
    pub data_bytes: i64,
    pub cache_bytes: i64,
    pub dexopt_bytes: i64,
    pub ref_prof_bytes: i64,
    pub cur_prof_bytes: i64,
    pub apk_bytes: i64,
    pub lib_bytes: i64,
    pub dm_bytes: i64,
    pub external_cache_bytes: i64,
}

impl Part for StorageStats {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str8(p, &self.package_name)?;
        w_i32(p, self.user_handle)?;
        w_i32(p, self.uid)?;
        for bytes in [
            self.code_bytes,
            self.data_bytes,
            self.cache_bytes,
            self.dexopt_bytes,
            self.ref_prof_bytes,
            self.cur_prof_bytes,
            self.apk_bytes,
            self.lib_bytes,
            self.dm_bytes,
            self.external_cache_bytes,
        ] {
            w_i64(p, bytes)?;
        }
        Ok(())
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(StorageStats {
            package_name: r_str8(p)?,
            user_handle: r_i32(p)?,
            uid: r_i32(p)?,
            code_bytes: r_i64(p)?,
            data_bytes: r_i64(p)?,
            cache_bytes: r_i64(p)?,
            dexopt_bytes: r_i64(p)?,
            ref_prof_bytes: r_i64(p)?,
            cur_prof_bytes: r_i64(p)?,
            apk_bytes: r_i64(p)?,
            lib_bytes: r_i64(p)?,
            dm_bytes: r_i64(p)?,
            external_cache_bytes: r_i64(p)?,
        })
    }
}

crate::codec!(StorageStats);
