// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.PackageInstaller.SessionParams (content/pm/PackageInstaller.java writeToParcel / SessionParams(Parcel)): what IPackageInstaller.createSession takes.
//! Field order is Java's, every write unconditional. appIcon is read past (the Bitmap codec refuses to encode, so a session with an icon does not re-encode); a Uri is its concrete class name then
//! Uri.writeToParcel; mPermissionStates is writeMap of String -> Integer; dataLoaderParams is writeParcelable of the AIDL-structured DataLoaderParamsParcel (size-prefixed).
//! A field that fails to decode is refused as `android.content.pm.PackageInstaller.SessionParams.<field>`, so the reply line of createSession names it.

use crate::parcel::*;
use crate::parts::*;

/// DataLoaderParamsParcel (content/pm/DataLoaderParamsParcel.aidl).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataLoaderParams {
    pub kind: i32,
    pub package_name: Option<String>,
    pub class_name: Option<String>,
    pub arguments: Option<String>,
}

const DATA_LOADER_CLASS: &str = "android.content.pm.DataLoaderParamsParcel";

#[derive(Debug, Clone, Default, PartialEq)]
#[allow(non_camel_case_types, reason = "the Java nested name Outer_Inner")]
pub struct PackageInstaller_SessionParams {
    pub mode: i32,
    pub install_flags: i32,
    pub install_location: i32,
    pub install_reason: i32,
    pub install_scenario: i32,
    pub size_bytes: i64,
    pub app_package_name: Option<String>,
    pub app_icon: Option<Bitmap>,
    pub app_label: Option<String>,
    pub originating_uri: Option<ParcelableUri>,
    pub originating_uid: i32,
    pub referrer_uri: Option<ParcelableUri>,
    pub abi_override: Option<String>,
    pub volume_uuid: Option<String>,
    /// mPermissionStates in the order written (an ArrayMap: by key hash); None = a null map, which Java's own writer never sends.
    pub permission_states: Option<Vec<(String, i32)>>,
    pub whitelisted_restricted_permissions: Option<Vec<Option<String>>>,
    pub auto_revoke_permissions_mode: i32,
    pub installer_package_name: Option<String>,
    pub is_multi_package: bool,
    pub is_staged: bool,
    pub force_queryable_override: bool,
    pub required_installed_version_code: i64,
    pub data_loader_params: Option<DataLoaderParams>,
    pub rollback_data_policy: i32,
    pub rollback_lifetime_millis: i64,
    pub rollback_impact_level: i32,
    pub require_user_action: i32,
    pub package_source: i32,
    pub application_enabled_setting_persistent: bool,
    pub development_install_flags: i32,
    pub unarchive_id: i32,
    pub dexopt_compiler_filter: Option<String>,
    pub is_auto_install_dependencies_enabled: bool,
}

/// Reads one field with `$read`, naming it in the refusal.
macro_rules! field {
    ($java:literal, $read:expr) => {
        $read.map_err(|_| {
            crate::refuse(concat!(
                "android.content.pm.PackageInstaller.SessionParams.",
                $java
            ))
        })?
    };
}

/// Parcel.VAL_STRING / VAL_INTEGER (Parcel.java), neither length-prefixed.
const VAL_STRING: i32 = 0;
const VAL_INTEGER: i32 = 1;

