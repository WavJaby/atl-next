// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `media_session` service: AOSP MediaSessionService and MediaSessionRecord (frameworks/base services/core/java/com/android/server/media). Which session a key goes to is session_stack.rs.
//! One lock for the stack and the listeners, one per session record; the order is service then record. Every callback is oneway and is sent under the lock of the state it reports, so a receiver sees changes in order.
//! Not modelled: restarting an app's media button receiver once its session is gone (only its package name is remembered), voice input on a held play key, foreground-service and temporary-allowlist bookkeeping, grants of the art URIs in metadata.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use atl_aidl::aidl::android::media::IRemoteSessionCallback::IRemoteSessionCallback;
use atl_aidl::aidl::android::media::session::{
    IActiveSessionsListener::IActiveSessionsListener,
    IOnMediaKeyEventDispatchedListener::IOnMediaKeyEventDispatchedListener,
    IOnMediaKeyEventSessionChangedListener::IOnMediaKeyEventSessionChangedListener,
    IOnMediaKeyListener::IOnMediaKeyListener,
    IOnVolumeKeyLongPressListener::IOnVolumeKeyLongPressListener,
    ISession::{BnSession, ISession},
    ISession2TokensListener::ISession2TokensListener,
    ISessionCallback::ISessionCallback,
    ISessionController::{BnSessionController, ISessionController},
    ISessionControllerCallback::ISessionControllerCallback,
    ISessionManager::{BnSessionManager, ISessionManager},
};
use atl_parcelables::android::app::PendingIntent;
use atl_parcelables::android::content::pm::ParceledListSlice;
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::android::media::session::{
    MediaController_PlaybackInfo, MediaSession_QueueItem, MediaSession_Token, PlaybackState,
};
use atl_parcelables::android::media::{AudioAttributes, MediaMetadata, Rating};
use atl_parcelables::android::net::Uri;
use atl_parcelables::android::os::{Bundle, ResultReceiver};
use atl_parcelables::android::view::KeyEvent;
use atl_parcelables::java::lang::CharSequence;
use binder::binder_impl::{
    Binder, BorrowedParcel, FIRST_CALL_TRANSACTION, InterfaceClass, Remotable, TransactionCode,
};
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status,
    StatusCode, Strong, ThreadState,
};

use crate::audio::VolumeControl;
use crate::packages::{PackageTable, Permissions};
use crate::session_stack::{self, Entry, Send as Key, Stack, VoiceKey};

const INTERFACE: &str = "ISessionManager";
const MEDIA_CONTENT_CONTROL: &str = "android.permission.MEDIA_CONTENT_CONTROL";
const STATUS_BAR_SERVICE: &str = "android.permission.STATUS_BAR_SERVICE";
const INTERACT_ACROSS_USERS_FULL: &str = "android.permission.INTERACT_ACROSS_USERS_FULL";
const MODIFY_PHONE_STATE: &str = "android.permission.MODIFY_PHONE_STATE";
const SYSTEM_UID: u32 = 1000;
const PER_USER_RANGE: u32 = 100_000;
/// MediaSessionService.SESSION_CREATION_LIMIT_PER_UID.
const SESSION_LIMIT: usize = 100;
/// MediaSessionRecord.OPTIMISTIC_VOLUME_TIMEOUT.
const OPTIMISTIC_VOLUME: Duration = Duration::from_millis(1000);
const FLAG_EXCLUSIVE_GLOBAL_PRIORITY: i32 = 1 << 16;
const POLICY_IGNORE_BUTTON_RECEIVER: i32 = 1 << 0;
const POLICY_IGNORE_BUTTON_SESSION: i32 = 1 << 1;
const PLAYBACK_LOCAL: i32 = 1;
const PLAYBACK_REMOTE: i32 = 2;
/// VolumeProvider.VOLUME_CONTROL_*.
const CONTROL_FIXED: i32 = 0;
const CONTROL_ABSOLUTE: i32 = 2;
const USAGE_MEDIA: i32 = 1;
const STREAM_MUSIC: i32 = 3;
const STREAM_NOTIFICATION: i32 = 5;
const USE_DEFAULT_STREAM_TYPE: i32 = i32::MIN;
const KEYCODE_VOLUME_UP: i32 = 24;
const KEYCODE_VOLUME_DOWN: i32 = 25;
const KEYCODE_HEADSETHOOK: i32 = 79;
const KEYCODE_MEDIA_PLAY_PAUSE: i32 = 85;
const KEYCODE_VOLUME_MUTE: i32 = 164;
const ACTION_DOWN: i32 = 0;
const ACTION_UP: i32 = 1;
const FLAG_CANCELED: i32 = 0x20;
const FLAG_LONG_PRESS: i32 = 0x80;
const ADJUST_TOGGLE_MUTE: i32 = 101;
const ADJUST_MUTE: i32 = -100;
const ADJUST_UNMUTE: i32 = 100;
const VOLUME_FLAG_SHOW_UI: i32 = 1;
const VOLUME_FLAG_PLAY_SOUND: i32 = 4;
const VOLUME_FLAG_VIBRATE: i32 = 16;
const VOLUME_FLAG_FROM_KEY: i32 = 4096;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // a poisoned lock still holds plain records
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn security(why: impl Into<String>) -> Status {
    Status::new_exception_str(ExceptionCode::SECURITY, Some(why.into()))
}

fn illegal(why: impl Into<String>) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_ARGUMENT, Some(why.into()))
}

fn null(what: &str) -> Status {
    Status::new_exception_str(ExceptionCode::NULL_POINTER, Some(format!("null {what}")))
}

/// A oneway callback: counted as sent, or refused when the receiver is gone.
fn sent(interface: &str, method: &str, result: binder::Result<()>) {
    match result {
        Ok(()) => atl_diag::sent(interface, method),
        Err(_) => atl_diag::refused(interface, method),
    };
}

/// A death link that unlinks when dropped (DeathRecipient's own drop does not).
struct Link {
    binder: SpIBinder,
    recipient: DeathRecipient,
}

impl Drop for Link {
    fn drop(&mut self) {
        // a dead binder refuses the unlink: nothing is left to undo
        let _ = self.binder.unlink_to_death(&mut self.recipient);
    }
}

fn link(
    mut binder: SpIBinder,
    died: impl Fn() + std::marker::Send + Sync + 'static,
) -> Option<Link> {
    let mut recipient = DeathRecipient::new(died);
    binder.link_to_death(&mut recipient).ok()?;
    Some(Link { binder, recipient })
}

/// One registered listener binder, its death link, and what the service keeps with it.
struct Listener<I: binder::FromIBinder + ?Sized, D> {
    target: Strong<I>,
    data: D,
    _link: Link,
}

type Listeners<I, D> = Vec<Listener<I, D>>;

fn find<I: binder::FromIBinder + ?Sized, D>(
    all: &Listeners<I, D>,
    one: &Strong<I>,
) -> Option<usize> {
    all.iter()
        .position(|l| l.target.as_binder() == one.as_binder())
}

struct SessionsData {
    /// the listener's notification-listener package, checked again when permissions change
    uid: u32,
}

#[derive(Default)]
struct State {
    stack: Stack,
    records: Vec<Arc<Record>>,
    sessions: Listeners<dyn IActiveSessionsListener, SessionsData>,
    dispatched: Listeners<dyn IOnMediaKeyEventDispatchedListener, ()>,
    changed: Listeners<dyn IOnMediaKeyEventSessionChangedListener, ()>,
    voice: VoiceKey,
    /// the package of the last media button session that had a receiver
    last_receiver: Option<String>,
}

impl State {
    fn record(&self, id: u64) -> Option<&Arc<Record>> {
        self.records.iter().find(|r| r.id == id)
    }

