// SPDX-License-Identifier: AGPL-3.0-or-later
//! The namespace callbacks of `libatl_native_bridge.so` (linker-namespaces plan LN5, LN6-2). libnativeloader's Android-branch sequence (`native_loader_namespace.cpp` `Create`, `Link`, `Load`) runs through the cdylib's `NativeBridgeItf`, reached as libnativebridge reaches it (`dlopen`, `dlsym`, then `initialize`). The guest closure is staged at its installed paths (xtask `test qemu-linker --callbacks`).
//! Env (unset prints SKIP): ATL_NB_CB_PROVIDER (the host build's `libatl_bionic.so.0.0.0`), ATL_NB_ARCH (guest ISA), ATL_NB_CB_LIB (the cdylib), ATL_NB_CB_APP (`lib/<isa>/` holding libns_own.so, libns_sibling.so, libns_needs.so), ATL_NB_CB_PUBLIC (pinned public.libraries.android.txt), ATL_NB_CB_SDK (the host target SDK), ATL_NB_CB_MODE: `ns` (rows i e n p j o x a d k t), `exempt` (rows n y), `graph` (rows e2 n p j o x a d k t g v, on the generated graph), `default_entry` (red baseline, loads through `loadLibrary`: p o pass, x a d k fail).
//! Expected texts are the pinned linker.cpp formats built in `common`, never read from the bridge. Rows: (i) path classification, (e) exported namespaces NULL, (e2) exported names of the generated graph, (n) create and link, (p) liblog through its trampoline, (j) libnativehelper through the public link, (o) own library and its sibling callable, (x) bare private name denied, (a) its absolute path denied, (d) needs-private denied, (k) its constructor marker clear, (t) two threads fail differently and each reads its own error, (y) exempt list by SDK, (g) `default` isolated, (v) a load through `sphal` by name.

#![allow(
    clippy::print_stdout,
    reason = "a harness-less gate: its row lines are its output"
)]

mod common;

use std::ffi::{CStr, CString, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Barrier;

use atl_native_bridge::NativeBridgeCallbacks;
use common::{load_provider_at, not_accessible, not_found, not_found_needed_by};

/// bionic linker.h `ANDROID_NAMESPACE_TYPE_*`: ISOLATED, ALSO_USED_AS_ANONYMOUS, EXEMPT_LIST_ENABLED.
const ISOLATED: u64 = 1;
const ALSO_USED_AS_ANONYMOUS: u64 = 0x1000_0000;
const EXEMPT_LIST_ENABLED: u64 = 0x0800_0000;
/// The app namespace's name (libnativeloader names them `clns-N`).
const NAMESPACE: &str = "clns-1";
/// native_bridge.h `JNICallType` `kJNICallTypeCriticalNative`: a plain C call, no JNIEnv.
const CRITICAL_NATIVE: u32 = 2;
/// ns_lib.c's values: own = sibling (0x51b1) + 1; the marker stays clear unless the needs-private constructor ran.
const OWN_VALUE: c_int = 0x51b2;
/// The vendor fixture (ns_lib.c NS_SIBLING, staged in the vendor partition's NB lib dir) and its `ns_sibling_value` (row v).
const VENDOR_LIB: &str = "libns_vendor.so";
const VENDOR_VALUE: c_int = 0x51b1;
/// bionic's name of the default namespace as its errors print it (pinned linker.cpp: `g_default_namespace.set_name("(default)")`).
const DEFAULT_NS: &str = "(default)";
/// ANDROID_LOG_ERROR (log.h), set and read back through liblog's minimum priority.
const LOG_PRIORITY: c_int = 6;

type Row = Result<(), String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ns,
    Exempt,
    Default,
    Graph,
}

struct Env {
    provider: PathBuf,
    arch: String,
    lib: PathBuf,
    app: PathBuf,
    public: PathBuf,
    sdk: c_int,
    mode: Mode,
}

