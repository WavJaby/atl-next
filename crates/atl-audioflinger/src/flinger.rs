// SPDX-License-Identifier: AGPL-3.0-or-later
//! IAudioFlingerService (AOSP AudioFlinger.cpp; AIDL in libaudioclient `aidl/`): the calls AudioSystem makes for an id, the output's rate, frame count and latency (the served profile, output.rs) and the primary output's (AudioManager's output properties), the client registration, and createTrack (A1b, A2).
//! Other methods keep the stub's default (UNKNOWN_TRANSACTION, counted). openOutput and the rest come with later slices.

use std::sync::Arc;

use android_media_audio_common_types::mangled::{
    _7_android_5_media_5_audio_6_common_7_PcmType as PcmType,
    _7_android_5_media_5_audio_6_common_11_AudioConfig as AudioConfig,
    _7_android_5_media_5_audio_6_common_15_AudioFormatType as AudioFormatType,
    _7_android_5_media_5_audio_6_common_15_AudioStreamType as AudioStreamType,
    _7_android_5_media_5_audio_6_common_18_AudioChannelLayout as AudioChannelLayout,
    _7_android_5_media_5_audio_6_common_22_AudioFormatDescription as AudioFormatDescription,
};
use atl_audioflinger_stubs::aidl::android::media::IAudioFlingerClient::IAudioFlingerClient;
use atl_audioflinger_stubs::aidl::android::media::IAudioFlingerService::{
    BnAudioFlingerService, IAudioFlingerService,
};
use atl_audioflinger_stubs::mangled::{
    _7_android_5_media_18_CreateTrackRequest as CreateTrackRequest,
    _7_android_5_media_19_CreateTrackResponse as CreateTrackResponse,
};
use binder::{BinderFeatures, Interface, SpIBinder, StatusCode, Strong};

use crate::output::{self, Opened, Opener};
use crate::{OUTPUT_CHANNEL_MASK, Options, ids, track};

const INTERFACE: &str = "IAudioFlingerService";
/// `AUDIO_OUTPUT_FLAG_FAST` (system/media/audio/include/system/audio-hal-enums.h): the low-latency path. Refused: there is no fast mixer yet.
const AUDIO_OUTPUT_FLAG_FAST: i32 = 0x4;
/// `AUDIO_CHANNEL_OUT_MONO` (audio-hal-enums.h): front left only.
const CHANNEL_OUT_MONO: i32 = 0x1;

/// The audio_io_handle_t of the one output: a unique id of use OUTPUT, made at first use and kept.
pub(crate) fn output_handle() -> i32 {
    static OUTPUT: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *OUTPUT.get_or_init(|| {
        ids::next(ids::USE_OUTPUT).expect("USE_OUTPUT is below AUDIO_UNIQUE_ID_USE_MAX")
    })
}

/// The output's format as AudioFlinger reports it (`afFormat`, AudioConfigBase): PCM 16-bit.
pub(crate) fn output_format() -> AudioFormatDescription {
    AudioFormatDescription {
        r#type: AudioFormatType::PCM,
        r#pcm: PcmType::INT_16_BIT,
        r#encoding: String::new(),
    }
}

/// The output's layout as AudioFlinger reports it (`afChannelMask`, AudioConfigBase): stereo.
pub(crate) fn output_layout() -> AudioChannelLayout {
    AudioChannelLayout::LayoutMask(OUTPUT_CHANNEL_MASK)
}

/// A served track layout: its sample format, channel count and mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    format: track::PcmFormat,
    channels: usize,
    channel_mask: u32,
}

/// The linear PCM format of an AIDL description, as AOSP converts it to audio_format_t (AidlConversionCppNdk.cpp getAudioFormatPairs), when the mixer takes it (AudioMixerBase::isValidFormat, checked by MixerThread::isTrackAllowed_l):
/// 8-bit, 16-bit, packed 24-bit, 32-bit and float. Q8.24 (AUDIO_FORMAT_PCM_8_24_BIT) is linear PCM but not a mixer format, so AOSP refuses it on a mixer thread as here; anything not PCM is BAD_VALUE (createTrack_l: !audio_is_linear_pcm).
fn mixer_format(format: &AudioFormatDescription) -> Option<track::PcmFormat> {
    if format.r#type != AudioFormatType::PCM || !format.r#encoding.is_empty() {
        return None;
    }
    match format.r#pcm {
        PcmType::UINT_8_BIT => Some(track::PcmFormat::U8),
        PcmType::INT_16_BIT => Some(track::PcmFormat::I16),
        PcmType::INT_24_BIT => Some(track::PcmFormat::I24Packed),
        PcmType::INT_32_BIT => Some(track::PcmFormat::I32),
        PcmType::FLOAT_32_BIT => Some(track::PcmFormat::Float),
        _ => None,
    }
}

