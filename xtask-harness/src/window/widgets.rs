// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `widgets` of `xtask test window`: the widget fixture (xtask-harness/testdata/widgets, real resources under the Material theme) in UI mode, checked from the fixture's log lines.
//! The probe presses the header bar (where GTK draws one: not on a tiling or decorating compositor), then taps the Button and the EditText, hovers, turns the wheel and swipes the touchpad over the ListView, and drags it, at the fixture's own rectangles shifted by the content origin the platform logs (the proxy injects surface points).
//! Sub-gates ([`checks`]): probe (every injection got its answer), layout (geometry from the XML), text (the fixture's settled software frame is the first picture's digest, so the text is in the capture),
//! header (the press reached the client, no touch reached Android), click, focus, window (the second activity the focus starts and finishes leaves input on Main), hover, wheel, swipe (fake finger + fling), list (the drag), readback (the last picture is the fixture's final frame and differs from the first),
//! presents (more than 2 scenes), cadence (the frame callbacks while the list redraws, as the frames stage),
//! idle (no fixture frame callback over IDLE_WINDOW after the settle), resume (the tap after the idle window draws a frame callback).
//! Stage `mouse-touch` (window.rs `Stage::MouseTouch`) runs this fixture with `with_mouse_touch()` and one mouse drag on the list: [`drive_mouse_touch`], judged by [`mouse_touch_checks`].
//! What `idle` proves: the app requests no frame while nothing is injected. It does not observe the composer's clock: the composer logs nothing while it is parked, so whether the clock parks is not directly observed here.

use std::path::Path;
use std::time::Duration;

use atl_services_types::display_model::DisplayModel;
use std::sync::Mutex;

use atl_services_types::input_devices;

use super::capture;
use super::{
    ACK_WAIT, BTN_LEFT, Checks, Liveness, Rate, await_presented, cadence_timed, content_origin,
    content_to_surface, line_timed, seen_at,
};
use crate::composer::word;
use crate::nested_wayland::{GATE_OUTPUT, Output};
use crate::starvation::{Budget, Timed};
use crate::wait::{Miss, Wait, until, within};
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy, TouchAction, input_time_ms};

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/widgets";
/// The fixture's first-frame line, after which it takes taps (`first` exists for `changed`).
const SOFTWARE_LINE: &str = "AtlWindow: software frame";
/// The fixture's line after the cadence run: the picture the last one must show.
const FINAL_LINE: &str = "AtlWindow: final frame";
/// The fixture's lines around its second window (activity .Second, started by the EditText's focus; `closed` once Main is back and Second's window is gone).
const SECOND_SHOWN: &str = "AtlWindow: window second shown";
pub(super) const SECOND_CLOSED: &str = "AtlWindow: window second closed";
/// A surface point in the header bar: below the shadow's 12 px, above the content's origin (as the gtk stage's chrome press).
const HEADER_POINT: (f64, f64) = (100.0, 20.0);
/// How long a fixture line may take after the injection that should cause it.
const LINE_WAIT: Duration = Duration::from_secs(5);
/// The run's nested output, smaller than the gates' (as Android's display: NestedCompositor::display, like every nested stage): the cadence gate needs a compositor that keeps the display rate, and a large window costs it per frame (WSLg paced a full-size window at about half the rate: vkcube 31 ms frame callbacks at 1308x875, 17 ms at 640x400; labwc headless composites with pixman, also per pixel).
/// It holds the opening window (3/4 of each side, 480x300) plus its client-side chrome.
pub const OUTPUT: Output = Output {
    width: 640,
    height: 400,
    ..GATE_OUTPUT
};

/// A tap's injections: enter, press, release.
const HEADER_ACTIONS: u32 = 3;
/// The list drag: DRAG_PX up in SCROLL_STEPS motions.
const DRAG_PX: f64 = 200.0;
const SCROLL_STEPS: u32 = 10;
/// The expected geometry from the layout XML: `android:padding="16dp"`, the list's `android:layout_height="200dp"`.
const PADDING_DP: f32 = 16.0;
const LIST_DP: f32 = 200.0;
/// The hover over the list: moved this far from the list's centre, in surface pixels.
const HOVER_PX: f64 = 4.0;
/// The wheel: notches down. 5 notches x AbsListView's 64dp vertical scroll factor (ViewConfiguration config_verticalScrollFactor) scrolls several rows, far enough that the swipe back up and its fling stay below the top.
const WHEEL_NOTCHES: i32 = 5;
/// The touchpad swipe toward the top: SWIPE_STEPS axis events of SWIPE_STEP_PX each, SWIPE_STEP_MS apart (600 px/s: above Android's minimum fling velocity of 50dp/s, ViewConfiguration MINIMUM_FLING_VELOCITY), then the fingers lift.
const SWIPE_STEPS: u32 = 6;
const SWIPE_STEP_PX: f64 = 6.0;
const SWIPE_STEP_MS: u64 = 10;
/// How long the swipe's fling may run before the list is idle again.
const FLING_WAIT: Duration = Duration::from_secs(5);
/// The idle window: after the settle (in-flight frames land before `from`), nothing is injected for IDLE_WINDOW, then the Button's tap (RESUME_CLICK, Main.java) wakes the app.
/// IDLE_WINDOW is one second: 60 periods at 60 Hz; the checks count periods at the display's rate.
const IDLE_SETTLE: Duration = Duration::from_millis(250);
const IDLE_WINDOW: Duration = Duration::from_secs(1);
/// The fixture's lines at the resume tap (Main.java RESUME_CLICK, postResumeFrame) and every frame callback line it logs.
const RESUME_CLICK_LINE: &str = "AtlWindow: click count=3";
const RESUME_LINE: &str = "AtlWindow: frame resume";
const FRAME_PREFIX: &str = "AtlWindow: frame ";

/// The idle window's log offsets (bytes): `from` after the settle, `to` at the resume tap.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) struct Idle {
    pub from: usize,
    pub to: usize,
}
/// A list position's row weight: larger than any row height, so (first row, its offset) orders as one number.
const LIST_ROW_SCALE: i64 = 100_000;
/// MotionEvent actions and the touchpad swipe's classification (NDK input.h).
const ACTION_DOWN: u32 = 0;
/// The fixture logs MotionEvent.getSource() / getDeviceId(); the values the composer stamps (atl-services input_devices).
const SOURCE_MOUSE: i64 = input_devices::SOURCE_MOUSE as i64;
const SOURCE_TOUCHSCREEN: i64 = input_devices::SOURCE_TOUCHSCREEN as i64;
const TOUCHSCREEN_DEVICE: i64 = input_devices::TOUCHSCREEN as i64;
/// The touch: two fingers TOUCH_GAP_PX apart across the list, moved up DRAG_PX in SCROLL_STEPS motions each, the second lifting first.
const TOUCH_GAP_PX: f64 = 40.0;
const ACTION_UP: u32 = 1;
const ACTION_MOVE: u32 = 2;
const ACTION_HOVER_MOVE: u32 = 7;
const ACTION_SCROLL: u32 = 8;
const ACTION_HOVER_ENTER: u32 = 9;
const ACTION_HOVER_EXIT: u32 = 10;
const CLASS_SWIPE: u32 = 3;
/// The keys the probe types (linux input codes, input-event-codes.h): Shift+A, a, then A held past the desktop's repeat delay.
const KEY_A: u32 = 30;
const KEY_LEFTSHIFT: u32 = 42;
/// How long A is held: past labwc's default repeat delay (600 ms, wlroots keyboard default) plus a few repeats at its 25 Hz.
const KEY_HOLD: Duration = Duration::from_millis(1000);
/// linux/input-event-codes.h BTN_SIDE and BTN_EXTRA: a mouse's back and forward side buttons (GDK 8 and 9, X11 numbering).
pub(super) const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
/// keycodes.h AKEYCODE_BACK and AKEYCODE_FORWARD: the KeyEvents the side buttons send.
const KEYCODE_BACK: i64 = 4;
const KEYCODE_FORWARD: i64 = 125;
/// Main's OnBackInvokedCallback line: BACK reached the app's back dispatch.
const BACK_CALLBACK_LINE: &str = "AtlWindow: back callback";
/// KeyEvent.FLAG_CANCELED: ViewRootImpl.doOnBackKeyEvent cancels a back UP after its dispatch (ViewRootImpl.java:7750-7753), so the UP reaches Main canceled. Forward has no such dispatch: flags 0.
const FLAG_CANCELED: i64 = 0x20;
/// input-event-codes.h KEY_ESC: the key the esc-back step presses after the side buttons. keycodes.h AKEYCODE_ESCAPE: what Generic.kl maps it to (`key 1 ESCAPE`).
const KEY_ESC: u32 = 1;
const KEYCODE_ESCAPE: i64 = 111;
/// input.h AKEY_EVENT_FLAG_FROM_SYSTEM (every composer key) and AKEY_EVENT_FLAG_FALLBACK (the dispatcher's fallback for an unhandled key).
const FLAG_FROM_SYSTEM: i64 = 0x8;
const FLAG_FALLBACK: i64 = 0x400;
/// input_devices SOURCE_KEYBOARD: the physical keyboard's keys, fallbacks included (they keep the original's source and device).
const SOURCE_KEYBOARD: i64 = input_devices::SOURCE_KEYBOARD as i64;

/// A widget's rectangle in the content, from its `AtlWindow: layout <name>` line.
#[derive(Debug, Clone, Copy)]
pub(super) struct Rect {
    pub(super) left: i64,
    pub(super) top: i64,
    pub(super) width: i64,
    pub(super) height: i64,
}

/// The `key=` value on the first app log line containing `prefix`.
fn field<'a>(app: &'a str, prefix: &str, key: &str) -> Option<&'a str> {
    app.lines()
        .find(|l| l.contains(prefix))
        .and_then(|l| word(l, key))
}

/// The text after `prefix` on the first app log line containing it.
fn rest_of<'a>(app: &'a str, prefix: &str) -> Option<&'a str> {
    app.lines()
        .find_map(|l| l.split_once(prefix).map(|(_, rest)| rest))
}

fn number<T: std::str::FromStr>(value: Option<&str>, what: &str) -> Result<T, String> {
    value
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("no {what} in the app log"))
}

pub(super) fn widget(app: &str, name: &str) -> Result<Rect, String> {
    let rest = rest_of(app, &format!("AtlWindow: layout {name} "))
        .ok_or_else(|| format!("no layout line for {name}"))?;
    let num = |key: &str| number::<i64>(word(rest, key), &format!("{name} {key}"));
    Ok(Rect {
        left: num("left")?,
        top: num("top")?,
        width: num("width")?,
        height: num("height")?,
    })
}

/// The list's scroll position on a `list first=N top=T` line: rows above plus the first row's offset, ordered like the scroll offset (first row index major, then how far it is scrolled out).
fn list_position(line: &str) -> Option<i64> {
    let (_, rest) = line.split_once("AtlWindow: list first=")?;
    let first: i64 = rest.split_whitespace().next()?.parse().ok()?;
    let top: i64 = word(rest, "top")?.parse().ok()?;
    Some(first * LIST_ROW_SCALE - top)
}

/// The list position last logged before line `i`, 0 (the top) when none was.
fn position_before(lines: &[&str], i: usize) -> i64 {
    lines[..i]
        .iter()
        .rev()
        .find_map(|l| list_position(l))
        .unwrap_or(0)
}

/// A fixture `touch` line's action and classification.
fn touch(line: &str) -> Option<(u32, u32)> {
    let (_, rest) = line.split_once("AtlWindow: touch ")?;
    Some((
        word(rest, "action")?.parse().ok()?,
        word(rest, "class")?.parse().ok()?,
    ))
}

/// A fixture `generic` line's action.
fn generic(line: &str) -> Option<u32> {
    let (_, rest) = line.split_once("AtlWindow: generic ")?;
    word(rest, "action")?.parse().ok()
}