    fn by_token(&self, token: &MediaSession_Token) -> Option<Arc<Record>> {
        self.records
            .iter()
            .find(|r| r.token().controller == token.controller)
            .cloned()
    }

    fn button_record(&self) -> Option<Arc<Record>> {
        self.record(self.stack.button()?).cloned()
    }

    fn active_tokens(&self) -> Vec<Option<MediaSession_Token>> {
        self.stack
            .priority(false)
            .into_iter()
            .filter_map(|id| self.record(id).map(|r| Some(r.token())))
            .collect()
    }

    fn push_sessions(&self) {
        let tokens = self.active_tokens();
        for l in &self.sessions {
            sent(
                "IActiveSessionsListener",
                "onActiveSessionsChanged",
                l.target.r#onActiveSessionsChanged(Some(&tokens)),
            );
        }
    }

    /// After anything that may move the media button session: MediaSessionService.onMediaButtonSessionChanged.
    fn button_moved(&mut self, before: Option<u64>) {
        if self.stack.button() == before {
            return;
        }
        let record = self.button_record();
        if let Some(r) = &record
            && lock(&r.data).has_button_receiver
        {
            self.last_receiver = Some(r.package.clone());
        }
        let package = record
            .as_ref()
            .map(|r| r.package.clone())
            .or_else(|| self.last_receiver.clone())
            .unwrap_or_default();
        let token = record.map(|r| r.token());
        for l in &self.changed {
            sent(
                "IOnMediaKeyEventSessionChangedListener",
                "onMediaKeyEventSessionChanged",
                l.target
                    .r#onMediaKeyEventSessionChanged(Some(&package), token.as_ref()),
            );
        }
        self.push_sessions();
    }
}

struct Controller {
    callback: Strong<dyn ISessionControllerCallback>,
    _link: Option<Link>,
}

/// What a session holds (MediaSessionRecord's fields).
struct Data {
    destroyed: bool,
    active: bool,
    flags: i64,
    policies: i32,
    has_button_receiver: bool,
    launch: Option<PendingIntent>,
    extras: Option<Bundle>,
    metadata: Option<MediaMetadata>,
    duration: i64,
    state: Option<PlaybackState>,
    queue: Option<Vec<MediaSession_QueueItem>>,
    queue_title: Option<CharSequence>,
    rating_type: i32,
    attributes: AudioAttributes,
    volume_type: i32,
    control: i32,
    max_volume: i32,
    current_volume: i32,
    optimistic: Option<i32>,
    optimistic_generation: u64,
    control_id: Option<String>,
    controllers: Vec<Controller>,
    owner: Option<Link>,
}

impl Default for Data {
    fn default() -> Self {
        Data {
            destroyed: false,
            active: false,
            flags: 0,
            policies: 0,
            has_button_receiver: false,
            launch: None,
            extras: None,
            metadata: None,
            duration: -1,
            state: None,
            queue: None,
            queue_title: None,
            rating_type: 0,
            attributes: AudioAttributes {
                usage: USAGE_MEDIA,
                ..AudioAttributes::default()
            },
            volume_type: PLAYBACK_LOCAL,
            control: CONTROL_ABSOLUTE,
            max_volume: 0,
            current_volume: 0,
            optimistic: None,
            optimistic_generation: 0,
            control_id: None,
            controllers: Vec::new(),
            owner: None,
        }
    }
}

impl Data {
    /// Calls every registered controller callback.
    fn push(
        &self,
        method: &str,
        call: impl Fn(&Strong<dyn ISessionControllerCallback>) -> binder::Result<()>,
    ) {
        for c in &self.controllers {
            sent("ISessionControllerCallback", method, call(&c.callback));
        }
    }
}

struct Record {
    id: u64,
    uid: u32,
    package: String,
    tag: String,
    info: Option<Bundle>,
    app: Strong<dyn ISessionCallback>,
    /// set once, right after the record is made
    controller: std::sync::OnceLock<SpIBinder>,
    data: Mutex<Data>,
}

impl Record {
    fn token(&self) -> MediaSession_Token {
        MediaSession_Token {
            uid: i32::try_from(self.uid).unwrap_or(-1),
            controller: self.controller.get().cloned(),
        }
    }
}

/// AudioAttributes.getVolumeControlStream's usage table; a usage without a stream is DEFAULT_ATTRIBUTES' music.
fn volume_stream(attributes: &AudioAttributes) -> i32 {
    match attributes.usage {
        13 => 1,
        2 | 17 => 0,
        3 => 0,
        4 => 4,
        6 => 2,
        5 | 7..=10 => STREAM_NOTIFICATION,
        11 => 10,
        _ => STREAM_MUSIC,
    }
}

struct Inner {
    permissions: Arc<Permissions>,
    packages: Arc<PackageTable>,
    volumes: Arc<VolumeControl>,
    state: Mutex<State>,
    next: AtomicU64,
}

/// The service: a cheap handle, shared by the three binder interfaces and the audio service's playback report.
#[derive(Clone)]
pub struct MediaSessions(Arc<Inner>);

/// Who called: pid and uid of the transaction.
struct Caller {
    pid: i32,
    uid: u32,
}

fn caller() -> Caller {
    Caller {
        pid: ThreadState::get_calling_pid(),
        uid: ThreadState::get_calling_uid(),
    }
}

fn uid_i32(uid: u32) -> i32 {
    i32::try_from(uid).unwrap_or(-1)
}

impl MediaSessions {
    pub fn new(
        permissions: Arc<Permissions>,
        packages: Arc<PackageTable>,
        volumes: Arc<VolumeControl>,
    ) -> Self {
        MediaSessions(Arc::new(Inner {
            permissions,
            packages,
            volumes,
            state: Mutex::default(),
            next: AtomicU64::new(1),
        }))
    }

    pub fn binder(&self) -> SpIBinder {
        BnSessionManager::new_binder(self.clone(), BinderFeatures::default()).as_binder()
    }

