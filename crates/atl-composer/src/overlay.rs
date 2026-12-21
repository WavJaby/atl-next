// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop debug overlay (req:92, plan debug-overlay.md S2): fps, render size against the window, the window's scale and the refused frames, drawn by the window outside the app's surfaces (`Window::set_overlay`).
//! The rows are a function of the last closed [`Second`] and its age; ui_window.rs owns the window, the time and the refresh.
//! The chord (Right Shift + F12) is recognised here, in the input thread, and swallowed before dispatch.

use std::sync::OnceLock;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use atl_platform_ui::OverlayRow;
use atl_services_types::compositor_registry::OverlayMode;
use atl_services_types::display_model::DENSITY_DEFAULT;

use crate::frame_rate::{PERIOD_NS, Second};

/// The chord's key: F12 (`KEY_F12`, input-event-codes.h). With the modifier its press, repeats and release are swallowed; without it F12 is the app's (capture.rs's foreign probe presses it).
/// MangoHud's default toggle is Shift_R+F12 [recall], so the keys a Linux player knows (manager D1, 2026-12-20).
pub const CHORD_KEY: u32 = 88;
/// The chord's modifier: Right Shift (`KEY_RIGHTSHIFT`), so typing with the left Shift never toggles it. Passes to the app.
pub const CHORD_MODIFIER: u32 = 54;

/// Windows without a frame before the fps row says `idle`.
const IDLE_WINDOWS: u32 = 2;

/// The diag api and outcomes of the window calls (ui_window.rs): the window stage's `first <outcome> overlay` lines (`PAINTED` = set_overlay(Some), `CLEARED` = set_overlay(None)).
pub const OVERLAY_API: &str = "overlay";
pub const PAINTED: &str = "painted";
pub const CLEARED: &str = "cleared";

/// What the chord does with one key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Not the chord: the key goes on (F12 without the modifier, too).
    Pass,
    /// The chord's key held as the chord: its repeats and release, dropped.
    Swallow,
    /// The chord's key pressed with the modifier: toggles the overlay, and is dropped.
    Toggle,
}

/// How the held F12 press was taken: as the chord (swallowed through its release) or as the app's key (passed through).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Chord,
    Plain,
}

/// The chord's state: the modifier and the held F12 press (None: key up). A repeat of the key is no second toggle.
#[derive(Debug, Default)]
pub struct Chord {
    modifier: bool,
    held: Option<Held>,
}

impl Chord {
    /// One key event: `down` is a press (a repeat of a held key included) or a release.
    pub fn filter(&mut self, down: bool, scan_code: u32) -> Action {
        match scan_code {
            CHORD_MODIFIER => {
                self.modifier = down;
                Action::Pass
            }
            CHORD_KEY => {
                // the first press of a key-up F12 takes the press: the chord iff the modifier is down
                let press = down && self.held.is_none();
                if press {
                    self.held = Some(if self.modifier {
                        Held::Chord
                    } else {
                        Held::Plain
                    });
                }
                // repeats read the held press, the release ends it
                match (press, if down { self.held } else { self.held.take() }) {
                    (true, Some(Held::Chord)) => Action::Toggle,
                    (_, Some(Held::Chord)) => Action::Swallow,
                    _ => Action::Pass,
                }
            }
            _ => Action::Pass,
        }
    }
}

/// The window's last closed [`Second`] and when it closed (the display thread's clock).
#[derive(Debug, Clone, Copy)]
pub struct Closed {
    pub second: Second,
    pub at: Instant,
}

/// The rows at `now` for a window of content scale `scale`, from the last closed window (None: none closed yet).
/// The scale is dpi / DENSITY_DEFAULT (start.rs `window_scale`), so the dpi row is the scale back in dpi.
pub fn rows_at(last: Option<&Closed>, now: Instant, scale: f64) -> Vec<OverlayRow> {
    let Some(closed) = last else {
        return vec![row("fps", "waiting for frames".to_owned())];
    };
    let s = closed.second;
    let idle = now.saturating_duration_since(closed.at) >= window_length(IDLE_WINDOWS);
    let fps = if idle {
        "idle".to_owned()
    } else {
        format!("{:.0} fps", presented_per_second(&s))
    };
    let refused = s.taken.saturating_sub(s.presented);
    let render = if s.buffer.0 == 0 || s.buffer.1 == 0 {
        "no buffer".to_owned()
    } else {
        let ratio = f64::from(s.window.0) / f64::from(s.buffer.0);
        format!(
            "{}x{} -> window {}x{} ({ratio:.2}x)",
            s.buffer.0, s.buffer.1, s.window.0, s.window.1
        )
    };
    vec![
        row("fps", fps),
        row("refused", format!("{refused} of {}", s.taken)),
        row("render", render),
        row("scale", format!("{scale:.2}x")),
        row(
            "dpi",
            format!("{:.0} dpi", scale * f64::from(DENSITY_DEFAULT)),
        ),
    ]
}

