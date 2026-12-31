// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the runtime gates that start atld share (`xtask test app`, `xtask test instrument`): the converter's ART staged as an install lays it out (host_art.rs), servicemanager, atl-system-services, atl-binderd and atld,
//! the Java pipeline's boot jars, aapt2, d8 and the SDK's android.jar, the test fonts, an APK built the way an app is built, and atld's command line for it.
//! The APK is built against the SDK's android.jar of the platform's API level (prebuilts/sdk/<ro.build.version.sdk>/public): aapt2 link (manifest only), javac + d8 (the Java pipeline's), classes.dex added uncompressed.
//! Native inputs: gate_goals.rs `runtime` (incl. `nb_guest`, the host ISA's guest every run places), plus `gralloc` for [`Runtime::with_gralloc`] / `with_gl_driver`; each gate's composition is its `GATES` row.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use atl::Input;
use atl_data_root::holder::CONTROL_SOCKET;
use atl_data_root::holder::IdleExit;
use atl_layout::Layout;
use atl_property_service::abilist;
use atl_services_types::compositor_registry::TiltKeys;
use atl_services_types::display_model::DisplayModel;
use atl_services_types::native_libs::SupportedAbi;
use serde::Serialize;

use crate::gate_goals::{
    ANGLE_FRONTS, EXTRACTOR_PLUGINS, GL_FRONTS, NB_EXE, NB_GUEST_LIBS, NB_LINKER, NDK_PROXIED,
    PLATFORM_LIBRARIES,
};
use crate::host_art::{self, HostArt};
use crate::nested_wayland::dying_with_parent;
use crate::{out, packages, remote, tree};

/// The keystore modules (gate_goals.rs `keystore`), each installed at `<out>/device/<module>/<module>`.
const KEYSTORE2: &str = "keystore2";
const KEYMINT_HAL: &str = "android.hardware.security.keymint-service.nonsecure";
/// The `vintf_fragment_modules` of keystore2 (system/security/keystore2/Android.bp `keystore2_defaults`) and of the HAL (hardware/interfaces/security/keymint/aidl/default/Android.bp), below the tree; their partitions are the table's (`Input::vintf_partition`).
const KEYSTORE_FRAGMENTS: [(Input, &str); 4] = [
    (
        Input::Keystore2Fragment,
        "system/security/keystore2/android.system.keystore2-service.xml",
    ),
    (
        Input::KeymintFragment,
        "hardware/interfaces/security/keymint/aidl/default/android.hardware.security.keymint-service.xml",
    ),
    (
        Input::SharedSecretFragment,
        "hardware/interfaces/security/keymint/aidl/default/android.hardware.security.sharedsecret-service.xml",
    ),
    (
        Input::SecureClockFragment,
        "hardware/interfaces/security/keymint/aidl/default/android.hardware.security.secureclock-service.xml",
    ),
];

/// AOSP's default health HAL (gate_goals.rs `runtime`), installed at `<out>/device/<module>/<module>`, and its Android.bp `vintf_fragments` file (vendor), below the tree: every run starts it (atld `--health`),
/// the battery services' source.
const HEALTH_HAL: &str = "android.hardware.health-service.example";
const HEALTH_FRAGMENT: &str =
    "hardware/interfaces/health/aidl/default/android.hardware.health-service.example.xml";

/// framework-res.apk in the Java pipeline's out: built as Soong builds it (manifest_fixer, link, merge, align; bp2ninja app.go), unsigned.
const FRAMEWORK_RES: &str = "device/framework-res/framework-res.apk";
/// SettingsProvider's install path below a partitions root (`certificate: "platform"`, `privileged: true` in its Android.bp).
const SETTINGS_PROVIDER: &str = "system/priv-app/SettingsProvider/SettingsProvider.apk";
/// Provision's install path below a partitions root (`system_ext_specific`, `privileged`, `certificate: "platform"` in its Android.bp).
const PROVISION: &str = "system_ext/priv-app/Provision/Provision.apk";
/// The device's ABI list (`ro.product.cpu.abilist`'s role), each with its instruction set (arches.toml row key), preferred first: the host row's `android_abis` (native), then the
/// rows its `native_bridge` lists (the guests whose engine the host ships), 64-bit before 32-bit. The rule is atl-property-service `abilist::device_abis`, which builds the product's own
/// `ro.product.cpu.abilist`. An app whose only native code is foreign thus installs with that ISA, which the broker passes the launcher; host-native libraries still win when an APK carries both.
pub fn device_abis(arches: &crate::arches::Arches, host: &str) -> Result<Vec<SupportedAbi>> {
    let rows: Vec<abilist::Row> = arches
        .iter()
        .map(|(key, a)| abilist::Row {
            key: key.clone(),
            pointer_bits: a.pointer_bits,
            host: a.host.is_some(),
            native_bridge: a
                .host
                .as_ref()
                .map(|h| h.native_bridge.clone())
                .unwrap_or_default(),
            abis: a
                .guest
                .as_ref()
                .map(|g| g.android_abis.clone())
                .unwrap_or_default(),
        })
        .collect();
    // a variant host's ABIs are its arch row's (abilist rows are arches)
    let host = crate::arches::find_host(arches, host).map_or(host, |h| h.arch_name);
    Ok(abilist::device_abis(&rows, host)?
        .into_iter()
        .map(|a| SupportedAbi {
            abi: a.abi,
            isa: a.isa,
        })
        .collect())
}

/// The QEMU engine in a test image, as (host file, Android path): the engine `.so` `so` at atl-android-paths `engine_library(isa)`, the boot executable `boot` at `engine_boot(isa)`, where `engine::select` of guest ISA `isa` boots them.
/// Test images only: the engine `.so` is the QEMU bridge (GPL-3.0-or-later), and no product image ships it until its licence row and corresponding-source archive exist (QEMU Q6 plan D-8).
pub fn qemu_engine_files(isa: &str, so: &Path, boot: &Path) -> [(PathBuf, String); 2] {
    [
        (so.to_owned(), atl_android_paths::engine_library(isa)),
        (boot.to_owned(), atl_android_paths::engine_boot(isa)),
    ]
}

/// Where `xtask native` puts GL front `module` under `out`.
pub fn gl_front(out: &Path, module: &str) -> PathBuf {
    out.join("device").join(module).join(format!("{module}.so"))
}

/// ANGLE's ES1 library module, one of gate_goals.rs `ANGLE_FRONTS`: the driver's ES1 library.
const ANGLE_GLES1: &str = "libGLESv1_CM_angle";

/// Where the driver's ES1 library sits (Loader.cpp's `libGLESv1_CM_<ro.hardware.egl>.so` in the driver dir).
fn es1_driver_lib() -> String {
    format!(
        "{}/{}",
        atl_android_paths::VENDOR_EGL,
        atl_android_paths::GL_DRIVER_GLES1
    )
}

/// What the runtime reads from the staged ART `art`: its tree and library dir (whole, remote.rs `Inputs`), the launcher, the property service's input and the boot jars.
fn art_inputs(art: &HostArt) -> remote::Inputs {
    remote::Inputs {
        files: [
            art.launcher.clone(),
            art.property_service.clone(),
            art.build_prop.clone(),
        ]
        .into_iter()
        .chain(art.boot.iter().cloned())
        .collect(),
        dirs: vec![art.art.clone(), art.lib_path.clone()],
    }
}

/// The guest file of nb goal `module` (gate_goals `NB_GUEST_LIBS`): the vdso's own name, a proxy (`libnative_bridge_guest_<stem>`) under its stem, any other module under its name.
fn nb_lib_file(module: &str) -> String {
    if module == "libnative_bridge_vdso" {
        return atl_native_bridge::engine::VDSO_FILE.to_owned();
    }
    let stem = module
        .strip_prefix("libnative_bridge_guest_")
        .unwrap_or(module);
    format!("{stem}.so")
}

/// The native-bridge guest for `isa` at guest pointer width `bits`, read from graph dir `graph` (native::graph_dir): the linker, app_process, libc++ and [`NB_GUEST_LIBS`], each with its Android path. `with_native_bridge_guest` places them; `--callbacks` stages the same closure.
pub(crate) fn nb_guest_files(graph: &Path, isa: &str, bits: u32) -> Result<Vec<(PathBuf, String)>> {
    let bin = atl_android_paths::native_bridge_bin(isa);
    let lib = atl_android_paths::native_bridge_lib(isa, bits);
    let module = |m: &str, file: &str| crate::native::nb_module_dir(graph, isa, m).join(file);
    let (linker, exe) = atl_android_paths::native_bridge_exes(bits);
    let mut files = vec![
        (module(NB_LINKER, linker), format!("{bin}/{linker}")),
        (module(NB_EXE, exe), format!("{bin}/{exe}")),
        (
            crate::runtimes::shared_libcxx(graph, isa),
            format!("{lib}/libc++.so"),
        ),
    ];
    for m in NB_GUEST_LIBS {
        let file = nb_lib_file(m);
        files.push((module(m, &file), format!("{lib}/{file}")));
    }
    for (f, _) in &files {
        ensure!(
            f.is_file(),
            "missing input {} (xtask native --native-bridge {isa})",
            f.display()
        );
    }
    Ok(files)
}

/// A placed file: (host file, absolute Android path), as atld's `--file`.
pub(crate) type FileRow = (PathBuf, String);

/// Guest `isa` as an app process's runtime places it (every app classloader is bridged, libnativeloader's Android branch), built for `host` in build dir `out`: (guest rows, host rows).
/// Guest = [`nb_guest_files`] + its linker's platform graph (LN6-1; app namespaces link to its `default`). Host = the NDK proxies' host sides where the NativeBridge core loads them (bindings.rs
/// `Host::System`), as the GL fronts are placed: one copy whichever guests are placed, so a caller placing two ISAs keeps the first row per Android path.
pub(crate) fn nb_guest_rows(
    out: &Path,
    host: &str,
    isa: &str,
    bits: u32,
) -> Result<(Vec<FileRow>, Vec<FileRow>)> {
    let graph = crate::native::graph_dir(out, host, isa);
    let mut guest = nb_guest_files(&graph, isa, bits)?;
    guest.push(nb_linker_config_row(&graph, isa)?);
    let mut hosts = Vec::new();
    for m in NDK_PROXIED {
        let file = out.join("device").join(m).join(format!("{m}.so"));
        ensure!(
            file.is_file(),
            "missing input {} (build native goal `{m}`)",
            file.display()
        );
        hosts.push((file, format!("{}/{m}.so", atl_android_paths::SYSTEM_LIB)));
    }
    Ok((guest, hosts))
}

/// The guest linker config of `isa` in graph dir `graph` (`native::graph_dir`): `ld.config.<isa>.txt` of goal `atl-linkerconfig` (LN6-1).
pub(crate) fn linker_config_file(graph: &Path, isa: &str) -> PathBuf {
    crate::native::nb_module_dir(graph, isa, crate::native::LINKERCONFIG_GOAL)
        .join(format!("ld.config.{isa}.txt"))
}

/// The staged row of guest `isa`'s linker config in graph dir `graph`: the file, and the path bionic reads it from ([`atl_android_paths::ld_config_abi`]).
/// Refused unless the graph has no APEX library (`apex.libraries.config.txt` empty): the APEX staging and namespace design comes with the first APEX guest library (LN6 r3).
pub(crate) fn nb_linker_config_row(graph: &Path, isa: &str) -> Result<(PathBuf, String)> {
    let src = linker_config_file(graph, isa);
    ensure!(
        src.is_file(),
        "missing {} (xtask native --native-bridge {isa})",
        src.display()
    );
    let apex = crate::native::nb_module_dir(graph, isa, crate::native::LINKERCONFIG_GOAL)
        .join("apex.libraries.config.txt");
    let len = std::fs::metadata(&apex)
        .with_context(|| format!("reading {}", apex.display()))?
        .len();
    ensure!(
        len == 0,
        "{} is not empty: a guest APEX library needs its staging and namespace design first (LN6)",
        apex.display()
    );
    Ok((src, atl_android_paths::ld_config_abi(isa)))
}

/// AOSP's per-feature permission files (PRODUCT_COPY_FILES sources on a device).
const FEATURE_FILES_DIR: &str = "frameworks/native/data/etc";
/// The system features every ATL run has, whatever the host: AOSP's own files as-is, placed in /system/etc/permissions where SystemConfig reads them (atl_services_types::system_config).
/// Host-dependent features (touchscreen per the mouse-touch setting, opengles.aep per the GL probe) are atld's vendor file, not rows here. A row is added only for what ATL provides:
/// a desktop window takes either orientation (AOSP's pc_core_hardware.xml declares both); audio output is the audio service over PipeWire; credentials is the credential service (CredentialManager, no provider enabled).
const FEATURE_FILES: [&str; 4] = [
    "android.software.credentials.xml",
    "android.hardware.screen.landscape.xml",
    "android.hardware.screen.portrait.xml",
    "android.hardware.audio.output.xml",
];

/// Where every run places the WebView provider ([`webview_provider_row`]), as AOSP's product image does (media_product.mk `webview`): `<partition>/app/<module>/<module>.apk` (build/soong/java/app.go installPath).
const WEBVIEW_PROVIDER: &str = "app/webview/webview.apk";
/// Soong's DefaultAppCertificate role; AOSP puts it in otacerts.zip.
const OTA_CERT_ROLE: &str = "testkey";

/// The /system files of the media stack an app process reads: the extractor plugins (MediaExtractorFactory loads `lib64/extractors`) and AOSP's codec lists (`media_codecs.xml` is the software list; the Codec2 list is `media_codecs_c2.xml`, read from the parser's default search dirs, which include /system/etc).
/// And the system features' permission files ([`FEATURE_FILES`]) and AOSP's framework-sysconfig.xml (the implicit-broadcast allow list).
/// One list for every /system placement: atld `--file` rows (every [`Runtime`]) and native-load's test layout (binder.rs `link_rows`). Hard error when a host file is missing: xtask native builds them.
pub(crate) fn platform_rows(out: &Path, aosp: &Path) -> Result<Vec<(PathBuf, String)>> {
    let data = aosp.join("frameworks/av/media/libstagefright/data");
    let mut rows = Vec::new();
    for plugin in EXTRACTOR_PLUGINS {
        rows.push((
            out.join("device").join(plugin).join(format!("{plugin}.so")),
            format!("{}/extractors/{plugin}.so", atl_android_paths::SYSTEM_LIB),
        ));
    }
    let system = atl_android_paths::SYSTEM;
    rows.push((
        data.join("media_codecs_sw.xml"),
        format!("{system}/etc/media_codecs.xml"),
    ));
    rows.push((
        data.join("media_codecs_google_c2.xml"),
        format!("{system}/etc/media_codecs_c2.xml"),
    ));
    let features = aosp.join(FEATURE_FILES_DIR);
    for file in FEATURE_FILES {
        rows.push((
            features.join(file),
            format!("{system}/etc/permissions/{file}"),
        ));
    }
    // the platform shared libraries: each implementation jar at the Soong install path, and the permission file the converter writes from the java_sdk_library (sdklibxml.go)
    for module in PLATFORM_LIBRARIES {
        let lib = module
            .strip_suffix(".impl")
            .with_context(|| format!("platform library goal {module} is no `.impl` module"))?;
        rows.push((
            out.join(format!("device/{module}/aligned/{lib}.jar")),
            format!("{system}/framework/{lib}.jar"),
        ));
        rows.push((
            out.join(format!("gen/etc/permissions/{lib}.xml")),
            format!("{system}/etc/permissions/{lib}.xml"),
        ));
    }
    // AOSP's platform.xml as-is, read after the files above (system_config.rs): android.test.runner's dependencies are only there
    rows.push((
        aosp.join("frameworks/base/data/etc/platform.xml"),
        format!("{system}/etc/permissions/platform.xml"),
    ));
    // AOSP's framework-sysconfig.xml as-is at its install path (frameworks/base/data/etc/Android.bp prebuilt_etc, sub_dir sysconfig): the implicit-broadcast allow list (atl_services_types::system_config)
    rows.push((
        aosp.join("frameworks/base/data/etc/framework-sysconfig.xml"),
        format!("{system}/etc/sysconfig/framework-sysconfig.xml"),
    ));
    for (host, _) in &rows {
        ensure!(
            host.is_file(),
            "missing input {} (the media stack's /system files: xtask native builds the plugins; the permission files: the pinned AOSP tree)",
            host.display()
        );
    }
    Ok(rows)
}

/// AOSP build/soong/etc/otacerts_zip.go: archive the default app cert under its basename.
fn otacerts_row(
    out: &Path,
    key: &str,
    soong_zip: &Path,
    default_cert: &Path,
) -> Result<(PathBuf, String)> {
    ensure!(
        default_cert.is_file(),
        "missing input {}",
        default_cert.display()
    );
    let archive = out.join(format!("{key}-otacerts.zip"));
    host_art::exec(
        Command::new(soong_zip)
            .arg("-o")
            .arg(&archive)
            .arg("-j")
            .arg("-symlinks=false")
            .arg("-f")
            .arg(default_cert),
        "soong_zip otacerts",
    )?;
    Ok((archive, atl_android_paths::SYSTEM_OTACERTS.to_owned()))
}

/// The compiled policy's files (converter goal atl-sepolicy, `<out>/gen/sepolicy`) where a device installs them (atl_android_paths): atld picks every app process's context from plat_seapp_contexts.
/// Every [`Runtime`] places them, and every gate's servicemanager (binder.rs place_policy); not in [`platform_rows`], whose native-load layout builds without the policy.
pub(crate) fn sepolicy_rows(out: &Path) -> Result<Vec<(PathBuf, String)>> {
    use atl_android_paths as paths;
    let gen_dir = out.join("gen/sepolicy");
    let rows: Vec<(PathBuf, String)> = [
        ("plat_seapp_contexts", paths::SEAPP_CONTEXTS),
        ("plat_service_contexts", paths::PLAT_SERVICE_CONTEXTS),
        (
            "system_ext_service_contexts",
            paths::SYSTEM_EXT_SERVICE_CONTEXTS,
        ),
        ("service_access", paths::SERVICE_ACCESS),
    ]
    .into_iter()
    .map(|(file, at)| (gen_dir.join(file), at.to_owned()))
    .collect();
    for (host, _) in &rows {
        ensure!(
            host.is_file(),
            "missing input {} (xtask native builds goal atl-sepolicy)",
            host.display()
        );
    }
    Ok(rows)
}

/// The aconfig storage (converter goal atl-aconfig-storage, `<out>/gen/aconfig-storage`, laid out as /metadata/aconfig) where the platform's flag reader maps it: `maps/` and `boot/`, file by file.
/// Every [`Runtime`] places them.
fn aconfig_storage_rows(out: &Path) -> Result<Vec<(PathBuf, String)>> {
    let gen_dir = out.join("gen/aconfig-storage");
    let mut rows = Vec::new();
    for dir in ["maps", "boot"] {
        let built = gen_dir.join(dir);
        let mut files = std::fs::read_dir(&built)
            .with_context(|| {
                format!(
                    "missing input {} (xtask native builds goal atl-aconfig-storage)",
                    built.display()
                )
            })?
            .map(|e| Ok(e?.file_name()))
            .collect::<Result<Vec<_>>>()?;
        ensure!(!files.is_empty(), "no storage file in {}", built.display());
        files.sort();
        for file in files {
            let name = file.to_str().context("storage file name is not UTF-8")?;
            rows.push((
                built.join(name),
                format!("{}/{dir}/{name}", atl_android_paths::ACONFIG_STORAGE),
            ));
        }
    }
    Ok(rows)
}

