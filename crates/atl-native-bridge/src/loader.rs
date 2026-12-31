// SPDX-License-Identifier: AGPL-3.0-or-later
//! The process's guest and the libraries ART asked it to load (NativeBridgeCallbacks `loadLibrary` / `unloadLibrary` / trampolines, and the v3+ namespace entries, which forward to the guest linker: linker-namespaces LN5).
//! The guest starts on the first `loadLibrary`, not at `initialize`: a process without bridged libraries maps nothing (bridge1-step4-plan section 1).
//! Libraries go into the guest linker's default namespace, whose search path is the guest's own libraries plus the directory of every library loaded so far (`__loader_android_update_LD_LIBRARY_PATH`): an APK's `lib/<abi>/` holds the library's `DT_NEEDED` siblings (`libc++_shared.so`) and what it `dlopen`s by name.
//! A namespace entry's handles, decisions and error text are the guest linker's: the failing call's `dlerror` is copied on the calling thread at once (the buffer is handed out once).
//! Any thread: guest calls attach the calling thread first (engine thread.rs). The lock serialises the guest linker's entry points, as bionic's own `g_dl_mutex` would.

use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::engine::Down;
use crate::engine::dlfcn::Dlfcn;
use crate::engine::objects::Class;
use crate::engine::{Config, Guest, active, bindings};

/// bionic `libc/include/android/dlext.h`: `library_namespace` is the namespace the library loads into.
const ANDROID_DLEXT_USE_NAMESPACE: u64 = 0x200;
const PTR: Class = Class::Ptr;
const INT: Class = Class::Int {
    bits: 32,
    signed: true,
};
const U64: Class = Class::Int {
    bits: 64,
    signed: false,
};

struct Process {
    guest: Guest,
    dlopen: usize,
    dlopen_ext: usize,
    dlsym: usize,
    dlclose: usize,
    dlerror: usize,
    dladdr: usize,
    update_path: usize,
    create_namespace: usize,
    link_namespaces: usize,
    exported_namespace: usize,
    set_sdk: usize,
    base_path: Vec<PathBuf>,
    lib_dirs: Vec<PathBuf>,
}

/// Bytes the guest linker reads or writes during one call (a path, a symbol name, a `Dl_info`): a copy in memory the guest can address ([`crate::engine::Active::reserve`]), given back when dropped.
/// A host heap pointer is out of a 32-bit guest's reach (its word truncates it: the arm linker's `split_path` faulted on one), so every loader argument crosses this way, whatever the guest width: one path.
pub(crate) struct GuestBytes {
    pub(crate) at: usize,
    len: usize,
}

impl GuestBytes {
    /// A zeroed copy of `bytes` plus `extra` zero bytes (a C string's NUL, an out buffer).
    fn new(bytes: &[u8], extra: usize) -> Result<GuestBytes, String> {
        let len = bytes.len() + extra;
        let at = active().reserve(len.max(1), (libc::PROT_READ | libc::PROT_WRITE) as u32)?;
        // SAFETY: `reserve` answered `len` fresh writable bytes at `at`, which nothing else refers to.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        Ok(GuestBytes {
            at,
            len: len.max(1),
        })
    }

    /// The NUL-terminated copy of `s`.
    pub(crate) fn c_str(s: &[u8]) -> Result<GuestBytes, String> {
        if s.contains(&0) {
            return Err(format!("{}: interior NUL", String::from_utf8_lossy(s)));
        }
        GuestBytes::new(s, 1)
    }
}

impl Drop for GuestBytes {
    fn drop(&mut self) {
        active().release(self.at, self.len);
    }
}

/// None = not started; Some(Err) = the start failed (kept: a second start would map the guest twice).
static PROCESS: Mutex<Option<Result<Process, String>>> = Mutex::new(None);

fn linker_fn(g: &Guest, name: &str) -> Result<usize, String> {
    g.linker
        .symbol(name)
        .ok_or_else(|| format!("guest linker lacks {name}"))
}

