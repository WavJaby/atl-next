// SPDX-License-Identifier: MIT
//! The linker namespace probe of `qemu_dlopen` (xtask `test qemu-linker --namespace`, linker-namespaces plan LN4b): the pinned guest linker's own namespace entries, called through the typed crossing on the identity or QEMU engine.
//!
//! Env: ATL_NB_NS = `scoped` (a provider namespace and an isolated app namespace; loads through `__loader_android_dlopen_ext`) or `default` (the red baseline: the fixture dirs in the default namespace's search path, loads through `__loader_dlopen`). ATL_NB_DLLIBS holds the fixture dirs [`DIRS`] (ns_lib.c roles).
//!
//! Expected errors are the pinned bionic's: linker.cpp `load_library` ("library \"..\" not found", "..: needed by <realpath> in namespace <ns>", ".. needed or dlopened by \"<realpath>\" is not accessible for the namespace \"..\""), dlfcn.cpp `dlopen_ext` prefix "dlopen failed: " in a 512-byte per-thread buffer (pthread_internal.h `dlerror_buffer`) that `dlerror` hands out once. Values are ns_lib.c's.
//!
//! Checks `qemu-ns: (x)`: s started, r linker entries resolved, n namespaces created and linked (scoped only), p public by name, callable through its private dependency, o own by name, callable through its sibling, m permitted dir by path, x private by name denied, a private by path denied, d needs-private denied for its dependency, k own's marker clear after d, t errors are per thread (scoped only). errno after each refused load is printed, not judged: AOSP sets none by contract.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::{Barrier, Mutex, PoisonError};

use atl_native_bridge::engine::Guest;
use atl_native_bridge::engine::dlfcn::Dlfcn;
use atl_native_bridge::engine::objects::Class;

/// Fixture dirs under ATL_NB_DLLIBS: the provider namespace's search path; the app namespace's LD search path, default search path and permitted path.
pub const DIRS: [&str; 4] = ["provider", "app-ld", "app-default", "permitted"];

/// The dl_exe.c helpers the probe calls, in [`Helpers`] order.
pub const SYMBOLS: [&str; 3] = ["fx_ns_alloc", "fx_ns_extinfo", "fx_ns_errno"];

/// Load addresses of [`SYMBOLS`].
pub struct Helpers {
    pub alloc: usize,
    pub extinfo: usize,
    pub errno: usize,
}

/// Which loader route the run drives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Scoped,
    Default,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "scoped" => Some(Mode::Scoped),
            "default" => Some(Mode::Default),
            _ => None,
        }
    }
}

const APP_NS: &str = "atl-ns-app";
const PROVIDER_NS: &str = "atl-ns-provider";
/// bionic linker.h `ANDROID_NAMESPACE_TYPE_ISOLATED`.
const ISOLATED: u64 = 1;
/// __BIONIC_DLERROR_BUFFER_SIZE minus the NUL.
const DLERROR_MAX: usize = 511;
/// errno stored before a load, so the report shows whether the load touched it.
const SENTINEL: i32 = 0x5a5a;

const INT: Class = Class::Int {
    bits: 32,
    signed: true,
};
const U64: Class = Class::Int {
    bits: 64,
    signed: false,
};

/// The guest linker entries.
#[derive(Clone, Copy)]
struct Linker {
    create: usize,
    link: usize,
    dlopen_ext: usize,
    dlopen: usize,
    dlsym: usize,
    dlerror: usize,
}

struct Probe {
    guest: Mutex<Guest>,
    linker: Linker,
    helpers: Helpers,
    entry: usize,
    mode: Mode,
    /// The app namespace (scoped mode).
    app: usize,
    /// `RTLD_NOW` of the guest's pointer width (engine/dlfcn.rs).
    rtld_now: u64,
}

/// One load: the handle and the guest errno it left.
struct Attempt {
    handle: usize,
    errno: i32,
}

impl Probe {
    fn guest(&self) -> std::sync::MutexGuard<'_, Guest> {
        self.guest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn typed(&self, f: usize, args: &[(Class, u64)]) -> Result<usize, String> {
        // SAFETY: every caller passes a guest entry's own signature; pointers are guest blocks, handles or the executable's entry.
        unsafe { self.guest().call_typed(f, args) }
            .ok_or_else(|| format!("the crossing refused the arguments of {f:#x}"))
    }

