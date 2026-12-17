// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `credential` service: AOSP's CredentialManagerService on a device (FEATURE_CREDENTIALS) whose user has enabled no provider. Without the service CredentialManager is null in every app, which Play services do not survive.
//! Every get / create / clear passes AOSP's caller checks and then reports its no-provider error to the callback. No provider is ever reported as enabled.
//! Not built, and counted as unimplemented where a call would reach it: provider sessions (also for an installed system provider, which AOSP would ask), the chooser UI, the list of installed providers, storing the user's choice of providers.

use std::sync::Arc;

use atl_aidl::aidl::android::credentials::IClearCredentialStateCallback::IClearCredentialStateCallback;
use atl_aidl::aidl::android::credentials::ICreateCredentialCallback::ICreateCredentialCallback;
use atl_aidl::aidl::android::credentials::ICredentialManager::{
    BnCredentialManager, ICredentialManager,
};
use atl_aidl::aidl::android::credentials::IGetCandidateCredentialsCallback::IGetCandidateCredentialsCallback;
use atl_aidl::aidl::android::credentials::IGetCredentialCallback::IGetCredentialCallback;
use atl_aidl::aidl::android::credentials::IPrepareGetCredentialCallback::IPrepareGetCredentialCallback;
use atl_aidl::aidl::android::credentials::ISetEnabledProvidersCallback::ISetEnabledProvidersCallback;
use atl_aidl::aidl::android::os::ICancellationSignal::{BnCancellationSignal, ICancellationSignal};
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::android::credentials::{
    ClearCredentialStateRequest, CreateCredentialRequest, CredentialProviderInfo,
    GetCredentialRequest, PrepareGetCredentialResponseInternal,
    RegisterCredentialDescriptionRequest, UnregisterCredentialDescriptionRequest,
};
use atl_services_types::permission;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::packages::{PackageTable, Permissions};

const INTERFACE: &str = "ICredentialManager";
const SET_ORIGIN: &str = "android.permission.CREDENTIAL_MANAGER_SET_ORIGIN";
const SET_ALLOWED_PROVIDERS: &str = "android.permission.CREDENTIAL_MANAGER_SET_ALLOWED_PROVIDERS";
const QUERY_CANDIDATE_CREDENTIALS: &str =
    "android.permission.CREDENTIAL_MANAGER_QUERY_CANDIDATE_CREDENTIALS";
const QUERY_ALL_PACKAGES: &str = "android.permission.QUERY_ALL_PACKAGES";
const LIST_ENABLED_PROVIDERS: &str = "android.permission.LIST_ENABLED_CREDENTIAL_PROVIDERS";
const WRITE_SECURE_SETTINGS: &str = "android.permission.WRITE_SECURE_SETTINGS";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
/// GetCredentialException.TYPE_NO_CREDENTIAL / CreateCredentialException.TYPE_NO_CREATE_OPTIONS.
const NO_CREDENTIAL: &str = "android.credentials.GetCredentialException.TYPE_NO_CREDENTIAL";
const NO_CREATE_OPTIONS: &str =
    "android.credentials.CreateCredentialException.TYPE_NO_CREATE_OPTIONS";
/// CredentialProviderService.SERVICE_INTERFACE and its system variant.
const PROVIDER_INTERFACES: [&str; 2] = [
    "android.service.credentials.CredentialProviderService",
    "android.service.credentials.system.CredentialProviderService",
];
/// The package of config_defaultCredentialManagerAutofillService (core/res config.xml): the one caller getCandidateCredentials takes.
const AUTOFILL_PACKAGE: &str = "com.android.credentialmanager";

struct CredentialManagerService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
}

impl Interface for CredentialManagerService {}

/// The returned cancel handle: every request has ended by the time the caller holds it.
struct Finished;

impl Interface for Finished {}

impl ICancellationSignal for Finished {
    fn r#cancel(&self) -> binder::Result<()> {
        Ok(())
    }
}

type Cancel = Option<Strong<dyn ICancellationSignal>>;

fn finished() -> Cancel {
    Some(BnCancellationSignal::new_binder(
        Finished,
        BinderFeatures::default(),
    ))
}

fn refused(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

fn security(method: &str, message: String) -> Status {
    refused(method, ExceptionCode::SECURITY, message)
}

fn non_null<T>(method: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| {
        refused(
            method,
            ExceptionCode::NULL_POINTER,
            "required argument is null".to_owned(),
        )
    })
}

