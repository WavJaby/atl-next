// SPDX-License-Identifier: MIT
//! `xtask test composer`: the in-app SurfaceFlinger (crate atl-composer) against AOSP's libgui in a real app process (M3 slice 4).
//! atld starts the services and the composer fixture's class (xtask-harness/testdata/composer: `Client`) as an app process (`--run-class`, the package's uid): its launcher starts the process's compositor, served as
//! `SurfaceFlinger` / `SurfaceFlingerAIDL` by the process's own service view (atl-service-view), where libgui's unpatched lookup finds it; its UI agent is registered through the system process. The client then does what a window does with the framework's public API:
//! two layers (`createConnection`, `createSurface`), 30 transactions (`setTransactionState`), a transaction-committed callback (the compositor's call into libgui's TransactionCompletedListener) and Choreographer's vsync (`createDisplayEventConnection`, the BitTube).
//! Pass (all checked from the logs, [`evaluate`]): both services registered; every client step logged; the compositor's own counters (its last `composer: counters` line) show every transaction applied, both layers created and gone, every vsync event sent and
//! none dropped, the callback delivered; the frame times lie on the display's vsync grid (each step a whole number k of periods, a skipped vsync counted: [`grid_steps`]) and the wall clock's mean is close to the period; no FATAL EXCEPTION and no wait on an unserved service.
//! Buffers (the allocator HAL runs under atld, `Runtime::with_gralloc`): the client posts 30 frames through a BLASTBufferQueue, a software Canvas drawing a pattern of four quadrants whose colours are a formula of the frame number (Client.java).
//! The compositor's Scene sink reads every quad's dma-buf and reports its digest (atl-composer `ReportSink`); the gate computes the same pictures from the formula ([`expected_pixels`], independent of both) and requires every shown buffer
//! to be one of them, in order, 20 or more distinct, the last frame shown; no `lockCanvas` stall; every acquired buffer released, through the layer's BufferReleaseChannel (a release to a queue that is already gone is counted apart);
//! and the descriptors back to where they were: the compositor holds none once the layers are gone, and the client's own count of open descriptors is the baseline it took after a warm-up cycle.
//! `--self-test` checks [`evaluate`] on synthetic logs: a good one passes, each defect is caught.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Result;
use atl_host_load::{Samples, Span};
use atl_layout::Layout;
use atl_services_types::display_model::DisplayModel;
use xtask::harness::Ruling;

use crate::atld_run::{Package, Run, Runtime, Shell, counter_lines, run_display};
use crate::manifest;
use crate::starvation::{self, Budget, Fakes, Timed};
use crate::verdict::{Failure, Verdict};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, aapt2, d8 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Instead of the run: the verdict on synthetic logs (what the gate must pass and must fail). Needs no device.
    #[arg(long)]
    self_test: bool,
    /// Deliberate failure: the compositor is not served by the process's service view (atl-composer `BREAK_NO_SERVE`); the run must fail, libgui left waiting for `SurfaceFlinger`.
    #[arg(long)]
    break_view: bool,
    /// liblog tag filter of the app (ANDROID_LOG_TAGS).
    #[arg(long, default_value = "*:i")]
    log_tags: String,
    /// Print the whole client log.
    #[arg(long, short)]
    verbose: bool,
}

/// The fixture's dir, its client class and process name.
const FIXTURE: &str = "xtask-harness/testdata/composer";
const CLIENT_CLASS: &str = "com.example.atlcomposer.Client";
const CLIENT_NAME: &str = "composer-client";
/// The self-test cases' uid: any app uid does, the cases only need the registry line and the check to agree. The run's own is its only package's (Runtime::first_app_uid).
const SELF_TEST_UID: u32 = crate::atld_run::FIRST_APP_UID;
/// How long the cold start and the client may take (as `xtask test app`).
const LIMIT: Duration = Duration::from_secs(180);
const POLL: Duration = Duration::from_millis(50);
/// Lines shown of a log on failure.
const TAIL: usize = 40;
/// The vsync frames the client observes and posts (Client.java FRAMES).
const FRAMES: u64 = 30;
/// Distinct frames the Scene sink must have shown: 20 or more of the 30 (a tick shows the newest buffer, so a fast producer's frames can be skipped, never reordered).
const MIN_SHOWN_FRAMES: usize = 20;
/// The buffer's side in pixels (Client.java SIZE) and the layer names of the warm-up and the run (Client.java).
const SIZE: u32 = 64;
const WARM_LAYER: &str = "atl-warm-child";
const MAIN_LAYER: &str = "atl-child";
/// The longest `lockCanvas` may take, ms. A BLASTBufferQueue that is never released blocks dequeueBuffer for its 3 s timeout; a healthy one dequeues in about a millisecond (500 ms leaves room for a loaded machine and first-use allocation).
const MAX_LOCK_MS: u64 = 500;
/// The client's frame-time unit, ns: Client.java prints each step as `step_ns / 1000` (truncated), so a printed step lies less than one unit below its true step.
/// The grid is exact in whole ns ([`DisplayModel::vsync_period_ns`]), so a grid step prints within one unit of k x period: that unit is [`grid_steps`]' rounding tolerance.
const STEP_UNIT_NS: u64 = 1_000;
/// The frame loop's budget: its intervals at the period plus this fraction ([`FrameLoop`], [`judge`]); a wall loop over it is late. The former mean check's tolerance (52534d48), kept as the budget: not measured.
const LOOP_TOLERANCE: f64 = 0.01;
/// The wall-clock mean may differ by this fraction: sleeping to a deadline on a loaded machine is not exact, and thirty frames average the jitter, not remove it (2026-11-04: set from reading, not measured; tighten once a run shows the band).
const WALL_INTERVAL_TOLERANCE: f64 = 0.25;
/// The frame loop's record name (need ledger key): one declared wait per loop, judged by both cadence checks ([`FrameLoop`]).
const LOOP_WAIT: &str = "composer-frame-loop";
/// The longest lockCanvas's record name (need ledger key), judged over its span against [`MAX_LOCK_MS`] ([`Lock`]).
const LOCK_WAIT: &str = "composer-lock-canvas";

/// One checked fact.
struct Check {
    name: &'static str,
    ok: bool,
    detail: String,
    /// A cadence check's frame loop (None elsewhere): what the starvation rule reads ([`judge`]).
    frames: Option<FrameLoop>,
    /// The "no stall" check's longest lockCanvas (None elsewhere, or the client printed no value): recorded on every run, judged when it fails.
    lock: Option<Lock>,
    /// The check fails on a product timer's fire line in the client log (starvation.rs TIMERS, `Log::App`: libbinder's 1 s wait): the rule judges that timer ([`judge`]).
    timer: bool,
}

fn check(name: &'static str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name,
        ok,
        detail: detail.into(),
        frames: None,
        lock: None,
        timer: false,
    }
}

