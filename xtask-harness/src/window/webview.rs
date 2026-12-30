// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stage `webview` of `xtask test window` (webview plan S7 W3a): a WebView whose page is one colour, a native View over part of it (xtask-harness/testdata/webview, Main.java), UI mode on the nested labwc.
//! The picture is worked out here from the fixture's spec (its colours, and the rectangles it logs after layout), never from the code under test: the window colour everywhere, the page's colour in
//! the WebView's rectangle (the carrier SurfaceView's hole, drawn by the platform at the carrier layer's depth), the overlay above it.
//! Sub-gates ([`checks`]): loaded (the page's onPageFinished), readback (the settled capture is that picture, pixel for pixel; the capture route renders the window's own widget, so it holds the page),
//! pong (the window answered a ping), controls: pictures with one rule broken differ (no page: the carrier's black background colour layer; page over the overlay; page under the window).
//! Input (W3b, hold-and-replay): page-tap (a click on the page reaches it), view-tap (a click on the overlapping View reaches the View, not the page), intercept (a drag the WebView's parent takes:
//! ACTION_CANCEL after the page's press, `webview.input.intercept-no-cancel` counted, no click), after-intercept (the next click reaches the page).
//! Keys: esc-handled (two Escs reach the page once each, the first taken by its handler with no back), esc-back (the second, left unhandled, reaches the app as BACK through
//! WebViewClient.onUnhandledKeyEvent -> SyntheticKeyboardHandler with `--esc-back`; none without).
//! Sound (M68(b) as amended 2026-11-18): the page builds a tone and plays it through `<audio>` (no gesture required); the run's default sink is a null sink, and its monitor's peak must be the
//! tone's, with atld's count of the `share-sound` grant ([`sound_check`]).
//! Break `--break-webview-engine`: the run's library dir lacks the engine module, the fixture's WebView cannot be made, the readback must fail. Break `--esc-back --break-esc-back`: esc-back must fail.
//! Break `--break-webview-sound`: atld finds no pulse server, `share-sound` grants nothing, sound must fail.
//! Web-process confinement (prefork plan D2-6): every web process under atld, probed while the page is up, cannot make a user namespace (web-process-cannot-unshare-user) and sees only lo
//! (web-process-has-loopback-only), and runs at the background nice (web-process-born-background). Break `--break-web-confinement`: atld runs its web processes loose (nested user namespaces, the app's network), both must fail.
//! Renderer (drive_renderer; renderer-shared, renderer-isolation, renderer-gone): AOSP runs an app's WebViews in one renderer process. One web process with seven views on two sites, at most
//! one (WebKit's kept one) once all are destroyed; a JavaScript interface and a JavaScript switch stay their view's own; a killed process is told to every view (onRenderProcessGone), a new load starts another.
//! Popup (drive_popup; create-window, create-script-gesture): a real click on the opener's anchor (`target=_blank rel=noopener`) creates one popup with gesture true; the child is attached before its transport is sent, gets the UA and one bridge marker (none on the opener), and its solid target, sampled after adoption, is tapped through its bridge. A window.open from evaluateJavascript reports gesture false.

use std::path::Path;
use std::sync::Mutex;

use super::{ACK_WAIT, Checks, Liveness, PONG_WAIT, line_timed, ping_timed, seen_at};
use super::{capture, widgets};
use crate::composer::{fnv1a64, word};
use crate::starvation::{Budget, Timed};
use crate::wait::{Miss, Wait, until, within};
use crate::wayland_proxy::{Event as ProxyEvent, PointerAction, Proxy};

/// A page title (Main.java onReceivedTitle): every click the page gets sets `tap<n>`.
const TITLE: &str = "AtlWindow: wv title ";
/// The overlay View's click (Main.java).
const OVERLAY_TAP: &str = "AtlWindow: wv overlay tap";
/// The WebView's parent took the drag (Main.java Intercept).
const INTERCEPTED: &str = "AtlWindow: wv intercepted";
/// The page's titles for the two Escs (Main.java PAGE_HTML onkeydown): the first taken by its handler, the second left.
const ESC_PREVENTED: &str = "key1Escape-prevented";
const ESC_LEFT: &str = "key2Escape";
/// The activity's back callback (Main.java).
const BACK_LINE: &str = "AtlWindow: wv back";
/// input-event-codes.h KEY_ESC.
const KEY_ESC: u32 = 1;
/// After the handled Esc, how long an (unwanted) unhandled report may take to show as a back before the second Esc: WebKitGTK puts back an unhandled press after the release (A0), one web-process
/// round trip, well under a second on a quiet host; esc_handled judges a back seen before the second Esc's title.
const ESC_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);
/// The provider's divergence counter (atl-webview jni.rs `INTERCEPT_NO_CANCEL`, webview plan S2.2 amended).
const INTERCEPT_COUNTER: &str = "webview.input.intercept-no-cancel";
/// Its first record in the app log (atl-diag: `diag: first <outcome> <api> ...`).
const DIVERGENCE_LINE: &str = "diag: first divergence webview.input.intercept-no-cancel";
/// How long each input waits for the fixture's line: one Looper trip plus one web-process round trip; generous for a loaded host.
const INPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// The drag: steps of this many pixels, past the 8 dp touch slop of a scrolling parent (the fixture's Intercept takes the first move anyway).
const DRAG_STEPS: u32 = 3;
const DRAG_STEP_PX: u32 = 20;
/// Between the drag's press and each move: past the toolkit's 1 ms event clock, so each move has its own time as a device's would; injected in one batch all share the press's ms, and the
/// window drops motion samples timed at or before the last published event (input.rs `motion_samples`), so Android would see Down then Up and no MOVE for the parent to intercept.
const DRAG_STEP_MS: u64 = 10;
/// The popup gate's lines (Main.java `wv popup`, preparePopupGate / onPopup / summary): the opener is ready for the real click, the adopted child is ready, the summary at the child's
/// tap, the script open. `POPUP_FAILED` is the fixture's named assertion (`wv popup failed <name>`).
const POPUP: &str = "AtlWindow: wv popup ";
const POPUP_OPENER_READY: &str = "AtlWindow: wv popup opener ready";
const POPUP_CHILD_READY: &str = "AtlWindow: wv popup child ready";
const POPUP_SUMMARY: &str = "AtlWindow: wv popup summary";
const POPUP_SCRIPT: &str = "AtlWindow: wv popup script-open";
const POPUP_FAILED: &str = "AtlWindow: wv popup failed ";
/// The server's line for each request (Main.java serveOne): the child's first `/popup` request carries the UA on the wire, before any page script runs.
const POPUP_REQUEST: &str = "AtlWindow: wv popup request /popup ";
/// Each popup step's wait for the fixture's line: one page load or one Looper trip plus a web-process round trip; past the fixture's own POPUP_TIMEOUT_MS.
const POPUP_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
/// The child's solid target (Main.java: page background #ffd800) and its user agent (Main.java UA): the literals the picture and the report are judged against.
const CHILD: [u8; 4] = [0xff, 0xd8, 0x00, 0xff];
/// The opener's anchor colour (Main.java: background #2080ff), its whole rectangle.
const ANCHOR: [u8; 4] = [0x20, 0x80, 0xff, 0xff];
const UA: &str = "A34-UA/1.0";

/// The opener's picture before the click (index 1): the anchor's colour at its centre, or why there is none.
fn anchor_before_click(app: &str, pictures: &Mutex<capture::Seen>) -> String {
    let state = popup_rect(app, "anchorBounds").and_then(|a| {
        let at = ((a.left + a.right) / 2, (a.top + a.bottom) / 2);
        let shot = capture::picture(pictures, 1)?;
        let i = (at.1 as usize * shot.size.0 as usize + at.0 as usize) * 4;
        Ok(format!("{:?} at {at:?}", shot.rgba.get(i..i + 4)))
    });
    state.unwrap_or_else(|e| e)
}

