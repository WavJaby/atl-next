// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `window` service (Context.WINDOW_SERVICE): the converter's IWindowManager stub, and the sessions it opens (WMS-lite, M3 slice 5). The three answers an activity reads before
//! any window exists: hasNavigationBar: false. WindowManagerService.hasNavigationBar (WindowManagerService.java:6669-6677) asks the display policy, which reads
//! config_showNavigationBar (frameworks/base/core/res/res/values/config.xml:2743, false); the desktop has no software navigation bar.
//! getCurrentAnimatorScale: 1.0. WindowManagerService.getCurrentAnimatorScale (:3687-3691) returns mAnimatorDurationScaleSetting, whose default is 1.0f (:1052), or 0 with animations disabled.
//! getWindowInsets (WindowMetrics' insets, asked before or without a window): the display's insets, none (no system bars, no cutout), and false.
//! openSession: a session for the caller's callback (WindowManagerService.openSession:6004-6005); the session's window methods are below.
//! Session, the window path: addToDisplayAsUser (WindowManagerService.addWindow: ADD_OKAY, the client end of the window's input channel (its server end goes to the app's UI agent), the insets, the frame, scale 1),
//! relayout (WindowManagerService.relayoutWindow: the client frames, the merged configuration, the SurfaceControl the window's UI agent gives, the insets), remove (the window goes:
//! its input channel's server end stays with the app: no close signal yet, a known gap). The frames come from one place, [`client_frames`] (relayout and `resized` alike): display and parent frame are the Task's bounds
//! (freeform: WindowLayout.computeFrames sets the display frame from the window bounds), no insets (the desktop shows no system bars).
//! IME insets: every window's InsetsState has the IME source, visible while the window is the IME input target (input_method.rs) and requests ime() (updateRequestedVisibleTypes).
//! finishDrawing: the post-draw SurfaceControl.Transaction goes unchanged to the app's composer (Session::finishDrawing; what is not modelled is listed there).
//! Every other method keeps the stub's default body: counted by the reply hook (atl-diag) and answered UNKNOWN_TRANSACTION.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use atl_aidl::aidl::android::view::IWindowManager::{
    BnWindowManager, EnforcePermission, IWindowManager,
};
use atl_aidl::aidl::android::view::IWindowSession::{BnWindowSession, IWindowSession};
use atl_libgui_parcel::transaction::Transaction;
use atl_parcelables::android::graphics::Rect;
use atl_parcelables::android::util::MergedConfiguration;
use atl_parcelables::android::view::inputmethod::ImeTracker_Token;
use atl_parcelables::android::view::{
    InputChannel, InsetsSourceControl_Array, InsetsState, SurfaceControl,
    SurfaceControl_Transaction, WindowManager_LayoutParams, WindowRelayoutResult,
};
use atl_parcelables::android::window::{ClientWindowFrames, OnBackInvokedCallbackInfo};
use atl_parcelables::codecs::android::view::InputChannel::InputChannelCore;
use atl_parcelables::codecs::android::view::SurfaceControl_Transaction as SurfaceControl_Transaction_codec;
use atl_parcelables::parts::InsetsSource;
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, Strong, ThreadState,
};

use crate::activity;
use crate::packages::Permissions;
use crate::tasks::{DEFAULT_IN_TOUCH_MODE, Placement, Shown, TaskId, TaskSize, Tasks};
use crate::ui_agents::{AppProcess, UiAgents};
use atl_parcelables::android::graphics::Region;
use atl_services_wire::ui_agent::{IUiAgent, UiWindow};

use crate::window_order::Touchable;

/// The interface names counters use.
const WINDOW_MANAGER: &str = "IWindowManager";
const WINDOW_SESSION: &str = "IWindowSession";

/// InsetsSource.ID_IME = createId(null, 0, ime()) (InsetsSource.java:71): owner 0, index 0, type index of ime() 3.
const ID_IME: i32 = 3;
/// WindowInsets.Type.ime() (WindowInsets.java Type.IME).
const TYPE_IME: i32 = 1 << 3;
/// InsetsSource.SIDE_NONE (InsetsSource.java:63): a source that insets no side.
const SIDE_NONE: i32 = 0;
/// WindowManagerGlobal.ADD_OKAY (WindowManagerGlobal.java:126).
const ADD_OKAY: i32 = 0;
/// WindowManagerGlobal.ADD_FLAG_IN_TOUCH_MODE / ADD_FLAG_APP_VISIBLE / ADD_FLAG_ALWAYS_CONSUME_SYSTEM_BARS (WindowManagerGlobal.java:117-124): bits addWindow ORs into ADD_OKAY.
const ADD_FLAG_IN_TOUCH_MODE: i32 = 0x1;
const ADD_FLAG_APP_VISIBLE: i32 = 0x2;
const ADD_FLAG_ALWAYS_CONSUME_SYSTEM_BARS: i32 = 0x4;
/// WindowManagerGlobal.RELAYOUT_RES_FIRST_TIME (:86): the window's first relayout. RELAYOUT_RES_SURFACE_CHANGED (:91) is set only when a surface came with the relayout.
const RELAYOUT_RES_FIRST_TIME: i32 = 1;
const RELAYOUT_RES_SURFACE_CHANGED: i32 = 1 << 1;
/// WindowManager.LayoutParams.INPUT_FEATURE_NO_INPUT_CHANNEL (WindowManager.java:4505): such a window gets no input channel.
const INPUT_FEATURE_NO_INPUT_CHANNEL: i32 = 1 << 0;
/// android.view.View.VISIBLE, relayout's viewVisibility of a window that shows.
const VIEW_VISIBLE: i32 = 0;
/// InternalInsetsInfo.TOUCHABLE_INSETS_*.
const TOUCHABLE_INSETS_FRAME: i32 = 0;
const TOUCHABLE_INSETS_CONTENT: i32 = 1;
const TOUCHABLE_INSETS_VISIBLE: i32 = 2;
const TOUCHABLE_INSETS_REGION: i32 = 3;
/// WindowManager.LayoutParams sub-window type range (WindowManager.java FIRST_SUB_WINDOW / LAST_SUB_WINDOW): a sub-window's token is its parent window's IWindow.
const FIRST_SUB_WINDOW: i32 = 1000;
const LAST_SUB_WINDOW: i32 = 1999;
/// InputTransport.cpp:95 SOCKET_BUFFER_SIZE: the send and receive buffers of both ends of a channel pair (InputChannel::openInputChannelPair, :370-375).
const SOCKET_BUFFER_SIZE: usize = 32 * 1024;
/// CompatibilityInfo's scale of an app that needs no size compatibility: the value addToDisplay reports (outSizeCompatScale).
const COMPAT_SCALE_NONE: f32 = 1.0;
/// WindowManagerGlobal.ADD_BAD_APP_TOKEN (WindowManagerGlobal.java:127): the window's token is no activity's, so the add fails and ViewRootImpl throws BadTokenException.
const ADD_BAD_APP_TOKEN: i32 = -1;
/// WindowManagerGlobal.ADD_BAD_SUBWINDOW_TOKEN: a sub-window whose token is no window's.
const ADD_BAD_SUBWINDOW_TOKEN: i32 = -2;
/// WindowManagerService.getInitialDisplayDensity / getBaseDisplayDensity (:6170, :6181): the answer for a display id with no DisplayContent.
const NO_DISPLAY_DENSITY: i32 = -1;

