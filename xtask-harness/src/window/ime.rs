// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `ime` (IME plan step 5): the widgets fixture in UI mode on the gate's labwc, a fake desktop input method (nested_wayland `Ime`) on its seat. The probe taps the EditText; once the focus's second
//! window has closed, Main's EditText holds the focus and the in-app input method (atl-ime) has started input for it, so the desktop input method is activated. The fake IME then sends a
//! preedit, a commit and a delete-surrounding; the fixture logs each edit (`text input=<text> composing=<start>,<end>`, its TextWatcher).
//! Sub-gates: activate (the IME was activated), preedit (the text holds the preedit as a composing span), commit (the commit replaced it, no composing span left), surrounding (after the commit the IME
//! holds the editor's text with the cursor at its end, in text-input v3 bytes: GTK reads it inside the commit's `done`, from the display thread's copy of the editor's text), delete (the last char of
//! the commit is gone: GTK turns the IME's byte count into chars against that surrounding), insets (the fixture hides the input method at that delete: `isVisible(ime())` was true before the hide and is false after it, the bottom inset 0 both times), copy (the editor's getSurroundingText answers confirm that copy, one per edit batch, none diverges; the
//! probe waits for each batch's answer before its next edit). `--break-ime-copy` keeps the copy's text through the edits: the copy sub-gate must fail.
//! `--break-ime-commit` leaves the commit_string out: the commit sub-gate must fail. `--break-ime-delete` sends the delete's byte count as after_length (after the cursor, where nothing is): the delete
//! sub-gate must fail.
//! Then death: the probe SIGKILLs the app mid-session; the services must count one client death and drop the uid's entry (IMMS-lite's death link). `--break-ime-death` runs the services without
//! the link (`--no-ime-death-link`): the death sub-gate must fail. Then relaunch: the probe starts the fixture again through atld's control `start` (startActivity with no caller app,
//! a process started anew); the relaunch sub-gate wants a fresh addClient and bind after the death. Untapped that bind is AOSP's: in touch mode no view takes default focus, the decor is served with no
//! connection, and IMMS binds for its EditorInfo all the same (config_preventImeStartupUnlessTextEditor false). Then the probe taps the relaunched EditText: the refocus sub-gate wants that untapped focus
//! gain (decor attached, touch mode, no focused view, a start without a connection), then the tap's focus and a start with the editor's connection.
//! The run ends once this probe is done (window.rs `watch_end`), and the composer sub-checks judge the first process's part of the shared app log ([`first_process`]): the relaunched one
//! is stopped wherever its start has got to.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::nested_wayland::{Arg, Ime, im_op};
use crate::starvation::Budget;
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy};

use super::{
    ACK_WAIT, CONTENT_ORIGIN_LINE, Checks, Liveness, Sub, absence_of, absence_timed,
    await_presented, content_origin, seen_at,
    widgets::{self},
};
use crate::wait::{Miss, Wait, record, until, within};

/// The fixture's EditText text before the IME (Main.java setText).
const INITIAL: &str = "typed from code";
const PREEDIT: &str = "かな";
const COMMIT: &str = "仮名";
/// The fixture's edit line.
const TEXT_LINE: &str = "AtlWindow: text input=";
/// The app log's input-method lines (atl-ime), which a red dump prints beside the fixture's edits ([`TEXT_LINE`]).
const IME_LINE_MARK: &str = "atl-ime:";
/// The fixture's line on a window focus change (Main.java logFocusState), and on the EditText's focus.
const FOCUS_STATE_LINE: &str = "AtlWindow: focus-state ";
const INPUT_FOCUS_LINE: &str = "AtlWindow: focus input=";
/// The focus lines a red dump prints too: which window and view had focus, and when the composer told it.
const FOCUS_LINE_MARKS: [&str; 4] = [
    FOCUS_STATE_LINE,
    INPUT_FOCUS_LINE,
    "AtlWindow: window second",
    "input: focus ",
];
/// atl-ime's lines for a start of the decor (no connection) and of an editor.
const START_NO_CONNECTION: &str = "atl-ime: start without a connection";
const START_EDITOR: &str = "atl-ime: start input_type=";
/// The fixture's line on each change of `WindowInsets.isVisible(ime())`, and before it hides the input method (Main.java).
const IME_VISIBLE_LINE: &str = "AtlWindow: ime visible=";
const IME_HIDE_LINE: &str = "AtlWindow: ime hide";
/// Most such lines a red dump prints, the newest when the log holds more. A break run stopped at the commit logged 17 (2026-11-23, `--break-ime-commit`); the cap bounds a runaway log (a line per frame), not a normal one.
const IME_DUMP_LINES: usize = 400;
/// How long the desktop input method may take to activate after the focus, and each edit to reach the fixture.
const IME_WAIT: Duration = Duration::from_secs(10);
/// The poll of an edit or activation wait: the desktop input method is pumped after each miss.
const IME_POLL: Duration = Duration::from_millis(20);
/// The input's layout line, from the fixture's first layout (`onFirstLayout`), written by another writer than the origin line, so either order happens: window-ime run 2 ms after the origin, run-apk run 46 ms before it (2026-11-23 retained logs). Bound as widgets' `LINE_WAIT` (5 s), a fixture line after its trigger, against first paints of 1.3-1.5 s on the same host.
const LAYOUT_WAIT: Duration = Duration::from_secs(5);
/// The EditText's layout line, as `widget` reads it.
const LAYOUT_INPUT_LINE: &str = "AtlWindow: layout input ";
/// How long the first process's composer may take, before the kill, to log what the post-draw and release sub-checks judge (a paint that released a retired shown buffer). Paints took up to
/// ~1.3 s with the GPU held by another job (2026-11-20, against 3-9 ms idle); the bound only runs out when that paint never comes (`--break-ignore-hold`), and the check then judges what was logged.
const SETTLE_WAIT: Duration = Duration::from_secs(30);
/// How long the services may take to tell the SIGKILL as the client's binder death. Generous: it bounds only a lost death (`--break-ime-death`); a death told after the relaunch's addClient is
/// dropped by the pid check and would read as a lost one.
const DEATH_WAIT: Duration = Duration::from_secs(30);
/// How long the relaunch may take to bind again: a cold start, bounded as the first one ([`super::LIMIT`]). Under 5-9 builders addClient alone came 8 s after `start` (2026-11-21).
const RELAUNCH_WAIT: Duration = super::LIMIT;

/// The services' client-death counter (atl_diag::answered: `diag: first|count answered <interface>.<name> <n> at=...`) and removal line (input_method.rs State::client_died).
const DEATH_COUNTER: &str = "answered IInputMethodManager.client died";
const DEATH_LINE: &str = "services: input_method client uid=";
const NONE_LEFT: &str = "entry removed, 0 clients left";
/// atl_diag's exit summary line prefix (`diag: total <outcome> <api> <n> first=<stamp>`).
const DIAG_TOTAL: &str = "diag: total ";
/// The relaunched process's client: the second addClient, then the second onBindMethod (atl-diag power-of-two lines).
const READDED_LINE: &str = "answered IInputMethodManager.addClient 2 ";
const REBOUND_LINE: &str = "sent IInputMethodManager.IInputMethodClient.onBindMethod 2 ";

