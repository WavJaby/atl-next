// SPDX-License-Identifier: AGPL-3.0-or-later
// GL workloads of `xtask test translation-cost`, on raylib's rlgl: draw calls and vertex uploads through the whole path (app code, GL crossing, driver). One source for the app and the host program; both load the host driver's EGL and GLES at run time.
// Every frame goes into an offscreen target of a fixed size, so the two sides draw the same pixels whatever the window is; the app then copies it to its window.
// sum: the vertices as they reached the GPU buffer (mapped back) and the CPU results. img: the offscreen target's pixels, equal only on one driver.
#include <EGL/egl.h>
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// rlgl on GLES 2 through its glad loader (the define only picks the loader): no GL symbol is linked.
#define GRAPHICS_API_OPENGL_ES2
#define PLATFORM_DESKTOP_GLFW
#define RLGL_IMPLEMENTATION
#include "rlgl.h"

#include "workloads.h"

#define WIDTH 960
#define HEIGHT 540
// GLES 3.0 names the GLES 2 loader does not have
#define GL_MAP_READ_BIT 0x0001
#define GL_MAP_WRITE_BIT 0x0002
#define GL_MAP_INVALIDATE_BUFFER_BIT 0x0008
#define GL_READ_FB 0x8CA8
#define GL_DRAW_FB 0x8CA9

#ifdef __ANDROID__
#define LIB_EGL "libEGL.so"
#define LIB_GLES "libGLESv2.so"
#else
#define LIB_EGL "libEGL.so.1"
#define LIB_GLES "libGLESv2.so.2"
#endif

#define EGL_FUNCTIONS(F)                                                                                                                                                                                               \
  F(eglGetDisplay) F(eglGetProcAddress) F(eglInitialize) F(eglChooseConfig) F(eglCreateContext) F(eglCreateWindowSurface) F(eglMakeCurrent) F(eglSwapBuffers) F(eglSwapInterval) F(eglQuerySurface) F(eglGetError)
#define DECLARE(name) static __typeof__(&name) p_##name;
EGL_FUNCTIONS(DECLARE)

static void *(*gl_map_range)(GLenum, GLintptr, GLsizeiptr, GLbitfield);
static GLboolean (*gl_unmap)(GLenum);
static void (*gl_blit)(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum);

static void *gles;
static EGLDisplay display;
static EGLSurface surface;
static unsigned int target;
static int window_fps;

static void *gl_address(const char *name) {
  void *f = dlsym(gles, name);
  return f ? f : (void *)p_eglGetProcAddress(name);
}

static int open_context(wl_line line, void *window) {
  void *egl = dlopen(LIB_EGL, RTLD_NOW);
  gles = dlopen(LIB_GLES, RTLD_NOW);
  if (!egl || !gles) {
    line(dlerror());
    return 1;
  }
#define LOAD(name) p_##name = (__typeof__(&name))dlsym(egl, #name);
  EGL_FUNCTIONS(LOAD)
  // offscreen without a window system: Mesa's surfaceless platform (EGL_PLATFORM_SURFACELESS_MESA)
  if (window) {
    display = p_eglGetDisplay(EGL_DEFAULT_DISPLAY);
  } else {
    EGLDisplay (*platform)(EGLenum, void *, const EGLint *) = (EGLDisplay (*)(EGLenum, void *, const EGLint *))p_eglGetProcAddress("eglGetPlatformDisplayEXT");
    display = platform ? platform(0x31DD, NULL, NULL) : EGL_NO_DISPLAY;
  }
  EGLint const config_wanted[] = {EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_RENDERABLE_TYPE, 0x0040 /* ES3 */, EGL_SURFACE_TYPE, window ? EGL_WINDOW_BIT : EGL_PBUFFER_BIT, EGL_NONE};
  EGLint const context_wanted[] = {EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE};
  EGLConfig config;
  EGLint found = 0;
  EGLContext context = EGL_NO_CONTEXT;
  if (display != EGL_NO_DISPLAY && p_eglInitialize(display, NULL, NULL) && p_eglChooseConfig(display, config_wanted, &config, 1, &found) && found)
    context = p_eglCreateContext(display, config, EGL_NO_CONTEXT, context_wanted);
  if (context != EGL_NO_CONTEXT && window) surface = p_eglCreateWindowSurface(display, config, (EGLNativeWindowType)window, NULL);
  if (context == EGL_NO_CONTEXT || (window && surface == EGL_NO_SURFACE) || !p_eglMakeCurrent(display, surface, surface, context)) {
    char text[64];
    snprintf(text, sizeof text, "gl: no context, EGL error 0x%x", (unsigned)p_eglGetError());
    line(text);
    return 1;
  }
  if (window) p_eglSwapInterval(display, 0);
  rlLoadExtensions((void *)gl_address);
  rlglInit(WIDTH, HEIGHT);
  gl_map_range = (void *(*)(GLenum, GLintptr, GLsizeiptr, GLbitfield))gl_address("glMapBufferRange");
  gl_unmap = (GLboolean (*)(GLenum))gl_address("glUnmapBuffer");
  gl_blit = (void (*)(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum))gl_address("glBlitFramebuffer");
  if (!gl_map_range || !gl_unmap || !gl_blit) {
    line("gl: a GLES 3.0 function is missing");
    return 1;
  }
  char text[256];
  snprintf(text, sizeof text, "gl renderer=%s", (const char *)glGetString(GL_RENDERER));
  line(text);
  target = rlLoadFramebuffer();
  rlFramebufferAttach(target, rlLoadTexture(NULL, WIDTH, HEIGHT, RL_PIXELFORMAT_UNCOMPRESSED_R8G8B8A8, 1), RL_ATTACHMENT_COLOR_CHANNEL0, RL_ATTACHMENT_TEXTURE2D, 0);
  rlFramebufferAttach(target, rlLoadTextureDepth(WIDTH, HEIGHT, true), RL_ATTACHMENT_DEPTH, RL_ATTACHMENT_RENDERBUFFER, 0);
  if (!rlFramebufferComplete(target)) {
    line("gl: the offscreen target is incomplete");
    return 1;
  }
  rlViewport(0, 0, WIDTH, HEIGHT);
  rlDisableBackfaceCulling();
  rlDisableColorBlend();
  return 0;
}

