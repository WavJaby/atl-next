// SPDX-License-Identifier: AGPL-3.0-or-later
// Preloaded into the engine: riscv_hwprobe rates misaligned scalar access "slow", as on a core that traps. qemu-user itself rates it "fast".

#define _GNU_SOURCE
#include <asm/hwprobe.h>
#include <asm/unistd.h>
#include <dlfcn.h>
#include <stdarg.h>

long syscall(long nr, ...) {
    static long (*real)(long, ...);
    if (!real)
        real = (long (*)(long, ...))dlsym(RTLD_NEXT, "syscall");
    va_list ap;
    va_start(ap, nr);
    long a[6];
    for (int i = 0; i < 6; i++)
        a[i] = va_arg(ap, long);
    va_end(ap);

    // the pair's key is rewritten: keep what was asked
    struct riscv_hwprobe *pairs = (struct riscv_hwprobe *)a[0];
    long asked[16];
    long n = nr == __NR_riscv_hwprobe && a[1] <= 16 ? a[1] : 0;
    for (long i = 0; i < n; i++)
        asked[i] = pairs[i].key;

    long ret = real(nr, a[0], a[1], a[2], a[3], a[4], a[5]);
    for (long i = 0; ret == 0 && i < n; i++) {
        if (asked[i] == RISCV_HWPROBE_KEY_CPUPERF_0) {
            pairs[i].key = asked[i];
            pairs[i].value = RISCV_HWPROBE_MISALIGNED_SLOW;
        } else if (asked[i] == RISCV_HWPROBE_KEY_MISALIGNED_SCALAR_PERF) {
            pairs[i].key = asked[i];
            pairs[i].value = RISCV_HWPROBE_MISALIGNED_SCALAR_SLOW;
        }
    }
    return ret;
}