fn read_env() -> Result<Option<Env>, String> {
    let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let (Some(provider), Some(arch), Some(lib), Some(app), Some(public), Some(sdk), Some(mode)) = (
        var("ATL_NB_CB_PROVIDER"),
        std::env::var("ATL_NB_ARCH").ok(),
        var("ATL_NB_CB_LIB"),
        var("ATL_NB_CB_APP"),
        var("ATL_NB_CB_PUBLIC"),
        std::env::var("ATL_NB_CB_SDK").ok(),
        std::env::var("ATL_NB_CB_MODE").ok(),
    ) else {
        return Ok(None);
    };
    let mode = match mode.as_str() {
        "ns" => Mode::Ns,
        "exempt" => Mode::Exempt,
        "graph" => Mode::Graph,
        "default_entry" => Mode::Default,
        other => return Err(format!("ATL_NB_CB_MODE={other}: not a mode")),
    };
    let sdk = sdk
        .parse()
        .map_err(|_| format!("ATL_NB_CB_SDK={sdk}: not a number"))?;
    Ok(Some(Env {
        provider,
        arch,
        lib,
        app,
        public,
        sdk,
        mode,
    }))
}

/// The ABI name and the other pointer width's ISA of a guest ISA (AOSP `Build.SUPPORTED_ABIS`, the sibling-width row).
fn abi_pair(isa: &str) -> Result<(&'static str, &'static str), String> {
    match isa {
        "x86_64" => Ok(("x86_64", "x86")),
        "arm64" => Ok(("arm64-v8a", "arm")),
        "arm" => Ok(("armeabi-v7a", "arm64")),
        other => Err(format!("{other}: no ABI row")),
    }
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("a test path has no NUL")
}