/// The fixture's dir.
pub const FIXTURE: &str = "xtask-harness/testdata/webview";
/// The marker (Main.java onResume).
pub const MARKER: &str = "AtlWindow: onResume reached";
/// The fixture's layout line (Main.java onGlobalLayout).
const LAYOUT: &str = "AtlWindow: wv layout ";
/// The page's onPageFinished (Main.java).
const LOADED: &str = "AtlWindow: wv page finished";
/// The fixture could not make its WebView (Main.java onCreate, before the layout line).
const NO_WEBVIEW: &str = "AtlWindow: wv no webview";
/// After the load, the time WebKit's first paint of the page may take to reach the window (one web-process frame and one present; generous for a loaded host).
const PAINT_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);
/// Main.java's colours as RGBA bytes: WINDOW 0xff204060, OVERLAY 0xfff0f0f0, the page's CSS rgb(48,112,192).
const WINDOW: [u8; 4] = [0x20, 0x40, 0x60, 0xff];
const OVERLAY: [u8; 4] = [0xf0, 0xf0, 0xf0, 0xff];
const PAGE: [u8; 4] = [0x30, 0x70, 0xc0, 0xff];
/// SurfaceView.mBackgroundColor's default, Color.BLACK (SurfaceView.java:264): the carrier's hole with nothing on its layer.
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
    web: Rect,
    over: Rect,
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
        web: rect("web")?,
        over: rect("over")?,
    })
}

/// Which composition rules the expected picture follows; the controls turn one off.
#[derive(Clone, Copy)]
struct Rules {
    /// The page shows in the carrier's hole (else its black background layer).
    page: bool,
    /// The overlay View is above the page (else the page covers it).
    overlay_above: bool,
    /// The page is in a hole of the window (else the window's colour covers it).
    hole: bool,
}

const ALL: Rules = Rules {
    page: true,
    overlay_above: true,
    hole: true,
};

/// The colour of pixel (`x`, `y`) of `l` under `rules`.
fn pixel(l: &Layout, rules: Rules, x: u32, y: u32) -> [u8; 4] {
    let in_web = l.web.contains(x, y);
    if l.over.contains(x, y) && !(in_web && !rules.overlay_above) {
        OVERLAY
    } else if in_web && rules.hole {
        if rules.page { PAGE } else { BACKGROUND }
    } else {
        WINDOW
    }
}

/// The picture of `l` under `rules`, RGBA rows of the window's width, top first.
fn picture(l: &Layout, rules: Rules) -> Vec<u8> {
    let mut out = Vec::with_capacity(l.width as usize * l.height as usize * 4);
    for y in 0..l.height {
        for x in 0..l.width {
            out.extend_from_slice(&pixel(l, rules, x, y));
        }
    }
    out
}

/// The settled picture against [`picture`]: its size, then every pixel; a difference names how many pixels differ and the first.
fn readback(pictures: &Mutex<capture::Seen>, l: &Layout) -> Result<String, String> {
    let shot = capture::picture(pictures, 0)?;
    if shot.size != (l.width, l.height) {
        return Err(format!(
            "the picture is {}x{}, the window {}x{}",
            shot.size.0, shot.size.1, l.width, l.height
        ));
    }
    let want = picture(l, ALL);
    let mut differ = 0usize;
    let mut first = None;
    for (i, (g, w)) in shot.rgba.chunks(4).zip(want.chunks(4)).enumerate() {
        if g != w {
            differ += 1;
            first.get_or_insert((
                i as u32 % l.width,
                i as u32 / l.width,
                g.to_vec(),
                w.to_vec(),
            ));
        }
    }
    match first {
        None => Ok(format!(
            "picture {}x{} = the picture ({:016x}): page {:?} at web, overlay above",
            l.width,
            l.height,
            fnv1a64(&want),
            PAGE
        )),
        Some((x, y, g, w)) => Err(format!(
            "{differ} pixels differ; first at {x},{y}: {g:?}, want {w:?}"
        )),
    }
}

/// Each picture with one rule broken differs from the real one; with the real readback passing, each would fail it.
fn controls(app: &str) -> Result<String, String> {
    let l = layout(app)?;
    let real = fnv1a64(&picture(&l, ALL));
    let broken = [
        ("no page", Rules { page: false, ..ALL }),
        (
            "page over the overlay",
            Rules {
                overlay_above: false,
                ..ALL
            },
        ),
        ("no hole", Rules { hole: false, ..ALL }),
    ];
    let same: Vec<&str> = broken
        .iter()
        .filter(|(_, r)| fnv1a64(&picture(&l, *r)) == real)
        .map(|(n, _)| *n)
        .collect();
    if same.is_empty() {
        Ok("no page / page over the overlay / no hole each change the picture".to_owned())
    } else {
        Err(format!("broken rules {same:?} give the real picture"))
    }
}

/// The rate the monitor is recorded at: the null sink's (audio_pcm.rs Routing, `audio.rate=48000`).
const MONITOR_RATE: u32 = 48_000;
/// The peak of the page's tone as a fraction of full scale (Main.java TONE_PEAK, what the page writes into its WAV).
const TONE_PEAK: f32 = 0.5;
/// The lowest monitor peak that passes: the tone's peak less 6 dB (10^(-6/20) = 0.501), room for a stream volume the server restores below 1.0 and for resampling. Silence (no grant) is 0, and
/// nothing else in the fixture plays.
const TONE_MIN: f32 = TONE_PEAK * 0.501;
/// atl_broker::webspawn's count when `share-sound` got the pulse socket (its `diag:` line in atld's log).
const SOUND_GRANT: &str = "answered WebProcessSpawn.sound-pulse";

/// The run's sound route: the run's own null sink with a pipewire-pulse whose streams target it (audio_pcm.rs Routing; its socket is atld's PULSE_SERVER) and `pw-record` of its monitor.
/// Its own pulse server: the session's default socket need not be PipeWire's (on WSLg each new session links `$XDG_RUNTIME_DIR/pulse/native` to WSLg's PulseAudio, past PipeWire's graph).
/// All undone when dropped, on every exit path. `watch` samples the streams linked into the sink.
pub struct Sound {
    routing: crate::audio_pcm::Routing,
    recorder: crate::audio_pcm::Recorder,
    watch: crate::audio_pcm::StreamWatch,
    wav: std::path::PathBuf,
}

/// What the sound route saw: the monitor's largest |sample| and the streams linked into the sink.
pub struct Heard {
    pub peak: Result<f32, String>,
    pub streams: Result<crate::audio_pcm::Streams, String>,
}

impl Sound {
    pub fn start(scratch: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(scratch)?;
        let sink = format!("atl-window-webview-{}", std::process::id());
        let wav = scratch.join("monitor.wav");
        let routing =
            crate::audio_pcm::Routing::setup(&sink)?.with_pulse(&scratch.join("pulse"))?;
        let recorder = crate::audio_pcm::Recorder::start(&sink, &wav, MONITOR_RATE)?;
        let watch = crate::audio_pcm::StreamWatch::start(&sink);
        Ok(Sound {
            routing,
            recorder,
            watch,
            wav,
        })
    }

    /// The run's route, for [`crate::atld_run::Runtime::with_audio_routing`].
    pub fn routing(&self) -> &crate::audio_pcm::Routing {
        &self.routing
    }

