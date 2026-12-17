// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `legacy_permission` service: LegacyPermissionManagerService, which SystemServer always starts. Its two access checks (device identifiers, phone number) are the one answer both this binder and `device_identifiers` (TelephonyPermissions reaches it through `LegacyPermissionManager`) give.
//! The device / profile owner step is absent: this build has no device owner or profile owner, so `DevicePolicyManager.hasDeviceIdentifierAccess` is false for every package.
//! The default-permission grants (carrier apps, IMS, telephony data, LUI, carrier service) are for the system or the phone process only; any other caller gets AOSP's SecurityException, and a permitted caller's grant is counted unimplemented (no telephony exists to ask).

use std::sync::Arc;

use atl_aidl::aidl::android::permission::ILegacyPermissionManager::{
    BnLegacyPermissionManager, ILegacyPermissionManager,
};
use atl_services_types::{app_ops, permission};
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, ThreadState,
};

use crate::appops::AppOps;
use crate::packages::{PackageTable, Permissions};

const INTERFACE: &str = "ILegacyPermissionManager";
const READ_PRIVILEGED_PHONE_STATE: &str = "android.permission.READ_PRIVILEGED_PHONE_STATE";
const READ_PHONE_STATE: &str = "android.permission.READ_PHONE_STATE";
const READ_PHONE_NUMBERS: &str = "android.permission.READ_PHONE_NUMBERS";
const READ_SMS: &str = "android.permission.READ_SMS";
/// AppOpsManager.OP_READ_SMS, OP_WRITE_SMS, OP_READ_PHONE_STATE, OP_READ_PHONE_NUMBERS, OP_READ_DEVICE_IDENTIFIERS.
const OP_READ_SMS: i32 = 14;
const OP_WRITE_SMS: i32 = 15;
const OP_READ_PHONE_STATE: i32 = 51;
const OP_READ_PHONE_NUMBERS: i32 = 65;
const OP_READ_DEVICE_IDENTIFIERS: i32 = 89;
/// PackageManager.PERMISSION_GRANTED / PERMISSION_DENIED, and AppOpsManager.MODE_IGNORED (what a granted permission with a refused app-op answers).
const GRANTED: i32 = 0;
const DENIED: i32 = -1;
const MODE_IGNORED: i32 = 1;
/// Build.VERSION_CODES.Q.
const VERSION_CODES_Q: i32 = 29;
/// Process.PHONE_UID.
const PHONE_UID: u32 = 1001;

/// A binder caller or an identity to check: `(uid, pid)`.
#[derive(Clone, Copy)]
pub struct Subject {
    pub uid: u32,
    pub pid: i32,
}

pub struct LegacyPermission {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
}

impl LegacyPermission {
    pub fn new(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        app_ops: AppOps,
    ) -> Self {
        LegacyPermission {
            packages,
            permissions,
            app_ops,
        }
    }

    /// verifyCallerCanCheckAccess: an app asks only about itself, and a package of an app uid must be that uid's (security bug 193441322). SecurityException otherwise.
    fn verify_caller(
        &self,
        caller: Subject,
        package: Option<&str>,
        message: &str,
        about: Subject,
    ) -> binder::Result<()> {
        let from_app = permission::app_id(caller.uid) >= permission::FIRST_APPLICATION_UID;
        let mut report = from_app && (caller.uid != about.uid || caller.pid != about.pid);
        if let Some(package) = package
            && permission::app_id(about.uid) >= permission::FIRST_APPLICATION_UID
            && !self.packages.snapshot().is_same_app(package, about.uid)
        {
            report = true;
        }
        if !report {
            return Ok(());
        }
        let response = format!(
            "Calling uid {}, pid {} cannot access for package {} (uid={}, pid={}): {message}",
            caller.uid,
            caller.pid,
            package.unwrap_or("null"),
            about.uid,
            about.pid,
        );
        Err(security("verifyCallerCanCheckAccess", response))
    }

    /// noteOpNoThrow as the system (the service clears the caller's identity around it, or is called by system_server itself): a failed note is MODE_ERRORED. Nothing is recorded.
    fn note(&self, op: i32, uid: u32, package: &str) -> i32 {
        self.app_ops
            .note_mode(
                permission::SYSTEM_UID,
                op,
                i32::try_from(uid).unwrap_or(i32::MAX),
                package,
            )
            .unwrap_or(app_ops::ERRORED)
    }

