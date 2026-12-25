// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.time.TimeCapabilitiesAndConfig (app/time/TimeCapabilitiesAndConfig.java writeToParcel :69): writeParcelable of the TimeCapabilities (TimeCapabilities.java :81: the user id, two capability ints)
//! and of the TimeConfiguration (TimeConfiguration.java :87: a Bundle of booleans). Modelled as a service answers it: neither part null, the configuration complete (`isComplete`); else refused (counted).

use crate::codecs::android::os::Bundle::{Bundle, Value};
use crate::parcel::*;
use crate::parts::*;

const CAPABILITIES: &str = "android.app.time.TimeCapabilities";
const CONFIGURATION: &str = "android.app.time.TimeConfiguration";
/// TimeConfiguration.SETTING_AUTO_DETECTION_ENABLED.
const AUTO_DETECTION_ENABLED: &str = "autoDetectionEnabled";

/// Capabilities.CAPABILITY_NOT_SUPPORTED (app/time/Capabilities.java:53): the device cannot do it.
pub const CAPABILITY_NOT_SUPPORTED: i32 = 10;
/// Capabilities.CAPABILITY_NOT_ALLOWED (Capabilities.java:62): the device could, the user may not.
pub const CAPABILITY_NOT_ALLOWED: i32 = 20;

/// android.app.time.TimeCapabilities; the capabilities are Capabilities.CAPABILITY_*.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeCapabilities {
    pub user_id: i32,
    pub configure_auto_detection_enabled: i32,
    pub set_manual_time: i32,
}

/// android.app.time.TimeConfiguration, complete.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeConfiguration {
    pub auto_detection_enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeCapabilitiesAndConfig {
    pub capabilities: TimeCapabilities,
    pub configuration: TimeConfiguration,
}

impl Part for TimeCapabilities {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.user_id)?;
        w_i32(p, self.configure_auto_detection_enabled)?;
        w_i32(p, self.set_manual_time)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(TimeCapabilities {
            user_id: r_i32(p)?,
            configure_auto_detection_enabled: r_i32(p)?,
            set_manual_time: r_i32(p)?,
        })
    }
}

impl Part for TimeConfiguration {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        Bundle::from_entries([(
            AUTO_DETECTION_ENABLED.to_owned(),
            Value::Bool(self.auto_detection_enabled),
        )])
        .write(p)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let [auto_detection_enabled] =
            Bundle::read(p)?.bools([AUTO_DETECTION_ENABLED], CONFIGURATION)?;
        Ok(TimeConfiguration {
            auto_detection_enabled,
        })
    }
}

impl Part for TimeCapabilitiesAndConfig {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_parcelable(p, CAPABILITIES, Some(&self.capabilities))?;
        w_parcelable(p, CONFIGURATION, Some(&self.configuration))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(TimeCapabilitiesAndConfig {
            capabilities: r_parcelable_non_null(p, CAPABILITIES, CAPABILITIES)?,
            configuration: r_parcelable_non_null(p, CONFIGURATION, CONFIGURATION)?,
        })
    }
}

crate::codec!(TimeCapabilitiesAndConfig);
