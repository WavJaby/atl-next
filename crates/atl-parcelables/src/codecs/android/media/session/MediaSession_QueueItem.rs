// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.session.MediaSession.QueueItem: MediaDescription (MediaDescription.java writeToParcel), then the long id. The service only forwards items, so the parcelled range is walked and kept as it came (spans, bitmaps).

use binder::binder_impl::Parcel;

use crate::codecs::android::os::Bundle::{Body, r_bundle};
use crate::parcel::*;
use crate::parts::*;

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Default)]
pub struct MediaSession_QueueItem {
    raw: Body,
}

fn walk(p: &In<'_>) -> Result<()> {
    r_str16(p)?; // mediaId
    for _ in 0..3 {
        r_char_sequence(p)?; // title, subtitle, description
    }
    r_parcelable_bitmap(p)?;
    r_parcelable_uri(p)?;
    r_bundle(p)?;
    r_parcelable_uri(p)?;
    r_i64(p)?; // queue id
    Ok(())
}

impl Part for MediaSession_QueueItem {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let raw = self.raw.lock();
        let length = raw.get_data_size();
        if length == 0 {
            return Err(crate::refuse(
                "android.media.session.MediaSession (not decoded)",
            ));
        }
        p.append_from(&*raw, 0, length)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let start = p.get_data_position();
        walk(p)?;
        let end = p.get_data_position();
        let mut raw = Parcel::new();
        raw.append_from(p, start, end - start)?;
        p.set_data_position_checked(end)?;
        Ok(MediaSession_QueueItem {
            raw: Body::new(raw),
        })
    }
}

crate::codec!(MediaSession_QueueItem);
