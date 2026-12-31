// SPDX-License-Identifier: AGPL-3.0-or-later
//! The harness's pictures of the app's window: atld's control `capture` (atl-screencap as the shell uid: GET_COMPOSER, captureDisplayById, the reply's fence and GraphicBuffer, the RGBA rows on stdout).
//! The picture is the window's content, not the display: 1440x900 on the 1920x1200 gate display (the opening size). Every UI stage that judges pixels takes them through [`Probe`]: a probe records a
//! settled picture, and each sub-gate judges the recorded picture against its own expectation ([`judged`], or its own pixels).
//! Stage `capture` (capture-API S3): (a) the picture is the quadrants at the opening size (UI mode, the gtk fixture draws them); (b) the fixture itself calls GET_COMPOSER from its own process
//! (Main.java `logComposer`) and logs the status: an app uid must be refused with SECURITY (AOSP: captureDisplay needs READ_FRAME_BUFFER). `--break-capture-caller` expects `ok` instead,
//! so (b) fails on the real refusal: a harness-side break, the registry is not changed.
//! (c) the probe sends `xdg_toplevel.close`: the services must receive the composer's REMOVE_TASK for the fixture's Task (`close`), and must have refused and counted the fixture's own REMOVE_TASK
//! naming a Task its uid does not own (`foreign`, Main.java `removeForeignTask`): the ownership refusal is the row's break, built into the run. Then AOSP's removeTask: the fixture runs
//! onPause, onStop, onDestroy in that order (`destroy`), and the services kill its process once it reported the destroy, not by the 1000 ms timeout, and every pid they killed is gone (`ended`).
//! (d) `timeout`, with `--idle-exit never` only (that run ends at the close): the probe starts the fixture again (control `start`), F11 arms a delayed onDestroy (Main.java), and the second close must end the process
//! by the services' timer (`no destroy within`) before that destroy. The delay must outlast the timer's printed duration (the product's KILL_TASK_PROCESSES_TIMEOUT, activity.rs).
//! Last, `atld-end`: with `--idle-exit 0` atld ends the run with status 0 and every process it ran is gone; without, the run goes on until the harness's stop ([`atld_end_judged`]).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::Pid;
use rustix::thread::{CpuSet, sched_setaffinity};

use super::{
    ACK_WAIT, Checks, DRAW_LINE, INPUT_SETTLE, Liveness, PONG_WAIT, Proxy, ProxyEvent, absence_of,
    absence_timed, await_presented, parse_wxh, ping_timed, quadrant_pixels, seen_at,
};
use crate::atld_run::capture_at;
use crate::composer::{fnv1a64, word};
use crate::starvation::{Budget, Timed};
use crate::wait::{Miss, Wait, until, within};

/// The second close's REMOVE_TASK wait and the F11 arm wait: (d)'s close-line absences, routed by the shared rule. The timer's own lines (`timer`, `timer-kill`) keep no budget.
const TIMEOUT_ABSENCES: [&str; 2] = ["armed", "close-sent"];

/// The fixture's log line for its GET_COMPOSER (xtask-harness/testdata/window Main.java): `composer GET_COMPOSER status=<ok|SECURITY|error> uid=<uid>`.
const COMPOSER_LINE: &str = "composer GET_COMPOSER status=";
/// The composer's line for the REMOVE_TASK it sent (atl-composer task_reports.rs), then the Task's number.
const SENT_LINE: &str = "task reports: REMOVE_TASK task ";
/// The services' line for a REMOVE_TASK they took (registry_service.rs `remove_task`): `services: removeTask task <n> of uid <uid>`.
const REMOVED_LINE: &str = "services: removeTask task ";
/// The fixture's lifecycle lines after the close (Main.java), in AOSP's removeTask order: pause, stop, destroy.
const LIFECYCLE: [&str; 3] = ["onPause reached", "onStop reached", "onDestroy reached"];
/// The services' removeTask line (activity_task.rs `remove_task`): `activity remove task <n> wait=<bool> at=<s>`.
const REMOVE_LINE: &str = "activity remove task ";
/// The services' kill line (activity.rs `kill_task_processes`): `task <n> removed: killing <package> pids [<pid>, ..] at=<s>`.
const KILLED_LINE: &str = " removed: killing ";
/// The timer's line when no destroy came within KILL_TASK_PROCESSES_TIMEOUT (activity.rs `kill_task_processes_on_timeout`).
const TIMED_OUT: &str = ": no destroy within ";
/// How long a killed pid may take to disappear: atld SIGKILLs the sandbox and its reaper thread waits on it; generous for a loaded host.
const GONE_WAIT: Duration = Duration::from_secs(5);
/// atld's line when the services report nothing in use (atld main.rs `idle_line`): the run ends, or goes on because the adaptation is off.
const RUN_ENDS: &str = "atld: nothing in use: the run ends (--idle-exit 0)";
const RUN_GOES_ON: &str = "the run goes on (--idle-exit never)";
/// The reply hook's count of a refused REMOVE_TASK, and the cause naming the fixture's foreign Task (Main.java FOREIGN_TASK = i32::MAX).
const FOREIGN_REFUSAL: &str = "status:PERMISSION_DENIED ICompositorRegistry.REMOVE_TASK";
const FOREIGN_CAUSE: &str = "does not own task 2147483647";
/// The close waits and the line each waits for: keep_missing keeps a budget only while the services text lacks its line.
const CLOSE_LINES: [(&str, &str); 3] = [
    ("foreign-cause", FOREIGN_CAUSE),
    ("removed", REMOVED_LINE),
    ("killed", KILLED_LINE),
];
/// Linux input KEY_F12 (input-event-codes.h): the fixture's foreign-probe trigger, KEYCODE_F12 on the Android side.
const KEY_F12: u32 = 88;
/// Linux input KEY_F11: the timeout sub-gate's switch, KEYCODE_F11 on the Android side (Main.java onKeyUp arms the delayed onDestroy). It reaches the relaunched window
/// because the proxy hands the injections over to it (wayland_proxy.rs `WindowRelease`).
const KEY_F11: u32 = 87;
/// The fixture's line when F11 armed the delay, and the line its delayed onDestroy logs first (`ms=` the delay, Main.java DESTROY_DELAY_MS).
const ARMED_LINE: &str = "destroy delay armed";
const DELAYED_LINE: &str = "onDestroy delayed ms=";
/// The composer's line when it brought a Task's open window to front (atl-composer ui_window.rs `raise_existing`), after `atl-composer: ui: task <n>`.
pub(crate) const TO_FRONT_LINE: &str = " to front";
/// How long the relaunched fixture may take to draw: a cold start under load (ime.rs `RELAUNCH_WAIT`: 8 s on a loaded host, 2026-11-21).
const DRAW_AFTER_START_WAIT: Duration = Duration::from_secs(20);
/// How long the close waits for the services' line: one GTK dispatch plus one binder transaction; generous for a loaded host.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// How long a probe polls for two captures that agree. One attempt is a spawn, a GET_COMPOSER and a readback of the frame the window shows. A window that never settles is the picture's own failure after this long;
/// the stage's watch waits for the probe (window.rs `watch_end`), so no teardown cuts it off.
const CAPTURE_WAIT: Duration = Duration::from_secs(6);
/// The pause between two attempts.
const ATTEMPT_GAP: Duration = Duration::from_millis(250);
/// The stage's watch after the marker: the first draw, then the probe's waits (at most [`CAPTURE_WAIT`] for (a), then (b) and the ping, then (c), then (d) where it runs).
pub(super) const CAPTURE_WINDOW_MS: u64 = 60_000;

