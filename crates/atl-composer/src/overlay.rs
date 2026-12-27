// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop debug overlay (req:92, plan debug-overlay.md S2 to S5): fps, render size against the window, the window's scale, the refused frames, the app's cpu, memory and gpu use, the path the GLES driver renders on, and the sensors in use, drawn by the window outside the app's surfaces (`Window::set_overlay`).
//! The rows are a function of the last closed [`Second`] and its age, of the last [`Usage`], of the driver's last report (atl-egl-host report.rs), of the window's last painted import tiers and of the services' last sensor answer and its age; ui_window.rs owns the window, the time, the refresh and the reads (usage.rs).
//! The chord (Right Shift + F12) is recognised here, in the input thread, and swallowed before dispatch.

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use atl_egl_host::report::{self, Destination, DriverReport, Lookup, WindowTier};
use atl_gralloc::node::is_software_renderer;
use atl_platform_ui::{Imports, OverlayRow};
use atl_services_types::compositor_registry::{AccelerometerSource, OverlayMode, SensorStatus};
use atl_services_types::display_model::DENSITY_DEFAULT;

use crate::frame_rate::{PERIOD_NS, Second};
use crate::tilt::SharedTilt;
use crate::usage::{self, Baselines, Gpu, Rate, Reading, Usage};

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

/// The rows at `now` for a window of content scale `scale`, from the last closed window (None: none closed yet) and the last usage reading.
/// The scale is dpi / DENSITY_DEFAULT (start.rs `window_scale`), so the dpi row is the scale back in dpi.
pub fn rows_at(last: Option<&Closed>, now: Instant, scale: f64, usage: &Usage) -> Vec<OverlayRow> {
    let mut rows = match last {
        None => vec![row("fps", "waiting for frames".to_owned())],
        Some(closed) => frame_rows(closed, now, scale),
    };
    rows.extend(usage_rows(usage));
    rows
}

const WAITING: &str = "waiting for a sample";
const GONE: &str = "n/a (process gone)";
const REFUSED: &str = "n/a (counter went back)";

/// The usage rows (usage.rs): cpu, memory, gpu. A `n/a` names its reason; a GPU engine that did not move is left out, and nothing moved reads `idle`.
fn usage_rows(usage: &Usage) -> Vec<OverlayRow> {
    let (cpu, memory, gpu) = match usage {
        Usage::Waiting => (WAITING.to_owned(), WAITING.to_owned(), WAITING.to_owned()),
        Usage::Gone => (GONE.to_owned(), GONE.to_owned(), GONE.to_owned()),
        Usage::Read {
            cpu,
            rss_bytes,
            gpu,
        } => (
            cpu_text(*cpu),
            format!("{} MiB RSS", rss_bytes >> 20),
            gpu_text(gpu),
        ),
    };
    vec![row("cpu", cpu), row("memory", memory), row("gpu", gpu)]
}

fn cpu_text(rate: Rate) -> String {
    match rate {
        Rate::Pct(p) => format!("{p:.0}% of one core"),
        Rate::Waiting => WAITING.to_owned(),
        Rate::Refused => REFUSED.to_owned(),
    }
}

fn gpu_text(gpu: &Gpu) -> String {
    match gpu {
        Gpu::NoFd => "n/a (no DRM fdinfo in this process)".to_owned(),
        Gpu::NoEngines => "n/a (no drm-engine keys with a client id)".to_owned(),
        Gpu::Engines(engines) => {
            let mut parts = Vec::new();
            let mut waiting = false;
            for e in engines {
                match e.rate {
                    Rate::Pct(p) if p > 0.0 => {
                        parts.push(format!("{} {} on {}", e.engine, percent_text(p), e.device));
                    }
                    Rate::Pct(_) => {}
                    Rate::Refused => parts.push(format!("{} {REFUSED} on {}", e.engine, e.device)),
                    Rate::Waiting => waiting = true,
                }
            }
            if !parts.is_empty() {
                parts.join(", ")
            } else if waiting {
                WAITING.to_owned()
            } else {
                "idle".to_owned()
            }
        }
    }
}

