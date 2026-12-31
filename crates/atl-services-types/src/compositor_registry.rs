// SPDX-License-Identifier: AGPL-3.0-or-later
//! The compositor registry (M3 slice 4, plan C3 "Amended 2026-11-04"): how an app process's in-process SurfaceFlinger tells the system process about its UI agent (ui_agent.rs) and its window.
//! The app process serves its service objects under AOSP's names to its own lookups (atl-service-view), so libgui finds them unchanged. REGISTER hands the registry its compositor too, and GET_COMPOSER gives it to the shell and system uids (the harness's capture, screencap.rs), as AOSP's SurfaceFlinger serves capture to READ_FRAME_BUFFER holders.
//! The registry keys what it holds by the caller's uid, taken from the transaction. Processes of one uid trust each other (one app); a restarted process re-registers and replaces the dead entry.
//!
//! This module is the protocol (names, codes, properties): plain Rust, shared by the app side (atl-composer) and the registry service (`registry_service`, feature `converter`).

/// The registry's name in servicemanager.
pub const SERVICE: &str = "atl.compositor_registry";
/// Its interface descriptor.
pub const DESCRIPTOR: &str = "atl.ICompositorRegistry";
/// `IBinder.FIRST_CALL_TRANSACTION`: the app's UI agent binder, then its compositor (`android.gui.ISurfaceComposer`); reply: a status only.
pub const REGISTER: u32 = 1;
/// The transaction a UI-mode app process sends when its window's content size changes: the Task's number (the one TASK_INFO answered), then width and height (i32, physical pixels). The caller's uid must own that Task (tasks.rs). After a certain TASK_INFO the process's first activity launch waits for this: the window sends its first size as soon as it has one, or 0 x 0 when it will have none. Reply: the size the Task keeps whatever its window's (size compat: the app draws at it and the window scales it), width then height (i32), 0 x 0 for a Task that takes its window's.
pub const SET_BOUNDS: u32 = 2;
/// The transaction a UI-mode app process sends with the monitor its window is on: at its first entry and at each change (another monitor, or its scale or mode). The monitor is a String16 in the
/// `WxH@hz,dpi,rotation` form (display_model.rs `DisplayModel::to_arg`). The caller's uid must own a Task (an app with a window). Reply: the display the services answer with, in the same form.
pub const REPORT_MONITOR: u32 = 3;
/// The transaction a UI-mode app process sends at its compositor's start, before any Java runs: no arguments. Reply: the size its window opens at, width then height (i32, physical pixels), the dpi that size is expressed in (i32, the display's, read with the size), then the package of its Task (String), then the Task's number (i32, tasks.rs TaskId::raw: the window's Task from its birth, named in its SET_BOUNDS and in the UI agent's per-window calls). The Task is its launch's (tasks.rs); the size is that activity's initial bounds (desktop_bounds.rs). The package is the window's app id (atl-composer ui_window). The caller's pid names the process. After the Task's number: whether that display is certain (bool), that is, no window can report another configuration (tasks.rs `display_certain`).
/// A process with no Task (started for a provider, service or receiver) gets 0 x 0, dpi 0, an empty package, Task 0 and false and opens no window: AOSP shows none for it, and a second toplevel takes the desktop's focus from the app's.
/// The reply ends with the presence of a [`Splash`] (bool). When present: background ARGB and icon size in dp (i32 each), and the optional icon PNG (byte[]).
pub const TASK_INFO: u32 = 4;
/// The transaction the shell (AID_SHELL 2000) or system (AID_SYSTEM 1000) uid sends to read an app's display: the app's package (String). Reply: the AOSP exception header (ok, or SECURITY for any other caller: AOSP's SecurityException, as captureDisplay needs READ_FRAME_BUFFER, which only those uids hold here), then the compositor binder of the newest UI-mode launch of that package, or null when there is none.
pub const GET_COMPOSER: u32 = 5;
/// The transaction a UI-mode app process sends when the desktop asks to close its window: the Task's number (i32). The Shell's removeTask (WindowContainerTransaction.removeTask). The caller's uid must own that Task, as for [`SET_BOUNDS`]. Reply: a status only.
pub const REMOVE_TASK: u32 = 6;
/// The transaction an app process's compositor sends for an input device's key map, for the dispatcher's fallback keys (InputDispatcher / InputManagerService.dispatchUnhandledKey): the device id (i32). Reply: the map in Parcel form (byte[], atl-libinput `KeyCharacterMap::parcel_bytes`), the same bytes the input service puts in that device's InputDevice, so one owner serves one map; empty for an unknown device. Any caller: the maps are what every app reads through getInputDevice.
/// Not getInputDevice itself: libinput's Parcel form of a map carries no length, so the Rust InputDevice codec cannot read a reply holding a map other than the one it was set up with.
pub const KEY_MAP: u32 = 7;
/// The transaction every app process's compositor sends at its start, before the compositor is made (any process mode): no arguments. Reply: the display the services answer with now, a String16 in the
/// `WxH@hz,dpi,rotation` form (display_model.rs `DisplayModel::to_arg`), as [`REPORT_MONITOR`]'s reply: one owner, so a process started after a monitor change starts on the changed display. Any caller.
pub const GET_DISPLAY: u32 = 8;
/// The transaction a UI-mode app process sends to answer the UI agent's EXPORT_TASK: the Task's number (i32), then the xdg-foreign handle of that Task's window (nullable String16; null: the desktop gave none, the window is not mapped, or it is gone).
/// The caller's pid must be the Task's host process (tasks.rs). Reply: a status only. The services then open the Task in each process that shows it for the host (OPEN_TASK, the handle as its parent), or with none: an unparented window, counted.
pub const TASK_HANDLE: u32 = 9;
/// The transaction a compositor's debug overlay sends once per refresh while shown: no arguments. Reply: the services' sensors as [`encode_sensor_status`] writes them (String16). Any caller: what an app reads through SensorManager, plus the rate and period of the session's use.
pub const SENSOR_STATUS: u32 = 10;
/// The transaction a compositor's debug overlay sends once per refresh while shown: no arguments. Reply: the run's use as the caller's app sees it, a [`crate::usage::Report`] as JSON (String16), `null` before atld's first reading. The caller's pid names the app.
/// Any caller: the registry cannot know whether an overlay is shown; atld reads only when asked.
pub const USAGE: u32 = 11;
/// The system property holding the headless pointer script (atld `--headless-pointer`, parsed by atl-composer `input::parse_script`), delivered to the app with its other environment. Unset: no input thread; the window handoff still works.
pub const POINTER_PROPERTY: &str = "ro.atl.headless.pointer";
/// The system property selecting an app process's UI mode (atld `--ui`): `gtk` presents the compositor's scenes into a GTK window of the process, on its main thread (atl-app-launcher lib.rs `start_ui`, atl-composer). Unset: headless.
pub const UI_PROPERTY: &str = "ro.atl.ui";
/// The system property holding the desktop input adaptations ([`DesktopInput::to_arg`]), read by atl-composer's input. Unset: none, exact AOSP input.
pub const DESKTOP_INPUT_PROPERTY: &str = "ro.atl.desktop-input";
/// The system property holding the debug overlay setting ([`OverlayMode`]), read by atl-composer's overlay. Unset: off.
pub const OVERLAY_PROPERTY: &str = "ro.atl.overlay";

