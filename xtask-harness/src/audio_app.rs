// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test audio-app`: the audio gate of A1a (AudioFlinger and AudioPolicyService served) and A1b (createTrack and IAudioTrack). The test APK (xtask-harness/testdata/audio) is started by atld as the app gate's is; its process asks the audio services for the session ids and the minimum buffer, builds a track and a low-latency track, and logs their state, piid and frame count.
//! Expected values are AOSP's formulas worked here over the served output, not the code under test: AudioSystem::calculateMinFrameCount (AudioSystem.cpp:486) with sourceFramesNeededWithTimestretch (AudioResamplerPublic.h:84-110) at speed 1.0, and AudioFlinger's streaming-track roundup to a power of two (Tracks.cpp:162).
//! The served profile is the PCM output's granted rate and quantum (game audio A2), which on this host are PipeWire's defaults: [`SPEC_RATE_HZ`] and the others copy them, so a different graph must change these too (a mismatch is a red gate).
//! PCM (A2): the fixture plays a static track, a streaming track, a float streaming track, then from its NDK library (jni/atl_audio_tone.c) an OpenSL ES buffer-queue player and an AAudio callback stream, each a tone (Main.java `pcm`); the native two are also checked on their own counts and the `sles-flow:` counters (`native_verdicts`). `--break-tone` builds that library silent: the two native runs must be missing. The output's sink is the run's own null sink, which its streams target (audio_pcm.rs Routing), and its monitor is recorded with `pw-record` (audio_pcm.rs). The recording must hold five runs of tone with the frequency, length and level the fixture's input gives, and no sample beyond full scale. Expected values come from the constants below, never from the server.
//! Then a silent adaptive AAudio client (`adaptive_verdicts`): its buffer starts at one burst, below a quantum, and must grow on the xruns the server's underrun tally reports until the mix is full.
//! Checks: session ids nonzero and distinct; getMinBufferSize equals the expected bytes (stereo, 16-bit); AudioManager's output rate and frames-per-buffer properties are the served profile's; a track reaches STATE_INITIALIZED with a nonzero piid (AudioTrack calls baseRegisterPlayer only after native_setup succeeds, AudioTrack.java:912) and the expected frame count; the low-latency track initialises although the server refuses FAST (counted); AudioFlinger's and AudioPolicyService's calls were answered in-process; the policy engine's answers through AudioManager are judged by `policy_verdicts` (the media and ring volume groups found and distinct, the TTS legacy stream's flags FLAG_BEACON).
//! `--break-serve` starts the app with `--no-audio-service` (atld, then the launcher): it serves neither name, so the session line must go red. `--break-cblk` starts it with `--break-cblk`: each streaming track's region is one buffer short, createTrack refuses it, and both streaming tracks fail to initialise (a static track has no buffer of its own to be short of). `--break-mix` starts it with `--break-mix`: the mixer plays silence, so the PCM checks find no tone and must go red. `--unreachable` makes the desktop's server a stale socket file (`PIPEWIRE_REMOTE` for atld): the app must still reach `done` (the launch is not fatal), its track must fail with STATE_UNINITIALIZED and a counted refusal, and no tone may reach the sink.
//! `--volume`: the app volume on the app's host stream instead of the PCM checks (app_volume.rs).
//! `--media`: MediaPlayer and a streaming track instead of the PCM checks (MediaRun.java, `media_verdicts`): positions and timestamps advance, and the NuPlayerRenderer threads stay idle between drains.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use std::os::unix::net::UnixListener;

use anyhow::{Context, Result};

use crate::atld_run::{NativeLibs, Package, Run, Runtime, counter_lines};
use crate::audio_pcm::{
    FULL_SCALE, Recorder, Recording, Routing, StreamWatch, frequency_hz, identity_check,
    out_of_range, read_wav, rms,
};
use crate::ndk::{NdkTarget, default_ndk};
use crate::{host_art, jni_fixture, manifest};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// liblog tag filter of the app (ANDROID_LOG_TAGS).
    #[arg(long, default_value = "*:i")]
    log_tags: String,
    /// Print the whole app log.
    #[arg(long, short)]
    verbose: bool,
    /// The deliberate break: the app starts with `--no-audio-service`, so it serves neither AudioFlinger nor AudioPolicyService, and the session line must go red.
    #[arg(long)]
    break_serve: bool,
    /// The second deliberate break: the app starts with `--break-cblk`, so each streaming track's control block region is one buffer short; createTrack refuses it and both streaming tracks must fail to initialise.
    #[arg(long)]
    break_cblk: bool,
    /// The third deliberate break: the app starts with `--break-mix`, so the mixer plays silence; the recording holds no tone and the PCM checks must go red.
    #[arg(long)]
    break_mix: bool,
    /// The unreachable server: atld's desktop names a socket file that nothing listens on. The app must still reach `done`, its track must fail with AOSP's error path (STATE_UNINITIALIZED, counted), and no tone may reach the sink.
    #[arg(long)]
    unreachable: bool,
    /// The native tones' break: the fixture library is built with ATL_TONE_SILENT (zero amplitude), so the OpenSL ES and AAudio runs are absent from the recording and the PCM checks must go red.
    #[arg(long)]
    break_tone: bool,
    /// The app-volume run (app_volume.rs): the fixture sets STREAM_MUSIC through AudioManager (its index as an asset), the gate reads the node's volume back and changes it from outside; only those checks are judged (the silent recording is not).
    #[arg(long)]
    volume: bool,
    /// The media run (MediaRun.java): MediaPlayer over an OGG and a WAV made here by ffmpeg (loop, pause, seek, stop, replay, gapless, several players, a SoundPool beside them); judged are getCurrentPosition, AudioTrack.getTimestamp and the NuPlayerRenderer threads of each window.
    #[arg(long)]
    media: bool,
    /// The media-http run (MediaHttpRun.java): MediaPlayer over URLs of a server the fixture starts on 127.0.0.1 (play, seek while streaming, release during prepare, 404, MP3) and over a MediaDataSource; each makes a NuPlayer thread call back into Java.
    #[arg(long)]
    media_http: bool,
}

/// The native tone library for the host arch (`silent`: TONE_SILENT), built into `dir`: the APK's `lib/<abi>/` entry.
fn tone_libs(root: &Path, arch: &str, dir: &Path, silent: bool) -> Result<NativeLibs> {
    let t = NdkTarget::new(root, &default_ndk(root)?, arch, TONE_MIN_SDK)?;
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::create_dir_all(dir)?;
    let lib = dir.join(TONE_LIB);
    host_art::exec(
        t.cmd("clang")
            .arg("-shared")
            .args(jni_fixture::CFLAGS)
            .arg("-std=c11")
            .args(silent.then_some(TONE_SILENT))
            .arg(root.join(FIXTURE).join(TONE_SOURCE))
            .args(["-lOpenSLES", "-ldl", "-lm"])
            .arg(format!("-Wl,-soname,{TONE_LIB}"))
            .arg("-o")
            .arg(&lib),
        "NDK clang atl_audio_tone.c",
    )?;
    Ok(NativeLibs {
        abi: t.abi.clone(),
        libs: vec![lib],
        min_sdk: TONE_MIN_SDK,
    })
}

