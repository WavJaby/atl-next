// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `tasks`: one process, two Tasks, two windows. The fixture's opener (Opener.java, window 1) starts a singleInstance activity (Single.java, window 2), whose first draw is held back 1 s.
//! Default run, the trampoline: the opener finishes at once. Its window must stay, with its last picture, until window 2 has presented: toplevels 1 -> 2 -> 1, never 0.
//! `--opener-stays`: both windows live; the desktop closes window 1, and the process and window 2 go on.
//! Both runs: window 2's first buffer is the app's content, at window 1's size; a press reaches it; closing it ends the process.
//! The windows are read off the wire (toplevels.rs). Measured, not judged: window 2's creation to its first buffer, and the longest gap in window 1's commits while window 2 was made (one display thread serves both).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    ACK_WAIT, BTN_LEFT, CLICK_POINT, DRAW_LINE, INPUT_SETTLE, Liveness, POLL, RESIZE_SETTLE, Sub,
    content_to_surface, line_stamp, seen_at,
};
use crate::toplevels::{Toplevel, Toplevels};
use crate::wait::{Miss, Wait, until, within};
use crate::wayland_proxy::{PointerAction, Proxy};

pub const FIXTURE: &str = "xtask-harness/testdata/window-tasks";
pub const STAYS_FIXTURE: &str = "xtask-harness/testdata/window-tasks-stay";

/// The composer's line at a window's first scene of the app (ui_window.rs `first_present`).
const FIRST_PRESENT: &str = "first present after_open_ms=";
/// atld's line once no window (or anything else) is left in use (the run goes on).
const LAST_APP_ENDED: &str = "atld: nothing in use";
const TOUCH_UP: &str = "touch action=1 ";

/// What the probe saw beside the wire record.
#[derive(Default)]
pub struct Seen {
    /// `--opener-stays`: the app process lived [`RESIZE_SETTLE`] after window 1 closed.
    pub outlived: Option<bool>,
    /// State after window 2's first buffer, before teardown closes its predecessor.
    toplevels_after_second_buffer: Option<usize>,
    first_destroyed_after_second_buffer: Option<bool>,
    /// The app's processes were gone after window 2 closed.
    pub ended: bool,
}

pub fn drive(
    proxy: Proxy,
    app_log: &Path,
    probe: &super::capture::Probe,
    atld_log: &Path,
    stays: bool,
    break_no_close_task: bool,
    seen: &Mutex<Seen>,
) -> Result<Liveness, Miss> {
    let tops = proxy.toplevels();
    let mut absent = Vec::new();
    let gone = || atl_diag::logfiles::read(atld_log).contains(LAST_APP_ENDED);
    let note = |f: &dyn Fn(&mut Seen)| {
        if let Ok(mut s) = seen.lock() {
            f(&mut s);
        }
    };
    let close = || proxy.inject_toplevel_close().map_err(|e| e.to_string());
    until(&Wait::logs(
        "second-window",
        "the second Task's window never showed a buffer",
        ACK_WAIT,
        POLL,
        &|| tops.all().get(1).is_some_and(|t| t.shown.is_some()),
    ))?;
    let first_closed = || tops.all().first().is_some_and(|t| t.destroyed.is_some());
    if stays {
        // both windows paint for a while, then the desktop closes the first
        std::thread::sleep(RESIZE_SETTLE);
        close()?;
    }
    if break_no_close_task {
        // Capture the deliberate break before teardown closes the desktop window.
        std::thread::sleep(RESIZE_SETTLE);
        let current = tops.all();
        note(&|s| {
            s.toplevels_after_second_buffer =
                Some(current.iter().filter(|t| t.destroyed.is_none()).count());
            s.first_destroyed_after_second_buffer =
                Some(current.first().is_some_and(|t| t.destroyed.is_some()));
        });
    } else {
        // a first window that stays is a judged answer (`toplevels`), not a probe stop
        seen_at(
            within(&Wait::logs(
                "first-window-closed",
                "the first Task's window never closed",
                super::PONG_WAIT,
                POLL,
                &first_closed,
            ))?,
            &mut absent,
        );
    }
    if stays {
        std::thread::sleep(RESIZE_SETTLE);
        let alive = !gone();
        note(&|s| s.outlived = Some(alive));
    }
    probe.record_settled();
    if break_no_close_task {
        // Proxy input follows the oldest live toplevel; the held opener keeps it off window 2.
        return Ok(Liveness {
            absent,
            ..Liveness::default()
        });
    }
    let (x, y) = content_to_surface(&atl_diag::logfiles::read(app_log), CLICK_POINT)?;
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
    close()?;
    let ended = seen_at(
        within(&Wait::logs(
            "process-ended",
            "the app's process outlived its last window",
            super::PONG_WAIT,
            POLL,
            &gone,
        ))?,
        &mut absent,
    )
    .is_some();
    note(&|s| s.ended = ended);
    Ok(Liveness {
        absent,
        ..Liveness::default()
    })
}

