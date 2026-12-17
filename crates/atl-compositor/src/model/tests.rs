// SPDX-License-Identifier: AGPL-3.0-or-later
//! Model tests. Expected values are derived from the rules in the module docs (BBQ's accounting, SurfaceFlinger's z-order and release semantics), not from the model's own output.

use super::*;
use atl_libgui_parcel::parcel::{BINDER_TYPE_BINDER, FlatObject};
use atl_libgui_parcel::state::{BufferReleaseEndpoint, GraphicBuffer};

fn local(cookie: u64) -> StrongBinder {
    StrongBinder {
        obj: FlatObject {
            ty: BINDER_TYPE_BINDER,
            flags: 0,
            binder: cookie ^ 0xff,
            cookie,
        },
        stability: 0,
    }
}

/// The presenter took `scene` and holds exactly its buffers (what the composer's mailbox reports after a take).
fn taken(c: &mut Compositor, scene: &Scene) {
    let ids: BTreeSet<u64> = scene
        .quads
        .iter()
        .filter_map(Quad::buffer)
        .map(|b| b.buffer.id)
        .collect();
    c.set_held(&ids);
}

/// What a tick gave with every layer in one stack.
#[derive(Debug)]
struct Tick {
    scene: Option<Scene>,
    calls: Vec<ClientCall>,
}

/// One tick, nothing holding, every layer in one stack.
fn tick(c: &mut Compositor, now_ns: i64) -> Tick {
    let FrameOutput { mut scenes, calls } = c.on_frame(now_ns, &BTreeSet::new());
    let scene = scenes.pop();
    assert!(scenes.is_empty(), "one stack, one scene");
    Tick { scene, calls }
}

fn key(b: &StrongBinder) -> BinderKey {
    b.key().expect("non-null")
}

fn gbuf(id: u64, w: i32, h: i32) -> GraphicBuffer {
    GraphicBuffer {
        width: w,
        height: h,
        stride: w,
        format: 1,
        layer_count: 1,
        usage: 0x33,
        id,
        generation_number: 0,
        fds: vec![FdObject::new(40 + id as i32, false)],
        ints: vec![],
    }
}

fn spec(handle: StrongBinder, id: i32, parent: Option<BinderKey>) -> LayerSpec {
    LayerSpec {
        handle,
        id,
        name: format!("layer{id}"),
        parent,
        layer_stack: 0,
        fills_color: false,
        flags: 0,
    }
}

/// What BBQ's `acquireNextBufferLocked` puts in a transaction: the buffer (first time) or its cached id, frame number, release listener, callback registration, backpressure.
/// One argument per thing BBQ varies; a struct would only rename them at every call site.
#[allow(clippy::too_many_arguments)]
fn buffer_state(
    layer: &StrongBinder,
    listener: &StrongBinder,
    id: u64,
    frame: u64,
    w: i32,
    h: i32,
    cache_hit: bool,
    callback: i64,
) -> LayerState {
    let mut s = LayerState::new();
    s.surface = *layer;
    s.what = what::E_BUFFER_CHANGED
        | what::E_HAS_LISTENER_CALLBACKS_CHANGED
        | what::E_BUFFER_CROP_CHANGED;
    s.buffer_crop = Rect {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    s.buffer_data = Some(BufferData {
        flags: buffer_data_change::CACHED_BUFFER_CHANGED | buffer_data_change::FRAME_NUMBER_CHANGED,
        buffer: (!cache_hit).then(|| gbuf(id, w, h)),
        acquire_fence: None,
        frame_number: frame,
        release_buffer_listener: *listener,
        release_buffer_endpoint: *listener,
        cached_buffer_token: *listener,
        cached_buffer_id: id,
        has_barrier: false,
        barrier_frame_number: 0,
        producer_id: 1,
        dequeue_time: -1,
    });
    s.listeners = vec![ListenerCallbacks {
        listener: *listener,
        callback_ids: vec![CallbackId {
            id: callback,
            ty: CallbackId::ON_COMPLETE,
        }],
    }];
    s
}

fn tx(states: Vec<LayerState>) -> TransactionState {
    let mut t = TransactionState::new();
    t.may_contain_buffer = true;
    t.composer_states = states;
    t
}

fn flags_state(layer: &StrongBinder, flags: u32, mask: u32) -> LayerState {
    let mut s = LayerState::new();
    s.surface = *layer;
    s.what = what::E_FLAGS_CHANGED;
    s.flags = flags;
    s.mask = mask;
    s
}

fn channel_state(layer: &StrongBinder, fd: i32) -> LayerState {
    let mut s = LayerState::new();
    s.surface = *layer;
    s.what = what::E_BUFFER_RELEASE_CHANNEL_CHANGED;
    s.buffer_release_channel = Some(BufferReleaseEndpoint {
        name: "ch".into(),
        fd: FdObject::new(fd, false),
    });
    s
}

/// The releases the completions in `calls` carry (`previous_release_callback_id`), in order.
fn carried_releases(calls: &[ClientCall]) -> Vec<ReleaseCallbackId> {
    let mut out = Vec::new();
    for call in calls {
        if let ClientCall::TransactionCompleted { stats, .. } = call {
            for ts in &stats.transaction_stats {
                for ss in &ts.surface_stats {
                    if ss.previous_release_callback_id != NO_RELEASE_CALLBACK {
                        out.push(ss.previous_release_callback_id);
                    }
                }
            }
        }
    }
    out
}

fn releases(calls: &[ClientCall]) -> Vec<ReleaseCallbackId> {
    let mut ids: Vec<ReleaseCallbackId> = calls
        .iter()
        .filter_map(|c| match c {
            ClientCall::ReleaseBuffer { release, .. }
            | ClientCall::ReleaseOnChannel { release, .. } => Some(release.callback_id),
            _ => None,
        })
        .collect();
    // a dropped buffer's release goes to its listener and then its channel, back to back: one release
    ids.dedup();
    ids
}

/// A BBQ-like producer against the model for 25 frames: its accounting (acquired = queued - released) must stay under `max + 2` the whole run, which only holds when every replaced buffer is released.
#[test]
fn every_acquired_buffer_is_released_and_the_producer_never_stalls() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![
        flags_state(
            &layer,
            layer_flags::ENABLE_BACKPRESSURE,
            layer_flags::ENABLE_BACKPRESSURE,
        ),
        channel_state(&layer, 90),
    ]));
    tick(&mut c, 1);

    let mut acquired = 0u64;
    let mut released = 0u64;
    let mut stall_limit_hit = false;
    for frame in 1..=25u64 {
        // the producer queues frame N when it is under its limit, as BBQ's acquireNextBufferLocked does
        let limit = u64::from(c.config().max_acquired_buffer_count) + 2;
        if acquired - released >= limit {
            stall_limit_hit = true;
        }
        let first_use = frame <= 3; // three buffers rotate: ids 101..=103
        let id = 100 + ((frame - 1) % 3) + 1;
        c.queue_transaction(tx(vec![buffer_state(
            &layer,
            &listener,
            id,
            frame,
            64,
            48,
            !first_use,
            frame as i64,
        )]));
        acquired += 1;
        let out = tick(&mut c, frame as i64 * 16);
        released += releases(&out.calls).len() as u64;
        assert!(out.scene.is_some());
        assert_eq!(out.scene.as_ref().unwrap().quads.len(), 1);
    }
    assert!(
        !stall_limit_hit,
        "producer reached acquired >= max + 2: releases are missing"
    );
    // the buffer on screen is the only one not released
    assert_eq!(released, acquired - 1);
    assert_eq!(c.counters().buffers_acquired, 25);
    assert_eq!(c.counters().buffers_released, 24);
    assert_eq!(c.counters().cache_misses, 0);
    c.handle_destroyed(key(&layer));
    let end = tick(&mut c, 26 * 16).calls;
    assert_eq!(
        releases(&end).len(),
        1,
        "destroying the layer releases the shown buffer"
    );
    assert_eq!(c.counters().buffers_released, 25);
}

/// AOSP `callReleaseBufferCallback`: a replaced buffer the presenter never took goes to its listener, then to its channel, both with the replaced buffer's id, and both before the
/// completion of the transaction that replaced it (BBQ fakes a release that a completion overtakes: BLASTBufferQueue.cpp:415-427).
#[test]
fn dropped_release_goes_to_the_listener_then_the_channel_before_the_completion() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    tick(&mut c, 10);
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 20);
    let listener_at = out
        .calls
        .iter()
        .position(|c| matches!(c, ClientCall::ReleaseBuffer { .. }))
        .expect("an onReleaseBuffer call");
    let channel_at = out
        .calls
        .iter()
        .position(|c| matches!(c, ClientCall::ReleaseOnChannel { .. }))
        .expect("a channel release");
    let completion_at = out
        .calls
        .iter()
        .position(|c| matches!(c, ClientCall::TransactionCompleted { .. }))
        .expect("the completion of the replacing transaction");
    assert!(
        listener_at < channel_at && channel_at < completion_at,
        "order: {:?}",
        out.calls
    );
    let ClientCall::ReleaseBuffer {
        release: on_listener,
        ..
    } = &out.calls[listener_at]
    else {
        unreachable!()
    };
    let ClientCall::ReleaseOnChannel { channel, release } = &out.calls[channel_at] else {
        unreachable!()
    };
    assert_eq!(on_listener, release);
    assert_eq!(
        release.callback_id,
        ReleaseCallbackId {
            buffer_id: 201,
            frame_number: 1
        }
    );
    assert_eq!(channel.fd, 90);
    assert_eq!(release.current_max_acquired_buffer_count, 2);
}

