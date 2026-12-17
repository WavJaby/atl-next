// SPDX-License-Identifier: AGPL-3.0-or-later
//! The PendingIntent records of the activity service: the table (pending_intent_table.rs) under a lock, and the IIntentSender binder each record is handed out as.
//! Same key -> same record -> same binder: PendingIntent.equals compares the binder, and AlarmManager matches an alarm by it (alarm_table.rs).
//! IIntentSender.send (PendingIntentRecord.sendInner) of a BROADCAST record sends the request intent through [`IntentSink`] as the creator uid; a SERVICE or FOREGROUND_SERVICE record starts its service the same way (startServiceInPackage).
//! The send's BroadcastOptions are read here ([`SendOptions`]): the temp allowlist and the alarm flag, under the caller's permission rules (BroadcastController :965-988, :2158-2168; PendingIntentRecord :579-580, :604-613).
//! The alarm service makes the same send in-process when an alarm is due ([`send_in_process`]): its caller is SYSTEM_UID.
//! The activity kind and the activity result kind are not modelled: the call is answered UNKNOWN_TRANSACTION and counted.
//! The send-time intent fills in a mutable record's request intent ([`fill_in`]). IActivityManager.sendIntentSender ([`PendingIntents::send_with_result`]) is the same send with a result code, and
//! is where a cancelled record is refused and a FLAG_ONE_SHOT record cancelled: a direct IIntentSender.send (the alarm service's) does neither.
//! Not modelled: ClipData fill-in, the send's `code` as an ordered broadcast's initial result, the other BroadcastOptions (BAL, delivery groups, ...), requiredPermission, cancel listeners, the sender's pid (this process), the start's result (AOSP ignores it too: PendingIntentRecord :696-700 logs and swallows the exceptions),
//! the allowlist manager process flag (tempAllowlistForPendingIntentLocked :15716-15733: a caller process holding no permission is refused silently).
//! Records last until cancelled. AOSP lets a record go with its last remote reference (WeakReference, PendingIntentController.java:163-164); here it is held, so a FLAG_NO_CREATE lookup can find a record AOSP would have dropped.
//! userId is part of the key, and a broadcast goes to that user.

use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard};

use atl_aidl::aidl::android::content::IIntentSender::{BnIntentSender, IIntentSender};
use atl_aidl::mangled::_7_android_7_content_15_IIntentReceiver as IIntentReceiver;
use atl_parcelables::android::content::Intent;
use atl_parcelables::android::os::Bundle;
use atl_parcelables::codecs::android::os::Bundle::Value;
use atl_services_types::permission::SYSTEM_UID;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};

use crate::pending_intent_table::{Key, Lookup, PendingIntentTable};
use crate::uid_state::{self, TempGrant};

/// The interface name counters use.
const INTERFACE: &str = "IIntentSender";

/// PendingIntent.FLAG_NO_CREATE, FLAG_CANCEL_CURRENT, FLAG_UPDATE_CURRENT (PendingIntent.java:225, 237, 253).
const FLAG_NO_CREATE: i32 = 1 << 29;
const FLAG_CANCEL_CURRENT: i32 = 1 << 28;
const FLAG_UPDATE_CURRENT: i32 = 1 << 27;
/// Read by getIntentSender and cleared from the key (PendingIntentController.java:155-156).
const LOOKUP_FLAGS: i32 = FLAG_NO_CREATE | FLAG_CANCEL_CURRENT | FLAG_UPDATE_CURRENT;