/// The frame loop as one declared wait ([`LOOP_WAIT`]): the length the loop budget allows (period x (1 + [`LOOP_TOLERANCE`]) x intervals), the client's wall span (CLOCK_MONOTONIC ns: System.nanoTime; its length is the wait's took).
/// `slow`: a failing cadence has a step longer than a period, the side starvation can fake; a step under a period is never starvation's.
struct FrameLoop {
    bound: Duration,
    span: Span,
    slow: bool,
}

/// The longest lockCanvas as a declared wait ([`LOCK_WAIT`]): `took` = its milliseconds, `span` = [start, start + took] on the client's clock (System.nanoTime: CLOCK_MONOTONIC).
/// No span (the client printed no start): recorded, judged. A stall is the host's: a healthy lock takes about 1 ms, the 3 s dequeue timeout is the defect.
struct Lock {
    took: Duration,
    span: Option<Span>,
}

/// The checks under the starvation rule: the frame loop is recorded once (need ledger input), however many cadence checks carry it; a slow cadence miss is judged over the loop's wall span with the ledger's `need` (Fakes::Fail).
/// A failing [`Check::timer`] check is ruled by the fired timers of the client log `app` (starvation::red over `timers`, starvation::TIMERS in the gate): removed only when every one lost its margin.
/// Returns the checks still red and the name and ruling of a miss the host's starvation leaves undecided (its check removed). A fast miss, a quiet host, an unset need or no samples: red.
/// Any other failing check (a crash, a panic) stays red beside it, so the run is never excused.
fn judge(
    checks: Vec<Check>,
    app: &str,
    timers: &[starvation::Timer],
    need: impl Fn(&str) -> Option<Duration>,
    samples: Option<&Samples>,
) -> (Vec<Check>, Option<(&'static str, Ruling)>) {
    if let Some(f) = checks.iter().find_map(|c| c.frames.as_ref()) {
        crate::wait::record(
            LOOP_WAIT,
            starvation::elapsed(f.span),
            f.bound,
            need(LOOP_WAIT),
        );
    }
    if let Some(l) = checks.iter().find_map(|c| c.lock.as_ref()) {
        crate::wait::record(
            LOCK_WAIT,
            l.took,
            Duration::from_millis(MAX_LOCK_MS),
            need(LOCK_WAIT),
        );
    }
    let mut starved = None;
    let mut kept = Vec::new();
    for c in checks {
        if c.timer && !c.ok {
            let run = starvation::Run {
                app,
                ..starvation::Run::cpu("composer", samples)
            };
            match starvation::red_on(&run, &[], "", timers) {
                Some(ruling) => starved = Some((c.name, ruling)),
                None => kept.push(c),
            }
            continue;
        }
        if c.ok {
            kept.push(c);
            continue;
        }
        // the wait a failing check is a consequence of: a slow frame loop that overran its bound, or the longest lockCanvas over its span. An off-grid step over a loop within its bound
        // is not a late wait: its budget would excuse it on a quiet host once took < need
        let budget = match (&c.frames, &c.lock) {
            (Some(f), _) if f.slow && starvation::elapsed(f.span) > f.bound => Some(Budget {
                wait: LOOP_WAIT.to_owned(),
                bound: f.bound,
                need: need(LOOP_WAIT),
                span: f.span,
            }),
            (
                _,
                Some(Lock {
                    span: Some(span), ..
                }),
            ) => Some(Budget {
                wait: LOCK_WAIT.to_owned(),
                bound: Duration::from_millis(MAX_LOCK_MS),
                need: need(LOCK_WAIT),
                span: *span,
            }),
            _ => None,
        };
        let Some(budget) = budget else {
            kept.push(c);
            continue;
        };
        match ruled(c.name, &c.detail, budget, samples) {
            Some(ruling) => starved = Some((c.name, ruling)),
            None => kept.push(c),
        }
    }
    (kept, starved)
}

/// The starved ruling of a failing check whose wait is `budget` (the CPU rule over the gate's samples); None: judged.
fn ruled(
    name: &'static str,
    detail: &str,
    budget: Budget,
    samples: Option<&Samples>,
) -> Option<Ruling> {
    let timed = Timed {
        sub: (name, Err(detail.to_owned())),
        gpu: None,
        cpu: Some(budget),
        fakes: Fakes::Fail,
    };
    let (_, undecided) = starvation::apply(&starvation::Run::cpu("composer", samples), vec![timed]);
    undecided.into_iter().next().map(|(_, ruling, _)| ruling)
}

/// `key=value` of a `composer: counters` line.
pub(crate) fn field(line: &str, key: &str) -> Option<u64> {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
}

/// The last `composer: counters` line: the compositor prints one each time its clock goes idle, so the last is the state after everything.
pub(crate) fn last_counters(app: &str) -> Option<&str> {
    app.lines()
        .rev()
        .find(|l| l.contains("composer: counters "))
}

/// A number after `key=` in an `AtlComposer:` client line.
fn client_value(app: &str, key: &str) -> Option<u64> {
    app.lines()
        .filter(|l| l.contains("AtlComposer:"))
        .find_map(|l| field(l, key))
}

/// Whether a client line says `text`.
fn client_says(app: &str, text: &str) -> bool {
    app.lines()
        .any(|l| l.contains("AtlComposer:") && l.contains(text))
}

/// FNV-1a, 64 bit (offset basis 0xcbf29ce484222325, prime 0x100000001b3): the digest the compositor reports a quad's pixels by (atl-composer sink.rs; both are checked against the published vectors).
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Frame `n`'s picture, from the formula in Client.java's header: (r, g, b) = (37 n, 91 n + 17, 255 - 5 n) mod 256; the quadrants top-left, top-right, bottom-left, bottom-right are (r, g, b), (g, b, r), (b, r, g) and
/// (255 - r, 255 - g, 255 - b); rows of [`SIZE`] RGBA pixels, alpha 255.
fn expected_pixels(n: u32) -> Vec<u8> {
    let (r, g, b) = (
        (37 * n) & 255,
        (91 * n + 17) & 255,
        255u32.wrapping_sub(5 * n) & 255,
    );
    let quadrants = [[r, g, b], [g, b, r], [b, r, g], [255 - r, 255 - g, 255 - b]];
    let half = SIZE / 2;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let q = usize::from(x >= half) + 2 * usize::from(y >= half);
            pixels.extend(quadrants[q].iter().map(|&c| c as u8));
            pixels.push(255);
        }
    }
    pixels
}

fn expected_digest(n: u32) -> u64 {
    fnv1a64(&expected_pixels(n))
}

/// One `composer: quad` line of the compositor's report.
struct Quad {
    name: String,
    buffer: String,
    /// None: the sink could not read the buffer (`unreadable=`).
    digest: Option<u64>,
}

pub(crate) fn word<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
}

fn parse_quads(app: &str) -> Vec<Quad> {
    app.lines()
        .filter(|l| l.starts_with("composer: quad "))
        .map(|l| Quad {
            name: word(l, "name").unwrap_or_default().to_owned(),
            buffer: word(l, "buffer").unwrap_or_default().to_owned(),
            digest: word(l, "digest").and_then(|d| u64::from_str_radix(d, 16).ok()),
        })
        .collect()
}

