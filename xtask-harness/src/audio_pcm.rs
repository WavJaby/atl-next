// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test audio-pcm` (plan A0): the PCM output of atl-platform-ui-linux plays a 1 kHz tone through PipeWire; this side records the sink it plays into and checks the recording.
//! The client is `crates/atl-platform-ui/examples/audio_pcm.rs`: this side builds and runs it, then checks the recording against values derived here from the arguments it was given, never from the client's own report. Gates:
//! 1. **frequency**: rising zero crossings, linearly interpolated over the tone's central part, give 1000 Hz ±1 Hz on both channels.
//! 2. **level**: the RMS of that part equals A/√2 within 1 dB on both channels, A = 10^(dBFS/20) of the requested peak.
//! 3. **duration**: from its first to its last sample above A·10^(-60/20), the tone spans the requested frames ±1 quantum (the client reports the server's quantum).
//! 4. **refusal**: a stream the server refuses to run ends the client with an `error` line, which fails the run; it is counted, never taken for silence.
//! 5. **rt**: counted, not judged: 1 when the stream's first callback had no SCHED_FIFO/SCHED_RR (rtkit absent on WSL, so 1 is expected there).
//! 6. **underruns**: counted, not judged: server cycles that found no buffer queued, where the sound was cut (0 expected).
//!
//! Breaks (each must turn the run red): `--break zeros` (the client writes silence: gates 1-3 fail), `--break no-target` (a PipeWire server with no session manager, so nothing links the stream: gate 4 fails),
//! `--break off-target` (the client's stream targets a second null sink, not the recorded one: gates 1-3 fail, so a stream that plays elsewhere is never taken for the gate's).
//!
//! Environment: the normal run makes a null sink of its own ([`Routing`], `pw-cli create-node`, removed on every exit path), targets the client's stream at it (`PIPEWIRE_PROPS`
//! `target.object` + `node.dont-fallback`) and records its monitor with `pw-record`. The session's default sink stays put while it is a real sink (WSL); on a host whose default is WirePlumber's auto_null fallback (no output device: k3, sifive, rvvm) the run's sink takes the default while it exists, and no output moves. Needs pipewire, pw-cli and pw-record on PATH. `no-target` runs its own server in a temporary runtime dir (`PIPEWIRE_RUNTIME_DIR`), so no real sink is reached in either mode.
//!
//! Evidence tier: isolated runtime against the real PipeWire graph; the Arch laptop runs the same gate (it needs no WSLg path).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::nested_wayland::dying_with_parent;
use crate::platform_ui::Built as Client;
use crate::verdict::{Failure, Verdict};

/// The tone's frequency in Hz, the client's `--freq` default.
const FREQ_HZ: f64 = 1000.0;
/// Frequency tolerance in Hz.
const FREQ_TOLERANCE_HZ: f64 = 1.0;
/// Level tolerance in dB.
const LEVEL_TOLERANCE_DB: f64 = 1.0;
/// Presence threshold relative to the tone's amplitude: samples below it count as silence. -60 dB is far under the tone and far above the 24-bit noise floor of a recorded null sink (which is exact zero).
const PRESENCE_DB: f64 = -60.0;
/// Channels the client plays: the tone on each, checked separately.
const CHANNELS: u16 = 2;
/// Seconds of recording before the client starts, so the tone is never cut at its onset.
const RECORD_LEAD_SECONDS: f64 = 0.1;
/// Bytes `pw-record` writes before the samples: its RIFF header with fmt and fact chunks is 80 bytes; the slack covers a larger one.
const WAV_HEADER_SLACK: u64 = 256;
/// How long the recorder may take to produce its lead, and the server its first socket.
const READY_LIMIT: Duration = Duration::from_secs(5);
/// How long a new null sink may take to show in the graph.
const ROUTE_LIMIT: Duration = Duration::from_secs(2);
/// The sink's object name; the process id keeps two runs apart.
const SINK_PREFIX: &str = "atl-audio-pcm";

