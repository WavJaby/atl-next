// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.verify.domain.DomainSet (DomainSet.java parcelDomains / unparcelDomains :39-47, writeToParcel :107-112): the host set through DomainVerificationUtils.writeHostSet.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainSet {
    pub domains: Vec<String>,
}

impl Part for DomainSet {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_host_set(p, &self.domains)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(DomainSet {
            domains: r_host_set(p)?,
        })
    }
}

crate::codec!(DomainSet);
