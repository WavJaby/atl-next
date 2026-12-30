// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `statusbar` service: StatusBarManagerService's binder for a device with no Android status bar. SystemServer always starts it; without it StatusBarManager's service is null and `requestTileServiceListeningState` (Play services' tile listeners) dereferences it.
//! The desktop shows no SystemUI bar, so no `IStatusBar` ever registers: every method answers as AOSP does while `mBar` is null. Each method first runs its own checks (permission, `enforceCallingOrSelfPermission(.., "StatusBarManagerService")`; the argument and package checks of the tile requests), then the rest of its body is the `mBar != null` branch, which is skipped.
//! - requestTileServiceListeningState: the package / user checks for an app targeting past S_V2, then nothing (no bar to ask).
//! - requestAddTile: AOSP's validation chain (package, current user, a bound-permission exported tile service, foreground) answers each failure through the callback; a valid request meets no bar: ERROR_NO_STATUS_BAR_SERVICE. The user is never asked.
//! - the methods that act only through the bar (panels, tiles, pinning toasts, biometric dialog, ambient display, tracing, ...) return after their checks. `isTracing` is false, `getDisableFlags` has no record, `getLastSystemKey` is 0.
//!
//! Counted as unimplemented after their checks (they keep state or call another system service): disable / disable2 (disable records), the icon list, the IME window state, shutdown / reboot / restart, the notification delegate calls, the global actions callbacks, the nav bar mode (a setting) and registering a bar.
//! Not served (UNKNOWN_TRANSACTION, default): the methods whose arguments have no parcelable codec (KeyEvent, PromptInfo, NotificationVisibility, MediaRoute2Info, InstanceId, ...: a non-null one is refused at decode and counted), the status bar and session registrations, and the callbacks that name a framework interface.

use std::sync::Arc;

use atl_aidl::aidl::com::android::internal::statusbar::IAddTileResultCallback::IAddTileResultCallback;
use atl_aidl::aidl::com::android::internal::statusbar::IStatusBarService::{
    BnStatusBarService, IStatusBarService,
};
use atl_parcelables::android::content::ComponentName;
use atl_parcelables::android::graphics::drawable::Icon;
use atl_parcelables::java::lang::CharSequence;
use atl_services_types::permission;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::packages::{PackageTable, Permissions};
use crate::running_processes::{self, IMPORTANCE_FOREGROUND};
use crate::uid_state::UidViews;
use crate::user::{CURRENT_USER, incoming_user};

const INTERFACE: &str = "IStatusBarService";
/// The message of every `enforceCallingOrSelfPermission`.
const TAG: &str = "StatusBarManagerService";
const STATUS_BAR: &str = "android.permission.STATUS_BAR";
const EXPAND_STATUS_BAR: &str = "android.permission.EXPAND_STATUS_BAR";
const STATUS_BAR_SERVICE: &str = "android.permission.STATUS_BAR_SERVICE";
const MANAGE_BIOMETRIC_DIALOG: &str = "android.permission.MANAGE_BIOMETRIC_DIALOG";
const CONTROL_DEVICE_STATE: &str = "android.permission.CONTROL_DEVICE_STATE";
const BIND_QUICK_SETTINGS_TILE: &str = "android.permission.BIND_QUICK_SETTINGS_TILE";
/// Build.VERSION_CODES: LOCK_DOWN_COLLAPSE_STATUS_BAR is `@EnabledSince(S)`, REQUEST_LISTENING_MUST_MATCH_PACKAGE `@EnabledAfter(S_V2)`, REQUEST_LISTENING_OTHER_USER_NOOP `@EnabledAfter(TIRAMISU)`.
const VERSION_S: i32 = 31;
const VERSION_S_V2: i32 = 32;
const VERSION_TIRAMISU: i32 = 33;
/// StatusBarManager.TILE_ADD_REQUEST_ERROR_*: 1000 (FIRST_ERROR_CODE) + 2 bad component, + 3 not current user, + 4 not in foreground, + 5 no status bar service.
const TILE_ERROR_BAD_COMPONENT: i32 = 1002;
const TILE_ERROR_NOT_CURRENT_USER: i32 = 1003;
const TILE_ERROR_APP_NOT_IN_FOREGROUND: i32 = 1004;
const TILE_ERROR_NO_STATUS_BAR_SERVICE: i32 = 1005;
/// StatusBarManager.NAV_BAR_MODE_DEFAULT / NAV_BAR_MODE_KIDS.
const NAV_BAR_MODE_DEFAULT: i32 = 0;
const NAV_BAR_MODE_KIDS: i32 = 1;