/// The UI agent of the process that opened a session (ui_agent.rs): the registry holds one per app process (ui_agents.rs), and a session's windows are its process's (Session.java:130-141), so
/// a session asks the agent of the process that opened it, whatever other processes of its uid registered.
#[derive(Clone)]
struct RegisteredAgent {
    agents: Arc<UiAgents>,
    process: AppProcess,
}

impl RegisteredAgent {
    /// The process's UI agent; None, counted under `call`, when the process registered no agent or it is not an IUiAgent.
    fn agent(&self, call: &str) -> Option<Strong<dyn IUiAgent>> {
        let Some(binder) = self.agents.agent(self.process) else {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("{call}: no UI agent registered for the session's process"),
            );
            return None;
        };
        match binder.into_interface() {
            Ok(agent) => Some(agent),
            Err(e) => {
                atl_diag::answered(
                    WINDOW_SESSION,
                    &format!("{call}: registered UI agent is not an IUiAgent: {e:?}"),
                );
                None
            }
        }
    }

    /// The agent's layer for a window of Task `task` named `title`; None, counted, when the app registered no agent or the call failed.
    fn window_surface(&self, task: TaskId, title: &str) -> Option<SurfaceControl> {
        let agent = self.agent("relayout")?;
        match agent.window_surface(task.raw(), title) {
            Ok(surface) => Some(surface),
            Err(e) => {
                atl_diag::answered(
                    WINDOW_SESSION,
                    &format!("relayout: UI agent refused the window surface: {e:?}"),
                );
                None
            }
        }
    }

    /// Places the window's layer `layer_id` at `origin` in its Task; false, counted, when no agent takes it.
    fn place(&self, layer_id: i32, (x, y): (i32, i32)) -> bool {
        let Some(agent) = self.agent("relayout") else {
            return false;
        };
        match agent.window_position(layer_id, x, y) {
            Ok(()) => true,
            Err(e) => {
                atl_diag::answered(
                    WINDOW_SESSION,
                    &format!("relayout: UI agent refused the window position: {e:?}"),
                );
                false
            }
        }
    }

    /// The dim behind window layer `layer_id` (WMS Dimmer): `amount` over `bounds` from the Task origin, 0 drops it. AOSP: WindowState.applyDims (WindowState.java:4980-4992) asks
    /// the Task's Dimmer to dim below the window at mAttrs.dimAmount; Dimmer.java:169-173 makes the dim a colour layer child of its host (the Task), cropped and placed to the
    /// host's bounds (DimmerAnimationHelper.java:286-287), relative -1 to the window (:257), alpha = amount (:293). Counted when refused.
    fn dim(&self, layer_id: i32, amount: f32, bounds: &Rect) {
        let Some(agent) = self.agent("relayout") else {
            return;
        };
        if let Err(e) = agent.dim_layer(
            layer_id,
            amount,
            bounds.right.wrapping_sub(bounds.left),
            bounds.bottom.wrapping_sub(bounds.top),
        ) {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("relayout: UI agent refused the dim layer: {e:?}"),
            );
        }
    }

    /// The dims of this agent's windows of `task` over `bounds` ([`Tasks::dims`]): one shows, the rest are dropped.
    fn place_dims(&self, tasks: &Tasks<SpIBinder>, task: TaskId, bounds: &Rect) {
        for (layer_id, amount) in tasks.dims(task, self.process.pid) {
            self.dim(layer_id, amount, bounds);
        }
    }

    /// Hands the input channel server end of a window of Task `task` to the agent, which publishes the window's input on it; false, counted, when no agent takes it (the fd then closes and the client reads EOF).
    fn give_input_server(&self, task: TaskId, token: SpIBinder, fd: OwnedFd) -> bool {
        let Some(agent) = self.agent("addToDisplayAsUser") else {
            return false;
        };
        match agent.input_server(task.raw(), token, fd) {
            Ok(()) => true,
            Err(e) => {
                atl_diag::answered(
                    WINDOW_SESSION,
                    &format!("addToDisplayAsUser: UI agent refused the input server end: {e:?}"),
                );
                false
            }
        }
    }

    /// Tells the agent the window of input channel `token` is removed (WindowState.disposeInputChannel); counted when no agent takes it.
    fn remove_input(&self, token: SpIBinder) {
        let Some(agent) = self.agent("remove") else {
            return;
        };
        if let Err(e) = agent.remove_input(token) {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("remove: UI agent refused the input removal: {e:?}"),
            );
        }
    }

    /// The process's windows of `task`, bottom to top ([`Tasks::set_window_sink`]); counted when no agent takes them.
    fn windows(&self, task: TaskId, windows: Vec<Shown<SpIBinder>>) {
        let Some(agent) = self.agent("windows") else {
            return;
        };
        let windows = windows
            .into_iter()
            .map(|w| UiWindow {
                input: w.input,
                layer: w.layer,
                flags: w.flags,
                frame: w.frame,
                visible: w.visible,
                touchable: w.touchable,
            })
            .collect();
        if let Err(e) = agent.windows(task.raw(), windows) {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("windows: UI agent refused the window list: {e:?}"),
            );
        }
    }
}

/// One window the session added: its client binder (what `remove` and `relayout` find it by), its title (the layer name) and its Task (the activity its `attrs.token` names). Its input channel's server end went to the app's UI agent.
struct Window {
    client: SpIBinder,
    title: String,
    task: TaskId,
    laid_out: bool,
    /// The window's SurfaceControl once its agent gave one: kept, so the layer's handle lives as long as the window.
    surface: Option<SurfaceControl>,
    /// Where the agent placed the window's layer in its Task (a new layer sits at the origin): its surface origin ([`surface_origin`]) at the last relayout the agent took.
    position: (i32, i32),
    /// The token of the input channel the agent took; None for a window without one.
    input: Option<SpIBinder>,
}

struct WindowManager {
    agents: Arc<UiAgents>,
    tasks: Arc<Tasks<SpIBinder>>,
    permissions: Arc<Permissions>,
}

/// The session openSession gives: the windows it added, and the display they lay out on.
struct Session {
    agent: RegisteredAgent,
    tasks: Arc<Tasks<SpIBinder>>,
    windows: Mutex<Vec<Window>>,
}

impl Interface for WindowManager {}

impl Interface for Session {}

impl IWindowManager for WindowManager {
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

