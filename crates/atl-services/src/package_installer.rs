// SPDX-License-Identifier: AGPL-3.0-or-later
//! IPackageInstaller, the binder IPackageManager.getPackageInstaller answers (PackageInstallerService; ApplicationPackageManager.getPackageInstaller wraps it in a PackageInstaller and NPEs on null).
//! A session is created, listed and abandoned as createSessionInternal does it, and lives in this process only (AOSP keeps install_sessions.xml across boots).
//! openSession answers the session binder (installer_session.rs), which writes, commits and installs.
//! Not carried: the app icon (getSessionInfo answers none).

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use atl_aidl::aidl::android::content::pm::IPackageInstaller::{
    BnPackageInstaller, EnforcePermission, IPackageInstaller,
};
use atl_aidl::aidl::android::content::pm::IPackageInstallerSession::IPackageInstallerSession;
use atl_aidl::mangled::_7_android_7_content_2_pm_25_IPackageInstallerCallback as IPackageInstallerCallback;
use atl_parcelables::android::content::IntentSender;
use atl_parcelables::android::content::pm::{
    PackageInstaller_SessionInfo, PackageInstaller_SessionParams, ParceledListSlice,
};
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, Status, Strong, ThreadState};

use crate::file_bridge::FileBridge;
use crate::install_source::{InstallSource, SHELL_PACKAGE};
use crate::installer_session::{FileChecksums, SessionEngine, SessionTable, install_thread};
use crate::packages::{PackageTable, Permissions};

/// The interface name counters use.
const INTERFACE: &str = "IPackageInstaller";

// PackageManager.INSTALL_* (PackageManager.java)
const INSTALL_REPLACE_EXISTING: i32 = 0x0000_0002;
const INSTALL_ALLOW_TEST: i32 = 0x0000_0004;
const INSTALL_INTERNAL: i32 = 0x0000_0010;
const INSTALL_FROM_ADB: i32 = 0x0000_0020;
const INSTALL_ALL_USERS: i32 = 0x0000_0040;
const INSTALL_GRANT_ALL_REQUESTED_PERMISSIONS: i32 = 0x0000_0100;
const INSTALL_INSTANT_APP: i32 = 0x0000_0800;
const INSTALL_VIRTUAL_PRELOAD: i32 = 0x0001_0000;
const INSTALL_APEX: i32 = 0x0002_0000;
const INSTALL_ENABLE_ROLLBACK: i32 = 0x0004_0000;
const INSTALL_DISABLE_VERIFICATION: i32 = 0x0008_0000;
const INSTALL_ALLOW_DOWNGRADE: i32 = 0x0010_0000;
const INSTALL_BYPASS_LOW_TARGET_SDK_BLOCK: i32 = 0x0100_0000;
pub const INSTALL_REQUEST_UPDATE_OWNERSHIP: i32 = 1 << 25;
const INSTALL_ARCHIVED: i32 = 1 << 27;
const INSTALL_UNARCHIVE_DRAFT: i32 = 1 << 29;
const INSTALL_UNARCHIVE: i32 = 1 << 30;
/// ADB_DEV_MODE (PackageInstallerService:194).
const ADB_DEV_MODE: i32 = INSTALL_FROM_ADB | INSTALL_ALLOW_TEST;
/// PackageManager.INSTALL_REASON_ROLLBACK.
const INSTALL_REASON_ROLLBACK: i32 = 5;
/// SessionParams.MODE_FULL_INSTALL / MODE_INHERIT_EXISTING.
const MODE_FULL_INSTALL: i32 = 1;
pub const MODE_INHERIT_EXISTING: i32 = 2;
/// SessionParams.PERMISSION_STATE_GRANTED.
const PERMISSION_STATE_GRANTED: i32 = 1;
/// MAX_ACTIVE_SESSIONS_WITH_PERMISSION / _NO_PERMISSION (:175-177), per installer uid.
const MAX_SESSIONS_WITH_PERMISSION: usize = 1024;
const MAX_SESSIONS_NO_PERMISSION: usize = 50;
/// PackageItemInfo.MAX_SAFE_LABEL_LENGTH.
const MAX_SAFE_LABEL_LENGTH: usize = 1000;
/// SessionParams.MAX_PACKAGE_NAME_LENGTH.
const MAX_PACKAGE_NAME_LENGTH: usize = 255;
const SHELL_UID: u32 = 2000;

