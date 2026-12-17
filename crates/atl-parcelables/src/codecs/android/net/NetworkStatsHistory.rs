// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.net.NetworkStatsHistory (Connectivity framework-t/src/android/net/NetworkStatsHistory.java writeToParcel / NetworkStatsHistory(Parcel)): the bucket duration, one array per bucket column (null for a column
//! the history does not keep), then the total bytes. Each array holds the used buckets only (ParcelUtils.writeLongArray).

use crate::parcel::*;
use crate::parts::Part;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkStatsHistory {
    pub bucket_duration: i64,
    /// Never null on the wire: the reader takes the bucket count from its length.
    pub bucket_start: Option<Vec<i64>>,
    pub active_time: Option<Vec<i64>>,
    pub rx_bytes: Option<Vec<i64>>,
    pub rx_packets: Option<Vec<i64>>,
    pub tx_bytes: Option<Vec<i64>>,
    pub tx_packets: Option<Vec<i64>>,
    pub operations: Option<Vec<i64>>,
    pub total_bytes: i64,
}

impl Part for NetworkStatsHistory {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i64(p, self.bucket_duration)?;
        for column in [
            &self.bucket_start,
            &self.active_time,
            &self.rx_bytes,
            &self.rx_packets,
            &self.tx_bytes,
            &self.tx_packets,
            &self.operations,
        ] {
            w_i64_array(p, column)?;
        }
        w_i64(p, self.total_bytes)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(NetworkStatsHistory {
            bucket_duration: r_i64(p)?,
            bucket_start: r_i64_array(p)?,
            active_time: r_i64_array(p)?,
            rx_bytes: r_i64_array(p)?,
            rx_packets: r_i64_array(p)?,
            tx_bytes: r_i64_array(p)?,
            tx_packets: r_i64_array(p)?,
            operations: r_i64_array(p)?,
            total_bytes: r_i64(p)?,
        })
    }
}

crate::codec!(NetworkStatsHistory);
