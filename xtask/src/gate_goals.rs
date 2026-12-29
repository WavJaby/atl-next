// SPDX-License-Identifier: AGPL-3.0-or-later
//! The native goals each runtime gate reads, declared once here by gate name in [`GATES`] (the gates themselves live in xtask-harness; `native --for` must not link them).
//! `xtask native --for <gate>[,<gate>]` builds their union; a gate's [`crate::build_state::gate_out`] refuses a build dir whose record lacks one (built-from state + goals, build_state.rs),
//! naming the missing goals and the `--for` command, so no gate discovers a missing input mid-run. The native-bridge guest is part of the same record (`nb:` goals), so stale `<out>/nb` is refused the same way; a foreign guest's `nb:` goals are checked in its own graph dir (`build_state::foreign_out`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, bail};

/// `--for` value meaning every gate in [`GATES`].
pub const ALL: &str = "all-gates";

/// Native goals: host modules, native-bridge (`nb:`) modules built for the host's own arch (the identity engine's guest, atld_run.rs `with_native_bridge_guest`), and the Codec2 store's libraries (`store`, a symbolic group: [`of`] and [`union`] expand it to names from the store source, codec2_store.rs).
#[derive(Default, Debug, Clone, PartialEq)]
pub struct Goals {
    pub host: BTreeSet<String>,
    pub nb: BTreeSet<String>,
    /// Unexpanded until [`resolve`] adds [`crate::codec2_store::libraries`] to `host` and clears it.
    pub store: bool,
    /// Unexpanded until [`resolve`] adds [`crate::host_art::public_library_modules`] to `host` and clears it.
    pub public: bool,
}

impl Goals {
    pub fn host(names: &[&str]) -> Goals {
        Goals {
            host: names.iter().map(|s| s.to_string()).collect(),
            ..Goals::default()
        }
    }

    pub fn nb(names: &[&str]) -> Goals {
        Goals {
            nb: names.iter().map(|s| s.to_string()).collect(),
            ..Goals::default()
        }
    }

    /// The Codec2 store's libraries: the list its constructor dlopens (codec2_store.rs), so every process that can decode builds them.
    pub fn codec_store() -> Goals {
        Goals {
            store: true,
            ..Goals::default()
        }
    }

    /// The public list's libraries (host_art `public_library_modules`): what ART preloads from the staged root.
    pub fn public_libraries() -> Goals {
        Goals {
            public: true,
            ..Goals::default()
        }
    }

    pub fn with(mut self, other: Goals) -> Goals {
        self.host.extend(other.host);
        self.nb.extend(other.nb);
        self.store |= other.store;
        self.public |= other.public;
        self
    }

    /// As the build record names them: `<module>` and `nb:<arch>:<module>`.
    pub fn recorded(&self, host_arch: &str) -> BTreeSet<String> {
        let mut r = self.host.clone();
        r.extend(self.nb.iter().map(|m| nb_key(host_arch, m)));
        r
    }

    /// As the converter's argument file names them (native.rs `CONVERTER_ARGS`): `<module>`, then `nb:<module>`.
    pub fn converter(&self) -> Vec<String> {
        self.host
            .iter()
            .cloned()
            .chain(
                self.nb
                    .iter()
                    .map(|m| format!("{}{m}", crate::native::NB_GOAL)),
            )
            .collect()
    }
}

/// Every gate's goals (`native --for all-gates`), as the converter's argument file names them: the set a build dir's graph must cover for keepset to read it (keepset.rs).
pub fn all_converter(root: &Path) -> Result<BTreeSet<String>> {
    Ok(union(root, &[ALL.to_owned()])?
        .converter()
        .into_iter()
        .collect())
}

/// The record's name of nb goal `module` built with `--native-bridge <arch>`.
pub fn nb_key(arch: &str, module: &str) -> String {
    format!("nb:{arch}:{module}")
}

