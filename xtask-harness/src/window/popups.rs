// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `popups` of `xtask test window`: which window of one Task takes a click (xtask-harness/testdata/popups, Main.java), UI mode at scale 1.
//! The fixture runs one scene at a time: it shows the scene's windows, logs `popups ready <scene> <x> <y>`, logs each window's events as `popups <scene>: <window> <event>` and ends the scene.
//! `popups scroll <kind> <x> <y>` asks for a scroll there ([`scroll_actions`]).
//! Two more lines ask the probe for a desktop action: `popups resize <w> <h>` configures the window, `popups grab <x> <y>` presses there and takes the pointer away (wl_pointer.leave and no release, a compositor's interactive move or resize grab).
//! The probe clicks every ready point with real wl_pointer events; the expectation of each scene is AOSP's InputDispatcher over WindowManager's window order ([`EXPECTED`]), worked out here, never from the code under test.
//! `--break-input-frames` (every window's frame endless) must fail `watch`: a window that is not touch modal then holds every point.

use std::path::Path;
use std::time::Duration;

use super::widgets::{inject, press};
use super::{ACK_WAIT, Checks, Liveness, await_presented, content_origin};
use crate::wait::{Miss, Wait, until};
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy};

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/popups";
/// The marker (Main.java onResume).
pub const MARKER: &str = "AtlWindow: onResume reached";
/// The fixture's line naming the point to click.
const READY: &str = "AtlWindow: popups ready ";
/// The fixture's line after its last scene.
const DONE: &str = "AtlWindow: popups done";
/// The fixture's line asking for a press the desktop takes over.
const GRAB: &str = "AtlWindow: popups grab ";
/// The fixture's line asking for a scroll over a point.
const SCROLL: &str = "AtlWindow: popups scroll ";
/// The fixture's line asking for a window size.
const RESIZE: &str = "AtlWindow: popups resize ";
/// The serial of the probe's configure: the stage's one, above the compositor's (wayland_proxy).
const RESIZE_SERIAL: u32 = 0xA7C0_0301;
/// A scene's next ready point: its settle and the scene before it, whose click may never be logged (Main.java LOST_MS = 8 s).
const SCENE_WAIT: Duration = Duration::from_secs(30);

/// Each scene's log, sorted: a window's ACTION_DOWN / ACTION_OUTSIDE (`down` / `outside`), its button's click, its cancel and dismiss.
const EXPECTED: &[(&str, &[&str])] = &[
    // a dialog opened by a click takes the next one
    (
        "opened",
        &[
            "activity click",
            "activity down",
            "dialog click",
            "dialog down",
        ],
    ),
    // a modal dialog takes the outside click and cancels
    ("outside", &["dialog cancel", "dialog down"]),
    ("popup", &["popup click", "popup down"]),
    ("popup-outside", &["popup dismiss", "popup down"]),
    // not focusable: not modal, the activity takes the click and the watching popup is told and dismisses
    (
        "watch",
        &["activity down", "popup dismiss", "popup outside"],
    ),
    // added untouchable, then made touchable by a relayout
    ("update", &["popup click", "popup down"]),
    // a dialog shown before its activity's window stays above it
    ("early", &["dialog click", "dialog down"]),
    // a sub-window of the activity's window stays below a dialog added before it
    ("under", &["dialog click", "dialog down"]),
    // an invisible window takes no input
    ("hidden", &["activity down"]),
    // outside the touchable region the click falls through
    ("region", &["activity down"]),
    // the window shrinks under a showing dialog: it still takes the outside click and cancels, then the activity takes a click
    (
        "resized",
        &[
            "activity click",
            "activity down",
            "dialog cancel",
            "dialog down",
        ],
    ),
    // a press the desktop takes over is cancelled (InputDispatcher's pointer pilfer); the clicks after it reach their windows
    (
        "grabbed",
        &[
            "activity cancel",
            "activity click",
            "activity down",
            "activity down",
            "dialog cancel",
            "dialog down",
        ],
    ),
    // part of a wheel detent (WSLg's Weston: no axis_source, never an axis_stop) is ACTION_SCROLL, not a finger: the popup's outside click dismisses it and the activity takes the next
    (
        "scroll-wheel",
        &[
            "activity click",
            "activity down",
            "popup dismiss",
            "popup down",
        ],
    ),
    // a finger scroll that stops is a touch of the popup (its DOWN) and leaves nothing open
    (
        "scroll-finger",
        &[
            "activity click",
            "activity down",
            "popup dismiss",
            "popup down",
            "popup down",
        ],
    ),
    // a finger scroll whose stop never comes: the next press ends it (a new DOWN resets)
    (
        "scroll-lost",
        &[
            "activity click",
            "activity down",
            "popup dismiss",
            "popup down",
            "popup down",
        ],
    ),
    // the pointer leaves mid-scroll, so no stop comes: the finger is cancelled
    (
        "scroll-leave",
        &[
            "activity click",
            "activity down",
            "popup cancel",
            "popup dismiss",
            "popup down",
            "popup down",
        ],
    ),
];