/// How many toplevels were up after each creation and destruction, in order.
fn counts(tops: &[Toplevel]) -> Vec<i32> {
    let mut steps: Vec<(u64, i32)> = tops
        .iter()
        .flat_map(|t| {
            [
                Some((t.created.mono_ns, 1)),
                t.destroyed.map(|d| (d.mono_ns, -1)),
            ]
        })
        .flatten()
        .collect();
    steps.sort_unstable();
    let mut up = 0;
    steps
        .iter()
        .map(|(_, step)| {
            up += step;
            up
        })
        .collect()
}

/// The longest time between two of `commits` that overlaps [from, to], ns.
fn longest_gap(commits: &[u64], from: u64, to: u64) -> Option<u64> {
    commits
        .windows(2)
        .filter(|w| w[1] >= from && w[0] <= to)
        .map(|w| w[1] - w[0])
        .max()
}

fn ms(ns: u64) -> u64 {
    Duration::from_nanos(ns).as_millis() as u64
}

pub fn checks(
    app: &str,
    record: &Arc<Toplevels>,
    captured: &Mutex<super::capture::Seen>,
    size: (u32, u32),
    stays: bool,
    break_no_close_task: bool,
    seen: &Mutex<Seen>,
) -> Vec<Sub> {
    let tops = record.all();
    let judged = |ok: bool, text: String| if ok { Ok(text) } else { Err(text) };
    let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
    let up = counts(&tops);
    // the last window's end is the process's own exit or its destroy, whichever the kill leaves time for: the count may stop at 1
    let counted = if break_no_close_task {
        judged(
            seen.toplevels_after_second_buffer == Some(1),
            format!(
                "{} toplevels after window 2's first buffer, want 1 after CLOSE_TASK",
                seen.toplevels_after_second_buffer.unwrap_or_default()
            ),
        )
    } else {
        judged(
            matches!(up.as_slice(), [1, 2, 1] | [1, 2, 1, 0]),
            format!("{up:?} toplevels up, want 1 -> 2 -> 1, then 0 at the end only"),
        )
    };
    let [first, second, ..] = tops.as_slice() else {
        return vec![("toplevels", counted)];
    };
    let Some((shown, second_size)) = second.shown else {
        return vec![("toplevels", counted)];
    };
    println!(
        "window: tasks: second window created -> first buffer {} ms; longest commit gap of the first window meanwhile {} ms (its commits {})",
        ms(shown.mono_ns - second.created.mono_ns),
        longest_gap(&first.commits_ns, second.created.mono_ns, shown.mono_ns)
            .map_or("-".to_owned(), |g| ms(g).to_string()),
        first.commits_ns.len(),
    );
    for line in app.lines().filter(|l| l.contains(FIRST_PRESENT)) {
        println!("window: tasks: {line}");
    }
    let at = |needle: &str| {
        app.lines()
            .rfind(|l| l.contains(needle))
            .and_then(line_stamp)
    };
    // the second window's content: the fixture drew, the composer presented that scene, and only then did the window commit a buffer. A blank map frame would commit before the present
    let (drew, presented) = (at(DRAW_LINE), at(FIRST_PRESENT));
    let content_first = drew
        .zip(presented)
        .is_some_and(|(d, p)| d <= p && p <= shown.wall_ms);
    let mut subs = vec![
        ("toplevels", counted),
        (
            "first-buffer",
            judged(
                content_first,
                format!(
                    "drawn {drew:?} <= presented {presented:?} <= first buffer {} (wall ms)",
                    shown.wall_ms
                ),
            ),
        ),
        (
            "size",
            judged(
                first.shown.is_some_and(|(_, s)| s == second_size),
                format!(
                    "second window {second_size:?}, first {:?} logical",
                    first.shown.map(|(_, s)| s)
                ),
            ),
        ),
        ("content", super::capture::judged(captured, 0, size, false)),
        (
            "press",
            judged(
                app.contains(TOUCH_UP),
                format!(
                    "the second window's activity got {} touch ups",
                    app.matches(TOUCH_UP).count()
                ),
            ),
        ),
        (
            "ended",
            judged(
                seen.ended,
                format!("the process ended with its last window: {}", seen.ended),
            ),
        ),
    ];
    if break_no_close_task {
        // The held opener is the proxy's oldest input target, so press/end are outside this break.
        subs.retain(|(name, _)| *name != "press" && *name != "ended");
    }
    if stays {
        subs.push((
            "outlived",
            judged(
                seen.outlived == Some(true),
                format!(
                    "the process lived after the first window closed: {:?}",
                    seen.outlived
                ),
            ),
        ));
    } else {
        let gone = first.destroyed.map(|d| d.mono_ns);
        let held = if break_no_close_task {
            seen.first_destroyed_after_second_buffer == Some(true)
        } else {
            gone.is_some_and(|g| g >= shown.mono_ns)
        };
        subs.push((
            "hold",
            judged(
                held,
                if break_no_close_task {
                    format!(
                        "first window destroyed after second buffer: {}",
                        seen.first_destroyed_after_second_buffer.unwrap_or(false)
                    )
                } else {
                    match gone {
                        Some(g) => format!(
                            "first window destroyed {} us after the second's first buffer",
                            (i128::from(g) - i128::from(shown.mono_ns)) / 1_000
                        ),
                        None => "first window never destroyed".to_owned(),
                    }
                },
            ),
        ));
    }
    subs
}