/// One picture of the window: the size and RGBA rows of atld's reply and file, which [`Probe::shoot`] checks against each other. `digest` is FNV-1a 64 over `rgba`.
/// Serialized for the target agent's `live.json` without `rgba`: the remote stages (window.rs `REMOTE_STAGES`) judge size and digest only.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Shot {
    pub size: (u32, u32),
    pub digest: u64,
    #[serde(skip)]
    pub rgba: Vec<u8>,
}

/// What a probe recorded, read by the sub-gates once it is joined: each picture in order (Ok, or why none settled), and the refused caller (capture (b)).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Seen {
    pub(super) pictures: Vec<Result<Shot, String>>,
    pub(super) refusal: Option<Result<String, String>>,
    /// Capture (c): the desktop's close reached the services as REMOVE_TASK, and the foreign one was refused.
    pub(super) close: Option<Result<String, String>>,
    pub(super) foreign: Option<Result<String, String>>,
    /// Capture (c) after the removal: the lifecycle order, and the kill with its pids gone.
    pub(super) destroy: Option<Result<String, String>>,
    pub(super) ended: Option<Result<String, String>>,
    /// Capture (d), when it runs: the second Task's timer ended its process before the delayed destroy.
    pub(super) timeout: Option<Result<String, String>>,
    /// Sub-gate (d)'s own timer line (`remove task <n>: no destroy within `, its Task): its subject, so no fired timer of the run
    pub(super) timeout_subject: Option<String>,
    /// Every process under atld just before the close (services, binderd, gralloc, the app, sandbox helpers): none may outlive the run's end (atld-end).
    pub(super) ran: Vec<u32>,
    /// The settle budget of each picture whose captures never agreed (its index in `pictures`): local only, a remote run's pictures are judged.
    #[serde(skip)]
    pub(super) unsettled: Vec<(usize, Budget)>,
}

/// What a probe needs from the run: atld's root and the app's package (the capture route), where atld writes the bytes, and where its pictures go.
pub(super) struct Probe {
    pub root: PathBuf,
    pub package: String,
    pub out_dir: PathBuf,
    /// `--break-capture-caller`: sub-gate (b) expects the fixture served (`ok`), so it fails on the registry's SECURITY.
    pub break_caller: bool,
    pub seen: Arc<Mutex<Seen>>,
    /// The component atld starts again for sub-gate (d): `<package>/<activity>`, as the ime stage's relaunch.
    pub component: String,
    /// Sub-gate (d) runs: false with `--idle-exit 0`, where atld ends the run at the first close.
    pub timeout_close: bool,
    /// `--starve-close`: from the first close until its sub-gates read the logs, one burner on the gate's last CPU, the gate's tree pinned to it ([`Starved`]).
    pub starve_close: bool,
    /// `--break-delayed-close`: F11 arms the delayed onDestroy before the first close.
    pub delayed_close: bool,
}

impl Probe {
    /// One capture: atld's reply and the bytes it wrote. The reply's size and digest must agree with the bytes and the bytes must be size x 4.
    fn shoot(&self) -> Result<Shot, String> {
        std::fs::create_dir_all(&self.out_dir).map_err(|e| e.to_string())?;
        let out = self.out_dir.join("picture.rgba");
        let (size, rgba) = composer_picture(&self.root, &self.package, &out)?;
        Ok(Shot {
            size,
            digest: fnv1a64(&rgba),
            rgba,
        })
    }
}

/// One capture of `package`'s window through atld's control socket under `root` (the bytes go through `file`, removed after reading): its size and RGBA rows. The reply's size and digest must agree
/// with the bytes, and the bytes must be size x 4.
pub(crate) fn composer_picture(
    root: &Path,
    package: &str,
    file: &Path,
) -> Result<((u32, u32), Vec<u8>), String> {
    let captured = capture_at(root, package, file).map_err(|e| format!("{e:#}"));
    let _ = std::fs::remove_file(file);
    let (reply, rgba) = captured?;
    let summary = reply
        .strip_prefix("ok screencap: ")
        .ok_or_else(|| format!("no picture: {reply}"))?;
    let size = summary
        .split(' ')
        .next()
        .and_then(parse_wxh)
        .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
        .ok_or_else(|| format!("no size in the reply: {reply}"))?;
    let digest = fnv1a64(&rgba);
    let reported = summary.split("fnv1a64=").nth(1).unwrap_or_default();
    if reported != format!("{digest:016x}") {
        return Err(format!(
            "the reply says {reported}, the bytes are {digest:016x}"
        ));
    }
    let want = size.0 as usize * size.1 as usize * 4;
    if rgba.len() != want {
        return Err(format!(
            "the file holds {} bytes, the {}x{} picture is {want}",
            rgba.len(),
            size.0,
            size.1
        ));
    }
    Ok((size, rgba))
}

impl Probe {
    /// Records one settled picture after the fixture's first draw (and the input settle). Without the draw, the record is the error.
    pub(super) fn record_after_draw(&self, app_log: &Path) {
        let drawn = until(&Wait::log(
            "draw",
            "the fixture never drew",
            ACK_WAIT,
            app_log,
            &|t: &str| t.contains(DRAW_LINE),
        ));
        let (picture, unsettled) = if drawn.is_ok() {
            std::thread::sleep(INPUT_SETTLE);
            self.settle()
        } else {
            (Err("the fixture never drew".to_owned()), None)
        };
        self.push(picture, unsettled);
    }

    /// Records one settled picture now: see [`Probe::settle`].
    pub(super) fn record_settled(&self) {
        let (picture, unsettled) = self.settle();
        self.push(picture, unsettled);
    }

    /// Captures until two in a row agree in size and digest (the window has shown its frame), at most [`CAPTURE_WAIT`] (declared wait `capture-settle`). Past that, the last capture is the error:
    /// a sub-gate that judges the picture then names it, a window still changing is not a picture of anything. The budget: see [`settle_outcome`].
    fn settle(&self) -> (Result<Shot, String>, Option<Budget>) {
        let previous: RefCell<Option<Shot>> = RefCell::new(None);
        let agreed: RefCell<Option<Shot>> = RefCell::new(None);
        let last_error = RefCell::new(String::new());
        let held = || {
            match self.shoot() {
                Ok(shot) => {
                    let mut previous = previous.borrow_mut();
                    if previous
                        .as_ref()
                        .is_some_and(|p| p.size == shot.size && p.digest == shot.digest)
                    {
                        *agreed.borrow_mut() = Some(shot);
                        return true;
                    }
                    *previous = Some(shot);
                }
                Err(e) => {
                    *previous.borrow_mut() = None;
                    *last_error.borrow_mut() = e;
                }
            }
            false
        };
        let waited = within(&Wait::logs(
            "capture-settle",
            format!("no two captures agreed within {CAPTURE_WAIT:?}"),
            CAPTURE_WAIT,
            ATTEMPT_GAP,
            &held,
        ));
        settle_outcome(waited, agreed.take(), previous.take(), last_error.take())
    }

    fn push(&self, picture: Result<Shot, String>, unsettled: Option<Budget>) {
        if let Ok(mut seen) = self.seen.lock() {
            if let Some(b) = unsettled {
                let index = seen.pictures.len();
                seen.unsettled.push((index, b));
            }
            seen.pictures.push(picture);
        }
    }
}

