// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `input` service (Context.INPUT_SERVICE): the converter's IInputManager stub, serving the desktop's device list (ids: input_devices.rs): the virtual keyboard (id -1, KeyCharacterMap.VIRTUAL_KEYBOARD), the mouse, the physical keyboard, the touchscreen and the touchpad. Without this service InputManagerGlobal.getInstance() returns null and KeyCharacterMap.load NPEs at KeyCharacterMap.java:367 on the first options-panel prepare (PhoneWindow.java:843). KeyCharacterMap.load(deviceId) (:365-376) takes a device's native map from getInputDevice(deviceId): the virtual keyboard carries Virtual.kcm, the physical keyboard Generic.kcm (KeyMap::load's fallback for a keyboard with no own map; KeyEvent.getUnicodeChar of its keys reads it), both in Parcel form, loaded by AOSP's own libinput through atl-libinput (the environment supplies the files, rung 2). Devices without keys carry Virtual.kcm, as Android gives every device some map. Non-US layouts (AOSP overlay KCMs picked by the desktop's xkb layout) are not built: decided with the IME item. hasKeys answers from the key layout of the physical keyboard (Generic.kl, see [`keyboard_keys`]). Read and not kept: device change listeners (no hot-plug yet). Every other method stays counted and answered UNKNOWN_TRANSACTION (the trait default).

use atl_aidl::aidl::android::hardware::input::IInputManager::{
    BnInputManager, EnforcePermission, IInputManager,
};
use atl_parcelables::android::content::res::Configuration;
use atl_parcelables::android::view::{InputDevice, PointerIcon};
use atl_parcelables::codecs::android::view::InputDevice::set_key_character_map;
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};
use std::collections::BTreeSet;

use crate::packages::Permissions;
use crate::tasks::Tasks;
use crate::ui_agents::{AppProcess, UiAgents};
use atl_services_types::input_devices::{
    DEVICES, KEYBOARD, KEYBOARD_TYPE_ALPHABETIC, POINTER, SOURCE_TOUCHSCREEN, TOUCHPAD,
    TOUCHSCREEN, VIRTUAL_KEYBOARD,
};
use atl_services_wire::ui_agent::IUiAgent;
use std::sync::Arc;

/// The interface name counters use.
const INTERFACE: &str = "IInputManager";
/// Display.INVALID_DISPLAY: the Builder default, a device not tied to a display.
const INVALID_DISPLAY: i32 = -1;
/// PointerIcon.TYPE_ARROW (TYPE_DEFAULT): what a custom icon shows until the image cursor lands.
const TYPE_ARROW: i32 = 1000;
/// android/input.h AINPUT_SOURCE_CLASS_MASK.
const SOURCE_CLASS_MASK: i32 = 0xff;
/// linux/input-event-codes.h BTN_MISC: first button scan code.
const BTN_MISC: i32 = 0x100;

struct InputManager {
    permissions: Arc<Permissions>,
    devices: Vec<InputDevice>,
    /// The physical keyboard's keycodes ([`keyboard_keys`]).
    keys: BTreeSet<i32>,
    /// The app processes' UI agents: setPointerIcon goes to the calling process's.
    agents: Arc<UiAgents>,
    /// The windows' Tasks: setPointerIcon's input token names the window, so the Task whose window shows the icon.
    tasks: Arc<Tasks<SpIBinder>>,
}

impl Interface for InputManager {}

/// The desktop devices' key maps, each the Parcel form of a KeyCharacterMap (atl-libinput `KeyCharacterMap::parcel_bytes`): the one copy both getInputDevice and the compositor registry's KEY_MAP serve.
pub struct KeyMaps {
    /// Virtual.kcm: the virtual keyboard's, and every device without keys
    virtual_map: Vec<u8>,
    /// Generic.kcm (see [`keyboard_map`]): the physical keyboard's
    keyboard_map: Vec<u8>,
}

