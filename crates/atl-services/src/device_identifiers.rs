// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `device_identifiers` service: DeviceIdentifiersPolicyService, which SystemServer always starts. `Build.getSerial()` reaches it; without it the call dies on a null binder.
//! The answer is `ro.serialno` as this build's property area has it, else `Build.UNKNOWN`: this build sets no `ro.serialno` (no kernel command line, no `ro.boot.serialno` to copy), so every permitted caller reads "unknown". No serial is made up.
//! Who may read it is TelephonyPermissions.checkCallingOrSelfReadDeviceIdentifiers: the USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER app-op, carrier privilege (no subscription exists, so never), then LegacyPermissionManager.checkDeviceIdentifierAccess ([`LegacyPermission`]); a refused caller targeting below Q that holds READ_PHONE_STATE gets "unknown", any other refused caller a SecurityException.

use std::sync::Arc;

use atl_aidl::aidl::android::os::IDeviceIdentifiersPolicyService::{
    BnDeviceIdentifiersPolicyService, IDeviceIdentifiersPolicyService,
};
use atl_services_types::{app_ops, permission};
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::appops::AppOps;
use crate::legacy_permission::{LegacyPermission, Subject};
use crate::packages::{PackageTable, Permissions};
use crate::uid_state::UidViews;

const INTERFACE: &str = "IDeviceIdentifiersPolicyService";
const READ_PHONE_STATE: &str = "android.permission.READ_PHONE_STATE";
const USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER: &str =
    "android.permission.USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER";
/// AppOpsManager.OP_USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER.
const OP_USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER: i32 = 105;
/// Build.VERSION_CODES.Q.
const VERSION_CODES_Q: i32 = 29;
/// Build.UNKNOWN.
const UNKNOWN: &str = "unknown";
/// TelephonyPermissions' `message` of both reads.
const MESSAGE: &str = "getSerial";

struct DeviceIdentifiersService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
    legacy: LegacyPermission,
    /// `ro.serialno` when the property area has it (read-only: it never changes after boot)
    serial: Option<String>,
}

impl Interface for DeviceIdentifiersService {}

fn security(method: &str, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

impl DeviceIdentifiersService {
    fn new(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        uids: UidViews,
        serial: Option<String>,
    ) -> Self {
        let app_ops = |uids| AppOps::new(Arc::clone(&permissions), Arc::clone(&packages), uids);
        DeviceIdentifiersService {
            legacy: LegacyPermission::new(
                Arc::clone(&packages),
                Arc::clone(&permissions),
                app_ops(Arc::clone(&uids)),
            ),
            app_ops: app_ops(uids),
            packages,
            permissions,
            serial,
        }
    }

    /// checkCallingOrSelfUseIccAuthWithDeviceIdentifier: needs a package; the app-op decides, its default falls to the permission.
    fn use_icc_auth(&self, caller: u32, package: Option<&str>) -> bool {
        let Some(package) = package else {
            return false;
        };
        let note = self.app_ops.note_mode(
            permission::SYSTEM_UID,
            OP_USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER,
            i32::try_from(caller).unwrap_or(i32::MAX),
            package,
        );
        match note.unwrap_or(app_ops::ERRORED) {
            app_ops::ALLOWED | app_ops::FOREGROUND => true,
            app_ops::DEFAULT => {
                self.permissions
                    .holds(caller, &[USE_ICC_AUTH_WITH_DEVICE_IDENTIFIER], false)
            }
            _ => false,
        }
    }

    /// TelephonyPermissions.checkCallingOrSelfReadDeviceIdentifiers: Ok(true) = may read, Ok(false) = answer the placeholder, SecurityException otherwise.
    fn may_read(
        &self,
        method: &str,
        caller: Subject,
        package: Option<&str>,
    ) -> binder::Result<bool> {
        if self.use_icc_auth(caller.uid, package) {
            return Ok(true);
        }
        // no carrier privilege: no subscription exists to hold it; the identity asked about is the caller's, checked as the system (the service runs in system_server)
        let system = Subject {
            uid: permission::SYSTEM_UID,
            pid: i32::try_from(std::process::id()).unwrap_or(i32::MAX),
        };
        match self
            .legacy
            .check_device_identifier_access(system, package, MESSAGE, caller)
        {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(_) => return Err(self.no_access(method, caller.uid)),
        }
        // reportAccessDeniedToReadIdentifiers: a caller targeting below Q that held READ_PHONE_STATE keeps the placeholder
        let target_sdk = package.and_then(|p| {
            self.packages
                .snapshot()
                .by_name(p)
                .map(|r| r.app().target_sdk_version)
        });
        if target_sdk.is_some_and(|sdk| sdk < VERSION_CODES_Q)
            && self
                .permissions
                .holds(caller.uid, &[READ_PHONE_STATE], false)
        {
            return Ok(false);
        }
        Err(self.no_access(method, caller.uid))
    }

    fn no_access(&self, method: &str, uid: u32) -> Status {
        security(
            method,
            format!(
                "{MESSAGE}: The uid {uid} does not meet the requirements to access device identifiers."
            ),
        )
    }

    fn serial(&self, method: &str, package: Option<&str>) -> binder::Result<Option<String>> {
        let caller = Subject {
            uid: ThreadState::get_calling_uid(),
            pid: ThreadState::get_calling_pid(),
        };
        self.answer(method, caller, package)
    }

    fn answer(
        &self,
        method: &str,
        caller: Subject,
        package: Option<&str>,
    ) -> binder::Result<Option<String>> {
        let serial = if self.may_read(method, caller, package)? {
            self.serial
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(UNKNOWN)
        } else {
            UNKNOWN
        };
        atl_diag::answered(INTERFACE, method);
        Ok(Some(serial.to_owned()))
    }
}

impl IDeviceIdentifiersPolicyService for DeviceIdentifiersService {
    /// No package: the server's own name is never used for device-owner checks (the one AOSP comment), so only the permission and app-op paths remain.
    fn r#getSerial(&self) -> binder::Result<Option<String>> {
        self.serial("getSerial", None)
    }

    fn r#getSerialForPackage(
        &self,
        calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
    ) -> binder::Result<Option<String>> {
        let uid = ThreadState::get_calling_uid();
        // checkPackageBelongsToCaller: a null name is no package of the caller (the lookup finds none)
        let Some(calling_package) =
            calling_package.filter(|p| self.packages.snapshot().is_same_app(p, uid))
        else {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!(
                    "Invalid callingPackage or callingPackage does not belong to caller's uid:{uid}"
                )),
            ));
        };
        self.serial("getSerialForPackage", Some(calling_package))
    }
}

