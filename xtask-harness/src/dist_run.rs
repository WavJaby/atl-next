// SPDX-License-Identifier: AGPL-3.0-or-later
//! The runtime half of `cargo xtask test dist` (plan remote-install RI2a): the install tree, copied to a place of its own, starts fossify-math through its own `bin/atl run` on a fresh data root.
//! The copy proves the tree relocatable (no run reads the build dir through the manifest's files); the data root is `out_run::fresh_root`'s (a clean install, never kept).
//! The app's window maps in a headless compositor of the gate. The run passes when the app reports resume, the services settle and the app presents a frame,
//! and a second `atl run` of another installed package on that data root joins the running atld.
//! Then the background commands ([`background`]): `atl start` / `status` / `stop`, and a closed window that leaves atld running.
//! Then when a run ends by itself ([`idle`]): after its idle time, never while something holds it (testdata/idle), and at once under `atl run`'s policy when the app fails.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl_data_root::holder::ENDING;
use atl_diag::logfiles::read;

use crate::atld_run::{Run, last_resumed, settled};
use crate::dist::Built;
use crate::nested_wayland::{NestedCompositor, dying_with_parent};
use crate::run_apk::presented_after;
use crate::wayland_proxy::Proxy;
use crate::window::capture::TO_FRONT_LINE;
use crate::{session_bus, window};

/// atld's line for a last app's end under `--idle-exit never`.
const GOES_ON: &str = "the run goes on (--idle-exit never)";
/// The same under the setting's default.
const ENDS_LATER: &str = "the run ends in 2h (--idle-exit 2h)";

/// [`idle`]'s app: a launcher activity per thing that holds a run, or does not.
const IDLE_FIXTURE: &str = "xtask-harness/testdata/idle";
const IDLE_APP: &str = "com.example.atlidle";
/// The idle time of [`idle`]'s runs, as `--idle-exit` takes it and as a duration.
const IDLE_ARG: &str = "10s";
const IDLE: Duration = Duration::from_secs(10);
/// How long a held run is watched: past [`IDLE`] twice over, so an end after the idle time cannot be missed.
const HELD: Duration = Duration::from_secs(25);

/// The row the tree runs: a small app with a Java UI and no audio.
const APP: &str = "fossify-math";

/// The row installed before it, then started by a second `atl run` while [`APP`] runs: its launcher activity is its Task's root for good (no splash that finishes), so a second start is AOSP's "to front".
const OTHER: &str = "material-catalog";

/// How the run ended.
pub struct Verdict {
    pub ok: bool,
    /// One line: the activity that resumed, or what went wrong.
    pub line: String,
}

/// Copies the tree of `built` to `<run dir>/dist-extract` and runs it from there on one data root: [`OTHER`] first, only to have it installed, then [`APP`], which [`joined`] adds the other one to.
/// `break_idle_exit` (`test dist --break idle-exit`): the running atld is never told `never`, so the window's close ends it and the gate goes red.
pub fn run(root: &Path, built: &Built, break_idle_exit: bool) -> Result<Verdict> {
    let (data_root, _held) = xtask::out_run::fresh_root(root, "dist-fossify-math")?;
    let run_dir = data_root.parent().context("the data root has no parent")?;
    let extract = run_dir.join("dist-extract");
    if extract.exists() {
        std::fs::remove_dir_all(&extract)
            .with_context(|| format!("removing {}", extract.display()))?;
    }
    copy_tree(&built.dest, &extract)?;
    let scratch = run_dir.join("dist-run");
    std::fs::create_dir_all(&scratch)?;
    let nested = NestedCompositor::start(&scratch.join("nested"))?;
    let site = Site {
        atl: extract.join("bin/atl"),
        data_root,
        wayland: nested.socket.clone(),
        scratch,
    };
    let (other, mut atld) = site.start(root, OTHER)?;
    let verdict = shown(&other, &mut atld)?;
    if atld.try_wait()?.is_none() {
        other.stop(&mut atld)?;
    }
    if !verdict.ok {
        return Ok(verdict);
    }
    let (run, mut atld) = site.start(root, APP)?;
    let mut verdict = shown(&run, &mut atld)?;
    if verdict.ok {
        match joined(&site, &run, &mut atld, package_of(&other)?) {
            Ok(line) => verdict.line = format!("{}; {line}", verdict.line),
            Err(e) => {
                verdict = Verdict {
                    ok: false,
                    line: format!("joining the running atld: {e:#}{}", tail(&run.atld_log())),
                }
            }
        }
    }
    if atld.try_wait()?.is_none() {
        run.stop(&mut atld)?;
    }
    if verdict.ok {
        // one proxy for every window from here on: it sends their close
        let proxy = window::start_proxy(&site.wayland)?;
        let site = Site {
            wayland: proxy.listen.clone(),
            ..site
        };
        let package = package_of(&run)?;
        let ran = background(&site, &proxy, package, break_idle_exit)
            .context("background")
            .and_then(|first| {
                let then = idle(&site, &proxy, root, built, package).context("idle")?;
                Ok(format!("{first}; {then}"))
            });
        match ran {
            Ok(line) => verdict.line = format!("{}; {line}", verdict.line),
            Err(e) => {
                verdict = Verdict {
                    ok: false,
                    line: format!("{e:#}"),
                }
            }
        }
    }
    Ok(verdict)
}

