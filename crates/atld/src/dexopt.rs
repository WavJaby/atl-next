// SPDX-License-Identifier: AGPL-3.0-or-later
//! The dexopt helper (atl-artd, `atl_services_types::dexopt`): one call ([`run`]) is a process in the broker's dexopt profile over one package's code and profile directories, its reply read back.
//! [`compile`] is AOSP's pass over a package, at install and when idle (libartservice Dexopter): per APK the profile (the reference one if usable, else primary.prof of the `.dm`, else the embedded one), the filter and the compile.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl_android_paths::{
    DATA_APP, PROFILES_CUR, PROFILES_REF, PROPERTY_AREA, PROPERTY_AREA_ENV, SYSTEM_FRAMEWORK,
};
use atl_broker::{BinderPids, Broker, INSTALLER_UID, Mount, Profile, Spawn, seccomp_death};
use atl_services_types::dexopt::{Command, Plan, Profile as ProfileArg, Reply, Source, Target};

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
    /// The package's files as [`Command`]s name them (`base.apk`, `base.dm`) and where each lies, each shown read-only in `/data/app/<package>`.
    pub code: Vec<(String, PathBuf)>,
    /// The dir shown writable at `/data/app/<package>/oat`: the outputs' `<isa>/`.
    pub oat_dir: PathBuf,
    /// Java shared libraries the class loader contexts name: (host file, Android path), read-only.
    pub libraries: Vec<(PathBuf, String)>,
    /// The reference profile's dir, writable.
    pub ref_dir: PathBuf,
    /// User 0's current profile dir (the app's ART writes it), read-only.
    pub cur_dir: PathBuf,
    /// The helper's and its programs' stderr, appended.
    pub log: PathBuf,
}

static HELPER_STARTS: AtomicU64 = AtomicU64::new(0);

/// How many helper processes [`run`] has started (the idle pass logs its own: the dexopt gate reads it).
pub fn helper_starts() -> u64 {
    HELPER_STARTS.load(Ordering::Relaxed)
}

