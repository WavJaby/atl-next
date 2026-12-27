// SPDX-License-Identifier: AGPL-3.0-or-later
//! The compositor of one app process: the core ([`Compositor`], [`EventThread`]) behind one lock, the binders it knows, the vsync channels, the frame clock thread, and the calls into libgui that the core's callbacks become.
//! Binder threads call in (a transaction arrived, a connection asked for vsync); the clock thread ticks in both modes (SurfaceFlinger `commit`): it applies what is due, writes the vsync events and hands the
//! new scene on: headless to the present thread's [`SceneSink`], UI mode to the window's [`Mailbox`]. The present thread delivers the core's calls to the clients. Nothing here waits for the window's
//! thread: it only takes scenes from the mailbox and reports releases into it (maintainer D1/D3, 2026-11-08). A UI-mode tick does not latch while the window has not taken the last scene, as SurfaceFlinger does
//! not while the last present is pending (bounded: [`BACKPRESSURE_BOUND_NS`]; never for a producer on the window's own thread: [`Latching::LatchSameThread`]); the clock still ticks and sends vsync.
//! Calls into libgui are never made with the lock held, and the end of a layer handle only queues its destruction for the next tick: libgui may release a handle from inside its own locks.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use atl_compositor::callbacks::{ON_RELEASE_BUFFER, ON_TRANSACTION_COMPLETED};
use atl_compositor::event::{ConnectionId, EventThread, FrameTick, VsyncEventData};
use atl_compositor::model::{
    ClientCall, ColorLayer, Compositor, CompositorConfig, FrameOutput, LayerSpec,
    attach_read_fences,
};
use atl_compositor::scene::{Quad, Scene, SceneFd};
use atl_libgui_parcel::parcel::WireParcel;
use atl_libgui_parcel::parcel::{BinderKey, StrongBinder};
use atl_libgui_parcel::transaction::{Transaction, TransactionState};
use atl_libgui_parcel::wire::set_binder_key;
use atl_parcelables::android::view::SurfaceControl_Transaction;
use atl_parcelables::codecs::android::view::SurfaceControl_Transaction::TransactionObject;
use atl_platform_ui::{PresentSource, PresentTiming};
use atl_services_types::display_model::DisplayModel;
use binder::binder_impl::{Binder, BorrowedParcel, TransactionCode};
use binder::{
    BinderFeatures, Interface, SpIBinder, StatusCode, WpIBinder, declare_binder_interface,
};
use rustix::time::{ClockId, clock_gettime};

use crate::mailbox::{Latch, Mailbox, MailboxStats};
use crate::objects::ObjectMap;
use crate::sink::SceneSink;
use crate::{bridge, clock, listener, vsync};
use atl_libgui_parcel::wire::canonical_binder;

/// The physical display's id (`PhysicalDisplayId`): the one display, any stable number; the EventThread's events carry it.
pub const DISPLAY_ID: u64 = 1;

/// Where the compositor's threads come from. libgui's callbacks into Java (SurfaceControl transaction listeners) find the JNIEnv of the thread they run on, as on a binder thread (which libandroid_runtime
/// creates attached to the VM): a plain thread would crash them. The launcher owns the VM, so it supplies the threads (JNI AttachCurrentThread) and the one Java query the compositor needs.
pub trait VmHost: Send + Sync {
    /// Runs `f` on a new thread called `name`, attached to the VM.
    fn spawn(&self, name: &str, f: Box<dyn FnOnce() + Send>) -> std::io::Result<()>;
    /// The label of activity `package`/`class` as the app's PackageManager loads it (`getActivityInfo(component, 0).loadLabel(pm)`: the activity's label, else the application's, in the app's
    /// locale); None when the lookup failed (logged by the host). Called on a VM-attached thread (a binder thread).
    fn activity_label(&self, package: &str, class: &str) -> Option<String>;
}

/// Ticks' output queued for the present thread: one sink read longer than a period is absorbed; a sink slower than the clock for longer than this holds the clock back, so the queue cannot grow without bound.
const FRAMES_QUEUED: usize = 2;

/// The core's fence probe: the descriptor is one of `State::fds`, open while the core names it. A fence that cannot be polled counts as signalled: waiting on it would stall the layer forever.
fn acquire_signalled(fd: i32) -> bool {
    atl_scene_buffer::fence_signalled(&SceneFd::new(fd)).unwrap_or_else(|e| {
        tracing::warn!("composer: acquire fence {fd}: {e}");
        true
    })
}

/// What one tick hands the present thread.
struct Frame {
    /// Headless: the tick's scenes, one per layer stack that changed, ascending; UI mode publishes into the mailboxes instead.
    scenes: Vec<Scene>,
    calls: Vec<ClientCall>,
    /// Release fences the window exported for this frame's releases, by descriptor number (the number the call's `release_fence` names); closed once the calls are delivered.
    fences: HashMap<i32, OwnedFd>,
}

impl Frame {
    /// The descriptors the present thread will use: every quad's buffer, and the calls' release channels and release fences.
    fn fds(&self) -> Vec<i32> {
        fds_of(&self.scenes, &self.calls)
    }
}

/// The descriptors a tick's output names that must stay open until it is delivered: the scenes' buffers, and each call's release channel and release fence (an acquire fence the core released a buffer with).
fn fds_of(scenes: &[Scene], calls: &[ClientCall]) -> Vec<i32> {
    let mut fds: Vec<i32> = scenes
        .iter()
        .flat_map(|s| &s.quads)
        .filter_map(Quad::buffer)
        .flat_map(|b| b.buffer.fds.iter().map(|f| f.raw()))
        .collect();
    for call in calls {
        match call {
            ClientCall::ReleaseOnChannel { channel, release } => {
                fds.push(channel.fd);
                fds.extend(release.release_fence.0.map(|f| f.fd));
            }
            ClientCall::ReleaseBuffer { release, .. } => {
                fds.extend(release.release_fence.0.map(|f| f.fd));
            }
            ClientCall::TransactionCompleted { .. } => {}
        }
    }
    fds
}

/// Where the clock's scenes go.
pub enum Presenter {
    /// Headless: the present thread hands each scene to the sink, then delivers that tick's calls.
    Sink(Box<dyn SceneSink>),
    /// UI mode: the clock publishes each layer stack's scene into that stack's mailbox ([`Composer::mailbox`]; the Task's window takes the latest on its own thread) and asks that window for a frame
    /// ([`Composer::set_frame_requester`]). Stack [`NO_TASK_STACK`] has no window: its scenes are counted (`scenes_unshown`) and dropped. A scene with nothing to show is not published either
    /// (counted the same): its Task's window keeps its last picture (its activities are gone, its successor's window not drawn yet: multi-task-windows S3), and a hidden window stays hidden until
    /// its Task's first content.
    Window,
}

/// What a compositor is built with.
pub struct ComposerConfig {
    /// The display it answers with and ticks at.
    pub display: DisplayModel,
    /// The core's settings.
    pub compositor: CompositorConfig,
    /// Post-draw Transactions the window service forwards are applied. false = a gate's deliberate break only (`xtask test window --break-post-draw`): they are counted and dropped.
    pub post_draw: bool,
    /// UI mode: the core keeps a buffer the window holds (mailbox hold set) until the window reports it released. false = a gate's deliberate break only (`xtask test window --break-ignore-hold`): the hold
    /// set reads empty, so a shown buffer is released at the latch that replaces it, while the window may still draw it, and the read fence its paint exports finds no release to ride (`releases_fenced_unmatched`).
    pub hold_shown: bool,
    /// UI mode: no latch while the window has not taken the published scene ([`latch_rule`]). false = a gate's deliberate break only (`xtask test window --break-no-backpressure`): every tick latches and
    /// the window's slot is latest wins, so a producer faster than the window has its frames replaced.
    pub backpressure: bool,
}

