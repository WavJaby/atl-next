// SPDX-License-Identifier: AGPL-3.0-or-later
//! The notification channels apps create, as NotificationManagerService keeps them for an app caller: PreferencesHelper.createNotificationChannel (:1076-1225, fromTargetApp, no DND access),
//! getConversationNotificationChannel (no conversation id) and getNotificationChannels (:1490-1515). Per (uid, package), in the ArrayMap order getNotificationChannels lists them: by the id's Java hashCode,
//! equal hashes in insertion order. Nothing is displayed (D4: toasts only); the store answers what an app reads back.
//! Channel groups: PreferencesHelper.createNotificationChannelGroup (:1019), getNotificationChannelGroup(WithChannels) (:1677-1700), getNotificationChannelGroups (:1702) with NotificationChannelGroupsHelper
//! (forAllGroups), getNotificationChannelGroupsWithoutChannels (:1764) and deleteNotificationChannelGroup (:1716); a channel naming a group needs that group (createNotificationChannel :1093).
//! Not modelled: channel deletion by id and user edits (userLockedFields stay 0), the foreground-service / user-initiated-job refusal and the posted-notification cancel of a group delete, pre-O apps' default
//! `miscellaneous` channel, notification classification's SYSTEM_RESERVED_IDS, delegates, persistence across atld runs (AOSP keeps the policy file).

use std::collections::HashMap;

use atl_parcelables::android::app::{NotificationChannel, NotificationChannelGroup};
use binder::{ExceptionCode, Status};

/// NotificationChannel.DEFAULT_CHANNEL_ID (:82): reserved for pre-O apps' default channel.
const DEFAULT_CHANNEL_ID: &str = "miscellaneous";
/// NotificationManager.IMPORTANCE_NONE / IMPORTANCE_MAX / IMPORTANCE_UNSPECIFIED (:593, :626, :588).
const IMPORTANCE_NONE: i32 = 0;
const IMPORTANCE_MAX: i32 = 5;
const IMPORTANCE_UNSPECIFIED: i32 = -1000;
/// NotificationManager.VISIBILITY_NO_OVERRIDE (:580): PackagePreferences.visibility's default (PreferencesHelper DEFAULT_VISIBILITY :179), which a new app channel takes.
const VISIBILITY_NO_OVERRIDE: i32 = -1000;
/// NotificationChannel.DEFAULT_ALLOW_BUBBLE (:280).
const DEFAULT_ALLOW_BUBBLE: i32 = -1;
/// PreferencesHelper.NOTIFICATION_CHANNEL_COUNT_LIMIT (:138).
const COUNT_LIMIT: usize = 5000;
/// PreferencesHelper.NOTIFICATION_CHANNEL_GROUP_COUNT_LIMIT (:140).
const GROUP_COUNT_LIMIT: usize = 6000;

/// Why a channel was not created: the exception AOSP throws, with its message; where AOSP gives none, one naming the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelError {
    /// Objects.requireNonNull(channel.getId())
    NoId,
    /// Preconditions.checkArgument(!TextUtils.isEmpty(channel.getName()))
    NoName,
    Importance,
    UnknownGroup,
    /// Objects.requireNonNull(group.getId())
    NoGroupId,
    /// `group.getName() can't be empty`
    NoGroupName,
    GroupLimit,
    ReservedId,
    NoParent,
    Limit,
}

