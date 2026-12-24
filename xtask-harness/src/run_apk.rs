// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask run-apk <ROW|PATH>...`: a test APK row of test-apks.toml, or APK files given by path (the base, then its splits; unpinned), started by atld the way an app is (its launcher activity), in UI mode: the app's window is a GTK window of this desktop with --hold, else of the gate's headless compositor (nested_wayland.rs).
//! Staging is the window gate's runtime setup (Runtime::new, gralloc, the display) under run-apk's own key (`<out>/run-apk`, `run-apk-art`, `run-apk-fonts`): the APK copied into the run's work dir, the package file from the APK's real manifest (manifest::read).
//! Every run starts from a clean install (maintainer 2026-11-22): a fresh, empty data root `<run dir>/<name>` (xtask out_run.rs `fresh_root`, `cargo xtask out show --run`; name = the row, or `apk-<file stem>`), emptied at the run's start, the APK installed into it. Nothing is carried from an earlier run.
//! `--package NAME --reuse-data-root DIR` (or `--user-data`) starts a package already installed on that root (e.g. Play Store imported by `atl-launch google-apps import`): no APK is read or installed, atld `--launch NAME`; atld refuses a name the root does not hold. A fresh root is refused.
//! `--reuse-data-root DIR` is the explicit opt-in for a human relaunching on one root (and the app-data gate's launches): atld `--data-root DIR`, kept across launches, `--clear-data` = `pm clear` of the package. `--user-data` is the same on atld's default root (the user's own, `atl_platform_host::user_data_root`), for a human play session only. The line `run-apk: data root: fresh|reused <path>` names which, so no report can hide a reused root.
//! No probe; injected input only with `--pointer` (a scripted tap sequence the app runs from its first present). The verdict is about the last activity the app resumed (`services: activity resumed <class>`, sent after onResume returns). The run waits until the services
//! are settled (`services: activity settled`: no launch, start or lifecycle step unacknowledged), so a Splash that starts Main is judged on Main. Pass: that resume is the last one, a frame is
//! presented after it (`atl-composer: ui: present`), and no fault in the app log within the watch after it (window::fault_after). The run ends once all of that holds and the watch is over
//! (--hold: the hold); a run that ends before its watch is over fails.
//! A row with `cadence_fps` also requires the frames presented from the last resume (the `presented` counts of the composer's fps windows closed at or after it) to reach `liveness_floor` over the watch: half the cadence's frames, so a short watch gets a short floor. The resume boundary is approximate to one FPS window (1 s nominal, stretched to its closing event). A type-2 window add is reported on either verdict.
//! Sound: with --hold (the user's launch) the session's routing, as a desktop launch; headless, every stream plays into a null sink of the run's own (audio_pcm.rs Routing), never the session's sink.
//! `remote run-apk` is muted the same way unless `--audible`: the target makes the run's own null sink (audio_pcm.rs `holder_sh`). Both driven paths judge the route (`audio-route:`, audio_pcm.rs
//! `stream_routes` over `pw-dump` samples taken during the run): red when an app stream was linked into any node but the run's sink.
//! `--drive <script>`: once that wait is over, the script runs against the window (drive.rs for its grammar); a failed step fails the run, and the verdict covers the run up to the script's end.
//! `--scenario`: the row's tracked script (scenarios.rs) the same way, on a fresh data root of its own, with a `scenario:` verdict; `--controls` adds a run under each declared break that must fail at a checkpoint.
//! `remote run-apk` ([`remote`]): the same run on a target's desktop. The bundle goes there and is checked, atld runs there for `--hold`, and the logs come back when the run ends; the verdict is read from them, against the target's end record.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::atld_run::{
    MS_PER_S, Package, PackageFile, Run, Runtime, last_resumed, parse_stamp, run_display, settled,
};
use crate::audio_pcm::{RouteSampler, Routing, RunClients, route_verdict, stream_routes};
use crate::manifest::Manifest;
use atl_android_paths::DATA_APP;
use atl_services_types::compositor_registry::TiltKeys;
use atl_services_types::display_model::Declaration;
use atl_services_types::native_libs::{LIB_DIR_NAME, SupportedAbi};

use crate::nested_wayland::NestedCompositor;
use crate::wait::Miss;
use crate::{drive, manifest, observe, remote, scenarios, test_apks, verdict, window};
use xtask::timing;

/// The app process's log line for a presented frame (atl-composer ui_window.rs, debug level: UI mode enables it).
pub(crate) const PRESENT_LINE: &str = "atl-composer: ui: present";
/// What a remote run returns under its scratch dir besides the logs: atld's log, its exit code (`atld.rc`) and its end time (`end.ms`, the target's clock).
const END_FILES: [&str; 3] = ["atld.log", "atld.rc", "end.ms"];
/// The scratch files a remote run keeps in its numbered dir: the next run uses the same scratch, and what stayed only there would be overwritten or read as that run's.
/// The agent's log (stdout + stderr of `scenario-live` / `--interactive`: its proxy's tier line) is one of them; a driven run that drops it loses the proxy's tier.
fn kept_files() -> impl Iterator<Item = &'static str> {
    END_FILES
        .into_iter()
        .chain(remote::DISPLAY_LOGS)
        .chain([remote::AGENT_LOG])
}
/// How long past the target's limit the transfer may run (its tar and ssh) before it is stopped and the run fails.
pub(crate) const TRANSFER_MARGIN: Duration = Duration::from_secs(60);

#[derive(clap::Args, Clone)]
pub struct Args {
    /// A row of test-apks.toml (lowercase letters, digits, `-`): its pinned APK is downloaded and verified into `<workspace>/cache/test-apks` on first use.
    /// Any other argument is a file path (it holds `.`, `/` or `\`), relative to the current directory: that APK runs unpinned, no row checks it.
    /// Several paths: one package, installed together as a row's `files`: the first is the base APK, the others its splits (`base.apk split_config.arm64_v8a.apk ...`); no row among them.
    /// Omitted with --package: nothing is installed or read, the package already on the --reuse-data-root / --user-data root is started.
    #[arg(
        value_name = "ROW|PATH",
        required_unless_present = "package",
        conflicts_with = "package"
    )]
    targets: Vec<String>,
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, aapt2, d8 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Keeps the app up this many seconds after its resume, the window open for drags: no probe, no injected input. Without it the run ends once a frame is presented and the watch is over.
    #[arg(long, value_name = "SECONDS")]
    hold: Option<u64>,
    /// liblog tag filter of the app (ANDROID_LOG_TAGS).
    #[arg(long, default_value = "*:i")]
    log_tags: String,
    /// Print the whole app log.
    #[arg(long, short)]
    verbose: bool,
    /// Deliberate-failure check: apps run without the app seccomp filter (atl-broker seccomp.rs). Without the filter the app's queued-work looper dies with SecurityException.
    #[arg(long)]
    no_app_seccomp: bool,
    /// Deliberate-failure check: every device ABI maps to the host ISA (atld_run `with_broken_instruction_set`), so a foreign-ABI app gets the host ISA from the broker and its bridge runs identity.
    #[arg(long)]
    break_isa: bool,
    /// Deliberate-failure check of the render-path choice: atld `--break-render-path` probes each candidate without its nodes, so a host that offers one must fail `render path` (offered, not taken).
    #[arg(long)]
    break_render_path: bool,
    /// Deliberate-failure check of the Vulkan driver scoping: atld `--break-vk-driver-files` runs its loader check without VK_DRIVER_FILES, so a host with an ICD outside the run's set (another GPU's, lavapipe beside a GPU's) must fail the run at `gpu-vulkan:`, naming the devices the loader then sees or the ICD's fault.
    #[arg(long)]
    break_vk_driver_files: bool,
    /// Deliberate-failure check of FEATURE_WEBVIEW: the run's library dir lacks the web engine module (atld_run `without_webview_engine`) = a host without WebKit, so atld declares no
    /// FEATURE_WEBVIEW and the app gets AOSP's no-WebView device.
    #[arg(long)]
    break_webview_engine: bool,
    /// A pointer script the app injects into its window from its first present (atl-composer `input::parse_script`): `down:X,Y up:X,Y` in the content's physical pixels, `wait:MS` between steps,
    /// e.g. `wait:6000 down:792,28 up:792,28` taps (792, 28) 6 s after the first frame. The verdict is still about the last resumed activity, so wait for each tap's answer to settle.
    #[arg(long, value_name = "SCRIPT", conflicts_with = "drive")]
    pointer: Option<String>,
    /// A drive script run against the window on the headless compositor (`--help` for its grammar).
    #[arg(long, value_name = "FILE", conflicts_with = "hold", long_help = drive::GRAMMAR)]
    drive: Option<PathBuf>,
    /// An interactive session on the headless compositor (drive.rs `serve`): once run-apk's wait is over, the app takes one command at a time from `cargo xtask session DIR <command>`
    /// (its `--help`: the grammar and the coordinate unit) until `quit` or --session-limit; DIR (made if missing) holds the control socket and the shots. Prints `session: serving <DIR>/control.sock` when ready.
    #[arg(long, value_name = "DIR", requires = "session_limit", conflicts_with_all = ["drive", "hold", "pointer"])]
    interactive: Option<PathBuf>,
    /// With --interactive: the session ends this many seconds after it starts serving, if no `quit` came first.
    #[arg(long, value_name = "SECONDS", requires = "interactive")]
    session_limit: Option<u64>,
    /// Deliberate-failure check of --drive: every shot is blanked, so the first one must fail the run.
    #[arg(long, requires = "drive")]
    break_blank_capture: bool,
    /// Deliberate-failure check of --drive: the harness's window proxy drops every injected pointer, touch and key event (harness-side; no product path), so the script's first `expect-changed` after input must fail.
    #[arg(long, requires = "drive")]
    break_input: bool,
    /// Deliberate-failure check of `audio-route:` (headless runs): the app's streams target a second null sink of the run, not the judged one, so the first sample that shows a stream
    /// must stop the run and fail it. Nothing reaches a device sink.
    #[arg(long, conflicts_with = "hold")]
    break_route: bool,
    /// Runs the row's tracked scenario `xtask-harness/scenarios/<ROW>.drive` (scenarios.rs) on a fresh data root, as every run; shots stay in memory.
    /// Prints `scenario: ok|FAILED <row> host= cpu= guest= <k> judged, <s> skipped (<reasons>), <n> checkpoints fps= tier= <secs>s [FPS NOT JUDGED: ..] [unreachable: ..]` (scenarios.rs `Verdict::line`).
    #[arg(long, conflicts_with_all = ["drive", "hold", "pointer", "reuse_data_root", "user_data", "interactive", "package"])]
    scenario: bool,
    /// With --scenario: one more run under each of the scenario's `control` breaks, which must end FAILED at a checkpoint (`control:` line); one that passes, or fails elsewhere, turns the scenario red.
    #[arg(long, requires = "scenario")]
    controls: bool,
    /// With --scenario: the run's network, overriding the scenario's `network` header (offline = a namespace with loopback only, set up by the harness around atld).
    #[arg(long, value_enum, requires = "scenario")]
    network: Option<drive::Network>,
    /// With --scenario: writes the scenario's shots as PNGs into DIR (by their file names) instead of judging them in memory only.
    #[arg(long, value_name = "DIR", requires = "scenario")]
    keep_shots: Option<PathBuf>,
    /// atld `--declare-display WxH` (dp): the apps see a display of this size whatever the monitor (display_model.rs `Declaration`). Omitted: the monitor is the display.
    #[arg(long, value_name = "WxH", value_parser = Declaration::parse_arg)]
    declare_display: Option<Declaration>,
    /// atld `--tilt-keys`: held left / right (or a / d) tilt the device for accelerometer games, at atld's default angle, ramp and rate. `auto` (atld's default): only where the host has no accelerometer; `on`: always; `off`: exact AOSP sensors. The value is required.
    #[arg(long, value_name = "auto|on|off", default_value_t = TiltKeys::Auto)]
    tilt_keys: TiltKeys,
    /// atld `--landlock`: `required` (atld's default) or `when-available`, for a target whose kernel has no Landlock.
    #[arg(long, default_value = "required")]
    landlock: atl_broker::Landlock,
    /// atld `--mouse-touch`: the left mouse button (a drive's `tap` / `swipe`) reaches the app as one finger. atld's default, on; `false` is exact AOSP input.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    mouse_touch: bool,
    /// atld `--esc-back`: an Esc the app leaves unhandled falls back to Back. atld's default, on; `false` is AOSP's key map.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    esc_back: bool,
    /// atld `--exit-with-last-app`: the run ends once the app ended after its window was closed, or it finished its last activity or exited 0 (the verdict names which). atld's UI default,
    /// on; `false` keeps atld until the hold ends.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    exit_with_last_app: bool,
    /// The billing-unavailable desktop adaptation: the run places the responder package `com.android.vending` (repo `java/vending`), so a Play Billing client connects and reads
    /// BILLING_UNAVAILABLE instead of finding no service. On by default; `false` places no vending package = exact AOSP without Play.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    billing_unavailable: bool,
    /// atld `--skip-setup-wizard`: a vendor setup wizard is not the boot HOME, so AOSP's Provision marks the device set up. atld's default, on; `false` is AOSP's HOME resolution.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    skip_setup_wizard: bool,
    /// atld `--partial-multi-arch`: a multi-arch package installs with the libraries it has (an arm64 GApps set on an x86_64 host). atld's default, on; `false` is AOSP's -131 refusal at target SDK 35+.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    partial_multi_arch: bool,
    /// A variable in every app process's environment (repeat), atld `--app-env`: test-environment setup such as `LD_DEBUG=bindings` (the launcher-closure measurement; glibc's lines land in the app log). The product reads none of these.
    #[arg(long = "app-env", value_name = "KEY=VALUE")]
    app_env: Vec<String>,
    /// With --reuse-data-root: `pm clear` of the package before the launch: its data (user and device-protected user dirs, its external dirs) left by earlier launches is removed, so the app starts from empty data.
    /// Other packages' data, the installed code and the system state stay.
    #[arg(long, requires = "reuse_data_root")]
    clear_data: bool,
    /// The desktop-entry gate's atld: its environment (XDG_CONFIG_HOME for apps.toml) and whether the boot's sync is skipped (its break).
    #[arg(skip)]
    desktop_gate: (Vec<(String, String)>, bool),
    /// NOT a clean run: launches on the data root DIR (atld `--data-root`: `apps/<package>/`, `device/`) and keeps it across launches, for a human relaunching on one device state.
    /// Default: a fresh, empty root in this checkout's run dir, the APK installed into it (every test run). The run's line says `data root: reused` unless DIR is new or empty.
    #[arg(long, value_name = "DIR")]
    reuse_data_root: Option<PathBuf>,
    /// For a human play session on the main build: launches on the user's own data root (atld's default, `$XDG_DATA_HOME/atl`, else `~/.local/share/atl`), kept across launches as after a release install. Tests and agents do not use it.
    #[arg(long, conflicts_with_all = ["reuse_data_root", "clear_data"])]
    user_data: bool,
    /// Starts the package PACKAGE already installed on the --reuse-data-root / --user-data root (atld `--launch`, no APK): Play Store on a root `atl-launch google-apps import` filled is one.
    /// Needs one of those two roots (a fresh root has nothing installed); atld refuses a package the root does not hold ("not an installed package"). Not with ROW|PATH or --scenario.
    #[arg(long, value_name = "PACKAGE", conflicts_with = "scenario")]
    package: Option<String>,
}

/// `xtask remote run-apk` (remote.rs `Remote::RunApk`): the same run on a target's display. `--hold` or `--scenario` is required: `--hold` watches the window on the target's Wayland session,
/// or on the run's own headless labwc when the target has no session (`--view`); `--scenario` drives it on the session.
#[derive(clap::Args)]
pub struct RemoteArgs {
    /// A row of test-apks.toml, or APK file paths (the base first, then its splits), as for `run-apk`.
    #[arg(value_name = "ROW|PATH", required = true)]
    targets: Vec<String>,
    /// The target's arch, as for `remote test app`: the run's out dir is the build dir's (a cross host's under it) unless `--out`.
    #[command(flatten)]
    target_arch: crate::remote::TargetArch,
    /// ssh alias from WSL `~/.ssh/config` (its `Host` name), or `local:<absolute dir>` (a directory standing in for the target).
    #[arg(long)]
    pub(crate) host: String,
    /// Keeps the app up this many seconds after its resume, its window open on the target's display: the session's, or with no session the run's own headless labwc (`--view` shows it).
    #[arg(long, value_name = "SECONDS", required_unless_present_any = ["scenario", "interactive"])]
    hold: Option<u64>,
    /// Runs the row's tracked scenario (as `run-apk --scenario`) on the target's session display: the harness's hidden `scenario-live` runs beside atld there, proxies the window (an empty
    /// workspace where the compositor has them), drives it and judges pictures of the window content from the composer's capture, never the desktop. Muted as every remote run; fresh data root.
    /// Prints `scenario: ok|FAILED <row> host=<arch> cpu=remote(<alias>:<model>) ...`.
    #[arg(long, conflicts_with_all = ["hold", "pointer", "observe", "shot", "audible", "break_mix", "view"])]
    scenario: bool,
    /// With --scenario: one more run under each of the scenario's `control` breaks, which must end FAILED at a checkpoint (as `run-apk --controls`).
    #[arg(long, requires = "scenario")]
    controls: bool,
    /// With --scenario: the scenario's shots come back as PNGs into DIR; without it none is written on the target or here.
    #[arg(long, value_name = "DIR", requires = "scenario")]
    keep_shots: Option<PathBuf>,
    /// An interactive session on the target's session display (as `run-apk --interactive`): the hidden `scenario-live` serves commands there beside atld, reached through an ssh forward of
    /// `DIR/control.sock`; `cargo xtask session DIR <command>` drives it from here, shots come back into DIR (window content only, never the desktop). Muted, fresh data root. With --apply.
    #[arg(long, value_name = "DIR", requires = "session_limit", conflicts_with_all = ["hold", "scenario", "pointer", "observe", "shot", "audible", "break_mix", "view", "render_node"])]
    interactive: Option<PathBuf>,
    /// With --interactive: the session ends this many seconds after the app's launch at most (the target's atld limit is the run's limit plus this), if no `quit` came first.
    #[arg(long, value_name = "SECONDS", requires = "interactive")]
    session_limit: Option<u64>,
    /// atld `--declare-display WxH` (dp): the apps see a display of this size on the target's monitor's density. Omitted: the target's own monitor is the display, read by atld on the target's desktop.
    #[arg(long, value_name = "WxH", value_parser = Declaration::parse_arg)]
    declare_display: Option<Declaration>,
    /// atld `--tilt-keys`, as for `run-apk`.
    #[arg(long, value_name = "auto|on|off", default_value_t = TiltKeys::Auto)]
    tilt_keys: TiltKeys,
    /// atld `--landlock`, as for `run-apk`: `when-available` for a target whose kernel has no Landlock.
    #[arg(long, default_value = "required")]
    landlock: atl_broker::Landlock,
    /// atld `--app-env KEY=VALUE` (repeat), as for `run-apk`.
    #[arg(long = "app-env", value_name = "KEY=VALUE")]
    app_env: Vec<String>,
    /// atld `--mouse-touch`, as for `run-apk`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    mouse_touch: bool,
    /// atld `--esc-back`, as for `run-apk`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    esc_back: bool,
    /// atld `--exit-with-last-app`, as for `run-apk`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    exit_with_last_app: bool,
    /// The billing-unavailable responder, as for `run-apk`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    billing_unavailable: bool,
    /// atld `--skip-setup-wizard`, as for `run-apk`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    skip_setup_wizard: bool,
    /// atld `--partial-multi-arch`, as for `run-apk`.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    partial_multi_arch: bool,
    /// A pointer script atld injects from the app's first present (`run-apk --pointer`).
    #[arg(long, value_name = "SCRIPT")]
    pointer: Option<String>,
    /// A variable in atld's environment on the target, `KEY=VALUE`, repeatable: what the desktop sets for a launch, e.g. NVIDIA's offload `__NV_PRIME_RENDER_OFFLOAD=1` (the run is otherwise `env -i`).
    #[arg(long = "env", value_name = "KEY=VALUE", value_parser = parse_env)]
    env: Vec<(String, String)>,
    /// The native out dir holding the record, the bundle and the run (default: this checkout's build dir, see `cargo xtask out show`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Pushes the bundle, runs the check there, then the app. Without it: prints the plan.
    #[arg(long)]
    pub(crate) apply: bool,
    /// Deliberate break (`remote push`'s values): the bundle without the named file, which the check then names.
    #[arg(long = "break", value_enum)]
    brk: Option<remote::Break>,
    /// The run's sound plays into the target's desktop session (its default sink), for a human listening; the `audio-route:` check then goes red by design. Default: muted, every stream
    /// into a null sink the target makes for the run and removes with it. Never for an unattended run.
    #[arg(long)]
    audible: bool,
    /// Apps start with `--break-mix`: their mixer plays digital silence while the streams run. With `--audible` and a fixture APK, the red control of `audio-route:` that is safe for the target's
    /// speakers. Test only.
    #[arg(long)]
    break_mix: bool,
    /// Deliberate break of the Vulkan driver scoping, as `run-apk --break-vk-driver-files`: atld's loader check runs without VK_DRIVER_FILES, so a target with an ICD outside the run's set must fail the run at `gpu-vulkan:`.
    #[arg(long)]
    break_vk_driver_files: bool,
    /// Records the target's Hyprland session while the app holds: one record a second in `observe.jsonl` (its `atl.*` windows), and a verdict line. A target without exactly one Hyprland session is skipped, the reason logged.
    #[arg(long)]
    observe: bool,
    /// Shots of the app's window, ms after its first present, comma-separated (`5000,20000`): `grim -g` of the window's rect only, never the desktop. Implies `--observe`.
    #[arg(long, value_name = "MS", value_delimiter = ',')]
    shot: Vec<u64>,
    /// Serves the window's display over VNC for the run, its tunnel line printed; PORT (default 5900) is the local end. The server follows the target's display: the run's own headless labwc (no
    /// session) -> wayvnc on the target's loopback at PORT; labwc nested in an X11 session -> x0vncserver on that X display (the whole X desktop) on a 0600 unix socket in the ssh user's runtime dir,
    /// tunnelled to PORT. Where that server is not on the target's PATH: an Xvnc (with `-rfbunixpath`) the run starts, the window in a labwc nested in it (software rendering), on a 0600 unix socket likewise.
    /// Refused on a session's own Wayland display, and by name when none of them is there. Installs nothing.
    #[arg(long, value_name = "PORT", num_args = 0..=1, default_missing_value = "5900")]
    view: Option<u16>,
    /// The window on the run's own headless labwc whatever session the target has, as test runs get it: for a measurement, since a session's blanked or occluded output takes about one frame a second. Refused where the target has no labwc.
    #[arg(long, conflicts_with_all = ["scenario", "interactive"])]
    headless: bool,
    /// labwc's render node on the run's own headless labwc (`WLR_RENDER_DRM_DEVICE`): `/dev/dri/renderD<n>`, e.g. sifive's on-chip PowerVR `renderD128` (its GTX 1050 is `renderD129`). Refused where the window is on the session's or an X11 nest's labwc, which the run does not start.
    #[arg(long, value_name = "NODE", value_parser = remote::parse_render_node, conflicts_with = "scenario")]
    render_node: Option<Box<str>>,
}