/// PendingIntent.FLAG_ONE_SHOT (PendingIntent.java:218).
const FLAG_ONE_SHOT: i32 = 1 << 30;
/// ActivityManager.START_SUCCESS and START_CANCELED (FIRST_START_FATAL_ERROR_CODE -100, + 4).
const START_SUCCESS: i32 = 0;
const START_CANCELED: i32 = -96;
/// Intent.FILL_IN_*: which parts the filling intent may overwrite.
const FILL_IN_ACTION: i32 = 1 << 0;
const FILL_IN_DATA: i32 = 1 << 1;
const FILL_IN_CATEGORIES: i32 = 1 << 2;
const FILL_IN_COMPONENT: i32 = 1 << 3;
const FILL_IN_PACKAGE: i32 = 1 << 4;
const FILL_IN_SOURCE_BOUNDS: i32 = 1 << 5;
const FILL_IN_SELECTOR: i32 = 1 << 6;
const FILL_IN_IDENTIFIER: i32 = 1 << 8;
/// ActivityManager.INTENT_SENDER_BROADCAST, _ACTIVITY_RESULT, _SERVICE, _FOREGROUND_SERVICE (ActivityManager.java:666, 681, 688, 695).
pub const INTENT_SENDER_BROADCAST: i32 = 1;
/// ActivityManager.INTENT_SENDER_ACTIVITY (ActivityManager.java:674).
pub const INTENT_SENDER_ACTIVITY: i32 = 2;
/// Intent.IMMUTABLE_FLAGS (Intent.java:7686): FLAG_GRANT_READ / WRITE / PERSISTABLE / PREFIX_URI_PERMISSION, which a send cannot change through flagsMask.
const IMMUTABLE_FLAGS: i32 = 0x1 | 0x2 | 0x40 | 0x80;
pub const INTENT_SENDER_ACTIVITY_RESULT: i32 = 3;
pub const INTENT_SENDER_SERVICE: i32 = 4;
pub const INTENT_SENDER_FOREGROUND_SERVICE: i32 = 5;
/// ActivityManager.INTENT_SENDER_UNKNOWN (ActivityManager.java:659): the type getInfoForIntentSender reports for a sender that is not a record of this service.
pub const INTENT_SENDER_UNKNOWN: i32 = 0;
/// PendingIntent.FLAG_IMMUTABLE (PendingIntent.java:266): not a lookup flag, so it stays in the key, where getInfoForIntentSender reads it.
pub const FLAG_IMMUTABLE: i32 = 1 << 26;
/// PendingIntent.FLAG_MUTABLE, FLAG_ALLOW_UNSAFE_IMPLICIT_INTENT (PendingIntent.java:281, 304).
const FLAG_MUTABLE: i32 = 1 << 25;
const FLAG_ALLOW_UNSAFE_IMPLICIT_INTENT: i32 = 1 << 24;
/// BLOCK_MUTABLE_IMPLICIT_PENDING_INTENT is @EnabledSince(UPSIDE_DOWN_CAKE) (PendingIntent.java:174-177).
const UPSIDE_DOWN_CAKE: i32 = 34;

/// The IllegalArgumentException message for a new mutable PendingIntent around an implicit intent (ActivityManagerService.java:5509-5529, rule
/// PendingIntent.isNewMutableDisallowedImplicitPendingIntent); None: allowed. The activity-result kind is exempt. `target_sdk`: the creator package's, None if unknown.
pub fn refuse_mutable_implicit(
    kind: i32,
    flags: i32,
    intent: &Intent,
    package: &str,
    target_sdk: Option<i32>,
) -> Option<String> {
    let refused = kind != INTENT_SENDER_ACTIVITY_RESULT
        && flags & FLAG_NO_CREATE == 0
        && flags & FLAG_MUTABLE != 0
        && flags & FLAG_ALLOW_UNSAFE_IMPLICIT_INTENT == 0
        && intent.component.is_none()
        && intent.package.is_none()
        && target_sdk.is_none_or(|sdk| sdk >= UPSIDE_DOWN_CAKE);
    refused.then(|| {
        format!(
            "{package}: Targeting U+ (version {UPSIDE_DOWN_CAKE} and above) disallows creating or retrieving a PendingIntent with FLAG_MUTABLE, an implicit Intent within and without FLAG_NO_CREATE and FLAG_ALLOW_UNSAFE_IMPLICIT_INTENT for security reasons. To retrieve an already existing PendingIntent, use FLAG_NO_CREATE, however, to create a new PendingIntent with an implicit Intent use FLAG_IMMUTABLE."
        )
    })
}

