// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.session.MediaController.PlaybackInfo (MediaController.java writeToParcel).

use crate::codecs::android::media::AudioAttributes::AudioAttributes;
use crate::parcel::*;
use crate::parts::*;

const ATTRIBUTES: &str = "android.media.AudioAttributes";

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Default)]
pub struct MediaController_PlaybackInfo {
    pub playback_type: i32,
    pub volume_control: i32,
    pub max_volume: i32,
    pub current_volume: i32,
    pub attributes: Option<AudioAttributes>,
    pub volume_control_id: Option<String>,
}

impl Part for MediaController_PlaybackInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.playback_type)?;
        w_i32(p, self.volume_control)?;
        w_i32(p, self.max_volume)?;
        w_i32(p, self.current_volume)?;
        match &self.attributes {
            None => w_class(p, None)?,
            Some(a) => {
                w_class(p, Some(ATTRIBUTES))?;
                a.write(p)?;
            }
        }
        w_str16(p, &self.volume_control_id)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(MediaController_PlaybackInfo {
            playback_type: r_i32(p)?,
            volume_control: r_i32(p)?,
            max_volume: r_i32(p)?,
            current_volume: r_i32(p)?,
            attributes: match r_class(p, ATTRIBUTES, ATTRIBUTES)? {
                Some(()) => Some(AudioAttributes::read(p)?),
                None => None,
            },
            volume_control_id: r_str16(p)?,
        })
    }
}

crate::codec!(MediaController_PlaybackInfo);
