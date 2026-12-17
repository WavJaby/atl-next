// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `user` service (Context.USER_SERVICE): the converter's IUserManager stub. ContextImpl.getSharedPreferences on a credential-protected context of a target >= O asks the
//! UserManager whether the user is unlocked (ContextImpl.java:3144-3146 for the flag, :620-632 for the check), and throws IllegalStateException when the service is missing.
//! ATL has one user, the system user (UserHandle.USER_SYSTEM = 0), always running and unlocked. The three state queries answer for it and nothing else; getUsers / getUserInfo describe it
//! (SettingsProvider builds its per-user settings from them); every other method stays counted.
//! User restrictions: none. The system user's base set is config_defaultFirstUserRestrictions (fallbackToSingleUserLP), empty in framework-res and not set by ATL's overlay; no device policy
//! adds any (device_policy.rs: no admin); setUserRestriction is not implemented, so the set never changes and a restrictions listener is never called.
//! The restriction Bundles are therefore empty and never null (the UserManager wrappers hand a null on to the app, which gms's account code dereferences): getUserRestrictions = the effective set (empty), getApplicationRestrictions(ForUser) = readApplicationRestrictionsLAr's empty Bundle for a package without a restrictions file.
//! No file is ever written: setApplicationRestrictions is system or root only (checkSystemOrRoot) and nothing in ATL calls it, so it stays unimplemented (counted) rather than dropping a set silently. A store arrives with its first writer.

use std::sync::Arc;

use atl_aidl::aidl::android::os::IUserManager::{BnUserManager, IUserManager};
use atl_aidl::aidl::android::os::IUserRestrictionsListener::IUserRestrictionsListener;
use atl_parcelables::android::content::pm::UserInfo;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::packages::{PackageTable, Packages, Permissions};

/// UserHandle.USER_SYSTEM (UserHandle.java): the only user this runtime has.
const USER_SYSTEM: i32 = 0;
/// UserManager.USER_TYPE_FULL_SYSTEM: the system user's type on a device without headless system user mode (UserManagerService.fallbackToSingleUserLP).
const USER_TYPE_FULL_SYSTEM: &str = "android.os.usertype.full.SYSTEM";
/// UserInfo flags (UserInfo.java): FLAG_PRIMARY 0x1, FLAG_ADMIN 0x2, FLAG_INITIALIZED 0x10, FLAG_FULL 0x400, FLAG_SYSTEM 0x800, FLAG_MAIN 0x4000.
/// fallbackToSingleUserLP: the type's default flags (UserTypeFactory USER_TYPE_FULL_SYSTEM: base FLAG_SYSTEM | FLAG_FULL, defaults FLAG_PRIMARY | FLAG_ADMIN | FLAG_MAIN) | FLAG_INITIALIZED.
const SYSTEM_USER_FLAGS: i32 = 0x1 | 0x2 | 0x10 | 0x400 | 0x800 | 0x4000;
/// framework-res `owner_name` in the default locale (core/res/res/values/strings.xml): userWithName gives the unnamed system user this name. AOSP reads the localized resource.
const OWNER_NAME: &str = "Owner";
/// The name the answers are counted under (`atl_diag::answered`).
const USER_MANAGER: &str = "IUserManager";

const MANAGE_USERS: &str = "android.permission.MANAGE_USERS";
const CREATE_USERS: &str = "android.permission.CREATE_USERS";
const QUERY_USERS: &str = "android.permission.QUERY_USERS";
const INTERACT_ACROSS_USERS: &str = "android.permission.INTERACT_ACROSS_USERS";
/// Process.SYSTEM_UID: the only caller addUserRestrictionsListener accepts (the exact uid, not its app id).
const SYSTEM_UID: u32 = 1000;

struct UserService {
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
}

impl Interface for UserService {}

fn security(message: String) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

/// handleIncomingUser with ALLOW_NON_FULL: either permission lets a caller name another user (UserController.handleIncomingUser :2828-2844).
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
/// UserHandle.USER_CURRENT / USER_CURRENT_OR_SELF.
const USER_CURRENT: i32 = -2;
const USER_CURRENT_OR_SELF: i32 = -3;
/// UserController.mCurrentUserId: ATL runs the system user only.
pub const CURRENT_USER: i32 = 0;

