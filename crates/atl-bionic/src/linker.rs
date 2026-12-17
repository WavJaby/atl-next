// SPDX-License-Identifier: AGPL-3.0-or-later
//! Loading a library in a linker namespace: the one place every namespaced load goes through --
//! `android_dlopen_ext`, and through it libvndksupport's SP-HAL loads (its `android_load_sphal_library`
//! calls `android_dlopen_ext` as AOSP's does) -- and the namespace graph libdl_android's API builds
//! (`android_create_namespace`, `android_link_namespaces`; libgraphicsenv). Our libnativeloader's
//! namespaces plug in here.
//!
//! This host has exactly one namespace: the process's glibc link map. Every exported namespace name
//! resolves to it, and a load in it is `dlopen(name, flags)`, so a namespace argument is accepted and
//! ignored. bionic returns null for a name it does not export; here every name is exported, as a load
//! in any of them lands in the same map. Creating a namespace returns it; linking two is a no-op that
//! keeps bionic's argument refusals, as every library is already visible to every load.

use core::ffi::{CStr, c_char, c_int, c_void};
use std::ffi::CString;

/// A linker namespace; only `DEFAULT` exists.
pub struct Namespace {
    /// bionic's name for the default namespace.
    name: &'static str,
}

/// The one namespace: every load's, whether the caller names a namespace or not (not zero-sized: its
/// address is the handle C code holds).
pub static DEFAULT: Namespace = Namespace { name: "(default)" };

/// bionic `create_namespace`: a new namespace with the given name, paths, type and parent; here the one
/// namespace (its paths are glibc's search). bionic's only failure -- an `ALSO_USED_AS_ANONYMOUS`
/// namespace once the anonymous one is set -- has no meaning with one namespace.
pub fn create() -> &'static Namespace {
    &DEFAULT
}

/// Why `android_link_namespaces` fails; `Display` is bionic's `DL_ERR` text (`linker.cpp`
/// `link_namespaces`), the `dlerror` detail after `android_link_namespaces failed: `.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkRefusal {
    /// `namespace_from` null.
    NullFrom,
    /// The soname list null or empty; names `from`, `to`.
    NoSonames(&'static str, &'static str),
}

impl std::fmt::Display for LinkRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            LinkRefusal::NullFrom => write!(f, "error linking namespaces: namespace_from is null."),
            LinkRefusal::NoSonames(from, to) => write!(
                f,
                "error linking namespaces \"{from}\"->\"{to}\": the list of shared libraries is empty."
            ),
        }
    }
}

/// bionic `link_namespaces`: makes `sonames` (`:`-separated) of `to` (none: the default namespace)
/// visible from `from`. With one namespace they already are; bionic's refusals stay, in its order.
pub fn link(
    from: Option<&Namespace>,
    to: Option<&Namespace>,
    sonames: Option<&[u8]>,
) -> Result<(), LinkRefusal> {
    let to = to.unwrap_or(&DEFAULT);
    let from = from.ok_or(LinkRefusal::NullFrom)?;
    match sonames {
        Some(s) if !s.is_empty() => Ok(()),
        _ => Err(LinkRefusal::NoSonames(from.name, to.name)),
    }
}

unsafe extern "C" {
    // glibc's libc (>= 2.34 holds libdl)
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
}

/// bionic `android_get_exported_namespace`: the namespace exported as `name`.
pub fn exported(_name: &[u8]) -> &'static Namespace {
    &DEFAULT
}

/// bionic's public sonames -> the host object carrying that surface, by runtime soname, resolved by the target's own ld.so (no file staged).
/// libc/libdl: this library, as bionic's handle (dlsym scope = bionic-only names + its DT_NEEDED glibc). libm, libstdc++: the target's.
/// glibc's `libc.so`/`libm.so` are dev-package linker scripts and `libdl.so`/`libstdc++.so` exist only with dev packages: a load by the bionic name would fail or map a second copy.
/// libstdc++.so.6: soversion 6 since GCC 3.4; no header names it.
const PUBLIC_SONAMES: [(&CStr, &CStr); 4] = [
    (c"libc.so", host::BIONIC),
    (c"libdl.so", host::BIONIC),
    (c"libm.so", host::LIBM),
    (c"libstdc++.so", c"libstdc++.so.6"),
];

/// build.rs `public_sonames`.
mod host {
    use core::ffi::CStr;
    include!(concat!(env!("OUT_DIR"), "/public_sonames.rs"));
}

