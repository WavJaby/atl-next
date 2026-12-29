// SPDX-License-Identifier: AGPL-3.0-or-later
//! The clients of the atld holding a data root: `atl run`, `start`, `stop` and `status` send it one line on its control socket, instead of starting a second atld, which could only fail on the lock.
//! Liveness is the lock (the kernel drops it with the process), the channel is the socket: a socket file alone proves nothing, a crash leaves it behind.

use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl_data_root::holder::{
    BIND_WAIT, ENDING, IdleExit, IdleExitArg, OPTIMISING, RELEASE_WAIT, REPLY_WAIT, holder,
    stop_command,
};

use crate::run::Target;

/// How the running atld took the start.
#[derive(Debug, PartialEq, Eq)]
pub enum Attach {
    /// No atld holds the root: the caller starts one.
    Free,
    /// It started the target; its reply line.
    Started(String),
}

/// The bounds of the three waits: atld's own ([`Waits::ATLD`]), shorter in tests.
#[derive(Clone, Copy, Debug)]
pub struct Waits {
    /// lock held, no socket yet
    pub bind: Duration,
    /// command sent, no reply yet
    pub reply: Duration,
    /// the end has begun, lock still held
    pub release: Duration,
}

impl Waits {
    pub const ATLD: Waits = Waits {
        bind: BIND_WAIT,
        reply: REPLY_WAIT,
        release: RELEASE_WAIT,
    };
}

/// Between two looks at the lock or the socket: a person waits for a window, so not noticeable.
const POLL: Duration = Duration::from_millis(20);

/// One command on a connected socket.
enum Reply {
    Line(String),
    /// `ending`, or the connection closed unanswered: atld is going.
    Ending,
}

/// Has the atld holding `data_root` start `target`. `given`: the start settings on the command line; they are the running atld's own, fixed at its start, so naming one is refused, not ignored.
pub fn attach(data_root: &Path, target: &Target, given: &[String], waits: Waits) -> Result<Attach> {
    // one pass per holder: a pid that changes meanwhile is another client's atld, joined in its turn
    loop {
        let Some(pid) = holder(data_root)? else {
            return Ok(Attach::Free);
        };
        let held = held(data_root, &pid);
        if let Target::Apk { .. } = target {
            // past its idle time and kept only by its idle compile: gone without the job, so it is ended
            if matches!(status(data_root, waits)?, Status::Running { usage: Usage::InUse(by), .. } if by == OPTIMISING)
            {
                stop(data_root, waits)?;
                continue;
            }
            bail!(
                "{held}: installing an APK needs a free data root (end it with {}); an installed app joins by its package name",
                stop_command(data_root)
            );
        }
        refuse_given(data_root, &held, given)?;
        let launch = target.launch();
        match ask(data_root, &pid, &format!("start {launch}"), waits)
            .with_context(|| format!("{held}: starting {launch}"))?
        {
            None => {}
            Some(Reply::Line(line)) if accepted(&line) => return Ok(Attach::Started(line)),
            Some(Reply::Line(line)) => bail!("{held}: {launch}: {line}"),
            Some(Reply::Ending) => released(data_root, &pid, waits)?,
        }
    }
}

/// `atl start` on a held root: the running atld takes `value` (the one start setting that can change at run time). Its pid and the policy now in force; None: no atld holds the root, an ending one waited out.
pub fn set_idle_exit(
    data_root: &Path,
    value: IdleExitArg,
    given: &[String],
    waits: Waits,
) -> Result<Option<(String, IdleExit)>> {
    loop {
        let Some(pid) = holder(data_root)? else {
            return Ok(None);
        };
        let held = held(data_root, &pid);
        refuse_given(data_root, &held, given)?;
        match ask(data_root, &pid, &format!("idle-exit {value}"), waits)
            .with_context(|| format!("{held}: setting idle-exit {value}"))?
        {
            None => {}
            Some(Reply::Line(line)) => {
                let now = line
                    .strip_prefix("ok ")
                    .and_then(|v| v.parse().ok())
                    .with_context(|| format!("{held}: idle-exit {value}: {line}"))?;
                return Ok(Some((pid, now)));
            }
            Some(Reply::Ending) => released(data_root, &pid, waits)?,
        }
    }
}