    /// A guest copy of `s`.
    fn c_str(&self, s: &str) -> Result<u64, String> {
        let at = self.typed(self.helpers.alloc, &[(Class::Ptr, s.len() as u64 + 1)])?;
        if at == 0 {
            return Err("guest calloc failed".into());
        }
        // SAFETY: `at` is a zeroed guest block of s.len() + 1 bytes at its identity address.
        unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), at as *mut u8, s.len()) };
        Ok(at as u64)
    }

    fn errno(&self, set: bool) -> Result<i32, String> {
        let args = [(INT, u64::from(set)), (INT, SENTINEL as u64)];
        Ok(self.typed(self.helpers.errno, &args)? as i32)
    }

    /// The calling thread's guest `dlerror()`, copied at once.
    fn dlerror(&self) -> Result<Option<String>, String> {
        let p = self.typed(self.linker.dlerror, &[])?;
        if p == 0 {
            return Ok(None);
        }
        // SAFETY: a non-NULL dlerror answer is the NUL-terminated text in this thread's buffer.
        let text = unsafe { CStr::from_ptr(p as *const c_char) };
        Ok(Some(text.to_string_lossy().into_owned()))
    }

    /// Loads `name` on the mode's route, called by the executable; leaves its error unread.
    fn open(&self, name: &str) -> Result<Attempt, String> {
        let file = self.c_str(name)?;
        let caller = (Class::Ptr, self.entry as u64);
        let info = match self.mode {
            Mode::Scoped => {
                let info = self.typed(self.helpers.extinfo, &[(Class::Ptr, self.app as u64)])?;
                if info == 0 {
                    return Err("guest calloc failed".into());
                }
                Some(info as u64)
            }
            Mode::Default => None,
        };
        // an earlier row's unread error must not answer for this load
        self.dlerror()?;
        self.errno(true)?;
        let flags = (INT, self.rtld_now);
        let handle = match info {
            Some(info) => self.typed(
                self.linker.dlopen_ext,
                &[(Class::Ptr, file), flags, (Class::Ptr, info), caller],
            )?,
            None => self.typed(self.linker.dlopen, &[(Class::Ptr, file), flags, caller])?,
        };
        let errno = self.errno(false)?;
        Ok(Attempt { handle, errno })
    }

    /// `symbol()` of the library `handle`, an `int (void)` function.
    fn value(&self, handle: usize, symbol: &str) -> Result<u32, String> {
        let name = self.c_str(symbol)?;
        let f = self.typed(
            self.linker.dlsym,
            &[
                (Class::Ptr, handle as u64),
                (Class::Ptr, name),
                (Class::Ptr, self.entry as u64),
            ],
        )?;
        if f == 0 {
            return Err(format!("dlsym {symbol}: {:?}", self.dlerror()?));
        }
        Ok(self.typed(f, &[])? as u32)
    }

    /// `name` loads and `symbol()` answers `want`; the handle.
    fn loads(&self, name: &str, symbol: &str, want: u32) -> Result<usize, String> {
        let a = self.open(name)?;
        if a.handle == 0 {
            return Err(format!("{name}: {:?}", self.dlerror()?));
        }
        let got = self.value(a.handle, symbol)?;
        if got != want {
            return Err(format!("{symbol}() = {got:#x}, expected {want:#x}"));
        }
        Ok(a.handle)
    }

    /// `name` is refused with `want`, which `dlerror` hands out once.
    fn refused(&self, name: &str, want: &str) -> Result<(), String> {
        let a = self.open(name)?;
        if a.handle != 0 {
            return Err(format!("loaded {name}, handle {:#x}", a.handle));
        }
        println!(
            "qemu-ns: errno {} (sentinel {SENTINEL}) after {name}",
            a.errno
        );
        self.read_error(want)
    }

    fn read_error(&self, want: &str) -> Result<(), String> {
        let first = self.dlerror()?;
        let second = self.dlerror()?;
        let want = &want[..want.len().min(DLERROR_MAX)];
        println!("qemu-ns: dlerror {first:?} then {second:?}");
        if first.as_deref() != Some(want) {
            return Err(format!("dlerror {first:?}, expected {want:?}"));
        }
        if second.is_some() {
            return Err(format!("second dlerror {second:?}, expected NULL"));
        }
        Ok(())
    }

    /// Two host threads fail different loads before either reads: each reads its own.
    fn per_thread(&self) -> Result<(), String> {
        let barrier = Barrier::new(2);
        let one = |name: &str| {
            let loaded = self.open(name);
            // both loads have failed before either error is read; waited on even after an Err, so the peer is not left waiting
            barrier.wait();
            if loaded?.handle != 0 {
                return Err(format!("loaded {name}"));
            }
            self.read_error(&not_found(name))
                .map_err(|e| format!("{name}: {e}"))
        };
        std::thread::scope(|s| {
            let other = s.spawn(|| one("libns_absent_b.so"));
            let mine = one("libns_absent_a.so");
            let other = other
                .join()
                .map_err(|_| "the second thread panicked".to_owned())?;
            mine.and(other)
        })
    }
}

fn not_found(name: &str) -> String {
    format!("dlopen failed: library \"{name}\" not found")
}

fn check(letter: char, result: Result<(), String>) -> bool {
    match result {
        Ok(()) => {
            println!("qemu-ns: ({letter}) ok");
            true
        }
        Err(why) => {
            println!("qemu-ns: ({letter}) FAIL {why}");
            false
        }
    }
}