fn dl_error() -> String {
    // SAFETY: dlerror has no preconditions; its text is read at once.
    let p = unsafe { libc::dlerror() };
    if p.is_null() {
        return "(no dlerror)".into();
    }
    // SAFETY: a non-NULL dlerror answer is a NUL-terminated text.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// The cdylib's table as libnativebridge reaches it: `dlopen` the library, `dlsym` `NativeBridgeItf`. The library is never closed.
fn table(lib: &Path) -> Result<&'static NativeBridgeCallbacks, String> {
    let c = CString::new(lib.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: dlopen of a NUL-terminated path; the library's constructors are its own.
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if h.is_null() {
        return Err(format!("dlopen {}: {}", lib.display(), dl_error()));
    }
    // SAFETY: dlsym on the live handle; `NativeBridgeItf` is the header's table.
    let p = unsafe { libc::dlsym(h, c"NativeBridgeItf".as_ptr()) };
    if p.is_null() {
        return Err("NativeBridgeItf not exported".into());
    }
    // SAFETY: the static lives as long as the library, which is never unloaded.
    Ok(unsafe { &*p.cast::<NativeBridgeCallbacks>() })
}

/// The host target SDK, set on the bionic provider (the launcher's `android_set_application_target_sdk_version`); the bridge reads it back at guest start.
fn set_host_sdk(provider: *mut c_void, sdk: c_int) -> Result<(), String> {
    // SAFETY: dlsym on the provider's live handle with a NUL-terminated name.
    let f = unsafe {
        libc::dlsym(
            provider,
            c"android_set_application_target_sdk_version".as_ptr(),
        )
    };
    if f.is_null() {
        return Err("provider lacks android_set_application_target_sdk_version".into());
    }
    // SAFETY: the provider's `void android_set_application_target_sdk_version(int)`.
    let set: unsafe extern "C" fn(c_int) = unsafe { std::mem::transmute(f) };
    // SAFETY: as above; no other thread runs yet.
    unsafe { set(sdk) };
    Ok(())
}

/// libnativeloader's calls through the table. Handles are addresses; NULL is 0.
struct Table(&'static NativeBridgeCallbacks);

impl Table {
    fn initialize(&self, isa: &CStr) -> bool {
        // SAFETY: runtime callbacks and private dir NULL (libnativebridge passes its own; the probe has none); the ISA is NUL-terminated.
        unsafe {
            (self.0.initialize.expect("initialize"))(
                std::ptr::null(),
                std::ptr::null(),
                isa.as_ptr(),
            )
        }
    }

    fn is_path_supported(&self, path: &str) -> bool {
        let p = cstr(path);
        // SAFETY: a NUL-terminated path (native_bridge.h).
        unsafe { (self.0.isPathSupported.expect("isPathSupported"))(p.as_ptr()) }
    }

    fn exported(&self, name: &str) -> usize {
        let p = cstr(name);
        // SAFETY: a NUL-terminated name (native_bridge.h).
        unsafe { (self.0.getExportedNamespace.expect("getExportedNamespace"))(p.as_ptr()) as usize }
    }

    fn vendor(&self) -> usize {
        // SAFETY: no arguments (native_bridge.h).
        unsafe { (self.0.getVendorNamespace.expect("getVendorNamespace"))() as usize }
    }

    fn create(
        &self,
        name: &str,
        ld: Option<&str>,
        default: &str,
        ty: u64,
        permitted: &str,
        parent: usize,
    ) -> usize {
        let (name, default, permitted) = (cstr(name), cstr(default), cstr(permitted));
        let ld = ld.map(cstr);
        let ld = ld.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
        // SAFETY: NUL-terminated strings or NULL; the parent is a namespace handle, or NULL = the linker's default namespace.
        unsafe {
            (self.0.createNamespace.expect("createNamespace"))(
                name.as_ptr(),
                ld,
                default.as_ptr(),
                ty,
                permitted.as_ptr(),
                parent as _,
            ) as usize
        }
    }

    fn link(&self, from: usize, to: usize, sonames: &str) -> bool {
        let s = cstr(sonames);
        // SAFETY: handles from `create` (or NULL = the default namespace) and a NUL-terminated list.
        unsafe { (self.0.linkNamespaces.expect("linkNamespaces"))(from as _, to as _, s.as_ptr()) }
    }

    fn load_ext(&self, path: &str, ns: usize) -> usize {
        let p = cstr(path);
        // SAFETY: a NUL-terminated path; the flag is the host's RTLD_NOW (the bridge uses its guest's own).
        unsafe {
            (self.0.loadLibraryExt.expect("loadLibraryExt"))(p.as_ptr(), libc::RTLD_NOW, ns as _)
                as usize
        }
    }

    fn load(&self, path: &str) -> usize {
        let p = cstr(path);
        // SAFETY: a NUL-terminated path.
        unsafe { (self.0.loadLibrary.expect("loadLibrary"))(p.as_ptr(), libc::RTLD_NOW) as usize }
    }

    /// The calling thread's error text (`getError`), copied.
    fn error(&self) -> String {
        // SAFETY: getError has no arguments; its text is copied at once, on this thread.
        let p = unsafe { (self.0.getError.expect("getError"))() };
        if p.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated text (libnativeloader strdups it).
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }

    fn trampoline(&self, handle: usize, name: &str, shorty: &str) -> usize {
        let (n, s) = (cstr(name), cstr(shorty));
        // SAFETY: a handle from loadLibrary/loadLibraryExt, NUL-terminated name and shorty.
        unsafe {
            (self
                .0
                .getTrampolineWithJNICallType
                .expect("getTrampolineWithJNICallType"))(
                handle as *mut c_void,
                n.as_ptr(),
                s.as_ptr(),
                0,
                CRITICAL_NATIVE,
            ) as usize
        }
    }
}

/// How a library is loaded: through a namespace (loadLibraryExt), or the plain route (loadLibrary, the red baseline).
#[derive(Clone, Copy)]
enum Route {
    Plain,
    Scoped(usize),
}

impl Route {
    fn load(self, t: &Table, path: &str) -> usize {
        match self {
            Route::Plain => t.load(path),
            Route::Scoped(ns) => t.load_ext(path, ns),
        }
    }
}

/// Refused with `want` as the error, and no handle.
fn denied(t: &Table, route: Route, path: &str, want: &str) -> Row {
    if route.load(t, path) != 0 {
        return Err(format!("loaded {path}"));
    }
    let got = t.error();
    if got == want {
        Ok(())
    } else {
        Err(format!("error {got:?}, expected {want:?}"))
    }
}

/// (j): libnativehelper, a public library, loads through the public link: the guest closure stages its proxy (LN7-1b). Its bound rows all take a JNIEnv, which this process has none of, so only the load is checked.
fn row_j(t: &Table, route: Route) -> Row {
    if route.load(t, "libnativehelper.so") == 0 {
        return Err(format!("libnativehelper.so: {}", t.error()));
    }
    Ok(())
}

/// `symbol()` of a loaded library: an `int (void)`, called through its trampoline.
fn value(t: &Table, handle: usize, symbol: &str) -> Result<c_int, String> {
    let f = t.trampoline(handle, symbol, "I");
    if f == 0 {
        return Err(format!("{symbol}: no trampoline: {}", t.error()));
    }
    // SAFETY: the trampoline of `int symbol(void)` (a plain call, kJNICallTypeCriticalNative).
    let call: unsafe extern "C" fn() -> c_int = unsafe { std::mem::transmute(f) };
    // SAFETY: as above.
    Ok(unsafe { call() })
}

/// (i): own ABI dir (isa form and the `!/lib/<abi>` form) supported; the sibling-width ABI and "" not.
fn row_i(t: &Table, env: &Env, isa: &str) -> Row {
    let (abi, sibling) = abi_pair(isa)?;
    let app = env.app.display().to_string();
    for p in [
        app,
        format!("app/base.apk!/lib/{abi}"),
        format!("app/lib/{isa}"),
    ] {
        if !t.is_path_supported(&p) {
            return Err(format!("{p}: not supported, expected supported"));
        }
    }
    for p in [format!("app/lib/{sibling}"), String::new()] {
        if t.is_path_supported(&p) {
            return Err(format!("{p:?}: supported, expected not"));
        }
    }
    Ok(())
}

/// (e): system, default and sphal are not exported before ld.config (LN6); no error text either.
fn row_e(t: &Table) -> Row {
    for name in ["system", "default", "sphal"] {
        let ns = t.exported(name);
        if ns != 0 {
            return Err(format!("{name}: namespace {ns:#x}, expected NULL"));
        }
    }
    if t.vendor() != 0 {
        return Err("getVendorNamespace: not NULL".into());
    }
    let err = t.error();
    if !err.is_empty() {
        return Err(format!("error {err:?} after NULL, expected none"));
    }
    Ok(())
}

/// Exported names of the generated `[system]` section (LN6-1 facts: `section/system.cc` `BuildSystemSection`, `namespace/{sphal,rs,productdefault}.cc`): `default`, `sphal`, `rs`, `product` visible. No `system` namespace (libnativeloader's parent is `default`); no VNDK or APEX, so `vndk` and `com_android_art` have none. The last name is no namespace at all.
const EXPORTED: [(&str, bool); 8] = [
    ("default", true),
    ("sphal", true),
    ("rs", true),
    ("product", true),
    ("system", false),
    ("vndk", false),
    ("com_android_art", false),
    ("no_such_namespace", false),
];

/// (e2): the exported names of the generated graph (EXPORTED): a namespace where one is visible, NULL where none is.
fn row_e2(t: &Table) -> Row {
    for (name, visible) in EXPORTED {
        let ns = t.exported(name);
        if (ns != 0) != visible {
            let want = if visible { "a namespace" } else { "NULL" };
            return Err(format!("{name}: namespace {ns:#x}, expected {want}"));
        }
    }
    Ok(())
}

/// libnativeloader's parent (`native_loader_namespace.cpp` `Create`): the exported `system`, else `default`.
fn app_parent(t: &Table) -> usize {
    match t.exported("system") {
        0 => t.exported("default"),
        system => system,
    }
}

/// (n): the isolated app namespace, default search path and permitted path both the app's dir, its parent `parent` (0 = the linker's default namespace); linked with the public list.
fn row_n(t: &Table, app: &Path, ty: u64, sonames: &str, parent: usize) -> Result<usize, String> {
    let app = app.display().to_string();
    let ns = t.create(NAMESPACE, None, &app, ty, &app, parent);
    if ns == 0 {
        return Err(format!("createNamespace {NAMESPACE}: {}", t.error()));
    }
    if !t.link(ns, parent, sonames) {
        return Err(format!("linkNamespaces: {}", t.error()));
    }
    Ok(ns)
}

/// (p): liblog loads through the public link; its minimum priority set and read back through trampolines.
fn row_p(t: &Table, route: Route) -> Row {
    let h = route.load(t, "liblog.so");
    if h == 0 {
        return Err(format!("liblog.so: {}", t.error()));
    }
    let set = t.trampoline(h, "__android_log_set_minimum_priority", "II");
    let get = t.trampoline(h, "__android_log_get_minimum_priority", "I");
    if set == 0 || get == 0 {
        return Err(format!("liblog trampolines {set:#x} {get:#x}"));
    }
    // SAFETY: liblog's `int32_t __android_log_set_minimum_priority(int32_t)`, a plain call.
    let set: unsafe extern "C" fn(c_int) -> c_int = unsafe { std::mem::transmute(set) };
    // SAFETY: as above.
    unsafe { set(LOG_PRIORITY) };
    let get_value = value(t, h, "__android_log_get_minimum_priority")?;
    if get_value != LOG_PRIORITY {
        return Err(format!(
            "minimum priority {get_value}, expected {LOG_PRIORITY}"
        ));
    }
    Ok(())
}

/// (o): the own library by its absolute path (a namespace may load it by path: its directory is its default search path); its sibling resolves through that search path and `ns_own_value` answers.
fn row_o(t: &Table, route: Route, app: &Path) -> (Row, usize) {
    let h = route.load(t, &app.join("libns_own.so").display().to_string());
    if h == 0 {
        return (Err(format!("libns_own.so: {}", t.error())), 0);
    }
    let row = match value(t, h, "ns_own_value") {
        Ok(v) if v == OWN_VALUE => Ok(()),
        Ok(v) => Err(format!("ns_own_value {v:#x}, expected {OWN_VALUE:#x}")),
        Err(e) => Err(e),
    };
    (row, h)
}

/// (k): the needs-private constructor (after d) did not set own's marker.
fn row_k(t: &Table, own: usize) -> Row {
    if own == 0 {
        return Err("libns_own.so not loaded".into());
    }
    match value(t, own, "ns_own_marker")? {
        0 => Ok(()),
        m => Err(format!("own marker {m}, expected 0")),
    }
}

/// (t): two threads fail two different loads before either reads its error; each reads its own.
fn row_t(t: &Table, ns: usize) -> Row {
    let barrier = Barrier::new(2);
    let one = |name: &str| -> Row {
        let h = t.load_ext(name, ns);
        // waited on even after a refusal, so the peer is not left waiting
        barrier.wait();
        if h != 0 {
            return Err(format!("loaded {name}"));
        }
        let got = t.error();
        if got == not_found(name) {
            Ok(())
        } else {
            Err(format!("{name}: error {got:?}"))
        }
    };
    std::thread::scope(|s| {
        let other = s.spawn(|| one("libns_absent_b.so"));
        let mine = one("libns_absent_a.so");
        let other = match other.join() {
            Ok(r) => r,
            Err(_) => Err("the second thread panicked".into()),
        };
        mine.and(other)
    })
}

/// (y): the exempt list applies below SDK 24 only: libcutils loads at 23, is refused at 24.
fn row_y(t: &Table, ns: usize, sdk: c_int) -> Row {
    if sdk < 24 {
        if t.load_ext("libcutils.so", ns) == 0 {
            return Err(format!("libcutils.so: {}", t.error()));
        }
        return Ok(());
    }
    denied(
        t,
        Route::Scoped(ns),
        "libcutils.so",
        &not_found("libcutils.so"),
    )
}

/// (g): `default` is isolated: the vendor library is not found by name there, and its absolute path is not accessible for `default`. The namespace-scoped call: loadLibrary's add_dir would make the directory accessible. Runs before (v) loads the library anywhere.
fn row_g(t: &Table, default: usize, exe: &str, vendor: &str) -> Row {
    let route = Route::Scoped(default);
    denied(t, route, VENDOR_LIB, &not_found(VENDOR_LIB))?;
    denied(t, route, vendor, &not_accessible(vendor, exe, DEFAULT_NS))
}

/// (v): a load through `sphal` by name: the vendor library loads, and its sibling value answers (ns_lib.c NS_SIBLING).
fn row_v(t: &Table) -> Row {
    let sphal = t.vendor();
    if sphal == 0 {
        return Err("getVendorNamespace: NULL, expected sphal".into());
    }
    let h = t.load_ext(VENDOR_LIB, sphal);
    if h == 0 {
        return Err(format!("{VENDOR_LIB}: {}", t.error()));
    }
    match value(t, h, "ns_sibling_value")? {
        VENDOR_VALUE => Ok(()),
        v => Err(format!(
            "ns_sibling_value {v:#x}, expected {VENDOR_VALUE:#x}"
        )),
    }
}

fn check(label: impl std::fmt::Display, row: Row) -> bool {
    match row {
        Ok(()) => {
            println!("nb-callbacks: ({label}) ok");
            true
        }
        Err(why) => {
            println!("nb-callbacks: ({label}) FAIL {why}");
            false
        }
    }
}

/// A row that yields a value: the check's verdict and the value (0 when it failed).
fn checked<T: Default>(label: impl std::fmt::Display, r: Result<T, String>) -> (bool, T) {
    match r {
        Ok(v) => (check(label, Ok(())), v),
        Err(e) => (check(label, Err(e)), T::default()),
    }
}

/// The paths the expectations name: the guest's closure as installed (the requester is the guest main executable, the private library its `libcutils.so`).
struct Paths {
    exe: String,
    cutils: PathBuf,
    needs: PathBuf,
    /// The vendor fixture's installed path (graph mode; not canonical, the stage has no links).
    vendor: String,
}

/// The installed paths of guest `isa` (atl-android-paths, as the cdylib's `Config::installed` takes them). This process's own engine state is not the cdylib's, so the ISA decides here.
fn paths(app: &Path, isa: &str) -> Result<Paths, String> {
    // arches.toml: arm is the 32-bit guest, the others 64-bit
    let bits = if isa == "arm" { 32 } else { 64 };
    let real = |p: PathBuf| -> Result<PathBuf, String> {
        p.canonicalize()
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    let (_, exe) = atl_android_paths::native_bridge_exes(bits);
    let exe = real(PathBuf::from(atl_android_paths::native_bridge_bin(isa)).join(exe))?;
    let lib = PathBuf::from(atl_android_paths::native_bridge_lib(isa, bits));
    let cutils = real(lib.join("libcutils.so"))?;
    let needs = real(app.join("libns_needs.so"))?;
    let vendor = format!(
        "{}/{VENDOR_LIB}",
        atl_android_paths::native_bridge_lib_in(atl_android_paths::VENDOR, isa, bits)
    );
    Ok(Paths {
        exe: exe.display().to_string(),
        cutils,
        needs,
        vendor,
    })
}

fn sonames(public: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(public).map_err(|e| format!("{}: {e}", public.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect::<Vec<_>>()
        .join(":"))
}

fn run(env: &Env) -> Result<bool, String> {
    let provider = load_provider_at(&env.provider)?;
    set_host_sdk(provider, env.sdk)?;
    let t = Table(table(&env.lib)?);
    let isa = env.arch.as_str();
    if !t.initialize(&cstr(isa)) {
        return Err(format!("initialize refused {isa}"));
    }
    // the host's own ISA is the identity engine, any other one QEMU (the harness's route line)
    let route = if isa == std::env::consts::ARCH {
        "identity"
    } else {
        "qemu"
    };
    println!("nb-callbacks: route {route} {isa}");
    let p = paths(&env.app, isa)?;
    let public = sonames(&env.public)?;
    let ok = match env.mode {
        Mode::Ns => ns_rows(&t, env, isa, &p, &public),
        Mode::Exempt => exempt_rows(&t, env, &public),
        Mode::Graph => graph_rows(&t, env, &p, &public),
        Mode::Default => default_rows(&t, env, &p),
    };
    Ok(ok)
}

fn ns_rows(t: &Table, env: &Env, isa: &str, p: &Paths, public: &str) -> bool {
    let mut ok = check('i', row_i(t, env, isa));
    ok &= check('e', row_e(t));
    ok &= app_rows(t, env, p, public, 0);
    ok
}

/// The app namespace's rows, shared by `ns` and `graph`: (n) create and link under `parent` (0 = the linker's default), then (p) (j) (o) (x) (a) (d) (k) (t).
fn app_rows(t: &Table, env: &Env, p: &Paths, public: &str, parent: usize) -> bool {
    let (n, ns) = checked(
        'n',
        row_n(
            t,
            &env.app,
            ISOLATED | ALSO_USED_AS_ANONYMOUS,
            public,
            parent,
        ),
    );
    let mut ok = n;
    let route = Route::Scoped(ns);
    ok &= check('p', row_p(t, route));
    ok &= check('j', row_j(t, route));
    let (o, own) = row_o(t, route, &env.app);
    ok &= check('o', o);
    ok &= check(
        'x',
        denied(t, route, "libcutils.so", &not_found("libcutils.so")),
    );
    let cutils = p.cutils.display().to_string();
    let a_want = not_accessible(&cutils, &p.exe, NAMESPACE);
    ok &= check('a', denied(t, route, &cutils, &a_want));
    let needs = p.needs.display().to_string();
    let d_want = not_found_needed_by("libcutils.so", &needs, NAMESPACE);
    ok &= check('d', denied(t, route, &needs, &d_want));
    ok &= check('k', row_k(t, own));
    ok &= check('t', row_t(t, ns));
    ok
}

fn exempt_rows(t: &Table, env: &Env, public: &str) -> bool {
    let ty = ISOLATED | ALSO_USED_AS_ANONYMOUS | EXEMPT_LIST_ENABLED;
    let (n, ns) = checked('n', row_n(t, &env.app, ty, public, 0));
    n & check('y', row_y(t, ns, env.sdk))
}

/// Mode `graph` (LN6-2): the exported names, the app namespace under the generated graph's parent, then (g) and (v). (g) must run before anything loads the vendor library.
fn graph_rows(t: &Table, env: &Env, p: &Paths, public: &str) -> bool {
    let mut ok = check("e2", row_e2(t));
    ok &= app_rows(t, env, p, public, app_parent(t));
    let default = t.exported("default");
    ok &= check("g", row_g(t, default, &p.exe, &p.vendor));
    ok &= check("v", row_v(t));
    ok
}

/// The red baseline: the same fixtures through `loadLibrary`, the default namespace: p and o load, x a d k load too (their own failures).
fn default_rows(t: &Table, env: &Env, p: &Paths) -> bool {
    let route = Route::Plain;
    let mut ok = check('p', row_p(t, route));
    let (o, own) = row_o(t, route, &env.app);
    ok &= check('o', o);
    ok &= check(
        'x',
        denied(t, route, "libcutils.so", &not_found("libcutils.so")),
    );
    let cutils = p.cutils.display().to_string();
    let a_want = not_accessible(&cutils, &p.exe, NAMESPACE);
    ok &= check('a', denied(t, route, &cutils, &a_want));
    let needs = p.needs.display().to_string();
    let d_want = not_found_needed_by("libcutils.so", &needs, NAMESPACE);
    ok &= check('d', denied(t, route, &needs, &d_want));
    ok &= check('k', row_k(t, own));
    ok
}

fn main() -> ExitCode {
    let env = match read_env() {
        Ok(Some(env)) => env,
        Ok(None) => {
            println!("nb-callbacks: SKIP (ATL_NB, ATL_NB_ARCH or ATL_NB_CB_* unset)");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            println!("nb-callbacks: FAIL {e}");
            return ExitCode::FAILURE;
        }
    };
    match run(&env) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            println!("nb-callbacks: FAIL setup: {e}");
            ExitCode::FAILURE
        }
    }
}
