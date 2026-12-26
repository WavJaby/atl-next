// SPDX-License-Identifier: AGPL-3.0-or-later
// The native side: a plain static program, started directly on the host. Usage: <program> [frames [workload]]
#include <stdio.h>
#include <stdlib.h>

#include "workloads.h"

static void line(const char *text) {
  puts(text);
  fflush(stdout);
}

int main(int argc, char **argv) {
  wl_run(argc > 1 ? (unsigned)strtoul(argv[1], NULL, 10) : WL_FRAMES, argc > 2 ? argv[2] : NULL, line);
  line("workloads done");
  return 0;
}
