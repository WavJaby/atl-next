// SPDX-License-Identifier: AGPL-3.0-or-later
//! The compositor registry service (compositor_registry.rs is the protocol). REGISTER takes the app process's UI agent (ui_agent.rs) and compositor, kept under the calling process (uid + binder
//! calling pid, ui_agents.rs) in the table the window service reads: constructor injection into [`Registry`], so the table is not part of the interface.

use std::io::Write;
use std::sync::Arc;

use binder::binder_impl::{Binder, BorrowedParcel, TransactionCode};
use binder::{
    BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, StatusCode, ThreadState,
    declare_binder_interface,
};

use crate::activity::ActivityManager;
use crate::input::KeyMaps;
use crate::process_control::UsageMeter;
use crate::sensor::SensorHub;
use crate::tasks::{DisplayChange, TaskId, TaskSize, Tasks};
use crate::ui_agents::{AppProcess, UiAgents};
use atl_services_types::compositor_registry::{
    DESCRIPTOR, GET_COMPOSER, GET_DISPLAY, KEY_MAP, REGISTER, REMOVE_TASK, REPORT_MONITOR,
    SENSOR_STATUS, SET_BOUNDS, SensorStatus, Splash, TASK_HANDLE, TASK_INFO, USAGE,
    encode_sensor_status,
};
use atl_services_types::display_model::DisplayModel;
use atl_services_types::permission::{SHELL_UID, SYSTEM_UID};

/// The interface name counters use.
const INTERFACE: &str = "ICompositorRegistry";

/// TASK_INFO's reply for a process with a Task: the Task, the window's opening size, the dpi it is expressed in and the Task's package.
pub struct TaskInfo {
    pub task: TaskId,
    /// the display is certain: a window will not report another configuration ([`Tasks::display_certain`])
    pub certain: bool,
    pub size: TaskSize,
    pub dpi: i32,
    pub package: String,
    pub splash: Option<Arc<Splash>>,
}

pub trait ICompositorRegistry: Interface {
    /// REGISTER once its arguments are read: the agent and the compositor are kept under the calling process `caller`, until the agent dies.
    fn register(
        &self,
        caller: AppProcess,
        ui_agent: SpIBinder,
        composer: SpIBinder,
    ) -> Result<(), StatusCode>;

    /// GET_COMPOSER once the package is read: the compositor of the process the newest launch of `package` made its Task in (the process whose window shows it), for a caller that is the shell
    /// or the system uid; any other caller gets SECURITY (compositor_registry.rs GET_COMPOSER).
    fn composer(&self, caller_uid: u32, package: &str) -> binder::Result<Option<SpIBinder>>;

    /// SET_BOUNDS once its arguments are read: Task `task` (its number, tasks.rs) is `width` x `height` physical pixels. The caller's uid must own the Task; a non-positive size is refused; a size change notifies the Task's windows.
    /// Returns the size a size-compat Task keeps instead (size_compat.rs); None: the Task took this one.
    fn set_bounds(
        &self,
        caller_uid: u32,
        task: i32,
        width: i32,
        height: i32,
    ) -> Result<Option<TaskSize>, StatusCode>;

    /// REPORT_MONITOR once its argument is read: the window's monitor in the `WxH@hz,dpi,rotation` form. The caller's uid must own a Task; a malformed or refused monitor is refused; a display
    /// change reaches every app (registry `display_changed`). Returns the display the services answer with.
    fn report_monitor(&self, caller_uid: u32, monitor: &str) -> Result<DisplayModel, StatusCode>;

    /// REMOVE_TASK once its argument is read: the desktop closed the window of Task `task`. The caller's uid must own the Task, as for SET_BOUNDS.
    fn remove_task(&self, caller_uid: u32, task: i32) -> Result<(), StatusCode>;

    /// TASK_INFO once the caller's pid is read: the size the process's window opens at and its Task's package; None for a process with no Task, which opens no window (compositor_registry.rs TASK_INFO).
    fn task_info(&self, caller_pid: i32) -> Result<Option<TaskInfo>, StatusCode>;

    /// KEY_MAP once the device id is read: that device's key map in Parcel form, empty for an unknown device (compositor_registry.rs KEY_MAP).
    fn key_map(&self, device_id: i32) -> Result<Vec<u8>, StatusCode>;

    /// GET_DISPLAY: the display the services answer with now (compositor_registry.rs GET_DISPLAY).
    fn display(&self) -> Result<DisplayModel, StatusCode>;

