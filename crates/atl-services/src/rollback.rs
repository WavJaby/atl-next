// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `rollback` service (RollbackManagerServiceImpl, frameworks/base/services/core) on a device that has no rollbacks: AOSP starts it on every device, and apps throw without it.
//! Nothing here enables a rollback (an install never asks for one), so the lists are empty, a commit fails as unavailable and the test-only calls have nothing to drop; permission and caller checks are AOSP's.

use std::sync::Arc;

use atl_aidl::aidl::android::content::rollback::IRollbackManager::{
    BnRollbackManager, IRollbackManager,
};
use atl_parcelables::android::content::pm::ParceledListSlice;
use atl_parcelables::android::content::{Intent, IntentSender};
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_services_types::permission::SYSTEM_UID;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::activity::ActivityManager;
use crate::packages::{PackageTable, Permissions};

const INTERFACE: &str = "IRollbackManager";
const MANAGE_ROLLBACKS: &str = "android.permission.MANAGE_ROLLBACKS";
const TEST_MANAGE_ROLLBACKS: &str = "android.permission.TEST_MANAGE_ROLLBACKS";
/// RollbackManager.EXTRA_STATUS, EXTRA_STATUS_MESSAGE and STATUS_FAILURE_ROLLBACK_UNAVAILABLE.
const EXTRA_STATUS: &str = "android.content.rollback.extra.STATUS";
const EXTRA_STATUS_MESSAGE: &str = "android.content.rollback.extra.STATUS_MESSAGE";
const STATUS_FAILURE_ROLLBACK_UNAVAILABLE: i32 = 2;

struct RollbackManagerService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
}

impl Interface for RollbackManagerService {}

fn security(method: &str, message: String) -> Status {
    atl_diag::refused(INTERFACE, &format!("{method}: {message}"));
    Status::new_exception_str(ExceptionCode::SECURITY, Some(message))
}

impl RollbackManagerService {
    fn holds(&self, permission: &str) -> bool {
        self.permissions
            .holds(ThreadState::get_calling_uid(), &[permission], false)
    }

    /// enforceManageRollbacks (:1321-1331): either permission.
    fn enforce_manage(&self, method: &str) -> binder::Result<()> {
        if self.holds(MANAGE_ROLLBACKS) || self.holds(TEST_MANAGE_ROLLBACKS) {
            return Ok(());
        }
        Err(security(
            method,
            format!("{method} requires {MANAGE_ROLLBACKS} or {TEST_MANAGE_ROLLBACKS}"),
        ))
    }

    /// Context.enforceCallingOrSelfPermission(TEST_MANAGE_ROLLBACKS, method), of the calls AOSP keeps for tests.
    fn enforce_test(&self, method: &str) -> binder::Result<()> {
        if self.holds(TEST_MANAGE_ROLLBACKS) {
            return Ok(());
        }
        let uid = ThreadState::get_calling_uid();
        Err(security(
            method,
            format!(
                "{method}: Neither user {uid} nor current process has {TEST_MANAGE_ROLLBACKS}."
            ),
        ))
    }

    /// The system-only calls (:1006, :1059).
    fn enforce_system(method: &str) -> binder::Result<()> {
        if ThreadState::get_calling_uid() == SYSTEM_UID {
            return Ok(());
        }
        Err(security(
            method,
            format!("{method} may only be called by the system."),
        ))
    }

    /// sendFailure (:719-733): the status extras filled into the caller's IntentSender; an undeliverable send is dropped.
    fn send_unavailable(&self, receiver: &IntentSender) {
        let mut extras = Bundle::default();
        let filled = extras
            .put(
                EXTRA_STATUS,
                Value::Int(STATUS_FAILURE_ROLLBACK_UNAVAILABLE),
            )
            .and_then(|()| {
                extras.put(
                    EXTRA_STATUS_MESSAGE,
                    Value::String(Some("Rollback unavailable".to_owned())),
                )
            });
        let sent = filled.map_err(|e| format!("extras: {e:?}")).and_then(|()| {
            let fill_in = Intent {
                extras: Some(extras),
                ..Intent::default()
            };
            self.activity
                .pending_intents()
                .send_from_system(&receiver.target, &fill_in)
                .map_err(|e| format!("{e:?}"))
        });
        if let Err(e) = sent {
            atl_diag::answered(INTERFACE, &format!("status not delivered: {e}"));
        }
    }
}

impl IRollbackManager for RollbackManagerService {
    fn r#getAvailableRollbacks(&self) -> binder::Result<Option<ParceledListSlice>> {
        self.enforce_manage("getAvailableRollbacks")?;
        Ok(Some(ParceledListSlice::default()))
    }

    fn r#getRecentlyCommittedRollbacks(&self) -> binder::Result<Option<ParceledListSlice>> {
        self.enforce_manage("getRecentlyCommittedRollbacks")?;
        Ok(Some(ParceledListSlice::default()))
    }

    /// commitRollback (:429-442) -> commitRollbackInternal (:477-490): no rollback has any id.
    fn r#commitRollback(
        &self,
        _rollback_id: i32,
        _cause_packages: Option<&ParceledListSlice>,
        caller_package_name: Option<&str>,
        status_receiver: Option<&IntentSender>,
    ) -> binder::Result<()> {
        self.enforce_manage("commitRollback")?;
        self.packages
            .snapshot()
            .check_package(ThreadState::get_calling_uid(), caller_package_name)?;
        match status_receiver {
            Some(receiver) => self.send_unavailable(receiver),
            None => {
                atl_diag::answered(INTERFACE, "commitRollback without a status receiver");
            }
        }
        Ok(())
    }

    fn r#snapshotAndRestoreUserData(
        &self,
        _package_name: Option<&str>,
        _user_ids: Option<&[i32]>,
        _app_id: i32,
        _ce_data_inode: i64,
        _se_info: Option<&str>,
        _token: i32,
    ) -> binder::Result<()> {
        Self::enforce_system("snapshotAndRestoreUserData")
    }

    fn r#reloadPersistedData(&self) -> binder::Result<()> {
        self.enforce_test("reloadPersistedData")
    }

    fn r#expireRollbackForPackage(&self, _package_name: Option<&str>) -> binder::Result<()> {
        self.enforce_test("expireRollbackForPackage")
    }

    /// notifyStagedSession (:1056-1067): no rollback belongs to any session.
    fn r#notifyStagedSession(&self, _session_id: i32) -> binder::Result<i32> {
        Self::enforce_system("notifyStagedSession")?;
        Ok(-1)
    }

    /// AOSP sleeps its worker thread; there is no queued rollback work to hold back.
    fn r#blockRollbackManager(&self, _millis: i64) -> binder::Result<()> {
        self.enforce_test("blockRollbackManager")
    }
}

/// The `rollback` binder, for `addService`.
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    activity: ActivityManager,
) -> SpIBinder {
    BnRollbackManager::new_binder(
        RollbackManagerService {
            packages,
            permissions,
            activity,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
