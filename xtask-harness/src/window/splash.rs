// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `splash`: a window shows its theme's starting window until the app's first present, and one whose app dies before that goes away. Pictures are the nested compositor's output.
//! `order` -- the launcher logs `splash: shown after=N` and later `splash: replaced after=M`, N < M; `picture` / `resized` -- the background fills the content and the icon is centred on it at its size, at opening and after a configure while the app still draws nothing;
//! `dying` -- an app-started activity in a new process shows its own; `gone` -- once that process ended no pixel of it is left, and atld's log names the package and the status.
//! Break `--break-splash`: the fixture's styles are translucent, so no window has a splash.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use anyhow::{Result, ensure};

use super::{ACK_WAIT, DRAW_LINE, Liveness, Sub};
use crate::nested_wayland::NestedCompositor;
use crate::screencopy::{self, Image};
use crate::wait::{Miss, Wait, until};
use crate::wayland_proxy::Proxy;

pub const FIXTURE: &str = "xtask-harness/testdata/window-splash";
/// The process that dies: its log's name.
pub const DYING: &str = "com.example.atlsplash:dying";
/// atld's line for its end: halt(7) in Dying.java.
const DYING_LINE: &str = "com.example.atlsplash: process ";
const DYING_STATUS: &str = " ended by itself: exit status: 7";
/// The fixture's colours: Main's and Dying's background, the icon both use.
const BACKGROUND: u32 = 0x20_6090;
const DYING_BACKGROUND: u32 = 0x90_3020;
const ICON: u32 = 0xE0_A010;
const SHOWN: &str = "splash: shown after=";
const REPLACED: &str = "splash: replaced after=";
const NONE: &str = "splash: none (no spec)";
/// 160 dp x 1.2: an icon with no icon background behind it.
const ICON_DP: f64 = 192.0;
/// The share of the content's box in one of the two colours: all but the frame's rounded corners and the icon's blended edge.
const COVER: f64 = 0.95;
/// The configure sent while the starting window shows: smaller than the opening size on both sides.
const RESIZED: (i32, i32) = (700, 500);
/// A present and the compositor's repaint after a change.
const SETTLE: Duration = Duration::from_millis(700);

/// The pictures in the order they are taken, and how far the run is: the picture loop holds the compositor, the probe the proxy.
pub const STEPS: [&str; 4] = ["picture", "resized", "dying", "gone"];
static TAKEN: AtomicU8 = AtomicU8::new(0);
static READY: AtomicU8 = AtomicU8::new(0);

/// The negative control: the same fixture with translucent styles.
pub fn translucent(source: &Path, work: &Path) -> Result<PathBuf> {
    let fixture = work.join("translucent");
    crate::broadcast::copy_tree(source, &fixture)?;
    let theme = fixture.join("res/values/splash.xml");
    let original = std::fs::read_to_string(&theme)?;
    let end = "</style>";
    ensure!(original.contains(end), "no style in the fixture");
    let item = "<item name=\"android:windowIsTranslucent\">true</item></style>";
    std::fs::write(theme, original.replace(end, item))?;
    Ok(fixture)
}

