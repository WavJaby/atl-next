// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.accounts.AuthenticatorDescription (accounts/AuthenticatorDescription.java writeToParcel :127-134 / the Parcel ctor :94-101): type and packageName as String16, labelId, iconId,
//! smallIconId, accountPreferencesId as int32, customTokens as a byte (Parcel.writeByte: an int32 on the wire, read back as `== 1`). The account service sends them (getAuthenticatorTypes);
//! the installer reads them from each package's `<account-authenticator>` (atl-app-launcher `package.rs`). Both strings may be null on the wire; AOSP's equals/hashCode then fail, so no check here.

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuthenticatorDescription {
    /// the account type, `<account-authenticator android:accountType>`
    pub r#type: Option<String>,
    /// the package that declares the authenticator service
    pub package_name: Option<String>,
    /// `android:label` resource id (0 for none)
    pub label_id: i32,
    /// `android:icon` resource id
    pub icon_id: i32,
    /// `android:smallIcon` resource id
    pub small_icon_id: i32,
    /// `android:accountPreferences` resource id
    pub account_preferences_id: i32,
    /// `android:customTokens`
    pub custom_tokens: bool,
}

impl Part for AuthenticatorDescription {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_str16(p, &self.r#type)?;
        w_str16(p, &self.package_name)?;
        w_i32(p, self.label_id)?;
        w_i32(p, self.icon_id)?;
        w_i32(p, self.small_icon_id)?;
        w_i32(p, self.account_preferences_id)?;
        w_i32(p, i32::from(self.custom_tokens))
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(AuthenticatorDescription {
            r#type: r_str16(p)?,
            package_name: r_str16(p)?,
            label_id: r_i32(p)?,
            icon_id: r_i32(p)?,
            small_icon_id: r_i32(p)?,
            account_preferences_id: r_i32(p)?,
            custom_tokens: (r_i32(p)? as u8) == 1,
        })
    }
}

crate::codec!(AuthenticatorDescription);
