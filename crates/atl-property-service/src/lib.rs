// SPDX-License-Identifier: AGPL-3.0-or-later
//! The system property service (plan decision 7a): this runtime's default property set, written as a property area in bionic's own format through `atl_bionic::image`, the file every app process maps.
//! The broker's role, played for now by xtask and test harnesses through the `atl-property-service` binary; atld's live service (setprop, persist.*) comes later.
//!
//! Defaults, by source (a key no AOSP code needs from us stays unset: readers take their own default, e.g. `ro.hw_timeout_multiplier` -> 1, `log.tag.*` -> INFO):
//! - the converter's build.prop (bp2ninja buildprop.go): `ro.build.id`, `ro.build.version.*` from the release config, `ro.build.version.incremental` = the build's commit; `ro.build.tags` from the key set that signed the build (get_build_keys); the user variant block (`ro.build.type`, `ro.secure`, `ro.adb.secure`, `ro.debuggable`, ...).
//! - `CONSTANTS`: what neither the tree nor the host decides, each with its reason.
//! - the caller's device ABIs (atld `--abi`: what its tree holds an engine for), classed by AOSP's board_config.mk rules over arches.toml (build.rs): `ro.product.cpu.abilist`, `abilist32`, `abilist64`.
//! - arches.toml's `isa` of the host this build is for (build.rs): `dalvik.vm.isa.<isa>.features`, which artd passes dex2oat; unset for a row without one.
//! - derived as init derives it when unset: `ro.build.fingerprint` (`fingerprint`).
//! - probed from the run's GPU (atld, after its render-path choice): `ro.opengles.version` (`gles_version`).
#![forbid(unsafe_code)]

use std::fmt;
use std::sync::atomic::AtomicU32;

use atl_bionic::image::{AddError, Image};
use atl_bionic::props::Area;

/// The ABI lists' rule (AOSP board_config.mk over arches.toml `native_bridge`); the harness's `device_abis` calls it too.
pub mod abilist;

#[cfg(test)]
mod host_isa;

mod abis {
    include!(concat!(env!("OUT_DIR"), "/abis.rs"));
}

/// A property: name, value.
pub type Property = (String, String);

