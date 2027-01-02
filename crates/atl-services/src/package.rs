// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/services/core/java/com/android/server/pm/ComputerEngine.java, frameworks/base/services/core/java/com/android/server/pm/PackageManagerService.java, frameworks/base/services/core/java/com/android/server/pm/IPackageManagerBase.java, frameworks/base/services/core/java/com/android/server/pm/parsing/PackageInfoUtils.java
//! IPackageManager, subset: getApplicationInfo, getPackageInfo, getActivityInfo, getServiceInfo, getProviderInfo, resolveContentProvider, hasSystemFeature, getSystemAvailableFeatures, getSystemSharedLibraryNames, getPackagesForUid, notifyDexLoad,
//! getInstrumentationInfoAsUser, queryInstrumentationAsUser, checkSignatures, queryIntentServices, queryIntentActivities, resolveIntent, requestPackageChecksums, getInstallerPackageName, setInstallerPackageName, getInstallSourceInfo,
//! setComponentEnabledSetting, getComponentEnabledSetting, getApplicationEnabledSetting (user 0's state: crate::package_state), queryProperty, isDeviceUpgrading, getSetupWizardPackageName,
//! getSdkSandboxPackageName, register/unregisterPackageMonitorCallback (crate::package_monitor). Every other method is counted unimplemented (counters).
//! Every answer is a clone of the installer's PackageInfo (crate::packages) cut to the caller's flags: GET_META_DATA, MATCH_DISABLED_COMPONENTS, and getPackageInfo's GET_<component> / GET_PERMISSIONS.
//! One user (0): a userId other than 0 is a user that does not exist. `sharedLibraryFiles` is always filled (ActivityManagerService's STOCK_PM_FLAGS asks for it on every app path).

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atl_aidl::aidl::android::content::pm::IOnChecksumsReadyListener::IOnChecksumsReadyListener;
use atl_aidl::aidl::android::content::pm::IPackageInstaller::IPackageInstaller;
use atl_aidl::aidl::android::content::pm::IPackageManager::{EnforcePermission, IPackageManager};
use atl_aidl::aidl::android::os::IRemoteCallback::IRemoteCallback;
use atl_parcelables::android::content::pm::{
    ActivityInfo, ApplicationInfo, FeatureInfo, InstallSourceInfo, InstrumentationInfo,
    PackageInfo, PackageManager_ComponentEnabledSetting, PackageManager_Property,
    ParceledListSlice, ProviderInfo, ServiceInfo,
};
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::codecs::android::content::pm::PackageInfo::{
    PublicKeyValue, Signature, SigningDetails,
};
use atl_parcelables::codecs::android::content::pm::ResolveInfo::{ResolveInfo, Resolved};
use atl_services_types::installer_output::Kind;

use crate::activity::{filter_of, intent_key};
use crate::broadcast::{
    self, FLAG_RECEIVER_REGISTERED_ONLY, FLAG_RECEIVER_REGISTERED_ONLY_BEFORE_BOOT,
};
use crate::install_source::Signing;
use crate::package_monitor::PackageMonitors;
use crate::packages::FLAG_SYSTEM;
use atl_parcelables::parts::{ComponentInfo, SharedLibraryInfo};
use atl_services_types::permission;
use atl_services_types::system_config::Features;
use binder::{ExceptionCode, Interface, Status, ThreadState};

use crate::package_state::{
    COMPONENT_ENABLED_STATE_DEFAULT, COMPONENT_ENABLED_STATE_DISABLED,
    COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED, COMPONENT_ENABLED_STATE_DISABLED_USER,
    COMPONENT_ENABLED_STATE_ENABLED, MATCH_DISABLED_UNTIL_USED_COMPONENTS,
};
use crate::packages::{GET_META_DATA, PackageRecord, PackageTable, Packages, Permissions};
use crate::shell_command::run_package;
use atl_services_types::packages::LibraryNode;

const INSTALL_PACKAGES: &str = "android.permission.INSTALL_PACKAGES";
/// Build.VERSION_CODES.Q
const VERSION_CODES_Q: i32 = 29;
/// The only user (UserHandle.USER_SYSTEM).
pub(crate) const USER_SYSTEM: i32 = 0;
/// SharedLibraryInfo.TYPE_BUILTIN and VERSION_UNDEFINED (SharedLibraryInfo.java:60, :92).
const SHARED_LIBRARY_TYPE_BUILTIN: i32 = 0;
const SHARED_LIBRARY_VERSION_UNDEFINED: i64 = -1;
/// PackageManager.SIGNATURE_MATCH, NEITHER_SIGNED, FIRST_NOT_SIGNED, SECOND_NOT_SIGNED, NO_MATCH, UNKNOWN_PACKAGE (PackageManager.java:1480-1510).
const SIGNATURE_MATCH: i32 = 0;
const SIGNATURE_NEITHER_SIGNED: i32 = 1;
const SIGNATURE_FIRST_NOT_SIGNED: i32 = -1;
const SIGNATURE_SECOND_NOT_SIGNED: i32 = -2;
const SIGNATURE_NO_MATCH: i32 = -3;
const SIGNATURE_UNKNOWN_PACKAGE: i32 = -4;
/// PackageManager.GET_SIGNATURES, GET_SIGNING_CERTIFICATES (PackageManager.java:1084, :1309).
pub const GET_SIGNATURES: i64 = 0x40;
/// ApplicationInfo.FLAG_INSTALLED (1 << 23).
pub const FLAG_INSTALLED: i32 = 1 << 23;
const GET_SIGNING_CERTIFICATES: i64 = 0x0800_0000;
/// PackageManager.GET_ACTIVITIES, GET_RECEIVERS, GET_SERVICES, GET_PROVIDERS, GET_INSTRUMENTATION, GET_PERMISSIONS (PackageManager.java): what PackageInfoCommonUtils.generate copies.
const GET_ACTIVITIES: i64 = 0x1;
const GET_RECEIVERS: i64 = 0x2;
const GET_SERVICES: i64 = 0x4;
const GET_PROVIDERS: i64 = 0x8;
const GET_INSTRUMENTATION: i64 = 0x10;
const GET_PERMISSIONS: i64 = 0x1000;
/// PackageInfo.REQUESTED_PERMISSION_GRANTED (1 << 1).
const REQUESTED_PERMISSION_GRANTED: i32 = 1 << 1;
/// ActivityManagerService.STOCK_PM_FLAGS: GET_SHARED_LIBRARY_FILES, the flags AMS reads an app's ApplicationInfo with (bindApplication's, the launch's).
pub const STOCK_PM_FLAGS: i64 = 0x400;
/// PackageManager.GET_RESOLVED_FILTER (:1091; the same bit as GET_SIGNATURES) and MATCH_DEFAULT_ONLY (:1194).
const GET_RESOLVED_FILTER: i64 = 0x40;
pub(crate) const MATCH_DEFAULT_ONLY: i64 = 0x0001_0000;
/// Intent.CATEGORY_DEFAULT.
const CATEGORY_DEFAULT: &str = "android.intent.category.DEFAULT";

/// The ApplicationInfo of `p` for `flags` (PackageInfoUtils.generateApplicationInfo over the stored one): meta-data only with GET_META_DATA, and the shared libraries its `<uses-library>`s and (above targetSdk 30) `<uses-native-library>`s name.
/// `sharedLibraryFiles` (what ComputerEngine fills for GET_SHARED_LIBRARY_FILES, which STOCK_PM_FLAGS always sets): the jars, and a native library's soname (SharedLibrariesImpl.java:508-510 takes every builtin path; LoadedApk.java:594-598 skips the non-.apk ones).
/// `sharedLibraryInfos`: LoadedApk builds the class loaders from it and passes the native names to libnativeloader (LoadedApk.java:1034-1039). A library that names no installed library adds nothing. Not applied: the scan-time
/// PackageBackwardCompatibility.modifySharedLibraries (implicit org.apache.http.legacy / android.test.base for old targetSdk levels).
pub fn application_info(p: &PackageRecord, packages: &Packages, flags: i64) -> ApplicationInfo {
    let mut a = p.app().clone();
    // PackageInfoUtils.updateApplicationInfo: FLAG_INSTALLED from the user state; every record is installed for the one user
    a.flags |= FLAG_INSTALLED;
    // PackageInfoUtils.updateApplicationInfo:398-412: the stored application state sets enabled (DEFAULT keeps the manifest's) and enabledSetting
    let state = packages.user_state().application(p.name());
    match state {
        COMPONENT_ENABLED_STATE_ENABLED => a.enabled = true,
        COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED => {
            a.enabled = flags & MATCH_DISABLED_UNTIL_USED_COMPONENTS != 0;
        }
        COMPONENT_ENABLED_STATE_DISABLED | COMPONENT_ENABLED_STATE_DISABLED_USER => {
            a.enabled = false
        }
        _ => {}
    }
    a.enabled_setting = state;
    if flags & GET_META_DATA == 0 {
        a.item.meta_data = None;
    }
    let libraries = packages.used_libraries(p);
    a.shared_library_files =
        (!libraries.is_empty()).then(|| libraries.iter().map(|l| Some(l.file.clone())).collect());
    a.shared_library_infos =
        (!libraries.is_empty()).then(|| libraries.iter().map(|l| Some(library_info(l))).collect());
    a
}

/// The SharedLibraryInfo of a builtin library (SystemConfig `<library>` or a public native list entry, as PackageManagerService registers it: a path, no package, VERSION_UNDEFINED, TYPE_BUILTIN, isNative).
/// A native one's path is its soname (SharedLibrariesImpl.java:757-761). Its dependencies below it. The declaring package (the platform) is not modelled.
fn library_info(l: &LibraryNode) -> SharedLibraryInfo {
    SharedLibraryInfo {
        path: Some(l.file.clone()),
        name: Some(l.name.clone()),
        version: SHARED_LIBRARY_VERSION_UNDEFINED,
        kind: SHARED_LIBRARY_TYPE_BUILTIN,
        dependencies: (!l.dependencies.is_empty()).then(|| {
            l.dependencies
                .iter()
                .map(|d| Some(library_info(d)))
                .collect()
        }),
        is_native: l.native,
        ..Default::default()
    }
}

/// One answer over `p` for `flags`: its components share one ApplicationInfo (generate*Info takes the one generateApplicationInfo built, as getApplicationInfo builds it for the same flags),
/// built when the first component asks.
pub(crate) struct Answer<'a> {
    p: &'a PackageRecord,
    packages: &'a Packages,
    flags: i64,
    app: OnceCell<Arc<ApplicationInfo>>,
}

impl<'a> Answer<'a> {
    pub(crate) fn new(p: &'a PackageRecord, packages: &'a Packages, flags: i64) -> Self {
        Answer {
            p,
            packages,
            flags,
            app: OnceCell::new(),
        }
    }

    fn app(&self) -> Arc<ApplicationInfo> {
        Arc::clone(
            self.app
                .get_or_init(|| Arc::new(application_info(self.p, self.packages, self.flags))),
        )
    }

    /// The answer's own ApplicationInfo (PackageInfo.applicationInfo): the components' one where a component took it.
    fn into_app(self) -> ApplicationInfo {
        match self.app.into_inner() {
            Some(a) => Arc::unwrap_or_clone(a),
            None => application_info(self.p, self.packages, self.flags),
        }
    }

    /// `c`, a clone of a stored component that [`Packages::enabled`] kept, cut to the flags.
    fn fill(&self, c: &mut ComponentInfo) {
        crate::packages::trim(c, self.flags);
        c.application_info = self.app();
    }

    /// [`Packages::answer`] and the ApplicationInfo; None when filtered out.
    fn cut(&self, c: &mut ComponentInfo) -> Option<()> {
        self.packages.answer(c, self.flags).then_some(())?;
        c.application_info = self.app();
        Some(())
    }
}

/// PackageInfoUtils.generateActivityInfo of `activity` for `flags`. The launch (LaunchActivityItem.info, STOCK_PM_FLAGS) answers with the component whether or not it is enabled: the start
/// already resolved it.
pub fn activity_info(
    p: &PackageRecord,
    packages: &Packages,
    activity: &ActivityInfo,
    flags: i64,
) -> ActivityInfo {
    let mut a = activity.clone();
    let flags = flags | crate::packages::MATCH_DISABLED_COMPONENTS;
    let matched = Answer::new(p, packages, flags).cut(&mut a.component);
    debug_assert!(matched.is_some());
    a
}

/// PackageInfoUtils.generateServiceInfo of `service` for `flags`: what scheduleCreateService carries (ServiceRecord.serviceInfo, resolved by the bind, enabled or not).
pub fn service_info(
    p: &PackageRecord,
    packages: &Packages,
    service: &ServiceInfo,
    flags: i64,
) -> ServiceInfo {
    let mut s = service.clone();
    let flags = flags | crate::packages::MATCH_DISABLED_COMPONENTS;
    let matched = Answer::new(p, packages, flags).cut(&mut s.component);
    debug_assert!(matched.is_some());
    s
}

/// ComputerEngine.queryContentProviders for one package (ContentProviderHelper.generateApplicationProvidersLocked's call): its providers that match `flags` and have an authority in `process`,
/// higher initOrder first (sProviderInitOrderSorter). Equal orders stay in manifest order; AOSP leaves them in its map's order, which no app can rely on.
pub fn process_providers(
    p: &PackageRecord,
    packages: &Packages,
    process: &str,
    flags: i64,
) -> Vec<ProviderInfo> {
    let answer = Answer::new(p, packages, flags);
    let mut list: Vec<ProviderInfo> = p
        .providers()
        .filter(|d| d.authority.is_some() && d.component.process_name.as_deref() == Some(process))
        .filter_map(|d| {
            let mut d = d.clone();
            answer.cut(&mut d.component).map(|()| d)
        })
        .collect();
    list.sort_by_key(|d| std::cmp::Reverse(d.init_order));
    list
}

/// The package name of a result (RESOLVE_PRIORITY_SORTER's last key).
fn result_package(r: &ResolveInfo) -> &str {
    match &r.info {
        Resolved::Activity(a) => a.component.item.package_name.as_deref().unwrap_or_default(),
        Resolved::Service(s) => s.component.item.package_name.as_deref().unwrap_or_default(),
        _ => "",
    }
}

/// ComputerEngine.queryIntentServicesInternal:649 for `caller`: an Intent naming no component but a selector resolves the selector. An explicit component -> its getServiceInfo (visible package,
/// declared, enabled or MATCH_DISABLED_COMPONENTS). Otherwise queryIntentServicesInternalBody:731 over every package `caller` may see, or only `intent.package` (AppsFilter as
/// Packages::visible); each `<service>` `<intent-filter>` that IntentFilter.match accepts (MATCH_DEFAULT_ONLY: only filters with CATEGORY_DEFAULT, IntentResolver.buildResolveList) gives one result
/// per component (ServiceIntentResolver.allowFilterResult), built as newResult:1661 and sorted by ComponentResolver.RESOLVE_PRIORITY_SORTER. Empty, never null, when nothing matches or the user
/// does not exist. Not modelled: instant apps (none are installed), SaferIntentUtils enforcement (aconfig-flag / compat-change gated; null actions already match nothing here).
/// `resolved_type`: the caller's resolvedType; None falls back to the Intent's own type (intent_key).
pub(crate) fn query_intent_services(
    packages: &Packages,
    caller: u32,
    intent: &Intent,
    resolved_type: Option<&str>,
    flags: i64,
    user: i32,
) -> Vec<ResolveInfo> {
    query_intent(
        packages,
        caller,
        intent,
        resolved_type,
        flags,
        user,
        Component::Service,
    )
    .into_iter()
    .map(|(_, r)| r)
    .collect()
}

/// ComputerEngine.queryIntentReceiversInternal for an implicit broadcast: every `<receiver>` of the caller's visible packages whose `<intent-filter>` matches (the same resolver as
/// activities and services, ReceiverIntents), higher priority first, disabled ones dropped (STOCK_PM_FLAGS has no MATCH_DISABLED_COMPONENTS). The stored ResolveInfo gives the
/// receiver's ActivityInfo and the filter's priority (BroadcastController.java:1608-1643 merges on it). Not modelled: instant apps, ComponentResolver's per-user filters beyond user 0.
pub(crate) fn query_intent_receivers(
    packages: &Packages,
    caller: u32,
    intent: &Intent,
    resolved_type: Option<&str>,
    flags: i64,
    user: i32,
) -> Vec<ResolveInfo> {
    query_intent(
        packages,
        caller,
        intent,
        resolved_type,
        flags,
        user,
        Component::Receiver,
    )
    .into_iter()
    .map(|(_, r)| r)
    .collect()
}

/// Which component table a query reads (ComputerEngine's per-kind IntentResolver).
#[derive(Clone, Copy)]
pub(crate) enum Component {
    Activity,
    Receiver,
    Service,
}

impl Component {
    fn kind(self) -> Kind {
        match self {
            Component::Activity => Kind::ActivityIntents,
            Component::Receiver => Kind::ReceiverIntents,
            Component::Service => Kind::ServiceIntents,
        }
    }

    fn classes(self, p: &PackageRecord) -> Vec<&str> {
        fn name(c: &ComponentInfo) -> &str {
            c.item.name.as_deref().unwrap_or_default()
        }
        match self {
            Component::Activity => p.activities().map(|a| name(&a.component)).collect(),
            Component::Receiver => p.receivers().map(|a| name(&a.component)).collect(),
            Component::Service => p.services().map(|s| name(&s.component)).collect(),
        }
    }