/// [`cursor_check`]'s lines: the composer's text and arrow cursors, then the platform layer setting each.
const CURSOR_LINES: [&str; 4] = [
    "atl-composer: ui: cursor type=1008 shape=Text",
    "atl-composer: ui: cursor type=1 shape=Default",
    "atl-platform-ui: cursor text",
    "atl-platform-ui: cursor default",
];

/// The hover Button -> EditText -> Button: the views' resolved pointer icons reached the window as cursors (composer line) and the platform layer set them (CSS names). EditText (editable TextView): TEXT 1008; Button: none resolved -> NOT_SPECIFIED 1 (ViewRootImpl.updatePointerIcon), the arrow
/// (Button.onResolvePointerIcon gives HAND only without flag enableArrowIconOnHoverWhenClickable, on in this build). Last lines count: the earlier mouse taps resolve icons too.
fn cursor_check(app: &str) -> Result<String, String> {
    let at = |needle: &str| {
        app.rfind(needle)
            .ok_or_else(|| format!("no `{needle}` line"))
    };
    let [text, arrow, set_text, set_arrow] = CURSOR_LINES;
    let (text, arrow) = (at(text)?, at(arrow)?);
    let (set_text, set_arrow) = (at(set_text)?, at(set_arrow)?);
    if !(text < arrow && text < set_text && arrow < set_arrow) {
        return Err("cursor lines out of order: want text then arrow, each then set".to_owned());
    }
    Ok("EditText -> text, back on the Button -> arrow, both set on the window".to_owned())
}

/// One `key action=` line of the fixture (Main.dispatchKeyEvent) as (action, code, scan, meta, repeat, flags, device, source, char, kbtype).
fn key_line(line: &str) -> Option<[i64; 10]> {
    let (_, rest) = line.split_once("AtlWindow: key ")?;
    let mut out = [0; 10];
    for (slot, name) in out.iter_mut().zip([
        "action", "code", "scan", "meta", "repeat", "flags", "device", "source", "char", "kbtype",
    ]) {
        *slot = word(rest, name)?.parse().ok()?;
    }
    Some(out)
}

/// The physical keyboard's map, as the app reads it, gives an unhandled Esc the fallback the run's setting selects.
/// Expected values, from AOSP sources: Generic.kcm:501-505 ESCAPE `base: none`, `alt: fallback HOME`; keycodes.h BACK 4, HOME 3; KeyCharacterMap.cpp getFallbackAction strips the behaviour's own modifiers (alt + META_ALT_ON 0x02 -> meta 0).
/// With atld `--esc-back true` ATL's overlay (atl-services keychars/atl-desktop.kcm) adds `base: fallback BACK` -> plain `4/0`; off, AOSP's map -> `none`. alt stays `3/0` both ways (the overlay restates it).
fn esc_fallback_check(app: &str, esc_back: bool) -> Result<String, String> {
    let keyboard = input_devices::KEYBOARD;
    let plain = if esc_back { "4/0" } else { "none" };
    let want = format!("AtlWindow: esc-fallback id={keyboard} plain={plain} alt=3/0");
    if app.contains(&want) {
        Ok(format!(
            "keyboard {keyboard}: Esc fallback {plain}, Alt+Esc HOME (esc-back {})",
            if esc_back { "on" } else { "off" }
        ))
    } else {
        let seen: Vec<&str> = app
            .lines()
            .filter(|l| l.contains(&format!("esc-fallback id={keyboard} ")))
            .collect();
        Err(format!("no `{want}` line; saw {seen:?}"))
    }
}

/// The keys the probe typed reached Main as AOSP would make them, and the device list has the physical keyboard and the touchpad.
/// Expected values, all from AOSP sources: Generic.kl `key 30 A`, `key 42 SHIFT_LEFT`; KeyEvent KEYCODE_A 29, KEYCODE_SHIFT_LEFT 59, META_SHIFT_ON | META_SHIFT_LEFT_ON = 0x41, FLAG_LONG_PRESS 0x80;
/// Generic.kcm `key A { base: 'a' shift, capslock: 'A' }` -> char 97 / 65, `type FULL` -> kbtype 4 (KeyCharacterMap.FULL); InputDevice SOURCE_KEYBOARD 0x101, SOURCE_MOUSE | SOURCE_TOUCHPAD = 0x2002 | 0x100008, KEYBOARD_TYPE_ALPHABETIC 2.
/// Device ids are atl-services input_devices' (keyboard 2, touchpad 4).
fn keys_check(app: &str) -> Result<String, String> {
    let (keyboard, touchpad) = (
        i64::from(input_devices::KEYBOARD),
        i64::from(input_devices::TOUCHPAD),
    );
    for want in [
        format!("AtlWindow: device id={keyboard} sources=257 kbtype=2"),
        format!(
            "AtlWindow: device id={touchpad} sources={}",
            0x2002 | 0x10_0008
        ),
    ] {
        if !app.contains(&want) {
            return Err(format!("no `{want}` line"));
        }
    }
    // the mouse's button keys (source mouse) are buttons_check's, not the probe's typed keys
    let keys: Vec<[i64; 10]> = app
        .lines()
        .filter_map(key_line)
        .filter(|k| k[7] != SOURCE_MOUSE)
        .collect();
    if let Some(k) = keys.iter().find(|k| k[6] != keyboard || k[7] != 0x101) {
        return Err(format!(
            "key from device {} source {:#x}, want {keyboard} 0x101",
            k[6], k[7]
        ));
    }
    // the typed keys only (Shift, A): Esc and its fallback are esc_back_check's
    let keys: Vec<[i64; 10]> = keys
        .into_iter()
        .filter(|k| k[1] == 59 || k[1] == 29)
        .collect();
    // (action, code, scan, meta, char) of the downs, repeats aside
    let downs: Vec<(i64, i64, i64, i64)> = keys
        .iter()
        .filter(|k| k[0] == 0 && k[4] == 0)
        .map(|k| (k[1], k[2], k[3], k[8]))
        .collect();
    let want_downs = [
        (59, 42, 0x41, 0),
        (29, 30, 0x41, 65),
        (29, 30, 0, 97),
        (29, 30, 0, 97),
    ];
    if downs != want_downs {
        return Err(format!(
            "first downs (code, scan, meta, char) {downs:?}, want {want_downs:?}"
        ));
    }
    if let Some(k) = keys.iter().find(|k| k[1] == 29 && k[9] != 4) {
        return Err(format!(
            "A read through a map of type {}, want FULL 4 (Generic.kcm)",
            k[9]
        ));
    }
    let repeats: Vec<(i64, i64)> = keys
        .iter()
        .filter(|k| k[4] > 0)
        .map(|k| (k[4], k[5] & 0x80))
        .collect();
    match repeats.first() {
        Some(&(1, 0x80)) => {}
        _ => {
            return Err(format!(
                "repeats (count, long-press flag) {repeats:?}, want the first (1, 0x80)"
            ));
        }
    }
    let ups = keys.iter().filter(|k| k[0] == 1).count();
    if ups != want_downs.len() {
        return Err(format!("{ups} key ups, want {}", want_downs.len()));
    }
    Ok(format!(
        "Shift+A -> 'A' meta 0x41, a -> 'a', held A repeated {} times (first long-press); keyboard {keyboard} and touchpad {touchpad} listed",
        repeats.len()
    ))
}

/// The mouse's side buttons (drive's last step): BTN_SIDE reached Main as KEYCODE_BACK down then up from the mouse (source mouse, the pointer's device, no repeat; the up FLAG_CANCELED by the back dispatch), BTN_EXTRA as KEYCODE_FORWARD the same way (flags 0), and the back callback ran once.
/// Values: keycodes.h, atl-services input_devices. AOSP: CursorInputMapper's synthesizeButtonKeys, a key on each button-state change.
fn buttons_check(app: &str) -> Result<String, String> {
    let pointer = i64::from(input_devices::POINTER);
    let got: Vec<(i64, i64, i64, i64, i64)> = app
        .lines()
        .filter_map(key_line)
        .filter(|k| k[7] == SOURCE_MOUSE)
        .map(|k| (k[0], k[1], k[6], k[4], k[5]))
        .collect();
    let want = [
        (0, KEYCODE_BACK, pointer, 0, 0),
        (1, KEYCODE_BACK, pointer, 0, FLAG_CANCELED),
        (0, KEYCODE_FORWARD, pointer, 0, 0),
        (1, KEYCODE_FORWARD, pointer, 0, 0),
    ];
    if got != want {
        return Err(format!(
            "mouse keys (action, code, device, repeat, flags) {got:?}, want {want:?}"
        ));
    }
    // the esc-back step's callback comes after its Esc: esc_back_check's
    let (before_esc, _) = split_at_esc(app);
    let callbacks = before_esc
        .lines()
        .filter(|l| l.contains(BACK_CALLBACK_LINE))
        .count();
    if callbacks != 1 {
        return Err(format!("{callbacks} back callbacks, want 1"));
    }
    Ok(format!(
        "BTN_SIDE -> KEYCODE_BACK down and up from the mouse ({pointer}), the back callback ran once; BTN_EXTRA -> KEYCODE_FORWARD the same way"
    ))
}

/// The app log before and from the first keyboard Esc key line (all of it before when there is none).
fn split_at_esc(app: &str) -> (&str, &str) {
    let mut at = 0;
    for line in app.split_inclusive('\n') {
        if key_line(line).is_some_and(|k| k[1] == KEYCODE_ESCAPE && k[7] == SOURCE_KEYBOARD) {
            return app.split_at(at);
        }
        at += line.len();
    }
    (app, "")
}

/// The esc-back step (drive's, after the side buttons): Esc twice. The first is consumed: the keys step left the text field focused, and AOSP's TextView.onKeyDown ESCAPE (flag escapeClearsFocus) clears its focus and returns handled, so no fallback. The second finds no view to consume it and finishes unhandled; the dispatcher's fallback (the keyboard map's, atl-composer input/fallback.rs) follows.
/// esc-back on: ESC down/up twice (flags FROM_SYSTEM 8), then KEYCODE_BACK down with FALLBACK | FROM_SYSTEM (0x408) and up with that | CANCELED (0x428, ViewRootImpl's back dispatch, as the mouse's back up), from the keyboard, and the back callback once.
/// Off (AOSP's map, Generic.kcm ESCAPE `base: none`): ESC down/up twice only, no BACK, no callback. Values: keycodes.h, input.h AKEY_EVENT_FLAG_*, InputDispatcher::afterKeyEventLockedInterruptable (fallback flags = original | FALLBACK).
/// ESC up and BACK down race (the fallback goes out when ESC down finishes), so each key's own order is compared, not their interleaving.
fn esc_back_check(app: &str, esc_back: bool) -> Result<String, String> {
    let (_, from_esc) = split_at_esc(app);
    let keyboard = i64::from(input_devices::KEYBOARD);
    let keys: Vec<[i64; 10]> = from_esc
        .lines()
        .filter_map(key_line)
        .filter(|k| k[7] == SOURCE_KEYBOARD && k[6] == keyboard)
        .collect();
    let of = |code: i64| -> Vec<(i64, i64)> {
        keys.iter()
            .filter(|k| k[1] == code)
            .map(|k| (k[0], k[5]))
            .collect()
    };
    let (esc, back) = (of(KEYCODE_ESCAPE), of(KEYCODE_BACK));
    let want_esc = [(0, FLAG_FROM_SYSTEM), (1, FLAG_FROM_SYSTEM)].repeat(2);
    if esc != want_esc {
        return Err(format!("Esc (action, flags) {esc:?}, want {want_esc:?}"));
    }
    let fallback = FLAG_FALLBACK | FLAG_FROM_SYSTEM;
    let want_back: &[(i64, i64)] = if esc_back {
        &[(0, fallback), (1, fallback | FLAG_CANCELED)]
    } else {
        &[]
    };
    if back != want_back {
        return Err(if back.is_empty() {
            "no BACK key after Esc".to_owned()
        } else {
            format!("BACK after Esc (action, flags) {back:?}, want {want_back:?}")
        });
    }
    let callbacks = from_esc
        .lines()
        .filter(|l| l.contains(BACK_CALLBACK_LINE))
        .count();
    let want_callbacks = usize::from(esc_back);
    if callbacks != want_callbacks {
        return Err(format!(
            "{callbacks} back callbacks after Esc, want {want_callbacks}"
        ));
    }
    Ok(if esc_back {
        "Esc clears the field's focus, then unhandled Esc -> fallback BACK down 0x408 / up 0x428 from the keyboard, back callback once"
            .to_owned()
    } else {
        "unhandled Esc -> no fallback (AOSP map), no back callback".to_owned()
    })
}

