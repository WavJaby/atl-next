// SPDX-License-Identifier: AGPL-3.0-or-later
//! ProcessControl (maintainer D1, 2026-11-03): how the system services start and kill app processes. The seam stands where AOSP's ProcessList meets the zygote (`Process.start`) and `Process.killProcess`;
//! the one implementation is a control socket to atld, which spawns through the broker's sandbox and kills the sandbox ([`atl_broker::control`] is the protocol). The trait is shaped by that implementation:
//! a start names the process and returns the pid binderd will report for it (what `attachApplication` sees as the calling pid), a kill takes that pid, and so does the lookup of the pid the process has
//! inside its own sandbox (getRunningAppProcesses answers an app's own pid in its numbering).

use std::io;
use std::os::fd::OwnedFd;

use atl_broker::control::{
    self, AppSizes, ProcessGroup, Request, Response, SCAN_BATCH, ScanEnd, SizedPackage, StagedName,
    StartRequest,
};

pub trait ProcessControl: Send + Sync {
    /// Starts the process; its pid (the binderd tag).
    fn start(&self, request: &StartRequest) -> io::Result<i32>;
    /// Kills a process this control started, with everything in its sandbox.
    fn kill(&self, pid: i32) -> io::Result<()>;
    /// The pid a process this control started has in its own sandbox: what it reads as Process.myPid().
    fn program_pid(&self, pid: i32) -> io::Result<i32>;
    /// `Process.setProcessGroup` for a process this control started: how its CPU time weighs against the others'.
    fn set_process_group(&self, pid: i32, group: ProcessGroup) -> io::Result<()>;
    /// What is in use now (control `Use`); the host's idle clock follows it.
    fn in_use(&self, holder: Option<&str>) -> io::Result<()>;
}

/// The run's use as atld reads it (atl-services-types `usage`), for the debug overlay.
pub trait UsageMeter: Send + Sync {
    /// The report's JSON as the app of process `pid` sees it.
    fn usage(&self, pid: i32) -> io::Result<String>;
}

/// The data root as StorageStatsService asks it: the services are sandboxed without `apps/`, so atld measures (installd's role).
pub trait DiskMeter: Send + Sync {
    /// (size, free) bytes of the data root filesystem.
    fn disk_space(&self) -> io::Result<(u64, u64)>;
    /// installd getAppSize, summed over `packages`.
    fn app_size(&self, packages: Vec<SizedPackage>) -> io::Result<AppSizes>;
    /// installd getUserSize.
    fn user_size(&self) -> io::Result<AppSizes>;
}

/// An installer run's answer: the frames file's host path, or the installer's parse verdict on the package (`Refused`: PMS skips it). Any other end is an error.
pub enum ScanReply {
    Staged(String),
    Refused(String),
}