/// The probed display can show the window, and is the run's own labwc when `--headless` asked for it.
fn check_display(headless: bool, display: remote::Display, why: &str) -> Result<()> {
    ensure!(
        display != remote::Display::Headless,
        "remote run-apk: the target has no display for the window: {why}"
    );
    ensure!(
        !headless || display == remote::Display::NestedHeadless,
        "remote run-apk --headless: the target has no labwc for the run's own display, only {why}"
    );
    Ok(())
}

/// A control's name and the run-apk flag it sets.
type Control = (&'static str, fn(&mut Args));

/// The breaks a scenario may declare as its `control` (scenarios.rs `lint`).
pub const CONTROLS: &[Control] = &[
    ("break-input", |a| a.break_input = true),
    ("break-isa", |a| a.break_isa = true),
    ("break-render-path", |a| a.break_render_path = true),
    ("break-vk-driver-files", |a| a.break_vk_driver_files = true),
    ("break-webview-engine", |a| a.break_webview_engine = true),
    ("no-app-seccomp", |a| a.no_app_seccomp = true),
];

/// The control names, comma-separated, for messages.
pub fn control_names() -> String {
    CONTROLS
        .iter()
        .map(|(n, _)| *n)
        .collect::<Vec<_>>()
        .join(", ")
}

impl Args {
    /// A `--drive` run of the APK file `apk`, for `xtask test drive`: its steps go to [`run_on`], not through `drive`.
    pub(crate) fn driven(
        apk: &Path,
        host: &str,
        out: Option<PathBuf>,
        java_out: Option<PathBuf>,
        break_blank_capture: bool,
        break_input: bool,
    ) -> Self {
        Self {
            targets: vec![apk.display().to_string()],
            host: host.to_owned(),
            out,
            java_out,
            hold: None,
            log_tags: "*:i".to_owned(),
            verbose: false,
            no_app_seccomp: false,
            break_isa: false,
            break_render_path: false,
            break_vk_driver_files: false,
            break_webview_engine: false,
            pointer: None,
            drive: None,
            interactive: None,
            session_limit: None,
            break_blank_capture,
            break_input,
            break_route: false,
            tilt_keys: TiltKeys::Off,
            landlock: atl_broker::Landlock::Required,
            mouse_touch: false,
            esc_back: false,
            exit_with_last_app: false,
            billing_unavailable: false,
            skip_setup_wizard: true,
            partial_multi_arch: true,
            app_env: Vec::new(),
            clear_data: false,
            desktop_gate: Default::default(),
            reuse_data_root: None,
            user_data: false,
            package: None,
            scenario: false,
            controls: false,
            network: None,
            keep_shots: None,
            declare_display: None,
        }
    }

    /// The run's ROW, or its base APK's PATH; empty under --package, which reads no APK (run() takes that form before any reader of it).
    fn row_or_path(&self) -> &str {
        self.targets.first().map_or("", String::as_str)
    }

    /// The same scenario run under control `name` (`CONTROLS`): the break's own flag set.
    fn under_control(&self, name: &str) -> Result<Self> {
        let Some((_, set)) = CONTROLS.iter().find(|(n, _)| *n == name) else {
            bail!("control {name:?} is none of {}", control_names());
        };
        let mut a = self.clone();
        set(&mut a);
        Ok(a)
    }

    /// The same run with `--clear-data` set to `clear` (the gates that launch an app twice and check its data).
    pub(crate) fn with_clear_data(mut self, clear: bool) -> Self {
        self.clear_data = clear;
        self
    }

    /// The desktop-entry gate's atld environment `env`; `skip_sync`: its break (`--no-desktop-sync`).
    pub(crate) fn with_desktop_gate(mut self, env: &[(String, String)], skip_sync: bool) -> Self {
        self.desktop_gate = (env.to_vec(), skip_sync);
        self
    }

    /// The same run on the reused data root `dir` (`--reuse-data-root`): a gate's own, never the user's.
    pub(crate) fn with_reused_data_root(mut self, dir: &Path) -> Self {
        self.reuse_data_root = Some(dir.to_path_buf());
        self
    }
}

/// The run's name for `target`, the fresh data root's and the remote row's: a row as it is (lowercase letters, digits, `-`), an APK path as `apk-<file stem>` with every byte outside `[a-z0-9._-]` mapped to `-`.
/// Always one path component: a user path is never joined onto a dir ([`remote_row_logs`]).
fn run_name(target: &str) -> String {
    if test_apks::names_row(target) {
        return target.to_owned();
    }
    let stem = Path::new(target)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem: String = stem
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '-',
        })
        .collect();
    format!("apk-{stem}")
}

/// The remote row of `target` under `out`: `out/<REMOTE_DIR>/<log_dir>/run-apk/<run_name>`, one dir per run of it ([`next_run_dir`]).
fn remote_row_logs(out: &Path, log_dir: &str, target: &str) -> PathBuf {
    out.join(remote::REMOTE_DIR)
        .join(log_dir)
        .join("run-apk")
        .join(run_name(target))
}

/// `--user-data`'s dir: atld's default data root, the rule an installed ATL keeps its data by (atl-data-root `resolve`, the user's data dir from the environment).
fn user_data_dir() -> Result<PathBuf> {
    atl_data_root::resolve(None).context("--user-data")
}

/// The data root of a run: a fresh one in the run dir (with the run dir's lock, held for the run), or the reused one of `--reuse-data-root DIR` / `--user-data`. Prints `run-apk: data root: fresh|reused <path>`.
fn data_root(root: &Path, args: &Args) -> Result<(PathBuf, Option<xtask::build_pool::DirLock>)> {
    let reused = if args.user_data {
        Some((user_data_dir()?, "--user-data"))
    } else {
        args.reuse_data_root
            .clone()
            .map(|d| (d, "--reuse-data-root"))
    };
    Ok(match reused {
        None => {
            let (dir, held) = xtask::out_run::fresh_root(root, &run_name(args.row_or_path()))?;
            println!(
                "run-apk: data root: fresh {} (empty, the APK is installed into it)",
                dir.display()
            );
            (dir, Some(held))
        }
        Some((d, flag)) => {
            let entries = match std::fs::read_dir(&d) {
                Ok(rd) => rd.count(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e).with_context(|| format!("reading {}", d.display())),
            };
            if entries == 0 {
                println!(
                    "run-apk: data root: fresh {} ({flag}, new or empty)",
                    d.display()
                );
            } else {
                println!(
                    "run-apk: data root: reused {} ({flag}: {entries} entries from earlier runs, NOT a clean install)",
                    d.display()
                );
            }
            (d, None)
        }
    })
}

/// The APK of a run: its row or path, none under `--package` (an installed package starts; nothing is read or installed).
fn sources(root: &Path, args: &Args) -> Result<(Option<test_apks::Row>, Vec<PackageFile>)> {
    match args.package {
        Some(_) => Ok((None, Vec::new())),
        None => source(root, &args.targets),
    }
}

/// The argument rules of `--package`: the root must be one that holds packages (`--reuse-data-root` or `--user-data`; a fresh root has nothing installed), and the name a package name.
fn check_package(args: &Args) -> Result<()> {
    let Some(package) = &args.package else {
        return Ok(());
    };
    ensure!(
        args.reuse_data_root.is_some() || args.user_data,
        "--package {package}: needs --reuse-data-root DIR (a root that holds it, e.g. one an install tree's `atl-launch google-apps import <file> --data-root DIR` filled) or --user-data: a fresh root has nothing installed"
    );
    ensure!(
        atl_android_paths::valid_package_name(package),
        "--package {package:?}: not a package name"
    );
    Ok(())
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.scenario {
        return scenario(root, args);
    }
    check_package(args)?;
    let (pin, files) = sources(root, args)?;
    if let Some(dir) = &args.interactive {
        session_dir(dir)?;
    }
    // a bad script fails before anything starts
    let steps = match &args.drive {
        Some(file) => {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?;
            let mut script = drive::parse(&text).with_context(|| file.display().to_string())?;
            if script.records() {
                script.ffmpeg = Some(crate::deps::binary(root, crate::record::FFMPEG_ROW)?);
            }
            Some(script)
        }
        None => None,
    };
    let (data_root, _held) = data_root(root, args)?;
    let (rt, foreign) = runtime(root, args, &files, Some(&data_root))?;
    // a run dir's data root: its tier's line + counter, a ram run's store reservation held until the run ends
    let _admitted = xtask::out_run::admit_run(root, &data_root)?;
    let rt = rt.for_user_launch();
    Ok(run_on(&rt, args, foreign.as_ref(), pin.as_ref(), files, steps)?.code())
}

/// Bytes of a Unix socket path, its NUL included: `sun_path` of `struct sockaddr_un` (unix(7)).
const SUN_PATH: usize = 108;

/// `--interactive`'s dir, absolute and made; refused when its control socket's path would not fit a socket address.
pub(crate) fn session_dir(dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    let control = dir.join(xtask::session::CONTROL);
    ensure!(
        control.as_os_str().len() < SUN_PATH,
        "--interactive: {} is too long for a socket path ({} bytes max): name a shorter dir",
        control.display(),
        SUN_PATH - 1
    );
    Ok(dir)
}

/// `--scenario` (`--controls`): the row's scenario, then one run under each control; the exit code is the `scenario:` verdict's.
fn scenario(root: &Path, args: &Args) -> Result<ExitCode> {
    ensure!(
        args.targets.len() == 1 && test_apks::names_row(args.row_or_path()),
        "--scenario takes a row of {}, not a path",
        test_apks::FILE
    );
    // a bad script fails before anything starts
    let script = scenarios::load(root, args.row_or_path())?;
    with_controls(args, &script, |args, control| {
        scenario_run(root, args, &script, control)
    })
}