/// The hover the probe makes over the list: HOVER_ENTER (9), HOVER_MOVE (7), HOVER_EXIT (10) in that order with no touch in between (input.h codes). A tap (enter, press) makes no hover at all: the enter comes with the first move.
fn hover_check(app: &str) -> Result<String, String> {
    let lines: Vec<&str> = app.lines().collect();
    for (i, l) in lines.iter().enumerate() {
        if generic(l) != Some(ACTION_HOVER_ENTER) {
            continue;
        }
        let mut moved = false;
        for l in &lines[i + 1..] {
            if touch(l).is_some() {
                break;
            }
            match generic(l) {
                Some(ACTION_HOVER_MOVE) => moved = true,
                Some(ACTION_HOVER_EXIT) if moved => {
                    return Ok(
                        "hover enter, move, exit reached the window, no touch between".to_owned(),
                    );
                }
                _ => {}
            }
        }
    }
    Err("no hover enter -> move -> exit sequence (generic action=9, 7, 10)".to_owned())
}

/// The wheel turned down over the list: ACTION_SCROLL (8) with a negative AXIS_VSCROLL (Android's positive is up), and the list then scrolled toward its end.
fn wheel_check(app: &str) -> Result<String, String> {
    let lines: Vec<&str> = app.lines().collect();
    let i = lines
        .iter()
        .position(|l| generic(l) == Some(ACTION_SCROLL))
        .ok_or("no ACTION_SCROLL reached the window (generic action=8)")?;
    let vscroll: f32 = number(word(lines[i], "vscroll"), "vscroll")?;
    if vscroll >= 0.0 {
        return Err(format!(
            "a wheel turned down gave AXIS_VSCROLL {vscroll}, want < 0"
        ));
    }
    let before = position_before(&lines, i);
    let end = lines
        .iter()
        .position(|l| touch(l).is_some_and(|(_, c)| c == CLASS_SWIPE))
        .unwrap_or(lines.len());
    let after = lines[i..end]
        .iter()
        .filter_map(|l| list_position(l))
        .max()
        .unwrap_or(before);
    if after <= before {
        return Err(format!(
            "the wheel did not scroll the list: position {before} -> {after}"
        ));
    }
    Ok(format!(
        "AXIS_VSCROLL {vscroll}; list position {before} -> {after}"
    ))
}

/// The touchpad swipe toward the top: its fake finger (class 3) goes DOWN, MOVEs, goes UP; the list moved toward its top while the fingers were down and flung after (`list state=2` after the UP).
fn swipe_check(app: &str) -> Result<String, String> {
    let lines: Vec<&str> = app.lines().collect();
    let swipe = |action: u32, from: usize| {
        lines[from..]
            .iter()
            .position(|l| touch(l) == Some((action, CLASS_SWIPE)))
            .map(|p| p + from)
    };
    let down = swipe(ACTION_DOWN, 0).ok_or("no swipe DOWN (touch action=0 class=3)")?;
    let up = swipe(ACTION_UP, down).ok_or("no swipe UP after its DOWN")?;
    if swipe(ACTION_MOVE, down).is_none_or(|m| m > up) {
        return Err("no swipe MOVE between its DOWN and UP".to_owned());
    }
    let (at_down, at_up) = (position_before(&lines, down), position_before(&lines, up));
    if at_up >= at_down {
        return Err(format!(
            "the swipe toward the top did not scroll up: position {at_down} -> {at_up}"
        ));
    }
    if !lines[up..]
        .iter()
        .any(|l| l.contains("AtlWindow: list state=2"))
    {
        return Err(format!(
            "no fling after the swipe (list state=2); position {at_down} -> {at_up}"
        ));
    }
    Ok(format!(
        "fake finger DOWN, MOVE, UP; list position {at_down} -> {at_up}, then a fling"
    ))
}

/// The app's first configuration was already its window's monitor: the window reported its monitor (registry REPORT_MONITOR) and every report equalled the display the run started with (`display`,
/// atld `--monitor` and `--declare-display`). A changed report means the first layout ran at the start display's density and the activity ran again at the monitor's; AOSP's configuration is final before the first traversal.
fn display_check(services: &str, display: DisplayModel) -> Result<String, String> {
    let reports = super::move_output::display_reports(services);
    if let Some(r) = reports.iter().find(|r| r.changed) {
        return Err(format!(
            "the window's monitor {} replaced the start display {}: the first layout ran at {} dpi",
            r.display.to_arg(),
            display.to_arg(),
            display.dpi
        ));
    }
    if reports.is_empty() {
        return Err(
            "the window never reported its monitor (no `services: monitor` line)".to_owned(),
        );
    }
    Ok(format!(
        "the window's monitor is the start display {}",
        display.to_arg()
    ))
}

fn layout_check(app: &str) -> Result<String, String> {
    let density: f32 = number(field(app, "AtlWindow: density=", "density"), "density")?;
    let size = field(app, "AtlWindow: software frame", "size")
        .ok_or("no software frame line (the fixture's first layout)")?;
    let frame_w: i64 = size
        .split('x')
        .next()
        .and_then(|w| w.parse().ok())
        .ok_or_else(|| format!("software frame size {size:?}"))?;
    let (label, button, input, list) = (
        widget(app, "label")?,
        widget(app, "button")?,
        widget(app, "input")?,
        widget(app, "list")?,
    );
    let pad = (PADDING_DP * density).round() as i64;
    for (name, r) in [
        ("label", label),
        ("button", button),
        ("input", input),
        ("list", list),
    ] {
        if r.width <= 0 || r.height <= 0 {
            return Err(format!("{name} measures {}x{}", r.width, r.height));
        }
        if r.left != pad {
            return Err(format!(
                "{name} starts at x={}, the padding is {pad}",
                r.left
            ));
        }
    }
    let content_w = frame_w - 2 * pad;
    for (name, r) in [("label", label), ("input", input), ("list", list)] {
        if r.width != content_w {
            return Err(format!(
                "{name} is {} px wide, match_parent is {content_w}",
                r.width
            ));
        }
    }
    if ![label, button, input, list]
        .windows(2)
        .all(|p| p[0].top + p[0].height <= p[1].top)
    {
        return Err("the widgets are not stacked in XML order".to_owned());
    }
    let list_h = (LIST_DP * density).round() as i64;
    if list.height != list_h {
        return Err(format!(
            "list is {} px tall, 200dp is {list_h}",
            list.height
        ));
    }
    Ok(format!(
        "4 widgets measured, stacked from the {pad} px padding in XML order; list {list_h} px (density {density})"
    ))
}

fn text_check(pictures: &Mutex<capture::Seen>, app: &str) -> Result<String, String> {
    let software =
        field(app, "AtlWindow: software frame", "fnv1a64").ok_or("no software frame line")?;
    let readback = format!("{:016x}", capture::picture(pictures, 0)?.digest);
    let label: u64 = number(field(app, "AtlWindow: pixels ", "label"), "label ink")?;
    let input: u64 = number(field(app, "AtlWindow: pixels ", "input"), "input ink")?;
    if readback != software {
        return Err(format!(
            "readback {readback}, the fixture's software frame {software}"
        ));
    }
    if label == 0 || input == 0 {
        return Err(format!("no text pixels: label {label}, input {input}"));
    }
    Ok(format!(
        "readback {readback} = the software frame; text pixels inside the label {label}, the input {input}"
    ))
}

/// Whether the window has a header bar to press, from the content origin the platform logs: GTK draws its client-side header (origin below [`HEADER_POINT`]) unless the compositor decorates or
/// tiles the window, where GTK draws none and the content starts at the surface's origin (Hyprland tiling: `content origin x=0 y=0`). The window follows the host's decoration rule, as a native GTK
/// program does (behaviour decision 3), so the gate reads it from the run. Any other origin leaves the press point inside the content: red.
fn header_bar(origin: (f32, f32)) -> Result<bool, String> {
    if f64::from(origin.1) > HEADER_POINT.1 {
        Ok(true)
    } else if origin == (0.0, 0.0) {
        Ok(false)
    } else {
        Err(format!(
            "content origin {origin:?}: chrome without room for the header press at {HEADER_POINT:?}"
        ))
    }
}

/// With a header bar, `drive` saw the proxy report the header press before the first tap; GTK keeps a header press, so the first touch Android gets must be the Button's tap. Without one (content
/// at 0,0) nothing is pressed there and the first touch is still the Button's tap. Either way it lies inside the Button's rectangle (the tap aims at its centre; at a fractional scale the surface
/// point's wl_fixed 1/256 steps move it off the exact centre pixel, never out of the Button).
fn header_check(app: &str) -> Result<String, String> {
    let has_header = header_bar(content_origin(app)?)?;
    let r = widget(app, "button")?;
    let line = app
        .lines()
        .find_map(|l| l.split_once("AtlWindow: touch ").map(|(_, rest)| rest))
        .ok_or("no touch line at all")?;
    let x: f64 = number(word(line, "x"), "touch x")?;
    let y: f64 = number(word(line, "y"), "touch y")?;
    let inside = |v: f64, from: i64, len: i64| v >= from as f64 && v < (from + len) as f64;
    if !(inside(x, r.left, r.width) && inside(y, r.top, r.height)) {
        return Err(format!(
            "first touch at ({x}, {y}), outside the Button {}x{} at ({}, {}): {}",
            r.width,
            r.height,
            r.left,
            r.top,
            if has_header {
                "the header press reached Android"
            } else {
                "no header bar, and the tap did not land in the Button"
            }
        ));
    }
    Ok(if has_header {
        "proxy injected the press; the first touch Android got is the Button's tap"
    } else {
        "no header bar (content origin 0,0: the compositor tiles or decorates); the first touch Android got is the Button's tap"
    }
    .to_owned())
}

/// After the taps and the drag: the last settled picture is the fixture's final frame, and not the first picture.
fn readback_check(pictures: &Mutex<capture::Seen>, app: &str) -> Result<String, String> {
    let wanted = field(app, FINAL_LINE, "fnv1a64").ok_or("no final frame line")?;
    let first = format!("{:016x}", capture::picture(pictures, 0)?.digest);
    let last = format!("{:016x}", capture::picture(pictures, 1)?.digest);
    if last != wanted {
        return Err(format!("last picture {last}, the final frame {wanted}"));
    }
    if last == first {
        return Err(format!("the picture stayed {first} through the input"));
    }
    Ok(format!(
        "last picture {last} = the final frame, first picture {first}"
    ))
}