/// AOSP: a shown buffer's release rides the completion of the transaction that replaced it (`previousReleaseCallbackId`), and no `onReleaseBuffer` call is made for it (Layer.cpp:1270-1271, 826-831; TransactionCallbackInvoker.cpp:137-145).
/// The presenter takes the scene that shows 201 and draws it until its paint, so the completion waits for that paint and goes with the release then.
#[test]
fn release_without_a_channel_rides_the_completion() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 20);
    assert!(
        out.calls.is_empty(),
        "nothing goes before the paint: {:?}",
        out.calls
    );
    assert_eq!(c.counters().releases_held, 1);
    let paint = c.painted(&BTreeSet::new());
    assert!(
        !paint
            .iter()
            .any(|c| matches!(c, ClientCall::ReleaseBuffer { .. })),
        "no onReleaseBuffer for a shown buffer: {paint:?}"
    );
    let [ClientCall::TransactionCompleted { stats, .. }] = paint.as_slice() else {
        panic!("expected one completion, got {paint:?}")
    };
    let ss = &stats.transaction_stats[0].surface_stats[0];
    assert_eq!(
        ss.previous_release_callback_id,
        ReleaseCallbackId {
            buffer_id: 201,
            frame_number: 1
        }
    );
    assert_eq!(c.counters().releases_carried, 1);
}

/// Design rule 4 (hold per buffer): a replaced buffer the presenter still holds (its newer scene not yet painted) stays retired through a report; the report that drops it from the hold set releases it.
#[test]
fn retired_buffer_still_held_waits_for_the_report_that_drops_it() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 20);
    assert!(out.calls.is_empty(), "201 is held: {:?}", out.calls);
    // a report for another buffer while 201 is still on screen
    let early = c.painted(&BTreeSet::from([201]));
    assert!(early.is_empty(), "201 still held: {early:?}");
    let paint = c.painted(&BTreeSet::from([202]));
    let [ClientCall::TransactionCompleted { stats, .. }] = paint.as_slice() else {
        panic!("expected one completion carrying 201, got {paint:?}")
    };
    assert_eq!(
        stats.transaction_stats[0].surface_stats[0]
            .previous_release_callback_id
            .buffer_id,
        201
    );
}

/// AOSP order within one paint: the replaced buffer's channel write comes first (TransactionCallbackInvoker::sendCallbacks writes `mBufferReleases` before any completion), then the completion of the transaction that replaced it, which carries that release and the new frame number.
#[test]
fn replaced_buffer_is_released_with_its_completion_after_its_channel_write() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    let [ClientCall::TransactionCompleted { stats, .. }] = first.calls.as_slice() else {
        panic!("expected one completion, got {:?}", first.calls)
    };
    assert_eq!(
        stats.transaction_stats[0].surface_stats[0].previous_release_callback_id,
        NO_RELEASE_CALLBACK,
        "nothing was replaced by the first buffer"
    );
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 20);
    assert!(
        out.calls.is_empty(),
        "held until the paint: {:?}",
        out.calls
    );
    let paint = c.painted(&BTreeSet::new());
    let [
        ClientCall::ReleaseOnChannel { channel, release },
        ClientCall::TransactionCompleted { stats, .. },
    ] = paint.as_slice()
    else {
        panic!("expected channel release then completion, got {paint:?}")
    };
    assert_eq!(channel.fd, 90);
    assert_eq!(
        release.callback_id,
        ReleaseCallbackId {
            buffer_id: 201,
            frame_number: 1
        }
    );
    let ss = &stats.transaction_stats[0].surface_stats[0];
    assert_eq!(ss.previous_release_callback_id, release.callback_id);
    assert_eq!(ss.event_stats.frame_number, 2);
}

/// BBQ's own accounting as the libgui code does it (BLASTBufferQueue.cpp:417-427 sweep, SurfaceComposerClient.cpp:560-578 release-from-completion): a release reaches it from the call that carries it, or from its channel only when it blocks for a free buffer (`readBlocking`); at each completion the carried release comes first, then every older buffer still submitted is faked.
/// The contract: no completion finds an older buffer still submitted, and the producer never blocks with no release left to read.
#[test]
fn bbq_accounting_never_fakes_a_release() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![
        flags_state(
            &layer,
            layer_flags::ENABLE_BACKPRESSURE,
            layer_flags::ENABLE_BACKPRESSURE,
        ),
        channel_state(&layer, 90),
    ]));
    tick(&mut c, 1);

    let max_acquired = u64::from(c.config().max_acquired_buffer_count);
    let limit = max_acquired + 2; // mNumAcquired >= mMaxAcquiredBuffers + 2 stalls (BLASTBufferQueue.cpp:564)
    // buffers as (buffer id, frame number): ReleaseCallbackId is not Ord
    let mut submitted: BTreeSet<(u64, u64)> = BTreeSet::new();
    let mut unread: VecDeque<(u64, u64)> = VecDeque::new(); // channel datagrams BBQ has not read
    let mut drawn: BTreeSet<(u64, u64)> = BTreeSet::new(); // what the window draws: the last taken scene, until its paint
    let mut fakes = 0u64;
    let mut early = 0u64;
    for frame in 1..=25u64 {
        while submitted.len() as u64 >= limit {
            let id = unread
                .pop_front()
                .expect("producer stalled: no release left to read");
            submitted.remove(&id);
        }
        // three buffers rotate (ids 101..=103); the first use of each is a full buffer, later ones are cache hits
        let first_use = frame <= 3;
        let buffer_id = 100 + ((frame - 1) % 3) + 1;
        submitted.insert((buffer_id, frame));
        c.queue_transaction(tx(vec![buffer_state(
            &layer,
            &listener,
            buffer_id,
            frame,
            64,
            48,
            !first_use,
            frame as i64,
        )]));
        let out = tick(&mut c, frame as i64 * 16);
        bbq_consume(
            &out.calls,
            &mut submitted,
            &mut unread,
            &drawn,
            &mut fakes,
            &mut early,
        );
        // the presenter takes the scene and paints it: the buffer it replaced stops being drawn at that paint
        if let Some(scene) = &out.scene {
            taken(&mut c, scene);
            drawn.insert((buffer_id, frame));
        }
        let paint = c.painted(&BTreeSet::new());
        drawn.retain(|k| *k == (buffer_id, frame));
        bbq_consume(
            &paint,
            &mut submitted,
            &mut unread,
            &drawn,
            &mut fakes,
            &mut early,
        );
    }
    assert_eq!(fakes, 0, "completions faked {fakes} releases");
    assert_eq!(
        early, 0,
        "{early} releases of a buffer the window still draws"
    );
}

/// One batch of calls as BBQ takes them: a release removes what it submitted, a channel release queues for BBQ to read, and a completion takes its carried release first, then fakes every older buffer
/// still submitted. `drawn` is what the window still draws: a release of one of those is counted in `early`, the case a carried release hits when a completion goes before the paint.
fn bbq_consume(
    calls: &[ClientCall],
    submitted: &mut BTreeSet<(u64, u64)>,
    unread: &mut VecDeque<(u64, u64)>,
    drawn: &BTreeSet<(u64, u64)>,
    fakes: &mut u64,
    early: &mut u64,
) {
    for call in calls {
        match call {
            ClientCall::ReleaseOnChannel { release, .. } => {
                let r = release.callback_id;
                *early += u64::from(drawn.contains(&(r.buffer_id, r.frame_number)));
                unread.push_back((r.buffer_id, r.frame_number));
            }
            ClientCall::ReleaseBuffer { release, .. } => {
                let r = release.callback_id;
                *early += u64::from(drawn.contains(&(r.buffer_id, r.frame_number)));
                submitted.remove(&(r.buffer_id, r.frame_number));
            }
            ClientCall::TransactionCompleted { stats, .. } => {
                for ts in &stats.transaction_stats {
                    for ss in &ts.surface_stats {
                        let carried = ss.previous_release_callback_id;
                        if carried != NO_RELEASE_CALLBACK {
                            let k = (carried.buffer_id, carried.frame_number);
                            *early += u64::from(drawn.contains(&k));
                            submitted.remove(&k);
                        }
                        let sweep: Vec<(u64, u64)> = submitted
                            .iter()
                            .filter(|(_, frame)| *frame < ss.event_stats.frame_number)
                            .copied()
                            .collect();
                        *fakes += sweep.len() as u64;
                        for k in sweep {
                            submitted.remove(&k);
                        }
                    }
                }
            }
        }
    }
}

/// Standalone releases still reach the producer (dropped, cache-miss, destroyed layers): a buffer latched and replaced within one tick was never shown, so its release is not carried.
#[test]
fn buffer_replaced_in_the_tick_it_was_latched_is_released_standalone() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 10);
    assert!(out.calls.iter().any(|c| matches!(
        c,
        ClientCall::ReleaseOnChannel { release, .. } if release.callback_id.buffer_id == 201
    )));
    assert_eq!(c.counters().releases_carried, 0);
}