/// The surrounding text (text, cursor byte, anchor byte) the fake IME held after the commit: the probe thread's, for `checks` (Liveness is shared by every stage).
static SURROUNDING: Mutex<Option<(String, u32, u32)>> = Mutex::new(None);
/// The app log's length once the first process was dead (its death told, or the wait over), before the relaunch: its lines end there. The probe thread's, for [`first_process`].
static FIRST_END: Mutex<Option<usize>> = Mutex::new(None);
/// The fake IME's journal of the last [`drive`] (its events, ms since the probe started), for [`red_dump`].
static JOURNAL: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The first process's part of the app log: the relaunched process writes the same log, and the run stops it wherever its start has got to, so the composer sub-checks (post-draw, release,
/// dmabuf) judge the process the stage drove. The whole log when the probe never got to the kill.
pub fn first_process(app: &str) -> &str {
    first_part(app, *FIRST_END.lock().unwrap_or_else(|e| e.into_inner()))
}

/// `app` up to its last whole line inside `end` bytes; all of it for `None`.
fn first_part(app: &str, end: Option<usize>) -> &str {
    match end {
        Some(end) => app.as_bytes()[..end.min(app.len())]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or("", |at| &app[..=at]),
        None => app,
    }
}

/// The app log after [`first_part`]: the relaunched process's. Empty for `None`.
fn relaunched_part(app: &str, end: Option<usize>) -> &str {
    &app[first_part(app, end).len()..]
}

