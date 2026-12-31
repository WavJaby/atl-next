// SPDX-License-Identifier: AGPL-3.0-or-later
//! The process-control protocol (maintainer D1, 2026-11-03): the system services start and kill app processes through the host (atld, which owns the broker) over one SEQPACKET connection, one JSON message per packet.
//! Every message is an [`Envelope`] carrying the id of its call, so calls may overlap and replies may overtake each other: [`Client`] matches replies to calls, [`serve_lanes`] answers them.
//! `Start` is where ProcessList.startProcessLocked ends (Process.start's arguments reduced to what the broker's sandbox needs); `Kill` is Process.killProcess of a process it started. The server refuses to kill pids it did not start.
//! `Notify` / `Withdraw` carry the notification service's display requests: the services have no session bus, so atld shows them on the desktop.
//! `LauncherEntries` / `LauncherSync` carry the installed apps' launcher activities the same way: atld alone writes the desktop's entries.
//! Only the services hold the client end (the broker passes it as their stdin, [`crate::Spawn::stdin`]): an app has no way to ask for a start or a kill.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;

use rustix::net::{RecvFlags, SendFlags, Shutdown, recv, send, shutdown};
use serde::{Deserialize, Serialize};

/// The largest message either side accepts. A start request is a few hundred bytes (names and a short argument list); `recv` reports a longer packet as an error rather than truncating it.
pub const MAX_MESSAGE: usize = 64 * 1024;

/// An `Error` reply's frame around its text: the envelope at its widest id, and the message key.
const ERROR_FRAME: usize = r#"{"id":18446744073709551615,"status":"error","message":""}"#.len();
/// The longest JSON escape of one text byte: a control character is `\u00XX`.
const ESCAPE_MAX: usize = r#"\u0000"#.len();
/// The most text an `Error` reply carries ([`keep_tail`]): at the longest escape per byte it still fits a packet.
pub const MAX_ERROR_TEXT: usize = (MAX_MESSAGE - ERROR_FRAME) / ESCAPE_MAX;

/// `text` if it fits `room` bytes, else its end that does, behind a marker naming the bytes cut. The end is kept: an installer's stderr ends with its failure.
pub fn keep_tail(text: &str, room: usize) -> String {
    if text.len() <= room {
        return text.to_owned();
    }
    // the widest marker this text can need (a cut of all of it) comes off the room first
    let reserve = format!("[{} bytes cut] ", text.len()).len();
    let mut start = text.len() - room.saturating_sub(reserve);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[{start} bytes cut] {}", &text[start..])
}

/// What to start: the arguments Process.start passes the zygote for an app (ZygoteProcess.startViaZygote), reduced to what the sandbox needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    /// The process's uid (and gid, as in the sandbox's user namespace map).
    pub uid: u32,
    /// ProcessRecord.processName; names the process's log.
    pub process_name: String,
    /// The package the process belongs to (its data directory).
    pub package: String,
    /// The app's target SDK (zygote's `--target-sdk-version`).
    pub target_sdk: i32,
    /// The compat changes the app runs without (zygote's `--disabled-compat-changes`).
    pub disabled_compat_changes: Vec<i64>,
    /// A privileged app, its shared user's other members included (SELinuxMMAC.getSeInfo's `:privapp`): selects its SELinux domain.
    pub privileged: bool,
    /// The class run as `main` (zygote's `entryPoint`: android.app.ActivityThread).
    pub entry_point: String,
    /// Its arguments (`seq=<startSeq>`).
    pub args: Vec<String>,
    /// The package's instruction set (arches.toml row key), from ApplicationInfo.primaryCpuAbi: zygote's `--instruction-set`, as ProcessList passes it.
    pub instruction_set: String,
    /// What the package's install-time grants give the sandbox ([`crate::rights_of`]): ProcessList's gids, which PackageManager derives from the grants.
    pub rights: Vec<crate::Right>,
    /// Started for no activity and no instrumentation: not the foreground app.
    pub background: bool,
    /// The package's ApplicationInfo.category and .flags: whether it is a game (atld `--cas16 auto`).
    pub category: i32,
    pub flags: i32,
}

/// One message on the wire: a request or a reply, with the id of the call it belongs to. The body's fields sit beside `id`: `{"id":5,"op":"kill","pid":5}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub id: u64,
    #[serde(flatten)]
    pub body: T,
}

/// Session `session`'s staging dir below /data/app (PackageInstallerService.buildTmpSessionDir): atld stages a `--package` session there, the services an app's.
pub fn staging_name(session: u32) -> String {
    format!("vmdl{session}.tmp")
}

/// The groups of `android.os.Process.setProcessGroup` atld weighs apart (THREAD_GROUP_DEFAULT and THREAD_GROUP_BACKGROUND).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessGroup {
    Default,
    Background,
}

