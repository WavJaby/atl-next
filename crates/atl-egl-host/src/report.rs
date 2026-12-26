// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the GLES driver (atl-egl-driver, `libEGL_atl.so`) found about the path it renders on, as one record: the driver keeps it, formats its stderr lines from it, and copies it out through one C export ([`REPORT_SYMBOL`]).
//! [`read`] is the other side: any object of the same process asks the already loaded driver (the composer's debug overlay; atl-egl-driver-probe in `xtask test egl-driver`). Both sides are built from this one type.

use std::ffi::CStr;
use std::fmt;
use std::path::Path;

/// The driver's export; its type is [`ReportFn`].
pub const REPORT_SYMBOL: &CStr = c"atl_egl_report";

/// Fills `*out` and returns true; writes nothing and returns false when `size` is not the driver's `size_of::<DriverReport>()` (the two sides come from different builds).
/// Never loads or initialises anything.
///
/// # Safety
/// `out` is null or valid for a write of `size` bytes, aligned for [`DriverReport`].
pub type ReportFn = unsafe extern "C" fn(out: *mut DriverReport, size: usize) -> bool;

/// How a finished frame reaches the window buffer; orthogonal to the orientation tier ([`WindowTier`]), which says how framebuffer 0 holds it top-down.
/// One concept, two capability tiers, chosen once per process by the driver's surface.rs `probe_destination` on the first window buffer (can this device render into gralloc's buffer?), never by device or driver name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Destination {
    /// Baseline, the reference: the buffer's dma-buf is imported as an EGLImage and rendered (FlipY) or blitted (Blit) into on the device.
    Import,
    /// The device cannot render into the allocator's buffers (no dma-buf import, or no complete FBO on it): framebuffer 0 is private GPU storage and swap reads the frame back into the buffer's own CPU mapping (`glReadPixels`, synchronous, so no fence follows).
    Readback,
}

impl Destination {
    /// The tier's name in the driver's `buffer tier` line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Readback => "readback",
        }
    }
}

/// The orientation tier's name (the driver's driver.rs `Orientation` holds what each tier runs).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowTier {
    /// The fast path: the buffer's FBO renders top-down.
    FlipY,
    /// The baseline, the slower one: swap copies the frame with one vertical-flip blit.
    Blit,
}

impl WindowTier {
    /// The tier's name in the driver's `window tier` line.
    pub fn name(self) -> &'static str {
        match self {
            Self::FlipY => "flip_y",
            Self::Blit => "blit",
        }
    }
}

/// A NUL-padded string of at most `N - 1` bytes, a longer one cut at a character boundary.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Text<const N: usize>([u8; N]);

impl<const N: usize> Text<N> {
    pub const EMPTY: Self = Self([0; N]);

    pub fn set(&mut self, s: &str) {
        let mut end = s.len().min(N.saturating_sub(1));
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.0 = [0; N];
        self.0[..end].copy_from_slice(&s.as_bytes()[..end]);
    }

    pub fn get(&self) -> &str {
        CStr::from_bytes_until_nul(&self.0)
            .ok()
            .and_then(|c| c.to_str().ok())
            .unwrap_or("")
    }
}

impl<const N: usize> fmt::Debug for Text<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

/// The readback tier's copy cost over one period (the driver's readback_stats.rs); all zero before the first frame read back.
/// `read` = `glReadPixels` into the buffer's CPU mapping (returns once the GPU finished: GPU wait + transfer + the CPU write), `sync` = the dma-buf SYNC_START + SYNC_END pair around it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadbackPeriod {
    /// Frames read back since the process started.
    pub total: u64,
    pub period_ms: u64,
    /// Frames of this period.
    pub frames: u64,
    pub sync_mean_us: u64,
    pub sync_max_us: u64,
    pub read_mean_us: u64,
    pub read_max_us: u64,
}

/// The driver's `readback_frames=` line (after `libEGL_atl: `).
impl fmt::Display for ReadbackPeriod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "readback_frames={} ms={} frames={} sync_us={}/{} read_us={}/{}",
            self.total,
            self.period_ms,
            self.frames,
            self.sync_mean_us,
            self.sync_max_us,
            self.read_mean_us,
            self.read_max_us,
        )
    }
}