/// A moved percentage: below 0.5 reads `<1%`, not `0%`.
fn percent_text(p: f64) -> String {
    if p < 0.5 {
        "<1%".to_owned()
    } else {
        format!("{p:.0}%")
    }
}

/// No GLES context has been current: the driver not loaded, or loaded and still without one.
const NONE_YET: &str = "none yet";

/// The GLES path, from the driver's report: the API with whether it renders in software, and `GL_RENDERER`; the device; how frames reach the window; the orientation tier when it is the slower one. A fact the driver has not found yet is said so, never guessed.
fn gl_rows(gl: &Lookup) -> Vec<OverlayRow> {
    match gl {
        Lookup::NotLoaded => vec![row("renderer", NONE_YET.to_owned())],
        Lookup::Incompatible => vec![row(
            "renderer",
            "n/a (the GL driver is from another build)".to_owned(),
        )],
        Lookup::Report(r) => driver_rows(r),
    }
}

fn driver_rows(r: &DriverReport) -> Vec<OverlayRow> {
    if r.failed() {
        return vec![row("renderer", "n/a (no host EGL device)".to_owned())];
    }
    let Some(name) = r.renderer() else {
        return vec![row("renderer", NONE_YET.to_owned())];
    };
    let kind = if is_software_renderer(name) {
        "software"
    } else {
        "hardware"
    };
    let mut rows = vec![row("renderer", format!("OpenGL ES ({kind}): {name}"))];
    if let Some(device) = r.device() {
        rows.push(row("device", device.to_owned()));
    }
    let buffer = match r.buffer_tier() {
        None => "no window buffer yet".to_owned(),
        Some((Destination::Import, _)) => "GPU import".to_owned(),
        Some((Destination::Readback, why)) => match r.readback() {
            None => format!("readback ({why})"),
            Some(p) => format!(
                "readback ({why}), read {:.1} ms/frame",
                p.read_mean_us as f64 / 1e3
            ),
        },
    };
    rows.push(row("buffer", buffer));
    if let Some((WindowTier::Blit, why)) = r.window_tier() {
        rows.push(row("orientation", format!("blit ({why})")));
    }
    rows
}

/// How the window drew the app's buffers: the tier of each, the slowest first, a count when there are several (`x2`). None before a frame with a buffer: `NONE_YET`.
fn import_row(imports: Option<Imports>) -> OverlayRow {
    let text = match imports {
        None => NONE_YET.to_owned(),
        Some(counts) => [
            ("CPU copy", counts.memory),
            ("GL draw", counts.gl),
            ("GTK dmabuf", counts.dmabuf),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(name, n)| {
            if n == 1 {
                name.to_owned()
            } else {
                format!("{name} x{n}")
            }
        })
        .collect::<Vec<_>>()
        .join(", "),
    };
    row("gtk import", text)
}

/// The report of this process's GLES driver, at the path AOSP's libEGL loads it by.
pub fn gl_driver() -> Lookup {
    report::read(
        &PathBuf::from(atl_android_paths::VENDOR_EGL).join(atl_android_paths::GL_DRIVER_EGL),
    )
}

/// What the services last answered about their sensors (SENSOR_STATUS), or why they did not, with this process's tilt angle then; `since`: that answer's time, the show's before the first.
#[derive(Debug, Default)]
struct Sensors {
    answer: Option<Result<Vec<SensorStatus>, String>>,
    tilt_deg: Option<f32>,
    since: Option<Instant>,
}