    /// get{Activity,Service}Info of `class` in the answer's package, ApplicationInfo filled; None when undeclared or filtered out.
    fn info(self, caller: u32, answer: &Answer<'_>, class: &str) -> Option<Resolved> {
        let Answer {
            p, packages, flags, ..
        } = *answer;
        match self {
            Component::Activity => find_activity_info(answer, class).map(Resolved::Activity),
            Component::Receiver => {
                let mut a = p
                    .receiver(class)
                    .filter(|d| packages.enabled(&d.component, flags))?
                    .clone();
                answer.fill(&mut a.component);
                Some(Resolved::Activity(a))
            }
            Component::Service => {
                let mut s = packages.service_info(caller, p, class, flags)?;
                s.component.application_info = answer.app();
                Some(Resolved::Service(s))
            }
        }
    }
}

/// queryIntent{Activities,Services}InternalBody for one component kind, sorted by RESOLVE_PRIORITY_SORTER; each result paired with ResolveInfo.isDefault (not parcelled; the sort and
/// chooseBestActivity read it). The rules: [`query_intent_services`].
pub(crate) fn query_intent(
    packages: &Packages,
    caller: u32,
    intent: &Intent,
    resolved_type: Option<&str>,
    flags: i64,
    user: i32,
    kind: Component,
) -> Vec<(bool, ResolveInfo)> {
    if user != USER_SYSTEM {
        return Vec::new();
    }
    let intent = match (&intent.component, &intent.selector) {
        (None, Some(selector)) => selector.as_ref(),
        _ => intent,
    };
    if let Some(c) = &intent.component {
        return packages
            .visible(caller, &c.package)
            .and_then(|p| kind.info(caller, &Answer::new(p, packages, flags), &c.class))
            .map(|info| {
                (
                    false,
                    ResolveInfo {
                        info,
                        ..ResolveInfo::default()
                    },
                )
            })
            .into_iter()
            .collect();
    }
    let key = intent_key(intent, resolved_type);
    let default_only = flags & MATCH_DEFAULT_ONLY != 0;
    let mut found: Vec<(bool, ResolveInfo)> = Vec::new();
    for p in packages.all() {
        if intent.package.as_deref().is_some_and(|n| n != p.name())
            || packages.visible(caller, p.name()).is_none()
        {
            continue;
        }
        let answer = Answer::new(p, packages, flags);
        for class in kind.classes(p) {
            for ii in p.intents(kind.kind(), class) {
                let Some(f) = &ii.intent_filter else { continue };
                if default_only
                    && !f
                        .categories
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|c| c == CATEGORY_DEFAULT)
                {
                    continue;
                }
                let Some(m) = broadcast::match_value(&filter_of(f), &key) else {
                    continue;
                };
                let Some(info) = kind.info(caller, &answer, class) else {
                    continue;
                };
                let app_flags = match &info {
                    Resolved::Activity(a) => a.component.application_info.flags,
                    Resolved::Service(s) => s.component.application_info.flags,
                    _ => 0,
                };
                let system = app_flags & FLAG_SYSTEM != 0;
                found.push((
                    ii.has_default,
                    ResolveInfo {
                        info,
                        filter: (flags & GET_RESOLVED_FILTER != 0).then(|| f.clone()),
                        priority: f.priority,
                        r#match: m,
                        label_res: ii.label_res,
                        non_localized_label: ii.non_localized_label.clone(),
                        icon: ii.icon,
                        system,
                        ..ResolveInfo::default()
                    },
                ));
                // allowFilterResult: one result per component, its first matching filter
                break;
            }
        }
    }
    // RESOLVE_PRIORITY_SORTER: priority, preferredOrder (never set), isDefault, match, system descending, then package name; a stable sort keeps manifest order on ties
    found.sort_by(|(da, a), (db, b)| {
        (b.priority, b.preferred_order, *db, b.r#match, b.system)
            .cmp(&(a.priority, a.preferred_order, *da, a.r#match, a.system))
            .then_with(|| result_package(a).cmp(result_package(b)))
    });
    found
}

/// ResolveIntentHelper.resolveIntentInternal + chooseBestActivity:153 over queryIntentActivities: none -> null; one -> it; several -> the first when it differs from the second in priority,
/// preferredOrder or isDefault. A tie is AOSP's ResolverActivity (the chooser), with no preferred activity stored: not modelled, answered null (the caller sees "no activity", never a wrong
/// app) and counted. Not modelled: instant apps, RESOLVE_NON_BROWSER_ONLY (private flag, system callers only), the start path's SaferIntentUtils filter.
pub(crate) fn resolve_activity(
    packages: &Packages,
    caller: u32,
    intent: &Intent,
    resolved_type: Option<&str>,
    flags: i64,
    user: i32,
) -> Option<ResolveInfo> {
    resolve_activity_among(packages, caller, intent, resolved_type, flags, user, |_| {
        true
    })
}

/// [`resolve_activity`] over the candidates whose package `keep` admits.
pub(crate) fn resolve_activity_among(
    packages: &Packages,
    caller: u32,
    intent: &Intent,
    resolved_type: Option<&str>,
    flags: i64,
    user: i32,
    keep: impl Fn(&str) -> bool,
) -> Option<ResolveInfo> {
    let mut query = query_intent(
        packages,
        caller,
        intent,
        resolved_type,
        flags,
        user,
        Component::Activity,
    );
    query.retain(|(_, r)| match &r.info {
        Resolved::Activity(a) => a.component.item.package_name.as_deref().is_none_or(&keep),
        _ => true,
    });
    if query.len() > 1 {
        let ((d0, r0), (d1, r1)) = (&query[0], &query[1]);
        if (r0.priority, r0.preferred_order, d0) == (r1.priority, r1.preferred_order, d1) {
            atl_diag::refused(
                "android.content.pm.IPackageManager",
                "resolveIntent (chooser tie)",
            );
            return None;
        }
    }
    (!query.is_empty()).then(|| query.swap_remove(0).1)
}

/// getActivityInfo after the visibility check: `class` of the answer's package; None for a class it does not declare or a disabled one without MATCH_DISABLED_COMPONENTS.
fn find_activity_info(answer: &Answer<'_>, class: &str) -> Option<ActivityInfo> {
    let mut a = answer.p.activity(class)?.clone();
    answer.cut(&mut a.component)?;
    Some(a)
}

/// The stored list of a PackageInfo field (PackageInfoCommonUtils.generate: a list only under its GET_* flag, null when empty): each entry `keep` admits is cloned, then `answer`ed.
fn listed<T: Clone>(
    asked: bool,
    list: &Option<Vec<Option<T>>>,
    keep: impl Fn(&T) -> bool,
    mut answer: impl FnMut(&mut T),
) -> Option<Vec<Option<T>>> {
    if !asked {
        return None;
    }
    let out: Vec<Option<T>> = list
        .iter()
        .flatten()
        .flatten()
        .filter(|c| keep(c))
        .map(|c| {
            let mut c = c.clone();
            answer(&mut c);
            Some(c)
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

/// The record `caller` may see under `name` in `user` (ComputerEngine.getApplicationInfoInternal:997 `!mUserManager.exists(userId) return null`; visibility per Packages::visible). The snapshot is the caller's.
fn visible<'a>(
    packages: &'a Packages,
    caller: u32,
    name: Option<&str>,
    user: i32,
) -> Option<&'a PackageRecord> {
    if user != USER_SYSTEM {
        return None;
    }
    packages.visible(caller, name?)
}

/// `name`, null when the caller cannot see that package or it is not installed.
fn seen(packages: &Packages, caller: u32, name: &Option<String>) -> Option<String> {
    name.clone()
        .filter(|n| packages.visible(caller, n).is_some())
}

/// ComputerEngine.getInstallSourceInfo:5181-5263 for `p`: each package name the caller cannot see is nulled; an uninstalled initiating package is told to `p` itself only; the originating package needs
/// INSTALL_PACKAGES (`privileged`); the initiating package's signing comes with its name. An adb install's com.android.shell is not installed here, so it reads null.
fn install_source_info(
    packages: &Packages,
    caller: u32,
    privileged: bool,
    p: &PackageRecord,
) -> InstallSourceInfo {
    let s = &p.install_source;
    let initiating = if s.initiating_uninstalled {
        s.initiating
            .clone()
            .filter(|_| packages.is_same_app(p.name(), caller))
    } else {
        seen(packages, caller, &s.initiating)
    };
    InstallSourceInfo {
        initiating_package_signing_info: initiating
            .as_ref()
            .and(s.initiating_signing.as_ref())
            .and_then(parceled_signing),
        initiating_package_name: initiating,
        originating_package_name: seen(packages, caller, &s.originating).filter(|_| privileged),
        installing_package_name: seen(packages, caller, &s.installer),
        update_owner_package_name: seen(packages, caller, &s.update_owner),
        package_source: s.package_source,
    }
}

/// setInstallerPackageName's checks (PackageManagerService :6149-6243): the caller sees both packages and is signed as the new installer and as the present one; with none present it needs
/// INSTALL_PACKAGES (`privileged`), and without it an app above Q is refused, an older one ignored (false).
fn may_set_installer(
    packages: &Packages,
    caller: u32,
    privileged: bool,
    target: Option<&str>,
    installer: Option<&str>,
) -> binder::Result<bool> {
    let unknown = |what: &str, name: Option<&str>| {
        illegal_argument(format!(
            "Unknown {what} package: {}",
            name.unwrap_or("null")
        ))
    };
    let security =
        |message: String| Status::new_exception_str(ExceptionCode::SECURITY, Some(message));
    let p = target
        .and_then(|t| packages.visible(caller, t))
        .ok_or_else(|| unknown("target", target))?;
    let new = installer
        .map(|i| {
            packages
                .visible(caller, i)
                .ok_or_else(|| unknown("installer", installer))
        })
        .transpose()?;
    let own = packages
        .by_app_id(permission::app_id(caller))
        .next()
        .ok_or_else(|| security(format!("Unknown calling UID: {caller}")))?;
    let signed_as_caller = |other: &PackageRecord| {
        compare_signature_arrays(
            own.info.signing_info.as_ref().and_then(signers),
            other.info.signing_info.as_ref().and_then(signers),
        ) == SIGNATURE_MATCH
    };
    if let Some(new) = new.filter(|n| !signed_as_caller(n)) {
        return Err(security(format!(
            "Caller does not have same cert as new installer package {}",
            new.name()
        )));
    }
    let present = p
        .install_source
        .installer
        .as_deref()
        .and_then(|i| packages.by_name(i));
    match present {
        Some(old) if !signed_as_caller(old) => Err(security(format!(
            "Caller does not have same cert as old installer package {}",
            old.name()
        ))),
        Some(_) => Ok(true),
        None if privileged => Ok(true),
        // THROW_EXCEPTION_ON_REQUIRE_INSTALL_PACKAGES_TO_ADD_INSTALLER_PACKAGE, enabled after Q
        None if own.app().target_sdk_version > VERSION_CODES_Q => Err(security(format!(
            "Neither user {caller} nor current process has {INSTALL_PACKAGES}"
        ))),
        None => Ok(false),
    }
}

pub struct PackageManager {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    /// PackageManagerService.mAvailableFeatures: SystemConfig's features (atl_services_types::system_config), read once at start
    features: Features,
    /// `ro.opengles.version` at start (major << 16 | minor; 0 unset): getSystemAvailableFeatures' last entry
    gl_es_version: i32,
    /// PackageManagerService.mInstallerService: getPackageInstaller's one answer (package_installer.rs)
    installer: binder::Strong<dyn IPackageInstaller>,
    sessions: Arc<crate::package_installer::Sessions>,
    /// where setComponentEnabledSetting's broadcasts go, and the ones waiting (DONT_KILL_APP)
    changes: ComponentChanges,
    /// isDeviceUpgrading's answer ([`PackageManager::with_upgrade`])
    upgrading: bool,
}

impl PackageManager {
    pub fn new(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        features: Features,
        gl_es_version: i32,
    ) -> Self {
        let (sessions, installer) =
            crate::package_installer::new(Arc::clone(&packages), Arc::clone(&permissions));
        PackageManager {
            installer,
            sessions,
            packages,
            permissions,
            features,
            gl_es_version,
            changes: ComponentChanges::default(),
            upgrading: false,
        }
    }

    /// PackageManagerService.getSystemAvailableFeatures:5398: every feature, then one entry with only reqGlEsVersion (`ro.opengles.version`, GL_ES_VERSION_UNDEFINED 0 when unset).
    fn system_available_features(&self) -> Vec<FeatureInfo> {
        self.features
            .iter()
            .map(|(name, version)| FeatureInfo {
                name: Some(name.to_owned()),
                version,
                ..FeatureInfo::default()
            })
            .chain(std::iter::once(FeatureInfo {
                req_gl_es_version: self.gl_es_version,
                ..FeatureInfo::default()
            }))
            .collect()
    }

    /// PackageInfoUtils.generate (services, :203-207): the parse's requestedPermissionsFlags (REQUIRED, NEVER_FOR_LOCATION, IMPLICIT) plus REQUESTED_PERMISSION_GRANTED for each one the uid
    /// holds now; the installer's PackageInfoCommonUtils.generate has no permission state to set it from.
    fn requested_flags(&self, p: &PackageRecord) -> Option<Vec<i32>> {
        let names = p.info.requested_permissions.as_deref()?;
        let parsed = p
            .info
            .requested_permissions_flags
            .as_deref()
            .unwrap_or_default();
        Some(
            names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let held = name
                        .as_deref()
                        .is_some_and(|n| self.permissions.granted(p.uid, n));
                    parsed.get(i).copied().unwrap_or(0)
                        | if held {
                            REQUESTED_PERMISSION_GRANTED
                        } else {
                            0
                        }
                })
                .collect(),
        )
    }

    /// IPackageManager.queryIntentServices over the stored packages (query_intent_services).
    fn query_intent_services(
        &self,
        caller: u32,
        intent: &Intent,
        resolved_type: Option<&str>,
        flags: i64,
        user: i32,
    ) -> Vec<ResolveInfo> {
        let packages = self.packages.snapshot();
        query_intent_services(&packages, caller, intent, resolved_type, flags, user)
    }

    /// The getApplicationInfo answer for `caller`: the binder method passes its calling uid, tests pass one (ThreadState needs /dev/binder).
    fn application_info_for(
        &self,
        caller: u32,
        name: Option<&str>,
        flags: i64,
        user: i32,
    ) -> Option<ApplicationInfo> {
        let packages = self.packages.snapshot();
        let p = visible(&packages, caller, name, user)?;
        Some(application_info(p, &packages, flags))
    }

    /// getPackageInfo after the visibility check (PackageInfoCommonUtils.generate over the stored info, cut to `flags`).
    pub fn package_info(
        &self,
        caller: u32,
        packages: &Packages,
        p: &PackageRecord,
        flags: i64,
    ) -> PackageInfo {
        let answer = Answer::new(p, packages, flags);
        let enabled = |c: &ComponentInfo| packages.enabled(c, flags);
        let info = &p.info;
        let asked = |flag: i64| flags & flag != 0;
        let activities = listed(
            asked(GET_ACTIVITIES),
            &info.activities,
            |a| enabled(&a.component),
            |a| answer.fill(&mut a.component),
        );
        let receivers = listed(
            asked(GET_RECEIVERS),
            &info.receivers,
            |a| enabled(&a.component),
            |a| answer.fill(&mut a.component),
        );
        let services = listed(
            asked(GET_SERVICES),
            &info.services,
            |s| packages.service_enabled(caller, p, &s.component, flags),
            |s| answer.fill(&mut s.component),
        );
        let providers = listed(
            asked(GET_PROVIDERS),
            &info.providers,
            |d| enabled(&d.component),
            |d| answer.fill(&mut d.component),
        );
        // every field named: a struct update would copy the stored lists only to drop what the flags did not ask for
        PackageInfo {
            package_name: info.package_name.clone(),
            split_names: info.split_names.clone(),
            version_code: info.version_code,
            version_code_major: info.version_code_major,
            version_name: info.version_name.clone(),
            base_revision_code: info.base_revision_code,
            split_revision_codes: info.split_revision_codes.clone(),
            shared_user_id: info.shared_user_id.clone(),
            shared_user_label: info.shared_user_label,
            application_info: Some(answer.into_app()),
            first_install_time: info.first_install_time,
            last_update_time: info.last_update_time,
            gids: info.gids.clone(),
            activities,
            receivers,
            services,
            providers,
            instrumentation: listed(
                asked(GET_INSTRUMENTATION),
                &info.instrumentation,
                |_| true,
                |_| {},
            ),
            permissions: listed(asked(GET_PERMISSIONS), &info.permissions, |_| true, |_| {}),
            requested_permissions: asked(GET_PERMISSIONS)
                .then(|| info.requested_permissions.clone())
                .flatten(),
            requested_permissions_flags: asked(GET_PERMISSIONS)
                .then(|| self.requested_flags(p))
                .flatten(),
            // the installer's generate asked for both signer forms (PackageInfoCommonUtils.generate:196-219 decides their content); each is kept only under its own flag
            signatures: asked(GET_SIGNATURES)
                .then(|| info.signatures.clone())
                .flatten(),
            install_location: info.install_location,
            is_stub: info.is_stub,
            core_app: info.core_app,
            required_for_all_users: info.required_for_all_users,
            restricted_account_type: info.restricted_account_type.clone(),
            required_account_type: info.required_account_type.clone(),
            overlay_target: info.overlay_target.clone(),
            overlay_category: info.overlay_category.clone(),
            overlay_priority: info.overlay_priority,
            overlay_is_static: info.overlay_is_static,
            compile_sdk_version: info.compile_sdk_version,
            compile_sdk_version_codename: info.compile_sdk_version_codename.clone(),
            signing_info: asked(GET_SIGNING_CERTIFICATES)
                .then(|| info.signing_info.clone())
                .flatten(),
            is_apex: info.is_apex,
            is_active_apex: info.is_active_apex,
            archive_time_millis: info.archive_time_millis,
            apex_package_name: info.apex_package_name.clone(),
        }
    }
}

impl Interface for PackageManager {
    /// `cmd package` through the shell-command hook (AOSP's binary as shell uid 2000): `list packages` from this table (shell_command.rs).
    fn shell_command(
        &self,
        out: &mut dyn Write,
        err: &mut dyn Write,
        args: &[&CStr],
    ) -> std::result::Result<i32, binder::StatusCode> {
        let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
        let args: Vec<&str> = args.iter().map(|a| &**a).collect();
        let packages = self.packages.snapshot();
        Ok(run_package(
            &packages,
            ThreadState::get_calling_uid(),
            &args,
            out,
            err,
        ))
    }
}

impl IPackageManager for PackageManager {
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
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    /// PMS.getPermissionControllerPackageName: the package Packages::permission_controller resolves; null while none is installed (the condition of runtime-permissions P1).
    fn r#getPermissionControllerPackageName(&self) -> binder::Result<Option<String>> {
        let packages = self.packages.snapshot();
        Ok(packages.permission_controller().map(str::to_owned))
    }

    /// ComputerEngine.getApplicationInfo:986: null for a package the caller may not see or that does not exist.
    fn r#getApplicationInfo(
        &self,
        name: Option<&str>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ApplicationInfo>> {
        Ok(self.application_info_for(ThreadState::get_calling_uid(), name, flags, user))
    }

    /// ComputerEngine.getActivityInfoInternal: null for an unknown user, package or class, or a disabled activity without MATCH_DISABLED_COMPONENTS (ApplicationPackageManager then throws
    /// NameNotFoundException).
    fn r#getActivityInfo(
        &self,
        component: Option<&ComponentName>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ActivityInfo>> {
        let Some(c) = component else {
            return Ok(None);
        };
        let packages = self.packages.snapshot();
        Ok(visible(
            &packages,
            ThreadState::get_calling_uid(),
            Some(&c.package),
            user,
        )
        .and_then(|p| find_activity_info(&Answer::new(p, &packages, flags), &c.class)))
    }

    /// IPackageManagerBase.getPackageInstaller:599: mInstallerService, for every caller (instant apps aside, which do not exist here).
    fn r#getPackageInstaller(
        &self,
    ) -> binder::Result<Option<binder::Strong<dyn IPackageInstaller>>> {
        Ok(Some(self.installer.clone()))
    }

    /// ComputerEngine.getReceiverInfo:3810: as getActivityInfo over the package's `<receiver>`s: null for an unknown user, package or class, or a disabled receiver without
    /// MATCH_DISABLED_COMPONENTS (ApplicationPackageManager then throws NameNotFoundException).
    fn r#getReceiverInfo(
        &self,
        component: Option<&ComponentName>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ActivityInfo>> {
        let Some(c) = component else {
            return Ok(None);
        };
        let packages = self.packages.snapshot();
        Ok(visible(
            &packages,
            ThreadState::get_calling_uid(),
            Some(&c.package),
            user,
        )
        .and_then(|p| {
            let mut r = p.receiver(&c.class)?.clone();
            Answer::new(p, &packages, flags).cut(&mut r.component)?;
            Some(r)
        }))
    }

    /// ComputerEngine.getServiceInfo: null for an unknown user, package or class, or a disabled service without MATCH_DISABLED_COMPONENTS; GET_META_DATA keeps the `<service>`'s meta-data
    /// (Firebase's ComponentDiscoveryService lists its registrars there).
    fn r#getServiceInfo(
        &self,
        component: Option<&ComponentName>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ServiceInfo>> {
        let Some(c) = component else {
            return Ok(None);
        };
        let packages = self.packages.snapshot();
        let caller = ThreadState::get_calling_uid();
        Ok(
            visible(&packages, caller, Some(&c.package), user).and_then(|p| {
                let mut s = packages.service_info(caller, p, &c.class, flags)?;
                s.component.application_info = Arc::new(application_info(p, &packages, flags));
                Some(s)
            }),
        )
    }

    /// ComputerEngine.getProviderInfo:4119: null for an unknown user, package or class, and for a disabled provider without MATCH_DISABLED_COMPONENTS.
    fn r#getProviderInfo(
        &self,
        component: Option<&ComponentName>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ProviderInfo>> {
        let Some(c) = component else {
            return Ok(None);
        };
        let packages = self.packages.snapshot();
        Ok(visible(
            &packages,
            ThreadState::get_calling_uid(),
            Some(&c.package),
            user,
        )
        .and_then(|p| {
            let mut d = p.provider(&c.class)?.clone();
            Answer::new(p, &packages, flags).cut(&mut d.component)?;
            Some(d)
        }))
    }

    /// ComputerEngine.resolveContentProvider:4787: the visible provider one of whose `;`-separated authorities is `name`. Not modelled: the `user@authority` form (one user).
    fn r#resolveContentProvider(
        &self,
        name: Option<&str>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ProviderInfo>> {
        let Some(name) = name else {
            return Ok(None);
        };
        let packages = self.packages.snapshot();
        let caller = ThreadState::get_calling_uid();
        Ok(packages.all().iter().find_map(|record| {
            let p = visible(&packages, caller, Some(record.name()), user)?;
            let answer = Answer::new(p, &packages, flags);
            p.providers()
                .filter(|d| {
                    d.authority
                        .as_deref()
                        .is_some_and(|a| a.split(';').any(|one| one == name))
                })
                .find_map(|d| {
                    let mut d = d.clone();
                    answer.cut(&mut d.component).map(|()| d)
                })
        }))
    }

    /// ComputerEngine.getPackageInfo:1581: null as getApplicationInfo; the stored PackageInfo cut to the flags.
    fn r#getPackageInfo(
        &self,
        name: Option<&str>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<PackageInfo>> {
        let packages = self.packages.snapshot();
        let caller = ThreadState::get_calling_uid();
        Ok(visible(&packages, caller, name, user)
            .map(|p| self.package_info(caller, &packages, p, flags)))
    }

    /// PackageManagerService.hasSystemFeature:2954: true when mAvailableFeatures holds `name` at >= `version`; a null name is in no map.
    fn r#hasSystemFeature(&self, name: Option<&str>, version: i32) -> binder::Result<bool> {
        Ok(name.is_some_and(|n| self.features.has(n, version)))
    }

    /// PackageManagerService.getSystemAvailableFeatures:5398 (any caller, instant apps included).
    fn r#getSystemAvailableFeatures(&self) -> binder::Result<Option<ParceledListSlice>> {
        Ok(Some(ParceledListSlice::new(
            self.system_available_features(),
        )))
    }

    /// IPackageManagerBase.getSystemSharedLibraryNames:810: every name of the shared library registry (any caller), null when there is none.
    fn r#getSystemSharedLibraryNames(&self) -> binder::Result<Option<Vec<Option<String>>>> {
        let packages = self.packages.snapshot();
        let names: Vec<_> = packages.libraries().keys().cloned().map(Some).collect();
        Ok((!names.is_empty()).then_some(names))
    }

    /// IPackageManagerBase.queryIntentServices:1094: queryIntentServicesInternal for the calling uid, never null. A null Intent is Java's NullPointerException.
    fn r#queryIntentServices(
        &self,
        intent: Option<&Intent>,
        resolved_type: Option<&str>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let Some(intent) = intent else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("queryIntentServices: null intent"),
            ));
        };
        let caller = ThreadState::get_calling_uid();
        Ok(Some(ParceledListSlice::new(self.query_intent_services(
            caller,
            intent,
            resolved_type,
            flags,
            user,
        ))))
    }

    /// IPackageManagerBase.queryIntentActivities: queryIntentActivitiesInternal for the calling uid (query_intent), never null. A null Intent is Java's NullPointerException.
    fn r#queryIntentActivities(
        &self,
        intent: Option<&Intent>,
        resolved_type: Option<&str>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let Some(intent) = intent else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("queryIntentActivities: null intent"),
            ));
        };
        let caller = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        let found = query_intent(
            &packages,
            caller,
            intent,
            resolved_type,
            flags,
            user,
            Component::Activity,
        );
        Ok(Some(ParceledListSlice::new(
            found.into_iter().map(|(_, r)| r).collect::<Vec<_>>(),
        )))
    }

    /// PackageManagerService.resolveIntent -> ResolveIntentHelper.resolveIntentInternal for the calling uid (resolve_activity). A null Intent is Java's NullPointerException.
    fn r#resolveIntent(
        &self,
        intent: Option<&Intent>,
        resolved_type: Option<&str>,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ResolveInfo>> {
        let Some(intent) = intent else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("resolveIntent: null intent"),
            ));
        };
        let caller = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        Ok(resolve_activity(
            &packages,
            caller,
            intent,
            resolved_type,
            flags,
            user,
        ))
    }

    /// ComputerEngine.getPackagesForUid:1987: `Packages::packages_for_uid` as the caller sees it.
    fn r#getPackagesForUid(&self, uid: i32) -> binder::Result<Option<Vec<Option<String>>>> {
        let Ok(uid) = u32::try_from(uid) else {
            return Ok(None);
        };
        let packages = self.packages.snapshot();
        Ok(packages
            .packages_for_uid(ThreadState::get_calling_uid(), uid)
            .map(|names| names.into_iter().map(|n| Some(n.to_owned())).collect()))
    }

    /// ComputerEngine.getNameForUid:4387-4420: `Packages::name_for_uid` as the caller sees it.
    fn r#getNameForUid(&self, uid: i32) -> binder::Result<Option<String>> {
        let Ok(uid) = u32::try_from(uid) else {
            return Ok(None);
        };
        let name = self
            .packages
            .snapshot()
            .name_for_uid(ThreadState::get_calling_uid(), uid);
        atl_diag::answered("IPackageManager", "getNameForUid");
        Ok(name)
    }

    /// PackageManagerService.notifyDexLoad:5611-5628: the system or the loading package's own uid may report; others are ignored (logged in AOSP). The report then goes to ART Service's
    /// dexopt bookkeeping, which ATL does not have: an accepted report is dropped, counted `answered IPackageManager.notifyDexLoad (not recorded)` (the app gate's evidence it arrived).
    fn r#notifyDexLoad(
        &self,
        package: Option<&str>,
        _contexts: Option<&atl_parcelables::java::util::TypedMap>,
        _isa: Option<&str>,
    ) -> binder::Result<()> {
        let caller = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        let own = package
            .and_then(|n| packages.by_name(n))
            .is_some_and(|p| permission::app_id(p.uid) == permission::app_id(caller));
        if !(permission::is_system_or_root(caller) || own) {
            let _ = writeln!(
                std::io::stderr(),
                "services: invalid dex load report: package {package:?}, uid {caller}"
            );
        } else {
            atl_diag::answered("IPackageManager", "notifyDexLoad (not recorded)");
        }
        Ok(())
    }

    /// ComputerEngine.getInstalledPackages: every package the caller may see, its PackageInfo cut to `flags`, in install order; empty for a user that does not exist.
    /// MATCH_UNINSTALLED_PACKAGES changes nothing: no package here is uninstalled while keeping its data.
    fn r#getInstalledPackages(
        &self,
        flags: i64,
        user: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let caller = ThreadState::get_calling_uid();
        let list: Vec<PackageInfo> = if user != USER_SYSTEM {
            Vec::new()
        } else {
            let packages = self.packages.snapshot();
            packages
                .all()
                .iter()
                .filter(|p| packages.visible(caller, p.name()).is_some())
                .map(|p| self.package_info(caller, &packages, p, flags))
                .collect()
        };
        Ok(Some(ParceledListSlice::new(list)))
    }

    /// ComputerEngine.getInstrumentationInfoAsUser:4944-4961: null for a user that does not exist, a package that does not exist or the caller may not see, or a class the package does not
    /// declare as an instrumentation.
    fn r#getInstrumentationInfoAsUser(
        &self,
        class_name: Option<&ComponentName>,
        _flags: i32,
        user: i32,
    ) -> binder::Result<Option<InstrumentationInfo>> {
        let Some(c) = class_name else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("getInstrumentationInfoAsUser: null component"),
            ));
        };
        let packages = self.packages.snapshot();
        let Some(p) = visible(
            &packages,
            ThreadState::get_calling_uid(),
            Some(&c.package),
            user,
        ) else {
            return Ok(None);
        };
        Ok(p.instrumentation()
            .find(|i| i.item.name.as_deref() == Some(c.class.as_str()))
            .cloned())
    }

    /// ComputerEngine.queryInstrumentationAsUser:4965-4999: the instrumentations targeting `targetPackage` (all when null) of the packages the caller may see; an empty list for a user that does not exist.
    fn r#queryInstrumentationAsUser(
        &self,
        target_package: Option<&str>,
        _flags: i32,
        user: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let caller = ThreadState::get_calling_uid();
        let instrumentation: Vec<InstrumentationInfo> = if user != USER_SYSTEM {
            Vec::new()
        } else {
            let packages = self.packages.snapshot();
            packages
                .all_instrumentation()
                .filter(|(_, i)| {
                    target_package.is_none_or(|t| Some(t) == i.target_package.as_deref())
                })
                .filter(|(p, _)| packages.visible(caller, p.name()).is_some())
                .map(|(_, i)| i.clone())
                .collect()
        };
        Ok(Some(ParceledListSlice::new(instrumentation)))
    }

    /// PackageManagerService.checkPermission (:2965-2967) delegates to the active PermissionService check.
    fn r#checkPermission(
        &self,
        permission: Option<&str>,
        package: Option<&str>,
        user: i32,
    ) -> binder::Result<i32> {
        let packages = self.packages.snapshot();
        Ok(crate::permission_manager::check(
            &packages,
            &self.permissions,
            ThreadState::get_calling_uid(),
            package,
            permission,
            user,
        ))
    }

    /// PermissionService.checkUidPermission (:541-580) through the shared permission check.
    fn r#checkUidPermission(&self, permission: Option<&str>, uid: i32) -> binder::Result<i32> {
        let packages = self.packages.snapshot();
        Ok(crate::permission_manager::check_uid_permission(
            &packages,
            &self.permissions,
            ThreadState::get_calling_uid(),
            uid,
            permission,
        ))
    }

    /// ComputerEngine.checkUidSignatures (:4221-4232): filter both UIDs for the caller, then reuse the checkSignatures comparison.
    fn r#checkUidSignatures(&self, uid1: i32, uid2: i32) -> binder::Result<i32> {
        let packages = self.packages.snapshot();
        Ok(check_uid_signatures(
            &packages,
            ThreadState::get_calling_uid(),
            uid1,
            uid2,
        ))
    }

    /// ComputerEngine.checkSignatures:4199-4217: SIGNATURE_UNKNOWN_PACKAGE when either package is not installed or the caller may not see it; otherwise checkSignaturesInternal compares the
    /// signing details the installer verified.
    fn r#checkSignatures(
        &self,
        pkg1: Option<&str>,
        pkg2: Option<&str>,
        user: i32,
    ) -> binder::Result<i32> {
        let packages = self.packages.snapshot();
        let caller = ThreadState::get_calling_uid();
        let (Some(p1), Some(p2)) = (
            visible(&packages, caller, pkg1, user),
            visible(&packages, caller, pkg2, user),
        ) else {
            return Ok(SIGNATURE_UNKNOWN_PACKAGE);
        };
        Ok(check_signatures(
            p1.info.signing_info.as_ref(),
            p2.info.signing_info.as_ref(),
        ))
    }

    /// ComputerEngine.getInstallerPackageName:5128 for the caller's own user (IPackageManagerBase: UserHandle.getCallingUserId): IllegalArgumentException for a package the caller may not see,
    /// else the installer of record, null when the caller cannot see it.
    fn r#getInstallerPackageName(&self, name: Option<&str>) -> binder::Result<Option<String>> {
        let uid = ThreadState::get_calling_uid();
        let user = i32::try_from(permission::user_id(uid)).unwrap_or(i32::MAX);
        let packages = self.packages.snapshot();
        let Some(p) = visible(&packages, uid, name, user) else {
            return Err(illegal_argument(format!(
                "Unknown package: {}",
                name.unwrap_or_default()
            )));
        };
        Ok(seen(&packages, uid, &p.install_source.installer))
    }

    /// PMS.setInstallerPackageName: [`may_set_installer`], checked again on the packages the change is made to.
    fn r#setInstallerPackageName(
        &self,
        target: Option<&str>,
        installer: Option<&str>,
    ) -> binder::Result<()> {
        let uid = ThreadState::get_calling_uid();
        let privileged = self.sessions.permitted(uid, INSTALL_PACKAGES);
        self.sessions.engine()?.installer.set_installer(
            target.unwrap_or_default(),
            installer,
            |packages| may_set_installer(packages, uid, privileged, target, installer),
        )
    }

    /// ComputerEngine.getInstallSourceInfo: null for a package the caller may not see, else [`install_source_info`].
    fn r#getInstallSourceInfo(
        &self,
        name: Option<&str>,
        user: i32,
    ) -> binder::Result<Option<InstallSourceInfo>> {
        let uid = ThreadState::get_calling_uid();
        let packages = self.packages.snapshot();
        let privileged = self.sessions.permitted(uid, INSTALL_PACKAGES);
        Ok(visible(&packages, uid, name, user)
            .map(|p| install_source_info(&packages, uid, privileged, p)))
    }

    /// PMS.requestChecksumsInternal:1372: NameNotFound for a package the caller may not see, else ApkChecksums.getChecksums over the APK files delivers through the (oneway) listener. Answered
    /// here with an empty list: the services cannot read app files (no device -> host path in this process), which is ApkChecksums' own answer when each file read fails (getAvailableApkChecksums
    /// and calculateChecksumIfRequested log and skip). Counted as a divergence while `required` asks for checksums AOSP would compute. trustedInstallers only filters installer checksums: none here.
    fn r#requestPackageChecksums(
        &self,
        name: Option<&str>,
        _include_splits: bool,
        _optional: i32,
        required: i32,
        _trusted_installers: Option<&atl_parcelables::java::util::List>,
        listener: Option<&binder::Strong<dyn IOnChecksumsReadyListener>>,
        user: i32,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("requestPackageChecksums: null listener".to_owned()),
            ));
        };
        let packages = self.packages.snapshot();
        if visible(&packages, ThreadState::get_calling_uid(), name, user).is_none() {
            // AOSP: ParcelableException(NameNotFoundException), rethrown as NameNotFoundException by ApplicationPackageManager; no EX_PARCELABLE writer here, so the nearest checked failure
            atl_diag::count(
                atl_diag::DIVERGENCE,
                "IPackageManager.requestPackageChecksums",
                Some("NameNotFound as IllegalArgumentException"),
            );
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("{name:?} not found")),
            ));
        }
        if required != 0 {
            atl_diag::count(
                atl_diag::DIVERGENCE,
                "IPackageManager.requestPackageChecksums",
                Some("required checksums not computed"),
            );
        }
        atl_diag::answered("IPackageManager", "requestPackageChecksums");
        // oneway: no reply to wait for; a dead listener is the caller's loss, as in AOSP (ApkChecksums logs the RemoteException)
        if let Err(e) = listener.onChecksumsReady(Some(&[])) {
            crate::activity::log(format_args!("requestPackageChecksums: listener: {e:?}"));
        }
        Ok(())
    }

    /// PMS.setComponentEnabledSetting:6070: setEnabledSettings with the one entry `List.of(new ComponentEnabledSetting(componentName, ...))`; a user that does not exist returns at once.
    fn r#setComponentEnabledSetting(
        &self,
        component: Option<&ComponentName>,
        new_state: i32,
        flags: i32,
        user: i32,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        if user != USER_SYSTEM {
            return Ok(());
        }
        // new ComponentEnabledSetting(componentName, ...) reads componentName.getPackageName()
        let Some(c) = component else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("setComponentEnabledSetting: null componentName".to_owned()),
            ));
        };
        self.set_enabled_settings(
            ThreadState::get_calling_pid(),
            ThreadState::get_calling_uid(),
            &[Setting {
                target: Target::Component(c),
                state: new_state,
                flags,
            }],
        )
    }

    /// PMS.setComponentEnabledSettings:6082: a null or empty list is IllegalArgumentException; a null entry or one with neither name is NullPointerException (Java's constructors refuse
    /// null names); then [`PackageManager::set_enabled_settings`]. A user that does not exist returns at once.
    fn r#setComponentEnabledSettings(
        &self,
        settings: Option<&[Option<PackageManager_ComponentEnabledSetting>]>,
        user: i32,
        _calling_package: Option<&str>,
    ) -> binder::Result<()> {
        if user != USER_SYSTEM {
            return Ok(());
        }
        let Some(list) = settings.filter(|s| !s.is_empty()) else {
            return Err(illegal_argument(
                "The list of enabled settings is empty".to_owned(),
            ));
        };
        let mut entries = Vec::with_capacity(list.len());
        for entry in list {
            let Some(e) = entry else {
                return Err(Status::new_exception_str(
                    ExceptionCode::NULL_POINTER,
                    Some("setComponentEnabledSettings: null entry".to_owned()),
                ));
            };
            let target = match (&e.component_name, &e.package_name) {
                (Some(c), _) => Target::Component(c),
                (None, Some(p)) => Target::Application(p),
                (None, None) => {
                    return Err(Status::new_exception_str(
                        ExceptionCode::NULL_POINTER,
                        Some(
                            "setComponentEnabledSettings: entry without a package name".to_owned(),
                        ),
                    ));
                }
            };
            entries.push(Setting {
                target,
                state: e.enabled_state,
                flags: e.enabled_flags,
            });
        }
        self.set_enabled_settings(
            ThreadState::get_calling_pid(),
            ThreadState::get_calling_uid(),
            &entries,
        )
    }

    /// ComputerEngine.getComponentEnabledSetting:5286 -> getComponentEnabledSettingInternal:5295: DEFAULT for a null component, DISABLED for a user that does not exist, IllegalArgumentException
    /// "Unknown component: ..." for a package the caller may not see, else the stored override (ENABLED / DISABLED) or DEFAULT. The class is not checked (Settings.getComponentEnabledSetting reads
    /// the sets by name).
    fn r#getComponentEnabledSetting(
        &self,
        component: Option<&ComponentName>,
        user: i32,
    ) -> binder::Result<i32> {
        let Some(c) = component else {
            return Ok(COMPONENT_ENABLED_STATE_DEFAULT);
        };
        if user != USER_SYSTEM {
            return Ok(COMPONENT_ENABLED_STATE_DISABLED);
        }
        let packages = self.packages.snapshot();
        if visible(
            &packages,
            ThreadState::get_calling_uid(),
            Some(&c.package),
            user,
        )
        .is_none()
        {
            return Err(illegal_argument(format!(
                "Unknown component: {}",
                component_string(c)
            )));
        }
        Ok(packages.user_state().component(&c.package, &c.class))
    }

    /// PMS.isDeviceUpgrading (PackageManagerService.java:2592-2596): mIsUpgrade, final for the boot (set once at :2242, never cleared). `persist.pm.mock-upgrade` (a test switch) is not read.
    fn r#isDeviceUpgrading(&self) -> binder::Result<bool> {
        Ok(self.upgrading)
    }

    /// IPackageManagerBase.getSetupWizardPackageName:765-770: SecurityException "Non-system caller" for any uid but SYSTEM_UID, else PMS.mSetupWizardPackage ([`Packages::setup_wizard`]).
    fn r#getSetupWizardPackageName(&self) -> binder::Result<Option<String>> {
        if ThreadState::get_calling_uid() != permission::SYSTEM_UID {
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some("Non-system caller".to_owned()),
            ));
        }
        Ok(self.packages.snapshot().setup_wizard().map(str::to_owned))
    }

    /// PMS.getSdkSandboxPackageName:2970: mRequiredSdkSandboxPackage ([`Packages::sdk_sandbox`]); no caller check (IPackageManagerBase:795).
    fn r#getSdkSandboxPackageName(&self) -> binder::Result<Option<String>> {
        Ok(self.packages.snapshot().sdk_sandbox().map(str::to_owned))
    }

    /// PMS.queryProperty:5727-5742: NullPointerException for a null name (Objects.requireNonNull), else [`PackageManager::properties_for`] the caller.
    fn r#queryProperty(
        &self,
        name: Option<&str>,
        location: i32,
    ) -> binder::Result<Option<ParceledListSlice>> {
        let Some(name) = name else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("queryProperty: null propertyName".to_owned()),
            ));
        };
        let found = self.properties_for(ThreadState::get_calling_uid(), name, location);
        Ok(Some(ParceledListSlice::new(found)))
    }

    /// PMS.registerPackageMonitorCallback:6547-6555 -> PackageMonitorCallbackHelper.registerPackageMonitorCallback: the callback is kept for the user with the caller's uid
    /// (crate::package_monitor). A null callback is RemoteCallbackList.register's NullPointerException.
    fn r#registerPackageMonitorCallback(
        &self,
        callback: Option<&binder::Strong<dyn IRemoteCallback>>,
        user: i32,
    ) -> binder::Result<()> {
        let Some(callback) = callback else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("registerPackageMonitorCallback: null callback".to_owned()),
            ));
        };
        self.changes.monitors.register(
            Arc::new(callback.clone()),
            user,
            ThreadState::get_calling_uid(),
        )
    }

    /// PMS.unregisterPackageMonitorCallback:6557-6559: RemoteCallbackList.unregister (a null one is NullPointerException there too).
    fn r#unregisterPackageMonitorCallback(
        &self,
        callback: Option<&binder::Strong<dyn IRemoteCallback>>,
    ) -> binder::Result<()> {
        let Some(callback) = callback else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("unregisterPackageMonitorCallback: null callback".to_owned()),
            ));
        };
        self.changes.monitors.unregister(&callback.as_binder());
        Ok(())
    }

    /// ComputerEngine.getApplicationEnabledSetting:5268: DISABLED for a user that does not exist, IllegalArgumentException "Unknown package: ..." for a package the caller may not see, else the app
    /// state: the stored application state, the one setComponentEnabledSettings writes (package_state module doc).
    fn r#getApplicationEnabledSetting(&self, name: Option<&str>, user: i32) -> binder::Result<i32> {
        if user != USER_SYSTEM {
            return Ok(COMPONENT_ENABLED_STATE_DISABLED);
        }
        let packages = self.packages.snapshot();
        let Some(p) = visible(&packages, ThreadState::get_calling_uid(), name, user) else {
            return Err(illegal_argument(format!(
                "Unknown package: {}",
                name.unwrap_or("null")
            )));
        };
        Ok(packages.user_state().application(p.name()))
    }
}

