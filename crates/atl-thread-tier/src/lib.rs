// SPDX-License-Identifier: AGPL-3.0-or-later
//! Thread tiers ATL sets on its own threads, above what an app asked for: the sound output path, then the front app's frame chain.
//! Possible as far as the host's RLIMIT_NICE hard limit H allows: nice n needs H >= 20 - n (kernel `can_nice`), so H >= 30 gives both tiers, H 21-29 part of them, H <= 20 neither. Never an error: a thread that cannot be raised runs as it was.
//! A thread is raised only from a nice in (tier, birth], birth = the nice its process started at ([`record_birth_nice`], else 0): an app's own value above that wins, and a thread already higher stays.
//! In a process born in the background a thread the app put at that same value looks inherited, and is raised.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rustix::process::{Pid, getpriority_process, setpriority_process};

/// What a thread does for the person at the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Between the app's mixed samples and the audio server: a late buffer is heard. Above the frame chain, as on Android; held whether the app is in front or not.
    SoundOutput,
    /// The chain that puts a frame on screen, while its app is in front.
    FrameChain,
}

impl Tier {
    /// -8 is AOSP's `THREAD_PRIORITY_URGENT_DISPLAY`; sound sits above it at -10, the floor of the usual grant (H = 30), in place of AOSP's `URGENT_AUDIO` -19.
    const fn wanted(self) -> i32 {
        match self {
            Tier::SoundOutput => -10,
            Tier::FrameChain => -8,
        }
    }

    /// The nice this tier gets under hard limit `h`; None: nothing to raise to.
    pub fn nice_for(self, h: u64) -> Option<i32> {
        let floor = 20 - i32::try_from(h.min(40)).expect("capped at 40");
        let nice = self.wanted().max(floor);
        (nice < 0).then_some(nice)
    }
}

/// RLIMIT_NICE's hard limit of this process, capped at 40 (unlimited counts as 40).
pub fn granted() -> u64 {
    rustix::process::getrlimit(rustix::process::Resource::Nice)
        .maximum
        .map_or(40, |h| h.min(40))
}

/// The one log line of what hard limit `h` gives.
pub fn describe(h: u64) -> String {
    let show = |t: Tier| {
        t.nice_for(h)
            .map_or_else(|| "as-asked".to_owned(), |n| n.to_string())
    };
    let hint = if Tier::SoundOutput.nice_for(h) == Some(Tier::SoundOutput.wanted()) {
        ""
    } else {
        " (games may stutter: docs/install.md, RLIMIT_NICE)"
    };
    format!(
        "thread tiers: granted={h} sound={} frame={}{hint}",
        show(Tier::SoundOutput),
        show(Tier::FrameChain)
    )
}

static BIRTH_NICE: AtomicI32 = AtomicI32::new(0);

/// Takes the calling thread's nice as the one this process was born at. Call once, before any thread of it has changed its priority.
pub fn record_birth_nice() {
    if let Ok(nice) = getpriority_process(None) {
        BIRTH_NICE.store(nice, Ordering::Relaxed);
    }
}

/// Whether a thread at `was`, in a process born at `birth`, goes to `nice`: above `birth` the value is the app's own.
fn raisable(nice: i32, was: i32, birth: i32) -> bool {
    nice < was && was <= birth
}

/// Raises `tid` (None: the calling thread) to `nice`; the nice it had, if it moved.
fn raise(tid: Option<Pid>, nice: i32) -> Option<i32> {
    let was = getpriority_process(tid).ok()?;
    if !raisable(nice, was, BIRTH_NICE.load(Ordering::Relaxed)) {
        return None;
    }
    setpriority_process(tid, nice).ok()?;
    Some(was)
}

/// Raises the calling thread to `tier` for good; threads it starts afterwards inherit the nice.
pub fn raise_current(tier: Tier) {
    if let Some(nice) = tier.nice_for(granted()) {
        raise(None, nice);
    }
}