impl KeyMaps {
    /// `virtual_map` Virtual.kcm's Parcel form, `keyboard_map` Generic.kcm's. Fails when the keyboard's is not a Parcel-form blob (whole 32-bit words).
    pub fn new(virtual_map: Vec<u8>, keyboard_map: Vec<u8>) -> Result<KeyMaps, String> {
        if keyboard_map.is_empty() || !keyboard_map.len().is_multiple_of(4) {
            return Err("keyboard key map: not a non-empty multiple of 4 bytes".to_owned());
        }
        Ok(KeyMaps {
            virtual_map,
            keyboard_map,
        })
    }

    /// Device `device_id`'s map, as [`devices`] gives it; None for an id that is no device.
    pub fn of(&self, device_id: i32) -> Option<&[u8]> {
        match device_id {
            KEYBOARD => Some(&self.keyboard_map),
            VIRTUAL_KEYBOARD | POINTER | TOUCHSCREEN | TOUCHPAD => Some(&self.virtual_map),
            _ => None,
        }
    }
}

/// The keycodes a desktop keyboard has: what `layout` (AOSP Generic.kl) maps the scan codes below BTN_MISC to. Wayland exposes no key capabilities, and a PC keyboard must not claim gamepad
/// buttons (BTN_*, from 0x100), so the few keys above that range (some media keys) read as absent.
fn keyboard_keys(layout: &atl_libinput::KeyLayoutMap) -> BTreeSet<i32> {
    (0..BTN_MISC)
        .filter_map(|scan| layout.map_key(scan))
        .map(|(key_code, _)| key_code)
        .collect()
}

/// The desktop's devices with their key maps (see the module doc and [`KeyMaps::of`]).
fn devices(maps: &KeyMaps) -> Vec<InputDevice> {
    DEVICES
        .iter()
        .map(|d| InputDevice {
            id: d.id,
            name: Some(d.name.into()),
            descriptor: Some(d.descriptor.into()),
            sources: d.sources,
            keyboard_type: d.keyboard_type,
            // only the physical keyboard has its own map ([`KeyMaps::of`])
            key_character_map: maps.of(d.id).unwrap_or(&maps.virtual_map).to_vec(),
            generation: 1,
            usi_version_major: -1,
            usi_version_minor: -1,
            associated_display_id: INVALID_DISPLAY,
            enabled: true,
            ..InputDevice::default()
        })
        .collect()
}

/// Configuration.TOUCHSCREEN_NOTOUCH / _FINGER, KEYBOARD_NOKEYS / _QWERTY, NAVIGATION_NONAV, KEYBOARDHIDDEN_NO / HARDKEYBOARDHIDDEN_NO, NAVIGATIONHIDDEN_YES.
const TOUCHSCREEN_NOTOUCH: i32 = 1;
const TOUCHSCREEN_FINGER: i32 = 3;
const KEYBOARD_NOKEYS: i32 = 1;
const KEYBOARD_QWERTY: i32 = 2;
const NAVIGATION_NONAV: i32 = 1;
const KEYBOARDHIDDEN_NO: i32 = 1;
const HARDKEYBOARDHIDDEN_NO: i32 = 1;
const NAVIGATIONHIDDEN_YES: i32 = 2;

/// The input fields of the global configuration (DisplayContent.computeScreenConfiguration, then PhoneWindowManager.adjustConfigurationLw) over [`DEVICES`]; `touchscreen`: the device declares FEATURE_TOUCHSCREEN (mIsTouchDevice).
/// Every row is internal and no lid exists, so the keyboard is never hidden. No row has a d-pad or trackball source: NONAV, hence navigationHidden.
pub(crate) fn set_input_configuration(config: &mut Configuration, touchscreen: bool) {
    let physical = || DEVICES.iter().filter(|d| d.id >= 0);
    let finger =
        touchscreen && physical().any(|d| d.sources & SOURCE_TOUCHSCREEN == SOURCE_TOUCHSCREEN);
    config.touchscreen = if finger {
        TOUCHSCREEN_FINGER
    } else {
        TOUCHSCREEN_NOTOUCH
    };
    config.keyboard = if physical().any(|d| d.keyboard_type == KEYBOARD_TYPE_ALPHABETIC) {
        KEYBOARD_QWERTY
    } else {
        KEYBOARD_NOKEYS
    };
    config.navigation = NAVIGATION_NONAV;
    config.keyboard_hidden = KEYBOARDHIDDEN_NO;
    config.hard_keyboard_hidden = HARDKEYBOARDHIDDEN_NO;
    config.navigation_hidden = NAVIGATIONHIDDEN_YES;
}