/// `atl stop`: ends the atld holding `data_root` and waits for the lock; never kills. Its pid; None: none held the root.
pub fn stop(data_root: &Path, waits: Waits) -> Result<Option<String>> {
    loop {
        let Some(pid) = holder(data_root)? else {
            return Ok(None);
        };
        let held = held(data_root, &pid);
        match ask(data_root, &pid, "stop", waits).with_context(|| format!("{held}: stopping"))? {
            None => continue,
            Some(Reply::Line(line)) if !accepted(&line) => bail!("{held}: stop: {line}"),
            Some(_) => {}
        }
        released(data_root, &pid, waits)?;
        return Ok(Some(pid));
    }
}

/// What `atl status` knows of a data root.
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    NotRunning,
    /// An atld holds the root and its end has begun.
    Ending {
        pid: String,
    },
    Running {
        pid: String,
        idle_exit: IdleExit,
        /// the live app processes
        processes: usize,
        usage: Usage,
    },
}

/// Whether the running atld is in use.
#[derive(Debug, PartialEq, Eq)]
pub enum Usage {
    /// by what
    InUse(String),
    /// nothing in use; the time left until it ends by itself (None: it does not)
    Idle(Option<Duration>),
}

/// `1h59m`, `4m7s`, `0s`.
fn left(d: Duration) -> String {
    let secs = d.as_secs();
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m{s}s"),
        (h, m, _) => format!("{h}h{m}m"),
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => f.write_str("not running"),
            Self::Ending { pid } => write!(f, "atld pid {pid}, ending"),
            Self::Running {
                pid,
                idle_exit,
                processes,
                usage,
            } => {
                let processes = match processes {
                    0 => "no app process".to_owned(),
                    1 => "1 app process".to_owned(),
                    n => format!("{n} app processes"),
                };
                write!(f, "atld pid {pid}, idle-exit {idle_exit}, ")?;
                match usage {
                    Usage::InUse(holder) => write!(f, "{processes}, in use: {holder}"),
                    Usage::Idle(None) => write!(f, "idle ({processes})"),
                    Usage::Idle(Some(d)) => {
                        write!(f, "idle ({processes}), ends in {}", left(*d))
                    }
                }
            }
        }
    }
}

/// The answer of control `status`: `ok <idle-exit> <live app processes>`, then `in-use <holder>`, `idle` or `idle <seconds left>`.
fn running(pid: &str, line: &str) -> Option<Status> {
    let (idle_exit, rest) = line.strip_prefix("ok ")?.split_once(' ')?;
    let (processes, usage) = rest.split_once(' ')?;
    let usage = match usage.split_once(' ').unwrap_or((usage, "")) {
        ("in-use", holder) if !holder.is_empty() => Usage::InUse(holder.to_owned()),
        ("idle", "") => Usage::Idle(None),
        ("idle", secs) => Usage::Idle(Some(Duration::from_secs(secs.parse().ok()?))),
        _ => return None,
    };
    Some(Status::Running {
        pid: pid.to_owned(),
        idle_exit: idle_exit.parse().ok()?,
        processes: processes.parse().ok()?,
        usage,
    })
}

/// Control `status` of the atld holding `data_root`.
pub fn status(data_root: &Path, waits: Waits) -> Result<Status> {
    loop {
        let Some(pid) = holder(data_root)? else {
            return Ok(Status::NotRunning);
        };
        let held = held(data_root, &pid);
        match ask(data_root, &pid, "status", waits).with_context(|| format!("{held}: status"))? {
            None => {}
            Some(Reply::Ending) => return Ok(Status::Ending { pid }),
            Some(Reply::Line(line)) => {
                return running(&pid, &line).with_context(|| format!("{held}: status: {line}"));
            }
        }
    }
}

fn held(data_root: &Path, pid: &str) -> String {
    format!(
        "data root {}: in use by atld pid {pid}",
        data_root.display()
    )
}

fn refuse_given(data_root: &Path, held: &str, given: &[String]) -> Result<()> {
    ensure!(
        given.is_empty(),
        "{held}: {} is set when atld starts and cannot change for a running one (end it with {})",
        given.join(", "),
        stop_command(data_root)
    );
    Ok(())
}

fn accepted(line: &str) -> bool {
    line == "ok" || line.starts_with("ok ")
}

/// One command line to atld `pid`: its reply. None: the holder changed before its socket took the connection.
fn ask(data_root: &Path, pid: &str, command: &str, waits: Waits) -> Result<Option<Reply>> {
    let socket = atl_data_root::control_socket(data_root);
    let bound = Instant::now() + waits.bind;
    let stream = loop {
        match UnixStream::connect(&socket) {
            Ok(s) => break s,
            // no file, or the one a crashed run left: this atld has not bound its own yet
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {}
            Err(e) => {
                return Err(e).with_context(|| format!("connecting {}", socket.display()));
            }
        }
        if holder(data_root)?.as_deref() != Some(pid) {
            return Ok(None);
        }
        ensure!(
            Instant::now() < bound,
            "no control socket at {} within {:?}",
            socket.display(),
            waits.bind
        );
        std::thread::sleep(POLL);
    };
    exchange(stream, command, waits.reply).map(Some)
}

