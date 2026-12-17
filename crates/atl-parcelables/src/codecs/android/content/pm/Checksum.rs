// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.Checksum (content/pm/Checksum.java, writeToParcel / Parcel constructor): IPackageInstallerSession.setChecksums' array elements.

use crate::parcel::*;
use crate::parts::*;

/// Field order: type (int, Checksum.TYPE_*), value (byte array). Java's value is non-null; a null one decodes so the service can refuse it (PackageInstallerSession "Invalid checksum.").
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Checksum {
    pub kind: i32,
    pub value: Option<Vec<u8>>,
}

impl Part for Checksum {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.kind)?;
        w_bytes(p, self.value.as_deref())
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Self {
            kind: r_i32(p)?,
            value: r_bytes(p)?,
        })
    }
}

crate::codec!(Checksum);