fn start(cfg: &Config) -> Result<Process, String> {
    let guest = Guest::start(cfg)?;
    let mut p = Process {
        dlopen: linker_fn(&guest, "__dl___loader_dlopen")?,
        dlopen_ext: linker_fn(&guest, "__dl___loader_android_dlopen_ext")?,
        dlclose: linker_fn(&guest, "__dl___loader_dlclose")?,
        dlerror: linker_fn(&guest, "__dl___loader_dlerror")?,
        dladdr: linker_fn(&guest, "__dl___loader_dladdr")?,
        update_path: linker_fn(&guest, "__dl___loader_android_update_LD_LIBRARY_PATH")?,
        dlsym: linker_fn(&guest, "__dl___loader_dlsym")?,
        create_namespace: linker_fn(&guest, "__dl___loader_android_create_namespace")?,
        link_namespaces: linker_fn(&guest, "__dl___loader_android_link_namespaces")?,
        exported_namespace: linker_fn(&guest, "__dl___loader_android_get_exported_namespace")?,
        set_sdk: linker_fn(
            &guest,
            "__dl___loader_android_set_application_target_sdk_version",
        )?,
        guest,
        base_path: cfg.library_path.clone(),
        lib_dirs: Vec::new(),
    };
    // the guest's target SDK is the host's, as Berberis's guest_loader sets it (linker_callbacks.cc): the exempt list and the SDK-gated behaviour follow the app
    let sdk = bindings::host_target_sdk()
        .ok_or("the host has no application target SDK (the bionic provider is not loaded)")?;
    // SAFETY: `__loader_android_set_application_target_sdk_version(int)`, a void entry taking one 32-bit integer.
    unsafe {
        p.guest
            .call_typed(p.set_sdk, &[(INT, u64::from(sdk as u32))])
    }
    .ok_or("the crossing refused the SDK argument")?;
    attach_environ(&mut p)?;
    Ok(p)
}

/// Hands environ.rs the guest libc's `setenv` / `unsetenv`.
fn attach_environ(p: &mut Process) -> Result<(), String> {
    let libc_so = GuestBytes::c_str(b"libc.so")?;
    let now = Dlfcn::for_bits(active().guest_pointer_bits()).rtld_now;
    // SAFETY: void* __loader_dlopen(const char*, int, const void* caller), as `load` calls it.
    let h = unsafe { p.guest.call(p.dlopen, libc_so.at, now, p.guest.exe_entry) };
    if h == 0 {
        return Err(format!("guest dlopen libc.so: {}", p.dlerror()));
    }
    let mut entry = |name: &str| -> Result<usize, String> {
        let c = GuestBytes::c_str(name.as_bytes())?;
        // SAFETY: void* __loader_dlsym(void*, const char*, const void* caller).
        let f = unsafe { p.guest.call(p.dlsym, h, c.at, p.guest.exe_entry) };
        (f != 0)
            .then_some(f)
            .ok_or_else(|| format!("guest libc.so lacks {name}"))
    };
    let (setenv, unsetenv) = (entry("setenv")?, entry("unsetenv")?);
    crate::environ::attach(setenv, unsetenv)
}

/// Runs `f` on the guest. `cfg` starts it when absent; without one, no guest is an error.
fn with<T>(
    cfg: Option<&dyn Fn() -> Config>,
    f: impl FnOnce(&mut Process) -> Result<T, String>,
) -> Result<T, String> {
    let mut slot = PROCESS
        .lock()
        .map_err(|_| "native bridge state poisoned".to_owned())?;
    if slot.is_none() {
        let cfg = cfg.ok_or("no guest started (nothing loaded)")?;
        *slot = Some(start(&cfg()));
    }
    let Some(p) = slot.as_mut() else {
        return Err("no guest".into());
    };
    let p = p.as_mut().map_err(|e| format!("guest start failed: {e}"))?;
    f(p)
}

impl Process {
    /// The guest linker's last error text.
    fn dlerror(&mut self) -> String {
        // SAFETY: char* __loader_dlerror(void): NULL or a NUL-terminated text in the guest's TLS buffer, read before the next guest call.
        let p = unsafe { self.guest.call(self.dlerror, 0, 0, 0) };
        if p == 0 {
            return "(no guest error)".into();
        }
        // SAFETY: as above.
        unsafe { CStr::from_ptr(p as *const std::ffi::c_char) }
            .to_string_lossy()
            .into_owned()
    }