/// How long a published scene may wait untaken before the window counts as not presenting, ns [est]. SurfaceFlinger has no such bound (SurfaceFlinger.cpp commit: `wouldBackpressureHwc` ->
/// `scheduleCommit`, return; FrameTargeter.cpp `beginFrame`: pending = the previous present fence still unsignalled after a 0-1 ms grace): a device's present fence signals at the next scanout, since the
/// display never stops presenting. A GTK window can stop taking for good (minimised, occluded or suspended: the desktop stops its frame callbacks), so
/// past the bound the clock latches every tick, as a display that presents. 100 ms: above a presenting window's slowest paint cycle measured, 65 ms (GTK4 GL on WSLg's desktop, 960x600: the commit to
/// frame-done wait grows with surface area), and short enough that a stalled window costs the app 6 vsyncs, not a blocked dequeueBuffer.
pub const BACKPRESSURE_BOUND_NS: i64 = 100_000_000;

/// The layer stack of a root layer an app makes without a parent (`createSurface`): no Task's, so no window shows it (SurfaceFlinger keeps such a layer of an unprivileged caller offscreen).
/// A Task's window root is in the stack numbered by its Task (positive, tasks.rs in the services), so no Task's stack is this one. Headless, the sink shows every stack.
pub const NO_TASK_STACK: u32 = 0;

/// The layer stack of Task `task`'s window root: its number; None for a number that is no Task's (not positive).
pub fn task_stack(task: i32) -> Option<u32> {
    u32::try_from(task).ok().filter(|s| *s != NO_TASK_STACK)
}

/// What a UI-mode tick does with the core, for one layer stack's mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Latching {
    /// The slot is empty: the tick latches (SurfaceFlinger: no present fence pending, or none yet at the first frame).
    Latch,
    /// The window has not taken the published scene: the tick sends vsync and applies nothing; transactions stay queued, so the producer's dequeueBuffer waits for a release (SurfaceFlinger
    /// `wouldBackpressureHwc`: `scheduleCommit` and return before any transaction is applied).
    Hold,
    /// Untaken for [`BACKPRESSURE_BOUND_NS`] or more: the window is not presenting; the tick latches and its scene replaces the untaken one.
    LatchUnpainted,
    /// Untaken, but a queued transaction came from the window's take thread: the tick latches as without backpressure (latest wins). Precondition of the hold: the producer cannot block the consumer
    /// (AOSP: SurfaceFlinger never runs on an app thread, so its present fence signals whatever the app does). Until display-thread S5d the window took on the app's UI thread (GLib on the UI Looper); an app drawing on that thread (software canvas: lockCanvas -> dequeueBuffer) blocks in BufferReleaseReader waiting for a release only the take it is blocking would cause -> held
    /// until the bound (83-100 ms gaps). Re-check: same thread = a buffer-setting `setTransactionState` that arrived on the tid [`Latch::taker`] names (in-process binder runs on the caller's thread) is still queued in the core. Retired: the window now takes and paints
    /// on the platform's display thread, never an app thread (S5d), so this condition cannot hold; display-thread S6 deletes this variant, [`State::taker_queued`] and `backpressure_same_thread`.
    LatchSameThread,
}

/// The backpressure rule for a tick at vsync time `at_ns`, given since when the slot has held an untaken scene and whether a queued transaction came from the window's take thread.
fn latch_rule(pending_since: Option<i64>, at_ns: i64, same_thread: bool) -> Latching {
    match pending_since {
        None => Latching::Latch,
        Some(since) if at_ns - since < BACKPRESSURE_BOUND_NS => {
            if same_thread {
                Latching::LatchSameThread
            } else {
                Latching::Hold
            }
        }
        Some(_) => Latching::LatchUnpainted,
    }
}

/// One UI-mode tick over every stack that has a mailbox, from each stack's [`latch_rule`]. A window that takes no frames (hidden, minimised) holds only its own stack: the others latch.
#[derive(Debug, Default, PartialEq, Eq)]
struct TickRule {
    /// Every stack with a mailbox holds (and there is one): the core is not run at all, as with one window.
    hold_all: bool,
    /// The stacks whose transactions wait and which give no scene ([`Compositor::on_frame`]'s `holding`).
    holding: BTreeSet<u32>,
    /// Some stack latches over its untaken scene: past the bound, or for a producer on the take thread.
    unpainted: bool,
    same_thread: bool,
}

fn tick_rule(stacks: impl IntoIterator<Item = (u32, Latching)>) -> TickRule {
    let mut rule = TickRule::default();
    let mut latches = false;
    for (stack, latching) in stacks {
        match latching {
            Latching::Hold => {
                rule.holding.insert(stack);
            }
            Latching::Latch => latches = true,
            Latching::LatchUnpainted => (rule.unpainted, latches) = (true, true),
            Latching::LatchSameThread => (rule.same_thread, latches) = (true, true),
        }
    }
    rule.hold_all = !latches && !rule.holding.is_empty();
    rule
}

/// What happened, for the log line and the tests: the visible record that the compositor ran.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frame clock ticks.
    pub ticks: u64,
    /// Ticks that ran the core's latch (the rest held for backpressure).
    pub latches: u64,
    /// UI mode: ticks that applied nothing because the window had not taken the published scene ([`Latching::Hold`]).
    pub backpressure_holds: u64,
    /// UI mode: latches over a scene untaken for [`BACKPRESSURE_BOUND_NS`] ([`Latching::LatchUnpainted`]).
    pub latches_unpainted: u64,
    /// UI mode: latches over an untaken scene because a queued transaction came from the window's take thread ([`Latching::LatchSameThread`]).
    pub backpressure_same_thread: u64,
    /// Transactions received.
    pub transactions: u64,
    /// Layers created.
    pub layers_created: u64,
    /// Scenes handed to the sink (headless) or published into a window's mailbox (UI mode).
    pub scenes: u64,
    /// UI mode: scenes no window shows (dropped): those of [`NO_TASK_STACK`], and those with no quad.
    pub scenes_unshown: u64,
    /// Vsync events written to a client.
    pub vsync_sent: u64,
    /// Vsync events dropped because the client's channel was full or gone.
    pub vsync_dropped: u64,
    /// Calls delivered to a listener.
    pub callbacks_sent: u64,
    /// Calls that could not be delivered (listener gone, call refused, no route).
    pub callbacks_failed: u64,
    /// Buffer releases written to a layer's BufferReleaseChannel socket.
    pub releases_on_channel: u64,
    /// Releases whose channel had no reader any more (counted apart: nobody was waiting).
    pub releases_peer_gone: u64,
    /// Releases sent with the read fence the window exported at its paint.
    pub releases_fenced: u64,
    /// Read fences the window exported for a buffer the core no longer holds and no release named (dropped).
    pub releases_fenced_unmatched: u64,
    /// File descriptors taken out of transaction parcels.
    pub fds_taken: u64,
    /// File descriptors closed because the core named them no longer.
    pub fds_closed: u64,
    /// Post-draw Transactions forwarded by the window service (finishDrawing), and of those the ones queued for the core.
    pub post_draw_received: u64,
    pub post_draw_applied: u64,
    /// Ticks that came less than 3/4 of an interval after the previous one: AOSP's VSyncDispatch spaces app vsyncs by whole periods, so any count here is a vsync timeline the app cannot model.
    pub ticks_short: u64,
    /// The largest delay between a tick's vsync time and the clock thread running it, us: the age of `frameTimeNanos` when the event is written.
    pub tick_late_max_us: u64,
    /// Tick-to-tick vsync times in periods, by [`TICK_INTERVAL_BOUNDS`]: the vsync timeline the apps see (`tick_intervals=a/b/c/d/e`).
    pub tick_intervals: [u64; 5],
}

/// Upper bounds of the [`Stats::tick_intervals`] buckets, in quarter periods: < 0.75 (short), < 1.25 (one period), < 1.75 (a period and a half: off any grid), < 2.5 (two), the rest (longer).
const TICK_INTERVAL_BOUNDS: [i64; 4] = [3, 5, 7, 10];