/// The settle's picture and budget. Only "captures came but no two agreed" keeps the budget (starvation can slow a frame's arrival); a failing capture (`previous` None at the bound) and a wrong picture are judged.
fn settle_outcome(
    waited: Result<crate::wait::Seen, Miss>,
    agreed: Option<Shot>,
    previous: Option<Shot>,
    last_error: String,
) -> (Result<Shot, String>, Option<Budget>) {
    match waited {
        Ok(crate::wait::Seen::At(_)) => (
            agreed.ok_or_else(|| "the settle held without a picture".to_owned()),
            None,
        ),
        Ok(crate::wait::Seen::Absent(b)) => match previous {
            Some(p) => (
                Err(format!(
                    "no two captures agreed within {CAPTURE_WAIT:?}: last {}x{} digest {:016x}",
                    p.size.0, p.size.1, p.digest
                )),
                Some(b),
            ),
            None => (Err(last_error), None),
        },
        Err(miss) => (Err(miss.text()), None),
    }
}

/// The picture the probe recorded at `index` (its order), or why there is none.
pub(super) fn picture(seen: &Mutex<Seen>, index: usize) -> Result<Shot, String> {
    let seen = seen.lock().map_err(|e| e.to_string())?;
    seen.pictures.get(index).cloned().unwrap_or_else(|| {
        Err(format!(
            "the probe recorded {} picture(s), none at {index}",
            seen.pictures.len()
        ))
    })
}

/// Judges the picture at `index` as the quadrants at `size` ([`quadrants`]). `swap_rb`: the hwui break's expectation (R and B swapped), which the picture must then fail to match.
pub(super) fn judged(
    seen: &Mutex<Seen>,
    index: usize,
    size: (u32, u32),
    swap_rb: bool,
) -> Result<String, String> {
    quadrants(&picture(seen, index)?, size, swap_rb)
}

/// Whether `shot` is the quadrants at `(width, height)`: its size, then its digest (the fixture's draw, window.rs `quadrant_pixels`).
pub(super) fn quadrants(
    shot: &Shot,
    (width, height): (u32, u32),
    swap_rb: bool,
) -> Result<String, String> {
    if shot.size != (width, height) {
        return Err(format!(
            "the picture is {}x{}, the window is {width}x{height}",
            shot.size.0, shot.size.1
        ));
    }
    let mut want = quadrant_pixels(width, height);
    if swap_rb {
        want.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p.swap(0, 2));
    }
    let expected = fnv1a64(&want);
    if shot.digest != expected {
        return Err(format!(
            "digest {:016x}, the quadrants {expected:016x}",
            shot.digest
        ));
    }
    Ok(format!(
        "picture {width}x{height}, digest {expected:016x} = the quadrants"
    ))
}

/// Drops the close waits' budgets whose line `services` holds: that line came after its wait gave up (an event), so its check stays judged.
fn keep_missing(absent: &mut Vec<Budget>, services: &str) {
    absent.retain(|b| {
        let Some((_, line)) = CLOSE_LINES.iter().find(|(wait, _)| *wait == b.wait) else {
            return true;
        };
        !services.contains(*line)
    });
}

/// Drops the `gone` budget when `ended` fails for a reason other than survivors (a timeout kill, no pid): the survivors' absence is then no cause of that failure.
fn keep_gone(absent: &mut Vec<Budget>, services: &str) {
    if ended_judged(services, Some(Vec::new())).is_err() {
        absent.retain(|b| b.wait != "gone");
    }
}

/// The capture stage's probe, from the proxy's side: (a) the picture, then (b) the fixture's refusal, then a ping must be answered, then (c) the desktop closes the window (last: it ends the window).
pub(super) fn drive(
    proxy: Proxy,
    app_log: &Path,
    services_log: &Path,
    probe: &Probe,
    atld: u32,
) -> Result<Liveness, Miss> {
    probe.record_after_draw(app_log);
    let refusal = refused(app_log, probe);
    if let Ok(mut seen) = probe.seen.lock() {
        seen.refusal = Some(refusal);
    }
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
    // the foreign probe's trigger (Main.java onKeyUp): only this stage presses F12; its refusal is counted before the close
    for pressed in [true, false] {
        proxy
            .inject_key(KEY_F12, pressed)
            .map_err(|e| e.to_string())?;
    }
    // not a probe stop: the close sub-gate judges what the services logged (close_judged)
    if let Ok(seen) = within(&Wait::log(
        "foreign-cause",
        "no foreign refusal logged",
        CLOSE_WAIT,
        services_log,
        &|t: &str| t.contains(FOREIGN_CAUSE),
    )) {
        seen_at(seen, &mut absent);
    }
    let ran = descendants(atld);
    if let Ok(mut seen) = probe.seen.lock() {
        seen.ran = ran;
    }
    if probe.delayed_close {
        arm_delayed_destroy(&proxy, app_log, &mut absent)?;
    }
    let starved = if probe.starve_close {
        Some(Starved::start(atld)?)
    } else {
        None
    };
    proxy.inject_toplevel_close().map_err(|e| e.to_string())?;
    // the line, not its arguments: a removal the registry refused never writes it, and close_judged names what is missing
    if let Ok(seen) = within(&Wait::log(
        "removed",
        "no removal logged",
        CLOSE_WAIT,
        services_log,
        &|t: &str| t.contains(REMOVED_LINE),
    )) {
        seen_at(seen, &mut absent);
    }
    if let Ok(seen) = within(&Wait::log(
        "killed",
        "no kill logged",
        CLOSE_WAIT,
        services_log,
        &|t: &str| t.contains(KILLED_LINE),
    )) {
        seen_at(seen, &mut absent);
    }
    let read = atl_diag::logfiles::read;
    let services = read(services_log);
    // read once, here: timed_close's second close writes its lines after this and must not count as present
    keep_missing(&mut absent, &services);
    let still = killed_pids(&services).map(|pids| {
        let (still, budget) = gone_within("gone", pids);
        absent.extend(budget);
        still
    });
    keep_gone(&mut absent, &services);
    let app = read(app_log);
    if let Ok(mut seen) = probe.seen.lock() {
        seen.close = Some(close_judged(&app, &services));
        seen.foreign = Some(foreign_judged(&services));
        seen.destroy = Some(destroy_judged(&app));
        seen.ended = Some(ended_judged(&services, still));
    }
    drop(starved);
    // after the rows above read their logs: the second close's lines must not reach them
    if probe.timeout_close {
        let timeout = timed_close(&proxy, app_log, services_log, probe, &mut absent);
        if let Ok(mut seen) = probe.seen.lock() {
            seen.timeout = Some(timeout);
        }
    }
    Ok(Liveness {
        answered,
        absent,
        ..Liveness::default()
    })
}

/// Sub-gate (c) close: after `xdg_toplevel.close` the composer sent REMOVE_TASK (its line names the Task) and the services took it for that Task from the fixture's uid (their line), and counted it.
/// The services accept only a Task the caller's uid owns, so a matching line is the right Task; the uid is the one the fixture logged for its GET_COMPOSER.
fn close_judged(app: &str, services: &str) -> Result<String, String> {
    let sent = app
        .lines()
        .find_map(|l| l.split_once(SENT_LINE).map(|(_, t)| t.trim()))
        .ok_or("xdg_toplevel.close: the composer sent no REMOVE_TASK")?;
    let uid = app
        .lines()
        .find(|l| l.contains(COMPOSER_LINE))
        .and_then(|l| word(l, "uid"))
        .ok_or("the fixture never logged its uid (GET_COMPOSER line)")?;
    let want = format!("{REMOVED_LINE}{sent} of uid {uid}");
    if !services.lines().any(|l| l.contains(&want)) {
        return Err(format!(
            "the services never took REMOVE_TASK of task {sent} from uid {uid} (want `{want}`)"
        ));
    }
    Ok(format!("REMOVE_TASK task {sent} of uid {uid} taken"))
}