/// The read fence the window exports for a buffer rides both its release and the completion carrying it (one fence, one descriptor); a buffer no paint names stays NO_FENCE on both; a fence no call names is returned unused.
#[test]
fn attach_read_fences_shares_one_fence_between_a_release_and_its_completion() {
    use std::os::fd::AsRawFd;
    let (fence_a, _peer_a) = std::os::unix::net::UnixStream::pair().unwrap();
    let (fence_unused, _peer_u) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd_a = fence_a.as_raw_fd();
    let carried = ReleaseCallbackId {
        buffer_id: 7,
        frame_number: 3,
    };
    let release = |buffer_id| ReleaseBuffer {
        callback_id: ReleaseCallbackId {
            buffer_id,
            frame_number: 3,
        },
        release_fence: Fence(None),
        current_max_acquired_buffer_count: 2,
    };
    let completion = |previous: ReleaseCallbackId| ClientCall::TransactionCompleted {
        listener: local(2),
        stats: ListenerStats {
            transaction_stats: vec![TransactionStats {
                callback_ids: vec![],
                latch_time: 0,
                present_fence: None,
                surface_stats: vec![SurfaceStats {
                    surface_control: local(1),
                    acquire_time_or_fence: AcquireTimeOrFence::Time(0),
                    previous_release_fence: None,
                    transform_hint: None,
                    current_max_acquired_buffer_count: 2,
                    event_stats: FrameEventHistoryStats::default(),
                    previous_release_callback_id: previous,
                }],
            }],
        },
    };
    let mut calls = vec![
        ClientCall::ReleaseOnChannel {
            channel: FdObject::new(90, false),
            release: release(7),
        },
        completion(carried),
        completion(ReleaseCallbackId {
            buffer_id: 8,
            frame_number: 3,
        }),
    ];
    let mut fences: HashMap<u64, OwnedFd> = HashMap::new();
    fences.insert(7, fence_a.into());
    fences.insert(9, fence_unused.into());
    let held = attach_read_fences(&mut calls, &mut fences);

    let ClientCall::ReleaseOnChannel { release, .. } = &calls[0] else {
        panic!("release moved")
    };
    assert_eq!(release.release_fence.0.as_ref().map(|f| f.fd), Some(fd_a));
    let ClientCall::TransactionCompleted { stats, .. } = &calls[1] else {
        panic!("completion moved")
    };
    let carried_fence = stats.transaction_stats[0].surface_stats[0]
        .previous_release_fence
        .as_ref()
        .and_then(|f| f.0.as_ref())
        .map(|f| f.fd);
    assert_eq!(carried_fence, Some(fd_a));
    let ClientCall::TransactionCompleted { stats, .. } = &calls[2] else {
        panic!("completion moved")
    };
    assert!(
        stats.transaction_stats[0].surface_stats[0]
            .previous_release_fence
            .is_none(),
        "buffer 8 has no fence"
    );
    assert_eq!(held.keys().copied().collect::<Vec<_>>(), vec![fd_a]);
    assert!(
        fences.contains_key(&9),
        "an unnamed fence is left for the caller"
    );
}

/// With backpressure a layer takes one new buffer per tick; the second transaction waits and the first buffer is released only when the second latches.
#[test]
fn backpressure_latches_one_buffer_per_tick() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![
        flags_state(
            &layer,
            layer_flags::ENABLE_BACKPRESSURE,
            layer_flags::ENABLE_BACKPRESSURE,
        ),
        channel_state(&layer, 90),
    ]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 301, 1, 8, 8, false, 1,
    )]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 302, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 10);
    assert_eq!(
        c.pending_transactions(),
        1,
        "the second buffer waits for the next tick"
    );
    assert!(releases(&out.calls).is_empty());
    assert_eq!(
        out.scene.unwrap().quads[0].buffer().unwrap().frame_number,
        1
    );
    let out = tick(&mut c, 20);
    assert_eq!(c.pending_transactions(), 0);
    assert_eq!(
        releases(&out.calls),
        [ReleaseCallbackId {
            buffer_id: 301,
            frame_number: 1
        }]
    );
    assert_eq!(
        out.scene.unwrap().quads[0].buffer().unwrap().frame_number,
        2
    );
}

/// `is_queued` follows one transaction, not the queue: a window-surface buffer (own apply token) is applied at the tick while a backpressured SurfaceView layer keeps its second buffer queued.
/// The composer's same-thread mark is cleared by this answer; "queue empty" never became true here and kept the mark set.
#[test]
fn is_queued_names_one_transaction_while_another_layer_keeps_the_queue_busy() {
    let (surface_view, window, listener) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(surface_view, 7, None)).unwrap();
    c.create_layer(spec(window, 8, None)).unwrap();
    c.queue_transaction(tx(vec![flags_state(
        &surface_view,
        layer_flags::ENABLE_BACKPRESSURE,
        layer_flags::ENABLE_BACKPRESSURE,
    )]));
    let with_id = |mut t: TransactionState, id: u64, token: StrongBinder| {
        t.id = id;
        t.apply_token = token;
        t
    };
    for (id, buffer, frame, callback) in [(11, 301, 1, 1), (12, 302, 2, 2)] {
        c.queue_transaction(with_id(
            tx(vec![buffer_state(
                &surface_view,
                &listener,
                buffer,
                frame,
                8,
                8,
                false,
                callback,
            )]),
            id,
            StrongBinder::NULL,
        ));
    }
    c.queue_transaction(with_id(
        tx(vec![buffer_state(
            &window, &listener, 401, 1, 8, 8, false, 1,
        )]),
        21,
        local(4),
    ));
    assert!(c.is_queued(21) && c.is_queued(12));
    tick(&mut c, 10);
    assert_eq!(
        c.pending_transactions(),
        1,
        "the SurfaceView's second buffer waits"
    );
    assert!(c.is_queued(12));
    assert!(!c.is_queued(21), "the window's buffer was applied");
    assert!(!c.is_queued(11));
}

/// Without backpressure the later buffer replaces the earlier one within the tick, and the replaced buffer is still released.
#[test]
fn without_backpressure_the_replaced_buffer_is_released_in_the_same_tick() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 301, 1, 8, 8, false, 1,
    )]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 302, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 10);
    assert_eq!(
        releases(&out.calls),
        [ReleaseCallbackId {
            buffer_id: 301,
            frame_number: 1
        }]
    );
    assert_eq!(
        out.scene.unwrap().quads[0].buffer().unwrap().frame_number,
        2
    );
}

/// Cache protocol: the first send carries the buffer, later ones only the id; a miss releases the buffer by its cached id at once.
#[test]
fn buffer_cache_hit_miss_and_uncache() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 401, 1, 8, 8, false, 1,
    )]));
    tick(&mut c, 10);
    // cache hit: same id, no buffer
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 401, 2, 8, 8, true, 2,
    )]));
    let out = tick(&mut c, 20);
    assert_eq!(out.scene.unwrap().quads[0].buffer().unwrap().buffer.id, 401);
    assert_eq!(c.counters().cache_misses, 0);
    // uncache then reuse the id: a miss
    let mut t = tx(vec![]);
    t.uncache_buffers = vec![atl_libgui_parcel::transaction::UncacheBuffer {
        token: listener,
        id: 401,
    }];
    c.queue_transaction(t);
    tick(&mut c, 30);
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 401, 3, 8, 8, true, 3,
    )]));
    let out = tick(&mut c, 40);
    assert_eq!(c.counters().cache_misses, 1);
    let rel = releases(&out.calls);
    assert!(
        rel.contains(&ReleaseCallbackId {
            buffer_id: 401,
            frame_number: 3
        }),
        "the missed buffer is released by its cached id: {rel:?}"
    );
}

/// The completion answers each registered callback once, with the layer's handle and `eventStats.frameNumber` = the latched frame (BBQ's transactionCallback needs both).
#[test]
fn transaction_completed_carries_callback_ids_and_frame_numbers() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 501, 11, 8, 8, false, 77,
    )]));
    let out = tick(&mut c, 1234);
    let [ClientCall::TransactionCompleted { listener: l, stats }] = out.calls.as_slice() else {
        panic!("expected one completion, got {:?}", out.calls)
    };
    assert_eq!(*l, listener);
    let ts = &stats.transaction_stats[0];
    assert_eq!(
        ts.callback_ids,
        [CallbackId {
            id: 77,
            ty: CallbackId::ON_COMPLETE
        }]
    );
    assert_eq!(ts.latch_time, 1234);
    assert_eq!(ts.surface_stats.len(), 1);
    assert_eq!(ts.surface_stats[0].surface_control, layer);
    assert_eq!(ts.surface_stats[0].event_stats.frame_number, 11);
    assert_eq!(ts.surface_stats[0].current_max_acquired_buffer_count, 2);
    // the next frame has nothing to answer
    assert!(tick(&mut c, 2000).calls.is_empty());
}

/// A transaction-level callback (no layer) completes with no surface stats; two transactions of one listener share one call.
#[test]
fn transaction_level_callbacks_and_grouping() {
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    let mut t1 = tx(vec![]);
    t1.has_listener_callbacks = true;
    t1.listener_callbacks = vec![ListenerCallbacks {
        listener,
        callback_ids: vec![
            CallbackId {
                id: 1,
                ty: CallbackId::ON_COMMIT,
            },
            CallbackId {
                id: 2,
                ty: CallbackId::ON_COMPLETE,
            },
        ],
    }];
    let mut t2 = t1.clone();
    t2.listener_callbacks[0].callback_ids = vec![CallbackId {
        id: 3,
        ty: CallbackId::ON_COMPLETE,
    }];
    c.queue_transaction(t1);
    c.queue_transaction(t2);
    let out = tick(&mut c, 5);
    let [ClientCall::TransactionCompleted { stats, .. }] = out.calls.as_slice() else {
        panic!("{:?}", out.calls)
    };
    assert_eq!(stats.transaction_stats.len(), 2);
    assert_eq!(stats.transaction_stats[0].callback_ids.len(), 2);
    assert!(
        stats
            .transaction_stats
            .iter()
            .all(|t| t.surface_stats.is_empty())
    );
}

/// Fields the software path does not use are counted by AOSP's name, never dropped silently.
#[test]
fn ignored_state_is_counted_by_name() {
    let layer = local(1);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    let mut s = LayerState::new();
    s.surface = layer;
    s.what =
        what::E_SHADOW_RADIUS_CHANGED | what::E_CORNER_RADIUS_CHANGED | what::E_POSITION_CHANGED;
    c.queue_transaction(tx(vec![s.clone(), s]));
    tick(&mut c, 1);
    assert_eq!(
        c.counters().ignored.get("E_SHADOW_RADIUS_CHANGED"),
        Some(&2)
    );
    assert_eq!(
        c.counters().ignored.get("E_CORNER_RADIUS_CHANGED"),
        Some(&2)
    );
    assert_eq!(
        c.counters().ignored.get("E_POSITION_CHANGED"),
        None,
        "applied bits are not counted"
    );
}