/// One frame-chain thread and, while raised, the nice it had before.
struct Member {
    tid: Pid,
    was: Option<i32>,
}

struct FrameChain {
    front: bool,
    members: Vec<Member>,
}

static FRAME: Mutex<FrameChain> = Mutex::new(FrameChain {
    front: false,
    members: Vec::new(),
});

fn frame() -> MutexGuard<'static, FrameChain> {
    FRAME.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Member {
    fn set(&mut self, front: bool, nice: i32) {
        if front {
            if self.was.is_none() {
                self.was = raise(Some(self.tid), nice);
            }
        } else if let Some(was) = self.was.take()
            // a nice the app has set since is the app's
            && getpriority_process(Some(self.tid)) == Ok(nice)
        {
            // raising the number is always allowed; a thread that ended is gone either way
            let _ = setpriority_process(Some(self.tid), was);
        }
    }
}

/// Takes the thread out of the chain when it ends: its tid may name another thread afterwards.
struct Membership(Pid);

impl Drop for Membership {
    fn drop(&mut self) {
        frame().members.retain(|m| m.tid != self.0);
    }
}

thread_local! {
    static MEMBERSHIP: std::cell::OnceCell<Membership> = const { std::cell::OnceCell::new() };
}

/// The calling thread is on the frame chain: raised now and whenever the app comes to the front. Cheap after the first call.
pub fn join_frame_chain() {
    MEMBERSHIP.with(|cell| {
        cell.get_or_init(|| {
            let tid = rustix::thread::gettid();
            if let Some(nice) = Tier::FrameChain.nice_for(granted()) {
                let mut chain = frame();
                let mut member = Member { tid, was: None };
                member.set(chain.front, nice);
                chain.members.push(member);
            }
            Membership(tid)
        });
    });
}

/// The app came to the front or left it: its frame chain is raised or given back.
pub fn set_front(front: bool) {
    let Some(nice) = Tier::FrameChain.nice_for(granted()) else {
        return;
    };
    let mut chain = frame();
    if chain.front == front {
        return;
    }
    chain.front = front;
    for member in &mut chain.members {
        member.set(front, nice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kernel `can_nice`: nice n needs RLIMIT_NICE >= 20 - n; wanted -10 (sound) and -8 (frame).
    #[test]
    fn tiers_follow_the_hard_limit() {
        let at = |h| (Tier::SoundOutput.nice_for(h), Tier::FrameChain.nice_for(h));
        assert_eq!(at(0), (None, None));
        assert_eq!(at(20), (None, None));
        assert_eq!(at(25), (Some(-5), Some(-5)));
        assert_eq!(at(28), (Some(-8), Some(-8)));
        assert_eq!(at(30), (Some(-10), Some(-8)));
        assert_eq!(at(40), (Some(-10), Some(-8)));
        assert_eq!(at(u64::MAX), (Some(-10), Some(-8)));
    }

    #[test]
    fn the_line_warns_below_the_full_grant() {
        assert_eq!(describe(30), "thread tiers: granted=30 sound=-10 frame=-8");
        assert!(
            describe(0).starts_with("thread tiers: granted=0 sound=as-asked frame=as-asked (games")
        );
    }

    /// What is inherited from the birth value is raised, an app's value above it is not, nor a thread already higher.
    #[test]
    fn the_birth_nice_is_not_the_apps_choice() {
        assert!(raisable(-8, 0, 0));
        assert!(raisable(-10, 10, 10));
        assert!(!raisable(-8, 10, 0));
        assert!(!raisable(-8, 19, 10));
        assert!(!raisable(-8, -10, 10));
    }

    /// An app's own background nice is left alone. Raising a nice (10) needs no grant.
    #[test]
    fn a_background_thread_stays() {
        std::thread::spawn(|| {
            setpriority_process(None, 10).expect("lowering needs no right");
            assert_eq!(raise(None, -8), None);
            assert_eq!(getpriority_process(None), Ok(10));
        })
        .join()
        .expect("the thread");
    }
}
