// SPDX-License-Identifier: MIT
//! Caller identity and the `@EnforcePermission` policy, by caller uid (no SELinux, no PermissionController yet).
//! Uid layout: system/core/libcutils/include/private/android_filesystem_config.h (AID_ROOT 0, AID_SYSTEM 1000, AID_APP_START 10000) and UserHandle.PER_USER_RANGE 100000.

/// UserHandle.PER_USER_RANGE: uid = user * range + app id.
pub const PER_USER_RANGE: u32 = 100_000;
/// AID_ROOT / AID_SYSTEM.
pub const ROOT_UID: u32 = 0;
pub const SYSTEM_UID: u32 = 1000;
/// The process name AMS gives system_server's own process record (ActivityManagerService.setSystemProcess; ContentProviderHelper.installSystemProviders looks it up as ("system", SYSTEM_UID)):
/// a system-uid component declaring `android:process="system"` (SettingsProvider) runs inside system_server.
pub const SYSTEM_PROCESS: &str = "system";

/// UserHandle.getAppId.
pub fn app_id(uid: u32) -> u32 {
    uid % PER_USER_RANGE
}

/// UserHandle.getUserId.
pub fn user_id(uid: u32) -> u32 {
    uid / PER_USER_RANGE
}

/// Root or the system uid, in any user: what ActivityManager.checkComponentPermission (frameworks/base core/java/android/app/ActivityManager.java) grants every permission without asking,
/// and PackageManagerServiceUtils.isSystemOrRoot accepts.
pub fn is_system_or_root(uid: u32) -> bool {
    matches!(app_id(uid), ROOT_UID | SYSTEM_UID)
}

/// Process.FIRST_APPLICATION_UID (AID_APP_START).
pub const FIRST_APPLICATION_UID: u32 = 10_000;
/// Process.LAST_APPLICATION_UID (AID_APP_END).
pub const LAST_APPLICATION_UID: u32 = 19_999;
/// AID_SHELL: the uid `adb shell` (and `am`) runs as.
pub const SHELL_UID: u32 = 2000;
/// Process.INVALID_UID: the wire's "no uid" (signed, as the AIDL int fields carry it).
pub const INVALID_UID: i32 = -1;

/// A uid that is not an application's (root, system, shell, ...): AppsFilterImpl.shouldFilterApplication filters nothing for `callingAppId < Process.FIRST_APPLICATION_UID`.
pub fn sees_all_packages(uid: u32) -> bool {
    app_id(uid) < FIRST_APPLICATION_UID
}

/// An `@EnforcePermission` check (the generated stub's Single / AllOf / AnyOf; Single = a one-element AllOf): root / system hold everything (checkComponentPermission); any other uid
/// holds a permission only when `granted` says so -- its granted permission states (`initial_states`, then runtime grants). `any` = AnyOf. No permission at all is held by nobody but root / system.
pub fn holds(uid: u32, permissions: &[&str], any: bool, granted: impl Fn(&str) -> bool) -> bool {
    if is_system_or_root(uid) {
        return true;
    }
    if permissions.is_empty() {
        return false;
    }
    if any {
        permissions.iter().any(|p| granted(p))
    } else {
        permissions.iter().all(|p| granted(p))
    }
}

/// PermissionInfo.PROTECTION_MASK_BASE and its base types (PermissionInfo.java): DANGEROUS is what Permission.isRuntime tests.
const PROTECTION_MASK_BASE: u32 = 0xf;
const PROTECTION_NORMAL: u32 = 0;
const PROTECTION_DANGEROUS: u32 = 1;
const PROTECTION_SIGNATURE: u32 = 2;

