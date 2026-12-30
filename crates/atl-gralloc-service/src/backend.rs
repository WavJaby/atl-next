// SPDX-License-Identifier: AGPL-3.0-or-later
//! The allocation backend, two backings behind one `allocate`: GBM (dma-bufs from the host's DRM device, LINEAR or a layout GBM picks from the request's modifier set; the baseline) and udmabuf (memfd pages, udmabuf.rs). Which buffers take udmabuf is the run's tier, asked for by atld (node::choose_allocator_tier): none, the CPU-read ones, or all ([`on_udmabuf`]).
//! GBM objects are not `Send`, so one thread owns the device and serves allocation requests over a channel; the binder threads only send requests.
//! Node choice is by trial, not by driver name: every node under the DRM directory is opened and asked for a test buffer in `candidates` order (real GPUs before virtual ones, `renderD*` before `card*`), and the first that gives one wins.
//! Render nodes are tried first because on real GPUs they allocate without master rights; a driver that only allocates dumb / linear buffers on its card node (the kernel's `vgem`, which the WSL setup uses: measured 2026-11-04 on 6.6.87.2-microsoft-standard-WSL2, `DRM_IOCTL_MODE_CREATE_DUMB` on `renderD128` fails EACCES, on `card0` works) is found the same way.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use atl_gralloc::descriptor::{Checked, Descriptor};
use atl_gralloc::format::{
    BLOB, BLOB_ROW_BYTES, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, RGBA_8888,
};
use atl_gralloc::handle::DeviceNumber;
use atl_gralloc::node::AllocatorTier;
use atl_gralloc::usage;
use gbm::{BufferObjectFlags, Device, Format, Modifier};
use rustix::fs::{SeekFrom, seek};

use crate::prime;
use crate::udmabuf::{self, Udmabuf};

/// Where DRM nodes live (the kernel's, `drm_core`).
pub const DRM_DIR: &str = "/dev/dri";

/// The size of the buffer a node is asked for to prove it allocates. Any valid size does; 64 x 64 is what the gate allocates.
const PROBE_EDGE: i32 = 64;

/// GBM flags per usage bit for a modifier-set allocation, OR'd over the request's usage: the GPU reads and draws it.
const USAGE_FLAGS: &[(u64, BufferObjectFlags)] = &[
    (usage::GPU_RENDER_TARGET, BufferObjectFlags::RENDERING),
    (usage::GPU_TEXTURE, BufferObjectFlags::RENDERING),
];

/// The GBM flags for a request: exactly LINEAR when the set is `[LINEAR]` (the linear tier and CPU usage: the flags every buffer had before modifier sets, kept so vgem / WSL allocate as before), else the usage table.
fn flags_for(usage: u64, modifiers: &[u64]) -> BufferObjectFlags {
    if modifiers == [DRM_FORMAT_MOD_LINEAR] {
        return BufferObjectFlags::LINEAR;
    }
    USAGE_FLAGS
        .iter()
        .filter(|(bit, _)| usage & bit != 0)
        .fold(BufferObjectFlags::empty(), |acc, (_, f)| acc | *f)
}

/// The request a node must serve to be chosen: the window buffer shape the gate allocates.
fn probe_request() -> Checked {
    Descriptor {
        name: b"probe".to_vec(),
        width: PROBE_EDGE,
        height: PROBE_EDGE,
        layer_count: 1,
        format: RGBA_8888,
        usage: usage::CPU_MASK,
        reserved_size: 0,
        option_names: vec![],
        modifiers: vec![DRM_FORMAT_MOD_LINEAR],
    }
    .check()
    .expect("the probe request is in the supported set")
}

/// Counters of the backend's tiers and fallbacks.
#[derive(Debug, Default)]
pub struct Counters {
    /// LINEAR buffers the driver reported with modifier INVALID, stored as LINEAR. vgem does this (WSL).
    pub modifier_invalid_linear: AtomicU64,
    /// Buffers allocated from a probed modifier set (`gbm_bo_create_with_modifiers2`): the modifier tier.
    pub alloc_modifier: AtomicU64,
    /// Buffers allocated with set `[INVALID]` (`gbm_bo_create`, usage flags, no modifier): the implicit tier (node::with_implicit).
    pub alloc_implicit: AtomicU64,
    /// Buffers allocated with set `[LINEAR]` (GBM LINEAR flag): CPU usage, or the linear tier (no probe list). The node probe's own buffer included.
    pub alloc_linear: AtomicU64,
    /// Buffers on udmabuf (memfd pages), its probe buffer included.
    pub alloc_udmabuf: AtomicU64,
    /// cpu-udmabuf tier: CPU-read buffers udmabuf refused (the kernel's `size_limit_mb`, default 64), allocated on GBM instead.
    pub udmabuf_to_gbm: AtomicU64,
}

