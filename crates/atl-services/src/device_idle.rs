// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `deviceidle` service (DeviceIdleController.BinderService, apex/jobscheduler/service/java/com/android/server/DeviceIdleController.java :2130): PowerExemptionManager's constructor (:529-531)
//! and DeviceIdleManager wrap it. SystemServer starts the controller unconditionally (:2011-2013); its onStart publishes the binder (:2696).
//! At boot, `allow-in-power-save(-except-idle)` resolves from scanned system packages once (:2639-2673, `MATCH_ANY_USER | MATCH_SYSTEM_ONLY`); full entries also enter except-idle.
//! ActivityManager and the binder share [`PowerSaveAllowlist`]. Name answers use `Packages::visible` like filterAppAccess (:2245-2259, :3055-3133); app-id answers follow buildAppIdArray (:4381-4407).
//! User, removed, and temporary lists stay empty; mutators need DEVICE_POWER or a signature permission. ATL never dozes apps, but AOSP answers allowlist state whether idle restrictions are active.
//!
//! ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS opens Settings' RequestIgnoreBatteryOptimizations activity; ATL ships no Settings app, so that intent resolves to nothing (the caller's ActivityNotFoundException path), as on a device without Settings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use atl_aidl::aidl::android::os::IDeviceIdleController::{
    BnDeviceIdleController, EnforcePermission, IDeviceIdleController,
};
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::packages::{FLAG_SYSTEM, PackageTable, Packages, Permissions};
use atl_services_types::permission;

/// The name the answers are counted under (`atl_diag::answered`, the app gate's SERVICE_CALLS).
const DEVICE_IDLE: &str = "IDeviceIdleController";
const DEVICE_POWER: &str = "android.permission.DEVICE_POWER";
const CHANGE_TEMP_WHITELIST: &str = "android.permission.CHANGE_DEVICE_IDLE_TEMP_WHITELIST";
/// addPowerSaveTempAllowlistAppChecked's enforce message (:3206-3207).
const TEMP_MESSAGE: &str = "No permission to change device idle whitelist";

/// The boot-resolved system allowlist shared by ActivityManager and the deviceidle binder.
#[derive(Debug, Clone, Default)]
pub struct PowerSaveAllowlist {
    full: BTreeMap<String, u32>,
    except_idle: BTreeMap<String, u32>,
    full_app_ids: BTreeSet<u32>,
    except_idle_app_ids: BTreeSet<u32>,
}

impl PowerSaveAllowlist {
    /// DeviceIdleController.onStart (:2639-2673): full entries also enter except-idle; unresolved or non-system names are skipped.
    pub fn resolve(
        packages: &Packages,
        power_save: &BTreeSet<String>,
        power_save_except_idle: &BTreeSet<String>,
    ) -> Self {
        let full = resolve_system_packages(packages, power_save);
        let mut except_idle = resolve_system_packages(packages, power_save_except_idle);
        except_idle.extend(full.iter().map(|(name, app_id)| (name.clone(), *app_id)));
        let full_app_ids = full.values().copied().collect();
        let except_idle_app_ids = except_idle.values().copied().collect();
        Self {
            full,
            except_idle,
            full_app_ids,
            except_idle_app_ids,
        }
    }

    fn entries(&self, except_idle: bool) -> &BTreeMap<String, u32> {
        if except_idle {
            &self.except_idle
        } else {
            &self.full
        }
    }

    pub(crate) fn contains_full_app_id(&self, uid: u32) -> bool {
        self.full_app_ids.contains(&permission::app_id(uid))
    }

    fn contains_package(&self, name: &str, except_idle: bool) -> bool {
        self.entries(except_idle).contains_key(name)
    }

    fn names_visible_to(
        &self,
        packages: &Packages,
        caller_uid: u32,
        except_idle: bool,
    ) -> Vec<String> {
        self.entries(except_idle)
            .keys()
            .filter_map(|name| packages.visible(caller_uid, name).map(|_| name.clone()))
            .collect()
    }

    fn app_ids(&self, except_idle: bool) -> Vec<i32> {
        let app_ids = if except_idle {
            &self.except_idle_app_ids
        } else {
            &self.full_app_ids
        };
        app_ids
            .iter()
            .copied()
            .map(|app_id| i32::try_from(app_id).expect("Android app ids fit in a signed int"))
            .collect()
    }
}

