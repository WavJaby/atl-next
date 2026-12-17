// SPDX-License-Identifier: AGPL-3.0-or-later
//! A Scene buffer as a GSK texture, by tier chosen from what the display lists (`gdk::Display::dmabuf_formats`): a (fourcc, modifier) pair it lists is a `GdkDmabufTexture` (GSK imports the dma-buf itself: GL an EGLImage, Vulkan an imported memory, nothing copied on the CPU); a pair it does not list takes the memory tier (maintainer decision O3, relaxed 2026-12-15: dmabuf wherever the display can import it, else a CPU unpack).
//! The layout (fourcc, modifier, plane offsets and strides) is the one gralloc's handle states (`atl_scene_buffer::DmabufView`). The probe is the display's own list, never the environment; GDK's mmap download of a listed format stays GDK's.
//! Memory tier: `atl_scene_buffer::read_pixels` (LINEAR RGBA_8888 / RGBX_8888 / RGB_565 only; another format or a tiled modifier is refused) into a `gdk::MemoryTexture`; each use is counted (`MEMORY_TIER`) and logged.
//! Fd lifetime (dmabuf tier): GDK borrows the plane fds until the texture's release func runs. The texture owns dups of them (closed in that func), so a Scene fd the composer closes after release cannot pull the memory away under a texture GSK still holds.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

use atl_compositor::scene::SceneBuffer;
use atl_gralloc::format::{DRM_FORMAT_ABGR8888, DRM_FORMAT_XBGR8888};
use atl_scene_buffer::{DmabufView, read_pixels};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;

/// How a buffer reaches GSK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Dmabuf,
    Memory,
}

/// Textures built by the memory tier in this process.
static MEMORY_TIER: AtomicU64 = AtomicU64::new(0);

/// The tier for a (fourcc, modifier) pair: dmabuf iff the display lists it.
fn tier(listed: impl Fn(u32, u64) -> bool, fourcc: u32, modifier: u64) -> Tier {
    if listed(fourcc, modifier) {
        Tier::Dmabuf
    } else {
        Tier::Memory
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

/// `buffer` (whose dma-buf `view` describes) as a texture of `display`, by `tier`. Android buffers hold premultiplied colour.
pub fn texture(
    display: &gdk::Display,
    buffer: &SceneBuffer,
    view: &DmabufView<'_>,
    opaque: bool,
) -> Result<gdk::Texture, String> {
    let layout = &view.layout;
    let fourcc = shown_fourcc(layout.fourcc, opaque);
    let formats = display.dmabuf_formats();
    if tier(|f, m| formats.contains(f, m), fourcc, layout.modifier) == Tier::Memory {
        let n = MEMORY_TIER.fetch_add(1, Ordering::Relaxed) + 1;
        // the first 16 uses, then each power of two: a per-frame line would flood the log
        if n <= 16 || n.is_power_of_two() {
            tracing::info!(
                "atl-platform-ui: memory tier: fourcc {} modifier {:#x} not listed by the display (use {n})",
                fourcc_name(fourcc),
                layout.modifier
            );
        }
        return memory_texture(buffer, opaque).map_err(|e| {
            format!(
                "the display cannot import fourcc {} modifier {:#x} as a dmabuf and the CPU reader refuses it: {e}",
                fourcc_name(fourcc),
                layout.modifier
            )
        });
    }
    let owned = view
        .fds
        .iter()
        .map(|fd| fd.try_clone_to_owned())
        .collect::<Result<Vec<OwnedFd>, _>>()
        .map_err(|e| format!("dup plane fd: {e}"))?;
    let n_planes = u32::try_from(layout.planes.len()).map_err(|e| e.to_string())?;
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
        let offset = u32::try_from(plane.offset).map_err(|e| format!("plane {i} offset: {e}"))?;
        // SAFETY: `fd` is one of `owned`, which the release func below takes and drops only when GDK calls it, i.e. once the texture no longer uses the fds (gdk_dmabuf_texture_builder_build_with_release_func contract), so every fd stays open while GDK may read it.
        builder = unsafe { builder.set_fd(i, fd.as_raw_fd()) }
            .set_offset(i, offset)
            .set_stride(i, plane.stride_bytes);
    }
    // SAFETY: the fds set above stay open until the release func runs (it owns them); the plane geometry is gralloc's validated handle layout (`DmabufView::of`).
    unsafe { builder.build_with_release_func(move || drop(owned)) }
        .map_err(|e| format!("dmabuf texture: {e}"))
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

    /// A pair the display lists takes the dmabuf tier whatever else it lists; an unlisted fourcc or an unlisted modifier of a listed fourcc takes the memory tier (a display that lacks RG16 is the WSL case).
    #[test]
    fn tier_follows_the_display_list() {
        use atl_gralloc::format::{DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_RGB565};
        let xbgr_only = |f, m| (f, m) == (DRM_FORMAT_XBGR8888, DRM_FORMAT_MOD_LINEAR);
        let with_565 =
            |f, m| (f, m) == (DRM_FORMAT_RGB565, DRM_FORMAT_MOD_LINEAR) || xbgr_only(f, m);
        assert_eq!(
            tier(xbgr_only, DRM_FORMAT_XBGR8888, DRM_FORMAT_MOD_LINEAR),
            Tier::Dmabuf
        );
        assert_eq!(
            tier(xbgr_only, DRM_FORMAT_RGB565, DRM_FORMAT_MOD_LINEAR),
            Tier::Memory
        );
        assert_eq!(tier(xbgr_only, DRM_FORMAT_XBGR8888, 1), Tier::Memory);
        assert_eq!(
            tier(with_565, DRM_FORMAT_RGB565, DRM_FORMAT_MOD_LINEAR),
            Tier::Dmabuf
        );
    }

    #[test]
    fn opaque_forces_alpha_only() {
        let mut px = [1, 2, 3, 0, 4, 5, 6, 77];
        force_opaque(&mut px);
        assert_eq!(px, [1, 2, 3, 255, 4, 5, 6, 255]);
    }
}
