// SPDX-License-Identifier: AGPL-3.0-or-later
//! URI grant rules from AOSP UriGrantsManagerService and UriPermission; no binder or package lookup.
//! Provider facts, caller/target UIDs, URI text, modes and permission answers come from the caller.
//! One-user table: GrantUri.resolve strips the URI user part before keying content URIs.
//! forceUriPermissions has no ATL provider; non-owner provider access is treated as absent until one arrives.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crate::broadcast;
use crate::pattern_matcher::{self, Pattern};
use atl_services_types::permission;

/// Intent.FLAG_GRANT_READ_URI_PERMISSION (Intent.java:7164).
pub const FLAG_GRANT_READ_URI_PERMISSION: i32 = 0x0000_0001;
/// Intent.FLAG_GRANT_WRITE_URI_PERMISSION (Intent.java:7173).
pub const FLAG_GRANT_WRITE_URI_PERMISSION: i32 = 0x0000_0002;
/// Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION (Intent.java:7219).
pub const FLAG_GRANT_PERSISTABLE_URI_PERMISSION: i32 = 0x0000_0040;
/// Intent.FLAG_GRANT_PREFIX_URI_PERMISSION (Intent.java:7230).
pub const FLAG_GRANT_PREFIX_URI_PERMISSION: i32 = 0x0000_0080;

const ACCESS_FLAGS: i32 = FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_WRITE_URI_PERMISSION;
const ADVANCED_FLAGS: i32 =
    FLAG_GRANT_PERSISTABLE_URI_PERMISSION | FLAG_GRANT_PREFIX_URI_PERMISSION;
const ROOT_UID: i32 = 0;
const DOWNLOADS_AUTHORITY: &str = "downloads";
const STRENGTH_NONE: u8 = 0;
const STRENGTH_OWNED: u8 = 1;
const STRENGTH_GLOBAL: u8 = 2;
const STRENGTH_PERSISTABLE: u8 = 3;

/// One ProviderInfo path-permission row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathPermission {
    /// PatternMatcher applied to Uri.getPath().
    pub pattern: Pattern,
    /// Permission required for reads on matching paths.
    pub read_permission: Option<String>,
    /// Permission required for writes on matching paths.
    pub write_permission: Option<String>,
}

/// Provider facts used by the pure URI grant rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFacts {
    /// Provider package name.
    pub package: String,
    /// Provider application UID.
    pub uid: i32,
    /// ProviderInfo.authority, with aliases separated by semicolons.
    pub authority: String,
    /// ProviderInfo.exported.
    pub exported: bool,
    /// ProviderInfo.readPermission.
    pub read_permission: Option<String>,
    /// ProviderInfo.writePermission.
    pub write_permission: Option<String>,
    /// ProviderInfo.pathPermissions in declaration order.
    pub path_permissions: Vec<PathPermission>,
    /// ProviderInfo.grantUriPermissions.
    pub grant_uri_permissions: bool,
    /// ProviderInfo.uriPermissionPatterns.
    pub uri_permission_patterns: Vec<Pattern>,
    /// ProviderInfo.forceUriPermissions.
    pub force_uri_permissions: bool,
}

impl ProviderFacts {
    fn matches_authority(&self, authority: &str) -> bool {
        self.authority
            .split(';')
            .any(|candidate| candidate == authority)
    }
}

/// Resolved package target for a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Target package name.
    pub package: String,
    /// Target package UID.
    pub uid: i32,
}

/// One URI from the outer Intent's data or ClipData, resolved to provider facts.
#[derive(Clone, Copy)]
pub struct GrantRequest<'a> {
    /// Provider resolution result; absent providers produce no grant.
    pub provider: Option<&'a ProviderFacts>,
    /// Granting caller UID.
    pub caller_uid: i32,
    /// Resolved target package and UID.
    pub target: &'a Target,
    /// Android Uri.toString() value.
    pub uri: &'a str,
    /// Outer Intent grant flags.
    pub mode_flags: i32,
}

/// A grant failed AOSP's provider-policy or caller-authorization checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantError {
    /// Provider did not allow URI grants for this path.
    ProviderDoesNotAllow,
    /// Caller had neither provider access nor a grant of sufficient strength.
    CallerDoesNotHold,
}

/// Invalid input to checkContentUriPermissionFull.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckError {
    /// AOSP rejects negative UIDs.
    NegativeUid,
    /// The URI must use the content scheme and request read and/or write.
    InvalidContentUriOrMode,
}