/// [`relaunched_part`] at the recorded end; empty when the probe never got to the kill.
fn relaunched(app: &str) -> &str {
    relaunched_part(app, *FIRST_END.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The composer has logged what the post-draw and release sub-checks judge: a post-draw received, and a shown buffer retired for a paint whose release went out with its read fence (or a fence
/// that rode no release: red, and final). Read on the counters line, which the composer logs at most once a second after the work.
fn composer_settled(app: &str) -> bool {
    let Some(line) = crate::composer::last_counters(app) else {
        return false;
    };
    let n = |k: &str| crate::composer::field(line, k).unwrap_or(0);
    n("post_draw_received") > 0
        && n("releases_held") > 0
        && (n("releases_fenced") > 0 || n("releases_fenced_unmatched") > 0)
}

/// A settle, not a judged wait: the composer's counters are read after it, whatever it saw.
fn wait_settled(app_log: &Path) {
    let start = Instant::now();
    while start.elapsed() < SETTLE_WAIT
        && !composer_settled(&std::fs::read_to_string(app_log).unwrap_or_default())
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    record("composer-settled", start.elapsed(), SETTLE_WAIT, None);
}

/// The deliberate breaks.
#[derive(Clone, Copy, Default)]
pub struct Breaks {
    pub commit: bool,
    pub delete: bool,
}

/// Pumps until the IME's surrounding text is `text` (it follows the editor asynchronously) or the wait ends; the last one seen is kept for `checks`.
fn wait_surrounding(ime: &mut Ime, text: &str) {
    let start = Instant::now();
    while start.elapsed() < IME_WAIT && ime.surrounding.as_ref().is_none_or(|s| s.0 != text) {
        let _ = ime.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    record("surrounding", start.elapsed(), IME_WAIT, None);
    *SURROUNDING.lock().unwrap_or_else(|e| e.into_inner()) = ime.surrounding.clone();
}

/// The fixture's text after the preedit: the cursor sits at the end of the setText text (TextView.setText puts the selection at the end), so the preedit is appended there.
fn after_preedit() -> String {
    format!("{INITIAL}{PREEDIT}")
}

fn after_commit() -> String {
    format!("{INITIAL}{COMMIT}")
}

/// After deleting one char before the cursor: the commit's last char goes.
fn after_delete() -> String {
    let mut s = after_commit();
    s.pop();
    s
}

fn edits(app: &str) -> Vec<&str> {
    app.lines()
        .filter_map(|l| l.split_once(TEXT_LINE).map(|(_, rest)| rest))
        .collect()
}

/// The edit line whose text is `text`: its composing span.
fn composing_of<'a>(app: &'a str, text: &str) -> Option<&'a str> {
    edits(app)
        .into_iter()
        .filter_map(|e| e.rsplit_once(" composing="))
        .find(|(t, _)| *t == text)
        .map(|(_, c)| c)
}

/// The editor answers the input method adopted against a predicted copy: confirmed or diverged lines (field.rs `surrounding`).
fn answers(app: &str) -> usize {
    app.lines()
        .filter(|l| l.contains(COPY_CONFIRMED) || l.contains(COPY_DIVERGED))
        .count()
}

/// Fail-fast verdict on one edit's text: `Ok` once the fixture logged it with a composing span, else the reason, naming `step`.
fn text_verdict(step: &str, text: &str, app: &str) -> Result<(), String> {
    match composing_of(app, text) {
        Some(_) => Ok(()),
        None => Err(format!(
            "edit `{step}` not confirmed: no `{text}` in the app log within {IME_WAIT:?}; edits: {:?}",
            edits(app)
        )),
    }
}

/// Fail-fast verdict on one edit's answers: `Ok` once `want` adopted answers are logged, else the reason, naming `step`.
fn answers_verdict(step: &str, want: usize, app: &str) -> Result<(), String> {
    let got = answers(app);
    if got >= want {
        return Ok(());
    }
    Err(format!(
        "edit `{step}` not confirmed: {got} of {want} editor answers in the app log within {IME_WAIT:?}"
    ))
}

/// Pumps until `verdict` passes on the app log or [`IME_WAIT`] ends; a miss is late, its reason the last verdict's.
fn confirm(
    app_log: &Path,
    ime: &mut Ime,
    verdict: impl Fn(&str) -> Result<(), String>,
) -> Result<(), Miss> {
    let ime = RefCell::new(ime);
    verdict_wait(
        "edit",
        IME_WAIT,
        &|| verdict(&std::fs::read_to_string(app_log).unwrap_or_default()),
        &|| pump_ime(&ime),
    )
}

/// A declared wait `name` on a verdict: `verdict` passes (Ok) or gives its reason; `pump` runs after each miss, and its error ends the wait as the probe's `Wrong`.
/// A late miss keeps the wait's budget (starvation.rs) and the last verdict's reason.
fn verdict_wait(
    name: &'static str,
    bound: Duration,
    verdict: &dyn Fn() -> Result<(), String>,
    pump: &dyn Fn() -> Result<(), String>,
) -> Result<(), Miss> {
    let last = RefCell::new(String::new());
    let pump_err: RefCell<Option<String>> = RefCell::new(None);
    let held = || match verdict() {
        Ok(()) => true,
        Err(why) => {
            *last.borrow_mut() = why;
            match pump() {
                Ok(()) => false,
                Err(e) => {
                    *pump_err.borrow_mut() = Some(e);
                    true
                }
            }
        }
    };
    let ended = until(&Wait::logs(name, "", bound, IME_POLL, &held));
    if let Some(e) = pump_err.into_inner() {
        return Err(Miss::Wrong(e));
    }
    match ended {
        Ok(_) => Ok(()),
        Err(Miss::Late { name, budget, .. }) => Err(Miss::Late {
            name,
            why: last.into_inner(),
            budget,
        }),
        Err(miss) => Err(miss),
    }
}

/// One pump of the desktop input method, its error as text.
fn pump_ime(ime: &RefCell<&mut Ime>) -> Result<(), String> {
    ime.borrow_mut().pump().map_err(|e| e.to_string())
}

/// The activation's verdict: the desktop input method is active and has sent a `done`, the serial the edits that follow commit with.
fn activation_verdict(active: bool, dones: u32) -> Result<(), String> {
    match (active, dones) {
        (false, _) => Err(NEVER_ACTIVE.to_owned()),
        (true, 0) => Err(NO_DONE.to_owned()),
        (true, _) => Ok(()),
    }
}

/// The activation's reason when the input method never activated: no startInput reached the window's TextInput.
const NEVER_ACTIVE: &str =
    "the desktop input method was never activated (no startInput reached the window's TextInput?)";
/// The activation's reason when the input method is active but has sent no `done`.
const NO_DONE: &str = "the desktop input method activated but sent no done";

/// A declared wait a sub-gate judges by its absence: a miss keeps its budget in `absent` for the starvation rule (starvation.rs); a hit returns its instant.
fn absent_or_seen(wait: &Wait, absent: &mut Vec<Budget>) -> Option<Instant> {
    within(wait).ok().and_then(|seen| seen_at(seen, absent))
}

/// An edit whose text never reaches the fixture stops the probe here: the error names `step`, so a red costs one [`IME_WAIT`], not one per later edit.
fn confirm_text(app_log: &Path, ime: &mut Ime, step: &str, text: &str) -> Result<(), Miss> {
    confirm(app_log, ime, |app| text_verdict(step, text, app))
}

/// As [`confirm_text`], for the editor answers the batch must have. The answer is async (outbox -> the editor's UI thread -> a binder thread -> the display thread), and one that lands after the
/// next edit is stale and dropped by design (field.rs `surrounding`; measured 120-190 ms late at load ~8, under the probe's ~200 ms between edits): the next edit, and the kill, wait for it.
fn confirm_answers(app_log: &Path, ime: &mut Ime, step: &str, want: usize) -> Result<(), Miss> {
    confirm(app_log, ime, |app| answers_verdict(step, want, app))
}

/// Waits up to `within` for the input's layout line; a miss names the layout line.
fn await_layout_input(app_log: &Path, within: Duration) -> Result<(), Miss> {
    until(&Wait::log(
        "layout-input",
        "no layout line for input",
        within,
        app_log,
        &|t: &str| t.contains(LAYOUT_INPUT_LINE),
    ))
    .map(|_| ())
}

/// The probe: tap the EditText, wait for the second window to close and the IME to activate, then preedit, commit, delete.
/// Each edit is confirmed before the next; a missing confirmation returns Err naming the step (fail-fast). The fake IME's journal is kept for [`red_dump`].
pub fn drive(
    proxy: Proxy,
    app_log: &Path,
    mut ime: Ime,
    breaks: Breaks,
    atld: u32,
    services_log: &Path,
    relaunch: (PathBuf, String),
) -> Result<Liveness, Miss> {
    ime.restart_journal();
    let result = steps(
        &proxy,
        app_log,
        &mut ime,
        breaks,
        atld,
        services_log,
        relaunch,
    );
    *JOURNAL.lock().unwrap_or_else(|e| e.into_inner()) = ime.journal().to_vec();
    result
}

fn steps(
    proxy: &Proxy,
    app_log: &Path,
    ime: &mut Ime,
    breaks: Breaks,
    atld: u32,
    services_log: &Path,
    relaunch: (PathBuf, String),
) -> Result<Liveness, Miss> {
    until(&Wait::event(
        "configure-ack",
        "the window never acked a configure",
        ACK_WAIT,
        &proxy.events,
        &|e: &ProxyEvent| matches!(e, ProxyEvent::Acked { .. }),
    ))?;
    // the content origin is logged at the window's first present: the window has shown a frame
    await_presented(app_log)?;
    // the layout line comes from another writer, before or after the origin: wait for it, then read the snapshot holding both
    let waited = Instant::now();
    await_layout_input(app_log, LAYOUT_WAIT)?;
    println!(
        "window: layout input line waited {} ms after the origin",
        waited.elapsed().as_millis()
    );
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    tap_input(proxy, &text)?;
    widgets::wait_line(app_log, "AtlWindow: focus input=true")?;
    widgets::wait_line(app_log, widgets::SECOND_CLOSED)?;
    {
        // a late activation is a timing miss: its budget goes to the starvation rule
        let cell = RefCell::new(&mut *ime);
        verdict_wait(
            "ime-active",
            IME_WAIT,
            &|| {
                let state = cell.borrow();
                activation_verdict(state.active, state.dones)
            },
            &|| pump_ime(&cell),
        )?;
    }
    let byte_len = |s: &str| i32::try_from(s.len()).unwrap_or(i32::MAX);
    ime.settle().map_err(|e| e.to_string())?;
    ime.send(
        im_op::SET_PREEDIT_STRING,
        &[
            Arg::S(PREEDIT),
            Arg::I(byte_len(PREEDIT)),
            Arg::I(byte_len(PREEDIT)),
        ],
    );
    ime.commit().map_err(|e| e.to_string())?;
    confirm_text(app_log, ime, "preedit", &after_preedit())?;
    confirm_answers(app_log, ime, "preedit", 1)?;
    ime.settle().map_err(|e| e.to_string())?;
    if !breaks.commit {
        ime.send(im_op::COMMIT_STRING, &[Arg::S(COMMIT)]);
    }
    ime.send(
        im_op::SET_PREEDIT_STRING,
        &[Arg::S(""), Arg::I(0), Arg::I(0)],
    );
    ime.commit().map_err(|e| e.to_string())?;
    confirm_text(app_log, ime, "commit", &after_commit())?;
    wait_surrounding(ime, &after_commit());
    confirm_answers(app_log, ime, "commit", 2)?;
    ime.settle().map_err(|e| e.to_string())?;
    // one char before the cursor, in bytes (text-input v3 counts bytes): the commit's last char
    let last = u32::try_from(COMMIT.chars().last().map_or(0, char::len_utf8)).unwrap_or(0);
    let (before, after) = if breaks.delete { (0, last) } else { (last, 0) };
    ime.send(
        im_op::DELETE_SURROUNDING_TEXT,
        &[Arg::U(before), Arg::U(after)],
    );
    ime.commit().map_err(|e| e.to_string())?;
    confirm_text(app_log, ime, "delete", &after_delete())?;
    confirm_answers(app_log, ime, "delete", EDIT_BATCHES)?;
    let mut absent = Vec::new();
    // not a probe stop: judged by the insets sub-gate, with its absence's budget
    absent_or_seen(
        &Wait::log(
            "ime-hidden",
            "the app never saw the input method hidden after its hide",
            IME_WAIT,
            app_log,
            &|t: &str| insets_check(t).is_ok(),
        ),
        &mut absent,
    );
    // the composer sub-checks judge this process's last counters: let its paints catch up first
    wait_settled(app_log);
    // mid-session, input bound: SIGKILL the app (no Java-side teardown, so only the binder death can tell the services), then give the death notification time to arrive
    let apps = super::app_pids(atld);
    if apps.is_empty() {
        return Err(Miss::Wrong("no app process to kill".to_owned()));
    }
    for pid in &apps {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    // not a probe stop: a missing death is judged by the death sub-gate (services log), with its absence's budget
    absent_or_seen(
        &Wait::log(
            "death",
            "the services never counted the death",
            DEATH_WAIT,
            services_log,
            &|t: &str| t.contains(DEATH_LINE),
        ),
        &mut absent,
    );
    *FIRST_END.lock().unwrap_or_else(|e| e.into_inner()) = std::fs::metadata(app_log)
        .ok()
        .and_then(|m| usize::try_from(m.len()).ok());
    // then the relaunch, as a launcher tap: startActivity with no caller app (atld `start` -> atl-am), whose process is started anew; its window's focus binds again (fresh addClient)
    let (root, component) = relaunch;
    let reply = crate::atld_run::control_at(&root, &format!("start {component}"))
        .map_err(|e| format!("relaunch: {e:#}"))?;
    if !reply.starts_with("ok") {
        return Err(Miss::Wrong(format!("relaunch refused: {reply}")));
    }
    // not a probe stop: a missing rebind is judged by the relaunch sub-gate (services log), with its absence's budget
    let has_rebind = |t: &str| t.contains(REBOUND_LINE);
    let rebound = Wait::log(
        "rebound",
        "the services never bound the relaunch",
        RELAUNCH_WAIT,
        services_log,
        &has_rebind,
    );
    if absent_or_seen(&rebound, &mut absent).is_some() {
        tap_relaunched(proxy, app_log, &mut absent)?;
    }
    Ok(Liveness {
        answered: true,
        silent: true,
        resumed_ms: None,
        configured: Vec::new(),
        idle: None,
        minimized: false,
        web_processes: None,
        renderer: None,
        web_nice: Vec::new(),
        absent,
    })
}

/// Taps the EditText's centre, its window's origin and layout read from `app`.
fn tap_input(proxy: &Proxy, app: &str) -> Result<(), Miss> {
    let (ox, oy) = content_origin(app)?;
    let r = widgets::widget(app, "input")?;
    let (x, y) = (
        (r.left + r.width / 2) as f64 + f64::from(ox),
        (r.top + r.height / 2) as f64 + f64::from(oy),
    );
    widgets::inject(
        proxy,
        vec![
            PointerAction::Enter { x, y },
            widgets::press(true),
            widgets::press(false),
        ],
    )?;
    Ok(())
}

/// Taps the relaunched EditText once its window is shown and its untapped start is logged. What came of either is the refocus sub-gate's to judge (its absence's budget goes to `absent`); only a tap that could not be made stops the probe.
fn tap_relaunched(proxy: &Proxy, app_log: &Path, absent: &mut Vec<Budget>) -> Result<(), Miss> {
    until(&Wait::log(
        "relaunched-shown",
        "the relaunched window never presented and laid out",
        ACK_WAIT,
        app_log,
        &|t: &str| {
            let t = relaunched(t);
            t.contains(CONTENT_ORIGIN_LINE)
                && t.contains(LAYOUT_INPUT_LINE)
                && t.contains(START_NO_CONNECTION)
        },
    ))?;
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    tap_input(proxy, relaunched(&text))?;
    let has_focus = |t: &str| {
        let t = relaunched(t);
        t.contains(widgets::SECOND_CLOSED) && t.contains(START_EDITOR)
    };
    let refocus = Wait::log(
        "refocus",
        "the tap on the relaunched EditText started no input",
        IME_WAIT,
        app_log,
        &has_focus,
    );
    absent_or_seen(&refocus, absent);
    Ok(())
}

/// The absence sub-gates, each with the declared wait whose absence it judges (its budget: [`absent_or_seen`]).
const ABSENT_SUBS: [(&str, &str); 4] = [
    ("insets", "ime-hidden"),
    ("death", "death"),
    ("relaunch", "rebound"),
    ("refocus", "refocus"),
];

/// The stage's sub-gates over the fixture log: `subs` judged as they are, `timed` the absence sub-gates ([`ABSENT_SUBS`]) with their budget.
/// `activate` takes the probe's error when it stopped before its edits (the desktop input method never activated, or a setup step failed); a fail-fast edit stop goes to that edit's sub-gate ([`route_stop`]). `app_uid` is the fixture's (Runtime::first_app_uid).
pub fn checks(app: &str, services: &str, probe: &Result<Liveness, String>, app_uid: u32) -> Checks {
    let activated = "the desktop input method was activated for the focused EditText";
    let activate = match probe {
        // the probe reached an edit only once the input method was active: the stop is that edit's
        Err(err) if stopped_edit(err).is_some() => Ok(activated.to_owned()),
        _ => probe
            .as_ref()
            .map(|_| activated.to_owned())
            .map_err(Clone::clone),
    };
    let edit =
        |text: String, want: &dyn Fn(&str) -> bool, what: &str| match composing_of(app, &text) {
            Some(c) if want(c) => Ok(format!("text `{text}` composing={c}")),
            Some(c) => Err(format!("text `{text}` but composing={c} ({what})")),
            None => Err(format!("no edit to `{text}`; edits: {:?}", edits(app))),
        };
    // the preedit is the composing span: from the end of the initial text, in UTF-16 units (Android Spanned indices), to the end
    let start = INITIAL.encode_utf16().count();
    let end = start + PREEDIT.encode_utf16().count();
    let preedit_span = format!("{start},{end}");
    let mut subs = vec![
        ("activate", activate),
        (
            "preedit",
            edit(
                after_preedit(),
                &|c| c == preedit_span,
                "the preedit's span",
            ),
        ),
        (
            "commit",
            edit(
                after_commit(),
                &|c| c == "-1,-1",
                "no composing span after a commit",
            ),
        ),
        ("surrounding", surrounding_check()),
        (
            "delete",
            edit(after_delete(), &|c| c == "-1,-1", "no composing span"),
        ),
        ("insets", insets_check(first_process(app))),
        ("death", death_verdict(probe_killed(), services, app_uid)),
        ("relaunch", relaunch_check(services)),
        ("refocus", refocus_check(relaunched(app))),
        // the relaunch reports too; judge the process the stage drove, as the composer sub-checks do
        ("outbox", outbox_check(first_process(app))),
        ("copy", copy_check(first_process(app))),
    ];
    if let Err(err) = probe {
        route_stop(&mut subs, err);
    }
    let mut plain = Vec::new();
    let mut timed = Vec::new();
    for sub in subs {
        match ABSENT_SUBS.iter().find(|(name, _)| *name == sub.0) {
            Some(&(_, wait)) => timed.push(absence_timed(sub, absence_of(probe, &[wait]))),
            None => plain.push(sub),
        }
    }
    Checks { subs: plain, timed }
}

/// The edit step a fail-fast stop named: the probe's error is `edit `<step>` not confirmed: ...` (text_verdict, answers_verdict).
fn stopped_edit(err: &str) -> Option<&str> {
    let (step, rest) = err.strip_prefix("edit `")?.split_once('`')?;
    rest.starts_with(" not confirmed").then_some(step)
}

/// The sub-gate a fail-fast stop names: its edit ([`stopped_edit`]), or `activate` when the activation never came. Routed alike: the sub-gates after it need the input method.
fn stopped_step(err: &str) -> Option<&str> {
    if err == NEVER_ACTIVE || err == NO_DONE {
        return Some("activate");
    }
    stopped_edit(err)
}

/// A fail-fast stop: the sub-gate of the edit (or `activate`) it names carries the error, and so does every sub-gate after it (they need the steps the probe did not reach); `settle` prints the first as FAIL and the rest `not reached`. Earlier sub-gates keep their own results.
fn route_stop(subs: &mut [Sub], err: &str) {
    let Some(step) = stopped_step(err) else {
        return;
    };
    let Some(at) = subs.iter().position(|s| s.0 == step) else {
        return;
    };
    for sub in subs.iter_mut().skip(at) {
        sub.1 = Err(err.to_owned());
    }
}

/// The input method's lines when an editor answer meets a copy holding its own edits (atl-ime field.rs `surrounding`).
const COPY_CONFIRMED: &str = "atl-ime: editor text confirmed n=";
const COPY_DIVERGED: &str = "atl-ime: editor text diverged n=";

/// The probe's edit batches, each one TextInput `done` the editor reports with an updateSelection: the preedit; the commit + empty preedit; the delete + empty preedit + preedit end.
const EDIT_BATCHES: usize = 3;

/// The display thread answers GTK from its copy of the editor's text, which applies each edit before the editor does (atl-ime editor_text.rs): the editor's later answers must agree with it.
/// Want one confirmed per edit batch ([`EDIT_BATCHES`]: the first fresh answer after a batch is compared, later ones find the copy already the editor's; the probe waits for each before its next
/// edit) and 0 diverged.
fn copy_check(app: &str) -> Result<String, String> {
    let count = |marker: &str| app.lines().filter(|l| l.contains(marker)).count();
    match (count(COPY_CONFIRMED), count(COPY_DIVERGED)) {
        (EDIT_BATCHES, 0) => Ok(format!(
            "{EDIT_BATCHES} editor answers confirmed the copy (one per edit batch), 0 diverged"
        )),
        (c, d) => Err(format!(
            "{c} editor answers confirmed the copy, {d} diverged (want {EDIT_BATCHES} confirmed, one per edit batch, 0 diverged)"
        )),
    }
}

/// The composer's line for each Task report it sent, then `<code> thread=<name>` (atl-composer task_reports.rs `send`).
const SENT_LINE: &str = "task reports: sent ";
/// The composer's outbox thread (atl-composer outbox.rs `THREAD`).
const OUTBOX_THREAD: &str = "atl-outbox";

/// The input method's line for each call it sent on the editor's connection, then `<call> thread=<name>` (atl-ime field.rs `send`).
const IME_SENT_LINE: &str = "atl-ime: sent ";

/// Display-thread plan rule B1: binder sends the window's thread starts run on the outbox, so every Task report line and every input method send names the outbox thread: want >= 1 of each
/// (the window's first display and size; the stage's preedit, commit and delete) and 0 on any other thread.
fn outbox_check(app: &str) -> Result<String, String> {
    let reports = on_outbox(app, SENT_LINE, "task reports")?;
    let ime = on_outbox(app, IME_SENT_LINE, "input method sends")?;
    Ok(format!("{reports}; {ime}"))
}

/// The `<marker>... thread=<name>` lines of `app`: >= 1, all on the outbox.
fn on_outbox(app: &str, marker: &str, what: &str) -> Result<String, String> {
    let threads: Vec<&str> = app
        .lines()
        .filter_map(|l| l.split_once(marker).map(|(_, rest)| rest))
        .map(|rest| rest.rsplit_once(" thread=").map_or("", |(_, t)| t.trim()))
        .collect();
    let elsewhere: Vec<&str> = threads
        .iter()
        .copied()
        .filter(|t| *t != OUTBOX_THREAD)
        .collect();
    match (threads.len(), elsewhere.is_empty()) {
        (0, _) => Err(format!("no `{}` line", marker.trim())),
        (n, true) => Ok(format!("{n} {what}, all on {OUTBOX_THREAD}")),
        (n, false) => Err(format!(
            "{} of {n} {what} off {OUTBOX_THREAD}: {elsewhere:?}",
            elsewhere.len()
        )),
    }
}

/// What the app saw of the input method (`WindowInsets.isVisible(ime())`): visible up to its hide, hidden after it, the bottom inset 0 both times (the desktop input method covers nothing).
fn insets_check(app: &str) -> Result<String, String> {
    let (before, after) = app
        .split_once(IME_HIDE_LINE)
        .ok_or_else(|| format!("the fixture logged no `{IME_HIDE_LINE}`"))?;
    let last = |part: &str| {
        part.lines()
            .filter_map(|l| l.split_once(IME_VISIBLE_LINE).map(|(_, rest)| rest.trim()))
            .next_back()
            .map(str::to_owned)
    };
    let (shown, hidden) = (last(before), last(after));
    if shown.as_deref() == Some("true bottom=0") && hidden.as_deref() == Some("false bottom=0") {
        return Ok("visible while shown, hidden after the hide, bottom inset 0".to_owned());
    }
    Err(format!(
        "want `{IME_VISIBLE_LINE}true bottom=0` before the hide and `{IME_VISIBLE_LINE}false bottom=0` after it; got {shown:?}, {hidden:?}"
    ))
}

/// After the death line: the relaunched process added a fresh client (addClient 2) and was bound again (onBindMethod 2), in that order.
fn relaunch_check(services: &str) -> Result<String, String> {
    let at = |needle: &str| services.find(needle);
    match (at(DEATH_LINE), at(READDED_LINE), at(REBOUND_LINE)) {
        (Some(d), Some(a), Some(b)) if d < a && a < b => {
            Ok("after the death: a fresh addClient, then a fresh bind (onBindMethod 2)".to_owned())
        }
        (d, a, b) => Err(format!(
            "want the death line, then `{READDED_LINE}`, then `{REBOUND_LINE}`; offsets {d:?}, {a:?}, {b:?}"
        )),
    }
}

/// The relaunched process's focus: its window gained focus with the decor attached, in touch mode (the first process's tap set the display's) and with no focused view, and that start had no connection; the tap then focused the EditText, whose start has one.
/// `attached=false` = the composer told the focus before the window's first relayout, and the gain started no input.
fn refocus_check(app: &str) -> Result<String, String> {
    const GAIN: &str = "main=true attached=true touch=true view=none";
    let gain = app
        .lines()
        .filter_map(|l| l.split_once(FOCUS_STATE_LINE).map(|(_, rest)| rest.trim()))
        .find(|rest| rest.starts_with("main=true"));
    if gain != Some(GAIN) {
        return Err(format!(
            "the relaunched window's focus gain: {gain:?}, want `{GAIN}`"
        ));
    }
    let focused = format!("{INPUT_FOCUS_LINE}true");
    match [START_NO_CONNECTION, focused.as_str(), START_EDITOR]
        .into_iter()
        .find(|want| !app.contains(want))
    {
        None => Ok(format!(
            "untapped `{GAIN}` and a start without a connection; tapped: the EditText's focus and start"
        )),
        Some(missing) => Err(format!("the relaunched process logged no `{missing}`")),
    }
}

/// After the kill, before the relaunch's client is added: the services counted exactly one client death, and its line names the app's uid with its entry removed and no client left
/// (the fixture is the only app). Lines after the relaunch are not this death: the run's stop kills the relaunched app too.
fn death_check(services: &str, app_uid: u32) -> Result<String, String> {
    let before = services
        .find(READDED_LINE)
        .map_or(services, |at| &services[..at]);
    // the counter's own lines, not the exit summary (`diag: total ...`), which the services write at the stop and which lands here when no relaunch added a client
    let counted: Vec<&str> = before
        .lines()
        .filter(|l| l.contains(DEATH_COUNTER) && !l.starts_with(DIAG_TOTAL))
        .collect();
    let removed: Vec<&str> = before.lines().filter(|l| l.contains(DEATH_LINE)).collect();
    let want = format!("{DEATH_LINE}{app_uid} ");
    match (counted.as_slice(), removed.as_slice()) {
        ([c], [r])
            if c.contains(&format!("{DEATH_COUNTER} 1 "))
                && r.contains(&want)
                && r.ends_with(NONE_LEFT) =>
        {
            Ok(format!(
                "one client death counted; uid {app_uid} entry removed, 0 clients left"
            ))
        }
        _ => Err(format!(
            "want one `{DEATH_COUNTER} 1` and one `{want}... {NONE_LEFT}`; counter lines {counted:?}, removal lines {removed:?}"
        )),
    }
}

/// After the commit the IME holds the editor's whole text, cursor and anchor at its end: byte offset = the UTF-8 length (INITIAL 15 ASCII bytes + 仮名 2 x 3 bytes = 21).
fn surrounding_check() -> Result<String, String> {
    let want = after_commit();
    let end = u32::try_from(want.len()).unwrap_or(u32::MAX);
    match SURROUNDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        Some((text, cursor, anchor)) if text == want && cursor == end && anchor == end => {
            Ok(format!("`{text}` cursor = anchor = byte {end}"))
        }
        Some((text, cursor, anchor)) => Err(format!(
            "`{text}` cursor {cursor} anchor {anchor}, want `{want}` at byte {end}"
        )),
        None => Err("the IME never received a surrounding text".to_owned()),
    }
}

/// Whether the probe reached its SIGKILL: [`FIRST_END`] is set right after it.
fn probe_killed() -> bool {
    FIRST_END
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// The death sub-gate. Stopped before its SIGKILL (a fail-fast edit stop), the run's teardown kills the app, and that death is not this stage's: not judged.
fn death_verdict(killed: bool, services: &str, app_uid: u32) -> Result<String, String> {
    if killed {
        death_check(services, app_uid)
    } else {
        Err("the probe stopped before its SIGKILL: no death of its own to judge".to_owned())
    }
}

/// On a red of the stage (window.rs red dump): the probe journal, then every input-method line of the app log, the newest [`IME_DUMP_LINES`] when there are more.
pub fn red_dump(app: &str) {
    let journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    println!(
        "---- ime probe journal ({} events, ms since the probe started)",
        journal.len()
    );
    for line in &journal {
        println!("{line}");
    }
    let lines = ime_lines(app);
    let shown = newest(&lines, IME_DUMP_LINES);
    println!(
        "---- app log: atl-ime, text input and focus lines (last {} of {})",
        shown.len(),
        lines.len()
    );
    for line in shown {
        println!("{line}");
    }
}

/// The app log's input-method lines, in log order: the `atl-ime:` ones, the fixture's edits and the focus lines.
fn ime_lines(app: &str) -> Vec<&str> {
    app.lines()
        .filter(|l| {
            l.contains(IME_LINE_MARK)
                || l.contains(TEXT_LINE)
                || l.contains(IME_VISIBLE_LINE)
                || l.contains(IME_HIDE_LINE)
                || FOCUS_LINE_MARKS.iter().any(|m| l.contains(m))
        })
        .collect()
}

/// The last `cap` items.
fn newest<T>(items: &[T], cap: usize) -> &[T] {
    &items[items.len().saturating_sub(cap)..]
}

#[cfg(test)]
mod outbox_tests {
    use super::*;

    /// The line shape is task_reports.rs `send`'s; a report from another thread (the break: the window's, unnamed = `?`; before S3: `atl-task-sender`) or a line without a thread fails.
    /// An input method send, as field.rs `send` logs it.
    const IME: &str = "INFO atl-ime: sent Commit(\"x\") thread=atl-outbox\n";

    #[test]
    fn every_sent_line_must_name_the_outbox() {
        let good = "INFO atl-composer: task reports: sent 2 thread=atl-outbox\nINFO atl-composer: task reports: sent 1 thread=atl-outbox\n";
        assert_eq!(
            outbox_check(&format!("{good}{IME}")),
            Ok(
                "2 task reports, all on atl-outbox; 1 input method sends, all on atl-outbox"
                    .to_owned()
            )
        );
        let bad = format!("{good}{IME}INFO atl-composer: task reports: sent 1 thread=?\n");
        assert!(outbox_check(&bad).is_err());
        assert!(outbox_check(&format!("INFO atl-composer: task reports: sent 1\n{IME}")).is_err());
        assert!(outbox_check("").is_err());
        // an input method send made on the display thread, or none at all
        assert!(
            outbox_check(&format!(
                "{good}INFO atl-ime: sent Commit(\"x\") thread=atl-display\n"
            ))
            .is_err()
        );
        assert!(outbox_check(good).is_err());
    }

    /// field.rs `surrounding`'s line shapes: three confirmed lines (one per edit batch) alone pass; two (an answer never adopted), any diverged line, or none (the comparison never ran) fail; an answer
    /// against a copy that was already the editor's (`editor text <shape>`) counts as neither.
    #[test]
    fn the_copy_must_be_confirmed_and_never_diverge() {
        let ok = "INFO atl-ime: editor text confirmed n=1: 17 units at 0 selection 17..17 composing Some((15, 17))\n";
        let bad = "WARN atl-ime: editor text diverged n=1: copy 17 units at 0 ... editor 15 units at 0 ...\n";
        let plain = "INFO atl-ime: editor text 15 units at 0 selection 15..15 composing None\n";
        assert!(copy_check(&ok.repeat(3)).is_ok());
        assert!(copy_check(&format!("{}{plain}", ok.repeat(3))).is_ok());
        assert!(copy_check(&ok.repeat(2)).is_err());
        assert!(copy_check(&format!("{}{bad}", ok.repeat(3))).is_err());
        assert!(copy_check(&bad.repeat(3)).is_err());
        assert!(copy_check(plain).is_err());
        assert_eq!(answers(&format!("{}{bad}{plain}", ok.repeat(2))), 3);
    }

    /// The run goes on through the relaunch, whose reports also land in the app log: the gate counts the first process's part only, so a red there stays red and the relaunch's lines are not counted.
    #[test]
    fn the_outbox_judges_the_first_process() {
        let first = format!(
            "INFO atl-composer: task reports: sent 2 thread=atl-outbox\n{IME}services: died\n"
        );
        let relaunch = "INFO atl-composer: task reports: sent 2 thread=atl-outbox\nINFO atl-composer: task reports: sent 1 thread=?\n";
        let app = format!("{first}{relaunch}");
        assert_eq!(
            outbox_check(first_part(&app, Some(first.len()))),
            Ok(
                "1 task reports, all on atl-outbox; 1 input method sends, all on atl-outbox"
                    .to_owned()
            )
        );
        let red = format!("INFO atl-composer: task reports: sent 2 thread=?\n{IME}");
        let broken = format!("{red}{relaunch}");
        assert!(outbox_check(first_part(&broken, Some(red.len()))).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEATH: &str = "diag: first answered IInputMethodManager.client died 1 at=100.000\n\
                         services: input_method client uid=10002 pid=7 died; entry removed, 0 clients left\n";

    /// A run stopped before the relaunch added a client: the services' exit summary (`diag: total`, atl_diag's format) follows, and is not a second death.
    #[test]
    fn the_exit_summary_is_not_a_death() {
        let services = format!(
            "{DEATH}diag: total answered IInputMethodManager.client died 1 first=100.000\n"
        );
        assert!(death_check(&services, 10002).is_ok());
    }

    /// A death with no probe SIGKILL before it (a fail-fast stop; the teardown killed the app) is not judged as this stage's death.
    #[test]
    fn a_stop_before_the_kill_is_no_death() {
        assert!(death_verdict(true, DEATH, 10002).is_ok());
        assert!(death_verdict(false, DEATH, 10002).is_err());
    }

    /// Two deaths told before the relaunch's client stay red.
    #[test]
    fn two_deaths_are_red() {
        let services = format!(
            "{DEATH}diag: count answered IInputMethodManager.client died 2 at=101.000\n\
             services: input_method client uid=10002 pid=8 died; entry removed, 0 clients left\n"
        );
        assert!(death_check(&services, 10002).is_err());
    }

    /// The first process's part ends at its last whole line before the recorded length; a length inside a multi-byte char still cuts at a line end.
    #[test]
    fn the_first_process_ends_at_its_last_whole_line() {
        let app = "a\nかな\nrelaunched\n";
        // "a\n" is 2 bytes, "かな\n" 7: a length of 4 falls inside か
        *FIRST_END.lock().unwrap_or_else(|e| e.into_inner()) = Some(4);
        assert_eq!(first_process(app), "a\n");
        *FIRST_END.lock().unwrap_or_else(|e| e.into_inner()) = Some(9);
        assert_eq!(first_process(app), "a\nかな\n");
        *FIRST_END.lock().unwrap_or_else(|e| e.into_inner()) = None;
        assert_eq!(first_process(app), app);
    }

    /// The lines as the fixture and atl-ime write them; the early focus (`attached=false`), a default-focused EditText and each missing line are red.
    #[test]
    fn the_relaunched_window_gains_focus_attached_and_the_tap_starts_input() {
        let gain = "I liblog/AtlWindow: focus-state main=true attached=true touch=true view=none\n";
        let none = "WARN atl-ime: start without a connection\n";
        let tap = "I liblog/AtlWindow: focus input=true\n";
        let editor = "INFO atl-ime: start input_type=0x20001 session=0\n";
        assert!(refocus_check(&format!("{gain}{none}{tap}{editor}")).is_ok());
        for red in [
            format!("{none}{tap}{editor}"),
            format!("{gain}{tap}{editor}"),
            format!("{gain}{none}{editor}"),
            format!("{gain}{none}{tap}"),
            format!(
                "{}{none}{tap}{editor}",
                gain.replace("attached=true", "attached=false")
            ),
            format!("{}{none}{tap}{editor}", gain.replace("none", "EditText")),
        ] {
            assert!(refocus_check(&red).is_err(), "{red}");
        }
    }

    /// The two processes' parts make up the whole log; without a kill there is no relaunched one.
    #[test]
    fn the_relaunched_part_starts_where_the_first_ends() {
        let app = "a\nb\nc\n";
        assert_eq!(first_part(app, Some(4)), "a\nb\n");
        assert_eq!(relaunched_part(app, Some(4)), "c\n");
        assert_eq!(relaunched_part(app, None), "");
    }

    /// Settled only once a retired shown buffer's release went out (or a fence rode none), with a post-draw received.
    #[test]
    fn settled_waits_for_the_paints_release() {
        let line = |held: u64, fenced: u64, unmatched: u64, post: u64| {
            format!(
                "1.0 INFO composer: counters releases_fenced={fenced} releases_fenced_unmatched={unmatched} releases_held={held} post_draw_received={post}\n"
            )
        };
        assert!(!composer_settled(""));
        assert!(!composer_settled(&line(2, 0, 0, 1)));
        assert!(!composer_settled(&line(0, 0, 0, 1)));
        assert!(!composer_settled(&line(1, 1, 0, 0)));
        assert!(composer_settled(&line(1, 1, 0, 1)));
        assert!(composer_settled(&line(1, 0, 1, 1)));
    }

    /// The fail-fast verdicts: a confirmed edit passes; a missing text or too few answers gives a message naming the step, which stops the probe there.
    #[test]
    fn a_missing_confirmation_names_its_step() {
        let app = "INFO AtlWindow: text input=typed from codeかな composing=15,17\n";
        assert_eq!(text_verdict("preedit", "typed from codeかな", app), Ok(()));
        let missing = text_verdict("commit", "typed from code仮名", app).unwrap_err();
        assert!(
            missing.starts_with("edit `commit` not confirmed: no `typed from code仮名`"),
            "{missing}"
        );
        assert!(
            missing.contains("typed from codeかな composing=15,17"),
            "{missing}"
        );
        let one = "INFO atl-ime: editor text confirmed n=1: 17 units at 0 selection 17..17 composing Some((15, 17))\n";
        assert_eq!(answers_verdict("commit", 1, one), Ok(()));
        let short = answers_verdict("commit", 2, one).unwrap_err();
        assert!(
            short.starts_with("edit `commit` not confirmed: 1 of 2 editor answers"),
            "{short}"
        );
    }

    /// The red dump keeps every input-method line in log order; a runaway log keeps only its newest `cap`.
    #[test]
    fn the_red_dump_keeps_the_input_method_lines() {
        let app = "INFO other line\nINFO atl-ime: sent Commit(\"x\") thread=atl-outbox\nINFO AtlWindow: text input=abc composing=-1,-1\nINFO atl-composer: task reports: sent 1 thread=atl-outbox\n";
        let lines = ime_lines(app);
        assert_eq!(
            lines,
            [
                "INFO atl-ime: sent Commit(\"x\") thread=atl-outbox",
                "INFO AtlWindow: text input=abc composing=-1,-1",
            ]
        );
        assert_eq!(newest(&lines, 1), &lines[1..]);
        assert_eq!(newest(&lines, 5), &lines[..]);
    }

    /// A layout line written after the probe's first read is waited for: the wait returns once it lands, well inside its bound (the 150 ms write delay is the test's own).
    #[test]
    fn a_late_layout_line_is_waited_for() {
        let file =
            std::env::temp_dir().join(format!("atl-ime-layout-late-{}.log", std::process::id()));
        std::fs::write(
            &file,
            "AtlWindow: layout label left=16 top=16 width=448 height=33\n",
        )
        .unwrap();
        let writer = {
            let file = file.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let mut app = std::fs::read_to_string(&file).unwrap();
                app.push_str("AtlWindow: layout input left=16 top=97 width=448 height=46\n");
                std::fs::write(&file, app).unwrap();
            })
        };
        assert_eq!(await_layout_input(&file, Duration::from_secs(5)), Ok(()));
        writer.join().unwrap();
        let _ = std::fs::remove_file(&file);
    }

    /// A layout line that never comes fails at the bound, with the message a red names (the 100 ms bound is the test's own).
    #[test]
    fn a_missing_layout_line_fails_at_the_bound() {
        let file =
            std::env::temp_dir().join(format!("atl-ime-layout-never-{}.log", std::process::id()));
        std::fs::write(
            &file,
            "AtlWindow: layout label left=16 top=16 width=448 height=33\n",
        )
        .unwrap();
        assert!(matches!(
            await_layout_input(&file, Duration::from_millis(100)),
            Err(Miss::Late { name, why, .. })
                if name == "layout-input" && why == "no layout line for input"
        ));
        let _ = std::fs::remove_file(&file);
    }

    /// A fail-fast stop is reported under the step it names, and `activate` passes: the probe reached the edit only once the input method was active.
    #[test]
    fn a_fail_fast_stop_is_reported_under_its_step() {
        let stop = "edit `commit` not confirmed: no `typed from code仮名` in the app log within 10s; edits: []";
        let subs = checks("", "", &Err(stop.to_owned()), 10002).subs;
        let result = |label: &str| {
            subs.iter()
                .find(|s| s.0 == label)
                .map(|s| s.1.clone())
                .expect("a sub-gate with this label")
        };
        assert!(result("activate").is_ok());
        assert_eq!(result("commit"), Err(stop.to_owned()));
    }

    /// The 11-23 red's shape through the real checks: an edit that never confirms stops the probe. `activate` and `preedit` judged their own lines; the sub-gates from the stop on carry it, so `settle` prints one FAIL and `not reached` for the rest.
    #[test]
    fn a_stop_at_an_edit_is_one_fail_and_the_rest_not_reached() {
        use crate::wait::settle;
        let stop = "edit `commit` not confirmed: no `typed from code仮名` in the app log within 10s; edits: [\"typed from codeかな composing=15,17\"]";
        let app = format!("{TEXT_LINE}typed from codeかな composing=15,17\n");
        let miss = Miss::Late {
            name: "edit".to_owned(),
            why: stop.to_owned(),
            budget: None,
        };
        let c = checks(&app, "", &Err(stop.to_owned()), 10002);
        let all = c.subs.into_iter().chain(c.timed.into_iter().map(|t| t.sub));
        let shape: Vec<String> = settle(all.collect(), Some(&miss))
            .into_iter()
            .map(|(name, r)| match r {
                Ok(_) => format!("{name}: pass"),
                Err(Miss::NotReached { .. }) => format!("{name}: not reached"),
                Err(_) => format!("{name}: FAIL"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "activate: pass",
                "preedit: pass",
                "commit: FAIL",
                "surrounding: not reached",
                "delete: not reached",
                "outbox: not reached",
                "copy: not reached",
                "insets: not reached",
                "death: not reached",
                "relaunch: not reached",
                "refocus: not reached",
            ]
        );
    }

    /// The step a stop names, read back from the verdicts' own messages; a probe error that is not an edit's names none.
    #[test]
    fn a_stop_names_its_step() {
        let verdict = text_verdict("delete", "typed from code仮", "").unwrap_err();
        assert_eq!(stopped_step(&verdict), Some("delete"));
        assert_eq!(
            stopped_step(
                "edit `preedit` not confirmed: 0 of 1 editor answers in the app log within 10s"
            ),
            Some("preedit")
        );
        assert_eq!(stopped_step(NEVER_ACTIVE), Some("activate"));
        assert_eq!(stopped_step(NO_DONE), Some("activate"));
        assert_eq!(stopped_step("no layout line for input"), None);
    }

    /// A stop at the activation: `activate` carries its reason and every later sub-gate is not reached (none can judge without the input method), so the wait is the run's one fault.
    #[test]
    fn an_activation_stop_is_one_fail_and_the_rest_not_reached() {
        use crate::wait::settle;
        let miss = Miss::Late {
            name: "ime-active".to_owned(),
            why: NEVER_ACTIVE.to_owned(),
            budget: None,
        };
        let c = checks("", "", &Err(NEVER_ACTIVE.to_owned()), 10002);
        let all: Vec<Sub> = c
            .subs
            .into_iter()
            .chain(c.timed.into_iter().map(|t| t.sub))
            .collect();
        let shape: Vec<String> = settle(all, Some(&miss))
            .into_iter()
            .map(|(name, r)| match r {
                Ok(_) => format!("{name}: pass"),
                Err(Miss::NotReached { .. }) => format!("{name}: not reached"),
                Err(_) => format!("{name}: FAIL"),
            })
            .collect();
        assert_eq!(shape[0], "activate: FAIL", "{shape:?}");
        assert!(
            shape[1..].iter().all(|s| s.ends_with(": not reached")),
            "{shape:?}"
        );
    }

    use crate::starvation::elapsed;
    use atl_host_load::Span;
    use std::cell::Cell;

    /// The verdict tests' bound: the test's own, a few polls long.
    const VERDICT_BOUND: Duration = Duration::from_millis(200);

    /// A verdict that never passes: the miss is late, with the last verdict's reason and the wait's budget (span = the bound).
    #[test]
    fn a_late_edit_carries_its_budget() {
        let polls = Cell::new(0_u32);
        let never = || -> Result<(), String> {
            polls.set(polls.get() + 1);
            Err(format!("no edit after {} polls", polls.get()))
        };
        match verdict_wait("edit", VERDICT_BOUND, &never, &|| Ok(())) {
            Err(Miss::Late {
                name,
                why,
                budget: Some(b),
            }) => {
                assert_eq!(name, "edit");
                assert_eq!(why, format!("no edit after {} polls", polls.get()));
                assert_eq!(b.wait, "edit");
                assert_eq!(b.bound, VERDICT_BOUND);
                assert_eq!(elapsed(b.span), VERDICT_BOUND);
            }
            other => panic!("want a late edit with its budget, got {other:?}"),
        }
    }

    /// A pump error ends the wait at once as the probe's error, not as a late edit.
    #[test]
    fn a_pump_error_ends_the_wait_as_wrong() {
        let never = || -> Result<(), String> { Err("no edit".to_owned()) };
        let broken = || -> Result<(), String> { Err("the connection is gone".to_owned()) };
        assert_eq!(
            verdict_wait("edit", VERDICT_BOUND, &never, &broken),
            Err(Miss::Wrong("the connection is gone".to_owned()))
        );
    }

    /// The input method is pumped after each miss, not after the pass that ends the wait.
    #[test]
    fn the_input_method_is_pumped_between_misses() {
        let looks = Cell::new(0_u32);
        let pumps = Cell::new(0_u32);
        let third = || -> Result<(), String> {
            looks.set(looks.get() + 1);
            if looks.get() == 3 {
                Ok(())
            } else {
                Err("not yet".to_owned())
            }
        };
        let pump = || -> Result<(), String> {
            pumps.set(pumps.get() + 1);
            Ok(())
        };
        assert_eq!(
            verdict_wait("edit", Duration::from_secs(10), &third, &pump),
            Ok(())
        );
        assert_eq!((looks.get(), pumps.get()), (3, 2));
    }

    /// The activation holds once the input method is active and has sent a done; each lacking part has its own reason.
    #[test]
    fn the_activation_needs_an_active_input_method_and_a_done() {
        assert_eq!(activation_verdict(false, 0), Err(NEVER_ACTIVE.to_owned()));
        assert_eq!(activation_verdict(false, 1), Err(NEVER_ACTIVE.to_owned()));
        assert!(activation_verdict(true, 0).is_err());
        assert_eq!(activation_verdict(true, 1), Ok(()));
    }

    /// Each absence sub-gate takes its own wait's budget and no other; every check here fails (no fixture log), so each budget is kept.
    /// Visible before the hide and hidden after it, both with no bottom inset; a source that stays visible, one never visible and a fixture that never hid are red.
    #[test]
    fn the_input_method_is_seen_shown_then_hidden() {
        let line = |v: &str| format!("{IME_VISIBLE_LINE}{v}\n");
        let hide = format!("{IME_HIDE_LINE}\n");
        let shown = line("true bottom=0");
        let hidden = line("false bottom=0");
        assert!(insets_check(&format!("{shown}{hide}{hidden}")).is_ok());
        for red in [
            format!("{shown}{hide}"),
            format!("{hide}{hidden}"),
            format!("{shown}{hidden}{hide}"),
            format!("{}{hide}{hidden}", line("true bottom=300")),
            format!("{shown}{hidden}"),
        ] {
            assert!(insets_check(&red).is_err(), "{red}");
        }
    }

    #[test]
    fn each_absence_keeps_its_own_budget() {
        let budget = |wait: &str| Budget {
            wait: wait.to_owned(),
            bound: Duration::from_secs(1),
            need: None,
            span: Span {
                from_ns: 0,
                to_ns: 1_000_000_000,
            },
        };
        let timed = |absent: Vec<Budget>| -> Vec<(&'static str, bool)> {
            let probe: Result<Liveness, String> = Ok(Liveness {
                absent,
                ..Liveness::default()
            });
            checks("", "", &probe, 10002)
                .timed
                .into_iter()
                .map(|t| (t.sub.0, t.cpu.is_some()))
                .collect()
        };
        // insets, death, relaunch, refocus
        let weighed = |a: [bool; 4]| {
            ["insets", "death", "relaunch", "refocus"]
                .into_iter()
                .zip(a)
                .collect::<Vec<_>>()
        };
        assert_eq!(timed(vec![]), weighed([false, false, false, false]));
        assert_eq!(
            timed(vec![budget("ime-hidden")]),
            weighed([true, false, false, false])
        );
        assert_eq!(
            timed(vec![budget("death")]),
            weighed([false, true, false, false])
        );
        assert_eq!(
            timed(vec![budget("rebound")]),
            weighed([false, false, true, false])
        );
        assert_eq!(
            timed(vec![budget("refocus")]),
            weighed([false, false, false, true])
        );
    }
}
