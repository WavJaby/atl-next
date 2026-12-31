// SPDX-License-Identifier: AGPL-3.0-or-later
//! The Tasks of the one display (plan `Lifecycle / windows`: freeform, one Task = one toplevel window). A Task's size is its toplevel's content size in physical pixels (`Task.setBounds`, Task.java:2786; the compositor's configure plays the Shell's `wct.setBounds`, VeiledResizeTaskPositioner.java:188). The display ([`DisplayModel`]) is computed from the reported monitor and the declaration, if any ([`DisplayModel::of`]): a window's size never changes it.
//! A Task is keyed by its [`TaskId`], which the services assign when the launch that makes the Task attaches its process (activity.rs). An activity's token names its Task (ActivityRecord.task), and a window names its Task by its `attrs.token` (window.rs). The owner uid is kept for the checks the registry makes (registry_service.rs), never as a key.
//! The table also keeps the IWindow client of each window of a Task, so a size change reaches them (window.rs `notify_resized`).
//! The table is generic over the handle `C` (the services use SpIBinder): handles are cloned and compared by equality, so the table and its tests build without the converter feature, which the test step needs.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::desktop_bounds::{ActivityInput, Rect, initial_bounds};
use crate::display_rotation;
use crate::night::Night;
use crate::window_order::{self, Touchable};
use atl_services_types::compositor_registry::Splash;
use atl_services_types::display_model::{DENSITY_DEFAULT, Declaration, DisplayModel, ROTATION_0};

/// A Task's identity, assigned by the services (positive). The wire carries it as an i32: compositor_registry SET_BOUNDS and the IUiAgent TASK transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TaskId(i32);

impl TaskId {
    /// The number the wire carries.
    pub fn raw(self) -> i32 {
        self.0
    }

    /// The Task a wire number names; None for a number no Task has (zero or negative).
    pub fn from_raw(raw: i32) -> Option<Self> {
        (raw > 0).then_some(TaskId(raw))
    }
}

/// A Task's size: the toplevel's content size in physical pixels. The origin is not kept: the compositor places the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskSize {
    pub width: i32,
    pub height: i32,
}

/// A process that shows a Task of another process: `opened` once its OPEN_TASK went out.
struct Viewer {
    pid: i32,
    opened: bool,
}

/// The exported handle of a Task's host window (xdg-foreign): `Asked` until the host answers (TASK_HANDLE), then what it answered; `Known(None)`: the desktop gave none, the viewers' windows are unparented.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowHandle {
    Asked,
    Known(Option<String>),
}

/// What the services keep per Task: the uid of the app it belongs to (checked by the registry), the package of the launch that made it (the window's app id, TASK_INFO), and its size: the initial bounds at creation, then each SET_BOUNDS (a size-compat Task keeps it, size_compat.rs).
struct TaskRecord<C> {
    owner: u32,
    package: String,
    /// the pid of the process whose window shows the Task (its root activity's process when the Task is made); None while that process is being started ([`Tasks::set_host`])
    host: Option<i32>,
    /// the other processes that show the Task as child toplevels of the host's window (a record of another package or process in the Task, W1): each opens its own toplevel for the Task
    viewers: Vec<Viewer>,
    /// the host window's xdg-foreign handle, asked of the host once the first viewer needs it
    handle: Option<WindowHandle>,
    container_token: Option<C>,
    size: TaskSize,
    /// Some: a size-compat Task, whose size and this dpi stay while its window and monitor change ([`Tasks::freeze`]).
    kept_dpi: Option<i32>,
    /// The seq of the override this size makes (config_seq).
    config_seq: i32,
    /// The requested orientation of the top activity at the last orientation check (replace_top_orientation); None before the first.
    top_orientation: Option<i32>,
    /// the host's window opens at its process's start, as the starting window; fixed when the Task is made (ActivityRecord.addStartingWindow:2280 adds none while `!okToDisplay()`)
    starting_window: bool,
    /// The splash supplied when the host starts for this Task.
    splash: Option<Arc<Splash>>,
}

/// What a window's frame and surface position are computed from (WindowState.mAttrs + mRequestedWidth/Height): set at addToDisplay, replaced by each relayout, read again by `resized`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Placement {
    pub r#type: i32,
    pub gravity: i32,
    pub x: i32,
    pub y: i32,
    /// LayoutParams.width/height: a size, MATCH_PARENT (-1) or WRAP_CONTENT (-2)
    pub size: (i32, i32),
    /// the size the client last asked for at relayout (its measured size); 0x0 before the first
    pub requested: (i32, i32),
    /// LayoutParams.surfaceInsets left/top: the surface extends past the frame by them (a dialog's shadow)
    pub surface_inset: (i32, i32),
    /// LayoutParams.flags
    pub flags: i32,
    /// LayoutParams.dimAmount, used while FLAG_DIM_BEHIND is set
    pub dim_amount: f32,
}

/// LayoutParams.FLAG_DIM_BEHIND (WindowManager.java): everything behind the window is dimmed by dimAmount.
pub const FLAG_DIM_BEHIND: i32 = 0x2;

impl Placement {
    /// The dim behind the window: dimAmount while FLAG_DIM_BEHIND is set (WindowState.isDimming), else 0.
    pub fn dim(&self) -> f32 {
        if self.flags & FLAG_DIM_BEHIND != 0 {
            self.dim_amount
        } else {
            0.0
        }
    }
}

/// One window of a Task: the client handle (what `remove` finds the window by), the Task it belongs to, and its placement.
struct WindowEntry<C> {
    task: TaskId,
    client: C,
    /// its input channel's token, None without a channel: setPointerIcon names the window by it
    input: Option<C>,
    /// the pid of the session that added it (Session.mPid): whose process configuration its MergedConfiguration carries as global
    pid: i32,
    placement: Placement,
    /// its WindowToken: an activity's or a toast's; a sub-window's is its parent window's client
    token: C,
    shown: WindowState,
    /// WindowState.mRequestedVisibleTypes' ime() bit: the client asks for the input method
    ime_requested: bool,
}

/// What a window's last relayout and setInsets left: what its place in the order and its input targeting need beyond its Placement.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowState {
    /// laid out with viewVisibility VISIBLE
    pub visible: bool,
    /// left, top, right, bottom in the Task
    pub frame: [i32; 4],
    /// its surface's layer id
    pub layer: Option<i32>,
    pub touchable: Touchable,
}

/// One window as published to its process's UI agent, in the Task's order.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown<C> {
    pub input: Option<C>,
    pub layer: Option<i32>,
    pub flags: i32,
    /// [`Placement::dim`]
    pub dim: f32,
    pub frame: [i32; 4],
    pub visible: bool,
    /// [`Touchable::rects`]
    pub touchable: Option<Vec<[i32; 4]>>,
}

/// Where a process's window list of a Task goes (its UI agent).
pub type WindowSink<C> = Box<dyn Fn(TaskId, Vec<Shown<C>>) + Send + Sync>;

struct State<C> {
    game_size_compat: bool,
    /// the declared display (atld `--declare-display`); None: the display is the monitor
    declared: Option<Declaration>,
    /// `DisplayModel::of(monitor, declared)` turned by `rotation`, of the last monitor taken (atld's at start, then each window's report: set_monitor, or the desktop's agreed one: set_monitors)
    display: DisplayModel,
    /// every monitor of the desktop as atld last listed them; empty: not known
    monitors: Vec<DisplayModel>,
    /// WindowManagerService.mDisplayEnabled: false while the boot starts run, true from [`Tasks::enable_display`] on
    display_enabled: bool,
    /// the display's rotation under fixed-orientation requests (request_orientation): 0 at start, and only a declared display that obeys requests leaves it
    rotation: i32,
    tasks: BTreeMap<TaskId, TaskRecord<C>>,
    /// the last TaskId handed out
    last_id: i32,
    /// WindowToken -> Task (an activity token: ActivityRecord.task; a toast token: the caller's Task). A token is an identity: compared by equality.
    tokens: Vec<(C, TaskId)>,
    windows: Vec<WindowEntry<C>>,
    /// DisplayContent.mImeInputTarget: the window of the last focus gain the input method service heard of; a window not in `windows` shows none
    ime_target: Option<C>,
    /// pid -> the Task whose configuration the process carries (WindowProcessController.mConfigActivityRecord's Task); a process not listed carries the global configuration.
    process_tasks: Vec<(i32, TaskId)>,
    /// The last `ClientWindowFrames.seq` handed out, global across windows.
    seq: i32,
    /// The display's touch mode (DisplayContent.mInTouchMode): starts at config_defaultInTouchMode, changed only by IWindowManager.setInTouchMode.
    in_touch_mode: bool,
    /// Where the global configuration's night bits come from (night.rs): the start value, then each [`Tasks::set_night`].
    night: Night,
}

/// core/res config.xml config_defaultInTouchMode (true in AOSP's default config): the touch mode a display starts in (DisplayContent constructor :1252).
pub const DEFAULT_IN_TOUCH_MODE: bool = true;

impl<C> State<C> {
    fn new(declared: Option<Declaration>, display: DisplayModel) -> Self {
        State {
            declared,
            display,
            monitors: Vec::new(),
            game_size_compat: false,
            display_enabled: false,
            rotation: ROTATION_0,
            tasks: BTreeMap::new(),
            last_id: 0,
            tokens: Vec::new(),
            windows: Vec::new(),
            ime_target: None,
            process_tasks: Vec::new(),
            seq: 0,
            in_touch_mode: DEFAULT_IN_TOUCH_MODE,
            night: Night::default(),
        }
    }

    /// [`Tasks::display_certain`] under the caller's lock.
    fn certain(&self) -> bool {
        display_certain(&self.monitors, self.declared, self.rotation, &self.display)
    }