/// The layout of a track config the mixer serves, or the refusal's counter name. Channels: mono and stereo; AOSP's mixer takes up to 8 (isValidChannelMask) and downmixes more than 2 through AudioMixer's DownmixerBufferProvider, which the bridge does not build (wrap/mix.h).
fn track_layout(config: &AudioConfig) -> Result<Layout, &'static str> {
    let base = &config.base;
    let format = mixer_format(&base.format).ok_or("createTrack.format")?;
    let (channels, channel_mask) = match base.channelMask {
        AudioChannelLayout::LayoutMask(CHANNEL_OUT_MONO) => (1, CHANNEL_OUT_MONO as u32),
        AudioChannelLayout::LayoutMask(OUTPUT_CHANNEL_MASK) => (2, OUTPUT_CHANNEL_MASK as u32),
        _ => return Err("createTrack.channelMask"),
    };
    Ok(Layout {
        format,
        channels,
        channel_mask,
    })
}

struct AudioFlinger {
    opts: Options,
    output: Opener,
}

impl AudioFlinger {
    /// The open output when `handle` is the one output, opened by this call if needed. None for any other handle, or when the server cannot be reached (refused under `method`, counted).
    fn output_for(&self, handle: i32, method: &str) -> Option<Opened> {
        if handle != output_handle() {
            return None;
        }
        match self.output.get() {
            Ok(opened) => Some(opened),
            Err(_) => {
                atl_diag::refused(INTERFACE, method);
                None
            }
        }
    }
}

impl Interface for AudioFlinger {}

