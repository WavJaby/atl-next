// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `dropbox` service: DropBoxManagerService's binder for a device whose every tag is disabled (`Settings.Global dropbox:<tag>` = "disabled"). SystemServer always starts the service; without it DropBoxManager is null in every app.
//! This build keeps no log store: crash, ANR and wtf reports stay in the app's logcat and ATL's own diagnostics, and nothing is sent anywhere. So `addData` / `addFile` run AOSP's argument checks and then drop the entry as `addEntry` does for a disabled tag, `isTagEnabled` is false for every tag (the answer the drop rests on), and `getNextEntry` has nothing to return after its permission checks.
//! Left out: the enabled-tag store (quota, trimming, entry files, the ACTION_DROPBOX_ENTRY_ADDED broadcast) and the dump / shell command.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use atl_aidl::aidl::com::android::internal::os::IDropBoxManagerService::{
    BnDropBoxManagerService, IDropBoxManagerService,
};
use atl_parcelables::android::os::DropBoxManager_Entry;
use atl_services_types::{app_ops, permission};
use binder::{
    BinderFeatures, ExceptionCode, Interface, ParcelFileDescriptor, SpIBinder, Status, ThreadState,
};

use crate::appops::AppOps;
use crate::packages::{PackageTable, Permissions};

const INTERFACE: &str = "IDropBoxManagerService";
/// DropBoxManagerService.TAG: the message of its permission checks.
const TAG: &str = "DropBoxManagerService";
const PEEK_DROPBOX_DATA: &str = "android.permission.PEEK_DROPBOX_DATA";
const READ_LOGS: &str = "android.permission.READ_LOGS";
const READ_DROPBOX_DATA: &str = "android.permission.READ_DROPBOX_DATA";
const PACKAGE_USAGE_STATS: &str = "android.permission.PACKAGE_USAGE_STATS";
/// DropBoxManager.IS_EMPTY.
const IS_EMPTY: i32 = 1;
/// AppOpsManager.OP_GET_USAGE_STATS.
const OP_GET_USAGE_STATS: i32 = app_ops::GET_USAGE_STATS;
/// Build.VERSION_CODES.UPSIDE_DOWN_CAKE: ENFORCE_READ_DROPBOX_DATA is `@EnabledAfter` it, with the enable_read_dropbox_permission flag (ENABLED in the pinned release configs).
const VERSION_CODES_U: i32 = 34;

struct DropBoxService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
}

impl Interface for DropBoxService {}

fn thrown(method: &str, code: ExceptionCode, message: Option<String>) -> Status {
    atl_diag::refused(INTERFACE, method);
    Status::new_exception_str(code, message)
}

/// Context.enforceCallingOrSelfPermission(permission, TAG).
fn denied(method: &str, uid: u32, permission: &str) -> Status {
    thrown(
        method,
        ExceptionCode::SECURITY,
        Some(format!(
            "{TAG}: Neither user {uid} nor current process has {permission}."
        )),
    )
}