struct State {
    compositor: Compositor,
    events: EventThread,
    objects: ObjectMap<WpIBinder>,
    /// The binders clients sent that are not the compositor's own (listeners), held strongly: see [`bridge::read_parcel`]. Never released yet: a client's listener lives as long as its process.
    foreign: HashMap<u64, SpIBinder>,
    /// The file descriptors transactions carried (a layer's release channel, buffers' dma-bufs and fences), duplicated out of the parcel that libbinder closes, by descriptor number: what the core's `FdObject`s name.
    /// The ownership rule: a descriptor lives while the core names it ([`Compositor::referenced_fds`], plus the channels of the calls not yet delivered). [`State::close_unreferenced`] closes the rest, after each tick's deliveries;
    /// taking the descriptors, decoding and queueing the transaction happen under one hold of the lock ([`Composer::set_transaction_state`]), so no descriptor is unreferenced for a moment between.
    fds: HashMap<i32, Arc<OwnedFd>>,
    /// The compositor's end of each connection's channel.
    tubes: HashMap<ConnectionId, OwnedFd>,
    /// The descriptors of each tick's output the present thread has not finished with, oldest first: the scene's buffers and the release channels of its calls, which the core may stop naming while they wait.
    in_flight: VecDeque<Vec<i32>>,
    /// Calls the core produced outside a tick (a layer destroyed), delivered at the next one.
    pending_calls: Vec<ClientCall>,
    /// Read fences the window exported for a buffer a layer still holds (the layer left the scene: hidden or offscreen), by buffer id: they ride that buffer's release when it comes, as
    /// SurfaceFlinger keeps a layer's last present fence for its buffer's eventual release. Dropped when the window holds the buffer again (its next paint exports a newer one).
    read_fences: HashMap<u64, OwnedFd>,
    next_layer_id: i32,
    next_vsync_id: i64,
    /// The vsync time of the last tick (monotonic ns).
    last_tick_ns: Option<i64>,
    /// The last counters line logged, without its `ticks=` field (see `deliver_frame`).
    counters_logged: String,
    /// When that line was logged (monotonic ns), and whether a newer state waits for [`COUNTERS_PERIOD_NS`] to pass.
    counters_logged_ns: Option<i64>,
    counters_pending: bool,
    stats: Stats,
    /// UI mode's mailboxes by layer stack (= Task), each made at the first mention of its stack (lock order: this state, then the mailboxes by ascending stack); None headless.
    mailboxes: Option<BTreeMap<u32, Arc<Mailbox>>>,
    /// Ids of the buffer-setting transactions the window's take thread queued that the core has not applied yet ([`Latching::LatchSameThread`]); each latch drops the applied ones. Not "queue empty":
    /// another layer's producer (a SurfaceView thread) can keep the queue non-empty for good -> the mark would never clear and every later tick would latch (backpressure off for every layer).
    taker_queued: Vec<u64>,
    /// The vsync source's counters (the window's thread writes them, [`Composer::on_presented`]).
    vsync: Arc<VsyncCounters>,
}

/// The vsync source tier and its samples, for the counters line: `vsync_source` (the tier now), `vsync_samples` (presentation samples marked vsync), `vsync_samples_other` (the rest),
/// `vsync_source_changes` (tier switches).
#[derive(Debug, Default)]
struct VsyncCounters {
    hardware: AtomicBool,
    samples_vsync: AtomicU64,
    samples_other: AtomicU64,
    changes: AtomicU64,
}

impl State {
    /// The mailboxes, ascending by stack (their lock order); empty headless.
    fn mailboxes(&self) -> Vec<(u32, Arc<Mailbox>)> {
        self.mailboxes
            .iter()
            .flatten()
            .map(|(stack, m)| (*stack, Arc::clone(m)))
            .collect()
    }

    /// Stack `stack`'s mailbox, made at its first mention; None headless.
    fn mailbox(&mut self, stack: u32) -> Option<Arc<Mailbox>> {
        Some(Arc::clone(
            self.mailboxes.as_mut()?.entry(stack).or_default(),
        ))
    }

    fn wants_frame(&self) -> bool {
        self.compositor.wants_frame() || self.events.wants_frame() || !self.pending_calls.is_empty()
    }

    /// Closes the descriptors the core no longer names: not in a layer, the client cache or a queued transaction, and not the channel of a call still to deliver.
    fn close_unreferenced(&mut self) {
        let mut keep = self.compositor.referenced_fds();
        keep.extend(self.pending_calls.iter().filter_map(|c| match c {
            ClientCall::ReleaseOnChannel { channel, .. } => Some(channel.fd),
            _ => None,
        }));
        keep.extend(self.in_flight.iter().flatten().copied());
        let before = self.fds.len();
        self.fds.retain(|number, _| keep.contains(number));
        self.stats.fds_closed += (before - self.fds.len()) as u64;
    }

    /// The counters line when anything but `ticks` moved since the last one (an idle clock moves only `ticks`), at most once per [`COUNTERS_PERIOD_NS`]: during play every frame moves them,
    /// and a per-frame line is a flood (M60). A newer state inside the period stays pending; the parked clock wakes for it ([`Composer::run`]), so the last line is the state after the last work.
    fn log_counters(&mut self, now_ns: i64) {
        let line = self.counters_line();
        let key = line.replacen(&format!("ticks={} ", self.stats.ticks), "", 1);
        if key == self.counters_logged {
            self.counters_pending = false;
            return;
        }
        if self
            .counters_logged_ns
            .is_some_and(|t| now_ns - t < COUNTERS_PERIOD_NS)
        {
            self.counters_pending = true;
            return;
        }
        self.counters_logged = key;
        self.counters_logged_ns = Some(now_ns);
        self.counters_pending = false;
        tracing::info!("{line}");
    }

    /// How long a pending counters line still waits; None when none is pending.
    fn counters_wait(&self, now_ns: i64) -> Option<Duration> {
        let t = self.counters_logged_ns.filter(|_| self.counters_pending)?;
        Some(Duration::from_nanos(
            u64::try_from(t + COUNTERS_PERIOD_NS - now_ns).unwrap_or(0),
        ))
    }

    /// `composer: counters <key>=<value> ...`: what the gate (`xtask test composer`) reads. `ignored` lists the layer-state bits the core counted instead of applying.
    fn counters_line(&self) -> String {
        let c = self.compositor.counters();
        let s = &self.stats;
        let ignored: Vec<String> = c.ignored.iter().map(|(k, n)| format!("{k}:{n}")).collect();
        let m = self
            .mailboxes
            .iter()
            .flatten()
            .map(|(_, m)| m.stats())
            .fold(MailboxStats::default(), MailboxStats::merged);
        format!(
            "composer: counters ticks={} latches={} backpressure_holds={} latches_unpainted={} backpressure_same_thread={} transactions={} layers_created={} layers_alive={} transactions_applied={} layer_states={} unknown_layer={} handle_deaths_deferred={} layers_kept_by_parent={} layers_offscreen={} buffers_acquired={} buffers_released={} completions={} scenes={} scenes_unshown={} scenes_taken={} scenes_dropped={} presents_refused={} release_reports={} max_held_per_layer={} vsync_sent={} vsync_dropped={} callbacks_sent={} callbacks_failed={} releases_on_channel={} releases_peer_gone={} releases_fenced={} releases_fenced_unmatched={} releases_carried={} releases_held={} completions_held={} fence_waits={} fds_held={} fds_taken={} fds_closed={} post_draw_received={} post_draw_applied={} ticks_short={} tick_late_max_us={} tick_intervals={} vsync_source={} vsync_samples={} vsync_samples_other={} vsync_source_changes={} ignored={}",
            s.ticks,
            s.latches,
            s.backpressure_holds,
            s.latches_unpainted,
            s.backpressure_same_thread,
            s.transactions,
            s.layers_created,
            self.compositor.layer_count(),
            c.transactions_applied,
            c.layer_states_applied,
            c.unknown_layer,
            c.handle_deaths_deferred,
            c.layers_kept_by_parent,
            c.layers_offscreen,
            c.buffers_acquired,
            c.buffers_released,
            c.completions_sent,
            s.scenes,
            s.scenes_unshown,
            m.taken,
            m.dropped,
            m.refused,
            m.reports,
            m.max_held_per_layer,
            s.vsync_sent,
            s.vsync_dropped,
            s.callbacks_sent,
            s.callbacks_failed,
            s.releases_on_channel,
            s.releases_peer_gone,
            s.releases_fenced,
            s.releases_fenced_unmatched,
            c.releases_carried,
            c.releases_held,
            c.completions_held,
            c.fence_waits,
            self.fds.len(),
            s.fds_taken,
            s.fds_closed,
            s.post_draw_received,
            s.post_draw_applied,
            s.ticks_short,
            s.tick_late_max_us,
            s.tick_intervals.map(|n| n.to_string()).join("/"),
            if self.vsync.hardware.load(Ordering::Relaxed) {
                clock::Tier::HardwareVsync.name()
            } else {
                clock::Tier::FreeRunning.name()
            },
            self.vsync.samples_vsync.load(Ordering::Relaxed),
            self.vsync.samples_other.load(Ordering::Relaxed),
            self.vsync.changes.load(Ordering::Relaxed),
            ignored.join(","),
        )
    }
}