fn resolve_system_packages(packages: &Packages, names: &BTreeSet<String>) -> BTreeMap<String, u32> {
    names
        .iter()
        .filter_map(|name| {
            let package = packages.by_name(name)?;
            (package.app().flags & FLAG_SYSTEM != 0)
                .then(|| (package.name().to_owned(), permission::app_id(package.uid)))
        })
        .collect()
}

struct DeviceIdle {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    power_save: Arc<PowerSaveAllowlist>,
}

impl Interface for DeviceIdle {}

impl DeviceIdle {
    fn system_names_for(&self, caller_uid: u32, except_idle: bool) -> Vec<String> {
        let packages = self.packages.snapshot();
        self.power_save
            .names_visible_to(&packages, caller_uid, except_idle)
    }

    fn whitelist_names(
        &self,
        what: &str,
        except_idle: bool,
    ) -> binder::Result<Option<Vec<Option<String>>>> {
        let names = self.system_names_for(ThreadState::get_calling_uid(), except_idle);
        atl_diag::answered(DEVICE_IDLE, what);
        Ok(Some(names.into_iter().map(Some).collect()))
    }

    fn whitelist_app_ids(&self, what: &str, except_idle: bool) -> binder::Result<Option<Vec<i32>>> {
        atl_diag::answered(DEVICE_IDLE, what);
        Ok(Some(self.power_save.app_ids(except_idle)))
    }

    fn is_whitelisted(
        &self,
        name: Option<&str>,
        what: &str,
        except_idle: bool,
    ) -> binder::Result<bool> {
        let caller_uid = ThreadState::get_calling_uid();
        let allowed = name.is_some_and(|name| {
            let packages = self.packages.snapshot();
            packages.visible(caller_uid, name).is_some()
                && self.power_save.contains_package(name, except_idle)
        });
        atl_diag::answered(DEVICE_IDLE, what);
        Ok(allowed)
    }

    /// Context.enforceCallingOrSelfPermission(permission, message) (ContextImpl.enforce :2430-2440); a holder gets the counted refusal `what` (no allowlist store).
    fn enforce(&self, permission: &str, message: Option<&str>, what: &str) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        if !self.permissions.holds(uid, &[permission], false) {
            let prefix = message.map(|m| format!("{m}: ")).unwrap_or_default();
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some(format!(
                    "{prefix}Neither user {uid} nor current process has {permission}."
                )),
            ));
        }
        atl_diag::refused(DEVICE_IDLE, &format!("{what} (no allowlist store)"));
        Err(Status::new_exception(
            ExceptionCode::UNSUPPORTED_OPERATION,
            None,
        ))
    }

    fn empty_names(&self, what: &str) -> binder::Result<Option<Vec<Option<String>>>> {
        atl_diag::answered(DEVICE_IDLE, &format!("{what} (empty)"));
        Ok(Some(Vec::new()))
    }

    fn empty_ids(&self, what: &str) -> binder::Result<Option<Vec<i32>>> {
        atl_diag::answered(DEVICE_IDLE, &format!("{what} (empty)"));
        Ok(Some(Vec::new()))
    }
}

impl IDeviceIdleController for DeviceIdle {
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
        let uid = ThreadState::get_calling_uid();
        if self.permissions.holds(uid, perms, any) {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    fn r#addPowerSaveWhitelistApp(&self, _name: Option<&str>) -> binder::Result<()> {
        self.enforce(DEVICE_POWER, None, "addPowerSaveWhitelistApp")
    }

