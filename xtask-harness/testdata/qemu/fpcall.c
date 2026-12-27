// SPDX-License-Identifier: AGPL-3.0-or-later
// Scalar float instructions against guest registers and NZCV the translator holds in host registers: QEMU's scalar float helpers are declared to touch no guest register (TCG_CALL_NO_RWG), so none is written back before the call or reloaded after it.
// Every instruction runs in a block of its own between a block that loads the registers and one that stores them:
//   clean: the block uses no register, env holds the current values -> a helper that writes one shows as a changed register.
//   dirty: the block changes every register and NZCV before the instruction and reads them after it -> a value lost across the call shows.
//   dead: as dirty, but every register is overwritten after the instruction and never read, so the translator drops the first change and env keeps the old values -> a helper that reads a register works on an old one. In `dirty` it may not: a host register spilled around the call is stored to env.
// Inputs a = 6, b = 1.5, c = 0.25, integer 24; every result is exact, worked out by hand. Each case runs with FPSR clear (soft path) and with the inexact flag set (host FPU path).
// arm64 and arm (A32) build from this file. Prints `fpcall: ok`, or one line per wrong case and exit 1.
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define SENTINEL 0xa5a5a5a55a5a5a5aull // v0 / d0 before the instruction
#define KEEP 0xffu                     // NZCV the instruction leaves alone
#define CLEAN_NZCV 0xbu                // N, C, V
#define DIRTY_NZCV 0x6u                // Z, C: `cmp` of a register with itself
#define INT_IN 24

// Offsets are typed into the asm below.
struct ctx {
    uint64_t in[32];     // 0
    uint64_t out[32];    // 256
    uint64_t f64[3];     // 512: a, b, c
    uint32_t f32[3];     // 536
    uint32_t f16[3];     // 548
    uint64_t v0;         // 560: in and out
    uint64_t nzcv;       // 568: in and out, bits 31:28
    uint64_t fpsr;       // 576
};
_Static_assert(__builtin_offsetof(struct ctx, f64) == 512, "asm offset");
_Static_assert(__builtin_offsetof(struct ctx, f32) == 536, "asm offset");
_Static_assert(__builtin_offsetof(struct ctx, f16) == 548, "asm offset");
_Static_assert(__builtin_offsetof(struct ctx, v0) == 560, "asm offset");
_Static_assert(__builtin_offsetof(struct ctx, nzcv) == 568, "asm offset");
_Static_assert(__builtin_offsetof(struct ctx, fpsr) == 576, "asm offset");

static uint32_t f32_bits(float f) {
    uint32_t u;
    memcpy(&u, &f, sizeof u);
    return u;
}
static uint64_t f64_bits(double d) {
    uint64_t u;
    memcpy(&u, &d, sizeof u);
    return u;
}
#define D(x) f64_bits(x)

#if defined(__aarch64__)

#define FIRST_REG 1
#define N_REGS 28 // x1-x27 without x18 (the platform's)
#define SKIP_REG 18
#define REGS "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,19,20,21,22,23,24,25,26,27"
// A write to s0 or h0 clears the rest of v0.
#define S(x) ((uint64_t)f32_bits(x))
#define H(bits) ((uint64_t)(bits))
#define W0(x) ((uint64_t)(uint32_t)(x))