/// The compat change lists (converter goal atl-compat-config, `<out>/gen/compatconfig`) where the services' PlatformCompat part reads them. Every [`Runtime`] places them.
fn compat_config_rows(out: &Path) -> Result<Vec<(PathBuf, String)>> {
    let built = out.join("gen/compatconfig");
    let mut rows = std::fs::read_dir(&built)
        .with_context(|| {
            format!(
                "missing input {} (xtask native builds goal atl-compat-config)",
                built.display()
            )
        })?
        .map(|e| {
            let name = e?.file_name();
            let name = name.to_str().context("config file name is not UTF-8")?;
            Ok((
                built.join(name),
                format!("{}/{name}", atl_android_paths::COMPAT_CONFIG),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(!rows.is_empty(), "no compat config in {}", built.display());
    rows.sort();
    Ok(rows)
}

/// The converter's AOSP SettingsProvider at its Soong install path, as a device's /system always has it: the system scan finds it (priv-app: privileged) and the `settings` authority is served by its
/// own process, started at the first getContentProvider. Every [`Runtime`] places it (PhoneWindow's constructor reads Settings.Global, so any Activity needs it); not in [`platform_rows`], whose
/// native-load layout reads no APK.
fn settings_provider_row(out: &Path) -> Result<(PathBuf, String)> {
    let built = out.join("partitions").join(SETTINGS_PROVIDER);
    ensure!(
        built.is_file(),
        "missing input {} (xtask native builds goal SettingsProvider)",
        built.display()
    );
    Ok((built, format!("/{SETTINGS_PROVIDER}")))
}

/// AOSP's Provision at its Soong install path and its privapp allowlist (frameworks/base/data/etc prebuilt_etc `privapp_whitelist_com.android.provision`, the file as-is), as a device's
/// system_ext has them: the boot's HOME start (ActivityManagerService.systemReady) launches it, it sets DEVICE_PROVISIONED and USER_SETUP_COMPLETE and disables itself, so once per data root.
fn provision_rows(out: &Path, aosp: &Path) -> Result<[(PathBuf, String); 2]> {
    let built = out.join("partitions").join(PROVISION);
    ensure!(
        built.is_file(),
        "missing input {} (xtask native builds goal Provision)",
        built.display()
    );
    let allowlist = aosp.join("frameworks/base/data/etc/com.android.provision.xml");
    ensure!(allowlist.is_file(), "missing input {}", allowlist.display());
    Ok([
        (built, format!("/{PROVISION}")),
        (
            allowlist,
            format!(
                "{}/etc/permissions/com.android.provision.xml",
                atl_android_paths::SYSTEM_EXT
            ),
        ),
    ])
}

/// The converter's WebView provider (repo `java/webview-provider`, system-packages R2) at its product install path, as AOSP's product image ships it: every [`Runtime`] places it (webview plan
/// S4.2, W3c); whether apps reach it is FEATURE_WEBVIEW's, which atld declares when the web engine module loads.
fn webview_provider_row(out: &Path) -> Result<(PathBuf, String)> {
    let built = out.join("partitions/product").join(WEBVIEW_PROVIDER);
    ensure!(
        built.is_file(),
        "missing input {} (xtask native builds goal webview)",
        built.display()
    );
    Ok((
        built,
        format!("{}/{WEBVIEW_PROVIDER}", atl_android_paths::PRODUCT),
    ))
}

/// The billing-unavailable responder (repo `java/vending`, module `Vending`) at its product install path (`<partition>/app/<module>/<module>.apk`, build/soong/java/app.go installPath).
const VENDING: &str = "app/Vending/Vending.apk";

/// [`VENDING`]'s row: placed only by [`Runtime::with_billing_unavailable`].
fn vending_row(out: &Path) -> Result<(PathBuf, String)> {
    let built = out.join("partitions/product").join(VENDING);
    ensure!(
        built.is_file(),
        "missing input {} (xtask native builds goal Vending)",
        built.display()
    );
    Ok((built, format!("{}/{VENDING}", atl_android_paths::PRODUCT)))
}

/// The namespace script of [`Runtime::atld_command`]: `$0` fake `/sys/bus`, `$1` fake udev database, `$2` a directory for the host's `/dev`, then `name host` pairs (char devices), `--`, atld's command.
/// `/dev` is rebuilt, not bound over: a mount point cannot be made in the host's devtmpfs from a user namespace, so a tmpfs takes `/dev`'s place and every host entry is bound back into it.
const FAKE_KERNEL: &str = r#"set -eu
mount --bind "$0" /sys/bus
mount --bind "$1" /run/udev/data
mount --rbind /dev "$2"
mount -t tmpfs tmpfs /dev
for n in $(ls -A "$2"); do
  if [ -L "$2/$n" ]; then ln -s "$(readlink "$2/$n")" "/dev/$n"
  elif [ -d "$2/$n" ]; then mkdir "/dev/$n" && mount --rbind "$2/$n" "/dev/$n"
  else : > "/dev/$n" && mount --bind "$2/$n" "/dev/$n"
  fi
done
shift 2
while [ "$1" != "--" ]; do : > "/dev/$1" && mount --bind "$2" "/dev/$1"; shift 2; done
shift
exec "$@""#;

/// An offline run's network setup inside its fresh namespace (`unshare -Urn`): loopback up, then exec the command (no fork: the pid stays atld's).
const OFFLINE_NET: &str = r#"set -eu
ip link set lo up
exec "$@""#;

/// A routed run's network setup inside its fresh namespace: loopback up, the dummy link `atl0` with its address, the default route through it when `default_route`
/// (else the gate adds it later: [`set_default_route`]), then exec the command (no fork: the pid stays atld's).
/// Nothing keeps running beside it: a step comes from outside ([`set_default_route`]). A process started here would be atld's child outside the broker, which no `--die-with-parent` ends.
fn routed_net(default_route: bool) -> String {
    let route = if default_route {
        "ip route add default via 192.0.2.1 dev atl0\n"
    } else {
        ""
    };
    format!(
        "set -eu\nip link set lo up\nip link add atl0 type dummy\nip addr add 192.0.2.10/24 dev atl0\nip link set atl0 up\n{route}exec \"$@\""
    )
}

/// `inner` in a routed namespace ([`routed_net`]); with `hosts`, a mount namespace of the same user namespace shows it as `/etc/hosts`
/// (a user namespace nested for it would be refused by the user bus: the peer's uid would not be the one the client names).
fn routed(inner: &Command, default_route: bool, hosts: Option<&Path>) -> Command {
    let mut script = routed_net(default_route);
    let mut cmd = Command::new("unshare");
    if hosts.is_some() {
        script = format!("mount --bind \"$1\" /etc/hosts\nshift\n{script}");
    }
    cmd.args([
        if hosts.is_some() { "-Urnm" } else { "-Urn" },
        "--",
        "sh",
        "-c",
    ])
    .args([script.as_str(), "sh"])
    .args(hosts)
    .arg(inner.get_program())
    .args(inner.get_args());
    cmd
}

/// Removes the default route of the routed run whose atld is `atld` (`up` = false) or restores it through atl0.
/// nsenter joins the run's user namespace too (`-U`): this uid owns it, so the join brings CAP_SYS_ADMIN over the network namespace. `-n` alone is EPERM.
pub fn set_default_route(atld: u32, up: bool) -> Result<()> {
    let step: &[&str] = if up {
        &["add", "default", "via", "192.0.2.1", "dev", "atl0"]
    } else {
        &["del", "default"]
    };
    let status = Command::new("nsenter")
        .args(["-t", &atld.to_string(), "-U", "-n"])
        .args(["--preserve-credentials", "--", "ip", "route"])
        .args(step)
        .status()
        .context("running nsenter")?;
    ensure!(status.success(), "ip route {}: {status}", step.join(" "));
    Ok(())
}

/// The sensors gate's fake kernel views (see [`Runtime::with_fake_devices`]).
#[derive(Clone)]
struct FakeDevices {
    sys_bus: PathBuf,
    udev_data: PathBuf,
    /// `(name under /dev, host node)`.
    nodes: Vec<(String, PathBuf)>,
}

/// The staged runtime and the tools around it. Clone: a run's wiring goes on a copy ([`crate::run_apk::run_on`]).
#[derive(Clone)]
pub struct Runtime {
    pub art: HostArt,
    /// The native build directory: the gates keep their work below it.
    pub out: PathBuf,
    /// The host arch: a foreign guest's native-bridge graph is read from its own dir (native::graph_dir).
    host: String,
    pub java_out: PathBuf,
    pub apk: ApkTools,
    /// Every host path atld is given, by the product's install table (atl `Input`): the build dir's executables, ART, libraries, fonts, HALs and VINTF fragments; the optional parts ([`Runtime::with_gralloc`], [`Runtime::with_keystore`], [`Runtime::with_qemu_engine`]) set their inputs.
    /// Its placed rows, keyboards, boot jars and ABIs stay empty here: [`Runtime::tree`] fills them from the fields below, which gates mutate.
    install: atl::Tree,
    /// What a remote run starts beside its own labwc on the target (remote.rs `nested_headless_script`); atld never sees it.
    labwc_setup: PathBuf,
    /// Whether atld gets the shim; false only for the deliberate break that shows WebKit's abort without the channel.
    webspawn: bool,
    /// atld's `--loose-web-process`: the webview gate's confinement break ([`Runtime::with_loose_web_processes`]).
    loose_web: bool,
    /// atld's `--break-no-join-webview` ([`Runtime::without_webview_join`]).
    no_webview_join: bool,
    /// The pinned test fonts atld reads as the desktop's (test_fonts.rs): its FONTCONFIG_FILE and `--font-data`.
    fonts: crate::test_fonts::TestFonts,
    /// `<out>/<key>-fonts`: where [`Runtime::with_sans_serif`] restages the set.
    fonts_dir: PathBuf,
    /// [`Runtime::for_user_launch`]: atld reads the desktop's own fontconfig, not the pinned set (`--font-data` stays AOSP's).
    desktop_fonts: bool,
    /// AOSP's keyboards dir: its [`atl::KEYBOARD_FILES`] are linked into /system (the input service loads the maps, the app's input thread the layout).
    keychars: PathBuf,
    /// The GL driver and the fronts, when [`Runtime::with_gl_driver`] asked for them: files placed by atld `--file`.
    gl_driver: Vec<(PathBuf, String)>,
    /// A gate's own test files placed by atld `--file` ([`Runtime::with_fixture_file`]): never shipped, so outside `refuse_test_only`.
    fixture_files: Vec<(PathBuf, String)>,
    /// The native-bridge guest placed by atld `--file` ([`Runtime::with_native_bridge_guest`]): (host file, Android path).
    native_bridge_guest: Vec<(PathBuf, String)>,
    /// The media stack's /system files ([`platform_rows`]), placed by every run.
    platform_files: Vec<(PathBuf, String)>,
    /// The device's ABIs, preferred first (`ro.product.cpu.abilist`'s role), for the install's native-library extraction and each app's instruction set ([`device_abis`]).
    abis: Vec<SupportedAbi>,
    /// Pointer width of each arches.toml `[guest]` row, by ISA: where its guest libraries install (atl-android-paths `native_bridge_lib`).
    guest_bits: std::collections::BTreeMap<String, u32>,
    /// The headless pointer script (atld `--headless-pointer`), when [`Runtime::with_headless_pointer`] set it.
    headless_pointer: Option<String>,
    /// The monitor the run starts on (atld `--monitor`, `WxH@hz,dpi,rotation`).
    monitor: Option<String>,
    /// The display declared in dp (atld `--declare-display`, `WxH`); None: the monitor is the display.
    declared: Option<String>,
    /// The app processes' UI mode (atld `--ui`), when [`Runtime::with_ui`] set it.
    ui: Option<String>,
    /// Variables the desktop would set for this launch, in atld's environment ([`Runtime::with_desktop_env`]).
    desktop_env: Vec<(String, String)>,
    /// `KEY=VALUE`s for every app process (atld `--app-env`, [`Runtime::with_app_env`]).
    app_env: Vec<String>,
    /// Apps serve AudioFlinger and AudioPolicyService unless this is cleared (`--no-audio-service`, the audio gate's break).
    audio_service: bool,
    /// Apps' AudioFlinger gives tracks a control block one buffer short when this is set (`--break-cblk`, the audio gate's second break).
    audio_break_cblk: bool,
    /// Apps serve media.player unless this is cleared (`--no-media-player-service`, the media player gate's break).
    media_player_service: bool,
    /// Apps' AudioFlinger mixes silence when this is set (`--break-mix`, the audio gate's third break).
    audio_break_mix: bool,
    /// atld's `PIPEWIRE_REMOTE` (the desktop's server socket, which atld grants the apps) when set: a stale socket file makes an unreachable server (audio_app.rs `--unreachable`).
    pipewire_remote: Option<PathBuf>,
    /// atld's `PULSE_SERVER` (where atld finds the pulse socket `share-sound` grants the web process).
    pulse_server: PulseServer,
    /// Where atld's streams play ([`StreamTarget`]): a sink of the runtime's own unless a run names its routing or is the user's launch.
    stream_target: StreamTarget,
    /// The runtime's own null sink ([`StreamTarget::OwnSink`]), made by the first atld start on this host and shared by the runtime's copies; it goes with the last copy.
    own_sink: std::sync::Arc<std::sync::Mutex<Option<crate::audio_pcm::Routing>>>,
    /// The Wayland socket atld's children connect to (the window gate's proxy); the environment's when unset.
    wayland: Option<PathBuf>,
    /// Apps run under atld's app seccomp filter (atl-broker seccomp.rs) unless this is cleared (`--no-app-seccomp`, the deliberate-failure check).
    app_seccomp: bool,
    /// atld probes each render-path candidate without its nodes (`--break-render-path`): the render-path choice's deliberate break.
    break_render_path: bool,
    /// atld runs its Vulkan loader check without VK_DRIVER_FILES (`--break-vk-driver-files`): the ICD scoping's deliberate break.
    break_vk_driver_files: bool,
    /// The build's `[test_only]` artifacts (licenses.toml): never bound into the runtime root.
    test_only: std::collections::BTreeSet<PathBuf>,
    /// Input method clients get a death link unless this is cleared (`--no-ime-death-link`, the ime gate's deliberate break).
    ime_death_link: bool,
    /// A start may reuse a singleTop / singleTask instance unless this is cleared (`--no-new-intent`, the start-finish stage's deliberate break).
    new_intent: bool,
    /// The headless empty grace, ms (atld `--empty-process-grace-ms`); None keeps atld's default (the uid settle period, 60 s).
    empty_process_grace_ms: Option<u64>,
    /// The packages opted in to the boot broadcasts at start (atld `--autostart`, repeat; decision D2); empty = none.
    autostart: Vec<String>,
    /// Starts owe their callers a result unless this is cleared (`--no-activity-result`, the app gate's deliberate break).
    activity_result: bool,
    /// The process whose waiting records are never launched at its attach (atld `--hold-attach-launch`, the app gate's cross-package break).
    hold_attach_launch: Option<String>,
    /// startActivityIntentSender starts what its record names unless this is cleared (`--no-intent-sender-start`, the app gate's intent-sender break).
    intent_sender_start: bool,
    /// bindService works unless this is cleared (`--no-bind-service`, the app gate's bound-service break).
    bind_service: bool,
    /// The jobscheduler runs jobs unless this is cleared (`--no-job-runner`, the app gate's job-runner break).
    job_runner: bool,
    /// The account service stores adds unless this is cleared (`--no-account-add`, the app gate's account break).
    account_add: bool,
    /// invalidateAuthToken accepts any caller (AOSP) unless this is set (`--invalidate-owner-check`, the app gate's invalidate break).
    invalidate_owner_check: bool,
    /// POST_NOTIFICATIONS starts granted (atld `--grant-notifications`, the desktop default on) unless this is cleared: the app gate's switch-off run, AOSP's denied state.
    grant_notifications: bool,
    /// The device has Wi-Fi and the host network is one Wi-Fi connection (atld `--network-as-wifi`, the desktop default on) unless this is cleared: the app gate's switch-off run, AOSP without Wi-Fi.
    network_as_wifi: bool,
    /// A vendor setup wizard is not the boot HOME (atld `--skip-setup-wizard`, the desktop default on) unless this is cleared: AOSP's HOME resolution.
    skip_setup_wizard: bool,
    /// A package whose live activity its own update killed is started again (atld `--relaunch-after-update`, the desktop default on) unless this is cleared: AOSP leaves it stopped.
    relaunch_after_update: bool,
    /// A multi-arch package installs with the libraries it has (atld `--partial-multi-arch`, the desktop default on) unless this is cleared: AOSP's -131 refusal.
    partial_multi_arch: bool,
    /// An unhandled Back finishes an activity unless this is cleared (`--no-back-finish`, the dialog gate's back sub-gate's deliberate break).
    back_finish: bool,
    /// CLOSE_TASK is sent when a Task leaves while its process lives unless this is cleared (`--no-close-task`, the tasks stage's deliberate break).
    close_task: bool,
    /// An unhandled Back on the root closes it instead of minimizing (atld `--root-back close`, the dialog gate's minimize sub-gate's deliberate break).
    root_back_close: bool,
    /// Orientation requests reshape only non-resizeable activities' windows (atld `--orientation-reshape unresizeable`, AOSP's rule: the window gate's orientation stage's deliberate break).
    orientation_unresizeable: bool,
    /// The services register `sensorservice` unless this is cleared (`--no-sensor-service`, the sensors gate's deliberate break).
    sensor_service: bool,
    /// Services left unregistered (`--omit-service`, the app gate's per-service breaks).
    omitted_services: Vec<String>,
    /// atld `--tilt-keys` plus these extra atld args (`--tilt-max-deg` ...). Off unless a run asks, as `mouse_touch`: a gate asserts AOSP's sensors by default (atld's own default, auto, would inject without a host sensor).
    tilt_keys: TiltKeys,
    block_ads: atl::BlockAds,
    in_app_purchases: atl::InAppPurchases,
    tilt_args: Vec<String>,
    /// A gate's own further atld arguments ([`Runtime::with_atld_args`]).
    atld_args: Vec<String>,
    /// atld `--landlock`; `required` (atld's default) unless a run asks.
    landlock: atl_broker::Landlock,
    /// atld `--mouse-touch`: the left button is one finger. Off unless a run asks: a gate asserts exact AOSP input by default.
    mouse_touch: bool,
    /// atld `--esc-back`: an unhandled Esc falls back to Back (the keyboard map's overlay). Off unless a run asks, as `mouse_touch`.
    esc_back: bool,
    /// atld `--follow-desktop-theme`: the night bits follow the desktop's colour scheme. Off unless a run asks, as `mouse_touch`: a gate asserts AOSP's default, UI_MODE_NIGHT_NO.
    follow_desktop_theme: bool,
    /// atld `--idle-exit`. `never` unless a run asks: a gate ends its run itself (`stop`), and an app's death mid-gate is an event, not the end.
    idle_exit: IdleExit,
    /// Sensors gate kernel fakes: atld runs in a private user + mount namespace (`unshare -Urm`) that shows these as the fixed paths the product reads.
    fake_devices: Option<FakeDevices>,
    /// An offline run ([`Runtime::offline`]): atld in a user + network namespace of its own, loopback only.
    offline: bool,
    /// A routed run ([`Runtime::set_routed`]): atld in a user + network namespace with a dummy link and a default route through it; the gate removes and restores the route with `nsenter`.
    routed: bool,
    /// The `/etc/hosts` atld and its apps see instead of the host's ([`Runtime::with_hosts`]).
    hosts: Option<PathBuf>,
    /// Whether a routed start has its default route (the default); false: the route is added later by [`set_default_route`] (see [`Runtime::set_route_at_start`]).
    default_route: bool,
    /// The gate this runtime was staged for: each run writes its record (remote.rs `record_path`) under `out`.
    gate: String,
    /// The AOSP tree (`src/aosp`): the record's root for the `src/aosp/` bundle names.
    tree: PathBuf,
    /// The LLVM runtimes this host's outputs link against (remote.rs `llvm_lib_dir`): the record's `lib` root, the bundle's `lib/`.
    llvm_lib: PathBuf,
    /// Where atld runs: this host, or a target running it from the bundle (`remote test`, remote.rs [`remote::Site`]).
    site: remote::Site,
    /// The caller's data root (atld `--data-root`) when [`Runtime::with_data_root`] set it: not removed by the run (run-apk: a fresh run-dir root it emptied, or `--reuse-data-root` / `--user-data`). Unset: a fresh one beside the run's root ([`fresh_data_root`], the gates, remote runs), never atld's default (the user's own).
    data_root: Option<PathBuf>,
    /// test only: false = atld `--no-desktop-sync` (the desktop-entry gate's break)
    desktop_sync: bool,
    /// The record lists this harness binary ([`Runtime::with_agent_binary`]): a remote agent runs as it.
    agent_binary: bool,
}

/// A command the shell runs once the system is up (`am instrument ...`).
pub struct Shell {
    pub class: String,
    pub uid: u32,
    /// its log, `log/<name>.log`
    pub name: String,
    pub args: Vec<String>,
    /// the dex jars holding `class`
    pub boot_jars: Vec<PathBuf>,
}

/// One package: its files, base first. The services install it (the installer's parse is the package); no manifest reaches atld.
pub struct Package {
    pub files: Vec<PackageFile>,
}

/// One APK of a package. Which is the base and what each split is called is the installer's parse; atld stages each under its file name (`.apk`, unique in the package).
#[derive(Serialize)]
pub struct PackageFile {
    pub path: PathBuf,
}

impl Package {
    /// A package of one base APK and no splits.
    pub fn base(path: PathBuf) -> Self {
        Self {
            files: vec![PackageFile { path }],
        }
    }
}

/// The first free app uid when no platform package holds one (the services stage, which scans no partition), derived from AOSP's rule (AppIdSettingMap.acquireAndRegisterNewAppId, the services'
/// atl_services::app_id): the lowest free id >= FIRST_APPLICATION_UID (10000), and 10000 is the installer's (atl_broker::INSTALLER_UID) -> 10001. A [`Runtime`] run places platform apps first: [`Runtime::first_app_uid`].
pub const FIRST_APP_UID: u32 = 10_001;

/// Platform packages a run may place that take an app id of their own (no sharedUserId in their manifests: repo `java/webview-provider`, `java/vending`; the settings provider shares uid 1000).
/// The boot scan registers them before any install (PackageManagerService scans the partitions first), so each one placed moves the installed packages' uids up by one.
const OWN_APP_ID_ROWS: [&str; 2] = [WEBVIEW_PROVIDER, VENDING];

/// Platform rows that are packages: the boot scan (atl-services install.rs `scan`) finds each one placed. [`OWN_APP_ID_ROWS`] plus the settings provider (shared uid 1000, so no app id of its own).
const PACKAGE_ROWS: [&str; 4] = [SETTINGS_PROVIDER, PROVISION, WEBVIEW_PROVIDER, VENDING];

/// One atld run.
pub struct Run {
    /// atld's runtime root (atld makes it again); its logs are `<root>/log/<process>.log`.
    pub root: PathBuf,
    /// Where the package files and atld's own log go (outside the root, which atld removes).
    pub scratch: PathBuf,
    /// Each package's files, in install order: on a fresh run the i-th gets uid [`Runtime::first_app_uid`] + i.
    pub packages: Vec<Package>,
    pub launch: Option<String>,
    pub shell: Option<Shell>,
    pub log_tags: String,
}

/// atld's `--package` file.
#[derive(Serialize)]
struct PackageSource<'a> {
    files: &'a [PackageFile],
}

impl Run {
    pub fn atld_log(&self) -> PathBuf {
        self.scratch.join("atld.log")
    }

    pub fn log(&self, name: &str) -> PathBuf {
        self.root.join("log").join(format!("{name}.log"))
    }

    /// One command on atld's control socket (atld main.rs serve_run_control: `stop`, `start <package>[/<class>]`); its reply line.
    pub fn control(&self, command: &str) -> Result<String> {
        control_at(&self.root, command)
    }

    /// Whether the control socket takes a connection now (nothing is sent: atld answers an empty command `error unknown command` into the closed end).
    pub fn control_accepts(&self) -> bool {
        UnixStream::connect(self.root.join(CONTROL_SOCKET)).is_ok()
    }

    /// Ends the run the way it ends (maintainer decision 2026-11-06): [`stop_in_order`] with `stop` on the control socket and [`crate::window::stop_apps`] as the no-exit fallback.
    pub fn stop(&self, atld: &mut Child) -> Result<ExitStatus> {
        let pid = atld.id();
        stop_in_order(
            atld,
            || self.control("stop"),
            |c| Ok(c.try_wait()?),
            STOP_WAIT,
            || crate::window::stop_apps(pid),
            |c| {
                let _ = c.kill();
                Ok(c.wait()?)
            },
        )
    }

    /// Whether the app the run drives has ended (atld's `started <process> (package <p>): ... host pid <n>`, then `process <n> ended`): the run goes on without it, so a gate that ends
    /// with the app reads it here. That app is the `--launch` package; without one, the first package started that is not the boot's home ([`BOOT_HOME_PACKAGE`]). Its process is the newest one
    /// started under its first process's name: an app that restarts itself goes on in the new one. An attached process counts once the services logged its death.
    /// A process the services killed to replace its package (an update, [`replaced`]) is not the app's end: AOSP kills it and everything else goes on.
    pub fn app_ended(&self) -> bool {
        // atld's log first: the services write their kill line before they ask atld for the kill
        let atld_log = || std::fs::read_to_string(self.atld_log()).unwrap_or_default();
        let before = atld_log();
        let services = atl_diag::logfiles::read(&self.log("services"));
        let ended = |atld: &str| app_process_ended(atld, &services, self.launch.as_deref());
        // atld's log again, newer than the services': they start a successor before they log the death
        ended(&before) && ended(&atld_log())
    }
}

/// The program names every process atld starts runs as: atl-sandbox, every sandbox's launcher (a web process's joined to its app's namespaces, atl_broker::webspawn). The broker launches nothing else.
const BROKER_CHILD_PROGRAMS: [&str; 1] = ["atl-sandbox"];

/// The kernel's comm of a program name: its first TASK_COMM_LEN - 1 = 15 bytes (linux/sched.h TASK_COMM_LEN 16, the NUL included).
fn comm_of(program: &str) -> &str {
    program.get(..15).unwrap_or(program)
}

/// atld's live children that did not come from the broker, as `<pid> <comm>`: every child of `atld` whose comm is no [`BROKER_CHILD_PROGRAMS`] one. Read from `/proc/*/stat` (ppid, comm): `/proc/<pid>/task/*/children` needs CONFIG_PROC_CHILDREN, which the WSL kernel lacks.
/// A process that exits between the directory listing and its stat read is skipped; atld is alive when this runs, so its sandboxes are too. A child between fork and exec carries its forker's comm: match it by pid, not comm.
pub fn children_outside_broker(atld: u32) -> Result<Vec<String>> {
    let mut outside = Vec::new();
    for e in std::fs::read_dir("/proc")? {
        let e = e?;
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        let Some((comm, ppid)) = stat_comm_ppid(&stat) else {
            continue;
        };
        if ppid == atld && !BROKER_CHILD_PROGRAMS.iter().any(|p| comm_of(p) == comm) {
            outside.push(format!("{pid} {comm}"));
        }
    }
    Ok(outside)
}

/// `/proc/<pid>/stat`'s comm and ppid: `pid (comm) state ppid ...`, comm between the first `(` and the last `)` (it may hold either).
fn stat_comm_ppid(stat: &str) -> Option<(&str, u32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?;
    let ppid = stat
        .get(close + 1..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((comm, ppid))
}

/// How long a control command may take: `start` waits for atl-am's startActivity round trip.
const CONTROL_REPLY: Duration = Duration::from_secs(30);
/// How long atld may take to exit after `stop`: it kills the sandboxes and waits for the services and servicemanager.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// The run's end in order: `ask` (atld's `stop`), then up to `wait` for atld to exit, its own teardown doing the work (atld main.rs: apps SIGKILLed, then system processes SIGTERMed in
/// order), so a normal end sends app processes no signal from here (an app SIGTERMed by the harness reads as an external death: services schedule its bound services' restarts). Only when
/// atld does not exit in time: `end_apps` first (SIGKILL of atld leaves its processes, and an app whose atld dies under it aborts on binder calls), then `kill`.
pub(crate) fn stop_in_order<T, S>(
    atld: &mut T,
    ask: impl FnOnce() -> Result<String>,
    mut exited: impl FnMut(&mut T) -> Result<Option<S>>,
    wait: Duration,
    end_apps: impl FnOnce(),
    kill: impl FnOnce(&mut T) -> Result<S>,
) -> Result<S> {
    if let Some(s) = exited(atld)? {
        return Ok(s);
    }
    let asked = ask();
    let deadline = Instant::now() + wait;
    loop {
        if let Some(s) = exited(atld)? {
            return Ok(s);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("atld: no exit {wait:?} after stop ({asked:?}): stopping its apps, then killed");
    end_apps();
    kill(atld)
}

/// [`Run::control`] for a run's `root`, for a thread that holds no Run (the ime probe).
pub fn control_at(root: &Path, command: &str) -> Result<String> {
    let path = root.join(CONTROL_SOCKET);
    let mut conn =
        UnixStream::connect(&path).with_context(|| format!("connecting {}", path.display()))?;
    conn.set_read_timeout(Some(CONTROL_REPLY))?;
    writeln!(conn, "{command}")?;
    let mut reply = String::new();
    BufReader::new(&conn).read_line(&mut reply)?;
    Ok(reply.trim().to_owned())
}

/// atld's control command `capture <package> <out>`: atl-screencap writes the package's window picture, RGBA rows, to `out` as the shell uid.
/// Returns atld's reply line and the bytes in `out`, empty when atld refused. `out` must not hold a space (the control line splits on it).
pub fn capture_at(root: &Path, package: &str, out: &Path) -> Result<(String, Vec<u8>)> {
    let command = format!("capture {package} {}", out.display());
    let reply = control_at(root, &command)?;
    Ok((reply, std::fs::read(out).unwrap_or_default()))
}

/// atld's end lines for system daemons that died mid-run (atld main.rs `system_processes`), without the `atld: verdict: ` prefix.
fn system_deaths(atld_log: &str) -> Vec<&str> {
    atld_log
        .lines()
        .filter_map(|l| l.strip_prefix("atld: verdict: "))
        .filter(|l| l.starts_with("system process "))
        .collect()
}

/// [`Run::app_ended`] over atld's and the services' log texts.
fn app_process_ended(atld_log: &str, services_log: &str, launch: Option<&str>) -> bool {
    let of_app = |l: &str| match launch {
        Some(p) => l.contains(&format!("(package {p})")),
        None => !l.contains(&format!("(package {BOOT_HOME_PACKAGE})")),
    };
    // (process name, host pid) of each process atld started for the app
    let mut started = atld_log.lines().filter(|l| of_app(l)).filter_map(|l| {
        let (head, tail) = l.split_once(" (package ")?;
        let name = head.rsplit_once("started ")?.1;
        let pid = tail
            .rsplit_once("host pid ")?
            .1
            .trim()
            .parse::<i32>()
            .ok()?;
        Some((name, pid))
    });
    let Some((name, first)) = started.next() else {
        return false;
    };
    let pid = started
        .filter(|(n, _)| *n == name)
        .map(|(_, p)| p)
        .next_back()
        .unwrap_or(first);
    // a process that never attached leaves no death line, and nothing restarts it
    let handled = !services_log.contains(&format!("(pid {pid}) attached"))
        || services_log.contains(&format!("(pid {pid}) died"));
    let ended = format!("process {pid} ended");
    handled && !replaced(services_log, pid) && atld_log.lines().any(|l| l.contains(&ended))
}

/// Whether the services killed `pid` to replace its package (atl-services activity.rs `freeze_package`: `Killing <pid>:<process>/<uid>: stop <package> due to installPackageLI`).
fn replaced(services_log: &str, pid: i32) -> bool {
    let of_pid = format!("services: Killing {pid}:");
    services_log
        .lines()
        .any(|l| l.starts_with(&of_pid) && l.ends_with(" due to installPackageLI"))
}

/// The desktop's first monitor (atl-platform-host, the list atld reads); None where it lists none.
pub fn first_monitor() -> Result<Option<atl_platform_host::Monitor>, atl_platform_host::HostError> {
    use atl_platform_host::MonitorSource;
    let (changes, _) = std::sync::mpsc::channel();
    let all = atl_platform_host::PlatformMonitors.follow(changes)?;
    Ok(all.into_iter().next())
}

/// The gates' display: the model's default size and density (fixed, so pictures and sizes are the same on every host, and small enough that WSLg keeps the display rate) at the monitor's refresh rate
/// (atl-platform-host), which the cadence gates judge against. No desktop or no rate: the default rate, and a line says so.
pub fn run_display() -> DisplayModel {
    let hz = match first_monitor() {
        Ok(m) => {
            println!("display: monitor {m:?}");
            m.and_then(|m| m.refresh_hz)
        }
        Err(e) => {
            println!("display: {e}, the default refresh rate");
            None
        }
    };
    let default = DisplayModel::default();
    DisplayModel {
        refresh_hz: hz.unwrap_or(default.refresh_hz),
        ..default
    }
}

/// `package`'s `bin` as gate_build.rs builds it (release, `out`'s cargo target dir; a cross host's out dir: that host's).
fn cargo_bin(root: &Path, out: &Path, package: &str) -> Result<PathBuf> {
    Ok(crate::gate_build::ensure(root, out, &[crate::gate_build::Group::Release])?.bin(package))
}

/// The platform's API level: `ro.build.version.sdk` of the converter's build.prop.
fn sdk_level(build_prop: &Path) -> Result<String> {
    let text = std::fs::read_to_string(build_prop)?;
    text.lines()
        .find_map(|l| l.strip_prefix("ro.build.version.sdk="))
        .map(|v| v.trim().to_owned())
        .with_context(|| format!("no ro.build.version.sdk in {}", build_prop.display()))
}

/// What building an APK needs, and nothing of the runtime: aapt2 and d8 of the Java pipeline, the prebuilt JDK, the SDK's android.jar of the platform's API level. The static fixture gates use it without a staged ART.
#[derive(Clone)]
pub struct ApkTools {
    pub aapt2: PathBuf,
    pub android_jar: PathBuf,
    /// The SDK's core-lambda-stubs.jar, on javac's boot class path beside android.jar as Soong and the Android Gradle plugin put it: android.jar has no `java.lang.invoke.LambdaMetafactory`.
    lambda_stubs: PathBuf,
    pub jdk: PathBuf,
    d8: PathBuf,
    pub signer: Signer,
}

impl ApkTools {
    /// `out` = the native build dir (its build.prop names the API level), `java_out` = the Java pipeline build dir, `host` = the arches.toml host row (its prebuilt JDK); every input checked to exist.
    pub fn new(root: &Path, host: &str, out: &Path, java_out: &Path) -> Result<ApkTools> {
        let layout = Layout::of(root)?;
        let (d8, jdk) = host_art::java_tools(root, java_out)?;
        let arches = crate::arches::load(root)?;
        let (build, _) = crate::arches::build_machine(root, &arches)?;
        let t = ApkTools {
            aapt2: java_out
                .join(crate::arches::tool_side(host, build))
                .join("aapt2/aapt2"),
            android_jar: tree::shared_tree(&layout)
                .join("prebuilts/sdk")
                .join(sdk_level(&out.join(host_art::BUILD_PROP))?)
                .join("public/android.jar"),
            lambda_stubs: tree::shared_tree(&layout)
                .join("prebuilts/sdk/tools/core-lambda-stubs.jar"),
            signer: Signer::new(&jdk, java_out)?,
            jdk,
            d8,
        };
        for p in [&t.aapt2, &t.android_jar, &t.lambda_stubs, &t.d8] {
            ensure!(p.is_file(), "missing input {}", p.display());
        }
        ensure!(t.jdk.is_dir(), "missing input {}", t.jdk.display());
        Ok(t)
    }
}

/// AOSP's apksigner (gate_goals.rs APK_SIGNER: tools/apksig's `apksigner` module as the converter builds it, its static libs included) and a debug key, as an app build signs its debug APK: the
/// device's install path verifies every APK (ParsingPackageUtils.getSigningDetails -> ApkSignatureVerifier.verify) and refuses an unsigned one, so every fixture is signed (apksigner's default schemes).
#[derive(Clone)]
pub struct Signer {
    jar: PathBuf,
    keystore: PathBuf,
    java: PathBuf,
    /// a rotated key's (previous keystore, lineage file)
    rotated_from: Option<(PathBuf, PathBuf)>,
}

/// The converter's jar of `apksigner` with its static libs and resources, under the Java pipeline dir.
const APK_SIGNER_JAR: &str = "host/apksigner/withres/apksigner.jar";
/// ApkSignerTool's main class (tools/apksig Android.bp `apksigner` main_class).
const APK_SIGNER_MAIN: &str = "com.android.apksigner.ApkSignerTool";
/// Where the debug keystore is made once and kept, under the Java pipeline dir: fixtures of every run share one signer.
const DEBUG_KEYSTORE: &str = "test-keys/debug.keystore";

/// The Android SDK's debug keystore conventions (the Android Gradle plugin's `debug.keystore`): store and key password `android`, alias `androiddebugkey`, `CN=Android Debug,O=Android,C=US`.
const DEBUG_PASSWORD: &str = "android";
const DEBUG_ALIAS: &str = "androiddebugkey";
const DEBUG_DNAME: &str = "CN=Android Debug,O=Android,C=US";
/// The plugin's validity: 30 years in days.
const DEBUG_VALIDITY_DAYS: &str = "10950";

/// `keytool -genkeypair` of the debug key's parameters with `dname` into `keystore`, when absent (a temporary name, then renamed: no half file).
fn make_keystore(bin: &Path, keystore: &Path, dname: &str) -> Result<()> {
    if keystore.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(keystore.parent().context("keystore dir")?)?;
    let out = keystore.with_extension(format!("tmp{}", std::process::id()));
    host_art::exec(
        Command::new(bin.join("keytool"))
            .args(["-genkeypair", "-keystore"])
            .arg(&out)
            .args(["-storepass", DEBUG_PASSWORD, "-keypass", DEBUG_PASSWORD])
            .args(["-alias", DEBUG_ALIAS, "-dname", dname])
            .args(["-keyalg", "RSA", "-keysize", "2048"])
            .args(["-validity", DEBUG_VALIDITY_DAYS]),
        "keytool -genkeypair",
    )?;
    std::fs::rename(&out, keystore)?;
    Ok(())
}

/// apksigner's options naming the one key of `keystore`.
fn ks_args(keystore: &Path) -> Vec<std::ffi::OsString> {
    let pass = format!("pass:{DEBUG_PASSWORD}");
    let mut args: Vec<std::ffi::OsString> = vec!["--ks".into(), keystore.into()];
    args.extend(
        [
            "--ks-pass",
            &pass,
            "--key-pass",
            &pass,
            "--ks-key-alias",
            DEBUG_ALIAS,
        ]
        .map(Into::into),
    );
    args
}

impl Signer {
    /// The built jar (refused when missing: `native --for <gate>` builds it) and the keystore, made once and kept; written to a temporary name, then renamed, so concurrent gates never see half a file.
    fn new(jdk: &Path, java_out: &Path) -> Result<Signer> {
        let bin = jdk.join("bin");
        let jar = java_out.join(APK_SIGNER_JAR);
        ensure!(jar.is_file(), "missing input {}", jar.display());
        let keystore = java_out.join(DEBUG_KEYSTORE);
        make_keystore(&bin, &keystore, DEBUG_DNAME)?;
        Ok(Signer {
            jar,
            keystore,
            java: bin.join("java"),
            rotated_from: None,
        })
    }

    /// The same tool with another key (`keystore` made once with `dname`, as the debug one): a fixture signed by it is a different signer (the signer-mismatch row).
    pub fn with_keystore(&self, jdk: &Path, keystore: &Path, dname: &str) -> Result<Signer> {
        make_keystore(&jdk.join("bin"), keystore, dname)?;
        Ok(Signer {
            jar: self.jar.clone(),
            keystore: keystore.to_owned(),
            java: self.java.clone(),
            rotated_from: None,
        })
    }

    /// `new` with the lineage this key -> `new` (`apksigner rotate`, written to `lineage`): this key keeps apksigner's default capabilities, AUTH as `auth` says.
    pub fn rotated_to(&self, new: &Signer, lineage: &Path, auth: bool) -> Result<Signer> {
        host_art::exec(
            self.tool()
                .args(["rotate", "--out"])
                .arg(lineage)
                .arg("--old-signer")
                .args(ks_args(&self.keystore))
                .args(["--set-auth", if auth { "true" } else { "false" }])
                .arg("--new-signer")
                .args(ks_args(&new.keystore)),
            "apksigner rotate",
        )?;
        Ok(Signer {
            rotated_from: Some((self.keystore.clone(), lineage.to_owned())),
            ..new.clone()
        })
    }

    /// `java -cp <jar> ApkSignerTool`.
    fn tool(&self) -> Command {
        let mut c = Command::new(&self.java);
        c.arg("-cp").arg(&self.jar).arg(APK_SIGNER_MAIN);
        c
    }

    /// Signs `apk` in place (`apksigner sign`, after zipalign as apksigner requires).
    pub fn sign(&self, apk: &Path) -> Result<()> {
        let mut c = self.tool();
        c.arg("sign");
        if let Some((old, lineage)) = &self.rotated_from {
            // 28 = the first platform with lineages: without it apksigner writes the rotated key for API 33+ only (a v3.1 block)
            c.args(ks_args(old))
                .arg("--next-signer")
                .args(ks_args(&self.keystore))
                .arg("--lineage")
                .arg(lineage)
                .args(["--rotation-min-sdk-version", "28"]);
        } else {
            c.args(ks_args(&self.keystore));
        }
        host_art::exec(c.arg(apk), "apksigner sign")
    }

    /// The SHA-256 of `apk`'s signing certificate as `apksigner verify --print-certs` prints it (`Signer #1 certificate SHA-256 digest: <hex>`): a value from AOSP's tool, not from our code.
    pub fn cert_sha256(&self, apk: &Path) -> Result<String> {
        let out = host_art::output(
            self.tool().args(["verify", "--print-certs"]).arg(apk),
            "apksigner verify",
        )?;
        out.lines()
            .find_map(|l| l.strip_prefix("Signer #1 certificate SHA-256 digest: "))
            .map(|h| h.trim().to_owned())
            .context("apksigner verify printed no Signer #1 SHA-256 digest")
    }
}

impl Runtime {
    /// Stages ART into `<out>/<key>-art` and the test fonts into `<out>/<key>-fonts`, builds the cargo binaries, checks every input exists. `key` is the gate's work dir name (`<out>/<key>`): the runtime stages beside that dir, never into it, because a gate may wipe its own work dir. `gate` names the caller in gate_goals.rs GATES:
    /// the build dir is refused up front unless built with its goals.
    pub fn new(
        root: &Path,
        gate: &str,
        host: &str,
        out: Option<&Path>,
        java_out: Option<&Path>,
        key: &str,
        verbose: bool,
    ) -> Result<Runtime> {
        let layout = Layout::of(root)?;
        let out = crate::build_state::gate_out(root, out, host, gate)?;
        // check_gates.rs `runtime_work` reads this line: which work dir the row's runtime staged under
        println!("runtime: work={key}");
        // a cross host's graph builds its own Java outputs and build-side tools (aapt2 under `build/`) into its out dir; the build dir's are the build machine's graph's
        let java_out = match (java_out, xtask::native::cross_host_of(root, &out)?) {
            (None, Some(_)) => out.clone(),
            (java_out, _) => out::out_dir(root, java_out)?,
        };
        let stage = format!("{key}-art");
        let property_service = crate::gate_build::property_service(root, &out)?;
        let mut art = xtask::timing::phase("runtime: host art", || {
            HostArt::new(
                root,
                host,
                Some(&java_out),
                &out,
                &stage,
                &property_service,
                verbose,
            )
        })?;
        // atld's zygote boots from the boot image at <art>/framework/<isa> (atld start_zygote)
        art.use_boot_image(root, &out, host)?;
        let servicemanager = out.join("device/servicemanager/servicemanager");
        ensure!(
            servicemanager.is_file(),
            "{} missing: build servicemanager",
            servicemanager.display()
        );
        let health = out.join("device").join(HEALTH_HAL).join(HEALTH_HAL);
        ensure!(
            health.is_file(),
            "{} missing: build the runtime goals",
            health.display()
        );
        let health_fragment = tree::shared_tree(&layout).join(HEALTH_FRAGMENT);
        ensure!(
            health_fragment.is_file(),
            "{} missing in the tree",
            health_fragment.display()
        );
        let services = packages::bin(root, &out, "atl-services", "atl-system-services")?;
        let am = packages::bin(root, &out, "atl-services", "atl-am")?;
        let screencap = packages::bin(root, &out, "atl-services", "atl-screencap")?;
        let built = crate::gate_build::ensure(root, &out, &[crate::gate_build::Group::Release])?;
        let binderd = built.bin("atl-binderd");
        let sandbox = built.bin("atl-sandbox");
        // shown in the sandbox as flatpak-spawn (atl_broker::webspawn::SHIM_AT), the name WebKit runs
        let flatpak_spawn = built.bin("atl-flatpak-spawn");
        let labwc_setup = built.bin("atl-labwc-setup");
        let atld = built.bin("atld");
        let installer = packages::bin(root, &out, "atl-app-launcher", "atl-installer")?;
        let artd = packages::bin(root, &out, "atl-artd", "atl-artd")?;
        let api_impl = host_art::api_impl_dex(&java_out);
        ensure!(
            api_impl.is_file(),
            "no api-impl dex {}: `cargo xtask native` builds it with the Java goals",
            api_impl.display()
        );
        let apk = ApkTools::new(root, host, &out, &java_out)?;
        let framework_res = java_out.join(FRAMEWORK_RES);
        ensure!(
            framework_res.is_file(),
            "missing input {}",
            framework_res.display()
        );
        let fonts_dir = out.join(format!("{key}-fonts"));
        let fonts = crate::test_fonts::stage(&layout, &fonts_dir, crate::test_fonts::ROBOTO.2)?;
        let keychars = tree::keyboards(&layout);
        let mut platform_files = platform_rows(&out, &layout.src().join("aosp"))?;
        let soong_zip = host_art::build_tool(root, "soong_zip")?;
        let default_cert = xtask::keys::role_files(&xtask::keys::dev_dir(&layout), OTA_CERT_ROLE).0;
        platform_files.push(otacerts_row(&out, key, &soong_zip, &default_cert)?);
        platform_files.push(settings_provider_row(&out)?);
        platform_files.extend(provision_rows(&out, &layout.src().join("aosp"))?);
        platform_files.push(webview_provider_row(&out)?);
        platform_files.extend(sepolicy_rows(&out)?);
        platform_files.extend(aconfig_storage_rows(&out)?);
        platform_files.extend(compat_config_rows(&out)?);
        for (file, _) in atl::KEYBOARD_FILES {
            let path = keychars.join(file);
            ensure!(path.is_file(), "missing input {}", path.display());
        }
        let native_bridge = built.staged_dir(crate::gate_build::NATIVE_BRIDGE_DIR);
        let platform_module = built.staged_dir(crate::ui_module::DIR);
        // the staged files, for this out's host: the only gate on a cross host's (riscv64) UI modules, which `xtask check` does not build
        xtask::gtk_imports::check_staged(root, &platform_module)?;
        let arches = crate::arches::load(root)?;
        let abis = device_abis(&arches, host)?;
        let guest_bits = arches
            .iter()
            .filter(|(_, a)| a.guest.is_some())
            .map(|(isa, a)| (isa.clone(), a.pointer_bits))
            .collect();
        let licenses = crate::licenses::load(root, &crate::sources::load(root)?.upstream_names())?;
        let test_only = crate::licenses::test_only_outputs(&licenses, &out)?;
        let llvm_lib = remote::llvm_lib_dir(root, &out)?;
        let identity = crate::arches::identity(root, host)?;
        let mut sources = std::collections::BTreeMap::from([
            (Input::Atld, atld),
            (Input::Binderd, binderd),
            (Input::Sandbox, sandbox),
            (Input::FlatpakSpawn, flatpak_spawn),
            (Input::Servicemanager, servicemanager),
            (Input::Services, services),
            (Input::Am, am),
            (Input::Screencap, screencap),
            (Input::Installer, installer),
            (Input::InstallerClassPath, api_impl),
            (Input::Artd, artd),
            (Input::Launcher, art.launcher.clone()),
            (Input::ArtRoot, art.art.clone()),
            (Input::ArtLibDir, art.lib_path.clone()),
            (Input::NativeBridgeLibDir, native_bridge),
            (Input::PlatformModuleDir, platform_module),
            (Input::NssDir, built.staged_dir(crate::gate_build::NSS_DIR)),
            (Input::FrameworkRes, framework_res),
            (Input::BuildProp, art.build_prop.clone()),
            (Input::FontData, fonts.font_data.clone()),
            (Input::Health, health),
            (Input::HealthFragment, health_fragment),
        ]);
        let install = atl::Tree::from_sources(&[], |input| sources.remove(&input))?;
        let rt = Runtime {
            llvm_lib,
            gate: gate.to_owned(),
            tree: tree::shared_tree(&layout),
            test_only,
            install,
            abis,
            guest_bits,
            art,
            out,
            host: host.to_owned(),
            java_out,
            apk,
            labwc_setup,
            webspawn: true,
            loose_web: false,
            no_webview_join: false,
            fonts,
            fonts_dir,
            desktop_fonts: false,
            keychars,
            gl_driver: Vec::new(),
            fixture_files: Vec::new(),
            native_bridge_guest: Vec::new(),
            platform_files,
            headless_pointer: None,
            monitor: None,
            declared: None,
            ui: None,
            desktop_env: Vec::new(),
            app_env: Vec::new(),
            audio_service: true,
            audio_break_cblk: false,
            media_player_service: true,
            audio_break_mix: false,
            pipewire_remote: None,
            pulse_server: PulseServer::Absent,
            stream_target: StreamTarget::OwnSink,
            own_sink: Default::default(),
            wayland: None,
            app_seccomp: true,
            break_render_path: false,
            break_vk_driver_files: false,
            ime_death_link: true,
            new_intent: true,
            empty_process_grace_ms: None,
            autostart: Vec::new(),
            activity_result: true,
            hold_attach_launch: None,
            intent_sender_start: true,
            bind_service: true,
            job_runner: true,
            account_add: true,
            invalidate_owner_check: false,
            grant_notifications: true,
            network_as_wifi: true,
            skip_setup_wizard: true,
            relaunch_after_update: true,
            partial_multi_arch: true,
            back_finish: true,
            close_task: true,
            root_back_close: false,
            orientation_unresizeable: false,
            sensor_service: true,
            omitted_services: Vec::new(),
            tilt_keys: TiltKeys::Off,
            block_ads: atl::BlockAds::Off,
            in_app_purchases: atl::InAppPurchases::On,
            tilt_args: Vec::new(),
            atld_args: Vec::new(),
            landlock: atl_broker::Landlock::Required,
            mouse_touch: false,
            esc_back: false,
            follow_desktop_theme: false,
            idle_exit: IdleExit::Never,
            fake_devices: None,
            offline: false,
            routed: false,
            hosts: None,
            default_route: true,
            site: remote::Site::Host,
            data_root: None,
            desktop_sync: true,
            agent_binary: false,
        };
        // every app process's code meets the guest linker (app classloaders are bridged), so every run places the host ISA's guest; it exists only on an identity host (arches.toml `identity`), elsewhere guests are foreign
        if identity {
            rt.with_native_bridge_guest(host)
        } else {
            Ok(rt)
        }
    }

    /// Runs atld on `site` (remote.rs): a target's copy of this runtime's bundle, instead of this host.
    pub fn with_site(mut self, site: remote::Site) -> Self {
        self.site = site;
        self
    }

    /// The record (and so the bundle) carries this harness binary: a remote run's agent (remote.rs `Agent`) runs as it on the target. Only those runs: it is ~120 MB.
    pub fn with_agent_binary(mut self) -> Self {
        self.agent_binary = true;
        self
    }

    /// atld's data root is the caller's dir `dir` (`--data-root`): the run neither empties nor removes it (run-apk empties a fresh one itself; `--reuse-data-root` and `--user-data` keep it). Gates keep a fresh one ([`fresh_data_root`]).
    pub fn with_data_root(mut self, dir: &Path) -> Self {
        self.data_root = Some(dir.to_path_buf());
        self
    }

    /// The persistent data root set by [`Runtime::with_data_root`], if any.
    pub fn data_root(&self) -> Option<&Path> {
        self.data_root.as_deref()
    }

    /// [`Runtime::with_data_root`] for a runtime the caller holds: the next starts keep `dir` (None: a fresh `<root>.data` per start again, removed at each start).
    pub fn set_data_root(&mut self, dir: Option<&Path>) {
        self.data_root = dir.map(Path::to_path_buf);
    }

    /// Also starts keystore2 and AOSP's Rust software KeyMint HAL (gate_goals.rs `keystore`), declared by their own Android.bp `vintf_fragment_modules` files from the tree: keystore2's in /system, the HAL's keymint / sharedsecret / secureclock in /vendor.
    pub fn with_keystore(mut self, root: &Path) -> Result<Self> {
        let bin = |module: &str| -> Result<PathBuf> {
            let p = self.out.join("device").join(module).join(module);
            ensure!(
                p.is_file(),
                "{} missing: build native goal `{module}` (`native --for keystore`)",
                p.display()
            );
            Ok(p)
        };
        let tree = tree::shared_tree(&Layout::of(root)?);
        let mut sources = std::collections::BTreeMap::from([
            (Input::Keystore2, bin(KEYSTORE2)?),
            (Input::Keymint, bin(KEYMINT_HAL)?),
        ]);
        for (input, file) in KEYSTORE_FRAGMENTS {
            let f = tree.join(file);
            ensure!(f.is_file(), "{} missing in the tree", f.display());
            sources.insert(input, f);
        }
        self.install
            .add_component(atl::Component::Keystore, |input| sources.remove(&input))?;
        Ok(self)
    }

    /// Also starts the graphics allocator HAL under atld (`--gralloc`): the allocator `xtask native` built, and `mapper.atl.so` installed in `<out>/gralloc/lib`, which joins every process's library path.
    /// Needs a DRM device that allocates (atld names what is missing when it does not start).
    pub fn with_gralloc(mut self, root: &Path) -> Result<Self> {
        let allocator = packages::bin(
            root,
            &self.out,
            "atl-gralloc-service",
            "atl-gralloc-allocator",
        )?;
        let lib = crate::gralloc::stage_mapper(root, &self.out)?;
        let mut sources = std::collections::BTreeMap::from([
            (Input::Gralloc, allocator),
            (Input::MapperDir, lib),
            (
                Input::GpuProbe,
                cargo_bin(root, &self.out, "atl-egl-probe")?,
            ),
            (
                Input::VkProbe,
                cargo_bin(root, &self.out, "atl-vulkan-driver-probe")?,
            ),
        ]);
        self.install
            .add_component(atl::Component::Gpu, |input| sources.remove(&input))?;
        Ok(self)
    }

    /// Also builds and places the GL driver (`libEGL_atl.so` + `libGLESv2_atl.so` over the host's EGL, egl_driver.rs `placement`) where AOSP's libEGL loader finds it: /vendor/lib64/egl and `ro.hardware.egl` in /vendor/build.prop; ANGLE's ES1 library there as `libGLESv1_CM_atl.so` (the driver's ES1 contexts, atl-egl-driver es1.rs).
    /// Also the fronts at Loader.cpp's `SYSTEM_LIB_PATH` (`/system/lib64` in LP64): it dlopens them there as the "wrapper" libraries (`load_wrapper`) and aborts without them; the links name the files already loaded, so glibc returns the loaded copy (same inode).
    pub fn with_gl_driver(self, root: &Path) -> Result<Self> {
        self.with_gl_driver_breaks(root, &[])
    }

    /// [`Self::with_gl_driver`] with the driver built with deliberate breaks `breaks` (atl-egl-driver build.rs `BREAKS`; a gate's red run).
    pub fn with_gl_driver_breaks(mut self, root: &Path, breaks: &[String]) -> Result<Self> {
        let mut files = crate::egl_driver::placement(root, &self.out, breaks)?;
        let system_lib = atl_android_paths::SYSTEM_LIB;
        for &m in GL_FRONTS.iter().chain(ANGLE_FRONTS.iter()) {
            let lib = gl_front(&self.out, m);
            ensure!(
                lib.is_file(),
                "missing input {}: build native goal `{m}` (with_gl_driver needs all of {GL_FRONTS:?})",
                lib.display(),
            );
            files.push((lib, format!("{system_lib}/{m}.so")));
        }
        files.push((gl_front(&self.out, ANGLE_GLES1), es1_driver_lib()));
        self.gl_driver = files;
        Ok(self)
    }

    /// The GL driver without its ES1 library (`xtask test es1-angle`'s break): ES1 contexts must then fail named, not call the fronts.
    pub fn without_es1_driver_lib(mut self) -> Self {
        let at = es1_driver_lib();
        self.gl_driver.retain(|(_, a)| *a != at);
        self
    }

    /// Restages the test fonts with `family` preferred for sans-serif (the font gate's deliberate break: the mono font).
    pub fn with_sans_serif(mut self, layout: &Layout, family: &str) -> Result<Self> {
        self.fonts = crate::test_fonts::stage(layout, &self.fonts_dir, family)?;
        self.install
            .set(Input::FontData, self.fonts.font_data.clone());
        Ok(self)
    }

    /// The user's launch (run-apk, local or remote): atld sees the desktop as an installed atld does, one builder so no run-apk path takes only part of it (remote run-apk once missed the fonts and read the pinned set on the target).
    /// - fonts: the desktop's own fontconfig config, not the pinned set (no CJK, emoji or other script face: that text was boxes). Gates keep the pinned set: their text must not depend on the host.
    /// - audio: the session's routing (WirePlumber's default sink) and the session's `PULSE_SERVER`, set or unset: the login environment's audio server choice holds (Linux convention). A muted
    ///   user launch (remote run-apk without `--audible`) names its sink after this ([`Runtime::with_remote_audio_sink`]).
    pub fn for_user_launch(mut self) -> Self {
        self.desktop_fonts = true;
        self.pulse_server = PulseServer::Session;
        self.stream_target = StreamTarget::Session;
        self
    }

    /// The pinned set's FONTCONFIG_FILE and font files, unless [`Runtime::for_user_launch`]: (conf, files).
    fn pinned_fonts(&self) -> Option<(&Path, &[PathBuf])> {
        (!self.desktop_fonts).then_some((self.fonts.conf.as_path(), self.fonts.files.as_slice()))
    }

    /// Also places the guest `xtask native --native-bridge <isa>` built where the NativeBridge core starts it (atl-native-bridge `Config::installed`): the linker + app_process (atl-android-paths `native_bridge_exes`) under `native_bridge_bin`, the guest libraries under `native_bridge_lib`.
    /// [`Runtime::new`] places the host ISA's guest (identity hosts); callers add a foreign ISA's, which also needs its engine ([`Runtime::with_qemu_engine`]). Each call adds one ISA's guest.
    /// A foreign ISA's files are read from its own graph dir (native::graph_dir); run-apk checks that graph first (build_state::foreign_out).
    pub fn with_native_bridge_guest(mut self, isa: &str) -> Result<Self> {
        let bits = *self
            .guest_bits
            .get(isa)
            .with_context(|| format!("{isa}: no [guest] row in arches.toml"))?;
        let (guest, hosts) = nb_guest_rows(&self.out, &self.host, isa, bits)?;
        for (host, at) in hosts {
            if !self.platform_files.iter().any(|(_, a)| *a == at) {
                self.platform_files.push((host, at));
            }
        }
        self.native_bridge_guest.extend(guest);
        Ok(self)
    }

    /// The device's ABIs, preferred first ([`device_abis`]).
    pub fn abis(&self) -> &[SupportedAbi] {
        &self.abis
    }

    /// Foreign guest `isa` as a gate or an install holds it: its native-bridge graph checked first for `gate` (build_state.rs `foreign_out`), then its guest files and its QEMU engine.
    pub fn with_foreign_engine(self, root: &Path, isa: &str, gate: &str) -> Result<Self> {
        crate::build_state::foreign_out(root, &self.out, &self.host, isa, gate)?;
        self.with_native_bridge_guest(isa)?
            .with_qemu_engine(root, isa)
    }

    /// Also places the QEMU engine of foreign guest ISA `isa` (test images only, [`qemu_engine_files`]): gate_build.rs `qemu_engine` (the record's in a row, else built here), then the isa gate of the cross host.
    pub fn with_qemu_engine(mut self, root: &Path, isa: &str) -> Result<Self> {
        let engine = crate::gate_build::qemu_engine(root, &self.host, isa)?;
        if let Some(c) = crate::qemu::plan_on(root, isa, Some(&self.host), None, true)?.cross {
            crate::qemu::isa_gate_cross(root, &c, &engine.so, "engine-so")?;
        }
        self.platform_files
            .extend(qemu_engine_files(isa, &engine.so, &engine.boot));
        // the guest cpuinfo atld binds over translated apps' /proc/cpuinfo: the probe beside the boot executable, run by atl-engine-cpuinfo
        self.platform_files
            .push((engine.cpuinfo, atl_android_paths::engine_cpuinfo(isa)));
        self.install.set(
            Input::CpuinfoProbe,
            cargo_bin(root, &self.out, "atl-engine-cpuinfo")?,
        );
        Ok(self)
    }

    /// The cpuinfo break (`test app --cpuinfo-break`): atld gets no `--cpuinfo-probe`, so translated apps' host readers see the host's /proc/cpuinfo.
    pub fn without_cpuinfo(mut self) -> Self {
        self.install.remove(Input::CpuinfoProbe);
        self
    }

    /// The C12 break (`test app --drop-nb-lib`): leaves the NB_LIBS file `file` out of the guest's lib dir, so a guest load that needs it fails naming it. Errors when no placed file has that name.
    pub fn without_nb_lib(mut self, file: &str) -> Result<Self> {
        let at = format!("/{file}");
        let before = self.native_bridge_guest.len();
        self.native_bridge_guest
            .retain(|(_, dst)| !dst.ends_with(at.as_str()));
        ensure!(
            self.native_bridge_guest.len() < before,
            "--drop-nb-lib {file}: no placed native-bridge file of that name"
        );
        Ok(self)
    }

    /// The framework-JNI breaks (`test app --soundpool-break`, `--mediaplayer-break`): unlinks `file` from the staged ART lib dir, so every app process's dlopen of it fails. stage_art restages that dir on every run, so the break lasts one run.
    pub fn without_art_lib(self, file: &str) -> Result<Self> {
        let at = self.art.lib_path.join(file);
        std::fs::remove_file(&at).with_context(|| format!("unlinking {}", at.display()))?;
        Ok(self)
    }

    /// The NativeBridge core built with deliberate break `feature` (`atl-native-bridge/break-<name>`; a gate's red run): atld is given a staging dir of its own, so the shipped library is untouched.
    pub fn with_native_bridge_break(mut self, root: &Path, feature: &str) -> Result<Self> {
        let dir = xtask::cdylib::stage_with(
            root,
            &self.out,
            "atl-native-bridge",
            "native-bridge-broken/lib",
            atl_native_bridge::LIBRARY,
            &[feature],
        )?;
        self.install.set(Input::NativeBridgeLibDir, dir);
        Ok(self)
    }

    /// The provisioning break (`test app --provision-break`): the run places no Provision ([`provision_rows`]), so nothing sets DEVICE_PROVISIONED and USER_SETUP_COMPLETE.
    pub fn without_provision(mut self) -> Self {
        let at = format!("/{PROVISION}");
        self.platform_files.retain(|(_, a)| *a != at);
        self
    }

    /// The settings provider break (`test app --settings-provider-break`): the run places no SettingsProvider ([`settings_provider_row`]), so no package declares the `settings` authority.
    pub fn without_settings_provider(mut self) -> Self {
        let at = format!("/{SETTINGS_PROVIDER}");
        self.platform_files.retain(|(_, a)| *a != at);
        self
    }

    /// Red control: `host` as the image's service access table instead of the build's (keystore gate `--break-allow-all`).
    pub fn with_service_access(mut self, host: PathBuf) -> Self {
        let at = atl_android_paths::SERVICE_ACCESS;
        self.platform_files.retain(|(_, a)| a != at);
        self.platform_files.push((host, at.to_owned()));
        self
    }

    /// `args` on atld's command line too.
    pub fn with_atld_args(mut self, args: &[&str]) -> Self {
        self.atld_args = args.iter().map(|a| (*a).to_owned()).collect();
        self
    }

    /// The run's build.prop (`--build-prop`) with `line` added, written into `dir`: a property the gate sets for the whole system.
    pub fn with_build_prop_line(mut self, dir: &Path, line: &str) -> Result<Self> {
        let given = self.install.path(Input::BuildProp)?;
        let text = std::fs::read_to_string(given)
            .with_context(|| format!("reading {}", given.display()))?;
        std::fs::create_dir_all(dir)?;
        let path = dir.join("build.prop");
        std::fs::write(&path, format!("{text}\n{line}\n"))?;
        self.install.set(Input::BuildProp, path);
        Ok(self)
    }

    /// Places a gate's fixture file `host` at `at` (a /system or /vendor path) in every app sandbox.
    pub fn with_fixture_file(mut self, host: PathBuf, at: &str) -> Self {
        self.fixture_files.push((host, at.to_owned()));
        self
    }

    /// Feeds atld a headless pointer script (format: atl-composer `input::parse_script`); the app injects it after its first frame. Only the input gate sets it.
    pub fn with_headless_pointer(mut self, script: &str) -> Self {
        self.headless_pointer = Some(script.to_owned());
        self
    }

    /// The monitor the run starts on (atld `--monitor`, `WxH@hz,dpi,rotation`): the window's own report replaces it at the window's entry.
    pub fn with_monitor(mut self, monitor: String) -> Self {
        self.monitor = Some(monitor);
        self
    }

    /// The display the run's apps see, declared in dp (atld `--declare-display`, `WxH`).
    pub fn with_declare_display(mut self, declared: String) -> Self {
        self.declared = Some(declared);
        self
    }

    /// The app processes' UI mode (atld `--ui`, value `gtk`): every app process presents into a GTK window. Only the `gtk` window stage sets it.
    pub fn with_ui(mut self, mode: &str) -> Self {
        self.ui = Some(mode.to_owned());
        self
    }

    /// `vars` in atld's environment, as a desktop launcher sets them (GPU offload: `__NV_PRIME_RENDER_OFFLOAD`, `DRI_PRIME`); atld's processes inherit them. Test-environment setup: the product reads none of them.
    pub fn with_desktop_env(mut self, vars: &[(String, String)]) -> Self {
        self.desktop_env = vars.to_vec();
        self
    }

    /// `vars` (`KEY=VALUE`) in every app process's environment, atld `--app-env`: test-environment setup (e.g. `LD_DEBUG=bindings`); the product reads none of them.
    pub fn with_app_env(mut self, vars: &[String]) -> Self {
        self.app_env = vars.to_vec();
        self
    }

    /// The app runtime's deliberate break `feature` (`<crate>/break-<rule>` of a crate the launcher's cdylib links: the composer, the input method; a deliberate-failure run): the staged ART lib dir's
    /// app runtime is replaced by one built with that feature (packages.rs `build_with_breaks`).
    /// stage_art restages that dir on every run (as [`Self::without_art_lib`]), so the break lasts one run; the shipped library is never touched.
    pub fn with_ui_break(self, root: &Path, feature: &str) -> Result<Self> {
        let launcher = self
            .art
            .launcher
            .file_name()
            .and_then(|n| n.to_str())
            .context("the launcher's file name")?;
        let release =
            packages::build_with_breaks(root, &self.out, launcher, &[feature.to_owned()])?;
        let at = self.art.lib_path.join(crate::launcher_closure::RUNTIME);
        std::fs::remove_file(&at).with_context(|| format!("unlinking {}", at.display()))?;
        std::fs::copy(release.join(crate::launcher_closure::RUNTIME), &at)
            .with_context(|| format!("placing the faulted {}", at.display()))?;
        Ok(self)
    }

    /// atld starts with `--no-desktop-sync` (desktop_entry.rs `--break-sync`, test only).
    pub fn without_desktop_sync(mut self) -> Self {
        self.desktop_sync = false;
        self
    }

    /// Apps start with `--no-audio-service`: they serve neither AudioFlinger nor AudioPolicyService (audio_app.rs `--break-serve`, test only).
    pub fn without_audio_service(mut self) -> Self {
        self.audio_service = false;
        self
    }

    /// Every device ABI maps to the host's instruction set, so the broker passes the host ISA for a foreign-ABI app (run-apk `--break-isa`, test only): its translated-ISA check must go red.
    pub fn with_broken_instruction_set(mut self) -> Self {
        let host = self.abis[0].isa.clone();
        for a in &mut self.abis {
            a.isa.clone_from(&host);
        }
        self
    }

    /// Apps start with `--break-cblk`: their AudioFlinger allocates each track's region one buffer short, so createTrack refuses it (audio_app.rs `--break-cblk`, test only).
    pub fn with_broken_cblk(mut self) -> Self {
        self.audio_break_cblk = true;
        self
    }

    /// Apps start with `--no-media-player-service`: they serve no media.player (app.rs `--media-player-break`, test only).
    pub fn without_media_player_service(mut self) -> Self {
        self.media_player_service = false;
        self
    }

    /// Apps start with `--break-mix`: their AudioFlinger's mixer plays silence, so no track reaches the sink (audio_app.rs `--break-mix`, test only).
    pub fn with_broken_mix(mut self) -> Self {
        self.audio_break_mix = true;
        self
    }

    /// atld starts with `PIPEWIRE_REMOTE` = `socket`: the desktop's audio server is that socket (audio_app.rs `--unreachable`, test only).
    pub fn with_pipewire_remote(mut self, socket: PathBuf) -> Self {
        self.pipewire_remote = Some(socket);
        self
    }

    /// Atld's WAYLAND_DISPLAY, an absolute socket path, which the app processes inherit: the window gate's proxy.
    pub fn with_wayland(mut self, socket: &Path) -> Self {
        self.wayland = Some(socket.to_owned());
        self
    }

    /// Apps start without the app seccomp filter (atld `--no-app-seccomp`): the deliberate-failure check of the thread-priority rule (seccomp.rs).
    pub fn without_app_seccomp(mut self) -> Self {
        self.app_seccomp = false;
        self
    }

    /// atld `--break-render-path`: each render-path candidate is probed without its nodes, so the run must fall back to the baseline.
    pub fn with_broken_render_path(mut self) -> Self {
        self.break_render_path = true;
        self
    }

    /// atld `--break-vk-driver-files`: the Vulkan loader check runs without the run's driver list, so a host with an ICD outside the set must fail the run, naming it.
    pub fn with_broken_vk_driver_files(mut self) -> Self {
        self.break_vk_driver_files = true;
        self
    }

    /// The run places none of [`FEATURE_FILES`]: SystemConfig then holds only atld's host features, so the app gate's features row (always-present feature) must fail.
    pub fn without_feature_files(mut self) -> Self {
        self.platform_files.retain(|(host, _)| {
            host.file_name()
                .is_none_or(|n| !FEATURE_FILES.iter().any(|f| n == *f))
        });
        self
    }

    /// The run places nothing below /metadata/aconfig ([`aconfig_storage_rows`]), so the app gate's aconfig row must fail.
    pub fn without_aconfig_storage(mut self) -> Self {
        let below = format!("{}/", atl_android_paths::ACONFIG_STORAGE);
        self.platform_files
            .retain(|(_, at)| !at.starts_with(&below));
        self
    }

    /// atld without the apps' web-process channel (no `--flatpak-spawn`): the app gate's WebView sandbox break.
    pub fn without_webspawn(mut self) -> Self {
        self.webspawn = false;
        self
    }

    /// atld's web processes start with user namespaces below their own and the host's network (`--loose-web-process`): the webview gate's confinement break.
    pub fn with_loose_web_processes(mut self) -> Self {
        self.loose_web = true;
        self
    }

    /// atld writes the host features without its web engine probe's result (`--break-no-join-webview`): the deliberate break of the probes' joins.
    pub fn without_webview_join(mut self) -> Self {
        self.no_webview_join = true;
        self
    }

    /// Every stream the run creates plays into `routing`'s sink, never the session's: atld's own PipeWire streams by target (`PIPEWIRE_PROPS`), the web process's pulse streams through the
    /// run's pulse server when `routing` has one ([`crate::audio_pcm::Routing::with_pulse`]). For runs nobody listens to: gates and driven runs.
    pub fn with_audio_routing(mut self, routing: &crate::audio_pcm::Routing) -> Self {
        self.stream_target = StreamTarget::Props(routing.stream_props());
        if let Some(server) = routing.pulse_server() {
            self.pulse_server = PulseServer::Named(server);
        }
        self
    }

    /// A remote run's muted routing (remote.rs `RunAudio`): every PipeWire stream targets `sink`, the null sink the target makes for the run (audio_pcm.rs `holder_sh`). No pulse server
    /// of the run's own runs there, so the web process gets none ([`Runtime::without_pulse_server`]): its sound fails instead of reaching the session's sink.
    pub fn with_remote_audio_sink(mut self, sink: &str) -> Self {
        self.stream_target = StreamTarget::Props(crate::audio_pcm::stream_props(sink));
        self.without_pulse_server()
    }

    /// atld starts with `PULSE_SERVER` naming a socket that does not exist: the desktop has no pulse server, so `share-sound` grants the web process nothing (every run's default; the window
    /// gate's webview sound break).
    pub fn without_pulse_server(mut self) -> Self {
        self.pulse_server = PulseServer::Absent;
        self
    }

    /// Removes the web engine module from the run's library dir (staged anew by every [`Runtime::new`]): a host without WebKit, for the app gate's engine break.
    pub fn without_webview_engine(self) -> Result<Self> {
        let module = self
            .out
            .join("ui-module-lib")
            .join(crate::ui_module::WEBVIEW_MODULE_FILE);
        std::fs::remove_file(&module).with_context(|| format!("removing {}", module.display()))?;
        Ok(self)
    }

    /// The first installed package's uid on a fresh run of this runtime: [`FIRST_APP_UID`] plus one per placed [`OWN_APP_ID_ROWS`] package (with the default rows: the WebView provider takes 10001,
    /// so 10002). A row that sees another uid has caught the allocator handing out a taken or wrong id.
    pub fn first_app_uid(&self) -> u32 {
        let own = self.placed(&OWN_APP_ID_ROWS);
        FIRST_APP_UID + u32::try_from(own).expect("a handful of platform rows")
    }

    /// The platform packages of the boot scan (PackageManagerService scanSystemDirs) this runtime places: framework-res (package `android`, every run) + [`PACKAGE_ROWS`] (by default the settings
    /// provider, Provision and the WebView provider) = 4. A gate's own placed fixture APKs come on top.
    pub fn platform_packages(&self) -> usize {
        1 + self.placed(&PACKAGE_ROWS)
    }

    /// How many of `rows` (install paths below a partition) the run places.
    fn placed(&self, rows: &[&str]) -> usize {
        self.platform_files
            .iter()
            .filter(|(_, at)| rows.iter().any(|row| at.ends_with(&format!("/{row}"))))
            .count()
    }

    /// The billing-unavailable desktop adaptation (M62 D1; `run-apk --billing-unavailable`): the run places the responder `com.android.vending` ([`vending_row`]), so a Play Billing client binds it
    /// and reads "billing unavailable". Off unless a run asks: without it the run holds no vending package, exact AOSP without Play.
    /// Not placed beside a user-supplied import (plan U1b): a genuine Play Store there would be a second `com.android.vending`.
    pub fn with_billing_unavailable(mut self) -> Result<Self> {
        let imported = self
            .data_root
            .as_deref()
            .is_some_and(|d| atl_data_root::partitions_dir(d).is_dir());
        if !imported {
            self.platform_files.push(vending_row(&self.out)?);
        }
        Ok(self)
    }

    /// Whether the run places the billing stub ([`Runtime::with_billing_unavailable`]).
    pub fn places_vending(&self) -> bool {
        self.platform_files
            .iter()
            .any(|(_, a)| a.ends_with(VENDING))
    }

    /// The WebView provider break (`test app --webview-provider-break`): the run places no provider package ([`webview_provider_row`]), so webviewupdate has no current package.
    pub fn without_webview_provider(mut self) -> Self {
        let at = format!("{}/{WEBVIEW_PROVIDER}", atl_android_paths::PRODUCT);
        self.platform_files.retain(|(_, a)| *a != at);
        self
    }

    /// Input method clients get no death link (atld `--no-ime-death-link`): the ime gate's death sub-gate must then fail.
    pub fn without_ime_death_link(mut self) -> Self {
        self.ime_death_link = false;
        self
    }

    /// The services refuse a start that would reuse an instance (atld `--no-new-intent`): the start-finish stage's new-intent sub-gate must then fail.
    pub fn without_new_intent(mut self) -> Self {
        self.new_intent = false;
        self
    }

    /// The headless empty grace, ms (atld `--empty-process-grace-ms`): a short one lets a gate see an explicit broadcast's receiver process end (services' empty-headless rule).
    pub fn with_empty_process_grace(mut self, ms: u64) -> Self {
        self.empty_process_grace_ms = Some(ms);
        self
    }

    /// The packages that get LOCKED_BOOT_COMPLETED and BOOT_COMPLETED at start (atld `--autostart`, decision D2); the others are opted out for the run.
    pub fn with_autostart(mut self, packages: &[&str]) -> Self {
        self.autostart = packages.iter().map(|p| (*p).to_owned()).collect();
        self
    }

    /// Starts owe their callers no result (atld `--no-activity-result`): the app gate's result sub-gate must then fail.
    pub fn without_activity_result(mut self) -> Self {
        self.activity_result = false;
        self
    }

    /// Records waiting for the process `process` are never launched at its attach (atld `--hold-attach-launch`): a start into it never runs, so the app gate's cross-package rows must fail.
    pub fn holding_attach_launch(mut self, process: &str) -> Self {
        self.hold_attach_launch = Some(process.to_owned());
        self
    }

    /// startActivityIntentSender starts nothing (atld `--no-intent-sender-start`): the app gate's intent-sender row must then fail.
    pub fn without_intent_sender_start(mut self) -> Self {
        self.intent_sender_start = false;
        self
    }

    /// Every bindService answers 0 (atld `--no-bind-service`): the app gate's bound-service and jobscheduler lines must then fail.
    pub fn without_bind_service(mut self) -> Self {
        self.bind_service = false;
        self
    }

    /// The jobscheduler never runs a job (atld `--no-job-runner`): the app gate's jobscheduler line must then fail.
    pub fn without_job_runner(mut self) -> Self {
        self.job_runner = false;
        self
    }

    /// The account service adds no account (atld `--no-account-add`): the app gate's account rows must then fail.
    pub fn without_account_add(mut self) -> Self {
        self.account_add = false;
        self
    }

    /// invalidateAuthToken refuses a caller that does not manage the type (atld `--invalidate-owner-check`): the app gate's invalidate row must then fail.
    pub fn with_invalidate_owner_check(mut self) -> Self {
        self.invalidate_owner_check = true;
        self
    }

    /// atld `--grant-notifications false`: POST_NOTIFICATIONS starts denied (AOSP). The app gate's switch-off run expects the dismissed request (`[-1]`).
    pub fn without_grant_notifications(mut self) -> Self {
        self.grant_notifications = false;
        self
    }

    /// atld `--network-as-wifi false`: no FEATURE_WIFI, no `wifi` service, the host network as Ethernet (AOSP without Wi-Fi). The app gate's switch-off run.
    pub fn without_network_as_wifi(mut self) -> Self {
        self.network_as_wifi = false;
        self
    }

    /// atld `--skip-setup-wizard false`: the boot HOME is AOSP's resolution, a vendor setup wizard included.
    pub fn without_skip_setup_wizard(mut self) -> Self {
        self.skip_setup_wizard = false;
        self
    }

    /// atld `--relaunch-after-update false`: an app its own update killed stays stopped (AOSP).
    pub fn without_relaunch_after_update(mut self) -> Self {
        self.relaunch_after_update = false;
        self
    }

    /// atld `--partial-multi-arch false`: a multi-arch package of target SDK 35+ must carry libraries for every natively supported ABI width, else -131 (AOSP).
    pub fn without_partial_multi_arch(mut self) -> Self {
        self.partial_multi_arch = false;
        self
    }

    /// An unhandled Back finishes nothing (atld `--no-back-finish`): the dialog gate's back sub-gate must then fail.
    pub fn without_back_finish(mut self) -> Self {
        self.back_finish = false;
        self
    }

    /// Withhold CLOSE_TASK after a Task leaves while its process lives (atld `--no-close-task`): the tasks stage's toplevel count must then fail.
    pub fn without_close_task(mut self) -> Self {
        self.close_task = false;
        self
    }

    /// An unhandled root Back closes the root (atld `--root-back close`): the dialog gate's minimize sub-gate must then fail.
    pub fn with_root_back_close(mut self) -> Self {
        self.root_back_close = true;
        self
    }

    /// Orientation requests follow AOSP's rule (atld `--orientation-reshape unresizeable`): a resizeable activity's request leaves its window, so the orientation stage must fail.
    pub fn with_orientation_unresizeable(mut self) -> Self {
        self.orientation_unresizeable = true;
        self
    }

    /// The services do not register `sensorservice` (atld `--no-sensor-service`): SensorManager's wait must then be detected.
    pub fn without_sensor_service(mut self) -> Self {
        self.sensor_service = false;
        self
    }

    /// The services do not register `name` (atld `--omit-service`): its manager must then be null in the app.
    pub fn without_service(mut self, name: &str) -> Self {
        self.omitted_services.push(name.to_owned());
        self
    }

    /// atld `--mouse-touch true`: the left mouse button reaches the app as one finger (the desktop adaptation atld has on by default; a run without this asserts AOSP's mouse).
    pub fn with_mouse_touch(mut self) -> Self {
        self.mouse_touch = true;
        self
    }

    /// atld `--esc-back true`: the keyboard's map gains the Esc -> Back fallback (atld's default; a run without this asserts AOSP's map).
    pub fn with_esc_back(mut self) -> Self {
        self.esc_back = true;
        self
    }

    /// atld `--follow-desktop-theme true`: uiMode's night bits are the desktop's colour scheme, read from the settings portal on the run's session bus (atld's default; a run without this asserts AOSP's night NO).
    pub fn with_follow_desktop_theme(mut self) -> Self {
        self.follow_desktop_theme = true;
        self
    }

    /// atld `--idle-exit value`: `0` ends the run once the last app ended (atld's default with `--ui`; a run without this keeps atld until `stop`).
    pub fn with_idle_exit(mut self, value: IdleExit) -> Self {
        self.idle_exit = value;
        self
    }

    /// atld `--tilt-keys mode` with `extra` atld args, e.g. `--tilt-max-deg 30` (atld refuses them with `off`).
    pub fn with_tilt_keys(mut self, mode: TiltKeys, extra: &[String]) -> Self {
        self.tilt_keys = mode;
        self.tilt_args = extra.to_vec();
        self
    }

    /// atld `--landlock mode`.
    pub fn with_landlock(mut self, mode: atl_broker::Landlock) -> Self {
        self.landlock = mode;
        self
    }

    /// atld (and so every process it starts) sees `sys_bus` as `/sys/bus`, `udev_data` as `/run/udev/data` (the udev database), and the host's `/dev` plus each `(name, host node)` as `/dev/<name>`.
    pub fn with_fake_devices(
        mut self,
        sys_bus: PathBuf,
        udev_data: PathBuf,
        nodes: Vec<(String, PathBuf)>,
    ) -> Self {
        self.fake_devices = Some(FakeDevices {
            sys_bus,
            udev_data,
            nodes,
        });
        self
    }

    /// A routed run's atld and apps see `hosts` as `/etc/hosts` (a gate stands in for the user's own entries).
    pub fn with_hosts(mut self, hosts: PathBuf) -> Self {
        self.hosts = Some(hosts);
        self
    }

    /// atld `--in-app-purchases` (on by default, as the product).
    pub fn with_in_app_purchases(mut self, mode: atl::InAppPurchases) -> Self {
        self.in_app_purchases = mode;
        self
    }

    /// atld `--block-ads` (off by default, as the product).
    pub fn with_block_ads(mut self, mode: atl::BlockAds) -> Self {
        self.block_ads = mode;
        self
    }

    /// An offline run (scenario `network offline`): atld and every process it starts see a network namespace with loopback up and nothing else -> no default route, so the product's host network
    /// (atl-platform-host-linux network.rs) reports none and the app sees what AOSP shows a device without connectivity; connects to anything but 127.0.0.1 / ::1 fail. Harness-side setup, no product path.
    pub fn offline(mut self) -> Self {
        self.offline = true;
        self
    }

    /// The next [`Runtime::start_atld`] runs atld in a private network namespace with a default route (dummy link `atl0`, 192.0.2.10/24, gateway 192.0.2.1). `false` restores the host
    /// network for later runs. The gate changes the route with [`set_default_route`].
    pub fn set_routed(&mut self, on: bool) {
        self.routed = on;
    }

    /// Whether the next routed start has its default route (the default, true). False: the route is absent until the gate adds it with [`set_default_route`]
    /// (a run that must not see a network at its start; restores put the default back with true).
    pub fn set_route_at_start(&mut self, on: bool) {
        self.default_route = on;
    }
}

/// Removes the previous run's root and data root. A data root keeps AOSP modes (`atl_data_root::prepare_checkin`: misc_ce 0551), so a plain `remove_dir_all` fails EACCES on the next start: `xtask::out::remove_tree` restores owner write first.
fn clear_previous_roots<'a>(dirs: impl IntoIterator<Item = &'a PathBuf>) -> Result<()> {
    for dir in dirs {
        if dir.exists() {
            xtask::out::remove_tree(dir)?;
        }
    }
    Ok(())
}

/// The line ART logs when it boots without the image at its default location (image_space.cc BootImageLoader, LOG(ERROR)): missing, unreadable or refused, it goes on imageless and the start is only slower.
fn image_refused(zygote_log: &str) -> Option<&str> {
    zygote_log
        .lines()
        .find(|l| l.contains("Could not create image space with image file"))
}

/// A gate's throwaway data root: `<root>.data` beside the run's root (atld refuses a data root inside the root), removed with the root at each start. Keeps gates hermetic: atld's default is the user's own.
pub fn fresh_data_root(root: &Path) -> PathBuf {
    let mut name = root.file_name().unwrap_or_default().to_os_string();
    name.push(".data");
    root.with_file_name(name)
}

/// `package`'s data dirs under `data_root` as atld lays them out (atl-data-root `package_dir`): `apps/<p>/{data,data_de,external}`. Its code is `apps/<p>/apk`.
pub fn package_data_dirs(data_root: &Path, package: &str) -> [PathBuf; 3] {
    [
        atl_data_root::Item::Data,
        atl_data_root::Item::DataDe,
        atl_data_root::Item::External,
    ]
    .map(|item| atl_data_root::package_dir(data_root, package, item))
}

/// `pm clear` of `package` on the persistent `data_root` (run-apk `--clear-data`): its user and device-protected data dirs and its external dirs ([`package_data_dirs`]), and its host libraries' cache home (atl_data_root::xdg_cache_dir), which on a device lies in those dirs.
/// Its code and every other package's state stay; the next launch makes the dirs again. Missing dirs are fine. Its component enabled state (atl_services::package_state) stays too: clearApplicationUserData
/// resets it only for a manifest `resetEnabledSettingsOnAppDataCleared="true"` (PackageManagerService.java:4836-4839, :3515-3519), which ATL does not read: such an app keeps its overrides here.
/// A name that is no package name, or a dir not strictly below `data_root`, is refused before anything is removed.
pub fn clear_package_data(data_root: &Path, package: &str) -> Result<()> {
    ensure!(
        atl_android_paths::valid_package_name(package),
        "--clear-data: {package:?} is no package name: nothing cleared"
    );
    let dirs = package_data_dirs(data_root, package);
    for dir in &dirs {
        ensure!(
            strictly_inside(data_root, dir),
            "--clear-data: {} is not below the data root: nothing cleared",
            dir.display()
        );
    }
    for dir in dirs {
        if dir.exists() {
            xtask::out::remove_tree(&dir)?;
        }
    }
    let cache = atl_data_root::xdg_cache_dir(&atl_data_root::cache_root(data_root), package);
    if cache.exists() {
        xtask::out::remove_tree(&cache)?;
    }
    // ShortcutService.handlePackageDataCleared drops the package's shortcuts: its file in the services' state dir (atl_data_root::system_dir, atl_services::shortcut::package_file)
    let shortcuts = atl_data_root::system_dir(data_root)
        .join("shortcut_service/packages")
        .join(format!("{package}.json"));
    if shortcuts.exists() {
        std::fs::remove_file(&shortcuts)
            .with_context(|| format!("clearing {}", shortcuts.display()))?;
    }
    Ok(())
}

/// Whether `dir` lies strictly below `device`, by plain names only: no `..`, no absolute part, not the device itself.
fn strictly_inside(device: &Path, dir: &Path) -> bool {
    dir.strip_prefix(device).is_ok_and(|rel| {
        rel.components().next().is_some()
            && rel.components().all(|c| matches!(c, Component::Normal(_)))
    })
}

/// An APK's native libraries, stored under `lib/<abi>/` as an app's packager lays them out.
pub struct NativeLibs {
    pub abi: String,
    pub libs: Vec<PathBuf>,
    /// The API level they were compiled for (`--target=<triple><api>`); it becomes the manifest's minSdkVersion, as the Android Gradle plugin injects the module's minSdk (aapt2 `--min-sdk-version` only fills a missing attribute, ManifestFixer.cpp, so such a fixture's manifest leaves minSdkVersion out).
    pub min_sdk: u32,
}

impl ApkTools {
    /// [`Self::build_with`] with no generated sources.
    pub fn build(
        &self,
        fixture: &Path,
        work: &Path,
        class_jars: &[PathBuf],
        native: Option<&NativeLibs>,
        assets: Option<&Path>,
    ) -> Result<PathBuf> {
        self.build_with(fixture, work, class_jars, native, assets, &[])
    }

    /// Builds the APK of `fixture` (AndroidManifest.xml and java/**.java) into `work`; `class_jars` are on javac's and d8's class path besides android.jar; `native` see [`NativeLibs`]; `assets`: a directory whose files become the APK's assets (aapt2 `-A`), `.bin` stored and the rest deflated (`-0 bin`); `srcjars`: generated Java sources compiled into the app beside its own, as a static library an app links.
    pub fn build_with(
        &self,
        fixture: &Path,
        work: &Path,
        class_jars: &[PathBuf],
        native: Option<&NativeLibs>,
        assets: Option<&Path>,
        srcjars: &[PathBuf],
    ) -> Result<PathBuf> {
        self.build_signed(
            &self.signer,
            fixture,
            work,
            class_jars,
            native,
            assets,
            srcjars,
        )
    }

    /// [`Self::build_with`] signed by `signer` (a fixture of another key: `Signer::with_keystore`).
    #[expect(
        clippy::too_many_arguments,
        reason = "build_with's parameters plus the signer"
    )]
    pub fn build_signed(
        &self,
        signer: &Signer,
        fixture: &Path,
        work: &Path,
        class_jars: &[PathBuf],
        native: Option<&NativeLibs>,
        assets: Option<&Path>,
        srcjars: &[PathBuf],
    ) -> Result<PathBuf> {
        if work.exists() {
            std::fs::remove_dir_all(work)?;
        }
        let classes = work.join("classes");
        let dex = work.join("dex");
        for d in [&classes, &dex] {
            std::fs::create_dir_all(d)?;
        }
        let apk = work.join("base.apk");
        let gen_dir = work.join("gen");
        let mut link = Command::new(&self.aapt2);
        link.arg("link")
            .arg("--manifest")
            .arg(fixture.join("AndroidManifest.xml"))
            .arg("-I")
            .arg(&self.android_jar)
            .arg("-o")
            .arg(&apk);
        if let Some(n) = native {
            link.arg("--min-sdk-version").arg(n.min_sdk.to_string());
        }
        if let Some(dir) = assets {
            link.arg("-A").arg(dir).args(["-0", "bin"]);
        }
        // real resources (res/): compiled, linked, and R.java generated for javac
        if fixture.join("res").is_dir() {
            let compiled = work.join("res.zip");
            host_art::exec(
                Command::new(&self.aapt2)
                    .arg("compile")
                    .arg("--dir")
                    .arg(fixture.join("res"))
                    .arg("-o")
                    .arg(&compiled),
                "aapt2 compile",
            )?;
            std::fs::create_dir_all(&gen_dir)?;
            // positional: `-R` would make it an overlay
            link.arg(&compiled).arg("--java").arg(&gen_dir);
        }
        host_art::exec(&mut link, "aapt2 link")?;
        for srcjar in srcjars {
            std::fs::File::open(srcjar)
                .map_err(anyhow::Error::from)
                .and_then(|f| Ok(zip::ZipArchive::new(f)?.extract(&gen_dir)?))
                .with_context(|| format!("unpacking {}", srcjar.display()))?;
        }
        let mut sources = Vec::new();
        if fixture.join("java").is_dir() {
            host_art::collect(&fixture.join("java"), "java", &mut sources)?;
        }
        if gen_dir.is_dir() {
            host_art::collect(&gen_dir, "java", &mut sources)?;
        }
        // no Java at all (a `hasCode="false"` app, e.g. a pure NativeActivity one): no classes.dex, as aapt2 + the NDK's packager leave it
        let manifest = std::fs::read_to_string(fixture.join("AndroidManifest.xml"))?;
        check_code_policy(&manifest, !sources.is_empty())?;
        if !sources.is_empty() {
            self.dex_into(&apk, work, &classes, &dex, class_jars, &sources)?;
        }
        let jdk_bin = self.jdk.join("bin");
        if let Some(n) = native {
            let staged = work.join("native");
            let dir = staged.join("lib").join(&n.abi);
            std::fs::create_dir_all(&dir)?;
            for l in &n.libs {
                let name = l.file_name().context("native library name")?;
                std::fs::copy(l, dir.join(name))
                    .with_context(|| format!("copying {}", l.display()))?;
            }
            // stored, so the APK also loads with extractNativeLibs=false (page-aligned mapping is bridge-1 step 7)
            host_art::exec(
                Command::new(jdk_bin.join("jar"))
                    .args(["--update", "--no-manifest", "--no-compress", "--file"])
                    .arg(&apk)
                    .arg("-C")
                    .arg(&staged)
                    .arg("lib"),
                "jar --update lib",
            )?;
        }
        zipalign(&apk)?;
        signer.sign(&apk)?;
        Ok(apk)
    }

    /// Compiles `sources` (javac -> jar -> d8) and stores the dex in `apk` as `classes.dex`.
    fn dex_into(
        &self,
        apk: &Path,
        work: &Path,
        classes: &Path,
        dex: &Path,
        class_jars: &[PathBuf],
        sources: &[PathBuf],
    ) -> Result<()> {
        let classpath = std::env::join_paths(
            [&self.android_jar, &self.lambda_stubs]
                .into_iter()
                .chain(class_jars),
        )?;
        let jdk_bin = self.jdk.join("bin");
        host_art::exec(
            Command::new(jdk_bin.join("javac"))
                .args([
                    "-source",
                    "8",
                    "-target",
                    "8",
                    "-Xlint:-options",
                    "-bootclasspath",
                ])
                .arg(&classpath)
                .arg("-d")
                .arg(classes)
                .args(sources),
            "javac",
        )?;
        let jar = work.join("classes.jar");
        host_art::exec(
            Command::new(jdk_bin.join("jar"))
                .arg("cf")
                .arg(&jar)
                .arg("-C")
                .arg(classes)
                .arg("."),
            "jar",
        )?;
        let path = std::env::join_paths(std::iter::once(jdk_bin.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))?;
        let mut d8 = Command::new(&self.d8);
        d8.env("PATH", path).arg("--lib").arg(&self.android_jar);
        for lib in class_jars {
            d8.arg("--lib").arg(lib);
        }
        host_art::exec(d8.arg("--output").arg(dex).arg(&jar), "d8")?;
        // the dex stored, as the platform's packagers store it (ART maps an uncompressed dex in place)
        host_art::exec(
            Command::new(jdk_bin.join("jar"))
                .args(["--update", "--no-manifest", "--no-compress", "--file"])
                .arg(apk)
                .arg("-C")
                .arg(dex)
                .arg("classes.dex"),
            "jar --update",
        )?;
        Ok(())
    }
}

/// Stored entries' data aligned as `zipalign -p 4` leaves them: 4 bytes, a native library to the page (4096). `jar --update` drops aapt2's alignment, and the installer's parse refuses a
/// targetSdk >= 30 APK whose resources.arsc is not stored 4-aligned (ParsingPackageUtils, error -124). Entries keep their compression method.
fn zipalign(apk: &Path) -> Result<()> {
    use std::io::{Read, Write};
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;
    /// zipalign's default alignment, and `-p`'s for `.so` entries
    const ALIGN: u16 = 4;
    const PAGE: u16 = 4096;
    let mut input = zip::ZipArchive::new(std::fs::File::open(apk)?)
        .with_context(|| format!("reading {}", apk.display()))?;
    let tmp = apk.with_extension("aligned");
    let mut out = zip::ZipWriter::new(std::fs::File::create(&tmp)?);
    for i in 0..input.len() {
        let mut entry = input.by_index(i)?;
        let name = entry.name()?.into_owned();
        let stored = entry.compression() == CompressionMethod::Stored;
        let options = if stored {
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .with_alignment(if name.ends_with(".so") { PAGE } else { ALIGN })
        } else {
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
        };
        if entry.is_dir() {
            out.add_directory(name, options)?;
        } else {
            let mut data = Vec::with_capacity(usize::try_from(entry.size())?);
            entry.read_to_end(&mut data)?;
            out.start_file(name, options)?;
            out.write_all(&data)?;
        }
    }
    out.finish()?;
    std::fs::rename(&tmp, apk)?;
    Ok(())
}

impl Runtime {
    /// Every host path the runtime reads: the staged daemons and their libraries, ART, fonts, keyboards, the media stack's files, the GL driver, the gralloc HAL and the native bridge.
    fn runtime_inputs(&self) -> Result<remote::Inputs> {
        let mut inputs = art_inputs(&self.art);
        inputs.files.push(self.labwc_setup.clone());
        // art_inputs holds the launcher, build.prop and the ART dirs; a library dir takes its libraries, the fonts dir its tree whole (atld `--font-data`)
        for (input, path) in self.install.paths() {
            match input {
                Input::Launcher | Input::BuildProp | Input::ArtRoot | Input::ArtLibDir => {}
                Input::FontData => inputs.dirs.push(path.to_path_buf()),
                Input::NativeBridgeLibDir
                | Input::PlatformModuleDir
                | Input::NssDir
                | Input::MapperDir => {
                    inputs.files.extend(remote::lib_files(path)?);
                }
                _ => inputs.files.push(path.to_path_buf()),
            }
        }
        if let Some((conf, files)) = self.pinned_fonts() {
            inputs.files.push(conf.to_path_buf());
            inputs.files.extend(files.iter().cloned());
        }
        inputs.files.extend(
            atl::KEYBOARD_FILES
                .iter()
                .map(|(f, _)| self.keychars.join(f)),
        );
        for rows in [
            &self.gl_driver,
            &self.fixture_files,
            &self.native_bridge_guest,
            &self.platform_files,
        ] {
            inputs.files.extend(rows.iter().map(|(f, _)| f.clone()));
        }
        // a remote agent (window.rs `agent`, run_apk.rs `scenario_agent`) runs on the target as this binary; a build-dir file, so the bundle maps it under `out/`
        if self.agent_binary {
            inputs.files.push(self.harness_exe()?);
        }
        Ok(inputs)
    }

    /// This harness binary under the build dir's canonical path (`out/build`, as the record names every build-dir file): the process sees its real path (`out/pool/ws/<id>/...`, xtask out.rs `real`).
    pub fn harness_exe(&self) -> Result<PathBuf> {
        let exe = std::env::current_exe().context("the harness binary's path")?;
        Ok(match exe.strip_prefix(xtask::out::real(&self.out)) {
            Ok(rest) => self.out.join(rest),
            Err(_) => exe,
        })
    }

    /// The host roots a remote run relocates (remote.rs `Roots`).
    pub fn roots(&self) -> remote::Roots {
        remote::Roots::of(&self.out, &self.java_out, &self.tree, &self.llvm_lib)
    }

    /// Records what `run` reads for `xtask remote push` (remote.rs `write_record`): the runtime's inputs, the run's packages and boot jars. Written before atld starts, so a run that fails still leaves its record.
    pub fn record_inputs(&self, run: &Run) -> Result<()> {
        let mut inputs = self.runtime_inputs()?;
        let files = run.packages.iter().flat_map(|p| &p.files);
        inputs.files.extend(files.map(|f| f.path.clone()));
        if let Some(shell) = &run.shell {
            inputs.files.extend(shell.boot_jars.iter().cloned());
        }
        remote::write_record(
            &self.out,
            &self.gate,
            &self.java_out,
            &self.tree,
            &self.llvm_lib,
            &inputs,
        )
    }

    /// Starts atld for `run`, its stdout and stderr in `run.atld_log()`. The caller waits for it and ends it.
    /// On a remote [`remote::Site`] the same command runs on the target (remote.rs `RemoteRun::spawn`): the child is the transfer, and it ends with the run.
    pub fn start_atld(&self, run: &Run) -> Result<Child> {
        self.record_inputs(run)?;
        std::fs::create_dir_all(&run.scratch)?;
        // atld makes the root again itself, but only once it runs: a poll must not see the previous run's logs
        let fresh = self.data_root.is_none().then(|| fresh_data_root(&run.root));
        clear_previous_roots(std::iter::once(&run.root).chain(fresh.as_ref()))?;
        let (mut cmd, mut written) = self.atld_command(run)?;
        if let remote::Site::Remote(target) = &self.site {
            // a UI window needs the target's display (remote.rs Display: its session's socket or a nested labwc); this host's socket has no target
            ensure!(
                self.fake_devices.is_none()
                    && self.wayland.is_none()
                    && self.data_root.is_none()
                    && (self.ui.is_none() || target.has_display()),
                "remote run {}: not remotable yet (sensor injection, a gate's own Wayland socket, a persistent data root, and a UI without a target display need a target runner)",
                run.root.display()
            );
            // fontconfig's `<dir>` and `<cachedir>` name this host's paths: the run reads a copy that the script relocates
            if let Some((pinned, _)) = self.pinned_fonts() {
                let conf = run.scratch.join("fonts.conf");
                std::fs::copy(pinned, &conf)
                    .with_context(|| format!("copying {}", pinned.display()))?;
                cmd.env("FONTCONFIG_FILE", &conf);
                written.push(conf);
            }
            let roots = self.roots();
            return target.spawn(
                &roots,
                &cmd,
                &run.root,
                &run.scratch,
                &written,
                self.pulse_server.remote_session_env(),
            );
        }
        let log_file = std::fs::File::create(run.atld_log())?;
        // a killed harness (SIGKILL included) ends atld; atld's own processes end with it (the broker's die-with-parent)
        dying_with_parent(&cmd, "KILL")
            .stdin(Stdio::null())
            .stdout(log_file.try_clone()?)
            .stderr(log_file)
            .spawn()
            .context("starting atld")
    }

    /// How a run's child ended: an error naming the transcript's last line when a remote transfer failed by itself (an exit code) or brought back no end record (the script stopped before atld's end). A transfer the caller stopped at its limit has no code: its logs are the judge's to read, as on this host.
    /// Also an error naming each system daemon atld saw die mid-run (its `verdict: system process` lines): a daemon crash right after registering otherwise leaves no trace in the checks.
    pub fn check_end(&self, end: ExitStatus, run: &Run) -> Result<()> {
        if let remote::Site::Remote(target) = &self.site
            && remote::ended_early(end, &run.scratch)
        {
            // the target's display could not serve the run: undecided, not a failure
            if let Some(limit) = remote::host_limit(&run.scratch) {
                return Err(limit.into());
            }
            return Err(target.failed(&run.root, end));
        }
        let log = std::fs::read_to_string(run.atld_log()).unwrap_or_default();
        let died = system_deaths(&log);
        if !died.is_empty() {
            bail!("{}", died.join("; "));
        }
        let zygote = std::fs::read_to_string(run.log("zygote")).unwrap_or_default();
        if let Some(line) = image_refused(&zygote) {
            bail!("the zygote booted without the boot image: {line}");
        }
        Ok(())
    }

    /// The product's tree as this runtime composes it: the install table's host paths plus the placed rows (GL driver, native-bridge guest, media files and a gate's fixtures), keyboards, boot jars and ABIs.
    /// [`Runtime::atld_command`] and the dist writer ([`crate::dist`]) both read it.
    pub fn tree(&self) -> atl::Tree {
        let mut tree = self.install.clone();
        tree.placed = self
            .gl_driver
            .iter()
            .chain(&self.native_bridge_guest)
            .chain(&self.fixture_files)
            .chain(&self.platform_files)
            .cloned()
            .collect();
        tree.keyboards = atl::keyboard_rows(&self.keychars);
        tree.boot.clone_from(&self.art.boot);
        tree.abis = self
            .abis
            .iter()
            .map(|a| atl::Abi {
                abi: a.abi.clone(),
                isa: a.isa.clone(),
            })
            .collect();
        tree
    }

    /// Fails when one of `staged` is a build output of a test-only upstream (licenses.toml): what a run or an install tree ships carries none.
    pub fn refuse_test_only(&self, staged: &[&Path]) -> Result<()> {
        crate::licenses::refuse_test_only(staged, &self.test_only)
    }

    /// The LLVM runtimes' dir ([`remote::LLVM_RUNTIMES`] live there).
    pub fn llvm_lib(&self) -> &Path {
        &self.llvm_lib
    }

    /// atld's command for `run`, and the files it wrote under `run.scratch` (the package and permission files it reads).
    fn atld_command(&self, run: &Run) -> Result<(Command, Vec<PathBuf>)> {
        let mut written = Vec::new();
        let tree = self.tree();
        let install = &tree;
        let mut staged: Vec<&Path> = [
            Input::ArtLibDir,
            Input::NativeBridgeLibDir,
            Input::PlatformModuleDir,
            Input::NssDir,
            Input::FrameworkRes,
            Input::MapperDir,
        ]
        .into_iter()
        .filter_map(|i| install.get(i))
        .collect();
        staged.extend(
            self.pinned_fonts()
                .into_iter()
                .flat_map(|(_, files)| files.iter().map(PathBuf::as_path)),
        );
        staged.extend(tree.keyboards.iter().map(|(f, _)| f.as_path()));
        staged.extend(self.gl_driver.iter().map(|(f, _)| f.as_path()));
        staged.extend(self.native_bridge_guest.iter().map(|(f, _)| f.as_path()));
        self.refuse_test_only(&staged)?;
        // unshare and sh both exec (no --fork): the child's pid stays atld's, so stop() still reaches it
        let atld = install.path(Input::Atld)?;
        let mut cmd = match &self.fake_devices {
            None => Command::new(atld),
            Some(fake) => {
                let saved = run.scratch.join("host-dev");
                std::fs::create_dir_all(&saved)
                    .with_context(|| format!("creating {}", saved.display()))?;
                let mut c = Command::new("unshare");
                c.args(["-Urm", "--", "sh", "-c", FAKE_KERNEL])
                    .arg(&fake.sys_bus)
                    .arg(&fake.udev_data)
                    .arg(&saved);
                for (name, host) in &fake.nodes {
                    c.arg(name).arg(host);
                }
                c.arg("--").arg(atld);
                c
            }
        };
        if self.routed {
            cmd = routed(&cmd, self.default_route, self.hosts.as_deref());
        } else if self.offline {
            // outermost: the fake-kernel namespace (if any) nests inside it. unshare(1) leaves lo down in a new namespace; ns-root raises it (needs iproute2's `ip`), then execs on
            let inner = cmd;
            cmd = Command::new("unshare");
            cmd.args(["-Urn", "--", "sh", "-c", OFFLINE_NET, "sh"])
                .arg(inner.get_program())
                .args(inner.get_args());
        }
        // the product's argument list (atl `atld_argv`, shared with `atl run`) over this run's tree; the gates' knobs follow it
        let mut session = atl::Session::product(
            run.root.clone(),
            self.data_root
                .clone()
                .unwrap_or_else(|| fresh_data_root(&run.root)),
        );
        // no gate writes the developer's desktop; kept across the starts of one work dir
        session.desktop_home = Some(run.scratch.join("desktop-home").into_os_string());
        session.mouse_touch = self.mouse_touch;
        session.esc_back = self.esc_back;
        session.follow_desktop_theme = self.follow_desktop_theme;
        session.idle_exit = atl_data_root::holder::IdleExitArg::Value(self.idle_exit);
        session.network_as_wifi = self.network_as_wifi;
        session.tilt_keys = self.tilt_keys;
        session.block_ads = self.block_ads;
        session.in_app_purchases = self.in_app_purchases;
        session.flatpak_spawn = self.webspawn;
        // a remote target has no libc++ of its own: the bundle's `lib/` (relocated from `llvm_lib`) joins the runtime's library path there
        if matches!(self.site, remote::Site::Remote(_)) {
            session.extra_lib_dirs.push(self.llvm_lib.clone());
        }
        session.log_tags.clone_from(&run.log_tags);
        session.headless_pointer.clone_from(&self.headless_pointer);
        session.monitor.clone_from(&self.monitor);
        session.declared.clone_from(&self.declared);
        session.ui.clone_from(&self.ui);
        // the compositor logs its `present` lines (first and power-of-two counts) at debug (atl-composer ui_window.rs): the UI runs that read them enable it; read in the app processes, so
        // it goes as --app-env (atld forwards nothing else of its own). GTK's dmabuf lines are the window gate's own (window.rs).
        session.app_env = self
            .ui
            .iter()
            .map(|_| "RUST_LOG=info,atl_composer=debug".to_owned())
            .chain(self.app_env.iter().cloned())
            .collect();
        session.landlock = self.landlock;
        session.skip_setup_wizard = self.skip_setup_wizard;
        session.relaunch_after_update = self.relaunch_after_update;
        session.grant_notifications = self.grant_notifications;
        session.partial_multi_arch = self.partial_multi_arch;
        for (i, package) in run.packages.iter().enumerate() {
            let file = run.scratch.join(format!("package-{i}.json"));
            std::fs::write(
                &file,
                serde_json::to_vec_pretty(&PackageSource {
                    files: &package.files,
                })?,
            )?;
            written.push(file.clone());
            session.packages.push(file);
        }
        session.launch.clone_from(&run.launch);
        cmd.args(atl::atld_argv(&tree, &session)?);
        cmd.args(&self.tilt_args);
        cmd.args(&self.atld_args);
        if !self.sensor_service {
            cmd.arg("--no-sensor-service");
        }
        for s in &self.omitted_services {
            cmd.args(["--omit-service", s]);
        }
        if self.webspawn && self.loose_web {
            cmd.arg("--loose-web-process");
        }
        if self.no_webview_join {
            cmd.arg("--break-no-join-webview");
        }
        // atld asks fontconfig for the desktop's fonts: the pinned set (test_fonts.rs), or for_user_launch the desktop's own config
        cmd.envs(
            self.pinned_fonts()
                .map(|(conf, _)| ("FONTCONFIG_FILE", conf)),
        );
        // never the user's session bus: a gate's own private bus (with_desktop_env, after this), else an address with no socket (atld's notification tier none)
        cmd.env(
            "DBUS_SESSION_BUS_ADDRESS",
            crate::session_bus::no_bus(&run.scratch),
        );
        cmd.envs(self.desktop_env.iter().map(|(k, v)| (k, v)));
        if !self.desktop_sync {
            cmd.arg("--no-desktop-sync");
        }
        if !self.audio_service {
            cmd.arg("--no-audio-service");
        }
        if self.audio_break_cblk {
            cmd.arg("--break-cblk");
        }
        if !self.media_player_service {
            cmd.arg("--no-media-player-service");
        }
        if self.audio_break_mix {
            cmd.arg("--break-mix");
        }
        if let Some(socket) = &self.pipewire_remote {
            cmd.env("PIPEWIRE_REMOTE", socket);
        }
        self.pulse_server.apply(&mut cmd);
        if let Some(props) = self.stream_props()? {
            cmd.env("PIPEWIRE_PROPS", props);
        }
        if let Some(socket) = &self.wayland {
            cmd.env("WAYLAND_DISPLAY", socket);
        }
        if self.break_render_path {
            cmd.arg("--break-render-path");
        }
        if self.break_vk_driver_files {
            cmd.arg("--break-vk-driver-files");
        }
        if !self.app_seccomp {
            cmd.arg("--no-app-seccomp");
        }
        if !self.ime_death_link {
            cmd.arg("--no-ime-death-link");
        }
        if !self.new_intent {
            cmd.arg("--no-new-intent");
        }
        if let Some(ms) = self.empty_process_grace_ms {
            cmd.arg("--empty-process-grace-ms").arg(ms.to_string());
        }
        for package in &self.autostart {
            cmd.arg("--autostart").arg(package);
        }
        if !self.activity_result {
            cmd.arg("--no-activity-result");
        }
        if let Some(process) = &self.hold_attach_launch {
            cmd.arg("--hold-attach-launch").arg(process);
        }
        if !self.intent_sender_start {
            cmd.arg("--no-intent-sender-start");
        }
        if !self.bind_service {
            cmd.arg("--no-bind-service");
        }
        if !self.job_runner {
            cmd.arg("--no-job-runner");
        }
        if !self.account_add {
            cmd.arg("--no-account-add");
        }
        if self.invalidate_owner_check {
            cmd.arg("--invalidate-owner-check");
        }
        if !self.back_finish {
            cmd.arg("--no-back-finish");
        }
        if !self.close_task {
            cmd.arg("--no-close-task");
        }
        if self.root_back_close {
            cmd.args(["--root-back", "close"]);
        }
        if self.orientation_unresizeable {
            cmd.args(["--orientation-reshape", "unresizeable"]);
        }
        if let Some(s) = &run.shell {
            cmd.args(["--run-class", &s.class])
                .args(["--run-uid", &s.uid.to_string()])
                .args(["--run-name", &s.name]);
            for a in &s.args {
                cmd.arg(format!("--run-arg={a}"));
            }
            for j in &s.boot_jars {
                cmd.arg("--run-boot-jar").arg(j);
            }
        }
        Ok((cmd, written))
    }
}

// The `diag:` counter lines' one parser (the services, the app processes and atld read the same lines).
pub use atl_diag::summary::{
    Counter, Event, MS_PER_S, counter_lines, counters, events, parse_stamp, show, totals,
};

/// A counter line without its ` at=<stamp>` (and any cause after it): the text the exact-match checks compare.
pub fn without_stamp(line: &str) -> &str {
    line.rsplit_once(" at=").map_or(line, |(head, _)| head)
}

/// The line activity_task.rs writes when an app reports its resume (`activityResumed`, sent after onResume returns): `services: activity resumed <class> at=<stamp>`.
const RESUMED_PREFIX: &str = "services: activity resumed";
/// What every run's boot starts beside the app (AOSP's Provision, [`provision_rows`]): neither its process nor its activity is the app a run judges.
const BOOT_HOME_PACKAGE: &str = "com.android.provision";
const BOOT_HOME_ACTIVITY: &str = "com.android.provision.DefaultActivity";
/// The lines activity_task.rs writes on each change of the settled state (activity_stack::Machine::settled): nothing pending, or a start or lifecycle step still unacknowledged.
const SETTLED_PREFIX: &str = "services: activity settled at=";
const UNSETTLED_PREFIX: &str = "services: activity unsettled at=";

/// The activity an app reported resumed last: its class name and onResume's time.
pub struct Resumed {
    pub class: String,
    pub ms: u64,
}

/// The last resume line of the services' log but the boot home's, i.e. the activity the app is on now. None: no resume line, or its stamp does not parse.
pub fn last_resumed(services_log: &str) -> Option<Resumed> {
    let line = services_log.lines().rev().find(|l| {
        l.starts_with(RESUMED_PREFIX) && !l.contains(&format!(" {BOOT_HOME_ACTIVITY} at="))
    })?;
    let (class, stamp) = line[RESUMED_PREFIX.len()..].rsplit_once(" at=")?;
    Some(Resumed {
        class: class.trim().to_owned(),
        ms: parse_stamp(stamp)?,
    })
}

/// Whether the services are settled now: the last settled-state line says so. No such line (no launch yet) is not settled.
pub fn settled(services_log: &str) -> bool {
    services_log
        .lines()
        .rev()
        .find(|l| l.starts_with(SETTLED_PREFIX) || l.starts_with(UNSETTLED_PREFIX))
        .is_some_and(|l| l.starts_with(SETTLED_PREFIX))
}

/// AOSP's install-time code policy (ScanPackageUtils.assertCodePolicy): `<application android:hasCode>` (default true) needs a dex in the APK, else INSTALL_FAILED_INVALID_APK "code is missing". A fixture without Java must say hasCode="false", so a packaged fixture is one a real device installs.
fn check_code_policy(manifest_xml: &str, has_dex: bool) -> Result<()> {
    const ANDROID: &str = "http://schemas.android.com/apk/res/android";
    let doc = roxmltree::Document::parse(manifest_xml)?;
    let declared = doc
        .descendants()
        .find(|n| n.has_tag_name("application"))
        .and_then(|a| a.attribute((ANDROID, "hasCode")))
        .is_none_or(|v| v != "false");
    anyhow::ensure!(
        has_dex || !declared,
        "the fixture has no Java but declares hasCode (default true): AOSP refuses the APK (ScanPackageUtils.assertCodePolicy: code is missing)"
    );
    Ok(())
}

/// Where atld's streams play: its `PIPEWIRE_PROPS` (libpipewire's launcher variable, read by every `pw_stream_new`; atl-broker app_env.rs forwards it to every app process).
#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamTarget {
    /// Every run's default: a null sink of the runtime's own ([`Runtime::own_sink`]), so no gate plays into the session's sink by omission (2026-11-22: `test app`'s AAudio rows played into
    /// wslg-sink). On a remote site, or a host with no PipeWire socket, [`crate::audio_pcm::NO_SINK`]: the streams fail rather than play.
    OwnSink,
    /// A run's own routing: these properties ([`crate::audio_pcm::stream_props`]).
    Props(String),
    /// Unset: the session's routing (WirePlumber's default sink) -- only the user's launch ([`Runtime::for_user_launch`]).
    Session,
}

/// Where atld's `PULSE_SERVER` comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PulseServer {
    /// Every run's default: a socket that does not exist, so `share-sound` grants the web process nothing and its sound fails. Unset would be libpulse's default socket, the session's
    /// pipewire-pulse, whose streams carry no run target and play into the session's sink.
    Absent,
    /// Set to this value (libpulse's syntax): a run's own pulse server (audio_pcm.rs `Routing::with_pulse`).
    Named(std::ffi::OsString),
    /// The session's value, untouched (run-apk: the user's launch).
    Session,
}

/// [`PulseServer::Absent`]'s value.
const NO_PULSE_SERVER: &str = "unix:/nonexistent/atl-test/pulse/native";

impl PulseServer {
    fn apply(&self, cmd: &mut Command) {
        match self {
            PulseServer::Absent => {
                cmd.env("PULSE_SERVER", NO_PULSE_SERVER);
            }
            PulseServer::Named(server) => {
                cmd.env("PULSE_SERVER", server);
            }
            PulseServer::Session => {}
        }
    }

    /// The variables a remote run takes from the target's desktop session (remote.rs `session_env_script`): Session's PULSE_SERVER, as a desktop launch there inherits it. Absent and Named
    /// are explicit values.
    fn remote_session_env(&self) -> &'static [&'static str] {
        match self {
            PulseServer::Session => &["PULSE_SERVER"],
            PulseServer::Absent | PulseServer::Named(_) => &[],
        }
    }
}