    /// The audio service's started players, (piid, uid) each (AudioPlayerStateMonitor).
    pub fn playback_changed(&self, started: &[(i32, u32)]) {
        let mut st = self.state();
        let before = st.stack.button();
        st.stack.playback.update(started);
        st.stack.update_button();
        st.button_moved(before);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    fn holds(&self, uid: u32, permission: &str) -> bool {
        uid == 0 || self.0.permissions.holds(uid, &[permission], true)
    }

    fn check_package(&self, uid: u32, package: Option<&str>) -> binder::Result<()> {
        self.0.packages.snapshot().check_package(uid, package)
    }

    fn check_user(&self, c: &Caller, user: i32) -> binder::Result<()> {
        if user == uid_i32(c.uid / PER_USER_RANGE) || self.holds(c.uid, INTERACT_ACROSS_USERS_FULL)
        {
            return Ok(());
        }
        Err(security(format!(
            "Permission denied while calling from uid {} with user id {user}",
            c.uid
        )))
    }

    /// hasMediaControlPermission.
    fn controls_media(&self, uid: u32) -> bool {
        uid == SYSTEM_UID || self.holds(uid, MEDIA_CONTENT_CONTROL)
    }

    /// enforceMediaPermissions: no notification listener can be enabled here, so only the two permissions pass.
    fn enforce_media(&self, uid: u32) -> binder::Result<()> {
        if self.controls_media(uid) || self.holds(uid, STATUS_BAR_SERVICE) {
            return Ok(());
        }
        Err(security("Missing permission to control media."))
    }

    fn sessions_request(
        &self,
        c: &Caller,
        component: Option<&ComponentName>,
        user: i32,
    ) -> binder::Result<()> {
        if let Some(component) = component {
            self.check_package(c.uid, Some(&component.package))?;
        }
        self.check_user(c, user)?;
        self.enforce_media(c.uid)
    }

    fn destroy(&self, id: u64) {
        let mut st = self.state();
        let Some(i) = st.records.iter().position(|r| r.id == id) else {
            return;
        };
        let record = st.records.remove(i);
        let before = st.stack.button();
        st.stack.remove(id);
        let gone = {
            let mut d = lock(&record.data);
            d.destroyed = true;
            d.state = None;
            d.push("onSessionDestroyed", |c| c.r#onSessionDestroyed());
            (std::mem::take(&mut d.controllers), d.owner.take())
        };
        st.button_moved(before);
        st.push_sessions();
        drop(st);
        // the links unlink outside the locks (an obituary may be delivering)
        drop(gone);
    }

    fn create(
        &self,
        c: &Caller,
        package: &str,
        app: Strong<dyn ISessionCallback>,
        tag: &str,
        info: Option<Bundle>,
    ) -> binder::Result<Strong<dyn ISession>> {
        let mut st = self.state();
        let count = st.records.iter().filter(|r| r.uid == c.uid).count();
        if count >= SESSION_LIMIT && !self.controls_media(c.uid) {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_STATE,
                Some(format!("Created too many sessions. count={count})")),
            ));
        }
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let record = Arc::new(Record {
            id,
            uid: c.uid,
            package: package.to_owned(),
            tag: tag.to_owned(),
            info,
            app: app.clone(),
            controller: std::sync::OnceLock::new(),
            data: Mutex::default(),
        });
        let controller = BnSessionController::new_binder(
            SessionController {
                service: self.clone(),
                record: Arc::clone(&record),
            },
            BinderFeatures::default(),
        );
        // the cell is new: set cannot fail
        let _ = record.controller.set(controller.as_binder());
        let service: Weak<Inner> = Arc::downgrade(&self.0);
        let owner = link(app.as_binder(), move || {
            if let Some(inner) = service.upgrade() {
                MediaSessions(inner).destroy(id);
            }
        });
        let Some(owner) = owner else {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_STATE,
                Some("Media Session owner died prematurely.".to_owned()),
            ));
        };
        lock(&record.data).owner = Some(owner);
        st.records.push(Arc::clone(&record));
        let before = st.stack.button();
        st.stack.add(Entry {
            id,
            uid: c.uid,
            active: false,
            state: None,
            ignore_button_session: false,
            local: true,
            handles_volume: true,
        });
        st.button_moved(before);
        atl_diag::answered(INTERFACE, "createSession");
        Ok(BnSession::new_binder(
            SessionStub {
                service: self.clone(),
                record,
                controller,
            },
            BinderFeatures::default(),
        ))
    }

    /// Writes the record's facts into the stack and lets `after` move the stack.
    fn restack(&self, record: &Record, after: impl FnOnce(&mut Stack)) {
        let mut st = self.state();
        let before = st.stack.button();
        {
            let d = lock(&record.data);
            if let Some(e) = st.stack.entry_mut(record.id) {
                e.active = d.active && !d.destroyed;
                e.state = d.state.as_ref().map(|s| s.state);
                e.ignore_button_session = d.policies & POLICY_IGNORE_BUTTON_SESSION != 0;
                e.local = d.volume_type == PLAYBACK_LOCAL;
                e.handles_volume = e.local || d.control != CONTROL_FIXED;
            }
        }
        after(&mut st.stack);
        st.button_moved(before);
    }

    fn playback_info(&self, record: &Record, d: &Data) -> MediaController_PlaybackInfo {
        let remote = d.volume_type == PLAYBACK_REMOTE;
        let (max, current) = if remote {
            (d.max_volume, d.optimistic.unwrap_or(d.current_volume))
        } else {
            self.0
                .volumes
                .max_and_index(record.uid, volume_stream(&d.attributes))
        };
        MediaController_PlaybackInfo {
            playback_type: d.volume_type,
            volume_control: if remote { d.control } else { CONTROL_ABSOLUTE },
            max_volume: max,
            current_volume: current,
            attributes: Some(d.attributes.clone()),
            volume_control_id: remote.then(|| d.control_id.clone()).flatten(),
        }
    }

    fn push_volume(&self, record: &Record, d: &Data) {
        let info = self.playback_info(record, d);
        d.push("onVolumeInfoChanged", |c| {
            c.r#onVolumeInfoChanged(Some(&info))
        });
    }

    /// The remote volume the caller asked for is shown at once, for a second or until the app answers.
    fn optimistic(&self, record: &Arc<Record>, value: i32) {
        let mut d = lock(&record.data);
        let before = d.optimistic.unwrap_or(d.current_volume);
        let value = value.clamp(0, d.max_volume.max(0));
        d.optimistic = Some(value);
        d.optimistic_generation += 1;
        let generation = d.optimistic_generation;
        if before != value {
            self.push_volume(record, &d);
        }
        drop(d);
        let (service, record) = (self.clone(), Arc::clone(record));
        let spawned = std::thread::Builder::new()
            .name("session-volume".into())
            .spawn(move || {
                std::thread::sleep(OPTIMISTIC_VOLUME);
                let mut d = lock(&record.data);
                if d.optimistic_generation != generation {
                    return;
                }
                if d.optimistic.take().is_some_and(|v| v != d.current_volume) {
                    service.push_volume(&record, &d);
                }
            });
        if spawned.is_err() {
            atl_diag::refused(INTERFACE, "optimistic volume (no timer thread)");
        }
    }

    /// MediaSessionRecord.adjustVolume. A local session's volume is its owner's (ATL's volumes are per app).
    fn adjust(&self, record: &Arc<Record>, package: &str, c: &Caller, direction: i32, flags: i32) {
        let (local, stream, control, volume) = {
            let d = lock(&record.data);
            (
                d.volume_type == PLAYBACK_LOCAL,
                volume_stream(&d.attributes),
                d.control,
                d.optimistic.unwrap_or(d.current_volume),
            )
        };
        if local {
            self.0
                .volumes
                .adjust_for(record.uid, stream, direction, flags);
        } else if control != CONTROL_FIXED
            && !matches!(direction, ADJUST_TOGGLE_MUTE | ADJUST_MUTE | ADJUST_UNMUTE)
        {
            sent(
                "ISessionCallback",
                "onAdjustVolume",
                record
                    .app
                    .r#onAdjustVolume(Some(package), c.pid, uid_i32(c.uid), direction),
            );
            self.optimistic(record, volume.saturating_add(direction));
        }
    }

    /// Sends a media button to a session's app; `as_system`: as dispatched by the system (a key dispatch), else by a controller.
    fn send_button(
        &self,
        record: &Record,
        package: &str,
        c: &Caller,
        event: &KeyEvent,
        as_system: bool,
        from_controller: bool,
    ) -> bool {
        if !is_media_key(event.key_code) {
            return false;
        }
        let mut extras = Bundle::default();
        if extras
            .put_parcelable(
                "android.intent.extra.KEY_EVENT",
                "android.view.KeyEvent",
                event,
            )
            .is_err()
        {
            return false;
        }
        let intent = Intent {
            action: Some("android.intent.action.MEDIA_BUTTON".to_owned()),
            extras: Some(extras),
            ..Intent::default()
        };
        let (package, pid, uid) = if as_system {
            (
                "android",
                i32::try_from(std::process::id()).unwrap_or(0),
                uid_i32(SYSTEM_UID),
            )
        } else {
            (package, c.pid, uid_i32(c.uid))
        };
        if from_controller && !as_system {
            sent(
                "ISessionCallback",
                "onMediaButtonFromController",
                record
                    .app
                    .r#onMediaButtonFromController(Some(package), pid, uid, Some(&intent)),
            );
        } else {
            sent(
                "ISessionCallback",
                "onMediaButton",
                record
                    .app
                    .r#onMediaButton(Some(package), pid, uid, Some(&intent), -1, None),
            );
        }
        true
    }

    /// dispatchMediaKeyEventLocked: the media button session, then the listeners.
    fn dispatch_media(
        &self,
        st: &State,
        package: &str,
        c: &Caller,
        event: &KeyEvent,
        system: bool,
    ) {
        let Some(record) = st.button_record() else {
            atl_diag::answered(INTERFACE, "dispatchMediaKeyEvent (no session)");
            return;
        };
        self.send_button(&record, package, c, event, system, false);
        let token = record.token();
        for l in &st.dispatched {
            sent(
                "IOnMediaKeyEventDispatchedListener",
                "onMediaKeyEventDispatched",
                l.target.r#onMediaKeyEventDispatched(
                    Some(event),
                    Some(&record.package),
                    Some(&token),
                ),
            );
        }
    }

    /// dispatchAdjustVolumeLocked: the session that plays, else the caller's own stream.
    fn adjust_default(
        &self,
        package: &str,
        c: &Caller,
        suggested: i32,
        delta: i32,
        flags: i32,
        music_only: bool,
    ) {
        let (session, playing) = {
            let st = self.state();
            let playing = st.stack.playback.any_active();
            let mut session = st
                .stack
                .volume_session()
                .and_then(|id| st.record(id).cloned());
            if session.as_ref().is_some_and(|s| s.uid != c.uid)
                && st.stack.playback.played_last(c.uid)
            {
                session = None;
            }
            (session, playing)
        };
        // AudioSystem.isStreamActive: a started player is taken as playing the music stream
        let prefer_suggested = suggested == STREAM_MUSIC && playing;
        match session {
            Some(record) if !prefer_suggested => {
                self.adjust(&record, package, c, delta, flags);
            }
            _ => {
                if music_only && !playing {
                    return;
                }
                let stream = if suggested == USE_DEFAULT_STREAM_TYPE {
                    STREAM_MUSIC
                } else {
                    suggested
                };
                self.0.volumes.adjust_for(c.uid, stream, delta, flags);
            }
        }
    }
}