    fn add_dir(&mut self, dir: &Path) -> Result<(), String> {
        if self.lib_dirs.iter().any(|d| d == dir) {
            return Ok(());
        }
        self.lib_dirs.push(dir.to_owned());
        let joined = std::env::join_paths(self.base_path.iter().chain(&self.lib_dirs))
            .map_err(|e| e.to_string())?;
        let c = GuestBytes::c_str(&joined.into_encoded_bytes())?;
        // SAFETY: void __loader_android_update_LD_LIBRARY_PATH(const char*): the linker copies the text.
        unsafe { self.guest.call(self.update_path, c.at, 0, 0) };
        Ok(())
    }
}

/// Loads `path` into the guest (the config is read only on the first call); the guest handle.
pub fn load(path: &Path, cfg: &dyn Fn() -> Config) -> Result<usize, String> {
    with(Some(cfg), |p| {
        if let Some(dir) = path.parent() {
            p.add_dir(dir)?;
        }
        let c = GuestBytes::c_str(path.as_os_str().as_encoded_bytes())?;
        // what the guest dlopen gets whatever ART's flag: RTLD_NOW of this guest's width (engine/dlfcn.rs)
        let now = Dlfcn::for_bits(active().guest_pointer_bits()).rtld_now;
        // SAFETY: void* __loader_dlopen(const char*, int, const void* caller); the caller address puts the library in the main executable's (default) namespace.
        let h = unsafe { p.guest.call(p.dlopen, c.at, now, p.guest.exe_entry) };
        if h == 0 {
            return Err(format!("guest dlopen {}: {}", path.display(), p.dlerror()));
        }
        // the process's stderr is its log (atl-broker): which library went to the guest, for the gates
        #[allow(clippy::print_stderr, reason = "one line per bridged library")]
        {
            eprintln!(
                "atl-native-bridge: loaded {} into the guest",
                path.display()
            );
        }
        Ok(h)
    })
}

/// A guest copy of `s` (NUL-terminated), or None for NULL: a namespace entry's string argument.
fn guest_str(s: Option<&CStr>) -> Result<Option<GuestBytes>, String> {
    s.map(|s| GuestBytes::c_str(s.to_bytes())).transpose()
}

/// A guest copy's address, or 0 for NULL.
fn addr(s: &Option<GuestBytes>) -> usize {
    s.as_ref().map_or(0, |b| b.at)
}

/// `__loader_android_create_namespace` (bionic dlfcn.cpp), the caller being the guest main executable as libnativebridge's callers are. The handle, or the guest's error text (`dlerror`, copied on this thread at once).
/// `parent` None is the guest's default namespace (linker.cpp `create_namespace`: a NULL parent takes the caller's).
pub fn create_namespace(
    name: &CStr,
    ld_library_path: Option<&CStr>,
    default_library_path: Option<&CStr>,
    ty: u64,
    permitted_when_isolated_path: Option<&CStr>,
    parent: Option<usize>,
    cfg: &dyn Fn() -> Config,
) -> Result<usize, String> {
    with(Some(cfg), |p| {
        let name = GuestBytes::c_str(name.to_bytes())?;
        let ld = guest_str(ld_library_path)?;
        let default = guest_str(default_library_path)?;
        let permitted = guest_str(permitted_when_isolated_path)?;
        let (f, caller) = (p.create_namespace, p.guest.exe_entry);
        let args = [
            (PTR, name.at as u64),
            (PTR, addr(&ld) as u64),
            (PTR, addr(&default) as u64),
            (U64, ty),
            (PTR, addr(&permitted) as u64),
            (PTR, parent.unwrap_or(0) as u64),
            (PTR, caller as u64),
        ];
        // SAFETY: `__loader_android_create_namespace` (seven arguments, one of them uint64_t); the strings are guest copies, the caller the executable's entry.
        let ns = unsafe { p.guest.call_typed(f, &args) }
            .ok_or("the crossing refused the namespace arguments")?;
        if ns == 0 {
            return Err(p.dlerror());
        }
        Ok(ns)
    })
}