fn click_check(app: &str) -> Result<String, String> {
    let count: u32 = number(
        field(app, "AtlWindow: click ", "count"),
        "click line (the OnClickListener did not run)",
    )?;
    let text =
        rest_of(app, "AtlWindow: text label=").ok_or("no label text line after the click")?;
    let changed: u64 = number(
        field(app, "AtlWindow: changed ", "label"),
        "changed line after the click",
    )?;
    if count != 1 {
        return Err(format!("OnClickListener ran {count} times, want 1"));
    }
    if text != "Clicked 1" {
        return Err(format!(
            "label reads {text:?} after the click, want \"Clicked 1\""
        ));
    }
    if changed == 0 {
        return Err("no pixel changed inside the label after the click".to_owned());
    }
    Ok(format!(
        "OnClickListener ran once; label reads {text:?}; {changed} px changed inside the label"
    ))
}

fn focus_check(app: &str) -> Result<String, String> {
    match rest_of(app, "AtlWindow: focus input=") {
        Some("true") => Ok("the touch focused the EditText".to_owned()),
        other => Err(format!("EditText focus line {other:?}, want true")),
    }
}

/// Main's window focus (onWindowFocusChanged, fed by the compositor's per-window focus publish): gained when the GTK window became active, lost to the second activity's window, regained when it closed.
fn window_focus_check(app: &str) -> Result<String, String> {
    let seen: Vec<&str> = app
        .lines()
        .filter_map(|l| {
            l.split_once("AtlWindow: window focus=")
                .map(|(_, v)| v.trim())
        })
        .collect();
    if seen != ["true", "false", "true"] {
        return Err(format!(
            "Main window focus {seen:?}, want [true, false, true]"
        ));
    }
    Ok("Main focused, lost focus to the second window, focused again".to_owned())
}

/// The fixture started and finished its second activity, and the Button tap after the close reached Main (its second click).
fn window_check(app: &str) -> Result<String, String> {
    let at = |needle: &str| {
        app.find(needle)
            .ok_or_else(|| format!("no `{needle}` line"))
    };
    let (shown, closed, click) = (
        at(SECOND_SHOWN)?,
        at(SECOND_CLOSED)?,
        at("AtlWindow: click count=2")?,
    );
    if !(shown < closed && closed < click) {
        return Err("the second click came before the second window closed".to_owned());
    }
    Ok("second window shown and closed; the tap after it reached Main (click 2)".to_owned())
}

/// A fixture `touch` line's field `key` (source, pointers, device).
fn touch_field(line: &str, key: &str) -> Option<i64> {
    let (_, rest) = line.split_once("AtlWindow: touch ")?;
    word(rest, key)?.parse().ok()
}

/// The mouse drag scrolled the list toward its end. The drag is the last plain mouse press that moves (DOWN, then MOVE before its UP); a click after it (the idle probe's tap: DOWN, UP) is not a drag.
fn list_check(app: &str) -> Result<String, String> {
    let lines: Vec<&str> = app.lines().collect();
    let presses: Vec<(usize, u32)> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| touch_field(l, "source") == Some(SOURCE_MOUSE))
        .filter_map(|(i, l)| {
            touch(l)
                .filter(|&(_, class)| class == 0)
                .map(|(action, _)| (i, action))
        })
        .collect();
    let down = presses
        .windows(2)
        .rposition(|w| w[0].1 == ACTION_DOWN && w[1].1 == ACTION_MOVE)
        .map(|k| presses[k].0)
        .ok_or("no mouse press that moves: no drag")?;
    let before = position_before(&lines, down);
    let after = lines[down..]
        .iter()
        .filter_map(|l| list_position(l))
        .max()
        .unwrap_or(before);
    if after <= before {
        return Err(format!(
            "the drag did not scroll the list: position {before} -> {after}"
        ));
    }
    Ok(format!(
        "drag scrolled the list: position {before} -> {after}"
    ))
}

/// The two-finger touch on the list: from the touchscreen (source, device), as DOWN(0) 1 pointer, POINTER_DOWN(5) 2, MOVE(2) 2, POINTER_UP(6) 2, UP(1) 1 (input.h codes; TouchInputMapper's sequence), and the list scrolled after its DOWN.
/// No mouse HOVER_ENTER (9) during the touch: GTK moves its pointer focus for a finger, and that crossing is no mouse (Android sends a finger no hover).
fn touch_check(app: &str) -> Result<String, String> {
    let lines: Vec<&str> = app.lines().collect();
    let from_screen = |l: &str| touch_field(l, "source") == Some(SOURCE_TOUCHSCREEN);
    let first = lines
        .iter()
        .position(|l| from_screen(l))
        .ok_or("no touchscreen event at all")?;
    let last = lines.iter().rposition(|l| from_screen(l)).unwrap_or(first);
    // the crossing reaches the app before the finger's DOWN: look from the line before it
    if let Some(l) = lines[first.saturating_sub(1)..=last]
        .iter()
        .find(|l| generic(l) == Some(ACTION_HOVER_ENTER))
    {
        return Err(format!("a mouse hover entered with the finger: {l}"));
    }
    let mut seq: Vec<(i64, i64)> = Vec::new();
    for l in lines[first..].iter().filter(|l| from_screen(l)) {
        if touch_field(l, "device") != Some(TOUCHSCREEN_DEVICE) {
            return Err(format!("a touchscreen event from another device: {l}"));
        }
        let (action, _) = touch(l).ok_or("unparsed touch line")?;
        let step = (i64::from(action), touch_field(l, "pointers").unwrap_or(0));
        // repeated MOVEs are one step
        if seq.last() != Some(&step) {
            seq.push(step);
        }
    }
    let want = [(0, 1), (5, 2), (2, 2), (6, 2), (1, 1)];
    if seq != want {
        return Err(format!(
            "touchscreen (action, pointers) {seq:?}, want {want:?}"
        ));
    }
    let before = position_before(&lines, first);
    let after = lines[first..]
        .iter()
        .filter_map(|l| list_position(l))
        .max()
        .unwrap_or(before);
    if after <= before {
        return Err(format!(
            "the touch did not scroll the list: position {before} -> {after}"
        ));
    }
    Ok(format!(
        "two fingers from the touchscreen {seq:?}; list position {before} -> {after}"
    ))
}

/// More than 2 scenes presented (run_apk::presented_total); the mean interval from the first and last present lines, which log at counts 1, 2, 4, ... (`n=` and `time_ns=`).
fn presents_check(app: &str) -> Result<String, String> {
    let scenes: Vec<(i64, i64)> = app
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("atl-composer: ui: present ")?;
            Some((
                word(rest, "n")?.parse().ok()?,
                word(rest, "time_ns")?.parse().ok()?,
            ))
        })
        .collect();
    let n = crate::run_apk::presented_total(app);
    if n <= 2 {
        return Err(format!("{n} scenes presented, want more than 2"));
    }
    let mean = match (scenes.first(), scenes.last()) {
        (Some(&(n0, t0)), Some(&(n1, t1))) if n1 > n0 => {
            format!("{:.3} ms", (t1 - t0) as f64 / (n1 - n0) as f64 / 1e6)
        }
        _ => "unknown".to_owned(),
    };
    Ok(format!("{n} scenes presented; mean interval {mean}"))
}

/// The widgets stage's sub-gates, in print order, from the probe's result, the app and services logs and the frame callbacks after the marker; `esc_back`: the run had atld `--esc-back true`; `rate`: what the display's rate promises the cadence.
#[allow(clippy::too_many_arguments)]
pub fn checks(
    app: &str,
    services: &str,
    after: &[&str],
    probe: &Result<Liveness, String>,
    display: DisplayModel,
    rate: Rate,
    pictures: &Mutex<capture::Seen>,
    esc_back: bool,
) -> Checks {
    let idle = probe.as_ref().ok().and_then(|l| l.idle);
    let subs = vec![
        (
            "probe",
            probe
                .as_ref()
                .map(|_| "every injection got its answer".to_owned())
                .map_err(Clone::clone),
        ),
        ("display", display_check(services, display)),
        ("layout", layout_check(app)),
        ("text", text_check(pictures, app)),
        ("header", header_check(app)),
        ("click", click_check(app)),
        ("focus", focus_check(app)),
        ("window", window_check(app)),
        ("window-focus", window_focus_check(app)),
        ("esc-fallback", esc_fallback_check(app, esc_back)),
        // swipe: its only wait (swipe-idle) is the fling's settle, so no absence of its own
        ("swipe", swipe_check(app)),
        ("list", list_check(app)),
        ("readback", readback_check(pictures, app)),
        ("presents", presents_check(app)),
        ("idle", idle_check(idle, app, display.refresh_hz)),
    ];
    let mut timed = probe_timed(app, probe, esc_back);
    timed.push(cadence_timed(
        after,
        display.refresh_hz,
        rate,
        crate::wait::derived_need(super::FRAME_LOOP),
    ));
    Checks { subs, timed }
}

/// The probe's waited checks, for the starvation rule. Each wait's predicate is its whole check, so "missing" is narrower: no line of the check's kind at all (its parser's first requirement).
/// A present but wrong or partial answer is judged; the settle waits (`swipe-idle`, `touch-idle`) excuse nothing.
fn probe_timed(app: &str, probe: &Result<Liveness, String>, esc_back: bool) -> Vec<Timed> {
    let idle = probe.as_ref().ok().and_then(|l| l.idle);
    vec![
        line_timed(
            ("cursor", cursor_check(app)),
            probe,
            &[("cursor", lacks_cursor(app))],
        ),
        line_timed(
            ("keys", keys_check(app)),
            probe,
            &[
                ("keys", lacks_typed_keys(app)),
                ("key-repeat", !repeated(app)),
            ],
        ),
        line_timed(
            ("mouse-buttons", buttons_check(app)),
            probe,
            &[("buttons", lacks_mouse_keys(app))],
        ),
        line_timed(
            ("esc-back", esc_back_check(app, esc_back)),
            probe,
            &[("esc-back", lacks_esc_answer(app, esc_back))],
        ),
        line_timed(
            ("hover", hover_check(app)),
            probe,
            &[("hover", lacks_generic(app, ACTION_HOVER_ENTER))],
        ),
        line_timed(
            ("wheel", wheel_check(app)),
            probe,
            &[("wheel", lacks_generic(app, ACTION_SCROLL))],
        ),
        line_timed(
            ("touch", touch_check(app)),
            probe,
            &[("touch", lacks_touchscreen(app))],
        ),
        line_timed(
            ("resume", resume_check(idle, app)),
            probe,
            &[("resume", lacks_resume_frame(idle, app))],
        ),
    ]
}

/// No [`CURSOR_LINES`] line missing -> present; any missing is [`cursor_check`]'s "no `..` line" (order is judged).
fn lacks_cursor(app: &str) -> bool {
    CURSOR_LINES.iter().any(|l| !app.contains(l))
}

/// No typed Shift or A key line ([`keys_check`]'s keys: not the mouse's, codes 59 / 29). The device lines are logged at start, not by this wait: their absence is judged.
fn lacks_typed_keys(app: &str) -> bool {
    !app.lines()
        .filter_map(key_line)
        .any(|k| k[7] != SOURCE_MOUSE && (k[1] == 59 || k[1] == 29))
}

/// No key line from the mouse ([`buttons_check`]'s keys).
fn lacks_mouse_keys(app: &str) -> bool {
    !app.lines()
        .filter_map(key_line)
        .any(|k| k[7] == SOURCE_MOUSE)
}

/// [`esc_back_check`]'s waited lines: no keyboard Esc key line at all, or esc-back on and no keyboard BACK after it.
/// Off, a BACK that came is the failure and the settle's absence is the pass: never missing then (as webview's back-settle).
fn lacks_esc_answer(app: &str, esc_back: bool) -> bool {
    let (_, from_esc) = split_at_esc(app);
    let keyboard = i64::from(input_devices::KEYBOARD);
    let back = from_esc
        .lines()
        .filter_map(key_line)
        .any(|k| k[1] == KEYCODE_BACK && k[7] == SOURCE_KEYBOARD && k[6] == keyboard);
    from_esc.is_empty() || (esc_back && !back)
}

