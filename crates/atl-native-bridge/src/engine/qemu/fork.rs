// SPDX-License-Identifier: AGPL-3.0-or-later
//! The guest fork bracket: the QEMU engine's `fork_start` / `fork_end` around the host `fork()`.

use super::{engine, unsupported};

/// Runs `fork` (the host's) between `fork_start` and `fork_end`, from the forking guest thread inside its trap. The caller holds its own locks already (atl_engine.h).
pub(crate) fn around(fork: impl FnOnce() -> i32) -> i32 {
    let e = engine();
    let (Some(start), Some(end)) = (e.table.fork_start, e.table.fork_end) else {
        unsupported("engine table has no fork_start / fork_end")
    };
    // SAFETY: the handle is the one create returned; this thread has a guest CPU (it came from the guest's fork).
    unsafe { start(e.handle) };
    let pid = fork();
    // SAFETY: as above, after start.
    unsafe { end(e.handle, pid) };
    pid
}
