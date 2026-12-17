// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `lock_settings` service (Context "lock_settings": LockSettingsService) for a device with no lock-screen credential and no recoverable keys.
//! RecoveryController.getInstance and LockPatternUtils.getLockSettings look the binder up with ServiceManager.getService, so without it gms's KeySyncIntentOperation died on `ILockSettings.setServerParams` of a null.
//! [`credential_type`] / [`is_secure`] are the one no-credential fact every lock-screen question shares (auth, trust): setLockCredential is not built, so no user ever has a credential.
//! Built: LockSettingsStorage's key / value store (persisted, nothing credential-related lives in it); the credential questions that have a no-credential answer (type none, pin length unavailable, no stored pin length to refresh, no separate profile challenge,
//! no FEATURE_SECURE_LOCK_SCREEN: no ATL permission file declares it); RecoverableKeyStoreManager's calls that need no cert or key: its permission check (RECOVER_KEYSTORE, signature|privileged) first in every one.
//! No recoverable key exists (generateKey / importKey are not built), so: no snapshot is pending (ERROR_NO_SNAPSHOT_PENDING), the status map is empty, getKey is null, removeKey and closeSession find nothing.
//! The server params are never stored or logged: they only seed a snapshot, which only a credential change creates. The secret types an agent sets are kept per (user, uid), as AOSP's database does.
//! Not built, counted as unimplemented: initRecoveryServiceWithSigFile (XML signature + X.509 path validation: no dependency for it in the tree), generateKey / importKey (keystore2 + the recovery database), the credential, strong-auth,
//! escrow-token and remote-lockscreen calls (an unoverridden method answers UNKNOWN_TRANSACTION, counted).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use atl_aidl::aidl::com::android::internal::widget::ILockSettings::{
    BnLockSettings, ILockSettings,
};
use atl_parcelables::android::app::PendingIntent;
use atl_parcelables::android::security::keystore::recovery::KeyChainSnapshot;
use atl_parcelables::codecs::java::util::Map::Value as MapValue;
use atl_parcelables::java::util::Map;
use atl_services_types::permission;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, ThreadState,
};
use serde::{Deserialize, Serialize};

use crate::packages::Permissions;
use crate::state_file;

const INTERFACE: &str = "ILockSettings";
/// LockPatternUtils.CREDENTIAL_TYPE_NONE / PIN_LENGTH_UNAVAILABLE.
pub const CREDENTIAL_TYPE_NONE: i32 = -1;
const PIN_LENGTH_UNAVAILABLE: i32 = -1;
/// LockPatternUtils.USER_FRP / USER_REPAIR_MODE (LockSettingsStorage.isSpecialUserId).
const SPECIAL_USERS: [i32; 2] = [-9999, -9998];
/// LockSettingsService.PERMISSION.
const ACCESS_KEYGUARD_SECURE_STORAGE: &str = "android.permission.ACCESS_KEYGUARD_SECURE_STORAGE";
const RECOVER_KEYSTORE: &str = "android.permission.RECOVER_KEYSTORE";
/// RecoveryController.ERROR_NO_SNAPSHOT_PENDING.
const ERROR_NO_SNAPSHOT_PENDING: i32 = 21;
/// The persisted state: `<system dir>/lock_settings/state.json`.
const DIR: &str = "lock_settings";
const FILE: &str = "state.json";
const VERSION: u32 = 1;
const DIAG: &str = "lock_settings";

/// LockSettingsService.getCredentialTypeInternal: a user's credential type; no credential can be set, so every user has none.
pub fn credential_type(_user_id: i32) -> i32 {
    CREDENTIAL_TYPE_NONE
}

/// LockSettingsService.isUserSecure: a credential is set.
pub fn is_secure(user_id: i32) -> bool {
    credential_type(user_id) != CREDENTIAL_TYPE_NONE
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    /// LockSettingsStorage's `locksettings` table: `<user>/<key>` -> value.
    values: BTreeMap<String, String>,
    /// RecoverableKeyStoreDb's user secret types: `<user>/<uid>` -> types.
    secret_types: BTreeMap<String, Vec<i32>>,
}

struct LockSettingsService {
    permissions: Arc<Permissions>,
    stored: Mutex<Stored>,
    file: Option<PathBuf>,
}

impl Interface for LockSettingsService {}

fn thrown(method: &str, code: ExceptionCode, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(code, Some(message))
}