/// `__loader_android_link_namespaces`: `to` None is the default namespace (linker.cpp `link_namespaces`). Ok, or the guest's error text.
pub fn link_namespaces(
    from: usize,
    to: Option<usize>,
    sonames: Option<&CStr>,
    cfg: &dyn Fn() -> Config,
) -> Result<(), String> {
    with(Some(cfg), |p| {
        let sonames = guest_str(sonames)?;
        let f = p.link_namespaces;
        let args = [
            (PTR, from as u64),
            (PTR, to.unwrap_or(0) as u64),
            (PTR, addr(&sonames) as u64),
        ];
        // bool: the low byte of the result register
        // SAFETY: `__loader_android_link_namespaces(from, to, sonames)`: handles of this bridge or NULL, the list a guest copy.
        let linked = unsafe { p.guest.call_typed(f, &args) }
            .ok_or("the crossing refused the link arguments")?
            & 0xff;
        if linked == 0 {
            return Err(p.dlerror());
        }
        Ok(())
    })
}

/// `__loader_android_get_exported_namespace`: the handle, or 0 when the guest exports no namespace of that name (no error text then: bionic answers only the `visible` namespaces, and ld.config is LN6's).
pub fn exported_namespace(name: &CStr, cfg: &dyn Fn() -> Config) -> Result<usize, String> {
    with(Some(cfg), |p| {
        let name = GuestBytes::c_str(name.to_bytes())?;
        let f = p.exported_namespace;
        // SAFETY: `__loader_android_get_exported_namespace(name)`, the name a guest copy.
        let ns = unsafe { p.guest.call_typed(f, &[(PTR, name.at as u64)]) }
            .ok_or("the crossing refused the name argument")?;
        Ok(ns)
    })
}

/// `loadLibraryExt` (libnativeloader `Load`): a library into namespace `ns` through `__loader_android_dlopen_ext`, or with no namespace through the default one. The guest's `RTLD_NOW` (the flag ART passes is not the guest's). The guest's error text on failure.
pub fn load_in(path: &Path, ns: Option<usize>, cfg: &dyn Fn() -> Config) -> Result<usize, String> {
    with(Some(cfg), |p| {
        let c = GuestBytes::c_str(path.as_os_str().as_encoded_bytes())?;
        let bits = active().guest_pointer_bits();
        let now = Dlfcn::for_bits(bits).rtld_now as u64;
        let caller = p.guest.exe_entry as u64;
        let handle = match ns {
            Some(ns) => {
                // the namespace's own search paths: no directory joins the default namespace's
                let info = GuestBytes::new(&dlextinfo(ns, bits)?, 0)?;
                let f = p.dlopen_ext;
                let args = [
                    (PTR, c.at as u64),
                    (INT, now),
                    (PTR, info.at as u64),
                    (PTR, caller),
                ];
                // SAFETY: `__loader_android_dlopen_ext(filename, flags, extinfo, caller)`: the filename and extinfo are guest copies, the extinfo names the namespace.
                unsafe { p.guest.call_typed(f, &args) }
            }
            None => {
                if let Some(dir) = path.parent() {
                    p.add_dir(dir)?;
                }
                let f = p.dlopen;
                let args = [(PTR, c.at as u64), (INT, now), (PTR, caller)];
                // SAFETY: `__loader_dlopen(filename, flags, caller)`, the filename a guest copy.
                unsafe { p.guest.call_typed(f, &args) }
            }
        }
        .ok_or("the crossing refused the library arguments")?;
        if handle == 0 {
            return Err(p.dlerror());
        }
        Ok(handle)
    })
}

/// `android_dlextinfo` selecting namespace `ns` at guest pointer width `bits` (pinned dlext.h fields: `flags` uint64_t, `reserved_addr`, `reserved_size`, `relro_fd`, `library_fd`, `library_fd_offset` off64_t, `library_namespace`). LP64: `library_namespace` at 40, size 48. LP32 (AAPCS32 aligns the 8-byte fields to 8): at 32, size 40.
fn dlextinfo(ns: usize, bits: u32) -> Result<Vec<u8>, String> {
    let (size, at) = if bits == 64 { (48, 40) } else { (40, 32) };
    let mut info = vec![0u8; size];
    info[..8].copy_from_slice(&ANDROID_DLEXT_USE_NAMESPACE.to_le_bytes());
    if bits == 64 {
        info[at..at + 8].copy_from_slice(&(ns as u64).to_le_bytes());
    } else {
        let ns = u32::try_from(ns)
            .map_err(|_| format!("namespace {ns:#x} is not a 32-bit guest pointer"))?;
        info[at..at + 4].copy_from_slice(&ns.to_le_bytes());
    }
    Ok(info)
}

