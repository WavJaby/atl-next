// SPDX-License-Identifier: AGPL-3.0-or-later
//! fontconfig's cache dirs (`FcConfigGetCacheDirs`) of the current config, in its order: the writable one first, then the system's.
//! The safe `fontconfig` crate has no accessor, so the call goes through `yeslogic-fontconfig-sys`, the sys crate it links (as pipewire_context.rs calls its C API).

use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// The current config's cache dirs, as fontconfig lists them; empty when there is no config. Call after [`crate::FcFonts::new`] (FcInit makes the current config).
#[allow(unsafe_code)]
pub fn cache_dirs() -> Vec<PathBuf> {
    // SAFETY: FcConfigGetCurrent gives the config FcInit made (or null, checked); FcConfigGetCacheDirs reads it and returns a new FcStrList the caller frees with FcStrListDone;
    // each FcStrListNext string is NUL-terminated and valid until that free, so it is copied out before the loop ends.
    unsafe {
        let config = fontconfig_sys::FcConfigGetCurrent();
        if config.is_null() {
            return Vec::new();
        }
        let list = fontconfig_sys::FcConfigGetCacheDirs(config);
        if list.is_null() {
            return Vec::new();
        }
        let mut dirs = Vec::new();
        loop {
            let s = fontconfig_sys::FcStrListNext(list);
            if s.is_null() {
                break;
            }
            let bytes = CStr::from_ptr(s.cast()).to_bytes();
            dirs.push(PathBuf::from(OsStr::from_bytes(bytes)));
        }
        fontconfig_sys::FcStrListDone(list);
        dirs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After FcInit the current config lists its cache dirs (the distro's default config has at least one): the accessor reaches the config FcInit made.
    #[test]
    fn lists_the_current_configs_cache_dirs() {
        crate::FcFonts::new().expect("FcInit");
        let dirs = cache_dirs();
        assert!(!dirs.is_empty(), "fontconfig lists no cache dir");
        assert!(dirs.iter().all(|d| d.is_absolute()), "{dirs:?}");
    }
}