/// UserController.handleIncomingUser(allowAll = false, ALLOW_NON_FULL) :2806: the caller's own user passes; root, system and holders of INTERACT_ACROSS_USERS(_FULL) may name another;
/// else USER_CURRENT_OR_SELF falls back to the caller's user and anything else is SecurityException. A special user left negative is IllegalArgumentException.
pub(crate) fn incoming_user(
    permissions: &Permissions,
    method: &str,
    uid: u32,
    user_id: i32,
) -> binder::Result<i32> {
    let own = own_user_id(uid);
    if user_id == own {
        return Ok(own);
    }
    let target = match user_id {
        USER_CURRENT | USER_CURRENT_OR_SELF => CURRENT_USER,
        u => u,
    };
    let allowed = permission::is_system_or_root(uid)
        || permissions.holds(
            uid,
            &[INTERACT_ACROSS_USERS_FULL, INTERACT_ACROSS_USERS],
            true,
        );
    if !allowed {
        if user_id != USER_CURRENT_OR_SELF {
            return Err(security(format!(
                "Permission Denial: {method} asks to run as user {user_id} but is calling from uid {uid}; this requires {INTERACT_ACROSS_USERS_FULL} or {INTERACT_ACROSS_USERS}"
            )));
        }
        return Ok(own);
    }
    if target < 0 {
        return Err(Status::new_exception_str(
            ExceptionCode::ILLEGAL_ARGUMENT,
            Some(format!("Call does not support special user #{user_id}")),
        ));
    }
    Ok(target)
}

/// UserManagerService.checkQueryOrCreateUsersPermission (:4201) = hasQueryOrCreateUsersPermission (:4280): the system and root uids (hasManageUsersPermission :4240), or a holder of MANAGE_USERS,
/// CREATE_USERS or QUERY_USERS (hasPermissionGranted = checkComponentPermission). `holds(uid, any of)` is that check.
fn check_query_or_create_users(
    uid: u32,
    holds: impl Fn(u32, &[&str]) -> bool,
    what: &str,
) -> binder::Result<()> {
    if holds(uid, &[MANAGE_USERS, CREATE_USERS, QUERY_USERS]) {
        return Ok(());
    }
    Err(security(format!(
        "You either need MANAGE_USERS, CREATE_USERS, or QUERY_USERS permission to: {what}"
    )))
}

/// A caller of the user `user_id` names, or of its profile group: one user and no profiles here, so only the caller's own user.
fn own_user(uid: u32, user_id: i32) -> bool {
    own_user_id(uid) == user_id
}

/// checkQueryOrInteractPermissionIfCallerInOtherProfileGroup (:2866): own profile group, else hasQueryUsersPermission (system / root, MANAGE_USERS, QUERY_USERS), else INTERACT_ACROSS_USERS.
fn check_query_or_interact(
    uid: u32,
    user_id: i32,
    holds: impl Fn(u32, &[&str]) -> bool,
    name: &str,
) -> binder::Result<()> {
    if own_user(uid, user_id) || holds(uid, &[MANAGE_USERS, QUERY_USERS, INTERACT_ACROSS_USERS]) {
        return Ok(());
    }
    Err(security(format!(
        "You need INTERACT_ACROSS_USERS, MANAGE_USERS, or QUERY_USERS permission to: check {name}"
    )))
}

/// checkManageOrInteractPermissionIfCallerInOtherProfileGroup (:2838): own profile group, else hasManageUsersPermission (system / root, MANAGE_USERS), else INTERACT_ACROSS_USERS.
fn check_manage_or_interact(
    uid: u32,
    user_id: i32,
    holds: impl Fn(u32, &[&str]) -> bool,
    name: &str,
) -> binder::Result<()> {
    if own_user(uid, user_id) || holds(uid, &[MANAGE_USERS, INTERACT_ACROSS_USERS]) {
        return Ok(());
    }
    Err(security(format!(
        "You need INTERACT_ACROSS_USERS or MANAGE_USERS permission to: check {name}"
    )))
}

/// UserManagerService.checkSystemOrRoot (:4292): the system and root uids; `is_system_or_root` takes them in any user (one user here).
fn check_system_or_root(uid: u32, message: &str) -> binder::Result<()> {
    if permission::is_system_or_root(uid) {
        return Ok(());
    }
    Err(security(format!("Only system may: {message}")))
}

