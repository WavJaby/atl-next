// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `statsmanager` service: AOSP's StatsManagerService (packages/modules/StatsD) while statsd is not up, which on a desktop is always.
//! Permission checks as AOSP. The registrations (subscribers, fetch operations, pullers) return normally and are not kept: AOSP keeps them only to replay to statsd when it comes up. Every call that needs statsd throws AOSP's IllegalStateException, querySql reports its failure to the callback.
//! One difference: AOSP's waitForStatsd blocks 5 s for statsd before it throws; here nothing can arrive, so the answer is immediate.
//! No metric is collected or sent.

use std::sync::Arc;

use atl_aidl::aidl::android::os::IPullAtomCallback::IPullAtomCallback;
use atl_aidl::aidl::android::os::IStatsManagerService::{
    BnStatsManagerService, IStatsManagerService,
};
use atl_aidl::aidl::android::os::IStatsQueryCallback::IStatsQueryCallback;
use atl_parcelables::android::app::PendingIntent;
use atl_services_types::app_ops;
use binder::{
    BinderFeatures, ExceptionCode, Interface, ParcelFileDescriptor, SpIBinder, Status, Strong,
    ThreadState,
};

use crate::appops::AppOps;
use crate::packages::Permissions;

const INTERFACE: &str = "IStatsManagerService";
const DUMP: &str = "android.permission.DUMP";
const PACKAGE_USAGE_STATS: &str = "android.permission.PACKAGE_USAGE_STATS";
const REGISTER_STATS_PULL_ATOM: &str = "android.permission.REGISTER_STATS_PULL_ATOM";
const READ_RESTRICTED_STATS: &str = "android.permission.READ_RESTRICTED_STATS";
/// querySql's failure text when waitForStatsd gives null.
const NO_STATSD_QUERY: &str = "Could not connect to statsd from system server";

struct StatsManagerService {
    permissions: Arc<Permissions>,
    app_ops: AppOps,
}

impl Interface for StatsManagerService {}