/// The permission a method enforces first.
#[derive(Clone, Copy)]
enum Gate {
    /// enforceStatusBar.
    StatusBar,
    /// enforceStatusBarOrShell: the shell uid passes.
    StatusBarOrShell,
    /// enforceExpandStatusBar.
    Expand,
    /// enforceStatusBarService.
    StatusBarService,
    /// enforceBiometricDialog.
    BiometricDialog,
    /// enforceControlDeviceStatePermission.
    ControlDeviceState,
}

struct StatusBarService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    uids: UidViews,
}

impl Interface for StatusBarService {}

fn thrown(method: &str, code: ExceptionCode, message: Option<String>) -> Status {
    atl_diag::refused(INTERFACE, method);
    Status::new_exception_str(code, message)
}

fn non_null<T>(method: &str, value: Option<T>) -> binder::Result<T> {
    value.ok_or_else(|| thrown(method, ExceptionCode::NULL_POINTER, None))
}

/// The tail every bar-only method shares: `mBar` is null, so the body after the checks does nothing.
fn no_bar(method: &str) -> binder::Result<()> {
    atl_diag::answered(INTERFACE, &format!("{method} (no status bar)"));
    Ok(())
}

/// A body that keeps state or calls another system service, which this service does not carry.
fn unimplemented<T>(method: &str) -> binder::Result<T> {
    atl_diag::unimplemented_api!(&format!("{INTERFACE}.{method}"));
    Err(StatusCode::UNKNOWN_TRANSACTION.into())
}

impl StatusBarService {
    /// Context.enforceCallingOrSelfPermission(permission, TAG).
    fn enforce_one(&self, method: &str, uid: u32, permission: &str) -> binder::Result<()> {
        if self.permissions.holds(uid, &[permission], false) {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            Some(format!(
                "{TAG}: Neither user {uid} nor current process has {permission}."
            )),
        ))
    }

    fn enforce(&self, method: &str, gate: Gate) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let permission = match gate {
            Gate::StatusBarOrShell if uid == permission::SHELL_UID => return Ok(()),
            Gate::StatusBar | Gate::StatusBarOrShell => STATUS_BAR,
            Gate::Expand => EXPAND_STATUS_BAR,
            Gate::StatusBarService => STATUS_BAR_SERVICE,
            Gate::BiometricDialog => MANAGE_BIOMETRIC_DIALOG,
            Gate::ControlDeviceState => CONTROL_DEVICE_STATE,
        };
        self.enforce_one(method, uid, permission)
    }

    /// A bar-only method: its permission check, then nothing.
    fn gated(&self, method: &str, gate: Gate) -> binder::Result<()> {
        self.enforce(method, gate)?;
        no_bar(method)
    }

    /// A method with state or a delegate behind its check.
    fn gated_unimplemented<T>(&self, method: &str, gate: Gate) -> binder::Result<T> {
        self.enforce(method, gate)?;
        unimplemented(method)
    }

    /// checkCanCollapseStatusBar: an app targeting S or later needs STATUS_BAR; older ones EXPAND_STATUS_BAR unless they hold STATUS_BAR. Its `false` (an old app that cannot close system dialogs) and `true` both end in the null bar, so only the permission outcome shows.
    fn can_collapse(&self, method: &str) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        if self.target_sdk(uid).is_none_or(|sdk| sdk >= VERSION_S) {
            return self.enforce_one(method, uid, STATUS_BAR);
        }
        if self.permissions.holds(uid, &[STATUS_BAR], false) {
            return Ok(());
        }
        self.enforce_one(method, uid, EXPAND_STATUS_BAR)
    }

    /// The target SDK of the app behind `uid` (CompatChanges.isChangeEnabled's input); None = no package (root, system), for which a change counts as enabled.
    fn target_sdk(&self, uid: u32) -> Option<i32> {
        self.packages
            .snapshot()
            .by_app_id(permission::app_id(uid))
            .next()
            .map(|r| r.app().target_sdk_version)
    }

    /// PackageManagerInternal.getPackageUid(package, 0, userId): -1 for an unknown package or user, so the app-id comparison of checkCallingUidPackage fails.
    fn check_calling_uid_package(
        &self,
        method: &str,
        package: &str,
        calling_uid: u32,
        user_id: i32,
    ) -> binder::Result<()> {
        let package_uid = (user_id == CURRENT_USER)
            .then(|| self.packages.snapshot().by_name(package).map(|r| r.uid))
            .flatten();
        if package_uid.is_some_and(|u| permission::app_id(u) == permission::app_id(calling_uid)) {
            return Ok(());
        }
        Err(thrown(
            method,
            ExceptionCode::SECURITY,
            Some(format!(
                "Package {package} does not belong to the calling uid {calling_uid}"
            )),
        ))
    }

    /// isComponentValidTileService + `serviceInfo.exported`: an enabled service of the component's package that demands BIND_QUICK_SETTINGS_TILE and is exported. An explicit component is not matched against intent filters (queryIntentServices with a component).
    fn valid_tile_service(&self, component: &ComponentName) -> bool {
        let packages = self.packages.snapshot();
        let Some(record) = packages.by_name(&component.package) else {
            return false;
        };
        packages
            .service_info(permission::SYSTEM_UID, record, &component.class, 0)
            .is_some_and(|s| {
                s.permission.as_deref() == Some(BIND_QUICK_SETTINGS_TILE) && s.component.exported
            })
    }

    /// ActivityManagerInternal.getUidProcessState(uid) -> importance == IMPORTANCE_FOREGROUND.
    fn is_foreground(&self, uid: u32) -> bool {
        (self.uids)(uid)
            .state
            .is_some_and(|s| running_processes::importance(s) == IMPORTANCE_FOREGROUND)
    }
}

