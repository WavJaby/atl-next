// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `network_management` service (Context.NETWORKMANAGEMENT_SERVICE): INetworkManagementService, which AMS puts in every app's bindApplication services (getCommonServicesLocked) and apps reach by name (StrictMode's
//! cleartext policy, Google's setupwizard at every process start: a null service is an NPE there).
//! Behaviour = NetworkManagementService.java: every call is gated first, by NetworkStack (`PermissionUtils.enforceNetworkStackPermission`: NETWORK_STACK or MAINLINE_NETWORK_STACK, CONNECTIVITY_INTERNAL too where
//! AOSP adds it), by the system uid (`enforceSystemUid`) or by an `@EnforcePermission` the stub's hook checks; an ordinary app gets AOSP's SecurityException text. What AOSP would do next goes to netd and
//! the kernel's interfaces, iptables and bpf maps, which a Linux desktop session owns: a caller that passes the gate gets UNKNOWN_TRANSACTION (counted), never a change to the host's network.
//! Served on purpose: `isBandwidthControlEnabled` (true, no gate), `setUidCleartextNetworkPolicy` for the caller's own uid (no gate: StrictMode; accepted, nothing enforces the policy on the host and the policy is
//! not kept), observers (accepted, never notified: no interface event source).
//! Left out: `setInterfaceConfig` (its InterfaceConfiguration has no parcel codec: the stub refuses the argument first, counted `refused-parcel`, where AOSP checks the permission first).

use std::sync::Arc;

use atl_aidl::aidl::android::net::INetworkManagementEventObserver::INetworkManagementEventObserver;
use atl_aidl::aidl::android::os::INetworkManagementService::{
    BnNetworkManagementService, EnforcePermission, INetworkManagementService,
};
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::packages::Permissions;

const INTERFACE: &str = "INetworkManagementService";
/// Manifest.permission.CONNECTIVITY_INTERNAL, NETWORK_STACK and NetworkStack.PERMISSION_MAINLINE_NETWORK_STACK.
const CONNECTIVITY_INTERNAL: &str = "android.permission.CONNECTIVITY_INTERNAL";
const NETWORK_STACK: &str = "android.permission.NETWORK_STACK";
const MAINLINE_NETWORK_STACK: &str = "android.permission.MAINLINE_NETWORK_STACK";
/// Process.SYSTEM_UID.
const SYSTEM_UID: u32 = 1000;

/// What a call needs before AOSP does any work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// PermissionUtils.enforceNetworkStackPermission.
    NetworkStack,
    /// PermissionUtils.enforceNetworkStackPermissionOr(CONNECTIVITY_INTERNAL).
    NetworkStackOrInternal,
    /// enforceSystemUid.
    SystemUid,
}

/// The gate for the caller `uid`: `Ok`, or the SecurityException text. `holds` = Permissions::holds (uid, permissions, any).
fn enforce(gate: Gate, uid: u32, holds: impl Fn(u32, &[&str], bool) -> bool) -> Result<(), String> {
    let any_of: &[&str] = match gate {
        Gate::SystemUid => {
            return if uid == SYSTEM_UID {
                Ok(())
            } else {
                Err("Only available to AID_SYSTEM".to_owned())
            };
        }
        Gate::NetworkStack => &[NETWORK_STACK, MAINLINE_NETWORK_STACK],
        Gate::NetworkStackOrInternal => {
            &[CONNECTIVITY_INTERNAL, NETWORK_STACK, MAINLINE_NETWORK_STACK]
        }
    };
    if holds(uid, any_of, true) {
        Ok(())
    } else {
        // PermissionUtils.enforceAnyPermissionOf
        Err(format!(
            "Requires one of the following permissions: {}.",
            any_of.join(", ")
        ))
    }
}

struct NetworkManagementService {
    permissions: Arc<Permissions>,
}

impl Interface for NetworkManagementService {}

impl NetworkManagementService {
    fn gate(&self, method: &str, gate: Gate) -> binder::Result<()> {
        enforce(gate, ThreadState::get_calling_uid(), |uid, p, any| {
            self.permissions.holds(uid, p, any)
        })
        .map_err(|message| denied(method, message))
    }