    /// WindowManagerService.hasNavigationBar:6669-6677, for the one display: false (see the module doc).
    fn r#hasNavigationBar(&self, _display_id: i32) -> binder::Result<bool> {
        Ok(false)
    }

    /// WindowManagerService.isKeyguardLocked:3469 -> mPolicy.isKeyguardLocked, the keyguard's showing state. The desktop has no keyguard (no Android lock screen), so false.
    fn r#isKeyguardLocked(&self) -> binder::Result<bool> {
        atl_diag::answered(WINDOW_MANAGER, "isKeyguardLocked (no keyguard: false)");
        Ok(false)
    }

    /// WindowManagerService.isKeyguardSecure:3478 -> the user's lock-screen credential (LockPatternUtils.isSecure): none on the desktop, so false.
    /// Its INTERACT_ACROSS_USERS check for another user is not modelled: KeyguardManager asks for its own user only.
    fn r#isKeyguardSecure(&self, _user_id: i32) -> binder::Result<bool> {
        atl_diag::answered(WINDOW_MANAGER, "isKeyguardSecure (no credential: false)");
        Ok(false)
    }

    /// WindowManagerService.setInTouchMode:4045: records the display's mode (the next window added reads it, ADD_FLAG_IN_TOUCH_MODE) and has the dispatcher tell the display's other windows
    /// (TouchModeEvent). The caller changes its own mode locally after the call (ViewRootImpl.ensureTouchMode:7233-7242), and an error there is a RuntimeException in the app. No other app
    /// window shares this display process's input, so nothing is dispatched. An unknown display id (displayContent null, per-display focus off) updates every display: here the one.
    fn r#setInTouchMode(&self, in_touch: bool, _display_id: i32) -> binder::Result<()> {
        self.tasks.set_in_touch_mode(in_touch);
        atl_diag::answered(WINDOW_MANAGER, "setInTouchMode (answered)");
        Ok(())
    }

    /// WindowManagerService.setInTouchModeOnAllDisplays:4095: the one display.
    fn r#setInTouchModeOnAllDisplays(&self, in_touch: bool) -> binder::Result<()> {
        self.tasks.set_in_touch_mode(in_touch);
        Ok(())
    }

    /// WindowManagerService.isInTouchMode:4130: the display's mode; a display that does not exist answers config_defaultInTouchMode.
    fn r#isInTouchMode(&self, display_id: i32) -> binder::Result<bool> {
        if display_id != activity::DEFAULT_DISPLAY {
            return Ok(DEFAULT_IN_TOUCH_MODE);
        }
        Ok(self.tasks.in_touch_mode())
    }

    /// WindowManagerService.getCurrentAnimatorScale:3687-3691 with the default setting 1.0f (:1052) and animations enabled.
    fn r#getCurrentAnimatorScale(&self) -> binder::Result<f32> {
        Ok(1.0)
    }

    /// WindowManagerService.getInitialDisplayDensity:6158-6171: the display's initial density (DisplayContent.mInitialDisplayDensity), -1 for a display that does not exist. No framework
    /// caller; apps reach it by reflection (@UnsupportedAppUsage) to compare it with the current density. The one display has no forced density, so initial = current = the display model's dpi.
    fn r#getInitialDisplayDensity(&self, display_id: i32) -> binder::Result<i32> {
        Ok(initial_display_density(&self.tasks, display_id))
    }

    /// WindowManagerService.getBaseDisplayDensity:6174-6182: DisplayContent.mBaseDisplayDensity = the initial density while no density is forced (none is here), -1 for no display.
    fn r#getBaseDisplayDensity(&self, display_id: i32) -> binder::Result<i32> {
        self.r#getInitialDisplayDensity(display_id)
    }

    /// WindowManagerService.getWindowInsets:9749: the display's insets for window metrics (InsetsPolicy.getInsetsForWindowMetrics: the display's raw InsetsState, here [`display_insets`], what
    /// addToDisplayAsUser and relayout also give), and DisplayPolicy.areSystemBarsForcedConsumedLw: false (no system bars to force). Another display id has no DisplayContent: AOSP throws
    /// InvalidDisplayException there; refused and counted as IllegalArgumentException.
    fn r#getWindowInsets(
        &self,
        display_id: i32,
        _token: Option<&SpIBinder>,
        out_insets_state: &mut Option<InsetsState>,
    ) -> binder::Result<bool> {
        if display_id != activity::DEFAULT_DISPLAY {
            atl_diag::refused(
                WINDOW_MANAGER,
                &format!("getWindowInsets: no display {display_id}"),
            );
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some(format!("Display#{display_id}could not be found!")),
            ));
        }
        atl_diag::answered(WINDOW_MANAGER, "getWindowInsets");
        *out_insets_state = Some(display_insets(&self.tasks));
        Ok(false)
    }

    /// WindowManagerService.openSession:6004-6005: a session for the caller's callback, bound to the calling process (Session.java:130-141 records its pid and uid); the callback is not kept (no
    /// window event reaches the app yet).
    fn r#openSession(
        &self,
        _callback: Option<
            &Strong<dyn atl_aidl::mangled::_7_android_4_view_22_IWindowSessionCallback>,
        >,
    ) -> binder::Result<Option<Strong<dyn IWindowSession>>> {
        let agent = RegisteredAgent {
            agents: Arc::clone(&self.agents),
            process: AppProcess::calling(),
        };
        let sink = agent.clone();
        self.tasks.set_window_sink(
            agent.process.pid,
            Box::new(move |task, windows| sink.windows(task, windows)),
        );
        Ok(Some(BnWindowSession::new_binder(
            Session {
                agent,
                tasks: Arc::clone(&self.tasks),
                windows: Mutex::new(Vec::new()),
            },
            BinderFeatures::default(),
        )))
    }
}

