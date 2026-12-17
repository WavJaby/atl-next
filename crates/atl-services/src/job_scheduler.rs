// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `jobscheduler` service (Context.JOB_SCHEDULER_SERVICE): IJobScheduler-lite after JobSchedulerService (apex/jobscheduler/service/.../job/JobSchedulerService.java).
//! Without it SystemServiceRegistry answers null (JobSchedulerFrameworkInitializer registers a static service over `jobscheduler`), and androidx JobIntentService.enqueueWork NPEs on `JobScheduler.enqueue`.
//! Jobs and their work items are kept per (uid, namespace, jobId), as JobStore keys them; schedule / enqueue / cancel / the pending-job queries follow JobSchedulerService.
//! Running follows JobServiceContext: the activity service binds the app's JobService as the system (BIND_AUTO_CREATE), onServiceConnected sends IJobService.startJob(JobParameters) carrying this run's
//! IJobCallback; acknowledgeStartMessage(false), jobFinished, or dequeueWork finding no work left ends the run (unbind). dequeueWork / completeWork move work items as JobStatus does.
//! A job runs once its time window is open (`job_timing`: minimum latency, override deadline, periodic window, back-off after a reschedule; one timer thread) and its constraints hold.
//! Network (the default network's capabilities satisfy the job's NetworkRequest: ConnectivityController.isSatisfied) and charging (stable: charging and not battery-low, BatteryController) are
//! judged from inputs the connectivity and battery services push ([`Scheduler`]). A passed override deadline overrides them (JobStatus.isReady). A run that loses one is stopped with
//! STOP_REASON_CONSTRAINT_*; it runs again when the constraint holds, unless the app's onStopJob answer drops it. Every other constraint
//! (battery not low, idle, storage not low, content triggers), and network or charging while its input is undeclared, is counted `constraint ignored (runs at once): <name>`.
//! A running job that is cancelled or replaced gets stopJob and ends at acknowledgeStopMessage; the replacement runs after it, holding the old job's executing and pending work.
//! Persisted jobs (`is_persisted`, which needs RECEIVE_BOOT_COMPLETED: JobSchedulerService.java:4834-4836) are kept in `jobs.json` in the services state dir ([`StoredJobs`], written when they change).
//! A restart restores each one only to its owner (package name, app id, signer digests), while the service still requires BIND_JOB_SERVICE and the owner still holds RECEIVE_BOOT_COMPLETED;
//! a refused one is dropped and counted. A restored job keeps its time window (stored as wall-clock times, as JobStore does), not its failure counts.
//! Not modelled: quotas and the concurrency limit, the per-app 150-job limit (JobSchedulerService MAX_JOBS_PER_APP), user-initiated jobs, timeouts, the network-permission checks.
//! Counted UNKNOWN (the stub default): getAllPendingJobs (its java.util.Map reply has no codec; JobScheduler.getAllPendingJobs uses getAllPendingJobsInNamespace), scheduleAsPackage, getPendingJobReason(s), getPendingJobReasonsHistory, canRunUserInitiatedJobs, hasRunUserInitiatedJobsPermission, getStartedJobs, getAllJobSnapshots,
//! and the @EnforcePermission observer methods after their permission check.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use atl_aidl::aidl::android::app::IServiceConnection::{BnServiceConnection, IServiceConnection};
use atl_aidl::aidl::android::app::job::IJobCallback::{BnJobCallback, IJobCallback};
use atl_aidl::aidl::android::app::job::IJobScheduler::{
    BnJobScheduler, EnforcePermission, IJobScheduler,
};
use atl_aidl::aidl::android::app::job::IJobService::IJobService;
use atl_parcelables::android::app::job::{JobInfo, JobParameters, JobWorkItem};
use atl_parcelables::android::content::pm::ParceledListSlice;
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::android::net::NetworkCapabilities;
use atl_parcelables::codecs::android::net::NetworkCapabilities::{
    NET_CAPABILITY_NOT_SUSPENDED, bits,
};
use atl_parcelables::parts::Part;
use atl_platform_host::{AlarmTimers, PlatformAlarmTimers};
use binder::binder_impl::Parcel;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, Strong, ThreadState};
use serde::{Deserialize, Serialize};

use crate::activity::ActivityManager;
use crate::activity::log;
use crate::battery::StableCharging;
use crate::connectivity::NetworkListener;
use crate::job_timing::Timing;
use crate::package::signer_digests;
use crate::packages::{PackageTable, Packages, Permissions};
use crate::service_records::BIND_AUTO_CREATE;
use crate::state_file;

/// The interface name counters use.
const INTERFACE: &str = "IJobScheduler";
/// JobScheduler.RESULT_SUCCESS.
pub const RESULT_SUCCESS: i32 = 1;
/// JobService.PERMISSION_BIND: the permission a job's service must require (enforceValidJobRequest).
const PERMISSION_BIND: &str = "android.permission.BIND_JOB_SERVICE";

/// One scheduled job (JobStatus, reduced): its owner, namespace, JobInfo and pending work (JobStatus.pendingWork).
#[derive(Debug, Clone)]
pub struct Job {
    pub uid: u32,
    pub namespace: Option<String>,
    pub info: JobInfo,
    pub work: Vec<JobWorkItem>,
    /// When it may run.
    pub timing: Timing,
    /// This instance of the key: a replacement gets a new one, so the run of the old job does not end the new one (AOSP's JobStatus identity).
    pub serial: u64,
    /// Whom the job belongs to, as validated when it was scheduled; the store restores it only to that identity.
    pub owner: Owner,
}

/// The job table (JobStore, in memory). Logic only, so it is unit-tested without binder.
#[derive(Debug, Default)]
pub struct JobTable {
    jobs: Vec<Job>,
    /// JobStatus.nextPendingWorkId; one counter for the table is enough: ids only need to be unique per job
    next_work_id: i32,
    next_serial: u64,
}

impl JobTable {
    fn position(&self, uid: u32, namespace: Option<&str>, job_id: i32) -> Option<usize> {
        self.jobs.iter().position(|j| {
            j.uid == uid && j.namespace.as_deref() == namespace && j.info.job_id == job_id
        })
    }

    /// scheduleAsPackage (:1718-1920): with work, a job whose JobInfo equals `info` takes the item (enqueueWorkLocked) and stays; otherwise `info` replaces the old job, with or without work, and
    /// inherits its pending work (JobStatus.stopTrackingJobLocked(incomingJob)), then takes `work`. Returns the replaced instance's serial: its run's executing items follow ([`JobTable::inherit`]).
    /// `same` is JobInfo.equals (here: equal wire bytes; a JobInfo that cannot be compared counts as different, so it replaces).
    pub fn schedule(
        &mut self,
        owner: Owner,
        namespace: Option<&str>,
        info: JobInfo,
        work: Option<JobWorkItem>,
        now: i64,
        same: impl Fn(&JobInfo, &JobInfo) -> bool,
    ) -> Option<u64> {
        let uid = owner.app_id;
        let at = self.position(uid, namespace, info.job_id);
        let work = work.map(|mut w| {
            self.next_work_id = self.next_work_id.wrapping_add(1);
            w.work_id = self.next_work_id;
            w.delivery_count = 0;
            w
        });
        if let (Some(i), Some(w)) = (at, &work)
            && same(&self.jobs[i].info, &info)
        {
            self.jobs[i].work.push(w.clone());
            return None;
        }
        let (replaced, mut pending) = match at.map(|i| self.jobs.remove(i)) {
            Some(old) => (Some(old.serial), old.work),
            None => (None, Vec::new()),
        };
        pending.extend(work);
        self.next_serial += 1;
        self.jobs.push(Job {
            uid,
            namespace: namespace.map(str::to_owned),
            timing: Timing::scheduled(&info, now),
            serial: self.next_serial,
            info,
            work: pending,
            owner,
        });
        replaced
    }

    /// The executing items of a replaced job go to the front of its replacement's pending work, where they came from; their delivery counts stay.
    pub fn inherit(
        &mut self,
        uid: u32,
        namespace: Option<&str>,
        job_id: i32,
        executing: Vec<JobWorkItem>,
    ) {
        if let Some(job) = self.get_mut(uid, namespace, job_id) {
            job.work.splice(0..0, executing);
        }
    }

    /// The next time after `now` at which some job's window opens or deadline passes: what the timer waits for.
    pub fn next_wake(&self, now: i64) -> Option<i64> {
        self.jobs
            .iter()
            .filter_map(|j| j.timing.next_wake(&j.info, now))
            .min()
    }

    /// cancelJob (:5246): the caller's job of that namespace and id, if any.
    pub fn cancel(&mut self, uid: u32, namespace: Option<&str>, job_id: i32) -> bool {
        self.position(uid, namespace, job_id)
            .map(|i| self.jobs.remove(i))
            .is_some()
    }

