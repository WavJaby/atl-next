// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-vulkan-driver-probe: loads `vulkan.atl.so` as AOSP's libvulkan does (driver.cpp `LoadDriver` + `Hal::Open`: `dlopen(RTLD_LOCAL | RTLD_NOW)`, `HMI`, id `vulkan`, `open("vk0")`) and drives the device it returns: instance -> every physical device -> a device with one queue.
//! Judge: libvulkan's own acceptance test of a driver's handles (driver.h `SetDataInternal`): the first pointer of the VkInstance, each VkPhysicalDevice, the VkDevice and its VkQueue holds `HWVULKAN_DISPATCH_MAGIC` before libvulkan writes its table there. Prints `vk-driver: PASS ...` or `vk-driver: FAIL ...`, exit status to match.
//! `--break magic`: the judge expects another value, so every slot must be reported red (the check discriminates).
//! `--icds` (atld, after the node choice, every GPU's grant): each manifest of the default discovery loaded in a forked child (an ICD that aborts without its GPU kills only the child: excluded and named), one `vk-icd:` line each, then the run's set (icd::run_set) as atl_gralloc::node::VK_ICDS_LINE.
//! `--loader-check --expect-devices N` (atld, the apps' grant and environment): the host's Khronos loader (`libvulkan.so.1`, what GTK loads) creates an instance and must enumerate exactly N devices (N = 0: none, or `VK_ERROR_INCOMPATIBLE_DRIVER`); a loader that ignores `VK_DRIVER_FILES` shows here, before any app. Last line node::VK_LOADER_LINE.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;

use atl_gralloc::node::{self, VK_DRIVER_FILES, VK_ICDS_LINE, VK_LOADER_LINE, VK_NO_TIER, VkIcds};

use anyhow::{Context, Result, bail, ensure};
use atl_vulkan_driver::abi::hal::{
    HWVULKAN_DEVICE_0, HWVULKAN_DISPATCH_MAGIC, HWVULKAN_HARDWARE_MODULE_ID, VK_API_VERSION_1_1,
    VK_ERROR_INCOMPATIBLE_DRIVER, VK_INCOMPLETE, VK_STRUCTURE_TYPE_APPLICATION_INFO,
    VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
    VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, VK_SUCCESS, VkApplicationInfo, VkDeviceCreateInfo,
    VkDeviceQueueCreateInfo, VkInstance_T, VkInstanceCreateInfo, VkPhysicalDeviceProperties,
    hw_device_t, hw_module_t, hwvulkan_device_t,
};
use atl_vulkan_driver::icd::{self, GetInstanceProcAddr, Offer, proc};
use clap::Parser;
use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};

type H = *mut c_void;
type EnumeratePhysicalDevices = unsafe extern "C" fn(H, *mut u32, *mut H) -> i32;
type GetPhysicalDeviceProperties = unsafe extern "C" fn(H, *mut VkPhysicalDeviceProperties);
type CreateDevice =
    unsafe extern "C" fn(H, *const VkDeviceCreateInfo, *const c_void, *mut H) -> i32;
type GetDeviceProcAddr = unsafe extern "C" fn(H, *const c_char) -> Option<unsafe extern "C" fn()>;
type GetDeviceQueue = unsafe extern "C" fn(H, u32, u32, *mut H);
type DestroyDevice = unsafe extern "C" fn(H, *const c_void);
type DestroyInstance = unsafe extern "C" fn(H, *const c_void);

#[derive(Parser)]
struct Args {
    /// The driver library (vulkan.atl.so).
    #[arg(long, required_unless_present_any = ["icds", "loader_check"])]
    driver: Option<PathBuf>,
    /// The run's ICD set for `--node` instead (module doc).
    #[arg(long, conflicts_with_all = ["driver", "loader_check"])]
    icds: bool,
    /// Check the host's Khronos loader under this process's environment instead (module doc).
    #[arg(long, conflicts_with = "driver", requires = "expect_devices")]
    loader_check: bool,
    /// The devices the loader must enumerate (`vk-icds:` `devices=`).
    #[arg(long, requires = "loader_check")]
    expect_devices: Option<usize>,
    /// `magic`: the judge expects a wrong value (control).
    #[arg(long = "break", requires = "driver")]
    brk: Option<String>,
    /// gralloc's node, as atld names it in an app process (`ro.atl.gpu.render_node`).
    #[arg(long, required_unless_present = "loader_check")]
    node: Option<String>,
    /// How it was chosen (`ro.atl.gpu.node_source`): display or trial.
    #[arg(long, default_value = "trial")]
    node_source: String,
}