/// The host soname a load of `name` opens: [`PUBLIC_SONAMES`]' for a bare public name (no `/`), else `name`.
pub fn host_name(name: &CStr) -> &CStr {
    PUBLIC_SONAMES
        .iter()
        .find(|(public, _)| *public == name)
        .map_or(name, |(_, host)| host)
}

/// Loads `name` in `ns` with `dlopen` flags `flags`: `dlopen`'s result for [`host_name`], its error in `dlerror`.
///
/// # Safety
/// `dlopen`'s contract: `name` null (the main program) or a NUL-terminated path.
pub unsafe fn open(name: *const c_char, flags: c_int, _ns: &Namespace) -> *mut c_void {
    if name.is_null() {
        // SAFETY: the caller's contract
        return unsafe { dlopen(name, flags) };
    }
    // SAFETY: the caller's contract: NUL-terminated
    let host = host_name(unsafe { CStr::from_ptr(name) });
    // SAFETY: a NUL-terminated name
    unsafe { dlopen(host.as_ptr(), flags) }
}

/// bionic `do_android_get_LD_LIBRARY_PATH` (`linker.cpp`): the default namespace's configured search paths (ld.config's, or `LD_LIBRARY_PATH` as the linker parsed it at startup), `:`-joined.
/// The one namespace here has none configured: glibc's own search (RUNPATH, `LD_LIBRARY_PATH`, ld.so.cache, system dirs) is no path list of the namespace, so the text is empty (maintainer 2026-11-02).
/// libcore System.c takes it as `java.library.path` when `LD_LIBRARY_PATH` is unset: the real value is the launcher's to decide (an app's native lib dirs), set through `LD_LIBRARY_PATH` as on bionic, not here.
/// `Err(required)`: bionic aborts when `buffer_size` is below the paths' lengths + 1 each; with no path it writes nothing, not even a NUL, which here is written (0 paths, 1 byte).
pub fn default_library_paths(buffer_size: usize) -> Result<&'static CStr, usize> {
    const PATHS: &CStr = c"";
    let required = PATHS.to_bytes_with_nul().len();
    if buffer_size < required {
        return Err(required);
    }
    Ok(PATHS)
}

/// bionic `get_dlwarning` (`linker_dlwarning.cpp`): takes the process's accumulated linker warnings,
/// cleared on read, `None` when there are none. bionic's linker adds them while loading (`add_dlwarning`,
/// e.g. text relocations in a legacy app's library); glibc's loader keeps no such list, so there never
/// are any.
pub fn take_warnings() -> Option<CString> {
    None
}

/// Fails a load with `detail` for `dlerror`: glibc owns `dlerror` and has no call to set it, so glibc's
/// own `dlopen` refuses a call whose mode has no binding (`RTLD_LAZY` / `RTLD_NOW`) with `detail` as
/// the object name -- checked before any file is looked up. `dlerror` then reads `<detail>: invalid
/// mode for dlopen(): Invalid argument` (glibc `dl-open.c`, `dlerror.c`).
pub fn fail(detail: &CStr) {
    // SAFETY: a NUL-terminated string; mode 0 is refused before glibc reads the name as a path
    let handle = unsafe { dlopen(detail.as_ptr(), 0) };
    debug_assert!(handle.is_null(), "glibc loaded with mode 0");
}

#[cfg(test)]
mod tests {
    use super::{default_library_paths, host_name};

    // bionic's 4 public libc-side names -> glibc runtime sonames (x86_64/aarch64/arm glibc: libm.so.6) or this library's cargo-c soname; anything else, paths included, unchanged
    #[test]
    fn public_names_map_to_runtime_sonames() {
        // readelf -d of the cargo-c build of version 0.0.0
        assert_eq!(host_name(c"libc.so"), c"libatl_bionic.so.0.0.0");
        assert_eq!(host_name(c"libdl.so"), c"libatl_bionic.so.0.0.0");
        assert_eq!(host_name(c"libm.so"), c"libm.so.6");
        assert_eq!(host_name(c"libstdc++.so"), c"libstdc++.so.6");
        assert_eq!(host_name(c"/lib/libc.so"), c"/lib/libc.so");
        assert_eq!(host_name(c"libz.so"), c"libz.so");
    }

    // no configured path: the empty string, which needs its NUL (1 byte); a 0-byte buffer is bionic's "buffer too small" abort
    #[test]
    fn no_default_paths() {
        assert_eq!(default_library_paths(4096), Ok(c""));
        assert_eq!(default_library_paths(1), Ok(c""));
        assert_eq!(default_library_paths(0), Err(1));
    }
}
