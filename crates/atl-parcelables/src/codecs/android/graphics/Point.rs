// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.graphics.Point (graphics/Point.java writeToParcel / readFromParcel): two int32s, x then y. IDisplayManager.getStableDisplaySize returns one.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Part for Point {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.x)?;
        w_i32(p, self.y)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Point {
            x: r_i32(p)?,
            y: r_i32(p)?,
        })
    }
}

crate::codec!(Point);