    fn r#addPowerSaveWhitelistApps(
        &self,
        _names: Option<&[Option<String>]>,
    ) -> binder::Result<i32> {
        self.enforce(DEVICE_POWER, None, "addPowerSaveWhitelistApps")?;
        Ok(0)
    }

    fn r#removePowerSaveWhitelistApp(&self, _name: Option<&str>) -> binder::Result<()> {
        self.enforce(DEVICE_POWER, None, "removePowerSaveWhitelistApp")
    }

    fn r#removeSystemPowerWhitelistApp(&self, _name: Option<&str>) -> binder::Result<()> {
        self.enforce(DEVICE_POWER, None, "removeSystemPowerWhitelistApp")
    }

    fn r#restoreSystemPowerWhitelistApp(&self, _name: Option<&str>) -> binder::Result<()> {
        self.enforce(DEVICE_POWER, None, "restoreSystemPowerWhitelistApp")
    }

    fn r#getRemovedSystemPowerWhitelistApps(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.empty_names("getRemovedSystemPowerWhitelistApps")
    }

    fn r#getSystemPowerWhitelistExceptIdle(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.whitelist_names("getSystemPowerWhitelistExceptIdle", true)
    }

    fn r#getSystemPowerWhitelist(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.whitelist_names("getSystemPowerWhitelist", false)
    }

    fn r#getUserPowerWhitelist(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.empty_names("getUserPowerWhitelist")
    }

    fn r#getFullPowerWhitelistExceptIdle(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.whitelist_names("getFullPowerWhitelistExceptIdle", true)
    }

    fn r#getFullPowerWhitelist(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.whitelist_names("getFullPowerWhitelist", false)
    }

    fn r#getAppIdWhitelistExceptIdle(&self) -> binder::Result<Option<Vec<i32>>> {
        self.whitelist_app_ids("getAppIdWhitelistExceptIdle", true)
    }

    fn r#getAppIdWhitelist(&self) -> binder::Result<Option<Vec<i32>>> {
        self.whitelist_app_ids("getAppIdWhitelist", false)
    }

    fn r#getAppIdUserWhitelist(&self) -> binder::Result<Option<Vec<i32>>> {
        self.empty_ids("getAppIdUserWhitelist")
    }

    fn r#getAppIdTempWhitelist(&self) -> binder::Result<Option<Vec<i32>>> {
        self.empty_ids("getAppIdTempWhitelist")
    }

    fn r#isPowerSaveWhitelistExceptIdleApp(&self, name: Option<&str>) -> binder::Result<bool> {
        self.is_whitelisted(name, "isPowerSaveWhitelistExceptIdleApp", true)
    }

    fn r#isPowerSaveWhitelistApp(&self, name: Option<&str>) -> binder::Result<bool> {
        self.is_whitelisted(name, "isPowerSaveWhitelistApp", false)
    }

    fn r#addPowerSaveTempWhitelistApp(
        &self,
        _name: Option<&str>,
        _duration: i64,
        _user_id: i32,
        _reason_code: i32,
        _reason: Option<&str>,
    ) -> binder::Result<()> {
        self.enforce(
            CHANGE_TEMP_WHITELIST,
            Some(TEMP_MESSAGE),
            "addPowerSaveTempWhitelistApp",
        )
    }

    fn r#addPowerSaveTempWhitelistAppForMms(
        &self,
        _name: Option<&str>,
        _user_id: i32,
        _reason_code: i32,
        _reason: Option<&str>,
    ) -> binder::Result<i64> {
        self.enforce(
            CHANGE_TEMP_WHITELIST,
            Some(TEMP_MESSAGE),
            "addPowerSaveTempWhitelistAppForMms",
        )?;
        Ok(0)
    }

    fn r#addPowerSaveTempWhitelistAppForSms(
        &self,
        _name: Option<&str>,
        _user_id: i32,
        _reason_code: i32,
        _reason: Option<&str>,
    ) -> binder::Result<i64> {
        self.enforce(
            CHANGE_TEMP_WHITELIST,
            Some(TEMP_MESSAGE),
            "addPowerSaveTempWhitelistAppForSms",
        )?;
        Ok(0)
    }

    fn r#whitelistAppTemporarily(
        &self,
        _name: Option<&str>,
        _user_id: i32,
        _reason_code: i32,
        _reason: Option<&str>,
    ) -> binder::Result<i64> {
        self.enforce(
            CHANGE_TEMP_WHITELIST,
            Some(TEMP_MESSAGE),
            "whitelistAppTemporarily",
        )?;
        Ok(0)
    }

    /// Reached only past the @EnforcePermission hook, i.e. by a DEVICE_POWER holder: no idle state to leave.
    fn r#exitIdle(&self, _reason: Option<&str>) -> binder::Result<()> {
        atl_diag::answered(DEVICE_IDLE, "exitIdle (never idle)");
        Ok(())
    }
}