impl ChannelError {
    /// The Java exception: NullPointerException, IllegalArgumentException or IllegalStateException, with AOSP's message (none where Preconditions gives none).
    pub fn status(self) -> Status {
        let (code, msg) = match self {
            ChannelError::NoId => (ExceptionCode::NULL_POINTER, "channel.getId() is null"),
            ChannelError::NoName => (
                ExceptionCode::ILLEGAL_ARGUMENT,
                "channel.getName() can't be empty",
            ),
            ChannelError::Importance => {
                (ExceptionCode::ILLEGAL_ARGUMENT, "Invalid importance level")
            }
            ChannelError::UnknownGroup => (
                ExceptionCode::ILLEGAL_ARGUMENT,
                "NotificationChannelGroup doesn't exist",
            ),
            ChannelError::NoGroupId => (ExceptionCode::NULL_POINTER, "group.getId() is null"),
            ChannelError::NoGroupName => (
                ExceptionCode::ILLEGAL_ARGUMENT,
                "group.getName() can't be empty",
            ),
            ChannelError::GroupLimit => (
                ExceptionCode::ILLEGAL_STATE,
                "Limit exceed; cannot create more groups",
            ),
            ChannelError::ReservedId => (ExceptionCode::ILLEGAL_ARGUMENT, "Reserved id"),
            ChannelError::NoParent => (
                ExceptionCode::ILLEGAL_ARGUMENT,
                "Tried to create a conversation channel without a preexisting parent",
            ),
            ChannelError::Limit => (
                ExceptionCode::ILLEGAL_STATE,
                "Limit exceed; cannot create more channels",
            ),
        };
        // each refusal is one atld line / count, so a log says which field
        atl_diag::refused("INotificationManager", msg);
        Status::new_exception_str(code, Some(msg))
    }
}

/// Java's String.hashCode over UTF-16 units: ArrayMap's key order.
fn java_hash(s: &str) -> i32 {
    s.encode_utf16()
        .fold(0i32, |h, u| h.wrapping_mul(31).wrapping_add(i32::from(u)))
}

/// One app's PackagePreferences: its channels and groups, each in ArrayMap order (the id's Java hashCode, equal hashes in insertion order).
#[derive(Default)]
struct AppPrefs {
    channels: Vec<NotificationChannel>,
    groups: Vec<NotificationChannelGroup>,
}

/// Every app's channels and groups, keyed by (uid, package).
#[derive(Default)]
pub struct Channels {
    by_app: HashMap<(u32, String), AppPrefs>,
}

impl Channels {
    /// createNotificationChannel with fromTargetApp: a new id is stored with the fields an app may not set reset; a known id takes the app's name, description, blockability, a first group,
    /// an importance downgrade and a first original importance.
    pub fn create(
        &mut self,
        uid: u32,
        pkg: &str,
        mut channel: NotificationChannel,
    ) -> Result<(), ChannelError> {
        let id = channel.id.clone().ok_or(ChannelError::NoId)?;
        if channel.name.as_deref().is_none_or(str::is_empty) {
            return Err(ChannelError::NoName);
        }
        if !(IMPORTANCE_NONE..=IMPORTANCE_MAX).contains(&channel.importance) {
            return Err(ChannelError::Importance);
        }
        let prefs = self.by_app.entry((uid, pkg.to_owned())).or_default();
        if let Some(group) = &channel.group
            && !prefs.groups.iter().any(|g| g.id.as_ref() == Some(group))
        {
            return Err(ChannelError::UnknownGroup);
        }
        if id == DEFAULT_CHANNEL_ID {
            return Err(ChannelError::ReservedId);
        }
        let list = &mut prefs.channels;
        if let Some(existing) = list
            .iter_mut()
            .find(|c| c.id.as_deref() == Some(id.as_str()))
        {
            if existing.deleted {
                existing.deleted = false;
                existing.deleted_time = -1;
            }
            existing.name = channel.name;
            existing.desc = channel.desc;
            existing.blockable_system = channel.blockable_system;
            if existing.group.is_none() {
                existing.group = channel.group;
            }
            if existing.user_locked_fields == 0 && channel.importance < existing.importance {
                existing.importance = channel.importance;
            }
            if existing.original_importance == IMPORTANCE_UNSPECIFIED {
                existing.original_importance = channel.importance;
            }
            return Ok(());
        }
        if list.len() >= COUNT_LIMIT {
            return Err(ChannelError::Limit);
        }
        // r.priority is PRIORITY_DEFAULT, not PRIORITY_MAX, so no DND bypass
        channel.bypass_dnd = false;
        channel.lockscreen_visibility = VISIBILITY_NO_OVERRIDE;
        channel.allow_bubbles = DEFAULT_ALLOW_BUBBLE;
        channel.important_convo = false;
        channel.user_locked_fields = 0;
        channel.importance_locked_default_app = false;
        channel.original_importance = channel.importance;
        if let Some(parent) = &channel.parent_id
            && !list.iter().any(|c| c.id.as_ref() == Some(parent))
        {
            return Err(ChannelError::NoParent);
        }
        let hash = java_hash(&id);
        let at = list.partition_point(|c| c.id.as_deref().map_or(0, java_hash) <= hash);
        list.insert(at, channel);
        Ok(())
    }

