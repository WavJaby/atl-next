// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test binder` stage `services`: the M2 Rust services (crate atl-services) registered with AOSP servicemanager and called through binderd, inside binder.rs's harness.
//! 1. atl-system-services as uid 1000 (AID_SYSTEM) registers `activity` and `package` (addService) for one test package, whose launcher the services start (`--launch`). The harness stands in for atld:
//!    the package is a code-less fixture APK the real installer parsed (installer::install_fixture) before the services start, answered to their control `Install` / `Commit`; it serves the services'
//!    process control (atl_broker::control, their stdin) and starts the process they ask for, the client below, as the package's uid with the startSeq they chose.
//! 2. atl-services-client `app` as that process: getService of each, attach -> bindApplication, finishAttach -> LaunchActivityItem, getDisplayId, the PackageManager subset,
//!    the settings provider and its `call`, null returns, an unimplemented method, a denied @EnforcePermission method (crates/atl-services/src/bin/client.rs).
//! 3. atl-services-client `system` as uid 1000: the same @EnforcePermission method passes the hook and reaches the unimplemented default.
//! 4. Java nullability through a C++ client: AOSP `service call` (shell uid) sends a null String (int32 -1, Parcel.writeString(null)) to hasSystemFeature and getApplicationInfo; the Rust
//!    server takes it as None (before aidl --rust_java_nullability it failed the transaction with UNEXPECTED_NULL) and getApplicationInfo answers null (parcelable flag 0).
//! 5. The services' counter lines: the unimplemented calls of 2 and 3 were counted.
//! 6. AOSP `cmd package list packages` as shell (uid 2000) through the package service's shell-command hook: exit 0 and the test package's `package:` line. As an app uid, AOSP's shell check refuses it: exit non-zero, no package line.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use atl_broker::control::{self, Request, Response};
use atl_broker::{Broker, Process};
use atl_layout::Layout;
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

use crate::atld_run::without_stamp;
use crate::{binder, packages, tree};

pub(crate) const PACKAGE: &str = "atl-services";
/// The services' binary in [`PACKAGE`].
pub(crate) const SYSTEM_SERVICES: &str = "atl-system-services";
/// The test package: its uid (the services' allocator's first id; the stub control refuses any other, so a wrong allocation fails this stage), paths, launcher activity and start.
const APP: &str = "com.example.atltest";
const APP_UID: u32 = crate::atld_run::FIRST_APP_UID;
const ACTIVITY: &str = "com.example.atltest.Main";
/// The instrumentation it declares (client.rs checks the PackageManager's answers for it).
const INSTRUMENTATION: &str = "com.example.atltest.Runner";
/// The prefix of the startSeq argument the services pass (ActivityThread.PROC_START_SEQ_IDENT).
const SEQ_ARG: &str = "seq=";
/// Android uids (android_filesystem_config.h): AID_SYSTEM, AID_SHELL.
const AID_SYSTEM: u32 = 1000;
const AID_SHELL: u32 = 2000;
/// How long the services may take to register: two addService round trips, well under a second; 10 s for a loaded machine.
const READY: Duration = Duration::from_secs(10);
/// How long a client run may take: about 20 round trips and two oneway callbacks (client.rs waits 5 s per callback at most).
const CLIENT_LIMIT: Duration = Duration::from_secs(20);
/// What `service call` prints for a reply of exactly status 0 and an int32 0 (false, or a null parcelable's flag): Parcel's text dump (libs/binder TextOutput), words then their
/// characters, as measured 2026-11-03; the closing `'...')` pins the length to those two words.
const REPLY_OK_ZERO: &str = "Result: Parcel(\t00000000 00000000   '........')";
/// Counter lines the client runs must produce (atl-diag reply hook, first hit): getProcessLimit (app run) and getMoveStatus (system run, past the permission hook).
const MUST_COUNT: &[&str] = &[
    "diag: first unimplemented IActivityManager.getProcessLimit 1",
    "diag: first unimplemented IPackageManager.getMoveStatus 1",
];

/// One process's (exit success, output).
type Run = (bool, String);

/// The test package's manifest: launcher `.Main` (MAIN + LAUNCHER), one functional-test instrumentation targeting the package itself (client.rs checks both), versionCode 1, SDK 34 (any; the client
/// checks only what it is told here). Code-less: the started process is atl-services-client, not the app.
fn fixture_manifest() -> String {
    format!(
        "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"{APP}\" android:versionCode=\"1\">\n  <uses-sdk android:minSdkVersion=\"34\" android:targetSdkVersion=\"34\"/>\n  <instrumentation android:name=\"{INSTRUMENTATION}\" android:targetPackage=\"{APP}\" android:functionalTest=\"true\"/>\n  <application android:hasCode=\"false\">\n    <activity android:name=\"{ACTIVITY}\" android:exported=\"true\">\n      <intent-filter>\n        <action android:name=\"android.intent.action.MAIN\"/>\n        <category android:name=\"android.intent.category.LAUNCHER\"/>\n      </intent-filter>\n    </activity>\n  </application>\n</manifest>\n"
    )
}