    /// `checkDeviceIdentifierAccess(package, message, featureId, pid, uid)` asked by `caller`: Ok(true) = PERMISSION_GRANTED.
    pub fn check_device_identifier_access(
        &self,
        caller: Subject,
        package: Option<&str>,
        message: &str,
        about: Subject,
    ) -> binder::Result<bool> {
        self.verify_caller(caller, package, message, about)?;
        let app_id = permission::app_id(about.uid);
        if app_id == permission::SYSTEM_UID || app_id == permission::ROOT_UID {
            return Ok(true);
        }
        if self
            .permissions
            .holds(about.uid, &[READ_PRIVILEGED_PHONE_STATE], false)
        {
            return Ok(true);
        }
        Ok(package.is_some_and(|package| {
            self.note(OP_READ_DEVICE_IDENTIFIERS, about.uid, package) == app_ops::ALLOWED
        }))
    }

    /// checkPermissionAndAppop: DENIED without the permission (when one is named), IGNORED when the app-op is not allowed, else GRANTED.
    fn permission_and_appop(
        &self,
        package: &str,
        permission: Option<&str>,
        op: i32,
        uid: u32,
    ) -> i32 {
        if permission.is_some_and(|p| !self.permissions.holds(uid, &[p], false)) {
            return DENIED;
        }
        if self.note(op, uid, package) == app_ops::ALLOWED {
            GRANTED
        } else {
            MODE_IGNORED
        }
    }

    /// `checkPhoneNumberAccess(package, message, featureId, pid, uid)` asked by `caller`: PERMISSION_GRANTED, PERMISSION_DENIED or MODE_IGNORED (READ_PHONE_STATE granted below R but its app-op refused).
    pub fn check_phone_number_access(
        &self,
        caller: Subject,
        package: Option<&str>,
        message: &str,
        about: Subject,
    ) -> binder::Result<i32> {
        self.verify_caller(caller, package, message, about)?;
        if self
            .permissions
            .holds(about.uid, &[READ_PRIVILEGED_PHONE_STATE], false)
        {
            return Ok(GRANTED);
        }
        let Some(package) = package else {
            return Ok(DENIED);
        };
        let uid = about.uid;
        let pre_r = self
            .packages
            .snapshot()
            .by_name(package)
            .is_some_and(|r| r.app().target_sdk_version <= VERSION_CODES_Q);
        let mut result = DENIED;
        if pre_r {
            result = self.permission_and_appop(
                package,
                Some(READ_PHONE_STATE),
                OP_READ_PHONE_STATE,
                uid,
            );
            if result == GRANTED {
                return Ok(result);
            }
        }
        for (permission, op) in [
            (None, OP_WRITE_SMS),
            (Some(READ_PHONE_NUMBERS), OP_READ_PHONE_NUMBERS),
            (Some(READ_SMS), OP_READ_SMS),
        ] {
            if self.permission_and_appop(package, permission, op, uid) == GRANTED {
                return Ok(GRANTED);
            }
        }
        Ok(result)
    }
}

struct LegacyPermissionService {
    core: LegacyPermission,
}

impl Interface for LegacyPermissionService {}

fn caller() -> Subject {
    Subject {
        uid: ThreadState::get_calling_uid(),
        pid: ThreadState::get_calling_pid(),
    }
}