/// `Install` / `Commit` are the installd half of an install (PackageInstallerSession staging + installd): the services own the package list and ask the host for file work only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Start(StartRequest),
    Kill {
        pid: i32,
    },
    /// The pid a started process (`pid`, its tag) has in its own sandbox, as it numbers itself ([`crate::program_pid`]): the services answer an app's own pid in the app's numbering. Answered
    /// [`Response::ProgramPid`].
    ProgramPid {
        pid: i32,
    },
    /// Stage session `session`'s files under their session names (the source file names, as `pm install-multiple` writes them: PackageManagerShellCommand.doWriteSplits) in `/data/app/vmdl<session>.tmp`
    /// and run the installer over it (parse + native-library copy). A session atld holds no files for is an app's: the services staged it there. Answered [`Response::Staged`]; a failed installer run
    /// removes the staging dir and answers its stderr, or [`Response::Refused`] for the parser's verdict.
    Install {
        session: u32,
    },
    /// PackageInstallerSession.validateApkInstallLocked's inherit step for a MODE_INHERIT_EXISTING session `session` (an app's: the services staged its files in `/data/app/vmdl<session>.tmp`),
    /// run before its `Install`: the files of installed package `package` (`apps/<package>/apk`) that the session neither replaces (a staged split of the same name; a staged base replaces the base)
    /// nor removes (a `<split>.removed` marker, consumed here) are linked into the staging dir, so the installer parses the whole package. Answered [`Response::Inherited`]; a package that
    /// is not installed, a staged split twice, or a removed split the package lacks is [`Response::Refused`] (INSTALL_FAILED_INVALID_APK).
    Inherit {
        session: u32,
        package: String,
    },
    /// Compile staged session `session`'s code ahead into its staging dir's `oat/` (AOSP's install-time dexopt; atl-artd), before the services freeze the package and send [`Request::Commit`]: the commit swaps code and
    /// compiled files together. The files are still under their session names; `names` says what each becomes. A failed or timed-out compile is no error: no `oat/` is left and the install goes on. A new reference
    /// profile is committed by the `Commit`, after the swap. Answered [`Response::Dexopted`].
    Dexopt {
        session: u32,
        package: String,
        names: Vec<StagedName>,
        plan: atl_services_types::dexopt::Plan,
    },
    /// Rename each staged file to the name its parsed split gives (`names`: PackageInstallerSession's uniform naming, ApkLiteParseUtils.splitNameToFileName), then the staged dir to
    /// `/data/app/<package>`, and create the package's data dirs (installd createAppData): the services decoded the frames and accepted them. `names` covers every staged file once.
    /// `uid` (the package's uid, chosen by the services after the parse) must be above the installer's own ([`crate::INSTALLER_UID`]).
    Commit {
        session: u32,
        package: String,
        uid: u32,
        names: Vec<StagedName>,
    },
    /// Drop staged session `session` after the services refused it (a refusal before its `Commit`): its staged entry goes, and its staging dir with it (a session parsed in place keeps the
    /// installed code). `refusal`: the install result (`CODE: message`, e.g. a downgrade naming both versionCodes); atld logs it for the user. Answered [`Response::Abandoned`]; a session
    /// atld does not hold is an `Error`. An installer op: the staging dir is file work, on the lane like the session's install.
    Abandon {
        session: u32,
        refusal: String,
    },
    /// PMS's boot scan of package dirs (Android paths): preinstalled ones of atl-services-types `system_packages::scan` (e.g. `/product/app/Fixture`), or `/data/app/<name>` of an installed package. An
    /// installer parses each where it lies (no staging, no native-library copy), several at once (AOSP ParallelPackageParser). No uid yet: PMS assigns the appId only to a package the scan accepts.
    /// Answered [`Response::Scanned`], one end per dir in this order.
    ScanMany {
        dirs: Vec<String>,
    },
    /// installd's rmPackageDir: the code of /data package `package` (`apps/<package>/apk`) goes; its data dirs stay (installd destroyAppData is a separate request). The services
    /// send it at boot only: a system copy that supersedes the /data update, or a /data copy a system package disables. Answered [`Response::CodeRemoved`].
    RemoveCode {
        package: String,
    },
    /// installd clearAppData with FLAG_CLEAR_CODE_CACHE_ONLY (CE + DE): the contents of `package`'s `code_cache` dirs go, the dirs stay. The services send it at boot only, for every
    /// package, when the partitions' fingerprint changed (PMS's upgrade). Answered [`Response::CodeCacheCleared`].
    ClearCodeCache {
        package: String,
    },
    /// The services accepted scan `dir` as `package`: create its data dirs (installd createAppData, as for any package) and let start requests name it. Answered [`Response::Committed`].
    ScanCommit {
        dir: String,
        package: String,
        uid: u32,
    },
    /// Show `package`'s notification `key` (the StatusBarNotification key) on the desktop, replacing the key's earlier one (notifications plan N2: the sandboxed services have no session bus,
    /// atld posts on the app's behalf). Answered [`Response::Notified`].
    Notify {
        package: String,
        key: String,
        content: NotificationContent,
    },
    /// Remove notification `key` from the desktop. Answered [`Response::Withdrawn`].
    Withdraw {
        key: String,
    },
    /// `package`'s launcher activities now (LauncherApps' activity list: MAIN + LAUNCHER, enabled, in resolve order; empty = no entry). atld writes the desktop entries from them;
    /// their icons it reads from the services' icon store ([`launcher_icon_file`]). Answered [`Response::Noted`].
    LauncherEntries {
        package: String,
        /// ApplicationInfo.category and .flags: the entry's menu category (FLAG_IS_GAME)
        category: i32,
        flags: i32,
        entries: Vec<LauncherActivityEntry>,
    },
    /// Every package with launcher entries, after the boot's [`Request::LauncherEntries`]: the data root's entries of any other package go. Answered [`Response::Noted`].
    LauncherSync {
        packages: Vec<String>,
    },
    /// The installed /data packages the idle compile works on, as the package tables have them now: `replace` starts the list anew (a long one comes in several messages, the protocol's packet limit).
    /// atld compiles them while nothing is in use. Answered [`Response::Noted`].
    DexoptQueue {
        replace: bool,
        packages: Vec<atl_services_types::dexopt::QueueEntry>,
    },
    /// `Process.setProcessGroup`: the CPU weight of the cgroup leaf of a process atld started, by host pid. Answered [`Response::Noted`], also where `cpu` is not delegated (nothing changes then).
    SetProcessGroup {
        pid: i32,
        group: ProcessGroup,
    },
    /// What the services hold in use now (a window, a foreground service, an install, an instrumentation run), named for `status`; None: nothing. Sent when the answer changes, first once their boot is over.
    /// The host's idle clock runs while it is None (atld `--idle-exit`). Answered [`Response::Noted`].
    Use {
        holder: Option<String>,
    },
    /// The host's default network now, read outside the sandbox (atld watches it there: GIO's verdict, the kernel's events and the desktop's proxy setting need the host). Answered [`Response::Network`]. The services ask once at start, then wait on [`Request::NetworkChange`].
    Network,
    /// The host's default network once it is not `seen` (a [`Response::Network`] value): answered [`Response::Network`], at once when it already differs. Blocks until then, on its own lane ([`Lane::Network`]); the services keep one call in flight. An error answer ends the watch: the run is ending.
    NetworkChange {
        seen: Option<String>,
    },
    /// The desktop's colour scheme once it is not `seen_dark` (dark or light; no preference is light): answered [`Response::Night`] when atld sees a change from `seen_dark`, at once when it already differs.
    /// Blocks until then, on its own lane ([`Lane::Night`]); the services keep one call in flight. An error answer ends the watch: the run is ending, or the desktop's scheme is not followed.
    NightChange {
        seen_dark: bool,
    },
    /// The desktop's monitors once they are not `seen`, each in DisplayModel's `WxH@hz,dpi,rotation` form (atld `--desktop-monitor` names them at the start): answered [`Response::Monitors`], at once when they already differ.
    /// Blocks until then, on its own lane ([`Lane::Monitors`]); the services keep one call in flight. An error answer ends the watch: the run is ending, or the desktop's monitors are not followed.
    MonitorsChange {
        seen: Vec<String>,
    },
    /// The data root filesystem size and free space (statvfs; StorageStatsManager getTotalBytes / getFreeBytes). Answered [`Response::DiskSpace`].
    DiskSpace,
    /// The run's CPU, RAM, VRAM and GPU use as the app of process `pid` sees it, for its debug overlay. Answered [`Response::Usage`].
    Usage {
        pid: i32,
    },
    /// installd getAppSize over `packages`, summed. Answered [`Response::Sizes`].
    AppSize {
        packages: Vec<SizedPackage>,
    },
    /// installd getUserSize: every package dir of the data root. Answered [`Response::Sizes`].
    UserSize,
}

/// One launcher activity of a [`Request::LauncherEntries`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherActivityEntry {
    /// the activity's (or alias's) class name
    pub activity: String,
    /// the label in the default configuration
    pub label: String,
    /// BCP-47 tag -> label, the locales whose label differs from `label`
    pub labels: BTreeMap<String, String>,
}