/// PackageManager.FLAG_PERMISSION_REVOKED_COMPAT (= FLAG_PERMISSION_REVOKE_ON_UPGRADE, 1 << 3) and FLAG_PERMISSION_REVIEW_REQUIRED (1 << 6).
pub const FLAG_PERMISSION_REVOKED_COMPAT: u32 = 1 << 3;
pub const FLAG_PERMISSION_REVIEW_REQUIRED: u32 = 1 << 6;
/// PackageManager.FLAG_PERMISSION_GRANTED_BY_DEFAULT (1 << 5), PackageManager.java:5320: granted by the platform (DefaultPermissionGrantPolicy), not by the user.
pub const FLAG_PERMISSION_GRANTED_BY_DEFAULT: u32 = 1 << 5;
/// Manifest.permission.POST_NOTIFICATIONS: dangerous (framework-res 0x1). Runtime from targetSdk 33; for targetSdk 23-32 an implicit request (ParsingPackageUtils.convertCompatPermissions :3132-3142).
pub const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
/// Build.VERSION_CODES.M: the first targetSdk that supports runtime permissions.
pub const TARGET_SDK_RUNTIME_PERMISSIONS: i32 = 23;
/// PermissionManagerServiceImpl.PLATFORM_PACKAGE_NAME: the defining package of framework-res's permissions.
pub const PLATFORM_PACKAGE: &str = "android";

/// PermissionInfo.PROTECTION_FLAG_APPOP: the permission is granted through its app op.
const PROTECTION_FLAG_APPOP: u32 = 0x40;
/// PermissionInfo.PROTECTION_FLAG_PRIVILEGED: a signature permission that privileged apps may hold too, so not signature-only.
const PROTECTION_FLAG_PRIVILEGED: u32 = 0x10;

/// The registry's view of one permission (PermissionRegistry / Permission): who defines it, its base protection and its protection flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub owner: String,
    base: u32,
    flags: u32,
}

impl Definition {
    /// The base protection: the level without its flags (PROTECTION_MASK_BASE).
    pub fn base(&self) -> u32 {
        self.base
    }

    /// Permission.isRuntime: base protection DANGEROUS.
    pub fn is_runtime(&self) -> bool {
        self.base == PROTECTION_DANGEROUS
    }

    /// Permission.isAppOp: PROTECTION_FLAG_APPOP set.
    pub fn is_app_op(&self) -> bool {
        self.flags & PROTECTION_FLAG_APPOP != 0
    }

    /// One permission of BroadcastSkipPolicy.isSignaturePerm (:690-700): base SIGNATURE and not PROTECTION_FLAG_PRIVILEGED.
    pub fn is_signature_only(&self) -> bool {
        self.base == PROTECTION_SIGNATURE && !self.is_privileged()
    }

    /// Permission.isPrivileged: PROTECTION_FLAG_PRIVILEGED set.
    pub fn is_privileged(&self) -> bool {
        self.flags & PROTECTION_FLAG_PRIVILEGED != 0
    }
}

/// What `initial_states` asks about the requesting package, beyond its target SDK and requests.
pub trait Requester {
    /// shouldGrantPermissionBySignature (:3359-3384): signed like `definer`'s package or like `android`'s.
    fn signed_like(&self, definer: &str) -> bool;
    /// shouldGrantPermissionByProtectionFlags' privileged branch (:3393-3420) for `permission`: a system, privileged package (an update: its system copy privileged and requesting it).
    fn privileged(&self, permission: &str) -> bool;
    /// checkPrivilegedPermissionAllowlist (:3262-3317) for a privileged `permission` defined by `definition`; see [`privapp_allowlist`].
    fn allowlisted(&self, permission: &str, definition: &Definition) -> bool;
}

/// The result of checkPrivilegedPermissionAllowlist under `ro.control_privapp_permissions=enforce` (ATL's constant, atl-property-service CONSTANTS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allowlist {
    Pass,
    /// a `<deny-permission>` row, or absent after boot: false, nothing recorded
    Fail,
    /// absent at boot: false, and the boot fails (systemReady's IllegalStateException, :4394-4397)
    Violation,
}