fn security(method: &str, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

fn about(pid: i32, uid: i32) -> Subject {
    Subject {
        uid: u32::try_from(uid).unwrap_or(u32::MAX),
        pid,
    }
}

fn unimplemented<T>(method: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method}"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

/// PackageManagerServiceUtils.enforceSystemOrPhoneCaller, then the grant itself: no telephony exists, so a permitted caller's grant is not done.
fn system_or_phone_grant(method: &str, name: &str) -> binder::Result<()> {
    let uid = ThreadState::get_calling_uid();
    let app_id = permission::app_id(uid);
    if app_id != permission::SYSTEM_UID && app_id != PHONE_UID {
        return Err(security(
            method,
            format!("Cannot call {name} from UID {uid}"),
        ));
    }
    unimplemented(method)
}

impl ILegacyPermissionManager for LegacyPermissionService {
    fn r#checkDeviceIdentifierAccess(
        &self,
        package_name: Option<&str>,
        message: Option<&str>,
        _calling_feature_id: Option<&str>,
        pid: i32,
        uid: i32,
    ) -> binder::Result<i32> {
        let granted = self.core.check_device_identifier_access(
            caller(),
            package_name,
            message.unwrap_or("null"),
            about(pid, uid),
        )?;
        atl_diag::answered(INTERFACE, "checkDeviceIdentifierAccess");
        Ok(if granted { GRANTED } else { DENIED })
    }

    fn r#checkPhoneNumberAccess(
        &self,
        package_name: Option<&str>,
        message: Option<&str>,
        _calling_feature_id: Option<&str>,
        pid: i32,
        uid: i32,
    ) -> binder::Result<i32> {
        let result = self.core.check_phone_number_access(
            caller(),
            package_name,
            message.unwrap_or("null"),
            about(pid, uid),
        )?;
        atl_diag::answered(INTERFACE, "checkPhoneNumberAccess");
        Ok(result)
    }

    fn r#grantDefaultPermissionsToEnabledCarrierApps(
        &self,
        _package_names: Option<&[Option<String>]>,
        _user_id: i32,
    ) -> binder::Result<()> {
        system_or_phone_grant(
            "grantDefaultPermissionsToEnabledCarrierApps",
            "grantPermissionsToEnabledCarrierApps",
        )
    }

    fn r#grantDefaultPermissionsToEnabledImsServices(
        &self,
        _package_names: Option<&[Option<String>]>,
        _user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "grantDefaultPermissionsToEnabledImsServices";
        system_or_phone_grant(METHOD, METHOD)
    }

    fn r#grantDefaultPermissionsToEnabledTelephonyDataServices(
        &self,
        _package_names: Option<&[Option<String>]>,
        _user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "grantDefaultPermissionsToEnabledTelephonyDataServices";
        system_or_phone_grant(METHOD, METHOD)
    }

    fn r#revokeDefaultPermissionsFromDisabledTelephonyDataServices(
        &self,
        _package_names: Option<&[Option<String>]>,
        _user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "revokeDefaultPermissionsFromDisabledTelephonyDataServices";
        system_or_phone_grant(METHOD, METHOD)
    }

    fn r#grantDefaultPermissionsToActiveLuiApp(
        &self,
        _package_name: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "grantDefaultPermissionsToActiveLuiApp";
        system_or_phone_grant(METHOD, METHOD)
    }

    fn r#revokeDefaultPermissionsFromLuiApps(
        &self,
        _package_names: Option<&[Option<String>]>,
        _user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "revokeDefaultPermissionsFromLuiApps";
        system_or_phone_grant(METHOD, METHOD)
    }

    /// enforceSystemOrRoot("grantDefaultPermissionsForCarrierServiceApp"): the message is the whole exception text.
    fn r#grantDefaultPermissionsToCarrierServiceApp(
        &self,
        _package_name: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "grantDefaultPermissionsToCarrierServiceApp";
        if !permission::is_system_or_root(ThreadState::get_calling_uid()) {
            return Err(security(
                METHOD,
                "grantDefaultPermissionsForCarrierServiceApp".to_owned(),
            ));
        }
        unimplemented(METHOD)
    }
}

/// The `legacy_permission` binder, for `addService`.
pub fn new_binder(core: LegacyPermission) -> SpIBinder {
    BnLegacyPermissionManager::new_binder(
        LegacyPermissionService { core },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uid_state::{ProcessState, UidView, UidViews};

    const APP: &str = "org.app";

    fn core() -> (LegacyPermission, u32) {
        let app = crate::packages::fixture::record(APP);
        let uid = app.uid;
        let table = Arc::new(PackageTable::new(crate::packages::Packages::new(
            vec![app],
            std::collections::BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        let uids: UidViews = Arc::new(|_| UidView {
            state: Some(ProcessState::Top),
            top_since: None,
            restricted_since: None,
            now: 0,
        });
        let app_ops = AppOps::new(Arc::clone(&permissions), Arc::clone(&table), uids);
        (LegacyPermission::new(table, permissions, app_ops), uid)
    }

    fn subject(uid: u32) -> Subject {
        Subject { uid, pid: 1 }
    }

    /// An app asking about itself is told it has no access (no privileged permission, READ_DEVICE_IDENTIFIERS errored by default); the system always has it.
    #[test]
    fn own_access_follows_permission_and_appop() {
        let (c, uid) = core();
        let own = c
            .check_device_identifier_access(subject(uid), Some(APP), "t", subject(uid))
            .expect("own question");
        assert!(!own);
        let system = c
            .check_device_identifier_access(
                subject(permission::SYSTEM_UID),
                None,
                "t",
                subject(permission::SYSTEM_UID),
            )
            .expect("system asks");
        assert!(system);
        for package in [Some(APP), None] {
            let phone = c
                .check_phone_number_access(subject(uid), package, "t", subject(uid))
                .expect("own question");
            assert_eq!(phone, DENIED);
        }
    }

    /// An app asking about another uid, or about a package that is not its own, gets SecurityException (verifyCallerCanCheckAccess).
    #[test]
    fn an_app_asks_only_about_itself() {
        let (c, uid) = core();
        for (package, about_uid) in [(Some(APP), uid + 1), (Some("org.other"), uid)] {
            let err = c
                .check_device_identifier_access(subject(uid), package, "t", subject(about_uid))
                .expect_err("refused");
            assert_eq!(err.exception_code(), ExceptionCode::SECURITY);
        }
    }
}
