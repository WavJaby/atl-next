// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test desktop-entry`: the launcher entries of installed apps, through `run-apk` on one data root, in the run's own desktop home (`<run-apk scratch>/desktop-home`, never the developer's).
//! Launch 1 installs the app-data fixture: entry + icon, the icon drawn by the installer. Launch 2: nothing drawn, `desktop: keep`. Launch 3, with the first app's code removed and a second
//! package launched: the first app's entry and icon are gone. Launch 4 with `[desktop] entries = false` in apps.toml: no entry of the second.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::atld_run::Runtime;
use crate::{run_apk, verdict};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, aapt2, d8 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Deliberate failure: atld skips the boot's sync, so the removed app's entry stays.
    #[arg(long)]
    break_sync: bool,
}

const FIXTURE: &str = "xtask-harness/testdata/app-data";
/// The fixture's manifest package and label (testdata/app-data AndroidManifest.xml).
const PACKAGE: &str = "com.example.atldata";
const LABEL: &str = "ATL app data test";
/// The second package: the same fixture under another manifest package.
const OTHER: &str = "com.example.atlother";

/// The fixture copied to `dir` as package [`OTHER`], its activity still the fixture's class.
fn other_fixture(from: &Path, dir: &Path) -> Result<()> {
    if dir.exists() {
        xtask::out::remove_tree(dir)?;
    }
    copy(from, dir)?;
    let manifest = dir.join("AndroidManifest.xml");
    let text = std::fs::read_to_string(&manifest)?
        .replace(
            &format!("package=\"{PACKAGE}\""),
            &format!("package=\"{OTHER}\""),
        )
        .replace("\".DataMain\"", &format!("\"{PACKAGE}.DataMain\""));
    std::fs::write(manifest, text)?;
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from).with_context(|| from.display().to_string())? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let rt = Runtime::new(
        root,
        "run-apk",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "desktop-entry",
        false,
    )?;
    let out = rt.out.clone();
    let work = out.join("desktop-entry");
    let build = |fixture: &Path, name: &str| -> Result<PathBuf> {
        rt.apk.build(fixture, &work.join(name), &[], None, None)
    };
    let apk = build(&root.join(FIXTURE), "apk")?;
    other_fixture(&root.join(FIXTURE), &work.join("other-src"))?;
    let other = build(&work.join("other-src"), "other-apk")?;

    let data_root = work.join("data-root");
    let scratch = out.join("run-apk").join("scratch");
    let home = scratch.join("desktop-home");
    let config = work.join("config");
    for dir in [&data_root, &home, &config] {
        if dir.exists() {
            xtask::out::remove_tree(dir)?;
        }
    }
    std::fs::create_dir_all(&data_root)?;
    std::fs::create_dir_all(config.join("atl"))?;
    let env = vec![(
        "XDG_CONFIG_HOME".to_owned(),
        config.to_string_lossy().into_owned(),
    )];
    let mut whys = Vec::new();
    // atld's log of one launch of `apk`
    let launch = |apk: &Path| -> Result<String> {
        let launch = run_apk::Args::driven(
            apk,
            &args.host,
            Some(out.clone()),
            args.java_out.clone(),
            false,
            false,
        )
        .with_reused_data_root(&data_root)
        .with_desktop_gate(&env, args.break_sync);
        let code = run_apk::run(root, &launch)?;
        let log = std::fs::read_to_string(scratch.join("atld.log")).unwrap_or_default();
        for line in log.lines().filter(|l| l.contains("desktop: ")) {
            println!("desktop-entry: {line}");
        }
        anyhow::ensure!(
            code == ExitCode::SUCCESS,
            "run-apk {} failed",
            apk.display()
        );
        Ok(log)
    };
    let entry = |package: &str| home.join(format!("applications/atl.{package}.desktop"));
    let icon = |package: &str| home.join(format!("icons/hicolor/256x256/apps/atl.{package}.png"));
    let drawn = format!("desktop: render icons: /data/app/{PACKAGE}");
    let kept = format!("desktop: keep {PACKAGE}:");

    let first = launch(&apk)?;
    let text = std::fs::read_to_string(entry(PACKAGE)).unwrap_or_default();
    // the window's app id is atl_platform_types::app_id (atl-composer start.rs), the entry's StartupWMClass
    let app_id = "atl.com.example.atldata";
    for want in [
        format!("Name={LABEL}"),
        format!("Icon={app_id}"),
        format!("StartupWMClass={app_id}"),
        format!("X-ATL-DataRoot={}", data_root.display()),
    ] {
        if !text.lines().any(|l| l == want) {
            whys.push(format!("launch 1: the entry has no line {want:?}"));
        }
    }
    let exec_end = format!(" run --data-root {} {PACKAGE}", data_root.display());
    if !text
        .lines()
        .any(|l| l.starts_with("Exec=") && l.ends_with(&exec_end))
    {
        whys.push(format!("launch 1: no Exec line ending {exec_end:?}"));
    }
    if !std::fs::read(icon(PACKAGE)).is_ok_and(|b| b.starts_with(b"\x89PNG")) {
        whys.push("launch 1: no PNG icon".to_owned());
    }
    if !first.contains("desktop: render icons: ") {
        whys.push("launch 1: the installer was not asked to draw".to_owned());
    }

    let second = launch(&apk)?;
    if second.contains(&drawn) {
        whys.push("launch 2: the unchanged app's icon was drawn again".to_owned());
    }
    if !second.contains(&kept) {
        whys.push(format!("launch 2: no {kept:?} line"));
    }

    xtask::out::remove_tree(&data_root.join("apps").join(PACKAGE))?;
    launch(&other)?;
    if entry(PACKAGE).exists() || icon(PACKAGE).exists() {
        whys.push("launch 3: the removed app's entry or icon stayed".to_owned());
    }
    if !entry(OTHER).exists() {
        whys.push("launch 3: the second app has no entry".to_owned());
    }

    std::fs::write(config.join("atl/apps.toml"), "[desktop]\nentries = false\n")?;
    launch(&other)?;
    if entry(OTHER).exists() {
        whys.push("launch 4: entries = false left the entry".to_owned());
    }

    if whys.is_empty() {
        println!(
            "desktop-entry: pass (entry + icon on install; unchanged app kept, not drawn; removed app's entry gone; setting off leaves none)"
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", verdict::gate("desktop-entry", &whys));
    Ok(ExitCode::FAILURE)
}
