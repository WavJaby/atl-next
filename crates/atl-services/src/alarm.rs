// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `alarm` service (Context.ALARM_SERVICE): IAlarmManager. Set alarms are held in a table (alarm_table.rs) and delivered when due (the platform's `AlarmTimers`, atl-platform-host): an operation is sent through its IIntentSender (pending_intent.rs), a listener gets doAlarm with a completion callback, which AlarmManager's ListenerWrapper reports completion through (AlarmManager.java:371-386).
//! One thread waits on the timers, takes the due alarms under the table lock and delivers them outside it. Every change to the table re-arms the timers under that same lock, so the timers always hold the table's earliest triggers.
//! A _WAKEUP type delivers like its non-wakeup type: a desktop program does not wake the machine from suspend. An inexact alarm fires at its trigger (the window start); nothing is batched.
//! An exact PendingIntent alarm at targetSdk S+ needs USE_EXACT_ALARM (install-time grant) or SCHEDULE_EXACT_ALARM (privileged grant at T+, the op's default below T), or an exempt caller: else SecurityException (set, AlarmManagerService.java:2794-2808).
//! A prioritized alarm (FLAG_PRIORITIZE, kept for a non-core caller) needs SCHEDULE_PRIORITIZED_ALARM (signature|privileged, install-time), listener or operation: else SecurityException (setImpl, AlarmManagerService.java:2752-2755).
//! Exempt: core uids and the full power-save allowlist (device_idle.rs `PowerSaveAllowlist`). Not modelled: SystemUI's uid, the user's allowlist, user-set AppOp modes, doze, battery saver, app standby, quota, app-start gating, EXTRA_ALARM_COUNT in the delivered intent (:5359), users other than 0.
//! A delivery that fails (a listener or an operation whose process is gone) is counted and dropped; no process is started for it.
//! AlarmManager.AlarmClockInfo has no codec: a non-null one is refused and counted by atl-parcelables, so no alarm clock is ever held and getNextAlarmClock answers null (AOSP would answer the user's next clock, :3703).
//! Counted UNKNOWN (the stub default): getNextWakeFromIdleTime, and setTime / setTimeZone / getConfigVersion after their permission check.

use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::app::IAlarmCompleteListener::{
    BnAlarmCompleteListener, IAlarmCompleteListener,
};
use atl_aidl::aidl::android::app::IAlarmManager::{
    BnAlarmManager, EnforcePermission, IAlarmManager,
};
use atl_aidl::mangled::_7_android_3_app_14_IAlarmListener as IAlarmListener;
use atl_parcelables::android::app::AlarmManager_AlarmClockInfo as AlarmClockInfo;
use atl_parcelables::android::app::PendingIntent;
use atl_parcelables::android::os::{Bundle, WorkSource};
use atl_parcelables::codecs::android::os::Bundle::Value;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::activity::log;
use crate::alarm_table::{
    Alarm, AlarmTable, Clock, ELAPSED_REALTIME, FLAG_ALLOW_WHILE_IDLE,
    FLAG_ALLOW_WHILE_IDLE_COMPAT, FLAG_PRIORITIZE, IdleOptions, RTC_WAKEUP, idle_options,
};
use crate::device_idle::PowerSaveAllowlist;
use crate::packages::PackageRecord;
use crate::packages::PackageTable;
use crate::packages::Permissions;
use crate::pending_intent;
use crate::uid_state;
use atl_platform_host::{AlarmTimers, PlatformAlarmTimers};
use atl_services_types::{app_ops, permission};

/// The interface name counters use.
const INTERFACE: &str = "IAlarmManager";

/// AlarmManagerService.Constants: DEFAULT_MIN_INTERVAL = 60 * 1000, DEFAULT_MAX_INTERVAL = 365 * INTERVAL_DAY (:726-727).
const INTERVAL_DAY_MS: i64 = 24 * 60 * 60 * 1000;
const MIN_INTERVAL_MS: i64 = 60 * 1000;
const MAX_INTERVAL_MS: i64 = 365 * INTERVAL_DAY_MS;

