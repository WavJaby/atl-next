// SPDX-License-Identifier: AGPL-3.0-or-later
//! The services' install (maintainer option I, 2026-11-13): PackageManagerService's half. The host does the file work (atld: staging, the installer run, the rename, the data dirs; installd's role) over the
//! control socket; here the installer's frames are decoded ([`crate::installed`]) into the package's record: PMS's per-install fields (uid, code and data paths) set on its PackageInfo, its instruction
//! set from `primaryCpuAbi`. Permission states are the PermissionManager's (`packages::Permissions`), made from these records.
//! All or nothing: any session that fails (installer exit, decode, commit) fails the install, and no package is registered. One exception, as PMS: a boot session refused as a downgrade
//! ([`change_of`]) fails alone; the installed package stays as the /data boot scan registered it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::dexopt;
use anyhow::{Context, Result, ensure};
use atl_android_paths::{DATA_APP, DATA_SYSTEM, DATA_USER, DATA_USER_DE};
use atl_broker::control::StagedName;
use atl_parcelables::android::content::pm::{ApplicationInfo, PackageInfo};
use atl_services_types::dexopt::QueueEntry;
use atl_services_types::native_libs::{SupportedAbi, instruction_set};
use atl_services_types::packages::Library;
use atl_services_types::permission::TARGET_SDK_RUNTIME_PERMISSIONS;
use atl_services_types::system_packages;

use crate::activity::log;
use crate::app_id::AppIds;
use crate::install_source::InstallSource;
use crate::install_status;
use crate::installed::{Installed as Decoded, UsesLibrary, VERSION_CODES_R};
use crate::launcher_entries;
use crate::package::stored_signing;
use crate::package_settings::{Entry, PackageSettings};
use crate::package_state::PackageUserStates;
use crate::packages::{
    FLAG_SYSTEM, FLAG_UPDATED_SYSTEM_APP, InstallFields, PARTITION_PRIVATE_FLAGS, PackageRecord,
    PackageTable, Packages, Permissions,
};
use crate::process_control::{ControlSocket, ScanReply};
use crate::signing::Lineage;

/// The diag interface the install's counts go under (PackageManagerService's binder name).
const DIAG: &str = "IPackageManager";

/// What the install takes besides the session ids.
pub struct Config {
    /// The device's ABIs, preferred first: primaryCpuAbi -> instruction set.
    pub abis: Vec<SupportedAbi>,
    /// The launcher icon store (launcher_entries.rs); None: icons are dropped.
    pub icon_dir: Option<PathBuf>,
}

/// The install lock's state, as AOSP's Settings holds the appId map with the packages it was rebuilt from: the id pool, the stored package settings, and their file (None: memory only).
pub struct Identity {
    pub ids: AppIds,
    pub settings: PackageSettings,
    pub file: Option<PathBuf>,
    /// M2, a pre-P7 root: (its /data app count, keystore top), reserved by [`scan`] after the system dirs ([`crate::app_id::legacy_floor`]); None otherwise.
    pub legacy: Option<(u32, Option<u32>)>,
    /// The system copies this boot's scan hid for their /data update (Settings' disabled packages); [`scan`] fills it, the services' table takes it.
    pub disabled: BTreeMap<String, PackageRecord>,
}

impl Identity {
    /// A pool with nothing stored and no file (tests, a services instance given no state dir).
    pub fn fresh() -> Self {
        Identity {
            ids: AppIds::new(),
            settings: PackageSettings::default(),
            file: None,
            legacy: None,
            disabled: BTreeMap::new(),
        }
    }

    /// M2: takes the legacy floor once, after the system scan's acquirers (pre-P7 order), before any /data package.
    fn reserve_legacy(&mut self) {
        if let Some((apps, keystore_top)) = self.legacy.take() {
            let floor = crate::app_id::legacy_floor(self.ids.highest_taken(), apps, keystore_top);
            self.ids.reserve_through(floor);
            log(format_args!(
                "scan: no stored package settings: {apps} installed apps, keystore top {keystore_top:?}: ids through {floor} taken"
            ));
        }
    }

    /// The stored longVersionCode of `name` (PackageSetting.versionCode).
    fn version_code(&self, name: &str) -> Option<i64> {
        self.settings
            .packages
            .get(name)
            .map(|e| e.long_version_code)
    }

    /// The stored appId of a /data package `name`: an install of it keeps the id its last run had.
    fn stored_data_id(&self, name: &str) -> Option<u32> {
        self.settings
            .packages
            .get(name)
            .filter(|e| e.code_path == format!("{DATA_APP}/{name}"))
            .map(|e| e.app_id)
    }

    /// The stored source of `name`'s code at `code_path`: the installed row's, or the hidden system copy's.
    fn install_source(&self, name: &str, code_path: &str) -> InstallSource {
        [&self.settings.packages, &self.settings.updated]
            .into_iter()
            .filter_map(|rows| rows.get(name))
            .find(|e| e.code_path == code_path)
            .map(|e| e.install_source.clone())
            .unwrap_or_default()
    }

    /// The stored row of `record` installed at `code_path` with `version` (Settings.writeLPr's per-package fields).
    fn entry(record: &PackageRecord, code_path: &str, version: i64) -> Entry {
        let app = record.app();
        Entry {
            app_id: record.uid,
            code_path: code_path.to_owned(),
            long_version_code: version,
            flags: i64::from(app.flags),
            private_flags: i64::from(app.private_flags),
            signers: crate::package::signer_digests(record.info.signing_info.as_ref()),
            past_signers: crate::package::past_signer_digests(record),
            install_source: record.install_source.clone(),
        }
    }

    /// Records `record` installed at `code_path` with `version` (Settings.writeLPr's per-package row).
    fn record(&mut self, record: &PackageRecord, code_path: &str, version: i64) {
        self.settings.packages.insert(
            record.name().to_owned(),
            Self::entry(record, code_path, version),
        );
        if let Some(shared) = record.info.shared_user_id.as_deref() {
            self.settings
                .shared_users
                .insert(shared.to_owned(), record.uid);
        }
    }

    /// Writes the settings (Settings.writeLPr); a failed save is logged, the install stands (as the package state's save).
    pub fn save(&self) {
        if let Some(file) = &self.file
            && let Err(e) = self.settings.save(file)
        {
            log(format_args!(
                "install: package settings not saved in {}: {e}",
                file.display()
            ));
        }
    }
}

/// Where a session comes from: boot's (`Boot`: a downgrade keeps the installed code) or a running install (`Session`: a downgrade is refused).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `--package` sessions of this start, after the boot scans; only the trigger of an install until shared-atld G2
    Boot,
    /// a session on running services
    Session,
}

/// What a session asks of its install beside its files (InstallingSession's params).
pub struct Request<'a> {
    /// the installed package a MODE_INHERIT_EXISTING session completes its files from
    pub inherit: Option<&'a str>,
    pub source: InstallSource,
    /// INSTALL_REQUEST_UPDATE_OWNERSHIP
    pub requests_ownership: bool,
}

impl Request<'_> {
    /// A file or command-line install.
    pub fn adb() -> Self {
        Request {
            inherit: None,
            source: InstallSource::adb(),
            requests_ownership: false,
        }
    }
}

/// One accepted install: code committed, not yet published.
pub struct Installed {
    pub record: PackageRecord,
    pub reported: Reported,
    /// the package's freeze, kept to the publish (dropped last there): the package starts again only with its version recorded
    pub frozen: Box<dyn Send>,
}

/// PackageManagerException: an INSTALL_* name and its message (Display `NAME: message`, PackageManager.installStatusToString :10650).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}

/// PackageFreezer (freezePackage, :65-97): stops the package's processes and freezes the package until the returned guard drops; a frozen package starts nothing. ActivityManager implements it.
pub trait PackageStops: Send + Sync {
    fn freeze(&self, package: &str) -> Box<dyn Send>;
    /// A session is being committed until the returned guard drops: in use, from the installer run that precedes the freeze.
    fn committing(&self) -> Box<dyn Send>;
}

/// The one install path (PMS installPackagesTraced): boot's sessions and a running session's commit.
pub struct Installer {
    control: Arc<ControlSocket>,
    config: Config,
    /// the install lock: the app id pool and the package settings, held from `install_one` to the end of `publish`
    identity: Mutex<Identity>,
    table: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    state: Arc<PackageUserStates>,
    stops: Arc<dyn PackageStops>,
}

impl Installer {
    pub fn new(
        control: Arc<ControlSocket>,
        config: Config,
        identity: Identity,
        table: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        state: Arc<PackageUserStates>,
        stops: Arc<dyn PackageStops>,
    ) -> Self {
        Installer {
            control,
            config,
            identity: Mutex::new(identity),
            table,
            permissions,
            state,
            stops,
        }
    }

    /// Boot's sessions as one batch: a refusal fails the start (the boot scan's refusals always did), so nothing is published. The exception is a missing required native library:
    /// that package is not installed, its failure logged, and the boot goes on (AOSP's wholesale pass deletes a non-system package this way, SharedLibrariesImpl.java:731-740).
    /// A downgrade of an installed package fails that session alone: the installed one stays. The settings are saved also for an empty batch: the boot scans recorded the ids.
    pub fn boot(&self, sessions: &[u32]) -> Result<Published> {
        ensure!(!self.config.abis.is_empty(), "no device ABI");
        let mut identity = self.identity.lock().unwrap_or_else(|e| e.into_inner());
        let mut batch = Vec::with_capacity(sessions.len());
        for &session in sessions {
            match self.install_one(
                &mut identity,
                session,
                Origin::Boot,
                Request::adb(),
                &batch,
                &no_stage_work,
            ) {
                Ok(accepted) => batch.push(accepted),
                Err(f) if f.code == MISSING_SHARED_LIBRARY => {
                    log(format_args!(
                        "updateAllSharedLibrariesLPw failed: {}",
                        f.message
                    ));
                }
                // a refused boot update fails alone, the installed package stays (AOSP's install failure; SP4-2: the system copy or the /data update stays)
                Err(f) if f.code == DOWNGRADE || f.code == UPDATE_INCOMPATIBLE => {
                    log(format_args!("install session {session}: {}", f.message));
                }
                Err(f) => return Err(anyhow::Error::msg(f.message)),
            }
        }
        Ok(self.publish(&mut identity, batch))
    }

    /// One session of the running services (installPackagesTraced on PMS's install thread): installed and published, or nothing changed.
    /// `stage` runs on the parsed files' commit names before the commit (validateApkInstallLocked's stage work); a refusal drops the session.
    /// `request.inherit`: the installed package a MODE_INHERIT_EXISTING session keeps the files of (its `appPackageName`): the session's files are completed with them before the parse.
    pub fn session(
        &self,
        session: u32,
        request: Request<'_>,
        stage: StageWork<'_>,
    ) -> Result<Published, Failure> {
        let mut identity = self.identity.lock().unwrap_or_else(|e| e.into_inner());
        let accepted =
            self.install_one(&mut identity, session, Origin::Session, request, &[], stage)?;
        let published = self.publish(&mut identity, vec![accepted]);
        for r in &published.reports {
            self.launcher_changed(&r.package);
        }
        Ok(published)
    }

    /// PackageManagerService.setInstallerPackageName's commit: `installer` becomes `target`'s installer of record, saved, once `allowed` passes on the packages under the install lock.
    pub fn set_installer<E>(
        &self,
        target: &str,
        installer: Option<&str>,
        allowed: impl FnOnce(&Packages) -> Result<bool, E>,
    ) -> Result<(), E> {
        let mut identity = self.identity.lock().unwrap_or_else(|e| e.into_inner());
        let packages = self.table.snapshot();
        if !allowed(&packages)? {
            return Ok(());
        }
        let Some(mut record) = packages.by_name(target).cloned() else {
            return Ok(());
        };
        record.install_source.installer = installer.map(str::to_owned);
        if let Some(row) = identity.settings.packages.get_mut(target) {
            row.install_source = record.install_source.clone();
        }
        self.table.publish(packages.with_records(vec![record]));
        identity.save();
        Ok(())
    }

    /// `package`'s launcher entries changed (a publish, PACKAGE_CHANGED): atld gets its list as it is now.
    pub fn launcher_changed(&self, package: &str) {
        let packages = self.table.snapshot();
        if let Some(p) = packages.by_name(package) {
            self.control
                .launcher_entries(p, launcher_entries::entries(&packages, p));
        }
    }

    /// Tells atld what the idle compile may work on: every /data package as installed now (system packages lie on read-only partitions).
    pub fn dexopt_sync(&self) {
        let Some(host) = self.config.abis.first() else {
            return;
        };
        let packages = self.table.snapshot();
        let queue = packages
            .all()
            .iter()
            .filter(|r| r.app().flags & FLAG_SYSTEM == 0)
            .filter_map(|r| {
                Some(QueueEntry {
                    package: r.name().to_owned(),
                    plan: dexopt::plan(r, &packages, &host.isa)?,
                })
            })
            .collect();
        self.control.dexopt_queue(queue);
    }

    /// The boot's end: every package with launcher entries, then the list of them (atld drops the data root's entries of any other).
    pub fn launcher_sync(&self) {
        let packages = self.table.snapshot();
        let mut with_entries = Vec::new();
        for p in packages.all() {
            let entries = launcher_entries::entries(&packages, p);
            if !entries.is_empty() {
                self.control.launcher_entries(p, entries);
                with_entries.push(p.name().to_owned());
            }
        }
        self.control.launcher_sync(with_entries);
        if let Some(dir) = &self.config.icon_dir {
            launcher_entries::prune_icons(dir, &packages);
        }
    }