fn unimplemented<T>(method: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method}"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

impl CredentialManagerService {
    /// enforceCallingPackage: the named package exists and its uid is the caller's.
    fn enforce_calling_package(
        &self,
        method: &str,
        uid: u32,
        package: Option<&str>,
    ) -> binder::Result<()> {
        let package = non_null(method, package)?;
        let packages = self.packages.snapshot();
        if packages.is_same_app(package, uid) {
            return Ok(());
        }
        let message = if packages.by_name(package).is_some() {
            format!("{package} does not belong to uid {uid}")
        } else {
            format!("{package} not found")
        };
        Err(security(method, message))
    }

    /// Context.enforceCallingPermission.
    fn enforce(&self, method: &str, uid: u32, permission: &str) -> binder::Result<()> {
        if self.permissions.check(uid, Some(permission)) {
            return Ok(());
        }
        Err(security(
            method,
            format!("uid {uid} does not have {permission}."),
        ))
    }

    /// An origin needs SET_ORIGIN, allowed providers need SET_ALLOWED_PROVIDERS (validateGetCredentialRequest).
    fn validate_get(
        &self,
        method: &str,
        uid: u32,
        request: &GetCredentialRequest,
    ) -> binder::Result<()> {
        if request.origin.is_some() {
            self.enforce(method, uid, SET_ORIGIN)?;
        }
        let restricted = request
            .options
            .iter()
            .flatten()
            .flatten()
            .any(|o| o.allowed_providers.as_ref().is_some_and(|p| !p.is_empty()));
        if restricted {
            self.enforce(method, uid, SET_ALLOWED_PROVIDERS)?;
        }
        Ok(())
    }

    /// Whether any installed package declares a credential provider service.
    fn provider_installed(&self) -> bool {
        let packages = self.packages.snapshot();
        PROVIDER_INTERFACES.iter().any(|action| {
            let intent = Intent {
                action: Some((*action).to_owned()),
                ..Default::default()
            };
            !crate::package::query_intent_services(
                &packages,
                permission::SYSTEM_UID,
                &intent,
                None,
                0,
                0,
            )
            .is_empty()
        })
    }

    /// The answer is "no provider"; an installed one that AOSP could have asked is counted.
    fn no_provider(&self, method: &str) {
        if self.provider_installed() {
            atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} (provider sessions)"));
        }
        atl_diag::answered(INTERFACE, &format!("{method} (no provider enabled)"));
    }

    /// verifyGetProvidersPermission, then CredentialProviderInfoFactory's list: empty with no provider installed. Describing an installed one is not built.
    fn provider_services(
        &self,
        method: &str,
        uid: u32,
        user_id: i32,
    ) -> binder::Result<Option<Vec<Option<CredentialProviderInfo>>>> {
        if !self
            .permissions
            .holds(uid, &[QUERY_ALL_PACKAGES, LIST_ENABLED_PROVIDERS], true)
        {
            return Err(security(
                method,
                "Caller is missing permission: QUERY_ALL_PACKAGES or LIST_ENABLED_CREDENTIAL_PROVIDERS"
                    .to_owned(),
            ));
        }
        // getEnabledProvidersForUser's handleIncomingUser
        if i32::try_from(permission::user_id(uid)) != Ok(user_id) {
            self.enforce(method, uid, INTERACT_ACROSS_USERS_FULL)?;
        }
        if self.provider_installed() {
            return unimplemented(method);
        }
        atl_diag::answered(INTERFACE, &format!("{method} (none installed)"));
        Ok(Some(Vec::new()))
    }
}

/// registerCredentialDescription / unregister with DeviceConfig enable_credential_description_api at its default, off.
fn description_api_off(method: &str) -> binder::Result<()> {
    Err(refused(
        method,
        ExceptionCode::UNSUPPORTED_OPERATION,
        "Feature not supported".to_owned(),
    ))
}

