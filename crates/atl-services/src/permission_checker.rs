// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `permission_checker` service (Context.PERMISSION_CHECKER_SERVICE; PermissionManagerService.PermissionCheckerService, services/core/java/com/android/server/pm/permission/
//! PermissionManagerService.java :1001-1744 at the pin). PermissionCheckerManager fetches it with getServiceOrThrow, so without it every PermissionChecker call NPEs (Play Store at startup).
//! Rules follow AOSP over an attribution chain (AttributionSourceState and its `next[0]`, node 0 = the source asked about):
//! - checkPermission (:1139-1180): undefined permission -> HARD_DENIED; app-op permission -> [`check_app_op`]; runtime -> [`check_runtime`]; else node 0 holds it (unless fromDatasource),
//!   then the rest of the chain recursively. Per-node grant (:1375-1404) = Context.checkPermission of the node's uid, false when the node renounced it and holds RENOUNCE_PERMISSIONS.
//! - checkOp (:1455-1520): no op or no package -> HARD_DENIED, else the op transaction per link; ERRORED -> HARD, IGNORED -> SOFT.
//! - The op transaction (performOpTransaction :1522-1690): a preflight reads raw modes (unsafeCheckOpRawNoThrow); a data delivery notes (or starts) the op and, for an attributedOp, checks
//!   the permission's own op first; the result is max(checked, noted). A self-access note of a uid that is not the caller's throws in AppOps (verifyIncomingUid) and falls back to a proxy
//!   note over the unresolved link; a proxy link = AppOps' noteProxyOperation rule ([`AppOps::note_proxy_operation`]), whose SecurityException leaves the checker.
//! - A node without package takes the first of getPackagesForUid as the caller sees it (Packages::packages_for_uid).
//!
//! Not modelled, with what ATL answers instead:
//! - Attribution-source registry: IPermissionManager.registerAttributionSource / isRegisteredAttributionSource are not implemented, so no node is trusted (AttributionSource.isTrusted);
//!   any chain with a proxy link other than a datasource's single receiver answers HARD_DENIED, AOSP's answer for unregistered sources.
//! - AppOps records nothing: a started op answers its note mode, attribution flags and chain ids are not computed, finishDataDelivery has nothing to finish (answers, counted, a start
//!   granted or failed alike).
//! - The hotword-detection isolated-uid grant (no isolated processes) and the HealthConnect permission fallback of permissionToOpCode (no health permissions).
//! - Virtual devices: a node's non-default deviceId is read as the default device (counted; only the default device exists).
//! - AppOps and PackageManager calls run with the checker's caller as calling uid, as an in-process call in system_server keeps it.

use std::sync::Arc;

use atl_aidl::aidl::android::content::AttributionSourceState::AttributionSourceState;
use atl_aidl::aidl::android::permission::IPermissionChecker::{
    BnPermissionChecker, IPermissionChecker,
};
use atl_parcelables::android::content::AttributionSource;
use atl_services_types::app_ops;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::appops::{AppOps, resolve_package_name};
use crate::packages::{PackageTable, PermissionKind, Permissions};

/// The name the answers are counted under.
const INTERFACE: &str = "IPermissionChecker";
/// PermissionChecker.PERMISSION_GRANTED / PERMISSION_SOFT_DENIED / PERMISSION_HARD_DENIED.
pub const GRANTED: i32 = 0;
pub const SOFT_DENIED: i32 = 1;
pub const HARD_DENIED: i32 = 2;
/// AppOpsManager.OP_NONE.
const OP_NONE: i32 = -1;
/// Context.DEVICE_ID_DEFAULT.
const DEVICE_ID_DEFAULT: i32 = 0;
const RENOUNCE_PERMISSIONS: &str = "android.permission.RENOUNCE_PERMISSIONS";

/// One node of an attribution chain: what the rules read of an AttributionSource.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Node {
    pub uid: i32,
    pub package: Option<String>,
    pub renounced: Vec<String>,
}

