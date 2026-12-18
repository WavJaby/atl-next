// SPDX-License-Identifier: AGPL-3.0-or-later
//! The GL import tier: a dma-buf GTK's `GdkDmabufTexture` refuses (RG16: GDK has no RGB565 memory format) is drawn by the host's GL into an RGBA8 texture of GDK's share group, and that `GdkGLTexture` is what GSK samples.
//! One GPU draw per new frame, no CPU copy. The import is one EGLImage (no modifier attribute for the implicit modifier) sampled as an external image (`atl_egl_host::ExternalSampler`), so external-only layouts work.
//! Runs on the display thread in its own `GdkGLContext`; whatever context was current is current again afterwards.

use std::cell::OnceCell;
use std::sync::{Arc, Mutex, PoisonError};

use atl_egl_host::{Display, DmabufPlane, ExternalSampler, Host, Sampled};
use atl_scene_buffer::DmabufView;
use gtk4::gdk;
use gtk4::prelude::*;

struct Importer {
    context: gdk::GLContext,
    egl: Display,
    sampler: ExternalSampler,
    /// Textures GDK has dropped, freed at the next draw: the release func may run while another context is current.
    released: Arc<Mutex<Vec<Sampled>>>,
}

thread_local! {
    /// The display thread's importer, made at the first refused buffer; why there is none, when it could not be made.
    static IMPORTER: OnceCell<Result<Importer, String>> = const { OnceCell::new() };
}

/// Runs `f` with `context` current, then puts back what was (GSK's next frame expects its own).
fn with_context<T>(context: &gdk::GLContext, f: impl FnOnce() -> T) -> T {
    let previous = gdk::GLContext::current();
    context.make_current();
    let out = f();
    match previous {
        Some(c) => c.make_current(),
        None => gdk::GLContext::clear_current(),
    }
    out
}

impl Importer {
    fn new(display: &gdk::Display) -> Result<Self, String> {
        let context = display
            .create_gl_context()
            .map_err(|e| format!("GL context: {e}"))?;
        // external images are GLES's
        context.set_allowed_apis(gdk::GLAPI::GLES);
        context
            .realize()
            .map_err(|e| format!("GLES context: {e}"))?;
        let (egl, sampler) = with_context(&context, || {
            Host::load()
                .and_then(|host| host.current_display())
                .and_then(|egl| {
                    let sampler = egl.current_gl().and_then(|gl| gl.external_sampler());
                    sampler.map(|s| (egl, s))
                })
        })
        .map_err(|e| format!("{e:#}"))?;
        Ok(Self {
            context,
            egl,
            sampler,
            released: Arc::default(),
        })
    }

    /// `view` drawn into a new texture; `fourcc` is what its memory is read as, alpha forced to 1 when `opaque`.
    fn texture(
        &self,
        view: &DmabufView<'_>,
        fourcc: u32,
        opaque: bool,
    ) -> Result<gdk::Texture, String> {
        let layout = &view.layout;
        let ([fd], [plane]) = (view.fds.as_slice(), layout.planes.as_slice()) else {
            return Err(format!(
                "{} planes: only one-plane images are imported",
                layout.planes.len()
            ));
        };
        let image_plane = DmabufPlane {
            fd: *fd,
            fourcc,
            width: layout.width,
            height: layout.height,
            offset: u32::try_from(plane.offset).map_err(|e| format!("plane offset: {e}"))?,
            pitch: plane.stride_bytes,
            modifier: layout.modifier,
        };
        let width = i32::try_from(layout.width).map_err(|e| e.to_string())?;
        let height = i32::try_from(layout.height).map_err(|e| e.to_string())?;
        let sampled = with_context(&self.context, || {
            self.egl.current_gl().and_then(|gl| {
                let dropped = std::mem::take(
                    &mut *self.released.lock().unwrap_or_else(PoisonError::into_inner),
                );
                for s in dropped {
                    gl.delete_sampled(s);
                }
                let image = self.egl.import_dmabuf(&image_plane)?;
                gl.sample_external(&self.sampler, &image, width, height, opaque)
            })
        })
        .map_err(|e| format!("{e:#}"))?;
        let builder = gdk::GLTextureBuilder::new()
            .set_context(Some(&self.context))
            .set_id(sampled.texture)
            .set_width(width)
            .set_height(height)
            .set_format(gdk::MemoryFormat::R8g8b8a8Premultiplied)
            .set_sync(Some(sampled.fence().cast()));
        let released = self.released.clone();
        // SAFETY: `sampled` is a texture and fence of `context`'s share group that stay alive until the release func runs: only `released` leads to their deletion, and only it pushes them there.
        Ok(unsafe {
            builder.build_with_release_func(move || {
                released
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(sampled);
            })
        })
    }
}

/// `view`'s buffer as a `GdkGLTexture` of `display` (the one display of the process).
pub fn texture(
    display: &gdk::Display,
    view: &DmabufView<'_>,
    fourcc: u32,
    opaque: bool,
) -> Result<gdk::Texture, String> {
    IMPORTER.with(|importer| {
        importer
            .get_or_init(|| Importer::new(display))
            .as_ref()
            .map_err(Clone::clone)?
            .texture(view, fourcc, opaque)
    })
}
