// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `display` service (Context.DISPLAY_SERVICE): the converter's IDisplayManager stub answering for display 0 from the display the Tasks own (tasks.rs `Tasks::display`: computed from atld's `--monitor` and `--declare-display` at start, then from each window's monitor via registry REPORT_MONITOR); registered callbacks hear each change ([`DisplayCallbacks`]).
//! getStableDisplaySize is its natural size; getDisplayInfo is display 0's record (DisplayManagerService.getDisplayInfo: null for any other id) and getDisplayIds lists display 0; getOverlaySupport is AOSP's no-HWC default; getWifiDisplayStatus is AOSP's status without a WifiDisplayAdapter.
//! Every other method keeps the stub's default body, so each call is counted by the reply hook (atl-diag) and answered UNKNOWN_TRANSACTION.

use atl_aidl::aidl::android::hardware::display::IDisplayManager::{
    BnDisplayManager, EnforcePermission, IDisplayManager,
};
use atl_parcelables::android::graphics::Point;
use atl_parcelables::android::hardware::OverlayProperties;
use atl_parcelables::android::hardware::display::WifiDisplayStatus;
use atl_parcelables::android::view::DisplayInfo;
use atl_parcelables::codecs::android::hardware::OverlayProperties::SupportedBufferCombinations;
use atl_parcelables::parts::DisplayMode;
use binder::{
    BinderFeatures, DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status,
    StatusCode, ThreadState,
};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atl_aidl::aidl::android::hardware::display::IDisplayManagerCallback::IDisplayManagerCallback;
use binder::Strong;

use crate::packages::Permissions;
use crate::tasks::Tasks;
use atl_services_types::display_model::{self, DisplayModel};

/// The interface name counters use.
const INTERFACE: &str = "IDisplayManager";
/// Display.DEFAULT_DISPLAY (Display.java:134): the only display.
const DEFAULT_DISPLAY: i32 = 0;
/// Display.TYPE_INTERNAL (Display.java:437): the desktop's own panel.
const TYPE_INTERNAL: i32 = 1;
/// Display.STATE_ON (ViewProtoEnums.DISPLAY_STATE_ON = 2, Display.java:496).
const STATE_ON: i32 = 2;
/// Display.REMOVE_MODE_MOVE_CONTENT_TO_PRIMARY (Display.java:671).
const REMOVE_MODE_MOVE_CONTENT_TO_PRIMARY: i32 = 0;
/// Display.INVALID_MODE_ID (Display.java:2402): no user-preferred mode.
const INVALID_MODE_ID: i32 = -1;
/// ColorMode.COLOR_MODE_DEFAULT: the panel's colour mode.
const COLOR_MODE_DEFAULT: i32 = 0;
/// The one mode the display has (DisplayInfo.modeId; a mode id is positive, INVALID_MODE_ID is not).
const MODE_ID: i32 = 1;

/// DisplayManagerGlobal.EVENT_DISPLAY_BASIC_CHANGED (DisplayManagerGlobal.java:123): the display's size, density or mode changed.
const EVENT_DISPLAY_BASIC_CHANGED: i32 = 2;
/// DisplayManagerGlobal.INTERNAL_EVENT_FLAG_DISPLAY_BASIC_CHANGED (DisplayManagerGlobal.java:151): the mask bit a callback takes basic changes with (DisplayManagerService shouldSendEvent:4424).
const INTERNAL_EVENT_FLAG_DISPLAY_BASIC_CHANGED: i64 = 1 << 1;

/// DisplayManagerService's CallbackRecord: the calling pid, the callback, the event mask, and its death link (CallbackRecord.binderDied -> onCallbackDied removes the record).
struct CallbackRecord {
    pid: i32,
    callback: Strong<dyn IDisplayManagerCallback>,
    mask: i64,
    dead: Arc<AtomicBool>,
    _death: DeathRecipient,
}

/// The registered IDisplayManagerCallbacks, one per process (keyed by calling pid; a second registration of a pid replaces its mask). A record whose process died is dropped at the next register or delivery.
#[derive(Default)]
pub struct DisplayCallbacks {
    records: Mutex<Vec<CallbackRecord>>,
}

