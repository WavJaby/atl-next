// SPDX-License-Identifier: AGPL-3.0-or-later
//! The drive step `record FILE... FPS MS`: the window's content captured every 1/FPS s for MS ms on a thread of its own while later steps run, then encoded with ffmpeg into each FILE by its extension.
//! Frames go to PNG files in a frame dir of the run's log dir (a writer thread, so encoding a PNG does not delay the next capture), each with its capture time; the encode reads them through an
//! ffconcat list whose per-frame durations are the measured gaps, so the clip plays at true speed whatever rate the captures reached. Captures are paced, never caught up: a late capture moves the schedule.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::screencopy::Grabber;

/// The deps.toml row of the encoder.
pub const FFMPEG_ROW: &str = "ffmpeg";
/// Widest frame of an animated WebP/GIF: the README budget of 640-720 px (one column of github.com's README view), down-scaled only.
const IMAGE_WIDTH: u32 = 720;
/// Widest frame of an MP4: 720p, the P8D budget; down-scaled only.
const VIDEO_WIDTH: u32 = 1280;
/// Colours of a GIF palette: 128 keeps a flat UI clean while halving the palette's share of the file (plan H5 budget).
const GIF_COLOURS: u32 = 128;
/// libwebp quality (0-100): 75 is cwebp's default, lossy; a flat UI shows no artefacts there.
const WEBP_QUALITY: u32 = 75;
/// x264 constant rate factor: 23 is x264's default, visually clean for UI motion.
const MP4_CRF: u32 = 23;
/// Captures waiting for the PNG writer before the capture thread blocks: bounds memory (a 1280x800 frame is 4 MB).
const QUEUE: usize = 32;

/// An output format, by the file's extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Webp,
    Gif,
    Mp4,
}

impl Format {
    pub fn of(file: &Path) -> Result<Format> {
        match file.extension().and_then(|e| e.to_str()) {
            Some("webp") => Ok(Format::Webp),
            Some("gif") => Ok(Format::Gif),
            Some("mp4") => Ok(Format::Mp4),
            _ => bail!("record: {} is not .webp, .gif or .mp4", file.display()),
        }
    }

    /// ffmpeg's output options: scale (down only, even sizes), codec, no audio, no metadata (privacy rule: nothing of the host in the file).
    pub fn args(self) -> Vec<String> {
        let scale = |w: u32| format!("scale='min({w},iw)':-2:flags=lanczos");
        let mut a: Vec<String> = Vec::new();
        let mut push = |s: &[&str]| a.extend(s.iter().map(|s| (*s).to_owned()));
        match self {
            Format::Webp => {
                let vf = scale(IMAGE_WIDTH);
                let q = WEBP_QUALITY.to_string();
                push(&["-vf", &vf, "-c:v", "libwebp_anim", "-quality", &q]);
                push(&["-compression_level", "6", "-loop", "0"]);
            }
            Format::Gif => {
                let vf = format!(
                    "{},split[a][b];[a]palettegen=max_colors={GIF_COLOURS}:stats_mode=diff[p];[b][p]paletteuse=dither=bayer",
                    scale(IMAGE_WIDTH)
                );
                push(&["-vf", &vf, "-loop", "0"]);
            }
            Format::Mp4 => {
                let vf = format!("{},format=yuv420p", scale(VIDEO_WIDTH));
                let crf = MP4_CRF.to_string();
                push(&["-vf", &vf, "-c:v", "libx264", "-crf", &crf]);
                push(&["-preset", "slow", "-movflags", "+faststart"]);
            }
        }
        push(&["-fps_mode", "vfr", "-an", "-map_metadata", "-1"]);
        a
    }
}

/// The frame file of capture `i`.
fn frame_name(i: usize) -> String {
    format!("f{i:05}.png")
}

/// The ffconcat list of `stamps` (capture times from the start): each frame lasts until the next capture; the last one a `period` (no next capture to measure). The last file is listed twice, as the concat demuxer wants for its duration to count.
pub fn concat_list(stamps: &[Duration], period: Duration) -> String {
    let mut s = String::from("ffconcat version 1.0\n");
    for (i, t) in stamps.iter().enumerate() {
        let next = stamps.get(i + 1).copied().unwrap_or(*t + period);
        let d = next.saturating_sub(*t).as_secs_f64();
        s.push_str(&format!("file '{}'\nduration {d:.6}\n", frame_name(i)));
    }
    if let Some(last) = stamps.len().checked_sub(1) {
        s.push_str(&format!("file '{}'\n", frame_name(last)));
    }
    s
}