/// Every bit of `layer_state_t::what` the header defines has a name in the table, once, as a single bit.
#[test]
fn what_table_is_complete_and_single_bit() {
    assert_eq!(what::ALL.len(), 55);
    let mut seen = 0u64;
    for &(bit, name) in what::ALL {
        assert_eq!(bit.count_ones(), 1, "{name}");
        assert_eq!(seen & bit, 0, "{name} repeated");
        seen |= bit;
    }
    // bits 0..=54 contiguous: the last defined bit is 0x40_0000_0000_0000 = 1 << 54
    assert_eq!(seen, (1u64 << 55) - 1);
}

#[test]
fn unknown_layer_and_null_handle_are_refused() {
    let mut c = Compositor::new(CompositorConfig::default());
    assert_eq!(
        c.create_layer(spec(StrongBinder::NULL, 1, None)),
        Err(ModelError::NullHandle)
    );
    let l = local(1);
    c.create_layer(spec(l, 1, None)).unwrap();
    assert_eq!(
        c.create_layer(spec(l, 2, None)),
        Err(ModelError::DuplicateLayer(key(&l)))
    );
    // a buffer for a layer that does not exist is released, not lost
    let ghost = local(9);
    let listener = local(2);
    c.queue_transaction(tx(vec![buffer_state(
        &ghost, &listener, 601, 1, 8, 8, false, 1,
    )]));
    let out = tick(&mut c, 1);
    assert_eq!(c.counters().unknown_layer, 1);
    assert_eq!(
        releases(&out.calls),
        [ReleaseCallbackId {
            buffer_id: 601,
            frame_number: 1
        }]
    );
}

fn pos_state(layer: &StrongBinder, x: f32, y: f32) -> LayerState {
    let mut s = LayerState::new();
    s.surface = *layer;
    s.what = what::E_POSITION_CHANGED;
    s.x = x;
    s.y = y;
    s
}

fn z_state(layer: &StrongBinder, z: i32) -> LayerState {
    let mut s = LayerState::new();
    s.surface = *layer;
    s.what = what::E_LAYER_CHANGED;
    s.z = z;
    s
}

fn show(c: &mut Compositor, layer: &StrongBinder, id: u64, w: i32, h: i32) {
    let listener = local(99);
    c.queue_transaction(tx(vec![buffer_state(
        layer, &listener, id, 1, w, h, false, id as i64,
    )]));
}

/// Z-order and geometry: a root window with a SurfaceView child below it (z < 0) and a popup above (z >= 0), positions accumulate, a crop clips children, alpha multiplies.
#[test]
fn scene_orders_children_around_their_parent_and_places_them() {
    let (root, below, above) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(below, 2, Some(key(&root)))).unwrap();
    c.create_layer(spec(above, 3, Some(key(&root)))).unwrap();
    let mut crop = LayerState::new();
    crop.surface = root;
    crop.what = what::E_CROP_CHANGED;
    crop.crop = FloatRect {
        left: 0.0,
        top: 0.0,
        right: 100.0,
        bottom: 80.0,
    };
    let mut alpha = LayerState::new();
    alpha.surface = root;
    alpha.what = what::E_ALPHA_CHANGED;
    alpha.color = [0.0, 0.0, 0.0, 0.5];
    c.queue_transaction(tx(vec![
        pos_state(&root, 10.0, 20.0),
        pos_state(&below, 5.0, 5.0),
        pos_state(&above, 50.0, 0.0),
        z_state(&below, -1),
        z_state(&above, 1),
        crop,
        alpha,
    ]));
    show(&mut c, &root, 11, 100, 80);
    show(&mut c, &below, 12, 40, 40);
    show(&mut c, &above, 13, 90, 90);
    let scene = tick(&mut c, 1).scene.unwrap();
    let ids: Vec<i32> = scene.quads.iter().map(|q| q.layer_id).collect();
    assert_eq!(ids, [2, 1, 3], "child below, parent, child above");
    let by = |id: i32| scene.quads.iter().find(|q| q.layer_id == id).unwrap();
    // root at (10,20); its 100x80 buffer
    assert_eq!(
        by(1).dst,
        FloatRect {
            left: 10.0,
            top: 20.0,
            right: 110.0,
            bottom: 100.0
        }
    );
    // child positions are relative to the parent's origin
    assert_eq!(
        by(2).dst,
        FloatRect {
            left: 15.0,
            top: 25.0,
            right: 55.0,
            bottom: 65.0
        }
    );
    assert_eq!(
        by(3).dst,
        FloatRect {
            left: 60.0,
            top: 20.0,
            right: 150.0,
            bottom: 110.0
        }
    );
    // the root's crop (layer space 0..100 x 0..80) is its clip in screen space and clips the children too
    let clip = FloatRect {
        left: 10.0,
        top: 20.0,
        right: 110.0,
        bottom: 100.0,
    };
    assert_eq!(by(3).clip, Some(clip));
    assert_eq!(by(1).clip, Some(clip));
    // alpha 0.5 on the root applies to everything below it
    assert!(
        scene
            .quads
            .iter()
            .all(|q| (q.alpha - 0.5).abs() < f32::EPSILON)
    );
}

/// A hidden layer takes its subtree out of the scene; destroying a parent does the same for what is left of the children.
#[test]
fn hidden_and_destroyed_layers_leave_the_scene() {
    let (root, child) = (local(1), local(2));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(child, 2, Some(key(&root)))).unwrap();
    show(&mut c, &root, 11, 10, 10);
    show(&mut c, &child, 12, 10, 10);
    assert_eq!(tick(&mut c, 1).scene.unwrap().quads.len(), 2);
    c.queue_transaction(tx(vec![flags_state(
        &root,
        layer_flags::HIDDEN,
        layer_flags::HIDDEN,
    )]));
    assert_eq!(tick(&mut c, 2).scene.unwrap().quads.len(), 0);
    c.queue_transaction(tx(vec![flags_state(&root, 0, layer_flags::HIDDEN)]));
    assert_eq!(tick(&mut c, 3).scene.unwrap().quads.len(), 2);
    c.handle_destroyed(key(&root));
    let out = tick(&mut c, 4);
    assert_eq!(
        releases(&out.calls).len(),
        1,
        "the root's shown buffer is released to its listener (no channel registered)"
    );
    assert!(
        out.scene.unwrap().quads.is_empty(),
        "the orphaned child is not drawn"
    );
    assert_eq!(
        c.layer_count(),
        1,
        "the child's handle lives: it stays, offscreen"
    );
}

/// SurfaceFlinger keeps a queued transaction's layers alive (`layer_state_t` holds `sp<IBinder> surface`): a handle dropped while a transaction on its layer waits dies only after that
/// transaction is applied, so the transaction never meets an unknown layer. The death takes effect at the next tick (LayerLifecycleManager: applyTransactions, then onHandlesDestroyed).
#[test]
fn a_queued_transaction_keeps_its_layer_until_it_is_applied() {
    let layer = local(1);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 1, None)).unwrap();
    show(&mut c, &layer, 11, 10, 10);
    tick(&mut c, 1);
    c.queue_transaction(tx(vec![flags_state(
        &layer,
        layer_flags::HIDDEN,
        layer_flags::HIDDEN,
    )]));
    c.handle_destroyed(key(&layer));
    let applied = tick(&mut c, 2);
    assert_eq!(c.counters().unknown_layer, 0);
    assert_eq!(
        c.layer_count(),
        1,
        "the transaction held the handle this tick"
    );
    assert!(
        releases(&applied.calls).is_empty(),
        "nothing released yet: {applied:?}"
    );
    assert_eq!(c.counters().handle_deaths_deferred, 1);
    let gone = tick(&mut c, 3);
    assert_eq!(c.layer_count(), 0);
    assert_eq!(
        releases(&gone.calls).len(),
        1,
        "the shown buffer goes with it"
    );
}

/// The gate's break (`hold_handles` false): the death goes before the tick's transactions, so the same sequence meets an unknown layer.
#[test]
fn without_the_hold_a_queued_transaction_meets_an_unknown_layer() {
    let layer = local(1);
    let mut c = Compositor::new(CompositorConfig {
        hold_handles: false,
        ..Default::default()
    });
    c.create_layer(spec(layer, 1, None)).unwrap();
    c.queue_transaction(tx(vec![flags_state(
        &layer,
        layer_flags::HIDDEN,
        layer_flags::HIDDEN,
    )]));
    c.handle_destroyed(key(&layer));
    tick(&mut c, 1);
    assert_eq!(c.counters().unknown_layer, 1);
    assert_eq!(c.layer_count(), 0);
}

/// RequestedLayerState::canBeDestroyed (`!handleAlive && parentId == UNASSIGNED`): a child whose handle died stays, drawn, while its parent lives; the parent's end takes it along. A child whose
/// handle lives survives its parent's end, offscreen.
#[test]
fn a_parent_keeps_a_child_whose_handle_died() {
    let (root, dead, live) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(dead, 2, Some(key(&root)))).unwrap();
    c.create_layer(spec(live, 3, Some(key(&root)))).unwrap();
    show(&mut c, &root, 11, 10, 10);
    show(&mut c, &dead, 12, 10, 10);
    show(&mut c, &live, 13, 10, 10);
    assert_eq!(tick(&mut c, 1).scene.unwrap().quads.len(), 3);
    c.handle_destroyed(key(&dead));
    let kept = tick(&mut c, 2);
    assert_eq!(c.layer_count(), 3, "the parent keeps the dead-handle child");
    assert!(releases(&kept.calls).is_empty());
    assert_eq!(c.counters().layers_kept_by_parent, 1);
    c.handle_destroyed(key(&root));
    let out = tick(&mut c, 3);
    assert_eq!(
        c.layer_count(),
        1,
        "root and its dead-handle child go, the live child stays"
    );
    assert_eq!(releases(&out.calls).len(), 2, "both shown buffers released");
    assert!(
        out.scene.unwrap().quads.is_empty(),
        "the live child is offscreen"
    );
    c.handle_destroyed(key(&live));
    tick(&mut c, 4);
    assert_eq!(
        c.layer_count(),
        0,
        "an offscreen layer goes with its handle"
    );
}

