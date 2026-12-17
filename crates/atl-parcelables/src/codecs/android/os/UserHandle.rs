// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.UserHandle (core/java/android/os/UserHandle.java writeToParcel): the user id as one int.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserHandle {
    pub identifier: i32,
}

impl Part for UserHandle {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.identifier)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(UserHandle {
            identifier: r_i32(p)?,
        })
    }
}

crate::codec!(UserHandle);
