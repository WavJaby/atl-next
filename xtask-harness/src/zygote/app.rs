// SPDX-License-Identifier: MIT
//! `xtask test zygote` stage `broker_spawn_app_uses_the_zygote` (prefork plan P3a-2): the system services (binderd, AOSP servicemanager, atl-system-services) start the launcher activity of an installed test package, the harness in atld's place;
//! its Start answer is `Broker::spawn_app`, so the process is a fork of `Broker::start_zygote`'s zygote. Passes when the package's Application.onCreate runs (inside ActivityThread.handleBindApplication, reached only through a binder connection binderd registered for the child)
//! with ZygoteInit.main as the bottom frame, the package's uid, and the pid the zygote replied. Measured: spawn_app -> onCreate and spawn_app's own time, the zygote booted before.
//! The package is code-less: its Application (testdata/zygote/java/ZygoteBind.java) is on the boot class path. Headless: no display property, so no window.
//! Logs: `<out>/zygote/broker/` (binderd, servicemanager, services, zygote, app).

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use atl_broker::control::{self, Request, Response, StartRequest};
use atl_broker::{AppProcess, AppSpawn, Broker, Mount, Zygote, ZygoteSpawn};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

use crate::host_art::{HostArt, JavaFixture};
use crate::{atld_run, binder, packages};

pub const STAGE: &str = "broker_spawn_app_uses_the_zygote";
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
    broker: &'a Broker,
    zygote: &'a Zygote,
    /// the app's common read-only view
    view: &'a [Mount],
    work: &'a Path,
    app_log: &'a Path,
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
                env: vec![],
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
            message: format!("the {STAGE} stage does not serve {other:?}"),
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
            fails.push(format!("{STAGE}: {key} {got} (want {want})"));
        }
    }
    fails
}

/// Runs the stage; prints its verdict line, returns its failures.
pub fn run(
    root: &Path,
    out: &Path,
    host_arch: &str,
    host: &HostArt,
    fixture: &JavaFixture,
    abi: &str,
) -> Result<Vec<String>> {
    let work = fixture.work.join("broker");
    binder::fresh_layout(&work)?;
    let layout = atl_layout::Layout::of(root)?;
    let aosp = layout.src().join("aosp");
    let mut rows = atld_run::platform_rows(out, &aosp)?;
    rows.push((
        out.join("device/framework-res/framework-res.apk"),
        format!("{}/framework-res.apk", atl_android_paths::SYSTEM_FRAMEWORK),
    ));
    binder::link_rows(&work, &rows)?;
    // the least AOSP's SystemFonts takes (handleBindApplication -> Typeface.loadPreinstalledSystemFontMap): one default family, a pinned test font
    let font = crate::test_fonts::file(&layout, crate::test_fonts::ROBOTO);
    let name = font
        .file_name()
        .and_then(|n| n.to_str())
        .context("the pinned font has no name")?;
    std::fs::create_dir_all(work.join("system/fonts"))?;
    std::fs::copy(&font, work.join("system/fonts").join(name))?;
    for xml in ["fonts.xml", "font_fallback.xml"] {
        std::fs::write(
            work.join("system/etc").join(xml),
            format!(
                "<familyset version=\"23\"><family name=\"sans-serif\"><font weight=\"400\" style=\"normal\">{name}</font></family></familyset>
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
            property_area: PathBuf::from(&fixture.area.1),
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
        return Ok(vec![format!(
            "{STAGE}: the zygote did not reach its socket in {LIMIT:?}: {}",
            zygote_log.display()
        )]);
    }

    let keychars = crate::tree::keyboards(&layout);
    let arches = crate::arches::load(root)?;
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
        broker: &broker,
        zygote: &zygote,
        view: &view,
        work: &work,
        app_log: &app_log,
    };
    let (tx, rx) = channel();
    let fails = std::thread::scope(|scope| -> Result<Vec<String>> {
        scope.spawn(|| serve(&stage, ours, &frames, tx));
        let mut services = broker
            .spawn(services)
            .context("starting atl-system-services")?;
        let fails = match rx.recv_timeout(LIMIT) {
            Err(e) => vec![format!("{STAGE}: the services asked for no process: {e}")],
            Ok(Err(e)) => vec![format!("{STAGE}: spawn_app: {e:#}")],
            Ok(Ok((process, t0, took))) => {
                let fails = match wait_line(&app_log, "zygote-bind: ") {
                    None => vec![format!(
                        "{STAGE}: Application.onCreate did not run in {LIMIT:?}; app log tail: {}",
                        std::fs::read_to_string(&app_log)
                            .unwrap_or_default()
                            .lines()
                            .last()
                            .unwrap_or("(empty)")
                    )],
                    Some(line) => {
                        let fails = verdict(&line, process.pid);
                        let bind = field(&line, "nanos").parse::<u64>().unwrap_or(0);
                        println!(
                            "{STAGE}: {} spawn_app {:.1} ms, spawn->bind (Application.onCreate) {:.1} ms (host pid {}, pid {})",
                            if fails.is_empty() { "PASS" } else { "FAIL" },
                            took.as_secs_f64() * 1e3,
                            bind.saturating_sub(t0) as f64 / 1e6,
                            process.host_pid,
                            process.pid
                        );
                        fails
                    }
                };
                process.kill()?;
                fails
            }
        };
        let _ = atl_broker::kill_sandbox(services.host_pid);
        services.child.wait()?;
        Ok(fails)
    })?;
    let mut zygote = zygote;
    zygote.process.kill()?;
    zygote.process.child.wait()?;
    let _ = sm.child.kill();
    sm.child.wait()?;
    drop(broker);
    binderd.child.wait()?;
    Ok(fails)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_must_be_the_zygote_childs() {
        let line = "zygote-bind: nanos=5 package=com.example.atltest uid=10001 pid=9 bottom=com.android.internal.os.ZygoteInit.main";
        assert!(verdict(line, 9).is_empty());
        assert_eq!(verdict(line, 8).len(), 1);
        // a process started by exec has another bottom frame
        let exec = line.replace(
            "com.android.internal.os.ZygoteInit.main",
            "android.app.ActivityThread.main",
        );
        assert_eq!(verdict(&exec, 9).len(), 1);
    }
}