/// One row per sensor some app has enabled (all apps of the session together), else one row saying why there is none. An answer two windows old is none: a call to the services has no timeout.
fn sensor_rows(sensors: &Sensors, now: Instant) -> Vec<OverlayRow> {
    let note = |text: String| vec![row("sensors", text)];
    if sensors
        .since
        .is_some_and(|at| now.saturating_duration_since(at) >= window_length(IDLE_WINDOWS))
    {
        return note("n/a (no answer from the services)".to_owned());
    }
    let listed = match &sensors.answer {
        None => return note(WAITING.to_owned()),
        Some(Err(why)) => return note(format!("n/a ({why})")),
        Some(Ok(listed)) => listed,
    };
    if listed.is_empty() {
        return note("none on this machine".to_owned());
    }
    let used: Vec<&SensorStatus> = listed.iter().filter(|s| s.clients > 0).collect();
    if used.is_empty() {
        return note("none in use".to_owned());
    }
    used.iter()
        .map(|s| {
            let mut text = sensor_text(s, sensors.tilt_deg);
            // the rows share their label: several are told apart by name
            if used.len() > 1 {
                text = format!("{text} [{}]", s.name);
            }
            row("accelerometer", text)
        })
        .collect()
}

/// `<source>, <delivered>/s (asked <rate>/s)`: the source's fresh samples, so a tilt held level delivers 0.
fn sensor_text(s: &SensorStatus, tilt_deg: Option<f32>) -> String {
    let source = match s.source {
        AccelerometerSource::Keys => match tilt_deg.map(f32::round) {
            None => "tilt keys".to_owned(),
            Some(a) if a > 0.0 => format!("tilt keys {a:.0} deg left"),
            Some(a) if a < 0.0 => format!("tilt keys {:.0} deg right", -a),
            Some(_) => "tilt keys 0 deg".to_owned(),
        },
        AccelerometerSource::Real | AccelerometerSource::None => match &s.tier {
            Some(tier) => format!("real ({tier})"),
            None => "real".to_owned(),
        },
    };
    let rate = s
        .rate_per_s
        .map_or_else(|| WAITING.to_owned(), |r| format!("{r}/s"));
    match s.asked_period_ns.filter(|p| *p > 0) {
        None => format!("{source}, {rate}"),
        Some(period) => {
            let asked = 1e9 / period as f64;
            let digits = usize::from(asked < 1.0);
            format!("{source}, {rate} (asked {asked:.digits$}/s)")
        }
    }
}