/// Guest `dlsym(handle, name)`; None when absent (or no guest).
pub fn symbol(handle: usize, name: &CStr) -> Option<usize> {
    let r = with(None, |p| {
        let c = GuestBytes::c_str(name.to_bytes())?;
        // SAFETY: void* __loader_dlsym(void*, const char*, const void* caller); `handle` came from `load`.
        Ok(unsafe { p.guest.call(p.dlsym, handle, c.at, p.guest.exe_entry) })
    });
    r.ok().filter(|&f| f != 0)
}

/// A host-callable trampoline into guest function `f` taking a first argument of `kind`, with ART's JNI `shorty` (None for JNI_OnLoad / JNI_OnUnload). One per function, kind and shorty (`Active::down` deduplicates): ART may ask again for the same symbol.
/// A refusal is also counted with its reason (atl-diag `refused`, key `native-bridge.trampoline`): ART reports a null trampoline without calling `getError`, so the reason would otherwise reach no log. The reason names the function by `name`, the symbol it was looked up by (a JNI symbol spells its Java class and method), or by its address: `RegisterNatives` passes no name.
pub fn trampoline(
    f: usize,
    name: Option<&CStr>,
    kind: Down,
    shorty: Option<&[u8]>,
) -> Result<usize, String> {
    active().down(f, kind, shorty).map_err(|e| {
        let e = match name {
            Some(name) => format!("{}: {e}", name.to_string_lossy()),
            None => format!("guest function {f:#x}: {e}"),
        };
        atl_diag::count(atl_diag::REFUSED, "native-bridge.trampoline", Some(&e));
        e
    })
}

/// Whether `addr` lies in an object the guest linker loaded (guest `dladdr`); false without a guest.
/// Not narrowed to executable segments: ART asks only about method pointers `RegisterNatives` got.
pub fn is_guest_code(addr: usize) -> bool {
    with(None, |p| {
        // bionic Dl_info: dli_fname, dli_fbase, dli_sname, dli_saddr: four guest words, at most 64-bit ones; only the answer is read
        let info = GuestBytes::new(&[], 4 * 8)?;
        // SAFETY: int __loader_dladdr(const void*, Dl_info*); `info` is a Dl_info-sized buffer the guest can write.
        Ok(unsafe { p.guest.call(p.dladdr, addr, info.at, 0) } != 0)
    })
    .unwrap_or(false)
}

/// Guest `dlclose(handle)`: 0 or the linker's error.
pub fn unload(handle: usize) -> Result<(), String> {
    with(None, |p| {
        // SAFETY: int __loader_dlclose(void*); `handle` came from `load`.
        let rc = unsafe { p.guest.call(p.dlclose, handle, 0, 0) } as i32;
        if rc != 0 {
            return Err(format!("guest dlclose: {}", p.dlerror()));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlextinfo_layout() {
        // pinned dlext.h: flags 0x200 at 0; library_namespace at 40 in a 48-byte LP64 struct, at 32 in a 40-byte LP32 one
        let lp64 = dlextinfo(0x1234_5678_9abc, 64).expect("LP64 namespace");
        assert_eq!(lp64.len(), 48);
        assert_eq!(&lp64[..8], &0x200u64.to_le_bytes());
        assert_eq!(&lp64[40..48], &0x1234_5678_9abcu64.to_le_bytes());
        assert!(lp64[8..40].iter().all(|&b| b == 0));
        let lp32 = dlextinfo(0x9abc_def0, 32).expect("LP32 namespace");
        assert_eq!(lp32.len(), 40);
        assert_eq!(&lp32[..8], &0x200u64.to_le_bytes());
        assert_eq!(&lp32[32..36], &0x9abc_def0u32.to_le_bytes());
        assert!(lp32[8..32].iter().all(|&b| b == 0));
        assert!(dlextinfo(0x1_0000_0000, 32).is_err());
    }
}