/// ComponentName.toString: `ComponentInfo{<package>/<class>}`.
fn component_string(c: &ComponentName) -> String {
    format!("ComponentInfo{{{}/{}}}", c.package, c.class)
}

fn illegal_argument(msg: String) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_ARGUMENT, Some(msg))
}

/// Where the PackageManager's changes reach the activity service: AOSP's PMS sends ACTION_PACKAGE_CHANGED through AMS, and AMS kills the package on it unless EXTRA_DONT_KILL_APP
/// (BroadcastController.java:1187-1253). system_services wires the ActivityManager in; without one (unit tests) nothing is sent.
pub trait PackageEvents: Send + Sync {
    /// `intent` sent as the system to the registered receivers, only those of `uid` when given (BroadcastHelper's targetPackage: the package itself and its shared-uid siblings).
    fn broadcast_registered(&self, intent: &Intent, uid: Option<u32>);
    /// killPackageProcessesLSP + cleanupDisabledPackageComponentsLocked: the package's processes stop.
    fn force_stop(&self, package: &str);
}

impl PackageEvents for crate::activity::ActivityManager {
    fn broadcast_registered(&self, intent: &Intent, uid: Option<u32>) {
        self.broadcast_registered(intent, uid);
    }

    fn force_stop(&self, package: &str) {
        self.force_stop_package(package);
    }
}