/// A layer created hidden (`createSurface` eHidden, RequestedLayerState's constructor: a SurfaceView's layer) stays out of the scene with a buffer until a transaction shows it.
#[test]
fn layer_created_hidden_stays_out_until_shown() {
    let layer = local(1);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(LayerSpec {
        flags: layer_flags::HIDDEN,
        ..spec(layer, 1, None)
    })
    .unwrap();
    show(&mut c, &layer, 11, 10, 10);
    assert_eq!(tick(&mut c, 1).scene.unwrap().quads.len(), 0);
    c.queue_transaction(tx(vec![flags_state(&layer, 0, layer_flags::HIDDEN)]));
    assert_eq!(tick(&mut c, 2).scene.unwrap().quads.len(), 1);
}

/// A relative layer sorts among the children of the layer it is relative to, whatever its parent.
#[test]
fn relative_layer_orders_against_its_anchor() {
    let (root, a, b) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(a, 2, Some(key(&root)))).unwrap();
    c.create_layer(spec(b, 3, Some(key(&root)))).unwrap();
    let mut rel = LayerState::new();
    rel.surface = b;
    rel.what = what::E_RELATIVE_LAYER_CHANGED;
    rel.z = -5;
    rel.relative_layer = Some(atl_libgui_parcel::state::SurfaceControlParcel {
        client: local(50),
        handle: a,
        layer_id: 2,
        name: "a".into(),
        transform_hint: 0,
        width: 0,
        height: 0,
        format: 0,
    });
    c.queue_transaction(tx(vec![z_state(&a, 1), rel]));
    for (l, id) in [(&root, 11), (&a, 12), (&b, 13)] {
        show(&mut c, l, id, 4, 4);
    }
    // b is drawn below a (z -5 under its anchor), and a is above root (z 1)
    assert_eq!(drawn(&tick(&mut c, 1)), [1, 3, 2]);
}

fn control(handle: &StrongBinder) -> atl_libgui_parcel::state::SurfaceControlParcel {
    atl_libgui_parcel::state::SurfaceControlParcel {
        client: local(50),
        handle: *handle,
        layer_id: 0,
        name: String::new(),
        transform_hint: 0,
        width: 0,
        height: 0,
        format: 0,
    }
}

/// `Transaction.reparent(layer, parent)`; `None` = reparent to null.
fn reparent_state(layer: &StrongBinder, parent: Option<&StrongBinder>) -> LayerState {
    let mut s = LayerState::new();
    s.surface = *layer;
    s.what = what::E_REPARENT;
    s.parent = parent.map(control);
    s
}

fn drawn(out: &Tick) -> Vec<i32> {
    quad_ids(out.scene.as_ref().expect("a scene"))
}

fn quad_ids(scene: &Scene) -> Vec<i32> {
    scene.quads.iter().map(|q| q.layer_id).collect()
}

/// Each scene of a tick: its stack and the layers it draws, bottom first.
fn stacks(out: &FrameOutput) -> Vec<(u32, Vec<i32>)> {
    out.scenes
        .iter()
        .map(|s| (s.layer_stack, quad_ids(s)))
        .collect()
}

/// Stack 1 with root 1 and its child 2, stack 2 with root 3 and its child 4, every layer with a buffer (11..=14) queued.
fn two_stacks(config: CompositorConfig) -> (Compositor, [StrongBinder; 4]) {
    let layers = [local(1), local(2), local(3), local(4)];
    let mut c = Compositor::new(config);
    for (i, stack) in [(0, 1), (2, 2)] {
        let (root, child) = (layers[i], layers[i + 1]);
        c.create_layer(LayerSpec {
            layer_stack: stack,
            ..spec(root, i as i32 + 1, None)
        })
        .unwrap();
        // a child's own stack is not read: 0 here
        c.create_layer(spec(child, i as i32 + 2, Some(key(&root))))
            .unwrap();
    }
    for (l, id) in layers.iter().zip(11..) {
        show(&mut c, l, id, 4, 4);
    }
    (c, layers)
}

/// A buffer for `layer` in a transaction of apply token `token`: queues of different tokens are independent.
fn show_on(c: &mut Compositor, token: u64, layer: &StrongBinder, id: u64, frame: u64) {
    let mut t = tx(vec![buffer_state(
        layer,
        &local(99),
        id,
        frame,
        4,
        4,
        false,
        id as i64,
    )]);
    t.apply_token = local(token);
    c.queue_transaction(t);
}

/// Two roots in two stacks: one scene each, a child in its root's. Only the stack that changed gives the next scene. A colour layer goes to its anchor's stack.
#[test]
fn each_stack_has_its_own_scene() {
    let (mut c, layers) = two_stacks(CompositorConfig::default());
    let none = BTreeSet::new();
    assert_eq!(
        stacks(&c.on_frame(1, &none)),
        [(1, vec![1, 2]), (2, vec![3, 4])]
    );
    show(&mut c, &layers[3], 15, 4, 4);
    assert_eq!(stacks(&c.on_frame(2, &none)), [(2, vec![3, 4])]);
    assert!(!c.wants_frame());
    // the dim layer is made before its window is known, in stack 0: it leaves that one for its window's
    c.create_layer(spec(local(5), 5, None)).unwrap();
    assert!(c.set_color_layer(
        5,
        ColorLayer {
            relative_to: 3,
            z: -1,
            color: [0.0; 3],
            alpha: 0.5,
            size: (4.0, 4.0),
        }
    ));
    assert_eq!(
        stacks(&c.on_frame(3, &none)),
        [(0, vec![]), (2, vec![5, 3, 4])]
    );
}

/// The break `break-one-stack`: every root is in the oldest root's stack, so stack 2 shows nothing.
#[test]
fn without_layer_stacks_one_scene_shows_every_root() {
    let (mut c, _) = two_stacks(CompositorConfig {
        layer_stacks: false,
        ..Default::default()
    });
    assert_eq!(
        stacks(&c.on_frame(1, &BTreeSet::new())),
        [(1, vec![1, 2, 3, 4])]
    );
}

/// Stack 1's scene is untaken (its presenter holds none of its buffers): while it holds, its transactions and its handles' deaths wait, so no buffer of that scene is released, and it gives no scene. Stack 2 latches on.
#[test]
fn a_holding_stack_keeps_its_layers_and_the_other_latches() {
    let (mut c, layers) = two_stacks(CompositorConfig::default());
    let (none, one) = (BTreeSet::new(), BTreeSet::from([1]));
    c.on_frame(1, &none);
    show_on(&mut c, 70, &layers[0], 21, 2);
    show_on(&mut c, 71, &layers[2], 23, 2);
    c.handle_destroyed(key(&layers[0]));
    let held = c.on_frame(2, &one);
    assert_eq!(stacks(&held), [(2, vec![3, 4])]);
    let ids = |calls: &[ClientCall]| -> Vec<u64> {
        releases(calls).iter().map(|r| r.buffer_id).collect()
    };
    assert_eq!(ids(&held.calls), [13], "only stack 2's replaced buffer");
    assert_eq!(c.layer_count(), 4);
    assert!(c.holds_buffer(11));
    show_on(&mut c, 71, &layers[2], 24, 3);
    assert_eq!(stacks(&c.on_frame(3, &one)), [(2, vec![3, 4])]);
    assert_eq!(c.pending_transactions(), 1);
    assert!(c.wants_frame());
    // taken: the transaction, then at the next tick the death it held
    assert_eq!(ids(&c.on_frame(4, &none).calls), [11]);
    assert_eq!(ids(&c.on_frame(5, &none).calls), [21]);
    assert_eq!(
        c.layer_count(),
        3,
        "the root went; its child stays, offscreen"
    );
}

/// A dead handle no transaction names waits for its stack's scene to be taken, and a change made outside a tick stays owed.
#[test]
fn a_holding_stack_defers_a_handle_death_and_its_scene() {
    let (mut c, layers) = two_stacks(CompositorConfig::default());
    let (none, one) = (BTreeSet::new(), BTreeSet::from([1]));
    c.on_frame(1, &none);
    c.handle_destroyed(key(&layers[0]));
    assert!(c.set_position(2, 1.0, 1.0));
    let held = c.on_frame(2, &one);
    assert!(held.scenes.is_empty() && held.calls.is_empty());
    assert_eq!(c.layer_count(), 4);
    let taken = c.on_frame(3, &none);
    assert_eq!(stacks(&taken), [(1, vec![])]);
    assert_eq!(releases(&taken.calls).len(), 1);
}

/// A child moved to a root of another stack leaves one scene and enters the other: both are new. While either holds, the move waits.
#[test]
fn a_reparent_across_stacks_changes_both_scenes() {
    let (mut c, layers) = two_stacks(CompositorConfig::default());
    let none = BTreeSet::new();
    c.on_frame(1, &none);
    c.queue_transaction(tx(vec![reparent_state(&layers[1], Some(&layers[2]))]));
    for holding in [1, 2] {
        let held = c.on_frame(2, &BTreeSet::from([holding]));
        assert!(held.scenes.is_empty(), "stack {holding} holds the move");
    }
    // equal z: creation order, so 2 comes before 4
    assert_eq!(
        stacks(&c.on_frame(3, &none)),
        [(1, vec![1]), (2, vec![3, 2, 4])]
    );
}

