// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.PackageManager.ComponentEnabledSetting (PackageManager.java:616 DataClass; writeToParcel :748-759 / reading constructor :768-790): one entry of
//! IPackageManager.setComponentEnabledSettings. Wire: a flag byte (writeByte = int32; 0x1 package name present, 0x2 component present), the package name (writeString = String16),
//! the ComponentName as writeTypedObject (presence int + its body), enabledState, enabledFlags. An entry names a whole application (package) or one component, never both from Java's constructors.

use crate::parcel::*;
use crate::parts::*;

const FLAG_PACKAGE: i32 = 0x1;
const FLAG_COMPONENT: i32 = 0x2;

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, PartialEq)]
pub struct PackageManager_ComponentEnabledSetting {
    /// mPackageName: the whole-application entry's package (flag 0x1)
    pub package_name: Option<String>,
    /// mComponentName: the component entry's name (flag 0x2)
    pub component_name: Option<ComponentName>,
    /// PackageManager.COMPONENT_ENABLED_STATE_* as the caller sent it (not checked here: setEnabledSettings refuses an invalid one)
    pub enabled_state: i32,
    /// PackageManager.DONT_KILL_APP / SYNCHRONOUS bits
    pub enabled_flags: i32,
}

impl Part for PackageManager_ComponentEnabledSetting {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        let flg = if self.package_name.is_some() {
            FLAG_PACKAGE
        } else {
            0
        } | if self.component_name.is_some() {
            FLAG_COMPONENT
        } else {
            0
        };
        w_i32(p, flg)?;
        if self.package_name.is_some() {
            w_str16(p, &self.package_name)?;
        }
        if self.component_name.is_some() {
            w_typed(p, &self.component_name)?;
        }
        w_i32(p, self.enabled_state)?;
        w_i32(p, self.enabled_flags)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        // readByte: the int's low byte
        let flg = r_i32(p)? & 0xff;
        let package_name = if flg & FLAG_PACKAGE != 0 {
            r_str16(p)?
        } else {
            None
        };
        let component_name = if flg & FLAG_COMPONENT != 0 {
            r_typed(p)?
        } else {
            None
        };
        Ok(PackageManager_ComponentEnabledSetting {
            package_name,
            component_name,
            enabled_state: r_i32(p)?,
            enabled_flags: r_i32(p)?,
        })
    }
}

crate::codec!(PackageManager_ComponentEnabledSetting);

#[cfg(test)]
mod tests {
    use super::*;
    use binder::binder_impl::Parcel;

    /// A sentinel word after each entry: the reader must stop exactly at the entry's end.
    const SENTINEL: i32 = 0x77;

    /// Component entry (flag 0x2): writeTypedObject = presence int 1, then ComponentName's two String16s; state DISABLED (2), DONT_KILL_APP (1).
    #[test]
    fn component_entry_reads_aosp_order() {
        let mut parcel = Parcel::new();
        let mut p = parcel.borrowed();
        w_i32(&mut p, 0x2).expect("write");
        w_i32(&mut p, 1).expect("write");
        w_str16(&mut p, &Some("a".to_owned())).expect("write");
        w_str16(&mut p, &Some("a.R".to_owned())).expect("write");
        w_i32(&mut p, 2).expect("write");
        w_i32(&mut p, 1).expect("write");
        w_i32(&mut p, SENTINEL).expect("write");
        p.set_data_position_checked(0).expect("rewind");
        assert_eq!(
            PackageManager_ComponentEnabledSetting::read(&p),
            Ok(PackageManager_ComponentEnabledSetting {
                package_name: None,
                component_name: Some(ComponentName {
                    package: "a".to_owned(),
                    class: "a.R".to_owned(),
                }),
                enabled_state: 2,
                enabled_flags: 1,
            })
        );
        assert_eq!(r_i32(&p), Ok(SENTINEL));
    }

    /// Whole-application entry (flag 0x1): writeString = String16 package; state ENABLED (1), flags 0.
    #[test]
    fn package_entry_reads_aosp_order() {
        let mut parcel = Parcel::new();
        let mut p = parcel.borrowed();
        w_i32(&mut p, 0x1).expect("write");
        w_str16(&mut p, &Some("b".to_owned())).expect("write");
        w_i32(&mut p, 1).expect("write");
        w_i32(&mut p, 0).expect("write");
        w_i32(&mut p, SENTINEL).expect("write");
        p.set_data_position_checked(0).expect("rewind");
        assert_eq!(
            PackageManager_ComponentEnabledSetting::read(&p),
            Ok(PackageManager_ComponentEnabledSetting {
                package_name: Some("b".to_owned()),
                component_name: None,
                enabled_state: 1,
                enabled_flags: 0,
            })
        );
        assert_eq!(r_i32(&p), Ok(SENTINEL));
    }

    /// The flag byte is readByte: AOSP writes it as an int and reads its low byte; only bits 0x1 and 0x2 select a field.
    #[test]
    fn flag_byte_reads_low_byte_only() {
        let mut parcel = Parcel::new();
        let mut p = parcel.borrowed();
        w_i32(&mut p, 0x100 | 0x1).expect("write");
        w_str16(&mut p, &Some("c".to_owned())).expect("write");
        w_i32(&mut p, 0).expect("write");
        w_i32(&mut p, 0).expect("write");
        p.set_data_position_checked(0).expect("rewind");
        let got = PackageManager_ComponentEnabledSetting::read(&p).expect("read");
        assert_eq!(got.package_name.as_deref(), Some("c"));
        assert_eq!(got.component_name, None);
    }
}