/// The scenario's main run, then with `--controls` one run under each declared control (`run`); the exit code is the `scenario:` verdict's.
fn with_controls(
    args: &Args,
    script: &drive::Script,
    run: impl Fn(&Args, Option<&str>) -> Result<ScenarioVerdict>,
) -> Result<ExitCode> {
    let main = run(args, None)?;
    let mut red = Vec::new();
    if args.controls {
        for control in &script.controls {
            if !run(&args.under_control(control)?, Some(control))?.ok {
                red.push(control.as_str());
            }
        }
    }
    println!("{}", main.line);
    if !red.is_empty() {
        println!(
            "scenario: FAILED {} control {} did not fail at a checkpoint",
            args.row_or_path(),
            red.join(", ")
        );
    }
    Ok(if main.ok && red.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// One scenario run's verdict line and whether it passed.
struct ScenarioVerdict {
    line: String,
    ok: bool,
}

/// One run of `script` on a fresh data root; `control`: the break it runs under, printed as its `control:` line. Returns the main run's verdict, or for a control run whether it failed as required.
fn scenario_run(
    root: &Path,
    args: &Args,
    script: &drive::Script,
    control: Option<&str>,
) -> Result<ScenarioVerdict> {
    let started = Instant::now();
    let (pin, files) = source(root, &args.targets)?;
    let (data_root, _held) = data_root(root, args)?;
    let (rt, foreign) = runtime(root, args, &files, Some(&data_root))?;
    let _admitted = xtask::out_run::admit_run(root, &data_root)?;
    let guest = guest_abi(&rt, foreign.as_ref());
    let network = scenarios::network(args.network, script);
    println!("run-apk: network {}", network.name());
    let rt = rt.for_user_launch();
    let rt = match network {
        drive::Network::Offline => rt.offline(),
        drive::Network::Online => rt,
    };
    let ran = run_on(
        &rt,
        args,
        foreign.as_ref(),
        pin.as_ref(),
        files,
        Some(script.clone()),
    )?;
    let (passed, skipped, fps_judged, failure, at_checkpoint) = match &ran.drive {
        Some(o) => (
            o.passed,
            o.skipped.clone(),
            o.fps_judged,
            o.error.as_ref().map(|e| format!("{e:#}")),
            o.at_checkpoint,
        ),
        None => (
            0,
            Vec::new(),
            0,
            Some("the script never ran".to_owned()),
            false,
        ),
    };
    let failure = failure.or_else(|| (!ran.ok).then(|| "run-apk: FAILED (above)".to_owned()));
    let verdict = scenarios::Verdict {
        row: args.row_or_path(),
        host: &args.host,
        cpu: scenarios::native_cpu(),
        guest,
        network,
        passed,
        skipped,
        total: script.checkpoints(),
        // only a run that got through: a failure before the expect-fps step is no tier verdict
        fps_unjudged: failure.is_none() && script.expect_fps() > 0 && fps_judged == 0,
        fps: fps_mean(&ran.app),
        tier: buffer_tier(&ran.app).unwrap_or("none").to_owned(),
        secs: started.elapsed().as_secs(),
        unreachable: script.unreachable.iter().map(|(s, _)| s.as_str()).collect(),
        failure: failure.as_deref(),
    };
    Ok(judged(
        verdict.line(),
        failure.is_some(),
        at_checkpoint,
        control,
    ))
}

/// The guest ABI of the verdict: the app's foreign ABI, else the device's first.
fn guest_abi(rt: &Runtime, foreign: Option<&SupportedAbi>) -> String {
    match foreign {
        Some(a) => a.abi.clone(),
        None => rt
            .abis()
            .first()
            .map_or_else(|| "?".to_owned(), |a| a.abi.clone()),
    }
}

/// A scenario run's verdict `line`: the main run (`control` None) passes without a failure; a control run passes when it `failed` at a checkpoint (not at setup, input or the app's own end), and says so on its `control:` line.
fn judged(
    line: String,
    failed: bool,
    at_checkpoint: bool,
    control: Option<&str>,
) -> ScenarioVerdict {
    match control {
        None => ScenarioVerdict { ok: !failed, line },
        Some(c) => {
            let ok = failed && at_checkpoint;
            println!(
                "control: {} {c} ({})",
                if ok {
                    "red as required"
                } else {
                    "NOT red at a checkpoint"
                },
                line.trim_start_matches("scenario: ")
            );
            ScenarioVerdict { line, ok }
        }
    }
}

/// The mean of the composer's per-window fps (`window_fps`) over the run; None: no fps line with a rate.
fn fps_mean(app: &str) -> Option<f64> {
    let rates: Vec<f64> = app
        .lines()
        .filter(|l| l.contains(FPS_LINE))
        .filter_map(window_fps)
        .collect();
    (!rates.is_empty()).then(|| rates.iter().sum::<f64>() / rates.len() as f64)
}

/// What [`run_on`] got to: the run-apk verdict, the drive's outcome (a script run), the run's logs.
pub(crate) struct Ran {
    pub(crate) ok: bool,
    pub(crate) drive: Option<drive::Outcome>,
    /// The faults a gate hands the starvation judge when the run failed for one reason the rule weighs ([`excusable`]); None: the red stands.
    pub(crate) excusable: Option<Vec<Miss>>,
    pub(crate) app: String,
    pub(crate) services: String,
    pub(crate) atld: String,
}

/// [`judge`]'s red when the services log has no resume; [`excusable`] keys on it.
const NO_RESUME: &str = "no activity resumed";

/// What of a failed run the starvation judge may weigh (`starvation::red`), None when the red stands. `own`: the run's own verdict; `stopped`: the route check stopped the run; `atld_died`: atld
/// exited by itself (a death is never excused); `app`: the app log.
/// - The drive's Late when it alone failed: `own` passed, not stopped, the drive failed at a Late.
/// - No activity resumed and nothing else failed (not stopped, no drive ran, atld alive, no crash / abort / kill in `app`): no fault, so the judge rules on the product timer the services log names
///   (the start timeout, `starvation::TIMERS`) and judges a no-resume without one.
fn excusable(
    stopped: bool,
    own: &Result<String, String>,
    drive: Option<&drive::Outcome>,
    atld_died: bool,
    app: &str,
) -> Option<Vec<Miss>> {
    if stopped {
        return None;
    }
    match own {
        Ok(_) => Some(vec![drive.filter(|o| o.error.is_some())?.late.clone()?]),
        Err(e) if e.starts_with(NO_RESUME) && drive.is_none() && !atld_died => {
            // a binder wait in the log is a timer of its own (window::Fault::Unserved), not another failure
            let other = window::fault_after_timed(app, 0, u64::MAX / 2, 0, false)
                .is_some_and(|(_, timed)| !timed);
            (!other).then(Vec::new)
        }
        Err(_) => None,
    }
}

impl Ran {
    pub(crate) fn code(&self) -> ExitCode {
        if self.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

/// One run of `args` on the staged runtime `rt` ([`configure`]d for `foreign`) of the package `files` (`pin`: its row). A drive gate's runs all share `rt`: each run's wiring goes on a copy, so none carries over to the next.
pub(crate) fn run_on(
    rt: &Runtime,
    args: &Args,
    foreign: Option<&SupportedAbi>,
    pin: Option<&test_apks::Row>,
    files: Vec<PackageFile>,
    steps: Option<drive::Script>,
) -> Result<Ran> {
    let work = rt.out.join("run-apk");
    std::fs::create_dir_all(&work)?;
    // a script's or a session's: the window placed for pictures, its input through the proxy
    let driven_run = steps.is_some() || args.interactive.is_some();
    // without --hold nobody watches the window: it maps in the gate's own compositor, which outlives atld (declared before it)
    let (nested, proxy) = timing::phase("run: compositor", || -> Result<_> {
        let nested = match (args.hold, driven_run) {
            (Some(_), _) => None,
            (None, true) => Some(NestedCompositor::start_placed(&work.join("nested"))?),
            (None, false) => Some(NestedCompositor::start(&work.join("nested"))?),
        };
        let proxy = match (&nested, driven_run) {
            (Some(n), true) => {
                let p = window::start_proxy(&n.socket)?;
                p.inhibit_idle();
                Some(p)
            }
            _ => None,
        };
        if let (Some(p), true) = (&proxy, args.break_input) {
            p.drop_input();
        }
        Ok((nested, proxy))
    })?;
    // the display at the rate of the compositor the window maps on; on a copy, so the shared runtime keeps no run's wiring
    let rt = match (&nested, &proxy) {
        (Some(n), Some(p)) => rt
            .clone()
            .with_wayland(&p.listen)
            .with_monitor(n.display().to_arg()),
        (Some(n), None) => rt
            .clone()
            .with_wayland(&n.socket)
            .with_monitor(n.display().to_arg()),
        (None, _) => rt.clone().with_monitor(run_display().to_arg()),
    };
    let rt = match args.declare_display {
        Some(declared) => rt.with_declare_display(declared.to_arg()),
        None => rt,
    };
    // headless (no --hold): nobody listens either, so every stream the run makes plays into a null sink of its own, never the session's sink; --hold is the user's launch and keeps
    // the session's routing. Declared before atld: the sink outlives it.
    let audio = match &nested {
        Some(_) => Some(
            Routing::setup(&format!("atl-run-apk-{}", std::process::id()))?
                .with_pulse(&work.join("audio"))?,
        ),
        None => None,
    };
    // --break-route: a second null sink of the run, which the streams target instead of the judged one
    let decoy = match (&audio, args.break_route) {
        (Some(routing), true) => Some(Routing::setup(&format!("{}-elsewhere", routing.name()))?),
        _ => None,
    };
    let rt = match (&audio, &decoy) {
        (Some(routing), None) => {
            println!(
                "run-apk: audio into the run's own null sink {}",
                routing.name()
            );
            rt.with_audio_routing(routing)
        }
        (Some(routing), Some(decoy)) => {
            println!(
                "run-apk: --break-route: audio into {} while {} is judged",
                decoy.name(),
                routing.name()
            );
            rt.with_audio_routing(decoy)
        }
        (None, _) => rt,
    };
    // the APK's manifest names the package; `--package` names one installed on the root (no APK, nothing read or installed)
    let name = match &args.package {
        Some(name) => {
            println!("run-apk: {name}: installed on the data root, no APK");
            name.clone()
        }
        None => {
            timing::phase("run: package", || {
                package(&rt, &files, pin, args.row_or_path())
            })?
            .name
        }
    };
    // the name becomes the log and data paths below: refuse a name that is no package name before any is built
    ensure!(
        atl_android_paths::valid_package_name(&name),
        "run-apk: package {name:?} is no package name: nothing started"
    );
    if args.clear_data {
        let data_root = rt
            .data_root()
            .context("--clear-data: no persistent data root (run() sets one)")?;
        crate::atld_run::clear_package_data(data_root, &name)?;
        println!("run-apk: --clear-data: {name} starts from empty data");
    }
    let run = run_of(&work, files, &name, &args.log_tags);
    let app_log = run.log(&name);
    let services_log = run.log("services");
    let atld_log = run.atld_log();
    let log_dir = run.root.join("log");
    let read = atl_diag::logfiles::read;
    let hold_ms = args.hold.map(|s| s * MS_PER_S);
    let watch_ms = hold_ms.unwrap_or(window::WINDOW_MS);
    let cadence_fps = pin.and_then(|row| row.cadence_fps);
    // a pointer script runs from the first present: the run lasts at least its waits plus the watch, and faults count from the last resume to the run's end
    let script_ms = args.pointer.as_deref().map_or(0, script_wait_ms);
    let started = Instant::now();
    let mut atld = timing::phase("run: atld start", || rt.start_atld(&run))?;
    // the route of a muted run is checked, not assumed: each sample as it is taken, and a stream of this run linked anywhere but its sink ends the run (the boot loop or the drive script) at that sample
    let sampler = audio.as_ref().map(|routing| {
        let run = RunClients {
            atld_pid: atld.id(),
            pulse_pid: routing.pulse_pid(),
        };
        RouteSampler::start(run, Some(routing.name().to_owned()))
    });
    let route_stopped = std::cell::Cell::new(false);
    let leaked = || {
        let now = sampler.as_ref().is_some_and(RouteSampler::leaked);
        if now {
            route_stopped.set(true);
        }
        now
    };
    let booted = Instant::now();
    let mut resumed_at = None;
    let mut presented_at = None;
    let mut done_at = None;
    let mut ended = None;
    // atld's exit status when it ended on its own (not by this run's stop)
    let mut atld_end = None;
    let mut complete = false;
    let mut driven = None;
    loop {
        if leaked() {
            break;
        }
        let services = read(&services_log);
        if resumed_at.is_none() && last_resumed(&services).is_some() {
            resumed_at = Some(Instant::now());
        }
        if presented_at.is_none() && presented_after(&read(&app_log), 0) {
            presented_at = Some(Instant::now());
        }
        let scripted = started.elapsed() >= Duration::from_millis(script_ms + watch_ms);
        let done = scripted
            && last_resumed(&services).is_some_and(|r| {
                window::now_ms() >= r.ms + watch_ms
                    && settled(&services)
                    && (hold_ms.is_some() || presented_after(&read(&app_log), r.ms))
            });
        if done {
            complete = true;
            done_at = Some(Instant::now());
            if let (Some(proxy), Some(nested)) = (&proxy, &nested) {
                let target = drive::Target {
                    proxy,
                    pictures: drive::Pictures::Output(nested),
                    app_log: &app_log,
                    services_log: &services_log,
                    atld_log: &atld_log,
                    log_dir: &log_dir,
                    alive: &|| !run.app_ended() && !leaked(),
                    break_blank: args.break_blank_capture,
                    shots: match (&args.keep_shots, args.scenario) {
                        (Some(dir), _) => drive::Shots::Into(dir.clone()),
                        (None, true) => drive::Shots::Memory,
                        (None, false) => drive::Shots::AsNamed,
                    },
                };
                driven = match (&steps, &args.interactive) {
                    (Some(steps), _) => {
                        Some(timing::phase("run: script", || drive::run(steps, target)))
                    }
                    (None, Some(dir)) => {
                        let limit = Duration::from_secs(args.session_limit.unwrap_or(0));
                        let control = session_dir(dir)?.join(xtask::session::CONTROL);
                        Some(timing::phase("run: session", || {
                            drive::serve(&control, Instant::now() + limit, target)
                        }))
                    }
                    (None, None) => None,
                };
            }
            break;
        }
        if let Some(s) = atld.try_wait()? {
            println!("run-apk: atld ended on its own: {s}");
            atld_end = Some(s.to_string());
            ended = Some(s);
            break;
        }
        // the app's end is the run's end here, as when atld ended with it
        if run.app_ended() {
            println!("run-apk: the app ended: stopping atld");
            ended = Some(run.stop(&mut atld)?);
            break;
        }
        if started.elapsed() > window::LIMIT + Duration::from_secs(args.hold.unwrap_or(0)) {
            break;
        }
        std::thread::sleep(window::POLL);
    }
    // boot: start_atld's return to the app's resume, then to its first present; watch: the first present to the script's start, or to the loop's end
    let loop_end = Instant::now();
    let resumed = resumed_at.unwrap_or(presented_at.unwrap_or(loop_end));
    timing::add(
        "run: boot to activity resumed",
        resumed.saturating_duration_since(booted),
    );
    if let Some(from) = resumed_at {
        timing::add(
            "run: resumed to first present",
            presented_at
                .unwrap_or(loop_end)
                .saturating_duration_since(from),
        );
    }
    if let Some(from) = presented_at {
        timing::add(
            "run: watch",
            done_at.unwrap_or(loop_end).saturating_duration_since(from),
        );
    }
    if ended.is_none() {
        timing::phase("run: stop", || -> Result<()> {
            run.stop(&mut atld)?;
            Ok(())
        })?;
    }
    let stopped = route_stopped.get();
    let route = sampler.map(|s| {
        let sink = audio.as_ref().map(Routing::name);
        s.finish()
            .map_err(|e| format!("audio-route: {e:#}"))
            .and_then(|r| route_verdict(&r, sink, stopped))
    });
    let app = read(&app_log);
    let services = read(&services_log);
    if args.verbose {
        println!("---- app log\n{app}");
    }
    // every attach is a sample of the start timer's need (starvation.rs `Need::Learned`)
    crate::starvation::record_attaches(&services, &read(&run.atld_log()));
    let ending = Ending {
        complete,
        atld_exited: ended.is_some(),
        end_ms: window::now_ms(),
        app_end: app_end(&services, &read(&run.atld_log())),
    };
    let scripted = args.pointer.is_some() || driven_run;
    // printed on its own too, as the remote run's: an earlier failure (a drive's, a scenario's) must not hide where the sound went
    if let Some(r) = &route {
        println!("run-apk: {}", r.as_ref().unwrap_or_else(|e| e));
    }
    let leak = route.as_ref().and_then(|r| r.as_ref().err().cloned());
    let outcome = check_delivery(foreign, &name, &app)
        .and_then(|()| judge_ending(&services, &app, &ending, watch_ms, scripted, cadence_fps))
        .and_then(|ok| {
            render_path_check(&read(&run.atld_log()), &app).map(|p| format!("{ok}; {p}"))
        })
        .and_then(|ok| match route {
            Some(r) => r.map(|line| format!("{ok}; {line}")),
            None => Ok(ok),
        });
    // a run the route check stopped: its leak first, it is why the app or the script did not finish. Else the drive's failure first: it says what the script could not do, the verdict
    // only what the app did
    let excusable = excusable(stopped, &outcome, driven.as_ref(), atld_end.is_some(), &app);
    let outcome = match (&driven, driven_run) {
        _ if stopped => Err(leak.unwrap_or_else(|| "audio-route: the run was stopped".into())),
        (Some(drive::Outcome { error: Some(e), .. }), _) => Err(format!("drive: {e:#}")),
        (None, true) => outcome.and(Err("the script never ran".to_owned())),
        _ => outcome,
    };
    let ok = outcome.is_ok();
    finish(
        outcome,
        &app,
        &services,
        &run.atld_log(),
        atld_end.as_deref(),
        &log_dir,
        cadence_fps,
    );
    Ok(Ran {
        ok,
        drive: driven,
        excusable,
        app,
        services,
        atld: read(&run.atld_log()),
    })
}

/// `xtask remote run-apk` (see [`RemoteArgs`]): the run on a target's desktop. Dry run by default: prints the bundle and the plan. `--apply` records the run, pushes the bundle, runs the target's check, then runs atld there with its limit at `window::LIMIT` + the hold (+ a pointer script's waits). The logs come back when the run ends, and the verdict is `run-apk`'s, on the target's clock.
pub fn remote(root: &Path, a: &RemoteArgs) -> Result<ExitCode> {
    if a.scenario {
        return remote_scenario(root, a);
    }
    if let (Some(dir), Some(limit)) = (&a.interactive, a.session_limit) {
        return remote_session(root, a, dir, Duration::from_secs(limit));
    }
    let hold = a.hold.context("--hold, --scenario or --interactive")?;
    let mut shots = a.shot.clone();
    shots.sort_unstable();
    shots.dedup();
    ensure!(
        shots.iter().all(|&ms| ms > 0 && ms <= hold * MS_PER_S),
        "--shot: each time is ms after the app's first present and within the hold ({hold} s), got {:?}",
        a.shot
    );
    let observe_on = a.observe || !shots.is_empty();
    ensure!(
        a.view.is_none_or(|p| p >= 1024),
        "--view {}: a port of 1024 or more (wayvnc runs unprivileged)",
        a.view.unwrap_or_default()
    );
    let (pin, files) = source(root, &a.targets)?;
    let args = a.run_args(root)?;
    // no `--monitor`: atld reads the target's own monitor, as on the product's host (host_display); this host's monitor is not the target's
    let (rt, foreign) = runtime(root, &args, &files, None)?;
    // the run's APK is bundled: its copy under the out dir, as the record and the bundle take only the out, java and tree roots
    let files = bundled(&rt.out.join("run-apk").join("package"), files)?;
    let rt = match a.declare_display {
        Some(declared) => rt.with_declare_display(declared.to_arg()),
        None => rt,
    }
    .with_desktop_env(&a.env)
    // a real launch on the target's desktop, as the local run-apk: its fontconfig and its session's pulse server (resolved there, remote.rs session_env_script)
    .for_user_launch();
    let work = rt.out.join("run-apk");
    std::fs::create_dir_all(&work)?;
    let m = package(&rt, &files, pin.as_ref(), a.target())?;
    let run = run_of(&work, files, &m.name, &args.log_tags);
    // atld_run `fresh_data_root`: beside the target's copy of the run root, removed with it at the start
    println!(
        "run-apk: data root: fresh {} on the target (empty, the APK is installed into it)",
        crate::atld_run::fresh_data_root(&run.root).display()
    );
    // the record first: the bundle is what the run reads (remote.rs `Target::of`)
    rt.record_inputs(&run)?;
    let target = remote::Target::of(root, &rt.out, "run-apk", &a.host, a.brk)?;
    let row_logs = remote_row_logs(&rt.out, &target.log_dir(), a.target());
    let script = Duration::from_millis(a.pointer.as_deref().map_or(0, script_wait_ms));
    let limit = window::LIMIT + Duration::from_secs(hold) + script;
    if !a.apply {
        println!("{}", target.summary());
        println!(
            "dry run: pushes the bundle to {}, checks {} ELF files there, then runs {} with atld's limit at {} s (--hold {hold} s after the resume); logs to {}; --apply runs it",
            target.target(),
            target.elf_count(),
            m.name,
            limit.as_secs(),
            row_logs.join("<n>").display()
        );
        if observe_on {
            println!(
                "observe: on, shots at {shots:?} ms after the app's first present; --apply records it"
            );
        } else {
            println!("observe: off (--observe or --shot turns it on)");
        }
        if let Some(port) = a.view {
            println!(
                "view: on, port {port}: --apply serves the run's own headless labwc (wayvnc), else the window in a labwc nested in an Xvnc the run starts (unix socket), else on an X11 session the whole X desktop (x0vncserver, unix socket, last resort); it prints the tunnel line"
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let (pushed, problems) = target.deliver("run-apk")?;
    if !problems.is_empty() {
        println!("{}", verdict::gate("remote run-apk", &problems));
        return Ok(ExitCode::FAILURE);
    }
    // a dir of its own: an earlier run's logs and shots stay, and a run that ends before its logs return reads none of them
    let logs = next_run_dir(&row_logs)?;
    for name in kept_files() {
        let _ = std::fs::remove_file(run.scratch.join(name));
    }
    let _ = std::fs::remove_dir_all(run.scratch.join(remote::PW_SAMPLES));
    // the window needs a display: the session's, the run's own headless labwc, or labwc nested in its X11 session (remote.rs Display)
    let (display, why) = if a.headless {
        remote::probe_test_display(&a.host)?
    } else {
        remote::probe_display(&a.host)?
    };
    check_display(a.headless, display, &why)?;
    println!("remote run-apk: display: {why}");
    // the viewing ladder (remote.rs View): wayvnc on the run's headless labwc, else a run-owned Xvnc, else x0vncserver on the X session; the chosen server's display replaces the probed one
    let view = a
        .view
        .map(|port| target.check_view(display, port))
        .transpose()?;
    let probed = display;
    let display = view.as_ref().map_or(display, remote::View::display);
    if display != probed {
        let what = match display {
            remote::Display::NestedHeadless => {
                "the run's own headless labwc (--view tier 1: wayvnc is on the target)"
            }
            _ => {
                "the run's own Xvnc with a labwc nested in it (--view tier 2: no wayvnc on the target)"
            }
        };
        println!("remote run-apk: display: {what}, instead of the probed display ({why})");
    }
    if let Some(node) = &a.render_node {
        ensure!(
            display == remote::Display::NestedHeadless,
            "remote run-apk --render-node {node}: labwc renders on the node only on the run's own headless labwc; this run's display is {display:?} ({why})"
        );
        println!("remote run-apk: labwc renders on {node} (WLR_RENDER_DRM_DEVICE)");
    }
    if let Some(v) = &view {
        for line in v.lines("run-apk", &a.host) {
            println!("{line}");
        }
    }
    // muted unless a human asked to hear it: the target's own null sink for the run, named by this run
    let audio = remote::RunAudio {
        sink: (!a.audible).then(|| format!("atl-run-apk-{}", std::process::id())),
    };
    let rt = match &audio.sink {
        Some(sink) => rt.with_remote_audio_sink(sink),
        None => rt,
    };
    let rt = if a.break_mix {
        rt.with_broken_mix()
    } else {
        rt
    };
    println!(
        "remote run-apk: audio {}",
        audio.sink.as_deref().map_or_else(
            || "audible: the target session's routing (--audible)".to_owned(),
            |s| format!("muted: the run's own null sink {s}")
        )
    );
    let rt = rt.with_site(
        target
            .run_site(&pushed, limit, logs.join("transcript.log"), display)?
            .with_audio(audio.clone())
            .with_view(view)
            .with_render_node(a.render_node.clone()),
    );
    // before the transfer: the run's root is cleared on the target then, so a present line the watch reads is this run's
    let mut watch = if observe_on {
        let plan = observe::Plan {
            base: target.base(),
            root: remote::rel_out(&rt.out, &run.root)?,
            app_log: remote::rel_out(&rt.out, &run.log(&m.name))?,
            shots_ms: shots.clone(),
        };
        Some(observe::Watch::start(
            |script: &str, bound: Duration| target.run_bounded(script, bound),
            plan,
            &logs,
        )?)
    } else {
        None
    };
    let mut atld = rt.start_atld(&run)?;
    let waited = wait_transfer(&mut atld, limit + TRANSFER_MARGIN, || {
        if let Some(w) = watch.as_mut() {
            w.poll();
        }
    });
    if let Some(w) = watch {
        w.finish();
    }
    let transfer = match waited? {
        Some(status) => match rt.check_end(status, &run) {
            // the display could not serve the run: undecided (main), its logs kept
            Err(e) if e.is::<remote::HostLimit>() => {
                copy_logs(&run, &logs)?;
                return Err(e);
            }
            ended => ended.map_err(|e| format!("{e:#}")),
        },
        None => Err(format!(
            "the transfer to {} did not end within {} s and was stopped",
            target.label(),
            (limit + TRANSFER_MARGIN).as_secs()
        )),
    };
    let watch_ms = hold * MS_PER_S;
    let cadence_fps = pin.as_ref().and_then(|row| row.cadence_fps);
    let app_log = run.log(&m.name);
    let services_log = run.log("services");
    let read = atl_diag::logfiles::read;
    let app = read(&app_log);
    let services = read(&services_log);
    let outcome = transfer.and_then(|()| {
        let (rc, end_ms) = end_record(&run.scratch)?;
        let ending = Ending {
            complete: watch_complete(&services, watch_ms, end_ms),
            atld_exited: !stopped_at_limit(rc),
            end_ms,
            app_end: app_end(&services, &read(&run.scratch.join("atld.log"))),
        };
        check_delivery(foreign.as_ref(), &m.name, &app)?;
        judge_ending(
            &services,
            &app,
            &ending,
            watch_ms,
            a.pointer.is_some(),
            cadence_fps,
        )
    });
    let outcome = outcome.and_then(|ok| {
        display_node_check(&read(&run.scratch.join("atld.log"))).map(|gpu| format!("{ok}; {gpu}"))
    });
    // printed on its own too: an earlier failure must not hide where the sound went
    let route = remote_route(&run.scratch.join(remote::PW_SAMPLES), audio.sink.as_deref());
    println!("remote run-apk: {}", route.as_ref().unwrap_or_else(|e| e));
    let outcome = outcome.and_then(|ok| route.map(|r| format!("{ok}; {r}")));
    copy_logs(&run, &logs)?;
    println!(
        "remote run-apk: transcript {}",
        logs.join("transcript.log").display()
    );
    Ok(finish(
        outcome,
        &app,
        &services,
        &logs.join("atld.log"),
        end_record(&run.scratch)
            .ok()
            .filter(|(rc, _)| !stopped_at_limit(*rc))
            .map(|(rc, _)| format!("exit status: {rc}"))
            .as_deref(),
        &logs,
        cadence_fps,
    ))
}

/// Makes and returns `row/<n>`, n = 1 + the highest numbered dir there (1 in a new row): one dir per remote run of a row, so a rerun keeps the earlier run's logs and shots.
fn next_run_dir(row: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(row).with_context(|| format!("creating {}", row.display()))?;
    let last = std::fs::read_dir(row)
        .with_context(|| format!("reading {}", row.display()))?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    let dir = row.join((last + 1).to_string());
    // create_dir, not _all: an existing dir is an error, never reused
    std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// `audio-route:` over the remote run's `pw-dump` samples (`<n>.json` in `dir`, in sample order) and its atld pid ([`remote::PW_ATLD_PID`]). Judged after the run: a remote run is not
/// stopped at a leak (its samples come back with its logs).
fn remote_route(dir: &Path, sink: Option<&str>) -> Result<String, String> {
    let mut files: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| {
                let p = e.ok()?.path();
                Some((p.file_stem()?.to_str()?.parse().ok()?, p))
            })
            .collect()
        })
        .unwrap_or_default();
    files.sort();
    // a sample cut short by the run's end is no JSON: skipped, the others judge
    let dumps: Vec<String> = files
        .iter()
        .filter_map(|(_, p)| std::fs::read_to_string(p).ok())
        .filter(|t| serde_json::from_str::<serde_json::Value>(t).is_ok())
        .collect();
    // the run's streams are its atld's contexts' (no pulse server of the run's own runs there)
    let pid_file = dir.join(remote::PW_ATLD_PID);
    let atld_pid = std::fs::read_to_string(&pid_file)
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .ok_or_else(|| {
            format!(
                "audio-route: no atld pid in {}: the run's streams cannot be told from others, the route was not checked",
                pid_file.display()
            )
        })?;
    let run = RunClients {
        atld_pid,
        pulse_pid: None,
    };
    stream_routes(&dumps, &run, sink)
        .map_err(|e| format!("audio-route: {e:#}"))
        .and_then(|r| route_verdict(&r, sink, false))
}

impl RemoteArgs {
    /// The run's ROW, or its base APK's PATH (clap requires one).
    fn target(&self) -> &str {
        &self.targets[0]
    }

    /// The run's `run-apk` arguments: the target's arch as `--host`, the remote run's toggles, `--hold` or `--scenario`.
    fn run_args(&self, root: &Path) -> Result<Args> {
        Ok(Args {
            targets: self.targets.clone(),
            host: self.target_arch.resolve(root)?,
            out: self.out.clone(),
            java_out: None,
            hold: self.hold,
            log_tags: "*:i".to_owned(),
            verbose: false,
            no_app_seccomp: false,
            break_isa: false,
            break_render_path: false,
            break_vk_driver_files: self.break_vk_driver_files,
            break_webview_engine: false,
            pointer: self.pointer.clone(),
            drive: None,
            interactive: self.interactive.clone(),
            session_limit: self.session_limit,
            break_blank_capture: false,
            break_input: false,
            break_route: false,
            tilt_keys: self.tilt_keys,
            landlock: self.landlock,
            mouse_touch: self.mouse_touch,
            esc_back: self.esc_back,
            exit_with_last_app: self.exit_with_last_app,
            billing_unavailable: self.billing_unavailable,
            skip_setup_wizard: self.skip_setup_wizard,
            partial_multi_arch: self.partial_multi_arch,
            app_env: self.app_env.clone(),
            clear_data: false,
            desktop_gate: Default::default(),
            reuse_data_root: None,
            user_data: false,
            package: None,
            scenario: self.scenario,
            controls: self.controls,
            network: None,
            keep_shots: self.keep_shots.clone(),
            // the remote runtime takes the declaration itself (`with_declare_display`)
            declare_display: None,
        })
    }
}

/// The scenario agent's record (`live.json` in the run's scratch, remote.rs `LIVE_JSON`), judged on the build host with the returned logs.
#[derive(serde::Serialize, serde::Deserialize)]
struct ScenarioRecord {
    /// run-apk's wait held (resumed, settled, presented, the watch over), so the script ran.
    waited: bool,
    /// atld, or the app, ended before the agent stopped the run (run_on's `ended`).
    ended: bool,
    passed: usize,
    /// drive.rs `Outcome::skipped` and `fps_judged`.
    skipped: Vec<String>,
    fps_judged: usize,
    error: Option<String>,
    at_checkpoint: bool,
}

/// `remote run-apk <row> --scenario` (`--controls`): [`with_controls`] over [`remote_scenario_run`]. Dry run without `--apply`.
fn remote_scenario(root: &Path, a: &RemoteArgs) -> Result<ExitCode> {
    ensure!(
        a.targets.len() == 1 && test_apks::names_row(a.target()),
        "--scenario takes a row of {}, not a path",
        test_apks::FILE
    );
    let script = scenarios::load(root, a.target())?;
    // a record step encodes on the run's host after its span, unbounded: no limit covers it on a target ([`drive::Script::bound`])
    ensure!(
        !script.records(),
        "remote run-apk --scenario: {}'s scenario records; record steps run locally only",
        a.target()
    );
    let args = a.run_args(root)?;
    if !a.apply {
        println!(
            "dry run: pushes {}'s bundle to {}, then runs its scenario there ({} checkpoints, atld's limit {} s){}; --apply runs it",
            a.target(),
            a.host,
            script.checkpoints(),
            (window::LIMIT + script.bound()).as_secs(),
            if a.controls {
                format!(", then under each control: {}", script.controls.join(", "))
            } else {
                String::new()
            }
        );
        return Ok(ExitCode::SUCCESS);
    }
    with_controls(&args, &script, |args, control| {
        remote_scenario_run(root, a, args, RemoteDrive::Script(&script), control)
    })
}

/// `remote run-apk --interactive DIR`: one session on the target ([`RemoteDrive::Session`]); the exit code is the run-apk verdict's.
fn remote_session(root: &Path, a: &RemoteArgs, dir: &Path, limit: Duration) -> Result<ExitCode> {
    let dir = session_dir(dir)?;
    let args = a.run_args(root)?;
    if !a.apply {
        println!(
            "dry run: pushes {}'s bundle to {}, then serves an interactive session there for at most {} s through {}; --apply runs it",
            a.target(),
            a.host,
            limit.as_secs(),
            dir.join(xtask::session::CONTROL).display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let ran = remote_scenario_run(
        root,
        a,
        &args,
        RemoteDrive::Session { dir: &dir, limit },
        None,
    )?;
    Ok(if ran.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// What a remote driven run's agent does on the target.
#[derive(Clone, Copy)]
enum RemoteDrive<'a> {
    /// A tracked scenario (`--scenario`).
    Script(&'a drive::Script),
    /// `--interactive`: commands from `dir`'s control socket (an ssh forward to the agent's), for at most `limit` once it serves.
    Session { dir: &'a Path, limit: Duration },
}

/// One driven run on the target: the bundle pushed and checked, the agent `scenario-live` and atld started there by the run script (remote.rs `Plan::script`; the workspace switch on Hyprland),
/// the logs, the agent's record and cpuinfo returned; judged here as [`scenario_run`] judges a local one. A session's verdict is the run-apk line alone (`line` empty).
fn remote_scenario_run(
    root: &Path,
    a: &RemoteArgs,
    args: &Args,
    job: RemoteDrive<'_>,
    control: Option<&str>,
) -> Result<ScenarioVerdict> {
    use crate::remote::{AGENT_LOG, AGENT_RC, AGENT_SHOTS, Agent, LIVE_JSON};
    let started = Instant::now();
    let (pin, files) = source(root, &args.targets)?;
    let cadence_fps = pin.as_ref().and_then(|row| row.cadence_fps);
    let (rt, foreign) = runtime(root, args, &files, None)?;
    ensure!(
        xtask::native::cross_host_of(root, &rt.out)?.is_none(),
        "remote run-apk --scenario: {} is a cross host's out dir; its agent is this build machine's harness binary, so the target needs xtask-harness built for its arch (not built yet)",
        rt.out.display()
    );
    let guest = guest_abi(&rt, foreign.as_ref());
    // the scenario's network as a local run takes it (atld_run `offline`: the run script's atld under unshare on the target); a session's as a local run-apk's
    let network = match job {
        RemoteDrive::Script(script) => scenarios::network(None, script),
        RemoteDrive::Session { .. } => drive::Network::Online,
    };
    println!("run-apk: network {}", network.name());
    let files = bundled(&rt.out.join("run-apk").join("package"), files)?;
    let work = rt.out.join("run-apk");
    std::fs::create_dir_all(&work)?;
    let rt = match a.declare_display {
        Some(declared) => rt.with_declare_display(declared.to_arg()),
        None => rt,
    }
    .with_desktop_env(&a.env)
    .for_user_launch()
    .with_agent_binary();
    let rt = match network {
        drive::Network::Offline => rt.offline(),
        drive::Network::Online => rt,
    };
    let m = package(&rt, &files, pin.as_ref(), args.row_or_path())?;
    let run = run_of(&work, files, &m.name, &args.log_tags);
    println!(
        "run-apk: data root: fresh {} on the target (empty, the APK is installed into it)",
        crate::atld_run::fresh_data_root(&run.root).display()
    );
    // the record first: the bundle is what the run reads (remote.rs `Target::of`)
    rt.record_inputs(&run)?;
    let target = remote::Target::of(root, &rt.out, "run-apk", &a.host, a.brk)?;
    let row_logs = remote_row_logs(&rt.out, &target.log_dir(), args.row_or_path());
    std::fs::create_dir_all(&run.scratch)?;
    let mut agent_args: Vec<String> = vec![
        "scenario-live".to_owned(),
        "--root".to_owned(),
        run.root.display().to_string(),
        "--scratch".to_owned(),
        run.scratch.display().to_string(),
        "--package".to_owned(),
        m.name.clone(),
    ];
    let mut agent_files = Vec::new();
    // the target's limit: atld's, from its start; a session's adds a step's slack past its end, so the agent ends it before atld's timeout does
    let (limit, session) = match job {
        RemoteDrive::Script(script) => {
            // the scenario file rides in the run script (remote.rs `Agent::files`): the checkout is not bundled
            let script_file = run.scratch.join("scenario.drive");
            std::fs::copy(scenarios::path(root, args.row_or_path()), &script_file)
                .with_context(|| format!("copying the scenario to {}", script_file.display()))?;
            agent_args.extend(["--script".to_owned(), script_file.display().to_string()]);
            agent_files.push(script_file);
            (window::LIMIT + script.bound(), None)
        }
        RemoteDrive::Session { dir, limit } => {
            // the agent's socket in the target user's runtime dir: short, and gone with the session; reached from here through `dir`'s
            let sock = format!(
                "/run/user/{}/atl-session-{}.sock",
                remote::target_uid(&a.host)?,
                std::process::id()
            );
            agent_args.extend([
                "--control".to_owned(),
                sock.clone(),
                "--session-limit".to_owned(),
                limit.as_secs().to_string(),
            ]);
            (window::LIMIT + limit + drive::STEP_SLACK, Some((dir, sock)))
        }
    };
    if args.break_input {
        agent_args.push("--break-input".to_owned());
    }
    if args.keep_shots.is_some() {
        agent_args.push("--keep-shots".to_owned());
    }
    let (pushed, problems) = target.deliver("run-apk")?;
    ensure!(
        problems.is_empty(),
        "{}",
        verdict::gate("remote run-apk", &problems)
    );
    let logs = next_run_dir(&row_logs)?;
    for name in kept_files().chain([LIVE_JSON, AGENT_RC]) {
        let _ = std::fs::remove_file(run.scratch.join(name));
    }
    for dir in [remote::PW_SAMPLES, AGENT_SHOTS] {
        let _ = std::fs::remove_dir_all(run.scratch.join(dir));
    }
    // the agent proxies the session's socket, as the window gate's (window.rs `remote`)
    let (display, why) = remote::probe_display(&a.host)?;
    ensure!(
        display == remote::Display::Session,
        "remote run-apk --scenario|--interactive: the agent drives only a session display; the target has {why}"
    );
    println!("remote run-apk: display: {why}");
    // muted, as every unattended remote run: the target's own null sink for the run
    let sink = format!("atl-run-apk-{}", std::process::id());
    let audio = remote::RunAudio {
        sink: Some(sink.clone()),
    };
    let rt = rt.with_remote_audio_sink(&sink);
    println!("remote run-apk: audio muted: the run's own null sink {sink}");
    let agent = Agent {
        program: rt.harness_exe()?,
        args: agent_args,
        window: Vec::new(),
        files: agent_files,
        proxy: true,
    };
    let transcript = logs.join("transcript.log");
    let rt = rt.with_site(
        target
            .run_site(&pushed, limit, transcript.clone(), display)?
            .with_audio(audio)
            .with_agent(agent),
    );
    let mut child = rt.start_atld(&run)?;
    // a session: its socket here reaches the agent's there; `info` polled until the agent serves, then the ready line
    let here = session
        .as_ref()
        .map(|(dir, _)| dir.join(xtask::session::CONTROL));
    let forward = match (&session, &here) {
        (Some((_, sock)), Some(here)) => remote::forward_socket(&a.host, here, sock)?,
        _ => None,
    };
    let mut ready = here.is_none();
    // one try a second: each try through ssh is a forwarded connection
    let mut asked = Instant::now();
    let bound = limit + remote::AGENT_MARGIN + TRANSFER_MARGIN;
    let waited = wait_transfer(&mut child, bound, || {
        if let (false, Some(here)) = (ready, &here)
            && asked.elapsed() >= Duration::from_secs(1)
        {
            asked = Instant::now();
            if let Ok(info) = xtask::session::ask(here, "info") {
                ready = true;
                println!("session: serving {} ({info})", here.display());
            }
        }
    });
    if let Some(mut f) = forward {
        let _ = f.kill();
        let _ = f.wait();
    }
    if let Some(here) = &here {
        let _ = std::fs::remove_file(here);
    }
    let transfer = match waited? {
        Some(status) => match rt.check_end(status, &run) {
            // the display could not serve the run: undecided, its logs kept (as `remote`)
            Err(e) if e.is::<remote::HostLimit>() => {
                copy_logs(&run, &logs)?;
                return Err(e);
            }
            ended => ended.map_err(|e| format!("{e:#}")),
        },
        None => Err(format!(
            "the transfer to {} did not end within {} s and was stopped",
            target.label(),
            bound.as_secs()
        )),
    };
    let text = std::fs::read_to_string(&transcript).unwrap_or_default();
    for line in text.lines().filter(|l| l.starts_with("workspace: ")) {
        println!("remote run-apk: {line}");
    }
    println!("remote run-apk: transcript {}", transcript.display());
    let read = atl_diag::logfiles::read;
    let read_trim = |name: &str| {
        std::fs::read_to_string(run.scratch.join(name))
            .map(|t| t.trim().to_owned())
            .unwrap_or_default()
    };
    // the agent's own lines (each step, its diffs and fps), as a local run prints them
    for line in read_trim(AGENT_LOG).lines().filter(|l| {
        ["drive: ", "scenario-live: ", "session: "]
            .iter()
            .any(|p| l.starts_with(p))
    }) {
        println!("{line}");
    }
    let app = read(&run.log(&m.name));
    let services = read(&run.log("services"));
    let atld_log = read(&run.atld_log());
    let record = transfer.and_then(|()| {
        let rc = read_trim(AGENT_RC);
        if rc != "0" {
            println!(
                "---- agent log\n{}",
                window::tail(&read_trim(AGENT_LOG), window::TAIL)
            );
            return Err(format!(
                "the scenario agent on the target exited {}",
                if rc.is_empty() {
                    "without a record"
                } else {
                    &rc
                }
            ));
        }
        serde_json::from_str::<ScenarioRecord>(&read_trim(LIVE_JSON))
            .map_err(|e| format!("{LIVE_JSON}: {e}"))
    });
    let outcome = record.as_ref().map_err(Clone::clone).and_then(|rec| {
        let (_, end_ms) = end_record(&run.scratch)?;
        let ending = Ending {
            complete: rec.waited,
            atld_exited: rec.ended,
            end_ms,
            app_end: app_end(&services, &atld_log),
        };
        check_delivery(foreign.as_ref(), &m.name, &app)?;
        judge_ending(
            &services,
            &app,
            &ending,
            window::WINDOW_MS,
            true,
            cadence_fps,
        )
    });
    let outcome =
        outcome.and_then(|ok| display_node_check(&atld_log).map(|gpu| format!("{ok}; {gpu}")));
    // printed on its own too: an earlier failure must not hide where the sound went
    let route = remote_route(&run.scratch.join(remote::PW_SAMPLES), Some(&sink));
    println!("remote run-apk: {}", route.as_ref().unwrap_or_else(|e| e));
    let outcome = outcome.and_then(|ok| route.map(|r| format!("{ok}; {r}")));
    // the drive's failure first, as run_on: it says what the script could not do
    let (passed, skipped, fps_judged, at_checkpoint) = match &record {
        Ok(rec) => (
            rec.passed,
            rec.skipped.clone(),
            rec.fps_judged,
            rec.at_checkpoint,
        ),
        Err(_) => (0, Vec::new(), 0, false),
    };
    let outcome = match &record {
        Ok(ScenarioRecord { error: Some(e), .. }) => Err(format!("drive: {e}")),
        Ok(ScenarioRecord { waited: false, .. }) => {
            outcome.and(Err("the script never ran".to_owned()))
        }
        _ => outcome,
    };
    copy_logs(&run, &logs)?;
    let shots = run.scratch.join(AGENT_SHOTS);
    if let (Some(dir), true) = (&args.keep_shots, shots.is_dir()) {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
        for entry in std::fs::read_dir(&shots)? {
            let p = entry?.path();
            let name = p.file_name().context("a shot without a file name")?;
            std::fs::rename(&p, dir.join(name))
                .with_context(|| format!("moving {}", p.display()))?;
        }
        println!("remote run-apk: shots kept in {}", dir.display());
    }
    let _ = std::fs::remove_dir_all(&shots);
    let failure = outcome.as_ref().err().cloned();
    let atld_end = end_record(&run.scratch)
        .ok()
        .filter(|(rc, _)| !stopped_at_limit(*rc))
        .map(|(rc, _)| format!("exit status: {rc}"));
    finish(
        outcome,
        &app,
        &services,
        &logs.join("atld.log"),
        atld_end.as_deref(),
        &logs,
        cadence_fps,
    );
    let RemoteDrive::Script(script) = job else {
        // a session: the run-apk line above is its verdict
        return Ok(ScenarioVerdict {
            line: String::new(),
            ok: failure.is_none(),
        });
    };
    let verdict = scenarios::Verdict {
        row: args.row_or_path(),
        host: &args.host,
        cpu: scenarios::remote_cpu(
            &target.label(),
            &std::fs::read_to_string(run.scratch.join(remote::CPU_INFO)).unwrap_or_default(),
        ),
        guest,
        network,
        passed,
        skipped,
        total: script.checkpoints(),
        // only a run that got through: a failure before the expect-fps step is no tier verdict (as `scenario_run`)
        fps_unjudged: failure.is_none() && script.expect_fps() > 0 && fps_judged == 0,
        fps: fps_mean(&app),
        tier: buffer_tier(&app).unwrap_or("none").to_owned(),
        secs: started.elapsed().as_secs(),
        unreachable: script.unreachable.iter().map(|(s, _)| s.as_str()).collect(),
        failure: failure.as_deref(),
    };
    Ok(judged(
        verdict.line(),
        failure.is_some(),
        at_checkpoint,
        control,
    ))
}

/// Hidden `scenario-live`: a remote scenario's drive on the target (see [`scenario_agent`]). Paths are the bundle's (the run script relocates them).
#[derive(clap::Args)]
pub struct ScenarioAgentArgs {
    /// atld's runtime root: its logs and control socket.
    #[arg(long)]
    root: PathBuf,
    /// The run's scratch: atld's log and pid, this agent's record.
    #[arg(long)]
    scratch: PathBuf,
    /// The app's package: its log and the capture's window.
    #[arg(long)]
    package: String,
    /// The scenario file (drive.rs grammar).
    #[arg(long, required_unless_present = "control", conflicts_with = "control")]
    script: Option<PathBuf>,
    /// Instead of a script: an interactive session (drive.rs `serve`) on this socket, the build host's `remote run-apk --interactive` forwarding its own to it.
    #[arg(long, requires = "session_limit")]
    control: Option<PathBuf>,
    /// With --control: the session ends this many seconds after it starts serving, if no `quit` came first.
    #[arg(long, requires = "control")]
    session_limit: Option<u64>,
    /// Control `break-input`: the proxy drops every injected event.
    #[arg(long)]
    break_input: bool,
    /// Writes the shots as PNGs into the scratch's `shots/` (remote.rs `AGENT_SHOTS`), which the run returns.
    #[arg(long)]
    keep_shots: bool,
    /// The target compositor's Wayland socket the proxy connects to.
    #[arg(long)]
    upstream: PathBuf,
    /// The proxy's socket: atld's `WAYLAND_DISPLAY`.
    #[arg(long)]
    listen: PathBuf,
}

/// The agent, before atld: the proxy, whose socket starts atld (the run's sink is the run script's, remote.rs `RunAudio`). Then run_on's wait (resumed, settled, presented, the watch), the script
/// against the window (pictures from the composer: the window content, never the desktop), atld stopped, the record written.
pub fn scenario_agent(a: &ScenarioAgentArgs) -> Result<ExitCode> {
    let script = match &a.script {
        Some(file) => {
            let text = std::fs::read_to_string(file).with_context(|| file.display().to_string())?;
            Some(drive::parse(&text).with_context(|| file.display().to_string())?)
        }
        None => None,
    };
    let run = Run {
        root: a.root.clone(),
        scratch: a.scratch.clone(),
        launch: None,
        packages: vec![],
        shell: None,
        log_tags: String::new(),
    };
    let shots = a.scratch.join(remote::AGENT_SHOTS);
    let _ = std::fs::remove_dir_all(&shots);
    if a.keep_shots {
        std::fs::create_dir_all(&shots).with_context(|| shots.display().to_string())?;
    }
    let proxy = crate::wayland_proxy::Proxy::start(&a.upstream, &a.listen)?;
    proxy.inhibit_idle();
    if a.break_input {
        proxy.drop_input();
    }
    let pid = window::agent_atld_pid(&run)?;
    println!("scenario-live: atld pid {pid}");
    let app_log = run.log(&a.package);
    let services_log = run.log("services");
    let atld_log = run.atld_log();
    let read = atl_diag::logfiles::read;
    let started = Instant::now();
    let mut waited = false;
    let mut ended = false;
    loop {
        let services = read(&services_log);
        // run_on's `done` for a scenario (no hold, no pointer script)
        if last_resumed(&services).is_some_and(|r| {
            window::now_ms() >= r.ms + window::WINDOW_MS
                && settled(&services)
                && presented_after(&read(&app_log), r.ms)
        }) {
            waited = true;
            break;
        }
        if !window::pid_alive(pid) || run.app_ended() {
            ended = true;
            break;
        }
        if started.elapsed() > window::LIMIT {
            break;
        }
        std::thread::sleep(window::POLL);
    }
    let picture = a.scratch.join("picture.rgba");
    let log_dir = run.root.join("log");
    let alive = || !run.app_ended();
    let outcome = waited.then(|| {
        let target = drive::Target {
            proxy: &proxy,
            pictures: drive::Pictures::Composer {
                root: &run.root,
                package: &a.package,
                file: &picture,
            },
            app_log: &app_log,
            services_log: &services_log,
            atld_log: &atld_log,
            log_dir: &log_dir,
            alive: &alive,
            break_blank: false,
            shots: if a.keep_shots {
                drive::Shots::Into(shots.clone())
            } else {
                drive::Shots::Memory
            },
        };
        match (&script, &a.control) {
            (Some(script), _) => timing::phase("run: script", || drive::run(script, target)),
            (None, Some(control)) => {
                let limit = Duration::from_secs(a.session_limit.unwrap_or(0));
                timing::phase("run: session", || {
                    drive::serve(control, Instant::now() + limit, target)
                })
            }
            (None, None) => unreachable!("clap requires --script or --control"),
        }
    });
    // as run_on: an end during the script is the harness's stop, not atld's own end
    window::agent_stop_atld(pid, &run)?;
    let record = ScenarioRecord {
        waited,
        ended,
        passed: outcome.as_ref().map_or(0, |o| o.passed),
        skipped: outcome
            .as_ref()
            .map_or_else(Vec::new, |o| o.skipped.clone()),
        fps_judged: outcome.as_ref().map_or(0, |o| o.fps_judged),
        error: outcome
            .as_ref()
            .and_then(|o| o.error.as_ref().map(|e| format!("{e:#}"))),
        at_checkpoint: outcome.as_ref().is_some_and(|o| o.at_checkpoint),
    };
    let path = a.scratch.join(remote::LIVE_JSON);
    std::fs::write(&path, serde_json::to_vec(&record)?)
        .with_context(|| format!("writing {}", path.display()))?;
    println!("scenario-live: wrote {}", path.display());
    Ok(ExitCode::SUCCESS)
}

/// Index into `supported` of the ABI AOSP's `NativeLibraryHelper.findSupportedAbi` picks: the lowest index any `lib/<abi>/<file>.so` entry matches. The harness's own reading of the zip, needed before the
/// run to stage a guest; the install itself runs AOSP's.
fn find_supported_abi<'a>(
    entries: impl IntoIterator<Item = &'a str>,
    supported: &[SupportedAbi],
) -> Option<usize> {
    entries
        .into_iter()
        .filter_map(|e| library_entry(e).map(|(abi, _)| abi))
        .filter_map(|abi| supported.iter().position(|s| s.abi == abi))
        .min()
}

/// `(abi, file)` of an APK entry `lib/<abi>/<file>.so` with one path component in `file`.
fn library_entry(entry: &str) -> Option<(&str, &str)> {
    let rest = entry.strip_prefix(LIB_DIR_NAME)?.strip_prefix('/')?;
    let (abi, file) = rest.split_once('/')?;
    (!abi.is_empty() && !file.contains('/') && file.ends_with(".so") && file != ".so")
        .then_some((abi, file))
}

/// The app's ABI when its ISA is foreign (not `host`): the device ABI the install picks over every file of the package ([`find_supported_abi`]; a config split carries the libraries), whose
/// guest and engine the test image then needs. Empty for a host-ISA or no-native-code app.
fn foreign_abi(
    abis: &[SupportedAbi],
    host: &str,
    files: &[PackageFile],
) -> Result<Option<SupportedAbi>> {
    let mut entries = String::new();
    for f in files {
        let list = Command::new("unzip")
            .arg("-Z1")
            .arg(&f.path)
            .output()
            .context("running unzip")?;
        ensure!(
            list.status.success(),
            "unzip -Z1 {}: {}",
            f.path.display(),
            list.status
        );
        entries.push_str(&String::from_utf8_lossy(&list.stdout));
    }
    Ok(find_supported_abi(entries.lines(), abis)
        .map(|i| abis[i].clone())
        .filter(|a| a.isa != host))
}

/// The staged runtime of a run of `args` for the package `files`, [`configure`]d for the package's foreign ABI, which is returned for the delivery check.
/// `data`: the run's data root, set before configure: the billing stub is placed only where no import is (`with_billing_unavailable` reads it). None: a fresh root (remote runs).
fn runtime(
    root: &Path,
    args: &Args,
    files: &[PackageFile],
    data: Option<&Path>,
) -> Result<(Runtime, Option<SupportedAbi>)> {
    let rt = Runtime::new(
        root,
        "run-apk",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "run-apk",
        args.verbose,
    )?;
    let rt = match data {
        Some(dir) => rt.with_data_root(dir),
        None => rt,
    };
    let foreign = foreign_abi(rt.abis(), &args.host, files)?;
    let mut rt = configure(root, args, rt, foreign.as_ref())?;
    if let Some(dir) = data.filter(|_| args.package.is_some()) {
        for a in installed_foreign(rt.abis(), &args.host, &dir.join("partitions"))? {
            rt = rt.with_foreign_engine(root, &a.isa, "run-apk")?;
        }
    }
    Ok((rt, foreign))
}

/// The foreign ABIs of the system packages imported under `partitions` (`--package` gives no APK to read), one per ISA: the services' scan runs each package on the ABI its APK picks.
/// /data installs of the root are not read.
fn installed_foreign(
    abis: &[SupportedAbi],
    host: &str,
    partitions: &Path,
) -> Result<Vec<SupportedAbi>> {
    let mut found: Vec<SupportedAbi> = Vec::new();
    let mut dirs = vec![partitions.to_owned()];
    while let Some(dir) = dirs.pop() {
        if !dir.is_dir() {
            continue;
        }
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
        {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "apk")
                && let Some(a) = foreign_abi(abis, host, &[PackageFile { path }])?
                && !found.iter().any(|f| f.isa == a.isa)
            {
                found.push(a);
            }
        }
    }
    Ok(found)
}

/// The run-apk configuration of the staged runtime `rt` for `args` and the APKs' foreign ABI `foreign`: the window gate's staging with the GL driver, the native bridge guest of the host (identity hosts only) and the GTK UI; for a foreign ISA, that ISA's guest and QEMU engine; then `args`' toggles.
/// The builders accumulate (`with_native_bridge_guest` extends its list): configure a staged runtime once.
pub(crate) fn configure(
    root: &Path,
    args: &Args,
    rt: Runtime,
    foreign: Option<&SupportedAbi>,
) -> Result<Runtime> {
    // keystore2 + KeyMint as on a device: apps get AndroidKeyStore at start (the launcher installs the provider) and fail without the service (LINE: "Could not connect to Keystore service")
    let rt = rt
        .with_gralloc(root)?
        .with_gl_driver(root)?
        .with_keystore(root)?;
    let rt = rt.with_ui("gtk");
    let rt = match foreign {
        Some(a) => rt.with_foreign_engine(root, &a.isa, "run-apk")?,
        None => rt,
    };
    let rt = if args.no_app_seccomp {
        rt.without_app_seccomp()
    } else {
        rt
    };
    let rt = if args.break_isa {
        rt.with_broken_instruction_set()
    } else {
        rt
    };
    let rt = if args.break_render_path {
        rt.with_broken_render_path()
    } else {
        rt
    };
    let rt = if args.break_vk_driver_files {
        rt.with_broken_vk_driver_files()
    } else {
        rt
    };
    let rt = if args.break_webview_engine {
        rt.without_webview_engine()?
    } else {
        rt
    };
    let rt = match &args.pointer {
        Some(script) => rt.with_headless_pointer(script),
        None => rt,
    };
    let rt = rt.with_tilt_keys(args.tilt_keys, &[]);
    let rt = match &args.desktop_gate {
        (env, _) if env.is_empty() => rt,
        (env, false) => rt.with_desktop_env(env),
        (env, true) => rt.with_desktop_env(env).without_desktop_sync(),
    };
    let rt = if args.mouse_touch {
        rt.with_mouse_touch()
    } else {
        rt
    };
    let rt = if args.esc_back {
        rt.with_esc_back()
    } else {
        rt
    };
    let rt = if args.skip_setup_wizard {
        rt
    } else {
        rt.without_skip_setup_wizard()
    };
    let rt = if args.partial_multi_arch {
        rt
    } else {
        rt.without_partial_multi_arch()
    };
    let rt = if args.billing_unavailable {
        rt.with_billing_unavailable()?
    } else {
        rt
    };
    let rt = if args.exit_with_last_app {
        rt.with_exit_with_last_app()
    } else {
        rt
    };
    Ok(rt.with_app_env(&args.app_env).with_landlock(args.landlock))
}

/// The foreign ABI the APKs `apks` share ([`foreign_abi`] of each): one configured runtime serves them all, so they must agree.
pub(crate) fn shared_foreign(
    rt: &Runtime,
    host: &str,
    apks: &[&Path],
) -> Result<Option<SupportedAbi>> {
    let mut per_apk = Vec::with_capacity(apks.len());
    for apk in apks {
        let file = PackageFile {
            path: apk.to_path_buf(),
        };
        per_apk.push(foreign_abi(rt.abis(), host, &[file])?);
    }
    if let Some(first) = per_apk.first() {
        for (apk, found) in apks.iter().zip(&per_apk) {
            ensure!(
                found == first,
                "{}: foreign ABI {found:?} differs from {first:?}: one runtime serves every APK of a gate",
                apk.display()
            );
        }
    }
    Ok(per_apk.into_iter().next().flatten())
}

/// Whether `line` is the bridge's load line (atl-native-bridge loader.rs) for a library of `package` and ABI `a`: extracted, `/data/app/<package>/lib/<isa>/` (PackageManager's
/// `lib/<instruction set>` dir), or straight from an APK (extractNativeLibs=false), `/data/app/<package>/<apk>!/lib/<abi>/` (the zip entry dir).
fn is_delivery_line(line: &str, package: &str, a: &SupportedAbi) -> bool {
    let prefix = format!("atl-native-bridge: loaded {DATA_APP}/{package}/");
    let Some(path) = line.split_once(&prefix).map(|(_, p)| p) else {
        return false;
    };
    path.starts_with(&format!("lib/{}/", a.isa))
        || path.split_once(".apk!/").is_some_and(|(apk, entry)| {
            !apk.contains('/') && entry.starts_with(&format!("lib/{}/", a.abi))
        })
}

/// Whether `line` records a load attempt of a library under `/data/app/<package>/`: the bridge's success line (loader.rs `loaded`) or its failure line (exports.rs `load <path> failed:`).
fn is_attempt_line(line: &str, package: &str) -> bool {
    let under = format!("{DATA_APP}/{package}/");
    let loaded = format!("atl-native-bridge: loaded {under}");
    let failed = format!("atl-native-bridge: load {under}");
    line.contains(&loaded) || (line.contains(&failed) && line.contains(" failed: "))
}

/// The delivery check of a foreign-ISA app (`foreign`) on its app log `app`: the bridge loaded one of `package`'s libraries of that ABI into the guest, so the engine took the app's ISA.
/// An app that tried no library of its own never used its foreign library, which Android allows (an unloaded APK library is no failure): "not loaded", no red.
/// A load it tried without delivery (failed, or another ISA's library) is red. Checked before the window verdict: without delivery nothing the app's native code does is the guest's.
fn check_delivery(foreign: Option<&SupportedAbi>, package: &str, app: &str) -> Result<(), String> {
    let Some(a) = foreign else {
        return Ok(());
    };
    let isa = &a.isa;
    if let Some(l) = app.lines().find(|l| is_delivery_line(l, package, a)) {
        println!("run-apk: guest delivery {isa}: ok ({})", l.trim());
        return Ok(());
    }
    match app.lines().find(|l| is_attempt_line(l, package)) {
        Some(l) => {
            println!(
                "run-apk: guest delivery {isa}: FAIL (attempt `{}`; no `atl-native-bridge: loaded /data/app/{package}/(lib/{isa}|<apk>!/lib/{})/` line)",
                l.trim(),
                a.abi
            );
            Err(format!(
                "guest delivery {isa}: a library of {package} tried the guest and none of lib/{isa} was delivered"
            ))
        }
        None => {
            println!(
                "run-apk: guest delivery {isa}: not loaded (no library of {package} tried the guest)"
            );
            Ok(())
        }
    }
}

/// Reads the base APK's manifest (`files`, base first; atld stages the files themselves). A row's pin is checked against the manifest. Prints the package's line, and that it is unpinned when no row names it.
fn package(
    rt: &Runtime,
    files: &[PackageFile],
    pin: Option<&test_apks::Row>,
    target: &str,
) -> Result<Manifest> {
    let apk_file = &files.first().context("a package without files")?.path;
    let m = manifest::read(&rt.apk.aapt2, apk_file)?;
    if let Some(row) = pin {
        test_apks::check_identity(
            target,
            row,
            &m.name,
            m.version_code,
            m.version_name.as_deref(),
        )?;
    }
    // the launcher is the services' (the installer's parse, aliases included): aapt2's first launcher activity is only shown
    let activity = m.launch_activity().map_or("none", |a| a.name.as_str());
    println!(
        "run-apk: {} ({} versionCode {}, sdk {}..{}, aapt2 launcher activity {activity}, {} file(s))",
        apk_file.display(),
        m.name,
        m.version_code,
        m.min_sdk,
        m.target_sdk,
        files.len()
    );
    if pin.is_none() {
        println!(
            "run-apk: UNPINNED: {} is not a row of {}; no sha256, size or signer check ran",
            apk_file.display(),
            test_apks::FILE
        );
    }
    Ok(m)
}

/// The run's dirs and its package `package` (none to install when `files` is empty: `--package`), started at its launcher activity.
fn run_of(work: &Path, files: Vec<PackageFile>, package: &str, log_tags: &str) -> Run {
    Run {
        root: work.join("root"),
        scratch: work.join("scratch"),
        launch: Some(package.to_owned()),
        packages: if files.is_empty() {
            Vec::new()
        } else {
            vec![Package { files }]
        },
        shell: None,
        log_tags: log_tags.to_owned(),
    }
}

/// Waits for the transfer that runs the app on the target: its status, or `None` once `limit` has passed (the transfer is then killed). `tick` runs between the status checks.
pub(crate) fn wait_transfer(
    child: &mut Child,
    limit: Duration,
    mut tick: impl FnMut(),
) -> Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            child.wait()?;
            return Ok(None);
        }
        tick();
        std::thread::sleep(window::POLL);
    }
}

/// The target's end record of a remote run (remote.rs `Plan::script`): atld's exit status (`timeout`'s, when the limit ended it) and the end's time in ms on the target's clock.
pub(crate) fn end_record(scratch: &Path) -> Result<(i32, u64), String> {
    let read = |name: &str| {
        std::fs::read_to_string(scratch.join(name))
            .map(|text| text.trim().to_owned())
            .map_err(|_| format!("the target returned no {name}: see the transcript"))
    };
    let rc = read("atld.rc")?
        .parse::<i32>()
        .map_err(|_| "atld.rc is not an exit code".to_owned())?;
    let end_ms = read("end.ms")?
        .parse::<u64>()
        .map_err(|_| "end.ms is not a time".to_owned())?;
    Ok((rc, end_ms))
}

/// Whether the target's `timeout` ended atld: 124 when the limit did, 137 when its KILL did (timeout(1)). Any other status is atld's own end.
pub(crate) fn stopped_at_limit(rc: i32) -> bool {
    matches!(rc, 124 | 137)
}

/// Whether a remote run's watch ran to its end: the target's end came `watch_ms` after the last resume. Both times are on the target's clock.
fn watch_complete(services: &str, watch_ms: u64, end_ms: u64) -> bool {
    last_resumed(services).is_some_and(|r| end_ms >= r.ms + watch_ms)
}

/// How a run ended, as the judge reads it: the watch ran to its end, atld ended before its end by itself, the end's time on the clock the logs carry (this host's, or the target's), and
/// the app's own normal end when it had one ([`app_end`]).
struct Ending {
    complete: bool,
    atld_exited: bool,
    end_ms: u64,
    app_end: Option<&'static str>,
}

/// The services' line when an app process's death left no activity anywhere (atl-services activity.rs `app_died`): `pid <n> finished|live`.
const LAST_APP_LINE: &str = "services: last app process ended: pid ";
/// The services' line for a desktop close they took (registry_service.rs `remove_task`).
const REMOVE_TASK_LINE: &str = "services: removeTask task ";

/// The app's normal end, from the services' last-app line: `finished` (no live activity at its death) is the window's close when the services took a removeTask, else the app
/// finishing its last activity; `live` is normal only when atld saw its process exit 0 (its own exit after a quit dialog). A crash, or a signal while an activity was live, is None.
/// AOSP reports a crash only from handleApplicationCrash or a native crash; a self-kill (Process.killProcess) after the last activity finished is no crash.
fn app_end(services: &str, atld_log: &str) -> Option<&'static str> {
    let rest = services
        .lines()
        .find_map(|l| l.split_once(LAST_APP_LINE).map(|(_, r)| r))?;
    let mut words = rest.split_whitespace();
    let pid = words.next()?;
    match words.next()? {
        "finished" if services.contains(REMOVE_TASK_LINE) => Some("window closed"),
        "finished" => Some("app finished its last activity"),
        "live" => {
            let exited_0 = format!("process {pid} ended: exit status: 0");
            atld_log
                .lines()
                .any(|l| l.trim_end().ends_with(&exited_0))
                .then_some("app exited 0")
        }
        _ => None,
    }
}

/// The verdict of a run that ended: [`judge`], with the fault window widened to the run's end when the run was scripted.
fn judge_ending(
    services: &str,
    app: &str,
    ending: &Ending,
    watch_ms: u64,
    scripted: bool,
    cadence_fps: Option<u64>,
) -> Result<String, String> {
    let fault_ms = match (scripted, last_resumed(services)) {
        (true, Some(r)) => watch_ms.max(ending.end_ms.saturating_sub(r.ms)),
        _ => watch_ms,
    };
    judge(
        services,
        app,
        ending.complete,
        ending.atld_exited,
        fault_ms,
        ending.app_end,
        cadence_fps,
    )
}

/// Copies a run's logs to `to`: the app's and the services' logs (`root/log`), and the scratch files of [`kept_files`] (atld's log and end record, the display's logs). Files the run did not write are skipped.
fn copy_logs(run: &Run, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let mut from: Vec<PathBuf> = std::fs::read_dir(run.root.join("log"))
        .map(|dir| dir.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    from.extend(kept_files().map(|name| run.scratch.join(name)));
    for path in from.into_iter().filter(|p| p.is_file()) {
        let name = path.file_name().context("a log without a file name")?;
        std::fs::copy(&path, to.join(name))
            .with_context(|| format!("copying {}", path.display()))?;
    }
    Ok(())
}

/// `KEY=VALUE` of `--env`.
fn parse_env(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_owned(), v.to_owned())),
        _ => Err(format!("`{s}`: want KEY=VALUE")),
    }
}

/// A remote target's desktop with a DRM render node renders on a GPU (the gate's targets are real desktops; a software-only desktop is not one), so its Wayland EGL display must report that node: atld's `gpu:` line must be the display tier.
/// The trial tier there means the probe lost the node (gpu-selection.md G1 break). Ok: atld's `gpu:` line.
fn display_node_check(atld_log: &str) -> Result<String, String> {
    let gpu = atld_log
        .lines()
        .find_map(|l| l.strip_prefix("atld: gpu: "))
        .ok_or("atld logged no `gpu:` line")?;
    let render_node = atld_log
        .lines()
        .any(|l| l.starts_with("atld: gpu-probe: devices") && l.contains("/dev/dri/renderD"));
    if render_node && !gpu.contains("(display, ") {
        return Err(format!(
            "the target has a render node but its display reported none: gpu: {gpu}"
        ));
    }
    Ok(format!("gpu: {gpu}"))
}

/// atld's render-path line (`gpu-render: path <module|baseline> (...)`, atld main.rs): a kernel-offered candidate (atl-broker gpu::RENDER_PATHS) must be taken; baseline is red only when one was offered and its probe failed or rendered on the baseline's renderer.
/// Ok: the path, plus the driver's `buffer tier` line from the app log. No line (headless run, no gralloc): Ok, nothing to judge.
fn render_path_check(atld_log: &str, app: &str) -> Result<String, String> {
    let Some(path) = atld_log
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("atld: gpu-render: path "))
    else {
        return Ok("render path: none probed".to_owned());
    };
    let tier = buffer_tier_line(app).unwrap_or("not logged");
    let offered_not_taken = path.starts_with("baseline (")
        && !path.starts_with("baseline (no kernel render path offered");
    if offered_not_taken {
        Err(format!("render path offered but not taken: {path}"))
    } else {
        Ok(format!("render path {path}; buffer tier {tier}"))
    }
}

/// The driver's last `buffer tier` line after its prefix (`readback (this device cannot import ...)`).
fn buffer_tier_line(app: &str) -> Option<&str> {
    app.lines()
        .rev()
        .find_map(|l| l.split_once("libEGL_atl: buffer tier ").map(|(_, t)| t))
}

/// The run's buffer tier, the first word of that line (`import`, `readback`): a probed fact of the device, never a host name.
pub(crate) fn buffer_tier(app: &str) -> Option<&str> {
    buffer_tier_line(app)?.split_whitespace().next()
}

/// A line of one of atld's summary blocks (print_summary): `atld: summary ...` (the API block) or `atld: <family>-summary ...` (one per atl_diag family), so a new family is forwarded without a change here.
fn is_summary_line(line: &str) -> bool {
    line.strip_prefix("atld: ")
        .and_then(|rest| rest.split(' ').next())
        .is_some_and(|word| word == "summary" || word.ends_with("-summary"))
}

/// Verdict with type-2 add lines in log order. Keep repeated titles: each line records a distinct add.
fn verdict_line(
    outcome: &Result<String, String>,
    services: &str,
    cadence_fps: Option<u64>,
) -> String {
    let mut verdict = match outcome {
        Ok(s) if cadence_fps.is_none() => format!("run-apk: ok {s}; frames not judged"),
        Ok(s) => format!("run-apk: ok {s}"),
        Err(s) => format!("run-apk: FAILED {s}"),
    };
    let titles: Vec<_> = services
        .lines()
        .filter_map(|line| {
            let add = line.strip_prefix("services: window add ")?;
            let (title, attrs) = add.rsplit_once(" type ")?;
            let title = if title.is_empty() {
                "<untitled>"
            } else {
                title
            };
            attrs.starts_with("2 attrs ").then_some(title)
        })
        .collect();
    if !titles.is_empty() {
        verdict.push_str(&format!(
            "; dialog windows added: {} ({})",
            titles.len(),
            titles.join(", ")
        ));
    }
    verdict
}

/// The run's printed verdict: the pass line, or the failure with the app's and the services' log tails (atld's too when it ended before any activity resumed). Then atld's end lines and its summary block, and where the logs are.
/// `atld_end`: atld's exit status when it ended on its own (not stopped by this run or its limit); `log_dir` as the namespace names it, printed as the host path.
fn finish(
    outcome: Result<String, String>,
    app: &str,
    services: &str,
    atld_log: &Path,
    atld_end: Option<&str>,
    log_dir: &Path,
    cadence_fps: Option<u64>,
) -> ExitCode {
    println!("{}", verdict_line(&outcome, services, cadence_fps));
    let atld = std::fs::read_to_string(atld_log).unwrap_or_default();
    if outcome.is_err() {
        println!("---- app log tail\n{}", window::tail(app, window::TAIL));
        println!(
            "---- services log tail\n{}",
            window::tail(services, window::TAIL)
        );
        if let Some(lines) = atld_setup_exit(services, &atld, atld_end) {
            println!("{lines}");
        }
    }
    // the app's end as its parent saw it (a signal leaves no line of its own in the app's or the services' log), then every block of atld's ranked outcomes (atld main.rs print_summary)
    for line in atld.lines().filter(|l| {
        l.contains(" ended: ")
            || l.starts_with("atld: log ")
            || l.starts_with("atld: run ends: ")
            || l.contains("panicked at ")
            || is_summary_line(l)
    }) {
        println!("run-apk: {line}");
    }
    // the GL driver of each app process and its rule (atl-services activity attach)
    for line in services
        .lines()
        .filter(|l| l.starts_with("services: gl-driver "))
    {
        println!("run-apk: {line}");
    }
    for line in fps_summary(app).into_iter().chain(shown_summary(app)) {
        println!("run-apk: {line}");
    }
    println!("run-apk: logs {}", xtask::out::host(log_dir).display());
    if outcome.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// atld's own exit and its log tail ([`window::TAIL`] lines, the bound the app's and services' tails use), when atld ended on its own before any activity resumed: setup failed, and only atld's log says why. None otherwise.
fn atld_setup_exit(services: &str, atld_log: &str, atld_end: Option<&str>) -> Option<String> {
    let end = atld_end.filter(|_| last_resumed(services).is_none())?;
    Some(format!(
        "run-apk: atld exited before any activity resumed: {end}\n---- atld log tail\n{}",
        window::tail(atld_log, window::TAIL)
    ))
}

/// The composer's per-window `composer: fps` lines (atl-composer frame_rate.rs) summarised per buffer size, in first-seen order: `fps buffer=WxH seconds=<n> mean=<f> min=<f> p5=<f>`, each value a window's fps (`window_fps`).
/// p5 is nearest-rank (the ceil(0.05 n)-th smallest window): an observed window, never interpolated.
fn fps_summary(app: &str) -> Vec<String> {
    let mut sizes: Vec<(String, Vec<f64>)> = Vec::new();
    for line in app.lines().filter(|l| l.contains("composer: fps ")) {
        let (Some(fps), Some(buffer)) = (
            window_fps(line),
            line.split_whitespace()
                .find_map(|w| w.strip_prefix("buffer=")),
        ) else {
            continue;
        };
        match sizes.iter_mut().find(|(b, _)| b == buffer) {
            Some((_, v)) => v.push(fps),
            None => sizes.push((buffer.to_owned(), vec![fps])),
        }
    }
    sizes
        .into_iter()
        .map(|(buffer, mut v)| {
            v.sort_unstable_by(f64::total_cmp);
            let rank = (v.len() * 5).div_ceil(100).max(1);
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            format!(
                "fps buffer={buffer} seconds={} mean={mean:.1} min={:.1} p5={:.1}",
                v.len(),
                v[0],
                v[rank - 1]
            )
        })
        .collect()
}

/// Frames the app produced against frames its window showed, from the `composer: counters` totals: `fps shown=<f> produced=<f> frames shown=<n> of <n> [flag]`. None: no scene reached a window.
/// Produced = scenes published to a window (taken + dropped), not buffers: a scene may latch buffers of several layers.
/// Rates cover the intervals between counters lines in which a scene was published, so an idle app's quiet time counts in neither.
///
/// Flag: more scenes dropped than shown. The composer holds its latch while a scene is untaken and publishes over it only past `BACKPRESSURE_BOUND_NS` (atl-composer host.rs), so a window that takes drops next to none at any app speed.
/// With the majority dropped the typical frame was never seen: the shown rate is the display's (blanked, occluded), not the app's.
fn shown_summary(app: &str) -> Option<String> {
    // (stamp ms, shown, produced) per counters line
    let totals: Vec<(u64, u64, u64)> = app
        .lines()
        .filter(|l| l.contains("composer: counters "))
        .filter_map(|l| {
            let count = |key| crate::composer::field(l, key);
            let produced = count("scenes_taken")? + count("scenes_dropped")?;
            Some((stamp_of(l)?, presented_of(l), produced))
        })
        .collect();
    let &(_, shown, produced) = totals.last().filter(|t| t.2 > 0)?;
    let (mut ms, mut shown_in, mut produced_in) = (0, 0, 0);
    for w in totals.windows(2).filter(|w| w[1].2 > w[0].2) {
        ms += w[1].0.saturating_sub(w[0].0);
        shown_in += w[1].1.saturating_sub(w[0].1);
        produced_in += w[1].2 - w[0].2;
    }
    let rate = |frames: u64| match ms {
        0 => "?".to_owned(),
        ms => format!("{:.1}", frames as f64 * MS_PER_S as f64 / ms as f64),
    };
    let flag = if produced - shown > shown {
        " SHOWN FAR BELOW PRODUCED: the display dropped most frames, the shown fps is not the app's speed"
    } else {
        ""
    };
    Some(format!(
        "fps shown={} produced={} frames shown={shown} of {produced}{flag}",
        rate(shown_in),
        rate(produced_in)
    ))
}

/// Microseconds per second: the unit of the fps line's `elapsed_us`.
const US_PER_S: f64 = 1_000_000.0;

/// A composer window's fps: `presented` frames over its `elapsed_us` (window start -> closing event), in frames per second.
/// None: no positive `elapsed_us` on the line, so it is not a rate sample (the summary and the mean skip it).
fn window_fps(line: &str) -> Option<f64> {
    let presented = crate::composer::field(line, "presented")?;
    let elapsed_us = crate::composer::field(line, "elapsed_us").filter(|&us| us > 0)?;
    Some(presented as f64 * US_PER_S / elapsed_us as f64)
}

/// `files` copied into `dir` under their own names: the copies are the run's inputs, so a remote run's bundle takes them.
fn bundled(dir: &Path, files: Vec<PackageFile>) -> Result<Vec<PackageFile>> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut names = BTreeSet::new();
    for f in &files {
        ensure!(
            names.insert(f.path.file_name()),
            "{}: another APK of the package has this file name; the bundle holds them in one dir",
            f.path.display()
        );
    }
    files
        .into_iter()
        .map(|f| {
            let name = f.path.file_name().context("an APK without a file name")?;
            let to = dir.join(name);
            // a copy keeps the source's mode: overwriting a read-only copy of an earlier run fails, so write beside it and rename over (`f.path` may be `to`)
            let new = dir.join(format!("{}.new", name.display()));
            match std::fs::remove_file(&new) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("removing {}", new.display()));
                }
                _ => {}
            }
            std::fs::copy(&f.path, &new)
                .and_then(|_| std::fs::rename(&new, &to))
                .with_context(|| format!("copying {} to {}", f.path.display(), to.display()))?;
            Ok(PackageFile { path: to })
        })
        .collect()
}

