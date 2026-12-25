// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `time_zone_detector` service (Context.TIME_ZONE_DETECTOR_SERVICE): TimeZoneDetector's constructor needs it (SystemServiceRegistry getServiceOrThrow), else getSystemService returns null and an app that
//! uses the manager unchecked dies with an NPE (Google's setupwizard, at every process start).
//! Behaviour = TimeZoneDetectorService (ITimeZoneDetectorService.Stub): every call starts with `enforceCallingPermission` on a signature / privileged permission, so an ordinary app is answered a SecurityException
//! with AOSP's message. The host owns the zone, so there is no time zone strategy: `getCapabilitiesAndConfig` answers what AOSP answers on a device without automatic detection whose user may not set the zone
//! ([`capabilities_and_config`]). Listeners are accepted and dropped: nothing here changes the configuration.
//! `getTimeZoneState` and `confirmTimeZone` answer UNKNOWN_TRANSACTION (counted): both are about the confidence AOSP's strategy keeps in the zone it set, and nothing here knows how sure the host is of its zone.
//! Left out: the four calls whose argument is a parcelable without a codec (`updateConfiguration`, `setManualTimeZone`, `suggestManualTimeZone`, `suggestTelephonyTimeZone`): the stub refuses the argument first
//! (counted `refused-parcel`, BAD_VALUE) where AOSP would check the permission first.

use std::sync::Arc;

use atl_aidl::aidl::android::app::time::ITimeZoneDetectorListener::ITimeZoneDetectorListener;
use atl_aidl::aidl::android::app::timezonedetector::ITimeZoneDetectorService::{
    BnTimeZoneDetectorService, ITimeZoneDetectorService,
};
use atl_parcelables::android::app::time::{TimeZoneCapabilitiesAndConfig, TimeZoneState};
use atl_parcelables::codecs::android::app::time::TimeCapabilitiesAndConfig::{
    CAPABILITY_NOT_ALLOWED, CAPABILITY_NOT_SUPPORTED,
};
use atl_parcelables::codecs::android::app::time::TimeZoneCapabilitiesAndConfig::{
    DETECTION_ALGORITHM_STATUS_NOT_SUPPORTED, DETECTOR_STATUS_NOT_SUPPORTED,
    LocationTimeZoneAlgorithmStatus, PROVIDER_STATUS_NOT_PRESENT, TelephonyTimeZoneAlgorithmStatus,
    TimeZoneCapabilities, TimeZoneConfiguration, TimeZoneDetectorStatus,
};
use binder::{BinderFeatures, Interface, SpIBinder, StatusCode, Strong};

use crate::enforce::{calling_user, enforce_calling_permission, require_non_null};
use crate::packages::Permissions;

const INTERFACE: &str = "ITimeZoneDetectorService";
/// Manifest.permission.MANAGE_TIME_AND_ZONE_DETECTION: the permission every call this service serves enforces (enforceManageTimeZoneDetectorPermission).
const MANAGE_TIME_AND_ZONE_DETECTION: &str = "android.permission.MANAGE_TIME_AND_ZONE_DETECTION";
/// enforceManageTimeZoneDetectorPermission's message.
const MANAGE_MESSAGE: &str = "manage time and time zone detection";

struct TimeZoneDetectorService {
    permissions: Arc<Permissions>,
}

/// TimeZoneDetectorStrategyImpl.getCapabilitiesAndConfig on a device with neither telephony nor location detection (createTimeZoneDetectorStatus; ConfigurationInternal.asCapabilities, isUserConfigAllowed false)
/// and without time zone change notifications, which ATL does not post.
/// The refusal to set the zone is the host's, not a DISALLOW_CONFIG_DATE_TIME restriction (user.rs reports none).
/// The configuration is the stored settings, whether or not detection is supported (asConfiguration), at their defaults: AUTO_TIME_ZONE true (def_auto_time_zone), LOCATION_TIME_ZONE_DETECTION_ENABLED false,
/// TIME_ZONE_NOTIFICATIONS true (timezonedetector/ServiceConfigAccessorImpl.java); location is on (def_location_mode 3). An app's write to these settings is not followed.
fn capabilities_and_config(user_id: i32) -> TimeZoneCapabilitiesAndConfig {
    TimeZoneCapabilitiesAndConfig {
        detector_status: TimeZoneDetectorStatus {
            detector_status: DETECTOR_STATUS_NOT_SUPPORTED,
            telephony: TelephonyTimeZoneAlgorithmStatus {
                algorithm_status: DETECTION_ALGORITHM_STATUS_NOT_SUPPORTED,
            },
            // LocationTimeZoneAlgorithmStatus.NOT_SUPPORTED
            location: LocationTimeZoneAlgorithmStatus {
                status: DETECTION_ALGORITHM_STATUS_NOT_SUPPORTED,
                primary_provider_status: PROVIDER_STATUS_NOT_PRESENT,
                secondary_provider_status: PROVIDER_STATUS_NOT_PRESENT,
            },
        },
        capabilities: TimeZoneCapabilities {
            user_id,
            configure_auto_detection_enabled: CAPABILITY_NOT_SUPPORTED,
            use_location_enabled: true,
            configure_geo_detection_enabled: CAPABILITY_NOT_SUPPORTED,
            set_manual_time_zone: CAPABILITY_NOT_ALLOWED,
            configure_notifications_enabled: CAPABILITY_NOT_SUPPORTED,
        },
        configuration: TimeZoneConfiguration {
            auto_detection_enabled: true,
            geo_detection_enabled: false,
            notifications_enabled: true,
        },
    }
}

