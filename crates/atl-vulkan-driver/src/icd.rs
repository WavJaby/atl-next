// SPDX-License-Identifier: AGPL-3.0-or-later
//! The host Vulkan ICD this process drives: found the way the Khronos loader finds ICDs on Linux (JSON manifests in `vulkan/icd.d` under the XDG config and data dirs and `/etc`, Khronos loader `LoaderDriverInterface.md` "Driver Discovery on Linux"), loaded `RTLD_NOW | RTLD_LOCAL` so its symbols never reach the app's scope.
//! Chosen: the first manifest, in search order then file name, whose ICD creates an instance and enumerates at least one physical device. The XDG variables and `VK_DRIVER_FILES` are the discovery spec's own inputs (the desktop sets the first for every Vulkan program; atld sets the second to the run's GPU's drivers, the set [`run_set`] picks), not switches of ours.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
use serde::Deserialize;

use atl_gralloc::node::{ProcessNode, VK_DRIVER_FILES};

use crate::abi::hal::{
    VK_API_VERSION_1_1, VK_INCOMPLETE, VK_PHYSICAL_DEVICE_TYPE_CPU,
    VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU, VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU,
    VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU, VK_STRUCTURE_TYPE_APPLICATION_INFO,
    VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT,
    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, VK_SUCCESS, VkApplicationInfo,
    VkExtensionProperties, VkInstanceCreateInfo, VkPhysicalDeviceDrmPropertiesEXT,
    VkPhysicalDeviceProperties, VkPhysicalDeviceProperties2,
};
use crate::device::{self, Candidate, Key, Tier};

/// `VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME` (vulkan_core.h).
const DRM_EXT: &CStr = c"VK_EXT_physical_device_drm";

/// `vk_icdGetInstanceProcAddr` / `vkGetInstanceProcAddr`.
pub type GetInstanceProcAddr =
    unsafe extern "C" fn(*mut c_void, *const c_char) -> Option<unsafe extern "C" fn()>;
type Negotiate = unsafe extern "C" fn(*mut u32) -> i32;
type CreateInstance =
    unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32;
type DestroyInstance = unsafe extern "C" fn(*mut c_void, *const c_void);
type EnumeratePhysicalDevices =
    unsafe extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32;
type GetPhysicalDeviceProperties =
    unsafe extern "C" fn(*mut c_void, *mut VkPhysicalDeviceProperties);
type GetPhysicalDeviceProperties2 =
    unsafe extern "C" fn(*mut c_void, *mut VkPhysicalDeviceProperties2);
type EnumerateDeviceExtensionProperties =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut u32, *mut VkExtensionProperties) -> i32;

/// The loader-driver interface version we ask for: 5 = the newest whose loader duties this module meets (v5: the driver may report any `apiVersion`; v6 is Windows adapter enumeration, v7 exports through `vk_icdGetInstanceProcAddr` only, which v5 already uses). The ICD answers with the version it speaks.
const LOADER_INTERFACE: u32 = 5;
/// The Vulkan version the probe instance asks for: vulkan plan S2 "required on every host: Vulkan 1.1".
const PROBE_API: u32 = VK_API_VERSION_1_1;

/// The ICD this process uses: its library stays loaded for the process's life.
pub struct Icd {
    pub manifest: PathBuf,
    pub interface: u32,
    pub gipa: GetInstanceProcAddr,
    /// The device exposed and its tier; Err: none is, the refusal naming gralloc's node and the devices.
    pub chosen: std::result::Result<(Candidate, Tier), String>,
    /// Every physical device the probe instance enumerated.
    pub devices: Vec<Candidate>,
    _lib: Library,
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(rename = "ICD")]
    icd: ManifestIcd,
}

#[derive(Deserialize)]
struct ManifestIcd {
    library_path: String,
    /// "32" or "64" where the manifest says; a mismatch is skipped as the Khronos loader does.
    library_arch: Option<String>,
}

