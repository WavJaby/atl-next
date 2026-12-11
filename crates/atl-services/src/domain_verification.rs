// SPDX-License-Identifier: MIT
//! The `domain_verification` service: DomainVerificationService's binder (DomainVerificationManagerStub), part of PackageManagerService, always present. Without it `Context.getSystemService(DomainVerificationManager.class)` is null and Play services' `queryValidVerificationPackageNames` dereferences it.
//! ATL has no domain verification agent: AOSP's proxy is `DomainVerificationProxyUnavailable`, so `isCallerVerifier` is false for every uid and no host is ever verified, approved or selected. Every method runs AOSP's DomainVerificationEnforcer checks, in its order, then:
//! - queryValidVerificationPackageNames / setDomainVerificationStatus: only root, shell and system pass the enforcer; an app, whatever it holds, fails `assertApprovedVerifier` (its own SecurityException texts).
//! - getUriRelativeFilterGroups: no check; the groups are only ever set by a verification agent, so every package answers an empty Bundle. setUriRelativeFilterGroups: DOMAIN_VERIFICATION_AGENT, then an empty Bundle returns.
//! - getDomainVerificationInfo / getDomainVerificationUserState: an unknown (or, for the user state, invisible) package is the manager's NameNotFoundException (ServiceSpecificException 1).
//! - setDomainVerificationLinkHandlingAllowed / setDomainVerificationUserSelection / getOwnersForDomain: the permission and user checks.
//!
//! Counted as unimplemented after their checks (they read the manifest's web domains or keep per-package state, which this service does not carry): the list of packages with auto-verify domains, the info and user-state values, the owners of a domain, and every state change.

use std::sync::Arc;

use atl_aidl::aidl::android::content::pm::verify::domain::IDomainVerificationManager::{
    BnDomainVerificationManager, IDomainVerificationManager,
};
use atl_parcelables::android::content::pm::verify::domain::{
    DomainOwner, DomainSet, DomainVerificationInfo, DomainVerificationUserState,
};
use atl_parcelables::android::os::Bundle;
use atl_services_types::permission;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, ThreadState,
};

use crate::packages::{PackageTable, Permissions};
use crate::user::CURRENT_USER;

const INTERFACE: &str = "IDomainVerificationManager";
const DOMAIN_VERIFICATION_AGENT: &str = "android.permission.DOMAIN_VERIFICATION_AGENT";
const INTENT_FILTER_VERIFICATION_AGENT: &str =
    "android.permission.INTENT_FILTER_VERIFICATION_AGENT";
const QUERY_ALL_PACKAGES: &str = "android.permission.QUERY_ALL_PACKAGES";
const DUMP: &str = "android.permission.DUMP";
const INTERACT_ACROSS_USERS: &str = "android.permission.INTERACT_ACROSS_USERS";
const UPDATE_DOMAIN_VERIFICATION_USER_SELECTION: &str =
    "android.permission.UPDATE_DOMAIN_VERIFICATION_USER_SELECTION";
/// DomainVerificationManager.INTERNAL_ERROR_NAME_NOT_FOUND: the stub's rethrow of NameNotFoundException.
const INTERNAL_ERROR_NAME_NOT_FOUND: i32 = 1;
/// DomainVerificationState.STATE_SUCCESS / STATE_FIRST_VERIFIER_DEFINED: the states a verifier may set.
const STATE_SUCCESS: i32 = 1;
const STATE_FIRST_VERIFIER_DEFINED: i32 = 1 << 10;

struct DomainVerification {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
}

impl Interface for DomainVerification {}

fn thrown(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, method);
    Status::new_exception_str(code, Some(message))
}

fn name_not_found(method: &str, package: &str) -> Status {
    atl_diag::refused(INTERFACE, method);
    Status::new_service_specific_error_str(
        INTERNAL_ERROR_NAME_NOT_FOUND,
        Some(format!("Package {package} unavailable")),
    )
}

/// A `@NonNull` argument that arrives null: AOSP dereferences it, a NullPointerException.
fn non_null<T>(method: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| thrown(method, ExceptionCode::NULL_POINTER, String::new()))
}

/// A body that reads the manifest's web domains or keeps per-package state, which this service does not carry.
fn unimplemented<T>(method: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method}"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