/// The control socket's install half (installd's role): staging + the installer run, then the commit (the services' boot-time install, system_services.rs).
impl ControlSocket {
    /// Runs the installer over session `session` (atld stages a `--package` one first): the frames file's host path, or its parse verdict.
    pub fn install(&self, session: u32) -> io::Result<ScanReply> {
        match self.call(&Request::Install { session })? {
            Response::Staged { frames } => Ok(ScanReply::Staged(frames)),
            Response::Refused { message } => Ok(ScanReply::Refused(message)),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("install answered {other:?}"))),
        }
    }

    /// Links the installed files of `package` that app session `session` keeps into its stage ([`Request::Inherit`]): None when done, the refusal text otherwise.
    pub fn inherit(&self, session: u32, package: &str) -> io::Result<Option<String>> {
        match self.call(&Request::Inherit {
            session,
            package: package.to_owned(),
        })? {
            Response::Inherited => Ok(None),
            Response::Refused { message } => Ok(Some(message)),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("inherit answered {other:?}"))),
        }
    }

    /// Drops staged session `session` after the services refused it with `refusal` (`CODE: message`, [`Request::Abandon`]).
    pub fn abandon(&self, session: u32, refusal: &str) -> io::Result<()> {
        match self.call(&Request::Abandon {
            session,
            refusal: refusal.to_owned(),
        })? {
            Response::Abandoned => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("abandon answered {other:?}"))),
        }
    }

    /// The host's default network now, as `DefaultNetwork::to_arg` writes it (atld reads it outside the sandbox); None = no default route.
    pub fn network(&self) -> io::Result<Option<String>> {
        match self.call(&Request::Network)? {
            Response::Network { network } => Ok(network),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("network answered {other:?}"))),
        }
    }

    /// Blocks until the host's default network is not `seen` (an answer of [`Self::network`] or of this), then returns it ([`Request::NetworkChange`]).
    /// Holds one lane thread of atld's serving side, so the caller keeps this one call in flight; an error ends the watch.
    pub fn network_change(&self, seen: Option<String>) -> io::Result<Option<String>> {
        match self.call(&Request::NetworkChange { seen })? {
            Response::Network { network } => Ok(network),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!(
                "network change answered {other:?}"
            ))),
        }
    }

    /// Blocks until the desktop prefers a scheme other than `seen_dark` (dark or light), then returns the new one ([`Request::NightChange`]).
    /// Holds one lane thread of atld's serving side, so the caller keeps this one call in flight; an error ends the watch.
    pub fn night_change(&self, seen_dark: bool) -> io::Result<bool> {
        match self.call(&Request::NightChange { seen_dark })? {
            Response::Night { dark } => Ok(dark),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("night answered {other:?}"))),
        }
    }

    /// Blocks until the desktop's monitors are not `seen`, then returns them ([`Request::MonitorsChange`]).
    /// Holds one lane thread of atld's serving side, so the caller keeps this one call in flight; an error ends the watch.
    pub fn monitors_change(&self, seen: &[String]) -> io::Result<Vec<String>> {
        match self.call(&Request::MonitorsChange {
            seen: seen.to_vec(),
        })? {
            Response::Monitors { monitors } => Ok(monitors),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("monitors answered {other:?}"))),
        }
    }

    /// Compiles staged session `session`'s code ahead ([`Request::Dexopt`]); a compile that failed is atld's log line, not an error.
    pub fn dexopt(
        &self,
        session: u32,
        package: &str,
        names: Vec<StagedName>,
        plan: atl_services_types::dexopt::Plan,
    ) -> io::Result<()> {
        match self.call(&Request::Dexopt {
            session,
            package: package.to_owned(),
            names,
            plan,
        })? {
            Response::Dexopted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("dexopt answered {other:?}"))),
        }
    }

    /// Renames session `session`'s files to `names`, moves it to `/data/app/<package>` and creates its data dirs.
    pub fn commit(
        &self,
        session: u32,
        package: &str,
        uid: u32,
        names: Vec<StagedName>,
    ) -> io::Result<()> {
        match self.call(&Request::Commit {
            session,
            package: package.to_owned(),
            uid,
            names,
        })? {
            Response::Committed => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("commit answered {other:?}"))),
        }
    }

    /// Runs an installer over each package dir of `dirs` (Android paths), several at once: in `dirs`' order, the frames file's host path, the parse verdict, or that dir's failure.
    pub fn scan_many(&self, dirs: &[String]) -> io::Result<Vec<io::Result<ScanReply>>> {
        let mut replies = Vec::with_capacity(dirs.len());
        for batch in dirs.chunks(SCAN_BATCH) {
            let ends = match self.call(&Request::ScanMany {
                dirs: batch.to_vec(),
            })? {
                Response::Scanned { ends } if ends.len() == batch.len() => ends,
                Response::Error { message } => return Err(io::Error::other(message)),
                other => return Err(io::Error::other(format!("scan answered {other:?}"))),
            };
            replies.extend(ends.into_iter().map(|end| match end {
                ScanEnd::Staged { frames } => Ok(ScanReply::Staged(frames)),
                ScanEnd::Refused { message } => Ok(ScanReply::Refused(message)),
                ScanEnd::Failed { message } => Err(io::Error::other(message)),
            }));
        }
        Ok(replies)
    }

    /// Removes the /data code of `package` (installd rmPackageDir; its data dirs stay).
    pub fn remove_code(&self, package: &str) -> io::Result<()> {
        match self.call(&Request::RemoveCode {
            package: package.to_owned(),
        })? {
            Response::CodeRemoved => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("remove code answered {other:?}"))),
        }
    }

    /// Empties `package`'s code cache dirs (installd clearAppData, FLAG_CLEAR_CODE_CACHE_ONLY; the dirs stay).
    pub fn clear_code_cache(&self, package: &str) -> io::Result<()> {
        match self.call(&Request::ClearCodeCache {
            package: package.to_owned(),
        })? {
            Response::CodeCacheCleared => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!(
                "clear code cache answered {other:?}"
            ))),
        }
    }

    /// Accepts scan `dir` as `package` of `uid`: its data dirs are created.
    pub fn scan_commit(&self, dir: &str, package: &str, uid: u32) -> io::Result<()> {
        match self.call(&Request::ScanCommit {
            dir: dir.to_owned(),
            package: package.to_owned(),
            uid,
        })? {
            Response::Committed => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("scan commit answered {other:?}"))),
        }
    }
}