/// PackageInstallerSession's state: who made it, for whom, with what, and what its opens left.
pub struct Session {
    pub installer_uid: u32,
    user: i32,
    /// mInstallSource: handed to the package at the commit
    pub source: InstallSource,
    attribution: Option<String>,
    pub params: PackageInstaller_SessionParams,
    created_millis: i64,
    /// the stage dir is made (the first open)
    pub prepared: bool,
    /// opens not yet closed
    pub active: u32,
    /// 0..=1, the client's share of the progress (computeProgressLocked: 0.8 x)
    pub progress: f32,
    pub bridges: Vec<FileBridge>,
    /// the commit's status receiver: Some = sealed and committed
    pub committed: Option<IntentSender>,
    /// setChecksums' arguments by staged file name, consumed by the commit (mChecksums)
    pub checksums: BTreeMap<String, FileChecksums>,
    /// mHasAppMetadataFile: the stage holds app.metadata
    pub has_app_metadata: bool,
}

/// A registerCallback registration.
struct Callback {
    uid: u32,
    user: i32,
    binder: Strong<dyn IPackageInstallerCallback>,
}

#[derive(Default)]
pub struct State {
    pub sessions: SessionTable,
    callbacks: Vec<Callback>,
}

/// The sessions, shared by the installer binder, the session binders and the install thread.
pub struct Sessions {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    state: Mutex<State>,
    /// set once the services hold the install path (before they serve)
    pub engine: OnceLock<SessionEngine>,
    /// committed session ids, to the install thread
    pub queue: mpsc::Sender<i32>,
}

struct PackageInstaller(Arc<Sessions>);

impl Interface for PackageInstaller {}

/// ComputerEngine.enforceCrossUserPermission with requireFullPermission: the caller's own user passes, as do system and root; another user needs INTERACT_ACROSS_USERS_FULL, which no app holds.
fn enforce_same_user(uid: u32, user: i32, what: &str) -> binder::Result<()> {
    if permission::is_system_or_root(uid)
        || i32::try_from(permission::user_id(uid)).is_ok_and(|u| u == user)
    {
        return Ok(());
    }
    Err(security(format!(
        "Permission Denial: {what} asks to run as user {user} but is calling from uid {uid}; this requires android.permission.INTERACT_ACROSS_USERS_FULL"
    )))
}

fn exception(code: ExceptionCode, message: String) -> Status {
    Status::new_exception_str(code, Some(message))
}

fn security(message: String) -> Status {
    exception(ExceptionCode::SECURITY, message)
}

fn illegal_argument(message: &str) -> Status {
    exception(ExceptionCode::ILLEGAL_ARGUMENT, message.to_owned())
}

/// PackageInstallerService.isValidPackageName: FrameworkParsingPackageUtils.validateName(name, requireSeparator = false, requireFilename = true), at most MAX_PACKAGE_NAME_LENGTH.
fn valid_package_name(name: &str) -> bool {
    let segment = |s: &str| {
        let mut chars = s.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    name.len() <= MAX_PACKAGE_NAME_LENGTH && name.split('.').all(segment)
}

/// TextUtils.trimToSize: at most `size` UTF-16 units, never half a surrogate pair.
fn trim_to_size(s: &str, size: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= size
        })
        .collect()
}