/// The `device_identifiers` binder, for `addService`; `serial` is `ro.serialno` (None when unset).
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    uids: UidViews,
    serial: Option<String>,
) -> SpIBinder {
    BnDeviceIdentifiersPolicyService::new_binder(
        DeviceIdentifiersService::new(packages, permissions, uids, serial),
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uid_state::{ProcessState, UidView};

    const APP: &str = "org.app";

    fn service(serial: Option<&str>) -> (DeviceIdentifiersService, u32) {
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
        (
            DeviceIdentifiersService::new(table, permissions, uids, serial.map(str::to_owned)),
            uid,
        )
    }

    fn subject(uid: u32) -> Subject {
        Subject { uid, pid: 1 }
    }

    /// ro.serialno is the answer for a caller TelephonyPermissions lets through (the system holds every permission); unset or empty -> Build.UNKNOWN (SystemProperties.get default).
    #[test]
    fn permitted_caller_reads_ro_serialno_else_unknown() {
        let sys = subject(permission::SYSTEM_UID);
        let answer = |serial| {
            service(serial)
                .0
                .answer("getSerial", sys, None)
                .expect("system may read")
        };
        assert_eq!(
            answer(Some("0123456789ABCDEF")).as_deref(),
            Some("0123456789ABCDEF")
        );
        assert_eq!(answer(None).as_deref(), Some("unknown"));
        assert_eq!(answer(Some("")).as_deref(), Some("unknown"));
    }

    /// An app with no READ_PRIVILEGED_PHONE_STATE, no READ_DEVICE_IDENTIFIERS app-op, no carrier privilege and no device owner, targeting past Q: SecurityException naming its uid, with or without a package.
    #[test]
    fn unprivileged_app_is_refused() {
        let (s, uid) = service(Some("X"));
        for package in [None, Some(APP)] {
            let err = s
                .answer("getSerial", subject(uid), package)
                .expect_err("refused");
            assert_eq!(err.exception_code(), ExceptionCode::SECURITY);
            assert!(
                err.get_description()
                    .contains(&format!("The uid {uid} does not meet")),
                "{err:?}"
            );
        }
    }

    /// A package of another uid gets the same refusal from the access check (security bug 193441322), not the serial.
    #[test]
    fn foreign_package_is_refused() {
        let (s, uid) = service(Some("X"));
        let err = s
            .answer("getSerial", subject(uid + 1), Some(APP))
            .expect_err("refused");
        assert_eq!(err.exception_code(), ExceptionCode::SECURITY);
    }
}