    /// getConversationNotificationChannel without a conversation: the channel `id` (null = DEFAULT_CHANNEL_ID, never created here), or None.
    pub fn get(&self, uid: u32, pkg: &str, id: Option<&str>) -> Option<NotificationChannel> {
        let id = id.unwrap_or(DEFAULT_CHANNEL_ID);
        self.by_app
            .get(&(uid, pkg.to_owned()))?
            .channels
            .iter()
            .find(|c| c.id.as_deref() == Some(id) && !c.deleted)
            .cloned()
    }

    /// getNotificationChannels without deleted ones, in ArrayMap order.
    pub fn list(&self, uid: u32, pkg: &str) -> Vec<NotificationChannel> {
        self.by_app
            .get(&(uid, pkg.to_owned()))
            .map(|a| a.channels.iter().filter(|c| !c.deleted).cloned().collect())
            .unwrap_or_default()
    }

    /// createNotificationChannelGroup with fromTargetApp: the app cannot block a group or lock its fields; a known group keeps its blocked state, locked fields and channels list.
    pub fn create_group(
        &mut self,
        uid: u32,
        pkg: &str,
        mut group: NotificationChannelGroup,
    ) -> Result<(), ChannelError> {
        let id = group.id.clone().ok_or(ChannelError::NoGroupId)?;
        if group.name.as_deref().is_none_or(str::is_empty) {
            return Err(ChannelError::NoGroupName);
        }
        let groups = &mut self.by_app.entry((uid, pkg.to_owned())).or_default().groups;
        if groups.len() >= GROUP_COUNT_LIMIT {
            return Err(ChannelError::GroupLimit);
        }
        group.blocked = false;
        if let Some(old) = groups
            .iter_mut()
            .find(|g| g.id.as_deref() == Some(id.as_str()))
        {
            group.channels = old.channels.clone();
            group.blocked = old.blocked;
            group.user_locked_fields = old.user_locked_fields;
            *old = group;
        } else {
            let hash = java_hash(&id);
            let at = groups.partition_point(|g| g.id.as_deref().map_or(0, java_hash) <= hash);
            groups.insert(at, group);
        }
        Ok(())
    }

    /// getNotificationChannelGroupWithChannels without deleted channels: a copy of group `id` holding the live channels that name it, or None.
    pub fn group(&self, uid: u32, pkg: &str, id: Option<&str>) -> Option<NotificationChannelGroup> {
        let prefs = self.by_app.get(&(uid, pkg.to_owned()))?;
        let group = prefs
            .groups
            .iter()
            .find(|g| id.is_some() && g.id.as_deref() == id)?;
        Some(with_channels(group, &prefs.channels))
    }

    /// getNotificationChannelGroups with forAllGroups: every group in ArrayMap order, one with live channels carrying them, an empty one as stored.
    pub fn groups(&self, uid: u32, pkg: &str) -> Vec<NotificationChannelGroup> {
        let Some(prefs) = self.by_app.get(&(uid, pkg.to_owned())) else {
            return Vec::new();
        };
        prefs
            .groups
            .iter()
            .map(|g| {
                let full = with_channels(g, &prefs.channels);
                if full.channels.is_empty() {
                    g.clone()
                } else {
                    full
                }
            })
            .collect()
    }

    /// getNotificationChannelGroupsWithoutChannels: the stored groups.
    pub fn groups_without_channels(&self, uid: u32, pkg: &str) -> Vec<NotificationChannelGroup> {
        self.by_app
            .get(&(uid, pkg.to_owned()))
            .map(|a| a.groups.clone())
            .unwrap_or_default()
    }

