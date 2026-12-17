// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `safety_center` service: SafetyCenterService's Stub (packages/modules/Permission) while Safety Center is not usable.
//! AOSP publishes the binder unconditionally and answers every call with `isApiEnabled() = canUseSafetyCenter() && SafetyCenterFlags.getSafetyCenterEnabled()`; `canUseSafetyCenter` needs the Safety Center resources APK (an activity for the resources action in the PermissionController module) and a readable config.
//! This build has no PermissionController, so onStart ends at "Cannot init Safety Center resources, Safety Center will be disabled" and every call takes AOSP's disabled path: permission, user and package checks first, then the call is dropped (void), answered null, or answered with SafetyCenterDataFactory.getDefaultSafetyCenterData.
//! Nothing here is a safety source: no data is stored, no listener kept, no issue made. A build that ships the resources APK needs the real data model first (config, sources, issues, listeners), which is deliberately not started here.
//! Left out: nothing of the disabled behaviour; a non-null SafetySourceData argument is refused by its opaque codec (counted `refused-parcel`), where AOSP would drop it after the checks.

use std::sync::Arc;

use atl_aidl::aidl::android::safetycenter::IOnSafetyCenterDataChangedListener::IOnSafetyCenterDataChangedListener;
use atl_aidl::aidl::android::safetycenter::ISafetyCenterManager::{
    BnSafetyCenterManager, ISafetyCenterManager,
};
use atl_parcelables::android::os::Bundle;
use atl_parcelables::android::safetycenter::config::SafetyCenterConfig;
use atl_parcelables::android::safetycenter::{
    SafetyCenterData, SafetyEvent, SafetySourceData, SafetySourceErrorDetails,
};
use atl_parcelables::codecs::android::safetycenter::SafetyCenterData::SafetyCenterStatus;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::packages::{PackageTable, Permissions};

const INTERFACE: &str = "ISafetyCenterManager";
const READ_SAFETY_CENTER_STATUS: &str = "android.permission.READ_SAFETY_CENTER_STATUS";
const SEND_SAFETY_CENTER_UPDATE: &str = "android.permission.SEND_SAFETY_CENTER_UPDATE";
const MANAGE_SAFETY_CENTER: &str = "android.permission.MANAGE_SAFETY_CENTER";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
/// UserHandle.USER_SYSTEM: the only user.
const USER_SYSTEM: i32 = 0;
/// SafetyCenterManager.REFRESH_REASON_*: PAGE_OPEN, RESCAN_BUTTON_CLICK, DEVICE_REBOOT, DEVICE_LOCALE_CHANGE, SAFETY_CENTER_ENABLED, OTHER, PERIODIC (RefreshReasons.validate).
const REFRESH_REASONS: [i32; 7] = [100, 200, 300, 400, 500, 600, 700];
/// SafetyCenterStatus.OVERALL_SEVERITY_LEVEL_UNKNOWN.
const SEVERITY_UNKNOWN: i32 = 1000;

struct SafetyCenterService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
}

impl Interface for SafetyCenterService {}

fn thrown(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

/// Objects.requireNonNull.
fn non_null<T>(method: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| {
        thrown(
            method,
            ExceptionCode::NULL_POINTER,
            "required argument is null".to_owned(),
        )
    })
}

/// The disabled path's end: `checkApiEnabled` logs and the caller returns its empty answer.
fn disabled(method: &str) {
    atl_diag::answered(INTERFACE, &format!("{method} (Safety Center disabled)"));
}

/// SafetyCenterDataFactory.getDefaultSafetyCenterData (SDK >= U): an unknown-severity status with empty title and summary, no list entries, empty extras.
fn default_data() -> SafetyCenterData {
    SafetyCenterData {
        status: Some(SafetyCenterStatus {
            title: Some(String::new()),
            summary: Some(String::new()),
            severity_level: SEVERITY_UNKNOWN,
            refresh_status: 0,
        }),
        issues: 0,
        entries_or_groups: 0,
        static_entry_groups: 0,
        dismissed_issues: 0,
        extras: Some(Bundle::default()),
    }
}

impl SafetyCenterService {
    fn holds(&self, permission: &str) -> bool {
        self.permissions
            .holds(ThreadState::get_calling_uid(), &[permission], false)
    }