/// getApplicationRestrictionsForUser's caller check (:6890-6893), which DevicePolicyManagerService's getApplicationRestrictionsPerAdminForUser repeats (:16105-16113): a caller reads only its own package's
/// set in its own user, else it must be system or root. getUidForPackage's -1 for an unknown package never matches the caller's app id (`is_same_app` is false for it).
pub(crate) fn check_application_restrictions_caller(
    packages: &Packages,
    uid: u32,
    package: Option<&str>,
    user_id: i32,
) -> binder::Result<()> {
    if own_user(uid, user_id) && packages.is_same_app(package.unwrap_or_default(), uid) {
        return Ok(());
    }
    check_system_or_root(
        uid,
        &format!(
            "get application restrictions for other user/app {}",
            package.unwrap_or("null")
        ),
    )
}

/// UserManagerService.getApplicationRestrictionsForUser (:6889): the caller check, then the stored set of `package` for `user_id`. Nothing is ever stored (module doc), so the empty Bundle
/// readApplicationRestrictionsLAr returns for a package without a restrictions file.
pub(crate) fn application_restrictions(
    packages: &Packages,
    uid: u32,
    package: Option<&str>,
    user_id: i32,
) -> binder::Result<Bundle> {
    check_application_restrictions_caller(packages, uid, package, user_id)?;
    Ok(Bundle::default())
}

/// UserTypeFactory.getDefaultGuestUserRestrictions (:455-462) = getDefaultSecondaryUserRestrictions (:448-453: DISALLOW_OUTGOING_CALLS, DISALLOW_SMS) plus three: what initDefaultGuestRestrictions
/// (:3466-3476, from `UserManagerService`'s constructor :1092) merges into mGuestRestrictions, the set getDefaultGuestRestrictions answers until setDefaultGuestRestrictions changes it (not implemented).
const DEFAULT_GUEST_RESTRICTIONS: [&str; 5] = [
    "no_outgoing_calls",
    "no_sms",
    "no_config_wifi",
    "no_install_unknown_sources",
    "no_config_credentials",
];

fn default_guest_restrictions() -> Bundle {
    Bundle::from_entries(
        DEFAULT_GUEST_RESTRICTIONS
            .iter()
            .map(|key| ((*key).to_owned(), Value::Bool(true))),
    )
}

/// The system user as fallbackToSingleUserLP creates it and userWithName answers it: id 0, the owner name, no icon, its flags and type; serial number, times and the profile fields at
/// UserInfo's defaults (profileGroupId and restrictedProfileParentId = UserInfo.NO_PROFILE_GROUP_ID -10000).
fn system_user() -> UserInfo {
    UserInfo {
        id: USER_SYSTEM,
        name: Some(OWNER_NAME.into()),
        flags: SYSTEM_USER_FLAGS,
        user_type: Some(USER_TYPE_FULL_SYSTEM.into()),
        profile_group_id: NO_PROFILE_GROUP_ID,
        restricted_profile_parent_id: NO_PROFILE_GROUP_ID,
        ..Default::default()
    }
}

/// getProfileIdsLU (:1655-1687): the system user's group is itself; an unknown user has none.
fn profile_ids(user_id: i32) -> Vec<i32> {
    (user_id == USER_SYSTEM)
        .then_some(USER_SYSTEM)
        .into_iter()
        .collect()
}

/// getUserHandle's search over the one user; -1 = not found.
fn user_of_serial(serial_number: i32) -> i32 {
    if serial_number == system_user().serial_number {
        USER_SYSTEM
    } else {
        -1
    }
}

/// UserInfo.NO_PROFILE_GROUP_ID = UserHandle.USER_NULL (-10000).
const NO_PROFILE_GROUP_ID: i32 = -10_000;

impl UserService {
    /// `permission::holds` with any of `permissions` (root / system hold all).
    fn holds(&self, uid: u32, permissions: &[&str]) -> bool {
        self.permissions.holds(uid, permissions, true)
    }

    fn application_restrictions(
        &self,
        uid: u32,
        package: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<Bundle>> {
        let bundle = application_restrictions(&self.packages.snapshot(), uid, package, user_id)?;
        atl_diag::answered(USER_MANAGER, "getApplicationRestrictions (none stored)");
        Ok(Some(bundle))
    }
}

impl IUserManager for UserService {
    /// UserManagerService.isUserRunning:8005: a user with a state (mUserStates) is running; the system user has one, no other id does.
    fn r#isUserRunning(&self, user_id: i32) -> binder::Result<bool> {
        Ok(user_id == USER_SYSTEM)
    }

