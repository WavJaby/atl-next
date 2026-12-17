// SPDX-License-Identifier: AGPL-3.0-or-later
//! The app's UI agent (plan 8c, M3 slice 5): the binder an app process gives the compositor registry in REGISTER (compositor_registry.rs), and the call the window service makes on it.
//! `IUiAgent` (descriptor `atl.IUiAgent`) has seventeen transactions. Every call about one window names its Task first (i32, tasks.rs TaskId::raw): WINDOW_SURFACE, INPUT_SERVER, MINIMIZE, RESIZE, TASK_TITLE, POINTER_ICON. DISPLAY (synchronous, from every display change before any app hears of it): the display the services answer with now (String16, DisplayModel `to_arg`, as registry GET_DISPLAY) in, nothing out; the agent's composer answers SurfaceFlinger's queries with it from then on, as AOSP changes the SurfaceFlinger mode before DisplayManagerService's event. RESIZE (oneway, from an orientation request's reshape): the Task's wanted content size (width, height: i32, physical px) in; the agent asks the desktop for that window size, and the size the compositor grants comes back as the Task's bounds (SET_BOUNDS). TASK_TITLE (oneway, from setTaskDescription): the Task's TaskDescription label (nullable String16), then its root activity's package and class (String16) in; the agent titles its window with the label, else with that activity's label as the app's PackageManager loads it. MINIMIZE (oneway, from onBackPressed's moveTaskToBack): nothing in; the agent minimizes its window. DIM_LAYER: a dimming window's layer id, dim amount (f32), dim width and height (i32) in, nothing out; the agent keeps a black colour layer
//! just below that layer (WMS Dimmer), amount <= 0 drops it. POST_DRAW_TRANSACTION: a window's post-draw Transaction (finishDrawing), its bytes and objects, in; the composer applies it. INPUT_METHOD: nothing in, the app's in-app input method (an IInputMethod binder, atl-ime) out, or null; IMMS-lite binds it where AOSP binds an IME service (ime_bind.rs). POINTER_ICON (oneway, from the input service's setPointerIcon): the icon type (i32, PointerIconType) in; the agent sets its window's cursor. WINDOW_SURFACE: the layer's name (String16) in, the window's SurfaceControl (codecs/android/view/SurfaceControl.rs, Part form) out.
//! OPEN_TASK (oneway, after a start chose a Task of the process: a new one, or one brought to front; and at REGISTER for each hosted Task beyond the one TASK_INFO answered): the Task, its opener (0: none), its size (width, height: i32, physical px), dpi (i32), package (String16) and parent (nullable String16: the xdg-foreign handle of the toplevel that shows the Task for its host, the window opens as a child of it; null: a window of its own) in;
//! the agent opens that Task's window, or brings the open one to front (idempotent). CLOSE_TASK (oneway, when a Task leaves while its process lives on): the Task in; the agent closes its window, after the first present of a Task it opened that has not presented yet (multi-task-windows S3).
//! EXPORT_TASK (oneway, when another process is to show a Task this process hosts): the Task in; the agent exports that Task's window (xdg-foreign) and answers on the registry, TASK_HANDLE (compositor_registry.rs), with the handle, or null when its desktop gives none.
//! WINDOW_POSITION: a window's layer id (i32) and its frame's origin in its Task (x, y: i32) in, nothing out; the agent sets the layer's position, as WMS does on the window's SurfaceControl (WindowState.updateSurfacePosition -> Transaction.setPosition).
//! INPUT_SERVER: a window's input channel token (strong binder, the token both channel ends carry: AOSP keys a dispatcher connection by it) and server end (an fd, ParcelFileDescriptor) in, nothing out.
//! REMOVE_INPUT: a removed window's input channel token in, nothing out: the agent drops that channel (WindowState.disposeInputChannel -> InputDispatcher::removeInputChannel).
//! The app serves it (atl-composer `ui_agent`: the layer in its in-process compositor, the input server end to its input thread). This module holds the protocol on both sides; the table the registry fills per uid is atl-services `ui_agents`.
//! The window service calls it through the proxy; `Binder<BnUiAgent>` delegates to the native object like any AIDL interface.