/// AlarmManager.java :291 ENABLE_USE_EXACT_ALARM and :301 SCHEDULE_EXACT_ALARM_DENIED_BY_DEFAULT (targetSdk T); :266 REQUIRE_EXACT_ALARM_PERMISSION is targetSdk S (uid_state::SDK_S).
const SDK_T: i32 = 33;
/// The targetSdk a package the services do not know reads as: the platform's own (the set path's rule).
pub(crate) const SDK_CURRENT: i32 = 36;
/// AppOpsManager.OP_SCHEDULE_EXACT_ALARM (app_ops.rs row 107).
const OP_SCHEDULE_EXACT_ALARM: i32 = 107;
const USE_EXACT_ALARM: &str = "android.permission.USE_EXACT_ALARM";
const SCHEDULE_EXACT_ALARM: &str = "android.permission.SCHEDULE_EXACT_ALARM";
const SCHEDULE_PRIORITIZED_ALARM: &str = "android.permission.SCHEDULE_PRIORITIZED_ALARM";

/// Keys are binders: a PendingIntent by its IIntentSender's, a listener by its own (PendingIntent.equals and the listener compare these).
type Table = AlarmTable<SpIBinder, SpIBinder>;

struct Inner {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    power_save: Arc<PowerSaveAllowlist>,
    table: Mutex<Table>,
    timers: PlatformAlarmTimers,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The caller is `package`'s uid, or system / root (notification.rs's rule). AlarmManagerService compares the package's uid (:2694, :2918).
    fn owns(&self, uid: u32, package: &str) -> bool {
        permission::is_system_or_root(uid) || self.packages.snapshot().is_same_app(package, uid)
    }

    /// Arms the timers to the table's earliest trigger on each clock. Called with the table lock held, so the arms follow the table's order.
    fn rearm(&self, table: &Table) {
        if let Err(e) = self.timers.arm(
            table.next_due(Clock::Boottime),
            table.next_due(Clock::Realtime),
        ) {
            atl_diag::refused(INTERFACE, "timer arm failed");
            log(format_args!("alarm: timer arm: {e}"));
        }
    }

    /// hasUseExactAlarmInternal (:2627): ENABLE_USE_EXACT_ALARM (targetSdk T) and USE_EXACT_ALARM held. Install-time: a normal permission the package requests; system and root hold everything.
    fn has_use_exact(&self, uid: u32, target: i32) -> bool {
        target >= SDK_T && self.permissions.holds(uid, &[USE_EXACT_ALARM], false)
    }

    /// hasScheduleExactAlarmInternal (:2633-2656): the package requests it (the candidate set) at targetSdk S+. At T+ the permission itself, which only privileged packages hold;
    /// below T the op's mode, where the default is allowed.
    fn has_schedule_exact(&self, uid: u32, record: Option<&PackageRecord>) -> bool {
        let Some(p) = record else {
            return false;
        };
        let target = p.app().target_sdk_version;
        if !exact_change(target) || !p.requested_permissions().any(|r| r == SCHEDULE_EXACT_ALARM) {
            return false;
        }
        if target >= SDK_T {
            self.permissions.holds(uid, &[SCHEDULE_EXACT_ALARM], false)
        } else {
            matches!(
                app_ops::mode(OP_SCHEDULE_EXACT_ALARM, |perm| self
                    .permissions
                    .runtime_grant(uid, perm)),
                Some(app_ops::DEFAULT | app_ops::ALLOWED)
            )
        }
    }
}

/// isExactAlarmChangeEnabled (REQUIRE_EXACT_ALARM_PERMISSION, AlarmManager.java :266): the exact-alarm permission applies from targetSdk S.
fn exact_change(target: i32) -> bool {
    target >= uid_state::SDK_S
}

/// isExemptFromExactAlarmPermissionNoLock (:2670): core uids (UserHandle.isCore) and apps on DeviceIdleController.isAppOnWhitelist, which reads the full list, not except-idle.
fn exempt(power_save: &PowerSaveAllowlist, uid: u32) -> bool {
    permission::sees_all_packages(uid) || power_save.contains_full_app_id(uid)
}