/// DomainVerificationEnforcer's `Process.ROOT_UID / SHELL_UID / SYSTEM_UID` cases (the exact uids).
fn internal_uid(uid: u32) -> bool {
    matches!(
        uid,
        permission::ROOT_UID | permission::SHELL_UID | permission::SYSTEM_UID
    )
}

/// java.util.UUID.fromString's acceptance: the 36-character form with hex digits, or five dash-separated hex parts of at most 15 digits (Long.decode of "0x" + part).
fn is_uuid(text: &str) -> bool {
    let hex = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit());
    let parts: Vec<&str> = text.split('-').collect();
    if text.len() == 36 {
        let b = text.as_bytes();
        return [8, 13, 18, 23].iter().all(|&i| b[i] == b'-')
            && text.chars().filter(|&c| c != '-').count() == 32
            && parts.iter().all(|p| hex(p));
    }
    parts.len() == 5 && parts.iter().all(|p| hex(p) && p.len() <= 15)
}

impl DomainVerification {
    fn holds(&self, uid: u32, permission: &str) -> bool {
        self.permissions.holds(uid, &[permission], false)
    }

    /// Context.enforcePermission(permission, pid, uid, message): "message: uid N does not have P."
    fn enforce(
        &self,
        method: &str,
        uid: u32,
        permission: &str,
        message: &str,
    ) -> binder::Result<()> {
        if self.holds(uid, permission) {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("{message}: uid {uid} does not have {permission}."),
        ))
    }

    /// assertApprovedVerifier with no verification agent: the permission gates, then `isCallerVerifier` is false for everyone.
    fn assert_approved_verifier(&self, method: &str, uid: u32) -> binder::Result<()> {
        if internal_uid(uid) {
            return Ok(());
        }
        let mut legacy = false;
        if !self.holds(uid, DOMAIN_VERIFICATION_AGENT) {
            legacy = self.holds(uid, INTENT_FILTER_VERIFICATION_AGENT);
            if !legacy {
                return Err(thrown(
                    method,
                    ExceptionCode::SECURITY,
                    format!("Caller {uid} does not hold {DOMAIN_VERIFICATION_AGENT}"),
                ));
            }
        }
        if !legacy {
            self.enforce(
                method,
                uid,
                QUERY_ALL_PACKAGES,
                &format!("Caller {uid} does not hold {QUERY_ALL_PACKAGES}"),
            )?;
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("Caller {uid} is not the approved domain verification agent"),
        ))
    }

    /// DomainVerificationService.setDomainVerificationStatus: the state check, then the verifier check.
    fn assert_status_setter(&self, method: &str, uid: u32, state: i32) -> binder::Result<()> {
        if state < STATE_FIRST_VERIFIER_DEFINED && state != STATE_SUCCESS {
            return Err(thrown(
                method,
                ExceptionCode::ILLEGAL_ARGUMENT,
                format!("Caller is not allowed to set state code {state}"),
            ));
        }
        self.assert_approved_verifier(method, uid)
    }

    /// The part every user-scoped enforcer shares: another user needs `INTERACT_ACROSS_USERS`, and both users must exist (the one user of this build).
    fn check_users(&self, method: &str, uid: u32, target_user: i32) -> binder::Result<()> {
        let calling_user = i32::try_from(permission::user_id(uid)).unwrap_or(i32::MAX);
        if calling_user != target_user {
            self.enforce(
                method,
                uid,
                INTERACT_ACROSS_USERS,
                "Caller is not allowed to edit other users",
            )?;
        }
        Self::user_exists(method, calling_user)?;
        Self::user_exists(method, target_user)
    }

    fn user_exists(method: &str, user: i32) -> binder::Result<()> {
        if user == CURRENT_USER {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("User {user} does not exist"),
        ))
    }

    /// assertApprovedUserSelector: the permission, then the users; whether the package stays visible to the caller (a null package always is).
    fn assert_user_selector(
        &self,
        method: &str,
        uid: u32,
        package: Option<&str>,
        target_user: i32,
    ) -> binder::Result<bool> {
        let calling_user = i32::try_from(permission::user_id(uid)).unwrap_or(i32::MAX);
        if calling_user != target_user {
            self.enforce(
                method,
                uid,
                INTERACT_ACROSS_USERS,
                "Caller is not allowed to edit other users",
            )?;
        }
        self.enforce(
            method,
            uid,
            UPDATE_DOMAIN_VERIFICATION_USER_SELECTION,
            "Caller is not allowed to edit user selections",
        )?;
        Self::user_exists(method, calling_user)?;
        Self::user_exists(method, target_user)?;
        Ok(package.is_none_or(|p| self.packages.snapshot().visible(uid, p).is_some()))
    }

    fn uuid_argument(method: &str, text: &str) -> binder::Result<()> {
        if is_uuid(text) {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::ILLEGAL_ARGUMENT,
            format!("Invalid UUID string: {text}"),
        ))
    }
}