/// The package to run, base first: a row's pinned files (verified by `test_apks::ensure`), or the APKs the paths name (the base, then its splits), which no row pins.
fn source(root: &Path, targets: &[String]) -> Result<(Option<test_apks::Row>, Vec<PackageFile>)> {
    if let [target] = targets
        && test_apks::names_row(target)
    {
        let (row, files) = test_apks::ensure(root, target)?;
        let files = files
            .into_iter()
            .map(|(_, path)| PackageFile { path })
            .collect();
        return Ok((Some(row), files));
    }
    Ok((None, path_files(targets)?))
}

/// The package files the paths name, in the order given (the first is the base).
fn path_files(targets: &[String]) -> Result<Vec<PackageFile>> {
    targets
        .iter()
        .map(|target| {
            ensure!(
                !test_apks::names_row(target),
                "{target}: a row is the whole package and takes no further argument; splits are given as paths, after the base's"
            );
            let path = PathBuf::from(target);
            ensure!(
                path.is_file(),
                "{target}: not a file (an argument holding `.`, `/` or `\\` is a path)"
            );
            Ok(PackageFile { path })
        })
        .collect()
}

/// The script's `wait:MS` items summed: how long it runs after the first present (a bad item is the app's to refuse, counted 0 here).
fn script_wait_ms(script: &str) -> u64 {
    script
        .split_whitespace()
        .filter_map(|item| item.strip_prefix("wait:")?.parse::<u64>().ok())
        .sum()
}

