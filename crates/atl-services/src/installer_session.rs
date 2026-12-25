// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/pm/PackageInstallerSession.java.
//! IPackageInstallerSession (frameworks/base services/core/java/com/android/server/pm/PackageInstallerSession.java): the stage dir a store writes its APKs into, the writes (file_bridge.rs) and the
//! commit. A session's stage dir is `<stages>/vmdl<id>.tmp`, /data/app's host dir: atld's Install runs the installer over it where it lies and Commit renames it into place (the one install path,
//! install.rs). Commits run one at a time on the install thread (PackageInstallerService.mInstallThread).
//! setChecksums' digests are staged beside their APK at commit (maybeStageDigestsLocked: `<apk>.digests` + `.signature`); a PKCS#7 signature is stored unverified (no PKCS#7 verifier).
//! openWriteAppMetadata writes `app.metadata` into the stage, size-checked at commit.
//! MODE_INHERIT_EXISTING: the commit asks atld to link the installed package's unreplaced files into the stage (control Inherit), so the parse sees the whole package; removeSplit writes AOSP's marker file.
//! No user confirmation exists: a session of an installer without INSTALL_PACKAGES fails with INSTALL_FAILED_ABORTED. Not modelled: multi-package and staged sessions, transfer,
//! preapproval, data loaders, getAppMetadataFd / removeAppMetadata, requestChecksums; abandon after commit does nothing (the install runs to its result).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, Permissions as FilePermissions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use atl_aidl::aidl::android::content::pm::DataLoaderParamsParcel::DataLoaderParamsParcel;
use atl_aidl::aidl::android::content::pm::DataLoaderType::DataLoaderType;
use atl_aidl::aidl::android::content::pm::IPackageInstallerSession::{
    BnPackageInstallerSession, EnforcePermission, IPackageInstallerSession,
};
use atl_broker::control::StagedName;
use atl_parcelables::android::content::pm::Checksum;
use atl_parcelables::android::content::{Intent, IntentSender};
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::os::Bundle::Value;
use binder::{
    BinderFeatures, ExceptionCode, Interface, ParcelFileDescriptor, Status, Strong, ThreadState,
};

use crate::activity::{ActivityManager, log};
use crate::file_bridge::FileBridge;
use crate::install::{Failure, Installer, Request};
use crate::install_source::InstallSource;
use crate::install_status;
use crate::package_installer::{
    INSTALL_REQUEST_UPDATE_OWNERSHIP, MODE_INHERIT_EXISTING, Session, Sessions,
};
use crate::package_monitor::PackageMonitors;

/// DEFAULT_FILE_ACCESS_MODE: the installer reads the staged files.
const FILE_MODE: u32 = 0o644;
const INSTALL_PACKAGES: &str = "android.permission.INSTALL_PACKAGES";
/// The AIDL annotations name USE_INSTALLER_V2 by its Manifest constant.
const USE_INSTALLER_V2: &str = "com.android.permission.USE_INSTALLER_V2";
/// PackageManagerService.APP_METADATA_FILE_NAME.
const APP_METADATA: &str = "app.metadata";
const APP_METADATA_FILE_MODE: u32 = 0o640;
/// DEFAULT_APP_METADATA_BYTE_SIZE_LIMIT.
const APP_METADATA_SIZE_LIMIT: u64 = 32_000;
/// Checksum.MAX_CHECKSUM_SIZE_BYTES.
const MAX_CHECKSUM_SIZE: usize = 64;
/// ApkChecksums.MAX_SIGNATURE_SIZE_BYTES.
const MAX_SIGNATURE_SIZE: usize = 35 * 1024;

/// One file's setChecksums (PerFileChecksum): the checksums and their PKCS#7 signature.
#[derive(Debug, Clone)]
pub struct FileChecksums {
    checksums: Vec<Checksum>,
    signature: Option<Vec<u8>>,
}

/// A committed session as its install takes it.
struct Commit {
    uid: u32,
    mode: i32,
    multi_or_staged: bool,
    /// the appPackageName the session names
    package: Option<String>,
    source: InstallSource,
    /// INSTALL_REQUEST_UPDATE_OWNERSHIP
    requests_ownership: bool,
}

/// What a session's files and commit need of the running services.
pub struct SessionEngine {
    pub installer: Arc<Installer>,
    /// the publish's broadcasts and the status IntentSender
    pub activity: ActivityManager,
    pub monitors: Arc<PackageMonitors>,
    /// /data/app's host dir, writable by the services
    pub stages: PathBuf,
    /// session ids up to this one are atld's `--package` sessions: an app's session takes none of them
    pub reserved: i32,
}

