// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `time_detector` service (Context.TIME_DETECTOR_SERVICE): TimeDetectorImpl's constructor needs it (SystemServiceRegistry getServiceOrThrow), else getSystemService returns null and an app that
//! uses the manager unchecked dies with an NPE (Google's setupwizard, at every process start); TimeManager's constructor needs it too (with `time_zone_detector`).
//! Behaviour = TimeDetectorService (ITimeDetectorService.Stub): every call starts with `enforceCallingPermission` on a signature / privileged permission, so an ordinary app is answered a SecurityException
//! with AOSP's message. A caller that holds the permission would reach the time detection strategy, which ATL has not got (the host owns the clock): `getCapabilitiesAndConfig` and `getTimeState` then answer
//! UNKNOWN_TRANSACTION (counted). Listeners are accepted and dropped: nothing changes the configuration, so AOSP would never notify them.
//! Left out: the calls whose argument is a parcelable without a codec (`updateConfiguration`, `confirmTime`, `setManualTime`, `suggestExternalTime`, `suggestManualTime`, `suggestTelephonyTime`): the stub refuses
//! the argument first (counted `refused-parcel`, BAD_VALUE) where AOSP would check the permission first (MANAGE_TIME_AND_ZONE_DETECTION, SUGGEST_EXTERNAL_TIME, SUGGEST_MANUAL_TIME_AND_ZONE, SUGGEST_TELEPHONY_TIME_AND_ZONE).
//! Also left out: `latestNetworkTime` (no permission; AOSP throws ParcelableException(DateTimeException "Missing network time fix") without a network time suggestion, a wire form this stub cannot send): UNKNOWN_TRANSACTION, counted.

use std::sync::Arc;

use atl_aidl::aidl::android::app::time::ITimeDetectorListener::ITimeDetectorListener;
use atl_aidl::aidl::android::app::timedetector::ITimeDetectorService::{
    BnTimeDetectorService, ITimeDetectorService,
};
use binder::{BinderFeatures, Interface, SpIBinder, StatusCode, Strong};

use crate::enforce::{enforce_calling_permission, require_non_null};
use crate::packages::Permissions;

const INTERFACE: &str = "ITimeDetectorService";
/// Manifest.permission.MANAGE_TIME_AND_ZONE_DETECTION: the permission every call this service serves enforces (enforceManageTimeDetectorPermission).
const MANAGE_TIME_AND_ZONE_DETECTION: &str = "android.permission.MANAGE_TIME_AND_ZONE_DETECTION";
/// enforceManageTimeDetectorPermission's message.
const MANAGE_MESSAGE: &str = "manage time and time zone detection";

struct TimeDetectorService {
    permissions: Arc<Permissions>,
}

impl Interface for TimeDetectorService {}

impl TimeDetectorService {
    /// enforceManageTimeDetectorPermission against the binder caller.
    fn enforce_manage(&self, method: &str) -> binder::Result<()> {
        enforce_calling_permission(
            &self.permissions,
            INTERFACE,
            method,
            MANAGE_TIME_AND_ZONE_DETECTION,
            MANAGE_MESSAGE,
        )
    }

    /// The permission held, the time detection strategy is what AOSP would run next: not there.
    fn unimplemented<T>(method: &str) -> binder::Result<T> {
        atl_diag::unimplemented_api!(&format!(
            "{INTERFACE}.{method} (no time detection strategy)"
        ));
        Err(StatusCode::UNKNOWN_TRANSACTION.into())
    }
}

impl ITimeDetectorService for TimeDetectorService {
    fn r#getCapabilitiesAndConfig(
        &self,
    ) -> binder::Result<Option<atl_parcelables::android::app::time::TimeCapabilitiesAndConfig>>
    {
        self.enforce_manage("getCapabilitiesAndConfig")?;
        Self::unimplemented("getCapabilitiesAndConfig")
    }
    /// Listener accepted, never notified (see the module doc).
    fn r#addListener(
        &self,
        listener: Option<&Strong<dyn ITimeDetectorListener>>,
    ) -> binder::Result<()> {
        self.enforce_manage("addListener")?;
        require_non_null(INTERFACE, "addListener", listener)?;
        Ok(())
    }
    fn r#removeListener(
        &self,
        listener: Option<&Strong<dyn ITimeDetectorListener>>,
    ) -> binder::Result<()> {
        self.enforce_manage("removeListener")?;
        require_non_null(INTERFACE, "removeListener", listener)?;
        Ok(())
    }
    fn r#getTimeState(
        &self,
    ) -> binder::Result<Option<atl_parcelables::android::app::time::TimeState>> {
        self.enforce_manage("getTimeState")?;
        Self::unimplemented("getTimeState")
    }
}

/// The `time_detector` binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnTimeDetectorService::new_binder(
        TimeDetectorService { permissions },
        BinderFeatures::default(),
    )
    .as_binder()
}