impl Interface for TimeZoneDetectorService {}

impl TimeZoneDetectorService {
    /// enforceManageTimeZoneDetectorPermission against the binder caller.
    fn enforce_manage(&self, method: &str) -> binder::Result<()> {
        enforce_calling_permission(
            &self.permissions,
            INTERFACE,
            method,
            MANAGE_TIME_AND_ZONE_DETECTION,
            MANAGE_MESSAGE,
        )
    }

    /// The permission held, the time zone strategy is what AOSP would run next: not there.
    fn unimplemented<T>(method: &str) -> binder::Result<T> {
        atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} (no time zone strategy)"));
        Err(StatusCode::UNKNOWN_TRANSACTION.into())
    }
}

impl ITimeZoneDetectorService for TimeZoneDetectorService {
    fn r#getCapabilitiesAndConfig(&self) -> binder::Result<Option<TimeZoneCapabilitiesAndConfig>> {
        self.enforce_manage("getCapabilitiesAndConfig")?;
        atl_diag::answered(INTERFACE, "getCapabilitiesAndConfig (the host's zone)");
        Ok(Some(capabilities_and_config(calling_user())))
    }
    /// Listener accepted, never notified (see the module doc).
    fn r#addListener(
        &self,
        listener: Option<&Strong<dyn ITimeZoneDetectorListener>>,
    ) -> binder::Result<()> {
        self.enforce_manage("addListener")?;
        require_non_null(INTERFACE, "addListener", listener)?;
        Ok(())
    }
    fn r#removeListener(
        &self,
        listener: Option<&Strong<dyn ITimeZoneDetectorListener>>,
    ) -> binder::Result<()> {
        self.enforce_manage("removeListener")?;
        require_non_null(INTERFACE, "removeListener", listener)?;
        Ok(())
    }
    fn r#getTimeZoneState(&self) -> binder::Result<Option<TimeZoneState>> {
        self.enforce_manage("getTimeZoneState")?;
        Self::unimplemented("getTimeZoneState")
    }
    fn r#confirmTimeZone(&self, _time_zone_id: Option<&str>) -> binder::Result<bool> {
        self.enforce_manage("confirmTimeZone")?;
        Self::unimplemented("confirmTimeZone")
    }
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

    /// Numbers from Capabilities.java (10 not supported, 20 not allowed), DetectorStatusTypes.java and LocationTimeZoneAlgorithmStatus.java (1 not supported, 1 not present).
    #[test]
    fn the_hosts_zone_is_neither_detected_nor_settable() {
        let answer = capabilities_and_config(10);
        let status = &answer.detector_status;
        assert_eq!(status.detector_status, 1);
        assert_eq!(status.telephony.algorithm_status, 1);
        assert_eq!(status.location.status, 1);
        assert_eq!(status.location.primary_provider_status, 1);
        assert_eq!(status.location.secondary_provider_status, 1);
        let can = &answer.capabilities;
        assert_eq!(can.user_id, 10);
        assert_eq!(can.configure_auto_detection_enabled, 10);
        assert!(can.use_location_enabled);
        assert_eq!(can.configure_geo_detection_enabled, 10);
        assert_eq!(can.set_manual_time_zone, 20);
        assert_eq!(can.configure_notifications_enabled, 10);
        let set = &answer.configuration;
        assert!(set.auto_detection_enabled);
        assert!(!set.geo_detection_enabled);
        assert!(set.notifications_enabled);
    }
}
