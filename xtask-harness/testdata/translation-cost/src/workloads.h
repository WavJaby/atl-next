// SPDX-License-Identifier: AGPL-3.0-or-later
// CPU workloads of `xtask test translation-cost`: one source for the arm64 app library (translated by ATL) and the plain host program (native).
#pragma once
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

// Every workload in turn for `frames` timed frames after WL_WARM untimed ones, one line each:
// `workload <name> abi=<abi> build=<simd|scalar> frames=<n> cpu_us=<mean> wall_us=<mean> wall_p50_us=<median> sum=<8 hex>`, then `workloads done`.
// cpu_us: CPU time of the calling thread; jobs adds its workers' (their own clocks). sum: over every frame's output, warm ones included, computed outside the timed region.
// `only`: this workload alone (a profile of one kind of work); NULL = all.
void wl_run(unsigned frames, const char *only, wl_line line);
