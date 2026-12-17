// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `crossprofileapps` service: AOSP's CrossProfileAppsServiceImpl for a device whose one user (0) has no profile. Without the service CrossProfileApps is null in every app, which Play services do not survive.
//! With no profile there is no target user: the list is empty, every "can ... across profiles" answer is false, and a start in another user is AOSP's SecurityException.
//! Not built, and counted as unimplemented: startActivityAsUserByIntent into the caller's own user (AOSP starts the activity), and setting the INTERACT_ACROSS_PROFILES app-op to a mode other than allowed (ignored by AOSP here) or default (already so).

use std::sync::Arc;

use atl_aidl::aidl::android::app::IApplicationThread::IApplicationThread;
use atl_aidl::aidl::android::content::pm::ICrossProfileApps::{
    BnCrossProfileApps, ICrossProfileApps,
};
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::android::os::{Bundle, UserHandle};
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::packages::{PackageTable, Permissions};

const INTERFACE: &str = "ICrossProfileApps";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
const INTERACT_ACROSS_USERS: &str = "android.permission.INTERACT_ACROSS_USERS";
const MANAGE_APP_OPS_MODES: &str = "android.permission.MANAGE_APP_OPS_MODES";
const CONFIGURE_INTERACT_ACROSS_PROFILES: &str =
    "android.permission.CONFIGURE_INTERACT_ACROSS_PROFILES";
/// UserManagerService.checkQueryOrCreateUsersPermission: any one of these.
const QUERY_OR_CREATE_USERS: [&str; 3] = [
    "android.permission.MANAGE_USERS",
    "android.permission.CREATE_USERS",
    "android.permission.QUERY_USERS",
];
/// UserHandle.USER_SYSTEM: the only user, so also every caller's.
const USER_SYSTEM: i32 = 0;
/// AppOpsManager.MODE_ALLOWED / MODE_DEFAULT (the default of OP_INTERACT_ACROSS_PROFILES).
const MODE_ALLOWED: i32 = 0;
const MODE_DEFAULT: i32 = 3;

struct CrossProfileAppsService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
}

impl Interface for CrossProfileAppsService {}

fn refused(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

fn security(method: &str, message: String) -> Status {
    refused(method, ExceptionCode::SECURITY, message)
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

fn unrelated_user(method: &str, package: &str, user_id: i32) -> Status {
    security(
        method,
        format!("{package} cannot access unrelated user {user_id}"),
    )
}

impl CrossProfileAppsService {
    /// requireNonNull + verifyCallingPackage (AppOpsManager.checkPackage).
    fn verify<'a>(&self, method: &str, package: Option<&'a str>) -> binder::Result<&'a str> {
        let package = non_null(method, package)?;
        self.packages
            .snapshot()
            .check_package(ThreadState::get_calling_uid(), Some(package))?;
        Ok(package)
    }

    fn holds_any(&self, method: &str, permissions: &[&str]) -> binder::Result<()> {
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), permissions, true)
        {
            return Ok(());
        }
        Err(security(
            method,
            format!("caller needs one of {permissions:?}"),
        ))
    }

    /// UserManagerService.getProfileIds, which every configure question reaches: another user's profiles need a users permission. Then no user has a second profile.
    fn profiles_of(&self, method: &str, user_id: i32) -> binder::Result<()> {
        if user_id == USER_SYSTEM {
            return Ok(());
        }
        self.holds_any(method, &QUERY_OR_CREATE_USERS)
    }

    /// setInteractAcrossProfilesAppOp: its two permission checks; then allowed is dropped (not configurable without a profile) and default changes nothing.
    fn set_app_op(&self, method: &str, user_id: i32, mode: i32) -> binder::Result<()> {
        self.holds_any(method, &[INTERACT_ACROSS_USERS_FULL, INTERACT_ACROSS_USERS])?;
        self.holds_any(
            method,
            &[MANAGE_APP_OPS_MODES, CONFIGURE_INTERACT_ACROSS_PROFILES],
        )?;
        self.profiles_of(method, user_id)?;
        if mode != MODE_ALLOWED && mode != MODE_DEFAULT {
            return unimplemented(method);
        }
        atl_diag::answered(INTERFACE, &format!("{method} (no profile: nothing to set)"));
        Ok(())
    }

    fn cannot(&self, method: &str) -> binder::Result<bool> {
        atl_diag::answered(INTERFACE, &format!("{method} (no profile: false)"));
        Ok(false)
    }
}