/// The chain of `state`: the node, then `next[0]` and so on. A node on a virtual device is read as on the default one (counted).
pub fn chain_of(state: &AttributionSourceState) -> Vec<Node> {
    let mut out = Vec::new();
    let mut cur = Some(state);
    while let Some(s) = cur {
        if s.deviceId != DEVICE_ID_DEFAULT {
            atl_diag::answered(INTERFACE, "virtual deviceId read as the default device");
        }
        out.push(Node {
            uid: s.uid,
            package: s.packageName.clone(),
            renounced: s
                .renouncedPermissions
                .iter()
                .flatten()
                .flatten()
                .cloned()
                .collect(),
        });
        cur = s
            .next
            .as_ref()
            .and_then(|n| n.first())
            .and_then(Option::as_ref);
    }
    out
}

/// What the rules ask of the system: permission definitions and grants, app-op modes, packages, trust. Every answer is read as the checker's caller: the checker runs in system_server
/// without clearing the calling identity, so its in-process AppOps and PackageManager calls see the app's uid (AppOpsService.verifyIncomingUid, ComputerEngine's filtering).
pub trait Env {
    /// The definition's kind; None = undefined.
    fn kind(&self, permission: &str) -> Option<PermissionKind>;
    /// Context.checkPermission(permission, INVALID_PID, uid) == GRANTED.
    fn granted(&self, uid: i32, permission: &str) -> bool;
    /// AttributionSource.isTrusted of chain node `node`.
    fn trusted(&self, node: &Node) -> bool;
    /// PackageManager.getPackagesForUid(uid)[0] as the caller sees it.
    fn first_package(&self, uid: i32) -> Option<String>;
    /// checkOperation(Raw) of `op` for `package` of `uid` (unsafeCheckOpRawNoThrow when `raw`, else checkOpNoThrow).
    fn check_mode(&self, op: i32, uid: i32, package: &str, raw: bool) -> binder::Result<i32>;
    /// noteOpNoThrow / startOpNoThrow (startIfModeDefault false): the op's note mode; SecurityException when `uid` is not the caller's and the caller lacks UPDATE_APP_OPS_STATS.
    fn note_op(&self, op: i32, uid: i32, package: &str) -> binder::Result<i32>;
    /// noteProxyOpNoThrow / startProxyOpNoThrow over `proxy` and its next node `proxied`: SecurityException when the proxy is not the caller and the caller lacks UPDATE_APP_OPS_STATS.
    fn note_proxy_op(
        &self,
        op: i32,
        proxy: &Node,
        proxied: Option<&Node>,
        skip_proxy: bool,
    ) -> binder::Result<i32>;
}

/// resolvePackageName (:1718-1733): the node's package, else the uid's first package, else AppOpsManager.resolvePackageName's special uids.
fn resolve_package(env: &dyn Env, node: &Node) -> Option<String> {
    node.package
        .clone()
        .or_else(|| env.first_package(node.uid))
        .or_else(|| resolve_package_name(node.uid, None))
}

/// The per-node grant (:1375-1404): granted, and not renounced by a RENOUNCE_PERMISSIONS holder.
fn node_granted(env: &dyn Env, node: &Node, permission: &str) -> bool {
    env.granted(node.uid, permission)
        && !(node.renounced.iter().any(|r| r == permission)
            && env.granted(node.uid, RENOUNCE_PERMISSIONS))
}

/// The flags of one performOpTransaction call.
struct Transaction {
    for_data: bool,
    skip_proxy: bool,
    self_access: bool,
    single_receiver: bool,
    attributed_op: i32,
}

