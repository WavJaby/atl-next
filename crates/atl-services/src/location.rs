// SPDX-License-Identifier: AGPL-3.0-or-later
//! The location service (LocationManagerService, frameworks/base/services/core/java/com/android/server/location): the passive provider is the only provider and never receives locations;
//! the GNSS manager and geocoder are absent. SystemServer starts this binder on every device.

use std::sync::Arc;

use atl_aidl::aidl::android::location::ILocationManager::{
    BnLocationManager, EnforcePermission, ILocationManager,
};
use atl_parcelables::android::location::provider::ProviderProperties;
use atl_parcelables::android::location::{GnssCapabilities, LastLocationRequest};
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::packages::{PackageTable, Permissions};

const LOCATION_MANAGER: &str = "ILocationManager";
const PASSIVE_PROVIDER: &str = "passive";
const ACCESS_COARSE_LOCATION: &str = "android.permission.ACCESS_COARSE_LOCATION";
const ACCESS_FINE_LOCATION: &str = "android.permission.ACCESS_FINE_LOCATION";
const LOCATION_BYPASS: &str = "android.permission.LOCATION_BYPASS";
const UPDATE_APP_OPS_STATS: &str = "android.permission.UPDATE_APP_OPS_STATS";
// ProviderProperties.POWER_USAGE_LOW and ProviderProperties.ACCURACY_FINE.
const POWER_USAGE_LOW: i32 = 1;
const ACCURACY_FINE: i32 = 1;

struct LocationManager {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    automotive: bool,
}

impl Interface for LocationManager {}

fn non_null<T>(value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| Status::new_exception(ExceptionCode::NULL_POINTER, None))
}

fn passive_properties() -> ProviderProperties {
    ProviderProperties {
        has_network_requirement: false,
        has_satellite_requirement: false,
        has_cell_requirement: false,
        has_monetary_cost: false,
        has_altitude_support: false,
        has_speed_support: false,
        has_bearing_support: false,
        power_usage: POWER_USAGE_LOW,
        accuracy: ACCURACY_FINE,
    }
}

fn permission_error(uid: u32, permission: &str, message: Option<&str>) -> Status {
    let prefix = message.map(|m| format!("{m}: ")).unwrap_or_default();
    Status::new_exception_str(
        ExceptionCode::SECURITY,
        Some(format!(
            "{prefix}Neither user {uid} nor current process has {permission}."
        )),
    )
}

fn adas_bypass_error(provider: &str, automotive: bool) -> Option<&'static str> {
    if !automotive {
        Some("adas gnss bypass requests are only allowed on automotive devices")
    } else if provider != "gps" {
        Some("adas gnss bypass requests are only allowed on the \"gps\" provider")
    } else {
        None
    }
}

impl LocationManager {
    fn enforce(&self, uid: u32, permission: &str, message: Option<&str>) -> binder::Result<()> {
        if self.permissions.holds(uid, &[permission], false) {
            Ok(())
        } else {
            Err(permission_error(uid, permission, message))
        }
    }

    fn enforce_location_permission(&self, uid: u32) -> binder::Result<()> {
        if self
            .permissions
            .holds(uid, &[ACCESS_COARSE_LOCATION, ACCESS_FINE_LOCATION], true)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!(
                "uid {uid} does not have {ACCESS_COARSE_LOCATION} or {ACCESS_FINE_LOCATION}."
            )),
        ))
    }

    fn validate_last_location_request(
        &self,
        provider: &str,
        request: &LastLocationRequest,
        uid: u32,
    ) -> binder::Result<()> {
        if request.hidden_from_app_ops {
            self.enforce(
                uid,
                UPDATE_APP_OPS_STATS,
                Some("hiding from app ops requires android.permission.UPDATE_APP_OPS_STATS"),
            )?;
        }
        if request.adas_gnss_bypass
            && let Some(message) = adas_bypass_error(provider, self.automotive)
        {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(message),
            ));
        }
        if request.location_settings_ignored {
            self.enforce(uid, LOCATION_BYPASS, None)?;
        }
        Ok(())
    }
}