/// Presented frames per second of a closed window: its count over its length.
fn presented_per_second(s: &Second) -> f64 {
    s.presented as f64 * 1e9 / s.elapsed_ns.max(1) as f64
}

fn window_length(windows: u32) -> Duration {
    Duration::from_nanos(PERIOD_NS * u64::from(windows))
}

fn row(label: &str, text: String) -> OverlayRow {
    OverlayRow {
        label: label.to_owned(),
        text,
    }
}

/// One window's overlay: its last closed window, and while visible the refresh thread's sender (dropping it stops that thread).
#[derive(Debug, Default)]
pub struct Overlay {
    last: Option<Closed>,
    refresh: Option<Sender<()>>,
}

impl Overlay {
    /// A window closed at `at`.
    pub fn record(&mut self, second: Second, at: Instant) {
        self.last = Some(Closed { second, at });
    }

    pub fn visible(&self) -> bool {
        self.refresh.is_some()
    }

    /// Shows it: `start` makes the refresh thread's sender. A visible overlay is left as it is.
    pub fn show(&mut self, start: impl FnOnce() -> Sender<()>) {
        if self.refresh.is_none() {
            self.refresh = Some(start());
        }
    }

    pub fn hide(&mut self) {
        self.refresh = None;
    }

    /// The rows to draw now; None while hidden.
    pub fn rows(&self, now: Instant, scale: f64) -> Option<Vec<OverlayRow>> {
        self.visible()
            .then(|| rows_at(self.last.as_ref(), now, scale))
    }
}

/// The app's setting (`ro.atl.overlay`), read once at the compositor's start (start.rs `prepare_start`).
static MODE: OnceLock<OverlayMode> = OnceLock::new();

/// Sets the setting for this process; the first call wins.
pub fn init(mode: OverlayMode) {
    let _ = MODE.set(mode);
}