/// The native tones' own lines and the wilhelm counters: every OpenSL buffer enqueued and called back (NATIVE_FRAMES in SLES_BUFFER_FRAMES buffers), AAudio opened, started and handed out NATIVE_FRAMES, and each `sles-flow:` line within the queue's bound (enqueues <= queue_callbacks + SLES_BUFFERS) with callbacks seen.
fn native_verdicts(app: &str, services: &str) -> bool {
    let sles = line_value(app, "pcm: sles ");
    let buffers = i64::try_from(NATIVE_FRAMES.div_ceil(SLES_BUFFER_FRAMES)).unwrap_or(i64::MAX);
    let (enq, cbs, failed) = (
        field(sles, "enqueued"),
        field(sles, "callbacks"),
        field(sles, "failed"),
    );
    let mut ok = verdict(
        "sles queue",
        enq == Some(buffers) && cbs == Some(buffers) && failed == Some(0),
        &format!(
            "enqueued {enq:?} callbacks {cbs:?} failed {failed:?}, want {buffers} {buffers} 0, line: {}",
            sles.unwrap_or("no line")
        ),
    );
    let flows: Vec<(i64, i64, i64)> = app
        .lines()
        .chain(services.lines())
        .filter_map(|l| l.split(SLES_FLOW).nth(1))
        .filter_map(|f| {
            Some((
                field(Some(f), "enqueues")?,
                field(Some(f), "queue_callbacks")?,
                field(Some(f), "enqueue_failed")?,
            ))
        })
        .collect();
    let callbacks = flows.iter().map(|f| f.1).max();
    ok &= verdict(
        "sles flow",
        callbacks.is_some_and(|c| c > 0)
            && flows
                .iter()
                .all(|&(e, c, f)| e <= c + SLES_BUFFERS && f == 0),
        &format!(
            "{} `{SLES_FLOW}` line(s) (enqueues, queue_callbacks, enqueue_failed) {flows:?}: want queue_callbacks > 0, enqueues <= queue_callbacks + {SLES_BUFFERS}, no failure",
            flows.len()
        ),
    );
    let aaudio = line_value(app, "pcm: aaudio ");
    let want_written = i64::try_from(NATIVE_FRAMES).unwrap_or(i64::MAX);
    ok &= verdict(
        "aaudio stream",
        field(aaudio, "open") == Some(0)
            && field(aaudio, "start") == Some(0)
            && field(aaudio, "written") == Some(want_written),
        &format!(
            "want open=0 start=0 written={want_written}, line: {}",
            aaudio.unwrap_or("no line")
        ),
    );
    // AudioManager's public focus API through AudioService's ordinary stack: the foreground gain and its identical repeat are GRANTED (1), a DELAY_OK request is GRANTED not DELAYED (2), each abandon succeeds (the top's, then the restored owner's and its repeat); the first listener sees LOSS_TRANSIENT when the transient gain takes focus (lost), then GAIN when the top abandons (restored)
    let focus = line_value(app, "focus: ");
    let want = [
        ("first", 1),
        ("repeat", 1),
        ("delayed", 1),
        ("abandon", 1),
        ("released", 1),
        ("again", 1),
        ("lost", FOCUS_LOSS_TRANSIENT),
        ("restored", FOCUS_GAIN),
    ];
    ok &= verdict(
        "audio focus",
        want.iter().all(|&(k, v)| field(focus, k) == Some(v)),
        &format!(
            "want first, repeat, delayed, abandon, released, again = 1 (GRANTED), lost = {FOCUS_LOSS_TRANSIENT} (LOSS_TRANSIENT), restored = {FOCUS_GAIN} (GAIN), line: {}",
            focus.unwrap_or("no line")
        ),
    );
    ok
}

/// The adaptive AAudio client (atl_audio_tone.c `aaudioAdaptive`, the NDK AAudio guide's buffer tuning: start at one burst, one burst more per xrun rise). Expected from the stream's parameters:
/// burst = AAudio's framesPerBurst of a legacy stream = the track's notification period (AudioStreamTrack::getFramesPerBurstFromDevice), which AudioFlinger caps at 20 ms of the track's rate for a
/// FAST request it denied and at half the buffer (Threads.cpp createTrack_l); a buffer of one burst holds less than one quantum, so the mixer comes up short every cycle until the tuner grew it to the
/// smallest whole number of bursts that holds a quantum, which needs the server's underrun tally to reach the client as xruns. The tuner ends after ADAPTIVE_STABLE_MS without a rise: each short
/// cycle starts an underrun of its own, so that window is ADAPTIVE_STABLE_MS of full cycles (from_tracks == requested).
fn adaptive_verdicts(app: &str, services: &str) -> bool {
    let line = line_value(app, "pcm: aaudio-adaptive ");
    let get = |k| field(line, k);
    let capacity = get("capacity").unwrap_or(0);
    let rate = i64::try_from(NATIVE_RATE_HZ).unwrap_or(i64::MAX);
    let want_burst = (FAST_DENIED_NOTIFY_MS * rate / 1000).min(capacity / 2);
    let quantum = i64::try_from(SPEC_FRAMES).unwrap_or(i64::MAX);
    let want_final = if want_burst > 0 {
        (quantum + want_burst - 1) / want_burst * want_burst
    } else {
        i64::MAX
    };
    let mut ok = verdict(
        "aaudio adaptive",
        get("open") == Some(0)
            && get("start") == Some(0)
            && get("burst") == Some(want_burst)
            && get("first") == Some(want_burst)
            && get("xruns").is_some_and(|x| x > 0)
            && get("final").is_some_and(|f| f >= want_final)
            && get("stable").is_some_and(|s| s >= ADAPTIVE_STABLE_MS),
        &format!(
            "want open=0 start=0 burst=first={want_burst}, xruns > 0, final >= {want_final} (whole bursts holding a {quantum}-frame quantum), stable >= {ADAPTIVE_STABLE_MS} ms; line: {}",
            line.unwrap_or("no line")
        ),
    );
    let tallied: i64 = app
        .lines()
        .chain(services.lines())
        .filter_map(|l| field(l.split(MIX_LINE).nth(1), MIX_TRACK_UNDERRUNS))
        .sum();
    ok &= verdict(
        "mixer track underruns",
        tallied > 0,
        &format!(
            "`{MIX_LINE}{MIX_TRACK_UNDERRUNS}=` sum {tallied}, want > 0 (the adaptive client's short cycles)"
        ),
    );
    ok
}

