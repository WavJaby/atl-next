// SPDX-License-Identifier: AGPL-3.0-or-later
//! Key tilt (atld `--tilt-keys auto|on|off`, delivered as `ro.atl.tilt` only when the key tilt is the run's accelerometer: `on`, or `auto` on a host without a real one; `on` wins over a real one), held Left / Right (or A / D) tilt the device for accelerometer games. The keys still go to the app; the tilt is injected as accelerometer data through AOSP's own path
//! (sensorservice HAL bypass data injection, atl-services sensor_wire `Injector`), never a channel of ours.
//! * Angle: a held key moves it towards +-max at max/ramp per ms, release (or both keys) back to level at the same rate. Left = left edge down = theta > 0.
//! * Values (Android device frame, SensorEvent docs: x right, y up, z out of the screen; a device at rest reads +g against gravity): screen frame x = g sin theta, y = 0, z = g cos theta, so left edge down gives x > 0 (the up direction leans to +x).
//!   Rotated into the device frame by the display rotation (SensorManager.remapCoordinateSystem's inverse: ROTATION_90 -> device (x, y) = (-sy, sx)).
//! * Focus: any change (a window of this process gains or loses it) releases the keys and levels the device at once. Only a process with a focused window injects, so two apps' composers never interleave events (injected events go to every app).
//! * The service decides whether injection runs at all (the services start without it unless atld asked); a process whose service says no logs it once and injects nothing.
//! * Work: the injector sends only a changed reading (a ramping or held angle every [`TiltConfig::period_ms`], a level one at a focus change) and sleeps otherwise ([`Tilt::next_wake`], [`drive`]). The repeating at an apps sampling period is the sensor services, per registration (atl-services sensor.rs: the injected sensor is polled while enabled, at the asked period), so an app with no accelerometer listener costs no periodic work here.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use atl_services_types::compositor_registry::TiltConfig;

/// SensorManager.GRAVITY_EARTH.
const GRAVITY: f32 = 9.806_65;
/// KeyEvent.KEYCODE_DPAD_LEFT / _RIGHT / _A / _D: the keys that tilt (arrows, and the WASD side keys).
const KEYCODE_DPAD_LEFT: i32 = 21;
const KEYCODE_DPAD_RIGHT: i32 = 22;
const KEYCODE_A: i32 = 29;
const KEYCODE_D: i32 = 32;

/// Which way a key tilts: +1 left edge down, -1 right edge down.
fn direction(key_code: i32) -> Option<f32> {
    match key_code {
        KEYCODE_DPAD_LEFT | KEYCODE_A => Some(1.0),
        KEYCODE_DPAD_RIGHT | KEYCODE_D => Some(-1.0),
        _ => None,
    }
}

/// The tilt state: held tilt keys, the angle, whether this process has a focused window.
#[derive(Debug)]
pub struct Tilt {
    config: TiltConfig,
    /// Held tilt keycodes.
    held: Vec<i32>,
    theta_deg: f32,
    focused: bool,
    /// A window of this process had focus once: ends the probe ([`TiltConfig::probe_unfocused`]).
    was_focused: bool,
    /// A level reading is owed after a focus change: the service holds the last injected reading for every app, so a window gaining focus overwrites what the previous holder (maybe another process) left, and one losing it is the last this process sends.
    owe_level: bool,
}

/// The probe's reading: the left edge straight down (90 deg), beyond any configured angle, so an app that receives it shows the focus check failed.
const PROBE: [f32; 3] = [GRAVITY, 0.0, 0.0];

impl Tilt {
    pub fn new(config: TiltConfig) -> Tilt {
        Tilt {
            config,
            held: Vec::new(),
            theta_deg: 0.0,
            focused: false,
            was_focused: false,
            owe_level: false,
        }
    }

    pub fn period(&self) -> Duration {
        Duration::from_millis(u64::from(self.config.period_ms))
    }

    /// A key the focused window got: tilt keys update the held set, others are ignored.
    pub fn key(&mut self, key_code: i32, down: bool) {
        if direction(key_code).is_none() {
            return;
        }
        self.held.retain(|k| *k != key_code);
        if down {
            self.held.push(key_code);
        }
    }