    /// SENSOR_STATUS: the sensor service's listed sensors now; none without the service.
    fn sensors(&self) -> Result<Vec<SensorStatus>, StatusCode>;
    /// USAGE: the run's use as the caller's app sees it (atl-services-types `usage::Report`, JSON).
    fn usage(&self, caller_pid: i32) -> Result<String, StatusCode>;

    /// TASK_HANDLE once its arguments are read: the process `caller_pid` (the Task's host) exported Task `task`'s window as `handle` (None: no handle). Others are refused.
    fn task_handle(
        &self,
        caller_pid: i32,
        task: i32,
        handle: Option<&str>,
    ) -> Result<(), StatusCode>;
}

declare_binder_interface! {
    ICompositorRegistry[DESCRIPTOR] {
        native: BnCompositorRegistry(on_transact),
        proxy: BpCompositorRegistry,
    }
}

/// The protocol's name of `code` (compositor_registry.rs), for the reply hook.
fn method_name(code: TransactionCode) -> Option<&'static str> {
    [
        (REGISTER, "REGISTER"),
        (GET_COMPOSER, "GET_COMPOSER"),
        (SET_BOUNDS, "SET_BOUNDS"),
        (REPORT_MONITOR, "REPORT_MONITOR"),
        (TASK_INFO, "TASK_INFO"),
        (REMOVE_TASK, "REMOVE_TASK"),
        (KEY_MAP, "KEY_MAP"),
        (GET_DISPLAY, "GET_DISPLAY"),
        (TASK_HANDLE, "TASK_HANDLE"),
        (SENSOR_STATUS, "SENSOR_STATUS"),
        (USAGE, "USAGE"),
    ]
    .into_iter()
    .find_map(|(c, n)| (c == code).then_some(n))
}