/// The services' icon store below their `--system-dir`: `<package>/<activity>.png`, written by the services from the installer's frames, read by atld.
pub const LAUNCHER_ICON_DIR: &str = "launcher_icons";

/// The store's file of `activity` of `package`, below [`LAUNCHER_ICON_DIR`]. None for names that are no file name: both come from an APK, and atld reads this path outside the services' sandbox.
pub fn launcher_icon_file(package: &str, activity: &str) -> Option<PathBuf> {
    let plain =
        !activity.is_empty() && !activity.starts_with('.') && !activity.contains(['/', '\0']);
    (atl_android_paths::valid_package_name(package) && plain)
        .then(|| PathBuf::from(package).join(format!("{activity}.png")))
}

/// One package of an [`Request::AppSize`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizedPackage {
    pub package: String,
    /// false for a system copy: code in the system image is not counted
    pub code: bool,
}

/// installd PackageStats in its manual (no quota) mode, bytes: allocated blocks, except `apk`, `lib`, `dm` (StorageStatsService.computeAppStatsByDataTypes: file lengths in the code dirs).
/// `data` includes `cache`, `external_data` includes `external_cache`; `obb` is PackageStats.externalCodeSize.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSizes {
    pub code: u64,
    pub data: u64,
    pub cache: u64,
    pub obb: u64,
    pub external_data: u64,
    pub external_cache: u64,
    pub apk: u64,
    pub lib: u64,
    pub dm: u64,
}

/// The thread a request is answered on ([`serve_lanes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// the serving thread itself, in arrival order
    Inline,
    /// the installer lane
    Installer,
    /// the night lane: the one request that blocks for as long as the desktop's scheme stays as it was
    Night,
    /// the network lane: the one request that blocks for as long as the host's default network stays as it was
    Network,
    /// the monitors lane: the one request that blocks for as long as the desktop's monitors stay as they were
    Monitors,
}

impl Request {
    /// Where atld answers this request. An installer op (installd's file work: staging, the installer run, renames, data dirs) goes to the installer lane, one at a time in arrival order.
    /// One lane is the bound: AOSP commits install sessions on one installer thread (PackageInstallerService.mInstallThread); boot scans are not measured for width (P7 decides).
    /// [`Request::NightChange`], [`Request::NetworkChange`] and [`Request::MonitorsChange`] wait on a lane each, so that neither the other requests nor the installer queue wait for a desktop or network change.
    /// Exhaustive on purpose: a new request chooses its lane here.
    pub fn lane(&self) -> Lane {
        match self {
            Request::Install { .. }
            | Request::Inherit { .. }
            | Request::ScanMany { .. }
            | Request::Commit { .. }
            | Request::Dexopt { .. }
            | Request::ScanCommit { .. }
            | Request::RemoveCode { .. }
            | Request::ClearCodeCache { .. }
            | Request::AppSize { .. }
            | Request::UserSize
            | Request::Abandon { .. } => Lane::Installer,
            Request::NightChange { .. } => Lane::Night,
            Request::NetworkChange { .. } => Lane::Network,
            Request::MonitorsChange { .. } => Lane::Monitors,
            Request::Start(_)
            | Request::Kill { .. }
            | Request::ProgramPid { .. }
            | Request::SetProcessGroup { .. }
            | Request::Notify { .. }
            | Request::Withdraw { .. }
            | Request::LauncherEntries { .. }
            | Request::LauncherSync { .. }
            | Request::DexoptQueue { .. }
            | Request::Use { .. }
            | Request::Network
            | Request::DiskSpace
            | Request::Usage { .. } => Lane::Inline,
        }
    }
}

/// A notification's desktop form, mapped from Android's by the services (notifications plan N4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationContent {
    pub summary: String,
    pub body: String,
    pub urgency: NotificationUrgency,
    /// stays until withdrawn (ongoing / no-clear)
    pub resident: bool,
    /// no sound for this post
    pub silent: bool,
}

/// The urgencies Android's importances map to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationUrgency {
    Low,
    Normal,
}

/// What became of a [`Request::Notify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyOutcome {
    /// a new notification is on the desktop
    Shown,
    /// the key's earlier one was replaced
    Updated,
    /// no notification service: nothing was shown
    NoService,
}

/// One staged file's rename at commit: `staged` (its session name) -> `name` (`base.apk` or `split_<split name>.apk`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedName {
    pub staged: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    /// The process runs; `pid` is the tag binderd reports as its calling pid (what attachApplication sees).
    Started {
        pid: i32,
    },
    /// The sandbox was killed.
    Killed,
    /// The process's pid in its own sandbox.
    ProgramPid {
        pid: i32,
    },
    /// The installer ran: its frames (atl-services-types installer_output) at `frames`, a host path the services read.
    Staged {
        frames: String,
    },
    /// The installer refused the package: its parse verdict (installer_end.rs). A scan skips it, as PMS skips a package that fails to parse; any other failed end is `Error`.
    Refused {
        message: String,
    },
    /// [`Request::ScanMany`]'s ends, in the request's order ([`scanned`]).
    Scanned {
        ends: Vec<ScanEnd>,
    },
    /// The installed package's files are in the staging dir ([`Request::Inherit`]).
    Inherited,
    /// The package is in place.
    Committed,
    /// [`Request::Dexopt`] is over, compiled or not.
    Dexopted,
    /// The refused session's staged entry is gone ([`Request::Abandon`]).
    Abandoned,
    /// The /data package's code is gone ([`Request::RemoveCode`]); absent code is not an error.
    CodeRemoved,
    /// The package's code caches are empty ([`Request::ClearCodeCache`]); an absent dir is not an error.
    CodeCacheCleared,
    /// The notification's fate.
    Notified {
        outcome: NotifyOutcome,
    },
    /// The notification is gone; `shown`: one of it was on the desktop.
    Withdrawn {
        shown: bool,
    },
    /// A report the host took (no answer of its own).
    Noted,
    /// The host's default network as `DefaultNetwork::to_arg` writes it (one JSON object); None = no default route.
    Network {
        network: Option<String>,
    },
    /// The desktop prefers dark now ([`Request::NightChange`]).
    Night {
        dark: bool,
    },
    /// The desktop's monitors now ([`Request::MonitorsChange`]).
    Monitors {
        monitors: Vec<String>,
    },
    /// Bytes of the data root filesystem: its size, and what an unprivileged writer can still use.
    DiskSpace {
        total: u64,
        free: u64,
    },
    Sizes {
        sizes: AppSizes,
    },
    /// atl-services-types `usage::Report` as JSON; `null` before the first reading.
    Usage {
        report: String,
    },
    Error {
        message: String,
    },
}

/// One dir's end of a [`Request::ScanMany`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "end")]
pub enum ScanEnd {
    /// As [`Response::Staged`].
    Staged { frames: String },
    /// As [`Response::Refused`].
    Refused { message: String },
    /// As [`Response::Error`].
    Failed { message: String },
}

/// The most dirs one [`Request::ScanMany`] names: its reply must fit a packet, so a longer scan goes in several.
pub const SCAN_BATCH: usize = 128;

