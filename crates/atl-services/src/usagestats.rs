// SPDX-License-Identifier: AGPL-3.0-or-later
//! `SystemServer.startOtherServices` always starts UsageStatsService; ATL publishes `usagestats` so SystemServiceRegistry can create UsageStatsManager.
//! AOSP's GET_USAGE_STATS app-op / PACKAGE_USAGE_STATS gate is retained: denied usage queries return null. Events and per-package stats are the activity tasks' usage history (usage_log.rs);
//! event and configuration stats stay UNKNOWN_TRANSACTION: ATL records neither.
//! ATL has no app-standby controller: disabled bucket queries return EXEMPTED and inactivity queries return false. The bucket list needs AppIdleHistory's package set, so permitted list reads stay counted.

use std::sync::Arc;

use atl_aidl::aidl::android::app::usage::IUsageStatsManager::{
    BnUsageStatsManager, EnforcePermission, IUsageStatsManager,
};
use atl_parcelables::android::app::usage::{UsageEvents, UsageEventsQuery};
use atl_parcelables::android::content::pm::ParceledListSlice;
use atl_parcelables::codecs::android::app::usage::UsageEvents::UsageEvent;
use atl_parcelables::usage_stats::UsageStats;
use atl_services_types::{app_ops, permission};
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, ThreadState,
};

use crate::appops::AppOps;
use crate::packages::{PackageTable, Permissions};
use crate::usage_log::{self, Event, InvalidEventType, PackageStats, UsageLog};

/// IUsageStatsManager: the binder interface that UsageStatsManager uses.
const INTERFACE: &str = "IUsageStatsManager";
/// Manifest.permission.PACKAGE_USAGE_STATS.
const PACKAGE_USAGE_STATS: &str = "android.permission.PACKAGE_USAGE_STATS";
/// Manifest.permission.INTERACT_ACROSS_USERS(_FULL), used by cross-user queries.
const INTERACT_ACROSS_USERS: &str = "android.permission.INTERACT_ACROSS_USERS";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
/// UserHandle.USER_CURRENT / USER_CURRENT_OR_SELF.
const USER_CURRENT: i32 = -2;
const USER_CURRENT_OR_SELF: i32 = -3;
/// The only user ATL runs.
const CURRENT_USER: i32 = 0;
/// UserHandle.USER_NULL: a UsageEventsQuery that names no user.
const USER_NULL: i32 = -10000;
/// UsageStatsManager.STANDBY_BUCKET_EXEMPTED (UsageStatsManager.java).
const STANDBY_BUCKET_EXEMPTED: i32 = 5;
/// No AppStandbyController is present in ATL.
const APP_STANDBY_ENABLED: bool = false;

/// hasUsageStatsPermission (ActivityManagerService :3109, UsageStatsService.hasQueryPermission): note GET_USAGE_STATS for `package`, PACKAGE_USAGE_STATS deciding MODE_DEFAULT.
pub(crate) fn usage_stats_permitted(
    app_ops: &AppOps,
    permissions: &Permissions,
    caller_uid: u32,
    package: &str,
) -> binder::Result<bool> {
    let Ok(uid) = i32::try_from(caller_uid) else {
        return Ok(false);
    };
    let mode = app_ops.note_mode(caller_uid, app_ops::GET_USAGE_STATS, uid, package)?;
    if mode == app_ops::DEFAULT {
        return Ok(permissions.check(caller_uid, Some(PACKAGE_USAGE_STATS)));
    }
    Ok(mode == app_ops::ALLOWED)
}

struct UsageStatsService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
    history: Arc<UsageLog>,
}

impl Interface for UsageStatsService {}

fn usage_stats(s: PackageStats) -> UsageStats {
    UsageStats {
        package_name: Some(s.package),
        begin_time: s.begin,
        end_time: s.end,
        last_time_used: s.last_used,
        last_time_visible: s.last_visible,
        last_time_component_used: s.last_component_used,
        total_time_in_foreground: s.total_foreground,
        total_time_visible: s.total_visible,
        launch_count: s.launch_count,
        app_launch_count: s.app_launch_count,
        activities: s.activities.into_iter().collect(),
        ..UsageStats::default()
    }
}

