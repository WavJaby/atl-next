// SPDX-License-Identifier: AGPL-3.0-or-later
//! The headless pointer (M3 slice 5, sub-gate c): a script (atld `--headless-pointer`, delivered as `ro.atl.headless.pointer`) injected once the first frame reached the compositor.
//! Items are `kind:x,y` separated by spaces, kind `down`, `move` or `up`, positions in physical pixels, or `wait:MS` (the rest goes in that much later). UI mode runs the script from its first present (run-apk `--pointer`).
//! The script's events and a desktop window's both reach the input thread with their Task; the publisher on the app window's input channel (the server end the UI agent's INPUT_SERVER hands over) turns them into MotionEvents (converter-only [`spawn`]).
//! The publisher is not Send: the input thread owns it and takes the channels and the first-frame signal in order.

use std::collections::BTreeMap;
#[cfg(feature = "converter")]
use std::os::fd::OwnedFd;
use std::os::fd::{AsFd, BorrowedFd};

#[cfg(feature = "converter")]
use atl_platform_ui::InputEvent;
use atl_platform_ui::{PhysPoint, PointerButton, PointerPhase};
#[cfg(feature = "converter")]
use binder::SpIBinder;
use rustix::event::PollFlags;

/// One scripted step: the phase and the position it happens at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Pointer(PointerPhase, PhysPoint),
    /// `wait:MS`: the steps after it go in this much later (run-apk interactions: a tap, then the next once the UI answered).
    Wait(std::time::Duration),
    /// `focus:in` / `focus:out`: the desktop toplevel becomes active or not (headless has no toplevel, so no window has focus and keys are dropped until this).
    Focus(bool),
    /// `key-down:CODE` / `key-up:CODE`: a physical key, Linux input event code (KEY_LEFT = 105).
    Key(bool, u32),
}

/// What the input thread takes: a window's input channel (token + server end, from the UI agent) or its removal, an event, or the first frame reaching the compositor.
#[cfg(feature = "converter")]
pub enum Message {
    Window {
        /// The Task the window is in.
        task: i32,
        token: SpIBinder,
        fd: OwnedFd,
    },
    /// The window of this channel token was removed (WMS removeWindow): its channel is dropped.
    WindowRemoved(SpIBinder),
    /// The window manager's list of this process's windows of a Task, bottom to top, by channel token ([`Windows::set_windows`]).
    Windows {
        task: i32,
        windows: Vec<(SpIBinder, WindowInfo)>,
    },
    /// This Task's first frame: the script runs on it.
    FirstFrame(i32),
    /// An event of this Task's desktop window (its `on_events`), or a scripted one.
    Event(i32, InputEvent),
}

/// WindowManager.LayoutParams flags InputDispatcher acts on (WMS hands them over as WindowInfo inputConfig NOT_FOCUSABLE / NOT_TOUCHABLE).
pub const FLAG_NOT_FOCUSABLE: i32 = 0x8;
pub const FLAG_NOT_TOUCHABLE: i32 = 0x10;
pub const FLAG_NOT_TOUCH_MODAL: i32 = 0x20;
pub const FLAG_WATCH_OUTSIDE_TOUCH: i32 = 0x40000;

/// A window's frame in its Task, `[left, right)` x `[top, bottom)` (WindowInfo.frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Frame {
    /// InputDispatcher windowAcceptsTouchAt: floor the point, right and bottom edges outside.
    fn contains(&self, (x, y): (f32, f32)) -> bool {
        let (x, y) = (x.floor() as i32, y.floor() as i32);
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }
}

/// What the window manager says of one window (AOSP's WindowInfo): its LayoutParams flags, frame in the Task, whether it shows, and the rects (from the frame's origin) that replace the frame as its
/// touchable region (setInsets).
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub flags: i32,
    pub frame: Frame,
    pub visible: bool,
    pub touchable: Option<Vec<Frame>>,
}

impl WindowInfo {
    /// InputDispatcher windowAcceptsTouchAt over WindowState.getSurfaceTouchableRegion: an invisible or NOT_TOUCHABLE window takes nothing; a touch modal one (neither NOT_FOCUSABLE nor
    /// NOT_TOUCH_MODAL) takes every point of the Task but what a given region cuts out of its frame; any other its frame, or the region.
    fn accepts(&self, at: (f32, f32)) -> bool {
        if !self.visible || self.flags & FLAG_NOT_TOUCHABLE != 0 {
            return false;
        }
        let modal = self.flags & (FLAG_NOT_FOCUSABLE | FLAG_NOT_TOUCH_MODAL) == 0;
        let in_frame = self.frame.contains(at);
        match &self.touchable {
            None => modal || in_frame,
            Some(rects) => {
                let local = (at.0 - self.frame.left as f32, at.1 - self.frame.top as f32);
                let in_region = rects.iter().any(|r| r.contains(local));
                if modal {
                    !in_frame || in_region
                } else {
                    in_region
                }
            }
        }
    }
}

/// One Task's input windows, bottom to top, each by its channel key `K` with its channel `C` and its [`WindowInfo`] (None until a window list names it), and the open pointer gesture's window:
/// the part of AOSP's InputDispatcher that picks a window. The order is the window manager's ([`Windows::set_windows`]). Touched window = topmost that [`WindowInfo::accepts`] the point.
/// Focus (InputDispatcher's focused window, delivered as InputChannel focus events -> ViewRootImpl windowFocusChanged): while the desktop toplevel is active, the topmost visible window without
/// FLAG_NOT_FOCUSABLE; none otherwise. A window is not visible before its first relayout (WindowState.canReceiveKeys): told earlier, ViewRootImpl may handle it before its first traversal attaches the
/// decor, and InputMethodManager then serves no view and starts no input.
pub struct Windows<K, C> {
    list: Vec<(K, C, Option<WindowInfo>)>,
    gesture: Option<K>,
    /// The window last told it has focus.
    focused: Option<K>,
}

impl<K, C> Default for Windows<K, C> {
    fn default() -> Self {
        Self {
            list: Vec::new(),
            gesture: None,
            focused: None,
        }
    }
}

impl<K: PartialEq + Clone, C> Windows<K, C> {
    /// `key`'s channel is held from now on (a key added again replaces its old channel); no list names it yet.
    pub fn add(&mut self, key: K, channel: C) {
        self.remove(&key);
        self.list.push((key, channel, None));
    }

    /// The window manager's list, bottom to top: the held channels take its order and info; one it does not name loses its info.
    pub fn set_windows(&mut self, windows: &[(K, WindowInfo)]) {
        let mut ordered = Vec::with_capacity(self.list.len());
        for (key, info) in windows {
            if let Some(at) = self.list.iter().position(|(k, ..)| k == key) {
                let (k, c, _) = self.list.remove(at);
                ordered.push((k, c, Some(info.clone())));
            }
        }
        for (_, _, info) in &mut self.list {
            *info = None;
        }
        self.list.append(&mut ordered);
    }

    /// The watching windows above the gesture's window, each with its origin: they get ACTION_OUTSIDE for a new gesture's DOWN (InputDispatcher findOutsideTargets; those below the touched window
    /// get nothing). Empty without a gesture window.
    pub fn outside_targets(&self) -> Vec<(K, (i32, i32))> {
        let Some(touched) = self
            .gesture
            .as_ref()
            .and_then(|key| self.list.iter().position(|(k, ..)| k == key))
        else {
            return Vec::new();
        };
        self.list[touched + 1..]
            .iter()
            .filter_map(|(k, _, info)| {
                let info = info.as_ref()?;
                (info.visible && info.flags & FLAG_WATCH_OUTSIDE_TOUCH != 0)
                    .then(|| (k.clone(), (info.frame.left, info.frame.top)))
            })
            .collect()
    }

    /// Drops `key`'s channel; true when it was held. A gesture on it stays open with no window: its remaining events are dropped (InputDispatcher drops a stream whose touched window is gone).
    pub fn remove(&mut self, key: &K) -> bool {
        let before = self.list.len();
        self.list.retain(|(k, ..)| k != key);
        before != self.list.len()
    }