/// Values that are this runtime's choice, not derivable from the AOSP tree or the host.
const CONSTANTS: &[(&str, &str)] = &[
    // Build.BRAND / MANUFACTURER / MODEL / DEVICE / PRODUCT: the runtime, not the host hardware (apps key device quirks on them; no real device's quirks apply)
    ("ro.product.brand", "ATL"),
    ("ro.product.manufacturer", "ATL"),
    ("ro.product.model", "ATL"),
    ("ro.product.device", "atl"),
    ("ro.product.name", "atl"),
    // a Wi-Fi tablet, no telephony (manager 2026-11-27, Q1): the characteristics AOSP's tablet products set. SettingsLib PhoneMediaDevice.isTablet and DeviceIconUtil read "tablet"; OMXStore isTV reads "tv" only
    ("ro.build.characteristics", "tablet"),
    // no boot sequence: an app process starts on a booted system. Android sets it in ActivityManagerService finishBooting
    ("sys.boot_completed", "1"),
    // the NativeBridge core (atl-native-bridge `LIBRARY`): AndroidRuntime::startVm turns it into `-XX:NativeBridge=` for zygote's children, as atl-app-launcher's app mode does
    ("ro.dalvik.vm.native.bridge", "libatl_native_bridge.so"),
    // the device's choice of Codec2 HAL, a vendor property on Android: AIDL (`IComponentStore` through servicemanager, frameworks/av codec2 HalSelection.cpp IsCodec2AidlHalSelected; the aidl_hal flag is on in our release).
    // Unset it reads "hidl", and Codec2Client::CacheServiceNames CHECK-aborts without hwservicemanager, which ATL has none of (measured 2026-11-06, native-load stage 8)
    ("media.c2.hal.selection", "aidl"),
    // MediaExtractorFactory.cpp:47 defaults to true: extractors then run in a media.extractor process, which ATL does not start (atl-media-extractors serves the name in-process). false loads them in-process, where the sandbox's plugin dirs are the only dependency (see native-load stage 9)
    ("media.stagefright.extractremote", "false"),
    // MediaMetricsItem.cpp isEnabled: media.metrics is unserved here, so getService waited 5 s per bind try (SVC_TRIES) in every process before returning null. 0 makes isEnabled false: getService returns at once. Retires when a MediaMetricsService is served in-app
    ("media.metrics.enabled", "0"),
    // libcutils ashmem-dev.cpp __has_memfd_support: memfd only when both are true, else it opens /dev/ashmem, which Linux lacks (Codec2's FMQ and input buffers then fail NO_MEMORY, measured 2026-11-07, native-load stage 9). Every Treble device (Android 8+) sets ro.treble.enabled=true
    ("ro.treble.enabled", "true"),
    ("sys.use_memfd", "true"),
    // apexd.cpp OnAllPackagesReady sets it once every APEX is activated; ATL's APEX contents are laid out (atld system_layout) before any process starts, so every process starts past that point
    ("apex.all.ready", "true"),
    // base_system.mk PRODUCT_SYSTEM_PROPERTIES: in every device's /system/build.prop (atrace: no tags on). The converter's build.prop does not read product makefiles
    ("debug.atrace.tags.enableflags", "0"),
    // a product without RenderScript (no libRS, no libcompiler_rt in ATL's build): ZygoteInit.preloadSharedLibraries loads libcompiler_rt unless it is set, as products that drop RenderScript set it; RenderScript.java's own check reads it too
    ("config.disable_renderscript", "1"),
    // a device without cameras: ATL publishes no media.camera. CameraManager and libcamera_client then answer "no camera" at once; unset, CameraBase::getCameraService (Camera.getNumberOfCameras) waits for the service forever, holding its lock.
    // Retires when a camera service lands
    ("config.disable_cameraservice", "1"),
    // ActivityTaskManagerService retrieveSettings writes DisplayProperties.debug_force_rtl from Settings.Global development_force_rtl at system start; ATL has no such setting, so its default 0 -> "false"
    ("debug.force_rtl", "false"),
    // this device's bootloader state: unlocked, with no verified boot (manager 2026-11-23). "orange" = Unverified; "green" would claim a verified boot ATL cannot back. hal/lib.rs get_boot_info maps orange to Unverified (:53-59); adbd reads orange as unlocked (packages/modules/adb/daemon/main.cpp:221), so `ro.adb.secure` (build.prop) decides auth
    ("ro.boot.verifiedbootstate", "orange"),
    // device_state of the same device. hal/lib.rs reads "unlocked" as device_boot_locked = false (:30-40), so the attested verified-boot key is 32 zero bytes (:43-52). Unset reads as "no-prop" and logs an error there. Digest and public key digest stay unset: the HAL reports 32 zero bytes for both (:25, :41-42)
    ("ro.boot.vbmeta.device_state", "unlocked"),
    // a priv-app's privileged permission follows the privapp-permissions allowlist and an absent row fails the start (atl-services-types permission::privapp_allowlist), as on a device
    // whose product sets enforce. Unset reads as DISABLE (every priv-app gets every privileged permission; RoSystemProperties :76-81); AOSP's GSI sets disable (gsi_system_ext.prop, a TODO)
    ("ro.control_privapp_permissions", "enforce"),
    // ART's dexopt settings, in every 64-bit-only device's images: core_64_bit_only.mk:27,30 (libartbase reads ro.zygote from the area to pick the ISAs artd compiles for; unset, getDexoptNeeded fails) and default_art_config.mk:230-231 (dex2oat's heap)
    ("ro.zygote", "zygote64"),
    ("dalvik.vm.dex2oat64.enabled", "true"),
    ("dalvik.vm.dex2oat-Xms", "64m"),
    ("dalvik.vm.dex2oat-Xmx", "512m"),
    // the app image's compression (runtime_libart.mk:100); artd passes it as --image-format
    ("dalvik.vm.appimageformat", "lz4"),
];

