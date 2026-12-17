// SPDX-License-Identifier: AGPL-3.0-or-later
//! The window's presented frame count and elapsed time, one line per window: the `composer: fps ...` line, so a run tells its frame rate and the sizes it ran at without parsing the toolkit's stderr.
//! The rate is presented / elapsed, computed by the reader (run-apk): `presented` alone is a count, never frames per second.
//! One line per completed window while frames flow, none while idle (diagnostics F4: no per-frame flood). Toolkit-neutral: the caller passes times and sizes.

/// Nominal aggregation window, 1 s: a window's count is then 1 frame of rate resolution, and a size change shows within a second.
/// A window closes at the first event at or past start + PERIOD_NS, so its length is PERIOD_NS plus the gap to that event (`Second::elapsed_ns`).
pub const PERIOD_NS: u64 = 1_000_000_000;
/// The fps line's `elapsed_us` unit.
const NS_PER_US: u64 = 1_000;

/// A width x height in pixels.
pub type Size = (u32, u32);

/// One completed window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Second {
    /// Frames presented in the window: a count, not a rate.
    pub presented: u64,
    /// Scenes the window took from the mailbox in it (presented + refused).
    pub taken: u64,
    /// The app buffer of the last frame in the window (the largest buffer on screen).
    pub buffer: Size,
    /// The window's size at that frame.
    pub window: Size,
    /// Window start -> closing event, ns (>= PERIOD_NS). Rate = presented / elapsed; an idle gap inside the window is part of it.
    pub elapsed_ns: u64,
}

impl Second {
    /// `composer: fps presented=<n> taken=<n> buffer=<W>x<H> window=<W>x<H> elapsed_us=<n>` (run-apk's summary reads it).
    pub fn line(&self) -> String {
        format!(
            "composer: fps presented={} taken={} buffer={}x{} window={}x{} elapsed_us={}",
            self.presented,
            self.taken,
            self.buffer.0,
            self.buffer.1,
            self.window.0,
            self.window.1,
            self.elapsed_ns / NS_PER_US
        )
    }
}

/// The meter: frames since the open window started at the first frame after the last one closed.
#[derive(Debug, Default)]
pub struct FrameRate {
    /// Start of the open window, and the `taken` total then.
    start: Option<(u64, u64)>,
    presented: u64,
    /// Frames presented since the start (the first-frame signal reads it).
    total: u64,
    last: Option<(Size, Size)>,
}

impl FrameRate {
    /// Frames presented so far.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// A take at `time_ns` (monotonic); `taken` is the mailbox's running total, `shown` the frame's (buffer, window) sizes when it was presented, None when refused.
    /// Returns the window this call closed: the first event at or past start + [`PERIOD_NS`] closes it and opens the next at its own time, so an idle gap is never counted as a window.
    /// The closed window's `elapsed_ns` runs from its start to this event.
    pub fn record(
        &mut self,
        time_ns: u64,
        taken: u64,
        shown: Option<(Size, Size)>,
    ) -> Option<Second> {
        let mut closed = None;
        if let Some((start, taken_then)) = self.start
            && time_ns >= start + PERIOD_NS
        {
            // the closing event belongs to the next window: `taken` minus this one
            if let Some((buffer, window)) = self.last {
                closed = Some(Second {
                    presented: self.presented,
                    taken: taken.saturating_sub(1).saturating_sub(taken_then),
                    buffer,
                    window,
                    elapsed_ns: time_ns - start,
                });
            }
            self.start = None;
        }
        if self.start.is_none() {
            self.start = Some((time_ns, taken.saturating_sub(1)));
            self.presented = 0;
            self.last = None;
        }
        if let Some(sizes) = shown {
            self.presented += 1;
            self.total += 1;
            self.last = Some(sizes);
        }
        closed
    }
}