    /// The focus events owed since the last call, in order: the old window loses focus, then the new one gains it. `active`: the Task's desktop toplevel is the active one.
    /// An event for a window whose channel is gone is still listed; [`Windows::channel`] then finds none.
    pub fn focus_changes(&mut self, active: bool) -> Vec<(K, bool)> {
        let want = if active {
            self.list
                .iter()
                .rev()
                .find(|(_, _, info)| {
                    info.as_ref()
                        .is_some_and(|i| i.visible && i.flags & FLAG_NOT_FOCUSABLE == 0)
                })
                .map(|(k, ..)| k.clone())
        } else {
            None
        };
        if want == self.focused {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(old) = self.focused.take() {
            out.push((old, false));
        }
        if let Some(new) = want.clone() {
            out.push((new, true));
        }
        self.focused = want;
        out
    }

    /// A window has focus.
    pub fn has_focus(&self) -> bool {
        self.focused.is_some()
    }

    /// The focused window's key and channel (keys go there), if one is focused and still held.
    pub fn focused_channel(&mut self) -> Option<(K, &mut C)> {
        let key = self.focused.clone()?;
        self.channel(&key).map(|c| (key, c))
    }

    /// `key`'s channel is held.
    pub fn holds(&self, key: &K) -> bool {
        self.list.iter().any(|(k, ..)| k == key)
    }

    /// The channel of `key`, if held.
    pub fn channel(&mut self, key: &K) -> Option<&mut C> {
        self.list
            .iter_mut()
            .find(|(k, ..)| k == key)
            .map(|(_, c, ..)| c)
    }

    /// The window of a pointer event, given whether a gesture (button held, swipe going) was open before it: without one the event starts a gesture (or is a hover or wheel) and goes to the top window,
    /// which the gesture keeps until it ends (InputDispatcher's TouchState: later windows do not take a stream already going). `at` = the event's point in the Task. Also returns the window's origin, what its events are translated by.
    pub fn pointer_target(
        &mut self,
        in_gesture: bool,
        at: (f32, f32),
    ) -> Option<(&K, &mut C, (i32, i32))> {
        if !in_gesture {
            self.gesture = self.top_at(at);
        }
        let key = self.gesture.clone()?;
        self.window(&key)
    }

    /// The window of a wheel: the one under it, whatever gesture another device holds open (InputDispatcher: ACTION_SCROLL starts a new target).
    pub fn scroll_target(&mut self, at: (f32, f32)) -> Option<(&K, &mut C, (i32, i32))> {
        let key = self.top_at(at)?;
        self.window(&key)
    }

    fn top_at(&self, at: (f32, f32)) -> Option<K> {
        self.list
            .iter()
            .rev()
            .find(|(_, _, info)| info.as_ref().is_some_and(|i| i.accepts(at)))
            .map(|(k, ..)| k.clone())
    }

    /// `key`'s entry with the window's origin, what its events are translated by.
    fn window(&mut self, key: &K) -> Option<(&K, &mut C, (i32, i32))> {
        self.list
            .iter_mut()
            .find(|(k, ..)| k == key)
            .map(|(k, c, info)| {
                let origin = info
                    .as_ref()
                    .map_or((0, 0), |i| (i.frame.left, i.frame.top));
                (&*k, c, origin)
            })
    }
}

impl<K, C: AsFd> Windows<K, C> {
    /// Each held channel's key and fd, in add order: the input loop polls them ([`wake::InputReceiver::wait`]).
    pub fn channel_fds(&self) -> impl Iterator<Item = (&K, BorrowedFd<'_>)> {
        self.list.iter().map(|(k, c, ..)| (k, c.as_fd()))
    }
}

/// The app's input windows by Task, each Task in a desktop toplevel of its own, and the Task whose toplevel is active. A Task's entry is made at its first window. A channel key names one window whatever its Task,
/// so the calls that have only a key look in every Task.
pub struct TaskWindows<K, C> {
    tasks: BTreeMap<i32, Windows<K, C>>,
    active: Option<i32>,
}

impl<K, C> Default for TaskWindows<K, C> {
    fn default() -> Self {
        Self {
            tasks: BTreeMap::new(),
            active: None,
        }
    }
}

impl<K: PartialEq + Clone, C> TaskWindows<K, C> {
    /// [`Windows::add`] in `task`; a key another Task holds leaves it.
    pub fn add(&mut self, task: i32, key: K, channel: C) {
        self.remove(&key);
        self.tasks.entry(task).or_default().add(key, channel);
    }

    /// [`Windows::set_windows`] of `task`.
    pub fn set_windows(&mut self, task: i32, windows: &[(K, WindowInfo)]) {
        if let Some(t) = self.tasks.get_mut(&task) {
            t.set_windows(windows);
        }
    }

    /// [`Windows::outside_targets`] of `task`.
    pub fn outside_targets(&self, task: i32) -> Vec<(K, (i32, i32))> {
        self.tasks
            .get(&task)
            .map_or_else(Vec::new, Windows::outside_targets)
    }

    /// [`Windows::remove`].
    pub fn remove(&mut self, key: &K) -> bool {
        self.tasks.values_mut().any(|w| w.remove(key))
    }

    /// [`Windows::holds`].
    pub fn holds(&self, key: &K) -> bool {
        self.tasks.values().any(|w| w.holds(key))
    }

    /// [`Windows::channel`].
    pub fn channel(&mut self, key: &K) -> Option<&mut C> {
        self.tasks.values_mut().find_map(|w| w.channel(key))
    }

    /// The Task that stops being the active one when `task`'s toplevel reports `active`: `task` itself going inactive, or another Task when this one becomes active.
    /// None when no Task does. Two toplevels report on their own, so the old one's inactive may come after the new one's active: it then changes nothing.
    pub fn deactivated_by(&self, task: i32, active: bool) -> Option<i32> {
        self.active.filter(|&a| (a == task) != active)
    }

    /// Whether a Task's toplevel is the active one.
    pub fn in_front(&self) -> bool {
        self.active.is_some()
    }

    /// `task`'s desktop toplevel became active (`true`) or not.
    pub fn set_active(&mut self, task: i32, active: bool) {
        if active {
            self.active = Some(task);
        } else if self.active == Some(task) {
            self.active = None;
        }
    }

    /// The focus events owed since the last call, over every Task: the windows losing focus first, then the one gaining it. Called after every add, frame, remove and [`TaskWindows::set_active`], so a window added later gets the current state replayed.
    pub fn focus_changes(&mut self) -> Vec<(K, bool)> {
        let active = self.active;
        let mut changes: Vec<(K, bool)> = self
            .tasks
            .iter_mut()
            .flat_map(|(&task, w)| w.focus_changes(active == Some(task)))
            .collect();
        changes.sort_by_key(|&(_, gains)| gains);
        changes
    }

    /// A window has focus.
    pub fn has_focus(&self) -> bool {
        self.tasks.values().any(Windows::has_focus)
    }

    /// [`Windows::focused_channel`] of `task`: none while another Task's toplevel is the active one.
    pub fn focused_channel(&mut self, task: i32) -> Option<(K, &mut C)> {
        self.tasks.get_mut(&task)?.focused_channel()
    }

    /// [`Windows::pointer_target`] in `task`; `in_gesture` is that Task's.
    pub fn pointer_target(
        &mut self,
        task: i32,
        in_gesture: bool,
        at: (f32, f32),
    ) -> Option<(&K, &mut C, (i32, i32))> {
        self.tasks.get_mut(&task)?.pointer_target(in_gesture, at)
    }