fn refused(method: &str, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

/// A registration that only statsd's arrival would read.
fn accepted(method: &str) {
    atl_diag::answered(INTERFACE, &format!("{method} (no statsd: not kept)"));
}

/// `throw new IllegalStateException("Failed to connect to statsd to ...")`.
fn no_statsd<T>(method: &str, to: &str) -> binder::Result<T> {
    atl_diag::answered(
        INTERFACE,
        &format!("{method} (no statsd: IllegalStateException)"),
    );
    Err(Status::new_exception_str(
        ExceptionCode::ILLEGAL_STATE,
        Some(format!("Failed to connect to statsd to {to}")),
    ))
}

impl StatsManagerService {
    /// Context.enforceCallingPermission's check and message.
    fn enforce(&self, method: &str, uid: u32, permission: &str) -> binder::Result<()> {
        if self.permissions.check(uid, Some(permission)) {
            return Ok(());
        }
        Err(refused(
            method,
            format!("uid {uid} does not have {permission}."),
        ))
    }

    /// enforceDumpAndUsageStatsPermission: DUMP, PACKAGE_USAGE_STATS, then with a package name the noted GET_USAGE_STATS app-op, where default passes too.
    fn enforce_dump_and_usage_stats(
        &self,
        method: &str,
        uid: u32,
        package: Option<&str>,
    ) -> binder::Result<()> {
        self.enforce(method, uid, DUMP)?;
        self.enforce(method, uid, PACKAGE_USAGE_STATS)?;
        let Some(package) = package else {
            return Ok(());
        };
        let app_uid =
            i32::try_from(uid).map_err(|_| refused(method, format!("invalid caller uid {uid}")))?;
        let mode = self
            .app_ops
            .note_mode(uid, app_ops::GET_USAGE_STATS, app_uid, package)?;
        if mode == app_ops::ALLOWED || mode == app_ops::DEFAULT {
            return Ok(());
        }
        Err(refused(
            method,
            format!(
                "UID {uid} / PID {} lacks app-op android:get_usage_stats",
                ThreadState::get_calling_pid()
            ),
        ))
    }

    fn dump_and_usage_stats(&self, method: &str, package: Option<&str>) -> binder::Result<()> {
        self.enforce_dump_and_usage_stats(method, ThreadState::get_calling_uid(), package)
    }

    fn caller_holds(&self, method: &str, permission: &str) -> binder::Result<()> {
        self.enforce(method, ThreadState::get_calling_uid(), permission)
    }
}

impl IStatsManagerService for StatsManagerService {
    fn r#setDataFetchOperation(
        &self,
        _config_id: i64,
        _pending_intent: Option<&PendingIntent>,
        package: Option<&str>,
    ) -> binder::Result<()> {
        self.dump_and_usage_stats("setDataFetchOperation", package)?;
        accepted("setDataFetchOperation");
        Ok(())
    }

    fn r#removeDataFetchOperation(
        &self,
        _config_id: i64,
        package: Option<&str>,
    ) -> binder::Result<()> {
        self.dump_and_usage_stats("removeDataFetchOperation", package)?;
        accepted("removeDataFetchOperation");
        Ok(())
    }

    /// The active config ids: statsd's to say, empty without it.
    fn r#setActiveConfigsChangedOperation(
        &self,
        _pending_intent: Option<&PendingIntent>,
        package: Option<&str>,
    ) -> binder::Result<Option<Vec<i64>>> {
        self.dump_and_usage_stats("setActiveConfigsChangedOperation", package)?;
        accepted("setActiveConfigsChangedOperation");
        Ok(Some(Vec::new()))
    }

    fn r#removeActiveConfigsChangedOperation(&self, package: Option<&str>) -> binder::Result<()> {
        self.dump_and_usage_stats("removeActiveConfigsChangedOperation", package)?;
        accepted("removeActiveConfigsChangedOperation");
        Ok(())
    }

    fn r#setBroadcastSubscriber(
        &self,
        _config_key: i64,
        _subscriber_id: i64,
        _pending_intent: Option<&PendingIntent>,
        package: Option<&str>,
    ) -> binder::Result<()> {
        self.dump_and_usage_stats("setBroadcastSubscriber", package)?;
        accepted("setBroadcastSubscriber");
        Ok(())
    }

    fn r#unsetBroadcastSubscriber(
        &self,
        _config_key: i64,
        _subscriber_id: i64,
        package: Option<&str>,
    ) -> binder::Result<()> {
        self.dump_and_usage_stats("unsetBroadcastSubscriber", package)?;
        accepted("unsetBroadcastSubscriber");
        Ok(())
    }

    fn r#getRegisteredExperimentIds(&self) -> binder::Result<Option<Vec<i64>>> {
        self.dump_and_usage_stats("getRegisteredExperimentIds", None)?;
        no_statsd("getRegisteredExperimentIds", "registerExperimentIds")
    }

    fn r#getMetadata(&self, package: Option<&str>) -> binder::Result<Option<Vec<u8>>> {
        self.dump_and_usage_stats("getMetadata", package)?;
        no_statsd("getMetadata", "getMetadata")
    }

    fn r#getData(&self, _key: i64, package: Option<&str>) -> binder::Result<Option<Vec<u8>>> {
        self.dump_and_usage_stats("getData", package)?;
        no_statsd("getData", "getData")
    }

    fn r#addConfiguration(
        &self,
        _config_id: i64,
        _config: Option<&[u8]>,
        package: Option<&str>,
    ) -> binder::Result<()> {
        self.dump_and_usage_stats("addConfiguration", package)?;
        no_statsd("addConfiguration", "addConfig")
    }

    fn r#removeConfiguration(&self, _config_id: i64, package: Option<&str>) -> binder::Result<()> {
        self.dump_and_usage_stats("removeConfiguration", package)?;
        no_statsd("removeConfiguration", "removeConfig")
    }

    fn r#registerPullAtomCallback(
        &self,
        _atom_tag: i32,
        _cool_down_millis: i64,
        _timeout_millis: i64,
        _additive_fields: Option<&[i32]>,
        _callback: Option<&Strong<dyn IPullAtomCallback>>,
    ) -> binder::Result<()> {
        self.caller_holds("registerPullAtomCallback", REGISTER_STATS_PULL_ATOM)?;
        accepted("registerPullAtomCallback");
        Ok(())
    }

    fn r#unregisterPullAtomCallback(&self, _atom_tag: i32) -> binder::Result<()> {
        self.caller_holds("unregisterPullAtomCallback", REGISTER_STATS_PULL_ATOM)?;
        accepted("unregisterPullAtomCallback");
        Ok(())
    }

    fn r#querySql(
        &self,
        _sql_query: Option<&str>,
        _min_sql_client_version: i32,
        _policy_config: Option<&[u8]>,
        callback: Option<&Strong<dyn IStatsQueryCallback>>,
        _config_key: i64,
        _config_package: Option<&str>,
    ) -> binder::Result<()> {
        self.caller_holds("querySql", READ_RESTRICTED_STATS)?;
        atl_diag::answered(INTERFACE, "querySql (no statsd: sendFailure)");
        match callback {
            Some(callback) => callback.sendFailure(Some(NO_STATSD_QUERY)),
            None => Ok(()),
        }
    }

    fn r#setRestrictedMetricsChangedOperation(
        &self,
        _pending_intent: Option<&PendingIntent>,
        _config_key: i64,
        _config_package: Option<&str>,
    ) -> binder::Result<Option<Vec<i64>>> {
        self.caller_holds(
            "setRestrictedMetricsChangedOperation",
            READ_RESTRICTED_STATS,
        )?;
        accepted("setRestrictedMetricsChangedOperation");
        Ok(Some(Vec::new()))
    }

    fn r#removeRestrictedMetricsChangedOperation(
        &self,
        _config_key: i64,
        _config_package: Option<&str>,
    ) -> binder::Result<()> {
        self.caller_holds(
            "removeRestrictedMetricsChangedOperation",
            READ_RESTRICTED_STATS,
        )?;
        accepted("removeRestrictedMetricsChangedOperation");
        Ok(())
    }

    /// getDataFd: `try (writeFd)` closes the descriptor whatever happens (here the drop), then throws; the call is oneway, so the app sees only the closed pipe.
    fn r#getDataFd(
        &self,
        _key: i64,
        package: Option<&str>,
        _fd: Option<&ParcelFileDescriptor>,
    ) -> binder::Result<()> {
        self.dump_and_usage_stats("getDataFd", package)?;
        no_statsd("getDataFd", "getDataFd")
    }
}

/// The `statsmanager` binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>, app_ops: AppOps) -> SpIBinder {
    BnStatsManagerService::new_binder(
        StatsManagerService {
            permissions,
            app_ops,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::{PackageTable, Packages, fixture};
    use crate::uid_state::{UidView, UidViews};
    use std::collections::BTreeMap;

    #[test]
    fn an_app_without_dump_is_refused_and_the_system_passes() {
        let package = fixture::record("org.example.app");
        let uid = package.uid;
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![package],
            BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        let uid_views: UidViews = Arc::new(|_| UidView {
            state: None,
            top_since: None,
            restricted_since: None,
            now: 0,
        });
        let service = StatsManagerService {
            app_ops: AppOps::new(Arc::clone(&permissions), table, uid_views),
            permissions,
        };
        let denied = service
            .enforce_dump_and_usage_stats("test", uid, Some("org.example.app"))
            .expect_err("DUMP is not an app permission");
        assert_eq!(denied.exception_code(), ExceptionCode::SECURITY);
        service
            .enforce_dump_and_usage_stats("test", atl_services_types::permission::SYSTEM_UID, None)
            .expect("the system uid holds every permission");
    }
}
