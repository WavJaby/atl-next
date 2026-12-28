// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.view.KeyEvent (KeyEvent.java writeToParcel): PARCEL_TOKEN_KEY_EVENT (2), then InputEvent and key fields.

use crate::parcel::*;
use crate::parts::*;

const PARCEL_TOKEN_KEY_EVENT: i32 = 2;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeyEvent {
    pub id: i32,
    pub device_id: i32,
    pub source: i32,
    pub display_id: i32,
    pub hmac: Option<Vec<u8>>,
    pub action: i32,
    pub key_code: i32,
    pub repeat_count: i32,
    pub meta_state: i32,
    pub scan_code: i32,
    pub flags: i32,
    pub down_time: i64,
    pub event_time: i64,
    pub characters: Option<String>,
}

impl Part for KeyEvent {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, PARCEL_TOKEN_KEY_EVENT)?;
        for v in [self.id, self.device_id, self.source, self.display_id] {
            w_i32(p, v)?;
        }
        w_bytes(p, self.hmac.as_deref())?;
        for v in [
            self.action,
            self.key_code,
            self.repeat_count,
            self.meta_state,
            self.scan_code,
            self.flags,
        ] {
            w_i32(p, v)?;
        }
        w_i64(p, self.down_time)?;
        w_i64(p, self.event_time)?;
        w_str16(p, &self.characters)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        if r_i32(p)? != PARCEL_TOKEN_KEY_EVENT {
            return Err(crate::refuse("android.view.KeyEvent (token)"));
        }
        Ok(KeyEvent {
            id: r_i32(p)?,
            device_id: r_i32(p)?,
            source: r_i32(p)?,
            display_id: r_i32(p)?,
            hmac: r_bytes(p)?,
            action: r_i32(p)?,
            key_code: r_i32(p)?,
            repeat_count: r_i32(p)?,
            meta_state: r_i32(p)?,
            scan_code: r_i32(p)?,
            flags: r_i32(p)?,
            down_time: r_i64(p)?,
            event_time: r_i64(p)?,
            characters: r_str16(p)?,
        })
    }
}

crate::codec!(KeyEvent);