impl SessionEngine {
    pub fn stage(&self, id: i32) -> PathBuf {
        self.stages.join(atl_broker::control::staging_name(
            u32::try_from(id).unwrap_or_default(),
        ))
    }
}

/// The install thread: one commit at a time, in commit order.
pub fn install_thread(sessions: Arc<Sessions>, commits: mpsc::Receiver<i32>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("package-install".into())
        .spawn(move || {
            for id in commits {
                sessions.finish(id);
            }
        })?;
    Ok(())
}

fn security(message: String) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

fn illegal(code: ExceptionCode, message: String) -> Status {
    Status::new_exception_str(code, Some(message))
}

/// An IOException as openWrite's callers get it (the Java client rethrows an IOException parcelled as IllegalStateException by ParcelableException; the message is what is read).
fn io_failed(e: &io::Error) -> Status {
    illegal(ExceptionCode::ILLEGAL_STATE, e.to_string())
}

/// FileUtils.isValidExtFilename.
fn valid_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// The staged files' names, sorted (getStageDirContentsLocked).
fn contents(stage: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(stage)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// sAddedApkFilter: the staged files the parse takes as APKs (the others stay beside them).
fn added_apk(name: &str) -> bool {
    ![
        ".removed",
        ".idsig",
        APP_METADATA,
        ".dm",
        ".digests",
        ".signature",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

/// atld's cluster parse sees `*.apk` alone, AOSP parses every added file whatever its name: a file without the suffix takes it (the install renames each to its split's name anyway). Returns the added
/// files' count.
fn suffix_apks(stage: &Path) -> io::Result<usize> {
    let names = contents(stage)?;
    let mut added = 0;
    for name in names.iter().filter(|n| added_apk(n)) {
        added += 1;
        if name.ends_with(".apk") {
            continue;
        }
        let to = format!("{name}.apk");
        if names.contains(&to) {
            return Err(io::Error::other(format!("two staged files named {to}")));
        }
        std::fs::rename(stage.join(name), stage.join(to))?;
    }
    Ok(added)
}

/// Checksum.writeToStream over the array (ApkChecksums.writeChecksums): big-endian int type, int length, the bytes.
fn serialize(checksums: &[Checksum]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in checksums {
        let value = c.value.as_deref().unwrap_or_default();
        out.extend(c.kind.to_be_bytes());
        out.extend(u32::try_from(value.len()).unwrap_or_default().to_be_bytes());
        out.extend(value);
    }
    out
}

fn write_stage_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    std::fs::write(path, bytes)?;
    std::fs::set_permissions(path, FilePermissions::from_mode(FILE_MODE))
}

/// The stage work of validateApkInstallLocked over the parsed files' commit names: maybeStageDigestsLocked per APK (a checksum is keyed by the name the installer staged), then the checks that
/// nothing it set is left over.
fn stage_extras(
    stage: &Path,
    names: &[StagedName],
    mut checksums: BTreeMap<String, FileChecksums>,
    has_app_metadata: bool,
) -> Result<(), Failure> {
    let failed = |message: String| Failure {
        code: "INSTALL_FAILED_SESSION_INVALID",
        message,
    };
    for name in names {
        let staged = name.staged.as_str();
        let of = checksums
            .remove(staged)
            .or_else(|| checksums.remove(staged.strip_suffix(".apk")?));
        let Some(of) = of else { continue };
        if of.checksums.is_empty() {
            continue;
        }
        let digests = format!("{}.digests", name.name.trim_end_matches(".apk"));
        write_stage_file(&stage.join(&digests), &serialize(&of.checksums))
            .and_then(|()| match of.signature.as_deref() {
                Some(signature) if !signature.is_empty() => {
                    write_stage_file(&stage.join(format!("{digests}.signature")), signature)
                }
                _ => Ok(()),
            })
            .map_err(|e| failed(format!("Failed to store digests: {e}")))?;
    }
    if has_app_metadata && !stage.join(APP_METADATA).is_file() {
        return Err(failed(format!(
            "App metadata file expected but not found in {}",
            stage.display()
        )));
    }
    if !checksums.is_empty() {
        let names: Vec<_> = checksums.into_keys().collect();
        return Err(failed(format!(
            "Invalid checksum name(s): {}",
            names.join(",")
        )));
    }
    Ok(())
}

/// Opens `name` of the stage for writing at `offset` (doWriteInternal: O_CREAT without O_TRUNC, mode 0644).
fn open_target(stage: &Path, name: &str, offset: i64) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(stage.join(name))?;
    let mode = if name == APP_METADATA {
        APP_METADATA_FILE_MODE
    } else {
        FILE_MODE
    };
    file.set_permissions(FilePermissions::from_mode(mode))?;
    if let Ok(at @ 1..) = u64::try_from(offset) {
        file.seek(SeekFrom::Start(at))?;
    }
    Ok(file)
}

/// The status extras of a finished install (sendOnPackageInstalled).
fn status_intent(id: i32, package: Option<String>, result: &Result<String, Failure>) -> Intent {
    let (legacy, status, message) = match result {
        Ok(_) => (
            install_status::INSTALL_SUCCEEDED,
            install_status::STATUS_SUCCESS,
            "INSTALL_SUCCEEDED".to_owned(),
        ),
        Err(f) => {
            let (legacy, status) = install_status::of(f.code);
            (legacy, status, format!("{}: {}", f.code, f.message))
        }
    };
    let package = result.as_ref().ok().cloned().or(package);
    let mut extras = Bundle::default();
    let filled = [
        ("PACKAGE_NAME", Value::String(package)),
        ("SESSION_ID", Value::Int(id)),
        ("STATUS", Value::Int(status)),
        ("STATUS_MESSAGE", Value::String(Some(message))),
        ("LEGACY_STATUS", Value::Int(legacy)),
        ("PRE_APPROVAL", Value::Bool(false)),
    ]
    .into_iter()
    .try_for_each(|(name, value)| extras.put(&format!("android.content.pm.extra.{name}"), value));
    if let Err(e) = filled {
        log(format_args!("install session {id}: status extras: {e:?}"));
    }
    Intent {
        extras: Some(extras),
        ..Intent::default()
    }
}

impl Sessions {
    pub fn engine(&self) -> binder::Result<&SessionEngine> {
        self.engine.get().ok_or_else(|| {
            illegal(
                ExceptionCode::UNSUPPORTED_OPERATION,
                "no install path".to_owned(),
            )
        })
    }

    /// PackageInstallerService.openSessionInternal + PackageInstallerSession.open: the owner or root; the first open prepares the stage dir.
    pub fn open(self: &Arc<Self>, id: i32) -> binder::Result<Strong<dyn IPackageInstallerSession>> {
        let uid = ThreadState::get_calling_uid();
        let stage = self.engine()?.stage(id);
        let mut state = self.state();
        let mut session = state
            .sessions
            .remove(&id)
            .filter(|s| uid == 0 || uid == s.installer_uid);
        let Some(mut s) = session.take() else {
            return Err(security(format!("Caller has no access to session {id}")));
        };
        let prepared = if s.prepared {
            Ok(())
        } else {
            std::fs::create_dir_all(&stage)
                .and_then(|()| std::fs::set_permissions(&stage, FilePermissions::from_mode(0o775)))
        };
        if prepared.is_ok() {
            s.prepared = true;
            s.active += 1;
            if s.active == 1 {
                self.notify(&mut state, &s, |c| c.r#onSessionActiveChanged(id, true));
            }
        }
        let binder = SessionBinder {
            sessions: Arc::clone(self),
            id,
            owner: s.installer_uid,
            is_multi_package: s.params.is_multi_package,
            is_staged: s.params.is_staged,
            install_flags: s.params.install_flags,
        };
        state.sessions.insert(id, s);
        prepared.map_err(|e| io_failed(&e))?;
        Ok(BnPackageInstallerSession::new_binder(
            binder,
            BinderFeatures::default(),
        ))
    }

    /// Runs `body` on session `id` for its installer or root; `what` names the call, `writes`: refused after commit.
    fn owned<T>(
        &self,
        id: i32,
        what: &str,
        writes: bool,
        body: impl FnOnce(&mut Session) -> binder::Result<T>,
    ) -> binder::Result<T> {
        let uid = ThreadState::get_calling_uid();
        let mut state = self.state();
        let Some(s) = state.sessions.get_mut(&id) else {
            return Err(security(format!("{what} not allowed after destruction")));
        };
        if uid != 0 && uid != s.installer_uid {
            return Err(security(format!("Caller has no access to session {id}")));
        }
        if !s.prepared {
            return Err(illegal(
                ExceptionCode::ILLEGAL_STATE,
                format!("{what} before prepared"),
            ));
        }
        if writes && s.committed.is_some() {
            return Err(security(format!("{what} not allowed after commit")));
        }
        body(s)
    }

    /// setChecksums' installer package: the initiating package, the requested installer for an adb install.
    fn installer_of_record(&self, id: i32) -> binder::Result<String> {
        let state = self.state();
        let Some(s) = state.sessions.get(&id) else {
            return Err(security(
                "addChecksums not allowed after destruction".into(),
            ));
        };
        let source = &s.source;
        let name = if source.by_adb() {
            &source.installer
        } else {
            &source.initiating
        };
        name.clone().filter(|p| !p.is_empty()).ok_or_else(|| {
            illegal(
                ExceptionCode::ILLEGAL_STATE,
                "Installer package is empty.".into(),
            )
        })
    }

    /// params.dataLoaderParams.getData().
    fn data_loader_params(&self, id: i32) -> Option<DataLoaderParamsParcel> {
        let state = self.state();
        let params = state
            .sessions
            .get(&id)?
            .params
            .data_loader_params
            .as_ref()?;
        Some(DataLoaderParamsParcel {
            r#type: DataLoaderType(params.kind),
            packageName: params.package_name.clone(),
            className: params.class_name.clone(),
            arguments: params.arguments.clone(),
        })
    }

    /// The session's end without an install: bridges closed, stage gone, callbacks told it failed.
    pub fn destroy(&self, id: i32, session: &Session) {
        for bridge in &session.bridges {
            bridge.force_close();
        }
        if let Ok(engine) = self.engine() {
            remove_stage(&engine.stage(id));
        }
    }

    /// The install thread's work for committed session `id`: install, broadcasts, status, the session's end.
    fn finish(&self, id: i32) {
        let Ok(engine) = self.engine() else { return };
        let Some((commit, receiver, checksums, has_app_metadata)) =
            self.state().sessions.get(&id).map(|s| {
                (
                    Commit {
                        uid: s.installer_uid,
                        mode: s.params.mode,
                        multi_or_staged: s.params.is_multi_package || s.params.is_staged,
                        package: s.params.app_package_name.clone(),
                        source: s.source.clone(),
                        requests_ownership: s.params.install_flags
                            & INSTALL_REQUEST_UPDATE_OWNERSHIP
                            != 0,
                    },
                    s.committed.clone(),
                    s.checksums.clone(),
                    s.has_app_metadata,
                )
            })
        else {
            return;
        };
        let stage = engine.stage(id);
        let expected = commit.package.clone();
        let result = self.install(engine, id, commit, |names| {
            stage_extras(&stage, names, checksums.clone(), has_app_metadata)
        });
        let result = result.map(|published| {
            engine.activity.package_broadcasts(
                &published.reports,
                &published.audience,
                &engine.monitors,
            );
            published
                .reports
                .iter()
                .map(|r| r.package.clone())
                .collect::<String>()
        });
        remove_stage(&stage);
        match &result {
            Ok(package) => log(format_args!("install session {id}: installed {package}")),
            Err(f) => log(format_args!(
                "install session {id}: {}: {}",
                f.code, f.message
            )),
        }
        if let Some(receiver) = receiver {
            let fill_in = status_intent(id, expected, &result);
            if let Err(e) = engine
                .activity
                .pending_intents()
                .send_from_system(&receiver.target, &fill_in)
            {
                log(format_args!(
                    "install session {id}: status not delivered: {e}"
                ));
            }
        }
        let mut state = self.state();
        if let Some(s) = state.sessions.remove(&id) {
            self.notify(&mut state, &s, |c| {
                c.r#onSessionFinished(id, result.is_ok())
            });
        }
    }

    fn install(
        &self,
        engine: &SessionEngine,
        id: i32,
        commit: Commit,
        stage_work: impl Fn(&[StagedName]) -> Result<(), Failure>,
    ) -> Result<crate::install::Published, Failure> {
        let failed = |code: &'static str, message: String| Failure { code, message };
        if !self.permitted(commit.uid, INSTALL_PACKAGES) {
            atl_diag::refused(
                "IPackageInstallerSession",
                "commit needing user confirmation",
            );
            return Err(failed(
                "INSTALL_FAILED_ABORTED",
                "user confirmation for an installer without INSTALL_PACKAGES is not modelled"
                    .into(),
            ));
        }
        if commit.multi_or_staged {
            atl_diag::refused(
                "IPackageInstallerSession",
                "commit of an unmodelled session kind",
            );
            return Err(failed(
                "INSTALL_FAILED_INTERNAL_ERROR",
                "multi-package and staged sessions are not modelled".into(),
            ));
        }
        let inherit = if commit.mode == MODE_INHERIT_EXISTING {
            let Some(package) = commit.package.as_deref() else {
                return Err(failed(
                    "INSTALL_FAILED_INVALID_APK",
                    "Missing existing base package".into(),
                ));
            };
            Some(package)
        } else {
            None
        };
        let stage = engine.stage(id);
        // validateApkInstallLocked: no added file is an error, unless the session only removes splits
        let removed = contents(&stage)
            .map(|names| names.iter().filter(|n| n.ends_with(".removed")).count())
            .unwrap_or_default();
        match suffix_apks(&stage) {
            Ok(0) if removed == 0 => Err(failed(
                "INSTALL_FAILED_INVALID_APK",
                format!("Session {id} has no staged files"),
            )),
            Ok(_) => engine.installer.session(
                u32::try_from(id).unwrap_or_default(),
                Request {
                    inherit,
                    source: commit.source,
                    requests_ownership: commit.requests_ownership,
                },
                &stage_work,
            ),
            Err(e) => Err(failed("INSTALL_FAILED_INTERNAL_ERROR", e.to_string())),
        }
    }
}

fn remove_stage(stage: &Path) {
    match std::fs::remove_dir_all(stage) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            log(format_args!("stage {} not removed: {e}", stage.display()));
        }
        _ => {}
    }
}