    /// Ends the watch and the recording, stops the run's pulse server, removes the sink.
    pub fn stop(self) -> Heard {
        let Sound {
            routing,
            recorder,
            watch,
            wav,
        } = self;
        let streams = watch.stop();
        let stopped = recorder.stop();
        drop(routing);
        let peak = stopped.map_err(|e| format!("{e:#}")).and_then(|()| {
            let bytes =
                std::fs::read(&wav).map_err(|e| format!("reading {}: {e}", wav.display()))?;
            let rec = crate::audio_pcm::read_wav(&bytes).map_err(|e| format!("{e:#}"))?;
            Ok(rec.samples.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        });
        Heard { peak, streams }
    }
}

/// Sub-gate sound-identity: the web process's stream carries the app's `application.id` (`want`, the fixture's `atl.<package>`), the id ATL's own stream carries (audio gate `stream identity`).
/// Its role and name are WebKit's own (pulsesink `stream-properties` / `client-name`), not checked; the detail shows them.
fn sound_identity(
    streams: Result<crate::audio_pcm::Streams, String>,
    want: &str,
) -> Result<String, String> {
    crate::audio_pcm::identity_check(&streams?, want, false)
}

/// The fixture's tone state line (Main.java soundState): printed with a failure, to say where playback stopped.
const SOUND_STATE: &str = "AtlWindow: wv sound ";

/// Sub-gate sound: the page's tone reached the null sink (`peak` in [`TONE_MIN`]..=1.0; past 1.0 = clipping or a mixing error) and atld counted the grant ([`SOUND_GRANT`]).
fn sound_check(app: &str, peak: Result<f32, String>, atld_log: &str) -> Result<String, String> {
    let peak = peak?;
    if !(TONE_MIN..=1.0).contains(&peak) {
        let state = app
            .lines()
            .find_map(|l| l.find(SOUND_STATE).map(|i| &l[i + SOUND_STATE.len()..]))
            .unwrap_or("none logged");
        return Err(format!(
            "monitor peak {peak:.3}, want {TONE_MIN:.3}..=1.0 (the page's tone at {TONE_PEAK}); element state {state}"
        ));
    }
    if !atld_log.contains(SOUND_GRANT) {
        return Err(format!(
            "monitor peak {peak:.3}, but no {SOUND_GRANT:?} count in atld's log"
        ));
    }
    Ok(format!(
        "monitor peak {peak:.3} (the page's tone at {TONE_PEAK}), {SOUND_GRANT}"
    ))
}

/// The sub-gates.
pub fn checks(
    app: &str,
    liveness: &Result<Liveness, String>,
    pictures: &Mutex<capture::Seen>,
    esc_back: bool,
    heard: Heard,
    app_id: &str,
    atld_log: &str,
) -> Checks {
    let subs = vec![
        ("sound", sound_check(app, heard.peak, atld_log)),
        ("sound-identity", sound_identity(heard.streams, app_id)),
        ("readback", layout(app).and_then(|l| readback(pictures, &l))),
        (
            "module-log",
            // the web engine module's own tracing reaches the app log (abi::set_log); text from atl-webview-linux ENGINE_LINE_PREFIX
            app.lines()
                .find_map(|l| l.split_once("webview: engine WebKitGTK ").map(|(_, v)| v))
                .map(|v| format!("engine module line: WebKitGTK {v}"))
                .ok_or_else(|| {
                    "no `webview: engine WebKitGTK` line from the engine module".to_owned()
                }),
        ),
        ("provider-api", provider_api(app)),
        ("controls", controls(app)),
        ("off-thread", off_thread(app)),
        (
            "web-process-cannot-unshare-user",
            confinement(liveness, cannot_unshare_user),
        ),
        (
            "web-process-has-loopback-only",
            confinement(liveness, loopback_only),
        ),
        (
            "web-process-born-background",
            confinement(liveness, born_background),
        ),
    ];
    let mut timed = vec![ping_timed(
        liveness,
        "the window answered a ping",
        "no pong",
    )];
    timed.extend(renderer_timed(app, liveness));
    timed.extend(input_timed(app, liveness, esc_back, |a| {
        popup_check(a, pictures)
    }));
    Checks { subs, timed }
}

/// The renderer gate's subs, timed by its waits ([`drive_renderer`]).
fn renderer_timed(app: &str, liveness: &Result<Liveness, String>) -> Vec<Timed> {
    let lacks = |needle: &str| !app.contains(needle);
    let found = || match liveness {
        Ok(l) => l.renderer.as_ref().ok_or_else(|| "not driven".to_owned()),
        Err(e) => Err(e.clone()),
    };
    vec![
        line_timed(
            ("renderer-shared", found().and_then(renderer_shared)),
            liveness,
            &[
                ("renderer-ready", lacks(RENDERER_READY)),
                ("renderer-destroyed", lacks(RENDERER_DESTROYED)),
            ],
        ),
        line_timed(
            ("renderer-isolation", renderer_isolation(app)),
            liveness,
            &[("renderer-ready", lacks(RENDERER_READY))],
        ),
        line_timed(
            ("renderer-gone", found().and_then(|r| renderer_gone(app, r))),
            liveness,
            &[
                (
                    "renderer-gone",
                    app.matches(RENDERER_GONE).count() < RENDERER_VIEWS,
                ),
                ("renderer-reloaded", lacks(RENDERER_RELOADED)),
            ],
        ),
    ]
}

/// The subs that read a drive wait's line, timed: each wait's budget weighs a failure only while its line is missing from `app` (a line after its wait gave up is an event, not an absence).
/// `create_window` = the create-window check (it also reads pictures), so a test can call this without them.
fn input_timed(
    app: &str,
    liveness: &Result<Liveness, String>,
    esc_back: bool,
    create_window: impl Fn(&str) -> Result<String, String>,
) -> Vec<Timed> {
    let lacks = |needle: &str| !app.contains(needle);
    let popup_failed = app.contains(POPUP_FAILED);
    let loaded = if app.contains(LOADED) {
        Ok("onPageFinished".to_owned())
    } else {
        Err(format!("no `{LOADED}` line"))
    };
    vec![
        line_timed(("loaded", loaded), liveness, &[("loaded", lacks(LOADED))]),
        line_timed(
            ("page-tap", page_tap(app)),
            liveness,
            &[("tap1", lacks("wv title tap1"))],
        ),
        line_timed(
            ("view-tap", view_tap(app)),
            liveness,
            &[("overlay-tap", lacks(OVERLAY_TAP))],
        ),
        line_timed(
            ("intercept", intercept(app)),
            liveness,
            &[("intercepted", lacks(INTERCEPTED))],
        ),
        line_timed(
            ("after-intercept", after_intercept(app)),
            liveness,
            &[("tap2", lacks("wv title tap2"))],
        ),
        line_timed(
            ("esc-handled", esc_handled(app)),
            liveness,
            &[
                ("esc-prevented", lacks(ESC_PREVENTED)),
                ("esc-left", lacks(ESC_LEFT)),
            ],
        ),
        // esc-back off: the settle's absence is the pass, and the sub fails only with a back line present, so no budget (as SILENT_WAIT) without an esc_back guard
        line_timed(
            ("esc-back", esc_back_check(app, esc_back)),
            liveness,
            &[("back-settle", lacks(BACK_LINE))],
        ),
        // POPUP_FAILED ends the fixture's wait: an answer, never an absence
        line_timed(
            ("create-window", create_window(app)),
            liveness,
            &[
                ("popup-opener", lacks(POPUP_OPENER_READY)),
                ("popup-child", lacks(POPUP_CHILD_READY)),
                ("popup-summary", lacks(POPUP_SUMMARY) && !popup_failed),
            ],
        ),
        line_timed(
            ("create-script-gesture", script_check(app)),
            liveness,
            &[("popup-script", lacks(POPUP_SCRIPT) && !popup_failed)],
        ),
    ]
}

/// Sub-gate off-thread: a provider method called from a worker thread, as a targetSdk < 18 app reaches it (AOSP WebView.checkThread only logs for those; the fixture clears `sEnforceThreadChecking`
/// to get there), throws Chromium's `IllegalStateException` to the caller (WebViewChromium.checkThread) and the process lives; WebSettings answer from any thread (AwSettings class doc).
fn off_thread(app: &str) -> Result<String, String> {
    const LINE: &str = "AtlWindow: wv offthread ";
    let line = app
        .lines()
        .find_map(|l| l.find(LINE).map(|i| &l[i + LINE.len()..]))
        .ok_or("no `wv offthread` line (the process died at the off-thread call?)")?;
    if line == "url=java.lang.IllegalStateException settings=ok" {
        Ok(line.to_owned())
    } else {
        Err(format!(
            "{line} (want url=java.lang.IllegalStateException settings=ok)"
        ))
    }
}

/// Sub-gate provider-api: the fixture's SDK-style calls after the first onPageFinished threw nothing and answered AOSP's documented values: progress 100 (finished), the
/// loadData `data:` URL as both URL and original URL (no redirect), JavaScript on as set, HitTestResult UNKNOWN_TYPE (0, nothing hit), saveState's failure value null.
fn provider_api(app: &str) -> Result<String, String> {
    const API: &str = "AtlWindow: wv api ";
    let line = app
        .lines()
        .find_map(|l| l.find(API).map(|i| &l[i + API.len()..]))
        .ok_or("no `wv api` line")?;
    let Some(rest) = line.strip_prefix("ok ") else {
        return Err(format!("a WebView call threw: {line}"));
    };
    let field = |k: &str| {
        rest.split(' ')
            .find_map(|f| f.strip_prefix(k))
            .unwrap_or("")
    };
    let url = field("url=");
    let want = [
        ("progress=", "100"),
        ("js=", "true"),
        ("hit=", "0"),
        ("state=", "null"),
    ];
    let bad: Vec<_> = want.iter().filter(|(k, v)| field(k) != *v).collect();
    if !bad.is_empty() || !url.starts_with("data:") || field("original=") != url {
        return Err(format!(
            "answers {rest}; want {want:?}, url data:..., original = url"
        ));
    }
    Ok(
        "timers / onPause / onResume / clear* threw nothing; getters answered AOSP's values"
            .to_owned(),
    )
}

/// The page's key titles (`key<n>...`), in order.
fn key_titles(app: &str) -> Vec<&str> {
    app.lines()
        .filter_map(|l| l.find(TITLE).map(|i| &l[i + TITLE.len()..]))
        .filter(|t| t.starts_with("key"))
        .collect()
}

/// Sub-gate esc-handled: the page got each Esc once (a press published twice would show a third title: WebKit's put-back of an unhandled press must be reported, not published again), and the
/// Esc its handler took brought no back.
fn esc_handled(app: &str) -> Result<String, String> {
    let titles = key_titles(app);
    if titles != [ESC_PREVENTED, ESC_LEFT] {
        return Err(format!(
            "page key titles {titles:?}, want [{ESC_PREVENTED}, {ESC_LEFT}]"
        ));
    }
    let second = app
        .find(&format!("{TITLE}{ESC_LEFT}"))
        .ok_or("no second Esc title")?;
    if app[..second].contains(BACK_LINE) {
        return Err("a back before the second Esc: the handled Esc reached the app".to_owned());
    }
    Ok("each Esc reached the page once; the one its handler took brought no back".to_owned())
}

/// Sub-gate esc-back: with `esc_back` the Esc the page left reached the app's back once, after that Esc's title; without, no back (AOSP's map: Esc has no fallback).
fn esc_back_check(app: &str, esc_back: bool) -> Result<String, String> {
    let backs = app.matches(BACK_LINE).count();
    let want = usize::from(esc_back);
    if backs != want {
        return Err(if backs == 0 {
            "no back after the unhandled Esc".to_owned()
        } else {
            format!("{backs} backs, want {want}")
        });
    }
    if esc_back {
        let second = app
            .find(&format!("{TITLE}{ESC_LEFT}"))
            .ok_or("no second Esc title")?;
        if app.find(BACK_LINE).is_some_and(|b| b < second) {
            return Err("the back came before the unhandled Esc".to_owned());
        }
        Ok(
            "unhandled Esc -> WebViewClient.onUnhandledKeyEvent -> BACK -> back callback"
                .to_owned(),
        )
    } else {
        Ok("unhandled Esc -> no back (AOSP map)".to_owned())
    }
}

/// The fixture's input lines in log order: page titles (`tap<n>`), the overlay's click, the parent's intercept, the divergence counter's first record.
fn input_lines(app: &str) -> Vec<&str> {
    app.lines()
        .filter_map(|l| {
            if let Some(i) = l.find(TITLE) {
                Some(&l[i + TITLE.len()..])
            } else if l.contains(OVERLAY_TAP) {
                Some("overlay")
            } else if l.contains(INTERCEPTED) {
                Some("intercepted")
            } else if l.contains(DIVERGENCE_LINE) {
                Some("divergence")
            } else {
                None
            }
        })
        // the page's own title before any click (the data URL) is not a click; key titles are the Esc sub-gates'
        .filter(|s| !s.starts_with("data:") && !s.starts_with("key"))
        .collect()
}

/// The position of `what` in `lines`, or why it is missing.
fn at(lines: &[&str], what: &str) -> Result<usize, String> {
    lines
        .iter()
        .position(|l| *l == what)
        .ok_or_else(|| format!("no `{what}` in the input lines {lines:?}"))
}

/// Sub-gate page-tap: the first tap (on the page, off the overlay) reached the page: its first title is `tap1`, before anything else.
fn page_tap(app: &str) -> Result<String, String> {
    let lines = input_lines(app);
    match lines.first() {
        Some(&"tap1") => Ok("the tap on the page reached it (title tap1)".to_owned()),
        _ => Err(format!("input lines {lines:?}: want tap1 first")),
    }
}

/// Sub-gate view-tap: the tap on the overlay reached the overlay View and not the page: `overlay` follows `tap1`, and the next page title comes only after the intercept.
fn view_tap(app: &str) -> Result<String, String> {
    let lines = input_lines(app);
    let (t1, o) = (at(&lines, "tap1")?, at(&lines, "overlay")?);
    if o != t1 + 1 {
        return Err(format!(
            "input lines {lines:?}: want overlay right after tap1"
        ));
    }
    if lines.get(o + 1).is_some_and(|l| l.starts_with("tap")) {
        return Err(format!(
            "input lines {lines:?}: the overlay's tap also reached the page"
        ));
    }
    Ok("the tap on the overlay reached the View only".to_owned())
}

/// Sub-gate intercept: the drag on the page was intercepted by the WebView's parent, the divergence counted once, and the drag's release did not click the page.
fn intercept(app: &str) -> Result<String, String> {
    let lines = input_lines(app);
    let (i, d) = (at(&lines, "intercepted")?, at(&lines, "divergence")?);
    if d < i {
        return Err(format!(
            "input lines {lines:?}: divergence before the intercept"
        ));
    }
    if lines[i..d].iter().any(|l| l.starts_with("tap")) {
        return Err(format!(
            "input lines {lines:?}: the intercepted drag clicked the page"
        ));
    }
    Ok(format!(
        "ACTION_CANCEL after the page's press: `{INTERCEPT_COUNTER}` counted"
    ))
}

/// Sub-gate after-intercept: a tap on the page after the intercept reaches it (title tap2), the last input line: the page is not stuck.
fn after_intercept(app: &str) -> Result<String, String> {
    let lines = input_lines(app);
    let i = at(&lines, "intercepted")?;
    match lines.last() {
        Some(&"tap2") if at(&lines, "tap2")? > i => {
            Ok("the next tap reached the page (title tap2)".to_owned())
        }
        _ => Err(format!(
            "input lines {lines:?}: want tap2 last, after the intercept"
        )),
    }
}

/// One click at `(x, y)` (surface-local, logical): move there, press, release.
fn click(proxy: &Proxy, (x, y): (f64, f64)) -> Result<(), String> {
    widgets::inject(
        proxy,
        vec![
            PointerAction::Motion { x, y },
            widgets::press(true),
            widgets::press(false),
        ],
    )
}

/// The input part of the probe: tap the page, tap the overlay, drag on the page (the parent intercepts), tap the page again; each waits for its line (a missing line is the sub-gate's failure).
fn drive_input(proxy: &Proxy, app_log: &Path, absent: &mut Vec<Budget>) -> Result<(), String> {
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let l = layout(&text)?;
    let (ox, oy) = super::content_origin(&text)?;
    // window pixels -> surface (scale 1 on the gate output)
    let s = |x: u32, y: u32| (f64::from(x) + f64::from(ox), f64::from(y) + f64::from(oy));
    // on the page, right of the overlay
    let page = s(l.web.right - 50, l.web.bottom - 50);
    let overlay = s(
        (l.over.left + l.over.right) / 2,
        (l.over.top + l.over.bottom) / 2,
    );
    let (dx, dy) = (l.web.right - 100, l.web.top + 20);
    widgets::inject(
        proxy,
        vec![PointerAction::Enter {
            x: page.0,
            y: page.1,
        }],
    )?;
    click(proxy, page)?;
    widgets::wait_until(
        "tap1",
        app_log,
        INPUT_WAIT,
        |t| t.contains("wv title tap1"),
        absent,
    );
    click(proxy, overlay)?;
    widgets::wait_until(
        "overlay-tap",
        app_log,
        INPUT_WAIT,
        |t| t.contains(OVERLAY_TAP),
        absent,
    );
    let start = s(dx, dy);
    widgets::inject(
        proxy,
        vec![
            PointerAction::Motion {
                x: start.0,
                y: start.1,
            },
            widgets::press(true),
        ],
    )?;
    for step in 1..=DRAG_STEPS {
        std::thread::sleep(std::time::Duration::from_millis(DRAG_STEP_MS));
        let p = s(dx + step * DRAG_STEP_PX, dy);
        widgets::inject(proxy, vec![PointerAction::Motion { x: p.0, y: p.1 }])?;
    }
    std::thread::sleep(std::time::Duration::from_millis(DRAG_STEP_MS));
    widgets::inject(proxy, vec![widgets::press(false)])?;
    widgets::wait_until(
        "intercepted",
        app_log,
        INPUT_WAIT,
        |t| t.contains(INTERCEPTED),
        absent,
    );
    click(proxy, page)?;
    widgets::wait_until(
        "tap2",
        app_log,
        INPUT_WAIT,
        |t| t.contains("wv title tap2"),
        absent,
    );
    // the page has the focus (clicked): Esc its handler takes, then Esc it leaves
    let esc = || -> Result<(), String> {
        proxy.inject_key(KEY_ESC, true).map_err(|e| e.to_string())?;
        proxy.inject_key(KEY_ESC, false).map_err(|e| e.to_string())
    };
    esc()?;
    widgets::wait_until(
        "esc-prevented",
        app_log,
        INPUT_WAIT,
        |t| t.contains(ESC_PREVENTED),
        absent,
    );
    std::thread::sleep(ESC_SETTLE);
    esc()?;
    widgets::wait_until(
        "esc-left",
        app_log,
        INPUT_WAIT,
        |t| t.contains(ESC_LEFT),
        absent,
    );
    // a back (esc-back on) comes after the title; off, the settle shows none came
    widgets::wait_until(
        "back-settle",
        app_log,
        ESC_SETTLE,
        |t| t.contains(BACK_LINE),
        absent,
    );
    Ok(())
}

/// The fixture's `key=value` rectangle on a popup line (the first popup line that has the key).
fn popup_rect(text: &str, key: &str) -> Result<Rect, String> {
    text.lines()
        .filter(|l| l.contains(POPUP))
        .find_map(|l| word(l, key).and_then(Rect::parse))
        .ok_or_else(|| format!("no {key} on a `wv popup` line"))
}

/// Pixels of `r` (window px) in an RGBA picture of `size` that are not `want`.
fn solid(size: (u32, u32), rgba: &[u8], r: Rect, want: [u8; 4]) -> Result<usize, String> {
    if r.right > size.0 || r.bottom > size.1 {
        return Err(format!(
            "{r:?} is outside the {}x{} picture",
            size.0, size.1
        ));
    }
    let mut differ = 0;
    for y in r.top..r.bottom {
        for x in r.left..r.right {
            let i = (y as usize * size.0 as usize + x as usize) * 4;
            if rgba.get(i..i + 4) != Some(&want[..]) {
                differ += 1;
            }
        }
    }
    Ok(differ)
}

/// Sub-gate create-window: the fixture's summary after one real click on the opener's anchor and one on the adopted child's target. One create with gesture true; the child attached before
/// its transport was sent; its UA the literal; one injection marker (the child's bridge report), none from the opener; one tap. The child's rectangle, sampled after adoption, is the literal colour.
fn popup_check(app: &str, pictures: &Mutex<capture::Seen>) -> Result<String, String> {
    if let Some(name) = app
        .lines()
        .find_map(|l| l.find(POPUP_FAILED).map(|i| &l[i + POPUP_FAILED.len()..]))
    {
        return Err(format!("the fixture failed its `{name}` assertion"));
    }
    let Some(line) = app.lines().find(|l| l.contains(POPUP_SUMMARY)) else {
        return Err(format!(
            "no `wv popup summary` line: the popup never reached the child's tap (opener before the click: {})",
            anchor_before_click(app, pictures)
        ));
    };
    let want = [
        ("createCount", "1"),
        ("gesture", "true"),
        ("attachedBeforeSend", "true"),
        ("childUa", UA),
        ("openerIsNull", "true"),
        ("bridgeCount", "1"),
        ("openerMarks", "0"),
        ("childTapCount", "1"),
    ];
    let bad: Vec<String> = want
        .iter()
        .filter(|(k, v)| word(line, k) != Some(*v))
        .map(|(k, v)| format!("{k}={} (want {v})", word(line, k).unwrap_or("-")))
        .collect();
    if !bad.is_empty() {
        return Err(bad.join(", "));
    }
    let request = app
        .lines()
        .find(|l| l.contains(POPUP_REQUEST))
        .ok_or("no `wv popup request /popup` line: the child's request never reached the server")?;
    if !request.ends_with(&format!("ua={UA}")) {
        return Err(format!(
            "the child's first request: {request}; want ua={UA}"
        ));
    }
    let anchor = popup_rect(app, "anchorBounds")?;
    let opener = capture::picture(pictures, 1)?;
    let at = (
        (anchor.left + anchor.right) / 2,
        (anchor.top + anchor.bottom) / 2,
    );
    let shown = solid(
        opener.size,
        &opener.rgba,
        Rect {
            left: at.0,
            top: at.1,
            right: at.0 + 1,
            bottom: at.1 + 1,
        },
        ANCHOR,
    )?;
    if shown != 0 {
        return Err(format!(
            "the anchor is not on screen before the click: {at:?} is not {ANCHOR:?}"
        ));
    }
    let child = popup_rect(app, "childBounds")?;
    let shot = capture::picture(pictures, 2)?;
    let differ = solid(shot.size, &shot.rgba, child, CHILD)?;
    if differ != 0 {
        return Err(format!(
            "{differ} pixels of the child's rectangle {child:?} are not {CHILD:?}"
        ));
    }
    Ok(format!(
        "one create (gesture true), attached before send, UA {UA}, one injection marker and none on the opener, one tap; the child's rectangle is {CHILD:?} after adoption"
    ))
}

/// Sub-gate create-script-gesture: the window.open that evaluateJavascript started (popups enabled) reached onCreateWindow with gesture false, as AOSP reports a script-driven open (the
/// `WebViewClientTest` evaluateJavascript click's hasGesture is false); the fixture refused it, so it is the second create.
fn script_check(app: &str) -> Result<String, String> {
    let line = app
        .lines()
        .find(|l| l.contains(POPUP_SCRIPT))
        .ok_or("no `wv popup script-open` line: the evaluateJavascript open was not reported")?;
    if word(line, "gesture") == Some("false") && word(line, "creates") == Some("2") {
        Ok("window.open from evaluateJavascript: onCreateWindow gesture false".to_owned())
    } else {
        Err(format!("{line}: want gesture=false creates=2"))
    }
}

/// The popup phase, after the input cases: a real click on the opener's anchor (the one create), the child's ready line and, after its paint settles, the picture the sub-gate samples
/// (index 1), a real click on the child's target (its bridge reports the tap), then the fixture's script open. A missing fixture line is the sub-gate's failure, not the probe's.
fn drive_popup(
    proxy: &Proxy,
    app_log: &Path,
    probe: &capture::Probe,
    absent: &mut Vec<Budget>,
) -> Result<(), String> {
    if !widgets::wait_until(
        "popup-opener",
        app_log,
        POPUP_WAIT,
        |t| t.contains(POPUP_OPENER_READY),
        absent,
    ) {
        return Ok(());
    }
    std::thread::sleep(PAINT_SETTLE);
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let (ox, oy) = super::content_origin(&text)?;
    // the rectangle's centre in surface coordinates (window pixels, scale 1 on the gate output, as drive_input)
    let centre = |r: Rect| {
        (
            f64::from((r.left + r.right) / 2) + f64::from(ox),
            f64::from((r.top + r.bottom) / 2) + f64::from(oy),
        )
    };
    let anchor_rect = popup_rect(&text, "anchorBounds")?;
    let anchor = centre(anchor_rect);
    // the opener as presented before the click (picture index 1): create-window judges the anchor's colour at its centre
    probe.record_settled();
    widgets::inject(
        proxy,
        vec![PointerAction::Enter {
            x: anchor.0,
            y: anchor.1,
        }],
    )?;
    click(proxy, anchor)?;
    if !widgets::wait_until(
        "popup-child",
        app_log,
        POPUP_WAIT,
        |t| t.contains(POPUP_CHILD_READY),
        absent,
    ) {
        return Ok(());
    }
    std::thread::sleep(PAINT_SETTLE);
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let child = popup_rect(&text, "childBounds")?;
    probe.record_settled();
    click(proxy, centre(child))?;
    widgets::wait_until(
        "popup-summary",
        app_log,
        POPUP_WAIT,
        |t| t.contains(POPUP_SUMMARY) || t.contains(POPUP_FAILED),
        absent,
    );
    widgets::wait_until(
        "popup-script",
        app_log,
        POPUP_WAIT,
        |t| t.contains(POPUP_SCRIPT) || t.contains(POPUP_FAILED),
        absent,
    );
    Ok(())
}

/// The probe: the window's configure is acked, the fixture laid out and its page loaded (or the fixture said it has no WebView), WebKit's paint settles, the web processes under `atld` are
/// probed ([`probe_web_processes`]), then one settled picture and a ping, then the input ([`drive_input`]).
pub fn drive(
    proxy: Proxy,
    app_log: &Path,
    probe: &capture::Probe,
    atld: u32,
) -> Result<Liveness, Miss> {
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
    // a missing page is the readback's failure (the break), not the probe's: a fixture without a WebView said so in onCreate, before its layout line, and has no load to wait for
    let no_webview = std::fs::read_to_string(app_log).is_ok_and(|l| l.contains(NO_WEBVIEW));
    let mut absent = Vec::new();
    // the load's line is optional: without it the paint settle and the web-process probe are skipped, and the page checks judge the log
    let loaded = !no_webview
        && match within(&Wait::log(
            "loaded",
            "the page never loaded",
            ACK_WAIT,
            app_log,
            &|t: &str| t.contains(LOADED),
        )) {
            Ok(seen) => seen_at(seen, &mut absent).is_some(),
            Err(_) => false,
        };
    if loaded {
        std::thread::sleep(PAINT_SETTLE);
    }
    // while the page is up: WebKit keeps its web process for the WebView's life
    let web_processes = loaded.then(|| probe_web_processes(atld));
    probe.record_settled();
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
    let mut renderer = None;
    if !no_webview {
        // drive_input and drive_popup read the content origin: the window is presented first
        super::await_presented(app_log)?;
        drive_input(&proxy, app_log, &mut absent)?;
        drive_popup(&proxy, app_log, probe, &mut absent)?;
        renderer = Some(drive_renderer(&proxy, app_log, atld, &mut absent)?);
    }
    Ok(Liveness {
        answered,
        web_processes,
        renderer,
        absent,
        ..Liveness::default()
    })
}

/// WebKit's web process as the kernel names it (`comm`: WebKitWebProcess cut to 15 bytes).
const WEB_COMM: &str = "WebKitWebProces";

/// One web process's confinement (atl-broker plan_of, Profile::WebProcess: no nested user namespaces, a network namespace of its own), probed from the gate while the page was loaded.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WebProcess {
    pub pid: u32,
    /// `unshare --user` inside its user namespace ([`userns_probe`]): Ok = refused for its `max_user_namespaces` of 0.
    pub userns: Result<String, String>,
    /// The interfaces of its network namespace (`/proc/<pid>/net/dev`).
    pub net: Result<Vec<String>, String>,
    /// Its main thread's nice.
    pub nice: Result<i32, String>,
}

