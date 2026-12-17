// SPDX-License-Identifier: AGPL-3.0-or-later
//! The PCM output of the platform layer (plan A0): one stream of interleaved F32 samples that the audio server pulls from a callback on its realtime thread.
//! [`AudioHost`] is the connection to the server, [`PcmOutput`] one stream on it. One implementation (PipeWire, atl-platform-ui-linux), so the shape is that implementation's call sites: open, spec, set_active, rt_fallbacks, underruns.
//! No server type appears here. The server is named by its socket path, [`AudioHost::connect`]'s first parameter; device choice is the server's (the default sink), not a parameter.

use std::path::Path;

/// Who plays: the app's desktop identity, which the server shows on every stream of the connection (the desktop mixer's row name, the key its saved volume is kept under).
/// The same identity names the app's window (Wayland `app_id`) and its desktop file, so desktop tools can join them. No stream role is carried: the Linux convention for a player is none.
/// The id is also the row's name: the app's other streams (the WebView's, named by the toolkit after the window's app_id) show the same string, so all of one app's rows read alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamIdentity<'a> {
    /// Reverse-DNS application id: the desktop file ID without `.desktop` (`atl.<package>`).
    pub id: &'a str,
}

/// A stream's own volume as the server holds it: what a desktop mixer's row for the stream shows and sets.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamVolume {
    /// Linear amplitude, 0.0 (silent) ..= 1.0 (unattenuated), the same on every channel; a stream whose channels differ reports its loudest.
    pub linear: f32,
    /// Muted, independent of `linear`.
    pub mute: bool,
}

/// Frames per second and interleaved channels of a PCM stream. Samples are F32 in the server's native byte order.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmSpec {
    /// Frames per second: the server's graph rate after negotiation.
    pub rate_hz: u32,
    /// Interleaved channels per frame.
    pub channels: u16,
}

/// Why an audio call failed. Failures reach the caller; they never turn into silence.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// No audio server to connect to: none running, or the named remote does not exist.
    #[error("audio server unavailable: {0}")]
    Unavailable(String),
    /// The stream could not be created, negotiated or started, or did not start in time (no sink linked).
    #[error("audio stream: {0}")]
    Stream(String),
}

/// The connection to the audio server.
pub trait AudioHost: Sized {
    /// One output stream on this connection.
    type Output: PcmOutput;

    /// Connects to the server listening on the socket `remote` (an absolute path; the caller names it, nothing is looked up). Fails when nothing listens there.
    /// `identity`: who the connection's streams belong to; None (a process of no app): the server's defaults (the program name).
    fn connect(remote: &Path, identity: Option<StreamIdentity<'_>>) -> Result<Self, AudioError>;

    /// Opens an output that pulls samples from `fill` on the server's realtime thread, in the rate and channels the server grants ([`PcmOutput::spec`]; `want` is the request).
    /// `fill` writes every sample of each slice it is given, in calls of one server quantum (at most 8192 frames), and keeps its state between calls.
    /// It runs on the realtime thread: it must not allocate, lock or block.
    /// The output starts inactive; [`PcmOutput::set_active`] starts it.
    /// `on_volume` is called (on the connection's thread, not realtime; it must not call into this output) with the stream's whole volume each time the server reports a change of it: from outside (a desktop mixer, the session manager restoring a saved value) or an echo of [`PcmOutput::set_volume`].
    fn open_output(
        &self,
        want: PcmSpec,
        fill: impl FnMut(&mut [f32]) + Send + 'static,
        on_volume: impl FnMut(StreamVolume) + Send + 'static,
    ) -> Result<Self::Output, AudioError>;
}

/// One output stream. Dropping it stops and disconnects the stream.
pub trait PcmOutput {
    /// The format `fill` is called for: what the server granted.
    fn spec(&self) -> PcmSpec;

    /// Frames per server cycle: the frame count of the server's requests, measured by [`AudioHost::open_output`] before it returns. 0 only if the server never ran a cycle.
    fn quantum(&self) -> u32;

    /// Starts (`true`) or stops (`false`) the stream.
    /// `true` returns once the server runs the stream; a stream that fails or does not start in time is an error.
    fn set_active(&self, on: bool) -> Result<(), AudioError>;

    /// Sets the stream's own volume on the server (every channel to `volume.linear`, and its mute), as a desktop mixer would. Returns once requested, not once applied.
    fn set_volume(&self, volume: StreamVolume) -> Result<(), AudioError>;

    /// 1 when the stream's first realtime callback ran without SCHED_FIFO or SCHED_RR: the server's realtime request was refused (no rtkit, RLIMIT_RTPRIO 0), so callbacks run at normal priority and can underrun under load.
    /// Counted, not an error. 0 until that first callback ran.
    fn rt_fallbacks(&self) -> u64;

    /// Server cycles in which this stream had no buffer to fill: the sound was cut there, not stretched.
    /// Counted, not an error; 0 in a healthy run.
    fn underruns(&self) -> u64;
}