/// `atl start` -> `status` idle, `atl run` joins, the window's close leaves atld running, `atl stop` frees the lock with no process left; then `atl run` first and `atl start` after it, with the same close.
/// `site`'s windows go through `proxy`, which sends their close.
fn background(site: &Site, proxy: &Proxy, package: &str, break_idle_exit: bool) -> Result<String> {
    site.expect_status(3, "atl: not running")?;

    let mut start = site.atl("start");
    start.args(["--idle-exit", "never"]);
    let (run, mut atld) = site.spawn(&start, "background", package)?;
    site.owns(&run, &mut atld)?;
    let pid = atld.id();
    let idle = format!("atl: atld pid {pid}, idle-exit never, idle (no app process)");
    site.expect_status(0, &idle)?;
    site.click(package)?;
    close_stays(proxy, &run, &mut atld, GOES_ON).context("`atl start`, then `atl run`")?;
    site.expect_status(0, &idle)?;
    site.stop(&mut atld)
        .context("`atl start`, then `atl run`")?;

    let mut cmd = site.atl_run();
    cmd.arg(package);
    let (run, mut atld) = site.spawn(&cmd, "background-run", package)?;
    site.owns(&run, &mut atld)?;
    if !break_idle_exit {
        let said = site.said("start", 0)?;
        // no value and no `apps.toml`: the setting's default
        let want = format!("atl: atld pid {} runs already: idle-exit 2h", atld.id());
        ensure!(said == want, "`atl start` said `{said}`, want `{want}`");
    }
    close_stays(proxy, &run, &mut atld, ENDS_LATER).context("`atl run`, then `atl start`")?;
    site.stop(&mut atld)
        .context("`atl run`, then `atl start`")?;
    Ok(format!(
        "`atl start` atld {pid} idle, joined, outlived its window and stopped; `atl run` then `atl start` stayed too"
    ))
}

/// Once the package is shown, closes its window: nothing is in use and atld stays, saying `stays`.
fn close_stays(proxy: &Proxy, run: &Run, atld: &mut Child, stays: &str) -> Result<()> {
    let verdict = shown(run, atld)?;
    ensure!(verdict.ok, "{}", verdict.line);
    // only what follows the close: a bare `atl start` says the same at its boot
    let before = read(&run.atld_log()).len();
    proxy.inject_toplevel_close()?;
    let deadline = Instant::now() + window::LIMIT;
    while !read(&run.atld_log())
        .get(before..)
        .is_some_and(|after| after.contains(stays))
    {
        if let Some(status) = atld.try_wait()? {
            bail!(
                "atld ended after the window's close ({status}){}",
                tail(&run.atld_log())
            );
        }
        ensure!(
            Instant::now() < deadline,
            "no `{stays}` after the window's close{}",
            tail(&run.atld_log())
        );
        std::thread::sleep(window::POLL);
    }
    ensure!(atld.try_wait()?.is_none(), "atld ended after `{stays}`");
    Ok(())
}