/// AOSP Loader.cpp `load_wrapper`'s libraries: the GL fronts the converter builds; what atld_run's `with_gl_driver` places and the `gl-proxies` check reads.
pub const GL_FRONTS: [&str; 4] = ["libEGL", "libGLESv1_CM", "libGLESv2", "libGLESv3"];
/// ANGLE's three libraries: AOSP's Loader dlopens them by name in the default namespace when an app's GL selection is ANGLE (Loader.cpp `load_angle`), so they are placed beside the fronts.
pub const ANGLE_FRONTS: [&str; 3] = ["libEGL_angle", "libGLESv1_CM_angle", "libGLESv2_angle"];
/// The extractor plugins atld_run's `platform_rows` places: every atld run reads them, so [`runtime`] builds them. libmp4extractor is the MP4/M4A container
/// (AOSP media/module/extractors/mp4); the decoders its tracks need are separate goals.
pub const EXTRACTOR_PLUGINS: [&str; 3] = ["liboggextractor", "libwavextractor", "libmp4extractor"];
/// Framework JNI libraries an app loads by name (`System.loadLibrary`): libsoundpool (SoundPool.java:119) and libmedia_jni (MediaPlayer.java:623), built as AOSP's source as-is. Their closures build with them; stage_art links every built `device/<module>/*.so` into the ART lib dir, which atld's LD_LIBRARY_PATH names, so no placement row is needed.
pub const FRAMEWORK_JNI: [&str; 2] = ["libsoundpool", "libmedia_jni"];
/// NDK libraries implemented by AOSP's own source as-is on the host: libOpenSLES and libOpenMAXAL (frameworks/wilhelm, one libwilhelm behind both), libvulkan (frameworks/native/vulkan/libvulkan: the loader over the stub HAL, no driver, so no device) and libaaudio (frameworks/av/media/libaaudio, legacy AudioStreamTrack path), all over libaudioclient. Staged like [`FRAMEWORK_JNI`]: stage_art links every built `device/<module>/*.so` into the ART lib dir, so an app's `DT_NEEDED libOpenSLES.so` resolves there.
pub const NDK_FRONTS: [&str; 4] = ["libOpenSLES", "libOpenMAXAL", "libvulkan", "libaaudio"];
/// The platform shared libraries a package may `<uses-library>`: the `java_sdk_library`s of the pinned tree that AOSP's phone product installs (build/make/target/product base_system.mk, media_system.mk, generic_system.mk), by implementation module. atld_run's `platform_rows` places each jar and permission file.
pub const PLATFORM_LIBRARIES: [&str; 10] = [
    "android.test.base.impl",
    "android.test.mock.impl",
    "android.test.runner.impl",
    "com.android.future.usb.accessory.impl",
    "com.android.location.provider.impl",
    "com.android.media.remotedisplay.impl",
    "com.android.mediadrm.signer.impl",
    "com.android.nfc_extras.impl",
    "javax.obex.impl",
    "org.apache.http.legacy.impl",
];
/// The native-bridge guest's linker and main executable (NBS modules; `app_process64` = argv[1] of the guest linker, atl-native-bridge engine/mod.rs).
pub const NB_LINKER: &str = "native_bridge_guest_linker";
pub const NB_EXE: &str = "native_bridge_guest_app_process";
/// The guest libraries `app_process64`'s closure needs (its and their `DT_NEEDED`), by module: NBS's guest libc and linker helpers, AOSP's guest libcutils / libutils / liblog (NBS `NATIVE_BRIDGE_ORIG_GUEST_LIBS`), the GL / window proxies (`libnative_bridge_guest_*`, installed under their stems) that route GL calls to the host fronts (GS2), AOSP's guest zlib and libstdc++ (C12: DT_NEEDED of the legacy fixture, not of app_process), and the NDK proxies libandroid, libandroid_runtime, libjnigraphics (C3: DT_NEEDED of the fixtures' asset and bitmap calls) and libmediandk (G6b: DT_NEEDED of every Unity libunity.so), the libOpenMAXAL proxy (a public library WeChat's libwxaudio.so NEEDs), the libvulkan proxy (a public library every arm64 app that links Vulkan NEEDs: YouTube dies in onCreate without it), the audio proxies libOpenSLES and libaaudio (Unity FMOD dlopens libaaudio first and fails init without it), the libnativehelper proxy (LN7-1b: a public library, its NDK `AFileDescriptor_*` bound to the ART root's host libnativehelper), and the vdso. libc++.so comes from the runtimes build (runtimes.rs `shared_libcxx`). Installed file names: atld_run `nb_lib_file`.
pub const NB_GUEST_LIBS: [&str; 27] = [
    "libnative_bridge_guest_libc",
    "libm",
    "libdl",
    "ld-android",
    "liblog",
    "libbase",
    "libvndksupport",
    "libdl_android",
    "libcutils",
    "libutils",
    "libz",
    "libstdc++",
    "libnative_bridge_guest_libEGL",
    "libnative_bridge_guest_libGLESv1_CM",
    "libnative_bridge_guest_libGLESv2",
    "libnative_bridge_guest_libGLESv3",
    "libnative_bridge_guest_libnativewindow",
    "libnative_bridge_guest_libandroid",
    "libnative_bridge_guest_libandroid_runtime",
    "libnative_bridge_guest_libjnigraphics",
    "libnative_bridge_guest_libOpenSLES",
    "libnative_bridge_guest_libOpenMAXAL",
    "libnative_bridge_guest_libvulkan",
    "libnative_bridge_guest_libaaudio",
    "libnative_bridge_guest_libmediandk",
    "libnative_bridge_guest_libnativehelper",
    "libnative_bridge_vdso",
];