/// The per-window summary of presented frames (atl-composer frame_rate.rs): a line only for a window with at least one frame presented.
pub(crate) const FPS_LINE: &str = "composer: fps presented=";

/// Whether `line` reports a presented frame: a present line (first and power-of-two counts) or an fps line.
fn reports_present(line: &str) -> bool {
    line.contains(PRESENT_LINE) || line.contains(FPS_LINE)
}

/// Scenes presented to the host: the last `composer: counters` line's `scenes_taken` - `presents_refused` (taken = presented + refused, mailbox.rs).
/// Running totals, flushed when the clock parks and at each counters period's end (host.rs `deliver_frame`, `Composer::run`): the last line is the state after the last work, at most one period late.
/// A line logged mid-take counts that scene early (transient). Not read: the sampled `ui: present` debug lines and the per-window fps lines. No counters line, or no field: 0.
pub(crate) fn presented_total(app_log: &str) -> u64 {
    crate::composer::last_counters(app_log).map_or(0, presented_of)
}

/// `scenes_taken` - `presents_refused` of one `composer: counters` line; no field: 0.
fn presented_of(line: &str) -> u64 {
    match (
        crate::composer::field(line, "scenes_taken"),
        crate::composer::field(line, "presents_refused"),
    ) {
        (Some(taken), Some(refused)) => taken.saturating_sub(refused),
        _ => 0,
    }
}

