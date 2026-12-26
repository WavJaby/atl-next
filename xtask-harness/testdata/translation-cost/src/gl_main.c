// SPDX-License-Identifier: AGPL-3.0-or-later
// The GL workloads' native side: a dynamic glibc program (it loads the host's own EGL and GLES), offscreen. Usage: <program> [frames [workload]]
#include <stdio.h>
#include <stdlib.h>

#include "workloads.h"

static void line(const char *text) {
  puts(text);
  fflush(stdout);
}

int main(int argc, char **argv) {
  if (wl_gl_run(argc > 1 ? (unsigned)strtoul(argv[1], NULL, 10) : WL_FRAMES, argc > 2 ? argv[2] : NULL, line, NULL)) return 1;
  line("workloads done");
  return 0;
}