impl IInputManager for InputManager {
    /// @EnforcePermission: root / system, or a caller whose install-time grants hold the permissions (Permissions::holds, rule A).
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    /// Null selects the default VelocityTracker strategy; InputManagerGlobal.java:159 keeps null as is.
    fn r#getVelocityTrackerStrategy(&self) -> binder::Result<Option<String>> {
        Ok(None)
    }

    /// Never null: InputManagerGlobal.populateInputDevicesLocked iterates the array (:265).
    fn r#getInputDeviceIds(&self) -> binder::Result<Option<Vec<i32>>> {
        Ok(Some(self.devices.iter().map(|d| d.id).collect()))
    }

    /// The device with that id, or null for an unknown one (InputManagerGlobal.getInputDevice, :237).
    fn r#getInputDevice(&self, device_id: i32) -> binder::Result<Option<InputDevice>> {
        Ok(self.devices.iter().find(|d| d.id == device_id).cloned())
    }

    /// Read and not kept: no device changes are reported yet.
    fn r#registerInputDevicesChangedListener(
        &self,
        _listener: Option<
            &binder::Strong<
                dyn atl_aidl::mangled::_7_android_8_hardware_5_input_28_IInputDevicesChangedListener,
            >,
        >,
    ) -> binder::Result<()> {
        atl_diag::answered(INTERFACE, "registerInputDevicesChangedListener (not kept)");
        Ok(())
    }

    /// InputManagerService.hasKeys, then InputReader::markSupportedKeyCodesLocked: `key_exists` (at least as long as `key_codes`) marks the codes a matched keyboard has; true when one matched.
    /// Only the physical keyboard has keys (AOSP's virtual keyboard has no scan codes); a negative id asks every device.
    fn r#hasKeys(
        &self,
        device_id: i32,
        source_mask: i32,
        key_codes: Option<&[i32]>,
        key_exists: &mut Option<Vec<bool>>,
    ) -> binder::Result<bool> {
        let (Some(codes), Some(exists)) = (key_codes, key_exists.as_mut()) else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("keyCodes and keyExists must not be null"),
            ));
        };
        if exists.len() < codes.len() {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("keyExists must be at least as large as keyCodes"),
            ));
        }
        exists.fill(false);
        let matched = self.devices.iter().any(|d| {
            d.id == KEYBOARD
                && (device_id < 0 || device_id == d.id)
                && d.sources & source_mask & !SOURCE_CLASS_MASK != 0
        });
        if matched {
            for (code, has) in codes.iter().zip(exists) {
                *has = self.keys.contains(code);
            }
        }
        Ok(matched)
    }

    /// ViewRootImpl.updatePointerIcon calls this when the icon resolved for a mouse event changed. Relayed (oneway) to the calling process's UI agent, which shows it on its window; true once relayed (InputManager.setPointerIcon: whether the icon was set).
    /// `input_token` (ViewRootImpl.getInputToken: the window's input channel token) names the window, so its Task. A caller with no agent (headless), no icon or a token of no window -> false, counted
    /// (PointerChoreographer refuses an icon for a window it does not know).
    fn r#setPointerIcon(
        &self,
        icon: Option<&PointerIcon>,
        _display_id: i32,
        _device_id: i32,
        _pointer_id: i32,
        input_token: Option<&SpIBinder>,
    ) -> binder::Result<bool> {
        let agent = self
            .agents
            .agent(AppProcess::calling())
            .and_then(|b| b.into_interface::<dyn IUiAgent>().ok());
        let (Some(icon), Some(agent)) = (icon, agent) else {
            atl_diag::answered(INTERFACE, "setPointerIcon (no icon or no UI agent)");
            return Ok(false);
        };
        let Some(task) = input_token.and_then(|t| self.tasks.task_of_input(t)) else {
            atl_diag::answered(INTERFACE, "setPointerIcon (input token of no window)");
            return Ok(false);
        };
        // A custom icon's image is not shown yet, so the default arrow stands in rather than the previous view's cursor.
        let kind = if icon.custom.is_some() {
            atl_diag::answered(INTERFACE, "setPointerIcon (custom icon shown as default)");
            TYPE_ARROW
        } else {
            icon.kind
        };
        Ok(agent.pointer_icon(task.raw(), kind).is_ok())
    }
}