/// Sub-gate (c) destroy: after the composer sent REMOVE_TASK the fixture logged onPause, onStop, onDestroy, in that order (Task.removeActivities -> finishIfPossible on the resumed top).
fn destroy_judged(app: &str) -> Result<String, String> {
    let after = app
        .split_once(SENT_LINE)
        .map(|(_, rest)| rest)
        .ok_or("xdg_toplevel.close: the composer sent no REMOVE_TASK")?;
    let mut at = 0;
    for step in LIFECYCLE {
        at += after[at..]
            .find(step)
            .ok_or_else(|| format!("no `{step}` after REMOVE_TASK in the order {LIFECYCLE:?}"))?;
    }
    Ok("onPause, onStop, onDestroy after REMOVE_TASK".to_owned())
}

/// The pids of the services' kill line; None when there is none.
fn killed_pids(services: &str) -> Option<Vec<i32>> {
    let line = services.lines().find(|l| l.contains(KILLED_LINE))?;
    let list = line.split_once(" pids [")?.1.split_once(']')?.0;
    list.split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| p.trim().parse().ok())
        .collect()
}

/// The `at=` wall stamp of the first line holding `needle`, seconds.
fn stamp(text: &str, needle: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.contains(needle))
        .and_then(|l| word(l, "at"))
        .and_then(|s| s.parse().ok())
}

/// Sub-gate (c) ended: the services killed the Task's process (at least one pid) after its destroy report, not by the timeout, and every pid is gone. `still`: the pids alive
/// [`GONE_WAIT`] after the kill line, None when there is no kill line. Reports the remove -> kill latency.
fn ended_judged(services: &str, still: Option<Vec<i32>>) -> Result<String, String> {
    let still = still.ok_or_else(|| format!("no `{KILLED_LINE}` line in the services log"))?;
    let pids = killed_pids(services).unwrap_or_default();
    if pids.is_empty() {
        return Err("the kill line names no pid".to_owned());
    }
    if let Some(l) = services.lines().find(|l| l.contains(TIMED_OUT)) {
        return Err(format!(
            "killed by the timeout, not after onDestroy: {}",
            l.trim()
        ));
    }
    if !still.is_empty() {
        return Err(format!(
            "pids {still:?} still alive {GONE_WAIT:?} after the kill"
        ));
    }
    let latency = match (stamp(services, REMOVE_LINE), stamp(services, KILLED_LINE)) {
        (Some(a), Some(b)) => format!("{:.0} ms", (b - a) * 1000.0),
        _ => "unknown".to_owned(),
    };
    Ok(format!(
        "pids {pids:?} killed after onDestroy and gone; remove -> kill {latency}"
    ))
}

/// `am start` of the running fixture reuses its Task: START_TASK_TO_FRONT (2), the composer brings the window to front, no new Task and no second record.
fn reused(
    start: &impl Fn() -> Result<String, String>,
    app_log: &Path,
    services_log: &Path,
) -> Result<(), String> {
    let app_at = len_of(app_log);
    let services_at = len_of(services_log);
    let reply = start()?;
    if !reply.ends_with("-> 2") {
        return Err(format!("a second start of the running fixture: {reply}"));
    }
    if !wait_line_after(app_log, app_at, TO_FRONT_LINE, DRAW_AFTER_START_WAIT) {
        return Err("a second start: the composer brought no window to front".to_owned());
    }
    if text_after(services_log, services_at).contains("activity start makes task") {
        return Err("a second start made another Task".to_owned());
    }
    Ok(())
}

/// Sub-gate (d) timeout: the fixture starts again through atld's control `start` (ime.rs relaunch does the same), F11 arms its delayed onDestroy, then the window closes. Only the lines after
/// that close are judged ([`timeout_judged`]): the services' timer must end the new Task's process before the delayed destroy.
/// `absent` keeps only [`TIMEOUT_ABSENCES`]: the timer's own lines and the killed pids are the sub-gate's subject (KILL_TASK_PROCESSES_TIMEOUT), never excused.
fn timed_close(
    proxy: &Proxy,
    app_log: &Path,
    services_log: &Path,
    probe: &Probe,
    absent: &mut Vec<Budget>,
) -> Result<String, String> {
    let app_start = len_of(app_log);
    // `am start <package>`, a launcher's tap: once on the stopped fixture, then on the running one
    let package = probe.component.split('/').next().unwrap_or_default();
    let start = || {
        let reply = crate::atld_run::control_at(&probe.root, &format!("start {package}"))
            .map_err(|e| format!("relaunch: {e:#}"))?;
        if !reply.starts_with("ok") {
            return Err(format!("relaunch refused: {reply}"));
        }
        Ok(reply)
    };
    start()?;
    if !wait_line_after(app_log, app_start, DRAW_LINE, DRAW_AFTER_START_WAIT) {
        return Err("the relaunched fixture never drew".to_owned());
    }
    reused(&start, app_log, services_log)?;
    std::thread::sleep(INPUT_SETTLE);
    arm_delayed_destroy(proxy, app_log, absent)?;
    let app_close = len_of(app_log);
    let services_close = len_of(services_log);
    proxy.inject_toplevel_close().map_err(|e| e.to_string())?;
    if let Ok(seen) = line_after(
        "close-sent",
        "the second close: the composer sent no REMOVE_TASK",
        app_log,
        app_close,
        SENT_LINE,
    ) {
        seen_at(seen, absent);
    }
    // the timer's lines: (d)'s subject, so their absences keep no budget (a failed timer claim is never excused)
    let _ = line_after(
        "timer",
        "no timer line after the second close",
        services_log,
        services_close,
        TIMED_OUT,
    );
    let _ = line_after(
        "timer-kill",
        "no kill line after the second close",
        services_log,
        services_close,
        KILLED_LINE,
    );
    let app = text_after(app_log, app_close);
    let services = text_after(services_log, services_close);
    // the shared rule: a REMOVE_TASK in the text judged came after its wait gave up, an event
    if sent_task(&app).is_some() {
        absent.retain(|b| b.wait != "close-sent");
    }
    if let (Ok(mut seen), Some(sent)) = (probe.seen.lock(), sent_task(&app)) {
        seen.timeout_subject = Some(format!("remove task {sent}{TIMED_OUT}"));
    }
    timeout_judged(
        &app,
        &services,
        killed_pids(&services).map(|pids| gone_within("timeout-gone", pids).0),
    )
}

/// F11 arms the shown fixture's delayed onDestroy (Main.java onKeyUp); Err when its line does not follow, its absence's budget kept in `absent`.
fn arm_delayed_destroy(
    proxy: &Proxy,
    app_log: &Path,
    absent: &mut Vec<Budget>,
) -> Result<(), String> {
    let start = len_of(app_log);
    for pressed in [true, false] {
        proxy
            .inject_key(KEY_F11, pressed)
            .map_err(|e| e.to_string())?;
    }
    let seen = line_after(
        "armed",
        "the fixture did not arm its delay",
        app_log,
        start,
        ARMED_LINE,
    )
    .map_err(|m| m.text())?;
    if seen_at(seen, absent).is_none() {
        return Err(format!(
            "no `{ARMED_LINE}` after F11: the fixture did not arm its delay"
        ));
    }
    Ok(())
}

/// Declared wait (bound [`CLOSE_WAIT`]) for `needle` in the log after byte `at`.
fn line_after(
    name: &'static str,
    why: &str,
    path: &Path,
    at: usize,
    needle: &str,
) -> Result<crate::wait::Seen, Miss> {
    let held = || text_after(path, at).contains(needle);
    within(&Wait::logs(name, why, CLOSE_WAIT, ATTEMPT_GAP, &held))
}