/// The policy engine's answers through AudioManager and AudioAttributes (policy.rs serves the strategy list built from the engine's default config, EngineDefaultConfig.h).
/// AudioManager.getVolumeGroupIdForAttributes walks that list (AudioProductStrategy.java:184-195, :353-362): USAGE_MEDIA is in STRATEGY_MEDIA (EngineDefaultConfig.h:89-91), the ring usage in STRATEGY_SONIFICATION (:43-47), listed before it.
/// Both must be found (not VOLUME_GROUP_NONE) and distinct. The TTS legacy stream's flags are FLAG_BEACON alone (AudioAttributes.java:1223-1225).
fn policy_verdicts(app: &str) -> bool {
    let group = line_value(app, "group: ");
    let media = field(group, "media");
    let ringtone = field(group, "ringtone");
    let found = |g: Option<i64>| g.is_some_and(|g| g != VOLUME_GROUP_NONE);
    let mut ok = verdict(
        "volume group",
        found(media) && found(ringtone) && media != ringtone,
        &format!(
            "media {media:?}, ringtone {ringtone:?}, want both found (not {VOLUME_GROUP_NONE}) and distinct, line: {}",
            group.unwrap_or("no line")
        ),
    );
    let tts = line_value(app, "tts: ");
    let flags = field(tts, "flags");
    ok &= verdict(
        "tts flags",
        flags == Some(TTS_FLAGS),
        &format!(
            "flags {flags:?}, want {TTS_FLAGS} (FLAG_BEACON), line: {}",
            tts.unwrap_or("no line")
        ),
    );
    ok
}

/// A release during prepare returns well inside the fixture's stall (MediaHttpRun STALL_MS = 2000).
const RELEASE_LIMIT_MS: i64 = 1000;
/// The fixture's dir.
const FIXTURE: &str = "xtask-harness/testdata/audio";
/// Main.onCreate's log tag and the line that ends the run.
const TAG: &str = "AtlAudio: ";
const DONE: &str = "AtlAudio: done";
/// The run's time limit: the APK's start, the two binder lookups' waits (5 s each when a service is missing) and the two tracks.
const LIMIT: Duration = Duration::from_secs(180);

/// The served profile: the PCM output's granted rate and quantum, which on this host are PipeWire's defaults (`default.clock.rate`, `default.clock.quantum`). The expectation is worked from these, not read back from the service.
const SPEC_RATE_HZ: u64 = 48_000;
const SPEC_FRAMES: u64 = 1024;
const SPEC_LATENCY_MS: u64 = 42;
/// The request Main.java makes: 44100 Hz, stereo (2 channels), 16-bit (2 bytes per sample).
const REQ_RATE_HZ: u64 = 44_100;
const REQ_CHANNELS: u64 = 2;
const REQ_BYTES_PER_SAMPLE: u64 = 2;
/// The static track's buffer in Main.java (`STATIC_BYTES`): 4096 bytes, one frame per 4 bytes of the request. Not rounded: a shared-buffer track keeps its frame count (Tracks.cpp:162 rounds only a streaming track).
const STATIC_BYTES: u64 = 4096;

/// The counter lines the in-process check needs: AudioFlinger's ids, rate and track, AudioPolicyService's output. getOutputForAttr is not served (policy.rs): no client on the game path calls it (AudioTrack asks getOutput(stream)), so it is not required here.
const IN_PROCESS: [&str; 4] = [
    "answered IAudioFlingerService.newAudioUniqueId",
    "answered IAudioFlingerService.sampleRate",
    "answered IAudioPolicyService.getOutput",
    "answered IAudioFlingerService.createTrack",
];
/// The counter line of a FAST request the server refused (flinger.rs createTrack).
const FAST_REFUSED: &str = "refused IAudioFlingerService.createTrack.FAST";
/// The counter line of a createTrack the server refused for want of an output (flinger.rs createTrack, AOSP AudioFlinger.cpp:1155).
const OUTPUT_REFUSED: &str = "refused IAudioFlingerService.createTrack.output";
/// AudioTrack.STATE_UNINITIALIZED: a track whose native setup failed.
const STATE_UNINITIALIZED: i64 = 0;
/// The constructor's message when the minimum buffer is refused (AudioTrack.java:2024, from audioBuffSizeCheck at :863).
const MIN_BUFFER_REFUSED: &str = "Invalid audio buffer size";
/// AudioTrack.STATE_INITIALIZED.
const STATE_INITIALIZED: i64 = 1;
/// AudioTrack.STATE_NO_STATIC_DATA (AudioTrack.java:170): a static track whose native setup succeeded and that has no data yet (set at :907).
const STATE_NO_STATIC_DATA: i64 = 2;
/// AudioPlaybackConfiguration.PLAYER_PIID_INVALID: a player that has no piid.
const PIID_INVALID: i64 = -1;

