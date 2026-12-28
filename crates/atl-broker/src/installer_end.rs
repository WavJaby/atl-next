// SPDX-License-Identifier: AGPL-3.0-or-later
//! How an installer run ended, as a scan and a session take it. The installer (atl-app-launcher installer.rs) exits 0 with its frames when the package parses, and exits 1 with a verdict on stderr when it does not: the parser's `parse error <code>: <message>`, or the native-code choice's `native error <code>: <name>` (PMS's PackageManagerException, e.g. -113 no matching ABI, -131 multi-arch mismatch). Any other end has no verdict: a signal death (a seccomp kill is SIGSYS, named with its audit record by `death`) or an exit without one. PMS skips only a package that fails to parse (InstallPackageHelper "Failed to parse"); a killed installer is AOSP's "Unexpected exception occurred while parsing", which fails the start.

use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::ExitStatus;

use crate::Profile;
use crate::control::{MAX_ERROR_TEXT, ScanEnd, keep_tail};
use crate::seccomp::death;

/// The head of a failed run's text: `atl-installer exited <status>`. The billing harness (xtask-harness billing.rs) finds a run's first error by it.
pub const HEAD: &str = "atl-installer exited";

/// The verdict markers: `parse error <code>: <message>` (a negative INSTALL_PARSE_FAILED_* value) and `native error <code>: <name>` (an INSTALL_FAILED_* value of the native-code choice, the PackageManagerException of derivePackageAbi).
const VERDICT_MARKERS: [&str; 2] = ["parse error ", "native error "];

/// The verdict line: a marker of [`VERDICT_MARKERS`], a code, then `: `. A line that only contains the words is not one.
fn is_verdict(line: &str) -> bool {
    VERDICT_MARKERS.iter().any(|marker| {
        let Some((_, rest)) = line.split_once(marker) else {
            return false;
        };
        let Some((code, _)) = rest.split_once(": ") else {
            return false;
        };
        let digits = code.strip_prefix('-').unwrap_or(code);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// How an installer run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallerEnd {
    /// Exit 0: the frames are the package.
    Parsed,
    /// The parser's verdict: the package does not parse. A scan skips it; a session fails.
    Refused(String),
    /// No verdict: a signal death or an exit without one. Starts with [`HEAD`]. A scan fails the start; a session fails.
    Failed(String),
}

impl InstallerEnd {
    /// The end of `installer`'s run that exited `status` with `stderr`.
    pub fn of(status: &ExitStatus, stderr: &str, installer: &Path) -> InstallerEnd {
        if status.success() {
            return InstallerEnd::Parsed;
        }
        let stderr = stderr.trim();
        // the verdict counts from a clean exit 1 only: a parser that printed it and then died is a failure, not a refusal
        if status.code() == Some(1)
            && let Some(line) = stderr.lines().find(|l| is_verdict(l))
        {
            return InstallerEnd::Refused(keep_tail(line.trim(), MAX_ERROR_TEXT));
        }
        let why = match death(Profile::Installer, status) {
            Some(line) => line,
            None if status.signal().is_some() => format!(
                "killed by a signal, not a seccomp kill: dmesg for {}",
                installer.display()
            ),
            None => "no parse verdict".to_owned(),
        };
        // the head and the reason stay whole; the stderr's end fills the rest of the bound (its last lines carry the failure)
        let first = format!("{}: {why}", head(status));
        let room = MAX_ERROR_TEXT.saturating_sub(first.len() + "\n".len());
        InstallerEnd::Failed(format!("{first}\n{}", keep_tail(stderr, room)))
    }

    /// The scan of `dir`'s end (control `ScanMany`): the frames file at `frames` when parsed, the verdict as `Refused`, else an error naming the package and the end.
    pub fn scan_end(&self, dir: &str, frames: &str) -> ScanEnd {
        match self {
            InstallerEnd::Parsed => ScanEnd::Staged {
                frames: frames.to_owned(),
            },
            InstallerEnd::Refused(verdict) => ScanEnd::Refused {
                message: verdict.clone(),
            },
            InstallerEnd::Failed(text) => ScanEnd::Failed {
                message: format!("scan {dir}: {text}"),
            },
        }
    }
}

/// `atl-installer exited <status>`: the head of a refusal's or a failure's text (a session's error starts with it too).
pub fn head(status: &ExitStatus) -> String {
    format!("{HEAD} {status}")
}

#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "a test: the installer's end is a real child (sh kills itself or exits with a verdict); no runtime process starts"
)]
mod tests {
    use super::*;
    use crate::control::Response;
    use std::process::Command;