/// performOpTransaction (:1522-1690) for link `i` of `chain`. A started op is answered as noted (AppOps records nothing).
fn perform(
    env: &dyn Env,
    chain: &[Node],
    i: usize,
    op: i32,
    t: &Transaction,
) -> binder::Result<i32> {
    let accessor = if t.single_receiver { i + 1 } else { i };
    let source = &chain[accessor];
    let Some(package) = resolve_package(env, source) else {
        return Ok(app_ops::ERRORED);
    };
    if !t.for_data {
        let mode = if t.skip_proxy && !t.single_receiver {
            app_ops::ALLOWED
        } else {
            env.check_mode(op, source.uid, &package, true)?
        };
        if let Some(next) = chain.get(accessor + 1).filter(|_| !t.self_access)
            && mode == app_ops::ALLOWED
        {
            let Some(next_package) = resolve_package(env, next) else {
                return Ok(app_ops::ERRORED);
            };
            return env.check_mode(op, next.uid, &next_package, true);
        }
        return Ok(mode);
    }
    let (mut noted_op, mut checked) = (op, app_ops::ALLOWED);
    if t.attributed_op != OP_NONE && t.attributed_op != op {
        checked = env.check_mode(op, source.uid, &package, false)?;
        if checked == app_ops::ERRORED {
            return Ok(checked);
        }
        noted_op = t.attributed_op;
    }
    let noted = if t.self_access {
        match env.note_op(noted_op, source.uid, &package) {
            // a datasource without UPDATE_APP_OPS_STATS (:1630-1640): the fallback proxy note blames the unresolved link `i` and its next node; a throw here leaves the checker
            Err(e) if e.exception_code() == ExceptionCode::SECURITY => {
                env.note_proxy_op(noted_op, &chain[i], chain.get(i + 1), t.skip_proxy)?
            }
            r => r?,
        }
    } else {
        // the resolved accessor (:1617-1619); AOSP rethrows a SecurityException with the chain in its message
        let resolved = Node {
            package: Some(package),
            ..source.clone()
        };
        env.note_proxy_op(noted_op, &resolved, chain.get(accessor + 1), t.skip_proxy)?
    };
    Ok(checked.max(noted))
}

/// PermissionCheckerService.checkPermission (static, :1139-1180) over `chain` (node 0 = the source asked about). No startDataDelivery flag: a start answers as a note here.
pub fn check_permission(
    env: &dyn Env,
    permission: &str,
    chain: &[Node],
    for_data: bool,
    from_datasource: bool,
    attributed_op: i32,
) -> binder::Result<i32> {
    let Some(kind) = env.kind(permission) else {
        return Ok(HARD_DENIED);
    };
    match kind {
        PermissionKind::AppOp => check_app_op(env, permission, chain, for_data, from_datasource),
        PermissionKind::Runtime => check_runtime(
            env,
            permission,
            chain,
            for_data,
            from_datasource,
            attributed_op,
        ),
        PermissionKind::Other => {
            if !from_datasource && !node_granted(env, &chain[0], permission) {
                return Ok(HARD_DENIED);
            }
            if chain.len() > 1 {
                return check_permission(
                    env,
                    permission,
                    &chain[1..],
                    for_data,
                    false,
                    attributed_op,
                );
            }
            Ok(GRANTED)
        }
    }
}

/// checkAppOpPermission (:1184-1247).
fn check_app_op(
    env: &dyn Env,
    permission: &str,
    chain: &[Node],
    for_data: bool,
    from_datasource: bool,
) -> binder::Result<i32> {
    let Some(op) = app_ops::permission_to_op(permission) else {
        // AOSP: Slog.wtf "Appop permission ... with no app op defined!"
        atl_diag::answered(INTERFACE, "app-op permission without an op");
        return Ok(HARD_DENIED);
    };
    let op = op as i32;
    let mut i = 0;
    loop {
        let skip = from_datasource || i > 0;
        let next = chain.get(i + 1);
        if !(from_datasource && i == 0) && next.is_some() && !env.trusted(&chain[i]) {
            return Ok(HARD_DENIED);
        }
        let single_receiver = from_datasource && i == 0 && chain.len() == 2;
        let t = Transaction {
            for_data,
            skip_proxy: skip,
            self_access: single_receiver || next.is_none(),
            single_receiver,
            attributed_op: OP_NONE,
        };
        match perform(env, chain, i, op, &t)? {
            app_ops::IGNORED | app_ops::ERRORED => return Ok(HARD_DENIED),
            app_ops::DEFAULT => {
                // AOSP checks the chain head here, not the current link
                if !skip && !node_granted(env, &chain[0], permission) {
                    return Ok(HARD_DENIED);
                }
                if next.is_some_and(|n| !node_granted(env, n, permission)) {
                    return Ok(HARD_DENIED);
                }
            }
            _ => {}
        }
        if i + 2 >= chain.len() {
            return Ok(GRANTED);
        }
        i += 1;
    }
}