/// One `/dev/udmabuf` buffer for `c` (udmabuf.rs `layout`: LINEAR, pitch aligned, size page-rounded).
fn alloc_udmabuf(u: &Udmabuf, c: &Checked, counters: &Counters) -> Result<Dmabuf, BackendError> {
    let (pitch, size) = udmabuf::layout(c).map_err(BackendError::Alloc)?;
    let fd = u.create(size).map_err(|e| {
        BackendError::Alloc(format!(
            "udmabuf of {size} bytes (kernel page {} bytes): {e}",
            udmabuf::page()
        ))
    })?;
    counters.alloc_udmabuf.fetch_add(1, Ordering::Relaxed);
    Ok(Dmabuf {
        fd,
        pitch,
        size,
        modifier: DRM_FORMAT_MOD_LINEAR,
        udmabuf: true,
    })
}

/// Whether `c` allocates on udmabuf under `tier`. cpu-udmabuf: CPU reads want cached memory; a CPU-written, never-read buffer stays where the GPU samples it fastest.
fn on_udmabuf(tier: AllocatorTier, c: &Checked) -> bool {
    match tier {
        AllocatorTier::Gbm => false,
        AllocatorTier::CpuUdmabuf => {
            usage::cpu_reads(c.usage) && c.modifiers.contains(&DRM_FORMAT_MOD_LINEAR)
        }
        AllocatorTier::Udmabuf => true,
    }
}

/// The udmabuf device when `want` uses it and it allocates the probe request; else why not.
fn open_udmabuf(want: AllocatorTier, dev: &Path, counters: &Counters) -> Result<Udmabuf, String> {
    if want == AllocatorTier::Gbm {
        return Err("not requested".to_owned());
    }
    let u = Udmabuf::open(dev).map_err(|e| format!("{}: {e}", dev.display()))?;
    alloc_udmabuf(&u, &probe_request(), counters).map_err(|e| e.to_string())?;
    Ok(u)
}

/// One buffer.
#[derive(Debug)]
pub struct Dmabuf {
    pub fd: OwnedFd,
    /// Bytes per row.
    pub pitch: u32,
    /// Bytes the dma-buf holds.
    pub size: u64,
    /// The layout's DRM modifier: the one GBM picked from the set; `LINEAR` (0) for a `[LINEAR]` request even when the driver answers "invalid" for it (vgem does).
    pub modifier: u64,
    /// The backing: udmabuf, else GBM.
    pub udmabuf: bool,
}

#[derive(Debug)]
pub enum BackendError {
    /// No node can allocate; one line per node tried.
    NoNode(Vec<String>),
    /// The device refused this buffer.
    Alloc(String),
    /// The GBM thread is gone.
    Gone,
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoNode(tried) if tried.is_empty() => write!(
                f,
                "no DRM node under {DRM_DIR}: gralloc needs a DRM device that allocates buffers (on WSL: `sudo modprobe vgem`, and be in groups video and render)"
            ),
            Self::NoNode(tried) => write!(
                f,
                "no DRM node can allocate a linear buffer ({}); on WSL: `sudo modprobe vgem`, and be in groups video and render",
                tried.join("; ")
            ),
            Self::Alloc(why) => write!(f, "GBM allocation failed: {why}"),
            Self::Gone => write!(f, "the GBM thread has ended"),
        }
    }
}

impl std::error::Error for BackendError {}

struct Request {
    checked: Checked,
    reply: Sender<Result<Dmabuf, BackendError>>,
}

/// A handle to the GBM thread.
pub struct Backend {
    tx: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
    node: PathBuf,
    /// `node`'s st_rdev: every handle carries it, on both tiers (the udmabuf tier keeps the run's node as the buffers' identity: the importers compare it with the node atld named).
    device: DeviceNumber,
    /// The tier that runs, and why (the request, or why a udmabuf request fell back to GBM).
    tier: (AllocatorTier, String),
    counters: Arc<Counters>,
}