/// Waits until atld `pid`, whose end has begun, no longer holds the root.
fn released(data_root: &Path, pid: &str, waits: Waits) -> Result<()> {
    let freed = Instant::now() + waits.release;
    while holder(data_root)?.as_deref() == Some(pid) {
        ensure!(
            Instant::now() < freed,
            "{}: it is ending but still holds the root after {:?}",
            held(data_root, pid),
            waits.release
        );
        std::thread::sleep(POLL);
    }
    Ok(())
}

fn exchange(mut stream: UnixStream, command: &str, wait: Duration) -> Result<Reply> {
    // a peer that is gone: atld exited between the connect and the reply
    let gone = |e: &std::io::Error| {
        matches!(
            e.kind(),
            ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof
        )
    };
    stream.set_read_timeout(Some(wait))?;
    if let Err(e) = writeln!(stream, "{command}") {
        return if gone(&e) {
            Ok(Reply::Ending)
        } else {
            Err(e.into())
        };
    }
    let mut line = String::new();
    match BufReader::new(&stream).read_line(&mut line) {
        Ok(_) => {}
        Err(e) if gone(&e) => return Ok(Reply::Ending),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            bail!("no reply within {wait:?}")
        }
        Err(e) => return Err(e.into()),
    }
    Ok(match line.trim() {
        "" | ENDING => Reply::Ending,
        line => Reply::Line(line.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    /// Long enough for a loaded machine where the wait must succeed, short where it must run out.
    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(100);
    const WAITS: Waits = Waits {
        bind: LONG,
        reply: LONG,
        release: LONG,
    };
    const PACKAGE: &str = "org.example.app";

    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Root {
            let dir =
                std::env::temp_dir().join(format!("atl-attach-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Root(dir)
        }

        fn bind(&self) -> UnixListener {
            let socket = atl_data_root::control_socket(&self.0);
            std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
            let _ = std::fs::remove_file(&socket);
            UnixListener::bind(socket).unwrap()
        }

        fn package(&self, waits: Waits) -> Result<Attach> {
            attach(&self.0, &target(PACKAGE), &[], waits)
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn target(what: &str) -> Target {
        Target::parse(what, &[]).unwrap()
    }

    /// A fake atld's one connection: hands out the line it read and answers `reply` (None: closes unanswered).
    fn serve(listener: UnixListener, reply: Option<&'static str>) -> Receiver<String> {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            tx.send(line).unwrap();
            if let Some(reply) = reply {
                writeln!(conn, "{reply}").unwrap();
            }
        });
        rx
    }

    fn text(r: Result<Attach>) -> String {
        format!("{:#}", r.unwrap_err())
    }

    /// Lock free: spawn. A root never used, and one whose crashed atld left a socket file.
    #[test]
    fn a_free_root_is_the_callers() {
        let root = Root::new("free");
        assert_eq!(root.package(WAITS).unwrap(), Attach::Free);
        assert!(
            std::fs::read_dir(&root.0).unwrap().next().is_none(),
            "the probe made a file"
        );
        drop(atl_data_root::lock(&root.0).unwrap());
        drop(root.bind());
        assert_eq!(root.package(WAITS).unwrap(), Attach::Free);
    }

    /// Lock held, socket up: the package goes over as `start <package>`, a launcher activity as `start <package>/<class>`; `ok` is the result.
    #[test]
    fn a_running_atld_gets_the_start() {
        let root = Root::new("held");
        let _lock = atl_data_root::lock(&root.0).unwrap();
        for (what, line) in [
            (PACKAGE, "start org.example.app\n"),
            (
                "org.example.app/org.other.Second",
                "start org.example.app/org.other.Second\n",
            ),
            (
                "org.example.app/.Second",
                "start org.example.app/org.example.app.Second\n",
            ),
        ] {
            let got = serve(root.bind(), Some("ok am: start x -> 2"));
            assert_eq!(
                attach(&root.0, &target(what), &[], WAITS).unwrap(),
                Attach::Started("ok am: start x -> 2".into())
            );
            assert_eq!(got.recv().unwrap(), line);
        }
    }

    /// `error`: final, the line shown (an older atld's `unknown command` too), never a spawn.
    #[test]
    fn a_refusal_is_shown() {
        let root = Root::new("refused");
        let _lock = atl_data_root::lock(&root.0).unwrap();
        let _got = serve(root.bind(), Some("error unknown command"));
        let e = text(root.package(WAITS));
        assert!(e.contains("org.example.app: error unknown command"), "{e}");
        assert!(
            e.contains(&format!("atld pid {}", std::process::id())),
            "{e}"
        );
    }

    /// `ending`, and a connection closed unanswered: wait for the lock, then spawn; a lock that stays is named.
    #[test]
    fn an_ending_atld_is_waited_out() {
        for (name, reply) in [("ending", Some("ending")), ("eof", None)] {
            let root = Root::new(name);
            let lock = atl_data_root::lock(&root.0).unwrap();
            let got = serve(root.bind(), reply);
            let teardown = std::thread::spawn(move || {
                got.recv().unwrap();
                std::thread::sleep(SHORT);
                drop(lock);
            });
            assert_eq!(root.package(WAITS).unwrap(), Attach::Free, "{name}");
            teardown.join().unwrap();

            let _lock = atl_data_root::lock(&root.0).unwrap();
            let _got = serve(root.bind(), reply);
            let e = text(root.package(Waits {
                release: SHORT,
                ..WAITS
            }));
            assert!(e.contains("still holds the root"), "{name}: {e}");
        }
    }

    /// Lock held, no socket yet (a stale file refuses the connect the same way): waited for; never there: the path is named; the holder gone meanwhile: spawn.
    #[test]
    fn a_starting_atld_is_waited_for() {
        for stale in [false, true] {
            let root = Root::new(if stale { "stale" } else { "starting" });
            let lock = atl_data_root::lock(&root.0).unwrap();
            if stale {
                drop(root.bind());
            }
            let e = text(root.package(Waits {
                bind: SHORT,
                ..WAITS
            }));
            let socket = atl_data_root::control_socket(&root.0);
            assert!(
                e.contains(&format!("no control socket at {}", socket.display())),
                "{e}"
            );
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(SHORT);
                    // the file goes before the bind, as atld wipes its root
                    serve(root.bind(), Some("ok")).recv().unwrap();
                });
                assert_eq!(root.package(WAITS).unwrap(), Attach::Started("ok".into()));
            });
            drop(std::fs::remove_file(&socket));
            std::thread::scope(|s| {
                s.spawn(move || {
                    std::thread::sleep(SHORT);
                    drop(lock);
                });
                assert_eq!(root.package(WAITS).unwrap(), Attach::Free);
            });
        }
    }

    /// An atld that never answers ends the wait.
    #[test]
    fn a_silent_atld_is_an_error() {
        let root = Root::new("silent");
        let _lock = atl_data_root::lock(&root.0).unwrap();
        let _listener = root.bind();
        let e = text(root.package(Waits {
            reply: SHORT,
            ..WAITS
        }));
        assert!(e.contains("no reply within"), "{e}");
    }

    /// What only a starting atld can take is refused by name before anything is sent; on a free root both pass.
    #[test]
    fn an_apk_and_start_settings_need_a_free_root() {
        let root = Root::new("inputs");
        let apk = Target::Apk {
            files: vec!["/x/base.apk".into()],
            package: PACKAGE.into(),
        };
        let given = ["--landlock".to_owned(), "--tilt-keys".to_owned()];
        assert_eq!(attach(&root.0, &apk, &given, WAITS).unwrap(), Attach::Free);
        let _lock = atl_data_root::lock(&root.0).unwrap();
        let got = serve(root.bind(), Some("ok 2h 0 idle 60"));
        let e = text(attach(&root.0, &apk, &[], WAITS));
        assert!(
            e.contains("installing an APK needs a free data root"),
            "{e}"
        );
        assert_eq!(got.recv().unwrap(), "status\n");
        let listener = root.bind();
        listener.set_nonblocking(true).unwrap();
        let e = text(attach(&root.0, &target(PACKAGE), &given, WAITS));
        assert!(
            e.contains("--landlock, --tilt-keys is set when atld starts"),
            "{e}"
        );
        assert!(
            e.contains(&format!("`atl stop --data-root {}`", root.0.display())),
            "{e}"
        );
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    /// Past its idle time and only optimising: without that job there would be no atld, so it is ended and the root is free.
    #[test]
    fn an_atld_only_optimising_makes_way_for_an_apk() {
        let root = Root::new("optimising");
        let apk = Target::Apk {
            files: vec!["/x/base.apk".into()],
            package: PACKAGE.into(),
        };
        let lock = atl_data_root::lock(&root.0).unwrap();
        let listener = root.bind();
        std::thread::scope(|s| {
            let asked = s.spawn(|| attach(&root.0, &apk, &[], WAITS));
            for (want, reply) in [
                ("status\n", "ok 2h 0 in-use optimising apps"),
                ("stop\n", "ok"),
            ] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&conn).read_line(&mut line).unwrap();
                assert_eq!(line, want);
                writeln!(conn, "{reply}").unwrap();
            }
            drop(lock);
            assert_eq!(asked.join().unwrap().unwrap(), Attach::Free);
        });
    }

    /// `atl stop` sends `stop` and returns once the lock is free; a lock that stays is an error naming the pid; a free root is not an error.
    #[test]
    fn stop_waits_for_the_lock() {
        let root = Root::new("stop");
        assert_eq!(stop(&root.0, WAITS).unwrap(), None);
        let me = std::process::id().to_string();
        let lock = atl_data_root::lock(&root.0).unwrap();
        let got = serve(root.bind(), Some("ok"));
        let teardown = std::thread::spawn(move || {
            let line = got.recv().unwrap();
            std::thread::sleep(SHORT);
            drop(lock);
            line
        });
        assert_eq!(stop(&root.0, WAITS).unwrap(), Some(me.clone()));
        assert_eq!(teardown.join().unwrap(), "stop\n");

        let _lock = atl_data_root::lock(&root.0).unwrap();
        let _got = serve(root.bind(), Some("ok"));
        let e = format!(
            "{:#}",
            stop(
                &root.0,
                Waits {
                    release: SHORT,
                    ..WAITS
                }
            )
            .unwrap_err()
        );
        assert!(
            e.contains(&format!("atld pid {me}")) && e.contains("still holds the root"),
            "{e}"
        );
    }

    /// `atl start` on a held root sends the value alone; an ending atld is waited out and the root is the caller's.
    #[test]
    fn a_running_atld_takes_a_new_idle_exit() {
        let root = Root::new("idle-exit");
        let lock = atl_data_root::lock(&root.0).unwrap();
        // `atl start` without a value: atld reads the setting and answers it
        let got = serve(root.bind(), Some("ok 2h"));
        assert_eq!(
            set_idle_exit(&root.0, IdleExitArg::Setting, &[], WAITS).unwrap(),
            Some((
                std::process::id().to_string(),
                IdleExit::After(Duration::from_secs(7200))
            ))
        );
        assert_eq!(got.recv().unwrap(), "idle-exit setting\n");
        let got = serve(root.bind(), Some("ending"));
        let teardown = std::thread::spawn(move || {
            got.recv().unwrap();
            drop(lock);
        });
        assert_eq!(
            set_idle_exit(&root.0, IdleExitArg::Value(IdleExit::Never), &[], WAITS).unwrap(),
            None
        );
        teardown.join().unwrap();
    }

    /// The text of each state of `atl status`; a reply that is not one is an error.
    #[test]
    fn status_reads_the_reply() {
        let root = Root::new("status");
        let none = status(&root.0, WAITS).unwrap();
        assert_eq!(none, Status::NotRunning);
        assert_eq!(none.to_string(), "not running");
        let _lock = atl_data_root::lock(&root.0).unwrap();
        let pid = std::process::id();
        for (reply, text) in [
            (
                "ok never 0 idle",
                "idle-exit never, idle (no app process)".to_owned(),
            ),
            (
                "ok 2h 0 idle 7140",
                "idle-exit 2h, idle (no app process), ends in 1h59m".to_owned(),
            ),
            (
                "ok 2h 1 in-use window of a.b",
                "idle-exit 2h, 1 app process, in use: window of a.b".to_owned(),
            ),
            (
                "ok 90s 3 idle 65",
                "idle-exit 90s, idle (3 app processes), ends in 1m5s".to_owned(),
            ),
            ("ending", "ending".to_owned()),
        ] {
            let got = serve(root.bind(), Some(reply));
            assert_eq!(
                status(&root.0, WAITS).unwrap().to_string(),
                format!("atld pid {pid}, {text}")
            );
            assert_eq!(got.recv().unwrap(), "status\n");
        }
        let _got = serve(root.bind(), Some("error unknown command"));
        let e = format!("{:#}", status(&root.0, WAITS).unwrap_err());
        assert!(e.contains("error unknown command"), "{e}");
    }
}