impl Session {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Window>> {
        // a poisoned list still holds the windows
        self.windows.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

/// WindowManagerService.addWindow's result of a window it added (addWindowInner :1927-1935): ADD_OKAY plus each flag whose condition holds. ViewRootImpl.setView reads them into
/// mAttachInfo.mAlwaysConsumeSystemBars, mAddedTouchMode (the touch mode its first traversal starts in: without it every app starts out of touch mode and draws focus highlights) and mAppVisible.
fn add_result(
    system_bars_forced_consumed: bool,
    in_touch_mode: bool,
    app_client_visible: bool,
) -> i32 {
    let mut res = ADD_OKAY;
    if system_bars_forced_consumed {
        res |= ADD_FLAG_ALWAYS_CONSUME_SYSTEM_BARS;
    }
    if in_touch_mode {
        res |= ADD_FLAG_IN_TOUCH_MODE;
    }
    if app_client_visible {
        res |= ADD_FLAG_APP_VISIBLE;
    }
    res
}

/// The initial density of display `display_id` (getInitialDisplayDensity): the display model's dpi for the one display, [`NO_DISPLAY_DENSITY`] for any other id.
fn initial_display_density<C: Clone + PartialEq>(tasks: &Tasks<C>, display_id: i32) -> i32 {
    if display_id != activity::DEFAULT_DISPLAY {
        return NO_DISPLAY_DENSITY;
    }
    tasks.display().dpi
}

/// The display's bounds: the insets' display frame (InsetsState is the display's, DisplayContent).
fn display_rect<C: Clone + PartialEq>(tasks: &Tasks<C>) -> Rect {
    let display = tasks.display();
    rect(0, 0, display.width, display.height)
}

/// A window's Task size. A window sits on a Task that exists (its token names one, and Tasks are never removed), so no size is a broken invariant that a client's call can reach:
/// refused and counted, never a panic (a panic in a system service takes every app down).
fn size_of<C: Clone + PartialEq>(
    tasks: &Tasks<C>,
    task: TaskId,
    call: &str,
) -> binder::Result<TaskSize> {
    tasks.size(task).ok_or_else(|| {
        atl_diag::refused(
            WINDOW_SESSION,
            &format!("{call}: the window's Task has no size"),
        );
        StatusCode::BAD_VALUE.into()
    })
}

/// A Task's bounds from the origin (tasks.rs): freeform, so the windows' bounds, not the display's.
fn task_rect(tasks: &Tasks<SpIBinder>, task: TaskId, call: &str) -> binder::Result<Rect> {
    let size = size_of(tasks, task, call)?;
    Ok(rect(0, 0, size.width, size.height))
}

/// The display's insets, without a window: none (no system bars, no cutout), the display frame.
fn display_insets<C: Clone + PartialEq>(tasks: &Tasks<C>) -> InsetsState {
    InsetsState {
        display_frame: display_rect(tasks),
        rounded_corner_frame: display_rect(tasks),
        seq: 0,
        sources: Vec::new(),
    }
}

/// The insets the window `client` sees: the display's, plus the IME source, visible while the input method is shown for this window.
/// The desktop input method covers nothing of the window, so it is AOSP's floating IME: a zero frame (InsetsPolicy.adjustVisibilityForIme's "pretending we're in floating mode"), which lays nothing out.
/// No InsetsSourceControl goes with it: without one the client takes the source's visibility as is (InsetsSourceConsumer.applyLocalVisibilityOverride).
fn window_insets<C: Clone + PartialEq>(tasks: &Tasks<C>, client: &C) -> InsetsState {
    let (visible, seq) = tasks.ime_state(client);
    let mut state = display_insets(tasks);
    state.seq = seq;
    state.sources = vec![InsetsSource {
        id: ID_IME,
        r#type: TYPE_IME,
        frame: rect(0, 0, 0, 0),
        visible_frame: None,
        visible,
        flags: 0,
        side_hint: SIDE_NONE,
        bounding_rects: None,
    }];
    state
}

/// The null InsetsSourceControl.Array (mControls null, its sequence 0): no source has a control.
fn no_controls() -> InsetsSourceControl_Array {
    InsetsSourceControl_Array {
        controls_count: -1,
        seq: 0,
    }
}

/// Each window in `clients` gets `IWindow.insetsControlChanged` (oneway) with its insets as they are now (WindowState.notifyInsetsControlChanged).
pub(crate) fn notify_insets(tasks: &Tasks<SpIBinder>, clients: Vec<SpIBinder>) {
    for client in clients {
        let window = match client
            .clone()
            .into_interface::<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>()
        {
            Ok(window) => window,
            Err(e) => {
                atl_diag::answered(
                    WINDOW_SESSION,
                    &format!("insetsControlChanged: client is not an IWindow: {e:?}"),
                );
                continue;
            }
        };
        let state = window_insets(tasks, &client);
        if let Err(e) = window.r#insetsControlChanged(Some(&state), Some(&no_controls())) {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("insetsControlChanged: IWindow refused: {e:?}"),
            );
        }
    }
}

impl Placement {
    /// The add's placement: the LayoutParams fields the frame and the surface position depend on, nothing requested yet.
    fn of(a: &WindowManager_LayoutParams) -> Self {
        Placement {
            r#type: a.r#type,
            gravity: a.gravity,
            x: a.x,
            y: a.y,
            size: (a.width, a.height),
            requested: (0, 0),
            surface_inset: (a.surface_insets.left, a.surface_insets.top),
            flags: a.flags,
            dim_amount: a.dim_amount,
        }
    }
}

/// The frames of a window in a Task whose bounds are `task` (WindowLayout.computeFrames, WindowLayout.java:66-275, for a freeform window with no insets and no cutout):
/// display frame = window bounds (:86-87, the Task's bounds) = parent frame (:90); the frame is window_layout::frame. The same function answers relayout and `resized`,
/// so a window's frames never depend on which of the two reported last.
fn client_frames(p: Placement, task: Rect, seq: i32) -> ClientWindowFrames {
    let (l, t, r, b) =
        crate::window_layout::frame(&p, (task.left, task.top, task.right, task.bottom));
    let frame = rect(l, t, r, b);
    ClientWindowFrames {
        frame,
        display_frame: task.clone(),
        parent_frame: task,
        attached_frame: None,
        is_parent_frame_clipped_by_display_cutout: false,
        compat_scale: COMPAT_SCALE_NONE,
        seq,
    }
}

/// A rect as `l,t wxh` for the diagnostic lines.
fn show_rect(r: &Rect) -> String {
    format!(
        "{},{} {}x{}",
        r.left,
        r.top,
        r.right.wrapping_sub(r.left),
        r.bottom.wrapping_sub(r.top)
    )
}

/// AOSP InputChannel.openInputChannelPair (InputTransport.cpp:355-378): a SOCK_SEQPACKET pair, both ends with the buffer sizes above. The first fd is the server end, the second
/// the client end (the app's). Close-on-exec, so no child of atld inherits either end.
fn open_input_pair() -> Result<(OwnedFd, OwnedFd), StatusCode> {
    let (server, client) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::SEQPACKET,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|_| StatusCode::UNKNOWN_ERROR)?;
    for fd in [&server, &client] {
        rustix::net::sockopt::set_socket_send_buffer_size(fd, SOCKET_BUFFER_SIZE)
            .map_err(|_| StatusCode::UNKNOWN_ERROR)?;
        rustix::net::sockopt::set_socket_recv_buffer_size(fd, SOCKET_BUFFER_SIZE)
            .map_err(|_| StatusCode::UNKNOWN_ERROR)?;
    }
    Ok((server, client))
}

