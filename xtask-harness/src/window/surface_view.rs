// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `surface-view` of `xtask test window` (SV2): software SurfaceViews (xtask-harness/testdata/surface-view, Main.java) in a software window, UI mode on the nested labwc at scale [`SCALE`].
//! The picture is worked out here from the fixture's spec (its colours, and the rectangles it logs after layout), never from the code under test:
//! the window colour everywhere; A (below the window, its hole punched) with the window's overlay drawn above it; B (setZOrderOnTop) covering its overlay; C (below, opaque, never drawn) showing its
//! background colour layer, black (SurfaceView.mBackgroundControl, `setRelativeLayer(.., Integer.MIN_VALUE)`, SurfaceView.java:2150; the colour quad of the compositor's Scene).
//! Sub-gates ([`checks`]): drawn (A and B posted a frame, C was left undrawn), readback (the last settled readback is that picture), pong (the window answered a ping),
//! controls: the picture check rejects pictures with one rule broken (no hole: A hidden under the window; z ignored: B under its overlay; no colour layer: C shows the window),
//! replaced: a key after the settled picture made A post a second frame over its shown one, so the window's release check has a shown buffer to judge;
//! offscreen: ENTER makes the fixture reparent B to null with its handle alive, and the second settled picture shows B's rectangle as the window draws it (SurfaceFlinger composes only layers under a root).

use std::path::Path;

use std::sync::Mutex;

use super::capture;
use super::{ACK_WAIT, Checks, Liveness, PONG_WAIT, await_presented, ping_timed, seen_at};
use crate::composer::{fnv1a64, word};
use crate::nested_wayland::{GATE_OUTPUT, Output};
use crate::wait::{Miss, Wait, until, within};
use crate::wayland_proxy::{Event as ProxyEvent, Proxy};

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/surface-view";
/// The marker (Main.java onResume).
pub const MARKER: &str = "AtlWindow: onResume reached";
/// HiDPI: a fractional scale, as a laptop's 1.6 (move_output.rs SCALED_OUTPUT).
pub const SCALE: f64 = 1.6;
/// The gate's single output, at [`SCALE`].
pub const OUTPUT: Output = Output {
    scale: SCALE,
    ..GATE_OUTPUT
};
/// The fixture's layout line (Main.java onGlobalLayout).
const LAYOUT: &str = "AtlWindow: sv layout ";
/// Main.java's colours (ARGB ints there), as RGBA bytes.
const WINDOW: [u8; 4] = [0x20, 0x40, 0x60, 0xff];
const A: [u8; 4] = [0xc0, 0x80, 0x20, 0xff];
const B: [u8; 4] = [0x20, 0xc0, 0x80, 0xff];
const OVERLAY: [u8; 4] = [0xf0, 0xf0, 0xf0, 0xff];
/// SurfaceView.mBackgroundColor's default, Color.BLACK (SurfaceView.java:264).
const BACKGROUND: [u8; 4] = [0, 0, 0, 0xff];

/// `l,t,r,b` in window pixels.
#[derive(Clone, Copy, Debug)]
struct Rect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Rect {
    fn parse(s: &str) -> Option<Rect> {
        let v: Vec<u32> = s
            .split(',')
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        match v[..] {
            [left, top, right, bottom] => Some(Rect {
                left,
                top,
                right,
                bottom,
            }),
            _ => None,
        }
    }

    fn contains(&self, x: u32, y: u32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }
}

/// What the fixture laid out.
#[derive(Clone, Copy, Debug)]
struct Layout {
    width: u32,
    height: u32,
    a: Rect,
    b: Rect,
    c: Rect,
    over_a: Rect,
    over_b: Rect,
}

