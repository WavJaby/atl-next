// SPDX-License-Identifier: AGPL-3.0-or-later
//! One installed package as the services hold it (maintainer option I): the installer's PackageInfo (PackageInfoCommonUtils.generate over AOSP's own parse) with PMS's per-install fields set on it once
//! ([`InstallFields::apply`]), the intent filters and `<uses-library>` lists PackageInfo does not carry (installer frames), and the install's uid, instruction set, grants and GL driver.
//! Every IPackageManager answer is a clone of a stored info, filtered by the caller's flags ([`answer`]): nothing is re-derived from the manifest.

use atl_parcelables::android::content::pm::{
    ActivityInfo, ApplicationInfo, InstrumentationInfo, PackageInfo, PermissionInfo, ProviderInfo,
    ServiceInfo,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use atl_parcelables::parts::{ComponentInfo, ParsedIntentInfo};
use atl_services_types::default_permissions::{Cert, DefaultGrants};
use atl_services_types::installer_output::Kind;
use atl_services_types::packages::{Library, LibraryNode, used_libraries};
use atl_services_types::permission::{self, PermissionState};
use atl_services_types::system_config::{PrivappAllowlist, allowlist_of};

use atl_parcelables::android::content::{IntentFilter, SyncAdapterType};

use crate::activity::{intent_key, security};
use crate::activity_start::Declared;
use crate::broadcast;
use crate::desktop_bounds::{ActivityInput, ActivityOrientation};
use crate::installed::{ComponentIntents, Queries, UsesLibrary};
use crate::package_list::PackageList;
use crate::package_state::{PackageUserStates, is_enabled};
use crate::signing::{Lineage, PERMISSION};

/// PackageManager.GET_META_DATA (PackageManager.java).
pub const GET_META_DATA: i64 = 0x80;
pub use crate::package_state::MATCH_DISABLED_COMPONENTS;
const ACTION_MAIN: &str = "android.intent.action.MAIN";
const CATEGORY_LAUNCHER: &str = "android.intent.category.LAUNCHER";
const ACTION_MANAGE_PERMISSIONS: &str = "android.intent.action.MANAGE_PERMISSIONS";
const ACTION_DOMAINS_NEED_VERIFICATION: &str = "android.intent.action.DOMAINS_NEED_VERIFICATION";
const CATEGORY_DEFAULT: &str = "android.intent.category.DEFAULT";
/// The bind action of a store billing service (Play Billing library BillingClient).
const BILLING_BIND: &str = "com.android.vending.billing.InAppBillingService.BIND";
/// AOSP's Provision (packages/apps/Provision), the setup wizard of a device without a vendor's.
pub(crate) const PROVISION_PACKAGE: &str = "com.android.provision";
/// Build.VERSION_CODES.R: FILTER_APPLICATION_QUERY is enabled from R on (PackageManager.java:5684-5686), so an app below it sees every package.
const VERSION_CODES_R: i32 = 30;
pub(crate) use atl_services_types::system_packages::{
    FLAG_PERSISTENT, FLAG_SYSTEM, FLAG_UPDATED_SYSTEM_APP, PARTITION_PRIVATE_FLAGS,
    PRIVATE_FLAG_PRIVILEGED,
};
/// (package, app id) of the platform packages a device image installs but ATL ships no APK for, as getPackageUid answers them there. com.android.shell: frameworks/base/packages/Shell
/// AndroidManifest.xml sharedUserId android.uid.shell = SHELL_UID; `am start` (atl-am) names it as its calling package (ActivityManagerShellCommand SHELL_PACKAGE_NAME).
const PLATFORM_PACKAGES: [(&str, u32); 1] = [("com.android.shell", permission::SHELL_UID)];

/// What com.android.shell's manifest holds (frameworks/base/packages/Shell/AndroidManifest.xml `<uses-permission>`) that a service here asks of it: no APK, so no grant state answers.
/// One row per consumer: the background-start check of an `am start` ([`crate::activity_start::Background::of`]).
const SHELL_GRANTS: [&str; 1] = [crate::activity_start::START_ACTIVITIES_FROM_BACKGROUND];

/// One installed package.
#[derive(Debug, Clone)]
pub struct PackageRecord {
    /// generate's PackageInfo with every GET_* the installer asks for (INFO_FLAGS), PMS's per-install fields applied
    pub info: PackageInfo,
    pub intents: Vec<ComponentIntents>,
    pub libraries: Vec<UsesLibrary>,
    /// `<uses-native-library>`s as the parse keeps them (required first): the install refuses a required one the registry lacks (install.rs); used_libraries lists them above targetSdk 30
    pub native_libraries: Vec<UsesLibrary>,
    /// manifest `forceQueryable` (AndroidPackage.isForceQueryable); honoured for system packages only (`Packages::visible`)
    pub force_queryable: bool,
    /// manifest `<queries>`: what this package may see of others (`Packages::visible`)
    pub queries: Queries,
    /// manifest `<protected-broadcast>`s, kept for a system package only (ScanPackageUtils.java:936-939 clears them for the rest): `Packages::is_protected_broadcast`
    pub protected_broadcasts: Vec<String>,
    /// manifest `<property>`s (PackageProperty's index of this package): IPackageManager.queryProperty
    pub properties: Vec<crate::installed::Declared>,
    /// the `<account-authenticator>`s read from this package's services (AccountAuthenticatorCache): the account service's types and managed types
    pub authenticators: Vec<crate::installed::Authenticator>,
    /// the `<sync-adapter>`s read from this package's services: [`Packages::sync_adapters`]
    pub sync_adapters: Vec<crate::installed::SyncAdapter>,
    /// the MAIN/LAUNCHER candidates' labels (the installer's launcher frames, icons moved to the icon store: launcher_entries.rs)
    pub launcher: Vec<crate::installed::LauncherActivity>,
    /// the activities whose theme leaves the one below them visible: [`PackageRecord::occludes_parent`]
    pub see_through: Vec<String>,
    /// the capability flags of its past signing certificates ([`PackageRecord::lineage`])
    pub past_capabilities: Vec<i32>,
    /// who installed it (PackageSetting.installSource), as its settings row holds it
    pub install_source: crate::install_source::InstallSource,
    pub uid: u32,
    /// The instruction set the process runs (arches.toml row key): primaryCpuAbi's, else the device's first (InstructionSets.getPrimaryInstructionSet); zygote's `--instruction-set`.
    pub instruction_set: String,
}

fn listed<T>(v: &Option<Vec<Option<T>>>) -> impl Iterator<Item = &T> {
    v.iter().flatten().flatten()
}

impl PackageRecord {
    pub fn name(&self) -> &str {
        self.info.package_name.as_deref().unwrap_or_default()
    }

    /// The package's ApplicationInfo; the installer's output always carries one (installed::decode).
    pub fn app(&self) -> &ApplicationInfo {
        static NONE: std::sync::OnceLock<ApplicationInfo> = std::sync::OnceLock::new();
        self.info
            .application_info
            .as_ref()
            .unwrap_or_else(|| NONE.get_or_init(ApplicationInfo::default))
    }

    /// The package's signers as the signature decisions read them.
    pub fn lineage(&self) -> Lineage<'_> {
        Lineage::of(self.info.signing_info.as_ref(), &self.past_capabilities)
    }

    /// ApplicationInfo.processName: generate fills it (`<application android:process>`, else the package name).
    pub fn process_name(&self) -> &str {
        self.app().process_name.as_deref().unwrap_or(self.name())
    }

    /// Activities and activity-aliases in manifest order (an alias has `targetActivity`).
    pub fn activities(&self) -> impl Iterator<Item = &ActivityInfo> {
        listed(&self.info.activities)
    }

    pub fn receivers(&self) -> impl Iterator<Item = &ActivityInfo> {
        listed(&self.info.receivers)
    }

    pub fn services(&self) -> impl Iterator<Item = &ServiceInfo> {
        listed(&self.info.services)
    }

    pub fn providers(&self) -> impl Iterator<Item = &ProviderInfo> {
        listed(&self.info.providers)
    }

    pub fn instrumentation(&self) -> impl Iterator<Item = &InstrumentationInfo> {
        listed(&self.info.instrumentation)
    }

    /// `<uses-permission>` as the parse kept them (maxSdkVersion and required-feature already applied).
    pub fn requested_permissions(&self) -> impl Iterator<Item = &str> {
        listed(&self.info.requested_permissions).map(String::as_str)
    }

    /// The `<permission>`s the package defines.
    pub fn permission_decls(&self) -> impl Iterator<Item = &PermissionInfo> {
        listed(&self.info.permissions)
    }

    /// The `<intent-filter>`s of component `name` of `kind` (empty when it has none).
    pub fn intents(&self, kind: Kind, name: &str) -> &[ParsedIntentInfo] {
        self.component(kind, name)
            .map_or(&[], ComponentIntents::intents)
    }

    /// [`ComponentIntents::matching`] of component `name` of `kind`.
    pub fn matching(
        &self,
        kind: Kind,
        name: &str,
    ) -> impl Iterator<Item = (&ParsedIntentInfo, &IntentFilter, &broadcast::Filter)> {
        self.component(kind, name)
            .into_iter()
            .flat_map(ComponentIntents::matching)
    }

    fn component(&self, kind: Kind, name: &str) -> Option<&ComponentIntents> {
        self.intents
            .iter()
            .find(|c| c.kind == kind && c.name == name)
    }

    pub fn activity(&self, class: &str) -> Option<&ActivityInfo> {
        self.activities().find(|a| named(&a.component, class))
    }

    /// The initial ActivityRecord.mOccludesParent of a record of the activity `class`.
    pub fn occludes_parent(&self, class: &str) -> bool {
        !self.see_through.iter().any(|c| c == class)
    }

    pub fn receiver(&self, class: &str) -> Option<&ActivityInfo> {
        self.receivers().find(|a| named(&a.component, class))
    }

    pub fn service(&self, class: &str) -> Option<&ServiceInfo> {
        self.services().find(|s| named(&s.component, class))
    }

    pub fn provider(&self, class: &str) -> Option<&ProviderInfo> {
        self.providers().find(|p| named(&p.component, class))
    }

    /// The package declares a component (activity or alias, receiver, service or provider) named `class` (AndroidPackageUtils.hasComponentClassName).
    pub fn has_component(&self, class: &str) -> bool {
        self.activity(class).is_some()
            || self.receiver(class).is_some()
            || self.service(class).is_some()
            || self.provider(class).is_some()
    }

    /// The component `class` is declared and not exported (BroadcastHelper.getAllNotExportedComponents' test; an undeclared name counts as exported there).
    pub fn not_exported(&self, class: &str) -> bool {
        let comps = self
            .activity(class)
            .map(|a| &a.component)
            .or_else(|| self.receiver(class).map(|r| &r.component))
            .or_else(|| self.service(class).map(|s| &s.component))
            .or_else(|| self.provider(class).map(|p| &p.component));
        comps.is_some_and(|c| !c.exported)
    }
}

/// PackageManagerService.isProtectedBroadcast's prefix rules (PackageManagerService.java:5529-5532), before the declared list.
const PROTECTED_BROADCAST_PREFIXES: [&str; 4] = [
    "android.net.netmon.lingerExpired",
    "com.android.server.sip.SipWakeupTimer",
    "com.android.internal.telephony.data-reconnect",
    "android.net.netmon.launchCaptivePortalApp",
];

/// The installed packages, the shared libraries (SystemConfig `<library>`) they may use, and user 0's package state over them ([`PackageUserStates`]); one user (0).
#[derive(Debug, Default)]
pub struct Packages {
    list: PackageList,
    libraries: BTreeMap<String, Library>,
    /// PackageSetting.disabled (Settings.disableSystemPackageLPw): the system copy an installed update hides, by name. Not in `list`; it answers nothing.
    disabled_system: BTreeMap<String, PackageRecord>,
    /// the table's state, shared by every list of one table: [`PackageTable::publish`] refuses a list that does not carry it
    user: Arc<PackageUserStates>,
}

impl Packages {
    /// The packages with an empty package state kept in memory only ([`Packages::with_user_state`] gives the saved one).
    pub fn new(list: Vec<PackageRecord>, libraries: BTreeMap<String, Library>) -> Self {
        Packages {
            list: PackageList::new(list),
            libraries,
            disabled_system: BTreeMap::new(),
            user: Arc::new(PackageUserStates::default()),
        }
    }

    /// These packages with `disabled` as their hidden system copies (the boot scan's, or the ones a publish displaced).
    pub fn with_disabled(self, disabled: BTreeMap<String, PackageRecord>) -> Self {
        Packages {
            disabled_system: disabled,
            ..self
        }
    }

    #[cfg(test)]
    fn grants_computed(&self) -> usize {
        self.list.computed()
    }

    /// The system copies hidden by an installed update, by name (Settings' disabled packages).
    pub fn disabled_system(&self) -> &BTreeMap<String, PackageRecord> {
        &self.disabled_system
    }

    /// PackageManagerService.isProtectedBroadcast (:5526-5540): the prefix rules, then mProtectedBroadcasts = every package's `<protected-broadcast>`s (framework-res's: package `android`). A null action is not protected.
    pub fn is_protected_broadcast(&self, action: Option<&str>) -> bool {
        let Some(action) = action else {
            return false;
        };
        PROTECTED_BROADCAST_PREFIXES
            .iter()
            .any(|p| action.starts_with(p))
            || self
                .list
                .iter()
                .any(|p| p.protected_broadcasts.iter().any(|a| a == action))
    }

    /// The SystemConfig libraries the packages may use, by name (a native one's file is its soname, SystemConfig.java:2140-2141).
    pub fn libraries(&self) -> &BTreeMap<String, Library> {
        &self.libraries
    }

    /// These packages with `user` as user 0's package state (the services' start: [`PackageUserStates::load`]).
    pub fn with_user_state(self, user: PackageUserStates) -> Self {
        Packages {
            user: Arc::new(user),
            ..self
        }
    }

    /// These packages with the table's shared state ([`PackageTable::user_state_arc`]): the kind of list [`PackageTable::publish`] takes.
    pub fn with_user_state_arc(self, user: Arc<PackageUserStates>) -> Self {
        Packages { user, ..self }
    }

    /// These packages with `records` in place: each replaces the stored record of its name, a new name is appended. Libraries and the user state are kept
    /// (the list is cloned: tens of packages).
    pub fn with_records(&self, records: Vec<PackageRecord>) -> Packages {
        let mut list = self.list.to_vec();
        for r in records {
            match list.iter().position(|p| p.name() == r.name()) {
                Some(i) => list[i] = r,
                None => list.push(r),
            }
        }
        Packages {
            list: PackageList::new(list),
            libraries: self.libraries.clone(),
            disabled_system: self.disabled_system.clone(),
            user: Arc::clone(&self.user),
        }
    }

    /// PackageManagerInternal.hasSignatureCapability(server uid, client uid, capability), by the uids' SigningDetails.
    pub fn has_signature_capability(&self, server: u32, client: u32, capability: i32) -> bool {
        self.uid_lineage(server)
            .has_signature_capability(&self.uid_lineage(client), capability)
    }

