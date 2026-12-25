// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.time.TimeZoneCapabilitiesAndConfig (app/time/TimeZoneCapabilitiesAndConfig.java writeToParcel :87): writeParcelable of the TimeZoneDetectorStatus (TimeZoneDetectorStatus.java :99: an int, then
//! writeParcelable of the telephony and the location algorithm status), the TimeZoneCapabilities (TimeZoneCapabilities.java :100) and the TimeZoneConfiguration (TimeZoneConfiguration.java :95: a Bundle of booleans).
//! Modelled as a service answers it: no part null, the configuration complete (`isComplete`), and no location provider's reported status (TimeZoneProviderStatus: only null); else refused (counted).

use crate::codecs::android::os::Bundle::{Bundle, Value};
use crate::parcel::*;
use crate::parts::*;

const DETECTOR_STATUS: &str = "android.app.time.TimeZoneDetectorStatus";
const TELEPHONY_STATUS: &str = "android.app.time.TelephonyTimeZoneAlgorithmStatus";
const LOCATION_STATUS: &str = "android.app.time.LocationTimeZoneAlgorithmStatus";
const CAPABILITIES: &str = "android.app.time.TimeZoneCapabilities";
const CONFIGURATION: &str = "android.app.time.TimeZoneConfiguration";
/// TimeZoneConfiguration.SETTING_*.
const AUTO_DETECTION_ENABLED: &str = "autoDetectionEnabled";
const GEO_DETECTION_ENABLED: &str = "geoDetectionEnabled";
const NOTIFICATIONS_ENABLED: &str = "notificationsEnabled";

/// DetectorStatusTypes.DETECTOR_STATUS_NOT_SUPPORTED (app/time/DetectorStatusTypes.java:61).
pub const DETECTOR_STATUS_NOT_SUPPORTED: i32 = 1;
/// DetectorStatusTypes.DETECTION_ALGORITHM_STATUS_NOT_SUPPORTED (DetectorStatusTypes.java:91).
pub const DETECTION_ALGORITHM_STATUS_NOT_SUPPORTED: i32 = 1;
/// LocationTimeZoneAlgorithmStatus.PROVIDER_STATUS_NOT_PRESENT (LocationTimeZoneAlgorithmStatus.java:72).
pub const PROVIDER_STATUS_NOT_PRESENT: i32 = 1;

/// android.app.time.TelephonyTimeZoneAlgorithmStatus: a DetectorStatusTypes.DETECTION_ALGORITHM_STATUS_*.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelephonyTimeZoneAlgorithmStatus {
    pub algorithm_status: i32,
}

/// android.app.time.LocationTimeZoneAlgorithmStatus: a DetectorStatusTypes.DETECTION_ALGORITHM_STATUS_* and each provider's PROVIDER_STATUS_*; the providers' reported statuses are null.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocationTimeZoneAlgorithmStatus {
    pub status: i32,
    pub primary_provider_status: i32,
    pub secondary_provider_status: i32,
}

/// android.app.time.TimeZoneDetectorStatus; `detector_status` is a DetectorStatusTypes.DETECTOR_STATUS_*.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeZoneDetectorStatus {
    pub detector_status: i32,
    pub telephony: TelephonyTimeZoneAlgorithmStatus,
    pub location: LocationTimeZoneAlgorithmStatus,
}

/// android.app.time.TimeZoneCapabilities; the capabilities are Capabilities.CAPABILITY_*.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeZoneCapabilities {
    pub user_id: i32,
    pub configure_auto_detection_enabled: i32,
    pub use_location_enabled: bool,
    pub configure_geo_detection_enabled: i32,
    pub set_manual_time_zone: i32,
    pub configure_notifications_enabled: i32,
}

/// android.app.time.TimeZoneConfiguration, complete.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeZoneConfiguration {
    pub auto_detection_enabled: bool,
    pub geo_detection_enabled: bool,
    pub notifications_enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeZoneCapabilitiesAndConfig {
    pub detector_status: TimeZoneDetectorStatus,
    pub capabilities: TimeZoneCapabilities,
    pub configuration: TimeZoneConfiguration,
}