/// ATL's desktop key-map overlay (`type OVERLAY`): ESCAPE `base: fallback BACK`, the Esc -> Back adaptation (DesktopInput::esc_back). Its own file, never a patch to Generic.kcm, so off is AOSP's map.
pub const ESC_BACK_OVERLAY: &str = include_str!("../keychars/atl-desktop.kcm");
/// The overlay's load name (KeyCharacterMap::loadContents); combine keeps the base's, so the served map stays `Generic.kcm`.
const ESC_BACK_OVERLAY_NAME: &str = "atl-desktop.kcm";

/// The physical keyboard's map in Parcel form: Generic.kcm's `contents` loaded under `name`, combined with [`ESC_BACK_OVERLAY`] when `esc_back` (AOSP's keyboard-layout overlay route, KeyCharacterMap::combine).
pub fn keyboard_map(
    name: &str,
    contents: &[u8],
    esc_back: bool,
) -> Result<Vec<u8>, atl_libinput::Error> {
    let mut map = atl_libinput::KeyCharacterMap::load(name, contents)?;
    if esc_back {
        let overlay = atl_libinput::KeyCharacterMap::load_overlay(
            ESC_BACK_OVERLAY_NAME,
            ESC_BACK_OVERLAY.as_bytes(),
        )?;
        map.combine(&overlay);
    }
    Ok(map.parcel_bytes())
}

/// A new input service binder serving `maps` in its devices and the keys of `layout` (the physical keyboard's Generic.kl) to hasKeys, relaying pointer icons to `agents` for the Task of the window in `tasks` and checking @EnforcePermission against `permissions`. Fails when the virtual map is not a Parcel-form blob.
pub fn new_binder(
    maps: &KeyMaps,
    layout: &atl_libinput::KeyLayoutMap,
    agents: Arc<UiAgents>,
    tasks: Arc<Tasks<SpIBinder>>,
    permissions: Arc<Permissions>,
) -> Result<SpIBinder, String> {
    // the codec reads InputDevices against the virtual map (InputDevice.rs); the keyboard's is written only
    set_key_character_map(&maps.virtual_map).map_err(str::to_owned)?;
    let service = InputManager {
        devices: devices(maps),
        keys: keyboard_keys(layout),
        agents,
        tasks,
        permissions,
    };
    Ok(BnInputManager::new_binder(service, BinderFeatures::default()).as_binder())
}

#[cfg(test)]
mod tests {
    use super::*;

    use atl_services_types::display_model::DisplayModel;
    use atl_services_types::input_devices::SOURCE_MOUSE;

    /// android/keycodes.h AKEYCODE_A, AKEYCODE_BUTTON_A; android/input.h AINPUT_SOURCE_ANY.
    const A: i32 = 29;
    const BUTTON_A: i32 = 96;
    const SOURCE_ANY: i32 = 0xffff_ff00_u32 as i32;