/// No fixture `generic` line of `action` ([`hover_check`] starts at HOVER_ENTER, [`wheel_check`] at ACTION_SCROLL).
fn lacks_generic(app: &str, action: u32) -> bool {
    !app.lines().any(|l| generic(l) == Some(action))
}

/// No touch line from the touchscreen ([`touch_check`]'s and [`mouse_touch_check`]'s first requirement).
fn lacks_touchscreen(app: &str) -> bool {
    !app.lines()
        .any(|l| touch_field(l, "source") == Some(SOURCE_TOUCHSCREEN))
}

/// No RESUME_LINE after the idle window; an unreadable window is judged (not missing).
fn lacks_resume_frame(idle: Option<Idle>, app: &str) -> bool {
    idle_span(app, idle).is_ok_and(|(_, resumed)| !resumed.contains(RESUME_LINE))
}

/// No list position after the first touchscreen line (the drag's scroll). Without a touchscreen line the failure is the `mouse-touch` wait's absence, not this one.
fn lacks_scroll_after_touch(app: &str) -> bool {
    let lines: Vec<&str> = app.lines().collect();
    lines
        .iter()
        .position(|l| touch_field(l, "source") == Some(SOURCE_TOUCHSCREEN))
        .is_some_and(|first| !lines[first..].iter().any(|l| list_position(l).is_some()))
}

/// The app log text the idle window covers, and the text from the resume tap on.
fn idle_span(app: &str, idle: Option<Idle>) -> Result<(&str, &str), String> {
    let idle = idle.ok_or("the probe did not reach the idle window")?;
    let window = app
        .get(idle.from..idle.to)
        .ok_or("the idle window's offsets are not in the app log")?;
    let resumed = app
        .get(idle.to..)
        .ok_or("the idle window's offsets are not in the app log")?;
    Ok((window, resumed))
}

/// Sub-gate idle: no fixture frame callback in the idle window (the app requests no frame while nothing is injected).
fn idle_check(idle: Option<Idle>, app: &str, refresh_hz: f32) -> Result<String, String> {
    let (window, _) = idle_span(app, idle)?;
    let frames = window.lines().filter(|l| l.contains(FRAME_PREFIX)).count();
    let periods = IDLE_WINDOW.as_secs_f64() * f64::from(refresh_hz);
    if frames > 0 {
        return Err(format!(
            "{frames} frame callbacks in the {periods:.0}-period idle window, want 0"
        ));
    }
    Ok(format!(
        "0 frame callbacks in {periods:.0} periods ({} s at {refresh_hz} Hz)",
        IDLE_WINDOW.as_secs_f64()
    ))
}

/// Sub-gate resume: the tap after the idle window reached Main and drew a frame callback (the input asks for a frame again).
fn resume_check(idle: Option<Idle>, app: &str) -> Result<String, String> {
    let (_, resumed) = idle_span(app, idle)?;
    if !resumed.contains(RESUME_CLICK_LINE) {
        return Err(format!(
            "no `{RESUME_CLICK_LINE}` line after the idle window"
        ));
    }
    let frames = resumed.lines().filter(|l| l.contains(RESUME_LINE)).count();
    if frames == 0 {
        return Err("the tap after the idle window drew no frame callback".to_owned());
    }
    Ok(format!("the tap drew {frames} frame callback(s)"))
}

/// The length of the app log in bytes: the offsets [`Idle`] records.
fn log_len(app_log: &Path) -> Result<usize, String> {
    std::fs::metadata(app_log)
        .map(|m| m.len() as usize)
        .map_err(|e| e.to_string())
}

pub(super) fn press(pressed: bool) -> PointerAction {
    PointerAction::Button {
        button: BTN_LEFT,
        pressed,
    }
}

pub(super) fn inject(proxy: &Proxy, actions: Vec<PointerAction>) -> Result<(), String> {
    for action in actions {
        proxy.inject_pointer(action).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The touchpad swipe: step i stamped `t0 + i x SWIPE_STEP_MS`, the lift after the last step's slot. The app's fling velocity reads these stamps (the platform takes the event time as the MotionEvent time), not the gate's pacing; `pause` still runs between steps so no step goes out before its stamp.
fn swipe(
    inject: &mut dyn FnMut(PointerAction, u32) -> Result<(), String>,
    t0: u32,
    pause: &mut dyn FnMut(),
) -> Result<(), String> {
    let step_ms = SWIPE_STEP_MS as u32;
    for i in 0..SWIPE_STEPS {
        inject(
            PointerAction::Finger {
                dx: 0.0,
                dy: -SWIPE_STEP_PX,
            },
            t0.wrapping_add(i * step_ms),
        )?;
        pause();
    }
    inject(
        PointerAction::FingerStop,
        t0.wrapping_add(SWIPE_STEPS * step_ms),
    )
}

/// The held A's client repeat reached Main: a typed A key line (code 29, not the mouse's) with repeat count > 0.
fn repeated(app: &str) -> bool {
    app.lines()
        .filter_map(key_line)
        .any(|k| k[7] != SOURCE_MOUSE && k[1] == 29 && k[4] > 0)
}

/// Whether the app log satisfies `want` within `bound`. Not a probe stop: the injection's check judges the log, so a miss only leaves that check to fail (the record prints the wait); its budget goes to `absent`.
pub(super) fn wait_until(
    name: &'static str,
    app_log: &Path,
    bound: Duration,
    want: impl Fn(&str) -> bool,
    absent: &mut Vec<Budget>,
) -> bool {
    let want = |t: &str| want(t);
    match within(&Wait::log(name, "", bound, app_log, &want)) {
        Ok(seen) => seen_at(seen, absent).is_some(),
        Err(_) => false,
    }
}

/// A fixture line an injection needs before the next one: a miss stops the probe.
pub(super) fn wait_line(app_log: &Path, needle: &str) -> Result<(), Miss> {
    until(&Wait::log(
        "line",
        format!("no `{needle}` line within {LINE_WAIT:?}"),
        LINE_WAIT,
        app_log,
        &|t: &str| t.contains(needle),
    ))
    .map(|_| ())
}

/// The widgets probe: after the software frame and the first readback (so both show the picture before the input), presses the header, taps the Button, taps the EditText, waits for the second window to close and taps the Button again, hovers over the ListView, turns the wheel down and swipes up over it, drags it up, waits for the readback of the final frame, and presses the mouse's back and forward side buttons over the label.
/// Each injection waits for its answer: the proxy's report for the header, the fixture's line for the rest. The points are the fixture's rectangles' centres, shifted by the content origin. No liveness probe runs here.
pub fn drive(
    proxy: Proxy,
    app_log: &Path,
    break_mouse_back: bool,
    esc_back: bool,
    probe: &capture::Probe,
) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "software-frame",
        "the fixture never logged its software frame",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(SOFTWARE_LINE),
    ))?;
    // the content origin is logged at the window's first present: the software frame is on screen once it is there
    await_presented(app_log)?;
    probe.record_settled();
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let centre = |name: &str| -> Result<(f64, f64), String> {
        let r = widget(&text, name)?;
        content_to_surface(
            &text,
            ((r.left + r.width / 2) as f64, (r.top + r.height / 2) as f64),
        )
    };
    let tap = |(x, y): (f64, f64)| {
        inject(
            &proxy,
            vec![PointerAction::Enter { x, y }, press(true), press(false)],
        )
    };
    let mut absent = Vec::new();
    // no header bar (tiled or server-decorated): the press point is content, nothing to press
    let has_header = header_bar(content_origin(&text)?)?;
    if has_header {
        tap(HEADER_POINT)?;
    }
    for n in (1..=HEADER_ACTIONS).filter(|_| has_header) {
        until(&Wait::event(
            "header-injected",
            format!(
                "the proxy reported {} of the header press's {HEADER_ACTIONS} actions",
                n - 1
            ),
            LINE_WAIT,
            &proxy.events,
            &|e: &ProxyEvent| *e == ProxyEvent::PointerInjected,
        ))?;
    }
    tap(centre("button")?)?;
    wait_line(app_log, "AtlWindow: click count=1")?;
    tap(centre("input")?)?;
    wait_line(app_log, "AtlWindow: focus input=true")?;
    // the focus opened the second window; once it is closed, a tap must reach Main again
    wait_line(app_log, SECOND_CLOSED)?;
    tap(centre("button")?)?;
    wait_line(app_log, "AtlWindow: click count=2")?;
    // the cursor follows the views under the pointer: hover the Button, the EditText, the Button again
    let ((bx, by), (ix, iy)) = (centre("button")?, centre("input")?);
    inject(
        &proxy,
        vec![
            PointerAction::Enter { x: bx, y: by },
            PointerAction::Motion {
                x: bx + HOVER_PX,
                y: by,
            },
            PointerAction::Motion { x: ix, y: iy },
            PointerAction::Motion {
                x: ix + HOVER_PX,
                y: iy,
            },
            PointerAction::Motion { x: bx, y: by },
            PointerAction::Leave,
        ],
    )?;
    wait_until(
        "cursor",
        app_log,
        LINE_WAIT,
        |t| cursor_check(t).is_ok(),
        &mut absent,
    );
    // keys: Shift+A, a, then a held A (the client's own repeat runs while it is down)
    let key = |code: u32, pressed: bool| proxy.inject_key(code, pressed).map_err(|e| e.to_string());
    for (code, pressed) in [
        (KEY_LEFTSHIFT, true),
        (KEY_A, true),
        (KEY_A, false),
        (KEY_LEFTSHIFT, false),
        (KEY_A, true),
        (KEY_A, false),
        (KEY_A, true),
    ] {
        key(code, pressed)?;
    }
    // the hold's length is the fixture's contract: wait for the first repeat inside it, never release early
    let held = std::time::Instant::now();
    wait_until("key-repeat", app_log, KEY_HOLD, repeated, &mut absent);
    std::thread::sleep(KEY_HOLD.saturating_sub(held.elapsed()));
    key(KEY_A, false)?;
    wait_until(
        "keys",
        app_log,
        LINE_WAIT,
        |t| keys_check(t).is_ok(),
        &mut absent,
    );
    let (x, y) = centre("list")?;
    // hover, wheel and swipe over the list: each waits for its own check, and a miss leaves that check to fail alone (the drag and the cadence run after it still run)
    inject(
        &proxy,
        vec![
            PointerAction::Enter { x, y },
            PointerAction::Motion {
                x: x + HOVER_PX,
                y: y + HOVER_PX,
            },
            PointerAction::Leave,
        ],
    )?;
    wait_until(
        "hover",
        app_log,
        LINE_WAIT,
        |t| hover_check(t).is_ok(),
        &mut absent,
    );
    inject(
        &proxy,
        vec![
            PointerAction::Enter { x, y },
            PointerAction::Wheel {
                notches: WHEEL_NOTCHES,
            },
        ],
    )?;
    wait_until(
        "wheel",
        app_log,
        LINE_WAIT,
        |t| wheel_check(t).is_ok(),
        &mut absent,
    );
    swipe(
        &mut |action, time_ms| {
            proxy
                .inject_pointer_at(action, time_ms)
                .map_err(|e| e.to_string())
        },
        input_time_ms(),
        &mut || std::thread::sleep(Duration::from_millis(SWIPE_STEP_MS)),
    )?;
    // the fling ends idle (state 0) before the drag
    wait_until(
        "swipe-idle",
        app_log,
        FLING_WAIT,
        |t| {
            swipe_check(t).is_ok()
                && t.rfind("AtlWindow: list state=0") > t.rfind("AtlWindow: list state=2")
        },
        &mut absent,
    );
    let drag_from = std::fs::read_to_string(app_log)
        .map_err(|e| e.to_string())?
        .len();
    let mut drag = vec![PointerAction::Enter { x, y }, press(true)];
    for step in 1..=SCROLL_STEPS {
        drag.push(PointerAction::Motion {
            x,
            y: y - DRAG_PX * f64::from(step) / f64::from(SCROLL_STEPS),
        });
    }
    drag.push(press(false));
    inject(&proxy, drag)?;
    until(&Wait::log(
        "list-scroll",
        "the list did not scroll after the drag",
        LINE_WAIT,
        app_log,
        &|t: &str| {
            t.get(drag_from..)
                .is_some_and(|after| after.contains("AtlWindow: list first="))
        },
    ))?;
    // two fingers on the touchscreen, once the drag's fling is idle; a miss leaves the touch check to fail alone
    wait_until(
        "touch-idle",
        app_log,
        FLING_WAIT,
        |t| t.rfind("AtlWindow: list state=0") > t.rfind("AtlWindow: list state=2"),
        &mut absent,
    );
    let (x2, step) = (x + TOUCH_GAP_PX, DRAG_PX / f64::from(SCROLL_STEPS));
    let mut fingers = vec![
        TouchAction::Down { id: 0, x, y },
        TouchAction::Down { id: 1, x: x2, y },
    ];
    for n in 1..=SCROLL_STEPS {
        let y = y - step * f64::from(n);
        fingers.push(TouchAction::Motion { id: 0, x, y });
        fingers.push(TouchAction::Motion { id: 1, x: x2, y });
    }
    fingers.extend([TouchAction::Up { id: 1 }, TouchAction::Up { id: 0 }]);
    for action in fingers {
        proxy.inject_touch(action).map_err(|e| e.to_string())?;
    }
    wait_until(
        "touch",
        app_log,
        LINE_WAIT,
        |t| touch_check(t).is_ok(),
        &mut absent,
    );
    wait_line(app_log, FINAL_LINE)?;
    // the final frame's picture, once the scenes stop
    probe.record_settled();
    // the mouse's side buttons last, over the label (not clickable): BTN_SIDE is back, BTN_EXTRA forward; the break sends BTN_LEFT for the back press, so no back key comes
    let (x, y) = centre("label")?;
    let back = if break_mouse_back { BTN_LEFT } else { BTN_SIDE };
    let button = |button: u32, pressed: bool| PointerAction::Button { button, pressed };
    inject(
        &proxy,
        vec![
            PointerAction::Enter { x, y },
            button(back, true),
            button(back, false),
            button(BTN_EXTRA, true),
            button(BTN_EXTRA, false),
        ],
    )?;
    wait_until(
        "buttons",
        app_log,
        LINE_WAIT,
        |t| buttons_check(t).is_ok(),
        &mut absent,
    );
    // Esc twice: the first clears the text field's focus (TextView ESCAPE, handled), the second no view consumes: its fallback (esc-back on) is BACK; the checks judge the whole log at the end, so a late BACK with esc-back off still fails
    let key = |code: u32, pressed: bool| proxy.inject_key(code, pressed).map_err(|e| e.to_string());
    for _ in 0..2 {
        key(KEY_ESC, true)?;
        key(KEY_ESC, false)?;
    }
    wait_until(
        "esc-back",
        app_log,
        LINE_WAIT,
        |t| esc_back_check(t, esc_back).is_ok(),
        &mut absent,
    );
    // the idle window: nothing is injected, so the app must request no frame (`idle`); the composer's parking is not observed
    std::thread::sleep(IDLE_SETTLE);
    let from = log_len(app_log)?;
    std::thread::sleep(IDLE_WINDOW);
    let to = log_len(app_log)?;
    tap(centre("button")?)?;
    wait_line(app_log, RESUME_CLICK_LINE)?;
    wait_until(
        "resume",
        app_log,
        LINE_WAIT,
        |t| t.contains(RESUME_LINE),
        &mut absent,
    );
    Ok(Liveness {
        answered: false,
        silent: false,
        resumed_ms: None,
        configured: Vec::new(),
        idle: Some(Idle { from, to }),
        minimized: false,
        web_processes: None,
        renderer: None,
        web_nice: Vec::new(),
        absent,
    })
}

