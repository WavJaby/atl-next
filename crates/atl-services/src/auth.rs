// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `auth` service (Context.AUTH_SERVICE): AOSP's AuthService (over BiometricService's PreAuthInfo) for a device with no biometric sensor and no lock-screen credential.
//! BiometricManager's SystemServiceRegistry fetcher uses getServiceOrThrow("auth"), so without it getSystemService(BiometricManager) is null: gms's SetupServices "Exception loading UI" NullPointerException in canAuthenticate.
//! Facts: no sensor is registered (a desktop has none, config_biometric_sensors empty), so AuthService finds no fingerprint or face service; the credential state is lock_settings::is_secure. The flag `mandatory_biometrics` is ENABLED in every pinned release config.
//! With no sensor and no enrolled credential, PreAuthInfo.getInternalStatus is BIOMETRIC_NO_HARDWARE for biometric alone (BiometricManager 12), CREDENTIAL_NOT_ENROLLED once DEVICE_CREDENTIAL is asked (11),
//! MANDATORY_BIOMETRIC_UNAVAILABLE_ERROR for exactly IDENTITY_CHECK (20); a credential makes the status OK. Without sensors BiometricService's sensor loops run empty.
//! Not built, counted as unimplemented: `authenticate` (PromptInfo is an opaque parcelable here), the keyguard callback and lockout / invalidation calls (internal-only, after their permission check), the credential-dialog strings (framework resources), getUiPackage.

use std::sync::Arc;

use atl_aidl::aidl::android::hardware::biometrics::AuthenticationStateListener::IAuthenticationStateListener;
use atl_aidl::aidl::android::hardware::biometrics::IAuthService::{
    BnAuthService, EnforcePermission, IAuthService,
};
use atl_aidl::aidl::android::hardware::biometrics::IBiometricEnabledOnKeyguardCallback::IBiometricEnabledOnKeyguardCallback;
use atl_aidl::aidl::android::hardware::biometrics::IInvalidationCallback::IInvalidationCallback;
use atl_aidl::aidl::android::hardware::biometrics::ITestSession::ITestSession;
use atl_aidl::aidl::android::hardware::biometrics::ITestSessionCallback::ITestSessionCallback;
use atl_parcelables::android::hardware::biometrics::SensorPropertiesInternal;
use atl_parcelables::java::lang::CharSequence;
use atl_services_types::permission;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::lock_settings;
use crate::packages::Permissions;

const INTERFACE: &str = "IAuthService";
const USE_BIOMETRIC: &str = "android.permission.USE_BIOMETRIC";
const USE_FINGERPRINT: &str = "android.permission.USE_FINGERPRINT";
const USE_BIOMETRIC_INTERNAL: &str = "android.permission.USE_BIOMETRIC_INTERNAL";
const SET_BIOMETRIC_DIALOG_ADVANCED: &str = "android.permission.SET_BIOMETRIC_DIALOG_ADVANCED";
/// BiometricManager.Authenticators.
const BIOMETRIC_STRONG: i32 = 0x000F;
const BIOMETRIC_WEAK: i32 = 0x00FF;
const BIOMETRIC_MIN_STRENGTH: i32 = 0x7FFF;
const DEVICE_CREDENTIAL: i32 = 1 << 15;
const IDENTITY_CHECK: i32 = 1 << 16;
/// BiometricManager's public codes (Utils.biometricConstantsToBiometricManager of the status).
const BIOMETRIC_SUCCESS: i32 = 0;
const ERROR_NONE_ENROLLED: i32 = 11;
const ERROR_NO_HARDWARE: i32 = 12;
const ERROR_IDENTITY_CHECK_NOT_ACTIVE: i32 = 20;
/// BiometricManager.BIOMETRIC_NO_AUTHENTICATION.
const NO_AUTHENTICATION: i64 = -1;

struct AuthService {
    permissions: Arc<Permissions>,
}

impl Interface for AuthService {}