#[derive(clap::Args)]
pub struct Args {
    /// Frames per second: the client's request, and the recording's rate.
    #[arg(long, default_value_t = 48000)]
    rate: u32,
    /// Peak amplitude of the tone in dBFS.
    #[arg(long, default_value_t = -12.0, allow_hyphen_values = true)]
    dbfs: f64,
    /// Tone length in milliseconds.
    #[arg(long, default_value_t = 1000)]
    duration_ms: u64,
    /// Deliberate fault that must turn the run red.
    #[arg(long = "break", value_enum)]
    break_: Option<Break>,
    /// Keep the recording and the logs in this directory instead of a temporary one.
    #[arg(long)]
    keep: Option<PathBuf>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Break {
    /// The client writes silence where the tone is.
    Zeros,
    /// No session manager links the client's stream: a private server, not the desktop's.
    NoTarget,
    /// The client's stream targets a second null sink, not the recorded one.
    OffTarget,
}

/// The client's report: the lines it printed and its exit status.
struct ClientRun {
    success: bool,
    error: Option<String>,
    quantum_frames: Option<u64>,
    rt_fallbacks: Option<u64>,
    underruns: Option<u64>,
    frames: Option<u64>,
}

/// Everything the run checked, and what failed.
#[derive(Default)]
struct Report {
    checks: usize,
    failures: Vec<Failure>,
}

impl Report {
    fn check(&mut self, step: &str, ok: bool, text: impl FnOnce() -> String) {
        self.checks += 1;
        if !ok {
            self.failures.push(Failure::step(step, text()));
        }
    }
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let client = crate::platform_ui::build_client(root, "audio_pcm")?;
    let dir = match &args.keep {
        Some(dir) => dir.clone(),
        None => std::env::temp_dir().join(format!("{SINK_PREFIX}-{}", std::process::id())),
    };
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut report = Report::default();
    let outcome = match args.break_ {
        Some(Break::NoTarget) => no_target(&client, args, &dir, &mut report),
        _ => normal(&client, args, &dir, &mut report),
    };
    if let Err(err) = outcome {
        report.failures.push(Failure::gate(&format!("{err:#}")));
    }
    if args.keep.is_none() {
        let _ = fs::remove_dir_all(&dir);
    }
    let verdict = Verdict {
        cmd: "audio-pcm",
        total: (report.checks > 0).then_some((report.checks, "checks")),
        skipped: Vec::new(),
        failures: report.failures,
    };
    println!("{}", verdict.line());
    Ok(if verdict.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Records the gate's null sink's monitor while the client plays into it (`off-target`: into a second one).
fn normal(client: &Client, args: &Args, dir: &Path, report: &mut Report) -> Result<()> {
    let name = format!("{SINK_PREFIX}-{}", std::process::id());
    let wav = dir.join("recording.wav");
    let routing = Routing::setup(&name)?;
    let decoy = match args.break_ {
        Some(Break::OffTarget) => Some(Routing::setup(&format!("{name}-elsewhere"))?),
        _ => None,
    };
    let target = decoy.as_ref().unwrap_or(&routing).stream_props();
    let recorder = Recorder::start(routing.name(), &wav, args.rate)?;
    let remote = atl_platform_host::app_access::pipewire_socket().context(
        "no PipeWire socket on this desktop: the normal run plays into the desktop's server",
    )?;
    let run = run_client(
        client,
        args,
        &[("PIPEWIRE_PROPS", std::ffi::OsStr::new(&target))],
        &remote,
    )?;
    recorder.stop()?;
    drop(decoy);
    drop(routing);
    if let Some(error) = &run.error {
        report.check("refusal", false, || {
            format!("the output refused to run: {error}")
        });
        return Ok(());
    }
    report.check("client", run.success, || {
        "the client exited with failure".to_owned()
    });
    if let Some(rt) = run.rt_fallbacks {
        println!(
            "rt: {rt} stream(s) ran without SCHED_FIFO/SCHED_RR (counted; no realtime grant from the session: rtkit absent, or the client not in an active local session)"
        );
    }
    if let Some(underruns) = run.underruns {
        println!(
            "underruns: {underruns} server cycle(s) without a buffer (counted; sound cut there)"
        );
    }
    let quantum = run
        .quantum_frames
        .context("the client reported no quantum")?;
    let frames = run.frames.context("the client reported no frame count")?;
    ensure!(frames > 0, "the client produced no frames");
    let recording =
        read_wav(&fs::read(&wav).with_context(|| format!("reading {}", wav.display()))?)?;
    check_recording(&recording, args, quantum, report)
}

/// Runs the client against a private server with no session manager: nothing links its stream, so the output must refuse its start.
fn no_target(client: &Client, args: &Args, dir: &Path, report: &mut Report) -> Result<()> {
    let runtime = dir.join("runtime");
    fs::create_dir_all(&runtime).with_context(|| format!("creating {}", runtime.display()))?;
    let env = [("PIPEWIRE_RUNTIME_DIR", runtime.as_os_str())];
    let mut server = PrivateServer::start(&runtime, dir)?;
    let run = run_client(client, args, &env, &runtime.join("pipewire-0"));
    server.stop();
    let run = run?;
    match run.error {
        Some(error) => report.check("refusal", false, || {
            format!("the output refused to run: {error}")
        }),
        None => report.check("refusal", false, || {
            "the output ran with no sink linked, and reported nothing".to_owned()
        }),
    }
    Ok(())
}

/// Checks the recording against the tone the client was asked for: values from `args` and the client's quantum, not from the client's output.
fn check_recording(
    recording: &Recording,
    args: &Args,
    quantum: u64,
    report: &mut Report,
) -> Result<()> {
    ensure!(
        recording.rate == args.rate && recording.channels == CHANNELS,
        "recording is {} Hz x {} channels, want {} Hz x {CHANNELS}",
        recording.rate,
        recording.channels,
        args.rate
    );
    let bad = out_of_range(&recording.samples);
    report.check("range", bad == 0, || {
        format!(
            "{bad} of {} samples NaN or beyond ±{FULL_SCALE} (full scale)",
            recording.samples.len()
        )
    });
    if bad > 0 {
        return Ok(());
    }
    let amplitude = 10f64.powf(args.dbfs / 20.0);
    let expected_rms = amplitude / std::f64::consts::SQRT_2;
    let threshold = (amplitude * 10f64.powf(PRESENCE_DB / 20.0)) as f32;
    let expected_frames = args.duration_ms * u64::from(args.rate) / 1000;
    let quantum = usize::try_from(quantum).context("quantum does not fit")?;
    for channel in 0..usize::from(CHANNELS) {
        let x = recording.channel(channel);
        let Some((first, last)) = active_span(&x, threshold) else {
            for gate in ["frequency", "level", "duration"] {
                report.check(gate, false, || {
                    format!("ch{channel}: no tone above the presence threshold (silence)")
                });
            }
            continue;
        };
        let span = last - first + 1;
        let span_frames = u64::try_from(span).context("span does not fit")?;
        report.check("duration", span_frames.abs_diff(expected_frames) <= quantum as u64, || {
            format!("ch{channel}: tone spans {span_frames} frames, want {expected_frames} ±{quantum} (one quantum)")
        });
        // the central part: one quantum off each edge, so edge timing does not reach the estimates
        if span <= 2 * quantum {
            for gate in ["frequency", "level"] {
                report.check(gate, false, || {
                    format!("ch{channel}: tone shorter than two quanta, nothing to measure")
                });
            }
            continue;
        }
        let central = &x[first + quantum..=last - quantum];
        let hz = frequency_hz(central, f64::from(recording.rate));
        match hz {
            Some(hz) => report.check(
                "frequency",
                (hz - FREQ_HZ).abs() <= FREQ_TOLERANCE_HZ,
                || format!("ch{channel}: {hz:.3} Hz, want {FREQ_HZ} ±{FREQ_TOLERANCE_HZ}"),
            ),
            None => report.check("frequency", false, || {
                format!("ch{channel}: fewer than two zero crossings")
            }),
        }
        let level_db = 20.0 * (rms(central) / expected_rms).log10();
        report.check("level", level_db.abs() <= LEVEL_TOLERANCE_DB, || {
            format!(
                "ch{channel}: RMS {level_db:+.2} dB against A/√2 ({:+.2} dBFS), want ±{LEVEL_TOLERANCE_DB} dB",
                args.dbfs - 3.0103
            )
        });
        println!(
            "ch{channel}: span {span_frames} frames (want {expected_frames} ±{quantum}), {} Hz, level {level_db:+.3} dB re A/√2",
            hz.map_or("n/a".to_owned(), |hz| format!("{hz:.3}"))
        );
    }
    Ok(())
}

/// Runs the client with the tone parameters of `args` (and a break, if any), connected to the server socket `remote`; returns what it printed. The client finds the platform module through LD_LIBRARY_PATH.
fn run_client(
    client: &Client,
    args: &Args,
    env: &[(&str, &std::ffi::OsStr)],
    remote: &Path,
) -> Result<ClientRun> {
    let mut command = Command::new(&client.exe);
    command
        .env("LD_LIBRARY_PATH", &client.module_dir)
        .arg("--rate")
        .arg(args.rate.to_string())
        .arg("--channels")
        .arg(CHANNELS.to_string())
        .arg("--freq")
        .arg(FREQ_HZ.to_string())
        .arg("--dbfs")
        .arg(args.dbfs.to_string())
        .arg("--duration-ms")
        .arg(args.duration_ms.to_string())
        .arg("--remote")
        .arg(remote);
    if matches!(args.break_, Some(Break::Zeros)) {
        command.args(["--break", "zeros"]);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().context("running the audio_pcm client")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut run = ClientRun {
        success: output.status.success(),
        error: None,
        quantum_frames: None,
        rt_fallbacks: None,
        underruns: None,
        frames: None,
    };
    for line in text.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "error" => run.error = Some(value.to_owned()),
            "quantum_frames" => run.quantum_frames = value.parse().ok(),
            "rt_fallbacks" => run.rt_fallbacks = value.parse().ok(),
            "underruns" => run.underruns = value.parse().ok(),
            "frames" => run.frames = value.parse().ok(),
            _ => {}
        }
    }
    Ok(run)
}

/// A run's own null sink, which the run's streams target by name; the session's default sink and every stream that is not the run's stay untouched, so two runs overlap freely.
/// PipeWire clients get the target the way a launcher passes it, libpipewire's `PIPEWIRE_PROPS` (read by every `pw_stream_new`); pulse clients get a pipewire-pulse of the run's own
/// ([`Routing::with_pulse`]) whose streams carry the same target. `node.dont-fallback`: a stream whose target is gone fails instead of falling back to the default sink.
/// Lifetime: the sink is a non-lingering node of a `pw-cli` holder of the run's own ([`holder_sh`] on a remote target, a child here), so PipeWire removes it when that client goes, however the run
/// ends -- nothing to destroy, nothing left behind. Dropping it stops the pulse server, then the holder.
pub(crate) struct Routing {
    name: String,
    holder: Option<Child>,
    pulse: Option<PulseServer>,
}

/// The adapter properties of a run's null node: `create-node adapter <this>`. Not lingering: the node lives as long as the client that made it.
/// state.restore-props=false: WirePlumber's state-stream neither restores nor saves this node's volume, so a run leaves no `Audio/Sink:node.name:<sink>` key in the user's state file.
fn null_node_props(name: &str, class: &str, extra: &str) -> String {
    format!(
        "{{ factory.name=support.null-audio-sink node.name={name} media.class={class} \
         audio.rate=48000 audio.channels={CHANNELS} audio.position=[ FL FR ] object.linger=false \
         {extra}state.restore-props=false }}"
    )
}

/// How long a remote run's holder may wait for its sink to show in the graph, in tenths of a second (the shell's poll step): [`ROUTE_LIMIT`].
const HOLDER_POLLS: u128 = ROUTE_LIMIT.as_millis() / 100;

/// Shell (POSIX sh, the remote run's script) that makes the run's own null sink `name` before atld starts: a `pw-cli` holder fed one line through a fifo, then a wait for the node to show; exit 6 if it does not.
/// The holder's stdin is the fifo opened read-write (`0<>`), so `pw-cli` holds a writer itself and the fifo never reaches EOF. A closed writer makes `pw-cli` spin (0.99 core, libpipewire 1.4.2, WSL, 2026-12-11); with `0<>` it blocks.
/// `timeout` bounds the holder at `limit_s` if the script dies before [`holder_end_sh`].
/// Sets `SK` (the holder's pid); holds no fd (fd 9 is the run lock). `dir`: a shell word naming the run's scratch dir. The sink goes with the holder. Same node and target as the local [`Routing`].
pub(crate) fn holder_sh(name: &str, dir: &str, limit_s: u64) -> String {
    let props = null_node_props(name, "Audio/Sink", "");
    let rt = "XDG_RUNTIME_DIR=\"/run/user/$(id -u)\"";
    format!(
        "rm -f {dir}/sink.fifo; mkfifo {dir}/sink.fifo || exit 6\n\
         {rt} timeout -k 2 {limit_s} pw-cli 0<>{dir}/sink.fifo > {dir}/sink.log 2>&1 &\nSK=$!\n\
         printf '%s\\n' 'create-node adapter {props}' > {dir}/sink.fifo\n\
         i=0\nuntil {rt} pw-cli ls Node 2>/dev/null | grep -qF 'node.name = \"{name}\"'; do\n  i=$((i + 1))\n  [ \"$i\" -le {HOLDER_POLLS} ] || {{ echo \"remote run: the run's null sink {name} does not show in the graph\" >&2; kill \"$SK\"; exit 6; }}\n  sleep 0.1\ndone\n\
         echo \"remote run: audio into the run's own null sink {name}\" >&2\n"
    )
}

/// Shell that ends [`holder_sh`]'s holder: its node, the run's sink, goes with it.
pub(crate) fn holder_end_sh() -> &'static str {
    "kill \"$SK\" 2>/dev/null || true\nwait \"$SK\" 2>/dev/null || true\n"
}

impl Routing {
    pub(crate) fn setup(name: &str) -> Result<Self> {
        Self::null_node(name, "Audio/Sink", "")
    }