/// Every [`WEB_COMM`] process under `atld`.
fn web_pids(atld: u32) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|c| c.trim_end() == WEB_COMM)
        })
        .filter(|&pid| super::descends_from(pid, atld))
        .collect()
}

/// [`web_pids`], each probed for its confinement.
pub(super) fn probe_web_processes(atld: u32) -> Vec<WebProcess> {
    web_pids(atld)
        .into_iter()
        .map(|pid| WebProcess {
            pid,
            userns: userns_probe(pid),
            net: interfaces(pid),
            nice: rustix::process::getpriority_process(rustix::process::Pid::from_raw(
                pid.cast_signed(),
            ))
            .map_err(|e| format!("getpriority: {e}")),
        })
        .collect()
}

/// The web processes' main-thread nices at one step of the covering rule (atl-webview-linux `report_covers`, atl-broker `web_nice`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NiceAt {
    pub step: String,
    pub nices: Vec<i32>,
}

/// The nice of web processes nobody covers the window with.
pub(super) const SMALL_PAGE_NICE: i32 = 10;
/// A covering verdict's way to the web processes (a frame, the report, the broker's syscalls); generous for a loaded host.
const NICE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a verdict expected to stay gets to change wrongly before it is read: many frames.
const NICE_STILL: std::time::Duration = std::time::Duration::from_secs(1);