/// AOSP's apksigner (tools/apksig, with conscrypt-unbundled): xtask-harness `ApkTools` signs every fixture APK it builds, since the installer verifies signatures as AOSP's install path does
/// (ParsingPackageUtils.getSigningDetails) and refuses an unsigned APK. Every gate that builds an APK through ApkTools (atld runs, binder's and the installer's fixtures, gles2-fixture) reads it.
pub const APK_SIGNER: &str = "apksigner";

/// What every atld run (atld_run `Runtime`) reads: ART and its boot jars' JNI libraries, servicemanager, the compiled sepolicy's files, framework-res, AOSP's SettingsProvider (placed in /system/priv-app by every run), AOSP's Provision (placed in /system_ext/priv-app by every run), the WebView
/// provider `webview` (repo `java/webview-provider`, placed in /product by every run), the billing-unavailable responder `Vending` (repo `java/vending`, placed when a run asks: run-apk's default), the converter crates the service packages link (packages.rs), and the Codec2 store's libraries (codec2_store.rs: its constructor dlopens each one in every app process that decodes).
pub fn runtime() -> Goals {
    Goals::host(&[
        "servicemanager",
        "framework-res",
        "SettingsProvider",
        "Provision",
        "webview",
        "Vending",
        "platform-bootclasspath",
        // atld's zygote boots from the boot image (atld_run `Runtime::new` -> host_art.rs `use_boot_image`)
        "dex2oat",
        "profman",
        // with those two, what atl-artd starts (host_art.rs ART_PROGRAMS)
        "art_exec",
        // the APEX jars' JNI libraries (libframework-connectivity-tiramisu-jni: TrafficStats' static init aborts ZygoteInit without it)
        "platform-bootclasspath-jni",
        "libart",
        "libnativehelper",
        "libjavacore",
        "libopenjdk",
        "libicu_jni",
        "libandroid_runtime",
        "libandroid",
        "libjnigraphics",
        "libsigchain",
        "libbinder",
        "libutils",
        "libinput",
        "libbinder_rs",
        "libatl_parcelables",
        "atl-aidl-stubs-rust",
        "libgui_aidl_types_rs",
        "librustutils",
        APK_SIGNER,
        // AOSP's default health HAL (hardware/interfaces/health/aidl/default) atld starts in every run, and its Rust backend the battery service calls (atl-services battery.rs)
        "android.hardware.health-service.example",
        "android.hardware.health-V4-rust",
        // the compiled policy's context files and service access table: every run places them in /system/etc/selinux (atld picks each spawn's context from plat_seapp_contexts)
        crate::native::SEPOLICY_GOAL,
        // the flag storage every run places in /metadata/aconfig (atld_run `aconfig_storage_rows`)
        crate::native::ACONFIG_STORAGE_GOAL,
        // the compat change lists every run places in /system/etc/compatconfig (atld_run `compat_config_rows`): the services refuse to start without them
        crate::native::COMPAT_CONFIG_GOAL,
    ])
    .with(Goals::host(&EXTRACTOR_PLUGINS))
    .with(Goals::host(&PLATFORM_LIBRARIES))
    .with(Goals::host(&FRAMEWORK_JNI))
    .with(Goals::host(&NDK_FRONTS))
    .with(Goals::codec_store())
    // the host ISA's guest every run places (atld_run `Runtime::new`): app classloaders are bridged, so app code meets the guest linker
    .with(nb_guest())
}