impl Part for TelephonyTimeZoneAlgorithmStatus {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.algorithm_status)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(TelephonyTimeZoneAlgorithmStatus {
            algorithm_status: r_i32(p)?,
        })
    }
}

impl Part for LocationTimeZoneAlgorithmStatus {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.status)?;
        w_i32(p, self.primary_provider_status)?;
        w_class(p, None)?;
        w_i32(p, self.secondary_provider_status)?;
        w_class(p, None)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        // a reported status is a TimeZoneProviderStatus: any class name at all is one
        let no_report = |p: &In<'_>| match r_str16(p)? {
            None => Ok(()),
            Some(_) => Err(crate::refuse(
                "android.app.time.LocationTimeZoneAlgorithmStatus (provider reported status)",
            )),
        };
        let status = r_i32(p)?;
        let primary_provider_status = r_i32(p)?;
        no_report(p)?;
        let secondary_provider_status = r_i32(p)?;
        no_report(p)?;
        Ok(LocationTimeZoneAlgorithmStatus {
            status,
            primary_provider_status,
            secondary_provider_status,
        })
    }
}

impl Part for TimeZoneDetectorStatus {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.detector_status)?;
        w_parcelable(p, TELEPHONY_STATUS, Some(&self.telephony))?;
        w_parcelable(p, LOCATION_STATUS, Some(&self.location))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(TimeZoneDetectorStatus {
            detector_status: r_i32(p)?,
            telephony: r_parcelable_non_null(p, TELEPHONY_STATUS, TELEPHONY_STATUS)?,
            location: r_parcelable_non_null(p, LOCATION_STATUS, LOCATION_STATUS)?,
        })
    }
}

impl Part for TimeZoneCapabilities {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.user_id)?;
        w_i32(p, self.configure_auto_detection_enabled)?;
        w_bool(p, self.use_location_enabled)?;
        w_i32(p, self.configure_geo_detection_enabled)?;
        w_i32(p, self.set_manual_time_zone)?;
        w_i32(p, self.configure_notifications_enabled)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(TimeZoneCapabilities {
            user_id: r_i32(p)?,
            configure_auto_detection_enabled: r_i32(p)?,
            use_location_enabled: r_bool(p)?,
            configure_geo_detection_enabled: r_i32(p)?,
            set_manual_time_zone: r_i32(p)?,
            configure_notifications_enabled: r_i32(p)?,
        })
    }
}

impl Part for TimeZoneConfiguration {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        Bundle::from_entries(
            [
                (AUTO_DETECTION_ENABLED, self.auto_detection_enabled),
                (GEO_DETECTION_ENABLED, self.geo_detection_enabled),
                (NOTIFICATIONS_ENABLED, self.notifications_enabled),
            ]
            .map(|(k, v)| (k.to_owned(), Value::Bool(v))),
        )
        .write(p)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let [
            auto_detection_enabled,
            geo_detection_enabled,
            notifications_enabled,
        ] = Bundle::read(p)?.bools(
            [
                AUTO_DETECTION_ENABLED,
                GEO_DETECTION_ENABLED,
                NOTIFICATIONS_ENABLED,
            ],
            CONFIGURATION,
        )?;
        Ok(TimeZoneConfiguration {
            auto_detection_enabled,
            geo_detection_enabled,
            notifications_enabled,
        })
    }
}

impl Part for TimeZoneCapabilitiesAndConfig {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_parcelable(p, DETECTOR_STATUS, Some(&self.detector_status))?;
        w_parcelable(p, CAPABILITIES, Some(&self.capabilities))?;
        w_parcelable(p, CONFIGURATION, Some(&self.configuration))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(TimeZoneCapabilitiesAndConfig {
            detector_status: r_parcelable_non_null(p, DETECTOR_STATUS, DETECTOR_STATUS)?,
            capabilities: r_parcelable_non_null(p, CAPABILITIES, CAPABILITIES)?,
            configuration: r_parcelable_non_null(p, CONFIGURATION, CONFIGURATION)?,
        })
    }
}

crate::codec!(TimeZoneCapabilitiesAndConfig);