/// AOSP's AIDL method names; the generated trait declares them raw.
#[allow(non_snake_case, reason = "AOSP's AIDL method names")]
impl IAudioFlingerService for AudioFlinger {
    /// AudioSystem::getSamplingRate: AOSP answers 0 for a handle it does not have (AudioFlinger.cpp:1283-1292), and 0 here when the output cannot open.
    fn r#sampleRate(&self, io_handle: i32) -> binder::Result<i32> {
        atl_diag::answered(INTERFACE, "sampleRate");
        Ok(self
            .output_for(io_handle, "sampleRate")
            .map_or(0, |o| o.profile.rate_hz as i32))
    }

    /// AudioSystem::getFrameCount: 0 for an unknown handle, as AOSP (AudioFlinger.cpp:1305-1315).
    fn r#frameCount(&self, io_handle: i32) -> binder::Result<i64> {
        atl_diag::answered(INTERFACE, "frameCount");
        Ok(self
            .output_for(io_handle, "frameCount")
            .map_or(0, |o| i64::from(o.profile.quantum)))
    }

    /// AudioSystem::getLatency, ms (AudioFlinger.cpp:1329-1337: 0 for no playback thread).
    fn r#latency(&self, output: i32) -> binder::Result<i32> {
        atl_diag::answered(INTERFACE, "latency");
        Ok(self
            .output_for(output, "latency")
            .map_or(0, |o| o.profile.latency_ms()))
    }

    /// AudioManager's `PROPERTY_OUTPUT_SAMPLE_RATE` (AudioSystem.getPrimaryOutputSamplingRate): the primary playback thread's rate, 0 with none (AudioFlinger.cpp getPrimaryOutputSamplingRate). The one output is the primary; it opens here on first use.
    fn r#getPrimaryOutputSamplingRate(&self) -> binder::Result<i32> {
        atl_diag::answered(INTERFACE, "getPrimaryOutputSamplingRate");
        Ok(self
            .output_for(output_handle(), "getPrimaryOutputSamplingRate")
            .map_or(0, |o| o.profile.rate_hz as i32))
    }

    /// AudioManager's `PROPERTY_OUTPUT_FRAMES_PER_BUFFER`: the primary thread's HAL frame count (frameCountHAL), 0 with none; here the output's quantum.
    fn r#getPrimaryOutputFrameCount(&self) -> binder::Result<i64> {
        atl_diag::answered(INTERFACE, "getPrimaryOutputFrameCount");
        Ok(self
            .output_for(output_handle(), "getPrimaryOutputFrameCount")
            .map_or(0, |o| i64::from(o.profile.quantum)))
    }

    /// AOSP keeps the client for ioConfigChanged; this service never changes an output, so it never calls back.
    fn r#registerClient(
        &self,
        _client: Option<&Strong<dyn IAudioFlingerClient>>,
    ) -> binder::Result<()> {
        atl_diag::answered(INTERFACE, "registerClient");
        Ok(())
    }

    /// AudioFlinger::newAudioUniqueId: the next id of the use; AUDIO_UNIQUE_ID_ALLOCATE (0) for a use AOSP refuses.
    fn r#newAudioUniqueId(
        &self,
        use_: audioclient_types_aidl::mangled::_7_android_5_media_16_AudioUniqueIdUse,
    ) -> binder::Result<i32> {
        match u32::try_from(use_.0).ok().and_then(ids::next) {
            Some(id) => {
                atl_diag::answered(INTERFACE, "newAudioUniqueId");
                Ok(id)
            }
            None => {
                atl_diag::refused(INTERFACE, "newAudioUniqueId");
                Ok(0)
            }
        }
    }

    /// AudioFlinger keeps per-client session refs for effects; no effect exists here, so the call is a no-op.
    fn r#acquireAudioSessionId(&self, _session: i32, _pid: i32, _uid: i32) -> binder::Result<()> {
        atl_diag::answered(INTERFACE, "acquireAudioSessionId");
        Ok(())
    }

    fn r#releaseAudioSessionId(&self, _session: i32, _pid: i32) -> binder::Result<()> {
        atl_diag::answered(INTERFACE, "releaseAudioSessionId");
        Ok(())
    }

    /// AudioFlinger::createTrack (Tracks.cpp): a linear PCM mono or stereo track in a mixer format (`mixer_format`) with its region, its server side in the output's mixer, and an IAudioTrack. A streaming track gets its own buffer after the control block; a shared-buffer (static) track takes the client's (SoundPool's streams).
    /// FAST is refused and cleared from the response flags, so the client keeps the track on the normal path (AudioTrack.cpp createTrack_l takes the flags the server returns).
    fn r#createTrack(
        &self,
        request: Option<&CreateTrackRequest>,
    ) -> binder::Result<Option<CreateTrackResponse>> {
        let refused = || -> binder::Result<Option<CreateTrackResponse>> {
            atl_diag::refused(INTERFACE, "createTrack");
            Err(StatusCode::BAD_VALUE.into())
        };
        let Some(request) = request else {
            return refused();
        };
        let Some(config) = request.config.as_ref() else {
            return refused();
        };
        let Layout {
            format,
            channels,
            channel_mask,
        } = match track_layout(config) {
            Ok(layout) => layout,
            Err(what) => {
                tracing::warn!(format = ?config.base.format, mask = ?config.base.channelMask, "{what}: not served");
                atl_diag::refused(INTERFACE, what);
                return refused();
            }
        };
        let Ok(requested_rate) = u32::try_from(config.base.sampleRate) else {
            return refused();
        };
        let session = match request.sessionId {
            0 => ids::next(ids::USE_SESSION).expect("USE_SESSION is below AUDIO_UNIQUE_ID_USE_MAX"),
            s if s > 0 => s,
            _ => return refused(),
        };
        // no playback thread for the output is BAD_VALUE (AudioFlinger.cpp:1155-1158); the output opens here on its first use
        let out = match self.output.get() {
            Ok(out) => out,
            Err(reason) => {
                tracing::warn!(%reason, "createTrack: no PCM output");
                atl_diag::refused(INTERFACE, "createTrack.output");
                return refused();
            }
        };
        // rate 0 = the output's (PlaybackThread::createTrack_l, Threads.cpp:2431): AAudio's legacy path asks it when the app sets no rate
        let track_rate = match requested_rate {
            0 => out.profile.rate_hz,
            r => r,
        };
        let frame_bytes = channels * format.sample_bytes();
        let fast_denied = request.flags & AUDIO_OUTPUT_FLAG_FAST != 0;
        let sizing = track::Sizing {
            quantum: out.profile.quantum,
            out_rate: out.profile.rate_hz,
            latency_ms: u32::try_from(out.profile.latency_ms()).unwrap_or(0),
            track_rate,
            // AudioTrack sends its playback rate's speed; a nonsensical one sizes as normal speed
            speed: if request.speed.is_finite() && request.speed > 0.0 {
                request.speed
            } else {
                1.0
            },
        };
        // a static track notifies on its own frames (AOSP: the notification sizing is for sharedBuffer == 0)
        let mut notification = request.notificationFrameCount;
        let (frames, region, server) = match request.sharedBuffer.as_ref() {
            // static: the client's buffer is the track's buffer, and the frames are the buffer's (Threads.cpp:2569: a PCM shared buffer ignores the request's frame count). No roundup (TrackBase:162).
            Some(shared) => {
                let frames = i64::try_from(frame_bytes)
                    .ok()
                    .and_then(|bytes| usize::try_from(shared.size / bytes).ok())
                    .unwrap_or(0);
                if frames == 0 {
                    return refused();
                }
                let region = match track::allocate(0, self.opts.break_cblk) {
                    Ok(region) => region,
                    Err(status) => {
                        atl_diag::refused(INTERFACE, "createTrack.region");
                        return Err(status.into());
                    }
                };
                match track::server_shared(
                    &region,
                    shared,
                    format,
                    channels,
                    frames,
                    frame_bytes,
                    track_rate,
                ) {
                    Ok(server) => (frames, region, server),
                    Err(status) => {
                        atl_diag::refused(INTERFACE, "createTrack.region");
                        return Err(status.into());
                    }
                }
            }
            None => {
                let sized = track::streaming_frames(request.frameCount, &sizing);
                notification = i64::try_from(track::notification_frames(
                    request.notificationFrameCount,
                    sized,
                    &sizing,
                    fast_denied,
                ))
                .unwrap_or(i64::MAX);
                let Some(frames) = i64::try_from(sized).ok().and_then(track::round_frames) else {
                    return refused();
                };
                let Some(bytes) = frames.checked_mul(frame_bytes) else {
                    return refused();
                };
                let region = match track::allocate(bytes, self.opts.break_cblk) {
                    Ok(region) => region,
                    Err(status) => {
                        atl_diag::refused(INTERFACE, "createTrack.region");
                        return Err(status.into());
                    }
                };
                match track::server_streaming(&region, format, frames, frame_bytes, track_rate) {
                    Ok(server) => (frames, region, server),
                    Err(status) => {
                        atl_diag::refused(INTERFACE, "createTrack.region");
                        return Err(status.into());
                    }
                }
            }
        };
        if fast_denied {
            atl_diag::refused(INTERFACE, "createTrack.FAST");
        }
        let Some(name) = output::add_track(&out.mixer, server, session, channel_mask) else {
            atl_diag::refused(INTERFACE, "createTrack.mixer");
            return refused();
        };
        atl_diag::answered(INTERFACE, "createTrack");
        Ok(Some(CreateTrackResponse {
            r#flags: request.flags & !AUDIO_OUTPUT_FLAG_FAST,
            r#frameCount: frames as i64,
            r#notificationFrameCount: notification,
            // the device getOutputForAttr routes to: the one output's speaker (policy.rs)
            r#selectedDeviceIds: Some(vec![crate::policy::SPEAKER_PORT_ID]),
            r#sessionId: session,
            r#sampleRate: track_rate as i32,
            r#streamType: AudioStreamType::MUSIC,
            r#afFrameCount: i64::from(out.profile.quantum),
            r#afSampleRate: out.profile.rate_hz as i32,
            r#afChannelMask: Some(output_layout()),
            r#afFormat: Some(output_format()),
            r#afLatencyMs: out.profile.latency_ms(),
            r#afTrackFlags: 0,
            r#outputId: output_handle(),
            r#portId: ids::next(ids::USE_CLIENT)
                .expect("USE_CLIENT is below AUDIO_UNIQUE_ID_USE_MAX"),
            r#audioTrack: Some(track::new_binder(region, Arc::clone(&out.mixer), name)),
        }))
    }
}