/// callback.onTileRequest(code); a dead callback is logged and ignored.
fn answer_tile(callback: &Strong<dyn IAddTileResultCallback>, code: i32) {
    atl_diag::answered(INTERFACE, &format!("requestAddTile -> {code}"));
    if callback.onTileRequest(code).is_err() {
        atl_diag::refused(INTERFACE, "requestAddTile (callback gone)");
    }
}

impl IStatusBarService for StatusBarService {
    fn r#expandNotificationsPanel(&self) -> binder::Result<()> {
        self.gated("expandNotificationsPanel", Gate::Expand)
    }

    fn r#collapsePanels(&self) -> binder::Result<()> {
        self.can_collapse("collapsePanels")?;
        no_bar("collapsePanels")
    }

    fn r#togglePanel(&self) -> binder::Result<()> {
        self.can_collapse("togglePanel")?;
        no_bar("togglePanel")
    }

    fn r#disable(
        &self,
        _what: i32,
        _token: Option<&SpIBinder>,
        _pkg: Option<&str>,
    ) -> binder::Result<()> {
        self.gated_unimplemented("disable", Gate::StatusBar)
    }

    fn r#disableForUser(
        &self,
        _what: i32,
        _token: Option<&SpIBinder>,
        _pkg: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<()> {
        self.gated_unimplemented("disableForUser", Gate::StatusBar)
    }

    fn r#disable2(
        &self,
        _what: i32,
        _token: Option<&SpIBinder>,
        _pkg: Option<&str>,
    ) -> binder::Result<()> {
        self.gated_unimplemented("disable2", Gate::StatusBar)
    }

    fn r#disable2ForUser(
        &self,
        _what: i32,
        _token: Option<&SpIBinder>,
        _pkg: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<()> {
        self.gated_unimplemented("disable2ForUser", Gate::StatusBar)
    }

    /// No disable record exists (disable is not served): `{0, 0}`.
    fn r#getDisableFlags(
        &self,
        _token: Option<&SpIBinder>,
        _user_id: i32,
    ) -> binder::Result<Option<Vec<i32>>> {
        self.enforce("getDisableFlags", Gate::StatusBar)?;
        atl_diag::answered(INTERFACE, "getDisableFlags (no record)");
        Ok(Some(vec![0, 0]))
    }

    fn r#setIcon(
        &self,
        _slot: Option<&str>,
        _icon_package: Option<&str>,
        _icon_id: i32,
        _icon_level: i32,
        _content_description: Option<&str>,
    ) -> binder::Result<()> {
        self.gated_unimplemented("setIcon", Gate::StatusBar)
    }

    fn r#setIconVisibility(&self, _slot: Option<&str>, _visible: bool) -> binder::Result<()> {
        self.gated_unimplemented("setIconVisibility", Gate::StatusBar)
    }

    fn r#removeIcon(&self, _slot: Option<&str>) -> binder::Result<()> {
        self.gated_unimplemented("removeIcon", Gate::StatusBar)
    }

    fn r#setImeWindowStatus(
        &self,
        _display_id: i32,
        _vis: i32,
        _back_disposition: i32,
        _show_ime_switcher: bool,
    ) -> binder::Result<()> {
        self.gated_unimplemented("setImeWindowStatus", Gate::StatusBar)
    }

    fn r#expandSettingsPanel(&self, _sub_panel: Option<&str>) -> binder::Result<()> {
        self.gated("expandSettingsPanel", Gate::Expand)
    }

    fn r#onPanelRevealed(
        &self,
        _clear_notification_effects: bool,
        _num_items: i32,
    ) -> binder::Result<()> {
        self.gated_unimplemented("onPanelRevealed", Gate::StatusBarService)
    }

    fn r#onPanelHidden(&self) -> binder::Result<()> {
        self.gated_unimplemented("onPanelHidden", Gate::StatusBarService)
    }

    fn r#clearNotificationEffects(&self) -> binder::Result<()> {
        self.gated_unimplemented("clearNotificationEffects", Gate::StatusBarService)
    }

    fn r#onNotificationError(
        &self,
        _pkg: Option<&str>,
        _tag: Option<&str>,
        _id: i32,
        _uid: i32,
        _initial_pid: i32,
        _message: Option<&str>,
        _user_id: i32,
    ) -> binder::Result<()> {
        self.gated_unimplemented("onNotificationError", Gate::StatusBarService)
    }

    fn r#onClearAllNotifications(&self, _user_id: i32) -> binder::Result<()> {
        self.gated_unimplemented("onClearAllNotifications", Gate::StatusBarService)
    }

    fn r#onNotificationExpansionChanged(
        &self,
        _key: Option<&str>,
        _user_action: bool,
        _expanded: bool,
        _notification_location: i32,
    ) -> binder::Result<()> {
        self.gated_unimplemented("onNotificationExpansionChanged", Gate::StatusBarService)
    }

    fn r#onNotificationDirectReplied(&self, _key: Option<&str>) -> binder::Result<()> {
        self.gated_unimplemented("onNotificationDirectReplied", Gate::StatusBarService)
    }

    fn r#onNotificationSmartSuggestionsAdded(
        &self,
        _key: Option<&str>,
        _smart_reply_count: i32,
        _smart_action_count: i32,
        _generated_by_asssistant: bool,
        _edit_before_sending: bool,
    ) -> binder::Result<()> {
        self.gated_unimplemented(
            "onNotificationSmartSuggestionsAdded",
            Gate::StatusBarService,
        )
    }

    fn r#onNotificationSettingsViewed(&self, _key: Option<&str>) -> binder::Result<()> {
        self.gated_unimplemented("onNotificationSettingsViewed", Gate::StatusBarService)
    }

    fn r#onNotificationBubbleChanged(
        &self,
        _key: Option<&str>,
        _is_bubble: bool,
        _flags: i32,
    ) -> binder::Result<()> {
        self.gated_unimplemented("onNotificationBubbleChanged", Gate::StatusBarService)
    }

    fn r#onBubbleMetadataFlagChanged(&self, _key: Option<&str>, _flags: i32) -> binder::Result<()> {
        self.gated_unimplemented("onBubbleMetadataFlagChanged", Gate::StatusBarService)
    }

    fn r#hideCurrentInputMethodForBubbles(&self, _display_id: i32) -> binder::Result<()> {
        self.gated_unimplemented("hideCurrentInputMethodForBubbles", Gate::StatusBarService)
    }

    fn r#clearInlineReplyUriPermissions(&self, _key: Option<&str>) -> binder::Result<()> {
        self.gated_unimplemented("clearInlineReplyUriPermissions", Gate::StatusBarService)
    }

    fn r#onGlobalActionsShown(&self) -> binder::Result<()> {
        self.gated_unimplemented("onGlobalActionsShown", Gate::StatusBarService)
    }

    fn r#onGlobalActionsHidden(&self) -> binder::Result<()> {
        self.gated_unimplemented("onGlobalActionsHidden", Gate::StatusBarService)
    }

    fn r#shutdown(&self) -> binder::Result<()> {
        self.gated_unimplemented("shutdown", Gate::StatusBarService)
    }

    fn r#reboot(&self, _safe_mode: bool) -> binder::Result<()> {
        self.gated_unimplemented("reboot", Gate::StatusBarService)
    }

    fn r#restart(&self) -> binder::Result<()> {
        self.gated_unimplemented("restart", Gate::StatusBarService)
    }

    fn r#addTile(&self, _tile: Option<&ComponentName>) -> binder::Result<()> {
        self.gated("addTile", Gate::StatusBarOrShell)
    }

    fn r#remTile(&self, _tile: Option<&ComponentName>) -> binder::Result<()> {
        self.gated("remTile", Gate::StatusBarOrShell)
    }

    fn r#clickTile(&self, _tile: Option<&ComponentName>) -> binder::Result<()> {
        self.gated("clickTile", Gate::StatusBarOrShell)
    }

    /// handleSystemKey is not served, so no key was ever recorded.
    fn r#getLastSystemKey(&self) -> binder::Result<i32> {
        self.enforce("getLastSystemKey", Gate::StatusBar)?;
        atl_diag::answered(INTERFACE, "getLastSystemKey (no key recorded)");
        Ok(0)
    }

    /// No permission check: AOSP runs enforceValidCallingUser only, a no-op without visible background users.
    fn r#showPinningEnterExitToast(&self, _entering: bool) -> binder::Result<()> {
        no_bar("showPinningEnterExitToast")
    }

    fn r#showPinningEscapeToast(&self) -> binder::Result<()> {
        no_bar("showPinningEscapeToast")
    }

    fn r#onBiometricAuthenticated(&self, _modality: i32) -> binder::Result<()> {
        self.gated("onBiometricAuthenticated", Gate::BiometricDialog)
    }

    fn r#onBiometricHelp(&self, _modality: i32, _message: Option<&str>) -> binder::Result<()> {
        self.gated("onBiometricHelp", Gate::BiometricDialog)
    }

    fn r#onBiometricError(
        &self,
        _modality: i32,
        _error: i32,
        _vendor_code: i32,
    ) -> binder::Result<()> {
        self.gated("onBiometricError", Gate::BiometricDialog)
    }

    fn r#hideAuthenticationDialog(&self, _request_id: i64) -> binder::Result<()> {
        self.gated("hideAuthenticationDialog", Gate::BiometricDialog)
    }

    fn r#showInattentiveSleepWarning(&self) -> binder::Result<()> {
        self.gated("showInattentiveSleepWarning", Gate::StatusBarService)
    }

    fn r#dismissInattentiveSleepWarning(&self, _animated: bool) -> binder::Result<()> {
        self.gated("dismissInattentiveSleepWarning", Gate::StatusBarService)
    }

    /// No permission check; the tracing flag only changes when a bar answers.
    fn r#startTracing(&self) -> binder::Result<()> {
        no_bar("startTracing")
    }

    fn r#stopTracing(&self) -> binder::Result<()> {
        no_bar("stopTracing")
    }

    fn r#isTracing(&self) -> binder::Result<bool> {
        atl_diag::answered(INTERFACE, "isTracing (no bar: false)");
        Ok(false)
    }

    fn r#suppressAmbientDisplay(&self, _suppress: bool) -> binder::Result<()> {
        self.gated("suppressAmbientDisplay", Gate::StatusBarService)
    }

    /// requestTileServiceListeningState: an app targeting past S_V2 must name its own package and (past TIRAMISU, else IllegalArgumentException) the current user; without a bar nothing listens.
    fn r#requestTileServiceListeningState(
        &self,
        component_name: Option<&ComponentName>,
        user_id: i32,
    ) -> binder::Result<()> {
        const METHOD: &str = "requestTileServiceListeningState";
        let component = non_null(METHOD, component_name)?;
        let uid = ThreadState::get_calling_uid();
        let sdk = self.target_sdk(uid);
        if sdk.is_none_or(|s| s > VERSION_S_V2) {
            let user = incoming_user(&self.permissions, METHOD, uid, user_id)?;
            self.check_calling_uid_package(METHOD, &component.package, uid, user)?;
            if user != CURRENT_USER {
                if sdk.is_none_or(|s| s > VERSION_TIRAMISU) {
                    return no_bar(METHOD);
                }
                return Err(thrown(
                    METHOD,
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    Some(format!("User {user} is not the current user.")),
                ));
            }
        }
        no_bar(METHOD)
    }

    /// requestAddTile: each check that fails answers through the callback; a valid request would go to the bar, which is not there.
    fn r#requestAddTile(
        &self,
        component_name: Option<&ComponentName>,
        label: Option<&CharSequence>,
        icon: Option<&Icon>,
        user_id: i32,
        callback: Option<&Strong<dyn IAddTileResultCallback>>,
    ) -> binder::Result<()> {
        const METHOD: &str = "requestAddTile";
        let component = non_null(METHOD, component_name)?;
        let callback = non_null(METHOD, callback)?;
        // the proxy callback and the bar request take the label and icon; their @NonNull null would throw there
        non_null(METHOD, label)?;
        non_null(METHOD, icon)?;
        let uid = ThreadState::get_calling_uid();
        incoming_user(&self.permissions, METHOD, uid, user_id)?;
        self.check_calling_uid_package(METHOD, &component.package, uid, user_id)?;
        if user_id != CURRENT_USER {
            answer_tile(callback, TILE_ERROR_NOT_CURRENT_USER);
            return Ok(());
        }
        if !self.valid_tile_service(component) {
            answer_tile(callback, TILE_ERROR_BAD_COMPONENT);
            return Ok(());
        }
        if !self.is_foreground(uid) {
            answer_tile(callback, TILE_ERROR_APP_NOT_IN_FOREGROUND);
            return Ok(());
        }
        answer_tile(callback, TILE_ERROR_NO_STATUS_BAR_SERVICE);
        Ok(())
    }

    /// No request is ever pending; the bar half of the cancel has no bar.
    fn r#cancelRequestAddTile(&self, _package_name: Option<&str>) -> binder::Result<()> {
        self.gated("cancelRequestAddTile", Gate::StatusBar)
    }

    /// setNavBarMode: its checks and argument validation, then the Secure setting and overlay it writes are not carried.
    fn r#setNavBarMode(&self, nav_bar_mode: i32) -> binder::Result<()> {
        self.enforce("setNavBarMode", Gate::StatusBar)?;
        if nav_bar_mode != NAV_BAR_MODE_DEFAULT && nav_bar_mode != NAV_BAR_MODE_KIDS {
            return Err(thrown(
                "setNavBarMode",
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("Supplied navBarMode not supported: {nav_bar_mode}")),
            ));
        }
        unimplemented("setNavBarMode")
    }

    fn r#getNavBarMode(&self) -> binder::Result<i32> {
        self.gated_unimplemented("getNavBarMode", Gate::StatusBar)
    }

    fn r#showRearDisplayDialog(&self, _current_base_state: i32) -> binder::Result<()> {
        self.gated("showRearDisplayDialog", Gate::ControlDeviceState)
    }
}

