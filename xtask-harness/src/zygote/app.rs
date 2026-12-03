// SPDX-License-Identifier: MIT
//! `xtask test zygote` stage `broker_spawn_app_uses_the_zygote` (prefork plan P3a-2): the system services (binderd, AOSP servicemanager, atl-system-services) start the launcher activity of an installed test package, the harness in atld's place;
//! its Start answer is `Broker::spawn_app`, so the process is a fork of `Broker::start_zygote`'s zygote. Passes when the package's Application.onCreate runs (inside ActivityThread.handleBindApplication, reached only through a binder connection binderd registered for the child)
//! with ZygoteInit.main as the bottom frame, the package's uid, and the pid the zygote replied. Measured: spawn_app -> onCreate and spawn_app's own time, the zygote booted before.
//! The package is code-less: its Application (testdata/zygote/java/ZygoteBind.java) is on the boot class path. This run is headless: no display property, so no window.
//! Then [`kill_ends_the_app_cgroup`]: the kill ends the app's whole cgroup leaf, and the zygote reports the death on its exit channel.
//! Stage `startup-order` runs it again in UI mode (`ro.atl.ui`, `ro.atl.splash`) on a nested compositor, where the fork opens the app's window itself: [`startup_order`].
//! Break (`--break window`): the property area has no `ro.atl.ui`; `startup-order` must fail.
//! Logs: `<out>/zygote/broker/`, `<out>/zygote/broker-ui/` (binderd, servicemanager, services, zygote, app; `nested/` labwc).

use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use atl_broker::control::{self, Request, Response, StartRequest};
use atl_broker::{AppProcess, AppSpawn, Broker, Mount, Zygote, ZygoteSpawn};
use atl_property_service::LinearTier;
use atl_services_types::compositor_registry::{SPLASH_PROPERTY, Splash, UI_PROPERTY};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

use atl_host_load::{Samples, Span};
use xtask::harness::Ruling;

use crate::host_art::{HostArt, JavaFixture};
use crate::nested_wayland::NestedCompositor;
use crate::starvation::{self, Budget, Fakes, Run, Timed};
use crate::{atld_run, binder, packages, window};

const APP: &str = "com.example.atltest";
const APPLICATION: &str = "com.example.atltest.ZygoteBind";
/// The only package, so the services' allocator gives it its first id.
const APP_UID: u32 = atld_run::FIRST_APP_UID;
/// Process.SYSTEM_UID.
const AID_SYSTEM: u32 = 1000;
/// The zygote's line once it serves requests (ZygoteInit.main).
const ACCEPTING: &str = "Accepting command socket connections";
/// How long a wait lasts before the stage fails: ActivityManagerService.PROC_START_TIMEOUT (10 s) three times over, for a loaded machine; the measured steps are under a second.
const LIMIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);
/// How long after spawn_app's call the starting window may be painted: the launcher's SPLASH_PAINT_WAIT, the delay it lets the window add to the app's start.
const WINDOW_BOUND_MS: u64 = 500;
/// The record name of the spawn->window span ([`window_bound`]).
const WINDOW_WAIT: &str = "zygote-spawn-window";
/// The composer's line at the starting window's first paint (atl-composer ui_window.rs).
const SHOWN: &str = "splash: shown after=";

/// How the stage runs the app.
#[derive(Clone, Copy)]
pub enum Mode {
    Headless,
    /// With the app's window; `broken`: no `ro.atl.ui` in the area.
    Window {
        broken: bool,
    },
}

impl Mode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Mode::Headless => "broker_spawn_app_uses_the_zygote",
            Mode::Window { .. } => "startup-order",
        }
    }

    fn dir(self) -> &'static str {
        match self {
            Mode::Headless => "broker",
            Mode::Window { .. } => "broker-ui",
        }
    }
}