    /// One session up to its commit: control `inherit` (an inheriting session), control `install`, then `check` (the refusals), the freeze, control `commit`. A refusal drops the staged session (control `abandon`); a failed
    /// commit is atld's to clean up (its staging dir and entry go) and releases a fresh uid. The caller holds the install lock; nothing is published.
    fn install_one(
        &self,
        identity: &mut Identity,
        session: u32,
        origin: Origin,
        request: Request<'_>,
        pending: &[Installed],
        stage: StageWork<'_>,
    ) -> Result<Installed, Failure> {
        let Request {
            inherit,
            source,
            requests_ownership,
        } = request;
        let _committing = self.stops.committing();
        if let Some(package) = inherit {
            // validateApkInstallLocked: "Missing existing base package" is the first refusal of a partial install
            if self.table.snapshot().by_name(package).is_none() {
                return Err(refusal_text(
                    INVALID_APK,
                    format!("Missing existing base package {package}"),
                ));
            }
            match self
                .control
                .inherit(session, package)
                .with_context(|| format!("inheriting {package} into session {session}"))
                .map_err(|e| failure(INTERNAL, e))?
            {
                None => {}
                Some(message) => return Err(refusal_text(INVALID_APK, message)),
            }
        }
        let frames = match self
            .control
            .install(session)
            .with_context(|| format!("installing session {session}"))
            .map_err(|e| failure(INTERNAL, e))?
        {
            ScanReply::Staged(frames) => frames,
            ScanReply::Refused(message) => {
                let code = install_status::of_verdict(&message);
                return Err(refusal_text(code, message));
            }
        };
        let Checked {
            parsed,
            version,
            change,
            names,
            uid,
            fresh,
            flags,
        } = self
            .check(identity, session, &frames, origin, inherit, pending)
            .map_err(|f| self.abandon(session, f))?;
        stage(&names).map_err(|f| self.abandon(session, f))?;
        let name = parsed.name.clone();
        let code_dir = format!("{DATA_APP}/{name}");
        let mut record = parsed.record(uid, &code_dir, true, flags, &self.config);
        // before the freeze, so a running old version keeps running; a failure never fails the install
        if let Some(host) = self.config.abis.first()
            && let Some(plan) = dexopt::plan(&record, &self.table.snapshot(), &host.isa)
            && let Err(e) = self.control.dexopt(session, &name, names.clone(), plan)
        {
            log(format_args!("install: {name}: not compiled ahead: {e}"));
        }
        // PackageFreezer (commitInstallPackages :1373-1386, after reconcile): frozen from here to the publish, so no start of the package crosses the swap; a failed commit unfreezes at the return
        let frozen = self.stops.freeze(&name);
        if let Err(e) = self
            .control
            .commit(session, &name, uid, names)
            .with_context(|| format!("committing {name}"))
        {
            if fresh {
                identity.ids.release(uid);
            }
            return Err(failure(INTERNAL, e));
        }
        launcher_entries::store_icons(self.config.icon_dir.as_deref(), &name, &mut record.launcher);
        let installed = self.table.snapshot();
        let signing = source
            .initiating
            .as_deref()
            .and_then(|p| installed.by_name(p))
            .and_then(|p| stored_signing(p.info.signing_info.as_ref()));
        record.install_source = source.committed(
            installed.by_name(&name).map(|p| &p.install_source),
            requests_ownership,
            signing,
        );
        Ok(Installed {
            record,
            reported: Reported {
                package: name,
                uid,
                version,
                change,
            },
            frozen,
        })
    }

    /// The refusals of one staged session, each a [`refusal`]; the session takes no fresh uid unless it passes. A session of an installed name (the table: the boot scans' or an
    /// earlier install's) is an update ([`Installer::update`]); a name twice in one batch is a duplicate. A new name whose /data entry is stored keeps that entry's appId.
    fn check(
        &self,
        identity: &mut Identity,
        session: u32,
        frames: &str,
        origin: Origin,
        inherit: Option<&str>,
        pending: &[Installed],
    ) -> Result<Checked, Failure> {
        let parsed = Parsed::read(frames)
            .with_context(|| format!("session {session}"))
            .map_err(|e| refusal(INVALID_APK, e))?;
        let name = parsed.name.clone();
        // assertPackageConsistentLocked("Existing"): an inheriting session is the installed package's own
        if let Some(expected) = inherit.filter(|e| *e != name) {
            return Err(refusal_text(
                INVALID_APK,
                format!("Inconsistent package {name} in session {session}; expected {expected}"),
            ));
        }
        let snapshot = self.table.snapshot();
        let old = snapshot.by_name(&name);
        if pending.iter().any(|i| i.record.name() == name) {
            return Err(refusal_text(
                DUPLICATE,
                format!("two packages named {name}"),
            ));
        }
        let recorded = identity.version_code(&name);
        if let Some(old) = old {
            return self.update(session, parsed, old, recorded, origin, inherit);
        }
        // checked before the commit, so a refused session leaves the installed code as it was (InstallPackageHelper.java :2884-2920 refuses ahead of any file move)
        let version = long_version(&parsed.info);
        let (parsed, version, change) = match change_of(recorded, version) {
            // a kept installed package (below) is not checked again: its libraries were checked when it was installed
            Ok(change) => {
                let target = parsed
                    .info
                    .application_info
                    .as_ref()
                    .map_or(0, |a| a.target_sdk_version);
                if let Some(message) = native_unmet(
                    &name,
                    target,
                    &parsed.installed.native_libraries,
                    snapshot.libraries(),
                ) {
                    return Err(match origin {
                        // a boot package is not installed and the boot goes on: boot() logs it (AOSP's wholesale pass, SharedLibrariesImpl.java:731-740)
                        Origin::Boot => Failure {
                            code: MISSING_SHARED_LIBRARY,
                            message,
                        },
                        Origin::Session => refusal_text(MISSING_SHARED_LIBRARY, message),
                    });
                }
                (parsed, version, change)
            }
            // PMS fails this install only; boot() lets a Boot one fail alone
            Err(Downgrade { installed, .. }) => {
                return Err(Failure {
                    code: DOWNGRADE,
                    message: format!(
                        "Update version code {version} is older than current {installed}"
                    ),
                });
            }
        };
        let names = renames(&parsed, session)?;
        // a stored /data entry is registered already (AppIds::from_settings): its id is the package's, not fresh
        let (uid, fresh) = match identity.stored_data_id(&name) {
            Some(uid) => (uid, false),
            None => (
                identity
                    .ids
                    .acquire()
                    .ok_or_else(|| refusal_text(INTERNAL, "no application id left".into()))?,
                true,
            ),
        };
        Ok(Checked {
            parsed,
            version,
            change,
            names,
            uid,
            fresh,
            flags: (0, 0),
        })
    }

    /// An install of `old`, the installed package of its name (P4c, PMS's replace): its refusals in the table's order, then the update. The uid is `old`'s: the pool gives none.
    /// Over a system package the update is /data code with FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP, the system copy's partition flags kept (InstallPackageHelper `:2033-2050` signer check; `:2454` disable).
    /// `recorded` = the stored version. A Session's equal version is an update; a Boot's is Unchanged (the same code given again), and a Boot downgrade fails that session alone ([`Installer::boot`]).
    fn update(
        &self,
        session: u32,
        parsed: Parsed,
        old: &PackageRecord,
        recorded: Option<i64>,
        origin: Origin,
        inherit: Option<&str>,
    ) -> Result<Checked, Failure> {
        let name = parsed.name.clone();
        let version = long_version(&parsed.info);
        // assertPackageConsistentLocked("Existing", ..., versionCode): a partial install keeps the installed versionCode
        if inherit.is_some() && version != long_version(&old.info) {
            return Err(refusal_text(
                INVALID_APK,
                format!(
                    "Inconsistent version code {version} in session {session}; expected {}",
                    long_version(&old.info)
                ),
            ));
        }
        // the stored version, else the installed code's; a lower one is a Downgrade, counted by change_of
        let from = recorded.unwrap_or_else(|| long_version(&old.info));
        let change = match change_of(Some(from), version) {
            Err(Downgrade { installed, .. }) => {
                return Err(Failure {
                    code: DOWNGRADE,
                    message: format!(
                        "Update version code {version} is older than current {installed}"
                    ),
                });
            }
            Ok(Change::Unchanged) if origin == Origin::Boot => Change::Unchanged,
            Ok(_) => Change::Updated { from },
        };
        let was = old.app().target_sdk_version;
        let now = parsed
            .info
            .application_info
            .as_ref()
            .map_or(0, |a| a.target_sdk_version);
        if was >= TARGET_SDK_RUNTIME_PERMISSIONS && now < TARGET_SDK_RUNTIME_PERMISSIONS {
            return Err(refusal_text(
                PERMISSION_MODEL,
                format!(
                    "Package {name} new target SDK {now} doesn't support runtime permissions but the old target SDK {was} does."
                ),
            ));
        }
        let registry = self.table.snapshot();
        let new = Lineage::of(
            parsed.info.signing_info.as_ref(),
            &parsed.installed.past_capabilities,
        );
        let hidden = registry.disabled_system().get(&name);
        if !signers_allow_update(&new, old, hidden) {
            return Err(refusal_text(
                UPDATE_INCOMPATIBLE,
                format!("Existing package {name} signatures do not match newer version; ignoring!"),
            ));
        }
        if let Some(message) = native_unmet(
            &name,
            now,
            &parsed.installed.native_libraries,
            registry.libraries(),
        ) {
            return Err(refusal_text(MISSING_SHARED_LIBRARY, message));
        }
        // an update of a system package keeps its partition flags (ScanPackageUtils: the system scan's flags, PRIVILEGED/PRODUCT/SYSTEM_EXT) and is marked updated
        let flags = if old.app().flags & FLAG_SYSTEM != 0 {
            (
                FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP,
                old.app().private_flags & PARTITION_PRIVATE_FLAGS,
            )
        } else {
            (0, 0)
        };
        let names = renames(&parsed, session)?;
        Ok(Checked {
            parsed,
            version,
            change,
            names,
            uid: old.uid,
            fresh: false,
            flags,
        })
    }

    /// Refused staged `session` (`f`): atld drops the session (control `abandon`). A failed abandon is logged; the refusal stands.
    fn abandon(&self, session: u32, f: Failure) -> Failure {
        if let Err(e) = self
            .control
            .abandon(session, &format!("{}: {}", f.code, f.message))
        {
            log(format_args!(
                "install session {session}: abandon failed: {e}"
            ));
        }
        f
    }

    /// The batch becomes visible at once, under the install lock: its permission states, then the table, then each package's settings row (appId, version, flags) and its component
    /// overrides pruned, then both files saved. Before the table publish nothing of it was visible. An empty batch still saves the settings: the boot scans recorded their ids there.
    fn publish(&self, identity: &mut Identity, batch: Vec<Installed>) -> Published {
        let snapshot = self.table.snapshot();
        if batch.is_empty() {
            identity.save();
            return Published {
                reports: Vec::new(),
                audience: Audience {
                    before: Arc::clone(&snapshot),
                    after: snapshot,
                },
            };
        }
        let names: Vec<String> = batch.iter().map(|i| i.record.name().to_owned()).collect();
        let mut frozen = Vec::with_capacity(batch.len());
        let (records, reports): (Vec<PackageRecord>, Vec<Reported>) = batch
            .into_iter()
            .map(|i| {
                frozen.push(i.frozen);
                (i.record, i.reported)
            })
            .unzip();
        // a system copy an update replaces is hidden, not dropped (Settings.disableSystemPackageLPw): the table keeps it as disabled, its row moves to `updated` below
        let mut disabled = snapshot.disabled_system().clone();
        for n in &names {
            if let Some(old) = snapshot
                .by_name(n)
                .filter(|o| is_system_copy(o.app().flags))
            {
                disabled.insert(n.clone(), old.clone());
            }
        }
        let next = snapshot.with_records(records).with_disabled(disabled);
        self.permissions.packages_added(&next, &names);
        self.table.publish(next);
        // restoreComponentSettings (IPH :590-596): an override of a component the new version no longer has goes
        let published = self.table.snapshot();
        for r in &reports {
            if let Some(p) = published.by_name(&r.package) {
                // the stored system row, before the update's row replaces it (AOSP's disabled setting: the copy to fall back to)
                if let Some(row) = identity
                    .settings
                    .packages
                    .get(&r.package)
                    .filter(|e| is_system_copy_row(e.flags))
                    .cloned()
                {
                    identity
                        .settings
                        .updated
                        .entry(r.package.clone())
                        .or_insert(row);
                }
                identity.record(p, &format!("{DATA_APP}/{}", r.package), r.version);
                self.state
                    .retain_components(&r.package, |c| p.has_component(c));
            }
        }
        // one save per publish (D6); a failed save is logged and the install stands (D7), as boot's save in system_services
        identity.save();
        if let Err(e) = self.state.save() {
            log(format_args!("install: package state not saved: {e}"));
        }
        // the freezes end last: a package starts again only once its version is recorded and its state saved (D6)
        drop(frozen);
        self.dexopt_sync();
        Published {
            reports,
            audience: Audience {
                before: snapshot,
                after: published,
            },
        }
    }
}