/// The Task of the first REMOVE_TASK the composer sent in `app` (the caller passes the lines after the second close).
fn sent_task(app: &str) -> Option<&str> {
    app.lines()
        .find_map(|l| l.split_once(SENT_LINE).map(|(_, t)| t.trim()))
}

/// Sub-gate (d) timeout, on the lines after the second close: the composer sent REMOVE_TASK for a Task; the services' timer fired for it (`no destroy within <D>`, D as the product prints
/// KILL_TASK_PROCESSES_TIMEOUT); the fixture's delayed onDestroy had not reached `onDestroy reached` by the kill (the destroy did not come first); the kill line for the Task follows the timer
/// line and its pids are gone. `still`: the pids alive after the kill ([`gone_within`]), None when there is no kill line. The delay (`onDestroy delayed ms=`) must outlast D.
fn timeout_judged(app: &str, services: &str, still: Option<Vec<i32>>) -> Result<String, String> {
    let sent = sent_task(app).ok_or("the second close: the composer sent no REMOVE_TASK")?;
    let delayed = app
        .lines()
        .find(|l| l.contains(DELAYED_LINE))
        .ok_or_else(|| {
            format!("no `{DELAYED_LINE}` line: the fixture's onDestroy was not delayed")
        })?;
    let delay: f64 = word(delayed, "ms")
        .and_then(|ms| ms.parse().ok())
        .ok_or_else(|| format!("no delay in `{}`", delayed.trim()))?;
    let timer_text = format!("remove task {sent}{TIMED_OUT}");
    let timer = services
        .lines()
        .position(|l| l.contains(&timer_text))
        .ok_or_else(|| {
            format!("no `remove task {sent}: no destroy within <D>` line: the destroy came first, or the timer did not fire")
        })?;
    let timeout = services
        .lines()
        .nth(timer)
        .and_then(|l| l.split_once(TIMED_OUT))
        .and_then(|(_, d)| debug_ms(d.split_whitespace().next()?))
        .ok_or("the timer's line names no duration")?;
    if delay <= timeout {
        return Err(format!(
            "the fixture's delay {delay} ms does not outlast the timeout {timeout} ms (KILL_TASK_PROCESSES_TIMEOUT, activity.rs): the destroy comes first"
        ));
    }
    if app.contains(LIFECYCLE[2]) {
        return Err(format!(
            "`{}` before the kill: the destroy came first",
            LIFECYCLE[2]
        ));
    }
    let kill_text = format!("task {sent}{KILLED_LINE}");
    let kill = services
        .lines()
        .position(|l| l.contains(&kill_text))
        .ok_or_else(|| format!("no `{kill_text}`: task {sent} was not killed"))?;
    if kill < timer {
        return Err(format!(
            "the kill of task {sent} came before its timer line"
        ));
    }
    let still = still.ok_or_else(|| format!("no `{KILLED_LINE}` line in the services log"))?;
    let pids = killed_pids(services).unwrap_or_default();
    if pids.is_empty() {
        return Err("the kill line names no pid".to_owned());
    }
    if !still.is_empty() {
        return Err(format!(
            "pids {still:?} still alive {GONE_WAIT:?} after the kill"
        ));
    }
    Ok(format!(
        "task {sent}: the timer ({timeout} ms) ended pids {pids:?} before the delayed onDestroy ({delay} ms); every pid gone"
    ))
}

/// A `Duration` as its `Debug` prints it (`1s`, `1.5s`, `250ms`, `250µs`), in ms.
fn debug_ms(text: &str) -> Option<f64> {
    let (number, per_ms) = if let Some(n) = text.strip_suffix("ms") {
        (n, 1.0)
    } else if let Some(n) = text.strip_suffix("\u{b5}s") {
        (n, 1e-3)
    } else if let Some(n) = text.strip_suffix("ns") {
        (n, 1e-6)
    } else {
        (text.strip_suffix('s')?, 1000.0)
    };
    number.parse::<f64>().ok().map(|v| v * per_ms)
}

/// The pids of [`killed_pids`] still alive [`GONE_WAIT`] after the kill (declared wait `name`); none when they are all gone. The budget only while a pid is left.
fn gone_within(name: &'static str, pids: Vec<i32>) -> (Vec<i32>, Option<Budget>) {
    let alive = |pid: &i32| Path::new(&format!("/proc/{pid}")).exists();
    let held = || !pids.iter().any(alive);
    let budget = match within(&Wait::logs(
        name,
        "a killed pid outlived the kill",
        GONE_WAIT,
        ATTEMPT_GAP,
        &held,
    )) {
        Ok(crate::wait::Seen::Absent(b)) => Some(b),
        _ => None,
    };
    let still: Vec<i32> = pids.iter().copied().filter(alive).collect();
    let budget = budget.filter(|_| !still.is_empty());
    (still, budget)
}

/// The log's length in bytes (all its segments): the offset [`text_after`] and [`wait_line_after`] count from.
fn len_of(path: &Path) -> usize {
    atl_diag::logfiles::read(path).len()
}

/// The log from byte `at` on. A log read mid-line may end inside a multi-byte char: `at` moves back to a char boundary.
fn text_after(path: &Path, at: usize) -> String {
    let text = atl_diag::logfiles::read(path);
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text[at..].to_owned()
}

/// Whether the log holds `needle` after byte `at` within `within`.
fn wait_line_after(path: &Path, at: usize, needle: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while !text_after(path, at).contains(needle) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(ATTEMPT_GAP);
    }
    true
}

/// Every live process under `atld` (its /proc ppid chain reaches it).
pub(crate) fn descendants(atld: u32) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| super::descends_from(pid, atld))
        .collect()
}

/// `--starve-close`: one burner on the gate's last CPU (host-load's `every` picks the same), the gate's tree pinned to it: this process, atld and every process under atld.
/// The sampler, the services and the app then share the starved CPU, as host-load's starved case does (its gate is pinned to one CPU). Drop: the tree back to the gate's CPU set, then the burner ends.
struct Starved {
    atld: u32,
    all: Vec<u32>,
    _burners: crate::host_load::Burners,
}

impl Starved {
    fn start(atld: u32) -> Result<Self, String> {
        let all = atl_host_load::allowed_cpus().ok_or("--starve-close: no CPU set")?;
        let cpu = *all.last().ok_or("--starve-close: an empty CPU set")?;
        let burners =
            crate::host_load::Burners::start(&[cpu], crate::host_load::STARVE_WEIGHT, None)
                .map_err(|e| format!("--starve-close: {e:#}"))?;
        // the guard exists before the pin: a refused pin still unpins the threads done so far and ends the burner
        let starved = Self {
            atld,
            all,
            _burners: burners,
        };
        let pinned = pin_tree(atld, &[cpu])?;
        println!("starve-close: pinned {pinned} threads to cpu {cpu}");
        Ok(starved)
    }
}

impl Drop for Starved {
    fn drop(&mut self) {
        if let Err(e) = pin_tree(self.atld, &self.all) {
            println!("starve-close: unpin failed: {e}");
        }
    }
}

/// Pins every thread of this process, of atld and of every process under atld to `cpus`; a thread created later inherits its creator's set.
/// Returns the threads pinned. A thread that exited meanwhile is skipped; any other refusal is an error (the stage fails, not undecided).
fn pin_tree(atld: u32, cpus: &[u32]) -> Result<usize, String> {
    let mut set = CpuSet::new();
    for &cpu in cpus {
        set.set(cpu as usize);
    }
    let mut pinned = 0;
    // descendants() excludes atld itself (its ancestor walk starts above it)
    for pid in [std::process::id(), atld]
        .into_iter()
        .chain(descendants(atld))
    {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Some(tid) = task
                .file_name()
                .to_str()
                .and_then(|t| t.parse::<i32>().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            match sched_setaffinity(Some(tid), &set) {
                Ok(()) => pinned += 1,
                Err(Errno::SRCH) => {}
                Err(e) => return Err(format!("--starve-close: pin of pid {pid}: {e}")),
            }
        }
    }
    Ok(pinned)
}