/// One listed sensor of the session's sensor service, as SENSOR_STATUS answers it: all apps together.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SensorStatus {
    pub name: String,
    /// [`AccelerometerSource::Real`] (a host device) or [`AccelerometerSource::Keys`] (injected).
    pub source: AccelerometerSource,
    /// How a host device is read; None while it is off, and for an injected one.
    pub tier: Option<String>,
    /// Fresh samples the source delivered per second, last closed window; None while off or before the first closes.
    pub rate_per_s: Option<u64>,
    /// The shortest period asked of it; None while off.
    pub asked_period_ns: Option<i64>,
    /// Connections that enabled it.
    pub clients: u32,
}

/// SENSOR_STATUS's reply: a JSON array.
pub fn encode_sensor_status(sensors: &[SensorStatus]) -> Result<String, String> {
    serde_json::to_string(sensors).map_err(|e| e.to_string())
}

/// [`encode_sensor_status`]'s form.
pub fn decode_sensor_status(s: &str) -> Result<Vec<SensorStatus>, String> {
    serde_json::from_str(s).map_err(|e| format!("sensor status: {e}"))
}

/// Content resolved from the launch activity's theme. Both colors are Android color ints (ARGB).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Splash {
    /// The window background.
    pub background: u32,
    /// The bounds of the icon in density-independent pixels.
    pub icon_dp: i32,
    /// The icon as a square PNG, its background shape drawn in; absent if it could not be rendered in the installer.
    pub icon: Option<Vec<u8>>,
}