/// The trial order: real GPU nodes first, then virtual ones (`atl_gralloc::node::is_virtual_node`: vgem, vkms; decided by the kernel driver under `sys_drm`, never by host); inside each, `renderD*` before `card*`, ties by node number.
/// Not by `boot_vga`: on a two-GPU host it names the display adapter, not the faster renderer (sifive 2026-12-17: boot_vga is the GTX 1050 under nouveau, glmark2 765 vs the PowerVR's 2088 on renderD128). The display-following tier runs before any trial.
fn candidates(dir: &Path, sys_drm: &Path) -> Vec<PathBuf> {
    let mut nodes = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let (card, number) = if let Some(n) = name.strip_prefix("renderD") {
                (false, n)
            } else if let Some(n) = name.strip_prefix("card") {
                (true, n)
            } else {
                continue;
            };
            let number: u32 = number.parse().unwrap_or(u32::MAX);
            let virtual_node = atl_gralloc::node::is_virtual_node(sys_drm, &name);
            nodes.push(((virtual_node, card, number, name), e.path()));
        }
    }
    nodes.sort();
    nodes.into_iter().map(|(_, p)| p).collect()
}

fn gbm_format(fourcc: u32) -> Result<Format, BackendError> {
    Format::try_from(fourcc)
        .map_err(|_| BackendError::Alloc(format!("fourcc {fourcc:#x} is not a DRM format")))
}

/// The one allocation entry. Set `[LINEAR]`: plain create with the LINEAR flag (the CPU path maps the dma-buf and indexes it by pitch). Set `[INVALID]`: plain create with the usage flags, modifier INVALID (the implicit tier). Any other set: GBM picks inside it (`with_modifiers2`); the result must be one plane, the only layout the handle carries.
fn alloc(
    dev: &Device<std::fs::File>,
    c: &Checked,
    counters: &Counters,
) -> Result<Dmabuf, BackendError> {
    let format = gbm_format(c.format.fourcc)?;
    // a BLOB of n bytes: R8 rows of BLOB_ROW_BYTES, ceil(n / row) of them; reported as one row of n bytes
    let blob = c.format.pixel_format == BLOB;
    let (width, height) = if blob {
        (BLOB_ROW_BYTES, c.width.div_ceil(BLOB_ROW_BYTES))
    } else {
        (c.width, c.height)
    };
    let linear = c.modifiers == [DRM_FORMAT_MOD_LINEAR];
    // the implicit tier (node::with_implicit): no modifier passed, the driver lays the buffer out its own way, as a client without modifier support allocates
    let implicit = c.modifiers == [DRM_FORMAT_MOD_INVALID];
    let flags = flags_for(c.usage, &c.modifiers);
    let bo = if linear || implicit {
        dev.create_buffer_object::<()>(width, height, format, flags)
    } else {
        dev.create_buffer_object_with_modifiers2::<()>(
            width,
            height,
            format,
            c.modifiers.iter().map(|&m| Modifier::from(m)),
            flags,
        )
    }
    .map_err(|e| BackendError::Alloc(format!("{e} (modifiers {:#x?})", c.modifiers)))?;
    if bo.plane_count() != 1 {
        return Err(BackendError::Alloc(format!(
            "modifier {:#x} has {} planes; the handle carries one",
            u64::from(bo.modifier()),
            bo.plane_count()
        )));
    }
    if blob && bo.stride() != BLOB_ROW_BYTES {
        return Err(BackendError::Alloc(format!(
            "BLOB backing pitch {} != {BLOB_ROW_BYTES}: rows not contiguous",
            bo.stride()
        )));
    }
    // not `bo.fd()`: that descriptor is read-only on some drivers (prime.rs)
    let fd = prime::export_dmabuf(dev.as_fd(), prime::gem_handle(&bo))
        .map_err(|e| BackendError::Alloc(format!("exporting the dma-buf: {e}")))?;
    let pitch = if blob { c.width } else { bo.stride() };
    // a dma-buf reports its size by seeking to its end
    let size = seek(&fd, SeekFrom::End(0))
        .map_err(|e| BackendError::Alloc(format!("sizing the dma-buf: {e}")))?;
    // implicit: INVALID whatever GBM reports -- the importers on this device import without a modifier (they listed none explicit, and EXT_image_dma_buf_import_modifiers rejects a modifier the device does not list)
    let mut modifier = if implicit {
        DRM_FORMAT_MOD_INVALID
    } else {
        u64::from(bo.modifier())
    };
    // vgem answers INVALID for the LINEAR buffer it was asked for; only then is INVALID read as LINEAR
    if modifier == DRM_FORMAT_MOD_INVALID && linear {
        counters
            .modifier_invalid_linear
            .fetch_add(1, Ordering::Relaxed);
        modifier = DRM_FORMAT_MOD_LINEAR;
    }
    if !c.modifiers.contains(&modifier) {
        return Err(BackendError::Alloc(format!(
            "GBM chose modifier {modifier:#x} outside the set {:#x?}",
            c.modifiers
        )));
    }
    let tier = if linear {
        &counters.alloc_linear
    } else if implicit {
        &counters.alloc_implicit
    } else {
        &counters.alloc_modifier
    };
    tier.fetch_add(1, Ordering::Relaxed);
    Ok(Dmabuf {
        fd,
        pitch,
        size,
        modifier,
        udmabuf: false,
    })
}