/// atld_run `with_gralloc` + `with_gl_driver`: the allocator HAL's AIDL crate and the GL fronts.
pub fn gralloc() -> Goals {
    Goals::host(&GL_FRONTS)
        .with(Goals::host(&ANGLE_FRONTS))
        .with(Goals::host(&[
            "android.hardware.graphics.allocator-V2-rust",
        ]))
}

/// atld_run `nb_guest_rows`: the guest linker, app_process and [`NB_GUEST_LIBS`], plus the host side that loads them; and the guest linker's generated platform graph.
pub fn nb_guest() -> Goals {
    let mut nb = vec![NB_LINKER, NB_EXE, crate::native::LINKERCONFIG_GOAL];
    nb.extend(NB_GUEST_LIBS);
    Goals::nb(&nb)
        .with(Goals::host(&["libnativeloader", "libnativebridge"]))
        .with(Goals::host(&NDK_PROXIED))
}

/// `xtask test app` (and run-apk, audio-app, drive): atl-audio-bridge (the server's mixer, game audio A2) links AudioMixerBase's library and the utilities its gain conversion uses; the launcher builds it in every app run.
fn app() -> Goals {
    runtime().with(gralloc()).with(Goals::host(&[
        "libaudioprocessing_base",
        "libaudioutils",
        // its generated sources are compiled into the app fixture (app.rs FLAGS_SRCJAR)
        "configinfra_framework_flags_java_exported_lib",
    ]))
}

fn runtime_gralloc() -> Goals {
    runtime().with(gralloc())
}

/// The services stage installs its fixture through the real installer first (installer.rs `install_fixture`), so binder also reads what the installer gate does: host ART.
fn binder() -> Goals {
    Goals::host(&[
        "servicemanager",
        "service",
        "cmd",
        "atl-aidl-stubs-rust",
        "libbinder_rs",
        "libatl_parcelables",
        APK_SIGNER,
    ])
    .with(Goals::host(&HOST_ART))
}

/// Host ART with the boot classpath and its JNI libraries: what nb-isa runs, and native-load's base.
/// libandroid: host_art.rs `stage_art` refuses to stage an ART root without it (libhwui dlopens it by name), so every HostArt gate needs it.
const HOST_ART: [&str; 9] = [
    "platform-bootclasspath",
    "libart",
    "libnativehelper",
    "libjavacore",
    "libopenjdk",
    "libicu_jni",
    "libandroid_runtime",
    "libandroid",
    "libsigchain",
];

fn native_load() -> Goals {
    Goals::host(&HOST_ART)
        .with(Goals::host(&EXTRACTOR_PLUGINS))
        .with(Goals::host(&PLATFORM_LIBRARIES))
        .with(Goals::host(&[
            "servicemanager",
            "service",
            "libcodec2_aidl_noisurface",
            "libresourcemanagerservice",
            "libmedia_jni",
        ]))
        .with(Goals::codec_store())
}

