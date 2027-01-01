// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.VibrationEffect (os/VibrationEffect.java writeToParcel / CREATOR): token 1 Composed = writeList of VibrationEffectSegments (each a length-prefixed VAL_PARCELABLE) + repeat index;
//! token 2 VendorEffect = writePersistableBundle + strength, scale, adaptive scale. Nothing here plays one, so the parcelled range is kept and written back byte for byte, never parsed past its lengths.

use binder::binder_impl::Parcel;

use crate::codecs::android::os::Bundle::Body;
use crate::parcel::*;
use crate::parts::*;

const PARCEL_TOKEN_COMPOSED: i32 = 1;
const PARCEL_TOKEN_VENDOR_EFFECT: i32 = 2;
/// Parcel.VAL_PARCELABLE.
const VAL_PARCELABLE: i32 = 4;

/// One VibrationEffect in its parcelled form.
#[derive(Debug, Clone)]
pub struct VibrationEffect(Body);

fn skip(p: &In<'_>, n: i32) -> Result<()> {
    let end = usize::try_from(n)
        .ok()
        .and_then(|n| i32::try_from(n).ok())
        .and_then(|n| p.get_data_position().checked_add(n))
        .filter(|end| *end <= p.get_data_size())
        .ok_or_else(|| crate::refuse("android.os.VibrationEffect (length)"))?;
    p.set_data_position_checked(end)
}

impl Part for VibrationEffect {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let body = self.0.lock();
        p.append_from(&*body, 0, body.get_data_size())
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let start = p.get_data_position();
        match r_i32(p)? {
            PARCEL_TOKEN_COMPOSED => {
                // Composed(Parcel) requires a non-null list
                let segments = r_i32(p)?;
                if segments < 0 {
                    return Err(crate::refuse("android.os.VibrationEffect.mSegments: null"));
                }
                for _ in 0..segments {
                    if r_i32(p)? != VAL_PARCELABLE {
                        return Err(crate::refuse(
                            "android.os.VibrationEffect.mSegments: not a Parcelable",
                        ));
                    }
                    let length = r_i32(p)?;
                    skip(p, length)?;
                }
                r_i32(p)?; // mRepeatIndex
            }
            PARCEL_TOKEN_VENDOR_EFFECT => {
                // writePersistableBundle: length (0 empty), then magic, the body, mHasIntent; VendorEffect(Parcel) requires non-null
                let length = r_i32(p)?;
                if length < 0 {
                    return Err(crate::refuse(
                        "android.os.VibrationEffect.mVendorData: null",
                    ));
                }
                if length > 0 {
                    skip(p, length.saturating_add(8))?;
                }
                skip(p, 12)?; // mEffectStrength, mScale, mAdaptiveScale
            }
            _ => return Err(crate::refuse("android.os.VibrationEffect (type token)")),
        }
        let mut body = Parcel::new();
        body.append_from(p, start, p.get_data_position() - start)?;
        Ok(VibrationEffect(Body::new(body)))
    }
}

crate::codec!(VibrationEffect);