/// The fixture's lines asking for a probe step, in log order.
fn step_of(line: &str) -> Option<Step> {
    let after = |tag: &str| line.split_once(tag).map(|(_, rest)| rest);
    if after(READY).is_some() {
        point(line).ok().map(|(x, y)| Step::Click(x, y))
    } else if after(GRAB).is_some() {
        point(line).ok().map(|(x, y)| Step::Grab(x, y))
    } else if let Some(rest) = after(SCROLL) {
        let kind = rest.split_whitespace().next()?;
        let kind = SCROLLS.iter().find(|k| **k == kind)?;
        point(line).ok().map(|(x, y)| Step::Scroll(kind, x, y))
    } else {
        after(RESIZE)?;
        point(line)
            .ok()
            .map(|(w, h)| Step::Resize(w as i32, h as i32))
    }
}

/// The fixture's scroll kinds ([`scroll_actions`]).
const SCROLLS: &[&str] = &["wheel", "finger", "lost", "leave"];

/// A scroll of `kind` with the pointer over its point: `wheel` three parts of a detent, `finger` three touchpad steps and the lift, `lost` the steps with no lift, `leave` the steps then the pointer gone.
fn scroll_actions(kind: &str) -> Vec<PointerAction> {
    let mut out = vec![
        match kind {
            "wheel" => PointerAction::WheelPartial { value: 3.0 },
            _ => PointerAction::Finger { dx: 0.0, dy: 30.0 },
        };
        3
    ];
    match kind {
        "finger" => out.push(PointerAction::FingerStop),
        "leave" => out.push(PointerAction::Leave),
        _ => {}
    }
    out
}