    /// Context.enforceCallingOrSelfPermission: system_server itself never calls, so the caller's grant decides.
    fn enforce_calling_or_self(&self, method: &str, permission: &str) -> binder::Result<()> {
        if self.holds(permission) {
            return Ok(());
        }
        let uid = ThreadState::get_calling_uid();
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("{method}: Neither user {uid} nor current process has {permission}."),
        ))
    }

    /// Context.enforceCallingPermission.
    fn enforce_calling(&self, method: &str, permission: &str) -> binder::Result<()> {
        if self.holds(permission) {
            return Ok(());
        }
        let uid = ThreadState::get_calling_uid();
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("{method}: uid {uid} does not have {permission}."),
        ))
    }

    /// SafetyCenterService.enforceAnyCallingOrSelfPermissions.
    fn enforce_any(&self, method: &str, permissions: &[&str]) -> binder::Result<()> {
        if permissions.iter().any(|p| self.holds(p)) {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!(
                "{method} requires any of: [{}], but none were granted",
                permissions.join(", ")
            ),
        ))
    }

    /// SafetyCenterService.enforceCrossUserPermission: UserUtils.enforceCrossUserPermission (the caller's own user passes; another needs INTERACT_ACROSS_USERS_FULL), then the user must exist (only user 0) and be supported.
    /// False = the caller returns its empty answer.
    fn cross_user(&self, method: &str, user_id: i32) -> binder::Result<bool> {
        let calling_user = permission::user_id(ThreadState::get_calling_uid());
        if u32::try_from(user_id) != Ok(calling_user) {
            if user_id < USER_SYSTEM {
                return Err(thrown(
                    method,
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    format!("Invalid user {user_id}"),
                ));
            }
            self.enforce_calling_or_self(method, INTERACT_ACROSS_USERS_FULL)?;
        }
        if user_id != USER_SYSTEM {
            atl_diag::answered(
                INTERFACE,
                &format!("{method} (user {user_id} does not exist)"),
            );
            return Ok(false);
        }
        Ok(true)
    }

    /// SafetyCenterService.enforcePackage: empty name is an IllegalArgumentException; a package the caller cannot see is false; another app's package is a SecurityException; root and system pass.
    fn enforce_package(&self, method: &str, package: &str) -> binder::Result<bool> {
        if package.is_empty() {
            return Err(thrown(
                method,
                ExceptionCode::ILLEGAL_ARGUMENT,
                "packageName may not be empty".to_owned(),
            ));
        }
        let uid = ThreadState::get_calling_uid();
        let snapshot = self.packages.snapshot();
        let Some(record) = snapshot.visible(uid, package) else {
            atl_diag::answered(INTERFACE, &format!("{method} (package not found)"));
            return Ok(false);
        };
        if permission::is_system_or_root(uid) {
            return Ok(true);
        }
        if permission::app_id(uid) != permission::app_id(record.uid) {
            return Err(thrown(
                method,
                ExceptionCode::SECURITY,
                format!("Package: {package}, does not belong to calling uid: {uid}"),
            ));
        }
        Ok(true)
    }

    /// Both checks every user-scoped call starts with; false = answer empty.
    fn user_and_package(&self, method: &str, package: &str, user_id: i32) -> binder::Result<bool> {
        Ok(self.cross_user(method, user_id)? && self.enforce_package(method, package)?)
    }
}