    /// A run's own null source (`Audio/Source/Virtual`, silence), for capture checks (`xtask test sandbox` pipewire row); `priority.session=1` keeps every real source ahead of it as the default.
    pub(crate) fn source(name: &str) -> Result<Self> {
        Self::null_node(name, "Audio/Source/Virtual", "priority.session=1 ")
    }

    fn null_node(name: &str, class: &str, extra: &str) -> Result<Self> {
        use std::io::Write;
        // pw-cli spins on EOF instead of ending: a killed harness must end it, Drop does not run there
        let mut holder = dying_with_parent(&Command::new("pw-cli"), "KILL")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the pw-cli holder of the run's null sink")?;
        let line = format!(
            "create-node adapter {}\n",
            null_node_props(name, class, extra)
        );
        let sent = holder
            .stdin
            .as_mut()
            .context("the holder's stdin")?
            .write_all(line.as_bytes());
        // from here on Drop ends the holder, on every path
        let routing = Routing {
            name: name.to_owned(),
            holder: Some(holder),
            pulse: None,
        };
        sent.context("sending create-node to the holder")?;
        let deadline = Instant::now() + ROUTE_LIMIT;
        while node_id(name)?.is_none() {
            ensure!(
                Instant::now() < deadline,
                "the null sink {name} does not show in the graph"
            );
            thread::sleep(Duration::from_millis(20));
        }
        Ok(routing)
    }

    /// The sink's node name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Stream properties that target this sink: `PIPEWIRE_PROPS`'s value for the run's PipeWire clients, and the run's pulse server's `stream.properties`.
    pub(crate) fn stream_props(&self) -> String {
        stream_props(&self.name)
    }