    /// deleteNotificationChannelGroup: the group goes and every channel naming it is marked deleted at `now_ms`.
    pub fn delete_group(&mut self, uid: u32, pkg: &str, id: &str, now_ms: i64) {
        let Some(prefs) = self.by_app.get_mut(&(uid, pkg.to_owned())) else {
            return;
        };
        if id.is_empty() {
            return;
        }
        prefs.groups.retain(|g| g.id.as_deref() != Some(id));
        for c in prefs
            .channels
            .iter_mut()
            .filter(|c| c.group.as_deref() == Some(id) && !c.deleted)
        {
            c.deleted = true;
            c.deleted_time = now_ms;
        }
    }
}

/// NotificationChannelGroupsHelper.getGroupWithChannels: `group` with the live channels of `all` that name it.
fn with_channels(
    group: &NotificationChannelGroup,
    all: &[NotificationChannel],
) -> NotificationChannelGroup {
    let mut out = group.clone();
    out.channels = all
        .iter()
        .filter(|c| !c.deleted && c.group.is_some() && c.group == group.id)
        .cloned()
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const UID: u32 = 10_000;
    const PKG: &str = "com.example.app";

    fn channel(id: &str, importance: i32) -> NotificationChannel {
        NotificationChannel {
            id: Some(id.to_owned()),
            name: Some(format!("name {id}")),
            importance,
            ..Default::default()
        }
    }

    #[test]
    fn new_channel_resets_app_fields() {
        let mut ch = Channels::default();
        let mut c = channel("a", 3);
        c.bypass_dnd = true;
        c.lockscreen_visibility = 1;
        c.user_locked_fields = 4;
        ch.create(UID, PKG, c).expect("create");
        let got = ch.get(UID, PKG, Some("a")).expect("stored");
        // PreferencesHelper.createNotificationChannel's new-channel branch
        assert_eq!(
            (
                got.bypass_dnd,
                got.lockscreen_visibility,
                got.user_locked_fields
            ),
            (false, VISIBILITY_NO_OVERRIDE, 0)
        );
        assert_eq!(
            (got.allow_bubbles, got.original_importance),
            (DEFAULT_ALLOW_BUBBLE, 3)
        );
        assert!(ch.get(UID, "other", Some("a")).is_none());
    }

    #[test]
    fn existing_channel_only_downgrades() {
        let mut ch = Channels::default();
        ch.create(UID, PKG, channel("a", 3)).expect("create");
        ch.create(UID, PKG, channel("a", 4)).expect("raise");
        assert_eq!(ch.get(UID, PKG, Some("a")).map(|c| c.importance), Some(3));
        ch.create(UID, PKG, channel("a", 2)).expect("lower");
        assert_eq!(ch.get(UID, PKG, Some("a")).map(|c| c.importance), Some(2));
        assert_eq!(ch.list(UID, PKG).len(), 1);
    }

    #[test]
    fn refusals() {
        let mut ch = Channels::default();
        let mut no_name = channel("a", 3);
        no_name.name = Some(String::new());
        assert_eq!(ch.create(UID, PKG, no_name), Err(ChannelError::NoName));
        assert_eq!(
            ch.create(UID, PKG, channel("a", 6)),
            Err(ChannelError::Importance)
        );
        assert_eq!(
            ch.create(UID, PKG, channel(DEFAULT_CHANNEL_ID, 3)),
            Err(ChannelError::ReservedId)
        );
        let mut child = channel("c", 3);
        child.parent_id = Some("p".to_owned());
        assert_eq!(ch.create(UID, PKG, child), Err(ChannelError::NoParent));
        assert!(ch.list(UID, PKG).is_empty());
    }

    fn group(id: &str) -> NotificationChannelGroup {
        NotificationChannelGroup {
            id: Some(id.to_owned()),
            name: Some(format!("group {id}")),
            ..Default::default()
        }
    }

    #[test]
    fn every_refusal_names_its_field() {
        for (error, field) in [
            (ChannelError::NoId, "channel.getId()"),
            (ChannelError::NoName, "channel.getName()"),
            (ChannelError::NoGroupId, "group.getId()"),
        ] {
            let status = error.status();
            let message = status.get_description();
            assert!(message.contains(field), "{error:?}: {message}");
        }
    }

    #[test]
    fn channel_needs_its_group() {
        let mut ch = Channels::default();
        let mut c = channel("a", 3);
        c.group = Some("g".to_owned());
        assert_eq!(
            ch.create(UID, PKG, c.clone()),
            Err(ChannelError::UnknownGroup)
        );
        ch.create_group(UID, PKG, group("g")).expect("group");
        ch.create(UID, PKG, c).expect("channel in a known group");
        assert_eq!(ch.list(UID, PKG).len(), 1);
    }

    #[test]
    fn group_create_refusals_and_app_fields() {
        let mut ch = Channels::default();
        let mut nameless = group("g");
        nameless.name = Some(String::new());
        assert_eq!(
            ch.create_group(UID, PKG, nameless),
            Err(ChannelError::NoGroupName)
        );
        assert_eq!(
            ch.create_group(UID, PKG, NotificationChannelGroup::default()),
            Err(ChannelError::NoGroupId)
        );
        // fromTargetApp: blocked is reset; a new group keeps the locked fields it came with, a known one the stored group's
        let mut g = group("g");
        g.blocked = true;
        g.user_locked_fields = 1;
        ch.create_group(UID, PKG, g.clone()).expect("create");
        let got = ch.group(UID, PKG, Some("g")).expect("stored");
        assert_eq!((got.blocked, got.user_locked_fields), (false, 1));
        g.user_locked_fields = 0;
        ch.create_group(UID, PKG, g).expect("update");
        let got = ch.group(UID, PKG, Some("g")).expect("stored");
        assert_eq!(got.user_locked_fields, 1);
    }

    #[test]
    fn group_lists_its_live_channels() {
        let mut ch = Channels::default();
        ch.create_group(UID, PKG, group("g")).expect("g");
        ch.create_group(UID, PKG, group("empty")).expect("empty");
        let mut c = channel("a", 3);
        c.group = Some("g".to_owned());
        ch.create(UID, PKG, c).expect("a");
        ch.create(UID, PKG, channel("loose", 3)).expect("loose");
        let got = ch.group(UID, PKG, Some("g")).expect("g");
        assert_eq!(got.channels.len(), 1);
        assert!(ch.group(UID, PKG, Some("nope")).is_none());
        assert!(ch.group(UID, PKG, None).is_none());
        // forAllGroups: both groups, the channel-less one as stored, no ungrouped channel
        let all = ch.groups(UID, PKG);
        let counts: Vec<_> = all.iter().map(|g| g.channels.len()).collect();
        assert_eq!(all.len(), 2);
        assert_eq!(counts.iter().sum::<usize>(), 1);
        assert_eq!(ch.groups_without_channels(UID, PKG).len(), 2);
    }

    #[test]
    fn deleting_a_group_deletes_its_channels() {
        let mut ch = Channels::default();
        ch.create_group(UID, PKG, group("g")).expect("g");
        let mut c = channel("a", 3);
        c.group = Some("g".to_owned());
        ch.create(UID, PKG, c.clone()).expect("a");
        ch.create(UID, PKG, channel("loose", 3)).expect("loose");
        ch.delete_group(UID, PKG, "g", 1234);
        assert!(ch.group(UID, PKG, Some("g")).is_none());
        assert!(ch.get(UID, PKG, Some("a")).is_none());
        assert!(ch.get(UID, PKG, Some("loose")).is_some());
        // a deleted channel is undeleted when an app creates it again, but its group must exist
        assert_eq!(
            ch.create(UID, PKG, c.clone()),
            Err(ChannelError::UnknownGroup)
        );
        ch.create_group(UID, PKG, group("g")).expect("g again");
        ch.create(UID, PKG, c).expect("undelete");
        let back = ch.get(UID, PKG, Some("a")).expect("undeleted");
        assert_eq!((back.deleted, back.deleted_time), (false, -1));
    }

    #[test]
    fn listed_in_array_map_order() {
        // Java "b".hashCode() = 98 > "a".hashCode() = 97: ArrayMap lists a first whatever the creation order
        let mut ch = Channels::default();
        ch.create(UID, PKG, channel("b", 3)).expect("b");
        ch.create(UID, PKG, channel("a", 3)).expect("a");
        let ids: Vec<_> = ch.list(UID, PKG).into_iter().filter_map(|c| c.id).collect();
        assert_eq!(ids, ["a", "b"]);
    }
}