/// Applying an owner-bound Needed set to another URI-grant table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyError {
    /// Owner and table do not share the same grant state.
    WrongTable,
}

/// Grants validated by collect and not yet applied.
#[derive(Clone, Default)]
pub struct Needed {
    grants: Vec<PendingGrant>,
}

impl Needed {
    /// Number of distinct target-URI-prefix entries.
    pub fn len(&self) -> usize {
        self.grants.len()
    }

    /// Whether collect found no grant to apply.
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }
}

/// The single in-memory grant table used by system-service policy.
#[derive(Clone, Default)]
pub struct UriGrants {
    table: Arc<Mutex<Table>>,
}

impl UriGrants {
    /// Construct an empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate requests before apply; holds is called only outside the table lock.
    ///
    /// Missing providers, non-content URIs, no-access modes and unresolved UIDs produce no grant.
    /// A SecurityException-equivalent error aborts collection without changing state.
    pub fn collect<'a, Requests, Holds>(
        &self,
        requests: Requests,
        mut holds: Holds,
    ) -> Result<Needed, GrantError>
    where
        Requests: IntoIterator<Item = GrantRequest<'a>>,
        Holds: FnMut(i32, &str) -> bool,
    {
        let mut collected = BTreeMap::<(i32, GrantKey), PendingGrant>::new();

        for request in requests {
            if request.mode_flags & ACCESS_FLAGS == 0 || uri_scheme(request.uri) != Some("content")
            {
                continue;
            }
            let Some(authority) = content_authority(request.uri) else {
                continue;
            };
            if is_system_or_root(request.caller_uid) && !is_settings_exception(&authority) {
                continue;
            }
            let Some(provider) = request.provider else {
                continue;
            };
            if !provider.matches_authority(&authority) || request.target.uid < 0 {
                continue;
            }

            let target_holds = provider_holds_permissions(
                provider,
                request.target.uid,
                request.uri,
                request.mode_flags,
                &mut holds,
            );
            let basic_grant = request.mode_flags & ADVANCED_FLAGS == 0;
            if basic_grant && target_holds {
                continue;
            }

            let grant_allowed = if provider.uri_permission_patterns.is_empty() {
                provider.grant_uri_permissions
            } else {
                broadcast::uri_path(request.uri).is_some_and(|path| {
                    provider
                        .uri_permission_patterns
                        .iter()
                        .any(|pattern| pattern_matcher::matches(pattern, &path))
                })
            };
            if !grant_allowed {
                return Err(GrantError::ProviderDoesNotAllow);
            }

            let caller_holds = provider_holds_permissions(
                provider,
                request.caller_uid,
                request.uri,
                request.mode_flags,
                &mut holds,
            );
            if !caller_holds && !self.check(request.caller_uid, request.uri, request.mode_flags) {
                return Err(GrantError::CallerDoesNotHold);
            }

            let key = GrantKey {
                uri: UriKey::new(request.uri),
                prefix: request.mode_flags & FLAG_GRANT_PREFIX_URI_PERMISSION != 0,
            };
            let pending = collected
                .entry((request.target.uid, key.clone()))
                .or_insert_with(|| PendingGrant {
                    target_uid: request.target.uid,
                    key,
                    mode_flags: 0,
                    source_packages: BTreeSet::new(),
                    target_packages: BTreeSet::new(),
                });
            pending.mode_flags |=
                request.mode_flags & (ACCESS_FLAGS | FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
            pending.source_packages.insert(provider.package.clone());
            pending
                .target_packages
                .insert(request.target.package.clone());
        }

        Ok(Needed {
            grants: collected.into_values().collect(),
        })
    }

    /// Apply previously collected grants without rechecking provider or permission state.
    ///
    /// None creates global grants; an owner makes them transient until that value is dropped.
    /// Reapplying a Needed set for service redelivery is idempotent for the same owner.
    pub fn apply(&self, needed: &Needed, owner: Option<&Owner>) -> Result<(), ApplyError> {
        if needed.is_empty() {
            return Ok(());
        }
        let owner_id = match owner {
            Some(owner) => {
                let Some(owner_table) = owner.table.upgrade() else {
                    return Err(ApplyError::WrongTable);
                };
                if !Arc::ptr_eq(&owner_table, &self.table) {
                    return Err(ApplyError::WrongTable);
                }
                Some(owner.id())
            }
            None => None,
        };

        let mut table = self.lock_table();
        for pending in &needed.grants {
            let entry = table
                .grants
                .entry((pending.target_uid, pending.key.clone()))
                .or_default();
            entry
                .source_packages
                .extend(pending.source_packages.iter().cloned());
            entry
                .target_packages
                .extend(pending.target_packages.iter().cloned());
            entry.grant_modes(pending.mode_flags, owner_id);
        }
        Ok(())
    }

    /// Create an owner whose drop releases its owned grants.
    pub fn new_owner(&self) -> Owner {
        Owner {
            identity: Arc::new(()),
            table: Arc::downgrade(&self.table),
        }
    }

    /// checkUriPermissionLocked: grant table only, with the root UID bypass.
    pub fn check(&self, uid: i32, uri: &str, mode_flags: i32) -> bool {
        if uid == ROOT_UID {
            return true;
        }

        let uri = UriKey::new(uri);
        let prefix = mode_flags & FLAG_GRANT_PREFIX_URI_PERMISSION != 0;
        let table = self.lock_table();
        let exact = GrantKey {
            uri: uri.clone(),
            prefix,
        };
        if table
            .grants
            .get(&(uid, exact))
            .is_some_and(|entry| entry.grants_access(mode_flags))
        {
            return true;
        }

        table.grants.iter().any(|((target_uid, key), entry)| {
            *target_uid == uid
                && key.prefix
                && uri.is_path_prefix_match(&key.uri)
                && entry.grants_access(mode_flags)
        })
    }

    /// checkContentUriPermissionFull: system/root, provider permissions, then explicit grants.
    pub fn check_full<Holds>(
        &self,
        provider: Option<&ProviderFacts>,
        uid: i32,
        uri: &str,
        mode_flags: i32,
        mut holds: Holds,
    ) -> Result<bool, CheckError>
    where
        Holds: FnMut(i32, &str) -> bool,
    {
        if uid < 0 {
            return Err(CheckError::NegativeUid);
        }
        if uri_scheme(uri) != Some("content") || mode_flags & ACCESS_FLAGS == 0 {
            return Err(CheckError::InvalidContentUriOrMode);
        }
        if is_system_or_root(uid) {
            return Ok(true);
        }
        let Some(provider) = provider else {
            return Ok(false);
        };
        let Some(authority) = content_authority(uri) else {
            return Ok(false);
        };
        if !provider.matches_authority(&authority) {
            return Ok(false);
        }
        if provider_holds_permissions(provider, uid, uri, mode_flags, &mut holds) {
            return Ok(true);
        }
        Ok(self.check(uid, uri, mode_flags))
    }

    /// Whether the UID has any active grant to any authority alias in the provider.
    pub fn authority_granted(&self, uid: i32, provider: &ProviderFacts) -> bool {
        let table = self.lock_table();
        table.grants.iter().any(|((target_uid, key), entry)| {
            *target_uid == uid
                && entry.has_access()
                && key
                    .uri
                    .authority
                    .as_deref()
                    .is_some_and(|authority| provider.matches_authority(authority))
        })
    }

    /// Revoke grants at or below uri; holds runs before locking.
    ///
    /// A caller without provider access can revoke only ownerless grants to itself.
    pub fn revoke<Holds>(
        &self,
        provider: Option<&ProviderFacts>,
        caller_uid: i32,
        target_package: Option<&str>,
        uri: &str,
        mode_flags: i32,
        mut holds: Holds,
    ) where
        Holds: FnMut(i32, &str) -> bool,
    {
        let Some(provider) = provider else {
            return;
        };
        let Some(authority) = content_authority(uri) else {
            return;
        };
        if !provider.matches_authority(&authority) || mode_flags & ACCESS_FLAGS == 0 {
            return;
        }
        let caller_holds =
            provider_holds_permissions(provider, caller_uid, uri, mode_flags, &mut holds);
        let revoke_uri = UriKey::new(uri);
        let revoke_modes = mode_flags & ACCESS_FLAGS;
        let mut table = self.lock_table();
        table.grants.retain(|(target_uid, key), entry| {
            if (!caller_holds && *target_uid != caller_uid)
                || target_package.is_some_and(|package| !entry.target_packages.contains(package))
                || !key.uri.is_path_prefix_match(&revoke_uri)
            {
                return true;
            }
            entry.revoke_modes(revoke_modes, caller_holds && target_package.is_none(), true);
            entry.has_access()
        });
    }

    /// Remove grants from or to a package; target_only limits matching to the grantee.
    ///
    /// Transient force-stop removal preserves persisted grants and skips the downloads authority.
    pub fn remove_package(&self, package: &str, include_persisted: bool, target_only: bool) {
        let mut table = self.lock_table();
        table.grants.retain(|(_, key), entry| {
            let target_matches = entry.target_packages.contains(package);
            let source_matches = !target_only && entry.source_packages.contains(package);
            if !target_matches && !source_matches {
                return true;
            }
            if !include_persisted && key.uri.authority.as_deref() == Some(DOWNLOADS_AUTHORITY) {
                return true;
            }
            entry.revoke_modes(ACCESS_FLAGS, true, include_persisted);
            entry.has_access()
        });
    }

    fn lock_table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().expect("URI grants table lock poisoned")
    }
}

