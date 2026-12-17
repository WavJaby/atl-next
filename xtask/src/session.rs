// SPDX-License-Identifier: AGPL-3.0-or-later
//! An interactive run-apk session's wire protocol and its client (`cargo xtask session DIR <command>`). The server is the harness's (xtask-harness drive.rs `serve`), started by `run-apk --interactive DIR`
//! or `remote run-apk --interactive DIR`; it answers on `DIR/control.sock` ([`CONTROL`]). The client is here, not in the harness: it runs outside the build namespace, which a running session's
//! checkout holds (delta.rs mount lock), and it needs nothing the product build makes.
//! Wire: one connection per command; the client writes the command line, the server answers one head line ([`Reply`]), for a picture followed by its PNG bytes.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

/// The session's socket in its dir: the run's server binds it locally; a remote run's is an ssh forward to the target agent's.
pub const CONTROL: &str = "control.sock";

/// The grammar (`cargo xtask session --help`).
pub const GRAMMAR: &str = "Sends one command to the interactive run-apk session serving DIR (`run-apk --interactive DIR`, or `remote run-apk --interactive DIR`) and prints its answer when the command is done:
`session: ok <step>` (exit 0), `session: error <why>` (exit 1; the session goes on), or `session: shot <DIR>/shot-<n>.png <W>x<H>` (written here, whatever host runs the app).
Commands: any one-line `--drive` step (`run-apk --help`: tap X Y, swipe X1 Y1 X2 Y2 MS (a drag: lists scroll), touch, touch-swipe, key NAME, key-down, key-up, leave, wait MS, wait-frames, wait-log, wait-changed, wait-stable, mark, expect-*, resize) | `shot` (the window content only, never the desktop) | `info` (content size and the coordinate frame) | `quit` (stops the app; the run prints its verdict).
Coordinates: pixels of the latest `shot` PNG, scaled per axis to the live content, so a point read off the picture lands where it was seen whatever the density or window scale; before any shot, the content's physical pixels (`--pointer`'s unit).";

/// A reply's head line.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The command ran; what it did.
    Ok(String),
    /// It did not (a bad line, a failed step); why, one line.
    Error(String),
    /// A picture of `width` x `height`, `len` PNG bytes after the line; `blank`: one colour.
    Png {
        width: u32,
        height: u32,
        len: usize,
        blank: bool,
    },
}

impl Reply {
    /// The head line, without its newline.
    pub fn line(&self) -> String {
        match self {
            Reply::Ok(text) => format!("ok {text}"),
            // one line: the client reads one
            Reply::Error(why) => format!("error {}", why.replace('\n', "; ")),
            Reply::Png {
                width,
                height,
                len,
                blank,
            } => format!(
                "png {width} {height} {len}{}",
                if *blank { " blank" } else { "" }
            ),
        }
    }

    /// Reads a head line; an empty one is no answer.
    pub fn parse(line: &str) -> Result<Reply> {
        let line = line.trim_end();
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        Ok(match kind {
            "ok" => Reply::Ok(rest.to_owned()),
            "error" => Reply::Error(rest.to_owned()),
            "png" => {
                let f: Vec<&str> = rest.split(' ').collect();
                let (width, height, len, blank) = match f.as_slice() {
                    [w, h, len] => (w, h, len, false),
                    [w, h, len, "blank"] => (w, h, len, true),
                    _ => bail!("a png reply without its size: {line:?}"),
                };
                let num = |s: &str| {
                    s.parse::<u64>()
                        .with_context(|| format!("{s:?} in {line:?}"))
                };
                Reply::Png {
                    width: u32::try_from(num(width)?)?,
                    height: u32::try_from(num(height)?)?,
                    len: usize::try_from(num(len)?)?,
                    blank,
                }
            }
            "" => bail!("no answer (the app is not ready yet, or the session ended)"),
            _ => bail!("not a reply: {line:?}"),
        })
    }
}

/// One command's round trip on the socket `sock`: the reply and the reader holding what follows its line.
fn exchange(sock: &Path, line: &str) -> Result<(Reply, BufReader<UnixStream>)> {
    let mut stream = UnixStream::connect(sock).with_context(|| {
        format!(
            "no session serves {} (not started, not ready yet, or ended)",
            sock.display()
        )
    })?;
    writeln!(stream, "{line}")?;
    let mut r = BufReader::new(stream);
    let mut head = String::new();
    r.read_line(&mut head)?;
    let reply = Reply::parse(&head).with_context(|| sock.display().to_string())?;
    Ok((reply, r))
}

/// The `ok` text of `line` from the session on `sock`; any other reply, or none, is an error (a remote run's readiness probe).
pub fn ask(sock: &Path, line: &str) -> Result<String> {
    match exchange(sock, line)?.0 {
        Reply::Ok(text) => Ok(text),
        other => bail!("{line}: {}", other.line()),
    }
}

/// `cargo xtask session DIR WORDS...`: one command to the session serving `DIR`, its reply printed; a picture is written to `DIR/shot-<n>.png`.
pub fn send(dir: &Path, words: &[String]) -> Result<ExitCode> {
    // a word with a space was one shell word: quoted again, as the drive grammar reads it
    let line = words
        .iter()
        .map(|w| {
            if w.contains(char::is_whitespace) {
                format!("\"{w}\"")
            } else {
                w.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let (reply, mut r) = exchange(&dir.join(CONTROL), &line)?;
    match reply {
        Reply::Ok(text) => {
            println!("session: ok {text}");
            Ok(ExitCode::SUCCESS)
        }
        Reply::Error(why) => {
            println!("session: error {why}");
            Ok(ExitCode::FAILURE)
        }
        Reply::Png {
            width,
            height,
            len,
            blank,
        } => {
            let mut png = vec![0; len];
            r.read_exact(&mut png)?;
            let path = next_shot(dir)?;
            std::fs::write(&path, &png).with_context(|| format!("writing {}", path.display()))?;
            let blank = if blank { " (one colour)" } else { "" };
            println!("session: shot {} {width}x{height}{blank}", path.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `dir/shot-<n>.png`, n = 1 + the highest there.
fn next_shot(dir: &Path) -> Result<PathBuf> {
    let mut n = 0;
    for entry in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let name = entry?.file_name();
        if let Some(k) = name.to_str().and_then(|s| {
            s.strip_prefix("shot-")?
                .strip_suffix(".png")?
                .parse::<u32>()
                .ok()
        }) {
            n = n.max(k);
        }
    }
    Ok(dir.join(format!("shot-{:03}.png", n + 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_read_back_as_written() {
        for reply in [
            Reply::Ok("Tap(1.0, 2.0)".to_owned()),
            Reply::Error("no key named \"x\"".to_owned()),
            Reply::Png {
                width: 1440,
                height: 900,
                len: 12345,
                blank: false,
            },
            Reply::Png {
                width: 4,
                height: 2,
                len: 70,
                blank: true,
            },
        ] {
            assert_eq!(Reply::parse(&reply.line()).unwrap(), reply);
        }
        assert_eq!(Reply::Error("a\nb".to_owned()).line(), "error a; b");
        for bad in ["", "png 4 2", "png 4 2 70 dark", "maybe yes"] {
            assert!(Reply::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn shots_are_numbered_past_the_highest() {
        let dir = std::env::temp_dir().join(format!("atl-session-shots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(next_shot(&dir).unwrap(), dir.join("shot-001.png"));
        for name in ["shot-007.png", "shot-x.png", "other.png"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        assert_eq!(next_shot(&dir).unwrap(), dir.join("shot-008.png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