/// DisplayMetrics.getDeviceDensity reads it (after `qemu.sf.lcd_density`) into DENSITY_DEVICE / DENSITY_DEVICE_STABLE; SurfaceFlinger likewise. A device's vendor build.prop states its panel's; here the host display's dpi (DisplayModel), the density the services report.
pub const LCD_DENSITY: &str = "ro.sf.lcd_density";

/// [`LCD_DENSITY`] for a display of `dpi`.
pub fn lcd_density(dpi: i32) -> Property {
    (LCD_DENSITY.to_owned(), dpi.to_string())
}

/// `persist.sys.locale`: the desktop's UI language. AOSP's readLocale reads it first (AndroidRuntime.cpp:471), so the app's locale is this tag.
pub const PERSIST_LOCALE: &str = "persist.sys.locale";

/// [`PERSIST_LOCALE`] for the BCP-47 tag `tag`.
pub fn persist_locale(tag: &str) -> Property {
    (PERSIST_LOCALE.to_owned(), tag.to_owned())
}

/// `persist.sys.timezone`: the host's zone id. AOSP's TimeZone.getDefault reads it through RuntimeInit's supplier (RuntimeInit.java:252); unset, the default is GMT.
pub const PERSIST_TIMEZONE: &str = "persist.sys.timezone";

/// [`PERSIST_TIMEZONE`] for the zone id `id`.
pub fn persist_timezone(id: &str) -> Property {
    (PERSIST_TIMEZONE.to_owned(), id.to_owned())
}

/// `persist.sys.device_name`: the host's name for itself, the default of `Settings.Global.DEVICE_NAME` (Settings > About > Device name).
/// AOSP has no such property: its SettingsProvider defaults the setting to `Build.MODEL` (DatabaseHelper.getDefaultDeviceName), which stays the runtime's identity (`ro.product.model`); the name of the property is this runtime's, in the family of [`PERSIST_LOCALE`] and [`PERSIST_TIMEZONE`].
/// The patch to frameworks/base reads it when the provider first creates a data root's settings; unset, the provider keeps `Build.MODEL`. A user's change of the setting wins from then on.
pub const PERSIST_DEVICE_NAME: &str = "persist.sys.device_name";

/// [`PERSIST_DEVICE_NAME`] for the host's name `name`; at most 91 bytes (a non-`ro.` value: `atl_platform_host::DEVICE_NAME_MAX_BYTES`).
pub fn persist_device_name(name: &str) -> Property {
    (PERSIST_DEVICE_NAME.to_owned(), name.to_owned())
}

/// Why the default set or its area could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A build.prop line that is neither a comment nor `name=value` (1-based line number).
    BuildProp { line: usize, text: String },
    /// bionic's add refused the property (`AddError`: duplicate, value too long, area full, ...).
    Add { name: String, error: AddError },
    /// A device ABI that no engine of this build's board runs.
    Abi(String),
    /// An area file that does not read back.
    Area(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BuildProp { line, text } => {
                write!(f, "build.prop line {line}: not `name=value`: {text:?}")
            }
            Error::Add { name, error } => write!(f, "property {name}: not added: {error:?}"),
            Error::Abi(abi) => write!(f, "device ABI {abi:?}: not on this build's board"),
            Error::Area(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Error {}

/// `name=value` lines of a build.prop file, in order; blank lines and `#` comments skipped, name and value trimmed (init `load_properties_from_file`).
/// Only what the converter writes is accepted: `name?=value` (set unless set) and `import` are not.
pub fn parse_build_prop(text: &str) -> Result<Vec<Property>, Error> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || Error::BuildProp {
            line: i + 1,
            text: raw.to_owned(),
        };
        let (name, value) = line.split_once('=').ok_or_else(bad)?;
        let name = name.trim();
        if name.is_empty() || name.ends_with('?') || name.contains(char::is_whitespace) {
            return Err(bad());
        }
        out.push((name.to_owned(), value.trim().to_owned()));
    }
    Ok(out)
}