/// checkPrivilegedPermissionAllowlist (:3262-3317), enforce mode: `package` itself `android`, not system + privileged, or a permission defined by another package than `android`
/// (mPrivilegedPermissionAllowlistSourcePackageNames, :438) -> Pass; else the allowlist `state` (Some(true) Pass, Some(false) Fail); else an updated system app -> Pass; else Violation at
/// `boot`, Fail after it. Not modelled: CONTROL_PRIVAPP_PERMISSIONS_DISABLE (ATL enforces), apk-in-apex lists (ATL ships no apex apps).
pub fn privapp_allowlist(
    package: &str,
    system_privileged: bool,
    updated_system: bool,
    definer: &str,
    state: Option<bool>,
    boot: bool,
) -> Allowlist {
    if package == PLATFORM_PACKAGE || !system_privileged || definer != PLATFORM_PACKAGE {
        return Allowlist::Pass;
    }
    match state {
        Some(true) => Allowlist::Pass,
        Some(false) => Allowlist::Fail,
        None if updated_system => Allowlist::Pass,
        None if boot => Allowlist::Violation,
        None => Allowlist::Fail,
    }
}

/// The permission registry by name.
pub type Registry = std::collections::BTreeMap<String, Definition>;

/// The definition `owner` gives at protection `level` (base and flags split).
fn definition(owner: &str, level: u32) -> Definition {
    Definition {
        owner: owner.to_owned(),
        base: level & PROTECTION_MASK_BASE,
        flags: level & !PROTECTION_MASK_BASE,
    }
}

/// One definition into `registry`: the first definer wins (PMS keeps the first, so a later one, or a non-system redefinition, is ignored). True when `name` is newly defined.
pub fn define(registry: &mut Registry, owner: &str, name: &str, level: u32) -> bool {
    if registry.contains_key(name) {
        return false;
    }
    registry.insert(name.to_owned(), definition(owner, level));
    true
}

/// `owner`'s own definition again, on an update (addPermissions, same owner: AppIdPermissionPolicy.kt :482-551): a changed level replaces the entry and returns the old definition.
/// Another owner's entry is kept (first definer wins, see [`define`]).
pub fn redefine(
    registry: &mut Registry,
    owner: &str,
    name: &str,
    level: u32,
) -> Option<Definition> {
    let next = definition(owner, level);
    let old = registry
        .get(name)
        .filter(|d| d.owner == owner && **d != next)?
        .clone();
    registry.insert(name.to_owned(), next);
    Some(old)
}

/// The permission registry: `definitions` = the platform's (framework-res) then each installed package's, as (defining package, name, protectionLevel); the first definition wins.
pub fn registry<'a>(definitions: impl IntoIterator<Item = (&'a str, &'a str, u32)>) -> Registry {
    let mut defined = Registry::new();
    for (owner, name, level) in definitions {
        define(&mut defined, owner, name, level);
    }
    defined
}

/// One permission of a uid's state (UidPermissionState's PermissionState): granted or not, its PackageManager.FLAG_PERMISSION_* flags, and whether it is a runtime one (changeable by grant/revoke).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionState {
    pub name: String,
    pub runtime: bool,
    pub granted: bool,
    pub flags: u32,
}

/// The desktop adaptations applied where a package's permission state is first created (atld `--grant-notifications`). `default()` = exact AOSP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstallDefaults {
    /// POST_NOTIFICATIONS of a runtime-model app starts granted with GRANTED_BY_DEFAULT (OD5). Off = AOSP: denied until the user grants it.
    pub grant_notifications: bool,
}