/// atld_run `with_keystore`: keystore2 and AOSP's Rust software KeyMint HAL (hardware/interfaces/security/keymint/aidl/default), built as-is but for patches/aosp/{system/security,hardware/interfaces}.
fn keystore_daemons() -> Goals {
    Goals::host(&[
        "keystore2",
        "android.hardware.security.keymint-service.nonsecure",
    ])
}

/// What `am instrument` runs need (gate cts builds its rows' APKs itself).
fn instrument() -> Goals {
    runtime().with(Goals::host(&["am"]))
}

/// The converter-built test APK the instrument gate runs beside its own fixture (xtask-harness instrument.rs, case `libcore`): an `android_test` of libcore, 79 ninja edges.
pub const INSTRUMENT_CONVERTER_APK: &str = "libcore-sdk-current-test";

fn instrument_gate() -> Goals {
    instrument().with(Goals::host(&[INSTRUMENT_CONVERTER_APK]))
}

/// The NDK libraries with guest proxies (C3): the NativeBridge core loads their host side from SYSTEM_LIB (bindings.rs `Host::System`), atld_run places it there, and the `gl-proxies` step checks them beside the GL fronts.
pub const NDK_PROXIED: [&str; 7] = [
    "libandroid",
    "libjnigraphics",
    "libmediandk",
    "libOpenSLES",
    "libOpenMAXAL",
    "libvulkan",
    "libaaudio",
];

/// What the `gl-proxies` step checks: GL fronts then [`NDK_PROXIED`], each a host library at atld_run `gl_front`.
pub fn gl_proxied() -> Vec<&'static str> {
    GL_FRONTS.iter().copied().chain(NDK_PROXIED).collect()
}

/// The checked libraries and their guest proxies (`libnative_bridge_guest_<lib>`).
fn gl_proxies() -> Goals {
    let libs = gl_proxied();
    let proxies: Vec<String> = libs
        .iter()
        .map(|f| format!("libnative_bridge_guest_{f}"))
        .collect();
    let proxies: Vec<&str> = proxies.iter().map(String::as_str).collect();
    Goals::host(&libs).with(Goals::nb(&proxies))
}

/// AOSP adbd (device variant) and what `adb shell` runs: a product component (off by default), so the install tree's build holds it.
fn adbd() -> Goals {
    Goals::host(&["adbd", "sh", "toolbox", "service", "cmd", "dumpsys"])
}

/// A gate's goals.
type GoalsOf = fn() -> Goals;