/// What a recording got: capture times, how long each capture took, how many frames were not one colour, the app's presents over the span.
#[derive(Debug, Default)]
pub struct Frames {
    pub dir: PathBuf,
    pub stamps: Vec<Duration>,
    pub capture_ms: Vec<f64>,
    pub varied: usize,
    pub span: Duration,
    pub presents: u64,
    pub size: (u32, u32),
    /// Time the capture thread waited for the PNG writer (its queue full): a rate below the asked one with a large stall is the writer's, not the compositor's.
    pub stall: Duration,
}

impl Frames {
    /// Fails a recording with no frame or with every frame one colour (as `shot` fails a blank capture).
    pub fn check(&self) -> Result<()> {
        ensure!(!self.stamps.is_empty(), "record: zero frames captured");
        ensure!(
            self.varied > 0,
            "record: all {} frames are one colour",
            self.stamps.len()
        );
        Ok(())
    }

    /// `n frames over S s = R/s, capture ms mean/p95/max, app fps`.
    pub fn summary(&self) -> String {
        let n = self.stamps.len();
        let secs = self.span.as_secs_f64().max(f64::EPSILON);
        let mut ms = self.capture_ms.clone();
        ms.sort_by(f64::total_cmp);
        let mean = ms.iter().sum::<f64>() / n.max(1) as f64;
        let p95 = ms
            .get((n * 95 / 100).min(n.saturating_sub(1)))
            .copied()
            .unwrap_or(0.0);
        let max = ms.last().copied().unwrap_or(0.0);
        format!(
            "{n} frames {}x{} over {secs:.1} s = {:.1}/s, capture ms mean {mean:.1} p95 {p95:.1} max {max:.1}, writer stall {} ms, app {:.1} fps",
            self.size.0,
            self.size.1,
            n as f64 / secs,
            self.stall.as_millis(),
            self.presents as f64 / secs
        )
    }
}

/// A recording in progress.
pub struct Recording {
    pub files: Vec<PathBuf>,
    pub period: Duration,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<Frames>>,
}

/// What the capture thread needs from the driver.
pub struct Source {
    pub grabber: Grabber,
    /// The content's rectangle on the output (x, y, w, h).
    pub rect: (u32, u32, u32, u32),
    /// Scenes the app presented so far.
    pub presents: Box<dyn Fn() -> u64 + Send>,
    /// Deliberate failure: every frame blanked before its check.
    pub blank: bool,
}

