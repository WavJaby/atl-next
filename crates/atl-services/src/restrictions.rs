// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `restrictions` service (Context.RESTRICTIONS_SERVICE): AOSP's RestrictionsManagerService.RestrictionsManagerImpl. SystemServer starts it on every device; RestrictionsManager.getApplicationRestrictions returns null for an app when the service is missing, and gms's account code dereferences that Bundle.
//! Application restrictions are the UserManager's (user.rs `application_restrictions`: nothing stored, so the empty set); the impl asks IUserManager from inside the system process, so the caller identity is the app's, as here: the shared function takes the calling uid, no second binder hop.
//! The restrictions provider is a device policy owner's (DevicePolicyManagerService.getRestrictionsProvider): ATL has no admin (device_policy.rs), so there is none, and each provider-dependent call answers AOSP's no-provider outcome.
//! Every method is AOSP's with `mDpm != null` (ATL publishes device_policy); `--omit-service device_policy` is a test-only gap this service does not model.

use std::sync::Arc;

use atl_aidl::aidl::android::content::IRestrictionsManager::{
    BnRestrictionsManager, IRestrictionsManager,
};
use atl_parcelables::android::content::Intent;
use atl_parcelables::android::os::Bundle;
use binder::{
    BinderFeatures, ExceptionCode, Interface, PersistableBundle, SpIBinder, Status, ThreadState,
};

use crate::packages::PackageTable;
use crate::user::{application_restrictions, check_application_restrictions_caller, own_user_id};

/// The name the answers are counted under (`atl_diag::answered`).
const RESTRICTIONS_MANAGER: &str = "IRestrictionsManager";

struct RestrictionsService {
    packages: Arc<PackageTable>,
}

impl Interface for RestrictionsService {}

/// requestPermission and createLocalApprovalIntent with no provider registered (:124, :157).
fn no_provider() -> Status {
    Status::new_exception_str(
        ExceptionCode::ILLEGAL_STATE,
        Some("Cannot request permission without a restrictions provider registered"),
    )
}

impl IRestrictionsManager for RestrictionsService {
    /// RestrictionsManagerImpl.getApplicationRestrictions (:79-81): UserManagerService.getApplicationRestrictions for the caller's user.
    fn r#getApplicationRestrictions(
        &self,
        package_name: Option<&str>,
    ) -> binder::Result<Option<Bundle>> {
        let uid = ThreadState::get_calling_uid();
        let bundle = application_restrictions(
            &self.packages.snapshot(),
            uid,
            package_name,
            own_user_id(uid),
        )?;
        atl_diag::answered(
            RESTRICTIONS_MANAGER,
            "getApplicationRestrictions (none stored)",
        );
        Ok(Some(bundle))
    }

    /// RestrictionsManagerImpl.getApplicationRestrictionsPerAdminForUser (:84-90) = DevicePolicyManagerService's LocalService (:16103-16135): the caller check, then the sets of the admins that
    /// set one (none) plus the UserManager's when it is not empty (it is).
    fn r#getApplicationRestrictionsPerAdminForUser(
        &self,
        user_id: i32,
        package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<Bundle>>>> {
        check_application_restrictions_caller(
            &self.packages.snapshot(),
            ThreadState::get_calling_uid(),
            package_name,
            user_id,
        )?;
        atl_diag::answered(
            RESTRICTIONS_MANAGER,
            "getApplicationRestrictionsPerAdminForUser",
        );
        Ok(Some(Vec::new()))
    }

    /// RestrictionsManagerImpl.hasRestrictionsProvider (:93-106): getRestrictionsProvider(calling user) != null; no admin, no provider. It asks as the system, so the caller's uid never matters.
    fn r#hasRestrictionsProvider(&self) -> binder::Result<bool> {
        atl_diag::answered(RESTRICTIONS_MANAGER, "hasRestrictionsProvider (none)");
        Ok(false)
    }

    /// RestrictionsManagerImpl.requestPermission (:108-142): no provider is IllegalStateException, before the package is matched against the caller.
    fn r#requestPermission(
        &self,
        _package_name: Option<&str>,
        _request_type: Option<&str>,
        _request_id: Option<&str>,
        _request_data: Option<&PersistableBundle>,
    ) -> binder::Result<()> {
        atl_diag::answered(RESTRICTIONS_MANAGER, "requestPermission (no provider)");
        Err(no_provider())
    }

    /// RestrictionsManagerImpl.notifyPermissionResponse (:177-205): no provider is SecurityException.
    fn r#notifyPermissionResponse(
        &self,
        _package_name: Option<&str>,
        _response: Option<&PersistableBundle>,
    ) -> binder::Result<()> {
        atl_diag::answered(
            RESTRICTIONS_MANAGER,
            "notifyPermissionResponse (no provider)",
        );
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some("No restrictions provider registered for user"),
        ))
    }

    /// RestrictionsManagerImpl.createLocalApprovalIntent (:144-175): no provider is IllegalStateException.
    fn r#createLocalApprovalIntent(&self) -> binder::Result<Option<Intent>> {
        atl_diag::answered(
            RESTRICTIONS_MANAGER,
            "createLocalApprovalIntent (no provider)",
        );
        Err(no_provider())
    }
}

/// The service's binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>) -> SpIBinder {
    BnRestrictionsManager::new_binder(RestrictionsService { packages }, BinderFeatures::default())
        .as_binder()
}
