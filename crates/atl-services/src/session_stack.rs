// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which session a media or volume key goes to: AOSP MediaSessionStack and the parts of AudioPlayerStateMonitor it reads (frameworks/base services/core/java/com/android/server/media). Plain state; media_session.rs holds the binders.
//! One user: ATL runs user 0 only.

use std::collections::BTreeSet;

/// PlaybackState.STATE_* (PlaybackState.java).
pub const STATE_NONE: i32 = 0;
pub const STATE_PLAYING: i32 = 3;
pub const STATE_FAST_FORWARDING: i32 = 4;
pub const STATE_REWINDING: i32 = 5;
pub const STATE_BUFFERING: i32 = 6;
pub const STATE_CONNECTING: i32 = 8;
pub const STATE_SKIPPING_TO_PREVIOUS: i32 = 9;
pub const STATE_SKIPPING_TO_NEXT: i32 = 10;
pub const STATE_SKIPPING_TO_QUEUE_ITEM: i32 = 11;

/// PlaybackState.isActive (PlaybackState.java:407-420).
pub fn is_active_state(state: i32) -> bool {
    matches!(
        state,
        STATE_FAST_FORWARDING
            | STATE_REWINDING
            | STATE_SKIPPING_TO_PREVIOUS
            | STATE_SKIPPING_TO_NEXT
            | STATE_SKIPPING_TO_QUEUE_ITEM
            | STATE_BUFFERING
            | STATE_CONNECTING
            | STATE_PLAYING
    )
}

/// MediaSessionRecord.ALWAYS_PRIORITY_STATES and TRANSITION_PRIORITY_STATES: whether a change of state moves the session to the top.
pub fn raises_priority(old: i32, new: i32) -> bool {
    let always = |s| {
        matches!(
            s,
            STATE_FAST_FORWARDING
                | STATE_REWINDING
                | STATE_SKIPPING_TO_PREVIOUS
                | STATE_SKIPPING_TO_NEXT
        )
    };
    let transition = |s| matches!(s, STATE_BUFFERING | STATE_CONNECTING | STATE_PLAYING);
    always(new) || (!transition(old) && transition(new))
}

/// What the stack reads of one session.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: u64,
    pub uid: u32,
    pub active: bool,
    /// None: no PlaybackState set
    pub state: Option<i32>,
    /// setSessionPolicies' SESSION_POLICY_IGNORE_BUTTON_SESSION
    pub ignore_button_session: bool,
    /// false: remote playback with VOLUME_CONTROL_FIXED, or remote at all for [`Stack::remote`]
    pub local: bool,
    pub handles_volume: bool,
}

impl Entry {
    fn playback_is(&self, active: bool) -> bool {
        self.state.is_some_and(|s| is_active_state(s) == active)
    }
}

/// AudioPlayerStateMonitor: the uids with a started player, and every uid that played, the latest first.
#[derive(Debug, Default)]
pub struct Playback {
    active: BTreeSet<u32>,
    players: BTreeSet<i32>,
    sorted: Vec<u32>,
}

impl Playback {
    /// `started` is every started player as (piid, uid).
    pub fn update(&mut self, started: &[(i32, u32)]) {
        self.active = started.iter().map(|&(_, uid)| uid).collect();
        for &(piid, uid) in started {
            if !self.players.contains(&piid) {
                self.sorted.retain(|&u| u != uid);
                self.sorted.insert(0, uid);
            }
        }
        self.players = started.iter().map(|&(piid, _)| piid).collect();
        // the uid playing now comes before one that stopped
        if let Some(i) = self.sorted.iter().position(|u| self.active.contains(u)) {
            self.sorted[..=i].rotate_right(1);
        }
    }

    pub fn is_active(&self, uid: u32) -> bool {
        self.active.contains(&uid)
    }