/// A discovery variable of this process; empty counts as unset.
fn host_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Where manifests are found, each a manifest file or a dir of them: `VK_DRIVER_FILES`'s entries when set (Khronos `LoaderDriverInterface.md` "Driver Discovery on Linux": only the drivers listed are used, files and/or folders, `:`-separated), else the Linux search dirs in the loader's order.
fn manifest_sources(var: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    if let Some(list) = var(VK_DRIVER_FILES) {
        return list
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let list = |name: &str, default: &str| -> Vec<PathBuf> {
        var(name)
            .unwrap_or_else(|| default.to_owned())
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect()
    };
    let home = var("HOME").map(PathBuf::from);
    let mut roots = Vec::new();
    roots.extend(
        var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config"))),
    );
    roots.extend(list("XDG_CONFIG_DIRS", "/etc/xdg"));
    roots.push(PathBuf::from("/etc"));
    roots.extend(
        var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".local/share"))),
    );
    roots.extend(list("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
    roots.into_iter().map(|r| r.join("vulkan/icd.d")).collect()
}

/// Every manifest of this process's discovery, in search order; per dir by file name.
pub fn manifests() -> Vec<PathBuf> {
    manifests_in(&host_var)
}

/// [`manifests`] with discovery variables from `var`: a source that is a dir gives its `*.json` by name, a file is itself, a missing path nothing.
fn manifests_in(var: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for source in manifest_sources(var) {
        if source.is_file() {
            out.push(source);
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&source) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        out.extend(files);
    }
    out
}

/// The first ICD with a device on gralloc's `node` (device::pick); none has one -> the first ICD that loads, exposing no device, its refusal naming every ICD's devices. The error names every manifest that failed to load and why.
pub fn choose(node: &ProcessNode) -> Result<Icd> {
    let all = manifests();
    ensure!(
        !all.is_empty(),
        "no ICD manifest in {:?}",
        manifest_sources(&host_var)
    );
    let mut skipped = Vec::new();
    let mut refused: Option<Icd> = None;
    let mut refusals = Vec::new();
    for manifest in all {
        match load(&manifest, node) {
            Ok(icd) if icd.chosen.is_ok() => return Ok(icd),
            Ok(icd) => {
                if let Err(why) = &icd.chosen {
                    refusals.push(format!("{}: {why}", manifest.display()));
                }
                refused.get_or_insert(icd);
            }
            Err(err) => skipped.push(format!("{}: {err:#}", manifest.display())),
        }
    }
    match refused {
        Some(mut icd) => {
            icd.chosen = Err(refusals.join(" | "));
            Ok(icd)
        }
        None => bail!("no host ICD loads: {}", skipped.join("; ")),
    }
}

fn load(manifest: &Path, node: &ProcessNode) -> Result<Icd> {
    let text = std::fs::read_to_string(manifest)?;
    let m: Manifest = serde_json::from_str(&text).context("manifest")?;
    let width = (usize::BITS).to_string();
    if let Some(arch) = &m.icd.library_arch {
        ensure!(
            *arch == width,
            "library_arch {arch}, this process is {width}-bit"
        );
    }
    // a path with a '/' is relative to the manifest; a bare name goes through the dynamic loader's search
    let path = if m.icd.library_path.contains('/') {
        manifest
            .parent()
            .context("manifest dir")?
            .join(&m.icd.library_path)
    } else {
        PathBuf::from(&m.icd.library_path)
    };
    // SAFETY: loading a host Vulkan ICD runs its initialisers; the manifest named it as one, which is all the Khronos loader checks either
    let lib = unsafe { Library::open(Some(&path), RTLD_NOW | RTLD_LOCAL) }
        .with_context(|| format!("dlopen {}", path.display()))?;
    let mut interface = LOADER_INTERFACE;
    // SAFETY: the symbol's type is the loader-driver interface's
    let negotiate = unsafe { lib.get::<Negotiate>(b"vk_icdNegotiateLoaderICDInterfaceVersion\0") };
    if let Ok(negotiate) = negotiate {
        // SAFETY: a valid out-pointer, per the interface
        let r = unsafe { negotiate(&mut interface) };
        ensure!(r == VK_SUCCESS, "interface negotiation: VkResult {r}");
    } else {
        interface = 1;
    }
    // SAFETY: the symbol's type is the loader-driver interface's
    let gipa: GetInstanceProcAddr =
        *unsafe { lib.get::<GetInstanceProcAddr>(b"vk_icdGetInstanceProcAddr\0") }
            .context("no vk_icdGetInstanceProcAddr")?;
    let devices = probe(gipa)?;
    let chosen = device::pick(node, &devices).map(|(i, tier)| (devices[i].clone(), tier));
    Ok(Icd {
        manifest: manifest.to_owned(),
        interface,
        gipa,
        chosen,
        devices,
        _lib: lib,
    })
}

/// What one ICD offers gralloc's node, as atl-vulkan-driver-probe `--icds` finds it per manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    /// [`device::pick`] takes one of its devices at `tier`; `devices`: how many of its devices that tier accepts (what a loader given only this ICD enumerates in the app's grant).
    Device { tier: Tier, devices: usize },
    /// It loads; no device for the node (pick's refusal).
    NoDevice(String),
    /// Excluded: manifest unreadable, library not loading, no instance, or the process faulted.
    Failed(String),
}