/// The largest buffer in a scene: the app's main surface (several surfaces: the one with the most pixels).
pub fn largest_buffer(scene: &atl_compositor::scene::Scene) -> Size {
    scene
        .quads
        .iter()
        .filter_map(atl_compositor::scene::Quad::buffer)
        .map(|b| (b.buffer.width.max(0) as u32, b.buffer.height.max(0) as u32))
        .max_by_key(|&(w, h)| u64::from(w) * u64::from(h))
        .unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const NS_PER_S: f64 = 1_000_000_000.0;
    const B: Size = (447, 745);
    const W: Size = (480, 800);

    /// The rate a reader derives from a window's fields: frames / elapsed, in frames per second.
    fn fps(s: &Second) -> f64 {
        s.presented as f64 * NS_PER_S / s.elapsed_ns as f64
    }

    /// Frames every 100 ms from t=0: the frame at t=1000 ms closes [0, 1000) holding t=0..900 = 10 frames, 10 takes; nothing closes before it.
    #[test]
    fn ten_frames_a_second() {
        let mut m = FrameRate::default();
        for i in 0..10 {
            assert_eq!(
                m.record(i * 100 * MS, i + 1, Some((B, W))),
                None,
                "frame {i}"
            );
        }
        let s = m.record(1000 * MS, 11, Some((B, W))).expect("closed");
        assert_eq!(
            s,
            Second {
                presented: 10,
                taken: 10,
                buffer: B,
                window: W,
                elapsed_ns: 1000 * MS,
            }
        );
        assert_eq!(
            s.line(),
            "composer: fps presented=10 taken=10 buffer=447x745 window=480x800 elapsed_us=1000000"
        );
        assert_eq!(m.total(), 11);
    }

    /// A refused take counts in `taken`, not `presented`; after a 5 s gap the next frame closes only the window before it (2 presented, 3 taken) and opens a fresh one.
    /// The idle gap (200 ms -> 5200 ms) is inside the closed window: elapsed 5.2 s, so its rate is 2 / 5.2 s = 0.38 fps.
    #[test]
    fn refused_and_idle_gap() {
        let mut m = FrameRate::default();
        assert_eq!(m.record(0, 1, Some((B, W))), None);
        assert_eq!(m.record(100 * MS, 2, None), None);
        assert_eq!(m.record(200 * MS, 3, Some(((121, 175), W))), None);
        let s = m.record(5200 * MS, 4, Some((B, W))).expect("closed");
        assert_eq!(
            s,
            Second {
                presented: 2,
                taken: 3,
                buffer: (121, 175),
                window: W,
                elapsed_ns: 5200 * MS,
            }
        );
        assert_eq!(
            m.record(6100 * MS, 5, Some((B, W))),
            None,
            "window opened at 5200 ms"
        );
    }

    /// 2 Hz steady: a window opened at a frame holds it and the frame 500 ms later, then closes at the frame 1000 ms in.
    /// 2 frames / 1 s = 2.0 per window, exact; windows close at 1, 2 and 3 s.
    #[test]
    fn steady_500ms_is_two_per_window() {
        let mut m = FrameRate::default();
        let mut closed = Vec::new();
        for k in 0..=6 {
            closed.extend(m.record(k * 500 * MS, k + 1, Some((B, W))));
        }
        assert_eq!(closed.len(), 3);
        for s in &closed {
            assert_eq!((s.presented, s.elapsed_ns), (2, 1000 * MS));
            assert!(s.elapsed_ns >= PERIOD_NS);
            assert_eq!(fps(s), 2.0);
        }
    }

    /// 60 Hz steady, period 16_666_667 ns (1/60 s rounded to ns): frames 0..=59 precede 1 s, frame 60 (60 periods = 1.000000020 s) closes.
    /// 60 frames over 60 periods: rate = 1 / period = 59.9999988; the ns rounding is 0.33 ns / 16.67 ms = 2e-8 relative = 1.2e-6 fps, so the 0.001 tolerance is a ~800x margin.
    #[test]
    fn steady_16_67ms_is_sixty_per_window() {
        const PERIOD_60HZ_NS: u64 = 16_666_667;
        let mut m = FrameRate::default();
        let closed: Vec<Second> = (0..=60)
            .filter_map(|k| m.record(k * PERIOD_60HZ_NS, k + 1, Some((B, W))))
            .collect();
        assert_eq!(closed.len(), 1);
        let s = closed[0];
        assert_eq!((s.presented, s.elapsed_ns), (60, 60 * PERIOD_60HZ_NS));
        assert!(s.elapsed_ns >= PERIOD_NS);
        assert!((fps(&s) - 60.0).abs() < 0.001, "{}", fps(&s));
    }

    /// 2 Hz jittered: intervals 470, 510, 530 ms (max deviation J = 30 ms from 500 ms).
    /// Frames 0, 470, 980 precede 1 s, so the window holds 3 (the old line's `presented=3`) and closes at 1510 ms.
    /// Bound: a window's rate = k / (sum of its k intervals) = 1 / mean interval, each interval in [500 - J, 500 + J], so |rate - 2| <= 2J / (500 - J) = 0.128.
    #[test]
    fn jittered_2hz_three_frames_is_two() {
        const J_MS: f64 = 30.0;
        let mut m = FrameRate::default();
        let mut closed = Vec::new();
        for (i, t) in [0, 470, 980, 1510].into_iter().enumerate() {
            closed.extend(m.record(t * MS, i as u64 + 1, Some((B, W))));
        }
        assert_eq!(closed.len(), 1);
        let s = closed[0];
        assert_eq!((s.presented, s.elapsed_ns), (3, 1510 * MS));
        assert!(s.elapsed_ns >= PERIOD_NS);
        assert!((fps(&s) - 3.0 / 1.51).abs() < 1e-9, "{}", fps(&s));
        let bound = 2.0 * J_MS / (500.0 - J_MS);
        assert!(
            (fps(&s) - 2.0).abs() <= bound,
            "{} vs bound {bound}",
            fps(&s)
        );
    }
}