fn unimplemented<T>(method: &str, what: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method} ({what})"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

/// Objects.requireNonNull.
fn non_null<T>(method: &str, what: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| thrown(method, ExceptionCode::NULL_POINTER, what.to_owned()))
}

impl LockSettingsService {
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

    /// LockSettingsService.checkPasswordHavePermission / checkPasswordReadPermission / checkWritePermission: ACCESS_KEYGUARD_SECURE_STORAGE.
    fn enforce_storage(&self, method: &str, message: &str) -> binder::Result<()> {
        self.enforce(method, ACCESS_KEYGUARD_SECURE_STORAGE, message)
    }

    /// LockSettingsService.checkDatabaseReadPermission.
    fn check_read(&self, method: &str, key: &str, user_id: i32) -> binder::Result<()> {
        if self.holds(ACCESS_KEYGUARD_SECURE_STORAGE) {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            format!(
                "uid={} needs permission {ACCESS_KEYGUARD_SECURE_STORAGE} to read {key} for user {user_id}",
                ThreadState::get_calling_uid()
            ),
        ))
    }

    /// RecoverableKeyStoreManager.checkRecoverKeyStorePermission (the agent registration it ends with only feeds key cleanup: no key exists).
    fn check_recover(&self, method: &str) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        self.enforce(
            method,
            RECOVER_KEYSTORE,
            &format!("Caller {uid} doesn't have RecoverKeyStore permission."),
        )
    }

    fn stored(&self) -> std::sync::MutexGuard<'_, Stored> {
        self.stored.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the state after a change; a failed write is counted, the in-memory state stays.
    fn save(&self, stored: &Stored) {
        if let Some(file) = &self.file
            && state_file::save(file, VERSION, stored).is_err()
        {
            atl_diag::refused(INTERFACE, "save: state file not written");
        }
    }

    /// LockSettingsStorage.getString: a special user reads null, else the stored value.
    fn read(&self, key: &str, user_id: i32) -> Option<String> {
        if SPECIAL_USERS.contains(&user_id) {
            return None;
        }
        self.stored()
            .values
            .get(&format!("{user_id}/{key}"))
            .cloned()
    }

    /// LockSettingsStorage.setString: a special user is IllegalArgumentException, a null value deletes the row.
    fn write(
        &self,
        method: &str,
        key: Option<&str>,
        value: Option<String>,
        user_id: i32,
    ) -> binder::Result<()> {
        self.enforce_storage(method, "LockSettingsWrite")?;
        let key = non_null(method, "key", key)?;
        if SPECIAL_USERS.contains(&user_id) {
            return Err(thrown(
                method,
                ExceptionCode::ILLEGAL_ARGUMENT,
                format!("cannot store lock settings for special user: {user_id}"),
            ));
        }
        let mut stored = self.stored();
        let row = format!("{user_id}/{key}");
        match value {
            Some(v) => stored.values.insert(row, v),
            None => stored.values.remove(&row),
        };
        self.save(&stored);
        atl_diag::answered(INTERFACE, &format!("{method} (stored)"));
        Ok(())
    }

    fn agent(user_id: i32, uid: u32) -> String {
        format!("{user_id}/{uid}")
    }
}