const STATE_IDLE: u32 = 0;
const STATE_UP: u32 = 1;
const STATE_FAILED: u32 = 2;
const TIER_NONE: u32 = 0;
const TIER_FIRST: u32 = 1;
const TIER_SECOND: u32 = 2;

/// The driver's record. Each fact is absent until the driver has found it: the driver up with no context yet has no renderer, and no buffer tier before the first window buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DriverReport {
    readback: ReadbackPeriod,
    state: u32,
    window_tier: u32,
    buffer_tier: u32,
    device: Text<128>,
    renderer: Text<256>,
    window_why: Text<128>,
    buffer_why: Text<128>,
}

impl DriverReport {
    /// The driver mapped, no EGL call answered yet.
    pub const EMPTY: Self = Self {
        readback: ReadbackPeriod {
            total: 0,
            period_ms: 0,
            frames: 0,
            sync_mean_us: 0,
            sync_max_us: 0,
            read_mean_us: 0,
            read_max_us: 0,
        },
        state: STATE_IDLE,
        window_tier: TIER_NONE,
        buffer_tier: TIER_NONE,
        device: Text::EMPTY,
        renderer: Text::EMPTY,
        window_why: Text::EMPTY,
        buffer_why: Text::EMPTY,
    };

    /// The driver loaded its display on `device` (a render node, or `software`).
    pub fn set_device(&mut self, device: &str) {
        self.state = STATE_UP;
        self.device.set(device);
    }

    /// The host cannot carry the driver.
    pub fn set_failed(&mut self) {
        self.state = STATE_FAILED;
    }

    pub fn failed(&self) -> bool {
        self.state == STATE_FAILED
    }

    pub fn device(&self) -> Option<&str> {
        (self.state == STATE_UP).then(|| self.device.get())
    }

    pub fn set_window_tier(&mut self, tier: WindowTier, why: &str) {
        self.window_tier = match tier {
            WindowTier::FlipY => TIER_FIRST,
            WindowTier::Blit => TIER_SECOND,
        };
        self.window_why.set(why);
    }

    pub fn window_tier(&self) -> Option<(WindowTier, &str)> {
        let tier = match self.window_tier {
            TIER_FIRST => WindowTier::FlipY,
            TIER_SECOND => WindowTier::Blit,
            _ => return None,
        };
        Some((tier, self.window_why.get()))
    }

    pub fn set_buffer_tier(&mut self, tier: Destination, why: &str) {
        self.buffer_tier = match tier {
            Destination::Import => TIER_FIRST,
            Destination::Readback => TIER_SECOND,
        };
        self.buffer_why.set(why);
    }

    pub fn buffer_tier(&self) -> Option<(Destination, &str)> {
        let tier = match self.buffer_tier {
            TIER_FIRST => Destination::Import,
            TIER_SECOND => Destination::Readback,
            _ => return None,
        };
        Some((tier, self.buffer_why.get()))
    }

    /// `GL_RENDERER` of the app's first context.
    pub fn set_renderer(&mut self, renderer: &str) {
        self.renderer.set(renderer);
    }

    pub fn renderer(&self) -> Option<&str> {
        Some(self.renderer.get()).filter(|r| !r.is_empty())
    }

    pub fn set_readback(&mut self, period: ReadbackPeriod) {
        self.readback = period;
    }

    pub fn readback(&self) -> Option<ReadbackPeriod> {
        (self.readback.total > 0).then_some(self.readback)
    }

    /// The driver's `window tier` line (after `libEGL_atl: `).
    pub fn window_tier_line(&self) -> Option<String> {
        self.window_tier()
            .map(|(t, why)| format!("window tier {} ({why})", t.name()))
    }

    /// The driver's `buffer tier` line.
    pub fn buffer_tier_line(&self) -> Option<String> {
        self.buffer_tier()
            .map(|(t, why)| format!("buffer tier {} ({why})", t.name()))
    }

