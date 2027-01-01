// SPDX-License-Identifier: AGPL-3.0-or-later
//! NULL returns of guest path calls (patches/aosp/bionic `atl_null_return.h`), the last few per thread, printed by that thread's fatal-signal report only.
//! Static atomics, no lock, no TLS: the report reads them inside a signal handler. Threads share a slot row by tid modulo [`ROWS`]; a colliding thread overwrites the older entries.

use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};

const ROWS: usize = 64;
/// Entries a thread keeps.
const LAST: usize = 4;
/// Path bytes kept: the tail, which names the file.
const PATH: usize = 160;

struct Entry {
    /// 0 while empty or being written
    tid: AtomicU32,
    /// `function | errno << 8` (atl_null_return.h)
    op: AtomicU32,
    len: AtomicUsize,
    path: [AtomicU8; PATH],
}

struct Row {
    next: AtomicUsize,
    entries: [Entry; LAST],
}

static TABLE: [Row; ROWS] = [const {
    Row {
        next: AtomicUsize::new(0),
        entries: [const {
            Entry {
                tid: AtomicU32::new(0),
                op: AtomicU32::new(0),
                len: AtomicUsize::new(0),
                path: [const { AtomicU8::new(0) }; PATH],
            }
        }; LAST],
    }
}; ROWS];

/// Keeps one NULL return of thread `tid`.
pub(crate) fn record(tid: u32, op: u32, path: &[u8]) {
    let row = &TABLE[tid as usize % ROWS];
    let e = &row.entries[row.next.fetch_add(1, Ordering::Relaxed) % LAST];
    e.tid.store(0, Ordering::Release);
    let tail = &path[path.len().saturating_sub(PATH)..];
    for (to, from) in e.path.iter().zip(tail) {
        to.store(*from, Ordering::Relaxed);
    }
    e.len.store(tail.len(), Ordering::Relaxed);
    e.op.store(op, Ordering::Relaxed);
    e.tid.store(tid, Ordering::Release);
}

/// Writes thread `tid`'s kept returns, oldest first, one line each through `out`.
pub(crate) fn report(tid: u32, mut out: impl FnMut(&[u8])) {
    let row = &TABLE[tid as usize % ROWS];
    let next = row.next.load(Ordering::Relaxed);
    for i in 0..LAST {
        let e = &row.entries[next.wrapping_add(i) % LAST];
        if e.tid.load(Ordering::Acquire) != tid {
            continue;
        }
        let op = e.op.load(Ordering::Relaxed);
        let name = match op & 0xff {
            3 => "realpath",
            4 => "opendir",
            5 => "getcwd",
            6 => "fopen",
            _ => "?",
        };
        let mut line = [0u8; PATH + 96];
        let total = line.len();
        let mut w = &mut line[..];
        let _ = write!(
            w,
            "atl-native-bridge: null return: {name} errno {} path \"",
            op >> 8
        );
        for b in e.path.iter().take(e.len.load(Ordering::Relaxed)) {
            let _ = w.write_all(&[b.load(Ordering::Relaxed)]);
        }
        let _ = writeln!(w, "\"");
        let left = w.len();
        out(&line[..total - left]);
    }
}

#[cfg(test)]
mod tests {
    use super::{LAST, record, report};

    fn lines(tid: u32) -> Vec<String> {
        let mut out = Vec::new();
        report(tid, |l| out.push(String::from_utf8_lossy(l).into_owned()));
        out
    }

    /// The last [`LAST`] of a thread, oldest first; another thread sees none of them. ENOENT = 2.
    #[test]
    fn keeps_a_threads_last_returns() {
        let tid = 1_000_003;
        for i in 0..=LAST {
            record(tid, 6 | 2 << 8, format!("/f{i}").as_bytes());
        }
        let got = lines(tid);
        assert_eq!(got.len(), LAST);
        assert_eq!(
            got[0],
            "atl-native-bridge: null return: fopen errno 2 path \"/f1\"\n"
        );
        assert!(got[LAST - 1].ends_with("\"/f4\"\n"));
        assert!(lines(tid + 1).is_empty());
    }
}