/// The checks on what the Scene sink showed: every quad readable and the right size; the main layer's buffers each one of frames 1 to 30 in the picture the formula gives, never going back, [`MIN_SHOWN_FRAMES`] or more distinct, the last frame
/// among them at the end; the warm-up layer showing frame 0.
fn pixel_checks(app: &str) -> Vec<Check> {
    let quads = parse_quads(app);
    let size = format!("{SIZE}x{SIZE}");
    let readable =
        !quads.is_empty() && quads.iter().all(|q| q.digest.is_some() && q.buffer == size);
    let by_digest: HashMap<u64, u32> = (1..=FRAMES as u32)
        .map(|n| (expected_digest(n), n))
        .collect();
    let shown: Vec<Option<u32>> = quads
        .iter()
        .filter(|q| q.name == MAIN_LAYER)
        .map(|q| q.digest.and_then(|d| by_digest.get(&d).copied()))
        .collect();
    let frames: Vec<u32> = shown.iter().flatten().copied().collect();
    let distinct = frames.iter().collect::<BTreeSet<_>>().len();
    let ordered = frames.windows(2).all(|w| w[0] <= w[1]);
    let warm: Vec<&Quad> = quads.iter().filter(|q| q.name == WARM_LAYER).collect();
    let warm_ok = !warm.is_empty() && warm.iter().all(|q| q.digest == Some(expected_digest(0)));
    let pixels_ok = !shown.is_empty()
        && shown.iter().all(Option::is_some)
        && ordered
        && distinct >= MIN_SHOWN_FRAMES
        && frames.last() == Some(&(FRAMES as u32))
        && warm_ok;
    vec![
        check(
            "quads readable",
            readable,
            format!("{} quads, each {size} and readable", quads.len()),
        ),
        check(
            "pixels",
            pixels_ok,
            format!(
                "main layer showed frames {frames:?} ({} of {} quads match the formula), {distinct} distinct (at least {MIN_SHOWN_FRAMES}), ordered {ordered}, last {:?} (want {FRAMES}); warm-up frame 0 {warm_ok}",
                frames.len(),
                shown.len(),
                frames.last()
            ),
        ),
    ]
}

/// The frame-time steps (us) of the client's `vsync per_frame` line: `step/late/callback` per frame, the first frame's step 0 and no step (Client.java). None: no such line.
fn frame_steps(app: &str) -> Option<Vec<i64>> {
    let line = app
        .lines()
        .find(|l| l.contains("AtlComposer: vsync per_frame"))?;
    let (_, frames) = line.split_once("vsync per_frame")?;
    frames
        .split_whitespace()
        .skip(1)
        .map(|f| f.split('/').next()?.parse::<i64>().ok())
        .collect()
}

/// Each step (us) must be a whole k >= 1 of `period_us`, within [`STEP_UNIT_NS`]: returns the periods skipped (k - 1 summed over the steps) and the steps off the grid.
/// k is the nearest whole number of periods: a step under half a period (k = 0) and a zero step (a repeated frame time) are off.
fn grid_steps(steps: &[i64], period_us: f64) -> (u64, Vec<i64>) {
    let tolerance = STEP_UNIT_NS as f64 / 1000.0;
    let (mut skipped, mut off) = (0, Vec::new());
    for &s in steps {
        let k = (s as f64 / period_us).round();
        if k >= 1.0 && (s as f64 - k * period_us).abs() <= tolerance {
            skipped += k as u64 - 1;
        } else {
            off.push(s);
        }
    }
    (skipped, off)
}