// d1-d3, s4-s6, h16-h18 = a, b, c; x0 = the integer in and out; x28 = ctx.
#define CASE(name, before, insn, after)                                                            \
    __asm__(".text\n.p2align 2\n.arch armv8.3-a+fp16\n.type " name ",%function\n" name ":\n"       \
            "stp x29, x30, [sp, #-96]!\n stp x19, x20, [sp, #16]\n stp x21, x22, [sp, #32]\n"      \
            "stp x23, x24, [sp, #48]\n stp x25, x26, [sp, #64]\n stp x27, x28, [sp, #80]\n"        \
            "mov x28, x0\n ldr d1, [x28, #512]\n ldr d2, [x28, #520]\n"                          \
            "ldr d3, [x28, #528]\n ldr s4, [x28, #536]\n ldr s5, [x28, #540]\n ldr s6, [x28, #544]\n" \
            "ldr s16, [x28, #548]\n ldr s17, [x28, #552]\n ldr s18, [x28, #556]\n"                 \
            "ldr d0, [x28, #560]\n ldr x0, [x28, #576]\n msr fpsr, x0\n"                           \
            "ldr x0, [x28, #568]\n msr nzcv, x0\n ldr x0, [x28]\n"                                 \
            ".irp r," REGS "\n ldr x\\r, [x28, #\\r * 8]\n .endr\n b 1f\n"                         \
            "1: " before insn "\n" after " b 2f\n"                                                 \
            "2: str x0, [x28, #256]\n mrs x0, nzcv\n str x0, [x28, #568]\n str d0, [x28, #560]\n"  \
            ".irp r," REGS "\n str x\\r, [x28, #256 + \\r * 8]\n .endr\n"                          \
            "ldp x27, x28, [sp, #80]\n ldp x25, x26, [sp, #64]\n ldp x23, x24, [sp, #48]\n"        \
            "ldp x21, x22, [sp, #32]\n ldp x19, x20, [sp, #16]\n ldp x29, x30, [sp], #96\n ret\n")
#define ADD1 ".irp r," REGS "\n add x\\r, x\\r, #1\n .endr\n"
#define OVERWRITE ".irp r," REGS "\n mov x\\r, #\\r\n .endr\n"
#define SET_FLAGS "cmp x28, x28\n"

