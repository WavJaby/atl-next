// SPDX-License-Identifier: AGPL-3.0-or-later
//! One environment for the two libcs. The guest's starts as the process's without ATL's and the desktop's names (atl-android-paths `env`), and each later change crosses over:
//! host `setenv` / `unsetenv` (libcore `Os.setenv`) reach the guest through the executable's interposer (atl-sigaction-hook), guest `setenv` / `unsetenv` / `putenv` reach the host through `__atl_env_event` (patches/aosp/bionic), which also reports each guest `getenv` miss.
//! Not carried: guest `clearenv`, and writes to `environ` itself.

use std::cell::Cell;
use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::OnceLock;

use atl_android_paths::env::is_host_only;

use crate::engine::{call_guest, thread};
use crate::loader::GuestBytes;

/// `diag:` outcome of a guest `getenv` that found nothing, keyed by the name alone; the first line names the thread.
const GETENV_MISS: &str = "getenv:miss";
/// Distinct names counted: apps probe a handful; a generated name per call must not grow the table.
const MISS_KEYS: usize = 64;

/// The guest libc's `setenv` and `unsetenv`, once the guest runs.
static GUEST: OnceLock<(usize, usize)> = OnceLock::new();

thread_local! {
    /// This thread is carrying a change across: what it causes on the other side is not carried back.
    static CROSSING: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` unless this thread is already inside a crossing.
fn crossing(f: impl FnOnce()) {
    if !CROSSING.replace(true) {
        f();
        CROSSING.set(false);
    }
}

/// The guest's `envp`: the process's environment as an app has it, plus the linker's search path.
pub(crate) fn block(library_path: &str) -> Vec<Vec<u8>> {
    let mut envp: Vec<Vec<u8>> = std::env::vars_os()
        .filter(|(k, _)| !k.to_str().is_some_and(is_host_only))
        .map(|(k, v)| {
            let mut e = k.into_vec();
            e.push(b'=');
            e.extend(v.into_vec());
            e
        })
        .collect();
    envp.push(format!("LD_LIBRARY_PATH={library_path}").into_bytes());
    envp
}

/// Starts carrying changes, the guest libc's entries being `setenv` and `unsetenv`. The linker has read its search path by now, so the name leaves the guest's environment: an app on a device has none.
pub(crate) fn attach(setenv: usize, unsetenv: usize) -> Result<(), String> {
    if GUEST.set((setenv, unsetenv)).is_err() {
        return Ok(());
    }
    let name = GuestBytes::c_str(b"LD_LIBRARY_PATH")?;
    crossing(|| {
        // SAFETY: int unsetenv(const char*) of the guest libc, the name a guest copy.
        unsafe { call_guest(&mut *thread::attach_current(), unsetenv, name.at, 0, 0, 0) };
    });
    // SAFETY: dlsym of a NUL-terminated name in the global scope.
    let setter =
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, atl_sigaction_hook::ENV_SETTER.as_ptr()) };
    // absent in a process the launcher did not start (the engine tests): no Java changes to carry there
    if !setter.is_null() {
        // SAFETY: the symbol is the interposer's setter (atl-sigaction-hook `EnvSetter`).
        unsafe {
            std::mem::transmute::<*mut c_void, atl_sigaction_hook::EnvSetter>(setter)(host_changed)
        };
    }
    Ok(())
}

/// The host changed `name`: the guest gets what the host has now.
extern "C" fn host_changed(name: *const c_char) {
    let Some(&(setenv, unsetenv)) = GUEST.get() else {
        return;
    };
    // SAFETY: the name a successful host setenv / unsetenv took.
    let name = unsafe { CStr::from_ptr(name) };
    if name.to_str().is_ok_and(is_host_only) {
        return;
    }
    crossing(|| {
        // SAFETY: libc getenv, not std's: the caller may hold std's environment lock (atl-sigaction-hook `EnvHook`).
        let value = unsafe { libc::getenv(name.as_ptr()) };
        let copied = GuestBytes::c_str(name.to_bytes()).and_then(|n| {
            // SAFETY: a non-null getenv answer is NUL-terminated.
            let v = (!value.is_null())
                .then(|| GuestBytes::c_str(unsafe { CStr::from_ptr(value) }.to_bytes()))
                .transpose()?;
            let cpu = thread::attach_current();
            // SAFETY: the guest libc's int setenv(const char*, const char*, int) / int unsetenv(const char*), guest copies; the record is this thread's.
            unsafe {
                match &v {
                    Some(v) => call_guest(&mut *cpu, setenv, n.at, v.at, 1, 0),
                    None => call_guest(&mut *cpu, unsetenv, n.at, 0, 0, 0),
                }
            };
            Ok(())
        });
        if let Err(e) = copied {
            atl_diag::count(atl_diag::REFUSED, "native-bridge.setenv", Some(&e));
        }
    });
}

/// The guest libc's `__atl_env_event` (patches/aosp/bionic getenv.c, setenv.c): `op` 0 = a `getenv` of `text` found nothing, 1 = `text` (name=value) was set, 2 = `text` was unset; 3.. = a path call on `text` returned NULL ([`crate::engine::null_returns`]).
pub(crate) extern "C" fn guest_event(op: c_int, text: *const c_char) {
    // SAFETY: the guest passes a NUL-terminated string of its own.
    let text = unsafe { CStr::from_ptr(text) }.to_bytes();
    // 3..: a NULL from a path call, `function | errno << 8` (atl_null_return.h)
    if op & 0xff >= 3 {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::gettid() } as u32;
        crate::engine::null_returns::record(tid, op as u32, text);
        return;
    }
    if op == 0 {
        miss(&String::from_utf8_lossy(text));
        return;
    }
    let (name, value) = match text.iter().position(|&b| b == b'=') {
        Some(i) if op == 1 => (&text[..i], Some(&text[i + 1..])),
        _ => (text, None),
    };
    if name.is_empty() || std::str::from_utf8(name).is_ok_and(is_host_only) {
        return;
    }
    let name = OsStr::from_bytes(name);
    crossing(|| {
        // SAFETY: as unsafe as the app's own setenv against a concurrent getenv, on a device too.
        unsafe {
            match value {
                Some(v) => std::env::set_var(name, OsStr::from_bytes(v)),
                None => std::env::remove_var(name),
            }
        }
    });
}

fn miss(name: &str) {
    let mut thread = [0u8; 16];
    // SAFETY: this thread's handle and a buffer of the length passed.
    unsafe {
        libc::pthread_getname_np(
            libc::pthread_self(),
            thread.as_mut_ptr().cast(),
            thread.len(),
        )
    };
    let thread = CStr::from_bytes_until_nul(&thread).unwrap_or_default();
    atl_diag::count_capped(
        GETENV_MISS,
        name,
        Some(&format!("thread {}", thread.to_string_lossy())),
        MISS_KEYS,
    );
}