impl IDomainVerificationManager for DomainVerification {
    fn r#queryValidVerificationPackageNames(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        let method = "queryValidVerificationPackageNames";
        self.assert_approved_verifier(method, ThreadState::get_calling_uid())?;
        unimplemented(method)
    }

    fn r#getDomainVerificationInfo(
        &self,
        package_name: Option<&str>,
    ) -> binder::Result<Option<DomainVerificationInfo>> {
        let method = "getDomainVerificationInfo";
        let package_name = non_null(method, package_name)?;
        let uid = ThreadState::get_calling_uid();
        // assertApprovedQuerent: no agent is the caller, so everyone but root / shell / system needs DUMP
        if !internal_uid(uid) {
            self.enforce(
                method,
                uid,
                DUMP,
                &format!("Caller {uid} is not allowed to query domain verification state"),
            )?;
        }
        if self.packages.snapshot().by_name(package_name).is_none() {
            return Err(name_not_found(method, package_name));
        }
        unimplemented(method)
    }

    fn r#getDomainVerificationUserState(
        &self,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<DomainVerificationUserState>> {
        let method = "getDomainVerificationUserState";
        let package_name = non_null(method, package_name)?;
        let uid = ThreadState::get_calling_uid();
        self.check_users(method, uid, user_id)?;
        // filterAppAccess: a package the caller may not see, or none, is unavailable
        if self
            .packages
            .snapshot()
            .visible(uid, package_name)
            .is_none()
        {
            return Err(name_not_found(method, package_name));
        }
        unimplemented(method)
    }

    fn r#getOwnersForDomain(
        &self,
        domain: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<Vec<Option<DomainOwner>>>> {
        let method = "getOwnersForDomain";
        non_null(method, domain)?;
        let uid = ThreadState::get_calling_uid();
        // assertOwnerQuerent
        let calling_user = i32::try_from(permission::user_id(uid)).unwrap_or(i32::MAX);
        if calling_user != user_id {
            self.enforce(
                method,
                uid,
                INTERACT_ACROSS_USERS,
                "Caller is not allowed to query other users",
            )?;
        }
        self.enforce(
            method,
            uid,
            QUERY_ALL_PACKAGES,
            &format!("Caller {uid} does not hold {QUERY_ALL_PACKAGES}"),
        )?;
        self.enforce(
            method,
            uid,
            UPDATE_DOMAIN_VERIFICATION_USER_SELECTION,
            "Caller is not allowed to query user selections",
        )?;
        Self::user_exists(method, calling_user)?;
        Self::user_exists(method, user_id)?;
        unimplemented(method)
    }

    fn r#setDomainVerificationStatus(
        &self,
        domain_set_id: Option<&str>,
        domains: Option<&DomainSet>,
        state: i32,
    ) -> binder::Result<i32> {
        let method = "setDomainVerificationStatus";
        Self::uuid_argument(method, non_null(method, domain_set_id)?)?;
        non_null(method, domains)?;
        self.assert_status_setter(method, ThreadState::get_calling_uid(), state)?;
        unimplemented(method)
    }

    fn r#setDomainVerificationLinkHandlingAllowed(
        &self,
        package_name: Option<&str>,
        _allowed: bool,
        user_id: i32,
    ) -> binder::Result<()> {
        let method = "setDomainVerificationLinkHandlingAllowed";
        let package_name = non_null(method, package_name)?;
        let uid = ThreadState::get_calling_uid();
        if !self.assert_user_selector(method, uid, Some(package_name), user_id)? {
            return Err(name_not_found(method, package_name));
        }
        unimplemented(method)
    }

    fn r#setDomainVerificationUserSelection(
        &self,
        domain_set_id: Option<&str>,
        domains: Option<&DomainSet>,
        _enabled: bool,
        user_id: i32,
    ) -> binder::Result<i32> {
        let method = "setDomainVerificationUserSelection";
        Self::uuid_argument(method, non_null(method, domain_set_id)?)?;
        non_null(method, domains)?;
        let uid = ThreadState::get_calling_uid();
        self.assert_user_selector(method, uid, None, user_id)?;
        unimplemented(method)
    }

    fn r#setUriRelativeFilterGroups(
        &self,
        package_name: Option<&str>,
        domain_to_groups: Option<&Bundle>,
    ) -> binder::Result<()> {
        let method = "setUriRelativeFilterGroups";
        let uid = ThreadState::get_calling_uid();
        if !self.holds(uid, DOMAIN_VERIFICATION_AGENT) {
            return Err(thrown(
                method,
                ExceptionCode::SECURITY,
                format!(
                    "Caller {uid} does not hold {DOMAIN_VERIFICATION_AGENT}: Neither user {uid} nor current process has {DOMAIN_VERIFICATION_AGENT}."
                ),
            ));
        }
        non_null(method, package_name)?;
        if non_null(method, domain_to_groups)?
            .entries()
            .is_ok_and(|e| e.is_empty())
        {
            atl_diag::answered(INTERFACE, "setUriRelativeFilterGroups (empty)");
            return Ok(());
        }
        unimplemented(method)
    }

    /// No agent ever sets groups, so no package has any: the empty Bundle.
    fn r#getUriRelativeFilterGroups(
        &self,
        package_name: Option<&str>,
        domains: Option<&[Option<String>]>,
    ) -> binder::Result<Option<Bundle>> {
        let method = "getUriRelativeFilterGroups";
        non_null(method, package_name)?;
        non_null(method, domains)?;
        atl_diag::answered(INTERFACE, "getUriRelativeFilterGroups (none set)");
        Ok(Some(Bundle::default()))
    }
}

