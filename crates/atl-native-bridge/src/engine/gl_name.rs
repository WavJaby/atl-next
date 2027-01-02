// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a guest's `glGetString(GL_RENDERER)` reads: `ATL` when the process's [`GL_NAME_ENV`] is `1`, else the host driver's text, as every other name.
//! Why: games pick their paths by the card's name (Unity takes a desktop card's name as "no ETC2" and unpacks every ETC2 RGBA8 picture itself, in translated code).
//! Only guest code comes here (the proxy rows and eglGetProcAddress); hwui, WebView and ATL's driver report call the host's own and keep the real name, which Skia picks driver workarounds by.

use std::ffi::{CStr, c_char};
use std::io::Write;
use std::sync::{LazyLock, Once, OnceLock};

use atl_engine_api::GL_NAME_ENV;

use super::{active, bindings, handles};

const GL_RENDERER: u32 = 0x1F01;
const NAME: &CStr = c"ATL";
/// The libraries whose stub lists hold `glGetString`; each row calls its own library's.
const LIBS: [&str; 3] = ["libGLESv2.so", "libGLESv3.so", "libGLESv1_CM.so"];
/// The host `glGetString` of each of [`LIBS`], 0 where that library or symbol is not there; looked up at the row's first call.
static HOST: [OnceLock<usize>; LIBS.len()] = [const { OnceLock::new() }; LIBS.len()];
static ON: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os(GL_NAME_ENV).is_some_and(|v| v == "1"));

/// The host side of `soname`'s `glGetString` row; None for a library that holds no such row.
pub(super) fn shim(soname: &str) -> Option<usize> {
    let shims: [extern "C" fn(u32) -> *const c_char; LIBS.len()] =
        [get_string::<0>, get_string::<1>, get_string::<2>];
    let lib = LIBS.iter().position(|&l| l == soname)?;
    Some(shims[lib] as usize)
}

extern "C" fn get_string<const LIB: usize>(name: u32) -> *const c_char {
    let host =
        *HOST[LIB].get_or_init(|| bindings::system_symbol(LIBS[LIB], "glGetString").unwrap_or(0));
    if host == 0 {
        return std::ptr::null();
    }
    // SAFETY: the host GL front's `const GLubyte* glGetString(GLenum)` (gl2.h), looked up above.
    let host =
        unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(u32) -> *const c_char>(host) };
    // SAFETY: as above; any value is a legal argument (an unknown one answers NULL).
    let mut text = unsafe { host(name) };
    // NULL (no current context) stays NULL. Break `gl_name_host`: the host's name with the switch on
    if name == GL_RENDERER && !text.is_null() && *ON && !cfg!(atl_nb_gl_name_host) {
        note(text);
        text = NAME.as_ptr();
    }
    if active().guest_pointer_bits() != 32 {
        return text;
    }
    // SAFETY: NULL or NUL-terminated text (GL's, or `NAME`).
    unsafe { handles::intern(text as usize) }.map_or_else(
        || {
            atl_diag::refused("native-bridge", "glGetString.intern");
            std::ptr::null()
        },
        |at| at as *const c_char,
    )
}

/// One line in the app's log, the first time the guest is answered [`NAME`].
fn note(real: *const c_char) {
    static NOTED: Once = Once::new();
    NOTED.call_once(|| {
        // SAFETY: GL's NUL-terminated string, alive while the context is.
        let real = unsafe { CStr::from_ptr(real) }.to_string_lossy();
        let line = format!(
            "atl-native-bridge: glGetString(GL_RENDERER) answered {NAME:?} to the app's code; the host's: {real:?}\n"
        );
        // one write: other threads' log lines must not tear it
        let _ = std::io::stderr().write_all(line.as_bytes());
    });
}