/// Every gate that reads a native out dir: `xtask test <name>`, `xtask run-apk`, and the `xtask check` steps that read built files. Declared here, not in the gates' own modules: `xtask native --for` (bootstrap) reads them, and the gates live in xtask-harness.
pub const GATES: &[(&str, GoalsOf)] = &[
    // adbd's goals and AOSP's `adb` client (cc_binary_host: its host variant, ccGoalSide)
    ("adb", || adbd().with(Goals::host(&["adb"]))),
    ("app", app),
    ("audio-app", app),
    ("binder", binder),
    ("broadcast", runtime),
    ("provider", runtime),
    ("priority", app),
    // row signature (system_scan.rs signature_arm): the platform-role fixture and the testkey control; row setup-wizard: GL for Provision's window
    ("system-scan", || {
        runtime_gralloc().with(Goals::host(&["AtlPlatformFixture", "AtlSigningFixture"]))
    }),
    ("billing", runtime),
    ("signing-lineage", runtime),
    // its fixture draws with GLES
    ("shader-cache", runtime_gralloc),
    // its Activity has a window view
    ("translation-cost", runtime_gralloc),
    // no window; a `--fixture-arch` caller's guest is its own graph (build_state `foreign_out`)
    ("foreign-lib", runtime),
    // its fixture draws with ANativeWindow_lock
    ("native-activity", runtime_gralloc),
    // the WebView's activity renders through hwui
    ("host-proxy", runtime_gralloc),
    // the same, through a WebView
    ("block-ads", runtime_gralloc),
    ("composer", runtime_gralloc),
    ("compositor", || {
        Goals::host(&["servicemanager", "service", "libgui"]).with(native_load())
    }),
    ("drive", app),
    // every CTS run starts keystore2 + the KeyMint HAL, as every device runs them
    ("cts", || instrument().with(keystore_daemons())),
    ("gl", runtime_gralloc),
    ("es1-angle", runtime_gralloc),
    ("gl-dispatch", || Goals::host(&["libEGL", "libGLESv2"])),
    ("gl-proxies", gl_proxies),
    ("gles2-fixture", || Goals::host(&[APK_SIGNER])),
    ("gralloc", || {
        Goals::host(&[
            "servicemanager",
            "service",
            "libnativewindow",
            "libui",
            "android.hardware.graphics.allocator-V2-rust",
        ])
    }),
    // ApkAssets and the parse classes: libandroid_runtime and framework.jar, both in HOST_ART
    ("installer", || {
        Goals::host(&HOST_ART).with(Goals::host(&[APK_SIGNER]))
    }),
    // the app stage's process initialises EGL (keystore.rs): the gralloc runtime
    ("keystore", || runtime_gralloc().with(keystore_daemons())),
    ("instrument", instrument_gate),
    ("native-load", native_load),
    ("nb-isa", || Goals::host(&HOST_ART)),
    // the boot image, the programs atl-artd starts (art_exec; dex2oat and profman are the image's too)
    // the helper half; then the install half, an app under atld
    ("dexopt", || {
        runtime().with(Goals::host(&[
            "dex2oat",
            "profman",
            "art_exec",
            "framework-res",
        ]))
    }),
    // dex2oat: the zygote boots from the boot image (host_art.rs `use_boot_image`)
    ("zygote", || {
        // the broker stage: the services and the installer's fixture (binder), the app process's media stack (native_load), its resources, its bridged classloader's guest (nb_guest)
        Goals::host(&["dex2oat", "profman", "framework-res"])
            .with(binder())
            .with(native_load())
            .with(nb_guest())
    }),
    // ART preloads the public list at zygote start (libnativeloader): every row's module is built, or the preload aborts
    ("parcel", || {
        native_load()
            .with(Goals::public_libraries())
            .with(Goals::host(&[
                "libbinder_rs",
                "libatl_parcelables",
                "atl-aidl-stubs-rust",
                // Conscrypt's JNI library (a boot-jar loadLibrary, bootjni-loads.txt): the java cases reach it; a build dir built `--for parcel` without it failed the gate
                "libjavacrypto",
                // the Java driver's LinkProperties reaches it (UnsatisfiedLinkError in a fresh build dir otherwise); `native --for parcel` does not build it
                "libframework-connectivity-jni",
            ]))
    }),
    // the install tree is composed by the runtime run-apk runs (dist.rs)
    ("dist", || app().with(keystore_daemons()).with(adbd())),
    ("run-apk", || app().with(keystore_daemons())),
    // a riscv64 host's libz (its V-tier TU) and libunwindstack (vlenb in a ucontext unwind), run under qemu-user (rv_qemu.rs)
    ("rv-qemu", || Goals::host(&["libz", "libunwindstack"])),
    // a riscv64 host's ART and launcher under qemu-user (rv_art.rs)
    ("rv-art", || {
        Goals::host(&HOST_ART).with(Goals::host(&["dex2oat", "profman"]))
    }),
    ("sandbox", Goals::default),
    ("sensors", runtime_gralloc),
    // the compiled policy, its context files and the service access table (tools/bp2ninja sepolicy.go)
    ("sepolicy", || Goals::host(&[crate::native::SEPOLICY_GOAL])),
    // the signed product APKs it verifies (framework-res: platform role; the repo bind's fixture: default role) and apksigner, the verifier
    ("signing", || {
        Goals::host(&["framework-res", "AtlSigningFixture", APK_SIGNER])
    }),
    // the fixture's libsigchain is a converter-package goal of every build (packages.rs)
    ("ui-module", Goals::default),
    ("window", runtime_gralloc),
];