/// PackageManagerService.BROADCAST_DELAY and BROADCAST_DELAY_DURING_STARTUP (:947-948), and mServiceStartWithDelay's 60 s (:2570): how long a DONT_KILL_APP change waits before its broadcast.
const BROADCAST_DELAY: Duration = Duration::from_secs(1);
const BROADCAST_DELAY_DURING_STARTUP: Duration = Duration::from_secs(10);
const STARTUP: Duration = Duration::from_secs(60);

/// PMS.mPendingBroadcasts: per package, the changed component names not yet broadcast; `scheduled` = a SEND_PENDING_BROADCAST is on its way.
#[derive(Default)]
struct Pending {
    packages: BTreeMap<String, Vec<String>>,
    scheduled: bool,
}

/// The PackageManager's side of setEnabledSettings: the events sink, PMS's start time (the broadcast delay) and the pending broadcasts.
struct ComponentChanges {
    events: Option<Arc<dyn PackageEvents>>,
    /// where a package's changed launcher activities go (PACKAGE_CHANGED)
    launcher: Option<Arc<crate::install::Installer>>,
    /// registerPackageMonitorCallback's callbacks: they hear each PACKAGE_CHANGED too
    monitors: Arc<PackageMonitors>,
    started: Instant,
    pending: Arc<Mutex<Pending>>,
}

impl Default for ComponentChanges {
    fn default() -> Self {
        ComponentChanges {
            events: None,
            launcher: None,
            monitors: Arc::default(),
            started: Instant::now(),
            pending: Arc::default(),
        }
    }
}

/// BroadcastHelper.sendPackageChangedBroadcastInternal (:351-437, reduce_broadcasts_for_component_state_changes ENABLED in the release config) for component changes of `p`: the not exported ones
/// go only to the package's uid, the rest to every registered receiver. Each Intent is sendPackageChangedBroadcastWithPermissions + doSendBroadcast's: ACTION_PACKAGE_CHANGED, data `package:<p>`,
/// extras changed_component_name (the first), changed_component_name_list, DONT_KILL_APP, UID, user_handle 0; FLAG_RECEIVER_REGISTERED_ONLY (no change names the whole package) |
/// FLAG_RECEIVER_REGISTERED_ONLY_BEFORE_BOOT. Not sent: the copy to `android` (the services are the system; [`PackageEvents::force_stop`] is AMS's half) and EXTRA_VISIBILITY_ALLOW_LIST.
pub fn package_changed_sends(
    p: &PackageRecord,
    components: &[String],
    dont_kill: bool,
) -> Vec<(Intent, Option<u32>)> {
    let (not_exported, exported): (Vec<String>, Vec<String>) =
        components.iter().cloned().partition(|c| p.not_exported(c));
    let mut sends = Vec::new();
    if !not_exported.is_empty() {
        sends.push((
            package_changed_intent(p, not_exported, dont_kill, Some(p.name())),
            Some(p.uid),
        ));
    }
    if !exported.is_empty() {
        sends.push((package_changed_intent(p, exported, dont_kill, None), None));
    }
    sends
}

/// One PACKAGE_CHANGED of `p` naming `names` ([`package_changed_sends`] documents the fields), sent to `package` alone when given.
fn package_changed_intent(
    p: &PackageRecord,
    names: Vec<String>,
    dont_kill: bool,
    package: Option<&str>,
) -> Intent {
    use atl_parcelables::android::os::Bundle;
    use atl_parcelables::codecs::android::os::Bundle::Value;
    const ACTION_PACKAGE_CHANGED: &str = "android.intent.action.PACKAGE_CHANGED";
    let extras = Bundle::from_entries([
        (
            "android.intent.extra.changed_component_name".to_owned(),
            Value::String(names.first().cloned()),
        ),
        (
            "android.intent.extra.changed_component_name_list".to_owned(),
            Value::StringArray(Some(names.into_iter().map(Some).collect())),
        ),
        (
            "android.intent.extra.DONT_KILL_APP".to_owned(),
            Value::Bool(dont_kill),
        ),
        (
            "android.intent.extra.UID".to_owned(),
            Value::Int(i32::try_from(p.uid).unwrap_or(i32::MAX)),
        ),
        (
            "android.intent.extra.user_handle".to_owned(),
            Value::Int(USER_SYSTEM),
        ),
    ]);
    Intent {
        action: Some(ACTION_PACKAGE_CHANGED.to_owned()),
        data: Some(format!("package:{}", p.name())),
        flags: FLAG_RECEIVER_REGISTERED_ONLY | FLAG_RECEIVER_REGISTERED_ONLY_BEFORE_BOOT,
        package: package.map(str::to_owned),
        extras: Some(extras),
        ..Intent::default()
    }
}

/// A ComponentEnabledSetting's target: a whole application (a package without a class) or one component.
#[derive(Clone, Copy)]
enum Target<'a> {
    Application(&'a str),
    Component(&'a ComponentName),
}

impl Target<'_> {
    /// The package the entry is for.
    fn package(&self) -> &str {
        match *self {
            Target::Application(p) => p,
            Target::Component(c) => &c.package,
        }
    }

    /// The name the entry's PACKAGE_CHANGED carries (sendPackageChangedBroadcast's componentNames): the class, or the package for a whole application.
    fn name(&self) -> &str {
        match *self {
            Target::Application(p) => p,
            Target::Component(c) => &c.class,
        }
    }
}

/// One entry of setEnabledSettings: its target, new state and flags (PackageManager.ComponentEnabledSetting).
struct Setting<'a> {
    target: Target<'a>,
    state: i32,
    flags: i32,
}

impl PackageManager {
    /// These events receive the component-state changes' broadcasts and force stops (system_services: the ActivityManager).
    /// Where an app's PackageInstaller session goes: the install path, the activity manager for the broadcasts and the status, `stages` = /data/app's host dir, `reserved` = the highest
    /// `--package` session id.
    pub fn with_installer(
        mut self,
        installer: Arc<crate::install::Installer>,
        activity: crate::activity::ActivityManager,
        stages: std::path::PathBuf,
        reserved: i32,
    ) -> Self {
        self.changes.launcher = Some(Arc::clone(&installer));
        // set once: the first engine stands
        let _ = self
            .sessions
            .engine
            .set(crate::installer_session::SessionEngine {
                installer,
                activity,
                monitors: self.monitors(),
                stages,
                reserved,
            });
        self
    }

    pub fn with_events(mut self, events: Arc<dyn PackageEvents>) -> Self {
        self.changes.events = Some(events);
        self
    }

    /// PMS.mIsUpgrade (PackageManagerService.java:2242-2243): this boot found the partitions' fingerprint changed (system_services, package_settings take_upgrade). Final for the process.
    pub fn with_upgrade(mut self, upgrading: bool) -> Self {
        self.upgrading = upgrading;
        self
    }

    /// The package monitor callbacks, for the publish's package broadcasts (ActivityManager::package_broadcasts).
    pub fn monitors(&self) -> Arc<PackageMonitors> {
        Arc::clone(&self.changes.monitors)
    }

    /// PackageProperty.queryProperty (PackageProperty.java:77-113) for `caller`: the properties named `name` declared at `location` by the packages the caller can see, in package order; an
    /// unknown location or none declared -> empty (PMS.queryProperty :5738-5740 turns null into an empty slice).
    fn properties_for(
        &self,
        caller: u32,
        name: &str,
        location: i32,
    ) -> Vec<PackageManager_Property> {
        let packages = self.packages.snapshot();
        packages
            .all()
            .iter()
            .filter(|p| packages.visible(caller, p.name()).is_some())
            .flat_map(|p| &p.properties)
            .filter(|d| d.location == location && d.property.name.as_deref() == Some(name))
            .map(|d| d.property.clone())
            .collect()
    }