/// SessionParams.getLegacyGrantedRuntimePermissions: None under GRANT_ALL_REQUESTED_PERMISSIONS, else the names whose state is GRANTED.
fn granted_runtime_permissions(
    params: &PackageInstaller_SessionParams,
) -> Option<Vec<Option<String>>> {
    if params.install_flags & INSTALL_GRANT_ALL_REQUESTED_PERMISSIONS != 0 {
        return None;
    }
    Some(
        params
            .permission_states
            .iter()
            .flatten()
            .filter(|(_, state)| *state == PERMISSION_STATE_GRANTED)
            .map(|(name, _)| Some(name.clone()))
            .collect(),
    )
}

/// PackageInstallerSession.generateInfoForCaller: the originating / referrer Uris are scrubbed for an app that is not the installer.
fn session_info(id: i32, s: &Session, caller: u32) -> PackageInstaller_SessionInfo {
    let p = &s.params;
    let scrub = !(caller < permission::FIRST_APPLICATION_UID || caller == s.installer_uid);
    PackageInstaller_SessionInfo {
        session_id: id,
        user_id: s.user,
        installer_package_name: s.source.installer.clone(),
        installer_attribution_tag: s.attribution.clone(),
        mode: p.mode,
        install_reason: p.install_reason,
        install_scenario: p.install_scenario,
        size_bytes: p.size_bytes,
        app_package_name: p.app_package_name.clone(),
        app_label: p.app_label.clone(),
        install_location: p.install_location,
        originating_uri: p.originating_uri.clone().filter(|_| !scrub),
        originating_uid: p.originating_uid,
        referrer_uri: p.referrer_uri.clone().filter(|_| !scrub),
        granted_runtime_permissions: granted_runtime_permissions(p),
        whitelisted_restricted_permissions: p.whitelisted_restricted_permissions.clone(),
        auto_revoke_permissions_mode: p.auto_revoke_permissions_mode,
        install_flags: p.install_flags,
        is_multi_package: p.is_multi_package,
        is_staged: p.is_staged,
        parent_session_id: -1,
        child_session_ids: Some(Vec::new()),
        session_error_message: Some(String::new()),
        rollback_data_policy: p.rollback_data_policy,
        rollback_lifetime_millis: p.rollback_lifetime_millis,
        rollback_impact_level: p.rollback_impact_level,
        created_millis: s.created_millis,
        active: s.active > 0,
        sealed: s.committed.is_some(),
        is_committed: s.committed.is_some(),
        progress: s.progress * 0.8,
        require_user_action: p.require_user_action,
        installer_uid: i32::try_from(s.installer_uid).unwrap_or(-1),
        package_source: p.package_source,
        application_enabled_setting_persistent: p.application_enabled_setting_persistent,
        is_auto_installing_dependencies_enabled: p.is_auto_install_dependencies_enabled,
        ..Default::default()
    }
}

/// allocateSessionIdLocked: a random positive id not in use, above `reserved`.
fn new_id(sessions: &SessionTable, reserved: i32) -> i32 {
    loop {
        let random = RandomState::new().build_hasher().finish() % (i32::MAX as u64 - 1);
        let id = i32::try_from(random).map_or(1, |r| r + 1);
        if id > reserved && !sessions.contains_key(&id) {
            return id;
        }
    }
}

