// SPDX-License-Identifier: AGPL-3.0-or-later
//! A Scene buffer as a GSK texture: the first tier that takes its (fourcc, modifier) pair, found by trying, never read off a list or the environment.
//! 1. `GdkDmabufTexture`: GSK imports the dma-buf itself (GL an EGLImage, Vulkan an imported memory, nothing copied). GDK refuses it (`UnsupportedFormat`) for a fourcc it has no memory format for (RG16) and for a pair it cannot import.
//! 2. GL import (`gl_import`): the host's GL draws the dma-buf into an RGBA8 texture, a `GdkGLTexture`; one GPU draw per new frame.
//! 3. Memory: `atl_scene_buffer::read_pixels` (LINEAR RGBA_8888 / RGBX_8888 / RGB_565 only; another format or a tiled modifier is refused) into a `gdk::MemoryTexture`, unpacked on the CPU; each use is counted and logged.
//!
//! A tier that refused a pair is not tried again for it (maintainer decision O3, relaxed 2026-12-15: the GPU wherever the host can, else a CPU unpack).
//! The layout (fourcc, modifier, plane offsets and strides) is the one gralloc's handle states (`atl_scene_buffer::DmabufView`).
//! Fd lifetime (dmabuf tier): GDK borrows the plane fds until the texture's release func runs. The texture owns dups of them (closed in that func), so a Scene fd the composer closes after release cannot pull the memory away under a texture GSK still holds.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use atl_compositor::scene::SceneBuffer;
use atl_gralloc::format::{DRM_FORMAT_ABGR8888, DRM_FORMAT_XBGR8888};
use atl_platform_ui_api::ImportTier as Tier;
use atl_scene_buffer::{DmabufView, read_pixels};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;

use crate::gl_import;

/// Every tier, the one tried first first.
const TIERS: [Tier; 3] = [Tier::Dmabuf, Tier::Gl, Tier::Memory];

/// Why a tier gave no texture.
#[derive(Debug)]
enum Refusal {
    /// The tier cannot take the buffer's (fourcc, modifier) pair on this host: the pair takes the next tier from now on.
    Pair(String),
    /// This buffer failed: nothing is remembered.
    Buffer(String),
}

/// The tiers that refused a (fourcc, modifier) pair, with why.
#[derive(Debug, Default)]
struct Refused(HashMap<(Tier, u32, u64), String>);

impl Refused {
    /// `attempt`'s texture from the first tier that takes the pair, with that tier; else what each tier said.
    fn first<T>(
        &mut self,
        fourcc: u32,
        modifier: u64,
        mut attempt: impl FnMut(Tier) -> Result<T, Refusal>,
    ) -> Result<(T, Tier), String> {
        let mut why = Vec::new();
        for tier in TIERS {
            if let Some(said) = self.0.get(&(tier, fourcc, modifier)) {
                why.push(format!("{tier:?}: {said}"));
                continue;
            }
            match attempt(tier) {
                Ok(texture) => return Ok((texture, tier)),
                Err(Refusal::Pair(said)) => {
                    tracing::info!(
                        "atl-platform-ui: {tier:?} tier refuses fourcc {} modifier {modifier:#x}: {said}",
                        fourcc_name(fourcc)
                    );
                    why.push(format!("{tier:?}: {said}"));
                    self.0.insert((tier, fourcc, modifier), said);
                }
                Err(Refusal::Buffer(said)) => {
                    why.push(format!("{tier:?}: {said}"));
                    break;
                }
            }
        }
        Err(format!(
            "no tier takes fourcc {} modifier {modifier:#x}: {}",
            fourcc_name(fourcc),
            why.join("; ")
        ))
    }
}

thread_local! {
    /// The display thread's: what a tier can take is the process's one display's.
    static REFUSED: RefCell<Refused> = RefCell::default();
}

/// Textures built by the GL import tier and by the memory tier in this process.
static GL_TIER: AtomicU64 = AtomicU64::new(0);
static MEMORY_TIER: AtomicU64 = AtomicU64::new(0);