/// Installs testdata/idle, then: `atl start` with a short idle time ends after it; a window, another app's window (`other`, installed before) and a foreground service each hold such a run past it, and the closed window's run then ends; an `atl run` whose app crashes, or has no such class, ends at once.
fn idle(site: &Site, proxy: &Proxy, root: &Path, built: &Built, other: &str) -> Result<String> {
    let apk = built.rt.apk.build(
        &root.join(IDLE_FIXTURE),
        &site.scratch.join("idle-apk"),
        &[],
        None,
        None,
    )?;
    let mut cmd = site.atl_run();
    cmd.arg(&apk);
    let (run, mut atld) = site.spawn(&cmd, "idle-install", IDLE_APP)?;
    site.owns(&run, &mut atld)?;
    let verdict = shown(&run, &mut atld)?;
    ensure!(verdict.ok, "installing {IDLE_APP}: {}", verdict.line);
    site.stop(&mut atld)?;

    let (run, mut atld) = short(site, "idle-alone")?;
    site.await_status(atld.id(), "idle (no app process), ends in ")?;
    ends_after_idle(&run, &mut atld, 0).context("`atl start` with no app")?;
    site.expect_status(3, "atl: not running")?;

    let keep = format!("foreground service {IDLE_APP}/{IDLE_APP}.Keep");
    let holders = [
        (".Window", format!("window of {IDLE_APP}")),
        (".Opener", format!("window of {other}")),
        (".Fgs", keep),
    ];
    for (activity, holder) in holders {
        let case = || format!("{IDLE_APP}/{activity} under `--idle-exit {IDLE_ARG}`");
        let (run, mut atld) = short(site, &format!("idle{activity}"))?;
        site.click(&format!("{IDLE_APP}/{activity}"))
            .with_context(case)?;
        let in_use = format!("in use: {holder}");
        site.await_status(atld.id(), &in_use).with_context(case)?;
        std::thread::sleep(HELD);
        ensure!(
            atld.try_wait()?.is_none(),
            "{}: atld ended while held{}",
            case(),
            tail(&run.atld_log())
        );
        site.await_status(atld.id(), &in_use).with_context(case)?;
        if activity == ".Window" {
            let from = read(&run.atld_log()).len();
            proxy.inject_toplevel_close()?;
            ends_after_idle(&run, &mut atld, from).with_context(case)?;
            site.expect_status(3, "atl: not running")?;
        } else {
            site.stop(&mut atld).with_context(case)?;
        }
    }

    for activity in [".Crash", ".Missing"] {
        let case = || format!("`atl run {IDLE_APP}/{activity}`");
        let mut cmd = site.atl_run();
        cmd.arg(format!("{IDLE_APP}/{activity}"));
        let (run, mut atld) = site.spawn(&cmd, &format!("idle{activity}"), IDLE_APP)?;
        ended(&run, &mut atld, window::LIMIT).with_context(case)?;
        let line = "nothing in use: the run ends (--idle-exit 0)";
        ensure!(
            read(&run.atld_log()).contains(line),
            "{}: no `{line}`{}",
            case(),
            tail(&run.atld_log())
        );
        site.expect_status(3, "atl: not running")?;
    }
    Ok(format!(
        "`--idle-exit {IDLE_ARG}` ended an idle run, was held by a window, another app's window and a foreground service for {HELD:?} each, and ended after the close; a crash and a missing class ended their `atl run`"
    ))
}

/// `atl start --idle-exit` [`IDLE_ARG`], once it holds the root.
fn short(site: &Site, name: &str) -> Result<(Run, Child)> {
    let mut start = site.atl("start");
    start.args(["--idle-exit", IDLE_ARG]);
    let (run, mut atld) = site.spawn(&start, name, IDLE_APP)?;
    site.owns(&run, &mut atld)?;
    Ok((run, atld))
}

/// `atld` ends with status 0 within `limit`.
fn ended(run: &Run, atld: &mut Child, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = atld.try_wait()? {
            break status;
        }
        ensure!(
            Instant::now() < deadline,
            "atld did not end within {limit:?}{}",
            tail(&run.atld_log())
        );
        std::thread::sleep(window::POLL);
    };
    ensure!(
        status.success(),
        "atld ended {status}{}",
        tail(&run.atld_log())
    );
    Ok(())
}

