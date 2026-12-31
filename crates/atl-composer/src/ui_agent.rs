// SPDX-License-Identifier: AGPL-3.0-or-later
//! The app's UI agent (atl_services_wire::ui_agent, M3 slice 5): a window's layer in this process's compositor, answered as the SurfaceControl the window service returns from relayout.
//! The layer is made as createSurface makes one (`Composer::create_layer`, a root layer named after the window): the client is the one createConnection gives, the handle is the layer's.
//! The SurfaceControl is libgui's parcel form (codecs/android/view/SurfaceControl.rs); the display's size, RGBA_8888, no transform hint.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use atl_compositor::model::ColorLayer;
use atl_parcelables::android::view::{SurfaceControl, SurfaceControl_Transaction};
use atl_parcelables::codecs::android::view::SurfaceControl::NativeSurfaceControl;
use atl_services_types::display_model::DisplayModel;
use atl_services_wire::ui_agent::{BnUiAgent, IUiAgent, UiWindow};
use binder::{BinderFeatures, Interface, SpIBinder, StatusCode};

use crate::host::{Composer, VmHost};
use crate::input::WindowInfo;
use crate::input::{InputSender, Message};
use crate::service;
use crate::start::UiShared;

/// `model` becomes the composer's display; a change is logged (`atl-composer: ui: display <d>`), whichever route brought it (the services' push or a report's reply, task_reports.rs).
pub(crate) fn adopt(composer: &Composer, model: DisplayModel) {
    if composer.set_display(model) {
        // `model`, not `display`: inside tracing's macros `display` names tracing::field::display
        tracing::info!("atl-composer: ui: display {}", model.to_arg());
    }
}

/// PixelFormat.RGBA_8888 (`HAL_PIXEL_FORMAT_RGBA_8888` = 1), the format of every window layer.
const RGBA_8888: u32 = 1;

/// The agent of this process: its windows are layers of its compositor in their Task's layer stack, and their input channels go to the input thread under their Task. `process`: UI mode's
/// Task windows (their reports hear of each window add, WINDOW_SURFACE and INPUT_SERVER) and the in-app input method; None in headless mode, which has no toplevel.
struct UiAgent {
    composer: Arc<Composer>,
    input: InputSender<Message>,
    /// UI mode: made with the launch window, waiting for the first OPEN_TASK (a process with no Task at its start), or none
    ui: Arc<UiShared>,
    /// dim layers (DIM_LAYER) by the dimming window's layer id: the handle that keeps the layer alive, and its id
    dims: Mutex<HashMap<i32, (SpIBinder, i32)>>,
    /// the launcher's VM: the task title's label lookup (TASK_TITLE)
    host: Arc<dyn VmHost>,
}

impl Interface for UiAgent {}

impl UiAgent {
    /// A window of Task `task` is added (TaskReports::window_added).
    fn window_added(&self, task: i32) {
        self.ui.window_added(task);
    }
}

impl IUiAgent for UiAgent {
    fn window_position(&self, layer_id: i32, x: i32, y: i32) -> Result<(), StatusCode> {
        self.composer
            .set_layer_position(layer_id, x as f32, y as f32)
    }

    fn post_draw_transaction(&self, t: &SurfaceControl_Transaction) -> Result<(), StatusCode> {
        self.composer.apply_post_draw(t.clone())
    }

    fn window_surface(&self, task: i32, layer_name: &str) -> Result<SurfaceControl, StatusCode> {
        let stack = crate::host::task_stack(task).ok_or(StatusCode::BAD_VALUE)?;
        self.window_added(task);
        // shown at creation: the window service shows and hides a window through its own state, not this layer's flags
        let (handle, layer_id) = self
            .composer
            .create_layer(layer_name, None, stack, false, 0)?;
        let display = self.composer.display();
        Ok(SurfaceControl {
            name: Some(layer_name.to_owned()),
            width: display.width,
            height: display.height,
            native: Some(NativeSurfaceControl {
                client: Some(service::new_client(Arc::clone(&self.composer)).as_binder()),
                handle: Some(handle),
                layer_id,
                name: Some(layer_name.to_owned()),
                transform_hint: 0,
                width: display.width as u32,
                height: display.height as u32,
                format: RGBA_8888,
            }),
        })
    }

    fn input_server(&self, task: i32, token: SpIBinder, fd: OwnedFd) -> Result<(), StatusCode> {
        self.window_added(task);
        self.input
            .send(Message::Window { task, token, fd })
            .map_err(|_| StatusCode::DEAD_OBJECT)
    }

    fn remove_input(&self, token: SpIBinder) -> Result<(), StatusCode> {
        self.input
            .send(Message::WindowRemoved(token))
            .map_err(|_| StatusCode::DEAD_OBJECT)
    }

