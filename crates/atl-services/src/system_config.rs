// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `system_config` service (SystemConfigService's ISystemConfig, frameworks/base/services/java/com/android/server/SystemConfigService.java): SettingsProvider's first-boot defaults
//! (SettingsProvider.UpgradeController) ask it for the default VR components. getDefaultVrComponents enforces QUERY_ALL_PACKAGES, then answers SystemConfig's `<default-enabled-vr-app>`
//! entries; no permission file of this runtime declares one (system_config.rs in atl-services-types reads features, libraries and the implicit-broadcast allow list; the runtime's sysconfig files are atld's derived feature file and AOSP's framework-sysconfig.xml, neither with that tag), so the
//! list is empty. Every other method stays counted.

use std::sync::Arc;

use atl_aidl::aidl::android::os::ISystemConfig::{BnSystemConfig, ISystemConfig};
use atl_parcelables::android::content::ComponentName;
use atl_services_types::permission::QUERY_ALL_PACKAGES;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::packages::Permissions;

struct SystemConfigService {
    permissions: Arc<Permissions>,
}

impl Interface for SystemConfigService {}

impl ISystemConfig for SystemConfigService {
    /// SystemConfigService.getDefaultVrComponents:110-114: enforceCallingOrSelfPermission(QUERY_ALL_PACKAGES), then SystemConfig.getDefaultVrComponents (empty here, see the module doc).
    fn r#getDefaultVrComponents(&self) -> binder::Result<Option<Vec<Option<ComponentName>>>> {
        let uid = ThreadState::get_calling_uid();
        if !self.permissions.granted(uid, QUERY_ALL_PACKAGES) {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!("Caller must hold {QUERY_ALL_PACKAGES}")),
            ));
        }
        Ok(Some(Vec::new()))
    }
}

/// The service's binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnSystemConfig::new_binder(
        SystemConfigService { permissions },
        BinderFeatures::default(),
    )
    .as_binder()
}
