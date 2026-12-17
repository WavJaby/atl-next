// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `device_policy` service (DevicePolicyManagerService, frameworks/base services/devicepolicy): SystemServer starts it on every device ("Always start the Device Policy Manager", SystemServer.java
//! :2014-2018), and DevicePolicyManager comes from getServiceOrThrow (SystemServiceRegistry), so without it getSystemService(DevicePolicyManager) is null.
//! State = a device without FEATURE_DEVICE_ADMIN (`android.software.device_admin`; no ATL permission file declares it), as DPMS's `mHasFeature` = Injector.hasFeature (:1723-1725): no device or profile
//! owner, no active admin, no policy. Most answers are their method's first no-feature return; checkProvisioningPrecondition checks packageName and MANAGE_PROFILE_AND_DEVICE_OWNERS first, then returns status 13.
//! Every other method is not implemented (counted, UNKNOWN_TRANSACTION): its answer either has no such early return or nobody asked for it yet.

use atl_aidl::aidl::android::app::admin::IDevicePolicyManager::{
    BnDevicePolicyManager, IDevicePolicyManager,
};
use atl_parcelables::android::content::ComponentName;
use atl_parcelables::android::os::{Bundle, UserHandle};
use atl_parcelables::java::lang::CharSequence;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};
use std::sync::Arc;

use crate::packages::Permissions;

/// The name the answers are counted under (`atl_diag::answered`).
const DEVICE_POLICY_MANAGER: &str = "IDevicePolicyManager";
/// UserHandle.USER_NULL: getDeviceOwnerUserId's answer with no device owner.
const USER_NULL: i32 = -10_000;
/// DevicePolicyManager.PASSWORD_QUALITY_UNSPECIFIED.
const PASSWORD_QUALITY_UNSPECIFIED: i32 = 0;
/// DevicePolicyManager.STATUS_DEVICE_ADMIN_NOT_SUPPORTED (:2919).
const STATUS_DEVICE_ADMIN_NOT_SUPPORTED: i32 = 13;
const MANAGE_PROFILE_AND_DEVICE_OWNERS: &str =
    "android.permission.MANAGE_PROFILE_AND_DEVICE_OWNERS";

/// Counts the answer and returns it: every method here answers DPMS's no-feature value.
fn no_feature<T>(method: &'static str, value: T) -> binder::Result<T> {
    atl_diag::answered(DEVICE_POLICY_MANAGER, method);
    Ok(value)
}

struct DevicePolicyService {
    permissions: Arc<Permissions>,
}

impl DevicePolicyService {
    fn check_provisioning_precondition(
        &self,
        caller: u32,
        package: Option<&str>,
    ) -> binder::Result<i32> {
        if package.is_none() {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("packageName is null"),
            ));
        }
        if !self
            .permissions
            .check(caller, Some(MANAGE_PROFILE_AND_DEVICE_OWNERS))
        {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(
                    "checkProvisioningPrecondition: caller lacks MANAGE_PROFILE_AND_DEVICE_OWNERS",
                ),
            ));
        }
        no_feature(
            "checkProvisioningPrecondition",
            STATUS_DEVICE_ADMIN_NOT_SUPPORTED,
        )
    }
}

impl Interface for DevicePolicyService {}

