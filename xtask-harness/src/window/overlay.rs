// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `overlay`: the debug overlay's chord (Right Shift + F12, composer input/mod.rs publish()). The first chord paints the window's overlay (`diag: first painted overlay`), the second clears it (`diag: first cleared overlay`); the app never gets the chord's F12 (`key 142` in its log).
//! The composer runs in the app's process, so its diag lines are in the app log (composer.rs reads them there), not atld's. Keys go in through the proxy into the window's keyboard, so the chord is judged where the desktop sees it. Right Shift must reach the app first: without that, an absent F12 proves nothing about the chord.

use std::path::Path;

use super::{ACK_WAIT, DRAW_LINE, INPUT_SETTLE, Liveness, Sub};
use crate::wait::{Miss, Wait, until};
use crate::wayland_proxy::Proxy;

/// evdev codes the chord reads (atl-composer overlay.rs `CHORD_MODIFIER`, `CHORD_KEY`): Right Shift, F12.
const SHIFT_RIGHT: u32 = 54;
const F12: u32 = 88;
/// The fixture's log lines (Main.java onKeyDown/onKeyUp): Android keycodes KEYCODE_SHIFT_RIGHT, KEYCODE_F12.
const SHIFT_DOWN: &str = "key 60 down";
const F12_LINE: &str = "key 142 ";
/// The composer's first-count diag lines (atl-composer overlay.rs `OVERLAY_API`, `PAINTED`, `CLEARED`).
const PAINTED_LINE: &str = "diag: first painted overlay";
const CLEARED_LINE: &str = "diag: first cleared overlay";

/// The probe: the window draws and is presented, Right Shift reaches the app, then the chord twice; each step waits for its own line.
pub(super) fn drive(proxy: Proxy, app_log: &Path) -> Result<Liveness, Miss> {
    until(&Wait::log(
        "draw",
        "the fixture never drew",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(DRAW_LINE),
    ))?;
    super::await_presented(app_log)?;
    std::thread::sleep(INPUT_SETTLE);
    proxy
        .inject_key(SHIFT_RIGHT, true)
        .map_err(|e| e.to_string())?;
    until(&Wait::log(
        "shift",
        "Right Shift never reached the app",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(SHIFT_DOWN),
    ))?;
    chord(&proxy)?;
    until(&Wait::log(
        "painted",
        "the chord never painted the overlay",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(PAINTED_LINE),
    ))?;
    chord(&proxy)?;
    until(&Wait::log(
        "cleared",
        "the chord never cleared the overlay",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(CLEARED_LINE),
    ))?;
    proxy
        .inject_key(SHIFT_RIGHT, false)
        .map_err(|e| e.to_string())?;
    Ok(Liveness::default())
}

/// F12 pressed and released with Right Shift held: the press toggles, the release must not (a second toggle would show as painted, cleared, painted).
fn chord(proxy: &Proxy) -> Result<(), Miss> {
    proxy.inject_key(F12, true).map_err(|e| e.to_string())?;
    proxy.inject_key(F12, false).map_err(|e| e.to_string())?;
    Ok(())
}

/// The sub-gate `overlay`: the first chord painted, the second cleared, in that order; the app saw Right Shift and no F12.
pub(super) fn checks(app: &str) -> Vec<Sub> {
    let verdict = match (app.find(PAINTED_LINE), app.find(CLEARED_LINE)) {
        (None, _) => Err("no `first painted overlay` in the app log".to_owned()),
        (Some(_), None) => Err("no `first cleared overlay` in the app log".to_owned()),
        (Some(p), Some(c)) if c < p => Err("the overlay cleared before it painted".to_owned()),
        _ if !app.contains(SHIFT_DOWN) => {
            Err("Right Shift never reached the app: the probe proves nothing".to_owned())
        }
        _ if app.contains(F12_LINE) => Err("the app got the chord's F12 (`key 142`)".to_owned()),
        _ => Ok("painted, then cleared; the app saw Right Shift and no F12".to_owned()),
    };
    vec![("overlay", verdict)]
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAINT_THEN_CLEAR: &str = "key 60 down\ndiag: first painted overlay 1 at=1.000\ndiag: first cleared overlay 1 at=2.000\n";

    #[test]
    fn paint_then_clear_without_f12_passes() {
        let v = checks(PAINT_THEN_CLEAR);
        assert!(v[0].1.is_ok(), "{:?}", v[0].1);
    }

    #[test]
    fn f12_in_the_app_fails() {
        let v = checks(&format!("{PAINT_THEN_CLEAR}key 142 down\n"));
        assert!(v[0].1.is_err(), "{:?}", v[0].1);
    }

    #[test]
    fn cleared_before_painted_fails() {
        let log = "key 60 down\ndiag: first cleared overlay 1 at=1.000\ndiag: first painted overlay 1 at=2.000\n";
        let v = checks(log);
        assert!(v[0].1.is_err(), "{:?}", v[0].1);
    }

    #[test]
    fn no_shift_probe_fails() {
        let v = checks(
            "diag: first painted overlay 1 at=1.000\ndiag: first cleared overlay 1 at=2.000\n",
        );
        assert!(v[0].1.is_err(), "{:?}", v[0].1);
    }
}