static void begin_frame(void) {
  rlEnableFramebuffer(target);
  rlClearColor(16, 24, 32, 255);
  rlClearScreenBuffers();
}

// ---- the GPU side of every GL workload

static void gpu_finish(void) { glFinish(); }

static uint32_t gpu_image(uint32_t h) {
  static uint8_t pixels[WIDTH * HEIGHT * 4];
  rlEnableFramebuffer(target);
  glReadPixels(0, 0, WIDTH, HEIGHT, GL_RGBA, GL_UNSIGNED_BYTE, pixels);
  return wl_mix(h, pixels, sizeof pixels);
}

static void gpu_present(uint64_t frame_ns) {
  window_fps = frame_ns ? (int)(1000000000u / frame_ns) : 0;
  if (!surface) return;
  EGLint w = 0, h = 0;
  p_eglQuerySurface(display, surface, EGL_WIDTH, &w);
  p_eglQuerySurface(display, surface, EGL_HEIGHT, &h);
  glBindFramebuffer(GL_READ_FB, target);
  glBindFramebuffer(GL_DRAW_FB, 0);
  gl_blit(0, 0, WIDTH, HEIGHT, 0, 0, w, h, GL_COLOR_BUFFER_BIT, GL_LINEAR);
  p_eglSwapBuffers(display, surface);
}

static const wl_gpu gpu = {gpu_finish, gpu_image, gpu_present};

int wl_gl_fps(void) { return window_fps; }

// ---- the skinned meshes: one vertex buffer, mapped and rewritten every frame, strides 12 (position) and 20 (position + uv)

// floats of each part; the pad takes the 16-byte store that runs past each
#define FLOATS12 (WL_SKIN_VERTS * 3)
#define FLOATS20 (WL_SKIN_VERTS * 5)
#define PAD 4
#define SKIN_BYTES ((GLsizeiptr)sizeof(float) * (FLOATS12 + PAD + FLOATS20 + PAD))

static unsigned int skin_program, skin_buffer, place_buffer, skin_vao[2];
static int skin_color;

// Skinned positions lie within a few units and are random, so each triangle is shrunk around its own cell of a grid: the work is the vertices, not the fill.
static const char *skin_vs = "#version 100\n"
                             "attribute vec3 vertexPosition; attribute vec2 vertexTexCoord; attribute vec2 place; varying vec2 uv;\n"
                             "void main() { uv = vertexTexCoord; gl_Position = vec4(place + vertexPosition.xy * 0.012, vertexPosition.z * 0.05, 1.0); }\n";
static const char *skin_fs = "#version 100\n"
                             "precision mediump float; uniform vec4 color; varying vec2 uv;\n"
                             "void main() { gl_FragColor = vec4(color.rgb * (0.75 + 0.25 * fract(uv.x + uv.y)), 1.0); }\n";

