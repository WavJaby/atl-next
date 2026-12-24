// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.net.ProxyInfo (Connectivity framework/src/android/net/ProxyInfo.java writeToParcel / CREATOR), a direct proxy: no PAC script (byte 0), host and port, the exclusion list as one string and as an array.
//! A parcel byte is a 4-byte int. A PAC proxy is refused.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyInfo {
    /// Empty = the "no proxy" object ProxyTracker.sendProxyBroadcast sends.
    pub host: String,
    pub port: i32,
    /// Patterns of hosts reached directly.
    pub exclusions: Vec<String>,
}

impl Part for ProxyInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, 0)?;
        w_i32(p, 1)?;
        w_str16(p, &Some(self.host.clone()))?;
        w_i32(p, self.port)?;
        // buildDirectProxy(host, port, list): the string is the list joined by commas
        w_str16(p, &Some(self.exclusions.join(",")))?;
        w_str16_array(
            p,
            &Some(self.exclusions.iter().cloned().map(Some).collect()),
        )
    }

    fn read(p: &In<'_>) -> Result<Self> {
        if r_i32(p)? != 0 {
            return Err(crate::refuse("android.net.ProxyInfo (PAC)"));
        }
        let (host, port) = if r_i32(p)? != 0 {
            (r_str16(p)?.unwrap_or_default(), r_i32(p)?)
        } else {
            (String::new(), 0)
        };
        r_str16(p)?;
        Ok(ProxyInfo {
            host,
            port,
            exclusions: r_str16_array(p)?
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .collect(),
        })
    }
}

crate::codec!(ProxyInfo);