/// The flags of an exact alarm that passed by exemption alone: allow-while-idle drops to the lower quota (setImpl lowerQuota, :2820-2825).
fn exempt_flags(flags: i32) -> i32 {
    if flags & FLAG_ALLOW_WHILE_IDLE != 0 {
        (flags & !FLAG_ALLOW_WHILE_IDLE) | FLAG_ALLOW_WHILE_IDLE_COMPAT
    } else {
        flags
    }
}

fn cannot_query(uid: u32, method: &str, package: &str) -> Status {
    Status::new_exception_str(
        ExceptionCode::SECURITY,
        Some(format!(
            "Uid {uid} cannot query {method} for package {package}"
        )),
    )
}

struct AlarmService(Arc<Inner>);

impl Interface for AlarmService {}

/// A call that names no package is malformed: AlarmManager always passes its op package. Refused and counted.
fn named<'a>(package: Option<&'a str>, method: &str) -> binder::Result<&'a str> {
    package.ok_or_else(|| {
        atl_diag::refused(INTERFACE, &format!("{method} (no package)"));
        Status::new_exception_str(
            ExceptionCode::ILLEGAL_ARGUMENT,
            Some(format!("{method}: no package")),
        )
    })
}

fn not_owner(package: &str, uid: u32) -> Status {
    Status::new_exception_str(
        ExceptionCode::SECURITY,
        Some(format!(
            "Package {package} does not belong to the calling uid {uid}"
        )),
    )
}

/// setImpl's interval check (AlarmManagerService.java:2173-2186): a positive interval under the minimum is raised to it, one over the maximum is lowered.
fn clamp_interval(interval: i64) -> i64 {
    if interval > 0 && interval < MIN_INTERVAL_MS {
        MIN_INTERVAL_MS
    } else if interval > MAX_INTERVAL_MS {
        MAX_INTERVAL_MS
    } else {
        interval
    }
}

