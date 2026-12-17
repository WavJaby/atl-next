// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.net.NetworkStats (Connectivity framework-t/src/android/net/NetworkStats.java writeToParcel / NetworkStats(Parcel)): elapsed time, row count, capacity, then one array per column.
//! Java writes each column whole, so its length is the capacity, not `size`; a table with no columns (`clear`) writes them as null.

use crate::parcel::*;
use crate::parts::Part;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkStats {
    pub elapsed_realtime: i64,
    pub size: i32,
    pub capacity: i32,
    pub iface: Option<Vec<Option<String>>>,
    pub uid: Option<Vec<i32>>,
    pub set: Option<Vec<i32>>,
    pub tag: Option<Vec<i32>>,
    pub metered: Option<Vec<i32>>,
    pub roaming: Option<Vec<i32>>,
    pub default_network: Option<Vec<i32>>,
    pub rx_bytes: Option<Vec<i64>>,
    pub rx_packets: Option<Vec<i64>>,
    pub tx_bytes: Option<Vec<i64>>,
    pub tx_packets: Option<Vec<i64>>,
    pub operations: Option<Vec<i64>>,
}

impl Part for NetworkStats {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i64(p, self.elapsed_realtime)?;
        w_i32(p, self.size)?;
        w_i32(p, self.capacity)?;
        w_str16_array(p, &self.iface)?;
        for column in [
            &self.uid,
            &self.set,
            &self.tag,
            &self.metered,
            &self.roaming,
            &self.default_network,
        ] {
            w_i32_array(p, column)?;
        }
        for column in [
            &self.rx_bytes,
            &self.rx_packets,
            &self.tx_bytes,
            &self.tx_packets,
            &self.operations,
        ] {
            w_i64_array(p, column)?;
        }
        Ok(())
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(NetworkStats {
            elapsed_realtime: r_i64(p)?,
            size: r_i32(p)?,
            capacity: r_i32(p)?,
            iface: r_str16_array(p)?,
            uid: r_i32_array(p)?,
            set: r_i32_array(p)?,
            tag: r_i32_array(p)?,
            metered: r_i32_array(p)?,
            roaming: r_i32_array(p)?,
            default_network: r_i32_array(p)?,
            rx_bytes: r_i64_array(p)?,
            rx_packets: r_i64_array(p)?,
            tx_bytes: r_i64_array(p)?,
            tx_packets: r_i64_array(p)?,
            operations: r_i64_array(p)?,
        })
    }
}

crate::codec!(NetworkStats);