fn usage_event(e: Event) -> UsageEvent {
    UsageEvent {
        package_name: Some(e.activity.package),
        class_name: Some(e.activity.class),
        instance_id: e.instance,
        task_root_package_name: Some(e.task_root.package),
        task_root_class_name: Some(e.task_root.class),
        event_type: e.kind,
        time_stamp: e.time,
        flags: 0,
    }
}

fn refused(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

fn security(method: &str, message: impl Into<String>) -> Status {
    refused(method, ExceptionCode::SECURITY, message.into())
}

fn illegal_argument(method: &str, message: impl Into<String>) -> Status {
    refused(method, ExceptionCode::ILLEGAL_ARGUMENT, message.into())
}

fn non_null<T>(method: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| {
        refused(
            method,
            ExceptionCode::NULL_POINTER,
            "required argument is null".to_owned(),
        )
    })
}

fn unimplemented<T>(method: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method}"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

impl UsageStatsService {
    /// AOSP BinderService.hasQueryPermission: system uid passes; otherwise note GET_USAGE_STATS, falling back to PACKAGE_USAGE_STATS only for MODE_DEFAULT.
    fn has_query_permission(
        &self,
        caller_uid: u32,
        calling_package: Option<&str>,
    ) -> binder::Result<bool> {
        if caller_uid == permission::SYSTEM_UID {
            return Ok(true);
        }
        let Some(package) = calling_package else {
            return Ok(false);
        };
        usage_stats_permitted(&self.app_ops, &self.permissions, caller_uid, package)
    }