/// BroadcastOptions Bundle keys (BroadcastOptions.java :123-142) and BroadcastOptions.FLAG_IS_ALARM_BROADCAST (:88): set on every alarm send, and only SYSTEM_UID may send it.
pub const KEY_TEMP_DURATION: &str = "android:broadcast.temporaryAppAllowlistDuration";
pub const KEY_TEMP_TYPE: &str = "android:broadcast.temporaryAppAllowlistType";
pub const KEY_TEMP_REASON_CODE: &str = "android:broadcast.temporaryAppAllowlistReasonCode";
pub const KEY_TEMP_REASON: &str = "android:broadcast.temporaryAppAllowlistReason";
pub const KEY_FLAGS: &str = "android:broadcast.flags";
pub const FLAG_IS_ALARM_BROADCAST: i32 = 1 << 3;

/// The permissions that let a sender request a temp allowlist (BroadcastController :965-988; tempAllowlistForPendingIntentLocked :15723-15733).
const TEMP_ALLOWLIST_PERMISSIONS: [&str; 3] = [
    "android.permission.CHANGE_DEVICE_IDLE_TEMP_WHITELIST",
    "android.permission.START_ACTIVITIES_FROM_BACKGROUND",
    "android.permission.START_FOREGROUND_SERVICES_FROM_BACKGROUND",
];

thread_local! {
    /// Set by [`send_in_process`] for its own send: the caller is SYSTEM_UID, not this thread's calling uid. The only thread-local identity in this crate: every other caller is
    /// a parameter (`caller`, [`IntentSink::send_as`]); this one enters through the binder `send`, which reads the calling uid there.
    static OWN_CALL: Cell<bool> = const { Cell::new(false) };
}

/// The BroadcastOptions of a send (PendingIntentRecord.sendInner :579-580, :604-613), read from its Bundle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendOptions {
    /// a temp allowlist was requested (duration > 0): the caller must hold one of the permissions, whatever the grant
    pub temp_requested: bool,
    /// the grant the request makes (uid_state::grant_of); None when it grants nothing
    pub grant: Option<TempGrant>,
    /// FLAG_IS_ALARM_BROADCAST: only SYSTEM_UID may send it
    pub alarm: bool,
}

impl SendOptions {
    /// The options in `options` (None = no Bundle, nothing requested). An unreadable Bundle reads as nothing requested, and counted.
    pub fn read(options: Option<&Bundle>) -> SendOptions {
        let Some(bundle) = options else {
            return SendOptions::default();
        };
        let entries = match bundle.entries() {
            Ok(entries) => entries,
            Err(_) => {
                atl_diag::refused(INTERFACE, "send options (unreadable Bundle)");
                return SendOptions::default();
            }
        };
        let get = |key: &str| entries.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        let duration = match get(KEY_TEMP_DURATION) {
            Some(Value::Long(v)) => *v,
            _ => 0,
        };
        let int = |key: &str, default: i32| match get(key) {
            Some(Value::Int(v)) => *v,
            _ => default,
        };
        let kind = int(KEY_TEMP_TYPE, uid_state::TEMP_TYPE_NONE);
        if kind == uid_state::TEMP_TYPE_APP_FREEZING_DELAYED {
            atl_diag::answered(
                INTERFACE,
                "temp allowlist type not modelled: APP_FREEZING_DELAYED",
            );
        }
        let grant = uid_state::grant_of(duration, kind, int(KEY_TEMP_REASON_CODE, 0));
        if duration > 0 && grant.is_none() && kind != uid_state::TEMP_TYPE_APP_FREEZING_DELAYED {
            atl_diag::answered(
                INTERFACE,
                "temp allowlist requested, no grant (REASON_DENIED or type)",
            );
        }
        SendOptions {
            temp_requested: duration > 0,
            grant,
            alarm: int(KEY_FLAGS, 0) & FLAG_IS_ALARM_BROADCAST != 0,
        }
    }
}