/// RequestedLayerState::isRoot (`canBeRoot && no parent`; every eReparent clears canBeRoot) and LayerHierarchyBuilder::attachToParent: reparented to null, a layer goes under the offscreen root with its
/// subtree: alive, not drawn. Reparented under a drawn layer it is drawn again, children with it. Expected ids: the root (1) with its child (2) and grandchild (3), ordered by creation (z 0).
#[test]
fn reparent_to_null_takes_a_layer_and_its_children_offscreen_until_reattached() {
    let (root, child, grand) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(child, 2, Some(key(&root)))).unwrap();
    c.create_layer(spec(grand, 3, Some(key(&child)))).unwrap();
    for (l, id) in [(&root, 11), (&child, 12), (&grand, 13)] {
        show(&mut c, l, id, 4, 4);
    }
    assert_eq!(drawn(&tick(&mut c, 1)), [1, 2, 3]);
    c.queue_transaction(tx(vec![reparent_state(&child, None)]));
    let off = tick(&mut c, 2);
    assert_eq!(drawn(&off), [1], "child and grandchild are offscreen");
    assert_eq!(
        c.layer_count(),
        3,
        "offscreen layers stay while their handles live"
    );
    assert!(
        releases(&off.calls).is_empty(),
        "an offscreen layer keeps its buffer"
    );
    assert_eq!(c.counters().layers_offscreen, 1);
    c.queue_transaction(tx(vec![reparent_state(&child, Some(&root))]));
    assert_eq!(
        drawn(&tick(&mut c, 3)),
        [1, 2, 3],
        "re-attached under a drawn parent"
    );
}

/// A reparent to a handle that names no live layer resolves to no parent (LayerLifecycleManager::linkLayer -> UNASSIGNED): offscreen, not a root.
#[test]
fn reparent_to_a_gone_layer_is_offscreen() {
    let (root, layer, gone) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(layer, 2, Some(key(&root)))).unwrap();
    show(&mut c, &root, 11, 4, 4);
    show(&mut c, &layer, 12, 4, 4);
    c.queue_transaction(tx(vec![reparent_state(&layer, Some(&gone))]));
    assert_eq!(drawn(&tick(&mut c, 1)), [1]);
    assert_eq!(c.counters().layers_offscreen, 1);
}

/// canBeDestroyed is unchanged by going offscreen: an offscreen layer whose handle dies goes at the next tick, its dead-handle child with it; its live-handle child stays, offscreen.
#[test]
fn an_offscreen_layer_goes_with_its_handle() {
    let (root, off, dead, live) = (local(1), local(2), local(3), local(4));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(off, 2, Some(key(&root)))).unwrap();
    c.create_layer(spec(dead, 3, Some(key(&off)))).unwrap();
    c.create_layer(spec(live, 4, Some(key(&off)))).unwrap();
    c.queue_transaction(tx(vec![reparent_state(&off, None)]));
    tick(&mut c, 1);
    c.handle_destroyed(key(&dead));
    tick(&mut c, 2);
    assert_eq!(
        c.layer_count(),
        4,
        "a parented layer waits for its parent, offscreen or not"
    );
    c.handle_destroyed(key(&off));
    tick(&mut c, 3);
    assert_eq!(
        c.layer_count(),
        2,
        "the offscreen layer and its dead-handle child go"
    );
    // the live child is offscreen now: reattaching it shows it
    show(&mut c, &live, 14, 4, 4);
    c.queue_transaction(tx(vec![reparent_state(&live, Some(&root))]));
    assert_eq!(drawn(&tick(&mut c, 4)), [4]);
}

/// A layer relative to a destroyed layer stays relative but unreachable (RequestedLayerState::hasValidRelativeParent with relativeParentId UNASSIGNED): not drawn, though its parent is.
/// An offscreen layer relative to a drawn one is reached through it and drawn. Order before: root (1) with `off` relative z 1 under it (4), then the second root `anchor` (2) with `rel` z 1 (3).
#[test]
fn relative_parent_decides_reachability() {
    let (root, anchor, rel, off) = (local(1), local(2), local(3), local(4));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(root, 1, None)).unwrap();
    c.create_layer(spec(anchor, 2, None)).unwrap();
    c.create_layer(spec(rel, 3, Some(key(&root)))).unwrap();
    c.create_layer(spec(off, 4, Some(key(&root)))).unwrap();
    let mut to_anchor = LayerState::new();
    to_anchor.surface = rel;
    to_anchor.what = what::E_RELATIVE_LAYER_CHANGED;
    to_anchor.z = 1;
    to_anchor.relative_layer = Some(control(&anchor));
    let mut off_to_root = to_anchor.clone();
    off_to_root.surface = off;
    off_to_root.relative_layer = Some(control(&root));
    // the reparent to null goes first: it clears relative z
    c.queue_transaction(tx(vec![to_anchor, reparent_state(&off, None), off_to_root]));
    for (l, id) in [(&root, 11), (&anchor, 12), (&rel, 13), (&off, 14)] {
        show(&mut c, l, id, 4, 4);
    }
    assert_eq!(drawn(&tick(&mut c, 1)), [1, 4, 2, 3]);
    c.handle_destroyed(key(&anchor));
    assert_eq!(
        drawn(&tick(&mut c, 2)),
        [1, 4],
        "rel's relative parent went: unreachable"
    );
}

/// Destination frame, buffer crop and ROT_90: the layer's rect is the destination frame, else the buffer crop's size, with width and height swapped under a 90 degree transform.
#[test]
fn quad_geometry_from_crop_destination_and_transform() {
    let (l1, l2, l3) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    for (l, id) in [(&l1, 1), (&l2, 2), (&l3, 3)] {
        c.create_layer(spec(*l, id, None)).unwrap();
    }
    let mut dest = LayerState::new();
    dest.surface = l1;
    dest.what = what::E_DESTINATION_FRAME_CHANGED;
    dest.destination_frame = Rect {
        left: 0,
        top: 0,
        right: 200,
        bottom: 100,
    };
    let mut rot = LayerState::new();
    rot.surface = l3;
    rot.what = what::E_BUFFER_TRANSFORM_CHANGED;
    rot.buffer_transform = 4;
    c.queue_transaction(tx(vec![dest, rot]));
    show(&mut c, &l1, 21, 64, 64);
    show(&mut c, &l2, 22, 64, 32);
    show(&mut c, &l3, 23, 64, 32);
    let scene = tick(&mut c, 1).scene.unwrap();
    let by = |id: i32| scene.quads.iter().find(|q| q.layer_id == id).unwrap();
    assert_eq!(
        by(1).dst,
        FloatRect {
            left: 0.0,
            top: 0.0,
            right: 200.0,
            bottom: 100.0
        }
    );
    assert_eq!(
        by(1).buffer().unwrap().src,
        FloatRect {
            left: 0.0,
            top: 0.0,
            right: 64.0,
            bottom: 64.0
        },
        "buffer crop equals the buffer here"
    );
    assert_eq!(
        by(2).dst,
        FloatRect {
            left: 0.0,
            top: 0.0,
            right: 64.0,
            bottom: 32.0
        }
    );
    assert_eq!(
        by(3).dst,
        FloatRect {
            left: 0.0,
            top: 0.0,
            right: 32.0,
            bottom: 64.0
        },
        "rot90 swaps"
    );
    assert_eq!(by(3).buffer().unwrap().buffer_transform, 4);
}

/// SurfaceView's background (SurfaceView.java updateSurface + updateRelativeZ): an effect layer, child of a cropped container, ordered relative to the window at Integer.MIN_VALUE, coloured by setColor.
/// The scene shows it as a colour quad over the container's crop, below the window; with no crop anywhere it is skipped and counted; created without the effect flag it never fills.
#[test]
fn colour_layer_fills_its_parent_crop_below_the_window() {
    let (window, container, background, plain, bare) =
        (local(1), local(2), local(3), local(4), local(5));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(window, 1, None)).unwrap();
    c.create_layer(spec(container, 2, Some(key(&window))))
        .unwrap();
    c.create_layer(LayerSpec {
        fills_color: true,
        ..spec(background, 3, Some(key(&container)))
    })
    .unwrap();
    // a buffer-state layer under the same crop, coloured: never fills (createLayer gave it eNoColorFill), until setColor makes every component >= 0
    c.create_layer(spec(plain, 4, Some(key(&container))))
        .unwrap();
    c.create_layer(LayerSpec {
        fills_color: true,
        ..spec(bare, 5, None)
    })
    .unwrap();
    let mut crop = LayerState::new();
    crop.surface = container;
    crop.what = what::E_POSITION_CHANGED | what::E_CROP_CHANGED;
    (crop.x, crop.y) = (10.0, 20.0);
    crop.crop = FloatRect {
        left: 0.0,
        top: 0.0,
        right: 30.0,
        bottom: 40.0,
    };
    let mut colour = LayerState::new();
    colour.surface = background;
    colour.what = what::E_COLOR_CHANGED | what::E_RELATIVE_LAYER_CHANGED;
    colour.color = [0.25, 0.5, 0.75, 0.0];
    colour.z = i32::MIN;
    colour.relative_layer = Some(atl_libgui_parcel::state::SurfaceControlParcel {
        client: local(50),
        handle: window,
        layer_id: 1,
        name: "window".into(),
        transform_hint: 0,
        width: 0,
        height: 0,
        format: 0,
    });
    c.queue_transaction(tx(vec![crop, colour]));
    show(&mut c, &window, 11, 64, 64);
    let scene = tick(&mut c, 1).scene.unwrap();
    let names: Vec<i32> = scene.quads.iter().map(|q| q.layer_id).collect();
    assert_eq!(
        names,
        [3, 1],
        "background below the window; layer 4 has no fill, layer 5 no bounds"
    );
    let bounds = FloatRect {
        left: 10.0,
        top: 20.0,
        right: 40.0,
        bottom: 60.0,
    };
    assert_eq!(scene.quads[0].content, Content::Color([0.25, 0.5, 0.75]));
    assert_eq!(
        (scene.quads[0].dst, scene.quads[0].clip),
        (bounds, Some(bounds))
    );
    assert_eq!(
        scene.quads[0].alpha, 1.0,
        "eColorChanged leaves the alpha alone"
    );
    assert_eq!(c.counters().unbounded_skipped, 1);
    let mut lit = LayerState::new();
    lit.surface = plain;
    lit.what = what::E_COLOR_CHANGED;
    lit.color = [1.0, 0.0, 0.0, 0.0];
    c.queue_transaction(tx(vec![lit]));
    let scene = tick(&mut c, 2).scene.unwrap();
    assert!(
        scene
            .quads
            .iter()
            .any(|q| q.layer_id == 4 && q.content == Content::Color([1.0, 0.0, 0.0])),
        "setColor with components >= 0 makes a bufferless layer fill (RequestedLayerState::fillsColor)"
    );
}

