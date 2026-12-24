// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest program of the QEMU gate (xtask-harness/src/qemu_gate.rs), aarch64 only: static bionic, run at -B 0.
// There /proc/self/maps lists the host process's mappings. The emulator's own executable is one QEMU's page table does not hold, as memory an embedder hands to the guest: advice on it must succeed, as the kernel answers for any mapped range.
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>

int main(void) {
    FILE *f = fopen("/proc/self/maps", "r");
    char line[512];
    while (f && fgets(line, sizeof line, f)) {
        unsigned long start, end;
        if (!strstr(line, "/qemu-aarch64") || sscanf(line, "%lx-%lx", &start, &end) != 2) {
            continue;
        }
        if (madvise((void *)start, end - start, MADV_WILLNEED)) {
            printf("madvise: FAIL host mapping: %s\n", strerror(errno));
            return 1;
        }
        printf("madvise: ok\n");
        return 0;
    }
    printf("madvise: FAIL no host mapping in /proc/self/maps\n");
    return 1;
}