fn thrown(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

fn unimplemented<T>(method: &str, what: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} ({what})"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

fn calling_user() -> i32 {
    i32::try_from(permission::user_id(ThreadState::get_calling_uid())).unwrap_or(0)
}

impl AuthService {
    fn holds(&self, permission: &str) -> bool {
        self.permissions
            .holds(ThreadState::get_calling_uid(), &[permission], false)
    }

    /// Context.enforceCallingOrSelfPermission: system_server itself never calls, so the caller's grant decides.
    fn enforce(&self, method: &str, permission: &str, message: &str) -> binder::Result<()> {
        if self.holds(permission) {
            return Ok(());
        }
        let uid = ThreadState::get_calling_uid();
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("{message}: Neither user {uid} nor current process has {permission}."),
        ))
    }

    /// AuthService.checkInternalPermission.
    fn check_internal(&self, method: &str) -> binder::Result<()> {
        self.enforce(
            method,
            USE_BIOMETRIC_INTERNAL,
            "Must have USE_BIOMETRIC_INTERNAL permission",
        )
    }

    /// AuthService.checkPermission: USE_FINGERPRINT, else USE_BIOMETRIC is enforced.
    fn check_permission(&self, method: &str) -> binder::Result<()> {
        if self.holds(USE_FINGERPRINT) {
            return Ok(());
        }
        self.enforce(method, USE_BIOMETRIC, "Must have USE_BIOMETRIC permission")
    }

    /// The check the userId-taking calls start with: another user's data needs the internal permission, the caller's own the public one.
    fn check_user(&self, method: &str, user_id: i32) -> binder::Result<()> {
        if user_id != calling_user() {
            self.check_internal(method)
        } else {
            self.check_permission(method)
        }
    }

    /// Utils.isValidAuthenticatorConfig (mandatory_biometrics enabled); IDENTITY_CHECK without a biometric strength needs SET_BIOMETRIC_DIALOG_ADVANCED. Invalid = BiometricService's SecurityException.
    fn validate(&self, method: &str, authenticators: i32) -> binder::Result<()> {
        let valid = if authenticators == 0 {
            true
        } else if authenticators & !(DEVICE_CREDENTIAL | BIOMETRIC_MIN_STRENGTH | IDENTITY_CHECK)
            != 0
        {
            false
        } else {
            let biometric = authenticators & BIOMETRIC_MIN_STRENGTH;
            if (biometric == 0 && authenticators & DEVICE_CREDENTIAL != 0)
                || biometric == BIOMETRIC_STRONG
                || biometric == BIOMETRIC_WEAK
            {
                true
            } else if authenticators & IDENTITY_CHECK != 0 {
                self.enforce(
                    method,
                    SET_BIOMETRIC_DIALOG_ADVANCED,
                    "Must have SET_BIOMETRIC_DIALOG_ADVANCED permission",
                )?;
                true
            } else {
                false
            }
        };
        if valid {
            Ok(())
        } else {
            Err(thrown(
                method,
                ExceptionCode::SECURITY,
                "Invalid authenticator configuration".to_owned(),
            ))
        }
    }

    /// PreAuthInfo.getCanAuthenticateResult with no sensor: BiometricManager's code for the status, and whether the credential is part of the answer (its modality).
    fn can_authenticate(user_id: i32, authenticators: i32) -> i32 {
        if authenticators & DEVICE_CREDENTIAL != 0 {
            return if lock_settings::is_secure(user_id) {
                BIOMETRIC_SUCCESS
            } else {
                ERROR_NONE_ENROLLED
            };
        }
        if authenticators & BIOMETRIC_WEAK != 0 || authenticators != IDENTITY_CHECK {
            return ERROR_NO_HARDWARE;
        }
        ERROR_IDENTITY_CHECK_NOT_ACTIVE
    }

    /// The text calls: no credential in the request means modality NONE and a null string; a credential asks for framework strings that are not built.
    fn text(
        &self,
        method: &str,
        user_id: i32,
        authenticators: i32,
    ) -> binder::Result<Option<CharSequence>> {
        self.check_user(method, user_id)?;
        self.validate(method, authenticators)?;
        if authenticators & DEVICE_CREDENTIAL != 0 {
            return unimplemented(method, "credential text needs framework strings");
        }
        atl_diag::answered(INTERFACE, &format!("{method} (no sensor: null)"));
        Ok(None)
    }
}

