// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `permissionmgr` service (IPermissionManager): PermissionManager's constructor fetches it with getServiceOrThrow (PermissionManager.java:279), so without it getSystemService(PermissionManager) is null and PackageManager.checkPermission(perm, pkg) (PermissionManager.checkPackageNamePermission, PermissionManager.java:2037 -> checkPackageNamePermissionUncached, :2006 -> IPermissionManager.checkPermission) throws NPE (Cut the Rope's ZSystemInfo.getNetworkType, from native code).
//! Answers from the PermissionManager state (`packages::Permissions`: install-time states, runtime states, runtime grants) as PermissionManagerServiceImpl does: checkPermission (:936, checkPermissionInternal :948, then FULLER_PERMISSION_MAP :232), getPermissionFlags, grantRuntimePermission.
//! Not modelled: package visibility (filterAppAccess), instant apps, device ids, revoke (plan runtime-permissions S6: AOSP kills the app), flag updates. Every other method stays counted.
//! The @EnforcePermission methods (IPermissionManager.aidl:84, MANAGE_ONE_TIME_PERMISSION_SESSIONS) take the caller rule every service uses (permission.rs holds).

use atl_aidl::aidl::android::permission::IPermissionManager::{
    BnPermissionManager, EnforcePermission, IPermissionManager,
};
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};
use std::sync::Arc;

use crate::activity::log;
use atl_services_types::permission;

use crate::packages::{GrantError, PackageTable, Packages, PermissionKind, Permissions};

/// PackageManager.PERMISSION_GRANTED / PERMISSION_DENIED.
const GRANTED: i32 = 0;
const DENIED: i32 = -1;
/// UserHandle.USER_SYSTEM: the only user this runtime has (user.rs).
const USER_SYSTEM: i32 = 0;
/// PermissionManagerServiceImpl.FULLER_PERMISSION_MAP: holding the value grants the key.
const FULLER: [(&str, &str); 2] = [
    (
        "android.permission.ACCESS_COARSE_LOCATION",
        "android.permission.ACCESS_FINE_LOCATION",
    ),
    (
        "android.permission.INTERACT_ACROSS_USERS",
        "android.permission.INTERACT_ACROSS_USERS_FULL",
    ),
];
/// Manifest.permission: what grantRuntimePermission enforces, and the three getPermissionFlags accepts (enforceGrantRevokeGetRuntimePermissionPermissions).
const GRANT_RUNTIME_PERMISSIONS: &str = "android.permission.GRANT_RUNTIME_PERMISSIONS";
const REVOKE_RUNTIME_PERMISSIONS: &str = "android.permission.REVOKE_RUNTIME_PERMISSIONS";
const GET_RUNTIME_PERMISSIONS: &str = "android.permission.GET_RUNTIME_PERMISSIONS";

struct PermissionManagerService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
}

impl PermissionManagerService {
    /// Context.enforceCallingOrSelfPermission: a SecurityException naming the method unless the caller holds `perms` (`any` = one of them).
    fn enforce(&self, method: &str, perms: &[&str], any: bool) -> binder::Result<()> {
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {perms:?}")),
        ))
    }
}

impl Interface for PermissionManagerService {}

