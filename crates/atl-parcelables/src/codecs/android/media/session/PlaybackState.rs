// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.session.PlaybackState (PlaybackState.java writeToParcel). The service reads the first four fields (state, position, speed, update time) and rewrites position and time for MediaController.getPlaybackState; the rest (actions, custom actions, error text with its spans, extras) is walked and kept as it came.

use binder::binder_impl::Parcel;

use crate::codecs::android::os::Bundle::{Body, r_bundle};
use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct PlaybackState {
    pub state: i32,
    pub position: i64,
    pub speed: f32,
    pub update_time: i64,
    /// from mBufferedPosition to the end
    rest: Body,
}

fn walk_rest(p: &In<'_>) -> Result<()> {
    r_i64(p)?; // buffered position
    r_i64(p)?; // actions
    for _ in 0..r_i32(p)?.max(0) {
        // writeTypedList: a presence int and the CustomAction
        if r_i32(p)? != 0 {
            r_str16(p)?;
            r_char_sequence(p)?;
            r_i32(p)?;
            r_bundle(p)?;
        }
    }
    r_i64(p)?; // active queue item
    r_char_sequence(p)?;
    r_bundle(p)?;
    Ok(())
}

impl Part for PlaybackState {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let rest = self.rest.lock();
        let length = rest.get_data_size();
        if length == 0 {
            return Err(crate::refuse(
                "android.media.session.PlaybackState (not decoded)",
            ));
        }
        w_i32(p, self.state)?;
        w_i64(p, self.position)?;
        w_f32(p, self.speed)?;
        w_i64(p, self.update_time)?;
        p.append_from(&*rest, 0, length)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let (state, position, speed, update_time) = (r_i32(p)?, r_i64(p)?, r_f32(p)?, r_i64(p)?);
        let start = p.get_data_position();
        walk_rest(p)?;
        let end = p.get_data_position();
        let mut rest = Parcel::new();
        rest.append_from(p, start, end - start)?;
        p.set_data_position_checked(end)?;
        Ok(PlaybackState {
            state,
            position,
            speed,
            update_time,
            rest: Body::new(rest),
        })
    }
}

crate::codec!(PlaybackState);