impl IAlarmManager for AlarmService {
    /// @EnforcePermission (setTime, setTimeZone, getConfigVersion): root / system, or a caller whose install-time grants hold the permissions (Permissions::holds, rule A).
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .0
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    /// set (:2684): the caller must be the package's uid, and a repeating alarm takes no listener (:2701). Neither or both of operation and listener is dropped (setImpl:2156). Stored under its key, replacing the alarm that key held (setImplLocked:2271), and the timers re-armed.
    #[allow(clippy::too_many_arguments)]
    fn r#set(
        &self,
        calling_package: Option<&str>,
        kind: i32,
        trigger_at_time: i64,
        window_length: i64,
        interval: i64,
        flags: i32,
        operation: Option<&PendingIntent>,
        listener: Option<&Strong<dyn IAlarmListener>>,
        _listener_tag: Option<&str>,
        _work_source: Option<&WorkSource>,
        _alarm_clock: Option<&AlarmClockInfo>,
    ) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let package = named(calling_package, "set")?;
        if !self.0.owns(uid, package) {
            return Err(not_owner(package, uid));
        }
        if interval != 0 && listener.is_some() {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("Repeating alarms cannot use AlarmReceivers".to_owned()),
            ));
        }
        if operation.is_some() == listener.is_some() {
            atl_diag::refused(
                INTERFACE,
                "set (operation and listener both or neither: dropped)",
            );
            return Ok(());
        }
        if !(RTC_WAKEUP..=ELAPSED_REALTIME).contains(&kind) {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("Invalid alarm type {kind}")),
            ));
        }
        // setImpl's idleOptions (AlarmManagerService :2735-2820): a core caller's allow-while-idle and prioritize are cleared (:2735-2748, UserHandle.isCore);
        // a package the services do not know reads as the current targetSdk
        let core = permission::sees_all_packages(uid);
        let packages = self.0.packages.snapshot();
        let record = packages.by_name(package);
        let target = record.map_or(SDK_CURRENT, |p| p.app().target_sdk_version);
        let prioritized = flags & FLAG_PRIORITIZE != 0 && !core;
        // :2752-2755: FLAG_PRIORITIZE left after the core clear needs SCHEDULE_PRIORITIZED_ALARM (signature|privileged, install-time), for a listener as for an operation.
        // Context.enforcePermission's message (ContextImpl.enforce)
        if prioritized
            && !self
                .0
                .permissions
                .holds(uid, &[SCHEDULE_PRIORITIZED_ALARM], false)
        {
            atl_diag::refused(
                INTERFACE,
                "set prioritized (no SCHEDULE_PRIORITIZED_ALARM: SecurityException)",
            );
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "AlarmManager.setPrioritized: uid {uid} does not have {SCHEDULE_PRIORITIZED_ALARM}."
                )),
            ));
        }
        // needsPermission (:2794-2820): an exact PendingIntent alarm at targetSdk S+ needs USE_EXACT_ALARM or SCHEDULE_EXACT_ALARM, else an exempt caller, which takes
        // no exact grant (:2818). A listener or a prioritized alarm needs none.
        let exact = window_length == 0;
        let mut by_exemption = false;
        let exact_grant = if operation.is_some() && exact && !prioritized && exact_change(target) {
            if self.0.has_use_exact(uid, target) || self.0.has_schedule_exact(uid, record) {
                true
            } else if exempt(&self.0.power_save, uid) {
                by_exemption = true;
                false
            } else {
                atl_diag::refused(
                    INTERFACE,
                    "set exact (no SCHEDULE_EXACT_ALARM or USE_EXACT_ALARM: SecurityException)",
                );
                return Err(Status::new_exception_str(
                    ExceptionCode::SECURITY,
                    Some(format!(
                        "Caller {package} needs to hold {SCHEDULE_EXACT_ALARM} or {USE_EXACT_ALARM} to set exact alarms."
                    )),
                ));
            }
        } else {
            exact
        };
        let idle = operation
            .is_some()
            .then(|| {
                idle_options(
                    exact_grant,
                    flags & FLAG_ALLOW_WHILE_IDLE != 0 && !core,
                    prioritized,
                    exact_change(target),
                )
            })
            .flatten();
        let flags = if by_exemption {
            exempt_flags(flags)
        } else {
            flags
        };
        let mut table = self.0.lock();
        table.set(Alarm {
            uid,
            package: package.to_owned(),
            kind,
            trigger: trigger_at_time.max(0),
            window: window_length,
            interval: clamp_interval(interval),
            flags,
            idle,
            operation: operation.map(|p| p.target.clone()),
            listener: listener.map(|l| l.as_binder()),
        });
        self.0.rearm(&table);
        atl_diag::answered(INTERFACE, "set (delivered when due)");
        Ok(())
    }

    /// remove (:2900): by operation, else by listener; neither is nothing. Counted whether or not it dropped an alarm.
    fn r#remove(
        &self,
        operation: Option<&PendingIntent>,
        listener: Option<&Strong<dyn IAlarmListener>>,
    ) -> binder::Result<()> {
        let operation = operation.map(|p| p.target.clone());
        let listener = listener.map(|l| l.as_binder());
        let mut table = self.0.lock();
        table.remove(operation.as_ref(), listener.as_ref());
        self.0.rearm(&table);
        atl_diag::answered(INTERFACE, "remove");
        Ok(())
    }

    /// removeAll (:2911): the caller's own package only. The system uid answers nothing (AOSP wtfs and returns, :2913-2916).
    fn r#removeAll(&self, calling_package: Option<&str>) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let package = named(calling_package, "removeAll")?;
        if uid == permission::SYSTEM_UID {
            return Ok(());
        }
        if !self.0.owns(uid, package) {
            return Err(not_owner(package, uid));
        }
        let mut table = self.0.lock();
        table.remove_all(uid, package);
        self.0.rearm(&table);
        atl_diag::answered(INTERFACE, "removeAll");
        Ok(())
    }

    /// getNextAlarmClock (:2936): null. No alarm clock is ever held (module doc), and AOSP answers null for a user with none (getNextAlarmClockImpl :3703).
    fn r#getNextAlarmClock(&self, _user_id: i32) -> binder::Result<Option<AlarmClockInfo>> {
        atl_diag::answered(INTERFACE, "getNextAlarmClock (null)");
        Ok(None)
    }

    /// canScheduleExactAlarms (:2839): the package's own uid only, else SecurityException. True below S, for an exempt caller, or with either permission (the set gate's own rights).
    fn r#canScheduleExactAlarms(&self, package_name: Option<&str>) -> binder::Result<bool> {
        let uid = ThreadState::get_calling_uid();
        let package = named(package_name, "canScheduleExactAlarms")?;
        let packages = self.0.packages.snapshot();
        if !packages.is_same_app(package, uid) {
            return Err(cannot_query(uid, "canScheduleExactAlarms", package));
        }
        let record = packages.by_name(package);
        let target = record.map_or(SDK_CURRENT, |p| p.app().target_sdk_version);
        let answer = !exact_change(target)
            || self.0.has_use_exact(uid, target)
            || self.0.has_schedule_exact(uid, record)
            || exempt(&self.0.power_save, uid);
        atl_diag::answered(INTERFACE, "canScheduleExactAlarms");
        Ok(answer)
    }

    /// hasScheduleExactAlarm (:2856), user 0 only: the package's own uid or a core caller. An unknown package is false to a core caller, refused to any other.
    fn r#hasScheduleExactAlarm(
        &self,
        package_name: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<bool> {
        let uid = ThreadState::get_calling_uid();
        let package = named(package_name, "hasScheduleExactAlarm")?;
        let packages = self.0.packages.snapshot();
        let caller_is_core = permission::sees_all_packages(uid);
        let answer = match packages.by_name(package) {
            Some(p) if p.uid == uid || caller_is_core => self.0.has_schedule_exact(p.uid, Some(p)),
            Some(_) => return Err(cannot_query(uid, "hasScheduleExactAlarm", package)),
            None if caller_is_core => false,
            None => return Err(cannot_query(uid, "hasScheduleExactAlarm", package)),
        };
        atl_diag::answered(INTERFACE, "hasScheduleExactAlarm");
        Ok(answer)
    }
}