/// The control socket's display half: the notification service's requests, shown by atld (notifications plan N2).
#[cfg(feature = "converter")]
impl crate::notification::DesktopNotifications for ControlSocket {
    fn notify(
        &self,
        package: &str,
        key: &str,
        content: control::NotificationContent,
    ) -> io::Result<control::NotifyOutcome> {
        match self.call(&Request::Notify {
            package: package.to_owned(),
            key: key.to_owned(),
            content,
        })? {
            Response::Notified { outcome } => Ok(outcome),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("notify answered {other:?}"))),
        }
    }

    fn withdraw(&self, key: &str) -> io::Result<bool> {
        match self.call(&Request::Withdraw {
            key: key.to_owned(),
        })? {
            Response::Withdrawn { shown } => Ok(shown),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("withdraw answered {other:?}"))),
        }
    }
}

/// The control socket's launcher half: what atld writes the desktop's entries from (launcher_entries.rs). A refusal is logged, never a failure of the install or the call that changed the list.
#[cfg(feature = "converter")]
impl ControlSocket {
    /// `p`'s launcher activities are `entries` now.
    pub fn launcher_entries(
        &self,
        p: &crate::packages::PackageRecord,
        entries: Vec<control::LauncherActivityEntry>,
    ) {
        self.noted(
            "launcher entries",
            &Request::LauncherEntries {
                package: p.name().to_owned(),
                category: p.app().category,
                flags: p.app().flags,
                entries,
            },
        );
    }

    /// `packages` are all the idle compile may work on, sent in packets under the protocol's limit.
    pub fn dexopt_queue(&self, packages: Vec<atl_services_types::dexopt::QueueEntry>) {
        const PACKET: usize = 16;
        let mut chunks = packages.chunks(PACKET);
        let first = chunks.next().unwrap_or_default();
        for (i, chunk) in std::iter::once(first).chain(chunks).enumerate() {
            self.noted(
                "dexopt queue",
                &Request::DexoptQueue {
                    replace: i == 0,
                    packages: chunk.to_vec(),
                },
            );
        }
    }

    /// `packages` are all that have entries.
    pub fn launcher_sync(&self, packages: Vec<String>) {
        self.noted("launcher sync", &Request::LauncherSync { packages });
    }

    fn noted(&self, what: &str, request: &Request) {
        let failed = match self.call(request) {
            Ok(Response::Noted) => return,
            Ok(Response::Error { message }) => message,
            Ok(other) => format!("answered {other:?}"),
            Err(e) => e.to_string(),
        };
        crate::activity::log(format_args!("{what}: {failed}"));
    }
}