    /// Starts a pipewire-pulse of the run's own in `dir` whose streams target this sink: the run's pulse clients (the WebView's pulsesink) reach it, never the session's pulse server.
    pub(crate) fn with_pulse(mut self, dir: &Path) -> Result<Self> {
        self.pulse = Some(PulseServer::start(dir, &self.name)?);
        Ok(self)
    }

    /// The pid of the run's pulse server, when [`Routing::with_pulse`] started one: its PipeWire clients carry it as `pipewire.sec.pid` (the server's own connection, SO_PEERCRED).
    pub(crate) fn pulse_pid(&self) -> Option<u32> {
        self.pulse.as_ref().map(|p| p.child.id())
    }

    /// The run's pulse server in libpulse's syntax (`unix:<socket>`), when [`Routing::with_pulse`] started one.
    pub(crate) fn pulse_server(&self) -> Option<std::ffi::OsString> {
        self.pulse.as_ref().map(|p| {
            let mut s = std::ffi::OsString::from("unix:");
            s.push(&p.socket);
            s
        })
    }
}

/// `{ target.object=<sink> node.dont-fallback=true node.dont-move=true }` in PipeWire's SPA-JSON.
/// dont-move: a default-metadata `target.object` (a user's move, e.g. pavucontrol) is not read, else it replaces the stream's own target. WirePlumber 0.5.13 refuses a named or serial target without it and links it with it.
/// dont-fallback: WirePlumber 0.5 refuses a missing target (`defined target not found`); WirePlumber 0.4 ignores it and links a missing target to the default sink (2026-11-29: k3, sifive, rvvm).
pub(crate) fn stream_props(sink: &str) -> String {
    format!("{{ target.object=\"{sink}\" node.dont-fallback=true node.dont-move=true }}")
}

/// A sink name no node has. Not a guard: WirePlumber 0.5 refuses it (aaudio -898 on k3), WirePlumber 0.4 links the stream to the default sink (sifive, rvvm).
/// Remote runs with no sink of their own still target it (atld_run.rs `OwnSink` on a remote site). Retire it: give those runs their own sink (`RunAudio`); do not extend it.
pub(crate) const NO_SINK: &str = "atl-no-sink";

impl Drop for Routing {
    fn drop(&mut self) {
        // the pulse server first: its streams end before their sink goes
        drop(self.pulse.take());
        // the holder's node goes with its client
        if let Some(mut holder) = self.holder.take()
            && !(holder.kill().is_ok() && holder.wait().is_ok())
        {
            report_cleanup(&format!("ending the holder of null sink {}", self.name));
        }
    }
}

/// How long pipewire-pulse may take to make its socket.
const PULSE_READY: Duration = Duration::from_secs(5);

/// A pipewire-pulse child of the run's own; killed when dropped. Its config home is the run's: a `pipewire-pulse.conf.d` fragment sets `stream.properties` to the sink's target, so every
/// pulse stream it creates targets the run's sink (and the user's own `~/.config/pipewire` is not read by it).
struct PulseServer {
    child: Child,
    socket: PathBuf,
}

impl PulseServer {
    fn start(dir: &Path, sink: &str) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let runtime = dir.join("runtime");
        let conf_d = dir.join("config/pipewire/pipewire-pulse.conf.d");
        fs::create_dir_all(&runtime)?;
        fs::create_dir_all(&conf_d)?;
        // libpulse refuses a runtime dir others can reach
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700))?;
        fs::write(
            conf_d.join("50-atl-target.conf"),
            format!("stream.properties = {}\n", stream_props(sink)),
        )?;
        let socket = runtime.join("native");
        let _ = fs::remove_file(&socket);
        let log_path = dir.join("pipewire-pulse.log");
        let log = fs::File::create(&log_path)?;
        let child = dying_with_parent(&Command::new("pipewire-pulse"), "KILL")
            .env("PULSE_RUNTIME_PATH", &runtime)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("starting pipewire-pulse")?;
        let mut server = PulseServer { child, socket };
        let deadline = Instant::now() + PULSE_READY;
        while !server.socket.exists() {
            if let Some(s) = server.child.try_wait()? {
                bail!(
                    "pipewire-pulse exited ({s}); its log: {}",
                    log_path.display()
                );
            }
            ensure!(
                Instant::now() < deadline,
                "pipewire-pulse made no socket within {PULSE_READY:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }
}

impl Drop for PulseServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `pw-record` of the null sink's monitor, stopped with SIGINT so the WAV header is finalised.
pub(crate) struct Recorder {
    child: Child,
}

impl Recorder {
    pub(crate) fn start(sink: &str, wav: &Path, rate: u32) -> Result<Self> {
        let log = wav.with_extension("log");
        let out = fs::File::create(&log).with_context(|| format!("creating {}", log.display()))?;
        let err = out.try_clone().context("duplicating the pw-record log")?;
        let child = dying_with_parent(&Command::new("pw-record"), "KILL")
            .args(["-P", "stream.capture.sink=true", "--target", sink])
            .args([
                "--rate",
                &rate.to_string(),
                "--channels",
                &CHANNELS.to_string(),
            ])
            .args(["--format", "f32"])
            .arg(wav)
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .context("starting pw-record")?;
        let mut recorder = Recorder { child };
        let lead_bytes = (RECORD_LEAD_SECONDS * f64::from(rate) * f64::from(CHANNELS) * 4.0) as u64;
        let ready = lead_bytes + WAV_HEADER_SLACK;
        let deadline = Instant::now() + READY_LIMIT;
        loop {
            if fs::metadata(wav).map(|m| m.len() >= ready).unwrap_or(false) {
                return Ok(recorder);
            }
            if let Some(status) = recorder.child.try_wait().context("polling pw-record")? {
                bail!(
                    "pw-record exited before recording ({status}); its log: {}",
                    log.display()
                );
            }
            ensure!(
                Instant::now() < deadline,
                "pw-record recorded nothing within {READY_LIMIT:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ends the recording. pw-record exits with status 1 on SIGINT (its normal exit for that signal), so the exit status is not checked: a truncated file fails the duration gate instead.
    pub(crate) fn stop(mut self) -> Result<()> {
        let status = Command::new("kill")
            .arg("-INT")
            .arg(self.child.id().to_string())
            .status()
            .context("signalling pw-record")?;
        ensure!(status.success(), "kill -INT pw-record failed");
        self.child.wait().context("waiting for pw-record")?;
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A PipeWire server of the gate's own, with no session manager, in `runtime` (also ui_module.rs's).
pub(crate) struct PrivateServer {
    child: Child,
}

impl PrivateServer {
    pub(crate) fn start(runtime: &Path, dir: &Path) -> Result<Self> {
        let log = fs::File::create(dir.join("server.log")).context("creating the server log")?;
        let child = dying_with_parent(&Command::new("pipewire"), "KILL")
            .env("PIPEWIRE_RUNTIME_DIR", runtime)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .context("starting pipewire (the private server)")?;
        let mut server = PrivateServer { child };
        let socket = runtime.join("pipewire-0");
        let deadline = Instant::now() + READY_LIMIT;
        while !socket.exists() {
            ensure!(
                Instant::now() < deadline,
                "the private server made no socket within {READY_LIMIT:?}"
            );
            if let Some(status) = server
                .child
                .try_wait()
                .context("polling the private server")?
            {
                bail!("the private server exited ({status})");
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(server)
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PrivateServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The properties of every node seen linked into a sink, keyed by node id.
pub(crate) type Streams =
    std::collections::BTreeMap<u64, serde_json::Map<String, serde_json::Value>>;

/// Samples `pw-dump` while a run plays: every node linked into the sink, with its properties as the server shows them (a stream may come and go, so one look at the end could miss it).
pub(crate) struct StreamWatch {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: thread::JoinHandle<Result<Streams, String>>,
}

/// How often [`StreamWatch`] samples: shorter than the shortest stream a gate plays (the WebView tone, about a second).
const WATCH_PERIOD: Duration = Duration::from_millis(200);

impl StreamWatch {
    pub(crate) fn start(sink: &str) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let sink = sink.to_owned();
        let thread = thread::spawn(move || {
            let mut seen = Streams::new();
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let out = Command::new("pw-dump")
                    .output()
                    .map_err(|e| format!("running pw-dump: {e}"))?;
                let dump: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)
                    .map_err(|e| format!("pw-dump: not a JSON array: {e}"))?;
                seen.extend(linked_into(&dump, &sink));
                thread::sleep(WATCH_PERIOD);
            }
            Ok(seen)
        });
        StreamWatch { stop, thread }
    }

    /// Every node seen linked into the sink.
    pub(crate) fn stop(self) -> Result<Streams, String> {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread
            .join()
            .unwrap_or_else(|_| Err("the pw-dump thread panicked".to_owned()))
    }
}

/// Nodes of `dump` with a link into the node named `sink`.
fn linked_into(dump: &[serde_json::Value], sink: &str) -> Streams {
    let props = |o: &serde_json::Value| {
        o.pointer("/info/props")
            .and_then(|p| p.as_object())
            .cloned()
    };
    let of_type = |t: &'static str| dump.iter().filter(move |o| o["type"] == t);
    let Some(sink_id) = of_type("PipeWire:Interface:Node")
        .find(|o| o.pointer("/info/props/node.name").and_then(|v| v.as_str()) == Some(sink))
        .and_then(|o| o["id"].as_u64())
    else {
        return Streams::new();
    };
    let sources: Vec<u64> = of_type("PipeWire:Interface:Link")
        .filter(|l| l.pointer("/info/input-node-id").and_then(|v| v.as_u64()) == Some(sink_id))
        .filter_map(|l| l.pointer("/info/output-node-id").and_then(|v| v.as_u64()))
        .collect();
    of_type("PipeWire:Interface:Node")
        .filter_map(|o| Some((o["id"].as_u64()?, o)))
        .filter(|(id, _)| sources.contains(id))
        .filter_map(|(id, o)| Some((id, props(o)?)))
        .collect()
}

/// One stream's identity keys as a log fragment.
pub(crate) fn describe(props: &serde_json::Map<String, serde_json::Value>) -> String {
    let key = |k: &str| {
        props
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("-")
            .to_owned()
    };
    format!(
        "node.name={} application.id={} application.name={} media.role={}",
        key("node.name"),
        key("application.id"),
        key("application.name"),
        key("media.role")
    )
}

/// Every stream seen carries `application.id` = `want`; with `role_free`, none carries a `media.role` (ATL's own stream sets none: the Linux convention, and WirePlumber 0.5.8 keys saved volume by role first).
pub(crate) fn identity_check(
    streams: &Streams,
    want: &str,
    role_free: bool,
) -> Result<String, String> {
    if streams.is_empty() {
        return Err("no stream was seen linked into the null sink".to_owned());
    }
    let lines: Vec<String> = streams.values().map(describe).collect();
    let wrong = streams.values().any(|p| {
        p.get("application.id").and_then(|v| v.as_str()) != Some(want)
            || (role_free && p.contains_key("media.role"))
    });
    let detail = format!(
        "{} stream(s): {}; want application.id={want}{}",
        lines.len(),
        lines.join(" | "),
        if role_free { ", no media.role" } else { "" }
    );
    if wrong { Err(detail) } else { Ok(detail) }
}

/// The PipeWire clients that are one run's: the `audio-route:` check attributes app streams by these only, so a concurrent run or gate (another atld, its contexts) never counts as this run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RunClients {
    /// The run's atld: its security contexts' instance ids are `<atld pid>.<n>` (atl-platform-host-linux pipewire_context.rs `Manager::create`), copied by PipeWire onto every client of the
    /// context and unchangeable by it -- so every app or system process of the run, whatever tier the contexts have.
    pub(crate) atld_pid: u32,
    /// The run's own pipewire-pulse ([`Routing::pulse_pid`]): the web process's streams come from its connection, whose `pipewire.sec.pid` is that server's pid.
    pub(crate) pulse_pid: Option<u32>,
}

impl RunClients {
    /// Whether a client with props `p` is the run's. pw-dump writes a prop value that parses as a number as a JSON number: instance id `4242.3` arrives as 4242.3, pid as an integer.
    fn owns(&self, p: &serde_json::Value) -> bool {
        let instance = &p["pipewire.sec.instance-id"];
        let atld = instance
            .as_str()
            .and_then(|s| s.split('.').next()?.parse::<u64>().ok())
            .or_else(|| instance.as_f64().map(|f| f.trunc() as u64));
        let in_context =
            p["pipewire.sec.engine"] == "atl" && atld == Some(u64::from(self.atld_pid));
        let pid = &p["pipewire.sec.pid"];
        let pid = pid
            .as_u64()
            .or_else(|| pid.as_str().and_then(|s| s.parse().ok()));
        in_context || (self.pulse_pid.is_some() && pid == self.pulse_pid.map(u64::from))
    }
}

/// One `pw-dump` sample judged for one run ([`sample_routes`]).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct SampleRoutes {
    /// An app stream of the run was linked into the run's own sink.
    pub(crate) into_run_sink: bool,
    /// Every other node an app stream of the run was linked into, `node.name (media.class)`.
    pub(crate) elsewhere: std::collections::BTreeSet<String>,
}

/// Where the run's app streams were linked in one `pw-dump` JSON array: app stream = a `Stream/Output/Audio` node whose client is one of `run`'s; `run_sink`: the run's own sink's node name,
/// None for an audible run (every link then counts as elsewhere).
pub(crate) fn sample_routes(
    text: &str,
    run: &RunClients,
    run_sink: Option<&str>,
) -> Result<SampleRoutes> {
    use serde_json::Value;
    let objects: Vec<Value> = serde_json::from_str(text)?;
    let props = |o: &Value| o["info"]["props"].clone();
    let of_type = |ty: &'static str| objects.iter().filter(move |o| o["type"] == ty);
    let clients: Vec<u64> = of_type("PipeWire:Interface:Client")
        .filter(|o| run.owns(&props(o)))
        .filter_map(|o| o["id"].as_u64())
        .collect();
    let nodes: std::collections::HashMap<u64, Value> = of_type("PipeWire:Interface:Node")
        .filter_map(|o| Some((o["id"].as_u64()?, props(o))))
        .collect();
    let is_app_stream = |p: &Value| {
        p["media.class"]
            .as_str()
            .is_some_and(|c| c.starts_with("Stream/Output/Audio"))
            && p["client.id"]
                .as_u64()
                .is_some_and(|c| clients.contains(&c))
    };
    let mut sample = SampleRoutes::default();
    for link in of_type("PipeWire:Interface:Link") {
        let info = &link["info"];
        let (Some(out), Some(input)) = (
            info["output-node-id"].as_u64(),
            info["input-node-id"].as_u64(),
        ) else {
            continue;
        };
        if !nodes.get(&out).is_some_and(is_app_stream) {
            continue;
        }
        let target = nodes.get(&input).cloned().unwrap_or(Value::Null);
        let name = target["node.name"].as_str().unwrap_or("?");
        if Some(name) == run_sink {
            sample.into_run_sink = true;
        } else {
            sample.elsewhere.insert(format!(
                "{name} ({})",
                target["media.class"].as_str().unwrap_or("?")
            ));
        }
    }
    Ok(sample)
}

/// Where a run's app streams played over the `pw-dump` samples taken during the run: the `audio-route:` check ([`sample_routes`] per sample).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StreamRoutes {
    pub(crate) samples: usize,
    /// Samples with an app stream linked into the run's own sink.
    pub(crate) into_run_sink: usize,
    /// Every other node an app stream was linked into, `node.name (media.class)`.
    pub(crate) elsewhere: std::collections::BTreeSet<String>,
    /// The first sample (0-based) that showed a link elsewhere.
    pub(crate) first_elsewhere: Option<usize>,
}

impl StreamRoutes {
    fn add(&mut self, s: SampleRoutes) {
        if !s.elsewhere.is_empty() {
            self.first_elsewhere.get_or_insert(self.samples);
        }
        self.into_run_sink += usize::from(s.into_run_sink);
        self.elsewhere.extend(s.elsewhere);
        self.samples += 1;
    }
}

/// [`StreamRoutes`] over `dumps` (each one `pw-dump`'s JSON array).
pub(crate) fn stream_routes(
    dumps: &[String],
    run: &RunClients,
    run_sink: Option<&str>,
) -> Result<StreamRoutes> {
    let mut routes = StreamRoutes::default();
    for (n, text) in dumps.iter().enumerate() {
        routes.add(
            sample_routes(text, run, run_sink).with_context(|| format!("pw-dump sample {n}"))?,
        );
    }
    Ok(routes)
}

/// Time between two `pw-dump` samples of a run's graph (local [`RouteSampler`], remote.rs's script): a stream that lives at least this long is seen.
pub(crate) const ROUTE_SAMPLE: Duration = Duration::from_secs(2);

/// `pw-dump` of this host's graph every [`ROUTE_SAMPLE`] on a thread of its own, from [`RouteSampler::start`] to [`RouteSampler::finish`], each sample judged as it is taken
/// ([`sample_routes`]): a local run's [`StreamRoutes`], and [`RouteSampler::leaked`] as soon as one sample shows an app stream linked elsewhere, so the run stops there (bounded exposure).
pub(crate) struct RouteSampler {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    leaked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: thread::JoinHandle<Result<StreamRoutes>>,
}

impl RouteSampler {
    pub(crate) fn start(run: RunClients, run_sink: Option<String>) -> Self {
        use std::sync::atomic::Ordering;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let leaked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (flag, leak) = (stop.clone(), leaked.clone());
        let thread = thread::spawn(move || {
            let mut routes = StreamRoutes::default();
            while !flag.load(Ordering::Relaxed) {
                if let Ok(out) = Command::new("pw-dump").stderr(Stdio::null()).output()
                    && out.status.success()
                {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let sample = sample_routes(&text, &run, run_sink.as_deref())
                        .with_context(|| format!("pw-dump sample {}", routes.samples))?;
                    if !sample.elsewhere.is_empty() {
                        leak.store(true, Ordering::Relaxed);
                    }
                    routes.add(sample);
                }
                // in short steps: finish returns within one of them
                let next = Instant::now() + ROUTE_SAMPLE;
                while !flag.load(Ordering::Relaxed) && Instant::now() < next {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            Ok(routes)
        });
        RouteSampler {
            stop,
            leaked,
            thread,
        }
    }

    /// Whether a sample so far showed an app stream of the run linked elsewhere: the run stops when it does.
    pub(crate) fn leaked(&self) -> bool {
        self.leaked.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Stops sampling; the routes of the samples taken.
    pub(crate) fn finish(self) -> Result<StreamRoutes> {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread
            .join()
            .map_err(|_| anyhow::anyhow!("the route sampler thread panicked"))?
    }
}

/// The `audio-route:` verdict: red when an app stream was linked anywhere but the run's own sink, or when no sample was taken (the route was not checked); an app that played nothing is
/// green but says so, since then nothing was measured. `stopped`: the run was ended at the first such sample ([`RouteSampler::leaked`]), said in the verdict.
pub(crate) fn route_verdict(
    r: &StreamRoutes,
    run_sink: Option<&str>,
    stopped: bool,
) -> Result<String, String> {
    let sink = run_sink.unwrap_or("none (audible run)");
    if r.samples == 0 {
        return Err(format!(
            "audio-route: no pw-dump sample: the route was not checked (run sink {sink})"
        ));
    }
    let head = format!(
        "audio-route: {} samples, app streams into the run's sink {sink} in {}",
        r.samples, r.into_run_sink
    );
    if !r.elsewhere.is_empty() {
        let names: Vec<&str> = r.elsewhere.iter().map(String::as_str).collect();
        let first = r.first_elsewhere.map_or(String::new(), |n| {
            format!(" (first in sample {}", n + 1)
                + if stopped {
                    "; the run was stopped there)"
                } else {
                    ")"
                }
        });
        return Err(format!(
            "{head}; linked elsewhere: {}{first}",
            names.join(", ")
        ));
    }
    if r.into_run_sink == 0 {
        return Ok(format!(
            "{head}; no app stream was seen (nothing played, nothing measured)"
        ));
    }
    Ok(format!("{head}; elsewhere none"))
}

/// Reports a failed cleanup step on stderr; the run's verdict is already decided by then.
fn report_cleanup(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "audio-pcm: cleanup failed: {text}");
}

/// The object id of the node named `name` in `pw-cli ls Node`: the last `id` line above its `node.name`.
fn node_id(name: &str) -> Result<Option<String>> {
    let out = Command::new("pw-cli")
        .args(["ls", "Node"])
        .output()
        .context("listing nodes")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let wanted = format!("node.name = \"{name}\"");
    let mut id = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("id ") {
            id = rest.split(',').next().map(str::to_owned);
        } else if trimmed == wanted {
            return Ok(id);
        }
    }
    Ok(None)
}

/// A recording: interleaved samples and their format.
pub(crate) struct Recording {
    pub(crate) rate: u32,
    pub(crate) channels: u16,
    pub(crate) samples: Vec<f32>,
}

impl Recording {
    pub(crate) fn channel(&self, channel: usize) -> Vec<f32> {
        self.samples
            .iter()
            .skip(channel)
            .step_by(usize::from(self.channels))
            .copied()
            .collect()
    }
}

/// Reads a RIFF/WAVE file of 32-bit IEEE float samples, as `pw-record --format f32` writes it.
pub(crate) fn read_wav(bytes: &[u8]) -> Result<Recording> {
    ensure!(
        bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "the recording is not a RIFF/WAVE file"
    );
    let mut format = None;
    let mut data = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]])
            as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        match id {
            b"fmt " if body.len() >= 16 => {
                let tag = u16::from_le_bytes([body[0], body[1]]);
                let channels = u16::from_le_bytes([body[2], body[3]]);
                let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                let bits = u16::from_le_bytes([body[14], body[15]]);
                format = Some((tag, channels, rate, bits));
            }
            b"data" => data = Some(body),
            _ => {}
        }
        at += 8 + size + (size & 1);
    }
    let (tag, channels, rate, bits) = format.context("the recording has no fmt chunk")?;
    ensure!(
        tag == 3 && bits == 32,
        "the recording is format {tag} at {bits} bits, want 32-bit float"
    );
    ensure!(channels > 0, "the recording has no channels");
    let body = data.context("the recording has no data chunk")?;
    let samples = body
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Ok(Recording {
        rate,
        channels,
        samples,
    })
}

