// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `remote_provisioning` service (Context.REMOTE_PROVISIONING_SERVICE): RemoteProvisioningService's Stub (frameworks/base services/core/.../security/rkp) on a device with no rkpd app.
//! AOSP's system_server always publishes the name; `getRegistration` hands the request to RegistrationProxy, which binds the rkpd app, and a registration that cannot be made is answered `callback.onError(error.toString())`.
//! ATL ships no rkpd app, so every request takes that path at once. keystore2's `rkpd_client` looks the name up with a blocking `getService` (libbinder polls 5 s on a miss) and, on `onError`, falls back to the factory key (`remote_provisioning.rs`: Err -> warn, `Ok(None)` unless rkp_only).
//! Not published, every `generateKey` of an attested key waits the 5 s out first.
//! Left out: no registration is ever made (`onSuccess`), cancellation (`cancelGetRegistration` is not in the pinned AIDL).
//! RegistrationProxy's own error text is not in the pinned tree (it lives in the rkpd client library); the text here says what is missing.

use atl_aidl::aidl::android::security::rkp::IGetRegistrationCallback::IGetRegistrationCallback;
use atl_aidl::aidl::android::security::rkp::IRemoteProvisioning::{
    BnRemoteProvisioning, IRemoteProvisioning,
};
use binder::{BinderFeatures, Interface, SpIBinder, Strong};

const INTERFACE: &str = "IRemoteProvisioning";
/// What `getRegistration` reports for every name: the registration needs the rkpd app (`com.android.rkpdapp`), which this build does not ship.
const NO_RKPD: &str = "rkpd is not available: no remote key provisioning app is installed";

struct RemoteProvisioningService;

impl Interface for RemoteProvisioningService {}

impl IRemoteProvisioning for RemoteProvisioningService {
    /// RemoteProvisioningImpl.getRegistration with a registration that cannot be made: oneway, so the answer is the callback's `onError`.
    fn r#getRegistration(
        &self,
        irpc_name: Option<&str>,
        callback: Option<&Strong<dyn IGetRegistrationCallback>>,
    ) -> binder::Result<()> {
        atl_diag::answered(
            INTERFACE,
            &format!(
                "getRegistration({}) -> onError (no rkpd)",
                irpc_name.unwrap_or("")
            ),
        );
        if let Some(callback) = callback {
            // AOSP logs the dead client (RemoteException) and goes on.
            let _ = callback.r#onError(Some(NO_RKPD));
        }
        Ok(())
    }
}

/// The `remote_provisioning` binder, for `addService`.
pub fn new_binder() -> SpIBinder {
    BnRemoteProvisioning::new_binder(RemoteProvisioningService, BinderFeatures::default())
        .as_binder()
}