impl IPermissionManager for PermissionManagerService {
    /// @EnforcePermission: root / system, or a caller holding the permissions (Permissions::holds).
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
        self.enforce(method, perms, any)
    }

    fn r#checkPermission(
        &self,
        package: Option<&str>,
        permission: Option<&str>,
        _persistent_device_id: Option<&str>,
        user_id: i32,
    ) -> binder::Result<i32> {
        let packages = self.packages.snapshot();
        Ok(check(
            &packages,
            &self.permissions,
            ThreadState::get_calling_uid(),
            package,
            permission,
            user_id,
        ))
    }

    /// PermissionService.checkUidPermission (:541-580): caller-filtered target package state; system/root permissions come from Permissions::check; device ids are not modelled.
    fn r#checkUidPermission(
        &self,
        uid: i32,
        permission: Option<&str>,
        _device_id: i32,
    ) -> binder::Result<i32> {
        let packages = self.packages.snapshot();
        Ok(check_uid_permission(
            &packages,
            &self.permissions,
            ThreadState::get_calling_uid(),
            uid,
            permission,
        ))
    }

    /// PermissionService.getPermissionRequestState (:467-539): granted permission first; then same-visible app, runtime permission and requested manifest entry. ATL stores no USER_FIXED / POLICY_FIXED flags, so the unrequestable-mask branch has no state to read.
    fn r#getPermissionRequestState(
        &self,
        package: Option<&str>,
        permission: Option<&str>,
        _device_id: i32,
    ) -> binder::Result<i32> {
        let (Some(package), Some(permission)) = (package, permission) else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("packageName and permissionName are required"),
            ));
        };
        let packages = self.packages.snapshot();
        Ok(get_permission_request_state(
            &packages,
            &self.permissions,
            ThreadState::get_calling_uid(),
            package,
            permission,
        ))
    }

    /// getPermissionFlags (PermissionManagerServiceImpl.getPermissionFlagsInternal): the caller holds one of GRANT / REVOKE / GET_RUNTIME_PERMISSIONS; an unknown user or package, or a
    /// permission without state, has flags 0.
    fn r#getPermissionFlags(
        &self,
        package: Option<&str>,
        permission: Option<&str>,
        _persistent_device_id: Option<&str>,
        user_id: i32,
    ) -> binder::Result<i32> {
        self.enforce(
            "getPermissionFlags",
            &[
                GRANT_RUNTIME_PERMISSIONS,
                REVOKE_RUNTIME_PERMISSIONS,
                GET_RUNTIME_PERMISSIONS,
            ],
            true,
        )?;
        let (Some(package), Some(permission)) = (package, permission) else {
            return Ok(0);
        };
        if user_id != USER_SYSTEM {
            return Ok(0);
        }
        let packages = self.packages.snapshot();
        let Some(p) = packages.by_name(package) else {
            return Ok(0);
        };
        Ok(self.permissions.flags(p.uid, permission) as i32)
    }

    /// grantRuntimePermissionInternal: the caller holds GRANT_RUNTIME_PERMISSIONS; an unknown user or package is logged and ignored; then `Permissions::grant_runtime`'s refusals, as AOSP throws them.
    fn r#grantRuntimePermission(
        &self,
        package: Option<&str>,
        permission: Option<&str>,
        _persistent_device_id: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        self.enforce(
            "grantRuntimePermission",
            &[GRANT_RUNTIME_PERMISSIONS],
            false,
        )?;
        let permission = permission.unwrap_or_default();
        let packages = self.packages.snapshot();
        let Some(p) = package.and_then(|n| packages.by_name(n)) else {
            log(format_args!(
                "grantRuntimePermission: unknown package {package:?}"
            ));
            return Ok(());
        };
        if user_id != USER_SYSTEM {
            log(format_args!(
                "grantRuntimePermission: no such user {user_id}"
            ));
            return Ok(());
        }
        self.permissions.grant_runtime(p, permission).map_err(|e| {
            let code = match e {
                GrantError::UnknownPermission(_) => ExceptionCode::ILLEGAL_ARGUMENT,
                GrantError::NotChangeable { .. } | GrantError::NotRequested { .. } => {
                    ExceptionCode::SECURITY
                }
            };
            Status::new_exception_str(code, Some(e.to_string()))
        })
    }
}

/// PermissionService.checkPermission (:597-619): filter the package for the caller, then check its permission state.
/// A null package or permission name is denied: no such package, or no such permission in its state (AIDL String arguments arrive as Option).
pub(crate) fn check(
    packages: &Packages,
    permissions: &Permissions,
    caller: u32,
    package: Option<&str>,
    permission: Option<&str>,
    user_id: i32,
) -> i32 {
    let (Some(package), Some(permission)) = (package, permission) else {
        return DENIED;
    };
    if user_id != USER_SYSTEM {
        return DENIED;
    }
    let Some(package) = packages.visible(caller, package) else {
        return DENIED;
    };
    if permission_granted(permissions, package.uid, permission) {
        GRANTED
    } else {
        DENIED
    }
}

/// PermissionService.isPermissionGranted + FULLER_PERMISSION_MAP over the existing permission state.
fn permission_granted(permissions: &Permissions, uid: u32, permission: &str) -> bool {
    permissions.check(uid, Some(permission))
        || FULLER
            .iter()
            .find(|(key, _)| *key == permission)
            .is_some_and(|(_, fuller)| permissions.check(uid, Some(fuller)))
}

