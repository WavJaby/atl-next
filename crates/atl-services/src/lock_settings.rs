// SPDX-License-Identifier: MIT
//! The `lock_settings` service (LockSettingsService) for a device with no lock-screen credential: the one fact every lock-screen question shares, [`credential_type`].

/// LockPatternUtils.CREDENTIAL_TYPE_NONE.
pub const CREDENTIAL_TYPE_NONE: i32 = -1;

/// LockSettingsService.getCredentialTypeInternal: a user's credential type. No credential can be set (setLockCredential is not built), so every user has none.
pub fn credential_type(_user_id: i32) -> i32 {
    CREDENTIAL_TYPE_NONE
}

/// LockSettingsService.isUserSecure: a credential is set.
pub fn is_secure(user_id: i32) -> bool {
    credential_type(user_id) != CREDENTIAL_TYPE_NONE
}