impl Runtime {
    /// atld's `PIPEWIRE_PROPS` per [`StreamTarget`], None = unset; makes the runtime's own sink at the first call that needs it.
    fn stream_props(&self) -> Result<Option<String>> {
        Ok(match &self.stream_target {
            StreamTarget::Session => None,
            StreamTarget::Props(p) => Some(p.clone()),
            StreamTarget::OwnSink => {
                let here = matches!(self.site, remote::Site::Host)
                    && atl_platform_host::app_access::pipewire_socket().is_some();
                if !here {
                    return Ok(Some(crate::audio_pcm::stream_props(
                        crate::audio_pcm::NO_SINK,
                    )));
                }
                let mut own = self
                    .own_sink
                    .lock()
                    .map_err(|_| anyhow::anyhow!("the runtime's own sink lock is poisoned"))?;
                if own.is_none() {
                    *own = Some(crate::audio_pcm::Routing::setup(&format!(
                        "atl-run-{}-{}",
                        std::process::id(),
                        RUNTIME_SINKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    ))?);
                }
                own.as_ref().map(crate::audio_pcm::Routing::stream_props)
            }
        })
    }
}

/// Runtimes of this process that made their own sink: the sink names' second part, unique within the process.
static RUNTIME_SINKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    /// The steps [`stop_in_order`] took against a fake atld that exits after `exits_after` polls (None: never), each step's name in order.
    fn stop_steps(exits_after: Option<u32>) -> Vec<&'static str> {
        let steps = std::cell::RefCell::new(Vec::new());
        let mut polls = 0u32;
        let r = stop_in_order(
            &mut polls,
            || {
                steps.borrow_mut().push("stop");
                Ok("ok".to_owned())
            },
            |n| {
                *n += 1;
                Ok(exits_after.filter(|&e| *n > e).map(|_| "exited"))
            },
            Duration::ZERO,
            || steps.borrow_mut().push("stop_apps"),
            |_| {
                steps.borrow_mut().push("kill");
                Ok("killed")
            },
        );
        assert!(r.is_ok());
        steps.into_inner()
    }

    /// A normal end (atld exits on `stop`) sends the apps nothing: atld's own teardown ends them. Only a hung atld gets the harness's stop_apps, before its SIGKILL. An atld already gone is not asked.
    #[test]
    fn stop_apps_only_when_atld_does_not_exit() {
        assert_eq!(stop_steps(Some(1)), ["stop"]);
        assert_eq!(stop_steps(None), ["stop", "stop_apps", "kill"]);
        assert!(stop_steps(Some(0)).is_empty());
    }

    #[test]
    fn otacerts_row_archives_the_default_app_certificate() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask-harness has a workspace root");
        let soong_zip = host_art::build_tool(root, "soong_zip")?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("atl-otacerts-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            let cert = dir.join("testkey.x509.pem");
            std::fs::write(&cert, b"public test certificate")?;
            let (archive, android_path) = otacerts_row(&dir, "gate", &soong_zip, &cert)?;
            ensure!(
                android_path == atl_android_paths::SYSTEM_OTACERTS,
                "wrong otacerts install path: {android_path}"
            );
            let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
            ensure!(zip.len() == 1, "expected one certificate in otacerts.zip");
            let mut entry = zip.by_index(0)?;
            let entry_name = entry.name()?.into_owned();
            ensure!(
                entry_name == "testkey.x509.pem",
                "unexpected otacerts entry: {entry_name}"
            );
            let mut contents = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut contents)?;
            ensure!(
                contents == b"public test certificate",
                "otacerts.zip changed the certificate"
            );
            Ok(())
        })();
        std::fs::remove_dir_all(&dir)?;
        result
    }

    /// LN7-1 (D1 (a)): every preloadable name of the staged list loads on the host, as the Android-branch zygote preloads each and aborts on the first miss (public_libraries.cpp
    /// `preloadable_public_libraries`, library_namespaces.cpp `Initialize`). The misses are LN7-0's measured U1 rows (`dlopen` through atl-bionic in the zygote's env): each must be mapped by
    /// atl-bionic `linker::host_name` (`MAPPED`; its unit test pins the targets) or dropped as a host_art `PUBLIC_UNPROVIDED` row (D1: no provider anywhere).
    #[test]
    fn public_list_host_preload() {
        use crate::host_art::staged_public_list;
        // atl-bionic linker.rs PUBLIC_SONAMES' public names; not a dependency: the crate would put a second bionic state in the test binary
        const MAPPED: [&str; 4] = ["libc.so", "libdl.so", "libm.so", "libstdc++.so"];
        const U1_MISSES: [&str; 8] = [
            "libamidi.so",
            "libc.so",
            "libcamera2ndk.so",
            "libdl.so",
            "libm.so",
            "libRS.so",
            "libstdc++.so",
            "libwebviewchromium_plat_support.so",
        ];
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root");
        let pinned = tree::shared_tree(&Layout::of(root).expect("layout"))
            .join(crate::host_art::PUBLIC_LIBRARIES.0);
        let staged = staged_public_list(&std::fs::read_to_string(&pinned).expect("pinned list"));
        let mut bad = Vec::new();
        for l in staged.lines().map(str::trim) {
            let mut words = l.split_whitespace();
            let Some(soname) = words.next().filter(|_| !l.starts_with('#')) else {
                continue;
            };
            let opts: Vec<&str> = words.collect();
            let preload = !opts.contains(&"nopreload") && !opts.contains(&"32");
            if preload && U1_MISSES.contains(&soname) && !MAPPED.contains(&soname) {
                bad.push(format!("{soname}: preloaded, no host provider"));
            }
        }
        assert!(bad.is_empty(), "host preload misses:\n{}", bad.join("\n"));
    }

    /// LN6-3: the pinned public list, read literally, partitions into the installed names of [`NB_GUEST_LIBS`] and host_art `PUBLIC_UNPROVIDED`: each soname on exactly one side.
    /// So the staged list (pinned minus the unprovided rows, D1 (a)) names only libraries the guest has.
    #[test]
    fn public_list_is_partitioned() {
        use crate::host_art::PUBLIC_UNPROVIDED;
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root");
        let pinned = tree::shared_tree(&Layout::of(root).expect("layout"))
            .join("system/core/rootdir/etc/public.libraries.android.txt");
        let text = std::fs::read_to_string(&pinned).expect("pinned public list");
        let sonames: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        let installed: Vec<String> = NB_GUEST_LIBS.into_iter().map(nb_lib_file).collect();
        let mut bad = Vec::new();
        for s in &sonames {
            let provided = installed.iter().filter(|f| f.as_str() == *s).count();
            let unprovided = PUBLIC_UNPROVIDED.iter().filter(|(n, _)| *n == *s).count();
            if provided + unprovided != 1 {
                bad.push(format!(
                    "{s}: provided {provided}, unprovided rows {unprovided}"
                ));
            }
        }
        for (n, _) in PUBLIC_UNPROVIDED {
            if !sonames.contains(&n) {
                bad.push(format!("{n}: unprovided row not in the pinned list"));
            }
        }
        assert!(
            bad.is_empty(),
            "public list not partitioned:\n{}",
            bad.join("\n")
        );
    }

    /// device_abis over hand-written arches rows (the shape arches.toml has): the riscv64 host lists its arm64 engine only, the x86_64 host its arm64 and arm engines; x86 and riscv64 guests have none.
    #[test]
    fn device_abis_follows_native_bridge() {
        let arches = crate::arches::parse(
            "[arm]\npointer_bits = 32\nkernel_arch = \"arm\"\nuapi_records = [\"pt_regs\"]\n[arm.guest]\nandroid_abis = [\"armeabi-v7a\", \"armeabi\"]\nclang = \"c\"\nqemu_target = \"arm\"\n[arm64]\npointer_bits = 64\nkernel_arch = \"arm64\"\nuapi_records = [\"user_pt_regs\"]\n[arm64.guest]\nandroid_abis = [\"arm64-v8a\"]\nclang = \"c\"\nqemu_target = \"aarch64\"\n[riscv64]\npointer_bits = 64\nkernel_arch = \"riscv\"\nuapi_records = [\"user_regs_struct\"]\n[riscv64.host]\nrust = \"riscv64gc-unknown-linux-gnu\"\nmeson_cpu_family = \"riscv64\"\ndebian = \"riscv64\"\nnative_bridge = [\"arm64\"]\n[riscv64.guest]\nandroid_abis = [\"riscv64\"]\nclang = \"c\"\nqemu_target = \"riscv64\"\n[x86]\npointer_bits = 32\nkernel_arch = \"x86\"\nuapi_records = [\"pt_regs\"]\n[x86.guest]\nandroid_abis = [\"x86\"]\nclang = \"c\"\nqemu_target = \"i386\"\n[x86_64]\npointer_bits = 64\nkernel_arch = \"x86\"\nuapi_records = [\"pt_regs\"]\n[x86_64.host]\nrust = \"x86_64-unknown-linux-gnu\"\nmeson_cpu_family = \"x86_64\"\ndebian = \"amd64\"\nnative_bridge = [\"arm64\", \"arm\"]\n[x86_64.guest]\nandroid_abis = [\"x86_64\"]\nclang = \"c\"\nqemu_target = \"x86_64\"\n",
        )
        .unwrap();
        let line = |host: &str| {
            device_abis(&arches, host)
                .unwrap()
                .iter()
                .map(|a| format!("{}:{}", a.isa, a.abi))
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(line("riscv64"), "riscv64:riscv64 arm64:arm64-v8a");
        assert_eq!(
            line("x86_64"),
            "x86_64:x86_64 arm64:arm64-v8a arm:armeabi-v7a arm:armeabi"
        );
    }

    /// Only atld's end lines for dead daemons count; the mid-run line and other verdict-like text do not (lines as the red control's atld.log wrote them).
    #[test]
    fn system_deaths_from_atld_log() {
        let log = "atld: system process keystore2 died: exit status: 137\n\
                   diag: first system:died keystore2 1 at=1.0 cause=exit status: 137\n\
                   atld: verdict: system process keystore2 died during the run: exit status: 137\n\
                   atld: stopped keymint\n";
        assert_eq!(
            system_deaths(log),
            ["system process keystore2 died during the run: exit status: 137"]
        );
        assert!(system_deaths("atld: stopped keystore2\n").is_empty());
    }

    /// The refusal line, as k3's zygote.log had it on 2026-12-26 without an image (paths shortened); a zygote with its image logs none.
    #[test]
    fn image_refused_from_zygote_log() {
        let refused = "12-26 10:23:00.406     2     2 E atl-app-launcher: image_space.cc:3366 Could not create image space with image file '/a/framework/boot.art'. Attempting to fall back to imageless running. Error was: x";
        let ready = "12-26 10:23:01.000     2     2 I Zygote: Accepting command socket connections";
        assert_eq!(
            image_refused(&format!("{refused}\n{ready}\n")),
            Some(refused)
        );
        assert_eq!(image_refused(ready), None);
    }

    /// The command's PULSE_SERVER per state: Command::get_envs lists an explicit set as Some(value) and an untouched (inherited) variable not at all. Absent is set, never removed: removed
    /// = libpulse's default socket = the session's sink.
    #[test]
    fn pulse_server_states_set_or_inherit() {
        let of = |state: PulseServer| {
            let mut cmd = Command::new("true");
            state.apply(&mut cmd);
            cmd.get_envs()
                .find(|(k, _)| *k == "PULSE_SERVER")
                .map(|(_, v)| v.map(|v| v.to_owned()))
        };
        let named = std::ffi::OsString::from("unix:/run/user/1000/atl-pipewire-pulse");
        assert_eq!(of(PulseServer::Named(named.clone())), Some(Some(named)));
        assert_eq!(of(PulseServer::Absent), Some(Some(NO_PULSE_SERVER.into())));
        assert_eq!(of(PulseServer::Session), None);
    }

    /// The previous run's data root holds `misc_ce` at 0551 (`prepare_checkin`): the next start must still remove root and data root.
    #[test]
    fn clear_previous_roots_removes_a_prepared_data_root() {
        let base = std::env::temp_dir().join(format!("atl-clear-roots-{}", std::process::id()));
        let _ = xtask::out::remove_tree(&base);
        let root = base.join("root");
        let data = fresh_data_root(&root);
        std::fs::create_dir_all(root.join("logs")).unwrap();
        atl_data_root::prepare_checkin(&data).unwrap();
        clear_previous_roots([&root, &data]).unwrap();
        assert!(!root.exists() && !data.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// `pm clear` removes the package's three dirs and leaves its code, another package's dirs and the component enabled state (`system/package-state.json`: package-manager state, not app data).
    #[test]
    fn clear_package_data_removes_only_that_package() {
        let device = std::env::temp_dir().join(format!("atl-clear-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&device);
        let made = [
            "apps/a/data/files/save.txt",
            "apps/a/data_de/cache/x",
            "apps/a/external/data/y",
            "apps/a/apk/base.apk",
            "apps/b/data/files/keep.txt",
            "system/package-state.json",
            "cache/apps/a/xdg-cache/x",
            "cache/apps/b/xdg-cache/keep",
        ];
        for f in made {
            let p = device.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        clear_package_data(&device, "a").unwrap();
        for gone in [
            "apps/a/data",
            "apps/a/data_de",
            "apps/a/external",
            "cache/apps/a/xdg-cache",
        ] {
            assert!(!device.join(gone).exists(), "{gone} should be cleared");
        }
        for kept in [
            "apps/a/apk/base.apk",
            "apps/b/data/files/keep.txt",
            "system/package-state.json",
            "cache/apps/b/xdg-cache/keep",
        ] {
            assert!(device.join(kept).is_file(), "{kept} should stay");
        }
        std::fs::remove_dir_all(&device).unwrap();
    }

    /// A name that is no package name is refused before anything is deleted: `..` would clear every app's external dir, an absolute name a path outside the device.
    #[test]
    fn clear_package_data_refuses_a_name_that_is_no_package() {
        let base = std::env::temp_dir().join(format!("atl-clear-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let device = base.join("device");
        let victim = base.join("outside").join("victim");
        let keep = device.join("apps/a/data/keep.txt");
        for f in [
            keep.clone(),
            device.join("apps/a/external/keep.txt"),
            victim.join("f"),
        ] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, b"x").unwrap();
        }
        assert!(
            clear_package_data(&device, "..").is_err(),
            "'..' was accepted"
        );
        assert!(keep.is_file(), "'..' deleted the device's data");
        let absolute = victim.to_str().unwrap();
        assert!(
            clear_package_data(&device, absolute).is_err(),
            "an absolute name was accepted"
        );
        assert!(
            victim.join("f").is_file(),
            "an absolute name deleted a path outside the device"
        );
        assert!(keep.is_file(), "an absolute name deleted the device's data");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// proc(5) stat lines: comm may hold spaces and parens (the last `)` ends it); the 4th field is ppid. And the live check: this test process's own child, `sleep`, is outside the broker.
    #[test]
    fn children_by_ppid() {
        assert_eq!(
            stat_comm_ppid("42 (atl-sandbox) S 7 42 42 0"),
            Some(("atl-sandbox", 7))
        );
        assert_eq!(stat_comm_ppid("9 (a) b) R 1 9"), Some(("a) b", 1)));
        assert_eq!(stat_comm_ppid("garbage"), None);
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        // a long name cut at 15 bytes (the kernel showed "763341 atl-sandbox-joi" for the former join stage, webview-d2 app gate), and the launcher's whole name
        assert_eq!(comm_of("atl-system-services"), "atl-system-serv");
        assert_eq!(comm_of("atl-sandbox"), "atl-sandbox");
        let outside = children_outside_broker(std::process::id()).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        // by pid, not comm: until exec completes a child shows its forker's comm (here the test thread's name); other tests' children are listed too
        let pid = child.id().to_string();
        assert!(
            outside
                .iter()
                .any(|l| l.split(' ').next() == Some(pid.as_str())),
            "{outside:?}"
        );
    }

    /// hasCode="false" packages without a dex; the default (absent) and "true" need one; with a dex every declaration passes (AOSP checks one direction only).
    #[test]
    fn code_policy_follows_has_code() {
        let m = |attr: &str| {
            format!(
                "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"p\"><application {attr}/></manifest>"
            )
        };
        assert!(check_code_policy(&m("android:hasCode=\"false\""), false).is_ok());
        assert!(check_code_policy(&m(""), false).is_err());
        assert!(check_code_policy(&m("android:hasCode=\"true\""), false).is_err());
        for attr in ["", "android:hasCode=\"false\"", "android:hasCode=\"true\""] {
            assert!(check_code_policy(&m(attr), true).is_ok());
        }
    }

    /// The re-exported parser reads the writer's lines (atl-diag's own tests cover the policy); other lines are ignored.
    #[test]
    fn counter_lines_read_diag_lines() {
        let log = "services: ready\n\
                   diag: first unimplemented IActivityManager.getProcessLimit 1 at=100.000\n\
                   diag: count unimplemented IActivityManager.getProcessLimit 2 at=100.002\n";
        assert_eq!(
            counter_lines(log),
            ["unimplemented IActivityManager.getProcessLimit x>=2"]
        );
        assert!(counter_lines("nothing\n").is_empty());
    }

    /// The app's end is that of the newest process under its first process's name (atld main.rs start_app / reap lines): another app's or process name's end, or an older pid's, is not it.
    #[test]
    fn the_apps_end_follows_its_newest_main_process() {
        let started = "atld: services ready\natld: started com.android.provision (package com.android.provision): uid 10003, host pid 7\natld: started org.x (package org.x): uid 10123, host pid 41\natld: started org.x:task (package org.x): uid 10123, host pid 57\n";
        let end = |atld: &str, pid: i32| format!("{atld}atld: process {pid} ended: signal: 9\n");
        for launch in [Some("org.x"), None] {
            let ended = |atld: &str| app_process_ended(atld, "", launch);
            assert!(!ended(started));
            assert!(!ended(&end(started, 7)));
            assert!(!ended(&end(started, 57)));
            assert!(ended(&end(started, 41)));
            assert!(!ended("atld: process 41 ended: exit status: 0\n"));
            // restarted: the old process's end is not the app's, the new one's is
            let restarted = format!(
                "{}atld: started org.x (package org.x): uid 10123, host pid 63\n",
                end(started, 41)
            );
            assert!(!ended(&restarted));
            assert!(ended(&end(&restarted, 63)));
        }
    }

    /// An attached process's end counts once the services logged its death (they start a successor first).
    #[test]
    fn an_attached_processs_end_waits_for_the_services_death_line() {
        let atld = "atld: started org.x (package org.x): uid 10123, host pid 41\natld: process 41 ended: signal: 9\n";
        let attached = "services: process org.x (pid 41) attached took=1\n";
        let died = format!("{attached}services: process org.x (pid 41) died at=2\n");
        assert!(!app_process_ended(atld, attached, Some("org.x")));
        assert!(app_process_ended(atld, &died, Some("org.x")));
    }

    /// pc-run44: the store updated itself, the services killed its processes (pids 41, 57) for the replace; the run goes on. A kill of another pid, or for another reason, is still the app's end.
    #[test]
    fn a_replaced_process_is_not_the_apps_end() {
        let atld = "atld: started org.x (package org.x): uid 10123, host pid 41\natld: process 41 ended: exit status: 137 (signal 9)\n";
        let killed = |pid, reason| {
            format!("services: Killing {pid}:org.x/10123: stop org.x due to {reason}\n")
        };
        assert!(!app_process_ended(
            atld,
            &killed(41, "installPackageLI"),
            Some("org.x")
        ));
        assert!(app_process_ended(
            atld,
            &killed(4, "installPackageLI"),
            Some("org.x")
        ));
        assert!(app_process_ended(
            atld,
            &killed(41, "forceStop"),
            Some("org.x")
        ));
    }

    /// The last resume line gives the class and its stamp; a last line without a parsable stamp, a line of another kind, and no line at all give None.
    #[test]
    fn last_resumed_reads_the_last_resume_line() {
        let boot = "services: activity resumed com.android.provision.DefaultActivity at=99.000\n";
        assert!(last_resumed(boot).is_none());
        let log = "services: ready\nservices: activity resumed org.x.Splash at=100.250\nservices: activity unsettled at=100.300\nservices: activity resumed org.x.Main at=101.000\nservices: activity settled at=101.001\n";
        let last = last_resumed(log).expect("two resume lines");
        assert_eq!((last.class.as_str(), last.ms), ("org.x.Main", 101_000));
        assert!(last_resumed("services: activity resumed org.x.Main\n").is_none());
        assert!(last_resumed("services: ready at=100.250\n").is_none());
        assert!(last_resumed("nothing\n").is_none());
    }

    /// The processes of a routed test run: their environment holds the run's mark, which every descendant inherits. A zombie's environment is empty, so it does not count.
    fn marked(mark: &str) -> Vec<u32> {
        let want = format!("ATL_ROUTED_MARK={mark}");
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/environ"))
                    .is_ok_and(|env| env.split(|b| *b == 0).any(|v| v == want.as_bytes()))
            })
            .collect()
    }

    /// Polls `ok` for up to 10 s: a loaded host's namespace setup or signal delivery, milliseconds on a quiet one.
    fn soon(ok: impl Fn() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while !ok() {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// A routed run of `sh -c script`, wrapped as start_atld wraps atld, and its mark.
    fn routed_run(name: &str, script: &str) -> (Command, String) {
        let mark = format!("{name}-{}", std::process::id());
        let mut inner = Command::new("sh");
        inner.args(["-c", script]);
        let mut cmd = dying_with_parent(&routed(&inner, true, None), "KILL");
        // a leaked process must not hold the test binary's output open (a piped `cargo test` would wait for it)
        cmd.env("ATL_ROUTED_MARK", &mark)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        (cmd, mark)
    }

    /// Whether the run reached its command, `sleep`: the namespace is set up.
    fn up(mark: &str) -> bool {
        marked(mark).iter().any(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c == "sleep\n")
        })
    }

    fn assert_gone(mark: &str) {
        if soon(|| marked(mark).is_empty()) {
            return;
        }
        let left = marked(mark);
        for pid in &left {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        panic!("{mark}: still running {left:?}");
    }

    #[test]
    fn a_routed_run_that_ends_leaves_no_process() {
        for (name, code) in [("pass", 0), ("fail", 3)] {
            let (mut cmd, mark) = routed_run(name, &format!("exit {code}"));
            assert_eq!(cmd.status().unwrap().code(), Some(code));
            assert_gone(&mark);
        }
    }

    #[test]
    fn a_killed_routed_run_leaves_no_process() {
        let (mut cmd, mark) = routed_run("atld-killed", "exec sleep 300");
        let mut atld = cmd.spawn().unwrap();
        assert!(soon(|| up(&mark)), "the run did not start");
        atld.kill().unwrap();
        atld.wait().unwrap();
        assert_gone(&mark);
    }

    /// The harness here is a `sh` that starts the run and waits.
    #[test]
    fn a_routed_run_of_a_killed_harness_leaves_no_process() {
        let (cmd, mark) = routed_run("harness-killed", "exec sleep 300");
        let mut harness = Command::new("sh")
            .args(["-c", r#""$@" & wait"#, "sh"])
            .arg(cmd.get_program())
            .args(cmd.get_args())
            .env("ATL_ROUTED_MARK", &mark)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(soon(|| up(&mark)), "the run did not start");
        harness.kill().unwrap();
        harness.wait().unwrap();
        assert_gone(&mark);
    }

    /// Each step changes the run's own table (read through its pid); a step on a route already gone is an error.
    #[test]
    fn route_steps_reach_the_run() {
        let (mut cmd, mark) = routed_run("steps", "exec sleep 300");
        let mut atld = cmd.spawn().unwrap();
        assert!(soon(|| up(&mark)), "the run did not start");
        // /proc/<pid>/net/route: interface, then the destination in hex, 00000000 for the default route
        let default = || {
            std::fs::read_to_string(format!("/proc/{}/net/route", atld.id()))
                .unwrap()
                .lines()
                .any(|l| l.starts_with("atl0\t00000000\t"))
        };
        assert!(default());
        set_default_route(atld.id(), false).unwrap();
        assert!(!default());
        assert!(set_default_route(atld.id(), false).is_err());
        set_default_route(atld.id(), true).unwrap();
        assert!(default());
        atld.kill().unwrap();
        atld.wait().unwrap();
        assert_gone(&mark);
    }

    /// The last settle line decides; a resume line alone is not settled.
    #[test]
    fn settled_is_the_last_settle_line() {
        assert!(settled(
            "services: activity unsettled at=1.0\nservices: activity settled at=2.0\n"
        ));
        assert!(!settled(
            "services: activity settled at=1.0\nservices: activity unsettled at=2.0\n"
        ));
        assert!(!settled("services: activity resumed org.x.Main at=1.0\n"));
    }
}
