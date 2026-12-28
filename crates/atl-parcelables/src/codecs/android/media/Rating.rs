// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.Rating (Rating.java writeToParcel).

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rating {
    pub style: i32,
    pub value: f32,
}

impl Part for Rating {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.style)?;
        w_f32(p, self.value)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Rating {
            style: r_i32(p)?,
            value: r_f32(p)?,
        })
    }
}

crate::codec!(Rating);