/// Desktop input adaptations: what a desktop lacks that a phone has, emulated with what it has. Each is a switch; off is exact AOSP behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DesktopInput {
    /// The left mouse button is one finger: its down / move / up reach the app as a touchscreen's (atl-composer `input::touch::MouseFinger`). AOSP has none (CursorInputMapper sends SOURCE_MOUSE), and touch-only games ignore the mouse.
    pub mouse_touch: bool,
    /// Esc -> Back: the physical keyboard's map is Generic.kcm combined with ATL's overlay (atl-services `input::ESC_BACK_OVERLAY`), so an unhandled Esc falls back to BACK (KeyCharacterMap.getFallbackAction). Pinned AOSP Generic.kcm has ESCAPE `base: none`. Served by the input service, which takes it from atld's `--desktop-input`.
    pub esc_back: bool,
    /// The key tilt; None: off.
    pub tilt: Option<TiltConfig>,
}

impl DesktopInput {
    /// `;`-separated: `mouse-touch`, `esc-back`, `tilt=` + [`TiltConfig::to_arg`]; `none` when every adaptation is off.
    pub fn to_arg(&self) -> String {
        let mut parts = Vec::new();
        if self.mouse_touch {
            parts.push("mouse-touch".to_owned());
        }
        if self.esc_back {
            parts.push("esc-back".to_owned());
        }
        if let Some(t) = &self.tilt {
            parts.push(format!("tilt={}", t.to_arg()));
        }
        if parts.is_empty() {
            "none".to_owned()
        } else {
            parts.join(";")
        }
    }

    /// [`DesktopInput::to_arg`]'s form; each adaptation at most once.
    pub fn parse_arg(s: &str) -> Result<DesktopInput, String> {
        let mut d = DesktopInput::default();
        if s == "none" {
            return Ok(d);
        }
        for part in s.split(';') {
            match part.split_once('=') {
                None if part == "mouse-touch" && !d.mouse_touch => d.mouse_touch = true,
                None if part == "esc-back" && !d.esc_back => d.esc_back = true,
                Some(("tilt", arg)) if d.tilt.is_none() => {
                    d.tilt = Some(TiltConfig::parse_arg(arg)?)
                }
                _ => {
                    return Err(format!(
                        "{s}: `{part}` is not mouse-touch, esc-back or tilt=<arg>, once each, or none"
                    ));
                }
            }
        }
        Ok(d)
    }
}

/// The key tilt: the arrow / A-D keys tilt the device for accelerometer games (sensor data injection, atl-composer `tilt`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TiltConfig {
    /// The angle a held key reaches, degrees.
    pub max_deg: f32,
    /// How long a held key takes from level to `max_deg`, and a released one back, ms.
    pub ramp_ms: u32,
    /// The injector's step period while the angle moves or is held, ms (idle: no steps; an app's own sampling period is the sensor service's).
    pub period_ms: u32,
    /// Test only (atld `--tilt-probe-unfocused`): while no window of the process has focus, inject the 90 deg probe reading anyway, the misbehaving injector the services' focus check must refuse.
    pub probe_unfocused: bool,
}

impl Default for TiltConfig {
    /// 30 deg: x = g sin 30 = g/2, a firm tilt below a game's own clamp; 250 ms: a wrist's quick tilt; 20 ms: SENSOR_DELAY_GAME (SensorManager.getDelay), what games register with.
    fn default() -> Self {
        TiltConfig {
            max_deg: 30.0,
            ramp_ms: 250,
            period_ms: 20,
            probe_unfocused: false,
        }
    }
}

