// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.AttributionSource (content/AttributionSource.java writeToParcel :617 / AttributionSource(Parcel) :184): `mAttributionSourceState.writeToParcel`, the Java-generated writer of the structured AIDL parcelable android.content.AttributionSourceState
//! (frameworks/native/libs/permission/aidl/android/content/AttributionSourceState.aidl): int32 size header, pid, uid, deviceId, packageName (String16), attributionTag (String16), token (binder), renouncedPermissions (String[] or null) and `next` (typed array: count, per element the non-null flag 1 and its own sized record).
//! Java's reading constructor also enforces the calling uid and pid during the unparcel (enforceCallingUid / enforceCallingPid); a codec only decodes, so the service that takes the source does that check itself.
//! Fields a newer AIDL revision appends after `next` are refused rather than skipped.

use binder::Parcelable;
use binder::SpIBinder;
use binder::binder_impl::BorrowedParcel;

use crate::parcel::*;
use crate::parts::Part;
use crate::refuse;

/// One AttributionSourceState.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttributionSourceNode {
    pub pid: i32,
    pub uid: i32,
    pub device_id: i32,
    pub package_name: Option<String>,
    pub attribution_tag: Option<String>,
    pub token: Option<SpIBinder>,
    pub renounced_permissions: Option<Vec<Option<String>>>,
    pub next: Vec<AttributionSourceNode>,
}

impl Parcelable for AttributionSourceNode {
    fn write_to_parcel(&self, p: &mut BorrowedParcel<'_>) -> Result<()> {
        p.sized_write(|s| {
            s.write(&self.pid)?;
            s.write(&self.uid)?;
            s.write(&self.device_id)?;
            s.write(&self.package_name)?;
            s.write(&self.attribution_tag)?;
            s.write(&self.token)?;
            s.write(&self.renounced_permissions)?;
            s.write(&self.next)
        })
    }

    fn read_from_parcel(&mut self, p: &BorrowedParcel<'_>) -> Result<()> {
        p.sized_read(|s| {
            self.pid = s.read()?;
            self.uid = s.read()?;
            self.device_id = s.read()?;
            self.package_name = s.read()?;
            self.attribution_tag = s.read()?;
            self.token = s.read()?;
            self.renounced_permissions = s.read()?;
            self.next = s.read()?;
            if s.has_more_data() {
                return Err(refuse(
                    "android.content.AttributionSourceState: unmodelled trailing fields",
                ));
            }
            Ok(())
        })
    }
}

binder::impl_serialize_for_parcelable!(AttributionSourceNode);
binder::impl_deserialize_for_parcelable!(AttributionSourceNode);

/// The source an app passes: its own state record, with the chain of next nodes under it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttributionSource {
    pub state: AttributionSourceNode,
}

impl Part for AttributionSource {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        self.state.write_to_parcel(p)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let mut state = AttributionSourceNode::default();
        state.read_from_parcel(p)?;
        Ok(AttributionSource { state })
    }
}

crate::codec!(AttributionSource);