    /// cancelJobsForUid (cancelAll) or, with `Some(ns)`, only that namespace (cancelAllInNamespace; a null namespace there is the default one).
    pub fn cancel_all(&mut self, uid: u32, namespace: Option<Option<&str>>) {
        self.jobs
            .retain(|j| j.uid != uid || namespace.is_some_and(|ns| j.namespace.as_deref() != ns));
    }

    /// The caller's pending jobs.
    pub fn of(&self, uid: u32) -> impl Iterator<Item = &Job> {
        self.jobs.iter().filter(move |j| j.uid == uid)
    }

    /// Every job, any owner (the readiness pass).
    pub fn all(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter()
    }

    pub fn get(&self, uid: u32, namespace: Option<&str>, job_id: i32) -> Option<&Job> {
        self.position(uid, namespace, job_id).map(|i| &self.jobs[i])
    }

    fn get_mut(&mut self, uid: u32, namespace: Option<&str>, job_id: i32) -> Option<&mut Job> {
        self.position(uid, namespace, job_id)
            .map(|i| &mut self.jobs[i])
    }

    /// JobStatus.dequeueWorkLocked: the first pending item moves to the run's executing list with its delivery count bumped.
    pub fn dequeue(
        &mut self,
        uid: u32,
        namespace: Option<&str>,
        job_id: i32,
    ) -> Option<JobWorkItem> {
        let job = self.get_mut(uid, namespace, job_id)?;
        if job.work.is_empty() {
            return None;
        }
        let mut w = job.work.remove(0);
        w.delivery_count += 1;
        Some(w)
    }

    /// The end of a run of the job instance `serial` (JobSchedulerService.onJobCompletedLocked, reduced): items still executing go back to the front of the pending work; a rescheduled job
    /// backs off (getRescheduleJobForFailureLocked), a periodic one moves to its next window (getRescheduleJobForPeriodic), one holding work runs again, else it is done and leaves the table.
    /// `by_system`: the system ended the run (a stop, a dead service), which backs off more slowly than the app's own reschedule.
    pub fn finished(
        &mut self,
        key: (u32, Option<&str>, i32),
        serial: u64,
        executing: Vec<JobWorkItem>,
        reschedule: bool,
        by_system: bool,
        now: i64,
    ) -> Finished {
        let Some(i) = self
            .position(key.0, key.1, key.2)
            .filter(|&i| self.jobs[i].serial == serial)
        else {
            return Finished::Gone;
        };
        let job = &mut self.jobs[i];
        job.work.splice(0..0, executing);
        if reschedule {
            job.timing = job.timing.failed(&job.info, by_system, now);
            Finished::KeptRescheduled
        } else if job.info.is_periodic {
            job.timing = job.timing.next_period(&job.info, now);
            Finished::KeptPeriodic
        } else if !job.work.is_empty() {
            Finished::RunAgain
        } else {
            self.jobs.remove(i);
            Finished::Done
        }
    }
}

/// A job's owner: the package its service belongs to, with its app id and signer digests (the identity packages.json keeps: package_settings.rs `Entry`). A uid alone never
/// identifies a job: the store restores it only to this identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub package: String,
    pub app_id: u32,
    pub signers: Vec<String>,
}

/// The job store's file in the services state dir (atld `--system-dir`), its envelope version (state_file.rs) and the counter label of its refusals.
const STORE_FILE: &str = "jobs.json";
const STORE_VERSION: u32 = 2;
/// Version 1 stored `armed` (may run once its constraints hold) instead of a time window; [`read_store`] converts it.
const STORE_VERSION_ARMED: u32 = 1;
const STORE_DIAG: &str = "jobscheduler";
/// JobSchedulerService.canPersistJobs (:4866-4870): the permission a persisted job needs, checked at schedule and at restore.
const PERMISSION_RECEIVE_BOOT_COMPLETED: &str = "android.permission.RECEIVE_BOOT_COMPLETED";
/// The refusal of a persisted job from an owner without that permission: an IllegalArgumentException (JobSchedulerService.java:4835-4836).
const NOT_PERSISTABLE: &str = "Requested job cannot be persisted without holding android.permission.RECEIVE_BOOT_COMPLETED permission";

/// One stored job, the store's explicit schema (a change bumps STORE_VERSION): the owner's identity, the key's namespace, its time window in wall-clock ms, the JobInfo's wire form (every
/// field, its PersistableBundle included: the JobInfo codec) and the work items' wire forms, pending first. A running job's executing items come first, as
/// [`JobTable::finished`] puts them back, so a restart re-runs what the run had not completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredJob {
    package: String,
    app_id: u32,
    signers: Vec<String>,
    namespace: Option<String>,
    earliest: Option<i64>,
    latest: Option<i64>,
    info: Vec<u8>,
    work: Vec<Vec<u8>>,
}

/// The store's content: every persisted job, in table order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredJobs {
    jobs: Vec<StoredJob>,
}

/// The stored jobs, of this version or the armed one; None when there is no readable file (an unreadable or unknown-version one is counted). An armed job of version 1 has no window, so it is
/// due at once; a disarmed one (periodic or rescheduled after its run, which that build did not run again) gets a window that never opens, until the app schedules it anew.
fn read_store(file: &Path) -> Option<StoredJobs> {
    let versions = [STORE_VERSION, STORE_VERSION_ARMED];
    let (version, mut doc) =
        state_file::load_any::<serde_json::Value>(file, &versions, STORE_DIAG)?;
    if version == STORE_VERSION_ARMED {
        let jobs = doc.get_mut("jobs").and_then(|j| j.as_array_mut());
        for job in jobs.into_iter().flatten() {
            if job.get("armed") == Some(&serde_json::Value::Bool(false)) {
                job["earliest"] = i64::MAX.into();
            }
        }
    }
    match serde_json::from_value(doc) {
        Ok(jobs) => Some(jobs),
        Err(e) => {
            atl_diag::refused(STORE_DIAG, "load: unreadable file, default state");
            log(format_args!(
                "jobscheduler: store {}: unreadable ({e}): default state",
                file.display()
            ));
            None
        }
    }
}

/// A Part's wire form: the parcel data of its write (the codec's own bytes; a Bundle holding binder objects refuses, INVALID_OPERATION).
fn to_wire<T: Part>(v: &T) -> Result<Vec<u8>, binder::StatusCode> {
    let mut parcel = Parcel::new();
    v.write(&mut parcel.borrowed())?;
    parcel.marshal()
}

/// The Part read back from its wire form (the reverse of [`to_wire`]).
fn from_wire<T: Part>(bytes: &[u8]) -> Result<T, binder::StatusCode> {
    let parcel = Parcel::unmarshal(bytes)?;
    T::read(parcel.borrowed_ref())
}

/// `rtc_offset`: wall clock minus boot clock, in ms.
fn stored(
    job: &Job,
    executing: &[JobWorkItem],
    rtc_offset: i64,
) -> Result<StoredJob, binder::StatusCode> {
    let mut work = Vec::with_capacity(executing.len() + job.work.len());
    for w in executing.iter().chain(&job.work) {
        work.push(to_wire(w)?);
    }
    Ok(StoredJob {
        package: job.owner.package.clone(),
        app_id: job.owner.app_id,
        signers: job.owner.signers.clone(),
        namespace: job.namespace.clone(),
        earliest: job.timing.earliest.map(|t| t.saturating_add(rtc_offset)),
        latest: job.timing.latest.map(|t| t.saturating_add(rtc_offset)),
        info: job.info.wire_bytes()?,
        work,
    })
}

impl StoredJobs {
    /// The store the table and the running jobs make now: each persisted job, with its running items. A job whose wire form refuses is not stored, and counted.
    fn of(st: &State) -> StoredJobs {
        let mut jobs = Vec::new();
        for job in st.table.all().filter(|j| j.info.is_persisted) {
            let executing = st
                .runs
                .iter()
                .find(|r| r.serial == job.serial)
                .map_or(&[][..], |r| r.executing.as_slice());
            match stored(job, executing, st.rtc_offset) {
                Ok(s) => jobs.push(s),
                Err(_) => {
                    atl_diag::refused(STORE_DIAG, "save: job not stored (its wire form refuses)");
                }
            }
        }
        StoredJobs { jobs }
    }
}

/// Writes the store when the persisted jobs changed since the last write (state_file envelope: temp file, fsync, rename). A failed write is counted and logged; the jobs stand in memory.
fn persist(st: &mut State) {
    let Some(file) = st.store.clone() else {
        return;
    };
    let now = StoredJobs::of(st);
    if st.saved.as_ref() == Some(&now) {
        return;
    }
    match state_file::save(&file, STORE_VERSION, &now) {
        Ok(()) => st.saved = Some(now),
        Err(e) => {
            atl_diag::refused(STORE_DIAG, "save: not written, the jobs stand in memory");
            log(format_args!(
                "jobscheduler: store {} not written: {e}",
                file.display()
            ));
        }
    }
}