    /// The layers take the list's order and visibility (WMS assignLayers, show / hide of a window surface), the input thread its targeting info.
    fn windows(&self, task: i32, windows: Vec<UiWindow>) -> Result<(), StatusCode> {
        let mut targets = Vec::with_capacity(windows.len());
        for (z, w) in (0..).zip(windows) {
            if let Some(layer) = w.layer
                && self
                    .composer
                    .set_window_layer(layer, z, !w.visible)
                    .is_err()
            {
                // the app released the surface meanwhile
                tracing::debug!("atl-composer: ui: window list names no layer {layer}");
            }
            let Some(token) = w.input else {
                continue;
            };
            let rect = |[left, top, right, bottom]: [i32; 4]| crate::input::Frame {
                left,
                top,
                right,
                bottom,
            };
            // break `input-frames` (Cargo.toml): every window's frame is an endless one at the Task's origin, so every window holds every point and pointer events stay in Task coordinates
            let frame = if cfg!(feature = "break-input-frames") {
                [0, 0, i32::MAX, i32::MAX]
            } else {
                w.frame
            };
            let info = WindowInfo {
                flags: w.flags,
                frame: rect(frame),
                visible: w.visible,
                touchable: w.touchable.map(|r| r.into_iter().map(rect).collect()),
            };
            targets.push((token, info));
        }
        self.input
            .send(Message::Windows {
                task,
                windows: targets,
            })
            .map_err(|_| StatusCode::DEAD_OBJECT)
    }

    /// To the display thread's window (ui_window); headless mode has none and ignores it.
    fn input_method(&self) -> Result<Option<SpIBinder>, StatusCode> {
        Ok(self.ui.ready().map(|p| p.input_method.clone()))
    }

    fn pointer_icon(&self, task: i32, kind: i32) -> Result<(), StatusCode> {
        self.ui.ready();
        crate::ui_window::set_pointer_icon(task, kind);
        Ok(())
    }

    fn minimize(&self, task: i32) -> Result<(), StatusCode> {
        self.ui.ready();
        crate::ui_window::minimize(task);
        Ok(())
    }

    /// A non-positive size is the caller's bug: refused, nothing asked of the window.
    fn resize(&self, task: i32, width: i32, height: i32) -> Result<(), StatusCode> {
        match (u32::try_from(width), u32::try_from(height)) {
            (Ok(width @ 1..), Ok(height @ 1..)) => {
                self.ui.ready();
                crate::ui_window::resize(task, width, height);
                Ok(())
            }
            _ => Err(StatusCode::BAD_VALUE),
        }
    }