/// The timer thread (module doc): the due alarms are taken and the timers re-armed under the table lock, then the due ones are delivered with no lock held.
fn run(inner: Arc<Inner>) {
    loop {
        if let Err(e) = inner.timers.wait() {
            atl_diag::refused(INTERFACE, "timer wait failed: alarms stop");
            log(format_args!("alarm: timer wait: {e}"));
            return;
        }
        let due = {
            let mut table = inner.lock();
            let due = table.take_due(atl_platform_host::now());
            inner.rearm(&table);
            due
        };
        for alarm in &due {
            if let Some(operation) = &alarm.operation {
                send(operation, alarm.idle);
            } else if let Some(listener) = &alarm.listener {
                do_alarm(listener);
            }
        }
    }
}

/// PendingIntent.send with no intent (AlarmManagerService's mPendingIntent.send, with getAlarmOperationBundle's options): the record's request intent through IIntentSender.send,
/// in-process as the services (pending_intent.rs send_in_process).
fn send(operation: &SpIBinder, idle: Option<IdleOptions>) {
    let result = pending_intent::send_in_process(operation, &operation_options(idle));
    match result {
        Ok(()) => {
            atl_diag::sent(INTERFACE, "alarm operation");
        }
        Err(e) => {
            atl_diag::refused(INTERFACE, "alarm operation dropped");
            log(format_args!("alarm: operation: {e}"));
        }
    }
}