    pub fn any_active(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn played_last(&self, uid: u32) -> bool {
        self.sorted.first() == Some(&uid)
    }

    /// cleanUpAudioPlaybackUids: the stopped uids older than the media button session's.
    fn clean_up(&mut self, button_uid: u32) {
        if let Some(i) = self.sorted.iter().position(|&u| u == button_uid) {
            let older = self.sorted.split_off(i + 1);
            self.sorted
                .extend(older.into_iter().filter(|u| self.active.contains(u)));
        }
    }
}

/// MediaSessionStack: the sessions, top first, and the media button session.
#[derive(Debug, Default)]
pub struct Stack {
    entries: Vec<Entry>,
    button: Option<u64>,
    pub playback: Playback,
}

impl Stack {
    pub fn add(&mut self, entry: Entry) {
        self.entries.push(entry);
        self.update_button();
    }

    /// Destroy and owner death. A removed media button session leaves none: another session of the app may not handle keys.
    pub fn remove(&mut self, id: u64) {
        self.entries.retain(|e| e.id != id);
        if self.button == Some(id) {
            self.button = None;
        }
    }

    pub fn entry_mut(&mut self, id: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.id == id)
    }

    pub fn button(&self) -> Option<u64> {
        self.button
    }

    /// onPlaybackStateChanged.
    pub fn playback_changed(&mut self, id: u64, to_top: bool) {
        let Some(i) = self.entries.iter().position(|e| e.id == id) else {
            return;
        };
        let uid = self.entries[i].uid;
        if to_top {
            self.entries[..=i].rotate_right(1);
        }
        let button_uid = self
            .entries
            .iter()
            .find(|e| Some(e.id) == self.button)
            .map(|e| e.uid);
        if button_uid == Some(uid)
            && let Some(found) = self.find_button(uid)
            && !found.ignore_button_session
        {
            self.button = Some(found.id);
        }
    }

    /// updateMediaButtonSessionIfNeeded: the session of the uid that played last and has one.
    pub fn update_button(&mut self) {
        for uid in self.playback.sorted.clone() {
            let Some(found) = self.find_button(uid) else {
                continue;
            };
            if found.ignore_button_session {
                continue;
            }
            self.button = Some(found.id);
            self.playback.clean_up(uid);
            return;
        }
    }

    /// updateMediaButtonSessionBySessionPolicyChange.
    pub fn policy_changed(&mut self, id: u64) {
        if self.entry_mut(id).is_some_and(|e| e.ignore_button_session) {
            if self.button == Some(id) {
                self.button = None;
            }
        } else {
            self.update_button();
        }
    }

    /// findMediaButtonSession: the uid's first session whose state matches its audio, else its top one.
    fn find_button(&self, uid: u32) -> Option<&Entry> {
        let playing = self.playback.is_active(uid);
        let mut of_uid = self.entries.iter().filter(|e| e.uid == uid);
        of_uid
            .clone()
            .find(|e| e.playback_is(playing))
            .or_else(|| of_uid.next())
    }

    /// getPriorityList: active sessions, those playing first; with `all`, the inactive ones at the end.
    pub fn priority(&self, all: bool) -> Vec<u64> {
        let active = self.entries.iter().filter(|e| e.active);
        let mut ids: Vec<u64> = active
            .clone()
            .filter(|e| e.playback_is(true))
            .chain(active.filter(|e| !e.playback_is(true)))
            .map(|e| e.id)
            .collect();
        if all {
            ids.extend(self.entries.iter().filter(|e| !e.active).map(|e| e.id));
        }
        ids
    }

    fn first_active(&self, f: impl Fn(&Entry) -> bool) -> Option<u64> {
        self.priority(false)
            .into_iter()
            .find(|&id| self.entries.iter().any(|e| e.id == id && f(e)))
    }

    /// getDefaultVolumeSession.
    pub fn volume_session(&self) -> Option<u64> {
        self.first_active(|e| e.playback_is(true) && e.handles_volume)
    }

    /// getDefaultRemoteSession.
    pub fn remote(&self) -> Option<u64> {
        self.first_active(|e| !e.local)
    }
}

/// The voice keys (HEADSETHOOK, PLAY_PAUSE) as MediaSessionService.KeyEventHandler treats them with no custom dispatcher: the first down is held, the release sends down and up, a long press sends nothing (there is no assistant to start).
#[derive(Debug, Default)]
pub struct VoiceKey {
    /// (key code, down time) of the held press
    held: Option<(i32, i64)>,
}

