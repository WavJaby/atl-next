// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `webview-ad` of `xtask test window`: a game's rewarded ad (A8's UnityAds, maintainer 2026-12-20): the game's activity (an animating GLSurfaceView) starts a second activity of the same task whose
//! content is a full-window WebView with an animating page (xtask-harness/testdata/webview-ad). UI mode on the nested labwc with the desktop's mouse-as-one-finger adaptation on, as the maintainer's desktop
//! runs it; every click goes through the Wayland proxy, so it takes the real GTK path (the toolkit's button events, the sideband gate), not a headless injection.
//! Sub-gates ([`checks`]): ad-web-normal (the full-window ad's web process runs at the normal nice), ad-shown (the second activity's WebView laid out and loaded), click-order (every click reaches the page as mousedown, mouseup, click, in that order and nothing else).
//! The ad's close button is HTML inside the WebView, so a click whose press the page gets after its release is no click at all (sideband.rs, the gate that holds each event until Android's dispatch claims it).

use std::path::Path;
use std::time::Duration;

use super::{ACK_WAIT, Checks, Liveness, webview, widgets};
use crate::composer::word;
use crate::wait::{Miss, Wait, until};
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy};

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/webview-ad";
/// The marker (Main.java onResume).
pub const MARKER: &str = "AtlWindow: onResume reached";
/// The app's log level: the platform module's debug records carry the gate's hold / claim / replay trace of each click (sideband.rs), which the failure report quotes.
pub const APP_LOG: &str = "RUST_LOG=info,atl_composer=debug,atl_platform_ui_linux=debug";
/// The step of the ad's nice reading: its full-window page up.
const AD_STEP: &str = "ad";
/// The ad page's `onPageFinished` (AdActivity.java).
const LOADED: &str = "AtlWindow: wva ad page finished";
/// The ad WebView's layout: `wva ad layout window=<w>x<h>`.
const LAYOUT: &str = "AtlWindow: wva ad layout ";
/// The page's bridge line for each mouse event it gets, the event's type after it.
const PAGE_EV: &str = "AtlWindow: wva page ev ";
/// The platform's gate trace lines of one click (sideband.rs), quoted by a failing click-order.
const TRACE: &str = "atl-platform-ui: sideband ";
/// After the load, WebKit's first paint and the animation's steady state (one web-process frame and one present; generous for a loaded host).
const PAINT_SETTLE: Duration = Duration::from_secs(2);
/// Clicks the probe sends: the ad's close area was clicked over and over before an ad ended (A8, 6 logged clicks over 90 s); more than the 3 a user needs.
pub const CLICKS: usize = HOLDS_MS.len();
/// Press-to-release time of each click: an instant tap, a short one and a hand's (the A8 log's presses were held ~0.1 s: 0.075-0.1 s between `held.press` and `held.release`).
const HOLDS_MS: [u64; 6] = [0, 100, 40, 100, 0, 40];
/// Between one click's release and the next click's press: a hand's double click is ~0.1-0.3 s, the logged lags 0.1-0.8 s.
const CLICK_GAP: Duration = Duration::from_millis(300);
/// One click's answer: its three page events (one web-process round trip); a click the page never answers fully costs this, then the probe goes on.
const CLICK_WAIT: Duration = Duration::from_secs(3);
/// What a click is to a page: the events in the order the DOM defines (UI Events: mousedown, mouseup, click).
const CLICK: [&str; 3] = ["mousedown", "mouseup", "click"];