/// PermissionService.checkUidPermission (:541-580): caller-visible installed uid package state, then the system/root permission state.
pub(crate) fn check_uid_permission(
    packages: &Packages,
    permissions: &Permissions,
    caller: u32,
    uid: i32,
    permission: Option<&str>,
) -> i32 {
    let (Ok(uid), Some(permission)) = (u32::try_from(uid), permission) else {
        return DENIED;
    };
    if permission::user_id(uid) != USER_SYSTEM as u32 {
        return DENIED;
    }
    let visible_package = packages.packages_for_uid(caller, uid).is_some();
    if !visible_package && !permission::is_system_or_root(uid) {
        return DENIED;
    }
    if permission_granted(permissions, uid, permission) {
        GRANTED
    } else {
        DENIED
    }
}

const REQUEST_STATE_GRANTED: i32 = 0;
const REQUEST_STATE_REQUESTABLE: i32 = 1;
const REQUEST_STATE_UNREQUESTABLE: i32 = 2;

/// PermissionService.getPermissionRequestState (:467-539); flags are absent from ATL's permission state.
fn get_permission_request_state(
    packages: &Packages,
    permissions: &Permissions,
    caller: u32,
    package_name: &str,
    permission_name: &str,
) -> i32 {
    if permissions.check(caller, Some(permission_name)) {
        return REQUEST_STATE_GRANTED;
    }
    if permission::user_id(caller) != USER_SYSTEM as u32 {
        return REQUEST_STATE_UNREQUESTABLE;
    }
    let Some(package) = packages.visible(caller, package_name) else {
        return REQUEST_STATE_UNREQUESTABLE;
    };
    if permission::app_id(caller) != permission::app_id(package.uid)
        || permissions.kind(permission_name) != Some(PermissionKind::Runtime)
        || !package
            .requested_permissions()
            .any(|requested| requested == permission_name)
    {
        return REQUEST_STATE_UNREQUESTABLE;
    }
    // PermissionState.flags stays zero; ATL has no denied-twice, USER_FIXED or POLICY_FIXED state.
    REQUEST_STATE_REQUESTABLE
}