/// The nice of web processes whose page covers the window, from the rule: normal where this process's RLIMIT_NICE (atld's too) allows the way back.
pub(super) fn covering_nice() -> i32 {
    if atl_thread_tier::granted() >= 20 {
        0
    } else {
        SMALL_PAGE_NICE
    }
}

fn web_nices(atld: u32) -> Vec<i32> {
    web_pids(atld)
        .into_iter()
        .filter_map(|pid| {
            let pid = rustix::process::Pid::from_raw(pid.cast_signed());
            rustix::process::getpriority_process(pid).ok()
        })
        .collect()
}

/// The nices at `step`. `still`: the verdict is to stay, so read after [`NICE_STILL`]; else read once every process has `want`, or at [`NICE_WAIT`].
pub(super) fn nice_at(atld: u32, step: &str, want: i32, still: bool) -> NiceAt {
    if still {
        std::thread::sleep(NICE_STILL);
    }
    let end = std::time::Instant::now() + NICE_WAIT;
    let nices = loop {
        let n = web_nices(atld);
        let done = !n.is_empty() && n.iter().all(|&x| x == want);
        if still || done || std::time::Instant::now() >= end {
            break n;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    NiceAt {
        step: step.to_owned(),
        nices,
    }
}

/// Every web process had nice `want` at `step`.
pub(super) fn nice_check(
    liveness: &Result<Liveness, String>,
    step: &str,
    want: i32,
) -> Result<String, String> {
    let at = liveness
        .as_ref()
        .map_err(Clone::clone)?
        .web_nice
        .iter()
        .find(|n| n.step == step)
        .ok_or_else(|| format!("step `{step}` was not reached"))?;
    if at.nices.is_empty() || at.nices.iter().any(|&n| n != want) {
        return Err(format!("web process nices {:?}, want {want}", at.nices));
    }
    Ok(format!("web process nices {:?}", at.nices))
}

/// The fixture's renderer-gate lines (Main.java startRendererGate).
const RENDERER_READY: &str = "AtlWindow: wv renderer ready ";
const RENDERER_ARMED: &str = "AtlWindow: wv renderer armed";
const RENDERER_GONE: &str = "AtlWindow: wv renderer gone ";
const RENDERER_RELOADED: &str = "AtlWindow: wv renderer reloaded";
const RENDERER_DESTROYED: &str = "AtlWindow: wv renderer destroyed";
/// Main.java RENDERER_VIEWS.
const RENDERER_VIEWS: usize = 4;
/// After the last view is destroyed, how long the web process may take to exit.
const RENDERER_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// One web process as counted: pid and its PSS in kB (0: unreadable).
pub type Counted = (u32, u64);

/// The web processes under atld at each of the renderer gate's phases; None = the phase was not reached.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Renderer {
    /// Every view of the run alive: the fixture's three and the gate's [`RENDERER_VIEWS`].
    pub shared: Option<Vec<Counted>>,
    /// Those the harness killed (the gate's views alone alive).
    pub killed: Option<Vec<Counted>>,
    /// After one new view loaded.
    pub reloaded: Option<Vec<Counted>>,
    /// After every view was destroyed.
    pub left: Option<Vec<Counted>>,
}

fn counted(atld: u32) -> Vec<Counted> {
    web_pids(atld)
        .into_iter()
        .map(|pid| {
            let pss = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                .ok()
                .and_then(|t| {
                    t.lines().find_map(|l| {
                        l.strip_prefix("Pss:")?
                            .split_whitespace()
                            .next()?
                            .parse()
                            .ok()
                    })
                })
                .unwrap_or(0);
            (pid, pss)
        })
        .collect()
}

/// The renderer gate's phases, one click on the fixture's `next` between them; a missed line ends it, its later phases None.
fn drive_renderer(
    proxy: &Proxy,
    app_log: &Path,
    atld: u32,
    absent: &mut Vec<Budget>,
) -> Result<Renderer, String> {
    let mut r = Renderer::default();
    if !widgets::wait_until(
        "renderer-ready",
        app_log,
        POPUP_WAIT,
        |t| t.contains(RENDERER_READY),
        absent,
    ) {
        return Ok(r);
    }
    std::thread::sleep(PAINT_SETTLE);
    r.shared = Some(counted(atld));
    let text = std::fs::read_to_string(app_log).map_err(|e| e.to_string())?;
    let next = text
        .lines()
        .filter(|l| l.contains(RENDERER_READY))
        .find_map(|l| word(l, "next").and_then(Rect::parse))
        .ok_or("no next on the `wv renderer ready` line")?;
    let (ox, oy) = super::content_origin(&text)?;
    let next = (
        f64::from((next.left + next.right) / 2) + f64::from(ox),
        f64::from((next.top + next.bottom) / 2) + f64::from(oy),
    );
    click(proxy, next)?;
    if !widgets::wait_until(
        "renderer-armed",
        app_log,
        INPUT_WAIT,
        |t| t.contains(RENDERER_ARMED),
        absent,
    ) {
        return Ok(r);
    }
    // the destroyed views release their pages
    std::thread::sleep(PAINT_SETTLE);
    let killed = counted(atld);
    for (pid, _) in &killed {
        std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .map_err(|e| format!("kill {pid}: {e}"))?;
    }
    r.killed = Some(killed);
    if !widgets::wait_until(
        "renderer-gone",
        app_log,
        POPUP_WAIT,
        |t| t.matches(RENDERER_GONE).count() >= RENDERER_VIEWS,
        absent,
    ) {
        return Ok(r);
    }
    click(proxy, next)?;
    if !widgets::wait_until(
        "renderer-reloaded",
        app_log,
        POPUP_WAIT,
        |t| t.contains(RENDERER_RELOADED),
        absent,
    ) {
        return Ok(r);
    }
    r.reloaded = Some(counted(atld));
    click(proxy, next)?;
    if !widgets::wait_until(
        "renderer-destroyed",
        app_log,
        INPUT_WAIT,
        |t| t.contains(RENDERER_DESTROYED),
        absent,
    ) {
        return Ok(r);
    }
    let end = std::time::Instant::now() + RENDERER_EXIT_WAIT;
    let mut left = counted(atld);
    while !left.is_empty() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(100));
        left = counted(atld);
    }
    r.left = Some(left);
    Ok(r)
}

