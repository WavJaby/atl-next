// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `compat` of `xtask test window` (size compat, testdata/window-compat): a fixed-portrait game whose window is maximised landscape keeps the size it launched with; the window shows it scaled between bars.
//! The probe configures the maximised size, clicks in a bar, then in the picture. No relaunch and no configuration change, the platform fits by the numbers worked out in [`FIT_LINE`], and only the picture click reaches the app.
//! `--break-size-compat` (atld `--game-size-compat off`: AOSP) must fail: the game is relaunched.

use std::path::Path;

use super::{
    ACK_WAIT, BTN_LEFT, CHANGED_LINE, CREATE_LINE, DRAW_LINE, INPUT_SETTLE, Liveness, PONG_WAIT,
    RELAUNCH_COUNTER, RESIZE_SETTLE, SENT_COUNTER, Sub, Touch, await_presented, counter, parse_wxh,
    seen_at, touch_line,
};
use crate::wait::{Miss, Wait, until, within};
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy};

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/window-compat";
/// xdg_toplevel.state maximized (xdg-shell.xml).
const MAXIMIZED: u32 = 1;
/// The maximised configure (logical px), landscape on the 1920x1200 output, and its injected serial.
const CONFIGURE: (i32, i32, u32) = (1600, 1000, 0xA7C0_0201);
/// The launch size: AOSP desktop mode opens a portrait Task on a 1920x1200 display at 750x900.
const KEPT_LINE: &str = " keeps 750x900";
/// Maximised, the content is the configured width by the height less the GTK header bar (39 px of the theme, measured): 1600x961.
/// 750x900 into that: height-limited (1600*900 > 961*750), scale 961/900 = 1.0677..; picture width 750*961/900 = 800.83.., left bar floor((1600 - 800.83) / 2) = 399, no top bar.
const FIT_LINE: &str =
    "atl-platform-ui: fit app 750x900 in content 1600x961: scale=1.0677777777777777 x=399 y=0";
const FIT_PREFIX: &str = "atl-platform-ui: fit ";
/// The click in the picture, in app px, and the fit's numbers for it (see [`FIT_LINE`]).
const APP_POINT: (f64, f64) = (200.0, 300.0);
const SCALE: f64 = 961.0 / 900.0;
const BAR: f64 = 399.0;
/// A content x inside the left bar. A platform that fits nothing delivers it as a touch at this x.
const BAR_X: f64 = 100.0;

/// The content size of the last fit line.
fn fitted_content(app: &str) -> Option<(i32, i32)> {
    let line = app.lines().rfind(|l| l.contains(FIT_PREFIX))?;
    let (_, rest) = line.split_once(" in content ")?;
    parse_wxh(rest.split(':').next()?)
}

pub fn drive(proxy: Proxy, app_log: &Path) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "draw",
        "the fixture never drew",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(DRAW_LINE),
    ))?;
    await_presented(app_log)?;
    // the app may draw before the window is placed (a certain display): the compositor's own activation configure would supersede the injected one
    until(&Wait::log(
        "placed",
        "the window's first commit was never answered",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains("atl-platform-ui: placed "),
    ))?;
    std::thread::sleep(INPUT_SETTLE);
    let (width, height, serial) = CONFIGURE;
    proxy
        .inject_configure(width, height, serial, &[MAXIMIZED])
        .map_err(|e| e.to_string())?;
    let mut absent = Vec::new();
    let acked = seen_at(
        within(&Wait::event(
            "configure-acked",
            "no ack of the configure",
            PONG_WAIT,
            &proxy.events,
            &|e: &ProxyEvent| *e == ProxyEvent::Acked { serial },
        ))?,
        &mut absent,
    )
    .is_some();
    std::thread::sleep(RESIZE_SETTLE);
    // the maximised surface is the window: the content sits under the header, no margin
    let content = fitted_content(&atl_diag::logfiles::read(app_log));
    let header = f64::from(height - content.map_or(height, |(_, h)| h));
    let y = header + APP_POINT.1 * SCALE;
    for x in [BAR_X, BAR + APP_POINT.0 * SCALE] {
        for action in [
            PointerAction::Enter { x, y },
            PointerAction::Button {
                button: BTN_LEFT,
                pressed: true,
            },
            PointerAction::Button {
                button: BTN_LEFT,
                pressed: false,
            },
        ] {
            proxy.inject_pointer(action).map_err(|e| e.to_string())?;
        }
        std::thread::sleep(INPUT_SETTLE);
    }
    Ok(Liveness {
        answered: false,
        silent: false,
        resumed_ms: None,
        configured: vec![acked],
        idle: None,
        minimized: false,
        web_processes: None,
        renderer: None,
        web_nice: Vec::new(),
        absent,
    })
}

/// The maximised configure's ack; the timed sub-gate (a missed ack is an absence).
pub fn configure_check(liveness: &Result<Liveness, String>) -> Result<String, String> {
    let l = liveness.as_ref().map_err(Clone::clone)?;
    if l.configured != [true] {
        return Err(format!("acks {:?}, want the configure acked", l.configured));
    }
    Ok(format!("acked the maximised configure {CONFIGURE:?}"))
}

fn kept_check(services: &str) -> Result<String, String> {
    services
        .lines()
        .find(|l| l.starts_with("services: size compat: task ") && l.ends_with(KEPT_LINE))
        .map(str::to_owned)
        .ok_or_else(|| format!("no `size compat: task N{KEPT_LINE}` line"))
}

fn running_check(app: &str, services: &str) -> Result<String, String> {
    let creates = app.matches(CREATE_LINE).count();
    let changed = app.matches(CHANGED_LINE).count();
    let sent = counter(services, SENT_COUNTER);
    let relaunches = counter(services, RELAUNCH_COUNTER);
    let seen = format!(
        "{creates} onCreate, {changed} onConfigurationChanged, {sent} changes sent, {relaunches} relaunches"
    );
    if (creates, changed, sent, relaunches) == (1, 0, 0, 0) {
        Ok(seen)
    } else {
        Err(format!("{seen}, want 1 onCreate and nothing else"))
    }
}

fn fit_check(app: &str) -> Result<String, String> {
    match app.lines().rfind(|l| l.contains(FIT_PREFIX)) {
        Some(l) if l.ends_with(FIT_LINE) => Ok(FIT_LINE.to_owned()),
        got => Err(format!("fit {got:?}, want {FIT_LINE:?}")),
    }
}

/// The app's touches are the picture click alone, at the app point: the bar click came first and left no line.
fn click_check(app: &str) -> Result<String, String> {
    let got: Vec<Touch> = app.lines().filter_map(touch_line).collect();
    let at = |t: &Touch| (f64::from(t.x).round(), f64::from(t.y).round()) == APP_POINT;
    let want = [super::ACTION_DOWN, super::ACTION_UP];
    if got.len() != want.len() || got.iter().zip(want).any(|(t, a)| t.action != a || !at(t)) {
        return Err(format!(
            "touches {got:?}, want a down and an up at {APP_POINT:?} only"
        ));
    }
    Ok(format!(
        "bar click delivered nothing; picture click at {APP_POINT:?}"
    ))
}

pub fn checks(app: &str, services: &str) -> Vec<Sub> {
    vec![
        ("kept", kept_check(services)),
        ("running", running_check(app, services)),
        ("fit", fit_check(app)),
        ("click", click_check(app)),
    ]
}