/// Nothing is in use from the log's offset `from` on: atld says so, stays for [`IDLE`], then ends.
fn ends_after_idle(run: &Run, atld: &mut Child, from: usize) -> Result<()> {
    let line = format!("nothing in use: the run ends in {IDLE_ARG} (--idle-exit {IDLE_ARG})");
    let deadline = Instant::now() + window::LIMIT;
    while !read(&run.atld_log())
        .get(from..)
        .is_some_and(|t| t.contains(&line))
    {
        ensure!(
            atld.try_wait()?.is_none() && Instant::now() < deadline,
            "no `{line}`{}",
            tail(&run.atld_log())
        );
        std::thread::sleep(window::POLL);
    }
    let said = Instant::now();
    ended(run, atld, IDLE + window::LIMIT)?;
    let after = said.elapsed();
    // the line was read up to a poll late
    ensure!(
        after >= IDLE - Duration::from_secs(1),
        "atld ended {after:.1?} after `{line}`"
    );
    let why = format!("run ends: nothing in use (--idle-exit {IDLE_ARG})");
    ensure!(
        read(&run.atld_log()).contains(&why),
        "no `{why}`{}",
        tail(&run.atld_log())
    );
    Ok(())
}

/// The copied tree's `atl` and what its runs share.
struct Site {
    atl: PathBuf,
    data_root: PathBuf,
    wayland: PathBuf,
    scratch: PathBuf,
}

impl Site {
    /// `atl run --data-root R`.
    fn atl_run(&self) -> Command {
        self.atl("run")
    }