/// `n` processes, their PSS together.
fn tally(p: &[Counted]) -> String {
    format!(
        "{} web process(es), {} MB PSS",
        p.len(),
        p.iter().map(|c| c.1).sum::<u64>() / 1024
    )
}

/// Sub-gate renderer-shared: one web process for all of the app's views, at most that one once all are destroyed (AOSP: one renderer per app).
fn renderer_shared(r: &Renderer) -> Result<String, String> {
    let shared = r
        .shared
        .as_deref()
        .ok_or("the gate's views never came up")?;
    if shared.len() != 1 {
        return Err(format!(
            "{} with {} views alive, want 1",
            tally(shared),
            RENDERER_VIEWS + 3
        ));
    }
    let left = r
        .left
        .as_deref()
        .ok_or("the views were never all destroyed")?;
    // WebKit may keep the last process for the next view: one, however many views there were
    if left.len() > 1 {
        return Err(format!("{} after every view was destroyed", tally(left)));
    }
    let kept = match (left, r.reloaded.as_deref()) {
        ([], _) => "none".to_owned(),
        ([(pid, _)], Some([(last, _)])) if pid == last => {
            format!("the last one kept: {}", tally(left))
        }
        _ => format!("one other kept: {}", tally(left)),
    };
    Ok(format!(
        "{} with {} views alive; after all were destroyed {kept}",
        tally(shared),
        RENDERER_VIEWS + 3
    ))
}