/// The WebView provider's carrier (webview plan S2.2 amended): a SurfaceView surface layer (setWindowCrop(w, h) = its own crop) under a cropped container, given a sideband stream through BLASTBufferQueue.
/// The quad shows the stream's ints over the layer's own crop mapped (unclipped), scissored by the container; a buffer queued on it changes nothing (SurfaceFlinger: Composition::SIDEBAND wins);
/// a null stream (cleared) brings the buffer back.
#[test]
fn sideband_layer_shows_its_stream_over_its_own_crop() {
    let (window, container, carrier) = (local(1), local(2), local(3));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(window, 1, None)).unwrap();
    c.create_layer(spec(container, 2, Some(key(&window))))
        .unwrap();
    c.create_layer(spec(carrier, 3, Some(key(&container))))
        .unwrap();
    let rect = |l, t, r, b| FloatRect {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    let mut parent = LayerState::new();
    parent.surface = container;
    parent.what = what::E_POSITION_CHANGED | what::E_CROP_CHANGED;
    (parent.x, parent.y) = (10.0, 20.0);
    // the container shows only the top 20 rows of the carrier's 40 (a scrolled-off part)
    parent.crop = rect(0.0, 0.0, 30.0, 20.0);
    let mut own = LayerState::new();
    own.surface = carrier;
    own.what = what::E_CROP_CHANGED | what::E_SIDEBAND_STREAM_CHANGED;
    own.crop = rect(0.0, 0.0, 30.0, 40.0);
    own.sideband_stream = Some(atl_libgui_parcel::state::NativeHandle {
        fds: Vec::new(),
        ints: vec![7, 42],
    });
    c.queue_transaction(tx(vec![parent, own]));
    show(&mut c, &window, 11, 64, 64);
    let scene = tick(&mut c, 1).scene.unwrap();
    let q = scene
        .quads
        .iter()
        .find(|q| q.layer_id == 3)
        .expect("the carrier has a quad");
    assert_eq!(q.content, Content::Sideband(vec![7, 42]));
    // own crop (0,0,30,40) at the container's (10,20); scissor = the container's crop there
    assert_eq!(q.dst, rect(10.0, 20.0, 40.0, 60.0));
    assert_eq!(q.clip, Some(rect(10.0, 20.0, 40.0, 40.0)));
    show(&mut c, &carrier, 12, 30, 40);
    let scene = tick(&mut c, 2).scene.unwrap();
    let q = scene.quads.iter().find(|q| q.layer_id == 3).unwrap();
    assert_eq!(
        q.content,
        Content::Sideband(vec![7, 42]),
        "a buffer does not replace the stream"
    );
    let mut cleared = LayerState::new();
    cleared.surface = carrier;
    cleared.what = what::E_SIDEBAND_STREAM_CHANGED;
    c.queue_transaction(tx(vec![cleared]));
    let scene = tick(&mut c, 3).scene.unwrap();
    let q = scene.quads.iter().find(|q| q.layer_id == 3).unwrap();
    assert!(
        q.buffer().is_some(),
        "a cleared stream shows the buffer again"
    );
}

#[test]
fn wants_frame_tracks_pending_work() {
    let layer = local(1);
    let mut c = Compositor::new(CompositorConfig::default());
    assert!(!c.wants_frame());
    c.create_layer(spec(layer, 1, None)).unwrap();
    assert!(c.wants_frame());
    tick(&mut c, 1);
    assert!(!c.wants_frame());
    c.queue_transaction(tx(vec![]));
    assert!(c.wants_frame());
}

#[test]
fn shutdown_releases_what_is_held() {
    let (layer, listener) = (local(1), local(2));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 1, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 701, 1, 8, 8, false, 1,
    )]));
    tick(&mut c, 1);
    let calls = c.shutdown();
    assert_eq!(
        releases(&calls),
        [ReleaseCallbackId {
            buffer_id: 701,
            frame_number: 1
        }]
    );
    assert_eq!(c.layer_count(), 0);
}

/// The descriptors the core names, step by step: queued in a transaction, shown by a layer, kept by the client cache after the layer lets go, gone with the cache entry. Buffer id N carries fd 40 + N (`gbuf`).
#[test]
fn referenced_fds_follow_queue_layer_and_cache() {
    use atl_libgui_parcel::transaction::UncacheBuffer;
    let (layer, listener) = (local(1), local(2));
    let mut c = Compositor::new(CompositorConfig::default());
    assert!(c.referenced_fds().is_empty());
    c.create_layer(spec(layer, 1, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    // queued, not applied: the transactions name both
    assert_eq!(c.referenced_fds(), BTreeSet::from([90, 241]));
    tick(&mut c, 10);
    assert_eq!(c.referenced_fds(), BTreeSet::from([90, 241]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    assert_eq!(c.referenced_fds(), BTreeSet::from([90, 241, 242]));
    // 201 is replaced and released, but the client's cache still holds it until it is uncached
    tick(&mut c, 20);
    assert_eq!(c.referenced_fds(), BTreeSet::from([90, 241, 242]));
    let mut uncache = TransactionState::new();
    uncache.uncache_buffers.push(UncacheBuffer {
        token: listener,
        id: 201,
    });
    c.queue_transaction(uncache);
    tick(&mut c, 30);
    assert_eq!(c.referenced_fds(), BTreeSet::from([90, 242]));
    // the layer goes: its channel and shown buffer with it, the cache entry of 202 stays
    c.handle_destroyed(key(&layer));
    tick(&mut c, 25);
    assert_eq!(c.referenced_fds(), BTreeSet::from([242]));
    let mut uncache = TransactionState::new();
    uncache.uncache_buffers.push(UncacheBuffer {
        token: listener,
        id: 202,
    });
    c.queue_transaction(uncache);
    tick(&mut c, 40);
    assert!(c.referenced_fds().is_empty());
}

/// A second window of the app (a toast) is placed by the window manager, not by the app: set_position moves its root layer, the next scene shows it there; an unknown id is refused.
#[test]
fn window_manager_places_a_root_layer() {
    let (window, toast) = (local(1), local(2));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(window, 1, None)).unwrap();
    c.create_layer(spec(toast, 2, None)).unwrap();
    show(&mut c, &window, 11, 960, 600);
    show(&mut c, &toast, 12, 200, 48);
    tick(&mut c, 1);
    assert!(c.set_position(2, 380.0, 488.0));
    assert!(!c.set_position(99, 0.0, 0.0));
    assert!(c.wants_frame());
    let scene = tick(&mut c, 2).scene.unwrap();
    let toast_quad = scene.quads.iter().find(|q| q.layer_id == 2).unwrap();
    assert_eq!(
        toast_quad.dst,
        FloatRect {
            left: 380.0,
            top: 488.0,
            right: 580.0,
            bottom: 536.0
        }
    );
}

/// The fence the probe below reports unsignalled while [`FENCE_OPEN`] is false.
const UNSIGNALLED_FENCE_FD: i32 = 77;
static FENCE_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn probe(fd: i32) -> bool {
    fd != UNSIGNALLED_FENCE_FD || FENCE_OPEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// A buffer whose acquire fence has not signalled is not latched (SurfaceFlinger `transactionReadyBufferCheck`): the transaction waits, the layer keeps showing its buffer and nothing is released, and the clock keeps asking for ticks.
/// Once the fence signals, the next tick latches it and releases the previous buffer.
#[test]
fn unsignalled_acquire_fence_waits_and_keeps_the_shown_buffer() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default()).with_fence_probe(probe);
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 401, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    let mut fenced = buffer_state(&layer, &listener, 402, 2, 8, 8, false, 2);
    if let Some(bd) = fenced.buffer_data.as_mut() {
        bd.acquire_fence = Some(Fence(Some(FdObject {
            fd: UNSIGNALLED_FENCE_FD,
            flags: 0,
            cookie: 0,
        })));
    }
    c.queue_transaction(tx(vec![fenced]));
    for now in [20, 30] {
        let out = tick(&mut c, now);
        assert!(out.scene.is_none(), "the shown buffer stays: no new scene");
        assert!(releases(&out.calls).is_empty());
        assert_eq!(c.pending_transactions(), 1);
        assert!(c.wants_frame(), "the next tick checks again");
    }
    assert_eq!(c.counters().fence_waits, 2);
    FENCE_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = tick(&mut c, 40);
    let scene = out.scene.as_ref().expect("a scene");
    assert_eq!(scene.quads[0].buffer().unwrap().frame_number, 2);
    // 401 is still drawn until the paint of the scene that shows 402: the completion waits for it
    assert!(out.calls.is_empty(), "{:?}", out.calls);
    taken(&mut c, scene);
    let paint = c.painted(&BTreeSet::new());
    // no channel on this layer: the release rides the completion of the transaction that latched 402
    assert!(releases(&paint).is_empty());
    assert_eq!(
        carried_releases(&paint),
        [ReleaseCallbackId {
            buffer_id: 401,
            frame_number: 1
        }]
    );
}

fn with_acquire_fence(mut s: LayerState, fd: i32) -> LayerState {
    if let Some(bd) = s.buffer_data.as_mut() {
        bd.acquire_fence = Some(Fence(Some(FdObject::new(fd, false))));
    }
    s
}

/// The presenter's side of BBQ's contract: `held` (buffer id -> frame) is what the presenter still draws, which ends only at its paint. No completion may name a frame while an older buffer is held: BBQ's
/// sweep would fake that release (BLASTBufferQueue.cpp:415-427), and a completion's carried release would hand a buffer back while the window draws it. `completed` counts the completion stats seen.
fn check_held(calls: &[ClientCall], held: &BTreeMap<u64, u64>, completed: &mut u64) {
    for call in calls {
        if let ClientCall::TransactionCompleted { stats, .. } = call {
            for ss in stats
                .transaction_stats
                .iter()
                .flat_map(|t| &t.surface_stats)
            {
                let frame = ss.event_stats.frame_number;
                let older: Vec<u64> = held.values().copied().filter(|f| *f < frame).collect();
                assert!(
                    older.is_empty(),
                    "completion for frame {frame} while older frames {older:?} are held"
                );
                *completed += 1;
            }
        }
    }
}

/// AOSP `Layer::releasePreviousBuffer` (Layer.cpp:852-871): a buffer the presenter never took is released when the next buffer latches, to its listener and then the layer's channel, with its
/// acquire fence as the release fence (`mDrawingState.acquireFence`). Its completion carries no release: nothing of BBQ's is still drawn.
#[test]
fn untaken_buffer_is_released_at_the_next_latch_with_its_acquire_fence() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![with_acquire_fence(
        buffer_state(&layer, &listener, 201, 1, 8, 8, false, 1),
        55,
    )]));
    tick(&mut c, 10); // no scene taken: the presenter never shows 201
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 20);
    let [
        ClientCall::ReleaseBuffer {
            release: on_listener,
            ..
        },
        ClientCall::ReleaseOnChannel { channel, release },
        ClientCall::TransactionCompleted { stats, .. },
    ] = out.calls.as_slice()
    else {
        panic!(
            "expected an onReleaseBuffer, a channel release, then a completion, got {:?}",
            out.calls
        )
    };
    assert_eq!(on_listener, release);
    assert_eq!(channel.fd, 90);
    assert_eq!(
        release.callback_id,
        ReleaseCallbackId {
            buffer_id: 201,
            frame_number: 1
        }
    );
    assert_eq!(release.release_fence.0.map(|f| f.fd), Some(55));
    assert_eq!(
        stats.transaction_stats[0].surface_stats[0].previous_release_callback_id,
        NO_RELEASE_CALLBACK
    );
    assert_eq!(c.counters().releases_held, 0);
}

