// SPDX-License-Identifier: AGPL-3.0-or-later
//! `xtask test shader-cache`: Mesa's disk cache works in an app process and is that package's own.
//! One fixture (xtask-harness/testdata/shader-cache) built as packages `one` and `two`, which link the same GLES program; two atld runs on one data root, `one` then `two` in each.
//! - start 1: both find their cache dir empty and load nothing from it: `two` comes after `one` stored the same program, so a shared cache would answer it;
//! - start 2: each loads the program from the cache (Mesa's own `cache_info` line), and finds only its own marker file beside it;
//! - host side: each package's dir ([`atl_data_root::xdg_cache_dir`]) holds its own marker and no other;
//! - host side: each package's `primary.prof` ([`atl_data_root::profile_cur_dir`]) is written when the fixture asks its ART for it (SIGUSR1; atld kills the app before an exit save), in AOSP's 015 format; its ref dir stays empty;
//! - the app's environment names one cache, the app's own ([`DATA_XDG_CACHE`], which fontconfig finds no other way), never the desktop's, and no home, as on a device.
//!
//! [`RENDER_ENV`]: the software driver, on every host: WSL's d3d12 driver stores next to nothing. It is the test environment's choice, the product sets none of it.
//! `--break-empty-cache` empties both dirs between the starts (a cache that does not last): start 2's checks must fail.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use atl_android_paths::DATA_XDG_CACHE;
use atl_layout::Layout;

use crate::atld_run::{Package, Run, Runtime};
use crate::wait::{LOOP_POLL, Miss, Wait, judge_checks, stopped_at, until_child};

#[derive(clap::Args)]
pub struct Args {
    /// The host arch (an arches.toml row with `[host]`): the default --out.
    #[arg(long)]
    host: String,
    /// Native build directory holding ART, servicemanager and the services (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/native/<host>).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Java pipeline build directory: boot jars, d8, aapt2 (default: this checkout's build dir, see `cargo xtask out show`; else <workspace>/out/java/build).
    #[arg(long)]
    java_out: Option<PathBuf>,
    /// Empty the cache dirs between the two starts (deliberate break): the second start's checks must fail.
    #[arg(long)]
    break_empty_cache: bool,
    /// Print the apps' whole logs.
    #[arg(long, short)]
    verbose: bool,
}

const FIXTURE: &str = "xtask-harness/testdata/shader-cache";
const BASE: &str = "com.example.atlshadercache";
const NAMES: [&str; 2] = ["one", "two"];
/// Two cold starts (ART without a boot image interprets framework.jar's class init), as `xtask test app`'s limit.
const LIMIT: Duration = Duration::from_secs(180);
/// Mesa stores on a queue thread after the draw returns: how long the driver's files may take to appear on the host once the apps are done.
const STORED: Duration = Duration::from_secs(20);
const TAIL: usize = 30;
const RENDER_ENV: [&str; 2] = ["GALLIUM_DRIVER=llvmpipe", "MESA_GLSL=cache_info"];

const TAG: &str = "AtlShaderCache: ";
/// Main.java `draw`: the uniform swizzled to bgra.
const PIXEL: &str = "AtlShaderCache: pixel 192,128,64,255";
/// Main.java prints every cache or home variable with its value; atld sets this one, with [`DATA_XDG_CACHE`].
const CACHE_VAR: &str = "AtlShaderCache: env XDG_CACHE_HOME=";
const EMPTY: &str = "AtlShaderCache: before -";
const DONE: &str = "AtlShaderCache: done";
/// Mesa src/compiler/glsl/shader_cache.cpp, `MESA_GLSL=cache_info`: a program found in the disk cache. Its `putting ... in cache` lines prove nothing: they come with the cache disabled too.
const HIT: &str = "loading shader program meta data from cache";
/// Mesa src/util/mesa_cache_db.c: the size of a database file's header; a file that holds an entry is longer.
const DB_HEADER: u64 = 20;

fn package(name: &str) -> String {
    format!("{BASE}.{name}")
}

/// The fixture's sources with package `name` in the manifest.
fn copy_as(root: &Path, work: &Path, name: &str) -> Result<PathBuf> {
    let src = work.join(format!("{name}-src"));
    let _ = std::fs::remove_dir_all(&src);
    crate::broadcast::copy_tree(&root.join(FIXTURE), &src)?;
    let path = src.join("AndroidManifest.xml");
    let text = std::fs::read_to_string(&path)?;
    let from = format!("package=\"{BASE}\"");
    ensure!(text.contains(&from), "{}: no {from}", path.display());
    std::fs::write(
        &path,
        text.replace(&from, &format!("package=\"{}\"", package(name))),
    )?;
    Ok(src)
}

/// Whether a file under `dir` holds a cache entry.
fn stored(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.metadata()
            .is_ok_and(|m| m.is_dir() && stored(&e.path()) || m.is_file() && m.len() > DB_HEADER)
    })
}

/// `primary.prof` in `cur` starts with AOSP's profile header: magic `pro\0`, version `015\0` (profile_compilation_info.cc kProfileMagic, kProfileVersion).
fn profile_ok(cur: &Path) -> bool {
    std::fs::read(cur.join("primary.prof")).is_ok_and(|b| b.starts_with(b"pro\x00015\x00"))
}