    /// A real child running `script` under sh: its status and stderr.
    fn ended(script: &str) -> (ExitStatus, String) {
        let out = Command::new("/bin/sh")
            .args(["-c", script])
            .output()
            .expect("sh");
        (
            out.status,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// A killed run's stderr beyond the bound is cut at its start, its end kept, and the reply that carries the text fits a packet.
    #[test]
    fn a_long_stderr_is_cut_to_fit_a_reply() {
        let (status, stderr) = ended("head -c 100000 /dev/zero | tr '\\0' x >&2; kill -s KILL $$");
        let InstallerEnd::Failed(text) =
            InstallerEnd::of(&status, &stderr, Path::new("/x/atl-installer"))
        else {
            panic!("a killed run fails");
        };
        assert!(text.starts_with(HEAD), "{:.60}", text);
        assert!(text.contains(" bytes cut] "), "{:.80}", text);
        assert!(text.ends_with('x'), "the end of the stderr is kept");
        let packet = serde_json::to_vec(&crate::control::Envelope {
            id: u64::MAX,
            body: &Response::Error { message: text },
        })
        .expect("encode");
        assert!(
            packet.len() <= crate::control::MAX_MESSAGE,
            "{} bytes",
            packet.len()
        );
    }

    fn of(script: &str) -> InstallerEnd {
        let (status, stderr) = ended(script);
        InstallerEnd::of(&status, &stderr, Path::new("/x/atl-installer"))
    }

    #[test]
    fn exit_zero_is_parsed() {
        assert_eq!(of("exit 0"), InstallerEnd::Parsed);
    }

    #[test]
    fn the_verdict_of_a_clean_exit_one_is_a_refusal() {
        assert_eq!(
            of("echo 'atl-installer: parse error -2: not an APK' >&2; exit 1"),
            InstallerEnd::Refused("atl-installer: parse error -2: not an APK".into())
        );
    }

    #[test]
    fn a_native_error_of_a_clean_exit_one_is_a_refusal() {
        let line = "atl-installer: The multiArch app's native libs don't support all the natively supported ABIs of the device.: native error -131: INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS";
        assert_eq!(
            of(&format!("echo \"{line}\" >&2; exit 1")),
            InstallerEnd::Refused(line.into())
        );
    }

    #[test]
    fn a_sigsys_end_fails_with_its_signal_and_audit_record() {
        // a real SIGSYS death, the signal a seccomp kill leaves
        let (status, stderr) = ended("kill -s SYS $$");
        let InstallerEnd::Failed(text) =
            InstallerEnd::of(&status, &stderr, Path::new("/x/atl-installer"))
        else {
            panic!("a SIGSYS end is a failure, not a refusal");
        };
        assert!(text.starts_with(&head(&status)), "{text}");
        assert!(text.contains("type=1326"), "{text}");
    }

    #[test]
    fn a_verdict_before_a_signal_death_is_a_failure() {
        // the parser printed its verdict, then died: no clean exit 1, so no refusal
        assert!(matches!(
            of("echo 'atl-installer: parse error -2: x' >&2; kill -s SEGV $$"),
            InstallerEnd::Failed(_)
        ));
    }

    #[test]
    fn words_that_are_not_a_verdict_fail() {
        assert!(matches!(
            of("echo 'atl-installer: XML parse error at line 3' >&2; exit 1"),
            InstallerEnd::Failed(_)
        ));
    }

    #[test]
    fn an_exit_without_a_verdict_fails() {
        assert!(matches!(
            of("echo 'atl-installer: create_vm failed' >&2; exit 1"),
            InstallerEnd::Failed(_)
        ));
    }
}