use std::os::fd::OwnedFd;
use std::sync::Arc;

use atl_parcelables::android::view::{SurfaceControl, SurfaceControl_Transaction};
use atl_parcelables::codecs::android::view::SurfaceControl_Transaction::TransactionObject;
use atl_parcelables::parts::Part;
use binder::binder_impl::{Binder, BorrowedParcel, IBinderInternal, TransactionCode};
use binder::{Interface, ParcelFileDescriptor, SpIBinder, StatusCode, declare_binder_interface};

/// The interface descriptor.
pub const DESCRIPTOR: &str = "atl.IUiAgent";
/// A window's SurfaceControl: the layer name in, the SurfaceControl out.
pub const WINDOW_SURFACE: TransactionCode = 1;
/// A window's input channel token and server end in; the agent publishes the window's input on it. Nothing out.
pub const INPUT_SERVER: TransactionCode = 2;
/// A removed window's input channel token in; the agent drops that channel. Nothing out.
pub const REMOVE_INPUT: TransactionCode = 4;
/// A pointer icon type in (oneway: the app's own setPointerIcon call is waiting on the input service meanwhile).
pub const POINTER_ICON: TransactionCode = 5;
/// A window's layer id and frame origin in; the agent places the layer there. Nothing out.
pub const WINDOW_POSITION: TransactionCode = 6;
/// Nothing in; the app's IInputMethod (null when it has none) out.
pub const INPUT_METHOD: TransactionCode = 7;
/// A post-draw Transaction in (its bytes, then each object: offset, kind, the binder or fd); the agent's composer applies it. Nothing out.
pub const POST_DRAW_TRANSACTION: TransactionCode = 8;
/// A dimming window's layer id, the dim amount (f32) and the dim bounds' width and height (i32, from the Task's origin) in; nothing out. Amount <= 0 drops the window's dim layer.
pub const DIM_LAYER: TransactionCode = 9;
/// The window manager's list of this process's windows in a Task, bottom to top (oneway): Task, count (i32), each [`UiWindow`] field for field. Nothing out. Replaces the Task's list whole.
pub const WINDOWS: TransactionCode = 10;
/// Nothing in (oneway): the app's Task went to the back (moveTaskToBack), so the agent minimizes its window.
pub const MINIMIZE: TransactionCode = 11;
/// The Task's title inputs in (oneway: the app's setTaskDescription is oneway too): its TaskDescription label, null when none, and its root activity (package, class). Nothing out.
pub const TASK_TITLE: TransactionCode = 12;
/// The Task's wanted content size (width, height: i32, physical px) in (oneway); nothing out. A request: the window's real size comes back as SET_BOUNDS.
pub const RESIZE: TransactionCode = 13;
/// The display the services answer with now (DisplayModel `to_arg`) in, nothing out. Synchronous: the services notify the apps only after every composer has it.
pub const DISPLAY: TransactionCode = 14;
/// A Task to show in (oneway): Task, opener (0: none), width, height (physical px), dpi (i32), package (String16), parent (nullable String16, an exported toplevel handle). Nothing out.
pub const OPEN_TASK: TransactionCode = 15;
/// A Task that left while its process lives on, in (oneway). Nothing out.
pub const CLOSE_TASK: TransactionCode = 16;
/// A Task of this process whose window another process shows as a child, in (oneway). Nothing out: the handle comes back as the registry's TASK_HANDLE.
pub const EXPORT_TASK: TransactionCode = 17;
/// One window of a Task as the window manager orders it: what InputDispatcher gets as its WindowInfoHandle and SurfaceFlinger as the layer's z and visibility.
#[derive(Debug, Clone, PartialEq)]
pub struct UiWindow {
    /// its input channel's token; None without a channel
    pub input: Option<SpIBinder>,
    /// its surface's layer id; None before it has one
    pub layer: Option<i32>,
    /// LayoutParams flags, as of the last add or relayout
    pub flags: i32,
    /// left, top, right, bottom in the Task
    pub frame: [i32; 4],
    pub visible: bool,
    /// the rects (from the frame's origin) that replace the frame as its touchable region (setInsets); None: the frame
    pub touchable: Option<Vec<[i32; 4]>>,
}

