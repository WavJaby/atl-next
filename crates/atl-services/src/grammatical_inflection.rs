// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `grammatical_inflection` service (Context.GRAMMATICAL_INFLECTION_SERVICE): AOSP's GrammaticalInflectionService.GrammaticalInflectionBinderService. SystemServer starts it on every device; GrammaticalInflectionManager is null in an app without it,
//! and Settings.System.getConfiguration (adjustConfigurationForUser :4749) dereferences it for the system gender, so gms's MinuteMaidActivity died with an NPE on its main thread.
//! The flag `android.app.system_terms_of_address_enabled` is ENABLED in every pinned release config (the client reads the same flag), so each method runs AOSP's enabled branch.
//! No system-wide gender is ever stored: getSystemGrammaticalGender / peekSystemGrammaticalGenderByUserId answer GRAMMATICAL_GENDER_NOT_SPECIFIED (the cache's miss) once the permission check passed; the peek answers it when the check fails too.
//! The check is PermissionManager.checkPermissionForDataDelivery(READ_SYSTEM_GRAMMATICAL_GENDER, source) over the unparcelled AttributionSource, which Java's reading constructor first binds to the caller (enforceCallingUid: root, a system app id or the source's own uid).
//! enforceCallingPid is not applied: an app's Process.myPid() is its sandbox pid and binder reports the host one (the same mismatch legacy_permission shows), so AOSP's check would refuse every app.
//!
//! Setting a value that changes something is not built, counted as unimplemented: setSystemWideGrammaticalGender to a gender other than NOT_SPECIFIED (AOSP persists it per user and pushes a global configuration update) and
//! setRequestedApplicationGrammaticalGender to one (a per-package configuration override, plan S18 as for setApplicationLocales). Setting NOT_SPECIFIED is AOSP's no-op: nothing stored, the global configuration already holds 0.

use std::sync::Arc;

use atl_aidl::aidl::android::app::IGrammaticalInflectionManager::{
    BnGrammaticalInflectionManager, IGrammaticalInflectionManager,
};
use atl_parcelables::android::content::AttributionSource;
use atl_services_types::permission;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, ThreadState,
};

use crate::appops::AppOps;
use crate::packages::{PackageTable, Permissions};
use crate::permission_checker::{GRANTED, chain_of_source, check_data_delivery};

/// The name the answers are counted under (`atl_diag::answered`, the app gate's SERVICE_CALLS).
const INTERFACE: &str = "IGrammaticalInflectionManager";
const READ_SYSTEM_GRAMMATICAL_GENDER: &str = "android.permission.READ_SYSTEM_GRAMMATICAL_GENDER";
const CHANGE_CONFIGURATION: &str = "android.permission.CHANGE_CONFIGURATION";
/// Configuration.GRAMMATICAL_GENDER_NOT_SPECIFIED / NEUTRAL / FEMININE / MASCULINE (GrammaticalInflectionManager.VALID_GRAMMATICAL_GENDER_VALUES).
const NOT_SPECIFIED: i32 = 0;
const VALID_GENDERS: [i32; 4] = [NOT_SPECIFIED, 1, 2, 3];

struct GrammaticalInflectionService {
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    app_ops: AppOps,
}

impl Interface for GrammaticalInflectionService {}

fn security(message: String) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

fn unimplemented<T>(method: &str, what: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} ({what})"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

impl GrammaticalInflectionService {
    /// The AttributionSource as Java's reading constructor leaves it (:184-205): enforceCallingUid. A null one fails at the first dereference, a NullPointerException.
    fn source(source: Option<&AttributionSource>) -> binder::Result<&AttributionSource> {
        let source =
            source.ok_or_else(|| Status::new_exception(ExceptionCode::NULL_POINTER, None))?;
        let caller = ThreadState::get_calling_uid();
        if caller != permission::ROOT_UID
            && permission::app_id(caller) != permission::SYSTEM_UID
            && i32::try_from(caller).ok() != Some(source.state.uid)
        {
            return Err(security(format!(
                "Calling uid: {caller} doesn't match source uid: {}",
                source.state.uid
            )));
        }
        Ok(source)
    }