/// A value whose drop releases its owned grants.
pub struct Owner {
    identity: Arc<()>,
    table: Weak<Mutex<Table>>,
}

impl Owner {
    fn id(&self) -> OwnerId {
        Arc::as_ptr(&self.identity) as OwnerId
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        let owner_id = self.id();
        let mut table = table.lock().expect("URI grants table lock poisoned");
        table.grants.retain(|_, entry| {
            entry.read_owners.remove(&owner_id);
            entry.write_owners.remove(&owner_id);
            entry.has_access()
        });
    }
}

type OwnerId = usize;

#[derive(Default)]
struct Table {
    grants: BTreeMap<(i32, GrantKey), GrantEntry>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GrantKey {
    uri: UriKey,
    prefix: bool,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UriKey {
    exact: String,
    scheme: Option<String>,
    authority: Option<String>,
    path_segments: Vec<String>,
}

impl UriKey {
    fn new(uri: &str) -> Self {
        let scheme = uri_scheme(uri).map(str::to_owned);
        let raw_authority = broadcast::uri_authority(uri);
        let authority = broadcast::uri_authority_decoded(uri).map(|authority| {
            if scheme.as_deref() == Some("content") {
                authority_without_user_id(&authority).to_owned()
            } else {
                authority
            }
        });
        let path_segments = broadcast::uri_path_segments(uri).unwrap_or_default();
        let exact = normalized_uri(uri, raw_authority);
        Self {
            exact,
            scheme,
            authority,
            path_segments,
        }
    }

    fn is_path_prefix_match(&self, prefix: &Self) -> bool {
        self.scheme == prefix.scheme
            && self.authority == prefix.authority
            && self.path_segments.len() >= prefix.path_segments.len()
            && self
                .path_segments
                .iter()
                .zip(&prefix.path_segments)
                .all(|(path_segment, prefix_segment)| path_segment == prefix_segment)
    }
}

#[derive(Default)]
struct GrantEntry {
    source_packages: BTreeSet<String>,
    target_packages: BTreeSet<String>,
    global_modes: i32,
    persistable_modes: i32,
    persisted_modes: i32,
    read_owners: BTreeSet<OwnerId>,
    write_owners: BTreeSet<OwnerId>,
}

impl GrantEntry {
    fn owned_modes(&self) -> i32 {
        (if self.read_owners.is_empty() {
            0
        } else {
            FLAG_GRANT_READ_URI_PERMISSION
        }) | (if self.write_owners.is_empty() {
            0
        } else {
            FLAG_GRANT_WRITE_URI_PERMISSION
        })
    }

    fn has_access(&self) -> bool {
        (self.global_modes | self.owned_modes() | self.persisted_modes) != 0
    }

    fn grants_access(&self, mode_flags: i32) -> bool {
        let requested = mode_flags & ACCESS_FLAGS;
        let strength = if self.persistable_modes & requested == requested {
            STRENGTH_PERSISTABLE
        } else if self.global_modes & requested == requested {
            STRENGTH_GLOBAL
        } else if self.owned_modes() & requested == requested {
            STRENGTH_OWNED
        } else {
            STRENGTH_NONE
        };
        let required = if mode_flags & FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0 {
            STRENGTH_PERSISTABLE
        } else {
            STRENGTH_OWNED
        };
        strength >= required
    }

    fn grant_modes(&mut self, mode_flags: i32, owner_id: Option<OwnerId>) {
        let modes = mode_flags & ACCESS_FLAGS;
        if mode_flags & FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0 {
            self.persistable_modes |= modes;
        }
        if let Some(owner_id) = owner_id {
            if modes & FLAG_GRANT_READ_URI_PERMISSION != 0 {
                self.read_owners.insert(owner_id);
            }
            if modes & FLAG_GRANT_WRITE_URI_PERMISSION != 0 {
                self.write_owners.insert(owner_id);
            }
        } else {
            self.global_modes |= modes;
        }
    }

    fn revoke_modes(&mut self, modes: i32, including_owners: bool, clear_persistable: bool) {
        let modes = modes & ACCESS_FLAGS;
        self.global_modes &= !modes;
        if clear_persistable {
            self.persistable_modes &= !modes;
            self.persisted_modes &= !modes;
        }
        if including_owners {
            if modes & FLAG_GRANT_READ_URI_PERMISSION != 0 {
                self.read_owners.clear();
            }
            if modes & FLAG_GRANT_WRITE_URI_PERMISSION != 0 {
                self.write_owners.clear();
            }
        }
    }
}

#[derive(Clone)]
struct PendingGrant {
    target_uid: i32,
    key: GrantKey,
    mode_flags: i32,
    source_packages: BTreeSet<String>,
    target_packages: BTreeSet<String>,
}

fn provider_holds_permissions<Holds>(
    provider: &ProviderFacts,
    uid: i32,
    uri: &str,
    mode_flags: i32,
    holds: &mut Holds,
) -> bool
where
    Holds: FnMut(i32, &str) -> bool,
{
    if uid == provider.uid {
        return true;
    }
    if !provider.exported {
        return false;
    }

    let needs_read = mode_flags & FLAG_GRANT_READ_URI_PERMISSION != 0;
    let needs_write = mode_flags & FLAG_GRANT_WRITE_URI_PERMISSION != 0;
    let mut read_met = !needs_read;
    let mut write_met = !needs_write;
    let mut allow_default_read = provider.read_permission.is_none();
    let mut allow_default_write = provider.write_permission.is_none();

    if !read_met
        && provider
            .read_permission
            .as_deref()
            .is_some_and(|permission| holds(uid, permission))
    {
        read_met = true;
    }
    if !write_met
        && provider
            .write_permission
            .as_deref()
            .is_some_and(|permission| holds(uid, permission))
    {
        write_met = true;
    }

    let path = broadcast::uri_path(uri);
    for path_permission in provider.path_permissions.iter().rev() {
        if !path
            .as_deref()
            .is_some_and(|path| pattern_matcher::matches(&path_permission.pattern, path))
        {
            continue;
        }
        if !read_met {
            match path_permission.read_permission.as_deref() {
                Some(permission) if holds(uid, permission) => read_met = true,
                Some(_) => allow_default_read = false,
                None => {}
            }
        }
        if !write_met {
            match path_permission.write_permission.as_deref() {
                Some(permission) if holds(uid, permission) => write_met = true,
                Some(_) => allow_default_write = false,
                None => {}
            }
        }
        if read_met && write_met {
            break;
        }
    }

    if allow_default_read {
        read_met = true;
    }
    if allow_default_write {
        write_met = true;
    }

    !provider.force_uri_permissions && read_met && write_met
}

fn uri_scheme(uri: &str) -> Option<&str> {
    uri.find(':').map(|separator| &uri[..separator])
}

fn content_authority(uri: &str) -> Option<String> {
    if uri_scheme(uri) != Some("content") {
        return None;
    }
    let authority = broadcast::uri_authority_decoded(uri)?;
    let authority = authority_without_user_id(&authority);
    (!authority.is_empty()).then(|| authority.to_owned())
}

fn authority_without_user_id(authority: &str) -> &str {
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, authority)| authority)
}

