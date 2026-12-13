// SPDX-License-Identifier: MIT
//! Stage `popups` of `xtask test window`: which window of one Task takes a click (xtask-harness/testdata/popups, Main.java), UI mode at scale 1.
//! The fixture runs one scene at a time: it shows the scene's windows, logs `popups ready <scene> <x> <y>`, logs each window's events as `popups <scene>: <window> <event>` and ends the scene.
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
];

/// Clicks each ready point the fixture logs, in order, until it says it is done.
pub fn drive(proxy: Proxy, app_log: &Path) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    await_presented(app_log)?;
    let mut clicked = 0;
    loop {
        until(&Wait::log(
            "ready",
            format!("no ready point after {clicked} clicks"),
            SCENE_WAIT,
            app_log,
            &|t: &str| t.matches(READY).count() > clicked || t.contains(DONE),
        ))?;
        let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
        let Some(line) = text.lines().filter(|l| l.contains(READY)).nth(clicked) else {
            return Ok(Liveness::default());
        };
        let at = ready_point(line)?;
        let (ox, oy) = content_origin(&text)?;
        let (x, y) = (at.0 + f64::from(ox), at.1 + f64::from(oy));
        if clicked == 0 {
            inject(&proxy, vec![PointerAction::Enter { x, y }])?;
        }
        inject(
            &proxy,
            vec![PointerAction::Motion { x, y }, press(true), press(false)],
        )?;
        clicked += 1;
    }
}

/// The screen point (= Task pixel) of a ready line: its last two words.
fn ready_point(line: &str) -> Result<(f64, f64), String> {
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
            ready_point("x AtlWindow: popups ready watch 24 26"),
            Ok((24.0, 26.0))
        );
    }
}
