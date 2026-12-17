// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `slice` service (SliceManagerService, frameworks/base services/core): SystemServer starts it on every device without FEATURE_SLICES_DISABLED (SystemServer.java :2867-2871), and SliceManager's
//! constructor throws without it, so getSystemService(SliceManager) is null.
//! State = a device where nothing pinned a slice and nobody was granted one: pinSlice, grantSlicePermission, revokeSlicePermission, grantPermissionFromUser and the backup pair are not implemented (counted,
//! UNKNOWN_TRANSACTION), so both stores stay empty and the queries over them follow.
//! Full slice access (hasFullSliceAccess :509-519): the default home app, the assistant, a full-access grant. Home = the system home activity of the highest priority (getDefaultHome :563-628; no home role is
//! held here). No assistant: Settings.Secure.ASSISTANT is unset and nothing here sets it. One user, so no cross-user check.
//! Not modelled: checkSlicePermission's auto-grant answers GRANTED as AOSP does but records no grant, so a later check without the permissions is denied.

use std::sync::Arc;

use atl_aidl::aidl::android::app::slice::ISliceManager::{BnSliceManager, ISliceManager};
use atl_parcelables::android::app::slice::SliceSpec;
use atl_parcelables::android::net::Uri;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::activity::{resolve_provider, security};
use crate::broadcast::uri_authority;
use crate::packages::{PackageTable, Packages, Permissions};

/// The name the answers are counted under (`atl_diag::answered`).
const SLICE_MANAGER: &str = "ISliceManager";
/// PackageManager.PERMISSION_GRANTED / PERMISSION_DENIED.
const GRANTED: i32 = 0;
const DENIED: i32 = -1;

/// getProviderPkg (:458-470): the package serving `uri`'s authority, its `user@` prefix dropped (getUriWithoutUserId).
fn provider_package<'a>(packages: &'a Packages, uri: &str) -> Option<&'a str> {
    let authority = uri_authority(uri)?;
    let name = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    resolve_provider(packages, name).map(|(p, _)| p.name())
}

fn has_full_access(packages: &Packages, package: &str) -> bool {
    packages.system_home() == Some(package)
}

/// enforceAccess (:480-491) with no grant stored: full access, or the provider's own package.
fn enforce_access(packages: &Packages, package: &str, uri: &str) -> binder::Result<()> {
    if has_full_access(packages, package) || provider_package(packages, uri) == Some(package) {
        return Ok(());
    }
    Err(security(&format!("Access to slice {uri} is required")))
}

/// checkSlicePermissionInternal (:243-282) for every package of `uid`. `caller` = the binder caller, `holds` = whether `uid` holds a permission.
fn check_permission(
    packages: &Packages,
    uri: &str,
    calling_package: Option<&str>,
    caller: u32,
    uid: u32,
    auto_grant: Option<&[Option<String>]>,
    holds: impl Fn(&str) -> bool,
) -> binder::Result<i32> {
    for p in packages.by_app_id(permission::app_id(uid)) {
        if has_full_access(packages, p.name()) {
            return Ok(GRANTED);
        }
        if let (Some(auto_grant), Some(calling_package)) = (auto_grant, calling_package) {
            // enforceOwner, then verifyCaller (:263-266)
            if provider_package(packages, uri) != Some(calling_package) {
                return Err(security(&format!("Caller must own {uri}")));
            }
            packages.check_package(caller, Some(calling_package))?;
            if auto_grant.iter().flatten().any(|p| holds(p)) {
                return Ok(GRANTED);
            }
        }
    }
    Ok(DENIED)
}

struct SliceService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
}

impl Interface for SliceService {}

/// A null argument AOSP dereferences.
fn non_null<T>(v: Option<T>) -> binder::Result<T> {
    v.ok_or_else(|| Status::new_exception(ExceptionCode::NULL_POINTER, None))
}

impl SliceService {
    /// verifyCaller (:493-495), giving the table it was checked against and the package.
    fn verified<'a>(&self, package: Option<&'a str>) -> binder::Result<(Arc<Packages>, &'a str)> {
        let packages = self.packages.snapshot();
        packages.check_package(ThreadState::get_calling_uid(), package)?;
        Ok((packages, non_null(package)?))
    }
}