/// The owner a job of `uid` gets: its service exists in the registry, belongs to the uid and requires BIND_JOB_SERVICE, and a persisted job's owner holds
/// RECEIVE_BOOT_COMPLETED (JobSchedulerService.java: enforceValidJobRequest, then canPersistJobs). The Err texts are AOSP's IllegalArgumentException messages.
/// A restore asks the same question and compares the answer with the stored owner.
fn owner_of(
    packages: &Packages,
    permissions: &Permissions,
    uid: u32,
    job: &JobInfo,
) -> Result<Owner, String> {
    let Some(service) = &job.service else {
        return Err("JobInfo has no service".to_owned());
    };
    let (package, class) = (service.package.as_str(), service.class.as_str());
    let shown = format!("ComponentInfo{{{package}/{class}}}");
    let missing = || format!("Tried to schedule job for non-existent component: {shown}");
    let Some(p) = packages.by_name(package) else {
        return Err(missing());
    };
    let Some(si) = p.service(class) else {
        return Err(missing());
    };
    if p.uid != uid {
        return Err(format!("uid {uid} cannot schedule job in {package}"));
    }
    if si.permission.as_deref() != Some(PERMISSION_BIND) {
        return Err(format!(
            "Scheduled service {shown} does not require android.permission.BIND_JOB_SERVICE permission"
        ));
    }
    if job.is_persisted && !permissions.holds(uid, &[PERMISSION_RECEIVE_BOOT_COMPLETED], false) {
        return Err(NOT_PERSISTABLE.to_owned());
    }
    Ok(Owner {
        package: package.to_owned(),
        app_id: uid,
        signers: signer_digests(p.info.signing_info.as_ref()),
    })
}

/// One stored job's restore: the JobInfo and work items decode, and [`owner_of`] gives back the stored owner (same package, app id and signers); else the reason it is refused.
fn restore_one(
    packages: &Packages,
    permissions: &Permissions,
    s: &StoredJob,
    rtc_offset: i64,
) -> Result<Job, String> {
    let info: JobInfo =
        from_wire(&s.info).map_err(|e| format!("JobInfo does not decode: {e:?}"))?;
    let recorded = Owner {
        package: s.package.clone(),
        app_id: s.app_id,
        signers: s.signers.clone(),
    };
    if owner_of(packages, permissions, s.app_id, &info)? != recorded {
        return Err(
            "owner changed: package, app id or signers differ from the registry".to_owned(),
        );
    }
    let mut work = Vec::with_capacity(s.work.len());
    for w in &s.work {
        work.push(
            from_wire::<JobWorkItem>(w).map_err(|e| format!("work item does not decode: {e:?}"))?,
        );
    }
    Ok(Job {
        uid: s.app_id,
        namespace: s.namespace.clone(),
        timing: Timing::restored(
            s.earliest.map(|t| t.saturating_sub(rtc_offset)),
            s.latest.map(|t| t.saturating_sub(rtc_offset)),
        ),
        // given by the table
        serial: 0,
        info,
        work,
        owner: recorded,
    })
}

impl JobTable {
    /// The restore of one stored job (Inner::restore_store): false when its key is taken. Work ids continue past the restored ones.
    fn restore(&mut self, mut job: Job) -> bool {
        if self
            .position(job.uid, job.namespace.as_deref(), job.info.job_id)
            .is_some()
        {
            return false;
        }
        for w in &job.work {
            self.next_work_id = self.next_work_id.max(w.work_id);
        }
        self.next_serial += 1;
        job.serial = self.next_serial;
        self.jobs.push(job);
        true
    }
}

/// What [`JobTable::finished`] did with the job.
#[derive(Debug, PartialEq, Eq)]
pub enum Finished {
    /// cancelled or replaced while it ran
    Gone,
    Done,
    RunAgain,
    KeptRescheduled,
    KeptPeriodic,
}

/// JobServiceContext.mVerb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Binding,
    Starting,
    Executing,
    /// stopJob sent (the job was cancelled); the run ends at acknowledgeStopMessage or jobFinished
    Stopping,
}

/// One running job (a JobServiceContext with its job).
struct Run {
    /// the run's identity: its callback and connection carry it (verifyCallerLocked compares the callback object)
    generation: u64,
    uid: u32,
    namespace: Option<String>,
    job_id: i32,
    /// [`Job::serial`] of the job it runs
    serial: u64,
    verb: Verb,
    conn: Strong<dyn IServiceConnection>,
    /// the app's IJobService once connected
    service: Option<Strong<dyn IJobService>>,
    params: JobParameters,
    /// JobStatus.executingWork
    executing: Vec<JobWorkItem>,
    /// Stopped by the system for a constraint (see [`JobTable::finished`] `by_system`).
    constrained: bool,
}

#[derive(Default)]
struct State {
    table: JobTable,
    runs: Vec<Run>,
    next_generation: u64,
    conditions: Conditions,
    /// `jobs.json` in the services state dir; None: nothing is persisted.
    store: Option<PathBuf>,
    /// The store's content as last read or written: [`persist`] writes only when the persisted jobs differ from it.
    saved: Option<StoredJobs>,
    /// Wall clock minus boot clock in ms, read once: the stored times do not move between writes.
    rtc_offset: i64,
}

/// The boot clock in ms (SystemClock.elapsedRealtime): the clock the job windows are in.
fn elapsed_ms() -> i64 {
    atl_platform_host::now().boottime_ns / 1_000_000
}

impl State {
    fn run(&mut self, generation: u64) -> Option<usize> {
        self.runs.iter().position(|r| r.generation == generation)
    }
}

/// JobInfo.CONSTRAINT_FLAG_CHARGING (JobInfo.java), and the rest of JobInfo.CONSTRAINT_FLAG_* with the names the counter uses.
const CONSTRAINT_CHARGING: i32 = 1;
const CONSTRAINT_FLAGS: [(i32, &str); 4] = [
    (CONSTRAINT_CHARGING, "charging"),
    (1 << 1, "battery not low"),
    (1 << 2, "device idle"),
    (1 << 3, "storage not low"),
];
/// JobParameters.STOP_REASON_CONSTRAINT_CHARGING / _CONNECTIVITY (JobParameters.java:230, :237).
const STOP_REASON_CONSTRAINT_CHARGING: i32 = 6;
const STOP_REASON_CONSTRAINT_CONNECTIVITY: i32 = 7;
/// JobParameters.INTERNAL_STOP_REASON_CONSTRAINTS_NOT_SATISFIED (JobParameters.java:66).
const INTERNAL_STOP_REASON_CONSTRAINTS_NOT_SATISFIED: i32 = 1;

/// The readiness inputs, pushed by the connectivity and battery services through [`Scheduler`]; nothing else keeps a copy. None = not declared (its service is omitted, or no health HAL):
/// the constraint it serves is ignored and counted.
#[derive(Debug, Default)]
struct Conditions {
    /// The default network's capabilities; Some(None) = declared, no default network.
    network: Option<Option<NetworkCapabilities>>,
    /// Stable charging (battery.rs `State::stable_power`); false before the first reading.
    charging: Option<bool>,
}

/// NetworkRequest.canBeSatisfiedBy (ConnectivityController.isSatisfied; NetworkCapabilities.satisfiedByNetworkCapabilities :2229, satisfiedByTransportTypes :1525): the default network
/// has every requested capability, none forbidden, and when the request names transports, any one of them; NOT_SUSPENDED is required (isUsable). No default network: not satisfied.
fn satisfies(req: &NetworkCapabilities, have: Option<&NetworkCapabilities>) -> bool {
    let Some(have) = have else {
        return false;
    };
    (have.capabilities & bits(&[NET_CAPABILITY_NOT_SUSPENDED])) != 0
        && (have.capabilities & req.capabilities) == req.capabilities
        && (req.forbidden & have.capabilities) == 0
        && (req.transports == 0 || (have.transports & req.transports) != 0)
}

/// The first supported constraint of `info` that the inputs do not meet: its name and the stop reason it stops a run with. None = ready (or nothing it needs is declared).
fn unmet(info: &JobInfo, c: &Conditions) -> Option<(&'static str, i32)> {
    if let (Some(req), Some(have)) = (&info.network_request, &c.network)
        && !satisfies(&req.capabilities, have.as_ref())
    {
        return Some(("network", STOP_REASON_CONSTRAINT_CONNECTIVITY));
    }
    if info.constraint_flags & CONSTRAINT_CHARGING != 0 && c.charging == Some(false) {
        return Some(("charging", STOP_REASON_CONSTRAINT_CHARGING));
    }
    None
}

