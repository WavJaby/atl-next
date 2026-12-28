// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: one fixed loop of scalar and vector loads, stores and arithmetic on low and high V registers, plus a thread pointer read.
// Prints the address range of the loop body (the gate reads the host code of exactly those guest instructions), then judges the results.

#include <stdint.h>
#include <stdio.h>
#include <string.h>

extern const char atl_vreg_begin[], atl_vreg_end[];
void atl_vreg_kernel(float *buf, uint64_t n);

__asm__(".text\n"
        ".globl atl_vreg_kernel, atl_vreg_begin, atl_vreg_end\n"
        ".type atl_vreg_kernel, %function\n"
        ".p2align 4\n"
        "atl_vreg_kernel:\n"
        "atl_vreg_begin:\n"
        "  ldr s0, [x0]\n"
        "  ldr s1, [x0, #4]\n"
        "  fmul s2, s0, s1\n"
        "  fadd s2, s2, s0\n"
        "  str s2, [x0, #8]\n"
        "  ldr d3, [x0, #16]\n"
        "  str d3, [x0, #24]\n"
        "  ldr q4, [x0, #32]\n"
        "  ldr q5, [x0, #48]\n"
        "  fadd v6.4s, v4.4s, v5.4s\n"
        "  fmul v7.4s, v4.4s, v5.4s\n"
        "  str q6, [x0, #64]\n"
        "  str q7, [x0, #80]\n"
        "  ldp q30, q31, [x0, #96]\n"
        "  stp q30, q31, [x0, #128]\n"
        "  mrs x2, tpidr_el0\n"
        "  str x2, [x0, #160]\n"
        "atl_vreg_end:\n"
        "  subs x1, x1, #1\n"
        "  b.ne atl_vreg_begin\n"
        "  ret\n"
        ".size atl_vreg_kernel, . - atl_vreg_kernel\n");

static union {
    float f[44];
    uint64_t x[22];
} buf __attribute__((aligned(16)));

int main(void) {
    // exact binary values, results by hand: s2 = 1.5 * 2 + 1.5; v6 = v4 + v5; v7 = v4 * v5
    static const float in[] = {1.5f, 2.0f, 0, 0, 3.25f, -8.0f, 0, 0, 1, 2, 3, 4, 0.5f, 0.25f, 2, 8};
    static const float want6[] = {1.5f, 2.25f, 5, 12}, want7[] = {0.5f, 0.5f, 6, 32};
    memcpy(buf.f, in, sizeof in);
    for (int i = 0; i < 8; i++)
        buf.f[24 + i] = 100.0f + i;
    uint64_t tp;
    __asm__("mrs %0, tpidr_el0" : "=r"(tp));

    printf("range %p %p\n", (const void *)atl_vreg_begin, (const void *)atl_vreg_end);
    atl_vreg_kernel(buf.f, 3);

    int ok = buf.f[2] == 4.5f && buf.f[6] == 3.25f && buf.f[7] == -8.0f && memcmp(buf.f + 16, want6, sizeof want6) == 0 &&
             memcmp(buf.f + 20, want7, sizeof want7) == 0 && memcmp(buf.f + 32, buf.f + 24, 32) == 0 && buf.x[20] == tp;
    printf("vreg %s\n", ok ? "ok" : "wrong");
    return !ok;
}