/// The control socket to atld. Calls overlap: `control::Client` routes each reply to the call that asked for it, so a slow install does not hold up a start.
pub struct ControlSocket {
    client: control::Client,
}

impl ControlSocket {
    /// The connection atld passes as the services' stdin ([`atl_broker::Spawn::stdin`]).
    pub fn from_stdin() -> io::Result<Self> {
        Self::over(rustix::stdio::stdin().try_clone_to_owned()?)
    }

    fn over(fd: OwnedFd) -> io::Result<Self> {
        Ok(ControlSocket {
            client: control::Client::new(fd)?,
        })
    }

    /// A socket to a test's fake atld.
    #[cfg(test)]
    pub(crate) fn new(fd: OwnedFd) -> Self {
        Self::over(fd).expect("control reader thread")
    }

    fn call(&self, request: &Request) -> io::Result<Response> {
        self.client.call(request)
    }
}

impl UsageMeter for ControlSocket {
    fn usage(&self, pid: i32) -> io::Result<String> {
        match self.call(&Request::Usage { pid })? {
            Response::Usage { report } => Ok(report),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("usage answered {other:?}"))),
        }
    }
}

impl ProcessControl for ControlSocket {
    fn start(&self, request: &StartRequest) -> io::Result<i32> {
        match self.call(&Request::Start(request.clone()))? {
            Response::Started { pid } => Ok(pid),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("start answered {other:?}"))),
        }
    }

    fn kill(&self, pid: i32) -> io::Result<()> {
        match self.call(&Request::Kill { pid })? {
            Response::Killed => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("kill answered {other:?}"))),
        }
    }

    fn program_pid(&self, pid: i32) -> io::Result<i32> {
        match self.call(&Request::ProgramPid { pid })? {
            Response::ProgramPid { pid } => Ok(pid),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("program pid answered {other:?}"))),
        }
    }

    fn set_process_group(&self, pid: i32, group: ProcessGroup) -> io::Result<()> {
        match self.call(&Request::SetProcessGroup { pid, group })? {
            Response::Noted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!(
                "set process group answered {other:?}"
            ))),
        }
    }

    fn in_use(&self, holder: Option<&str>) -> io::Result<()> {
        let holder = holder.map(str::to_owned);
        match self.call(&Request::Use { holder })? {
            Response::Noted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("use answered {other:?}"))),
        }
    }
}

impl DiskMeter for ControlSocket {
    fn disk_space(&self) -> io::Result<(u64, u64)> {
        match self.call(&Request::DiskSpace)? {
            Response::DiskSpace { total, free } => Ok((total, free)),
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("disk space answered {other:?}"))),
        }
    }

    fn app_size(&self, packages: Vec<SizedPackage>) -> io::Result<AppSizes> {
        sizes(self.call(&Request::AppSize { packages })?)
    }

    fn user_size(&self) -> io::Result<AppSizes> {
        sizes(self.call(&Request::UserSize)?)
    }
}