static void meshes_setup(void) {
  static float place[WL_SKIN_VERTS][2];
  for (int i = 0; i < WL_SKIN_VERTS; i++) {
    int triangle = i / 3;
    place[i][0] = -0.95f + 0.1f * (float)(triangle % 20);
    place[i][1] = -0.95f + 0.09f * (float)(triangle / 20);
  }
  skin_program = rlLoadShaderProgram(skin_vs, skin_fs);
  skin_color = rlGetLocationUniform(skin_program, "color");
  int at = rlGetLocationAttrib(skin_program, "vertexPosition"), uv = rlGetLocationAttrib(skin_program, "vertexTexCoord"), spot = rlGetLocationAttrib(skin_program, "place");
  skin_buffer = rlLoadVertexBuffer(NULL, (int)SKIN_BYTES, true);
  place_buffer = rlLoadVertexBuffer(place, (int)sizeof place, false);
  for (int i = 0; i < 2; i++) {
    skin_vao[i] = rlLoadVertexArray();
    rlEnableVertexArray(skin_vao[i]);
    rlEnableVertexBuffer(skin_buffer);
    int base = i ? (int)sizeof(float) * (FLOATS12 + PAD) : 0, stride = (int)sizeof(float) * (i ? 5 : 3);
    rlSetVertexAttribute((unsigned)at, 3, RL_FLOAT, false, stride, base);
    rlEnableVertexAttribute((unsigned)at);
    if (i) {
      rlSetVertexAttribute((unsigned)uv, 2, RL_FLOAT, false, stride, base + (int)sizeof(float) * 3);
      rlEnableVertexAttribute((unsigned)uv);
    }
    rlEnableVertexBuffer(place_buffer);
    rlSetVertexAttribute((unsigned)spot, 2, RL_FLOAT, false, 0, 0);
    rlEnableVertexAttribute((unsigned)spot);
    rlDisableVertexArray();
  }
}

// skins straight into the mapped buffer, then draws both meshes
static void meshes_frame(unsigned frame) {
  wl_skin_pose(frame);
  wl_gl_begin();
  rlEnableVertexBuffer(skin_buffer);
  float *out = gl_map_range(GL_ARRAY_BUFFER, 0, SKIN_BYTES, GL_MAP_WRITE_BIT | GL_MAP_INVALIDATE_BUFFER_BIT);
  wl_gl_end();
  if (!out) abort();
  wl_skin(out, out + FLOATS12 + PAD);
  wl_gl_begin();
  gl_unmap(GL_ARRAY_BUFFER);
  rlEnableShader(skin_program);
  for (int i = 0; i < 2; i++) {
    float color[4] = {i ? 0.2f : 0.9f, 0.6f, i ? 0.9f : 0.2f, 1};
    rlSetUniform(skin_color, color, RL_SHADER_UNIFORM_VEC4, 1);
    rlEnableVertexArray(skin_vao[i]);
    rlDrawVertexArray(0, WL_SKIN_VERTS);
  }
  rlDisableVertexArray();
  wl_gl_end();
}

// the vertices as the buffer holds them, without the pads (never written)
static uint32_t meshes_sum(uint32_t h) {
  rlEnableVertexBuffer(skin_buffer);
  const float *at = gl_map_range(GL_ARRAY_BUFFER, 0, SKIN_BYTES, GL_MAP_READ_BIT);
  if (!at) abort();
  h = wl_mix(h, at, sizeof(float) * FLOATS12);
  h = wl_mix(h, at + FLOATS12 + PAD, sizeof(float) * FLOATS20);
  gl_unmap(GL_ARRAY_BUFFER);
  return h;
}

// ---- many small draw calls, two uniform changes each

static unsigned int quad_program, quad_vao;
static int quad_place, quad_color;

static const char *quad_vs = "#version 100\n"
                             "attribute vec2 vertexPosition; uniform vec4 place;\n"
                             "void main() { gl_Position = vec4(place.xy + vertexPosition * place.zw, 0.0, 1.0); }\n";
static const char *quad_fs = "#version 100\n"
                             "precision mediump float; uniform vec4 color;\n"
                             "void main() { gl_FragColor = color; }\n";

