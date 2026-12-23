// SPDX-License-Identifier: AGPL-3.0-or-later
//! Test-host locks: one command at a time on a remote test host, an exclusive flock on `<workspace>/out/<lock>`.
//! `remote` takes its host's lock ([`take`]) inside the mounted namespace and frees it when the command ends. Lock order: job lease -> store admission (delta.rs) -> mount lock -> host lock -> CPU pool.
//! Never take one before the store's queue (`flock out/<host>.lock cargo xtask ...`): the queue's head may wait for a job that waits for that host. A command started that way still ends: [`Outer::Host`] waits for nothing the store holds.
//! A shell that reaches a host without xtask (a plain `ssh`) takes the same file with flock(1).

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use atl_flock::{Flock, Mode};

use crate::{cargo_lock, delta};

/// Known test hosts: lock file, the ssh aliases that reach that one machine. Another alias gets a lock of its own ([`lock_name`]).
const HOSTS: [(&str, &[&str]); 5] = [
    ("laptop.lock", &["laptop", "laptop_local"]),
    ("sifive.lock", &["sifive"]),
    ("k3.lock", &["k3"]),
    (
        "qilai.lock",
        &["qilai", "qilai-serial", "qilai-serial-link"],
    ),
    ("rvvm.lock", &["rvvm"]),
];

/// Whether `name` is a known host's lock file in `out/` (out_tasks.rs: never removable).
pub(crate) fn is_known(name: &str) -> bool {
    HOSTS.iter().any(|(lock, _)| *lock == name)
}

/// The lock file of `alias`. An unknown alias is prefixed: alias `land` must not name land's lock.
fn lock_name(alias: &str) -> String {
    HOSTS
        .iter()
        .find(|(_, aliases)| aliases.contains(&alias))
        .map_or_else(
            || format!("host-{alias}.lock"),
            |(lock, _)| (*lock).to_owned(),
        )
}

fn path_of(ws: &Path, name: &str) -> PathBuf {
    ws.join("out").join(name)
}

/// The known host locks this process tree holds.
fn held(ws: &Path) -> Result<Vec<&'static str>> {
    let mut names = Vec::new();
    for (name, _) in HOSTS {
        if delta::held_by_tree(&path_of(ws, name))? {
            names.push(name);
        }
    }
    Ok(names)
}

/// A lock outside the store's queue that this process tree already holds (taken by a parent before xtask started): whoever waits for that lock may hold what the queue waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outer {
    None,
    /// Land's queue lock. Only land's queue waits for it, holding nothing: others' reservations and mounts end without it.
    Land,
    /// A test host's lock. A mounted `remote` may wait for it with its reservation and mount lock held: neither is waited for either.
    Host,
}

/// The outer lock of this process: a host lock before land's, as the stricter one.
pub(crate) fn outer(ws: &Path) -> Result<Outer> {
    Ok(if !held(ws)?.is_empty() {
        Outer::Host
    } else if delta::held_by_tree(&delta::land_lock_path(ws))? {
        Outer::Land
    } else {
        Outer::None
    })
}