fn layout(app: &str) -> Result<Layout, String> {
    let line = app
        .lines()
        .find(|l| l.contains(LAYOUT))
        .ok_or("no layout line from the fixture")?;
    let rect = |key: &str| {
        word(line, key)
            .and_then(Rect::parse)
            .ok_or_else(|| format!("no {key}= in {line}"))
    };
    let (w, h) = word(line, "window")
        .and_then(|s| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .ok_or_else(|| format!("no window= in {line}"))?;
    Ok(Layout {
        width: w,
        height: h,
        a: rect("a")?,
        b: rect("b")?,
        c: rect("c")?,
        over_a: rect("overA")?,
        over_b: rect("overB")?,
    })
}

/// Which composition rules the expected picture follows; the controls turn one off.
#[derive(Clone, Copy)]
struct Rules {
    hole: bool,
    z_on_top: bool,
    colour_layer: bool,
    /// B is on screen; false after the fixture reparents its SurfaceControl to null (offscreen: SurfaceFlinger composes only what hangs from a root, LayerHierarchy.cpp attachToParent).
    b_on_screen: bool,
}

const ALL: Rules = Rules {
    hole: true,
    z_on_top: true,
    colour_layer: true,
    b_on_screen: true,
};

/// The picture after ENTER: B offscreen, everything else as [`ALL`].
const B_OFFSCREEN: Rules = Rules {
    b_on_screen: false,
    ..ALL
};

/// The picture of `l` under `rules`, RGBA rows of the window's width, top first: per pixel the topmost of (window content, SurfaceViews by z).
fn picture(l: &Layout, rules: Rules) -> Vec<u8> {
    let mut out = Vec::with_capacity(l.width as usize * l.height as usize * 4);
    for y in 0..l.height {
        for x in 0..l.width {
            // z ignored: B sits under the window, which draws its own colour there (an on-top SurfaceView punches no hole)
            let px = if rules.b_on_screen && rules.z_on_top && l.b.contains(x, y) {
                B
            } else if l.over_a.contains(x, y) || l.over_b.contains(x, y) {
                OVERLAY
            } else if rules.hole && l.a.contains(x, y) {
                A
            } else if rules.hole && rules.colour_layer && l.c.contains(x, y) {
                BACKGROUND
            } else {
                WINDOW
            };
            out.extend_from_slice(&px);
        }
    }
    out
}

fn drawn_check(app: &str) -> Result<String, String> {
    for line in [
        "AtlWindow: sv a drew ",
        "AtlWindow: sv b drew ",
        "AtlWindow: sv c left undrawn ",
    ] {
        if !app.contains(line) {
            return Err(format!("no `{}` line", line.trim_end()));
        }
    }
    Ok("A and B drew with lockCanvas, C left undrawn".to_owned())
}

/// The settled picture's size and digest against [`picture`] under `rules`.
fn readback(
    pictures: &Mutex<capture::Seen>,
    index: usize,
    l: &Layout,
    rules: Rules,
) -> Result<String, String> {
    let shot = capture::picture(pictures, index)?;
    let size = format!("{}x{}", shot.size.0, shot.size.1);
    let want_size = format!("{}x{}", l.width, l.height);
    if size != want_size {
        return Err(format!("the picture is {size}, the window {want_size}"));
    }
    let got = format!("{:016x}", shot.digest);
    let want = format!("{:016x}", fnv1a64(&picture(l, rules)));
    if got != want {
        return Err(format!("picture {got}, the picture {want}"));
    }
    Ok(format!("picture {want_size} = the picture ({want})"))
}

fn readback_check(pictures: &Mutex<capture::Seen>, app: &str) -> Result<String, String> {
    let l = layout(app)?;
    readback(pictures, 0, &l, ALL)
}

/// The fixture's line once its `reparent(b, null)` transaction committed (Main.java onKeyUp ENTER).
const OFFSCREEN: &str = "AtlWindow: sv b offscreen committed";
/// input-event-codes.h KEY_ENTER: the fixture's reparent key (KeyEvent.KEYCODE_ENTER).
const KEY_ENTER: u32 = 28;

/// After B's SurfaceControl was reparented to null with its handle alive, the second settled picture is [`B_OFFSCREEN`] and the compositor counted the layer offscreen (`layers_offscreen`).
fn offscreen_check(pictures: &Mutex<capture::Seen>, app: &str) -> Result<String, String> {
    if !app.contains(OFFSCREEN) {
        return Err(format!("no `{OFFSCREEN}` line"));
    }
    let line = crate::composer::last_counters(app).ok_or("no `composer: counters` line")?;
    let offscreen = crate::composer::field(line, "layers_offscreen").unwrap_or(0);
    if offscreen == 0 {
        return Err("B reparented to null, but layers_offscreen=0".to_owned());
    }
    let l = layout(app)?;
    let shown = readback(pictures, 1, &l, B_OFFSCREEN)?;
    Ok(format!("B offscreen ({offscreen} layer(s)): {shown}"))
}

/// Each picture with one rule broken differs from the real one; with the real readback passing, each would fail it.
fn controls(app: &str) -> Result<String, String> {
    let l = layout(app)?;
    let real = fnv1a64(&picture(&l, ALL));
    let broken = [
        ("no hole", Rules { hole: false, ..ALL }),
        (
            "z ignored",
            Rules {
                z_on_top: false,
                ..ALL
            },
        ),
        (
            "no colour layer",
            Rules {
                colour_layer: false,
                ..ALL
            },
        ),
        ("B offscreen", B_OFFSCREEN),
    ];
    let same: Vec<&str> = broken
        .iter()
        .filter(|(_, r)| fnv1a64(&picture(&l, *r)) == real)
        .map(|(n, _)| *n)
        .collect();
    if same.is_empty() {
        Ok(
            "no hole / z ignored / no colour layer / B offscreen each change the picture"
                .to_owned(),
        )
    } else {
        Err(format!("broken rules {same:?} give the real picture"))
    }
}

/// The sub-gates.
pub fn checks(
    app: &str,
    liveness: &Result<Liveness, String>,
    pictures: &Mutex<capture::Seen>,
) -> Checks {
    Checks {
        subs: vec![
            ("drawn", drawn_check(app)),
            ("readback", readback_check(pictures, app)),
            ("controls", controls(app)),
            ("replaced", replaced_check(app)),
            ("offscreen", offscreen_check(pictures, app)),
        ],
        timed: vec![ping_timed(
            liveness,
            "the window answered a ping",
            "no pong",
        )],
    }
}

/// Main.java's line for A's second frame, posted on a key release.
const REDREW: &str = "AtlWindow: sv a redrew ";
/// input-event-codes.h KEY_SPACE: any key works, the fixture redraws A on every key release.
const KEY_SPACE: u32 = 57;

/// The release check's precondition: a buffer the window showed was replaced (A's first frame, shown in the settled picture, by the frame the key posts), so the core retired it for the window's
/// paint (`releases_held`). Without it the release check has nothing to judge: a buffer replaced in a scene the window never took is released at once with its acquire fence (AOSP's
/// dropped-buffer path), which is what a same-thread latch over an untaken scene does to the fixture's first window frame.
fn replaced_check(app: &str) -> Result<String, String> {
    if !app.contains(REDREW) {
        return Err(format!(
            "no `{}` line: the key never reached the fixture",
            REDREW.trim_end()
        ));
    }
    let line = crate::composer::last_counters(app).ok_or("no `composer: counters` line")?;
    let held = crate::composer::field(line, "releases_held").unwrap_or(0);
    if held == 0 {
        return Err(
            "A redrew, but no shown buffer was retired for the paint (releases_held=0)".to_owned(),
        );
    }
    Ok(format!(
        "A redrew over its shown frame; {held} shown buffer(s) retired for the paint"
    ))
}

/// The probe: the window's configure is acked, the fixture laid out, then one ping; after the settled picture, a key makes A post a second frame over the shown one ([`replaced_check`]).
pub fn drive(proxy: Proxy, app_log: &Path, probe: &capture::Probe) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    until(&Wait::log(
        "layout",
        "the fixture never laid out",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(LAYOUT),
    ))?;
    // input and configures before the app's first present meet the starting window, and the GTK thread may still be in that paint
    await_presented(app_log)?;
    proxy.inject_ping(1).map_err(|e| e.to_string())?;
    let mut absent = Vec::new();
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
    probe.record_settled();
    // the settled picture shows A's first frame, so the window holds it: the key's frame replaces a shown buffer
    proxy
        .inject_key(KEY_SPACE, true)
        .map_err(|e| e.to_string())?;
    proxy
        .inject_key(KEY_SPACE, false)
        .map_err(|e| e.to_string())?;
    until(&Wait::log(
        "redrew",
        "the fixture never redrew A on the key",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(REDREW),
    ))?;
    // B offscreen: ENTER reparents it to null; the second settled picture is judged by `offscreen_check`
    proxy
        .inject_key(KEY_ENTER, true)
        .map_err(|e| e.to_string())?;
    proxy
        .inject_key(KEY_ENTER, false)
        .map_err(|e| e.to_string())?;
    until(&Wait::log(
        "offscreen",
        "the fixture never committed B's reparent to null",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(OFFSCREEN),
    ))?;
    probe.record_settled();
    Ok(Liveness {
        answered,
        absent,
        ..Liveness::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "1.0 I AtlWindow: sv layout window=8x4 a=0,0,3,3 b=4,0,7,3 c=7,0,8,2 overA=1,1,2,2 overB=5,1,6,2\n";

    fn at(p: &[u8], x: usize, y: usize) -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [p[i], p[i + 1], p[i + 2], p[i + 3]]
    }

    /// The picture by hand on a small layout: window, A, overlay over A, B over its overlay, C's black background.
    #[test]
    fn picture_by_hand() {
        let l = layout(LINE).expect("layout");
        let p = picture(&l, ALL);
        assert_eq!(at(&p, 0, 0), A);
        assert_eq!(at(&p, 1, 1), OVERLAY);
        assert_eq!(at(&p, 5, 1), B);
        assert_eq!(at(&p, 7, 0), BACKGROUND);
        assert_eq!(at(&p, 7, 3), WINDOW);
        assert_eq!(at(&p, 3, 3), WINDOW);
        assert!(controls(LINE).is_ok());
        // B offscreen: its rectangle is the window's own drawing (on-top B punched no hole)
        let off = picture(&l, B_OFFSCREEN);
        assert_eq!(at(&off, 5, 1), OVERLAY);
        assert_eq!(at(&off, 4, 0), WINDOW);
        assert_eq!(at(&off, 0, 0), A);
    }

    /// The precondition holds only with A's second frame logged and a shown buffer retired; the dropped-scene run (releases_held=0) and a run whose key never arrived fail it.
    #[test]
    fn replaced_needs_the_redraw_and_a_shown_retirement() {
        let redrew = "1.0 I AtlWindow: sv a redrew on key 62\n";
        let counters = |held: u64| {
            format!("2.0 INFO composer: counters ticks=6 buffers_released=1 releases_held={held}\n")
        };
        assert!(replaced_check(&format!("{redrew}{}", counters(1))).is_ok());
        assert!(replaced_check(&format!("{redrew}{}", counters(0))).is_err());
        assert!(replaced_check(&counters(1)).is_err());
    }
}