fn manifest() -> String {
    format!(
        "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"{APP}\" android:versionCode=\"1\">\n  <uses-sdk android:minSdkVersion=\"34\" android:targetSdkVersion=\"34\"/>\n  <application android:hasCode=\"false\" android:name=\"{APPLICATION}\">\n    <activity android:name=\"{APP}.Main\" android:exported=\"true\">\n      <intent-filter>\n        <action android:name=\"android.intent.action.MAIN\"/>\n        <category android:name=\"android.intent.category.LAUNCHER\"/>\n      </intent-filter>\n    </activity>\n  </application>\n</manifest>\n"
    )
}

/// The first line of `log` holding `what`, or None at `LIMIT`.
fn wait_line(log: &Path, what: &str) -> Option<String> {
    let until = Instant::now() + LIMIT;
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if let Some(l) = text.lines().find(|l| l.contains(what)) {
            return Some(l.to_owned());
        }
        if Instant::now() > until {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    line.split(' ')
        .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
        .unwrap_or("?")
}

/// A started app: its process, when spawn_app was called (CLOCK_MONOTONIC ns) and how long it took.
type Started = (AppProcess, u64, Duration);

struct Stage<'a> {
    name: &'static str,
    broker: &'a Broker,
    zygote: &'a Zygote,
    /// the app's common read-only view
    view: &'a [Mount],
    work: &'a Path,
    app_log: &'a Path,
    /// the app's environment beyond the broker's
    env: Vec<(OsString, OsString)>,
}

impl Stage<'_> {
    /// The services' start request, as atld's start_app answers it, through the zygote route.
    fn start(&self, req: &StartRequest) -> Result<Started> {
        let log = std::fs::File::create(self.app_log)?;
        let data = format!("{}/0/{APP}", atl_android_paths::DATA_USER);
        let at = |dir: &str, at: &str, writable: bool| Mount {
            host: self.work.join(dir),
            at: at.into(),
            writable,
        };
        let mut mounts = self.view.to_vec();
        mounts.extend([
            at(
                "install/pkg",
                &format!("{}/{APP}", atl_android_paths::DATA_APP),
                false,
            ),
            at("apps/data", &data, true),
            at(
                "apps/data_de",
                &format!("{}/0/{APP}", atl_android_paths::DATA_USER_DE),
                true,
            ),
        ]);
        let t0 = super::monotonic_ns();
        let begun = Instant::now();
        let process = self.broker.spawn_app(
            self.zygote,
            AppSpawn {
                uid: req.uid,
                nice_name: req.process_name.clone(),
                context: atl_sepolicy::domains::UNTRUSTED_APP.to_owned(),
                mounts,
                links: vec![],
                devices: vec![],
                rights: req.rights.clone(),
                launch: vec![
                    "--app".into(),
                    format!("--target-sdk={}", req.target_sdk),
                    format!("--instruction-set={}", req.instruction_set),
                    format!("--package={}", req.package),
                ],
                target_sdk: req.target_sdk,
                instruction_set: req.instruction_set.clone(),
                app_data_dir: data,
                class: req.entry_point.clone(),
                args: req.args.clone(),
                env: self.env.clone(),
                app_id: None,
                stdout: log.try_clone()?.into(),
                stderr: log.into(),
            },
        )?;
        Ok((process, t0, begun.elapsed()))
    }
}

/// Answers the services' control requests until they end it.
fn serve(stage: &Stage<'_>, control: OwnedFd, frames: &Path, started: Sender<Result<Started>>) {
    let handle = |request: Request| match request {
        Request::Start(req) => match stage.start(&req) {
            Ok(s) => {
                let pid = s.0.host_pid;
                started.send(Ok(s)).ok();
                Response::Started { pid }
            }
            Err(e) => {
                let message = format!("{e:#}");
                started.send(Err(e)).ok();
                Response::Error { message }
            }
        },
        Request::Install { session: 0 } => Response::Staged {
            frames: frames.display().to_string(),
        },
        Request::Commit {
            session: 0, uid, ..
        } if uid == APP_UID => Response::Committed,
        other => Response::Error {
            message: format!("the {} stage does not serve {other:?}", stage.name),
        },
    };
    // the services ending their end is how the loop stops
    let _ = control::serve_lanes(control, handle, handle);
}