/// checkRuntimePermission (:1249-1373). Attribution flags and chain ids are not computed (AppOps records nothing); a failed start has nothing to finish.
fn check_runtime(
    env: &dyn Env,
    permission: &str,
    chain: &[Node],
    for_data: bool,
    from_datasource: bool,
    attributed_op: i32,
) -> binder::Result<i32> {
    let op = app_ops::permission_to_op(permission).map(|op| op as i32);
    let mut i = 0;
    loop {
        let skip = from_datasource || i > 0;
        let next = chain.get(i + 1);
        let datasource = from_datasource && i == 0;
        if !datasource && next.is_some() && !env.trusted(&chain[i]) {
            return Ok(HARD_DENIED);
        }
        if !skip && !node_granted(env, &chain[i], permission) {
            return Ok(HARD_DENIED);
        }
        if next.is_some_and(|n| !node_granted(env, n, permission)) {
            return Ok(HARD_DENIED);
        }
        let Some(op) = op else {
            if next.is_none() {
                return Ok(GRANTED);
            }
            i += 1;
            continue;
        };
        let single_receiver = datasource && chain.len() == 2;
        let t = Transaction {
            for_data,
            skip_proxy: skip,
            self_access: single_receiver || next.is_none(),
            single_receiver,
            attributed_op,
        };
        match perform(env, chain, i, op, &t)? {
            app_ops::ERRORED => return Ok(HARD_DENIED),
            app_ops::IGNORED => return Ok(SOFT_DENIED),
            _ => {}
        }
        if i + 2 >= chain.len() {
            return Ok(GRANTED);
        }
        i += 1;
    }
}

/// PermissionCheckerService.checkOp (static, :1455-1520).
pub fn check_op(env: &dyn Env, op: i32, chain: &[Node], for_data: bool) -> binder::Result<i32> {
    if op < 0 || chain[0].package.is_none() {
        return Ok(HARD_DENIED);
    }
    let mut i = 0;
    loop {
        let next = chain.get(i + 1);
        if next.is_some() && !env.trusted(&chain[i]) {
            return Ok(HARD_DENIED);
        }
        let t = Transaction {
            for_data,
            skip_proxy: i > 0,
            self_access: next.is_none(),
            single_receiver: false,
            attributed_op: OP_NONE,
        };
        match perform(env, chain, i, op, &t)? {
            app_ops::ERRORED => return Ok(HARD_DENIED),
            app_ops::IGNORED => return Ok(SOFT_DENIED),
            _ => {}
        }
        if i + 2 >= chain.len() {
            return Ok(GRANTED);
        }
        i += 1;
    }
}

/// The system's answers: the permission registry and grants, the package table and the appops policy, read as the checker's caller.
struct SystemEnv<'a> {
    permissions: &'a Permissions,
    packages: &'a PackageTable,
    app_ops: &'a AppOps,
    caller: u32,
}

impl Env for SystemEnv<'_> {
    fn kind(&self, permission: &str) -> Option<PermissionKind> {
        self.permissions.kind(permission)
    }

    fn granted(&self, uid: i32, permission: &str) -> bool {
        u32::try_from(uid).is_ok_and(|uid| self.permissions.check(uid, Some(permission)))
    }

    fn trusted(&self, _node: &Node) -> bool {
        // no attribution-source registry (IPermissionManager.registerAttributionSource): nothing is registered
        atl_diag::answered(INTERFACE, "attribution link untrusted (no registry)");
        false
    }

    fn first_package(&self, uid: i32) -> Option<String> {
        let uid = u32::try_from(uid).ok()?;
        let packages = self.packages.snapshot();
        let names = packages.packages_for_uid(self.caller, uid)?;
        names.first().map(|n| (*n).to_owned())
    }

    fn check_mode(&self, op: i32, uid: i32, package: &str, raw: bool) -> binder::Result<i32> {
        self.app_ops.check_mode(self.caller, op, uid, package, raw)
    }

    fn note_op(&self, op: i32, uid: i32, package: &str) -> binder::Result<i32> {
        self.app_ops
            .note_operation(self.caller, op, uid, Some(package))
    }

    fn note_proxy_op(
        &self,
        op: i32,
        proxy: &Node,
        proxied: Option<&Node>,
        skip_proxy: bool,
    ) -> binder::Result<i32> {
        self.app_ops.note_proxy_operation(
            self.caller,
            op,
            (proxy.uid, proxy.package.as_deref()),
            proxied.map(|n| (n.uid, n.package.as_deref())),
            skip_proxy,
        )
    }
}

