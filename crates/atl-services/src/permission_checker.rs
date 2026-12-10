// SPDX-License-Identifier: MIT
//! The `permission_checker` service (Context.PERMISSION_CHECKER_SERVICE; PermissionManagerService.PermissionCheckerService, services/core/java/com/android/server/pm/permission/
//! PermissionManagerService.java :1001-1744 at the pin). PermissionCheckerManager fetches it with getServiceOrThrow, so without it every PermissionChecker call NPEs (Play Store at startup).
//! Rules follow AOSP over an attribution chain (AttributionSourceState and its `next[0]`, node 0 = the source asked about):
//! - checkPermission (:1139-1180): undefined permission -> HARD_DENIED; app-op permission -> [`check_app_op`]; runtime -> [`check_runtime`]; else node 0 holds it (unless fromDatasource),
//!   then the rest of the chain recursively. Per-node grant (:1375-1404) = Context.checkPermission of the node's uid, false when the node renounced it and holds RENOUNCE_PERMISSIONS.
//! - checkOp (:1455-1520): no op or no package -> HARD_DENIED, else the op transaction per link; ERRORED -> HARD, IGNORED -> SOFT.
//! - The op transaction (performOpTransaction :1522-1690): a preflight reads raw modes (unsafeCheckOpRawNoThrow); a data delivery notes (or starts) the op and, for an attributedOp, checks
//!   the permission's own op first; the result is max(checked, noted). A proxy link (noteProxyOp) = the proxy's note mode unless skipped, then the proxied node's.
//!
//! Not modelled, with what ATL answers instead:
//! - Attribution-source registry: IPermissionManager.registerAttributionSource / isRegisteredAttributionSource are not implemented, so no node is trusted (AttributionSource.isTrusted);
//!   any chain with a proxy link other than a datasource's single receiver answers HARD_DENIED, AOSP's answer for unregistered sources.
//! - AppOps records nothing: a started op answers its note mode, attribution flags and chain ids are not computed, finishDataDelivery has nothing to finish (answers, counted).
//! - The hotword-detection isolated-uid grant (no isolated processes) and the HealthConnect permission fallback of permissionToOpCode (no health permissions).
//! - Virtual devices: the node's deviceId is ignored (only the default device exists).
//! - AppOps calls run with the checker's caller as calling uid, as an in-process binder call in system_server keeps it.

use std::sync::Arc;

use atl_aidl::aidl::android::content::AttributionSourceState::AttributionSourceState;
use atl_aidl::aidl::android::permission::IPermissionChecker::{
    BnPermissionChecker, IPermissionChecker,
};
use atl_services_types::app_ops;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::appops::AppOps;
use crate::packages::{PermissionKind, Permissions};

/// The name the answers are counted under.
const INTERFACE: &str = "IPermissionChecker";
/// PermissionChecker.PERMISSION_GRANTED / PERMISSION_SOFT_DENIED / PERMISSION_HARD_DENIED.
pub const GRANTED: i32 = 0;
pub const SOFT_DENIED: i32 = 1;
pub const HARD_DENIED: i32 = 2;
/// AppOpsManager.OP_NONE.
const OP_NONE: i32 = -1;
const RENOUNCE_PERMISSIONS: &str = "android.permission.RENOUNCE_PERMISSIONS";

/// One node of an attribution chain: what the rules read of an AttributionSource.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Node {
    pub uid: i32,
    pub package: Option<String>,
    pub renounced: Vec<String>,
}