/// What the Application's line must say.
fn verdict(line: &str, pid: i32) -> Vec<String> {
    let mut fails = Vec::new();
    for (key, want) in [
        ("package", APP.to_owned()),
        ("uid", APP_UID.to_string()),
        ("pid", pid.to_string()),
        ("bottom", super::BOTTOM.to_owned()),
    ] {
        let got = field(line, key);
        if got != want {
            fails.push(format!("{key} {got} (want {want})"));
        }
    }
    fails
}

/// Check `zygote_runs_under_atl_sandbox` (prefork-d2 D2-2): the zygote's launcher chain, from its sandbox's init up to this process, is atl-sandbox's (H, then the init).
fn zygote_runs_under_atl_sandbox(zygote: &Zygote) -> Vec<String> {
    const CHECK: &str = "zygote_runs_under_atl_sandbox";
    let me = std::process::id();
    let mut chain = Vec::new();
    let mut pid = zygote.process.host_pid.unsigned_abs();
    while pid != me {
        // comm is between the first `(` and the last `)`; the ppid is the second field after it (proc_pid_stat(5))
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let parsed = stat
            .split_once('(')
            .and_then(|(_, r)| r.rsplit_once(')'))
            .and_then(|(comm, rest)| {
                Some((
                    comm.to_owned(),
                    rest.split_whitespace().nth(1)?.parse::<u32>().ok()?,
                ))
            });
        let Some((comm, ppid)) = parsed else {
            return vec![format!(
                "{CHECK}: /proc/{pid}/stat unreadable (chain so far {chain:?})"
            )];
        };
        chain.push(comm);
        if ppid <= 1 {
            return vec![format!(
                "{CHECK}: the chain {chain:?} does not reach the gate ({me})"
            )];
        }
        pid = ppid;
    }
    let sandbox = chain.iter().filter(|c| *c == "atl-sandbox").count();
    if sandbox == 2 {
        println!("{CHECK}: PASS (chain {chain:?})");
        vec![]
    } else {
        vec![format!(
            "{CHECK}: chain {chain:?}, want atl-sandbox's init and H only"
        )]
    }
}

/// Check `kill_ends_the_app_cgroup` (prefork plan P3a-3): a process the app started (a stand-in for its web process, which zygote children no longer kill with a pid namespace of their own),
/// moved into the app's leaf, ends with [`AppProcess::kill`]; the leaf is then empty, and the zygote reports the app's death as SIGKILL on its exit channel. Kills the app either way.
fn kill_ends_the_app_cgroup(zygote: &Zygote, app: &AppProcess) -> Result<Vec<String>> {
    const CHECK: &str = "kill_ends_the_app_cgroup";
    let mut fails = Vec::new();
    let mut helper = Command::new("sleep").arg("600").spawn()?;
    let joined = std::fs::write(
        app.group.dir().join("cgroup.procs"),
        helper.id().to_string(),
    );
    let killed = app.kill();
    if let Err(e) = joined.and(killed) {
        let _ = helper.kill();
        helper.wait()?;
        return Ok(vec![format!("{CHECK}: {e}")]);
    }
    let end = Instant::now() + LIMIT;
    let exit = loop {
        let left = end.saturating_duration_since(Instant::now());
        match zygote.recv_exit(left)? {
            Some(e) if e.pid == app.pid => break Some(e),
            Some(_) => {}
            None => break None,
        }
    };
    match exit {
        None => fails.push(format!(
            "no exit of pid {} on the zygote's exit channel in {LIMIT:?}",
            app.pid
        )),
        Some(e)
            if std::process::ExitStatus::from_raw(e.status).signal()
                != Some(rustix::process::Signal::KILL.as_raw()) =>
        {
            fails.push(format!("exit status {:#x}, want SIGKILL", e.status));
        }
        Some(_) => {}
    }
    // the helper is this process's child: reaped here once the kill reached it
    let mut helper_ended = None;
    while Instant::now() < end {
        if let Some(s) = helper.try_wait()? {
            helper_ended = Some(s);
            break;
        }
        std::thread::sleep(POLL);
    }
    if helper_ended.is_none() {
        fails.push("a process in the app's cgroup outlived the app's kill".into());
        let _ = helper.kill();
        helper.wait()?;
    }
    if app.group.populated()? {
        fails.push(format!("{} still populated", app.group.dir().display()));
    }
    // as atld ends an app (ProcessList.killProcessGroup): the leaf goes, or the cgroup atld runs in cannot be removed
    if let Err(e) = app.group.end() {
        fails.push(format!("{}: not removed: {e}", app.group.dir().display()));
    } else if app.group.dir().exists() {
        fails.push(format!("{} left after its end", app.group.dir().display()));
    }
    println!(
        "{CHECK}: {} (exit {:?}, helper {:?})",
        if fails.is_empty() { "PASS" } else { "FAIL" },
        exit,
        helper_ended
    );
    Ok(fails.into_iter().map(|f| format!("{CHECK}: {f}")).collect())
}

