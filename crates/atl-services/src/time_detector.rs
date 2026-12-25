// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `time_detector` service (Context.TIME_DETECTOR_SERVICE): TimeDetectorImpl's constructor needs it (SystemServiceRegistry getServiceOrThrow), else getSystemService returns null and an app that
//! uses the manager unchecked dies with an NPE (Google's setupwizard, at every process start); TimeManager's constructor needs it too (with `time_zone_detector`).
//! Behaviour = TimeDetectorService (ITimeDetectorService.Stub): every call starts with `enforceCallingPermission` on a signature / privileged permission, so an ordinary app is answered a SecurityException
//! with AOSP's message. The host owns the clock, so there is no time detection strategy: `getCapabilitiesAndConfig` answers what AOSP answers on a device without automatic detection whose user may not set the time
//! ([`capabilities_and_config`]). Listeners are accepted and dropped: nothing here changes the configuration.
//! `getTimeState` answers UNKNOWN_TRANSACTION (counted): `userShouldConfirmTime` is the confidence AOSP's strategy keeps for each clock change it makes, and nothing here knows how sure the host is of its clock.
//! Left out: the calls whose argument is a parcelable without a codec (`updateConfiguration`, `confirmTime`, `setManualTime`, `suggestExternalTime`, `suggestManualTime`, `suggestTelephonyTime`): the stub refuses
//! the argument first (counted `refused-parcel`, BAD_VALUE) where AOSP would check the permission first (MANAGE_TIME_AND_ZONE_DETECTION, SUGGEST_EXTERNAL_TIME, SUGGEST_MANUAL_TIME_AND_ZONE, SUGGEST_TELEPHONY_TIME_AND_ZONE).
//! Also left out: `latestNetworkTime` (no permission; AOSP throws ParcelableException(DateTimeException "Missing network time fix") without a network time suggestion, a wire form this stub cannot send): UNKNOWN_TRANSACTION, counted.

use std::sync::Arc;

use atl_aidl::aidl::android::app::time::ITimeDetectorListener::ITimeDetectorListener;
use atl_aidl::aidl::android::app::timedetector::ITimeDetectorService::{
    BnTimeDetectorService, ITimeDetectorService,
};
use atl_parcelables::android::app::time::{TimeCapabilitiesAndConfig, TimeState};
use atl_parcelables::codecs::android::app::time::TimeCapabilitiesAndConfig::{
    CAPABILITY_NOT_ALLOWED, CAPABILITY_NOT_SUPPORTED, TimeCapabilities, TimeConfiguration,
};
use binder::{BinderFeatures, Interface, SpIBinder, StatusCode, Strong};

use crate::enforce::{calling_user, enforce_calling_permission, require_non_null};
use crate::packages::Permissions;

const INTERFACE: &str = "ITimeDetectorService";
/// Manifest.permission.MANAGE_TIME_AND_ZONE_DETECTION: the permission every call this service serves enforces (enforceManageTimeDetectorPermission).
const MANAGE_TIME_AND_ZONE_DETECTION: &str = "android.permission.MANAGE_TIME_AND_ZONE_DETECTION";
/// enforceManageTimeDetectorPermission's message.
const MANAGE_MESSAGE: &str = "manage time and time zone detection";

struct TimeDetectorService {
    permissions: Arc<Permissions>,
}

/// ConfigurationInternal.createCapabilitiesAndConfig (timedetector/ConfigurationInternal.java) with isAutoDetectionSupported and isUserConfigAllowed both false.
/// The refusal to set the time is the host's, not a DISALLOW_CONFIG_DATE_TIME restriction (user.rs reports none).
/// The configuration is the stored setting, whether or not detection is supported (timeConfiguration): Settings.Global.AUTO_TIME at SettingsProvider's default (def_auto_time, true); an app's write to it is not followed.
fn capabilities_and_config(user_id: i32) -> TimeCapabilitiesAndConfig {
    TimeCapabilitiesAndConfig {
        capabilities: TimeCapabilities {
            user_id,
            configure_auto_detection_enabled: CAPABILITY_NOT_SUPPORTED,
            set_manual_time: CAPABILITY_NOT_ALLOWED,
        },
        configuration: TimeConfiguration {
            auto_detection_enabled: true,
        },
    }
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
    fn r#getCapabilitiesAndConfig(&self) -> binder::Result<Option<TimeCapabilitiesAndConfig>> {
        self.enforce_manage("getCapabilitiesAndConfig")?;
        atl_diag::answered(INTERFACE, "getCapabilitiesAndConfig (the host's clock)");
        Ok(Some(capabilities_and_config(calling_user())))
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
    fn r#getTimeState(&self) -> binder::Result<Option<TimeState>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers from Capabilities.java: 10 not supported, 20 not allowed.
    #[test]
    fn the_hosts_clock_is_neither_detected_nor_settable() {
        let answer = capabilities_and_config(10);
        assert_eq!(answer.capabilities.user_id, 10);
        assert_eq!(answer.capabilities.configure_auto_detection_enabled, 10);
        assert_eq!(answer.capabilities.set_manual_time, 20);
        assert!(answer.configuration.auto_detection_enabled);
    }
}