/// The `domain_verification` binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnDomainVerificationManager::new_binder(
        DomainVerification {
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

    #[test]
    fn uuid_text_is_java_uuid_from_string() {
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
        assert!(!is_uuid("123e4567-e89b-12d3-a456-42661417400g"));
        // the short form: five parts, each at most 15 hex digits
        assert!(is_uuid("1-2-3-4-5"));
        assert!(!is_uuid("1-2-3-4"));
    }

    fn service() -> (DomainVerification, u32) {
        let app = crate::packages::fixture::record("org.app");
        let uid = app.uid;
        let table = Arc::new(PackageTable::new(crate::packages::Packages::new(
            vec![app],
            std::collections::BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        (
            DomainVerification {
                packages: table,
                permissions,
            },
            uid,
        )
    }

    /// With no verification agent an app is refused at the first gate, root / shell / system pass the enforcer.
    #[test]
    fn an_app_is_never_the_approved_verifier() {
        let (s, uid) = service();
        let e = s
            .assert_approved_verifier("m", uid)
            .expect_err("an app holds no verifier permission");
        assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
        for internal in [0, 1000, 2000] {
            s.assert_approved_verifier("m", internal)
                .expect("internal uid");
        }
    }

    /// DomainVerificationService.setDomainVerificationStatus: a state a verifier may not set is IllegalArgumentException before the verifier check; SUCCESS and verifier-defined states reach it.
    #[test]
    fn a_status_outside_the_verifier_range_is_illegal() {
        let (s, uid) = service();
        for (state, code) in [
            (0, ExceptionCode::ILLEGAL_ARGUMENT),
            (1023, ExceptionCode::ILLEGAL_ARGUMENT),
            (1, ExceptionCode::SECURITY),
            (1024, ExceptionCode::SECURITY),
        ] {
            let e = s
                .assert_status_setter("m", uid, state)
                .expect_err("refused");
            assert_eq!(e.exception_code(), code, "state {state}");
        }
    }

    #[test]
    fn only_the_internal_uids_skip_the_enforcer() {
        assert!(internal_uid(0) && internal_uid(1000) && internal_uid(2000));
        assert!(!internal_uid(10_000) && !internal_uid(1_001_000));
    }
}