/// The first permission state of `package` after its install (PermissionManagerServiceImpl.restorePermissionState with no previous state; install-time half: maintainer decision 2026-11-05, interim rule A).
/// - Install permission: granted when NORMAL; a SIGNATURE one when (not privileged, or `requester.allowlisted`) and (`requester.signed_like(definer)` or (privileged and `requester.privileged`))
///   (restorePermissionState :2562-2567, :2767-2772); any other signature permission gets no state. Other protection flags (pre23, installer, verifier, preinstalled, knownSigner) are not modelled.
/// - Runtime (DANGEROUS) permission: targetSdk >= M -> not granted, flags 0 (the user grants it through PermissionController); legacy targetSdk < M -> granted, and a platform-defined one carries
///   REVIEW_REQUIRED | REVOKED_COMPAT (the review the user confirms once).
/// - `defaults` (OD5, atld `--grant-notifications`): on -> a runtime POST_NOTIFICATIONS starts granted, GRANTED_BY_DEFAULT (0x20, PackageManager.java:5320); `InstallDefaults::default()` = AOSP.
/// - An undefined permission gets no state. Not modelled: restricted permissions (hard/soft restriction flags), role / development permissions, split permissions.
pub fn initial_states<'a>(
    target_sdk: i32,
    requested: impl IntoIterator<Item = &'a str>,
    registry: &Registry,
    defaults: InstallDefaults,
    requester: &impl Requester,
) -> Vec<PermissionState> {
    let legacy = target_sdk < TARGET_SDK_RUNTIME_PERMISSIONS;
    requested
        .into_iter()
        .filter_map(|p| {
            let d = registry.get(p)?;
            let state = |runtime, granted, flags| PermissionState {
                name: p.to_owned(),
                runtime,
                granted,
                flags,
            };
            match d.base {
                PROTECTION_NORMAL => Some(state(false, true, 0)),
                PROTECTION_SIGNATURE
                    if (!d.is_privileged() || requester.allowlisted(p, d))
                        && (requester.signed_like(&d.owner)
                            || (d.is_privileged() && requester.privileged(p))) =>
                {
                    Some(state(false, true, 0))
                }
                PROTECTION_DANGEROUS
                    if !legacy && defaults.grant_notifications && p == POST_NOTIFICATIONS =>
                {
                    Some(state(true, true, FLAG_PERMISSION_GRANTED_BY_DEFAULT))
                }
                PROTECTION_DANGEROUS if !legacy => Some(state(true, false, 0)),
                PROTECTION_DANGEROUS if d.owner == PLATFORM_PACKAGE => Some(state(
                    true,
                    true,
                    FLAG_PERMISSION_REVIEW_REQUIRED | FLAG_PERMISSION_REVOKED_COMPAT,
                )),
                PROTECTION_DANGEROUS => Some(state(true, true, 0)),
                _ => None,
            }
        })
        .collect()
}

/// Manifest.permission.BROADCAST_STICKY: protectionLevel `normal` (core/res/AndroidManifest.xml:4917-4920) -> install-granted on request (`initial_states`).
pub const BROADCAST_STICKY: &str = "android.permission.BROADCAST_STICKY";