impl ILocationManager for LocationManager {
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (permissions, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        let uid = ThreadState::get_calling_uid();
        if self.permissions.holds(uid, permissions, any) {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    fn r#getLastLocation(
        &self,
        provider: Option<&str>,
        request: Option<&LastLocationRequest>,
        package_name: Option<&str>,
        attribution_tag: Option<&str>,
    ) -> binder::Result<Option<atl_parcelables::android::location::Location>> {
        let provider = non_null(provider)?;
        let request = non_null(request)?;
        let package_name = non_null(package_name)?;
        let uid = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        packages.check_package(uid, Some(package_name))?;
        self.enforce_location_permission(uid)?;
        if ThreadState::get_calling_pid() == std::process::id() as i32 && attribution_tag.is_none()
        {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                None::<&str>,
            ));
        }
        self.validate_last_location_request(provider, request, uid)?;
        atl_diag::answered(LOCATION_MANAGER, "getLastLocation (no cached location)");
        Ok(None)
    }

    fn r#isGeocodeAvailable(&self) -> binder::Result<bool> {
        atl_diag::answered(LOCATION_MANAGER, "isGeocodeAvailable (no geocoder)");
        Ok(false)
    }

    fn r#getGnssCapabilities(&self) -> binder::Result<Option<GnssCapabilities>> {
        atl_diag::answered(LOCATION_MANAGER, "getGnssCapabilities (no GNSS manager)");
        Ok(Some(GnssCapabilities::default()))
    }

    fn r#getGnssYearOfHardware(&self) -> binder::Result<i32> {
        atl_diag::answered(LOCATION_MANAGER, "getGnssYearOfHardware (no GNSS manager)");
        Ok(0)
    }

    fn r#getGnssHardwareModelName(&self) -> binder::Result<Option<String>> {
        atl_diag::answered(
            LOCATION_MANAGER,
            "getGnssHardwareModelName (no GNSS manager)",
        );
        Ok(Some(String::new()))
    }

    fn r#getGnssBatchSize(&self) -> binder::Result<i32> {
        atl_diag::answered(LOCATION_MANAGER, "getGnssBatchSize (no GNSS manager)");
        Ok(0)
    }

    fn r#hasProvider(&self, provider: Option<&str>) -> binder::Result<bool> {
        let provider = non_null(provider)?;
        let exists = provider == PASSIVE_PROVIDER;
        atl_diag::answered(LOCATION_MANAGER, "hasProvider (passive only)");
        Ok(exists)
    }

    fn r#getAllProviders(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        atl_diag::answered(LOCATION_MANAGER, "getAllProviders (passive only)");
        Ok(Some(vec![Some(PASSIVE_PROVIDER.to_owned())]))
    }

    fn r#getProviderProperties(
        &self,
        provider: Option<&str>,
    ) -> binder::Result<Option<ProviderProperties>> {
        let provider = non_null(provider)?;
        if provider != PASSIVE_PROVIDER {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("provider \"{provider}\" does not exist")),
            ));
        }
        atl_diag::answered(LOCATION_MANAGER, "getProviderProperties (passive provider)");
        Ok(Some(passive_properties()))
    }
}

pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    automotive: bool,
) -> SpIBinder {
    BnLocationManager::new_binder(
        LocationManager {
            packages,
            permissions,
            automotive,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adas_bypass_checks_automotive_before_provider() {
        assert_eq!(
            adas_bypass_error("network", false),
            Some("adas gnss bypass requests are only allowed on automotive devices")
        );
        assert_eq!(
            adas_bypass_error("network", true),
            Some("adas gnss bypass requests are only allowed on the \"gps\" provider")
        );
        assert_eq!(adas_bypass_error("gps", true), None);
    }

    #[test]
    fn passive_provider_properties_match_aosp() {
        assert_eq!(
            passive_properties(),
            ProviderProperties {
                has_network_requirement: false,
                has_satellite_requirement: false,
                has_cell_requirement: false,
                has_monetary_cost: false,
                has_altitude_support: false,
                has_speed_support: false,
                has_bearing_support: false,
                power_usage: 1,
                accuracy: 1,
            }
        );
    }

    #[test]
    fn gnss_capabilities_default_is_empty() {
        assert_eq!(
            GnssCapabilities::default(),
            GnssCapabilities {
                top_flags: 0,
                is_adr_capability_known: false,
                measurement_corrections_flags: 0,
                power_flags: 0,
            }
        );
    }
}