/// INSTALL_* names (PackageManager.java) of the install path's failures; the message is the error chain.
const INTERNAL: &str = "INSTALL_FAILED_INTERNAL_ERROR";
const INVALID_APK: &str = "INSTALL_FAILED_INVALID_APK";
const DUPLICATE: &str = "INSTALL_FAILED_DUPLICATE_PACKAGE";
const DOWNGRADE: &str = "INSTALL_FAILED_VERSION_DOWNGRADE";
const PERMISSION_MODEL: &str = "INSTALL_FAILED_PERMISSION_MODEL_DOWNGRADE";
const UPDATE_INCOMPATIBLE: &str = "INSTALL_FAILED_UPDATE_INCOMPATIBLE";
const MISSING_SHARED_LIBRARY: &str = "INSTALL_FAILED_MISSING_SHARED_LIBRARY";
/// libraryType of the native lists (SharedLibrariesImpl.java:949, :955), named by the refusal text
const NATIVE_SHARED: &str = "native shared";

/// An installer or control failure: the session fails, nothing of it is committed. Not a refusal: see [`refusal`].
fn failure(code: &'static str, e: anyhow::Error) -> Failure {
    Failure {
        code,
        message: format!("{e:#}"),
    }
}

/// A refusal of a session (PMS's checks): the session fails and takes nothing; counted under its INSTALL_* name (IPackageManager.install). `change_of` counts DOWNGRADE itself.
fn refusal(code: &'static str, e: anyhow::Error) -> Failure {
    refusal_text(code, format!("{e:#}"))
}

fn refusal_text(code: &'static str, message: String) -> Failure {
    atl_diag::refused(DIAG, &format!("install: {code}"));
    Failure { code, message }
}

/// collectSharedLibraryInfos for one `<uses-*-library>` list of `package` (SharedLibrariesImpl.java:995-1044): the first required name `registry` lacks, as AOSP's text;
/// `library_type` names the kind ("native shared"). An optional name is ignored (:1040-1042 logs it only).
fn collect_libraries(
    package: &str,
    libraries: &[UsesLibrary],
    library_type: &str,
    registry: &BTreeMap<String, Library>,
) -> Option<String> {
    libraries
        .iter()
        .find(|l| l.required && !registry.contains_key(&l.name))
        .map(|l| {
            format!(
                "Package {package} requires unavailable {library_type} library {}; failing!",
                l.name
            )
        })
}

/// A package's `<uses-native-library>` refusal against `registry`, enforced for targetSdk above R only (SharedLibrariesImpl.java:945-958, `@EnabledAfter(R)`, Build.java:1241).
fn native_unmet(
    package: &str,
    target_sdk: i32,
    libraries: &[UsesLibrary],
    registry: &BTreeMap<String, Library>,
) -> Option<String> {
    if target_sdk <= VERSION_CODES_R {
        return None;
    }
    collect_libraries(package, libraries, NATIVE_SHARED, registry)
}

/// Work on a staged session's files, by their commit names.
pub type StageWork<'a> = &'a dyn Fn(&[StagedName]) -> Result<(), Failure>;

/// No stage work: a boot scan's session, which is no app's.
fn no_stage_work(_: &[StagedName]) -> Result<(), Failure> {
    Ok(())
}

/// The renames the commit takes: the parse's ApplicationInfo names each staged file (`staged_names`); a parse without one is a refusal.
fn renames(parsed: &Parsed, session: u32) -> Result<Vec<StagedName>, Failure> {
    parsed
        .info
        .application_info
        .as_ref()
        .with_context(|| format!("session {session}: no ApplicationInfo"))
        .and_then(staged_names)
        .with_context(|| format!("session {session}"))
        .map_err(|e| refusal(INVALID_APK, e))
}

/// A session past its refusals, as the commit takes it. `fresh`: `uid` came from the pool for it (a failed commit releases it); an update keeps the installed uid.
struct Checked {
    parsed: Parsed,
    version: i64,
    change: Change,
    names: Vec<StagedName>,
    uid: u32,
    fresh: bool,
    /// (flags, private flags) the record takes beyond the install's own (an update of a system package: FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP)
    flags: (i32, i32),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// One session's install: the package, its uid and longVersionCode, and what the install did to it against the recorded version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reported {
    pub package: String,
    pub uid: u32,
    pub version: i64,
    pub change: Change,
}

/// The tables a publish's package broadcasts are judged against (BroadcastHelper's visibility allow lists, IPH :2447-2450): `before` = the table the publish
/// replaced (REMOVED, REPLACED), `after` = the table it published (ADDED, NEW). Membership is `Packages::visible` on the table, evaluated per receiver.
#[derive(Debug, Clone)]
pub struct Audience {
    pub before: Arc<Packages>,
    pub after: Arc<Packages>,
}

/// What one publish made visible: its reports, and the audience of their package broadcasts.
#[derive(Debug)]
pub struct Published {
    pub reports: Vec<Reported>,
    pub audience: Audience,
}

/// What an install does to a package against its recorded version (see [`change_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Not recorded: PACKAGE_ADDED.
    New,
    /// A higher version than `from`: PACKAGE_ADDED (EXTRA_REPLACING), PACKAGE_REPLACED, MY_PACKAGE_REPLACED to the package (BroadcastHelper.java sendPostInstallBroadcasts :600-720).
    Updated { from: i64 },
    /// The recorded version: nothing.
    Unchanged,
}

/// What an install of `version` does to a package recorded at `recorded` (None: never recorded). Compared as longVersionCode.
/// A lower version is refused, counted: PackageManagerServiceUtils.checkDowngrade :1426-1429 (message text), and isDowngradePermitted :988-992 permits one only on INSTALL_REQUEST_DOWNGRADE, which
/// nothing here sets. The refusal fails that session only ([`Installer::install_one`] keeps the installed package: its code and data stay and it runs, as the installed app does on a device after a refused update).
/// Gap: AOSP's equal-version baseRevisionCode / split revision checks (:1430-1455) need revision codes recorded; not modelled.
pub fn change_of(recorded: Option<i64>, version: i64) -> Result<Change, Downgrade> {
    match recorded {
        None => Ok(Change::New),
        Some(from) if version > from => Ok(Change::Updated { from }),
        Some(installed) if version < installed => {
            let d = Downgrade { version, installed };
            atl_diag::refused(DIAG, "install: INSTALL_FAILED_VERSION_DOWNGRADE");
            log(format_args!("install: {d}"));
            Err(d)
        }
        Some(_) => Ok(Change::Unchanged),
    }
}

/// A session refused as a downgrade: its `version` below the `installed` (recorded) one. Displays checkDowngrade's failure (:1426-1429).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Downgrade {
    pub version: i64,
    pub installed: i64,
}

impl std::fmt::Display for Downgrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "INSTALL_FAILED_VERSION_DOWNGRADE: Update version code {} is older than current {}",
            self.version, self.installed
        )
    }
}

/// PackageInfo.getLongVersionCode (PackageInfo.java :93-94): versionCodeMajor << 32 | versionCode (the minor word unsigned).
pub fn long_version(info: &PackageInfo) -> i64 {
    (i64::from(info.version_code_major) << 32) | (i64::from(info.version_code) & 0xffff_ffff)
}

/// PMS's system scan (InitAppsHelper.scanSystemDirs, before the /data packages): every package dir atl-services-types `system_packages::scan` finds under the runtime root `root` (host path), parsed
/// where it lies; flags by location. A dir the installer refuses (its parse verdict) is skipped with a log line and counted: PMS's "Failed to parse" (InstallPackageHelper.installPackagesFromDir).
/// A dir that names a package already scanned is skipped too (PMS's addForInitLI "Failed to scan"). A skipped /data dir's code is deleted, refused or duplicate ("Deleting invalid package"). Any other end fails the scan: a killed or verdict-less installer, output that does not decode.
/// AOSP's "Unexpected exception occurred while parsing" fails the start in the same way, not the package. The start stops there: `main` returns the error before `services: ready`.
/// An appId is taken only for an accepted package, so a skipped one moves no id.
/// Then the /data scan (InitAppsHelper.java:317-350, then scanDirTracedLI(/data/app)): each name of `data` (atld's `apps/<name>/apk` dirs holding a base APK, name order) parsed in place at
/// `/data/app/<name>`, skipped and refused as a system dir is.
/// A package whose settings row is stored keeps its appId (registered by [`AppIds::from_settings`]); any other takes a new one. Each scanned package's row is recorded in `identity`.
/// Once every dir is scanned, each package's required native libraries are checked against `libraries` (AOSP's wholesale pass, PackageManagerService.java:2333-2336):
/// a package with one absent stays installed and its failure is logged (SharedLibrariesImpl.java:731, :740; AOSP deletes a /data one, not modelled: its install checked them).
pub fn scan(
    control: &ControlSocket,
    root: Option<&Path>,
    data: &[String],
    identity: &mut Identity,
    c: &Config,
    libraries: &BTreeMap<String, Library>,
) -> Result<Vec<PackageRecord>> {
    ensure!(!c.abis.is_empty(), "no device ABI");
    let mut skipped = 0;
    // (android dir, flags, private flags, uniform names): system dirs keep their files' names, /data dirs hold the install's base.apk / split_*.apk
    let mut dirs: Vec<(String, i32, i32, bool)> = Vec::new();
    if let Some(root) = root {
        let found =
            system_packages::scan(root).with_context(|| format!("scanning {}", root.display()))?;
        skipped += found.skipped.len();
        for s in &found.skipped {
            log(format_args!(
                "scan {}: skipped: not a package dir",
                s.display()
            ));
        }
        dirs.extend(
            found
                .dirs
                .iter()
                .map(|d| (d.android_path(), d.flags, d.private_flags, false)),
        );
    }
    let first_data = dirs.len();
    dirs.extend(
        data.iter()
            .map(|name| (format!("{DATA_APP}/{name}"), 0, 0, true)),
    );
    let mut records: Vec<PackageRecord> = Vec::new();
    // system packages whose /data copy this boot removed (system_copy_decision): their /data dir is not scanned
    let mut removed: BTreeSet<String> = BTreeSet::new();
    // /data copies scanned as the update of a hidden system copy (identity.disabled); a hidden copy without one stands again below
    let mut rescanned: BTreeSet<String> = BTreeSet::new();
    // two batches, each parsed at once and committed in order: the system dirs, then the /data dirs the system pass left
    let system: Vec<String> = dirs[..first_data].iter().map(|d| d.0.clone()).collect();
    let mut replies = control.scan_many(&system)?.into_iter();
    for (i, (dir, flags, private_flags, uniform)) in dirs.into_iter().enumerate() {
        if i == first_data {
            identity.reserve_legacy();
            let left: Vec<String> = data
                .iter()
                .filter(|name| !removed.contains(*name))
                .map(|name| format!("{DATA_APP}/{name}"))
                .collect();
            replies = control.scan_many(&left)?.into_iter();
        }
        let data_name = dir
            .strip_prefix(DATA_APP)
            .and_then(|n| n.strip_prefix('/'))
            .map(str::to_owned);
        if let Some(name) = data_name.as_deref()
            && removed.contains(name)
        {
            log(format_args!(
                "scan {dir}: skipped: the system package of this name replaces it"
            ));
            continue;
        }
        // a /data copy of a hidden system copy is that copy's update: FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP, the copy's partition flags
        let (flags, private_flags) =
            match data_name.as_deref().and_then(|n| identity.disabled.get(n)) {
                Some(hidden) => (
                    FLAG_SYSTEM | FLAG_UPDATED_SYSTEM_APP,
                    hidden.app().private_flags & PARTITION_PRIVATE_FLAGS,
                ),
                None => (flags, private_flags),
            };
        // a refused parse ("Failed to parse") or a duplicate name ("Failed to scan"; also reached by a /data copy whose store row is lost). A name is taken by a recorded package
        // (assertPackageIsValid :4669-4673 DUPLICATE_PACKAGE) and, for a system dir, by a hidden system copy: AOSP keeps that one off mPackages and skips a later system dir of it by its
        // disabled setting (addForInitLI "ignored: updated version .. better than this"). The /data dir of a hidden name is its update, no duplicate.
        // First system dir wins, hidden as recorded; AOSP would enable a later one versioned above the /data copy, not modelled.
        let reply = replies.next().context("fewer scan ends than dirs")?;
        let accepted = match reply? {
            ScanReply::Staged(frames) => {
                let parsed = Parsed::read(&frames)
                    .with_context(|| format!("scan {dir}: installer output"))?;
                if records.iter().any(|r| r.name() == parsed.name)
                    || (!uniform && identity.disabled.contains_key(&parsed.name))
                {
                    Err(format!("package {} already scanned", parsed.name))
                } else {
                    Ok(parsed)
                }
            }
            ScanReply::Refused(verdict) => Err(format!("failed to parse: {verdict}")),
        };
        let parsed = match accepted {
            Ok(parsed) => parsed,
            Err(why) => {
                skipped += 1;
                log(format_args!("scan {dir}: skipped: {why}"));
                // AOSP installPackagesFromDir (InstallPackageHelper :3884-3890): any scan error of a non-system dir deletes its code; data dirs stay (destroyAppData is not called)
                if let Some(name) = data_name.as_deref() {
                    log(format_args!("Deleting invalid package at {dir}"));
                    control
                        .remove_code(name)
                        .with_context(|| format!("removing the /data code of {name}"))?;
                }
                continue;
            }
        };
        // a shared user's package runs under the shared user's id (ScanPackageUtils: the PackageSetting's appId is its SharedUserSetting's); else the stored id (Settings.readLPw), else a new one
        let stored = identity
            .settings
            .packages
            .get(&parsed.name)
            .map(|e| e.app_id);
        let uid = match (parsed.info.shared_user_id.as_deref(), stored) {
            (Some(shared), _) => identity.ids.shared_user(shared),
            (None, Some(id)) => Some(id),
            (None, None) => identity.ids.acquire(),
        }
        .context("no application id left")?;
        control
            .scan_commit(&dir, &parsed.name, uid)
            .with_context(|| format!("committing scanned {}", parsed.name))?;
        let version = long_version(&parsed.info);
        let name = parsed.name.clone();
        let mut record = parsed.record(uid, &dir, uniform, (flags, private_flags), c);
        launcher_entries::store_icons(c.icon_dir.as_deref(), &name, &mut record.launcher);
        record.install_source = identity.install_source(&name, &dir);
        if !uniform
            && system_copy_decision(identity, control, &record, &dir, version, &mut removed)?
        {
            // hidden: the /data copy is its update. The stored copy row is kept when one is (a later boot compares against it)
            identity
                .settings
                .updated
                .entry(name.clone())
                .or_insert_with(|| Identity::entry(&record, &dir, version));
            identity.disabled.insert(name, record);
            continue;
        }
        if uniform && identity.disabled.contains_key(&name) {
            rescanned.insert(name.clone());
        }
        identity.record(&record, &dir, version);
        records.push(record);
    }
    // no /data dir scanned: the floor still precedes the boot sessions
    identity.reserve_legacy();
    // a hidden copy whose /data update was not scanned stands again (its update is gone): its row is the copy's
    for (name, record) in std::mem::take(&mut identity.disabled) {
        if rescanned.contains(&name) {
            identity.disabled.insert(name, record);
            continue;
        }
        log(format_args!(
            "scan: system package {name} enabled: its /data update is gone"
        ));
        if let Some(row) = identity.settings.updated.remove(&name) {
            identity.settings.packages.insert(name, row);
        }
        records.push(record);
    }
    // a stored package no scan found is uninstalled: it installs nothing any more
    let gone: Vec<String> = identity
        .settings
        .packages
        .keys()
        .filter(|n| !records.iter().any(|r| r.name() == n.as_str()))
        .cloned()
        .collect();
    for name in &gone {
        identity.settings.package_gone(name);
        for r in &mut records {
            r.install_source.package_gone(name);
        }
    }
    for r in &records {
        if let Some(message) = native_unmet(
            r.name(),
            r.app().target_sdk_version,
            &r.native_libraries,
            libraries,
        ) {
            log(format_args!(
                "updateAllSharedLibrariesLPw failed: {message}"
            ));
        }
    }
    let on_data = records
        .iter()
        .filter(|r| r.app().flags & crate::packages::FLAG_SYSTEM == 0)
        .count();
    log(format_args!(
        "scan: {} system packages, {skipped} skipped",
        records.len() - on_data
    ));
    if !data.is_empty() {
        log(format_args!("scan: {on_data} /data packages"));
    }
    Ok(records)
}