/// The setting: `on` shows each new window's overlay at its start.
pub fn mode() -> OverlayMode {
    MODE.get().copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// Presses and releases of the chord with its modifier and without it: the toggle fires once per press of the key, the key never reaches the app, the modifier does.
    #[test]
    fn chord_toggles_once_per_press_and_swallows_the_key() {
        let mut c = Chord::default();
        assert_eq!(c.filter(true, 30), Action::Pass, "A passes");
        assert_eq!(c.filter(true, CHORD_MODIFIER), Action::Pass);
        assert_eq!(c.filter(true, CHORD_KEY), Action::Toggle);
        assert_eq!(c.filter(true, CHORD_KEY), Action::Swallow, "repeat");
        assert_eq!(c.filter(false, CHORD_KEY), Action::Swallow, "release");
        assert_eq!(c.filter(false, CHORD_MODIFIER), Action::Pass);
        assert_eq!(
            c.filter(true, CHORD_KEY),
            Action::Pass,
            "no modifier: the app's F12"
        );
        assert_eq!(c.filter(false, CHORD_KEY), Action::Pass);
        assert_eq!(c.filter(true, CHORD_MODIFIER), Action::Pass);
        assert_eq!(c.filter(true, CHORD_KEY), Action::Toggle, "second press");
    }

    /// The left Shift is not the chord's modifier: F12 under it passes to the app, not toggled.
    #[test]
    fn left_shift_is_not_the_modifier() {
        let mut c = Chord::default();
        assert_eq!(c.filter(true, 42), Action::Pass, "left shift");
        assert_eq!(c.filter(true, CHORD_KEY), Action::Pass);
    }

    /// The modifier released before F12: the release still ends the chord's press, and a plain press held past the modifier stays the app's.
    #[test]
    fn the_held_press_keeps_its_kind() {
        let mut c = Chord::default();
        assert_eq!(c.filter(true, CHORD_MODIFIER), Action::Pass);
        assert_eq!(c.filter(true, CHORD_KEY), Action::Toggle);
        assert_eq!(c.filter(false, CHORD_MODIFIER), Action::Pass);
        assert_eq!(
            c.filter(false, CHORD_KEY),
            Action::Swallow,
            "release of the chord"
        );
        assert_eq!(c.filter(true, CHORD_KEY), Action::Pass, "plain press");
        assert_eq!(c.filter(true, CHORD_MODIFIER), Action::Pass);
        assert_eq!(
            c.filter(true, CHORD_KEY),
            Action::Pass,
            "repeat of the app's key"
        );
        assert_eq!(c.filter(false, CHORD_KEY), Action::Pass, "its release");
        assert_eq!(c.filter(false, CHORD_KEY), Action::Pass, "a stray release");
    }

    /// Fixed numbers from input-event-codes.h: F12 = 88, Right Shift = 54.
    #[test]
    fn chord_codes_are_linux_codes() {
        assert_eq!(CHORD_KEY, 88);
        assert_eq!(CHORD_MODIFIER, 54);
    }

    fn second(
        presented: u64,
        taken: u64,
        buffer: (u32, u32),
        window: (u32, u32),
        elapsed_ns: u64,
    ) -> Second {
        Second {
            presented,
            taken,
            buffer,
            window,
            elapsed_ns,
        }
    }

    fn text(rows: &[OverlayRow], label: &str) -> String {
        rows.iter()
            .find(|r| r.label == label)
            .unwrap_or_else(|| panic!("no {label} row in {rows:?}"))
            .text
            .clone()
    }

    /// 30 frames presented in 500 ms is 60 fps (hand-derived: 30 / 0.5 s); the refused count is taken minus presented.
    #[test]
    fn rows_show_fps_refused_and_render() {
        let at = Instant::now();
        let closed = Closed {
            second: second(30, 31, (447, 745), (480, 800), 500 * MS),
            at,
        };
        let rows = rows_at(Some(&closed), at + Duration::from_millis(100), 1.0);
        assert_eq!(text(&rows, "fps"), "60 fps");
        assert_eq!(text(&rows, "refused"), "1 of 31");
        // 480 / 447 = 1.0738: two decimals
        assert_eq!(text(&rows, "render"), "447x745 -> window 480x800 (1.07x)");
        assert_eq!(text(&rows, "scale"), "1.00x");
        assert_eq!(text(&rows, "dpi"), "160 dpi");
    }

    /// `idle` from two windows' age on: 1.9 s is still the last rate, 2.0 s is idle; the other rows keep the last window.
    #[test]
    fn rows_go_idle_after_two_windows() {
        let at = Instant::now();
        let closed = Closed {
            second: second(60, 60, (1280, 720), (1280, 720), PERIOD_NS),
            at,
        };
        let young = rows_at(Some(&closed), at + Duration::from_millis(1900), 2.0);
        assert_eq!(text(&young, "fps"), "60 fps");
        let old = rows_at(Some(&closed), at + Duration::from_millis(2000), 2.0);
        assert_eq!(text(&old, "fps"), "idle");
        assert_eq!(text(&old, "render"), "1280x720 -> window 1280x720 (1.00x)");
        assert_eq!(text(&old, "scale"), "2.00x");
        assert_eq!(text(&old, "dpi"), "320 dpi");
    }

    /// Before any window closed the overlay says so, and an overlay shows only while visible.
    #[test]
    fn overlay_waits_then_shows_while_visible() {
        let now = Instant::now();
        let mut o = Overlay::default();
        assert_eq!(o.rows(now, 1.0), None, "hidden");
        o.show(|| std::sync::mpsc::channel().0);
        assert!(o.visible());
        let rows = o.rows(now, 1.0).expect("visible");
        assert_eq!(text(&rows, "fps"), "waiting for frames");
        o.record(second(30, 30, (447, 745), (480, 800), 500 * MS), now);
        assert_eq!(text(&o.rows(now, 1.0).expect("visible"), "fps"), "60 fps");
        o.hide();
        assert_eq!(o.rows(now, 1.0), None, "hidden again");
    }
}