    /// The gate passed: AOSP's next step is netd / the kernel, not there.
    fn gated<T>(&self, method: &str, gate: Gate) -> binder::Result<T> {
        self.gate(method, gate)?;
        unimplemented(method)
    }
}

fn denied(method: &str, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

fn unimplemented<T>(method: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} (no netd)"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

impl INetworkManagementService for NetworkManagementService {
    /// `@EnforcePermission` (SHUTDOWN, NETWORK_SETTINGS, OBSERVE_NETWORK_POLICY): the caller's install-time grants decide (Permissions::holds, rule A); root / system hold all.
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
        Err(denied(
            method,
            format!("{method}: caller lacks {permission:?}"),
        ))
    }
    fn r#registerObserver(
        &self,
        _observer: Option<&Strong<dyn INetworkManagementEventObserver>>,
    ) -> binder::Result<()> {
        self.gate("registerObserver", Gate::NetworkStack)
    }
    fn r#unregisterObserver(
        &self,
        _observer: Option<&Strong<dyn INetworkManagementEventObserver>>,
    ) -> binder::Result<()> {
        self.gate("unregisterObserver", Gate::NetworkStack)
    }
    fn r#listInterfaces(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        self.gated("listInterfaces", Gate::NetworkStackOrInternal)
    }
    fn r#getInterfaceConfig(
        &self,
        _iface: Option<&str>,
    ) -> binder::Result<Option<atl_parcelables::android::net::InterfaceConfiguration>> {
        self.gated("getInterfaceConfig", Gate::NetworkStackOrInternal)
    }
    fn r#clearInterfaceAddresses(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("clearInterfaceAddresses", Gate::NetworkStack)
    }
    fn r#setInterfaceDown(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("setInterfaceDown", Gate::NetworkStack)
    }
    fn r#setInterfaceUp(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("setInterfaceUp", Gate::NetworkStack)
    }
    fn r#setInterfaceIpv6PrivacyExtensions(
        &self,
        _iface: Option<&str>,
        _enable: bool,
    ) -> binder::Result<()> {
        self.gated("setInterfaceIpv6PrivacyExtensions", Gate::NetworkStack)
    }
    fn r#disableIpv6(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("disableIpv6", Gate::NetworkStack)
    }
    fn r#enableIpv6(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("enableIpv6", Gate::NetworkStack)
    }
    fn r#setIPv6AddrGenMode(&self, _iface: Option<&str>, _mode: i32) -> binder::Result<()> {
        self.gated("setIPv6AddrGenMode", Gate::NetworkStack)
    }
    fn r#shutdown(&self) -> binder::Result<()> {
        unimplemented("shutdown")
    }
    fn r#setInterfaceQuota(&self, _iface: Option<&str>, _quota_bytes: i64) -> binder::Result<()> {
        self.gated("setInterfaceQuota", Gate::NetworkStack)
    }
    fn r#removeInterfaceQuota(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("removeInterfaceQuota", Gate::NetworkStack)
    }
    fn r#setInterfaceAlert(&self, _iface: Option<&str>, _alert_bytes: i64) -> binder::Result<()> {
        self.gated("setInterfaceAlert", Gate::NetworkStack)
    }
    fn r#removeInterfaceAlert(&self, _iface: Option<&str>) -> binder::Result<()> {
        self.gated("removeInterfaceAlert", Gate::NetworkStack)
    }
    fn r#setUidOnMeteredNetworkDenylist(&self, _uid: i32, _enable: bool) -> binder::Result<()> {
        self.gated("setUidOnMeteredNetworkDenylist", Gate::NetworkStack)
    }
    fn r#setUidOnMeteredNetworkAllowlist(&self, _uid: i32, _enable: bool) -> binder::Result<()> {
        self.gated("setUidOnMeteredNetworkAllowlist", Gate::NetworkStack)
    }
    fn r#setDataSaverModeEnabled(&self, _enable: bool) -> binder::Result<bool> {
        unimplemented("setDataSaverModeEnabled")
    }
    /// A caller setting its own uid's policy needs nothing (StrictMode.setCleartextNetworkPolicy); another uid's needs NetworkStack. Accepted, not kept: nothing enforces it on the host.
    fn r#setUidCleartextNetworkPolicy(&self, uid: i32, _policy: i32) -> binder::Result<()> {
        if u32::try_from(uid) != Ok(ThreadState::get_calling_uid()) {
            self.gate("setUidCleartextNetworkPolicy", Gate::NetworkStack)?;
        }
        atl_diag::answered(INTERFACE, "setUidCleartextNetworkPolicy (not enforced)");
        Ok(())
    }
    fn r#isBandwidthControlEnabled(&self) -> binder::Result<bool> {
        Ok(true)
    }
    fn r#setFirewallEnabled(&self, _enabled: bool) -> binder::Result<()> {
        self.gated("setFirewallEnabled", Gate::SystemUid)
    }
    fn r#isFirewallEnabled(&self) -> binder::Result<bool> {
        self.gated("isFirewallEnabled", Gate::SystemUid)
    }
    fn r#setFirewallUidRule(&self, _chain: i32, _uid: i32, _rule: i32) -> binder::Result<()> {
        self.gated("setFirewallUidRule", Gate::SystemUid)
    }
    fn r#setFirewallUidRules(
        &self,
        _chain: i32,
        _uids: Option<&[i32]>,
        _rules: Option<&[i32]>,
    ) -> binder::Result<()> {
        self.gated("setFirewallUidRules", Gate::SystemUid)
    }
    fn r#setFirewallChainEnabled(&self, _chain: i32, _enable: bool) -> binder::Result<()> {
        self.gated("setFirewallChainEnabled", Gate::SystemUid)
    }
    fn r#allowProtect(&self, _uid: i32) -> binder::Result<()> {
        self.gated("allowProtect", Gate::NetworkStack)
    }
    fn r#denyProtect(&self, _uid: i32) -> binder::Result<()> {
        self.gated("denyProtect", Gate::NetworkStack)
    }
    fn r#isNetworkRestricted(&self, _uid: i32) -> binder::Result<bool> {
        unimplemented("isNetworkRestricted")
    }
}

