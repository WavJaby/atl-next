// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.app.NotificationChannelGroup (app/NotificationChannelGroup.java writeToParcel :128-155, NotificationChannelGroup(Parcel) :94-120), field for field. `writeByte` is writeInt (presence words).
//! The channel list is `writeParcelable(new ParceledListSlice<>(mChannels))`: the class name, then the slice, so a group carries a nested slice of [`NotificationChannel`]s.
//! Reading trims id, name and description to MAX_TEXT_LENGTH as the Java reader does; an absent name reads as "" (Java's `mName = ""`).

use super::NotificationChannel::{NotificationChannel, r_flagged_str, trimmed, w_flagged_str};
use crate::codecs::android::content::pm::ParceledListSlice::ParceledListSlice;
use crate::parcel::*;
use crate::parts::*;

/// The class name `writeParcelable` writes for the channel list.
const SLICE_CLASS: &str = "android.content.pm.ParceledListSlice";

/// NotificationChannelGroup's parcelled fields (the `m` prefix dropped). `name` is a CharSequence in Java, written as its `toString()`.
#[derive(Debug, Clone, Default)]
pub struct NotificationChannelGroup {
    pub id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub channels: Vec<NotificationChannel>,
    pub blocked: bool,
    pub user_locked_fields: i32,
}

impl Part for NotificationChannelGroup {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_flagged_str(p, &self.id)?;
        w_flagged_str(p, &self.name)?;
        w_flagged_str(p, &self.description)?;
        w_present(p, true)?;
        w_str16(p, &Some(SLICE_CLASS.to_owned()))?;
        ParceledListSlice::<()>::new(self.channels.clone()).write(p)?;
        w_bool(p, self.blocked)?;
        w_i32(p, self.user_locked_fields)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let id = r_flagged_str(p)?;
        let name = if r_present(p)? {
            r_str16(p).map(trimmed)?
        } else {
            Some(String::new())
        };
        let description = r_flagged_str(p)?;
        let channels = if r_present(p)? {
            match r_str16(p)?.as_deref() {
                Some(SLICE_CLASS) => ParceledListSlice::<()>::read(p)?
                    .of::<NotificationChannel>()
                    .cloned()
                    .collect(),
                _ => {
                    return Err(crate::refuse(
                        "android.app.NotificationChannelGroup (channels class)",
                    ));
                }
            }
        } else {
            Vec::new()
        };
        Ok(NotificationChannelGroup {
            id,
            name,
            description,
            channels,
            blocked: r_bool(p)?,
            user_locked_fields: r_i32(p)?,
        })
    }
}

crate::codec!(NotificationChannelGroup);