/// Counts a use of the tier `name`: the first 16 are logged, then each power of two (a per-frame line would flood the log).
fn count_use(uses: &AtomicU64, name: &str, fourcc: u32, modifier: u64) {
    let n = uses.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 16 || n.is_power_of_two() {
        tracing::info!(
            "atl-platform-ui: {name} tier: fourcc {} modifier {modifier:#x} (use {n})",
            fourcc_name(fourcc)
        );
    }
}

/// Forces the alpha byte (byte 3 of each RGBA pixel) to 255: a layer flagged opaque is shown without alpha.
fn force_opaque(rgba: &mut [u8]) {
    rgba.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
}

/// `buffer`'s pixels as a premultiplied RGBA8 memory texture.
fn memory_texture(buffer: &SceneBuffer, opaque: bool) -> Result<gdk::Texture, String> {
    let mut pixels = read_pixels(buffer)?;
    if opaque {
        force_opaque(&mut pixels.bytes);
    }
    let width = i32::try_from(pixels.width).map_err(|e| e.to_string())?;
    let height = i32::try_from(pixels.height).map_err(|e| e.to_string())?;
    Ok(gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::R8g8b8a8Premultiplied,
        &glib::Bytes::from_owned(pixels.bytes),
        pixels.stride_bytes,
    )
    .upcast())
}

/// The fourcc a layer flagged opaque is shown with: the same memory read without alpha (byte 3 undefined), as the opaque memory-format path did.
fn shown_fourcc(fourcc: u32, opaque: bool) -> u32 {
    match fourcc {
        DRM_FORMAT_ABGR8888 if opaque => DRM_FORMAT_XBGR8888,
        other => other,
    }
}

fn fourcc_name(fourcc: u32) -> String {
    String::from_utf8_lossy(&fourcc.to_le_bytes()).into_owned()
}

/// `view`'s dma-buf as a `GdkDmabufTexture` of `display`.
fn dmabuf_texture(
    display: &gdk::Display,
    view: &DmabufView<'_>,
    fourcc: u32,
) -> Result<gdk::Texture, Refusal> {
    let layout = &view.layout;
    let fail = Refusal::Buffer;
    let owned = view
        .fds
        .iter()
        .map(|fd| fd.try_clone_to_owned())
        .collect::<Result<Vec<OwnedFd>, _>>()
        .map_err(|e| fail(format!("dup plane fd: {e}")))?;
    let n_planes = u32::try_from(layout.planes.len()).map_err(|e| fail(e.to_string()))?;
    let mut builder = gdk::DmabufTextureBuilder::new()
        .set_display(display)
        .set_width(layout.width)
        .set_height(layout.height)
        .set_fourcc(fourcc)
        .set_modifier(layout.modifier)
        .set_premultiplied(true)
        .set_n_planes(n_planes);
    for (i, (plane, fd)) in layout.planes.iter().zip(&owned).enumerate() {
        let i = i as u32;
        let offset =
            u32::try_from(plane.offset).map_err(|e| fail(format!("plane {i} offset: {e}")))?;
        // SAFETY: `fd` is one of `owned`, which the release func below takes and drops only when GDK calls it, i.e. once the texture no longer uses the fds (gdk_dmabuf_texture_builder_build_with_release_func contract), so every fd stays open while GDK may read it.
        builder = unsafe { builder.set_fd(i, fd.as_raw_fd()) }
            .set_offset(i, offset)
            .set_stride(i, plane.stride_bytes);
    }
    // shared: GDK neither calls nor frees the release func of a failed build, so the fds are taken back below
    let owned = Arc::new(Mutex::new(owned));
    let held = owned.clone();
    let take = |fds: &Mutex<Vec<OwnedFd>>| {
        std::mem::take(&mut *fds.lock().unwrap_or_else(PoisonError::into_inner))
    };
    // SAFETY: the fds set above stay open until the release func runs (it owns them); the plane geometry is gralloc's validated handle layout (`DmabufView::of`).
    unsafe { builder.build_with_release_func(move || drop(take(&held))) }.map_err(|e| {
        drop(take(&owned));
        let said = e.to_string();
        if e.matches(gdk::DmabufError::UnsupportedFormat) {
            Refusal::Pair(said)
        } else {
            fail(said)
        }
    })
}

