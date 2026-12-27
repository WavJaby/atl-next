// SPDX-License-Identifier: AGPL-3.0-or-later
//! libvulkan's hand-written host side (build.rs `PROXY_SHIMS`): AOSP's libvulkan over the stub HAL, which has no physical device, so only the instance-level calls and the proc getters reach it.
//! Three rules: a guest pointer is never called by the host (pAllocator forwards NULL, a debug callback is refused); a proc getter answers a guest row address, never a host pointer; a window passes through (ANativeWindow_fromSurface hands the guest the host's own pointer).

use std::ffi::{CStr, c_char};
use std::sync::atomic::{AtomicBool, Ordering};

use super::bindings;
use super::proc;

/// The host library the calls go to (gate_goals `NDK_PROXIED`: placed in the system lib dir).
const LIB: &str = "libvulkan.so";
/// vulkan_core.h `VkResult` codes: a refused create answers EXTENSION_NOT_PRESENT, which api.cpp (`LayerChain::ValidateExtensions`) returns for an extension not enabled.
const VK_ERROR_INITIALIZATION_FAILED: i32 = -3;
const VK_ERROR_EXTENSION_NOT_PRESENT: i32 = -7;
/// vulkan_core.h `VkStructureType` of the two debug create infos a guest could chain into `VkInstanceCreateInfo.pNext`.
const DEBUG_REPORT_CALLBACK_CREATE_INFO_EXT: u32 = 1000011000;
const DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT: u32 = 1000128004;
/// `VkInstanceCreateInfo`'s `pNext`: LP64 offset 8 (sType at 0).
const PNEXT_OFFSET: usize = 8;

/// The host's entry `name` of libvulkan, None when the library is not placed.
fn host_fn(name: &str) -> Option<usize> {
    bindings::system_symbol(LIB, name)
}

/// A guest `pAllocator` is never called by the host: NULL is forwarded (the loader uses its own allocator). Counted once per process when a guest passed one.
fn forward_null(allocator: usize, api: &str) -> usize {
    static NOTED: AtomicBool = AtomicBool::new(false);
    if allocator != 0 && !NOTED.swap(true, Ordering::Relaxed) {
        atl_diag::count(atl_diag::DIVERGENCE, "vulkan.pAllocator", Some(api));
    }
    0
}

/// A debug create chained into `VkInstanceCreateInfo` is refused: its callback would run on the host (the loader calls it for its own messages). The extension is not offered (`vkEnumerateInstanceExtensionProperties` lists none; api.cpp refuses an unenabled one with EXTENSION_NOT_PRESENT).
fn refuse_debug_chain() -> i32 {
    atl_diag::count(atl_diag::REFUSED, "vkCreateInstance.debugChain", None);
    VK_ERROR_EXTENSION_NOT_PRESENT
}

/// `vkGetInstanceProcAddr` / `vkGetDeviceProcAddr` (the handle is unused): the guest address of libvulkan's row `name`, NULL (counted) for any other name.
///
/// # Safety
/// As Vulkan: `name` is a NUL-terminated string or null.
pub(super) unsafe extern "C" fn get_proc_addr(_handle: usize, name: *const c_char) -> usize {
    if name.is_null() {
        return 0;
    }
    // SAFETY: a NUL-terminated name; guest memory is host memory at guest_base 0 (proc.rs `get_proc_address` reads the same way).
    let name = unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    match proc::vk_row_address(&name) {
        Some(at) => at,
        None => {
            atl_diag::count(atl_diag::UNIMPLEMENTED, "vulkan.procAddr", Some(&name));
            0
        }
    }
}

/// `vkCreateInstance`: a debug create chained in `pNext` is refused (its callback would run on the host); otherwise the host's, with `pAllocator` NULL.
///
/// # Safety
/// As Vulkan: `info`, `out` are guest-readable / writable pointers or null.
pub(super) unsafe extern "C" fn create_instance(info: usize, allocator: usize, out: usize) -> i32 {
    type F = unsafe extern "C" fn(usize, usize, usize) -> i32;
    if info != 0 {
        // SAFETY: caller contract; the chain is the guest's structs, each `sType` then `pNext` at LP64 offsets 0 and 8.
        let mut p = unsafe { *((info + PNEXT_OFFSET) as *const usize) };
        while p != 0 {
            // SAFETY: as above.
            let (stype, next) =
                unsafe { (*(p as *const u32), *((p + PNEXT_OFFSET) as *const usize)) };
            if stype == DEBUG_REPORT_CALLBACK_CREATE_INFO_EXT
                || stype == DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT
            {
                if out != 0 {
                    // SAFETY: the guest's VkInstance out-handle; a failed create leaves it null.
                    unsafe { *(out as *mut usize) = 0 };
                }
                return refuse_debug_chain();
            }
            p = next;
        }
    }
    let Some(f) = host_fn("vkCreateInstance") else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: vulkan_core.h `vkCreateInstance`; the allocator is NULL (see `forward_null`).
    unsafe {
        std::mem::transmute::<usize, F>(f)(info, forward_null(allocator, "vkCreateInstance"), out)
    }
}

/// `vkDestroyInstance`: the host's, with `pAllocator` NULL, matching `create_instance`.
///
/// # Safety
/// As Vulkan.
pub(super) unsafe extern "C" fn destroy_instance(instance: usize, allocator: usize) {
    type F = unsafe extern "C" fn(usize, usize);
    let Some(f) = host_fn("vkDestroyInstance") else {
        return;
    };
    // SAFETY: vulkan_core.h `vkDestroyInstance`; the allocator is NULL (see `forward_null`).
    unsafe {
        std::mem::transmute::<usize, F>(f)(instance, forward_null(allocator, "vkDestroyInstance"))
    };
}

/// `vkCreateAndroidSurfaceKHR`: the window passes through (the guest's `ANativeWindow*` is the host's pointer, engine/window.rs), with `pAllocator` NULL.
///
/// # Safety
/// As Vulkan.
pub(super) unsafe extern "C" fn create_android_surface(
    instance: usize,
    info: usize,
    allocator: usize,
    out: usize,
) -> i32 {
    type F = unsafe extern "C" fn(usize, usize, usize, usize) -> i32;
    let Some(f) = host_fn("vkCreateAndroidSurfaceKHR") else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: vulkan_core.h / vulkan_android.h `vkCreateAndroidSurfaceKHR`; the allocator is NULL (see `forward_null`).
    unsafe {
        std::mem::transmute::<usize, F>(f)(
            instance,
            info,
            forward_null(allocator, "vkCreateAndroidSurfaceKHR"),
            out,
        )
    }
}

/// `vkDestroySurfaceKHR`: the host's, with `pAllocator` NULL.
///
/// # Safety
/// As Vulkan.
pub(super) unsafe extern "C" fn destroy_surface(instance: usize, surface: usize, allocator: usize) {
    type F = unsafe extern "C" fn(usize, usize, usize);
    let Some(f) = host_fn("vkDestroySurfaceKHR") else {
        return;
    };
    // SAFETY: vulkan_core.h `vkDestroySurfaceKHR`; the allocator is NULL (see `forward_null`).
    unsafe {
        std::mem::transmute::<usize, F>(f)(
            instance,
            surface,
            forward_null(allocator, "vkDestroySurfaceKHR"),
        );
    }
}