/// The constraints a started job carries that no input judges: the unsupported ones, and network or charging while its input is undeclared.
fn ignored_constraints(info: &JobInfo, c: &Conditions) -> Vec<&'static str> {
    let mut v: Vec<&str> = CONSTRAINT_FLAGS
        .iter()
        .filter(|(bit, _)| info.constraint_flags & bit != 0)
        .filter(|(bit, _)| *bit != CONSTRAINT_CHARGING || c.charging.is_none())
        .map(|(_, name)| *name)
        .collect();
    if info.network_request.is_some() && c.network.is_none() {
        v.push("network");
    }
    if info.trigger_content_uris.is_some() {
        v.push("content trigger");
    }
    v
}

/// JobStatus.isReady's time and constraint part: why the job may not run at `now`; None = ready. A passed override deadline overrides every constraint.
fn held(job: &Job, c: &Conditions, now: i64) -> Option<Hold> {
    if job.timing.deadline_passed(&job.info, now) {
        None
    } else if !job.timing.delay_over(now) {
        Some(Hold::Delay)
    } else {
        unmet(&job.info, c).map(|(name, reason)| Hold::Constraint(name, reason))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Hold {
    /// the time window is not open yet
    Delay,
    /// the constraint's name and stop reason
    Constraint(&'static str, i32),
}

struct Inner {
    packages: Arc<PackageTable>,
    permissions: Arc<Permissions>,
    state: Mutex<State>,
    /// the activity service that binds job services; None is the test-only break `--no-job-runner`: jobs are stored, never run
    runner: Option<ActivityManager>,
    /// wakes the timer thread when a job's window opens ([`JobTable::next_wake`])
    timers: PlatformAlarmTimers,
    me: Weak<Inner>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` under the lock, then persists the persisted jobs if they changed: every table change goes through here, so the store is never behind the table.
    fn edit<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut st = self.lock();
        let r = f(&mut st);
        persist(&mut st);
        self.rearm(&st);
        r
    }

    /// Arms the timer to the table's next wake. Called with the state lock held, so the arms follow the table's order.
    fn rearm(&self, st: &State) {
        if let Err(e) = self.timers.arm(st.table.next_wake(elapsed_ms()), None) {
            atl_diag::refused(INTERFACE, "timer arm failed");
            log(format_args!("jobscheduler: timer arm: {e}"));
        }
    }

    /// JobStore's boot read, after the packages are published and the inputs are wired: a stored job is restored when [`owner_of`] still gives its stored owner, else refused
    /// and counted. The store is then rewritten without the refused ones, and armed jobs whose constraints hold start (`reevaluate`).
    fn restore_store(&self) {
        let mut st = self.lock();
        let Some(file) = st.store.clone() else {
            return;
        };
        let on_disk = read_store(&file).unwrap_or_default();
        let packages = self.packages.snapshot();
        let (mut restored, mut refused) = (0usize, 0usize);
        for s in &on_disk.jobs {
            let outcome =
                restore_one(&packages, &self.permissions, s, st.rtc_offset).and_then(|job| {
                    if st.table.restore(job) {
                        Ok(())
                    } else {
                        Err("its key is taken".to_owned())
                    }
                });
            match outcome {
                Ok(()) => restored += 1,
                Err(why) => {
                    refused += 1;
                    atl_diag::refused(STORE_DIAG, "restore: job refused");
                    log(format_args!(
                        "jobscheduler: job of {} refused: {why}",
                        s.package
                    ));
                }
            }
        }
        log(format_args!(
            "jobscheduler: store restored {restored} job(s), refused {refused}"
        ));
        st.saved = Some(on_disk);
        persist(&mut st);
        self.rearm(&st);
        drop(st);
        self.reevaluate();
    }

    /// JobServiceContext.executeRunnableJob: a job not already running gets a run and its service is bound (bindServiceAsUser as the system, BIND_AUTO_CREATE).
    fn start(&self, uid: u32, namespace: Option<&str>, job_id: i32) {
        let Some(am) = &self.runner else {
            atl_diag::answered(INTERFACE, "job stored, runner off (--no-job-runner)");
            return;
        };
        let (conn, intent) = {
            let mut st = self.lock();
            if st
                .runs
                .iter()
                .any(|r| r.uid == uid && r.namespace.as_deref() == namespace && r.job_id == job_id)
            {
                return;
            }
            let Some(job) = st.table.get(uid, namespace, job_id) else {
                return;
            };
            match held(job, &st.conditions, elapsed_ms()) {
                None => {}
                Some(Hold::Delay) => {
                    atl_diag::answered(INTERFACE, "job held: its time window is not open");
                    return;
                }
                Some(Hold::Constraint(name, _)) => {
                    atl_diag::answered(INTERFACE, &format!("job held: constraint not met: {name}"));
                    return;
                }
            }
            let (info, serial) = (job.info.clone(), job.serial);
            let Some(service) = info.service.clone() else {
                return;
            };
            for c in ignored_constraints(&info, &st.conditions) {
                atl_diag::answered(
                    INTERFACE,
                    &format!("constraint ignored (runs at once): {c}"),
                );
            }
            st.next_generation += 1;
            let generation = st.next_generation;
            let callback = BnJobCallback::new_binder(
                JobCallback {
                    inner: self.me.clone(),
                    generation,
                },
                BinderFeatures::default(),
            );
            let conn = BnServiceConnection::new_binder(
                JobConnection {
                    inner: self.me.clone(),
                    generation,
                },
                BinderFeatures::default(),
            );
            let params = JobParameters {
                job_id,
                namespace: namespace.map(str::to_owned),
                extras: info.extras,
                transient_extras: info.transient_extras,
                callback: Some(callback.as_binder()),
                ..Default::default()
            };
            st.runs.push(Run {
                generation,
                uid,
                namespace: namespace.map(str::to_owned),
                job_id,
                serial,
                verb: Verb::Binding,
                conn: conn.clone(),
                service: None,
                params,
                executing: Vec::new(),
                constrained: false,
            });
            let intent = Intent {
                component: Some(ComponentName {
                    package: service.package,
                    class: service.class,
                }),
                ..Default::default()
            };
            (conn, intent)
        };
        let code = am.bind_service_as_system(&intent, conn.clone(), BIND_AUTO_CREATE);
        if code <= 0 {
            // executeRunnableJob: a failed bind ends the run; the job stays stored
            atl_diag::answered(INTERFACE, "job service bind failed");
            log(format_args!(
                "jobscheduler: binding {:?} answered {code}",
                intent.component
            ));
            let mut st = self.lock();
            st.runs.retain(|r| r.conn.as_binder() != conn.as_binder());
        } else if !self
            .lock()
            .runs
            .iter()
            .any(|r| r.conn.as_binder() == conn.as_binder())
        {
            // cancelled before the bind was made (stop_unrunnable ran between the run's creation and the bind)
            am.unbind_service_as_system(conn);
        }
    }

    /// onServiceConnected -> handleServiceBoundLocked (IJobService.startJob); onServiceDisconnected / onBindingDied end the run as rescheduled (closeAndCleanupJobLocked(true)).
    fn connected(&self, generation: u64, service: Option<&SpIBinder>, dead: bool) {
        let started = {
            let mut st = self.lock();
            let Some(i) = st.run(generation) else { return };
            match (service, dead) {
                (Some(b), false) if st.runs[i].verb == Verb::Binding => {
                    match b.clone().into_interface::<dyn IJobService>() {
                        Ok(svc) => {
                            st.runs[i].verb = Verb::Starting;
                            st.runs[i].service = Some(svc.clone());
                            Some((svc, st.runs[i].params.clone()))
                        }
                        Err(e) => {
                            log(format_args!("jobscheduler: not an IJobService: {e:?}"));
                            drop(st);
                            self.finish(generation, false, true);
                            return;
                        }
                    }
                }
                (Some(_), false) => None,
                _ => {
                    drop(st);
                    self.finish(generation, true, true);
                    return;
                }
            }
        };
        if let Some((svc, params)) = started {
            atl_diag::answered(INTERFACE, "startJob");
            if let Err(e) = svc.r#startJob(Some(&params)) {
                log(format_args!("jobscheduler: startJob: {e:?}"));
                self.finish(generation, true, true);
            }
        }
    }

    /// cancelJobImplLocked for running jobs (JobServiceContext.cancelExecutingJobLocked -> doCancelLocked), and the readiness stop: a run whose job left the table or was replaced stops (cancelled); one whose
    /// constraint is no longer met stops with that constraint's reason and is marked `constrained`. Still binding: the run ends at once; started: stopJob,
    /// and the run ends when the app acknowledges (handleCancelLocked -> sendStopMessageLocked).
    fn stop_unrunnable(&self) {
        let (unbound, stops) = {
            let mut st = self.lock();
            let mut unbound = Vec::new();
            let mut stops = Vec::new();
            let st = &mut *st;
            let (table, conditions) = (&st.table, &st.conditions);
            let now = elapsed_ms();
            st.runs.retain_mut(|r| {
                if r.verb == Verb::Stopping {
                    return true;
                }
                let stop = match table
                    .get(r.uid, r.namespace.as_deref(), r.job_id)
                    .filter(|job| job.serial == r.serial)
                {
                    None => None,
                    // a run has started, so only a lost constraint stops it
                    Some(job) => match held(job, conditions, now) {
                        Some(Hold::Constraint(name, reason)) => Some((name, reason)),
                        None | Some(Hold::Delay) => return true,
                    },
                };
                if r.verb == Verb::Binding {
                    unbound.push(r.conn.clone());
                    return false;
                }
                r.verb = Verb::Stopping;
                let mut params = r.params.clone();
                let label = match stop {
                    None => "stopJob (job cancelled)".to_owned(),
                    Some((name, reason)) => {
                        r.constrained = true;
                        params.stop_reason = reason;
                        params.internal_stop_reason =
                            INTERNAL_STOP_REASON_CONSTRAINTS_NOT_SATISFIED;
                        params.debug_stop_reason = Some(format!("constraint not met: {name}"));
                        format!("stopJob (constraint not met: {name})")
                    }
                };
                stops.push((r.generation, params, label, stop.is_some()));
                true
            });
            (unbound, stops)
        };
        if let Some(am) = &self.runner {
            for conn in unbound {
                atl_diag::answered(
                    INTERFACE,
                    "binding run ended before its start (cancelled or constraint not met)",
                );
                am.unbind_service_as_system(conn);
            }
        }
        for (generation, params, label, constrained) in stops {
            let svc = self
                .lock()
                .runs
                .iter()
                .find(|r| r.generation == generation)
                .and_then(|r| r.service.clone());
            atl_diag::answered(INTERFACE, &label);
            match svc.map(|s| s.r#stopJob(Some(&params))) {
                Some(Ok(())) => {}
                other => {
                    log(format_args!("jobscheduler: stopJob: {other:?}"));
                    self.finish(generation, constrained, true);
                }
            }
        }
    }

    /// A readiness input moved or a window opened: stop the runs that may no longer run, then start every ready job (outside the lock; start checks again).
    fn reevaluate(&self) {
        self.stop_unrunnable();
        let ready: Vec<(u32, Option<String>, i32)> = {
            let st = self.lock();
            let now = elapsed_ms();
            st.table
                .all()
                .filter(|j| held(j, &st.conditions, now).is_none())
                .map(|j| (j.uid, j.namespace.clone(), j.info.job_id))
                .collect()
        };
        for (uid, namespace, job_id) in ready {
            self.start(uid, namespace.as_deref(), job_id);
        }
    }

    /// connectivity's listener: the default network's capabilities (None: no default network). Declares the network input.
    fn network_changed(&self, caps: Option<NetworkCapabilities>) {
        self.lock().conditions.network = Some(caps);
        self.reevaluate();
    }

    /// battery's listener: stable charging. Declares the charging input.
    fn charging_changed(&self, stable: bool) {
        self.lock().conditions.charging = Some(stable);
        self.reevaluate();
    }

    /// closeAndCleanupJobLocked: the run ends, the table decides the job's fate, the service is unbound; work left, or the job that replaced this one, runs.
    fn finish(&self, generation: u64, reschedule: bool, by_system: bool) {
        let (conn, key, again) = {
            let mut st = self.lock();
            let Some(i) = st.run(generation) else { return };
            let run = st.runs.remove(i);
            let outcome = st.table.finished(
                (run.uid, run.namespace.as_deref(), run.job_id),
                run.serial,
                run.executing,
                reschedule,
                by_system || run.verb == Verb::Stopping,
                elapsed_ms(),
            );
            persist(&mut st);
            self.rearm(&st);
            let what = match outcome {
                Finished::KeptRescheduled if run.constrained => {
                    "job stopped for a constraint: rescheduled, runs again when it holds"
                }
                Finished::KeptRescheduled => "job rescheduled after its back-off",
                Finished::KeptPeriodic => "periodic job: next window",
                Finished::Gone => "run ended after its job was cancelled or replaced",
                Finished::Done | Finished::RunAgain => "job finished",
            };
            atl_diag::answered(INTERFACE, what);
            (
                run.conn,
                (run.uid, run.namespace, run.job_id),
                // a stopped-for-a-constraint job with no back-off is ready again at once; start() holds it until the constraint does
                matches!(
                    outcome,
                    Finished::RunAgain | Finished::Gone | Finished::KeptRescheduled
                ),
            )
        };
        if let Some(am) = &self.runner {
            am.unbind_service_as_system(conn);
        }
        if again {
            self.start(key.0, key.1.as_deref(), key.2);
        }
    }

    /// enforceValidJobRequest (JobSchedulerService.java): the service exists, belongs to the caller's uid and requires BIND_JOB_SERVICE; else IllegalArgumentException.
    fn validate(&self, uid: u32, job: &JobInfo) -> binder::Result<Owner> {
        let packages = self.packages.snapshot();
        owner_of(&packages, &self.permissions, uid, job).map_err(illegal_argument)
    }

    fn schedule(
        &self,
        namespace: Option<&str>,
        job: &JobInfo,
        work: Option<&JobWorkItem>,
        method: &str,
    ) -> binder::Result<i32> {
        let uid = ThreadState::get_calling_uid();
        let owner = self.validate(uid, job)?;
        self.edit(|st| {
            let replaced = st.table.schedule(
                owner,
                namespace,
                job.clone(),
                work.cloned(),
                elapsed_ms(),
                |a, b| matches!((a.wire_bytes(), b.wire_bytes()), (Ok(x), Ok(y)) if x == y),
            );
            if let Some(run) = st.runs.iter_mut().find(|r| Some(r.serial) == replaced) {
                let executing = std::mem::take(&mut run.executing);
                st.table.inherit(uid, namespace, job.job_id, executing);
            }
        });
        atl_diag::answered(INTERFACE, method);
        self.stop_unrunnable();
        self.start(uid, namespace, job.job_id);
        Ok(RESULT_SUCCESS)
    }
}

fn non_null<'a, T>(v: Option<&'a T>, msg: &str) -> binder::Result<&'a T> {
    v.ok_or_else(|| Status::new_exception_str(ExceptionCode::NULL_POINTER, Some(msg)))
}

fn illegal_argument(msg: String) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_ARGUMENT, Some(msg))
}

struct JobSchedulerService(Arc<Inner>);

impl Interface for JobSchedulerService {}

impl IJobScheduler for JobSchedulerService {
    /// @EnforcePermission (the user-visible job observer methods): root / system, or a caller whose install-time grants hold the permissions (Permissions::holds, rule A).
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .0
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    /// schedule (:5034) -> scheduleAsPackage without work. A null job NPEs in enforceValidJobRequest (`job.getService()`).
    fn r#schedule(&self, namespace: Option<&str>, job: Option<&JobInfo>) -> binder::Result<i32> {
        self.0
            .schedule(namespace, non_null(job, "job is null")?, None, "schedule")
    }

    /// enqueue (:5064): the job is validated first, then a null work item is NullPointerException ("work is null"), else scheduleAsPackage with it.
    fn r#enqueue(
        &self,
        namespace: Option<&str>,
        job: Option<&JobInfo>,
        work: Option<&JobWorkItem>,
    ) -> binder::Result<i32> {
        let job = non_null(job, "job is null")?;
        self.0.validate(ThreadState::get_calling_uid(), job)?;
        self.0.schedule(
            namespace,
            job,
            Some(non_null(work, "work is null")?),
            "enqueue",
        )
    }

    fn r#cancel(&self, namespace: Option<&str>, job_id: i32) -> binder::Result<()> {
        self.0.edit(|st| {
            st.table
                .cancel(ThreadState::get_calling_uid(), namespace, job_id)
        });
        atl_diag::answered(INTERFACE, "cancel");
        self.0.stop_unrunnable();
        Ok(())
    }

    fn r#cancelAll(&self) -> binder::Result<()> {
        self.0
            .edit(|st| st.table.cancel_all(ThreadState::get_calling_uid(), None));
        atl_diag::answered(INTERFACE, "cancelAll");
        self.0.stop_unrunnable();
        Ok(())
    }

    fn r#cancelAllInNamespace(&self, namespace: Option<&str>) -> binder::Result<()> {
        self.0.edit(|st| {
            st.table
                .cancel_all(ThreadState::get_calling_uid(), Some(namespace))
        });
        atl_diag::answered(INTERFACE, "cancelAllInNamespace");
        self.0.stop_unrunnable();
        Ok(())
    }

    /// getAllPendingJobsInNamespace (:5150): what JobScheduler.getAllPendingJobs asks (JobSchedulerImpl.java:137).
    fn r#getAllPendingJobsInNamespace(
        &self,
        namespace: Option<&str>,
    ) -> binder::Result<Option<ParceledListSlice<JobInfo>>> {
        let uid = ThreadState::get_calling_uid();
        let jobs = self
            .0
            .lock()
            .table
            .of(uid)
            .filter(|j| j.namespace.as_deref() == namespace)
            .map(|j| j.info.clone())
            .collect();
        atl_diag::answered(INTERFACE, "getAllPendingJobsInNamespace");
        Ok(Some(ParceledListSlice::new(jobs)))
    }

    fn r#getPendingJob(
        &self,
        namespace: Option<&str>,
        job_id: i32,
    ) -> binder::Result<Option<JobInfo>> {
        let uid = ThreadState::get_calling_uid();
        let job = self
            .0
            .lock()
            .table
            .get(uid, namespace, job_id)
            .map(|j| j.info.clone());
        atl_diag::answered(INTERFACE, "getPendingJob");
        Ok(job)
    }
}

/// JobServiceContext's ServiceConnection for one run.
struct JobConnection {
    inner: Weak<Inner>,
    generation: u64,
}

impl Interface for JobConnection {}

impl IServiceConnection for JobConnection {
    fn r#connected(
        &self,
        _name: Option<&ComponentName>,
        service: Option<&SpIBinder>,
        dead: bool,
    ) -> binder::Result<()> {
        if let Some(inner) = self.inner.upgrade() {
            inner.connected(self.generation, service, dead);
        }
        Ok(())
    }
}

/// JobServiceContext.JobCallback: the IJobCallback of one run. A call from a run that has ended finds no run and is ignored (verifyCallerLocked), as AOSP ignores a stale callback.
struct JobCallback {
    inner: Weak<Inner>,
    generation: u64,
}

impl Interface for JobCallback {}

impl JobCallback {
    fn inner(&self) -> Option<Arc<Inner>> {
        self.inner.upgrade()
    }
}

impl IJobCallback for JobCallback {
    /// doAcknowledgeStartMessage -> handleStartedLocked: onStartJob returned; false finishes the job.
    fn r#acknowledgeStartMessage(&self, _job_id: i32, ongoing: bool) -> binder::Result<()> {
        let Some(inner) = self.inner() else {
            return Ok(());
        };
        let done = {
            let mut st = inner.lock();
            let Some(i) = st.run(self.generation) else {
                return Ok(());
            };
            if st.runs[i].verb != Verb::Starting {
                return Ok(());
            }
            st.runs[i].verb = Verb::Executing;
            !ongoing
        };
        atl_diag::answered(INTERFACE, "acknowledgeStartMessage");
        if done {
            inner.finish(self.generation, false, false);
        }
        Ok(())
    }

    /// doAcknowledgeStopMessage: the run ends (no stopJob is ever sent, so this only follows an app's own call).
    fn r#acknowledgeStopMessage(&self, _job_id: i32, reschedule: bool) -> binder::Result<()> {
        if let Some(inner) = self.inner() {
            inner.finish(self.generation, reschedule, true);
        }
        Ok(())
    }

    /// doDequeueWork: the next pending item, moved to executing; none left and none executing finishes the job ("last work dequeued").
    fn r#dequeueWork(&self, _job_id: i32) -> binder::Result<Option<JobWorkItem>> {
        let Some(inner) = self.inner() else {
            return Ok(None);
        };
        let (work, finish) = {
            let mut st = inner.lock();
            let Some(i) = st.run(self.generation) else {
                return Ok(None);
            };
            let (uid, ns, id) = (
                st.runs[i].uid,
                st.runs[i].namespace.clone(),
                st.runs[i].job_id,
            );
            let current = st.table.get(uid, ns.as_deref(), id).map(|j| j.serial);
            if st.runs[i].verb == Verb::Stopping || current != Some(st.runs[i].serial) {
                // doDequeueWork: a job on its way out dispatches no more work; a replaced one's work is its replacement's
                return Ok(None);
            }
            let out = match st.table.dequeue(uid, ns.as_deref(), id) {
                Some(w) => {
                    st.runs[i].executing.push(w.clone());
                    (Some(w), false)
                }
                None => (None, st.runs[i].executing.is_empty()),
            };
            persist(&mut st);
            out
        };
        atl_diag::answered(INTERFACE, "dequeueWork");
        if finish {
            inner.finish(self.generation, false, false);
        }
        Ok(work)
    }

    /// doCompleteWork: true when the item was executing; a stale run answers true (JobServiceContext's comment: so JobParameters.completeWork does not throw).
    fn r#completeWork(&self, _job_id: i32, work_id: i32) -> binder::Result<bool> {
        let Some(inner) = self.inner() else {
            return Ok(true);
        };
        let mut st = inner.lock();
        let Some(i) = st.run(self.generation) else {
            return Ok(true);
        };
        let executing = &mut st.runs[i].executing;
        let found = executing
            .iter()
            .position(|w| w.work_id == work_id)
            .map(|at| executing.remove(at))
            .is_some();
        if found {
            persist(&mut st);
        }
        atl_diag::answered(INTERFACE, "completeWork");
        Ok(found)
    }

    /// doJobFinished.
    fn r#jobFinished(&self, _job_id: i32, reschedule: bool) -> binder::Result<()> {
        if let Some(inner) = self.inner() {
            atl_diag::answered(INTERFACE, "jobFinished");
            inner.finish(self.generation, reschedule, false);
        }
        Ok(())
    }
}

/// The timer thread: at each wake the ready jobs start and the timer moves to the next window.
fn run_timer(inner: &Inner) {
    loop {
        if let Err(e) = inner.timers.wait() {
            atl_diag::refused(INTERFACE, "timer wait failed: delayed jobs stop");
            log(format_args!("jobscheduler: timer wait: {e}"));
            return;
        }
        inner.rearm(&inner.lock());
        inner.reevaluate();
    }
}

/// The job scheduler: its binder (`addService`) and the listeners that push its readiness inputs. `runner`: the activity service that binds job services; None is the test-only break
/// `--no-job-runner` (jobs stored, never run).
pub struct Scheduler(Arc<Inner>);

impl Scheduler {
    /// `store_dir`: the services state dir holding `jobs.json` (None: nothing is persisted). [`Scheduler::restore`] reads it.
    pub fn new(
        packages: Arc<PackageTable>,
        permissions: Arc<Permissions>,
        runner: Option<ActivityManager>,
        store_dir: Option<PathBuf>,
    ) -> Scheduler {
        let clocks = atl_platform_host::now();
        let inner = Arc::new_cyclic(|me| Inner {
            packages,
            permissions,
            state: Mutex::new(State {
                store: store_dir.map(|dir| dir.join(STORE_FILE)),
                rtc_offset: (clocks.realtime_ns - clocks.boottime_ns) / 1_000_000,
                ..State::default()
            }),
            runner,
            timers: PlatformAlarmTimers::create().expect("job timers"),
            me: me.clone(),
        });
        let timer_inner = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("job-timer".to_owned())
            .spawn(move || run_timer(&timer_inner))
            .expect("job timer thread");
        Scheduler(inner)
    }

    /// The boot restore of the persisted jobs (see [`Inner::restore_store`]): after the packages and the connectivity and battery inputs are wired, before the binder is registered.
    pub fn restore(&self) {
        self.0.restore_store();
    }

    pub fn binder(&self) -> SpIBinder {
        BnJobScheduler::new_binder(
            JobSchedulerService(Arc::clone(&self.0)),
            BinderFeatures::default(),
        )
        .as_binder()
    }

    /// For connectivity's `start`: the default network's capabilities at each change.
    pub fn network_listener(&self) -> NetworkListener {
        let inner = Arc::clone(&self.0);
        Arc::new(move |caps| inner.network_changed(caps))
    }

    /// For battery's `new_binders`: stable charging at each change.
    pub fn charging_listener(&self) -> StableCharging {
        let inner = Arc::clone(&self.0);
        Arc::new(move |stable| inner.charging_changed(stable))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: i32, flags: i32) -> JobInfo {
        JobInfo {
            job_id: id,
            flags,
            ..Default::default()
        }
    }
    fn same(a: &JobInfo, b: &JobInfo) -> bool {
        a.job_id == b.job_id && a.flags == b.flags
    }
    /// Ends a run of the job now stored under `id`, at time 0.
    fn end(
        t: &mut JobTable,
        id: i32,
        executing: Vec<JobWorkItem>,
        reschedule: bool,
        by_system: bool,
    ) -> Finished {
        let serial = t.get(10, None, id).map_or(0, |j| j.serial);
        t.finished((10, None, id), serial, executing, reschedule, by_system, 0)
    }
    fn item() -> JobWorkItem {
        JobWorkItem::default()
    }
    fn owner(uid: u32) -> Owner {
        Owner {
            package: format!("pkg{uid}"),
            app_id: uid,
            signers: Vec::new(),
        }
    }
    fn persisted(id: i32) -> JobInfo {
        JobInfo {
            job_id: id,
            is_persisted: true,
            ..Default::default()
        }
    }

    /// JobIntentService enqueues the same JobInfo each time: the work piles up on one job (scheduleAsPackage :1814 enqueueWorkLocked).
    #[test]
    fn enqueue_same_job_appends_work() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        let j = t.get(10, None, 7).expect("job");
        assert_eq!(j.work.len(), 2);
        assert_ne!(j.work[0].work_id, j.work[1].work_id);
    }

    /// A different JobInfo under the same id replaces the job; the running item w1 comes first with its delivery count, then the new w2 (stopTrackingJobLocked, then enqueueWorkLocked).
    #[test]
    fn replacement_inherits_work() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        let running = t.dequeue(10, None, 7).expect("running");
        let waiting = t.get(10, None, 7).expect("job").work[0].work_id;
        let old = t.get(10, None, 7).expect("job").serial;
        assert_eq!(
            t.schedule(owner(10), None, info(7, 1), Some(item()), 0, same),
            Some(old)
        );
        t.inherit(10, None, 7, vec![running.clone()]);
        let j = t.get(10, None, 7).expect("job");
        let got: Vec<_> = j
            .work
            .iter()
            .map(|w| (w.work_id, w.delivery_count))
            .collect();
        // ids count up from 1 in enqueue order
        assert_eq!(got, [(running.work_id, 1), (waiting, 0), (3, 0)]);
        assert_eq!(j.info.flags, 1);
        assert_eq!(t.of(10).count(), 1);
    }

    /// A plain schedule replaces too, and the new job inherits the work all the same (cancelJobImplLocked(toCancel, jobStatus) does not look at `work`).
    #[test]
    fn plain_schedule_keeps_work() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        t.schedule(owner(10), None, info(7, 0), None, 0, same);
        let j = t.get(10, None, 7).expect("job");
        assert_eq!(j.work.len(), 1);
        assert_eq!(j.work[0].work_id, 1);
    }

    /// JobIntentService's run: two items dequeued in order with delivery count 1 (JobStatus.dequeueWorkLocked bumps it from 0), then none; the finished one-off job leaves the table.
    #[test]
    fn dequeue_then_finish() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        let a = t.dequeue(10, None, 7).expect("first");
        let b = t.dequeue(10, None, 7).expect("second");
        assert!(a.work_id < b.work_id);
        assert_eq!((a.delivery_count, b.delivery_count), (1, 1));
        assert!(t.dequeue(10, None, 7).is_none());
        assert_eq!(end(&mut t, 7, Vec::new(), false, false), Finished::Done);
        assert!(t.get(10, None, 7).is_none());
        assert_eq!(end(&mut t, 7, Vec::new(), false, false), Finished::Gone);
    }

    /// Uncompleted items go back to the front and the job runs again; rescheduled and periodic jobs stay.
    #[test]
    fn finish_keeps_unfinished_work() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        t.schedule(owner(10), None, info(7, 0), Some(item()), 0, same);
        let a = t.dequeue(10, None, 7).expect("first");
        assert_eq!(
            end(&mut t, 7, vec![a.clone()], false, false),
            Finished::RunAgain
        );
        assert_eq!(t.get(10, None, 7).expect("job").work[0].work_id, a.work_id);
        assert_eq!(
            end(&mut t, 7, Vec::new(), true, false),
            Finished::KeptRescheduled
        );
        let mut periodic = info(8, 0);
        periodic.is_periodic = true;
        t.schedule(owner(10), None, periodic, None, 0, same);
        assert_eq!(
            end(&mut t, 8, Vec::new(), false, false),
            Finished::KeptPeriodic
        );
    }

    /// Keys are (uid, namespace, id): another uid or namespace is a different job, and cancels stay inside the caller's uid.
    #[test]
    fn keys_and_cancel() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, info(1, 0), None, 0, same);
        t.schedule(owner(10), Some("ns"), info(1, 0), None, 0, same);
        t.schedule(owner(11), None, info(1, 0), None, 0, same);
        assert_eq!(t.of(10).count(), 2);
        assert!(!t.cancel(10, None, 2));
        t.cancel_all(10, Some(Some("ns")));
        assert_eq!(t.of(10).count(), 1);
        t.cancel_all(10, None);
        assert_eq!(t.of(10).count(), 0);
        assert_eq!(t.of(11).count(), 1);
    }

    use atl_parcelables::android::net::NetworkRequest;
    use atl_parcelables::codecs::android::net::NetworkCapabilities::{
        NET_CAPABILITY_INTERNET, NET_CAPABILITY_NOT_RESTRICTED, NET_CAPABILITY_NOT_VPN,
        NET_CAPABILITY_VALIDATED, TRANSPORT_ETHERNET, TRANSPORT_WIFI,
    };

    /// Capabilities with `bit_numbers` added to the constructor's defaults (what the Agent of connectivity.rs holds), and the transports given.
    fn caps(bit_numbers: &[u32], transport_numbers: &[u32]) -> NetworkCapabilities {
        NetworkCapabilities {
            capabilities: NetworkCapabilities::new().capabilities | bits(bit_numbers),
            transports: bits(transport_numbers),
            ..NetworkCapabilities::new()
        }
    }

    /// The NetworkRequest of NETWORK_TYPE_ANY (JobInfo.java:1537-1538): INTERNET and VALIDATED added to the request defaults, NOT_VPN and NOT_RESTRICTED removed.
    fn any_network_request() -> NetworkRequest {
        let mut capabilities = NetworkCapabilities::new();
        capabilities.capabilities |= bits(&[NET_CAPABILITY_INTERNET, NET_CAPABILITY_VALIDATED]);
        capabilities.capabilities &=
            !bits(&[NET_CAPABILITY_NOT_VPN, NET_CAPABILITY_NOT_RESTRICTED]);
        NetworkRequest {
            capabilities,
            legacy_type: -1,
            request_id: 0,
            request_type: String::new(),
        }
    }

    /// A default network with validated internet, not suspended, on Wi-Fi (Agent::of for a fully connected Wi-Fi network).
    fn wifi_full() -> NetworkCapabilities {
        caps(
            &[
                NET_CAPABILITY_INTERNET,
                NET_CAPABILITY_VALIDATED,
                NET_CAPABILITY_NOT_SUSPENDED,
            ],
            &[TRANSPORT_WIFI],
        )
    }

    /// NetworkRequest.canBeSatisfiedBy: every requested capability held, NOT_SUSPENDED required (isUsable), no default network is not satisfied.
    #[test]
    fn network_request_needs_its_capabilities_and_a_default_network() {
        let req = any_network_request().capabilities;
        assert!(satisfies(&req, Some(&wifi_full())));
        let unvalidated = caps(
            &[NET_CAPABILITY_INTERNET, NET_CAPABILITY_NOT_SUSPENDED],
            &[TRANSPORT_WIFI],
        );
        assert!(
            !satisfies(&req, Some(&unvalidated)),
            "no VALIDATED: NETWORK_TYPE_ANY waits"
        );
        let suspended = caps(
            &[NET_CAPABILITY_INTERNET, NET_CAPABILITY_VALIDATED],
            &[TRANSPORT_WIFI],
        );
        assert!(
            !satisfies(&req, Some(&suspended)),
            "NOT_SUSPENDED missing (isUsable)"
        );
        assert!(!satisfies(&req, None), "no default network");
    }

    /// satisfiedByTransportTypes (NetworkCapabilities.java:1525): a request naming transports is met by any one of them. The networks are usable (NOT_SUSPENDED), so only the
    /// transport decides; TRANSPORT_CELLULAR is 0 (NetworkCapabilities.java).
    #[test]
    fn requested_transports_match_any_one() {
        let req = caps(&[], &[TRANSPORT_WIFI, TRANSPORT_ETHERNET]);
        let usable = |transport: u32| caps(&[NET_CAPABILITY_NOT_SUSPENDED], &[transport]);
        assert!(satisfies(&req, Some(&usable(TRANSPORT_ETHERNET))));
        assert!(satisfies(&req, Some(&usable(TRANSPORT_WIFI))));
        assert!(
            !satisfies(&req, Some(&usable(0))),
            "cellular: none of the two"
        );
    }

    /// The first unmet constraint decides, with its JobParameters stop reason (6 charging, 7 connectivity); network is judged first.
    #[test]
    fn unmet_names_the_first_constraint_that_fails() {
        let mut both = info(7, 0);
        both.network_request = Some(any_network_request());
        both.constraint_flags = CONSTRAINT_CHARGING;
        let up = Some(Some(wifi_full()));
        let down = Some(None);
        let c = |network: Option<Option<NetworkCapabilities>>, charging| Conditions {
            network,
            charging,
        };
        assert_eq!(unmet(&both, &c(up.clone(), Some(true))), None, "both hold");
        assert_eq!(
            unmet(&both, &c(up.clone(), Some(false))),
            Some(("charging", 6)),
            "charging lost"
        );
        assert_eq!(
            unmet(&both, &c(down.clone(), Some(true))),
            Some(("network", 7)),
            "connectivity lost"
        );
        assert_eq!(
            unmet(&both, &c(down, Some(false))),
            Some(("network", 7)),
            "both lost: network first"
        );
    }

    /// Undeclared inputs judge nothing: the job is ready and the constraint is counted as ignored; declared inputs are judged and not counted.
    #[test]
    fn undeclared_inputs_are_ignored_and_declared_ones_are_judged() {
        let mut job = info(7, 0);
        job.network_request = Some(any_network_request());
        job.constraint_flags = CONSTRAINT_CHARGING;
        let none = Conditions::default();
        assert_eq!(unmet(&job, &none), None);
        assert_eq!(
            ignored_constraints(&job, &none),
            vec!["charging", "network"]
        );
        let declared = Conditions {
            network: Some(Some(wifi_full())),
            charging: Some(true),
        };
        assert!(ignored_constraints(&job, &declared).is_empty());
    }

    /// Stable charging is an input, not an event: a run holds while it says so, and its loss is the unmet decision the stop path takes (reason 6).
    #[test]
    fn charging_loss_is_the_unmet_decision_of_a_running_job() {
        let mut job = info(7, 0);
        job.constraint_flags = CONSTRAINT_CHARGING;
        let mut c = Conditions {
            network: None,
            charging: Some(true),
        };
        assert_eq!(unmet(&job, &c), None, "stable charging: the run holds");
        c.charging = Some(false);
        assert_eq!(unmet(&job, &c), Some(("charging", 6)), "noncharging: stop");
    }

    fn delayed(id: i32, latency: i64) -> JobInfo {
        JobInfo {
            job_id: id,
            has_early_constraint: true,
            min_latency_millis: latency,
            ..Default::default()
        }
    }

    fn ready(t: &JobTable, id: i32, now: i64) -> bool {
        t.get(10, None, id)
            .is_some_and(|j| held(j, &Conditions::default(), now).is_none())
    }

    /// Latency 5 s from 0: not ready at 4999. Scheduled again at 3 s, the window moves to 8 s. A cancelled job leaves nothing to wake for.
    #[test]
    fn latency_holds_replaces_and_cancels() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, delayed(7, 5_000), None, 0, same);
        assert!(!ready(&t, 7, 4_999));
        assert!(ready(&t, 7, 5_000));
        t.schedule(owner(10), None, delayed(7, 5_000), None, 3_000, same);
        assert!(!ready(&t, 7, 7_999));
        assert!(ready(&t, 7, 8_000));
        assert_eq!(t.next_wake(3_000), Some(8_000));
        t.cancel(10, None, 7);
        assert_eq!(t.next_wake(3_000), None);
        t.schedule(owner(10), None, delayed(7, 5_000), None, 0, same);
        t.cancel_all(10, None);
        assert_eq!(t.next_wake(0), None);
    }

    /// A job that schedules itself from its run: the old run's end leaves the new instance, which runs once per latency.
    #[test]
    fn self_rescheduling_job_runs_once_per_latency() {
        let mut t = JobTable::default();
        t.schedule(owner(10), None, delayed(7, 5_000), None, 0, same);
        for start in [5_000, 10_000, 15_000] {
            assert!(!ready(&t, 7, start - 1));
            assert!(ready(&t, 7, start));
            let running = t.get(10, None, 7).expect("job").serial;
            t.schedule(owner(10), None, delayed(7, 5_000), None, start, same);
            assert_eq!(
                t.finished((10, None, 7), running, Vec::new(), false, false, start),
                Finished::Gone
            );
        }
        assert_eq!(t.next_wake(15_000), Some(20_000));
    }

    /// A passed override deadline runs a job whose constraint is unmet.
    #[test]
    fn deadline_overrides_constraints() {
        let mut job = delayed(7, 5_000);
        job.constraint_flags = CONSTRAINT_CHARGING;
        job.has_late_constraint = true;
        job.max_execution_delay_millis = 20_000;
        let mut t = JobTable::default();
        t.schedule(owner(10), None, job, None, 0, same);
        let c = Conditions {
            network: None,
            charging: Some(false),
        };
        let j = t.get(10, None, 7).expect("job");
        assert_eq!(held(j, &c, 4_999), Some(Hold::Delay));
        assert_eq!(held(j, &c, 19_999), Some(Hold::Constraint("charging", 6)));
        assert_eq!(held(j, &c, 20_000), None);
    }

    /// The app's reschedule waits the default 30 s back-off (JobInfo's initial 30 s, linear policy 0); one system stop does not delay.
    #[test]
    fn reschedule_waits_its_back_off() {
        let mut job = info(7, 0);
        job.initial_backoff_millis = 30_000;
        let mut t = JobTable::default();
        t.schedule(owner(10), None, job, None, 0, same);
        assert_eq!(
            end(&mut t, 7, Vec::new(), true, true),
            Finished::KeptRescheduled
        );
        assert!(ready(&t, 7, 0));
        assert_eq!(
            end(&mut t, 7, Vec::new(), true, false),
            Finished::KeptRescheduled
        );
        assert!(!ready(&t, 7, 29_999));
        assert!(ready(&t, 7, 30_000));
    }

    /// The store holds the persisted jobs only, with their owner and pending work; its JSON reads back equal.
    #[test]
    fn snapshot_holds_persisted_jobs_and_round_trips() {
        let mut st = State::default();
        st.table
            .schedule(owner(10), None, persisted(1), Some(item()), 0, same);
        st.table
            .schedule(owner(10), None, info(2, 0), None, 0, same);
        let snap = StoredJobs::of(&st);
        assert_eq!(snap.jobs.len(), 1, "the unpersisted job is not stored");
        assert_eq!((snap.jobs[0].app_id, snap.jobs[0].work.len()), (10, 1));
        let text = serde_json::to_string(&snap).expect("json");
        assert_eq!(
            serde_json::from_str::<StoredJobs>(&text).expect("read"),
            snap
        );
    }

    /// A restored job takes its key (a taken key refuses it), and the next work id continues past the restored ones.
    #[test]
    fn restore_refuses_a_taken_key_and_continues_work_ids() {
        let mut t = JobTable::default();
        let mut w = item();
        w.work_id = 41;
        let job = Job {
            uid: 10,
            namespace: None,
            info: info(7, 0),
            work: vec![w],
            timing: Timing::default(),
            serial: 0,
            owner: owner(10),
        };
        assert!(t.restore(job.clone()));
        assert!(!t.restore(job), "the key is taken");
        t.schedule(owner(10), None, info(8, 0), Some(item()), 0, same);
        assert_eq!(t.get(10, None, 8).expect("job").work[0].work_id, 42);
    }

    /// A version 1 document by hand: the armed job has no window (due at once), the disarmed one a window that never opens. Another version is refused.
    #[test]
    fn version_1_store_is_converted_and_unknown_refused() {
        let file = std::env::temp_dir().join(format!("atl-jobs-v1-{}.json", std::process::id()));
        let job = |id: u32, armed: bool| {
            format!(
                r#"{{"package":"p","app_id":{id},"signers":[],"namespace":null,"armed":{armed},"info":[1],"work":[[2]]}}"#
            )
        };
        let jobs = format!("[{},{}]", job(10, true), job(11, false));
        std::fs::write(&file, format!(r#"{{"version":1,"jobs":{jobs}}}"#)).expect("write");
        let read = read_store(&file).expect("version 1 reads");
        let windows: Vec<_> = read
            .jobs
            .iter()
            .map(|j| (j.app_id, j.earliest, j.latest, j.work.len()))
            .collect();
        assert_eq!(
            windows,
            [(10, None, None, 1), (11, Some(i64::MAX), None, 1)]
        );
        std::fs::write(&file, format!(r#"{{"version":3,"jobs":{jobs}}}"#)).expect("write");
        assert!(read_store(&file).is_none());
        std::fs::remove_file(&file).expect("remove");
    }

    /// Bytes that are no JobInfo parcel refuse at the read, so a store entry that does not decode is refused, not restored.
    #[test]
    fn undecodable_store_bytes_are_refused() {
        assert!(from_wire::<JobInfo>(&[1, 2, 3]).is_err());
    }
}