/// The two node properties, as atld writes them for an app process.
static PROPERTIES: OnceLock<Vec<(CString, CString)>> = OnceLock::new();

/// bionic's `__system_property_get`, exported from this executable (build.rs) so the driver finds it in the global scope as in an app process: copies the value and returns its length, 0 when unset.
///
/// # Safety
/// The caller passes a NUL-terminated name and a buffer of PROP_VALUE_MAX (92) bytes, bionic's contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __system_property_get(name: *const c_char, value: *mut c_char) -> i32 {
    // SAFETY: the caller's
    let name = unsafe { CStr::from_ptr(name) };
    let found = PROPERTIES
        .get()
        .and_then(|p| p.iter().find(|(k, _)| k.as_c_str() == name));
    let bytes = found.map_or(&[0u8][..], |(_, v)| v.as_bytes_with_nul());
    // SAFETY: the caller's buffer holds PROP_VALUE_MAX bytes; main refuses longer values
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), value, bytes.len()) };
    i32::try_from(bytes.len() - 1).unwrap_or(0)
}

/// bionic's PROP_VALUE_MAX, NUL included.
const PROP_VALUE_MAX: usize = 92;

/// The Khronos loader's soname (what GTK and every Linux Vulkan program link).
const LOADER: &str = "libvulkan.so.1";

/// `--icds`: every manifest's offer, each in its own child, then the set's line.
#[allow(
    clippy::print_stdout,
    reason = "the probe's per-manifest lines are its output"
)]
fn icds(args: &Args) -> Result<String> {
    let path = args.node.as_ref().context("--node")?;
    let source = node::NodeSource::parse(&args.node_source)
        .with_context(|| format!("--node-source {}: display or trial", args.node_source))?;
    let device = node::device_number(std::path::Path::new(path))
        .with_context(|| format!("gralloc's node {path}"))?;
    let gralloc = node::ProcessNode {
        path: path.clone(),
        source,
        device,
    };
    let offers: Vec<(PathBuf, Offer)> = icd::manifests()
        .into_iter()
        .map(|m| {
            let o = if node::vk_manifest_path_ok(&m.to_string_lossy()) {
                icd::offer_isolated(&m, &gralloc)
            } else {
                Offer::Failed(format!(
                    "path holds ':' or whitespace ({VK_DRIVER_FILES}'s and the line's separators)"
                ))
            };
            println!("vk-icd: {} {}", m.display(), o.encode());
            (m, o)
        })
        .collect();
    let (tier, manifests, devices) = icd::run_set(&offers);
    Ok(node::vk_icds_line(&VkIcds {
        tier: tier.map_or(VK_NO_TIER, |t| t.name()).to_owned(),
        devices,
        manifests: manifests
            .iter()
            .map(|m| m.to_string_lossy().into_owned())
            .collect(),
    }))
}

