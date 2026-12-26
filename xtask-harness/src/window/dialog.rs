// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `dialog` of `xtask test window`: a dimming dialog with surfaceInsets and a popup near the window's bottom (xtask-harness/testdata/dialog, Main.java), software windows, UI mode at scale 1.
//! The picture is worked out here from the fixture's spec (its colours and sizes, the window size and anchor rectangle it logs), never from the code under test:
//! - popup: PopupWindow.showAsDropDown finds no room below the anchor inside the display frame (= the Task, WindowLayout.java:86-87), so it opens above it: left = anchor left, bottom = anchor top
//!   (PopupWindow.tryFitVertical, PopupWindow.java:1828-1834);
//! - dialog: centred (gravity 0, Gravity.apply), its content at the frame; the surface is surfaceInsets larger on each side and placed that far up-left (WindowState.transformFrameToSurfacePosition),
//!   the inset ring transparent (software draw clears it, ViewRootImpl.drawSoftware);
//! - dim: every pixel below the dialog times (1 - dimAmount): a black colour layer at alpha dimAmount over the Task, just below the dialog (Dimmer.java:169-173, DimmerAnimationHelper.java:257, :286-293).
//!
//! Sub-gates ([`checks`]): shown (the dialog drew), see-through (the picture while Sub, a floating activity, is on top: Main's windows stay below it, dimmed once, by the Task's topmost dimming window:
//! Task.mDimmer holds one dim, Dimmer.java adjustAppearance, the last window of prepareSurfaces' bottom -> top walk wins), readback (the last settled readback is that picture), pong, controls (no dim / surface origin without the insets / popup below the anchor each give
//! another picture, so each would fail the readback), touch (real wl_pointer drags on the off-origin dialog, before and after a resize with it open, reach it in its own coordinates: InputDispatcher's
//! per-window transform, raw coordinates staying the Task's; `--break-input-frames` must fail it). The readback is the picture at the resized size.
//! The resize is live, not a relaunch: Main declares `configChanges` for it (testdata/dialog AndroidManifest.xml).
//! Without it AOSP's SizeConfigurationBuckets relaunches Main when the resize crosses a screenLayout class (XLARGE opening 1440x900 -> LARGE 1000x661): Sub and the dialog come back.
//! readback, touch, consumed and minimize then fail with the relaunch verdict ([`no_relaunch`], services diag line [`RELAUNCH`]) instead of their symptom; the drags and Backs land on Sub, not Main.
//! Not a second MARKER: a green back case logs Main's onResume twice before the root Backs (Sub's Back pops Main).
//! Back is the app's first (maintainer 2026-11-12; ActivityClientController.onBackPressed:1720-1747 decides only what the app left unhandled):
//! back (Main starts Sub after the first draw; Sub leaves its Back unhandled, so the services' requestFinish finishes it, Main resumes and the services remove Sub's window; `--break-back-finish` must fail it);
//! consumed (after the resize, Main's first Back is consumed by its OnBackInvokedCallback: logged, no move to the back for it); minimize (Main's second Back is unhandled on the launcher root: the services
//! move the Task back once, the window sends `xdg_toplevel.set_minimized`, Main is not destroyed and the app is still running at the watch's end; `--break-root-minimize` (policy close) must fail it).

use std::path::Path;
use std::time::Duration;

use std::sync::Mutex;