/// What a sent record goes through: a BROADCAST record's intent to `user_id` as the creator `uid` (activity.rs's broadcast path), and a SERVICE record's start as that uid
/// (`foreground`: FOREGROUND_SERVICE, whose foreground rules are S7's). `caller` is the sender's uid, for the permission rules of [`SendOptions`].
pub trait IntentSink: Send + Sync {
    /// `finished` = the sender's finishedReceiver: the broadcast is then ordered, its final result goes back to the calling process (PendingIntentRecord.sendInner :674-677).
    fn send_as(
        &self,
        intent: &Intent,
        uid: u32,
        user_id: i32,
        finished: Option<&Strong<dyn IIntentReceiver>>,
        options: &SendOptions,
        caller: u32,
    ) -> binder::Result<()>;
    /// `options.grant` goes to `uid` for a foreground start only (PendingIntentRecord :604-613).
    fn start_service_as(
        &self,
        intent: &Intent,
        uid: u32,
        user_id: i32,
        foreground: bool,
        options: &SendOptions,
        caller: u32,
    ) -> binder::Result<()>;
}

/// The permissions that let `caller` request a temp allowlist (any of them; a system caller holds all).
pub fn may_request_temp_allowlist(holds: impl Fn(&str) -> bool) -> bool {
    TEMP_ALLOWLIST_PERMISSIONS.iter().any(|p| holds(p))
}

/// What startActivityIntentSender hands PendingIntentRecord.sendInner besides the record (ATMS :1319-1355).
pub struct ActivityFill<'a> {
    /// the sender's fill-in intent
    pub fill_in: Option<&'a Intent>,
    /// its resolved type
    pub resolved_type: Option<&'a str>,
    pub flags_mask: i32,
    pub flags_values: i32,
}

/// An ACTIVITY record's send, ready to start: the creator (`uid`, `package`: the identity the start runs as) and the intent filled in.
pub struct ActivitySend {
    pub package: String,
    pub uid: u32,
    pub user_id: i32,
    pub intent: Intent,
    pub resolved_type: Option<String>,
    /// the sent intents array's length (getActivities when above 1)
    pub intents: usize,
}

/// [`PendingIntents::take_activity`]'s answer.
pub enum ActivityTake {
    /// no such record: START_CANCELED
    Cancelled,
    /// a record of another kind: sent as that kind
    OtherKind,
    Activity(Box<ActivitySend>),
}

/// A record as [`PendingIntents::info`] reports it.
pub struct RecordInfo {
    pub package: String,
    pub uid: u32,
    pub flags: i32,
    pub r#type: i32,
}

/// The records, under one lock, and the broadcast path a sent record goes through.
pub struct PendingIntents {
    table: Mutex<PendingIntentTable<SpIBinder, Intent>>,
    sink: Arc<dyn IntentSink>,
}

impl PendingIntents {
    pub fn new(sink: Arc<dyn IntentSink>) -> Self {
        PendingIntents {
            table: Mutex::new(PendingIntentTable::default()),
            sink,
        }
    }

    fn lock(&self) -> MutexGuard<'_, PendingIntentTable<SpIBinder, Intent>> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// getIntentSender (PendingIntentController.java:120-195) for `key`, with the flags as the caller sent them. `intent` is the request intent (the last of the sent array, PendingIntentRecord.java:160); an equal record keeps the one it was created with.
    pub fn get_or_create(
        &self,
        mut key: Key<SpIBinder>,
        uid: u32,
        flags: i32,
        intent: Option<Intent>,
        intents: usize,
    ) -> binder::Result<Option<Strong<dyn IIntentSender>>> {
        key.flags = flags & !LOOKUP_FLAGS;
        let request = intent.clone();
        let lookup = Lookup {
            no_create: flags & FLAG_NO_CREATE != 0,
            cancel_current: flags & FLAG_CANCEL_CURRENT != 0,
        };
        let sent = Sent {
            r#type: key.r#type,
            flags: key.flags,
            uid,
            user_id: key.user_id,
            intent,
            sink: Arc::clone(&self.sink),
        };
        let binder = {
            let mut table = self.lock();
            let mut made = false;
            let binder = table.get_or_create(key, uid, lookup, || {
                made = true;
                new_binder(sent)
            });
            if let (true, Some(b)) = (made, &binder) {
                table.set_request(b, request, intents);
            }
            binder
        };
        Ok(binder
            .map(|b| b.into_interface::<dyn IIntentSender>())
            .transpose()?)
    }

