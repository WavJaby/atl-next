// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.graphics.drawable.Icon (graphics/java/android/graphics/drawable/Icon.java writeToParcel :1092-1126 / Icon(Parcel) :1050-1090): the int32 type, the payload of that type, a tint presence int and its ColorStateList (ColorStateList.java :773-801), the BlendMode value.
//! Modelled: TYPE_RESOURCE (package String16, resource id, monochrome flag, inset scale), TYPE_URI and TYPE_URI_ADAPTIVE_BITMAP (the URI String16), and TYPE_BITMAP / TYPE_ADAPTIVE_BITMAP, whose Bitmap is read past (parts.rs: pixels are not kept), so such an icon decodes but its encode is refused and counted.
//! TYPE_DATA (a raw byte blob) is refused both ways, counted.

use crate::opaque::refuse;
use crate::parcel::*;
use crate::parts::*;

const TYPE_BITMAP: i32 = 1;
const TYPE_RESOURCE: i32 = 2;
const TYPE_URI: i32 = 4;
const TYPE_ADAPTIVE_BITMAP: i32 = 5;
const TYPE_URI_ADAPTIVE_BITMAP: i32 = 6;

/// The payload of one Icon type.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// TYPE_BITMAP / TYPE_ADAPTIVE_BITMAP (the Icon type is `adaptive`'s): the bitmap's size.
    Bitmap {
        adaptive: bool,
        width: i32,
        height: i32,
    },
    /// TYPE_RESOURCE.
    Resource {
        package: Option<String>,
        res_id: i32,
        monochrome: bool,
        inset_scale: f32,
    },
    /// TYPE_URI / TYPE_URI_ADAPTIVE_BITMAP (the Icon type is `adaptive`'s).
    Uri { adaptive: bool, uri: Option<String> },
}

/// android.content.res.ColorStateList: `states[i]` is the state spec of `colors[i]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColorStateList {
    pub states: Vec<Option<Vec<i32>>>,
    pub colors: Option<Vec<i32>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Icon {
    pub source: Source,
    pub tint: Option<ColorStateList>,
    /// BlendMode.toValue (a Skia SkBlendMode number).
    pub blend_mode: i32,
}

impl Default for Icon {
    fn default() -> Self {
        Icon {
            source: Source::Resource {
                package: None,
                res_id: 0,
                monochrome: false,
                inset_scale: 0.0,
            },
            tint: None,
            blend_mode: 0,
        }
    }
}

impl ColorStateList {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, len_i32(self.states.len())?)?;
        for spec in &self.states {
            w_i32_array(p, spec)?;
        }
        w_i32_array(p, &self.colors)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let n = r_i32(p)?;
        // ColorStateList.createFromParcel: new int[N][] throws on a negative count
        let n = usize::try_from(n)
            .map_err(|_| crate::refuse("android.content.res.ColorStateList.count"))?;
        let states = (0..n).map(|_| r_i32_array(p)).collect::<Result<_>>()?;
        Ok(ColorStateList {
            states,
            colors: r_i32_array(p)?,
        })
    }
}

impl Part for Icon {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        match &self.source {
            Source::Bitmap { .. } => {
                return Err(refuse("android.graphics.drawable.Icon.bitmap-write"));
            }
            Source::Resource {
                package,
                res_id,
                monochrome,
                inset_scale,
            } => {
                w_i32(p, TYPE_RESOURCE)?;
                w_str16(p, package)?;
                w_i32(p, *res_id)?;
                w_bool(p, *monochrome)?;
                w_f32(p, *inset_scale)?;
            }
            Source::Uri { adaptive, uri } => {
                w_i32(
                    p,
                    if *adaptive {
                        TYPE_URI_ADAPTIVE_BITMAP
                    } else {
                        TYPE_URI
                    },
                )?;
                w_str16(p, uri)?;
            }
        }
        match &self.tint {
            None => w_i32(p, 0)?,
            Some(list) => {
                w_i32(p, 1)?;
                list.write(p)?;
            }
        }
        w_i32(p, self.blend_mode)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let source = match r_i32(p)? {
            kind @ (TYPE_BITMAP | TYPE_ADAPTIVE_BITMAP) => {
                let bitmap = Bitmap::read(p)?;
                Source::Bitmap {
                    adaptive: kind == TYPE_ADAPTIVE_BITMAP,
                    width: bitmap.width,
                    height: bitmap.height,
                }
            }
            TYPE_RESOURCE => Source::Resource {
                package: r_str16(p)?,
                res_id: r_i32(p)?,
                monochrome: r_bool(p)?,
                inset_scale: r_f32(p)?,
            },
            kind @ (TYPE_URI | TYPE_URI_ADAPTIVE_BITMAP) => Source::Uri {
                adaptive: kind == TYPE_URI_ADAPTIVE_BITMAP,
                uri: r_str16(p)?,
            },
            _ => return Err(refuse("android.graphics.drawable.Icon.type")),
        };
        let tint = if r_i32(p)? == 1 {
            Some(ColorStateList::read(p)?)
        } else {
            None
        };
        Ok(Icon {
            source,
            tint,
            blend_mode: r_i32(p)?,
        })
    }
}

crate::codec!(Icon);