/// The PCM tones (game audio A2). Main.java plays them in this order: a static track of STATIC_TONE_HZ (TONE_FRAMES frames at TONE_RATE_HZ), then a streaming track of STREAM_TONE_HZ in FMOD's Java output shape (STREAM_FRAMES at STREAM_RATE_HZ: Temple Run's FMOD asks 24000 Hz, stream-type constructor, byte writes), both TONE_DBFS peak, with a gap of about 0.5 s between. The fixture's samples come from the same values.
const TONE_RATE_HZ: u64 = 44_100;
const TONE_FRAMES: u64 = 22_050;
const STREAM_RATE_HZ: u64 = 24_000;
const STREAM_FRAMES: u64 = 12_000;
const STATIC_TONE_HZ: f64 = 1_000.0;
const STREAM_TONE_HZ: f64 = 500.0;
/// The third tone: a float streaming track (ENCODING_PCM_FLOAT, Angry Birds 2's FMOD AAudio shape) of STREAM_FRAMES at STREAM_RATE_HZ, the same level.
const FLOAT_TONE_HZ: f64 = 750.0;
/// The native tones (testdata/audio/jni/atl_audio_tone.c, Main.java NATIVE_*): the fourth through OpenSL ES's simple buffer queue (wilhelm), the fifth through AAudio's data callback, each 16-bit stereo, NATIVE_FRAMES at NATIVE_RATE_HZ, TONE_DBFS peak. 1.5 s each, so `sles-flow:` (one line per second at most, sles.rs `flow`) prints mid-stream, after callbacks began.
const SLES_TONE_HZ: f64 = 1_500.0;
const AAUDIO_TONE_HZ: f64 = 250.0;
const NATIVE_RATE_HZ: u64 = 48_000;
const NATIVE_FRAMES: u64 = 72_000;
/// The OpenSL queue: buffers of SLES_BUFFER_FRAMES, SLES_BUFFERS deep (atl_audio_tone.c). Every buffer enqueued past the first SLES_BUFFERS follows a completion callback, so at any moment enqueues <= queue_callbacks + SLES_BUFFERS.
const SLES_BUFFER_FRAMES: u64 = 1_024;
const SLES_BUFFERS: i64 = 2;
/// The native fixture: library, source, minSdk (the APK's, AndroidManifest.xml), and the define of `--break-tone` (zero amplitude).
const TONE_LIB: &str = "libatl_audio_tone.so";
const TONE_SOURCE: &str = "jni/atl_audio_tone.c";
const TONE_MIN_SDK: u32 = 21;
const TONE_SILENT: &str = "-DATL_TONE_SILENT";
/// The wilhelm data path's counter line (atl-native-bridge engine/sles.rs `flow`).
const SLES_FLOW: &str = "sles-flow: ";
/// The mixer's counter line (atl-audioflinger output.rs) and its field of frames above silence; the gate wants one line with audible > 0 (the tones went through the mix, not around it).
const MIX_LINE: &str = "audio-mix: ";
const MIX_AUDIBLE: &str = "audible";
/// Its field of streaming frames written but never mixed (unread when the track was removed, or flushed), and the line output.rs writes at each such removal.
const MIX_DROPPED: &str = "dropped";
const MIX_DROPPED_LINE: &str = "track removed with frames it never played";
/// Its field of underruns the tracks' clients saw begin (the steps of their xrun counts).
const MIX_TRACK_UNDERRUNS: &str = "track_underruns";
/// AudioFlinger's cap on the notification period of a FAST request it denied: 20 ms (Threads.cpp createTrack_l, `FMS_20`).
const FAST_DENIED_NOTIFY_MS: i64 = 20;
/// Main.java ADAPTIVE_STABLE_MS: the adaptive tuner ends after this many ms without an xrun rise.
const ADAPTIVE_STABLE_MS: i64 = 1_000;
/// AudioManager.AUDIOFOCUS_LOSS_TRANSIENT (-1 * AUDIOFOCUS_GAIN_TRANSIENT, AudioManager.java:4333): the first listener's loss when the transient gain takes focus (FocusRequester.focusLossForGainRequest).
const FOCUS_LOSS_TRANSIENT: i64 = -2;
/// AudioManager.AUDIOFOCUS_GAIN (AudioManager.java:4296): the first listener's regain when the top abandons (notifyTopOfAudioFocusStack -> handleFocusGain).
const FOCUS_GAIN: i64 = 1;
/// AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK (AudioManager.java:4340).
const FOCUS_LOSS_CAN_DUCK: i64 = -3;
/// The ducker: the fixture built again under this package (another uid). It holds GAIN_TRANSIENT_MAY_DUCK while the fixture plays (Main.java duckPhase, DUCK_*).
const DUCKER: &str = "com.example.atlaudio.ducker";
/// The ducker's target sdk: Build.VERSION_CODES.UPSIDE_DOWN_CAKE (34), the last level the focus hardening exempts (VANILLA_ICE_CREAM, 35, and up are checked).
const DUCKER_TARGET_SDK: u32 = 34;
/// Main.java DUCK_TONE_HZ (a music player, CONTENT_TYPE_MUSIC) and SPEECH_TONE_HZ (CONTENT_TYPE_SPEECH): the sixth and seventh tones, each at TONE_DBFS.
const DUCK_TONE_HZ: f64 = 2_000.0;
const SPEECH_TONE_HZ: f64 = 3_000.0;
/// Main.java DUCK_HOLD_MS: how long the ducker holds its focus.
const DUCK_HOLD_MS: f64 = 2_000.0;
/// PlaybackActivityMonitor DUCK_VSHAPE (PlaybackActivityMonitor.java:93-103): the music player's level falls to DUCK_VOLUME over DUCK_RAMP_MS (getFocusRampTimeMs(MAY_DUCK, USAGE_NOTIFICATION), MediaFocusControl.java:1082-1088),
/// and the reverse on restore climbs back over the same time. Typed in from the pinned source, not read from atl-services.
const DUCK_VOLUME: f64 = 0.2;
const DUCK_RAMP_MS: f64 = 500.0;
/// AudioVolumeGroup.DEFAULT_VOLUME_GROUP (AudioVolumeGroup.java:47): the answer when no strategy matches (AudioProductStrategy.java:194, :350).
const VOLUME_GROUP_NONE: i64 = -1;
/// AudioAttributes.FLAG_BEACON (AudioAttributes.java:404, `0x1 << 3`): the TTS legacy stream's flags, set by its case (:1225) and carried by the default TTS attributes (EngineDefaultConfig.h:132).
const TTS_FLAGS: i64 = 1 << 3;
const TONE_DBFS: f64 = -12.0;
/// Silence that separates two tone runs in the recording (the gap is about 0.5 s).
const GAP_SECONDS: f64 = 0.2;
/// As audio_pcm.rs: a sample at or above -60 dB of the peak counts as tone.
const PRESENCE_DB: f64 = -60.0;
const FREQ_TOLERANCE_HZ: f64 = 1.0;
const LEVEL_TOLERANCE_DB: f64 = 1.0;
/// One quantum of PipeWire's default graph (1024 frames, `default.clock.quantum`): the length tolerance, and the trim at each edge of a run before frequency and level are measured.
const QUANTUM_FRAMES: usize = 1_024;

/// AudioSystem::calculateMinFrameCount at speed 1.0, in frames: `minBufCount` quanta (at least 2) of `sourceFramesNeeded + 2` source frames each, the stretch's `+1 +1` (AudioResamplerPublic.h:109).
/// The source frames are `dst * src / dstRate + 1 + 1` (uint64 math), since the rates differ.
fn expected_min_frames() -> u64 {
    let period_ms = 1000 * SPEC_FRAMES / SPEC_RATE_HZ;
    let min_buf = (SPEC_LATENCY_MS / period_ms).max(2);
    let needed = SPEC_FRAMES * REQ_RATE_HZ / SPEC_RATE_HZ + 2;
    min_buf * (needed + 2)
}

/// The frame count of a track requested at the minimum buffer: AudioFlinger rounds a streaming track's frame count up to a power of two (Tracks.cpp:162, `roundup`).
fn expected_track_frames() -> u64 {
    expected_min_frames().next_power_of_two()
}

/// The value of the app's `AtlAudio: <key><value>` line, the last one if the app logged it twice.
fn line_value<'a>(app: &'a str, key: &str) -> Option<&'a str> {
    app.lines()
        .filter_map(|l| l.find(TAG).map(|i| &l[i + TAG.len()..]))
        .filter_map(|m| m.strip_prefix(key))
        .next_back()
}