/// The `network_management` binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnNetworkManagementService::new_binder(
        NetworkManagementService { permissions },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: fn(u32, &[&str], bool) -> bool = |_, _, _| false;

    /// An app without any of them: PermissionUtils.enforceAnyPermissionOf's text, the extra permission first (enforceNetworkStackPermissionOr appends NETWORK_STACK and MAINLINE after it).
    #[test]
    fn app_is_denied_with_the_permissions_it_lacks_in_aosps_order() {
        assert_eq!(
            enforce(Gate::NetworkStack, 10012, NONE),
            Err("Requires one of the following permissions: android.permission.NETWORK_STACK, android.permission.MAINLINE_NETWORK_STACK.".to_owned())
        );
        assert_eq!(
            enforce(Gate::NetworkStackOrInternal, 10012, NONE),
            Err("Requires one of the following permissions: android.permission.CONNECTIVITY_INTERNAL, android.permission.NETWORK_STACK, android.permission.MAINLINE_NETWORK_STACK.".to_owned())
        );
    }

    /// hasAnyPermissionOf: one of them is enough (any = true), asked for the binder caller.
    #[test]
    fn any_one_permission_passes() {
        let internal_only = |uid: u32, p: &[&str], any: bool| {
            any && uid == 10001 && p.contains(&"android.permission.CONNECTIVITY_INTERNAL")
        };
        assert_eq!(
            enforce(Gate::NetworkStackOrInternal, 10001, internal_only),
            Ok(())
        );
        // NetworkStack alone does not list CONNECTIVITY_INTERNAL
        assert!(enforce(Gate::NetworkStack, 10001, internal_only).is_err());
        assert!(enforce(Gate::NetworkStackOrInternal, 10002, internal_only).is_err());
    }

    /// enforceSystemUid: `uid != Process.SYSTEM_UID` throws, whatever permissions the caller holds (root included).
    #[test]
    fn system_uid_gate_ignores_permissions() {
        let all = |_: u32, _: &[&str], _: bool| true;
        assert_eq!(enforce(Gate::SystemUid, 1000, NONE), Ok(()));
        assert_eq!(
            enforce(Gate::SystemUid, 0, all),
            Err("Only available to AID_SYSTEM".to_owned())
        );
        assert!(enforce(Gate::SystemUid, 10012, all).is_err());
    }
}
