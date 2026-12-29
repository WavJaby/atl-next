// SPDX-License-Identifier: AGPL-3.0-or-later
//! One call of the dexopt helper (atl-artd, `atl_services_types::dexopt`): started in the broker's dexopt profile over one package's code and profile directories, its reply read back.
//! The caller owns the policy; here are the sandbox's view, the time limit and cancel (kill the sandbox), and the removal of what a killed compile leaves.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use atl_android_paths::{
    DATA_APP, PROFILES_CUR, PROFILES_REF, PROPERTY_AREA, PROPERTY_AREA_ENV, SYSTEM_FRAMEWORK,
};
use atl_broker::{BinderPids, Broker, INSTALLER_UID, Mount, Profile, Spawn, seccomp_death};
use atl_services_types::dexopt::{Command, Reply};

/// How often a running call looks at its cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// The host files one call runs on. Directories of one package only: nothing of another package is shown.
pub struct Paths {
    /// The atl-artd executable.
    pub helper: PathBuf,
    /// The staged ART root (`$ANDROID_ROOT`), its `bin/` holding the programs artd starts.
    pub art_root: PathBuf,
    /// The `LD_LIBRARY_PATH` variable, as app processes get it.
    pub lib: (OsString, OsString),
    pub log_tags: OsString,
    /// The boot classpath's jars, in order: each shown at `/system/framework/<name>`.
    pub boot: Vec<PathBuf>,
    pub property_area: PathBuf,
    pub package: String,
    /// The package's code dir (its APKs), shown read-only at `/data/app/<package>`, its `oat/` writable.
    pub code_dir: PathBuf,
    /// The reference profile's dir, writable.
    pub ref_dir: PathBuf,
    /// User 0's current profile dir (the app's ART writes it), read-only.
    pub cur_dir: PathBuf,
    /// The helper's and its programs' stderr, appended.
    pub log: PathBuf,
}

/// The path the sandbox shows `package`'s file `name` at: what a [`Command`]'s dex names.
pub fn shown(package: &str, name: &str) -> String {
    format!("{DATA_APP}/{package}/{name}")
}

/// Runs `command`, for at most `limit`, until `cancel` turns true. Err: the helper's `Reply::Err` text, a kill by limit, cancel or seccomp, or an end without a reply.
pub fn run(
    broker: &Broker,
    paths: &Paths,
    command: &Command,
    limit: Duration,
    cancel: &AtomicBool,
) -> Result<Reply> {
    let mut reply = File::from(rustix::fs::memfd_create(
        "atl-artd-reply",
        rustix::fs::MemfdFlags::CLOEXEC,
    )?);
    let spawn = spawn_of(paths, command, reply.try_clone()?)?;
    let start = Instant::now();
    let mut process = broker
        .spawn_dexopt(spawn)
        .with_context(|| format!("starting {}", paths.helper.display()))?;
    while !process.ended(Some(CANCEL_POLL))? {
        let why = if cancel.load(Ordering::Relaxed) {
            "cancelled".to_owned()
        } else if start.elapsed() >= limit {
            format!("killed at its time limit of {} s", limit.as_secs())
        } else {
            continue;
        };
        process.kill()?;
        process.child.wait()?;
        remove_partial(paths)?;
        bail!("atl-artd {why}");
    }
    let status = process.child.wait()?;
    let mut text = String::new();
    reply.rewind()?;
    reply.read_to_string(&mut text)?;
    let parsed = text
        .lines()
        .next_back()
        .and_then(|l| serde_json::from_str::<Reply>(l).ok());
    match parsed {
        Some(Reply::Err(why)) => bail!("atl-artd: {why}"),
        Some(r) if status.success() => Ok(r),
        _ => {
            remove_partial(paths)?;
            let why = seccomp_death(Profile::Dexopt, &status)
                .unwrap_or_else(|| format!("ended without a reply ({status})"));
            bail!("atl-artd: {why}; its log: {}", paths.log.display())
        }
    }
}

fn spawn_of(paths: &Paths, command: &Command, stdout: File) -> Result<Spawn> {
    let package = &paths.package;
    let oat = paths.code_dir.join("oat");
    for dir in [&oat, &paths.ref_dir, &paths.cur_dir] {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mount = |host: &Path, at: String, writable| Mount {
        host: host.to_owned(),
        at: at.into(),
        writable,
    };
    let code_at = format!("{DATA_APP}/{package}");
    let mut mounts = atl_broker::tree_mounts(&paths.art_root)
        .with_context(|| format!("the ART root {}", paths.art_root.display()))?;
    let mut classpath = Vec::new();
    for jar in &paths.boot {
        let name = jar
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("boot jar {}", jar.display()))?;
        let at = format!("{SYSTEM_FRAMEWORK}/{name}");
        let host = fs::canonicalize(jar).with_context(|| format!("boot jar {}", jar.display()))?;
        mounts.push(mount(&host, at.clone(), false));
        classpath.push(at);
    }
    mounts.extend([
        mount(&paths.code_dir, code_at.clone(), false),
        mount(&oat, format!("{code_at}/oat"), true),
        mount(&paths.ref_dir, format!("{PROFILES_REF}/{package}"), true),
        mount(&paths.cur_dir, format!("{PROFILES_CUR}/{package}"), false),
    ]);
    let env = crate::art_env(&paths.art_root, &paths.lib, &paths.log_tags)
        .into_iter()
        .chain([
            ("BOOTCLASSPATH".into(), classpath.join(":").into()),
            (PROPERTY_AREA_ENV.into(), PROPERTY_AREA.into()),
        ])
        .collect();
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)
        .with_context(|| format!("opening {}", paths.log.display()))?;
    Ok(Spawn {
        uid: INSTALLER_UID,
        context_manager: false,
        binder_pids: BinderPids::Sandbox,
        // no binder and no SELinux in the helper: the context only names the process
        context: atl_sepolicy::domains::SYSTEM_SERVER.to_owned(),
        code_view: None,
        mounts,
        links: vec![],
        devices: vec![],
        property_area: Some(paths.property_area.clone()),
        rights: None,
        app_id: None,
        program: paths.helper.clone(),
        args: vec![serde_json::to_string(command)?.into()],
        env,
        cwd: None,
        stdin: None,
        stdout: stdout.into(),
        stderr: log.into(),
    })
}

/// Removes the `*.tmp` files a killed call leaves: artd writes each output beside its place and renames it there.
fn remove_partial(paths: &Paths) -> Result<()> {
    let mut dirs = vec![paths.ref_dir.clone()];
    for entry in fs::read_dir(paths.code_dir.join("oat"))? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    for dir in dirs {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "tmp") {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
        }
    }
    Ok(())
}