/// First and last index whose magnitude reaches `threshold`; None for silence.
pub(crate) fn active_span(x: &[f32], threshold: f32) -> Option<(usize, usize)> {
    let first = x.iter().position(|v| v.abs() >= threshold)?;
    let last = x.iter().rposition(|v| v.abs() >= threshold)?;
    Some((first, last))
}

/// Frequency from rising zero crossings with linear interpolation: (crossings - 1) periods over their span, in Hz.
pub(crate) fn frequency_hz(x: &[f32], rate: f64) -> Option<f64> {
    let mut first = None;
    let mut last = 0.0;
    let mut count = 0usize;
    for (i, pair) in x.windows(2).enumerate() {
        let (a, b) = (f64::from(pair[0]), f64::from(pair[1]));
        if a < 0.0 && b >= 0.0 {
            let t = i as f64 + (-a) / (b - a);
            first.get_or_insert(t);
            last = t;
            count += 1;
        }
    }
    let first = first?;
    (count >= 2).then(|| (count - 1) as f64 * rate / (last - first))
}

pub(crate) fn rms(x: &[f32]) -> f64 {
    let sum: f64 = x.iter().map(|v| f64::from(*v).powi(2)).sum();
    (sum / x.len() as f64).sqrt()
}

/// Float PCM full scale. A sample beyond it, infinite or NaN is not audio: a mixer fed the wrong sample format writes such values, and a tone check must not pass them.
pub(crate) const FULL_SCALE: f32 = 1.0;