    /// `atl <command> --data-root R`. The desktop's data home is the gate's in every run, also one that names no `--desktop-home`.
    fn atl(&self, command: &str) -> Command {
        let mut cmd = Command::new(&self.atl);
        cmd.arg(command)
            .arg("--data-root")
            .arg(&self.data_root)
            .env("XDG_DATA_HOME", self.scratch.join("xdg-data"))
            // the user's own `apps.toml` is not the gate's
            .env("XDG_CONFIG_HOME", self.scratch.join("xdg-config"))
            .env("WAYLAND_DISPLAY", &self.wayland)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                session_bus::no_bus(&self.scratch),
            );
        cmd
    }

    /// `atl run` of the APKs of test-apks.toml's row `name`.
    fn start(&self, root: &Path, name: &str) -> Result<(Run, Child)> {
        let (row, files) = xtask::test_apks::ensure(root, name)?;
        let apks: Vec<PathBuf> = files.into_iter().map(|(_, path)| path).collect();
        ensure!(!apks.is_empty(), "{name}: the row has no file");
        let mut cmd = self.atl_run();
        cmd.arg("--desktop-home")
            .arg(self.scratch.join("desktop-home"))
            .args(&apks);
        self.spawn(&cmd, name, &row.package)
    }

    /// `cmd`, an `atl run` that becomes the atld of `package`'s run; its own log goes to `<scratch>/<name>/`.
    fn spawn(&self, cmd: &Command, name: &str, package: &str) -> Result<(Run, Child)> {
        let scratch = self.scratch.join(name);
        std::fs::create_dir_all(&scratch)?;
        let run = Run {
            root: atl_data_root::run_root(&self.data_root),
            scratch,
            packages: Vec::new(),
            launch: Some(package.to_owned()),
            shell: None,
            log_tags: String::new(),
        };
        let log = std::fs::File::create(run.atld_log())?;
        // `atl run` execs atld: the child is atld, ended with the harness (the broker's die-with-parent)
        let atld = dying_with_parent(cmd, "KILL")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", self.atl.display()))?;
        Ok((run, atld))
    }

    /// `atl <command>` to its end, which must exit `code`: its output line.
    fn said(&self, command: &str, code: i32) -> Result<String> {
        let out = dying_with_parent(&self.atl(command), "KILL")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running atl {command}"))?;
        ensure!(
            out.status.code() == Some(code),
            "`atl {command}` ended {}, want {code}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// `atl status` says `want` (at once, or within the window limit: a killed process is reaped a moment later) and exits `code`.
    fn expect_status(&self, code: i32, want: &str) -> Result<()> {
        let deadline = Instant::now() + window::LIMIT;
        loop {
            let said = self.said("status", code)?;
            if said == want {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "`atl status` said `{said}`, want `{want}`"
            );
            std::thread::sleep(window::POLL);
        }
    }

    /// Waits (within the window limit) until `atl status` of the atld `pid` under [`IDLE_ARG`] says it has `what`.
    fn await_status(&self, pid: u32, what: &str) -> Result<()> {
        let head = format!("atl: atld pid {pid}, idle-exit {IDLE_ARG}, ");
        let deadline = Instant::now() + window::LIMIT;
        loop {
            let said = self.said("status", 0)?;
            if said.starts_with(&head) && said.contains(what) {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "`atl status` said `{said}`, want `{head}...{what}`"
            );
            std::thread::sleep(window::POLL);
        }
    }

    /// Waits until `atld` holds the data root and takes control connections.
    fn owns(&self, run: &Run, atld: &mut Child) -> Result<()> {
        let pid = atld.id().to_string();
        let deadline = Instant::now() + window::LIMIT;
        while atl_data_root::holder::holder(&self.data_root)?.as_deref() != Some(pid.as_str())
            || !run.control_accepts()
        {
            ensure!(
                atld.try_wait()?.is_none(),
                "atld ended before it held the root{}",
                tail(&run.atld_log())
            );
            ensure!(Instant::now() < deadline, "atld did not take the root");
            std::thread::sleep(window::POLL);
        }
        Ok(())
    }

    /// `atl stop`: `atld` ends with status 0, the lock is free, no process it ran is left.
    fn stop(&self, atld: &mut Child) -> Result<()> {
        let ran = window::capture::descendants(atld.id());
        ensure!(!ran.is_empty(), "no process under atld before `atl stop`");
        let said = self.said("stop", 0)?;
        let want = format!("atl: stopped atld pid {}", atld.id());
        ensure!(said == want, "`atl stop` said `{said}`, want `{want}`");
        ensure!(
            atl_data_root::holder::holder(&self.data_root)?.is_none(),
            "the data root is still locked after `atl stop`"
        );
        let status = atld.wait()?;
        ensure!(status.success(), "atld ended {status}");
        let deadline = Instant::now() + window::LIMIT;
        let left = || {
            ran.iter()
                .filter(|pid| Path::new(&format!("/proc/{pid}")).exists())
                .collect::<Vec<_>>()
        };
        while !left().is_empty() {
            ensure!(
                Instant::now() < deadline,
                "processes left after `atl stop`: {:?}",
                left()
            );
            std::thread::sleep(window::POLL);
        }
        self.expect_status(3, "atl: not running")
    }

    /// A menu entry's click while an atld holds the root: `atl run --data-root R <target>` to its end. Its output line and how long it took.
    fn click(&self, target: &str) -> Result<(String, Duration)> {
        let mut cmd = self.atl_run();
        cmd.arg(target);
        let started = Instant::now();
        let out = dying_with_parent(&cmd, "KILL")
            .stdin(Stdio::null())
            .output()
            .context("running the second atl")?;
        let took = started.elapsed();
        ensure!(
            out.status.success(),
            "`atl run {target}` ended {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok((String::from_utf8_lossy(&out.stdout).trim().to_owned(), took))
    }
}

fn package_of(run: &Run) -> Result<&str> {
    run.launch.as_deref().context("the run launches no package")
}

/// The clicks on the installed `package`'s entry while `run`'s atld holds the root: it starts there, then comes to front, by its package and by its launcher class (a second launcher entry's form); the lock stays the same atld's.
/// Then `stop`: a start sent after it is not taken, and a click meanwhile starts an atld of its own once the root is free, on the class it names.
fn joined(site: &Site, run: &Run, atld: &mut Child, package: &str) -> Result<String> {
    let holder = || atl_data_root::holder::holder(&site.data_root);
    let before = holder()?.context("no atld holds the data root")?;
    let (first, took) = site.click(package)?;
    // atl-am's `am: start <package>/<class> -> <START code>`
    let component = first
        .strip_suffix(" -> 0")
        .and_then(|l| l.rsplit_once(' '))
        .map(|(_, c)| c.to_owned())
        .with_context(|| format!("not a new start: {first}"))?;
    let app_log = run.log(package);
    let deadline = Instant::now() + window::LIMIT;
    loop {
        let services = read(&run.log("services"));
        if last_resumed(&services).is_some_and(|r| r.class.contains(package))
            && settled(&services)
            && presented_after(&read(&app_log), 0)
        {
            break;
        }
        ensure!(
            atld.try_wait()?.is_none(),
            "atld ended while {package} started"
        );
        ensure!(
            Instant::now() < deadline,
            "{package} did not resume, settle and present within {:?}",
            window::LIMIT
        );
        std::thread::sleep(window::POLL);
    }
    let mut again = Vec::new();
    for target in [package, component.as_str()] {
        let at = read(&app_log).len();
        let (line, took) = site.click(target)?;
        // ActivityManager.START_TASK_TO_FRONT
        ensure!(line.ends_with(" -> 2"), "{target} again: {line}");
        let deadline = Instant::now() + window::LIMIT;
        while !read(&app_log)
            .get(at..)
            .is_some_and(|t| t.lines().any(|l| l.contains(TO_FRONT_LINE)))
        {
            ensure!(
                Instant::now() < deadline,
                "{target} again: its window was not brought to front"
            );
            std::thread::sleep(window::POLL);
        }
        again.push(took);
    }
    let after = holder()?;
    ensure!(
        after.as_deref() == Some(before.as_str()),
        "the data root's atld changed: pid {before} -> {after:?}"
    );
    ensure!(run.control("stop")? == "ok", "atld refused `stop`");
    // answered `ending`, or not at all when atld was gone first
    let late = run.control(&format!("start {package}")).unwrap_or_default();
    ensure!(
        late.is_empty() || late == ENDING,
        "a start after `stop`: {late}"
    );
    let (own, mut next) = site.spawn(
        site.atl_run().arg(&component),
        &format!("{OTHER}-own"),
        package,
    )?;
    let opened = reopened(site, run, atld, &own, &mut next);
    if next.try_wait()?.is_none() {
        own.stop(&mut next)?;
    }
    opened.with_context(|| {
        format!(
            "`atl run {component}` after `stop`{}",
            tail(&own.atld_log())
        )
    })?;
    Ok(format!(
        "{component} joined atld {before} in {took:.2?}, to front in {again:.2?}, after stop {late:?}, then started by its own atld"
    ))
}

/// `next`, clicked while `atld` ends, takes the root over and shows its app.
fn reopened(site: &Site, run: &Run, atld: &mut Child, own: &Run, next: &mut Child) -> Result<()> {
    run.stop(atld)?;
    let deadline = Instant::now() + window::LIMIT;
    // both runs have one runtime root: only once the new atld has bound its socket are the logs there its own
    let pid = next.id().to_string();
    while atl_data_root::holder::holder(&site.data_root)?.as_deref() != Some(pid.as_str())
        || !own.control_accepts()
    {
        ensure!(
            next.try_wait()?.is_none(),
            "it ended before it held the root"
        );
        ensure!(Instant::now() < deadline, "it did not take the root over");
        std::thread::sleep(window::POLL);
    }
    let verdict = shown(own, next)?;
    ensure!(verdict.ok, "{}", verdict.line);
    Ok(())
}

/// Waits until the package `run` launched is resumed, settled and presented, or cannot be.
fn shown(run: &Run, atld: &mut Child) -> Result<Verdict> {
    let package = package_of(run)?;
    let services_log = run.log("services");
    let app_log = run.log(package);
    let started = Instant::now();
    loop {
        let services = read(&services_log);
        if let Some(resumed) = last_resumed(&services)
            && settled(&services)
            && presented_after(&read(&app_log), 0)
        {
            return Ok(Verdict {
                ok: true,
                line: format!("{} resumed, settled, presented", resumed.class),
            });
        }
        if let Some(status) = atld.try_wait()? {
            return Ok(Verdict {
                ok: false,
                line: format!("atld ended on its own: {status}{}", tail(&run.atld_log())),
            });
        }
        if run.app_ended() {
            // the services name a crash before atld sees the process end
            let crash = services
                .lines()
                .find(|l| l.contains("crash report"))
                .map(|l| format!(": {}", l.chars().take(400).collect::<String>()))
                .unwrap_or_default();
            return Ok(Verdict {
                ok: false,
                line: format!(
                    "the app ended before it was presented{crash}{}",
                    tail(&run.atld_log())
                ),
            });
        }
        if started.elapsed() > window::LIMIT {
            return Ok(Verdict {
                ok: false,
                line: format!(
                    "no resumed, settled and presented app within {} s{}",
                    window::LIMIT.as_secs(),
                    tail(&run.atld_log())
                ),
            });
        }
        std::thread::sleep(window::POLL);
    }
}

/// `cp -a`: modes and links as they are.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    let out = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", from.display()))
        .arg(to)
        .output()
        .context("running cp")?;
    ensure!(
        out.status.success(),
        "cp -a {} {}: {}",
        from.display(),
        to.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// The last lines of atld's log, for the verdict line of a failed run.
fn tail(log: &Path) -> String {
    let text = read(log);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(8);
    format!("\n{}", lines[start..].join("\n"))
}