/// The reply carrying `ends`. Over a packet, every message keeps its tail within an equal share of what the rest leaves.
pub fn scanned(mut ends: Vec<ScanEnd>) -> Response {
    // the error frame is longer than the envelope's own
    let size = |ends: &[ScanEnd]| {
        serde_json::to_vec(&Response::Scanned {
            ends: ends.to_vec(),
        })
        .map_or(usize::MAX, |b| b.len().saturating_add(ERROR_FRAME))
    };
    if size(&ends) > MAX_MESSAGE {
        let texts: Vec<String> = ends
            .iter_mut()
            .filter_map(|e| match e {
                ScanEnd::Refused { message } | ScanEnd::Failed { message } => {
                    Some(std::mem::take(message))
                }
                ScanEnd::Staged { .. } => None,
            })
            .collect();
        let room = MAX_MESSAGE.saturating_sub(size(&ends)) / ESCAPE_MAX / texts.len().max(1);
        let slots = ends.iter_mut().filter_map(|e| match e {
            ScanEnd::Refused { message } | ScanEnd::Failed { message } => Some(message),
            ScanEnd::Staged { .. } => None,
        });
        for (slot, text) in slots.zip(&texts) {
            *slot = keep_tail(text, room);
        }
    }
    Response::Scanned { ends }
}

fn encode<T: Serialize>(m: &T) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(m).map_err(io::Error::other)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(io::Error::other(format!(
            "control message of {} bytes (limit {MAX_MESSAGE})",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// The next message, `None` at end of connection.
fn read<T: for<'de> Deserialize<'de>>(fd: impl AsFd) -> io::Result<Option<T>> {
    // one byte more than the limit tells a longer packet from one of exactly the limit
    let mut buf = vec![0u8; MAX_MESSAGE + 1];
    let n = recv(fd, &mut buf, RecvFlags::empty())?.0;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_MESSAGE {
        return Err(io::Error::other(format!(
            "control message over {MAX_MESSAGE} bytes"
        )));
    }
    serde_json::from_slice(&buf[..n])
        .map(Some)
        .map_err(io::Error::other)
}

fn write<T: Serialize>(fd: impl AsFd, m: &T) -> io::Result<()> {
    send_packet(fd, &encode(m)?)
}

/// One packet, whole or not at all (SEQPACKET).
fn send_packet(fd: impl AsFd, bytes: &[u8]) -> io::Result<()> {
    let sent = send(fd, bytes, SendFlags::empty())?;
    if sent != bytes.len() {
        return Err(io::Error::other("short write on a SEQPACKET socket"));
    }
    Ok(())
}

/// Sends the reply to call `id`. A reply the packet cannot carry becomes an `Error` that says so: its caller fails at once instead of waiting. A failed send is the connection's end.
fn reply(fd: impl AsFd, id: u64, body: &Response) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Envelope { id, body }).map_err(io::Error::other)?;
    if bytes.len() <= MAX_MESSAGE {
        return send_packet(fd, &bytes);
    }
    let note = Response::Error {
        message: format!(
            "reply of {} bytes over the {MAX_MESSAGE}-byte control limit: not sent",
            bytes.len()
        ),
    };
    write(fd, &Envelope { id, body: &note })
}

/// The client's waiters: each unanswered call's reply slot, and why the connection ended once it has.
#[derive(Default)]
struct Waiting {
    calls: HashMap<u64, mpsc::Sender<io::Result<Response>>>,
    closed: Option<String>,
}

/// Locks the waiter table; a poisoned lock still holds valid state (a panic in another caller).
fn lock(m: &Mutex<Waiting>) -> MutexGuard<'_, Waiting> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ended(why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("control connection ended: {why}"),
    )
}

/// The client end, shared by threads. A call takes an id and waits for the reply with that id; a reader thread routes replies by id, so a slow call never holds up another, and replies may overtake each other.
/// When the connection ends, or a reply matches no call, the connection is shut down and every waiter fails with the reason. A later call fails at once: `UnexpectedEof`, or the write's error (BrokenPipe) when it raced the shutdown. Nothing waits on a dead connection.
pub struct Client {
    fd: Arc<OwnedFd>,
    waiting: Arc<Mutex<Waiting>>,
    next_id: AtomicU64,
}

impl Client {
    /// Takes the connection and starts its reader thread.
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        let fd = Arc::new(fd);
        let waiting = Arc::new(Mutex::new(Waiting::default()));
        let (reader_fd, reader_waiting) = (Arc::clone(&fd), Arc::clone(&waiting));
        thread::Builder::new()
            .name("control-replies".into())
            .spawn(move || route_replies(&reader_fd, &reader_waiting))?;
        Ok(Client {
            fd,
            waiting,
            next_id: AtomicU64::new(1),
        })
    }

    /// Sends `request` and waits for its reply. Fails when the connection has ended or the request could not be sent.
    pub fn call(&self, request: &Request) -> io::Result<Response> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (slot, answer) = mpsc::channel();
        {
            let mut w = lock(&self.waiting);
            if let Some(why) = &w.closed {
                return Err(ended(why));
            }
            w.calls.insert(id, slot);
        }
        // SEQPACKET sends are whole messages: concurrent callers need no lock around the write
        if let Err(e) = write(&*self.fd, &Envelope { id, body: request }) {
            lock(&self.waiting).calls.remove(&id);
            return Err(e);
        }
        // the reader answers every waiter before it ends ([`ReaderEnd`]): no slot is dropped unanswered
        answer.recv().expect("the reader answers every waiter")
    }
}

impl Drop for Client {
    // the reader's read ends and the server sees the end: both threads go
    fn drop(&mut self) {
        let _ = shutdown(&*self.fd, Shutdown::Both);
    }
}

/// The reader's exit: shuts the connection and fails every waiter with the reason. A drop guard, so a panic in the reader fails them too.
struct ReaderEnd<'a> {
    fd: &'a OwnedFd,
    waiting: &'a Mutex<Waiting>,
    why: String,
}

impl Drop for ReaderEnd<'_> {
    fn drop(&mut self) {
        let _ = shutdown(self.fd, Shutdown::Both);
        let mut w = lock(self.waiting);
        for slot in w.calls.drain().map(|(_, slot)| slot) {
            let _ = slot.send(Err(ended(&self.why)));
        }
        w.closed = Some(std::mem::take(&mut self.why));
    }
}

/// Routes each reply to the call with its id until the connection ends; then every waiter fails ([`ReaderEnd`]).
fn route_replies(fd: &OwnedFd, waiting: &Mutex<Waiting>) {
    let mut end = ReaderEnd {
        fd,
        waiting,
        why: "the reader panicked".to_owned(),
    };
    end.why = loop {
        match read::<Envelope<Response>>(fd) {
            Ok(Some(Envelope { id, body })) => {
                let slot = lock(waiting).calls.remove(&id);
                match slot {
                    // a caller that went away takes its reply with it
                    Some(slot) => {
                        let _ = slot.send(Ok(body));
                    }
                    None => break format!("reply {id} matches no call"),
                }
            }
            Ok(None) => break "end of connection".to_owned(),
            Err(e) => break e.to_string(),
        }
    };
}