fn normalized_uri(uri: &str, raw_authority: Option<&str>) -> String {
    if uri_scheme(uri) != Some("content") {
        return uri.to_owned();
    }
    let Some(raw_authority) = raw_authority else {
        return uri.to_owned();
    };
    let Some((_, authority)) = raw_authority.rsplit_once('@') else {
        return uri.to_owned();
    };
    let start = uri.find(':').map_or(0, |separator| separator + 1);
    if !uri[start..].starts_with("//") {
        return uri.to_owned();
    }
    let authority_start = start + 2;
    let authority_end = authority_start + raw_authority.len();
    format!(
        "{}{}{}",
        &uri[..authority_start],
        authority,
        &uri[authority_end..]
    )
}

fn is_system_or_root(uid: i32) -> bool {
    uid >= 0 && permission::is_system_or_root(uid as u32)
}

fn is_settings_exception(authority: &str) -> bool {
    matches!(
        authority,
        "com.android.settings.files" | "com.android.settings.module_licenses"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern_matcher::PATTERN_PREFIX;

    const PROVIDER_UID: i32 = 20_000;
    const TARGET_UID: i32 = 30_000;
    const OTHER_UID: i32 = 40_000;
    const SYSTEM_UID: i32 = permission::SYSTEM_UID as i32;

    fn provider() -> ProviderFacts {
        ProviderFacts {
            package: "provider".into(),
            uid: PROVIDER_UID,
            authority: "authority".into(),
            exported: false,
            read_permission: None,
            write_permission: None,
            path_permissions: Vec::new(),
            grant_uri_permissions: true,
            uri_permission_patterns: Vec::new(),
            force_uri_permissions: false,
        }
    }

    fn target(uid: i32, package: &str) -> Target {
        Target {
            package: package.into(),
            uid,
        }
    }

    fn pattern(value: &str, kind: i32) -> Pattern {
        Pattern {
            pattern: value.into(),
            kind,
            parsed: Vec::new(),
        }
    }

    fn request<'a>(
        provider: &'a ProviderFacts,
        caller_uid: i32,
        target: &'a Target,
        uri: &'a str,
        mode_flags: i32,
    ) -> GrantRequest<'a> {
        GrantRequest {
            provider: Some(provider),
            caller_uid,
            target,
            uri,
            mode_flags,
        }
    }

    fn grant(
        grants: &UriGrants,
        provider: &ProviderFacts,
        caller_uid: i32,
        target: &Target,
        uri: &str,
        mode_flags: i32,
        owner: Option<&Owner>,
    ) {
        let needed = grants
            .collect(
                [request(provider, caller_uid, target, uri, mode_flags)],
                |_, _| false,
            )
            .expect("grant request accepted");
        grants
            .apply(&needed, owner)
            .expect("owner belongs to table");
    }

    #[test]
    fn check_is_grant_only_and_full_check_reads_provider_facts() {
        let grants = UriGrants::new();
        let provider = provider();
        let target = target(TARGET_UID, "target");
        let uri = "content://authority/a";

        assert!(!grants.check(PROVIDER_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
        assert!(!grants.check(SYSTEM_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
        assert!(grants.check(ROOT_UID, uri, FLAG_GRANT_WRITE_URI_PERMISSION));
        assert_eq!(
            grants.check_full(
                None,
                SYSTEM_UID,
                uri,
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, _| false
            ),
            Ok(true)
        );
        assert_eq!(
            grants.check_full(
                Some(&provider),
                PROVIDER_UID,
                uri,
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, _| false
            ),
            Ok(true)
        );
        assert!(!grants.check(PROVIDER_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));

        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            "content://0@authority/a",
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );
        assert!(grants.check(TARGET_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
        assert!(!grants.check(TARGET_UID, uri, FLAG_GRANT_WRITE_URI_PERMISSION));
    }

    #[test]
    fn check_full_validates_content_uri_and_access_modes() {
        let grants = UriGrants::new();
        assert_eq!(
            grants.check_full(
                None,
                TARGET_UID,
                "file:///tmp/a",
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, _| false
            ),
            Err(CheckError::InvalidContentUriOrMode)
        );
        assert_eq!(
            grants.check_full(
                None,
                -1,
                "content://authority/a",
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, _| false
            ),
            Err(CheckError::NegativeUid)
        );
    }

    #[test]
    fn app_id_special_cases_follow_aosp_user_handle_rules() {
        let grants = UriGrants::new();
        let provider = provider();
        let target = target(TARGET_UID, "target");
        let uri = "content://authority/a";
        let system_uid = permission::PER_USER_RANGE as i32 + SYSTEM_UID;
        let root_uid = permission::PER_USER_RANGE as i32 + ROOT_UID;

        for uid in [system_uid, root_uid] {
            assert_eq!(
                grants.check_full(None, uid, uri, FLAG_GRANT_READ_URI_PERMISSION, |_, _| false),
                Ok(true)
            );
        }

        let needed = grants
            .collect(
                [request(
                    &provider,
                    system_uid,
                    &target,
                    uri,
                    FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_PREFIX_URI_PERMISSION,
                )],
                |_, _| false,
            )
            .expect("system caller grant is ignored");
        assert!(needed.is_empty());
    }
    #[test]
    fn provider_patterns_override_the_boolean_and_reject_outside_paths() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.grant_uri_permissions = false;
        provider.uri_permission_patterns = vec![pattern("/allowed", PATTERN_PREFIX)];
        let target = target(TARGET_UID, "target");

        let needed = grants
            .collect(
                [request(
                    &provider,
                    PROVIDER_UID,
                    &target,
                    "content://authority/allowed/file",
                    FLAG_GRANT_READ_URI_PERMISSION,
                )],
                |_, _| false,
            )
            .expect("matching provider pattern permits the grant");
        assert_eq!(needed.len(), 1);

        assert!(matches!(
            grants.collect(
                [request(
                    &provider,
                    PROVIDER_UID,
                    &target,
                    "content://authority/blocked",
                    FLAG_GRANT_READ_URI_PERMISSION,
                )],
                |_, _| false
            ),
            Err(GrantError::ProviderDoesNotAllow)
        ));
    }

    #[test]
    fn provider_without_grant_permission_rejects_the_grant() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.grant_uri_permissions = false;
        let target = target(TARGET_UID, "target");
        assert!(matches!(
            grants.collect(
                [request(
                    &provider,
                    PROVIDER_UID,
                    &target,
                    "content://authority/a",
                    FLAG_GRANT_READ_URI_PERMISSION,
                )],
                |_, _| false
            ),
            Err(GrantError::ProviderDoesNotAllow)
        ));
    }

    #[test]
    fn caller_cannot_regrant_a_mode_it_does_not_hold() {
        let grants = UriGrants::new();
        let provider = provider();
        let grantee = target(TARGET_UID, "grantee");
        let next = target(OTHER_UID, "next");
        let uri = "content://authority/a";
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &grantee,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );

        assert!(matches!(
            grants.collect(
                [request(
                    &provider,
                    TARGET_UID,
                    &next,
                    uri,
                    FLAG_GRANT_WRITE_URI_PERMISSION,
                )],
                |_, _| false
            ),
            Err(GrantError::CallerDoesNotHold)
        ));
    }

    #[test]
    fn prefix_grants_match_whole_path_segments() {
        let grants = UriGrants::new();
        let provider = provider();
        let target = target(TARGET_UID, "target");
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            "content://authority/a",
            FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_PREFIX_URI_PERMISSION,
            None,
        );

        assert!(grants.check(
            TARGET_UID,
            "content://authority/a/child",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
        assert!(!grants.check(
            TARGET_UID,
            "content://authority/ab",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
        assert!(!grants.check(
            TARGET_UID,
            "content://other/a/child",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
    }

    #[test]
    fn owner_drop_releases_only_its_modes() {
        let grants = UriGrants::new();
        let provider = provider();
        let target = target(TARGET_UID, "target");
        let uri = "content://authority/a";
        let first = grants.new_owner();
        let second = grants.new_owner();
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION,
            Some(&first),
        );
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION,
            Some(&second),
        );

        drop(first);
        assert!(grants.check(TARGET_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
        drop(second);
        assert!(!grants.check(TARGET_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
    }

    #[test]
    fn persistable_offer_does_not_outlive_its_owner_without_a_take() {
        let grants = UriGrants::new();
        let provider = provider();
        let target = target(TARGET_UID, "target");
        let uri = "content://authority/a";
        let owner = grants.new_owner();
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_PERSISTABLE_URI_PERMISSION,
            Some(&owner),
        );

        assert!(grants.check(TARGET_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
        assert!(grants.check(
            TARGET_UID,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION | FLAG_GRANT_PERSISTABLE_URI_PERMISSION
        ));
        drop(owner);
        assert!(!grants.check(TARGET_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
    }

    #[test]
    fn unauthorized_revoke_removes_only_ownerless_grants_to_caller() {
        let grants = UriGrants::new();
        let provider = provider();
        let self_target = target(TARGET_UID, "caller");
        let other_target = target(OTHER_UID, "other");
        let child = "content://authority/a/child";
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &self_target,
            child,
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &other_target,
            child,
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );
        let owner = grants.new_owner();
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &self_target,
            "content://authority/owned",
            FLAG_GRANT_READ_URI_PERMISSION,
            Some(&owner),
        );

        grants.revoke(
            Some(&provider),
            TARGET_UID,
            None,
            "content://authority/a",
            FLAG_GRANT_READ_URI_PERMISSION,
            |_, _| false,
        );
        assert!(!grants.check(TARGET_UID, child, FLAG_GRANT_READ_URI_PERMISSION));
        assert!(grants.check(OTHER_UID, child, FLAG_GRANT_READ_URI_PERMISSION));

        grants.revoke(
            Some(&provider),
            TARGET_UID,
            None,
            "content://authority/owned",
            FLAG_GRANT_READ_URI_PERMISSION,
            |_, _| false,
        );
        assert!(grants.check(
            TARGET_UID,
            "content://authority/owned",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
        drop(owner);
    }

    #[test]
    fn authorized_revoke_without_target_package_also_removes_owned_grants() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.exported = true;
        let target = target(TARGET_UID, "target");
        let uri = "content://authority/a";
        let owner = grants.new_owner();
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION,
            Some(&owner),
        );

        grants.revoke(
            Some(&provider),
            OTHER_UID,
            None,
            uri,
            FLAG_GRANT_READ_URI_PERMISSION,
            |_, _| false,
        );
        assert!(!grants.check(TARGET_UID, uri, FLAG_GRANT_READ_URI_PERMISSION));
        drop(owner);
    }

    #[test]
    fn authority_grants_match_provider_aliases() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.authority = "authority;alias".into();
        let target = target(TARGET_UID, "target");
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            "content://alias/a",
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );
        assert!(grants.authority_granted(TARGET_UID, &provider));
        assert!(!grants.authority_granted(OTHER_UID, &provider));
    }

    #[test]
    fn package_removal_preserves_downloads_only_for_transient_cleanup() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.package = "source".into();
        let mut downloads = provider.clone();
        downloads.authority = "downloads".into();
        let target = target(TARGET_UID, "target");
        grant(
            &grants,
            &provider,
            PROVIDER_UID,
            &target,
            "content://authority/a",
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );
        grant(
            &grants,
            &downloads,
            PROVIDER_UID,
            &target,
            "content://downloads/a",
            FLAG_GRANT_READ_URI_PERMISSION,
            None,
        );

        grants.remove_package("source", false, false);
        assert!(!grants.check(
            TARGET_UID,
            "content://authority/a",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
        assert!(grants.check(
            TARGET_UID,
            "content://downloads/a",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
        grants.remove_package("source", true, false);
        assert!(!grants.check(
            TARGET_UID,
            "content://downloads/a",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
    }

    #[test]
    fn provider_path_permissions_override_unprotected_defaults() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.exported = true;
        provider.path_permissions.push(PathPermission {
            pattern: pattern("/private", PATTERN_PREFIX),
            read_permission: Some("example.permission.PRIVATE".into()),
            write_permission: None,
        });
        let private_uri = "content://authority/private/file";

        assert_eq!(
            grants.check_full(
                Some(&provider),
                TARGET_UID,
                private_uri,
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, _| false
            ),
            Ok(false)
        );
        assert_eq!(
            grants.check_full(
                Some(&provider),
                TARGET_UID,
                private_uri,
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, permission| permission == "example.permission.PRIVATE"
            ),
            Ok(true)
        );
        assert_eq!(
            grants.check_full(
                Some(&provider),
                TARGET_UID,
                "content://authority/public",
                FLAG_GRANT_READ_URI_PERMISSION,
                |_, _| false
            ),
            Ok(true)
        );
    }

    #[test]
    fn system_grants_only_the_two_aosp_exempt_authorities() {
        let grants = UriGrants::new();
        let mut provider = provider();
        provider.uid = SYSTEM_UID;
        provider.authority = "com.android.settings.files".into();
        let target = target(TARGET_UID, "target");
        let needed = grants
            .collect(
                [request(
                    &provider,
                    SYSTEM_UID,
                    &target,
                    "content://com.android.settings.files/a",
                    FLAG_GRANT_READ_URI_PERMISSION,
                )],
                |_, _| false,
            )
            .expect("Settings authority is exempt from the system caller skip");
        assert_eq!(needed.len(), 1);

        provider.authority = "authority".into();
        let needed = grants
            .collect(
                [request(
                    &provider,
                    SYSTEM_UID,
                    &target,
                    "content://authority/a",
                    FLAG_GRANT_READ_URI_PERMISSION,
                )],
                |_, _| false,
            )
            .expect("ordinary system grants are ignored");
        assert!(needed.is_empty());
    }

    #[test]
    fn owner_must_belong_to_the_table_it_applies_to() {
        let grants = UriGrants::new();
        let other_table = UriGrants::new();
        let provider = provider();
        let target = target(TARGET_UID, "target");
        let owner = grants.new_owner();
        let needed = grants
            .collect(
                [request(
                    &provider,
                    PROVIDER_UID,
                    &target,
                    "content://authority/a",
                    FLAG_GRANT_READ_URI_PERMISSION,
                )],
                |_, _| false,
            )
            .expect("grant request accepted");
        assert_eq!(
            other_table.apply(&needed, Some(&owner)),
            Err(ApplyError::WrongTable)
        );
        assert!(!other_table.check(
            TARGET_UID,
            "content://authority/a",
            FLAG_GRANT_READ_URI_PERMISSION
        ));
    }
}
