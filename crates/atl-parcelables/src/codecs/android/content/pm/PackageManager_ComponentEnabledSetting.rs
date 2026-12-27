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
        let flg = if self.package_name.is_some() { FLAG_PACKAGE } else { 0 }
            | if self.component_name.is_some() { FLAG_COMPONENT } else { 0 };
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