/// atld logged that the last app's end ends the run (`--idle-exit 0`).
pub(super) fn ended_with_last_app(atld_log: &str) -> bool {
    atld_log.lines().any(|l| l.trim_end() == RUN_ENDS)
}

/// Sub-gate (c) atld-end: with `expect_end` (atld `--idle-exit 0`) the close's end of the last app ended the run: atld logged it, exited 0 by itself (`ended`), and none of the
/// processes it ran before the close is left. Without it atld logged that the run goes on and was still running for the harness's `stop` (`ended` None): today's rule.
/// Timed: only the survivors' failure keeps the `atld-gone` wait's budget; every other failure is judged.
pub(super) fn atld_end_timed(
    seen: &Mutex<Seen>,
    atld_log: &str,
    ended: Option<std::process::ExitStatus>,
    expect_end: bool,
) -> Timed {
    let mut budget = None;
    let result = atld_end_judged(seen, atld_log, ended, expect_end, &mut budget);
    absence_timed(("atld-end", result), budget)
}

fn atld_end_judged(
    seen: &Mutex<Seen>,
    atld_log: &str,
    ended: Option<std::process::ExitStatus>,
    expect_end: bool,
    budget: &mut Option<Budget>,
) -> Result<String, String> {
    if !expect_end {
        if !atld_log.contains(RUN_GOES_ON) {
            return Err(format!(
                "atld never logged `{RUN_GOES_ON}` after the last app ended"
            ));
        }
        return match ended {
            None => Ok(
                "adaptation off: atld still ran after the last app ended, until stop".to_owned(),
            ),
            Some(s) => Err(format!("adaptation off, yet atld exited by itself: {s}")),
        };
    }
    if !ended_with_last_app(atld_log) {
        return Err(format!("atld never logged `{RUN_ENDS}`"));
    }
    let status = ended.ok_or("atld logged the end but was still running at the window's end")?;
    if !status.success() {
        return Err(format!("atld ended the run with {status}, want status 0"));
    }
    let ran = seen.lock().map(|s| s.ran.clone()).unwrap_or_default();
    if ran.is_empty() {
        return Err("no process under atld was recorded before the close".to_owned());
    }
    let alive = |pid: &u32| Path::new(&format!("/proc/{pid}")).exists();
    let held = || !ran.iter().any(alive);
    if let Ok(crate::wait::Seen::Absent(b)) = within(&Wait::logs(
        "atld-gone",
        "a process atld ran outlived it",
        GONE_WAIT,
        ATTEMPT_GAP,
        &held,
    )) {
        *budget = Some(b);
    }
    let left: Vec<u32> = ran.iter().copied().filter(alive).collect();
    if left.is_empty() {
        *budget = None;
    } else {
        return Err(format!(
            "pids {left:?} atld ran outlived it by {GONE_WAIT:?}"
        ));
    }
    Ok(format!(
        "atld exited 0 after the last app ended; the {} processes it ran are gone",
        ran.len()
    ))
}

/// Sub-gate (c) foreign: the fixture's REMOVE_TASK naming a Task its uid does not own (Main.java FOREIGN_TASK) was refused and counted, its cause naming that Task.
fn foreign_judged(services: &str) -> Result<String, String> {
    services
        .lines()
        .find(|l| l.contains(FOREIGN_REFUSAL) && l.contains(FOREIGN_CAUSE))
        .map(|l| format!("refused and counted: {}", l.trim()))
        .ok_or_else(|| {
            format!("no `{FOREIGN_REFUSAL}` count with `{FOREIGN_CAUSE}` in the services log")
        })
}

/// Sub-gate (b): the fixture's own GET_COMPOSER (its log line) must be refused with SECURITY, the status an app uid gets. Under the break, `ok` is the expected status,
/// so the real refusal fails the sub-gate. A missing line fails it too.
fn refused(app_log: &Path, probe: &Probe) -> Result<String, String> {
    if until(&Wait::log(
        "composer-line",
        "the fixture never logged its GET_COMPOSER",
        ACK_WAIT,
        app_log,
        &|t: &str| t.contains(COMPOSER_LINE),
    ))
    .is_err()
    {
        return Err("the fixture never logged its GET_COMPOSER".to_owned());
    }
    let text = std::fs::read_to_string(app_log).unwrap_or_default();
    let line = text
        .lines()
        .find(|l| l.contains(COMPOSER_LINE))
        .unwrap_or_default();
    let status = word(line, "status").unwrap_or_default();
    let uid = word(line, "uid").unwrap_or_default();
    let (want, what) = if probe.break_caller {
        ("ok", "served")
    } else {
        ("SECURITY", "refused with SECURITY")
    };
    if status != want {
        return Err(format!(
            "uid {uid} got status {status}, want {want}: {line}"
        ));
    }
    Ok(format!("uid {uid} {what}"))
}

