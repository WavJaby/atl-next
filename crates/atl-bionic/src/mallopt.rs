// SPDX-License-Identifier: AGPL-3.0-or-later
//! `mallopt` as bionic's allocator answers it (scudo, `wrappers_c.inc` `mallopt`), over glibc's heap, which has none of bionic's options.
//! `M_PURGE` / `M_PURGE_ALL` release free memory to the OS (`trim`) and answer 1; `M_DECAY_TIME` takes bionic's -1, 0 and 1 (answer 1, after a purge as scudo does before it changes the interval); `M_LOG_STATS` answers 1 (nothing is logged: glibc has no allocator statistics log).
//! Every other option answers 0, as scudo's `default:` does for what it does not tune, so glibc's own option numbers (`M_ARENA_MAX` -8 ...) never reach glibc.
//! Deviation, `M_DECAY_TIME` outside -1..=1: scudo `CHECK`-aborts the process, this answers 0. A caller's out-of-range value is its own bug; a provider that kills every ART process in it is not an answer the guest needs.

use core::ffi::c_int;

use crate::generated::mallopt::{M_DECAY_TIME, M_LOG_STATS, M_PURGE, M_PURGE_ALL};

/// `mallopt(option, value)`; `trim` releases the heap's free memory to the OS.
pub fn mallopt(option: c_int, value: c_int, trim: impl FnOnce()) -> c_int {
    match option {
        M_PURGE | M_PURGE_ALL => {
            trim();
            1
        }
        M_DECAY_TIME if matches!(value, -1..=1) => {
            trim();
            1
        }
        M_LOG_STATS => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::mallopt;
    use core::cell::Cell;

    /// (option, value, answer, purges) from scudo `wrappers_c.inc` `mallopt` and bionic malloc.h's option numbers (`M_DECAY_TIME` -100, `M_PURGE` -101, `M_PURGE_ALL` -104, `M_LOG_STATS` -205), never from this module.
    /// Unlisted options answer 0: glibc's `M_TRIM_THRESHOLD` (-1), `M_ARENA_MAX` (-8) and `M_MXFAST` (1), which glibc itself accepts with 1, and bionic's `M_MEMTAG_TUNING` (-102), `M_BIONIC_ZERO_INIT` (-203), which the guest's libc answers itself and never forwards.
    const CASES: &[(i32, i32, i32, u32)] = &[
        (-101, 0, 1, 1),
        (-101, 7, 1, 1),
        (-104, 0, 1, 1),
        (-100, -1, 1, 1),
        (-100, 0, 1, 1),
        (-100, 1, 1, 1),
        (-100, 2, 0, 0),
        (-100, -2, 0, 0),
        (-205, 0, 1, 0),
        (-1, 0, 0, 0),
        (-8, 4, 0, 0),
        (1, 8, 0, 0),
        (-102, 0, 0, 0),
        (-203, 1, 0, 0),
        (0, 0, 0, 0),
        (i32::MIN, 0, 0, 0),
    ];

    #[test]
    fn answers_as_scudo() {
        for &(option, value, answer, purges) in CASES {
            let trims = Cell::new(0u32);
            let got = mallopt(option, value, || trims.set(trims.get() + 1));
            assert_eq!(
                (got, trims.get()),
                (answer, purges),
                "mallopt({option}, {value})"
            );
        }
    }
}