impl ICrossProfileApps for CrossProfileAppsService {
    /// AOSP's target list excludes the caller's own user, so even user 0 is "unrelated".
    fn r#startActivityAsUser(
        &self,
        _caller: Option<&Strong<dyn IApplicationThread>>,
        calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
        component: Option<&ComponentName>,
        user_id: i32,
        _launch_main_activity: bool,
        _task: Option<&SpIBinder>,
        _options: Option<&Bundle>,
    ) -> binder::Result<()> {
        const METHOD: &str = "startActivityAsUser";
        let package = non_null(METHOD, calling_package)?;
        non_null(METHOD, component)?;
        self.verify(METHOD, Some(package))?;
        Err(unrelated_user(METHOD, package, user_id))
    }

    fn r#startActivityAsUserByIntent(
        &self,
        _caller: Option<&Strong<dyn IApplicationThread>>,
        calling_package: Option<&str>,
        _calling_feature_id: Option<&str>,
        intent: Option<&Intent>,
        user_id: i32,
        _calling_activity: Option<&SpIBinder>,
        _options: Option<&Bundle>,
    ) -> binder::Result<()> {
        const METHOD: &str = "startActivityAsUserByIntent";
        let package = non_null(METHOD, calling_package)?;
        let component = non_null(METHOD, non_null(METHOD, intent)?.component.as_ref())?;
        self.verify(METHOD, Some(package))?;
        if user_id != USER_SYSTEM {
            return Err(unrelated_user(METHOD, package, user_id));
        }
        if component.package != package {
            return Err(security(
                METHOD,
                format!(
                    "{package} attempts to start an activity in other package - {}",
                    component.package
                ),
            ));
        }
        unimplemented(METHOD)
    }

    fn r#getTargetUserProfiles(
        &self,
        calling_package: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<UserHandle>>>> {
        self.verify("getTargetUserProfiles", calling_package)?;
        atl_diag::answered(INTERFACE, "getTargetUserProfiles (no profile: empty)");
        Ok(Some(Vec::new()))
    }

    fn r#canInteractAcrossProfiles(&self, calling_package: Option<&str>) -> binder::Result<bool> {
        self.verify("canInteractAcrossProfiles", calling_package)?;
        self.cannot("canInteractAcrossProfiles")
    }

    fn r#canRequestInteractAcrossProfiles(
        &self,
        calling_package: Option<&str>,
    ) -> binder::Result<bool> {
        self.verify("canRequestInteractAcrossProfiles", calling_package)?;
        self.cannot("canRequestInteractAcrossProfiles")
    }

    fn r#setInteractAcrossProfilesAppOp(
        &self,
        user_id: i32,
        _package: Option<&str>,
        new_mode: i32,
    ) -> binder::Result<()> {
        self.set_app_op("setInteractAcrossProfilesAppOp", user_id, new_mode)
    }

    fn r#canConfigureInteractAcrossProfiles(
        &self,
        user_id: i32,
        _package: Option<&str>,
    ) -> binder::Result<bool> {
        self.profiles_of("canConfigureInteractAcrossProfiles", user_id)?;
        self.cannot("canConfigureInteractAcrossProfiles")
    }

    fn r#canUserAttemptToConfigureInteractAcrossProfiles(
        &self,
        user_id: i32,
        _package: Option<&str>,
    ) -> binder::Result<bool> {
        self.profiles_of("canUserAttemptToConfigureInteractAcrossProfiles", user_id)?;
        self.cannot("canUserAttemptToConfigureInteractAcrossProfiles")
    }

    /// Per package: not configurable, so the op goes back to default.
    fn r#resetInteractAcrossProfilesAppOps(
        &self,
        user_id: i32,
        packages: Option<&[Option<String>]>,
    ) -> binder::Result<()> {
        const METHOD: &str = "resetInteractAcrossProfilesAppOps";
        if non_null(METHOD, packages)?.is_empty() {
            return Ok(());
        }
        self.profiles_of(METHOD, user_id)?;
        self.set_app_op(METHOD, user_id, MODE_DEFAULT)
    }

    fn r#clearInteractAcrossProfilesAppOps(&self, user_id: i32) -> binder::Result<()> {
        self.set_app_op("clearInteractAcrossProfilesAppOps", user_id, MODE_DEFAULT)
    }
}

/// The `crossprofileapps` binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnCrossProfileApps::new_binder(
        CrossProfileAppsService {
            packages,
            permissions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
