// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.health.HealthStatsParceler (os/health/HealthStatsParceler.java writeToParcel :66-73 -> HealthStatsWriter.flattenToParcel :165-221; HealthStats(Parcel) :131-183): the data type name, then
//! five counts (timer fields, measurement fields, stats, timers, measurements) each followed by that many entries. Only a stats object with no field set is modelled
//! (what BatteryStatsService.getHealthStatsForUidLocked builds for a uid with no battery data: a bare HealthStatsWriter); a reply with entries is refused.

use crate::parcel::*;
use crate::parts::*;

/// The five entry counts after the data type.
const COUNTS: usize = 5;

/// A HealthStats with no field set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HealthStatsParceler {
    /// HealthKeys.Constants.getDataType(): the key class's simple name (`UidHealthStats`)
    pub data_type: String,
}

impl Part for HealthStatsParceler {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &Some(self.data_type.clone()))?;
        (0..COUNTS).try_for_each(|_| w_i32(p, 0))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let data_type = r_str16(p)?.unwrap_or_default();
        for _ in 0..COUNTS {
            if r_i32(p)? != 0 {
                return Err(crate::refuse(
                    "android.os.health.HealthStatsParceler (entries)",
                ));
            }
        }
        Ok(HealthStatsParceler { data_type })
    }
}

crate::codec!(HealthStatsParceler);
