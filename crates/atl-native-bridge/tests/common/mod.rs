// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared by the spike gates g1-g4: the host probe, the native-bridge build env, guest start.
//! Env (stages needing them print SKIP without): `ATL_NB=<out>/nb/x86_64`, `ATL_NB_LIBCXX=<out>/app/root/system/lib64/x86_64` (the guest lib dir `xtask test app` stages, atld_run.rs `with_native_bridge_guest`: the platform `libc++.so` -- no `nb:` goal, pass 2 of `xtask native --native-bridge x86_64` builds it, runtimes.rs `shared_libcxx` -- plus liblog and the GL/NDK proxies g2's test lib needs; libc++'s own build dir alone fails g2 on liblog.so), g2 also `ATL_NB_TESTLIB=<dir of the NDK-built libatl-jni-test.so>:<NDK sysroot usr/lib/x86_64-linux-android>` (a path list).
#![allow(dead_code, reason = "each gate uses a subset")]

use std::path::{Path, PathBuf};

#[cfg(atl_nb_identity)]
use atl_native_bridge::engine::identity;
use atl_native_bridge::engine::{Config, Guest, active, dlfcn::Dlfcn, image::Image};

/// The guest linker's `RTLD_NOW` for the active engine's pointer width (engine/dlfcn.rs), the flag the product's loader passes.
pub fn rtld_now() -> usize {
    Dlfcn::for_bits(active().guest_pointer_bits()).rtld_now
}

/// Host-side probe. Errors are static: on a guest thread pointer an allocation would itself crash.
pub fn probe(self0: libc::pthread_t) -> Result<(), &'static str> {
    // SAFETY: pthread_self has no preconditions.
    if unsafe { libc::pthread_self() } != self0 {
        return Err("pthread_self changed: the host thread pointer was not restored");
    }
    // SAFETY: this thread's errno slot.
    unsafe { *libc::__errno_location() = 4242 };
    // SAFETY: as above.
    if unsafe { *libc::__errno_location() } != 4242 {
        return Err("errno did not round-trip");
    }
    // SAFETY: plain malloc/free of a fresh block.
    unsafe {
        let p = libc::malloc(4096) as *mut u8;
        if p.is_null() {
            return Err("malloc failed");
        }
        p.write_bytes(0xa5, 4096);
        libc::free(p.cast());
    }
    let mut buf = [0u8; 32];
    // SAFETY: buf is 32 bytes, the format takes one int.
    let n = unsafe { libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), c"g %d".as_ptr(), 7) };
    if n != 3 || &buf[..3] != b"g 7" {
        return Err("snprintf wrong");
    }
    // stdio's lock and buffer live behind glibc TLS too
    // SAFETY: format without conversions.
    if unsafe { libc::printf(c"probe: host printf ok\n".as_ptr()) } < 0 {
        return Err("printf failed");
    }
    Ok(())
}

/// This thread's pthread handle.
pub fn self0() -> libc::pthread_t {
    // SAFETY: no preconditions.
    unsafe { libc::pthread_self() }
}

pub fn need(img: &Image, name: &str) -> Result<usize, String> {
    img.symbol(name)
        .ok_or_else(|| format!("linker64 lacks {name}"))
}

/// The native-bridge build named by the env, or None (the stage skips).
pub struct Nb {
    pub nb: PathBuf,
    pub libcxx: PathBuf,
    /// What an APK's `lib/<abi>/` holds: the test lib dir and the NDK's `libc++_shared.so` dir (an NDK app ships its own; the guest's platform `libc++.so` has another soname).
    pub testlib: Vec<PathBuf>,
}

pub fn nb_env() -> Option<Nb> {
    let nb = std::env::var_os("ATL_NB")?;
    let libcxx = std::env::var_os("ATL_NB_LIBCXX")?;
    Some(Nb {
        nb: nb.into(),
        libcxx: libcxx.into(),
        testlib: std::env::var_os("ATL_NB_TESTLIB")
            .map(|v| std::env::split_paths(&v).collect())
            .unwrap_or_default(),
    })
}

/// The bionic provider every ART process has loaded (`libatl_bionic`): the engine binds the guest's property and abort-message stubs to it by name (engine/vdso.rs `PROVIDER`). xtask builds it next to the native-bridge output: `<out>/nb/<arch>` -> `<out>/crates/atl-bionic/lib`. The handle: the host symbols the probes call (`android_set_application_target_sdk_version`) are dlsym'd on it.
pub fn load_provider(nb: &Path) -> Result<*mut std::ffi::c_void, String> {
    let lib = nb
        .ancestors()
        .nth(2)
        .ok_or("ATL_NB is not <out>/nb/<arch>")?
        .join("crates/atl-bionic/lib/libatl_bionic.so.0.0.0");
    load_provider_at(&lib)
}