/// The interface name counters use.
const INTERFACE: &str = "IUiAgent";

/// A count as the parcel's i32.
fn count(n: usize) -> Result<i32, StatusCode> {
    i32::try_from(n).map_err(|_| StatusCode::BAD_VALUE)
}

/// One [`UiWindow`] of a WINDOWS transaction.
fn read_window(data: &BorrowedParcel<'_>) -> Result<UiWindow, StatusCode> {
    let input: Option<SpIBinder> = data.read()?;
    let layer: i32 = data.read()?;
    let flags = data.read()?;
    let rect = || -> Result<[i32; 4], StatusCode> {
        Ok([data.read()?, data.read()?, data.read()?, data.read()?])
    };
    let frame = rect()?;
    let visible = data.read()?;
    let n: i32 = data.read()?;
    let touchable = if n < 0 {
        None
    } else {
        Some((0..n).map(|_| rect()).collect::<Result<_, _>>()?)
    };
    Ok(UiWindow {
        input,
        layer: (layer >= 0).then_some(layer),
        flags,
        frame,
        visible,
        touchable,
    })
}

pub trait IUiAgent: Interface {
    /// A window's SurfaceControl: a new layer named `layer_name` in the app's compositor (the layer's handle and client come with it).
    fn window_surface(&self, task: i32, layer_name: &str) -> Result<SurfaceControl, StatusCode>;
    /// A window's input channel, by its token, and its server end: the app publishes the window's input on it from now on. The agent owns the fd. The window takes input once a [`Self::windows`] list names its token.
    fn input_server(&self, task: i32, token: SpIBinder, fd: OwnedFd) -> Result<(), StatusCode>;
    /// The window of input channel `token` is removed: the agent drops the channel, and input goes to the windows left.
    fn remove_input(&self, token: SpIBinder) -> Result<(), StatusCode>;
    /// The process's windows of Task `task`, bottom to top (InputMonitor.updateInputWindows + WMS assignLayers): layer z and visibility, and input targeting, follow it.
    fn windows(&self, task: i32, windows: Vec<UiWindow>) -> Result<(), StatusCode>;
    /// The pointer icon the app's view hierarchy resolved (PointerIconType value): the app's window shows it as its cursor.
    fn pointer_icon(&self, task: i32, kind: i32) -> Result<(), StatusCode>;
    /// The app's Task went to the back (ActivityClientController.moveActivityTaskToBack): its window is minimized and the app keeps running.
    fn minimize(&self, task: i32) -> Result<(), StatusCode>;
    /// The services want the app's Task at `width` x `height` physical px (an orientation request's reshape, DesktopActivityOrientationChangeHandler's setBounds): the window asks the desktop for that size.
    fn resize(&self, task: i32, width: i32, height: i32) -> Result<(), StatusCode>;
    /// The display changed: `display` (DisplayModel `to_arg`) is the one the app's composer answers with from now on (SurfaceFlinger's mode, the vsync interval, tilt's rotation).
    fn set_display(&self, display: &str) -> Result<(), StatusCode>;
    /// Task `task` of the process is shown: its window opens at `width` x `height` physical px and `dpi`, titled and app-id'd by `package`; `opener` (0: none) is the Task whose start made it; `parent` (the exported handle of the process that hosts the Task) makes the window its child, None a window of its own. A Task whose window is open: that window, to front.
    #[allow(clippy::too_many_arguments)]
    fn open_task(
        &self,
        task: i32,
        opener: i32,
        width: i32,
        height: i32,
        dpi: i32,
        package: &str,
        parent: Option<&str>,
    ) -> Result<(), StatusCode>;
    /// Task `task` of the process is wanted as a parent by another process: the agent exports its window and tells the registry (TASK_HANDLE).
    fn export_task(&self, task: i32) -> Result<(), StatusCode>;
    /// Task `task` left and its process lives on: its window closes (held while a Task it opened has not presented yet).
    fn close_task(&self, task: i32) -> Result<(), StatusCode>;
    /// The app's Task description changed: its window's title is `label` (Task.updateTaskDescription's merged label), else the label of the root activity `package`/`class` (what recents shows).
    fn task_title(
        &self,
        task: i32,
        label: Option<&str>,
        package: &str,
        class: &str,
    ) -> Result<(), StatusCode>;
    /// The window of layer `layer_id` has its frame at (`x`, `y`) in its Task: its layer is placed there.
    fn window_position(&self, layer_id: i32, x: i32, y: i32) -> Result<(), StatusCode>;
    /// The app's in-app input method (IInputMethod), None when it serves none.
    fn input_method(&self) -> Result<Option<SpIBinder>, StatusCode>;
    /// A window's post-draw Transaction (IWindowSession.finishDrawing), as libgui parcelled it: the app's composer applies it, as WMS applies it to SurfaceFlinger.
    fn post_draw_transaction(&self, t: &SurfaceControl_Transaction) -> Result<(), StatusCode>;
    /// FLAG_DIM_BEHIND (WMS Dimmer): a black colour layer just below the window of layer `layer_id`, alpha `amount`, covering `width` x `height` from the Task's origin; `amount` <= 0 drops it.
    fn dim_layer(
        &self,
        layer_id: i32,
        amount: f32,
        width: i32,
        height: i32,
    ) -> Result<(), StatusCode>;
}