/// The DMABUF system heap: Codec2's default linear allocator without /dev/ion (frameworks/av C2Store.cpp `using_ion`, `fetchDmaBufAllocator`). A sandbox grants it only when present.
pub const DMA_HEAP_SYSTEM: &str = "/dev/dma_heap/system";

/// `debug.stagefright.c2-poolmask` with the BLOB bit: C2Store.cpp `GetCodec2PoolMask`'s default (1 << ION | 1 << BUFFERQUEUE, C2PlatformAllocatorStore ION = PLATFORM_START = 0x10, BUFFERQUEUE = 0x12) + 1 << BLOB (0x13); `GetPreferredLinearAllocatorId` then picks C2AllocatorBlob (gralloc BLOB buffers) for linear blocks.
const POOLMASK_BLOB: &str = "0xd0000";

/// Codec2's linear-block allocator tier (capability tiers, one module): the host's DMABUF system heap where it is openable, AOSP's default; else gralloc BLOB buffers, the baseline every host with our gralloc has. Same `C2Allocator` interface either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinearTier {
    /// DMABUF heap ioctl in the app process; the poolmask stays AOSP's default.
    DmaBufHeap,
    /// gralloc BLOB through the allocator service; the poolmask gets the BLOB bit.
    GrallocBlob,
}

impl LinearTier {
    /// Opens [`DMA_HEAP_SYSTEM`] read-only as C2DmaBufAllocator does (BufferAllocator `OpenDmabufHeap`, O_RDONLY): openable -> `DmaBufHeap`. Existence alone is not enough: a node the user may not open fails every allocation.
    pub fn probe() -> Self {
        if std::fs::File::open(DMA_HEAP_SYSTEM).is_ok() {
            LinearTier::DmaBufHeap
        } else {
            LinearTier::GrallocBlob
        }
    }

    /// The name the tier log line uses.
    pub fn name(self) -> &'static str {
        match self {
            LinearTier::DmaBufHeap => "dmabuf-heap",
            LinearTier::GrallocBlob => "gralloc-blob",
        }
    }
}

/// The device's GLES version: ActivityTaskManagerService reads it into ConfigurationInfo.reqGlEsVersion (`SystemProperties.getInt`, decimal), and apps compare it against `major << 16 | minor`.
pub const GLES_VERSION: &str = "ro.opengles.version";

/// [`GLES_VERSION`] from a GLES context's GL_VERSION string, which the GLES spec fixes as `OpenGL ES <major>.<minor><space><vendor info>`: the version the driver actually exposes, never a claimed one.
/// None for any other shape (a desktop GL string, garbage): the property then stays unset, as on a device without it (GL_ES_VERSION_UNDEFINED).
pub fn gles_version(gl_version: &str) -> Option<Property> {
    let rest = gl_version.strip_prefix("OpenGL ES ")?;
    let number = rest.split(' ').next()?;
    let (major, minor) = number.split_once('.')?;
    let major: u16 = major.parse().ok()?;
    let minor: u16 = minor.parse().ok()?;
    let encoded = (u32::from(major) << 16) | u32::from(minor);
    Some((GLES_VERSION.to_owned(), encoded.to_string()))
}

/// The ABIs of this build's board, preferred first: the host's CPU ABIs, then those of every engine its arches.toml `native_bridge` lists, whether or not a tree holds it.
/// The device ABIs of a build-dir run; an install tree's are the ones it has (atld `--abi`).
pub fn board_abis() -> Vec<&'static str> {
    abis::BOARD.iter().map(|(abi, ..)| *abi).collect()
}

