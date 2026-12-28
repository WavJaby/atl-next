// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.MediaMetadata (MediaMetadata.java writeToParcel): the Bundle and the bitmap dimension limit.

use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct MediaMetadata {
    pub bundle: Option<Bundle>,
    pub bitmap_dimension_limit: i32,
}

impl Part for MediaMetadata {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_bundle(p, &self.bundle)?;
        w_i32(p, self.bitmap_dimension_limit)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(MediaMetadata {
            bundle: r_bundle(p)?,
            bitmap_dimension_limit: r_i32(p)?,
        })
    }
}

crate::codec!(MediaMetadata);