/// Opens `node` and proves it allocates.
fn open_node(node: &Path, counters: &Counters) -> Result<Device<std::fs::File>, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)
        .map_err(|e| format!("{}: open: {e}", node.display()))?;
    let dev = Device::new(file).map_err(|e| format!("{}: gbm device: {e}", node.display()))?;
    alloc(&dev, &probe_request(), counters).map_err(|e| format!("{}: {e}", node.display()))?;
    Ok(dev)
}

impl Backend {
    /// Starts the GBM thread on `node`, or on the first node of `dir` that allocates the probe request (a linear RGBA_8888 buffer); GBM tier.
    pub fn start(dir: &Path, node: Option<&Path>) -> Result<Self, BackendError> {
        Self::start_tier(dir, node, AllocatorTier::Gbm, Path::new(udmabuf::DEVICE))
    }

    /// [`Self::start`] asking for tier `want`. A udmabuf tier holds when `udmabuf_dev` allocates the probe request too, else every buffer comes from GBM ([`Self::tier`] says which and why); the DRM node is opened either way (the buffers' identity, and the fallback).
    pub fn start_tier(
        dir: &Path,
        node: Option<&Path>,
        want: AllocatorTier,
        udmabuf_dev: &Path,
    ) -> Result<Self, BackendError> {
        let udmabuf_dev = udmabuf_dev.to_path_buf();
        let nodes = match node {
            Some(n) => vec![n.to_path_buf()],
            None => candidates(dir, Path::new(atl_gralloc::node::SYS_DRM)),
        };
        let counters = Arc::new(Counters::default());
        let thread_counters = Arc::clone(&counters);
        let (tx, rx) = channel::<Request>();
        type Ready = (PathBuf, (AllocatorTier, String));
        let (ready_tx, ready_rx) = channel::<Result<Ready, BackendError>>();
        let thread = std::thread::Builder::new()
            .name("gbm".into())
            .spawn(move || {
                let mut tried = Vec::new();
                let mut found = None;
                for n in nodes {
                    match open_node(&n, &thread_counters) {
                        Ok(dev) => {
                            found = Some((n, dev));
                            break;
                        }
                        Err(e) => tried.push(e),
                    }
                }
                let Some((node, dev)) = found else {
                    let _ = ready_tx.send(Err(BackendError::NoNode(tried)));
                    return;
                };
                let (udmabuf, tier) = match open_udmabuf(want, &udmabuf_dev, &thread_counters) {
                    Ok(u) => (Some(u), (want, "requested".to_owned())),
                    Err(why) if want != AllocatorTier::Gbm => (
                        None,
                        (
                            AllocatorTier::Gbm,
                            format!("{} requested, unavailable: {why}", want.name()),
                        ),
                    ),
                    Err(_) => (None, (AllocatorTier::Gbm, "requested".to_owned())),
                };
                let _ = ready_tx.send(Ok((node, tier)));
                while let Ok(r) = rx.recv() {
                    let buf = match &udmabuf {
                        Some(u) if on_udmabuf(want, &r.checked) => {
                            alloc_udmabuf(u, &r.checked, &thread_counters).or_else(|e| {
                                // the whole-run tier has no GPU that imports GBM's buffers: nothing to fall back to
                                if want != AllocatorTier::CpuUdmabuf {
                                    return Err(e);
                                }
                                thread_counters
                                    .udmabuf_to_gbm
                                    .fetch_add(1, Ordering::Relaxed);
                                alloc(&dev, &r.checked, &thread_counters)
                            })
                        }
                        _ => alloc(&dev, &r.checked, &thread_counters),
                    };
                    let _ = r.reply.send(buf);
                }
            })
            .map_err(|e| BackendError::Alloc(format!("starting the GBM thread: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok((node, tier))) => {
                let device = atl_gralloc::node::device_number(&node)
                    .map_err(|e| BackendError::NoNode(vec![e.to_string()]))?;
                Ok(Self {
                    tx: Some(tx),
                    thread: Some(thread),
                    node,
                    device,
                    tier,
                    counters,
                })
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(BackendError::Gone),
        }
    }

    /// The node the backend allocates from.
    pub fn node(&self) -> &Path {
        &self.node
    }

    /// The node's device number (st_rdev), as every handle of this backend carries it.
    pub fn device(&self) -> DeviceNumber {
        self.device
    }

    /// The tier that allocates, and why.
    pub fn tier(&self) -> (AllocatorTier, &str) {
        (self.tier.0, &self.tier.1)
    }

    /// The backend's fallback counters.
    pub fn counters(&self) -> &Counters {
        &self.counters
    }

    /// One buffer for `checked`.
    pub fn allocate(&self, checked: &Checked) -> Result<Dmabuf, BackendError> {
        let (reply, answer) = channel();
        self.tx
            .as_ref()
            .ok_or(BackendError::Gone)?
            .send(Request {
                checked: checked.clone(),
                reply,
            })
            .map_err(|_| BackendError::Gone)?;
        answer.recv().map_err(|_| BackendError::Gone)?
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // closing the channel ends the thread's loop
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl From<BackendError> for io::Error {
    fn from(e: BackendError) -> Self {
        io::Error::other(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use atl_gralloc::format::FormatInfo;
    use rustix::fs::{OFlags, fcntl_getfl};

    use super::*;

    /// A fake /dev/dri + /sys/class/drm: `nodes` are (name, kernel driver); vgem and vkms are platform devices with no `driver` link, the rest PCI devices with one.
    fn fake_host(tag: &str, nodes: &[(&str, &str)]) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("atl-gralloc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (dev, sys) = (root.join("dev/dri"), root.join("sys/class/drm"));
        std::fs::create_dir_all(&dev).expect("dev");
        for (i, (name, driver)) in nodes.iter().enumerate() {
            std::fs::write(dev.join(name), b"").expect("node");
            let device = if matches!(*driver, "vgem" | "vkms") {
                root.join(format!("sys/devices/platform/{driver}"))
            } else {
                root.join(format!("sys/devices/pci0000:00/0000:0{i}:00.0"))
            };
            std::fs::create_dir_all(&device).expect("device");
            if !matches!(*driver, "vgem" | "vkms") {
                symlink(
                    format!("../../../bus/pci/drivers/{driver}"),
                    device.join("driver"),
                )
                .expect("driver link");
            }
            std::fs::create_dir_all(sys.join(name)).expect("class");
            symlink(&device, sys.join(name).join("device")).expect("device link");
        }
        for n in ["by-path", "controlD64"] {
            std::fs::write(dev.join(n), b"").expect("noise");
        }
        (root, dev, sys)
    }

    /// Real GPU nodes first (`renderD*` before `card*`, number order), virtual ones (vgem, vkms) last whatever their numbers; no `boot_vga` in the order.
    #[test]
    fn candidate_order() {
        let (root, dev, sys) = fake_host(
            "order",
            &[
                ("renderD128", "vgem"),
                ("card0", "vgem"),
                ("renderD130", "pvrsrvkm"),
                ("renderD129", "amdgpu"),
                ("card1", "amdgpu"),
                ("renderD131", "vkms"),
            ],
        );
        let names: Vec<String> = candidates(&dev, &sys)
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "renderD129",
                "renderD130",
                "card1",
                "renderD128",
                "renderD131",
                "card0"
            ]
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    /// No readable sysfs (a node the host does not describe) ranks as real: plain number order.
    #[test]
    fn candidate_order_without_sysfs() {
        let (root, dev, _) = fake_host(
            "nosys",
            &[("card1", "x"), ("renderD129", "x"), ("renderD128", "x")],
        );
        let names: Vec<String> = candidates(&dev, &root.join("no-sys"))
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["renderD128", "renderD129", "card1"]);
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn an_empty_or_missing_directory_explains_itself() {
        let e = Backend::start(Path::new("/nonexistent-dri"), None)
            .err()
            .expect("no node");
        assert!(e.to_string().contains("no DRM node under /dev/dri"), "{e}");
        assert!(e.to_string().contains("vgem"));
    }

    #[test]
    fn a_node_that_is_not_drm_is_reported_by_name() {
        let e = Backend::start(Path::new(DRM_DIR), Some(Path::new("/dev/null")))
            .err()
            .expect("not drm");
        assert!(e.to_string().contains("/dev/null"), "{e}");
    }

    /// `[LINEAR]` gets exactly GBM LINEAR whatever the usage (the pre-modifier flags); any other set gets RENDERING for GPU draw / sample usage and no LINEAR.
    #[test]
    fn flags_follow_the_modifier_set() {
        let gpu = usage::GPU_RENDER_TARGET | usage::GPU_TEXTURE;
        assert_eq!(
            flags_for(usage::CPU_MASK | gpu, &[DRM_FORMAT_MOD_LINEAR]),
            BufferObjectFlags::LINEAR
        );
        assert_eq!(
            flags_for(gpu, &[DRM_FORMAT_MOD_LINEAR, 1]),
            BufferObjectFlags::RENDERING
        );
        assert_eq!(
            flags_for(usage::COMPOSER_OVERLAY, &[1]),
            BufferObjectFlags::empty()
        );
        // the implicit tier's window buffer: RENDERING, never LINEAR (the driver's own layout)
        assert_eq!(
            flags_for(gpu | usage::COMPOSER_OVERLAY, &[DRM_FORMAT_MOD_INVALID]),
            BufferObjectFlags::RENDERING
        );
    }

    /// A udmabuf request on a host whose device does not open falls back to GBM and names the device and the error.
    #[test]
    fn udmabuf_request_without_the_device_falls_back_to_gbm_with_the_reason() {
        let Ok(b) = Backend::start_tier(
            Path::new(DRM_DIR),
            None,
            AllocatorTier::Udmabuf,
            Path::new("/nonexistent-udmabuf"),
        ) else {
            return; // no DRM node here: nothing to fall back to
        };
        let (tier, why) = b.tier();
        assert_eq!(tier, AllocatorTier::Gbm);
        assert!(why.contains("unavailable: /nonexistent-udmabuf: "), "{why}");
        assert_eq!(b.counters().alloc_udmabuf.load(Ordering::Relaxed), 0);
    }

    /// Where udmabuf opens: the tier allocates, the buffer reports LINEAR and udmabuf.rs's pitch rule, and bytes written through one mapping are read through another (one shared memory, cached).
    #[test]
    fn udmabuf_tier_allocates_shared_linear_memory() {
        let Ok(b) = Backend::start_tier(
            Path::new(DRM_DIR),
            None,
            AllocatorTier::Udmabuf,
            Path::new(udmabuf::DEVICE),
        ) else {
            return;
        };
        if b.tier().0 != AllocatorTier::Udmabuf {
            return; // host lacks udmabuf: the fallback test covers it
        }
        let mut c = probe_request();
        c.width = 100;
        c.height = 3;
        let d = b.allocate(&c).expect("allocate");
        // 100 px x 4 B = 400 -> next multiple of 256 = 512; 512 x 3 = 1536 -> one 4096-byte page
        assert_eq!(
            (d.pitch, d.size, d.modifier),
            (512, 4096, DRM_FORMAT_MOD_LINEAR)
        );
        let len = usize::try_from(d.size).expect("len");
        atl_gralloc_dmabuf::Mapping::new(d.fd.as_fd(), len)
            .expect("map rw")
            .write(600, &[0x5a]);
        let bytes = atl_gralloc_dmabuf::Mapping::read_only(d.fd.as_fd(), len)
            .expect("map ro")
            .read();
        assert_eq!(bytes[600], 0x5a);
        // the start probe and this buffer
        assert_eq!(b.counters().alloc_udmabuf.load(Ordering::Relaxed), 2);
        assert_eq!(
            b.counters().alloc_linear.load(Ordering::Relaxed),
            1,
            "the node's probe only"
        );
    }

    /// cpu-udmabuf takes CPU reads of LINEAR only; written-only and GPU-only buffers stay on GBM.
    #[test]
    fn cpu_udmabuf_takes_the_cpu_read_buffers() {
        let with = |usage, modifiers: &[u64]| {
            let mut c = probe_request();
            c.usage = usage;
            c.modifiers = modifiers.to_vec();
            on_udmabuf(AllocatorTier::CpuUdmabuf, &c)
        };
        let lin = [DRM_FORMAT_MOD_LINEAR];
        // BufferUsage.aidl: CPU_READ_RARELY 2, _OFTEN 3, CPU_WRITE_OFTEN 0x30, GPU_TEXTURE 0x100
        assert!(with(0x933, &lin) && with(2, &lin) && with(3, &lin));
        assert!(!with(0x30, &lin) && !with(0x300, &lin) && !with(3, &[1]));
        assert!(!on_udmabuf(AllocatorTier::Gbm, &probe_request()));
        assert!(on_udmabuf(AllocatorTier::Udmabuf, &probe_request()));
    }

    /// Where udmabuf opens: per buffer the backing follows the usage, and a buffer past udmabuf's size limit still allocates (GBM, counted).
    #[test]
    fn cpu_udmabuf_backs_per_buffer_and_falls_back_past_the_size_limit() {
        let Ok(b) = Backend::start_tier(
            Path::new(DRM_DIR),
            None,
            AllocatorTier::CpuUdmabuf,
            Path::new(udmabuf::DEVICE),
        ) else {
            return;
        };
        if b.tier().0 != AllocatorTier::CpuUdmabuf {
            return; // host lacks udmabuf
        }
        let mut c = probe_request();
        assert!(b.allocate(&c).expect("cpu read").udmabuf);
        c.usage = usage::CPU_WRITE_MASK & 0x30;
        assert!(!b.allocate(&c).expect("cpu write only").udmabuf);
        // 4096 x 4352 x 4 B = 68 MiB, past the default 64 (udmabuf.c `size_limit_mb`)
        let limit = std::fs::read_to_string("/sys/module/udmabuf/parameters/size_limit_mb");
        if limit.is_ok_and(|l| l.trim() != "64") {
            return;
        }
        (c.usage, c.width, c.height) = (3, 4096, 4352);
        assert!(!b.allocate(&c).expect("over the limit").udmabuf);
        assert_eq!(b.counters().udmabuf_to_gbm.load(Ordering::Relaxed), 1);
    }

    /// Allocates when the host has a DRM node that does (this machine: vgem); without one the failure must say how to get one.
    #[test]
    fn allocates_or_explains() {
        match Backend::start(Path::new(DRM_DIR), None) {
            Ok(b) => {
                let mut c = probe_request();
                c.height = 48;
                let d = b.allocate(&c).expect("allocate");
                // a 64-pixel ABGR8888 row is 256 bytes; drivers may pad the pitch, never shrink it
                assert!(d.pitch >= 256, "pitch {}", d.pitch);
                assert!(d.size >= u64::from(d.pitch) * 48, "size {}", d.size);
                assert_eq!(d.modifier, DRM_FORMAT_MOD_LINEAR);
                // writable, whatever the driver exported (`read_write`)
                let mode = fcntl_getfl(&d.fd).expect("flags") & OFlags::ACCMODE;
                assert_ne!(mode, OFlags::RDONLY);
                let no_format: &'static FormatInfo = Box::leak(Box::new(FormatInfo {
                    fourcc: 0,
                    ..*c.format
                }));
                c.format = no_format;
                assert!(b.allocate(&c).is_err(), "fourcc 0 is no format");
            }
            Err(e) => assert!(e.to_string().contains("DRM"), "{e}"),
        }
    }
}