/// The integer of `key=<n>` among a log line's fields (`state=1 piid=7 frames=2048`).
fn field(text: Option<&str>, key: &str) -> Option<i64> {
    text?
        .split_whitespace()
        .find_map(|f| f.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
}

fn verdict(name: &str, pass: bool, detail: &str) -> bool {
    println!(
        "audio-app: {name}: {} {detail}",
        if pass { "PASS" } else { "FAIL" }
    );
    pass
}

/// Runs of samples whose magnitude reaches `threshold`; two runs are one when at most `gap` samples lie between them.
fn segments(x: &[f32], threshold: f32, gap: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (i, v) in x.iter().enumerate() {
        if v.abs() < threshold {
            continue;
        }
        match runs.last_mut() {
            Some(run) if i - run.1 <= gap => run.1 = i,
            _ => runs.push((i, i)),
        }
    }
    runs
}

/// The presence level: a sample at or above PRESENCE_DB of the tone's peak counts as tone.
fn presence() -> f32 {
    let amplitude = 10f64.powf(TONE_DBFS / 20.0);
    (amplitude * 10f64.powf(PRESENCE_DB / 20.0)) as f32
}

/// The PCM checks (game audio A2): the recording holds the static tone, then the streaming tone, each a run of samples above the presence level. Length, frequency and level come from the fixture's input (TONE_*), never from the server. A sample beyond full scale fails the run before any tone is measured.
fn pcm_verdicts(rec: &Recording) -> bool {
    let bad = out_of_range(&rec.samples);
    if !verdict(
        "pcm range",
        bad == 0,
        &format!(
            "{bad} of {} samples NaN or beyond ±{FULL_SCALE} (full scale)",
            rec.samples.len()
        ),
    ) {
        return false;
    }
    let rate = u64::from(rec.rate);
    let amplitude = 10f64.powf(TONE_DBFS / 20.0);
    let expected_rms = amplitude / std::f64::consts::SQRT_2;
    let threshold = presence();
    let gap = (GAP_SECONDS * f64::from(rec.rate)) as usize;
    let runs = segments(&rec.channel(0), threshold, gap);
    let mut ok = verdict(
        "pcm tones",
        runs.len() == 7,
        &format!(
            "{} run(s) of tone, want 7 (static, streaming, float streaming, OpenSL ES, AAudio, ducked music, speech)",
            runs.len()
        ),
    );
    ok &= duck_levels(rec, runs.get(5).copied(), runs.get(6).copied());
    let native = NATIVE_FRAMES * rate / NATIVE_RATE_HZ;
    for (i, (name, hz, want)) in [
        ("static", STATIC_TONE_HZ, TONE_FRAMES * rate / TONE_RATE_HZ),
        (
            "stream",
            STREAM_TONE_HZ,
            STREAM_FRAMES * rate / STREAM_RATE_HZ,
        ),
        (
            "float",
            FLOAT_TONE_HZ,
            STREAM_FRAMES * rate / STREAM_RATE_HZ,
        ),
        ("sles", SLES_TONE_HZ, native),
        ("aaudio", AAUDIO_TONE_HZ, native),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(&(first, last)) = runs.get(i) else {
            ok &= verdict(&format!("pcm {name} tone"), false, "not in the recording");
            continue;
        };
        let span = last - first + 1;
        ok &= verdict(
            &format!("pcm {name} length"),
            (span as u64).abs_diff(want) <= QUANTUM_FRAMES as u64,
            &format!("{span} frames at {rate} Hz, want {want} ±{QUANTUM_FRAMES} (one quantum)"),
        );
        if span <= 2 * QUANTUM_FRAMES {
            ok &= verdict(
                &format!("pcm {name} frequency"),
                false,
                "run shorter than two quanta",
            );
            continue;
        }
        // the central part: one quantum off each edge, so edge timing does not reach the estimates
        for ch in 0..usize::from(rec.channels) {
            let x = rec.channel(ch);
            let central = &x[first + QUANTUM_FRAMES..=last - QUANTUM_FRAMES];
            let got = frequency_hz(central, rate as f64);
            ok &= verdict(
                &format!("pcm {name} frequency"),
                got.is_some_and(|f| (f - hz).abs() <= FREQ_TOLERANCE_HZ),
                &format!("ch{ch} {got:?} Hz, want {hz} ±{FREQ_TOLERANCE_HZ}"),
            );
            let level_db = 20.0 * (rms(central) / expected_rms).log10();
            ok &= verdict(
                &format!("pcm {name} level"),
                level_db.abs() <= LEVEL_TOLERANCE_DB,
                &format!("ch{ch} {level_db:+.2} dB re A/√2, want ±{LEVEL_TOLERANCE_DB}"),
            );
        }
    }
    ok
}

/// The level of each QUANTUM_FRAMES window of channel 0 in `run` (one quantum off each edge), in dB re the tone's A/√2.
fn window_levels(rec: &Recording, (first, last): (usize, usize)) -> Vec<f64> {
    let expected_rms = 10f64.powf(TONE_DBFS / 20.0) / std::f64::consts::SQRT_2;
    let x = rec.channel(0);
    if last < first + 3 * QUANTUM_FRAMES {
        return Vec::new();
    }
    x[first + QUANTUM_FRAMES..=last - QUANTUM_FRAMES]
        .as_chunks::<QUANTUM_FRAMES>()
        .0
        .iter()
        .map(|w| 20.0 * (rms(w) / expected_rms).log10())
        .collect()
}

/// The framework duck in the PCM (PlaybackActivityMonitor duckPlayers / DuckedApp): the music run starts and ends at the tone's full level (restore returns the original PCM), and in between holds the
/// duck level 20·log10(DUCK_VOLUME) for at least DUCK_HOLD_MS - 2·DUCK_RAMP_MS (the hold less a ramp down and a ramp up), never below it. The speech run is never ducked: every window at full level.
/// The ramps' timing is not judged here (fade timing has its own gate).
fn duck_levels(
    rec: &Recording,
    music: Option<(usize, usize)>,
    speech: Option<(usize, usize)>,
) -> bool {
    let duck_db = 20.0 * DUCK_VOLUME.log10();
    let at = |level: f64, want: f64| (level - want).abs() <= LEVEL_TOLERANCE_DB;
    let window_ms = QUANTUM_FRAMES as f64 * 1000.0 / f64::from(rec.rate);
    let want_ms = DUCK_HOLD_MS - 2.0 * DUCK_RAMP_MS;
    let levels = music.map(|r| window_levels(rec, r)).unwrap_or_default();
    let (head, tail) = (levels.first().copied(), levels.last().copied());
    let mut longest = 0usize;
    let mut current = 0usize;
    for &l in &levels {
        current = if at(l, duck_db) { current + 1 } else { 0 };
        longest = longest.max(current);
    }
    let lowest = levels.iter().copied().fold(f64::INFINITY, f64::min);
    let held_ms = longest as f64 * window_ms;
    let mut ok = verdict(
        "pcm duck",
        head.is_some_and(|h| at(h, 0.0))
            && tail.is_some_and(|t| at(t, 0.0))
            && held_ms >= want_ms
            && lowest >= duck_db - LEVEL_TOLERANCE_DB,
        &format!(
            "music run: first {head:?} dB, last {tail:?} dB (want 0 ±{LEVEL_TOLERANCE_DB}), at {duck_db:.2} dB for {held_ms:.0} ms (want >= {want_ms:.0}), lowest {lowest:.2} dB (want >= {:.2})",
            duck_db - LEVEL_TOLERANCE_DB
        ),
    );
    if let Some((first, last)) = music {
        let x = rec.channel(0);
        let got = frequency_hz(&x[first..=last], f64::from(rec.rate));
        ok &= verdict(
            "pcm duck frequency",
            got.is_some_and(|f| (f - DUCK_TONE_HZ).abs() <= FREQ_TOLERANCE_HZ),
            &format!("{got:?} Hz, want {DUCK_TONE_HZ} ±{FREQ_TOLERANCE_HZ}"),
        );
    }
    let speech_levels = speech.map(|r| window_levels(rec, r)).unwrap_or_default();
    let off = speech_levels.iter().filter(|&&l| !at(l, 0.0)).count();
    ok &= verdict(
        "pcm speech undiminished",
        !speech_levels.is_empty() && off == 0,
        &format!(
            "{off} of {} windows off 0 ±{LEVEL_TOLERANCE_DB} dB",
            speech_levels.len()
        ),
    );
    if let Some((first, last)) = speech {
        let x = rec.channel(0);
        let got = frequency_hz(&x[first..=last], f64::from(rec.rate));
        ok &= verdict(
            "pcm speech frequency",
            got.is_some_and(|f| (f - SPEECH_TONE_HZ).abs() <= FREQ_TOLERANCE_HZ),
            &format!("{got:?} Hz, want {SPEECH_TONE_HZ} ±{FREQ_TOLERANCE_HZ}"),
        );
    }
    ok
}

/// The focus side of the duck phases (Main.java duckPhase): both phases granted and answered by the ducker (another uid, its own log).
/// The music player is handled by the framework: no focus change reaches it (FocusRequester.handleFocusLoss:425-438, handleFocusGain:368). The speech player is not ducked (duckPlayers:836-843), so it gets CAN_DUCK then GAIN.
fn duck_verdicts(app: &str, ducker: &str) -> bool {
    let mut ok = true;
    for (phase, want) in [
        ("music", String::new()),
        ("speech", format!("{FOCUS_LOSS_CAN_DUCK},{FOCUS_GAIN}")),
    ] {
        let line = line_value(app, &format!("duck: phase={phase} "));
        let changes = line
            .and_then(|l| {
                l.split_whitespace()
                    .find_map(|f| f.strip_prefix("changes="))
            })
            .map(str::to_owned);
        let theirs = line_value(ducker, &format!("ducker: phase={phase} "));
        ok &= verdict(
            &format!("duck {phase} focus"),
            field(line, "granted") == Some(1)
                && field(line, "back") == Some(1)
                && changes.as_deref() == Some(want.as_str())
                && field(theirs, "request") == Some(1)
                && field(theirs, "abandon") == Some(1),
            &format!(
                "want granted=1 back=1 changes=[{want}] and the ducker's request=1 abandon=1; line: {}; ducker: {}",
                line.unwrap_or("no line"),
                theirs.unwrap_or("no line")
            ),
        );
    }
    ok
}

/// A socket file nothing listens on: the unreachable server `--unreachable` names to atld. Dropping a std listener leaves the file, so it stays for the run.
fn stale_socket(work: &Path) -> Result<PathBuf> {
    fs::create_dir_all(work)?;
    let socket = std::path::absolute(work.join("pipewire-stale"))?;
    let _ = fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    drop(listener);
    Ok(socket)
}

/// The unreachable-server checks: the launch survives (the app reaches `done`), the track fails with AOSP's error path (STATE_UNINITIALIZED, the refusal counted), and the sink holds no tone.
fn unreachable_verdicts(app: &str, services: &str, wav: &Path) -> bool {
    let mut ok = verdict(
        "launch",
        app.contains(DONE),
        "the app reached `done` with no audio server",
    );
    // the streaming track asks getMinBufferSize first; with no output that is an error, so its constructor throws (AudioTrack.java:863, :2024)
    let track = line_value(app, "track: ");
    ok &= verdict(
        "streaming track",
        track.is_some_and(|l| l.contains(MIN_BUFFER_REFUSED)),
        &format!(
            "refused before createTrack, line: {}",
            track.unwrap_or("no line")
        ),
    );
    // the static track needs no minimum buffer: createTrack itself is refused (AudioFlinger.cpp:1155-1158), so the track is STATE_UNINITIALIZED
    let stat = line_value(app, "static: ");
    let stat_state = field(stat, "state");
    ok &= verdict(
        "static track",
        stat_state == Some(STATE_UNINITIALIZED),
        &format!(
            "state {stat_state:?} (STATE_UNINITIALIZED), line: {}",
            stat.unwrap_or("no line")
        ),
    );
    let refused = app.contains(OUTPUT_REFUSED) || services.contains(OUTPUT_REFUSED);
    ok &= verdict(
        "refusal counted",
        refused,
        "createTrack refused for want of an output",
    );
    let recording = fs::read(wav)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| read_wav(&bytes));
    ok &= match recording {
        Ok(rec) => {
            let gap = (GAP_SECONDS * f64::from(rec.rate)) as usize;
            let runs = segments(&rec.channel(0), presence(), gap).len();
            verdict(
                "no sound",
                runs == 0,
                &format!("{runs} run(s) of tone in the recording, want 0"),
            )
        }
        Err(e) => verdict("no sound", false, &format!("{e:#}")),
    };
    ok
}