impl ISliceManager for SliceService {
    /// :173-190 over the empty store.
    fn r#getPinnedSlices(&self, pkg: Option<&str>) -> binder::Result<Option<Vec<Option<Uri>>>> {
        self.verified(pkg)?;
        atl_diag::answered(SLICE_MANAGER, "getPinnedSlices (none pinned)");
        Ok(Some(Vec::new()))
    }

    /// :211-225: getPinnedSlice's IllegalStateException is caught, so an unpinned slice returns quietly.
    fn r#unpinSlice(
        &self,
        pkg: Option<&str>,
        uri: Option<&Uri>,
        _token: Option<&SpIBinder>,
    ) -> binder::Result<()> {
        let (packages, pkg) = self.verified(pkg)?;
        enforce_access(&packages, pkg, &non_null(uri)?.0)?;
        atl_diag::answered(SLICE_MANAGER, "unpinSlice (none pinned)");
        Ok(())
    }

    fn r#hasSliceAccess(&self, pkg: Option<&str>) -> binder::Result<bool> {
        let (packages, pkg) = self.verified(pkg)?;
        atl_diag::answered(SLICE_MANAGER, "hasSliceAccess");
        Ok(has_full_access(&packages, pkg))
    }

    /// :233-239: getPinnedSlice (:395-404) throws for a slice nobody pinned.
    fn r#getPinnedSpecs(
        &self,
        uri: Option<&Uri>,
        pkg: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<SliceSpec>>>> {
        let (packages, pkg) = self.verified(pkg)?;
        let uri = &non_null(uri)?.0;
        enforce_access(&packages, pkg, uri)?;
        Err(Status::new_exception_str(
            ExceptionCode::ILLEGAL_STATE,
            Some(format!("Slice {uri} not pinned")),
        ))
    }

    fn r#checkSlicePermission(
        &self,
        uri: Option<&Uri>,
        calling_pkg: Option<&str>,
        _pid: i32,
        uid: i32,
        auto_grant_permissions: Option<&[Option<String>]>,
    ) -> binder::Result<i32> {
        let uid = u32::try_from(uid).unwrap_or(u32::MAX);
        let result = check_permission(
            &self.packages.snapshot(),
            &non_null(uri)?.0,
            calling_pkg,
            ThreadState::get_calling_uid(),
            uid,
            auto_grant_permissions,
            |p| self.permissions.check(uid, Some(p)),
        )?;
        atl_diag::answered(SLICE_MANAGER, "checkSlicePermission (no grants stored)");
        Ok(result)
    }
}

/// The `slice` binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnSliceManager::new_binder(
        SliceService {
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
    use crate::packages::{PackageRecord, fixture};
    use atl_parcelables::android::content::pm::ProviderInfo;
    use std::collections::BTreeMap;

    const URI: &str = "content://com.example.slices/wifi";

    /// `com.example.slices` (uid 10001) serves the authority of its name; `com.example.viewer` (uid 10002) serves nothing.
    fn packages() -> Packages {
        let name = "com.example.slices";
        let mut owner = fixture::record(name);
        owner.info.providers = Some(vec![Some(ProviderInfo {
            component: fixture::component(name, ".Slices"),
            authority: Some(name.to_owned()),
            ..Default::default()
        })]);
        let viewer = PackageRecord {
            uid: 10_002,
            ..fixture::record("com.example.viewer")
        };
        Packages::new(vec![owner, viewer], BTreeMap::new())
    }

    #[test]
    fn the_provider_is_found_with_and_without_a_user_prefix() {
        let p = packages();
        assert_eq!(provider_package(&p, URI), Some("com.example.slices"));
        assert_eq!(
            provider_package(&p, "content://0@com.example.slices/wifi"),
            Some("com.example.slices")
        );
        assert_eq!(provider_package(&p, "content://nobody/wifi"), None);
    }

    #[test]
    fn only_the_owner_has_access_without_a_grant() {
        let p = packages();
        assert!(enforce_access(&p, "com.example.slices", URI).is_ok());
        let e = enforce_access(&p, "com.example.viewer", URI).unwrap_err();
        assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
    }

    #[test]
    fn auto_grant_needs_the_owner_as_caller_and_a_held_permission() {
        let p = packages();
        let perms = [Some("x.SEE".to_owned())];
        let check = |pkg, caller, auto, held: bool| {
            check_permission(&p, URI, pkg, caller, 10_002, auto, |_| held)
        };
        assert_eq!(check(None, 10_002, None, true).unwrap(), DENIED);
        let owner = Some("com.example.slices");
        assert_eq!(
            check(owner, 10_001, Some(&perms[..]), true).unwrap(),
            GRANTED
        );
        assert_eq!(
            check(owner, 10_001, Some(&perms[..]), false).unwrap(),
            DENIED
        );
        // the owner's name from another uid, and a package that does not own the uri
        for (pkg, caller) in [(owner, 10_002), (Some("com.example.viewer"), 10_002)] {
            let e = check(pkg, caller, Some(&perms[..]), true).unwrap_err();
            assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
        }
    }
}