impl ISafetyCenterManager for SafetyCenterService {
    fn r#isSafetyCenterEnabled(&self) -> binder::Result<bool> {
        const METHOD: &str = "isSafetyCenterEnabled";
        self.enforce_any(
            METHOD,
            &[READ_SAFETY_CENTER_STATUS, SEND_SAFETY_CENTER_UPDATE],
        )?;
        disabled(METHOD);
        Ok(false)
    }

    fn r#setSafetySourceData(
        &self,
        safety_source_id: Option<&str>,
        _safety_source_data: Option<&SafetySourceData>,
        safety_event: Option<&SafetyEvent>,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "setSafetySourceData";
        non_null(METHOD, safety_source_id)?;
        non_null(METHOD, safety_event)?;
        let package = non_null(METHOD, package_name)?;
        self.enforce_calling_or_self(METHOD, SEND_SAFETY_CENTER_UPDATE)?;
        if self.user_and_package(METHOD, package, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#getSafetySourceData(
        &self,
        safety_source_id: Option<&str>,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<SafetySourceData>> {
        const METHOD: &str = "getSafetySourceData";
        non_null(METHOD, safety_source_id)?;
        let package = non_null(METHOD, package_name)?;
        self.enforce_any(METHOD, &[SEND_SAFETY_CENTER_UPDATE, MANAGE_SAFETY_CENTER])?;
        if self.user_and_package(METHOD, package, user_id)? {
            disabled(METHOD);
        }
        Ok(None)
    }

    fn r#reportSafetySourceError(
        &self,
        safety_source_id: Option<&str>,
        safety_source_error_details: Option<&SafetySourceErrorDetails>,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "reportSafetySourceError";
        non_null(METHOD, safety_source_id)?;
        non_null(METHOD, safety_source_error_details)?;
        let package = non_null(METHOD, package_name)?;
        self.enforce_calling_or_self(METHOD, SEND_SAFETY_CENTER_UPDATE)?;
        if self.user_and_package(METHOD, package, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#refreshSafetySources(&self, refresh_reason: i32, user_id: i32) -> binder::Result<()> {
        const METHOD: &str = "refreshSafetySources";
        validate_refresh_reason(METHOD, refresh_reason)?;
        self.enforce_calling(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.cross_user(METHOD, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#refreshSpecificSafetySources(
        &self,
        refresh_reason: i32,
        user_id: i32,
        safety_source_ids: Option<&[Option<String>]>,
    ) -> binder::Result<()> {
        const METHOD: &str = "refreshSpecificSafetySources";
        non_null(METHOD, safety_source_ids)?;
        validate_refresh_reason(METHOD, refresh_reason)?;
        self.enforce_calling(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.cross_user(METHOD, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    /// `!canUseSafetyCenter()`: null.
    fn r#getSafetyCenterConfig(&self) -> binder::Result<Option<SafetyCenterConfig>> {
        const METHOD: &str = "getSafetyCenterConfig";
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        disabled(METHOD);
        Ok(None)
    }

    fn r#getSafetyCenterData(
        &self,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<SafetyCenterData>> {
        const METHOD: &str = "getSafetyCenterData";
        let package = non_null(METHOD, package_name)?;
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.user_and_package(METHOD, package, user_id)? {
            disabled(METHOD);
        }
        Ok(Some(default_data()))
    }

    fn r#addOnSafetyCenterDataChangedListener(
        &self,
        listener: Option<&Strong<dyn IOnSafetyCenterDataChangedListener>>,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "addOnSafetyCenterDataChangedListener";
        non_null(METHOD, listener)?;
        let package = non_null(METHOD, package_name)?;
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.user_and_package(METHOD, package, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#removeOnSafetyCenterDataChangedListener(
        &self,
        listener: Option<&Strong<dyn IOnSafetyCenterDataChangedListener>>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "removeOnSafetyCenterDataChangedListener";
        non_null(METHOD, listener)?;
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.cross_user(METHOD, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#dismissSafetyCenterIssue(
        &self,
        issue_id: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "dismissSafetyCenterIssue";
        non_null(METHOD, issue_id)?;
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.cross_user(METHOD, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#executeSafetyCenterIssueAction(
        &self,
        safety_center_issue_id: Option<&str>,
        safety_center_issue_action_id: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "executeSafetyCenterIssueAction";
        non_null(METHOD, safety_center_issue_id)?;
        non_null(METHOD, safety_center_issue_action_id)?;
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        if self.cross_user(METHOD, user_id)? {
            disabled(METHOD);
        }
        Ok(())
    }

    fn r#clearAllSafetySourceDataForTests(&self) -> binder::Result<()> {
        const METHOD: &str = "clearAllSafetySourceDataForTests";
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        disabled(METHOD);
        Ok(())
    }

    fn r#setSafetyCenterConfigForTests(
        &self,
        safety_center_config: Option<&SafetyCenterConfig>,
    ) -> binder::Result<()> {
        const METHOD: &str = "setSafetyCenterConfigForTests";
        non_null(METHOD, safety_center_config)?;
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        disabled(METHOD);
        Ok(())
    }

    fn r#clearSafetyCenterConfigForTests(&self) -> binder::Result<()> {
        const METHOD: &str = "clearSafetyCenterConfigForTests";
        self.enforce_calling_or_self(METHOD, MANAGE_SAFETY_CENTER)?;
        disabled(METHOD);
        Ok(())
    }
}

/// RefreshReasons.validate.
fn validate_refresh_reason(method: &str, reason: i32) -> binder::Result<()> {
    if REFRESH_REASONS.contains(&reason) {
        return Ok(());
    }
    Err(thrown(
        method,
        ExceptionCode::ILLEGAL_ARGUMENT,
        format!("Unexpected refresh reason: {reason}"),
    ))
}

/// The `safety_center` binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnSafetyCenterManager::new_binder(
        SafetyCenterService {
            packages,
            permissions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
