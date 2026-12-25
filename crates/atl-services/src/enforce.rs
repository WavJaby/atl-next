// SPDX-License-Identifier: AGPL-3.0-or-later
//! Context.enforceCallingPermission for a service that answers the denial as the SecurityException AOSP's ContextImpl.enforce throws (selfToo = false: system_server never calls itself here, so the caller's grant decides).
//! Shared by the time detector services (`time_detector.rs`, `time_zone_detector.rs`), which differ only in the permission and message each call names.

use atl_services_types::permission;
use binder::{ExceptionCode, Status, ThreadState};

use crate::packages::Permissions;

/// CallerIdentityInjector.getCallingUserId (UserHandle.getCallingUserId) of the binder caller.
pub(crate) fn calling_user() -> i32 {
    // a u32 uid / 100000 always fits
    i32::try_from(permission::user_id(ThreadState::get_calling_uid())).unwrap_or(i32::MAX)
}

/// Context.enforceCallingPermission (ContextImpl.enforce, selfToo = false): `Ok` when `holds` says the caller `uid` holds `permission`, else the SecurityException text.
pub(crate) fn enforce_calling(
    uid: u32,
    permission: &str,
    message: &str,
    holds: impl Fn(u32, &[&str], bool) -> bool,
) -> Result<(), String> {
    if holds(uid, &[permission], false) {
        Ok(())
    } else {
        Err(format!("{message}: uid {uid} does not have {permission}."))
    }
}

/// [`enforce_calling`] against the binder caller; a denial is counted (`interface`, `method`) and answered as a SecurityException.
pub(crate) fn enforce_calling_permission(
    permissions: &Permissions,
    interface: &str,
    method: &str,
    permission: &str,
    message: &str,
) -> binder::Result<()> {
    enforce_calling(
        ThreadState::get_calling_uid(),
        permission,
        message,
        |uid, p, any| permissions.holds(uid, p, any),
    )
    .map_err(|message| {
        atl_diag::refused(interface, &format!("{method}: {message}"));
        Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
    })
}

/// Objects.requireNonNull.
pub(crate) fn require_non_null<T>(
    interface: &str,
    method: &str,
    value: Option<T>,
) -> binder::Result<T> {
    value.ok_or_else(|| {
        atl_diag::refused(interface, &format!("{method}: required argument is null"));
        Status::new_exception_str(
            ExceptionCode::NULL_POINTER,
            Some("required argument is null".to_owned()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERMISSION: &str = "android.permission.MANAGE_TIME_AND_ZONE_DETECTION";
    const MESSAGE: &str = "manage time and time zone detection";

    /// An ordinary app (uid 10012) without the permission: ContextImpl.enforce's text, `message: uid N does not have P.`
    #[test]
    fn app_without_the_permission_is_denied_with_aosps_message() {
        let denied = |_: u32, _: &[&str], _: bool| false;
        assert_eq!(
            enforce_calling(10012, PERMISSION, MESSAGE, denied),
            Err("manage time and time zone detection: uid 10012 does not have android.permission.MANAGE_TIME_AND_ZONE_DETECTION.".to_owned())
        );
    }

    /// The decision is asked for exactly the one permission, for the binder caller's uid, with AllOf semantics.
    #[test]
    fn holder_passes_and_the_question_names_one_permission() {
        let holds = |uid: u32, p: &[&str], any: bool| uid == 10001 && p == [PERMISSION] && !any;
        assert_eq!(enforce_calling(10001, PERMISSION, MESSAGE, holds), Ok(()));
        assert!(enforce_calling(10002, PERMISSION, MESSAGE, holds).is_err());
    }
}