    /// GrammaticalInflectionUtils.checkSystemGrammaticalGenderPermission: checkPermissionForDataDelivery granted.
    fn may_read(&self, source: &AttributionSource) -> binder::Result<bool> {
        let result = check_data_delivery(
            &self.permissions,
            &self.packages,
            &self.app_ops,
            ThreadState::get_calling_uid(),
            READ_SYSTEM_GRAMMATICAL_GENDER,
            &chain_of_source(source),
        )?;
        Ok(result == GRANTED)
    }
}

impl IGrammaticalInflectionManager for GrammaticalInflectionService {
    /// GrammaticalInflectionService.setRequestedApplicationGrammaticalGender (:244-268): no caller check. NOT_SPECIFIED over a package with no stored gender changes nothing; any other gender is a per-package configuration override.
    fn r#setRequestedApplicationGrammaticalGender(
        &self,
        _app_package_name: Option<&str>,
        _user_id: i32,
        gender: i32,
    ) -> binder::Result<()> {
        if gender != NOT_SPECIFIED {
            return unimplemented(
                "setRequestedApplicationGrammaticalGender",
                "per-package gender",
            );
        }
        atl_diag::answered(
            INTERFACE,
            "setRequestedApplicationGrammaticalGender (not specified: nothing stored)",
        );
        Ok(())
    }

    /// The binder service's setSystemWideGrammaticalGender (:116-122): enforceCallerPermissions (system, shell, root or CHANGE_CONFIGURATION), then the value must be a valid one (IllegalArgumentException). The visible-background-user check is automotive only.
    fn r#setSystemWideGrammaticalGender(&self, gender: i32, _user_id: i32) -> binder::Result<()> {
        let caller = ThreadState::get_calling_uid();
        if !matches!(
            caller,
            permission::SYSTEM_UID | permission::SHELL_UID | permission::ROOT_UID
        ) && !self
            .permissions
            .holds(caller, &[CHANGE_CONFIGURATION], false)
        {
            return Err(security(format!(
                "Caller must be system, shell, root or hold CHANGE_CONFIGURATION permission.: Neither user {caller} nor current process has {CHANGE_CONFIGURATION}."
            )));
        }
        if !VALID_GENDERS.contains(&gender) {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("Unknown grammatical gender"),
            ));
        }
        if gender != NOT_SPECIFIED {
            return unimplemented("setSystemWideGrammaticalGender", "stored system gender");
        }
        atl_diag::answered(
            INTERFACE,
            "setSystemWideGrammaticalGender (not specified: nothing stored)",
        );
        Ok(())
    }

    /// getSystemGrammaticalGender (:124-133): without READ_SYSTEM_GRAMMATICAL_GENDER a SecurityException, else the stored gender (none: NOT_SPECIFIED).
    fn r#getSystemGrammaticalGender(
        &self,
        attribution_source: Option<&AttributionSource>,
        _user_id: i32,
    ) -> binder::Result<i32> {
        let source = Self::source(attribution_source)?;
        if !self.may_read(source)? {
            return Err(security(format!(
                "AttributionSource: uid {} package {:?} does not have READ_SYSTEM_GRAMMATICAL_GENDER permission.",
                source.state.uid, source.state.package_name
            )));
        }
        atl_diag::answered(INTERFACE, "getSystemGrammaticalGender (none stored)");
        Ok(NOT_SPECIFIED)
    }

    /// peekSystemGrammaticalGenderByUserId (:135-140): the stored gender when the caller may read it, else NOT_SPECIFIED; nothing is stored, so both are NOT_SPECIFIED, and only what the check throws differs.
    fn r#peekSystemGrammaticalGenderByUserId(
        &self,
        attribution_source: Option<&AttributionSource>,
        _user_id: i32,
    ) -> binder::Result<i32> {
        let source = Self::source(attribution_source)?;
        self.may_read(source)?;
        atl_diag::answered(
            INTERFACE,
            "peekSystemGrammaticalGenderByUserId (none stored)",
        );
        Ok(NOT_SPECIFIED)
    }
}

/// The service's binder, for `addService`.
pub fn new_binder(
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    app_ops: AppOps,
) -> SpIBinder {
    BnGrammaticalInflectionManager::new_binder(
        GrammaticalInflectionService {
            permissions,
            packages,
            app_ops,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