/// Parcel.writeMap of String -> Integer: int32 size (-1 null), then writeValue of each key and value.
fn w_states(p: &mut In<'_>, v: &Option<Vec<(String, i32)>>) -> Result<()> {
    let Some(v) = v else { return w_i32(p, -1) };
    w_i32(p, len_i32(v.len())?)?;
    v.iter().try_for_each(|(name, state)| {
        w_i32(p, VAL_STRING)?;
        w_str16(p, &Some(name.clone()))?;
        w_i32(p, VAL_INTEGER)?;
        w_i32(p, *state)
    })
}
fn r_states(p: &In<'_>) -> Result<Option<Vec<(String, i32)>>> {
    let n = r_i32(p)?;
    if n < 0 {
        return Ok(None);
    }
    (0..n)
        .map(|_| {
            if r_i32(p)? != VAL_STRING {
                return Err(binder::StatusCode::BAD_VALUE);
            }
            let name = r_str16(p)?.ok_or(binder::StatusCode::BAD_VALUE)?;
            if r_i32(p)? != VAL_INTEGER {
                return Err(binder::StatusCode::BAD_VALUE);
            }
            Ok((name, r_i32(p)?))
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

/// writeParcelable(DataLoaderParamsParcel): class name (null = none), then the AIDL stable layout: int32 size, type, three writeString.
fn w_data_loader(p: &mut In<'_>, v: &Option<DataLoaderParams>) -> Result<()> {
    let Some(v) = v else { return w_class(p, None) };
    w_class(p, Some(DATA_LOADER_CLASS))?;
    p.sized_write(|sub| {
        sub.write(&v.kind)?;
        sub.write(&v.package_name)?;
        sub.write(&v.class_name)?;
        sub.write(&v.arguments)
    })
}
fn r_data_loader(p: &In<'_>) -> Result<Option<DataLoaderParams>> {
    if r_class(p, DATA_LOADER_CLASS, DATA_LOADER_CLASS)?.is_none() {
        return Ok(None);
    }
    let mut v = DataLoaderParams::default();
    p.sized_read(|sub| {
        if sub.has_more_data() {
            v.kind = sub.read()?;
        }
        if sub.has_more_data() {
            v.package_name = sub.read()?;
        }
        if sub.has_more_data() {
            v.class_name = sub.read()?;
        }
        if sub.has_more_data() {
            v.arguments = sub.read()?;
        }
        Ok(())
    })?;
    Ok(Some(v))
}

impl Part for PackageInstaller_SessionParams {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.mode)?;
        w_i32(p, self.install_flags)?;
        w_i32(p, self.install_location)?;
        w_i32(p, self.install_reason)?;
        w_i32(p, self.install_scenario)?;
        w_i64(p, self.size_bytes)?;
        w_str16(p, &self.app_package_name)?;
        w_parcelable_bitmap(p, &self.app_icon)?;
        w_str16(p, &self.app_label)?;
        w_parcelable_uri(p, &self.originating_uri)?;
        w_i32(p, self.originating_uid)?;
        w_parcelable_uri(p, &self.referrer_uri)?;
        w_str16(p, &self.abi_override)?;
        w_str16(p, &self.volume_uuid)?;
        w_states(p, &self.permission_states)?;
        w_str16_array(p, &self.whitelisted_restricted_permissions)?;
        w_i32(p, self.auto_revoke_permissions_mode)?;
        w_str16(p, &self.installer_package_name)?;
        w_bool(p, self.is_multi_package)?;
        w_bool(p, self.is_staged)?;
        w_bool(p, self.force_queryable_override)?;
        w_i64(p, self.required_installed_version_code)?;
        w_data_loader(p, &self.data_loader_params)?;
        w_i32(p, self.rollback_data_policy)?;
        w_i64(p, self.rollback_lifetime_millis)?;
        w_i32(p, self.rollback_impact_level)?;
        w_i32(p, self.require_user_action)?;
        w_i32(p, self.package_source)?;
        w_bool(p, self.application_enabled_setting_persistent)?;
        w_i32(p, self.development_install_flags)?;
        w_i32(p, self.unarchive_id)?;
        w_str16(p, &self.dexopt_compiler_filter)?;
        w_bool(p, self.is_auto_install_dependencies_enabled)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Self {
            mode: field!("mode", r_i32(p)),
            install_flags: field!("installFlags", r_i32(p)),
            install_location: field!("installLocation", r_i32(p)),
            install_reason: field!("installReason", r_i32(p)),
            install_scenario: field!("installScenario", r_i32(p)),
            size_bytes: field!("sizeBytes", r_i64(p)),
            app_package_name: field!("appPackageName", r_str16(p)),
            app_icon: field!("appIcon", r_parcelable_bitmap(p)),
            app_label: field!("appLabel", r_str16(p)),
            originating_uri: field!("originatingUri", r_parcelable_uri(p)),
            originating_uid: field!("originatingUid", r_i32(p)),
            referrer_uri: field!("referrerUri", r_parcelable_uri(p)),
            abi_override: field!("abiOverride", r_str16(p)),
            volume_uuid: field!("volumeUuid", r_str16(p)),
            permission_states: field!("mPermissionStates", r_states(p)),
            whitelisted_restricted_permissions: field!(
                "whitelistedRestrictedPermissions",
                r_str16_array(p)
            ),
            auto_revoke_permissions_mode: field!("autoRevokePermissionsMode", r_i32(p)),
            installer_package_name: field!("installerPackageName", r_str16(p)),
            is_multi_package: field!("isMultiPackage", r_bool(p)),
            is_staged: field!("isStaged", r_bool(p)),
            force_queryable_override: field!("forceQueryableOverride", r_bool(p)),
            required_installed_version_code: field!("requiredInstalledVersionCode", r_i64(p)),
            data_loader_params: field!("dataLoaderParams", r_data_loader(p)),
            rollback_data_policy: field!("rollbackDataPolicy", r_i32(p)),
            rollback_lifetime_millis: field!("rollbackLifetimeMillis", r_i64(p)),
            rollback_impact_level: field!("rollbackImpactLevel", r_i32(p)),
            require_user_action: field!("requireUserAction", r_i32(p)),
            package_source: field!("packageSource", r_i32(p)),
            application_enabled_setting_persistent: field!(
                "applicationEnabledSettingPersistent",
                r_bool(p)
            ),
            development_install_flags: field!("developmentInstallFlags", r_i32(p)),
            unarchive_id: field!("unarchiveId", r_i32(p)),
            dexopt_compiler_filter: field!("dexoptCompilerFilter", r_str16(p)),
            is_auto_install_dependencies_enabled: field!(
                "isAutoInstallDependenciesEnabled",
                r_bool(p)
            ),
        })
    }
}

crate::codec!(PackageInstaller_SessionParams);