    /// ComputerEngine.getSigningDetails(uid) (:2986): the package's, or its shared user's merged ones; no package = UNKNOWN.
    fn uid_lineage(&self, uid: u32) -> Lineage<'_> {
        self.by_app_id(permission::app_id(uid))
            .map(PackageRecord::lineage)
            .reduce(Lineage::merge_restricted)
            .unwrap_or_default()
    }

    /// User 0's package state (IPackageManager's component-state calls read and change it).
    pub fn user_state(&self) -> &PackageUserStates {
        &self.user
    }

    /// PackageUserStateUtils.isEnabled for the stored component `c` (its package and class names, its manifest `enabled` and its application's) against user 0's state: the one test every resolution
    /// applies (queries through [`Packages::answer`], the launcher, starts, binds and broadcasts).
    pub fn enabled(&self, c: &ComponentInfo, flags: i64) -> bool {
        let package = c.item.package_name.as_deref().unwrap_or_default();
        let class = c.item.name.as_deref().unwrap_or_default();
        is_enabled(
            c.application_info.enabled,
            c.enabled,
            self.user.application(package),
            self.user.component(package, class),
            flags,
        )
    }

    /// [`Packages::enabled`] for a `<service>` of `p` as `caller` sees it. With in-app purchases off, a service holding a filter for the store's billing bind action is a disabled component
    /// to every caller outside `p`: the app finds no billing service, as on a device without a store that sells.
    pub fn service_enabled(
        &self,
        caller: u32,
        p: &PackageRecord,
        c: &ComponentInfo,
        flags: i64,
    ) -> bool {
        let class = c.item.name.as_deref().unwrap_or_default();
        let billing_off = flags & MATCH_DISABLED_COMPONENTS == 0
            && !self.user.in_app_purchases()
            && permission::app_id(caller) != permission::app_id(p.uid)
            && p.intents(Kind::ServiceIntents, class).iter().any(|i| {
                i.intent_filter
                    .as_ref()
                    .is_some_and(|f| f.actions.iter().flatten().any(|a| a == BILLING_BIND))
            });
        !billing_off && self.enabled(c, flags)
    }

    /// A stored component cut to the caller's `flags` (PackageInfoUtils.generate*Info): the component's meta-data only with GET_META_DATA (its ApplicationInfo is the caller's to set: crate::package::Answer); false = filtered out, a
    /// component [`Packages::enabled`] rejects for `flags` (PackageStateUtils.isEnabledAndMatches).
    pub fn answer(&self, c: &mut ComponentInfo, flags: i64) -> bool {
        if !self.enabled(c, flags) {
            return false;
        }
        trim(c, flags);
        true
    }

    /// LauncherApps' activity list of `p`: the enabled activities and aliases with a MAIN + LAUNCHER filter, in manifest order (PMS queryIntentActivities' order for the launcher's query;
    /// a disabled component matches no query).
    pub fn launchers<'a>(&self, p: &'a PackageRecord) -> impl Iterator<Item = &'a ActivityInfo> {
        p.activities()
            .filter(|a| self.enabled(&a.component, 0))
            .filter(|a| {
                let name = a.component.item.name.as_deref().unwrap_or_default();
                p.intents(Kind::ActivityIntents, name).iter().any(launches)
            })
    }

    /// The launcher entry of `p`: the first of [`Packages::launchers`]. The caller starts its `targetActivity` when set (an alias), keeping the alias as the component name.
    pub fn launcher<'a>(&self, p: &'a PackageRecord) -> Option<&'a ActivityInfo> {
        self.launchers(p).next()
    }

    /// Whether `class` of `p` is an enabled activity or alias with a MAIN + LAUNCHER filter (ShortcutService.injectIsMainActivity's query).
    pub fn is_launcher(&self, p: &PackageRecord, class: &str) -> bool {
        p.activities().any(|a| {
            named(&a.component, class)
                && self.enabled(&a.component, 0)
                && p.intents(Kind::ActivityIntents, class).iter().any(launches)
        })
    }

    /// getServiceInfo's answer (ComputerEngine.getServiceInfo): `p`'s stored ServiceInfo filtered by `flags` ([`Packages::answer`]); None for a class the package does not declare or a disabled one
    /// without MATCH_DISABLED_COMPONENTS.
    pub fn service_info(
        &self,
        caller: u32,
        p: &PackageRecord,
        class: &str,
        flags: i64,
    ) -> Option<ServiceInfo> {
        let mut out = p.service(class)?.clone();
        (self.service_enabled(caller, p, &out.component, flags)
            && self.answer(&mut out.component, flags))
        .then_some(out)
    }

    /// getPermissionControllerPackageName: PMS.getRequiredPermissionControllerLPr (PackageManagerService.java:2700-2716) resolves ACTION_MANAGE_PERMISSIONS + CATEGORY_DEFAULT among system
    /// packages (MATCH_SYSTEM_ONLY: ApplicationInfo FLAG_SYSTEM) and wants exactly one match, a privileged app. AOSP throws at boot otherwise; here None = no controller installed (no package
    /// is a system package until runtime-permissions S4 installs PermissionController).
    pub fn permission_controller(&self) -> Option<&str> {
        let only = self.sole_system_match(Kind::ActivityIntents, false, |i| {
            has(i, ACTION_MANAGE_PERMISSIONS, CATEGORY_DEFAULT)
        })?;
        (only.app().private_flags & PRIVATE_FLAG_PRIVILEGED != 0).then(|| only.name())
    }

    /// getSetupWizardPackageNameImpl (PackageManagerService.java:3663-3677): the one system activity, disabled ones included, for ACTION_MAIN + CATEGORY_SETUP_WIZARD; none or several -> None.
    pub fn setup_wizard(&self) -> Option<&str> {
        self.sole_system_match(Kind::ActivityIntents, true, setup_wizard_filter)
            .map(PackageRecord::name)
    }

    /// The first-boot adaptation's rule (atld `--skip-setup-wizard`): `package` is a setup wizard by [`Self::setup_wizard`]'s query and not AOSP's Provision. A device has one (a product's own
    /// replaces Provision at build); ATL places Provision beside an import's, so the switch says which one does first-boot setup.
    pub fn vendor_setup_wizard(&self, package: &str) -> bool {
        package != PROVISION_PACKAGE
            && self
                .system_matches(Kind::ActivityIntents, true, setup_wizard_filter)
                .any(|(p, _)| p.name() == package)
    }

    /// getRequiredSdkSandboxPackageName (PackageManagerService.java:3697-3714): the one enabled system service for SdkSandboxManagerLocal.SERVICE_INTERFACE. AOSP throws at boot for none or several;
    /// here None (no sandbox package installed).
    pub fn sdk_sandbox(&self) -> Option<&str> {
        const SERVICE_INTERFACE: &str = "com.android.sdksandbox.SdkSandboxService";
        self.sole_system_match(Kind::ServiceIntents, false, |i| {
            i.intent_filter
                .as_ref()
                .is_some_and(|f| f.actions.iter().flatten().any(|a| a == SERVICE_INTERFACE))
        })
        .map(PackageRecord::name)
    }

    /// The home app of a device where none was chosen (SliceManagerService.getDefaultHome :590-617, as ShortcutService's): the system home activity of the highest priority, the last of equals;
    /// None without one. A filter of a non-privileged app counts as priority 0 at most (ComponentResolver.adjustPriority).
    pub fn system_home(&self) -> Option<&str> {
        const CATEGORY_HOME: &str = "android.intent.category.HOME";
        let home = |i: &ParsedIntentInfo| {
            has(i, ACTION_MAIN, CATEGORY_HOME) && has(i, ACTION_MAIN, CATEGORY_DEFAULT)
        };
        self.system_matches(Kind::ActivityIntents, false, home)
            .max_by_key(|(p, priority)| {
                if p.app().private_flags & PRIVATE_FLAG_PRIVILEGED != 0 {
                    *priority
                } else {
                    (*priority).min(0)
                }
            })
            .map(|(p, _)| p.name())
    }

    /// getDomainVerificationAgentComponentNameLPr (PackageManagerService.java:2751-2785): among the system packages' enabled receivers for ACTION_DOMAINS_NEED_VERIFICATION, those whose package
    /// `holds` DOMAIN_VERIFICATION_AGENT; the highest priority wins, the first of equals (`cur.priority > best.priority`); None without one. A filter of a non-privileged app counts as priority 0 at
    /// most (ComponentResolver.adjustPriority). Not modelled: the legacy v1 agent (ACTION_INTENT_FILTER_NEEDS_VERIFICATION), which DomainVerificationProxy.makeProxy only pairs with a v2 agent of its package.
    pub fn domain_verification_agent(
        &self,
        holds: impl Fn(&PackageRecord) -> bool,
    ) -> Option<&str> {
        let mut best: Option<(&PackageRecord, i32)> = None;
        let candidates = self.system_matches(Kind::ReceiverIntents, false, |i| {
            i.intent_filter.as_ref().is_some_and(|f| {
                f.actions
                    .iter()
                    .flatten()
                    .any(|a| a == ACTION_DOMAINS_NEED_VERIFICATION)
            })
        });
        for (p, priority) in candidates {
            if !holds(p) {
                continue;
            }
            let priority = if p.app().private_flags & PRIVATE_FLAG_PRIVILEGED != 0 {
                priority
            } else {
                priority.min(0)
            };
            if best.is_none_or(|(_, b)| priority > b) {
                best = Some((p, priority));
            }
        }
        best.map(|(p, _)| p.name())
    }

    /// PMS's "exactly one" lookups: the package of the single [`Self::system_matches`] entry, None for none or several.
    fn sole_system_match(
        &self,
        kind: Kind,
        disabled_too: bool,
        filter: impl Fn(&ParsedIntentInfo) -> bool,
    ) -> Option<&PackageRecord> {
        let mut matches = self.system_matches(kind, disabled_too, filter);
        match (matches.next(), matches.next()) {
            (Some((only, _)), None) => Some(only),
            _ => None,
        }
    }

    /// The system packages' (MATCH_SYSTEM_ONLY: ApplicationInfo FLAG_SYSTEM) components of `kind` (activities, receivers or services) with an intent filter `filter` admits, enabled ones only unless
    /// `disabled_too` (MATCH_DISABLED_COMPONENTS): per component, as the ResolveInfo lists are, its package and the first such filter's priority.
    fn system_matches(
        &self,
        kind: Kind,
        disabled_too: bool,
        filter: impl Fn(&ParsedIntentInfo) -> bool,
    ) -> impl Iterator<Item = (&PackageRecord, i32)> {
        let filter = &filter;
        let matches: Vec<(&PackageRecord, i32)> = self
            .list
            .iter()
            .filter(|p| p.app().flags & FLAG_SYSTEM != 0)
            .flat_map(|p| {
                let components: Vec<&ComponentInfo> = match kind {
                    Kind::ActivityIntents => p.activities().map(|a| &a.component).collect(),
                    Kind::ReceiverIntents => p.receivers().map(|r| &r.component).collect(),
                    Kind::ServiceIntents => p.services().map(|s| &s.component).collect(),
                    _ => Vec::new(),
                };
                components
                    .into_iter()
                    .filter(move |c| disabled_too || self.enabled(c, 0))
                    .filter_map(move |c| {
                        let name = c.item.name.as_deref().unwrap_or_default();
                        let hit = p.intents(kind, name).iter().find(|i| filter(i))?;
                        Some((p, hit.intent_filter.as_ref().map_or(0, |f| f.priority)))
                    })
            })
            .collect();
        matches.into_iter()
    }

    pub fn by_name(&self, name: &str) -> Option<&PackageRecord> {
        self.list.index_of(name).map(|i| &self.list[i])
    }

    /// Packages whose uid has `app_id` (shared uids give several).
    pub fn by_app_id(&self, app_id: u32) -> impl Iterator<Item = &PackageRecord> {
        self.list.of_app_id(app_id).iter().map(|&i| &self.list[i])
    }

    /// isSameApp (PackageManagerInternal, PackageManagerService.java:7204-7216): getPackageUid(`package`) has `uid`'s app id, shared uids included; the platform packages ATL ships no APK for
    /// ([`PLATFORM_PACKAGES`]) answer their system image uid.
    pub fn is_same_app(&self, package: &str, uid: u32) -> bool {
        let app_id = permission::app_id(uid);
        PLATFORM_PACKAGES.contains(&(package, app_id))
            || self.by_app_id(app_id).any(|p| p.name() == package)
    }

    /// AppOpsManager.checkPackage (AppOpsManager.java :10010-10018): SecurityException unless `package` is one of `uid`'s.
    pub fn check_package(&self, uid: u32, package: Option<&str>) -> binder::Result<()> {
        let package = package.unwrap_or_default();
        if self.is_same_app(package, uid) {
            return Ok(());
        }
        Err(security(&format!(
            "Package {package} does not belong to {uid}"
        )))
    }

    /// SyncAdaptersCache.getAllServices: the sync adapters of every enabled service, one per (authority, account type). Of two services with one key the first installed stays unless the later one
    /// is in the system image (RegisteredServicesCache.generateServicesMap).
    pub fn sync_adapters(&self) -> Vec<(&PackageRecord, &SyncAdapterType)> {
        let mut out: Vec<(&PackageRecord, &SyncAdapterType)> = Vec::new();
        for p in self.list.iter() {
            for a in &p.sync_adapters {
                if self
                    .service_info(permission::SYSTEM_UID, p, &a.service, 0)
                    .is_none()
                {
                    continue;
                }
                let key = |t: &SyncAdapterType| (t.authority.clone(), t.account_type.clone());
                match out.iter_mut().find(|(_, t)| key(t) == key(&a.adapter)) {
                    Some(held) if p.app().flags & FLAG_SYSTEM != 0 => *held = (p, &a.adapter),
                    Some(_) => {}
                    None => out.push((p, &a.adapter)),
                }
            }
        }
        out
    }

    /// Some enabled provider answers `authority` (resolveContentProvider != null; `android:authorities` is a `;` list).
    pub fn has_provider(&self, authority: &str) -> bool {
        self.list.iter().any(|p| {
            p.providers().any(|x| {
                x.authority
                    .as_deref()
                    .is_some_and(|a| a.split(';').any(|a| a == authority))
                    && self.enabled(&x.component, 0)
            })
        })
    }

    /// Every package, in install order.
    pub fn all(&self) -> &[PackageRecord] {
        &self.list
    }

    /// The instrumentation `class` of `package` and the package declaring it (ComputerEngine's mInstrumentation, keyed by ComponentName).
    pub fn instrumentation(
        &self,
        package: &str,
        class: &str,
    ) -> Option<(&PackageRecord, &InstrumentationInfo)> {
        let p = self.by_name(package)?;
        let i = p
            .instrumentation()
            .find(|i| i.item.name.as_deref() == Some(class))?;
        Some((p, i))
    }

    /// Every instrumentation, with its package, in install order (ComputerEngine.queryInstrumentationAsUser's iteration).
    pub fn all_instrumentation(
        &self,
    ) -> impl Iterator<Item = (&PackageRecord, &InstrumentationInfo)> {
        self.list
            .iter()
            .flat_map(|p| p.instrumentation().map(move |i| (p, i)))
    }

    /// The installed libraries `p` uses: its `<uses-library>`s, then its `<uses-native-library>`s above targetSdk 30 (atl_services_types `used_libraries`), dependencies below each.
    pub fn used_libraries(&self, p: &PackageRecord) -> Vec<LibraryNode> {
        used_libraries(
            &self.libraries,
            p.libraries.iter().map(|l| l.name.as_str()),
            p.native_libraries.iter().map(|l| l.name.as_str()),
            p.app().target_sdk_version,
        )
    }

    /// What `caller` may see of `package` (ComputerEngine shouldFilterApplication, AppsFilterBase.shouldFilterApplicationInternal in AOSP's order): a caller below the first application uid, an app its own package, a target below it (AppsFilterBase:420-427), a force-queryable system package (AppsFilterImpl.addPackageInternal:602-610; config_forceSystemPackagesQueryable and the device list are AOSP's defaults: false, empty), and any package of the caller's app id that `grants` it (a shared uid pools its members' rules, :433-451).
    pub fn visible(&self, caller: u32, package: &str) -> Option<&PackageRecord> {
        let target = self.list.index_of(package)?;
        let p = &self.list[target];
        let own = permission::app_id(p.uid) == permission::app_id(caller);
        let below_app_uids = permission::app_id(p.uid) < permission::FIRST_APPLICATION_UID;
        let force_queryable = p.force_queryable && p.app().flags & FLAG_SYSTEM != 0;
        (permission::sees_all_packages(caller)
            || own
            || below_app_uids
            || force_queryable
            || self
                .list
                .of_app_id(permission::app_id(caller))
                .iter()
                .any(|&c| self.list.granted(c, target)))
        .then_some(p)
    }

    /// ComputerEngine.getPackagesForUidInternalBody (:2004-2033) as `caller` sees it: the packages of `uid`'s app id, each dropped when filtered from the caller (shouldFilterApplication);
    /// None when none is left (ArrayUtils.trimToSize gives null for size 0). PackageManager.getPackagesForUid and the permission checker's resolvePackageName read this.
    pub fn packages_for_uid(&self, caller: u32, uid: u32) -> Option<Vec<&str>> {
        let names: Vec<&str> = self
            .by_app_id(permission::app_id(uid))
            .filter(|p| self.visible(caller, p.name()).is_some())
            .map(PackageRecord::name)
            .collect();
        (!names.is_empty()).then_some(names)
    }

    /// getFlagsForUid's FLAG_SYSTEM: any package of the uid's app id is a system app.
    pub fn uid_system(&self, uid: u32) -> bool {
        self.by_app_id(permission::app_id(uid))
            .any(|p| p.app().flags & FLAG_SYSTEM != 0)
    }

    /// SELinuxMMAC.getSeInfo's isPrivileged (:413-415) for a process of `uid`: its package, or any member of its shared user (SharedUserSetting ORs its packages' private flags), is privileged.
    pub fn uid_privileged(&self, uid: u32) -> bool {
        self.by_app_id(permission::app_id(uid))
            .any(|p| p.app().private_flags & PRIVATE_FLAG_PRIVILEGED != 0)
    }

    /// ComputerEngine.getNameForUid (:4387-4420) as `caller` sees it: a shared user's app id -> `<sharedUserId>:<appId>`, a package's -> its name; None when the app id has none or the caller
    /// may see none of them (shouldFilterApplicationIncludingUninstalled; a shared user is filtered only when every member is). No instant apps, sdk sandboxes or isolated compute apps exist here.
    pub fn name_for_uid(&self, caller: u32, uid: u32) -> Option<String> {
        let app_id = permission::app_id(uid);
        let mut members = self.by_app_id(app_id).peekable();
        let first = *members.peek()?;
        if !members.any(|p| self.visible(caller, p.name()).is_some()) {
            return None;
        }
        Some(match first.info.shared_user_id.as_deref() {
            Some(shared) => format!("{shared}:{app_id}"),
            None => first.name().to_owned(),
        })
    }
}

