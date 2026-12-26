// SPDX-License-Identifier: AGPL-3.0-or-later
//! `Readback` tier counter: frames copied, plus the cost of each copy, one line per >= 1 s of readback activity (never per frame) and one at the first frame, so a run shows the tier ran before its first period ends.
//! The period's record and its line are atl-egl-host report.rs `ReadbackPeriod`.

use std::time::{Duration, Instant};

use atl_egl_host::report::ReadbackPeriod;

/// A line covers at least this much time: the rate limit.
const LINE_PERIOD: Duration = Duration::from_secs(1);

/// One stage's timings since the last line.
#[derive(Default, Clone, Copy)]
struct Stage {
    n: u64,
    sum: Duration,
    max: Duration,
}

impl Stage {
    fn add(&mut self, d: Duration) {
        self.n += 1;
        self.sum += d;
        self.max = self.max.max(d);
    }

    /// (mean, max) in us; a stage with no sample is 0/0.
    fn mean_max_us(&self) -> (u64, u64) {
        let us = |d: Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
        (us(self.sum) / self.n.max(1), us(self.max))
    }
}

/// The counter of the `Readback` tier (one per process, behind the driver's lock).
#[derive(Default)]
pub struct ReadbackStats {
    total: u64,
    since: Option<Instant>,
    sync: Stage,
    read: Stage,
}

impl ReadbackStats {
    /// One frame copied at `now`: `read` in glReadPixels, `sync` in the dma-buf sync pair. Returns the period to log and report when one is due.
    pub fn frame(
        &mut self,
        now: Instant,
        read: Duration,
        sync: Duration,
    ) -> Option<ReadbackPeriod> {
        self.total += 1;
        self.read.add(read);
        self.sync.add(sync);
        let period = match self.since {
            // first frame: a line at once, the period starts here
            None => Duration::ZERO,
            Some(s) if now.duration_since(s) >= LINE_PERIOD => now.duration_since(s),
            Some(_) => return None,
        };
        let (sync_mean_us, sync_max_us) = self.sync.mean_max_us();
        let (read_mean_us, read_max_us) = self.read.mean_max_us();
        let due = ReadbackPeriod {
            total: self.total,
            period_ms: u64::try_from(period.as_millis()).unwrap_or(u64::MAX),
            frames: self.read.n,
            sync_mean_us,
            sync_max_us,
            read_mean_us,
            read_max_us,
        };
        self.since = Some(now);
        self.sync = Stage::default();
        self.read = Stage::default();
        Some(due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-derived: reads of 2 + 4 ms in one period -> mean 3000 us, max 4000 us; the first frame logs alone, the frame before the period ends logs nothing.
    #[test]
    fn line_per_period() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut s = ReadbackStats::default();
        let mut frame = |at, read, sync| s.frame(at, read, sync).map(|p| p.to_string());
        assert_eq!(
            frame(t0, ms(1), ms(0)).as_deref(),
            Some("readback_frames=1 ms=0 frames=1 sync_us=0/0 read_us=1000/1000")
        );
        assert_eq!(frame(t0 + ms(500), ms(2), ms(1)), None);
        assert_eq!(
            frame(t0 + ms(1000), ms(4), ms(1)).as_deref(),
            Some("readback_frames=3 ms=1000 frames=2 sync_us=1000/1000 read_us=3000/4000")
        );
        assert_eq!(frame(t0 + ms(1100), ms(1), ms(1)), None);
    }
}