/// Native-goal names without a row in the runtime gate matrix, with the reason for each.
pub const OUTSIDE_CHECK_ROWS: &[(&str, &str)] = &[
    ("audio-app", "No reason recorded: candidate for check."),
    (
        "priority",
        "Opens a nested compositor and a sound sink for half a minute: candidate for check.",
    ),
    ("binder", "No reason recorded: candidate for check."),
    (
        "cts",
        "CTS failures are progress data; the command checks regressions only with a saved baseline.",
    ),
    ("drive", "check runs its quick form, row drive-tap."),
    ("es1-angle", "Standalone ANGLE ES1 spike."),
    ("gl", "No reason recorded: candidate for check."),
    ("gles2-fixture", "No reason recorded: candidate for check."),
    ("installer", "No reason recorded: candidate for check."),
    ("native-load", "No reason recorded: candidate for check."),
    ("run-apk", "Separate app launcher command."),
    ("rv-art", "Requires a riscv64 build and qemu-user."),
    ("rv-qemu", "Requires a riscv64 build and qemu-user."),
    ("sensors", "No reason recorded: candidate for check."),
];

/// The goals of gate `name`, expanded from the checkout at `root` ([`resolve`]).
pub fn of(root: &Path, name: &str) -> Result<Goals> {
    resolve(root, declared(name)?)
}

/// The goals gate `name` declares, not yet expanded; an unknown name is an error (the name check that reads nothing from disk).
pub fn declared(name: &str) -> Result<Goals> {
    match GATES.iter().find(|(n, _)| *n == name) {
        Some((_, f)) => Ok(f()),
        None => bail!(
            "no gate `{name}` declares native goals (gate_goals.rs GATES: {}, or `{ALL}`)",
            names()
        ),
    }
}

/// The union of `names`' goals (`all-gates` = every gate).
pub fn union(root: &Path, names: &[String]) -> Result<Goals> {
    let mut g = Goals::default();
    for name in names {
        if name == ALL {
            for (_, f) in GATES {
                g = g.with(f());
            }
        } else {
            g = g.with(declared(name)?);
        }
    }
    resolve(root, g)
}

/// `g` with its symbolic groups expanded: the store's libraries, from the store source of the checkout at `root` (tree::build_file); the public list's modules, from the pinned list there.
fn resolve(root: &Path, mut g: Goals) -> Result<Goals> {
    if std::mem::take(&mut g.store) {
        g.host.extend(crate::codec2_store::libraries(root)?);
    }
    if std::mem::take(&mut g.public) {
        g.host
            .extend(crate::host_art::public_library_modules(root)?);
    }
    Ok(g)
}

/// Whether `name` is a `--for` value: a [`GATES`] name or [`ALL`].
pub fn is_for_value(name: &str) -> bool {
    name == ALL || GATES.iter().any(|(n, _)| *n == name)
}

fn names() -> String {
    GATES.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
}