/// KeyEvent.isMediaSessionKey.
fn is_media_key(code: i32) -> bool {
    matches!(code, 79 | 85..=91 | 126 | 127 | 130)
}

impl Interface for MediaSessions {}

impl ISessionManager for MediaSessions {
    fn r#createSession(
        &self,
        package: Option<&str>,
        app: Option<&Strong<dyn ISessionCallback>>,
        tag: Option<&str>,
        info: Option<&Bundle>,
        user: i32,
    ) -> binder::Result<Option<Strong<dyn ISession>>> {
        let c = caller();
        self.check_package(c.uid, package)?;
        self.check_user(&c, user)?;
        let app = app.ok_or_else(|| illegal("Controller callback cannot be null"))?;
        let package = package.ok_or_else(|| null("package"))?;
        let tag = tag.ok_or_else(|| null("tag"))?;
        self.create(&c, package, app.clone(), tag, info.cloned())
            .map(Some)
    }

    fn r#getSessions(
        &self,
        component: Option<&ComponentName>,
        user: i32,
    ) -> binder::Result<Option<Vec<Option<MediaSession_Token>>>> {
        self.sessions_request(&caller(), component, user)?;
        Ok(Some(self.state().active_tokens()))
    }

    fn r#getMediaKeyEventSession(
        &self,
        package: Option<&str>,
    ) -> binder::Result<Option<MediaSession_Token>> {
        let c = caller();
        self.check_package(c.uid, package)?;
        self.enforce_media(c.uid)?;
        Ok(self.state().button_record().map(|r| r.token()))
    }

    fn r#getMediaKeyEventSessionPackageName(
        &self,
        package: Option<&str>,
    ) -> binder::Result<Option<String>> {
        let c = caller();
        self.check_package(c.uid, package)?;
        self.enforce_media(c.uid)?;
        let st = self.state();
        Ok(Some(
            st.button_record()
                .map(|r| r.package.clone())
                .or_else(|| st.last_receiver.clone())
                .unwrap_or_default(),
        ))
    }

    fn r#dispatchMediaKeyEvent(
        &self,
        package: Option<&str>,
        as_system: bool,
        event: Option<&KeyEvent>,
        _need_wake_lock: bool,
    ) -> binder::Result<()> {
        let Some(event) = event.filter(|e| is_media_key(e.key_code)) else {
            return Ok(());
        };
        let c = caller();
        let package = package.unwrap_or_default();
        let mut st = self.state();
        if event.flags & FLAG_CANCELED != 0 {
            return Ok(());
        }
        let send = if matches!(
            event.key_code,
            KEYCODE_HEADSETHOOK | KEYCODE_MEDIA_PLAY_PAUSE
        ) {
            st.voice.event(
                event.key_code,
                event.down_time,
                event.action == ACTION_DOWN,
                event.repeat_count,
                event.flags & FLAG_LONG_PRESS != 0,
            )
        } else {
            Key::Event
        };
        match send {
            Key::Nothing => {}
            Key::Event => self.dispatch_media(&st, package, &c, event, as_system),
            Key::DownAndUp => {
                for action in [ACTION_DOWN, ACTION_UP] {
                    let event = KeyEvent {
                        action,
                        ..event.clone()
                    };
                    self.dispatch_media(&st, package, &c, &event, as_system);
                }
            }
        }
        Ok(())
    }

    fn r#dispatchMediaKeyEventToSessionAsSystemService(
        &self,
        package: Option<&str>,
        event: Option<&KeyEvent>,
        token: Option<&MediaSession_Token>,
    ) -> binder::Result<bool> {
        let (Some(event), Some(token)) = (event, token) else {
            return Err(null("key event or token"));
        };
        let c = caller();
        let record = self.state().by_token(token);
        Ok(record.is_some_and(|r| {
            self.send_button(&r, package.unwrap_or_default(), &c, event, true, false)
        }))
    }

    fn r#dispatchVolumeKeyEvent(
        &self,
        package: Option<&str>,
        _op_package: Option<&str>,
        _as_system: bool,
        event: Option<&KeyEvent>,
        stream: i32,
        music_only: bool,
    ) -> binder::Result<()> {
        let Some(event) = event else { return Ok(()) };
        let (direction, mute) = match event.key_code {
            KEYCODE_VOLUME_UP => (1, false),
            KEYCODE_VOLUME_DOWN => (-1, false),
            KEYCODE_VOLUME_MUTE => (ADJUST_TOGGLE_MUTE, true),
            _ => return Ok(()),
        };
        let (down, up) = (event.action == ACTION_DOWN, event.action == ACTION_UP);
        if event.flags & FLAG_CANCELED != 0 || !(down || up) {
            return Ok(());
        }
        let mut flags = VOLUME_FLAG_FROM_KEY;
        if !music_only {
            flags |= VOLUME_FLAG_VIBRATE
                | if up {
                    VOLUME_FLAG_PLAY_SOUND
                } else {
                    VOLUME_FLAG_SHOW_UI
                };
        }
        if mute && !(down && event.repeat_count == 0) {
            return Ok(());
        }
        // the release adjusts by 0: it only plays the sound
        let direction = if up && !mute { 0 } else { direction };
        self.adjust_default(
            package.unwrap_or_default(),
            &caller(),
            stream,
            direction,
            flags,
            music_only,
        );
        Ok(())
    }

    fn r#dispatchVolumeKeyEventToSessionAsSystemService(
        &self,
        package: Option<&str>,
        op_package: Option<&str>,
        event: Option<&KeyEvent>,
        token: Option<&MediaSession_Token>,
    ) -> binder::Result<()> {
        let (Some(event), Some(token)) = (event, token) else {
            return Err(null("key event or token"));
        };
        let record = self.state().by_token(token);
        let handled = record.filter(|r| {
            let d = lock(&r.data);
            d.volume_type == PLAYBACK_LOCAL || d.control != CONTROL_FIXED
        });
        let Some(record) = handled else {
            return self.r#dispatchVolumeKeyEvent(
                package,
                op_package,
                true,
                Some(event),
                USE_DEFAULT_STREAM_TYPE,
                false,
            );
        };
        let direction = match event.key_code {
            KEYCODE_VOLUME_UP => 1,
            KEYCODE_VOLUME_DOWN => -1,
            KEYCODE_VOLUME_MUTE => ADJUST_TOGGLE_MUTE,
            _ => 0,
        };
        let (direction, flags) = match event.action {
            ACTION_DOWN => (direction, VOLUME_FLAG_SHOW_UI),
            ACTION_UP => (
                0,
                VOLUME_FLAG_PLAY_SOUND | VOLUME_FLAG_VIBRATE | VOLUME_FLAG_FROM_KEY,
            ),
            _ => return Ok(()),
        };
        self.adjust(
            &record,
            package.unwrap_or_default(),
            &caller(),
            direction,
            flags,
        );
        Ok(())
    }

    fn r#dispatchAdjustVolume(
        &self,
        package: Option<&str>,
        _op_package: Option<&str>,
        suggested: i32,
        delta: i32,
        flags: i32,
    ) -> binder::Result<()> {
        self.adjust_default(
            package.unwrap_or_default(),
            &caller(),
            suggested,
            delta,
            flags,
            false,
        );
        Ok(())
    }

    fn r#addSessionsListener(
        &self,
        listener: Option<&Strong<dyn IActiveSessionsListener>>,
        component: Option<&ComponentName>,
        user: i32,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Ok(());
        };
        let c = caller();
        self.sessions_request(&c, component, user)?;
        let mut st = self.state();
        if find(&st.sessions, listener).is_some() {
            return Ok(());
        }
        let (service, gone) = (Arc::downgrade(&self.0), listener.clone());
        if let Some(l) = link(listener.as_binder(), move || {
            if let Some(inner) = service.upgrade() {
                let mut st = lock(&inner.state);
                if let Some(i) = find(&st.sessions, &gone) {
                    st.sessions.remove(i);
                }
            }
        }) {
            st.sessions.push(Listener {
                target: listener.clone(),
                data: SessionsData { uid: c.uid },
                _link: l,
            });
        }
        atl_diag::answered(INTERFACE, "addSessionsListener");
        Ok(())
    }

    fn r#removeSessionsListener(
        &self,
        listener: Option<&Strong<dyn IActiveSessionsListener>>,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Ok(());
        };
        let mut st = self.state();
        // only the uid that added it removes it: the binder is the identity, the uid guards a leaked one
        let uid = caller().uid;
        let gone = find(&st.sessions, listener)
            .filter(|&i| st.sessions[i].data.uid == uid)
            .map(|i| st.sessions.remove(i));
        drop(st);
        drop(gone);
        Ok(())
    }

    /// No MediaSession2 can be published (no `media_communication` service), so no list ever changes.
    fn r#addSession2TokensListener(
        &self,
        _listener: Option<&Strong<dyn ISession2TokensListener>>,
        user: i32,
    ) -> binder::Result<()> {
        self.check_user(&caller(), user)?;
        atl_diag::answered(INTERFACE, "addSession2TokensListener");
        Ok(())
    }

    fn r#removeSession2TokensListener(
        &self,
        _listener: Option<&Strong<dyn ISession2TokensListener>>,
    ) -> binder::Result<()> {
        Ok(())
    }

    /// No System UI here to tell: AOSP's permission check, then nothing is kept.
    fn r#registerRemoteSessionCallback(
        &self,
        _callback: Option<&Strong<dyn IRemoteSessionCallback>>,
    ) -> binder::Result<()> {
        if !self.holds(caller().uid, STATUS_BAR_SERVICE) {
            return Err(security(
                "Only System UI and Settings may listen for volume changes",
            ));
        }
        atl_diag::refused(INTERFACE, "registerRemoteSessionCallback");
        Ok(())
    }

    fn r#unregisterRemoteSessionCallback(
        &self,
        _callback: Option<&Strong<dyn IRemoteSessionCallback>>,
    ) -> binder::Result<()> {
        if !self.holds(caller().uid, STATUS_BAR_SERVICE) {
            return Err(security(
                "Only System UI and Settings may listen for volume changes",
            ));
        }
        Ok(())
    }

    /// A global priority session needs MODIFY_PHONE_STATE and telephony: there is none.
    fn r#isGlobalPriorityActive(&self) -> binder::Result<bool> {
        Ok(false)
    }

    fn r#addOnMediaKeyEventDispatchedListener(
        &self,
        listener: Option<&Strong<dyn IOnMediaKeyEventDispatchedListener>>,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Ok(());
        };
        if !self.controls_media(caller().uid) {
            return Err(security(
                "MEDIA_CONTENT_CONTROL permission is required to  add MediaKeyEventDispatchedListener",
            ));
        }
        let mut st = self.state();
        let (service, gone) = (Arc::downgrade(&self.0), listener.clone());
        if find(&st.dispatched, listener).is_none()
            && let Some(l) = link(listener.as_binder(), move || {
                if let Some(inner) = service.upgrade() {
                    let mut st = lock(&inner.state);
                    if let Some(i) = find(&st.dispatched, &gone) {
                        st.dispatched.remove(i);
                    }
                }
            })
        {
            st.dispatched.push(Listener {
                target: listener.clone(),
                data: (),
                _link: l,
            });
        }
        Ok(())
    }

    fn r#removeOnMediaKeyEventDispatchedListener(
        &self,
        listener: Option<&Strong<dyn IOnMediaKeyEventDispatchedListener>>,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Ok(());
        };
        if !self.controls_media(caller().uid) {
            return Err(security(
                "MEDIA_CONTENT_CONTROL permission is required to  remove MediaKeyEventDispatchedListener",
            ));
        }
        let mut st = self.state();
        let gone = find(&st.dispatched, listener).map(|i| st.dispatched.remove(i));
        drop(st);
        drop(gone);
        Ok(())
    }

    fn r#addOnMediaKeyEventSessionChangedListener(
        &self,
        listener: Option<&Strong<dyn IOnMediaKeyEventSessionChangedListener>>,
        package: Option<&str>,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Ok(());
        };
        let c = caller();
        self.check_package(c.uid, package)?;
        self.enforce_media(c.uid)?;
        let mut st = self.state();
        let (service, gone) = (Arc::downgrade(&self.0), listener.clone());
        if find(&st.changed, listener).is_none()
            && let Some(l) = link(listener.as_binder(), move || {
                if let Some(inner) = service.upgrade() {
                    let mut st = lock(&inner.state);
                    if let Some(i) = find(&st.changed, &gone) {
                        st.changed.remove(i);
                    }
                }
            })
        {
            st.changed.push(Listener {
                target: listener.clone(),
                data: (),
                _link: l,
            });
        }
        Ok(())
    }

    fn r#removeOnMediaKeyEventSessionChangedListener(
        &self,
        listener: Option<&Strong<dyn IOnMediaKeyEventSessionChangedListener>>,
    ) -> binder::Result<()> {
        let Some(listener) = listener else {
            return Ok(());
        };
        let mut st = self.state();
        let gone = find(&st.changed, listener).map(|i| st.changed.remove(i));
        drop(st);
        drop(gone);
        Ok(())
    }

    fn r#setOnVolumeKeyLongPressListener(
        &self,
        _listener: Option<&Strong<dyn IOnVolumeKeyLongPressListener>>,
    ) -> binder::Result<()> {
        if !self.holds(
            caller().uid,
            "android.permission.SET_VOLUME_KEY_LONG_PRESS_LISTENER",
        ) {
            return Err(security(
                "Must hold the SET_VOLUME_KEY_LONG_PRESS_LISTENER permission.",
            ));
        }
        atl_diag::refused(INTERFACE, "setOnVolumeKeyLongPressListener");
        Ok(())
    }

    fn r#setOnMediaKeyListener(
        &self,
        _listener: Option<&Strong<dyn IOnMediaKeyListener>>,
    ) -> binder::Result<()> {
        if !self.holds(caller().uid, "android.permission.SET_MEDIA_KEY_LISTENER") {
            return Err(security("Must hold the SET_MEDIA_KEY_LISTENER permission."));
        }
        atl_diag::refused(INTERFACE, "setOnMediaKeyListener");
        Ok(())
    }

    fn r#isTrusted(&self, _package: Option<&str>, _pid: i32, uid: i32) -> binder::Result<bool> {
        Ok(u32::try_from(uid).is_ok_and(|uid| self.controls_media(uid)))
    }

    /// The names of classes of the system server: an app's name is not found there, so none is installed.
    fn r#setCustomMediaKeyDispatcher(&self, _name: Option<&str>) -> binder::Result<()> {
        Ok(())
    }

    fn r#setCustomMediaSessionPolicyProvider(&self, _name: Option<&str>) -> binder::Result<()> {
        Ok(())
    }

    fn r#hasCustomMediaKeyDispatcher(&self, _name: Option<&str>) -> binder::Result<bool> {
        Ok(false)
    }

    fn r#hasCustomMediaSessionPolicyProvider(&self, _name: Option<&str>) -> binder::Result<bool> {
        Ok(false)
    }

    fn r#getSessionPolicies(&self, token: Option<&MediaSession_Token>) -> binder::Result<i32> {
        let token = token.ok_or_else(|| null("token"))?;
        let record = self.state().by_token(token);
        Ok(record.map_or(0, |r| lock(&r.data).policies))
    }

    fn r#setSessionPolicies(
        &self,
        token: Option<&MediaSession_Token>,
        policies: i32,
    ) -> binder::Result<()> {
        let token = token.ok_or_else(|| null("token"))?;
        let record = self.state().by_token(token);
        let record = record.ok_or_else(|| null("session"))?;
        lock(&record.data).policies = policies;
        self.restack(&record, |s| s.policy_changed(record.id));
        Ok(())
    }

    fn r#expireTempEngagedSessions(&self) -> binder::Result<()> {
        Ok(())
    }
}

