// SPDX-License-Identifier: AGPL-3.0-or-later
//! `atl_bionic_mallopt` as the guest's bionic caller sees it, through the exported C symbol. Expected values: scudo's `mallopt` (`wrappers_c.inc`) and bionic's malloc.h option numbers (`M_DECAY_TIME` -100, `M_PURGE` -101, `M_PURGE_ALL` -104, `M_LOG_STATS` -205), never this crate's. The option table itself is the unit test in `mallopt.rs`; this one proves the export and that a purge leaves live blocks intact.
#![allow(unsafe_code, reason = "calls the exported C symbol")]

use std::ffi::c_int;

// the exports live in the crate; nothing else of it is named here
use atl_bionic as _;

unsafe extern "C" {
    #[link_name = "atl_bionic_mallopt"]
    fn exported(option: c_int, value: c_int) -> c_int;
}

fn mallopt(option: c_int, value: c_int) -> c_int {
    // SAFETY: two plain ints; the call only trims glibc's heap
    unsafe { exported(option, value) }
}

#[test]
fn purge_answers_one() {
    // a heap with free memory to give back: many small blocks, every other one freed
    let blocks: Vec<Vec<u8>> = (0..4096).map(|_| vec![1u8; 512]).collect();
    let kept: Vec<Vec<u8>> = blocks.into_iter().step_by(2).collect();
    assert_eq!((mallopt(-101, 0), mallopt(-104, 0)), (1, 1));
    assert!(
        kept.iter().all(|b| b.iter().all(|&x| x == 1)),
        "trim keeps live blocks"
    );
}

#[test]
fn decay_time_takes_bionic_values_only() {
    let answers = [-1, 0, 1, 2, -2].map(|v| mallopt(-100, v));
    assert_eq!(answers, [1, 1, 1, 0, 0]);
}

#[test]
fn log_stats_answers_one() {
    assert_eq!(mallopt(-205, 0), 1);
}

#[test]
fn other_options_answer_zero() {
    // glibc's M_TRIM_THRESHOLD (-1), M_ARENA_MAX (-8) and M_MXFAST (1), which glibc accepts with 1: scudo's default answers 0
    for option in [-1, -8, 1] {
        assert_eq!(mallopt(option, 0), 0, "option {option}");
    }
}