    /// UserManagerService.isUserUnlocked:8115: state RUNNING_UNLOCKED. The stopping and shutdown special case (CE storage) does not apply to the running system user.
    fn r#isUserUnlocked(&self, user_id: i32) -> binder::Result<bool> {
        Ok(user_id == USER_SYSTEM)
    }

    /// UserManagerService.isUserUnlockingOrUnlocked:8096: state RUNNING_UNLOCKING or RUNNING_UNLOCKED.
    fn r#isUserUnlockingOrUnlocked(&self, user_id: i32) -> binder::Result<bool> {
        Ok(user_id == USER_SYSTEM)
    }

    /// UserManagerService.getUsers:1553: the permission check, then every user not excluded (getUsersInternal); the system user is never partial, dying or pre-created.
    fn r#getUsers(
        &self,
        _exclude_partial: bool,
        _exclude_dying: bool,
        _exclude_pre_created: bool,
    ) -> binder::Result<Option<Vec<Option<UserInfo>>>> {
        check_query_or_create_users(
            ThreadState::get_calling_uid(),
            |u, p| self.holds(u, p),
            "query users",
        )?;
        Ok(Some(vec![Some(system_user())]))
    }

    /// UserManagerService.getUserInfo:2366: the permission check, then the user of `user_id` or null.
    fn r#getUserInfo(&self, user_id: i32) -> binder::Result<Option<UserInfo>> {
        check_query_or_create_users(
            ThreadState::get_calling_uid(),
            |u, p| self.holds(u, p),
            "query user",
        )?;
        Ok((user_id == USER_SYSTEM).then(system_user))
    }

    /// UserManagerService.isHeadlessSystemUserMode:4396: the system user is not full. Here it is (a phone's), so false.
    fn r#isHeadlessSystemUserMode(&self) -> binder::Result<bool> {
        atl_diag::answered(USER_MANAGER, "isHeadlessSystemUserMode (full system user)");
        Ok(false)
    }

    /// UserManagerService.getUserHandle:7140: the id of the user with this serial number, else -1; no permission check. The system user's serial number is 0 (UserInfo's default, [`system_user`]).
    fn r#getUserHandle(&self, user_serial_number: i32) -> binder::Result<i32> {
        atl_diag::answered(USER_MANAGER, "getUserHandle");
        Ok(user_of_serial(user_serial_number))
    }

    /// UserManagerService.getProfileParent:1766: MANAGE_USERS or INTERACT_ACROSS_USERS; then null for an unknown user and for one that is no profile (getProfileParentLU): always null here.
    fn r#getProfileParent(&self, _user_id: i32) -> binder::Result<Option<UserInfo>> {
        if !self.holds(
            ThreadState::get_calling_uid(),
            &[MANAGE_USERS, INTERACT_ACROSS_USERS],
        ) {
            return Err(security(
                "You need MANAGE_USERS or INTERACT_ACROSS_USERS permission to get the profile parent"
                    .to_owned(),
            ));
        }
        atl_diag::answered(USER_MANAGER, "getProfileParent (no profiles)");
        Ok(None)
    }

    /// UserManagerService.getProfileIds:1599: another user than the caller's needs the query permission; then the ids of the user's profile group, itself included: the system user alone, empty for an
    /// unknown id, never null. The system user is enabled, so `enabledOnly` drops nothing.
    fn r#getProfileIds(
        &self,
        user_id: i32,
        _enabled_only: bool,
    ) -> binder::Result<Option<Vec<i32>>> {
        let uid = ThreadState::get_calling_uid();
        if !own_user(uid, user_id) {
            check_query_or_create_users(
                uid,
                |u, p| self.holds(u, p),
                &format!("getting profiles related to user {user_id}"),
            )?;
        }
        atl_diag::answered(USER_MANAGER, "getProfileIds");
        Ok(Some(profile_ids(user_id)))
    }

    /// UserManagerService.getProfileType:2590: the profile-group check, then "" for an existing non-profile user (the full system user is not a profile) and null for an unknown id.
    /// UserManager caches a non-null answer per process.
    fn r#getProfileType(&self, user_id: i32) -> binder::Result<Option<String>> {
        check_query_or_interact(
            ThreadState::get_calling_uid(),
            user_id,
            |u, p| self.holds(u, p),
            "getProfileType",
        )?;
        atl_diag::answered(USER_MANAGER, "getProfileType");
        Ok((user_id == USER_SYSTEM).then(String::new))
    }

    /// UserManagerService.hasUserRestriction:3599: the profile-group check, false for a user that does not exist, else the effective set's value (LocalService :8194), which holds none.
    fn r#hasUserRestriction(
        &self,
        _restriction_key: Option<&str>,
        user_id: i32,
    ) -> binder::Result<bool> {
        check_manage_or_interact(
            ThreadState::get_calling_uid(),
            user_id,
            |u, p| self.holds(u, p),
            "hasUserRestriction",
        )?;
        atl_diag::answered(USER_MANAGER, "hasUserRestriction (none set)");
        Ok(false)
    }

    /// UserManagerService.addUserRestrictionsListener:3636: the system uid only (SettingsProvider's one permanent listener). Kept by nobody: the restriction set never changes here.
    fn r#addUserRestrictionsListener(
        &self,
        _listener: Option<&Strong<dyn IUserRestrictionsListener>>,
    ) -> binder::Result<()> {
        if ThreadState::get_calling_uid() != SYSTEM_UID {
            return Err(security("Non-system caller".to_owned()));
        }
        atl_diag::answered(USER_MANAGER, "addUserRestrictionsListener (never changes)");
        Ok(())
    }

    /// UserManagerService.getUserRestrictions:3707: the profile-group check, then a clone of the effective set (a new Bundle even for an unknown user), which holds none.
    fn r#getUserRestrictions(&self, user_id: i32) -> binder::Result<Option<Bundle>> {
        check_manage_or_interact(
            ThreadState::get_calling_uid(),
            user_id,
            |u, p| self.holds(u, p),
            "getUserRestrictions",
        )?;
        atl_diag::answered(USER_MANAGER, "getUserRestrictions (none set)");
        Ok(Some(Bundle::default()))
    }

    /// UserManagerService.getDefaultGuestRestrictions:3480: MANAGE_USERS (hasManageUsersPermission: system, root or the permission), then a copy of the default guest set.
    fn r#getDefaultGuestRestrictions(&self) -> binder::Result<Option<Bundle>> {
        let uid = ThreadState::get_calling_uid();
        if !permission::is_system_or_root(uid) && !self.holds(uid, &[MANAGE_USERS]) {
            return Err(security(
                "You need MANAGE_USERS permission to: getDefaultGuestRestrictions".to_owned(),
            ));
        }
        atl_diag::answered(USER_MANAGER, "getDefaultGuestRestrictions");
        Ok(Some(default_guest_restrictions()))
    }

    /// UserManagerService.getApplicationRestrictions:6877: the calling user's set of `package_name`.
    fn r#getApplicationRestrictions(
        &self,
        package_name: Option<&str>,
    ) -> binder::Result<Option<Bundle>> {
        let uid = ThreadState::get_calling_uid();
        self.application_restrictions(uid, package_name, own_user_id(uid))
    }

    /// UserManagerService.getApplicationRestrictionsForUser:6889: what UserManager.getApplicationRestrictions calls.
    fn r#getApplicationRestrictionsForUser(
        &self,
        package_name: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<Bundle>> {
        self.application_restrictions(ThreadState::get_calling_uid(), package_name, user_id)
    }
}