/// PackageManagerServiceUtils.verifySignatures :529-546: `new` may replace the installed code, and the hidden system copy too if there is one (matchSignatureInSystem :505-520): the installed update may have
/// rotated from the copy's key, so a match with one says nothing about the other.
fn signers_allow_update(
    new: &Lineage,
    installed: &PackageRecord,
    hidden: Option<&PackageRecord>,
) -> bool {
    std::iter::once(installed)
        .chain(hidden)
        .all(|p| new.may_replace(&p.lineage()))
}

/// A system copy, not an update of one (FLAG_UPDATED_SYSTEM_APP clear): what an installed update hides.
pub(crate) fn is_system_copy(flags: i32) -> bool {
    flags & FLAG_SYSTEM != 0 && flags & FLAG_UPDATED_SYSTEM_APP == 0
}

/// [`is_system_copy`] over a stored row's flags (Entry.flags).
fn is_system_copy_row(flags: i64) -> bool {
    i32::try_from(flags).is_ok_and(is_system_copy)
}

/// The boot scan's decision for system copy `record` at `dir` (version `version`) whose name the store already holds: an `updated` row (an update was installed over it) or a
/// /data row (a /data install that a system copy arrives over). AOSP scanSystemPackageLI / addForInitLI (InstallPackageHelper :4267-4460).
/// true = hidden: the /data copy is the update, the copy goes to `identity.disabled`. false = recorded; a /data copy of the name is removed (`removed`): the code goes (RemoveCode), the data dirs stay.
/// No row for the name (e.g. the store lost): false, nothing decided; a /data copy of it is then a duplicate: skipped, its code deleted ([`scan`]).
fn system_copy_decision(
    identity: &mut Identity,
    control: &ControlSocket,
    record: &PackageRecord,
    dir: &str,
    version: i64,
    removed: &mut BTreeSet<String>,
) -> Result<bool> {
    let name = record.name().to_owned();
    if let Some(updated) = identity.settings.updated.get(&name) {
        if version > updated.long_version_code {
            log(format_args!(
                "System package updated; name: {name}; {} --> {version}; {dir}",
                updated.long_version_code
            ));
            control
                .remove_code(&name)
                .with_context(|| format!("removing the /data code of {name}"))?;
            identity.settings.updated.remove(&name);
            removed.insert(name);
            return Ok(false);
        }
        log(format_args!(
            "System package disabled; name: {name}; old: {} @ {version}; new: {dir} @ {}",
            updated.code_path, updated.long_version_code
        ));
        return Ok(true);
    }
    // a /data install, not an update (FLAG_SYSTEM clear)
    let Some(stored) = identity
        .settings
        .packages
        .get(&name)
        .filter(|e| {
            e.code_path.starts_with(&format!("{DATA_APP}/"))
                && e.flags & i64::from(FLAG_SYSTEM) == 0
        })
        .cloned()
    else {
        return Ok(false);
    };
    // the update rule again (scanPackageForInitLI :4413-4419), over digests: the row keeps no certificate
    let copy = Identity::entry(record, dir, version);
    let mismatch = !copy.lineage().may_replace(&stored.lineage());
    if !mismatch && version <= stored.long_version_code {
        log(format_args!(
            "System package disabled; name: {name}; old: {} @ {}; new: {dir} @ {version}",
            stored.code_path, stored.long_version_code
        ));
        return Ok(true);
    }
    let verdict = if mismatch {
        "System package signature mismatch"
    } else {
        "System package enabled"
    };
    log(format_args!(
        "{verdict}; name: {name}; {} @ {} --> {dir} @ {version}",
        stored.code_path, stored.long_version_code
    ));
    control
        .remove_code(&name)
        .with_context(|| format!("removing the /data code of {name}"))?;
    removed.insert(name);
    Ok(false)
}

/// One installer run's decoded frames, and the package name they give.
struct Parsed {
    name: String,
    info: PackageInfo,
    installed: Decoded,
}

impl Parsed {
    fn read(frames: &str) -> Result<Parsed> {
        let bytes = std::fs::read(frames).with_context(|| format!("reading {frames}"))?;
        let mut installed =
            crate::installed::decode(&bytes).map_err(|e| anyhow::anyhow!("{frames}: {e}"))?;
        let info = std::mem::take(&mut installed.package);
        let name = info.package_name.clone().context("no package name")?;
        Ok(Parsed {
            name,
            info,
            installed,
        })
    }

    /// The package's record: PMS's per-package fields (uid, code and data paths, flags by location), its instruction set from `primaryCpuAbi`.
    fn record(
        self,
        uid: u32,
        code_dir: &str,
        uniform_names: bool,
        (flags, private_flags): (i32, i32),
        c: &Config,
    ) -> PackageRecord {
        let Parsed {
            name,
            mut info,
            installed,
        } = self;
        let primary = info
            .application_info
            .as_ref()
            .and_then(|a| a.primary_cpu_abi.clone());
        let isa = instruction_set(primary.as_deref(), &c.abis).to_owned();
        let secondary_isa = info
            .application_info
            .as_ref()
            .and_then(|a| a.secondary_cpu_abi.as_deref())
            .map(|abi| instruction_set(Some(abi), &c.abis).to_owned());
        // PackageInfoUtils.initForUser (AOSP :1062-1068): package `android` keeps dataDir = /data/system, with no device-protected dir
        let system = name == atl_services_types::permission::PLATFORM_PACKAGE;
        let data_dir = if system {
            DATA_SYSTEM.to_owned()
        } else {
            format!("{DATA_USER}/0/{name}")
        };
        let device_dir = (!system).then(|| format!("{DATA_USER_DE}/0/{name}"));
        InstallFields {
            uid,
            code_dir,
            isa: &isa,
            secondary_isa: secondary_isa.as_deref(),
            data_dir: &data_dir,
            device_protected_data_dir: device_dir.as_deref(),
            uniform_names,
            flags,
            private_flags,
        }
        .apply(&mut info);
        // ScanPackageUtils.java:936-945: a non-system package is never persistent, whatever its manifest says
        if flags & crate::packages::FLAG_SYSTEM == 0
            && let Some(app) = info.application_info.as_mut()
        {
            app.flags &= !crate::packages::FLAG_PERSISTENT;
        }
        log(format_args!(
            "install {name}: uid {uid}, code {code_dir}, flags {flags:#x} private {private_flags:#x}, primary-abi {}, isa {isa}",
            primary.as_deref().unwrap_or("none")
        ));
        // targetSdk decides the implicit org.apache.http.legacy (installed.rs with_implicit_libraries)
        let target_sdk = info
            .application_info
            .as_ref()
            .map_or(0, |a| a.target_sdk_version);
        PackageRecord {
            info,
            intents: installed.intents,
            libraries: crate::installed::with_implicit_libraries(installed.libraries, target_sdk),
            native_libraries: installed.native_libraries,
            force_queryable: installed.force_queryable,
            queries: installed.queries,
            // ScanPackageUtils.java:936-939: a non-system package cannot mark any broadcast as protected
            protected_broadcasts: if flags & crate::packages::FLAG_SYSTEM != 0 {
                installed.protected_broadcasts
            } else {
                Vec::new()
            },
            properties: installed.properties,
            authenticators: installed.authenticators,
            sync_adapters: installed.sync_adapters,
            launcher: installed.launcher,
            see_through: installed.see_through,
            past_capabilities: installed.past_capabilities,
            install_source: InstallSource::default(),
            uid,
            instruction_set: isa,
        }
    }
}

/// PackageInstallerSession's uniform naming (validateApkInstallLocked -> ApkLiteParseUtils.splitNameToFileName: `base.apk`, `split_<split name>.apk`) of the files the installer parsed, read from the
/// parse's own paths: the base's `sourceDir`, split i's `splitSourceDirs[i]` with `splitNames[i]` (one order, PackageLite). A split is named by its parse, never by its session file name.
fn staged_names(app: &ApplicationInfo) -> Result<Vec<StagedName>> {
    let file = |path: &Option<String>| -> Result<String> {
        let path = path.as_deref().context("a parsed APK without a path")?;
        Ok(Path::new(path)
            .file_name()
            .with_context(|| format!("{path}: no file name"))?
            .to_string_lossy()
            .into_owned())
    };
    let mut names = vec![StagedName {
        staged: file(&app.source_dir)?,
        name: "base.apk".to_owned(),
    }];
    let splits = app.split_names.as_deref().unwrap_or_default();
    let paths = app.split_source_dirs.as_deref().unwrap_or_default();
    ensure!(
        splits.len() == paths.len(),
        "{} split names but {} split paths",
        splits.len(),
        paths.len()
    );
    for (split, path) in splits.iter().zip(paths) {
        let split = split.as_deref().context("a split without a name")?;
        names.push(StagedName {
            staged: file(path)?,
            name: format!("split_{split}.apk"),
        });
    }
    Ok(names)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "a test: the installer's end is a real child (sh kills itself or exits with a verdict); no runtime process starts"
)]
mod tests {
    use super::*;
    use crate::packages::Packages;
    use atl_broker::control::{Request, Response};

    /// The count of the downgrade refusal (change_of's diag line).
    fn downgrades() -> u64 {
        atl_diag::counts()
            .into_iter()
            .find(|(_, api, _)| api == "IPackageManager.install: INSTALL_FAILED_VERSION_DOWNGRADE")
            .map_or(0, |(_, _, n)| n)
    }

    #[test]
    fn change_compares_longversioncode_against_the_recorded_one() {
        // PackageInfo.getLongVersionCode (PackageInfo.java :93-94): a higher major word beats any minor one
        assert_eq!(change_of(None, 5).unwrap(), Change::New);
        assert_eq!(change_of(Some(4), 5).unwrap(), Change::Updated { from: 4 });
        assert_eq!(change_of(Some(5), 5).unwrap(), Change::Unchanged);
        assert_eq!(
            change_of(Some(0xffff_ffff), 1 << 32).unwrap(),
            Change::Updated { from: 0xffff_ffff }
        );
    }

    #[test]
    fn a_lower_version_is_refused_and_counted() {
        // checkDowngrade :1426-1429: the failure code and message text; minor word 0xffff_ffff of major 0 is below major 1
        let before = downgrades();
        let e = change_of(Some(5), 4).unwrap_err().to_string();
        assert_eq!(
            e,
            "INSTALL_FAILED_VERSION_DOWNGRADE: Update version code 4 is older than current 5"
        );
        assert!(change_of(Some(1 << 32), 0xffff_ffff).is_err());
        assert_eq!(downgrades(), before + 2);
    }

    /// An installer output of `package` at `version`, its base at `dir`/base.apk; targetSdk 35, unsigned.
    fn frames_file(path: &Path, package: &str, version: i32, dir: &str) {
        frames_file_with(path, package, version, dir, 35, None, &[]);
    }

    /// `frames_file` with the targetSdk, one signing certificate (`cert`; None: no signing info) and the activities `classes` (`fixture::activity`).
    fn frames_file_with(
        path: &Path,
        package: &str,
        version: i32,
        dir: &str,
        target_sdk: i32,
        cert: Option<&[u8]>,
        classes: &[&str],
    ) {
        let info = package_info(package, version, dir, target_sdk, cert, classes);
        write_frames(path, &info, (&[], &[]));
    }