/// Answers the connection until the client ends it. A request goes by its [`Request::lane`]: an installer op to `installer`, [`Request::NightChange`] to `night`, [`Request::NetworkChange`] to `network` and [`Request::MonitorsChange`] to `monitors`, each on one lane thread, one request at a time in arrival order;
/// every other request to `inline`, on this thread, in arrival order. Each answer carries its request's id, so answers may overtake one another.
/// The connection ends with this function, on any exit (an error or a panic on either thread included), before the lanes are joined: every waiter fails at once, not after a lane's current item.
/// A lane stops at its first failed reply, so its queue is dropped once the connection has ended: nobody reads those replies. Returns the first error: a lane's (a panic or a failed send), else the serving side's.
/// A lane's queue is unbounded: each queued request is one a services thread is blocked on ([`Client::call`] waits for its reply), so a queue holds at most the services' concurrent callers.
pub fn serve_lanes(
    fd: OwnedFd,
    mut inline: impl FnMut(Request) -> Response,
    installer: impl FnMut(Request) -> Response + Send,
    night: impl FnMut(Request) -> Response + Send,
    network: impl FnMut(Request) -> Response + Send,
    monitors: impl FnMut(Request) -> Response + Send,
) -> io::Result<()> {
    let fd = Arc::new(fd);
    let (installer_tx, installer_rx) = mpsc::channel::<(u64, Request)>();
    let (night_tx, night_rx) = mpsc::channel::<(u64, Request)>();
    let (network_tx, network_rx) = mpsc::channel::<(u64, Request)>();
    let (monitors_tx, monitors_rx) = mpsc::channel::<(u64, Request)>();
    // scoped: a lane borrows what its closure borrows, and the same closure may serve several lanes
    thread::scope(|s| {
        let installer_lane = lane_thread(s, "control-installer", &fd, installer_rx, installer)?;
        let night_lane = lane_thread(s, "control-night", &fd, night_rx, night)?;
        let network_lane = lane_thread(s, "control-network", &fd, network_rx, network)?;
        let monitors_lane = lane_thread(s, "control-monitors", &fd, monitors_rx, monitors)?;
        let result = {
            let _end = EndConnection(Arc::clone(&fd));
            loop {
                let (id, request) = match read::<Envelope<Request>>(&*fd) {
                    Ok(Some(Envelope { id, body })) => (id, body),
                    Ok(None) => break Ok(()),
                    Err(e) => break Err(e),
                };
                let lane = match request.lane() {
                    Lane::Inline => {
                        if let Err(e) = reply(&*fd, id, &inline(request)) {
                            break Err(e);
                        }
                        continue;
                    }
                    Lane::Installer => &installer_tx,
                    Lane::Night => &night_tx,
                    Lane::Network => &network_tx,
                    Lane::Monitors => &monitors_tx,
                };
                if lane.send((id, request)).is_err() {
                    break Err(io::Error::other("a lane stopped"));
                }
            }
        };
        drop(installer_tx);
        drop(night_tx);
        drop(network_tx);
        drop(monitors_tx);
        let join = |lane: thread::ScopedJoinHandle<'_, io::Result<()>>| {
            lane.join()
                .unwrap_or_else(|_| Err(io::Error::other("a lane panicked")))
        };
        let installer = join(installer_lane);
        let night = join(night_lane);
        let network = join(network_lane);
        let monitors = join(monitors_lane);
        installer.and(night).and(network).and(monitors).and(result)
    })
}

/// One lane of [`serve_lanes`]: `answer` for each queued request, in order, until the queue closes or a reply fails. The connection ends with the lane, on any exit.
fn lane_thread<'scope, 'env>(
    s: &'scope thread::Scope<'scope, 'env>,
    name: &str,
    fd: &Arc<OwnedFd>,
    queue: mpsc::Receiver<(u64, Request)>,
    mut answer: impl FnMut(Request) -> Response + Send + 'scope,
) -> io::Result<thread::ScopedJoinHandle<'scope, io::Result<()>>> {
    let fd = Arc::clone(fd);
    thread::Builder::new()
        .name(name.into())
        .spawn_scoped(s, move || -> io::Result<()> {
            let _end = EndConnection(Arc::clone(&fd));
            for (id, request) in queue {
                reply(&*fd, id, &answer(request))?;
            }
            Ok(())
        })
}

/// Shuts the connection down when dropped: the client sees the end and fails its waiters.
struct EndConnection(Arc<OwnedFd>);