declare_binder_interface! {
    IUiAgent[DESCRIPTOR] {
        native: BnUiAgent(on_transact),
        proxy: BpUiAgent,
    }
}

/// The protocol's name of `code`, for the reply hook.
fn method_name(code: TransactionCode) -> Option<&'static str> {
    [
        (WINDOW_SURFACE, "WINDOW_SURFACE"),
        (INPUT_SERVER, "INPUT_SERVER"),
        (REMOVE_INPUT, "REMOVE_INPUT"),
        (WINDOWS, "WINDOWS"),
        (POINTER_ICON, "POINTER_ICON"),
        (MINIMIZE, "MINIMIZE"),
        (RESIZE, "RESIZE"),
        (DISPLAY, "DISPLAY"),
        (OPEN_TASK, "OPEN_TASK"),
        (CLOSE_TASK, "CLOSE_TASK"),
        (EXPORT_TASK, "EXPORT_TASK"),
        (TASK_TITLE, "TASK_TITLE"),
        (WINDOW_POSITION, "WINDOW_POSITION"),
        (INPUT_METHOD, "INPUT_METHOD"),
        (POST_DRAW_TRANSACTION, "POST_DRAW_TRANSACTION"),
        (DIM_LAYER, "DIM_LAYER"),
    ]
    .into_iter()
    .find_map(|(c, n)| (c == code).then_some(n))
}

/// Every `Err` leaving [`dispatch`] passes the reply hook once, as a generated `on_transact`'s does.
fn on_transact(
    service: &dyn IUiAgent,
    code: TransactionCode,
    data: &BorrowedParcel<'_>,
    reply: &mut BorrowedParcel<'_>,
) -> Result<(), StatusCode> {
    dispatch(service, code, data, reply).inspect_err(|e| {
        atl_diag::binder_reply(
            INTERFACE,
            method_name(code),
            code,
            atl_diag::EX_TRANSACTION_FAILED,
            *e as i32,
        );
    })
}