/// Refuses unless `built` (the record's goals) holds all of gate `name`'s: how many are missing, and the command that builds them ([`crate::build_state::refusal`]).
/// The nb goals count here only on an identity host (arches.toml `identity`: its guest is part of the host graph); elsewhere the host graph has none (native.rs `resolved`) and the foreign guest's graph is checked by build_state.rs `foreign_out`.
pub fn ensure_built(
    root: &Path,
    name: &str,
    host_arch: &str,
    built: &BTreeSet<String>,
) -> Result<()> {
    // union, not `of`: it also takes `all-gates` (land's build stage)
    let goals = union(root, &[name.to_owned()])?;
    let arches = crate::arches::load(root)?;
    let own = crate::arches::find_host(&arches, host_arch);
    let wanted = if let Some(own) = own.filter(|h| h.host.identity) {
        goals.recorded(own.arch_name)
    } else {
        goals.host
    };
    let missing: Vec<String> = wanted.into_iter().filter(|g| !built.contains(g)).collect();
    if !missing.is_empty() {
        return Err(crate::build_state::refusal(
            host_arch,
            name,
            None,
            format!(
                "the build dir lacks {} native goal(s): {}",
                missing.len(),
                missing.join(" ")
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_gate_resolves_and_names_are_unique() {
        let mut seen = BTreeSet::new();
        for (n, f) in GATES {
            assert!(seen.insert(*n), "{n} twice");
            f();
        }
        let root = crate::test_root();
        assert!(
            union(&root, &[ALL.to_owned()])
                .unwrap()
                .host
                .contains("servicemanager")
        );
        assert!(of(&root, "nope").is_err());
    }

    #[test]
    fn missing_goal_is_named() {
        let root = crate::test_root();
        let built: BTreeSet<String> = ["servicemanager".to_owned()].into();
        let e = ensure_built(&root, "binder", "x86_64", &built)
            .unwrap_err()
            .to_string();
        // binder needs `service` too (binder.rs goals): named, and the built one is not
        assert!(
            e.contains("the build dir lacks") && e.contains("native goal(s): "),
            "{e}"
        );
        assert!(e.contains(" service"), "{e}");
        assert!(!e.contains("servicemanager"), "{e}");
        assert!(
            e.ends_with("run `cargo xtask native --host x86_64 --for binder`"),
            "{e}"
        );
        let app = of(&root, "app").unwrap();
        assert!(!app.nb.is_empty(), "app needs the nb guest");
        let e = ensure_built(&root, "app", "x86_64", &app.host)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("native goal(s)")
                && e.ends_with("run `cargo xtask native --host x86_64 --for app`"),
            "{e}"
        );
        assert!(ensure_built(&root, "app", "x86_64", &app.recorded("x86_64")).is_ok());
    }

    #[test]
    fn store_libraries_reach_every_runtime_gate() {
        // the store's own list (C2Store.cpp) is the expectation; no literal names
        let root = crate::test_root();
        let libs = crate::codec2_store::libraries(&root).expect("store list");
        assert!(!libs.is_empty());
        for gate in ["app", "native-load", "run-apk"] {
            let g = of(&root, gate).expect(gate);
            assert!(!g.store, "{gate}: store not expanded");
            assert!(libs.iter().all(|m| g.host.contains(m)), "{gate}");
        }
    }

    #[test]
    fn public_libraries_reach_parcel_gate() {
        // expectation: the pinned list's sonames minus the unprovided rows, parsed here (not via host_art)
        let root = crate::test_root();
        let path = crate::tree::build_file(&root, crate::host_art::PUBLIC_LIBRARIES.0)
            .expect("public list");
        let text = std::fs::read_to_string(&path).expect("read public list");
        let unprovided: Vec<&str> = crate::host_art::PUBLIC_UNPROVIDED
            .iter()
            .map(|(n, _)| *n)
            .collect();
        // sysroot and libc++ rows are built by the runtimes, not device goals
        let runtime_built = ["libc.so", "libm.so", "libdl.so", "libstdc++.so"];
        let sonames: Vec<&str> = text
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_whitespace().next())
            .filter(|s| s.ends_with(".so") && !unprovided.contains(s) && !runtime_built.contains(s))
            .collect();
        assert!(sonames.len() > 10, "{} rows", sonames.len());
        let g = of(&root, "parcel").expect("parcel");
        assert!(!g.public, "public group not expanded");
        for s in sonames {
            let module = s.trim_end_matches(".so");
            assert!(g.host.contains(module), "parcel gate lacks {module}");
        }
    }
}
