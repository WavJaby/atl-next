// SPDX-License-Identifier: AGPL-3.0-or-later
// Prints "<instruction> <16-bit form or 0>" in hex for every word of the table, over the operand limits of each form.
// Built against the patched engine's tcg/riscv64 directory; qemu_rvc.rs holds each line against llvm-mc.
#include <stdio.h>

#include "tcg-target-rvc.h.inc"

#define COUNT(a) (int)(sizeof(a) / sizeof(a[0]))

// both sides of x8..x15, and x0, ra, sp
static const unsigned REGS[] = {0, 1, 2, 7, 8, 9, 14, 15, 16, 31};

static void emit(uint32_t insn)
{
    printf("%08x %04x\n", insn, riscv_rvc(insn));
}

static void i_type(unsigned op, unsigned f3, unsigned rd, unsigned rs1, int imm)
{
    emit(op | rd << 7 | f3 << 12 | rs1 << 15 | (uint32_t)(imm & 0xfff) << 20);
}

int main(void)
{
    // addi, andi, addiw: every immediate
    for (int d = 0; d < COUNT(REGS); d++) {
        for (int s = 0; s < COUNT(REGS); s++) {
            for (int imm = -2048; imm < 2048; imm++) {
                i_type(0x13, 0, REGS[d], REGS[s], imm);
                i_type(0x13, 7, REGS[d], REGS[s], imm);
                i_type(0x1b, 0, REGS[d], REGS[s], imm);
            }
            // slli, srli, srai: every amount
            for (int n = 0; n < 64; n++) {
                i_type(0x13, 1, REGS[d], REGS[s], n);
                i_type(0x13, 5, REGS[d], REGS[s], n);
                i_type(0x13, 5, REGS[d], REGS[s], 0x400 | n);
            }
        }
    }
    for (unsigned rd = 0; rd < 32; rd++) {
        for (int imm = -70; imm <= 70; imm++) {
            emit(0x37 | rd << 7 | (uint32_t)imm << 12);
        }
        emit(0x37 | rd << 7 | 0x80000000u);
        emit(0x37 | rd << 7 | 0x7ffff000u);
        for (unsigned rs1 = 0; rs1 < 32; rs1++) {
            i_type(0x67, 0, rd, rs1, 0);
            i_type(0x67, 0, rd, rs1, 4);
            for (unsigned rs2 = 0; rs2 < 32; rs2++) {
                // add, sub, sll, xor, or, and, then addw, subw
                static const unsigned OPS[][3] = {{0x33, 0, 0}, {0x33, 0, 0x20}, {0x33, 1, 0}, {0x33, 4, 0}, {0x33, 6, 0},
                                                  {0x33, 7, 0}, {0x3b, 0, 0}, {0x3b, 0, 0x20}};
                for (int k = 0; k < COUNT(OPS); k++) {
                    emit(OPS[k][0] | rd << 7 | OPS[k][1] << 12 | rs1 << 15 | rs2 << 20 | OPS[k][2] << 25);
                }
            }
        }
    }
    // lw, ld, sw, sd: every offset up to past the longest form
    for (int b = 0; b < COUNT(REGS); b++) {
        for (int d = 0; d < COUNT(REGS); d++) {
            for (int imm = -16; imm <= 520; imm++) {
                for (unsigned f3 = 2; f3 <= 3; f3++) {
                    i_type(0x03, f3, REGS[d], REGS[b], imm);
                    emit(0x23 | (imm & 31) << 7 | f3 << 12 | REGS[b] << 15 | REGS[d] << 20 | (uint32_t)((imm >> 5) & 127) << 25);
                }
            }
        }
    }
    return 0;
}
