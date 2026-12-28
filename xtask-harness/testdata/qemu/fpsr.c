// SPDX-License-Identifier: AGPL-3.0-or-later
// The guest's IXC (FPSR bit 4) after writing it 1 or 0: softfloat computes on the host FPU either way and has to work inexact out while the flag is clear. Exact operations leave IXC as written; one inexact operation sets it.
// Operands and results are powers of two, small sums and the decimal expansions of 1/3 and sqrt(2) rounded to nearest, worked out by hand.
// arm64 and arm (A32) build from this file. Prints `fpsr: ok`, or one line per wrong case and exit 1.
#include <arm_neon.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define IXC (1u << 4)

#if defined(__aarch64__)
static void write_fpsr(uint64_t v) { __asm__ volatile("msr fpsr, %0" : : "r"(v)); }
static uint32_t read_fpsr(void) {
    uint64_t v;
    __asm__ volatile("mrs %0, fpsr" : "=r"(v));
    return (uint32_t)v;
}
#define BIN32(name, insn)                                                                  \
    static float name(float a, float b) {                                                  \
        float r;                                                                           \
        __asm__ volatile(insn " %s0, %s1, %s2" : "=w"(r) : "w"(a), "w"(b));                \
        return r;                                                                          \
    }
#define BIN64(name, insn)                                                                  \
    static double name(double a, double b) {                                               \
        double r;                                                                          \
        __asm__ volatile(insn " %d0, %d1, %d2" : "=w"(r) : "w"(a), "w"(b));                \
        return r;                                                                          \
    }
BIN32(add32, "fadd")
BIN32(sub32, "fsub")
BIN32(mul32, "fmul")
BIN32(div32, "fdiv")
BIN64(add64, "fadd")
BIN64(sub64, "fsub")
static float sqrt32(float a, float unused) {
    float r;
    (void)unused;
    __asm__ volatile("fsqrt %s0, %s1" : "=w"(r) : "w"(a));
    return r;
}
static float32x4_t add4(float32x4_t a, float32x4_t b) {
    float32x4_t r;
    __asm__ volatile("fadd %0.4s, %1.4s, %2.4s" : "=w"(r) : "w"(a), "w"(b));
    return r;
}
#else
static void write_fpsr(uint32_t v) { __asm__ volatile("vmsr fpscr, %0" : : "r"(v)); }
static uint32_t read_fpsr(void) {
    uint32_t v;
    __asm__ volatile("vmrs %0, fpscr" : "=r"(v));
    return v;
}
#define BIN32(name, insn)                                                                  \
    static float name(float a, float b) {                                                  \
        float r;                                                                           \
        __asm__ volatile(insn ".f32 %0, %1, %2" : "=t"(r) : "t"(a), "t"(b));               \
        return r;                                                                          \
    }
#define BIN64(name, insn)                                                                  \
    static double name(double a, double b) {                                               \
        double r;                                                                          \
        __asm__ volatile(insn ".f64 %P0, %P1, %P2" : "=w"(r) : "w"(a), "w"(b));            \
        return r;                                                                          \
    }
BIN32(add32, "vadd")
BIN32(sub32, "vsub")
BIN32(mul32, "vmul")
BIN32(div32, "vdiv")
BIN64(add64, "vadd")
BIN64(sub64, "vsub")
static float sqrt32(float a, float unused) {
    float r;
    (void)unused;
    __asm__ volatile("vsqrt.f32 %0, %1" : "=t"(r) : "t"(a));
    return r;
}
static float32x4_t add4(float32x4_t a, float32x4_t b) {
    float32x4_t r;
    __asm__ volatile("vadd.f32 %q0, %q1, %q2" : "=w"(r) : "w"(a), "w"(b));
    return r;
}
#endif

struct op32 {
    const char *name;
    float (*f)(float, float);
    float a, b, want;
    int exact;
};
struct op64 {
    const char *name;
    double (*f)(double, double);
    double a, b, want;
    int exact;
};