    /// [`Windows::scroll_target`] in `task`.
    pub fn scroll_target(&mut self, task: i32, at: (f32, f32)) -> Option<(&K, &mut C, (i32, i32))> {
        self.tasks.get_mut(&task)?.scroll_target(at)
    }
}

impl<K: PartialEq + Clone, C: AsFd> TaskWindows<K, C> {
    /// [`Windows::channel_fds`] of every Task.
    pub fn channel_fds(&self) -> impl Iterator<Item = (&K, BorrowedFd<'_>)> {
        self.tasks.values().flat_map(Windows::channel_fds)
    }
}

/// The channels of one poll round: a readable one is drained by `finished` with its key (false: the channel is broken), and one that hung up, failed or broke is removed.
/// A key the windows no longer hold is skipped. True when a window was removed, so the focus may have moved.
pub fn settle<K: PartialEq + Clone, C>(
    windows: &mut TaskWindows<K, C>,
    channels: &[(K, PollFlags)],
    mut finished: impl FnMut(&K, &mut C) -> bool,
) -> bool {
    let mut removed = false;
    for (key, revents) in channels {
        let drained = if revents.contains(PollFlags::IN) {
            match windows.channel(key) {
                Some(channel) => finished(key, channel),
                None => continue,
            }
        } else {
            true
        };
        if !drained || revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
            removed |= windows.remove(key);
        }
    }
    removed
}

/// The script's steps, in order. A bad item (kind, shape, non-finite position) refuses the whole script; an empty script has no steps.
pub fn parse_script(script: &str) -> Result<Vec<Step>, String> {
    script
        .split_whitespace()
        .map(|item| {
            let (kind, at) = item
                .split_once(':')
                .ok_or_else(|| format!("script item {item:?}: want kind:x,y"))?;
            if kind == "wait" {
                let ms = at
                    .parse::<u64>()
                    .map_err(|_| format!("script item {item:?}: want wait:MS"))?;
                return Ok(Step::Wait(std::time::Duration::from_millis(ms)));
            }
            if kind == "focus" {
                return match at {
                    "in" => Ok(Step::Focus(true)),
                    "out" => Ok(Step::Focus(false)),
                    _ => Err(format!("script item {item:?}: want focus:in or focus:out")),
                };
            }
            if kind == "key-down" || kind == "key-up" {
                let code = at
                    .parse::<u32>()
                    .map_err(|_| format!("script item {item:?}: want {kind}:CODE"))?;
                return Ok(Step::Key(kind == "key-down", code));
            }
            let (x, y) = at
                .split_once(',')
                .ok_or_else(|| format!("script item {item:?}: want kind:x,y"))?;
            let phase = match kind {
                "down" => PointerPhase::Down(PointerButton::Primary),
                "move" => PointerPhase::Move,
                "up" => PointerPhase::Up(PointerButton::Primary),
                _ => {
                    return Err(format!(
                        "script item {item:?}: kind is down, move, up, wait, focus, key-down or key-up"
                    ));
                }
            };
            let coord = |v: &str| {
                v.parse::<f64>()
                    .ok()
                    .filter(|c| c.is_finite())
                    .ok_or_else(|| format!("script item {item:?}: {v:?} is no finite number"))
            };
            Ok(Step::Pointer(
                phase,
                PhysPoint {
                    x: coord(x)?,
                    y: coord(y)?,
                },
            ))
        })
        .collect()
}

pub mod fallback;
pub mod key;
pub mod pointer;
pub mod touch;
pub mod wake;

pub use wake::InputSender;

#[cfg(feature = "converter")]
pub use publish::spawn;

/// Converter-only: the publisher (AOSP InputPublisher over the channel) and the thread that owns it.
#[cfg(feature = "converter")]
mod publish {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;
    use std::thread;

    use crate::overlay::{self, Action};
    use crate::tilt::{SharedTilt, Tilt};
    use atl_libinput::{KeyCharacterMap, KeyEvent, KeyLayoutMap, MotionEvent, Pointer, Publisher};
    use atl_platform_ui::{InputEvent, PointerEvent, PointerPhase, TouchPhase};
    use binder::SpIBinder;

    use super::fallback::Fallbacks;
    use super::key::{self, Key};
    use super::pointer::{self, Motion};
    use super::touch;
    use super::wake::{self, InputReceiver, InputSender};
    use super::{Message, Step, TaskWindows, settle};

    /// The default display.
    const DISPLAY_ID: i32 = 0;
    /// The channel's name in AOSP's logs.
    const CHANNEL: &str = "atl-headless-pointer";

    /// AOSP's key layout of a keyboard with no own files (KeyMap::load's Generic fallback), where the environment links it.
    const KEY_LAYOUT: &str = atl_android_paths::SYSTEM_GENERIC_KEY_LAYOUT;

    /// `k` as the KeyEvent numbered `seq`.
    fn key_event(k: &Key, seq: u32) -> KeyEvent {
        KeyEvent {
            seq,
            event_id: i32::try_from(seq).unwrap_or(i32::MAX),
            device_id: k.device_id,
            source: k.source,
            display_id: DISPLAY_ID,
            action: k.action,
            flags: k.flags,
            key_code: k.key_code,
            scan_code: k.scan_code,
            meta_state: k.meta_state,
            repeat_count: k.repeat_count,
            down_time: k.down_ns,
            event_time: k.time_ns,
        }
    }

    /// `m` as the MotionEvent numbered `seq` with the keyboard's `meta_state`. Coordinates stay the Task's; the transform takes them to the window at `origin` (WindowInfo.transform), getRawX keeps the Task's.
    fn motion(m: &Motion, seq: u32, meta_state: i32, origin: (i32, i32)) -> MotionEvent {
        MotionEvent {
            seq,
            event_id: i32::try_from(seq).unwrap_or(i32::MAX),
            device_id: m.device_id,
            source: m.source,
            display_id: DISPLAY_ID,
            action: m.action,
            action_button: m.action_button,
            flags: m.flags,
            edge_flags: 0,
            meta_state,
            button_state: m.button_state,
            classification: m.classification,
            transform: [1.0, 0.0, 0.0, 1.0, -(origin.0 as f32), -(origin.1 as f32)],
            raw_transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            x_precision: 1.0,
            y_precision: 1.0,
            // a mouse hit-tests at the cursor (MotionEvent.getXDispatchLocation); its NaN check is `!=`, always true, so NaN hits no child
            x_cursor: m.cursor.x as f32,
            y_cursor: m.cursor.y as f32,
            down_time: m.down_ns,
            event_time: m.time_ns,
            pointers: m
                .pointers
                .iter()
                .map(|p| Pointer {
                    id: p.id,
                    tool_type: p.tool_type,
                    x: p.at.x as f32,
                    y: p.at.y as f32,
                    axes: p.axes.clone(),
                })
                .collect(),
        }
    }

    /// The seq after `last`. InputPublisher refuses seq 0 (BAD_VALUE, InputTransport.cpp publishMotionEvent), which lost the gesture's DOWN: 0 is skipped, first and on wrap.
    fn next_seq(last: u32) -> u32 {
        last.wrapping_add(1).max(1)
    }

    /// AOSP's `DEAD_OBJECT` (= `-EPIPE`, utils/Errors.h): InputPublisher's status when the window's end of the channel is closed.
    const DEAD_OBJECT: i32 = -32;

    /// One Task's pointing devices: each toplevel has its own pointer position, fingers and open gesture.
    #[derive(Default)]
    struct Pointing {
        pointer: pointer::Pointer,
        touch: touch::Touch,
        /// Used while [`State::mouse_touch`] is on.
        mouse_finger: touch::MouseFinger,
    }