    /// setEnabledSettings (PackageManagerService.java:3859-4141) for a list of entries, in AOSP's order: the state must be one of the five (IllegalArgumentException "Invalid new component state");
    /// the caller must be the package's app or hold CHANGE_COMPONENT_ENABLED_STATE (SecurityException "Attempt to change component state; pid=, uid=, component="); the package must exist and be visible
    /// (IllegalArgumentException "Unknown component"); AppDetailsActivity only with the permission; an undeclared class is IllegalArgumentException from targetSdk 16 (JELLY_BEAN) on, else ignored.
    /// Then setEnabledSettingInternalLocked: nothing changed -> return. A change is saved before the call returns (PackageUserStates::save) and broadcast: at once with DONT_KILL_APP false, which
    /// stops the package (AMS's half, [`PackageEvents::force_stop`]), or with DONT_KILL_APP after BROADCAST_DELAY, joined with the package's other pending changes. Not modelled: protected packages
    /// and the shell uid's rules (no device owner, no shell caller of this method), SYNCHRONOUS (every change is written at once).
    fn set_enabled_settings(
        &self,
        pid: i32,
        uid: u32,
        settings: &[Setting<'_>],
    ) -> binder::Result<()> {
        const DONT_KILL_APP: i32 = 0x1;
        /// PackageManager.APP_DETAILS_ACTIVITY_CLASS_NAME (AppDetailsActivity.class.getName()).
        const APP_DETAILS_ACTIVITY_CLASS_NAME: &str = "android.app.AppDetailsActivity";
        /// Build.VERSION_CODES.JELLY_BEAN.
        const JELLY_BEAN: i32 = 16;
        for s in settings {
            if !(COMPONENT_ENABLED_STATE_DEFAULT..=COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED)
                .contains(&s.state)
            {
                return Err(illegal_argument(format!(
                    "Invalid new component state: {}",
                    s.state
                )));
            }
        }
        if settings.len() > 1 {
            let mut packages_seen = BTreeSet::new();
            let mut components_seen = BTreeSet::new();
            let mut dont_kill_of: BTreeMap<&str, i32> = BTreeMap::new();
            for s in settings {
                match s.target {
                    Target::Component(c) => {
                        if !components_seen.insert((c.package.as_str(), c.class.as_str())) {
                            return Err(illegal_argument(format!(
                                "The component {} is duplicated",
                                component_string(c)
                            )));
                        }
                        let dont_kill = s.flags & DONT_KILL_APP;
                        let seen = dont_kill_of.entry(c.package.as_str()).or_insert(dont_kill);
                        if *seen != dont_kill {
                            return Err(illegal_argument(format!(
                                "A conflict of the DONT_KILL_APP flag between components in the package {}",
                                c.package
                            )));
                        }
                    }
                    Target::Application(p) => {
                        if !packages_seen.insert(p) {
                            return Err(illegal_argument(format!("The package {p} is duplicated")));
                        }
                    }
                }
            }
        }
        let packages = self.packages.snapshot();
        let allowed_by_permission = self
            .permissions
            .check(uid, Some(permission::CHANGE_COMPONENT_ENABLED_STATE));
        // AOSP's first loop: every entry's caller and package, before any component's class
        let mut records = Vec::with_capacity(settings.len());
        for s in settings {
            let package = s.target.package();
            if !packages.is_same_app(package, uid) && !allowed_by_permission {
                let who = match s.target {
                    Target::Component(c) => format!("component={}", component_string(c)),
                    Target::Application(p) => format!("package={p}"),
                };
                return Err(Status::new_exception_str(
                    ExceptionCode::SECURITY,
                    Some(format!(
                        "Attempt to change component state; pid={pid}, uid={uid}, {who}"
                    )),
                ));
            }
            let Some(p) = packages.visible(uid, package) else {
                let what = match s.target {
                    Target::Component(c) => format!("Unknown component: {}", component_string(c)),
                    Target::Application(p) => format!("Unknown package: {p}"),
                };
                return Err(illegal_argument(what));
            };
            records.push(p);
        }
        // AOSP's second loop: a component's class; an undeclared one is skipped below targetSdk 16 (updateAllowed false)
        let mut update_allowed = vec![true; settings.len()];
        for (i, (s, p)) in settings.iter().zip(&records).enumerate() {
            let Target::Component(c) = s.target else {
                continue;
            };
            if !allowed_by_permission && c.class == APP_DETAILS_ACTIVITY_CLASS_NAME {
                return Err(Status::new_exception_str(
                    ExceptionCode::SECURITY,
                    Some("Cannot disable a system-generated component".to_owned()),
                ));
            }
            if !p.has_component(&c.class) {
                if p.app().target_sdk_version >= JELLY_BEAN {
                    return Err(illegal_argument(format!(
                        "Component class {} does not exist in {}",
                        c.class, c.package
                    )));
                }
                crate::activity::log(format_args!(
                    "Failed setComponentEnabledSetting: component class {} does not exist in {}",
                    c.class, c.package
                ));
                update_allowed[i] = false;
            }
        }
        // setEnabledSettingInternalLocked for each allowed entry; broadcasts: one per package at once (no DONT_KILL_APP), the rest queued
        let state = packages.user_state();
        let mut now: Vec<(&PackageRecord, Vec<String>)> = Vec::new();
        let mut queued: Vec<(&PackageRecord, String)> = Vec::new();
        let mut changed = false;
        for (i, (s, p)) in settings.iter().zip(&records).enumerate() {
            if !update_allowed[i] {
                continue;
            }
            let applied = match s.target {
                Target::Application(package) => state.set_application(package, s.state),
                Target::Component(c) => state.set_component(&c.package, &c.class, s.state),
            };
            if !applied {
                continue;
            }
            changed = true;
            let name = s.target.name().to_owned();
            if s.flags & DONT_KILL_APP == 0 {
                match now.iter_mut().find(|(q, _)| q.name() == p.name()) {
                    Some((_, names)) if !names.contains(&name) => names.push(name),
                    Some(_) => {}
                    None => now.push((p, vec![name])),
                }
            } else {
                queued.push((p, name));
            }
        }
        if !changed {
            atl_diag::answered("IPackageManager", "setComponentEnabledSettings (unchanged)");
            return Ok(());
        }
        atl_diag::answered("IPackageManager", "setComponentEnabledSettings");
        // one save for the whole list, before the call returns (AOSP defers it unless SYNCHRONOUS; see PackageUserStates::save)
        if let Err(e) = state.save() {
            atl_diag::refused(
                "IPackageManager",
                "setComponentEnabledSettings: state not saved",
            );
            crate::activity::log(format_args!("package state not saved: {e}"));
        }
        for (p, names) in now {
            self.changes.pending().packages.remove(p.name());
            send_package_changed(
                self.changes.events.as_deref(),
                self.changes.launcher.as_deref(),
                &self.changes.monitors,
                &packages,
                p,
                &names,
                false,
            );
        }
        for (p, name) in queued {
            self.changes.add_pending(&self.packages, p, &name);
        }
        Ok(())
    }
}

/// The package monitors' PACKAGE_CHANGED (BroadcastHelper.java:987 -> PackageMonitorCallbackHelper.notifyPackageChanged :127-142): every component in one intent, data `package:<p>`, no
/// flags or target, to the registrants that may see `p` (getVisibilityAllowLists); then [`package_changed_sends`] through `events` and the force stop AMS does on a broadcast without DONT_KILL_APP.
fn send_package_changed(
    events: Option<&dyn PackageEvents>,
    launcher: Option<&crate::install::Installer>,
    monitors: &PackageMonitors,
    packages: &Packages,
    p: &PackageRecord,
    components: &[String],
    dont_kill: bool,
) {
    let mut monitor = package_changed_intent(p, components.to_vec(), dont_kill, None);
    monitor.flags = 0;
    monitors.notify(&monitor, |uid| packages.visible(uid, p.name()).is_some());
    if let Some(launcher) = launcher {
        launcher.launcher_changed(p.name());
    }
    let Some(events) = events else {
        return;
    };
    for (intent, uid) in package_changed_sends(p, components, dont_kill) {
        events.broadcast_registered(&intent, uid);
    }
    if !dont_kill {
        events.force_stop(p.name());
    }
}

impl ComponentChanges {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// mPendingBroadcasts.addComponent, then SEND_PENDING_BROADCAST unless one is on its way: after BROADCAST_DELAY, or BROADCAST_DELAY_DURING_STARTUP in PMS's first minute. The send is
    /// sendPendingBroadcasts: each package's names in one broadcast with DONT_KILL_APP true.
    fn add_pending(&self, packages: &Arc<PackageTable>, p: &PackageRecord, class: &str) {
        {
            let mut pending = self.pending();
            let names = pending.packages.entry(p.name().to_owned()).or_default();
            if !names.iter().any(|n| n == class) {
                names.push(class.to_owned());
            }
            if pending.scheduled || self.events.is_none() {
                return;
            }
            pending.scheduled = true;
        }
        let Some(events) = self.events.clone() else {
            return;
        };
        let delay = if self.started.elapsed() > STARTUP {
            BROADCAST_DELAY
        } else {
            BROADCAST_DELAY_DURING_STARTUP
        };
        let (pending, packages) = (Arc::clone(&self.pending), Arc::clone(packages));
        let monitors = Arc::clone(&self.monitors);
        let launcher = self.launcher.clone();
        let spawned = std::thread::Builder::new()
            .name("pm-pending-broadcast".into())
            .spawn(move || {
                std::thread::sleep(delay);
                let due = {
                    let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
                    p.scheduled = false;
                    std::mem::take(&mut p.packages)
                };
                // the list as it is when the broadcast goes, not when it was queued
                let packages = packages.snapshot();
                for (name, components) in due {
                    // a package gone since (none is removed while the services run) has nothing to tell
                    if let Some(p) = packages.by_name(&name) {
                        send_package_changed(
                            Some(events.as_ref()),
                            launcher.as_deref(),
                            &monitors,
                            &packages,
                            p,
                            &components,
                            true,
                        );
                    }
                }
            });
        if let Err(e) = spawned {
            self.pending().scheduled = false;
            crate::activity::log(format_args!("pending PACKAGE_CHANGED not scheduled: {e}"));
        }
    }
}

/// `d` as an install source keeps it; None when unsigned or UNKNOWN.
pub fn stored_signing(d: Option<&SigningDetails>) -> Option<Signing> {
    let SigningDetails::Known {
        signatures,
        scheme_version,
        public_keys,
        past_signing_certificates,
    } = d?
    else {
        return None;
    };
    let hex = |list: &Option<Vec<Option<Signature>>>| {
        list.as_ref().map(|l| {
            l.iter()
                .flatten()
                .filter_map(|s| s.bytes.as_deref())
                .map(|b| b.iter().map(|b| format!("{b:02x}")).collect())
                .collect()
        })
    };
    Some(Signing {
        certificates: hex(signatures),
        scheme_version: *scheme_version,
        public_keys: public_keys.as_ref().map(|keys| {
            keys.iter()
                .map(|k| match k {
                    PublicKeyValue::Null => None,
                    PublicKeyValue::Serializable(words) => Some(words.clone()),
                })
                .collect()
        }),
        past_certificates: hex(past_signing_certificates),
    })
}

/// [`stored_signing`] back; None when a certificate is no hex (an edited file): no signing is told rather than a wrong one.
fn parceled_signing(s: &Signing) -> Option<SigningDetails> {
    let bytes = |hex: &String| -> Option<Option<Signature>> {
        let digits = hex.as_bytes().chunks(2).map(|pair| {
            let pair = std::str::from_utf8(pair).ok().filter(|p| p.len() == 2)?;
            u8::from_str_radix(pair, 16).ok()
        });
        Some(Some(Signature {
            bytes: Some(digits.collect::<Option<_>>()?),
        }))
    };
    let list = |l: &Option<Vec<String>>| -> Option<Option<Vec<Option<Signature>>>> {
        l.as_ref()
            .map(|l| l.iter().map(bytes).collect::<Option<_>>())
            .map_or(Some(None), |l| l.map(Some))
    };
    Some(SigningDetails::Known {
        signatures: list(&s.certificates)?,
        scheme_version: s.scheme_version,
        public_keys: s.public_keys.as_ref().map(|keys| {
            keys.iter()
                .map(|k| match k {
                    None => PublicKeyValue::Null,
                    Some(words) => PublicKeyValue::Serializable(words.clone()),
                })
                .collect()
        }),
        past_signing_certificates: list(&s.past_certificates)?,
    })
}

/// Lowercase hex SHA-256 of each current signer cert of `d`, in signer order; empty when unsigned or UNKNOWN.
pub fn signer_digests(d: Option<&SigningDetails>) -> Vec<String> {
    d.and_then(signers)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| s.bytes.as_deref())
        .map(certificate_digest)
        .collect()
}

/// `p`'s past signing certificates as [`signer_digests`] writes one, each with its capability flags, oldest first.
pub fn past_signer_digests(p: &PackageRecord) -> Vec<(String, i32)> {
    p.lineage()
        .past()
        .iter()
        .map(|(cert, flags)| (certificate_digest(cert), *flags))
        .collect()
}