/// The Bundle an alarm's send carries (AlarmManagerService.getAlarmOperationBundle): the alarm flag on every send (makeBasicAlarmBroadcastOptions :353), and the temp allowlist
/// setImpl gave it (pending_intent.rs reads both back).
fn operation_options(idle: Option<IdleOptions>) -> Bundle {
    let mut entries = vec![(
        pending_intent::KEY_FLAGS.to_owned(),
        Value::Int(pending_intent::FLAG_IS_ALARM_BROADCAST),
    )];
    if let Some(idle) = idle {
        entries.push((
            pending_intent::KEY_TEMP_DURATION.to_owned(),
            Value::Long(idle.duration_ms),
        ));
        entries.push((
            pending_intent::KEY_TEMP_TYPE.to_owned(),
            Value::Int(idle.kind),
        ));
        entries.push((
            pending_intent::KEY_TEMP_REASON_CODE.to_owned(),
            Value::Int(idle.reason),
        ));
        // mOptsWithFgs / mOptsWithoutFgs carry the empty reason string (AlarmManagerService :881-889)
        entries.push((
            pending_intent::KEY_TEMP_REASON.to_owned(),
            Value::String(Some(String::new())),
        ));
    }
    Bundle::from_entries(entries)
}

/// OnAlarmListener's delivery (IAlarmListener.doAlarm, oneway): the app's onAlarm runs on its executor, then alarmComplete comes back to Completion.
fn do_alarm(listener: &SpIBinder) {
    let result = match listener.clone().into_interface::<dyn IAlarmListener>() {
        Ok(listener) => {
            let completion =
                BnAlarmCompleteListener::new_binder(Completion, BinderFeatures::default());
            listener.r#doAlarm(Some(&completion))
        }
        Err(e) => Err(e.into()),
    };
    match result {
        Ok(()) => {
            atl_diag::sent(INTERFACE, "doAlarm");
        }
        Err(e) => {
            atl_diag::refused(INTERFACE, "alarm listener dropped");
            log(format_args!("alarm: listener: {e}"));
        }
    }
}

/// The completion callback each doAlarm is handed. Nothing waits on it: no wake lock is held (module doc), so it only counts.
struct Completion;

impl Interface for Completion {}

impl IAlarmCompleteListener for Completion {
    fn r#alarmComplete(&self, _who: Option<&SpIBinder>) -> binder::Result<()> {
        atl_diag::answered(INTERFACE, "alarmComplete");
        Ok(())
    }
}

/// The service's binder, for `addService`: the packages decide who owns a package name, the permissions the @EnforcePermission methods. Starts the timer thread (one per service).
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    power_save: Arc<PowerSaveAllowlist>,
) -> SpIBinder {
    let timers = PlatformAlarmTimers::create().expect("alarm timers");
    let inner = Arc::new(Inner {
        packages,
        permissions,
        power_save,
        table: Mutex::new(AlarmTable::default()),
        timers,
    });
    let timer_inner = Arc::clone(&inner);
    std::thread::Builder::new()
        .name("alarm-timer".to_owned())
        .spawn(move || run(timer_inner))
        .expect("alarm timer thread");
    BnAlarmManager::new_binder(AlarmService(inner), BinderFeatures::default()).as_binder()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::packages::{Packages, fixture};

    /// A system app on the full list is exempt; one on except-idle only, or on neither, is not.
    #[test]
    fn only_the_full_power_save_list_exempts() {
        let uid = |n| permission::FIRST_APPLICATION_UID + n;
        let system = |name: &str, n| {
            let mut p = fixture::record(name);
            p.uid = uid(n);
            if let Some(app) = p.info.application_info.as_mut() {
                // ApplicationInfo.FLAG_SYSTEM
                app.flags |= 1;
            }
            p
        };
        let packages = Packages::new(
            vec![
                system("a.full", 1),
                system("a.idle", 2),
                system("a.none", 3),
            ],
            Default::default(),
        );
        let list = PowerSaveAllowlist::resolve(
            &packages,
            &BTreeSet::from(["a.full".to_owned()]),
            &BTreeSet::from(["a.idle".to_owned()]),
        );
        assert!(exempt(&list, uid(1)));
        assert!(!exempt(&list, uid(2)));
        assert!(!exempt(&list, uid(3)));
    }

    /// FLAG_ALLOW_WHILE_IDLE (4) becomes _COMPAT (32); FLAG_STANDALONE (1) stays.
    #[test]
    fn exempt_alarm_takes_the_lower_quota() {
        assert_eq!(exempt_flags(5), 33);
        assert_eq!(exempt_flags(1), 1);
    }
}