/// The `deviceidle` binder, for `addService`.
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    power_save: Arc<PowerSaveAllowlist>,
) -> SpIBinder {
    BnDeviceIdleController::new_binder(
        DeviceIdle {
            packages,
            permissions,
            power_save,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::fixture;

    fn uid(offset: u32) -> u32 {
        permission::FIRST_APPLICATION_UID + offset
    }

    fn app_id(uid: u32) -> i32 {
        i32::try_from(uid).expect("test user-0 app ids fit in a signed int")
    }

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn system_package(
        name: &str,
        uid: u32,
        force_queryable: bool,
    ) -> crate::packages::PackageRecord {
        let mut package = fixture::record(name);
        package.uid = uid;
        package.force_queryable = force_queryable;
        if let Some(app) = package.info.application_info.as_mut() {
            app.flags |= FLAG_SYSTEM;
        }
        package
    }

    /// DeviceIdleController.onStart (:2656-2673): full-list system packages enter both maps.
    #[test]
    fn full_system_package_enters_both_maps_and_returns_sorted_app_ids() {
        let first_name = "com.example.full.a";
        let second_name = "com.example.full.b";
        let first_uid = uid(1);
        let second_uid = uid(2);
        let packages = Packages::new(
            vec![
                system_package(second_name, second_uid, false),
                system_package(first_name, first_uid, false),
            ],
            Default::default(),
        );
        let allowlist = PowerSaveAllowlist::resolve(
            &packages,
            &names(&[first_name, second_name]),
            &BTreeSet::new(),
        );

        assert_eq!(allowlist.full.get(first_name), Some(&first_uid));
        assert_eq!(allowlist.full.get(second_name), Some(&second_uid));
        assert_eq!(allowlist.except_idle.get(first_name), Some(&first_uid));
        assert_eq!(allowlist.except_idle.get(second_name), Some(&second_uid));
        assert_eq!(
            allowlist.app_ids(false),
            vec![app_id(first_uid), app_id(second_uid)]
        );
    }

    /// DeviceIdleController.onStart (:2639-2655): an except-only system package is absent from full.
    #[test]
    fn except_idle_only_system_package_enters_only_except_idle_map() {
        let name = "com.example.except";
        let package_uid = uid(3);
        let packages = Packages::new(
            vec![system_package(name, package_uid, false)],
            Default::default(),
        );
        let allowlist = PowerSaveAllowlist::resolve(&packages, &BTreeSet::new(), &names(&[name]));

        assert!(!allowlist.full.contains_key(name));
        assert_eq!(allowlist.except_idle.get(name), Some(&package_uid));
    }

    /// DeviceIdleController.onStart uses MATCH_ANY_USER | MATCH_SYSTEM_ONLY: listed non-system packages resolve nowhere.
    #[test]
    fn listed_non_system_package_enters_neither_map() {
        let name = "com.example.data";
        let mut package = fixture::record(name);
        package.uid = uid(4);
        let packages = Packages::new(vec![package], Default::default());
        let listed = names(&[name]);
        let allowlist = PowerSaveAllowlist::resolve(&packages, &listed, &listed);

        assert!(!allowlist.full.contains_key(name));
        assert!(!allowlist.except_idle.contains_key(name));
    }

    /// BinderService.getSystemPowerWhitelist (:2209-2212) filters names with filterAppAccess (:3069-3081).
    #[test]
    fn binder_system_names_include_only_packages_visible_to_caller() {
        let caller_name = "com.example.caller";
        let visible_name = "com.example.visible";
        let hidden_name = "com.example.hidden";
        let caller_uid = uid(5);
        let packages = Packages::new(
            vec![
                {
                    let mut caller = fixture::record(caller_name);
                    caller.uid = caller_uid;
                    caller
                },
                system_package(visible_name, uid(6), true),
                system_package(hidden_name, uid(7), false),
            ],
            Default::default(),
        );
        let listed = names(&[visible_name, hidden_name]);
        let allowlist = Arc::new(PowerSaveAllowlist::resolve(
            &packages,
            &listed,
            &BTreeSet::new(),
        ));
        let table = Arc::new(PackageTable::new(packages));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        let device_idle = DeviceIdle {
            packages: table,
            permissions,
            power_save: allowlist,
        };

        assert_eq!(
            device_idle.system_names_for(caller_uid, false),
            vec![visible_name]
        );
    }
}