impl ICredentialManager for CredentialManagerService {
    fn r#executeGetCredential(
        &self,
        request: Option<&GetCredentialRequest>,
        callback: Option<&Strong<dyn IGetCredentialCallback>>,
        calling_package: Option<&str>,
    ) -> binder::Result<Cancel> {
        const METHOD: &str = "executeGetCredential";
        let uid = ThreadState::get_calling_uid();
        self.enforce_calling_package(METHOD, uid, calling_package)?;
        self.validate_get(METHOD, uid, non_null(METHOD, request)?)?;
        let callback = non_null(METHOD, callback)?;
        self.no_provider(METHOD);
        // a caller that died takes no error (AOSP logs the RemoteException)
        let _ = callback.onError(
            Some(NO_CREDENTIAL),
            Some("No credentials available on this device."),
        );
        Ok(finished())
    }

    fn r#executePrepareGetCredential(
        &self,
        request: Option<&GetCredentialRequest>,
        prepare_callback: Option<&Strong<dyn IPrepareGetCredentialCallback>>,
        _get_callback: Option<&Strong<dyn IGetCredentialCallback>>,
        calling_package: Option<&str>,
    ) -> binder::Result<Cancel> {
        const METHOD: &str = "executePrepareGetCredential";
        let uid = ThreadState::get_calling_uid();
        self.validate_get(METHOD, uid, non_null(METHOD, request)?)?;
        self.enforce_calling_package(METHOD, uid, calling_package)?;
        let callback = non_null(METHOD, prepare_callback)?;
        self.no_provider(METHOD);
        let response = PrepareGetCredentialResponseInternal {
            has_query_api_permission: self
                .permissions
                .check(uid, Some(QUERY_CANDIDATE_CREDENTIALS)),
            ..Default::default()
        };
        let _ = callback.onResponse(Some(&response));
        Ok(finished())
    }

    fn r#executeCreateCredential(
        &self,
        request: Option<&CreateCredentialRequest>,
        callback: Option<&Strong<dyn ICreateCredentialCallback>>,
        calling_package: Option<&str>,
    ) -> binder::Result<Cancel> {
        const METHOD: &str = "executeCreateCredential";
        let uid = ThreadState::get_calling_uid();
        if non_null(METHOD, request)?.origin.is_some() {
            self.enforce(METHOD, uid, SET_ORIGIN)?;
        }
        self.enforce_calling_package(METHOD, uid, calling_package)?;
        let callback = non_null(METHOD, callback)?;
        self.no_provider(METHOD);
        let _ = callback.onError(
            Some(NO_CREATE_OPTIONS),
            Some("No create options available."),
        );
        Ok(finished())
    }

    /// Only the device's credential autofill package may ask.
    fn r#getCandidateCredentials(
        &self,
        _request: Option<&GetCredentialRequest>,
        _callback: Option<&Strong<dyn IGetCandidateCredentialsCallback>>,
        _client_callback: Option<&SpIBinder>,
        _calling_package: Option<&str>,
    ) -> binder::Result<Cancel> {
        const METHOD: &str = "getCandidateCredentials";
        let uid = ThreadState::get_calling_uid();
        if !self.packages.snapshot().is_same_app(AUTOFILL_PACKAGE, uid) {
            return Err(security(
                METHOD,
                format!("uid {uid} is not the device's credential autofill package."),
            ));
        }
        unimplemented(METHOD)
    }

    fn r#clearCredentialState(
        &self,
        request: Option<&ClearCredentialStateRequest>,
        callback: Option<&Strong<dyn IClearCredentialStateCallback>>,
        calling_package: Option<&str>,
    ) -> binder::Result<Cancel> {
        const METHOD: &str = "clearCredentialState";
        let uid = ThreadState::get_calling_uid();
        self.enforce_calling_package(METHOD, uid, calling_package)?;
        non_null(METHOD, request)?;
        let callback = non_null(METHOD, callback)?;
        self.no_provider(METHOD);
        let _ = callback.onError(
            Some("UNKNOWN"),
            Some("No credentials available on this device"),
        );
        Ok(finished())
    }

    /// Without WRITE_SECURE_SETTINGS the callback gets AOSP's error; storing the choice is not built.
    fn r#setEnabledProviders(
        &self,
        _primary_providers: Option<&[Option<String>]>,
        _providers: Option<&[Option<String>]>,
        _user_id: i32,
        callback: Option<&Strong<dyn ISetEnabledProvidersCallback>>,
    ) -> binder::Result<()> {
        const METHOD: &str = "setEnabledProviders";
        if self
            .permissions
            .check(ThreadState::get_calling_uid(), Some(WRITE_SECURE_SETTINGS))
        {
            return unimplemented(METHOD);
        }
        atl_diag::answered(
            INTERFACE,
            "setEnabledProviders (WRITE_SECURE_SETTINGS denied)",
        );
        let _ = non_null(METHOD, callback)?.onError(
            Some("permission_denied"),
            Some("Caller is missing WRITE_SECURE_SETTINGS permission"),
        );
        Ok(())
    }

    fn r#registerCredentialDescription(
        &self,
        _request: Option<&RegisterCredentialDescriptionRequest>,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        description_api_off("registerCredentialDescription")
    }

    fn r#unregisterCredentialDescription(
        &self,
        _request: Option<&UnregisterCredentialDescriptionRequest>,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        description_api_off("unregisterCredentialDescription")
    }

    /// The caller's own component only; no provider is enabled.
    fn r#isEnabledCredentialProviderService(
        &self,
        component: Option<&ComponentName>,
        calling_package: Option<&str>,
    ) -> binder::Result<bool> {
        const METHOD: &str = "isEnabledCredentialProviderService";
        // componentName.flattenToString() in AOSP's first log line: a null name is an NPE
        let component = non_null(METHOD, component)?;
        self.enforce_calling_package(METHOD, ThreadState::get_calling_uid(), calling_package)?;
        if Some(component.package.as_str()) != calling_package {
            return Err(refused(
                METHOD,
                ExceptionCode::ILLEGAL_ARGUMENT,
                "provided component name does not match does not match requesting component"
                    .to_owned(),
            ));
        }
        atl_diag::answered(
            INTERFACE,
            "isEnabledCredentialProviderService (none enabled)",
        );
        Ok(false)
    }

    fn r#getCredentialProviderServices(
        &self,
        user_id: i32,
        _provider_filter: i32,
    ) -> binder::Result<Option<Vec<Option<CredentialProviderInfo>>>> {
        self.provider_services(
            "getCredentialProviderServices",
            ThreadState::get_calling_uid(),
            user_id,
        )
    }

    fn r#getCredentialProviderServicesForTesting(
        &self,
        _provider_filter: i32,
    ) -> binder::Result<Option<Vec<Option<CredentialProviderInfo>>>> {
        let uid = ThreadState::get_calling_uid();
        let own = i32::try_from(permission::user_id(uid)).unwrap_or_default();
        self.provider_services("getCredentialProviderServicesForTesting", uid, own)
    }

    /// DeviceConfig enable_credential_manager at its default.
    fn r#isServiceEnabled(&self) -> binder::Result<bool> {
        atl_diag::answered(INTERFACE, "isServiceEnabled");
        Ok(true)
    }
}