/// The binder served as [`crate::FLINGER_NAME`].
pub(crate) fn new_binder(opts: Options, output: Opener) -> SpIBinder {
    BnAudioFlingerService::new_binder(AudioFlinger { opts, output }, BinderFeatures::default())
        .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(pcm: PcmType) -> AudioFormatDescription {
        AudioFormatDescription {
            r#type: AudioFormatType::PCM,
            r#pcm: pcm,
            r#encoding: String::new(),
        }
    }

    // AudioMixerBase::isValidFormat's five formats are served; Q8.24 (linear, not a mixer format) and a non-PCM encoding are refused.
    #[test]
    fn mixer_formats_as_aosp() {
        assert_eq!(
            mixer_format(&pcm(PcmType::INT_16_BIT)),
            Some(track::PcmFormat::I16)
        );
        assert_eq!(
            mixer_format(&pcm(PcmType::FLOAT_32_BIT)),
            Some(track::PcmFormat::Float)
        );
        assert_eq!(
            mixer_format(&pcm(PcmType::UINT_8_BIT)),
            Some(track::PcmFormat::U8)
        );
        assert_eq!(
            mixer_format(&pcm(PcmType::INT_24_BIT)),
            Some(track::PcmFormat::I24Packed)
        );
        assert_eq!(
            mixer_format(&pcm(PcmType::INT_32_BIT)),
            Some(track::PcmFormat::I32)
        );
        assert_eq!(mixer_format(&pcm(PcmType::FIXED_Q_8_24)), None);
        let mp3 = AudioFormatDescription {
            r#type: AudioFormatType::NON_PCM,
            r#pcm: PcmType::DEFAULT,
            r#encoding: "audio/mpeg".to_owned(),
        };
        assert_eq!(mixer_format(&mp3), None);
    }
}
