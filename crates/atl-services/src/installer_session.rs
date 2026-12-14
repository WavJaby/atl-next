// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/pm/PackageInstallerSession.java.
//! IPackageInstallerSession (frameworks/base services/core/java/com/android/server/pm/PackageInstallerSession.java): the stage dir a store writes its APKs into, the writes (file_bridge.rs) and the
//! commit. A session's stage dir is `<stages>/vmdl<id>.tmp`, /data/app's host dir: atld's Install runs the installer over it where it lies and Commit renames it into place (the one install path,
//! install.rs). Commits run one at a time on the install thread (PackageInstallerService.mInstallThread).
//! No user confirmation exists: a session of an installer without INSTALL_PACKAGES fails with INSTALL_FAILED_ABORTED. Not modelled: inherit-existing, multi-package and staged sessions, transfer,
//! preapproval, checksums, data loaders, app metadata; abandon after commit does nothing (the install runs to its result).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, Permissions as FilePermissions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use atl_aidl::aidl::android::content::pm::IPackageInstallerSession::{
    BnPackageInstallerSession, EnforcePermission, IPackageInstallerSession,
};
use atl_parcelables::android::content::{Intent, IntentSender};
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::os::Bundle::Value;
use binder::{
    BinderFeatures, ExceptionCode, Interface, ParcelFileDescriptor, Status, Strong, ThreadState,
};

use crate::activity::{ActivityManager, log};
use crate::file_bridge::FileBridge;
use crate::install::{Failure, Installer};
use crate::install_status;
use crate::package_installer::{MODE_INHERIT_EXISTING, Session, Sessions};
use crate::package_monitor::PackageMonitors;

/// DEFAULT_FILE_ACCESS_MODE: the installer reads the staged files.
const FILE_MODE: u32 = 0o644;
const INSTALL_PACKAGES: &str = "android.permission.INSTALL_PACKAGES";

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

/// atld's cluster parse sees `*.apk` alone, AOSP parses every staged file whatever its name: a file without the suffix takes it (the install renames each to its split's name anyway).
fn suffix_apks(stage: &Path) -> io::Result<usize> {
    let names = contents(stage)?;
    for name in &names {
        if name.ends_with(".apk") {
            continue;
        }
        let to = format!("{name}.apk");
        if names.contains(&to) {
            return Err(io::Error::other(format!("two staged files named {to}")));
        }
        std::fs::rename(stage.join(name), stage.join(to))?;
    }
    Ok(names.len())
}

/// Opens `name` of the stage for writing at `offset` (doWriteInternal: O_CREAT without O_TRUNC, mode 0644).
fn open_target(stage: &Path, name: &str, offset: i64) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(stage.join(name))?;
    file.set_permissions(FilePermissions::from_mode(FILE_MODE))?;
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
    fn engine(&self) -> binder::Result<&SessionEngine> {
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
        state.sessions.insert(id, s);
        prepared.map_err(|e| io_failed(&e))?;
        Ok(BnPackageInstallerSession::new_binder(
            SessionBinder {
                sessions: Arc::clone(self),
                id,
            },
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
        let Some((uid, mode, multi_or_staged, expected, receiver)) =
            self.state().sessions.get(&id).map(|s| {
                (
                    s.installer_uid,
                    s.params.mode,
                    s.params.is_multi_package || s.params.is_staged,
                    s.params.app_package_name.clone(),
                    s.committed.clone(),
                )
            })
        else {
            return;
        };
        let stage = engine.stage(id);
        let result = self.install(engine, id, uid, mode, multi_or_staged);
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
        uid: u32,
        mode: i32,
        multi_or_staged: bool,
    ) -> Result<crate::install::Published, Failure> {
        let failed = |code: &'static str, message: String| Failure { code, message };
        if !self.permitted(uid, INSTALL_PACKAGES) {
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
        if mode == MODE_INHERIT_EXISTING || multi_or_staged {
            atl_diag::refused(
                "IPackageInstallerSession",
                "commit of an unmodelled session kind",
            );
            return Err(failed(
                "INSTALL_FAILED_INTERNAL_ERROR",
                "inherit-existing, multi-package and staged sessions are not modelled".into(),
            ));
        }
        match suffix_apks(&engine.stage(id)) {
            Ok(0) => Err(failed(
                "INSTALL_FAILED_INVALID_APK",
                format!("Session {id} has no staged files"),
            )),
            Ok(_) => engine
                .installer
                .session(u32::try_from(id).unwrap_or_default()),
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
}

impl Interface for SessionBinder {}

#[allow(non_snake_case, reason = "AOSP's AIDL method names")]
impl IPackageInstallerSession for SessionBinder {
    /// USE_INSTALLER_V2 (the data loader calls) is signature|privileged and unimplemented.
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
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
            Ok(Some(names.into_iter().map(Some).collect()))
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
            let target = open_target(&stage, name, offset).map_err(|e| io_failed(&e))?;
            let (bridge, client) = FileBridge::open(target).map_err(|e| io_failed(&e))?;
            s.bridges.push(bridge);
            atl_diag::answered("IPackageInstallerSession", "openWrite");
            Ok(Some(ParcelFileDescriptor::new(client)))
        })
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
                if s.committed.replace(receiver.clone()).is_none() {
                    queue.send(id).map_err(|_| {
                        illegal(ExceptionCode::ILLEGAL_STATE, "install thread gone".into())
                    })?;
                }
                atl_diag::answered("IPackageInstallerSession", "commit");
                Ok(())
            })
    }

    /// The installer, root or system; committed already -> the install runs on.
    fn r#abandon(&self) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        self.sessions.abandon(self.id, uid, true)
    }

    fn r#isMultiPackage(&self) -> binder::Result<bool> {
        self.sessions.owned(self.id, "isMultiPackage", false, |s| {
            Ok(s.params.is_multi_package)
        })
    }

    fn r#getChildSessionIds(&self) -> binder::Result<Option<Vec<i32>>> {
        Ok(Some(Vec::new()))
    }

    fn r#getParentSessionId(&self) -> binder::Result<i32> {
        Ok(-1)
    }

    fn r#isStaged(&self) -> binder::Result<bool> {
        self.sessions
            .owned(self.id, "isStaged", false, |s| Ok(s.params.is_staged))
    }

    fn r#getInstallFlags(&self) -> binder::Result<i32> {
        self.sessions.owned(self.id, "getInstallFlags", false, |s| {
            Ok(s.params.install_flags)
        })
    }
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
}