static const struct op32 ops32[] = {
    {"add", add32, 1.5f, 2.25f, 3.75f, 1},
    {"add 1+2^-30", add32, 1.0f, 0x1p-30f, 1.0f, 0},
    {"add 2^-30+1", add32, 0x1p-30f, 1.0f, 1.0f, 0},
    {"sub", sub32, 5.0f, 1.5f, 3.5f, 1},
    {"sub x-x", sub32, 0.1f, 0.1f, 0.0f, 1},
    {"sub 1-2^-30", sub32, 1.0f, 0x1p-30f, 1.0f, 0},
    {"mul", mul32, 1.5f, 0.5f, 0.75f, 1},
    {"mul zero", mul32, 0.0f, 0.1f, 0.0f, 1},
    // (1+2^-23)^2 = 1+2^-22+2^-46
    {"mul (1+2^-23)^2", mul32, 0x1.000002p0f, 0x1.000002p0f, 0x1.000004p0f, 0},
    {"div", div32, 3.0f, 1.5f, 2.0f, 1},
    {"div 1/3", div32, 1.0f, 3.0f, 0x1.555556p-2f, 0},
    {"sqrt", sqrt32, 2.25f, 0.0f, 1.5f, 1},
    {"sqrt 2", sqrt32, 2.0f, 0.0f, 0x1.6a09e6p0f, 0},
};
static const struct op64 ops64[] = {
    {"add.d", add64, 1.5, 2.25, 3.75, 1},
    {"add.d 1+2^-60", add64, 1.0, 0x1p-60, 1.0, 0},
    {"sub.d", sub64, 5.0, 1.5, 3.5, 1},
    {"sub.d 1-2^-60", sub64, 1.0, 0x1p-60, 1.0, 0},
};

static int fails;

static void check(const char *name, uint32_t pre, int exact, int result_ok) {
    uint32_t got = read_fpsr() & IXC;
    uint32_t want = exact ? pre : IXC;
    if (got != want || !result_ok) {
        printf("fpsr: %s, IXC written %u: IXC %u, expected %u; result %s\n", name, pre != 0, got != 0, want != 0, result_ok ? "ok" : "wrong");
        fails = 1;
    }
}

int main(void) {
    // 1 first: a flag left over from it would show in the exact operations after writing 0.
    for (uint32_t pre = IXC;; pre = 0) {
        for (size_t i = 0; i < sizeof ops32 / sizeof *ops32; i++) {
            const struct op32 *o = &ops32[i];
            volatile float a = o->a, b = o->b;
            write_fpsr(pre);
            float r = o->f(a, b);
            check(o->name, pre, o->exact, memcmp(&r, &o->want, sizeof r) == 0);
        }
        for (size_t i = 0; i < sizeof ops64 / sizeof *ops64; i++) {
            const struct op64 *o = &ops64[i];
            volatile double a = o->a, b = o->b;
            write_fpsr(pre);
            double r = o->f(a, b);
            check(o->name, pre, o->exact, memcmp(&r, &o->want, sizeof r) == 0);
        }
        // Lanes: exact, then inexact in lane 3 alone, past the first pair.
        for (int inexact = 0; inexact < 2; inexact++) {
            float a[4] = {1.0f, 2.0f, 3.0f, 1.0f};
            float b[4] = {0.5f, 0.5f, 0.5f, inexact ? 0x1p-30f : 0.5f};
            float want[4] = {1.5f, 2.5f, 3.5f, inexact ? 1.0f : 1.5f};
            float r[4];
            write_fpsr(pre);
            vst1q_f32(r, add4(vld1q_f32(a), vld1q_f32(b)));
            check(inexact ? "add.4s inexact lane 3" : "add.4s", pre, !inexact, memcmp(r, want, sizeof r) == 0);
        }
        if (!pre) {
            break;
        }
    }
    if (!fails) {
        printf("fpsr: ok\n");
    }
    return fails;
}