fn dispatch(
    service: &dyn IUiAgent,
    code: TransactionCode,
    data: &BorrowedParcel<'_>,
    reply: &mut BorrowedParcel<'_>,
) -> Result<(), StatusCode> {
    match code {
        WINDOW_SURFACE => {
            let task: i32 = data.read()?;
            let layer_name: String = data.read()?;
            let surface = service.window_surface(task, &layer_name)?;
            Part::write(&surface, reply)
        }
        INPUT_SERVER => {
            let task: i32 = data.read()?;
            let token: SpIBinder = data.read()?;
            let fd: ParcelFileDescriptor = data.read()?;
            service.input_server(task, token, fd.into())
        }
        REMOVE_INPUT => {
            let token: SpIBinder = data.read()?;
            service.remove_input(token)
        }
        WINDOWS => {
            let task: i32 = data.read()?;
            let count: i32 = data.read()?;
            let mut windows = Vec::new();
            for _ in 0..count {
                windows.push(read_window(data)?);
            }
            service.windows(task, windows)
        }
        POINTER_ICON => {
            let task: i32 = data.read()?;
            let kind: i32 = data.read()?;
            service.pointer_icon(task, kind)
        }
        MINIMIZE => {
            let task: i32 = data.read()?;
            service.minimize(task)
        }
        RESIZE => {
            let task: i32 = data.read()?;
            let width: i32 = data.read()?;
            let height: i32 = data.read()?;
            service.resize(task, width, height)
        }
        DISPLAY => {
            let display: String = data.read()?;
            service.set_display(&display)
        }
        OPEN_TASK => {
            let task: i32 = data.read()?;
            let opener: i32 = data.read()?;
            let width: i32 = data.read()?;
            let height: i32 = data.read()?;
            let dpi: i32 = data.read()?;
            let package: String = data.read()?;
            let parent: Option<String> = data.read()?;
            service.open_task(
                task,
                opener,
                width,
                height,
                dpi,
                &package,
                parent.as_deref(),
            )
        }
        EXPORT_TASK => {
            let task: i32 = data.read()?;
            service.export_task(task)
        }
        CLOSE_TASK => {
            let task: i32 = data.read()?;
            service.close_task(task)
        }
        TASK_TITLE => {
            let task: i32 = data.read()?;
            let label: Option<String> = data.read()?;
            let package: String = data.read()?;
            let class: String = data.read()?;
            service.task_title(task, label.as_deref(), &package, &class)
        }
        WINDOW_POSITION => {
            let layer_id: i32 = data.read()?;
            let x: i32 = data.read()?;
            let y: i32 = data.read()?;
            service.window_position(layer_id, x, y)
        }
        INPUT_METHOD => {
            let method = service.input_method()?;
            reply.write(&method)
        }
        POST_DRAW_TRANSACTION => {
            let t = read_transaction(data)?;
            service.post_draw_transaction(&t)
        }
        DIM_LAYER => {
            let layer_id: i32 = data.read()?;
            let amount: f32 = data.read()?;
            let width: i32 = data.read()?;
            let height: i32 = data.read()?;
            service.dim_layer(layer_id, amount, width, height)
        }
        _ => Err(StatusCode::UNKNOWN_TRANSACTION),
    }
}

