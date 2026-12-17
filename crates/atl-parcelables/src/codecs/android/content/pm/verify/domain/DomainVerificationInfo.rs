// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.verify.domain.DomainVerificationInfo (DomainVerificationInfo.java writeToParcel :333-341 / DomainVerificationInfo(Parcel) :349-370): the id (Parcelling.ForUUID: its String16 text), the package name, the host -> state map (DomainVerificationUtils.writeHostMap).

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainVerificationInfo {
    /// The UUID in its canonical text.
    pub identifier: String,
    pub package_name: String,
    /// host -> DomainVerificationInfo.STATE_*.
    pub host_to_state: Vec<(String, i32)>,
}

impl Part for DomainVerificationInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &Some(self.identifier.clone()))?;
        w_str16(p, &Some(self.package_name.clone()))?;
        w_host_map(p, &self.host_to_state)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        const NULL: &str = "android.content.pm.verify.domain.DomainVerificationInfo (null field)";
        Ok(DomainVerificationInfo {
            identifier: r_str16(p)?.ok_or_else(|| crate::refuse(NULL))?,
            package_name: r_str16(p)?.ok_or_else(|| crate::refuse(NULL))?,
            host_to_state: r_host_map(p)?,
        })
    }
}

crate::codec!(DomainVerificationInfo);