impl Sessions {
    /// No session, no engine; opens no binder, so unit tests build one too.
    pub fn empty(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        queue: mpsc::Sender<i32>,
    ) -> Self {
        Self {
            packages,
            permissions,
            state: Mutex::default(),
            engine: OnceLock::new(),
            queue,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// checkCallingOrSelfPermission: system and root hold everything.
    pub fn permitted(&self, uid: u32, permission: &str) -> bool {
        permission::is_system_or_root(uid) || self.permissions.granted(uid, permission)
    }

    /// AppOpsManager.checkPackage: the package is the caller's.
    pub fn check_package(&self, uid: u32, package: Option<&str>) -> binder::Result<()> {
        let packages = self.packages.snapshot();
        let owned = package
            .is_some_and(|p| packages.visible(uid, p).is_some() && packages.is_same_app(p, uid));
        if owned {
            return Ok(());
        }
        Err(security(format!(
            "Package {} does not belong to {uid}",
            package.unwrap_or("null")
        )))
    }

    /// shouldFilterSession: the installer, system and root see a session; another uid only one for a package it can query.
    fn sees(&self, uid: u32, session: &Session) -> bool {
        uid == session.installer_uid
            || permission::is_system_or_root(uid)
            || session
                .params
                .app_package_name
                .as_deref()
                .is_none_or(|p| self.packages.snapshot().visible(uid, p).is_some())
    }

    /// The sessions `filter` passes, as `caller` reads them.
    fn list(&self, caller: u32, filter: impl Fn(&Session) -> bool) -> Option<ParceledListSlice> {
        Some(ParceledListSlice::new(
            self.state()
                .sessions
                .iter()
                .filter(|(_, s)| filter(s))
                .map(|(id, s)| session_info(*id, s, caller))
                .collect::<Vec<_>>(),
        ))
    }

    /// createSession:655 and createSessionInternal up to the new session: the checks in AOSP's order, the params and the install source as AOSP stores them.
    fn admit(
        &self,
        uid: u32,
        mut params: PackageInstaller_SessionParams,
        installer: Option<&str>,
        user: i32,
    ) -> binder::Result<(PackageInstaller_SessionParams, InstallSource)> {
        if params.data_loader_params.is_some()
            && !self.permitted(uid, "android.permission.USE_INSTALLER_V2")
        {
            return Err(security(
                "You need the com.android.permission.USE_INSTALLER_V2 permission to use a data loader"
                    .to_owned(),
            ));
        }
        params.install_flags &= !INSTALL_UNARCHIVE_DRAFT;
        enforce_same_user(uid, user, "createSession")?;
        if params.install_reason == INSTALL_REASON_ROLLBACK
            && !self.permitted(uid, "android.permission.MANAGE_ROLLBACKS")
            && !self.permitted(uid, "android.permission.TEST_MANAGE_ROLLBACKS")
        {
            return Err(security(
                "INSTALL_REASON_ROLLBACK requires the MANAGE_ROLLBACKS permission or the TEST_MANAGE_ROLLBACKS permission"
                    .to_owned(),
            ));
        }
        params.app_package_name = params.app_package_name.filter(|n| valid_package_name(n));
        params.app_label = params
            .app_label
            .map(|l| trim_to_size(&l, MAX_SAFE_LABEL_LENGTH));
        params.installer_package_name = params
            .installer_package_name
            .filter(|n| valid_package_name(n));
        let mut installer = installer
            .filter(|n| valid_package_name(n))
            .map(str::to_owned);
        let mut requested = params
            .installer_package_name
            .clone()
            .or_else(|| installer.clone());
        let root_or_shell = uid == 0 || uid == SHELL_UID;
        if root_or_shell {
            // adb may name another installer, never another initiating package
            installer = Some(SHELL_PACKAGE.to_owned());
            params.install_flags |= INSTALL_FROM_ADB;
        } else {
            if uid != permission::SYSTEM_UID {
                self.check_package(uid, installer.as_deref())?;
            }
            if requested != installer && !self.permitted(uid, "android.permission.INSTALL_PACKAGES")
            {
                self.check_package(uid, requested.as_deref())?;
            }
            // VIRTUAL_PRELOAD is the package verifier's, and there is none
            params.install_flags &= !(INSTALL_FROM_ADB
                | INSTALL_ALL_USERS
                | INSTALL_ARCHIVED
                | INSTALL_VIRTUAL_PRELOAD);
            params.install_flags |= INSTALL_REPLACE_EXISTING;
            if !self.permitted(uid, "android.permission.INSTALL_TEST_ONLY_PACKAGE") {
                params.install_flags &= !INSTALL_ALLOW_TEST;
            }
            params.development_install_flags = 0;
        }
        if permission::is_system_or_root(uid) {
            params.install_flags |= INSTALL_ALLOW_DOWNGRADE;
        } else {
            params.install_flags &= !INSTALL_ALLOW_DOWNGRADE;
        }
        if params.install_flags & ADB_DEV_MODE != ADB_DEV_MODE {
            params.install_flags &= !INSTALL_DISABLE_VERIFICATION;
        }
        self.check_rollback(uid, &params)?;
        if params.install_flags & INSTALL_APEX != 0 {
            if !self.permitted(uid, "android.permission.INSTALL_PACKAGE_UPDATES")
                && !self.permitted(uid, "android.permission.INSTALL_PACKAGES")
            {
                return Err(security("Not allowed to perform APEX updates".to_owned()));
            }
            return Err(illegal_argument(
                "This device doesn't support the installation of APEX files",
            ));
        }
        if params.is_staged && !self.permitted(uid, "android.permission.INSTALL_PACKAGES") {
            return Err(security(format!(
                "uid {uid} does not have android.permission.INSTALL_PACKAGES"
            )));
        }
        let privileged_caller = permission::is_system_or_root(uid) || uid == SHELL_UID;
        if !privileged_caller {
            params.install_flags &= !INSTALL_BYPASS_LOW_TARGET_SDK_BLOCK;
        }
        params.install_flags &= !INSTALL_UNARCHIVE;
        if params.install_flags & INSTALL_INSTANT_APP != 0
            && !privileged_caller
            && !self.packages.snapshot().uid_system(uid)
        {
            return Err(security(
                "Only system apps could use the PackageManager.INSTALL_INSTANT_APP flag."
                    .to_owned(),
            ));
        }
        // no staged-install allowlist exists
        if params.is_staged && !privileged_caller {
            return Err(security(
                "Installer not allowed to commit staged install".to_owned(),
            ));
        }
        if !params.is_multi_package {
            self.check_grants(uid, &params)?;
            if !matches!(params.mode, MODE_FULL_INSTALL | MODE_INHERIT_EXISTING) {
                return Err(illegal_argument(&format!(
                    "Invalid install mode: {}",
                    params.mode
                )));
            }
            // resolveInstallVolume: internal storage is the only volume, its uuid null
            params.install_flags |= INSTALL_INTERNAL;
            params.volume_uuid = None;
        }
        if requested
            .as_deref()
            .is_some_and(|p| self.packages.snapshot().visible(uid, p).is_none())
        {
            requested = None;
        }
        if !root_or_shell {
            params.force_queryable_override = false;
        }
        if !self.permitted(uid, "android.permission.ENFORCE_UPDATE_OWNERSHIP") {
            params.install_flags &= !INSTALL_REQUEST_UPDATE_OWNERSHIP;
        }
        // a shared uid: an arbitrary representative
        let originating = u32::try_from(params.originating_uid)
            .ok()
            .filter(|o| *o != uid)
            .and_then(|o| {
                let packages = self.packages.snapshot();
                let names = packages.packages_for_uid(uid, o)?;
                names.first().map(|n| (*n).to_owned())
            });
        let source = InstallSource {
            initiating: installer,
            originating,
            update_owner: requested.clone(),
            installer: requested,
            package_source: params.package_source,
            ..InstallSource::default()
        };
        Ok((params, source))
    }

    /// The rollback lifetime and impact level checks (createSessionInternal).
    fn check_rollback(
        &self,
        uid: u32,
        params: &PackageInstaller_SessionParams,
    ) -> binder::Result<()> {
        let enabled = params.install_flags & INSTALL_ENABLE_ROLLBACK != 0;
        let manage = |what: &str| {
            if self.permitted(uid, "android.permission.MANAGE_ROLLBACKS") {
                return Ok(());
            }
            Err(security(format!(
                "Setting {what} requires the MANAGE_ROLLBACKS permission"
            )))
        };
        if params.rollback_lifetime_millis < 0 {
            return Err(illegal_argument(
                "rollbackLifetimeMillis can't be negative.",
            ));
        }
        if params.rollback_lifetime_millis > 0 {
            if !enabled {
                return Err(illegal_argument(
                    "Can't set rollbackLifetimeMillis when rollback is not enabled",
                ));
            }
            manage("rollback lifetime")?;
        }
        // ROLLBACK_USER_IMPACT_HIGH 1, ONLY_MANUAL 2
        match params.rollback_impact_level {
            1 | 2 if !enabled => Err(illegal_argument(
                "Can't set rollbackImpactLevel when rollback is not enabled",
            )),
            1 | 2 => manage("rollbackImpactLevel"),
            level if level < 0 => Err(illegal_argument("rollbackImpactLevel can't be negative.")),
            _ => Ok(()),
        }
    }

    /// Who may ask for runtime grants at install.
    fn check_grants(
        &self,
        uid: u32,
        params: &PackageInstaller_SessionParams,
    ) -> binder::Result<()> {
        let may = self.permitted(uid, "android.permission.INSTALL_GRANT_RUNTIME_PERMISSIONS");
        if params.install_flags & INSTALL_GRANT_ALL_REQUESTED_PERMISSIONS != 0 && !may {
            return Err(security(
                "You need the android.permission.INSTALL_GRANT_RUNTIME_PERMISSIONS permission to use the PackageManager.INSTALL_GRANT_ALL_REQUESTED_PERMISSIONS flag"
                    .to_owned(),
            ));
        }
        // INSTALLER_CHANGEABLE_APP_OP_PERMISSIONS
        let other = params
            .permission_states
            .iter()
            .flatten()
            .any(|(name, _)| name != "android.permission.USE_FULL_SCREEN_INTENT");
        if other && !may {
            return Err(security(
                "You need the android.permission.INSTALL_GRANT_RUNTIME_PERMISSIONS permission to grant runtime permissions for a session"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// The client's progress, told to the callbacks as it grows.
    pub fn progress(&self, id: i32, to: impl Fn(f32) -> f32) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let mut state = self.state();
        let Some(mut session) = state.sessions.remove(&id) else {
            return Err(security(format!("Caller has no access to session {id}")));
        };
        let owner = uid == 0 || uid == session.installer_uid;
        if owner {
            let now = to(session.progress).clamp(0.0, 1.0);
            let grew = now - session.progress >= 0.01 || session.progress == 0.0;
            session.progress = now;
            if grew {
                self.notify(&mut state, &session, |c| {
                    c.r#onSessionProgressChanged(id, now * 0.8)
                });
            }
        }
        state.sessions.insert(id, session);
        if owner {
            return Ok(());
        }
        Err(security(format!("Caller has no access to session {id}")))
    }

    /// abandonSession / Session.abandon: the installer or root (the session binder: system too); gone, the callbacks hear it failed. A committed one installs on.
    pub fn abandon(&self, id: i32, uid: u32, system_too: bool) -> binder::Result<()> {
        let mut state = self.state();
        match state.sessions.remove(&id) {
            Some(session)
                if uid == 0
                    || uid == session.installer_uid
                    || (system_too && uid == permission::SYSTEM_UID) =>
            {
                if session.committed.is_some() {
                    atl_diag::answered(INTERFACE, "abandon of a committed session ignored");
                    state.sessions.insert(id, session);
                    return Ok(());
                }
                self.destroy(id, &session);
                self.notify(&mut state, &session, |c| c.r#onSessionFinished(id, false));
                atl_diag::answered(INTERFACE, "abandonSession");
                Ok(())
            }
            other => {
                state.sessions.extend(other.map(|s| (id, s)));
                Err(security(format!("Caller has no access to session {id}")))
            }
        }
    }

    /// Tells the callbacks of `session`'s user that may see it (PackageInstallerService.Callbacks); a dead one is dropped.
    pub fn notify(
        &self,
        state: &mut State,
        session: &Session,
        event: impl Fn(&Strong<dyn IPackageInstallerCallback>) -> binder::Result<()>,
    ) {
        state.callbacks.retain(|c| {
            c.user != session.user || !self.sees(c.uid, session) || event(&c.binder).is_ok()
        });
    }
}

#[allow(non_snake_case, reason = "AOSP's AIDL method names")]
impl IPackageInstaller for PackageInstaller {
    /// @EnforcePermission: every permission the interface enforces (INSTALL_PACKAGES, TEST_INSTALL_PERMISSION, ...) is signature or privileged, held by no app here: root and system pass.
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        if permission::is_system_or_root(ThreadState::get_calling_uid()) {
            return Ok(());
        }
        Err(security(format!("{method}: caller lacks {permission:?}")))
    }

    fn r#createSession(
        &self,
        params: Option<&PackageInstaller_SessionParams>,
        installer: Option<&str>,
        attribution: Option<&str>,
        user: i32,
    ) -> binder::Result<i32> {
        let uid = ThreadState::get_calling_uid();
        let Some(params) = params else {
            return Err(exception(
                ExceptionCode::NULL_POINTER,
                "params is null".to_owned(),
            ));
        };
        let (params, source) = self.0.admit(uid, params.clone(), installer, user)?;
        let max = if self.0.permitted(uid, "android.permission.INSTALL_PACKAGES") {
            MAX_SESSIONS_WITH_PERMISSION
        } else {
            MAX_SESSIONS_NO_PERMISSION
        };
        let session = Session {
            installer_uid: uid,
            user,
            source,
            attribution: attribution.map(str::to_owned),
            params,
            created_millis: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
            prepared: false,
            active: 0,
            progress: 0.0,
            bridges: Vec::new(),
            committed: None,
            checksums: BTreeMap::new(),
            has_app_metadata: false,
        };
        let mut state = self.0.state();
        if state
            .sessions
            .values()
            .filter(|s| s.installer_uid == uid)
            .count()
            >= max
        {
            return Err(exception(
                ExceptionCode::ILLEGAL_STATE,
                format!("Too many active sessions for UID {uid}"),
            ));
        }
        let id = new_id(
            &state.sessions,
            self.0.engine.get().map_or(0, |e| e.reserved),
        );
        self.0
            .notify(&mut state, &session, |c| c.r#onSessionCreated(id));
        state.sessions.insert(id, session);
        atl_diag::answered(INTERFACE, "createSession");
        Ok(id)
    }

    /// abandonSession:1170.
    fn r#abandonSession(&self, session_id: i32) -> binder::Result<()> {
        self.0
            .abandon(session_id, ThreadState::get_calling_uid(), false)
    }
    /// openSession: the session binder over a prepared stage dir.
    fn r#openSession(
        &self,
        session_id: i32,
    ) -> binder::Result<Option<Strong<dyn IPackageInstallerSession>>> {
        let session = self.0.open(session_id)?;
        atl_diag::answered(INTERFACE, "openSession");
        Ok(Some(session))
    }
    /// getSessionInfo:1324: null for an id with no session, or one the caller may not see.
    fn r#getSessionInfo(
        &self,
        session_id: i32,
    ) -> binder::Result<Option<PackageInstaller_SessionInfo>> {
        let uid = ThreadState::get_calling_uid();
        atl_diag::answered(INTERFACE, "getSessionInfo");
        Ok(self
            .0
            .state()
            .sessions
            .get(&session_id)
            .filter(|s| self.0.sees(uid, s))
            .map(|s| session_info(session_id, s, uid)))
    }

    /// getStagedSessions:1337.
    fn r#getStagedSessions(&self) -> binder::Result<Option<ParceledListSlice>> {
        let uid = ThreadState::get_calling_uid();
        atl_diag::answered(INTERFACE, "getStagedSessions");
        Ok(self
            .0
            .list(uid, |s| s.params.is_staged && self.0.sees(uid, s)))
    }

    /// getAllSessions:1354: the cross-user check, then the user's sessions the caller may see.
    fn r#getAllSessions(&self, user: i32) -> binder::Result<Option<ParceledListSlice>> {
        let uid = ThreadState::get_calling_uid();
        enforce_same_user(uid, user, "getAllSessions")?;
        atl_diag::answered(INTERFACE, "getAllSessions");
        Ok(self.0.list(uid, |s| s.user == user && self.0.sees(uid, s)))
    }

