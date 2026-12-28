// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.media.session.MediaSession.Token (MediaSession.java writeToParcel): the owner uid and the ISessionController binder. Equality is the binder (Token.equals).

use binder::SpIBinder;

use crate::parcel::*;
use crate::parts::*;

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaSession_Token {
    pub uid: i32,
    pub controller: Option<SpIBinder>,
}

impl Part for MediaSession_Token {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.uid)?;
        w_binder(p, &self.controller)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(MediaSession_Token {
            uid: r_i32(p)?,
            controller: r_binder(p)?,
        })
    }
}

crate::codec!(MediaSession_Token);