/// The `credential` binder, for `addService`.
pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnCredentialManager::new_binder(
        CredentialManagerService {
            packages,
            permissions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::{Packages, fixture};
    use atl_parcelables::codecs::android::credentials::GetCredentialRequest::CredentialOption;
    use std::collections::BTreeMap;

    fn service() -> (CredentialManagerService, u32) {
        let package = fixture::record("org.example.app");
        let uid = package.uid;
        let packages = Arc::new(PackageTable::new(Packages::new(
            vec![package],
            BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&packages.snapshot()));
        (
            CredentialManagerService {
                packages,
                permissions,
            },
            uid,
        )
    }

    #[test]
    fn caller_package_must_exist_and_match() {
        let (service, uid) = service();
        service
            .enforce_calling_package("test", uid, Some("org.example.app"))
            .expect("own package");
        let other = service
            .enforce_calling_package("test", uid + 1, Some("org.example.app"))
            .expect_err("another uid");
        assert_eq!(other.exception_code(), ExceptionCode::SECURITY);
    }

    #[test]
    fn allowed_providers_need_their_permission() {
        let (service, uid) = service();
        let mut request = GetCredentialRequest::default();
        service
            .validate_get("test", uid, &request)
            .expect("plain request");
        request.options = Some(vec![Some(CredentialOption {
            allowed_providers: Some(vec![ComponentName::default()]),
            ..Default::default()
        })]);
        let denied = service
            .validate_get("test", uid, &request)
            .expect_err("SET_ALLOWED_PROVIDERS is not held");
        assert_eq!(denied.exception_code(), ExceptionCode::SECURITY);
    }
}