    /// The services' display, pushed before any app hears of the change: SurfaceFlinger's mode, the vsync interval and tilt's rotation follow it from now on. An unparsable one is refused.
    fn set_display(&self, display: &str) -> Result<(), StatusCode> {
        let display = DisplayModel::parse_arg(display).map_err(|_| StatusCode::BAD_VALUE)?;
        // break `skip-display-push`: the push is dropped, so a process keeps its display until its own report's reply
        if cfg!(feature = "break-skip-display-push") {
            return Ok(());
        }
        // break `late-display-push`: the push is adopted after the apps heard of the change (AOSP's order reversed)
        if cfg!(feature = "break-late-display-push") {
            let composer = Arc::clone(&self.composer);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                adopt(&composer, display);
            });
            return Ok(());
        }
        adopt(&self.composer, display);
        Ok(())
    }

    /// Opens Task `task`'s window, or brings the open one to front (idempotent): `open` then `bring_up` on a short-lived thread, so the binder thread never waits for the display thread. The window stays
    /// hidden until its Task's first content (ui_window `Showing::AtFirstContent`). Headless mode has no toplevel: counted, nothing opened (multi-task-windows W3). A bad size or dpi is the caller's bug.
    fn open_task(
        &self,
        task: i32,
        opener: i32,
        width: i32,
        height: i32,
        dpi: i32,
        package: &str,
        parent: Option<&str>,
    ) -> Result<(), StatusCode> {
        // a process that started with no Task switches to UI mode here, on the binder thread: the frames its activity draws from now on wait for the window (mailboxes), none go to the headless sink
        if !self.ui.enter(&self.composer) {
            atl_diag::count("ui-agent", "open-task", Some("headless"));
            tracing::info!("atl-composer: ui: task {task} has no window: headless");
            return Ok(());
        }
        let (Ok(width @ 1..), Ok(height @ 1..), Some(scale), 1..) = (
            u32::try_from(width),
            u32::try_from(height),
            crate::start::window_scale(dpi),
            task,
        ) else {
            return Err(StatusCode::BAD_VALUE);
        };
        let spec = crate::start::TaskSpec {
            task,
            size: atl_platform_ui::PhysSize { width, height },
            scale,
            // a later window of a running process: nothing waits on it
            certain: false,
            package: package.to_owned(),
            splash: None,
            parent: parent.map(str::to_owned),
            showing: crate::ui_window::Showing::AtFirstContent,
        };
        // every OPEN_TASK, whatever its opener, on the binder thread before the bring-up (a trampoline's CLOSE_TASK follows within ms). Not ready: no toolkit yet, so no window has closed and CLOSED is empty
        if let Some(process) = self.ui.ready() {
            crate::ui_window::expect(process.toolkit(), task, opener);
        }
        let painted = Arc::new(crate::ui_window::PaintedFlag::new());
        let (ui, host, composer, input) = (
            Arc::clone(&self.ui),
            Arc::clone(&self.host),
            Arc::clone(&self.composer),
            self.input.clone(),
        );
        std::thread::Builder::new()
            .name("atl-ui-open".to_owned())
            .spawn(move || {
                // the shared parts are made by the first window's thread (the toolkit attaches), the others wait for them
                let process = match ui.process(&*host, &composer, &input) {
                    Ok(process) => process,
                    Err(e) => {
                        tracing::warn!("atl-composer: ui: task {task} window: {e}");
                        return;
                    }
                };
                let opened =
                    crate::start::open(process.toolkit(), spec, std::time::Instant::now(), painted);
                let result = match opened {
                    Ok(Some(opened)) => crate::start::bring_up(&process, opened).map(drop),
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                };
                if let Err(e) = result {
                    tracing::warn!("atl-composer: ui: task {task} window: {e}");
                    crate::ui_window::abandoned(process.toolkit(), task);
                }
            })
            .map(drop)
            .map_err(|_| StatusCode::NO_MEMORY)
    }

    /// Another process shows Task `task` as a child of this process's window: the window is exported (xdg-foreign) and the handle goes back to the services as TASK_HANDLE, from a short-lived thread
    /// (the display thread must not wait on binder). A headless process, a Task with no window and a desktop that gives no handle answer none.
    fn export_task(&self, task: i32) -> Result<(), StatusCode> {
        self.ui.ready();
        crate::ui_window::export_handle(task, move |handle| {
            let sent = std::thread::Builder::new()
                .name("atl-ui-handle".to_owned())
                .spawn(move || {
                    tracing::info!(
                        "atl-composer: ui: task {task} export handle {}",
                        if handle.is_some() { "ok" } else { "none" }
                    );
                    if let Err(e) = crate::start::task_handle(task, handle.as_deref()) {
                        tracing::warn!("atl-composer: ui: task {task} handle not sent: {e}");
                    }
                });
            if let Err(e) = sent {
                tracing::warn!("atl-composer: ui: task {task} handle thread: {e}");
            }
        });
        Ok(())
    }

    /// The Task left while this process lives on: its window closes, held for a successor it opened (ui_window::close_task).
    fn close_task(&self, task: i32) -> Result<(), StatusCode> {
        self.ui.ready();
        crate::ui_window::close_task(task);
        Ok(())
    }

    /// The task's title as recents shows it: the TaskDescription label when it has text, else the root activity's label loaded by the app's PackageManager (Launcher3 TaskIconCache's fallback,
    /// ActivityInfo.loadLabel). The one place the window's title is decided after it opens. A failed lookup keeps the current title.
    fn task_title(
        &self,
        task: i32,
        label: Option<&str>,
        package: &str,
        class: &str,
    ) -> Result<(), StatusCode> {
        let title = match label.map(str::trim).filter(|l| !l.is_empty()) {
            Some(label) => Some(label.to_owned()),
            None => self.host.activity_label(package, class),
        };
        self.ui.ready();
        match title {
            Some(title) => crate::ui_window::set_title(task, title),
            None => tracing::warn!("atl-composer: ui: no label for {package}/{class}"),
        }
        Ok(())
    }

    /// WMS Dimmer: one colour layer per dimming window (Dimmer.java:169-173 makeDimLayer), a root at the Task origin like every window layer here, cropped to the Task
    /// (DimmerAnimationHelper.java:286-287), relative z -1 to the window (:257), black at alpha `amount` (:293 setAlpha). Dropping the handle destroys the layer.
    fn dim_layer(
        &self,
        layer_id: i32,
        amount: f32,
        width: i32,
        height: i32,
    ) -> Result<(), StatusCode> {
        let mut dims = self
            .dims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if amount <= 0.0 {
            dims.remove(&layer_id);
            return Ok(());
        }
        let dim_id = match dims.get(&layer_id) {
            Some((_, id)) => *id,
            None => {
                let (handle, id) = self.composer.create_layer(
                    &format!("Dim Layer for {layer_id}"),
                    None,
                    // set_color_layer moves it into its anchor's stack
                    crate::host::NO_TASK_STACK,
                    true,
                    0,
                )?;
                dims.insert(layer_id, (handle, id));
                id
            }
        };
        self.composer.set_color_layer(
            dim_id,
            ColorLayer {
                relative_to: layer_id,
                z: -1,
                color: [0.0; 3],
                alpha: amount,
                size: (width as f32, height as f32),
            },
        )
    }
}

/// A new UI agent binder of `composer`; `input` takes the windows' input channels, `process` holds UI mode's Task windows (None headless), `host` answers the title's label lookup.
pub(crate) fn new_binder(
    composer: Arc<Composer>,
    input: InputSender<Message>,
    ui: Arc<UiShared>,
    host: Arc<dyn VmHost>,
) -> SpIBinder {
    BnUiAgent::new_binder(
        UiAgent {
            composer,
            input,
            ui,
            dims: Mutex::default(),
            host,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