/// `[abilist, abilist64, abilist32]` of the device ABIs `device`, in its order, each with `board`'s pointer width. An ABI the board lacks is refused: nothing in this build could run it.
fn abilists(board: &[(&str, &str, u32)], device: &[&str]) -> Result<[String; 3], Error> {
    let device = device
        .iter()
        .map(|name| {
            board
                .iter()
                .find(|(abi, ..)| abi == name)
                .map(|&(abi, isa, pointer_bits)| abilist::Abi {
                    abi: abi.to_owned(),
                    isa: isa.to_owned(),
                    pointer_bits,
                })
                .ok_or_else(|| Error::Abi((*name).to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(abilist::lists(&device))
}

/// The default set: `build_prop`'s properties, `CONSTANTS`, the linear allocator tier's properties, the ABI lists of `device_abis` (preferred first), the host's ISA features, then the fingerprint derived from them.
pub fn defaults(
    build_prop: &str,
    tier: LinearTier,
    device_abis: &[&str],
) -> Result<Vec<Property>, Error> {
    let mut props = parse_build_prop(build_prop)?;
    props.extend(
        CONSTANTS
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned())),
    );
    if tier == LinearTier::GrallocBlob {
        props.push((
            "debug.stagefright.c2-poolmask".to_owned(),
            POOLMASK_BLOB.to_owned(),
        ));
    }
    let [all, l64, l32] = abilists(abis::BOARD, device_abis)?;
    for (name, value) in [
        ("ro.product.cpu.abilist", all),
        ("ro.product.cpu.abilist32", l32),
        ("ro.product.cpu.abilist64", l64),
    ] {
        props.push((name.to_owned(), value));
    }
    // Without this dex2oat takes its variant default: rv64gcv_zba_zbb_zbs on riscv64, code a board lacking V or Zbs dies on. The boot image gets the same row's isa (xtask host_art).
    if let Some((set, features)) = abis::ISA_FEATURES {
        props.push((format!("dalvik.vm.isa.{set}.features"), features.to_owned()));
    }
    let fingerprint = fingerprint(&props);
    props.push(("ro.build.fingerprint".to_owned(), fingerprint));
    Ok(props)
}

/// init `ConstructBuildFingerprint` (system/core/init/property_service.cpp), non-legacy, without the 16 KiB-page developer option:
/// `brand/name/device:release_or_codename/id/incremental:type/tags`, each part "unknown" when unset.
fn fingerprint(props: &[Property]) -> String {
    let get = |name: &str| {
        props
            .iter()
            .find(|(n, _)| n == name)
            .map_or("unknown", |(_, v)| v.as_str())
    };
    format!(
        "{}/{}/{}:{}/{}/{}:{}/{}",
        get("ro.product.brand"),
        get("ro.product.name"),
        get("ro.product.device"),
        get("ro.build.version.release_or_codename"),
        get("ro.build.id"),
        get("ro.build.version.incremental"),
        get("ro.build.type"),
        get("ro.build.tags"),
    )
}

/// The properties an area file holds, sorted by name as getprop sorts them.
pub fn entries(area: &[u8]) -> Result<Vec<Property>, Error> {
    let words: Vec<AtomicU32> = area
        .chunks(4)
        .map(|c| {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            AtomicU32::new(u32::from_ne_bytes(w))
        })
        .collect();
    let area =
        Area::new(&words).map_err(|e| Error::Area(format!("not a property area ({e:?})")))?;
    let mut entries = area
        .entries()
        .ok_or_else(|| Error::Area("corrupt property area".to_owned()))?;
    entries.sort();
    Ok(entries)
}

/// The property-area file holding `props`,built by bionic's add in order; the first property bionic refuses fails it.
pub fn area(props: &[Property]) -> Result<Vec<u8>, Error> {
    let mut image = Image::new();
    for (name, value) in props {
        image.add(name, value).map_err(|error| Error::Add {
            name: name.clone(),
            error,
        })?;
    }
    Ok(image.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_bionic::props::{Area, VALUE_MAX, value_len};
    use std::sync::atomic::AtomicU32;

    // the converter's output for a user build: the release lines, then the variant block (buildVariant = user, gen_build_prop.py)
    const BUILD_PROP: &str = "# generated\nro.build.id=BP2A.1\n\nro.build.version.release_or_codename = 16\nro.build.version.sdk=36\nro.build.version.incremental=0123456789ab\nro.build.tags=dev-keys\nro.build.type=user\nro.secure=1\nsecurity.perf_harden=1\nro.adb.secure=1\nro.allow.mock.location=0\nro.debuggable=0\n";

    fn words(bytes: &[u8]) -> Vec<AtomicU32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| AtomicU32::new(u32::from_ne_bytes(*c)))
            .collect()
    }

    fn read(area: &Area, name: &str) -> Option<String> {
        let pi = area.find(name.as_bytes())?;
        let mut out = [0u8; VALUE_MAX];
        let len = value_len(area.read(pi, &mut out));
        Some(String::from_utf8_lossy(&out[..len]).into_owned())
    }

    /// Mesa's GL_VERSION on the d3d12 and llvmpipe paths (gpu-readback.md S2) -> 3 << 16 | 1 = 196609 and 3 << 16 | 2 = 196610, read back from an area as SystemProperties would.
    /// Break: desktop GL and malformed strings set nothing; a missing area entry reads None.
    #[test]
    fn gles_version_from_gl_version() {
        let d3d12 = gles_version("OpenGL ES 3.1 Mesa 25.0.7-2").unwrap();
        let llvmpipe = gles_version("OpenGL ES 3.2 Mesa 25.0.7-2").unwrap();
        assert_eq!(d3d12, (GLES_VERSION.to_owned(), "196609".to_owned()));
        assert_eq!(llvmpipe.1, "196610");
        assert_eq!(gles_version("OpenGL ES 2.0").unwrap().1, "131072");
        for bad in [
            "4.6 (Compatibility Profile) Mesa 25.0.7",
            "OpenGL ES-CM 1.1 Mesa",
            "OpenGL ES 3",
            "OpenGL ES x.1",
            "",
        ] {
            assert_eq!(gles_version(bad), None, "{bad:?}");
        }
        let mut props = defaults(BUILD_PROP, LinearTier::DmaBufHeap, &board_abis()).unwrap();
        let bytes = area(&props).unwrap();
        let w = words(&bytes);
        assert_eq!(read(&Area::new(&w).unwrap(), GLES_VERSION), None);
        props.push(d3d12);
        let bytes = area(&props).unwrap();
        let w = words(&bytes);
        assert_eq!(
            read(&Area::new(&w).unwrap(), GLES_VERSION).as_deref(),
            Some("196609")
        );
    }

    /// The rows of arches.toml riscv64 and the features rustc reports for them (`rustc --print cfg`, base and `+zba,+zbb`).
    /// Break: a variant built without Zba must not get the base row's string, and a feature set no row names gets none.
    #[test]
    fn host_isa_follows_the_target_features() {
        let rows = ["rv64gc_zba_zbb", "rv64gc"];
        let select = |enabled| host_isa::select(&rows, enabled);
        assert_eq!(select("a,c,m,zba,zbb,zca,zicsr"), Some("rv64gc_zba_zbb"));
        assert_eq!(select("a,c,m,zca,zicsr"), Some("rv64gc"));
        assert_eq!(select("a,c,m,zba"), None);
    }

    #[test]
    fn build_prop_lines() {
        let p = parse_build_prop(BUILD_PROP).unwrap();
        assert_eq!(
            p[1],
            ("ro.build.version.release_or_codename".into(), "16".into())
        );
        // the fixture's four release lines, the build number and six variant lines; the comment and blank line skipped
        assert_eq!(p.len(), 11);
        for bad in ["novalue", "ro.x?=1", "=1", "a b=1"] {
            assert!(
                matches!(
                    parse_build_prop(&format!("# c\n{bad}\n")),
                    Err(Error::BuildProp { line: 2, .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn defaults_readable_from_the_area() {
        let bytes =
            area(&defaults(BUILD_PROP, LinearTier::DmaBufHeap, &board_abis()).unwrap()).unwrap();
        let w = words(&bytes);
        let a = Area::new(&w).unwrap();
        assert_eq!(read(&a, "ro.build.version.sdk").as_deref(), Some("36"));
        assert_eq!(read(&a, "sys.boot_completed").as_deref(), Some("1"));
        assert_eq!(read(&a, "ro.debuggable").as_deref(), Some("0"));
        // the user variant from build.prop (not CONSTANTS): adbd's auth on the orange build depends on ro.adb.secure
        assert_eq!(read(&a, "ro.build.type").as_deref(), Some("user"));
        assert_eq!(read(&a, "ro.adb.secure").as_deref(), Some("1"));
        assert_eq!(read(&a, "media.metrics.enabled").as_deref(), Some("0"));
        // what every device sets (apexd, base_system.mk, ATMS retrieveSettings; the A024 dump has these exact values)
        assert_eq!(read(&a, "apex.all.ready").as_deref(), Some("true"));
        assert_eq!(
            read(&a, "debug.atrace.tags.enableflags").as_deref(),
            Some("0")
        );
        assert_eq!(read(&a, "debug.force_rtl").as_deref(), Some("false"));
        // Wi-Fi tablet, no telephony (Q1, manager 2026-11-27): SettingsLib PhoneMediaDevice.isTablet and DeviceIconUtil read this prop for "tablet"
        assert_eq!(
            read(&a, "ro.build.characteristics").as_deref(),
            Some("tablet")
        );
        // the boot state of an unlocked device with no verified boot (CONSTANTS): orange, never green
        assert_eq!(
            read(&a, "ro.boot.verifiedbootstate").as_deref(),
            Some("orange")
        );
        assert_eq!(
            read(&a, "ro.boot.vbmeta.device_state").as_deref(),
            Some("unlocked")
        );
        // the services enforce the privapp allowlist: RoSystemProperties.CONTROL_PRIVAPP_PERMISSIONS_ENFORCE reads "enforce"
        assert_eq!(
            read(&a, "ro.control_privapp_permissions").as_deref(),
            Some("enforce")
        );
        // getprop's view (--dump): every property once, values as written, a long ro. value whole
        let all = a.entries().unwrap();
        assert_eq!(
            all.len(),
            defaults(BUILD_PROP, LinearTier::DmaBufHeap, &board_abis())
                .unwrap()
                .len()
        );
        assert!(all.contains(&("apex.all.ready".to_owned(), "true".to_owned())));
        assert!(
            all.iter()
                .any(|(n, v)| n == "ro.build.fingerprint" && v.starts_with("ATL/atl/atl:16/"))
        );
        // the density is the display's, added by atld once it is known
        assert_eq!(read(&a, LCD_DENSITY), None);
        assert_eq!(lcd_density(240), (LCD_DENSITY.to_owned(), "240".to_owned()));
        assert_eq!(
            persist_locale("zh-TW"),
            ("persist.sys.locale".to_owned(), "zh-TW".to_owned())
        );
        assert_eq!(
            persist_timezone("Asia/Taipei"),
            ("persist.sys.timezone".to_owned(), "Asia/Taipei".to_owned())
        );
        // the device name is the host's, added by atld; the runtime's identity stays "ATL"
        assert_eq!(read(&a, "persist.sys.device_name"), None);
        assert_eq!(read(&a, "ro.product.model").as_deref(), Some("ATL"));
        assert_eq!(
            persist_device_name("Fixture Laptop"),
            (
                "persist.sys.device_name".to_owned(),
                "Fixture Laptop".to_owned()
            )
        );
        // init's layout over the constants above and the fixture's id / release / incremental / tags
        assert_eq!(
            read(&a, "ro.build.fingerprint").as_deref(),
            Some("ATL/atl/atl:16/BP2A.1/0123456789ab:user/dev-keys")
        );
        // unset keys stay unset: their readers' defaults apply
        assert_eq!(read(&a, "ro.hw_timeout_multiplier"), None);
        // the heap tier keeps AOSP's default poolmask
        assert_eq!(read(&a, "debug.stagefright.c2-poolmask"), None);
    }

    /// property_get_int32 parses with strtoll base 0: 0xd0000 = 1<<16 | 1<<18 | 1<<19 (ION, BUFFERQUEUE, BLOB)
    #[test]
    fn blob_tier_sets_the_blob_bit() {
        let props = defaults(BUILD_PROP, LinearTier::GrallocBlob, &board_abis()).unwrap();
        let mask = props
            .iter()
            .find(|(n, _)| n == "debug.stagefright.c2-poolmask")
            .map(|(_, v)| v.as_str())
            .unwrap();
        let mask = i64::from_str_radix(mask.trim_start_matches("0x"), 16).unwrap();
        assert_eq!(mask, (1 << 0x10) | (1 << 0x12) | (1 << 0x13));
    }

    /// arches.toml on an x86_64 host (`native_bridge` arm64, arm): CPU ABI x86_64, bridged 64-bit arm64-v8a, bridged 32-bit armeabi-v7a, armeabi. No riscv64 or x86: no engine runs them.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn board_on_x86_64() {
        assert_eq!(
            board_abis(),
            ["x86_64", "arm64-v8a", "armeabi-v7a", "armeabi"]
        );
    }

    /// arches.toml on a riscv64 host (`native_bridge` arm64): CPU ABI riscv64, bridged 64-bit arm64-v8a; no 32-bit ABI (the 32-bit engine is not measured on riscv64).
    #[cfg(target_arch = "riscv64")]
    #[test]
    fn board_on_riscv64() {
        assert_eq!(board_abis(), ["riscv64", "arm64-v8a"]);
    }

    /// A riscv64 board with both engines (rows as arches.toml's guests).
    const BOARD: &[(&str, &str, u32)] = &[
        ("riscv64", "riscv64", 64),
        ("arm64-v8a", "arm64", 64),
        ("armeabi-v7a", "arm", 32),
        ("armeabi", "arm", 32),
    ];

    /// The device states what it can execute: a tree without an engine lists the host ABI alone, each engine it holds adds that guest's ABIs to its width's list.
    #[test]
    fn abi_lists_follow_the_engines_held() {
        let of = |device: &[&str]| abilists(BOARD, device).unwrap();
        assert_eq!(of(&["riscv64"]), ["riscv64", "riscv64", ""]);
        assert_eq!(
            of(&["riscv64", "arm64-v8a"]),
            ["riscv64,arm64-v8a", "riscv64,arm64-v8a", ""]
        );
        assert_eq!(
            of(&["riscv64", "armeabi-v7a", "armeabi"]),
            [
                "riscv64,armeabi-v7a,armeabi",
                "riscv64",
                "armeabi-v7a,armeabi"
            ]
        );
        assert_eq!(
            abilists(BOARD, &["riscv64", "x86"]),
            Err(Error::Abi("x86".into()))
        );
    }

    /// The area states the caller's list, not the board's: the host ABI alone leaves no foreign one in any of the three.
    #[test]
    fn area_lists_the_callers_abis() {
        let host = board_abis()[0];
        let bytes = area(&defaults(BUILD_PROP, LinearTier::DmaBufHeap, &[host]).unwrap()).unwrap();
        let props = entries(&bytes).unwrap();
        let value = |name: &str| {
            props
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(value("ro.product.cpu.abilist"), Some(host));
        assert_eq!(value("ro.product.cpu.abilist64"), Some(host));
        assert_eq!(value("ro.product.cpu.abilist32"), Some(""));
        assert!(entries(b"not an area").is_err());
    }

    #[test]
    fn fingerprint_unknown_parts() {
        let props = vec![("ro.product.brand".to_owned(), "b".to_owned())];
        assert_eq!(
            fingerprint(&props),
            "b/unknown/unknown:unknown/unknown/unknown:unknown/unknown"
        );
    }

    #[test]
    fn add_errors_fail_the_area() {
        // a build.prop setting a constant: bionic's add refuses the second
        let dup = format!("{BUILD_PROP}ro.product.brand=x\n");
        assert_eq!(
            area(&defaults(&dup, LinearTier::DmaBufHeap, &board_abis()).unwrap()),
            Err(Error::Add {
                name: "ro.product.brand".into(),
                error: AddError::Exists
            })
        );
        // a mutable property must fit PROP_VALUE_MAX (92) with its NUL
        let long = vec![("persist.x".to_owned(), "v".repeat(VALUE_MAX))];
        assert_eq!(
            area(&long),
            Err(Error::Add {
                name: "persist.x".into(),
                error: AddError::ValueTooLong
            })
        );
    }
}