/// ParcelableListBinder (media/java/android/media/session/ParcelableListBinder.java): the queue arrives in one or more transactions, the first with the count.
struct QueueBinder {
    record: Arc<Record>,
    /// (count, items so far, delivered)
    got: Mutex<(Option<usize>, Vec<MediaSession_QueueItem>, bool)>,
}

impl Remotable for QueueBinder {
    fn get_descriptor() -> &'static str {
        "android.media.session.ParcelableListBinder"
    }

    fn on_transact(
        &self,
        code: TransactionCode,
        data: &BorrowedParcel<'_>,
        _reply: &mut BorrowedParcel<'_>,
    ) -> Result<(), StatusCode> {
        const CLASS: &str = "android.media.session.MediaSession$QueueItem";
        if code != FIRST_CALL_TRANSACTION {
            return Err(StatusCode::UNKNOWN_TRANSACTION);
        }
        let mut got = lock(&self.got);
        let (count, items, done) = &mut *got;
        if *done {
            return Err(StatusCode::INVALID_OPERATION);
        }
        let total = match *count {
            Some(n) => n,
            None => {
                let n = usize::try_from(data.read::<i32>()?).map_err(|_| StatusCode::BAD_VALUE)?;
                *count = Some(n);
                n
            }
        };
        while items.len() < total && data.read::<i32>()? != 0 {
            if data.read::<Option<String>>()?.as_deref() != Some(CLASS) {
                return Err(StatusCode::BAD_VALUE);
            }
            items.push(<MediaSession_QueueItem as atl_parcelables::parts::Part>::read(data)?);
        }
        if items.len() >= total {
            *done = true;
            let mut d = lock(&self.record.data);
            d.queue = Some(std::mem::take(items));
            push_queue(&d);
        }
        Ok(())
    }

    fn get_class() -> InterfaceClass {
        static CLASS: std::sync::OnceLock<InterfaceClass> = std::sync::OnceLock::new();
        // a plain Java Binder: its caller writes no interface token
        *CLASS
            .get_or_init(|| InterfaceClass::new::<Binder<QueueBinder>>().without_interface_token())
    }

    fn on_dump(&self, _: &mut dyn std::io::Write, _: &[&std::ffi::CStr]) -> Result<(), StatusCode> {
        Ok(())
    }

    fn on_shell_command(
        &self,
        _: &mut dyn std::io::Write,
        _: &mut dyn std::io::Write,
        _: &[&std::ffi::CStr],
    ) -> Result<i32, StatusCode> {
        Err(StatusCode::UNKNOWN_TRANSACTION)
    }
}