/// `--loader-check`: the loader's instance and device count under this process's environment; Ok(None): no loader on the host.
fn loader_check(expect: usize) -> Result<Option<String>> {
    // SAFETY: loading the host's Khronos loader, as any Vulkan program does
    let lib = match unsafe { Library::open(Some(LOADER), RTLD_NOW | RTLD_LOCAL) } {
        Ok(lib) => lib,
        Err(_) => return Ok(None),
    };
    // SAFETY: the loader's exported entry, typed per the spec
    let gipa: GetInstanceProcAddr =
        *unsafe { lib.get::<GetInstanceProcAddr>(b"vkGetInstanceProcAddr\0") }
            .context("no vkGetInstanceProcAddr")?;
    // SAFETY: a global command, typed per the spec
    let create: unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut H) -> i32 =
        unsafe { proc(gipa, std::ptr::null_mut(), c"vkCreateInstance") }?;
    // SAFETY: zeroed create info is valid (Vulkan 1.0, no layers, no extensions)
    let mut info: VkInstanceCreateInfo = unsafe { std::mem::zeroed() };
    info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    let mut instance: H = std::ptr::null_mut();
    // SAFETY: valid create info and out-pointer
    let r = unsafe { create(&info, std::ptr::null(), &mut instance) };
    if r == VK_ERROR_INCOMPATIBLE_DRIVER && expect == 0 {
        return Ok(Some(
            "0 devices (vkCreateInstance: VK_ERROR_INCOMPATIBLE_DRIVER, no driver)".to_owned(),
        ));
    }
    ensure!(r == VK_SUCCESS, "vkCreateInstance: VkResult {r}");
    let names = (|| -> Result<Vec<String>> {
        // SAFETY: the live instance created above
        let devices = unsafe { icd::physical_devices(gipa, instance) }?;
        devices
            .into_iter()
            .map(|p| {
                // SAFETY: handles this live instance enumerated
                let (key, kind, _) = unsafe { icd::properties(gipa, instance, p) }?;
                Ok(format!("{} ({kind})", key.name))
            })
            .collect()
    })();
    // SAFETY: the live instance
    let destroy: DestroyInstance = unsafe { proc(gipa, instance, c"vkDestroyInstance") }?;
    // SAFETY: no child objects
    unsafe { destroy(instance, std::ptr::null()) };
    let names = names?;
    ensure!(
        names.len() == expect,
        "the loader enumerates {} device(s) [{}], the run's set {expect}",
        names.len(),
        names.join(", ")
    );
    Ok(Some(format!(
        "{} device(s) [{}]",
        names.len(),
        names.join(", ")
    )))
}