    /// getMySessions:1374: the cross-user check, AppOpsManager.checkPackage (system and root pass), then the caller's own sessions of that installer.
    fn r#getMySessions(
        &self,
        installer: Option<&str>,
        user: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let uid = ThreadState::get_calling_uid();
        enforce_same_user(uid, user, "getMySessions")?;
        if !permission::is_system_or_root(uid) {
            self.0.check_package(uid, installer)?;
        }
        atl_diag::answered(INTERFACE, "getMySessions");
        Ok(self.0.list(uid, |s| {
            s.source.installer.as_deref() == installer
                && s.user == user
                && (uid == 0 || uid == s.installer_uid)
        }))
    }

    /// registerCallback:1640: the cross-user check, then the callback hears that user's sessions created and finished.
    fn r#registerCallback(
        &self,
        callback: Option<&Strong<dyn IPackageInstallerCallback>>,
        user: i32,
    ) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        enforce_same_user(uid, user, "registerCallback")?;
        if let Some(callback) = callback {
            self.0.state().callbacks.push(Callback {
                uid,
                user,
                binder: callback.clone(),
            });
        }
        atl_diag::answered(INTERFACE, "registerCallback");
        Ok(())
    }

    /// unregisterCallback:1655.
    fn r#unregisterCallback(
        &self,
        callback: Option<&Strong<dyn IPackageInstallerCallback>>,
    ) -> binder::Result<()> {
        if let Some(callback) = callback {
            let gone = callback.as_binder();
            self.0
                .state()
                .callbacks
                .retain(|c| c.binder.as_binder() != gone);
        }
        atl_diag::answered(INTERFACE, "unregisterCallback");
        Ok(())
    }
}