fn sizes(response: Response) -> io::Result<AppSizes> {
    match response {
        Response::Sizes { sizes } => Ok(sizes),
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("size answered {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

    fn request() -> StartRequest {
        StartRequest {
            category: -1,
            flags: 0,
            uid: 10_123,
            process_name: "p".into(),
            package: "p".into(),
            target_sdk: 36,
            disabled_compat_changes: vec![],
            privileged: false,
            entry_point: "android.app.ActivityThread".into(),
            args: vec!["seq=3".into()],
            instruction_set: "x86_64".into(),
            rights: vec![],
            background: false,
        }
    }

    /// The trait over the socket against a server that starts one process (pid 77, pid 2 in its sandbox) and refuses any other kill.
    #[test]
    fn start_and_kill_over_the_socket() {
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let server = std::thread::spawn(move || {
            let answer = |r: Request| match r {
                Request::Start(s) if s == request() => Response::Started { pid: 77 },
                Request::Start(_) => Response::Error {
                    message: "unexpected start".into(),
                },
                Request::Kill { pid: 77 } => Response::Killed,
                Request::Kill { pid } => Response::Error {
                    message: format!("not started: {pid}"),
                },
                Request::ProgramPid { pid: 77 } => Response::ProgramPid { pid: 2 },
                other => Response::Error {
                    message: format!("unexpected {other:?}"),
                },
            };
            control::serve_lanes(
                theirs,
                answer,
                answer,
                |_| panic!("night lane"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let pc = ControlSocket::new(ours);
        assert_eq!(pc.start(&request()).expect("start"), 77);
        assert_eq!(pc.program_pid(77).expect("program pid"), 2);
        pc.kill(77).expect("kill");
        let err = pc.kill(5).expect_err("a pid nobody started");
        assert!(err.to_string().contains("not started: 5"), "{err}");
        drop(pc);
        server.join().expect("server");
    }

    /// The fake atld of the next test: `Install` reports its arrival, then waits for a `Start`; the `Start` releases it. Both lanes run this; only the routing decides the thread.
    struct FakeAtld {
        install_seen: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        start_tx: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        start_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    fn fake_atld(fake: &FakeAtld, r: Request) -> Response {
        match r {
            Request::Start(s) if s == request() => {
                fake.start_tx
                    .lock()
                    .expect("start")
                    .send(())
                    .expect("release");
                Response::Started { pid: 77 }
            }
            Request::Install { session: 1 } => {
                fake.install_seen
                    .lock()
                    .expect("seen")
                    .send(())
                    .expect("seen");
                let released = fake
                    .start_rx
                    .lock()
                    .expect("wait")
                    .recv_timeout(std::time::Duration::from_secs(5));
                match released {
                    Ok(()) => Response::Staged {
                        frames: "frames".into(),
                    },
                    Err(_) => Response::Error {
                        message: "no Start while the Install waited".into(),
                    },
                }
            }
            other => Response::Error {
                message: format!("unexpected {other:?}"),
            },
        }
    }

    /// `Install` in flight does not hold up a `Start` sent after it: atld answers the Start on its serving thread while the installer lane waits for it, and both calls finish.
    #[test]
    fn start_is_not_held_behind_an_install() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .expect("socketpair");
        let (install_seen_tx, install_seen_rx) = mpsc::channel();
        let (start_tx, start_rx) = mpsc::channel();
        let fake = Arc::new(FakeAtld {
            install_seen: Mutex::new(install_seen_tx),
            start_tx: Mutex::new(start_tx),
            start_rx: Mutex::new(start_rx),
        });
        let inline_fake = Arc::clone(&fake);
        let atld = std::thread::spawn(move || {
            control::serve_lanes(
                theirs,
                |r| fake_atld(&inline_fake, r),
                move |r| fake_atld(&fake, r),
                |_| panic!("no night request here"),
                |_| panic!("no network wait here"),
                |_| panic!("no monitor wait here"),
            )
            .expect("serve_lanes");
        });
        let pc = Arc::new(ControlSocket::new(ours));
        let (install_done, install_result) = mpsc::channel();
        let installing = Arc::clone(&pc);
        std::thread::spawn(move || {
            install_done.send(installing.install(1)).ok();
        });
        install_seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the Install reached atld");
        let (start_done, start_result) = mpsc::channel();
        let starting = Arc::clone(&pc);
        std::thread::spawn(move || {
            start_done.send(starting.start(&request())).ok();
        });
        let started = start_result
            .recv_timeout(Duration::from_secs(5))
            .expect("the Start returned while the Install was in flight");
        assert_eq!(started.expect("start"), 77);
        let installed = install_result
            .recv_timeout(Duration::from_secs(5))
            .expect("the Install returned");
        assert!(matches!(installed.expect("install"), ScanReply::Staged(f) if f == "frames"));
        drop(pc);
        atld.join().expect("atld");
    }
}