    /// [`Tasks::full_display`] under the caller's lock.
    fn full_display(&self) -> Option<TaskSize> {
        self.declared.map(|_| TaskSize {
            width: self.display.width,
            height: self.display.height,
        })
    }
}

/// What a monitor report changed in the display (Tasks::set_monitor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayChange {
    /// the display is the same
    Unchanged,
    /// the refresh rate only: a display event, no Task's configuration changes (AOSP's Configuration has no rate)
    Refresh,
    /// the size, density or rotation: each listed Task's configuration follows, with a new config_seq
    Config(Vec<TaskId>),
}

/// The Tasks of the display: their owners and sizes, the window tokens bound to each, and the windows of each. `C` is the handle an activity or window is known by.
pub struct Tasks<C> {
    state: Mutex<State<C>>,
    /// The host's UI language tag (BCP-47), fixed at start; every service's global configuration reads it here, none keeps a copy.
    locale: Option<String>,
    /// The device declares FEATURE_TOUCHSCREEN, fixed at start
    touchscreen: bool,
    /// [`DisplayModel::panel_half_turn`] of the display now, written under `state'`s lock; the sensor hub reads it per reading (sensor.rs `follow_panel`)
    panel_half_turn: Arc<AtomicBool>,
    /// by pid, each app process's window list receiver (lock order: this, then `state`)
    sinks: Mutex<Vec<(i32, WindowSink<C>)>>,
}

/// A new Task's size on an undeclared `display`: AOSP's initial bounds of `activity` (desktop_bounds.rs), centred on the display. The origin is dropped: the compositor places the window.
fn initial_size(display: &DisplayModel, activity: &ActivityInput) -> TaskSize {
    let area = Rect {
        left: 0,
        top: 0,
        right: display.width,
        bottom: display.height,
    };
    let bounds = initial_bounds(area, area, activity);
    let size = TaskSize {
        width: bounds.width(),
        height: bounds.height(),
    };
    // to whole dp, the size the window can be: an app bound before the window is up gets no second size (900 px at 1.6 is 562.5 logical, the window 563 = 901 px)
    same_dp(size, display.dpi, display.dpi)
}

/// `size` (px at `old_dpi`) at `new_dpi`, the same dp size: what AOSP keeps of a window that moves to a display of another density (MultiDisplayDragMoveBoundsCalculator: widthDp / heightDp, then px of the new display).
/// Whole dp first, as the window's content is whole desktop logical px (1 dp).
fn same_dp(size: TaskSize, old_dpi: i32, new_dpi: i32) -> TaskSize {
    let base = f64::from(DENSITY_DEFAULT);
    let side = |px: i32| {
        let dp = (f64::from(px) * base / f64::from(old_dpi)).round();
        (dp * f64::from(new_dpi) / base).round() as i32
    };
    TaskSize {
        width: side(size.width),
        height: side(size.height),
    }
}

/// The display a monitor gives: [`DisplayModel::of`] with the declaration. A declared display keeps the turn its requests set; an undeclared one is the monitor as it is, its own rotation included.
fn display_on(
    monitor: DisplayModel,
    declared: Option<Declaration>,
    rotation: i32,
) -> Result<DisplayModel, String> {
    let display = DisplayModel::of(monitor, declared)?;
    Ok(match declared {
        Some(_) => display.turned(rotation),
        None => display,
    })
}

/// What of a display an app's configuration shows (AOSP's Configuration has no refresh rate).
fn configuration(d: &DisplayModel) -> (i32, i32, i32, i32) {
    (d.width, d.height, d.dpi, d.rotation)
}

/// Whether the display `held` is the one a window would report wherever the desktop put it: every monitor gives its configuration. No monitor known: not certain.
pub fn display_certain(
    monitors: &[DisplayModel],
    declared: Option<Declaration>,
    rotation: i32,
    held: &DisplayModel,
) -> bool {
    !monitors.is_empty()
        && monitors.iter().all(|&m| {
            display_on(m, declared, rotation)
                .is_ok_and(|d| configuration(&d) == configuration(held))
        })
}

/// The config_seq after `seq`: positive, as a numbered override must be (0 = never changed).
fn next_config_seq(seq: i32) -> i32 {
    seq.wrapping_add(1).max(1)
}

impl<C: Clone + PartialEq> Tasks<C> {
    /// `monitor` is the monitor at start, `declared` the declared display (None: the display is the monitor); refused when [`DisplayModel::of`] refuses the pair.
    /// `locale` is the host's UI language tag, None when the host gives none.
    pub fn new(
        monitor: DisplayModel,
        declared: Option<Declaration>,
        locale: Option<String>,
    ) -> Result<Self, String> {
        let display = DisplayModel::of(monitor, declared)?;
        Ok(Tasks {
            state: Mutex::new(State::new(declared, display)),
            locale,
            touchscreen: false,
            panel_half_turn: Arc::new(AtomicBool::new(display.panel_half_turn)),
            sinks: Mutex::default(),
        })
    }