/// Sub-gate renderer-gone: the killed process is told to each view once (`didCrash`), and a new view's load starts one new process.
fn renderer_gone(app: &str, r: &Renderer) -> Result<String, String> {
    for view in 0..RENDERER_VIEWS {
        let line = format!("{RENDERER_GONE}view={view} crashed=true");
        let n = app.matches(&line).count();
        if n != 1 {
            return Err(format!("{n} `{line}` lines, want 1"));
        }
    }
    let killed = r.killed.as_deref().ok_or("nothing was killed")?;
    let new = r.reloaded.as_deref().ok_or("the new view never loaded")?;
    match new {
        [(pid, _)] if killed.iter().all(|(k, _)| k != pid) => Ok(format!(
            "{RENDERER_VIEWS} views told once, then a new view's load started pid {pid}"
        )),
        _ => Err(format!(
            "after the reload {new:?}, want one process other than {killed:?}"
        )),
    }
}

/// Sub-gate renderer-isolation: view 0's JavaScript interface is in no other view's page, though they share its process, and a view's JavaScript switch stays its own.
fn renderer_isolation(app: &str) -> Result<String, String> {
    const WANT: &str = "secret-object|secret-undefined|secret-undefined|nojs";
    let titles = app
        .lines()
        .filter(|l| l.contains(RENDERER_READY))
        .find_map(|l| word(l, "titles"))
        .ok_or("no titles on a `wv renderer ready` line")?;
    if titles == WANT {
        Ok(format!("page titles {titles}"))
    } else {
        Err(format!("page titles {titles}, want {WANT}"))
    }
}

/// util-linux unshare's line for ENOSPC: the user namespace's `max_user_namespaces` (or an ancestor's) is reached; the web plan writes 0.
const USERNS_REFUSED: &str = "unshare failed: No space left on device";

/// `nsenter --user=<its userns> --preserve-credentials unshare --user true`: this uid owns the run's namespaces, so the join is allowed; the refusal must be unshare's own line, which shows
/// the join happened (a refused join would pass for a refused unshare otherwise).
fn userns_probe(pid: u32) -> Result<String, String> {
    let out = std::process::Command::new("nsenter")
        .arg(format!("--user=/proc/{pid}/ns/user"))
        .args(["--preserve-credentials", "unshare", "--user", "true"])
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("running nsenter: {e}"))?;
    let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if out.status.success() {
        Err("unshare --user made a user namespace inside it".to_owned())
    } else if err.contains(USERNS_REFUSED) {
        Ok(format!("unshare --user refused ({USERNS_REFUSED})"))
    } else {
        Err(format!("{}, want {USERNS_REFUSED:?}: {err}", out.status))
    }
}

/// The interface names of `pid`'s network namespace.
fn interfaces(pid: u32) -> Result<Vec<String>, String> {
    let path = format!("/proc/{pid}/net/dev");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    // two header lines, then `<name>: <counters>`
    Ok(text
        .lines()
        .skip(2)
        .filter_map(|l| Some(l.split_once(':')?.0.trim().to_owned()))
        .collect())
}