    /// The dispatch state: the windows' publishers by Task and channel token, each Task's pointing devices, the one keyboard and its layout (None: Generic.kl not loadable, keys dropped), the last seq.
    #[derive(Default)]
    struct State {
        windows: RefCell<TaskWindows<SpIBinder, Publisher>>,
        pointing: RefCell<BTreeMap<i32, Pointing>>,
        keys: RefCell<key::Keys>,
        layout: Option<KeyLayoutMap>,
        seq: Cell<u32>,
        /// The key tilt (`ro.atl.tilt`), shared with its injector thread, which it wakes when the tilt turns due; None: off.
        tilt: Option<Arc<SharedTilt>>,
        /// The left button is one finger (`ro.atl.desktop-input` mouse-touch); false: the mouse is only a mouse.
        mouse_touch: bool,
        /// The dispatcher's fallback keys for keys a window finished unhandled.
        fallbacks: RefCell<Fallbacks<SpIBinder>>,
        /// Each device's key map, as the input service serves it (None: not served; that device's keys get no fallback), fetched at its first unhandled key.
        maps: RefCell<HashMap<i32, Option<KeyCharacterMap>>>,
        /// The debug overlay's chord (overlay.rs): its keys are recognised and swallowed before the keyboard's translation.
        chord: RefCell<overlay::Chord>,
    }

    /// Device `device_id`'s key map from the services (compositor registry KEY_MAP: the input service's map, Parcel form): the map the app's `KeyEvent.getKeyCharacterMap()` reads, so both of AOSP's fallback points see one map, desktop overlay included.
    fn fetch_map(device_id: i32) -> Option<KeyCharacterMap> {
        let bytes = crate::start::key_map(device_id)
            .inspect_err(|err| {
                tracing::warn!("input: {err}; device {device_id} keys get no fallback")
            })
            .ok()?;
        if bytes.is_empty() {
            tracing::warn!("input: device {device_id} has no key map; no fallback");
            return None;
        }
        KeyCharacterMap::from_parcel(&bytes)
            .inspect_err(|err| tracing::warn!("input: device {device_id} key map: {err:?}"))
            .ok()
    }

    /// The fallback (keycode, meta) of `key_code` with `meta_state` in device `device_id`'s map (KeyCharacterMap::getFallbackAction).
    fn fallback_action(
        state: &State,
        device_id: i32,
        key_code: i32,
        meta_state: i32,
    ) -> Option<(i32, i32)> {
        let mut maps = state.maps.borrow_mut();
        maps.entry(device_id)
            .or_insert_with(|| fetch_map(device_id))
            .as_ref()?
            .fallback_action(key_code, meta_state)
    }

    /// The diag api key of key events published to a window's channel (the platform side counts what reached it: `atl-platform-ui: count key.*`).
    const KEY_API: &str = "InputChannel.publishKeyEvent";

    /// Publishes `k` to `publisher` (window `token`) as the next seq, recorded for its fallback. False when publishing failed.
    fn publish_key(state: &State, token: &SpIBinder, publisher: &mut Publisher, k: &Key) -> bool {
        let seq = next_seq(state.seq.get());
        state.seq.set(seq);
        if let Err(err) = publisher.publish_key(&key_event(k, seq)) {
            tracing::warn!("input: publishing key {seq}: {err:?}");
            return false;
        }
        if k.flags & super::fallback::FLAG_FALLBACK != 0 {
            tracing::info!(
                "input: fallback key seq {seq} action {} code {} flags {:#x}",
                k.action,
                k.key_code,
                k.flags
            );
        }
        state.fallbacks.borrow_mut().published(token, seq, *k);
        atl_diag::count(atl_diag::SENT, KEY_API, None);
        true
    }

    /// Runs `f` on the tilt, when on.
    fn with_tilt(state: &State, f: impl FnOnce(&mut Tilt)) {
        if let Some(t) = &state.tilt {
            t.update(f);
        }
    }

    /// Publishes `keys` to `task`'s focused window (InputDispatcher sends keys to the focused window, none while the Task's desktop window is inactive).
    fn publish_keys(state: &State, task: i32, keys: &[Key]) {
        if keys.is_empty() {
            return;
        }
        let mut windows = state.windows.borrow_mut();
        let Some((token, publisher)) = windows.focused_channel(task) else {
            atl_diag::count(atl_diag::REFUSED, KEY_API, Some("no focused window"));
            tracing::warn!(
                "input: no focused window takes {} key(s), dropped",
                keys.len()
            );
            return;
        };
        for k in keys {
            if !publish_key(state, &token, publisher, k) {
                return;
            }
        }
    }

    /// Publishes the events of one platform event of `task`'s desktop window: keys to the Task's focused window, MotionEvents to its pointer's window ([`TaskWindows::pointer_target`]).
    /// A channel whose window end is closed is dropped (InputDispatcher::handleReceiveCallback: "unrecoverably broken" -> removeInputChannelLocked).
    fn publish(state: &State, task: i32, event: InputEvent) {
        if let InputEvent::Focus(active) = event {
            let loses = state.windows.borrow().deactivated_by(task, active);
            if let Some(old) = loses {
                // the window keeps its focus until its held keys are cancelled
                let cancels = state
                    .keys
                    .borrow_mut()
                    .cancel(atl_libinput::update_meta_state);
                publish_keys(state, old, &cancels);
            }
            state.windows.borrow_mut().set_active(task, active);
            // the app is in front while a window of it is the desktop's active one
            atl_thread_tier::set_front(state.windows.borrow().in_front());
            publish_focus(state);
            return;
        }
        if let InputEvent::Key(e) = event {
            // the chord is the desktop's, not the app's: its F12 never reaches the keyboard state or the app; Right Shift + F12 toggles the focused window's overlay
            match state.chord.borrow_mut().filter(e.down, e.scan_code) {
                Action::Pass => {}
                Action::Swallow => return,
                Action::Toggle => {
                    crate::ui_window::toggle_overlay(task);
                    return;
                }
            }
            let Some(layout) = &state.layout else {
                atl_diag::count(atl_diag::REFUSED, KEY_API, Some("no key layout"));
                return;
            };
            let map = |scan: u32| {
                layout
                    .map_key(i32::try_from(scan).ok()?)
                    .map(|(code, _)| code)
            };
            let k = state
                .keys
                .borrow_mut()
                .translate(e, map, atl_libinput::update_meta_state);
            // keys go both ways: the app gets them, and the tilt follows those its focused window got
            let focused = state.windows.borrow_mut().focused_channel(task).is_some();
            if focused {
                with_tilt(state, |t| {
                    if let Some(k) = &k {
                        t.key(k.key_code, k.action == key::ACTION_DOWN);
                    }
                });
            }
            publish_keys(state, task, k.as_slice());
            return;
        }
        // a new press resets what the last gesture left open, at its own window, before the press picks one
        if let InputEvent::Pointer(PointerEvent {
            phase: PointerPhase::Down(button),
            time_ns,
            ..
        }) = event
        {
            let ended = state
                .pointing
                .borrow_mut()
                .entry(task)
                .or_default()
                .pointer
                .end_for_press(button, time_ns);
            publish_ended(state, task, &ended);
        }
        let events = if state.mouse_touch {
            let mut pointing = state.pointing.borrow_mut();
            let p = pointing.entry(task).or_default();
            p.mouse_finger.adapt(event, p.touch.in_gesture())
        } else {
            vec![event]
        };
        for event in events {
            publish_motion_event(state, task, event);
        }
    }

    /// Publishes the events that close an unfinished gesture to its window.
    fn publish_ended(state: &State, task: i32, motions: &[Motion]) {
        if motions.is_empty() {
            return;
        }
        tracing::info!("input: a new press or contact ends an unfinished gesture");
        publish_motions(state, task, motions, true, state.keys.borrow().meta_state());
    }