impl DisplayCallbacks {
    /// Fails DEAD_OBJECT when the callback is already dead (AOSP: linkToDeath's RemoteException -> RuntimeException).
    fn register(
        &self,
        pid: i32,
        callback: &Strong<dyn IDisplayManagerCallback>,
        mask: i64,
    ) -> Result<(), StatusCode> {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records.retain(|r| !r.dead.load(Ordering::Acquire));
        if let Some(r) = records.iter_mut().find(|r| r.pid == pid) {
            r.mask = mask;
            return Ok(());
        }
        let dead = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dead);
        let mut death = DeathRecipient::new(move || flag.store(true, Ordering::Release));
        callback.as_binder().link_to_death(&mut death)?;
        records.push(CallbackRecord {
            pid,
            callback: callback.clone(),
            mask,
            dead,
            _death: death,
        });
        Ok(())
    }

    /// Display 0 changed (a monitor report or a fixed-orientation turn: activity.rs Inner::display_changed): onDisplayEvent(0, EVENT_DISPLAY_BASIC_CHANGED) to each live callback whose mask takes it (DisplayManagerService.deliverDisplayEvent). Returns the callbacks told.
    pub fn display_changed(&self) -> usize {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records.retain(|r| !r.dead.load(Ordering::Acquire));
        let mut told = 0;
        for CallbackRecord { callback, mask, .. } in records.iter() {
            if mask & INTERNAL_EVENT_FLAG_DISPLAY_BASIC_CHANGED == 0 {
                continue;
            }
            match callback.r#onDisplayEvent(DEFAULT_DISPLAY, EVENT_DISPLAY_BASIC_CHANGED) {
                Ok(()) => told += 1,
                Err(e) => {
                    atl_diag::answered(INTERFACE, &format!("onDisplayEvent failed: {e}"));
                }
            }
        }
        told
    }
}

struct DisplayManager {
    /// the owner of the display values (tasks.rs Tasks::display): read at each call, never copied
    tasks: Arc<Tasks<SpIBinder>>,
    callbacks: Arc<DisplayCallbacks>,
    permissions: Arc<Permissions>,
}

impl Interface for DisplayManager {}

impl IDisplayManager for DisplayManager {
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

    /// DisplayManagerService.getDisplayInfo: the record of display 0 from the model; null for any other display (there is no other).
    fn r#getDisplayInfo(&self, display_id: i32) -> binder::Result<Option<DisplayInfo>> {
        Ok((display_id == DEFAULT_DISPLAY).then(|| display_info(&self.tasks.display())))
    }

    /// DisplayManagerService.getPreferredWideGamutColorSpaceIdInternal: mWideColorSpace's id, the second of SurfaceControl.getCompositionColorSpaces; a display with no wide-gamut
    /// composition (the desktop surface is composited as sRGB) reports sRGB: ColorSpace.Named.SRGB, ordinal 0.
    fn r#getPreferredWideGamutColorSpaceId(&self) -> binder::Result<i32> {
        const COLOR_SPACE_SRGB: i32 = 0;
        Ok(COLOR_SPACE_SRGB)
    }

    /// DisplayManagerService.getOverlaySupport:5471 -> mOverlayProperties, taken once at start from SurfaceControl.getOverlaySupport (:672) = SurfaceFlinger::getOverlaySupport:1713 =
    /// the HWC's composer3 getOverlaySupport. Here no hardware overlay reaches Android: the platform layer hands each window's one buffer to the desktop compositor (GSK texture), which composes it.
    /// So the answer is AOSP's own for a display without HWC overlay data, OverlayProperties.getDefault (nCreateDefault, android_hardware_OverlayProperties.cpp:93): RGBA_8888 in
    /// BT709 / sRGB / full range, mixed colour spaces supported. Display.getOverlaySupport:1734 gives that same default to non-internal displays.
    fn r#getOverlaySupport(&self) -> binder::Result<Option<OverlayProperties>> {
        Ok(Some(overlay_support()))
    }

    /// DisplayManagerService.getWifiDisplayStatusInternal: no WifiDisplayAdapter (config_enableWifiDisplay off; no Miracast sink on a desktop) -> `new WifiDisplayStatus()`,
    /// never null: MediaRouter.updateWifiDisplayStatus dereferences it while MediaRouter is constructed (Context.MEDIA_ROUTER_SERVICE).
    fn r#getWifiDisplayStatus(&self) -> binder::Result<Option<WifiDisplayStatus>> {
        Ok(Some(WifiDisplayStatus::default()))
    }

    /// DisplayManagerService.getStableDisplaySize:4715 -> getStableDisplaySizeInternal: never null (`new Point()` when no size is recorded). AOSP records the default display's natural size at first boot
    /// (recordStableDisplayStatsIfNeededLocked:2708, persisted); here the model's natural size is read at each call, so a rotation never changes it. The size persists nowhere: a monitor change moves it.
    fn r#getStableDisplaySize(&self) -> binder::Result<Option<Point>> {
        Ok(Some(stable_display_size(&self.tasks.display())))
    }

    /// DisplayManagerService.getDisplayIds: display 0, whether or not disabled displays are asked for (the model has no other).
    fn r#getDisplayIds(&self, _include_disabled: bool) -> binder::Result<Option<Vec<i32>>> {
        Ok(Some(vec![DEFAULT_DISPLAY]))
    }

    /// DisplayManagerService.registerCallback: registerCallbackInternal with the added / changed / removed events. Only basic changes are ever sent (one display, never added or removed).
    fn r#registerCallback(
        &self,
        callback: Option<&Strong<dyn IDisplayManagerCallback>>,
    ) -> binder::Result<()> {
        self.register(callback, INTERNAL_EVENT_FLAG_DISPLAY_BASIC_CHANGED)
    }

    /// DisplayManagerService.registerCallbackWithEventMask:4735: null is IllegalArgumentException. The connection-changed bit needs MANAGE_DISPLAYS there; no event of it is ever sent here, so the mask is kept unchecked.
    fn r#registerCallbackWithEventMask(
        &self,
        callback: Option<&Strong<dyn IDisplayManagerCallback>>,
        mask: i64,
    ) -> binder::Result<()> {
        self.register(callback, mask)
    }
}