fn wait(child: &mut Child, limit: Duration) -> Result<Option<std::process::ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(Some(s));
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `cmd` as a binder process of `uid` in `context`, output to `log`; killed after `limit`.
fn run(
    b: &Broker,
    cmd: Command,
    (uid, context): (u32, &str),
    log: &Path,
    limit: Duration,
) -> Result<Run> {
    let mut p = binder::spawn_logged(b, &cmd, uid, context, log)?;
    let status = wait(&mut p.child, limit)?;
    let text = std::fs::read_to_string(log)?;
    Ok(match status {
        Some(s) => (s.success(), text),
        None => (false, format!("{text}(killed after {limit:?})")),
    })
}

/// The transaction code `service call` needs, from `atl-services-client codes` output.
fn code(codes: &str, method: &str) -> Option<String> {
    codes.lines().find_map(|l| {
        l.strip_prefix(&format!("code {method} "))
            .map(str::to_owned)
    })
}

/// The verdict: every client check passed (and the runs exited 0), both `service call` replies are status 0 + 0, every counter line is there.
fn verdict(app: &Run, system: &Run, feature: &Run, info: &Run, services_log: &str) -> Vec<String> {
    let mut fails = Vec::new();
    for (what, r) in [("app", app), ("system", system)] {
        for l in r.1.lines().filter(|l| l.starts_with("client: FAIL")) {
            fails.push(format!("{what}: {l}"));
        }
        if !r.0 && !r.1.contains("client: FAIL") {
            fails.push(format!("client {what} failed: {}", r.1.trim()));
        }
    }
    for (what, r) in [
        ("hasSystemFeature(null)", feature),
        ("getApplicationInfo(null)", info),
    ] {
        if !r.1.contains(REPLY_OK_ZERO) {
            fails.push(format!(
                "service call {what}: want `{REPLY_OK_ZERO}...`, got {}",
                r.1.trim()
            ));
        }
    }
    for want in MUST_COUNT {
        if !services_log.lines().any(|l| without_stamp(l) == *want) {
            fails.push(format!("counter line missing: {want}"));
        }
    }
    fails
}

/// `cmd package list packages`: exit 0 and the fixture's `package:` line. Without the hook libbinder answers AOSP's default text with exit 0, which fails here.
fn list_verdict(list: &Run) -> Vec<String> {
    let want = format!("package:{APP}");
    if list.0 && list.1.lines().any(|l| l == want) {
        return Vec::new();
    }
    vec![format!(
        "cmd package list packages: want exit 0 and `{want}`, got {}",
        list.1.trim()
    )]
}

/// The same command as an app uid: AOSP's shell check refuses it (`Failure calling service package` from cmd, exit non-zero) and no `package:` line is printed.
/// The volume listener (client `volume`): the registry took the listener, and the writes came back as their commits, the duplicate write none.
fn volume_verdict(volume: &Run) -> Vec<String> {
    let mut fails = Vec::new();
    if !volume.0 {
        fails.push(format!("volume client exited unsuccessfully: {}", volume.1));
    }
    for want in ["client: pass volume:register", "client: pass volume:events"] {
        if !volume.1.lines().any(|l| l.starts_with(want)) {
            fails.push(format!("volume: no `{want}` line in {}", volume.1));
        }
    }
    fails
}

fn refusal_verdict(refused: &Run) -> Vec<String> {
    let listed = refused.1.lines().any(|l| l.starts_with("package:"));
    if !refused.0 && !listed && refused.1.contains("Failure calling service package") {
        return Vec::new();
    }
    vec![format!(
        "cmd package list packages as an app uid: want a refusal (exit non-zero, `Failure calling service package`, no package line), got {}",
        refused.1.trim()
    )]
}