impl IUiAgent for BpUiAgent {
    fn window_surface(&self, task: i32, layer_name: &str) -> Result<SurfaceControl, StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(layer_name)?;
        let reply = binder.submit_transact(WINDOW_SURFACE, data, 0)?;
        <SurfaceControl as Part>::read(reply.borrowed_ref())
    }

    fn input_server(&self, task: i32, token: SpIBinder, fd: OwnedFd) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(&token)?;
        data.write(&ParcelFileDescriptor::new(fd))?;
        binder.submit_transact(INPUT_SERVER, data, 0)?;
        Ok(())
    }

    fn remove_input(&self, token: SpIBinder) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&token)?;
        binder.submit_transact(REMOVE_INPUT, data, 0)?;
        Ok(())
    }

    fn windows(&self, task: i32, windows: Vec<UiWindow>) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(&count(windows.len())?)?;
        for w in windows {
            data.write(&w.input)?;
            data.write(&w.layer.unwrap_or(-1))?;
            data.write(&w.flags)?;
            for side in w.frame {
                data.write(&side)?;
            }
            data.write(&w.visible)?;
            match w.touchable {
                None => data.write(&-1i32)?,
                Some(rects) => {
                    data.write(&count(rects.len())?)?;
                    for side in rects.iter().flatten() {
                        data.write(side)?;
                    }
                }
            }
        }
        binder.submit_transact(WINDOWS, data, 0)?;
        Ok(())
    }

    fn pointer_icon(&self, task: i32, kind: i32) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(&kind)?;
        binder.submit_transact(POINTER_ICON, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn minimize(&self, task: i32) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        binder.submit_transact(MINIMIZE, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn resize(&self, task: i32, width: i32, height: i32) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(&width)?;
        data.write(&height)?;
        binder.submit_transact(RESIZE, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn set_display(&self, display: &str) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(display)?;
        binder.submit_transact(DISPLAY, data, 0)?;
        Ok(())
    }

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
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(&opener)?;
        data.write(&width)?;
        data.write(&height)?;
        data.write(&dpi)?;
        data.write(package)?;
        data.write(&parent)?;
        binder.submit_transact(OPEN_TASK, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn export_task(&self, task: i32) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        binder.submit_transact(EXPORT_TASK, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn close_task(&self, task: i32) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        binder.submit_transact(CLOSE_TASK, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn task_title(
        &self,
        task: i32,
        label: Option<&str>,
        package: &str,
        class: &str,
    ) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&task)?;
        data.write(&label)?;
        data.write(package)?;
        data.write(class)?;
        binder.submit_transact(TASK_TITLE, data, binder::binder_impl::FLAG_ONEWAY)?;
        Ok(())
    }

    fn window_position(&self, layer_id: i32, x: i32, y: i32) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&layer_id)?;
        data.write(&x)?;
        data.write(&y)?;
        binder.submit_transact(WINDOW_POSITION, data, 0)?;
        Ok(())
    }

    fn dim_layer(
        &self,
        layer_id: i32,
        amount: f32,
        width: i32,
        height: i32,
    ) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        data.write(&layer_id)?;
        data.write(&amount)?;
        data.write(&width)?;
        data.write(&height)?;
        binder.submit_transact(DIM_LAYER, data, 0)?;
        Ok(())
    }

    fn input_method(&self) -> Result<Option<SpIBinder>, StatusCode> {
        let binder = self.as_binder();
        let data = binder.prepare_transact()?;
        let reply = binder.submit_transact(INPUT_METHOD, data, 0)?;
        reply.read()
    }

    fn post_draw_transaction(&self, t: &SurfaceControl_Transaction) -> Result<(), StatusCode> {
        let binder = self.as_binder();
        let mut data = binder.prepare_transact()?;
        write_transaction(&mut data.borrowed(), t)?;
        binder.submit_transact(POST_DRAW_TRANSACTION, data, 0)?;
        Ok(())
    }
}

/// Object kinds in POST_DRAW_TRANSACTION.
const OBJECT_BINDER: i32 = 0;
const OBJECT_FD: i32 = 1;

/// POST_DRAW_TRANSACTION's payload: the bytes, the object count, then per object its offset in the bytes, its kind and the binder (nullable) or fd (a duplicate: the Transaction keeps its own).
fn write_transaction(
    p: &mut BorrowedParcel<'_>,
    t: &SurfaceControl_Transaction,
) -> Result<(), StatusCode> {
    p.write(&t.data)?;
    p.write(&i32::try_from(t.objects.len()).map_err(|_| StatusCode::BAD_VALUE)?)?;
    for (offset, object) in &t.objects {
        p.write(&i32::try_from(*offset).map_err(|_| StatusCode::BAD_VALUE)?)?;
        match object {
            TransactionObject::Binder(b) => {
                p.write(&OBJECT_BINDER)?;
                p.write(b)?;
            }
            TransactionObject::Fd(fd) => {
                p.write(&OBJECT_FD)?;
                let dup = fd.try_clone().map_err(|_| StatusCode::BAD_VALUE)?;
                p.write(&ParcelFileDescriptor::new(dup))?;
            }
        }
    }
    Ok(())
}