/// The last ad layout `wva ad layout window=<w>x<h>` size.
fn window_size(app: &str) -> Option<(u32, u32)> {
    let line = app.lines().rev().find(|l| l.contains(LAYOUT))?;
    let (w, h) = word(line, "window")?.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// The page's script reported once its handlers are installed (AdActivity.PAGE_HTML), before any click.
const READY: &str = "AtlWindow: wva page ev ready";

/// The mouse events the page got, in order (not its `ready`).
fn page_events(app: &str) -> Vec<&str> {
    app.lines()
        .filter_map(|l| l.split(PAGE_EV).nth(1))
        .map(str::trim)
        .filter(|e| *e != "ready")
        .collect()
}

/// Sub-gate click-order: every one of `clicks` clicks reaches the page as mousedown, mouseup, click, and nothing else comes. A press the page got after its release (the gate replaying a held press late)
/// shows as mouseup first and no click; a lost press as mouseup alone. On a failure the platform's gate trace of the clicks follows (`hold` / `claim` / `replay` lines).
fn click_order_check(app: &str, clicks: usize) -> Result<String, String> {
    let got = page_events(app);
    let want: Vec<&str> = CLICK
        .iter()
        .copied()
        .cycle()
        .take(clicks * CLICK.len())
        .collect();
    if got == want {
        return Ok(format!(
            "{clicks} clicks, each mousedown, mouseup, click in that order"
        ));
    }
    let trace: Vec<&str> = app
        .lines()
        .filter(|l| {
            l.contains(TRACE)
                && (l.contains(" hold ") || l.contains(" claim ") || l.contains(" replay "))
        })
        .collect();
    Err(format!(
        "the page got {got:?}, want {want:?}; gate trace ({} lines, last 40): {}",
        trace.len(),
        trace[trace.len().saturating_sub(40)..].join(" | ")
    ))
}

/// The sub-gates.
pub fn checks(app: &str, liveness: &Result<Liveness, String>) -> Checks {
    let ad_shown = match (app.contains(LOADED), window_size(app)) {
        (true, Some((w, h))) if w > 0 && h > 0 && app.contains(READY) => Ok(format!(
            "the second activity's WebView loaded at {w}x{h}, its page script ran"
        )),
        (true, Some(_)) if !app.contains(READY) => {
            Err(format!("no `{READY}` line: the page's script never ran"))
        }
        (false, _) => Err(format!("no `{LOADED}` line")),
        _ => Err(format!("no `{LAYOUT}` line with a size")),
    };
    Checks {
        subs: vec![
            ("ad-shown", ad_shown),
            ("click-order", click_order_check(app, CLICKS)),
            (
                "ad-web-normal",
                webview::nice_check(liveness, AD_STEP, webview::covering_nice()),
            ),
        ],
        timed: Vec::new(),
    }
}

/// The probe: configure acked, the ad's page loaded and animating; the pointer enters; [`CLICKS`] clicks, each waiting for its page events (a missing answer is the click-order sub-gate's failure, not the probe's).
pub fn drive(proxy: Proxy, app_log: &Path, atld: u32) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "ad-loaded",
        "the ad's page never finished loading",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(LOADED) && t.contains(READY),
    ))?;
    std::thread::sleep(PAINT_SETTLE);
    super::await_presented(app_log)?;
    let web_nice = vec![webview::nice_at(
        atld,
        AD_STEP,
        webview::covering_nice(),
        false,
    )];
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let (ox, oy) = super::content_origin(&text)?;
    let (cw, ch) =
        window_size(&text).ok_or(Miss::Wrong("no ad layout line from the fixture".to_owned()))?;
    let centre = (
        f64::from(cw / 2) + f64::from(ox),
        f64::from(ch / 2) + f64::from(oy),
    );
    widgets::inject(
        &proxy,
        vec![
            PointerAction::Enter {
                x: centre.0,
                y: centre.1,
            },
            PointerAction::Motion {
                x: centre.0,
                y: centre.1,
            },
        ],
    )?;
    let mut absent = Vec::new();
    for (i, hold) in (1..).zip(HOLDS_MS) {
        widgets::inject(&proxy, vec![widgets::press(true)])?;
        std::thread::sleep(Duration::from_millis(hold));
        widgets::inject(&proxy, vec![widgets::press(false)])?;
        widgets::wait_until(
            "click-events",
            app_log,
            CLICK_WAIT,
            |t| page_events(t).len() >= i * CLICK.len(),
            &mut absent,
        );
        std::thread::sleep(CLICK_GAP);
    }
    Ok(Liveness {
        absent,
        web_nice,
        ..Liveness::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(events: &[&str]) -> String {
        events.iter().map(|e| format!("x {PAGE_EV}{e}\n")).collect()
    }

    /// The click-order rule: whole clicks in the DOM's order pass; the inverted pair of the A8 ad (mouseup, then mousedown), a lost press, a lost release, a missing click and a surplus event fail.
    #[test]
    fn click_order_is_the_dom_order_of_whole_clicks() {
        let one = ["mousedown", "mouseup", "click"];
        let two: Vec<&str> = one.iter().chain(&one).copied().collect();
        assert!(click_order_check(&log(&two), 2).is_ok());
        assert!(click_order_check(&log(&one), 2).is_err(), "a click short");
        assert!(
            click_order_check(&log(&["mouseup", "mousedown"]), 1).is_err(),
            "inverted"
        );
        assert!(
            click_order_check(&log(&["mouseup"]), 1).is_err(),
            "press lost"
        );
        assert!(
            click_order_check(&log(&["mousedown", "mouseup"]), 1).is_err(),
            "no click"
        );
        let more: Vec<&str> = one.iter().chain(&["mousedown"]).copied().collect();
        assert!(click_order_check(&log(&more), 1).is_err(), "surplus");
    }

    /// A failure names the gate's trace of the click, so the report holds the evidence.
    #[test]
    fn a_failure_quotes_the_gate_trace() {
        let app = format!(
            "{}atl-platform-ui: sideband 9 hold press ns=5\natl-platform-ui: sideband 9 claim Up t=7\n",
            log(&["mouseup", "mousedown"])
        );
        let e = click_order_check(&app, 1).expect_err("inverted");
        assert!(
            e.contains("hold press ns=5") && e.contains("claim Up t=7"),
            "{e}"
        );
    }

    /// The sub-gates on a hand-written log: the loaded, laid-out ad with four whole clicks passes both.
    #[test]
    fn checks_pass_a_whole_run() {
        let clicks: Vec<&str> = CLICK.iter().copied().cycle().take(CLICKS * 3).collect();
        let app = format!(
            "x {LOADED}\nx {LAYOUT}window=720x520\n{}{}",
            log(&["ready"]),
            log(&clicks)
        );
        let probed = Ok(Liveness {
            web_nice: vec![webview::NiceAt {
                step: AD_STEP.to_owned(),
                nices: vec![webview::covering_nice()],
            }],
            ..Liveness::default()
        });
        assert!(checks(&app, &probed).subs.iter().all(|(_, r)| r.is_ok()));
        let none = Err("no probe".to_owned());
        assert!(checks("", &none).subs.iter().all(|(_, r)| r.is_err()));
    }
}