/// The installer binder for `packages`; one per PackageManager, as AOSP's one mInstallerService.
/// The sessions and the binder over them; the install thread starts here and waits for the first commit.
pub(crate) fn new(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
) -> (Arc<Sessions>, Strong<dyn IPackageInstaller>) {
    let (queue, commits) = mpsc::channel();
    let sessions = Arc::new(Sessions::empty(packages, permissions, queue));
    // no thread: the commits are refused ("install thread gone"), the rest of the services run
    if let Err(e) = install_thread(Arc::clone(&sessions), commits) {
        crate::activity::log(format_args!("package install thread: {e}"));
    }
    let binder = BnPackageInstaller::new_binder(
        PackageInstaller(Arc::clone(&sessions)),
        BinderFeatures::default(),
    );
    (sessions, binder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_as_validate_name() {
        for ok in ["android", "com.fingersoft.hcr2", "a.b_1"] {
            assert!(valid_package_name(ok), "{ok}");
        }
        for bad in ["", "a..b", "1a.b", "a.1b", "a/b", "a.b."] {
            assert!(!valid_package_name(bad), "{bad}");
        }
        // 127 "a." and a last "a" = 255 units pass, one segment more does not
        assert!(valid_package_name(&format!("{}a", "a.".repeat(127))));
        assert!(!valid_package_name(&format!("{}a", "a.".repeat(128))));
    }

    #[test]
    fn labels_trim_by_utf16_units() {
        assert_eq!(trim_to_size("abc", 2), "ab");
        // U+1F600 is two units: it does not fit into the one left
        assert_eq!(trim_to_size("a\u{1F600}", 2), "a");
    }
}