impl Offer {
    /// One line, the probe child's answer to its parent ([`Offer::decode`]).
    pub fn encode(&self) -> String {
        let flat = |s: &str| s.replace('\n', " ");
        match self {
            Offer::Device { tier, devices } => format!("device {} {devices}", tier.name()),
            Offer::NoDevice(why) => format!("no-device {}", flat(why)),
            Offer::Failed(why) => format!("failed {}", flat(why)),
        }
    }

    pub fn decode(s: &str) -> Option<Offer> {
        let (kind, rest) = s.trim_end().split_once(' ')?;
        match kind {
            "device" => {
                let (tier, n) = rest.split_once(' ')?;
                let tier = [Tier::Drm, Tier::CpuDevice]
                    .into_iter()
                    .find(|t| t.name() == tier)?;
                Some(Offer::Device {
                    tier,
                    devices: n.parse().ok()?,
                })
            }
            "no-device" => Some(Offer::NoDevice(rest.to_owned())),
            "failed" => Some(Offer::Failed(rest.to_owned())),
            _ => None,
        }
    }
}

/// `manifest`'s offer, loaded in this process (the probe's child does it; a fault kills only the child).
pub fn offer(manifest: &Path, node: &ProcessNode) -> Offer {
    match load(manifest, node) {
        Ok(icd) => match icd.chosen {
            Ok((_, tier)) => Offer::Device {
                tier,
                devices: icd.devices.iter().filter(|d| tier.accepts(node, d)).count(),
            },
            Err(why) => Offer::NoDevice(why),
        },
        Err(err) => Offer::Failed(format!("{err:#}")),
    }
}

