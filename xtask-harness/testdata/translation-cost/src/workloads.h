// SPDX-License-Identifier: AGPL-3.0-or-later
// CPU workloads of `xtask test translation-cost`: one source for the arm64 app library (translated by ATL) and the plain host program (native).
#pragma once
#include <stddef.h>
#include <stdint.h>

#if defined(__aarch64__)
#define WL_ABI "arm64-v8a"
#elif defined(__riscv) && __riscv_xlen == 64
#define WL_ABI "riscv64"
#elif defined(__x86_64__)
#define WL_ABI "x86_64"
#else
#error "no ABI name for this target"
#endif

// WL_SCALAR: no 4-float vectors in the source (built with -fno-vectorize -fno-slp-vectorize too), so arm64 without NEON can be told from translation.
#ifdef WL_SCALAR
#define WL_BUILD "scalar"
#else
#define WL_BUILD "simd"
#endif

// One report line, no newline.
typedef void (*wl_line)(const char *line);

// Sizes shared with the GL workloads.
#define WL_SKIN_VERTS 1200
#define WL_NODES 500

// The GPU side of a GL workload.
typedef struct {
  // wait for the GPU (timed apart: gpu_us)
  void (*finish)(void);
  // hash of what was drawn, outside the timed regions
  uint32_t (*image)(uint32_t h);
  // show the frame, untimed; frame_ns = its submit + finish time
  void (*present)(uint64_t frame_ns);
} wl_gpu;

typedef struct {
  const char *name;
  void (*setup)(void);
  void (*frame)(unsigned);
  // hash of the frame's results, outside the timed regions
  uint32_t (*sum)(uint32_t h);
  void (*end)(void);
  const wl_gpu *gpu;
} wl_workload;

// Each of `set` in turn for `frames` timed frames after WL_WARM untimed ones, one line each:
// `workload <name> abi=<abi> build=<simd|scalar> frames=<n> cpu_us=<mean> wall_us=<mean> wall_p50_us=<median> sum=<8 hex>`; with a GPU side also `gl_cpu_us=<mean> gpu_us=<mean> img=<8 hex>`.
// cpu_us: CPU time of the calling thread; jobs adds its workers' (their own clocks). gl_cpu_us: the part of the calling thread's between wl_gl_begin and wl_gl_end (calls into GL, without the app's own maths). sum, img: over every frame, warm ones included.
// `only`: this workload alone (a profile of one kind of work); NULL = all.
void wl_run_set(const wl_workload *set, size_t count, unsigned frames, const char *only, wl_line line);

// The CPU workloads, in this order.
enum { WL_ANIM, WL_SKIN, WL_CULL, WL_CALLS, WL_JOBS, WL_CPU_COUNT };
extern const wl_workload wl_cpu[WL_CPU_COUNT];
void wl_run(unsigned frames, const char *only, wl_line line);

// The GL workloads (gl.c) on a context of their own, rendering offscreen and, given `window` (an ANativeWindow), showing each frame in it. 0, or 1 when no context could be made (a line says why).
int wl_gl_run(unsigned frames, const char *only, wl_line line, void *window);
// frames per second of the last shown frame, 0 before the first
int wl_gl_fps(void);

// pieces of the CPU workloads the GL ones are built from
uint32_t wl_mix(uint32_t h, const void *data, size_t bytes);
void wl_skin_pose(unsigned frame);
// strides 12 and 20 bytes; the last 16-byte store of each runs past its WL_SKIN_VERTS vertices
void wl_skin(float *out12, float *out20);
// [0] = count, then the visible nodes of the last cull frame
const uint32_t *wl_visible(void);
void wl_node_position(uint32_t node, float out[4]);
void wl_gl_begin(void);
void wl_gl_end(void);