/// Manifest.permission.QUERY_ALL_PACKAGES: a holder sees every package (AppsFilterUtils.requestsQueryAllPackages, AppsFilterBase.shouldFilterApplicationInternal).
pub const QUERY_ALL_PACKAGES: &str = "android.permission.QUERY_ALL_PACKAGES";
/// Manifest.permission.CHANGE_COMPONENT_ENABLED_STATE: signature|privileged|role (core/res/AndroidManifest.xml:6402-6403); a holder may change other packages' component states (PMS.setEnabledSettings).
pub const CHANGE_COMPONENT_ENABLED_STATE: &str =
    "android.permission.CHANGE_COMPONENT_ENABLED_STATE";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::PermissionDecl;

    /// A test requester: `signed_like` by closure, `privileged` the same for every permission, `allowlisted` by closure over the permission name.
    struct R<S: Fn(&str) -> bool, A: Fn(&str) -> bool> {
        signed: S,
        privileged: bool,
        allow: A,
    }

    impl<S: Fn(&str) -> bool, A: Fn(&str) -> bool> Requester for R<S, A> {
        fn signed_like(&self, definer: &str) -> bool {
            (self.signed)(definer)
        }
        fn privileged(&self, _: &str) -> bool {
            self.privileged
        }
        fn allowlisted(&self, permission: &str, _: &Definition) -> bool {
            (self.allow)(permission)
        }
    }

    /// A non-privileged requester (the allowlist passes for it, checkPrivilegedPermissionAllowlist :3271-3273).
    fn plain(signed: impl Fn(&str) -> bool) -> impl Requester {
        R {
            signed,
            privileged: false,
            allow: |_: &str| true,
        }
    }

    fn decl(name: &str, level: u32) -> PermissionDecl {
        PermissionDecl {
            name: name.into(),
            protection_level: level,
        }
    }

    /// Levels as aapt2 prints framework-res's: INTERNET normal (0x0), POST_NOTIFICATIONS dangerous (0x1), WRITE_SECURE_SETTINGS signature|privileged (0x12); an app's own signature permission
    /// (0x2), another app's signature permission, an app-defined dangerous one.
    fn platform_and_apps() -> [(&'static str, Vec<PermissionDecl>); 3] {
        [
            (
                "android",
                vec![
                    decl("android.permission.INTERNET", 0x0),
                    decl("android.permission.POST_NOTIFICATIONS", 0x1),
                    decl("android.permission.WRITE_SECURE_SETTINGS", 0x12),
                ],
            ),
            (
                "org.x",
                vec![
                    decl("org.x.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION", 0x2),
                    decl("org.x.DANGER", 0x1),
                ],
            ),
            ("org.y", vec![decl("org.y.SECRET", 0x2)]),
        ]
    }

    const REQUESTED: [&str; 7] = [
        "android.permission.INTERNET",
        "android.permission.POST_NOTIFICATIONS",
        "android.permission.WRITE_SECURE_SETTINGS",
        "org.x.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION",
        "org.x.DANGER",
        "org.y.SECRET",
        "org.z.UNDEFINED",
    ];

    /// (name, runtime, granted, flags) of `initial_states` for requester org.x. Signers: org.x shares its signer with itself and with `android`; org.y does not.
    fn states_with(target_sdk: i32, defaults: InstallDefaults) -> Vec<(String, bool, bool, u32)> {
        let defs = platform_and_apps();
        let registry = registry(defs.iter().flat_map(|(owner, list)| {
            list.iter()
                .map(move |d| (*owner, d.name.as_str(), d.protection_level))
        }));
        let signed_like = |definer: &str| matches!(definer, "org.x" | "android");
        initial_states(
            target_sdk,
            REQUESTED,
            &registry,
            defaults,
            &plain(signed_like),
        )
        .into_iter()
        .map(|s| (s.name, s.runtime, s.granted, s.flags))
        .collect()
    }

    /// AOSP's states (no desktop default).
    fn states(target_sdk: i32) -> Vec<(String, bool, bool, u32)> {
        states_with(target_sdk, InstallDefaults::default())
    }

    fn row(name: &str, runtime: bool, granted: bool, flags: u32) -> (String, bool, bool, u32) {
        (name.to_owned(), runtime, granted, flags)
    }

    /// restorePermissionState, targetSdk >= M (36, AB2's): normal and own-signature granted at install; dangerous ones runtime, not granted, flags 0 (appSupportsRuntimePermissions branch keeps
    /// the absent previous state); a non-privileged requester signed like android gets android's signature|privileged one by signer; another signer's signature and undefined permissions get no state.
    #[test]
    fn modern_app_runtime_permissions_start_denied() {
        assert_eq!(
            states(36),
            [
                row("android.permission.INTERNET", false, true, 0),
                row("android.permission.POST_NOTIFICATIONS", true, false, 0),
                row("android.permission.WRITE_SECURE_SETTINGS", false, true, 0),
                row(
                    "org.x.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION",
                    false,
                    true,
                    0
                ),
                row("org.x.DANGER", true, false, 0),
            ]
        );
    }

    /// restorePermissionState, targetSdk < M (22): every runtime permission granted; a new platform-defined one carries REVIEW_REQUIRED | REVOKED_COMPAT = 0x40 | 0x8 (PackageManager.java:5300, :5330,
    /// :5423); an app-defined one no flags. M itself (23) is the first non-legacy target.
    #[test]
    fn legacy_app_runtime_permissions_are_granted_for_review() {
        assert_eq!(
            states(22),
            [
                row("android.permission.INTERNET", false, true, 0),
                row("android.permission.POST_NOTIFICATIONS", true, true, 0x48),
                row("android.permission.WRITE_SECURE_SETTINGS", false, true, 0),
                row(
                    "org.x.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION",
                    false,
                    true,
                    0
                ),
                row("org.x.DANGER", true, true, 0),
            ]
        );
        assert_eq!(states(23), states(36));
    }

    /// (granted, flags) of POST_NOTIFICATIONS in `states_with(target_sdk, defaults)`.
    fn post_notifications(target_sdk: i32, defaults: InstallDefaults) -> (bool, u32) {
        let state = states_with(target_sdk, defaults)
            .into_iter()
            .find(|s| s.0 == "android.permission.POST_NOTIFICATIONS")
            .expect("POST_NOTIFICATIONS has a state");
        (state.2, state.3)
    }

    /// PN1 (OD5, desktop default): with `grant_notifications`, a runtime-model app's POST_NOTIFICATIONS starts granted as GRANTED_BY_DEFAULT = 0x20 (PackageManager.java:5320, 1 << 5),
    /// implicit (targetSdk 31) or explicit. Off = AOSP's denied state (`modern_app_runtime_permissions_start_denied`). targetSdk < M keeps its review grant 0x48 both ways.
    /// DANGER stays denied: the default names POST_NOTIFICATIONS only.
    #[test]
    fn post_notifications_granted_by_default_when_on() {
        let on = InstallDefaults {
            grant_notifications: true,
        };
        let off = InstallDefaults::default();
        assert_eq!(post_notifications(36, on), (true, 0x20));
        assert_eq!(post_notifications(31, on), (true, 0x20));
        assert_eq!(post_notifications(36, off), (false, 0));
        assert_eq!(post_notifications(22, on), (true, 0x48));
        assert_eq!(post_notifications(22, off), (true, 0x48));
        assert!(states_with(36, on).contains(&row("org.x.DANGER", true, false, 0)));
    }

    /// Signer rule (AOSP shouldGrantPermissionBySignature :3359-3384), expected from AOSP's rule, not from the code: a SIGNATURE permission is granted to a requester signed like its
    /// definer or like `android`; another signer gets no state. A non-privileged requester passes the allowlist, so signature|privileged follows the signer too. Keys: android and org.plat = platform; org.def and org.app = dev; org.other = other.
    #[test]
    fn signature_permission_follows_definer_or_platform_signer() {
        const GRANT: &str = "android.permission.GRANT_RUNTIME_PERMISSIONS";
        const SIG: &str = "org.def.SIG";
        const PRIV_SIG: &str = "org.def.PRIV";
        let key = |p: &str| match p {
            "android" | "org.plat" => "platform",
            "org.def" | "org.app" => "dev",
            _ => "other",
        };
        let reg = registry([
            ("android", GRANT, 0x2),
            ("org.def", SIG, 0x2),
            ("org.def", PRIV_SIG, 0x12),
        ]);
        let granted = |requester: &str, requested: &[&str]| -> Vec<String> {
            initial_states(
                36,
                requested.iter().copied(),
                &reg,
                InstallDefaults::default(),
                &plain(|definer: &str| {
                    key(definer) == key(requester) || key("android") == key(requester)
                }),
            )
            .into_iter()
            .map(|s| s.name)
            .collect()
        };
        assert_eq!(granted("org.plat", &[GRANT, SIG]), [GRANT, SIG]);
        assert_eq!(granted("org.app", &[SIG]), [SIG]);
        assert_eq!(granted("org.app", &[GRANT]), Vec::<String>::new());
        assert_eq!(granted("org.other", &[GRANT, SIG]), Vec::<String>::new());
        assert_eq!(granted("org.plat", &[PRIV_SIG]), [PRIV_SIG]);
        assert_eq!(granted("org.other", &[PRIV_SIG]), Vec::<String>::new());
    }

    /// checkPrivilegedPermissionAllowlist (:3262-3317), enforce, literal branches: `android` itself, a non-privileged package, a permission defined by another package than android -> Pass;
    /// allow -> Pass, deny -> Fail; absent: an updated system app Pass, at boot Violation, after boot Fail.
    #[test]
    fn privapp_allowlist_branches() {
        use Allowlist::*;
        let a = PLATFORM_PACKAGE;
        assert_eq!(privapp_allowlist(a, true, false, a, None, true), Pass);
        assert_eq!(privapp_allowlist("p", false, false, a, None, true), Pass);
        assert_eq!(
            privapp_allowlist("p", true, false, "org.def", None, true),
            Pass
        );
        assert_eq!(
            privapp_allowlist("p", true, false, a, Some(true), true),
            Pass
        );
        assert_eq!(
            privapp_allowlist("p", true, false, a, Some(false), true),
            Fail
        );
        assert_eq!(
            privapp_allowlist("p", true, true, a, Some(false), true),
            Fail
        );
        assert_eq!(privapp_allowlist("p", true, true, a, None, true), Pass);
        assert_eq!(
            privapp_allowlist("p", true, false, a, None, true),
            Violation
        );
        assert_eq!(privapp_allowlist("p", true, false, a, None, false), Fail);
    }

    /// restorePermissionState :2767-2772 for android's signature|privileged permission: allowlist pass AND (signer rule OR privileged protection-flag branch). Platform-signed and
    /// other-signed priv-apps, allowlisted or denied.
    #[test]
    fn privileged_signature_needs_allowlist_and_signer_or_privileged() {
        const P: &str = "android.permission.CHANGE_COMPONENT_ENABLED_STATE";
        // signature|privileged|role as aapt2 prints it: 0x2 | 0x10 | 0x4000000
        let reg = registry([("android", P, 0x0400_0012)]);
        let granted = |signed: bool, privileged: bool, allowed: bool| {
            let r = R {
                signed: move |_: &str| signed,
                privileged,
                allow: move |_: &str| allowed,
            };
            !initial_states(36, [P], &reg, InstallDefaults::default(), &r).is_empty()
        };
        assert!(granted(true, true, true));
        assert!(granted(false, true, true));
        assert!(!granted(true, true, false));
        assert!(!granted(false, true, false));
        assert!(!granted(false, false, true));
    }

    #[test]
    fn app_holds_its_grants_all_or_any() {
        let granted = |p: &str| p == "A";
        assert!(holds(10_000, &["A"], false, granted));
        assert!(!holds(10_000, &["A", "B"], false, granted));
        assert!(holds(10_000, &["B", "A"], true, granted));
        assert!(!holds(10_000, &["B"], true, granted));
        assert!(!holds(10_000, &[], false, granted));
    }

    #[test]
    fn system_and_root_in_any_user_hold_everything() {
        // uids: AID_ROOT, AID_SYSTEM, AID_SYSTEM in user 10 (10 * 100000 + 1000), AID_SHELL 2000, the first app uid, an app in user 10
        let none = |_: &str| false;
        assert!(holds(0, &["A"], false, none));
        assert!(holds(1000, &["A", "B"], false, none));
        assert!(holds(1_001_000, &["A"], true, none));
        assert!(!holds(2000, &["A"], false, none));
        assert!(!holds(10_000, &["A"], false, none));
        assert!(!holds(1_010_123, &[], false, none));
        assert_eq!((app_id(1_010_123), user_id(1_010_123)), (10_123, 10));
    }

    #[test]
    fn packages_are_filtered_for_applications_only() {
        assert!(
            sees_all_packages(ROOT_UID)
                && sees_all_packages(SYSTEM_UID)
                && sees_all_packages(SHELL_UID)
        );
        assert!(!sees_all_packages(FIRST_APPLICATION_UID) && !sees_all_packages(1_010_123));
    }
}