#define CASES(X)                                                                                   \
    X(fadd_h, "fadd h0, h16, h17", H(0x4780), INT_IN, KEEP)                                        \
    X(fadd_s, "fadd s0, s4, s5", S(7.5f), INT_IN, KEEP)                                            \
    X(fadd_d, "fadd d0, d1, d2", D(7.5), INT_IN, KEEP)                                             \
    X(fsub_h, "fsub h0, h16, h17", H(0x4480), INT_IN, KEEP)                                        \
    X(fsub_s, "fsub s0, s4, s5", S(4.5f), INT_IN, KEEP)                                            \
    X(fsub_d, "fsub d0, d1, d2", D(4.5), INT_IN, KEEP)                                             \
    X(fmul_h, "fmul h0, h16, h17", H(0x4880), INT_IN, KEEP)                                        \
    X(fmul_s, "fmul s0, s4, s5", S(9.f), INT_IN, KEEP)                                             \
    X(fmul_d, "fmul d0, d1, d2", D(9.), INT_IN, KEEP)                                              \
    X(fnmul_s, "fnmul s0, s4, s5", S(-9.f), INT_IN, KEEP)                                          \
    X(fmulx_h, "fmulx h0, h16, h17", H(0x4880), INT_IN, KEEP)                                      \
    X(fmulx_s, "fmulx s0, s4, s5", S(9.f), INT_IN, KEEP)                                           \
    X(fdiv_h, "fdiv h0, h16, h17", H(0x4400), INT_IN, KEEP)                                        \
    X(fdiv_s, "fdiv s0, s4, s5", S(4.f), INT_IN, KEEP)                                             \
    X(fdiv_d, "fdiv d0, d1, d2", D(4.), INT_IN, KEEP)                                              \
    X(fmax_h, "fmax h0, h16, h17", H(0x4600), INT_IN, KEEP)                                        \
    X(fmax_s, "fmax s0, s4, s5", S(6.f), INT_IN, KEEP)                                             \
    X(fmax_d, "fmax d0, d1, d2", D(6.), INT_IN, KEEP)                                              \
    X(fmin_h, "fmin h0, h16, h17", H(0x3e00), INT_IN, KEEP)                                        \
    X(fmin_s, "fmin s0, s4, s5", S(1.5f), INT_IN, KEEP)                                            \
    X(fmin_d, "fmin d0, d1, d2", D(1.5), INT_IN, KEEP)                                             \
    X(fmaxnm_h, "fmaxnm h0, h16, h17", H(0x4600), INT_IN, KEEP)                                    \
    X(fmaxnm_s, "fmaxnm s0, s4, s5", S(6.f), INT_IN, KEEP)                                         \
    X(fmaxnm_d, "fmaxnm d0, d1, d2", D(6.), INT_IN, KEEP)                                          \
    X(fminnm_h, "fminnm h0, h16, h17", H(0x3e00), INT_IN, KEEP)                                    \
    X(fminnm_s, "fminnm s0, s4, s5", S(1.5f), INT_IN, KEEP)                                        \
    X(fminnm_d, "fminnm d0, d1, d2", D(1.5), INT_IN, KEEP)                                         \
    X(fsqrt_h, "fsqrt h0, h18", H(0x3800), INT_IN, KEEP)                                           \
    X(fsqrt_s, "fsqrt s0, s6", S(.5f), INT_IN, KEEP)                                               \
    X(fsqrt_d, "fsqrt d0, d3", D(.5), INT_IN, KEEP)                                                \
    X(fmadd_h, "fmadd h0, h16, h17, h18", H(0x48a0), INT_IN, KEEP)                                 \
    X(fmadd_s, "fmadd s0, s4, s5, s6", S(9.25f), INT_IN, KEEP)                                     \
    X(fmadd_d, "fmadd d0, d1, d2, d3", D(9.25), INT_IN, KEEP)                                      \
    X(fmsub_s, "fmsub s0, s4, s5, s6", S(-8.75f), INT_IN, KEEP)                                    \
    X(fcmp_h_gt, "fcmp h16, h17", SENTINEL, INT_IN, 0x2)                                           \
    X(fcmp_h_lt, "fcmp h17, h16", SENTINEL, INT_IN, 0x8)                                           \
    X(fcmpe_h_lt, "fcmpe h17, h16", SENTINEL, INT_IN, 0x8)                                         \
    X(fcmp_s_gt, "fcmp s4, s5", SENTINEL, INT_IN, 0x2)                                             \
    X(fcmp_s_lt, "fcmp s5, s4", SENTINEL, INT_IN, 0x8)                                             \
    X(fcmp_s_eq, "fcmp s4, s4", SENTINEL, INT_IN, 0x6)                                             \
    X(fcmpe_s_gt, "fcmpe s4, s5", SENTINEL, INT_IN, 0x2)                                           \
    X(fcmpe_s_lt, "fcmpe s5, s4", SENTINEL, INT_IN, 0x8)                                           \
    X(fcmp_d_gt, "fcmp d1, d2", SENTINEL, INT_IN, 0x2)                                             \
    X(fcmp_d_lt, "fcmp d2, d1", SENTINEL, INT_IN, 0x8)                                             \
    X(fcmp_d_eq, "fcmp d1, d1", SENTINEL, INT_IN, 0x6)                                             \
    X(fcmpe_d_lt, "fcmpe d2, d1", SENTINEL, INT_IN, 0x8)                                           \
    X(fcmeq_h, "fcmeq h0, h16, h16", H(0xffff), INT_IN, KEEP)                                      \
    X(fcmge_h, "fcmge h0, h16, h17", H(0xffff), INT_IN, KEEP)                                      \
    X(fcmgt_h, "fcmgt h0, h17, h16", H(0), INT_IN, KEEP)                                           \
    X(facge_h, "facge h0, h16, h17", H(0xffff), INT_IN, KEEP)                                      \
    X(facgt_h, "facgt h0, h16, h17", H(0xffff), INT_IN, KEEP)                                      \
    X(fcmeq_s, "fcmeq s0, s4, s4", 0xffffffffu, INT_IN, KEEP)                                      \
    X(fcmge_s, "fcmge s0, s4, s5", 0xffffffffu, INT_IN, KEEP)                                      \
    X(fcmgt_s, "fcmgt s0, s5, s4", 0, INT_IN, KEEP)                                                \
    X(facge_s, "facge s0, s4, s5", 0xffffffffu, INT_IN, KEEP)                                      \
    X(facgt_s, "facgt s0, s4, s5", 0xffffffffu, INT_IN, KEEP)                                      \
    X(facge_d, "facge d0, d1, d2", ~0ull, INT_IN, KEEP)                                            \
    X(facgt_d, "facgt d0, d1, d2", ~0ull, INT_IN, KEEP)                                            \
    X(frintx_h, "frintx h0, h16", H(0x4600), INT_IN, KEEP)                                         \
    X(frintn_h, "frintn h0, h16", H(0x4600), INT_IN, KEEP)                                         \
    X(fcvt_d_s, "fcvt d0, s4", D(6.), INT_IN, KEEP)                                                \
    X(fcvt_s_d, "fcvt s0, d1", S(6.f), INT_IN, KEEP)                                               \
    X(fcvtzs_w_h, "fcvtzs w0, h16", SENTINEL, 6, KEEP)                                             \
    X(fcvtzu_w_h, "fcvtzu w0, h16", SENTINEL, 6, KEEP)                                             \
    X(fcvtzs_x_h, "fcvtzs x0, h16", SENTINEL, 6, KEEP)                                             \
    X(fcvtzu_x_h, "fcvtzu x0, h16", SENTINEL, 6, KEEP)                                             \
    X(fcvtzs_w_s, "fcvtzs w0, s4", SENTINEL, 6, KEEP)                                              \
    X(fcvtzu_w_s, "fcvtzu w0, s4", SENTINEL, 6, KEEP)                                              \
    X(fcvtzs_x_s, "fcvtzs x0, s4", SENTINEL, 6, KEEP)                                              \
    X(fcvtzu_x_s, "fcvtzu x0, s4", SENTINEL, 6, KEEP)                                              \
    X(fcvtzs_w_d, "fcvtzs w0, d1", SENTINEL, 6, KEEP)                                              \
    X(fcvtzu_w_d, "fcvtzu w0, d1", SENTINEL, 6, KEEP)                                              \
    X(fcvtzs_x_d, "fcvtzs x0, d1", SENTINEL, 6, KEEP)                                              \
    X(fcvtzu_x_d, "fcvtzu x0, d1", SENTINEL, 6, KEEP)                                              \
    X(fcvtzs_fix, "fcvtzs w0, s5, #4", SENTINEL, 24, KEEP)                                         \
    X(fcvtas_w_s, "fcvtas w0, s5", SENTINEL, 2, KEEP)                                              \
    X(fcvtms_neg, "fneg s7, s5\n fcvtms w0, s7", SENTINEL, W0(-2), KEEP)                           \
    X(scvtf_h_w, "scvtf h0, w0", H(0x4e00), INT_IN, KEEP)                                          \
    X(ucvtf_h_w, "ucvtf h0, w0", H(0x4e00), INT_IN, KEEP)                                          \
    X(scvtf_h_x, "scvtf h0, x0", H(0x4e00), INT_IN, KEEP)                                          \
    X(ucvtf_h_x, "ucvtf h0, x0", H(0x4e00), INT_IN, KEEP)                                          \
    X(scvtf_s_w, "scvtf s0, w0", S(24.f), INT_IN, KEEP)                                            \
    X(ucvtf_s_w, "ucvtf s0, w0", S(24.f), INT_IN, KEEP)                                            \
    X(scvtf_s_x, "scvtf s0, x0", S(24.f), INT_IN, KEEP)                                            \
    X(ucvtf_s_x, "ucvtf s0, x0", S(24.f), INT_IN, KEEP)                                            \
    X(scvtf_d_w, "scvtf d0, w0", D(24.), INT_IN, KEEP)                                             \
    X(ucvtf_d_w, "ucvtf d0, w0", D(24.), INT_IN, KEEP)                                             \
    X(scvtf_d_x, "scvtf d0, x0", D(24.), INT_IN, KEEP)                                             \
    X(ucvtf_d_x, "ucvtf d0, x0", D(24.), INT_IN, KEEP)                                             \
    X(fcvtzs_h_h, "fcvtzs h0, h16", H(6), INT_IN, KEEP)                                            \
    X(fcvtzu_h_h, "fcvtzu h0, h16", H(6), INT_IN, KEEP)                                            \
    X(scvtf_fix, "scvtf s0, w0, #4", S(1.5f), INT_IN, KEEP)