/// Every `Err` leaving [`dispatch`] passes the reply hook once, as a generated `on_transact`'s does.
fn on_transact(
    service: &dyn ICompositorRegistry,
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

/// REGISTER: the UI agent and compositor; the calling process (uid, pid) is taken from the transaction.
fn dispatch(
    service: &dyn ICompositorRegistry,
    code: TransactionCode,
    data: &BorrowedParcel<'_>,
    reply: &mut BorrowedParcel<'_>,
) -> Result<(), StatusCode> {
    if code == GET_COMPOSER {
        let package: String = data.read()?;
        // the reply is AOSP's: the exception header (Status, ok or SECURITY), then the value
        return match service.composer(ThreadState::get_calling_uid(), &package) {
            Ok(composer) => {
                reply.write(&Status::ok())?;
                reply.write(&composer)
            }
            Err(status) => {
                reply.write(&status)?;
                atl_diag::binder_reply(
                    INTERFACE,
                    method_name(code),
                    code,
                    status.exception_code() as i32,
                    status.transaction_error() as i32,
                );
                Ok(())
            }
        };
    }
    if code == SET_BOUNDS {
        let task: i32 = data.read()?;
        let width: i32 = data.read()?;
        let height: i32 = data.read()?;
        let kept = service.set_bounds(ThreadState::get_calling_uid(), task, width, height)?;
        // 0 x 0: the Task follows its window (compositor_registry.rs SET_BOUNDS)
        let (width, height) = kept.map_or((0, 0), |s| (s.width, s.height));
        reply.write(&width)?;
        return reply.write(&height);
    }
    if code == REMOVE_TASK {
        let task: i32 = data.read()?;
        return service.remove_task(ThreadState::get_calling_uid(), task);
    }
    if code == REPORT_MONITOR {
        let monitor: String = data.read()?;
        // the reply is the display the services answer with, in the monitor's form: the compositor takes it as its own
        let display = service.report_monitor(ThreadState::get_calling_uid(), &monitor)?;
        return reply.write(&display.to_arg());
    }
    if code == TASK_INFO {
        // no Task: 0 x 0, dpi 0, an empty package, Task 0 and not certain (compositor_registry.rs TASK_INFO)
        let (width, height, dpi, package, task, certain, splash) =
            match service.task_info(ThreadState::get_calling_pid())? {
                Some(info) => (
                    info.size.width,
                    info.size.height,
                    info.dpi,
                    info.package,
                    info.task.raw(),
                    info.certain,
                    info.splash,
                ),
                None => (0, 0, 0, String::new(), 0, false, None),
            };
        reply.write(&width)?;
        reply.write(&height)?;
        reply.write(&dpi)?;
        reply.write(&package)?;
        reply.write(&task)?;
        reply.write(&certain)?;
        reply.write(&splash.is_some())?;
        if let Some(splash) = splash {
            reply.write(&(splash.background as i32))?;
            reply.write(&splash.icon_dp)?;
            reply.write(&splash.icon)?;
        }
        return Ok(());
    }
    if code == GET_DISPLAY {
        return reply.write(&service.display()?.to_arg());
    }
    if code == SENSOR_STATUS {
        let status = encode_sensor_status(&service.sensors()?).map_err(|why| {
            atl_diag::set_cause(&why);
            StatusCode::UNKNOWN_ERROR
        })?;
        return reply.write(&status);
    }
    if code == USAGE {
        return reply.write(&service.usage(ThreadState::get_calling_pid())?);
    }
    if code == TASK_HANDLE {
        let task: i32 = data.read()?;
        let handle: Option<String> = data.read()?;
        return service.task_handle(ThreadState::get_calling_pid(), task, handle.as_deref());
    }
    if code == KEY_MAP {
        let device_id: i32 = data.read()?;
        return reply.write(&service.key_map(device_id)?);
    }
    if code != REGISTER {
        return Err(StatusCode::UNKNOWN_TRANSACTION);
    }
    let ui_agent: SpIBinder = data.read()?;
    let composer: SpIBinder = data.read()?;
    service.register(AppProcess::calling(), ui_agent, composer)
}

impl ICompositorRegistry for BpCompositorRegistry {
    fn set_bounds(&self, _: u32, _: i32, _: i32, _: i32) -> Result<Option<TaskSize>, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn report_monitor(&self, _: u32, _: &str) -> Result<DisplayModel, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn remove_task(&self, _: u32, _: i32) -> Result<(), StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn task_info(&self, _: i32) -> Result<Option<TaskInfo>, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn register(&self, _: AppProcess, _: SpIBinder, _: SpIBinder) -> Result<(), StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn key_map(&self, _: i32) -> Result<Vec<u8>, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn display(&self) -> Result<DisplayModel, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn task_handle(&self, _: i32, _: i32, _: Option<&str>) -> Result<(), StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn sensors(&self) -> Result<Vec<SensorStatus>, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn usage(&self, _: i32) -> Result<String, StatusCode> {
        Err(StatusCode::INVALID_OPERATION)
    }

    fn composer(&self, _: u32, _: &str) -> binder::Result<Option<SpIBinder>> {
        Err(Status::from(StatusCode::INVALID_OPERATION))
    }
}

impl ICompositorRegistry for Binder<BnCompositorRegistry> {
    fn set_bounds(
        &self,
        caller_uid: u32,
        task: i32,
        width: i32,
        height: i32,
    ) -> Result<Option<TaskSize>, StatusCode> {
        self.0.set_bounds(caller_uid, task, width, height)
    }

    fn report_monitor(&self, caller_uid: u32, monitor: &str) -> Result<DisplayModel, StatusCode> {
        self.0.report_monitor(caller_uid, monitor)
    }

    fn remove_task(&self, caller_uid: u32, task: i32) -> Result<(), StatusCode> {
        self.0.remove_task(caller_uid, task)
    }

    fn task_info(&self, caller_pid: i32) -> Result<Option<TaskInfo>, StatusCode> {
        self.0.task_info(caller_pid)
    }

    fn register(
        &self,
        caller: AppProcess,
        ui_agent: SpIBinder,
        composer: SpIBinder,
    ) -> Result<(), StatusCode> {
        self.0.register(caller, ui_agent, composer)
    }

    fn composer(&self, caller_uid: u32, package: &str) -> binder::Result<Option<SpIBinder>> {
        self.0.composer(caller_uid, package)
    }

    fn key_map(&self, device_id: i32) -> Result<Vec<u8>, StatusCode> {
        self.0.key_map(device_id)
    }

    fn display(&self) -> Result<DisplayModel, StatusCode> {
        self.0.display()
    }

    fn task_handle(
        &self,
        caller_pid: i32,
        task: i32,
        handle: Option<&str>,
    ) -> Result<(), StatusCode> {
        self.0.task_handle(caller_pid, task, handle)
    }

    fn sensors(&self) -> Result<Vec<SensorStatus>, StatusCode> {
        self.0.sensors()
    }

    fn usage(&self, caller_pid: i32) -> Result<String, StatusCode> {
        self.0.usage(caller_pid)
    }
}

struct Registry {
    agents: Arc<UiAgents>,
    tasks: Arc<Tasks<SpIBinder>>,
    /// the activities of the Tasks: a size change reaches their app threads (activity.rs task_resized)
    activities: ActivityManager,
    /// the input service's key maps (input.rs), served by KEY_MAP
    key_maps: Arc<KeyMaps>,
    /// the sensor service's hub, served by SENSOR_STATUS; None without the service
    sensors: Option<Arc<SensorHub>>,
    /// atld's usage reader, served by USAGE
    meter: Arc<dyn UsageMeter>,
}

impl Interface for Registry {}

impl Registry {
    /// `task` (its wire number) when `caller_uid` owns it or holds a record of it (the app of a callee activity shown in the Task's window, W1: its child window sizes and closes the Task as the root's would,
    /// AOSP removeTask); otherwise PERMISSION_DENIED, its cause set for the reply hook's count.
    fn owned_task(&self, caller_uid: u32, task: i32) -> Result<TaskId, StatusCode> {
        TaskId::from_raw(task)
            .filter(|t| {
                self.tasks.owner(*t) == Some(caller_uid)
                    || self.activities.has_record(*t, caller_uid)
            })
            .ok_or_else(|| {
                atl_diag::set_cause(&format!("uid {caller_uid} does not own task {task}"));
                StatusCode::PERMISSION_DENIED
            })
    }
}

impl ICompositorRegistry for Registry {
    fn usage(&self, caller_pid: i32) -> Result<String, StatusCode> {
        self.meter.usage(caller_pid).map_err(|e| {
            atl_diag::set_cause(&format!("usage: {e}"));
            StatusCode::UNKNOWN_ERROR
        })
    }

    fn key_map(&self, device_id: i32) -> Result<Vec<u8>, StatusCode> {
        Ok(self.key_maps.of(device_id).unwrap_or_default().to_vec())
    }

    fn sensors(&self) -> Result<Vec<SensorStatus>, StatusCode> {
        Ok(self.sensors.as_ref().map_or_else(Vec::new, |h| h.status()))
    }

    fn display(&self) -> Result<DisplayModel, StatusCode> {
        Ok(self.tasks.display())
    }

    fn task_handle(
        &self,
        caller_pid: i32,
        task: i32,
        handle: Option<&str>,
    ) -> Result<(), StatusCode> {
        let task = TaskId::from_raw(task)
            .filter(|t| self.tasks.host(*t) == Some(caller_pid))
            .ok_or_else(|| {
                atl_diag::set_cause(&format!("pid {caller_pid} hosts no task {task}"));
                StatusCode::PERMISSION_DENIED
            })?;
        let _ = writeln!(
            std::io::stderr(),
            "services: task {} handle {}",
            task.raw(),
            if handle.is_some() { "exported" } else { "none" }
        );
        self.activities.task_handle(task, handle);
        Ok(())
    }

    fn remove_task(&self, caller_uid: u32, task: i32) -> Result<(), StatusCode> {
        // an app closes its own Tasks only
        let task = self.owned_task(caller_uid, task)?;
        let _ = writeln!(
            std::io::stderr(),
            "services: removeTask task {} of uid {caller_uid}",
            task.raw()
        );
        self.activities.remove_task(task);
        Ok(())
    }

    fn task_info(&self, caller_pid: i32) -> Result<Option<TaskInfo>, StatusCode> {
        // a process started for a provider, service or receiver has no Task (activity.rs start_process_locked): AOSP shows no window for it
        let Some(task) = self.activities.task_of_process(caller_pid) else {
            return Ok(None);
        };
        let (size, dpi) = self.tasks.size_and_dpi(task).ok_or(StatusCode::BAD_VALUE)?;
        let certain = self.tasks.display_certain();
        // the composer registers before its window is up: the first launch waits for the window's size
        if certain {
            self.activities.hold_launch(caller_pid, task);
        }
        Ok(Some(TaskInfo {
            task,
            certain,
            size,
            dpi,
            package: self.tasks.package(task).ok_or(StatusCode::BAD_VALUE)?,
            splash: self.tasks.splash(task, caller_pid),
        }))
    }

    fn set_bounds(
        &self,
        caller_uid: u32,
        task: i32,
        width: i32,
        height: i32,
    ) -> Result<Option<TaskSize>, StatusCode> {
        // an app sizes its own Tasks only
        let task = self.owned_task(caller_uid, task)?;
        // 0 x 0: no window will size the Task (compositor_registry.rs SET_BOUNDS)
        if width == 0 && height == 0 {
            self.activities.release_launch(task);
            return Ok(self.tasks.kept_size(task));
        }
        if width <= 0 || height <= 0 {
            atl_diag::set_cause(&format!("task {} size {width}x{height}", task.raw()));
            return Err(StatusCode::BAD_VALUE);
        }
        if self.tasks.set_size(task, TaskSize { width, height }) {
            let _ = writeln!(
                std::io::stderr(),
                "services: task {} of uid {caller_uid} bounds {width}x{height}",
                task.raw()
            );
            self.activities.task_changed(task);
        }
        // after the size is the Task's, so the launch carries it
        self.activities.release_launch(task);
        Ok(self.tasks.kept_size(task))
    }

    fn report_monitor(&self, caller_uid: u32, monitor: &str) -> Result<DisplayModel, StatusCode> {
        // only an app with a window reports its monitor: it owns a Task, or shows one as a child window (a record of its own in another app's Task)
        if !self.tasks.owns_any(caller_uid) && !self.activities.has_record_any(caller_uid) {
            atl_diag::set_cause(&format!("uid {caller_uid} owns no task"));
            return Err(StatusCode::PERMISSION_DENIED);
        }
        let model = DisplayModel::parse_arg(monitor).map_err(|why| {
            atl_diag::set_cause(&why.to_string());
            StatusCode::BAD_VALUE
        })?;
        let (change, display) = self.tasks.set_monitor(model).map_err(|why| {
            atl_diag::set_cause(&why);
            StatusCode::BAD_VALUE
        })?;
        // logged in every case: a window gate tells "the window's monitor was the start display" from "no report reached the services"
        let _ = writeln!(
            std::io::stderr(),
            "services: monitor {monitor} from uid {caller_uid}: display {}{}",
            display.to_arg(),
            match change {
                DisplayChange::Unchanged => " unchanged",
                DisplayChange::Refresh => " refresh only",
                DisplayChange::Config(_) => "",
            }
        );
        self.activities.display_changed(change);
        Ok(display)
    }

    fn register(
        &self,
        caller: AppProcess,
        ui_agent: SpIBinder,
        composer: SpIBinder,
    ) -> Result<(), StatusCode> {
        self.agents.insert(caller, ui_agent, composer)?;
        self.activities.ui_registered(caller);
        let _ = writeln!(
            std::io::stderr(),
            "services: registered the UI agent and compositor of {caller}"
        );
        Ok(())
    }

    fn composer(&self, caller_uid: u32, package: &str) -> binder::Result<Option<SpIBinder>> {
        if caller_uid != SHELL_UID && caller_uid != SYSTEM_UID {
            // counted by the reply hook (exception:SECURITY); AOSP's SecurityException: captureDisplay needs READ_FRAME_BUFFER
            return Err(Status::new_exception_str(
                ExceptionCode::SECURITY,
                Some("composer: the caller is not the shell or system"),
            ));
        }
        // AOSP's captureDisplay reads the display, which shows the Task's window: here that window's layers are in the compositor of the process the Task was launched in
        let process = self
            .tasks
            .newest_of_package(package)
            .and_then(|task| self.activities.process_of_task(task));
        let composer = process.and_then(|p| self.agents.composer(p));
        let _ = writeln!(
            std::io::stderr(),
            "services: composer of {package}: {}, {}",
            process.map_or_else(|| "no process".to_owned(), |p| p.to_string()),
            if composer.is_some() { "served" } else { "none" }
        );
        Ok(composer)
    }
}

/// A new registry binder. `agents` is the table the window service reads (system_services.rs gives both the same one); `activities` is the service a Task's size change reaches; `key_maps` the input service's; `sensors` the sensor service's hub.
pub fn new_binder(
    agents: Arc<UiAgents>,
    tasks: Arc<Tasks<SpIBinder>>,
    activities: ActivityManager,
    key_maps: Arc<KeyMaps>,
    sensors: Option<Arc<SensorHub>>,
    meter: Arc<dyn UsageMeter>,
) -> SpIBinder {
    BnCompositorRegistry::new_binder(
        Registry {
            agents,
            tasks,
            activities,
            key_maps,
            sensors,
            meter,
        },
        BinderFeatures::default(),
    )
    .as_binder()
}