impl DisplayManager {
    fn register(
        &self,
        callback: Option<&Strong<dyn IDisplayManagerCallback>>,
        mask: i64,
    ) -> binder::Result<()> {
        let callback = callback.ok_or_else(|| {
            Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("listener must not be null"),
            )
        })?;
        self.callbacks
            .register(ThreadState::get_calling_pid(), callback, mask)
            .map_err(Status::from)
    }
}

/// DisplayInfo.getNaturalWidth / getNaturalHeight of the display: the unrotated size.
fn stable_display_size(m: &DisplayModel) -> Point {
    let (x, y) = m.natural_size();
    Point { x, y }
}

/// Millimetres per inch: the unit of the panel's size (`DisplayModel::physical_mm`) and of the dpi.
const MM_PER_INCH: f64 = 25.4;

/// AOSP LocalDisplayAdapter: the panel's dpi per natural axis (the mode's xDpi / yDpi = natural px x 25.4 / panel mm), so a turned panel keeps its own x and y (DisplayInfo.physicalXDpi is not swapped
/// by rotation). No panel size (an overlay display, or a host reporting 0 mm): the density, as OverlayDisplayAdapter's xdpi = densityDpi (case (c)).
pub fn physical_dpi(m: &DisplayModel) -> (f32, f32) {
    let Some((width_mm, height_mm)) = m.physical_mm else {
        return (m.dpi as f32, m.dpi as f32);
    };
    let (width, height) = m.natural_size();
    let dpi = |px: i32, mm: u32| (f64::from(px) * MM_PER_INCH / f64::from(mm)) as f32;
    (dpi(width, width_mm), dpi(height, height_mm))
}

/// The DisplayInfo of the model's display: its shown size as the app area and the logical size (no insets), its rotation, its one mode (the panel's natural size; refresh rate as both peak and vsync rate), its density
/// (logicalDensityDpi), its physical dpi ([`physical_dpi`]), the state ON, the panel's kind TYPE_INTERNAL, the app vsync offset and presentation deadline the compositor's mode reports
/// (LocalDisplayAdapter copies them from SurfaceFlinger's mode). Values with no source in the model (unique id, brightness, owner) are test values until the platform layer supplies them; nested parcelables the codec does not model stay null.
pub fn display_info(m: &DisplayModel) -> DisplayInfo {
    let (natural_width, natural_height) = m.natural_size();
    let (physical_x_dpi, physical_y_dpi) = physical_dpi(m);
    let mode = DisplayMode {
        mode_id: MODE_ID,
        width: natural_width,
        height: natural_height,
        peak_refresh_rate: m.refresh_hz,
        vsync_rate: m.refresh_hz,
        is_synthetic: false,
        alternative_refresh_rates: Some(Vec::new()),
        supported_hdr_types: Some(Vec::new()),
    };
    let short_side = m.width.min(m.height);
    let long_side = m.width.max(m.height);
    DisplayInfo {
        kind: TYPE_INTERNAL,
        display_id: DEFAULT_DISPLAY,
        name: Some("ATL display".to_owned()),
        unique_id: Some("local:0".to_owned()),
        app_width: m.width,
        app_height: m.height,
        smallest_nominal_app_width: short_side,
        smallest_nominal_app_height: short_side,
        largest_nominal_app_width: long_side,
        largest_nominal_app_height: long_side,
        logical_width: m.width,
        logical_height: m.height,
        rotation: m.rotation,
        mode_id: MODE_ID,
        render_frame_rate: m.refresh_hz,
        supported_refresh_rates: vec![m.refresh_hz],
        default_mode_id: MODE_ID,
        user_preferred_mode_id: INVALID_MODE_ID,
        supported_modes: vec![mode.clone()],
        apps_supported_modes: vec![mode],
        color_mode: COLOR_MODE_DEFAULT,
        supported_color_modes: vec![COLOR_MODE_DEFAULT],
        logical_density_dpi: m.dpi,
        physical_x_dpi,
        physical_y_dpi,
        state: STATE_ON,
        committed_state: STATE_ON,
        remove_mode: REMOVE_MODE_MOVE_CONTENT_TO_PRIMARY,
        brightness_minimum: 0.0,
        brightness_maximum: 1.0,
        brightness_default: 1.0,
        brightness_dim: 0.5,
        hdr_sdr_ratio: f32::NAN,
        app_vsync_offset_nanos: display_model::APP_VSYNC_OFFSET_NS,
        presentation_deadline_nanos: m.presentation_deadline_ns(),
        can_host_tasks: true,
        ..Default::default()
    }
}