/// The service's binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnPermissionManager::new_binder(
        PermissionManagerService {
            packages,
            permissions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::fixture::{framework, record};
    use std::collections::BTreeMap;

    const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
    const ACCESS_COARSE_LOCATION: &str = "android.permission.ACCESS_COARSE_LOCATION";
    const ACCESS_FINE_LOCATION: &str = "android.permission.ACCESS_FINE_LOCATION";

    /// checkPermission over the uid state: a requested runtime permission is DENIED (-1) until granted, then GRANTED (0); COARSE is GRANTED through a granted FINE (FULLER_PERMISSION_MAP);
    /// another user, an unknown package or a null name are DENIED.
    #[test]
    fn check_follows_runtime_grants_and_the_fuller_map() {
        let mut r = record("org.x");
        r.info.requested_permissions = Some(vec![
            Some(POST_NOTIFICATIONS.into()),
            Some(ACCESS_FINE_LOCATION.into()),
        ]);
        let android = framework(&[
            (POST_NOTIFICATIONS, 0x1),
            (ACCESS_COARSE_LOCATION, 0x1),
            (ACCESS_FINE_LOCATION, 0x1),
        ]);
        let packages = Arc::new(Packages::new(vec![android, r.clone()], BTreeMap::new()));
        let permissions = Permissions::new(&packages);
        let c = |perm: Option<&str>, pkg: Option<&str>, user| {
            check(
                &packages,
                &permissions,
                permission::SYSTEM_UID,
                pkg,
                perm,
                user,
            )
        };
        let x = Some("org.x");
        assert_eq!(c(Some(POST_NOTIFICATIONS), x, 0), -1);
        assert_eq!(c(Some(ACCESS_COARSE_LOCATION), x, 0), -1);
        permissions
            .grant_runtime(&r, POST_NOTIFICATIONS)
            .expect("grant");
        permissions
            .grant_runtime(&r, ACCESS_FINE_LOCATION)
            .expect("grant");
        assert_eq!(c(Some(POST_NOTIFICATIONS), x, 0), 0);
        assert_eq!(c(Some(ACCESS_COARSE_LOCATION), x, 0), 0);
        assert_eq!(c(Some(POST_NOTIFICATIONS), x, 10), -1);
        assert_eq!(c(Some(POST_NOTIFICATIONS), Some("org.y"), 0), -1);
        assert_eq!(c(None, x, 0), -1);
    }

    #[test]
    fn check_permission_uses_shared_check_refuses_ungranted_then_allows_grant() {
        let mut app = record("org.x");
        app.info.requested_permissions = Some(vec![Some(POST_NOTIFICATIONS.into())]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![framework(&[(POST_NOTIFICATIONS, 0x1)]), app.clone()],
            BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&packages.snapshot()));
        let snapshot = packages.snapshot();
        assert_eq!(
            check(
                &snapshot,
                &permissions,
                app.uid,
                Some("org.x"),
                Some(POST_NOTIFICATIONS),
                USER_SYSTEM,
            ),
            DENIED
        );
        permissions
            .grant_runtime(&app, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            check(
                &snapshot,
                &permissions,
                app.uid,
                Some("org.x"),
                Some(POST_NOTIFICATIONS),
                USER_SYSTEM,
            ),
            GRANTED
        );
    }

    #[test]
    fn check_uid_permission_uses_shared_check_refuses_ungranted_then_allows_grant() {
        let mut app = record("org.x");
        app.info.requested_permissions = Some(vec![Some(POST_NOTIFICATIONS.into())]);
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![framework(&[(POST_NOTIFICATIONS, 0x1)]), app.clone()],
            BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&packages.snapshot()));
        let snapshot = packages.snapshot();
        assert_eq!(
            check_uid_permission(
                &snapshot,
                &permissions,
                app.uid,
                app.uid as i32,
                Some(POST_NOTIFICATIONS),
            ),
            DENIED
        );
        permissions
            .grant_runtime(&app, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            check_uid_permission(
                &snapshot,
                &permissions,
                app.uid,
                app.uid as i32,
                Some(POST_NOTIFICATIONS),
            ),
            GRANTED
        );
    }

    #[test]
    fn check_uid_permission_uses_visible_uid_state() {
        let mut app = record("org.x");
        app.info.requested_permissions = Some(vec![Some(POST_NOTIFICATIONS.into())]);
        let packages = Packages::new(
            vec![framework(&[(POST_NOTIFICATIONS, 0x1)]), app.clone()],
            BTreeMap::new(),
        );
        let permissions = Permissions::new(&packages);
        assert_eq!(
            check_uid_permission(
                &packages,
                &permissions,
                permission::SYSTEM_UID,
                app.uid as i32,
                Some(POST_NOTIFICATIONS),
            ),
            DENIED
        );
        permissions
            .grant_runtime(&app, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            check_uid_permission(
                &packages,
                &permissions,
                permission::SYSTEM_UID,
                app.uid as i32,
                Some(POST_NOTIFICATIONS),
            ),
            GRANTED
        );
    }

    #[test]
    fn request_state_requires_requested_runtime_permission() {
        let mut app = record("org.x");
        app.info.requested_permissions = Some(vec![Some(POST_NOTIFICATIONS.into())]);
        let packages = Packages::new(
            vec![framework(&[(POST_NOTIFICATIONS, 0x1)]), app.clone()],
            BTreeMap::new(),
        );
        let permissions = Permissions::new(&packages);
        assert_eq!(
            get_permission_request_state(
                &packages,
                &permissions,
                app.uid,
                "org.x",
                POST_NOTIFICATIONS,
            ),
            REQUEST_STATE_REQUESTABLE
        );
        assert_eq!(
            get_permission_request_state(
                &packages,
                &permissions,
                app.uid,
                "org.missing",
                POST_NOTIFICATIONS,
            ),
            REQUEST_STATE_UNREQUESTABLE
        );
        permissions
            .grant_runtime(&app, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            get_permission_request_state(
                &packages,
                &permissions,
                app.uid,
                "org.x",
                POST_NOTIFICATIONS,
            ),
            REQUEST_STATE_GRANTED
        );
    }
}