#elif defined(__arm__)

#define FIRST_REG 1
#define N_REGS 11 // r1-r10
#define SKIP_REG 0
#define REGS "1,2,3,4,5,6,7,8,9,10"
// A write to s0 keeps s1, the upper half of d0.
#define S(x) ((SENTINEL & ~0xffffffffull) | f32_bits(x))
#define H(bits) ((SENTINEL & ~0xffffffffull) | (bits))
#define I(x) ((SENTINEL & ~0xffffffffull) | (uint32_t)(x))

// d1-d3, s8-s10, s12-s14 (halves) = a, b, c; s11 = the integer; r11 = ctx.
#define CASE(name, before, insn, after)                                                            \
    __asm__(".text\n.p2align 2\n.arch armv8.2-a\n.fpu neon-fp-armv8\n.arch_extension fp16\n.arm\n" \
            ".type " name ",%function\n" name ":\n"                                                \
            "push {r4-r11, r12, lr}\n mov r11, r0\n add r1, r11, #512\n vldmia r1!, {d1-d3}\n"     \
            "vldmia r1!, {s8-s10}\n vldmia r1, {s12-s14}\n vldr s11, [r11]\n"                      \
            "ldr r0, [r11, #576]\n vmsr fpscr, r0\n vldr d0, [r11, #560]\n"                        \
            "ldr r0, [r11, #568]\n msr APSR_nzcvq, r0\n ldr r0, [r11]\n"                           \
            ".irp r," REGS "\n ldr r\\r, [r11, #\\r * 8]\n .endr\n b 1f\n"                         \
            "1: " before insn "\n" after " b 2f\n"                                                 \
            "2: str r0, [r11, #256]\n mrs r0, APSR\n str r0, [r11, #568]\n vstr d0, [r11, #560]\n" \
            ".irp r," REGS "\n str r\\r, [r11, #256 + \\r * 8]\n .endr\n"                          \
            "mov r0, #0\n vmsr fpscr, r0\n pop {r4-r11, r12, pc}\n")