/// Every check of a run, from its client log (the process's stdout and stderr: liblog records and the compositor's stderr lines) and the services' log.
fn evaluate(app: &str, services: &str, display: &DisplayModel, app_uid: u32) -> Vec<Check> {
    let mut out = Vec::new();
    let served = served_line();
    let agent = agent_line(app_uid);
    out.push(check(
        "registered",
        app.contains(&served) && services.contains(&agent),
        format!("`{served}` in the app, `{agent}` in the services"),
    ));
    let steps = [
        ("layers", "layers created valid=true"),
        ("bbq surface", "bbq created surface valid=true"),
        ("vsync complete", "complete=true"),
        ("callback fired", "committed callback fired=true"),
        ("client done", "AtlComposer: done"),
    ];
    for (label, text) in steps {
        out.push(check(label, client_says(app, text), format!("`{text}`")));
    }
    let Some(line) = last_counters(app) else {
        out.push(check(
            "compositor counters",
            false,
            "no `composer: counters` line",
        ));
        return finish(out, app);
    };
    let n = |key: &str| field(line, key);
    out.push(check(
        "transactions applied",
        n("transactions").is_some_and(|t| t >= FRAMES)
            && n("transactions") == n("transactions_applied"),
        format!(
            "transactions={:?} applied={:?}, at least {FRAMES} (one per vsync frame)",
            n("transactions"),
            n("transactions_applied")
        ),
    ));
    out.push(check(
        "layers",
        n("layers_created") == Some(4) && n("layers_alive") == Some(0) && n("unknown_layer") == Some(0),
        format!(
            "created={:?} alive={:?} states for unknown layers={:?}: four created (the warm-up's two and the run's), all released by the client",
            n("layers_created"),
            n("layers_alive"),
            n("unknown_layer")
        ),
    ));
    out.push(check(
        "vsync delivered",
        n("vsync_sent").is_some_and(|s| s >= FRAMES) && n("vsync_dropped") == Some(0),
        format!(
            "sent={:?} dropped={:?}",
            n("vsync_sent"),
            n("vsync_dropped")
        ),
    ));
    out.push(check(
        "callbacks delivered",
        n("callbacks_sent").is_some_and(|s| s >= 1) && n("callbacks_failed") == Some(0),
        format!(
            "sent={:?} failed={:?}",
            n("callbacks_sent"),
            n("callbacks_failed")
        ),
    ));
    out.extend(pixel_checks(app));
    let (acquired, released) = (n("buffers_acquired"), n("buffers_released"));
    out.push(check(
        "buffers released",
        acquired.is_some_and(|a| a > FRAMES) && acquired == released,
        format!("acquired={acquired:?} released={released:?}: the warm-up's frame and the {FRAMES} of the run, each released once (a BBQ that is not released stalls)"),
    ));
    let (on_channel, peer_gone) = (n("releases_on_channel"), n("releases_peer_gone"));
    out.push(check(
        "release channel",
        on_channel.is_some_and(|c| c > 0)
            && on_channel.zip(peer_gone).map(|(c, p)| c + p) == released,
        format!("on the channel={on_channel:?} to a queue already gone={peer_gone:?}, together all {released:?} releases"),
    ));
    out.push(check(
        "frames posted",
        client_says(app, &format!("frames posted={FRAMES} ")),
        format!("{FRAMES} frames posted"),
    ));
    // the longest lockCanvas: a stall is the defect (a BLASTBufferQueue never released blocks dequeue for 3 s), judged over its span when the host starved it
    let (lock_ms, lock_at) = (
        client_value(app, "max_lock_ms"),
        client_value(app, "max_lock_at_ns"),
    );
    let mut stall = check(
        "no stall",
        lock_ms.is_some_and(|ms| ms < MAX_LOCK_MS),
        format!("max lockCanvas {lock_ms:?} ms (limit {MAX_LOCK_MS}), started at {lock_at:?} ns"),
    );
    stall.lock = lock_ms.map(|ms| Lock {
        took: Duration::from_millis(ms),
        span: lock_at
            .and_then(|at| i64::try_from(at).ok())
            .map(|from| Span {
                from_ns: from,
                to_ns: from.saturating_add((ms * 1_000_000) as i64),
            }),
    });
    out.push(stall);
    let (baseline, after) = (client_value(app, "baseline"), client_value(app, "after"));
    out.push(check(
        "fds",
        n("fds_held") == Some(0)
            && n("fds_taken").is_some_and(|t| t > 0)
            && n("fds_taken") == n("fds_closed")
            && baseline.is_some()
            && baseline == after,
        format!(
            "compositor holds {:?}, took {:?} closed {:?}; the client's open descriptors {baseline:?} before, {after:?} after",
            n("fds_held"),
            n("fds_taken"),
            n("fds_closed")
        ),
    ));
    // the compositor's period (the source's own integer ns), in microseconds
    let period_us = display.vsync_period_ns() as f64 / 1000.0;
    let intervals = client_value(app, "intervals");
    let span = client_value(app, "wall_from_ns")
        .zip(client_value(app, "wall_to_ns"))
        .map(|(from, to)| Span {
            from_ns: i64::try_from(from).unwrap_or(i64::MAX),
            to_ns: i64::try_from(to).unwrap_or(i64::MAX),
        });
    // the frame loop's bound: its intervals at the period plus LOOP_TOLERANCE; both cadence checks are budgeted over that one loop ([`judge`])
    let loop_bound = intervals
        .map(|n| Duration::from_secs_f64(period_us * (1.0 + LOOP_TOLERANCE) * n as f64 / 1e6));
    // frame cadence: every step a whole k >= 1 of the period within the timestamps' rounding; a skipped vsync is k - 1 (AOSP's jank, not a source fault), so it passes
    let (frame_ok, frame_detail, frame_late) = match frame_steps(app) {
        None => (false, "no `vsync per_frame` line".to_owned(), false),
        Some(steps) if intervals != Some(steps.len() as u64) => (
            false,
            format!(
                "{} frame steps, want the client's intervals {intervals:?}",
                steps.len()
            ),
            false,
        ),
        Some(steps) => {
            let (skipped, off) = grid_steps(&steps, period_us);
            (
                off.is_empty(),
                format!(
                    "{} steps on the {period_us:.3} us grid (rounding {:.0} us): skipped_periods={skipped}, off_grid={off:?}",
                    steps.len(),
                    STEP_UNIT_NS as f64 / 1000.0
                ),
                off.iter().any(|&s| s as f64 > period_us),
            )
        }
    };
    let mut frame = check("frame cadence", frame_ok, frame_detail);
    frame.frames = loop_bound.zip(span).map(|(bound, span)| FrameLoop {
        bound,
        span,
        slow: frame_late,
    });
    out.push(frame);
    // wall cadence: the wall loop's mean within WALL_INTERVAL_TOLERANCE of the period
    let wall = client_value(app, "mean_wall_interval_us");
    let wall_ok =
        wall.is_some_and(|g| ((g as f64) - period_us).abs() <= period_us * WALL_INTERVAL_TOLERANCE);
    let mut wall_check = check(
        "wall cadence",
        wall_ok,
        format!(
            "mean_wall_interval_us={wall:?}, display {period_us:.0} us +-{:.0} %",
            WALL_INTERVAL_TOLERANCE * 100.0
        ),
    );
    wall_check.frames = wall
        .zip(loop_bound)
        .zip(span)
        .map(|((g, bound), span)| FrameLoop {
            bound,
            span,
            slow: g as f64 > period_us,
        });
    out.push(wall_check);
    finish(out, app)
}

/// The checks that read the whole log. `timer`: the line is a product timer's fire (libbinder's 1 s wait, starvation.rs TIMERS), so [`judge`] rules it by that timer.
fn finish(mut out: Vec<Check>, app: &str) -> Vec<Check> {
    for (label, text, timer) in [
        ("no crash", "FATAL EXCEPTION", false),
        (
            "no unserved-service wait",
            crate::window::UNSERVED_WAIT,
            true,
        ),
        // Rust's message when a thread panics; one inside an extern "C" callback aborts the process ("panic in a function that cannot unwind"), once seen at exit
        ("no panic", "panicked at", false),
    ] {
        let hit = app.lines().find(|l| l.contains(text));
        let mut c = check(label, hit.is_none(), hit.unwrap_or("none").to_owned());
        c.timer = timer;
        out.push(c);
    }
    out
}

/// One `composer: quad` line of the compositor's report, as the sink writes it (sink.rs `ReportSink`).
fn quad_line(scene: u32, name: &str, digest: u64) -> String {
    format!(
        "composer: quad frame={scene} layer=2 name={name} buffer={SIZE}x{SIZE} frame_number={scene} dst=1,2,65,66 digest={digest:016x}\n"
    )
}

/// A client log of a good run: the warm-up's frame, then frames 1 to 30 each shown (some twice, as a moved layer is presented again), every step, the counters of such a run, frame steps on the 60 Hz grid.
fn good_log() -> String {
    good_log_with(&good_steps())
}

/// [`good_log`] with its frame steps `steps` (us).
fn good_log_with(steps: &[u64]) -> String {
    log_showing(&(1..=FRAMES as u32).collect::<Vec<_>>(), steps)
}

/// A good run's steps: 29 intervals of one period each, as the client prints a 60 Hz grid step (16666.67 us, truncated).
fn good_steps() -> Vec<u64> {
    vec![16_666; FRAMES as usize - 1]
}

/// The good run's steps with step `at` set to `step` us.
fn step_at(at: usize, step: u64) -> Vec<u64> {
    let mut steps = good_steps();
    steps[at] = step;
    steps
}

/// The client's `vsync per_frame` line for `steps` (us): frame 0 as `0/0/0`, then `step/late/callback` per frame; late and callback 0 (the grid reads steps only).
fn per_frame_line(steps: &[u64]) -> String {
    let mut line = String::from("4 1 1 I liblog/AtlComposer: vsync per_frame 0/0/0");
    for s in steps {
        line += &format!(" {s}/0/0");
    }
    line + "\n"
}

