// SPDX-License-Identifier: AGPL-3.0-or-later
//! An EGLImage drawn into a new RGBA8 texture through `GL_TEXTURE_EXTERNAL_OES` (`GL_OES_EGL_image_external_essl3`): the one way GL reads any importable dma-buf, external-only and implicit-modifier layouts included.
//! Row 0 of the result is row 0 of the image (both top row first).

use std::ffi::c_void;

use anyhow::{Result, bail};

use crate::ffi::*;
use crate::{Gl, Image};

/// One triangle that covers the viewport; `uv` is 0..1 over it, row 0 of the target sampling row 0 of the source.
const VERTEX: &str = "#version 300 es
out vec2 uv;
void main() {
    uv = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0);
}
";

/// highp: mediump `uv` cannot address single texels of a wide image.
const FRAGMENT: &str = "#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
uniform samplerExternalOES source;
uniform bool opaque;
in vec2 uv;
out vec4 colour;
void main() {
    vec4 texel = texture(source, uv);
    colour = vec4(texel.rgb, opaque ? 1.0 : texel.a);
}
";

/// The program and framebuffer of one context; they live as long as it does.
pub struct ExternalSampler {
    program: GLuint,
    opaque: GLint,
    framebuffer: GLuint,
}

/// A drawn texture and the fence that signals when the draw is done, both names of the context's share group. Plain numbers, so whoever drops the texture can hand them back to the context's thread.
#[derive(Debug, Clone, Copy)]
pub struct Sampled {
    pub texture: GLuint,
    fence: usize,
}

impl Sampled {
    /// The `GLsync` of the draw.
    pub fn fence(&self) -> *const c_void {
        self.fence as *const c_void
    }
}