impl IAuthService for AuthService {
    /// @EnforcePermission (TEST_BIOMETRIC): root / system, or a caller whose grants hold it.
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
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!("Access denied, requires: {perms:?}"),
        ))
    }

    /// BiometricService.createTestSession: no sensor with that id.
    fn r#createTestSession(
        &self,
        _sensor_id: i32,
        _callback: Option<&Strong<dyn ITestSessionCallback>>,
        _op_package_name: Option<&str>,
    ) -> binder::Result<Option<Strong<dyn ITestSession>>> {
        atl_diag::answered(INTERFACE, "createTestSession (no sensor: null)");
        Ok(None)
    }

    /// BiometricService.getSensorProperties: one entry per sensor, none.
    fn r#getSensorProperties(
        &self,
        _op_package_name: Option<&str>,
    ) -> binder::Result<Option<Vec<Option<SensorPropertiesInternal>>>> {
        atl_diag::answered(INTERFACE, "getSensorProperties (no sensor: empty)");
        Ok(Some(Vec::new()))
    }

    fn r#getUiPackage(&self) -> binder::Result<Option<String>> {
        unimplemented("getUiPackage", "config_biometric_prompt_ui_package")
    }

    fn r#cancelAuthentication(
        &self,
        _token: Option<&SpIBinder>,
        _op_package_name: Option<&str>,
        _request_id: i64,
    ) -> binder::Result<()> {
        self.check_permission("cancelAuthentication")?;
        atl_diag::answered(
            INTERFACE,
            "cancelAuthentication (no sensor: nothing to cancel)",
        );
        Ok(())
    }

    /// AuthService.canAuthenticate: the permission of the user asked about, BiometricService's authenticator validation, then PreAuthInfo's status as BiometricManager's code.
    fn r#canAuthenticate(
        &self,
        _op_package_name: Option<&str>,
        user_id: i32,
        authenticators: i32,
    ) -> binder::Result<i32> {
        self.check_user("canAuthenticate", user_id)?;
        self.validate("canAuthenticate", authenticators)?;
        let code = Self::can_authenticate(user_id, authenticators);
        atl_diag::answered(INTERFACE, "canAuthenticate (no sensor)");
        Ok(code)
    }

    /// BiometricService.getLastAuthenticationTime: no secure user id (no gatekeeper) is BIOMETRIC_NO_AUTHENTICATION.
    fn r#getLastAuthenticationTime(
        &self,
        user_id: i32,
        _authenticators: i32,
    ) -> binder::Result<i64> {
        self.check_user("getLastAuthenticationTime", user_id)?;
        atl_diag::answered(
            INTERFACE,
            "getLastAuthenticationTime (no secure user id: -1)",
        );
        Ok(NO_AUTHENTICATION)
    }

    fn r#hasEnrolledBiometrics(
        &self,
        _user_id: i32,
        _op_package_name: Option<&str>,
    ) -> binder::Result<bool> {
        self.check_internal("hasEnrolledBiometrics")?;
        atl_diag::answered(INTERFACE, "hasEnrolledBiometrics (no sensor: false)");
        Ok(false)
    }

    fn r#registerEnabledOnKeyguardCallback(
        &self,
        _callback: Option<&Strong<dyn IBiometricEnabledOnKeyguardCallback>>,
    ) -> binder::Result<()> {
        self.check_internal("registerEnabledOnKeyguardCallback")?;
        unimplemented("registerEnabledOnKeyguardCallback", "keyguard callback")
    }

    /// AuthService: forwarded to the fingerprint and face services when published; neither is, so nothing to register.
    fn r#registerAuthenticationStateListener(
        &self,
        _listener: Option<&Strong<dyn IAuthenticationStateListener>>,
    ) -> binder::Result<()> {
        self.check_internal("registerAuthenticationStateListener")?;
        atl_diag::answered(
            INTERFACE,
            "registerAuthenticationStateListener (no fingerprint or face service)",
        );
        Ok(())
    }

    fn r#unregisterAuthenticationStateListener(
        &self,
        _listener: Option<&Strong<dyn IAuthenticationStateListener>>,
    ) -> binder::Result<()> {
        self.check_internal("unregisterAuthenticationStateListener")?;
        atl_diag::answered(
            INTERFACE,
            "unregisterAuthenticationStateListener (no fingerprint or face service)",
        );
        Ok(())
    }

    fn r#invalidateAuthenticatorIds(
        &self,
        _user_id: i32,
        _from_sensor_id: i32,
        _callback: Option<&Strong<dyn IInvalidationCallback>>,
    ) -> binder::Result<()> {
        self.check_internal("invalidateAuthenticatorIds")?;
        unimplemented("invalidateAuthenticatorIds", "invalidation tracker")
    }

    /// AuthService.getAuthenticatorIds: no permission for the caller's own user (Keystore asks from app processes); no sensor, no ids.
    fn r#getAuthenticatorIds(&self, user_id: i32) -> binder::Result<Option<Vec<i64>>> {
        if user_id != calling_user() {
            self.check_internal("getAuthenticatorIds")?;
        }
        atl_diag::answered(INTERFACE, "getAuthenticatorIds (no sensor: empty)");
        Ok(Some(Vec::new()))
    }

    fn r#resetLockoutTimeBound(
        &self,
        _token: Option<&SpIBinder>,
        _op_package_name: Option<&str>,
        _from_sensor_id: i32,
        _user_id: i32,
        _hardware_auth_token: Option<&[u8]>,
    ) -> binder::Result<()> {
        self.check_internal("resetLockoutTimeBound")?;
        unimplemented("resetLockoutTimeBound", "no sensor")
    }

    fn r#resetLockout(
        &self,
        _user_id: i32,
        _hardware_auth_token: Option<&[u8]>,
    ) -> binder::Result<()> {
        self.check_internal("resetLockout")?;
        unimplemented("resetLockout", "no sensor")
    }

    fn r#getButtonLabel(
        &self,
        user_id: i32,
        _op_package_name: Option<&str>,
        authenticators: i32,
    ) -> binder::Result<Option<CharSequence>> {
        self.text("getButtonLabel", user_id, authenticators)
    }

    fn r#getPromptMessage(
        &self,
        user_id: i32,
        _op_package_name: Option<&str>,
        authenticators: i32,
    ) -> binder::Result<Option<CharSequence>> {
        self.text("getPromptMessage", user_id, authenticators)
    }

    fn r#getSettingName(
        &self,
        user_id: i32,
        _op_package_name: Option<&str>,
        authenticators: i32,
    ) -> binder::Result<Option<CharSequence>> {
        self.text("getSettingName", user_id, authenticators)
    }
}

/// The service's binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnAuthService::new_binder(AuthService { permissions }, BinderFeatures::default()).as_binder()
}
