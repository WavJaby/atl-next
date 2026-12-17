// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `storagestats` service (IStorageStatsManager) as StorageStatsService.java answers it; AOSP publishes it on every device, and StorageStatsManager is null without it.
//! Sizes are installd's manual (no quota) measure, taken by atld ([`DiskMeter`]); one filesystem, the data root's, is the internal volume, and no other volume UUID exists.
//! getTotalBytes' "block device" is that filesystem too (Linux's own rule, statvfs). Not implemented, so counted by the reply hook: external and crate queries, ART-managed stats, cache quotas, reserved blocks.
//! A missing package and an unknown volume are ParcelableException in AOSP; libbinder sends no parcelable payload, so each answers the nearest checked exception and is counted as a divergence.

use std::io;
use std::sync::Arc;

use atl_aidl::aidl::android::app::usage::IStorageStatsManager::{
    BnStorageStatsManager, IStorageStatsManager,
};
use atl_broker::control::{AppSizes, SizedPackage};
use atl_parcelables::android::app::usage::StorageStats;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::appops::AppOps;
use crate::install::is_system_copy;
use crate::packages::{PackageTable, Packages, Permissions};
use crate::process_control::DiskMeter;
use crate::usagestats::usage_stats_permitted;

const INTERFACE: &str = "IStorageStatsManager";
const INTERACT_ACROSS_USERS: &str = "android.permission.INTERACT_ACROSS_USERS";
/// The only user ATL runs.
const CURRENT_USER: i32 = 0;
/// DataUnit.GIGABYTES.
const GIGABYTE: u64 = 1_000_000_000;

struct StorageStatsService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
    meter: Arc<dyn DiskMeter>,
}

impl Interface for StorageStatsService {}

/// FileUtils.roundStorageSize: the next 1, 2, 4 .. 512 times a power of 1000.
fn round_storage_size(size: u64) -> u64 {
    let (mut val, mut pow) = (1u64, 1u64);
    while val.saturating_mul(pow) < size {
        val <<= 1;
        if val > 512 {
            val = 1;
            pow = pow.saturating_mul(1000);
        }
    }
    val.saturating_mul(pow)
}

/// getTotalBytes of the internal volume: the rounded size; above 512 GB only a rounding of at most 3 GB is taken.
fn total_bytes(size: u64) -> u64 {
    let rounded = round_storage_size(size);
    if rounded <= 512 * GIGABYTE || rounded - size <= 3 * GIGABYTE {
        rounded
    } else {
        size
    }
}

