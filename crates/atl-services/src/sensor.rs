// SPDX-License-Identifier: AGPL-3.0-or-later
//! The sensor service's logic (`sensorservice`, AOSP frameworks/native/services/sensorservice; the binder side is sensor_wire.rs): the sensor list, each client's event channel and the sources polled for them.
//! Sensors come from the platform layer ([`atl_platform_host::Sensors`]): one accelerometer per device it lists; none listed -> an empty list, which SensorManager takes as "no sensors" (getDefaultSensor null, registerListener false).
//! AOSP behaviour kept:
//! - list order = handle order, handles from 1 (0 is SENSOR_TYPE_META_DATA's sensor field in a flush event)
//! - enable: unknown handle -> BAD_VALUE; period clamped to [minDelay, maxDelay] (SensorService.cpp `enable` :2124-2131, `setEventRate` :2244-2247)
//! - one source read per sensor, at the shortest period any connection asked for, every event to every connection with the sensor enabled (SensorService::threadLoop fans one HAL stream out)
//! - events are `ASensorEvent` records sent whole on the connection's SOCK_SEQPACKET channel without blocking; a full channel caches them per connection (SensorEventConnection mEventCache: later events queue behind the cache, the oldest dropped past its cap, counted) and the cache is written back once the channel is writable, several events per packet ([`Channel`])
//! - timestamps on the boot clock, the base of SystemClock.elapsedRealtimeNanos (SensorEvent.timestamp docs)
//!
//! Data injection: only HAL_BYPASS_REPLAY_DATA_INJECTION (SensorService.h Mode 4), the one mode that needs no HAL: injected events go to every app with the sensor enabled (SensorDevice::injectSensorData queues them, poll() plays them back, SensorDevice.cpp :370, :799).
//! - set at start, as AOSP's `dumpsys sensorservice hal_bypass_replay_data_injection <package>` sets it (changeOperatingMode :2430): global, one allow-listed package matched by `contains` (isAllowListedPackage :2538)
//! - requested (atld passes `--sensor-injection` when the run's accelerometer is the key tilt: `--tilt-keys on`, or the default `auto` on a host that lists none) = on, also while the platform lists a real accelerometer (only `--tilt-keys on` sends it so: a laptop on a desk cannot be tilted): bypass mode's poll() reads only the injected queue, so the real ones are neither listed nor polled (logged + [`OVERRIDE_COUNTER`]). Scope: every app of this services instance (one per atld session), for its lifetime; host programs reading IIO are untouched. Not requested (`--tilt-keys off`, or `auto` on a host with an accelerometer): NORMAL, the real sensors as AOSP
//! - the "HAL" here lists no sensor without a device, so the mode lists one accelerometer of its own ([`INJECTED_NAME`], the only one) for injected events to land on; it is polled like a device: a poll thread per enabled sensor at the shortest asked period, none while nothing is registered, replaying the newest injected sample (level, flat on a table, before the first) with fresh stamps ([`InjectedStream`]). So an injector sends on change only, and the service's enable / setEventRate / disable drive the work
//! - ours, not AOSP (AOSP checks only the name): an event is accepted only from the process owning the focused window ([`FocusedProcess`]: the last caller of either input method focus-gain call, the report-only one AOSP drops included), checked per event; the name check alone lets any process that claims the allow-listed name (the op package is the caller's own string) steer every app's accelerometer

use std::collections::{BTreeMap, VecDeque};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use atl_platform_host::{
    Accelerometer, BitTube, BitTubeError, PlatformBitTube, Sample, SampleStream, SensorError,
    Sensors, Tier,
};

use crate::focus::FocusedProcess;
use atl_services_types::compositor_registry::{AccelerometerSource, SensorStatus};
use atl_services_wire::sensor::{EVENT_SIZE, TYPE_ACCELEROMETER, encode_event, layout};

/// The interface name counters use.
const INTERFACE: &str = "ISensorServer";

/// status_t values the wire answers with (utils/Errors.h: negated errno).
pub const OK: i32 = 0;
pub const BAD_VALUE: i32 = -(rustix::io::Errno::INVAL.raw_os_error());

/// Sensor.h / hardware/sensors-base.h: SENSOR_STRING_TYPE_ACCELEROMETER (Sensor.cpp ctor :95-98 sets it with SENSOR_FLAG_CONTINUOUS_MODE, which is 0).
const STRING_TYPE_ACCELEROMETER: &str = "android.sensor.accelerometer";
/// What the sensor record names as vendor.
const VENDOR: &str = "ATL (Linux IIO)";
/// Sensor.cpp's version of a HAL 1.x+ sensor record.
const SENSOR_VERSION: i32 = 1;

/// SensorService.h SOCKET_BUFFER_SIZE_NON_BATCHED: each channel's receive and send buffer (no FIFO here: no batching).
const SOCKET_BUFFER_SIZE: usize = 4 * 1024;
/// BitTube.cpp DEFAULT_SOCKET_BUFFER_SIZE: the unused return direction (acks of wake-up sensors only).
const RETURN_BUFFER_SIZE: usize = 4 * 1024;
/// SensorService.h MAX_SOCKET_BUFFER_SIZE_BATCHED: computeMaxCacheSizeLocked's cache size in non-batch mode is this over sizeof(sensors_event_t).
const MAX_SOCKET_BUFFER_SIZE_BATCHED: usize = 100 * 1024;
/// The per-connection cache's cap in events (984).
const MAX_CACHE_EVENTS: usize = MAX_SOCKET_BUFFER_SIZE_BATCHED / EVENT_SIZE;
/// SensorEventQueue.h MAX_RECEIVE_BUFFER_EVENT_COUNT: the client reads at most this many events per packet.
const MAX_RECEIVE_BUFFER_EVENT_COUNT: usize = 256;
/// writeToSocketFromCache: events per packet from the cache, min(receive buffer / 2, socket buffer / (2 events)) = 19.
const CACHE_WRITE_EVENTS: usize = {
    let a = MAX_RECEIVE_BUFFER_EVENT_COUNT / 2;
    let b = SOCKET_BUFFER_SIZE / (EVENT_SIZE * 2);
    if a < b { a } else { b }
};
/// How long the cache writer waits for the channel to turn writable before checking whether the channel still exists.
const CACHE_POLL: Duration = Duration::from_millis(100);

/// The count of a start whose requested injection replaced real accelerometers.
pub const OVERRIDE_COUNTER: &str = "data injection: overrides real accelerometer";

/// The accelerometer the injection mode lists.
pub const INJECTED_NAME: &str = "ATL injected accelerometer";
/// Its range: +-2 g, a phone accelerometer's smallest common range; injected values are +-1 g.
const INJECTED_MAX_RANGE: f32 = 2.0 * 9.806_65;
/// float32 resolution: the values are computed, not quantised.
const INJECTED_RESOLUTION: f32 = 1.0e-6;
/// SENSOR_DELAY_FASTEST's floor on most phones, 200 Hz: the injector's rate is its own business.
const INJECTED_MIN_PERIOD: Duration = Duration::from_millis(5);

/// Where a sensor's events come from.
#[derive(Debug, Clone, PartialEq)]
enum Source {
    /// A platform device (its id), polled.
    Platform(String),
    /// Injected by a client (HAL bypass mode), polled from [`InjectedSlot`].
    Injected,
}

/// SensorManager.GRAVITY_EARTH: the injected sensor's level reading, a device flat on a table (x = y = 0, +g up out of the screen), before anything is injected.
const LEVEL: [f32; 3] = [0.0, 0.0, 9.806_65];

/// The newest sample an injecting client wrote ([`SensorHub::inject`]), what the injected sensor's poll thread replays.
struct InjectedSlot {
    /// None until the first injection: [`LEVEL`].
    latest: Mutex<InjectedLatest>,
    /// An injection arrived: wakes the poll thread's wait.
    arrived: Condvar,
}

struct InjectedLatest {
    sample: Option<Sample>,
    /// Not yet read by the poll thread.
    fresh: bool,
}