/// The helper's `Reply::Err`: ART refused the one call (a profile it cannot read, say). Every other failure of [`run`] is the process's own.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "atl-artd: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// A refused profile call: AOSP logs it and goes on without that profile (Utils.getOrInitReferenceProfile, Dexopter.mergeProfiles).
fn or_noted(reply: Result<Reply>, what: &str, note: &dyn Fn(&str)) -> Result<Option<Reply>> {
    match reply {
        Err(e) if e.is::<Refused>() => {
            note(&format!("{what}: {e}"));
            Ok(None)
        }
        r => r.map(Some),
    }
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
    HELPER_STARTS.fetch_add(1, Ordering::Relaxed);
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
        Some(Reply::Err(why)) => Err(Refused(why).into()),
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
    for dir in [&paths.oat_dir, &paths.ref_dir, &paths.cur_dir] {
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
    for (host, at) in &paths.libraries {
        mounts.push(mount(host, at.clone(), false));
    }
    for (name, host) in &paths.code {
        mounts.push(mount(host, format!("{code_at}/{name}"), false));
    }
    mounts.extend([
        mount(&paths.oat_dir, format!("{code_at}/oat"), true),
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

/// A reference profile written for a package and not yet made the reference one: [`Command::Commit`]'s `dex` and `id`. The caller commits it after its code is in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub dex: String,
    pub id: String,
}

/// Which pass [`compile`] makes.
pub struct Job {
    /// AOSP's compilation reason, written into the compiled file
    pub reason: &'static str,
    /// the idle pass: merge the app's own profile over the reference one first, and leave an APK whose compiled code is up to date
    pub idle: bool,
    /// say what would be compiled, run no dex2oat; no profile is left to commit
    pub dry: bool,
    /// an idle pass asks ART whether the compiled code is current; false (the dexopt gate's break) takes it for current
    pub stale: bool,
}

/// The pass of an install.
pub const INSTALL: Job = Job {
    reason: "install",
    idle: false,
    dry: false,
    stale: true,
};

/// Compiles the APKs of `plan` that hold code into `paths.oat_dir`, all within `limit` together: `speed-profile` where a profile is found (and the manifest allows compiled code), else `verify`.
/// Err: the first failure; the caller removes `oat/`, the tmp profiles are removed here.
/// The profile order is AOSP's (Utils.getOrInitReferenceProfile; `<apk>.prof` cannot be in a staging dir). `note` takes what AOSP logs and goes on from (an unusable external profile).
pub fn compile(
    broker: &Broker,
    paths: &Paths,
    plan: &Plan,
    job: &Job,
    limit: Duration,
    cancel: &AtomicBool,
    note: &dyn Fn(&str),
) -> Result<Compiled> {
    let deadline = Instant::now() + limit;
    let call = |command: &Command| {
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !left.is_zero(),
            "the time limit of {} s is over",
            limit.as_secs()
        );
        ensure!(!cancel.load(Ordering::Relaxed), "atl-artd cancelled");
        run(broker, paths, command, left, cancel)
    };
    // what a killed run left
    fs::create_dir_all(&paths.ref_dir)?;
    fs::create_dir_all(&paths.oat_dir)?;
    remove_partial(paths)?;
    let mut done = Compiled::default();
    let result = (|| -> Result<()> {
        let package = paths.package.clone();
        for apk in &plan.apks {
            let dex = shown(&package, &apk.name);
            let target = |filter: &str| Target {
                dex: dex.clone(),
                isa: plan.isa.clone(),
                filter: filter.to_owned(),
                context: apk.context.clone(),
            };
            match call(&Command::Needed(target("verify")))? {
                Reply::Needed {
                    has_dex_code: false,
                    ..
                } => continue,
                Reply::Needed { .. } => {}
                r => bail!("needed: {r:?}"),
            }
            let mut profile = if plan.verify_only {
                None
            } else {
                reference_profile(&call, paths, &package, &dex, &apk.name, note)?
            };
            let mut merged = false;
            if job.idle && !plan.verify_only {
                let reply = call(&Command::Merge {
                    package: package.clone(),
                    dex: dex.clone(),
                    base: profile.clone(),
                });
                match or_noted(reply, "the app's profile is not merged", note)? {
                    Some(Reply::Merge { tmp: Some(id) }) => {
                        profile = Some(ProfileArg::Tmp(id));
                        merged = true;
                    }
                    Some(Reply::Merge { tmp: None }) | None => {}
                    Some(r) => bail!("merge: {r:?}"),
                }
            }
            let filter = if profile.is_some() {
                "speed-profile"
            } else {
                "verify"
            };
            // no new profile information: compile only what ART would not load as it is (a new framework image, a lower filter, no file)
            if job.idle && !merged {
                if !job.stale {
                    continue;
                }
                match call(&Command::Needed(target(filter)))? {
                    Reply::Needed { needed: false, .. } => continue,
                    Reply::Needed { .. } => {}
                    r => bail!("needed: {r:?}"),
                }
            }
            if job.dry {
                done.filters.push((apk.name.clone(), filter));
                continue;
            }
            if let Some(ProfileArg::Tmp(id)) = &profile {
                done.pending.push(Pending {
                    dex: dex.clone(),
                    id: id.clone(),
                });
            }
            let dm = paths.code.iter().any(|(n, _)| *n == dm_name(&apk.name));
            match call(&Command::Dexopt {
                target: target(filter),
                package: package.clone(),
                app_image: profile.is_some(),
                profile,
                // a `primary.vdex` in it saves the verification
                dm,
                input_vdex: false,
                reason: job.reason.to_owned(),
                target_sdk: plan.target_sdk,
                // AOSP ReasonMapping: everything but boot compiles at background priority
                background: true,
                debuggable: plan.debuggable,
            })? {
                Reply::Dexopt {
                    cancelled: false, ..
                } => done.filters.push((apk.name.clone(), filter)),
                r => bail!("dexopt of {}: {r:?}", apk.name),
            }
        }
        Ok(())
    })();
    if result.is_err() || job.dry {
        remove_partial(paths)?;
    }
    result?;
    Ok(done)
}

/// What [`compile`] did: each compiled APK's filter, and the profiles to commit.
#[derive(Debug, Default)]
pub struct Compiled {
    pub filters: Vec<(String, &'static str)>,
    pub pending: Vec<Pending>,
}

/// The dex metadata file beside `apk`.
pub fn dm_name(apk: &str) -> String {
    format!("{}.dm", apk.trim_end_matches(".apk"))
}

fn reference_profile(
    call: &dyn Fn(&Command) -> Result<Reply>,
    paths: &Paths,
    package: &str,
    dex: &str,
    apk: &str,
    note: &dyn Fn(&str),
) -> Result<Option<ProfileArg>> {
    // after an update the old one stands only if ART accepts it for the new dex
    let reply = call(&Command::Usable {
        package: package.to_owned(),
        dex: dex.to_owned(),
    });
    match or_noted(reply, "the reference profile is not used", note)? {
        Some(Reply::Usable(true)) => return Ok(Some(ProfileArg::Ref)),
        Some(Reply::Usable(false)) | None => {}
        Some(r) => bail!("usable: {r:?}"),
    }
    let dm = paths.code.iter().any(|(n, _)| *n == dm_name(apk));
    for source in dm
        .then_some(Source::Dm)
        .into_iter()
        .chain([Source::Embedded])
    {
        match call(&Command::Rewrite {
            package: package.to_owned(),
            dex: dex.to_owned(),
            source,
        })? {
            Reply::Rewrite(id) => return Ok(Some(ProfileArg::Tmp(id))),
            Reply::NoProfile => {}
            Reply::BadProfile(why) => {
                note(&format!("{apk}: the {source:?} profile is not used: {why}"))
            }
            r => bail!("rewrite: {r:?}"),
        }
    }
    Ok(None)
}

/// Removes the `*.tmp` files a killed call leaves: artd writes each output beside its place and renames it there.
fn remove_partial(paths: &Paths) -> Result<()> {
    let mut dirs = vec![paths.ref_dir.clone()];
    for entry in fs::read_dir(&paths.oat_dir)? {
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