/// The chain of `state`: the node, then `next[0]` and so on.
pub fn chain_of(state: &AttributionSourceState) -> Vec<Node> {
    let mut out = Vec::new();
    let mut cur = Some(state);
    while let Some(s) = cur {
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

/// What the rules ask of the system: permission definitions and grants, app-op modes, packages, trust.
pub trait Env {
    /// The definition's kind; None = undefined.
    fn kind(&self, permission: &str) -> Option<PermissionKind>;
    /// Context.checkPermission(permission, INVALID_PID, uid) == GRANTED.
    fn granted(&self, uid: i32, permission: &str) -> bool;
    /// AttributionSource.isTrusted of chain node `node`.
    fn trusted(&self, node: &Node) -> bool;
    /// PackageManager.getPackagesForUid(uid)[0].
    fn first_package(&self, uid: i32) -> Option<String>;
    /// checkOperation(Raw) of `op` for `package` of `uid` (unsafeCheckOpRawNoThrow when `raw`, else checkOpNoThrow).
    fn check_mode(&self, op: i32, uid: i32, package: &str, raw: bool) -> binder::Result<i32>;
    /// noteOpNoThrow / startOpNoThrow (startIfModeDefault false): the op's note mode.
    fn note_mode(&self, op: i32, uid: i32, package: &str) -> binder::Result<i32>;
}

/// resolvePackageName (:1718-1733): the node's package, else the uid's first package, else AppOpsManager.resolvePackageName's special uids.
fn resolve_package(env: &dyn Env, node: &Node) -> Option<String> {
    if let Some(p) = &node.package {
        return Some(p.clone());
    }
    if let Some(p) = env.first_package(node.uid) {
        return Some(p);
    }
    // AppOpsManager.resolvePackageName (AppOpsManager.java:8730-8745): Process ROOT 0, SHELL 2000, MEDIA 1013, AUDIOSERVER 1041, CAMERASERVER 1047, SYSTEM 1000 (null package)
    Some(
        match node.uid {
            0 => "root",
            2000 => "com.android.shell",
            1013 => "media",
            1041 => "audioserver",
            1047 => "cameraserver",
            1000 => "android",
            _ => return None,
        }
        .to_owned(),
    )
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
        env.note_mode(noted_op, source.uid, &package)?
    } else {
        proxy_mode(env, chain, accessor, noted_op, &package, t.skip_proxy)?
    };
    Ok(checked.max(noted))
}

/// noteProxyOperation / startProxyOperation over `chain[proxy]` and its next node: the proxy's note mode unless skipped (a non-ALLOWED one stands), then the proxied node's.
fn proxy_mode(
    env: &dyn Env,
    chain: &[Node],
    proxy: usize,
    op: i32,
    proxy_package: &str,
    skip_proxy: bool,
) -> binder::Result<i32> {
    if !skip_proxy {
        let mode = env.note_mode(op, chain[proxy].uid, proxy_package)?;
        if mode != app_ops::ALLOWED {
            return Ok(mode);
        }
    }
    let Some(proxied) = chain.get(proxy + 1) else {
        return Ok(app_ops::ERRORED);
    };
    match resolve_package(env, proxied) {
        Some(p) => env.note_mode(op, proxied.uid, &p),
        None => Ok(app_ops::ERRORED),
    }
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

/// The system's answers: the permission registry and grants, the appops policy read as the checker's caller.
struct SystemEnv<'a> {
    permissions: &'a Permissions,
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
        u32::try_from(uid)
            .ok()
            .and_then(|uid| self.app_ops.package_of_uid(uid))
    }

    fn check_mode(&self, op: i32, uid: i32, package: &str, raw: bool) -> binder::Result<i32> {
        self.app_ops.check_mode(self.caller, op, uid, package, raw)
    }

    fn note_mode(&self, op: i32, uid: i32, package: &str) -> binder::Result<i32> {
        self.app_ops.note_mode(self.caller, op, uid, package)
    }
}

struct PermissionChecker {
    permissions: Arc<Permissions>,
    app_ops: AppOps,
}

impl Interface for PermissionChecker {}

impl PermissionChecker {
    fn env(&self) -> SystemEnv<'_> {
        SystemEnv {
            permissions: &self.permissions,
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
        if start && result == HARD_DENIED {
            atl_diag::answered(
                INTERFACE,
                "checkPermission: failed start, nothing to finish",
            );
        }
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
        if start && result != GRANTED {
            atl_diag::answered(INTERFACE, "checkOp: failed start, nothing to finish");
        }
        atl_diag::answered(INTERFACE, "checkOp");
        Ok(result)
    }
}

/// Objects.requireNonNull / the AttributionSource constructor on a null argument.
fn non_null<T>(v: Option<T>) -> binder::Result<T> {
    v.ok_or_else(|| Status::new_exception(ExceptionCode::NULL_POINTER, None))
}

/// The `permission_checker` binder, for `addService`; `app_ops` is a second handle on the appops policy (same Arcs), not a second policy.
pub fn new_binder(permissions: Arc<Permissions>, app_ops: AppOps) -> SpIBinder {
    BnPermissionChecker::new_binder(
        PermissionChecker {
            permissions,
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

    /// Grants per uid, one mode per (op, uid), packages per uid, nothing trusted.
    #[derive(Default)]
    struct Fake {
        grants: Vec<(i32, &'static str)>,
        modes: BTreeMap<(i32, i32), i32>,
        packages: BTreeMap<i32, &'static str>,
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
        fn note_mode(&self, op: i32, uid: i32, p: &str) -> binder::Result<i32> {
            self.check_mode(op, uid, p, false)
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
}