    /// The focus changed: keys released, level at once; `focused` = a window of this process has focus now. Owes the level reading unless this process neither had nor gets the focus.
    pub fn focus(&mut self, focused: bool) {
        self.held.clear();
        self.theta_deg = 0.0;
        self.owe_level = focused || self.focused;
        self.focused = focused;
        self.was_focused |= focused;
    }

    /// The angle now, degrees; positive: the left edge down.
    pub fn angle_deg(&self) -> f32 {
        self.theta_deg
    }

    /// The angle the held keys aim at: one direction's keys -> +-max, none or both -> level.
    fn target(&self) -> f32 {
        let sum: f32 = self.held.iter().filter_map(|k| direction(*k)).sum();
        sum.signum() * if sum == 0.0 { 0.0 } else { self.config.max_deg }
    }

    /// Whether a step is due every [`Tilt::period`]: the angle moves or is held off level (the device rotation can still change its reading), a level reading is owed, or the unfocused probe runs. None = idle: nothing to inject until a key or focus change.
    pub fn next_wake(&self) -> Option<Duration> {
        let probing = self.config.probe_unfocused && !self.was_focused;
        let tilting = self.focused && (self.theta_deg != 0.0 || self.target() != 0.0);
        (probing || self.owe_level || tilting).then(|| self.period())
    }

    /// Advances the angle by `dt`; the values to inject, None when this process injects nothing now. Before the first focus with the probe on: [`PROBE`], every step.
    pub fn step(&mut self, dt: Duration, rotation: i32) -> Option<[f32; 3]> {
        if self.config.probe_unfocused && !self.was_focused {
            return Some(PROBE);
        }
        if !self.focused {
            return std::mem::take(&mut self.owe_level).then(|| self.values(rotation));
        }
        self.owe_level = false;
        let target = self.target();
        let rate = if self.config.ramp_ms == 0 {
            f32::INFINITY
        } else {
            self.config.max_deg / self.config.ramp_ms as f32
        };
        let max_move = rate * dt.as_secs_f32() * 1000.0;
        let d = target - self.theta_deg;
        self.theta_deg += d.clamp(-max_move, max_move);
        Some(self.values(rotation))
    }

    /// The accelerometer reading at the current angle, device frame for `rotation` (Surface.ROTATION_*).
    pub fn values(&self, rotation: i32) -> [f32; 3] {
        let t = self.theta_deg.to_radians();
        let (sx, sy, z) = (GRAVITY * t.sin(), 0.0, GRAVITY * t.cos());
        let (x, y) = match rotation.rem_euclid(4) {
            1 => (-sy, sx),
            2 => (-sx, -sy),
            3 => (sy, -sx),
            _ => (sx, sy),
        };
        [x, y, z]
    }
}

/// The tilt shared by the input thread (keys, focus: [`SharedTilt::update`]) and the injector thread ([`drive`]), with the wake the injector sleeps on while the tilt is idle.
pub struct SharedTilt {
    state: Mutex<Tilt>,
    changed: Condvar,
    /// Test only: the injector's turns, to show an idle tilt takes none.
    #[cfg(test)]
    turns: std::sync::atomic::AtomicU64,
}