/// The capture stage's sub-gates: (a) the picture is the quadrants at the window's `opening` size (timed: an unsettled picture's budget only), (b) the refusal, (c) close / foreign / ended as timed subs
/// (a missing line's budget, see keep_missing / keep_gone), then the liveness the probe's ping showed. `timed`: sub-gate (d) ran (the run goes on after the first close): timed by its close-line absences only.
pub(super) fn checks(
    seen: &Mutex<Seen>,
    opening: (u32, u32),
    liveness: &Result<Liveness, String>,
    timed: bool,
) -> Checks {
    let refusal = seen
        .lock()
        .ok()
        .and_then(|s| s.refusal.clone())
        .unwrap_or_else(|| Err("the probe never sent the refused caller".to_owned()));
    let (close, foreign) = seen
        .lock()
        .ok()
        .map(|s| (s.close.clone(), s.foreign.clone()))
        .unwrap_or_default();
    let (destroy, ended) = seen
        .lock()
        .ok()
        .map(|s| (s.destroy.clone(), s.ended.clone()))
        .unwrap_or_default();
    let never = || Err("the probe never closed the window".to_owned());
    let timeout = seen.lock().ok().and_then(|s| s.timeout.clone());
    let unsettled = seen.lock().ok().and_then(|s| {
        s.unsettled
            .iter()
            .find(|(index, _)| *index == 0)
            .map(|(_, b)| b.clone())
    });
    let subs = vec![
        ("refused", refusal),
        ("destroy", destroy.unwrap_or_else(never)),
    ];
    let mut timed_subs = Vec::new();
    if timed {
        // the timer claim (no budget among TIMEOUT_ABSENCES) stays judged, and a judged (d) is never excused (window.rs judge tail)
        timed_subs.push(absence_timed(
            (
                "timeout",
                timeout.unwrap_or_else(|| Err("the probe never ran the timed close".to_owned())),
            ),
            absence_of(liveness, &TIMEOUT_ABSENCES),
        ));
    }
    Checks {
        subs,
        timed: timed_subs
            .into_iter()
            .chain([
                absence_timed(("capture", judged(seen, 0, opening, false)), unsettled),
                absence_timed(
                    ("close", close.unwrap_or_else(never)),
                    absence_of(liveness, &["removed"]),
                ),
                absence_timed(
                    ("foreign", foreign.unwrap_or_else(never)),
                    absence_of(liveness, &["foreign-cause"]),
                ),
                absence_timed(
                    ("ended", ended.unwrap_or_else(never)),
                    absence_of(liveness, &["killed", "gone"]),
                ),
                ping_timed(
                    liveness,
                    "a ping after the captures was answered",
                    "no pong to the ping after the captures",
                ),
            ])
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Log lines in the forms the composer, the fixture and the services write them (task_reports.rs, Main.java, registry_service.rs, atl-diag `line`).
    const APP: &str = "I AtlWindow: composer GET_COMPOSER status=SECURITY uid=10001\nI atl-composer: task reports: REMOVE_TASK task 1\n";
    const TAKEN: &str = "services: removeTask task 1 of uid 10001\n";
    const REFUSED: &str = "diag: first status:PERMISSION_DENIED ICompositorRegistry.REMOVE_TASK 1 at=1.000 cause=uid 10001 does not own task 2147483647\n";

    /// A close line the services text holds came after its wait gave up: only the budgets of the lines it lacks stay.
    #[test]
    fn a_close_line_read_before_the_judge_keeps_no_budget() {
        use crate::window::tests::absent;
        let mut budgets = vec![absent("removed", None), absent("killed", None)];
        keep_missing(&mut budgets, "services: removeTask task 1 of uid 10001\n");
        let names: Vec<&str> = budgets.iter().map(|b| b.wait.as_str()).collect();
        assert_eq!(names, ["killed"]);
    }

    /// `close` on a starved host: a missing removal line is the absence's consequence (undecided); a quiet host judges it.
    #[test]
    fn a_missing_removal_on_a_starved_host_is_undecided() {
        use crate::starvation::samples::load;
        use crate::window::tests::{absent, ruled};
        let seen = Mutex::new(Seen {
            close: Some(Err("the services never took REMOVE_TASK".to_owned())),
            ..Seen::default()
        });
        let liveness = Ok(Liveness {
            absent: vec![absent("removed", Some(100))],
            ..Liveness::default()
        });
        let close_ruled = |samples: Option<&atl_host_load::Samples>| {
            let close = checks(&seen, (4, 2), &liveness, false)
                .timed
                .into_iter()
                .find(|t| t.sub.0 == "close")
                .expect("close is a timed sub");
            ruled(close, samples)
        };
        assert_eq!(close_ruled(Some(&load(490, 5, 500))), (true, false));
        assert_eq!(close_ruled(Some(&load(10, 5, 10))), (false, true));
    }

    /// `ended` with a timeout kill or no pid fails for its own reason: the survivors' budget goes; a clean kill keeps it.
    #[test]
    fn a_survivor_next_to_a_timeout_kill_keeps_no_budget() {
        use crate::window::tests::absent;
        let killed =
            "services: task 1 removed: killing com.example.atlwindow pids [4242] at=10.250\n";
        let names = |services: &str| {
            let mut budgets = vec![absent("gone", None), absent("killed", None)];
            keep_gone(&mut budgets, services);
            budgets.into_iter().map(|b| b.wait).collect::<Vec<_>>()
        };
        assert_eq!(names(killed), ["gone", "killed"]);
        let timed_out = format!("{killed}services: remove task 1: no destroy within 1s\n");
        assert_eq!(names(&timed_out), ["killed"]);
        assert_eq!(names(&killed.replace("[4242]", "[]")), ["killed"]);
    }

    /// The settle keeps its budget only when captures came and never agreed; a capture that fails at the bound is judged.
    #[test]
    fn only_an_unagreed_settle_keeps_its_budget() {
        use crate::window::tests::absent;
        let shot = Shot {
            size: (4, 2),
            digest: 1,
            rgba: Vec::new(),
        };
        let late = || Ok(crate::wait::Seen::Absent(absent("capture-settle", None)));
        let (picture, budget) = settle_outcome(late(), None, Some(shot), String::new());
        assert!(picture.is_err() && budget.is_some());
        let (picture, budget) =
            settle_outcome(late(), None, None, "no picture: refused".to_owned());
        assert_eq!(
            picture.map(|s| s.digest),
            Err("no picture: refused".to_owned())
        );
        assert!(budget.is_none());
    }

    /// `capture` on a starved host: an unsettled picture is undecided, a wrong picture (no settle budget) judged.
    #[test]
    fn an_unsettled_picture_on_a_starved_host_is_undecided() {
        use crate::starvation::samples::load;
        use crate::window::tests::{absent, ruled};
        let capture_ruled = |seen: Seen| {
            let seen = Mutex::new(seen);
            let liveness = Ok(Liveness::default());
            let capture = checks(&seen, (4, 2), &liveness, false)
                .timed
                .into_iter()
                .find(|t| t.sub.0 == "capture")
                .expect("capture is a timed sub");
            ruled(capture, Some(&load(490, 5, 500)))
        };
        let unsettled = Seen {
            pictures: vec![Err("no two captures agreed".to_owned())],
            unsettled: vec![(0, absent("capture-settle", Some(100)))],
            ..Seen::default()
        };
        assert_eq!(capture_ruled(unsettled), (true, false));
        let wrong = Seen {
            pictures: vec![Ok(Shot {
                size: (2, 2),
                digest: 1,
                rgba: Vec::new(),
            })],
            ..Seen::default()
        };
        assert_eq!(capture_ruled(wrong), (false, true));
    }

    /// (d) on a starved host: a missing second REMOVE_TASK is undecided; the timer's own line is the sub-gate's subject, so its absence (no budget kept) leaves (d) judged.
    #[test]
    fn only_a_close_line_absence_excuses_the_timed_close() {
        use crate::starvation::samples::load;
        use crate::window::tests::{absent, ruled};
        let seen = Mutex::new(Seen {
            timeout: Some(Err(
                "the second close: the composer sent no REMOVE_TASK".to_owned()
            )),
            ..Seen::default()
        });
        let timeout_ruled = |wait: &str| {
            let liveness = Ok(Liveness {
                absent: vec![absent(wait, Some(100))],
                ..Liveness::default()
            });
            let timeout = checks(&seen, (4, 2), &liveness, true)
                .timed
                .into_iter()
                .find(|t| t.sub.0 == "timeout")
                .expect("timeout is a timed sub");
            ruled(timeout, Some(&load(490, 5, 500)))
        };
        assert_eq!(timeout_ruled("close-sent"), (true, false));
        assert_eq!(timeout_ruled("armed"), (true, false));
        assert_eq!(timeout_ruled("timer"), (false, true));
        assert_eq!(timeout_ruled("timer-kill"), (false, true));
    }

    /// atld-end: a survivor keeps the `atld-gone` budget; the missing end line is judged. This test process is the survivor (alive for the whole GONE_WAIT).
    #[test]
    fn only_a_survivor_of_atld_keeps_its_budget() {
        use std::os::unix::process::ExitStatusExt as _;
        let exit = Some(std::process::ExitStatus::from_raw(0));
        let alive = Mutex::new(Seen {
            ran: vec![std::process::id()],
            ..Seen::default()
        });
        let ends = "atld: nothing in use: the run ends (--idle-exit 0)\n";
        let survived = atld_end_timed(&alive, ends, exit, true);
        assert!(survived.sub.1.is_err() && survived.cpu.is_some());
        let unlogged = atld_end_timed(&alive, "", exit, true);
        assert!(unlogged.sub.1.is_err() && unlogged.cpu.is_none());
    }

    /// The close passes on the same Task and uid; another Task or another uid fails it.
    #[test]
    fn close_needs_the_sent_task_from_the_fixture_uid() {
        assert!(close_judged(APP, TAKEN).is_ok());
        assert!(close_judged(APP, &TAKEN.replace("task 1 ", "task 2 ")).is_err());
        assert!(close_judged(APP, &TAKEN.replace("uid 10001", "uid 10002")).is_err());
        assert!(
            close_judged(
                "I AtlWindow: composer GET_COMPOSER status=SECURITY uid=10001\n",
                TAKEN
            )
            .is_err()
        );
    }

    /// The foreign row needs the refusal count with the foreign Task's cause; an accepted removal is not one.
    #[test]
    fn foreign_needs_the_refusal_of_the_foreign_task() {
        assert!(foreign_judged(REFUSED).is_ok());
        assert!(foreign_judged(TAKEN).is_err());
        assert!(foreign_judged(&REFUSED.replace("2147483647", "1")).is_err());
    }

    /// The lifecycle must follow REMOVE_TASK in pause, stop, destroy order; a missing or reordered step fails, as does a lifecycle logged only before the close.
    #[test]
    fn destroy_needs_pause_stop_destroy_after_the_close() {
        let ordered = format!(
            "{APP}I AtlWindow: onPause reached\nI AtlWindow: onStop reached\nI AtlWindow: onDestroy reached\n"
        );
        assert!(destroy_judged(&ordered).is_ok());
        assert!(destroy_judged(&ordered.replace("I AtlWindow: onStop reached\n", "")).is_err());
        let swapped = format!(
            "{APP}I AtlWindow: onPause reached\nI AtlWindow: onDestroy reached\nI AtlWindow: onStop reached\n"
        );
        assert!(destroy_judged(&swapped).is_err());
        let before = "I AtlWindow: onPause reached\nI AtlWindow: onStop reached\nI AtlWindow: onDestroy reached\nI atl-composer: task reports: REMOVE_TASK task 1\n";
        assert!(destroy_judged(before).is_err());
    }

    /// The kill line in the form activity.rs writes it; a timeout kill, a survivor, no kill line or no pid fails the row. 250 ms = the two stamps' difference.
    #[test]
    fn ended_needs_a_kill_after_destroy_with_every_pid_gone() {
        let killed = "services: activity remove task 1 wait=true at=10.000\nservices: task 1 removed: killing com.example.atlwindow pids [4242] at=10.250\n";
        assert_eq!(killed_pids(killed), Some(vec![4242]));
        let ok = ended_judged(killed, Some(vec![])).expect("a kill after destroy, its pid gone");
        assert!(ok.contains("250 ms"), "{ok}");
        assert!(ended_judged(killed, Some(vec![4242])).is_err());
        assert!(ended_judged(killed, None).is_err());
        assert!(ended_judged(&killed.replace("[4242]", "[]"), Some(vec![])).is_err());
        let timed = format!("{killed}services: remove task 1: no destroy within 1s\n");
        assert!(ended_judged(&timed, Some(vec![])).is_err());
    }

    /// atld-end both ways, with atld's lines as main.rs `idle_line` writes them. The recorded pid is above pid_max (2^22), so it is gone; an empty record fails.
    #[test]
    fn atld_end_needs_status_0_and_no_survivor_or_the_run_going_on() {
        use std::os::unix::process::ExitStatusExt as _;
        let exit = |code: i32| Some(std::process::ExitStatus::from_raw(code << 8));
        let atld_end_judged = |seen: &Mutex<Seen>, log: &str, ended, expect: bool| {
            atld_end_judged(seen, log, ended, expect, &mut None)
        };
        let gone = Mutex::new(Seen {
            ran: vec![u32::MAX],
            ..Seen::default()
        });
        let ends = "atld: nothing in use: the run ends (--idle-exit 0)\n";
        assert!(atld_end_judged(&gone, ends, exit(0), true).is_ok());
        assert!(atld_end_judged(&gone, ends, exit(1), true).is_err());
        assert!(atld_end_judged(&gone, ends, None, true).is_err());
        assert!(atld_end_judged(&gone, "", exit(0), true).is_err());
        assert!(atld_end_judged(&Mutex::new(Seen::default()), ends, exit(0), true).is_err());
        let goes_on = "atld: nothing in use: the run goes on (--idle-exit never)\n";
        assert!(atld_end_judged(&gone, goes_on, None, false).is_ok());
        assert!(atld_end_judged(&gone, goes_on, exit(0), false).is_err());
        // the break: atld ran with the adaptation off while the check expects the end
        assert!(atld_end_judged(&gone, goes_on, None, true).is_err());
        assert!(ended_with_last_app(ends) && !ended_with_last_app(goes_on));
    }

    /// The timed close passes when the timer ended the new Task's process before its delayed destroy, the kill after the timer, every pid gone. A destroy first, a delay that does not
    /// outlast the timer, a kill before the timer, no kill, a pid alive, no delay or no timer line each fail. The 5000 ms delay is the fixture's; `1s` / `2500ms` are the product's printed timeouts.
    #[test]
    fn timeout_needs_the_timer_before_the_delayed_destroy() {
        let app = "I atl-composer: task reports: REMOVE_TASK task 2\nI AtlWindow: onPause reached\nI AtlWindow: onStop reached\nI AtlWindow: onDestroy delayed ms=5000\n";
        let timer = "services: remove task 2: no destroy within 1s\n";
        let kill =
            "services: task 2 removed: killing com.example.atlwindow pids [4242] at=12.000\n";
        let services = format!("{timer}{kill}");
        assert!(timeout_judged(app, &services, Some(vec![])).is_ok());
        // the product's stamped line: `at=` follows the duration, which is still read
        let stamped = "services: remove task 2: no destroy within 1s at=12.000\n";
        assert!(timeout_judged(app, &format!("{stamped}{kill}"), Some(vec![])).is_ok());
        assert!(timeout_judged(app, &services, Some(vec![4242])).is_err());
        assert!(timeout_judged(app, &services, None).is_err());
        assert!(timeout_judged(app, &format!("{kill}{timer}"), Some(vec![])).is_err());
        assert!(timeout_judged(app, kill, Some(vec![])).is_err());
        assert!(
            timeout_judged(
                app,
                &services.replace("task 2 removed", "task 3 removed"),
                Some(vec![])
            )
            .is_err()
        );
        assert!(
            timeout_judged(
                app,
                &services.replace("remove task 2:", "remove task 3:"),
                Some(vec![])
            )
            .is_err()
        );
        assert!(
            timeout_judged(&app.replace("ms=5000", "ms=1000"), &services, Some(vec![])).is_err()
        );
        assert!(
            timeout_judged(
                &app.replace("ms=5000", "ms=3000"),
                &services.replace("within 1s", "within 2500ms"),
                Some(vec![])
            )
            .is_ok()
        );
        let destroyed = format!("{app}I AtlWindow: onDestroy reached\n");
        assert!(timeout_judged(&destroyed, &services, Some(vec![])).is_err());
        assert!(
            timeout_judged(
                &app.replace("onDestroy delayed ms=5000\n", ""),
                &services,
                Some(vec![])
            )
            .is_err()
        );
    }

    /// `debug_ms` reads a `Duration`'s `Debug` text; the expected values are the durations' own (from_millis, from_micros), not the parser's.
    #[test]
    fn debug_ms_reads_the_duration_debug_text() {
        let ms = |d: Duration| debug_ms(&format!("{d:?}"));
        assert_eq!(ms(Duration::from_secs(1)), Some(1000.0));
        assert_eq!(ms(Duration::from_millis(1500)), Some(1500.0));
        assert_eq!(ms(Duration::from_millis(250)), Some(250.0));
        assert_eq!(ms(Duration::from_micros(250)), Some(0.25));
        assert_eq!(debug_ms("soon"), None);
    }
}