/// The mouse-touch stage's probe (window.rs `Stage::MouseTouch`): after the first present, one mouse drag on the list (press, DRAG_PX up in SCROLL_STEPS motions, release).
/// With the desktop adaptation on, the press is a finger ([`mouse_touch_check`] judges the touches); the drive only waits for the list's scroll and for that check, so a miss is the check's to report.
pub fn drive_mouse_touch(proxy: Proxy, app_log: &Path) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "software-frame",
        "the fixture never logged its software frame",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(SOFTWARE_LINE),
    ))?;
    await_presented(app_log)?;
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let r = widget(&text, "list")?;
    let (x, y) = content_to_surface(
        &text,
        ((r.left + r.width / 2) as f64, (r.top + r.height / 2) as f64),
    )?;
    let drag_from = text.len();
    let mut drag = vec![PointerAction::Enter { x, y }, press(true)];
    for step in 1..=SCROLL_STEPS {
        drag.push(PointerAction::Motion {
            x,
            y: y - DRAG_PX * f64::from(step) / f64::from(SCROLL_STEPS),
        });
    }
    drag.push(press(false));
    inject(&proxy, drag)?;
    let mut absent = Vec::new();
    wait_until(
        "mouse-list-scroll",
        app_log,
        LINE_WAIT,
        |t| {
            t.get(drag_from..)
                .is_some_and(|after| after.contains("AtlWindow: list first="))
        },
        &mut absent,
    );
    wait_until(
        "mouse-touch",
        app_log,
        LINE_WAIT,
        |t| mouse_touch_check(t).is_ok(),
        &mut absent,
    );
    Ok(Liveness {
        answered: false,
        silent: false,
        resumed_ms: None,
        configured: Vec::new(),
        idle: None,
        minimized: false,
        web_processes: None,
        renderer: None,
        web_nice: Vec::new(),
        absent,
    })
}

/// The mouse drag on the list with the adaptation on: one finger from the touchscreen, AOSP InputDevice.SOURCE_TOUCHSCREEN (source 4098 = 0x1002) on TOUCHSCREEN_DEVICE, as DOWN(0) 1 pointer, MOVE(2)s, UP(1) 1 pointer.
/// No mouse press reaches the app (source 8194 = AOSP SOURCE_MOUSE 0x2002), no hover enters with the finger (as [`touch_check`]), and the list scrolls after the DOWN.
fn mouse_touch_check(app: &str) -> Result<String, String> {
    let lines: Vec<&str> = app.lines().collect();
    let from_screen = |l: &str| touch_field(l, "source") == Some(SOURCE_TOUCHSCREEN);
    let first = lines
        .iter()
        .position(|l| from_screen(l))
        .ok_or("no touchscreen event: the drag reached the app as a mouse")?;
    let last = lines.iter().rposition(|l| from_screen(l)).unwrap_or(first);
    if let Some(l) = lines
        .iter()
        .find(|l| touch(l).is_some() && touch_field(l, "source") == Some(SOURCE_MOUSE))
    {
        return Err(format!("a mouse press reached the app: {l}"));
    }
    // the crossing reaches the app before the finger's DOWN: look from the line before it
    if let Some(l) = lines[first.saturating_sub(1)..=last]
        .iter()
        .find(|l| generic(l) == Some(ACTION_HOVER_ENTER))
    {
        return Err(format!("a mouse hover entered with the finger: {l}"));
    }
    let mut seq: Vec<(i64, i64)> = Vec::new();
    for l in lines[first..].iter().filter(|l| from_screen(l)) {
        if touch_field(l, "device") != Some(TOUCHSCREEN_DEVICE) {
            return Err(format!("a touchscreen event from another device: {l}"));
        }
        let (action, _) = touch(l).ok_or("unparsed touch line")?;
        let step = (i64::from(action), touch_field(l, "pointers").unwrap_or(0));
        // repeated MOVEs are one step
        if seq.last() != Some(&step) {
            seq.push(step);
        }
    }
    let want = [
        (i64::from(ACTION_DOWN), 1),
        (i64::from(ACTION_MOVE), 1),
        (i64::from(ACTION_UP), 1),
    ];
    if seq != want {
        return Err(format!(
            "touchscreen (action, pointers) {seq:?}, want {want:?}"
        ));
    }
    let before = position_before(&lines, first);
    let after = lines[first..]
        .iter()
        .filter_map(|l| list_position(l))
        .max()
        .unwrap_or(before);
    if after <= before {
        return Err(format!(
            "the drag did not scroll the list: position {before} -> {after}"
        ));
    }
    Ok(format!(
        "the drag reached the touchscreen as one finger (source {SOURCE_TOUCHSCREEN}, device {TOUCHSCREEN_DEVICE}) {seq:?}; list position {before} -> {after}"
    ))
}