/// The compositor of this process.
pub struct Composer {
    state: Mutex<State>,
    /// The clock thread parks on this while nothing wants a frame and no release report waits.
    wake: clock::Wake,
    /// UI mode: asks a stack's window for a frame after a publish into its mailbox ([`Composer::set_frame_requester`]). A leaf lock: the requester is cloned out and called with no lock held.
    frame_request: Mutex<BTreeMap<u32, FrameRequest>>,
    /// The vsync source tier and the grid it gives ([`Composer::on_presented`], [`Composer::grid`]). A leaf lock: taken alone, never with the core's.
    vsync: Mutex<clock::VsyncSource>,
    /// Its counters, shared with the state's counters line.
    vsync_counters: Arc<VsyncCounters>,
    stop: AtomicBool,
    /// the monitor the window is on (UI mode follows it: []); headless keeps the one it starts with
    display: Mutex<DisplayModel>,
    /// The token `getPhysicalDisplayToken` hands out: any binder, named by nothing.
    display_token: SpIBinder,
    /// ComposerConfig::post_draw.
    post_draw: bool,
    /// ComposerConfig::hold_shown.
    hold_shown: bool,
    /// ComposerConfig::backpressure.
    backpressure: bool,
}

/// Asks one window for a frame, from any thread.
type FrameRequest = Arc<dyn Fn() + Send + Sync>;

pub trait ILayerHandle: Interface {}

declare_binder_interface! {
    ILayerHandle["android.gui.LayerHandle"] {
        native: BnLayerHandle(on_transact),
        proxy: BpLayerHandle,
    }
}

fn on_transact(
    _: &dyn ILayerHandle,
    code: TransactionCode,
    _: &BorrowedParcel<'_>,
    _: &mut BorrowedParcel<'_>,
) -> Result<(), StatusCode> {
    atl_diag::unknown_code("ILayerHandle", code);
    Err(StatusCode::UNKNOWN_TRANSACTION)
}

impl ILayerHandle for BpLayerHandle {}
impl ILayerHandle for Binder<BnLayerHandle> {}

/// A bare binder (LayerHandle in libgui is a BBinder with no interface). A layer's handle ends its layer when its last reference does: the object is destroyed, this drops.
struct Handle {
    /// The layer's key; 0 for a binder that is no layer.
    key: Arc<AtomicU64>,
    composer: Weak<Composer>,
}

impl Interface for Handle {}
impl ILayerHandle for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        let key = self.key.load(Ordering::Acquire);
        if key != 0
            && let Some(composer) = self.composer.upgrade()
        {
            composer.layer_dropped(key);
        }
    }
}

/// Shortest gap between two `composer: counters` lines [est]: 1 s, the `composer: fps` line's period (frame_rate.rs): a 60 Hz game logs one line a second instead of 60, and a gate that reads
/// the last line after its work waits at most this long for it.
const COUNTERS_PERIOD_NS: i64 = 1_000_000_000;