    /// Publishes one pointer or touch event's MotionEvents (and a mouse button's keys).
    fn publish_motion_event(state: &State, task: i32, event: InputEvent) {
        let meta_state = state.keys.borrow().meta_state();
        if let InputEvent::Touch(e) = event
            && e.phase == TouchPhase::Down
        {
            let ended = {
                let mut pointing = state.pointing.borrow_mut();
                let p = pointing.entry(task).or_default();
                if p.touch.in_gesture() {
                    Vec::new()
                } else {
                    p.pointer.end_for_touch(e.time_ns)
                }
            };
            publish_ended(state, task, &ended);
        }
        let (in_gesture, motions) = {
            let mut pointing = state.pointing.borrow_mut();
            let p = pointing.entry(task).or_default();
            // one window holds every open gesture of a Task: InputDispatcher keeps a touched window per device, and all devices here start on the same top window
            let in_gesture = p.pointer.in_gesture() || p.touch.in_gesture();
            let motions = match event {
                InputEvent::Touch(e) => p.touch.translate(e),
                other => p.pointer.translate(other),
            };
            (in_gesture, motions)
        };
        // AOSP synthesizeButtonKeys: a back or forward button's DOWN goes before the event's motions, its UP after them
        let (downs, ups) = pointer::button_keys(&motions, meta_state);
        publish_keys(state, task, &downs);
        publish_motions(state, task, &motions, in_gesture, meta_state);
        publish_keys(state, task, &ups);
    }

    /// Publishes `motions` to the window of `task`'s pointer. Finished signals are read by the loop, when the channel is readable.
    fn publish_motions(
        state: &State,
        task: i32,
        motions: &[Motion],
        in_gesture: bool,
        meta_state: i32,
    ) {
        if motions.is_empty() {
            return;
        }
        let mut windows = state.windows.borrow_mut();
        let at = motions[0]
            .pointers
            .first()
            .map_or((0.0, 0.0), |p| (p.at.x as f32, p.at.y as f32));
        let wheel = motions[0].action == pointer::ACTION_SCROLL;
        let found = if wheel {
            windows.scroll_target(task, at).is_some()
        } else {
            windows.pointer_target(task, in_gesture, at).is_some()
        };
        if !found {
            drop_pointer_events(
                motions.len(),
                if in_gesture && !wheel {
                    "gesture held by a window that is gone"
                } else {
                    "no window under the pointer"
                },
            );
            return;
        }
        // a new gesture's DOWN: the watching windows above the touched one hear of it first (InputDispatcher adds the outside targets ahead of the foreground one; the app is one uid, so real coordinates)
        let down = motions
            .iter()
            .find(|m| !in_gesture && m.action == pointer::ACTION_DOWN);
        if let Some(down) = down {
            let outside = Motion {
                action: pointer::ACTION_OUTSIDE,
                ..down.clone()
            };
            for (token, origin) in windows.outside_targets(task) {
                let Some(publisher) = windows.channel(&token) else {
                    continue;
                };
                let seq = next_seq(state.seq.get());
                state.seq.set(seq);
                let event = motion(&outside, seq, meta_state, origin);
                log_motion(&event);
                if let Err(err) = publisher.publish_motion(&event) {
                    tracing::warn!("input: publishing event {seq}: {err:?}");
                }
            }
        }
        let target = if wheel {
            windows.scroll_target(task, at)
        } else {
            windows.pointer_target(task, true, at)
        };
        let Some((token, publisher, origin)) = target else {
            return;
        };
        for m in motions {
            let seq = next_seq(state.seq.get());
            state.seq.set(seq);
            let event = motion(m, seq, meta_state, origin);
            log_motion(&event);
            if let Err(err) = publisher.publish_motion(&event) {
                tracing::warn!("input: publishing event {seq}: {err:?}");
                if matches!(
                    err,
                    atl_libinput::Error::Status {
                        status: DEAD_OBJECT,
                        ..
                    }
                ) {
                    let token = token.clone();
                    windows.remove(&token);
                }
                return;
            }
        }
    }

    /// The diag api of pointer events that reach no window.
    const MOTION_API: &str = "InputChannel.publishMotionEvent";