/// The provider and the app namespace under it, linked by the public fixture's soname alone; the app namespace.
fn namespaces(p: &Probe, libs: &Path) -> Result<usize, String> {
    let dir = |i: usize| p.c_str(&libs.join(DIRS[i]).to_string_lossy());
    let create = |name: &str, ld: u64, default: u64, permitted: u64, parent: usize| {
        let name_at = p.c_str(name)?;
        let ns = p.typed(
            p.linker.create,
            &[
                (Class::Ptr, name_at),
                (Class::Ptr, ld),
                (Class::Ptr, default),
                (U64, ISOLATED),
                (Class::Ptr, permitted),
                (Class::Ptr, parent as u64),
                (Class::Ptr, p.entry as u64),
            ],
        )?;
        if ns == 0 {
            return Err(format!("create {name}: {:?}", p.dlerror()?));
        }
        Ok(ns)
    };
    let provider = create(PROVIDER_NS, 0, dir(0)?, 0, 0)?;
    let app = create(APP_NS, dir(1)?, dir(2)?, dir(3)?, provider)?;
    let sonames = p.c_str("libns_public.so")?;
    // bool: the low byte of the result register
    let linked = p.typed(
        p.linker.link,
        &[
            (Class::Ptr, app as u64),
            (Class::Ptr, provider as u64),
            (Class::Ptr, sonames),
        ],
    )? & 0xff;
    if linked == 0 {
        return Err(format!("link: {:?}", p.dlerror()?));
    }
    Ok(app)
}

/// Runs the checks on the started guest; true when all pass. `exe` is the main executable's path.
pub fn run(
    guest: Guest,
    helpers: Helpers,
    mode: Mode,
    pointer_bits: u32,
    exe: &Path,
    libs: &Path,
) -> bool {
    let symbol = |name: &str| {
        guest
            .linker
            .symbol(name)
            .ok_or_else(|| format!("guest linker lacks {name}"))
    };
    let entries = (|| {
        Ok::<_, String>(Linker {
            create: symbol("__dl___loader_android_create_namespace")?,
            link: symbol("__dl___loader_android_link_namespaces")?,
            dlopen_ext: symbol("__dl___loader_android_dlopen_ext")?,
            dlopen: symbol("__dl___loader_dlopen")?,
            dlsym: symbol("__dl___loader_dlsym")?,
            dlerror: symbol("__dl___loader_dlerror")?,
        })
    })();
    let linker = match entries {
        Ok(l) => l,
        Err(e) => return check('r', Err(e)),
    };
    check('r', Ok(()));
    // the linker reports realpaths
    let real = |p: PathBuf| match p.canonicalize() {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(e) => format!("<no realpath of {}: {e}>", p.display()),
    };
    let exe = real(exe.to_owned());
    let private = real(libs.join(DIRS[0]).join("libns_private.so"));
    let needs = real(libs.join(DIRS[1]).join("libns_needs.so"));
    let permitted = real(libs.join(DIRS[3]).join("libns_permitted.so"));
    let entry = guest.exe_entry;
    let mut p = Probe {
        guest: Mutex::new(guest),
        linker,
        helpers,
        entry,
        mode,
        app: 0,
        rtld_now: Dlfcn::for_bits(pointer_bits).rtld_now as u64,
    };
    let mut ok = true;
    if mode == Mode::Scoped {
        match namespaces(&p, libs) {
            Ok(app) => p.app = app,
            Err(e) => return check('n', Err(e)),
        }
        ok &= check('n', Ok(()));
    }
    // public first: the private library is then loaded in the provider when the app asks for it
    ok &= check(
        'p',
        p.loads("libns_public.so", "ns_public_value", 0x7a12)
            .map(drop),
    );
    let own = p.loads("libns_own.so", "ns_own_value", 0x51b2);
    ok &= check('o', own.as_ref().map(drop).map_err(Clone::clone));
    ok &= check(
        'm',
        p.loads(&permitted, "ns_permitted_value", 0x3e37).map(drop),
    );
    ok &= check(
        'x',
        p.refused("libns_private.so", &not_found("libns_private.so")),
    );
    let inaccessible = format!(
        "dlopen failed: library \"{private}\" needed or dlopened by \"{exe}\" is not accessible for the namespace \"{APP_NS}\""
    );
    ok &= check('a', p.refused(&private, &inaccessible));
    let missing = format!(
        "dlopen failed: library \"libns_private.so\" not found: needed by {needs} in namespace {APP_NS}"
    );
    ok &= check('d', p.refused("libns_needs.so", &missing));
    let marker = own.and_then(|h| p.value(h, "ns_own_marker"));
    ok &= check(
        'k',
        marker.and_then(|m| match m {
            0 => Ok(()),
            m => Err(format!("own marker {m}, expected 0")),
        }),
    );
    if mode == Mode::Scoped {
        ok &= check('t', p.per_thread());
    }
    ok
}