fn monotonic_ns() -> i64 {
    let t = clock_gettime(ClockId::Monotonic);
    // hosts are 64-bit (arches.toml): tv_sec and tv_nsec are i64
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

impl Composer {
    /// A compositor with no clients; [`Composer::start`] runs its clock.
    pub fn new(config: ComposerConfig) -> Arc<Self> {
        let handle = Handle {
            key: Arc::new(AtomicU64::new(0)),
            composer: Weak::new(),
        };
        let display_token =
            BnLayerHandle::new_binder(handle, BinderFeatures::default()).as_binder();
        let vsync_counters = Arc::new(VsyncCounters::default());
        Arc::new(Composer {
            state: Mutex::new(State {
                compositor: Compositor::new(config.compositor).with_fence_probe(acquire_signalled),
                events: EventThread::new(DISPLAY_ID),
                objects: ObjectMap::new(),
                foreign: HashMap::new(),
                fds: HashMap::new(),
                tubes: HashMap::new(),
                in_flight: VecDeque::new(),
                pending_calls: Vec::new(),
                read_fences: HashMap::new(),
                next_layer_id: 1,
                next_vsync_id: 0,
                last_tick_ns: None,
                counters_logged: String::new(),
                counters_logged_ns: None,
                counters_pending: false,
                stats: Stats::default(),
                mailboxes: None,
                taker_queued: Vec::new(),
                vsync: Arc::clone(&vsync_counters),
            }),
            wake: clock::Wake::default(),
            frame_request: Mutex::default(),
            vsync: Mutex::new(clock::VsyncSource::default()),
            vsync_counters,
            stop: AtomicBool::new(false),
            display: Mutex::new(config.display),
            post_draw: config.post_draw,
            hold_shown: config.hold_shown,
            backpressure: config.backpressure,
            display_token,
        })
    }

    /// Something may want a frame now: wakes the clock thread. Called with the state lock released.
    fn notify(&self) {
        self.wake.kick();
    }

    /// UI mode: the window took a scene's buffers off the hold set or refused a take (its thread reported into the mailbox): wakes the clock to release them. Takes no lock of the core.
    pub fn presenter_reported(&self) {
        self.wake.kick();
    }

    /// UI mode: `request` asks stack `stack`'s window for one frame, from any thread; the clock calls it after each publish into that stack's mailbox. Set once per window, when it exists; [`Composer::window_closed`] ends it.
    pub fn set_frame_requester(&self, stack: u32, request: FrameRequest) {
        let mut requests = self.frame_request.lock().unwrap_or_else(|e| e.into_inner());
        if requests.contains_key(&stack) {
            tracing::warn!("atl-composer: ui: a second frame requester of stack {stack} refused");
            return;
        }
        requests.insert(stack, request);
    }

    /// UI mode: stack `stack`'s window is gone, its buffers reported: its requester goes with it, so the stack's next window (the Task shown again) sets its own, and the clock wakes to release
    /// the buffers. A scene published from here on waits in the mailbox for that window. Takes no lock of the core.
    pub fn window_closed(&self, stack: u32) {
        self.frame_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stack);
        self.wake.kick();
    }

    /// Asks stack `stack`'s window for a frame; nothing before it has a requester (its scene waits in the mailbox).
    fn request_frame(&self, stack: u32) {
        let request = self
            .frame_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&stack)
            .cloned();
        if let Some(request) = request {
            request();
        }
    }

    /// UI mode: Task `stack`'s mailbox, the one its window takes from; made at the first mention of the stack, so a scene published before the window exists waits there. None headless.
    pub fn mailbox(&self, stack: u32) -> Option<Arc<Mailbox>> {
        self.lock().mailbox(stack)
    }

    /// UI mode: the window showed a frame (its presentation feedback, in order). It feeds the vsync source tier: a vsync sample is the hardware tier's phase from the next tick; any sample's
    /// refresh is the nominal period. A tier change is logged once: `atl-composer: vsync source <tier> (<reason>)`. Takes no core lock.
    pub fn on_presented(&self, sample: PresentTiming) {
        // deliberate break (`xtask test window --break-ignore-vsync-flag`): every sample reads as not vsync, so on a hardware-vsync host the tier stays free-running against the proxy's count
        #[cfg(feature = "break-ignore-vsync-flag")]
        let sample = PresentTiming {
            source: PresentSource::NotVsync,
            ..sample
        };
        let c = &self.vsync_counters;
        if sample.source == PresentSource::Vsync {
            c.samples_vsync.fetch_add(1, Ordering::Relaxed);
        } else {
            c.samples_other.fetch_add(1, Ordering::Relaxed);
        }
        let change = self
            .vsync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_sample(sample);
        if let Some(change) = change {
            c.hardware
                .store(change.tier == clock::Tier::HardwareVsync, Ordering::Relaxed);
            c.changes.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                "atl-composer: vsync source {} ({}) refresh_ns={}",
                change.tier.name(),
                change.reason,
                sample.refresh_ns
            );
        }
    }

    /// The grid the next tick sits on, from the vsync source tier ([`clock::VsyncSource::grid`]); `last_tick_ns` anchors a free-running grid that (re)starts.
    fn grid(&self, start_ns: i64, last_tick_ns: Option<i64>) -> (i64, i64) {
        let refresh_hz = self.display().refresh_hz;
        self.vsync.lock().unwrap_or_else(|e| e.into_inner()).grid(
            start_ns,
            last_tick_ns,
            refresh_hz,
        )
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // a poisoned state still holds the core's plain data: keep serving
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The display this compositor answers with now.
    pub fn display(&self) -> DisplayModel {
        *self.display.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The display the services answered a monitor report with (task_reports.rs), from now on, with the frame interval the next ticks carry. True when it changed.
    pub fn set_display(&self, display: DisplayModel) -> bool {
        let mut current = self.display.lock().unwrap_or_else(|e| e.into_inner());
        if *current == display {
            return false;
        }
        *current = display;
        true
    }

    /// `getMaxAcquiredBufferCount`.
    pub fn max_acquired_buffer_count(&self) -> i32 {
        i32::try_from(self.lock().compositor.config().max_acquired_buffer_count).unwrap_or(i32::MAX)
    }

    /// The token of the display.
    pub fn display_token(&self) -> SpIBinder {
        self.display_token.clone()
    }

    /// What happened so far.
    pub fn stats(&self) -> Stats {
        self.lock().stats.clone()
    }

    /// The core's counters and this front-end's, as one `key=value` line (`composer: counters ...`).
    pub fn counters_line(&self) -> String {
        self.lock().counters_line()
    }

    /// `setTransactionState`: the parcel a client sent, as the core reads it ([`bridge::read_parcel`], `TransactionState::decode_call`), queued for the next tick. All under one hold of the lock: the descriptors
    /// the parcel carried are the core's to name from the moment they are taken, and a parcel that does not decode gives them back at once.
    pub fn set_transaction_state(&self, data: &BorrowedParcel<'_>) -> Result<(), StatusCode> {
        let mut st = self.lock();
        let State {
            objects,
            foreign,
            fds,
            ..
        } = &mut *st;
        let held = fds.len();
        let wire = bridge::read_parcel(data, objects, foreign, fds);
        st.stats.fds_taken += (st.fds.len() - held) as u64;
        let decoded = wire.and_then(|w| {
            TransactionState::decode_call(&w).map_err(|e| {
                // the dispatcher's reply hook counts the BAD_VALUE with this cause (surface_flinger.rs)
                atl_diag::set_cause(&e.to_string());
                StatusCode::BAD_VALUE
            })
        });
        match decoded {
            Ok(t) => {
                st.stats.transactions += 1;
                let tid = rustix::thread::gettid().as_raw_nonzero().get();
                let from_taker = st
                    .mailboxes
                    .iter()
                    .flatten()
                    .any(|(_, m)| m.latch().taker() == Some(tid));
                // only a buffer can leave this thread waiting in dequeueBuffer; its geometry-only transactions (ViewRootImpl) block nothing
                let presents = t.composer_states.iter().any(|s| s.sets_buffer());
                if from_taker && presents {
                    st.taker_queued.push(t.id);
                }
                st.compositor.queue_transaction(t);
                drop(st);
                // the in-process binder call runs on the thread that queued the buffer (EGL, Vulkan, hwui, a Surface drawn in software alike): that thread is on the frame chain
                if presents {
                    atl_thread_tier::join_frame_chain();
                }
                self.notify();
                Ok(())
            }
            Err(e) => {
                st.close_unreferenced();
                Err(e)
            }
        }
    }

    /// A post-draw Transaction the window service forwards from the app's `IWindowSession.finishDrawing`, as libgui parcelled it (bytes + their objects), queued for the next tick as
    /// `setTransactionState` would queue it. AOSP: WMS merges it into the window's sync / pending transaction (WindowStateAnimator.finishDrawingLocked:251-252) and the next traversal
    /// applies that to SurfaceFlinger, whose `setTransactionState` this joins; `Transaction::into_state` is what that `apply` sends. Counted received and applied (dropped under the gate's break).
    pub fn apply_post_draw(&self, t: SurfaceControl_Transaction) -> Result<(), StatusCode> {
        let mut st = self.lock();
        st.stats.post_draw_received += 1;
        if !self.post_draw {
            return Ok(());
        }
        let State {
            objects,
            foreign,
            fds,
            ..
        } = &mut *st;
        let held = fds.len();
        let mut bytes = t.data;
        let mut offsets = Vec::with_capacity(t.objects.len());
        for (offset, object) in t.objects {
            match object {
                TransactionObject::Binder(Some(b)) => {
                    set_binder_key(&mut bytes, offset, bridge::binder_key(b, objects, foreign));
                }
                // a null binder is no object in libbinder's table: the framer never lists one
                TransactionObject::Binder(None) => return Err(StatusCode::BAD_VALUE),
                TransactionObject::Fd(fd) => bridge::take_fd(&mut bytes, offset, fd, fds),
            }
            offsets.push(offset);
        }
        st.stats.fds_taken += (st.fds.len() - held) as u64;
        let decoded = WireParcel::from_wire(bytes, offsets)
            .and_then(|w| {
                let mut r = w.reader();
                let t = Transaction::read(&mut r)?;
                r.finish()?;
                Ok(t)
            })
            .map_err(|e| {
                // the UI agent dispatcher's reply hook counts the BAD_VALUE with this cause (atl-services-wire ui_agent.rs)
                atl_diag::set_cause(&e.to_string());
                StatusCode::BAD_VALUE
            });
        match decoded {
            Ok(t) => {
                st.stats.post_draw_applied += 1;
                st.compositor.queue_transaction(t.into_state());
                drop(st);
                self.notify();
                Ok(())
            }
            Err(e) => {
                st.close_unreferenced();
                Err(e)
            }
        }
    }

    /// `createSurface`: a layer with a new handle. `parent` is the handle of the parent layer (null: a root, in `layer_stack`: a Task's window root in its Task's, an app's own root in
    /// [`NO_TASK_STACK`]; a child takes its parent's); `fills_color`, `flags` as [`LayerSpec::fills_color`], [`LayerSpec::flags`]. Returns the handle and the layer id.
    pub fn create_layer(
        self: &Arc<Self>,
        name: &str,
        parent: Option<&mut SpIBinder>,
        layer_stack: u32,
        fills_color: bool,
        flags: u32,
    ) -> Result<(SpIBinder, i32), StatusCode> {
        let key_cell = Arc::new(AtomicU64::new(0));
        let handle = Handle {
            key: Arc::clone(&key_cell),
            composer: Arc::downgrade(self),
        };
        let mut sp = BnLayerHandle::new_binder(handle, BinderFeatures::default()).as_binder();
        let weak = sp.downgrade();
        let mut st = self.lock();
        let key = st.objects.key_for(&weak);
        let parent = parent.map(|p| BinderKey::Local(st.objects.key_for(&p.downgrade())));
        let id = st.next_layer_id;
        st.next_layer_id += 1;
        let created = st.compositor.create_layer(LayerSpec {
            handle: canonical_binder(key),
            id,
            name: name.to_owned(),
            parent,
            layer_stack,
            fills_color,
            flags,
        });
        if created.is_err() {
            st.objects.remove(key);
            return Err(StatusCode::BAD_VALUE);
        }
        st.stats.layers_created += 1;
        // the handle's end now ends the layer
        key_cell.store(key, Ordering::Release);
        drop(st);
        Ok((sp, id))
    }

    /// Places layer `id` at (`x`, `y`) in its parent: the window service's frame origin for a window (ui_agent WINDOW_POSITION). BAD_VALUE for an unknown layer.
    pub fn set_layer_position(&self, id: i32, x: f32, y: f32) -> Result<(), StatusCode> {
        if !self.lock().compositor.set_position(id, x, y) {
            return Err(StatusCode::BAD_VALUE);
        }
        self.notify();
        Ok(())
    }

    /// Orders window layer `id` at `z` and hides or shows it ([`Compositor::set_window_layer`]; ui_agent WINDOWS). BAD_VALUE for an unknown layer.
    pub fn set_window_layer(&self, id: i32, z: i32, hidden: bool) -> Result<(), StatusCode> {
        if !self.lock().compositor.set_window_layer(id, z, hidden) {
            return Err(StatusCode::BAD_VALUE);
        }
        self.notify();
        Ok(())
    }

    /// Sets colour layer `id` (the window service's dim layer, ui_agent DIM_LAYER; Compositor::set_color_layer). BAD_VALUE for an unknown layer or anchor.
    pub fn set_color_layer(&self, id: i32, c: ColorLayer) -> Result<(), StatusCode> {
        if !self.lock().compositor.set_color_layer(id, c) {
            return Err(StatusCode::BAD_VALUE);
        }
        self.notify();
        Ok(())
    }

    /// Under the core lock and every mailbox's latch: the core learns what the windows hold now, and when a window reported, the replaced buffers no window holds are released, with the read fences
    /// they exported (moved into `fences`, open until the calls are delivered), followed by the completions they held back. The hold set is the union of all windows' (or empty under the gate's
    /// break, `hold_shown` false): the core keeps one hold set, so one window's alone would release the buffers another window shows.
    fn presenter_releases(
        &self,
        st: &mut State,
        latches: &mut [(u32, Latch<'_>)],
        fences: &mut HashMap<i32, OwnedFd>,
    ) -> Vec<ClientCall> {
        let held: BTreeSet<u64> = if self.hold_shown {
            latches.iter().flat_map(|(_, l)| l.held()).collect()
        } else {
            BTreeSet::new()
        };
        st.compositor.set_held(&held);
        st.read_fences.retain(|id, _| !held.contains(id));
        let mut reported: Option<HashMap<u64, OwnedFd>> = None;
        for (_, latch) in latches.iter_mut() {
            if let Some(report) = latch.take_report() {
                reported.get_or_insert_default().extend(report);
            }
        }
        let Some(mut report) = reported else {
            return Vec::new();
        };
        let mut calls = st.compositor.painted(&held);
        fences.extend(attach_read_fences(&mut calls, &mut report));
        for (id, fence) in report {
            if st.compositor.holds_buffer(id) {
                st.read_fences.insert(id, fence);
            } else {
                // its buffer the core released already (never retired): dropped, closing a sync_file does not signal or cancel it
                st.stats.releases_fenced_unmatched += 1;
            }
        }
        calls
    }

    /// Gives the tick's releases of buffers that left the scene while a layer still held them the read fence the window exported for them ([`State::read_fences`]); a kept fence whose buffer the
    /// core no longer holds found no release and is dropped (`releases_fenced_unmatched`).
    fn kept_read_fences(
        st: &mut State,
        calls: &mut [ClientCall],
        fences: &mut HashMap<i32, OwnedFd>,
    ) {
        fences.extend(attach_read_fences(calls, &mut st.read_fences));
        let State {
            compositor,
            read_fences,
            stats,
            ..
        } = st;
        read_fences.retain(|id, _| {
            let kept = compositor.holds_buffer(*id);
            if !kept {
                stats.releases_fenced_unmatched += 1;
            }
            kept
        });
    }

    /// The last reference to a layer's handle went away: the core processes the death at a tick, as SurfaceFlinger does ([`Compositor::handle_destroyed`]), so the layer's buffers are released through the tick's
    /// own hold and scene path. Keys are never reused ([`ObjectMap`]), so the key stays valid for a layer that outlives its handle.
    fn layer_dropped(&self, key: u64) {
        let mut st = self.lock();
        let gone = st.objects.remove(key);
        st.compositor.handle_destroyed(BinderKey::Local(key));
        drop(st);
        // a weak reference: dropping it takes no lock of ours
        drop(gone);
        self.notify();
    }

    /// `createDisplayEventConnection`: a connection with vsync off, and what its client gets of the channel: the end it reads, and a duplicate of the end the compositor writes
    /// (EventThreadConnection::stealReceiveChannel hands BitTube both; the real client has no use for the second).
    pub fn create_display_event_connection(
        &self,
    ) -> std::io::Result<(ConnectionId, (OwnedFd, OwnedFd))> {
        let (ours, theirs) = vsync::channel()?;
        let send = ours.try_clone()?;
        let mut st = self.lock();
        let id = st.events.create_connection();
        st.tubes.insert(id, ours);
        Ok((id, (theirs, send)))
    }

    /// The connection's service object went away.
    pub fn remove_connection(&self, id: ConnectionId) {
        let mut st = self.lock();
        st.events.remove_connection(id);
        st.tubes.remove(&id);
    }

    /// `setVsyncRate`.
    pub fn set_vsync_rate(&self, id: ConnectionId, count: i32) {
        let mut st = self.lock();
        st.events
            .set_vsync_rate(id, u32::try_from(count).unwrap_or(0));
        drop(st);
        self.notify();
    }

    /// `requestNextVsync`.
    pub fn request_next_vsync(&self, id: ConnectionId) {
        let mut st = self.lock();
        st.events.request_next_vsync(id);
        drop(st);
        self.notify();
    }

    /// `getLatestVsyncEventData`: the last tick's timelines, or, before the first tick, those a tick now would have.
    pub fn latest_vsync_event_data(&self) -> VsyncEventData {
        let st = self.lock();
        if let Some(data) = st.events.latest_vsync_event_data() {
            return data.clone();
        }
        let mut probe = EventThread::new(DISPLAY_ID);
        probe.on_frame_tick(FrameTick {
            vsync_id: st.next_vsync_id + 1,
            timestamp: monotonic_ns(),
            interval: self.display().vsync_period_ns(),
        });
        probe
            .latest_vsync_event_data()
            .cloned()
            .unwrap_or_else(|| VsyncEventData {
                frame_interval: self.display().vsync_period_ns(),
                preferred_frame_timeline_index: 0,
                frame_timelines: Vec::new(),
                number_queued_buffers: 0,
            })
    }

    /// The binder behind `key`, if it is alive.
    fn resolve(&self, key: u64) -> Option<SpIBinder> {
        let st = self.lock();
        match st.foreign.get(&key) {
            Some(binder) => Some(binder.clone()),
            None => st.objects.get(key)?.promote(),
        }
    }

    /// Runs the frame clock and the present thread on threads of `threads` until [`Composer::stop`]. The present thread delivers the core's calls into libgui, whose SurfaceControl callbacks call into Java:
    /// it must be one the VM knows ([`VmHost`]).
    pub fn start(
        self: &Arc<Self>,
        threads: &dyn VmHost,
        presenter: Presenter,
    ) -> std::io::Result<()> {
        // the tier the clock starts in, once; a change is logged by on_presented
        tracing::info!(
            "atl-composer: vsync source {} ({}) period_ns={}",
            clock::Tier::FreeRunning.name(),
            match presenter {
                Presenter::Sink(_) => "headless: no display presents",
                Presenter::Window => "no vsync presentation sample yet",
            },
            atl_services_types::display_model::period_ns(self.display().refresh_hz)
        );
        let sink = match presenter {
            Presenter::Sink(sink) => Some(sink),
            Presenter::Window => {
                self.lock().mailboxes = Some(BTreeMap::new());
                // the gate's no-deadlock row reads the bound from here
                tracing::info!(
                    "atl-composer: ui: backpressure={} bound_ms={}",
                    self.backpressure,
                    BACKPRESSURE_BOUND_NS / 1_000_000
                );
                None
            }
        };
        let (frames, queue) = sync_channel(FRAMES_QUEUED);
        let me = Arc::clone(self);
        threads.spawn(
            "atl-frame-present",
            Box::new(move || me.present_frames(sink, queue)),
        )?;
        let me = Arc::clone(self);
        threads.spawn("atl-frame-clock", Box::new(move || me.run(frames)))
    }

    /// A compositor started headless (a Sink presenter, [`Presenter::Sink`]) is shown by windows from now on (a process that opens its first window late, OPEN_TASK of another package's Task): each tick
    /// publishes into per-Task mailboxes ([`Composer::mailbox`]) instead of the frame's scenes, so the Sink sees none. Idempotent; a compositor that started with a window is in UI mode already.
    pub fn enter_ui_mode(&self) {
        let entered = {
            let mut st = self.lock();
            let was_headless = st.mailboxes.is_none();
            if was_headless {
                st.mailboxes = Some(BTreeMap::new());
            }
            was_headless
        };
        if entered {
            tracing::info!(
                "atl-composer: ui: backpressure={} bound_ms={}",
                self.backpressure,
                BACKPRESSURE_BOUND_NS / 1_000_000
            );
        }
    }

    /// Ends the clock thread and closes the descriptors held.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let held = std::mem::take(&mut self.lock().fds);
        drop(held);
        self.notify();
    }

    /// The clock: parks while nothing wants a frame and no release report waits; a report alone is answered at once (its releases are what a blocked producer waits for), work waits for the next grid point.
    /// The grid follows the window's presented frames (UI mode) from tick to tick: [`Composer::grid`].
    fn run(&self, frames: SyncSender<Frame>) {
        let start = monotonic_ns();
        loop {
            let seen = self.wake.generation();
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let (wants, mailboxes) = {
                let st = self.lock();
                (st.wants_frame(), st.mailboxes())
            };
            let reported = mailboxes.iter().any(|(_, m)| m.has_report());
            if !wants {
                if reported {
                    // an error means the present thread is gone: the process is ending
                    let _ = frames.send(self.release_frame());
                } else {
                    // a counters line held back by its period is logged when the period ends, unless work wakes the clock first
                    let pending = self.lock().counters_wait(monotonic_ns());
                    match pending {
                        Some(wait) => {
                            self.wake.park_for(seen, wait);
                            let mut st = self.lock();
                            if st.in_flight.is_empty() && !st.wants_frame() {
                                st.log_counters(monotonic_ns());
                            }
                        }
                        None => self.wake.park(seen),
                    }
                }
                continue;
            }
            let now = monotonic_ns();
            let last = self.lock().last_tick_ns;
            let (origin, interval) = self.grid(start, last);
            let at = clock::next_dispatch(origin, interval, now, last);
            std::thread::sleep(Duration::from_nanos(u64::try_from(at - now).unwrap_or(0)));
            let (frame, published) = self.tick(at, interval);
            let _ = frames.send(frame);
            for stack in published {
                self.request_frame(stack);
            }
        }
    }

    /// The windows' release reports between ticks, as a frame of its own for the present thread.
    fn release_frame(&self) -> Frame {
        let mut st = self.lock();
        let mut fences = HashMap::new();
        let mailboxes = st.mailboxes();
        let mut latches: Vec<(u32, Latch<'_>)> =
            mailboxes.iter().map(|(s, m)| (*s, m.latch())).collect();
        let calls = self.presenter_releases(&mut st, &mut latches, &mut fences);
        drop(latches);
        let frame = Frame {
            scenes: Vec::new(),
            calls,
            fences,
        };
        st.in_flight.push_back(frame.fds());
        frame
    }

    /// One frame clock tick at `at_ns`: the core applies what is due, vsync goes out, and the frame is returned for the present thread to show (headless) and deliver; UI mode publishes each stack's scene
    /// into its mailbox under the same hold of the core lock and every mailbox's, so no window takes a scene whose buffers this latch released. A stack whose window has not taken its last scene holds
    /// instead ([`latch_rule`], [`tick_rule`]). Returns the stacks published into. Nothing here waits on pixels or on a window: a tick that did would miss the next grid point, and every client's vsync with it.
    fn tick(&self, at_ns: i64, interval_ns: i64) -> (Frame, Vec<u32>) {
        let mut st = self.lock();
        st.stats.ticks += 1;
        if let Some(last) = st.last_tick_ns {
            let quarters = (at_ns - last) * 4;
            if quarters < interval_ns * 3 {
                st.stats.ticks_short += 1;
            }
            let bucket = TICK_INTERVAL_BOUNDS
                .iter()
                .position(|b| quarters < interval_ns * b)
                .unwrap_or(TICK_INTERVAL_BOUNDS.len());
            st.stats.tick_intervals[bucket] += 1;
        }
        st.last_tick_ns = Some(at_ns);
        let late_us = u64::try_from((monotonic_ns() - at_ns) / 1000).unwrap_or(0);
        st.stats.tick_late_max_us = st.stats.tick_late_max_us.max(late_us);
        let ui = st.mailboxes.is_some();
        let mailboxes = st.mailboxes();
        let mut latches: Vec<(u32, Latch<'_>)> =
            mailboxes.iter().map(|(s, m)| (*s, m.latch())).collect();
        let mut all = std::mem::take(&mut st.pending_calls);
        let mut fences = HashMap::new();
        if ui {
            all.extend(self.presenter_releases(&mut st, &mut latches, &mut fences));
        }
        let rule = if self.backpressure {
            let same_thread = !st.taker_queued.is_empty();
            tick_rule(
                latches
                    .iter()
                    .map(|(s, l)| (*s, latch_rule(l.pending_since(), at_ns, same_thread))),
            )
        } else {
            TickRule::default()
        };
        let FrameOutput { scenes, calls } = if rule.hold_all {
            st.stats.backpressure_holds += 1;
            FrameOutput::default()
        } else {
            st.stats.latches += 1;
            st.stats.latches_unpainted += u64::from(rule.unpainted);
            st.stats.backpressure_same_thread += u64::from(rule.same_thread);
            let out = st.compositor.on_frame(at_ns, &rule.holding);
            let State {
                compositor,
                taker_queued,
                ..
            } = &mut *st;
            taker_queued.retain(|&id| compositor.is_queued(id));
            out
        };
        st.next_vsync_id += 1;
        let tick = FrameTick {
            vsync_id: st.next_vsync_id,
            timestamp: at_ns,
            interval: interval_ns,
        };
        for (id, event) in st.events.on_frame_tick(tick) {
            let sent = match st.tubes.get(&id) {
                Some(tube) => vsync::send_event(tube, &event).is_ok(),
                None => false,
            };
            if sent {
                st.stats.vsync_sent += 1;
            } else {
                st.stats.vsync_dropped += 1;
            }
        }
        all.extend(calls);
        Self::kept_read_fences(&mut st, &mut all, &mut fences);
        let mut shown = Vec::new();
        let mut published = Vec::new();
        for scene in scenes {
            let stack = scene.layer_stack;
            if !ui {
                st.stats.scenes += 1;
                shown.push(scene);
            } else if stack == NO_TASK_STACK || scene.quads.is_empty() {
                st.stats.scenes_unshown += 1;
            } else {
                st.stats.scenes += 1;
                match latches.iter_mut().find(|(s, _)| *s == stack) {
                    Some((_, latch)) => latch.publish(scene, at_ns),
                    // the stack's first mention: its mailbox is made here, under the core lock, so no other thread holds its latch yet (the lock order is not at stake)
                    None => {
                        if let Some(m) = st.mailbox(stack) {
                            m.latch().publish(scene, at_ns);
                        }
                    }
                }
                published.push(stack);
            }
        }
        drop(latches);
        let frame = Frame {
            scenes: shown,
            calls: all,
            fences,
        };
        st.in_flight.push_back(frame.fds());
        // a producer that always has a transaction queued (held by backpressure) keeps the clock from ever idling, where deliver_frame logs: the line comes from here then, once per period
        st.log_counters(monotonic_ns());
        (frame, published)
    }

    /// The present thread: each frame in order, the scene to the sink (headless) and then the calls to the clients. The order is what lets a sink read a buffer here: the release of a buffer comes in a later tick's calls than the scene that shows it, so the producer cannot rewrite it during the read.
    fn present_frames(&self, mut sink: Option<Box<dyn SceneSink>>, frames: Receiver<Frame>) {
        for frame in frames {
            if let Some(sink) = sink.as_mut() {
                for scene in &frame.scenes {
                    sink.present(scene);
                }
            }
            self.lock().stats.releases_fenced += frame.fences.len() as u64;
            self.deliver_frame(frame.calls, &frame.fences);
        }
    }

    /// One frame's calls into the clients, then the bookkeeping that frees its descriptors.
    fn deliver_frame(&self, calls: Vec<ClientCall>, fences: &HashMap<i32, OwnedFd>) {
        self.deliver_all(calls, fences);
        let mut st = self.lock();
        st.in_flight.pop_front();
        // the calls are delivered (a release channel is written): what the core names no longer can be closed
        st.close_unreferenced();
        // the clock is about to park: nothing is left to count, so this is the line the gate reads
        if st.in_flight.is_empty() && !st.wants_frame() {
            st.log_counters(monotonic_ns());
            // held back: the clock thread may already be parked without a deadline (it saw nothing pending); wake it so it parks until the period ends and logs the line
            if st.counters_pending {
                drop(st);
                self.notify();
            }
        }
    }

    fn deliver_all(&self, calls: Vec<ClientCall>, fences: &HashMap<i32, OwnedFd>) {
        for call in calls {
            let delivered = self.deliver(&call, fences);
            if let Err(why) = &delivered {
                tracing::warn!("composer: callback failed: {why}");
            }
            let mut st = self.lock();
            if delivered.is_ok() {
                st.stats.callbacks_sent += 1;
            } else {
                st.stats.callbacks_failed += 1;
            }
        }
    }

    /// One call of the core into a client: `Ok` when it arrived, else why not. A release fence is one of the frame's own `fences`, else a descriptor the composer holds.
    fn deliver(&self, call: &ClientCall, fences: &HashMap<i32, OwnedFd>) -> Result<(), String> {
        let (listener, code, wire) = match call {
            ClientCall::TransactionCompleted { listener, stats } => {
                (listener, ON_TRANSACTION_COMPLETED, stats.encode_call())
            }
            ClientCall::ReleaseBuffer { listener, release } => {
                (listener, ON_RELEASE_BUFFER, release.encode_call())
            }
            // the layer's BufferReleaseChannel: one datagram on the producer's socket (BBQ reads it on its own thread)
            ClientCall::ReleaseOnChannel { channel, release } => {
                let (datagram, fence) = release.channel_datagram();
                let held = |fd: i32, what: &str| {
                    self.lock()
                        .fds
                        .get(&fd)
                        .cloned()
                        .ok_or_else(|| format!("{what} fd {fd} is not held"))
                };
                let socket = held(channel.fd, "release channel")?;
                let composer_fence = fence
                    .filter(|f| !fences.contains_key(&f.fd))
                    .map(|f| held(f.fd, "release fence"))
                    .transpose()?;
                let fence = fence
                    .and_then(|f| fences.get(&f.fd))
                    .map(|f| f.as_fd())
                    .or(composer_fence.as_deref().map(|f| f.as_fd()));
                match vsync::send_datagram_with_fd(&*socket, &datagram, fence) {
                    Ok(()) => self.lock().stats.releases_on_channel += 1,
                    // the queue that held the other end is gone (its BBQ was destroyed, or its process closed it): nobody is waiting for the release
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::NotConnected
                        ) =>
                    {
                        self.lock().stats.releases_peer_gone += 1
                    }
                    Err(e) => return Err(format!("release channel fd {}: {e}", channel.fd)),
                }
                return Ok(());
            }
        };
        let wire = wire.map_err(|e| format!("encoding the call: {e}"))?;
        let binder = self
            .listener_binder(listener)
            .ok_or_else(|| format!("listener {listener:?} is gone"))?;
        // a release fence is the frame's own (`fences`, open until these calls are delivered), or the acquire fence of a buffer the core released unread (open while its frame is in flight); the call takes a dup of it
        let resolve_fd = |fd: i32| {
            fences
                .get(&fd)
                .and_then(|f| f.try_clone().ok())
                .or_else(|| self.lock().fds.get(&fd).and_then(|f| f.try_clone().ok()))
        };
        listener::call(binder, code, &wire, &|key| self.resolve(key), &resolve_fd)
            .map_err(|e| format!("transaction {code} to the listener: {e:?}"))
    }

    fn listener_binder(&self, listener: &StrongBinder) -> Option<SpIBinder> {
        match listener.key()? {
            BinderKey::Local(key) => self.resolve(key),
            BinderKey::Handle(_) => None,
        }
    }
}

#[cfg(test)]
mod latch_tests {
    use super::*;

    /// Empty slot -> latch (the first frame included); untaken for less than the bound -> hold; at or past it -> latch over it. The bound is the spec here, not a number the rule computes.
    #[test]
    fn holds_only_while_a_present_is_pending_and_within_the_bound() {
        let since = 1_000;
        assert_eq!(latch_rule(None, since, false), Latching::Latch);
        assert_eq!(latch_rule(Some(since), since, false), Latching::Hold);
        assert_eq!(
            latch_rule(Some(since), since + BACKPRESSURE_BOUND_NS - 1, false),
            Latching::Hold
        );
        assert_eq!(
            latch_rule(Some(since), since + BACKPRESSURE_BOUND_NS, false),
            Latching::LatchUnpainted
        );
    }

    /// A transaction queued on the window's take thread: no hold (the producer would block the take that releases its buffer); empty slot and past-bound cases unchanged.
    #[test]
    fn never_holds_a_producer_on_the_take_thread() {
        let since = 1_000;
        assert_eq!(latch_rule(None, since, true), Latching::Latch);
        assert_eq!(
            latch_rule(Some(since), since, true),
            Latching::LatchSameThread
        );
        assert_eq!(
            latch_rule(Some(since), since + BACKPRESSURE_BOUND_NS, true),
            Latching::LatchUnpainted
        );
    }

    /// One window: its hold stops the core as a whole, as before Tasks had stacks. No window yet: the core runs.
    #[test]
    fn one_holding_window_stops_the_core() {
        let rule = tick_rule([(3, Latching::Hold)]);
        assert!(rule.hold_all);
        assert_eq!(tick_rule([]), TickRule::default());
        assert!(!tick_rule([(3, Latching::Latch)]).hold_all);
    }

    /// A window that never takes (hidden, minimised) holds only its own stack: the other stack latches, and the core gets the holding stack to keep.
    #[test]
    fn a_mailbox_never_taken_does_not_stop_the_other_stack() {
        let rule = tick_rule([(3, Latching::Hold), (5, Latching::Latch)]);
        assert!(!rule.hold_all);
        assert_eq!(rule.holding, BTreeSet::from([3]));
        let rule = tick_rule([(3, Latching::Hold), (5, Latching::LatchUnpainted)]);
        assert!(!rule.hold_all && rule.unpainted && !rule.same_thread);
        assert_eq!(rule.holding, BTreeSet::from([3]));
    }
}