/// Sub-gates web-process-cannot-unshare-user / web-process-has-loopback-only: `row` holds for every web process the probe found, and it found one.
fn confinement(
    liveness: &Result<Liveness, String>,
    row: fn(&WebProcess) -> Result<String, String>,
) -> Result<String, String> {
    let found = match liveness {
        Ok(l) => l
            .web_processes
            .as_ref()
            .ok_or_else(|| "not probed: the page never loaded".to_owned())?,
        Err(e) => return Err(e.clone()),
    };
    if found.is_empty() {
        return Err(format!(
            "no {WEB_COMM} under atld while the page was loaded"
        ));
    }
    found
        .iter()
        .map(|w| {
            row(w)
                .map(|d| format!("pid {}: {d}", w.pid))
                .map_err(|e| format!("pid {}: {e}", w.pid))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|v| v.join("; "))
}

fn cannot_unshare_user(w: &WebProcess) -> Result<String, String> {
    w.userns.clone()
}

/// A web process is never the foreground app's own: born at the background nice (atl-broker plan_of).
fn born_background(w: &WebProcess) -> Result<String, String> {
    let want = atl_broker::THREAD_PRIORITY_BACKGROUND;
    match &w.nice {
        Ok(n) if *n == want => Ok(format!("nice {n}")),
        Ok(n) => Err(format!("nice {n}, want {want}")),
        Err(e) => Err(e.clone()),
    }
}

fn loopback_only(w: &WebProcess) -> Result<String, String> {
    match &w.net {
        Ok(n) if n == &["lo"] => Ok("interfaces: lo".to_owned()),
        Ok(n) => Err(format!("interfaces {n:?}, want only lo")),
        Err(e) => Err(e.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The input sub `name` ruled with one absent `wait`, starved (490 of each 500 ms stalled) or quiet: (undecided, judged red). create-window's check is the log-only part (`POPUP_FAILED` -> Err).
    fn input_ruled(
        app: &str,
        esc_back: bool,
        name: &str,
        wait: &str,
        starved: bool,
    ) -> (bool, bool) {
        use crate::starvation::samples::load;
        use crate::window::tests::{absent, ruled};
        let missed = Ok(Liveness {
            absent: vec![absent(wait, Some(100))],
            ..Liveness::default()
        });
        let create_window = |a: &str| {
            if a.contains(POPUP_FAILED) {
                Err("failed".to_owned())
            } else {
                Err("no summary".to_owned())
            }
        };
        let t = input_timed(app, &missed, esc_back, create_window)
            .into_iter()
            .find(|t| t.sub.0 == name)
            .expect("a timed input sub");
        let samples = if starved {
            load(490, 5, 500)
        } else {
            load(10, 5, 10)
        };
        ruled(t, Some(&samples))
    }

    #[test]
    fn a_missing_tap_on_a_starved_host_is_undecided() {
        assert_eq!(
            input_ruled("", false, "page-tap", "tap1", true),
            (true, false)
        );
        assert_eq!(
            input_ruled("", false, "page-tap", "tap1", false),
            (false, true)
        );
    }

    /// esc-back off: a back that came is a failure no absence explains (the settle's absence is the pass), starved or not.
    #[test]
    fn an_esc_back_off_absence_is_never_excused() {
        let backed = format!("{BACK_LINE}\n");
        assert_eq!(
            input_ruled(&backed, false, "esc-back", "back-settle", true),
            (false, true)
        );
        // on, with no back: the settle's absence is the failure's cause
        assert_eq!(
            input_ruled("", true, "esc-back", "back-settle", true),
            (true, false)
        );
    }

    /// The fixture's named assertion ended its wait: an answer, so create-window stays judged (M79 webview-create-window).
    #[test]
    fn a_failed_popup_is_judged() {
        let failed = format!(
            "{POPUP_OPENER_READY}\n{POPUP_CHILD_READY}\n{POPUP_FAILED}c1 callback: timed out\n"
        );
        assert_eq!(
            input_ruled(&failed, false, "create-window", "popup-summary", true),
            (false, true)
        );
        let missing = format!("{POPUP_OPENER_READY}\n{POPUP_CHILD_READY}\n");
        assert_eq!(
            input_ruled(&missing, false, "create-window", "popup-summary", true),
            (true, false)
        );
    }

    const LINE: &str = "1.0 I AtlWindow: wv layout window=8x4 web=1,0,6,3 over=4,1,7,2\n";

    fn at(p: &[u8], x: usize, y: usize) -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [p[i], p[i + 1], p[i + 2], p[i + 3]]
    }

    /// The confinement sub-gates on hand-made probes: a refused unshare and lo alone pass; a made userns, a second interface, no web process and no probe each fail.
    #[test]
    fn confinement_by_hand() {
        let web = |userns: Result<String, String>, net: &[&str]| WebProcess {
            pid: 7,
            userns,
            net: Ok(net.iter().map(|s| (*s).to_owned()).collect()),
            nice: Ok(if net.len() == 1 { 10 } else { 0 }),
        };
        let live = |w: Option<Vec<WebProcess>>| {
            Ok(Liveness {
                web_processes: w,
                ..Liveness::default()
            })
        };
        let ok = live(Some(vec![web(Ok("refused".into()), &["lo"])]));
        assert!(confinement(&ok, cannot_unshare_user).is_ok());
        assert!(confinement(&ok, loopback_only).is_ok());
        assert!(confinement(&ok, born_background).is_ok());
        let loose = live(Some(vec![web(Err("made one".into()), &["lo", "eth0"])]));
        assert!(confinement(&loose, cannot_unshare_user).is_err());
        assert!(confinement(&loose, loopback_only).is_err());
        assert!(confinement(&loose, born_background).is_err());
        assert!(confinement(&live(Some(vec![])), loopback_only).is_err());
        assert!(confinement(&live(None), cannot_unshare_user).is_err());
    }

    /// The input sub-gates on hand-written logs: the expected order passes; the overlay's tap leaking to the page, a clicking drag, and no second page tap each fail.
    #[test]
    fn input_sub_gates_by_hand() {
        let ok = "x AtlWindow: wv title data:text/html,x\nx AtlWindow: wv title tap1\nx AtlWindow: wv overlay tap\nx AtlWindow: wv intercepted\n\
                  diag: first divergence webview.input.intercept-no-cancel 1 at=1\nx AtlWindow: wv title tap2\n";
        assert!(
            page_tap(ok).is_ok()
                && view_tap(ok).is_ok()
                && intercept(ok).is_ok()
                && after_intercept(ok).is_ok()
        );
        let leaked =
            "x AtlWindow: wv title tap1\nx AtlWindow: wv overlay tap\nx AtlWindow: wv title tap2\n";
        assert!(view_tap(leaked).is_err());
        let clicked = "x AtlWindow: wv title tap1\nx AtlWindow: wv overlay tap\nx AtlWindow: wv intercepted\nx AtlWindow: wv title tap2\n\
                       diag: first divergence webview.input.intercept-no-cancel 1 at=1\n";
        assert!(intercept(clicked).is_err());
        let stuck = "x AtlWindow: wv title tap1\nx AtlWindow: wv overlay tap\nx AtlWindow: wv intercepted\n\
                     diag: first divergence webview.input.intercept-no-cancel 1 at=1\n";
        assert!(after_intercept(stuck).is_err());
        // the Esc titles after tap2 leave the tap sub-gates alone
        let keys = format!(
            "{ok}x AtlWindow: wv title key1Escape-prevented\nx AtlWindow: wv title key2Escape\n"
        );
        assert!(after_intercept(&keys).is_ok());
    }

    /// provider-api on hand-written lines: the maintainer's crash shape (resumeTimers refused) fails, AOSP's answers pass, a wrong answer fails.
    #[test]
    fn provider_api_by_hand() {
        let threw = "x AtlWindow: wv api threw java.lang.UnsupportedOperationException: WebViewProvider.resumeTimers\n";
        assert!(provider_api(threw).is_err());
        let ok = "x AtlWindow: wv api ok progress=100 url=data:text/html,x original=data:text/html,x js=true hit=0 state=null\n";
        assert!(provider_api(ok).is_ok());
        assert!(provider_api(&ok.replace("original=data:text/html,x", "original=null")).is_err());
        assert!(provider_api("").is_err());
    }

    /// off-thread: Chromium's exception at the call and working settings pass; no line (an abort), an answer, or a settings failure fail.
    #[test]
    fn off_thread_by_hand() {
        let ok = "x AtlWindow: wv offthread url=java.lang.IllegalStateException settings=ok\n";
        assert!(off_thread(ok).is_ok());
        assert!(off_thread("").is_err());
        assert!(off_thread("x AtlWindow: wv offthread url=data:text/html settings=ok\n").is_err());
        assert!(
            off_thread(&ok.replace("settings=ok", "settings=java.lang.RuntimeException")).is_err()
        );
    }

    /// The Esc sub-gates on hand-written logs: handled Esc no back, left Esc one back after it (esc-back on) or none (off); a duplicate key, an early back or a missing back fail.
    #[test]
    fn esc_sub_gates_by_hand() {
        let t = |s: &str| format!("x AtlWindow: wv title {s}\n");
        let back = "x AtlWindow: wv back\n";
        let on = format!("{}{}{back}", t("key1Escape-prevented"), t("key2Escape"));
        assert!(esc_handled(&on).is_ok() && esc_back_check(&on, true).is_ok());
        assert!(esc_back_check(&on, false).is_err());
        let off = format!("{}{}", t("key1Escape-prevented"), t("key2Escape"));
        assert!(esc_handled(&off).is_ok() && esc_back_check(&off, false).is_ok());
        assert_eq!(
            esc_back_check(&off, true),
            Err("no back after the unhandled Esc".to_owned())
        );
        // WebKit's put-back published again: the page sees the second Esc twice
        let dup = format!("{off}{}{back}", t("key3Escape"));
        assert!(esc_handled(&dup).is_err());
        let early = format!("{}{back}{}", t("key1Escape-prevented"), t("key2Escape"));
        assert!(esc_handled(&early).is_err() && esc_back_check(&early, true).is_err());
    }

    /// The picture by hand on a small layout: window, page, overlay over the page and past its edge.
    #[test]
    fn picture_by_hand() {
        let l = layout(LINE).expect("layout");
        let p = picture(&l, ALL);
        assert_eq!(at(&p, 0, 0), WINDOW);
        assert_eq!(at(&p, 1, 0), PAGE);
        assert_eq!(at(&p, 4, 1), OVERLAY);
        assert_eq!(at(&p, 6, 1), OVERLAY);
        assert_eq!(at(&p, 6, 0), WINDOW);
        assert_eq!(at(&p, 2, 3), WINDOW);
        let no_page = picture(&l, Rules { page: false, ..ALL });
        assert_eq!(at(&no_page, 1, 0), BACKGROUND);
        let under = picture(
            &l,
            Rules {
                overlay_above: false,
                ..ALL
            },
        );
        assert_eq!(at(&under, 4, 1), PAGE);
        assert_eq!(at(&under, 6, 1), OVERLAY);
        assert!(controls(LINE).is_ok());
    }
}
