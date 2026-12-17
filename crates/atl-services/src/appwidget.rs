// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `appwidget` service (Context.APPWIDGET_SERVICE, IAppWidgetService) as AppWidgetServiceImpl answers it on a device with no widget host: without it AppWidgetManager.getInstance is null, and callers that do not expect that die (Play).
//! AOSP's `config_enableAppWidgetService` path (java/overlay): SystemServer starts the service and AppWidgetHost binds it, while FEATURE_APP_WIDGETS is not declared, since nothing renders a widget.
//! State: no provider is listed and nothing is bound, so ids are handed out, bindAppWidgetId finds no provider, and getAppWidgetIds and startListening are empty. Every other method is not implemented (the stub's UNKNOWN_TRANSACTION, counted).
//! Not modelled: providers are not parsed (getInstalledProvidersForProfile); hosts and ids are not kept, so ids restart at each atld run (AOSP reloads them from appwidgets.xml).

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use atl_aidl::aidl::com::android::internal::appwidget::IAppWidgetHost::IAppWidgetHost;
use atl_aidl::aidl::com::android::internal::appwidget::IAppWidgetService::{
    BnAppWidgetService, IAppWidgetService,
};
use atl_parcelables::android::content::ComponentName;
use atl_parcelables::android::content::pm::ParceledListSlice;
use atl_parcelables::android::os::Bundle;
use atl_services_types::permission;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::packages::{PackageTable, Permissions};

/// The name the answers are counted under (`atl_diag::answered`).
const INTERFACE: &str = "IAppWidgetService";
/// android.permission.BIND_APPWIDGET (signature|privileged).
const BIND_APPWIDGET: &str = "android.permission.BIND_APPWIDGET";
/// AppWidgetManager.INVALID_APPWIDGET_ID.
const INVALID_APPWIDGET_ID: i32 = 0;

struct AppWidgetService {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    /// mNextAppWidgetIds for the one user: AOSP seeds it with INVALID_APPWIDGET_ID + 1 and increments before handing out (allocateAppWidgetId, incrementAndGetAppWidgetIdLocked).
    last_id: AtomicI32,
}

impl Interface for AppWidgetService {}

/// A null argument AOSP dereferences.
fn non_null<T>(v: Option<T>) -> binder::Result<T> {
    v.ok_or_else(|| Status::new_exception(ExceptionCode::NULL_POINTER, None))
}

/// SecurityPolicy.isEnabledGroupProfile: one user, so only the caller's own.
fn own_profile(caller: u32, profile: i32) -> bool {
    u32::try_from(profile).is_ok_and(|p| p == permission::user_id(caller))
}

impl AppWidgetService {
    /// SecurityPolicy.enforceCallFromPackage (AppOpsManager.checkPackage); the caller's uid.
    fn caller_in(&self, package: Option<&str>) -> binder::Result<u32> {
        let caller = ThreadState::get_calling_uid();
        self.packages.snapshot().check_package(caller, package)?;
        Ok(caller)
    }
}

impl IAppWidgetService for AppWidgetService {
    /// No widget is bound to any host, so no pending update exists.
    fn r#startListening(
        &self,
        _host: Option<&Strong<dyn IAppWidgetHost>>,
        calling_package: Option<&str>,
        _host_id: i32,
        app_widget_ids: Option<&[i32]>,
    ) -> binder::Result<Option<ParceledListSlice>> {
        self.caller_in(calling_package)?;
        non_null(app_widget_ids)?;
        atl_diag::answered(INTERFACE, "startListening (nothing bound)");
        Ok(Some(ParceledListSlice::default()))
    }

    fn r#allocateAppWidgetId(
        &self,
        calling_package: Option<&str>,
        _host_id: i32,
    ) -> binder::Result<i32> {
        self.caller_in(calling_package)?;
        atl_diag::answered(INTERFACE, "allocateAppWidgetId");
        Ok(self.last_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1))
    }

    /// False for a caller without BIND_APPWIDGET (setBindAppWidgetPermission's allowlist is not implemented, so empty), and for every provider, none being listed.
    fn r#bindAppWidgetId(
        &self,
        calling_package: Option<&str>,
        _app_widget_id: i32,
        provider_profile_id: i32,
        provider: Option<&ComponentName>,
        _options: Option<&Bundle>,
    ) -> binder::Result<bool> {
        let caller = self.caller_in(calling_package)?;
        if !own_profile(caller, provider_profile_id) {
            return Ok(false);
        }
        non_null(provider)?;
        if self.permissions.check(caller, Some(BIND_APPWIDGET)) {
            // AOSP binds a manifest provider here.
            atl_diag::count(
                atl_diag::DIVERGENCE,
                &format!("{INTERFACE}.bindAppWidgetId"),
                Some("providers not parsed: false"),
            );
        }
        atl_diag::answered(INTERFACE, "bindAppWidgetId (no provider: false)");
        Ok(false)
    }

    /// Accepts: an app is told nothing provides widgets, its own `<appwidget-provider>` receivers included, until the manifests' providers are parsed into AppWidgetProviderInfo. AOSP lists them with no widget placed.
    fn r#getInstalledProvidersForProfile(
        &self,
        _category_filter: i32,
        profile_id: i32,
        _package_name: Option<&str>,
    ) -> binder::Result<Option<ParceledListSlice>> {
        if !own_profile(ThreadState::get_calling_uid(), profile_id) {
            return Ok(None);
        }
        atl_diag::count(
            atl_diag::DIVERGENCE,
            &format!("{INTERFACE}.getInstalledProvidersForProfile"),
            Some("providers not parsed: empty"),
        );
        Ok(Some(ParceledListSlice::default()))
    }

    /// A provider's own ids: none is bound.
    fn r#getAppWidgetIds(
        &self,
        provider: Option<&ComponentName>,
    ) -> binder::Result<Option<Vec<i32>>> {
        self.caller_in(Some(&non_null(provider)?.package))?;
        atl_diag::answered(INTERFACE, "getAppWidgetIds (nothing bound)");
        Ok(Some(Vec::new()))
    }
}

pub fn new_binder(packages: Arc<PackageTable>, permissions: Arc<Permissions>) -> SpIBinder {
    BnAppWidgetService::new_binder(
        AppWidgetService {
            packages,
            permissions,
            last_id: AtomicI32::new(INVALID_APPWIDGET_ID + 1),
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
