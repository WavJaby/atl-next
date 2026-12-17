// SPDX-License-Identifier: AGPL-3.0-or-later
//! UI mode's hand-off between the composer's clock thread and the toolkit thread (design: composer threading S2), one per Task's window (its layer stack). Toolkit-neutral: no GTK here.
//! - One slot: the clock publishes a scene, the toolkit takes it. The slot's untaken scene is the composer's pending present (its "present fence not signalled"): the clock does not latch over it
//!   ([`Latch::pending_since`], host.rs `BACKPRESSURE_BOUND_NS`). Past that bound the window is not presenting, and the clock publishes over it, latest wins: the replaced scene is dropped, and the core released
//!   its buffers at the latch that replaced them (a replaced, never-shown buffer goes back with its acquire fence, Layer.cpp:852-870).
//! - Hold set per buffer: a buffer is held from the take of a scene that shows it until the toolkit reports it released (after its paint, with the read fence). The core releases a replaced buffer
//!   only once it is not held ([`atl_compositor::model::Compositor::set_held`]).
//! - Pins: a capture reads the slot's scene without a take ([`Mailbox::pin`]); its buffers are held until [`Mailbox::unpin`]. No paint follows a capture, so nothing waits for one: unpin asks the clock to release.
//! - Lock rule: the toolkit thread takes only this mutex, never the core's; the clock takes it inside the core lock ([`Mailbox::latch`]: order core -> mailbox), so a take and a latch never interleave.
//!   Nobody holds it across a blocking call: the longest hold is one latch (fence polls with no wait).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::OwnedFd;
use std::sync::{Mutex, MutexGuard};

use atl_compositor::scene::{Quad, Scene};

/// Counts for the composer's counter line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxStats {
    /// Scenes published.
    pub published: u64,
    /// Scenes the toolkit took.
    pub taken: u64,
    /// Scenes replaced before the toolkit took them (latest wins).
    pub dropped: u64,
    /// Taken scenes the toolkit could not present (their buffers are not held).
    pub refused: u64,
    /// Release reports from the toolkit.
    pub reports: u64,
    /// Most buffers held on one layer right after a report (between frame cycles): 1 = only the one on screen.
    pub max_held_per_layer: u64,
}

impl MailboxStats {
    /// Two windows' counts as one line: sums, the per-layer maximum the larger.
    pub fn merged(self, o: Self) -> Self {
        Self {
            published: self.published + o.published,
            taken: self.taken + o.taken,
            dropped: self.dropped + o.dropped,
            refused: self.refused + o.refused,
            reports: self.reports + o.reports,
            max_held_per_layer: self.max_held_per_layer.max(o.max_held_per_layer),
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    scene: Option<Scene>,
    /// The vsync time (monotonic ns) of the publish that filled the empty slot; replacements keep it, a take or a clear ends it.
    pending_since: Option<i64>,
    /// The thread (tid) of the last take: the toolkit's thread, which may also be an app's producer thread (host.rs `Latching::LatchSameThread`).
    taker: Option<i32>,
    /// Held buffer id -> its layer id.
    held: BTreeMap<u64, i32>,
    /// Buffer id -> the captures pinning it ([`Mailbox::pin`]); a pin is not a take, so no paint is awaited for it.
    pinned: BTreeMap<u64, u32>,
    /// Read fences of the buffers reported released since the clock last looked, by buffer id.
    fences: HashMap<u64, OwnedFd>,
    /// A report arrived since the clock last looked.
    reported: bool,
    stats: MailboxStats,
}

/// A scene the toolkit took, and the buffers that take added to the hold set (removed again if it is refused).
#[derive(Debug)]
pub struct Taken {
    pub scene: Scene,
    added: Vec<u64>,
}

/// A capture's read of the slot's scene ([`Mailbox::pin`]): a copy of the scene, and the buffers it pins until [`Mailbox::unpin`].
#[derive(Debug)]
pub struct ScenePin {
    /// The scene the slot held when the capture began.
    pub scene: Scene,
    /// One entry per quad buffer of `scene`.
    ids: Vec<u64>,
}

/// The mailbox.
#[derive(Debug, Default)]
pub struct Mailbox {
    inner: Mutex<Inner>,
}

/// The clock's hold of the mailbox during one latch.
pub struct Latch<'a> {
    inner: MutexGuard<'a, Inner>,
}

impl Latch<'_> {
    /// The buffers held now: taken and not yet reported released, and those a capture pins ([`Mailbox::pin`]).
    pub fn held(&self) -> BTreeSet<u64> {
        self.inner
            .held
            .keys()
            .chain(self.inner.pinned.keys())
            .copied()
            .collect()
    }