/// The good log with the main layer showing `frames` in that order and its frame steps `steps` (us).
fn log_showing(frames: &[u32], steps: &[u64]) -> String {
    let mut quads = quad_line(1, WARM_LAYER, expected_digest(0));
    for &n in frames {
        quads += &quad_line(n + 1, MAIN_LAYER, expected_digest(n));
        if n % 5 == 0 {
            quads += &quad_line(n + 1, MAIN_LAYER, expected_digest(n));
        }
    }
    format!(
        "{}\n\
         1 1 1 I liblog/AtlComposer: start\n\
         1 1 1 I liblog/AtlComposer: fds baseline=41\n\
         2 1 1 I liblog/AtlComposer: layers created valid=true\n\
         2 1 1 I liblog/AtlComposer: bbq created surface valid=true\n\
         3 1 1 I liblog/AtlComposer: vsync frames=30 complete=true\n\
         3 1 1 I liblog/AtlComposer: frames posted=30 max_lock_ms=3 max_lock_at_ns=500000000\n\
         4 1 1 I liblog/AtlComposer: vsync mean_wall_interval_us=16700 intervals=29 wall_from_ns=1000000000 wall_to_ns=1484300000\n\
         {per_frame}\
         5 1 1 I liblog/AtlComposer: committed callback fired=true\n\
         {quads}\
         composer: counters ticks=50 transactions=66 layers_created=4 layers_alive=0 transactions_applied=66 layer_states=95 unknown_layer=0 buffers_acquired=31 buffers_released=31 completions=1 scenes=36 vsync_sent=50 vsync_dropped=0 callbacks_sent=1 callbacks_failed=0 releases_on_channel=29 releases_peer_gone=2 fds_held=0 fds_taken=62 fds_closed=62 ignored=\n\
         5 1 1 I liblog/AtlComposer: fds after=41\n\
         6 1 1 I liblog/AtlComposer: done\n",
        served_line(),
        per_frame = per_frame_line(steps)
    )
}

fn good_services() -> String {
    // any pid: the line names the registering process (ui_agents.rs AppProcess), the check only the uid
    format!("{}2\n", agent_line(SELF_TEST_UID))
}

/// atl-composer start's line once both services are in the process's service view.
fn served_line() -> String {
    use atl_services_types::compositor_registry::{SURFACE_FLINGER, SURFACE_FLINGER_AIDL};
    format!("composer: serving {SURFACE_FLINGER}, {SURFACE_FLINGER_AIDL} in-process")
}

/// The registry's line once a process of the client's uid registered its UI agent and compositor (registry_service.rs), up to the process's pid.
fn agent_line(app_uid: u32) -> String {
    format!("services: registered the UI agent and compositor of uid {app_uid} pid ")
}

/// One synthetic run and the checks that must fail on it (empty: the run must pass).
struct SelfCase {
    name: &'static str,
    app: String,
    services: String,
    failing: &'static [&'static str],
}

fn self_cases() -> Vec<SelfCase> {
    let good = good_log();
    let case = |name, app: String, services: String, failing| SelfCase {
        name,
        app,
        services,
        failing,
    };
    vec![
        case("good run", good.clone(), good_services(), &[]),
        case(
            "not registered",
            good.clone(),
            String::new(),
            &["registered"],
        ),
        case(
            "a transaction not applied",
            good.replace("transactions_applied=66", "transactions_applied=65"),
            good_services(),
            &["transactions applied"],
        ),
        case(
            "too few transactions",
            good.replace("transactions=66 ", "transactions=29 ")
                .replace("transactions_applied=66", "transactions_applied=29"),
            good_services(),
            &["transactions applied"],
        ),
        case(
            "a layer outlives its handle",
            good.replace("layers_alive=0", "layers_alive=1"),
            good_services(),
            &["layers"],
        ),
        case(
            "vsync dropped",
            good.replace("vsync_dropped=0", "vsync_dropped=2"),
            good_services(),
            &["vsync delivered"],
        ),
        case(
            "callback failed",
            good.replace("callbacks_failed=0", "callbacks_failed=1"),
            good_services(),
            &["callbacks delivered"],
        ),
        case(
            "a frame step off the grid",
            good_log_with(&step_at(9, 25_000)),
            good_services(),
            &["frame cadence"],
        ),
        case(
            "a skipped vsync on the grid",
            good_log_with(&step_at(9, 33_333)),
            good_services(),
            &[],
        ),
        case(
            "wrong wall cadence",
            good.replace("mean_wall_interval_us=16700", "mean_wall_interval_us=40000"),
            good_services(),
            &["wall cadence"],
        ),
        case(
            "a crash",
            good.clone() + "7 1 1 E AndroidRuntime: FATAL EXCEPTION: main\n",
            good_services(),
            &["no crash"],
        ),
        case(
            "an unserved-service wait",
            good + "7 1 1 W libbinder: Waited one second for SurfaceFlingerAIDL\n",
            good_services(),
            &["no unserved-service wait"],
        ),
        case(
            "a panic at exit",
            good_log()
                + "thread '<unnamed>' (12) panicked at library/std/src/thread/local.rs:429:25:\n",
            good_services(),
            &["no panic"],
        ),
        case(
            "no counters line",
            "AtlComposer: done\n".to_owned(),
            good_services(),
            &["compositor counters"],
        ),
        case(
            "no bbq surface",
            good_log().replace("bbq created surface valid=true", "bbq failed: x"),
            good_services(),
            &["bbq surface"],
        ),
        case(
            "a shown buffer is not any frame's picture",
            good_log().replacen(
                &format!("{:016x}", expected_digest(5)),
                &format!("{:016x}", expected_digest(31)),
                1,
            ),
            good_services(),
            &["pixels"],
        ),
        case(
            "only ten frames shown",
            log_showing(&(1..=10).collect::<Vec<_>>(), &good_steps()),
            good_services(),
            &["pixels"],
        ),
        case(
            "frames shown out of order",
            log_showing(
                &(1..=FRAMES as u32)
                    .map(|n| match n {
                        10 => 11,
                        11 => 10,
                        other => other,
                    })
                    .collect::<Vec<_>>(),
                &good_steps(),
            ),
            good_services(),
            &["pixels"],
        ),
        case(
            "a buffer the sink could not read",
            good_log().replacen("digest=", "unreadable=", 1),
            good_services(),
            &["quads readable", "pixels"],
        ),
        case(
            "a buffer never released",
            good_log().replace("buffers_released=31", "buffers_released=30"),
            good_services(),
            &["buffers released", "release channel"],
        ),
        case(
            "no release went down the channel",
            good_log().replace(
                "releases_on_channel=29 releases_peer_gone=2",
                "releases_on_channel=0 releases_peer_gone=31",
            ),
            good_services(),
            &["release channel"],
        ),
        case(
            "the compositor still holds a descriptor",
            good_log().replace("fds_held=0", "fds_held=1"),
            good_services(),
            &["fds"],
        ),
        case(
            "the client's descriptor count drifts",
            good_log().replace("fds after=41", "fds after=43"),
            good_services(),
            &["fds"],
        ),
        case(
            "a descriptor taken and never closed",
            good_log().replace("fds_closed=62", "fds_closed=61"),
            good_services(),
            &["fds"],
        ),
        case(
            "lockCanvas stalls",
            good_log().replace("max_lock_ms=3", "max_lock_ms=3000"),
            good_services(),
            &["no stall"],
        ),
        case(
            "no frame posted",
            good_log().replace("frames posted=30", "frames posted=0"),
            good_services(),
            &["frames posted"],
        ),
    ]
}