#define ADD1 ".irp r," REGS "\n add r\\r, r\\r, #1\n .endr\n"
#define OVERWRITE ".irp r," REGS "\n mov r\\r, #\\r\n .endr\n"
#define SET_FLAGS "cmp r11, r11\n"
#define VCMP(insn) insn "\n vmrs APSR_nzcv, fpscr"

#define CASES(X)                                                                                   \
    X(vadd_h, "vadd.f16 s0, s12, s13", H(0x4780), INT_IN, KEEP)                                    \
    X(vadd_s, "vadd.f32 s0, s8, s9", S(7.5f), INT_IN, KEEP)                                        \
    X(vadd_d, "vadd.f64 d0, d1, d2", D(7.5), INT_IN, KEEP)                                         \
    X(vsub_h, "vsub.f16 s0, s12, s13", H(0x4480), INT_IN, KEEP)                                    \
    X(vsub_s, "vsub.f32 s0, s8, s9", S(4.5f), INT_IN, KEEP)                                        \
    X(vsub_d, "vsub.f64 d0, d1, d2", D(4.5), INT_IN, KEEP)                                         \
    X(vmul_h, "vmul.f16 s0, s12, s13", H(0x4880), INT_IN, KEEP)                                    \
    X(vmul_s, "vmul.f32 s0, s8, s9", S(9.f), INT_IN, KEEP)                                         \
    X(vmul_d, "vmul.f64 d0, d1, d2", D(9.), INT_IN, KEEP)                                          \
    X(vdiv_h, "vdiv.f16 s0, s12, s13", H(0x4400), INT_IN, KEEP)                                    \
    X(vdiv_s, "vdiv.f32 s0, s8, s9", S(4.f), INT_IN, KEEP)                                         \
    X(vdiv_d, "vdiv.f64 d0, d1, d2", D(4.), INT_IN, KEEP)                                          \
    X(vmaxnm_s, "vmaxnm.f32 s0, s8, s9", S(6.f), INT_IN, KEEP)                                     \
    X(vmaxnm_d, "vmaxnm.f64 d0, d1, d2", D(6.), INT_IN, KEEP)                                      \
    X(vminnm_s, "vminnm.f32 s0, s8, s9", S(1.5f), INT_IN, KEEP)                                    \
    X(vminnm_d, "vminnm.f64 d0, d1, d2", D(1.5), INT_IN, KEEP)                                     \
    X(vsqrt_h, "vsqrt.f16 s0, s14", H(0x3800), INT_IN, KEEP)                                       \
    X(vsqrt_s, "vsqrt.f32 s0, s10", S(.5f), INT_IN, KEEP)                                          \
    X(vsqrt_d, "vsqrt.f64 d0, d3", D(.5), INT_IN, KEEP)                                            \
    X(vfma_h, "vmov.f32 s0, s14\n vfma.f16 s0, s12, s13", H(0x48a0), INT_IN, KEEP)                 \
    X(vfma_s, "vmov.f32 s0, s10\n vfma.f32 s0, s8, s9", S(9.25f), INT_IN, KEEP)                    \
    X(vfma_d, "vmov.f64 d0, d3\n vfma.f64 d0, d1, d2", D(9.25), INT_IN, KEEP)                      \
    X(vcmp_h_lt, VCMP("vcmp.f16 s13, s12"), SENTINEL, INT_IN, 0x8)                                 \
    X(vcmpe_h_gt, VCMP("vcmpe.f16 s12, s13"), SENTINEL, INT_IN, 0x2)                               \
    X(vcmp_s_gt, VCMP("vcmp.f32 s8, s9"), SENTINEL, INT_IN, 0x2)                                   \
    X(vcmp_s_lt, VCMP("vcmp.f32 s9, s8"), SENTINEL, INT_IN, 0x8)                                   \
    X(vcmp_s_eq, VCMP("vcmp.f32 s8, s8"), SENTINEL, INT_IN, 0x6)                                   \
    X(vcmp_s_two, VCMP("vcmp.f32 s8, s9") "\n" VCMP("vcmp.f32 s9, s8"), SENTINEL, INT_IN, 0x8)     \
    X(vcmpe_s_lt, VCMP("vcmpe.f32 s9, s8"), SENTINEL, INT_IN, 0x8)                                 \
    X(vcmp_d_lt, VCMP("vcmp.f64 d2, d1"), SENTINEL, INT_IN, 0x8)                                   \
    X(vcmpe_d_gt, VCMP("vcmpe.f64 d1, d2"), SENTINEL, INT_IN, 0x2)                                 \
    X(vcvt_d_s, "vcvt.f64.f32 d0, s8", D(6.), INT_IN, KEEP)                                        \
    X(vcvt_s_d, "vcvt.f32.f64 s0, d1", S(6.f), INT_IN, KEEP)                                       \
    X(vcvt_s32_h, "vcvt.s32.f16 s0, s12", I(6), INT_IN, KEEP)                                      \
    X(vcvt_u32_h, "vcvt.u32.f16 s0, s12", I(6), INT_IN, KEEP)                                      \
    X(vcvtr_s32_h, "vcvtr.s32.f16 s0, s12", I(6), INT_IN, KEEP)                                    \
    X(vcvtr_u32_h, "vcvtr.u32.f16 s0, s12", I(6), INT_IN, KEEP)                                    \
    X(vcvt_s32_s, "vcvt.s32.f32 s0, s9", I(1), INT_IN, KEEP)                                       \
    X(vcvt_u32_s, "vcvt.u32.f32 s0, s9", I(1), INT_IN, KEEP)                                       \
    X(vcvtr_s32_s, "vcvtr.s32.f32 s0, s9", I(2), INT_IN, KEEP)                                     \
    X(vcvtr_u32_s, "vcvtr.u32.f32 s0, s9", I(2), INT_IN, KEEP)                                     \
    X(vcvt_s32_d, "vcvt.s32.f64 s0, d2", I(1), INT_IN, KEEP)                                       \
    X(vcvt_u32_d, "vcvt.u32.f64 s0, d2", I(1), INT_IN, KEEP)                                       \
    X(vcvtr_s32_d, "vcvtr.s32.f64 s0, d2", I(2), INT_IN, KEEP)                                     \
    X(vcvtr_u32_d, "vcvtr.u32.f64 s0, d2", I(2), INT_IN, KEEP)                                     \
    X(vcvta_s32_s, "vcvta.s32.f32 s0, s9", I(2), INT_IN, KEEP)                                     \
    X(vcvt_h_s32, "vcvt.f16.s32 s0, s11", H(0x4e00), INT_IN, KEEP)                                 \
    X(vcvt_h_u32, "vcvt.f16.u32 s0, s11", H(0x4e00), INT_IN, KEEP)                                 \
    X(vcvt_s_s32, "vcvt.f32.s32 s0, s11", S(24.f), INT_IN, KEEP)                                   \
    X(vcvt_s_u32, "vcvt.f32.u32 s0, s11", S(24.f), INT_IN, KEEP)                                   \
    X(vcvt_d_s32, "vcvt.f64.s32 d0, s11", D(24.), INT_IN, KEEP)                                    \
    X(vcvt_d_u32, "vcvt.f64.u32 d0, s11", D(24.), INT_IN, KEEP)                                    \
    X(fix_s_s32, "vmov.f32 s0, s11\n vcvt.f32.s32 s0, s0, #4", S(1.5f), INT_IN, KEEP)              \
    X(fix_s_u32, "vmov.f32 s0, s11\n vcvt.f32.u32 s0, s0, #4", S(1.5f), INT_IN, KEEP)              \
    X(fix_s_s16, "vmov.f32 s0, s11\n vcvt.f32.s16 s0, s0, #4", S(1.5f), INT_IN, KEEP)              \
    X(fix_s_u16, "vmov.f32 s0, s11\n vcvt.f32.u16 s0, s0, #4", S(1.5f), INT_IN, KEEP)              \
    X(fix_d_s32, "vmov.f32 s0, s11\n vcvt.f64.s32 d0, d0, #4", D(1.5), INT_IN, KEEP)               \
    X(fix_d_u16, "vmov.f32 s0, s11\n vcvt.f64.u16 d0, d0, #4", D(1.5), INT_IN, KEEP)               \
    X(fix_s32_s, "vmov.f32 s0, s9\n vcvt.s32.f32 s0, s0, #4", I(24), INT_IN, KEEP)                 \
    X(fix_u32_s, "vmov.f32 s0, s9\n vcvt.u32.f32 s0, s0, #4", I(24), INT_IN, KEEP)                 \
    X(fix_s16_s, "vmov.f32 s0, s9\n vcvt.s16.f32 s0, s0, #4", I(24), INT_IN, KEEP)                 \
    X(fix_u16_s, "vmov.f32 s0, s9\n vcvt.u16.f32 s0, s0, #4", I(24), INT_IN, KEEP)                 \
    X(fix_h_s32, "vmov.f32 s0, s11\n vcvt.f16.s32 s0, s0, #4", H(0x3e00), INT_IN, KEEP)            \
    X(fix_h_u32, "vmov.f32 s0, s11\n vcvt.f16.u32 s0, s0, #4", H(0x3e00), INT_IN, KEEP)            \
    X(fix_h_s16, "vmov.f32 s0, s11\n vcvt.f16.s16 s0, s0, #4", H(0x3e00), INT_IN, KEEP)            \
    X(fix_h_u16, "vmov.f32 s0, s11\n vcvt.f16.u16 s0, s0, #4", H(0x3e00), INT_IN, KEEP)            \
    X(fix_s32_h, "vmov.f32 s0, s13\n vcvt.s32.f16 s0, s0, #4", I(24), INT_IN, KEEP)                \
    X(fix_u32_h, "vmov.f32 s0, s13\n vcvt.u32.f16 s0, s0, #4", I(24), INT_IN, KEEP)                \
    X(fix_s16_h, "vmov.f32 s0, s13\n vcvt.s16.f16 s0, s0, #4", I(24), INT_IN, KEEP)                \
    X(fix_u16_h, "vmov.f32 s0, s13\n vcvt.u16.f16 s0, s0, #4", I(24), INT_IN, KEEP)                \
    X(fix_d_u32, "vmov.f32 s0, s11\n vcvt.f64.u32 d0, d0, #4", D(1.5), INT_IN, KEEP)               \
    X(fix_u32_d, "vmov.f64 d0, d2\n vcvt.u32.f64 d0, d0, #4", 24, INT_IN, KEEP)                    \
    X(fix_d_s16, "vmov.f32 s0, s11\n vcvt.f64.s16 d0, d0, #4", D(1.5), INT_IN, KEEP)               \
    X(fix_s16_d, "vmov.f64 d0, d2\n vcvt.s16.f64 d0, d0, #4", 24, INT_IN, KEEP)                    \
    X(fix_s32_d, "vmov.f64 d0, d2\n vcvt.s32.f64 d0, d0, #4", 24, INT_IN, KEEP)                    \
    X(fix_u16_d, "vmov.f64 d0, d2\n vcvt.u16.f64 d0, d0, #4", 24, INT_IN, KEEP)