/// The window exports a read fence for each buffer it stops drawing, at its paint (window.rs:101-142). A presented buffer's release goes at that paint with the fence, and so does the copy the
/// completion that replaced it carries (TransactionCallbackInvoker.cpp:137-161): one fence, both places.
#[test]
fn presented_buffer_is_released_at_the_paint_with_its_read_fence() {
    use std::os::fd::AsRawFd;
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 20);
    assert!(
        out.calls.is_empty(),
        "nothing goes before the paint: {:?}",
        out.calls
    );
    let (read_fence, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd = read_fence.as_raw_fd();
    let mut fences = HashMap::from([(201u64, OwnedFd::from(read_fence))]);
    let mut paint = c.painted(&BTreeSet::new());
    let held = attach_read_fences(&mut paint, &mut fences);
    let [
        ClientCall::ReleaseOnChannel { release, .. },
        ClientCall::TransactionCompleted { stats, .. },
    ] = paint.as_slice()
    else {
        panic!("expected channel release then completion, got {paint:?}")
    };
    assert_eq!(release.release_fence.0.map(|f| f.fd), Some(fd));
    let ss = &stats.transaction_stats[0].surface_stats[0];
    assert_eq!(
        ss.previous_release_fence
            .as_ref()
            .and_then(|f| f.0.map(|x| x.fd)),
        Some(fd)
    );
    assert!(fences.is_empty(), "the fence is taken once, for both");
    assert_eq!(held.len(), 1);
}

/// The completion rule over a scripted six-frame run: frame f shows buffer 200 + f, and each replaced buffer is released at the paint after its replacement. Expected: six completions, each after the
/// release of the frame before it; the last frame stays held (on screen).
#[test]
fn no_completion_passes_an_older_buffer_the_presenter_still_holds() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![
        flags_state(
            &layer,
            layer_flags::ENABLE_BACKPRESSURE,
            layer_flags::ENABLE_BACKPRESSURE,
        ),
        channel_state(&layer, 90),
    ]));
    tick(&mut c, 1);
    let mut held: BTreeMap<u64, u64> = BTreeMap::new();
    let mut completed = 0u64;
    for frame in 1..=6u64 {
        let id = 200 + frame;
        c.queue_transaction(tx(vec![buffer_state(
            &layer,
            &listener,
            id,
            frame,
            64,
            48,
            false,
            frame as i64,
        )]));
        let out = tick(&mut c, frame as i64 * 16);
        check_held(&out.calls, &held, &mut completed);
        if let Some(scene) = &out.scene {
            taken(&mut c, scene);
            held.insert(id, frame);
        }
        // the paint ends the reads of every buffer the scene it drew no longer shows
        let paint = c.painted(&BTreeSet::new());
        held.retain(|buffer, _| *buffer == id);
        check_held(&paint, &held, &mut completed);
    }
    assert_eq!(completed, 6);
    assert_eq!(held.keys().copied().collect::<Vec<_>>(), [206]);
}

/// A release is never held behind a completion, which takes only what it names. A buffer no scene took is released in its own tick, while an older completion on another layer waits for the paint.
#[test]
fn a_release_is_not_held_behind_a_waiting_completion() {
    let (shown, dropped) = (local(1), local(3));
    let (listener_shown, listener_dropped) = (local(2), local(4));
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(shown, 7, None)).unwrap();
    c.create_layer(spec(dropped, 8, None)).unwrap();
    c.queue_transaction(tx(vec![
        channel_state(&shown, 90),
        channel_state(&dropped, 91),
    ]));
    c.queue_transaction(tx(vec![buffer_state(
        &shown,
        &listener_shown,
        301,
        1,
        8,
        8,
        false,
        1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    // the shown layer replaces 301 (held until the paint); the other layer latches 401 and replaces it in the same tick, so no scene shows it
    c.queue_transaction(tx(vec![buffer_state(
        &shown,
        &listener_shown,
        302,
        2,
        8,
        8,
        false,
        2,
    )]));
    c.queue_transaction(tx(vec![buffer_state(
        &dropped,
        &listener_dropped,
        401,
        1,
        8,
        8,
        false,
        1,
    )]));
    c.queue_transaction(tx(vec![buffer_state(
        &dropped,
        &listener_dropped,
        402,
        2,
        8,
        8,
        false,
        2,
    )]));
    let out = tick(&mut c, 20);
    assert!(
        out.calls.iter().any(|c| matches!(
            c,
            ClientCall::ReleaseOnChannel { release, .. } if release.callback_id.buffer_id == 401
        )),
        "401 is released in its tick: {:?}",
        out.calls
    );
    assert!(
        !out.calls.iter().any(|c| matches!(
            c,
            ClientCall::TransactionCompleted { listener, .. } if listener.key() == listener_shown.key()
        )),
        "the shown layer's completion waits for its paint: {:?}",
        out.calls
    );
    let paint = c.painted(&BTreeSet::new());
    assert!(paint.iter().any(|c| matches!(
        c,
        ClientCall::ReleaseOnChannel { release, .. } if release.callback_id.buffer_id == 301
    )));
    assert!(paint.iter().any(|c| matches!(
        c,
        ClientCall::TransactionCompleted { listener, .. } if listener.key() == listener_shown.key()
    )));
}

/// A layer destroyed while the presenter draws its buffer releases that buffer at the paint: the window still shows it until then.
#[test]
fn destroyed_presented_buffer_is_released_at_the_paint() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    c.handle_destroyed(key(&layer));
    let end = tick(&mut c, 20).calls;
    assert_eq!(c.layer_count(), 0);
    assert!(releases(&end).is_empty(), "held: {end:?}");
    let paint = c.painted(&BTreeSet::new());
    assert_eq!(
        releases(&paint),
        [ReleaseCallbackId {
            buffer_id: 201,
            frame_number: 1
        }]
    );
    assert_eq!(c.counters().releases_held, 1);
}

/// A scene that no longer shows a layer's buffer does not hold it: the window does not draw it, so replacing it releases it at once.
#[test]
fn buffer_the_scene_hides_is_released_at_once() {
    let layer = local(1);
    let listener = local(2);
    let mut c = Compositor::new(CompositorConfig::default());
    c.create_layer(spec(layer, 7, None)).unwrap();
    c.queue_transaction(tx(vec![channel_state(&layer, 90)]));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 201, 1, 8, 8, false, 1,
    )]));
    let first = tick(&mut c, 10);
    taken(&mut c, first.scene.as_ref().expect("a scene"));
    c.queue_transaction(tx(vec![flags_state(
        &layer,
        layer_flags::HIDDEN,
        layer_flags::HIDDEN,
    )]));
    let hidden = tick(&mut c, 20);
    taken(&mut c, hidden.scene.as_ref().expect("a scene"));
    c.queue_transaction(tx(vec![buffer_state(
        &layer, &listener, 202, 2, 8, 8, false, 2,
    )]));
    let out = tick(&mut c, 30);
    assert!(
        out.calls.iter().any(|c| matches!(
            c,
            ClientCall::ReleaseOnChannel { release, .. } if release.callback_id.buffer_id == 201
        )),
        "201 is not drawn any more: {:?}",
        out.calls
    );
    assert_eq!(c.counters().releases_held, 0);
}
