// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.verify.domain.DomainOwner (DomainOwner.java writeToParcel :144-152 / DomainOwner(Parcel) :161-175): a flag byte written as an int (0x2 = overrideable), then the package name.

use crate::parcel::*;
use crate::parts::*;

/// mOverrideable is the codegen flag 0x2.
const OVERRIDEABLE: i32 = 0x2;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainOwner {
    pub package_name: String,
    pub overrideable: bool,
}

impl Part for DomainOwner {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, if self.overrideable { OVERRIDEABLE } else { 0 })?;
        w_str16(p, &Some(self.package_name.clone()))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let flags = r_i32(p)?;
        Ok(DomainOwner {
            overrideable: flags & OVERRIDEABLE != 0,
            package_name: r_str16(p)?.ok_or_else(|| {
                crate::refuse("android.content.pm.verify.domain.DomainOwner (null package)")
            })?,
        })
    }
}

crate::codec!(DomainOwner);
