// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `uimode` service (Context.UI_MODE_SERVICE): UiModeManager's constructor needs it (getServiceOrThrow), else getSystemService returns null (Angry Birds 2's vungle getDeviceBody casts it unchecked and dies).
//! Behaviour = UiModeManagerService.mService with the night state ([`crate::night::Night`], held by `Tasks`) as the one source of the global configuration's uiMode: AOSP's service is what writes that uiMode, and the answers here read the same state.
//! Locks off (config_lockUiMode / config_lockDayNightMode default false), contrast 0 (Secure.CONTRAST_LEVEL default), force invert off.
//! Callbacks are accepted and dropped: no app sets a mode here, so no call changes what an app observed. Car mode, night mode changes, projection: UNKNOWN_TRANSACTION (counted).

use std::sync::Arc;

use atl_aidl::aidl::android::app::IUiModeManager::{
    BnUiModeManager, EnforcePermission, IUiModeManager,
};
use atl_aidl::aidl::android::app::IUiModeManagerCallback::IUiModeManagerCallback;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::packages::Permissions;
use crate::tasks::Tasks;

/// Configuration.UI_MODE_TYPE_MASK (Configuration.java).
const UI_MODE_TYPE_MASK: i32 = 0x0f;
/// UiModeManager.FORCE_INVERT_TYPE_OFF.
const FORCE_INVERT_TYPE_OFF: i32 = 0;

struct UiModeService {
    permissions: Arc<Permissions>,
    tasks: Arc<Tasks<SpIBinder>>,
}

impl Interface for UiModeService {}

impl IUiModeManager for UiModeService {
    /// @EnforcePermission (MODIFY_DAY_NIGHT_MODE, READ_PROJECTION_STATE methods): root / system, or a caller whose install-time grants hold the permissions (Permissions::holds, rule A).
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }
    fn r#addCallback(
        &self,
        _callback: Option<&Strong<dyn IUiModeManagerCallback>>,
    ) -> binder::Result<()> {
        Ok(())
    }
    /// getCurrentModeType: mCurUiMode & UI_MODE_TYPE_MASK.
    fn r#getCurrentModeType(&self) -> binder::Result<i32> {
        Ok(self.tasks.night().ui_mode() & UI_MODE_TYPE_MASK)
    }
    /// getNightMode: mNightMode, the mode that produced the configuration's night bits ([`crate::night::Night::mode`]).
    fn r#getNightMode(&self) -> binder::Result<i32> {
        Ok(self.tasks.night().mode())
    }
    fn r#isUiModeLocked(&self) -> binder::Result<bool> {
        Ok(false)
    }
    fn r#isNightModeLocked(&self) -> binder::Result<bool> {
        Ok(false)
    }
    fn r#getContrast(&self) -> binder::Result<f32> {
        Ok(0.0)
    }
    fn r#getForceInvertState(&self) -> binder::Result<i32> {
        Ok(FORCE_INVERT_TYPE_OFF)
    }
}

/// The `uimode` binder, for `addService`; `tasks` holds the night state.
pub fn new_binder(permissions: Arc<Permissions>, tasks: Arc<Tasks<SpIBinder>>) -> SpIBinder {
    BnUiModeManager::new_binder(
        UiModeService { permissions, tasks },
        BinderFeatures::default(),
    )
    .as_binder()
}