    /// The read fences reported since the last look (buffer id -> sync_file), or None when no report arrived.
    pub fn take_report(&mut self) -> Option<HashMap<u64, OwnedFd>> {
        if !std::mem::take(&mut self.inner.reported) {
            return None;
        }
        Some(std::mem::take(&mut self.inner.fences))
    }

    /// Since when (monotonic ns, a publish's vsync time) the slot has held a scene the toolkit has not taken; None when the slot is empty.
    pub fn pending_since(&self) -> Option<i64> {
        self.inner.pending_since
    }

    /// The toolkit's take thread (tid); None before the first take.
    pub fn taker(&self) -> Option<i32> {
        self.inner.taker
    }

    /// `scene`, latched at vsync time `at_ns`, replaces the slot's.
    pub fn publish(&mut self, scene: Scene, at_ns: i64) {
        let s = &mut self.inner;
        s.stats.published += 1;
        if s.scene.replace(scene).is_some() {
            s.stats.dropped += 1;
        } else {
            s.pending_since = Some(at_ns);
        }
    }
}

fn buffers(scene: &Scene) -> impl Iterator<Item = (u64, i32)> + '_ {
    scene
        .quads
        .iter()
        .filter_map(|q| Quad::buffer(q).map(|b| (b.buffer.id, q.layer_id)))
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The clock's latch: call with the core lock held, and keep the guard over the core's latch and the publish.
    pub fn latch(&self) -> Latch<'_> {
        Latch { inner: self.lock() }
    }

    /// Whether a release report waits for the clock.
    pub fn has_report(&self) -> bool {
        self.lock().reported
    }

    /// The toolkit takes the latest scene (None: nothing new); its buffers are held from now.
    pub fn take(&self) -> Option<Taken> {
        let mut s = self.lock();
        s.taker = Some(rustix::thread::gettid().as_raw_nonzero().get());
        let scene = s.scene.take()?;
        s.pending_since = None;
        s.stats.taken += 1;
        let mut added = Vec::new();
        for (id, layer) in buffers(&scene) {
            if s.held.insert(id, layer).is_none() {
                added.push(id);
            }
        }
        Some(Taken { scene, added })
    }

    /// A capture reads the slot's scene without taking it: a copy of it, its buffers pinned until [`Mailbox::unpin`]. The slot keeps its scene for the window's next take; None: the slot is empty.
    pub fn pin(&self) -> Option<ScenePin> {
        let mut s = self.lock();
        let scene = s.scene.clone()?;
        let ids: Vec<u64> = buffers(&scene).map(|(id, _)| id).collect();
        for id in &ids {
            *s.pinned.entry(*id).or_default() += 1;
        }
        Some(ScenePin { scene, ids })
    }

    /// Ends a capture's pin: its buffers are unpinned, and the clock is asked to re-check releases at its next tick, so a buffer replaced while pinned goes back then.
    pub fn unpin(&self, pin: ScenePin) {
        let mut s = self.lock();
        for id in pin.ids {
            if let Some(n) = s.pinned.get_mut(&id) {
                *n -= 1;
                if *n == 0 {
                    s.pinned.remove(&id);
                }
            }
        }
        s.reported = true;
    }

    /// The toolkit could not present `taken`: it keeps showing what it showed, so the buffers the take added are not held; the clock gets a report to act on.
    pub fn refused(&self, taken: Taken) {
        let mut s = self.lock();
        s.stats.refused += 1;
        for id in taken.added {
            s.held.remove(&id);
        }
        s.reported = true;
    }

    /// The toolkit stopped drawing these buffers (buffer id, read fence; None = no fence, reusable now).
    pub fn released(&self, releases: impl IntoIterator<Item = (u64, Option<OwnedFd>)>) {
        let mut s = self.lock();
        for (id, fence) in releases {
            s.held.remove(&id);
            if let Some(fence) = fence {
                s.fences.insert(id, fence);
            }
        }
        s.reported = true;
        s.stats.reports += 1;
        let mut per_layer: HashMap<i32, u64> = HashMap::new();
        for layer in s.held.values() {
            *per_layer.entry(*layer).or_default() += 1;
        }
        let most = per_layer.values().copied().max().unwrap_or(0);
        s.stats.max_held_per_layer = s.stats.max_held_per_layer.max(most);
    }

    /// The slot holds a scene the toolkit has not taken.
    pub fn pending(&self) -> bool {
        self.lock().scene.is_some()
    }

    /// The window is gone: the slot's untaken scene is dropped, and the clock gets a report to act on. The buffers the window held come back through [`Mailbox::released`] with their read fences (platform `Window::destroy`). Pins stay theirs.
    pub fn closed(&self) {
        let mut s = self.lock();
        s.scene = None;
        s.pending_since = None;
        s.reported = true;
    }

    /// The counts so far.
    pub fn stats(&self) -> MailboxStats {
        self.lock().stats
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use atl_compositor::scene::{BufferContent, Content, SceneBuffer};
    use atl_libgui_parcel::state::FloatRect;

    use super::*;

    fn scene(frame: u64, buffers: &[(i32, u64)]) -> Scene {
        let r = FloatRect {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        };
        Scene {
            frame,
            layer_stack: 0,
            quads: buffers
                .iter()
                .map(|&(layer_id, id)| Quad {
                    layer_id,
                    name: String::new(),
                    content: Content::Buffer(BufferContent {
                        buffer: Arc::new(SceneBuffer {
                            width: 1,
                            height: 1,
                            stride: 1,
                            format: 1,
                            usage: 0,
                            id,
                            fds: vec![],
                            ints: vec![],
                        }),
                        frame_number: frame,
                        acquire_fence: None,
                        src: r,
                        opaque: true,
                        buffer_transform: 0,
                    }),
                    dst: r,
                    clip: None,
                    alpha: 1.0,
                })
                .collect(),
        }
    }

    /// Latest wins: two publishes before a take leave the second; the first counts as dropped and none of its buffers is held.
    #[test]
    fn latest_scene_wins() {
        let m = Mailbox::default();
        m.latch().publish(scene(1, &[(7, 10)]), 1);
        m.latch().publish(scene(2, &[(7, 11)]), 2);
        let t = m.take().expect("a scene");
        assert_eq!(t.scene.frame, 2);
        assert_eq!(m.latch().held(), BTreeSet::from([11]));
        assert!(m.take().is_none(), "taken once");
        let s = m.stats();
        assert_eq!((s.published, s.dropped, s.taken), (2, 1, 1));
    }

    /// The pending present: set by the publish that fills the empty slot, kept by a replacement, ended by a take.
    #[test]
    fn pending_since_the_first_untaken_publish() {
        let m = Mailbox::default();
        assert_eq!(m.latch().pending_since(), None, "empty slot");
        m.latch().publish(scene(1, &[(7, 10)]), 100);
        m.latch().publish(scene(2, &[(7, 11)]), 200);
        assert_eq!(
            m.latch().pending_since(),
            Some(100),
            "a replacement keeps the first"
        );
        m.take().expect("a scene");
        assert_eq!(m.latch().pending_since(), None, "taken");
    }

    /// A closed window's mailbox: the shown buffer goes by the window's release report, its read fence with it, the untaken scene by the close, and a capture's pin stays.
    #[test]
    fn a_closed_window_holds_nothing() {
        let m = Mailbox::default();
        m.latch().publish(scene(1, &[(7, 10)]), 1);
        m.take().expect("a scene");
        m.latch().publish(scene(2, &[(7, 11)]), 2);
        let pin = m.pin().expect("a pending scene");
        assert!(m.pending());
        let (fence, _writer) = std::io::pipe().expect("a pipe");
        m.released([(10, Some(fence.into()))]);
        m.closed();
        assert!(!m.pending(), "the untaken scene is dropped");
        let mut latch = m.latch();
        assert_eq!(latch.held(), BTreeSet::from([11]), "only the pin is left");
        assert_eq!(latch.pending_since(), None);
        let report = latch.take_report().expect("the clock re-checks releases");
        assert!(
            report.contains_key(&10),
            "the close keeps the released buffer's read fence"
        );
        drop(latch);
        m.unpin(pin);
        assert!(m.latch().held().is_empty());
    }

    /// A buffer stays held from its take until its release report; the report's fence reaches the clock once, with the report flag.
    #[test]
    fn held_until_reported() {
        let m = Mailbox::default();
        m.latch().publish(scene(1, &[(7, 10)]), 1);
        m.take().expect("first");
        m.latch().publish(scene(2, &[(7, 11)]), 2);
        m.take().expect("second");
        assert_eq!(m.latch().held(), BTreeSet::from([10, 11]));
        assert!(!m.has_report());
        m.released([(10, None)]);
        assert!(m.has_report());
        let mut l = m.latch();
        assert_eq!(l.held(), BTreeSet::from([11]));
        assert_eq!(l.take_report().map(|f| f.len()), Some(0));
        assert_eq!(l.take_report().map(|f| f.len()), None);
        drop(l);
        assert_eq!(
            m.stats().max_held_per_layer,
            1,
            "one on screen per layer after the paint"
        );
    }

    /// A refused take un-holds only what it added: a buffer the window already showed stays held.
    #[test]
    fn refused_take_unholds_what_it_added() {
        let m = Mailbox::default();
        m.latch().publish(scene(1, &[(7, 10)]), 1);
        m.take().expect("first");
        m.latch().publish(scene(2, &[(7, 10), (8, 20)]), 2);
        let t = m.take().expect("second");
        m.refused(t);
        assert_eq!(m.latch().held(), BTreeSet::from([10]));
        assert!(m.has_report());
    }

    /// A capture pins the slot's scene: its buffers stay held until `unpin`, across the publish that replaces the scene and the window's next take; the slot keeps the scene for that take.
    #[test]
    fn a_pinned_scene_is_held_until_unpin() {
        let m = Mailbox::default();
        m.latch().publish(scene(1, &[(7, 10)]), 1);
        let pin = m.pin().expect("a scene");
        assert_eq!(pin.scene.frame, 1);
        m.latch().publish(scene(2, &[(7, 11)]), 2);
        assert_eq!(m.latch().held(), BTreeSet::from([10]), "pinned, not taken");
        let t = m.take().expect("the slot still holds the newer scene");
        assert_eq!(t.scene.frame, 2);
        assert_eq!(m.latch().held(), BTreeSet::from([10, 11]));
        m.unpin(pin);
        assert_eq!(
            m.latch().held(),
            BTreeSet::from([11]),
            "unpinned: released at the clock's next tick"
        );
        assert!(m.has_report(), "unpin asks the clock to re-check releases");
        assert_eq!(m.stats().taken, 1, "a pin is not a take");
    }

    /// Captures with the frame clock frozen (no take, no paint) hold nothing: each pins the newest scene and unpins it. N = 64, the AOSP BufferQueue's slot count (ui/BufferQueueDefs.h NUM_BUFFER_SLOTS): more captures than the app has buffers.
    #[test]
    fn captures_with_a_frozen_clock_hold_nothing() {
        const CAPTURES: u64 = 64;
        let m = Mailbox::default();
        for i in 0..CAPTURES {
            m.latch().publish(scene(i, &[(7, 100 + i)]), i as i64);
            let pin = m.pin().expect("a scene");
            m.unpin(pin);
        }
        assert!(
            m.latch().held().is_empty(),
            "no buffer left held by the captures"
        );
        assert_eq!(m.stats().taken, 0);
    }
}