impl Gl<'_> {
    fn shader(&self, kind: GLenum, source: &str) -> Result<GLuint> {
        let f = self.fns;
        let text = source.as_ptr().cast();
        let length = GLint::try_from(source.len())?;
        // SAFETY: one source string with its length, read during the call.
        let shader = unsafe {
            let shader = (f.glCreateShader)(kind);
            (f.glShaderSource)(shader, 1, &text, &length);
            (f.glCompileShader)(shader);
            shader
        };
        let mut ok = 0;
        // SAFETY: one out value.
        unsafe { (f.glGetShaderiv)(shader, GL_COMPILE_STATUS, &mut ok) };
        if ok == 0 {
            let mut log = [0u8; 1024];
            let mut n = 0;
            // SAFETY: at most `log.len()` bytes written, the count to `n`.
            unsafe {
                (f.glGetShaderInfoLog)(
                    shader,
                    log.len() as GLsizei,
                    &mut n,
                    log.as_mut_ptr().cast(),
                );
                (f.glDeleteShader)(shader);
            }
            bail!(
                "shader does not compile: {}",
                String::from_utf8_lossy(&log[..usize::try_from(n)?])
            );
        }
        Ok(shader)
    }

    /// The sampling program of the current context; fails where the context cannot sample external images from ESSL 3.
    pub fn external_sampler(&self) -> Result<ExternalSampler> {
        let f = self.fns;
        let vertex = self.shader(GL_VERTEX_SHADER, VERTEX)?;
        let fragment = self.shader(GL_FRAGMENT_SHADER, FRAGMENT)?;
        // SAFETY: two compiled shaders into one new program; flagged for deletion with it.
        let program = unsafe {
            let program = (f.glCreateProgram)();
            (f.glAttachShader)(program, vertex);
            (f.glAttachShader)(program, fragment);
            (f.glLinkProgram)(program);
            (f.glDeleteShader)(vertex);
            (f.glDeleteShader)(fragment);
            program
        };
        let mut ok = 0;
        // SAFETY: one out value.
        unsafe { (f.glGetProgramiv)(program, GL_LINK_STATUS, &mut ok) };
        if ok == 0 {
            let mut log = [0u8; 1024];
            let mut n = 0;
            // SAFETY: at most `log.len()` bytes written, the count to `n`.
            unsafe {
                (f.glGetProgramInfoLog)(
                    program,
                    log.len() as GLsizei,
                    &mut n,
                    log.as_mut_ptr().cast(),
                );
                (f.glDeleteProgram)(program);
            }
            bail!(
                "program does not link: {}",
                String::from_utf8_lossy(&log[..usize::try_from(n)?])
            );
        }
        let mut framebuffer = 0;
        // SAFETY: a linked program and NUL-terminated uniform names; the sampler `source` keeps its default unit 0.
        let opaque = unsafe {
            (f.glGenFramebuffers)(1, &mut framebuffer);
            (f.glGetUniformLocation)(program, c"opaque".as_ptr().cast())
        };
        Ok(ExternalSampler {
            program,
            opaque,
            framebuffer,
        })
    }

    /// `image` as a new `width` x `height` RGBA8 texture, alpha forced to 1 when `opaque`. The draw is flushed; the context's framebuffer 0, texture unit 0 bindings and program are left unbound.
    pub fn sample_external(
        &self,
        sampler: &ExternalSampler,
        image: &Image<'_>,
        width: i32,
        height: i32,
        opaque: bool,
    ) -> Result<Sampled> {
        let f = self.fns;
        // an error an earlier user of the context left behind is not this draw's
        while self.check("").is_err() {}
        let (mut source, mut target) = (0, 0);
        // SAFETY: new names, bound and given storage (`image` is live; the target needs no pixel data), then one draw of 3 vertices from no attributes into the framebuffer the target is attached to.
        unsafe {
            (f.glGenTextures)(1, &mut source);
            (f.glBindTexture)(GL_TEXTURE_EXTERNAL_OES, source);
            for (name, value) in [
                (GL_TEXTURE_MIN_FILTER, GL_NEAREST),
                (GL_TEXTURE_MAG_FILTER, GL_NEAREST),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                (f.glTexParameteri)(GL_TEXTURE_EXTERNAL_OES, name, value);
            }
            (f.glEGLImageTargetTexture2DOES)(GL_TEXTURE_EXTERNAL_OES, image.raw);
            (f.glGenTextures)(1, &mut target);
            (f.glBindTexture)(GL_TEXTURE_2D, target);
            (f.glTexImage2D)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8,
                width,
                height,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            (f.glBindTexture)(GL_TEXTURE_2D, 0);
            (f.glBindFramebuffer)(GL_FRAMEBUFFER, sampler.framebuffer);
            (f.glFramebufferTexture2D)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                target,
                0,
            );
            (f.glViewport)(0, 0, width, height);
            (f.glUseProgram)(sampler.program);
            (f.glUniform1i)(sampler.opaque, GLint::from(opaque));
            (f.glDrawArrays)(GL_TRIANGLES, 0, 3);
        }
        let drawn = self.check("external image draw");
        // SAFETY: unbinding, then deleting the source name (GL keeps it until the draw is done); the fence covers the commands above and the flush makes it reach other contexts.
        let fence = unsafe {
            (f.glUseProgram)(0);
            (f.glFramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, 0, 0);
            (f.glBindFramebuffer)(GL_FRAMEBUFFER, 0);
            (f.glBindTexture)(GL_TEXTURE_EXTERNAL_OES, 0);
            (f.glDeleteTextures)(1, &source);
            let fence = (f.glFenceSync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            (f.glFlush)();
            fence as usize
        };
        let sampled = Sampled {
            texture: target,
            fence,
        };
        if let Err(e) = drawn {
            self.delete_sampled(sampled);
            return Err(e);
        }
        Ok(sampled)
    }

    /// Frees a [`Sampled`]'s texture and fence.
    pub fn delete_sampled(&self, sampled: Sampled) {
        // SAFETY: names `sample_external` made in this share group, each deleted once (`Sampled` is handed back by its one owner).
        unsafe {
            (self.fns.glDeleteSync)(sampled.fence as _);
            (self.fns.glDeleteTextures)(1, &sampled.texture);
        }
    }
}