impl DropBoxService {
    /// The tag lookups of `isTagEnabled` and `addEntry` hit `List.contains(null)`, which throws.
    fn tag<'a>(method: &str, tag: Option<&'a str>) -> binder::Result<&'a str> {
        tag.ok_or_else(|| thrown(method, ExceptionCode::NULL_POINTER, None))
    }

    /// `addEntry`: its log line asks isTagEnabled first (null tag throws), then IS_EMPTY is refused; then every tag is disabled and the entry is dropped.
    fn drop_entry(method: &str, tag: Option<&str>, flags: i32) -> binder::Result<()> {
        Self::tag(method, tag)?;
        if flags & IS_EMPTY != 0 {
            return Err(thrown(method, ExceptionCode::ILLEGAL_ARGUMENT, None));
        }
        atl_diag::answered(INTERFACE, &format!("{method} (tag disabled: dropped)"));
        Ok(())
    }

    /// checkPermission: PEEK_DROPBOX_DATA ends the checks; else READ_LOGS (READ_DROPBOX_DATA for an app targeting past U) is required, and GET_USAGE_STATS must be allowed (its default needs PACKAGE_USAGE_STATS) or the caller is answered nothing.
    fn may_read(&self, method: &str, uid: u32, package: Option<&str>) -> binder::Result<bool> {
        let holds = |p: &str| self.permissions.holds(uid, &[p], false);
        if holds(PEEK_DROPBOX_DATA) {
            return Ok(true);
        }
        let target_sdk = self
            .packages
            .snapshot()
            .by_app_id(permission::app_id(uid))
            .next()
            .map(|r| r.app().target_sdk_version);
        let required = if target_sdk.is_some_and(|sdk| sdk > VERSION_CODES_U) {
            READ_DROPBOX_DATA
        } else {
            READ_LOGS
        };
        if !holds(required) {
            return Err(denied(method, uid, required));
        }
        // AppOpsManager.noteOp throws on MODE_ERRORED
        let mode = self.app_ops.note_operation(
            permission::SYSTEM_UID,
            OP_GET_USAGE_STATS,
            i32::try_from(uid).unwrap_or(i32::MAX),
            package,
        )?;
        match mode {
            app_ops::ALLOWED => Ok(true),
            app_ops::DEFAULT if holds(PACKAGE_USAGE_STATS) => Ok(true),
            app_ops::DEFAULT => Err(denied(method, uid, PACKAGE_USAGE_STATS)),
            app_ops::ERRORED => Err(thrown(
                method,
                ExceptionCode::SECURITY,
                Some(format!(
                    "{} from uid {uid} not allowed to perform GET_USAGE_STATS",
                    package.unwrap_or("null")
                )),
            )),
            _ => Ok(false),
        }
    }

    fn next_entry(
        &self,
        method: &str,
        package: Option<&str>,
    ) -> binder::Result<Option<DropBoxManager_Entry>> {
        if self.may_read(method, ThreadState::get_calling_uid(), package)? {
            atl_diag::answered(INTERFACE, &format!("{method} (no entries)"));
        }
        Ok(None)
    }
}

impl IDropBoxManagerService for DropBoxService {
    fn r#addData(&self, tag: Option<&str>, data: Option<&[u8]>, flags: i32) -> binder::Result<()> {
        // new ByteArrayInputStream(data) / data.length come first
        if data.is_none() {
            return Err(thrown("addData", ExceptionCode::NULL_POINTER, None));
        }
        Self::drop_entry("addData", tag, flags)
    }

    /// addFile: only a regular file is taken (no pipe or socket); the descriptor is closed with the drop.
    fn r#addFile(
        &self,
        tag: Option<&str>,
        fd: Option<&ParcelFileDescriptor>,
        flags: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "addFile";
        let fd = fd.ok_or_else(|| thrown(METHOD, ExceptionCode::NULL_POINTER, None))?;
        let owned: OwnedFd = fd
            .as_ref()
            .try_clone()
            .map_err(|e| thrown(METHOD, ExceptionCode::ILLEGAL_ARGUMENT, Some(e.to_string())))?;
        let regular = File::from(owned)
            .metadata()
            .map_err(|e| thrown(METHOD, ExceptionCode::ILLEGAL_ARGUMENT, Some(e.to_string())))?
            .is_file();
        if !regular {
            return Err(thrown(
                METHOD,
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("{} entry must be real file", tag.unwrap_or("null"))),
            ));
        }
        Self::drop_entry(METHOD, tag, flags)
    }

    fn r#isTagEnabled(&self, tag: Option<&str>) -> binder::Result<bool> {
        Self::tag("isTagEnabled", tag)?;
        atl_diag::answered(INTERFACE, "isTagEnabled (every tag disabled)");
        Ok(false)
    }

    fn r#getNextEntry(
        &self,
        _tag: Option<&str>,
        _millis: i64,
        package_name: Option<&str>,
    ) -> binder::Result<Option<DropBoxManager_Entry>> {
        self.next_entry("getNextEntry", package_name)
    }

    fn r#getNextEntryWithAttribution(
        &self,
        _tag: Option<&str>,
        _millis: i64,
        package_name: Option<&str>,
        _attribution_tag: Option<&str>,
    ) -> binder::Result<Option<DropBoxManager_Entry>> {
        self.next_entry("getNextEntryWithAttribution", package_name)
    }
}

/// The `dropbox` binder, for `addService`.
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    app_ops: AppOps,
) -> SpIBinder {
    BnDropBoxManagerService::new_binder(
        DropBoxService {
            packages,
            permissions,
            app_ops,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