impl TiltConfig {
    /// `max_deg,ramp_ms,period_ms`, then `,probe` when [`TiltConfig::probe_unfocused`].
    pub fn to_arg(&self) -> String {
        let probe = if self.probe_unfocused { ",probe" } else { "" };
        format!(
            "{},{},{}{probe}",
            self.max_deg, self.ramp_ms, self.period_ms
        )
    }

    /// [`TiltConfig::to_arg`]'s form; the angle in (0, 90], the period > 0.
    pub fn parse_arg(s: &str) -> Result<TiltConfig, String> {
        let bad =
            || format!("{s}: not max_deg,ramp_ms,period_ms[,probe] (angle in (0, 90], period > 0)");
        let mut it = s.split(',');
        let (Some(a), Some(r), Some(p), probe, None) =
            (it.next(), it.next(), it.next(), it.next(), it.next())
        else {
            return Err(bad());
        };
        let c = TiltConfig {
            max_deg: a.parse().map_err(|_| bad())?,
            ramp_ms: r.parse().map_err(|_| bad())?,
            period_ms: p.parse().map_err(|_| bad())?,
            probe_unfocused: match probe {
                None => false,
                Some("probe") => true,
                Some(_) => return Err(bad()),
            },
        };
        if !(c.max_deg > 0.0 && c.max_deg <= 90.0) || c.period_ms == 0 {
            return Err(bad());
        }
        Ok(c)
    }
}

/// The key tilt setting (atld `--tilt-keys`, passed on by `atl run` and the harness): the desktop adaptation's switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TiltKeys {
    /// The default: the host's real accelerometer when it has one, the key tilt only without.
    #[default]
    Auto,
    /// The key tilt always, also while the host lists a real accelerometer (the injected one then replaces it).
    On,
    /// Exact AOSP: no emulation, the real accelerometers as the host lists them (none: no sensor).
    Off,
}

impl TiltKeys {
    /// The setting's values, in help order.
    pub const VALUES: &'static str = "auto|on|off";

    /// The one decision of which accelerometer apps get, from the setting and whether the host lists a real one: everything that depends on it (the injection, the tilt property, the declared hardware feature) reads this.
    pub fn source(self, real_present: bool) -> AccelerometerSource {
        match (self, real_present) {
            (TiltKeys::On, _) | (TiltKeys::Auto, false) => AccelerometerSource::Keys,
            (_, true) => AccelerometerSource::Real,
            (TiltKeys::Off, false) => AccelerometerSource::None,
        }
    }
}

impl std::str::FromStr for TiltKeys {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(TiltKeys::Auto),
            "on" => Ok(TiltKeys::On),
            "off" => Ok(TiltKeys::Off),
            _ => Err(format!(
                "{s:?}: the key tilt is {} (not true / false)",
                TiltKeys::VALUES
            )),
        }
    }
}

/// The setting's value as [`FromStr`](std::str::FromStr) reads it.
impl std::fmt::Display for TiltKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TiltKeys::Auto => "auto",
            TiltKeys::On => "on",
            TiltKeys::Off => "off",
        })
    }
}

/// The debug overlay setting (atld `--debug-overlay`, passed on by `atl run`): a floating window of fps, render size and scale, drawn outside the app's surfaces (atl-composer `overlay`).
/// `on` shows it from the window's start; `off` (default) starts hidden. The chord (Right Shift + F12) toggles it in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMode {
    /// The default: hidden until the chord shows it.
    #[default]
    Off,
    /// Shown from the window's start.
    On,
}

impl OverlayMode {
    /// The setting's values, in help order.
    pub const VALUES: &'static str = "off|on";
}

impl std::str::FromStr for OverlayMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(OverlayMode::Off),
            "on" => Ok(OverlayMode::On),
            _ => Err(format!(
                "{s:?}: the debug overlay is {} (not true / false)",
                OverlayMode::VALUES
            )),
        }
    }
}

/// The setting's value as [`FromStr`](std::str::FromStr) reads it.
impl std::fmt::Display for OverlayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OverlayMode::Off => "off",
            OverlayMode::On => "on",
        })
    }
}

/// Which accelerometer the apps of a run get ([`TiltKeys::source`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccelerometerSource {
    /// The host's own accelerometers, as AOSP lists them.
    Real,
    /// The one the key tilt injects (a real one, if listed, is replaced).
    Keys,
    /// No accelerometer: none listed by the host, no key tilt.
    None,
}