/// What to send for one voice key event.
#[derive(Debug, PartialEq, Eq)]
pub enum Send {
    Nothing,
    /// the event is not part of a held press
    Event,
    DownAndUp,
}

impl VoiceKey {
    pub fn event(
        &mut self,
        code: i32,
        down_time: i64,
        down: bool,
        repeat: i32,
        long: bool,
    ) -> Send {
        if down && repeat == 0 {
            self.held = Some((code, down_time));
            return Send::Nothing;
        }
        if self.held != Some((code, down_time)) {
            return Send::Event;
        }
        if down {
            if long || repeat > 1 {
                self.held = None;
            }
            return Send::Nothing;
        }
        self.held = None;
        Send::DownAndUp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: u64, uid: u32) -> Entry {
        Entry {
            id,
            uid,
            active: true,
            state: Some(STATE_NONE),
            ignore_button_session: false,
            local: true,
            handles_volume: true,
        }
    }

    fn set_state(stack: &mut Stack, id: u64, state: i32) {
        let entry = stack.entry_mut(id).expect("added");
        let old = entry.state.unwrap_or(STATE_NONE);
        entry.state = Some(state);
        stack.playback_changed(id, raises_priority(old, state));
    }

    #[test]
    fn media_key_follows_the_app_that_played_last() {
        let mut stack = Stack::default();
        stack.add(session(1, 10001));
        stack.add(session(2, 10002));
        // no app has played: no media button session
        assert_eq!(stack.button(), None);
        stack.playback.update(&[(7, 10001)]);
        stack.update_button();
        assert_eq!(stack.button(), Some(1));
        stack.playback.update(&[(7, 10001), (8, 10002)]);
        stack.update_button();
        assert_eq!(stack.button(), Some(2));
        // the second stops: the first still plays and takes the keys back
        stack.playback.update(&[(7, 10001)]);
        stack.update_button();
        assert_eq!(stack.button(), Some(1));
    }

    #[test]
    fn media_key_picks_the_apps_session_that_matches_its_audio() {
        let mut stack = Stack::default();
        stack.add(session(1, 10001));
        stack.add(session(2, 10001));
        stack.playback.update(&[(7, 10001)]);
        stack.update_button();
        assert_eq!(stack.button(), Some(1));
        set_state(&mut stack, 2, STATE_PLAYING);
        assert_eq!(stack.button(), Some(2));
    }

    #[test]
    fn owner_death_leaves_no_media_button_session() {
        let mut stack = Stack::default();
        stack.add(session(1, 10001));
        stack.add(session(2, 10001));
        stack.playback.update(&[(7, 10001)]);
        stack.update_button();
        stack.remove(1);
        assert_eq!(stack.button(), None);
        assert_eq!(stack.priority(true), [2]);
    }

    #[test]
    fn playing_sessions_come_first_and_inactive_ones_last() {
        let mut stack = Stack::default();
        stack.add(Entry {
            active: false,
            ..session(1, 10001)
        });
        stack.add(session(2, 10002));
        stack.add(session(3, 10003));
        set_state(&mut stack, 3, STATE_PLAYING);
        assert_eq!(stack.priority(false), [3, 2]);
        assert_eq!(stack.priority(true), [3, 2, 1]);
        assert_eq!(stack.volume_session(), Some(3));
    }

    #[test]
    fn play_pause_is_sent_on_release() {
        let mut key = VoiceKey::default();
        assert_eq!(key.event(85, 100, true, 0, false), Send::Nothing);
        assert_eq!(key.event(85, 100, false, 0, false), Send::DownAndUp);
        // a long press sends nothing, its release goes through alone
        assert_eq!(key.event(85, 200, true, 0, false), Send::Nothing);
        assert_eq!(key.event(85, 200, true, 1, true), Send::Nothing);
        assert_eq!(key.event(85, 200, false, 0, false), Send::Event);
    }
}
