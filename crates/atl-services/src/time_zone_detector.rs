// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `time_zone_detector` service (Context.TIME_ZONE_DETECTOR_SERVICE): TimeZoneDetector's constructor needs it (SystemServiceRegistry getServiceOrThrow), else getSystemService returns null and an app that
//! uses the manager unchecked dies with an NPE (Google's setupwizard, at every process start).
//! Behaviour = TimeZoneDetectorService (ITimeZoneDetectorService.Stub): every call starts with `enforceCallingPermission` on a signature / privileged permission, so an ordinary app is answered a SecurityException
//! with AOSP's message. A caller that holds the permission would reach the time zone strategy, which ATL has not got (the host owns the clock and zone): `getCapabilitiesAndConfig`, `getTimeZoneState` and `confirmTimeZone`
//! then answer UNKNOWN_TRANSACTION (counted). Listeners are accepted and dropped: nothing changes the configuration, so AOSP would never notify them.
//! Left out: the four calls whose argument is a parcelable without a codec (`updateConfiguration`, `setManualTimeZone`, `suggestManualTimeZone`, `suggestTelephonyTimeZone`): the stub refuses the argument first
//! (counted `refused-parcel`, BAD_VALUE) where AOSP would check the permission first.

use std::sync::Arc;

use atl_aidl::aidl::android::app::time::ITimeZoneDetectorListener::ITimeZoneDetectorListener;
use atl_aidl::aidl::android::app::timezonedetector::ITimeZoneDetectorService::{
    BnTimeZoneDetectorService, ITimeZoneDetectorService,
};
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::packages::Permissions;

const INTERFACE: &str = "ITimeZoneDetectorService";
/// Manifest.permission.MANAGE_TIME_AND_ZONE_DETECTION: the permission every call this service serves enforces (enforceManageTimeZoneDetectorPermission).
const MANAGE_TIME_AND_ZONE_DETECTION: &str = "android.permission.MANAGE_TIME_AND_ZONE_DETECTION";
/// enforceManageTimeZoneDetectorPermission's message.
const MANAGE_MESSAGE: &str = "manage time and time zone detection";

/// Context.enforceCallingPermission (ContextImpl.enforce, selfToo = false): `Ok` when `holds` says the caller `uid` holds `permission`, else the SecurityException text.
fn enforce_calling(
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

struct TimeZoneDetectorService {
    permissions: Arc<Permissions>,
}

impl Interface for TimeZoneDetectorService {}

impl TimeZoneDetectorService {
    /// enforceManageTimeZoneDetectorPermission against the binder caller.
    fn enforce_manage(&self, method: &str) -> binder::Result<()> {
        enforce_calling(
            ThreadState::get_calling_uid(),
            MANAGE_TIME_AND_ZONE_DETECTION,
            MANAGE_MESSAGE,
            |uid, p, any| self.permissions.holds(uid, p, any),
        )
        .map_err(|message| {
            atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
            Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
        })
    }

    /// The permission held, the time zone strategy is what AOSP would run next: not there.
    fn unimplemented<T>(method: &str) -> binder::Result<T> {
        atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} (no time zone strategy)"));
        Err(StatusCode::UNKNOWN_TRANSACTION.into())
    }
}

impl ITimeZoneDetectorService for TimeZoneDetectorService {
    fn r#getCapabilitiesAndConfig(
        &self,
    ) -> binder::Result<Option<atl_parcelables::android::app::time::TimeZoneCapabilitiesAndConfig>>
    {
        self.enforce_manage("getCapabilitiesAndConfig")?;
        Self::unimplemented("getCapabilitiesAndConfig")
    }
    /// Listener accepted, never notified (see the module doc).
    fn r#addListener(
        &self,
        listener: Option<&Strong<dyn ITimeZoneDetectorListener>>,
    ) -> binder::Result<()> {
        self.enforce_manage("addListener")?;
        require_non_null("addListener", listener)?;
        Ok(())
    }
    fn r#removeListener(
        &self,
        listener: Option<&Strong<dyn ITimeZoneDetectorListener>>,
    ) -> binder::Result<()> {
        self.enforce_manage("removeListener")?;
        require_non_null("removeListener", listener)?;
        Ok(())
    }
    fn r#getTimeZoneState(
        &self,
    ) -> binder::Result<Option<atl_parcelables::android::app::time::TimeZoneState>> {
        self.enforce_manage("getTimeZoneState")?;
        Self::unimplemented("getTimeZoneState")
    }
    fn r#confirmTimeZone(&self, _time_zone_id: Option<&str>) -> binder::Result<bool> {
        self.enforce_manage("confirmTimeZone")?;
        Self::unimplemented("confirmTimeZone")
    }
}

/// Objects.requireNonNull.
fn require_non_null<T>(method: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| {
        atl_diag::refused(INTERFACE, &format!("{method}: required argument is null"));
        Status::new_exception_str(
            ExceptionCode::NULL_POINTER,
            Some("required argument is null".to_owned()),
        )
    })
}

/// The `time_zone_detector` binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnTimeZoneDetectorService::new_binder(
        TimeZoneDetectorService { permissions },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ordinary app (uid 10012) without the permission: ContextImpl.enforce's text, `message: uid N does not have P.`
    #[test]
    fn app_without_the_permission_is_denied_with_aosps_message() {
        let denied = |_: u32, _: &[&str], _: bool| false;
        assert_eq!(
            enforce_calling(10012, MANAGE_TIME_AND_ZONE_DETECTION, MANAGE_MESSAGE, denied),
            Err("manage time and time zone detection: uid 10012 does not have android.permission.MANAGE_TIME_AND_ZONE_DETECTION.".to_owned())
        );
    }

    /// The decision is asked for exactly the one permission, for the binder caller's uid, with AllOf semantics.
    #[test]
    fn holder_passes_and_the_question_names_one_permission() {
        let holds = |uid: u32, p: &[&str], any: bool| {
            uid == 10001 && p == ["android.permission.MANAGE_TIME_AND_ZONE_DETECTION"] && !any
        };
        assert_eq!(
            enforce_calling(10001, MANAGE_TIME_AND_ZONE_DETECTION, MANAGE_MESSAGE, holds),
            Ok(())
        );
        assert!(
            enforce_calling(10002, MANAGE_TIME_AND_ZONE_DETECTION, MANAGE_MESSAGE, holds).is_err()
        );
    }
}