/// AOSP's service names, libgui's lookups (SurfaceComposerClient.cpp ComposerService / ComposerServiceAIDL), served in-process.
pub const SURFACE_FLINGER: &str = "SurfaceFlinger";
pub const SURFACE_FLINGER_AIDL: &str = "SurfaceFlingerAIDL";

#[cfg(test)]
mod tests {
    use super::*;

    /// Every combination survives the property round trip; a repeated or unknown part is refused.
    #[test]
    fn desktop_input_round_trips() {
        let tilt = Some(TiltConfig::default());
        for esc_back in [false, true] {
            for (mouse_touch, tilt) in [(false, None), (true, None), (false, tilt), (true, tilt)] {
                let d = DesktopInput {
                    mouse_touch,
                    esc_back,
                    tilt,
                };
                assert_eq!(DesktopInput::parse_arg(&d.to_arg()), Ok(d));
            }
        }
        assert_eq!(DesktopInput::default().to_arg(), "none");
        assert!(DesktopInput::parse_arg("mouse-touch;mouse-touch").is_err());
        assert!(DesktopInput::parse_arg("esc-back;esc-back").is_err());
        assert!(DesktopInput::parse_arg("hover").is_err());
    }

    /// The three settings x a real accelerometer listed or not: the source, and the setting's words round trip (the old `true` / `false` are refused).
    #[test]
    fn tilt_keys_pick_the_accelerometer() {
        use AccelerometerSource::{Keys, None as NoSensor, Real};
        for (mode, real, want) in [
            (TiltKeys::Auto, false, Keys),
            (TiltKeys::Auto, true, Real),
            (TiltKeys::On, false, Keys),
            (TiltKeys::On, true, Keys),
            (TiltKeys::Off, false, NoSensor),
            (TiltKeys::Off, true, Real),
        ] {
            assert_eq!(mode.source(real), want, "{mode} real={real}");
            assert_eq!(mode.to_string().parse(), Ok(mode));
        }
        assert_eq!(TiltKeys::default(), TiltKeys::Auto);
        for bad in ["true", "false", "", "Auto"] {
            assert!(bad.parse::<TiltKeys>().is_err(), "{bad:?}");
        }
    }

    /// SENSOR_STATUS's reply: the wire text of one device in use and one injected sensor off, written out by hand, and back.
    #[test]
    fn sensor_status_encodes_and_decodes() {
        let sensors = vec![
            SensorStatus {
                name: "accel \"3d\"".to_owned(),
                source: AccelerometerSource::Real,
                tier: Some("buffered".to_owned()),
                rate_per_s: Some(10),
                asked_period_ns: Some(100_000_000),
                clients: 2,
            },
            SensorStatus {
                name: "injected".to_owned(),
                source: AccelerometerSource::Keys,
                tier: None,
                rate_per_s: None,
                asked_period_ns: None,
                clients: 0,
            },
        ];
        let wire = concat!(
            r#"[{"name":"accel \"3d\"","source":"real","tier":"buffered","rate_per_s":10,"asked_period_ns":100000000,"clients":2},"#,
            r#"{"name":"injected","source":"keys","tier":null,"rate_per_s":null,"asked_period_ns":null,"clients":0}]"#,
        );
        assert_eq!(encode_sensor_status(&sensors).as_deref(), Ok(wire));
        assert_eq!(decode_sensor_status(wire), Ok(sensors));
        assert_eq!(decode_sensor_status("[]"), Ok(Vec::new()));
        assert!(decode_sensor_status("").is_err());
    }

    /// The overlay setting's words round trip, default off; the old booleans are refused.
    #[test]
    fn overlay_mode_round_trips() {
        assert_eq!(OverlayMode::default(), OverlayMode::Off);
        assert_eq!("off".parse(), Ok(OverlayMode::Off));
        assert_eq!("on".parse(), Ok(OverlayMode::On));
        assert_eq!(OverlayMode::On.to_string(), "on");
        assert_eq!(OverlayMode::Off.to_string(), "off");
        for bad in ["true", "false", "", "ON"] {
            assert!(bad.parse::<OverlayMode>().is_err(), "{bad:?}");
        }
    }
}
