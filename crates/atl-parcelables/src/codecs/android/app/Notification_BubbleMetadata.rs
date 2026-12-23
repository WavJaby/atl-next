// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.Notification.BubbleMetadata (app/Notification.java writeToParcel :12843-12866, private BubbleMetadata(Parcel) :12645-12665), field for field.
//! Notification writes it as a presence word + value (writeToParcelImpl :3664-3671). The shortcut id is written only when non-empty (TextUtils.isEmpty), so "" reads back as absent and writes as 0.

use crate::codecs::android::app::PendingIntent::PendingIntent;
use crate::codecs::android::graphics::drawable::Icon::Icon;
use crate::parcel::*;
use crate::parts::*;

/// BubbleMetadata's parcelled fields (the `m` prefix dropped). `intent` is absent for a shortcut-based bubble.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Notification_BubbleMetadata {
    pub intent: Option<PendingIntent>,
    pub icon: Option<Icon>,
    pub desired_height: i32,
    pub flags: i32,
    pub delete_intent: Option<PendingIntent>,
    pub desired_height_res_id: i32,
    pub shortcut_id: Option<String>,
}

impl Part for Notification_BubbleMetadata {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_typed(p, &self.intent)?;
        w_typed(p, &self.icon)?;
        w_i32(p, self.desired_height)?;
        w_i32(p, self.flags)?;
        w_typed(p, &self.delete_intent)?;
        w_i32(p, self.desired_height_res_id)?;
        match self.shortcut_id.as_deref() {
            Some(id) if !id.is_empty() => {
                w_present(p, true)?;
                w_str8(p, &Some(id.to_owned()))
            }
            _ => w_present(p, false),
        }
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Notification_BubbleMetadata {
            intent: r_typed(p)?,
            icon: r_typed(p)?,
            desired_height: r_i32(p)?,
            flags: r_i32(p)?,
            delete_intent: r_typed(p)?,
            desired_height_res_id: r_i32(p)?,
            shortcut_id: if r_present(p)? { r_str8(p)? } else { None },
        })
    }
}

crate::codec!(Notification_BubbleMetadata);