/// Whether a frame was presented at or after `from_ms`: a present or fps report stamped there, or the composer's count rising after it ([`counted_after`]). A present line is logged only for a presented frame,
/// so one is enough; but it is sampled (n = 1, 2, 4, ...) and an fps window closes at a later event, possibly never: a quiet activity's few frames show only in the counters.
pub(crate) fn presented_after(app_log: &str, from_ms: u64) -> bool {
    app_log
        .lines()
        .filter(|l| reports_present(l))
        .any(|l| stamp_of(l).is_some_and(|t| t >= from_ms))
        || counted_after(app_log, from_ms)
}

fn stamp_of(line: &str) -> Option<u64> {
    line.split_whitespace().next().and_then(parse_stamp)
}

/// Whether the presented count ([`presented_of`]) rose between two `composer: counters` lines stamped at or after `from_ms`: the first already counts every scene taken before it, so a rise is a scene presented after `from_ms`.
fn counted_after(app_log: &str, from_ms: u64) -> bool {
    let mut counts = app_log
        .lines()
        .filter(|l| l.contains("composer: counters ") && stamp_of(l).is_some_and(|t| t >= from_ms))
        .map(presented_of);
    let Some(first) = counts.next() else {
        return false;
    };
    counts.any(|n| n > first)
}

/// Frames presented from `resume_ms` on, as the composer counts them: the `presented` of each completed FPS window stamped at or after it. One window (1 s nominal) can straddle resume, and an unclosed final window has no line, so this is a lower bound. None: no completed window in that span.
fn fps_frames_since(app: &str, resume_ms: u64) -> Option<u64> {
    app.lines()
        .filter(|line| line.contains(FPS_LINE))
        .filter_map(|line| {
            let stamp = parse_stamp(line.split_whitespace().next()?)?;
            if stamp < resume_ms {
                return None;
            }
            crate::composer::field(line, "presented")
        })
        .reduce(u64::saturating_add)
}

/// Where the frames stopped, from the composer's last counters line: buffers latched from the app, scenes published, and scenes the window took (each take is presented or refused).
/// Buffers without scenes = the clock never composed; scenes without takes = the window's frame clock never took one (unmapped, or not ticking).
fn scene_counts(app: &str) -> String {
    let Some(line) = crate::composer::last_counters(app) else {
        return "no `composer: counters` line either".to_owned();
    };
    let n = |key| crate::composer::field(line, key).map_or("?".to_owned(), |v| v.to_string());
    format!(
        "composer: buffers_acquired={} scenes={} scenes_taken={} scenes_dropped={} presents_refused={}",
        n("buffers_acquired"),
        n("scenes"),
        n("scenes_taken"),
        n("scenes_dropped"),
        n("presents_refused")
    )
}

/// The liveness floor's divisor: a presenter silent for more than half the watch fails.
const LIVENESS_DIVISOR: u64 = 2;

/// Frames a live presenter at `cadence_fps` must show over `watch_ms`: 1/[`LIVENESS_DIVISOR`] of the cadence's frames, rounded up (2 Hz: 120 over 120 s, 2 over 2 s). Scales with the watch, so a short watch gets its own floor instead of failing a hold-sized one.
fn liveness_floor(cadence_fps: u64, watch_ms: u64) -> u64 {
    (cadence_fps * watch_ms).div_ceil(LIVENESS_DIVISOR * MS_PER_S)
}

/// Frozen-window threshold, derived: [`FROZEN_FRAME_PERIODS`] frame periods at [`SLOWEST_LIVE_FPS`], the slowest rate this rule holds a live window to (one take per second: the composer's FPS window, atl-composer frame_rate.rs PERIOD_NS).
/// Five periods outlast a single slow frame or a transient; a freeze (screen off, frame clock stopped) lasts minutes.
const SLOWEST_LIVE_FPS: u64 = 1;
const FROZEN_FRAME_PERIODS: u64 = 5;
const FROZEN_MS: u64 = FROZEN_FRAME_PERIODS * MS_PER_S / SLOWEST_LIVE_FPS;

/// A window that stopped taking scenes while the composer latched unpainted: `since_ms` is its last take (or the first counters line after the input); the counters moved by `unpainted_rise` over `span_ms`.
struct Frozen {
    since_ms: u64,
    unpainted_rise: u64,
    span_ms: u64,
}

/// The app's last accepted input (`input: finished seq N handled B` with B true, atl-composer input/mod.rs, debug level): its stamp in ms.
fn last_accepted_input_ms(app: &str) -> Option<u64> {
    app.lines()
        .filter(|l| l.contains("input: finished seq ") && l.trim_end().ends_with("handled true"))
        .filter_map(stamp_of)
        .next_back()
}

/// Frozen after `input_ms`: `latches_unpainted` rose for [`FROZEN_MS`] while `scenes_taken` did not move, counted from the last take. The counters are logged at most once per period (host.rs COUNTERS_PERIOD_NS), so the span is sampled.
fn frozen_window(app: &str, input_ms: u64) -> Option<Frozen> {
    // (stamp, scenes_taken, latches_unpainted) where the current flat stretch of scenes_taken began
    let mut anchor: Option<(u64, u64, u64)> = None;
    for line in app.lines().filter(|l| l.contains("composer: counters ")) {
        let Some(at) = stamp_of(line).filter(|t| *t >= input_ms) else {
            continue;
        };
        let (Some(taken), Some(unpainted)) = (
            crate::composer::field(line, "scenes_taken"),
            crate::composer::field(line, "latches_unpainted"),
        ) else {
            continue;
        };
        match anchor {
            Some((since, base_taken, base_unpainted)) if taken == base_taken => {
                let span_ms = at.saturating_sub(since);
                if unpainted > base_unpainted && span_ms >= FROZEN_MS {
                    return Some(Frozen {
                        since_ms: since,
                        unpainted_rise: unpainted - base_unpainted,
                        span_ms,
                    });
                }
            }
            _ => anchor = Some((at, taken, unpainted)),
        }
    }
    None
}