    /// Whether the desktop turned the panel by 180 without apps being told, following each monitor report ([`Tasks::set_monitor`]).
    pub fn panel_half_turn(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.panel_half_turn)
    }

    /// The display now: [`DisplayModel::of`] of the monitor and the declaration, turned by the fixed-orientation rotation ([`Tasks::request_orientation`]), unchanged by any window's size ([`Tasks::set_monitor`]).
    /// The one owner: every service reads it here, none keeps a copy.
    pub fn display(&self) -> DisplayModel {
        self.lock().display
    }

    /// The size of a Task on a declared display: the display's. AOSP's 3/4 rule is desktop windowing, which a device with config_isDesktopModeSupported false (config.xml's default) never enters;
    /// a declared display is such a device's, and there a Task is the display. None: undeclared.
    pub fn full_display(&self) -> Option<TaskSize> {
        self.lock().full_display()
    }

    /// A new Task's size: the declared display's ([`Tasks::full_display`]), else AOSP's initial bounds of `activity`.
    pub fn opening_size(&self, activity: &ActivityInput) -> TaskSize {
        let st = self.lock();
        st.full_display()
            .unwrap_or_else(|| initial_size(&st.display, activity))
    }

    /// The tasks on a device that declares FEATURE_TOUCHSCREEN (off unless set).
    pub fn with_touchscreen(mut self, declared: bool) -> Self {
        self.touchscreen = declared;
        self
    }

    pub fn touchscreen(&self) -> bool {
        self.touchscreen
    }

    /// `--game-size-compat`: the games' desktop adaptation of size compat (size_compat::keeps_size); off unless set.
    pub fn with_game_size_compat(self, on: bool) -> Self {
        self.lock().game_size_compat = on;
        self
    }

    pub fn game_size_compat(&self) -> bool {
        self.lock().game_size_compat
    }

    /// Makes `task` a size-compat one at its size and the display's dpi now. Never on a declared display (the Task is the display).
    pub fn freeze(&self, task: TaskId) {
        let mut st = self.lock();
        if st.full_display().is_some() {
            return;
        }
        let dpi = st.display.dpi;
        let Some(record) = st.tasks.get_mut(&task).filter(|r| r.kept_dpi.is_none()) else {
            return;
        };
        record.kept_dpi = Some(dpi);
        let _ = writeln!(
            std::io::stderr(),
            "services: size compat: task {} keeps {}x{}",
            task.raw(),
            record.size.width,
            record.size.height
        );
    }

    /// The dpi a size-compat Task keeps; None: the Task follows its window and the display.
    pub fn kept_dpi(&self, task: TaskId) -> Option<i32> {
        self.lock().tasks.get(&task).and_then(|t| t.kept_dpi)
    }

    /// The size a size-compat Task keeps; None: it follows its window.
    pub fn kept_size(&self, task: TaskId) -> Option<TaskSize> {
        let st = self.lock();
        st.tasks
            .get(&task)
            .filter(|t| t.kept_dpi.is_some())
            .map(|t| t.size)
    }

    /// The display's touch mode now: the one owner, read by addToDisplayAsUser (ADD_FLAG_IN_TOUCH_MODE) and isInTouchMode, written by setInTouchMode.
    pub fn in_touch_mode(&self) -> bool {
        self.lock().in_touch_mode
    }

    /// DisplayContent.setInTouchMode.
    pub fn set_in_touch_mode(&self, in_touch: bool) {
        self.lock().in_touch_mode = in_touch;
    }

    /// The host's UI language tag, None when the host gives none (the global configuration then takes `DEFAULT_LOCALE`).
    pub fn locale(&self) -> Option<&str> {
        self.locale.as_deref()
    }

    /// The run's night state: [`Night::No`] unless [`Tasks::with_night`] or [`Tasks::set_night`] set it. Every service's configuration reads it here, none keeps a copy.
    pub fn night(&self) -> Night {
        self.lock().night
    }

    /// The tasks with `night` as their night state (the start value; atld's `--desktop-night`).
    pub fn with_night(self, night: Night) -> Self {
        self.lock().night = night;
        self
    }

    /// The tasks with `monitors` as the desktop's (the start value; atld's `--desktop-monitor`), the display left as `--monitor` gave it.
    pub fn with_monitors(self, monitors: Vec<DisplayModel>) -> Self {
        self.lock().monitors = monitors;
        self
    }

    /// The desktop's scheme changed: the night state becomes `night`. Lists every Task, each renumbered (its configuration carries the global uiMode); None when it is the state already.
    pub fn set_night(&self, night: Night) -> Option<Vec<TaskId>> {
        let mut st = self.lock();
        if st.night == night {
            return None;
        }
        st.night = night;
        // each Task's configuration is a new one (the global uiMode is part of it): renumbered, else the app drops the activity's change item as no newer than the override it holds (ActivityThread.handleActivityConfigurationChanged)
        Some(
            st.tasks
                .iter_mut()
                .map(|(id, record)| {
                    record.config_seq = next_config_seq(record.config_seq);
                    *id
                })
                .collect(),
        )
    }

    fn lock(&self) -> MutexGuard<'_, State<C>> {
        // a poisoned table still holds the tasks and windows
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// WindowManagerService.enableScreenAfterBoot: Tasks made from now on get a starting window, earlier ones keep none.
    pub fn enable_display(&self) {
        self.lock().display_enabled = true;
    }

    /// The Task whose window the process `pid` opens at its start: the oldest it hosts, when that Task has a starting window. None: the process opens nothing before OPEN_TASK.
    pub fn starting_window_task(&self, pid: i32) -> Option<TaskId> {
        self.lock()
            .tasks
            .iter()
            .find(|(_, t)| t.host == Some(pid))
            .filter(|(_, t)| t.starting_window)
            .map(|(id, _)| *id)
    }

    /// A new Task of the app `owner` (its uid) made by a start of `package`, at `size`, shown by the process `host` (pid; None: not started yet): a process start's launch Task or a
    /// start into a new Task.
    pub fn new_task(
        &self,
        owner: u32,
        package: &str,
        host: impl Into<Option<i32>>,
        size: TaskSize,
    ) -> TaskId {
        let mut st = self.lock();
        st.last_id = st.last_id.checked_add(1).expect("TaskId space exhausted");
        let id = TaskId(st.last_id);
        let starting_window = st.display_enabled;
        st.tasks.insert(
            id,
            TaskRecord {
                owner,
                package: package.to_owned(),
                host: host.into(),
                viewers: Vec::new(),
                handle: None,
                container_token: None,
                size,
                kept_dpi: None,
                config_seq: 0,
                top_orientation: None,
                starting_window,
                splash: None,
            },
        );
        id
    }

    /// The pid of the process whose window shows `task`; None for no Task, or one whose process is not started yet.
    pub fn host(&self, task: TaskId) -> Option<i32> {
        self.lock().tasks.get(&task).and_then(|t| t.host)
    }

    /// The process `pid` shows `task`, a start's new Task. `at_start`: it was just started for it, so it may open the window as its starting window; a running process gets OPEN_TASK.
    pub fn set_host(&self, task: TaskId, pid: i32, at_start: bool, splash: Option<Arc<Splash>>) {
        if let Some(t) = self.lock().tasks.get_mut(&task) {
            t.host = Some(pid);
            t.starting_window &= at_start;
            t.splash = if t.starting_window { splash } else { None };
        }
    }

    /// The launch's splash, while this caller still hosts the Task.
    pub fn splash(&self, task: TaskId, pid: i32) -> Option<Arc<Splash>> {
        self.lock()
            .tasks
            .get(&task)
            .filter(|t| t.host == Some(pid))?
            .splash
            .clone()
    }

    /// The host of `task` died and the Task stays: it is shown by no process until the next [`Tasks::set_host`], which may open its window anew (its handle and starting window reset).
    pub fn unhost(&self, task: TaskId) {
        let mut st = self.lock();
        let starting_window = st.display_enabled;
        if let Some(t) = st.tasks.get_mut(&task) {
            t.host = None;
            t.handle = None;
            t.starting_window = starting_window;
            t.splash = None;
        }
    }

    /// The process named `old` while its start waited has started as `new`: it shows the same Tasks.
    pub fn rehost(&self, old: i32, new: i32) {
        for t in self.lock().tasks.values_mut() {
            if t.host == Some(old) {
                t.host = Some(new);
            }
            for v in t.viewers.iter_mut().filter(|v| v.pid == old) {
                v.pid = new;
            }
        }
    }

    /// The Tasks the process `pid` shows, oldest first: the first is its launch Task while that lives.
    pub fn hosted_by(&self, pid: i32) -> Vec<TaskId> {
        self.lock()
            .tasks
            .iter()
            .filter(|(_, t)| t.host == Some(pid))
            .map(|(id, _)| *id)
            .collect()
    }

    /// `pid` shows `task` as a child toplevel of the host's window (it holds a record of the Task and is not its host). True when it was not a viewer before; false for the host, a known viewer or no Task.
    pub fn add_viewer(&self, task: TaskId, pid: i32) -> bool {
        let mut st = self.lock();
        match st.tasks.get_mut(&task) {
            Some(t) if t.host != Some(pid) && !t.viewers.iter().any(|v| v.pid == pid) => {
                t.viewers.push(Viewer { pid, opened: false });
                true
            }
            _ => false,
        }
    }

    /// The processes that show `task` as child toplevels, in the order they came; empty for no Task.
    pub fn viewers(&self, task: TaskId) -> Vec<i32> {
        self.lock()
            .tasks
            .get(&task)
            .map(|t| t.viewers.iter().map(|v| v.pid).collect())
            .unwrap_or_default()
    }

    /// `pid` has a toplevel of `task`: it is the Task's host or one of its viewers. The window service admits a window of the Task only from such a process.
    pub fn shows(&self, task: TaskId, pid: i32) -> bool {
        self.lock()
            .tasks
            .get(&task)
            .is_some_and(|t| t.host == Some(pid) || t.viewers.iter().any(|v| v.pid == pid))
    }

    /// The Tasks `pid` shows as a child toplevel, oldest first; the Tasks it hosts are [`Tasks::hosted_by`].
    pub fn viewed_by(&self, pid: i32) -> Vec<TaskId> {
        self.lock()
            .tasks
            .iter()
            .filter(|(_, t)| t.viewers.iter().any(|v| v.pid == pid))
            .map(|(id, _)| *id)
            .collect()
    }

    /// The process `pid` ended, or left the Task: it shows `task` no more. True when it was a viewer of it.
    pub fn remove_viewer(&self, task: TaskId, pid: i32) -> bool {
        let mut st = self.lock();
        st.tasks.get_mut(&task).is_some_and(|t| {
            let had = t.viewers.len();
            t.viewers.retain(|v| v.pid != pid);
            t.viewers.len() != had
        })
    }

    /// The process `pid` ended: it shows no Task as a child any more. The Tasks it was a viewer of, oldest first.
    pub fn drop_viewer(&self, pid: i32) -> Vec<TaskId> {
        let mut st = self.lock();
        st.tasks
            .iter_mut()
            .filter_map(|(id, t)| {
                let had = t.viewers.len();
                t.viewers.retain(|v| v.pid != pid);
                (t.viewers.len() != had).then_some(*id)
            })
            .collect()
    }

    /// `pid`'s OPEN_TASK of `task` goes out now: true once per viewer (false for a viewer already opened, the host or no viewer).
    pub fn mark_opened(&self, task: TaskId, pid: i32) -> bool {
        let mut st = self.lock();
        st.tasks
            .get_mut(&task)
            .and_then(|t| t.viewers.iter_mut().find(|v| v.pid == pid))
            .is_some_and(|v| !std::mem::replace(&mut v.opened, true))
    }

    /// The host window's handle as far as known; None: not asked yet.
    pub fn handle(&self, task: TaskId) -> Option<WindowHandle> {
        self.lock().tasks.get(&task).and_then(|t| t.handle.clone())
    }

    /// The handle is wanted: true when this call is the one that asks the host (the state was unasked), so one EXPORT_TASK goes out per Task.
    pub fn ask_handle(&self, task: TaskId) -> bool {
        let mut st = self.lock();
        match st.tasks.get_mut(&task) {
            Some(t) if t.handle.is_none() => {
                t.handle = Some(WindowHandle::Asked);
                true
            }
            _ => false,
        }
    }

    /// The host answered with `handle` (None: the desktop gave none). True when the Task was waiting for it.
    pub fn set_handle(&self, task: TaskId, handle: Option<String>) -> bool {
        let mut st = self.lock();
        match st.tasks.get_mut(&task) {
            Some(t) if t.handle == Some(WindowHandle::Asked) => {
                t.handle = Some(WindowHandle::Known(handle));
                true
            }
            _ => false,
        }
    }

    /// Forgets `task` (its last activity is gone, or its process died): its record, the tokens bound to it and the processes that follow it (they carry the global configuration until
    /// their next top). True when it was there. Windows leave by their own removeWindow.
    pub fn remove(&self, task: TaskId) -> bool {
        let mut st = self.lock();
        let had = st.tasks.remove(&task).is_some();
        st.tokens.retain(|(_, t)| *t != task);
        st.process_tasks.retain(|(_, t)| *t != task);
        had
    }

    /// The uid of the app `task` belongs to; None for no Task.
    pub fn owner(&self, task: TaskId) -> Option<u32> {
        self.lock().tasks.get(&task).map(|t| t.owner)
    }

    /// The task's Binder identity survives changes to its activity stack.
    pub fn container_token(&self, task: TaskId, create: impl FnOnce() -> C) -> Option<C> {
        let mut state = self.lock();
        let record = state.tasks.get_mut(&task)?;
        Some(record.container_token.get_or_insert_with(create).clone())
    }

    /// The package of the launch that made `task`; None for no Task.
    pub fn package(&self, task: TaskId) -> Option<String> {
        self.lock().tasks.get(&task).map(|t| t.package.clone())
    }

    /// The newest Task made by a launch of `package` (GET_COMPOSER finds an app's compositor by its package).
    pub fn newest_of_package(&self, package: &str) -> Option<TaskId> {
        self.lock()
            .tasks
            .iter()
            .rev()
            .find(|(_, t)| t.package == package)
            .map(|(id, _)| *id)
    }

    /// Whether the app `owner` has a Task: only such an app reports the monitor (registry REPORT_MONITOR).
    pub fn owns_any(&self, owner: u32) -> bool {
        self.lock().tasks.values().any(|t| t.owner == owner)
    }

    /// Sets `task`'s top orientation (the requested orientation of its top activity at the last check, activity_task.rs top_orientation_checked) and returns the one it replaces: None before
    /// the first, and for no Task.
    pub fn replace_top_orientation(&self, task: TaskId, orientation: i32) -> Option<i32> {
        self.lock()
            .tasks
            .get_mut(&task)
            .and_then(|t| t.top_orientation.replace(orientation))
    }

    /// The size of `task`; None for no Task.
    pub fn size(&self, task: TaskId) -> Option<TaskSize> {
        self.lock().tasks.get(&task).map(|t| t.size)
    }

    /// The size of `task` with the display's dpi it is expressed in, under one lock: a monitor change rescales both. None for no Task.
    pub fn size_and_dpi(&self, task: TaskId) -> Option<(TaskSize, i32)> {
        let st = self.lock();
        st.tasks
            .get(&task)
            .map(|t| (t.size, t.kept_dpi.unwrap_or(st.display.dpi)))
    }

    /// The window's size as `task`'s; true when it changed, so its windows need `resized`. False for the size it already has, for a size-compat Task and for no Task (the registry checks the owner first).
    pub fn set_size(&self, task: TaskId, size: TaskSize) -> bool {
        self.kept_dpi(task).is_none() && self.replace_size(task, size)
    }

    /// Sets `task`'s size, kept or not (an orientation reshape turns a size-compat Task itself); true when it changed.
    pub fn replace_size(&self, task: TaskId, size: TaskSize) -> bool {
        let mut st = self.lock();
        let Some(record) = st.tasks.get_mut(&task) else {
            return false;
        };
        if record.size == size {
            return false;
        }
        record.size = size;
        record.config_seq = next_config_seq(record.config_seq);
        true
    }

    /// A window reported its monitor (REPORT_MONITOR): the display is recomputed from it. A size, density or rotation change renumbers every Task's configuration (config_seq) and lists
    /// those Tasks; a refresh rate change is a display event only. A refused declaration leaves the state as it was. A density change keeps each Task's dp size ([`same_dp`]), as its window keeps its logical size; nothing else here resizes a Task.
    /// Returns the change with the display it made, read under the one lock: a concurrent report cannot pair its display with this change.
    pub fn set_monitor(
        &self,
        monitor: DisplayModel,
    ) -> Result<(DisplayChange, DisplayModel), String> {
        let mut st = self.lock();
        let (was_certain, held) = (st.certain(), st.display);
        let (change, display) = self.apply_monitor(&mut st, monitor)?;
        // the window is the truth; also a scale change whose window report overtakes atld's list
        if was_certain && matches!(change, DisplayChange::Config(_)) {
            let _ = writeln!(
                std::io::stderr(),
                "services: a window's monitor {} differs from the certain display {}",
                monitor.to_arg(),
                held.to_arg()
            );
        }
        Ok((change, display))
    }

    /// The desktop's monitors changed (atld follows them). When all of them give one configuration and no window is open to report its own, the display takes it, as [`Tasks::set_monitor`] does:
    /// a hotplug or a scale change reaches the display without a window. None: not adopted.
    pub fn set_monitors(
        &self,
        monitors: Vec<DisplayModel>,
    ) -> Option<(DisplayChange, DisplayModel)> {
        let mut st = self.lock();
        st.monitors = monitors;
        if !st.windows.is_empty() {
            return None;
        }
        let first = *st.monitors.first()?;
        let held = display_on(first, st.declared, st.rotation).ok()?;
        if !display_certain(&st.monitors, st.declared, st.rotation, &held) {
            return None;
        }
        self.apply_monitor(&mut st, first).ok()
    }

    /// Whether a window opened now would be on the display held: [`display_certain`] of the desktop's monitors.
    pub fn display_certain(&self) -> bool {
        self.lock().certain()
    }

    /// The display recomputed from `monitor` under the caller's lock.
    fn apply_monitor(
        &self,
        st: &mut State<C>,
        monitor: DisplayModel,
    ) -> Result<(DisplayChange, DisplayModel), String> {
        let display = display_on(monitor, st.declared, st.rotation)?;
        let old = std::mem::replace(&mut st.display, display);
        self.panel_half_turn
            .store(display.panel_half_turn, Ordering::Relaxed);
        if display == old {
            return Ok((DisplayChange::Unchanged, display));
        }
        if configuration(&display) == configuration(&old) {
            return Ok((DisplayChange::Refresh, display));
        }
        let tasks = st
            .tasks
            .iter_mut()
            .map(|(id, record)| {
                if record.kept_dpi.is_none() {
                    record.size = same_dp(record.size, old.dpi, display.dpi);
                }
                record.config_seq = next_config_seq(record.config_seq);
                *id
            })
            .collect();
        Ok((DisplayChange::Config(tasks), display))
    }

    /// A fixed-orientation request (`screen_orientation`; `why` names it in the log: launch, top activity, setRequestedOrientation) turns a declared display that obeys requests
    /// ([`display_rotation::obeys_requests`]) to AOSP's rotation for it ([`display_rotation::rotation_for_orientation`] of the natural size and the last rotation). A turn sets every Task
    /// to the turned display (a Task on a declared display is the display) and renumbers their configurations. Any other request is `Unchanged`. Logged once per turn.
    pub fn request_orientation(&self, screen_orientation: i32, why: &str) -> DisplayChange {
        let mut st = self.lock();
        if !display_rotation::obeys_requests(st.declared) {
            return DisplayChange::Unchanged;
        }
        let next = display_rotation::rotation_for_orientation(
            st.display.natural_size(),
            screen_orientation,
            st.rotation,
        );
        if next == st.rotation {
            return DisplayChange::Unchanged;
        }
        let old = std::mem::replace(&mut st.rotation, next);
        // the turned model of the natural size: st.display holds the old turn, and natural_size undoes it
        st.display = st.display.turned(next);
        let (width, height) = (st.display.width, st.display.height);
        let tasks = st
            .tasks
            .iter_mut()
            .map(|(id, record)| {
                record.size = TaskSize { width, height };
                record.config_seq = next_config_seq(record.config_seq);
                *id
            })
            .collect();
        let _ = writeln!(
            std::io::stderr(),
            "services: rotation {old} -> {next} ({why}): display {}",
            st.display.to_arg()
        );
        DisplayChange::Config(tasks)
    }

    /// The Configuration.seq of `task`'s override (ActivityRecord.java:7697): numbered per size, 0 until the first change. Every copy of one override carries it: the item, IWindow.resized, relayout. They race on the app's main thread (AOSP orders them), and a seq-0 copy reads as older than a pending numbered one, so ActivityThread drops it and a layout runs on the old configuration; an item at seq 0 fares no better: handleActivityConfigurationChangedInner:7112 takes its own pending copy for newer and drops it.
    pub fn config_seq(&self, task: TaskId) -> i32 {
        self.lock().tasks.get(&task).map_or(0, |r| r.config_seq)
    }

    /// Names `task` as the Task of the WindowToken `token`: an activity's (ActivityRecord.task; ActivityRecord extends WindowToken) or a toast's (the notification service's
    /// WindowManagerInternal.addWindowToken(TYPE_TOAST), placed in the caller's Task). A token bound again takes the new Task.
    pub fn bind_token(&self, token: C, task: TaskId) {
        let mut st = self.lock();
        match st.tokens.iter_mut().find(|(t, _)| *t == token) {
            Some(entry) => entry.1 = task,
            None => st.tokens.push((token, task)),
        }
    }

    /// Forgets the WindowToken `token` (WindowManagerInternal.removeWindowToken): a window added with it later is refused.
    pub fn unbind_token(&self, token: &C) {
        self.lock().tokens.retain(|(t, _)| t != token);
    }

    /// The newest Task of the app `owner` (its uid): where a toast of that app shows. None when it has none.
    pub fn newest_task_of(&self, owner: u32) -> Option<TaskId> {
        self.lock()
            .tasks
            .iter()
            .rev()
            .find(|(_, t)| t.owner == owner)
            .map(|(id, _)| *id)
    }

    /// The Task of the WindowToken `token`; None for no token, or one never bound (a window with it is refused).
    pub fn task_of_token(&self, token: Option<&C>) -> Option<TaskId> {
        let token = token?;
        self.lock()
            .tokens
            .iter()
            .find(|(t, _)| t == token)
            .map(|(_, task)| *task)
    }

    /// Records a window of `task` added by the process `pid`, with its input channel's token `input`; a client already recorded is not recorded twice.
    pub fn add_window(
        &self,
        task: TaskId,
        client: C,
        input: Option<C>,
        pid: i32,
        placement: Placement,
        token: C,
    ) {
        let mut st = self.lock();
        if !st.windows.iter().any(|w| w.client == client) {
            st.windows.push(WindowEntry {
                token,
                shown: WindowState::default(),
                task,
                client,
                input,
                pid,
                placement,
                ime_requested: false,
            });
        }
    }

    /// The Task of the window whose input channel token is `input`; None for no recorded window.
    pub fn task_of_input(&self, input: &C) -> Option<TaskId> {
        self.lock()
            .windows
            .iter()
            .find(|w| w.input.as_ref() == Some(input))
            .map(|w| w.task)
    }

    /// The pid of the process that added the window `client`, if recorded.
    pub fn window_pid(&self, client: &C) -> Option<i32> {
        self.lock()
            .windows
            .iter()
            .find(|w| w.client == *client)
            .map(|w| w.pid)
    }

    /// The Task whose configuration the process `pid` carries; None: the global one.
    pub fn process_task(&self, pid: i32) -> Option<TaskId> {
        self.lock()
            .process_tasks
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, t)| *t)
    }

    /// Sets the Task the process `pid` follows (None: the global configuration, and how a dead process is forgotten). True when that changed it.
    pub fn set_process_task(&self, pid: i32, task: Option<TaskId>) -> bool {
        let mut st = self.lock();
        let at = st.process_tasks.iter().position(|(p, _)| *p == pid);
        if at.map(|i| st.process_tasks[i].1) == task {
            return false;
        }
        match (at, task) {
            (Some(i), Some(t)) => st.process_tasks[i].1 = t,
            (Some(i), None) => {
                st.process_tasks.swap_remove(i);
            }
            (None, Some(t)) => st.process_tasks.push((pid, t)),
            (None, None) => {}
        }
        true
    }

    /// The pids of the processes that follow `task`.
    pub fn processes_following(&self, task: TaskId) -> Vec<i32> {
        self.lock()
            .process_tasks
            .iter()
            .filter(|(_, t)| *t == task)
            .map(|(p, _)| *p)
            .collect()
    }

    /// The placement of the window whose client is `client`, if recorded.
    pub fn placement(&self, client: &C) -> Option<Placement> {
        self.lock()
            .windows
            .iter()
            .find(|w| w.client == *client)
            .map(|w| w.placement)
    }

    /// Replaces the placement of the window whose client is `client` (relayout); nothing for an unknown client.
    pub fn set_placement(&self, client: &C, placement: Placement) {
        if let Some(w) = self.lock().windows.iter_mut().find(|w| w.client == *client) {
            w.placement = placement;
        }
    }

    /// Forgets the window whose client is `client` (removeWindow); its Task.
    pub fn remove_window(&self, client: &C) -> Option<TaskId> {
        let task = {
            let mut st = self.lock();
            let task = st
                .windows
                .iter()
                .find(|w| w.client == *client)
                .map(|w| w.task);
            st.windows.retain(|w| w.client != *client);
            task
        };
        if let Some(task) = task {
            self.publish(task);
        }
        task
    }

    /// The process `pid`'s window lists go to `sink` from now on, at every change of a window or of the activities' order.
    pub fn set_window_sink(&self, pid: i32, sink: WindowSink<C>) {
        let mut sinks = self.sinks();
        sinks.retain(|(p, _)| *p != pid);
        sinks.push((pid, sink));
    }

    /// Changes the window of `client` and publishes its Task's windows. No window: nothing.
    pub fn update_window(&self, client: &C, change: impl FnOnce(&mut WindowState)) {
        let task = {
            let mut st = self.lock();
            st.windows
                .iter_mut()
                .find(|w| w.client == *client)
                .map(|w| {
                    change(&mut w.shown);
                    w.task
                })
        };
        if let Some(task) = task {
            self.publish(task);
        }
    }

    /// The activity of `token` moved to the top of its Task: its windows go above the other activities'.
    pub fn raise_token(&self, token: &C) {
        let task = {
            let mut st = self.lock();
            let at = st.tokens.iter().position(|(t, _)| t == token);
            at.map(|at| {
                let entry = st.tokens.remove(at);
                let task = entry.1;
                st.tokens.push(entry);
                task
            })
        };
        if let Some(task) = task {
            self.publish(task);
        }
    }

    fn sinks(&self) -> MutexGuard<'_, Vec<(i32, WindowSink<C>)>> {
        self.sinks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Each process's windows of `task`, bottom to top (window_order.rs), to its sink. The sinks lock is held across read and send, so a later change is never overtaken by an earlier list.
    fn publish(&self, task: TaskId) {
        let sinks = self.sinks();
        for (pid, sink) in sinks.iter() {
            let list = self.shown(task, *pid);
            if !list.is_empty() {
                sink(task, list);
            }
        }
    }

    /// The dim of each dimming window of `task` the process `pid` added, by layer. The Task has one dim (Task.mDimmer), below its topmost visible dimming window (Dimmer.obtainDimState: the last window
    /// of prepareSurfaces' bottom -> top walk takes it): that window's amount, 0 for the others. Per process: another's windows are in another toplevel.
    pub fn dims(&self, task: TaskId, pid: i32) -> Vec<(i32, f32)> {
        let mut taken = false;
        let shown = self.shown(task, pid);
        let dimming = shown.iter().rev().filter(|w| w.dim > 0.0);
        dimming
            .filter_map(|w| {
                let amount = if w.visible && !taken { w.dim } else { 0.0 };
                taken |= w.visible;
                Some((w.layer?, amount))
            })
            .collect()
    }

    /// The windows of `task` the process `pid` added, bottom to top. Ordered over all of the Task's windows: a parent may be another process's.
    pub fn shown(&self, task: TaskId, pid: i32) -> Vec<Shown<C>> {
        let st = self.lock();
        let tokens: Vec<C> = st.tokens.iter().map(|(t, _)| t.clone()).collect();
        let windows: Vec<&WindowEntry<C>> = st.windows.iter().filter(|w| w.task == task).collect();
        let keys: Vec<(&C, &C, i32)> = windows
            .iter()
            .map(|w| (&w.client, &w.token, w.placement.r#type))
            .collect();
        window_order::bottom_to_top(&tokens, &keys)
            .into_iter()
            .map(|i| windows[i])
            .filter(|w| w.pid == pid)
            .map(|w| Shown {
                input: w.input.clone(),
                layer: w.shown.layer,
                flags: w.placement.flags,
                dim: w.placement.dim(),
                frame: w.shown.frame,
                visible: w.shown.visible,
                touchable: w.shown.touchable.rects(w.shown.frame, w.placement.flags),
            })
            .collect()
    }

    /// The clients of `task`'s windows with their placements, in the order they were added.
    pub fn windows_of(&self, task: TaskId) -> Vec<(C, Placement)> {
        self.lock()
            .windows
            .iter()
            .filter(|w| w.task == task)
            .map(|w| (w.client.clone(), w.placement))
            .collect()
    }

    /// The next frame sequence number: each `resized` and relayout answer carries a new one.
    pub fn next_seq(&self) -> i32 {
        self.lock().next_seq()
    }

    /// The window `client` asks for the input method, or no longer does (the ime() bit of its requested visible types). Returns the windows whose IME insets source changed visibility.
    pub fn set_ime_requested(&self, client: &C, requested: bool) -> Vec<C> {
        self.change_ime(|st| {
            if let Some(w) = st.windows.iter_mut().find(|w| w.client == *client) {
                w.ime_requested = requested;
            }
        })
    }

    /// `window` gained the input method's focus. Returns the windows whose IME insets source changed visibility.
    pub fn set_ime_target(&self, window: C) -> Vec<C> {
        self.change_ime(|st| st.ime_target = Some(window))
    }

    /// Whether the window `client` shows the input method, and the `InsetsState.seq` of that answer: both under one lock, so a later seq never carries an older answer (the client drops a lower one).
    pub fn ime_state(&self, client: &C) -> (bool, i32) {
        let mut st = self.lock();
        let shown = st.ime_shown().as_ref() == Some(client);
        (shown, st.next_seq())
    }

    fn change_ime(&self, change: impl FnOnce(&mut State<C>)) -> Vec<C> {
        let mut st = self.lock();
        let before = st.ime_shown();
        change(&mut st);
        let after = st.ime_shown();
        if before == after {
            return Vec::new();
        }
        before.into_iter().chain(after).collect()
    }
}

impl<C: Clone + PartialEq> State<C> {
    fn next_seq(&mut self) -> i32 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    /// The window the input method is shown for: the IME input target, while it asks for ime().
    fn ime_shown(&self) -> Option<C> {
        let target = self.ime_target.as_ref()?;
        self.windows
            .iter()
            .any(|w| w.client == *target && w.ime_requested)
            .then(|| target.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in handle: the table only compares and clones them.
    type Handle = u32;
    /// The pid of the process showing the tests' Tasks.
    const HOST: i32 = 4321;

    /// A Task made before the display is enabled has no starting window, at its host's start or later; one made after it does.
    #[test]
    fn a_boot_task_has_no_starting_window() {
        let t = tasks();
        let boot = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(t.starting_window_task(HOST), None);
        t.enable_display();
        assert_eq!(t.starting_window_task(HOST), None);
        // the oldest hosted Task decides: a later one of the same host is not opened at the start
        t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(t.starting_window_task(HOST), None);
        let launched = t.new_task(7, "com.example.app", HOST + 1, three_quarters());
        assert_eq!(t.starting_window_task(HOST + 1), Some(launched));
        assert_eq!(t.host(boot), Some(HOST));
    }

    #[test]
    fn only_the_starting_host_receives_the_splash() {
        let t = tasks();
        t.enable_display();
        let task = t.new_task(7, "com.example.app", None, three_quarters());
        let splash = Arc::new(Splash {
            background: 0xff20_6090,
            icon_dp: 160,
            icon: None,
        });
        t.set_host(task, HOST, true, Some(Arc::clone(&splash)));
        assert_eq!(t.splash(task, HOST).as_deref(), Some(splash.as_ref()));
        assert_eq!(t.splash(task, HOST + 1), None);

        t.unhost(task);
        assert_eq!(t.splash(task, HOST), None);
        t.set_host(task, HOST + 1, false, Some(splash));
        assert_eq!(t.starting_window_task(HOST + 1), None);
        assert_eq!(t.splash(task, HOST + 1), None);
    }

    /// A process shows its Tasks oldest first; a removed Task leaves the lookups, its tokens and its followers, and the others stay.
    #[test]
    fn a_removed_task_leaves_its_host_tokens_and_followers() {
        let t = tasks();
        let launch = t.new_task(7, "com.example.app", HOST, three_quarters());
        let other = t.new_task(7, "com.example.app", HOST + 1, three_quarters());
        let second = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(t.hosted_by(HOST), vec![launch, second]);
        assert_eq!(t.host(other), Some(HOST + 1));
        t.bind_token(1, launch);
        t.set_process_task(HOST, Some(launch));
        assert!(t.remove(launch));
        assert!(!t.remove(launch));
        assert_eq!(t.hosted_by(HOST), vec![second]);
        assert_eq!(t.host(launch), None);
        assert_eq!(t.task_of_token(Some(&1)), None);
        assert_eq!(t.process_task(HOST), None);
        assert_eq!(t.newest_task_of(7), Some(second));
    }

    /// The display the tests use: DisplayModel's default, 1280x800, no declaration.
    fn tasks() -> Tasks<Handle> {
        Tasks::new(DisplayModel::default(), None, None).expect("the default display")
    }

    /// 3/4 of each side of the 1280x800 display: a new Task's size there, for a landscape app (AOSP desktop default bounds, DesktopModeUtils.kt:49-56).
    fn three_quarters() -> TaskSize {
        TaskSize {
            width: 960,
            height: 600,
        }
    }

    /// AOSP truncates each scaled side (`.toInt()`): 1366 x 0.75 = 1024.5 -> 1024, 2560x1600 -> 1920x1200. The app: no declared orientation or aspect, resizeable.
    #[test]
    fn initial_size_is_three_quarters_truncated() {
        let app = ActivityInput {
            orientation: crate::desktop_bounds::ActivityOrientation::Unspecified,
            resizeable: true,
            min_aspect: None,
            max_aspect: None,
        };
        let at = |width, height| {
            initial_size(
                &DisplayModel {
                    width,
                    height,
                    ..DisplayModel::default()
                },
                &app,
            )
        };
        assert_eq!(at(1366, 768), size(1024, 576));
        assert_eq!(at(2560, 1600), size(1920, 1200));
        // by hand: 1200 x 0.75 = 900 px = 562.5 logical at 256 dpi -> 563 -> 900.8 -> 901
        let fractional = DisplayModel {
            width: 1920,
            height: 1200,
            dpi: 256,
            ..DisplayModel::default()
        };
        assert_eq!(initial_size(&fractional, &app), size(1440, 901));
    }

    fn size(width: i32, height: i32) -> TaskSize {
        TaskSize { width, height }
    }

    /// Two Tasks of one app hold their own bounds: both start at the initial size, each keeps the size set for it, and no resize changes the display.
    #[test]
    fn tasks_of_one_uid_hold_their_own_bounds() {
        let t = tasks();
        let (main, second) = (
            t.new_task(10_123, "com.example.app", HOST, three_quarters()),
            t.new_task(10_123, "com.example.app", HOST, three_quarters()),
        );
        assert_ne!(main, second);
        assert_eq!(t.owner(main), Some(10_123));
        assert_eq!(t.owner(second), Some(10_123));
        assert_eq!(t.size(main), Some(three_quarters()));
        assert_eq!(t.size(second), Some(three_quarters()));
        assert!(t.set_size(main, size(352, 272)));
        assert!(t.set_size(second, size(288, 208)));
        assert_eq!(t.size(main), Some(size(352, 272)));
        assert_eq!(t.size(second), Some(size(288, 208)));
        assert_eq!(t.display(), DisplayModel::default());
    }

    /// Each Task keeps the package of the launch that made it: the window's app id is read from its Task, not from the window.
    #[test]
    fn a_task_keeps_its_launch_package() {
        let t = tasks();
        let (main, other) = (
            t.new_task(10_123, "com.example.app", HOST, three_quarters()),
            t.new_task(10_124, "com.example.other", HOST, three_quarters()),
        );
        assert_eq!(t.package(main).as_deref(), Some("com.example.app"));
        assert_eq!(t.package(other).as_deref(), Some("com.example.other"));
        assert_eq!(t.package(TaskId::from_raw(99).expect("positive")), None);
    }

    /// Setting the size a Task already has is no change; each change replaces the size, so the last one set is the one kept. Back to the initial size is a change: the entry is kept, not dropped.
    #[test]
    fn a_kept_task_ignores_its_window_and_keeps_its_dpi() {
        let t = tasks();
        let task = t.new_task(7, "com.example.app", HOST, size(750, 900));
        t.freeze(task);
        assert!(!t.set_size(task, size(1440, 900)));
        assert_eq!(t.kept_size(task), Some(size(750, 900)));
        // a monitor of twice the density rescales a following Task, not a kept one
        let dpi = t.display().dpi;
        let monitor = DisplayModel {
            dpi: 2 * dpi,
            ..t.display()
        };
        t.set_monitor(monitor).expect("an undeclared display");
        assert_eq!(t.size_and_dpi(task), Some((size(750, 900), dpi)));
        // an orientation reshape turns it
        assert!(t.replace_size(task, size(900, 750)));
        assert_eq!(t.kept_size(task), Some(size(900, 750)));
    }

    #[test]
    fn set_size_reports_changes_and_keeps_the_last() {
        let t = tasks();
        let task = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert!(t.set_size(task, size(1000, 700)));
        assert!(t.set_size(task, size(900, 650)));
        assert!(t.set_size(task, size(800, 600)));
        assert!(!t.set_size(task, size(800, 600)));
        assert_eq!(t.size(task), Some(size(800, 600)));
        assert!(t.set_size(task, three_quarters()));
        assert_eq!(t.size(task), Some(three_quarters()));
        assert!(!t.set_size(task, three_quarters()));
    }

    /// A new night state lists every Task and renumbers its configuration; the state it already has lists none.
    #[test]
    fn set_night_lists_every_task_on_a_change_only() {
        let t = tasks();
        let first = t.new_task(7, "com.example.a", HOST, three_quarters());
        let second = t.new_task(8, "com.example.b", HOST, three_quarters());
        assert_eq!(t.night(), Night::No);
        let dark = Night::Desktop { dark: true };
        assert_eq!(t.set_night(dark), Some(vec![first, second]));
        assert_eq!(t.night(), dark);
        assert_eq!(t.config_seq(first), 1);
        assert_eq!(t.set_night(dark), None);
        assert_eq!(t.config_seq(first), 1);
        assert_eq!(t.set_night(Night::No), Some(vec![first, second]));
        assert_eq!(t.config_seq(second), 2);
    }

    /// One number per size: 0 before the first change, up by one at each change, not at a size it already has; none for no Task.
    #[test]
    fn config_seq_follows_the_size_changes() {
        let t = tasks();
        let task = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(t.config_seq(task), 0);
        t.set_size(task, size(1000, 700));
        assert_eq!(t.config_seq(task), 1);
        t.set_size(task, size(1000, 700));
        assert_eq!(t.config_seq(task), 1);
        t.set_size(task, size(900, 650));
        assert_eq!(t.config_seq(task), 2);
    }

    /// A monitor whose size, density or rotation changes renumbers every Task's override; the same monitor again changes nothing; a refresh rate alone renumbers none. Each Task keeps its dp:
    /// at scale 2 (density 160 -> 320) its px double, 1000x700 -> 2000x1400 and 960x600 -> 1920x1200.
    #[test]
    fn set_monitor_renumbers_every_task_on_a_configuration_change_only() {
        let t = tasks();
        let sized = t.new_task(7, "com.example.app", HOST, three_quarters());
        let fresh = t.new_task(8, "com.example.other", HOST, three_quarters());
        t.set_size(sized, size(1000, 700));
        let monitor = DisplayModel::from_monitor(1920, 1080, Some(60.0), 2.0, 0, None);
        assert_eq!(
            t.set_monitor(monitor),
            Ok((DisplayChange::Config(vec![sized, fresh]), monitor))
        );
        assert_eq!(t.display(), monitor);
        assert_eq!((t.config_seq(sized), t.config_seq(fresh)), (2, 1));
        assert_eq!(t.size(sized), Some(size(2000, 1400)));
        assert_eq!(t.size(fresh), Some(size(1920, 1200)));
        assert_eq!(
            t.set_monitor(monitor),
            Ok((DisplayChange::Unchanged, monitor))
        );
        assert_eq!(t.config_seq(sized), 2);
        let faster = DisplayModel::from_monitor(1920, 1080, Some(120.0), 2.0, 0, None);
        assert_eq!(t.set_monitor(faster), Ok((DisplayChange::Refresh, faster)));
        assert_eq!(t.display().refresh_hz, 120.0);
        assert_eq!((t.config_seq(sized), t.config_seq(fresh)), (2, 1));
    }

    /// A monitor of `px` physical pixels at `scale`, turned by `turns` quarters.
    fn monitor(px: (u32, u32), scale: f64, turns: u8) -> DisplayModel {
        DisplayModel::from_monitor(px.0, px.1, Some(60.0), scale, turns, None)
    }

    /// Gate (d): the certainty table. Held = what the first monitor gives; density 160 x scale (160, 200, 256, 320).
    #[test]
    fn the_display_is_certain_only_when_every_monitor_gives_it() {
        let phone = Some(Declaration {
            width_dp: 411,
            height_dp: 914,
        });
        let certain = |monitors: &[DisplayModel], declared| {
            let held = DisplayModel::of(monitors[0], declared).expect("in range");
            display_certain(monitors, declared, 0, &held)
        };
        for scale in [1.0, 1.25, 1.6, 2.0] {
            let one = monitor((2560, 1600), scale, 0);
            assert!(certain(&[one], None), "{scale}");
            assert!(certain(&[one, one], None), "{scale}");
            // a later rate is a display event
            let faster = DisplayModel {
                refresh_hz: 144.0,
                ..one
            };
            assert!(certain(&[one, faster], None), "{scale}");
        }
        let laptop = monitor((2560, 1600), 1.6, 0);
        for other in [
            monitor((1920, 1080), 1.6, 0),
            monitor((2560, 1600), 1.25, 0),
            monitor((1600, 2560), 1.6, 1),
            // upside down against a quarter turn
            monitor((2560, 1600), 1.6, 3),
        ] {
            assert!(!certain(&[laptop, other], None), "{other:?}");
        }
        // a declared display: size and turn of the monitor do not show, its density does
        assert!(certain(&[laptop, monitor((1920, 1080), 1.6, 1)], phone));
        assert!(!certain(&[laptop, monitor((2560, 1600), 2.0, 0)], phone));
        // held differs from the one monitor (atld --monitor), and nothing listed
        assert!(!display_certain(
            &[laptop],
            None,
            0,
            &DisplayModel::default()
        ));
        assert!(!display_certain(&[], None, 0, &laptop));
        assert!(!display_certain(&[], phone, 0, &laptop));
    }

    /// A monitor change with no window open reaches the display and renumbers the Tasks; unlike monitors, or an open window, leave it alone.
    #[test]
    fn an_agreed_monitor_change_with_no_window_open_updates_the_display() {
        let at_one = monitor((1920, 1080), 1.0, 0);
        let at_two = monitor((1920, 1080), 2.0, 0);
        let t = tasks().with_monitors(vec![DisplayModel::default()]);
        assert!(t.display_certain());
        let task = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(
            t.set_monitors(vec![at_two, at_two]),
            Some((DisplayChange::Config(vec![task]), at_two))
        );
        assert_eq!(t.display(), at_two);
        assert!(t.display_certain());
        assert_eq!(t.set_monitors(vec![at_two, at_one]), None);
        assert_eq!(t.display(), at_two);
        assert!(!t.display_certain());
        assert_eq!(t.set_monitors(Vec::new()), None);
        assert!(!t.display_certain());
        t.bind_token(100, task);
        t.add_window(task, 1, None, 2, Placement::default(), 100);
        assert_eq!(t.set_monitors(vec![at_one]), None);
        assert_eq!(t.display(), at_two);
        assert!(!t.display_certain());
    }

    /// A window that reports another configuration than the certain one wins: not certain until a list agrees.
    #[test]
    fn a_contradicting_window_report_is_certain_again_once_the_list_agrees() {
        let t = tasks().with_monitors(vec![DisplayModel::default()]);
        let other = monitor((1920, 1080), 2.0, 0);
        assert!(t.display_certain());
        assert!(t.set_monitor(other).is_ok());
        assert_eq!(t.display(), other);
        assert!(!t.display_certain());
        assert!(t.set_monitors(vec![other]).is_some());
        assert!(t.display_certain());
    }

    /// The laptop declared 411x914 dp shows 658x1462 px (see display_model.rs). A monitor at scale 5 (800 dpi) would need 4570 px on a side: refused, and the state stays.
    #[test]
    fn declared_display_follows_the_monitor_density_and_a_refusal_keeps_the_state() {
        let laptop = DisplayModel::from_monitor(2560, 1600, Some(120.0), 1.6, 0, None);
        let declared = Declaration {
            width_dp: 411,
            height_dp: 914,
        };
        let t: Tasks<Handle> = Tasks::new(laptop, Some(declared), None).expect("in range");
        assert_eq!((t.display().width, t.display().height), (658, 1462));
        let too_dense = DisplayModel::from_monitor(2560, 1600, None, 5.0, 0, None);
        assert!(t.set_monitor(too_dense).is_err());
        let kept = t.display();
        assert_eq!(kept.width, 658);
        assert_eq!(t.set_monitor(laptop), Ok((DisplayChange::Unchanged, kept)));
    }

    /// A declared 411x914 dp display is its Task: 411x914 px at 160 dpi, 658x1462 at 256 (411 x 1.6 = 657.6, 914 x 1.6 = 1462.4), and back. A resized Task keeps its dp: 300x500 -> 480x800.
    #[test]
    fn a_task_on_a_declared_display_is_the_display_and_keeps_its_dp() {
        let declared = Declaration {
            width_dp: 411,
            height_dp: 914,
        };
        let landscape = ActivityInput {
            orientation: crate::desktop_bounds::ActivityOrientation::Landscape,
            resizeable: true,
            min_aspect: None,
            max_aspect: None,
        };
        let at = |scale| DisplayModel::from_monitor(1920, 1200, Some(60.0), scale, 0, None);
        let t: Tasks<Handle> = Tasks::new(at(1.0), Some(declared), None).expect("in range");
        assert_eq!(t.opening_size(&landscape), size(411, 914));
        let full = t.new_task(7, "com.example.app", HOST, t.opening_size(&landscape));
        let resized = t.new_task(7, "com.example.app", HOST, size(300, 500));
        t.set_monitor(at(1.6)).expect("in range");
        assert_eq!(t.size(full), Some(size(658, 1462)));
        assert_eq!(t.full_display(), Some(size(658, 1462)));
        assert_eq!(t.size(resized), Some(size(480, 800)));
        t.set_monitor(at(1.0)).expect("in range");
        assert_eq!(t.size(full), Some(size(411, 914)));
        assert_eq!(tasks().full_display(), None);
        assert_eq!(tasks().opening_size(&landscape), three_quarters());
    }

    /// A landscape request on the phone of the gates (411x914 dp at mdpi, portrait natural) turns the display to 914x411 with rotation 1 (AOSP's portrait -> landscape 1): the Task takes
    /// the turned display, its configuration is renumbered once, and a monitor report of the same display keeps the turn. A repeat of the request changes nothing.
    #[test]
    fn a_landscape_request_turns_a_declared_phone_display() {
        use atl_services_types::packages::SCREEN_ORIENTATION_LANDSCAPE;
        let declared = Declaration {
            width_dp: 411,
            height_dp: 914,
        };
        let at = |scale| DisplayModel::from_monitor(1920, 1200, Some(60.0), scale, 0, None);
        let t: Tasks<Handle> = Tasks::new(at(1.0), Some(declared), None).expect("in range");
        let task = t.new_task(7, "com.example.app", HOST, size(411, 914));
        assert_eq!(
            t.request_orientation(SCREEN_ORIENTATION_LANDSCAPE, "launch"),
            DisplayChange::Config(vec![task])
        );
        assert_eq!(
            (t.display().width, t.display().height, t.display().rotation),
            (914, 411, 1)
        );
        assert_eq!(t.size(task), Some(size(914, 411)));
        assert_eq!(t.config_seq(task), 1);
        assert_eq!(
            t.set_monitor(at(1.0)),
            Ok((DisplayChange::Unchanged, t.display()))
        );
        assert_eq!(t.display().rotation, 1);
        assert_eq!(
            t.request_orientation(SCREEN_ORIENTATION_LANDSCAPE, "launch"),
            DisplayChange::Unchanged
        );
        assert_eq!(t.config_seq(task), 1);
    }

    /// At 256 dpi (a 1.6 monitor) the declared 411x914 dp is 658x1462 px (411 x 1.6 = 657.6 -> 658, 914 x 1.6 = 1462.4 -> 1462); turned, 1462x658 with rotation 1, and the Task follows.
    #[test]
    fn the_turn_follows_the_monitor_density() {
        use atl_services_types::packages::SCREEN_ORIENTATION_LANDSCAPE;
        let declared = Declaration {
            width_dp: 411,
            height_dp: 914,
        };
        let at = |scale| DisplayModel::from_monitor(2560, 1600, Some(120.0), scale, 0, None);
        let t: Tasks<Handle> = Tasks::new(at(1.0), Some(declared), None).expect("in range");
        let task = t.new_task(7, "com.example.app", HOST, size(411, 914));
        t.request_orientation(SCREEN_ORIENTATION_LANDSCAPE, "launch");
        let monitor = at(1.6);
        let (change, display) = t.set_monitor(monitor).expect("in range");
        assert_eq!(change, DisplayChange::Config(vec![task]));
        assert_eq!(
            (display.width, display.height, display.dpi, display.rotation),
            (1462, 658, 256, 1)
        );
        assert_eq!(t.size(task), Some(size(1462, 658)));
    }

    /// A window's monitor report of the same display keeps the turn (set_monitor applies the rotation the requests set): `Unchanged`, rotation 1 kept. A density change
    /// turns the new density's size too.
    #[test]
    fn a_monitor_report_keeps_the_rotation() {
        use atl_services_types::packages::SCREEN_ORIENTATION_LANDSCAPE;
        let declared = Declaration {
            width_dp: 411,
            height_dp: 914,
        };
        let at = |scale| DisplayModel::from_monitor(1920, 1200, Some(60.0), scale, 0, None);
        let t: Tasks<Handle> = Tasks::new(at(1.0), Some(declared), None).expect("in range");
        t.request_orientation(SCREEN_ORIENTATION_LANDSCAPE, "launch");
        assert_eq!(
            t.set_monitor(at(1.0)),
            Ok((DisplayChange::Unchanged, t.display()))
        );
        assert_eq!(
            (t.display().width, t.display().height, t.display().rotation),
            (914, 411, 1)
        );
        let (change, display) = t.set_monitor(at(1.6)).expect("in range");
        assert!(matches!(change, DisplayChange::Config(_)));
        assert_eq!(
            (display.width, display.height, display.rotation),
            (1462, 658, 1)
        );
    }

    /// Undeclared displays are the monitor's: a fixed request turns nothing, and a 600 dp smallest side (AOSP's large-screen rule) ignores requests too.
    #[test]
    fn requests_turn_only_a_declared_display_under_600_dp() {
        use atl_services_types::packages::SCREEN_ORIENTATION_LANDSCAPE;
        let t = tasks();
        assert_eq!(
            t.request_orientation(SCREEN_ORIENTATION_LANDSCAPE, "launch"),
            DisplayChange::Unchanged
        );
        assert_eq!(t.display().rotation, 0);
        let wide = Declaration {
            width_dp: 600,
            height_dp: 914,
        };
        let t: Tasks<Handle> =
            Tasks::new(DisplayModel::default(), Some(wide), None).expect("in range");
        assert_eq!(
            t.request_orientation(SCREEN_ORIENTATION_LANDSCAPE, "launch"),
            DisplayChange::Unchanged
        );
        assert_eq!(
            (t.display().width, t.display().height, t.display().rotation),
            (600, 914, 0)
        );
    }

    /// A Task that does not exist has no owner, no size, and takes no size.
    #[test]
    fn unknown_task_is_refused() {
        let t = tasks();
        let ghost = TaskId::from_raw(99).expect("positive");
        assert_eq!(t.owner(ghost), None);
        assert!(!t.set_size(ghost, size(352, 272)));
        assert_eq!(t.size(ghost), None);
    }

    /// The wire form: zero and negative numbers name no Task; a Task's number round-trips.
    #[test]
    fn task_numbers_round_trip_and_refuse_non_positive() {
        let t = tasks();
        let task = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(TaskId::from_raw(0), None);
        assert_eq!(TaskId::from_raw(-1), None);
        assert_eq!(TaskId::from_raw(task.raw()), Some(task));
    }

    /// An activity's token names its Task: the bound token finds it, no token and an unbound token find none; a token bound again takes the new Task.
    #[test]
    fn activity_tokens_name_their_task() {
        let t = tasks();
        let (first, second) = (
            t.new_task(7, "com.example.app", HOST, three_quarters()),
            t.new_task(7, "com.example.app", HOST, three_quarters()),
        );
        t.bind_token(1, first);
        assert_eq!(t.task_of_token(Some(&1)), Some(first));
        assert_eq!(t.task_of_token(None), None);
        assert_eq!(t.task_of_token(Some(&2)), None);
        t.bind_token(1, second);
        assert_eq!(t.task_of_token(Some(&1)), Some(second));
    }

    /// A window belongs to the Task it was added under: two Tasks of one app list their own windows; a window added twice is kept once; a removed one is gone.
    #[test]
    fn windows_belong_to_their_task() {
        let t = tasks();
        let (main, second) = (
            t.new_task(7, "com.example.app", HOST, three_quarters()),
            t.new_task(7, "com.example.app", HOST, three_quarters()),
        );
        let p = Placement::default();
        t.add_window(main, 100, Some(101), 40, p, 1);
        t.add_window(second, 200, Some(201), 41, p, 1);
        t.add_window(main, 100, None, 42, p, 1);
        assert_eq!(t.windows_of(main), vec![(100, p)]);
        assert_eq!(t.windows_of(second), vec![(200, p)]);
        assert_eq!(t.window_pid(&100), Some(40), "the first add is kept");
        assert_eq!(t.task_of_input(&101), Some(main));
        assert_eq!(t.task_of_input(&201), Some(second));
        assert_eq!(t.task_of_input(&100), None, "a client is no input token");
        t.remove_window(&100);
        assert!(t.windows_of(main).is_empty());
        assert_eq!(t.window_pid(&100), None);
        assert_eq!(t.task_of_input(&101), None);
        assert_eq!(t.windows_of(second), vec![(200, p)]);
    }

    /// A process follows one Task at a time; following none (or dying) drops it; only a real change reports true.
    #[test]
    fn a_process_follows_one_task() {
        let t = tasks();
        let (main, second) = (
            t.new_task(7, "com.example.app", HOST, three_quarters()),
            t.new_task(7, "com.example.app", HOST, three_quarters()),
        );
        assert_eq!(t.process_task(40), None);
        assert!(t.set_process_task(40, Some(main)));
        assert!(!t.set_process_task(40, Some(main)), "unchanged");
        assert!(t.set_process_task(41, Some(main)));
        assert_eq!(t.processes_following(main), vec![40, 41]);
        assert!(t.set_process_task(40, Some(second)));
        assert_eq!(t.process_task(40), Some(second));
        assert_eq!(t.processes_following(main), vec![41]);
        assert!(t.set_process_task(41, None));
        assert!(!t.set_process_task(41, None), "unchanged");
        assert!(t.processes_following(main).is_empty());
    }

    /// A Task is shown by its host and by each viewer (a callee process of another package, W1): the host is never its own viewer, a viewer counts once, a process shows only the Tasks it hosts or views,
    /// a dead process leaves every Task it viewed, and a removed Task keeps no viewer.
    #[test]
    fn a_task_is_shown_by_its_host_and_its_viewers() {
        let t = tasks();
        let (first, second) = (
            t.new_task(7, "com.example.app", HOST, three_quarters()),
            t.new_task(7, "com.example.app", HOST, three_quarters()),
        );
        assert!(!t.add_viewer(first, HOST), "the host is no viewer");
        assert!(t.add_viewer(first, 50));
        assert!(!t.add_viewer(first, 50), "once");
        assert!(t.add_viewer(second, 50));
        assert!(t.add_viewer(first, 51));
        assert!(!t.add_viewer(TaskId::from_raw(99).unwrap(), 50), "no Task");
        assert_eq!(t.viewers(first), vec![50, 51]);
        assert!(t.shows(first, HOST) && t.shows(first, 50) && t.shows(first, 51));
        assert!(!t.shows(first, 52));
        assert_eq!(t.viewed_by(50), vec![first, second]);
        assert_eq!(t.hosted_by(50), vec![], "a viewer hosts nothing");
        assert_eq!(t.drop_viewer(50), vec![first, second]);
        assert!(!t.shows(first, 50));
        assert_eq!(t.viewers(first), vec![51]);
        assert!(t.remove(first));
        assert!(t.viewers(first).is_empty());
        assert!(!t.shows(first, 51));
    }

    /// The host's handle is asked once per Task, answered once, and a viewer's OPEN_TASK is marked once; a viewer that leaves is out of the Task.
    #[test]
    fn a_task_asks_its_host_for_the_handle_once() {
        let t = tasks();
        let task = t.new_task(7, "com.example.app", HOST, three_quarters());
        assert_eq!(t.handle(task), None);
        assert!(!t.set_handle(task, Some("h".into())), "not asked");
        assert!(t.ask_handle(task));
        assert!(!t.ask_handle(task), "once");
        assert_eq!(t.handle(task), Some(WindowHandle::Asked));
        assert!(t.set_handle(task, Some("h".into())));
        assert!(!t.set_handle(task, None), "answered once");
        assert_eq!(t.handle(task), Some(WindowHandle::Known(Some("h".into()))));
        assert!(!t.mark_opened(task, 50), "no viewer yet");
        assert!(t.add_viewer(task, 50));
        assert!(t.mark_opened(task, 50));
        assert!(!t.mark_opened(task, 50), "once");
        assert!(t.remove_viewer(task, 50));
        assert!(!t.remove_viewer(task, 50));
        assert!(!t.shows(task, 50));
    }

    /// A relayout's placement replaces the add's, and `resized` reads it back per window.
    #[test]
    fn a_processs_windows_are_published_in_order_at_each_change() {
        let t = tasks();
        let task = t.new_task(1000, "p", 40, three_quarters());
        t.bind_token(1, task);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        t.set_window_sink(
            40,
            Box::new(move |_, list| {
                let inputs: Vec<_> = list.iter().map(|w| (w.input, w.visible)).collect();
                sink.lock().expect("sink lock").push(inputs);
            }),
        );
        let kind = |r#type| Placement {
            r#type,
            ..Placement::default()
        };
        // a dialog, then the activity's base window, which goes below it
        t.add_window(task, 10, Some(11), 40, kind(2), 1);
        t.add_window(task, 20, Some(21), 40, kind(1), 1);
        t.update_window(&20, |w| w.visible = true);
        t.remove_window(&10);
        assert_eq!(
            *seen.lock().expect("sink lock"),
            [
                vec![(Some(21), true), (Some(11), false)],
                vec![(Some(21), true)],
            ]
        );
    }

    /// Task.mDimmer: the topmost visible dimming window has the Task's one dim; once it hides or goes, the one below takes it.
    #[test]
    fn a_task_has_one_dim_below_its_topmost_dimming_window() {
        let t = tasks();
        let task = t.new_task(1000, "p", 40, three_quarters());
        t.bind_token(1, task);
        t.bind_token(2, task);
        let dimming = |amount| Placement {
            r#type: 1,
            flags: FLAG_DIM_BEHIND,
            dim_amount: amount,
            ..Placement::default()
        };
        t.add_window(task, 10, None, 40, dimming(0.5), 1);
        t.add_window(task, 20, None, 40, dimming(0.25), 2);
        for (window, layer) in [(10, 100), (20, 200)] {
            t.update_window(&window, |w| {
                w.visible = true;
                w.layer = Some(layer);
            });
        }
        assert_eq!(t.dims(task, 40), [(200, 0.25), (100, 0.0)]);
        assert_eq!(t.dims(task, 41), [], "another process's toplevel");
        t.update_window(&20, |w| w.visible = false);
        assert_eq!(t.dims(task, 40), [(200, 0.0), (100, 0.5)]);
        assert_eq!(t.remove_window(&20), Some(task));
        assert_eq!(t.dims(task, 40), [(100, 0.5)]);
    }

    #[test]
    fn placement_follows_relayout() {
        let t = tasks();
        let main = t.new_task(7, "com.example.app", HOST, three_quarters());
        t.add_window(main, 100, None, 40, Placement::default(), 1);
        let popup = Placement {
            r#type: 1000,
            requested: (196, 160),
            ..Placement::default()
        };
        t.set_placement(&100, popup);
        assert_eq!(t.placement(&100), Some(popup));
        assert_eq!(t.windows_of(main), vec![(100, popup)]);
        t.set_placement(&999, Placement::default());
        assert_eq!(t.placement(&999), None);
    }

    /// Frame sequence numbers only go up.
    #[test]
    fn sequence_numbers_increase() {
        let t = tasks();
        assert_eq!(t.next_seq(), 1);
        assert_eq!(t.next_seq(), 2);
    }
}