/// PermissionManager.checkPermissionForDataDelivery(permission, source, null) as a service in system_server asks it: PermissionCheckerManager.checkPermission with forDataDelivery, no start, not from a datasource, no attributed op,
/// answered in-process (no binder hop, so the identity is the service's caller `caller`). `chain` is [`chain_of_source`].
pub fn check_data_delivery(
    permissions: &Permissions,
    packages: &PackageTable,
    app_ops: &AppOps,
    caller: u32,
    permission: &str,
    chain: &[Node],
) -> binder::Result<i32> {
    let env = SystemEnv {
        permissions,
        packages,
        app_ops,
        caller,
    };
    check_permission(&env, permission, chain, true, false, OP_NONE)
}

/// [`chain_of`] over the Java-side AttributionSource a service receives (`next[0]` and on).
pub fn chain_of_source(source: &AttributionSource) -> Vec<Node> {
    let mut out = Vec::new();
    let mut cur = Some(&source.state);
    while let Some(s) = cur {
        if s.device_id != DEVICE_ID_DEFAULT {
            atl_diag::answered(INTERFACE, "virtual deviceId read as the default device");
        }
        out.push(Node {
            uid: s.uid,
            package: s.package_name.clone(),
            renounced: s
                .renounced_permissions
                .iter()
                .flatten()
                .flatten()
                .cloned()
                .collect(),
        });
        cur = s.next.first();
    }
    out
}

struct PermissionChecker {
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    app_ops: AppOps,
}

impl Interface for PermissionChecker {}

impl PermissionChecker {
    fn env(&self) -> SystemEnv<'_> {
        SystemEnv {
            permissions: &self.permissions,
            packages: &self.packages,
            app_ops: &self.app_ops,
            caller: ThreadState::get_calling_uid(),
        }
    }
}

impl IPermissionChecker for PermissionChecker {
    fn r#checkPermission(
        &self,
        permission: Option<&str>,
        source: Option<&AttributionSourceState>,
        _message: Option<&str>,
        for_data: bool,
        start: bool,
        from_datasource: bool,
        attributed_op: i32,
    ) -> binder::Result<i32> {
        let permission = non_null(permission)?;
        let chain = chain_of(non_null(source)?);
        let result = check_permission(
            &self.env(),
            permission,
            &chain,
            for_data,
            from_datasource,
            attributed_op,
        )?;
        count_start("checkPermission", start, result);
        atl_diag::answered(INTERFACE, "checkPermission");
        Ok(result)
    }

    fn r#finishDataDelivery(
        &self,
        _op: i32,
        source: Option<&AttributionSourceState>,
        _from_datasource: bool,
    ) -> binder::Result<()> {
        non_null(source)?;
        atl_diag::answered(INTERFACE, "finishDataDelivery: no started ops recorded");
        Ok(())
    }

    fn r#checkOp(
        &self,
        op: i32,
        source: Option<&AttributionSourceState>,
        _message: Option<&str>,
        for_data: bool,
        start: bool,
    ) -> binder::Result<i32> {
        // an op past _NUM_OP throws in AppOps (verifyIncomingOp), reached through the op transaction
        let result = check_op(&self.env(), op, &chain_of(non_null(source)?), for_data)?;
        count_start("checkOp", start, result);
        atl_diag::answered(INTERFACE, "checkOp");
        Ok(result)
    }
}

/// A startDataDelivery answered as a note (AppOps records no started op): a granted start registers nothing, a failed one has nothing to finish.
fn count_start(method: &str, start: bool, result: i32) {
    if !start {
        return;
    }
    let what = if result == GRANTED {
        "granted start answered as a note"
    } else {
        "failed start, nothing to finish"
    };
    atl_diag::answered(INTERFACE, &format!("{method}: {what}"));
}

/// Objects.requireNonNull / the AttributionSource constructor on a null argument.
fn non_null<T>(v: Option<T>) -> binder::Result<T> {
    v.ok_or_else(|| Status::new_exception(ExceptionCode::NULL_POINTER, None))
}