impl InjectedSlot {
    fn new() -> InjectedSlot {
        InjectedSlot {
            latest: Mutex::new(InjectedLatest {
                sample: None,
                fresh: false,
            }),
            arrived: Condvar::new(),
        }
    }

    fn put(&self, sample: Sample) {
        let mut l = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        l.sample = Some(sample);
        l.fresh = true;
        self.arrived.notify_all();
    }
}

/// The injected sensor's [`SampleStream`] (the poll loop's one source interface): the first call returns the current value stamped now, then each call the newest injection not returned before, or `None` after `timeout` (the loop repeats the last one at the asked rate).
/// Several injections within one period collapse to the newest, as a device sampled at the asked rate.
struct InjectedStream {
    slot: Arc<InjectedSlot>,
    opened: bool,
}

impl SampleStream for InjectedStream {
    /// Not a kernel buffer; the poll loop names no tier for this source.
    fn tier(&self) -> Tier {
        Tier::Buffered
    }

    fn ts_fallbacks(&self) -> u64 {
        0
    }

    fn next(&mut self, timeout: Duration) -> Result<Option<Sample>, SensorError> {
        let mut l = self.slot.latest.lock().unwrap_or_else(|e| e.into_inner());
        if !self.opened {
            self.opened = true;
            l.fresh = false;
            let values = l.sample.map_or(LEVEL, |s| s.values);
            return Ok(Some(Sample {
                boottime_ns: boottime_ns(),
                values,
            }));
        }
        if !l.fresh {
            l = self
                .slot
                .arrived
                .wait_timeout_while(l, timeout, |l| !l.fresh)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if !l.fresh {
            return Ok(None);
        }
        l.fresh = false;
        Ok(l.sample)
    }
}

/// One sensor as the list reports it (libsensor `Sensor` fields).
#[derive(Debug, Clone, PartialEq)]
pub struct SensorInfo {
    pub handle: i32,
    pub name: String,
    pub sensor_type: i32,
    pub string_type: &'static str,
    pub max_range: f32,
    pub resolution: f32,
    /// mA; the source states none.
    pub power: f32,
    /// µs, > 0: a continuous sensor.
    pub min_delay_us: i32,
    /// µs, 0: no limit.
    pub max_delay_us: i32,
    source: Source,
}

impl SensorInfo {
    fn accelerometer(handle: i32, a: &Accelerometer) -> SensorInfo {
        SensorInfo {
            handle,
            name: a.name.clone(),
            sensor_type: TYPE_ACCELEROMETER,
            string_type: STRING_TYPE_ACCELEROMETER,
            max_range: a.max_range,
            resolution: a.resolution,
            power: 0.0,
            min_delay_us: i32::try_from(a.min_period.as_micros().max(1)).unwrap_or(i32::MAX),
            max_delay_us: 0,
            source: Source::Platform(a.id.clone()),
        }
    }

    fn injected(handle: i32) -> SensorInfo {
        SensorInfo {
            handle,
            name: INJECTED_NAME.to_owned(),
            sensor_type: TYPE_ACCELEROMETER,
            string_type: STRING_TYPE_ACCELEROMETER,
            max_range: INJECTED_MAX_RANGE,
            resolution: INJECTED_RESOLUTION,
            power: 0.0,
            min_delay_us: i32::try_from(INJECTED_MIN_PERIOD.as_micros().max(1)).unwrap_or(i32::MAX),
            max_delay_us: 0,
            source: Source::Injected,
        }
    }

    fn min_delay_ns(&self) -> i64 {
        i64::from(self.min_delay_us) * 1000
    }

    /// libsensor `Sensor::flatten` (Sensor.cpp:548-574): field order and widths as there; strings `uint32 len` + bytes padded to 4; the bool is 1 byte, so the fields after it are unaligned.
    pub fn flatten(&self) -> Vec<u8> {
        fn string(out: &mut Vec<u8>, s: &str) {
            out.extend((s.len() as u32).to_ne_bytes());
            out.extend(s.as_bytes());
            out.resize(out.len().next_multiple_of(4), 0);
        }
        let mut o = Vec::new();
        string(&mut o, &self.name);
        string(&mut o, VENDOR);
        o.extend(SENSOR_VERSION.to_ne_bytes());
        o.extend(self.handle.to_ne_bytes());
        o.extend(self.sensor_type.to_ne_bytes());
        // min value: Sensor.cpp ctor :56 sets 0 for every HAL sensor
        o.extend(0f32.to_ne_bytes());
        o.extend(self.max_range.to_ne_bytes());
        o.extend(self.resolution.to_ne_bytes());
        o.extend(self.power.to_ne_bytes());
        o.extend(self.min_delay_us.to_ne_bytes());
        // FIFO reserved / max event count: no FIFO
        o.extend(0u32.to_ne_bytes());
        o.extend(0u32.to_ne_bytes());
        string(&mut o, self.string_type);
        // required permission: none for an accelerometer
        string(&mut o, "");
        // mRequiredPermissionRuntime (bool)
        o.push(0);
        // mRequiredAppOp: none (-1, Sensor.cpp ctor :41)
        o.extend((-1i32).to_ne_bytes());
        o.extend(self.max_delay_us.to_ne_bytes());
        // flags: SENSOR_FLAG_CONTINUOUS_MODE (0), not wake-up
        o.extend(0u32.to_ne_bytes());
        // uuid: none; id 0 (makeUuidsIntoIdsForSensorList maps a zero uuid to id 0)
        o.extend([0u8; 16]);
        o.extend(0i32.to_ne_bytes());
        o
    }
}

/// A `sensor: ` line on the services' stderr (the gate reads the started / stopped lines).
fn log(msg: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "sensor: {msg}");
}

/// Samples the source delivered per second, counted over windows of [`RATE_WINDOW`]: the diag line shows what the tier really gives (the polled tier's 3 round trips per sample run at ~3 Hz, the buffered tier at the device's rate).
#[derive(Debug)]
struct RateMeter {
    since: Instant,
    n: u64,
}

const RATE_WINDOW: Duration = Duration::from_secs(1);

impl RateMeter {
    fn new(now: Instant) -> Self {
        RateMeter { since: now, n: 0 }
    }

    /// Counts `fresh` (a sample the source produced, not a repeat of the last) at `now`; once a window has passed, its rate (rounded, per second) and a new window.
    fn tick(&mut self, now: Instant, fresh: bool) -> Option<u64> {
        self.n += u64::from(fresh);
        let span = now.saturating_duration_since(self.since);
        if span < RATE_WINDOW {
            return None;
        }
        let rate = (self.n as f64 / span.as_secs_f64()).round() as u64;
        *self = RateMeter::new(now);
        Some(rate)
    }
}

/// The boot clock, ns: atld's read (`atl_platform_host::now`); the app process reads its own through `atl_platform_ui::boottime_ns`.
fn boottime_ns() -> i64 {
    atl_platform_host::now().boottime_ns
}

/// The server end of a client's event channel (BitTube: whole packets, both ends non-blocking, BitTube.cpp `init` :68-85, behind [`PlatformBitTube`]).
#[derive(Debug)]
pub struct Channel {
    tube: PlatformBitTube,
    dead: AtomicBool,
    /// Events the channel had no room for, oldest first (mEventCache); while non-empty a writer thread waits for the channel to turn writable.
    cache: Mutex<VecDeque<[u8; EVENT_SIZE]>>,
}

impl Channel {
    pub fn open() -> Result<Channel, BitTubeError> {
        Ok(Channel {
            tube: PlatformBitTube::open(SOCKET_BUFFER_SIZE, RETURN_BUFFER_SIZE)?,
            dead: AtomicBool::new(false),
            cache: Mutex::new(VecDeque::new()),
        })
    }

    /// The client end, once: BitTube::writeToParcel closes its copy after the reply took a dup (:131-140), so a second ask has none.
    pub fn take_receive(&self) -> Option<OwnedFd> {
        self.tube.take_client()
    }