/// The `statusbar` binder, for `addService`.
pub fn new_binder(
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    uids: UidViews,
) -> SpIBinder {
    BnStatusBarService::new_binder(
        StatusBarService {
            packages,
            permissions,
            uids,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uid_state::UidView;

    const APP: &str = "org.app";

    fn service() -> (StatusBarService, u32) {
        let app = crate::packages::fixture::record(APP);
        let uid = app.uid;
        let table = Arc::new(PackageTable::new(crate::packages::Packages::new(
            vec![app],
            std::collections::BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        let uids: UidViews = Arc::new(|_| UidView {
            state: None,
            top_since: None,
            restricted_since: None,
            now: 0,
        });
        (
            StatusBarService {
                packages: table,
                permissions,
                uids,
            },
            uid,
        )
    }

    /// checkCallingUidPackage: the caller names its own package for the current user; another package, an unknown one or another user is SecurityException.
    #[test]
    fn a_package_must_belong_to_the_caller() {
        let (s, uid) = service();
        s.check_calling_uid_package("m", APP, uid, CURRENT_USER)
            .expect("own package");
        for (package, user) in [
            ("android", CURRENT_USER),
            ("org.none", CURRENT_USER),
            (APP, 10),
        ] {
            let e = s
                .check_calling_uid_package("m", package, uid, user)
                .expect_err("not the caller package");
            assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
        }
    }

    /// enforceCallingOrSelfPermission: an app without STATUS_BAR is refused with AOSP message; root and system have no package, so a change counts as enabled (no target SDK).
    #[test]
    fn an_app_without_the_permission_is_refused() {
        let (s, uid) = service();
        let e = s
            .enforce_one("m", uid, STATUS_BAR)
            .expect_err("no STATUS_BAR");
        assert_eq!(e.exception_code(), ExceptionCode::SECURITY);
        assert!(e.get_description().contains(
            "StatusBarManagerService: Neither user 10001 nor current process has android.permission.STATUS_BAR."
        ));
        assert!(s.target_sdk(uid).is_some());
        assert_eq!(s.target_sdk(permission::SYSTEM_UID), None);
    }
}