/// The media run's lines. Position: a 1x player's getCurrentPosition moves with the wall clock. Timestamp: the frames between two AudioTrack timestamps are their time apart at the track's rate, each timestamp a mix quantum coarse.
/// Renderer: a NuPlayerRenderer that sleeps between drains stays far under a tenth of a core; one that reposts with no delay takes most of one.
fn media_verdicts(app: &str) -> bool {
    for l in app.lines().filter(|l| l.contains("media: ")) {
        println!("{l}");
    }
    // two quanta of the served output
    let slack_ms = i64::try_from(2 * SPEC_FRAMES * 1000 / SPEC_RATE_HZ).unwrap_or(0) + 1;
    let position = line_value(app, "media: position ");
    let (moved, wall) = (field(position, "delta_ms"), field(position, "wall_ms"));
    let mut ok = verdict(
        "media position",
        moved
            .zip(wall)
            .is_some_and(|(m, w)| (m - w).abs() <= 2 * slack_ms),
        &format!(
            "moved {moved:?} ms in {wall:?} ms (within {} ms)",
            2 * slack_ms
        ),
    );
    let ts = line_value(app, "media: timestamp ");
    let (got, frames, ns) = (field(ts, "ok"), field(ts, "frames"), field(ts, "ns"));
    let rate = i64::try_from(TONE_RATE_HZ).unwrap_or(0);
    let slack = slack_ms * rate / 1000;
    ok &= verdict(
        "media timestamp",
        got == Some(1)
            && frames
                .zip(ns)
                .is_some_and(|(f, n)| n > 0 && (f - n * rate / 1_000_000_000).abs() <= slack),
        &format!("ok {got:?}, {frames:?} frames in {ns:?} ns at {rate} Hz (within {slack})"),
    );
    let windows: Vec<i64> = app
        .lines()
        .filter_map(|l| l.split("media: ").nth(1))
        .filter_map(|l| field(Some(l), "renderer_cpu_ms").zip(field(Some(l), "wall_ms")))
        .map(|(cpu, wall)| cpu * 100 / wall.max(1))
        .collect();
    let busiest = windows.iter().copied().max();
    ok &= verdict(
        "media renderer",
        busiest.is_some_and(|p| p < 10),
        &format!(
            "busiest of {} windows: {busiest:?} % of a core (< 10)",
            windows.len()
        ),
    );
    ok
}