use super::capture;
use super::widgets::{BTN_SIDE, inject, press};
use super::{
    ACK_WAIT, Checks, Liveness, PONG_WAIT, RESIZE_SETTLE, absence_of, absence_timed,
    await_presented, content_origin, line_timed, ping_timed, seen_at,
};
use crate::composer::{fnv1a64, word};
use crate::starvation::Budget;
use crate::wait::{Miss, Wait, until, within};
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy};

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/dialog";
/// The marker (Main.java onResume).
pub const MARKER: &str = "AtlWindow: onResume reached";
/// The fixture's line after the dialog's first draw: window size and anchor rectangle.
const SHOWN: &str = "AtlWindow: dialog shown ";
/// Main.java's colours (ARGB ints there), as RGBA bytes, and its sizes in pixels.
const WINDOW: [u8; 4] = [0x20, 0x40, 0x60, 0xff];
const ANCHOR: [u8; 4] = [0x60, 0x60, 0x20, 0xff];
const POPUP: [u8; 4] = [0x80, 0x40, 0x00, 0xff];
const DIALOG: [u8; 4] = [0xc0, 0x80, 0x20, 0xff];
const DIALOG_SIZE: (u32, u32) = (240, 120);
const INSET: u32 = 16;
/// Sub.java's colour and size: it floats, centred.
const SUB: [u8; 4] = [0x40, 0x80, 0x40, 0xff];
const SUB_SIZE: (u32, u32) = (120, 60);
const POPUP_SIZE: (u32, u32) = (160, 80);
/// Main.java DIM = 0.5 (Sub dims at it too): each channel under the dim is halved. Main.java keeps every dimmed channel even and at most 0x80, so the halving is exact whether the compositor's alpha is 0.5
/// or the 8-bit 128/255 (0x80 * (1 - 128/255) = 63.75 rounds to 64).
const DIM_DIVISOR: u8 = 2;
/// The fixture's line per touch on the dialog.
const TOUCH: &str = "AtlWindow: dialog touch ";
/// The back case's lines: Sub.java's onResume / onDestroy, Main.java's onDestroy and its callback's consumed Back (MARKER is Main's onResume).
const SUB_RESUMED: &str = "AtlWindow: sub onResume reached";
/// Sub.java's first draw.
const SUB_DRAWN: &str = "AtlWindow: sub drawn";
const SUB_DESTROYED: &str = "AtlWindow: sub onDestroy reached";
const DESTROYED: &str = "AtlWindow: onDestroy reached";
const CONSUMED: &str = "AtlWindow: back consumed";
/// The services' line per move to the back (activity.rs ActivityClientController::task_to_back).
const TASK_TO_BACK: &str = "services: onBackPressed: moveTaskToBack uid=";
/// The services' diag line per relaunch of an activity (activity.rs ActivityRelaunchItem; atl_diag `diag: first answered <interface>.<what>`).
const RELAUNCH: &str = "IActivityManager.configuration change relaunch (ActivityRelaunchItem)";
/// Each back wait polls this long for its line or event; a break leaves it unmet and the verdict names what is missing.
const BACK_WAIT: Duration = Duration::from_secs(5);
/// A drag starts at the dialog's centre and ends this far from it: inside the dialog, so a window-relative event stays on it.
const DRAG: (u32, u32) = (30, 20);
/// The configure with the dialog open: xdg_toplevel size and an injected serial far from the compositor's. Smaller than the opening size, so the centred dialog moves for the second drag.
/// Main's configChanges keep the screenLayout class change live (module doc).
const RESIZED: (i32, i32, u32) = (1000, 700, 0xd1a1);
/// MotionEvent ACTION_DOWN / ACTION_UP / ACTION_MOVE.
const ACTION_DOWN: u32 = 0;
const ACTION_UP: u32 = 1;
const ACTION_MOVE: u32 = 2;

/// `l,t,r,b` in window pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Rect {
    fn sized(left: u32, top: u32, (w, h): (u32, u32)) -> Rect {
        Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    fn contains(&self, x: u32, y: u32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }
}

/// What the fixture logged.
#[derive(Clone, Copy, Debug)]
struct Layout {
    width: u32,
    height: u32,
    anchor: Rect,
}

/// The window's last layout.
fn layout(app: &str) -> Result<Layout, String> {
    parse_layout(
        app.lines()
            .rfind(|l| l.contains(SHOWN))
            .ok_or("the dialog never drew")?,
    )
}