/// `--self-test`: each case fails exactly the checks it names.
fn self_test() -> ExitCode {
    let display = DisplayModel::default();
    let mut all = true;
    let mut failures: Vec<Failure> = Vec::new();
    for c in self_cases() {
        let failed: Vec<&str> = evaluate(&c.app, &c.services, &display, SELF_TEST_UID)
            .into_iter()
            .filter(|k| !k.ok)
            .map(|k| k.name)
            .collect();
        // a run without counters stops early: only its own check is reported
        let holds = if c.failing == ["compositor counters"] {
            failed.contains(&"compositor counters")
        } else {
            failed == c.failing
        };
        all &= holds;
        println!(
            "composer: self-test {}: {} (failed: {failed:?})",
            c.name,
            if holds { "pass" } else { "FAIL" }
        );
        if !holds {
            failures.push(Failure::step(
                c.name,
                format!("failed {failed:?}, the case expects {:?}", c.failing),
            ));
        }
    }
    if all {
        ExitCode::SUCCESS
    } else {
        let verdict = Verdict {
            cmd: "composer",
            total: None,
            skipped: Vec::new(),
            failures,
        };
        println!("{}", verdict.line());
        ExitCode::FAILURE
    }
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.self_test {
        return Ok(self_test());
    }
    let _ = Layout::of(root)?;
    // atld answers with the monitor's refresh rate; the frame cadence is judged against it
    let display = run_display();
    let rt = Runtime::new(
        root,
        "composer",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "composer",
        args.verbose,
    )?
    .with_gralloc(root)?;
    // the display this gate judges against: atld takes it as given and never asks the desktop
    let rt = rt.with_monitor(display.to_arg());
    let rt = if args.break_view {
        rt.with_ui_break(root, "atl-composer/break-no-serve")?
    } else {
        rt
    };
    let work = rt.out.join("composer");
    // the client runs as the run's only package (atld `--run-class` takes the uid it is told)
    let app_uid = rt.first_app_uid();
    let apk = rt
        .apk
        .build(&root.join(FIXTURE), &work.join("apk"), &[], None, None)?;
    let m = manifest::read(&rt.apk.aapt2, &apk)?;
    println!(
        "composer: built {} ({} versionCode {})",
        apk.display(),
        m.name,
        m.version_code
    );
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: None,
        packages: vec![Package::base(apk.clone())],
        libraries: vec![],
        shell: Some(Shell {
            class: CLIENT_CLASS.to_owned(),
            uid: app_uid,
            name: CLIENT_NAME.to_owned(),
            args: vec![],
            boot_jars: vec![apk],
        }),
        log_tags: args.log_tags.clone(),
    };
    let started = Instant::now();
    let mut atld_child = rt.start_atld(&run)?;
    let status = loop {
        if let Some(s) = atld_child.try_wait()? {
            break Some(s);
        }
        if started.elapsed() > LIMIT {
            let _ = atld_child.kill();
            atld_child.wait()?;
            break None;
        }
        std::thread::sleep(POLL);
    };
    let read = atl_diag::logfiles::read;
    let app = read(&run.log(CLIENT_NAME));
    let services = read(&run.log("services"));
    if args.verbose {
        println!("---- client log\n{app}");
    }
    let mut ok = true;
    let mut failures: Vec<Failure> = Vec::new();
    let exited = status.is_some_and(|s| s.success());
    let atld = match status {
        Some(s) => format!("exited {s} (the client's status)"),
        None => format!("did not exit within {LIMIT:?}"),
    };
    println!(
        "composer: {} atld {atld}",
        if exited { "pass" } else { "FAIL" }
    );
    if !exited {
        failures.push(Failure::step("atld", atld));
    }
    ok &= exited;
    let samples = starvation::live();
    let (checks, starved) = judge(
        evaluate(&app, &services, &display, app_uid),
        &app,
        starvation::TIMERS,
        crate::wait::derived_need,
        samples.as_ref(),
    );
    for c in checks {
        println!(
            "composer: {} {}: {}",
            if c.ok { "pass" } else { "FAIL" },
            c.name,
            c.detail
        );
        if !c.ok {
            failures.push(Failure::step(c.name, c.detail.clone()));
        }
        ok &= c.ok;
    }
    if let Some(l) = last_counters(&app) {
        println!("{l}");
    }
    for l in app.lines().filter(|l| l.contains("diag: ")) {
        println!("composer: counted {l}");
    }
    for l in counter_lines(&services) {
        println!("composer: services counted {l}");
    }
    if !ok {
        println!("---- atld log\n{}", tail(&read(&run.atld_log()), TAIL));
        println!("---- client log (last {TAIL} lines)\n{}", tail(&app, TAIL));
        println!(
            "---- services log (last {TAIL} lines)\n{}",
            tail(&services, TAIL)
        );
        let verdict = Verdict {
            cmd: "composer",
            total: None,
            skipped: Vec::new(),
            failures,
        };
        println!("{}", verdict.line());
    }
    // a starved cadence or binder wait counts only as the run's sole fault
    Ok(if let (true, Some((name, ruling))) = (ok, &starved) {
        starvation::undecided("composer", name, ruling)
    } else if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every self-test case fails exactly the checks it names.
    #[test]
    fn self_cases_hold() {
        let display = DisplayModel::default();
        for c in self_cases() {
            let failed: Vec<&str> = evaluate(&c.app, &c.services, &display, SELF_TEST_UID)
                .into_iter()
                .filter(|k| !k.ok)
                .map(|k| k.name)
                .collect();
            if c.failing == ["compositor counters"] {
                assert!(failed.contains(&"compositor counters"), "{}", c.name);
            } else {
                assert_eq!(failed, c.failing, "{}", c.name);
            }
        }
    }

    /// The published FNV-1a 64 test vectors, as atl-composer's sink checks its own.
    #[test]
    fn fnv1a64_known_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    /// Frame 0 by hand from the formula: (r, g, b) = (0, 17, 255), so the quadrants are (0, 17, 255), (17, 255, 0), (255, 0, 17) and (255 - 0, 255 - 17, 255 - 255) = (255, 238, 0); the corners and the quadrant boundaries.
    #[test]
    fn expected_pixels_follow_the_formula() {
        let p = expected_pixels(0);
        assert_eq!(p.len(), 64 * 64 * 4);
        let at = |x: usize, y: usize| &p[(y * 64 + x) * 4..][..4];
        assert_eq!(at(0, 0), [0, 17, 255, 255]);
        assert_eq!(at(31, 31), [0, 17, 255, 255]);
        assert_eq!(at(32, 0), [17, 255, 0, 255]);
        assert_eq!(at(0, 32), [255, 0, 17, 255]);
        assert_eq!(at(63, 63), [255, 238, 0, 255]);
        // frame 30: r = 37 * 30 mod 256 = 1110 - 1024 = 86, g = (91 * 30 + 17) mod 256 = 2747 - 2560 = 187, b = (255 - 150) mod 256 = 105
        assert_eq!(&expected_pixels(30)[..4], [86, 187, 105, 255]);
    }

    const S: i64 = 1_000_000_000;

    /// Samples every 0.5 s over 0..2 s: the gate stalled `stall_ms`, ran `own_ms`, the host busy `busy_ms` per half second.
    fn load(stall_ms: u64, own_ms: u64, busy_ms: u64) -> Samples {
        load_for(stall_ms, own_ms, busy_ms, 2)
    }

    /// [`load`] over 0..`seconds` s.
    fn load_for(stall_ms: u64, own_ms: u64, busy_ms: u64, seconds: u64) -> Samples {
        Samples(
            (0..=2 * seconds)
                .map(|i| atl_host_load::Sample {
                    at_ns: i as i64 * S / 2,
                    wall_ns: 1000 * S + i as i64 * S / 2,
                    gate: Some(atl_host_load::GateReading {
                        stall_us: i * stall_ms * 1000,
                        usage_us: i * own_ms * 1000,
                    }),
                    busy_us: Some(i * busy_ms * 1000),
                    ..Default::default()
                })
                .collect(),
        )
    }

    /// land-q321's wall loop: 481.7 ms, inside its 488 ms bound (29 periods x 1.01). OVERRUN_WALL_TO: 533 ms, past it.
    const Q321_WALL_TO: u64 = 1_000_000_000 + 481_720_648;
    const OVERRUN_WALL_TO: u64 = 1_533_000_000;

    /// The names of the red checks and whether a ruling left one undecided, for the good run with frame steps `steps` (us) and a wall loop ending at `wall_to_ns` (it starts at 1 s), judged on `samples`.
    fn judged_steps(
        steps: &[u64],
        wall_to_ns: u64,
        need: Option<u64>,
        samples: Option<&Samples>,
    ) -> (Vec<&'static str>, bool) {
        let app = good_log_with(steps)
            .replace("wall_to_ns=1484300000", &format!("wall_to_ns={wall_to_ns}"));
        let checks = evaluate(
            &app,
            &good_services(),
            &DisplayModel::default(),
            SELF_TEST_UID,
        );
        let (kept, starved) = judge(
            checks,
            &app,
            starvation::TIMERS,
            |_| need.map(Duration::from_millis),
            samples,
        );
        let red = kept.iter().filter(|c| !c.ok).map(|c| c.name).collect();
        (red, starved.is_some_and(|(_, r)| r.supply().is_some()))
    }

    /// The frame cadence check's detail (its gate line) for `app`, judged on its own.
    fn frame_detail(app: &str) -> String {
        evaluate(
            app,
            &good_services(),
            &DisplayModel::default(),
            SELF_TEST_UID,
        )
        .into_iter()
        .find(|c| c.name == "frame cadence")
        .expect("the frame cadence check")
        .detail
    }

    /// The red checks and the undecided check's name for the good log + `extra`, judged over `timers` on `samples`.
    fn binder_judged(
        extra: &str,
        timers: &[starvation::Timer],
        samples: &Samples,
    ) -> (Vec<&'static str>, Option<&'static str>) {
        let app = good_log() + extra;
        let checks = evaluate(
            &app,
            &good_services(),
            &DisplayModel::default(),
            SELF_TEST_UID,
        );
        let (kept, starved) = judge(checks, &app, timers, |_| None, Some(samples));
        let red = kept.iter().filter(|c| !c.ok).map(|c| c.name).collect();
        (red, starved.map(|(name, _)| name))
    }

    /// libbinder's wait line, stamped wall 1001 s = mono 1 s: a fired 1 s timer over 0..1 s.
    fn binder_line() -> String {
        format!(
            "{} 7 1 W ServiceManagerCppClient: Waited one second for SurfaceFlingerAIDL\n",
            crate::window::stamp_text(1_001_000)
        )
    }

    /// The gate's binder timer with a measured need of 100 ms (the real one is unset, so its ruling is always judged).
    fn measured_binder() -> [starvation::Timer; 1] {
        let real = starvation::TIMERS
            .iter()
            .find(|t| t.fired == crate::window::UNSERVED_WAIT)
            .expect("the binder timer row");
        [starvation::Timer {
            name: real.name,
            fired: real.fired,
            period: starvation::Period::Fixed(Duration::from_secs(1)),
            need: starvation::Need::Fixed(Duration::from_millis(100)),
            log: real.log,
        }]
    }

    /// A binder wait line alone is ruled by its timer: 980 ms of its 1 s stalled, 20 ms left < need 100 ms -> undecided as `no unserved-service wait`. The gate's timer (need unset) is judged
    /// and the check stays red; so does a quiet host.
    #[test]
    fn a_binder_wait_alone_is_ruled_by_its_timer() {
        let starved = load(490, 5, 500);
        let wait = binder_line();
        assert_eq!(
            binder_judged(&wait, &measured_binder(), &starved),
            (vec![], Some("no unserved-service wait"))
        );
        let red = (vec!["no unserved-service wait"], None);
        assert_eq!(binder_judged(&wait, starvation::TIMERS, &starved), red);
        assert_eq!(
            binder_judged(&wait, &measured_binder(), &load(10, 5, 500)),
            red
        );
    }

    /// A crash beside an excused binder wait stays red: only the timer's own check leaves, so the run fails.
    #[test]
    fn a_crash_next_to_a_binder_wait_is_never_excused() {
        let starved = load(490, 5, 500);
        let crash = binder_line() + "7 1 1 E AndroidRuntime: FATAL EXCEPTION: main\n";
        assert_eq!(
            binder_judged(&crash, &measured_binder(), &starved),
            (vec!["no crash"], Some("no unserved-service wait"))
        );
    }

    /// A step of two periods is one skipped vsync on the grid: the frame cadence passes on a quiet host, on a starved one, and inside an on-time loop (AOSP counts the skip as jank, not a source fault). Its line counts it.
    #[test]
    fn a_step_of_two_periods_passes() {
        let skip = step_at(9, 33_333);
        assert_eq!(
            judged_steps(&skip, Q321_WALL_TO, Some(483), None),
            (vec![], false)
        );
        assert_eq!(
            judged_steps(&skip, OVERRUN_WALL_TO, Some(100), Some(&load(490, 5, 500))),
            (vec![], false)
        );
        assert!(frame_detail(&good_log_with(&skip)).contains("skipped_periods=1"));
    }

    /// land-q321's and the 12-04 reds as skips: means 17241 and 17816 are 30 and 31 periods over 29 intervals, one and two skipped vsyncs, every step on the grid. Both pass, quiet or starved.
    #[test]
    fn the_12_04_reds_pass_as_skipped_vsyncs() {
        let one = step_at(9, 33_333);
        let mut two = step_at(9, 33_333);
        two[19] = 33_333;
        assert_eq!(
            judged_steps(&one, Q321_WALL_TO, Some(483), Some(&load(0, 5, 10))),
            (vec![], false)
        );
        assert_eq!(
            judged_steps(&two, Q321_WALL_TO, Some(483), Some(&load(490, 5, 500))),
            (vec![], false)
        );
        assert!(frame_detail(&good_log_with(&one)).contains("skipped_periods=1"));
        assert!(frame_detail(&good_log_with(&two)).contains("skipped_periods=2"));
    }

    /// A step of 1.5 periods is on no grid point: red inside a loop within its bound, on a quiet host and a starved one (no late wait to blame).
    #[test]
    fn a_step_of_one_and_a_half_periods_inside_an_on_time_loop_is_red() {
        let off = step_at(9, 25_000);
        let red = (vec!["frame cadence"], false);
        assert_eq!(
            judged_steps(&off, Q321_WALL_TO, Some(483), Some(&load(490, 5, 500))),
            red
        );
        assert_eq!(
            judged_steps(&off, Q321_WALL_TO, Some(483), Some(&load(0, 5, 10))),
            red
        );
    }

    /// The same step over a loop past its bound: undecided on a starved host (starvation can make a frame loop late), red on a quiet host, with need unset, or without samples.
    #[test]
    fn a_step_of_one_and_a_half_periods_on_a_starved_host_is_undecided() {
        let off = step_at(9, 25_000);
        let starved = load(490, 5, 500);
        let red = (vec!["frame cadence"], false);
        assert_eq!(
            judged_steps(&off, OVERRUN_WALL_TO, Some(100), Some(&starved)),
            (vec![], true)
        );
        assert_eq!(
            judged_steps(&off, OVERRUN_WALL_TO, Some(100), Some(&load(10, 5, 10))),
            red
        );
        assert_eq!(
            judged_steps(&off, OVERRUN_WALL_TO, None, Some(&starved)),
            red
        );
        assert_eq!(judged_steps(&off, OVERRUN_WALL_TO, Some(100), None), red);
    }

    /// A step under half a period (k = 0) is never starvation's: red over a loop past its bound on a starved host.
    #[test]
    fn an_early_step_is_never_excused() {
        assert_eq!(
            judged_steps(
                &step_at(9, 8_333),
                OVERRUN_WALL_TO,
                Some(100),
                Some(&load(490, 5, 500))
            ),
            (vec!["frame cadence"], false)
        );
    }

    /// Fewer steps than the client's intervals: red whatever the host.
    #[test]
    fn a_missing_step_is_judged() {
        let steps = good_steps();
        assert_eq!(
            judged_steps(
                &steps[..28],
                Q321_WALL_TO,
                Some(483),
                Some(&load(490, 5, 500))
            ),
            (vec!["frame cadence"], false)
        );
    }

    /// Steps against the 60 Hz period (16666.67 us = 1e9 / 60 ns, literal): k - 1 summed over the grid steps is the skipped count; a step one client unit or more off the grid, and a zero step, are off.
    #[test]
    fn grid_steps_count_whole_periods_within_one_unit() {
        let period = 16_666.67;
        assert_eq!(
            grid_steps(&[16_666, 16_667, 33_333, 50_000], period),
            (3, vec![])
        );
        assert_eq!(
            grid_steps(&[16_668, 0, 8_333, 25_000], period),
            (0, vec![16_668, 0, 8_333, 25_000])
        );
    }

    /// The per_frame line's steps: frame 0 is no step; a line that is missing or renamed is no steps.
    #[test]
    fn frame_steps_reads_the_per_frame_line() {
        assert_eq!(
            frame_steps(&per_frame_line(&[16_666, 33_333])),
            Some(vec![16_666, 33_333])
        );
        assert_eq!(
            frame_steps(&good_log().replace("vsync per_frame", "vsync per-frame")),
            None
        );
    }

    /// The good log with its lock line replaced by `max_lock_ms=<ms>` and, when given, `max_lock_at_ns=<at>`.
    fn lock_log(ms: u64, at: Option<u64>) -> String {
        let at = at.map_or_else(String::new, |at| format!(" max_lock_at_ns={at}"));
        good_log().replace(
            "max_lock_ms=3 max_lock_at_ns=500000000",
            &format!("max_lock_ms={ms}{at}"),
        )
    }

    /// The red checks and the undecided check's name for `app`, the lock's need 100 ms (a test's, not a product's) and the other waits' unset.
    fn lock_judged(app: &str, samples: &Samples) -> (Vec<&'static str>, Option<&'static str>) {
        let checks = evaluate(
            app,
            &good_services(),
            &DisplayModel::default(),
            SELF_TEST_UID,
        );
        let need = |name: &str| (name == LOCK_WAIT).then(|| Duration::from_millis(100));
        let (kept, starved) = judge(checks, app, starvation::TIMERS, need, Some(samples));
        let red = kept.iter().filter(|c| !c.ok).map(|c| c.name).collect();
        (red, starved.map(|(name, _)| name))
    }

    /// A 3 s lockCanvas from 0.5 s on a host that stalled the gate 490 of every 500 ms (~2940 ms of 0.5..3.5 s): 60 ms of its 3000 is the host's own, below need 100 ms -> undecided.
    #[test]
    fn a_long_lock_on_a_starved_host_is_undecided() {
        let starved = load_for(490, 5, 500, 4);
        assert_eq!(
            lock_judged(&lock_log(3000, Some(500_000_000)), &starved),
            (vec![], Some("no stall"))
        );
    }

    /// The same 3 s lock with no stall on the host (the BLASTBufferQueue's dequeue timeout): judged red.
    #[test]
    fn a_blocked_lock_without_stall_is_judged() {
        let quiet = load_for(0, 5, 500, 4);
        assert_eq!(
            lock_judged(&lock_log(3000, Some(500_000_000)), &quiet),
            (vec!["no stall"], None)
        );
    }

    /// A long lock whose start the client did not print has no span to rule over: judged red, whatever the host did.
    #[test]
    fn a_lock_without_its_start_is_judged() {
        let starved = load_for(490, 5, 500, 4);
        assert_eq!(
            lock_judged(&lock_log(3000, None), &starved),
            (vec!["no stall"], None)
        );
    }

    /// The counters line's fields are read by exact key: `transactions` is not `transactions_applied`.
    #[test]
    fn field_matches_whole_keys() {
        let line = "composer: counters transactions=30 transactions_applied=29";
        assert_eq!(field(line, "transactions"), Some(30));
        assert_eq!(field(line, "transactions_applied"), Some(29));
        assert_eq!(field(line, "missing"), None);
    }
}