    /// The record whose binder is `binder` (its key's package, flags and type, and its creator uid); None when this service holds no such record.
    pub fn info(&self, binder: &SpIBinder) -> Option<RecordInfo> {
        self.lock().find(binder).map(|r| RecordInfo {
            package: r.key.package.clone(),
            uid: r.uid,
            flags: r.key.flags,
            r#type: r.key.r#type,
        })
    }

    /// PendingIntentRecord.sendInner (:465-560) for an ACTIVITY record, up to the start: START_CANCELED once cancelled, a ONE_SHOT record cancelled by this send, the request intent filled in
    /// (a mutable record only: Intent.fillIn with the record's flags, the resolved type kept unless the data changed, flagsMask less IMMUTABLE_FLAGS applied to the flags). A local binder
    /// that is no record is a cancelled one; the caller refused a remote binder (not a PendingIntentRecord) before. Another kind: [`ActivityTake::OtherKind`], nothing claimed (the caller sends it as that kind, [`Self::send_with_result`]).
    pub fn take_activity(&self, binder: &SpIBinder, fill: ActivityFill<'_>) -> ActivityTake {
        let mut table = self.lock();
        let Some(record) = table.find(binder) else {
            return ActivityTake::Cancelled;
        };
        if record.key.r#type != INTENT_SENDER_ACTIVITY {
            return ActivityTake::OtherKind;
        }
        let flags = record.key.flags;
        let mut intent = record.request.clone().unwrap_or_default();
        let mut resolved_type = record.key.resolved_type.clone();
        let (package, uid, user_id, intents) = (
            record.key.package.clone(),
            record.uid,
            record.key.user_id,
            record.intents,
        );
        if flags & FLAG_IMMUTABLE == 0 {
            if let Some(filling) = fill.fill_in
                && fill_in(&mut intent, filling, flags) & FILL_IN_DATA != 0
            {
                resolved_type = fill.resolved_type.map(str::to_owned);
            }
            let mask = fill.flags_mask & !IMMUTABLE_FLAGS;
            intent.flags = (intent.flags & !mask) | (fill.flags_values & mask);
        }
        if flags & FLAG_ONE_SHOT != 0 {
            table.remove(binder);
        }
        ActivityTake::Activity(Box::new(ActivitySend {
            package,
            uid,
            user_id,
            intent,
            resolved_type,
            intents,
        }))
    }

    /// ActivityManagerService.sendIntentSender (:5585-5665). A record: PendingIntentRecord.sendWithResult, START_CANCELED once it is cancelled. An IIntentSender of an app's own: it is sent the
    /// intent (ACTION_MAIN for none) without the finishedReceiver, which is told at once.
    pub fn send_with_result(
        &self,
        target: &Strong<dyn IIntentSender>,
        request: SendRequest<'_>,
    ) -> binder::Result<i32> {
        let binder = target.as_binder();
        let SendRequest {
            code,
            intent,
            resolved_type,
            allowlist_token,
            finished,
            required_permission,
            options,
        } = request;
        if binder.is_remote() {
            let main = Intent {
                action: Some("android.intent.action.MAIN".to_owned()),
                ..Intent::default()
            };
            let intent = intent.unwrap_or(&main);
            // AOSP swallows the RemoteException of a dead target
            if target
                .r#send(
                    code,
                    Some(intent),
                    resolved_type,
                    None,
                    None,
                    required_permission,
                    options,
                )
                .is_err()
            {
                atl_diag::answered(INTERFACE, "send to an app's own sender failed");
            }
            if let Some(finished) = finished
                && finished
                    .r#performReceive(Some(intent), 0, None, None, false, false, 0)
                    .is_err()
            {
                atl_diag::answered(INTERFACE, "finishedReceiver gone");
            }
            return Ok(START_SUCCESS);
        }
        {
            let mut table = self.lock();
            let Some(flags) = table.find(&binder).map(|r| r.key.flags) else {
                return Ok(START_CANCELED);
            };
            if flags & FLAG_ONE_SHOT != 0 {
                table.remove(&binder);
            }
        }
        target.r#send(
            code,
            intent,
            resolved_type,
            allowlist_token,
            finished,
            required_permission,
            options,
        )?;
        Ok(START_SUCCESS)
    }

    /// Cancels the record whose binder is `binder`; no such record, nothing.
    pub fn cancel(&self, binder: &SpIBinder) {
        self.lock().remove(binder);
    }

    /// IntentSender.sendIntent from the services themselves (RollbackManagerService's sendFailure): [`Self::send_with_result`] of `intent` with the services as the caller, as [`send_in_process`].
    pub(crate) fn send_from_system(
        &self,
        target: &SpIBinder,
        intent: &Intent,
    ) -> binder::Result<()> {
        let sender = target.clone().into_interface::<dyn IIntentSender>()?;
        let _own = OwnCall::enter();
        self.send_with_result(
            &sender,
            SendRequest {
                code: 0,
                intent: Some(intent),
                resolved_type: None,
                allowlist_token: None,
                finished: None,
                required_permission: None,
                options: None,
            },
        )?;
        Ok(())
    }
}