/// Waits for picture `step` (1-based) to be taken.
fn taken(step: u8) -> Result<(), Miss> {
    let end = std::time::Instant::now() + ACK_WAIT;
    while TAKEN.load(Ordering::Acquire) < step {
        if std::time::Instant::now() > end {
            return Err(Miss::Wrong(format!(
                "no `{}` picture",
                STEPS[usize::from(step) - 1]
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The probe: resizes the starting window once its picture is taken, then follows the app's first frame and the second process's end.
pub fn drive(
    proxy: Proxy,
    app_log: &Path,
    dying_log: &Path,
    atld_log: &Path,
) -> Result<Liveness, Miss> {
    let log = |name: &'static str, why: &'static str, file: &Path, text: &str| {
        until(&Wait::log(name, why, ACK_WAIT, file, &|t: &str| {
            t.contains(text)
        }))
    };
    log("splash", "no starting window", app_log, SHOWN)?;
    READY.store(1, Ordering::Release);
    taken(1)?;
    proxy
        .inject_configure(RESIZED.0, RESIZED.1, 0x5_0001, &[])
        .map_err(|e| e.to_string())?;
    std::thread::sleep(SETTLE);
    READY.store(2, Ordering::Release);
    taken(2)?;
    log("draw", "the fixture never drew", app_log, DRAW_LINE)?;
    log(
        "dying-splash",
        "the second process showed no starting window",
        dying_log,
        SHOWN,
    )?;
    std::thread::sleep(SETTLE);
    READY.store(3, Ordering::Release);
    taken(3)?;
    log(
        "dying-end",
        "atld named no end of the second process",
        atld_log,
        DYING_STATUS,
    )?;
    std::thread::sleep(SETTLE);
    READY.store(4, Ordering::Release);
    taken(4)?;
    Ok(Liveness::default())
}

/// One picture, and whether the app had presented once it was read (then it is not the starting window's).
pub struct Shot {
    image: Image,
    late: bool,
}

/// Takes the next picture when the probe is ready for it; called from the gate's poll loop. Saved under `out`.
pub fn take(
    shots: &mut Vec<Result<Shot, String>>,
    app_log: &Path,
    nested: Option<&NestedCompositor>,
    out: &Path,
) {
    let step = shots.len();
    if step >= STEPS.len() || usize::from(READY.load(Ordering::Acquire)) <= step {
        return;
    }
    shots.push(match nested {
        None => Err("no nested compositor".to_owned()),
        Some(n) => screencopy::capture(n)
            .map_err(|e| format!("{e:#}"))
            .map(|image| {
                let _ = image.write_png(&out.join(format!("splash-{}.png", STEPS[step])));
                let late = std::fs::read_to_string(app_log).is_ok_and(|a| a.contains(REPLACED));
                Shot { image, late }
            }),
    });
    TAKEN.store(shots.len() as u8, Ordering::Release);
}

/// `after=<ms>` of the first line holding `prefix`.
fn after(app: &str, prefix: &str) -> Option<u64> {
    app.lines().find_map(|l| {
        let rest = &l[l.find(prefix)? + prefix.len()..];
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// The box (left, top, right, bottom; exclusive ends) and count of the pixels in one of `colours`.
fn area(image: &Image, colours: &[u32]) -> Option<([u32; 4], usize)> {
    let (pixels, _) = image.rgba.as_chunks::<4>();
    let (mut at, mut count) = ([u32::MAX, u32::MAX, 0, 0], 0);
    for (i, p) in pixels.iter().enumerate() {
        if colours.contains(&u32::from_be_bytes([0, p[0], p[1], p[2]])) {
            let (x, y) = (i as u32 % image.width, i as u32 / image.width);
            at = [
                at[0].min(x),
                at[1].min(y),
                at[2].max(x + 1),
                at[3].max(y + 1),
            ];
            count += 1;
        }
    }
    (count > 0).then_some((at, count))
}

/// The starting window in `image`: its content box is the background's (an icon alone is no starting window), the icon's box has the icon's side and the same centre, within a pixel.
fn splash(image: &Image, background: u32, scale: f64) -> Result<[u32; 4], String> {
    let (content, plain) =
        area(image, &[background]).ok_or("no pixel of the starting window's background")?;
    let (icon, drawn) =
        area(image, &[ICON]).ok_or(format!("no icon pixel in the content {content:?}"))?;
    let size = |b: [u32; 4]| (b[2] - b[0], b[3] - b[1]);
    let (w, h) = size(content);
    let share = (plain + drawn) as f64 / (f64::from(w) * f64::from(h));
    if share < COVER {
        return Err(format!(
            "{share:.3} of the content {content:?} is the starting window's, under {COVER}"
        ));
    }
    let side = ICON_DP * scale;
    let near = |a: u32, b: f64, off: f64| (f64::from(a) - b).abs() <= off;
    let (iw, ih) = size(icon);
    // the mask's blended edge costs up to a pixel a side
    if !near(iw, side, 2.0) || !near(ih, side, 2.0) {
        return Err(format!("the icon is {iw}x{ih}, not {side}"));
    }
    let twice = |b: [u32; 4]| (b[0] + b[2], b[1] + b[3]);
    let ((cx, cy), (ix, iy)) = (twice(content), twice(icon));
    if !near(cx, f64::from(ix), 2.0) || !near(cy, f64::from(iy), 2.0) {
        return Err(format!("the icon {icon:?} is not centred in {content:?}"));
    }
    Ok(content)
}

/// The sub-gates; `scale`: the output's.
pub fn checks(app: &str, atld: &str, shots: &[Result<Shot, String>], scale: f64) -> Vec<Sub> {
    let order = match (after(app, SHOWN), after(app, REPLACED)) {
        (Some(shown), Some(replaced)) if shown < replaced => Ok(format!(
            "time-to-splash {shown} ms, time-to-first-app-frame {replaced} ms (from the launcher's start)"
        )),
        (Some(shown), Some(replaced)) => Err(format!(
            "shown after={shown} is not before replaced after={replaced}"
        )),
        (None, _) if app.contains(NONE) => Err(format!("no splash: `{NONE}` logged")),
        (None, _) => Err(format!("no `{SHOWN}` line")),
        (Some(_), None) => Err(format!("no `{REPLACED}` line: the app never presented")),
    };
    let shot = |step: usize| match shots.get(step) {
        None => Err("not taken".to_owned()),
        Some(Err(e)) => Err(format!("screencopy: {e}")),
        Some(Ok(s)) => Ok(s),
    };
    let own = |step: usize| {
        shot(step).and_then(|s| {
            if s.late {
                return Err("the app's first present came before the picture was read".to_owned());
            }
            splash(&s.image, BACKGROUND, scale)
        })
    };
    let opened = own(0);
    let resized = own(1).and_then(|b| match &opened {
        Ok(a) if a[2] - a[0] == b[2] - b[0] => Err(format!("the content kept its size {b:?}")),
        _ => Ok(b),
    });
    let dying = shot(2).and_then(|s| splash(&s.image, DYING_BACKGROUND, scale));
    let line = atld
        .lines()
        .find(|l| l.contains(DYING_LINE) && l.contains(DYING_STATUS));
    let gone = shot(3).and_then(
        |s| match (area(&s.image, &[DYING_BACKGROUND, ICON]), line) {
            (Some((at, n)), _) => Err(format!(
                "{n} px of the dead app's window are left in {at:?}"
            )),
            (None, None) => Err("atld's log does not name the package and its status".to_owned()),
            (None, Some(line)) => Ok(line.to_owned()),
        },
    );
    let boxed = |r: Result<[u32; 4], String>| {
        r.map(|b| format!("content {b:?}, icon {ICON_DP} dp at its centre"))
    };
    vec![
        ("order", order),
        (STEPS[0], boxed(opened)),
        (STEPS[1], boxed(resized)),
        (STEPS[2], boxed(dying)),
        (STEPS[3], gone),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 400 x 300 picture: `icon` (left, top, side) on the background.
    fn image(icon: (u32, u32, u32)) -> Image {
        let rgba = (0..400 * 300u32)
            .flat_map(|i| {
                let (x, y) = (i % 400, i / 400);
                let inside = |v: u32, at: u32| (at..at + icon.2).contains(&v);
                let c = if inside(x, icon.0) && inside(y, icon.1) {
                    ICON
                } else {
                    BACKGROUND
                };
                let [_, r, g, b] = c.to_be_bytes();
                [r, g, b, 255]
            })
            .collect();
        Image {
            width: 400,
            height: 300,
            rgba,
        }
    }

    #[test]
    fn the_icon_must_be_centred_at_its_size() {
        assert_eq!(
            splash(&image((104, 54, 192)), BACKGROUND, 1.0),
            Ok([0, 0, 400, 300])
        );
        assert!(splash(&image((104, 54, 192)), BACKGROUND, 2.0).is_err());
        assert!(splash(&image((60, 54, 192)), BACKGROUND, 1.0).is_err());
        assert!(splash(&image((0, 0, 0)), BACKGROUND, 1.0).is_err());
        assert!(splash(&image((104, 54, 192)), DYING_BACKGROUND, 1.0).is_err());
    }

    #[test]
    fn order_and_end_are_read_from_the_logs() {
        let app = "x splash: shown after=120 background=#FF206090\ny splash: replaced after=2400\n";
        assert!(
            checks(app, "", &[], 1.0)[0]
                .1
                .as_ref()
                .is_ok_and(|s| s.contains("120") && s.contains("2400"))
        );
        assert!(
            checks(
                "splash: shown after=9\nsplash: replaced after=3\n",
                "",
                &[],
                1.0
            )[0]
            .1
            .is_err()
        );
        assert!(
            checks("splash: none (no spec)\n", "", &[], 1.0)[0]
                .1
                .as_ref()
                .is_err_and(|e| e.contains(NONE))
        );
        let black = || {
            Ok(Shot {
                image: Image {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                },
                late: false,
            })
        };
        let shots = [black(), black(), black(), black()];
        let atld = "atld: com.example.atlsplash: process 9 ended by itself: exit status: 7\n";
        assert!(checks(app, atld, &shots, 1.0)[4].1.is_ok());
        assert!(checks(app, "", &shots, 1.0)[4].1.is_err());
    }
}