fn certificate_digest(cert: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(cert)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The signers of `d`: none for UNKNOWN (SigningDetails.UNKNOWN has null signatures).
fn signers(d: &SigningDetails) -> Option<Vec<&Signature>> {
    match d {
        SigningDetails::Unknown => None,
        SigningDetails::Known { signatures, .. } => {
            signatures.as_ref().map(|s| s.iter().flatten().collect())
        }
    }
}

/// The oldest signer of a lineage, if `d` has one (SigningDetails.hasPastSigningCertificates: non-null and non-empty).
fn oldest_signer(d: &SigningDetails) -> Option<&Signature> {
    match d {
        SigningDetails::Known {
            past_signing_certificates: Some(past),
            ..
        } => past.first()?.as_ref(),
        _ => None,
    }
}

/// ComputerEngine.getSigningDetailsAndFilterAccess (:4253-4274) for a uid: appId lookup, caller visibility, then the installed signing details.
fn uid_package(packages: &Packages, caller: u32, uid: i32) -> Option<&PackageRecord> {
    let uid = u32::try_from(uid).ok()?;
    packages
        .by_app_id(permission::app_id(uid))
        .find(|package| packages.visible(caller, package.name()).is_some())
}

fn check_uid_signatures(packages: &Packages, caller: u32, uid1: i32, uid2: i32) -> i32 {
    let (Some(first), Some(second)) = (
        uid_package(packages, caller, uid1),
        uid_package(packages, caller, uid2),
    ) else {
        return SIGNATURE_UNKNOWN_PACKAGE;
    };
    check_signatures(
        first.info.signing_info.as_ref(),
        second.info.signing_info.as_ref(),
    )
}

/// ComputerEngine.checkSignaturesInternal:4276-4303: a null details is not signed; compareSignatures on the current signers, and when that does not match and either has a lineage, the oldest
/// signer of each lineage instead (pre-rotation clients).
fn check_signatures(d1: Option<&SigningDetails>, d2: Option<&SigningDetails>) -> i32 {
    let (Some(d1), Some(d2)) = (d1, d2) else {
        return match (d1, d2) {
            (None, None) => SIGNATURE_NEITHER_SIGNED,
            (None, Some(_)) => SIGNATURE_FIRST_NOT_SIGNED,
            _ => SIGNATURE_SECOND_NOT_SIGNED,
        };
    };
    let result = compare_signature_arrays(signers(d1), signers(d2));
    if result == SIGNATURE_MATCH {
        return result;
    }
    let (o1, o2) = (oldest_signer(d1), oldest_signer(d2));
    if o1.is_none() && o2.is_none() {
        return result;
    }
    fn pick<'a>(o: Option<&'a Signature>, d: &'a SigningDetails) -> Option<Vec<&'a Signature>> {
        o.map(|s| vec![s]).or_else(|| signers(d))
    }
    compare_signature_arrays(pick(o1, d1), pick(o2, d2))
}

/// PackageManagerServiceUtils.compareSignatureArrays:394-430: null sides are unsigned; otherwise equal as sets (Signature.equals compares the bytes).
fn compare_signature_arrays(s1: Option<Vec<&Signature>>, s2: Option<Vec<&Signature>>) -> i32 {
    match (s1, s2) {
        (None, None) => SIGNATURE_NEITHER_SIGNED,
        (None, Some(_)) => SIGNATURE_FIRST_NOT_SIGNED,
        (Some(_), None) => SIGNATURE_SECOND_NOT_SIGNED,
        (Some(a), Some(b)) => {
            if a.len() != b.len() {
                return SIGNATURE_NO_MATCH;
            }
            let set = |v: Vec<&Signature>| -> std::collections::BTreeSet<Option<Vec<u8>>> {
                v.into_iter().map(|s| s.bytes.clone()).collect()
            };
            if set(a) == set(b) {
                SIGNATURE_MATCH
            } else {
                SIGNATURE_NO_MATCH
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::install_source::InstallSource;
    use crate::installed::UsesLibrary;
    use crate::package_state::COMPONENT_ENABLED_STATE_ENABLED;
    use crate::package_state::PackageUserStates;
    use crate::packages::MATCH_DISABLED_COMPONENTS;
    use crate::packages::fixture::*;
    use atl_parcelables::android::os::Bundle;
    use atl_services_types::packages::Library;

    /// One package: `<application>` meta-data `app.key`, activity `a.Native` with NativeActivity's `android.app.lib_name`, activity `a.Bare` with none, disabled activity `a.Off`.
    fn packages() -> Packages {
        let mut r = record("a");
        r.info
            .application_info
            .as_mut()
            .expect("app")
            .item
            .meta_data = Some(Bundle::from_strings(&[("app.key", "v")]));
        let mut native = activity("a", "a.Native");
        native.component.item.meta_data = Some(Bundle::from_strings(&[(
            "android.app.lib_name",
            "native-lib",
        )]));
        let mut off = activity("a", "a.Off");
        off.component.enabled = false;
        r.info.activities = Some(vec![Some(native), Some(activity("a", "a.Bare")), Some(off)]);
        Packages::new(vec![r], BTreeMap::new())
    }

    /// A targetSdk 36 package signed with the one-byte certificate `key`.
    fn keyed(name: &str, uid: u32, key: u8) -> PackageRecord {
        let mut r = record(name);
        r.uid = uid;
        r.info
            .application_info
            .as_mut()
            .expect("app")
            .target_sdk_version = 36;
        r.info.signing_info = Some(SigningDetails::Known {
            signatures: Some(vec![Some(Signature {
                bytes: Some(vec![key]),
            })]),
            scheme_version: 3,
            public_keys: Some(vec![
                PublicKeyValue::Null,
                PublicKeyValue::Serializable(vec![7, -1]),
            ]),
            past_signing_certificates: None,
        });
        r
    }

    const APP: u32 = 10_001;
    const STORE: u32 = 10_002;
    const OTHER: u32 = 10_003;

    /// `app` installed by `store` for `asker`, beside an unrelated `other`.
    fn store_install() -> Vec<PackageRecord> {
        let (mut app, store) = (keyed("app", APP, 1), keyed("store", STORE, 0xab));
        app.install_source = InstallSource {
            initiating: Some("store".into()),
            installer: Some("store".into()),
            originating: Some("asker".into()),
            package_source: 2,
            ..InstallSource::default()
        }
        .committed(
            None,
            false,
            stored_signing(store.info.signing_info.as_ref()),
        );
        vec![
            app,
            store,
            keyed("other", OTHER, 3),
            keyed("asker", 10_004, 4),
        ]
    }

    /// ComputerEngine.getInstallSourceInfo: the app sees its installer with its signing, without `<queries>`; the system also sees the originating package.
    #[test]
    fn an_app_reads_its_installer() {
        let packages = Packages::new(store_install(), BTreeMap::new());
        let p = packages.by_name("app").expect("app");
        let expected = InstallSourceInfo {
            initiating_package_name: Some("store".into()),
            initiating_package_signing_info: keyed("store", STORE, 0xab).info.signing_info,
            originating_package_name: None,
            installing_package_name: Some("store".into()),
            update_owner_package_name: None,
            package_source: 2,
        };
        assert_eq!(install_source_info(&packages, APP, false, p), expected);
        assert_eq!(
            install_source_info(&packages, permission::SYSTEM_UID, true, p),
            InstallSourceInfo {
                originating_package_name: Some("asker".into()),
                ..expected
            }
        );
    }

    /// A caller that sees the app but not its store reads no names and no signing; the package source is told.
    #[test]
    fn an_unseen_installer_is_nulled() {
        let mut list = store_install();
        list[2].queries.packages = vec!["app".into()];
        let packages = Packages::new(list, BTreeMap::new());
        let p = visible(&packages, OTHER, Some("app"), 0).expect("queried");
        assert_eq!(
            install_source_info(&packages, OTHER, true, p),
            InstallSourceInfo {
                package_source: 2,
                ..InstallSourceInfo::default()
            }
        );
        assert_eq!(seen(&packages, OTHER, &p.install_source.installer), None);
    }

    /// An uninstalled initiating package is told, with its signing, to the installed app alone, not even to the system.
    #[test]
    fn an_uninstalled_initiator_is_told_to_the_app_itself() {
        let mut list = store_install();
        list.remove(1);
        list[0].install_source.package_gone("store");
        let packages = Packages::new(list, BTreeMap::new());
        let p = packages.by_name("app").expect("app");
        let own = install_source_info(&packages, APP, false, p);
        assert_eq!(own.initiating_package_name.as_deref(), Some("store"));
        assert!(own.initiating_package_signing_info.is_some());
        assert_eq!(own.installing_package_name, None);
        let system = install_source_info(&packages, permission::SYSTEM_UID, true, p);
        assert_eq!(system.initiating_package_name, None);
        assert_eq!(system.initiating_package_signing_info, None);
    }

    /// A file install reads as an adb install: no installer, and an initiating com.android.shell that is not installed.
    #[test]
    fn a_file_install_names_no_installer() {
        let mut list = store_install();
        list[0].install_source = InstallSource::adb().committed(None, false, None);
        let packages = Packages::new(list, BTreeMap::new());
        let p = packages.by_name("app").expect("app");
        assert_eq!(
            install_source_info(&packages, APP, false, p),
            InstallSourceInfo {
                package_source: 1,
                ..InstallSourceInfo::default()
            }
        );
    }

    /// PMS.setInstallerPackageName's refusals: signers must match the new and the present installer; with none present INSTALL_PACKAGES decides, silently for an app of Q or older.
    #[test]
    fn set_installer_follows_the_signers() {
        let code = |r: binder::Result<bool>| r.map_err(|e| e.exception_code());
        let mut list = store_install();
        list[1].queries.packages = vec!["app".into(), "other".into()];
        list[2].queries.packages = vec!["app".into()];
        let check = |list: &[PackageRecord], uid, privileged, installer| {
            let packages = Packages::new(list.to_vec(), BTreeMap::new());
            code(may_set_installer(
                &packages,
                uid,
                privileged,
                Some("app"),
                installer,
            ))
        };
        assert_eq!(check(&list, STORE, false, Some("store")), Ok(true));
        assert_eq!(check(&list, STORE, false, None), Ok(true));
        let security = Err(ExceptionCode::SECURITY);
        assert_eq!(check(&list, STORE, true, Some("other")), security);
        assert_eq!(check(&list, OTHER, true, Some("other")), security);
        assert_eq!(
            check(&list, OTHER, true, Some("store")),
            Err(ExceptionCode::ILLEGAL_ARGUMENT)
        );
        list[0].install_source = InstallSource::adb();
        assert_eq!(check(&list, OTHER, true, Some("other")), Ok(true));
        assert_eq!(check(&list, OTHER, false, Some("other")), security);
        list[2]
            .info
            .application_info
            .as_mut()
            .expect("app")
            .target_sdk_version = 29;
        assert_eq!(check(&list, OTHER, false, Some("other")), Ok(false));
    }

    /// SharedLibrariesImpl.java:757-761: a public native library is a builtin info, path = its soname, isNative. :508-510 adds every builtin path to sharedLibraryFiles.
    /// Its `<uses-native-library>` counts above targetSdk 30 only (:945-946).
    #[test]
    fn native_libraries_are_builtin_infos_above_r() {
        let mut above = record("a");
        above.native_libraries = vec![UsesLibrary {
            name: "libatlext.atltest.so".into(),
            required: false,
        }];
        let libraries = BTreeMap::from([(
            "libatlext.atltest.so".to_owned(),
            Library {
                file: "libatlext.atltest.so".into(),
                dependencies: Vec::new(),
                native: true,
            },
        )]);
        let packages = Packages::new(vec![above.clone()], libraries.clone());
        let p = packages.by_name("a").expect("a");
        let app = application_info(p, &packages, 0);
        assert_eq!(
            app.shared_library_files,
            Some(vec![Some("libatlext.atltest.so".to_owned())])
        );
        let infos = app.shared_library_infos.expect("infos");
        assert_eq!(infos.len(), 1);
        let info = infos[0].as_ref().expect("info");
        assert_eq!(info.name.as_deref(), Some("libatlext.atltest.so"));
        assert_eq!(info.path.as_deref(), Some("libatlext.atltest.so"));
        assert!(info.is_native);
        // SharedLibraryInfo.TYPE_BUILTIN (SharedLibraryInfo.java:60), VERSION_UNDEFINED
        assert_eq!(info.kind, 0);
        assert_eq!(info.version, -1);
        // targetSdk 30 is not above R
        let mut old = above;
        old.info
            .application_info
            .as_mut()
            .expect("app")
            .target_sdk_version = 30;
        let packages = Packages::new(vec![old], libraries);
        let app = application_info(packages.by_name("a").expect("a"), &packages, 0);
        assert_eq!(app.shared_library_files, None);
        assert_eq!(app.shared_library_infos, None);
    }

    /// PackageInfoUtils.generateActivityInfo:590-595: GET_META_DATA keeps the `<activity>`'s meta-data, without it null; the ApplicationInfo inside follows the same flags (:381). A disabled activity
    /// needs MATCH_DISABLED_COMPONENTS. The visibility / user check before it needs a binder calling uid (`/dev/binder`), so the test starts after it.
    #[test]
    fn get_activity_info_follows_the_flags() {
        let packages = packages();
        let p = packages.by_name("a").expect("a");
        let get = |class: &str, flags| find_activity_info(&Answer::new(p, &packages, flags), class);
        let with = get("a.Native", GET_META_DATA).expect("a.Native exists");
        let meta = with.component.item.meta_data.expect("meta-data");
        assert_eq!(
            meta.entries().expect("entries")[0].0,
            "android.app.lib_name"
        );
        assert!(with.component.application_info.item.meta_data.is_some());
        let without = get("a.Native", 0).expect("a.Native exists");
        assert!(without.component.item.meta_data.is_none());
        assert!(without.component.application_info.item.meta_data.is_none());
        assert!(get("a.Off", 0).is_none());
        assert!(get("a.Off", MATCH_DISABLED_COMPONENTS).is_some());
        // break: a component removed from the stored PackageInfo is not found by name
        let mut removed = p.clone();
        removed.info.activities = Some(vec![]);
        assert!(
            find_activity_info(&Answer::new(&removed, &packages, GET_META_DATA), "a.Native")
                .is_none()
        );
    }

    /// queryIntentServicesInternal: implicit -> the caller's visible packages' matching `<service>` filters, higher priority first, disabled ones dropped, an invisible package's left out;
    /// explicit -> getServiceInfo; nothing found -> an empty list (Doodle's BillingClient asks for vending's billing service). Expected match = MATCH_CATEGORY_EMPTY + MATCH_ADJUSTMENT_NORMAL
    /// (0x100000 + 0x8000, IntentFilter.java:246-251): action-only filter, data-less Intent.
    #[test]
    fn query_intent_services_resolves_as_component_resolver() {
        const SYNC: &str = "a.SYNC";
        let service = |pkg: &str, class: &str, enabled: bool| {
            let mut c = component(pkg, class);
            c.enabled = enabled;
            Some(ServiceInfo {
                component: c,
                ..ServiceInfo::default()
            })
        };
        let intents = |class: &str, priority: i32| {
            let mut f = filter(&[SYNC], &[]);
            if let Some(f) = f.intent_filter.as_mut() {
                f.priority = priority;
            }
            crate::installed::ComponentIntents {
                kind: Kind::ServiceIntents,
                name: class.to_owned(),
                intents: vec![f],
            }
        };
        let mut a = record("a");
        a.info.services = Some(vec![
            service("a", "a.Low", true),
            service("a", "a.High", true),
            service("a", "a.Off", false),
        ]);
        a.intents = vec![
            intents("a.Low", 0),
            intents("a.High", 5),
            intents("a.Off", 9),
        ];
        let mut b = record("b");
        b.uid = 10_002;
        b.info.services = Some(vec![service("b", "b.Sync", true)]);
        b.intents = vec![intents("b.Sync", 7)];
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![a, b],
            BTreeMap::new(),
        )));
        let packages = table.snapshot();
        let pm = PackageManager::new(
            Arc::clone(&table),
            Arc::new(Permissions::new(&packages)),
            Features::default(),
            0,
        );
        let caller = 10_001;
        let classes = |intent: &Intent, flags| -> Vec<(String, i32)> {
            pm.query_intent_services(caller, intent, None, flags, USER_SYSTEM)
                .iter()
                .map(|r| match &r.info {
                    Resolved::Service(s) => {
                        (s.component.item.name.clone().unwrap_or_default(), r.r#match)
                    }
                    _ => (String::new(), 0),
                })
                .collect()
        };
        let implicit = Intent {
            action: Some(SYNC.to_owned()),
            ..Intent::default()
        };
        let m = 0x10_8000;
        assert_eq!(
            classes(&implicit, 0),
            [("a.High".to_owned(), m), ("a.Low".to_owned(), m)]
        );
        assert_eq!(classes(&implicit, MATCH_DISABLED_COMPONENTS).len(), 3);
        // MATCH_DEFAULT_ONLY: no filter here lists CATEGORY_DEFAULT
        assert!(classes(&implicit, MATCH_DEFAULT_ONLY).is_empty());
        // another user does not exist
        assert!(
            pm.query_intent_services(caller, &implicit, None, 0, 10)
                .is_empty()
        );
        let explicit = Intent {
            component: Some(ComponentName {
                package: "a".to_owned(),
                class: "a.Low".to_owned(),
            }),
            ..Intent::default()
        };
        assert_eq!(classes(&explicit, 0), [("a.Low".to_owned(), 0)]);
        let billing = Intent {
            action: Some("com.android.vending.billing.InAppBillingService.BIND".to_owned()),
            package: Some("com.android.vending".to_owned()),
            ..Intent::default()
        };
        assert!(classes(&billing, 0).is_empty());
    }

    /// Implicit bind (ActiveServices.retrieveServiceLocked -> resolveServiceInternal, STOCK_PM_FLAGS, no MATCH_DEFAULT_ONLY): a filter without CATEGORY_DEFAULT still matches, and the first
    /// result (query.get(0)) is the highest priority. Match = MATCH_CATEGORY_EMPTY + MATCH_ADJUSTMENT_NORMAL (0x100000 + 0x8000, IntentFilter.java:246-251), action-only filter, data-less Intent.
    #[test]
    fn query_intent_services_implicit_bind_matches_without_default_category() {
        const SYNC: &str = "a.SYNC";
        let with_priority = |class: &str, priority: i32| {
            let mut f = filter(&[SYNC], &[]);
            if let Some(f) = f.intent_filter.as_mut() {
                f.priority = priority;
            }
            crate::installed::ComponentIntents {
                kind: Kind::ServiceIntents,
                name: class.to_owned(),
                intents: vec![f],
            }
        };
        let mut a = record("a");
        a.info.services = Some(vec![
            Some(ServiceInfo {
                component: component("a", "a.Low"),
                ..ServiceInfo::default()
            }),
            Some(ServiceInfo {
                component: component("a", "a.High"),
                ..ServiceInfo::default()
            }),
        ]);
        a.intents = vec![with_priority("a.Low", 0), with_priority("a.High", 5)];
        let packages = Packages::new(vec![a], BTreeMap::new());
        let implicit = Intent {
            action: Some(SYNC.to_owned()),
            ..Intent::default()
        };
        let found = query_intent_services(
            &packages,
            10_001,
            &implicit,
            None,
            STOCK_PM_FLAGS,
            USER_SYSTEM,
        );
        let names: Vec<(String, i32)> = found
            .iter()
            .map(|r| match &r.info {
                Resolved::Service(s) => {
                    (s.component.item.name.clone().unwrap_or_default(), r.r#match)
                }
                _ => (String::new(), 0),
            })
            .collect();
        assert_eq!(
            names,
            [
                ("a.High".to_owned(), 0x10_8000),
                ("a.Low".to_owned(), 0x10_8000)
            ]
        );
    }

    /// `--in-app-purchases off`: the billing service is a disabled component to other apps. query / resolve / implicit bind go through queryIntentServices, getServiceInfo through
    /// Packages::service_info, an explicit bind through Packages::service_enabled (lookup_service).
    #[test]
    fn in_app_purchases_off_hides_the_billing_service_from_other_apps() {
        const BIND: &str = "com.android.vending.billing.InAppBillingService.BIND";
        const STORE: &str = "com.android.vending";
        let store = || {
            let mut r = record(STORE);
            r.uid = 10_002;
            let service = |class: &str| {
                Some(ServiceInfo {
                    component: component(STORE, class),
                    ..ServiceInfo::default()
                })
            };
            r.info.services = Some(vec![service("v.Billing"), service("v.Other")]);
            let intents = |class: &str, action: &str| crate::installed::ComponentIntents {
                kind: Kind::ServiceIntents,
                name: class.to_owned(),
                intents: vec![filter(&[action], &[])],
            };
            r.intents = vec![intents("v.Billing", BIND), intents("v.Other", "v.SYNC")];
            r
        };
        // a buying app sees the store through its `<queries>`, as the Play Billing library's manifest declares
        let buyer = || {
            let mut r = record("v.app");
            r.queries.packages = vec![STORE.to_owned()];
            r
        };
        let (app, owner) = (10_001, 10_002);
        for on in [true, false] {
            let packages = Packages::new(vec![buyer(), store()], BTreeMap::new())
                .with_user_state(PackageUserStates::default().with_in_app_purchases(on));
            let p = packages.by_name(STORE).expect("listed");
            let found = |caller, action: &str| {
                let intent = Intent {
                    action: Some(action.to_owned()),
                    package: Some(STORE.to_owned()),
                    ..Intent::default()
                };
                query_intent_services(
                    &packages,
                    caller,
                    &intent,
                    None,
                    STOCK_PM_FLAGS,
                    USER_SYSTEM,
                )
                .len()
            };
            let explicit = |caller, class: &str| {
                let decl = p.service(class).expect("declared");
                let enabled = packages.service_enabled(caller, p, &decl.component, 0);
                assert_eq!(
                    packages.service_info(caller, p, class, 0).is_some(),
                    enabled
                );
                enabled
            };
            assert_eq!(found(app, BIND), usize::from(on));
            assert_eq!(explicit(app, "v.Billing"), on);
            assert_eq!((found(app, "v.SYNC"), explicit(app, "v.Other")), (1, true));
            assert_eq!(
                (found(owner, BIND), explicit(owner, "v.Billing")),
                (1, true)
            );
        }
    }

    /// resolveIntent (ResolveIntentHelper.chooseBestActivity): the Facebook SDK's LoginManager.resolveIntent shape -- explicit own component + an action no filter declares, flags 0 -- resolves to
    /// that activity (an unimplemented resolveIntent answered null and the SDK threw "FacebookActivity could not be started"); an undeclared class -> null; implicit: a higher priority wins, an
    /// equal pair is the chooser -> null.
    #[test]
    fn resolve_intent_explicit_and_best_activity() {
        const VIEW: &str = "a.VIEW";
        let mut a = record("a");
        a.info.activities = Some(vec![
            Some(activity("a", "com.facebook.FacebookActivity")),
            Some(activity("a", "a.Low")),
            Some(activity("a", "a.High")),
        ]);
        let intents = |class: &str, priority: i32| {
            let mut f = filter(&[VIEW], &[]);
            if let Some(f) = f.intent_filter.as_mut() {
                f.priority = priority;
            }
            crate::installed::ComponentIntents {
                kind: Kind::ActivityIntents,
                name: class.to_owned(),
                intents: vec![f],
            }
        };
        a.intents = vec![intents("a.Low", 0), intents("a.High", 5)];
        let mut packages = Packages::new(vec![a.clone()], BTreeMap::new());
        let name = |r: Option<ResolveInfo>| match r.map(|r| r.info) {
            Some(Resolved::Activity(x)) => x.component.item.name,
            _ => None,
        };
        let resolve = |p: &Packages, intent: &Intent| {
            name(resolve_activity(p, 10_001, intent, None, 0, USER_SYSTEM))
        };
        let explicit = |class: &str| Intent {
            action: Some("NATIVE_WITH_FALLBACK".to_owned()),
            component: Some(ComponentName {
                package: "a".to_owned(),
                class: class.to_owned(),
            }),
            ..Intent::default()
        };
        assert_eq!(
            resolve(&packages, &explicit("com.facebook.FacebookActivity")).as_deref(),
            Some("com.facebook.FacebookActivity")
        );
        assert_eq!(resolve(&packages, &explicit("a.Missing")), None);
        let implicit = Intent {
            action: Some(VIEW.to_owned()),
            ..Intent::default()
        };
        assert_eq!(resolve(&packages, &implicit).as_deref(), Some("a.High"));
        a.intents = vec![intents("a.Low", 5), intents("a.High", 5)];
        packages = Packages::new(vec![a], BTreeMap::new());
        assert_eq!(resolve(&packages, &implicit), None);
    }

    /// PackageInfoCommonUtils.generate: activities only with GET_ACTIVITIES, disabled ones dropped without MATCH_DISABLED_COMPONENTS.
    #[test]
    fn package_info_lists_follow_the_flags() {
        let table = Arc::new(PackageTable::new(packages()));
        let packages = table.snapshot();
        let pm = PackageManager::new(
            Arc::clone(&table),
            Arc::new(Permissions::new(&packages)),
            Features::default(),
            0,
        );
        let p = packages.by_name("a").expect("a");
        assert!(pm.package_info(1000, &packages, p, 0).activities.is_none());
        let names = |flags| -> Vec<String> {
            pm.package_info(1000, &packages, p, flags)
                .activities
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|a| a.component.item.name)
                .collect()
        };
        assert_eq!(names(GET_ACTIVITIES), ["a.Native", "a.Bare"]);
        assert_eq!(
            names(GET_ACTIVITIES | MATCH_DISABLED_COMPONENTS),
            ["a.Native", "a.Bare", "a.Off"]
        );
    }

    /// The components of one answer hold one ApplicationInfo between them (AOSP's one reference); an answer whose flags ask for no components carries no component at all.
    #[test]
    fn one_answer_shares_one_application_info() {
        let table = Arc::new(PackageTable::new(packages()));
        let packages = table.snapshot();
        let pm = PackageManager::new(
            Arc::clone(&table),
            Arc::new(Permissions::new(&packages)),
            Features::default(),
            0,
        );
        let p = packages.by_name("a").expect("a");
        let info = pm.package_info(1000, &packages, p, GET_ACTIVITIES);
        let apps: Vec<_> = info
            .activities
            .iter()
            .flatten()
            .flatten()
            .map(|a| &a.component.application_info)
            .collect();
        assert_eq!(apps.len(), 2, "a.Native, a.Bare");
        assert!(Arc::ptr_eq(apps[0], apps[1]));
        let bare = pm.package_info(1000, &packages, p, 0);
        assert!(bare.application_info.is_some());
        assert!(bare.activities.is_none() && bare.receivers.is_none());
        assert!(bare.services.is_none() && bare.providers.is_none());
    }

    /// PN1 (OD5): the default grant reaches the app's view with no grant call: POST_NOTIFICATIONS is granted from install (GRANTED_BY_DEFAULT, PackageManager.java:5320), so its GRANTED
    /// bit (2) is set beside REQUIRED (1) = 3, as INTERNET's is.
    #[test]
    fn requested_flags_carry_the_default_grant() {
        const INTERNET: &str = "android.permission.INTERNET";
        const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
        let mut r = record("g");
        r.info.requested_permissions =
            Some(vec![Some(INTERNET.into()), Some(POST_NOTIFICATIONS.into())]);
        r.info.requested_permissions_flags = Some(vec![1, 1]);
        if let Some(a) = r.info.application_info.as_mut() {
            a.target_sdk_version = 36;
        }
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![framework(&[(INTERNET, 0x0), (POST_NOTIFICATIONS, 0x1)]), r],
            BTreeMap::new(),
        )));
        let packages = table.snapshot();
        let permissions = Arc::new(Permissions::with_defaults(
            &packages,
            atl_services_types::permission::InstallDefaults {
                grant_notifications: true,
            },
            Default::default(),
            &Default::default(),
        ));
        let pm = PackageManager::new(
            Arc::clone(&table),
            Arc::clone(&permissions),
            Features::default(),
            0,
        );
        let p = packages.by_name("g").expect("g");
        assert_eq!(
            pm.package_info(1000, &packages, p, GET_PERMISSIONS)
                .requested_permissions_flags,
            Some(vec![3, 3])
        );
    }

    /// PackageInfoUtils.generate: the parse's REQUIRED (1, every uses-permission) plus GRANTED (2) for what the uid holds: INTERNET (normal 0x0) from install, POST_NOTIFICATIONS (dangerous 0x1)
    /// only after grantRuntimePermission. Without GET_PERMISSIONS no flags at all.
    #[test]
    fn requested_flags_carry_the_live_grants() {
        const INTERNET: &str = "android.permission.INTERNET";
        const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
        let mut r = record("g");
        r.info.requested_permissions =
            Some(vec![Some(INTERNET.into()), Some(POST_NOTIFICATIONS.into())]);
        r.info.requested_permissions_flags = Some(vec![1, 1]);
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![framework(&[(INTERNET, 0x0), (POST_NOTIFICATIONS, 0x1)]), r],
            BTreeMap::new(),
        )));
        let packages = table.snapshot();
        let permissions = Arc::new(Permissions::new(&packages));
        let pm = PackageManager::new(
            Arc::clone(&table),
            Arc::clone(&permissions),
            Features::default(),
            0,
        );
        let p = packages.by_name("g").expect("g");
        assert_eq!(
            pm.package_info(1000, &packages, p, 0)
                .requested_permissions_flags,
            None
        );
        assert_eq!(
            pm.package_info(1000, &packages, p, GET_PERMISSIONS)
                .requested_permissions_flags,
            Some(vec![3, 1])
        );
        permissions
            .grant_runtime(p, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            pm.package_info(1000, &packages, p, GET_PERMISSIONS)
                .requested_permissions_flags,
            Some(vec![3, 3])
        );
    }

    fn sig(b: u8) -> Option<Signature> {
        Some(Signature {
            bytes: Some(vec![b]),
        })
    }

    fn signed(current: &[u8], past: &[u8]) -> SigningDetails {
        SigningDetails::Known {
            signatures: Some(current.iter().map(|b| sig(*b)).collect()),
            scheme_version: 3,
            public_keys: None,
            past_signing_certificates: (!past.is_empty())
                .then(|| past.iter().map(|b| sig(*b)).collect()),
        }
    }

    /// Only current signers are digested, not the lineage; expected = the published SHA-256 of "a" (FIPS 180-2 test vectors' one-byte input, well-known value).
    #[test]
    fn signer_digests_are_sha256_of_current_signers() {
        assert_eq!(
            signer_digests(Some(&signed(b"a", b"b"))),
            ["ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"]
        );
        assert!(signer_digests(None).is_empty());
        assert!(signer_digests(Some(&SigningDetails::Unknown)).is_empty());
    }

    const PERMISSION_GRANTED: i32 = 0;
    const PERMISSION_DENIED: i32 = -1;

    fn manager_with(records: Vec<PackageRecord>) -> (PackageManager, Arc<Permissions>) {
        let table = Arc::new(PackageTable::new(Packages::new(records, BTreeMap::new())));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        (
            PackageManager::new(table, Arc::clone(&permissions), Features::default(), 0),
            permissions,
        )
    }

    #[test]
    fn check_permission_refuses_ungranted_then_allows_grant() {
        const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
        let mut app = record("org.permission");
        app.info.requested_permissions = Some(vec![Some(POST_NOTIFICATIONS.into())]);
        let (manager, permissions) =
            manager_with(vec![framework(&[(POST_NOTIFICATIONS, 0x1)]), app.clone()]);
        let packages = manager.packages.snapshot();
        assert_eq!(
            crate::permission_manager::check(
                &packages,
                &permissions,
                app.uid,
                Some("org.permission"),
                Some(POST_NOTIFICATIONS),
                USER_SYSTEM,
            ),
            PERMISSION_DENIED
        );
        permissions
            .grant_runtime(&app, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            crate::permission_manager::check(
                &packages,
                &permissions,
                app.uid,
                Some("org.permission"),
                Some(POST_NOTIFICATIONS),
                USER_SYSTEM,
            ),
            PERMISSION_GRANTED
        );
    }

    #[test]
    fn check_uid_permission_refuses_ungranted_then_allows_grant() {
        const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
        let mut app = record("org.uid_permission");
        app.info.requested_permissions = Some(vec![Some(POST_NOTIFICATIONS.into())]);
        let uid = app.uid as i32;
        let (manager, permissions) =
            manager_with(vec![framework(&[(POST_NOTIFICATIONS, 0x1)]), app.clone()]);
        let packages = manager.packages.snapshot();
        assert_eq!(
            crate::permission_manager::check_uid_permission(
                &packages,
                &permissions,
                app.uid,
                uid,
                Some(POST_NOTIFICATIONS),
            ),
            PERMISSION_DENIED
        );
        permissions
            .grant_runtime(&app, POST_NOTIFICATIONS)
            .expect("grant");
        assert_eq!(
            crate::permission_manager::check_uid_permission(
                &packages,
                &permissions,
                app.uid,
                uid,
                Some(POST_NOTIFICATIONS),
            ),
            PERMISSION_GRANTED
        );
    }

    #[test]
    fn check_uid_signatures_refuses_foreign_signer_then_matches() {
        let mut first = record("org.signer.a");
        first.info.signing_info = Some(signed(&[1], &[]));
        let mut second = record("org.signer.b");
        second.uid = first.uid + 1;
        second.info.signing_info = Some(signed(&[2], &[]));
        let (manager, _) = manager_with(vec![first.clone(), second.clone()]);
        let packages = manager.packages.snapshot();
        assert_eq!(
            check_uid_signatures(
                &packages,
                permission::SYSTEM_UID,
                first.uid as i32,
                second.uid as i32,
            ),
            SIGNATURE_NO_MATCH
        );
        second.info.signing_info = Some(signed(&[1], &[]));
        let (manager, _) = manager_with(vec![first.clone(), second.clone()]);
        let packages = manager.packages.snapshot();
        assert_eq!(
            check_uid_signatures(
                &packages,
                permission::SYSTEM_UID,
                first.uid as i32,
                second.uid as i32,
            ),
            SIGNATURE_MATCH
        );
    }

    /// Expected values: PackageManagerServiceUtils.compareSignatureArrays (set equality) and ComputerEngine.checkSignaturesInternal (the oldest lineage signer on a mismatch).
    #[test]
    fn check_signatures_follows_aosp() {
        let a = signed(&[1], &[]);
        assert_eq!(check_signatures(Some(&a), Some(&a)), SIGNATURE_MATCH);
        assert_eq!(
            check_signatures(Some(&a), Some(&signed(&[2], &[]))),
            SIGNATURE_NO_MATCH
        );
        // order does not matter; size does
        assert_eq!(
            check_signatures(Some(&signed(&[1, 2], &[])), Some(&signed(&[2, 1], &[]))),
            SIGNATURE_MATCH
        );
        assert_eq!(
            check_signatures(Some(&signed(&[1, 2], &[])), Some(&a)),
            SIGNATURE_NO_MATCH
        );
        // rotated 1 -> 2: the oldest signer (1) matches a package still signed by 1
        assert_eq!(
            check_signatures(Some(&signed(&[2], &[1, 2])), Some(&a)),
            SIGNATURE_MATCH
        );
        let unknown = SigningDetails::Unknown;
        assert_eq!(
            check_signatures(Some(&unknown), Some(&a)),
            SIGNATURE_FIRST_NOT_SIGNED
        );
        assert_eq!(
            check_signatures(Some(&a), Some(&unknown)),
            SIGNATURE_SECOND_NOT_SIGNED
        );
        assert_eq!(check_signatures(None, None), SIGNATURE_NEITHER_SIGNED);
    }

    /// hasSystemFeature compares versions; getSystemAvailableFeatures lists the features, then the GL ES entry with no name (PackageManagerService :2954, :5398).
    #[test]
    fn features_answer_as_package_manager_service() {
        let table = Arc::new(PackageTable::new(packages()));
        let packages = table.snapshot();
        let features = Features::from_texts([
            r#"<permissions><feature name="android.hardware.touchscreen" /><feature name="v.level" version="1" /></permissions>"#,
        ])
        .expect("features");
        let pm = PackageManager::new(
            Arc::clone(&table),
            Arc::new(Permissions::new(&packages)),
            features,
            0x30002,
        );
        assert!(
            pm.hasSystemFeature(Some("android.hardware.touchscreen"), 0)
                .unwrap()
        );
        assert!(pm.hasSystemFeature(Some("v.level"), 1).unwrap());
        assert!(!pm.hasSystemFeature(Some("v.level"), 2).unwrap());
        assert!(
            !pm.hasSystemFeature(Some("android.hardware.wifi"), 0)
                .unwrap()
        );
        assert!(!pm.hasSystemFeature(None, 0).unwrap());
        let all = pm.system_available_features();
        let names: Vec<_> = all.iter().map(|f| f.name.as_deref()).collect();
        assert_eq!(
            names,
            [Some("android.hardware.touchscreen"), Some("v.level"), None]
        );
        assert_eq!(all[1].version, 1);
        assert_eq!(all[2].req_gl_es_version, 0x30002);
    }

    /// What a [`PackageEvents`] sink was given.
    #[derive(Default)]
    struct Recorded {
        sends: Mutex<Vec<(Intent, Option<u32>)>>,
        stopped: Mutex<Vec<String>>,
    }

    impl PackageEvents for Recorded {
        fn broadcast_registered(&self, intent: &Intent, uid: Option<u32>) {
            self.sends
                .lock()
                .expect("sends")
                .push((intent.clone(), uid));
        }
        fn force_stop(&self, package: &str) {
            self.stopped
                .lock()
                .expect("stopped")
                .push(package.to_owned());
        }
    }

    /// Package `a` (uid 10 001): receiver `a.R` (exported=false), receiver `a.Pub` (exported), receiver `a.Off` (`android:enabled="false"`); package `b` (uid 10 002) apart.
    fn state_packages() -> Arc<PackageTable> {
        let mut a = record("a");
        let receiver = |class: &str, exported: bool, enabled: bool| {
            let mut r = activity("a", class);
            r.component.exported = exported;
            r.component.enabled = enabled;
            Some(r)
        };
        a.info.receivers = Some(vec![
            receiver("a.R", false, true),
            receiver("a.Pub", true, true),
            receiver("a.Off", false, false),
        ]);
        let mut b = record("b");
        b.uid = 10_002;
        Arc::new(PackageTable::new(Packages::new(
            vec![a, b],
            BTreeMap::new(),
        )))
    }

    fn manager(table: &Arc<PackageTable>) -> (PackageManager, Arc<Recorded>) {
        let events = Arc::new(Recorded::default());
        let pm = PackageManager::new(
            Arc::clone(table),
            Arc::new(Permissions::new(&table.snapshot())),
            Features::default(),
            0,
        )
        .with_events(events.clone());
        (pm, events)
    }

    /// A PackageManager built before a publish answers the new package: it reads the table per call, not the list it had at its constructor.
    #[test]
    fn manager_built_before_publish_answers_the_new_package() {
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![record("a")],
            BTreeMap::new(),
        )));
        let (pm, _events) = manager(&table);
        table.publish(
            Packages::new(vec![record("a"), record("b")], BTreeMap::new())
                .with_user_state_arc(table.user_state_arc()),
        );
        let answer = pm.application_info_for(permission::SYSTEM_UID, Some("b"), 0, USER_SYSTEM);
        assert_eq!(
            answer.and_then(|a| a.item.package_name).as_deref(),
            Some("b")
        );
    }

    fn name(package: &str, class: &str) -> ComponentName {
        ComponentName {
            package: package.to_owned(),
            class: class.to_owned(),
        }
    }

    fn exception(r: binder::Result<()>) -> Option<ExceptionCode> {
        r.err().map(|s| s.exception_code())
    }

    /// setEnabledSettings' refusals in AOSP's order (PackageManagerService.java:3868-4004): state 5 -> IllegalArgumentException; b changing a's component -> SecurityException (no
    /// CHANGE_COMPONENT_ENABLED_STATE); an unknown package -> SecurityException too (the caller is not its app: the ownership test comes first); an undeclared class of a (targetSdk 34 >= 16) ->
    /// IllegalArgumentException. None of them changes the state.
    #[test]
    fn set_component_refusals() {
        let packages = state_packages();
        let (pm, events) = manager(&packages);
        let set = |uid, c: &ComponentName, state| {
            pm.set_enabled_settings(
                1,
                uid,
                &[Setting {
                    target: Target::Component(c),
                    state,
                    flags: 1,
                }],
            )
        };
        assert_eq!(
            exception(set(10_001, &name("a", "a.R"), 5)),
            Some(ExceptionCode::ILLEGAL_ARGUMENT)
        );
        assert_eq!(
            exception(set(
                10_002,
                &name("a", "a.R"),
                COMPONENT_ENABLED_STATE_DISABLED
            )),
            Some(ExceptionCode::SECURITY)
        );
        assert_eq!(
            exception(set(
                10_001,
                &name("zz", "zz.R"),
                COMPONENT_ENABLED_STATE_DISABLED
            )),
            Some(ExceptionCode::SECURITY)
        );
        assert_eq!(
            exception(set(
                10_001,
                &name("a", "a.Missing"),
                COMPONENT_ENABLED_STATE_DISABLED
            )),
            Some(ExceptionCode::ILLEGAL_ARGUMENT)
        );
        assert!(packages.snapshot().user_state().is_empty());
        assert!(events.sends.lock().expect("sends").is_empty());
    }

    fn disable(target: Target<'_>, flags: i32) -> Setting<'_> {
        Setting {
            target,
            state: COMPONENT_ENABLED_STATE_DISABLED,
            flags,
        }
    }

    /// The list form's refusals (PackageManagerService.java:3881-3910): a duplicated component, a duplicated package, a DONT_KILL_APP conflict between components of one package.
    /// Each refused list changes no state and sends nothing.
    #[test]
    fn list_refusals_change_nothing() {
        let packages = state_packages();
        let (pm, events) = manager(&packages);
        let (r, public) = (name("a", "a.R"), name("a", "a.Pub"));
        let cases: Vec<(&str, Vec<Setting<'_>>)> = vec![
            (
                "duplicate component",
                vec![
                    disable(Target::Component(&r), 0),
                    disable(Target::Component(&r), 0),
                ],
            ),
            (
                "duplicate package",
                vec![
                    disable(Target::Application("a"), 0),
                    disable(Target::Application("a"), 0),
                ],
            ),
            (
                "DONT_KILL_APP conflict",
                vec![
                    disable(Target::Component(&r), 1),
                    disable(Target::Component(&public), 0),
                ],
            ),
        ];
        for (what, list) in &cases {
            assert_eq!(
                exception(pm.set_enabled_settings(1, 10_001, list)),
                Some(ExceptionCode::ILLEGAL_ARGUMENT),
                "{what}"
            );
        }
        assert!(packages.snapshot().user_state().is_empty());
        assert!(events.sends.lock().expect("sends").is_empty());
        assert!(events.stopped.lock().expect("stopped").is_empty());
    }

    /// All-or-nothing: the refusal of a late entry (an undeclared class, the third) leaves the first two unchanged; a foreign package's entry (SECURITY, package=) does the same.
    #[test]
    fn list_is_all_or_nothing() {
        let packages = state_packages();
        let (pm, events) = manager(&packages);
        let (r, public, missing) = (name("a", "a.R"), name("a", "a.Pub"), name("a", "a.Missing"));
        let late = [
            disable(Target::Component(&r), 0),
            disable(Target::Component(&public), 0),
            disable(Target::Component(&missing), 0),
        ];
        assert_eq!(
            exception(pm.set_enabled_settings(1, 10_001, &late)),
            Some(ExceptionCode::ILLEGAL_ARGUMENT)
        );
        let foreign = [
            disable(Target::Component(&r), 0),
            disable(Target::Application("b"), 0),
        ];
        assert_eq!(
            exception(pm.set_enabled_settings(1, 10_001, &foreign)),
            Some(ExceptionCode::SECURITY)
        );
        assert!(packages.snapshot().user_state().is_empty());
        assert!(events.sends.lock().expect("sends").is_empty());
        assert!(events.stopped.lock().expect("stopped").is_empty());
    }

    /// Every entry applies, in one save; the broadcast is one per package (both components of a in one intent, stopped once). SYNCHRONOUS (0x2) is not part of the DONT_KILL_APP
    /// conflict test: the pair (SYNCHRONOUS, 0) is accepted.
    #[test]
    fn list_applies_every_entry_and_broadcasts_once_per_package() {
        let packages = state_packages();
        let (pm, events) = manager(&packages);
        let (r, public) = (name("a", "a.R"), name("a", "a.Pub"));
        let list = [
            disable(Target::Component(&r), 2),
            disable(Target::Component(&public), 0),
        ];
        pm.set_enabled_settings(1, 10_001, &list).expect("list");
        let state = packages.snapshot();
        assert_eq!(
            state.user_state().component("a", "a.R"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        assert_eq!(
            state.user_state().component("a", "a.Pub"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        // a.R is not exported: its PACKAGE_CHANGED goes to a's uid alone; a.Pub is exported: a second one to every receiver (BroadcastHelper :351-437).
        // The package gets one force stop.
        let sends = events.sends.lock().expect("sends");
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].1, Some(10_001));
        assert_eq!(sends[1].1, None);
        drop(sends);
        assert_eq!(*events.stopped.lock().expect("stopped"), ["a"]);
    }

    /// DONT_KILL_APP on every component of a package: nothing is sent or stopped now (queued behind BROADCAST_DELAY_DURING_STARTUP), the states are still saved at once.
    #[test]
    fn list_dont_kill_is_queued() {
        let packages = state_packages();
        let (pm, events) = manager(&packages);
        let (r, public) = (name("a", "a.R"), name("a", "a.Pub"));
        let list = [
            disable(Target::Component(&r), 1),
            disable(Target::Component(&public), 1),
        ];
        pm.set_enabled_settings(1, 10_001, &list).expect("list");
        assert_eq!(
            packages.snapshot().user_state().component("a", "a.Pub"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        assert!(events.sends.lock().expect("sends").is_empty());
        assert!(events.stopped.lock().expect("stopped").is_empty());
    }

    /// A whole-application entry stores the application state, and ApplicationInfo shows it: `enabled` false when DISABLED, and for DISABLED_UNTIL_USED only with
    /// MATCH_DISABLED_UNTIL_USED_COMPONENTS (PackageInfoUtils.updateApplicationInfo:405-412); enabledSetting is the stored state.
    #[test]
    fn application_entry_is_seen_through_application_info() {
        let packages = state_packages();
        let (pm, _events) = manager(&packages);
        let app = |flags: i64| {
            pm.application_info_for(permission::SYSTEM_UID, Some("a"), flags, USER_SYSTEM)
                .expect("a")
        };
        assert!(app(0).enabled);
        pm.set_enabled_settings(1, 10_001, &[disable(Target::Application("a"), 0)])
            .expect("disable application");
        assert_eq!(
            packages.snapshot().user_state().application("a"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        assert!(!app(0).enabled);
        assert_eq!(app(0).enabled_setting, COMPONENT_ENABLED_STATE_DISABLED);
        let until_used = [Setting {
            target: Target::Application("a"),
            state: COMPONENT_ENABLED_STATE_DISABLED_UNTIL_USED,
            flags: 0,
        }];
        pm.set_enabled_settings(1, 10_001, &until_used)
            .expect("until used");
        assert!(!app(0).enabled);
        assert!(app(MATCH_DISABLED_UNTIL_USED_COMPONENTS).enabled);
        let default = [Setting {
            target: Target::Application("a"),
            state: COMPONENT_ENABLED_STATE_DEFAULT,
            flags: 0,
        }];
        pm.set_enabled_settings(1, 10_001, &default)
            .expect("default");
        assert!(app(0).enabled);
        assert_eq!(app(0).enabled_setting, COMPONENT_ENABLED_STATE_DEFAULT);
    }

    /// The trait method's own refusals, before any uid check: a null or empty list is IllegalArgumentException, a null entry or one with no name NullPointerException.
    #[test]
    fn list_argument_refusals() {
        let packages = state_packages();
        let (pm, _events) = manager(&packages);
        let empty: Vec<Option<PackageManager_ComponentEnabledSetting>> = Vec::new();
        assert_eq!(
            exception(pm.r#setComponentEnabledSettings(None, USER_SYSTEM, None)),
            Some(ExceptionCode::ILLEGAL_ARGUMENT)
        );
        assert_eq!(
            exception(pm.r#setComponentEnabledSettings(Some(empty.as_slice()), USER_SYSTEM, None)),
            Some(ExceptionCode::ILLEGAL_ARGUMENT)
        );
        let null_entry: [Option<PackageManager_ComponentEnabledSetting>; 1] = [None];
        assert_eq!(
            exception(pm.r#setComponentEnabledSettings(Some(&null_entry), USER_SYSTEM, None)),
            Some(ExceptionCode::NULL_POINTER)
        );
        let nameless = [Some(PackageManager_ComponentEnabledSetting {
            package_name: None,
            component_name: None,
            enabled_state: COMPONENT_ENABLED_STATE_DISABLED,
            enabled_flags: 0,
        })];
        assert_eq!(
            exception(pm.r#setComponentEnabledSettings(Some(&nameless), USER_SYSTEM, None)),
            Some(ExceptionCode::NULL_POINTER)
        );
        assert!(packages.snapshot().user_state().is_empty());
    }

    /// The fixture row's sequence on the PackageManager: a's own receiver a.R DISABLED -> getReceiverInfo null (the one filter, Packages::answer), MATCH_DISABLED_COMPONENTS still finds it;
    /// DEFAULT -> found; the manifest-disabled a.Off ENABLED -> found. A change without DONT_KILL_APP sends PACKAGE_CHANGED at once to a's uid only (a.R is not exported) and stops a; a repeat
    /// changes nothing and sends nothing.
    #[test]
    fn set_component_changes_resolution() {
        let packages = state_packages();
        let (pm, events) = manager(&packages);
        let list = packages.snapshot();
        let p = list.by_name("a").expect("a");
        let receiver = |class: &str, flags: i64| {
            p.receiver(class)
                .cloned()
                .filter(|r| list.answer(&mut r.component.clone(), flags))
                .is_some()
        };
        let set = |c: &str, state, flags| {
            pm.set_enabled_settings(
                1,
                10_001,
                &[Setting {
                    target: Target::Component(&name("a", c)),
                    state,
                    flags,
                }],
            )
        };
        assert!(receiver("a.R", 0) && !receiver("a.Off", 0));
        set("a.R", COMPONENT_ENABLED_STATE_DISABLED, 0).expect("disable");
        assert_eq!(
            list.user_state().component("a", "a.R"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        assert!(!receiver("a.R", 0));
        assert!(receiver("a.R", MATCH_DISABLED_COMPONENTS));
        {
            let sends = events.sends.lock().expect("sends");
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].1, Some(10_001));
            assert_eq!(sends[0].0.package.as_deref(), Some("a"));
        }
        assert_eq!(*events.stopped.lock().expect("stopped"), ["a"]);
        set("a.R", COMPONENT_ENABLED_STATE_DISABLED, 0).expect("repeat");
        assert_eq!(events.sends.lock().expect("sends").len(), 1);
        set("a.R", COMPONENT_ENABLED_STATE_DEFAULT, 1).expect("default");
        assert!(receiver("a.R", 0));
        set("a.Off", COMPONENT_ENABLED_STATE_ENABLED, 1).expect("enable");
        assert!(receiver("a.Off", 0));
        // DONT_KILL_APP: the broadcast waits (BROADCAST_DELAY_DURING_STARTUP), nothing stopped
        assert_eq!(events.sends.lock().expect("sends").len(), 1);
        assert_eq!(events.stopped.lock().expect("stopped").len(), 1);
    }

    /// A package monitor hears a component change once, all components in one intent (notifyPackageChanged), when its uid may see the package: b (10 002) does not see a, a itself does.
    #[test]
    fn package_monitors_hear_package_changed() {
        use crate::package_monitor::test_support::Recorder;
        let packages = state_packages();
        let (pm, _events) = manager(&packages);
        let (own, other) = (Recorder::new(), Recorder::new());
        pm.monitors()
            .register(own.clone(), 0, 10_001)
            .expect("register");
        pm.monitors()
            .register(other.clone(), 0, 10_002)
            .expect("register");
        pm.set_enabled_settings(
            1,
            10_001,
            &[Setting {
                target: Target::Component(&name("a", "a.R")),
                state: COMPONENT_ENABLED_STATE_DISABLED,
                flags: 0,
            }],
        )
        .expect("disable");
        assert_eq!((own.count(), other.count()), (1, 0));
    }

    fn with_properties(package: &str, uid: u32, props: &[(i32, &str, &str)]) -> PackageRecord {
        use crate::installed::Declared;
        use atl_parcelables::codecs::android::content::pm::PackageManager_Property::PropertyValue;
        let mut r = record(package);
        r.uid = uid;
        r.properties = props
            .iter()
            .map(|&(location, name, value)| Declared {
                location,
                property: PackageManager_Property {
                    name: Some(name.to_owned()),
                    package_name: Some(package.to_owned()),
                    class_name: None,
                    value: PropertyValue::String(Some(value.to_owned())),
                },
            })
            .collect();
        r
    }

    /// PackageProperty.queryProperty: by name and location, only from packages the caller can see (b 10 002 cannot see a, but sees its own); an unknown location or name is empty.
    #[test]
    fn query_property_by_name_location_and_visibility() {
        use crate::installed::{TYPE_ACTIVITY, TYPE_APPLICATION};
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![
                with_properties(
                    "a",
                    10_001,
                    &[
                        (TYPE_APPLICATION, "p", "a-app"),
                        (TYPE_ACTIVITY, "p", "a-act"),
                    ],
                ),
                with_properties(
                    "b",
                    10_002,
                    &[
                        (TYPE_APPLICATION, "p", "b-app"),
                        (TYPE_APPLICATION, "q", "b-q"),
                    ],
                ),
            ],
            BTreeMap::new(),
        )));
        let (pm, _events) = manager(&table);
        let values = |caller, name, location| -> Vec<String> {
            pm.properties_for(caller, name, location)
                .into_iter()
                .map(|p| format!("{:?}", p.value))
                .collect()
        };
        assert_eq!(
            values(10_001, "p", TYPE_APPLICATION),
            [r#"String(Some("a-app"))"#]
        );
        assert_eq!(
            values(10_001, "p", TYPE_ACTIVITY),
            [r#"String(Some("a-act"))"#]
        );
        assert_eq!(
            values(10_002, "p", TYPE_APPLICATION),
            [r#"String(Some("b-app"))"#]
        );
        assert_eq!(
            values(permission::SYSTEM_UID, "p", TYPE_APPLICATION),
            [r#"String(Some("a-app"))"#, r#"String(Some("b-app"))"#]
        );
        assert!(values(10_001, "p", 9).is_empty());
        assert!(values(10_001, "missing", TYPE_APPLICATION).is_empty());
    }

    /// isDeviceUpgrading answers the boot's upgrade check, false unless set.
    #[test]
    fn device_upgrading_is_the_boot_flag() {
        let table = state_packages();
        let (pm, _events) = manager(&table);
        assert!(!pm.isDeviceUpgrading().expect("answer"));
        assert!(pm.with_upgrade(true).isDeviceUpgrading().expect("answer"));
    }

    /// sendPackageChangedBroadcastInternal's split (BroadcastHelper.java:351-437) and sendPackageChangedBroadcastWithPermissions' Intent (:439-470), doSendBroadcast's flags: a.R (not exported) ->
    /// setPackage(a), a's uid only; a.Pub (exported) -> every registered receiver. FLAG_RECEIVER_REGISTERED_ONLY 0x40000000 | FLAG_RECEIVER_REGISTERED_ONLY_BEFORE_BOOT 0x04000000 (Intent.java:7582,
    /// :7640); data `package:a`; extras name the first component, the list, DONT_KILL_APP, a's uid and user 0.
    #[test]
    fn package_changed_intents() {
        use atl_parcelables::codecs::android::os::Bundle::Value;
        let packages = state_packages();
        let list = packages.snapshot();
        let p = list.by_name("a").expect("a");
        let sends = package_changed_sends(p, &["a.R".to_owned(), "a.Pub".to_owned()], true);
        assert_eq!(sends.len(), 2);
        let (own, uid) = &sends[0];
        assert_eq!(*uid, Some(10_001));
        assert_eq!(own.package.as_deref(), Some("a"));
        assert_eq!(
            own.action.as_deref(),
            Some("android.intent.action.PACKAGE_CHANGED")
        );
        assert_eq!(own.data.as_deref(), Some("package:a"));
        assert_eq!(own.flags, 0x4400_0000);
        let extras = own
            .extras
            .as_ref()
            .expect("extras")
            .entries()
            .expect("entries");
        let get = |k: &str| extras.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(
            get("android.intent.extra.changed_component_name"),
            Some(Value::String(Some("a.R".into())))
        );
        assert_eq!(
            get("android.intent.extra.changed_component_name_list"),
            Some(Value::StringArray(Some(vec![Some("a.R".into())])))
        );
        assert_eq!(
            get("android.intent.extra.DONT_KILL_APP"),
            Some(Value::Bool(true))
        );
        assert_eq!(get("android.intent.extra.UID"), Some(Value::Int(10_001)));
        assert_eq!(get("android.intent.extra.user_handle"), Some(Value::Int(0)));
        let (public, uid) = &sends[1];
        assert_eq!(*uid, None);
        assert_eq!(public.package, None);
    }
}
