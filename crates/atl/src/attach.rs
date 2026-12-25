// SPDX-License-Identifier: AGPL-3.0-or-later
//! `atl run` on a data root an atld already holds: the start goes to that atld's control socket instead of a second atld, which could only fail on the lock.
//! Liveness is the lock (the kernel drops it with the process), the channel is the socket: a socket file alone proves nothing, a crash leaves it behind.

use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl_data_root::holder::{BIND_WAIT, ENDING, RELEASE_WAIT, REPLY_WAIT, holder};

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
    /// `start` sent, no reply yet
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

/// One `start` on a connected socket.
enum Reply {
    Line(String),
    /// `ending`, or the connection closed unanswered: atld is going.
    Ending,
}

/// Has the atld holding `data_root` start `target`. `given`: the start settings on the command line; they are the running atld's own, fixed at its start, so naming one is refused, not ignored.
pub fn attach(data_root: &Path, target: &Target, given: &[String], waits: Waits) -> Result<Attach> {
    let socket = atl_data_root::control_socket(data_root);
    // one pass per holder: a pid that changes meanwhile is another client's atld, joined in its turn
    'holder: loop {
        let Some(pid) = holder(data_root)? else {
            return Ok(Attach::Free);
        };
        let held = format!(
            "data root {}: in use by atld pid {pid}",
            data_root.display()
        );
        if let Target::Apk { .. } = target {
            bail!(
                "{held}: installing an APK needs a free data root (close its apps first); an installed app joins by its package name"
            );
        }
        ensure!(
            given.is_empty(),
            "{held}: {} is set when atld starts and cannot change for a running one",
            given.join(", ")
        );
        let same = |now: &Option<String>| now.as_deref() == Some(pid.as_str());
        let bound = Instant::now() + waits.bind;
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(s) => break s,
                // no file, or the one a crashed run left: this atld has not bound its own yet
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("{held}: connecting {}", socket.display()));
                }
            }
            if !same(&holder(data_root)?) {
                continue 'holder;
            }
            ensure!(
                Instant::now() < bound,
                "{held}: no control socket at {} within {:?}",
                socket.display(),
                waits.bind
            );
            std::thread::sleep(POLL);
        };
        match start(stream, &target.launch(), waits.reply)
            .with_context(|| format!("{held}: starting {}", target.launch()))?
        {
            Reply::Line(line) if line == "ok" || line.starts_with("ok ") => {
                return Ok(Attach::Started(line));
            }
            Reply::Line(line) => bail!("{held}: {}: {line}", target.launch()),
            Reply::Ending => {}
        }
        let freed = Instant::now() + waits.release;
        while same(&holder(data_root)?) {
            ensure!(
                Instant::now() < freed,
                "{held}: it is ending but still holds the root after {:?}",
                waits.release
            );
            std::thread::sleep(POLL);
        }
    }
}

fn start(mut stream: UnixStream, launch: &str, wait: Duration) -> Result<Reply> {
    // a peer that is gone: atld exited between the connect and the reply
    let gone = |e: &std::io::Error| {
        matches!(
            e.kind(),
            ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof
        )
    };
    stream.set_read_timeout(Some(wait))?;
    if let Err(e) = writeln!(stream, "start {launch}") {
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
        let listener = root.bind();
        listener.set_nonblocking(true).unwrap();
        let e = text(attach(&root.0, &apk, &[], WAITS));
        assert!(
            e.contains("installing an APK needs a free data root"),
            "{e}"
        );
        let e = text(attach(&root.0, &target(PACKAGE), &given, WAITS));
        assert!(
            e.contains("--landlock, --tilt-keys is set when atld starts"),
            "{e}"
        );
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}