impl SharedTilt {
    pub fn new(config: TiltConfig) -> SharedTilt {
        SharedTilt {
            state: Mutex::new(Tilt::new(config)),
            changed: Condvar::new(),
            #[cfg(test)]
            turns: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Tilt> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`Tilt::angle_deg`] now.
    pub fn angle_deg(&self) -> f32 {
        self.lock().angle_deg()
    }

    /// Runs `f` on the tilt; wakes the injector only when it turned from idle to due (an active injector re-reads the state at its next step).
    pub fn update(&self, f: impl FnOnce(&mut Tilt)) {
        let mut t = self.lock();
        let was_idle = t.next_wake().is_none();
        f(&mut t);
        if was_idle && t.next_wake().is_some() {
            self.changed.notify_one();
        }
    }
}

/// The injector's loop (never returns): sleeps while the tilt is idle, else steps it every [`Tilt::period`] at `rotation()` (the display's now) and hands each reading to `inject`. The wait is on [`SharedTilt`]'s wake, so an idle tilt costs no wakeups.
pub fn drive(tilt: &SharedTilt, rotation: impl Fn() -> i32, mut inject: impl FnMut([f32; 3])) -> ! {
    // when the tilt last stepped, or turned due from idle
    let mut last: Option<Instant> = None;
    loop {
        #[cfg(test)]
        tilt.turns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let state = tilt.lock();
        let Some(period) = state.next_wake() else {
            last = None;
            drop(tilt.changed.wait(state).unwrap_or_else(|e| e.into_inner()));
            continue;
        };
        let from = *last.get_or_insert_with(Instant::now);
        let left = (from + period).saturating_duration_since(Instant::now());
        if !left.is_zero() {
            drop(
                tilt.changed
                    .wait_timeout(state, left)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            continue;
        }
        drop(state);
        let rotation = rotation();
        let now = Instant::now();
        let values = tilt.lock().step(now - from, rotation);
        last = Some(now);
        if let Some(v) = values {
            inject(v);
        }
    }
}

/// The injector thread: connects as [`atl_services_wire::sensor::TILT_INJECTOR_PACKAGE`], then [`drive`]s the tilt into the service. Ends (logged) when the service is not in injection mode or the connection fails.
#[cfg(feature = "converter")]
pub fn spawn(
    tilt: std::sync::Arc<SharedTilt>,
    rotation: impl Fn() -> i32 + Send + 'static,
) -> Result<(), String> {
    use atl_services_wire::sensor_wire::Injector;
    let run = move || {
        let injector = match Injector::connect(atl_services_wire::sensor::TILT_INJECTOR_PACKAGE) {
            Ok(Some(i)) => i,
            Ok(None) => {
                tracing::info!("tilt: sensorservice not in injection mode, no tilt");
                return;
            }
            Err(e) => {
                tracing::warn!("tilt: {e}; no tilt");
                return;
            }
        };
        tracing::info!("tilt: injecting");
        drive(&tilt, rotation, |v| {
            let ts = atl_platform_ui::boottime_ns();
            if let Err(e) = injector.inject(ts, &v) {
                tracing::warn!("tilt: {e}");
            }
        })
    };
    std::thread::Builder::new()
        .name("atl-tilt".to_owned())
        .spawn(run)
        .map(|_| ())
        .map_err(|e| format!("tilt thread: {e}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn cfg() -> TiltConfig {
        TiltConfig {
            max_deg: 30.0,
            ramp_ms: 300,
            period_ms: 20,
            probe_unfocused: false,
        }
    }

    #[test]
    fn probe_injects_only_before_the_first_focus() {
        let mut t = Tilt::new(TiltConfig {
            probe_unfocused: true,
            ..cfg()
        });
        assert_eq!(t.step(MS(20), 0), Some(PROBE));
        t.focus(true);
        assert!(close(t.step(MS(20), 0).unwrap(), [0.0, 0.0, GRAVITY]));
        t.focus(false);
        assert!(close(t.step(MS(20), 0).unwrap(), [0.0, 0.0, GRAVITY]));
        assert_eq!(
            t.step(MS(20), 0),
            None,
            "after a focus: as without the probe"
        );
    }

    /// What a driver thread injected: each reading with its instant.
    type Sent = Arc<Mutex<Vec<([f32; 3], Instant)>>>;

    /// A driver thread over a fresh tilt.
    fn rig(config: TiltConfig) -> (Arc<SharedTilt>, Sent) {
        let tilt = Arc::new(SharedTilt::new(config));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (t, s) = (Arc::clone(&tilt), Arc::clone(&sent));
        std::thread::spawn(move || {
            drive(&t, || 0, |v| s.lock().unwrap().push((v, Instant::now())))
        });
        (tilt, sent)
    }

    fn turns(t: &SharedTilt) -> u64 {
        t.turns.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// No keys: the injector takes no turns and sends nothing, however long it runs (the app may have no accelerometer listener; the services replay at the listeners period is its own).
    #[test]
    fn an_idle_tilt_takes_no_wakeups_and_injects_nothing() {
        let (tilt, sent) = rig(cfg());
        std::thread::sleep(MS(100));
        assert_eq!(
            sent.lock().unwrap().len(),
            0,
            "unfocused, no probe: nothing"
        );
        let turns0 = turns(&tilt);
        // a focus gain owes one level reading, then the tilt is idle again
        tilt.update(|t| t.focus(true));
        std::thread::sleep(MS(100));
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(close(sent.lock().unwrap()[0].0, [0.0, 0.0, GRAVITY]));
        let (turns1, sent1) = (turns(&tilt), sent.lock().unwrap().len());
        assert!(
            turns1 > turns0 && turns1 - turns0 <= 4,
            "{turns0} -> {turns1}"
        );
        // a key the tilt ignores wakes nothing
        tilt.update(|t| t.key(62, true));
        std::thread::sleep(MS(400));
        assert_eq!(turns(&tilt), turns1, "wakeups while idle");
        assert_eq!(sent.lock().unwrap().len(), sent1);
    }

    /// A held key injects at the period while the angle moves or is held, and stops once released and level again.
    #[test]
    fn keys_inject_at_the_period_and_stop_at_level() {
        let (tilt, sent) = rig(TiltConfig {
            ramp_ms: 100,
            ..cfg()
        });
        tilt.update(|t| t.focus(true));
        std::thread::sleep(MS(60));
        tilt.update(|t| t.key(KEYCODE_DPAD_LEFT, true));
        std::thread::sleep(MS(500));
        let held: Vec<_> = sent.lock().unwrap().clone();
        // level at the focus, then ~25 steps in 500 ms: at least 20 ms apart (the period), none missing by half
        let steps: Vec<_> = held[1..].iter().collect();
        assert!((15..=26).contains(&steps.len()), "{} steps", steps.len());
        assert!(steps.windows(2).all(|w| w[1].1 - w[0].1 >= MS(18)));
        assert!(
            close(steps.last().unwrap().0, [4.903_325, 0.0, 8.492_829]),
            "held at max"
        );
        tilt.update(|t| t.key(KEYCODE_DPAD_LEFT, false));
        std::thread::sleep(MS(300));
        assert!(
            close(sent.lock().unwrap().last().unwrap().0, [0.0, 0.0, GRAVITY]),
            "back to level"
        );
        let (n, t0) = (sent.lock().unwrap().len(), turns(&tilt));
        std::thread::sleep(MS(300));
        assert_eq!(
            (sent.lock().unwrap().len(), turns(&tilt)),
            (n, t0),
            "level again: idle"
        );
    }

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
    }

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn held_left_ramps_to_max_and_back() {
        let mut t = Tilt::new(cfg());
        t.focus(true);
        assert!(close(t.step(MS(20), 0).unwrap(), [0.0, 0.0, GRAVITY]));
        t.key(KEYCODE_DPAD_LEFT, true);
        // half the ramp: 15 deg
        let half = t.step(MS(150), 0).unwrap();
        let s15 = 15f32.to_radians();
        assert!(
            close(half, [GRAVITY * s15.sin(), 0.0, GRAVITY * s15.cos()]),
            "{half:?}"
        );
        let full = t.step(MS(1000), 0).unwrap();
        // by hand: 9.80665 sin 30 = 4.903325, cos 30 * g = 8.492829
        assert!(close(full, [4.903_325, 0.0, 8.492_829]), "{full:?}");
        t.key(KEYCODE_DPAD_LEFT, false);
        assert!(close(t.step(MS(1000), 0).unwrap(), [0.0, 0.0, GRAVITY]));
    }

    #[test]
    fn right_and_d_tilt_the_other_way_both_cancel_others_ignored() {
        let mut t = Tilt::new(cfg());
        t.focus(true);
        t.key(KEYCODE_D, true);
        assert!(t.step(MS(1000), 0).unwrap()[0] < -4.9);
        t.key(KEYCODE_A, true);
        assert!(close(t.step(MS(1000), 0).unwrap(), [0.0, 0.0, GRAVITY]));
        t.key(KEYCODE_A, false);
        t.key(KEYCODE_D, false);
        // KEYCODE_SPACE
        t.key(62, true);
        assert!(close(t.step(MS(1000), 0).unwrap(), [0.0, 0.0, GRAVITY]));
    }

    #[test]
    fn focus_change_levels_and_unfocused_sends_one_level_event() {
        let mut t = Tilt::new(cfg());
        assert_eq!(t.step(MS(20), 0), None, "no focus yet: nothing");
        t.focus(true);
        t.key(KEYCODE_DPAD_LEFT, true);
        t.step(MS(1000), 0);
        t.focus(false);
        assert!(close(t.step(MS(20), 0).unwrap(), [0.0, 0.0, GRAVITY]));
        assert_eq!(t.step(MS(20), 0), None);
        t.focus(true);
        assert!(
            close(t.step(MS(20), 0).unwrap(), [0.0, 0.0, GRAVITY]),
            "the key was released by the change"
        );
    }

    #[test]
    fn next_wake_is_due_only_while_something_is_to_inject() {
        let mut t = Tilt::new(cfg());
        assert_eq!(t.next_wake(), None, "unfocused, nothing owed");
        t.focus(true);
        assert_eq!(
            t.next_wake(),
            Some(MS(20)),
            "the focus owes a level reading"
        );
        t.step(MS(20), 0);
        assert_eq!(t.next_wake(), None, "level, no keys");
        t.key(KEYCODE_DPAD_LEFT, true);
        assert_eq!(t.next_wake(), Some(MS(20)));
        t.step(MS(1000), 0);
        assert_eq!(
            t.next_wake(),
            Some(MS(20)),
            "held at max: the rotation can still change the reading"
        );
        t.key(KEYCODE_DPAD_LEFT, false);
        t.step(MS(1000), 0);
        assert_eq!(t.next_wake(), None, "level again");
        t.key(KEYCODE_A, true);
        t.key(KEYCODE_D, true);
        assert_eq!(t.next_wake(), None, "both cancel");
        t.focus(false);
        assert_eq!(
            t.next_wake(),
            Some(MS(20)),
            "the loss owes one level reading"
        );
        t.step(MS(20), 0);
        assert_eq!(t.next_wake(), None);
        let probe = Tilt::new(TiltConfig {
            probe_unfocused: true,
            ..cfg()
        });
        assert_eq!(
            probe.next_wake(),
            Some(MS(20)),
            "the probe runs until the first focus"
        );
    }

    #[test]
    fn rotation_maps_screen_x_into_the_device_frame() {
        let mut t = Tilt::new(TiltConfig {
            ramp_ms: 0,
            ..cfg()
        });
        t.focus(true);
        t.key(KEYCODE_DPAD_LEFT, true);
        let s = t.step(MS(20), 0).unwrap()[0];
        assert!(close(t.values(1), [0.0, s, t.values(0)[2]]));
        assert!(close(t.values(2), [-s, 0.0, t.values(0)[2]]));
        assert!(close(t.values(3), [0.0, -s, t.values(0)[2]]));
    }

    /// Output transform 180: Left held, a listener that ignores the display rotation reads the left edge down (x > 0), and Display.getRotation() is 0.
    #[test]
    fn a_half_turned_output_tilts_the_same_way() {
        use atl_services_types::display_model::DisplayModel;
        for quarter_turns in [0, 2] {
            let display = DisplayModel::from_monitor(1920, 1080, None, 1.0, quarter_turns, None);
            let mut t = Tilt::new(TiltConfig {
                ramp_ms: 0,
                ..cfg()
            });
            t.focus(true);
            t.key(KEYCODE_DPAD_LEFT, true);
            let x = t.step(MS(20), display.rotation).unwrap()[0];
            assert!(x > 0.0, "{quarter_turns}: {x}");
            assert_eq!(display.rotation, 0);
        }
    }
}