/// The package list the services read (PackageManagerService.snapshotComputer): a whole Packages at a time, replaced by publish; snapshots already taken keep theirs.
#[derive(Debug)]
pub struct PackageTable {
    current: Mutex<Arc<Packages>>,
}

impl PackageTable {
    /// The list published at start; its user state is the table's for life.
    pub fn new(first: Packages) -> Self {
        PackageTable {
            current: Mutex::new(Arc::new(first)),
        }
    }

    /// The list as published now: a clone of its Arc, the lock held for the clone only.
    pub fn snapshot(&self) -> Arc<Packages> {
        Arc::clone(&self.current.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The user state every list of this table carries: a list for [`PackageTable::publish`] is built with [`Packages::with_user_state_arc`].
    /// Fixed for the table's life (publish keeps it), so the Arc taken here stays the table's.
    pub fn user_state_arc(&self) -> Arc<PackageUserStates> {
        Arc::clone(&self.current.lock().unwrap_or_else(|e| e.into_inner()).user)
    }

    /// Replaces the list. Component state belongs to the table (PMS's Settings, not the list): `next` must carry the table's state, else panic (caller bug: the state set so far would be dropped).
    /// Snapshots already taken keep their list; they share the state, so they read its writes too.
    pub fn publish(&self, next: Packages) {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            Arc::ptr_eq(&next.user, &current.user),
            "PackageTable::publish: next must carry the table's user state (PackageTable::user_state_arc); component state belongs to the table"
        );
        *current = Arc::new(next);
    }
}

/// Whether caller package `c` may see `p`: AppsFilterBase.shouldFilterApplicationInternal's grants in AOSP's order. A target-SDK below R (FILTER_APPLICATION_QUERY off), QUERY_ALL_PACKAGES, `<queries><package>`,
/// `<queries>` intents and providers, instrumentation either way (AppsFilterImpl.pkgInstruments), a permission `c` requests that `p` declares (mQueryableViaUsesPermission, AppsFilterImpl.addPackageInternal:618-670).
/// the installer, initiating package and update owner of `c` (AppsFilterUtils.canQueryAsInstaller, canQueryAsUpdateOwner). Not modelled: implicit grants, overlays, static libraries, `<library>` providers, protected broadcasts (no list kept).
pub(crate) fn grants(c: &PackageRecord, p: &PackageRecord) -> bool {
    c.app().target_sdk_version < VERSION_CODES_R
        || c.requested_permissions()
            .any(|r| r == permission::QUERY_ALL_PACKAGES)
        || c.queries.packages.iter().any(|n| n == p.name())
        || installed_by(c, p.name())
        || queries_component(c, p)
        || instruments(c, p)
        || instruments(p, c)
        || c.requested_permissions().any(|r| {
            p.permission_decls()
                .any(|d| d.item.name.as_deref() == Some(r))
        })
}

/// AppsFilterUtils.canQueryAsInstaller / canQueryAsUpdateOwner: an app sees the package that installed it.
fn installed_by(c: &PackageRecord, name: &str) -> bool {
    let s = &c.install_source;
    let is = |n: &Option<String>| n.as_deref() == Some(name);
    is(&s.installer) || (!s.initiating_uninstalled && is(&s.initiating)) || is(&s.update_owner)
}

/// AppsFilterUtils.canQueryViaComponents: a `<queries>` intent matches an intent filter of an exported component of `p` (matchesAnyComponents; IntentFilter.match, no default-category
/// requirement), or a `<queries>` provider authority is a `;` token of an exported provider's authority (matchesProviders). Receivers match without the protected-broadcast exclusion.
fn queries_component(c: &PackageRecord, p: &PackageRecord) -> bool {
    let by_intent = c.queries.intents.iter().any(|q| {
        let key = intent_key(q, None);
        p.intents.iter().any(|ci| {
            exported(p, ci.kind, &ci.name)
                && ci
                    .matching()
                    .any(|(_, _, form)| broadcast::match_value(form, &key).is_some())
        })
    });
    let by_provider =
        p.providers().any(|pr| {
            pr.component.exported
                && pr.authority.iter().flat_map(|a| a.split(';')).any(|token| {
                    !token.is_empty() && c.queries.providers.iter().any(|q| q == token)
                })
        });
    by_intent || by_provider
}

/// The component `name` of `kind` in `p` is exported (ParsedMainComponent.isExported).
fn exported(p: &PackageRecord, kind: Kind, name: &str) -> bool {
    match kind {
        Kind::ActivityIntents => p.activity(name).is_some_and(|a| a.component.exported),
        Kind::ReceiverIntents => p.receiver(name).is_some_and(|a| a.component.exported),
        Kind::ServiceIntents => p.service(name).is_some_and(|s| s.component.exported),
        Kind::ProviderIntents => p.provider(name).is_some_and(|x| x.component.exported),
        Kind::Package
        | Kind::PackageFields
        | Kind::Authenticators
        | Kind::SyncAdapters
        | Kind::LauncherActivity
        | Kind::LauncherIcon
        | Kind::SeeThroughActivities
        | Kind::SigningCapabilities => false,
    }
}

/// AppsFilterImpl.pkgInstruments: `source` declares an instrumentation whose target package is `target`.
fn instruments(source: &PackageRecord, target: &PackageRecord) -> bool {
    source
        .instrumentation()
        .any(|i| i.target_package.as_deref() == Some(target.name()))
}

/// Why grantRuntimePermission refuses (PermissionManagerServiceImpl.grantRuntimePermissionInternal): `UnknownPermission` is its IllegalArgumentException, the other two its SecurityExceptions.
/// The messages are AOSP's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantError {
    UnknownPermission(String),
    NotChangeable { permission: String, package: String },
    NotRequested { permission: String, package: String },
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GrantError::UnknownPermission(p) => write!(f, "Unknown permission: {p}"),
            GrantError::NotChangeable {
                permission,
                package,
            } => write!(
                f,
                "Permission {permission} requested by {package} is not a changeable permission type"
            ),
            GrantError::NotRequested {
                permission,
                package,
            } => write!(
                f,
                "Package {package} has not requested permission {permission}"
            ),
        }
    }
}

/// `permission::initial_states`' view of package `p` among `packages`, with the privapp allowlist; `boot` = the start's evaluation (before systemReady), whose absent allowlist entries
/// are recorded in `violations` (`package (path): permission`, AOSP's mPrivappPermissionsViolations text).
struct Requesting<'a> {
    packages: &'a Packages,
    p: &'a PackageRecord,
    allowlist: &'a PrivappAllowlist,
    boot: bool,
    violations: &'a RefCell<Vec<String>>,
}

impl Requesting<'_> {
    fn system_privileged(&self) -> bool {
        let app = self.p.app();
        app.flags & FLAG_SYSTEM != 0 && app.private_flags & PRIVATE_FLAG_PRIVILEGED != 0
    }

    fn updated_system(&self) -> bool {
        self.p.app().flags & FLAG_UPDATED_SYSTEM_APP != 0
    }
}

impl permission::Requester for Requesting<'_> {
    /// shouldGrantPermissionBySignature (PermissionManagerServiceImpl :3359-3384, AppIdPermissionPolicy.kt :1310-1343): a signer in common with the definer, which still grants it PERMISSION, or signed
    /// like `android` ([`Lineage::is_platform_signed`]).
    fn signed_like(&self, definer: &str) -> bool {
        let own = self.p.lineage();
        let by_name = |name| self.packages.by_name(name).map(PackageRecord::lineage);
        by_name(definer).is_some_and(|d| d.has_common_signer_with_capability(&own, PERMISSION))
            || by_name(permission::PLATFORM_PACKAGE).is_some_and(|a| own.is_platform_signed(&a))
    }

    /// shouldGrantPermissionByProtectionFlags :3393-3415: a system privileged package; an update only when its hidden system copy is privileged and requests `permission` (the copy's
    /// earlier grant carried over, shouldGrantPrivilegedPermissionIfWasGranted, is not modelled). Vendor / odm apps are not scanned, so the vendorPrivileged rule never applies.
    fn privileged(&self, permission: &str) -> bool {
        if !self.system_privileged() {
            return false;
        }
        if !self.updated_system() {
            return true;
        }
        self.packages
            .disabled_system()
            .get(self.p.name())
            .is_some_and(|d| {
                d.app().private_flags & PRIVATE_FLAG_PRIVILEGED != 0
                    && d.requested_permissions().any(|r| r == permission)
            })
    }

    fn allowlisted(&self, permission: &str, definition: &permission::Definition) -> bool {
        let state = self.allowlist.state(
            allowlist_of(self.p.app().private_flags),
            self.p.name(),
            permission,
        );
        match permission::privapp_allowlist(
            self.p.name(),
            self.system_privileged(),
            self.updated_system(),
            &definition.owner,
            state,
            self.boot,
        ) {
            permission::Allowlist::Pass => true,
            permission::Allowlist::Fail => false,
            permission::Allowlist::Violation => {
                let path = self.p.app().source_dir.clone().unwrap_or_default();
                let v = format!("{} ({path}): {permission}", self.p.name());
                crate::activity::log(format_args!(
                    "Privileged permission {permission} for package {} ({path}) not in privapp-permissions allowlist",
                    self.p.name()
                ));
                let mut all = self.violations.borrow_mut();
                if !all.contains(&v) {
                    all.push(v);
                }
                false
            }
        }
    }
}

/// The permission state every service consults (PermissionManagerServiceImpl's registry + UidPermissionState): the registry of definitions, and each app id's permission states, first
/// `permission::initial_states` of its packages (a shared uid's packages pool theirs, as PMS's shared user does), then changed by runtime grants. One user (0); not persisted (plan S6).
/// Registry and states sit under one lock: a batch of installs changes both at once ([`Permissions::packages_added`]).
pub struct Permissions {
    /// The desktop adaptations of every state this table creates (boot's and install batches'), set at construction.
    defaults: permission::InstallDefaults,
    /// SystemConfig's privapp-permissions lists, consulted at the start and by every install batch.
    allowlist: PrivappAllowlist,
    /// The start's privileged permissions not in the allowlist (`package (path): permission`); non-empty fails the start (systemReady, :4394-4397).
    violations: Vec<String>,
    table: Mutex<Table>,
}

/// What [`Permissions`] guards together.
struct Table {
    registry: permission::Registry,
    /// app id -> its permission states, by name
    states: BTreeMap<u32, BTreeMap<String, PermissionState>>,
}

/// How PermissionCheckerService checks a defined permission: app-op, runtime, or any other (a plain grant check).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    AppOp,
    Runtime,
    Other,
}

impl Permissions {
    /// AOSP's states: [`Permissions::with_defaults`] with no desktop default and an empty privapp allowlist.
    pub fn new(packages: &Packages) -> Self {
        Self::with_defaults(
            packages,
            permission::InstallDefaults::default(),
            PrivappAllowlist::default(),
            &DefaultGrants::default(),
        )
    }

    /// The registry: every package's `<permission>`s in scan order, so framework-res (package `android`, scanned first) defines the platform's. `defaults`: the desktop adaptations of the states
    /// created here and by install batches. `allowlist`: SystemConfig's privapp-permissions lists; a start violation is kept in [`Permissions::privapp_violations`], the caller fails on it.
    /// `grants`: the default-permissions files, applied once to the boot's states as DefaultPermissionGrantPolicy.grantDefaultPermissionExceptions does at the first boot (the states are rebuilt at
    /// every start, so every start is one); an install batch applies none, as AOSP grants no defaults on a later install.
    /// Not modelled of the policy's other grants (grantPermissionsToSysComponentsAndPrivApps, grantDefaultSystemHandlerPermissions: default dialer / sms / browser / location ... packages,
    /// role-based grants), split-permission expansion, restricted-permission exemptions.
    pub fn with_defaults(
        packages: &Packages,
        defaults: permission::InstallDefaults,
        allowlist: PrivappAllowlist,
        grants: &DefaultGrants,
    ) -> Self {
        let violations = RefCell::new(Vec::new());
        let registry = permission::registry(packages.all().iter().flat_map(|o| {
            o.permission_decls().filter_map(move |d| {
                Some((o.name(), d.item.name.as_deref()?, d.protection_level as u32))
            })
        }));
        let mut states: BTreeMap<u32, BTreeMap<String, PermissionState>> = BTreeMap::new();
        for p in packages.all() {
            let uid_states = states.entry(permission::app_id(p.uid)).or_default();
            for s in permission::initial_states(
                p.app().target_sdk_version,
                p.requested_permissions(),
                &registry,
                defaults,
                &Requesting {
                    packages,
                    p,
                    allowlist: &allowlist,
                    boot: true,
                    violations: &violations,
                },
            ) {
                uid_states.entry(s.name.clone()).or_insert(s);
            }
        }
        grant_exceptions(packages, grants, &registry, &mut states);
        Permissions {
            defaults,
            allowlist,
            violations: violations.into_inner(),
            table: Mutex::new(Table { registry, states }),
        }
    }

    /// The start's privapp-permissions violations, `package (path): permission`: AOSP throws "Signature|privileged permissions not in privapp-permissions allowlist: ..." at systemReady.
    pub fn privapp_violations(&self) -> &[String] {
        &self.violations
    }