/// OverlayProperties.getDefault's values (see getOverlaySupport), which are the desktop's composition format.
pub fn overlay_support() -> OverlayProperties {
    OverlayProperties {
        combinations: vec![SupportedBufferCombinations {
            pixel_formats: vec![display_model::COMPOSITION_PIXEL_FORMAT],
            standards: vec![display_model::DATASPACE_STANDARD_BT709],
            transfers: vec![display_model::DATASPACE_TRANSFER_SRGB],
            ranges: vec![display_model::DATASPACE_RANGE_FULL],
        }],
        support_mixed_color_spaces: true,
    }
}

/// A new display service binder answering from the display  owns; callbacks registered with it go to  (the registry tells them of a change).
pub fn new_binder(
    tasks: Arc<Tasks<SpIBinder>>,
    callbacks: Arc<DisplayCallbacks>,
    permissions: Arc<Permissions>,
) -> SpIBinder {
    BnDisplayManager::new_binder(
        DisplayManager {
            tasks,
            callbacks,
            permissions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_services_types::display_model::Declaration;

    /// A 2880x1800 panel of 302x189 mm: 2880 x 25.4 / 302 = 242.2 dpi across, 1800 x 25.4 / 189 = 241.9 dpi down (hand values, to 0.1). The density (256) is not the panel's dpi.
    #[test]
    fn physical_dpi_is_natural_px_over_panel_mm() {
        let m = DisplayModel {
            width: 2880,
            height: 1800,
            dpi: 256,
            physical_mm: Some((302, 189)),
            ..DisplayModel::default()
        };
        let (x, y) = physical_dpi(&m);
        assert!((x - 242.2).abs() < 0.05, "{x}");
        assert!((y - 241.9).abs() < 0.05, "{y}");
        let info = display_info(&m);
        assert_eq!((info.physical_x_dpi, info.physical_y_dpi), (x, y));
        assert_eq!(info.logical_density_dpi, 256);
    }

    /// A quarter-turned panel shows 1800x2880 but its natural size is 2880x1800: the dpi is per natural axis, so the same 242.2 across and 241.9 down.
    #[test]
    fn physical_dpi_is_per_natural_axis_when_turned() {
        let shown = DisplayModel::from_monitor(1800, 2880, None, 1.6, 1, Some((302, 189)));
        let (x, y) = physical_dpi(&shown);
        assert!((x - 242.2).abs() < 0.05, "{x}");
        assert!((y - 241.9).abs() < 0.05, "{y}");
    }

    /// getStableDisplaySize is the natural size: a landscape 2880x1800 panel and the same panel turned a quarter (shown 1800x2880) both answer 2880x1800 (AOSP getNaturalWidth / Height, hand values).
    #[test]
    fn stable_size_is_unrotated() {
        let landscape = DisplayModel::from_monitor(2880, 1800, None, 1.6, 0, None);
        assert_eq!(stable_display_size(&landscape), Point { x: 2880, y: 1800 });
        let turned = DisplayModel::from_monitor(1800, 2880, None, 1.6, 1, None);
        assert_eq!(stable_display_size(&turned), Point { x: 2880, y: 1800 });
    }

    /// No panel size (a host that reports 0 mm, or a declared display with no panel): the physical dpi is the density on both axes.
    #[test]
    fn no_panel_size_is_the_density() {
        let unknown = DisplayModel {
            dpi: 256,
            ..DisplayModel::default()
        };
        assert_eq!(physical_dpi(&unknown), (256.0, 256.0));
        let declared = DisplayModel::of(
            DisplayModel::from_monitor(2880, 1800, None, 1.6, 0, Some((302, 189))),
            Some(Declaration {
                width_dp: 411,
                height_dp: 914,
            }),
        )
        .expect("411x914 dp is in bounds");
        assert_eq!(declared.physical_mm, None);
        assert_eq!(physical_dpi(&declared), (256.0, 256.0));
    }
}