#else
#error "arm64 and arm only"
#endif

#define DEFINE(name, insn, v0, i0, nzcv)                                                           \
    CASE("clean_" #name, "", insn, "");                                                            \
    CASE("dirty_" #name, ADD1 SET_FLAGS, insn, ADD1);                                              \
    CASE("dead_" #name, ADD1 SET_FLAGS, insn, OVERWRITE);                                          \
    void clean_##name(struct ctx*);                                                                \
    void dirty_##name(struct ctx*);                                                                \
    void dead_##name(struct ctx*);
CASES(DEFINE)

enum mode { CLEAN, DIRTY, DEAD };
static const char* const MODES[] = {"clean", "dirty", "dead"};
static int cases, failures;

static void run(const char* name, void (*fn)(struct ctx*), enum mode mode, uint64_t fpsr, uint64_t v0,
                uint64_t i0, unsigned nzcv) {
    static struct ctx c;
    memset(&c, 0, sizeof c);
    // Distinct values with set upper bits; a guest register is 32 bits wide on arm.
    for (int i = FIRST_REG; i < N_REGS; i++)
        c.in[i] = (uintptr_t)(0x1111111111111111ull * (i % 15 + 1)) + i;
    c.in[0] = INT_IN;
    c.f64[0] = D(6.), c.f64[1] = D(1.5), c.f64[2] = D(.25);
    c.f32[0] = f32_bits(6.f), c.f32[1] = f32_bits(1.5f), c.f32[2] = f32_bits(.25f);
    c.f16[0] = 0x4600, c.f16[1] = 0x3e00, c.f16[2] = 0x3400; // IEEE binary16 of the same
    c.v0 = SENTINEL;
    c.nzcv = (uint64_t)CLEAN_NZCV << 28;
    c.fpsr = fpsr;
    fn(&c);

    unsigned want_nzcv = nzcv != KEEP ? nzcv : mode == CLEAN ? CLEAN_NZCV : DIRTY_NZCV;
    unsigned got_nzcv = (unsigned)(c.nzcv >> 28) & 0xf;
    int bad = c.v0 != v0 || c.out[0] != i0 || got_nzcv != want_nzcv, bad_reg = 0;
    for (int i = FIRST_REG; i < N_REGS; i++) {
        uint64_t want = mode == DEAD ? (uint64_t)i : (uintptr_t)(c.in[i] + (mode == DIRTY ? 2 : 0));
        if (i != SKIP_REG && c.out[i] != want) bad_reg = i;
    }
    cases++;
    if (!bad && !bad_reg) return;
    failures++;
    printf("%s %s fpsr=%#llx: v0 %#llx want %#llx, r0 %#llx want %#llx, nzcv %#x want %#x, wrong "
           "register %d\n",
           name, MODES[mode], (unsigned long long)fpsr, (unsigned long long)c.v0,
           (unsigned long long)v0, (unsigned long long)c.out[0], (unsigned long long)i0, got_nzcv,
           want_nzcv, bad_reg);
}

int main(void) {
    static const uint64_t FPSR[] = {0, 1u << 4}; // clear; IXC, the cumulative inexact flag
    for (int f = 0; f < 2; f++) {
#define RUN(name, insn, v0, i0, nzcv)                                                              \
    run(#name, clean_##name, CLEAN, FPSR[f], v0, i0, nzcv);                                            \
    run(#name, dirty_##name, DIRTY, FPSR[f], v0, i0, nzcv);                                        \
    run(#name, dead_##name, DEAD, FPSR[f], v0, i0, nzcv);
        CASES(RUN)
    }
    if (failures) {
        printf("fpcall: %d of %d cases wrong\n", failures, cases);
        return 1;
    }
    puts("fpcall: ok");
    return 0;
}