    /// Counts and, at the first and each power-of-two count, logs dropped pointer events: the line a "clicks do nothing" report is read by.
    fn drop_pointer_events(events: usize, why: &str) {
        static DROPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        atl_diag::count(atl_diag::REFUSED, MOTION_API, Some(why));
        let n = DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::warn!("input: {events} pointer event(s) dropped: {why} (drop {n})");
        }
    }

    /// One DEBUG line per published MotionEvent: what the app's InputConsumer receives. No history field: an InputMessage carries one sample; the consumer's batching (consumeBatch -> MotionEvent.addSample) builds the history the app sees from consecutive MOVEs.
    /// MOVE and HOVER_MOVE come once per frame while a pointer moves: those log at the first and each power-of-two count (`moves <n>` line, M60 R2), every other action always.
    fn log_motion(e: &MotionEvent) {
        static MOVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let masked = e.action & 0xff;
        if masked == pointer::ACTION_MOVE || masked == pointer::ACTION_HOVER_MOVE {
            let n = MOVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if !n.is_power_of_two() {
                return;
            }
            tracing::debug!("input: motion moves {n}");
        }
        let pointers: Vec<String> = e
            .pointers
            .iter()
            .map(|p| format!("{}:tool{}@({:.1},{:.1})", p.id, p.tool_type, p.x, p.y))
            .collect();
        tracing::debug!(
            "input: motion seq {} action {:#x} button {:#x} buttons {:#x} source {:#x} pointers {} [{}] event {}ns down {}ns",
            e.seq,
            e.action,
            e.action_button,
            e.button_state,
            e.source,
            e.pointers.len(),
            pointers.join(" "),
            e.event_time,
            e.down_time,
        );
    }

    /// Reads the finished signals window `token`'s channel holds (receiveConsumerResponse until none); a key finished unhandled may send its fallback ([`Fallbacks::finished`]) on the same channel. False when a read fails: the loop then removes the channel,
    /// since a channel left readable with every read failing spins the loop. `Ok(None)` also covers a non-finished message; the next poll reports whatever is left.
    fn drain_finished(state: &State, token: &SpIBinder, publisher: &mut Publisher) -> bool {
        loop {
            match publisher.receive_finished() {
                Ok(Some(finished)) => {
                    tracing::debug!(
                        "input: finished seq {} handled {}",
                        finished.seq,
                        finished.handled
                    );
                    let decision = state.fallbacks.borrow_mut().finished(
                        token,
                        finished.seq,
                        finished.handled,
                        |device, code, meta| fallback_action(state, device, code, meta),
                    );
                    // not a key (a motion, a focus event): no decision
                    let Some(decision) = decision else {
                        continue;
                    };
                    if !finished.handled {
                        // logged before the decision's keys go out: one composer thread and log stream, so a Back for this key is published after this line;
                        // the absence fence of xtask-harness window/webview_overlay.rs. `fallback none`: the map gives the key no fallback.
                        let fallback = decision
                            .publish
                            .first()
                            .map_or_else(|| "none".to_owned(), |k| k.key_code.to_string());
                        tracing::info!(
                            "input: unhandled key seq {} action {} code {} fallback {fallback}",
                            finished.seq,
                            decision.key.action,
                            decision.key.key_code
                        );
                    }
                    for k in &decision.publish {
                        if !publish_key(state, token, publisher, k) {
                            break;
                        }
                    }
                }
                Ok(None) => return true,
                Err(err) => {
                    tracing::warn!("input: finished signal: {err:?}");
                    return false;
                }
            }
        }
    }

    /// Publishes the focus events owed ([`TaskWindows::focus_changes`]) to the windows still held; a window losing focus first gets the cancel of its held fallback keys. Drops the fallback state of windows no longer held (every removal path calls this).
    fn publish_focus(state: &State) {
        let mut windows = state.windows.borrow_mut();
        state
            .fallbacks
            .borrow_mut()
            .retain(|token| windows.holds(token));
        let changes = windows.focus_changes();
        if !changes.is_empty() {
            let focused = windows.has_focus();
            with_tilt(state, |t| t.focus(focused));
        }
        for (token, has_focus) in changes {
            let Some(publisher) = windows.channel(&token) else {
                continue;
            };
            if !has_focus {
                let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
                let time_ns = now.tv_sec * 1_000_000_000 + now.tv_nsec;
                let cancels = state.fallbacks.borrow_mut().focus_lost(&token, time_ns);
                for k in &cancels {
                    publish_key(state, &token, publisher, k);
                }
            }
            let seq = next_seq(state.seq.get());
            state.seq.set(seq);
            let event_id = i32::try_from(seq).unwrap_or(i32::MAX);
            match publisher.publish_focus(seq, event_id, has_focus) {
                Ok(()) => tracing::info!("input: focus {has_focus} published (seq {seq})"),
                Err(err) => tracing::warn!("input: publishing focus {has_focus}: {err:?}"),
            }
        }
    }

    /// The input thread: takes each window's channel, and at the first frame starts the script. The publisher stays on this thread (it is not Send).
    /// A turn waits on the wake end and every window's channel, with no timeout. It settles the channels first: the round polled them as they were, and a Window message handled before them could replace a hung-up channel under its key.
    fn dispatch(
        rx: InputReceiver<Message>,
        tx: InputSender<Message>,
        mut script: Vec<Step>,
        tilt: Option<Arc<SharedTilt>>,
        mouse_touch: bool,
    ) {
        let layout = KeyLayoutMap::load(KEY_LAYOUT)
            .inspect_err(|err| {
                tracing::warn!("input: key layout {KEY_LAYOUT}: {err:?}; keys dropped")
            })
            .ok();
        let state = State {
            layout,
            tilt,
            mouse_touch,
            ..State::default()
        };
        loop {
            let round = {
                let windows = state.windows.borrow();
                let channels: Vec<_> = windows
                    .channel_fds()
                    .map(|(key, fd)| (key.clone(), fd))
                    .collect();
                rx.wait(&channels, None)
            };
            let round = match round {
                Ok(round) => round,
                Err(err) => {
                    tracing::error!("input: wait: {err}; the input thread ends");
                    return;
                }
            };
            if settle(
                &mut state.windows.borrow_mut(),
                &round.channels,
                |token, publisher| drain_finished(&state, token, publisher),
            ) {
                publish_focus(&state);
            }
            if !round.wake {
                continue;
            }
            rx.ack();
            for message in rx.try_iter() {
                match message {
                    Message::Window { task, token, fd } => match Publisher::new(fd, CHANNEL) {
                        Ok(publisher) => {
                            let mut windows = state.windows.borrow_mut();
                            windows.add(task, token, publisher);
                            drop(windows);
                            publish_focus(&state);
                        }
                        // the app's window gets no input: counted under the call that sent the channel (atl-services-wire ui_agent INPUT_SERVER)
                        Err(err) => {
                            atl_diag::count(
                                atl_diag::REFUSED,
                                "IUiAgent.INPUT_SERVER",
                                Some(&format!("{err:?}")),
                            );
                        }
                    },
                    Message::WindowRemoved(token) => {
                        state.windows.borrow_mut().remove(&token);
                        publish_focus(&state);
                    }
                    Message::Windows { task, windows } => {
                        state.windows.borrow_mut().set_windows(task, &windows);
                        publish_focus(&state);
                    }
                    Message::Event(task, event) => publish(&state, task, event),
                    // once: the script's events come back as Message::Event from its own thread, so a wait never holds up the channels a later window brings
                    Message::FirstFrame(task) if !script.is_empty() => {
                        let steps = std::mem::take(&mut script);
                        let tx = tx.clone();
                        let run = move || {
                            for step in steps {
                                // input times are CLOCK_MONOTONIC ns (PointerEvent::time_ns)
                                let now =
                                    rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
                                let time_ns = now.tv_sec * 1_000_000_000 + now.tv_nsec;
                                let event = match step {
                                    Step::Wait(d) => {
                                        thread::sleep(d);
                                        continue;
                                    }
                                    Step::Pointer(phase, position) => {
                                        InputEvent::Pointer(PointerEvent {
                                            phase,
                                            position,
                                            time_ns,
                                        })
                                    }
                                    Step::Focus(active) => InputEvent::Focus(active),
                                    Step::Key(down, scan_code) => {
                                        InputEvent::Key(atl_platform_ui::KeyEvent {
                                            down,
                                            scan_code,
                                            locks: Default::default(),
                                            time_ns,
                                        })
                                    }
                                };
                                if tx.send(Message::Event(task, event)).is_err() {
                                    return;
                                }
                            }
                        };
                        if let Err(err) = thread::Builder::new()
                            .name("atl-input-script".to_owned())
                            .spawn(run)
                        {
                            tracing::warn!("input: script thread: {err}");
                        }
                    }
                    Message::FirstFrame(_) => {}
                }
            }
        }
    }

    /// Starts the input thread with `script` (empty: nothing injected, channels still taken). The sender takes each window's channel and the first frame.
    /// `wake_enabled` false is the deliberate-failure break (start.rs BREAK_INPUT_NO_WAKE): sends queue but never wake the loop.
    /// `tilt`: the key tilt the keys and focus drive (its injector runs on its own thread). `mouse_touch`: the left button is one finger ([`touch::MouseFinger`]).
    pub fn spawn(
        script: Vec<Step>,
        wake_enabled: bool,
        tilt: Option<Arc<SharedTilt>>,
        mouse_touch: bool,
    ) -> Result<InputSender<Message>, String> {
        let (tx, rx) = wake::channel(wake_enabled).map_err(|e| format!("input wake pair: {e}"))?;
        // the thread's own sender (for the script's events) keeps its loop open for the process's life; it ends with the process, as before
        let own = tx.clone();
        thread::Builder::new()
            .name("atl-input".to_owned())
            .spawn(move || dispatch(rx, own, script, tilt, mouse_touch))
            .map_err(|e| format!("input thread: {e}"))?;
        Ok(tx)
    }

    #[cfg(test)]
    mod tests {
        use atl_platform_ui::PhysPoint;

        use super::*;

        /// 0 is InputPublisher's refused seq: the first event and the wrap both land on 1.
        #[test]
        fn seq_is_never_zero() {
            assert_eq!((next_seq(0), next_seq(1), next_seq(u32::MAX)), (1, 2, 1));
        }

        /// A finger at (260, 340), cursor (250, 300), at 7 ms, the gesture down at 5 ms, as event 3: every field of the translation passes through, times become ns.
        #[test]
        fn motion_carries_the_translation() {
            let m = Motion {
                device_id: 4,
                action: 1,
                action_button: 0,
                button_state: 0,
                flags: 0x8,
                classification: 3,
                source: 0x2002,
                pointers: vec![pointer::MotionPointer {
                    id: 0,
                    tool_type: 1,
                    at: PhysPoint { x: 260.0, y: 340.0 },
                    axes: vec![(2, 0.0)],
                }],
                cursor: PhysPoint { x: 250.0, y: 300.0 },
                down_ns: 5,
                time_ns: 7,
            };
            // AMETA_SHIFT_ON | AMETA_SHIFT_LEFT_ON (android/input.h): the keyboard's meta state rides on the motion
            let m = motion(&m, 3, 0x41, (600, 390));
            assert_eq!(m.meta_state, 0x41);
            assert_eq!(
                (
                    m.seq,
                    m.device_id,
                    m.action,
                    m.source,
                    m.flags,
                    m.classification
                ),
                (3, 4, 1, 0x2002, 0x8, 3)
            );
            assert_eq!((m.x_cursor, m.y_cursor), (250.0, 300.0));
            assert_eq!(
                m.pointers,
                vec![Pointer {
                    id: 0,
                    tool_type: 1,
                    x: 260.0,
                    y: 340.0,
                    axes: vec![(2, 0.0)]
                }]
            );
            // a window at (600, 390): getX is the point less the origin, getRawX the point
            assert_eq!(m.transform, [1.0, 0.0, 0.0, 1.0, -600.0, -390.0]);
            assert_eq!(m.raw_transform, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
            // platform times are already AOSP's ns: passed through unchanged
            assert_eq!((m.down_time, m.event_time), (5, 7));
        }
    }
}