impl IWindowSession for Session {
    /// WindowManagerService.addWindow for a window of the one display: the window is recorded by its client binder and its Task (the activity its `attrs.token` names); a window that takes
    /// input gets an input channel (the client end returned, the server end handed to the app's UI agent). Refused: a call without the window or its attributes (counted, BAD_VALUE); a token
    /// no activity was bound to, or one of a Task another process shows (each counted, ADD_BAD_APP_TOKEN).
    fn r#addToDisplayAsUser(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        attrs: Option<&WindowManager_LayoutParams>,
        _view_visibility: i32,
        _layer_stack_id: i32,
        _user_id: i32,
        requested_visible_types: i32,
        out_input_channel: &mut Option<InputChannel>,
        insets_state: &mut Option<InsetsState>,
        active_controls: &mut Option<InsetsSourceControl_Array>,
        attached_frame: &mut Option<Rect>,
        size_compat_scale: &mut Option<Vec<f32>>,
    ) -> binder::Result<i32> {
        let (Some(window), Some(attrs)) = (window, attrs) else {
            atl_diag::refused(
                WINDOW_SESSION,
                "addToDisplayAsUser: no window or LayoutParams",
            );
            return Err(StatusCode::BAD_VALUE.into());
        };
        // a sub-window (a PopupWindow's panel) names its parent window by that window's IWindow and lives in the parent's Task (WindowManagerService.addWindow: windowForClientLocked,
        // else ADD_BAD_SUBWINDOW_TOKEN)
        let sub_window = (FIRST_SUB_WINDOW..=LAST_SUB_WINDOW).contains(&attrs.r#type);
        let task = if sub_window {
            attrs.token.as_ref().and_then(|parent| {
                self.lock()
                    .iter()
                    .find(|w| w.client == *parent)
                    .map(|w| w.task)
            })
        } else {
            self.tasks.task_of_token(attrs.token.as_ref())
        };
        let Some((task, window_token)) = task.zip(attrs.token.clone()) else {
            if sub_window {
                atl_diag::refused(
                    WINDOW_SESSION,
                    "addToDisplayAsUser: the sub-window's token names no window of the session",
                );
                return Ok(ADD_BAD_SUBWINDOW_TOKEN);
            }
            atl_diag::refused(
                WINDOW_SESSION,
                "addToDisplayAsUser: the window's token names no activity's Task",
            );
            return Ok(ADD_BAD_APP_TOKEN);
        };
        // a Task's windows are its host process's and its viewers' (a callee of another package or process shows the Task as a child toplevel of the host's window, W1: the in-app compositor
        // keeps one toplevel per process and Task); a process that shows no part of the Task has no window in it, as with a token the process may not use (BadTokenException)
        if !self.tasks.shows(task, self.agent.process.pid) {
            atl_diag::refused(
                WINDOW_SESSION,
                "addToDisplayAsUser: window of a process that does not show the Task",
            );
            activity::log(format_args!(
                "window refused {}: task {} is not shown by this process",
                attrs.title.as_deref().unwrap_or(""),
                task.raw()
            ));
            return Ok(ADD_BAD_APP_TOKEN);
        }
        // every window but an INPUT_FEATURE_NO_INPUT_CHANNEL one gets a channel (WindowManagerService.addWindow -> openInputChannel), a NOT_TOUCHABLE toast too: ViewRootImpl.setView
        // builds its input receiver on whatever channel it passed in. The window takes input once a relayout puts it in the published list.
        let (channel, input) = if attrs.input_features & INPUT_FEATURE_NO_INPUT_CHANNEL == 0 {
            let (server, client) = open_input_pair()?;
            // InputChannel.openInputChannelPair gives both ends a token; InputChannelCore reads it non-null (libinput readStrongBinder)
            let token = crate::token::new();
            // the server end is the app's: its UI agent publishes the window's input on it (no system InputDispatcher), keyed by the token as AOSP's dispatcher keys a connection
            let given = self.agent.give_input_server(task, token.clone(), server);
            let channel = InputChannel {
                core: Some(InputChannelCore {
                    name: attrs.title.clone(),
                    fd: Arc::new(client),
                    token: Some(token.clone()),
                }),
            };
            (channel, given.then_some(token))
        } else {
            (InputChannel::default(), None)
        };
        self.tasks.add_window(
            task,
            window.as_binder(),
            input.clone(),
            self.agent.process.pid,
            Placement::of(attrs),
            window_token,
        );
        self.lock().push(Window {
            client: window.as_binder(),
            title: attrs.title.clone().unwrap_or_default(),
            task,
            laid_out: false,
            surface: None,
            position: (0, 0),
            input,
        });
        *out_input_channel = Some(channel);
        self.tasks
            .set_ime_requested(&window.as_binder(), requested_visible_types & TYPE_IME != 0);
        *insets_state = Some(window_insets(&self.tasks, &window.as_binder()));
        *active_controls = None;
        *attached_frame = Some(Rect::default());
        *size_compat_scale = Some(vec![COMPAT_SCALE_NONE]);
        // one line per add: what the app asked for and the Task it lands in, the evidence a misplaced window is read from
        activity::log(format_args!(
            "window add {} type {} attrs {}x{} gravity {:#x} at {},{} flags {:#x} dim {} surface_insets {:?} task {}",
            attrs.title.as_deref().unwrap_or(""),
            attrs.r#type,
            attrs.width,
            attrs.height,
            attrs.gravity,
            attrs.x,
            attrs.y,
            attrs.flags,
            attrs.dim_amount,
            attrs.surface_insets,
            show_rect(&task_rect(&self.tasks, task, "addToDisplayAsUser")?),
        ));
        // WMS dispatches the app's visibility to its windows (WindowState's app visibility): ViewRootImpl draws only while its app is visible, and it starts out not.
        if let Err(e) = window.r#dispatchAppVisibility(true) {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("addToDisplayAsUser: dispatchAppVisibility refused: {e:?}"),
            );
        }
        // the activity is client-visible: every activity that adds a window is shown (the dispatch above); no system bars to force (as getWindowInsets)
        Ok(add_result(false, self.tasks.in_touch_mode(), true))
    }

    /// WindowManagerService.relayoutWindow for a window added by this session: the client frames and the display's configuration, the surface the UI agent gives (none
    /// until the composer), the insets. The first relayout reports RELAYOUT_RES_FIRST_TIME. Refused: a window this session did not add (counted, BAD_VALUE).
    fn r#relayout(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        attrs: Option<&WindowManager_LayoutParams>,
        requested_width: i32,
        requested_height: i32,
        view_visibility: i32,
        _flags: i32,
        _seq: i32,
        _last_sync_seq_id: i32,
        out_relayout_result: &mut Option<WindowRelayoutResult>,
    ) -> binder::Result<i32> {
        let Some(window) = window else {
            atl_diag::refused(WINDOW_SESSION, "relayout: no window");
            return Err(StatusCode::BAD_VALUE.into());
        };
        let client = window.as_binder();
        let (first, pending, task, title) = {
            let mut windows = self.lock();
            let Some(record) = windows.iter_mut().find(|w| w.client == client) else {
                atl_diag::refused(WINDOW_SESSION, "relayout: window not added by this session");
                return Err(StatusCode::BAD_VALUE.into());
            };
            let first = !record.laid_out;
            record.laid_out = true;
            (
                first,
                record.surface.is_none().then(|| record.title.clone()),
                record.task,
                record.title.clone(),
            )
        };
        // relayout carries the LayoutParams only when they changed (ViewRootImpl sends null otherwise); WMS keeps the window's own (WindowState.mAttrs) and the requested size
        // (mRequestedWidth/Height), which `resized` lays out with again
        let previous = self.tasks.placement(&client).unwrap_or_default();
        let placement = Placement {
            requested: (requested_width, requested_height),
            ..attrs.map_or(previous, Placement::of)
        };
        self.tasks.set_placement(&client, placement);
        // The agent is another process, asked without the windows lock. A window gets its surface once; a failed call is asked again at the next relayout.
        let created = pending.and_then(|title| self.agent.window_surface(task, &title));
        if let Some(surface) = &created
            && let Some(record) = self.lock().iter_mut().find(|w| w.client == client)
        {
            record.surface = Some(surface.clone());
        }
        // every relayout returns the window's surface once it has one (the client keeps its copy only while the reply carries it); RELAYOUT_RES_SURFACE_CHANGED marks the creation
        // frames.seq is the services' own sequence, one with `resized`'s, never the caller's relayout `seq` (WindowState.fillClientWindowFramesAndConfiguration, WindowState.java:3531): the client swaps a reply
        // older than the frames it last saw for those (ViewRootImpl.onClientWindowFramesChanged), so a relaunched activity would lay out at its old size. Taken before the size: a later seq never carries an older one.
        let frame_seq = self.tasks.next_seq();
        let frames = client_frames(
            placement,
            task_rect(&self.tasks, task, "relayout")?,
            frame_seq,
        );
        let (surface, placed) = {
            let windows = self.lock();
            let record = windows.iter().find(|w| w.client == client);
            (
                record.and_then(|w| w.surface.clone()),
                record.map(|w| w.position),
            )
        };
        // the window's layer goes to its surface origin (WindowState.updateSurfacePosition), asked without the windows lock; a refused call is asked again at the next relayout
        let frame = &frames.frame;
        let origin = crate::window_layout::surface_origin(&placement, (frame.left, frame.top));
        if let Some(layer_id) = surface
            .as_ref()
            .and_then(|s| s.native.as_ref())
            .map(|n| n.layer_id)
            && placed != Some(origin)
            && self.agent.place(layer_id, origin)
            && let Some(record) = self.lock().iter_mut().find(|w| w.client == client)
        {
            record.position = origin;
            // the line run-apk / a gate reads the placement from: the frame the window now shows, in its Task, and its layer's origin
            activity::log(format_args!(
                "window {} placed at {},{} size {}x{} surface at {},{}",
                record.title,
                frame.left,
                frame.top,
                frame.right.wrapping_sub(frame.left),
                frame.bottom.wrapping_sub(frame.top),
                origin.0,
                origin.1
            ));
        }
        // every relayout: a Task resize reaches the frame only through the client's relayout after `resized`. The layer's z and visibility and the input targeting follow the published list.
        let visible = view_visibility == VIEW_VISIBLE;
        let layer = surface
            .as_ref()
            .and_then(|s| s.native.as_ref())
            .map(|n| n.layer_id);
        self.tasks.update_window(&client, |w| {
            w.visible = visible;
            w.frame = [frame.left, frame.top, frame.right, frame.bottom];
            w.layer = layer;
        });
        // the dim follows every relayout (a resize relayouts too, with new Task bounds); a window that stopped dimming or showing drops its dim layer
        if let Some(layer_id) = surface
            .as_ref()
            .and_then(|s| s.native.as_ref())
            .map(|n| n.layer_id)
            && (placement.dim() > 0.0 || previous.dim() > 0.0)
        {
            if placement.dim() == 0.0 {
                self.agent.dim(layer_id, 0.0, &frames.parent_frame);
            }
            self.agent
                .place_dims(&self.tasks, task, &frames.parent_frame);
        }
        let display = self.tasks.display();
        let size = size_of(&self.tasks, task, "relayout")?;
        let surface_changed = created.is_some();
        // one line per relayout: the frames the client lays out in
        activity::log(format_args!(
            "window relayout {} requested {}x{} frame {} display_frame {} parent_frame {}",
            title,
            requested_width,
            requested_height,
            show_rect(&frames.frame),
            show_rect(&frames.display_frame),
            show_rect(&frames.parent_frame),
        ));
        *out_relayout_result = Some(WindowRelayoutResult {
            frames,
            merged_configuration: MergedConfiguration {
                // WindowState.getProcessGlobalConfiguration: the session's process configuration (ViewRootImpl hands a differing global to the process)
                global: activity::process_configuration(&self.tasks, self.agent.process.pid),
                override_config: activity::sent_task_override(&self.tasks, &display, task, size),
                merged: activity::configuration_of_task(&self.tasks, &display, task, size),
            },
            surface_control: surface.unwrap_or_default(),
            insets_state: window_insets(&self.tasks, &client),
            active_controls: no_controls(),
            sync_seq_id: 0,
            activity_window_info: None,
        });
        let mut result = 0;
        if first {
            result |= RELAYOUT_RES_FIRST_TIME;
        }
        if surface_changed {
            result |= RELAYOUT_RES_SURFACE_CHANGED;
        }
        Ok(result)
    }

    /// Session.relayoutAsync (Session.java:289-295; IWindowSession.aidl:110 `oneway`): the relayout above with outRelayoutResult null. One path with it: the reply is dropped, and no error reaches the client (oneway).
    fn r#relayoutAsync(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        attrs: Option<&WindowManager_LayoutParams>,
        requested_width: i32,
        requested_height: i32,
        view_visibility: i32,
        flags: i32,
        seq: i32,
        last_sync_seq_id: i32,
    ) -> binder::Result<()> {
        // one counter line per call: the resize and dialog gates count the served calls (`relayout_async_check`)
        atl_diag::answered(WINDOW_SESSION, "relayoutAsync");
        self.r#relayout(
            window,
            attrs,
            requested_width,
            requested_height,
            view_visibility,
            flags,
            seq,
            last_sync_seq_id,
            &mut None,
        )
        .map(|_| ())
    }

    /// Session.updateRequestedVisibleTypes (Session.java:696-715) -> InsetsStateController.onRequestedVisibleTypesChanged: of the types only ime() has a source here. While the window is the IME input
    /// target, the source takes its requested visibility (InsetsSourceProvider.updateClientVisibility) and the window is told. A window this session does not hold is ignored, counted.
    fn r#updateRequestedVisibleTypes(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        requested_visible_types: i32,
        _ime_stats_token: Option<&ImeTracker_Token>,
    ) -> binder::Result<()> {
        let client = window.map(|w| w.as_binder());
        let Some(client) = client.filter(|c| self.lock().iter().any(|w| w.client == *c)) else {
            atl_diag::answered(
                WINDOW_SESSION,
                "updateRequestedVisibleTypes: not this session's window",
            );
            return Ok(());
        };
        let ime = requested_visible_types & TYPE_IME != 0;
        // one line per request: what the input method's visibility follows
        activity::log(format_args!("window requested ime {ime}"));
        notify_insets(&self.tasks, self.tasks.set_ime_requested(&client, ime));
        Ok(())
    }

    /// Session.setInsets -> WindowManagerService.setInsetsWindow: of the given insets only the touchable region has a consumer (no window's content or visible insets lay anything out here).
    fn r#setInsets(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        touchable_insets: i32,
        content_insets: Option<&Rect>,
        visible_insets: Option<&Rect>,
        touchable_region: Option<&Region>,
    ) -> binder::Result<()> {
        let insets =
            |r: Option<&Rect>| r.map(|r| Touchable::Insets([r.left, r.top, r.right, r.bottom]));
        let touchable = match touchable_insets {
            TOUCHABLE_INSETS_FRAME => Some(Touchable::Frame),
            TOUCHABLE_INSETS_CONTENT => insets(content_insets),
            TOUCHABLE_INSETS_VISIBLE => insets(visible_insets),
            TOUCHABLE_INSETS_REGION => touchable_region.map(|region| {
                Touchable::Region(
                    region
                        .rects
                        .iter()
                        .map(|r| [r.left, r.top, r.right, r.bottom])
                        .collect(),
                )
            }),
            _ => None,
        };
        let (Some(window), Some(touchable)) = (window, touchable) else {
            atl_diag::refused(
                WINDOW_SESSION,
                "setInsets: no window or insets for the mode",
            );
            return Err(StatusCode::BAD_VALUE.into());
        };
        self.tasks
            .update_window(&window.as_binder(), |w| w.touchable = touchable);
        Ok(())
    }

    /// Session.clearTouchableRegion: the frame again.
    fn r#clearTouchableRegion(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
    ) -> binder::Result<()> {
        let Some(window) = window else {
            atl_diag::refused(WINDOW_SESSION, "clearTouchableRegion: no window");
            return Err(StatusCode::BAD_VALUE.into());
        };
        self.tasks
            .update_window(&window.as_binder(), |w| w.touchable = Touchable::Frame);
        Ok(())
    }

    /// Session.setOnBackInvokedCallbackInfo -> WindowState.setOnBackInvokedCallbackInfo: the system's copy of the window's top back callback, which serves the system's back gesture and
    /// predictive-back animation. ATL shows neither: BACK reaches the app as a key, and ViewRootImpl's NativePreImeInputStage calls the top callback in-process. Accepted and counted (`answered`).
    fn r#setOnBackInvokedCallbackInfo(
        &self,
        _window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        _info: Option<&OnBackInvokedCallbackInfo>,
    ) -> binder::Result<()> {
        atl_diag::answered(WINDOW_SESSION, "setOnBackInvokedCallbackInfo");
        Ok(())
    }

    /// WindowManagerService.removeWindow: the window leaves the session, and its input channel leaves the app's dispatcher (WindowState.removeImmediately -> disposeInputChannel -> InputDispatcher::removeInputChannel), asked
    /// without the windows lock. A window the session does not hold is nothing to remove (AOSP does nothing for an unknown window either).
    fn r#remove(&self, client_token: Option<&SpIBinder>) -> binder::Result<()> {
        let Some(token) = client_token else {
            atl_diag::refused(WINDOW_SESSION, "remove: no client token");
            return Err(StatusCode::BAD_VALUE.into());
        };
        let (removed, layers, titles): (Vec<SpIBinder>, Vec<i32>, Vec<String>) = {
            let mut windows = self.lock();
            let mine = || windows.iter().filter(|w| w.client == *token);
            let inputs = mine().filter_map(|w| w.input.clone()).collect();
            let layers = mine()
                .filter_map(|w| w.surface.as_ref()?.native.as_ref().map(|n| n.layer_id))
                .collect();
            let titles = mine().map(|w| w.title.clone()).collect();
            windows.retain(|w| w.client != *token);
            (inputs, layers, titles)
        };
        // one line per window that left its Task: the dialog gate's back case reads it (the window goes away when its activity finishes)
        for title in titles {
            activity::log(format_args!("window {title} removed"));
        }
        // the dim goes with the window (Dimmer drops the dim layer of a window that no longer dims)
        let dimmed = self.tasks.placement(token).is_some_and(|p| p.dim() > 0.0);
        if dimmed {
            for layer_id in layers {
                self.agent.dim(layer_id, 0.0, &rect(0, 0, 0, 0));
            }
        }
        let task = self.tasks.remove_window(token);
        // the window below that dims takes the Task's dim back
        if dimmed && let Some((task, size)) = task.and_then(|t| Some((t, self.tasks.size(t)?))) {
            self.agent
                .place_dims(&self.tasks, task, &rect(0, 0, size.width, size.height));
        }
        for input in removed {
            self.agent.remove_input(input);
        }
        Ok(())
    }

    /// WindowManagerService.finishDrawingWindow (WindowManagerService.java:2879-2903) -> WindowState.finishDrawing (WindowState.java:5645-5703): with no sync active the post-draw Transaction
    /// reaches WindowStateAnimator.finishDrawingLocked (:251-252), merged into the window's pending transaction, which the traversal requestTraversal asks for applies to SurfaceFlinger.
    /// Here the app's composer is that SurfaceFlinger: the Transaction goes to it unchanged (bytes + objects, never decoded here) and applies with its next tick.
    /// Not modelled: BLAST sync groups (mPrepareSyncSeqId, so `seq_id` is unread and no buffer is dropped as out of date), draw handlers, AsyncRotationController, the draw state machine
    /// (mDrawState / commitFinishDrawingLocked) and `sanitize` (the composer only serves its own app). A window this session does not hold is ignored, counted (windowForClientLocked: null).
    fn r#finishDrawing(
        &self,
        window: Option<&Strong<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>>,
        post_draw: Option<&SurfaceControl_Transaction>,
        _seq_id: i32,
    ) -> binder::Result<()> {
        let known = window.is_some_and(|w| {
            let client = w.as_binder();
            self.lock().iter().any(|x| x.client == client)
        });
        if !known {
            atl_diag::answered(WINDOW_SESSION, "finishDrawing: not this session's window");
            return Ok(());
        }
        let Some(t) = post_draw.filter(|t| t.present) else {
            return Ok(());
        };
        let Some(agent) = self.agent.agent("finishDrawing") else {
            return Ok(());
        };
        if let Err(e) = agent.post_draw_transaction(t) {
            atl_diag::answered(
                WINDOW_SESSION,
                &format!("finishDrawing: UI agent refused the post-draw transaction: {e:?}"),
            );
        }
        Ok(())
    }
}

