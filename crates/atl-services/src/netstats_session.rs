// SPDX-License-Identifier: AGPL-3.0-or-later
//! INetworkStatsSession: what NetworkStatsService.openSession / openSessionForUsageStats hand out (packages/modules/Connectivity service-t NetworkStatsService.java openSessionInternal), over collections that hold
//! no traffic: the host accounts none per app (netstats.rs), so every query answers as AOSP does on a device that has recorded nothing. The caller's access level still decides what throws.
//! Not here because no traffic is recorded: polling on open and its rate limit, the subscription plan augmentation (no carrier), tags and operation counts.

use std::sync::Arc;

use atl_aidl::aidl::android::net::INetworkStatsSession::{
    BnNetworkStatsSession, INetworkStatsSession,
};
use atl_parcelables::android::net::{NetworkStats, NetworkStatsHistory, NetworkTemplate};
use atl_services_types::{app_ops, permission};
use binder::{BinderFeatures, ExceptionCode, Interface, Status, Strong, ThreadState};

use crate::appops::AppOps;
use crate::packages::{PackageTable, Permissions};

const SESSION: &str = "INetworkStatsSession";

/// Manifest.permission.READ_NETWORK_USAGE_HISTORY / PACKAGE_USAGE_STATS / ACCESS_FINE_LOCATION.
const READ_NETWORK_USAGE_HISTORY: &str = "android.permission.READ_NETWORK_USAGE_HISTORY";
const PACKAGE_USAGE_STATS: &str = "android.permission.PACKAGE_USAGE_STATS";
const ACCESS_FINE_LOCATION: &str = "android.permission.ACCESS_FINE_LOCATION";
/// Manifest.permission.NETWORK_STACK and NetworkStack.PERMISSION_MAINLINE_NETWORK_STACK.
const NETWORK_STACK: [&str; 2] = [
    "android.permission.NETWORK_STACK",
    "android.permission.MAINLINE_NETWORK_STACK",
];
/// AppOpsManager.OP_FINE_LOCATION.
const OP_FINE_LOCATION: i32 = 1;

/// NetworkStats.UID_ALL / UID_REMOVED (TrafficStats) / UID_TETHERING.
const UID_ALL: i32 = -1;
const UID_REMOVED: i32 = -4;
const UID_TETHERING: i32 = -5;
/// NetworkStats.SET_ALL, METERED_ALL, ROAMING_ALL and DEFAULT_NETWORK_ALL.
const ALL: i32 = -1;
const TAG_NONE: i32 = 0;
/// NetworkTemplate.MATCH_TEST: its Wi-Fi network key names a test network, not a place.
const MATCH_TEST: i32 = 11;
/// NetworkStatsService.DefaultNetworkStatsSettings.getXtConfig / getUidConfig (getUidTagConfig is the same): the bucket durations.
const XT_BUCKET_MS: i64 = 3_600_000;
const UID_BUCKET_MS: i64 = 2 * XT_BUCKET_MS;
/// NetworkStatsHistory.FIELD_*, in the order of the arrays after bucketStart.
const FIELD_ACTIVE_TIME: i32 = 0x01;
const FIELD_RX_BYTES: i32 = 0x02;
const FIELD_RX_PACKETS: i32 = 0x04;
const FIELD_TX_BYTES: i32 = 0x08;
const FIELD_TX_PACKETS: i32 = 0x10;
const FIELD_OPERATIONS: i32 = 0x20;
/// NetworkStatsCollection.getSummary's NetworkStats capacity.
const SUMMARY_CAPACITY: usize = 24;