/// The arguments of one send, as IIntentSender.send takes them.
pub struct SendRequest<'a> {
    pub code: i32,
    pub intent: Option<&'a Intent>,
    pub resolved_type: Option<&'a str>,
    pub allowlist_token: Option<&'a SpIBinder>,
    pub finished: Option<&'a Strong<dyn IIntentReceiver>>,
    pub required_permission: Option<&'a str>,
    pub options: Option<&'a Bundle>,
}

/// Intent.fillIn: `other`'s parts go where `into` has none, or where `flags` lets them overwrite; the component and selector only with their flag. Flags are added up, and `into`'s extras win over `other`'s.
/// Returns the FILL_IN_* bits of what changed (ClipData is not modelled).
fn fill_in(into: &mut Intent, other: &Intent, flags: i32) -> i32 {
    let may = |absent: bool, flag: i32| absent || flags & flag != 0;
    let mut changes = 0;
    if other.action.is_some() && may(into.action.is_none(), FILL_IN_ACTION) {
        into.action.clone_from(&other.action);
        changes |= FILL_IN_ACTION;
    }
    let mut copied_uris = false;
    if (other.data.is_some() || other.r#type.is_some())
        && may(into.data.is_none() && into.r#type.is_none(), FILL_IN_DATA)
    {
        into.data.clone_from(&other.data);
        into.r#type.clone_from(&other.r#type);
        copied_uris = true;
        changes |= FILL_IN_DATA;
    }
    if other.identifier.is_some() && may(into.identifier.is_none(), FILL_IN_IDENTIFIER) {
        into.identifier.clone_from(&other.identifier);
        changes |= FILL_IN_IDENTIFIER;
    }
    if !other.categories.is_empty() && may(into.categories.is_empty(), FILL_IN_CATEGORIES) {
        into.categories.clone_from(&other.categories);
        changes |= FILL_IN_CATEGORIES;
    }
    if other.package.is_some()
        && may(into.package.is_none(), FILL_IN_PACKAGE)
        && into.selector.is_none()
    {
        into.package.clone_from(&other.package);
        changes |= FILL_IN_PACKAGE;
    }
    if other.selector.is_some() && flags & FILL_IN_SELECTOR != 0 && into.package.is_none() {
        into.selector.clone_from(&other.selector);
        changes |= FILL_IN_SELECTOR;
    }
    if other.component.is_some() && flags & FILL_IN_COMPONENT != 0 {
        into.component.clone_from(&other.component);
        changes |= FILL_IN_COMPONENT;
    }
    into.flags |= other.flags;
    into.extended_flags |= other.extended_flags;
    if other.source_bounds.is_some() && may(into.source_bounds.is_none(), FILL_IN_SOURCE_BOUNDS) {
        into.source_bounds.clone_from(&other.source_bounds);
        changes |= FILL_IN_SOURCE_BOUNDS;
    }
    if let Some(theirs) = &other.extras {
        let mut merged = theirs.clone();
        match into.extras.as_ref().map(|mine| merged.put_all(mine)) {
            // AOSP logs a Bundle it cannot unparcel and keeps its own extras
            Some(Err(_)) => {
                atl_diag::answered(INTERFACE, "fill-in extras unreadable");
            }
            _ => {
                into.extras = Some(merged);
                copied_uris = true;
            }
        }
    }
    // UserHandle.USER_CURRENT: no hint
    if copied_uris && into.content_user_hint == -2 && other.content_user_hint != -2 {
        into.content_user_hint = other.content_user_hint;
    }
    changes
}

/// PendingIntent.send from the services themselves (AlarmManagerService's mPendingIntent.send) on the record's `operation` binder, with `options` as the Bundle.
/// The caller is SYSTEM_UID: the services' own thread runs no transaction, and ATL's process uid is the desktop user's, not necessarily SYSTEM_UID.
pub fn send_in_process(operation: &SpIBinder, options: &Bundle) -> binder::Result<()> {
    let sender = operation.clone().into_interface::<dyn IIntentSender>()?;
    let _own = OwnCall::enter();
    sender.r#send(0, None, None, None, None, None, Some(options))
}

/// Holds OWN_CALL for one send. Drop restores the previous value, so an error return and an unwinding panic clear it as well.
struct OwnCall(bool);

impl OwnCall {
    fn enter() -> Self {
        Self(OWN_CALL.replace(true))
    }
}

impl Drop for OwnCall {
    fn drop(&mut self) {
        OWN_CALL.set(self.0);
    }
}

/// What a record sends: its kind, creator uid, user, request intent and the broadcast path.
struct Sent {
    r#type: i32,
    flags: i32,
    uid: u32,
    user_id: i32,
    intent: Option<Intent>,
    sink: Arc<dyn IntentSink>,
}

/// The IIntentSender a record is handed out as: send (module doc).
struct Sender(Sent);

impl Interface for Sender {}

impl IIntentSender for Sender {
    fn r#send(
        &self,
        _code: i32,
        intent: Option<&Intent>,
        _resolved_type: Option<&str>,
        _whitelist_token: Option<&SpIBinder>,
        finished_receiver: Option<&Strong<dyn IIntentReceiver>>,
        _required_permission: Option<&str>,
        options: Option<&Bundle>,
    ) -> binder::Result<()> {
        let sent = &self.0;
        let kind = sent.r#type;
        if !matches!(
            kind,
            INTENT_SENDER_BROADCAST | INTENT_SENDER_SERVICE | INTENT_SENDER_FOREGROUND_SERVICE
        ) {
            atl_diag::refused(INTERFACE, "send (kind not modelled)");
            return Err(binder::StatusCode::UNKNOWN_TRANSACTION.into());
        }
        let caller = if OWN_CALL.get() {
            SYSTEM_UID
        } else {
            ThreadState::get_calling_uid()
        };
        let options = SendOptions::read(options);
        let mut request = sent.intent.clone().unwrap_or_default();
        if sent.flags & FLAG_IMMUTABLE == 0
            && let Some(intent) = intent
        {
            fill_in(&mut request, intent, sent.flags);
        }
        let request = &request;
        if kind == INTENT_SENDER_BROADCAST {
            // BroadcastController :2158-2168, via PendingIntentRecord :579-580
            if options.alarm && caller != SYSTEM_UID {
                atl_diag::refused(INTERFACE, "send (alarm flag from a non-system caller)");
                return Err(Status::new_exception_str(
                    ExceptionCode::SECURITY,
                    Some("Non-system callers may not flag broadcasts as alarm".to_owned()),
                ));
            }
            sent.sink.send_as(
                request,
                sent.uid,
                sent.user_id,
                finished_receiver,
                &options,
                caller,
            )
        } else {
            let foreground = kind == INTENT_SENDER_FOREGROUND_SERVICE;
            sent.sink.start_service_as(
                request,
                sent.uid,
                sent.user_id,
                foreground,
                &options,
                caller,
            )?;
            // a service start reports no result of its own: the finishedReceiver is told at once (sendInner's sendFinish)
            if let Some(finished) = finished_receiver
                && finished
                    .r#performReceive(Some(request), 0, None, None, false, false, sent.user_id)
                    .is_err()
            {
                atl_diag::answered(INTERFACE, "finishedReceiver gone");
            }
            Ok(())
        }
    }
}

/// A new record's binder.
fn new_binder(sent: Sent) -> SpIBinder {
    BnIntentSender::new_binder(Sender(sent), BinderFeatures::default()).as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent(
        action: Option<&str>,
        data: Option<&str>,
        package: Option<&str>,
        flags: i32,
    ) -> Intent {
        Intent {
            action: action.map(str::to_owned),
            data: data.map(str::to_owned),
            package: package.map(str::to_owned),
            flags,
            ..Intent::default()
        }
    }

    #[test]
    fn fill_in_takes_only_what_is_missing() {
        let mut base = intent(Some("a.BASE"), None, None, 0x10);
        let other = intent(Some("a.SENT"), Some("content://x"), Some("p.sent"), 0x20);
        fill_in(&mut base, &other, 0);
        assert_eq!(base.action.as_deref(), Some("a.BASE"));
        assert_eq!(base.data.as_deref(), Some("content://x"));
        assert_eq!(base.package.as_deref(), Some("p.sent"));
        assert_eq!(base.flags, 0x30);
    }

    #[test]
    fn fill_in_overwrites_what_its_flags_name() {
        let mut base = intent(Some("a.BASE"), Some("content://base"), None, 0);
        let other = intent(Some("a.SENT"), Some("content://x"), None, 0);
        fill_in(&mut base, &other, FILL_IN_ACTION);
        assert_eq!(base.action.as_deref(), Some("a.SENT"));
        assert_eq!(base.data.as_deref(), Some("content://base"));
    }

    /// Expected values from PendingIntent.java:478-493 and its EnabledSince(34); bits 25 MUTABLE, 24 ALLOW_UNSAFE, 26 IMMUTABLE, 29 NO_CREATE.
    #[test]
    fn mutable_implicit_is_refused_from_target_34() {
        let implicit = intent(Some("a.ACT"), None, None, 0);
        let refused = |flags: i32, i: &Intent, sdk| {
            refuse_mutable_implicit(INTENT_SENDER_BROADCAST, flags, i, "p.app", Some(sdk)).is_some()
        };
        let mutable = 1 << 25;
        assert!(refused(mutable, &implicit, 34));
        assert!(!refused(mutable, &implicit, 33));
        assert!(!refused(mutable, &intent(None, None, Some("p.app"), 0), 34));
        let explicit = Intent {
            component: Some(Default::default()),
            ..Intent::default()
        };
        assert!(!refused(mutable, &explicit, 34));
        assert!(!refused(1 << 26, &implicit, 34));
        assert!(!refused(mutable | 1 << 29, &implicit, 34));
        assert!(!refused(mutable | 1 << 24, &implicit, 34));
        let result_kind = INTENT_SENDER_ACTIVITY_RESULT;
        assert!(
            refuse_mutable_implicit(result_kind, mutable, &implicit, "p.app", Some(34)).is_none()
        );
    }
}
