// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.content.pm.PackageInstaller.SessionInfo (content/pm/PackageInstaller.java writeToParcel :4594 / SessionInfo(Parcel) :3938): a session as getSessionInfo and the session lists answer it.
//! Field order is Java's. appIcon is read past (the Bitmap codec refuses to encode, so the services answer null).

use crate::parcel::*;
use crate::parts::*;

#[derive(Debug, Clone, Default, PartialEq)]
#[allow(non_camel_case_types, reason = "the Java nested name Outer_Inner")]
pub struct PackageInstaller_SessionInfo {
    pub session_id: i32,
    pub user_id: i32,
    pub installer_package_name: Option<String>,
    pub installer_attribution_tag: Option<String>,
    pub resolved_base_code_path: Option<String>,
    pub progress: f32,
    pub sealed: bool,
    pub active: bool,
    pub mode: i32,
    pub install_reason: i32,
    pub install_scenario: i32,
    pub size_bytes: i64,
    pub app_package_name: Option<String>,
    pub app_icon: Option<Bitmap>,
    pub app_label: Option<String>,
    pub install_location: i32,
    pub originating_uri: Option<ParcelableUri>,
    pub originating_uid: i32,
    pub referrer_uri: Option<ParcelableUri>,
    pub granted_runtime_permissions: Option<Vec<Option<String>>>,
    pub whitelisted_restricted_permissions: Option<Vec<Option<String>>>,
    pub auto_revoke_permissions_mode: i32,
    pub install_flags: i32,
    pub is_multi_package: bool,
    pub is_staged: bool,
    pub force_queryable: bool,
    pub parent_session_id: i32,
    pub child_session_ids: Option<Vec<i32>>,
    pub is_session_applied: bool,
    pub is_session_ready: bool,
    pub is_session_failed: bool,
    pub session_error_code: i32,
    pub session_error_message: Option<String>,
    pub is_committed: bool,
    pub is_preapproval_requested: bool,
    pub rollback_data_policy: i32,
    pub rollback_lifetime_millis: i64,
    pub rollback_impact_level: i32,
    pub created_millis: i64,
    pub require_user_action: i32,
    pub installer_uid: i32,
    pub package_source: i32,
    pub application_enabled_setting_persistent: bool,
    pub pending_user_action_reason: i32,
    pub is_auto_installing_dependencies_enabled: bool,
}

impl Part for PackageInstaller_SessionInfo {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.session_id)?;
        w_i32(p, self.user_id)?;
        w_str16(p, &self.installer_package_name)?;
        w_str16(p, &self.installer_attribution_tag)?;
        w_str16(p, &self.resolved_base_code_path)?;
        w_f32(p, self.progress)?;
        w_bool(p, self.sealed)?;
        w_bool(p, self.active)?;
        w_i32(p, self.mode)?;
        w_i32(p, self.install_reason)?;
        w_i32(p, self.install_scenario)?;
        w_i64(p, self.size_bytes)?;
        w_str16(p, &self.app_package_name)?;
        w_parcelable_bitmap(p, &self.app_icon)?;
        w_str16(p, &self.app_label)?;
        w_i32(p, self.install_location)?;
        w_parcelable_uri(p, &self.originating_uri)?;
        w_i32(p, self.originating_uid)?;
        w_parcelable_uri(p, &self.referrer_uri)?;
        w_str16_array(p, &self.granted_runtime_permissions)?;
        w_str16_array(p, &self.whitelisted_restricted_permissions)?;
        w_i32(p, self.auto_revoke_permissions_mode)?;
        w_i32(p, self.install_flags)?;
        w_bool(p, self.is_multi_package)?;
        w_bool(p, self.is_staged)?;
        w_bool(p, self.force_queryable)?;
        w_i32(p, self.parent_session_id)?;
        w_i32_array(p, &self.child_session_ids)?;
        w_bool(p, self.is_session_applied)?;
        w_bool(p, self.is_session_ready)?;
        w_bool(p, self.is_session_failed)?;
        w_i32(p, self.session_error_code)?;
        w_str16(p, &self.session_error_message)?;
        w_bool(p, self.is_committed)?;
        w_bool(p, self.is_preapproval_requested)?;
        w_i32(p, self.rollback_data_policy)?;
        w_i64(p, self.rollback_lifetime_millis)?;
        w_i32(p, self.rollback_impact_level)?;
        w_i64(p, self.created_millis)?;
        w_i32(p, self.require_user_action)?;
        w_i32(p, self.installer_uid)?;
        w_i32(p, self.package_source)?;
        w_bool(p, self.application_enabled_setting_persistent)?;
        w_i32(p, self.pending_user_action_reason)?;
        w_bool(p, self.is_auto_installing_dependencies_enabled)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(Self {
            session_id: r_i32(p)?,
            user_id: r_i32(p)?,
            installer_package_name: r_str16(p)?,
            installer_attribution_tag: r_str16(p)?,
            resolved_base_code_path: r_str16(p)?,
            progress: r_f32(p)?,
            sealed: r_bool(p)?,
            active: r_bool(p)?,
            mode: r_i32(p)?,
            install_reason: r_i32(p)?,
            install_scenario: r_i32(p)?,
            size_bytes: r_i64(p)?,
            app_package_name: r_str16(p)?,
            app_icon: r_parcelable_bitmap(p)?,
            app_label: r_str16(p)?,
            install_location: r_i32(p)?,
            originating_uri: r_parcelable_uri(p)?,
            originating_uid: r_i32(p)?,
            referrer_uri: r_parcelable_uri(p)?,
            granted_runtime_permissions: r_str16_array(p)?,
            whitelisted_restricted_permissions: r_str16_array(p)?,
            auto_revoke_permissions_mode: r_i32(p)?,
            install_flags: r_i32(p)?,
            is_multi_package: r_bool(p)?,
            is_staged: r_bool(p)?,
            force_queryable: r_bool(p)?,
            parent_session_id: r_i32(p)?,
            child_session_ids: r_i32_array(p)?,
            is_session_applied: r_bool(p)?,
            is_session_ready: r_bool(p)?,
            is_session_failed: r_bool(p)?,
            session_error_code: r_i32(p)?,
            session_error_message: r_str16(p)?,
            is_committed: r_bool(p)?,
            is_preapproval_requested: r_bool(p)?,
            rollback_data_policy: r_i32(p)?,
            rollback_lifetime_millis: r_i64(p)?,
            rollback_impact_level: r_i32(p)?,
            created_millis: r_i64(p)?,
            require_user_action: r_i32(p)?,
            installer_uid: r_i32(p)?,
            package_source: r_i32(p)?,
            application_enabled_setting_persistent: r_bool(p)?,
            pending_user_action_reason: r_i32(p)?,
            is_auto_installing_dependencies_enabled: r_bool(p)?,
        })
    }
}

crate::codec!(PackageInstaller_SessionInfo);