#[cfg(test)]
mod tests {
    impl<K: PartialEq + Clone, C> Windows<K, C> {
        /// A channel on top with `flags`, not yet laid out.
        fn add_flags(&mut self, key: K, channel: C, flags: i32) {
            self.add(key, channel);
            if let Some(window) = self.list.last_mut() {
                window.2 = Some(WindowInfo {
                    flags,
                    frame: Frame {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    },
                    visible: false,
                    touchable: None,
                });
            }
        }

        /// `key`'s window laid out at `frame`.
        fn set_frame(&mut self, key: &K, frame: Frame) {
            for (k, _, info) in &mut self.list {
                if k == key
                    && let Some(info) = info
                {
                    info.frame = frame;
                    info.visible = true;
                }
            }
        }
    }

    impl<K: PartialEq + Clone, C> TaskWindows<K, C> {
        fn add_flags(&mut self, task: i32, key: K, channel: C, flags: i32) {
            self.remove(&key);
            self.tasks
                .entry(task)
                .or_default()
                .add_flags(key, channel, flags);
        }

        fn set_frame(&mut self, key: &K, frame: Frame) {
            for windows in self.tasks.values_mut() {
                windows.set_frame(key, frame);
            }
        }
    }

    use std::os::fd::OwnedFd;
    use std::thread;
    use std::time::Duration;

    use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
    use rustix::time::Timespec;

    use super::*;

    /// A non-modal popup takes only points in its frame, right and bottom edges out (windowAcceptsTouchAt); a modal window takes any point; origins come with the target.
    #[test]
    fn touch_hit_test_follows_frames() {
        let frame = |left, top, right, bottom| Frame {
            left,
            top,
            right,
            bottom,
        };
        let mut w: Windows<u32, ()> = Windows::default();
        w.add_flags(1, (), 0);
        w.set_frame(&1, frame(0, 0, 400, 300));
        w.add_flags(2, (), FLAG_NOT_TOUCH_MODAL);
        w.set_frame(&2, frame(100, 50, 200, 150));
        let hit =
            |w: &mut Windows<u32, ()>, at| w.pointer_target(false, at).map(|(k, _, o)| (*k, o));
        assert_eq!(hit(&mut w, (100.0, 50.0)), Some((2, (100, 50))));
        assert_eq!(hit(&mut w, (199.9, 149.9)), Some((2, (100, 50))));
        assert_eq!(hit(&mut w, (200.0, 100.0)), Some((1, (0, 0))));
        assert_eq!(hit(&mut w, (150.0, 150.0)), Some((1, (0, 0))));
        w.add_flags(3, (), 0);
        w.set_frame(&3, frame(100, 50, 200, 150));
        assert_eq!(hit(&mut w, (10.0, 10.0)), Some((3, (100, 50))));
    }

    /// The script's items in order: kinds, positions and phases as written; a bad item refuses the whole script; an empty script has no steps.
    #[test]
    fn parse_script_reads_the_items_in_order() {
        let want = vec![
            Step::Pointer(
                PointerPhase::Down(PointerButton::Primary),
                PhysPoint { x: 200.0, y: 300.0 },
            ),
            Step::Pointer(PointerPhase::Move, PhysPoint { x: 260.0, y: 340.0 }),
            Step::Wait(std::time::Duration::from_millis(1500)),
            Step::Pointer(
                PointerPhase::Up(PointerButton::Primary),
                PhysPoint { x: 260.0, y: 340.0 },
            ),
        ];
        assert_eq!(
            parse_script("down:200,300 move:260,340 wait:1500 up:260,340"),
            Ok(want)
        );
        assert_eq!(parse_script(""), Ok(Vec::new()));
        for bad in [
            "tap:1,2",
            "down:1",
            "down:1,nan",
            "down:a,2",
            "wait:-1",
            "wait:1.5",
        ] {
            assert!(parse_script(bad).is_err(), "{bad}");
        }
    }