/// The markers (Main.java: a file named as its package) directly in `dir`, by fixture name.
fn markers(dir: &Path) -> Vec<&'static str> {
    NAMES
        .into_iter()
        .filter(|n| dir.join(package(n)).exists())
        .collect()
}

/// The `before` line's names that are the fixture's markers.
fn seen_markers(log: &str) -> Vec<&'static str> {
    let line = log
        .lines()
        .find_map(|l| l.split_once("AtlShaderCache: before "))
        .map_or("", |(_, names)| names);
    NAMES
        .into_iter()
        .filter(|n| line.split_whitespace().any(|w| w == package(n)))
        .collect()
}

/// One start's checks over an app's log: `first` = its cache was never written.
fn judge(first: bool, name: &'static str, log: &str) -> Vec<(String, bool)> {
    let start = if first { 1 } else { 2 };
    let mut rows = vec![
        ("draws the program", log.contains(PIXEL)),
        (
            "names its own cache home and no other cache or home",
            log.lines()
                .any(|l| l.ends_with(&format!("{CACHE_VAR}{DATA_XDG_CACHE}"))),
        ),
    ];
    if first {
        rows.extend([
            (
                "finds an empty cache dir",
                log.lines().any(|l| l.ends_with(EMPTY)),
            ),
            ("loads no program from the cache", !log.contains(HIT)),
        ]);
    } else {
        rows.extend([
            ("finds its own marker only", seen_markers(log) == [name]),
            ("loads the program from the cache", log.contains(HIT)),
        ]);
    }
    rows.into_iter()
        .map(|(what, ok)| (format!("start {start}: {name} {what}"), ok))
        .collect()
}

pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let _ = Layout::of(root)?;
    let rt = Runtime::new(
        root,
        "shader-cache",
        &args.host,
        args.out.as_deref(),
        args.java_out.as_deref(),
        "shader-cache",
        args.verbose,
    )?
    .with_gralloc(root)?
    .with_gl_driver(root)?
    .with_app_env(&RENDER_ENV.map(str::to_owned));
    let work = rt.out.join("shader-cache");
    std::fs::create_dir_all(&work)?;
    // the gate's own data root, kept across its two starts and made fresh at each gate start
    let data_root = work.join("data-root");
    if data_root.exists() {
        xtask::out::remove_tree(&data_root)?;
    }
    let rt = rt.with_data_root(&data_root);
    let mut apks = Vec::new();
    for name in NAMES {
        apks.push(rt.apk.build(
            &copy_as(root, &work, name)?,
            &work.join(name),
            &[],
            None,
            None,
        )?);
    }
    let dirs = NAMES
        .map(|n| atl_data_root::xdg_cache_dir(&atl_data_root::cache_root(&data_root), &package(n)));
    let began = Instant::now();
    let read = atl_diag::logfiles::read;
    let mut checks: Vec<(String, bool)> = Vec::new();
    for first in [true, false] {
        // each start shows its own save: the earlier start's profile would pass the wait and the check below
        if !first {
            for name in NAMES {
                let prof = atl_data_root::profile_cur_dir(
                    &atl_data_root::cache_root(&data_root),
                    &package(name),
                )
                .join("primary.prof");
                if prof.exists() {
                    std::fs::remove_file(&prof)?;
                }
            }
        }
        let run = Run {
            root: work.join("root"),
            scratch: work.join("scratch"),
            launch: Some(package(NAMES[0])),
            packages: apks.iter().cloned().map(Package::base).collect(),
            shell: None,
            log_tags: "*:i".into(),
        };
        let mut atld = rt.start_atld(&run)?;
        let last = run.log(&package(NAMES[1]));
        let done_line = |t: &str| t.contains(DONE);
        let done = Wait::log(
            "shader-cache-done",
            format!("no {DONE:?} line within {LIMIT:?}"),
            LIMIT,
            &last,
            &done_line,
        )
        .every(LOOP_POLL);
        let outcome = until_child(&done, &mut atld);
        // the saver answers the app's SIGUSR1 on its own thread: the profiles are waited for like the caches
        let cache = atl_data_root::cache_root(&data_root);
        let profiled = || {
            NAMES
                .iter()
                .all(|n| profile_ok(&atl_data_root::profile_cur_dir(&cache, &package(n))))
        };
        let until = Instant::now() + STORED;
        while outcome.is_ok()
            && !(dirs.iter().all(|d| stored(d)) && profiled())
            && Instant::now() < until
        {
            std::thread::sleep(LOOP_POLL);
        }
        if outcome.is_ok() && Instant::now() >= until {
            println!("shader-cache: caches or profiles not there after {STORED:?}");
        }
        let ended = match &outcome {
            Err(Miss::Exited { status, .. }) => Some(status.clone()),
            _ => None,
        };
        if ended.is_none() {
            let _ = atld.kill();
            atld.wait()?;
        }
        let logs = NAMES.map(|n| read(&run.log(&package(n))));
        for (name, log) in NAMES.iter().zip(&logs) {
            if args.verbose {
                println!("---- {name} log\n{log}");
            }
            for l in log.lines().filter(|l| l.contains(TAG)) {
                println!("shader-cache: {name}: {}", l.trim_end());
            }
            checks.extend(judge(first, name, log));
        }
        if let Err(miss) = &outcome {
            let rows: Vec<(&str, bool)> = checks.iter().map(|(w, ok)| (w.as_str(), *ok)).collect();
            let whys = match miss {
                late @ Miss::Late { .. } => stopped_at("shader-cache", &rows, late),
                other => vec![other.text()],
            };
            let (services, atld_text) = (read(&run.log("services")), read(&run.atld_log()));
            // the starvation rule (starvation.rs): a late done line the host starved; a run whose atld exited is never excused
            if matches!(miss, Miss::Late { .. })
                && let Some(code) = crate::starvation::judge_row(
                    "shader-cache",
                    std::slice::from_ref(miss),
                    &services,
                    &atld_text,
                )
            {
                return Ok(code);
            }
            for (what, text) in [("atld", &atld_text), ("services", &services)] {
                let lines: Vec<&str> = text.lines().collect();
                println!(
                    "---- {what} log (last {TAIL})\n{}",
                    lines[lines.len().saturating_sub(TAIL)..].join("\n")
                );
            }
            println!("{}", crate::verdict::gate("shader-cache", &whys));
            return Ok(ExitCode::FAILURE);
        }
        if first && args.break_empty_cache {
            for d in &dirs {
                xtask::out::remove_tree(d)?;
            }
        }
    }
    for (name, dir) in NAMES.into_iter().zip(&dirs) {
        checks.push((
            format!("host: {name}'s dir holds entries and its own marker only"),
            stored(dir) && markers(dir) == [name],
        ));
    }
    // cur: written by the save the fixture forced; ref stays empty until atld's compile step writes it
    let cache = atl_data_root::cache_root(&data_root);
    for name in NAMES {
        let pkg = package(name);
        // what a red check below saw
        let cur = std::fs::read(atl_data_root::profile_cur_dir(&cache, &pkg).join("primary.prof"));
        println!(
            "shader-cache: {name}: profile {:?}, ref {:?}",
            cur.map(|b| (b.len(), b.iter().take(8).copied().collect::<Vec<_>>())),
            std::fs::read_dir(atl_data_root::profile_ref_dir(&cache, &pkg))
                .map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );
        checks.push((
            format!("host: {name}'s profile is written in AOSP's 015 format, its ref dir empty"),
            profile_ok(&atl_data_root::profile_cur_dir(&cache, &pkg))
                && std::fs::read_dir(atl_data_root::profile_ref_dir(&cache, &pkg))
                    .is_ok_and(|mut d| d.next().is_none()),
        ));
    }
    let rows: Vec<(&str, bool)> = checks.iter().map(|(w, ok)| (w.as_str(), *ok)).collect();
    let whys = judge_checks("shader-cache", &rows);
    if whys.is_empty() {
        println!(
            "shader-cache: pass ({} checks in {:.1?})",
            checks.len(),
            began.elapsed()
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", crate::verdict::gate("shader-cache", &whys));
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLD: &str = "I AtlShaderCache: before -\nI AtlShaderCache: env XDG_CACHE_HOME=/data/.cache\nI AtlShaderCache: pixel 192,128,64,255\n";

    fn failed(first: bool, name: &'static str, log: &str) -> usize {
        judge(first, name, log).iter().filter(|(_, ok)| !ok).count()
    }

    #[test]
    fn a_cold_start_loads_nothing_and_a_warm_one_loads() {
        assert_eq!(failed(true, "one", COLD), 0);
        let warm = COLD.replace(
            "before -",
            "before com.example.atlshadercache.one mesa_shader_cache_db",
        ) + HIT;
        assert_eq!(failed(false, "one", &warm), 0);
        // the cold log as start 2: no marker, no hit; the warm one as start 1: not empty, a hit
        assert_eq!(failed(false, "one", COLD), 2);
        assert_eq!(failed(true, "one", &warm), 2);
    }

    /// `one`'s marker or a hit in `two`'s first start is a shared cache; another cache home, a second variable or none is a changed environment.
    #[test]
    fn another_packages_entries_and_a_variable_are_seen() {
        let shared = COLD.replace("before -", "before com.example.atlshadercache.one");
        assert_eq!(failed(true, "two", &format!("{shared}{HIT}: ab\n")), 2);
        assert_eq!(seen_markers(&shared), ["one"]);
        for env in [
            "XDG_CACHE_HOME=/home/u/.cache",
            "HOME=/data XDG_CACHE_HOME=/data/.cache",
            "MESA_SHADER_CACHE_DIR=/data/.cache XDG_CACHE_HOME=/data/.cache",
            "XDG_CACHE_HOME=/data/.cache XDG_CACHE_HOME_2=/x",
            "-",
        ] {
            let log = COLD.replace("XDG_CACHE_HOME=/data/.cache", env);
            assert_eq!(failed(true, "one", &log), 1, "{env}");
        }
    }
}