/// CLOCK_MONOTONIC ms of a log line's wall stamp, by the two clocks read now.
fn uptime_ms(line: &str) -> Option<u64> {
    let stamp = line
        .split_whitespace()
        .find_map(atl_diag::summary::parse_stamp)?;
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    let ago = u64::try_from(wall).ok()?.checked_sub(stamp)?;
    (super::monotonic_ns() / 1_000_000).checked_sub(ago)
}

/// Stage `startup-order` on the zygote route. ART is booted before the fork, so the window's order is against the app's start: the display thread owns the toolkit, and the starting window is painted before bindApplication.
/// `app`: the app log; `spawn`, `bind` (handleBindApplication's start, Process.getStartUptimeMillis) and what `uptime` makes of a line's stamp are CLOCK_MONOTONIC ms.
/// Ok: the window's paint stamp (ms); the time bound on it is [`window_bound`]'s.
fn startup_order(
    app: &str,
    spawn: u64,
    bind: u64,
    uptime: impl Fn(&str) -> Option<u64>,
) -> Result<u64, String> {
    window::attached_on_display(app)?;
    let line = app
        .lines()
        .find(|l| l.contains(SHOWN))
        .ok_or("no starting window before Application.onCreate")?;
    let shown = uptime(line).ok_or_else(|| format!("no stamp: {line}"))?;
    if shown >= bind {
        return Err(format!(
            "the starting window was painted {} ms after bindApplication began",
            shown - bind
        ));
    }
    Ok(shown.max(spawn))
}

/// The spawn->window bound as a declared span: recorded as wait [`WINDOW_WAIT`] (need ledger input) and, when over [`WINDOW_BOUND_MS`], judged by the starvation rule over `[spawn, shown]`
/// (CLOCK_MONOTONIC ms) with the ledger's `need` (None: judged). A slow window is all starvation can fake (`Fakes::Fail`).
fn window_bound(
    spawn: u64,
    shown: u64,
    bind: u64,
    need: Option<Duration>,
    samples: Option<&Samples>,
) -> Bound {
    let took = shown - spawn;
    let bound = Duration::from_millis(WINDOW_BOUND_MS);
    crate::wait::record(WINDOW_WAIT, Duration::from_millis(took), bound, need);
    let said = format!(
        "spawn->window {took} ms, spawn->bindApplication {} ms",
        bind.saturating_sub(spawn)
    );
    if took <= WINDOW_BOUND_MS {
        return Bound::Pass(said);
    }
    let miss = format!("spawn->window {took} ms, over {WINDOW_BOUND_MS} ms");
    let ms = |t: u64| {
        i64::try_from(t)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000)
    };
    let timed = Timed {
        sub: ("spawn->window", Err(miss.clone())),
        gpu: None,
        cpu: Some(Budget {
            wait: WINDOW_WAIT.to_owned(),
            bound,
            need,
            span: Span {
                from_ns: ms(spawn),
                to_ns: ms(shown),
            },
        }),
        fakes: Fakes::Fail,
    };
    let (_, undecided) = starvation::apply(&Run::cpu("startup-order", samples), vec![timed]);
    match undecided.into_iter().next() {
        Some((_, ruling, _)) => Bound::Undecided(ruling),
        None => Bound::Red(miss),
    }
}