/// The media-http run (MediaHttpRun.java): what each case must report. A seek into the WAV while it streams must be answered and playback end; release must not wait out the stalled response and the app must outlive it; a URL that is no file (404) and an MP3 (no MP3 extractor or decoder yet) end in onError.
fn media_http_verdicts(app: &str) -> bool {
    for l in app.lines().filter(|l| l.contains("media-http: ")) {
        println!("{l}");
    }
    let case = |name: &str| line_value(app, &format!("media-http: {name} "));
    let mut ok = true;
    let played = [("prepared", 1), ("completed", 1), ("error", 0)];
    let failed = [("prepared", 0), ("error", 1)];
    for (name, want) in [
        ("ogg", &played[..]),
        ("wav", &played[..]),
        ("seek", &[("seeked", 1), ("completed", 1), ("error", 0)][..]),
        ("release", &[("alive", 1)][..]),
        ("404", &failed[..]),
        ("mp3", &failed[..]),
        ("datasource", &played[..]),
    ] {
        let line = case(name);
        ok &= verdict(
            &format!("media-http {name}"),
            want.iter().all(|&(k, v)| field(line, k) == Some(v)),
            &format!("want {want:?}, line: {}", line.unwrap_or("no line")),
        );
    }
    let longest = field(case("release"), "longest_ms");
    ok &= verdict(
        "media-http release time",
        longest.is_some_and(|ms| ms < RELEASE_LIMIT_MS),
        &format!("longest release {longest:?} ms, want < {RELEASE_LIMIT_MS}"),
    );
    ok &= verdict(
        "media-http done",
        app.lines().any(|l| l.contains(DONE)),
        "the app reached `done`",
    );
    ok
}