/// Takes the lock of test host `alias`, waiting for its holder (one line names it, one says the wait's length). None: this process tree holds it already (`remote test scenarios` over its `run-apk` rows, a shell's flock around xtask).
/// A command names one host, so it takes one lock. One whose tree holds another host's lock is refused instead of waiting: two such commands in opposite order would wait for each other.
pub fn take(ws: &Path, alias: &str) -> Result<Option<Flock>> {
    let name = lock_name(alias);
    let path = path_of(ws, &name);
    if delta::held_by_tree(&path)? {
        println!("remote: host lock out/{name}: this command's process tree holds it already");
        return Ok(None);
    }
    let flock = || format!("flock {}", path.display());
    if let Some(lock) =
        Flock::try_take(delta::open_lock(&path)?, Mode::Exclusive).with_context(flock)?
    {
        return Ok(Some(lock));
    }
    // the recorded taker may have left the lock to its children (`exec 9>lock; flock 9`): then the fd's holders
    let holder = match cargo_lock::holder(&path) {
        Some(h) => format!("held by {h}"),
        None => delta::holders_text(&delta::holders(&path, 0)?),
    };
    let others = held(ws)?;
    ensure!(
        others.is_empty(),
        "host lock out/{name} is busy ({holder}) and this command's process tree holds out/{}: waiting could deadlock; run it without that lock",
        others.join(", out/")
    );
    println!("remote: waiting for host lock out/{name}, {holder}");
    let since = Instant::now();
    let lock = Flock::take(delta::open_lock(&path)?, Mode::Exclusive).with_context(flock)?;
    println!(
        "remote: host lock out/{name} taken after {:.0} s",
        since.elapsed().as_secs_f64()
    );
    Ok(Some(lock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};

    const WS: &str = "XTASK_TEST_HOST_LOCK_WS";
    const ALIAS: &str = "XTASK_TEST_HOST_LOCK_ALIAS";

    fn workspace(tag: &str) -> PathBuf {
        let ws = std::env::temp_dir().join(format!("xtask-host-lock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("out")).unwrap();
        ws
    }

    /// The other process of the tests below: takes the lock as `remote` does, prints `ran`.
    #[test]
    #[ignore = "a child process of this module's tests"]
    fn child_takes_the_lock() {
        let ws = PathBuf::from(std::env::var_os(WS).expect("started by a test"));
        println!("outer {:?}", outer(&ws).unwrap());
        match take(&ws, &std::env::var(ALIAS).unwrap()) {
            Ok(_lock) => println!("ran"),
            Err(e) => println!("refused: {e:#}"),
        }
    }

    /// `sh -c script` whose `"$@"` is [`child_takes_the_lock`] for `alias`, `$LOCKS` the lock dir. timeout(1): a child that waits for its own tree ends red, not never.
    fn child(ws: &Path, alias: &str, script: &str) -> Command {
        let mut c = Command::new("timeout");
        c.args(["20", "sh", "-c", script, "sh"])
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("host_lock::tests::child_takes_the_lock")
            .env(WS, ws)
            .env(ALIAS, alias)
            .env("LOCKS", ws.join("out"))
            .stdout(Stdio::piped());
        c
    }

    /// Another process tree holding `lock` until dropped: a shell reading the pipe this test keeps.
    struct Other(std::process::Child);

    impl Other {
        fn on(ws: &Path, lock: &str) -> Other {
            let mut c = Command::new("sh")
                .args(["-c", "exec 9>\"$1\"; flock 9; echo held; read -r _", "sh"])
                .arg(path_of(ws, lock))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut said = String::new();
            BufReader::new(c.stdout.take().unwrap())
                .read_line(&mut said)
                .unwrap();
            assert_eq!(said, "held\n");
            Other(c)
        }
    }

    impl Drop for Other {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    fn output(mut c: Command) -> String {
        String::from_utf8(c.output().unwrap().stdout).unwrap()
    }

    /// Two processes, one host: the second names the holder, runs only after the first lets go. Break (no lock taken): `ran` with no wait line.
    #[test]
    fn a_second_process_waits_for_the_host_and_then_runs() {
        let ws = workspace("contend");
        let first = Other::on(&ws, "laptop.lock");
        // the other alias of the same machine
        let mut second = child(&ws, "laptop_local", "exec \"$@\"").spawn().unwrap();
        let mut lines = BufReader::new(second.stdout.take().unwrap());
        let mut seen = String::new();
        while !seen.contains("waiting for host lock") {
            assert_ne!(lines.read_line(&mut seen).unwrap(), 0, "no wait: {seen}");
        }
        assert!(
            seen.contains(&format!(
                "out/laptop.lock, held by pid {} `sh",
                first.0.id()
            )),
            "{seen}"
        );
        assert!(!seen.contains("ran"), "{seen}");
        drop(first);
        lines.read_to_string(&mut seen).unwrap();
        assert!(second.wait().unwrap().success());
        assert!(seen.contains("out/laptop.lock taken after"), "{seen}");
        assert!(seen.contains("\nran\n"), "{seen}");
        std::fs::remove_dir_all(&ws).unwrap();
    }

    /// A lock the command's own tree holds is not waited for: an inherited fd whose taker is gone (`exec 9>`), flock(1) around it, flock(1) that keeps the fd to itself (`-o`).
    /// Breaks: no fd check -> the first hangs; no ancestor check -> the last does.
    #[test]
    fn a_tree_does_not_wait_for_its_own_lock() {
        let ws = workspace("tree");
        for script in [
            "exec 9>\"$LOCKS/sifive.lock\"; flock 9; exec \"$@\"",
            "flock \"$LOCKS/sifive.lock\" \"$@\"",
            "flock -o \"$LOCKS/sifive.lock\" \"$@\"",
        ] {
            let out = output(child(&ws, "sifive", script));
            assert!(out.contains("outer Host"), "{script}: {out}");
            assert!(out.contains("holds it already"), "{script}: {out}");
            assert!(out.contains("\nran\n"), "{script}: {out}");
        }
        std::fs::remove_dir_all(&ws).unwrap();
    }

    /// With another host's lock held by its tree, a command takes a free lock and is refused on a busy one. Break (it waits): timeout, no `refused`.
    #[test]
    fn a_second_host_is_never_waited_for() {
        let ws = workspace("two-hosts");
        let script = "flock \"$LOCKS/sifive.lock\" \"$@\"";
        let out = output(child(&ws, "k3", script));
        assert!(out.contains("\nran\n"), "{out}");
        let busy = Other::on(&ws, "k3.lock");
        let out = output(child(&ws, "k3", script));
        assert!(out.contains("refused: host lock out/k3.lock"), "{out}");
        assert!(out.contains("holds out/sifive.lock"), "{out}");
        drop(busy);
        std::fs::remove_dir_all(&ws).unwrap();
    }

    /// Land's lock is the outer lock only without a host's; a lock another tree holds is none.
    #[test]
    fn the_outer_lock_is_the_one_this_tree_holds() {
        let ws = workspace("outer");
        for (script, want) in [
            ("exec \"$@\"", "outer None"),
            ("flock \"$LOCKS/land.lock\" \"$@\"", "outer Land"),
            (
                "flock \"$LOCKS/land.lock\" flock \"$LOCKS/k3.lock\" \"$@\"",
                "outer Host",
            ),
        ] {
            // a free host: only `outer` is judged here
            let out = output(child(&ws, "laptop", script));
            assert!(out.contains(want), "{script}: {out}");
        }
        let _other = Other::on(&ws, "k3.lock");
        let out = output(child(&ws, "laptop", "exec \"$@\""));
        assert!(out.contains("outer None"), "{out}");
        std::fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn an_unknown_alias_has_a_lock_of_its_own() {
        assert_eq!(lock_name("laptop_local"), "laptop.lock");
        assert_eq!(lock_name("qilai-serial"), "qilai.lock");
        assert_eq!(lock_name("land"), "host-land.lock");
        assert!(is_known("k3.lock") && !is_known("land.lock"));
    }
}
