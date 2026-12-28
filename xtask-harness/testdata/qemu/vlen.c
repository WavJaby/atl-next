// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: the SVE and SME vector lengths the CPU model gives, in bytes (0 = the model has no such extension).
// The emulator's register file is 128 bits wide: a model that lists longer lengths must be held to 16.

#include <stdio.h>
#include <sys/auxv.h>

#define ATL_HWCAP_SVE (1UL << 22)
#define ATL_HWCAP2_SME (1UL << 23)

int main(void) {
    unsigned long sve = 0, sme = 0;
    if (getauxval(AT_HWCAP) & ATL_HWCAP_SVE)
        __asm__(".arch armv8-a+sve\n\trdvl %0, #1" : "=r"(sve));
    if (getauxval(AT_HWCAP2) & ATL_HWCAP2_SME)
        __asm__(".arch armv9-a+sme\n\trdsvl %0, #1" : "=r"(sme));
    printf("vlen: sve=%lu sme=%lu\n", sve, sme);
    return 0;
}