    fn query<T>(
        &self,
        method: &str,
        caller_uid: u32,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<T>> {
        let permitted = self.has_query_permission(caller_uid, calling_package)?;
        self.query_result(method, permitted)
    }

    fn query_result<T>(&self, method: &str, permitted: bool) -> binder::Result<Option<T>> {
        if permitted {
            return unimplemented(method);
        }
        self.denied(method)
    }

    fn denied<T>(&self, method: &str) -> binder::Result<Option<T>> {
        atl_diag::answered(INTERFACE, &format!("{method}: PACKAGE_USAGE_STATS denied"));
        Ok(None)
    }

    /// The history's events of `[begin, end)`, of `kinds` and of `packages` (empty = all); null when there are none.
    fn events(
        &self,
        method: &str,
        (begin, end): (i64, i64),
        kinds: &[i32],
        packages: &[&str],
    ) -> binder::Result<Option<UsageEvents>> {
        let found = self
            .history
            .events(begin, end, usage_log::wall_ms(), kinds, packages)
            .map_err(|InvalidEventType(kind)| {
                illegal_argument(method, format!("invalid event type: {kind}"))
            })?;
        Ok(found.map(|events| UsageEvents {
            events: events.into_iter().map(usage_event).collect(),
        }))
    }

    /// AOSP UserController.handleIncomingUser for `allowAll = false`; ATL has only current user 0.
    fn incoming_user(
        &self,
        method: &str,
        caller_uid: u32,
        requested_user: i32,
        require_full: bool,
    ) -> binder::Result<i32> {
        let own = i32::try_from(permission::user_id(caller_uid)).unwrap_or(i32::MAX);
        if requested_user == own {
            return Ok(own);
        }
        let target = match requested_user {
            USER_CURRENT | USER_CURRENT_OR_SELF => CURRENT_USER,
            user => user,
        };
        let allowed = permission::is_system_or_root(caller_uid)
            || if require_full {
                self.permissions
                    .holds(caller_uid, &[INTERACT_ACROSS_USERS_FULL], false)
            } else {
                self.permissions.holds(
                    caller_uid,
                    &[INTERACT_ACROSS_USERS_FULL, INTERACT_ACROSS_USERS],
                    true,
                )
            };
        if !allowed {
            if requested_user != USER_CURRENT_OR_SELF {
                let required = if require_full {
                    INTERACT_ACROSS_USERS_FULL
                } else {
                    "INTERACT_ACROSS_USERS_FULL or INTERACT_ACROSS_USERS"
                };
                return Err(security(
                    method,
                    format!(
                        "Permission Denial: asks for user {requested_user} from uid {caller_uid}; requires {required}"
                    ),
                ));
            }
            return Ok(own);
        }
        if target < 0 {
            return Err(illegal_argument(
                method,
                format!("unsupported special user {requested_user}"),
            ));
        }
        Ok(target)
    }

    fn enforce_cross_user_full(
        &self,
        method: &str,
        caller_uid: u32,
        target_user: i32,
    ) -> binder::Result<()> {
        let own = i32::try_from(permission::user_id(caller_uid)).unwrap_or(i32::MAX);
        if target_user == own
            || permission::is_system_or_root(caller_uid)
            || self
                .permissions
                .holds(caller_uid, &[INTERACT_ACROSS_USERS_FULL], false)
        {
            return Ok(());
        }
        Err(security(
            method,
            format!("No permission to query usage stats for user {target_user}"),
        ))
    }

    /// PackageManagerInternal.getPackageUid for ATL's single installed user.
    fn package_uid(&self, package: &str, user_id: i32) -> Option<u32> {
        if user_id != CURRENT_USER {
            return None;
        }
        let packages = self.packages.snapshot();
        packages.by_name(package).map(|p| p.uid).or_else(|| {
            packages
                .is_same_app(package, permission::SYSTEM_UID)
                .then_some(permission::SYSTEM_UID)
        })
    }

    fn check_same_app(
        &self,
        method: &str,
        caller_uid: u32,
        package: Option<&str>,
    ) -> binder::Result<()> {
        let package = non_null(method, package)?;
        self.packages
            .snapshot()
            .check_package(caller_uid, Some(package))
    }

    fn check_system_or_same_app(
        &self,
        method: &str,
        caller_uid: u32,
        package: Option<&str>,
    ) -> binder::Result<()> {
        if permission::app_id(caller_uid) == permission::SYSTEM_UID {
            return Ok(());
        }
        self.check_same_app(method, caller_uid, package)
    }
}

/// Check the AOSP permission / package order, then the disabled-controller result.
fn disabled_bucket(
    method: &str,
    package: &str,
    package_uid: Option<u32>,
    caller_uid: u32,
    has_query_permission: bool,
    permission_message: &str,
    missing_message: &str,
) -> binder::Result<i32> {
    if package_uid != Some(caller_uid) && !has_query_permission {
        return Err(security(method, permission_message.to_owned()));
    }
    if package_uid.is_none() {
        return Err(illegal_argument(
            method,
            format!("{missing_message} ({package})"),
        ));
    }
    Ok(STANDBY_BUCKET_EXEMPTED)
}

impl IUsageStatsManager for UsageStatsService {
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (permissions, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), permissions, any)
        {
            return Ok(());
        }
        Err(security(
            method,
            format!("{method}: caller lacks {permission:?}"),
        ))
    }

    fn r#queryUsageStats(
        &self,
        bucket_type: i32,
        begin_time: i64,
        end_time: i64,
        calling_package: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let caller_uid = ThreadState::get_calling_uid();
        if !self.has_query_permission(caller_uid, calling_package)? {
            return self.denied("queryUsageStats");
        }
        if self.incoming_user("queryUsageStats", caller_uid, user_id, true)? != CURRENT_USER {
            return Ok(None);
        }
        let stats =
            self.history
                .usage_stats(bucket_type, begin_time, end_time, usage_log::wall_ms());
        Ok(stats.map(|stats| ParceledListSlice::new(stats.into_iter().map(usage_stats).collect())))
    }

    fn r#queryConfigurationStats(
        &self,
        _bucket_type: i32,
        _begin_time: i64,
        _end_time: i64,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<ParceledListSlice>> {
        self.query(
            "queryConfigurationStats",
            ThreadState::get_calling_uid(),
            calling_package,
        )
    }

    fn r#queryEventStats(
        &self,
        _bucket_type: i32,
        _begin_time: i64,
        _end_time: i64,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<ParceledListSlice>> {
        self.query(
            "queryEventStats",
            ThreadState::get_calling_uid(),
            calling_package,
        )
    }

    fn r#queryEvents(
        &self,
        begin_time: i64,
        end_time: i64,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<UsageEvents>> {
        let caller_uid = ThreadState::get_calling_uid();
        if !self.has_query_permission(caller_uid, calling_package)? {
            return self.denied("queryEvents");
        }
        self.events("queryEvents", (begin_time, end_time), &[], &[])
    }

    fn r#queryEventsWithFilter(
        &self,
        query: Option<&UsageEventsQuery>,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<UsageEvents>> {
        let query = non_null("queryEventsWithFilter", query)?;
        let calling_package = non_null("queryEventsWithFilter", calling_package)?;
        let caller_uid = ThreadState::get_calling_uid();
        if !self.has_query_permission(caller_uid, Some(calling_package))? {
            return self.denied("queryEventsWithFilter");
        }
        let own = i32::try_from(permission::user_id(caller_uid)).unwrap_or(i32::MAX);
        let user_id = match query.user_id {
            USER_NULL => own,
            user => user,
        };
        self.enforce_cross_user_full("queryEventsWithFilter", caller_uid, user_id)?;
        if user_id != CURRENT_USER {
            return Ok(None);
        }
        let packages: Vec<&str> = query
            .package_names
            .iter()
            .filter_map(Option::as_deref)
            .collect();
        self.events(
            "queryEventsWithFilter",
            (query.begin_time, query.end_time),
            &query.event_types,
            &packages,
        )
    }

    fn r#queryEventsForPackage(
        &self,
        begin_time: i64,
        end_time: i64,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<UsageEvents>> {
        let caller_uid = ThreadState::get_calling_uid();
        self.check_same_app("queryEventsForPackage", caller_uid, calling_package)?;
        // AOSP notes the app-op to decide on the task roots, which its list form writes either way (ParcelableUsageEventList ignores mIncludeTaskRoots)
        self.has_query_permission(caller_uid, calling_package)?;
        let package = non_null("queryEventsForPackage", calling_package)?;
        self.events(
            "queryEventsForPackage",
            (begin_time, end_time),
            &[],
            &[package],
        )
    }

    fn r#queryEventsForUser(
        &self,
        begin_time: i64,
        end_time: i64,
        user_id: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<UsageEvents>> {
        let caller_uid = ThreadState::get_calling_uid();
        if !self.has_query_permission(caller_uid, calling_package)? {
            return self.denied("queryEventsForUser");
        }
        self.enforce_cross_user_full("queryEventsForUser", caller_uid, user_id)?;
        if user_id != CURRENT_USER {
            return Ok(None);
        }
        self.events("queryEventsForUser", (begin_time, end_time), &[], &[])
    }

    fn r#queryEventsForPackageForUser(
        &self,
        begin_time: i64,
        end_time: i64,
        user_id: i32,
        package: Option<&str>,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<UsageEvents>> {
        const METHOD: &str = "queryEventsForPackageForUser";
        let caller_uid = ThreadState::get_calling_uid();
        if !self.has_query_permission(caller_uid, calling_package)? {
            return self.denied(METHOD);
        }
        self.enforce_cross_user_full(METHOD, caller_uid, user_id)?;
        self.check_system_or_same_app(METHOD, caller_uid, package)?;
        let package = non_null(METHOD, package)?;
        if user_id != CURRENT_USER {
            return Ok(None);
        }
        self.events(METHOD, (begin_time, end_time), &[], &[package])
    }

    fn r#isAppStandbyEnabled(&self) -> binder::Result<bool> {
        atl_diag::answered(INTERFACE, "isAppStandbyEnabled (no controller)");
        Ok(APP_STANDBY_ENABLED)
    }

    fn r#isAppInactive(
        &self,
        package: Option<&str>,
        user_id: i32,
        calling_package: Option<&str>,
    ) -> binder::Result<bool> {
        let caller_uid = ThreadState::get_calling_uid();
        let user_id = self.incoming_user("isAppInactive", caller_uid, user_id, false)?;
        let package = non_null("isAppInactive", package)?;
        if Some(package) == calling_package {
            if self.package_uid(package, user_id) != Some(caller_uid) {
                atl_diag::answered(INTERFACE, "isAppInactive (caller package mismatch)");
                return Ok(false);
            }
        } else if !self.has_query_permission(caller_uid, calling_package)? {
            atl_diag::answered(INTERFACE, "isAppInactive (PACKAGE_USAGE_STATS denied)");
            return Ok(false);
        }
        atl_diag::answered(INTERFACE, "isAppInactive (app standby disabled)");
        Ok(false)
    }

    fn r#getAppStandbyBucket(
        &self,
        package: Option<&str>,
        calling_package: Option<&str>,
        user_id: i32,
    ) -> binder::Result<i32> {
        let caller_uid = ThreadState::get_calling_uid();
        let user_id = self.incoming_user("getAppStandbyBucket", caller_uid, user_id, false)?;
        let package = non_null("getAppStandbyBucket", package)?;
        let package_uid = self.package_uid(package, user_id);
        let permitted = package_uid == Some(caller_uid)
            || self.has_query_permission(caller_uid, calling_package)?;
        let bucket = disabled_bucket(
            "getAppStandbyBucket",
            package,
            package_uid,
            caller_uid,
            permitted,
            "Don't have permission to query app standby bucket",
            "Cannot get standby bucket for non existent package",
        )?;
        atl_diag::answered(INTERFACE, "getAppStandbyBucket (app standby disabled)");
        Ok(bucket)
    }

    fn r#getAppStandbyBuckets(
        &self,
        calling_package: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let caller_uid = ThreadState::get_calling_uid();
        self.incoming_user("getAppStandbyBuckets", caller_uid, user_id, false)?;
        if !self.has_query_permission(caller_uid, calling_package)? {
            return Err(security(
                "getAppStandbyBuckets",
                "Don't have permission to query app standby bucket",
            ));
        }
        unimplemented("getAppStandbyBuckets")
    }

    fn r#getAppMinStandbyBucket(
        &self,
        package: Option<&str>,
        calling_package: Option<&str>,
        user_id: i32,
    ) -> binder::Result<i32> {
        let caller_uid = ThreadState::get_calling_uid();
        let user_id = self.incoming_user("getAppStandbyBucket", caller_uid, user_id, false)?;
        let package = non_null("getAppMinStandbyBucket", package)?;
        let package_uid = self.package_uid(package, user_id);
        let permitted = package_uid == Some(caller_uid)
            || self.has_query_permission(caller_uid, calling_package)?;
        let bucket = disabled_bucket(
            "getAppMinStandbyBucket",
            package,
            package_uid,
            caller_uid,
            permitted,
            "Don't have permission to query min app standby bucket",
            "Cannot get min standby bucket for non existent package",
        )?;
        atl_diag::answered(INTERFACE, "getAppMinStandbyBucket (app standby disabled)");
        Ok(bucket)
    }

    fn r#getLastTimeAnyComponentUsed(
        &self,
        _package: Option<&str>,
        calling_package: Option<&str>,
    ) -> binder::Result<i64> {
        let caller_uid = ThreadState::get_calling_uid();
        if !self
            .permissions
            .check(caller_uid, Some(INTERACT_ACROSS_USERS))
        {
            return Err(security(
                "getLastTimeAnyComponentUsed",
                "Caller doesn't have INTERACT_ACROSS_USERS permission",
            ));
        }
        if !self.has_query_permission(caller_uid, calling_package)? {
            return Err(security(
                "getLastTimeAnyComponentUsed",
                "Don't have permission to query usage stats",
            ));
        }
        unimplemented("getLastTimeAnyComponentUsed")
    }
}