/// One open of a session.
struct SessionBinder {
    sessions: Arc<Sessions>,
    id: i32,
    /// the session's installer uid, kept past the session's table row: the owner check of its binder
    owner: u32,
    /// SessionParams.isMultiPackage / isStaged / installFlags, fixed at create: their getters take no check in AOSP and answer after destroy
    is_multi_package: bool,
    is_staged: bool,
    install_flags: i32,
}

impl Interface for SessionBinder {}

#[allow(non_snake_case, reason = "AOSP's AIDL method names")]
impl IPackageInstallerSession for SessionBinder {
    /// The @EnforcePermission methods (USE_INSTALLER_V2: the data loader calls), as checkCallingOrSelfPermission.
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let holds = |name: &&str| {
            let name = if *name == "USE_INSTALLER_V2" {
                USE_INSTALLER_V2
            } else {
                name
            };
            self.sessions.permitted(uid, name)
        };
        let granted = match &permission {
            EnforcePermission::Single(p) => holds(p),
            EnforcePermission::AllOf(p) => p.iter().all(holds),
            EnforcePermission::AnyOf(p) => p.iter().any(holds),
        };
        if granted {
            return Ok(());
        }
        Err(security(format!("{method}: caller lacks {permission:?}")))
    }

    fn r#setClientProgress(&self, progress: f32) -> binder::Result<()> {
        self.sessions.progress(self.id, |_| progress)
    }

    fn r#addClientProgress(&self, progress: f32) -> binder::Result<()> {
        self.sessions.progress(self.id, |was| was + progress)
    }

    fn r#getNames(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        let stage = self.sessions.engine()?.stage(self.id);
        self.sessions.owned(self.id, "getNames", false, |_| {
            let names = contents(&stage).map_err(|e| io_failed(&e))?;
            Ok(Some(
                names
                    .into_iter()
                    .filter(|n| n != APP_METADATA)
                    .map(Some)
                    .collect(),
            ))
        })
    }

    fn r#openWrite(
        &self,
        name: Option<&str>,
        offset: i64,
        _length: i64,
    ) -> binder::Result<Option<ParcelFileDescriptor>> {
        let stage = self.sessions.engine()?.stage(self.id);
        let name = valid_name(name)?;
        self.sessions.owned(self.id, "openWrite", true, |s| {
            let client = bridged(s, &stage, name, offset)?;
            atl_diag::answered("IPackageInstallerSession", "openWrite");
            Ok(Some(client))
        })
    }

    fn r#openWriteAppMetadata(&self) -> binder::Result<Option<ParcelFileDescriptor>> {
        let stage = self.sessions.engine()?.stage(self.id);
        self.sessions
            .owned(self.id, "openWriteAppMetadata", true, |s| {
                let client = bridged(s, &stage, APP_METADATA, 0)?;
                s.has_app_metadata = true;
                atl_diag::answered("IPackageInstallerSession", "openWriteAppMetadata");
                Ok(Some(client))
            })
    }

    fn r#setChecksums(
        &self,
        name: Option<&str>,
        checksums: Option<&[Option<Checksum>]>,
        signature: Option<&[u8]>,
    ) -> binder::Result<()> {
        let Some(checksums) = checksums else {
            return Err(illegal(
                ExceptionCode::NULL_POINTER,
                "checksums is null".into(),
            ));
        };
        if checksums.is_empty() {
            return Ok(());
        }
        let id = self.id;
        let installer = self.sessions.installer_of_record(id)?;
        let uid = ThreadState::get_calling_uid();
        if uid != 0 {
            self.sessions.check_package(uid, Some(&installer))?;
        }
        if let Some(signature) = signature.filter(|s| !s.is_empty()) {
            if signature.len() > MAX_SIGNATURE_SIZE {
                return Err(illegal(
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    "Can't verify signature: Invalid signature".into(),
                ));
            }
            log(format_args!(
                "install session {id}: checksum signature stored unverified"
            ));
        }
        let checksums = checksums
            .iter()
            .map(|c| {
                c.clone()
                    .filter(|c| {
                        c.value
                            .as_ref()
                            .is_some_and(|v| v.len() <= MAX_CHECKSUM_SIZE)
                    })
                    .ok_or_else(|| {
                        illegal(ExceptionCode::ILLEGAL_ARGUMENT, "Invalid checksum.".into())
                    })
            })
            .collect::<binder::Result<Vec<_>>>()?;
        let name = name.unwrap_or_default().to_owned();
        self.sessions.owned(id, "addChecksums", true, |s| {
            if s.checksums.contains_key(&name) {
                return Err(illegal(
                    ExceptionCode::ILLEGAL_STATE,
                    "Duplicate checksums.".into(),
                ));
            }
            let signature = signature.map(<[u8]>::to_vec);
            s.checksums.insert(
                name,
                FileChecksums {
                    checksums,
                    signature,
                },
            );
            atl_diag::answered("IPackageInstallerSession", "setChecksums");
            Ok(())
        })
    }

    /// No owner check in AOSP, the permission alone (enforce_permission).
    fn r#getDataLoaderParams(&self) -> binder::Result<Option<DataLoaderParamsParcel>> {
        let params = self.sessions.data_loader_params(self.id);
        atl_diag::answered("IPackageInstallerSession", "getDataLoaderParams");
        Ok(params)
    }

    fn r#openRead(&self, name: Option<&str>) -> binder::Result<Option<ParcelFileDescriptor>> {
        let stage = self.sessions.engine()?.stage(self.id);
        let name = valid_name(name)?;
        self.sessions.owned(self.id, "openRead", true, |_| {
            let file = File::open(stage.join(name)).map_err(|e| io_failed(&e))?;
            Ok(Some(ParcelFileDescriptor::new(OwnedFd::from(file))))
        })
    }

    /// doWriteInternal with the client's descriptor: `length` bytes of it (negative: all) into the file.
    fn r#write(
        &self,
        name: Option<&str>,
        offset: i64,
        length: i64,
        fd: Option<&ParcelFileDescriptor>,
    ) -> binder::Result<()> {
        let stage = self.sessions.engine()?.stage(self.id);
        let name = valid_name(name)?;
        let Some(fd) = fd else {
            return Err(illegal(ExceptionCode::NULL_POINTER, "fd is null".into()));
        };
        let source = File::from(fd.as_ref().try_clone().map_err(|e| io_failed(&e))?);
        // the copy runs outside the session lock; a commit meanwhile sees the open target as a bridge does (none is pushed: the call is synchronous for its caller)
        let target = self.sessions.owned(self.id, "write", true, |_| {
            open_target(&stage, name, offset).map_err(|e| io_failed(&e))
        })?;
        let limit = u64::try_from(length).unwrap_or(u64::MAX);
        let mut target = target;
        io::copy(&mut source.take(limit), &mut target)
            .and_then(|_| target.sync_all())
            .map_err(|e| io_failed(&e))
    }

    fn r#close(&self) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let mut state = self.sessions.state();
        let Some(mut s) = state.sessions.remove(&self.id) else {
            return Ok(());
        };
        let owner = uid == 0 || uid == s.installer_uid;
        if owner && s.active > 0 {
            s.active -= 1;
            if s.active == 0 {
                let id = self.id;
                self.sessions
                    .notify(&mut state, &s, |c| c.r#onSessionActiveChanged(id, false));
            }
        }
        state.sessions.insert(self.id, s);
        if owner {
            return Ok(());
        }
        Err(security(format!(
            "Caller has no access to session {}",
            self.id
        )))
    }

    /// markAsSealed, then the install thread (dispatchSessionSealed); a second commit replaces the receiver only.
    fn r#commit(&self, receiver: Option<&IntentSender>, for_transfer: bool) -> binder::Result<()> {
        let id = self.id;
        let Some(receiver) = receiver else {
            return Err(illegal(
                ExceptionCode::ILLEGAL_STATE,
                "statusReceiver can't be null for the root session".into(),
            ));
        };
        let queue = self.sessions.queue.clone();
        let stage = self.sessions.engine()?.stage(id);
        self.sessions
            .owned(id, &format!("commit of session {id}"), false, |s| {
                if s.bridges.iter().any(|b| !b.is_closed()) {
                    return Err(security("Files still open".into()));
                }
                if for_transfer {
                    return Err(illegal(
                        ExceptionCode::ILLEGAL_ARGUMENT,
                        "Session has not been transferred".into(),
                    ));
                }
                if s.committed.is_none() && s.has_app_metadata {
                    let file = stage.join(APP_METADATA);
                    if std::fs::metadata(&file).is_ok_and(|m| m.len() > APP_METADATA_SIZE_LIMIT) {
                        std::fs::remove_file(&file).map_err(|e| io_failed(&e))?;
                        s.has_app_metadata = false;
                        return Err(illegal(
                            ExceptionCode::ILLEGAL_ARGUMENT,
                            format!(
                                "App metadata size exceeds the maximum allowed limit of {APP_METADATA_SIZE_LIMIT}"
                            ),
                        ));
                    }
                }
                if s.committed.replace(receiver.clone()).is_none() {
                    queue.send(id).map_err(|_| {
                        illegal(ExceptionCode::ILLEGAL_STATE, "install thread gone".into())
                    })?;
                }
                atl_diag::answered("IPackageInstallerSession", "commit");
                Ok(())
            })
    }

    /// assertCallerIsOwnerOrRootOrSystem against this binder's own session (its owner outlives the session's table row), then: a finished session is cleaned up already, nothing to do
    /// (isInTerminalState); committed, not finished -> the install runs on.
    fn r#abandon(&self) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        if uid != 0 && uid != self.owner && uid != atl_services_types::permission::SYSTEM_UID {
            return Err(security(format!(
                "Session {} does not belong to uid {uid}",
                self.id
            )));
        }
        if !self.sessions.state().sessions.contains_key(&self.id) {
            atl_diag::answered("IPackageInstallerSession", "abandon of a finished session");
            return Ok(());
        }
        self.sessions.abandon(self.id, uid, true)
    }

    /// createRemoveSplitMarker: an empty `<split>.removed` file, mode 0, in the stage; the inherit step reads and consumes it.
    fn r#removeSplit(&self, split: Option<&str>) -> binder::Result<()> {
        let stage = self.sessions.engine()?.stage(self.id);
        let marker = format!("{}.removed", split.unwrap_or_default());
        if !valid_file_name(&marker) {
            return Err(illegal(
                ExceptionCode::ILLEGAL_ARGUMENT,
                format!("Invalid marker: {marker}"),
            ));
        }
        self.sessions.owned(self.id, "removeSplit", true, |s| {
            if s.params
                .app_package_name
                .as_deref()
                .is_none_or(str::is_empty)
            {
                return Err(illegal(
                    ExceptionCode::ILLEGAL_STATE,
                    "Must specify package name to remove a split".into(),
                ));
            }
            File::create(stage.join(&marker))
                .and_then(|file| file.set_permissions(FilePermissions::from_mode(0o000)))
                .map_err(|e| io_failed(&e))?;
            atl_diag::answered("IPackageInstallerSession", "removeSplit");
            Ok(())
        })
    }

    fn r#isMultiPackage(&self) -> binder::Result<bool> {
        Ok(self.is_multi_package)
    }

    fn r#getChildSessionIds(&self) -> binder::Result<Option<Vec<i32>>> {
        Ok(Some(Vec::new()))
    }

    fn r#getParentSessionId(&self) -> binder::Result<i32> {
        Ok(-1)
    }

    fn r#isStaged(&self) -> binder::Result<bool> {
        Ok(self.is_staged)
    }

    fn r#getInstallFlags(&self) -> binder::Result<i32> {
        Ok(self.install_flags)
    }
}

