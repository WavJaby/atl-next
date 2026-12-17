// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.IntentSender (IntentSender.java writeToParcel:397-399): one strong binder, the IIntentSender's. The NULL flag before it is the caller's (libbinder's Option impl).
//! A null binder is refused: the CREATOR (:401-408) reads it as a null IntentSender, which the writer never sends for a non-null one.

use binder::SpIBinder;

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, PartialEq)]
pub struct IntentSender {
    /// the IIntentSender's binder
    pub target: SpIBinder,
}

impl Part for IntentSender {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &Some(self.target.clone()))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        match r_binder(p)? {
            Some(target) => Ok(IntentSender { target }),
            None => Err(crate::refuse("android.content.IntentSender.target (null)")),
        }
    }
}

crate::codec!(IntentSender);