/// The run's ICD set from every manifest's offer: [`device::pick`]'s tiers applied over manifests -- the ones with a device on the node (`drm`); none, the ones with a CPU device (`cpu-device`, only offered on a trial node); none, the empty set.
/// Returns (tier, manifests in discovery order, devices a loader given exactly them enumerates).
pub fn run_set(offers: &[(PathBuf, Offer)]) -> (Option<Tier>, Vec<PathBuf>, usize) {
    let at = |want: Tier| {
        offers
            .iter()
            .filter_map(|(m, o)| match o {
                Offer::Device { tier, devices } if *tier == want => Some((m.clone(), *devices)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    for tier in [Tier::Drm, Tier::CpuDevice] {
        let set = at(tier);
        if !set.is_empty() {
            let devices = set.iter().map(|(_, n)| n).sum();
            return (
                Some(tier),
                set.into_iter().map(|(m, _)| m).collect(),
                devices,
            );
        }
    }
    (None, vec![], 0)
}

/// `f` run in a forked child, its line back over a pipe: a child killed by a signal (an ICD that aborts without its GPU) is an Err naming the signal, not this process's death.
/// The caller is single-threaded (the probe), so the child may allocate.
pub fn in_child(f: impl FnOnce() -> String) -> std::result::Result<String, String> {
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    let mut fds = [0i32; 2];
    // SAFETY: a valid two-int array
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe2: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: the pipe's fresh fds, each owned once from here
    let (mut rx, mut tx) = unsafe {
        (
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    };
    // SAFETY: fork; the child only runs `f`, writes and _exits
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", std::io::Error::last_os_error()));
    }
    if pid == 0 {
        drop(rx);
        let line = f();
        let ok = tx.write_all(line.as_bytes()).is_ok();
        // SAFETY: leave without the parent's exit handlers
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    drop(tx);
    let mut out = String::new();
    let read = rx.read_to_string(&mut out);
    let mut status = 0;
    // SAFETY: our own child
    let r = unsafe { libc::waitpid(pid, &mut status, 0) };
    if r != pid {
        return Err(format!("waitpid: {}", std::io::Error::last_os_error()));
    }
    if libc::WIFSIGNALED(status) {
        let sig = libc::WTERMSIG(status);
        // SAFETY: strsignal returns a static or thread-local NUL-terminated string
        let name = unsafe { CStr::from_ptr(libc::strsignal(sig)) }.to_string_lossy();
        return Err(format!("killed by signal {sig} ({name})"));
    }
    match (read, libc::WEXITSTATUS(status)) {
        (Ok(_), 0) => Ok(out),
        (r, code) => Err(format!("child exited {code} ({r:?}) with {out:?}")),
    }
}

/// [`offer`] in a forked child: a faulting ICD is [`Offer::Failed`] naming the signal.
pub fn offer_isolated(manifest: &Path, node: &ProcessNode) -> Offer {
    match in_child(|| offer(manifest, node).encode()) {
        Ok(line) => Offer::decode(&line)
            .unwrap_or_else(|| Offer::Failed(format!("unreadable answer {line:?}"))),
        Err(why) => Offer::Failed(why),
    }
}

/// A command of `instance` (null: a global one), by its Vulkan name.
///
/// # Safety
/// `instance` is null or a live instance of the ICD `gipa` belongs to; `F` is the command's function-pointer type.
pub unsafe fn proc<F: Copy>(
    gipa: GetInstanceProcAddr,
    instance: *mut c_void,
    name: &CStr,
) -> Result<F> {
    ensure!(
        size_of::<F>() == size_of::<unsafe extern "C" fn()>(),
        "not a function pointer type"
    );
    // SAFETY: gipa is the ICD's, called as the interface defines
    let f = unsafe { gipa(instance, name.as_ptr()) }
        .with_context(|| format!("{name:?} not provided"))?;
    // SAFETY: F is the command's function-pointer type (same size, checked); the ICD returned that command
    Ok(unsafe { std::mem::transmute_copy::<unsafe extern "C" fn(), F>(&f) })
}

/// A probe instance on the ICD: every physical device as [`device::pick`] sees it, or why there is none.
fn probe(gipa: GetInstanceProcAddr) -> Result<Vec<Candidate>> {
    // SAFETY: a global command, typed per the spec
    let create: CreateInstance = unsafe { proc(gipa, std::ptr::null_mut(), c"vkCreateInstance") }?;
    let name = CString::new("atl-vulkan-driver probe")?;
    let app = VkApplicationInfo {
        sType: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        pNext: std::ptr::null(),
        pApplicationName: name.as_ptr(),
        applicationVersion: 0,
        pEngineName: std::ptr::null(),
        engineVersion: 0,
        apiVersion: PROBE_API,
    };
    // SAFETY: an all-zero create info is valid (no layers, no extensions); the fields set below complete it
    let mut info: VkInstanceCreateInfo = unsafe { std::mem::zeroed() };
    info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    info.pApplicationInfo = &app;
    let mut instance = std::ptr::null_mut();
    // SAFETY: valid create info and out-pointer
    let r = unsafe { create(&info, std::ptr::null(), &mut instance) };
    ensure!(r == VK_SUCCESS, "vkCreateInstance: VkResult {r}");
    let result = (|| {
        // SAFETY: the live instance created above
        let devices = unsafe { physical_devices(gipa, instance) }?;
        ensure!(!devices.is_empty(), "0 physical devices");
        devices
            .into_iter()
            // SAFETY: handles this live 1.1 instance enumerated
            .map(|p| unsafe { candidate(gipa, instance, p) })
            .collect()
    })();
    // SAFETY: the live instance created above
    let destroy: DestroyInstance = unsafe { proc(gipa, instance, c"vkDestroyInstance") }?;
    // SAFETY: the instance created above, no child objects left
    unsafe { destroy(instance, std::ptr::null()) };
    result
}

/// Every physical device of `instance`, as the ICD enumerates them.
///
/// # Safety
/// `instance` is a live instance of the ICD `gipa` belongs to.
pub unsafe fn physical_devices(
    gipa: GetInstanceProcAddr,
    instance: *mut c_void,
) -> Result<Vec<*mut c_void>> {
    // SAFETY: the caller's instance; command typed per the spec
    let enumerate: EnumeratePhysicalDevices =
        unsafe { proc(gipa, instance, c"vkEnumeratePhysicalDevices") }?;
    loop {
        let mut count = 0u32;
        // SAFETY: count query
        let r = unsafe { enumerate(instance, &mut count, std::ptr::null_mut()) };
        ensure!(r == VK_SUCCESS, "vkEnumeratePhysicalDevices: VkResult {r}");
        let mut out = vec![std::ptr::null_mut(); count as usize];
        // SAFETY: room for count handles
        let r = unsafe { enumerate(instance, &mut count, out.as_mut_ptr()) };
        // VK_INCOMPLETE: a device appeared between the calls; ask again
        if r == VK_INCOMPLETE {
            continue;
        }
        ensure!(r == VK_SUCCESS, "vkEnumeratePhysicalDevices: VkResult {r}");
        out.truncate(count as usize);
        return Ok(out);
    }
}

/// `p`'s 1.0 properties: what [`Key`] and the log name it by.
///
/// # Safety
/// `p` is a physical device of a live instance of the ICD `gipa` belongs to.
pub unsafe fn properties(
    gipa: GetInstanceProcAddr,
    instance: *mut c_void,
    p: *mut c_void,
) -> Result<(Key, &'static str, bool)> {
    // SAFETY: the caller's instance; command typed per the spec
    let props: GetPhysicalDeviceProperties =
        unsafe { proc(gipa, instance, c"vkGetPhysicalDeviceProperties") }?;
    // SAFETY: zeroed is a valid out-record; the ICD fills it
    let mut pp: VkPhysicalDeviceProperties = unsafe { std::mem::zeroed() };
    // SAFETY: the caller's handle
    unsafe { props(p, &mut pp) };
    // SAFETY: deviceName is NUL-terminated within its array (Vulkan spec)
    let name = unsafe { CStr::from_ptr(pp.deviceName.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    let key = Key {
        vendor: pp.vendorID,
        device: pp.deviceID,
        name,
    };
    Ok((
        key,
        device_type(pp.deviceType),
        pp.deviceType == VK_PHYSICAL_DEVICE_TYPE_CPU,
    ))
}

/// `p` as [`device::pick`] sees it: its properties and, with `VK_EXT_physical_device_drm`, its render node.
///
/// # Safety
/// `p` is a physical device of a live Vulkan 1.1 instance of the ICD `gipa` belongs to.
unsafe fn candidate(
    gipa: GetInstanceProcAddr,
    instance: *mut c_void,
    p: *mut c_void,
) -> Result<Candidate> {
    // SAFETY: the caller's
    let (key, kind, cpu) = unsafe { properties(gipa, instance, p) }?;
    // SAFETY: the caller's
    let render = if unsafe { has_device_extension(gipa, instance, p, DRM_EXT) }? {
        // SAFETY: a 1.1 instance has the core command; typed per the spec
        let props2: GetPhysicalDeviceProperties2 =
            unsafe { proc(gipa, instance, c"vkGetPhysicalDeviceProperties2") }?;
        // SAFETY: zeroed out-records, chained below; the ICD fills them
        let mut drm: VkPhysicalDeviceDrmPropertiesEXT = unsafe { std::mem::zeroed() };
        drm.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT;
        // SAFETY: as above
        let mut p2: VkPhysicalDeviceProperties2 = unsafe { std::mem::zeroed() };
        p2.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        p2.pNext = (&raw mut drm).cast();
        // SAFETY: the device supports the chained struct's extension (checked above)
        unsafe { props2(p, &mut p2) };
        (drm.hasRender != 0).then(|| device::dev_number(drm.renderMajor, drm.renderMinor))
    } else {
        None
    };
    Ok(Candidate {
        name: key.name.clone(),
        kind,
        cpu,
        render,
        key,
    })
}

/// Whether `p` lists device extension `name`.
///
/// # Safety
/// `p` is a physical device of a live instance of the ICD `gipa` belongs to.
unsafe fn has_device_extension(
    gipa: GetInstanceProcAddr,
    instance: *mut c_void,
    p: *mut c_void,
    name: &CStr,
) -> Result<bool> {
    // SAFETY: the caller's instance; command typed per the spec
    let enumerate: EnumerateDeviceExtensionProperties =
        unsafe { proc(gipa, instance, c"vkEnumerateDeviceExtensionProperties") }?;
    let mut count = 0u32;
    // SAFETY: count query, no layer
    let r = unsafe { enumerate(p, std::ptr::null(), &mut count, std::ptr::null_mut()) };
    ensure!(
        r == VK_SUCCESS,
        "vkEnumerateDeviceExtensionProperties: VkResult {r}"
    );
    // SAFETY: zeroed records are valid out-records
    let mut exts: Vec<VkExtensionProperties> =
        (0..count).map(|_| unsafe { std::mem::zeroed() }).collect();
    // SAFETY: room for count records
    let r = unsafe { enumerate(p, std::ptr::null(), &mut count, exts.as_mut_ptr()) };
    ensure!(
        r == VK_SUCCESS || r == VK_INCOMPLETE,
        "vkEnumerateDeviceExtensionProperties: VkResult {r}"
    );
    Ok(exts[..count as usize].iter().any(|e| {
        // SAFETY: extensionName is NUL-terminated within its array (Vulkan spec)
        let ext = unsafe { CStr::from_ptr(e.extensionName.as_ptr()) };
        ext == name
    }))
}

/// `VkPhysicalDeviceType`'s name (Vulkan spec values).
fn device_type(t: u32) -> &'static str {
    match t {
        VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU => "integrated",
        VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU => "discrete",
        VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU => "virtual",
        VK_PHYSICAL_DEVICE_TYPE_CPU => "cpu",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A fresh dir under the temp dir, with `files` (relative names) written empty.
    fn tree(tag: &str, files: &[&str]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atl-icd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("temp dir");
        for f in files {
            let p = d.join(f);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("dirs");
            std::fs::write(p, "{}").expect("write");
        }
        d
    }

    fn vars(pairs: &[(&str, String)]) -> impl Fn(&str) -> Option<String> {
        let m: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        move |k: &str| m.get(k).cloned().filter(|v| !v.is_empty())
    }

    fn s(p: &Path) -> String {
        p.display().to_string()
    }

    /// The loader spec's file list: exactly the files named, in the order named; a missing entry contributes nothing.
    #[test]
    fn driver_files_list_of_files() {
        let d = tree("files", &["b.json", "a.json", "c.json"]);
        let list = format!(
            "{}:{}:{}",
            s(&d.join("c.json")),
            s(&d.join("missing.json")),
            s(&d.join("a.json"))
        );
        let got = manifests_in(&vars(&[(VK_DRIVER_FILES, list)]));
        assert_eq!(got, [d.join("c.json"), d.join("a.json")]);
    }

    /// A folder entry gives its manifests by file name, `.json` only; a file and a folder mix.
    #[test]
    fn driver_files_folder() {
        let d = tree(
            "folder",
            &["icd/z.json", "icd/a.json", "icd/readme.txt", "x.json"],
        );
        let list = format!("{}:{}", s(&d.join("x.json")), s(&d.join("icd")));
        let got = manifests_in(&vars(&[(VK_DRIVER_FILES, list)]));
        assert_eq!(
            got,
            [d.join("x.json"), d.join("icd/a.json"), d.join("icd/z.json")]
        );
    }

    /// atld's empty set: an empty folder -> no manifest, and the search dirs are not consulted (an XDG dir with a manifest stays unseen).
    #[test]
    fn driver_files_empty_folder_replaces_the_search() {
        let d = tree("empty", &["xdg/vulkan/icd.d/lvp.json"]);
        std::fs::create_dir_all(d.join("none")).expect("dir");
        let got = manifests_in(&vars(&[
            (VK_DRIVER_FILES, s(&d.join("none"))),
            ("XDG_DATA_DIRS", s(&d.join("xdg"))),
        ]));
        assert_eq!(got, Vec::<PathBuf>::new());
    }

    /// Unset (and set empty): the Linux search as before -- config home, config dirs, /etc, data home, data dirs; per dir by name.
    #[test]
    fn driver_files_unset_keeps_the_search() {
        let d = tree(
            "search",
            &[
                "ch/vulkan/icd.d/1.json",
                "cd/vulkan/icd.d/2.json",
                "dh/vulkan/icd.d/3.json",
                "dd/vulkan/icd.d/5.json",
                "dd/vulkan/icd.d/4.json",
            ],
        );
        for unset in [None, Some(String::new())] {
            let mut pairs = vec![
                ("XDG_CONFIG_HOME", s(&d.join("ch"))),
                ("XDG_CONFIG_DIRS", s(&d.join("cd"))),
                ("XDG_DATA_HOME", s(&d.join("dh"))),
                ("XDG_DATA_DIRS", s(&d.join("dd"))),
            ];
            pairs.extend(unset.map(|v| (VK_DRIVER_FILES, v)));
            let got = manifests_in(&vars(&pairs));
            // /etc/vulkan/icd.d is a fixed search dir: whatever this host has there sits between config dirs and data home
            let ours: Vec<PathBuf> = got.into_iter().filter(|p| p.starts_with(&d)).collect();
            let rel = |r: &str| d.join(r);
            assert_eq!(
                ours,
                [
                    rel("ch/vulkan/icd.d/1.json"),
                    rel("cd/vulkan/icd.d/2.json"),
                    rel("dh/vulkan/icd.d/3.json"),
                    rel("dd/vulkan/icd.d/4.json"),
                    rel("dd/vulkan/icd.d/5.json"),
                ]
            );
        }
    }

    fn dev(tier: Tier, devices: usize) -> Offer {
        Offer::Device { tier, devices }
    }

    /// The tier rule over manifests: drm wins over cpu-device; only manifests of the winning tier; device counts summed; nothing -> empty set.
    #[test]
    fn run_set_tiers() {
        let p = PathBuf::from;
        let laptop = [
            (
                p("intel_hasvk.json"),
                Offer::Failed("0 physical devices".into()),
            ),
            (p("intel.json"), dev(Tier::Drm, 1)),
            (
                p("lvp.json"),
                Offer::NoDevice("no device on gralloc's node".into()),
            ),
            (p("nvidia.json"), Offer::NoDevice("x".into())),
        ];
        assert_eq!(
            run_set(&laptop),
            (Some(Tier::Drm), vec![p("intel.json")], 1)
        );
        // WSL: vgem by trial, only lavapipe offers (a CPU device)
        let wsl = [
            (p("intel.json"), Offer::Failed("0 physical devices".into())),
            (p("lvp.json"), dev(Tier::CpuDevice, 1)),
        ];
        assert_eq!(
            run_set(&wsl),
            (Some(Tier::CpuDevice), vec![p("lvp.json")], 1)
        );
        // a node-matching ICD beats a CPU device on a trial node too
        let both = [
            (p("lvp.json"), dev(Tier::CpuDevice, 1)),
            (p("a.json"), dev(Tier::Drm, 1)),
            (p("b.json"), dev(Tier::Drm, 2)),
        ];
        assert_eq!(
            run_set(&both),
            (Some(Tier::Drm), vec![p("a.json"), p("b.json")], 3)
        );
        // sifive GTX: IMG aborts (excluded), radeon has no device
        let sifive = [
            (
                p("icdconf.json"),
                Offer::Failed("killed by signal 6 (Aborted)".into()),
            ),
            (
                p("radeon_icd.riscv64.json"),
                Offer::Failed("0 physical devices".into()),
            ),
        ];
        assert_eq!(run_set(&sifive), (None, vec![], 0));
    }

    #[test]
    fn offer_round_trips() {
        for o in [
            dev(Tier::Drm, 1),
            dev(Tier::CpuDevice, 2),
            Offer::NoDevice("no device on gralloc's node x; devices: [a b]".into()),
            Offer::Failed("dlopen /x: not found".into()),
        ] {
            assert_eq!(Offer::decode(&o.encode()), Some(o));
        }
        assert_eq!(
            Offer::decode(&Offer::Failed("a\nb".into()).encode()),
            Some(Offer::Failed("a b".into()))
        );
        assert_eq!(Offer::decode("device gpu 1"), None);
        assert_eq!(Offer::decode("device drm x"), None);
        assert_eq!(Offer::decode(""), None);
    }

    /// The fork boundary: what an ICD that calls abort() does to the process loading it stays in the child and comes back named.
    #[test]
    fn child_abort_is_excluded_and_named() {
        let r = in_child(|| std::process::abort());
        let why = r.expect_err("an aborting child is an error");
        // SIGABRT = 6 (asm-generic/signal.h)
        assert!(why.starts_with("killed by signal 6"), "{why}");
        assert_eq!(
            in_child(|| "device drm 1".to_owned()),
            Ok("device drm 1".to_owned())
        );
    }

    /// A manifest whose library is not there is excluded, naming the path; the parent goes on.
    #[test]
    fn unloadable_manifest_is_failed() {
        let d = tree("unloadable", &[]);
        let m = d.join("ghost.json");
        std::fs::write(
            &m,
            r#"{"file_format_version":"1.0.0","ICD":{"library_path":"./libghost_icd.so","api_version":"1.3.0"}}"#,
        )
        .expect("write");
        let node = ProcessNode {
            path: "/dev/null".into(),
            source: atl_gralloc::node::NodeSource::Display,
            // mem 1:3 (devices.txt), no GPU
            device: atl_gralloc::handle::DeviceNumber((1 << 8) | 3),
        };
        match offer_isolated(&m, &node) {
            Offer::Failed(why) => assert!(why.contains("libghost_icd.so"), "{why}"),
            other => panic!("{other:?}"),
        }
    }
}