    /// The PackageInfo of an installer output: `package` at `version`, its base at `dir`/base.apk, targetSdk `target_sdk`, one signing certificate (`cert`), the activities `classes`.
    fn package_info(
        package: &str,
        version: i32,
        dir: &str,
        target_sdk: i32,
        cert: Option<&[u8]>,
        classes: &[&str],
    ) -> PackageInfo {
        use atl_parcelables::codecs::android::content::pm::PackageInfo::{
            Signature, SigningDetails,
        };
        let mut app = ApplicationInfo::default();
        app.item.package_name = Some(package.into());
        app.target_sdk_version = target_sdk;
        app.source_dir = Some(format!("{dir}/base.apk"));
        PackageInfo {
            package_name: Some(package.into()),
            version_code: version,
            application_info: Some(app),
            activities: Some(
                classes
                    .iter()
                    .map(|c| Some(crate::packages::fixture::activity(package, c)))
                    .collect(),
            ),
            signing_info: cert.map(|c| SigningDetails::Known {
                signatures: Some(vec![Some(Signature {
                    bytes: Some(c.to_vec()),
                })]),
                scheme_version: 3,
                public_keys: None,
                past_signing_certificates: None,
            }),
            ..Default::default()
        }
    }

    /// The installer's output for `info`: its PackageInfo frame, then the package-fields frame with the `<uses-library>` pairs empty, the `<uses-native-library>` pair `natives` (required, optional).
    fn write_frames(path: &Path, info: &PackageInfo, natives: (&[&str], &[&str])) {
        use atl_parcelables::parts::Part;
        use atl_services_types::installer_output::{Kind, write_frame};
        use binder::binder_impl::Parcel;
        let mut p = Parcel::new();
        info.write(&mut p.borrowed()).expect("encode");
        let list = |v: &[&str]| Some(v.iter().map(|s| Some((*s).to_owned())).collect::<Vec<_>>());
        let mut fields = Parcel::new();
        let none: Option<Vec<Option<String>>> = Some(vec![]);
        fields.write(&none).expect("required");
        fields.write(&none).expect("optional");
        fields.write(&list(natives.0)).expect("native required");
        fields.write(&list(natives.1)).expect("native optional");
        fields.write(&false).expect("forceQueryable");
        fields.write(&none).expect("query packages");
        fields.write(&none).expect("query providers");
        atl_parcelables::parts::w_typed_list::<atl_parcelables::android::content::Intent>(
            &mut fields.borrowed(),
            &Some(vec![]),
        )
        .expect("query intents");
        fields.write(&none).expect("protected");
        for _ in 0..5 {
            atl_parcelables::parts::w_typed_list::<
                atl_parcelables::android::content::pm::PackageManager_Property,
            >(&mut fields.borrowed(), &Some(vec![]))
            .expect("properties");
        }
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &p.marshal().expect("marshal")).expect("frame");
        write_frame(
            &mut out,
            Kind::PackageFields,
            &fields.marshal().expect("marshal"),
        )
        .expect("frame");
        std::fs::write(path, out).expect("frames");
    }

    /// Two system dirs of one name over its /data update (both settings rows stored): the first is the hidden copy, the second is skipped as already scanned -> atld gets one system commit, then the update's.
    #[test]
    fn a_second_system_dir_of_a_hidden_package_is_skipped() {
        const NAME: &str = "com.example.app";
        let tmp = std::env::temp_dir().join(format!("atl-install-dup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let data_dir = format!("{DATA_APP}/{NAME}");
        let [first, second] =
            ["First", "Second"].map(|d| format!("{}/priv-app/{d}", atl_android_paths::PRODUCT));
        let dirs = [
            (first.as_str(), 1),
            (second.as_str(), 1),
            (data_dir.as_str(), 2),
        ];
        let mut frames = BTreeMap::new();
        for (i, (dir, version)) in dirs.iter().enumerate() {
            std::fs::create_dir_all(tmp.join(dir.trim_start_matches('/'))).expect("dir");
            let path = tmp.join(format!("{i}.frames"));
            frames_file(&path, NAME, *version, dir);
            frames.insert((*dir).to_owned(), path.to_string_lossy().into_owned());
        }
        let commits = Arc::new(Mutex::new(Vec::new()));
        let committed = Arc::clone(&commits);
        let (control, server) = fake_atld(move |r| match r {
            Request::ScanMany { dirs } => staged(&dirs, |dir| frames[dir].clone()),
            Request::ScanCommit { dir, .. } => {
                committed.lock().expect("commits").push(dir);
                Response::Committed
            }
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let mut identity = Identity::fresh();
        stored(&mut identity, NAME, 10_001, 2);
        let mut system = identity.settings.packages[NAME].clone();
        system.code_path = dirs[0].0.to_owned();
        system.long_version_code = 1;
        system.flags = i64::from(FLAG_SYSTEM);
        identity.settings.updated.insert(NAME.to_owned(), system);
        let records = scan(
            &control,
            Some(&tmp),
            &[NAME.to_owned()],
            &mut identity,
            &test_config(),
            &BTreeMap::new(),
        )
        .expect("a duplicate system dir does not fail the scan");
        drop(control);
        server.join().expect("server");
        assert_eq!(*commits.lock().expect("commits"), [dirs[0].0, dirs[2].0]);
        assert_eq!(records.len(), 1);
        assert_eq!(identity.disabled.len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A boot session at version 1 over the recorded 2: that session alone is refused (INSTALL_FAILED_VERSION_DOWNGRADE, both versionCodes, carried to atld on `Abandon` for its user line),
    /// the boot goes on and reports nothing for it: the installed package stays as the /data boot scan registered it.
    #[test]
    fn a_refused_boot_downgrade_fails_that_session_alone() {
        use atl_broker::control::{self, Request, Response};
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        let tmp = std::env::temp_dir().join(format!("atl-install-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let session_frames = tmp.join("0.frames");
        frames_file(
            &session_frames,
            "com.example.app",
            1,
            &format!("{DATA_APP}/vmdl0.tmp"),
        );
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let sf = session_frames.to_string_lossy().into_owned();
        let server = std::thread::spawn(move || {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let record = std::sync::Arc::clone(&seen);
            let answer = move |r: Request| {
                let answer = match &r {
                    Request::Install { session: 0, .. } => Response::Staged { frames: sf.clone() },
                    Request::Abandon {
                        session: 0,
                        refusal,
                    } if refusal
                        == "INSTALL_FAILED_VERSION_DOWNGRADE: Update version code 1 is older than current 2" =>
                    {
                        Response::Abandoned
                    }
                    other => Response::Error {
                        message: format!("unexpected {other:?}"),
                    },
                };
                record.lock().expect("seen").push(
                    format!("{r:?}")
                        .split([' ', '{', '('])
                        .next()
                        .unwrap_or("")
                        .to_owned(),
                );
                answer
            };
            control::serve_lanes(
                theirs,
                answer.clone(),
                answer.clone(),
                answer,
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
            std::sync::Arc::try_unwrap(seen)
                .expect("serve_lanes dropped its handlers")
                .into_inner()
                .expect("seen")
        });
        let state = Arc::new(PackageUserStates::default());
        let table = empty_table(&state);
        let control = Arc::new(ControlSocket::new(ours));
        let installer = installer_over(&control, &table, &state);
        stored(
            &mut installer.identity.lock().expect("identity"),
            "com.example.app",
            10_001,
            2,
        );
        let reports = installer
            .boot(&[0])
            .expect("the boot goes on without the refused session")
            .reports;
        drop(installer);
        drop(control);
        assert_eq!(server.join().expect("server"), ["Install", "Abandon"]);
        assert!(reports.is_empty(), "{reports:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The answer to `ScanMany` over `dirs`: every dir parsed, its frames file `of(dir)`.
    fn staged(dirs: &[String], of: impl Fn(&str) -> String) -> Response {
        atl_broker::control::scanned(
            dirs.iter()
                .map(|dir| atl_broker::control::ScanEnd::Staged { frames: of(dir) })
                .collect(),
        )
    }

    /// (the ScanMany batches, the commits, the removed packages)
    type Seen = (Vec<Vec<String>>, Vec<(String, u32)>, Vec<String>);

    /// Two system dirs and a /data package, each with its own name, over a fake atld: the ScanMany batches sent, the ScanCommits (dir, uid) and the RemoveCodes in order.
    /// `system`: the first system copy's version over a stored /data update of it (that update's name is then `UPDATED`), else no stored state. `refused`: the dir ending so does not parse.
    fn scan_batches(tag: &str, system: Option<i32>, refused: Option<&'static str>) -> Seen {
        const UPDATED: &str = "com.example.a";
        let tmp = std::env::temp_dir().join(format!("atl-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let [a, b] = ["A", "B"].map(|d| format!("{}/priv-app/{d}", atl_android_paths::PRODUCT));
        let data_name = if system.is_some() {
            UPDATED
        } else {
            "com.example.c"
        };
        let data_dir = format!("{DATA_APP}/{data_name}");
        let mut frames = BTreeMap::new();
        for (i, (dir, name, version)) in [
            (&a, UPDATED, system.unwrap_or(1)),
            (&b, "com.example.b", 1),
            (&data_dir, data_name, 2),
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::create_dir_all(tmp.join(dir.trim_start_matches('/'))).expect("dir");
            let path = tmp.join(format!("{i}.frames"));
            frames_file(&path, name, version, dir);
            frames.insert(dir.clone(), path.to_string_lossy().into_owned());
        }
        let seen = Arc::new(Mutex::new((Vec::new(), Vec::new(), Vec::new())));
        let record = Arc::clone(&seen);
        use atl_broker::control::ScanEnd;
        let (control, server) = fake_atld(move |r| {
            let mut seen = record.lock().expect("seen");
            match r {
                Request::ScanMany { dirs } => {
                    seen.0.push(dirs.clone());
                    atl_broker::control::scanned(
                        dirs.iter()
                            .map(|dir| match refused {
                                Some(end) if dir.ends_with(end) => ScanEnd::Refused {
                                    message: "parse error -2: x".into(),
                                },
                                _ => ScanEnd::Staged {
                                    frames: frames[dir].clone(),
                                },
                            })
                            .collect(),
                    )
                }
                Request::ScanCommit { dir, uid, .. } => {
                    seen.1.push((dir, uid));
                    Response::Committed
                }
                Request::RemoveCode { package } => {
                    seen.2.push(package);
                    Response::CodeRemoved
                }
                other => Response::Error {
                    message: format!("unexpected {other:?}"),
                },
            }
        });
        let mut identity = Identity::fresh();
        if system.is_some() {
            stored(&mut identity, UPDATED, 10_001, 2);
            let mut row = identity.settings.packages[UPDATED].clone();
            row.code_path = a.clone();
            row.long_version_code = 1;
            row.flags = i64::from(FLAG_SYSTEM);
            identity.settings.updated.insert(UPDATED.to_owned(), row);
        }
        scan(
            &control,
            Some(&tmp),
            &[data_name.to_owned()],
            &mut identity,
            &test_config(),
            &BTreeMap::new(),
        )
        .expect("scan");
        drop(control);
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&tmp);
        let seen = seen.lock().expect("seen").clone();
        seen
    }

    #[test]
    fn the_system_dirs_then_the_data_dirs_are_scanned_and_committed_in_their_order() {
        let (batches, commits, _) = scan_batches("order", None, None);
        let [a, b] = ["A", "B"].map(|d| format!("{}/priv-app/{d}", atl_android_paths::PRODUCT));
        let data = format!("{DATA_APP}/com.example.c");
        assert_eq!(batches, [vec![a.clone(), b.clone()], vec![data.clone()]]);
        assert_eq!(consecutive(&commits), [a, b, data]);
    }

    /// The committed dirs, whose uids were taken one after another in this order.
    fn consecutive(commits: &[(String, u32)]) -> Vec<String> {
        for pair in commits.windows(2) {
            assert_eq!(pair[1].1, pair[0].1 + 1, "{commits:?}");
        }
        commits.iter().map(|c| c.0.clone()).collect()
    }

    #[test]
    fn a_dir_that_does_not_parse_leaves_the_others_of_its_batch() {
        let (_, commits, _) = scan_batches("one-refused", None, Some("/priv-app/A"));
        let b = format!("{}/priv-app/B", atl_android_paths::PRODUCT);
        let data = format!("{DATA_APP}/com.example.c");
        assert_eq!(consecutive(&commits), [b, data]);
    }

    #[test]
    fn a_data_dir_the_system_pass_removed_is_not_scanned() {
        let (batches, _, removed) = scan_batches("removed", Some(3), None);
        let [a, b] = ["A", "B"].map(|d| format!("{}/priv-app/{d}", atl_android_paths::PRODUCT));
        assert_eq!(removed, ["com.example.a"]);
        assert_eq!(batches, [vec![a, b]]);
    }

    /// A fake atld on a socketpair: `answer` serves the control protocol; the services' end comes back as a ControlSocket. Drop it, then join the server.
    fn fake_atld(
        answer: impl Fn(Request) -> Response + Clone + Send + 'static,
    ) -> (Arc<ControlSocket>, std::thread::JoinHandle<()>) {
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let server = std::thread::spawn(move || {
            atl_broker::control::serve_lanes(
                theirs,
                answer.clone(),
                answer.clone(),
                answer,
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        (Arc::new(ControlSocket::new(ours)), server)
    }

    /// A package stop that stops nothing: these tests run no process.
    struct NoStops;
    impl PackageStops for NoStops {
        fn freeze(&self, _package: &str) -> Box<dyn Send> {
            Box::new(())
        }
        fn committing(&self) -> Box<dyn Send> {
            Box::new(())
        }
    }

    /// The services' installer over `control`, `table` and `state` (the table's user state): the device's ABI, a fresh id pool, the permissions of the table's list.
    fn installer_over(
        control: &Arc<ControlSocket>,
        table: &Arc<PackageTable>,
        state: &Arc<PackageUserStates>,
    ) -> Installer {
        installer_with(control, table, state, Arc::new(NoStops))
    }

    /// [`installer_over`] with `stops` as the package freezer.
    fn installer_with(
        control: &Arc<ControlSocket>,
        table: &Arc<PackageTable>,
        state: &Arc<PackageUserStates>,
        stops: Arc<dyn PackageStops>,
    ) -> Installer {
        let permissions = Arc::new(Permissions::new(&table.snapshot()));
        Installer::new(
            Arc::clone(control),
            test_config(),
            Identity::fresh(),
            Arc::clone(table),
            permissions,
            Arc::clone(state),
            stops,
        )
    }

    /// The device's ABI for the tests: x86_64.
    fn test_config() -> Config {
        Config {
            icon_dir: None,
            abis: vec![SupportedAbi {
                abi: "x86_64".into(),
                isa: "x86_64".into(),
            }],
        }
    }

    /// Counts the freezes taken; the guard drops at once (these tests run no process).
    struct CountingStops(Arc<std::sync::atomic::AtomicUsize>);
    impl PackageStops for CountingStops {
        fn freeze(&self, _package: &str) -> Box<dyn Send> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::new(())
        }
        fn committing(&self) -> Box<dyn Send> {
            Box::new(())
        }
    }

    /// [`fake_atld`] that also records each request's name (the first word of its Debug form); the join gives the names in arrival order.
    fn recording_atld(
        answer: impl Fn(Request) -> Response + Clone + Send + 'static,
    ) -> (Arc<ControlSocket>, std::thread::JoinHandle<Vec<String>>) {
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let server = std::thread::spawn(move || {
            let serve = move |r: Request| {
                let name = format!("{r:?}")
                    .split([' ', '{', '('])
                    .next()
                    .unwrap_or("")
                    .to_owned();
                record.lock().expect("seen").push(name);
                answer(r)
            };
            atl_broker::control::serve_lanes(
                theirs,
                serve.clone(),
                serve.clone(),
                serve,
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
            let names = seen.lock().expect("seen").clone();
            names
        });
        (Arc::new(ControlSocket::new(ours)), server)
    }

    /// `name`'s settings row as an earlier install stored it: /data code at `version`, appId `uid` registered.
    fn stored(identity: &mut Identity, name: &str, uid: u32, version: i64) {
        identity.ids.register(uid);
        identity.settings.packages.insert(
            name.to_owned(),
            Entry {
                app_id: uid,
                code_path: format!("{DATA_APP}/{name}"),
                long_version_code: version,
                flags: 0,
                private_flags: 0,
                signers: Vec::new(),
                past_signers: Vec::new(),
                install_source: InstallSource::default(),
            },
        );
    }

    /// A table holding `record` over `state`.
    fn table_with(state: &Arc<PackageUserStates>, record: PackageRecord) -> Arc<PackageTable> {
        Arc::new(PackageTable::new(
            Packages::new(vec![record], BTreeMap::new()).with_user_state_arc(Arc::clone(state)),
        ))
    }

    /// The record `package` at `version` has once installed: its frames parsed and recorded at uid 10_001, flags as its location gives (`flags`).
    fn installed_record(
        tag: &str,
        package: &str,
        version: i32,
        target_sdk: i32,
        cert: Option<&[u8]>,
        flags: i32,
    ) -> PackageRecord {
        let path =
            std::env::temp_dir().join(format!("atl-install-{tag}-{}.frames", std::process::id()));
        let dir = format!("{DATA_APP}/{package}");
        frames_file_with(&path, package, version, &dir, target_sdk, cert, &[]);
        let parsed = Parsed::read(&path.to_string_lossy()).expect("installed frames");
        let _ = std::fs::remove_file(&path);
        parsed.record(10_001, &dir, false, (flags, 0), &test_config())
    }

    /// A recorded row carries the package's signer digests (packages.xml `<sigs>`): SHA-256 of the one cert b"a" (published value).
    #[test]
    fn record_stores_signer_digests() {
        let r = installed_record("sigs", "com.sig", 3, 30, Some(b"a"), 0);
        let mut identity = Identity::fresh();
        identity.record(&r, &format!("{DATA_APP}/com.sig"), 3);
        let e = &identity.settings.packages["com.sig"];
        assert_eq!((e.app_id, e.long_version_code), (10_001, 3));
        assert_eq!(
            e.signers,
            ["ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"]
        );
    }

    /// What one Session install did: its report or refusal, the requests the control saw in order, and the freezes taken.
    struct Outcome {
        result: Result<Reported, Failure>,
        requests: Vec<String>,
        freezes: usize,
    }

    /// One test session's package: `package` at `version`, targetSdk `target`, signed by `cert`; its `<uses-native-library>` lists (`natives`: required, optional); the public
    /// native libraries the registry holds (`registry`).
    struct Spec<'a> {
        package: &'a str,
        version: i32,
        target: i32,
        cert: Option<&'a [u8]>,
        natives: (&'a [&'a str], &'a [&'a str]),
        registry: &'a [&'a str],
    }

    /// One Session install (session 0) of `package` at `version` (targetSdk `target`, signed by `cert`) over `recorded` (the installed record and its recorded version). The pool
    /// holds the installed uid, as boot leaves it. The fake atld stages, commits and abandons; any other request is an error.
    fn session_over(
        tag: &str,
        recorded: Option<(PackageRecord, i64)>,
        package: &str,
        version: i32,
        target: i32,
        cert: Option<&[u8]>,
    ) -> Outcome {
        let spec = Spec {
            package,
            version,
            target,
            cert,
            natives: (&[], &[]),
            registry: &[],
        };
        session_with(tag, recorded, &spec)
    }

    /// [`session_over`] for `spec`: the installer's output carries `spec`'s native lists, the registry holds `spec`'s libraries.
    fn session_with(tag: &str, recorded: Option<(PackageRecord, i64)>, spec: &Spec) -> Outcome {
        let tmp = std::env::temp_dir().join(format!("atl-install-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let f0 = tmp.join("0.frames");
        write_frames(
            &f0,
            &package_info(
                spec.package,
                spec.version,
                &format!("{DATA_APP}/vmdl0.tmp"),
                spec.target,
                spec.cert,
                &[],
            ),
            spec.natives,
        );
        let f0 = f0.to_string_lossy().into_owned();
        let state = Arc::new(PackageUserStates::default());
        let mut identity = Identity::fresh();
        let libraries: BTreeMap<String, Library> = spec
            .registry
            .iter()
            .map(|n| {
                (
                    (*n).to_owned(),
                    Library {
                        file: (*n).to_owned(),
                        dependencies: Vec::new(),
                        native: true,
                    },
                )
            })
            .collect();
        let table = match recorded {
            Some((record, from)) => {
                stored(&mut identity, &record.name().to_owned(), record.uid, from);
                Arc::new(PackageTable::new(
                    Packages::new(vec![record], libraries).with_user_state_arc(Arc::clone(&state)),
                ))
            }
            None => Arc::new(PackageTable::new(
                Packages::new(vec![], libraries).with_user_state_arc(Arc::clone(&state)),
            )),
        };
        let (control, server) = recording_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Commit { .. } => Response::Committed,
            Request::Abandon { session: 0, .. } => Response::Abandoned,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let freezes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let installer = installer_with(
            &control,
            &table,
            &state,
            Arc::new(CountingStops(Arc::clone(&freezes))),
        );
        let result = installer
            .install_one(
                &mut identity,
                0,
                Origin::Session,
                super::Request::adb(),
                &[],
                &no_stage_work,
            )
            .map(|i| i.reported);
        drop(installer);
        drop(control);
        let requests = server.join().expect("server");
        let _ = std::fs::remove_dir_all(&tmp);
        Outcome {
            result,
            requests,
            freezes: freezes.load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// A session refused at its parse drops its staged session: control `abandon` follows its install, and no `Commit` is sent.
    #[test]
    fn a_refused_session_is_abandoned() {
        let tmp = std::env::temp_dir().join(format!("atl-install-drop-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let f0 = tmp.join("0.frames");
        std::fs::write(&f0, b"").expect("empty output");
        let f0 = f0.to_string_lossy().into_owned();
        let state = Arc::new(PackageUserStates::default());
        let table = empty_table(&state);
        let (control, server) = recording_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Abandon { session: 0, .. } => Response::Abandoned,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let installer = installer_over(&control, &table, &state);
        let mut identity = Identity::fresh();
        let err = installer
            .install_one(
                &mut identity,
                0,
                Origin::Session,
                super::Request::adb(),
                &[],
                &no_stage_work,
            )
            .err()
            .expect("an empty output is refused");
        assert_eq!(err.code, "INSTALL_FAILED_INVALID_APK");
        drop(installer);
        drop(control);
        assert_eq!(server.join().expect("server"), ["Install", "Abandon"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// AOSP's refusal text for a required native library the registry lacks (SharedLibrariesImpl.java:1028-1030, libraryType "native shared").
    const MISSING_NATIVE_TEXT: &str = "Package com.example.app requires unavailable native shared library libmissing.so; failing!";

    /// Above R (targetSdk 31) a required `<uses-native-library>` the registry lacks is refused by AOSP's text, the session dropped, nothing committed (SharedLibrariesImpl.java:102-104).
    #[test]
    fn a_missing_required_native_library_is_refused_above_r() {
        let spec = Spec {
            package: "com.example.app",
            version: 1,
            target: 31,
            cert: None,
            natives: (&["libmissing.so"], &[]),
            registry: &[],
        };
        let out = session_with("native-31", None, &spec);
        assert_eq!(
            out.result,
            Err(Failure {
                code: "INSTALL_FAILED_MISSING_SHARED_LIBRARY",
                message: MISSING_NATIVE_TEXT.into(),
            })
        );
        assert_eq!(out.requests, ["Install", "Abandon"]);
        assert_eq!(out.freezes, 0);
    }

    /// The same declaration at targetSdk 30 installs: the native lists are enforced above R only (`@EnabledAfter(R)`, Build.java:1241).
    #[test]
    fn a_missing_required_native_library_installs_at_30() {
        let spec = Spec {
            package: "com.example.app",
            version: 1,
            target: 30,
            cert: None,
            natives: (&["libmissing.so"], &[]),
            registry: &[],
        };
        let out = session_with("native-30", None, &spec);
        assert!(matches!(out.result, Ok(_)), "{:?}", out.result.err());
        assert_eq!(out.requests, ["Install", "Commit"]);
    }

    /// An optional `<uses-native-library>` the registry lacks is ignored (SharedLibrariesImpl.java:1040-1042: a debug line only).
    #[test]
    fn an_absent_optional_native_library_installs_above_r() {
        let spec = Spec {
            package: "com.example.app",
            version: 1,
            target: 31,
            cert: None,
            natives: (&[], &["libmissing.so"]),
            registry: &[],
        };
        let out = session_with("native-opt", None, &spec);
        assert!(matches!(out.result, Ok(_)), "{:?}", out.result.err());
        assert_eq!(out.requests, ["Install", "Commit"]);
    }

    /// A required `<uses-native-library>` the registry lists (a public native library) installs above R.
    #[test]
    fn a_listed_required_native_library_installs_above_r() {
        let spec = Spec {
            package: "com.example.app",
            version: 1,
            target: 31,
            cert: None,
            natives: (&["libpublic.so"], &[]),
            registry: &["libpublic.so"],
        };
        let out = session_with("native-listed", None, &spec);
        assert!(matches!(out.result, Ok(_)), "{:?}", out.result.err());
        assert_eq!(out.requests, ["Install", "Commit"]);
    }

    /// An update is checked as a fresh install is: a required absent native library of the new version is refused, the installed package and its uid stay (no Commit).
    #[test]
    fn a_missing_required_native_library_is_refused_on_update() {
        let cert = Some(&b"cert-a"[..]);
        let record = installed_record("native-upd", "com.example.app", 1, 31, cert, 0);
        let spec = Spec {
            package: "com.example.app",
            version: 2,
            target: 31,
            cert,
            natives: (&["libmissing.so"], &[]),
            registry: &[],
        };
        let out = session_with("native-upd", Some((record, 1)), &spec);
        assert_eq!(
            out.result,
            Err(Failure {
                code: "INSTALL_FAILED_MISSING_SHARED_LIBRARY",
                message: MISSING_NATIVE_TEXT.into(),
            })
        );
        assert_eq!(out.requests, ["Install", "Abandon"]);
        assert_eq!(out.freezes, 0);
    }

    /// A boot session whose required native library is absent (targetSdk 31) is not installed, and the boot goes on: the other session installs. AOSP's wholesale pass deletes a
    /// non-system package this way and logs it (SharedLibrariesImpl.java:731-740); nothing fails the start.
    #[test]
    fn a_boot_package_with_a_missing_required_native_library_is_not_installed() {
        let tmp =
            std::env::temp_dir().join(format!("atl-install-boot-native-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let (f0, f1) = (tmp.join("0.frames"), tmp.join("1.frames"));
        write_frames(
            &f0,
            &package_info(
                "com.example.one",
                1,
                &format!("{DATA_APP}/vmdl0.tmp"),
                31,
                None,
                &[],
            ),
            (&["libmissing.so"], &[]),
        );
        frames_file(&f1, "com.example.two", 1, &format!("{DATA_APP}/vmdl1.tmp"));
        let (f0, f1) = (
            f0.to_string_lossy().into_owned(),
            f1.to_string_lossy().into_owned(),
        );
        let state = Arc::new(PackageUserStates::default());
        let table = empty_table(&state);
        let (control, server) = recording_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Install { session: 1 } => Response::Staged { frames: f1.clone() },
            Request::Commit { .. } => Response::Committed,
            Request::Abandon { session: 0, .. } => Response::Abandoned,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let installer = installer_over(&control, &table, &state);
        let reports = installer.boot(&[0, 1]).expect("the boot goes on").reports;
        drop(installer);
        drop(control);
        let requests = server.join().expect("server");
        assert_eq!(
            reports
                .iter()
                .map(|r| r.package.as_str())
                .collect::<Vec<_>>(),
            ["com.example.two"]
        );
        assert_eq!(
            table
                .snapshot()
                .all()
                .iter()
                .map(|r| r.name())
                .collect::<Vec<_>>(),
            ["com.example.two"]
        );
        assert_eq!(
            requests,
            ["Install", "Abandon", "Install", "Commit", "DexoptQueue"]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A system package with a required native library absent (targetSdk 31) is scanned and stays installed: AOSP's wholesale pass deletes only a non-system package
    /// (SharedLibrariesImpl.java:731) and logs the failure (:740).
    #[test]
    fn a_system_package_with_a_missing_required_native_library_stays_installed() {
        let root = partition("native", "Native");
        let frames = root.join("frames");
        write_frames(
            &frames,
            &package_info("Native", 1, &format!("{DATA_APP}/vmdl0.tmp"), 31, None, &[]),
            (&["libmissing.so"], &[]),
        );
        let records = scan_with_installer(&root, "exit 0", &frames.to_string_lossy())
            .expect("the scan goes on");
        assert_eq!(
            records.iter().map(|r| r.name()).collect::<Vec<_>>(),
            ["Native"]
        );
        assert_eq!(
            records[0].native_libraries,
            [UsesLibrary {
                name: "libmissing.so".into(),
                required: true,
            }]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An update of an installed system package is checked by signer like any update (SP4-2): an unsigned pair does not match, so refused as UPDATE_INCOMPATIBLE; the session dropped,
    /// nothing committed, no freeze.
    #[test]
    fn a_system_package_update_with_another_signer_is_refused() {
        let record = installed_record(
            "sys",
            "com.example.app",
            2,
            35,
            None,
            crate::packages::FLAG_SYSTEM,
        );
        let out = session_over("sys", Some((record, 2)), "com.example.app", 3, 35, None);
        assert_eq!(
            out.result,
            Err(Failure {
                code: "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
                message: "Existing package com.example.app signatures do not match newer version; ignoring!".into(),
            })
        );
        assert_eq!(out.requests, ["Install", "Abandon"]);
        assert_eq!(out.freezes, 0);
    }

    /// A lower version than the installed one is refused as a downgrade (its text as checkDowngrade's); the session is dropped and nothing committed, no freeze.
    #[test]
    fn a_lower_version_of_an_installed_package_is_refused() {
        let record = installed_record("down", "com.example.app", 2, 35, None, 0);
        let out = session_over("down", Some((record, 2)), "com.example.app", 1, 35, None);
        assert_eq!(
            out.result,
            Err(Failure {
                code: "INSTALL_FAILED_VERSION_DOWNGRADE",
                message: "Update version code 1 is older than current 2".into(),
            })
        );
        assert_eq!(out.requests, ["Install", "Abandon"]);
        assert_eq!(out.freezes, 0);
    }

    /// An install at the installed version is an update: it keeps the installed uid (the pool's next id is not taken) and reports Updated from that version; the commit goes
    /// with that uid, and the package is frozen once.
    #[test]
    fn an_update_keeps_the_uid_and_reports_an_update() {
        let cert = Some(&b"cert-a"[..]);
        let record = installed_record("same", "com.example.app", 2, 35, cert, 0);
        let out = session_over("same", Some((record, 2)), "com.example.app", 2, 35, cert);
        assert_eq!(
            out.result,
            Ok(Reported {
                package: "com.example.app".into(),
                uid: 10_001,
                version: 2,
                change: Change::Updated { from: 2 },
            })
        );
        assert_eq!(out.requests, ["Install", "Commit"]);
        assert_eq!(out.freezes, 1);
    }

    /// An update may not drop the target SDK below runtime permissions: INSTALL_FAILED_PERMISSION_MODEL_DOWNGRADE, AOSP's text, nothing committed.
    #[test]
    fn a_target_sdk_that_drops_runtime_permissions_is_refused() {
        let record = installed_record("model", "com.example.app", 2, 30, None, 0);
        let out = session_over("model", Some((record, 2)), "com.example.app", 3, 22, None);
        assert_eq!(
            out.result,
            Err(Failure {
                code: "INSTALL_FAILED_PERMISSION_MODEL_DOWNGRADE",
                message: "Package com.example.app new target SDK 22 doesn't support runtime permissions but the old target SDK 30 does.".into(),
            })
        );
        assert_eq!(out.requests, ["Install", "Abandon"]);
    }

    /// An update carries the installed package's signers, equal as sets. Another signer, or none on either side, is refused (INSTALL_FAILED_UPDATE_INCOMPATIBLE).
    #[test]
    fn an_update_with_other_or_no_signers_is_refused() {
        let text =
            "Existing package com.example.app signatures do not match newer version; ignoring!";
        let (a, b) = (Some(&b"cert-a"[..]), Some(&b"cert-b"[..]));
        for (installed, new) in [(a, b), (a, None), (None, a)] {
            let record = installed_record("sign", "com.example.app", 2, 35, installed, 0);
            let out = session_over("sign", Some((record, 2)), "com.example.app", 3, 35, new);
            assert_eq!(
                out.result,
                Err(Failure {
                    code: "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
                    message: text.into(),
                }),
                "installed {installed:?}, update {new:?}"
            );
            assert_eq!(out.requests, ["Install", "Abandon"]);
        }
    }

    /// `r` signed by the last of `certs`, the others its past certificates with their flags.
    fn rotated(mut r: PackageRecord, certs: &[(&[u8], i32)]) -> PackageRecord {
        use atl_parcelables::codecs::android::content::pm::PackageInfo::{
            Signature, SigningDetails,
        };
        let sig = |c: &[u8]| {
            Some(Signature {
                bytes: Some(c.to_vec()),
            })
        };
        r.info.signing_info = Some(SigningDetails::Known {
            signatures: Some(certs.last().map(|(c, _)| sig(c)).into_iter().collect()),
            scheme_version: 3,
            public_keys: None,
            past_signing_certificates: Some(certs.iter().map(|(c, _)| sig(c)).collect()),
        });
        r.past_capabilities = certs.iter().map(|(_, f)| *f).collect();
        r
    }

    /// The installed code rotated a -> b and allows ROLLBACK (8) to a: an update signed by a alone passes, without that flag it is refused.
    #[test]
    fn an_update_by_a_past_key_needs_the_rollback_capability() {
        for (flags, passes) in [(8, true), (1 | 2 | 4 | 16, false)] {
            let record = installed_record("roll", "com.example.app", 2, 35, None, 0);
            let record = rotated(record, &[(b"cert-a", flags), (b"cert-b", 0)]);
            let new = Some(&b"cert-a"[..]);
            let out = session_over("roll", Some((record, 2)), "com.example.app", 3, 35, new);
            assert_eq!(out.result.is_ok(), passes, "flags {flags}");
        }
    }

    /// The hidden system copy is by a, the installed update rotated a -> b: an update by b alone (no lineage) matches the update, not the copy, and is refused; one with the lineage passes both.
    #[test]
    fn an_update_must_match_the_hidden_system_copy_too() {
        let record = |cert| installed_record("hidden", "com.example.app", 2, 35, cert, 0);
        let copy = record(Some(&b"cert-a"[..]));
        let b = record(Some(&b"cert-b"[..]));
        // 1 = INSTALLED_DATA
        let a_b = rotated(record(None), &[(b"cert-a", 1), (b"cert-b", 0)]);
        assert!(signers_allow_update(&b.lineage(), &a_b, None));
        assert!(!signers_allow_update(&b.lineage(), &a_b, Some(&copy)));
        assert!(signers_allow_update(&a_b.lineage(), &a_b, Some(&copy)));
    }

    /// A stored row keeps the lineage: a system copy by the old key is the update rule's match through the row's flags only.
    #[test]
    fn a_stored_row_compares_by_lineage() {
        let entry =
            |r: &PackageRecord| Identity::entry(r, &format!("{DATA_APP}/com.example.app"), 2);
        let record = |cert| installed_record("row", "com.example.app", 2, 35, cert, 0);
        let copy = entry(&record(Some(&b"cert-a"[..])));
        for (flags, matches) in [(8, true), (1, false)] {
            let data = entry(&rotated(
                record(None),
                &[(b"cert-a", flags), (b"cert-b", 0)],
            ));
            assert_eq!(data.past_signers.len(), 2);
            assert_eq!(copy.lineage().may_replace(&data.lineage()), matches);
        }
    }

    /// A table holding no package, over `state` as its user state (system_services shares it the same way).
    fn empty_table(state: &Arc<PackageUserStates>) -> Arc<PackageTable> {
        Arc::new(PackageTable::new(
            Packages::new(vec![], BTreeMap::new()).with_user_state_arc(Arc::clone(state)),
        ))
    }

    /// A store's session install, its own update, another store's update, then a file install: each commit's source is on the published record and in the saved row; setInstallerPackageName changes both.
    #[test]
    fn a_commit_records_and_saves_its_install_source() {
        let tmp = std::env::temp_dir().join(format!("atl-install-source-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let f0 = tmp.join("0.frames");
        frames_file_with(
            &f0,
            "com.app",
            1,
            &format!("{DATA_APP}/vmdl0.tmp"),
            30,
            Some(b"a"),
            &[],
        );
        let f0 = f0.to_string_lossy().into_owned();
        let state = Arc::new(PackageUserStates::default());
        let store = |name: &str, cert: &[u8]| {
            let mut r = installed_record(name, name, 1, 30, Some(cert), 0);
            r.uid = 10_050;
            r
        };
        let table = Arc::new(PackageTable::new(
            Packages::new(
                vec![store("com.s1", b"1"), store("com.s2", b"2")],
                BTreeMap::new(),
            )
            .with_user_state_arc(Arc::clone(&state)),
        ));
        let (control, server) = fake_atld(move |r| match r {
            Request::Install { .. } => Response::Staged { frames: f0.clone() },
            Request::Commit { .. } => Response::Committed,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let file = tmp.join(crate::package_settings::FILE);
        let mut identity = Identity::fresh();
        identity.file = Some(file.clone());
        let installer = Installer::new(
            Arc::clone(&control),
            test_config(),
            identity,
            Arc::clone(&table),
            Arc::new(Permissions::new(&table.snapshot())),
            Arc::clone(&state),
            Arc::new(NoStops),
        );
        let saved = || {
            let source = PackageSettings::load(&file, &["com.app".to_owned()]).packages["com.app"]
                .install_source
                .clone();
            let packages = table.snapshot();
            assert_eq!(
                packages.by_name("com.app").expect("app").install_source,
                source
            );
            source
        };
        let by = |name: &str| super::Request {
            inherit: None,
            source: InstallSource {
                initiating: Some(name.to_owned()),
                installer: Some(name.to_owned()),
                update_owner: Some(name.to_owned()),
                package_source: 2,
                ..InstallSource::default()
            },
            requests_ownership: true,
        };
        let install = |request| {
            installer
                .session(0, request, &no_stage_work)
                .map(|_| ())
                .expect("installed");
            saved()
        };
        let cert = |s: &InstallSource| {
            s.initiating_signing
                .as_ref()
                .and_then(|s| s.certificates.clone())
        };
        // the stores' one-byte certificates b"1", b"2" in hex
        let first = install(by("com.s1"));
        assert_eq!(first.installer.as_deref(), Some("com.s1"));
        assert_eq!(first.update_owner.as_deref(), Some("com.s1"));
        assert_eq!(cert(&first), Some(vec!["31".to_owned()]));
        assert_eq!(install(by("com.s1")), first);
        let other = install(by("com.s2"));
        assert_eq!(other.installer.as_deref(), Some("com.s2"));
        assert_eq!(other.initiating.as_deref(), Some("com.s2"));
        assert_eq!(other.update_owner, None);
        assert_eq!(cert(&other), Some(vec!["32".to_owned()]));
        assert_eq!(install(super::Request::adb()), InstallSource::adb());
        installer
            .set_installer("com.app", Some("com.s1"), |_| Ok::<_, ()>(false))
            .expect("ignored");
        assert_eq!(saved(), InstallSource::adb());
        installer
            .set_installer("com.app", Some("com.s1"), |_| Ok::<_, ()>(true))
            .expect("set");
        assert_eq!(
            saved(),
            InstallSource {
                installer: Some("com.s1".to_owned()),
                ..InstallSource::adb()
            }
        );
        drop(installer);
        drop(control);
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Boot's two sessions: nothing is published between them (the table, read at the second session's install request, holds none) and one publish follows both; ids in session order.
    #[test]
    fn boot_publishes_once_after_every_session() {
        let tmp = std::env::temp_dir().join(format!("atl-install-once-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let (f0, f1) = (tmp.join("0.frames"), tmp.join("1.frames"));
        frames_file(&f0, "com.example.one", 1, &format!("{DATA_APP}/vmdl0.tmp"));
        frames_file(&f1, "com.example.two", 1, &format!("{DATA_APP}/vmdl1.tmp"));
        let (f0, f1) = (
            f0.to_string_lossy().into_owned(),
            f1.to_string_lossy().into_owned(),
        );
        let state = Arc::new(PackageUserStates::default());
        let table = empty_table(&state);
        let seen = Arc::new(Mutex::new(None::<usize>));
        let (table_seen, seen_at) = (Arc::clone(&table), Arc::clone(&seen));
        let (control, server) = fake_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Install { session: 1 } => {
                *seen_at.lock().expect("seen") = Some(table_seen.snapshot().all().len());
                Response::Staged { frames: f1.clone() }
            }
            Request::Commit { .. } => Response::Committed,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let before = table.snapshot();
        let installer = installer_over(&control, &table, &state);
        let reports = installer.boot(&[0, 1]).expect("boot").reports;
        drop(installer);
        drop(control);
        server.join().expect("server");
        assert_eq!(before.all().len(), 0, "a snapshot keeps the list it saw");
        assert_eq!(*seen.lock().expect("seen"), Some(0));
        assert_eq!(table.snapshot().all().len(), 2);
        assert_eq!(
            reports.iter().map(|r| r.uid).collect::<Vec<_>>(),
            [10_001, 10_002]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A commit the control refuses fails the boot and publishes nothing; the uid taken for it is free again (`register` takes it back).
    #[test]
    fn a_failed_commit_releases_its_id_and_publishes_nothing() {
        let tmp = std::env::temp_dir().join(format!("atl-install-commit-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let f0 = tmp.join("0.frames");
        frames_file(&f0, "com.example.one", 1, &format!("{DATA_APP}/vmdl0.tmp"));
        let f0 = f0.to_string_lossy().into_owned();
        let state = Arc::new(PackageUserStates::default());
        let table = empty_table(&state);
        let (control, server) = fake_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Commit { .. } => Response::Error {
                message: "commit refused".into(),
            },
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let installer = installer_over(&control, &table, &state);
        let err = installer
            .boot(&[0])
            .expect_err("a failed commit fails the start");
        assert!(format!("{err:#}").contains("commit refused"), "{err:#}");
        assert_eq!(table.snapshot().all().len(), 0);
        assert!(
            installer.identity.lock().expect("ids").ids.register(10_001),
            "the failed commit's uid is free again"
        );
        drop(installer);
        drop(control);
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A session refused at its parse (an empty installer output) takes no uid: the next session of the pool gets 10001.
    #[test]
    fn a_refused_first_session_takes_no_id() {
        let tmp = std::env::temp_dir().join(format!("atl-install-refused-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("tmp");
        let (f0, f1) = (tmp.join("0.frames"), tmp.join("1.frames"));
        std::fs::write(&f0, b"").expect("empty output");
        frames_file(&f1, "com.example.two", 1, &format!("{DATA_APP}/vmdl1.tmp"));
        let (f0, f1) = (
            f0.to_string_lossy().into_owned(),
            f1.to_string_lossy().into_owned(),
        );
        let state = Arc::new(PackageUserStates::default());
        let table = empty_table(&state);
        let (control, server) = fake_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Install { session: 1 } => Response::Staged { frames: f1.clone() },
            Request::Commit { .. } => Response::Committed,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let installer = installer_over(&control, &table, &state);
        let mut identity = Identity::fresh();
        assert!(
            installer
                .install_one(
                    &mut identity,
                    0,
                    Origin::Session,
                    super::Request::adb(),
                    &[],
                    &no_stage_work
                )
                .is_err()
        );
        let second = installer
            .install_one(
                &mut identity,
                1,
                Origin::Session,
                super::Request::adb(),
                &[],
                &no_stage_work,
            )
            .expect("the second session installs");
        assert_eq!(second.reported.uid, 10_001);
        drop(installer);
        drop(control);
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A running install's publish prunes the component overrides its new version no longer has (PackageSetting.restoreComponentSettings, IPH :590-596) and saves the state: a reload
    /// holds the kept override only.
    #[test]
    fn components_gone_from_the_new_version_lose_their_override() {
        use crate::package_state::{
            COMPONENT_ENABLED_STATE_DEFAULT, COMPONENT_ENABLED_STATE_DISABLED,
        };
        let tmp = std::env::temp_dir().join(format!("atl-install-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("tmp");
        let (v1, v2) = (tmp.join("v1.frames"), tmp.join("0.frames"));
        let dir = format!("{DATA_APP}/com.example.app");
        let cert = Some(&b"cert-a"[..]);
        frames_file_with(
            &v1,
            "com.example.app",
            1,
            &dir,
            35,
            cert,
            &[".Main", ".Gone"],
        );
        frames_file_with(
            &v2,
            "com.example.app",
            2,
            &format!("{DATA_APP}/vmdl0.tmp"),
            35,
            cert,
            &[".Main"],
        );
        let record = Parsed::read(&v1.to_string_lossy())
            .expect("v1 frames")
            .record(10_001, &dir, false, (0, 0), &test_config());
        let state = Arc::new(PackageUserStates::load(&tmp));
        let table = table_with(&state, record);
        state.set_component("com.example.app", ".Main", COMPONENT_ENABLED_STATE_DISABLED);
        state.set_component("com.example.app", ".Gone", COMPONENT_ENABLED_STATE_DISABLED);
        let v2 = v2.to_string_lossy().into_owned();
        let (control, server) = recording_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: v2.clone() },
            Request::Commit { .. } => Response::Committed,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let installer = installer_over(&control, &table, &state);
        let mut identity = Identity::fresh();
        stored(&mut identity, "com.example.app", 10_001, 1);
        let accepted = installer
            .install_one(
                &mut identity,
                0,
                Origin::Session,
                super::Request::adb(),
                &[],
                &no_stage_work,
            )
            .expect("the update is accepted");
        let reports = installer.publish(&mut identity, vec![accepted]).reports;
        drop(installer);
        drop(control);
        server.join().expect("server");
        assert_eq!(reports.len(), 1);
        assert_eq!(
            state.component("com.example.app", ".Gone"),
            COMPONENT_ENABLED_STATE_DEFAULT
        );
        assert_eq!(
            state.component("com.example.app", ".Main"),
            COMPONENT_ENABLED_STATE_DISABLED
        );
        let saved = PackageUserStates::load(&tmp);
        assert_eq!(
            saved.component("com.example.app", ".Main"),
            COMPONENT_ENABLED_STATE_DISABLED,
            "the publish saved the state"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A save the disk refuses is logged; the publish still answers and the install stands (D7: nothing after Commit's reply fails the install). A guard before the save: it passes
    /// with or without the save, and a `save().expect` breaks it.
    #[test]
    fn a_failed_save_does_not_fail_the_install() {
        let tmp = std::env::temp_dir().join(format!("atl-install-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("tmp");
        std::fs::write(tmp.join("blocker"), b"").expect("a file in the way");
        let state = Arc::new(PackageUserStates::load(&tmp.join("blocker").join("state")));
        let table = empty_table(&state);
        let f0 = tmp.join("0.frames");
        frames_file(&f0, "com.example.one", 1, &format!("{DATA_APP}/vmdl0.tmp"));
        let f0 = f0.to_string_lossy().into_owned();
        let (control, server) = recording_atld(move |r| match r {
            Request::Install { session: 0 } => Response::Staged { frames: f0.clone() },
            Request::Commit { .. } => Response::Committed,
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        });
        let installer = installer_over(&control, &table, &state);
        let mut identity = Identity::fresh();
        let accepted = installer
            .install_one(
                &mut identity,
                0,
                Origin::Session,
                super::Request::adb(),
                &[],
                &no_stage_work,
            )
            .expect("the install is accepted");
        let reports = installer.publish(&mut identity, vec![accepted]).reports;
        drop(installer);
        drop(control);
        server.join().expect("server");
        assert_eq!(reports.len(), 1);
        assert_eq!(table.snapshot().all().len(), 1, "the install stands");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A partition root with one preinstalled package dir `product/app/<name>` (its base APK empty: the installer is the child under test, not this file).
    fn partition(tag: &str, name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("atl-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("product/app").join(name);
        std::fs::create_dir_all(&dir).expect("package dir");
        std::fs::write(dir.join(format!("{name}.apk")), b"").expect("base apk");
        root
    }

    /// `scan` of `root` against a fake atld whose installer is a real child running `script` under sh: the child's end goes through InstallerEnd::of and its answer
    /// (scan_reply) over the real control protocol. A parsed end answers the frames file `frames`.
    fn scan_with_installer(root: &Path, script: &str, frames: &str) -> Result<Vec<PackageRecord>> {
        use atl_broker::control::{self, Request, Response};
        use atl_broker::installer_end::InstallerEnd;
        use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let (script, frames) = (script.to_owned(), frames.to_owned());
        let server = std::thread::spawn(move || {
            let answer = move |r: Request| match r {
                Request::ScanMany { dirs } => control::scanned(
                    dirs.iter()
                        .map(|dir| {
                            let out = std::process::Command::new("/bin/sh")
                                .args(["-c", &script])
                                .output()
                                .expect("sh");
                            let stderr = String::from_utf8_lossy(&out.stderr);
                            InstallerEnd::of(&out.status, &stderr, Path::new("atl-installer"))
                                .scan_end(dir, &frames)
                        })
                        .collect(),
                ),
                Request::ScanCommit { .. } => Response::Committed,
                other => Response::Error {
                    message: format!("unexpected {other:?}"),
                },
            };
            control::serve_lanes(
                theirs,
                answer.clone(),
                answer.clone(),
                answer,
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let control = ControlSocket::new(ours);
        let config = Config {
            icon_dir: None,
            abis: vec![SupportedAbi {
                abi: "x86_64".into(),
                isa: "x86_64".into(),
            }],
        };
        let result = scan(
            &control,
            Some(root),
            &[],
            &mut Identity::fresh(),
            &config,
            &BTreeMap::new(),
        );
        drop(control);
        server.join().expect("server");
        result
    }

    #[test]
    fn a_killed_installer_fails_the_scan_and_names_the_package() {
        let root = partition("killed", "Killed");
        // a real SIGSYS end: the signal a seccomp kill leaves
        let err = match scan_with_installer(&root, "kill -s SYS $$", "") {
            Err(e) => e,
            Ok(_) => panic!("a killed installer is not a skipped package"),
        };
        let text = format!("{err:#}");
        assert!(text.contains("Killed"), "the package is named: {text}");
        assert!(text.contains("atl-installer exited"), "{text}");
        assert!(
            text.contains("type=1326"),
            "a SIGSYS end points at its audit record: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_parse_verdict_still_skips_the_package() {
        let root = partition("refused", "Refused");
        let records = scan_with_installer(
            &root,
            "echo 'atl-installer: parse error -2: not an APK' >&2; exit 1",
            "",
        )
        .expect("a parse failure is skipped and the start goes on");
        assert!(records.is_empty(), "the refused package is not registered");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn output_that_does_not_decode_fails_the_scan() {
        let root = partition("garbage", "Garbage");
        let frames = root.join("frames");
        std::fs::write(&frames, b"not an installer's frames").expect("frames");
        let err = match scan_with_installer(&root, "exit 0", &frames.to_string_lossy()) {
            Err(e) => e,
            Ok(_) => panic!("an undecodable exit-0 output is not a skipped package"),
        };
        let text = format!("{err:#}");
        assert!(text.contains("Garbage"), "the package is named: {text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn long_version_is_major_then_unsigned_minor() {
        let info = PackageInfo {
            version_code: -1,
            version_code_major: 1,
            ..PackageInfo::default()
        };
        assert_eq!(long_version(&info), (1_i64 << 32) | 0xffff_ffff);
        let plain = PackageInfo {
            version_code: 2,
            ..PackageInfo::default()
        };
        assert_eq!(long_version(&plain), 2);
    }

    /// A parse of a dir staged as the pm shell names files (source names) whose split name differs from every file name: the renames follow the parse.
    #[test]
    fn names_come_from_the_parsed_split_names() {
        let staged = |f: &str| Some(format!("{DATA_APP}/vmdl0.tmp/{f}"));
        let app = ApplicationInfo {
            source_dir: staged("0d04.apk"),
            split_names: Some(vec![
                Some("config.arm64_v8a".into()),
                Some("UnityDataAssetPack".into()),
            ]),
            split_source_dirs: Some(vec![staged("1556.apk"), staged("2319.apk")]),
            ..Default::default()
        };
        let got = staged_names(&app).expect("names");
        let want = [
            ("0d04.apk", "base.apk"),
            ("1556.apk", "split_config.arm64_v8a.apk"),
            ("2319.apk", "split_UnityDataAssetPack.apk"),
        ];
        assert_eq!(got.len(), want.len());
        for (g, (staged, name)) in got.iter().zip(want) {
            assert_eq!((g.staged.as_str(), g.name.as_str()), (staged, name));
        }
    }

    /// Break: a split path list shorter than the names (a parse the services cannot pair) is refused, not half-renamed.
    #[test]
    fn unpaired_split_paths_are_refused() {
        let app = ApplicationInfo {
            source_dir: Some(format!("{DATA_APP}/vmdl0.tmp/a.apk")),
            split_names: Some(vec![Some("x".into())]),
            split_source_dirs: None,
            ..Default::default()
        };
        assert!(staged_names(&app).is_err());
    }
}