fn parse_layout(line: &str) -> Result<Layout, String> {
    let anchor: Vec<u32> = word(line, "anchor")
        .map(|s| s.split(',').filter_map(|p| p.parse().ok()).collect())
        .unwrap_or_default();
    let [left, top, right, bottom] = anchor[..] else {
        return Err(format!("no anchor= in {line}"));
    };
    let (width, height) = word(line, "window")
        .and_then(|s| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .ok_or_else(|| format!("no window= in {line}"))?;
    Ok(Layout {
        width,
        height,
        anchor: Rect {
            left,
            top,
            right,
            bottom,
        },
    })
}

/// Which rules the expected picture follows; the controls turn one off.
#[derive(Clone, Copy)]
struct Rules {
    /// the dim layer below the dialog
    dim: bool,
    /// the dialog's surface placed up-left of its frame by the insets (off: at the frame, so the content shows INSET right and down)
    surface_insets: bool,
    /// the popup flips above the anchor (off: opens below it, as with a display frame larger than the Task)
    popup_inside: bool,
    /// Sub is on top: the Task's one dim is below its window, so Main's dialog is dimmed too
    sub: bool,
}

const ALL: Rules = Rules {
    dim: true,
    surface_insets: true,
    popup_inside: true,
    sub: false,
};
/// While Sub floats over Main.
const UNDER_SUB: Rules = Rules { sub: true, ..ALL };

/// The picture of `l` under `rules`, RGBA rows of the window's width, top first.
fn picture(l: &Layout, rules: Rules) -> Vec<u8> {
    let popup_top = if rules.popup_inside {
        l.anchor.top - POPUP_SIZE.1
    } else {
        l.anchor.bottom
    };
    let popup = Rect::sized(l.anchor.left, popup_top, POPUP_SIZE);
    // Gravity.apply centre: (parent - size) / 2, integer division as in Gravity.java
    let frame = Rect::sized(
        (l.width - DIALOG_SIZE.0) / 2,
        (l.height - DIALOG_SIZE.1) / 2,
        DIALOG_SIZE,
    );
    let shift = if rules.surface_insets { 0 } else { INSET };
    let content = Rect::sized(frame.left + shift, frame.top + shift, DIALOG_SIZE);
    let sub = Rect::sized(
        (l.width - SUB_SIZE.0) / 2,
        (l.height - SUB_SIZE.1) / 2,
        SUB_SIZE,
    );
    let halved = |c: [u8; 4]| {
        [
            c[0] / DIM_DIVISOR,
            c[1] / DIM_DIVISOR,
            c[2] / DIM_DIVISOR,
            c[3],
        ]
    };
    let mut out = Vec::with_capacity((l.width * l.height * 4) as usize);
    for y in 0..l.height {
        for x in 0..l.width {
            let px = if rules.sub && sub.contains(x, y) {
                SUB
            } else if content.contains(x, y) {
                if rules.sub { halved(DIALOG) } else { DIALOG }
            } else {
                let below = if popup.contains(x, y) {
                    POPUP
                } else if l.anchor.contains(x, y) {
                    ANCHOR
                } else {
                    WINDOW
                };
                if rules.dim { halved(below) } else { below }
            };
            out.extend_from_slice(&px);
        }
    }
    out
}

/// The picture drive takes while Sub floats over Main against [`picture`] at Sub's first draw's layout. Judged by pixel, not digest: the verdict names the first wrong one, and one step of rounding is
/// allowed (the dimmed dialog's channels go over 0x80, see [`DIM_DIVISOR`]).
fn see_through_check(pictures: &Mutex<capture::Seen>, app: &str) -> Result<String, String> {
    let drawn = app.find(SUB_DRAWN).ok_or("Sub never drew")?;
    let l = layout(&app[..drawn])?;
    let shot = capture::picture(pictures, 0)?;
    if shot.size != (l.width, l.height) {
        return Err(format!(
            "the picture is {:?}, the window {}x{}",
            shot.size, l.width, l.height
        ));
    }
    let want = picture(&l, UNDER_SUB);
    let mut wrong = shot
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(want.as_chunks::<4>().0)
        .enumerate()
        .filter(|(_, (g, w))| g.iter().zip(*w).any(|(g, w)| g.abs_diff(*w) > 1));
    if let Some((i, (got, want))) = wrong.next() {
        let (x, y) = (i as u32 % l.width, i as u32 / l.width);
        return Err(format!(
            "pixel {x},{y} beside or in Sub is {got:02x?}, want {want:02x?} ({} wrong pixels): Main is not below Sub, dimmed once",
            wrong.count() + 1
        ));
    }
    Ok(format!(
        "Main's window {:02x?} stays below Sub, dimmed",
        &want[..4]
    ))
}

/// The picture drive takes before Main's Back, its size and digest against [`picture`]. The back-close case closes Main last, so the picture comes before its onDestroy.
fn readback_check(
    pictures: &Mutex<capture::Seen>,
    app: &str,
    services: &str,
) -> Result<String, String> {
    no_relaunch(services)?;
    let l = layout(app)?;
    let shot = capture::picture(pictures, 1)?;
    let size = format!("{}x{}", shot.size.0, shot.size.1);
    let want_size = format!("{}x{}", l.width, l.height);
    if size != want_size {
        return Err(format!("the picture is {size}, the window {want_size}"));
    }
    let got = format!("{:016x}", shot.digest);
    let want = format!("{:016x}", fnv1a64(&picture(&l, ALL)));
    if got != want {
        return Err(format!("picture {got}, the picture {want}"));
    }
    Ok(format!("picture {want_size} = the picture ({want})"))
}

/// Each picture with one rule broken differs from the real one; with the real readback passing, each would fail it.
fn controls(app: &str) -> Result<String, String> {
    let l = layout(app)?;
    let real = fnv1a64(&picture(&l, ALL));
    let broken = [
        ("no dim", Rules { dim: false, ..ALL }),
        (
            "surface origin without the insets",
            Rules {
                surface_insets: false,
                ..ALL
            },
        ),
        (
            "popup below the anchor",
            Rules {
                popup_inside: false,
                ..ALL
            },
        ),
    ];
    let same: Vec<&str> = broken
        .iter()
        .filter(|(_, r)| fnv1a64(&picture(&l, *r)) == real)
        .map(|(n, _)| *n)
        .collect();
    if same.is_empty() {
        Ok("no dim / origin without insets / popup below each change the picture".to_owned())
    } else {
        Err(format!("broken rules {same:?} give the real picture"))
    }
}

/// The dialog's frame origin in a window of `l` (Gravity.apply centre, as [`picture`]).
fn dialog_origin(l: &Layout) -> (u32, u32) {
    (
        (l.width - DIALOG_SIZE.0) / 2,
        (l.height - DIALOG_SIZE.1) / 2,
    )
}

/// One logged touch: action, the dialog's x and y, raw x and y.
fn touches(app: &str) -> Vec<(u32, [f32; 4])> {
    app.lines()
        .filter(|l| l.contains(TOUCH))
        .filter_map(|l| {
            let f = |k| word(l, k)?.parse::<f32>().ok();
            Some((
                word(l, "action")?.parse().ok()?,
                [f("x")?, f("y")?, f("rawx")?, f("rawy")?],
            ))
        })
        .collect()
}

/// A relaunch on the resize: Main was recreated, so Sub and the dialog are shown again and the stage's drags and Backs land on Sub. Each sub-gate after the resize calls it first.
fn no_relaunch(services: &str) -> Result<(), String> {
    if services.contains(RELAUNCH) {
        return Err("Main relaunched on the resize (services: configuration change relaunch, ActivityRelaunchItem): the fixture's Main lacks configChanges for the size class".to_owned());
    }
    Ok(())
}

/// Two drags, down at the dialog's centre, up DRAG from it, each in the dialog's coordinates and raw = its frame origin plus them; the first at the first layout, the second at the last.
fn touch_check(app: &str, services: &str) -> Result<String, String> {
    no_relaunch(services)?;
    let first = parse_layout(
        app.lines()
            .find(|l| l.contains(SHOWN))
            .ok_or("the dialog never drew")?,
    )?;
    let last = layout(app)?;
    if (first.width, first.height) == (last.width, last.height) {
        return Err(format!(
            "the window never resized from {}x{}",
            last.width, last.height
        ));
    }
    let all = touches(app);
    let mut gestures = all.split_inclusive(|(action, _)| *action == ACTION_UP);
    for (name, l) in [("first", &first), ("resized", &last)] {
        let g = gestures
            .next()
            .ok_or_else(|| format!("no {name} drag reached the dialog"))?;
        let (ox, oy) = dialog_origin(l);
        let (cx, cy) = (DIALOG_SIZE.0 / 2, DIALOG_SIZE.1 / 2);
        let want = |action, x: u32, y: u32| {
            (
                action,
                [x as f32, y as f32, (ox + x) as f32, (oy + y) as f32],
            )
        };
        let (down, up) = (g[0], g[g.len() - 1]);
        if down != want(ACTION_DOWN, cx, cy) {
            return Err(format!(
                "{name} down {down:?}, want {:?}",
                want(ACTION_DOWN, cx, cy)
            ));
        }
        if up != want(ACTION_UP, cx + DRAG.0, cy + DRAG.1) {
            return Err(format!(
                "{name} up {up:?}, want {:?}",
                want(ACTION_UP, cx + DRAG.0, cy + DRAG.1)
            ));
        }
        if g[1..g.len() - 1].iter().any(|(a, _)| *a != ACTION_MOVE) || g.len() < 3 {
            return Err(format!(
                "{name} drag has no moves between down and up: {g:?}"
            ));
        }
    }
    Ok(format!(
        "{} touches: both drags in the dialog's coordinates, raw in the Task's",
        all.len()
    ))
}

/// The sub-gates. `services` is the services log: the back case reads the window removals and the moves to the back there. `ended`: the app or atld ended before the watch did.
pub fn checks(
    app: &str,
    services: &str,
    liveness: &Result<Liveness, String>,
    pictures: &Mutex<capture::Seen>,
    ended: bool,
) -> Checks {
    let minimized = liveness.as_ref().is_ok_and(|l| l.minimized);
    let minimize = minimize_check(app, services, minimized, ended);
    // the missing set_minimized only: starvation cannot cause a wrong move count or a finished Main
    let missing = minimize.as_ref().err().is_some_and(|e| e == NOT_MINIMIZED);
    let minimize_budget = absence_of(liveness, &["minimized"]).filter(|_| missing);
    Checks {
        subs: vec![
            (
                "shown",
                layout(app)
                    .map(|l| format!("window {}x{}, anchor {:?}", l.width, l.height, l.anchor)),
            ),
            ("see-through", see_through_check(pictures, app)),
            ("readback", readback_check(pictures, app, services)),
            ("touch", touch_check(app, services)),
            ("relayoutAsync", super::relayout_async_check(services)),
            ("controls", controls(app)),
        ],
        timed: vec![
            // first: the probe's first step, and a break of it leaves Sub on top for everything after
            line_timed(
                ("back", back_check(app, services)),
                liveness,
                &[
                    ("sub-resumed", !app.contains(SUB_RESUMED)),
                    ("sub-destroyed", !app.contains(SUB_DESTROYED)),
                ],
            ),
            line_timed(
                ("consumed", consumed_check(app, services)),
                liveness,
                &[("consumed", !app.contains(CONSUMED))],
            ),
            absence_timed(("minimize", minimize), minimize_budget),
            ping_timed(liveness, "the window answered a ping", "no pong"),
        ],
    }
}

/// [`minimize_check`]'s failure when the window sent no set_minimized: the one the `minimized` absence's budget may excuse.
const NOT_MINIMIZED: &str = "the window sent no xdg_toplevel.set_minimized";

/// The services removed the window of the activity whose class ends with `title`.
fn removed(services: &str, title: &str) -> bool {
    services
        .lines()
        .any(|l| l.contains("window ") && l.ends_with(&format!("{title} removed")))
}

/// The back verdict: Sub's unhandled Back finished Sub (Main resumed before Sub's onDestroy, as AOSP resumes the activity below first) and the services removed Sub's window.
/// A services break (`--no-back-finish`: no requestFinish) misses the sub onDestroy.
fn back_check(app: &str, services: &str) -> Result<String, String> {
    let started = app
        .find(SUB_RESUMED)
        .ok_or("Main never started Sub (no sub onResume)")?;
    let sub = app[started..]
        .find(SUB_DESTROYED)
        .map(|i| started + i)
        .ok_or("Sub's Back never finished Sub (no sub onDestroy)")?;
    if !app[started..sub].contains(MARKER) {
        return Err("Main did not resume when Sub's Back popped it".to_owned());
    }
    if !removed(services, ".Sub") {
        return Err("the services removed no Sub window".to_owned());
    }
    Ok(
        "Sub's unhandled Back finished Sub, Main resumed, the services removed Sub's window"
            .to_owned(),
    )
}

/// The consumed verdict: Main's callback logged its Back, and that Back reached no system default: the services moved the Task back once at most (the second, unhandled Back's), and Main lives on.
fn consumed_check(app: &str, services: &str) -> Result<String, String> {
    no_relaunch(services)?;
    app.find(CONSUMED)
        .ok_or("Main's OnBackInvokedCallback never got its Back (no back consumed)")?;
    let moves = services.matches(TASK_TO_BACK).count();
    if moves > 1 {
        return Err(format!(
            "{moves} moves to the back: the consumed Back reached the services too"
        ));
    }
    if app.contains(DESTROYED) {
        return Err("Main was destroyed: a Back finished it".to_owned());
    }
    Ok("the app's callback consumed Main's first Back; no system default ran for it".to_owned())
}

/// The minimize verdict: Main's unhandled Back on the launcher root moved the Task back once, the window asked to be minimized, Main was not destroyed or its window removed, and the app outlived
/// the watch. The close policy (`--root-back close`) finishes Main instead: no move, no set_minimized, onDestroy, and the app ends with its last window.
fn minimize_check(
    app: &str,
    services: &str,
    minimized: bool,
    ended: bool,
) -> Result<String, String> {
    no_relaunch(services)?;
    let moves = services.matches(TASK_TO_BACK).count();
    if moves != 1 {
        return Err(format!(
            "{moves} moves to the back for Main's unhandled Back, want 1"
        ));
    }
    if !minimized {
        return Err(NOT_MINIMIZED.to_owned());
    }
    if app.contains(DESTROYED) || removed(services, ".Main") {
        return Err(
            "Main was finished (onDestroy or its window removed), not moved back".to_owned(),
        );
    }
    if ended {
        return Err("the app ended before the watch did".to_owned());
    }
    Ok(
        "Main's unhandled Back moved the Task back: window minimized, Main alive, app running"
            .to_owned(),
    )
}

/// A drag on the dialog of the log's last layout: pointer in at its centre, press, move DRAG in two steps, release.
fn drag(proxy: &Proxy, app_log: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let (ox, oy) = content_origin(&text)?;
    let (fx, fy) = dialog_origin(&layout(&text)?);
    let x = f64::from(ox) + f64::from(fx + DIALOG_SIZE.0 / 2);
    let y = f64::from(oy) + f64::from(fy + DIALOG_SIZE.1 / 2);
    let (dx, dy) = (f64::from(DRAG.0), f64::from(DRAG.1));
    inject(
        proxy,
        vec![
            PointerAction::Enter { x, y },
            press(true),
            PointerAction::Motion {
                x: x + dx / 2.0,
                y: y + dy / 2.0,
            },
            PointerAction::Motion {
                x: x + dx,
                y: y + dy,
            },
            press(false),
        ],
    )
}

/// The anchor's centre in surface pixels, from the last layout line.
fn anchor_centre(app_log: &Path) -> Result<(f64, f64), String> {
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let (ox, oy) = content_origin(&text)?;
    let a = layout(&text)?.anchor;
    Ok((
        f64::from(ox) + f64::from((a.left + a.right) / 2),
        f64::from(oy) + f64::from((a.top + a.bottom) / 2),
    ))
}

/// BTN_SIDE down and up over (x, y): KEYCODE_BACK from the mouse (widgets' buttons check).
fn back(proxy: &Proxy, x: f64, y: f64) -> Result<(), String> {
    let button = |pressed| PointerAction::Button {
        button: BTN_SIDE,
        pressed,
    };
    inject(
        proxy,
        vec![PointerAction::Enter { x, y }, button(true), button(false)],
    )
}

/// The back case, first step: Main started Sub after the dialog's first draw; Sub's unhandled Back pops to Main, which resumes and stays.
/// The dialog is touch-modal, so no touch reaches the anchor (a click there lands in the dialog); the Back is a mouse button, which goes to the focused window.
/// Waits only; [`back_check`] judges the lines, so a break fails there, not here.
fn sub_back(
    proxy: &Proxy,
    app_log: &Path,
    probe: &capture::Probe,
    absent: &mut Vec<Budget>,
) -> Result<(), String> {
    // not probe stops: back_check judges the lines
    if let Ok(seen) = within(&Wait::log(
        "sub-resumed",
        "Sub never resumed",
        BACK_WAIT,
        app_log,
        &|t: &str| t.contains(SUB_RESUMED),
    )) {
        seen_at(seen, absent);
    }
    // the picture with Sub on top, before its Back; a missing draw is see_through_check's verdict
    let _ = within(&Wait::log(
        "sub-drawn",
        "Sub never drew",
        BACK_WAIT,
        app_log,
        &|t: &str| t.contains(SUB_DRAWN),
    ));
    std::thread::sleep(RESIZE_SETTLE);
    probe.record_settled();
    let (x, y) = anchor_centre(app_log)?;
    back(proxy, x, y)?;
    if let Ok(seen) = within(&Wait::log(
        "sub-destroyed",
        "Sub was never destroyed",
        BACK_WAIT,
        app_log,
        &|t: &str| t.contains(SUB_DESTROYED),
    )) {
        seen_at(seen, absent);
    }
    Ok(())
}

/// The back case, last steps: Main's first Back (its callback consumes it, [`consumed_check`]), then its second, unhandled one. Returns whether the window then sent `set_minimized`
/// ([`minimize_check`] judges it with the lines).
fn root_backs(proxy: &Proxy, app_log: &Path, absent: &mut Vec<Budget>) -> Result<bool, Miss> {
    let (x, y) = anchor_centre(app_log)?;
    back(proxy, x, y)?;
    // not a probe stop: consumed_check judges the line
    if let Ok(seen) = within(&Wait::log(
        "consumed",
        "Main's first Back was not consumed",
        BACK_WAIT,
        app_log,
        &|t: &str| t.contains(CONSUMED),
    )) {
        seen_at(seen, absent);
    }
    back(proxy, x, y)?;
    Ok(seen_at(
        within(&Wait::event(
            "minimized",
            "the window did not minimize",
            BACK_WAIT,
            &proxy.events,
            &|e: &ProxyEvent| *e == ProxyEvent::Minimized,
        ))?,
        absent,
    )
    .is_some())
}

/// The probe: the window's configure is acked, the dialog drew, one ping, a drag on the dialog; the window is resized with it open, and a second drag.
/// The back case's Sub Back comes first, before any other input (Sub covers the dialog until it pops); Main's Backs come last, since the window minimizes with the second.
pub fn drive(proxy: Proxy, app_log: &Path, probe: &capture::Probe) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "shown",
        "the dialog never drew",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(SHOWN),
    ))?;
    // the back case's anchor (anchor_centre) reads the content origin: the window is presented first
    await_presented(app_log)?;
    let mut absent = Vec::new();
    sub_back(&proxy, app_log, probe, &mut absent)?;
    std::thread::sleep(RESIZE_SETTLE);
    proxy.inject_ping(1).map_err(|e| e.to_string())?;
    let answered = seen_at(
        within(&Wait::event(
            "pong",
            "no pong to the first ping",
            PONG_WAIT,
            &proxy.events,
            &|e: &ProxyEvent| *e == ProxyEvent::Pong { serial: 1 },
        ))?,
        &mut absent,
    )
    .is_some();
    drag(&proxy, app_log)?;
    std::thread::sleep(RESIZE_SETTLE);
    let (width, height, serial) = RESIZED;
    proxy
        .inject_configure(width, height, serial, &[])
        .map_err(|e| e.to_string())?;
    until(&Wait::event(
        "resize-ack",
        "the resize was never acked",
        PONG_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| *e == ProxyEvent::Acked { serial },
    ))?;
    std::thread::sleep(RESIZE_SETTLE);
    drag(&proxy, app_log)?;
    std::thread::sleep(RESIZE_SETTLE);
    // the picture of the dialog as the last drag left it, before Main's Backs minimize the window
    probe.record_settled();
    let minimized = root_backs(&proxy, app_log, &mut absent)?;
    std::thread::sleep(RESIZE_SETTLE);
    Ok(Liveness {
        answered,
        minimized,
        absent,
        ..Liveness::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 400x300 window, the anchor 40,252..160,292 (Main.java: 120x40, left 40, bottom margin 8).
    const LINE: &str = "1.0 I AtlWindow: dialog shown window=400x300 anchor=40,252,160,292\n";

    fn at(p: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * 400 + x) * 4) as usize;
        [p[i], p[i + 1], p[i + 2], p[i + 3]]
    }

    /// The picture by hand: dialog frame ((400-240)/2, (300-120)/2) = 80,90..320,210 undimmed; the popup 40,172..200,252 above the anchor; everything else halved.
    #[test]
    fn picture_by_hand() {
        let l = layout(LINE).expect("layout");
        let p = picture(&l, ALL);
        assert_eq!(at(&p, 80, 90), DIALOG);
        assert_eq!(at(&p, 319, 209), DIALOG);
        assert_eq!(at(&p, 79, 90), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(at(&p, 320, 209), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(at(&p, 40, 251), [0x40, 0x20, 0x00, 0xff]);
        assert_eq!(at(&p, 40, 171), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(at(&p, 199, 251), [0x40, 0x20, 0x00, 0xff]);
        assert_eq!(at(&p, 200, 251), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(at(&p, 40, 252), [0x30, 0x30, 0x10, 0xff]);
        assert!(controls(LINE).is_ok());
        // Sub at (400-120)/2, (300-60)/2 = 140,120..260,180, undimmed; the dialog around it is dimmed too, everything once
        let p = picture(&l, UNDER_SUB);
        assert_eq!(at(&p, 140, 120), SUB);
        assert_eq!(at(&p, 259, 179), SUB);
        assert_eq!(at(&p, 139, 120), [0x60, 0x40, 0x10, 0xff]);
        assert_eq!(at(&p, 0, 0), [0x10, 0x20, 0x30, 0xff]);
    }

    /// The fixture's lines in the back case: Main resumes when Sub's Back pops it, before Sub's onDestroy (AOSP resumes the activity below first); Main's callback consumes its first Back.
    const BACK: &str = "1.0 I AtlWindow: onResume reached\n1.1 I AtlWindow: sub onResume reached\n1.2 I AtlWindow: onResume reached\n1.3 I AtlWindow: sub onDestroy reached\n1.4 I AtlWindow: back consumed\n";
    /// The services' lines: Sub's window removed (its Back), then one move to the back (Main's unhandled Back).
    const SERVICES: &str = "services: window com.example.atldialog/com.example.atldialog.Sub removed\nservices: onBackPressed: moveTaskToBack uid=10001\n";
    /// The close policy's services lines: no move, Main's window removed.
    const CLOSED: &str = "services: window com.example.atldialog/com.example.atldialog.Sub removed\nservices: window com.example.atldialog/com.example.atldialog.Main removed\n";

    /// `back` as [`checks`] builds it for `app` (no services), ruled over `samples`: (undecided?, judged red?).
    fn back_ruled(
        app: &str,
        liveness: &Result<Liveness, String>,
        samples: Option<&atl_host_load::Samples>,
    ) -> (bool, bool) {
        use crate::window::tests::ruled;
        let pictures = Mutex::new(capture::Seen::default());
        let back = checks(app, "", liveness, &pictures, false)
            .timed
            .into_iter()
            .find(|t| t.sub.0 == "back")
            .expect("back is a timed sub");
        ruled(back, samples)
    }

    /// A missing sub-resumed line on a starved host is the absence's consequence: undecided. Both lines present with no Main resume between them is no absence: judged.
    #[test]
    fn a_missing_sub_resume_on_a_starved_host_is_undecided() {
        use crate::starvation::samples::load;
        use crate::window::tests::absent;
        let missed = Ok(Liveness {
            absent: vec![absent("sub-resumed", Some(100))],
            ..Liveness::default()
        });
        let never_resumed = format!("{MARKER}\n");
        let starved = load(490, 5, 500);
        assert_eq!(
            back_ruled(&never_resumed, &missed, Some(&starved)),
            (true, false)
        );
        assert_eq!(
            back_ruled(&never_resumed, &missed, Some(&load(10, 5, 10))),
            (false, true)
        );
        let no_main_resume = format!("{SUB_RESUMED}\n{SUB_DESTROYED}\n");
        assert_eq!(
            back_ruled(&no_main_resume, &missed, Some(&starved)),
            (false, true)
        );
    }

    #[test]
    fn back_case_passes_on_the_fixture_lines() {
        assert!(back_check(BACK, SERVICES).is_ok());
        assert!(consumed_check(BACK, SERVICES).is_ok());
        assert!(minimize_check(BACK, SERVICES, true, false).is_ok());
    }

    #[test]
    fn back_needs_sub_finished_and_main_resumed() {
        // --no-back-finish: no requestFinish, so Sub never destroys
        let no_finish =
            "1.0 I AtlWindow: onResume reached\n1.1 I AtlWindow: sub onResume reached\n";
        assert!(
            back_check(no_finish, SERVICES)
                .unwrap_err()
                .contains("no sub onDestroy")
        );
        // Sub's Back took Main down with it: no Main resume between Sub's onResume and onDestroy
        let no_resume = "1.0 I AtlWindow: onResume reached\n1.1 I AtlWindow: sub onResume reached\n1.2 I AtlWindow: sub onDestroy reached\n";
        assert!(
            back_check(no_resume, SERVICES)
                .unwrap_err()
                .contains("did not resume")
        );
        let no_removal = "services: onBackPressed: moveTaskToBack uid=10001\n";
        assert!(
            back_check(BACK, no_removal)
                .unwrap_err()
                .contains("no Sub window")
        );
    }

    #[test]
    fn consumed_needs_the_callback_and_no_extra_default() {
        let unconsumed = BACK.replace("back consumed", "something else");
        assert!(
            consumed_check(&unconsumed, SERVICES)
                .unwrap_err()
                .contains("no back consumed")
        );
        // both of Main's Backs reached the services
        let twice = format!("{SERVICES}services: onBackPressed: moveTaskToBack uid=10001\n");
        assert!(
            consumed_check(BACK, &twice)
                .unwrap_err()
                .contains("2 moves")
        );
    }

    /// The services' diag line of a relaunch on the resize: touch and consumed name it, whatever the app lines say (the back case's lines included).
    #[test]
    fn a_relaunch_fails_touch_and_consumed_by_name() {
        let relaunch = format!(
            "{SERVICES}diag: first answered IActivityManager.configuration change relaunch (ActivityRelaunchItem) 1 at=100.000\n"
        );
        assert!(
            touch_check("", &relaunch)
                .unwrap_err()
                .contains("relaunched")
        );
        assert!(
            consumed_check(BACK, &relaunch)
                .unwrap_err()
                .contains("relaunched")
        );
        assert!(
            minimize_check(BACK, &relaunch, true, false)
                .unwrap_err()
                .contains("relaunched")
        );
    }

    /// `--root-back close`: Main finishes on its unhandled Back, the window closes and the app ends with it; every condition of the minimize check fails on that run's lines.
    #[test]
    fn minimize_fails_under_the_close_policy() {
        let destroyed = format!("{BACK}1.5 I AtlWindow: onDestroy reached\n");
        assert!(
            minimize_check(&destroyed, CLOSED, false, true)
                .unwrap_err()
                .contains("0 moves")
        );
        assert!(
            minimize_check(BACK, SERVICES, false, false)
                .unwrap_err()
                .contains("set_minimized")
        );
        assert!(
            minimize_check(&destroyed, SERVICES, true, false)
                .unwrap_err()
                .contains("finished")
        );
        assert!(
            minimize_check(BACK, SERVICES, true, true)
                .unwrap_err()
                .contains("ended")
        );
    }
}