/// Samples that are NaN, infinite or beyond FULL_SCALE. Every tone check fails on one: its frequency and level readings are meaningless on garbage.
pub(crate) fn out_of_range(x: &[f32]) -> usize {
    x.iter()
        .filter(|s| s.is_nan() || s.abs() > FULL_SCALE)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The run of the fixtures below: atld 4242, its pulse server 77.
    const RUN: RunClients = RunClients {
        atld_pid: 4242,
        pulse_pid: Some(77),
    };

    /// A pw-dump sample, ids as the samples taken on WSL write them (instance id as a JSON number, sec.pid an integer): client 7 = a context of the run's atld (`4242.0`) with stream 30;
    /// client 8 = a plain client with stream 31 and stream 32 (the window's application.id of the run's package, which proves nothing: another run of that package carries it too);
    /// client 9 = a context of another atld (`5555.1`, sighting: a concurrent gate) with stream 33; client 12 = the run's pulse server's connection with stream 34; client 13 = a context of the
    /// run's atld written as a string (`4242.12`) with stream 35. The run's sink 10, a device sink 11, another run's sink 14; `links` = (output node, input node).
    fn dump(links: &[(u64, u64)]) -> String {
        let client = |id: u32, props: &str| {
            format!(
                r#"{{ "id": {id}, "type": "PipeWire:Interface:Client", "info": {{ "props": {{ {props} }} }} }}"#
            )
        };
        let stream = |id: u32, props: &str| {
            format!(
                r#"{{ "id": {id}, "type": "PipeWire:Interface:Node", "info": {{ "props": {{ "media.class": "Stream/Output/Audio", {props} }} }} }}"#
            )
        };
        let sink = |id: u32, name: &str| {
            format!(
                r#"{{ "id": {id}, "type": "PipeWire:Interface:Node", "info": {{ "props": {{ "media.class": "Audio/Sink", "node.name": "{name}" }} }} }}"#
            )
        };
        let mut objects = vec![
            client(
                7,
                r#""pipewire.sec.engine": "atl", "pipewire.sec.instance-id": 4242.0"#,
            ),
            client(
                8,
                r#""application.name": "player", "pipewire.sec.pid": 4242"#,
            ),
            client(
                9,
                r#""pipewire.sec.engine": "atl", "pipewire.sec.instance-id": 5555.1"#,
            ),
            client(12, r#""pipewire.sec.pid": 77"#),
            client(
                13,
                r#""pipewire.sec.engine": "atl", "pipewire.sec.instance-id": "4242.12""#,
            ),
            stream(30, r#""client.id": 7"#),
            stream(31, r#""client.id": 8"#),
            stream(32, r#""client.id": 8, "application.id": "atl.com.x""#),
            stream(33, r#""client.id": 9"#),
            stream(34, r#""client.id": 12"#),
            stream(35, r#""client.id": 13"#),
            sink(10, "atl-run"),
            sink(11, "alsa_output.speakers"),
            sink(14, "atl-other-run"),
        ];
        for (i, (o, n)) in links.iter().enumerate() {
            objects.push(format!(r#"{{ "id": {}, "type": "PipeWire:Interface:Link", "info": {{ "output-node-id": {o}, "input-node-id": {n} }} }}"#, 100 + i));
        }
        format!("[{}]", objects.join(","))
    }

    #[test]
    fn route_into_the_run_sink_is_green() {
        // the plain client's streams into the speakers are not the run's (the user's own audio, or another app of that package), nor is another atld's stream into its own sink
        let r = stream_routes(
            &[dump(&[(30, 10), (31, 11), (32, 11), (33, 14)]), dump(&[])],
            &RUN,
            Some("atl-run"),
        )
        .unwrap();
        assert_eq!((r.samples, r.into_run_sink, r.elsewhere.len()), (2, 1, 0));
        assert!(route_verdict(&r, Some("atl-run"), false).is_ok());
    }

    /// Sightings 1-3 of 2026-11-22: a concurrent gate's (another atld's) stream into the session's sink, or another run's stream into its sink, is not this run's.
    #[test]
    fn another_atlds_stream_is_not_the_runs() {
        let r = stream_routes(
            &[dump(&[(33, 11)]), dump(&[(33, 14)])],
            &RUN,
            Some("atl-run"),
        )
        .unwrap();
        assert_eq!((r.into_run_sink, r.elsewhere.len()), (0, 0));
    }

    #[test]
    fn route_into_a_device_sink_is_red() {
        // a context client of the run (number or string instance id), the run's pulse server's connection
        for stream in [30, 34, 35] {
            let r = stream_routes(&[dump(&[(stream, 11)])], &RUN, Some("atl-run")).unwrap();
            assert_eq!(
                r.elsewhere.iter().next().map(String::as_str),
                Some("alsa_output.speakers (Audio/Sink)"),
                "stream {stream}"
            );
            assert!(route_verdict(&r, Some("atl-run"), false).is_err());
        }
        // audible: no run sink, every link is elsewhere
        let r = stream_routes(&[dump(&[(30, 10)])], &RUN, None).unwrap();
        assert!(route_verdict(&r, None, false).is_err());
    }

    /// The verdict names the first sample that showed the leak (1-based: the third of three here) and, for a run stopped there, says so.
    #[test]
    fn leak_verdict_names_its_first_sample_and_the_stop() {
        let r = stream_routes(
            &[dump(&[(30, 10)]), dump(&[(30, 10)]), dump(&[(30, 11)])],
            &RUN,
            Some("atl-run"),
        )
        .unwrap();
        assert_eq!(r.first_elsewhere, Some(2));
        let stopped = route_verdict(&r, Some("atl-run"), true).unwrap_err();
        assert!(
            stopped.ends_with(
                "linked elsewhere: alsa_output.speakers (Audio/Sink) (first in sample 3; the run was stopped there)"
            ),
            "{stopped}"
        );
        let ran_on = route_verdict(&r, Some("atl-run"), false).unwrap_err();
        assert!(ran_on.ends_with("(first in sample 3)"), "{ran_on}");
    }

    #[test]
    fn no_sample_is_red_and_no_stream_says_so() {
        assert!(route_verdict(&StreamRoutes::default(), Some("atl-run"), false).is_err());
        let r = stream_routes(&[dump(&[])], &RUN, Some("atl-run")).unwrap();
        assert!(
            route_verdict(&r, Some("atl-run"), false)
                .unwrap()
                .contains("nothing measured")
        );
    }

    #[test]
    fn holder_script_makes_and_ends_a_non_lingering_sink() {
        let sh = holder_sh("atl-run-apk-1", "\"$D\"", 90);
        assert!(
            sh.contains("timeout -k 2 90 pw-cli 0<>\"$D\"/sink.fifo"),
            "{sh}"
        );
        assert!(
            sh.contains("node.name=atl-run-apk-1 media.class=Audio/Sink")
                && sh.contains("object.linger=false"),
            "{sh}"
        );
        assert!(holder_end_sh().contains("kill \"$SK\""));
    }

    /// A sine of `freq` Hz, `amp` peak, `frames` frames at `rate`: the generator the gate's expectations are checked against.
    fn tone(rate: f64, freq: f64, amp: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|k| (amp * (std::f64::consts::TAU * freq * k as f64 / rate).sin()) as f32)
            .collect()
    }

    #[test]
    fn frequency_of_a_known_tone() {
        let x = tone(48000.0, 1000.0, 0.25, 48000);
        let hz = frequency_hz(&x, 48000.0).expect("a second of tone crosses zero many times");
        assert!((hz - 1000.0).abs() < 0.01, "{hz}");
    }

    #[test]
    fn rms_of_a_sine_is_peak_over_root_two() {
        let amp = 0.25;
        let x = tone(48000.0, 1000.0, amp, 48000);
        let want = amp / std::f64::consts::SQRT_2;
        assert!((rms(&x) - want).abs() < 1e-4, "{} vs {want}", rms(&x));
    }

    #[test]
    fn out_of_range_counts_garbage_not_audio() {
        // full scale is ±1.0: beyond it, infinite or NaN is not audio, and each counts once
        let x = [
            1.0f32,
            -1.0,
            0.5,
            1.0e38,
            -1.000_001,
            f32::NAN,
            f32::INFINITY,
        ];
        assert_eq!(out_of_range(&x), 4);
    }

    #[test]
    fn silence_has_no_span_and_no_frequency() {
        let x = vec![0.0f32; 4800];
        assert_eq!(active_span(&x, 1e-4), None);
        assert_eq!(frequency_hz(&x, 48000.0), None);
    }

    #[test]
    fn wav_reader_takes_float_samples_back() {
        let samples = [0.5f32, -0.25, 0.125, 0.0];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(4 + 24 + 8 + 16u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&3u16.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&48000u32.to_le_bytes());
        bytes.extend_from_slice(&(48000u32 * 8).to_le_bytes());
        bytes.extend_from_slice(&8u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let wav = read_wav(&bytes).expect("a well-formed float WAV reads");
        assert_eq!((wav.rate, wav.channels), (48000, 2));
        assert_eq!(wav.samples, samples);
        assert_eq!(wav.channel(1), vec![-0.25, 0.0]);
    }
}
