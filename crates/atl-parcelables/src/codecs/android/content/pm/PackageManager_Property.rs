// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.PackageManager.Property (PackageManager.java, writeToParcel / CREATOR.createFromParcel): one manifest `<property>`, as IPackageManager.queryProperty returns them and the installer's
//! PackageFields frame carries them. Wire: name, type (int), packageName, className (writeString each), then the value by type. CREATOR returns null for an unknown type; here it is refused.

use crate::parcel::*;

/// The value and the type it is written under (Property.TYPE_BOOLEAN 1 .. TYPE_STRING 5).
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    Boolean(bool),
    Float(f32),
    Integer(i32),
    /// a resource id (`android:resource`)
    Resource(i32),
    String(Option<String>),
}

impl PropertyValue {
    fn kind(&self) -> i32 {
        match self {
            PropertyValue::Boolean(_) => 1,
            PropertyValue::Float(_) => 2,
            PropertyValue::Integer(_) => 3,
            PropertyValue::Resource(_) => 4,
            PropertyValue::String(_) => 5,
        }
    }
}

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, PartialEq)]
pub struct PackageManager_Property {
    pub name: Option<String>,
    pub package_name: Option<String>,
    /// the component's class; None for an `<application>` property
    pub class_name: Option<String>,
    pub value: PropertyValue,
}

impl crate::parts::Part for PackageManager_Property {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.name)?;
        w_i32(p, self.value.kind())?;
        w_str16(p, &self.package_name)?;
        w_str16(p, &self.class_name)?;
        match &self.value {
            PropertyValue::Boolean(v) => w_bool(p, *v),
            PropertyValue::Float(v) => w_f32(p, *v),
            PropertyValue::Integer(v) | PropertyValue::Resource(v) => w_i32(p, *v),
            PropertyValue::String(v) => w_str16(p, v),
        }
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let name = r_str16(p)?;
        let kind = r_i32(p)?;
        let package_name = r_str16(p)?;
        let class_name = r_str16(p)?;
        let value = match kind {
            1 => PropertyValue::Boolean(r_bool(p)?),
            2 => PropertyValue::Float(r_f32(p)?),
            3 => PropertyValue::Integer(r_i32(p)?),
            4 => PropertyValue::Resource(r_i32(p)?),
            5 => PropertyValue::String(r_str16(p)?),
            _ => {
                return Err(crate::refuse(
                    "android.content.pm.PackageManager.Property (type)",
                ));
            }
        };
        Ok(PackageManager_Property {
            name,
            package_name,
            class_name,
            value,
        })
    }
}

crate::codec!(PackageManager_Property);