    /// The driver's `device` line, once a context named the renderer.
    pub fn renderer_line(&self) -> Option<String> {
        let renderer = self.renderer()?;
        Some(format!(
            "device {} GL_RENDERER {renderer}",
            self.device.get()
        ))
    }
}

/// What [`read`] found.
#[derive(Debug, Default)]
pub enum Lookup {
    /// The process has not loaded the driver: nothing of it has drawn through GLES.
    #[default]
    NotLoaded,
    /// The loaded library has no report of this layout.
    Incompatible,
    Report(Box<DriverReport>),
}

/// The report of the driver at `library` (the path it is loaded by), if this process has loaded it; loads nothing.
pub fn read(library: &Path) -> Lookup {
    // SAFETY: RTLD_NOLOAD only finds an object already mapped, so no initialiser runs.
    let Ok(lib) = (unsafe {
        libloading::os::unix::Library::open(Some(library), libc::RTLD_NOW | libc::RTLD_NOLOAD)
    }) else {
        return Lookup::NotLoaded;
    };
    // SAFETY: the symbol of this name is the driver's export of type ReportFn (atl-egl-driver report.rs checks it against the alias).
    let Ok(report) = (unsafe { lib.get::<ReportFn>(REPORT_SYMBOL.to_bytes_with_nul()) }) else {
        return Lookup::Incompatible;
    };
    let mut out = Box::new(DriverReport::EMPTY);
    // SAFETY: a valid, aligned DriverReport of the size passed.
    if unsafe { report(&mut *out, size_of::<DriverReport>()) } {
        Lookup::Report(out)
    } else {
        Lookup::Incompatible
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    /// The record crosses a C ABI between two separately linked objects: its layout, hand-derived (7 x u64, 3 x u32, then the byte arrays, tail padding to 8).
    #[test]
    fn layout() {
        assert_eq!(size_of::<ReadbackPeriod>(), 56);
        assert_eq!(offset_of!(DriverReport, readback), 0);
        assert_eq!(offset_of!(DriverReport, state), 56);
        assert_eq!(offset_of!(DriverReport, window_tier), 60);
        assert_eq!(offset_of!(DriverReport, buffer_tier), 64);
        assert_eq!(offset_of!(DriverReport, device), 68);
        assert_eq!(offset_of!(DriverReport, renderer), 68 + 128);
        assert_eq!(offset_of!(DriverReport, window_why), 68 + 128 + 256);
        assert_eq!(offset_of!(DriverReport, buffer_why), 68 + 128 + 256 + 128);
        assert_eq!(size_of::<DriverReport>(), 712);
        assert_eq!(align_of::<DriverReport>(), 8);
    }

    #[test]
    fn a_fact_is_absent_until_set() {
        let mut r = DriverReport::EMPTY;
        assert_eq!(r.device(), None);
        assert_eq!(r.renderer_line(), None);
        assert_eq!(r.buffer_tier_line(), None);
        assert_eq!(r.window_tier_line(), None);
        assert_eq!(r.readback(), None);
        r.set_device("/dev/dri/renderD128");
        r.set_window_tier(WindowTier::Blit, "host lacks X");
        r.set_buffer_tier(Destination::Readback, "cannot import");
        assert_eq!(r.renderer(), None, "no context yet");
        r.set_renderer("llvmpipe");
        assert_eq!(
            r.window_tier_line().as_deref(),
            Some("window tier blit (host lacks X)")
        );
        assert_eq!(
            r.buffer_tier_line().as_deref(),
            Some("buffer tier readback (cannot import)")
        );
        assert_eq!(
            r.renderer_line().as_deref(),
            Some("device /dev/dri/renderD128 GL_RENDERER llvmpipe")
        );
    }

    /// Cut at a character boundary, the NUL kept: "é" is 2 bytes, so 3 of 4 bytes hold "aé" and no half of a second one.
    #[test]
    fn text_cuts_at_a_character() {
        let mut t = Text::<5>::EMPTY;
        t.set("aéé");
        assert_eq!(t.get(), "aé");
        t.set("b");
        assert_eq!(t.get(), "b");
    }
}