/// The run's verdict over its two logs, about the last activity the app resumed: the services are settled (nothing pending after that resume), no fault in the app log within
/// `watch_ms` after it (`atld_exited` is a fault at the window's end), the watch was run to its end (`complete`), and a frame was presented after it.
/// `app_end` ([`app_end`]): the app ended normally, so the run may end early, atld's exit is that end, and a self-kill line is no fault (a FATAL still is). Ok: the pass line, naming that end; Err: the first failed part.
fn judge(
    services: &str,
    app: &str,
    complete: bool,
    atld_exited: bool,
    watch_ms: u64,
    app_end: Option<&str>,
    cadence_fps: Option<u64>,
) -> Result<String, String> {
    let no_self_kill;
    let (app, atld_exited) = match app_end {
        Some(_) => {
            no_self_kill = app
                .lines()
                .filter(|l| !l.contains("Sending signal"))
                .collect::<Vec<_>>()
                .join("\n");
            (no_self_kill.as_str(), false)
        }
        None => (app, atld_exited),
    };
    let Some(last) = last_resumed(services) else {
        return Err(format!(
            "{NO_RESUME}: the services log has no `services: activity resumed` line"
        ));
    };
    if !settled(services) {
        return Err(format!(
            "not settled after {}: a start or lifecycle step is still unacknowledged",
            last.class
        ));
    }
    if let Some(fault) = window::fault_after(app, last.ms, watch_ms, last.ms, atld_exited) {
        return Err(format!("{fault} (last resumed: {})", last.class));
    }
    if !complete && app_end.is_none() {
        return Err(format!(
            "the run ended before the {watch_ms} ms watch after {} was over",
            last.class
        ));
    }
    // before the presented check: a frame before the freeze satisfies that check, and the window froze anyway
    let frozen = last_accepted_input_ms(app).and_then(|input_ms| frozen_window(app, input_ms));
    if let Some(frozen) = frozen {
        return Err(format!(
            "window stopped presenting after {}: latches_unpainted +{}, scenes_taken +0 over the last {} s",
            window::stamp_text(frozen.since_ms),
            frozen.unpainted_rise,
            frozen.span_ms / MS_PER_S
        ));
    }
    let presented = if let Some(cadence) = cadence_fps {
        let floor = liveness_floor(cadence, watch_ms);
        let Some(reported) = fps_frames_since(app, last.ms) else {
            return Err(format!(
                "frames in the watch >= {floor} required: 0 reported by fps (no fps lines after {} resumed)",
                last.class
            ));
        };
        let evidence = format!("{reported} reported by fps; resume boundary ±1 FPS window (1 s)");
        if reported < floor {
            return Err(format!(
                "frames in the watch >= {floor} required: {evidence}"
            ));
        }
        format!("frames in the watch >= {floor} ({evidence})")
    } else if !presented_after(app, last.ms) {
        return Err(format!(
            "no frame presented after {} resumed: the app log has no `{PRESENT_LINE}` line after it; {}",
            last.class,
            scene_counts(app)
        ));
    } else {
        match fps_frames_since(app, last.ms) {
            Some(frames) => format!("{frames} frame(s) presented after it (closed FPS windows)"),
            None => "a frame presented after it (no FPS window closed yet)".to_owned(),
        }
    };
    let ended = app_end.map_or_else(String::new, |e| format!("; ended: {e}"));
    Ok(format!(
        "onResume of {} at {}, {presented}, settled, no fault in the {watch_ms} ms after it{ended}",
        last.class,
        window::stamp_text(last.ms)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn a_read_only_apk_is_bundled_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("atl-bundled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("a.apk");
        std::fs::write(&source, "apk").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o444)).unwrap();
        let package = dir.join("package");
        let files = |path: &Path| vec![PackageFile { path: path.into() }];
        bundled(&package, files(&source)).unwrap();
        // again over the read-only copy, then from the copy itself
        let copy = bundled(&package, files(&source)).unwrap().remove(0).path;
        bundled(&package, files(&copy)).unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "apk");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `run-apk` arguments as the CLI parses them (`--host x86_64` added).
    fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
        let mut full = vec!["run-apk", "--host", "x86_64"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full).map(|c| c.args)
    }

    /// A row or a path alone runs as before: no package, the target as given.
    #[test]
    fn row_or_path_runs_without_package() {
        let a = parse(&["fossify-notes"]).unwrap();
        assert_eq!(a.row_or_path(), "fossify-notes");
        assert!(a.package.is_none() && check_package(&a).is_ok());
    }

    /// Several paths are one package in the order given; each must be a file, and a row joins none.
    #[test]
    fn paths_are_the_base_then_its_splits() {
        // any three files: only their order and existence are read here
        let given = ["Cargo.toml", "src/remote.rs", "src/main.rs"]
            .map(|f| format!("{}/{f}", env!("CARGO_MANIFEST_DIR")));
        let a = parse(&given.each_ref().map(String::as_str)).unwrap();
        assert_eq!(a.row_or_path(), given[0]);
        let got = path_files(&a.targets).unwrap();
        assert!(
            got.iter()
                .map(|f| f.path.display().to_string())
                .eq(given.clone())
        );
        assert!(path_files(&[given[0].clone(), "fossify-notes".to_owned()]).is_err());
        assert!(path_files(&["fossify-notes".to_owned(), given[0].clone()]).is_err());
        assert!(path_files(&[given[0].clone(), "./absent.apk".to_owned()]).is_err());
    }

    /// `--package` takes no positional: the row is required without it, refused with it.
    #[test]
    fn package_and_row_or_path_exclude_each_other() {
        assert!(parse(&[]).is_err());
        let both = parse(&[
            "fossify-notes",
            "--package",
            "com.android.vending",
            "--user-data",
        ]);
        assert!(both.is_err());
        let alone = parse(&["--package", "com.android.vending", "--user-data"]).unwrap();
        assert_eq!(alone.package.as_deref(), Some("com.android.vending"));
        assert!(alone.targets.is_empty());
    }

    /// `--package` is no scenario: a scenario is a row's script on a fresh root.
    #[test]
    fn package_conflicts_with_scenario() {
        assert!(
            parse(&[
                "--scenario",
                "--package",
                "com.android.vending",
                "--user-data"
            ])
            .is_err()
        );
    }

    /// A fresh root holds nothing installed: the refusal names both roots that do.
    #[test]
    fn package_needs_a_root_that_holds_packages() {
        let fresh = parse(&["--package", "com.android.vending"]).unwrap();
        let err = format!("{:#}", check_package(&fresh).unwrap_err());
        assert!(
            err.contains("--reuse-data-root DIR") && err.contains("--user-data"),
            "{err}"
        );
        let reused = parse(&[
            "--package",
            "com.android.vending",
            "--reuse-data-root",
            "/d",
        ])
        .unwrap();
        assert!(check_package(&reused).is_ok());
        let user = parse(&["--package", "com.android.vending", "--user-data"]).unwrap();
        assert!(check_package(&user).is_ok());
    }

    /// The name is the package's, as its log and data paths take it.
    #[test]
    fn package_name_must_be_a_package_name() {
        let bad = parse(&["--package", "Not A Name", "--user-data"]).unwrap();
        assert!(check_package(&bad).is_err());
    }

    /// An installed package's run has no APK to install: launch only, no package to place.
    #[test]
    fn installed_package_run_installs_nothing() {
        let run = run_of(Path::new("/w"), Vec::new(), "com.android.vending", "*:i");
        assert!(run.packages.is_empty());
        assert_eq!(run.launch.as_deref(), Some("com.android.vending"));
    }

    /// A drive that failed at a declared wait's Late (`late` Some) or at its own judgement (None).
    fn failed_drive(late: Option<Miss>) -> drive::Outcome {
        drive::Outcome {
            passed: 1,
            skipped: Vec::new(),
            fps_judged: 0,
            error: Some(anyhow::anyhow!("step 5: not changed")),
            at_checkpoint: true,
            late,
        }
    }

    fn late() -> Miss {
        Miss::Late {
            name: "drive-expect-changed".to_owned(),
            why: "no change".to_owned(),
            budget: None,
        }
    }

    /// The drive's Late goes to the judge only when it is the run's sole failure: not beside a failed run verdict, not after the route check stopped the run, never for a drive failure without a Late.
    #[test]
    fn a_late_beside_a_run_failure_is_judged() {
        let ok: Result<String, String> = Ok("resumed".to_owned());
        let red: Result<String, String> = Err("not settled after Main".to_owned());
        let lone = |stopped, own: &Result<String, String>, drive: Option<&drive::Outcome>| {
            excusable(stopped, own, drive, false, "")
        };
        assert_eq!(
            lone(false, &ok, Some(&failed_drive(Some(late())))),
            Some(vec![late()])
        );
        assert_eq!(lone(false, &red, Some(&failed_drive(Some(late())))), None);
        assert_eq!(lone(true, &ok, Some(&failed_drive(Some(late())))), None);
        assert_eq!(lone(false, &ok, Some(&failed_drive(None))), None);
        assert_eq!(lone(false, &ok, None), None);
    }

    /// A no-resume (the start timeout's red) goes to the judge with no fault, so the services log's timer decides; beside another failure (route stop, a drive that ran, atld's own exit, a crash,
    /// another red) it is judged. A binder wait in the app log is a timer, no other failure.
    #[test]
    fn a_no_resume_beside_another_failure_is_judged() {
        let no_resume: Result<String, String> =
            Err(format!("{NO_RESUME}: the services log has no line"));
        let crash = "1000.000 1 2 E AndroidRuntime: FATAL EXCEPTION: main\n";
        let unserved = format!("1000.000 1 2 I ServiceManager: {}\n", window::UNSERVED_WAIT);
        assert_eq!(
            excusable(false, &no_resume, None, false, ""),
            Some(Vec::new())
        );
        assert_eq!(
            excusable(false, &no_resume, None, false, &unserved),
            Some(Vec::new())
        );
        assert_eq!(excusable(true, &no_resume, None, false, ""), None);
        assert_eq!(excusable(false, &no_resume, None, true, ""), None);
        assert_eq!(excusable(false, &no_resume, None, false, crash), None);
        assert_eq!(
            excusable(
                false,
                &no_resume,
                Some(&failed_drive(Some(late()))),
                false,
                ""
            ),
            None
        );
        let other: Result<String, String> = Err("the script never ran".to_owned());
        assert_eq!(excusable(false, &other, None, false, ""), None);
    }

    /// A run that ended before its app: the display's logs are in its numbered dir beside atld's, and a file the run did not write is no error.
    #[test]
    fn a_failed_run_keeps_the_display_logs() {
        let work = std::env::temp_dir().join(format!("atl-kept-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        let run = Run {
            root: work.join("root"),
            scratch: work.join("scratch"),
            launch: None,
            packages: vec![],
            shell: None,
            log_tags: String::new(),
        };
        std::fs::create_dir_all(&run.scratch).unwrap();
        // remote.rs Plan::script's names; the empty one is a wayvnc that logged nothing
        let wrote = [
            ("atld.log", "atld"),
            ("labwc-setup.log", "refused"),
            ("labwc.log", "no format"),
            ("wayvnc.log", ""),
        ];
        for (name, text) in wrote {
            std::fs::write(run.scratch.join(name), text).unwrap();
        }
        let to = work.join("1");
        copy_logs(&run, &to).unwrap();
        for (name, text) in wrote {
            assert_eq!(
                std::fs::read_to_string(to.join(name)).ok().as_deref(),
                Some(text),
                "{name}"
            );
        }
        std::fs::remove_dir_all(&work).unwrap();
    }

    /// `--user-data` takes no value and conflicts with every other data-root choice: a reused DIR, `--clear-data` (the maintainer's saves are never one flag away) and a scenario's fresh root.
    #[test]
    fn user_data_conflicts_with_other_data_roots() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: Args,
        }
        let parse = |extra: &[&str]| {
            let argv = ["run-apk", "row-a", "--host", "x86_64"]
                .into_iter()
                .chain(extra.iter().copied());
            Cli::try_parse_from(argv).map(|c| c.args)
        };
        let alone = parse(&["--user-data"]).expect("--user-data parses alone");
        assert!(alone.user_data && alone.reuse_data_root.is_none() && !alone.clear_data);
        for extra in [
            &["--user-data", "--reuse-data-root", "/tmp/dir"][..],
            &["--user-data", "--clear-data"][..],
            &[
                "--user-data",
                "--clear-data",
                "--reuse-data-root",
                "/tmp/dir",
            ][..],
            &["--user-data", "--scenario"][..],
        ] {
            match parse(extra) {
                Err(e) => assert_eq!(
                    e.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{extra:?}"
                ),
                Ok(_) => panic!("{extra:?} must not parse"),
            }
        }
    }

    /// Two runs of one row get two dirs; the first run's file stays. Files and non-numbered names (a pre-numbering run's `transcript.log`, `shots`) do not count.
    #[test]
    fn a_rerun_of_a_row_keeps_the_earlier_run() {
        let row = std::env::temp_dir().join(format!("atl-run-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&row);
        std::fs::create_dir_all(row.join("shots")).unwrap();
        std::fs::write(row.join("transcript.log"), "old").unwrap();
        let first = next_run_dir(&row).unwrap();
        assert_eq!(first, row.join("1"));
        std::fs::write(first.join("shot.png"), "x").unwrap();
        std::fs::create_dir(row.join("7")).unwrap();
        assert_eq!(next_run_dir(&row).unwrap(), row.join("8"));
        assert!(first.join("shot.png").exists());
        std::fs::remove_dir_all(&row).unwrap();
    }

    /// An APK path names its row by its file stem; `join` with the path itself would replace the log dir (the run then fails "creating <apk>: File exists").
    #[test]
    fn a_path_target_gets_a_row_under_the_log_dir() {
        let out = Path::new("/out/remote");
        let logs = out.join(remote::REMOTE_DIR).join("laptop_local/run-apk");
        let row = remote_row_logs(out, "laptop_local", "/home/u/apks/Unciv 1288.apk");
        assert_eq!(row, logs.join("apk-unciv-1288"));
        assert_eq!(
            remote_row_logs(out, "laptop_local", "fossify-math"),
            logs.join("fossify-math")
        );
    }

    /// The agent's log (its proxy's tier line among it) comes back with the run's logs.
    #[test]
    fn an_agent_log_comes_back_with_the_run() {
        let work = std::env::temp_dir().join(format!("atl-agent-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        let run = Run {
            root: work.join("root"),
            scratch: work.join("scratch"),
            launch: None,
            packages: vec![],
            shell: None,
            log_tags: String::new(),
        };
        std::fs::create_dir_all(&run.scratch).unwrap();
        let line = "idle inhibit: held on the window surface";
        std::fs::write(
            run.scratch.join(remote::AGENT_LOG),
            format!("drive: 1\n{line}\n"),
        )
        .unwrap();
        let to = work.join("1");
        copy_logs(&run, &to).unwrap();
        let back = std::fs::read_to_string(to.join(remote::AGENT_LOG)).unwrap();
        assert!(back.lines().any(|l| l == line), "{back}");
        std::fs::remove_dir_all(&work).unwrap();
    }

    /// Every print_summary block is forwarded (API, prop, a future family); other atld lines are not.
    #[test]
    fn summary_lines_of_every_family() {
        for yes in [
            "atld: summary 3 keys",
            "atld: prop-summary 173 keys",
            "atld: prop-summary prop:miss apex.all.ready x>=8 +0.000s",
            "atld: fs-summary 1 keys",
        ] {
            assert!(is_summary_line(yes), "{yes}");
        }
        for no in [
            "atld: control: /x/control.sock",
            "atld: summaryx 1",
            "run-apk: atld: summary 1",
        ] {
            assert!(!is_summary_line(no), "{no}");
        }
    }

    /// Per-window fps: 121x175 windows 45 and 44 frames in 1 s, and 46 frames in 2 s (23.0) -> mean (45+44+23)/3 = 37.3, min 23.0, p5 rank ceil(0.15)=1 -> 23.0.
    /// 447x745: 9 and 8 frames in 1 s -> mean 8.5, min 8.0, p5 rank ceil(0.1)=1 -> 8.0.
    /// A line without `buffer=` or without `elapsed_us=` is skipped (the 2.7 s line would add a 100-frame window if it were not).
    #[test]
    fn fps_summary_per_buffer_size() {
        let app = "\
1.0 INFO composer: fps presented=45 taken=46 buffer=121x175 window=480x800 elapsed_us=1000000
2.0 INFO composer: fps presented=44 taken=44 buffer=121x175 window=480x800 elapsed_us=1000000
2.5 INFO composer: fps presented=7
2.7 INFO composer: fps presented=100 taken=100 buffer=121x175 window=480x800
3.0 INFO composer: fps presented=9 taken=9 buffer=447x745 window=480x800 elapsed_us=1000000
4.0 INFO composer: fps presented=46 taken=46 buffer=121x175 window=480x800 elapsed_us=2000000
5.0 INFO composer: fps presented=8 taken=8 buffer=447x745 window=480x800 elapsed_us=1000000
";
        assert_eq!(
            fps_summary(app),
            [
                "fps buffer=121x175 seconds=3 mean=37.3 min=23.0 p5=23.0",
                "fps buffer=447x745 seconds=2 mean=8.5 min=8.0 p5=8.0",
            ]
        );
        // the five rated windows: (45 + 44 + 9 + 23 + 8) / 5
        assert!((fps_mean(app).expect("rated") - 25.8).abs() < 1e-9);
    }

    /// Counters 10 s apart. QiLai's blanked desktop: 66 scenes, 10 taken -> 1.0 shown, 6.6 produced, flagged. sifive: 80 of 81 taken -> 8.0 and 8.1, no flag.
    /// Half dropped is not a majority: no flag; a refused take was not shown and tips it. An interval without a new scene (100 s idle) is in neither rate.
    #[test]
    fn shown_summary_flags_a_display_that_drops_most_frames() {
        let line = |s: u64, taken: u64, dropped: u64, refused: u64| {
            format!(
                "{s}.000 INFO composer: counters ticks=9 scenes={} scenes_taken={taken} scenes_dropped={dropped} presents_refused={refused}\n",
                taken + dropped
            )
        };
        let run = |rows: &[(u64, u64, u64, u64)]| {
            let app: String = rows.iter().map(|&(s, t, d, r)| line(s, t, d, r)).collect();
            shown_summary(&app)
        };
        let blanked = run(&[(100, 0, 0, 0), (110, 10, 56, 0)]).unwrap();
        assert!(
            blanked.starts_with(
                "fps shown=1.0 produced=6.6 frames shown=10 of 66 SHOWN FAR BELOW PRODUCED"
            ),
            "{blanked}"
        );
        assert_eq!(
            run(&[(100, 0, 0, 0), (110, 80, 1, 0)]).unwrap(),
            "fps shown=8.0 produced=8.1 frames shown=80 of 81"
        );
        assert_eq!(
            run(&[(100, 0, 0, 0), (110, 40, 40, 0)]).unwrap(),
            "fps shown=4.0 produced=8.0 frames shown=40 of 80"
        );
        assert!(
            run(&[(100, 0, 0, 0), (110, 40, 40, 1)])
                .unwrap()
                .contains("shown=39 of 80 SHOWN FAR BELOW")
        );
        assert_eq!(
            run(&[
                (100, 0, 0, 0),
                (110, 80, 0, 0),
                (210, 80, 0, 0),
                (220, 160, 0, 0)
            ])
            .unwrap(),
            "fps shown=8.0 produced=8.0 frames shown=160 of 160"
        );
        // no window took or dropped a scene (headless), and no counters at all
        assert_eq!(run(&[(100, 0, 0, 0), (110, 0, 0, 0)]), None);
        assert_eq!(shown_summary(""), None);
    }

    /// `--headless` takes only the run's own labwc: a target without one is refused, never put on the session; without the flag every display that shows the window is fine.
    #[test]
    fn headless_run_apk_refuses_another_display() {
        use remote::Display;
        assert!(check_display(true, Display::NestedHeadless, "").is_ok());
        let err = check_display(true, Display::Session, "the session").unwrap_err();
        assert!(
            format!("{err}").contains("no labwc") && format!("{err}").contains("the session"),
            "{err}"
        );
        assert!(check_display(false, Display::NestedX11, "").is_ok());
        assert!(check_display(false, Display::Headless, "").is_err());
    }

    /// The sifive case: 3 frames at 0, 499, 998 ms close at 1497 ms; the old line said `presented=3`. fps = 3 / 1.497 s = 1000 / 499.
    #[test]
    fn window_fps_divides_by_elapsed() {
        let line = "1.5 INFO composer: fps presented=3 taken=3 buffer=447x745 window=480x800 elapsed_us=1497000";
        assert!((window_fps(line).expect("rated") - 1000.0 / 499.0).abs() < 1e-9);
        assert_eq!(
            window_fps("composer: fps presented=2 taken=2 buffer=1x1 window=1x1"),
            None
        );
        assert_eq!(
            window_fps("composer: fps presented=2 taken=2 buffer=1x1 window=1x1 elapsed_us=0"),
            None
        );
    }

    fn abis(list: &[(&str, &str)]) -> Vec<SupportedAbi> {
        list.iter()
            .map(|(abi, isa)| SupportedAbi {
                abi: (*abi).into(),
                isa: (*isa).into(),
            })
            .collect()
    }

    #[test]
    fn the_most_preferred_device_abi_wins_whatever_the_entry_order() {
        let s = abis(&[("x86_64", "x86_64"), ("x86", "x86"), ("arm64-v8a", "arm64")]);
        let entries = [
            "classes.dex",
            "lib/arm64-v8a/libg.so",
            "lib/x86/libg.so",
            "lib/mips/libg.so",
        ];
        assert_eq!(find_supported_abi(entries, &s), Some(1));
    }

    #[test]
    fn only_direct_so_entries_count() {
        let s = abis(&[("x86_64", "x86_64")]);
        for e in [
            "lib/x86_64/sub/libg.so",
            "lib/x86_64/readme.txt",
            "lib/x86_64/",
            "assets/lib/x86_64/libg.so",
            "lib//libg.so",
        ] {
            assert_eq!(find_supported_abi([e], &s), None, "{e}");
        }
    }

    /// No attempt, no red: an APK that ships lib/arm64 and never loads it is valid on Android. Another package's loads, delivered or failed, are not this app's attempt.
    #[test]
    fn delivery_is_not_judged_without_a_load_attempt() {
        let pkg = "com.example.notes";
        let arm64 = &abis(&[("arm64-v8a", "arm64")])[0];
        let other = "atl-native-bridge: loaded /data/app/com.example.other/lib/arm64/libx.so into the guest\natl-native-bridge: load /data/app/com.example.other/lib/arm64/libx.so failed: cannot open\n";
        assert!(check_delivery(Some(arm64), pkg, "").is_ok());
        assert!(check_delivery(Some(arm64), pkg, "AtlTest: onCreate reached\n").is_ok());
        assert!(check_delivery(Some(arm64), pkg, other).is_ok());
        // a host-ISA app has nothing to deliver
        assert!(check_delivery(None, pkg, other).is_ok());
    }

    /// Delivered: the load line the bridge prints for CTR's arm64 libctro (measured 2026-11-12).
    #[test]
    fn delivery_passes_when_the_foreign_library_loads() {
        let pkg = "com.zeptolab.ctr.ads";
        let app = "atl-native-bridge: loaded /data/app/com.zeptolab.ctr.ads/lib/arm64/libctro.so into the guest\n";
        let arm64 = &abis(&[("arm64-v8a", "arm64")])[0];
        assert!(check_delivery(Some(arm64), pkg, app).is_ok());
    }

    /// Attempt without delivery is red: the guest refused the app's own library (the failure line), the app loaded another ISA's library of it, or an arm64 library is offered as riscv64.
    #[test]
    fn delivery_reds_an_attempt_without_delivery() {
        let pkg = "com.zeptolab.ctr.ads";
        let arm64 = &abis(&[("arm64-v8a", "arm64")])[0];
        let riscv64 = &abis(&[("riscv64", "riscv64")])[0];
        let failed = "atl-native-bridge: load /data/app/com.zeptolab.ctr.ads/lib/arm64/libctro.so failed: guest dlopen /data/app/com.zeptolab.ctr.ads/lib/arm64/libctro.so: cannot open\n";
        let other_isa = "atl-native-bridge: loaded /data/app/com.zeptolab.ctr.ads/lib/arm/libctro.so into the guest\n";
        let arm64_loaded = "atl-native-bridge: loaded /data/app/com.zeptolab.ctr.ads/lib/arm64/libctro.so into the guest\n";
        assert!(check_delivery(Some(arm64), pkg, failed).is_err());
        assert!(check_delivery(Some(arm64), pkg, other_isa).is_err());
        assert!(check_delivery(Some(riscv64), pkg, arm64_loaded).is_err());
    }

    /// The load line of an extractNativeLibs=false app: ART passes the zip entry path (bionic `kZipFileSeparator`), the entry dir named by the ABI, not the ISA.
    /// The failure line of the same entry (check_mappable refuses a compressed entry) is an attempt that delivered nothing.
    #[test]
    fn delivery_from_an_apk_entry_names_the_abi() {
        let pkg = "jp.co.ponos.battlecatstw";
        let entry = format!(
            "{DATA_APP}/jp.co.ponos.battlecatstw/split_config.arm64_v8a.apk!/lib/arm64-v8a/libnative-lib.so"
        );
        let app = format!("atl-native-bridge: loaded {entry} into the guest\n");
        let failed = format!(
            "atl-native-bridge: load {entry} failed: /data/app/jp.co.ponos.battlecatstw/split_config.arm64_v8a.apk: entry lib/arm64-v8a/libnative-lib.so is compressed (Deflated); bionic maps only stored entries\n"
        );
        let arm64 = &abis(&[("arm64-v8a", "arm64")])[0];
        let armv7 = &abis(&[("armeabi-v7a", "arm")])[0];
        assert!(check_delivery(Some(arm64), pkg, &app).is_ok());
        assert!(check_delivery(Some(arm64), pkg, &failed).is_err());
        assert!(check_delivery(Some(armv7), pkg, &app).is_err());
        // another package's APK is neither this app's delivery nor its attempt
        assert!(check_delivery(Some(arm64), "com.other", &app).is_ok());
    }

    /// Lines as atld prints them (atld main.rs `run`): a GPU desktop, its display tier, the trial tier, and WSLg's vgem-only devices.
    #[test]
    fn render_path_check_reds_an_offer_not_taken() {
        let app = "libEGL_atl: buffer tier readback (x)\n";
        let taken = "atld: gpu-render: path dxgkrnl (renderer D3D12 (GPU), OpenGL ES 3.1 Mesa)\n";
        assert!(
            render_path_check(taken, app)
                .unwrap()
                .contains("buffer tier readback")
        );
        let none = "atld: gpu-render: path baseline (no kernel render path offered)\n";
        assert!(render_path_check(none, app).is_ok());
        assert!(render_path_check("", app).is_ok());
        // what --break-render-path leaves: the candidate's probe failed
        let broken = "atld: gpu-render: path baseline (dxgkrnl: probe exited exit status: 1: gpu-renderer: FAIL eglInitialize)\n";
        assert!(render_path_check(broken, app).is_err());
    }

    #[test]
    fn display_node_check_reds_a_lost_node() {
        let probe = "atld: gpu-probe: devices [\"/dev/dri/card0\", \"/dev/dri/renderD128\"]\n";
        let display = "atld: gpu: node /dev/dri/renderD128 (display, renderer Mesa Intel(R) Graphics (LNL))\n";
        let trial = "atld: gpu: display reports no node (renderer llvmpipe); allocator node /dev/dri/renderD128 by trial\n";
        assert!(display_node_check(&format!("{probe}{display}")).is_ok());
        let e = display_node_check(&format!("{probe}{trial}")).unwrap_err();
        assert!(e.contains("reported none"), "{e}");
        // no render node shown to the probe: the trial tier is the display's real answer
        assert!(
            display_node_check(&format!(
                "atld: gpu-probe: devices [\"/dev/dri/card0\"]\n{trial}"
            ))
            .is_ok()
        );
        assert!(display_node_check(probe).is_err());
    }

    const RESUME: &str =
        "services: activity resumed org.x.Main at=100.000\nservices: activity settled at=100.001\n";
    const PRESENT: &str = "100.900 D atl-composer: ui: present n=1 time_ns=1\n";
    const FPS_AT_RESUME: &str =
        "100.000 I composer: fps presented=3 taken=5 buffer=447x745 window=480x800\n";
    const FPS_AFTER_RESUME: &str =
        "101.100 I composer: fps presented=4 taken=6 buffer=447x745 window=480x800\n";
    const MAIN_WINDOW: &str = "services: window add org.x/org.x.Main type 1 attrs -1x-1 gravity 0x11 at 0,0 flags 0x0 dim 0 surface_insets Rect { left: 0, top: 0, right: 0, bottom: 0 } task 0,0 480x800\n";
    const DIALOG_WINDOWS: &str = "\
services: window add org.x/org.x.Main type 2 attrs -2x-2 gravity 0x11 at 0,0 flags 0x820002 dim 0.6 surface_insets Rect { left: 0, top: 0, right: 0, bottom: 0 } task 0,0 480x800\n\
services: window add org.x/org.x.Consent type 2 attrs -2x-2 gravity 0x11 at 0,0 flags 0x820002 dim 0.6 surface_insets Rect { left: 0, top: 0, right: 0, bottom: 0 } task 0,0 480x800\n";

    // Break: no floor (1 frame passes), or a floor one higher than its cadence gives (2 frames would fail).
    #[test]
    fn judge_fails_below_the_liveness_floor() {
        let err = judged_2hz(&fps_windows(2, 1), 2).unwrap_err();
        assert!(
            err.contains("1 reported by fps") && err.contains(">= 2 required"),
            "{err}"
        );
    }

    // Break: exclude a window stamped exactly at resume, or require one frame more than the floor.
    #[test]
    fn judge_passes_at_the_liveness_floor_including_the_resume_stamp() {
        let app = "100.000 I composer: fps presented=2 taken=2 buffer=447x745 window=480x800 elapsed_us=1000000\n";
        let ok = judged_2hz(app, 2).unwrap();
        assert!(
            ok.contains("frames in the watch >= 2") && ok.contains("2 reported by fps"),
            "{ok}"
        );
    }

    // Break: take one window only (3 + 4 frames in two windows make 7).
    #[test]
    fn judge_sums_fps_windows_after_the_last_resume() {
        let app = format!("{FPS_AT_RESUME}{FPS_AFTER_RESUME}");
        let ok = judged_2hz(&app, 2).unwrap();
        assert!(ok.contains("7 reported by fps"), "{ok}");
    }

    // Break: include the windows of the earlier resume (4 + 3 = 7 reported, not 3).
    #[test]
    fn judge_excludes_fps_before_the_last_resume() {
        let services = format!("services: activity resumed org.x.Splash at=99.000\n{RESUME}");
        let earlier = FPS_AFTER_RESUME.replace("101.100", "99.999");
        let app = format!("{earlier}{FPS_AT_RESUME}");
        let ok = judge(&services, &app, true, false, 2_000, None, Some(2)).unwrap();
        assert!(ok.contains("3 reported by fps"), "{ok}");
    }

    /// A composer counters line at `t` s: the window's takes and the composer's unpainted latches so far.
    fn counters_at(t: f64, taken: u64, unpainted: u64) -> String {
        format!(
            "{t:.3}  INFO composer: counters ticks=1 latches=1 scenes_taken={taken} latches_unpainted={unpainted} scenes_dropped=0 presents_refused=0\n"
        )
    }

    /// The app finished an input at `t` s and handled it (atl-composer input/mod.rs `input: finished seq N handled B`).
    fn accepted_at(t: f64) -> String {
        format!("{t:.3} D atl-composer: input: finished seq 1 handled true\n")
    }

    /// The window takes nothing after the last accepted input while the composer latches unpainted for FROZEN_MS: red, though a frame came before (the freeze the run saw as ok for 9 min).
    #[test]
    fn a_window_frozen_after_the_last_input_is_red() {
        let mut app = format!(
            "{PRESENT}{}{}",
            counters_at(100.9, 3, 0),
            accepted_at(101.5)
        );
        for i in 1..=10u64 {
            app.push_str(&counters_at(101.5 + i as f64, 3, i));
        }
        let err = judge(RESUME, &app, true, false, 20_000, None, None).unwrap_err();
        assert!(
            err.contains("window stopped presenting after 102.500"),
            "{err}"
        );
        assert!(
            err.contains("latches_unpainted +5, scenes_taken +0 over the last 5 s"),
            "{err}"
        );
    }

    /// Takes after the last accepted input restart the count: the window that takes is not frozen, though the composer latched unpainted in between.
    #[test]
    fn a_window_that_takes_after_the_input_is_not_red() {
        let mut app = format!(
            "{PRESENT}{}{}",
            counters_at(100.9, 3, 0),
            accepted_at(101.5)
        );
        for i in 1..=10u64 {
            app.push_str(&counters_at(101.5 + i as f64, 3 + i, i));
        }
        let ok = judge(RESUME, &app, true, false, 20_000, None, None);
        assert!(ok.is_ok(), "{ok:?}");
    }

    /// A freeze of 3 s (under FROZEN_MS) is not red: the take that follows it restarts the count.
    #[test]
    fn a_freeze_shorter_than_the_threshold_is_not_red() {
        let mut app = format!(
            "{PRESENT}{}{}",
            counters_at(100.9, 3, 0),
            accepted_at(101.5)
        );
        for (i, taken, unpainted) in [
            (1u64, 3u64, 1u64),
            (2, 3, 2),
            (3, 3, 3),
            (4, 3, 4),
            (5, 4, 4),
            (6, 5, 4),
        ] {
            app.push_str(&counters_at(101.5 + i as f64, taken, unpainted));
        }
        let ok = judge(RESUME, &app, true, false, 20_000, None, None);
        assert!(ok.is_ok(), "{ok:?}");
    }

    /// The rule starts at the last accepted input: a freeze before it is not judged here.
    #[test]
    fn a_freeze_before_the_last_input_is_not_red() {
        let mut app = format!("{PRESENT}{}", counters_at(100.9, 3, 0));
        for i in 1..=6u64 {
            app.push_str(&counters_at(101.5 + i as f64, 3, i));
        }
        app.push_str(&accepted_at(108.2));
        for i in 0..3u64 {
            app.push_str(&counters_at(108.5 + i as f64, 4 + i, 6));
        }
        let ok = judge(RESUME, &app, true, false, 20_000, None, None);
        assert!(ok.is_ok(), "{ok:?}");
    }

    // Break: fall back to a present report for a row that requires fps windows.
    #[test]
    fn judge_requires_fps_lines_when_liveness_is_set() {
        let err = judged_2hz(PRESENT, 2).unwrap_err();
        assert!(
            err.contains("no fps lines")
                && err.contains("0 reported by fps")
                && err.contains(">= 2 required"),
            "{err}"
        );
    }

    // Break: require fps for an unconfigured row, or omit the status from the printed verdict.
    #[test]
    fn verdict_says_frames_not_judged_without_cadence() {
        let outcome = judge(RESUME, PRESENT, true, false, 2_000, None, None);
        let line = verdict_line(&outcome, RESUME, None);
        assert!(
            line.starts_with("run-apk: ok ") && line.ends_with("frames not judged"),
            "{line}"
        );
    }

    // Break: count report lines (a present line and two fps windows: 3) instead of the frames the windows hold (7).
    #[test]
    fn verdict_counts_frames_not_report_lines() {
        let app = format!("{PRESENT}{FPS_AT_RESUME}{FPS_AFTER_RESUME}");
        let ok = judge(RESUME, &app, true, false, 2_000, None, None).unwrap();
        assert!(ok.contains("7 frame(s) presented after it"), "{ok}");
    }

    /// `windows` one-second composer windows after RESUME (stamped from 101 s), `frames` presented in all, spread evenly: the fps lines the floor sums.
    fn fps_windows(windows: u64, frames: u64) -> String {
        (0..windows)
            .map(|i| (101 + i, frames / windows + u64::from(i < frames % windows)))
            .filter(|&(_, presented)| presented > 0)
            .map(|(stamp, presented)| {
                format!("{stamp}.000 I composer: fps presented={presented} taken={presented} buffer=562x900 window=480x800 elapsed_us=1000000\n")
            })
            .collect()
    }

    /// `judge` over a `secs` watch of a 2 Hz row: its liveness floor is `secs` frames.
    fn judged_2hz(app: &str, secs: u64) -> Result<String, String> {
        judge(RESUME, app, true, false, secs * 1_000, None, Some(2))
    }

    // Break: a floor fixed in frames (120 at every watch), or a floor judged with `<=` (fails at the floor itself).
    #[test]
    fn judge_floor_scales_with_the_watch() {
        for (secs, floor) in [(120, 120), (60, 60), (2, 2)] {
            let short = judged_2hz(&fps_windows(secs, floor - 1), secs).unwrap_err();
            assert!(
                short.contains(&format!(">= {floor} required: {} reported", floor - 1)),
                "{short}"
            );
            let at = judged_2hz(&fps_windows(secs, floor), secs).unwrap();
            assert!(
                at.contains(&format!("frames in the watch >= {floor} (")),
                "{at}"
            );
        }
    }

    // Break: a floor of the whole watch (240 frames at 2 Hz over 120 s), which fails a run silent for its second half.
    #[test]
    fn judge_a_stall_of_half_the_watch_passes() {
        // 120 s watch at 2 Hz: 60 s presenting (2 frames a window) is 120 frames, the floor; 59 s is 118
        let half = judged_2hz(&fps_windows(60, 120), 120);
        assert!(half.is_ok(), "{half:?}");
        let short = judged_2hz(&fps_windows(59, 118), 120).unwrap_err();
        assert!(short.contains(">= 120 required: 118 reported"), "{short}");
    }

    // Break: round down (1 Hz over 3 s is 1.5 frames: 2), or drop the half (2 Hz over 120 s is 240 frames: 120).
    #[test]
    fn liveness_floor_is_half_the_cadence_frames_rounded_up() {
        assert_eq!(liveness_floor(2, 120_000), 120);
        assert_eq!(liveness_floor(2, 60_000), 60);
        assert_eq!(liveness_floor(2, 2_000), 2);
        assert_eq!(liveness_floor(1, 3_000), 2);
        assert_eq!(liveness_floor(3, 1_000), 2);
    }

    // Break: stop at the first type-2 add, deduplicate by package, or omit the note on failure.
    #[test]
    fn verdict_lists_two_dialog_adds_on_pass_and_failure() {
        let services = format!("{RESUME}{MAIN_WINDOW}{DIALOG_WINDOWS}");
        for (outcome, prefix) in [
            (Ok("settled".to_owned()), "run-apk: ok settled"),
            (
                Err("ended before".to_owned()),
                "run-apk: FAILED ended before",
            ),
        ] {
            let line = verdict_line(&outcome, &services, None);
            assert!(line.starts_with(prefix), "{line}");
            assert!(
                line.ends_with("dialog windows added: 2 (org.x/org.x.Main, org.x/org.x.Consent)"),
                "{line}"
            );
        }
    }

    // Break: treat every window add as a dialog.
    #[test]
    fn verdict_ignores_type_1_window_adds() {
        let line = verdict_line(&Ok("settled".to_owned()), MAIN_WINDOW, None);
        assert_eq!(line, "run-apk: ok settled; frames not judged");
    }

    /// Composer counters, fps and paint lines of three red runs and of one run cut at its first present (testdata/present-count: the lines as window-tiled.log keeps them).
    const RED_RUN_LAND: &str = include_str!("../testdata/present-count/red-land-q260.log");
    const RED_RUN_D21_A: &str = include_str!("../testdata/present-count/red-d21-034250.log");
    const RED_RUN_D21_B: &str = include_str!("../testdata/present-count/red-d21-035821.log");
    const ONE_PRESENT_RUN: &str =
        include_str!("../testdata/present-count/one-present-land-q260.log");

    /// The red runs' last counters line says `scenes_taken=3 presents_refused=0`: expected 3 is that log text. The old max-of-two read `fps presented=1` there; a sum of the counters lines would give 5.
    #[test]
    fn presented_total_reads_the_last_counters_line() {
        for log in [RED_RUN_LAND, RED_RUN_D21_A, RED_RUN_D21_B] {
            assert_eq!(presented_total(log), 3);
        }
        // a run cut at its first present: its last counters line says `scenes_taken=1 presents_refused=0`
        assert_eq!(presented_total(ONE_PRESENT_RUN), 1);
    }

    /// `taken` counts every scene the window took, `presents_refused` the ones it could not present: presented = taken - refused (mailbox.rs `take`, `refused`).
    #[test]
    fn presented_total_is_taken_minus_refused() {
        let line = "1.0  INFO composer: counters ticks=3 scenes_taken=5 scenes_dropped=0 presents_refused=2\n";
        assert_eq!(presented_total(line), 3);
    }

    /// Debug `n=` present lines and fps windows are not counted: with no counters line the total is 0.
    #[test]
    fn presented_total_ignores_the_sampled_and_window_lines() {
        let other = "1 D atl-composer: ui: present n=8 time_ns=8\n\
                     2 I composer: fps presented=11 taken=11 buffer=1x1 window=1x1 elapsed_us=1000000\n";
        assert_eq!(presented_total(other), 0);
        assert_eq!(presented_total(""), 0);
    }

    /// The laptop session's shape (ri-laptop1, 2026-12-05): an activity resumed after the last sampled present line, its one frame only in the counters (187 -> 188 taken, none refused).
    #[test]
    fn a_frame_seen_only_in_the_counters_is_presented() {
        let line = |s: &str, taken: u64, refused: u64| {
            format!(
                "{s} I composer: counters ticks=1 scenes_taken={taken} presents_refused={refused}\n"
            )
        };
        let resume = 101_000;
        let quiet = line("100.000", 187, 0) + &line("102.000", 187, 0);
        assert!(!presented_after(&quiet, resume));
        assert!(presented_after(
            &(quiet.clone() + &line("103.000", 188, 0)),
            resume
        ));
        // a rise across the resume may be a scene taken before it
        assert!(!presented_after(
            &(line("100.000", 186, 0) + &line("102.000", 187, 0)),
            resume
        ));
        // a refused present is no frame: taken - refused stays 187
        assert!(!presented_after(
            &(quiet + &line("103.000", 188, 1)),
            resume
        ));
    }

    #[test]
    fn judge_passes_a_resumed_presenting_app() {
        let app = format!("100.500 I tag: onCreate\n{PRESENT}");
        assert!(judge(RESUME, &app, true, false, 2_000, None, None).is_ok());
    }

    #[test]
    fn judge_fails_each_missing_or_broken_part() {
        let err = |services: &str, app: &str, complete: bool, atld_exited: bool| {
            judge(services, app, complete, atld_exited, 2_000, None, None).unwrap_err()
        };
        assert!(err("", PRESENT, true, false).contains("no activity resumed"));
        assert!(err(RESUME, "100.500 I tag: x\n", true, false).contains("no frame presented"));
        let crashed = format!("{PRESENT}100.700 E AndroidRuntime: FATAL EXCEPTION: main\n");
        assert!(err(RESUME, &crashed, true, false).contains("FATAL EXCEPTION"));
        assert!(err(RESUME, PRESENT, true, true).contains("the run ended inside"));
        assert!(err(RESUME, PRESENT, false, false).contains("ended before"));
        let pending = "services: activity resumed org.x.Main at=100.000\nservices: activity unsettled at=100.500\n";
        assert!(err(pending, PRESENT, true, false).contains("not settled"));
    }

    /// The shape of the r5 hold run: Splash resumes and presents, Main resumes 39 s later and dies 67 ms after that. Splash's watch is long over by then; the verdict is about Main.
    #[test]
    fn judge_checks_the_last_resumed_activity_of_the_hold_run() {
        let services = "services: activity resumed org.fossify.math.activities.SplashActivity at=1793887559.475\n\
                        services: activity unsettled at=1793887559.600\n\
                        services: activity resumed org.fossify.math.activities.MainActivity at=1793887598.643\n\
                        services: activity settled at=1793887598.644\n";
        let app = "1793887559.900 D atl-composer: ui: present n=1 time_ns=1\n\
                   1793887598.710 E AndroidRuntime: FATAL EXCEPTION: main\n";
        let err = judge(services, app, true, false, 2_000, None, None).unwrap_err();
        assert!(
            err.contains("FATAL EXCEPTION") && err.contains("MainActivity"),
            "{err}"
        );
    }

    /// A second activity that starts after the first watch and presents nothing is not a pass: the verdict is about it, and it has no frame.
    #[test]
    fn judge_refuses_a_second_activity_without_a_frame() {
        let services = "services: activity resumed org.x.Splash at=100.000\n\
                        services: activity unsettled at=103.000\n\
                        services: activity resumed org.x.Main at=103.500\n\
                        services: activity settled at=103.501\n";
        let err = judge(services, PRESENT, true, false, 2_000, None, None).unwrap_err();
        assert!(err.contains("no frame presented after org.x.Main"), "{err}");
    }

    /// The tr-try5 shape: the composer latched buffers and published scenes the window never took. The failure names those counts, so it reads as "the window took none", not "the app drew none".
    #[test]
    fn no_frame_failure_names_the_composer_scene_counts() {
        let app = "100.900  INFO composer: counters ticks=9 buffers_acquired=90159 scenes=90163 scenes_taken=0 scenes_dropped=90161 presents_refused=0\n";
        let err = judge(RESUME, app, true, false, 2_000, None, None).unwrap_err();
        assert!(
            err.contains("buffers_acquired=90159 scenes=90163 scenes_taken=0 scenes_dropped=90161"),
            "{err}"
        );
        let err = judge(RESUME, "100.500 I tag: x\n", true, false, 2_000, None, None).unwrap_err();
        assert!(err.contains("no `composer: counters` line"), "{err}");
    }

    #[test]
    fn script_waits_are_summed() {
        assert_eq!(script_wait_ms("wait:6000 down:1,2 up:1,2 wait:2500"), 8500);
        assert_eq!(script_wait_ms("down:1,2 wait:x"), 0);
    }

    #[test]
    fn judge_ignores_a_fault_after_the_watch() {
        let app = format!("{PRESENT}102.500 E AndroidRuntime: FATAL EXCEPTION: main\n");
        assert!(judge(RESUME, &app, true, false, 2_000, None, None).is_ok());
    }

    /// A remote run's watch is complete when the target's end came `watch_ms` after the resume (both on the target's clock): RESUME's resume is at 100 000 ms, so a 2 s watch is over at 102 000 ms.
    #[test]
    fn remote_watch_is_complete_at_the_target_end_after_the_watch() {
        assert!(watch_complete(RESUME, 2_000, 102_000));
        assert!(!watch_complete(RESUME, 2_000, 101_999));
        assert!(!watch_complete("", 2_000, 200_000));
    }

    /// timeout(1) exit codes: 124 when the limit ends the command, 137 when its KILL does; any other status is atld's own end.
    #[test]
    fn timeout_codes_mean_the_limit_ended_atld() {
        assert!(stopped_at_limit(124));
        assert!(stopped_at_limit(137));
        assert!(!stopped_at_limit(0));
        assert!(!stopped_at_limit(1));
    }

    /// The remote verdict is run-apk's: a run whose end came before the watch's end fails as "ended before", one whose end is past it passes.
    #[test]
    fn remote_end_is_judged_on_the_watch_it_reached() {
        let ending = |end_ms| Ending {
            complete: watch_complete(RESUME, 2_000, end_ms),
            atld_exited: false,
            end_ms,
            app_end: None,
        };
        assert!(judge_ending(RESUME, PRESENT, &ending(102_000), 2_000, false, None).is_ok());
        let err = judge_ending(RESUME, PRESENT, &ending(101_000), 2_000, false, None).unwrap_err();
        assert!(err.contains("ended before"), "{err}");
    }

    /// A run that ended early, atld gone by itself (the play sessions' shapes, play-session.md sessions 3-4), judged as run-apk judges it: the watch is the --hold's 14400 s.
    fn ended_run(services: &str, app: &str, atld_log: &str) -> Result<String, String> {
        let ending = Ending {
            complete: false,
            atld_exited: true,
            end_ms: 0,
            app_end: app_end(services, atld_log),
        };
        judge_ending(services, app, &ending, 14_400_000, false, None)
    }

    const AB2_UP: &str = "services: activity resumed com.rovio.abba.vkquality.VkQualityActivity at=1794924856.299\n\
                          services: activity settled at=1794924856.299\n";
    const AB2_PRESENT: &str = "1794924857.000 D atl-composer: ui: present n=1 time_ns=1\n";

    /// AB2 (session 4, s4-ab2b): the maintainer closed the window, the services killed the app after the removal; FAILED as an early end before, now ok.
    #[test]
    fn a_closed_window_is_a_normal_end() {
        let services = format!(
            "{AB2_UP}services: removeTask task 1 of uid 10002\n\
             services: activity remove task 1 wait=true at=1794925013.410\n\
             services: task 1 removed: killing com.rovio.baba pids [89975] at=1794925014.411\n\
             services: activity settled at=1794925014.540\n\
             services: process com.rovio.baba (pid 89975) died\n\
             services: last app process ended: pid 89975 finished at=1794925014.600\n"
        );
        let atld = "atld: process 89975 ended: exit status: 137 (signal 9)\n";
        let ok = ended_run(&services, AB2_PRESENT, atld).expect("a close is a normal end");
        assert!(ok.ends_with("ended: window closed"), "{ok}");
    }

    /// Battle Cats TW (session 4, s4-bctw2): after the close the app's onDestroy kills its own process (`Sending signal ... SIG: 9`); FAILED `the process was killed` before, now ok.
    #[test]
    fn a_self_kill_after_the_close_is_no_fault() {
        let services = "services: activity resumed jp.co.ponos.battlecats.MyActivity at=1794927342.607\n\
                        services: activity settled at=1794927342.607\n\
                        services: removeTask task 1 of uid 10002\n\
                        services: activity settled at=1794927510.346\n\
                        services: process jp.co.ponos.battlecatstw (pid 89339) died\n\
                        services: last app process ended: pid 89339 finished at=1794927510.450\n";
        let app = "1794927343.000 D atl-composer: ui: present n=1 time_ns=1\n\
                   1794927510.398 I liblog/Process: Sending signal. PID: 2 SIG: 9\n";
        let atld = "atld: process 89339 ended: exit status: 137 (signal 9)\n";
        let ok = ended_run(services, app, atld).expect("a self-kill after finish is no crash");
        assert!(ok.ends_with("ended: window closed"), "{ok}");
        // without the services' line (the old log), the same app log is the old FAILED
        let old = services.replace(
            "services: last app process ended: pid 89339 finished at=1794927510.450\n",
            "",
        );
        assert!(
            ended_run(&old, app, atld)
                .unwrap_err()
                .contains("the process was killed")
        );
    }

    /// atld ending on its own during setup (no services log yet): its exit status and its log's last 40 lines are shown; after a resume, or when this run stopped atld, nothing.
    #[test]
    fn atld_exiting_during_setup_shows_its_status_and_log_tail() {
        let atld: String = (1..=41)
            .map(|n| format!("atld: setup step {n}\n"))
            .collect();
        let shown = atld_setup_exit("", &atld, Some("exit status: 1")).expect("shown");
        assert!(
            shown.starts_with("run-apk: atld exited before any activity resumed: exit status: 1\n"),
            "{shown}"
        );
        assert!(shown.contains("atld: setup step 2\n"), "{shown}");
        assert!(shown.ends_with("atld: setup step 41"), "{shown}");
        assert!(!shown.contains("atld: setup step 1\n"), "{shown}");
        let resumed = "services: activity resumed org.x.Main at=100.000\n";
        assert_eq!(
            atld_setup_exit(resumed, &atld, Some("exit status: 1")),
            None
        );
        assert_eq!(atld_setup_exit("", &atld, None), None);
    }

    /// An app that finishes its last activity itself (no removeTask): the same normal end, named so.
    #[test]
    fn finishing_the_last_activity_is_a_normal_end() {
        let services = format!(
            "{AB2_UP}services: process com.rovio.baba (pid 89975) died\n\
             services: last app process ended: pid 89975 finished at=1794925014.600\n"
        );
        let atld = "atld: process 89975 ended: exit status: 137 (signal 9)\n";
        let ok = ended_run(&services, AB2_PRESENT, atld).expect("normal end");
        assert!(
            ok.ends_with("ended: app finished its last activity"),
            "{ok}"
        );
    }

    /// Cut the Rope 3's quit dialog: the process exits 0 with its activity live. Exit 0 is the app's own end; any other status of a live death is not.
    #[test]
    fn an_exit_0_with_a_live_activity_is_a_normal_end() {
        let services = format!(
            "{AB2_UP}services: process com.zeptolab.ctr.ads (pid 5150) died\n\
             services: last app process ended: pid 5150 live at=1794925014.600\n"
        );
        let ok = ended_run(
            &services,
            AB2_PRESENT,
            "atld: process 5150 ended: exit status: 0\n",
        )
        .expect("exit 0 is a normal end");
        assert!(ok.ends_with("ended: app exited 0"), "{ok}");
        let err = ended_run(
            &services,
            AB2_PRESENT,
            "atld: process 5150 ended: exit status: 1\n",
        )
        .unwrap_err();
        assert!(err.contains("the run ended inside"), "{err}");
    }

    /// Temple Run (session 4, s4-tr): a FATAL EXCEPTION then the runtime's self-kill, with the activity live: still FAILED, naming the FATAL.
    #[test]
    fn a_crash_stays_failed() {
        let services = "services: activity resumed com.bytedance.sdk.openadsdk.activity.single.TTRewardVideoActivity at=1794924375.857\n\
                        services: activity settled at=1794924375.857\n\
                        services: process com.imangi.templerun (pid 700) died\n\
                        services: last app process ended: pid 700 live at=1794924377.600\n";
        let app = "1794924375.900 D atl-composer: ui: present n=1 time_ns=1\n\
                   1794924376.129 E AndroidRuntime: FATAL EXCEPTION: main\n\
                   1794924377.577 I liblog/Process: Sending signal. PID: 2 SIG: 9\n";
        let atld = "atld: process 700 ended: exit status: 137 (signal 9)\n";
        assert!(app_end(services, atld).is_none());
        let err = ended_run(services, app, atld).unwrap_err();
        assert!(err.starts_with("FATAL EXCEPTION at +272 ms"), "{err}");
        // a signal while the activity is live, no FATAL: still the kill
        let killed = app.replace(
            "1794924376.129 E AndroidRuntime: FATAL EXCEPTION: main\n",
            "",
        );
        assert!(
            ended_run(services, &killed, atld)
                .unwrap_err()
                .contains("the process was killed")
        );
    }
}
