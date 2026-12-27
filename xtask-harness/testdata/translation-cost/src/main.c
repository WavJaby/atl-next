// SPDX-License-Identifier: AGPL-3.0-or-later
// The native side: a dynamic glibc program (it loads the host's own EGL and GLES), started directly on the host; CPU workloads, then the GL ones offscreen. Usage: <program> [frames [workload]]
#include <stdio.h>
#include <stdlib.h>

#include "workloads.h"

static void line(const char *text) {
  puts(text);
  fflush(stdout);
}

int main(int argc, char **argv) {
  unsigned frames = argc > 1 ? (unsigned)strtoul(argv[1], NULL, 10) : WL_FRAMES;
  const char *only = argc > 2 ? argv[2] : NULL;
  wl_run(frames, only, line);
  if (wl_gl_run(frames, only, line, NULL)) return 1;
  line("workloads done");
  return 0;
}