/// A new window service binder: the Tasks (which own the display every session lays out on) and the table of UI agents (system_services.rs gives it the registry's).
pub fn new_binder(
    agents: Arc<UiAgents>,
    tasks: Arc<Tasks<SpIBinder>>,
    permissions: Arc<Permissions>,
) -> SpIBinder {
    // finishDrawing's Transaction codec finds where the Transaction ends with libgui's reader (atl-parcelables cannot link it)
    SurfaceControl_Transaction_codec::set_framer(Transaction::frame);
    BnWindowManager::new_binder(
        WindowManager {
            agents,
            tasks,
            permissions,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}

/// `task` changed size: each of its windows gets `IWindow.resized` (oneway) with the frames, merged configuration and insets of the new size. Returns the windows told.
/// AOSP's WindowState.reportResized (WindowState.java:3584) sends the same call; it skips a relaunching activity (`inRelaunchingActivity`), so callers do too (activity.rs task_resized, relaunch_finished).
/// forceLayout is set so the app relayouts with the new frames; reportDraw is false: no BLAST sync or draw state is modelled (Session::finishDrawing).
pub fn notify_resized(tasks: &Tasks<SpIBinder>, task: TaskId) -> usize {
    let display = tasks.display();
    let Ok(size) = size_of(tasks, task, "resized") else {
        return 0;
    };
    let clients = tasks.windows_of(task);
    for (client, placement) in &clients {
        // global = the window's process configuration (WindowState.getProcessGlobalConfiguration); ViewRootImpl hands a differing one to the process
        let global = match tasks.window_pid(client) {
            Some(pid) => activity::process_configuration(tasks, pid),
            None => activity::global_configuration(
                &display,
                tasks.locale(),
                tasks.night(),
                tasks.touchscreen(),
            ),
        };
        let merged = MergedConfiguration {
            global,
            override_config: activity::sent_task_override(tasks, &display, task, size),
            merged: activity::configuration_of_task(tasks, &display, task, size),
        };
        let window = match client
            .clone()
            .into_interface::<dyn atl_aidl::mangled::_7_android_4_view_7_IWindow>()
        {
            Ok(window) => window,
            Err(e) => {
                atl_diag::answered(
                    WINDOW_SESSION,
                    &format!("resized: client is not an IWindow: {e:?}"),
                );
                continue;
            }
        };
        // a popup keeps its requested size and gravity, a MATCH_PARENT window takes the new bounds (client_frames, as relayout)
        let frames = client_frames(
            *placement,
            rect(0, 0, size.width, size.height),
            tasks.next_seq(),
        );
        let insets = window_insets(tasks, client);
        if let Err(e) = window.r#resized(
            Some(&frames),
            false,
            Some(&merged),
            Some(&insets),
            true,
            false,
            activity::DEFAULT_DISPLAY,
            0,
            false,
            None,
        ) {
            atl_diag::answered(WINDOW_SESSION, &format!("resized: IWindow refused: {e:?}"));
        }
    }
    clients.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_agents::tests_support::recording_agent;

    /// The pid of the process showing the test's Task (any: nothing here reads it).
    const HOST: i32 = 4321;
    use atl_services_types::display_model::DisplayModel;

    /// Two processes of one uid (WeChat's main and `:push`) register in either order: a window of a session opened by process A asks A's agent for its layer, never B's.
    #[test]
    fn a_session_asks_its_own_process_agent_whatever_registered_last() {
        const UID: u32 = 10_003;
        let a = AppProcess { uid: UID, pid: 200 };
        let b = AppProcess { uid: UID, pid: 300 };
        for a_first in [true, false] {
            let agents = Arc::new(UiAgents::default());
            let ((agent_a, asked_a), (agent_b, asked_b)) = (recording_agent(), recording_agent());
            let mut order = vec![(a, agent_a), (b, agent_b)];
            if !a_first {
                order.reverse();
            }
            for (p, agent) in order {
                let (composer, _) = recording_agent();
                agents.insert(p, agent, composer).expect("insert");
            }
            let session_a = RegisteredAgent {
                agents: Arc::clone(&agents),
                process: a,
            };
            // the recording agent refuses the layer (no compositor behind it): what is judged is who was asked
            assert!(
                session_a
                    .window_surface(TaskId::from_raw(1).expect("a positive TaskId"), "main")
                    .is_none()
            );
            assert_eq!(*asked_a.lock().expect("a"), ["main"], "a_first={a_first}");
            assert!(asked_b.lock().expect("b").is_empty(), "a_first={a_first}");
        }
    }

    /// Each flag set exactly when its condition holds. Expected bits: WindowManagerGlobal.java:117-124 (IN_TOUCH_MODE 0x1, APP_VISIBLE 0x2, ALWAYS_CONSUME_SYSTEM_BARS 0x4); ADD_OKAY 0.
    #[test]
    fn add_result_mirrors_each_flag() {
        assert_eq!(add_result(false, false, false), 0);
        assert_eq!(add_result(false, true, true), 0x3);
        assert_eq!(add_result(false, true, false), 0x1);
        assert_eq!(add_result(true, false, false), 0x4);
    }

    /// The display starts in touch mode (config_defaultInTouchMode true), setInTouchMode moves it, and what the next add returns follows it: one source of truth.
    #[test]
    fn touch_mode_starts_on_and_follows_set() {
        let tasks =
            Tasks::<u32>::new(DisplayModel::default(), None, None).expect("the default display");
        assert!(tasks.in_touch_mode());
        tasks.set_in_touch_mode(false);
        assert_eq!(add_result(false, tasks.in_touch_mode(), true) & 0x1, 0);
        tasks.set_in_touch_mode(true);
        assert_eq!(add_result(false, tasks.in_touch_mode(), true) & 0x1, 0x1);
    }

    /// A window's IME source is visible only while the window is the IME input target and requests ime(): not before either, not after a hide, a focus move or its removal. A floating IME's zero frame; each state has a later seq.
    #[test]
    fn a_windows_ime_source_is_visible_while_the_input_method_is_shown_for_it() {
        let tasks =
            Tasks::<u32>::new(DisplayModel::default(), None, None).expect("the default display");
        let task = TaskId::from_raw(1).expect("a positive TaskId");
        tasks.add_window(task, 10, None, 40, Placement::default(), 1);
        tasks.add_window(task, 20, None, 40, Placement::default(), 1);
        let visible = |client: u32| {
            let state = window_insets(&tasks, &client);
            let [source] = state.sources.as_slice() else {
                panic!("one source, the IME's: {:?}", state.sources);
            };
            // InsetsSource.ID_IME, WindowInsets.Type.ime()
            assert_eq!((source.id, source.r#type), (3, 8));
            assert_eq!(source.frame, rect(0, 0, 0, 0));
            source.visible
        };
        assert!(!visible(10));
        assert!(
            tasks.set_ime_requested(&10, true).is_empty(),
            "no target yet"
        );
        assert!(!visible(10));
        assert_eq!(tasks.set_ime_target(10), [10]);
        assert!(visible(10) && !visible(20));
        assert_eq!(tasks.set_ime_requested(&10, false), [10], "hide");
        assert!(!visible(10));
        assert_eq!(tasks.set_ime_requested(&10, true), [10]);
        assert_eq!(tasks.set_ime_target(20), [10], "focus moved");
        assert!(!visible(10) && !visible(20));
        assert_eq!(tasks.set_ime_target(10), [10]);
        tasks.remove_window(&10);
        assert!(!visible(10));
        let before = window_insets(&tasks, &20).seq;
        assert!(window_insets(&tasks, &20).seq > before);
    }

    /// The one display answers the density it was built with (a display model at 320 dpi -> 320, not a constant); any other display id answers -1 (WindowManagerService.java:6170).
    #[test]
    fn initial_density_is_the_display_models() {
        let display = DisplayModel {
            dpi: 320,
            ..DisplayModel::default()
        };
        let tasks = Tasks::<u32>::new(display, None, None).expect("the test display");
        assert_eq!(
            initial_display_density(&tasks, activity::DEFAULT_DISPLAY),
            320
        );
        assert_eq!(initial_display_density(&tasks, 1), -1);
    }

    /// The missing-Task path: no size is refused (BAD_VALUE) and counted, never a panic; a created Task answers its size.
    #[test]
    fn size_of_refuses_a_task_without_a_size() {
        let tasks =
            Tasks::<u32>::new(DisplayModel::default(), None, None).expect("the default display");
        let refused = |label: &str| {
            atl_diag::counts()
                .into_iter()
                .find(|c| c.0 == atl_diag::REFUSED && c.1.ends_with(&format!(".{label}")))
                .map(|c| c.2)
        };
        let label = "size-of-test: the window's Task has no size";
        assert_eq!(refused(label), None);
        let unknown = TaskId::from_raw(7).expect("a positive TaskId");
        assert!(size_of(&tasks, unknown, "size-of-test").is_err());
        assert_eq!(refused(label), Some(1));
        let size = TaskSize {
            width: 750,
            height: 900,
        };
        let task = tasks.new_task(1, "com.example.app", HOST, size);
        assert_eq!(size_of(&tasks, task, "size-of-test").ok(), Some(size));
    }
}