impl Drop for EndConnection {
    fn drop(&mut self) {
        let _ = shutdown(&*self.0, Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);
    /// How long a Start or a lane item holds for a request that could overtake it: long enough for a request routed to another thread to run first, so the order tests can see it.
    const OVERTAKE: Duration = Duration::from_millis(200);
    /// Ids start at 1 ([`Client::new`]): 0 is never a call's id.
    const NEVER_ISSUED: u64 = 0;

    fn pair() -> (OwnedFd, OwnedFd) {
        socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair")
    }

    fn start() -> StartRequest {
        StartRequest {
            uid: 10_123,
            process_name: "com.example".into(),
            package: "com.example".into(),
            target_sdk: 36,
            disabled_compat_changes: vec![],
            privileged: false,
            entry_point: "android.app.ActivityThread".into(),
            args: vec!["seq=1".into()],
            instruction_set: "x86_64".into(),
            rights: vec![crate::Right::Net],
            background: false,
            category: -1,
            flags: 0,
        }
    }

    /// A call on its own thread: a call that never returns fails the test instead of hanging it.
    fn call_within(client: &Arc<Client>, request: Request) -> io::Result<Response> {
        let (done, answer) = channel();
        let client = Arc::clone(client);
        let _ = thread::spawn(move || done.send(client.call(&request)).ok());
        answer.recv_timeout(WAIT).expect("the call returned")
    }

    /// A request and its reply cross the socket intact, in order; the server returns when the client closes its end.
    #[test]
    fn request_reply_roundtrip() {
        let (client, server) = pair();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let inline_seen = Arc::clone(&seen);
        let thread = thread::spawn(move || {
            serve_lanes(
                server,
                move |r| {
                    inline_seen.lock().expect("seen").push(r.clone());
                    match r {
                        Request::Start(_) => Response::Started { pid: 4242 },
                        Request::Kill { pid: 4242 } => Response::Killed,
                        Request::Kill { pid } => Response::Error {
                            message: format!("unknown pid {pid}"),
                        },
                        other => Response::Error {
                            message: format!("unexpected {other:?}"),
                        },
                    }
                },
                |_| Response::Noted,
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let client = Client::new(client).expect("client");
        assert_eq!(
            client.call(&Request::Start(start())).expect("start"),
            Response::Started { pid: 4242 }
        );
        assert_eq!(
            client.call(&Request::Kill { pid: 4242 }).expect("kill"),
            Response::Killed
        );
        assert_eq!(
            client.call(&Request::Kill { pid: 7 }).expect("kill"),
            Response::Error {
                message: "unknown pid 7".into()
            }
        );
        drop(client);
        thread.join().expect("server thread");
        assert_eq!(
            *seen.lock().expect("seen"),
            vec![
                Request::Start(start()),
                Request::Kill { pid: 4242 },
                Request::Kill { pid: 7 }
            ]
        );
    }

    /// The wire form is the documented JSON: a tagged object per message.
    #[test]
    fn wire_form() {
        let json = serde_json::to_string(&Request::Kill { pid: 5 }).expect("encode");
        assert_eq!(json, r#"{"op":"kill","pid":5}"#);
        let back: Response =
            serde_json::from_str(r#"{"status":"started","pid":9}"#).expect("decode");
        assert_eq!(back, Response::Started { pid: 9 });
    }

    /// The id sits beside the body's fields: one object per message, request and reply alike.
    #[test]
    fn envelope_wire_form() {
        let json = serde_json::to_string(&Envelope {
            id: 5,
            body: &Request::Kill { pid: 5 },
        })
        .expect("encode");
        assert_eq!(json, r#"{"id":5,"op":"kill","pid":5}"#);
        let back: Envelope<Response> =
            serde_json::from_str(r#"{"id":9,"status":"started","pid":9}"#).expect("decode");
        assert_eq!(
            back,
            Envelope {
                id: 9,
                body: Response::Started { pid: 9 }
            }
        );
    }

    /// A server that is gone fails a call: an error, not a hang.
    #[test]
    fn server_gone() {
        let (client, server) = pair();
        drop(server);
        let client = Arc::new(Client::new(client).expect("client"));
        assert!(call_within(&client, Request::Kill { pid: 1 }).is_err());
    }

    /// Two calls in flight; the server answers the second first. Each caller gets the reply with its own id: a reply matched by arrival order would hand the first caller the other's.
    #[test]
    fn replies_are_matched_by_id() {
        let (client, server) = pair();
        let (first_seen, first_read) = channel();
        let server = thread::spawn(move || {
            let first = read::<Envelope<Request>>(&server)
                .expect("read")
                .expect("first");
            first_seen.send(()).expect("signal");
            let second = read::<Envelope<Request>>(&server)
                .expect("read")
                .expect("second");
            for call in [second, first] {
                let pid = match call.body {
                    Request::Kill { pid } => pid,
                    other => panic!("unexpected {other:?}"),
                };
                let reply = Response::Error {
                    message: format!("pid {pid}"),
                };
                write(
                    &server,
                    &Envelope {
                        id: call.id,
                        body: &reply,
                    },
                )
                .expect("reply");
            }
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let (done, answers) = channel();
        for pid in [1, 2] {
            let (client, done) = (Arc::clone(&client), done.clone());
            let _ =
                thread::spawn(move || done.send((pid, client.call(&Request::Kill { pid }))).ok());
            if pid == 1 {
                first_read
                    .recv_timeout(WAIT)
                    .expect("the first call reached the server");
            }
        }
        let mut answers: Vec<_> = (0..2)
            .map(|_| answers.recv_timeout(WAIT).expect("a call returned"))
            .collect();
        answers.sort_by_key(|(pid, _)| *pid);
        for (pid, answer) in answers {
            assert_eq!(
                answer.expect("call"),
                Response::Error {
                    message: format!("pid {pid}")
                }
            );
        }
        drop(client);
        server.join().expect("server");
    }

    /// A call on its own thread, its answer read later through the returned receiver.
    fn call_async(client: &Arc<Client>, request: Request) -> mpsc::Receiver<io::Result<Response>> {
        let (done, answer) = channel();
        let client = Arc::clone(client);
        let _ = thread::spawn(move || done.send(client.call(&request)).ok());
        answer
    }

    /// The server ends the connection with two calls in flight: both fail, and so does one made after. None waits for an answer that will not come.
    #[test]
    fn a_connection_end_fails_every_waiter() {
        let (client, server) = pair();
        let server = thread::spawn(move || {
            read::<Envelope<Request>>(&server)
                .expect("read")
                .expect("the first call");
            read::<Envelope<Request>>(&server)
                .expect("read")
                .expect("the second call");
            drop(server);
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let first = call_async(&client, Request::Kill { pid: 1 });
        let second = call_async(&client, Request::Kill { pid: 2 });
        server.join().expect("server");
        for answer in [first, second] {
            let answer = answer.recv_timeout(WAIT).expect("the call returned");
            assert!(answer.is_err(), "{answer:?}");
        }
        let later = call_within(&client, Request::Kill { pid: 3 });
        assert!(later.is_err(), "{later:?}");
    }

    /// A reply that matches no call ends the connection: the call waiting fails, and so does a later one. The server keeps its end open, so the client must end the connection.
    #[test]
    fn an_unknown_reply_id_ends_the_connection() {
        let (client, server) = pair();
        let (done, held) = channel::<()>();
        let server = thread::spawn(move || {
            read::<Envelope<Request>>(&server)
                .expect("read")
                .expect("the call");
            write(
                &server,
                &Envelope {
                    id: NEVER_ISSUED,
                    body: &Response::Noted,
                },
            )
            .expect("reply");
            held.recv().ok();
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let answer = call_within(&client, Request::Kill { pid: 1 });
        assert!(answer.is_err(), "{answer:?}");
        let later = call_within(&client, Request::Kill { pid: 2 });
        assert!(later.is_err(), "{later:?}");
        done.send(()).expect("done");
        server.join().expect("server");
    }

    /// A second reply for a call already answered matches no call: the connection ends. The first call keeps its answer; a later call fails.
    #[test]
    fn a_duplicate_reply_id_ends_the_connection() {
        let (client, server) = pair();
        let (done, held) = channel::<()>();
        let server = thread::spawn(move || {
            let call = read::<Envelope<Request>>(&server)
                .expect("read")
                .expect("the call");
            let reply = Envelope {
                id: call.id,
                body: &Response::Noted,
            };
            write(&server, &reply).expect("reply");
            write(&server, &reply).expect("the same reply again");
            held.recv().ok();
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let first = call_within(&client, Request::Kill { pid: 1 });
        assert_eq!(first.expect("the first call"), Response::Noted);
        let later = call_within(&client, Request::Kill { pid: 2 });
        assert!(later.is_err(), "{later:?}");
        done.send(()).expect("done");
        server.join().expect("server");
    }

    /// An installer that panics ends the connection: its call and the calls after it fail, and the server returns.
    #[test]
    fn installer_panic_ends_connection() {
        let (client, server) = pair();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                |_| Response::Noted,
                |_| panic!("installer bug"),
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let install = call_within(&client, Request::Install { session: 1 });
        assert!(install.is_err(), "{install:?}");
        let later = call_within(&client, Request::Network);
        assert!(later.is_err(), "{later:?}");
        let ended = server.join().expect("server thread");
        let err = ended.expect_err("the lane's panic is the server's error, not a clean end");
        assert!(err.to_string().contains("panicked"), "{err}");
    }

    /// Installer requests run on one lane thread, in arrival order; the other requests run on the serving thread.
    #[test]
    fn installer_requests_share_one_lane_in_order() {
        let (client, server) = pair();
        let (seen, record) = channel::<(&'static str, thread::ThreadId, Request)>();
        let lane_seen = seen.clone();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                move |r| {
                    seen.send(("serving", thread::current().id(), r))
                        .expect("record");
                    Response::Noted
                },
                move |r| {
                    // the first install holds the lane, so the requests behind it are queued when it returns
                    let first = matches!(r, Request::Install { session: 1, .. });
                    lane_seen
                        .send(("lane", thread::current().id(), r))
                        .expect("record");
                    if first {
                        thread::sleep(OVERTAKE);
                    }
                    Response::Noted
                },
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let install = |session| Request::Install { session };
        let commit = Request::Commit {
            session: 3,
            package: "com.example".into(),
            uid: 10_001,
            names: vec![],
        };
        // four requests in flight before any answer; the lane keeps the order of its three (a LIFO lane reverses them)
        let requests = [install(1), commit.clone(), install(2), Request::Network];
        for (id, request) in (1_u64..).zip(&requests) {
            write(&client, &Envelope { id, body: request }).expect("send");
        }
        for _ in &requests {
            let reply = read::<Envelope<Response>>(&client)
                .expect("read")
                .expect("a reply");
            assert_eq!(reply.body, Response::Noted);
        }
        drop(client);
        server.join().expect("server");
        let all: Vec<_> = record.try_iter().collect();
        let lane: Vec<_> = all.iter().filter(|s| s.0 == "lane").collect();
        let serving: Vec<_> = all.iter().filter(|s| s.0 == "serving").collect();
        assert_eq!(
            lane.iter().map(|s| s.2.clone()).collect::<Vec<_>>(),
            vec![install(1), commit, install(2)]
        );
        assert_eq!(
            serving.iter().map(|s| s.2.clone()).collect::<Vec<_>>(),
            vec![Request::Network]
        );
        assert!(
            lane.windows(2).all(|w| w[0].1 == w[1].1),
            "one lane thread: {lane:?}"
        );
        assert_ne!(
            lane[0].1, serving[0].1,
            "the lane is not the serving thread"
        );
    }

    /// Every installer op runs on the lane and none on the serving thread: each is sent alone and the thread that answers it is recorded.
    #[test]
    fn every_installer_op_runs_on_the_lane() {
        let (client, server) = pair();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let (inline_ran, lane_ran) = (Arc::clone(&ran), Arc::clone(&ran));
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                move |r| {
                    inline_ran.lock().expect("ran").push((r, "serving"));
                    Response::Noted
                },
                move |r| {
                    lane_ran.lock().expect("ran").push((r, "lane"));
                    Response::Noted
                },
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let client = Client::new(client).expect("client");
        let calls = vec![
            Request::Install { session: 1 },
            Request::Abandon {
                session: 1,
                refusal: "INSTALL_FAILED_VERSION_DOWNGRADE: Update version code 2 is older than current 3".into(),
            },
            Request::ScanMany {
                dirs: vec!["scanned-dir".into()],
            },
            Request::Commit {
                session: 1,
                package: "com.example".into(),
                uid: 10_001,
                names: vec![],
            },
            Request::ScanCommit {
                dir: "scanned-dir".into(),
                package: "com.example".into(),
                uid: 10_001,
            },
            Request::AppSize {
                packages: vec![SizedPackage {
                    package: "com.example".into(),
                    code: true,
                }],
            },
            Request::UserSize,
        ];
        for call in &calls {
            assert_eq!(client.call(call).expect("call"), Response::Noted);
        }
        drop(client);
        server.join().expect("server");
        let expected: Vec<_> = calls.into_iter().map(|c| (c, "lane")).collect();
        assert_eq!(*ran.lock().expect("ran"), expected);
    }

    /// A full batch of long messages still fits a packet: each keeps its end; a reply that fits is left whole.
    #[test]
    fn scan_ends_over_a_packet_are_cut_to_fit_it() {
        let ends: Vec<ScanEnd> = (0..SCAN_BATCH)
            .map(|i| match i % 2 {
                0 => ScanEnd::Failed {
                    message: format!("{}the end", "\u{1}".repeat(MAX_ERROR_TEXT)),
                },
                _ => ScanEnd::Staged {
                    frames: format!("/{}/scan-{i}.frames", "r".repeat(100)),
                },
            })
            .collect();
        let reply = scanned(ends);
        let packet = serde_json::to_vec(&Envelope {
            id: u64::MAX,
            body: &reply,
        })
        .expect("encode");
        assert!(packet.len() <= MAX_MESSAGE, "{} bytes", packet.len());
        let Response::Scanned { ends } = reply else {
            panic!("a scan reply");
        };
        assert_eq!(ends.len(), SCAN_BATCH);
        assert!(
            matches!(&ends[0], ScanEnd::Failed { message } if message.ends_with("the end")),
            "{:?}",
            ends[0]
        );
        let one = vec![ScanEnd::Refused {
            message: "x".repeat(MAX_ERROR_TEXT),
        }];
        assert_eq!(scanned(one.clone()), Response::Scanned { ends: one });
    }

    /// Installer replies are answered with the error reply that fits when the reply itself cannot be sent (over MAX_MESSAGE): the caller returns, it does not wait.
    #[test]
    fn an_oversized_lane_reply_fails_its_caller() {
        let (client, server) = pair();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                |_| Response::Noted,
                |_| Response::Error {
                    message: "x".repeat(MAX_MESSAGE),
                },
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let answer = call_within(&client, Request::Install { session: 1 });
        assert!(matches!(answer, Ok(Response::Error { .. })), "{answer:?}");
        drop(client);
        server.join().expect("server thread").expect("serve_lanes");
    }

    /// The same for an inline reply: the caller gets an error reply that fits, and the connection goes on.
    #[test]
    fn an_oversized_inline_reply_fails_its_caller() {
        let (client, server) = pair();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                |_| Response::Error {
                    message: "x".repeat(MAX_MESSAGE),
                },
                |_| Response::Noted,
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let answer = call_within(&client, Request::Network);
        assert!(matches!(answer, Ok(Response::Error { .. })), "{answer:?}");
        let later = call_within(&client, Request::Kill { pid: 1 });
        assert!(matches!(later, Ok(Response::Error { .. })), "{later:?}");
        drop(client);
        server.join().expect("server thread").expect("serve_lanes");
    }

    /// The serving side fails on a packet it cannot read while an installer runs: the call in flight and a later call fail at once, not when the installer returns.
    #[test]
    fn a_serving_read_failure_fails_the_waiters_while_the_lane_runs() {
        let (client, server) = pair();
        let raw = rustix::io::dup(&client).expect("dup");
        let (entered, running) = channel();
        let (release, held) = channel::<()>();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                |_| Response::Noted,
                move |_| {
                    entered.send(()).expect("entered");
                    held.recv().expect("released");
                    Response::Noted
                },
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let in_flight = call_async(&client, Request::Install { session: 1 });
        running.recv_timeout(WAIT).expect("the installer runs");
        send(&raw, b"not json", SendFlags::empty()).expect("send");
        let failed = in_flight
            .recv_timeout(WAIT)
            .expect("the in-flight call returned while the installer runs");
        assert!(failed.is_err(), "{failed:?}");
        let later = call_within(&client, Request::Network);
        assert!(later.is_err(), "{later:?}");
        release.send(()).expect("release");
        let ended = server.join().expect("server thread");
        assert!(
            ended.is_err(),
            "the read failure is the server's error: {ended:?}"
        );
    }

    /// A panic on the serving thread ends the connection at once as well: the call in flight fails while the installer still runs.
    #[test]
    fn a_serving_panic_fails_the_waiters_while_the_lane_runs() {
        let (client, server) = pair();
        let (entered, running) = channel();
        let (release, held) = channel::<()>();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                |_| panic!("inline bug"),
                move |_| {
                    entered.send(()).expect("entered");
                    held.recv().expect("released");
                    Response::Noted
                },
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let in_flight = call_async(&client, Request::Install { session: 1 });
        running.recv_timeout(WAIT).expect("the installer runs");
        let failed = call_within(&client, Request::Network);
        assert!(failed.is_err(), "{failed:?}");
        let in_flight = in_flight
            .recv_timeout(WAIT)
            .expect("the in-flight call returned while the installer runs");
        assert!(in_flight.is_err(), "{in_flight:?}");
        release.send(()).expect("release");
        assert!(server.join().is_err(), "the serving thread panicked");
    }

    /// Start, Kill and Network share the serving thread, so they are answered in arrival order while the lane holds an install: each is recorded where it is answered.
    /// A Kill routed to the lane waits behind the install (OVERTAKE) and is recorded after the Network that follows it; a Start routed there is recorded after the Kill.
    #[test]
    fn inline_requests_answer_in_order_while_the_lane_runs() {
        let (client, server) = pair();
        let inline_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let lane_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (inline_seen, lane_seen) = (Arc::clone(&inline_order), Arc::clone(&lane_order));
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                move |r| match r {
                    Request::Start(_) => {
                        inline_seen.lock().expect("order").push("start");
                        Response::Started { pid: 77 }
                    }
                    Request::Kill { .. } => {
                        inline_seen.lock().expect("order").push("kill");
                        Response::Killed
                    }
                    Request::Network => {
                        inline_seen.lock().expect("order").push("network");
                        Response::Network { network: None }
                    }
                    other => panic!("unexpected {other:?}"),
                },
                move |_| {
                    lane_seen.lock().expect("order").push("install");
                    thread::sleep(OVERTAKE);
                    Response::Noted
                },
                |_| panic!("night bug"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let install = Request::Install { session: 1 };
        let requests = [
            install,
            Request::Start(start()),
            Request::Kill { pid: 77 },
            Request::Network,
        ];
        for (id, request) in (1_u64..).zip(&requests) {
            write(&client, &Envelope { id, body: request }).expect("send");
        }
        let mut replies: Vec<_> = requests
            .iter()
            .map(|_| {
                read::<Envelope<Response>>(&client)
                    .expect("read")
                    .expect("a reply")
            })
            .collect();
        replies.sort_by_key(|e| e.id);
        assert_eq!(
            replies.into_iter().map(|e| e.body).collect::<Vec<_>>(),
            vec![
                Response::Noted,
                Response::Started { pid: 77 },
                Response::Killed,
                Response::Network { network: None },
            ]
        );
        drop(client);
        server.join().expect("server");
        assert_eq!(
            *inline_order.lock().expect("order"),
            vec!["start", "kill", "network"]
        );
        assert_eq!(*lane_order.lock().expect("order"), vec!["install"]);
    }

    /// A night wait holds only its own lane: the inline and installer requests answer while it waits, and it is answered once the desktop changes.
    #[test]
    fn a_night_wait_does_not_block_the_other_lanes() {
        let (client, server) = pair();
        let (entered, waiting) = channel();
        let (change, held) = channel::<bool>();
        let server = thread::spawn(move || {
            serve_lanes(
                server,
                |_| Response::Network { network: None },
                |_| Response::Noted,
                move |r| {
                    assert_eq!(r, Request::NightChange { seen_dark: false });
                    entered.send(()).expect("entered");
                    Response::Night {
                        dark: held.recv().expect("a change"),
                    }
                },
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
        });
        let client = Arc::new(Client::new(client).expect("client"));
        let night = call_async(&client, Request::NightChange { seen_dark: false });
        waiting.recv_timeout(WAIT).expect("the night lane waits");
        let network = call_within(&client, Request::Network);
        assert_eq!(
            network.expect("network"),
            Response::Network { network: None }
        );
        let install = call_within(&client, Request::Install { session: 1 });
        assert_eq!(install.expect("install"), Response::Noted);
        assert!(night.try_recv().is_err(), "the night wait is still open");
        change.send(true).expect("change");
        let answered = night.recv_timeout(WAIT).expect("the night call returned");
        assert_eq!(answered.expect("night"), Response::Night { dark: true });
        drop(client);
        server.join().expect("server thread").expect("serve_lanes");
    }

    /// A reader that panics fails every waiter: the drop guard drains them with the reason, so none waits on a reader that is gone.
    #[test]
    fn a_reader_panic_fails_every_waiter() {
        let (fd, _peer) = pair();
        let waiting = Mutex::new(Waiting::default());
        let (slot, answer) = channel();
        lock(&waiting).calls.insert(1, slot);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _end = ReaderEnd {
                fd: &fd,
                waiting: &waiting,
                why: "reader bug".into(),
            };
            panic!("reader bug");
        }));
        let failed = answer.recv_timeout(WAIT).expect("the waiter is answered");
        assert!(failed.is_err(), "{failed:?}");
        assert!(lock(&waiting).closed.is_some());
    }

    /// Text within the bound is returned whole; a longer one is cut to its end, and the reply that carries the cut fits a packet even when every byte is escaped.
    #[test]
    fn an_error_text_over_the_bound_is_cut_and_fits() {
        assert_eq!(keep_tail("short", 10), "short");
        let text = "\u{1}".repeat(2 * MAX_ERROR_TEXT);
        let cut = keep_tail(&text, MAX_ERROR_TEXT);
        assert!(cut.contains(" bytes cut] "), "{:.60}", cut);
        assert!(cut.len() <= MAX_ERROR_TEXT, "{} bytes", cut.len());
        let packet = serde_json::to_vec(&Envelope {
            id: u64::MAX,
            body: &Response::Error { message: cut },
        })
        .expect("encode");
        assert!(packet.len() <= MAX_MESSAGE, "{} bytes", packet.len());
    }
}