/// doWriteInternal: `name` of the stage opened for writing, the client's end of its bridge.
fn bridged(
    s: &mut Session,
    stage: &Path,
    name: &str,
    offset: i64,
) -> binder::Result<ParcelFileDescriptor> {
    let target = open_target(stage, name, offset).map_err(|e| io_failed(&e))?;
    let (bridge, client) = FileBridge::open(target).map_err(|e| io_failed(&e))?;
    s.bridges.push(bridge);
    Ok(ParcelFileDescriptor::new(client))
}

fn valid_name(name: Option<&str>) -> binder::Result<&str> {
    name.filter(|n| valid_file_name(n)).ok_or_else(|| {
        illegal(
            ExceptionCode::ILLEGAL_ARGUMENT,
            format!("Invalid name: {}", name.unwrap_or("null")),
        )
    })
}

/// The open sessions by id.
pub type SessionTable = BTreeMap<i32, Session>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::{PackageTable, Packages, Permissions};

    /// sAddedApkFilter leaves app.metadata alone; a checksum's digests are staged under its APK's commit name, and a checksum naming no staged file fails the commit.
    #[test]
    fn stage_work_names_digests_and_refuses_leftovers() {
        let dir = std::env::temp_dir().join(format!("atl-stage-extras-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for f in ["splitx", APP_METADATA] {
            std::fs::write(dir.join(f), f).expect("write");
        }
        assert_eq!(suffix_apks(&dir).expect("suffix"), 1);
        assert_eq!(
            contents(&dir).expect("contents"),
            [APP_METADATA, "splitx.apk"]
        );
        let names = [StagedName {
            staged: "splitx.apk".into(),
            name: "split_x.apk".into(),
        }];
        let sha = Checksum {
            kind: 8,
            value: Some(vec![7, 9]),
        };
        let of = |signature: &[u8]| FileChecksums {
            checksums: vec![sha.clone()],
            signature: Some(signature.to_vec()),
        };
        let keyed = BTreeMap::from([("splitx".to_owned(), of(b"sig"))]);
        stage_extras(&dir, &names, keyed, true).expect("staged");
        assert_eq!(
            std::fs::read(dir.join("split_x.digests")).expect("digests"),
            [0, 0, 0, 8, 0, 0, 0, 2, 7, 9]
        );
        assert_eq!(
            std::fs::read(dir.join("split_x.digests.signature")).expect("signature"),
            b"sig"
        );
        let keyed = BTreeMap::from([("other".to_owned(), of(b""))]);
        let left = stage_extras(&dir, &names, keyed, false).expect_err("leftover");
        assert_eq!(left.message, "Invalid checksum name(s): other");
        std::fs::remove_file(dir.join(APP_METADATA)).expect("remove");
        assert!(stage_extras(&dir, &names, BTreeMap::new(), true).is_err());
        std::fs::remove_dir_all(&dir).expect("remove");
    }

    /// Every staged file becomes a `.apk` one; a name already taken is refused.
    #[test]
    fn staged_files_take_the_apk_suffix_once() {
        let dir = std::env::temp_dir().join(format!("atl-suffix-apks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for f in ["base", "split_a.apk"] {
            std::fs::write(dir.join(f), f).expect("write");
        }
        assert_eq!(suffix_apks(&dir).expect("suffix"), 2);
        assert_eq!(
            contents(&dir).expect("contents"),
            ["base.apk", "split_a.apk"]
        );
        std::fs::write(dir.join("base"), "x").expect("write");
        assert!(suffix_apks(&dir).is_err());
        std::fs::remove_dir_all(&dir).expect("remove");
    }

    /// AOSP's isMultiPackage / isStaged / getInstallFlags answer from `params` with no check: a destroyed session (none in the table) still answers, and no caller uid is read (no binder driver here: reading one aborts).
    #[test]
    fn param_getters_outlive_the_session() {
        let table = Arc::new(PackageTable::new(Packages::new(
            Vec::new(),
            BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        let (queue, _commits) = mpsc::channel();
        let binder = SessionBinder {
            sessions: Arc::new(Sessions::empty(table, permissions, queue)),
            id: 1,
            owner: 10_000,
            is_multi_package: true,
            is_staged: true,
            install_flags: 6,
        };
        assert_eq!(binder.r#isMultiPackage(), Ok(true));
        assert_eq!(binder.r#isStaged(), Ok(true));
        assert_eq!(binder.r#getInstallFlags(), Ok(6));
    }
}