/// The media run's assets: its selector (`http`: the media-http run) and one tone as OGG Vorbis, PCM WAV and MP3.
fn media_assets(dir: &Path, http: bool) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("media"), if http { "http" } else { "" })?;
    for (name, seconds, codec) in [
        ("tone.ogg", "1.5", "libvorbis"),
        ("tone.wav", "6", "pcm_s16le"),
        ("tone.mp3", "1.5", "libmp3lame"),
    ] {
        host_art::exec(
            std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg(format!(
                    "sine=frequency=440:sample_rate=44100:duration={seconds}"
                ))
                .args(["-ac", "2", "-c:a", codec])
                .arg(dir.join(name)),
            "ffmpeg media fixture",
        )?;
    }
    Ok(())
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let rt = Runtime::new(
        root,
        "audio-app",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "audio",
        args.verbose,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?;
    let rt = if args.break_serve {
        rt.without_audio_service()
    } else {
        rt
    };
    let rt = if args.break_cblk {
        rt.with_broken_cblk()
    } else {
        rt
    };
    let rt = if args.break_mix {
        rt.with_broken_mix()
    } else {
        rt
    };
    let work = rt.out.join("audio");
    // the volume run's asset: its presence selects the fixture's volume run, its text the index the fixture sets
    let assets = work.join("assets");
    if args.volume {
        std::fs::create_dir_all(&assets)?;
        std::fs::write(
            assets.join(crate::app_volume::ASSET),
            crate::app_volume::WRITE_INDEX.to_string(),
        )?;
    }
    if args.media || args.media_http {
        media_assets(&assets, args.media_http)?;
    }
    let rt = if args.unreachable {
        rt.with_pipewire_remote(stale_socket(&work)?)
    } else {
        rt
    };
    let native = tone_libs(root, &args.host, &work.join("jni"), args.break_tone)?;
    let apk = rt.apk.build(
        &root.join(FIXTURE),
        &work.join("apk"),
        &[],
        Some(&native),
        (args.volume || args.media || args.media_http).then_some(assets.as_path()),
    )?;
    let m = manifest::read(&rt.apk.aapt2, &apk)?;
    println!("audio-app: built {} ({})", apk.display(), m.name);
    // the ducker: the same fixture under DUCKER, so a second uid holds the duck (Main.java duckPhase)
    let ducker_src = work.join("ducker-src");
    let _ = fs::remove_dir_all(&ducker_src);
    crate::broadcast::copy_tree(&root.join(FIXTURE), &ducker_src)?;
    let ducker_manifest = ducker_src.join("AndroidManifest.xml");
    let text = fs::read_to_string(&ducker_manifest)?;
    // and targeting DUCKER_TARGET_SDK: its focus request comes from a receiver, not the foreground, which AOSP's hardening blocks from target 35 on (AudioService.java:11324-11331, HardeningEnforcer.blockFocusMethod)
    let renamed = text
        .replace(
            &format!("package=\"{}\"", m.name),
            &format!("package=\"{DUCKER}\""),
        )
        .replace(
            "android:targetSdkVersion=\"36\"",
            &format!("android:targetSdkVersion=\"{DUCKER_TARGET_SDK}\""),
        );
    anyhow::ensure!(
        renamed != text,
        "{}: package not renamed",
        ducker_manifest.display()
    );
    fs::write(&ducker_manifest, renamed)?;
    let ducker = rt
        .apk
        .build(&ducker_src, &work.join("ducker-apk"), &[], None, None)?;
    let run = Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(m.name.clone()),
        packages: vec![Package::base(apk), Package::base(ducker)],
        shell: None,
        log_tags: args.log_tags.clone(),
    };
    // the output plays into the run's own null sink, its streams targeted at it; its monitor is recorded (audio_pcm.rs)
    let sink = format!("atl-audio-app-{}", std::process::id());
    let wav = work.join("recording.wav");
    let routing = Routing::setup(&sink)?;
    let rt = rt.with_audio_routing(&routing);
    let recorder = Recorder::start(&sink, &wav, u32::try_from(SPEC_RATE_HZ)?)?;
    let watch = StreamWatch::start(&sink);
    let mut atld_child = rt.start_atld(&run)?;
    let app_log = run.log(&m.name);
    let read = atl_diag::logfiles::read;
    let start = Instant::now();
    // while the fixture plays: its stream exists only until the process ends
    let volume = args
        .volume
        .then(|| crate::app_volume::steps(&format!("atl.{}", m.name), || read(&app_log)));
    // the volume run is judged by its steps alone: no wait for the fixture's end
    while volume.is_none() {
        if read(&app_log).lines().any(|l| l.contains(DONE)) {
            break;
        }
        if atld_child.try_wait()?.is_some() || run.app_ended() || start.elapsed() > LIMIT {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let streams = watch.stop();
    recorder.stop()?;
    drop(routing);
    if atld_child.try_wait()?.is_none() {
        run.stop(&mut atld_child)?;
    }
    let app = read(&app_log);
    let services = read(&run.log("services"));
    if args.verbose {
        println!("---- app log\n{app}");
    }
    for l in counter_lines(&services) {
        println!("audio-app: counter {l}");
    }
    if let Some(steps) = volume {
        let mut ok = true;
        for (name, pass, detail) in &steps {
            ok &= verdict(name, *pass, detail);
        }
        if !ok {
            for l in app
                .lines()
                .filter(|l| l.contains("app-volume:") || l.contains("AtlAudio: volume:"))
            {
                println!("{l}");
            }
        }
        return Ok(if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if args.media {
        return Ok(if media_verdicts(&app) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if args.media_http {
        let ok = media_http_verdicts(&app);
        return Ok(if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if args.unreachable {
        let ok = unreachable_verdicts(&app, &services, &wav);
        return Ok(if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let sessions: Vec<i64> = line_value(&app, "session: ")
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    let session_ok = matches!(sessions.as_slice(), [a, b] if *a > 0 && *b > 0 && a != b);
    let mut ok = verdict(
        "session ids",
        session_ok,
        &format!("{sessions:?} (nonzero, distinct)"),
    );

    let want = expected_min_frames() * REQ_CHANNELS * REQ_BYTES_PER_SAMPLE;
    let got: Option<i64> = line_value(&app, "minbuf: ").and_then(|v| v.trim().parse().ok());
    let frame_bytes = REQ_CHANNELS * REQ_BYTES_PER_SAMPLE;
    ok &= verdict(
        "min buffer",
        got == Some(i64::try_from(want)?),
        &format!(
            "got {got:?}, expected {want} bytes ({} frames)",
            want / frame_bytes
        ),
    );

    // AudioManager.getProperty: Integer.toString of the primary output's rate and HAL frame count, null when AudioFlinger answers 0 (AudioManager.java getProperty)
    let props = line_value(&app, "props: ");
    let want_props = format!("rate={SPEC_RATE_HZ} frames={SPEC_FRAMES}");
    ok &= verdict(
        "output properties",
        props == Some(want_props.as_str()),
        &format!("got {props:?}, expected {want_props} (the served profile)"),
    );

    let track = line_value(&app, "track: ");
    let state = field(track, "state");
    let piid = field(track, "piid");
    let frames = field(track, "frames");
    let want_frames = i64::try_from(expected_track_frames())?;
    ok &= verdict(
        "track init",
        state == Some(STATE_INITIALIZED),
        &format!(
            "state {state:?} (STATE_INITIALIZED), line: {}",
            track.unwrap_or("no line")
        ),
    );
    ok &= verdict(
        "track piid",
        piid.is_some_and(|p| p != 0 && p != PIID_INVALID),
        &format!("piid {piid:?} (nonzero)"),
    );
    ok &= verdict(
        "track frames",
        frames == Some(want_frames),
        &format!(
            "got {frames:?}, expected {want_frames} (the min buffer rounded up to a power of two)"
        ),
    );

    let fast = line_value(&app, "fast: ");
    let fast_state = field(fast, "state");
    let fast_refused = app.contains(FAST_REFUSED) || services.contains(FAST_REFUSED);
    ok &= verdict(
        "fast track",
        fast_state == Some(STATE_INITIALIZED) && fast_refused,
        &format!(
            "state {fast_state:?} (STATE_INITIALIZED); server refused FAST (counted): {fast_refused}"
        ),
    );

    let stat = line_value(&app, "static: ");
    let stat_state = field(stat, "state");
    let stat_frames = field(stat, "frames");
    let want_static = i64::try_from(STATIC_BYTES / (REQ_CHANNELS * REQ_BYTES_PER_SAMPLE))?;
    ok &= verdict(
        "static track",
        stat_state == Some(STATE_NO_STATIC_DATA) && stat_frames == Some(want_static),
        &format!(
            "state {stat_state:?} (STATE_NO_STATIC_DATA), frames {stat_frames:?}, expected {want_static} (the shared buffer's frames, not rounded)"
        ),
    );

    let in_process = IN_PROCESS
        .iter()
        .all(|n| app.contains(n) || services.contains(n));
    ok &= verdict(
        "in-process ids",
        in_process,
        "AudioFlinger and AudioPolicyService answered in the app process",
    );
    let audible = app
        .lines()
        .chain(services.lines())
        .filter(|l| l.contains(MIX_LINE))
        .filter_map(|l| field(l.split(MIX_LINE).nth(1), MIX_AUDIBLE))
        .max();
    ok &= verdict(
        "mixer audible",
        audible.is_some_and(|a| a > 0),
        &format!("largest `{MIX_LINE}{MIX_AUDIBLE}=` {audible:?}, want > 0"),
    );
    // every tone is played out before its track goes: a stopped track drains, so nothing the fixture wrote may be dropped. The removal line is written at once; the counters line may not come again before the process ends
    let removals: Vec<&str> = app
        .lines()
        .chain(services.lines())
        .filter(|l| l.contains(MIX_DROPPED_LINE))
        .collect();
    let dropped: i64 = app
        .lines()
        .chain(services.lines())
        .filter_map(|l| field(l.split(MIX_LINE).nth(1), MIX_DROPPED))
        .sum();
    ok &= verdict(
        "mixer dropped",
        removals.is_empty() && dropped == 0,
        &format!(
            "`{MIX_LINE}{MIX_DROPPED}=` sum {dropped}, {} `{MIX_DROPPED_LINE}` line(s) {removals:?}, want 0 and none",
            removals.len()
        ),
    );
    ok &= native_verdicts(&app, &services);
    ok &= adaptive_verdicts(&app, &services);
    ok &= policy_verdicts(&app);
    ok &= duck_verdicts(&app, &read(&run.log(DUCKER)));
    // the app's desktop identity: the desktop file ID rule `atl.<package>` (the window's app_id too), from the fixture's manifest
    let want_id = format!("atl.{}", m.name);
    let identity = streams.and_then(|s| identity_check(&s, &want_id, true));
    ok &= verdict(
        "stream identity",
        identity.is_ok(),
        identity.as_ref().unwrap_or_else(|e| e),
    );
    let pcm = fs::read(&wav)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| read_wav(&bytes));
    ok &= match pcm {
        Ok(recording) => pcm_verdicts(&recording),
        Err(e) => verdict("pcm recording", false, &format!("{e:#}")),
    };
    if !ok {
        println!("---- app log tail");
        for l in app
            .lines()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            println!("{l}");
        }
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