/// The frame rows of the last closed window.
fn frame_rows(closed: &Closed, now: Instant, scale: f64) -> Vec<OverlayRow> {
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

/// One window's overlay: its last closed window, the process's usage (usage.rs) with the counters it is measured from, the GL driver's report, the services' sensor answer, and while visible the refresh thread's sender (dropping it stops that thread).
#[derive(Debug, Default)]
pub struct Overlay {
    last: Option<Closed>,
    refresh: Option<Sender<()>>,
    counters: Baselines,
    usage: Usage,
    gl: Lookup,
    sensors: Sensors,
    /// The window's last painted frame that drew buffers (ui_window.rs on_painted); kept across hide, since it is the window's fact.
    imports: Option<Imports>,
}

impl Overlay {
    /// A painted frame that drew buffers, by tier.
    pub fn record_imports(&mut self, imports: Imports) {
        self.imports = Some(imports);
    }

    /// The services' answer, got at `at`.
    pub fn record_sensors(
        &mut self,
        answer: Result<Vec<SensorStatus>, String>,
        tilt_deg: Option<f32>,
        at: Instant,
    ) {
        self.sensors = Sensors {
            answer: Some(answer),
            tilt_deg,
            since: Some(at),
        };
    }

    /// A window closed at `at`.
    pub fn record(&mut self, second: Second, at: Instant) {
        self.last = Some(Closed { second, at });
    }

    pub fn visible(&self) -> bool {
        self.refresh.is_some()
    }

    /// Shows it: `read` takes the baseline readings, `start` makes the refresh thread's sender. A visible overlay is left as it is (no read).
    pub fn show(
        &mut self,
        start: impl FnOnce() -> Sender<()>,
        read: impl FnOnce() -> (Option<Reading>, Lookup),
    ) {
        if self.refresh.is_none() {
            let (reading, gl) = read();
            self.sample(reading.as_ref(), gl);
            self.sensors.since = Some(Instant::now());
            self.refresh = Some(start());
        }
    }

    /// Hiding drops the refresh thread and the counters: a shown-again overlay starts from a new baseline.
    pub fn hide(&mut self) {
        self.refresh = None;
        self.counters.clear();
        self.usage = Usage::Waiting;
        self.sensors = Sensors::default();
    }

    /// A reading of the process's counters (None: it is gone), measured against the last one, and the driver's report now.
    pub fn sample(&mut self, reading: Option<&Reading>, gl: Lookup) {
        self.gl = gl;
        (self.usage, self.counters) = usage::advance(&self.counters, reading);
    }

    /// The rows to draw now; None while hidden.
    pub fn rows(&self, now: Instant, scale: f64) -> Option<Vec<OverlayRow>> {
        self.visible().then(|| {
            let mut rows = rows_at(self.last.as_ref(), now, scale, &self.usage);
            rows.extend(gl_rows(&self.gl));
            rows.push(import_row(self.imports));
            rows.extend(sensor_rows(&self.sensors, now));
            rows
        })
    }
}

/// The app's setting (`ro.atl.overlay`), read once at the compositor's start (start.rs `prepare_start`).
static MODE: OnceLock<OverlayMode> = OnceLock::new();

/// The process's key tilt, for the angle in the accelerometer's row; unset: no key tilt here.
static TILT: OnceLock<Arc<SharedTilt>> = OnceLock::new();

/// Sets the setting and the key tilt for this process; the first call wins.
pub fn init(mode: OverlayMode, tilt: Option<Arc<SharedTilt>>) {
    let _ = MODE.set(mode);
    if let Some(tilt) = tilt {
        let _ = TILT.set(tilt);
    }
}

/// The key tilt's angle now, degrees.
pub fn tilt_deg() -> Option<f32> {
    TILT.get().map(|t| t.angle_deg())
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
        let rows = rows_at(
            Some(&closed),
            at + Duration::from_millis(100),
            1.0,
            &Usage::Waiting,
        );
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
        let young = rows_at(
            Some(&closed),
            at + Duration::from_millis(1900),
            2.0,
            &Usage::Waiting,
        );
        assert_eq!(text(&young, "fps"), "60 fps");
        let old = rows_at(
            Some(&closed),
            at + Duration::from_millis(2000),
            2.0,
            &Usage::Waiting,
        );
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
        o.show(
            || std::sync::mpsc::channel().0,
            || (None, Lookup::NotLoaded),
        );
        assert!(o.visible());
        let rows = o.rows(now, 1.0).expect("visible");
        assert_eq!(text(&rows, "fps"), "waiting for frames");
        o.record(second(30, 30, (447, 745), (480, 800), 500 * MS), now);
        assert_eq!(text(&o.rows(now, 1.0).expect("visible"), "fps"), "60 fps");
        o.hide();
        assert_eq!(o.rows(now, 1.0), None, "hidden again");
    }

    fn usage_read(cpu: Rate, gpu: Gpu) -> Usage {
        Usage::Read {
            cpu,
            rss_bytes: 412 * (1 << 20) + 300_000,
            gpu,
        }
    }

    fn engine(name: &str, rate: Rate) -> usage::EngineRate {
        usage::EngineRate {
            device: "0000:03:00.0".to_owned(),
            engine: name.to_owned(),
            rate,
        }
    }

    /// The three usage rows from hand-set values: 50% of a core, 412 MiB (300 kB over, not counted), gfx 25% on the device; compute 0% is left out.
    #[test]
    fn usage_rows_show_cpu_memory_and_moved_engines() {
        let gpu = Gpu::Engines(vec![
            engine("gfx", Rate::Pct(25.0)),
            engine("compute", Rate::Pct(0.0)),
        ]);
        let rows = usage_rows(&usage_read(Rate::Pct(50.0), gpu));
        assert_eq!(text(&rows, "cpu"), "50% of one core");
        assert_eq!(text(&rows, "memory"), "412 MiB RSS");
        assert_eq!(text(&rows, "gpu"), "gfx 25% on 0000:03:00.0");
    }

    /// Without DRM usage keys the GPU row is `n/a` with the reason, never 0%.
    #[test]
    fn gpu_row_is_na_without_drm_keys() {
        let rows = usage_rows(&usage_read(Rate::Pct(0.0), Gpu::NoFd));
        let gpu = text(&rows, "gpu");
        assert_eq!(gpu, "n/a (no DRM fdinfo in this process)");
        assert!(!gpu.contains("0%"), "{gpu}");
        let rows = usage_rows(&usage_read(Rate::Pct(0.0), Gpu::NoEngines));
        assert!(text(&rows, "gpu").starts_with("n/a ("), "{rows:?}");
    }

    /// Engines that did not move read `idle`; a client still waiting reads `waiting`; a refused counter reads `n/a`, never 0%.
    #[test]
    fn idle_waiting_and_refused_gpu_rows() {
        let idle = usage_rows(&usage_read(
            Rate::Pct(0.0),
            Gpu::Engines(vec![engine("gfx", Rate::Pct(0.0))]),
        ));
        assert_eq!(text(&idle, "gpu"), "idle");
        let waiting = usage_rows(&usage_read(
            Rate::Pct(0.0),
            Gpu::Engines(vec![engine("gfx", Rate::Waiting)]),
        ));
        assert_eq!(text(&waiting, "gpu"), WAITING);
        let refused = usage_rows(&usage_read(
            Rate::Refused,
            Gpu::Engines(vec![engine("gfx", Rate::Refused)]),
        ));
        assert_eq!(text(&refused, "cpu"), REFUSED);
        assert_eq!(
            text(&refused, "gpu"),
            format!("gfx {REFUSED} on 0000:03:00.0")
        );
    }

    /// Before a second reading the rows say so; a gone process says so, with the reason.
    #[test]
    fn waiting_and_gone_usage_rows() {
        let waiting = usage_rows(&Usage::Waiting);
        assert_eq!(text(&waiting, "cpu"), WAITING);
        assert_eq!(text(&waiting, "memory"), WAITING);
        let gone = usage_rows(&Usage::Gone);
        assert_eq!(text(&gone, "cpu"), GONE);
        assert_eq!(text(&gone, "gpu"), GONE);
    }

    /// A reading is taken once per show (the baseline) and never while visible; hidden: no rows, no thread.
    #[test]
    fn show_reads_once_then_only_on_samples() {
        let mut o = Overlay::default();
        let mut reads = 0;
        o.show(
            || std::sync::mpsc::channel().0,
            || {
                reads += 1;
                (None, Lookup::NotLoaded)
            },
        );
        o.show(
            || std::sync::mpsc::channel().0,
            || {
                reads += 1;
                (None, Lookup::NotLoaded)
            },
        );
        assert_eq!(reads, 1, "a visible overlay is not shown again");
        o.hide();
        assert_eq!(o.rows(Instant::now(), 1.0), None);
    }

    /// The gone process clears the usage rows to `n/a`, not the old values.
    #[test]
    fn a_gone_process_replaces_the_usage_values() {
        let mut o = Overlay::default();
        o.show(
            || std::sync::mpsc::channel().0,
            || (None, Lookup::NotLoaded),
        );
        o.sample(None, Lookup::NotLoaded);
        let rows = o.rows(Instant::now(), 1.0).expect("visible");
        assert_eq!(text(&rows, "memory"), GONE);
    }

    fn driver(set: impl FnOnce(&mut DriverReport)) -> Lookup {
        let mut r = DriverReport::EMPTY;
        set(&mut r);
        Lookup::Report(Box::new(r))
    }

    /// The rows as `label: text`.
    fn lines(gl: &Lookup) -> Vec<String> {
        gl_rows(gl)
            .iter()
            .map(|r| format!("{}: {}", r.label, r.text))
            .collect()
    }

    /// Nothing drawn yet reads `none yet`, the driver loaded or not; no host EGL device says so.
    #[test]
    fn gl_rows_before_a_context() {
        assert_eq!(lines(&Lookup::NotLoaded), ["renderer: none yet"]);
        assert_eq!(
            lines(&driver(|r| r.set_device("/dev/dri/renderD128"))),
            ["renderer: none yet"]
        );
        assert_eq!(
            lines(&driver(DriverReport::set_failed)),
            ["renderer: n/a (no host EGL device)"]
        );
    }

    /// The fast path: no orientation row, no read cost.
    #[test]
    fn gl_rows_of_the_fast_path() {
        let gl = driver(|r| {
            r.set_device("/dev/dri/renderD128");
            r.set_window_tier(WindowTier::FlipY, "GL_MESA_framebuffer_flip_y");
            r.set_renderer("D3D12 (NVIDIA GeForce GTX 1080 Ti)");
            r.set_buffer_tier(Destination::Import, "imports");
        });
        assert_eq!(
            lines(&gl),
            [
                "renderer: OpenGL ES (hardware): D3D12 (NVIDIA GeForce GTX 1080 Ti)",
                "device: /dev/dri/renderD128",
                "buffer: GPU import",
            ]
        );
    }

    /// Software renderer, readback with its reason and cost (2500 us = 2.5 ms), the slower orientation tier.
    #[test]
    fn gl_rows_of_the_slow_paths() {
        let gl = driver(|r| {
            r.set_device("software");
            r.set_window_tier(WindowTier::Blit, "host lacks X");
            r.set_renderer("llvmpipe (LLVM 19.1.7, 256 bits)");
            r.set_buffer_tier(Destination::Readback, "cannot import");
            r.set_readback(report::ReadbackPeriod {
                total: 9,
                frames: 4,
                read_mean_us: 2500,
                ..Default::default()
            });
        });
        assert_eq!(
            lines(&gl),
            [
                "renderer: OpenGL ES (software): llvmpipe (LLVM 19.1.7, 256 bits)",
                "device: software",
                "buffer: readback (cannot import), read 2.5 ms/frame",
                "orientation: blit (host lacks X)",
            ]
        );
    }

    /// The overlay draws the GLES rows after the usage rows.
    #[test]
    fn gl_rows_follow_the_usage_rows() {
        let mut o = Overlay::default();
        o.show(
            || std::sync::mpsc::channel().0,
            || (None, Lookup::NotLoaded),
        );
        let rows = o.rows(Instant::now(), 1.0).expect("visible");
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "fps",
                "cpu",
                "memory",
                "gpu",
                "renderer",
                "gtk import",
                "sensors"
            ]
        );
    }

    /// Each tier's wording, a count only past one buffer, the slowest tier first (expectations written by hand).
    #[test]
    fn import_row_names_the_tiers_slowest_first() {
        let said = |counts: Option<Imports>| import_row(counts).text;
        assert_eq!(said(None), "none yet");
        assert_eq!(
            said(Some(Imports {
                dmabuf: 1,
                gl: 0,
                memory: 0
            })),
            "GTK dmabuf"
        );
        assert_eq!(
            said(Some(Imports {
                dmabuf: 0,
                gl: 1,
                memory: 0
            })),
            "GL draw"
        );
        assert_eq!(
            said(Some(Imports {
                dmabuf: 0,
                gl: 0,
                memory: 1
            })),
            "CPU copy"
        );
        assert_eq!(
            said(Some(Imports {
                dmabuf: 2,
                gl: 1,
                memory: 0
            })),
            "GL draw, GTK dmabuf x2"
        );
        assert_eq!(
            said(Some(Imports {
                dmabuf: 1,
                gl: 2,
                memory: 1
            })),
            "CPU copy, GL draw x2, GTK dmabuf"
        );
    }

    fn sensor(source: AccelerometerSource, clients: u32) -> SensorStatus {
        let real = source == AccelerometerSource::Real;
        SensorStatus {
            name: "accel".to_owned(),
            source,
            tier: (real && clients > 0).then(|| "buffered".to_owned()),
            rate_per_s: (clients > 0).then_some(10),
            asked_period_ns: (clients > 0).then_some(100_000_000),
            clients,
        }
    }

    /// The sensor rows from hand-set answers: 100 ms asked is 10/s; positive tilt is the left edge down.
    #[test]
    fn sensor_rows_show_the_sensors_in_use() {
        use AccelerometerSource::{Keys, Real};
        let at = Instant::now();
        let after = |ms| at + Duration::from_millis(ms);
        let shown = |listed: Vec<SensorStatus>, tilt| {
            let s = Sensors {
                answer: Some(Ok(listed)),
                tilt_deg: tilt,
                since: Some(at),
            };
            let rows = sensor_rows(&s, after(1000));
            rows.iter()
                .map(|r| format!("{}: {}", r.label, r.text))
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(Vec::new(), None), ["sensors: none on this machine"]);
        assert_eq!(shown(vec![sensor(Real, 0)], None), ["sensors: none in use"]);
        assert_eq!(
            shown(vec![sensor(Real, 1)], Some(12.0)),
            ["accelerometer: real (buffered), 10/s (asked 10/s)"]
        );
        for (tilt, source) in [
            (Some(29.6), "tilt keys 30 deg left"),
            (Some(-30.0), "tilt keys 30 deg right"),
            (Some(0.0), "tilt keys 0 deg"),
            (None, "tilt keys"),
        ] {
            assert_eq!(
                shown(vec![sensor(Keys, 2)], tilt),
                [format!("accelerometer: {source}, 10/s (asked 10/s)")]
            );
        }
        // enabled, its first rate window still open; asked every 2 s
        let slow = SensorStatus {
            rate_per_s: None,
            asked_period_ns: Some(2_000_000_000),
            ..sensor(Real, 1)
        };
        assert_eq!(
            shown(vec![slow, sensor(Real, 1)], None),
            [
                "accelerometer: real (buffered), waiting for a sample (asked 0.5/s) [accel]",
                "accelerometer: real (buffered), 10/s (asked 10/s) [accel]",
            ]
        );
    }

    /// No answer yet, a failed one, and one two windows old: each says so, the other rows stay.
    #[test]
    fn sensor_rows_say_why_there_is_no_answer() {
        let at = Instant::now();
        let mut o = Overlay::default();
        o.show(
            || std::sync::mpsc::channel().0,
            || (None, Lookup::NotLoaded),
        );
        let sensors = |o: &Overlay, now| {
            let rows = o.rows(now, 1.0).expect("visible");
            assert_eq!(text(&rows, "cpu"), "n/a (process gone)");
            text(&rows, "sensors")
        };
        assert_eq!(sensors(&o, Instant::now()), "waiting for a sample");
        assert_eq!(
            sensors(&o, Instant::now() + Duration::from_secs(2)),
            "n/a (no answer from the services)"
        );
        o.record_sensors(Err("sensor status: DeadObject".to_owned()), None, at);
        assert_eq!(sensors(&o, at), "n/a (sensor status: DeadObject)");
        o.record_sensors(Ok(Vec::new()), None, at);
        assert_eq!(
            sensors(&o, at + Duration::from_millis(1999)),
            "none on this machine"
        );
        assert_eq!(
            sensors(&o, at + Duration::from_millis(2000)),
            "n/a (no answer from the services)"
        );
    }
}
