// SPDX-License-Identifier: AGPL-3.0-or-later
//! Notification parts that no AIDL declares as parcelables (bp2ninja aidlcrates.go takes a codec file only for a declared type), embedded by Notification.rs or sent by ATL's own tests:
//! android.app.Notification.BubbleMetadata (app/Notification.java writeToParcel :12843-12866, private BubbleMetadata(Parcel) :12645-12665), field for field.
//! Notification writes it as a presence word + value (writeToParcelImpl :3664-3671). The shortcut id is written only when non-empty (TextUtils.isEmpty), so "" reads back as absent and writes as 0.
//! android.app.RemoteInput (app/RemoteInput.java writeToParcel :554-562, private RemoteInput(Parcel) :368-376), field for field: an Action's reply field.
//! RemoteInput wire: String16 result key, CharSequence label, CharSequence[] choices (-1 null, else count + each CharSequence), flags, editChoicesBeforeSending, Bundle extras,
//! ArraySet<String> allowed data types (count or -1, then each as writeValue: VAL_STRING + String16).

use crate::codecs::android::app::PendingIntent::PendingIntent;
use crate::codecs::android::graphics::drawable::Icon::Icon;
use crate::codecs::android::os::Bundle::{Bundle, r_bundle, w_bundle};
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

/// RemoteInput's parcelled fields (the `m` prefix dropped). `choices` and `allowed_data_types` keep null (-1) apart from empty.
/// No PartialEq: Bundle has none.
#[derive(Debug, Clone, Default)]
pub struct RemoteInput {
    pub result_key: Option<String>,
    pub label: Option<String>,
    pub choices: Option<Vec<Option<String>>>,
    pub flags: i32,
    pub edit_choices_before_sending: i32,
    pub extras: Option<Bundle>,
    pub allowed_data_types: Option<Vec<String>>,
}

/// Parcel.VAL_STRING (Parcel.java): writeValue's type code for a String.
const VAL_STRING: i32 = 0;

fn w_char_sequences(p: &mut In<'_>, v: &Option<Vec<Option<String>>>) -> Result<()> {
    match v {
        None => w_i32(p, -1),
        Some(items) => {
            w_i32(p, len_i32(items.len())?)?;
            items.iter().try_for_each(|s| w_char_sequence(p, s))
        }
    }
}

fn r_char_sequences(p: &In<'_>) -> Result<Option<Vec<Option<String>>>> {
    let n = r_i32(p)?;
    if n < 0 {
        return Ok(None);
    }
    (0..n)
        .map(|_| r_char_sequence(p))
        .collect::<Result<_>>()
        .map(Some)
}

/// Parcel.writeArraySet of Strings: -1 null, else the count and each as writeValue.
fn w_string_array_set(p: &mut In<'_>, v: &Option<Vec<String>>) -> Result<()> {
    match v {
        None => w_i32(p, -1),
        Some(items) => {
            w_i32(p, len_i32(items.len())?)?;
            items.iter().try_for_each(|s| {
                w_i32(p, VAL_STRING)?;
                w_str16(p, &Some(s.clone()))
            })
        }
    }
}

fn r_string_array_set(p: &In<'_>) -> Result<Option<Vec<String>>> {
    let n = r_i32(p)?;
    if n < 0 {
        return Ok(None);
    }
    (0..n)
        .map(|_| {
            if r_i32(p)? != VAL_STRING {
                return Err(crate::refuse(
                    "android.app.RemoteInput.allowedDataTypes (value type)",
                ));
            }
            r_str16(p)?
                .ok_or_else(|| crate::refuse("android.app.RemoteInput.allowedDataTypes (null)"))
        })
        .collect::<Result<_>>()
        .map(Some)
}

impl Part for RemoteInput {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.result_key)?;
        w_char_sequence(p, &self.label)?;
        w_char_sequences(p, &self.choices)?;
        w_i32(p, self.flags)?;
        w_i32(p, self.edit_choices_before_sending)?;
        w_bundle(p, &self.extras)?;
        w_string_array_set(p, &self.allowed_data_types)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(RemoteInput {
            result_key: r_str16(p)?,
            label: r_char_sequence(p)?,
            choices: r_char_sequences(p)?,
            flags: r_i32(p)?,
            edit_choices_before_sending: r_i32(p)?,
            extras: r_bundle(p)?,
            allowed_data_types: r_string_array_set(p)?,
        })
    }
}

crate::codec!(RemoteInput);