/// atl-system-services `host` as the broker's [`atl_broker::Spawn`] (uid system, domain system_server): the device ABIs `abis` (`<abi>=<isa>`), the keyboard maps and Generic.kl read from `keychars` (shown read-only at its own path) and `extra` arguments (`--session`, `--launch`).
pub(crate) fn system_services_spawn(
    host: &Path,
    abis: &[String],
    keychars: &Path,
    extra: &[&str],
    env: &[(String, String)],
) -> Result<atl_broker::Spawn> {
    let mut cmd = Command::new(host);
    for a in abis {
        cmd.arg("--abi").arg(a);
    }
    cmd.arg("--keychars")
        .arg(keychars)
        // AOSP's keyboards dir holds the layout too
        .arg("--keylayout")
        .arg(keychars.join("Generic.kl"))
        .args(extra)
        .envs(env.iter().cloned());
    let mut s = binder::spawn_of(&cmd, AID_SYSTEM, atl_sepolicy::domains::SYSTEM_SERVER)?;
    s.mounts.extend(atl_broker::tree_mounts(keychars)?);
    Ok(s)
}

/// Runs the stage; the passes are printed, the failures returned. `host_arch`: the arches.toml `[host]` row the services run on; the device ABIs the services get are its rows (atld_run::device_abis).
/// `break_install`: `Install` is answered with atld's installer-exit error; the stage then passes only if the services exit unsuccessfully before `ready` and log no installed package.
#[allow(clippy::too_many_arguments)]
pub fn stage(
    root: &Path,
    out: &Path,
    host_arch: &str,
    b: &Broker,
    env: &[(String, String)],
    service: &Path,
    cmd_bin: &Path,
    test_root: &Path,
    break_install: bool,
) -> Result<Vec<String>> {
    let arches = crate::arches::load(root)?;
    ensure!(
        crate::arches::find_host(&arches, host_arch).is_some(),
        "{host_arch}: no {} row with [host]",
        crate::arches::FILE
    );
    let host = packages::bin(root, out, PACKAGE, SYSTEM_SERVICES)?;
    // the services read their .kcm maps from one directory: AOSP's keyboards dir holds both
    let keychars = tree::keyboards(&Layout::of(root)?);
    for (file, _) in atl::KEYBOARD_FILES {
        let path = keychars.join(file);
        ensure!(path.is_file(), "missing input {}", path.display());
    }
    let client = packages::bin(root, out, PACKAGE, "atl-services-client")?;
    let services_log = test_root.join("services.log");
    // the test package, installed for real: its manifest linked into a code-less APK, the installer run over it in its profile (the harness does atld's installd work here); the services
    // decode the frames at their start (control Install), as under atld
    let frames = crate::installer::install_fixture(
        root,
        host_arch,
        out,
        b,
        &test_root.join("install"),
        &fixture_manifest(),
    )
    .context("installing the test package")?;
    let (control_ours, control_theirs) = socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let abis: Vec<String> = crate::atld_run::device_abis(&arches, host_arch)?
        .iter()
        .map(|a| format!("{}={}", a.abi, a.isa))
        .collect();
    let mut services_spawn = system_services_spawn(
        &host,
        &abis,
        &keychars,
        &["--session", "0", "--launch", APP],
        env,
    )?;
    // what the services read by path, read-only at their own paths: the installer's frames
    services_spawn.mounts.push(atl_broker::Mount {
        host: frames.clone(),
        at: frames.clone(),
        writable: false,
    });
    services_spawn.stdin = Some(control_theirs);
    services_spawn.stdout = Stdio::inherit();
    services_spawn.stderr = std::fs::File::create(&services_log)?.into();
    // the process the services start: the client, as the package's uid; the handler sends its Process here
    let (started_tx, started_rx) = channel::<Process>();
    let client_log = test_root.join("client-app.log");
    // the harness is atld for this stage: what the services start, it spawns; it kills nothing (the client ends by itself)
    let serve = |tx: Sender<Process>| {
        let handle = |request: Request| match request {
            Request::Start(start) => {
                let Some(seq) = start
                    .args
                    .iter()
                    .find_map(|a| a.strip_prefix(SEQ_ARG))
                    .map(str::to_owned)
                else {
                    return Response::Error {
                        message: format!("no {SEQ_ARG}<startSeq> in {:?}", start.args),
                    };
                };
                let mut app = Command::new(&client);
                app.envs(env.iter().cloned()).args([
                    "app",
                    "--package",
                    &start.package,
                    "--uid",
                    &start.uid.to_string(),
                    "--activity",
                    ACTIVITY,
                    "--start-seq",
                    &seq,
                ]);
                match binder::spawn_logged(
                    b,
                    &app,
                    start.uid,
                    atl_sepolicy::domains::UNTRUSTED_APP,
                    &client_log,
                ) {
                    Ok(p) => {
                        // the tag binderd reports, as atld answers
                        let pid = p.host_pid;
                        tx.send(p).ok();
                        Response::Started { pid }
                    }
                    Err(e) => Response::Error {
                        message: format!("{e:#}"),
                    },
                }
            }
            Request::Kill { pid } => Response::Error {
                message: format!("the services stage starts no process it kills (pid {pid})"),
            },
            // session 0 was installed before the services started: its frames; no file moves (the client reads no package file)
            // atld's answer when atl-installer exits non-zero (atld main.rs, control Install)
            Request::Install { session: 0 } if break_install => Response::Error {
                message: "session 0: atl-installer exited exit status: 1: (break-install)"
                    .to_owned(),
            },
            Request::Install { session: 0 } => Response::Staged {
                frames: frames.display().to_string(),
            },
            Request::Commit {
                session: 0, uid, ..
            } if uid == APP_UID => Response::Committed,
            other => Response::Error {
                message: format!(
                    "the services stage holds session 0 for uid {APP_UID} only ({other:?})"
                ),
            },
        };
        // the services ending their end of the socket is how the loop stops; any other error is theirs to report
        let result = control::serve_lanes(control_ours, handle, handle, handle, handle, handle);
        drop(result);
    };
    std::thread::scope(|scope| -> Result<Vec<String>> {
        scope.spawn(|| serve(started_tx));
        let Process {
            child: mut services,
            ..
        } = b
            .spawn(services_spawn)
            .context("starting atl-system-services")?;
        let start = Instant::now();
        while !std::fs::read_to_string(&services_log)?.contains("services: ready") {
            if let Some(s) = services.try_wait()? {
                let text = std::fs::read_to_string(&services_log)?;
                if break_install {
                    // nothing registered: no install line (install.rs logs one per record) and the exit is a failure
                    if !s.success() && !text.contains("services: install ") {
                        println!(
                            "services: break-install: PASS exited {s} before ready, no package installed: {}",
                            text.lines().last().unwrap_or("").trim()
                        );
                        return Ok(Vec::new());
                    }
                    return Ok(vec![format!(
                        "break-install: exited {s} with an install logged: {}",
                        text.trim()
                    )]);
                }
                return Ok(vec![format!(
                    "atl-system-services exited {s}: {}",
                    std::fs::read_to_string(&services_log)?.trim()
                )]);
            }
            if start.elapsed() > READY {
                let _ = services.kill();
                let _ = services.wait();
                return Ok(vec![format!(
                    "atl-system-services not ready after {READY:?}"
                )]);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if break_install {
            let _ = services.kill();
            let _ = services.wait();
            return Ok(vec![
                "break-install: the services became ready after a failed install".to_owned(),
            ]);
        }

        let codes = Command::new(&client)
            .arg("codes")
            .envs(env.iter().cloned())
            .output()?;
        let codes = String::from_utf8_lossy(&codes.stdout).into_owned();
        // the services' `--launch` made them ask for the app process: the client the handler spawned
        let app: Run = match started_rx.recv_timeout(READY) {
            Ok(mut p) => {
                let status = wait(&mut p.child, CLIENT_LIMIT)?;
                let text = std::fs::read_to_string(&client_log)?;
                match status {
                    Some(s) => (s.success(), text),
                    None => (false, format!("{text}(killed after {CLIENT_LIMIT:?})")),
                }
            }
            Err(_) => (
                false,
                format!("the services did not start a process within {READY:?}"),
            ),
        };
        let mut system = Command::new(&client);
        system.envs(env.iter().cloned()).arg("system");
        // a system uid client that is not system_server: atld's system_app
        let system = run(
            b,
            system,
            (AID_SYSTEM, atl_sepolicy::domains::SYSTEM_APP),
            &test_root.join("client-system.log"),
            CLIENT_LIMIT,
        )?;
        // the volume listener (A23 slice 5): a system uid client registers with atl.audio_volume and gets the commits of its writes
        let mut volume_cmd = Command::new(&client);
        volume_cmd.envs(env.iter().cloned()).arg("volume");
        let volume = run(
            b,
            volume_cmd,
            (AID_SYSTEM, atl_sepolicy::domains::SYSTEM_APP),
            &test_root.join("client-volume.log"),
            CLIENT_LIMIT,
        )?;
        let call = |method: &str, args: &[&str], log: &str| -> Result<Run> {
            let Some(c) = code(&codes, method) else {
                return Ok((
                    false,
                    format!("no transaction code for {method} in {codes:?}"),
                ));
            };
            let mut cmd = Command::new(service);
            cmd.envs(env.iter().cloned())
                // `--`: service parses options with getopt, which would take the argument -1 for one
                .args(["--", "call", "package", &c])
                .args(args);
            run(
                b,
                cmd,
                (AID_SHELL, atl_sepolicy::domains::SHELL),
                &test_root.join(log),
                CLIENT_LIMIT,
            )
        };
        // hasSystemFeature(String name = null, int version = 0); getApplicationInfo(String packageName = null, long flags = 0, int userId = 0)
        let feature = call(
            "hasSystemFeature",
            &["i32", "-1", "i32", "0"],
            "service-feature.log",
        )?;
        let info = call(
            "getApplicationInfo",
            &["i32", "-1", "i64", "0", "i32", "0"],
            "service-info.log",
        )?;
        // AOSP's `cmd` as shell: the package service answers it through the shell-command hook (PackageManagerShellCommand.runListPackages)
        let list_cmd = || {
            let mut c = Command::new(cmd_bin);
            c.envs(env.iter().cloned())
                .args(["package", "list", "packages"]);
            c
        };
        let list = run(
            b,
            list_cmd(),
            (AID_SHELL, atl_sepolicy::domains::SHELL),
            &test_root.join("cmd-list.log"),
            CLIENT_LIMIT,
        )?;
        // the same command as an app uid: AOSP's ibinder.cpp refuses any caller but root and shell before the hook runs
        let refused = run(
            b,
            list_cmd(),
            (APP_UID, atl_sepolicy::domains::UNTRUSTED_APP),
            &test_root.join("cmd-list-app.log"),
            CLIENT_LIMIT,
        )?;

        // the services' end of the control socket closes with them, which ends the handler's loop (the scope waits for it)
        let _ = services.kill();
        services.wait()?;
        let log = std::fs::read_to_string(&services_log)?;
        for l in app
            .1
            .lines()
            .chain(system.1.lines())
            .chain(volume.1.lines())
            .filter(|l| l.starts_with("client: pass"))
        {
            println!("binder: services {}", l.trim_start_matches("client: "));
        }
        let mut fails = verdict(&app, &system, &feature, &info, &log);
        fails.extend(list_verdict(&list));
        fails.extend(refusal_verdict(&refused));
        fails.extend(volume_verdict(&volume));
        if fails.is_empty() {
            println!(
                "binder: services pass (the services started the app through process control; null String in, null parcelable out through `service call`; unimplemented calls counted; `cmd package list packages` lists the package, and an app uid is refused)"
            );
        }
        Ok(fails)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each check fires on its own: a failed client check, a client that died, a reply that is not 0 + 0, a missing counter line.
    #[test]
    fn verdicts() {
        let ok: Run = (true, "client: pass getService activity, package\n".into());
        let reply: Run = (true, format!("{REPLY_OK_ZERO}\n"));
        let log = MUST_COUNT.join("\n");
        assert!(verdict(&ok, &ok, &reply, &reply, &log).is_empty());
        assert_eq!(
            verdict(
                &(false, "client: FAIL x y\n".into()),
                &ok,
                &reply,
                &reply,
                &log
            )
            .len(),
            1
        );
        assert_eq!(
            verdict(&ok, &(false, "Error: boom".into()), &reply, &reply, &log).len(),
            1
        );
        assert_eq!(
            verdict(
                &ok,
                &ok,
                &(true, "Result: Parcel(fffffff6 '....')".into()),
                &reply,
                &log
            )
            .len(),
            1
        );
        assert_eq!(verdict(&ok, &ok, &reply, &reply, MUST_COUNT[0]).len(), 1);
        assert_eq!(
            code(
                "code getApplicationInfo 9\ncode hasSystemFeature 105\n",
                "hasSystemFeature"
            )
            .as_deref(),
            Some("105")
        );
    }

    /// The list check fires on a failed exit, on the default text of an unhooked service, and passes on the fixture's line.
    #[test]
    fn list_names_the_fixture() {
        assert!(list_verdict(&(true, format!("package:{APP}\n"))).is_empty());
        assert_eq!(list_verdict(&(false, format!("package:{APP}\n"))).len(), 1);
        assert_eq!(
            list_verdict(&(true, "No shell command implementation.\n".into())).len(),
            1
        );
    }

    /// The refusal check passes only on a failed exit, cmd's shell-check line and no package line.
    #[test]
    fn refusal_names_the_shell_check() {
        let refusal = (
            false,
            "cmd: Failure calling service package: Operation not permitted (1)\n".to_owned(),
        );
        assert!(refusal_verdict(&refusal).is_empty());
        assert_eq!(
            refusal_verdict(&(true, format!("package:{APP}\n"))).len(),
            1
        );
        assert_eq!(
            refusal_verdict(&(false, format!("package:{APP}\n"))).len(),
            1
        );
    }
}
