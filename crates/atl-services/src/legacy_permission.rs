// SPDX-License-Identifier: MIT
//! LegacyPermissionManagerService's device-identifier access check (`checkDeviceIdentifierAccess`): the one answer both `device_identifiers` (TelephonyPermissions reaches it through `LegacyPermissionManager`) and, as a binder, `legacy_permission` give.
//! The device / profile owner step is absent: this build has no device owner or profile owner, so `DevicePolicyManager.hasDeviceIdentifierAccess` is false for every package.

use std::sync::Arc;

use atl_services_types::{app_ops, permission};
use binder::{ExceptionCode, Status};

use crate::appops::AppOps;
use crate::packages::{PackageTable, Permissions};

const READ_PRIVILEGED_PHONE_STATE: &str = "android.permission.READ_PRIVILEGED_PHONE_STATE";
/// AppOpsManager.OP_READ_DEVICE_IDENTIFIERS.
const OP_READ_DEVICE_IDENTIFIERS: i32 = 89;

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
        atl_diag::refused("ILegacyPermissionManager", &response);
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(response),
        ))
    }

    /// `checkDeviceIdentifierAccess(package, message, featureId, pid, uid)` asked by `caller`: Ok(true) = PERMISSION_GRANTED. The READ_DEVICE_IDENTIFIERS note is made as the system (the service clears the caller's identity around it) and is not recorded.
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
        if let Some(package) = package {
            // noteOpNoThrow: a failed note is MODE_ERRORED
            let mode = self
                .app_ops
                .note_mode(
                    permission::SYSTEM_UID,
                    OP_READ_DEVICE_IDENTIFIERS,
                    i32::try_from(about.uid).unwrap_or(i32::MAX),
                    package,
                )
                .unwrap_or(app_ops::ERRORED);
            if mode == app_ops::ALLOWED {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