    /// The events an injecting client writes on its end (SensorEventConnection::handleEvent :846-878, ALOOPER_EVENT_INPUT): each whole record to `on_event`, until the client end closes. Blocks: run on its own thread.
    /// A packet of another size (AOSP: a 4-byte wake-lock ack) is skipped.
    pub fn read_injected(&self, mut on_event: impl FnMut(&[u8; EVENT_SIZE])) {
        let mut buf = [0u8; EVENT_SIZE];
        loop {
            let Ok(ready) = self.tube.wait_readable(None) else {
                return;
            };
            if ready.readable {
                match self.tube.recv(&mut buf) {
                    Ok(Some(n)) if n == EVENT_SIZE => on_event(&buf),
                    // the client closed its end
                    Ok(Some(0)) => return,
                    Ok(_) => {}
                    Err(_) => return,
                }
            } else if ready.hangup {
                return;
            }
        }
    }

    /// SensorEventConnection::sendEvents for one event: behind a non-empty cache it is appended; else one packet (BitTube::sendObjects), never blocking, and a full channel caches it and starts the cache writer. false once the client end is gone.
    fn send(self: &Arc<Self>, event: &[u8; EVENT_SIZE]) -> bool {
        let mut cache = self.lock_cache();
        if !cache.is_empty() {
            Self::append(&mut cache, event);
            return true;
        }
        match self.write(event) {
            Ok(true) => true,
            Ok(false) => {
                Self::append(&mut cache, event);
                let weak = Arc::downgrade(self);
                std::thread::spawn(move || Self::write_cache_when_writable(&weak));
                true
            }
            Err(()) => false,
        }
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, VecDeque<[u8; EVENT_SIZE]>> {
        // a poisoned lock still holds whole records
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One packet: Ok(true) sent, Ok(false) no room, Err the client end is gone (marks the channel dead).
    fn write(&self, packet: &[u8]) -> Result<bool, ()> {
        match self.tube.send(packet) {
            Ok(sent) => Ok(sent),
            Err(_) => {
                self.dead.store(true, Ordering::Relaxed);
                Err(())
            }
        }
    }

    /// appendEventsToCacheLocked for one event: at the cap the oldest cached event is dropped (counted) to make room.
    fn append(cache: &mut VecDeque<[u8; EVENT_SIZE]>, event: &[u8; EVENT_SIZE]) {
        if cache.len() >= MAX_CACHE_EVENTS {
            cache.pop_front();
            atl_diag::answered(INTERFACE, "event dropped: cache full");
        }
        cache.push_back(*event);
    }

    /// writeToSocketFromCache: the cache in packets of [`CACHE_WRITE_EVENTS`] events until it is empty (true) or the channel is full again (false). A dead channel's cache is discarded (true).
    fn write_cache(&self) -> bool {
        let mut cache = self.lock_cache();
        while !cache.is_empty() {
            let n = cache.len().min(CACHE_WRITE_EVENTS);
            let packet: Vec<u8> = cache.iter().take(n).flatten().copied().collect();
            match self.write(&packet) {
                Ok(true) => {
                    cache.drain(..n);
                }
                Ok(false) => return false,
                Err(()) => {
                    cache.clear();
                    return true;
                }
            }
        }
        true
    }

    /// The cache writer (AOSP: the service looper's ALOOPER_EVENT_OUTPUT callback, handleEvent -> sendEventsFromCache): waits for the channel to turn writable and writes the cache, until it is empty, the channel is dead or dropped.
    fn write_cache_when_writable(weak: &Weak<Channel>) {
        loop {
            let Some(ch) = weak.upgrade() else { return };
            if ch.dead.load(Ordering::Relaxed) {
                ch.lock_cache().clear();
                return;
            }
            let ready = match ch.tube.wait_writable(Some(CACHE_POLL)) {
                Ok(ready) => ready,
                // no way to wait any more: a cache nobody writes would hold every later event
                Err(_) => {
                    ch.dead.store(true, Ordering::Relaxed);
                    continue;
                }
            };
            if ready.hangup {
                ch.dead.store(true, Ordering::Relaxed);
            } else if ready.writable && ch.write_cache() {
                return;
            }
        }
    }
}

/// One enabled sensor: its subscribers and the stop flag of its poll thread.
struct Active {
    /// connection id -> (period ns, channel)
    subscribers: BTreeMap<u64, (i64, Weak<Channel>)>,
    stop: Arc<AtomicBool>,
    /// The poll thread's open stream: its tier (host devices only) and its [`RateMeter`]'s last window.
    tier: Option<Tier>,
    rate: Option<u64>,
}

impl Active {
    /// The period the source runs at: the shortest a subscriber asked.
    fn period_ns(&self) -> Option<i64> {
        self.subscribers.values().map(|(p, _)| *p).min()
    }
}

struct State {
    active: BTreeMap<i32, Active>,
}

/// One sensor's poll thread, locked while that sensor starts or stops.
type Worker = Mutex<Option<JoinHandle<()>>>;

/// The sensors and their enabled state, shared by all connections.
pub struct SensorHub {
    sensors: Vec<SensorInfo>,
    source: Arc<dyn Sensors>,
    state: Mutex<State>,
    /// Handle -> the sensor's poll thread: one owner of its source at a time. The device node admits one open fd (iio/buffer.rs `claim`), so a stream opened while the previous thread still holds it falls to the polled tier for its whole life; `disable` joins the stopping thread and `enable` the one of an earlier stop before either opens.
    /// Lock order: a worker, then `state`. The poll thread takes `state` only.
    workers: BTreeMap<i32, Worker>,
    next_connection: AtomicU64,
    /// The allow-listed package while in HAL bypass injection mode (SensorService mAllowListedPackage); None: NORMAL.
    injection: Option<String>,
    /// The focus owner an injected event must come from; None: no focus check (test only, the tilt gate's `focus` break).
    focus: Option<Arc<FocusedProcess>>,
    /// What the injected sensor replays.
    injected: Arc<InjectedSlot>,
    /// The display's [`Tasks::panel_half_turn`]; unset: not turned. See [`SensorHub::follow_panel`].
    ///
    /// [`Tasks::panel_half_turn`]: crate::tasks::Tasks::panel_half_turn
    panel_half_turn: OnceLock<Arc<AtomicBool>>,
}

impl SensorHub {
    /// The sensors `source` lists now, handles from 1 (SensorService `registerSensor` at start; no hot-plug).
    /// `injection`: start in HAL bypass injection mode with this allow-listed package; real accelerometers the source lists are then replaced by the injected one (logged and counted). `focus`: see [`SensorHub::inject`].
    pub fn new(
        source: Arc<dyn Sensors>,
        injection: Option<&str>,
        focus: Option<Arc<FocusedProcess>>,
    ) -> Arc<SensorHub> {
        let listed = source.accelerometers();
        for a in &listed {
            atl_diag::answered(INTERFACE, &format!("accelerometer tier: {}", a.tier));
        }
        let mut sensors: Vec<SensorInfo> = listed
            .iter()
            .zip(1..)
            .map(|(a, h)| SensorInfo::accelerometer(h, a))
            .collect();
        let injection = match injection {
            Some(package) => {
                if !sensors.is_empty() {
                    // the request wins over a real sensor (atld requests it over one only for `--tilt-keys on`; `auto` and `off` keep a real sensor, behaviour decision 2): bypass mode delivers only injected events, so the real ones are not listed or polled
                    log(&format!(
                        "injection on: overrides {} real accelerometer(s) (tilt keys requested; every app of this services instance)",
                        sensors.len()
                    ));
                    atl_diag::answered(INTERFACE, OVERRIDE_COUNTER);
                    sensors.clear();
                }
                sensors.push(SensorInfo::injected(1));
                log(&format!(
                    "injection on: hal_bypass_replay_data_injection for {package:?}"
                ));
                atl_diag::answered(INTERFACE, "data injection: hal bypass mode");
                Some(package.to_owned())
            }
            None => None,
        };
        let workers = sensors
            .iter()
            .map(|s| (s.handle, Mutex::new(None)))
            .collect();
        Arc::new(SensorHub {
            sensors,
            source,
            state: Mutex::new(State {
                active: BTreeMap::new(),
            }),
            workers,
            next_connection: AtomicU64::new(1),
            injection,
            focus,
            injected: Arc::new(InjectedSlot::new()),
            panel_half_turn: OnceLock::new(),
        })
    }

    /// SensorService::isHalBypassReplayDataInjectionEnabled (:1642).
    pub fn hal_bypass_injection(&self) -> bool {
        self.injection.is_some()
    }

    /// SensorService::isAllowListedPackage (:2538): the allow-listed name is a substring of `package`.
    pub fn is_allow_listed(&self, package: &str) -> bool {
        self.injection
            .as_deref()
            .is_some_and(|allowed| package.contains(allowed))
    }

    /// The display this hub's readings are for: apps see a panel the desktop turned by 180 as unturned (DisplayModel::from_monitor), so a real accelerometer's reading, in the panel's natural frame
    /// (iio mount matrix), is turned by 180 about z: the frame of the picture. Set once, at start.
    pub fn follow_panel(&self, half_turn: Arc<AtomicBool>) {
        let _ = self.panel_half_turn.set(half_turn);
    }

    /// A platform reading `v` in the shown picture's frame ([`SensorHub::follow_panel`]).
    fn in_shown_frame(&self, v: [f32; 3]) -> [f32; 3] {
        let turned = self
            .panel_half_turn
            .get()
            .is_some_and(|t| t.load(Ordering::Relaxed));
        if turned { [-v[0], -v[1], v[2]] } else { v }
    }

    /// One record an injecting client wrote (SensorEventConnection::handleEvent -> SensorDevice::injectSensorData, HAL bypass: queued for the poll that plays it back as a HAL event: here the injected sensor's slot, replayed by its poll thread while the sensor is enabled).
    /// Dropped (counted) outside the mode, for a package not allow-listed, from a `pid` (the connection's creator) not owning the focused window, or for an unknown handle (AOSP: getSensorInterfaceFromHandle null).
    pub fn inject(&self, package: &str, pid: i32, record: &[u8; EVENT_SIZE]) {
        if !self.is_allow_listed(package) {
            atl_diag::refused(INTERFACE, "injected event: not allowed");
            return;
        }
        if self.focus.as_ref().is_some_and(|f| !f.is(pid)) {
            atl_diag::refused(INTERFACE, "injected event: caller has no focused window");
            return;
        }
        let word = |off: u64| {
            let off = off as usize;
            i32::from_ne_bytes(record[off..off + 4].try_into().unwrap_or_default())
        };
        let handle = word(layout::ASENSOR_EVENT_SENSOR);
        // handleEvent sets `sensor_event.type` from the sensor; the event is rebuilt from handle and values on the poll side
        if self
            .sensor(handle)
            .is_none_or(|s| s.source != Source::Injected)
        {
            atl_diag::refused(INTERFACE, "injected event: unknown handle");
            return;
        }
        let value = |i: u64| {
            let off = (layout::ASENSOR_EVENT_DATA + 4 * i) as usize;
            f32::from_ne_bytes(record[off..off + 4].try_into().unwrap_or_default())
        };
        let ts = layout::ASENSOR_EVENT_TIMESTAMP as usize;
        self.injected.put(Sample {
            boottime_ns: i64::from_ne_bytes(record[ts..ts + 8].try_into().unwrap_or_default()),
            values: [value(0), value(1), value(2)],
        });
    }

    /// A poisoned lock still holds consistent maps (every update is one insert or remove).
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// SensorService::getSensorList (:1522): every sensor; no capped sensors (the rate cap is for mic-adjacent types).
    pub fn sensor_list(&self) -> &[SensorInfo] {
        &self.sensors
    }

    /// A new connection's id.
    pub fn connection_id(&self) -> u64 {
        self.next_connection.fetch_add(1, Ordering::Relaxed)
    }

    fn sensor(&self, handle: i32) -> Option<&SensorInfo> {
        self.sensors.iter().find(|s| s.handle == handle)
    }

    /// The period `enable` / `setEventRate` use: clamped to the sensor's limits (SensorService.cpp :2124-2131).
    fn clamp(s: &SensorInfo, period_ns: i64) -> i64 {
        let max = i64::from(s.max_delay_us) * 1000;
        let p = if max > 0 && period_ns > max {
            max
        } else {
            period_ns
        };
        p.max(s.min_delay_ns())
    }

    /// The sensor's poll-thread slot, held from the check "is it running" to the end of the start or stop it decides. `handle` is one of the listed ones.
    fn worker(&self, handle: i32) -> std::sync::MutexGuard<'_, Option<JoinHandle<()>>> {
        self.workers
            .get(&handle)
            .expect("every listed sensor has a worker slot")
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// SensorService::enable for one connection: subscribes it and starts the source when it is the first. BAD_VALUE for a handle not in the list.
    /// A start first waits for the previous poll thread of the sensor to end (it was told to stop by the last disable, or stopped itself on a dead channel), so the source it held is free.
    pub fn enable(
        self: &Arc<Self>,
        connection: u64,
        channel: &Arc<Channel>,
        handle: i32,
        period_ns: i64,
    ) -> i32 {
        let Some(s) = self.sensor(handle) else {
            return BAD_VALUE;
        };
        let period = Self::clamp(s, period_ns);
        let mut worker = self.worker(handle);
        // only an enable inserts an entry and enables of this sensor are serialised by `worker`: the answer holds until the insert below
        let start = !self.lock().active.contains_key(&handle);
        if start && let Some(previous) = worker.take() {
            let _ = previous.join();
        }
        let mut st = self.lock();
        let a = st.active.entry(handle).or_insert_with(|| Active {
            subscribers: BTreeMap::new(),
            stop: Arc::new(AtomicBool::new(false)),
            tier: None,
            rate: None,
        });
        a.subscribers
            .insert(connection, (period, Arc::downgrade(channel)));
        if start {
            log(&format!("{} (handle {handle}) started", s.name));
            let stop = Arc::clone(&a.stop);
            let hub = Arc::clone(self);
            let s = s.clone();
            *worker = Some(std::thread::spawn(move || hub.poll(s, stop)));
        }
        OK
    }

    /// SensorService::setEventRate (:2230): a negative period is BAD_VALUE; a sensor this connection has not enabled is BAD_VALUE too (SensorDevice::setDelay finds no batch params).
    pub fn set_rate(&self, connection: u64, handle: i32, period_ns: i64) -> i32 {
        let Some(s) = self.sensor(handle) else {
            return BAD_VALUE;
        };
        if period_ns < 0 {
            return BAD_VALUE;
        }
        let period = Self::clamp(s, period_ns);
        let mut st = self.lock();
        match st
            .active
            .get_mut(&handle)
            .and_then(|a| a.subscribers.get_mut(&connection))
        {
            Some(sub) => {
                sub.0 = period;
                OK
            }
            None => BAD_VALUE,
        }
    }

    /// SensorService::disable: unsubscribes; the last one stops the source, and the call returns once it is stopped (the HAL's activate(false) is synchronous): the poll thread is woken and joined, which closes its stream, so the next enable opens a free source. The wait is the thread's one `next` call, at most the sensor's period (the thread's own pace); no lock but the sensor's worker is held meanwhile.
    /// BAD_VALUE when it was not enabled (SensorService.cpp `disable` :2185 -> cleanupWithoutDisableLocked finds no record).
    pub fn disable(&self, connection: u64, handle: i32) -> i32 {
        if self.sensor(handle).is_none() {
            return BAD_VALUE;
        }
        let mut worker = self.worker(handle);
        match self.unsubscribe(connection, handle) {
            None => BAD_VALUE,
            Some(false) => OK,
            Some(true) => {
                if let Some(thread) = worker.take() {
                    thread.thread().unpark();
                    let _ = thread.join();
                }
                OK
            }
        }
    }

    /// Takes `connection` off the sensor; None when it was not enabled, Some(true) when it was the last (the poll thread is told to stop and the entry goes), Some(false) otherwise.
    /// Takes `state` only, so the poll thread can call it for a dead channel while a joiner holds the worker waiting for that thread.
    fn unsubscribe(&self, connection: u64, handle: i32) -> Option<bool> {
        let mut st = self.lock();
        let a = st.active.get_mut(&handle)?;
        a.subscribers.remove(&connection)?;
        if !a.subscribers.is_empty() {
            return Some(false);
        }
        a.stop.store(true, Ordering::Relaxed);
        st.active.remove(&handle);
        Some(true)
    }

    /// The connection is gone (DESTROY or its binder object dropped): every sensor it enabled is disabled.
    pub fn drop_connection(&self, connection: u64) {
        let handles: Vec<i32> = {
            let st = self.lock();
            st.active
                .iter()
                .filter(|(_, a)| a.subscribers.contains_key(&connection))
                .map(|(h, _)| *h)
                .collect()
        };
        for h in handles {
            self.disable(connection, h);
        }
    }

    /// Handles `connection` has enabled.
    pub fn enabled(&self, connection: u64) -> Vec<i32> {
        let st = self.lock();
        st.active
            .iter()
            .filter(|(_, a)| a.subscribers.contains_key(&connection))
            .map(|(h, _)| *h)
            .collect()
    }

    /// Every listed sensor as the debug overlay shows it (SENSOR_STATUS), for all connections together.
    pub fn status(&self) -> Vec<SensorStatus> {
        let st = self.lock();
        self.sensors
            .iter()
            .map(|s| {
                let a = st.active.get(&s.handle);
                SensorStatus {
                    name: s.name.clone(),
                    source: match s.source {
                        Source::Platform(_) => AccelerometerSource::Real,
                        Source::Injected => AccelerometerSource::Keys,
                    },
                    tier: a.and_then(|a| a.tier).map(|t| t.to_string()),
                    rate_per_s: a.and_then(|a| a.rate),
                    asked_period_ns: a.and_then(Active::period_ns),
                    clients: a.map_or(0, |a| a.subscribers.len() as u32),
                }
            })
            .collect()
    }

    /// Keeps what the poll thread of `handle` knows of its stream for [`SensorHub::status`].
    fn measured(&self, handle: i32, tier: Option<Tier>, rate: Option<u64>) {
        if let Some(a) = self.lock().active.get_mut(&handle) {
            (a.tier, a.rate) = (tier, rate);
        }
    }

    /// The poll loop of one enabled sensor: one `next` per period, each sample to every subscriber. A silent source repeats the last sample with a fresh stamp, so the events keep the asked rate (Android's accelerometer reports continuously).
    /// The stream opens on the first pass and is reopened after a failure; the loop paces itself to the shortest asked period.
    fn poll(&self, s: SensorInfo, stop: Arc<AtomicBool>) {
        let mut stream: Option<Box<dyn SampleStream>> = None;
        let mut last: Option<[f32; 3]> = None;
        // stamp of the last event sent on this stream: each event is stamped past it (Android needs non-decreasing stamps)
        let mut last_ts = i64::MIN;
        // the open stream's ts-fallbacks already counted
        let mut ts_seen = 0u64;
        let mut meter = RateMeter::new(Instant::now());
        while !stop.load(Ordering::Relaxed) {
            let (period, channels): (i64, Vec<(u64, Arc<Channel>)>) = {
                let st = self.lock();
                let Some(a) = st.active.get(&s.handle) else {
                    break;
                };
                let period = a.period_ns().unwrap_or(s.min_delay_ns());
                let ch = a
                    .subscribers
                    .iter()
                    .filter_map(|(c, (_, w))| w.upgrade().map(|ch| (*c, ch)))
                    .collect();
                (period, ch)
            };
            let wait = Duration::from_nanos(u64::try_from(period).unwrap_or(0));
            let started = Instant::now();
            if stream.is_none() {
                let opened = match &s.source {
                    Source::Platform(id) => self.source.open(id),
                    Source::Injected => Ok(Box::new(InjectedStream {
                        slot: Arc::clone(&self.injected),
                        opened: false,
                    }) as Box<dyn SampleStream>),
                };
                match opened {
                    Ok(st) => {
                        let platform = matches!(s.source, Source::Platform(_));
                        if platform {
                            atl_diag::answered(
                                INTERFACE,
                                &format!("accelerometer tier: {}", st.tier()),
                            );
                        }
                        self.measured(s.handle, platform.then(|| st.tier()), None);
                        stream = Some(st);
                        ts_seen = 0;
                        meter = RateMeter::new(Instant::now());
                    }
                    Err(e) => {
                        atl_diag::answered(INTERFACE, &format!("source open failed: {e}"));
                    }
                }
            }
            let outcome = stream.as_mut().map(|st| st.next(wait));
            if let Some(st) = stream.as_ref() {
                for _ in ts_seen..st.ts_fallbacks() {
                    atl_diag::answered(INTERFACE, "accelerometer ts-fallback");
                }
                ts_seen = st.ts_fallbacks();
                if let Some(rate) = meter.tick(Instant::now(), matches!(outcome, Some(Ok(Some(_)))))
                {
                    let platform = matches!(s.source, Source::Platform(_));
                    self.measured(s.handle, platform.then(|| st.tier()), Some(rate));
                    // a key per distinct rate and tier: the diag prints its first hit and each power of two, so a steady rate is one line
                    atl_diag::answered(
                        INTERFACE,
                        &format!("accelerometer rate: {rate}/s ({})", st.tier()),
                    );
                }
            }
            let sample = match outcome {
                Some(Ok(Some(sm))) => {
                    last = Some(sm.values);
                    Some((sm.boottime_ns, sm.values))
                }
                Some(Ok(None)) => last.map(|v| (boottime_ns(), v)),
                Some(Err(e)) => {
                    atl_diag::answered(INTERFACE, &format!("source read failed: {e}"));
                    stream = None;
                    self.measured(s.handle, None, None);
                    None
                }
                None => None,
            };
            if let Some((ts, v)) = sample {
                // a real sample can land after a re-emit whose stamp was taken later (the re-emit stamps when `next` returns): stamp it one ns past the last event
                let ts = ts.max(last_ts.saturating_add(1));
                last_ts = ts;
                let v = match s.source {
                    Source::Platform(_) => self.in_shown_frame(v),
                    // injected values are the app's frame already (atl-composer tilt.rs)
                    Source::Injected => v,
                };
                let event = encode_event(s.handle, s.sensor_type, ts, &v);
                for (c, ch) in &channels {
                    if ch.dead.load(Ordering::Relaxed) || !ch.send(&event) {
                        // not `disable`: a joiner may hold the worker, waiting for this thread
                        let _ = self.unsubscribe(*c, s.handle);
                    }
                }
            }
            // the pace; `disable` unparks it, so a stop is seen after the read, not after the period
            while !stop.load(Ordering::Relaxed) {
                let left = wait.saturating_sub(started.elapsed());
                if left.is_zero() {
                    break;
                }
                std::thread::park_timeout(left);
            }
        }
        log(&format!("{} (handle {}) stopped", s.name, s.handle));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use atl_platform_host::{Sample, SensorError, Tier};

    use super::*;

    /// A test double of the platform source: one accelerometer whose stream answers at once with fixed values.
    struct Fixed;

    struct FixedStream;

    impl SampleStream for FixedStream {
        fn tier(&self) -> Tier {
            Tier::Buffered
        }
        fn ts_fallbacks(&self) -> u64 {
            0
        }
        fn next(&mut self, _: Duration) -> Result<Option<Sample>, SensorError> {
            Ok(Some(Sample {
                boottime_ns: boottime_ns(),
                values: [1.0, -2.0, 9.5],
            }))
        }
    }

    impl Sensors for Fixed {
        fn accelerometers(&self) -> Vec<Accelerometer> {
            vec![Accelerometer {
                id: "dev0".into(),
                name: "fake accel".into(),
                max_range: 19.6,
                resolution: 0.01,
                min_period: Duration::from_millis(5),
                tier: Tier::Buffered,
            }]
        }
        fn open(&self, _: &str) -> Result<Box<dyn SampleStream>, SensorError> {
            Ok(Box::new(FixedStream))
        }
    }

    /// The writer paused: one sample, then nothing; each silent call takes its whole timeout.
    struct Paused {
        sent: bool,
    }

    impl SampleStream for Paused {
        fn tier(&self) -> Tier {
            Tier::Polled(atl_platform_host::Fallback::NoData)
        }
        fn ts_fallbacks(&self) -> u64 {
            0
        }
        fn next(&mut self, timeout: Duration) -> Result<Option<Sample>, SensorError> {
            if !self.sent {
                self.sent = true;
                return Ok(Some(Sample {
                    boottime_ns: boottime_ns(),
                    values: [3.0, 3.0, 3.0],
                }));
            }
            std::thread::sleep(timeout);
            Ok(None)
        }
    }

    struct PausedSource;

    impl Sensors for PausedSource {
        fn accelerometers(&self) -> Vec<Accelerometer> {
            Fixed.accelerometers()
        }
        fn open(&self, _: &str) -> Result<Box<dyn SampleStream>, SensorError> {
            Ok(Box::new(Paused { sent: false }))
        }
    }

    /// The FIFO race (G4): one sample, then a silent timeout, then a scan measured just before that timeout and delivered after it. The re-emit is stamped when the timeout returns, so the late scan is older than it.
    struct Late {
        step: u32,
        measured: i64,
    }

    impl SampleStream for Late {
        fn tier(&self) -> Tier {
            Tier::Buffered
        }
        fn ts_fallbacks(&self) -> u64 {
            0
        }
        fn next(&mut self, timeout: Duration) -> Result<Option<Sample>, SensorError> {
            self.step += 1;
            match self.step {
                1 => Ok(Some(Sample {
                    boottime_ns: boottime_ns(),
                    values: [3.0; 3],
                })),
                2 => {
                    self.measured = boottime_ns();
                    std::thread::sleep(timeout);
                    Ok(None)
                }
                _ => Ok(Some(Sample {
                    boottime_ns: self.measured,
                    values: [3.0; 3],
                })),
            }
        }
    }

    struct LateSource;

    impl Sensors for LateSource {
        fn accelerometers(&self) -> Vec<Accelerometer> {
            Fixed.accelerometers()
        }
        fn open(&self, _: &str) -> Result<Box<dyn SampleStream>, SensorError> {
            Ok(Box::new(Late {
                step: 0,
                measured: 0,
            }))
        }
    }

    struct Nothing;

    impl Sensors for Nothing {
        fn accelerometers(&self) -> Vec<Accelerometer> {
            Vec::new()
        }
        fn open(&self, id: &str) -> Result<Box<dyn SampleStream>, SensorError> {
            Err(SensorError(id.into()))
        }
    }

    /// One read of the client end without blocking, as the app's side reads it: a plain socket read of a dup.
    fn read_client(fd: &OwnedFd, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Read;
        std::os::unix::net::UnixStream::from(fd.try_clone()?).read(buf)
    }

    fn recv_event(ch: &Channel, fd: &OwnedFd) -> [u8; EVENT_SIZE] {
        let _ = ch;
        let mut buf = [0u8; EVENT_SIZE];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match read_client(fd, &mut buf) {
                Ok(n) => {
                    assert_eq!(n, EVENT_SIZE, "one whole record per packet");
                    return buf;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(e) => panic!("no event: {e}"),
            }
        }
    }

    #[test]
    fn empty_source_lists_nothing_and_refuses_enable() {
        let hub = SensorHub::new(Arc::new(Nothing), None, None);
        assert!(hub.sensor_list().is_empty());
        let ch = Arc::new(Channel::open().unwrap());
        assert_eq!(hub.enable(1, &ch, 1, 20_000_000), BAD_VALUE);
    }

    /// The three states of the decision (the request wins over a real sensor; atld sends it by `--tilt-keys on`, or `auto` without a host sensor; not requested = exact AOSP): (no real sensor, requested) and (real sensor, requested) list only the injected sensor; (real, not requested) lists the real one, NORMAL mode.
    #[test]
    fn requested_injection_wins_over_a_real_sensor_and_off_keeps_it() {
        let names = |h: &SensorHub| -> Vec<String> {
            h.sensor_list().iter().map(|s| s.name.clone()).collect()
        };
        let none_on = SensorHub::new(Arc::new(Nothing), Some("atl.tilt"), None);
        assert!(none_on.hal_bypass_injection());
        assert_eq!(names(&none_on), [INJECTED_NAME]);
        let real_on = SensorHub::new(Arc::new(Fixed), Some("atl.tilt"), None);
        assert!(real_on.hal_bypass_injection());
        assert_eq!(
            names(&real_on),
            [INJECTED_NAME],
            "the real sensor is not listed"
        );
        assert_eq!(real_on.sensor_list()[0].handle, 1);
        let real_off = SensorHub::new(Arc::new(Fixed), None, None);
        assert!(!real_off.hal_bypass_injection());
        assert_eq!(names(&real_off), ["fake accel"]);
    }

    /// The values of one event record.
    fn values_of(e: &[u8; EVENT_SIZE]) -> [f32; 3] {
        let at = |i: usize| f32::from_ne_bytes(e[24 + 4 * i..28 + 4 * i].try_into().unwrap());
        [at(0), at(1), at(2)]
    }

    /// Every event waiting at the client end now.
    fn drain_now(fd: &OwnedFd) -> Vec<[f32; 3]> {
        let mut buf = vec![0u8; MAX_RECEIVE_BUFFER_EVENT_COUNT * EVENT_SIZE];
        let mut out = Vec::new();
        while let Ok(n) = read_client(fd, &mut buf) {
            out.extend(
                buf[..n]
                    .chunks(EVENT_SIZE)
                    .map(|e| values_of(e.try_into().unwrap())),
            );
        }
        out
    }

    /// The injected sensor is listed and an allow-listed client's records reach the subscribers with the type set, others' are dropped;
    /// so are the allow-listed name's from a process without the focused window (pid 5 focused, 6 not).
    #[test]
    fn injection_needs_an_allow_listed_package_and_focus() {
        let focus = Arc::new(FocusedProcess::default());
        focus.gained(5);
        let hub = SensorHub::new(Arc::new(Nothing), Some("atl.tilt"), Some(focus));
        assert!(hub.hal_bypass_injection());
        let s = &hub.sensor_list()[0];
        assert_eq!((s.handle, s.name.as_str()), (1, INJECTED_NAME));
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        assert_eq!(hub.enable(3, &ch, 1, 20_000_000), OK);
        let e = recv_event(&ch, &rx);
        assert_eq!(&e[8..12], &1i32.to_ne_bytes());
        assert_eq!(values_of(&e), LEVEL, "nothing injected yet: level");
        // type 0 on the wire: the service sets the sensor's
        hub.inject(
            "com.example:atl.tilt",
            5,
            &encode_event(1, 0, 42, &[0.5, 0.0, 9.0]),
        );
        let mut e = recv_event(&ch, &rx);
        while values_of(&e) == LEVEL {
            e = recv_event(&ch, &rx);
        }
        assert_eq!(&e[8..12], &1i32.to_ne_bytes());
        assert_eq!(values_of(&e), [0.5, 0.0, 9.0]);
        let other = encode_event(1, 0, 43, &[-1.0, 0.0, 9.0]);
        hub.inject("other", 5, &other);
        hub.inject("com.example:atl.tilt", 6, &other);
        // what was queued by now, then three more by waiting: the last two are sent after the refusals however late the poll thread runs
        let mut seen = drain_now(&rx);
        seen.extend((0..3).map(|_| values_of(&recv_event(&ch, &rx))));
        assert!(
            seen.iter().all(|v| *v == [0.5, 0.0, 9.0]),
            "refused records never reach the app: {seen:?}"
        );
        hub.drop_connection(3);
    }

    /// The injected sensor is driven by the connection like a device (enable / setEventRate / disable): nothing runs without a registration (an injection only fills the slot); a registration gets the newest value at its asked period, repeated; the last disable ends it.
    #[test]
    fn injected_sensor_runs_only_while_registered_at_the_asked_period() {
        let hub = SensorHub::new(Arc::new(Nothing), Some("atl.tilt"), None);
        let record = |v: [f32; 3]| encode_event(1, 0, 1, &v);
        hub.inject("atl.tilt", 1, &record([0.5, 0.0, 9.0]));
        assert!(
            hub.state.lock().unwrap().active.is_empty(),
            "no poll thread without a listener"
        );
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        let started = Instant::now();
        assert_eq!(hub.enable(1, &ch, 1, 50_000_000), OK);
        let first = recv_event(&ch, &rx);
        assert_eq!(
            values_of(&first),
            [0.5, 0.0, 9.0],
            "the injection made before the registration"
        );
        // four events at 50 ms: the first at once, the others one period apart
        let mut stamps = vec![i64::from_ne_bytes(first[16..24].try_into().unwrap())];
        for _ in 0..3 {
            let e = recv_event(&ch, &rx);
            assert_eq!(values_of(&e), [0.5, 0.0, 9.0], "replayed");
            stamps.push(i64::from_ne_bytes(e[16..24].try_into().unwrap()));
        }
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "{:?}",
            started.elapsed()
        );
        assert!(stamps.windows(2).all(|w| w[1] > w[0]), "{stamps:?}");
        // a new injection reaches the listener within a period and is then the replayed one
        hub.inject("atl.tilt", 1, &record([-0.5, 0.0, 9.0]));
        let mut e = recv_event(&ch, &rx);
        while values_of(&e) != [-0.5, 0.0, 9.0] {
            e = recv_event(&ch, &rx);
        }
        assert_eq!(values_of(&recv_event(&ch, &rx)), [-0.5, 0.0, 9.0]);
        // the last disable stops it: the channel stays quiet for several periods
        assert_eq!(hub.disable(1, 1), OK);
        assert!(hub.state.lock().unwrap().active.is_empty());
        std::thread::sleep(Duration::from_millis(120));
        drain_now(&rx);
        std::thread::sleep(Duration::from_millis(250));
        assert!(drain_now(&rx).is_empty(), "events after the last disable");
    }

    #[test]
    fn flatten_matches_sensor_cpp_field_widths() {
        let hub = SensorHub::new(Arc::new(Fixed), None, None);
        let s = &hub.sensor_list()[0];
        assert_eq!(s.handle, 1);
        // fixed (Sensor::getFlattenedSize): 4 version + 4 handle + 4 type + 4x4 floats + 4 minDelay + 2x4 fifo + 1 bool + 4 appOp + 4 maxDelay + 4 flags + 16 uuid + 4 id = 73;
        // strings: name "fake accel" 4+12, vendor "ATL (Linux IIO)" 4+16, string type (28 chars) 4+28, permission "" 4
        assert_eq!(s.flatten().len(), 73 + 16 + 20 + 32 + 4);
        // min delay: 5 ms in µs at the offset after name, vendor and seven 4-byte fields
        let off = 16 + 20 + 7 * 4;
        assert_eq!(&s.flatten()[off..off + 4], &5000i32.to_ne_bytes());
    }

    #[test]
    fn events_reach_the_channel_with_aosp_layout_and_stop_on_last_disable() {
        let hub = SensorHub::new(Arc::new(Fixed), None, None);
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        assert!(ch.take_receive().is_none(), "the client end is given once");
        let before = boottime_ns();
        // asked faster than minDelay: clamped, still accepted
        assert_eq!(hub.enable(7, &ch, 1, 1_000), OK);
        assert_eq!(hub.enable(8, &ch, 1, 20_000_000), OK);
        let e = recv_event(&ch, &rx);
        // offsets from android/sensor.h: version @0, sensor @4, type @8, timestamp @16, data @24
        assert_eq!(&e[0..4], &104i32.to_ne_bytes());
        assert_eq!(&e[4..8], &1i32.to_ne_bytes());
        assert_eq!(&e[8..12], &1i32.to_ne_bytes());
        let ts = i64::from_ne_bytes(e[16..24].try_into().unwrap());
        assert!(ts >= before && ts <= boottime_ns());
        let v: Vec<f32> = (0..3)
            .map(|i| f32::from_ne_bytes(e[24 + 4 * i..28 + 4 * i].try_into().unwrap()))
            .collect();
        assert_eq!(v, [1.0, -2.0, 9.5]);
        assert_eq!(hub.disable(7, 1), OK);
        assert_eq!(hub.enabled(8), vec![1]);
        assert_eq!(hub.disable(7, 1), BAD_VALUE, "not enabled any more");
        assert_eq!(hub.set_rate(8, 1, -1), BAD_VALUE);
        assert_eq!(hub.set_rate(8, 1, 0), OK);
        hub.drop_connection(8);
        assert!(hub.enabled(8).is_empty());
        assert!(
            hub.state.lock().unwrap().active.is_empty(),
            "the last disable stops the source"
        );
    }

    /// Output transform 180: a listener that ignores the display rotation must read the frame of the upright picture, x and y of the panel reading negated; turning back restores the panel's reading.
    #[test]
    fn a_half_turned_panel_turns_the_real_reading() {
        let half = Arc::new(AtomicBool::new(true));
        let hub = SensorHub::new(Arc::new(Fixed), None, None);
        hub.follow_panel(Arc::clone(&half));
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        assert_eq!(hub.enable(7, &ch, 1, 5_000_000), OK);
        let read = || {
            let e = recv_event(&ch, &rx);
            [0, 1, 2].map(|i| f32::from_ne_bytes(e[24 + 4 * i..28 + 4 * i].try_into().unwrap()))
        };
        assert_eq!(read(), [-1.0, 2.0, 9.5]);
        half.store(false, Ordering::Relaxed);
        // events already queued keep the turn they were read under
        let unturned = (0..1000).any(|_| read() == [1.0, -2.0, 9.5]);
        assert!(unturned, "the unturned panel's reading never came");
        hub.drop_connection(7);
    }

    /// The writer paused (G4 gate): events keep coming at the asked period with the last value, and their stamps move forward.
    #[test]
    fn silent_source_repeats_the_last_sample_at_the_asked_rate() {
        let hub = SensorHub::new(Arc::new(PausedSource), None, None);
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        let started = Instant::now();
        assert_eq!(hub.enable(1, &ch, 1, 20_000_000), OK);
        let mut stamps = Vec::new();
        for _ in 0..5 {
            let e = recv_event(&ch, &rx);
            let v: Vec<f32> = (0..3)
                .map(|i| f32::from_ne_bytes(e[24 + 4 * i..28 + 4 * i].try_into().unwrap()))
                .collect();
            assert_eq!(v, [3.0, 3.0, 3.0]);
            stamps.push(i64::from_ne_bytes(e[16..24].try_into().unwrap()));
        }
        assert!(
            stamps.windows(2).all(|w| w[1] > w[0]),
            "stamps move forward: {stamps:?}"
        );
        // five events at 20 ms: the first at once, the next four one period apart (not a burst)
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "{:?}",
            started.elapsed()
        );
        hub.drop_connection(1);
    }

    /// The race: the late scan takes the stamp just past the re-emit, so the stream's events still strictly increase.
    #[test]
    fn late_scan_after_a_silent_timeout_keeps_stamps_increasing() {
        let hub = SensorHub::new(Arc::new(LateSource), None, None);
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        assert_eq!(hub.enable(1, &ch, 1, 20_000_000), OK);
        let stamps: Vec<i64> = (0..3)
            .map(|_| i64::from_ne_bytes(recv_event(&ch, &rx)[16..24].try_into().unwrap()))
            .collect();
        assert!(
            stamps.windows(2).all(|w| w[1] > w[0]),
            "stamps not strictly increasing: {stamps:?}"
        );
        hub.drop_connection(1);
    }

    /// Every event from the client end, the stamps only, until `want` arrived or nothing came for 1 s; packets may carry several (the cache writes up to [`CACHE_WRITE_EVENTS`]).
    fn drain_stamps(fd: &OwnedFd, want: usize) -> Vec<i64> {
        let mut buf = vec![0u8; MAX_RECEIVE_BUFFER_EVENT_COUNT * EVENT_SIZE];
        let mut stamps = Vec::new();
        let mut idle = Instant::now();
        while stamps.len() < want && idle.elapsed() < Duration::from_secs(1) {
            match read_client(fd, &mut buf) {
                Ok(n) => {
                    assert_eq!(n % EVENT_SIZE, 0, "whole records only");
                    stamps.extend(
                        buf[..n]
                            .chunks(EVENT_SIZE)
                            .map(|e| i64::from_ne_bytes(e[16..24].try_into().unwrap())),
                    );
                    idle = Instant::now();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(e) => panic!("recv: {e}"),
            }
        }
        stamps
    }

    /// A client that stops reading (the app's frame stalls): what the 4 KB channel cannot hold is cached and arrives, in order, once it reads again (mEventCache), instead of being dropped.
    #[test]
    fn full_channel_caches_and_delivers_in_order_once_read() {
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        // far more than a 4 KB SOCK_SEQPACKET buffer holds as one-event packets (a few), below the cache cap
        let n = 60;
        for ts in 0..n {
            assert!(ch.send(&encode_event(1, TYPE_ACCELEROMETER, ts, &[0.0; 3])));
        }
        let got = drain_stamps(&rx, n as usize);
        assert_eq!(got, (0..n).collect::<Vec<_>>());
    }

    /// Past the cap the oldest cached events go (appendEventsToCacheLocked): the reader gets what the socket held, then the newest MAX_CACHE_EVENTS, still in order.
    #[test]
    fn cache_past_its_cap_drops_the_oldest() {
        let ch = Arc::new(Channel::open().unwrap());
        let rx = ch.take_receive().unwrap();
        let n = (MAX_CACHE_EVENTS + 100) as i64;
        for ts in 0..n {
            ch.send(&encode_event(1, TYPE_ACCELEROMETER, ts, &[0.0; 3]));
        }
        let got = drain_stamps(&rx, n as usize);
        assert!(got.windows(2).all(|w| w[1] > w[0]), "in order");
        let tail: Vec<i64> = (n - MAX_CACHE_EVENTS as i64..n).collect();
        assert!(got.ends_with(&tail), "the newest cap-full arrive");
        let in_socket = got.len() - MAX_CACHE_EVENTS;
        assert!(
            in_socket > 0 && in_socket < 100,
            "the socket held a few: {in_socket}"
        );
        assert_eq!(
            &got[..in_socket],
            &(0..in_socket as i64).collect::<Vec<_>>()[..]
        );
    }

    /// The kernel's one open fd per IIO node: a stream opened while another still lives is the polled tier (node-busy), and a live one frees the node when it drops. Its `next` waits its whole timeout (a slow device), returns a sample and reports it entered.
    struct Exclusive {
        held: Arc<AtomicBool>,
        /// The tier of each stream opened, in order.
        opened: Mutex<Vec<Tier>>,
        entered: Mutex<std::sync::mpsc::Sender<()>>,
    }

    struct ExclusiveStream {
        tier: Tier,
        /// The node's flag when this stream holds it.
        held: Option<Arc<AtomicBool>>,
        entered: std::sync::mpsc::Sender<()>,
    }

    impl Drop for ExclusiveStream {
        fn drop(&mut self) {
            if let Some(held) = &self.held {
                held.store(false, Ordering::SeqCst);
            }
        }
    }

    impl SampleStream for ExclusiveStream {
        fn tier(&self) -> Tier {
            self.tier
        }
        fn ts_fallbacks(&self) -> u64 {
            0
        }
        fn next(&mut self, timeout: Duration) -> Result<Option<Sample>, SensorError> {
            let _ = self.entered.send(());
            std::thread::sleep(timeout);
            Ok(Some(Sample {
                boottime_ns: boottime_ns(),
                values: [0.0; 3],
            }))
        }
    }

    impl Sensors for Exclusive {
        fn accelerometers(&self) -> Vec<Accelerometer> {
            Fixed.accelerometers()
        }
        fn open(&self, _: &str) -> Result<Box<dyn SampleStream>, SensorError> {
            let busy = self.held.swap(true, Ordering::SeqCst);
            let tier = if busy {
                Tier::Polled(atl_platform_host::Fallback::NodeBusy)
            } else {
                Tier::Buffered
            };
            self.opened.lock().unwrap().push(tier);
            Ok(Box::new(ExclusiveStream {
                tier,
                held: (!busy).then(|| Arc::clone(&self.held)),
                entered: self.entered.lock().unwrap().clone(),
            }))
        }
    }

    fn exclusive() -> (Arc<Exclusive>, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let source = Arc::new(Exclusive {
            held: Arc::new(AtomicBool::new(false)),
            opened: Mutex::new(Vec::new()),
            entered: Mutex::new(tx),
        });
        (source, rx)
    }

    /// An app that pauses and resumes (the activity's onPause -> onResume) disables and enables its listener back to back: the second stream must get the node, not find the first one still holding it and stay polled (node-busy: 2-3 samples/s instead of the device's rate) for its whole life.
    #[test]
    fn a_quick_re_enable_gets_the_node_the_stopped_stream_held() {
        let (source, entered) = exclusive();
        let hub = SensorHub::new(source.clone(), None, None);
        let ch = Arc::new(Channel::open().unwrap());
        let period_ns = 100_000_000;
        assert_eq!(hub.enable(1, &ch, 1, period_ns), OK);
        // the first stream is inside `next`, holding the node for its whole pause
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(source.held.load(Ordering::SeqCst));
        assert_eq!(hub.disable(1, 1), OK);
        assert!(
            !source.held.load(Ordering::SeqCst),
            "disable returns with the stream closed"
        );
        while entered.try_recv().is_ok() {}
        assert_eq!(hub.enable(1, &ch, 1, period_ns), OK);
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            *source.opened.lock().unwrap(),
            [Tier::Buffered, Tier::Buffered]
        );
        hub.drop_connection(1);
        assert!(!source.held.load(Ordering::SeqCst));
    }

    /// The thread that stopped itself (its channel is dead: the client closed it without a disable) also frees the node before the next start opens, and that stop does not wait on the joiner of the worker.
    #[test]
    fn a_start_after_a_dead_channel_stop_gets_the_node() {
        let (source, entered) = exclusive();
        let hub = SensorHub::new(source.clone(), None, None);
        let ch = Arc::new(Channel::open().unwrap());
        assert_eq!(hub.enable(1, &ch, 1, 20_000_000), OK);
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        // the poll thread sees the flag at its next send and takes the connection off itself
        ch.dead.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !hub.enabled(1).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(hub.enabled(1).is_empty(), "the poll thread dropped it");
        // one signal per `next`: the first stream may have sent several, only the fresh stream's may count below
        while entered.try_recv().is_ok() {}
        let fresh = Arc::new(Channel::open().unwrap());
        assert_eq!(hub.enable(2, &fresh, 1, 20_000_000), OK);
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            *source.opened.lock().unwrap(),
            [Tier::Buffered, Tier::Buffered]
        );
        hub.drop_connection(2);
    }

    #[test]
    fn clamp_raises_to_min_delay() {
        let hub = SensorHub::new(Arc::new(Fixed), None, None);
        let s = &hub.sensor_list()[0];
        assert_eq!(SensorHub::clamp(s, 1), 5_000_000);
        assert_eq!(SensorHub::clamp(s, 20_000_000), 20_000_000);
    }

    /// The diag rate: fresh samples over the window only, rounded to per second, then a new window.
    #[test]
    fn rate_meter_reports_fresh_samples_per_second() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut m = RateMeter::new(t0);
        // polled: one sample per 330 ms; a repeat (not fresh) is not counted
        assert_eq!(m.tick(at(330), true), None);
        assert_eq!(m.tick(at(500), false), None);
        assert_eq!(m.tick(at(660), true), None);
        assert_eq!(m.tick(at(990), true), None);
        assert_eq!(m.tick(at(1320), true), Some(3));
        // the window restarted at 1320: 10 samples in the next second
        for i in 1..10 {
            assert_eq!(m.tick(at(1320 + 100 * i), true), None);
        }
        assert_eq!(m.tick(at(2320), true), Some(10));
        // a stalled stream still reports, as 0
        assert_eq!(m.tick(at(3400), false), Some(0));
    }
}