    /// The service with the keys of a layout holding a keyboard key and a gamepad button (Generic.kl's `key 30 A`, `key 304 BUTTON_A`).
    fn service() -> InputManager {
        let path = std::env::temp_dir().join(format!("atl-input-{}.kl", std::process::id()));
        std::fs::write(&path, "key 30 A\nkey 304 BUTTON_A\n").expect("fixture writes");
        let layout = atl_libinput::KeyLayoutMap::load(path.to_str().expect("utf-8 temp dir"))
            .expect("layout loads");
        std::fs::remove_file(&path).expect("fixture removed");
        let maps = KeyMaps::new(Vec::new(), vec![0; 4]).expect("word-sized map");
        InputManager {
            permissions: Arc::new(Permissions::new(&crate::packages::Packages::new(
                Vec::new(),
                Default::default(),
            ))),
            devices: devices(&maps),
            keys: keyboard_keys(&layout),
            agents: Arc::default(),
            tasks: Arc::new(
                Tasks::new(DisplayModel::default(), None, None).expect("the default display"),
            ),
        }
    }

    /// InputManagerGlobal.deviceHasKeys' call: every device, any source. The keyboard key exists, the gamepad button does not; the array keeps the caller's length, stale values cleared.
    #[test]
    fn has_keys_marks_the_keyboard_keys() {
        let mut exists = Some(vec![false, true, true]);
        let matched = service().r#hasKeys(-1, SOURCE_ANY, Some(&[A, BUTTON_A]), &mut exists);
        assert!(matched.expect("answered"));
        assert_eq!(exists, Some(vec![true, false, false]));
    }

    /// A mask of no keyboard source, or a device that is not the keyboard, matches nothing; a short array is refused.
    #[test]
    fn has_keys_without_a_matching_keyboard() {
        let service = service();
        for (device, mask) in [(-1, SOURCE_MOUSE), (POINTER, SOURCE_ANY)] {
            let mut exists = Some(vec![true]);
            let matched = service.r#hasKeys(device, mask, Some(&[A]), &mut exists);
            assert!(!matched.expect("answered"));
            assert_eq!(exists, Some(vec![false]));
        }
        let refused = service.r#hasKeys(-1, SOURCE_ANY, Some(&[A]), &mut Some(Vec::new()));
        assert_eq!(
            refused.expect_err("short array").exception_code(),
            ExceptionCode::ILLEGAL_ARGUMENT
        );
    }

    /// android/keycodes.h; android/input.h AMETA_ALT_ON, AMETA_CTRL_ON.
    const ESCAPE: i32 = 111;
    const BACK: i32 = 4;
    const HOME: i32 = 3;
    const MENU: i32 = 82;
    const ALT_ON: i32 = 0x02;
    const CTRL_ON: i32 = 0x1000;
    /// Pinned Generic.kcm's ESCAPE block (frameworks/base/data/keyboards/Generic.kcm:501-505) in a minimal base map.
    const GENERIC_ESCAPE: &str = "type FULL\nkey ESCAPE {\n    base: none\n    alt: fallback HOME\n    ctrl: fallback MENU\n}\n";

    fn fallbacks(esc_back: bool) -> [Option<(i32, i32)>; 3] {
        let bytes =
            keyboard_map("Generic.kcm", GENERIC_ESCAPE.as_bytes(), esc_back).expect("map builds");
        // read back as an app's InputDevice does
        let map = atl_libinput::KeyCharacterMap::from_parcel(&bytes).expect("parcel reads");
        [0, ALT_ON, CTRL_ON].map(|meta| map.fallback_action(ESCAPE, meta))
    }

    /// On: plain Esc falls back to BACK; Generic.kcm's alt / ctrl fallbacks stay (the overlay restates them, as combine replaces the key whole).
    #[test]
    fn esc_back_on_falls_back_to_back() {
        assert_eq!(
            fallbacks(true),
            [Some((BACK, 0)), Some((HOME, 0)), Some((MENU, 0))]
        );
    }

    /// Off: exact AOSP, plain Esc has no fallback.
    #[test]
    fn esc_back_off_is_aosp() {
        assert_eq!(fallbacks(false), [None, Some((HOME, 0)), Some((MENU, 0))]);
    }
}