/// The provider at `lib` (`libatl_bionic.so.0.0.0` of the host build), RTLD_GLOBAL; the handle. A foreign ISA's graph dir holds no provider: the host build's does.
pub fn load_provider_at(lib: &Path) -> Result<*mut std::ffi::c_void, String> {
    let path =
        std::ffi::CString::new(lib.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: dlopen of a NUL-terminated path; its constructors are the provider's own.
    let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if h.is_null() {
        return Err(format!("dlopen {}: failed", lib.display()));
    }
    Ok(h)
}

/// The pinned bionic linker's text for a bare name it cannot find (linker.cpp `load_library`).
pub fn not_found(name: &str) -> String {
    format!("dlopen failed: library \"{name}\" not found")
}

/// The pinned text for a library the namespace may not see (linker.cpp `find_library`): `requester` is the realpath of the library or executable that asked.
pub fn not_accessible(name: &str, requester: &str, ns: &str) -> String {
    format!(
        "dlopen failed: library \"{name}\" needed or dlopened by \"{requester}\" is not accessible for the namespace \"{ns}\""
    )
}

/// The pinned text for a DT_NEEDED entry the namespace cannot find (linker.cpp `load_library`, `needed by`): `requester` is the realpath of the needing library.
pub fn not_found_needed_by(name: &str, requester: &str, ns: &str) -> String {
    format!("dlopen failed: library \"{name}\" not found: needed by {requester} in namespace {ns}")
}

/// Loads the provider and starts the guest (linker init through the crossing); the test lib dir, if any, joins the guest search path.
pub fn start(env: &Nb) -> Result<Guest, String> {
    let nb = &env.nb;
    let mut library_path = vec![
        nb.join("libnative_bridge_guest_libc"),
        nb.join("libm"),
        nb.join("libdl"),
        nb.join("ld-android"),
        env.libcxx.clone(),
    ];
    library_path.extend(env.testlib.clone());
    let cfg = Config {
        linker: nb.join("native_bridge_guest_linker/linker64"),
        vdso: nb.join("libnative_bridge_vdso/libnative_bridge_vdso.so"),
        exe: nb.join("native_bridge_guest_app_process/app_process64"),
        library_path,
    };
    load_provider(nb)?;
    Guest::start(&cfg)
}

/// The guest linker's last error text.
pub fn dlerror(g: &mut Guest) -> String {
    let Ok(f) = need(&g.linker, "__dl___loader_dlerror") else {
        return "(no __loader_dlerror)".into();
    };
    // SAFETY: char* __loader_dlerror(void); NULL or a NUL-terminated text in the guest's TLS buffer.
    let p = unsafe { g.call(f, 0, 0, 0) };
    if p == 0 {
        return "(no error)".into();
    }
    // SAFETY: as above.
    unsafe { std::ffi::CStr::from_ptr(p as *const std::ffi::c_char) }
        .to_string_lossy()
        .into_owned()
}

/// The host FS is this thread's again (`host` read before the crossing) and the probe passes; puts it back on failure so the next stage runs.
#[cfg(atl_nb_identity)]
pub fn host_intact(
    g: &Guest,
    self0: libc::pthread_t,
    host: usize,
    after: &str,
) -> Result<(), String> {
    let fs = identity::fs_base();
    if fs != host {
        g.force_host_fs();
        return Err(format!("after {after}: FS {fs:#x}, host {host:#x}"));
    }
    probe(self0).map_err(|e| format!("after {after}: {e}"))
}

/// One gate's verdict, streamed: a failed stage is printed when it ends, so a later stage's crash cannot hide it. The caller runs each stage and passes its result to `stage` before the next one starts.
pub struct Verdict {
    gate: &'static str,
    failed: bool,
}

impl Verdict {
    pub fn new(gate: &'static str) -> Self {
        Self {
            gate,
            failed: false,
        }
    }

    /// Records a stage's result; None is a skipped stage (the stage reported its own skip).
    #[allow(
        clippy::print_stderr,
        reason = "a harness-less gate: a failed stage is printed as it ends"
    )]
    pub fn stage(&mut self, result: Option<Result<(), String>>) {
        if let Some(Err(e)) = result {
            eprintln!("{}: FAILED: {e}", self.gate);
            self.failed = true;
        }
    }

    /// Prints the gate's `ok` line when no stage failed; returns the exit code.
    pub fn finish(self) -> std::process::ExitCode {
        if self.failed {
            return std::process::ExitCode::FAILURE;
        }
        println!("{}: ok", self.gate);
        std::process::ExitCode::SUCCESS
    }
}
