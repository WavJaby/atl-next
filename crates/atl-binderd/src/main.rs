// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-binderd: binderd as its own process, for tests until atld hosts it. Its stdin is the admin connection (a SOCK_SEQPACKET socket): the harness registers each process there (`server::encode_register` + the process's control connection as fd).
//! Exits when stdin closes, printing on stderr one `binderd: <counter> <n>` line per nonzero counter (core rejections, protocol faults), then `binderd: exit (<n> nonzero counters)`.
#![forbid(unsafe_code)]

use std::io::Write;
use std::os::fd::AsFd;
use std::process::ExitCode;

use atl_binderd::server::Server;

/// The line an orderly exit always ends with (xtask test app reads it from the run's binderd.log).
const EXIT_LINE: &str = "binderd: exit";
/// One line per registered control connection: `binderd: process <host pid> uid <uid> sandboxed <0|1>`.
const PROCESS_PREFIX: &str = "binderd: process ";

fn main() -> ExitCode {
    let admin = match rustix::io::fcntl_dupfd_cloexec(std::io::stdin().as_fd(), 3) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "binderd: stdin: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut server = match Server::new(admin) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "binderd: epoll: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = server.run();
    let mut err = std::io::stderr().lock();
    // not counters: who registered, one line per control connection (a gate counts a uid's lines against its processes)
    for (pid, uid, sandboxed) in server.registered() {
        let _ = writeln!(
            err,
            "{PROCESS_PREFIX}{pid} uid {uid} sandboxed {}",
            u8::from(*sandboxed)
        );
    }
    for (k, n) in server.core().rejects() {
        let _ = writeln!(err, "binderd: reject {k:?} {n}");
    }
    let mut lines = 0usize;
    for (k, n) in server.faults() {
        // hex: an ioctl code reads as its _IOC fields
        let _ = writeln!(err, "binderd: fault {k:x?} {n}");
        lines += 1;
    }
    lines += server.core().rejects().len();
    // always written: an orderly exit with every counter zero still says it ran to its end (a SIGKILL leaves no line)
    let _ = writeln!(err, "{EXIT_LINE} ({lines} nonzero counters)");
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(err, "binderd: wait: {e}");
            ExitCode::FAILURE
        }
    }
}