/// [`window_bound`]'s verdict: a pass (its text), a red, or a miss the host's starvation leaves undecided.
#[derive(Debug, PartialEq)]
enum Bound {
    Pass(String),
    Red(String),
    Undecided(Ruling),
}

/// The UI run's property area: the defaults, the UI mode and the starting window.
fn ui_area(host: &HostArt, file: &Path, broken: bool) -> Result<()> {
    let text = std::fs::read_to_string(&host.build_prop)
        .with_context(|| format!("reading {}", host.build_prop.display()))?;
    let mut props = atl_property_service::defaults(&text, LinearTier::probe())?;
    if !broken {
        props.push((UI_PROPERTY.to_owned(), "gtk".to_owned()));
    }
    let splash = Splash {
        background: window::SPLASH_BACKGROUND,
    };
    props.push((SPLASH_PROPERTY.to_owned(), splash.to_arg()));
    std::fs::write(file, atl_property_service::area(&props)?)
        .with_context(|| format!("writing {}", file.display()))
}

/// What a stage ended with: its failures, and the starved ruling of a time bound the starvation rule left undecided (counts only when `fails` is empty).
pub struct Outcome {
    pub fails: Vec<String>,
    pub starved: Option<Ruling>,
}

/// Runs the stage; prints its verdict line, returns its failures and an undecided bound.
pub fn run(
    root: &Path,
    out: &Path,
    host_arch: &str,
    host: &HostArt,
    fixture: &JavaFixture,
    abi: &str,
    mode: Mode,
) -> Result<Outcome> {
    let name = mode.name();
    let work = fixture.work.join(mode.dir());
    binder::fresh_layout(&work)?;
    let mut host = host.clone();
    let mut area = PathBuf::from(&fixture.area.1);
    let mut nested = None;
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let layout = atl_layout::Layout::of(root)?;
    if let Mode::Window { broken } = mode {
        // the platform module, which the launcher's facade opens by name
        let module = crate::gate_build::ensure(root, out, &[crate::gate_build::Group::Release])?
            .staged_dir(crate::ui_module::DIR);
        host.lib_path = PathBuf::from(
            std::env::join_paths(std::env::split_paths(&host.lib_path).chain([module]))
                .context("joining the library path")?,
        );
        area = work.join("properties");
        ui_area(&host, &area, broken)?;
        let n = NestedCompositor::start(&work.join("nested"))?;
        let fonts =
            crate::test_fonts::stage(&layout, &work.join("fonts"), crate::test_fonts::ROBOTO.2)?;
        env.extend([
            ("WAYLAND_DISPLAY".into(), n.socket.clone().into_os_string()),
            // the gates' pinned fonts: the host's would be scanned whole, uncached in the sandbox
            ("FONTCONFIG_FILE".into(), fonts.conf.into_os_string()),
            // the stage measures the spawn route: GSK's first GL paint is the host driver's shader compile, not the route's
            // (dev host: spawn->window 79-123 ms here, 962-1280 ms GL on llvmpipe, 1600-1751 ms on d3d12, so the bound holds for no GL renderer there)
            ("GSK_RENDERER".into(), "cairo".into()),
        ]);
        nested = Some(n);
    }
    let aosp = layout.src().join("aosp");
    let mut rows = atld_run::platform_rows(out, &aosp)?;
    rows.push((
        out.join("device/framework-res/framework-res.apk"),
        format!("{}/framework-res.apk", atl_android_paths::SYSTEM_FRAMEWORK),
    ));
    let arches = crate::arches::load(root)?;
    // the app's classloader is bridged, so its process starts the host ISA's guest, as every atld run places it (atld_run `Runtime::new`; identity hosts only)
    if crate::arches::identity(root, host_arch)? {
        let bits = arches
            .get(host_arch)
            .with_context(|| format!("{host_arch}: no arches.toml row"))?
            .pointer_bits;
        let (guest, hosts) = atld_run::nb_guest_rows(out, host_arch, host_arch, bits)?;
        rows.extend(guest);
        rows.extend(hosts);
    }
    binder::link_rows(&work, &rows)?;
    // the least AOSP's SystemFonts takes (handleBindApplication -> Typeface.loadPreinstalledSystemFontMap): one default family, a pinned test font
    let font = crate::test_fonts::file(&layout, crate::test_fonts::ROBOTO);
    let font_name = font
        .file_name()
        .and_then(|n| n.to_str())
        .context("the pinned font has no name")?;
    std::fs::create_dir_all(work.join("system/fonts"))?;
    std::fs::copy(&font, work.join("system/fonts").join(font_name))?;
    for xml in ["fonts.xml", "font_fallback.xml"] {
        std::fs::write(
            work.join("system/etc").join(xml),
            format!(
                "<familyset version=\"23\"><family name=\"sans-serif\"><font weight=\"400\" style=\"normal\">{font_name}</font></family></familyset>
"
            ),
        )?;
    }
    for d in ["apps/data", "apps/data_de", "sockets"] {
        std::fs::create_dir_all(work.join(d))?;
    }
    let device = out.join("device");
    let lib_env = crate::stage_env::lib_env(out)?;
    let (broker, mut binderd) = binder::start_binderd(root, out, &work.join("binderd.log"))?;
    let (mut sm, found) = binder::start_servicemanager(
        &broker,
        out,
        &work,
        "",
        &device.join("servicemanager/servicemanager"),
        &device.join("service/service"),
        &lib_env,
    )?;
    ensure!(found.0, "servicemanager did not answer: {}", found.1);
    let frames = crate::installer::install_fixture(
        root,
        host_arch,
        out,
        &broker,
        &work.join("install"),
        &manifest(),
    )
    .context("installing the test package")?;

    // the app's common view: the build dir (boot jars, libraries), the staged ART with what its links name, the test /system
    let mut view = binder::layout_mounts(&work)?;
    view.push(Mount {
        host: out.to_owned(),
        at: out.to_owned(),
        writable: false,
    });
    view.extend(atl_broker::tree_mounts(&host.art)?);
    view.extend(
        std::env::split_paths(&host.lib_path)
            .map(|d| Mount {
                host: d.clone(),
                at: d,
                writable: false,
            })
            .collect::<Vec<_>>(),
    );
    let mut art = host.art_command(
        &host.launcher,
        &["--zygote"],
        Path::new(atl_android_paths::DATA),
        (&fixture.area.0, &fixture.area.1),
    );
    art.arg("com.android.internal.os.ZygoteInit")
        .arg(format!("--abi-list={abi}"))
        // as the gate's own zygote: the full preload needs Cronet
        .arg("--enable-lazy-preload")
        .arg("--socket-name=zygote");
    let zygote_log = work.join("zygote.log");
    let (stdout, stderr) = atl_broker::to_log(std::fs::File::create(&zygote_log)?)?;
    let mut zygote_view = view.clone();
    // the children's bind sources beyond the common view, at their own paths
    zygote_view.push(Mount {
        host: work.join("apps"),
        at: work.join("apps"),
        writable: true,
    });
    let zygote = broker
        .start_zygote(ZygoteSpawn {
            mounts: zygote_view,
            devices: vec![],
            property_area: area,
            program: host.launcher.clone(),
            args: art.get_args().map(Into::into).collect(),
            env: art
                .get_envs()
                // the area is at bionic's default path in the zygote's view
                .filter(|(k, _)| *k != fixture.area.0.as_str())
                .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
                .collect(),
            sockets: work.join("sockets"),
            stdout,
            stderr,
        })
        .context("starting the zygote")?;
    // booted first: the measured spawn is a warm one, as every app's after the run's first
    if wait_line(&zygote_log, ACCEPTING).is_none() {
        let _ = zygote.process.kill();
        return Ok(Outcome {
            fails: vec![format!(
                "{name}: the zygote did not reach its socket in {LIMIT:?}: {}",
                zygote_log.display()
            )],
            starved: None,
        });
    }
    let under_sandbox = zygote_runs_under_atl_sandbox(&zygote);

    let keychars = crate::tree::keyboards(&layout);
    let mut cmd = Command::new(packages::bin(
        root,
        out,
        "atl-services",
        "atl-system-services",
    )?);
    cmd.args(["--session", "0"]);
    for a in atld_run::device_abis(&arches, host_arch)? {
        cmd.arg("--abi").arg(format!("{}={}", a.abi, a.isa));
    }
    if let Some(n) = &nested {
        cmd.arg("--monitor").arg(n.display().to_arg());
    }
    cmd.arg("--keychars")
        .arg(&keychars)
        .args(["--launch", APP])
        .envs(lib_env.iter().cloned());
    let mut services = binder::spawn_of(&cmd, AID_SYSTEM, atl_sepolicy::domains::SYSTEM_SERVER)?;
    services.mounts.extend(atl_broker::tree_mounts(&keychars)?);
    services.mounts.push(Mount {
        host: frames.clone(),
        at: frames.clone(),
        writable: false,
    });
    let (ours, theirs) = socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    services.stdin = Some(theirs);
    (services.stdout, services.stderr) =
        atl_broker::to_log(std::fs::File::create(work.join("services.log"))?)?;
    let app_log = work.join("app.log");
    let stage = Stage {
        name,
        broker: &broker,
        zygote: &zygote,
        view: &view,
        work: &work,
        app_log: &app_log,
        env,
    };
    let (tx, rx) = channel();
    let mut starved = None;
    let fails = std::thread::scope(|scope| -> Result<Vec<String>> {
        scope.spawn(|| serve(&stage, ours, &frames, tx));
        let mut services = broker
            .spawn(services)
            .context("starting atl-system-services")?;
        let fails = match rx.recv_timeout(LIMIT) {
            Err(e) => vec![format!("{name}: the services asked for no process: {e}")],
            Ok(Err(e)) => vec![format!("{name}: spawn_app: {e:#}")],
            Ok(Ok((process, t0, took))) => {
                let fails = match wait_line(&app_log, "zygote-bind: ") {
                    None => vec![format!(
                        "{name}: Application.onCreate did not run in {LIMIT:?}; app log tail: {}",
                        std::fs::read_to_string(&app_log)
                            .unwrap_or_default()
                            .lines()
                            .last()
                            .unwrap_or("(empty)")
                    )],
                    Some(line) => {
                        let mut fails = verdict(&line, process.pid);
                        let mut order = String::new();
                        if let Mode::Window { .. } = mode {
                            let app = std::fs::read_to_string(&app_log)?;
                            let bind = field(&line, "bind_ms").parse().unwrap_or(0);
                            let spawn = t0 / 1_000_000;
                            match startup_order(&app, spawn, bind, uptime_ms) {
                                Ok(shown) => {
                                    let need = crate::wait::derived_need(WINDOW_WAIT);
                                    let samples = starvation::live();
                                    match window_bound(spawn, shown, bind, need, samples.as_ref()) {
                                        Bound::Pass(said) => order = format!(", {said}"),
                                        Bound::Red(why) => fails.push(why),
                                        Bound::Undecided(ruling) => {
                                            order = format!(", {ruling}");
                                            starved = Some(ruling);
                                        }
                                    }
                                }
                                Err(why) => fails.push(why),
                            }
                        }
                        let created = field(&line, "nanos").parse::<u64>().unwrap_or(0);
                        println!(
                            "{name}: {} spawn_app {:.1} ms, spawn->bind (Application.onCreate) {:.1} ms{order} (host pid {}, pid {})",
                            match (fails.is_empty(), &starved) {
                                (false, _) => "FAIL",
                                (true, Some(_)) => crate::verdict::UNDECIDED_WORD.trim(),
                                (true, None) => "PASS",
                            },
                            took.as_secs_f64() * 1e3,
                            created.saturating_sub(t0) as f64 / 1e6,
                            process.host_pid,
                            process.pid
                        );
                        fails.into_iter().map(|f| format!("{name}: {f}")).collect()
                    }
                };
                let mut fails = fails;
                fails.extend(kill_ends_the_app_cgroup(&zygote, &process)?);
                fails
            }
        };
        let _ = services.kill();
        services.child.wait()?;
        Ok(fails)
    })?;
    let mut fails = fails;
    fails.extend(under_sandbox);
    let mut zygote = zygote;
    zygote.process.kill()?;
    zygote.process.child.wait()?;
    let _ = sm.child.kill();
    sm.child.wait()?;
    drop(broker);
    binderd.child.wait()?;
    Ok(Outcome { fails, starved })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_must_be_the_zygote_childs() {
        let line = "zygote-bind: nanos=5 bind_ms=4 package=com.example.atltest uid=10001 pid=9 bottom=com.android.internal.os.ZygoteInit.main";
        assert!(verdict(line, 9).is_empty());
        assert_eq!(verdict(line, 8).len(), 1);
        // a process started by exec has another bottom frame
        let exec = line.replace(
            "com.android.internal.os.ZygoteInit.main",
            "android.app.ActivityThread.main",
        );
        assert_eq!(verdict(&exec, 9).len(), 1);
    }

    /// In order only when the display thread painted the window before bindApplication.
    #[test]
    fn startup_order_wants_the_window_before_bind() {
        let app = "1.000 atl-platform-ui: module attached: GTK 4.18.0 on thread atl-display\n1.050 splash: shown after=40 background=#FF206090\n";
        let at = |ms: u64| move |_: &str| Some(ms);
        // spawned at 1000
        assert_eq!(startup_order(app, 1000, 1200, at(1100)), Ok(1100));
        assert!(
            startup_order(app, 1000, 1200, at(1201))
                .is_err_and(|e| e.contains("1 ms after bindApplication"))
        );
        let unpainted = app.lines().next().unwrap();
        assert!(startup_order(unpainted, 1000, 1200, at(1100)).is_err());
        let elsewhere = app.replace("atl-display", "main");
        assert!(startup_order(&elsewhere, 1000, 1200, at(1100)).is_err());
    }

    const S: i64 = 1_000_000_000;

    /// Samples every 0.5 s over 0..2 s (CLOCK_MONOTONIC); each interval the gate stalls `stall_ms` and runs `own_ms`, with `busy_ms` busy CPU on its set.
    fn load(stall_ms: u64, own_ms: u64, busy_ms: u64) -> Samples {
        Samples(
            (0..=4_u64)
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

    /// Spawn at 500 ms, window at 1100 ms: 600 ms, over the 500 ms bound. Host took 490 of each 500 ms -> ~780 ms stalled in the span, 500 - 780 < need 100: undecided.
    /// Within the bound: a pass whatever the load. Quiet host, need unset or no samples: the late window stays red.
    #[test]
    fn a_late_window_on_a_starved_host_is_undecided() {
        let need = Some(Duration::from_millis(100));
        let starved = load(490, 5, 500);
        assert!(matches!(
            window_bound(500, 1100, 1200, need, Some(&starved)),
            Bound::Undecided(r) if r.supply().is_some()
        ));
        assert!(matches!(
            window_bound(500, 1000, 1200, need, Some(&starved)),
            Bound::Pass(_)
        ));
        let late = Bound::Red("spawn->window 600 ms, over 500 ms".to_owned());
        assert_eq!(
            window_bound(500, 1100, 1200, need, Some(&load(10, 5, 10))),
            late
        );
        assert_eq!(window_bound(500, 1100, 1200, None, Some(&starved)), late);
        assert_eq!(window_bound(500, 1100, 1200, need, None), late);
    }
}
