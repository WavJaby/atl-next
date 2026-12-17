// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.ResultReceiver (os/ResultReceiver.java writeToParcel :114-121 / ResultReceiver(Parcel) :123-127): one strong binder, the receiver's IResultReceiver. The reader keeps a null binder as a
//! receiver whose `send` does nothing (`mReceiver == null`), so `target` is optional.

use binder::SpIBinder;

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default)]
pub struct ResultReceiver {
    /// the IResultReceiver's binder
    pub target: Option<SpIBinder>,
}

impl Part for ResultReceiver {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_binder(p, &self.target)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(ResultReceiver {
            target: r_binder(p)?,
        })
    }
}

crate::codec!(ResultReceiver);