fn long(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// StorageStatsService.translate; `file_types`: the query computes apk, lib and dm (queryStatsForUid only).
fn translate(s: &AppSizes, file_types: bool) -> StorageStats {
    let file_types = file_types && atl_parcelables::aconfig::GET_APP_BYTES_BY_DATA_TYPE;
    let typed = |bytes| if file_types { long(bytes) } else { 0 };
    StorageStats {
        code_bytes: long(s.code.saturating_add(s.obb)),
        data_bytes: long(s.data.saturating_add(s.external_data)),
        cache_bytes: long(s.cache.saturating_add(s.external_cache)),
        external_cache_bytes: long(s.external_cache),
        apk_bytes: typed(s.apk),
        lib_bytes: typed(s.lib),
        dm_bytes: typed(s.dm),
        ..Default::default()
    }
}

/// An IOException AOSP sends as a ParcelableException.
fn io_failed(method: &str, message: String) -> Status {
    atl_diag::count(
        atl_diag::DIVERGENCE,
        &format!("{INTERFACE}.{method}"),
        Some("IOException as IllegalStateException"),
    );
    Status::new_exception_str(ExceptionCode::ILLEGAL_STATE, Some(message))
}

fn not_found(method: &str, package: &str) -> Status {
    atl_diag::count(
        atl_diag::DIVERGENCE,
        &format!("{INTERFACE}.{method}"),
        Some("NameNotFound as IllegalArgumentException"),
    );
    Status::new_exception_str(
        ExceptionCode::ILLEGAL_ARGUMENT,
        Some(format!("{package:?} not found")),
    )
}

fn security(message: String) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

fn measured<T>(method: &str, result: io::Result<T>) -> binder::Result<T> {
    result.map_err(|e| io_failed(method, e.to_string()))
}

/// The one volume: StorageManager.UUID_PRIVATE_INTERNAL is null.
fn internal(method: &str, volume_uuid: Option<&str>) -> binder::Result<()> {
    match volume_uuid {
        None => Ok(()),
        Some(uuid) => Err(io_failed(
            method,
            format!("Failed to find storage device for UUID {uuid}"),
        )),
    }
}

impl StorageStatsService {
    /// `userId != UserHandle.getCallingUserId()` needs INTERACT_ACROSS_USERS.
    fn check_user(&self, caller: u32, user: i32) -> binder::Result<()> {
        if u32::try_from(user).is_ok_and(|u| u == permission::user_id(caller))
            || self.permissions.check(caller, Some(INTERACT_ACROSS_USERS))
        {
            return Ok(());
        }
        Err(security(format!(
            "StorageStatsService: Neither user {caller} nor current process has {INTERACT_ACROSS_USERS}."
        )))
    }

    /// enforceStatsPermission: note GET_USAGE_STATS, PACKAGE_USAGE_STATS deciding MODE_DEFAULT.
    fn enforce_stats(&self, caller: u32, calling_package: Option<&str>) -> binder::Result<()> {
        let package = calling_package.unwrap_or_default();
        if usage_stats_permitted(&self.app_ops, &self.permissions, caller, package)? {
            return Ok(());
        }
        Err(security(format!(
            "Caller does not have android.permission.PACKAGE_USAGE_STATS; callingPackage={package}, callingUid={caller}"
        )))
    }

    /// The sizes of `names`, a system copy's code left out.
    fn measure(
        &self,
        method: &str,
        packages: &Packages,
        names: &[&str],
    ) -> binder::Result<AppSizes> {
        let sized = names
            .iter()
            .filter_map(|name| packages.by_name(name))
            .map(|p| SizedPackage {
                package: p.name().to_owned(),
                code: !is_system_copy(p.app().flags),
            })
            .collect();
        measured(method, self.meter.app_size(sized))
    }

    /// queryStatsForUid's body once the caller may read `uid`: every package of the uid the caller sees.
    fn uid_stats(
        &self,
        method: &str,
        packages: &Packages,
        caller: u32,
        uid: u32,
    ) -> binder::Result<StorageStats> {
        let user = permission::user_id(uid);
        let names = (user == 0)
            .then(|| packages.packages_for_uid(caller, uid))
            .flatten()
            .unwrap_or_default();
        let sizes = self.measure(method, packages, &names)?;
        Ok(StorageStats {
            user_handle: i32::try_from(user).unwrap_or(i32::MAX),
            uid: i32::try_from(uid).unwrap_or(i32::MAX),
            ..translate(&sizes, true)
        })
    }

    fn package_stats(
        &self,
        caller: u32,
        volume_uuid: Option<&str>,
        name: &str,
        user: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<StorageStats> {
        const METHOD: &str = "queryStatsForPackage";
        self.check_user(caller, user)?;
        let packages = self.packages.snapshot();
        let record = (user == CURRENT_USER)
            .then(|| packages.visible(caller, name))
            .flatten()
            .ok_or_else(|| not_found(METHOD, name))?;
        if caller != record.uid {
            self.enforce_stats(caller, calling_package)?;
        }
        internal(METHOD, volume_uuid)?;
        // one package in the uid: the uid's stats; a shared uid: this package alone, without the file types
        let alone = packages
            .packages_for_uid(caller, record.uid)
            .is_some_and(|all| all.len() == 1);
        let stats = if alone {
            self.uid_stats(METHOD, &packages, caller, record.uid)?
        } else {
            translate(&self.measure(METHOD, &packages, &[name])?, false)
        };
        Ok(StorageStats {
            package_name: Some(name.to_owned()),
            user_handle: user,
            ..stats
        })
    }

    fn user_stats(
        &self,
        caller: u32,
        volume_uuid: Option<&str>,
        user: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<StorageStats> {
        const METHOD: &str = "queryStatsForUser";
        self.check_user(caller, user)?;
        self.enforce_stats(caller, calling_package)?;
        internal(METHOD, volume_uuid)?;
        let mut sizes = measured(METHOD, self.meter.user_size())?;
        if user != CURRENT_USER {
            // no such user: its data dirs are absent, the code is shared by every user
            sizes = AppSizes {
                code: sizes.code,
                ..Default::default()
            };
        }
        Ok(translate(&sizes, false))
    }
}

impl IStorageStatsManager for StorageStatsService {
    /// No quota support: callers then walk, and getFreeBytes adds no clearable cache.
    fn r#isQuotaSupported(
        &self,
        volume_uuid: Option<&str>,
        _calling_package: Option<&str>,
    ) -> binder::Result<bool> {
        internal("isQuotaSupported", volume_uuid)?;
        atl_diag::answered(INTERFACE, "isQuotaSupported (false)");
        Ok(false)
    }

    fn r#getTotalBytes(
        &self,
        volume_uuid: Option<&str>,
        _calling_package: Option<&str>,
    ) -> binder::Result<i64> {
        internal("getTotalBytes", volume_uuid)?;
        let (size, _) = measured("getTotalBytes", self.meter.disk_space())?;
        atl_diag::answered(INTERFACE, "getTotalBytes");
        Ok(long(total_bytes(size)))
    }

    fn r#getFreeBytes(
        &self,
        volume_uuid: Option<&str>,
        _calling_package: Option<&str>,
    ) -> binder::Result<i64> {
        internal("getFreeBytes", volume_uuid)?;
        let (_, free) = measured("getFreeBytes", self.meter.disk_space())?;
        atl_diag::answered(INTERFACE, "getFreeBytes");
        Ok(long(free))
    }

    fn r#getCacheBytes(
        &self,
        volume_uuid: Option<&str>,
        calling_package: Option<&str>,
    ) -> binder::Result<i64> {
        let caller = ThreadState::get_calling_uid();
        let stats = self.user_stats(caller, volume_uuid, CURRENT_USER, calling_package)?;
        atl_diag::answered(INTERFACE, "getCacheBytes");
        Ok(stats.cache_bytes)
    }

    fn r#queryStatsForPackage(
        &self,
        volume_uuid: Option<&str>,
        package_name: Option<&str>,
        user_id: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<StorageStats>> {
        let stats = self.package_stats(
            ThreadState::get_calling_uid(),
            volume_uuid,
            package_name.unwrap_or_default(),
            user_id,
            calling_package,
        )?;
        atl_diag::answered(INTERFACE, "queryStatsForPackage");
        Ok(Some(stats))
    }

    fn r#queryStatsForUid(
        &self,
        volume_uuid: Option<&str>,
        uid: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<StorageStats>> {
        const METHOD: &str = "queryStatsForUid";
        let caller = ThreadState::get_calling_uid();
        // a negative uid belongs to no user and no package
        let uid = u32::try_from(uid).unwrap_or(u32::MAX);
        self.check_user(
            caller,
            i32::try_from(permission::user_id(uid)).unwrap_or(i32::MAX),
        )?;
        if caller != uid {
            self.enforce_stats(caller, calling_package)?;
        }
        internal(METHOD, volume_uuid)?;
        let stats = self.uid_stats(METHOD, &self.packages.snapshot(), caller, uid)?;
        atl_diag::answered(INTERFACE, METHOD);
        Ok(Some(stats))
    }

    fn r#queryStatsForUser(
        &self,
        volume_uuid: Option<&str>,
        user_id: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<StorageStats>> {
        let caller = ThreadState::get_calling_uid();
        let stats = self.user_stats(caller, volume_uuid, user_id, calling_package)?;
        atl_diag::answered(INTERFACE, "queryStatsForUser");
        Ok(Some(stats))
    }
}