    /// Main (1) opens a second window (2) and closes it: events go to 2 while it is on top, to 1 again after its removal (the Calculator History bug: the last-added channel kept every event).
    /// A gesture keeps the window it started on when another window comes up mid-gesture, and is dropped (no window) when its window goes.
    #[test]
    fn windows_route_to_the_top_and_keep_a_gesture() {
        let mut w = Windows::<u32, &str>::default();
        assert!(w.pointer_target(false, (0.0, 0.0)).is_none());
        w.add_flags(1, "main", 0);
        w.set_frame(&1, LAID_OUT);
        w.add_flags(2, "history", 0);
        w.set_frame(&2, LAID_OUT);
        assert_eq!(
            w.pointer_target(false, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(2)
        );
        assert!(w.remove(&2));
        assert!(!w.remove(&2));
        assert_eq!(
            w.pointer_target(false, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(1)
        );
        // press on 1 (no gesture before), 3 comes up, the move with the button held stays on 1
        assert_eq!(
            w.pointer_target(false, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(1)
        );
        w.add_flags(3, "dialog", 0);
        w.set_frame(&3, LAID_OUT);
        assert_eq!(
            w.pointer_target(true, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(1)
        );
        // a wheel goes to the window under it and leaves the gesture where it is
        assert_eq!(w.scroll_target((0.0, 0.0)).map(|(k, ..)| *k), Some(3));
        assert_eq!(
            w.pointer_target(true, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(1)
        );
        // the gesture's window goes: the rest of the gesture has no window; the next gesture starts on the top
        w.remove(&1);
        assert!(w.pointer_target(true, (0.0, 0.0)).is_none());
        assert_eq!(
            w.pointer_target(false, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(3)
        );
    }

    /// A window's frame after its first relayout; focus needs one, its size does not matter.
    const LAID_OUT: Frame = Frame {
        left: 0,
        top: 0,
        right: 480,
        bottom: 300,
    };

    /// Focus waits for the window's first relayout (canReceiveKeys: mViewVisibility VISIBLE); until then the window below keeps it.
    #[test]
    fn focus_waits_for_the_first_frame() {
        let mut w = Windows::<u32, &str>::default();
        w.add_flags(1, "main", 0);
        assert!(w.focus_changes(true).is_empty());
        w.set_frame(&1, LAID_OUT);
        assert_eq!(w.focus_changes(true), [(1, true)]);
        w.add_flags(2, "second", 0);
        assert!(w.focus_changes(true).is_empty());
        w.set_frame(&2, LAID_OUT);
        assert_eq!(w.focus_changes(true), [(1, false), (2, true)]);
        // a later relayout changes nothing
        w.set_frame(&2, LAID_OUT);
        assert!(w.focus_changes(true).is_empty());
    }

    /// Focus goes to the top laid-out window only while the desktop window is active: replayed to a window added later, moved when the top changes, taken (false) on deactivation.
    #[test]
    fn focus_follows_the_top_window_while_active() {
        let mut w = Windows::<u32, &str>::default();
        w.add_flags(1, "main", 0);
        w.set_frame(&1, LAID_OUT);
        assert!(w.focus_changes(false).is_empty());
        assert_eq!(w.focus_changes(true), [(1, true)]);
        assert!(w.focus_changes(true).is_empty());
        w.add_flags(2, "second", 0);
        w.set_frame(&2, LAID_OUT);
        assert_eq!(w.focus_changes(true), [(1, false), (2, true)]);
        w.remove(&2);
        assert_eq!(w.focus_changes(true), [(2, false), (1, true)]);
        assert_eq!(w.focus_changes(false), [(1, false)]);
        w.remove(&1);
        assert!(w.focus_changes(true).is_empty());
        w.add_flags(3, "late", 0);
        w.set_frame(&3, LAID_OUT);
        assert_eq!(w.focus_changes(true), [(3, true)]);
    }

    /// The window list's order, not the order of channels, decides; a window it does not name takes nothing. Outside a 100x50 frame at (100, 50): a NOT_FOCUSABLE window is not modal, an invisible one
    /// takes nothing, a region cuts into a modal frame and replaces a non-modal one, and only watching windows above the touched one hear ACTION_OUTSIDE.
    #[test]
    fn the_window_list_orders_and_shapes_the_targets() {
        let at = |left, top, right, bottom| Frame {
            left,
            top,
            right,
            bottom,
        };
        let info = |flags, frame| WindowInfo {
            flags,
            frame,
            visible: true,
            touchable: None,
        };
        let main = info(0, at(0, 0, 480, 300));
        let small = at(100, 50, 200, 100);
        let mut w = Windows::<u32, ()>::default();
        for key in [1, 2, 3] {
            w.add(key, ());
        }
        let target = |w: &mut Windows<u32, ()>, point| {
            let key = w.pointer_target(false, point).map(|(k, ..)| *k);
            (key, w.outside_targets())
        };
        let popup = info(FLAG_NOT_FOCUSABLE | FLAG_WATCH_OUTSIDE_TOUCH, small);
        // channel 2 on top of 1; 3 is not listed
        w.set_windows(&[(1, main.clone()), (2, popup.clone())]);
        assert_eq!(
            target(&mut w, (10.0, 10.0)),
            (Some(1), vec![(2, (100, 50))])
        );
        assert_eq!(target(&mut w, (150.0, 60.0)), (Some(2), vec![]));
        assert_eq!(w.focus_changes(true), [(1, true)]);
        // a watching window below the touched one hears nothing
        w.set_windows(&[(2, popup.clone()), (1, main.clone())]);
        assert_eq!(target(&mut w, (10.0, 10.0)), (Some(1), vec![]));
        let hidden = WindowInfo {
            visible: false,
            ..info(0, small)
        };
        w.set_windows(&[(1, main.clone()), (2, hidden)]);
        assert_eq!(target(&mut w, (150.0, 60.0)), (Some(1), vec![]));
        // the region is from the frame's origin: (0, 0)-(1, 1) is the point (100, 50)
        let corner = |flags| WindowInfo {
            touchable: Some(vec![at(0, 0, 1, 1)]),
            ..info(flags, small)
        };
        w.set_windows(&[(1, main.clone()), (2, corner(0))]);
        assert_eq!(target(&mut w, (150.0, 60.0)).0, Some(1));
        assert_eq!(target(&mut w, (100.0, 50.0)).0, Some(2));
        assert_eq!(target(&mut w, (10.0, 10.0)).0, Some(2));
        w.set_windows(&[(1, main), (2, corner(FLAG_NOT_TOUCH_MODAL))]);
        assert_eq!(target(&mut w, (100.0, 50.0)).0, Some(2));
        assert_eq!(target(&mut w, (10.0, 10.0)).0, Some(1));
    }

    /// A toast (FLAG_NOT_TOUCHABLE | FLAG_NOT_FOCUSABLE, as Toast's TN lays it out) on top of the activity window takes neither the pointer nor the focus; they stay with the window below.
    #[test]
    fn a_toast_takes_neither_touch_nor_focus() {
        let mut w = Windows::<u32, &str>::default();
        w.add_flags(1, "main", 0);
        w.set_frame(&1, LAID_OUT);
        assert_eq!(w.focus_changes(true), [(1, true)]);
        w.add_flags(2, "toast", FLAG_NOT_TOUCHABLE | FLAG_NOT_FOCUSABLE);
        w.set_frame(&2, LAID_OUT);
        assert!(w.focus_changes(true).is_empty());
        assert_eq!(
            w.pointer_target(false, (0.0, 0.0)).map(|(k, ..)| *k),
            Some(1)
        );
        w.remove(&1);
        assert_eq!(w.focus_changes(true), [(1, false)]);
        assert!(w.pointer_target(false, (0.0, 0.0)).is_none());
    }

    /// Task 1 with window 10, Task 2 with window 20, both laid out; Task 1's toplevel is active and 10 was told it has focus.
    fn two_tasks() -> TaskWindows<u32, &'static str> {
        let mut w = TaskWindows::default();
        w.add_flags(1, 10, "first", 0);
        w.add_flags(2, 20, "second", 0);
        w.set_frame(&10, LAID_OUT);
        w.set_frame(&20, LAID_OUT);
        w.set_active(1, true);
        assert_eq!(w.focus_changes(), [(10, true)]);
        w
    }

    /// An event goes to a window of its own Task: a pointer to that Task's top window, a key to its focused one, and to no window when the Task has none.
    #[test]
    fn an_event_stays_in_its_task() {
        let mut w = two_tasks();
        let hit = |w: &mut TaskWindows<u32, &str>, task, in_gesture| {
            w.pointer_target(task, in_gesture, (5.0, 5.0))
                .map(|(k, ..)| *k)
        };
        assert_eq!(hit(&mut w, 1, false), Some(10));
        assert_eq!(hit(&mut w, 2, false), Some(20));
        // each Task keeps its own gesture
        assert_eq!(hit(&mut w, 1, true), Some(10));
        assert_eq!(w.focused_channel(1).map(|(k, _)| k), Some(10));
        assert!(
            w.focused_channel(2).is_none(),
            "Task 2 is not active: its key goes nowhere"
        );
        assert!(w.remove(&20));
        assert!(hit(&mut w, 2, false).is_none());
        assert!(hit(&mut w, 3, false).is_none());
    }

    /// Task 1's toplevel is active and Task 2's becomes so: Task 1's window loses focus first, then Task 2's gains it, whichever number is lower.
    #[test]
    fn focus_leaves_one_task_before_it_enters_the_other() {
        let mut w = two_tasks();
        assert_eq!(w.deactivated_by(2, true), Some(1));
        w.set_active(2, true);
        assert_eq!(w.focus_changes(), [(10, false), (20, true)]);
        assert_eq!(w.deactivated_by(1, true), Some(2));
        w.set_active(1, true);
        assert_eq!(w.focus_changes(), [(20, false), (10, true)]);
    }

    /// Task 1's inactive report comes after Task 2's active one: Task 2 stays active and no held key is cancelled. Task 2's own report ends it.
    #[test]
    fn a_late_focus_out_leaves_the_other_task_active() {
        let mut w = two_tasks();
        w.set_active(2, true);
        w.focus_changes();
        assert_eq!(w.deactivated_by(1, false), None);
        w.set_active(1, false);
        assert!(w.focus_changes().is_empty());
        assert_eq!(w.focused_channel(2).map(|(k, _)| k), Some(20));
        assert_eq!(w.deactivated_by(2, false), Some(2));
        w.set_active(2, false);
        assert_eq!(w.focus_changes(), [(20, false)]);
    }

    /// A channel hangs up while the loop waits: the round reports only that channel, settle removes its window and keeps the other, and a message sent afterwards still wakes the loop.
    #[test]
    fn a_hung_up_channel_is_removed_mid_wait() {
        let pair = || {
            socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
                None,
            )
            .expect("socket pair")
        };
        let (kept, _kept_peer) = pair();
        let (gone, gone_peer) = pair();
        // in two Tasks: the loop waits on every Task's channels
        let mut windows = TaskWindows::<u32, OwnedFd>::default();
        windows.add(1, 1, kept);
        windows.add(2, 2, gone);
        let (tx, rx) = wake::channel::<u32>(true).expect("wake pair");
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            drop(gone_peer);
        });
        let channels: Vec<_> = windows.channel_fds().map(|(key, fd)| (*key, fd)).collect();
        let round = rx.wait(&channels, None).expect("wait");
        drop(channels);
        assert!(!round.wake);
        assert_eq!(round.channels.len(), 1);
        assert_eq!(round.channels[0].0, 2);
        assert!(round.channels[0].1.contains(PollFlags::HUP));
        assert!(settle(&mut windows, &round.channels, |_, _| true));
        assert!(windows.channel(&1).is_some());
        assert!(windows.channel(&2).is_none());
        tx.send(7).expect("queue");
        let bound = Timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        let round = rx.wait::<u32>(&[], Some(&bound)).expect("wait");
        assert!(round.wake);
        rx.ack();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [7]);
        closer.join().expect("closer");
    }
}