/// One probe step: a click, a taken-over press or a scroll at a screen point, or a window configure.
#[derive(Debug, PartialEq)]
enum Step {
    Click(f64, f64),
    Grab(f64, f64),
    Scroll(&'static str, f64, f64),
    Resize(i32, i32),
}

/// Takes each step the fixture logs, in order, until it says it is done.
pub fn drive(proxy: Proxy, app_log: &Path) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    await_presented(app_log)?;
    let steps = |t: &str| t.lines().filter_map(step_of).count();
    let (mut taken, mut entered) = (0, false);
    loop {
        until(&Wait::log(
            "ready",
            format!("no ready point after {taken} steps"),
            SCENE_WAIT,
            app_log,
            &|t: &str| steps(t) > taken || t.contains(DONE),
        ))?;
        let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
        let Some(step) = text.lines().filter_map(step_of).nth(taken) else {
            return Ok(Liveness::default());
        };
        taken += 1;
        let (ox, oy) = content_origin(&text)?;
        let at = |x: f64, y: f64| (x + f64::from(ox), y + f64::from(oy));
        match step {
            Step::Resize(width, height) => {
                proxy
                    .inject_configure(width, height, RESIZE_SERIAL, &[])
                    .map_err(|e| e.to_string())?;
                until(&Wait::event(
                    "resize-ack",
                    "the resize was never acked",
                    ACK_WAIT,
                    &proxy.events,
                    &|e: &ProxyEvent| {
                        *e == ProxyEvent::Acked {
                            serial: RESIZE_SERIAL,
                        }
                    },
                ))?;
            }
            Step::Scroll(kind, x, y) => {
                let (x, y) = at(x, y);
                if !std::mem::replace(&mut entered, true) {
                    inject(&proxy, vec![PointerAction::Enter { x, y }])?;
                }
                inject(&proxy, vec![PointerAction::Motion { x, y }])?;
                inject(&proxy, scroll_actions(kind))?;
                entered = kind != "leave";
            }
            Step::Click(x, y) | Step::Grab(x, y) => {
                let (x, y) = at(x, y);
                if !std::mem::replace(&mut entered, true) {
                    inject(&proxy, vec![PointerAction::Enter { x, y }])?;
                }
                let release = if matches!(step, Step::Grab(..)) {
                    // the compositor takes the pointer: it leaves, the release goes to the grab, and the next step enters again
                    entered = false;
                    PointerAction::Leave
                } else {
                    press(false)
                };
                inject(
                    &proxy,
                    vec![PointerAction::Motion { x, y }, press(true), release],
                )?;
            }
        }
    }
}

/// The two numbers a probe line ends with (a screen point = Task pixel, or a size).
fn point(line: &str) -> Result<(f64, f64), String> {
    let mut words = line.split_whitespace().rev();
    let mut coord = || words.next().and_then(|w| w.parse::<f64>().ok());
    let (y, x) = (coord(), coord());
    x.zip(y).ok_or_else(|| format!("no point in {line:?}"))
}

/// One sub-gate per scene: its events, sorted, are [`EXPECTED`]'s.
pub fn checks(app: &str) -> Checks {
    Checks {
        subs: EXPECTED
            .iter()
            .map(|&(scene, want)| (scene, scene_check(app, scene, want)))
            .collect(),
        timed: Vec::new(),
    }
}

fn scene_check(app: &str, scene: &str, want: &[&str]) -> Result<String, String> {
    let ended = format!("AtlWindow: popups end {scene}");
    if !app.lines().any(|l| l.ends_with(&ended)) {
        return Err("the scene never ended".to_owned());
    }
    let prefix = format!("AtlWindow: popups {scene}: ");
    let mut got: Vec<&str> = app
        .lines()
        .filter_map(|l| l.split_once(&prefix).map(|(_, e)| e.trim()))
        .collect();
    got.sort_unstable();
    if got == want {
        Ok(want.join(", "))
    } else {
        Err(format!("events {got:?}, want {want:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scene_is_judged_by_its_sorted_events_and_needs_its_end() {
        let log = "I/AtlWindow: popups ready watch 24 24\n\
                   x AtlWindow: popups watch: popup outside\n\
                   x AtlWindow: popups watch: activity down\n\
                   x AtlWindow: popups watch: popup dismiss\n\
                   x AtlWindow: popups end watch\n";
        let want = ["activity down", "popup dismiss", "popup outside"];
        assert!(scene_check(log, "watch", &want).is_ok());
        assert!(scene_check(log, "watch", &["activity down"]).is_err());
        assert!(scene_check(&log.replace("end watch", ""), "watch", &want).is_err());
        assert_eq!(
            point("x AtlWindow: popups ready watch 24 26"),
            Ok((24.0, 26.0))
        );
        assert_eq!(
            step_of("x AtlWindow: popups resize 600 500"),
            Some(Step::Resize(600, 500))
        );
        assert_eq!(
            step_of("x AtlWindow: popups grab 24 24"),
            Some(Step::Grab(24.0, 24.0))
        );
        assert_eq!(
            step_of("x AtlWindow: popups scroll leave 24 26"),
            Some(Step::Scroll("leave", 24.0, 26.0))
        );
    }
}