/// The service: AOSP registers it as "storagestats" (Context.STORAGE_STATS_SERVICE).
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
    meter: Arc<dyn DiskMeter>,
) -> SpIBinder {
    BnStorageStatsManager::new_binder(
        StorageStatsService {
            packages,
            permissions,
            app_ops,
            meter,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_sizes_round_up_to_marketing_sizes() {
        for (size, rounded) in [
            (1, 1),
            (3, 4),
            (512, 512),
            (513, 1_000),
            (60 * GIGABYTE, 64 * GIGABYTE),
            (100 * GIGABYTE, 128 * GIGABYTE),
        ] {
            assert_eq!(round_storage_size(size), rounded, "{size}");
        }
        // above 512 GB: 998 GB shows as 1000, 700 GB stays itself
        assert_eq!(total_bytes(998 * GIGABYTE), 1_000 * GIGABYTE);
        assert_eq!(total_bytes(700 * GIGABYTE), 700 * GIGABYTE);
        assert_eq!(total_bytes(100 * GIGABYTE), 128 * GIGABYTE);
    }

    #[test]
    fn stats_add_external_parts_and_only_uid_queries_name_file_types() {
        let sizes = AppSizes {
            code: 1,
            data: 20,
            cache: 4,
            obb: 100,
            external_data: 2_000,
            external_cache: 300,
            apk: 5,
            lib: 6,
            dm: 7,
        };
        let s = translate(&sizes, true);
        assert_eq!(
            (
                s.code_bytes,
                s.data_bytes,
                s.cache_bytes,
                s.external_cache_bytes
            ),
            (101, 2_020, 304, 300)
        );
        // the pinned release enables get_app_bytes_by_data_type_api
        assert_eq!((s.apk_bytes, s.lib_bytes, s.dm_bytes), (5, 6, 7));
        let shared = translate(&sizes, false);
        assert_eq!(
            (shared.apk_bytes, shared.lib_bytes, shared.dm_bytes),
            (0, 0, 0)
        );
    }
}