/// The `usagestats` binder, for `addService`.
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
    history: Arc<UsageLog>,
) -> SpIBinder {
    BnUsageStatsManager::new_binder(
        UsageStatsService {
            packages,
            permissions,
            app_ops,
            history,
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

    fn service() -> (UsageStatsService, u32) {
        let package = fixture::record("org.example.app");
        let uid = package.uid;
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![package],
            BTreeMap::new(),
        )));
        let snapshot = table.snapshot();
        let permissions = Arc::new(Permissions::new(&snapshot));
        let uid_views: UidViews = Arc::new(|_| UidView {
            state: None,
            top_since: None,
            restricted_since: None,
            now: 0,
        });
        let app_ops = AppOps::new(Arc::clone(&permissions), Arc::clone(&table), uid_views);
        (
            UsageStatsService {
                packages: table,
                permissions,
                app_ops,
                history: Arc::new(UsageLog::new(1_000)),
            },
            uid,
        )
    }

    #[test]
    fn query_permission_uses_app_op_default_then_manifest_permission() {
        let (service, uid) = service();
        assert!(
            !service
                .has_query_permission(uid, Some("org.example.app"))
                .expect("known app-op")
        );
        assert!(
            service
                .has_query_permission(permission::SYSTEM_UID, None)
                .expect("system uid bypass")
        );
    }

    #[test]
    fn denied_usage_query_is_null_and_unrecorded_stats_stay_counted() {
        let (service, _) = service();
        let denied: Option<()> = service
            .query_result("queryEventStats", false)
            .expect("permission denial is a null result");
        assert_eq!(denied, None);
        let error = service
            .query_result::<()>("queryEventStats", true)
            .expect_err("event stats are not recorded");
        assert_eq!(error.transaction_error(), StatusCode::UNKNOWN_TRANSACTION);
    }

    #[test]
    fn events_are_the_history_of_the_asked_packages_and_types() {
        let (service, _) = service();
        for (package, time) in [("org.a", 2_000), ("org.b", 3_000)] {
            service.history.report(Event {
                kind: usage_log::ACTIVITY_RESUMED,
                activity: usage_log::Component {
                    package: package.to_owned(),
                    class: format!("{package}.Main"),
                },
                instance: 1,
                task_root: usage_log::Component::default(),
                time,
            });
        }
        let found = |kinds: &[i32], packages: &[&str]| {
            service
                .events("test", (0, 4_000), kinds, packages)
                .expect("valid query")
                .map(|e| e.events.iter().map(|e| e.time_stamp).collect::<Vec<_>>())
        };
        assert_eq!(found(&[], &[]), Some(vec![2_000, 3_000]));
        assert_eq!(found(&[], &["org.b"]), Some(vec![3_000]));
        assert_eq!(found(&[usage_log::ACTIVITY_PAUSED], &[]), None);
        let bad = service
            .events("test", (0, 4_000), &[99], &[])
            .expect_err("no such event type");
        assert_eq!(bad.exception_code(), ExceptionCode::ILLEGAL_ARGUMENT);
    }

    #[test]
    fn disabled_bucket_access_checks_permission_before_returning_exempted() {
        let (service, uid) = service();
        let own = disabled_bucket(
            "getAppStandbyBucket",
            "org.example.app",
            Some(uid),
            uid,
            false,
            "Don't have permission to query app standby bucket",
            "Cannot get standby bucket for non existent package",
        )
        .expect("an app can query its own bucket");
        assert_eq!(own, STANDBY_BUCKET_EXEMPTED);

        let denied = disabled_bucket(
            "getAppStandbyBucket",
            "org.example.other",
            Some(uid + 1),
            uid,
            false,
            "Don't have permission to query app standby bucket",
            "Cannot get standby bucket for non existent package",
        )
        .expect_err("another app needs PACKAGE_USAGE_STATS");
        assert_eq!(denied.exception_code(), ExceptionCode::SECURITY);
    }

    #[test]
    fn usage_query_keeps_the_current_user_and_cross_user_rule() {
        let (service, uid) = service();
        assert_eq!(
            service
                .incoming_user("test", uid, CURRENT_USER, false)
                .unwrap(),
            CURRENT_USER
        );
        assert_eq!(
            service
                .incoming_user("test", uid, USER_CURRENT_OR_SELF, false)
                .unwrap(),
            CURRENT_USER
        );
        let denied = service
            .incoming_user("test", uid, CURRENT_USER + 1, false)
            .unwrap_err();
        assert_eq!(denied.exception_code(), ExceptionCode::SECURITY);
    }
}