/// The mouse-touch stage's sub-gates: the probe's drive (every injection got its answer) and the drag's touches.
pub fn mouse_touch_checks(app: &str, probe: &Result<Liveness, String>) -> Checks {
    Checks {
        subs: vec![(
            "probe",
            probe
                .as_ref()
                .map(|_| "every injection got its answer".to_owned())
                .map_err(Clone::clone),
        )],
        timed: vec![line_timed(
            ("mouse-touch", mouse_touch_check(app)),
            probe,
            &[
                ("mouse-touch", lacks_touchscreen(app)),
                ("mouse-list-scroll", lacks_scroll_after_touch(app)),
            ],
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line wait that gives up keeps its absence's budget: named as the wait, its span the bound (50 ms, the test's own).
    #[test]
    fn a_late_line_wait_keeps_its_budget() {
        let file =
            std::env::temp_dir().join(format!("atl-widgets-late-{}.log", std::process::id()));
        std::fs::write(&file, "AtlWindow: other\n").unwrap();
        let bound = Duration::from_millis(50);
        let mut absent = Vec::new();
        let seen = wait_until(
            "never",
            &file,
            bound,
            |t| t.contains("AtlWindow: wanted"),
            &mut absent,
        );
        let _ = std::fs::remove_file(&file);
        assert!(!seen);
        assert_eq!(absent.len(), 1, "{absent:?}");
        assert_eq!(absent[0].wait, "never");
        assert_eq!(absent[0].span.to_ns - absent[0].span.from_ns, 50_000_000);
    }

    /// `timed`'s sub `name` ruled with the wait `wait` absent (need 100 ms) on a starved (490 of 500 ms stalled) or quiet host: (undecided?, judged red?).
    fn timed_ruled(
        timed: impl Fn(&Result<Liveness, String>) -> Vec<Timed>,
        name: &str,
        wait: &str,
        idle: Option<Idle>,
        starved: bool,
    ) -> (bool, bool) {
        use crate::starvation::samples::load;
        use crate::window::tests::{absent, ruled};
        let missed = Ok(Liveness {
            absent: vec![absent(wait, Some(100))],
            idle,
            ..Liveness::default()
        });
        let t = timed(&missed)
            .into_iter()
            .find(|t| t.sub.0 == name)
            .expect("a timed sub");
        let samples = if starved {
            load(490, 5, 500)
        } else {
            load(10, 5, 10)
        };
        ruled(t, Some(&samples))
    }

    fn widgets_ruled(
        app: &str,
        esc_back: bool,
        name: &str,
        wait: &str,
        starved: bool,
    ) -> (bool, bool) {
        timed_ruled(|l| probe_timed(app, l, esc_back), name, wait, None, starved)
    }

    /// No ACTION_SCROLL line at all: the wheel wait's absence, undecided when starved, judged on a quiet host. A scroll that came with the wrong sign is an answer: judged.
    #[test]
    fn a_missing_wheel_on_a_starved_host_is_undecided() {
        assert_eq!(
            widgets_ruled("", false, "wheel", "wheel", true),
            (true, false)
        );
        assert_eq!(
            widgets_ruled("", false, "wheel", "wheel", false),
            (false, true)
        );
        let up = "AtlWindow: generic action=8 vscroll=1.0 x=1.0 y=2.0\n";
        assert_eq!(
            widgets_ruled(up, false, "wheel", "wheel", true),
            (false, true)
        );
    }

    /// Typed keys came, but one A down short: a wrong count, judged even when starved. No typed key at all (only the mouse's): the keys wait's absence, undecided.
    #[test]
    fn a_wrong_key_count_is_judged() {
        let keyboard = i64::from(input_devices::KEYBOARD);
        let typed = |code: i64, scan: i64, meta: i64, ch: i64| {
            format!(
                "AtlWindow: key action=0 code={code} scan={scan} meta={meta} repeat=0 flags=0 device={keyboard} source=257 char={ch} kbtype=4\n"
            )
        };
        let short = [
            typed(59, 42, 0x41, 0),
            typed(29, 30, 0x41, 65),
            typed(29, 30, 0, 97),
        ]
        .concat();
        assert!(keys_check(&short).is_err());
        assert_eq!(
            widgets_ruled(&short, false, "keys", "keys", true),
            (false, true)
        );
        let mouse_only = mouse_key(0, KEYCODE_BACK, i64::from(input_devices::POINTER), 0);
        assert_eq!(
            widgets_ruled(&mouse_only, false, "keys", "keys", true),
            (true, false)
        );
    }

    /// Every typed down right, no repeat: the key-repeat wait's absence, undecided when starved. A first repeat with the wrong count is an answer: judged.
    #[test]
    fn a_missing_repeat_on_a_starved_host_is_undecided() {
        let keyboard = i64::from(input_devices::KEYBOARD);
        let typed = |action: i64,
                     code: i64,
                     scan: i64,
                     meta: i64,
                     repeat: i64,
                     flags: i64,
                     ch: i64| {
            format!(
                "AtlWindow: key action={action} code={code} scan={scan} meta={meta} repeat={repeat} flags={flags} device={keyboard} source=257 char={ch} kbtype=4\n"
            )
        };
        let downs = [
            typed(0, 59, 42, 0x41, 0, 0, 0),
            typed(0, 29, 30, 0x41, 0, 0, 65),
            typed(0, 29, 30, 0, 0, 0, 97),
            typed(0, 29, 30, 0, 0, 0, 97),
        ]
        .concat();
        assert_eq!(
            widgets_ruled(&downs, false, "keys", "key-repeat", true),
            (true, false)
        );
        let wrong = format!("{downs}{}", typed(0, 29, 30, 0, 2, 0x80, 97));
        assert!(keys_check(&wrong).is_err());
        assert_eq!(
            widgets_ruled(&wrong, false, "keys", "key-repeat", true),
            (false, true)
        );
    }

    /// The swipe's steps carry their schedule's stamps, not the delivery time.
    #[test]
    fn swipe_steps_keep_their_schedule() {
        let t0 = 1_000_000;
        let mut got = Vec::new();
        swipe(
            &mut |action, time_ms| {
                got.push((action, time_ms));
                Ok(())
            },
            t0,
            &mut || {},
        )
        .unwrap();
        let finger = PointerAction::Finger {
            dx: 0.0,
            dy: -SWIPE_STEP_PX,
        };
        let mut want: Vec<(PointerAction, u32)> = (0..6).map(|i| (finger, t0 + i * 10)).collect();
        want.push((PointerAction::FingerStop, t0 + 60));
        assert_eq!(got, want);
    }

    /// esc-back off: Esc came with wrong flags and no BACK -> a wrong answer, never excused (no BACK is the off pass). On, Esc right and no BACK -> the wait's absence, undecided.
    #[test]
    fn an_esc_back_off_failure_is_never_excused() {
        let esc_twice = |flags: i64| {
            [0, 1, 0, 1]
                .map(|a| keyboard_key(a, KEYCODE_ESCAPE, flags))
                .concat()
        };
        let wrong = esc_twice(0);
        assert!(esc_back_check(&wrong, false).is_err());
        assert_eq!(
            widgets_ruled(&wrong, false, "esc-back", "esc-back", true),
            (false, true)
        );
        let right = esc_twice(FLAG_FROM_SYSTEM);
        assert_eq!(
            widgets_ruled(&right, true, "esc-back", "esc-back", true),
            (true, false)
        );
    }

    /// One cursor line missing: the wait's absence, undecided. All four present but out of order: an answer, judged.
    #[test]
    fn a_missing_cursor_line_on_a_starved_host_is_undecided() {
        let [text, arrow, set_text, set_arrow] = CURSOR_LINES;
        let partial = format!("{text}\n{arrow}\n{set_text}\n");
        assert_eq!(
            widgets_ruled(&partial, false, "cursor", "cursor", true),
            (true, false)
        );
        let reversed = format!("{arrow}\n{set_arrow}\n{text}\n{set_text}\n");
        assert!(cursor_check(&reversed).is_err());
        assert_eq!(
            widgets_ruled(&reversed, false, "cursor", "cursor", true),
            (false, true)
        );
    }

    /// A resume frame only inside the idle window (none after it): the resume wait's absence, undecided; the window's own frame is idle's to judge.
    #[test]
    fn a_resume_frame_before_the_tap_is_missing() {
        let window = format!("{RESUME_LINE}\n");
        let app = format!("{window}{RESUME_CLICK_LINE}\n");
        let idle = Some(Idle {
            from: 0,
            to: window.len(),
        });
        let ruled = |starved| {
            timed_ruled(
                |l| probe_timed(&app, l, false),
                "resume",
                "resume",
                idle,
                starved,
            )
        };
        assert_eq!(ruled(true), (true, false));
        assert_eq!(ruled(false), (false, true));
    }

    /// mouse-touch: the drag reached the app as a mouse press, no touchscreen line -> the mouse-touch wait's absence, undecided. A touchscreen line plus a mouse press: an answer, judged.
    #[test]
    fn a_mouse_press_next_to_the_finger_is_judged() {
        let mouse =
            format!("AtlWindow: touch action=0 x=1.0 y=2.0 class=0 source={SOURCE_MOUSE}\n");
        let finger = format!(
            "AtlWindow: touch action=0 x=1.0 y=2.0 class=0 source={SOURCE_TOUCHSCREEN} pointers=1 device={TOUCHSCREEN_DEVICE}\n"
        );
        let ruled = |app: &str| {
            let app = app.to_owned();
            timed_ruled(
                move |l| mouse_touch_checks(&app, l).timed,
                "mouse-touch",
                "mouse-touch",
                None,
                true,
            )
        };
        assert_eq!(ruled(&mouse), (true, false));
        assert_eq!(ruled(&format!("{finger}{mouse}")), (false, true));
    }

    /// The laptop run's services lines (2880x1800 at scale 1.6, 120 Hz; the run started at the gates' fixed 1280x800 at 160 dpi): the window's report changed the display, so `display` fails; the same
    /// report equal to the start display passes; no report at all fails (the probe never answered).
    #[test]
    fn display_check_wants_the_monitor_as_the_start_display() {
        let fixed = DisplayModel::parse_arg("1280x800@120,160,0").expect("parse");
        let monitor = DisplayModel::parse_arg("2880x1800@120,256,0").expect("parse");
        let changed = "services: monitor 2880x1800@120,256,0 from uid 10002: display 2880x1800@120,256,0\nservices: display change told 0 display callbacks, 2 processes\n";
        let e = display_check(changed, fixed).expect_err("a changed display");
        assert!(e.contains("2880x1800@120,256,0"), "{e}");
        let unchanged = "services: monitor 2880x1800@120,256,0 from uid 10002: display 2880x1800@120,256,0 unchanged\n";
        assert!(display_check(unchanged, monitor).is_ok());
        assert!(display_check("services: window relayout x\n", monitor).is_err());
    }

    /// A log with one line before the idle window, the window's text, then the resume tap's lines.
    fn idle_log(window: &str) -> (String, Idle) {
        let before = "AtlWindow: list state=0\n";
        let resumed = format!("{RESUME_CLICK_LINE}\n{RESUME_LINE} time=7\n");
        let idle = Idle {
            from: before.len(),
            to: before.len() + window.len(),
        };
        (format!("{before}{window}{resumed}"), idle)
    }

    /// `idle` wants no frame callback in the window; `resume` wants the tap's frame callback after it.
    #[test]
    fn idle_checks_want_no_frame_in_the_window_and_a_resume_frame() {
        let hz = 60.0;
        let (quiet, idle) = idle_log("");
        assert!(idle_check(Some(idle), &quiet, hz).is_ok());
        assert!(resume_check(Some(idle), &quiet).is_ok());
        // the fixture keeps invalidating: a frame callback in the window
        let (busy, idle) = idle_log("AtlWindow: frame 32 time=9\n");
        assert!(idle_check(Some(idle), &busy, hz).is_err());
        // no resume tap in the log: nothing after the window
        assert!(resume_check(Some(Idle { from: 0, to: 0 }), "no tap\n").is_err());
    }

    /// The Button at left 16, top 49, 88x48: centre (60, 73), as a real run logs it.
    const BUTTON: &str = "AtlWindow: layout button left=16 top=49 width=88 height=48\n";

    /// One mouse key line as Main logs it (`key` format, source mouse).
    fn mouse_key(action: u32, code: i64, device: i64, flags: i64) -> String {
        format!(
            "AtlWindow: key action={action} code={code} scan=0 meta=0 repeat=0 flags={flags} device={device} source={SOURCE_MOUSE} char=0 kbtype=0\n"
        )
    }

    /// Back and forward down and up from the pointer, and the back callback: the probe's last step passes; a missing back key, an uncanceled back up or a missing callback fails it.
    #[test]
    fn buttons_check_wants_back_and_forward_from_the_mouse() {
        let pointer = i64::from(input_devices::POINTER);
        let back_up = mouse_key(1, KEYCODE_BACK, pointer, FLAG_CANCELED);
        let good = [
            mouse_key(0, KEYCODE_BACK, pointer, 0),
            back_up.clone(),
            mouse_key(0, KEYCODE_FORWARD, pointer, 0),
            mouse_key(1, KEYCODE_FORWARD, pointer, 0),
        ]
        .concat()
            + "AtlWindow: back callback\n";
        assert!(buttons_check(&good).is_ok());
        assert!(buttons_check(&good.replace(&mouse_key(0, KEYCODE_BACK, pointer, 0), "")).is_err());
        assert!(
            buttons_check(&good.replace(&back_up, &mouse_key(1, KEYCODE_BACK, pointer, 0)))
                .is_err()
        );
        assert!(buttons_check(&good.replace("AtlWindow: back callback\n", "")).is_err());
        // logcat prefixes every line of a real run
        let logcat = good.replace(
            "AtlWindow: back callback\n",
            "1793995016.872 5227.437     2     2 I liblog/AtlWindow: back callback\n",
        );
        assert!(buttons_check(&logcat).is_ok());
    }

    fn keyboard_key(action: u32, code: i64, flags: i64) -> String {
        let keyboard = input_devices::KEYBOARD;
        format!(
            "AtlWindow: key action={action} code={code} scan=1 meta=0 repeat=0 flags={flags} device={keyboard} source={SOURCE_KEYBOARD} char=0 kbtype=4\n"
        )
    }

    /// Esc twice (the first consumed by the focused field), then the fallback BACK (0x408 down, 0x428 up) and one callback after Esc: passes with esc-back on, in either interleaving; the mouse's earlier callback does not count; off wants no BACK; one Esc is not the step.
    #[test]
    fn esc_back_check_wants_the_fallback_back_after_esc() {
        // 0x408 = 1032, 0x428 = 1064 (input.h FALLBACK 0x400 | FROM_SYSTEM 0x8, + CANCELED 0x20)
        let first_esc = [
            keyboard_key(0, KEYCODE_ESCAPE, 8),
            keyboard_key(1, KEYCODE_ESCAPE, 8),
        ]
        .concat();
        let mouse = format!("AtlWindow: back callback\n{first_esc}");
        let (esc_down, esc_up) = (
            keyboard_key(0, KEYCODE_ESCAPE, 8),
            keyboard_key(1, KEYCODE_ESCAPE, 8),
        );
        let single = format!("AtlWindow: back callback\n{esc_down}{esc_up}");
        assert!(esc_back_check(&single, false).is_err());
        let (back_down, back_up) = (
            keyboard_key(0, KEYCODE_BACK, 1032),
            keyboard_key(1, KEYCODE_BACK, 1064),
        );
        let good =
            format!("{mouse}{esc_down}{esc_up}{back_down}{back_up}AtlWindow: back callback\n");
        assert!(esc_back_check(&good, true).is_ok());
        let raced =
            format!("{mouse}{esc_down}{back_down}{esc_up}{back_up}AtlWindow: back callback\n");
        assert!(esc_back_check(&raced, true).is_ok());
        let none = format!("{mouse}{esc_down}{esc_up}");
        assert_eq!(
            esc_back_check(&none, true),
            Err("no BACK key after Esc".to_owned())
        );
        assert!(esc_back_check(&none, false).is_ok());
        assert!(esc_back_check(&good, false).is_err());
        let plain_back = good.replace(&back_down, &keyboard_key(0, KEYCODE_BACK, 8));
        assert!(esc_back_check(&plain_back, true).is_err());
        let no_callback = format!("{mouse}{esc_down}{esc_up}{back_down}{back_up}");
        assert!(esc_back_check(&no_callback, true).is_err());
        // the mouse-buttons sub-gate counts only the callbacks before Esc
        let pointer = i64::from(input_devices::POINTER);
        let buttons = [
            mouse_key(0, KEYCODE_BACK, pointer, 0),
            mouse_key(1, KEYCODE_BACK, pointer, FLAG_CANCELED),
            mouse_key(0, KEYCODE_FORWARD, pointer, 0),
            mouse_key(1, KEYCODE_FORWARD, pointer, 0),
        ]
        .concat();
        assert!(buttons_check(&format!("{buttons}{good}")).is_ok());
    }

    #[test]
    fn header_check_wants_the_buttons_tap_first() {
        // CSD origin as labwc gives it: 12 px shadow + header (> HEADER_POINT.y = 20)
        let csd = "atl-platform-ui: content origin x=12 y=51 scale=1\n";
        let tap = format!("{csd}{BUTTON}AtlWindow: touch action=0 x=60.0 y=73.0\n");
        assert!(header_check(&tap).is_ok_and(|s| s.starts_with("proxy injected")));
        // a header press that leaked: content y is above the content's origin
        let leak = format!("{csd}{BUTTON}AtlWindow: touch action=0 x=86.0 y=-31.0\n{tap}");
        assert!(header_check(&leak).is_err());
        assert!(header_check(&format!("{csd}{BUTTON}")).is_err());
        assert!(header_check(BUTTON).is_err(), "no origin line");
    }

    /// Tiled (Hyprland, laptop run 2026-11-18, scale 1.6): content at 0,0, no header press. The Button 141x77 at (26, 78), the tap at its centre (96, 116) over 1.6 as a wl_fixed surface point
    /// lands at (95.59961, 115.59961) -- inside. A header press there, (100, 20) logical = (160, 32) px, is above the Button. An origin with chrome too thin to press is red.
    #[test]
    fn header_check_without_a_header_bar() {
        let tiled = "atl-platform-ui: content origin x=0 y=0 scale=1.6\nAtlWindow: layout button left=26 top=78 width=141 height=77\n";
        let tap = format!("{tiled}AtlWindow: touch action=0 x=95.59961 y=115.59961\n");
        assert!(header_check(&tap).is_ok_and(|s| s.starts_with("no header bar")));
        let pressed = format!("{tiled}AtlWindow: touch action=0 x=160.0 y=32.0\n{tap}");
        assert!(header_check(&pressed).is_err());
        assert!(header_bar((12.0, 12.0)).is_err());
        assert_eq!(header_bar((0.0, 0.0)), Ok(false));
        assert_eq!(header_bar((12.0, 51.0)), Ok(true));
    }

    /// The probe's tap point: content origin plus the pixel over the logged scale; the laptop run's line (origin 0,0, scale 1.6) puts the Button's centre pixel (96, 116) at (60, 72.5).
    #[test]
    fn content_to_surface_divides_by_the_scale() {
        let line = "atl-platform-ui: content origin x=0 y=0 scale=1.6\n";
        let (x, y) = content_to_surface(line, (96.0, 116.0)).expect("mapped");
        // 1.6 has no exact binary form: the quotient is within an ulp-sized step of the decimal one
        assert!(
            (x - 60.0).abs() < 1e-9 && (y - 72.5).abs() < 1e-9,
            "({x}, {y})"
        );
        let unit = "atl-platform-ui: content origin x=4 y=46 scale=1\n";
        assert_eq!(content_to_surface(unit, (60.0, 73.0)), Ok((64.0, 119.0)));
        assert!(
            content_to_surface("atl-platform-ui: content origin x=0 y=0\n", (1.0, 1.0)).is_err()
        );
    }

    /// Hover needs 9, 7, 10 with no touch between: a tap's 9, 10 alone fails, a touch between fails.
    #[test]
    fn hover_check_wants_enter_move_exit() {
        let g = |a: u32| {
            format!(
                "AtlWindow: generic action={a} vscroll=0.0 x=1.0 y=2.0
"
            )
        };
        let tap = "AtlWindow: touch action=0 x=1.0 y=2.0 class=0
";
        assert!(hover_check(&[g(9), g(7), g(10)].concat()).is_ok());
        assert!(hover_check(&[g(9), g(10)].concat()).is_err());
        assert!(hover_check(&[g(9), g(7), tap.to_owned(), g(10)].concat()).is_err());
    }

    /// Wheel down: negative VSCROLL and the list position grows after it; swipe: class-3 DOWN, MOVE, UP, the position falls, then a fling.
    #[test]
    fn wheel_and_swipe_checks_follow_the_list() {
        let pos = |first: u32, top: i32| {
            format!(
                "AtlWindow: list first={first} top={top}
"
            )
        };
        let scroll = |v: f32| {
            format!(
                "AtlWindow: generic action=8 vscroll={v} x=1.0 y=2.0
"
            )
        };
        let t = |a: u32| {
            format!(
                "AtlWindow: touch action={a} x=1.0 y=2.0 class=3
"
            )
        };
        assert!(wheel_check(&[pos(0, 0), scroll(-5.0), pos(6, -10)].concat()).is_ok());
        assert!(wheel_check(&[pos(0, 0), scroll(5.0), pos(6, -10)].concat()).is_err());
        assert!(wheel_check(&[pos(0, 0), scroll(-5.0)].concat()).is_err());
        let fling = "AtlWindow: list state=2
"
        .to_owned();
        let swipe = [pos(6, -10), t(0), t(2), pos(5, -3), t(1), fling.clone()].concat();
        assert!(swipe_check(&swipe).is_ok());
        assert!(swipe_check(&[pos(6, -10), t(0), t(2), pos(5, -3), t(1)].concat()).is_err());
        assert!(swipe_check(&[pos(6, -10), t(0), t(2), pos(7, -3), t(1), fling].concat()).is_err());
    }

    #[test]
    fn readback_check_wants_the_final_frame_and_a_change() {
        // digests only: the check reads no pixels
        let pictures = |first: u64, last: u64| {
            Mutex::new(capture::Seen {
                pictures: [first, last]
                    .into_iter()
                    .map(|digest| {
                        Ok(capture::Shot {
                            size: (640, 400),
                            digest,
                            rgba: Vec::new(),
                        })
                    })
                    .collect(),
                ..Default::default()
            })
        };
        let app = |want: u64| format!("AtlWindow: final frame fnv1a64={want:016x}\n");
        let (aa, bb, cc) = (0xaa, 0xbb, 0xcc);
        assert!(readback_check(&pictures(aa, bb), &app(bb)).is_ok());
        assert!(readback_check(&pictures(aa, cc), &app(bb)).is_err());
        assert!(readback_check(&pictures(bb, bb), &app(bb)).is_err());
    }

    /// A fixture `touch` line (Main.java's format), class 0, `pointers` down, from `source` on `device`.
    fn touch_at(action: u32, source: i64, pointers: u32, device: i64) -> String {
        format!(
            "AtlWindow: touch action={action} x=1.0 y=2.0 class=0 source={source} pointers={pointers} device={device}\n"
        )
    }

    /// One finger from the touchscreen, DOWN, MOVEs, UP, the list moving after the DOWN; the mouse's own drag and a hover are refused.
    #[test]
    fn mouse_touch_check_wants_one_finger_from_the_touchscreen() {
        // AOSP InputDevice: SOURCE_CLASS_POINTER 0x2 | the touchscreen bit 0x1000 = 4098; | the mouse bit 0x2000 = 8194
        assert_eq!(SOURCE_TOUCHSCREEN, 4098);
        assert_eq!(SOURCE_MOUSE, 8194);
        let pos = |first: u32, top: i32| format!("AtlWindow: list first={first} top={top}\n");
        let finger = |action: u32| touch_at(action, 4098, 1, TOUCHSCREEN_DEVICE);
        let drag = [
            pos(0, 0),
            finger(0),
            finger(2),
            finger(2),
            finger(1),
            pos(2, -10),
        ]
        .concat();
        assert!(mouse_touch_check(&drag).is_ok());
        // a mouse press left in the log: the button was not made a finger
        assert!(mouse_touch_check(&[drag.clone(), touch_at(0, 8194, 1, 1)].concat()).is_err());
        // the adaptation off: the same gesture is the mouse's, and no touchscreen event exists
        let mouse_drag = [
            pos(0, 0),
            touch_at(0, 8194, 1, 1),
            touch_at(2, 8194, 1, 1),
            pos(2, -10),
            touch_at(1, 8194, 1, 1),
        ]
        .concat();
        assert!(mouse_touch_check(&mouse_drag).is_err());
        // a second pointer, a touch from another device, a hover entering with the finger, a list that stays put
        let two = [
            pos(0, 0),
            finger(0),
            touch_at(5, 4098, 2, TOUCHSCREEN_DEVICE),
            finger(2),
            finger(1),
            pos(2, -10),
        ]
        .concat();
        assert!(mouse_touch_check(&two).is_err());
        let other = [
            pos(0, 0),
            finger(0),
            touch_at(2, 4098, 1, 1),
            finger(1),
            pos(2, -10),
        ]
        .concat();
        assert!(mouse_touch_check(&other).is_err());
        let hover = "AtlWindow: generic action=9 vscroll=0.0 x=1.0 y=2.0\n".to_owned();
        let hovered = [
            pos(0, 0),
            hover,
            finger(0),
            finger(2),
            finger(1),
            pos(2, -10),
        ]
        .concat();
        assert!(mouse_touch_check(&hovered).is_err());
        assert!(mouse_touch_check(&[pos(0, 0), finger(0), finger(2), finger(1)].concat()).is_err());
    }

    /// The existing list row keeps the mouse's drag: source 8194; a touchscreen drag (source 4098) is not that row's drag.
    #[test]
    fn list_check_wants_the_mouse_drag() {
        let pos = |first: u32, top: i32| format!("AtlWindow: list first={first} top={top}\n");
        let drag = |source: i64| {
            [
                pos(0, 0),
                touch_at(0, source, 1, 1),
                touch_at(2, source, 1, 1),
                pos(2, -10),
                touch_at(1, source, 1, 1),
            ]
            .concat()
        };
        assert!(list_check(&drag(8194)).is_ok());
        assert!(list_check(&drag(4098)).is_err());
    }
}