/// The other end of [`write_transaction`].
fn read_transaction(p: &BorrowedParcel<'_>) -> Result<SurfaceControl_Transaction, StatusCode> {
    let data: Vec<u8> = p.read()?;
    let n = usize::try_from(p.read::<i32>()?).map_err(|_| StatusCode::BAD_VALUE)?;
    let mut objects = Vec::new();
    for _ in 0..n {
        let offset = usize::try_from(p.read::<i32>()?).map_err(|_| StatusCode::BAD_VALUE)?;
        let object = match p.read::<i32>()? {
            OBJECT_BINDER => TransactionObject::Binder(p.read()?),
            OBJECT_FD => {
                let fd: ParcelFileDescriptor = p.read()?;
                TransactionObject::Fd(Arc::new(fd.into()))
            }
            _ => return Err(StatusCode::BAD_VALUE),
        };
        objects.push((offset, object));
    }
    Ok(SurfaceControl_Transaction {
        present: true,
        data,
        objects,
    })
}

impl IUiAgent for Binder<BnUiAgent> {
    fn window_surface(&self, task: i32, layer_name: &str) -> Result<SurfaceControl, StatusCode> {
        self.0.window_surface(task, layer_name)
    }

    fn input_server(&self, task: i32, token: SpIBinder, fd: OwnedFd) -> Result<(), StatusCode> {
        self.0.input_server(task, token, fd)
    }

    fn remove_input(&self, token: SpIBinder) -> Result<(), StatusCode> {
        self.0.remove_input(token)
    }

    fn windows(&self, task: i32, windows: Vec<UiWindow>) -> Result<(), StatusCode> {
        self.0.windows(task, windows)
    }

    fn pointer_icon(&self, task: i32, kind: i32) -> Result<(), StatusCode> {
        self.0.pointer_icon(task, kind)
    }

    fn minimize(&self, task: i32) -> Result<(), StatusCode> {
        self.0.minimize(task)
    }

    fn resize(&self, task: i32, width: i32, height: i32) -> Result<(), StatusCode> {
        self.0.resize(task, width, height)
    }

    fn set_display(&self, display: &str) -> Result<(), StatusCode> {
        self.0.set_display(display)
    }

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
        self.0
            .open_task(task, opener, width, height, dpi, package, parent)
    }

    fn export_task(&self, task: i32) -> Result<(), StatusCode> {
        self.0.export_task(task)
    }

    fn close_task(&self, task: i32) -> Result<(), StatusCode> {
        self.0.close_task(task)
    }

    fn task_title(
        &self,
        task: i32,
        label: Option<&str>,
        package: &str,
        class: &str,
    ) -> Result<(), StatusCode> {
        self.0.task_title(task, label, package, class)
    }

    fn window_position(&self, layer_id: i32, x: i32, y: i32) -> Result<(), StatusCode> {
        self.0.window_position(layer_id, x, y)
    }

    fn input_method(&self) -> Result<Option<SpIBinder>, StatusCode> {
        self.0.input_method()
    }

    fn post_draw_transaction(&self, t: &SurfaceControl_Transaction) -> Result<(), StatusCode> {
        self.0.post_draw_transaction(t)
    }

    fn dim_layer(
        &self,
        layer_id: i32,
        amount: f32,
        width: i32,
        height: i32,
    ) -> Result<(), StatusCode> {
        self.0.dim_layer(layer_id, amount, width, height)
    }
}