    /// The view of `p` an install batch's states use: after the start, so an absent allowlist entry is a plain deny.
    fn requesting<'a>(
        &'a self,
        packages: &'a Packages,
        p: &'a PackageRecord,
        none: &'a RefCell<Vec<String>>,
    ) -> Requesting<'a> {
        Requesting {
            packages,
            p,
            allowlist: &self.allowlist,
            boot: false,
            violations: none,
        }
    }

    /// The install-order step of a batch: `names` are the batch's packages, already in `next`; one lock for the whole step.
    /// (1) their definitions (addPermissions :442-598, trimPermissions :600): a new name is defined, first definer wins; a batch member's own changed definition replaces the old one;
    /// a definition no longer declared, or one whose protection base changes, drops every app id's state of it. (2) each one's initial states into its app id, pooled as [`Permissions::new`] pools
    /// them; a kept request keeps its state (grant and flags). (3) per batch app id: trimPermissionStates (:682), and a REVIEW_REQUIRED grant is not kept by a targetSdk >= M update (:1103).
    /// (4) each permission the batch defined or changed that a package outside the batch requests gets its initial state there, except a NORMAL one for a non-system package: AOSP marks it INSTALL_REVOKED.
    /// One batch of every package equals `new` over `next` (boot's start-with-all).
    /// Not modelled: group-change revoke (addPermissions :517-551), storage / media revoke (:703); a definition change that keeps its base keeps the states (AOSP re-evaluates each one).
    pub fn packages_added(&self, next: &Packages, names: &[String]) {
        let none = RefCell::new(Vec::new());
        let mut table = self.table();
        let Table { registry, states } = &mut *table;
        let (batch, others): (Vec<&PackageRecord>, Vec<&PackageRecord>) = next
            .all()
            .iter()
            .partition(|p| names.iter().any(|n| n == p.name()));
        let mut defined = BTreeSet::new();
        for &p in &batch {
            // trimPermissions (:600): this package's definitions it no longer declares go, and with them every app id's state of them
            let declared: BTreeSet<&str> = p
                .permission_decls()
                .filter_map(|d| d.item.name.as_deref())
                .collect();
            let gone: Vec<String> = registry
                .iter()
                .filter(|(name, d)| d.owner == p.name() && !declared.contains(name.as_str()))
                .map(|(name, _)| name.clone())
                .collect();
            for name in &gone {
                registry.remove(name);
                drop_states(states, name);
            }
            for d in p.permission_decls() {
                let Some(name) = d.item.name.as_deref() else {
                    continue;
                };
                let level = d.protection_level as u32;
                if permission::define(registry, p.name(), name, level) {
                    defined.insert(name);
                } else if let Some(old) = permission::redefine(registry, p.name(), name, level) {
                    // addPermissions :521-548 (a protection change revokes) with :144-146 (changed names re-evaluated): a changed base drops every app id's state of it; the
                    // requesters are re-derived below
                    if registry
                        .get(name)
                        .is_some_and(|def| def.base() != old.base())
                    {
                        drop_states(states, name);
                    }
                    defined.insert(name);
                }
            }
        }
        for &p in &batch {
            let uid_states = states.entry(permission::app_id(p.uid)).or_default();
            for s in permission::initial_states(
                p.app().target_sdk_version,
                p.requested_permissions(),
                registry,
                self.defaults,
                &self.requesting(next, p, &none),
            ) {
                uid_states.entry(s.name.clone()).or_insert(s);
            }
        }
        // trimPermissionStates (:682): a state of a permission no package of the app id requests goes. evaluatePermissionState's modern branch (:1103-1110): a REVIEW_REQUIRED grant
        // (API view of LEGACY_GRANTED + IMPLICIT) is not kept when every requester is targetSdk >= M; a plain legacy grant (the app's own permission) is kept
        let batch_ids: BTreeSet<u32> = batch.iter().map(|p| permission::app_id(p.uid)).collect();
        for app_id in batch_ids {
            let members: Vec<&PackageRecord> = next.by_app_id(app_id).collect();
            let Some(uid_states) = states.get_mut(&app_id) else {
                continue;
            };
            let requested =
                |p: &PackageRecord, name: &str| p.requested_permissions().any(|r| r == name);
            uid_states.retain(|name, _| members.iter().any(|p| requested(p, name.as_str())));
            for s in uid_states.values_mut() {
                let modern = members
                    .iter()
                    .filter(|p| requested(p, s.name.as_str()))
                    .all(|p| {
                        p.app().target_sdk_version >= permission::TARGET_SDK_RUNTIME_PERMISSIONS
                    });
                if s.runtime
                    && s.granted
                    && (s.flags & permission::FLAG_PERMISSION_REVIEW_REQUIRED) != 0
                    && modern
                {
                    s.granted = false;
                    s.flags &= !(permission::FLAG_PERMISSION_REVIEW_REQUIRED
                        | permission::FLAG_PERMISSION_REVOKED_COMPAT);
                }
            }
        }
        for p in others {
            let wanted: Vec<&str> = p
                .requested_permissions()
                .filter(|r| defined.contains(r))
                .collect();
            let system = p.app().flags & FLAG_SYSTEM != 0;
            let uid_states = states.entry(permission::app_id(p.uid)).or_default();
            for s in permission::initial_states(
                p.app().target_sdk_version,
                wanted,
                registry,
                self.defaults,
                &self.requesting(next, p, &none),
            ) {
                if s.granted && !s.runtime && !system {
                    continue;
                }
                uid_states.entry(s.name.clone()).or_insert(s);
            }
        }
    }

    /// The table's lock; a poisoned one is taken anyway (plain data, no invariant a panic can break).
    fn table(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn state(&self, uid: u32, p: &str) -> Option<PermissionState> {
        self.table()
            .states
            .get(&permission::app_id(uid))
            .and_then(|s| s.get(p))
            .cloned()
    }

    /// UidPermissionState.isPermissionGranted for `uid`'s app id; the shell uid holds [`SHELL_GRANTS`].
    pub fn granted(&self, uid: u32, p: &str) -> bool {
        uid == permission::SHELL_UID && SHELL_GRANTS.contains(&p)
            || self.state(uid, p).is_some_and(|s| s.granted)
    }

    /// The names `uid` holds now (the broker's sandbox rights read them at process start).
    pub fn granted_names(&self, uid: u32) -> Vec<String> {
        self.table()
            .states
            .get(&permission::app_id(uid))
            .map(|s| {
                s.values()
                    .filter(|s| s.granted)
                    .map(|s| s.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// UidPermissionState.getPermissionFlags: 0 for a permission without state.
    pub fn flags(&self, uid: u32, p: &str) -> u32 {
        self.state(uid, p).map_or(0, |s| s.flags)
    }

    /// grantRuntimePermissionInternal after the caller and package checks: the permission must be defined and runtime (role and development permissions are not modelled) and requested by
    /// `package` (or already in its uid's state); a legacy app's runtime permission is left as it is (granted, with its review flag), as AOSP returns early for targetSdk < M.
    pub fn grant_runtime(&self, package: &PackageRecord, p: &str) -> Result<(), GrantError> {
        let mut table = self.table();
        let Table { registry, states } = &mut *table;
        let definition = registry
            .get(p)
            .ok_or_else(|| GrantError::UnknownPermission(p.to_owned()))?;
        if !definition.is_runtime() {
            return Err(GrantError::NotChangeable {
                permission: p.to_owned(),
                package: package.name().to_owned(),
            });
        }
        let uid_states = states.entry(permission::app_id(package.uid)).or_default();
        if !uid_states.contains_key(p) && !package.requested_permissions().any(|r| r == p) {
            return Err(GrantError::NotRequested {
                permission: p.to_owned(),
                package: package.name().to_owned(),
            });
        }
        if package.app().target_sdk_version < permission::TARGET_SDK_RUNTIME_PERMISSIONS {
            return Ok(());
        }
        uid_states
            .entry(p.to_owned())
            .or_insert_with(|| PermissionState {
                name: p.to_owned(),
                runtime: true,
                granted: false,
                flags: 0,
            })
            .granted = true;
        Ok(())
    }

    /// `uid`'s grant of runtime permission `p` when its state holds one (the app requested it), else None: the permissions PermissionPolicyService syncs app-op modes from.
    pub fn runtime_grant(&self, uid: u32, p: &str) -> Option<bool> {
        self.state(uid, p).filter(|s| s.runtime).map(|s| s.granted)
    }

    /// PermissionInfo.isAppOp / isRuntime of the registered definition, tested in that order (PermissionCheckerService.checkPermission); None = undefined.
    pub fn kind(&self, p: &str) -> Option<PermissionKind> {
        self.table().registry.get(p).map(|d| {
            if d.is_app_op() {
                PermissionKind::AppOp
            } else if d.is_runtime() {
                PermissionKind::Runtime
            } else {
                PermissionKind::Other
            }
        })
    }

    /// The registered definition is runtime or an app-op permission (AppOpsService.shouldCollectNotes' test); an undefined one is neither.
    pub fn is_runtime_or_app_op(&self, p: &str) -> bool {
        self.table()
            .registry
            .get(p)
            .is_some_and(|d| d.is_runtime() || d.is_app_op())
    }

    /// `permission::holds` against `uid`'s grants.
    pub fn holds(&self, uid: u32, permissions: &[&str], any: bool) -> bool {
        permission::holds(uid, permissions, any, |p| self.granted(uid, p))
    }

    /// BroadcastSkipPolicy.isSignaturePerm (:680-705): null is false; every permission must be defined and signature-only (an empty list is vacuously true).
    pub fn is_signature_only(&self, perms: Option<&[String]>) -> bool {
        let table = self.table();
        perms.is_some_and(|list| {
            list.iter()
                .all(|p| table.registry.get(p).is_some_and(|d| d.is_signature_only()))
        })
    }

    /// `permission::holds` of one permission against `uid`'s grants; a null permission is not held.
    pub fn check(&self, uid: u32, p: Option<&str>) -> bool {
        p.is_some_and(|p| self.holds(uid, &[p], false))
    }
}

/// DefaultPermissionGrantPolicy.grantDefaultPermissionExceptions (:1456-1492) over the boot's `states`: for each exception whose package is installed, matches its `cert` (isSystemOrCertificateMatchingPackage:
/// no cert = a system app, `platform` = isPlatformSigned, else hasSigningCertificate: the signer or a past one has that SHA-256) and supports runtime permissions (targetSdk > LOLLIPOP_MR1), each row naming a dangerous
/// permission the package requests is granted as `permission::grant_by_default` says. A row for a permission that is not dangerous, undefined or not requested changes nothing.
fn grant_exceptions(
    packages: &Packages,
    grants: &DefaultGrants,
    registry: &permission::Registry,
    states: &mut BTreeMap<u32, BTreeMap<String, PermissionState>>,
) {
    for e in grants.exceptions() {
        let Some(p) = packages.by_name(&e.package) else {
            continue;
        };
        let matches = match &e.cert {
            Cert::System => p.app().flags & FLAG_SYSTEM != 0,
            Cert::Platform => packages
                .by_name(permission::PLATFORM_PACKAGE)
                .is_some_and(|d| p.lineage().is_platform_signed(&d.lineage())),
            Cert::Digest(digest) => p.lineage().has_sha256_certificate(digest),
        };
        if !matches || p.app().target_sdk_version < permission::TARGET_SDK_RUNTIME_PERMISSIONS {
            continue;
        }
        for g in &e.grants {
            if !registry
                .get(&g.name)
                .is_some_and(permission::Definition::is_runtime)
                || !p.requested_permissions().any(|r| r == g.name)
            {
                continue;
            }
            if let Some(s) = states
                .get_mut(&permission::app_id(p.uid))
                .and_then(|m| m.get_mut(&g.name))
            {
                permission::grant_by_default(s, g.fixed, g.whitelisted);
            }
        }
    }
}

/// `name`'s state at every app id: setPermissionFlags(appId, userId, name, 0) for each app id (AppIdPermissionPolicy.kt :511-515, :548, :655-660).
fn drop_states(states: &mut BTreeMap<u32, BTreeMap<String, PermissionState>>, name: &str) {
    for uid_states in states.values_mut() {
        uid_states.remove(name);
    }
}

/// The component's own cut to `flags`: meta-data only with GET_META_DATA.
pub(crate) fn trim(c: &mut ComponentInfo, flags: i64) {
    if flags & GET_META_DATA == 0 {
        c.item.meta_data = None;
    }
}

/// ActivityInfo.CONFIG_SCREEN_SIZE, CONFIG_SMALLEST_SCREEN_SIZE (ActivityInfo.java) and Build.VERSION_CODES.HONEYCOMB_MR2.
const CONFIG_SCREEN_SIZE: u32 = 0x400;
const CONFIG_SMALLEST_SCREEN_SIZE: u32 = 0x800;
const HONEYCOMB_MR2: i32 = 13;

/// ActivityInfo.getRealConfigChanged: what `a` handles itself, the bits a relaunch decision reads; an app below 13 predates the size bits, so it handles size changes too.
pub fn real_config_changes(a: &ActivityInfo) -> u32 {
    let declared = a.config_changes as u32;
    if a.component.application_info.target_sdk_version < HONEYCOMB_MR2 {
        declared | CONFIG_SCREEN_SIZE | CONFIG_SMALLEST_SCREEN_SIZE
    } else {
        declared
    }
}

/// ActivityInfo.RESIZE_MODE_* that ActivityInfo.isResizeableMode lists (ActivityInfo.java:358-397, :2073): RESIZEABLE_VIA_SDK_VERSION 1, RESIZEABLE 2, FORCE_RESIZEABLE 4, FORCE_RESIZABLE_LANDSCAPE_ONLY 5,
/// FORCE_RESIZABLE_PORTRAIT_ONLY 6, FORCE_RESIZABLE_PRESERVE_ORIENTATION 7.
pub fn is_resizeable_mode(mode: i32) -> bool {
    matches!(mode, 1 | 2 | 4..=7)
}

/// What the initial-bounds rule reads of an installed activity: orientation, resize mode, aspect limits as the parse set them (PackageParser's resize-mode and aspect rules, the pre-O default max
/// aspect included); an aspect of 0 is ActivityInfo's "not set".
pub fn bounds_input(a: &ActivityInfo) -> ActivityInput {
    let set = |v: f32| (v != 0.0).then_some(v);
    ActivityInput {
        orientation: ActivityOrientation::from_screen_orientation(a.screen_orientation),
        resizeable: is_resizeable_mode(a.resize_mode),
        min_aspect: set(a.min_aspect_ratio),
        max_aspect: set(a.max_aspect_ratio),
    }
}

/// What a start's check reads of the activity it starts (activity_start, which runs without the converter's types).
/// `uid`: the owning package's (its record's: the one uid the services assign; the parsed applicationInfo.uid is not relied on).
pub fn declared(a: &ActivityInfo, uid: u32) -> Declared {
    Declared {
        name: a.component.item.name.clone().unwrap_or_default(),
        launch_mode: a.launch_mode,
        process: a.component.process_name.clone(),
        task_affinity: a.task_affinity.clone(),
        no_history: a.flags & FLAG_NO_HISTORY != 0,
        permission: a.permission.clone(),
        exported: a.component.exported,
        uid,
    }
}

/// ActivityInfo.FLAG_NO_HISTORY (manifest android:noHistory).
const FLAG_NO_HISTORY: i32 = 0x0080;

fn named(c: &ComponentInfo, class: &str) -> bool {
    c.item.name.as_deref() == Some(class)
}

/// An intent filter with action MAIN and category LAUNCHER.
fn launches(i: &ParsedIntentInfo) -> bool {
    has(i, ACTION_MAIN, CATEGORY_LAUNCHER)
}

/// The filter lists `action` and `category`.
/// getSetupWizardPackageNameImpl's intent.
fn setup_wizard_filter(i: &ParsedIntentInfo) -> bool {
    has(i, ACTION_MAIN, "android.intent.category.SETUP_WIZARD")
}

fn has(i: &ParsedIntentInfo, action: &str, category: &str) -> bool {
    i.intent_filter.as_ref().is_some_and(|f| {
        f.actions.iter().flatten().any(|a| a == action)
            && f.categories
                .iter()
                .flatten()
                .flatten()
                .any(|c| c == category)
    })
}

/// PMS's per-install fields (ScanPackageUtils / PackageInfoUtils.generateApplicationInfo for a non-system app on user 0): code and data paths, uid, native-library dirs; set on the package's
/// ApplicationInfo, which every component then shares (PackageInfoCommonUtils.generate:235; the decode gives each component its own copy).
pub struct InstallFields<'a> {
    pub uid: u32,
    /// `/data/app/<package>`
    pub code_dir: &'a str,
    /// the instruction set's directory name under `<code>/lib`
    pub isa: &'a str,
    /// the secondary ABI's instruction set (a multi-arch package's other width), its directory name under `<code>/lib`; None without a secondary ABI
    pub secondary_isa: Option<&'a str>,
    /// `/data/user/0/<package>`
    pub data_dir: &'a str,
    /// `/data/user_de/0/<package>`; with it the CE dir = `data_dir`. None for package `android`: PackageInfoUtils.initForUser sets dataDir only, CE and DE stay null
    pub device_protected_data_dir: Option<&'a str>,
    /// The APK paths: PackageInstallerSession's uniform names below `code_dir` (an install), or the parse's own (a system scan: the partition's files keep their names).
    pub uniform_names: bool,
    /// ApplicationInfo.flags / privateFlags to add (the system scan's, by location: atl-services-types `system_packages`); 0 for an install.
    pub flags: i32,
    pub private_flags: i32,
}

impl InstallFields<'_> {
    pub fn apply(&self, info: &mut PackageInfo) {
        if let Some(a) = info.application_info.as_mut() {
            self.set(a);
        }
        let app = Arc::new(info.application_info.clone().unwrap_or_default());
        if info.application_info.is_some() {
            let components = info
                .activities
                .iter_mut()
                .chain(info.receivers.iter_mut())
                .flatten()
                .flatten()
                .map(|a| &mut a.component)
                .chain(
                    info.services
                        .iter_mut()
                        .flatten()
                        .flatten()
                        .map(|s| &mut s.component),
                )
                .chain(
                    info.providers
                        .iter_mut()
                        .flatten()
                        .flatten()
                        .map(|p| &mut p.component),
                );
            for c in components {
                c.application_info = Arc::clone(&app);
            }
        }
        for i in info.instrumentation.iter_mut().flatten().flatten() {
            // PackageInfoUtils.generateInstrumentationInfo copies these from the package
            i.source_dir = app.source_dir.clone();
            i.public_source_dir = app.public_source_dir.clone();
            i.split_names = app.split_names.clone();
            i.split_source_dirs = app.split_source_dirs.clone();
            i.split_public_source_dirs = app.split_public_source_dirs.clone();
            i.split_dependencies = app.split_dependencies.clone();
            i.data_dir = app.data_dir.clone();
            i.device_protected_data_dir = app.device_protected_data_dir.clone();
            i.credential_protected_data_dir = app.credential_protected_data_dir.clone();
            i.primary_cpu_abi = app.primary_cpu_abi.clone();
            i.native_library_dir = app.native_library_dir.clone();
            i.secondary_cpu_abi = app.secondary_cpu_abi.clone();
            i.secondary_native_library_dir = app.secondary_native_library_dir.clone();
        }
    }

    fn set(&self, a: &mut ApplicationInfo) {
        let base = format!("{}/base.apk", self.code_dir);
        let splits = a.split_names.as_ref().map(|n| {
            n.iter()
                .map(|s| {
                    s.as_ref()
                        .map(|s| format!("{}/split_{s}.apk", self.code_dir))
                })
                .collect::<Vec<_>>()
        });
        a.uid = i32::try_from(self.uid).unwrap_or(i32::MAX);
        if self.uniform_names {
            a.source_dir = Some(base.clone());
            a.public_source_dir = Some(base);
            a.split_source_dirs = splits.clone();
            a.split_public_source_dirs = splits;
        } else {
            a.public_source_dir = a.source_dir.clone();
            a.split_public_source_dirs = a.split_source_dirs.clone();
        }
        a.flags |= self.flags;
        a.private_flags |= self.private_flags;
        // ScanPackageUtils.java:936-945: a non-system package is never persistent, whatever its manifest says
        if self.flags & FLAG_SYSTEM == 0 {
            a.flags &= !FLAG_PERSISTENT;
        }
        // PackageAbiHelperImpl.deriveNativeLibraryPaths for a non-system app: root `<code>/lib`, dir `<root>/<isa>`, set with or without native code (LoadedApk.makePaths needs a non-null dir); the secondary dir `<root>/<secondary isa>` with a secondary ABI
        let root = format!(
            "{}/{}",
            self.code_dir,
            atl_services_types::native_libs::LIB_DIR_NAME
        );
        if crate::webview_update::host_isa_provider(a, self.flags) {
            a.native_library_dir = Some(atl_android_paths::SYSTEM_LIB.to_owned());
            a.native_library_root_dir = Some(atl_android_paths::SYSTEM_LIB.to_owned());
            a.native_library_root_requires_isa = false;
        } else {
            a.native_library_dir = Some(format!("{root}/{}", self.isa));
            a.secondary_native_library_dir = self.secondary_isa.map(|isa| format!("{root}/{isa}"));
            a.native_library_root_dir = Some(root);
            a.native_library_root_requires_isa = true;
        }
        a.data_dir = Some(self.data_dir.to_owned());
        a.credential_protected_data_dir = self
            .device_protected_data_dir
            .map(|_| self.data_dir.to_owned());
        a.device_protected_data_dir = self.device_protected_data_dir.map(str::to_owned);
    }
}

/// PackageInfo built directly for unit tests: expected values stay literal from the manifest text the test names, never from the installer.
#[cfg(test)]
pub mod fixture {
    use super::*;
    use atl_parcelables::android::content::IntentFilter;
    use atl_parcelables::parts::PackageItemInfo;

    pub fn component(package: &str, class: &str) -> ComponentInfo {
        ComponentInfo {
            item: PackageItemInfo {
                name: Some(class.to_owned()),
                package_name: Some(package.to_owned()),
                ..Default::default()
            },
            application_info: Arc::new(app(package)),
            process_name: Some(package.to_owned()),
            enabled: true,
            ..Default::default()
        }
    }

    /// A current app (targetSdk 34: no pre-Honeycomb config-change bits).
    pub fn app(package: &str) -> ApplicationInfo {
        let mut a = ApplicationInfo {
            process_name: Some(package.to_owned()),
            target_sdk_version: 34,
            enabled: true,
            ..Default::default()
        };
        a.item.package_name = Some(package.to_owned());
        a
    }

    /// An activity with no attribute beyond its name, as the parse fills it: taskAffinity the package's (ComponentParseUtils.buildTaskAffinityName with no attribute).
    pub fn activity(package: &str, class: &str) -> ActivityInfo {
        ActivityInfo {
            component: component(package, class),
            task_affinity: Some(package.to_owned()),
            // the parser's unset orientation (SCREEN_ORIENTATION_UNSPECIFIED); 0 is landscape, a fixed shape
            screen_orientation: -1,
            ..Default::default()
        }
    }

    pub fn filter(actions: &[&str], categories: &[&str]) -> ParsedIntentInfo {
        let s = |v: &[&str]| v.iter().map(|a| Some((*a).to_owned())).collect::<Vec<_>>();
        ParsedIntentInfo {
            intent_filter: Some(IntentFilter {
                actions: s(actions),
                categories: Some(s(categories)),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// framework-res as a scanned package (package `android`, uid 1000, FLAG_SYSTEM; scanned first): its `<permission>`s `defines` (name, protectionLevel).
    pub fn framework(defines: &[(&str, i32)]) -> PackageRecord {
        let mut r = record("android");
        r.uid = 1000;
        if let Some(a) = r.info.application_info.as_mut() {
            a.flags |= FLAG_SYSTEM;
        }
        r.info.permissions = Some(
            defines
                .iter()
                .map(|&(name, level)| {
                    Some(PermissionInfo {
                        item: PackageItemInfo {
                            name: Some(name.to_owned()),
                            ..Default::default()
                        },
                        protection_level: level,
                        ..Default::default()
                    })
                })
                .collect(),
        );
        r
    }

    pub fn record(package: &str) -> PackageRecord {
        PackageRecord {
            info: PackageInfo {
                package_name: Some(package.to_owned()),
                application_info: Some(app(package)),
                ..Default::default()
            },
            intents: Vec::new(),
            libraries: Vec::new(),
            native_libraries: Vec::new(),
            force_queryable: false,
            queries: Queries::default(),
            protected_broadcasts: Vec::new(),
            properties: Vec::new(),
            authenticators: Vec::new(),
            sync_adapters: Vec::new(),
            launcher: Vec::new(),
            see_through: Vec::new(),
            past_capabilities: Vec::new(),
            install_source: Default::default(),
            uid: 10_001,
            instruction_set: "x86_64".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;
    use crate::package_state::{
        COMPONENT_ENABLED_STATE_DEFAULT, COMPONENT_ENABLED_STATE_DISABLED,
        COMPONENT_ENABLED_STATE_ENABLED,
    };
    use atl_parcelables::android::content::Intent;
    use atl_parcelables::android::os::Bundle;
    use atl_parcelables::codecs::android::content::pm::PackageInfo::{Signature, SigningDetails};
    use atl_parcelables::parts::PackageItemInfo;
    use std::sync::Arc;

    /// `org.caller` (uid 10_002, targetSdk 34) with `edit` applied, against `target`: does the caller see it?
    fn caller_sees_target(edit: impl FnOnce(&mut PackageRecord), target: PackageRecord) -> bool {
        let mut caller = record("org.caller");
        caller.uid = 10_002;
        edit(&mut caller);
        Packages::new(vec![caller, target], BTreeMap::new())
            .visible(10_002, "org.target")
            .is_some()
    }

    /// `org.target` (uid 10_001, not force-queryable) with `edit` applied: its exported components, providers, permissions and instrumentation.
    fn target(edit: impl FnOnce(&mut PackageRecord)) -> PackageRecord {
        let mut r = record("org.target");
        edit(&mut r);
        r
    }

    /// A snapshot taken before a publish keeps the list it saw; one taken after sees the new list.
    #[test]
    fn snapshot_is_the_published_list() {
        let table = PackageTable::new(Packages::new(vec![record("a")], BTreeMap::new()));
        let before = table.snapshot();
        table.publish(
            Packages::new(vec![record("a"), record("b")], BTreeMap::new())
                .with_user_state_arc(table.user_state_arc()),
        );
        assert_eq!(before.all().len(), 1);
        assert!(before.by_name("b").is_none());
        assert_eq!(table.snapshot().all().len(), 2);
        assert!(table.snapshot().by_name("b").is_some());
    }

    /// publish's rule: the component state belongs to the table, so a list on another state would drop the state set so far; the panic names the rule.
    #[test]
    #[should_panic(expected = "must carry the table's user state")]
    fn publish_refuses_a_list_with_another_user_state() {
        let table = PackageTable::new(Packages::new(vec![record("a")], BTreeMap::new()));
        table.publish(Packages::new(
            vec![record("a"), record("b")],
            BTreeMap::new(),
        ));
    }

    /// The component state belongs to the table, not to one list: a state set through an old snapshot is read through a snapshot taken after the publish.
    #[test]
    fn component_state_is_shared_by_snapshots() {
        let table = PackageTable::new(Packages::new(vec![record("a")], BTreeMap::new()));
        let before = table.snapshot();
        let changed =
            before
                .user_state()
                .set_component("a", "a.C", COMPONENT_ENABLED_STATE_DISABLED);
        assert!(changed);
        table.publish(
            Packages::new(vec![record("a"), record("b")], BTreeMap::new())
                .with_user_state_arc(table.user_state_arc()),
        );
        let after = table.snapshot();
        assert_eq!(after.all().len(), 2);
        assert_eq!(
            after.user_state().component("a", "a.C"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
    }

    /// AppsFilterUtils.canQueryViaPackage: `<queries><package>` names the package it may see; another name grants nothing.
    #[test]
    fn queries_package_names_a_visible_package() {
        let names = |n: &str| {
            caller_sees_target(|c| c.queries.packages = vec![n.to_owned()], target(|_| {}))
        };
        assert!(names("org.target"));
        assert!(!names("org.other"));
    }

    /// The billing shape (AppsFilterUtils.matchesAnyComponents): a `<queries><intent>` with the BIND action sees the target whose exported service filters that action. A non-exported service,
    /// or no query, does not.
    #[test]
    fn queries_intent_sees_the_exported_service_that_filters_its_action() {
        const BIND: &str = "com.android.vending.billing.InAppBillingService.BIND";
        let service = |exported: bool| {
            target(|t| {
                t.info.services = Some(vec![Some(ServiceInfo {
                    component: ComponentInfo {
                        exported,
                        ..component("org.target", "org.target.Billing")
                    },
                    ..Default::default()
                })]);
                t.intents.push(ComponentIntents::new(
                    Kind::ServiceIntents,
                    "org.target.Billing".into(),
                    vec![filter(&[BIND], &[])],
                ));
            })
        };
        let bind = Queries {
            intents: vec![Intent {
                action: Some(BIND.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(caller_sees_target(
            |c| c.queries = bind.clone(),
            service(true)
        ));
        assert!(!caller_sees_target(|_| {}, service(true)));
        assert!(!caller_sees_target(|c| c.queries = bind, service(false)));
    }

    /// AppsFilterUtils.matchesProviders: an exported provider's `;` authorities count one by one; a non-exported provider does not.
    #[test]
    fn queries_provider_names_an_exported_authority() {
        let provider = |exported: bool| {
            target(|t| {
                t.info.providers = Some(vec![Some(ProviderInfo {
                    component: ComponentInfo {
                        exported,
                        ..component("org.target", "org.target.P")
                    },
                    authority: Some("auth.one;auth.two".into()),
                    ..Default::default()
                })]);
            })
        };
        let asks = |authority: &str, exported: bool| {
            caller_sees_target(
                |c| c.queries.providers = vec![authority.to_owned()],
                provider(exported),
            )
        };
        assert!(asks("auth.two", true));
        assert!(!asks("auth.three", true));
        assert!(!asks("auth.two", false));
    }

    /// AppsFilterBase.shouldFilterApplicationInternal, the FILTER_APPLICATION_QUERY check (AppsFilterImpl.java:5684-5686, EnabledSince R): a caller targeting 29 sees every package, one targeting R does not.
    #[test]
    fn caller_below_r_sees_every_package() {
        let sees_with_target_sdk = |sdk: i32| {
            caller_sees_target(
                |c| {
                    c.info
                        .application_info
                        .as_mut()
                        .expect("app")
                        .target_sdk_version = sdk
                },
                target(|_| {}),
            )
        };
        assert!(sees_with_target_sdk(29));
        assert!(!sees_with_target_sdk(VERSION_CODES_R));
    }

    /// AppsFilterUtils.requestsQueryAllPackages: a caller requesting QUERY_ALL_PACKAGES sees every package.
    #[test]
    fn query_all_packages_sees_every_package() {
        let requests = Some(vec![Some(permission::QUERY_ALL_PACKAGES.to_owned())]);
        assert!(caller_sees_target(
            |c| c.info.requested_permissions = requests.clone(),
            target(|_| {})
        ));
        assert!(!caller_sees_target(|_| {}, target(|_| {})));
    }

    /// AppsFilterImpl.addPackageInternal:618-670 (mQueryableViaUsesPermission): a permission the caller requests and the target declares makes it visible; an undeclared one does not.
    #[test]
    fn requested_permission_the_target_declares_is_visible() {
        let declares = || {
            target(|t| {
                t.info.permissions = Some(vec![Some(PermissionInfo {
                    item: PackageItemInfo {
                        name: Some(CAMERA.into()),
                        ..Default::default()
                    },
                    ..Default::default()
                })]);
            })
        };
        let requests = |name: &str| {
            caller_sees_target(
                |c| c.info.requested_permissions = Some(vec![Some(name.into())]),
                declares(),
            )
        };
        assert!(requests(CAMERA));
        assert!(!requests(INTERNET));
    }

    /// AppsFilterImpl.pkgInstruments: an instrumentation that targets the other package makes the two visible to each other, from either side.
    #[test]
    fn instrumentation_makes_both_packages_visible() {
        let instrumenting = |package: &str| {
            Some(vec![Some(InstrumentationInfo {
                target_package: Some(package.into()),
                ..Default::default()
            })])
        };
        assert!(caller_sees_target(
            |_| {},
            target(|t| t.info.instrumentation = instrumenting("org.caller"))
        ));
        assert!(caller_sees_target(
            |c| c.info.instrumentation = instrumenting("org.target"),
            target(|_| {})
        ));
        assert!(!caller_sees_target(
            |_| {},
            target(|t| t.info.instrumentation = instrumenting("org.other"))
        ));
    }

    /// A shared uid pools its members' rules (AppsFilterBase.shouldFilterApplicationInternal, callingSharedPkgSettings): one member's `<queries>` is the uid's, another uid gets nothing.
    #[test]
    fn shared_uid_member_query_covers_the_uid() {
        let mut member = record("org.member");
        member.uid = 10_002;
        member.queries.packages = vec!["org.target".into()];
        let mut sibling = record("org.sibling");
        sibling.uid = 10_002;
        let packages = Packages::new(vec![sibling, member, target(|_| {})], BTreeMap::new());
        assert!(packages.visible(10_002, "org.target").is_some());
        assert!(packages.visible(10_003, "org.target").is_none());
    }

    /// AppsFilterBase.shouldFilterApplicationInternal:420-427: a target below the first application uid is never filtered, whoever asks.
    #[test]
    fn package_below_the_application_uids_is_visible() {
        let mut system = target(|_| {});
        system.uid = 1_000;
        assert!(caller_sees_target(|_| {}, system));
    }

    /// An app sees another package only when it is system and force-queryable (AppsFilterImpl:607-608): both conditions, each alone is not enough.
    #[test]
    fn force_queryable_system_package_is_visible_to_apps() {
        let app_uid = 10_002;
        for (system, force, seen) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
        ] {
            let mut r = record("org.provider");
            r.force_queryable = force;
            if let Some(a) = r.info.application_info.as_mut() {
                a.flags = if system { FLAG_SYSTEM } else { 0 };
            }
            let packages = Packages::new(vec![r], BTreeMap::new());
            assert_eq!(
                packages.visible(app_uid, "org.provider").is_some(),
                seen,
                "system {system} force {force}"
            );
        }
    }

    /// PackageManagerService.isProtectedBroadcast (:5526-5540): every package's list as the install kept it (framework-res's: package `android`), the hard-coded prefixes; null and others are not protected.
    #[test]
    fn protected_broadcasts_are_the_packages_and_the_prefixes() {
        let mut android = framework(&[]);
        android.protected_broadcasts = vec!["android.intent.action.BATTERY_CHANGED".into()];
        let mut bt = record("com.android.bluetooth");
        bt.protected_broadcasts = vec!["android.bluetooth.adapter.action.STATE_CHANGED".into()];
        let packages = Packages::new(vec![android, bt, record("org.app")], BTreeMap::new());
        for (action, want) in [
            (Some("android.intent.action.BATTERY_CHANGED"), true),
            (Some("android.bluetooth.adapter.action.STATE_CHANGED"), true),
            (Some("android.net.netmon.lingerExpired_7"), true),
            (Some("android.intent.action.BATTERY_CHANGED2"), false),
            (Some("org.app.PING"), false),
            (None, false),
        ] {
            assert_eq!(packages.is_protected_broadcast(action), want, "{action:?}");
        }
    }

    const INTERNET: &str = "android.permission.INTERNET";
    const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
    const CAMERA: &str = "android.permission.CAMERA";

    /// One package `org.x` with `target_sdk` requesting INTERNET and POST_NOTIFICATIONS (AB2's two platform ones of each kind), against framework-res's levels as aapt2 prints them (INTERNET normal 0x0,
    /// POST_NOTIFICATIONS and CAMERA dangerous 0x1).
    fn permissions(target_sdk: i32) -> (Permissions, PackageRecord) {
        let mut r = record("org.x");
        r.info.requested_permissions =
            Some(vec![Some(INTERNET.into()), Some(POST_NOTIFICATIONS.into())]);
        if let Some(a) = r.info.application_info.as_mut() {
            a.target_sdk_version = target_sdk;
        }
        let framework = framework(&[(INTERNET, 0x0), (POST_NOTIFICATIONS, 0x1), (CAMERA, 0x1)]);
        let packages = Arc::new(Packages::new(vec![framework, r.clone()], BTreeMap::new()));
        (Permissions::new(&packages), r)
    }

    /// A package of the install-order tests: uid, targetSdk, FLAG_SYSTEM when `system`, its `<permission>`s (name, protectionLevel) and its `<uses-permission>`s.
    fn pkg(
        name: &str,
        uid: u32,
        sdk: i32,
        system: bool,
        defines: &[(&str, i32)],
        requests: &[&str],
    ) -> PackageRecord {
        let mut r = record(name);
        r.uid = uid;
        r.info.requested_permissions =
            Some(requests.iter().map(|p| Some((*p).to_owned())).collect());
        r.info.permissions = Some(
            defines
                .iter()
                .map(|&(n, level)| {
                    Some(PermissionInfo {
                        item: PackageItemInfo {
                            name: Some(n.to_owned()),
                            ..Default::default()
                        },
                        protection_level: level,
                        ..Default::default()
                    })
                })
                .collect(),
        );
        if let Some(a) = r.info.application_info.as_mut() {
            a.target_sdk_version = sdk;
            if system {
                a.flags |= FLAG_SYSTEM;
            }
        }
        r
    }

    /// S (uid 1000, system) defines normal `org.n` and requests normal `org.m`; A (10001) defines dangerous `org.d` and requests `org.m`; B (10002) defines normal `org.m` and requests
    /// dangerous `org.d`. targetSdk 30 for all: no literal below depends on S's.
    fn install_order_set() -> [PackageRecord; 3] {
        [
            pkg("org.s", 1000, 30, true, &[("org.n", 0)], &["org.m"]),
            pkg("org.a", 10_001, 30, false, &[("org.d", 1)], &["org.m"]),
            pkg("org.b", 10_002, 30, false, &[("org.m", 0)], &["org.d"]),
        ]
    }

    /// The framework of most tests: one normal permission, `org.p0`.
    fn framework_record() -> PackageRecord {
        framework(&[("org.p0", 0)])
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| (*n).to_owned()).collect()
    }

    /// `r` signed with one certificate of `key` (one byte): equal keys = the same signer set.
    fn signed(mut r: PackageRecord, key: u8) -> PackageRecord {
        r.info.signing_info = Some(SigningDetails::Known {
            signatures: Some(vec![Some(Signature {
                bytes: Some(vec![key]),
            })]),
            scheme_version: 3,
            public_keys: None,
            past_signing_certificates: None,
        });
        r
    }

    /// The signer rule at boot (`Permissions::new`, shouldGrantPermissionBySignature :3359-3384), expected from AOSP's rule: a signature permission goes to a package signed like its
    /// definer or like `android`, not to one signed like neither; the definer keeps its own. Keys: android 1, org.def 2, org.plat 1 (platform), org.app 2 (definer's), org.other 3.
    #[test]
    fn signature_permission_is_granted_by_signer_not_by_owner_alone() {
        const GRANT: &str = "android.permission.GRANT_RUNTIME_PERMISSIONS";
        const SIG: &str = "org.def.SIG";
        let fw = signed(framework(&[(GRANT, 2)]), 1);
        let definer = signed(pkg("org.def", 10_001, 30, false, &[(SIG, 2)], &[SIG]), 2);
        let plat = signed(pkg("org.plat", 10_002, 30, false, &[], &[GRANT, SIG]), 1);
        let app = signed(pkg("org.app", 10_003, 30, false, &[], &[GRANT, SIG]), 2);
        let other = signed(pkg("org.other", 10_004, 30, false, &[], &[GRANT, SIG]), 3);
        let p = Permissions::new(&Packages::new(
            vec![fw, definer, plat, app, other],
            BTreeMap::new(),
        ));
        assert!(view(&p, 10_001, SIG).0);
        assert!(view(&p, 10_002, GRANT).0);
        assert!(view(&p, 10_002, SIG).0);
        assert!(!view(&p, 10_003, GRANT).0);
        assert!(view(&p, 10_003, SIG).0);
        assert!(!view(&p, 10_004, GRANT).0);
        assert!(!view(&p, 10_004, SIG).0);
    }

    /// `r` signed by `key`, rotated from `past` with `flags`.
    fn rotated(r: PackageRecord, past: u8, flags: i32, key: u8) -> PackageRecord {
        let mut r = signed(r, key);
        if let Some(SigningDetails::Known {
            past_signing_certificates,
            ..
        }) = &mut r.info.signing_info
        {
            *past_signing_certificates = Some(
                [past, key]
                    .map(|k| {
                        Some(Signature {
                            bytes: Some(vec![k]),
                        })
                    })
                    .to_vec(),
            );
        }
        r.past_capabilities = vec![flags, 0];
        r
    }

    /// Signature permissions across a rotation (AppIdPermissionPolicy.kt :1310-1343): the definer rotated 2 -> 3 and an app keeps key 2: granted only with PERMISSION (4), AUTH (16) is not it.
    /// An app that rotated 2 -> 4 from a definer still on 2 is granted, whatever its flags; key 5 never.
    #[test]
    fn signature_permission_follows_the_definers_lineage() {
        const SIG: &str = "org.def.SIG";
        let granted = |definer: fn(PackageRecord) -> PackageRecord| {
            let p = Permissions::new(&Packages::new(
                vec![
                    signed(framework_record(), 1),
                    definer(pkg("org.def", 10_001, 30, false, &[(SIG, 2)], &[])),
                    signed(pkg("org.old", 10_002, 30, false, &[], &[SIG]), 2),
                    rotated(pkg("org.new", 10_003, 30, false, &[], &[SIG]), 2, 0, 4),
                    signed(pkg("org.other", 10_004, 30, false, &[], &[SIG]), 5),
                ],
                BTreeMap::new(),
            ));
            [10_002, 10_003, 10_004].map(|uid| view(&p, uid, SIG).0)
        };
        assert_eq!(granted(|r| signed(r, 2)), [true, true, false]);
        assert_eq!(granted(|r| rotated(r, 2, 4, 3)), [true, true, false]);
        assert_eq!(granted(|r| rotated(r, 2, 16, 3)), [false, false, false]);
    }

    /// (granted, flags, runtime_grant) of `name` for `uid` as the services read it; no state reads as (false, 0, None).
    fn view(p: &Permissions, uid: u32, name: &str) -> (bool, u32, Option<bool>) {
        (
            p.granted(uid, name),
            p.flags(uid, name),
            p.runtime_grant(uid, name),
        )
    }

    /// One batch of all three on an empty table equals the start-with-all `Permissions::new` of the same list: same definitions, same states, and the literal states. Step 3 never
    /// runs here (no package outside the batch); `a_definition_after_its_requester_is_not_granted` covers it.
    #[test]
    fn packages_added_equals_a_start_with_all() {
        let all = Packages::new(
            [vec![framework_record()], install_order_set().to_vec()].concat(),
            BTreeMap::new(),
        );
        let start = Permissions::new(&all);
        let batch = Permissions::new(&Packages::new(vec![framework_record()], BTreeMap::new()));
        batch.packages_added(&all, &names(&["org.s", "org.a", "org.b"]));
        assert_eq!(batch.table().states, start.table().states);
        assert_eq!(batch.table().registry, start.table().registry);
        assert_eq!(view(&batch, 1000, "org.n"), (false, 0, None));
        assert_eq!(view(&batch, 1000, "org.m"), (true, 0, None));
        assert_eq!(view(&batch, 1000, "org.d"), (false, 0, None));
        assert_eq!(view(&batch, 10_001, "org.n"), (false, 0, None));
        assert_eq!(view(&batch, 10_001, "org.m"), (true, 0, None));
        assert_eq!(view(&batch, 10_001, "org.d"), (false, 0, None));
        assert_eq!(view(&batch, 10_002, "org.n"), (false, 0, None));
        assert_eq!(view(&batch, 10_002, "org.m"), (false, 0, None));
        assert_eq!(view(&batch, 10_002, "org.d"), (false, 0, Some(false)));
    }

    /// A permission defined after its requester was installed: batch 1 is S and A (`org.m` not yet defined), batch 2 is B, which defines it. The system requester gets the normal
    /// permission; the non-system one does not (AOSP's INSTALL_REVOKED); B's own dangerous request is denied as a start denies it.
    #[test]
    fn a_definition_after_its_requester_is_not_granted() {
        let [s, a, b] = install_order_set();
        let table = Permissions::new(&Packages::new(vec![framework_record()], BTreeMap::new()));
        let first = Packages::new(
            vec![framework_record(), s.clone(), a.clone()],
            BTreeMap::new(),
        );
        table.packages_added(&first, &names(&["org.s", "org.a"]));
        let second = Packages::new(vec![framework_record(), s, a, b], BTreeMap::new());
        table.packages_added(&second, &names(&["org.b"]));
        assert_eq!(view(&table, 1000, "org.m"), (true, 0, None));
        assert_eq!(view(&table, 10_001, "org.m"), (false, 0, None));
        assert_eq!(view(&table, 10_002, "org.d"), (false, 0, Some(false)));
    }

    /// An update keeps the runtime grants its requests still have (a kept request keeps its state, flags included). A guard: it passes before the change; a rebuild of the states from
    /// initial_states fails it.
    #[test]
    fn an_update_keeps_runtime_grants() {
        let v1 = pkg("org.a", 10_001, 30, false, &[("org.d", 1)], &["org.d"]);
        let v2 = pkg("org.a", 10_001, 30, false, &[("org.d", 1)], &["org.d"]);
        let p = Permissions::new(&Packages::new(
            vec![framework_record(), v1.clone()],
            BTreeMap::new(),
        ));
        p.grant_runtime(&v1, "org.d").expect("requested");
        p.packages_added(
            &Packages::new(vec![framework_record(), v2], BTreeMap::new()),
            &names(&["org.a"]),
        );
        assert_eq!(view(&p, 10_001, "org.d"), (true, 0, Some(true)));
    }

    /// An update that stops requesting a runtime permission drops its state at the app id (trimPermissionStates, AOSP AppIdPermissionPolicy.kt :682): the grant goes with it.
    #[test]
    fn a_dropped_request_loses_its_grant() {
        let v1 = pkg(
            "org.a",
            10_001,
            30,
            false,
            &[("org.d", 1)],
            &["org.d", "org.p0"],
        );
        let v2 = pkg("org.a", 10_001, 30, false, &[("org.d", 1)], &["org.p0"]);
        let p = Permissions::new(&Packages::new(
            vec![framework_record(), v1.clone()],
            BTreeMap::new(),
        ));
        p.grant_runtime(&v1, "org.d").expect("requested");
        p.packages_added(
            &Packages::new(vec![framework_record(), v2], BTreeMap::new()),
            &names(&["org.a"]),
        );
        assert_eq!(view(&p, 10_001, "org.d"), (false, 0, None));
        assert_eq!(view(&p, 10_001, "org.p0"), (true, 0, None));
    }

    /// A package that stops declaring its permission takes its state from every app id (trimPermissions :600-662): another app's grant of it goes too.
    #[test]
    fn a_removed_definition_drops_every_state() {
        let a1 = pkg("org.a", 10_001, 30, false, &[("org.d", 1)], &["org.d"]);
        let b = pkg("org.b", 10_002, 30, false, &[], &["org.d"]);
        let a2 = pkg("org.a", 10_001, 30, false, &[], &[]);
        let p = Permissions::new(&Packages::new(
            vec![framework_record(), a1.clone(), b.clone()],
            BTreeMap::new(),
        ));
        p.grant_runtime(&a1, "org.d").expect("requested");
        p.grant_runtime(&b, "org.d").expect("requested");
        p.packages_added(
            &Packages::new(vec![framework_record(), a2, b], BTreeMap::new()),
            &names(&["org.a"]),
        );
        assert_eq!(view(&p, 10_001, "org.d"), (false, 0, None));
        assert_eq!(view(&p, 10_002, "org.d"), (false, 0, None));
        assert!(!p.is_runtime_or_app_op("org.d"));
    }

    /// A definition that becomes runtime drops every app id's state of it (addPermissions :520-551); its requesters then hold the state of a new runtime permission: not granted.
    #[test]
    fn a_definition_that_becomes_dangerous_drops_every_state() {
        let a1 = pkg("org.a", 10_001, 30, false, &[("org.n", 0)], &["org.n"]);
        let b = pkg("org.b", 10_002, 30, false, &[], &["org.n"]);
        let a2 = pkg("org.a", 10_001, 30, false, &[("org.n", 1)], &["org.n"]);
        let p = Permissions::new(&Packages::new(
            vec![framework_record(), a1, b.clone()],
            BTreeMap::new(),
        ));
        assert_eq!(view(&p, 10_002, "org.n"), (true, 0, None));
        p.packages_added(
            &Packages::new(vec![framework_record(), a2, b], BTreeMap::new()),
            &names(&["org.a"]),
        );
        assert_eq!(view(&p, 10_001, "org.n"), (false, 0, Some(false)));
        assert_eq!(view(&p, 10_002, "org.n"), (false, 0, Some(false)));
    }

    /// A definition that changes its protection from NORMAL to SIGNATURE re-evaluates every requester (AppIdPermissionPolicy.kt :144-146): the unrelated requester `b` loses its
    /// install grant (a non-owner gets no signature state, initial_states), and the definer keeps its grant (same package, same certificate). Before the change, `or_insert` kept the NORMAL state.
    #[test]
    fn a_normal_definition_that_becomes_signature_drops_an_unrelated_grant() {
        // a and its definition are signed with key 1; b with key 2: b is not signed like a (the signer rule)
        let a1 = signed(
            pkg("org.a", 10_001, 30, false, &[("org.n", 0)], &["org.n"]),
            1,
        );
        let b = signed(pkg("org.b", 10_002, 30, false, &[], &["org.n"]), 2);
        let a2 = signed(
            pkg("org.a", 10_001, 30, false, &[("org.n", 2)], &["org.n"]),
            1,
        );
        let p = Permissions::new(&Packages::new(
            vec![framework_record(), a1, b.clone()],
            BTreeMap::new(),
        ));
        assert_eq!(view(&p, 10_002, "org.n"), (true, 0, None));
        p.packages_added(
            &Packages::new(vec![framework_record(), a2, b], BTreeMap::new()),
            &names(&["org.a"]),
        );
        assert_eq!(view(&p, 10_002, "org.n"), (false, 0, None));
        assert_eq!(view(&p, 10_001, "org.n"), (true, 0, None));
    }

    /// A legacy app's runtime grant of a platform permission carries REVIEW_REQUIRED (AOSP's LEGACY_GRANTED + IMPLICIT, API view). A targetSdk >= M update does not keep that grant
    /// (evaluatePermissionState :1103-1110); a grant of the app's own permission (no flags) is kept.
    #[test]
    fn a_review_required_grant_does_not_carry_into_a_modern_update() {
        let android = framework(&[("org.p0", 0), ("org.pd", 1)]);
        let v1 = pkg(
            "org.a",
            10_001,
            22,
            false,
            &[("org.d", 1)],
            &["org.pd", "org.d"],
        );
        let v2 = pkg(
            "org.a",
            10_001,
            36,
            false,
            &[("org.d", 1)],
            &["org.pd", "org.d"],
        );
        let p = Permissions::new(&Packages::new(vec![android.clone(), v1], BTreeMap::new()));
        assert_eq!(view(&p, 10_001, "org.pd"), (true, 0x48, Some(true)));
        assert_eq!(view(&p, 10_001, "org.d"), (true, 0, Some(true)));
        p.packages_added(
            &Packages::new(vec![android, v2], BTreeMap::new()),
            &names(&["org.a"]),
        );
        assert_eq!(view(&p, 10_001, "org.pd"), (false, 0, Some(false)));
        assert_eq!(view(&p, 10_001, "org.d"), (true, 0, Some(true)));
    }

    /// targetSdk >= M: the runtime permission starts denied and grantRuntimePermission grants it; the install permission is granted and not changeable; grantRuntimePermissionInternal's refusals
    /// (unknown permission, not requested) keep the state as it was.
    #[test]
    fn runtime_permission_is_denied_until_granted() {
        let (p, r) = permissions(36);
        assert!(p.granted(r.uid, INTERNET));
        assert!(!p.granted(r.uid, POST_NOTIFICATIONS));
        assert_eq!(p.flags(r.uid, POST_NOTIFICATIONS), 0);
        assert!(matches!(
            p.grant_runtime(&r, INTERNET),
            Err(GrantError::NotChangeable { .. })
        ));
        assert!(matches!(
            p.grant_runtime(&r, "org.z.UNDEFINED"),
            Err(GrantError::UnknownPermission(_))
        ));
        assert!(matches!(
            p.grant_runtime(&r, CAMERA),
            Err(GrantError::NotRequested { .. })
        ));
        assert!(!p.granted(r.uid, CAMERA));
        assert_eq!(p.grant_runtime(&r, POST_NOTIFICATIONS), Ok(()));
        assert!(p.granted(r.uid, POST_NOTIFICATIONS));
        assert_eq!(p.granted_names(r.uid), [INTERNET, POST_NOTIFICATIONS]);
    }

    /// targetSdk < M: the platform runtime permission is granted at install with REVIEW_REQUIRED | REVOKED_COMPAT (0x40 | 0x8), and a grant leaves it so.
    #[test]
    fn legacy_runtime_permission_is_granted_for_review() {
        let (p, r) = permissions(22);
        assert!(p.granted(r.uid, POST_NOTIFICATIONS));
        assert_eq!(p.flags(r.uid, POST_NOTIFICATIONS), 0x48);
        assert_eq!(p.grant_runtime(&r, POST_NOTIFICATIONS), Ok(()));
        assert_eq!(p.flags(r.uid, POST_NOTIFICATIONS), 0x48);
    }

    /// PN1 (OD5): the desktop default applies where a state is first created, here by an install batch (`packages_added`, the install-order step; boot's `with_defaults` makes the same
    /// `initial_states` call). A targetSdk 36 batch member's POST_NOTIFICATIONS starts granted as GRANTED_BY_DEFAULT (0x20, PackageManager.java:5320); the batch's trim keeps it (not a REVIEW_REQUIRED grant).
    #[test]
    fn install_batch_applies_notification_default() {
        let p = Permissions::with_defaults(
            &Packages::new(
                vec![framework(&[(INTERNET, 0x0), (POST_NOTIFICATIONS, 0x1)])],
                BTreeMap::new(),
            ),
            permission::InstallDefaults {
                grant_notifications: true,
            },
            PrivappAllowlist::default(),
            &DefaultGrants::default(),
        );
        let mut r = record("org.x");
        r.info.requested_permissions =
            Some(vec![Some(INTERNET.into()), Some(POST_NOTIFICATIONS.into())]);
        if let Some(a) = r.info.application_info.as_mut() {
            a.target_sdk_version = 36;
        }
        p.packages_added(
            &Packages::new(vec![r.clone()], BTreeMap::new()),
            &[r.name().to_owned()],
        );
        assert!(p.granted(r.uid, POST_NOTIFICATIONS));
        assert_eq!(p.flags(r.uid, POST_NOTIFICATIONS), 0x20);
        assert_eq!(p.granted_names(r.uid), [INTERNET, POST_NOTIFICATIONS]);
    }

    /// A privileged permission of base INTERNAL (SEND_SAFETY_CENTER_UPDATE, `internal|privileged` = 0x14) at boot: a system priv-app on the privapp allowlist holds it; one off the list does not and
    /// is a start violation (AOSP's systemReady failure); a system app that is not privileged does not, listed or not. Expected from AOSP's restorePermissionState isInternal arm, not from the code.
    #[test]
    fn internal_privileged_permission_follows_privileged_and_allowlist() {
        const SEND: &str = "android.permission.SEND_SAFETY_CENTER_UPDATE";
        let text = format!(
            r#"<permissions><privapp-permissions package="org.listed"><permission name="{SEND}"/></privapp-permissions><privapp-permissions package="org.plain"><permission name="{SEND}"/></privapp-permissions></permissions>"#
        );
        let allowlist =
            atl_services_types::system_config::SystemConfig::from_texts([text.as_str()])
                .expect("allowlist")
                .privapp;
        let app = |name: &str, uid: u32, privileged: bool| {
            let mut r = pkg(name, uid, 36, true, &[], &[SEND]);
            if let (true, Some(a)) = (privileged, r.info.application_info.as_mut()) {
                a.private_flags |= PRIVATE_FLAG_PRIVILEGED;
            }
            r
        };
        let packages = Packages::new(
            vec![
                framework(&[(SEND, 0x14)]),
                app("org.listed", 10_001, true),
                app("org.unlisted", 10_002, true),
                app("org.plain", 10_003, false),
            ],
            BTreeMap::new(),
        );
        let p = Permissions::with_defaults(
            &packages,
            permission::InstallDefaults::default(),
            allowlist,
            &DefaultGrants::default(),
        );
        assert!(p.granted(10_001, SEND));
        assert!(!p.granted(10_002, SEND));
        assert!(!p.granted(10_003, SEND));
        assert_eq!(p.privapp_violations(), [format!("org.unlisted (): {SEND}")]);
    }

    /// default-permissions exceptions at boot (DefaultPermissionGrantPolicy.grantDefaultPermissionExceptions): a system package's requested dangerous permission is granted as GRANTED_BY_DEFAULT
    /// (0x20; `fixed` adds SYSTEM_FIXED 0x10); rows naming a normal, an unrequested or an undefined permission change nothing; a non-system package (no cert), a targetSdk 22 package and a package
    /// whose signer is not the platform's under `cert="platform"` get nothing; a non-system package signed like `android` gets its `cert="platform"` row. Expected from AOSP's rules, not the code.
    #[test]
    fn default_permission_exceptions_grant_requested_dangerous_permissions() {
        const PHONE: &str = "android.permission.READ_PHONE_STATE";
        const CAM: &str = "android.permission.CAMERA";
        const MIC: &str = "android.permission.RECORD_AUDIO";
        const NET: &str = "android.permission.INTERNET";
        let text = format!(
            r#"<exceptions>
<exception package="org.sys"><permission name="{PHONE}"/><permission name="{CAM}" fixed="true"/><permission name="{NET}"/><permission name="{MIC}"/><permission name="org.undefined.X"/></exception>
<exception package="org.user"><permission name="{PHONE}"/></exception>
<exception package="org.old"><permission name="{PHONE}"/></exception>
<exception package="org.plat" cert="platform"><permission name="{PHONE}"/></exception>
<exception package="org.other" cert="platform"><permission name="{PHONE}"/></exception>
<exception package="org.absent"><permission name="{PHONE}"/></exception>
</exceptions>"#
        );
        let grants = DefaultGrants::from_texts([text.as_str()]).expect("grants");
        let requests = [PHONE, CAM, NET];
        let packages = Packages::new(
            vec![
                signed(
                    framework(&[(PHONE, 0x1), (CAM, 0x1), (MIC, 0x1), (NET, 0x0)]),
                    1,
                ),
                pkg("org.sys", 10_001, 36, true, &[], &requests),
                pkg("org.user", 10_002, 36, false, &[], &requests),
                pkg("org.old", 10_003, 22, true, &[], &requests),
                signed(pkg("org.plat", 10_004, 36, false, &[], &requests), 1),
                signed(pkg("org.other", 10_005, 36, false, &[], &requests), 2),
            ],
            BTreeMap::new(),
        );
        let p = Permissions::with_defaults(
            &packages,
            permission::InstallDefaults::default(),
            PrivappAllowlist::default(),
            &grants,
        );
        let held = |uid: u32, name: &str| (p.granted(uid, name), p.flags(uid, name));
        assert_eq!(held(10_001, PHONE), (true, 0x20));
        assert_eq!(held(10_001, CAM), (true, 0x30));
        assert_eq!(held(10_001, MIC), (false, 0));
        assert_eq!(held(10_002, PHONE), (false, 0));
        assert_eq!(held(10_003, PHONE), (true, 0x48));
        assert_eq!(held(10_004, PHONE), (true, 0x20));
        assert_eq!(held(10_005, PHONE), (false, 0));
    }

    const MAIN: &[&str] = &[ACTION_MAIN];
    const LAUNCHER: &[&str] = &[CATEGORY_LAUNCHER];

    /// fossify-notes' manifest (aapt2 xmltree of the row's APK): `SplashActivity` has no launcher filter; the first launcher entry is the enabled alias `SplashActivity.Green` (targetActivity
    /// SplashActivity), other colour aliases follow disabled.
    #[test]
    fn launcher_is_the_first_enabled_alias_or_activity_with_main_launcher() {
        let pkg = "org.fossify.notes";
        let mut r = record(pkg);
        let splash = activity(pkg, "org.fossify.notes.activities.SplashActivity");
        let mut red = activity(pkg, "org.fossify.notes.activities.SplashActivity.Red");
        red.component.enabled = false;
        red.target_activity = splash.component.item.name.clone();
        let mut green = activity(pkg, "org.fossify.notes.activities.SplashActivity.Green");
        green.target_activity = splash.component.item.name.clone();
        r.info.activities = Some(vec![Some(splash), Some(red), Some(green)]);
        for n in ["SplashActivity.Red", "SplashActivity.Green"] {
            r.intents.push(ComponentIntents::new(
                Kind::ActivityIntents,
                format!("org.fossify.notes.activities.{n}"),
                vec![filter(MAIN, LAUNCHER)],
            ));
        }
        let packages = Packages::default();
        let l = packages.launcher(&r).expect("launcher");
        assert_eq!(
            l.component.item.name.as_deref(),
            Some("org.fossify.notes.activities.SplashActivity.Green")
        );
        assert_eq!(
            l.target_activity.as_deref(),
            Some("org.fossify.notes.activities.SplashActivity")
        );
        // the user state: Green disabled -> no launcher (Red is disabled in the manifest); Red enabled -> Red, the first in manifest order; DEFAULT on both -> Green again
        let state = packages.user_state();
        let (red, green) = (
            "org.fossify.notes.activities.SplashActivity.Red",
            "org.fossify.notes.activities.SplashActivity.Green",
        );
        state.set_component(pkg, green, COMPONENT_ENABLED_STATE_DISABLED);
        assert!(packages.launcher(&r).is_none());
        state.set_component(pkg, red, COMPONENT_ENABLED_STATE_ENABLED);
        assert_eq!(
            packages
                .launcher(&r)
                .and_then(|l| l.component.item.name.as_deref()),
            Some(red)
        );
        state.set_component(pkg, red, COMPONENT_ENABLED_STATE_DEFAULT);
        state.set_component(pkg, green, COMPONENT_ENABLED_STATE_DEFAULT);
        assert_eq!(
            packages
                .launcher(&r)
                .and_then(|l| l.component.item.name.as_deref()),
            Some(green)
        );
        // break: without the filters nothing launches
        r.intents.clear();
        assert!(packages.launcher(&r).is_none());
    }

    /// getRequiredPermissionControllerLPr: exactly one system package with an enabled MANAGE_PERMISSIONS + DEFAULT activity, privileged. PermissionController's manifest declares that filter
    /// on ManagePermissionsActivity (packages/modules/Permission/PermissionController AndroidManifest.xml).
    #[test]
    fn permission_controller_is_the_one_privileged_system_manage_permissions_package() {
        let pkg = "com.android.permissioncontroller";
        let class = "com.android.permissioncontroller.permission.ui.ManagePermissionsActivity";
        let controller = |flags: i32, private_flags: i32| {
            let mut r = record(pkg);
            r.info.activities = Some(vec![Some(activity(pkg, class))]);
            r.intents.push(ComponentIntents::new(
                Kind::ActivityIntents,
                class.to_owned(),
                vec![filter(&[ACTION_MANAGE_PERMISSIONS], &[CATEGORY_DEFAULT])],
            ));
            if let Some(a) = r.info.application_info.as_mut() {
                a.flags = flags;
                a.private_flags = private_flags;
            }
            r
        };
        let of = |list: Vec<PackageRecord>| {
            Packages::new(list, BTreeMap::new())
                .permission_controller()
                .map(str::to_owned)
        };
        assert_eq!(
            of(vec![
                record("org.x"),
                controller(FLAG_SYSTEM, PRIVATE_FLAG_PRIVILEGED)
            ])
            .as_deref(),
            Some(pkg)
        );
        // what every install has today: no system package -> none
        assert_eq!(
            of(vec![
                record("org.x"),
                controller(0, PRIVATE_FLAG_PRIVILEGED)
            ]),
            None
        );
        assert_eq!(of(vec![controller(FLAG_SYSTEM, 0)]), None);
        let mut second = controller(FLAG_SYSTEM, PRIVATE_FLAG_PRIVILEGED);
        second.info.package_name = Some("org.other".into());
        assert_eq!(
            of(vec![
                controller(FLAG_SYSTEM, PRIVATE_FLAG_PRIVILEGED),
                second
            ]),
            None
        );
    }

    /// getDefaultHome's loop: system apps only, the highest priority, the last of equals.
    #[test]
    fn system_home_is_the_highest_priority_system_home_activity() {
        let home = |pkg: &str, flags: i32, private_flags: i32, priority: i32| {
            let mut r = record(pkg);
            r.info.activities = Some(vec![Some(activity(pkg, ".Home"))]);
            let mut f = filter(
                &[ACTION_MAIN],
                &["android.intent.category.HOME", CATEGORY_DEFAULT],
            );
            if let Some(i) = f.intent_filter.as_mut() {
                i.priority = priority;
            }
            r.intents.push(ComponentIntents::new(
                Kind::ActivityIntents,
                ".Home".to_owned(),
                vec![f],
            ));
            if let Some(a) = r.info.application_info.as_mut() {
                a.flags = flags;
                a.private_flags = private_flags;
            }
            r
        };
        let of = |list: Vec<PackageRecord>| {
            Packages::new(list, BTreeMap::new())
                .system_home()
                .map(str::to_owned)
        };
        assert_eq!(of(vec![record("org.x"), home("org.user", 0, 0, 5)]), None);
        let privileged = home("sys.wizard", FLAG_SYSTEM, PRIVATE_FLAG_PRIVILEGED, 5);
        let plain = home("sys.launcher", FLAG_SYSTEM, 0, 9);
        assert_eq!(
            of(vec![privileged, plain.clone()]).as_deref(),
            Some("sys.wizard")
        );
        let equal = home("sys.other", FLAG_SYSTEM, 0, 0);
        assert_eq!(of(vec![plain, equal]).as_deref(), Some("sys.other"));
    }

    /// Provision and a vendor wizard side by side, as ATL places them: only the vendor's is skipped, and no other package.
    #[test]
    fn a_vendor_setup_wizard_is_any_system_setup_wizard_but_provision() {
        let app = |pkg: &str, flags: i32, category: &str| {
            let mut r = record(pkg);
            r.info.activities = Some(vec![Some(activity(pkg, ".Home"))]);
            r.intents.push(ComponentIntents::new(
                Kind::ActivityIntents,
                ".Home".to_owned(),
                vec![filter(&[ACTION_MAIN], &[category, CATEGORY_DEFAULT])],
            ));
            if let Some(a) = r.info.application_info.as_mut() {
                a.flags = flags;
            }
            r
        };
        let wizard = "android.intent.category.SETUP_WIZARD";
        let packages = Packages::new(
            vec![
                app(PROVISION_PACKAGE, FLAG_SYSTEM, wizard),
                app("vendor.wizard", FLAG_SYSTEM, wizard),
                app(
                    "vendor.launcher",
                    FLAG_SYSTEM,
                    "android.intent.category.HOME",
                ),
                app("org.user", 0, wizard),
            ],
            BTreeMap::new(),
        );
        let skipped = [
            PROVISION_PACKAGE,
            "vendor.wizard",
            "vendor.launcher",
            "org.user",
        ]
        .map(|p| packages.vendor_setup_wizard(p));
        assert_eq!(skipped, [false, true, false, false]);
    }

    /// Temple Run's base (aapt2 xmltree, row `temple-run`): `com.google.firebase.components.ComponentDiscoveryService` exported=false directBootAware=true, whose meta-data lists the Firebase
    /// registrars, each with the value `com.google.firebase.components.ComponentRegistrar` (the first `...analytics.connector.internal.AnalyticsConnectorRegistrar`, among them
    /// `...crashlytics.CrashlyticsRegistrar`).
    #[test]
    fn service_info_keeps_meta_data_only_with_get_meta_data() {
        let pkg = "com.imangi.templerun";
        let class = "com.google.firebase.components.ComponentDiscoveryService";
        let registrar = "com.google.firebase.components.ComponentRegistrar";
        let keys = [
            "com.google.firebase.components:com.google.firebase.analytics.connector.internal.AnalyticsConnectorRegistrar",
            "com.google.firebase.components:com.google.firebase.crashlytics.CrashlyticsRegistrar",
        ];
        let mut r = record(pkg);
        let mut c = component(pkg, class);
        c.direct_boot_aware = true;
        c.item.meta_data = Some(Bundle::from_strings(&[
            (keys[0], registrar),
            (keys[1], registrar),
        ]));
        r.info.services = Some(vec![Some(ServiceInfo {
            component: c,
            ..Default::default()
        })]);
        let packages = Packages::default();
        let with = packages
            .service_info(permission::SYSTEM_UID, &r, class, GET_META_DATA)
            .expect("declared");
        assert!(with.component.direct_boot_aware && !with.component.exported);
        let entries = with
            .component
            .item
            .meta_data
            .expect("meta-data")
            .entries()
            .expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, keys[0]);
        let without = packages
            .service_info(permission::SYSTEM_UID, &r, class, 0)
            .expect("declared");
        assert!(without.component.item.meta_data.is_none());
        // break: a class the package does not declare is not found by name
        assert!(
            packages
                .service_info(
                    permission::SYSTEM_UID,
                    &r,
                    "com.google.firebase.components.Other",
                    GET_META_DATA
                )
                .is_none()
        );
    }

    /// altos-odyssey's `androidx.work.impl.background.systemalarm.ConstraintProxyUpdateReceiver` is `enabled=false` (aapt2 xmltree, a resource the parse resolves to false): filtered without
    /// MATCH_DISABLED_COMPONENTS, answered with it.
    #[test]
    fn disabled_component_needs_match_disabled_components() {
        let mut c = component(
            "com.noodlecake.altosodyssey",
            "androidx.work.impl.background.systemalarm.ConstraintProxyUpdateReceiver",
        );
        c.enabled = false;
        let packages = Packages::default();
        assert!(!packages.answer(&mut c.clone(), 0));
        assert!(packages.answer(&mut c.clone(), MATCH_DISABLED_COMPONENTS));
        // setComponentEnabledSetting ENABLED overrides the manifest (PackageUserStateUtils.isEnabled: an explicit state before the manifest default); DEFAULT restores it
        let (package, class) = (
            "com.noodlecake.altosodyssey",
            "androidx.work.impl.background.systemalarm.ConstraintProxyUpdateReceiver",
        );
        let state = packages.user_state();
        state.set_component(package, class, COMPONENT_ENABLED_STATE_ENABLED);
        assert!(packages.answer(&mut c.clone(), 0));
        state.set_component(package, class, COMPONENT_ENABLED_STATE_DEFAULT);
        assert!(!packages.answer(&mut c.clone(), 0));
        // an enabled component disabled by the user state: filtered, answered with MATCH_DISABLED_COMPONENTS
        c.enabled = true;
        state.set_component(package, class, COMPONENT_ENABLED_STATE_DISABLED);
        assert!(!packages.answer(&mut c.clone(), 0));
        assert!(packages.answer(&mut c.clone(), MATCH_DISABLED_COMPONENTS));
        // a disabled `<application>` disables its components whatever their state
        state.set_component(package, class, COMPONENT_ENABLED_STATE_ENABLED);
        Arc::make_mut(&mut c.application_info).enabled = false;
        assert!(!packages.answer(&mut c, 0));
    }

    /// PMS's paths for package `a` with split `config.x86_64` installed on x86_64 (literal: `<code>/base.apk`, `split_<name>.apk`, `lib/<isa>`), on the app and a component's copy. The roots are arbitrary inputs, not the device layout.
    #[test]
    fn install_fields_reach_every_copy() {
        let mut r = record("a");
        r.info.application_info.as_mut().expect("app").split_names =
            Some(vec![Some("config.x86_64".into())]);
        let mut act = activity("a", "a.Main");
        Arc::make_mut(&mut act.component.application_info).split_names =
            Some(vec![Some("config.x86_64".into())]);
        r.info.activities = Some(vec![Some(act), Some(activity("a", "a.Other"))]);
        InstallFields {
            uid: 10_005,
            code_dir: "/code/a",
            isa: "x86_64",
            secondary_isa: None,
            data_dir: "/ce/a",
            device_protected_data_dir: Some("/de/a"),
            uniform_names: true,
            flags: 0,
            private_flags: 0,
        }
        .apply(&mut r.info);
        // the stored components hold one ApplicationInfo between them
        let stored: Vec<_> = r
            .activities()
            .map(|a| &a.component.application_info)
            .collect();
        assert!(Arc::ptr_eq(stored[0], stored[1]));
        for a in [
            r.app(),
            &*r.activity("a.Main")
                .expect("activity")
                .component
                .application_info,
        ] {
            assert_eq!(a.uid, 10_005);
            assert_eq!(a.source_dir.as_deref(), Some("/code/a/base.apk"));
            assert_eq!(
                a.split_source_dirs,
                Some(vec![Some("/code/a/split_config.x86_64.apk".to_owned())])
            );
            assert_eq!(a.native_library_dir.as_deref(), Some("/code/a/lib/x86_64"));
            assert_eq!(a.native_library_root_dir.as_deref(), Some("/code/a/lib"));
            assert_eq!(a.device_protected_data_dir.as_deref(), Some("/de/a"));
        }
    }

    /// A multi-arch package's secondary ABI gets `<code>/lib/<secondary isa>` (deriveNativeLibraryPaths:213-217, literal) on the app and a component's copy; without one the dir stays null.
    #[test]
    fn a_secondary_abi_has_its_own_lib_dir() {
        let fields = |secondary_isa| InstallFields {
            uid: 10_005,
            code_dir: "/code/a",
            isa: "arm64",
            secondary_isa,
            data_dir: "/ce/a",
            device_protected_data_dir: Some("/de/a"),
            uniform_names: true,
            flags: 0,
            private_flags: 0,
        };
        let mut r = record("a");
        r.info.activities = Some(vec![Some(activity("a", "a.Main"))]);
        fields(Some("arm")).apply(&mut r.info);
        for a in [
            r.app(),
            &*r.activity("a.Main")
                .expect("activity")
                .component
                .application_info,
        ] {
            assert_eq!(a.native_library_dir.as_deref(), Some("/code/a/lib/arm64"));
            assert_eq!(
                a.secondary_native_library_dir.as_deref(),
                Some("/code/a/lib/arm")
            );
        }
        fields(None).apply(&mut r.info);
        assert_eq!(r.app().secondary_native_library_dir, None);
    }

    /// LN7-1: the system WebView provider's native dir is the platform lib dir (literal), on the app and a component's copy; the same package outside a system partition keeps `<code>/lib/<isa>`.
    #[test]
    fn the_system_webview_provider_has_the_platform_lib_dir() {
        let fields = |flags| InstallFields {
            uid: 10_002,
            code_dir: "/product/app/webview",
            isa: "x86_64",
            secondary_isa: None,
            data_dir: "/ce/w",
            device_protected_data_dir: Some("/de/w"),
            uniform_names: false,
            flags,
            private_flags: 0,
        };
        let mut r = record("com.android.webview");
        r.info.activities = Some(vec![Some(activity("com.android.webview", "w.Main"))]);
        fields(FLAG_SYSTEM).apply(&mut r.info);
        let want = if cfg!(target_pointer_width = "64") {
            "/system/lib64"
        } else {
            "/system/lib"
        };
        for a in [
            r.app(),
            &r.activity("w.Main")
                .expect("activity")
                .component
                .application_info,
        ] {
            assert_eq!(a.native_library_dir.as_deref(), Some(want));
            assert_eq!(a.native_library_root_dir.as_deref(), Some(want));
            assert!(!a.native_library_root_requires_isa);
        }
        let mut user = record("com.android.webview");
        fields(0).apply(&mut user.info);
        assert_eq!(
            user.app().native_library_dir.as_deref(),
            Some("/product/app/webview/lib/x86_64")
        );
    }

    /// A system scan's fields: the parse's APK path kept (no uniform rename), the location's flags added to the parse's own on the app and a component's copy.
    #[test]
    fn scan_fields_keep_the_parsed_path_and_add_flags() {
        let mut r = record("a");
        let parsed = Some("/part/app/A/A.apk".to_owned());
        r.info.application_info.as_mut().expect("app").source_dir = parsed.clone();
        r.info.application_info.as_mut().expect("app").flags = 1 << 2;
        let mut act = activity("a", "a.Main");
        Arc::make_mut(&mut act.component.application_info).source_dir = parsed.clone();
        r.info.activities = Some(vec![Some(act)]);
        InstallFields {
            uid: 10_001,
            code_dir: "/part/app/A",
            isa: "x86_64",
            secondary_isa: None,
            data_dir: "/ce/a",
            device_protected_data_dir: Some("/de/a"),
            uniform_names: false,
            flags: FLAG_SYSTEM,
            private_flags: PRIVATE_FLAG_PRIVILEGED,
        }
        .apply(&mut r.info);
        for a in [
            r.app(),
            &*r.activity("a.Main")
                .expect("activity")
                .component
                .application_info,
        ] {
            assert_eq!(a.source_dir, parsed);
            assert_eq!(a.public_source_dir, parsed);
            // FLAG_SYSTEM = 1<<0, PRIVATE_FLAG_PRIVILEGED = 1<<3 (ApplicationInfo.java:189, :535)
            assert_eq!(a.flags & 1, 1);
            assert_eq!(a.private_flags & (1 << 3), 1 << 3);
            assert_eq!(
                a.native_library_dir.as_deref(),
                Some("/part/app/A/lib/x86_64")
            );
        }
        // the parse's own flag (1<<2) is kept beside the added one
        assert_eq!(r.app().flags, (1 << 2) | 1);
    }

    /// Shared user `org.shared` (app id 10200) with members org.s1 and org.s2, plain package org.p (10201), and the caller org.c (10202), which queries only `queried`.
    fn uid_names(queried: &[&str]) -> Packages {
        let member = |name: &str, uid: u32, shared: Option<&str>| {
            let mut r = record(name);
            r.uid = uid;
            r.info.shared_user_id = shared.map(str::to_owned);
            r
        };
        let mut c = member("org.c", 10_202, None);
        c.queries.packages = queried.iter().map(|q| (*q).to_owned()).collect();
        Packages::new(
            vec![
                member("org.s1", 10_200, Some("org.shared")),
                member("org.s2", 10_200, Some("org.shared")),
                member("org.p", 10_201, None),
                c,
            ],
            BTreeMap::new(),
        )
    }

    /// A list that replaces a record answers from its own records; a snapshot of the old list keeps the old answer.
    #[test]
    fn a_published_list_answers_visibility_anew() {
        let old = uid_names(&[]);
        let table = PackageTable::new(old);
        let before = table.snapshot();
        assert!(before.visible(10_202, "org.p").is_none());
        let mut c = before.by_name("org.c").unwrap().clone();
        c.queries.packages = vec!["org.p".to_owned()];
        table.publish(before.with_records(vec![c]));
        assert!(table.snapshot().visible(10_202, "org.p").is_some());
        assert!(before.visible(10_202, "org.p").is_none());
    }

    /// The grant of a pair is worked out at the first ask alone, whichever way it went.
    #[test]
    fn a_grant_is_worked_out_once_per_list() {
        let p = uid_names(&["org.s2"]);
        assert_eq!(p.grants_computed(), 0);
        for _ in 0..3 {
            assert!(p.visible(10_202, "org.s2").is_some());
            assert!(p.visible(10_202, "org.p").is_none());
        }
        assert_eq!(p.grants_computed(), 2);
        // a caller that sees all packages never asks
        assert!(p.visible(1000, "org.s1").is_some());
        assert_eq!(p.grants_computed(), 2);
    }

    /// getNameForUid (ComputerEngine :4387-4420): a shared user's app id -> `<sharedUserId>:<appId>` (SharedUserSetting name + mAppId), a package's -> its name, an unused app id -> null;
    /// a shared user is filtered only when every member is (shouldFilterApplicationIncludingUninstalled over the SharedUserSetting), a package when it is.
    #[test]
    fn name_for_uid_names_the_shared_user_unless_every_member_is_filtered() {
        let one_member = uid_names(&["org.s2"]);
        assert_eq!(
            one_member.name_for_uid(10_202, 10_200).as_deref(),
            Some("org.shared:10200")
        );
        assert_eq!(one_member.name_for_uid(10_202, 10_201), None);
        assert_eq!(one_member.name_for_uid(10_202, 10_300), None);
        let none = uid_names(&["org.p"]);
        assert_eq!(none.name_for_uid(10_202, 10_200), None);
        assert_eq!(none.name_for_uid(10_202, 10_201).as_deref(), Some("org.p"));
        // the system sees every package
        assert_eq!(
            none.name_for_uid(1000, 10_200).as_deref(),
            Some("org.shared:10200")
        );
    }

    /// getPackagesForUid (ComputerEngine :2004-2033): each member is filtered on its own (shouldFilterApplication per PackageState), null when none is left (ArrayUtils.trimToSize of size 0).
    #[test]
    fn packages_for_uid_keeps_only_the_members_the_caller_sees() {
        let p = uid_names(&["org.s2"]);
        assert_eq!(p.packages_for_uid(10_202, 10_200), Some(vec!["org.s2"]));
        assert_eq!(p.packages_for_uid(10_202, 10_201), None);
        assert_eq!(
            p.packages_for_uid(10_202, 10_202),
            Some(vec!["org.c"]),
            "its own uid"
        );
        assert_eq!(
            p.packages_for_uid(1000, 10_200),
            Some(vec!["org.s1", "org.s2"])
        );
    }
}