/// The `permission_checker` binder, for `addService`; `app_ops` is a second handle on the appops policy (same Arcs), not a second policy.
pub fn new_binder(
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    app_ops: AppOps,
) -> SpIBinder {
    BnPermissionChecker::new_binder(
        PermissionChecker {
            permissions,
            packages,
            app_ops,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const CAMERA: &str = "android.permission.CAMERA"; // runtime, OP_CAMERA 26
    const INTERNET: &str = "android.permission.INTERNET"; // normal
    const SAW: &str = "android.permission.SYSTEM_ALERT_WINDOW"; // app-op, OP_SYSTEM_ALERT_WINDOW 24
    const OP_CAMERA: i32 = 26;

    /// Grants per uid, one mode per (op, uid), packages per uid, nothing trusted; `caller` None = a caller holding UPDATE_APP_OPS_STATS (notes any uid, keeps skipProxy).
    #[derive(Default)]
    struct Fake {
        grants: Vec<(i32, &'static str)>,
        modes: BTreeMap<(i32, i32), i32>,
        packages: BTreeMap<i32, &'static str>,
        caller: Option<i32>,
    }

    fn security() -> Status {
        Status::new_exception(ExceptionCode::SECURITY, None)
    }

    impl Env for Fake {
        fn kind(&self, p: &str) -> Option<PermissionKind> {
            match p {
                CAMERA => Some(PermissionKind::Runtime),
                SAW => Some(PermissionKind::AppOp),
                INTERNET | RENOUNCE_PERMISSIONS => Some(PermissionKind::Other),
                _ => None,
            }
        }
        fn granted(&self, uid: i32, p: &str) -> bool {
            self.grants.contains(&(uid, p))
        }
        fn trusted(&self, _: &Node) -> bool {
            false
        }
        fn first_package(&self, uid: i32) -> Option<String> {
            self.packages.get(&uid).map(|p| p.to_string())
        }
        fn check_mode(&self, op: i32, uid: i32, _: &str, _: bool) -> binder::Result<i32> {
            Ok(*self.modes.get(&(op, uid)).unwrap_or(&app_ops::ALLOWED))
        }
        fn note_op(&self, op: i32, uid: i32, p: &str) -> binder::Result<i32> {
            if self.caller.is_some_and(|c| c != uid) {
                return Err(security());
            }
            self.check_mode(op, uid, p, false)
        }
        fn note_proxy_op(
            &self,
            op: i32,
            proxy: &Node,
            proxied: Option<&Node>,
            skip_proxy: bool,
        ) -> binder::Result<i32> {
            if self.caller.is_some_and(|c| c != proxy.uid) {
                return Err(security());
            }
            if !(skip_proxy && self.caller.is_none()) {
                let mode = self.check_mode(op, proxy.uid, "", false)?;
                if mode != app_ops::ALLOWED {
                    return Ok(mode);
                }
            }
            proxied.map_or(Ok(app_ops::IGNORED), |n| {
                self.check_mode(op, n.uid, "", false)
            })
        }
    }

    fn node(uid: i32, package: Option<&str>) -> Node {
        Node {
            uid,
            package: package.map(str::to_owned),
            renounced: Vec::new(),
        }
    }

    fn check(env: &Fake, p: &str, chain: &[Node], for_data: bool, from_ds: bool) -> i32 {
        check_permission(env, p, chain, for_data, from_ds, OP_NONE).unwrap()
    }

    #[test]
    fn undefined_permission_is_hard_denied() {
        let env = Fake::default();
        assert_eq!(
            check(&env, "x.UNDEFINED", &[node(10100, Some("a"))], false, false),
            HARD_DENIED
        );
    }

    #[test]
    fn normal_permission_follows_the_grant_and_renounce() {
        let mut env = Fake {
            grants: vec![(10100, INTERNET)],
            ..Fake::default()
        };
        let mut n = node(10100, Some("a"));
        assert_eq!(check(&env, INTERNET, &[n.clone()], false, false), GRANTED);
        assert_eq!(
            check(&env, INTERNET, &[node(10101, Some("b"))], false, false),
            HARD_DENIED
        );
        // renounced: denied only for a RENOUNCE_PERMISSIONS holder
        n.renounced = vec![INTERNET.to_owned()];
        assert_eq!(check(&env, INTERNET, &[n.clone()], false, false), GRANTED);
        env.grants.push((10100, RENOUNCE_PERMISSIONS));
        assert_eq!(check(&env, INTERNET, &[n], false, false), HARD_DENIED);
    }

    #[test]
    fn app_op_default_mode_falls_back_to_the_grant() {
        let mut env = Fake::default();
        env.modes.insert((24, 10100), app_ops::DEFAULT);
        let a = [node(10100, Some("a"))];
        assert_eq!(check(&env, SAW, &a, false, false), HARD_DENIED);
        env.grants.push((10100, SAW));
        assert_eq!(check(&env, SAW, &a, false, false), GRANTED);
        env.modes.insert((24, 10100), app_ops::IGNORED);
        assert_eq!(check(&env, SAW, &a, false, false), HARD_DENIED);
    }

    #[test]
    fn runtime_modes_map_to_soft_and_hard_denials() {
        let mut env = Fake {
            grants: vec![(10100, CAMERA)],
            ..Fake::default()
        };
        let a = [node(10100, Some("a"))];
        assert_eq!(check(&env, CAMERA, &a, true, false), GRANTED);
        env.modes.insert((OP_CAMERA, 10100), app_ops::IGNORED);
        assert_eq!(check(&env, CAMERA, &a, true, false), SOFT_DENIED);
        env.modes.insert((OP_CAMERA, 10100), app_ops::ERRORED);
        assert_eq!(check(&env, CAMERA, &a, false, false), HARD_DENIED);
        // not granted -> hard before any op
        assert_eq!(
            check(&env, CAMERA, &[node(10101, Some("b"))], false, false),
            HARD_DENIED
        );
    }

    #[test]
    fn untrusted_proxy_link_is_hard_denied_but_a_datasource_single_receiver_is_not() {
        let env = Fake {
            grants: vec![(10100, CAMERA), (10101, CAMERA)],
            ..Fake::default()
        };
        let pair = [node(10100, Some("a")), node(10101, Some("b"))];
        assert_eq!(check(&env, CAMERA, &pair, true, false), HARD_DENIED);
        assert_eq!(check(&env, CAMERA, &pair, true, true), GRANTED);
        // the receiver's mode decides for the datasource case
        let mut env = env;
        env.modes.insert((OP_CAMERA, 10101), app_ops::IGNORED);
        assert_eq!(check(&env, CAMERA, &pair, true, true), SOFT_DENIED);
    }

    #[test]
    fn null_package_resolves_by_uid_and_check_op_needs_one() {
        let mut env = Fake {
            grants: vec![(10100, CAMERA)],
            ..Fake::default()
        };
        // no package for the uid -> the transaction errors -> hard
        assert_eq!(
            check(&env, CAMERA, &[node(10100, None)], false, false),
            HARD_DENIED
        );
        env.packages.insert(10100, "a");
        assert_eq!(
            check(&env, CAMERA, &[node(10100, None)], false, false),
            GRANTED
        );
        assert_eq!(
            check_op(&env, OP_CAMERA, &[node(10100, None)], false).unwrap(),
            HARD_DENIED
        );
        assert_eq!(
            check_op(&env, OP_CAMERA, &[node(10100, Some("a"))], false).unwrap(),
            GRANTED
        );
        assert_eq!(
            check_op(&env, OP_NONE, &[node(10100, Some("a"))], false).unwrap(),
            HARD_DENIED
        );
    }

    /// The real policy: framework-res defines CAMERA dangerous (protectionLevel 0x1 -> runtime); org.a (uid 10100) and org.b (10101) request it and hold it when named in `granted`;
    /// org.a queries org.b, org.b queries nothing (so org.b cannot see org.a); every uid is TOP.
    fn system(granted: &[&str]) -> (Arc<Permissions>, Arc<PackageTable>, AppOps) {
        use crate::packages::{Packages, fixture};
        use crate::uid_state::{ProcessState, UidView, UidViews};
        let app = |name: &str, uid: u32| {
            let mut r = fixture::record(name);
            r.uid = uid;
            r.info.requested_permissions = Some(vec![Some(CAMERA.to_owned())]);
            r
        };
        let mut a = app("org.a", 10100);
        a.queries.packages = vec!["org.b".to_owned()];
        let b = app("org.b", 10101);
        let table = Arc::new(PackageTable::new(Packages::new(
            vec![fixture::framework(&[(CAMERA, 0x1)]), a.clone(), b.clone()],
            BTreeMap::new(),
        )));
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        for r in [&a, &b] {
            if granted.contains(&r.name()) {
                permissions
                    .grant_runtime(r, CAMERA)
                    .expect("a requested runtime permission");
            }
        }
        let top: UidViews = Arc::new(|_| UidView {
            state: Some(ProcessState::Top),
            top_since: None,
            restricted_since: None,
            now: 0,
        });
        let app_ops = AppOps::new(Arc::clone(&permissions), Arc::clone(&table), top);
        (permissions, table, app_ops)
    }

    /// A data delivery noted for a single node that is not the caller: noteOp's verifyIncomingUid (AppOpsService :4681-4690) throws, the fallback noteProxyOpNoThrow over the same node
    /// (performOpTransaction :1640-1650) throws again in verifyIncomingProxyUid (:4667-4679: not the caller, untrusted, no UPDATE_APP_OPS_STATS) -> SecurityException out of checkPermission.
    /// The node's own uid as caller notes its op: GRANTED.
    #[test]
    fn data_delivery_for_a_foreign_single_node_throws() {
        let (permissions, packages, app_ops) = system(&["org.a"]);
        let env = |caller| SystemEnv {
            permissions: &permissions,
            packages: &packages,
            app_ops: &app_ops,
            caller,
        };
        let a = [node(10100, Some("org.a"))];
        let r = check_permission(&env(10101), CAMERA, &a, true, false, OP_NONE);
        assert_eq!(
            r.map_err(|e| e.exception_code()),
            Err(ExceptionCode::SECURITY)
        );
        assert_eq!(
            check_permission(&env(10100), CAMERA, &a, true, false, OP_NONE).unwrap(),
            GRANTED
        );
    }

    /// fromDatasource with one receiver: the receiver's self note is not the caller's (the datasource's) uid -> SecurityException -> noteProxyOpNoThrow over the datasource node; skipProxy is
    /// dropped (isCallerAndAttributionTrusted :4767-4779: the datasource is the caller and lacks UPDATE_APP_OPS_STATS), so the datasource's own CAMERA mode decides first (IGNORED when not
    /// granted -> SOFT_DENIED), then the receiver's.
    #[test]
    fn datasource_single_receiver_notes_the_datasource_first() {
        let pair = [node(10100, Some("org.a")), node(10101, Some("org.b"))];
        let run = |granted: &[&str]| {
            let (permissions, packages, app_ops) = system(granted);
            let env = SystemEnv {
                permissions: &permissions,
                packages: &packages,
                app_ops: &app_ops,
                caller: 10100,
            };
            check_permission(&env, CAMERA, &pair, true, true, OP_NONE).expect("no exception")
        };
        assert_eq!(run(&["org.b"]), SOFT_DENIED);
        assert_eq!(run(&["org.a", "org.b"]), GRANTED);
    }

    /// A node without package resolves through getPackagesForUid as the caller sees it (ComputerEngine :2004-2033, shouldFilterApplication per package): org.b cannot see org.a, so a
    /// preflight for uid 10100 asked by 10101 finds no package -> MODE_ERRORED (performOpTransaction :1538-1541) -> HARD_DENIED; org.a sees org.b (queries) and gets GRANTED for 10101.
    #[test]
    fn null_package_resolves_only_through_packages_the_caller_sees() {
        let (permissions, packages, app_ops) = system(&["org.a", "org.b"]);
        let env = |caller| SystemEnv {
            permissions: &permissions,
            packages: &packages,
            app_ops: &app_ops,
            caller,
        };
        let check = |caller, uid| {
            check_permission(
                &env(caller),
                CAMERA,
                &[node(uid, None)],
                false,
                false,
                OP_NONE,
            )
            .unwrap()
        };
        assert_eq!(check(10101, 10100), HARD_DENIED);
        assert_eq!(check(10100, 10101), GRANTED);
    }
}
