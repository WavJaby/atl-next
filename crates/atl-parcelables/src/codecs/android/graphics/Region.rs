// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.graphics.Region as a parcelable (frameworks/base/libs/hwui/jni/Region.cpp Region_writeToParcel / Region_createFromParcel: an int32 vector of rects, four int32s each, left top right
//! bottom), as IWindowSession.setInsets carries the window's touchable region. Empty = no rects. A count that is not a multiple of four, or negative, is refused.

use crate::parcel::*;
use crate::parts::{Part, Rect};

/// The region's rects, in the order Java's SkRegion iterator wrote them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Region {
    pub rects: Vec<Rect>,
}

impl Part for Region {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let ints = self
            .rects
            .iter()
            .flat_map(|r| [r.left, r.top, r.right, r.bottom])
            .collect();
        w_i32_array(p, &Some(ints))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        match r_i32_array(p)? {
            Some(ints) if ints.len() % 4 == 0 => Ok(Region {
                rects: ints
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&[left, top, right, bottom]| Rect {
                        left,
                        top,
                        right,
                        bottom,
                    })
                    .collect(),
            }),
            _ => Err(crate::refuse("android.graphics.Region.rects")),
        }
    }
}

crate::codec!(Region);