fn refused(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(SESSION, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

fn security(method: &str, message: impl Into<String>) -> Status {
    refused(method, ExceptionCode::SECURITY, message.into())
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

/// NetworkStatsAccess.Level. USER (profile owners) is absent: ATL has no profile owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Its own uid only.
    Default,
    /// Every uid of its user, the system's, removed, tethering and the totals.
    DeviceSummary,
    /// Every uid.
    Device,
}

/// NetworkStatsAccess.isAccessibleToUser; the user id divides toward zero as Java's does (UID_ALL is user 0).
fn accessible(uid: i32, caller: u32, level: Level) -> bool {
    let caller = i64::from(caller);
    let uid = i64::from(uid);
    let per_user = i64::from(permission::PER_USER_RANGE);
    match level {
        Level::Device => true,
        Level::DeviceSummary => {
            uid == i64::from(permission::SYSTEM_UID)
                || uid == i64::from(UID_REMOVED)
                || uid == i64::from(UID_TETHERING)
                || uid == i64::from(UID_ALL)
                || uid / per_user == caller / per_user
        }
        Level::Default => uid == caller,
    }
}

/// The state the access checks read.
pub(crate) struct Access {
    pub(crate) packages: Arc<PackageTable>,
    pub(crate) permissions: Arc<Permissions>,
    pub(crate) app_ops: AppOps,
}

impl Access {
    fn holds(&self, uid: u32, permission: &str) -> bool {
        self.permissions.holds(uid, &[permission], false)
    }

    /// NetworkStatsAccess.checkAccessLevel. No carrier privileges (no SIM) and no device or profile owner exist here.
    fn level(&self, uid: u32, package: Option<&str>) -> binder::Result<Level> {
        if permission::app_id(uid) == permission::SYSTEM_UID
            || self.permissions.holds(uid, &NETWORK_STACK, true)
        {
            return Ok(Level::Device);
        }
        if self.usage_stats_op(uid, package)? || self.holds(uid, READ_NETWORK_USAGE_HISTORY) {
            return Ok(Level::DeviceSummary);
        }
        Ok(Level::Default)
    }

    /// NetworkStatsAccess.hasAppOpsPermission: GET_USAGE_STATS noted, PACKAGE_USAGE_STATS deciding its default.
    fn usage_stats_op(&self, uid: u32, package: Option<&str>) -> binder::Result<bool> {
        let Some(package) = package else {
            return Ok(false);
        };
        let mode = self.note(uid, app_ops::GET_USAGE_STATS, package)?;
        if mode == app_ops::DEFAULT {
            return Ok(self.holds(uid, PACKAGE_USAGE_STATS));
        }
        Ok(mode == app_ops::ALLOWED)
    }

    fn note(&self, uid: u32, op: i32, package: &str) -> binder::Result<i32> {
        let Ok(op_uid) = i32::try_from(uid) else {
            return Ok(app_ops::ERRORED);
        };
        self.app_ops.note_mode(uid, op, op_uid, package)
    }

    /// LocationPermissionChecker.checkCallersLocationPermission: ACCESS_FINE_LOCATION and its app op; a caller naming no package notes nothing and is refused.
    fn may_locate(&self, uid: u32, package: Option<&str>) -> binder::Result<bool> {
        let Some(package) = package else {
            return Ok(false);
        };
        Ok(self.holds(uid, ACCESS_FINE_LOCATION)
            && self.note(uid, OP_FINE_LOCATION, package)? == app_ops::ALLOWED)
    }

    /// NetworkStatsService.openSessionForUsageStats: PermissionUtils.enforcePackageNameMatchesUid.
    pub(crate) fn enforce_package(&self, uid: u32, package: &str) -> binder::Result<()> {
        if self.packages.snapshot().is_same_app(package, uid) {
            return Ok(());
        }
        Err(security(
            "openSessionForUsageStats",
            format!("{package} does not belong to uid {uid}"),
        ))
    }
}

/// NetworkStatsHistory's constructor with no bucket recorded: an array per requested field.
fn empty_history(bucket_duration: i64, fields: i32) -> NetworkStatsHistory {
    let column = |field: i32| (fields & field != 0).then(Vec::new);
    NetworkStatsHistory {
        bucket_duration,
        bucket_start: Some(Vec::new()),
        active_time: column(FIELD_ACTIVE_TIME),
        rx_bytes: column(FIELD_RX_BYTES),
        rx_packets: column(FIELD_RX_PACKETS),
        tx_bytes: column(FIELD_TX_BYTES),
        tx_packets: column(FIELD_TX_PACKETS),
        operations: column(FIELD_OPERATIONS),
        total_bytes: 0,
    }
}

/// NetworkStats(end - start, capacity) with no row: every column as long as the capacity.
fn empty_stats(start: i64, end: i64, capacity: usize) -> NetworkStats {
    let ints = || Some(vec![0; capacity]);
    let longs = || Some(vec![0; capacity]);
    NetworkStats {
        elapsed_realtime: end.wrapping_sub(start),
        size: 0,
        // callers pass 1 or SUMMARY_CAPACITY
        capacity: capacity as i32,
        iface: Some(vec![None; capacity]),
        uid: ints(),
        set: ints(),
        tag: ints(),
        metered: ints(),
        roaming: ints(),
        default_network: ints(),
        rx_bytes: longs(),
        rx_packets: longs(),
        tx_bytes: longs(),
        tx_packets: longs(),
        operations: longs(),
    }
}

/// internalGetSummaryForNetwork: one row for every uid, set and state, its counters the empty history's zeros.
fn network_total(start: i64, end: i64) -> NetworkStats {
    NetworkStats {
        size: 1,
        uid: Some(vec![UID_ALL]),
        set: Some(vec![ALL]),
        tag: Some(vec![TAG_NONE]),
        metered: Some(vec![ALL]),
        roaming: Some(vec![ALL]),
        default_network: Some(vec![ALL]),
        ..empty_stats(start, end, 1)
    }
}

struct Session {
    access: Arc<Access>,
    /// mCallingUid: the opener.
    uid: u32,
    package: Option<String>,
    /// mAccessLevel, decided at open.
    level: Level,
}

impl Interface for Session {}

/// The session binder of the calling process, `package` the one it named (openSession names none).
pub(crate) fn open(
    access: &Arc<Access>,
    package: Option<&str>,
) -> binder::Result<Strong<dyn INetworkStatsSession>> {
    let uid = ThreadState::get_calling_uid();
    let session = Session {
        level: access.level(uid, package)?,
        access: Arc::clone(access),
        uid,
        package: package.map(str::to_owned),
    };
    Ok(BnNetworkStatsSession::new_binder(
        session,
        BinderFeatures::default(),
    ))
}

impl Session {
    /// enforceTemplatePermissions: querying by Wi-Fi network key tells where the device has been.
    fn template(&self, method: &str, template: Option<&NetworkTemplate>) -> binder::Result<()> {
        let template = non_null(method, template)?;
        let keyed = template
            .wifi_network_keys
            .as_ref()
            .is_some_and(|keys| !keys.is_empty());
        if keyed
            && template.match_rule != MATCH_TEST
            && !self
                .access
                .may_locate(ThreadState::get_calling_uid(), self.package.as_deref())?
        {
            return Err(security(
                method,
                // AOSP's words, the missing space included
                "Access fine location is required when querying with wifi network keys, make sure the app has the necessarypermissions and the location toggle is on.",
            ));
        }
        Ok(())
    }

    /// NetworkStatsCollection.getHistory's access check, before it reads anything.
    fn enforce_uid(&self, method: &str, uid: i32) -> binder::Result<()> {
        if accessible(uid, self.uid, self.level) {
            return Ok(());
        }
        Err(security(
            method,
            format!(
                "Network stats history of uid {uid} is forbidden for caller {}",
                self.uid
            ),
        ))
    }

    fn history(
        &self,
        method: &str,
        uid: i32,
        bucket: i64,
        fields: i32,
    ) -> binder::Result<Option<NetworkStatsHistory>> {
        self.enforce_uid(method, uid)?;
        atl_diag::answered(SESSION, &format!("{method} (no traffic recorded)"));
        Ok(Some(empty_history(bucket, fields)))
    }

    /// The network-wide summary reads the history of UID_ALL, so it throws for a caller confined to its own uid.
    fn network_summary(
        &self,
        method: &str,
        template: Option<&NetworkTemplate>,
        start: i64,
        end: i64,
    ) -> binder::Result<Option<NetworkStats>> {
        self.template(method, template)?;
        self.enforce_uid(method, UID_ALL)?;
        atl_diag::answered(SESSION, &format!("{method} (no traffic recorded)"));
        Ok(Some(network_total(start, end)))
    }

    /// NetworkStatsCollection.getSummary: rows of other uids are filtered, not refused.
    fn uid_summary(
        &self,
        method: &str,
        template: Option<&NetworkTemplate>,
        start: i64,
        end: i64,
    ) -> binder::Result<Option<NetworkStats>> {
        self.template(method, template)?;
        atl_diag::answered(SESSION, &format!("{method} (no traffic recorded)"));
        Ok(Some(empty_stats(start, end, SUMMARY_CAPACITY)))
    }
}

impl INetworkStatsSession for Session {
    fn r#getDeviceSummaryForNetwork(
        &self,
        template: Option<&NetworkTemplate>,
        start: i64,
        end: i64,
    ) -> binder::Result<Option<NetworkStats>> {
        self.network_summary("getDeviceSummaryForNetwork", template, start, end)
    }

    fn r#getSummaryForNetwork(
        &self,
        template: Option<&NetworkTemplate>,
        start: i64,
        end: i64,
    ) -> binder::Result<Option<NetworkStats>> {
        self.network_summary("getSummaryForNetwork", template, start, end)
    }

    fn r#getHistoryForNetwork(
        &self,
        template: Option<&NetworkTemplate>,
        fields: i32,
    ) -> binder::Result<Option<NetworkStatsHistory>> {
        const METHOD: &str = "getHistoryForNetwork";
        self.template(METHOD, template)?;
        self.history(METHOD, UID_ALL, XT_BUCKET_MS, fields)
    }

    fn r#getHistoryIntervalForNetwork(
        &self,
        template: Option<&NetworkTemplate>,
        fields: i32,
        _start: i64,
        _end: i64,
    ) -> binder::Result<Option<NetworkStatsHistory>> {
        const METHOD: &str = "getHistoryIntervalForNetwork";
        self.template(METHOD, template)?;
        self.history(METHOD, UID_ALL, XT_BUCKET_MS, fields)
    }

    fn r#getSummaryForAllUid(
        &self,
        template: Option<&NetworkTemplate>,
        start: i64,
        end: i64,
        _include_tags: bool,
    ) -> binder::Result<Option<NetworkStats>> {
        self.uid_summary("getSummaryForAllUid", template, start, end)
    }

    fn r#getTaggedSummaryForAllUid(
        &self,
        template: Option<&NetworkTemplate>,
        start: i64,
        end: i64,
    ) -> binder::Result<Option<NetworkStats>> {
        self.uid_summary("getTaggedSummaryForAllUid", template, start, end)
    }

    fn r#getHistoryForUid(
        &self,
        template: Option<&NetworkTemplate>,
        uid: i32,
        _set: i32,
        _tag: i32,
        fields: i32,
    ) -> binder::Result<Option<NetworkStatsHistory>> {
        const METHOD: &str = "getHistoryForUid";
        self.template(METHOD, template)?;
        self.history(METHOD, uid, UID_BUCKET_MS, fields)
    }

    fn r#getHistoryIntervalForUid(
        &self,
        template: Option<&NetworkTemplate>,
        uid: i32,
        _set: i32,
        tag: i32,
        fields: i32,
        _start: i64,
        _end: i64,
    ) -> binder::Result<Option<NetworkStatsHistory>> {
        const METHOD: &str = "getHistoryIntervalForUid";
        self.template(METHOD, template)?;
        if tag != TAG_NONE && i64::from(uid) != i64::from(ThreadState::get_calling_uid()) {
            return Err(security(
                METHOD,
                format!(
                    "Calling package {} cannot access tag information from a different uid",
                    self.package.as_deref().unwrap_or("null")
                ),
            ));
        }
        self.history(METHOD, uid, UID_BUCKET_MS, fields)
    }

    fn r#getRelevantUids(&self) -> binder::Result<Option<Vec<i32>>> {
        atl_diag::answered(SESSION, "getRelevantUids (no traffic recorded)");
        Ok(Some(Vec::new()))
    }

    /// Drops AOSP's cached collections; there are none.
    fn r#close(&self) -> binder::Result<()> {
        atl_diag::answered(SESSION, "close");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: u32 = 10_007;

    /// NetworkStatsAccess.isAccessibleToUser's table: DEFAULT sees its own uid only, so the totals (UID_ALL) throw for it.
    #[test]
    fn access_levels_gate_uids() {
        assert!(accessible(10_007, APP, Level::Default));
        assert!(!accessible(10_008, APP, Level::Default));
        assert!(!accessible(UID_ALL, APP, Level::Default));
        for uid in [UID_ALL, UID_REMOVED, UID_TETHERING, 1000, 10_008] {
            assert!(accessible(uid, APP, Level::DeviceSummary), "{uid}");
        }
        // user 1's app is invisible to a user 0 summary holder
        assert!(!accessible(110_007, APP, Level::DeviceSummary));
        assert!(accessible(110_007, APP, Level::Device));
    }

    /// FIELD_RX_BYTES | FIELD_TX_BYTES keeps those two arrays and bucketStart; the others are null on the wire.
    #[test]
    fn empty_history_keeps_the_requested_fields() {
        let history = empty_history(XT_BUCKET_MS, 0x02 | 0x08);
        assert_eq!(history.bucket_start, Some(Vec::new()));
        assert_eq!(history.rx_bytes, Some(Vec::new()));
        assert_eq!(history.tx_bytes, Some(Vec::new()));
        assert_eq!(history.active_time, None);
        assert_eq!(history.rx_packets, None);
        assert_eq!(history.tx_packets, None);
        assert_eq!(history.operations, None);
        assert_eq!(history.bucket_duration, 3_600_000);
    }

    /// The network total is one all-uids row of zeros over the queried span; the per-uid summary has no row and AOSP's 24 slots.
    #[test]
    fn empty_summaries_have_aosp_shapes() {
        let total = network_total(1_000, 5_000);
        assert_eq!(
            (total.elapsed_realtime, total.size, total.capacity),
            (4_000, 1, 1)
        );
        assert_eq!(total.uid, Some(vec![-1]));
        assert_eq!(total.tag, Some(vec![0]));
        assert_eq!(total.iface, Some(vec![None]));
        assert_eq!(total.rx_bytes, Some(vec![0]));
        let uids = empty_stats(1_000, 5_000, SUMMARY_CAPACITY);
        assert_eq!((uids.size, uids.capacity), (0, 24));
        assert_eq!(uids.uid.map(|v| v.len()), Some(24));
        assert_eq!(uids.operations.map(|v| v.len()), Some(24));
    }
}
