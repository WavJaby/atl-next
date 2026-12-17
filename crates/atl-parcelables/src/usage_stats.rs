// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.usage.UsageStats (UsageStats.java writeToParcel :659-701 / CREATOR): the elements of IUsageStatsManager.queryUsageStats' ParceledListSlice.
//! Wire: package, 9 longs, launch / app launch / last event ints, the chooser-counts Bundle, the activities SparseIntArray (size, then key and value), the foreground-services Bundle.
//! Both Bundles are modelled empty only (int 0): ATL counts no chooser actions and no foreground services.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageStats {
    pub package_name: Option<String>,
    pub begin_time: i64,
    pub end_time: i64,
    pub last_time_used: i64,
    pub last_time_visible: i64,
    pub last_time_component_used: i64,
    pub last_time_foreground_service_used: i64,
    pub total_time_in_foreground: i64,
    pub total_time_visible: i64,
    pub total_time_foreground_service_used: i64,
    pub launch_count: i32,
    pub app_launch_count: i32,
    pub last_event: i32,
    /// activity instance -> its last event, keys ascending (SparseIntArray)
    pub activities: Vec<(i32, i32)>,
}

/// An empty Bundle (BaseBundle.writeToParcelInner writes only its int 0 length).
fn r_empty_bundle(p: &In<'_>) -> Result<()> {
    match r_i32(p)? {
        0 => Ok(()),
        _ => Err(crate::refuse("android.app.usage.UsageStats (bundle)")),
    }
}

impl Part for UsageStats {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.package_name)?;
        for v in [
            self.begin_time,
            self.end_time,
            self.last_time_used,
            self.last_time_visible,
            self.last_time_component_used,
            self.last_time_foreground_service_used,
            self.total_time_in_foreground,
            self.total_time_visible,
            self.total_time_foreground_service_used,
        ] {
            w_i64(p, v)?;
        }
        w_i32(p, self.launch_count)?;
        w_i32(p, self.app_launch_count)?;
        w_i32(p, self.last_event)?;
        w_i32(p, 0)?;
        w_i32(p, len_i32(self.activities.len())?)?;
        for (key, value) in &self.activities {
            w_i32(p, *key)?;
            w_i32(p, *value)?;
        }
        w_i32(p, 0)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let package_name = r_str16(p)?;
        let mut stats = UsageStats {
            package_name,
            begin_time: r_i64(p)?,
            end_time: r_i64(p)?,
            last_time_used: r_i64(p)?,
            last_time_visible: r_i64(p)?,
            last_time_component_used: r_i64(p)?,
            last_time_foreground_service_used: r_i64(p)?,
            total_time_in_foreground: r_i64(p)?,
            total_time_visible: r_i64(p)?,
            total_time_foreground_service_used: r_i64(p)?,
            launch_count: r_i32(p)?,
            app_launch_count: r_i32(p)?,
            last_event: r_i32(p)?,
            activities: Vec::new(),
        };
        r_empty_bundle(p)?;
        for _ in 0..r_i32(p)? {
            stats.activities.push((r_i32(p)?, r_i32(p)?));
        }
        r_empty_bundle(p)?;
        Ok(stats)
    }
}