/// UserHandle.getUserId(uid) as an i32 user id.
pub(crate) fn own_user_id(uid: u32) -> i32 {
    i32::try_from(permission::user_id(uid)).unwrap_or(i32::MAX)
}

/// The service's binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>, packages: Arc<PackageTable>) -> SpIBinder {
    BnUserManager::new_binder(
        UserService {
            permissions,
            packages,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const APP: u32 = 10_005;

    /// getProfileIdsLU: user 0 -> [0] (isSameProfileGroup of a user with itself); a user not in mUsers -> an empty array.
    #[test]
    fn profile_ids_are_the_user_itself_or_empty() {
        assert_eq!(profile_ids(0), [0]);
        assert!(profile_ids(10).is_empty());
    }

    /// `holds` as permission::holds answers it for an app granted exactly `granted`.
    fn granting(granted: &'static [&'static str]) -> impl Fn(u32, &[&str]) -> bool {
        move |uid, any| permission::holds(uid, any, true, |p| granted.contains(&p))
    }

    /// getApplicationRestrictionsForUser:6890-6893: the own package in the own user passes; another package, another user or an unknown package needs system or root.
    #[test]
    fn application_restrictions_are_the_callers_own_unless_system_or_root() {
        let mine = crate::packages::fixture::record("org.mine");
        let mut other = crate::packages::fixture::record("org.other");
        other.uid = mine.uid + 1;
        let (mine_uid, other_uid) = (mine.uid, other.uid);
        let packages = Packages::new(vec![mine, other], BTreeMap::new());
        let check = |uid, package, user| {
            check_application_restrictions_caller(&packages, uid, Some(package), user)
        };
        assert!(check(mine_uid, "org.mine", 0).is_ok());
        for denied in [
            check(mine_uid, "org.other", 0),
            check(mine_uid, "org.unknown", 0),
            check(mine_uid, "org.mine", 10),
            check(other_uid, "org.mine", 0),
        ] {
            assert_eq!(
                denied.unwrap_err().exception_code(),
                ExceptionCode::SECURITY
            );
        }
        for uid in [0, 1000] {
            assert!(check(uid, "org.other", 10).is_ok());
            assert!(check(uid, "org.unknown", 0).is_ok());
        }
        let denied = check_application_restrictions_caller(&packages, mine_uid, None, 0);
        assert_eq!(
            denied.unwrap_err().exception_code(),
            ExceptionCode::SECURITY
        );
    }

    /// An empty set is a real Bundle (the wire form of `new Bundle()`), never absent.
    #[test]
    fn application_restrictions_answer_an_empty_bundle() {
        let mine = crate::packages::fixture::record("org.mine");
        let uid = mine.uid;
        let packages = Packages::new(vec![mine], BTreeMap::new());
        let bundle = application_restrictions(&packages, uid, Some("org.mine"), 0).expect("own");
        assert!(bundle.entries().expect("entries").is_empty());
    }

    /// UserTypeFactory:448-461: secondary (no_outgoing_calls, no_sms) + no_config_wifi, no_install_unknown_sources, no_config_credentials, each true.
    #[test]
    fn default_guest_restrictions_are_the_five_true_keys() {
        let mut got: Vec<(String, bool)> = default_guest_restrictions()
            .entries()
            .expect("entries")
            .into_iter()
            .map(|(k, v)| (k, matches!(v, Value::Bool(true))))
            .collect();
        got.sort();
        let mut want: Vec<(String, bool)> = [
            "no_config_credentials",
            "no_config_wifi",
            "no_install_unknown_sources",
            "no_outgoing_calls",
            "no_sms",
        ]
        .map(|k| (k.to_owned(), true))
        .into();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn query_users_passes_system_root_and_each_of_the_three_permissions() {
        for uid in [0, 1000] {
            assert!(check_query_or_create_users(uid, granting(&[]), "q").is_ok());
        }
        const EACH: [&[&str]; 3] = [&[MANAGE_USERS], &[CREATE_USERS], &[QUERY_USERS]];
        for granted in EACH {
            assert!(check_query_or_create_users(APP, granting(granted), "q").is_ok());
        }
        let e = check_query_or_create_users(APP, granting(&[INTERACT_ACROSS_USERS]), "query users")
            .unwrap_err();
        assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
    }

    #[test]
    fn another_users_restriction_needs_manage_users_or_interact_across_users() {
        assert!(check_manage_or_interact(APP, USER_SYSTEM, granting(&[]), "h").is_ok());
        // user 10 is another user's; QUERY_USERS is not enough here, unlike getProfileType
        let other = 10;
        assert!(check_manage_or_interact(APP, other, granting(&[QUERY_USERS]), "h").is_err());
        assert!(check_manage_or_interact(APP, other, granting(&[MANAGE_USERS]), "h").is_ok());
        assert!(
            check_manage_or_interact(APP, other, granting(&[INTERACT_ACROSS_USERS]), "h").is_ok()
        );
        assert!(check_query_or_interact(APP, other, granting(&[QUERY_USERS]), "p").is_ok());
        assert!(check_query_or_interact(APP, other, granting(&[CREATE_USERS]), "p").is_err());
    }
}