static void quads_setup(void) {
  static const float corners[12] = {0, 0, 1, 0, 1, 1, 0, 0, 1, 1, 0, 1};
  quad_program = rlLoadShaderProgram(quad_vs, quad_fs);
  quad_place = rlGetLocationUniform(quad_program, "place");
  quad_color = rlGetLocationUniform(quad_program, "color");
  int at = rlGetLocationAttrib(quad_program, "vertexPosition");
  quad_vao = rlLoadVertexArray();
  rlEnableVertexArray(quad_vao);
  rlLoadVertexBuffer(corners, (int)sizeof corners, false);
  rlSetVertexAttribute((unsigned)at, 2, RL_FLOAT, false, 0, 0);
  rlEnableVertexAttribute((unsigned)at);
  rlDisableVertexArray();
}

static void quads_begin(void) {
  rlEnableShader(quad_program);
  rlEnableVertexArray(quad_vao);
}

static void quad(const float place[4], uint32_t shade) {
  float color[4] = {(float)(shade % 256) / 255.0f, (float)(shade / 7 % 256) / 255.0f, (float)(shade / 3 % 256) / 255.0f, 1};
#ifdef WL_BREAK
  // the gate's deliberate break: this side alone draws another colour
  color[0] = 1 - color[0];
#endif
  rlSetUniform(quad_place, place, RL_SHADER_UNIFORM_VEC4, 1);
  rlSetUniform(quad_color, color, RL_SHADER_UNIFORM_VEC4, 1);
  rlDrawVertexArray(0, 6);
}

// ---- the three workloads

static void skin_setup(void) {
  wl_cpu[WL_ANIM].setup();
  wl_cpu[WL_SKIN].setup();
  meshes_setup();
}

static void skin_frame(unsigned frame) {
  wl_gl_begin();
  begin_frame();
  wl_gl_end();
  meshes_frame(frame);
  wl_gl_begin();
  glFlush();
  wl_gl_end();
}

static void draws_setup(void) { quads_setup(); }

static void draws_frame(unsigned frame) {
  wl_gl_begin();
  begin_frame();
  quads_begin();
  for (uint32_t i = 0; i < WL_NODES; i++) {
    float place[4] = {-0.98f + 0.078f * (float)(i % 25), -0.98f + 0.097f * (float)(i / 25), 0.05f, 0.06f};
    quad(place, i * 37 + frame);
  }
  rlDisableVertexArray();
  glFlush();
  wl_gl_end();
}

static uint32_t draws_sum(uint32_t h) { return h; }

// a game's frame: the CPU half's workloads at their sizes, the skinned meshes, and a draw per visible node
static void mixed_setup(void) {
  wl_cpu[WL_ANIM].setup();
  for (int i = WL_SKIN; i < WL_CPU_COUNT; i++) wl_cpu[i].setup();
  meshes_setup();
  quads_setup();
}

static void mixed_frame(unsigned frame) {
  wl_cpu[WL_ANIM].frame(frame);
  wl_cpu[WL_CULL].frame(frame);
  wl_cpu[WL_CALLS].frame(frame);
  wl_cpu[WL_JOBS].frame(frame);
  wl_gl_begin();
  begin_frame();
  wl_gl_end();
  meshes_frame(frame);
  const uint32_t *visible = wl_visible();
  wl_gl_begin();
  quads_begin();
  wl_gl_end();
  for (uint32_t i = 1; i <= visible[0]; i++) {
    float at[4];
    wl_node_position(visible[i], at);
    float place[4] = {at[0] * 0.06f, at[1] * 0.06f, 0.03f, 0.04f};
    wl_gl_begin();
    quad(place, visible[i] * 37);
    wl_gl_end();
  }
  wl_gl_begin();
  rlDisableVertexArray();
  glFlush();
  wl_gl_end();
}

static uint32_t mixed_sum(uint32_t h) {
  static const int parts[] = {WL_ANIM, WL_CULL, WL_CALLS, WL_JOBS};
  for (size_t i = 0; i < sizeof parts / sizeof parts[0]; i++) h = wl_cpu[parts[i]].sum(h);
  return meshes_sum(h);
}

static void mixed_end(void) { wl_cpu[WL_JOBS].end(); }

static const wl_workload workloads[] = {
    {"gl-skin", skin_setup, skin_frame, meshes_sum, NULL, &gpu},
    {"gl-draws", draws_setup, draws_frame, draws_sum, NULL, &gpu},
    {"gl-mixed", mixed_setup, mixed_frame, mixed_sum, mixed_end, &gpu},
};

int wl_gl_run(unsigned frames, const char *only, wl_line line, void *window) {
  if (open_context(line, window)) return 1;
  wl_run_set(workloads, sizeof workloads / sizeof workloads[0], frames, only, line);
  return 0;
}
