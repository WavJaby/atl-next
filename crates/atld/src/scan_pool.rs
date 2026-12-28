// SPDX-License-Identifier: AGPL-3.0-or-later
//! The boot scan's parses at once (AOSP ParallelPackageParser): a bounded number of workers over the dirs, answers in the dirs' order.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

/// AOSP ParallelPackageParser.MAX_THREADS; fewer on a host with fewer cores.
const MAX_AT_ONCE: usize = 4;

/// How many installers this host runs at once.
pub fn width() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_AT_ONCE))
}

/// `run` over every item, at most `width` at once, the results in the items' order. `run` returns a failure as a value: one item's does not stop another's.
pub fn in_order<T: Sync, R: Send>(
    items: &[T],
    width: usize,
    run: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let (done, results) = mpsc::channel();
    std::thread::scope(|s| {
        for _ in 0..width.clamp(1, items.len().max(1)) {
            let (done, next, run) = (done.clone(), &next, &run);
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else {
                        break;
                    };
                    // the receiver lives until the scope ends
                    let _ = done.send((i, run(item)));
                }
            });
        }
    });
    drop(done);
    let mut results: Vec<(usize, R)> = results.into_iter().collect();
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// The first item ends last: it waits for every other item's end.
    #[test]
    fn results_keep_the_items_order_when_they_end_in_another() {
        let ended = (Mutex::new(Vec::new()), Condvar::new());
        let items = [0, 1, 2, 3, 4, 5];
        let out = in_order(&items, 3, |&i| {
            let (order, more) = &ended;
            let mut order = order.lock().unwrap();
            if i == 0 {
                order = more
                    .wait_timeout_while(order, WAIT, |o| o.len() < items.len() - 1)
                    .unwrap()
                    .0;
            }
            order.push(i);
            more.notify_all();
            i * 10
        });
        assert_eq!(out, [0, 10, 20, 30, 40, 50]);
        assert_eq!(ended.0.lock().unwrap().last(), Some(&0), "ran out of order");
    }

    /// Each item holds until `WIDTH` run together (so the width is used), and no more than that ever do.
    #[test]
    fn no_more_than_the_width_run_at_once() {
        const WIDTH: usize = 3;
        // (running, the most seen)
        let seen = (Mutex::new((0, 0)), Condvar::new());
        in_order(&[(); 12], WIDTH, |()| {
            let (count, more) = &seen;
            let mut c = count.lock().unwrap();
            c.0 += 1;
            c.1 = c.1.max(c.0);
            more.notify_all();
            let c = more.wait_timeout_while(c, WAIT, |c| c.1 < WIDTH).unwrap().0;
            drop(c);
            // room for a surplus worker to show itself
            std::thread::sleep(Duration::from_millis(20));
            count.lock().unwrap().0 -= 1;
        });
        assert_eq!(seen.0.lock().unwrap().1, WIDTH);
    }

    #[test]
    fn a_failed_item_does_not_disturb_the_others() {
        let out = in_order(&[1, 2, 3], 2, |&i| if i == 2 { Err(i) } else { Ok(i) });
        assert_eq!(out, [Ok(1), Err(2), Ok(3)]);
    }

    #[test]
    fn no_items_are_no_results() {
        assert!(in_order(&[(); 0], 4, |()| ()).is_empty());
    }
}