/// DevicePolicyManagerService line of each method's `!mHasFeature` return in the comment above it.
impl IDevicePolicyManager for DevicePolicyService {
    /// DevicePolicyManagerService.checkProvisioningPrecondition (:17108-17120): non-null package, permission check, then the no-feature status (:17136-17141).
    fn r#checkProvisioningPrecondition(
        &self,
        _action: Option<&str>,
        package: Option<&str>,
    ) -> binder::Result<i32> {
        self.check_provisioning_precondition(ThreadState::get_calling_uid(), package)
    }

    /// :4686-4689
    fn r#getPasswordQuality(
        &self,
        _who: Option<&ComponentName>,
        _user_handle: i32,
        _parent: bool,
    ) -> binder::Result<i32> {
        no_feature("getPasswordQuality", PASSWORD_QUALITY_UNSPECIFIED)
    }

    /// :5394-5398
    fn r#isActivePasswordSufficient(
        &self,
        _caller_package_name: Option<&str>,
        _user_handle: i32,
        _parent: bool,
    ) -> binder::Result<bool> {
        no_feature("isActivePasswordSufficient", true)
    }

    /// :8923-8926
    fn r#getScreenCaptureDisabled(
        &self,
        _who: Option<&ComponentName>,
        _user_handle: i32,
        _parent: bool,
    ) -> binder::Result<bool> {
        no_feature("getScreenCaptureDisabled", false)
    }

    /// :9485-9489
    fn r#getCameraDisabled(
        &self,
        _who: Option<&ComponentName>,
        _caller_package_name: Option<&str>,
        _user_handle: i32,
        _parent: bool,
    ) -> binder::Result<bool> {
        no_feature("getCameraDisabled", false)
    }

    /// :9601-9604
    fn r#getKeyguardDisabledFeatures(
        &self,
        _who: Option<&ComponentName>,
        _user_handle: i32,
        _parent: bool,
    ) -> binder::Result<i32> {
        no_feature("getKeyguardDisabledFeatures", 0)
    }

    /// :4243-4246
    fn r#isAdminActive(
        &self,
        _policy_receiver: Option<&ComponentName>,
        _user_handle: i32,
    ) -> binder::Result<bool> {
        no_feature("isAdminActive", false)
    }

    /// :4297-4300: Collections.EMPTY_LIST (null only with the feature and no admin)
    fn r#getActiveAdmins(
        &self,
        _user_handle: i32,
    ) -> binder::Result<Option<Vec<Option<ComponentName>>>> {
        no_feature("getActiveAdmins", Some(Vec::new()))
    }

    /// :4321-4324
    fn r#packageHasActiveAdmins(
        &self,
        _package_name: Option<&str>,
        _user_handle: i32,
    ) -> binder::Result<bool> {
        no_feature("packageHasActiveAdmins", false)
    }

    /// :10067-10070
    fn r#getDeviceOwnerComponent(
        &self,
        _calling_user_only: bool,
    ) -> binder::Result<Option<ComponentName>> {
        no_feature("getDeviceOwnerComponent", None)
    }

    /// :10088-10091
    fn r#getDeviceOwnerComponentOnUser(
        &self,
        _user_id: i32,
    ) -> binder::Result<Option<ComponentName>> {
        no_feature("getDeviceOwnerComponentOnUser", None)
    }

    /// :10138-10141
    fn r#getDeviceOwnerName(&self) -> binder::Result<Option<String>> {
        no_feature("getDeviceOwnerName", None)
    }

    /// :10112-10115
    fn r#getDeviceOwnerUserId(&self) -> binder::Result<i32> {
        no_feature("getDeviceOwnerUserId", USER_NULL)
    }

    /// :10730-10733
    fn r#getProfileOwnerAsUser(&self, _user_handle: i32) -> binder::Result<Option<ComponentName>> {
        no_feature("getProfileOwnerAsUser", None)
    }

    /// :10811-10815
    fn r#getProfileOwnerOrDeviceOwnerSupervisionComponent(
        &self,
        _user_handle: Option<&UserHandle>,
    ) -> binder::Result<Option<ComponentName>> {
        no_feature("getProfileOwnerOrDeviceOwnerSupervisionComponent", None)
    }

    /// :10886-10889
    fn r#getProfileOwnerName(&self, _user_handle: i32) -> binder::Result<Option<String>> {
        no_feature("getProfileOwnerName", None)
    }

    /// :10916-10919
    fn r#isOrganizationOwnedDeviceWithManagedProfile(&self) -> binder::Result<bool> {
        no_feature("isOrganizationOwnedDeviceWithManagedProfile", false)
    }

    /// :12200-12203
    fn r#getPermittedAccessibilityServices(
        &self,
        _admin: Option<&ComponentName>,
    ) -> binder::Result<Option<Vec<Option<String>>>> {
        no_feature("getPermittedAccessibilityServices", None)
    }

    /// :12378-12382
    fn r#getPermittedInputMethods(
        &self,
        _admin: Option<&ComponentName>,
        _caller_package_name: Option<&str>,
        _parent: bool,
    ) -> binder::Result<Option<Vec<Option<String>>>> {
        no_feature("getPermittedInputMethods", None)
    }

    /// :13687-13690
    fn r#getUserRestrictions(
        &self,
        _who: Option<&ComponentName>,
        _caller_package: Option<&str>,
        _parent: bool,
    ) -> binder::Result<Option<Bundle>> {
        no_feature("getUserRestrictions", None)
    }

    /// :17706-17709
    fn r#getDeviceOwnerOrganizationName(&self) -> binder::Result<Option<CharSequence>> {
        no_feature("getDeviceOwnerOrganizationName", None)
    }
}

/// The `device_policy` binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnDevicePolicyManager::new_binder(
        DevicePolicyService { permissions },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::Packages;
    use atl_services_types::permission::SYSTEM_UID;
    use std::collections::BTreeMap;

    #[test]
    fn provisioning_precondition_refuses_ungranted_caller_then_returns_no_feature() {
        let packages = Packages::new(Vec::new(), BTreeMap::new());
        let service = DevicePolicyService {
            permissions: Arc::new(Permissions::new(&packages)),
        };
        let ungranted_uid = crate::packages::fixture::record("org.ungranted").uid;
        assert_eq!(
            service
                .check_provisioning_precondition(ungranted_uid, Some("org.app"))
                .unwrap_err()
                .exception_code(),
            ExceptionCode::SECURITY
        );
        assert_eq!(
            service
                .check_provisioning_precondition(
                    atl_services_types::permission::SYSTEM_UID,
                    Some("org.app"),
                )
                .expect("authorized caller"),
            STATUS_DEVICE_ADMIN_NOT_SUPPORTED
        );
        assert_eq!(
            service
                .check_provisioning_precondition(atl_services_types::permission::SYSTEM_UID, None,)
                .unwrap_err()
                .exception_code(),
            ExceptionCode::NULL_POINTER
        );
    }
}