fn slice(queue: &Option<Vec<MediaSession_QueueItem>>) -> Option<ParceledListSlice> {
    queue.as_ref().map(|q| ParceledListSlice::new(q.clone()))
}

fn push_queue(d: &Data) {
    let queue = slice(&d.queue);
    d.push("onQueueChanged", |c| c.r#onQueueChanged(queue.as_ref()));
}

struct SessionStub {
    service: MediaSessions,
    record: Arc<Record>,
    controller: Strong<dyn ISessionController>,
}

impl SessionStub {
    fn data(&self) -> MutexGuard<'_, Data> {
        lock(&self.record.data)
    }
}

impl Interface for SessionStub {}

impl ISession for SessionStub {
    fn r#sendEvent(&self, event: Option<&str>, extras: Option<&Bundle>) -> binder::Result<()> {
        self.data().push("onEvent", |c| c.r#onEvent(event, extras));
        Ok(())
    }

    fn r#getController(&self) -> binder::Result<Option<Strong<dyn ISessionController>>> {
        Ok(Some(self.controller.clone()))
    }

    fn r#setFlags(&self, flags: i32) -> binder::Result<()> {
        if flags & FLAG_EXCLUSIVE_GLOBAL_PRIORITY != 0 {
            if !self.service.holds(caller().uid, MODIFY_PHONE_STATE) {
                return Err(security("Must hold the MODIFY_PHONE_STATE permission."));
            }
            atl_diag::refused("ISession", "setFlags (global priority)");
        }
        self.data().flags = i64::from(flags);
        Ok(())
    }

    fn r#setActive(&self, active: bool) -> binder::Result<()> {
        self.data().active = active;
        self.service.restack(&self.record, |_| {});
        self.service.state().push_sessions();
        Ok(())
    }

    /// An activity PendingIntent is not told apart here (AOSP refuses one).
    fn r#setMediaButtonReceiver(&self, intent: Option<&PendingIntent>) -> binder::Result<()> {
        let mut d = self.data();
        if d.policies & POLICY_IGNORE_BUTTON_RECEIVER == 0 {
            d.has_button_receiver = intent.is_some();
        }
        Ok(())
    }

    fn r#setMediaButtonBroadcastReceiver(
        &self,
        receiver: Option<&ComponentName>,
    ) -> binder::Result<()> {
        if let Some(r) = receiver {
            if r.package != self.record.package {
                return Err(illegal(format!(
                    "receiver does not belong to package name provided in MediaSessionRecord. Pkg = {}, Receiver Pkg = {}",
                    self.record.package, r.package
                )));
            }
            let declared = self
                .service
                .0
                .packages
                .snapshot()
                .by_name(&r.package)
                .is_some_and(|p| p.receiver(&r.class).is_some());
            if !declared {
                return Err(illegal(format!(
                    "Invalid component name: {}/{}",
                    r.package, r.class
                )));
            }
        }
        let mut d = self.data();
        if d.policies & POLICY_IGNORE_BUTTON_RECEIVER == 0 {
            d.has_button_receiver = receiver.is_some();
        }
        Ok(())
    }

    fn r#setLaunchPendingIntent(&self, intent: Option<&PendingIntent>) -> binder::Result<()> {
        self.data().launch = intent.cloned();
        Ok(())
    }

    fn r#destroySession(&self) -> binder::Result<()> {
        self.service.destroy(self.record.id);
        Ok(())
    }

    fn r#setMetadata(
        &self,
        metadata: Option<&MediaMetadata>,
        duration: i64,
        _description: Option<&str>,
    ) -> binder::Result<()> {
        let mut d = self.data();
        d.duration = duration;
        d.metadata = metadata.cloned();
        d.push("onMetadataChanged", |c| c.r#onMetadataChanged(metadata));
        Ok(())
    }

    fn r#setPlaybackState(&self, state: Option<&PlaybackState>) -> binder::Result<()> {
        let (old, new) = {
            let mut d = self.data();
            let old = d
                .state
                .as_ref()
                .map_or(session_stack::STATE_NONE, |s| s.state);
            d.state = state.cloned();
            d.push("onPlaybackStateChanged", |c| {
                c.r#onPlaybackStateChanged(state)
            });
            (old, state.map_or(session_stack::STATE_NONE, |s| s.state))
        };
        let id = self.record.id;
        self.service.restack(&self.record, |s| {
            s.playback_changed(id, session_stack::raises_priority(old, new));
        });
        Ok(())
    }

    fn r#resetQueue(&self) -> binder::Result<()> {
        let mut d = self.data();
        d.queue = None;
        push_queue(&d);
        Ok(())
    }

    fn r#getBinderForSetQueue(&self) -> binder::Result<Option<SpIBinder>> {
        let queue = QueueBinder {
            record: Arc::clone(&self.record),
            got: Mutex::new((None, Vec::new(), false)),
        };
        Ok(Some(Binder::new(queue).as_binder()))
    }

    fn r#setQueueTitle(&self, title: Option<&CharSequence>) -> binder::Result<()> {
        let mut d = self.data();
        d.queue_title = title.cloned();
        d.push("onQueueTitleChanged", |c| c.r#onQueueTitleChanged(title));
        Ok(())
    }

    fn r#setExtras(&self, extras: Option<&Bundle>) -> binder::Result<()> {
        let mut d = self.data();
        d.extras = extras.cloned();
        d.push("onExtrasChanged", |c| c.r#onExtrasChanged(extras));
        Ok(())
    }

    fn r#setRatingType(&self, rating_type: i32) -> binder::Result<()> {
        self.data().rating_type = rating_type;
        Ok(())
    }

    fn r#setPlaybackToLocal(&self, attributes: Option<&AudioAttributes>) -> binder::Result<()> {
        {
            let mut d = self.data();
            d.volume_type = PLAYBACK_LOCAL;
            d.control_id = None;
            if let Some(a) = attributes {
                d.attributes = a.clone();
            }
            self.service.push_volume(&self.record, &d);
        }
        self.service.restack(&self.record, |_| {});
        Ok(())
    }

    fn r#setPlaybackToRemote(
        &self,
        control: i32,
        max: i32,
        control_id: Option<&str>,
    ) -> binder::Result<()> {
        {
            let mut d = self.data();
            d.volume_type = PLAYBACK_REMOTE;
            d.control = control;
            d.max_volume = max;
            d.control_id = control_id.map(str::to_owned);
            self.service.push_volume(&self.record, &d);
        }
        self.service.restack(&self.record, |_| {});
        Ok(())
    }

    fn r#setCurrentVolume(&self, volume: i32) -> binder::Result<()> {
        let mut d = self.data();
        d.current_volume = volume;
        self.service.push_volume(&self.record, &d);
        Ok(())
    }
}