impl Recording {
    /// Starts capturing at `fps` for `ms` into the empty frame dir `dir`.
    pub fn start(
        files: Vec<PathBuf>,
        src: Source,
        fps: u64,
        ms: u64,
        dir: PathBuf,
    ) -> Result<Recording> {
        ensure!(fps > 0 && ms > 0, "record needs FPS > 0 and MS > 0");
        if dir.exists() {
            std::fs::remove_dir_all(&dir).with_context(|| format!("emptying {}", dir.display()))?;
        }
        std::fs::create_dir_all(&dir)?;
        let period = Duration::from_secs_f64(1.0 / fps as f64);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let span = Duration::from_millis(ms);
        let thread = std::thread::Builder::new()
            .name("record".into())
            .spawn(move || capture(src, period, span, dir, &flag))?;
        Ok(Recording {
            files,
            period,
            stop,
            thread,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Waits for the span to end (`abort`: stops it now) and returns the frames.
    pub fn join(self, abort: bool) -> Result<Frames> {
        if abort {
            self.stop.store(true, Ordering::Relaxed);
        }
        self.thread
            .join()
            .map_err(|_| anyhow::anyhow!("the record thread panicked"))?
    }
}

fn capture(
    mut src: Source,
    period: Duration,
    span: Duration,
    dir: PathBuf,
    stop: &AtomicBool,
) -> Result<Frames> {
    let (tx, rx) = mpsc::sync_channel::<(usize, crate::screencopy::Image)>(QUEUE);
    let out = dir.clone();
    let writer = std::thread::Builder::new()
        .name("record-png".into())
        .spawn(move || -> Result<()> {
            for (i, image) in rx {
                image.write_png_with(&out.join(frame_name(i)), png::Compression::Fast)?;
            }
            Ok(())
        })?;
    let mut f = Frames {
        dir,
        ..Frames::default()
    };
    let first = (src.presents)();
    let start = Instant::now();
    let mut next = start;
    let mut result = Ok(());
    while start.elapsed() < span && !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        next += period;
        let t0 = Instant::now();
        let mut image = match src.grabber.grab(Some(src.rect)) {
            Ok(i) => i,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let done = Instant::now();
        f.capture_ms.push((done - t0).as_secs_f64() * 1000.0);
        f.stamps.push(done - start);
        if src.blank {
            image.rgba.fill(0);
        }
        if !image.is_blank() {
            f.varied += 1;
        }
        f.size = (image.width, image.height);
        let queued = Instant::now();
        if tx.send((f.stamps.len() - 1, image)).is_err() {
            break;
        }
        f.stall += queued.elapsed();
        // late: the schedule restarts from now, no burst to catch up
        next = next.max(Instant::now());
    }
    f.span = start.elapsed();
    f.presents = (src.presents)().saturating_sub(first);
    drop(tx);
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("the PNG writer panicked"))??;
    result.map(|()| f)
}

/// Encodes `frames` into `file` with `ffmpeg` (format by extension). On failure the frame dir and its list stay, and the error carries the command to rerun.
pub fn encode(ffmpeg: &str, frames: &Frames, period: Duration, file: &Path) -> Result<()> {
    let format = Format::of(file)?;
    let list = frames.dir.join("frames.ffconcat");
    std::fs::write(&list, concat_list(&frames.stamps, period))?;
    if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ])
    .arg(&list)
    .args(format.args())
    .arg(file);
    let shown = format!("{cmd:?}");
    let out = cmd
        .output()
        .with_context(|| format!("running {shown} (deps.toml row `{FFMPEG_ROW}`)"))?;
    ensure!(
        out.status.success(),
        "{shown} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_by_extension() {
        assert_eq!(Format::of(Path::new("a/demo.webp")).unwrap(), Format::Webp);
        assert_eq!(Format::of(Path::new("demo.gif")).unwrap(), Format::Gif);
        assert_eq!(Format::of(Path::new("demo.mp4")).unwrap(), Format::Mp4);
        assert!(Format::of(Path::new("demo.png")).is_err());
        assert!(Format::of(Path::new("demo")).is_err());
    }

    #[test]
    fn every_format_strips_metadata_and_audio() {
        for f in [Format::Webp, Format::Gif, Format::Mp4] {
            let a = f.args().join(" ");
            assert!(a.contains("-map_metadata -1") && a.contains("-an"), "{a}");
        }
        let mp4 = Format::Mp4.args().join(" ");
        assert!(
            mp4.contains("libx264") && mp4.contains("yuv420p") && mp4.contains("+faststart"),
            "{mp4}"
        );
    }

    #[test]
    fn concat_durations_are_the_capture_gaps() {
        // captures at 0, 100, 250 ms; the last lasts one period (100 ms)
        let stamps = [0, 100, 250].map(Duration::from_millis);
        let list = concat_list(&stamps, Duration::from_millis(100));
        assert_eq!(
            list,
            "ffconcat version 1.0\nfile 'f00000.png'\nduration 0.100000\nfile 'f00001.png'\nduration 0.150000\nfile 'f00002.png'\nduration 0.100000\nfile 'f00002.png'\n"
        );
    }

    #[test]
    fn zero_frames_and_one_colour_fail() {
        let none = Frames::default();
        assert!(
            none.check()
                .unwrap_err()
                .to_string()
                .contains("zero frames")
        );
        let blank = Frames {
            stamps: vec![Duration::ZERO; 3],
            capture_ms: vec![1.0; 3],
            ..Frames::default()
        };
        assert!(
            blank
                .check()
                .unwrap_err()
                .to_string()
                .contains("one colour")
        );
        let ok = Frames { varied: 1, ..blank };
        ok.check().unwrap();
    }
}