#[allow(
    clippy::print_stdout,
    reason = "the probe's verdict lines are its output"
)]
fn main() -> ExitCode {
    let args = Args::parse();
    if args.icds {
        return match icds(&args) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                println!("{VK_ICDS_LINE} FAIL {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    if let (true, Some(expect)) = (args.loader_check, args.expect_devices) {
        println!(
            "{VK_LOADER_LINE} {VK_DRIVER_FILES}={}",
            std::env::var(VK_DRIVER_FILES).unwrap_or_else(|_| "unset".to_owned())
        );
        let (verdict, code) = match loader_check(expect) {
            Ok(Some(detail)) => (format!("PASS {detail}"), ExitCode::SUCCESS),
            Ok(None) => (
                format!("ABSENT no {LOADER}: nothing to check"),
                ExitCode::SUCCESS,
            ),
            Err(err) => (format!("FAIL {err:#}"), ExitCode::FAILURE),
        };
        println!("{VK_LOADER_LINE} {verdict}");
        return code;
    }
    match run(&args) {
        Ok(line) => {
            println!("vk-driver: PASS {line}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            println!("vk-driver: FAIL {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[allow(
    clippy::print_stdout,
    reason = "the probe's per-handle lines are its output"
)]
fn run(args: &Args) -> Result<String> {
    let expected = match args.brk.as_deref() {
        None => HWVULKAN_DISPATCH_MAGIC as usize,
        Some("magic") => !(HWVULKAN_DISPATCH_MAGIC as usize),
        Some(other) => bail!("unknown break {other} (known: magic)"),
    };
    let driver = args.driver.as_ref().context("--driver")?;
    let gralloc_node = args.node.as_ref().context("--node")?;
    let props = [
        (node::RENDER_NODE_PROPERTY, gralloc_node),
        (node::NODE_SOURCE_PROPERTY, &args.node_source),
    ]
    .into_iter()
    .map(|(k, v)| {
        ensure!(v.len() < PROP_VALUE_MAX, "{k}={v}: past PROP_VALUE_MAX");
        Ok((CString::new(k)?, CString::new(v.as_str())?))
    })
    .collect::<Result<Vec<_>>>()?;
    PROPERTIES
        .set(props)
        .map_err(|_| anyhow::anyhow!("properties set twice"))?;
    // SAFETY: loading the driver under test, as libvulkan does
    let lib =
        unsafe { Library::open(Some(driver), RTLD_NOW | RTLD_LOCAL) }.context("dlopen driver")?;
    // SAFETY: HMI is a hw_module_t-headed record (hwvulkan_module_t)
    let hmi = *unsafe { lib.get::<*mut hw_module_t>(b"HMI\0") }.context("no HMI")?;
    // SAFETY: the symbol's address is the record
    let module = unsafe { &*hmi };
    // SAFETY: id is a NUL-terminated string in the record
    let id = unsafe { CStr::from_ptr(module.id) };
    ensure!(
        id.to_bytes() == HWVULKAN_HARDWARE_MODULE_ID.as_bytes(),
        "HAL id {id:?}"
    );
    // SAFETY: methods points at the module's methods record
    let open = unsafe { (*module.methods).open }.context("no open")?;
    let dev_id = std::ffi::CString::new(HWVULKAN_DEVICE_0)?;
    let mut common: *mut hw_device_t = std::ptr::null_mut();
    // SAFETY: as libvulkan calls it
    let r = unsafe { open(hmi, dev_id.as_ptr(), &mut common) };
    ensure!(r == 0 && !common.is_null(), "open(vk0): {r}");
    // SAFETY: a vk0 device is a hwvulkan_device_t headed by hw_device_t
    let dev = unsafe { &*common.cast::<hwvulkan_device_t>() };
    let enum_ext = dev
        .EnumerateInstanceExtensionProperties
        .context("no EnumerateInstanceExtensionProperties")?;
    let create = dev.CreateInstance.context("no CreateInstance")?;
    // SAFETY: same signature, the instance handle typed opaque here
    let gipa = unsafe {
        std::mem::transmute::<
            unsafe extern "C" fn(
                *mut VkInstance_T,
                *const c_char,
            ) -> Option<unsafe extern "C" fn()>,
            GetInstanceProcAddr,
        >(dev.GetInstanceProcAddr.context("no GetInstanceProcAddr")?)
    };

    let mut n_ext = 0u32;
    // SAFETY: count query
    let r = unsafe { enum_ext(std::ptr::null(), &mut n_ext, std::ptr::null_mut()) };
    ensure!(
        r == VK_SUCCESS,
        "vkEnumerateInstanceExtensionProperties: {r}"
    );
    println!("vk-driver: {n_ext} instance extensions");

    let app = VkApplicationInfo {
        sType: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        pNext: std::ptr::null(),
        pApplicationName: c"atl-vulkan-driver-probe".as_ptr(),
        applicationVersion: 0,
        pEngineName: std::ptr::null(),
        engineVersion: 0,
        apiVersion: VK_API_VERSION_1_1,
    };
    // SAFETY: zeroed create info is valid; completed below
    let mut info: VkInstanceCreateInfo = unsafe { std::mem::zeroed() };
    info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    info.pApplicationInfo = &app;
    let mut instance: H = std::ptr::null_mut();
    // SAFETY: valid create info and out-pointer
    let r = unsafe { create(&info, std::ptr::null(), (&raw mut instance).cast()) };
    ensure!(r == VK_SUCCESS, "vkCreateInstance: {r}");
    let mut red = Vec::new();
    let mut slot = |kind: &str, h: H| {
        // SAFETY: a dispatchable handle points at an object whose first member is the dispatch slot
        let v = unsafe { *h.cast::<usize>() };
        let ok = v == expected;
        println!(
            "vk-driver: dispatch slot {kind} {v:#x} {}",
            if ok { "ok" } else { "red" }
        );
        if !ok {
            red.push(kind.to_owned());
        }
    };
    slot("VkInstance", instance);

    // SAFETY: the live instance; commands typed per the spec
    let enumerate: EnumeratePhysicalDevices =
        unsafe { proc(gipa, instance, c"vkEnumeratePhysicalDevices") }?;
    // SAFETY: as above
    let props: GetPhysicalDeviceProperties =
        unsafe { proc(gipa, instance, c"vkGetPhysicalDeviceProperties") }?;
    let mut count = 0u32;
    // SAFETY: count query
    let r = unsafe { enumerate(instance, &mut count, std::ptr::null_mut()) };
    ensure!(r == VK_SUCCESS, "vkEnumeratePhysicalDevices count: {r}");
    ensure!(count > 0, "0 physical devices");
    // the driver exposes exactly the device on gralloc's node
    ensure!(count == 1, "{count} physical devices exposed, expected 1");
    let mut phys = vec![std::ptr::null_mut(); count as usize];
    // SAFETY: room for count handles
    let r = unsafe { enumerate(instance, &mut count, phys.as_mut_ptr()) };
    ensure!(
        r == VK_SUCCESS || r == VK_INCOMPLETE,
        "vkEnumeratePhysicalDevices: {r}"
    );
    let mut name = String::new();
    for &p in &phys[..count as usize] {
        slot("VkPhysicalDevice", p);
        // SAFETY: zeroed out-record, filled by the driver
        let mut pp: VkPhysicalDeviceProperties = unsafe { std::mem::zeroed() };
        // SAFETY: an enumerated handle
        unsafe { props(p, &mut pp) };
        // SAFETY: NUL-terminated per the spec
        let n = unsafe { CStr::from_ptr(pp.deviceName.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        println!("vk-driver: physical device {n} api {:#x}", pp.apiVersion);
        if name.is_empty() {
            name = n;
        }
    }

    // SAFETY: as above
    let create_device: CreateDevice = unsafe { proc(gipa, instance, c"vkCreateDevice") }?;
    // SAFETY: as above
    let gdpa: GetDeviceProcAddr = unsafe { proc(gipa, instance, c"vkGetDeviceProcAddr") }?;
    let priority = 1.0f32;
    // SAFETY: zeroed create infos are valid; completed below
    let mut queue_info: VkDeviceQueueCreateInfo = unsafe { std::mem::zeroed() };
    queue_info.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
    queue_info.queueFamilyIndex = 0;
    queue_info.queueCount = 1;
    queue_info.pQueuePriorities = &priority;
    // SAFETY: as above
    let mut dev_info: VkDeviceCreateInfo = unsafe { std::mem::zeroed() };
    dev_info.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
    dev_info.queueCreateInfoCount = 1;
    dev_info.pQueueCreateInfos = &queue_info;
    let mut device: H = std::ptr::null_mut();
    // SAFETY: valid create info (family 0 always exists), out-pointer
    let r = unsafe { create_device(phys[0], &dev_info, std::ptr::null(), &mut device) };
    ensure!(r == VK_SUCCESS, "vkCreateDevice: {r}");
    slot("VkDevice", device);
    let dproc = |n: &CStr| -> Result<unsafe extern "C" fn()> {
        // SAFETY: the device's own proc lookup
        unsafe { gdpa(device, n.as_ptr()) }.with_context(|| format!("{n:?} not provided"))
    };
    // SAFETY: the looked-up commands have these types (Vulkan spec)
    let get_queue = unsafe {
        std::mem::transmute::<unsafe extern "C" fn(), GetDeviceQueue>(dproc(c"vkGetDeviceQueue")?)
    };
    // SAFETY: as above
    let destroy_device = unsafe {
        std::mem::transmute::<unsafe extern "C" fn(), DestroyDevice>(dproc(c"vkDestroyDevice")?)
    };
    let mut queue: H = std::ptr::null_mut();
    // SAFETY: family 0 index 0 was created
    unsafe { get_queue(device, 0, 0, &mut queue) };
    slot("VkQueue", queue);
    // SAFETY: no child objects left
    unsafe { destroy_device(device, std::ptr::null()) };
    // SAFETY: the live instance
    let destroy: DestroyInstance = unsafe { proc(gipa, instance, c"vkDestroyInstance") }?;
    // SAFETY: as above
    unsafe { destroy(instance, std::ptr::null()) };
    drop(lib);
    ensure!(
        red.is_empty(),
        "dispatch slot not {expected:#x}: {}",
        red.join(", ")
    );
    Ok(format!(
        "device {name}, {count} physical, dispatch slots = HWVULKAN_DISPATCH_MAGIC"
    ))
}
