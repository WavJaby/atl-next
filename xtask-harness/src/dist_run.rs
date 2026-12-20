// SPDX-License-Identifier: AGPL-3.0-or-later
//! The runtime half of `cargo xtask test dist` (plan remote-install RI2a): the install tree, copied to a place of its own, starts fossify-math through its own `bin/atl run` on a fresh data root.
//! The copy proves the tree relocatable (no run reads the build dir through the manifest's files); the data root is `out_run::fresh_root`'s (a clean install, never kept).
//! The app's window maps in a headless compositor of the gate. The run passes when the app reports resume, the services settle and the app presents a frame.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use atl_diag::logfiles::read;

use crate::atld_run::{Run, last_resumed, settled};
use crate::dist::Built;
use crate::nested_wayland::{NestedCompositor, dying_with_parent};
use crate::run_apk::presented_after;
use crate::{session_bus, window};

/// The row the tree runs: a small app with a Java UI and no audio.
const APP: &str = "fossify-math";

/// How the run ended.
pub struct Verdict {
    pub ok: bool,
    /// One line: the activity that resumed, or what went wrong.
    pub line: String,
}

/// Copies the tree of `built` to `<run dir>/dist-extract` and runs [`APP`] from there.
pub fn run(root: &Path, built: &Built) -> Result<Verdict> {
    let (data_root, _held) = xtask::out_run::fresh_root(root, "dist-fossify-math")?;
    let run_dir = data_root.parent().context("the data root has no parent")?;
    let extract = run_dir.join("dist-extract");
    if extract.exists() {
        std::fs::remove_dir_all(&extract)
            .with_context(|| format!("removing {}", extract.display()))?;
    }
    copy_tree(&built.dest, &extract)?;
    let (row, files) = xtask::test_apks::ensure(root, APP)?;
    let apks: Vec<PathBuf> = files.into_iter().map(|(_, path)| path).collect();
    ensure!(!apks.is_empty(), "{APP}: the row has no file");
    let scratch = run_dir.join("dist-run");
    std::fs::create_dir_all(&scratch)?;
    // atld's runtime root is `atl run`'s own: `<data root>/run/root`
    let run = Run {
        root: data_root.join("run/root"),
        scratch: scratch.clone(),
        packages: Vec::new(),
        launch: Some(row.package.clone()),
        shell: None,
        log_tags: String::new(),
    };
    let nested = NestedCompositor::start(&scratch.join("nested"))?;
    let mut cmd = Command::new(extract.join("bin/atl"));
    cmd.arg("run")
        .arg("--data-root")
        .arg(&data_root)
        .arg("--desktop-home")
        .arg(scratch.join("desktop-home"))
        .args(&apks)
        .env("WAYLAND_DISPLAY", &nested.socket)
        .env("DBUS_SESSION_BUS_ADDRESS", session_bus::no_bus(&scratch));
    let log = std::fs::File::create(run.atld_log())?;
    // `atl run` execs atld: the child is atld, ended with the harness (the broker's die-with-parent)
    let mut atld = dying_with_parent(&cmd, "KILL")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("starting {}", extract.join("bin/atl").display()))?;
    let services_log = run.log("services");
    let app_log = run.log(&row.package);
    let started = Instant::now();
    let verdict = loop {
        let services = read(&services_log);
        if let Some(resumed) = last_resumed(&services)
            && settled(&services)
            && presented_after(&read(&app_log), 0)
        {
            break Verdict {
                ok: true,
                line: format!("{} resumed, settled, presented", resumed.class),
            };
        }
        if let Some(status) = atld.try_wait()? {
            break Verdict {
                ok: false,
                line: format!("atld ended on its own: {status}{}", tail(&run.atld_log())),
            };
        }
        if run.app_ended() {
            // the services name a crash before atld sees the process end
            let crash = services
                .lines()
                .find(|l| l.contains("crash report"))
                .map(|l| format!(": {}", l.chars().take(400).collect::<String>()))
                .unwrap_or_default();
            break Verdict {
                ok: false,
                line: format!(
                    "the app ended before it was presented{crash}{}",
                    tail(&run.atld_log())
                ),
            };
        }
        if started.elapsed() > window::LIMIT {
            break Verdict {
                ok: false,
                line: format!(
                    "no resumed, settled and presented app within {} s{}",
                    window::LIMIT.as_secs(),
                    tail(&run.atld_log())
                ),
            };
        }
        std::thread::sleep(window::POLL);
    };
    if atld.try_wait()?.is_none() {
        run.stop(&mut atld)?;
    }
    Ok(verdict)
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