impl ILockSettings for LockSettingsService {
    fn r#setBoolean(&self, key: Option<&str>, value: bool, user_id: i32) -> binder::Result<()> {
        self.write(
            "setBoolean",
            key,
            Some(if value { "1" } else { "0" }.to_owned()),
            user_id,
        )
    }

    fn r#setLong(&self, key: Option<&str>, value: i64, user_id: i32) -> binder::Result<()> {
        self.write("setLong", key, Some(value.to_string()), user_id)
    }

    fn r#setString(
        &self,
        key: Option<&str>,
        value: Option<&str>,
        user_id: i32,
    ) -> binder::Result<()> {
        self.write("setString", key, value.map(str::to_owned), user_id)
    }

    /// LockSettingsStorage.getBoolean: empty = the default, "1" / "true" = true.
    fn r#getBoolean(
        &self,
        key: Option<&str>,
        default_value: bool,
        user_id: i32,
    ) -> binder::Result<bool> {
        let key = key.unwrap_or_default();
        self.check_read("getBoolean", key, user_id)?;
        Ok(match self.read(key, user_id).filter(|v| !v.is_empty()) {
            Some(v) => v == "1" || v == "true",
            None => default_value,
        })
    }

    /// LockSettingsStorage.getLong: Long.parseLong of a stored value (NumberFormatException = IllegalArgumentException).
    fn r#getLong(
        &self,
        key: Option<&str>,
        default_value: i64,
        user_id: i32,
    ) -> binder::Result<i64> {
        let key = key.unwrap_or_default();
        self.check_read("getLong", key, user_id)?;
        match self.read(key, user_id).filter(|v| !v.is_empty()) {
            Some(v) => v.parse().map_err(|_| {
                thrown(
                    "getLong",
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    format!("For input string: \"{v}\""),
                )
            }),
            None => Ok(default_value),
        }
    }

    fn r#getString(
        &self,
        key: Option<&str>,
        default_value: Option<&str>,
        user_id: i32,
    ) -> binder::Result<Option<String>> {
        let key = key.unwrap_or_default();
        self.check_read("getString", key, user_id)?;
        if SPECIAL_USERS.contains(&user_id) {
            return Ok(None);
        }
        Ok(self
            .read(key, user_id)
            .or_else(|| default_value.map(str::to_owned)))
    }

    fn r#getCredentialType(&self, user_id: i32) -> binder::Result<i32> {
        self.enforce_storage("getCredentialType", "LockSettingsHave")?;
        Ok(credential_type(user_id))
    }

    /// No PasswordMetrics and a protector that stores no PIN length: PIN_LENGTH_UNAVAILABLE.
    fn r#getPinLength(&self, _user_id: i32) -> binder::Result<i32> {
        self.enforce_storage("getPinLength", "LockSettingsHave")?;
        Ok(PIN_LENGTH_UNAVAILABLE)
    }

    /// No PasswordMetrics (nobody verified a credential): AOSP logs and answers false.
    fn r#refreshStoredPinLength(&self, _user_id: i32) -> binder::Result<bool> {
        self.enforce_storage("refreshStoredPinLength", "LockSettingsHave")?;
        Ok(false)
    }

    /// The stored boolean, false unless set.
    fn r#getSeparateProfileChallengeEnabled(&self, user_id: i32) -> binder::Result<bool> {
        self.check_read(
            "getSeparateProfileChallengeEnabled",
            "lockscreen.profilechallenge",
            user_id,
        )?;
        Ok(self
            .read("lockscreen.profilechallenge", user_id)
            .is_some_and(|v| v == "1" || v == "true"))
    }

    /// `mHasSecureLockScreen` = hasSystemFeature(FEATURE_SECURE_LOCK_SCREEN): no ATL permission file declares it.
    fn r#hasSecureLockScreen(&self) -> binder::Result<bool> {
        atl_diag::answered(INTERFACE, "hasSecureLockScreen (no feature: false)");
        Ok(false)
    }

    fn r#initRecoveryServiceWithSigFile(
        &self,
        root_certificate_alias: Option<&str>,
        recovery_service_cert_file: Option<&[u8]>,
        recovery_service_sig_file: Option<&[u8]>,
    ) -> binder::Result<()> {
        self.check_recover("initRecoveryServiceWithSigFile")?;
        non_null(
            "initRecoveryServiceWithSigFile",
            "recoveryServiceCertFile is null",
            recovery_service_cert_file,
        )?;
        non_null(
            "initRecoveryServiceWithSigFile",
            "recoveryServiceSigFile is null",
            recovery_service_sig_file,
        )?;
        let _ = root_certificate_alias;
        unimplemented(
            "initRecoveryServiceWithSigFile",
            "signature and certificate path validation",
        )
    }

    /// RecoverableKeyStoreManager.getKeyChainSnapshot: no snapshot is ever created (that needs a credential and a key), so ERROR_NO_SNAPSHOT_PENDING.
    fn r#getKeyChainSnapshot(&self) -> binder::Result<Option<KeyChainSnapshot>> {
        self.check_recover("getKeyChainSnapshot")?;
        atl_diag::answered(INTERFACE, "getKeyChainSnapshot (no snapshot pending)");
        Err(Status::new_service_specific_error(
            ERROR_NO_SNAPSHOT_PENDING,
            None,
        ))
    }

    /// The listener AOSP keeps per uid fires when a snapshot is created: none ever is, so it is not kept.
    fn r#setSnapshotCreatedPendingIntent(
        &self,
        _intent: Option<&PendingIntent>,
    ) -> binder::Result<()> {
        self.check_recover("setSnapshotCreatedPendingIntent")?;
        atl_diag::answered(
            INTERFACE,
            "setSnapshotCreatedPendingIntent (no snapshot is ever created)",
        );
        Ok(())
    }

    /// The server params only matter to a snapshot: accepted, never stored or logged.
    fn r#setServerParams(&self, _server_params: Option<&[u8]>) -> binder::Result<()> {
        self.check_recover("setServerParams")?;
        atl_diag::answered(INTERFACE, "setServerParams (not kept: no snapshot)");
        Ok(())
    }

    /// No key exists, so the update finds no row (0 rows is not an error).
    fn r#setRecoveryStatus(&self, alias: Option<&str>, _status: i32) -> binder::Result<()> {
        self.check_recover("setRecoveryStatus")?;
        non_null("setRecoveryStatus", "alias is null", alias)?;
        atl_diag::answered(INTERFACE, "setRecoveryStatus (no key)");
        Ok(())
    }

    fn r#getRecoveryStatus(&self) -> binder::Result<Option<Map>> {
        self.check_recover("getRecoveryStatus")?;
        atl_diag::answered(INTERFACE, "getRecoveryStatus (no key: empty)");
        Ok(Some(Map {
            entries: Vec::<(MapValue, MapValue)>::new(),
        }))
    }

    /// RecoverableKeyStoreManager.setRecoverySecretTypes: the same types are a no-op, else stored for (calling user, uid).
    fn r#setRecoverySecretTypes(&self, secret_types: Option<&[i32]>) -> binder::Result<()> {
        self.check_recover("setRecoverySecretTypes")?;
        let types = non_null(
            "setRecoverySecretTypes",
            "secretTypes is null",
            secret_types,
        )?;
        let uid = ThreadState::get_calling_uid();
        let agent = Self::agent(i32::try_from(permission::user_id(uid)).unwrap_or(0), uid);
        let mut stored = self.stored();
        if stored
            .secret_types
            .get(&agent)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            != types
        {
            stored.secret_types.insert(agent, types.to_vec());
            self.save(&stored);
        }
        atl_diag::answered(INTERFACE, "setRecoverySecretTypes (stored)");
        Ok(())
    }

    fn r#getRecoverySecretTypes(&self) -> binder::Result<Option<Vec<i32>>> {
        self.check_recover("getRecoverySecretTypes")?;
        let uid = ThreadState::get_calling_uid();
        let agent = Self::agent(i32::try_from(permission::user_id(uid)).unwrap_or(0), uid);
        atl_diag::answered(INTERFACE, "getRecoverySecretTypes");
        Ok(Some(
            self.stored()
                .secret_types
                .get(&agent)
                .cloned()
                .unwrap_or_default(),
        ))
    }

    /// No session was started (startRecoverySessionWithCertPath is not built): nothing to destroy.
    fn r#closeSession(&self, session_id: Option<&str>) -> binder::Result<()> {
        self.check_recover("closeSession")?;
        non_null("closeSession", "invalid session", session_id)?;
        atl_diag::answered(INTERFACE, "closeSession (no session)");
        Ok(())
    }

    fn r#removeKey(&self, alias: Option<&str>) -> binder::Result<()> {
        self.check_recover("removeKey")?;
        non_null("removeKey", "alias is null", alias)?;
        atl_diag::answered(INTERFACE, "removeKey (no key)");
        Ok(())
    }

    /// The grant alias of a key that does not exist: null.
    fn r#getKey(&self, alias: Option<&str>) -> binder::Result<Option<String>> {
        self.check_recover("getKey")?;
        non_null("getKey", "alias is null", alias)?;
        atl_diag::answered(INTERFACE, "getKey (no key: null)");
        Ok(None)
    }
}

/// The service's binder, for `addService`; `system_dir` is atld's state dir (None: the state lives only in memory).
pub fn new_binder(permissions: Arc<Permissions>, system_dir: Option<PathBuf>) -> SpIBinder {
    let file = system_dir.map(|d| d.join(DIR).join(FILE));
    let stored = file
        .as_deref()
        .and_then(|f| state_file::load::<Stored>(f, VERSION, DIAG))
        .unwrap_or_default();
    BnLockSettings::new_binder(
        LockSettingsService {
            permissions,
            stored: Mutex::new(stored),
            file,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
