// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: W-register reads behind zero-extending loads and a W compare.
// Prints the address range of those instructions (the gate counts zero-extension shifts in their host code), then judges the results.

#include <stdint.h>
#include <stdio.h>

extern const char atl_zext_begin[], atl_zext_end[];
uint64_t atl_zext_kernel(const uint32_t *p);

__asm__(".text\n"
        ".globl atl_zext_kernel, atl_zext_begin, atl_zext_end\n"
        ".type atl_zext_kernel, %function\n"
        ".p2align 4\n"
        "atl_zext_kernel:\n"
        "atl_zext_begin:\n"
        "  ldr w1, [x0]\n"
        "  cbz w1, 9f\n"
        "  ldrb w2, [x0]\n"
        "  cbz w2, 9f\n"
        "  ldr w3, [x0]\n"
        "  ldr w4, [x0, #4]\n"
        "  cmp w3, w4\n"
        "  b.ge 9f\n"
        "atl_zext_end:\n"
        "  mov x0, #1\n"
        "  ret\n"
        "9:\n"
        "  mov x0, #0\n"
        "  ret\n"
        ".size atl_zext_kernel, . - atl_zext_kernel\n");

int main(void) {
    // signed W compare: -5 < 3
    static const uint32_t in[] = {0xfffffffbu, 3};
    printf("range %p %p\n", (const void *)atl_zext_begin, (const void *)atl_zext_end);
    int ok = atl_zext_kernel(in) == 1;
    printf("zext %s\n", ok ? "ok" : "wrong");
    return !ok;
}