struct SessionController {
    service: MediaSessions,
    record: Arc<Record>,
}

/// SystemClock.elapsedRealtime in ms (the boot clock), what PlaybackState's update time is in.
fn elapsed_ms() -> i64 {
    atl_platform_host::now().boottime_ns / 1_000_000
}

impl SessionController {
    fn data(&self) -> MutexGuard<'_, Data> {
        lock(&self.record.data)
    }

    /// One transport control, passed to the session's app with the caller.
    fn pass(
        &self,
        method: &str,
        package: Option<&str>,
        call: impl FnOnce(&Strong<dyn ISessionCallback>, Option<&str>, i32, i32) -> binder::Result<()>,
    ) -> binder::Result<()> {
        let c = caller();
        sent(
            "ISessionCallback",
            method,
            call(&self.record.app, package, c.pid, uid_i32(c.uid)),
        );
        Ok(())
    }
}

impl Interface for SessionController {}

impl ISessionController for SessionController {
    fn r#sendCommand(
        &self,
        package: Option<&str>,
        command: Option<&str>,
        args: Option<&Bundle>,
        receiver: Option<&ResultReceiver>,
    ) -> binder::Result<()> {
        self.pass("onCommand", package, |a, p, pid, uid| {
            a.r#onCommand(p, pid, uid, command, args, receiver)
        })
    }

    fn r#sendMediaButton(
        &self,
        package: Option<&str>,
        event: Option<&KeyEvent>,
    ) -> binder::Result<bool> {
        let event = event.ok_or_else(|| null("key event"))?;
        Ok(self.service.send_button(
            &self.record,
            package.unwrap_or_default(),
            &caller(),
            event,
            false,
            true,
        ))
    }

    fn r#registerCallback(
        &self,
        _package: Option<&str>,
        callback: Option<&Strong<dyn ISessionControllerCallback>>,
    ) -> binder::Result<()> {
        let callback = callback.ok_or_else(|| null("callback"))?;
        let mut d = self.data();
        if d.destroyed {
            sent(
                "ISessionControllerCallback",
                "onSessionDestroyed",
                callback.r#onSessionDestroyed(),
            );
            return Ok(());
        }
        let binder = callback.as_binder();
        if d.controllers
            .iter()
            .any(|c| c.callback.as_binder() == binder)
        {
            return Ok(());
        }
        let (record, gone) = (Arc::downgrade(&self.record), binder.clone());
        let link = link(binder, move || {
            if let Some(record) = record.upgrade() {
                lock(&record.data)
                    .controllers
                    .retain(|c| c.callback.as_binder() != gone);
            }
        });
        d.controllers.push(Controller {
            callback: callback.clone(),
            _link: link,
        });
        Ok(())
    }

    fn r#unregisterCallback(
        &self,
        callback: Option<&Strong<dyn ISessionControllerCallback>>,
    ) -> binder::Result<()> {
        let callback = callback.ok_or_else(|| null("callback"))?;
        let binder = callback.as_binder();
        self.data()
            .controllers
            .retain(|c| c.callback.as_binder() != binder);
        Ok(())
    }

    fn r#getPackageName(&self) -> binder::Result<Option<String>> {
        Ok(Some(self.record.package.clone()))
    }

    fn r#getTag(&self) -> binder::Result<Option<String>> {
        Ok(Some(self.record.tag.clone()))
    }

    fn r#getSessionInfo(&self) -> binder::Result<Option<Bundle>> {
        Ok(self.record.info.clone())
    }

    fn r#getLaunchPendingIntent(&self) -> binder::Result<Option<PendingIntent>> {
        Ok(self.data().launch.clone())
    }

    fn r#getFlags(&self) -> binder::Result<i64> {
        Ok(self.data().flags)
    }

    fn r#getVolumeAttributes(&self) -> binder::Result<Option<MediaController_PlaybackInfo>> {
        let d = self.data();
        Ok(Some(self.service.playback_info(&self.record, &d)))
    }

    fn r#adjustVolume(
        &self,
        package: Option<&str>,
        _op_package: Option<&str>,
        direction: i32,
        flags: i32,
    ) -> binder::Result<()> {
        self.service.adjust(
            &self.record,
            package.unwrap_or_default(),
            &caller(),
            direction,
            flags,
        );
        Ok(())
    }

    fn r#setVolumeTo(
        &self,
        package: Option<&str>,
        _op_package: Option<&str>,
        value: i32,
        flags: i32,
    ) -> binder::Result<()> {
        let (local, stream, control, max) = {
            let d = self.data();
            (
                d.volume_type == PLAYBACK_LOCAL,
                volume_stream(&d.attributes),
                d.control,
                d.max_volume,
            )
        };
        if local {
            self.service
                .0
                .volumes
                .set_for(self.record.uid, stream, value, flags);
        } else if control == CONTROL_ABSOLUTE {
            let value = value.clamp(0, max.max(0));
            self.pass("onSetVolumeTo", package, |a, p, pid, uid| {
                a.r#onSetVolumeTo(p, pid, uid, value)
            })?;
            self.service.optimistic(&self.record, value);
        }
        Ok(())
    }

    fn r#prepare(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onPrepare", package, |a, p, pid, uid| {
            a.r#onPrepare(p, pid, uid)
        })
    }

    fn r#prepareFromMediaId(
        &self,
        package: Option<&str>,
        id: Option<&str>,
        extras: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onPrepareFromMediaId", package, |a, p, pid, uid| {
            a.r#onPrepareFromMediaId(p, pid, uid, id, extras)
        })
    }

    fn r#prepareFromSearch(
        &self,
        package: Option<&str>,
        query: Option<&str>,
        extras: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onPrepareFromSearch", package, |a, p, pid, uid| {
            a.r#onPrepareFromSearch(p, pid, uid, query, extras)
        })
    }

    fn r#prepareFromUri(
        &self,
        package: Option<&str>,
        uri: Option<&Uri>,
        extras: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onPrepareFromUri", package, |a, p, pid, uid| {
            a.r#onPrepareFromUri(p, pid, uid, uri, extras)
        })
    }

    fn r#play(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onPlay", package, |a, p, pid, uid| a.r#onPlay(p, pid, uid))
    }

    fn r#playFromMediaId(
        &self,
        package: Option<&str>,
        id: Option<&str>,
        extras: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onPlayFromMediaId", package, |a, p, pid, uid| {
            a.r#onPlayFromMediaId(p, pid, uid, id, extras)
        })
    }

    fn r#playFromSearch(
        &self,
        package: Option<&str>,
        query: Option<&str>,
        extras: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onPlayFromSearch", package, |a, p, pid, uid| {
            a.r#onPlayFromSearch(p, pid, uid, query, extras)
        })
    }

    fn r#playFromUri(
        &self,
        package: Option<&str>,
        uri: Option<&Uri>,
        extras: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onPlayFromUri", package, |a, p, pid, uid| {
            a.r#onPlayFromUri(p, pid, uid, uri, extras)
        })
    }

    fn r#skipToQueueItem(&self, package: Option<&str>, id: i64) -> binder::Result<()> {
        self.pass("onSkipToTrack", package, |a, p, pid, uid| {
            a.r#onSkipToTrack(p, pid, uid, id)
        })
    }

    fn r#pause(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onPause", package, |a, p, pid, uid| {
            a.r#onPause(p, pid, uid)
        })
    }

    fn r#stop(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onStop", package, |a, p, pid, uid| a.r#onStop(p, pid, uid))
    }

    fn r#next(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onNext", package, |a, p, pid, uid| a.r#onNext(p, pid, uid))
    }

    fn r#previous(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onPrevious", package, |a, p, pid, uid| {
            a.r#onPrevious(p, pid, uid)
        })
    }

    fn r#fastForward(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onFastForward", package, |a, p, pid, uid| {
            a.r#onFastForward(p, pid, uid)
        })
    }

    fn r#rewind(&self, package: Option<&str>) -> binder::Result<()> {
        self.pass("onRewind", package, |a, p, pid, uid| {
            a.r#onRewind(p, pid, uid)
        })
    }

    fn r#seekTo(&self, package: Option<&str>, position: i64) -> binder::Result<()> {
        self.pass("onSeekTo", package, |a, p, pid, uid| {
            a.r#onSeekTo(p, pid, uid, position)
        })
    }

    fn r#rate(&self, package: Option<&str>, rating: Option<&Rating>) -> binder::Result<()> {
        self.pass("onRate", package, |a, p, pid, uid| {
            a.r#onRate(p, pid, uid, rating)
        })
    }

    fn r#setPlaybackSpeed(&self, package: Option<&str>, speed: f32) -> binder::Result<()> {
        self.pass("onSetPlaybackSpeed", package, |a, p, pid, uid| {
            a.r#onSetPlaybackSpeed(p, pid, uid, speed)
        })
    }

    fn r#sendCustomAction(
        &self,
        package: Option<&str>,
        action: Option<&str>,
        args: Option<&Bundle>,
    ) -> binder::Result<()> {
        self.pass("onCustomAction", package, |a, p, pid, uid| {
            a.r#onCustomAction(p, pid, uid, action, args)
        })
    }

    fn r#getMetadata(&self) -> binder::Result<Option<MediaMetadata>> {
        Ok(self.data().metadata.clone())
    }

    /// getStateWithUpdatedPosition: while it moves, the position advanced to now, within the duration.
    fn r#getPlaybackState(&self) -> binder::Result<Option<PlaybackState>> {
        let d = self.data();
        let Some(mut state) = d.state.clone() else {
            return Ok(None);
        };
        if matches!(
            state.state,
            session_stack::STATE_PLAYING
                | session_stack::STATE_FAST_FORWARDING
                | session_stack::STATE_REWINDING
        ) && state.update_time > 0
        {
            let now = elapsed_ms();
            // Java's (long) (speed * elapsed) + position
            let moved = (f64::from(state.speed) * (now - state.update_time) as f64) as i64;
            let position = state.position.saturating_add(moved);
            state.position = if d.duration >= 0 {
                position.min(d.duration).max(0)
            } else {
                position.max(0)
            };
            state.update_time = now;
        }
        Ok(Some(state))
    }

    fn r#getQueue(&self) -> binder::Result<Option<ParceledListSlice>> {
        Ok(slice(&self.data().queue))
    }

    fn r#getQueueTitle(&self) -> binder::Result<Option<CharSequence>> {
        Ok(self.data().queue_title.clone())
    }

    fn r#getExtras(&self) -> binder::Result<Option<Bundle>> {
        Ok(self.data().extras.clone())
    }

    fn r#getRatingType(&self) -> binder::Result<i32> {
        Ok(self.data().rating_type)
    }
}