/// `buffer` (whose dma-buf `view` describes) as a texture of `display`, with the tier that built it. Android buffers hold premultiplied colour.
pub fn texture(
    display: &gdk::Display,
    buffer: &SceneBuffer,
    view: &DmabufView<'_>,
    opaque: bool,
) -> Result<(gdk::Texture, Tier), String> {
    let fourcc = shown_fourcc(view.layout.fourcc, opaque);
    let modifier = view.layout.modifier;
    REFUSED.with_borrow_mut(|refused| {
        refused.first(fourcc, modifier, |tier| match tier {
            Tier::Dmabuf => dmabuf_texture(display, view, fourcc),
            Tier::Gl => {
                let texture =
                    gl_import::texture(display, view, fourcc, opaque).map_err(Refusal::Pair)?;
                count_use(&GL_TIER, "gl import", fourcc, modifier);
                Ok(texture)
            }
            Tier::Memory => {
                let texture = memory_texture(buffer, opaque).map_err(Refusal::Buffer)?;
                count_use(&MEMORY_TIER, "memory", fourcc, modifier);
                Ok(texture)
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_reads_rgba_as_rgbx() {
        assert_eq!(shown_fourcc(DRM_FORMAT_ABGR8888, true), DRM_FORMAT_XBGR8888);
        assert_eq!(
            shown_fourcc(DRM_FORMAT_ABGR8888, false),
            DRM_FORMAT_ABGR8888
        );
        assert_eq!(
            shown_fourcc(DRM_FORMAT_XBGR8888, false),
            DRM_FORMAT_XBGR8888
        );
        assert_eq!(fourcc_name(DRM_FORMAT_XBGR8888), "XB24");
    }

    /// A fourcc GDK refuses goes to the GL import, and the refused builder is not tried for that pair again; other pairs still start at the dmabuf tier.
    #[test]
    fn a_refused_fourcc_takes_the_gl_tier() {
        use atl_gralloc::format::{DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_RGB565};
        let mut refused = Refused::default();
        let mut tried = Vec::new();
        let gdk_lacks_565 = |fourcc: u32, tried: &mut Vec<Tier>, tier| {
            tried.push(tier);
            match tier {
                Tier::Dmabuf if fourcc == DRM_FORMAT_RGB565 => {
                    Err(Refusal::Pair("Unsupported dmabuf format RG16".to_owned()))
                }
                tier => Ok(tier),
            }
        };
        for (fourcc, expected) in [
            (DRM_FORMAT_RGB565, Tier::Gl),
            (DRM_FORMAT_RGB565, Tier::Gl),
            (DRM_FORMAT_XBGR8888, Tier::Dmabuf),
        ] {
            let got = refused.first(fourcc, DRM_FORMAT_MOD_LINEAR, |t| {
                gdk_lacks_565(fourcc, &mut tried, t)
            });
            assert_eq!(got.map(|(_, tier)| tier), Ok(expected));
        }
        assert_eq!(tried, [Tier::Dmabuf, Tier::Gl, Tier::Gl, Tier::Dmabuf]);
    }

    /// Where the GL import is refused too the pair takes the memory tier; a buffer's own failure ends the walk and is not remembered.
    #[test]
    fn refusals_end_at_the_memory_tier_and_buffer_failures_are_not_kept() {
        let mut refused = Refused::default();
        let mut tried = Vec::new();
        let got: Result<((), Tier), String> = refused.first(1, 0, |tier| {
            tried.push(tier);
            match tier {
                Tier::Memory => Err(Refusal::Buffer("tiled".to_owned())),
                _ => Err(Refusal::Pair("no".to_owned())),
            }
        });
        let said = got.expect_err("no tier took it");
        assert!(
            said.contains("Gl: no") && said.contains("Memory: tiled"),
            "{said}"
        );
        assert_eq!(refused.first(1, 0, Ok), Ok((Tier::Memory, Tier::Memory)));
        assert_eq!(tried, [Tier::Dmabuf, Tier::Gl, Tier::Memory]);
    }

    #[test]
    fn opaque_forces_alpha_only() {
        let mut px = [1, 2, 3, 0, 4, 5, 6, 77];
        force_opaque(&mut px);
        assert_eq!(px, [1, 2, 3, 255, 4, 5, 6, 255]);
    }
}
