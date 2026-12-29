// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: scalar float operations (f32 arithmetic and compare, conversions) that the engine may translate to the host FPU, against its own softfloat helper.
// The helper runs when the inexact flag is clear or the mode is not the plain one, the host FPU once inexact is set: each case runs both ways, and result bits and FPSR must agree.
// `tcg_fp2 plain` runs only operands whose results need no helper: the gate checks that no helper runs then.

#include <stdint.h>
#include <stdio.h>
#include <string.h>

enum { IOC = 1, IXC = 16, FLAGS = 0x9f };
#define FZ (1ul << 24)
#define DN (1ul << 25)
#define RMODE(n) ((uint64_t)(n) << 22)

struct res {
    uint32_t bits;
    uint64_t fpsr;
};

// clean: the operation right after FPSR = 0; primed: 1/3 (a helper call) sets inexact first, after the FPCR write, since one that changes FZ clears the engine's flag.
#define RUN(prime, insn)                                                                                  \
    __asm__ volatile("msr fpsr, xzr\n fmov s0, %w2\n fmov s1, %w3\n dup v1.4s, v1.s[0]\n"                 \
                     "fmov s3, #1.0\n fmov s4, #3.0\n msr fpcr, %4\n isb\n" prime insn                    \
                     "\n mrs %1, fpsr\n msr fpcr, xzr\n isb\n fmov %w0, s2\n"                             \
                     : "=&r"(r.bits), "=&r"(r.fpsr)                                                       \
                     : "r"(a), "r"(b), "r"(fpcr)                                                          \
                     : "v0", "v1", "v2", "v3", "v4")
#define OP(name, insn)                                                         \
    static struct res name(uint32_t a, uint32_t b, uint64_t fpcr, int primed) { \
        struct res r;                                                          \
        if (primed)                                                            \
            RUN("fdiv s3, s3, s4\n", insn);                                    \
        else                                                                   \
            RUN("", insn);                                                     \
        r.fpsr &= FLAGS;                                                       \
        return r;                                                              \
    }
OP(op_mul, "fmul s2, s0, s1")
OP(op_mul_elem, "fmul s2, s0, v1.s[2]")
OP(op_add, "fadd s2, s0, s1")
OP(op_sub, "fsub s2, s0, s1")
OP(op_addp, "ins v0.s[1], v1.s[0]\n faddp s2, v0.2s")

static const struct {
    const char *name;
    struct res (*run)(uint32_t, uint32_t, uint64_t, int);
    int mul;
} OPS[] = {
    {"fmul", op_mul, 1},
    {"fmul elem", op_mul_elem, 1},
    {"fadd", op_add, 0},
    {"fsub", op_sub, 0},
    {"faddp", op_addp, 0},
};
#define N_OPS (sizeof OPS / sizeof *OPS)

static const uint32_t EDGE[] = {0,          1,          2,          0x007fffff, 0x00800000, 0x00800001, 0x00ffffff, 0x01000000, 0x3effffff, 0x3f000000, 0x3f7fffff,
                                0x3f800000, 0x3f800001, 0x3fc00000, 0x40000000, 0x7e800000, 0x7f7fffff, 0x7f800000, 0x7f800001, 0x7fa00000, 0x7fc00000, 0x7fc12345};
#define N_EDGE (sizeof EDGE / sizeof *EDGE)

static unsigned bad;

static void check(unsigned op, uint32_t a, uint32_t b, uint64_t fpcr) {
    struct res want = OPS[op].run(a, b, fpcr, 0), got = OPS[op].run(a, b, fpcr, 1);
    if (got.bits == want.bits && got.fpsr == (want.fpsr | IXC))
        return;
    if (bad++ < 8)
        printf("%s %08x %08x fpcr %lx: %08x flags %lx, helper %08x flags %lx\n", OPS[op].name, a, b, fpcr, got.bits, got.fpsr, want.bits, want.fpsr);
}

static uint64_t seed = 88172645463325252ull;
static uint64_t rnd(void) {
    seed ^= seed << 13;
    seed ^= seed >> 7;
    return seed ^= seed << 17;
}

// b with the exponent that puts the result near the smallest normal (mul) or near cancellation (add, sub)
static uint32_t aim(unsigned op, uint32_t a, uint32_t b) {
    int ea = a >> 23 & 255, e = (OPS[op].mul ? 127 - ea : ea) + (int)(rnd() >> 60 & 3) - 1;
    return (b & 0x807fffff) | (uint32_t)(e < 0 ? 0 : e > 254 ? 254 : e) << 23;
}

// The status changes inside one block, after an operation already used it.
static uint64_t cleared_midblock(void) {
    uint64_t f;
    __asm__ volatile("fmov s0, %w1\n fmul s1, s0, s0\n fmul s1, s0, s0\n msr fpsr, xzr\n fmul s1, s0, s0\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x3eaaaaab) : "v0", "v1");
    return f & FLAGS;
}

// The result is overwritten unread; inf * 0 still raises invalid.
static uint64_t dead_result(void) {
    uint64_t f;
    __asm__ volatile("msr fpsr, xzr\n fmov s0, %w1\n fmov s1, wzr\n fmul s2, s0, s1\n fmov s2, wzr\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x7f800000) : "v0", "v1", "v2");
    return f & FLAGS;
}

// Compare and conversions: a and b are the source bits (f32, f64 or integer), the result is x6.
#define RUNX(prime, insn)                                                                              \
    __asm__ volatile("msr fpsr, xzr\n fmov d0, %2\n fmov d1, %3\n fmov s3, #1.0\n fmov s4, #3.0\n"    \
                     "msr fpcr, %4\n isb\n" prime insn "\n mrs %1, fpsr\n msr fpcr, xzr\n isb\n mov %0, x6\n" \
                     : "=&r"(r.bits), "=&r"(r.fpsr)                                                    \
                     : "r"(a), "r"(b), "r"(fpcr)                                                       \
                     : "v0", "v1", "v2", "v3", "v4", "x6", "cc")
struct xres {
    uint64_t bits, fpsr;
};
#define XOP(name, insn)                                                         \
    static struct xres name(uint64_t a, uint64_t b, uint64_t fpcr, int primed) { \
        struct xres r;                                                          \
        if (primed)                                                             \
            RUNX("fdiv s3, s3, s4\n", insn);                                    \
        else                                                                    \
            RUNX("", insn);                                                     \
        r.fpsr &= FLAGS;                                                        \
        return r;                                                               \
    }
#define TOINT(r)                                                                                                            \
    XOP(r##s_ws, "fcvt" #r "s w6, s0") XOP(r##u_ws, "fcvt" #r "u w6, s0") XOP(r##s_xs, "fcvt" #r "s x6, s0") XOP(r##u_xs, "fcvt" #r "u x6, s0") \
    XOP(r##s_wd, "fcvt" #r "s w6, d0") XOP(r##u_wd, "fcvt" #r "u w6, d0") XOP(r##s_xd, "fcvt" #r "s x6, d0") XOP(r##u_xd, "fcvt" #r "u x6, d0")
TOINT(n) TOINT(p) TOINT(m) TOINT(z) TOINT(a)
XOP(zs_ss, "fcvtzs s2, s0\n fmov x6, d2")
XOP(zu_dd, "fcvtzu d2, d0\n fmov x6, d2")
XOP(cmp_q, "fcmp s0, s1\n mrs x6, nzcv")
XOP(cmp_e, "fcmpe s0, s1\n mrs x6, nzcv")
XOP(cmp_0, "fcmp s0, #0.0\n mrs x6, nzcv")
XOP(ccmp_q, "cmp xzr, xzr\n fccmp s0, s1, #0, eq\n mrs x6, nzcv")
XOP(ccmp_e, "cmp xzr, xzr\n fccmpe s0, s1, #0, eq\n mrs x6, nzcv")
XOP(scvtf_w, "scvtf s2, %w2\n fmov x6, d2")
XOP(ucvtf_w, "ucvtf s2, %w2\n fmov x6, d2")
XOP(scvtf_x, "scvtf s2, %2\n fmov x6, d2")
XOP(ucvtf_x, "ucvtf s2, %2\n fmov x6, d2")
XOP(scvtf_ss, "scvtf s2, s0\n fmov x6, d2")
XOP(cvt_ds, "fcvt d2, s0\n fmov x6, d2")
XOP(cvt_sd, "fcvt s2, d0\n fmov x6, d2")
XOP(scvtf_dw, "scvtf d2, %w2\n fmov x6, d2")
XOP(ucvtf_dw, "ucvtf d2, %w2\n fmov x6, d2")
XOP(scvtf_dx, "scvtf d2, %2\n fmov x6, d2")
XOP(ucvtf_dx, "ucvtf d2, %2\n fmov x6, d2")
XOP(scvtf_dd, "scvtf d2, d0\n fmov x6, d2")
XOP(ucvtf_dd, "ucvtf d2, d0\n fmov x6, d2")
XOP(scvtf_sfix, "scvtf s2, %2, #64\n fmov x6, d2")
XOP(ucvtf_sfix, "ucvtf s2, %w2, #15\n fmov x6, d2")
XOP(scvtf_dfix, "scvtf d2, %w2, #31\n fmov x6, d2")
XOP(ucvtf_dfix, "ucvtf d2, %2, #64\n fmov x6, d2")

enum { F32, F64, INT };
typedef struct {
    const char *name;
    struct xres (*run)(uint64_t, uint64_t, uint64_t, int);
    int src;
} XOps;
#define E(f, src) {#f, f, src}
#define TOINTE(r) E(r##s_ws, F32), E(r##u_ws, F32), E(r##s_xs, F32), E(r##u_xs, F32), E(r##s_wd, F64), E(r##u_wd, F64), E(r##s_xd, F64), E(r##u_xd, F64)
static const XOps XOPS[] = {
    TOINTE(n), TOINTE(p), TOINTE(m), TOINTE(z), TOINTE(a), E(zs_ss, F32), E(zu_dd, F64),
    E(cmp_q, F32), E(cmp_e, F32), E(cmp_0, F32), E(ccmp_q, F32), E(ccmp_e, F32),
    E(scvtf_w, INT), E(ucvtf_w, INT), E(scvtf_x, INT), E(ucvtf_x, INT), E(scvtf_ss, INT), E(cvt_ds, F32), E(cvt_sd, F64),
    E(scvtf_dw, INT), E(ucvtf_dw, INT), E(scvtf_dx, INT), E(ucvtf_dx, INT), E(scvtf_dd, INT), E(ucvtf_dd, INT),
    E(scvtf_sfix, INT), E(ucvtf_sfix, INT), E(scvtf_dfix, INT), E(ucvtf_dfix, INT),
};

static void checkx(const XOps *o, uint64_t a, uint64_t b, uint64_t fpcr) {
    struct xres want = o->run(a, b, fpcr, 0), got = o->run(a, b, fpcr, 1);
    if (got.bits == want.bits && got.fpsr == (want.fpsr | IXC))
        return;
    if (bad++ < 8)
        printf("%s %llx %llx fpcr %llx: %llx flags %llx, helper %llx flags %llx\n", o->name, (unsigned long long)a, (unsigned long long)b, (unsigned long long)fpcr,
               (unsigned long long)got.bits, (unsigned long long)got.fpsr, (unsigned long long)want.bits, (unsigned long long)want.fpsr);
}

static uint64_t f32bits(float f) {
    uint32_t w;
    memcpy(&w, &f, 4);
    return w;
}
static uint64_t f64bits(double d) {
    uint64_t w;
    memcpy(&w, &d, 8);
    return w;
}

// Halves and ties, the ends of int32, uint32, int64 and uint64, and for f64 -> f32 the ends of f32's normal range.
static const double LIMIT[] = {0.0,          0.25,         0.49999997,   0.5,          0.75,         0.999999999,  1.0,          1.5,           2.5,           3.5,
                               2147483520.0, 2147483647.0, 2147483647.5, 2147483648.0, 2147483648.5, 2147483649.0, 2147483904.0, 4294967040.0,  4294967295.0,  4294967295.5,
                               4294967296.0, 9223371487098961920.0,      9223372036854775808.0,      18446742974197923840.0,     18446744073709551616.0,      1e30,
                               0x1p-126,     0x1.fffffep-127,            0x1.ffffffp-127,            0x1.fffffffp-127,           0x1p-127,                    0x1p-149,
                               0x1p-150,     0x1.fffffep127,             0x1.ffffffp127,             0x1p128,                    0x1.000001p0,                1e308};
static const uint32_t ODD32[] = {0x00000001, 0x007fffff, 0x7f800000, 0x7f800001, 0x7fa00000, 0x7fc00000, 0x7fc12345, 0x4f000000, 0x5f000000};
static const uint64_t ODD64[] = {1, 0x000fffffffffffffull, 0x0010000000000000ull, 0x7ff0000000000000ull, 0x7ff0000000000001ull, 0x7ff4000000000000ull, 0x7ff8000000000000ull, 0x7ff8000012345678ull};
static const uint64_t ODDINT[] = {0, 1, 3, 0x1000001, 0x1000003, 0x7fffffff, 0x80000000u, 0xffffffffu, 0x7fffffffffffffffull, 0x8000000000000000ull, 0x8000008000000001ull, ~0ull, ~0ull - 1};

#define LEN(a) (sizeof a / sizeof *a)

// The i'th edge operand of a kind, or 0 past the last.
static int edge(int src, unsigned i, uint64_t *v) {
    if (src == INT) {
        if (i >= 2 * LEN(ODDINT))
            return 0;
        *v = i & 1 ? -ODDINT[i / 2] : ODDINT[i / 2];
        return 1;
    }
    uint64_t sign = (uint64_t)(i & 1) << (src == F32 ? 31 : 63);
    i /= 2;
    if (i < LEN(LIMIT))
        *v = (src == F32 ? f32bits((float)LIMIT[i]) : f64bits(LIMIT[i])) | sign;
    else if (i - LEN(LIMIT) < (src == F32 ? LEN(ODD32) : LEN(ODD64)))
        *v = (src == F32 ? ODD32[i - LEN(LIMIT)] : ODD64[i - LEN(LIMIT)]) | sign;
    else
        return 0;
    return 1;
}

// A random operand whose exponent is near a boundary: rounding to an integer, the integer limits, f32's range.
static uint64_t near_edge(int src) {
    static const int EXP[] = {-150, -127, -126, -1, 0, 1, 23, 30, 31, 32, 52, 62, 63, 64, 127, 128};
    uint64_t x = rnd();
    if (src == INT)
        return x >> (x & 63);
    int e = EXP[rnd() >> 60] + (int)(rnd() >> 62) - 1;
    if (src == F32)
        return (x & 0x807fffff) | (uint64_t)(e < -126 ? 0 : e > 127 ? 254 : e + 127) << 23;
    if (x & 0x100) // a tail near the f64 -> f32 halfway point
        x = (x & ~0x1fffffffull) | 0x10000000ull | (x & 3);
    return (x & 0x800fffffffffffffull) | (uint64_t)(e + 1023) << 52;
}

static unsigned convert(const uint64_t *mode, unsigned modes) {
    unsigned n = 0;
    for (unsigned o = 0; o < LEN(XOPS); o++) {
        const XOps *x = &XOPS[o];
        int two = !strncmp(x->name, "cmp", 3) || !strncmp(x->name, "ccmp", 4);
        uint64_t a, b;
        for (unsigned m = 0; m < modes; m++)
            for (unsigned i = 0; edge(x->src, i, &a); i++)
                if (!two)
                    checkx(x, a, 0, mode[m]), n++;
                else
                    for (unsigned j = 0; edge(x->src, j, &b); j++, n++)
                        checkx(x, a, b, mode[m]);
        for (unsigned i = 0; i < 2000; i++, n++) {
            a = near_edge(x->src);
            b = i & 1 ? near_edge(x->src) : a ^ (rnd() >> 62);
            checkx(x, a, b, i & 2 ? mode[rnd() % modes] : 0);
        }
    }
    return n;
}

// An inexact conversion after an FPSR clear in one block, and invalid from a conversion and a compare whose result nothing reads.
static void convert_midblock(void) {
    uint64_t f;
    __asm__ volatile("fmov s0, %w1\n fcvtzs w6, s0\n fcvtzs w6, s0\n msr fpsr, xzr\n fcvtzs w6, s0\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x3fc00000) : "v0", "x6");
    if ((f & FLAGS) != IXC)
        bad++, printf("inexact conversion after a mid-block FPSR clear: flags %llx\n", (unsigned long long)f);
    __asm__ volatile("msr fpsr, xzr\n fmov s0, %w1\n fcvtzs wzr, s0\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x7fc00000) : "v0");
    if ((f & FLAGS) != IOC)
        bad++, printf("NaN to an unread integer: flags %llx\n", (unsigned long long)f);
    __asm__ volatile("msr fpsr, xzr\n fmov s0, %w1\n fcmpe s0, s0\n fcmp s0, #0.0\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x7fc00000) : "v0", "cc");
    if ((f & FLAGS) != IOC)
        bad++, printf("signalling compare with unread flags: flags %llx\n", (unsigned long long)f);
}

// Forms that keep the helper, against values from the instruction's definition: an inline form that ignored the fraction bits or the operand size would agree with itself in both runs above.
static void convert_fixed_and_half(void) {
    uint32_t i, f, h, hi;
    __asm__ volatile(".arch armv8.2-a+fp16\n fmov s0, %w4\n fcvtzs %w0, s0, #8\n mov w6, #512\n scvtf s1, w6, #8\n fmov %w1, s1\n"
                     "fmov s2, %w5\n fcvtzs %w2, h2\n mov w6, #3\n scvtf h3, w6\n fmov %w3, s3\n"
                     : "=&r"(i), "=&r"(f), "=&r"(h), "=&r"(hi)
                     : "r"(0x3fc00000u), "r"(0x3f804400u) // 1.5f; 4.0 as f16 under an upper half that makes it about 1 as f32
                     : "v0", "v1", "v2", "v3", "x6");
    if (i != 384 || f != 0x40000000u || h != 4 || hi != 0x4200)
        bad++, printf("fixed point and half precision: %u %08x %u %04x, not 384 40000000 4 4200\n", i, f, h, hi);
}

// Fraction bits, against the definition: translated code applies them in both runs above. -1, 0, a tie at 2^-31 and the all-ones that round up to a power of two.
static void convert_scaled(void) {
    uint64_t a, b, c, d, e, f, g;
    __asm__ volatile("fdiv s3, s3, s3\n mov x6, #-1\n scvtf s0, x6, #64\n fmov %x0, d0\n ucvtf s0, w6, #32\n fmov %x1, d0\n scvtf d0, w6, #32\n fmov %x2, d0\n ucvtf d0, x6, #1\n fmov %x3, d0\n"
                     "scvtf d0, xzr, #7\n fmov %x4, d0\n mov w6, #0x3000000\n add w6, w6, #2\n scvtf s0, w6, #31\n fmov %x5, d0\n ucvtf s0, wzr, #5\n fmov %x6, d0\n"
                     : "=&r"(a), "=&r"(b), "=&r"(c), "=&r"(d), "=&r"(e), "=&r"(f), "=&r"(g)
                     :
                     : "v0", "v3", "x6");
    if (a != 0x9f800000u || b != 0x3f800000u || c != 0xbdf0000000000000ull || d != 0x43e0000000000000ull || e != 0 || f != 0x3cc00000u || g != 0)
        bad++, printf("fraction bits: %llx %llx %llx %llx %llx %llx %llx\n", (unsigned long long)a, (unsigned long long)b, (unsigned long long)c, (unsigned long long)d, (unsigned long long)e,
                      (unsigned long long)f, (unsigned long long)g);
}

// Vector f32 operations: each lane of a and b a source, the whole destination register compared; the destination is v2, a or b.
struct vres {
    uint32_t l[4];
    uint64_t fpsr;
};
#define VRUN(prime, insn)                                                                              \
    __asm__ volatile("msr fpsr, xzr\n ldr q0, [%1]\n ldr q1, [%2]\n movi v2.16b, #0x55\n"             \
                     "fmov s3, #1.0\n fmov s4, #3.0\n msr fpcr, %4\n isb\n" prime insn                 \
                     "\n mrs %0, fpsr\n msr fpcr, xzr\n isb\n str q7, [%3]\n"                          \
                     : "=&r"(r.fpsr)                                                                   \
                     : "r"(a), "r"(b), "r"(r.l), "r"(fpcr)                                             \
                     : "v0", "v1", "v2", "v3", "v4", "v7", "memory")
#define VOP1(name, insn, d)                                                              \
    static struct vres name(const uint32_t *a, const uint32_t *b, uint64_t fpcr, int primed) { \
        struct vres r;                                                                   \
        if (primed)                                                                      \
            VRUN("fdiv s3, s3, s4\n", insn "\n mov v7.16b, " d ".16b");                  \
        else                                                                             \
            VRUN("", insn "\n mov v7.16b, " d ".16b");                                   \
        r.fpsr &= FLAGS;                                                                 \
        return r;                                                                        \
    }
#define VOP(name, mnem, ar, src)                                  \
    VOP1(name##_d, mnem " v2." ar ", v0." ar ", v1." src, "v2")   \
    VOP1(name##_n, mnem " v0." ar ", v0." ar ", v1." src, "v0")   \
    VOP1(name##_m, mnem " v1." ar ", v0." ar ", v1." src, "v1")
#define VOPS_AR(q, ar)                                                                                          \
    VOP(vadd##q, "fadd", ar, ar) VOP(vsub##q, "fsub", ar, ar) VOP(vmul##q, "fmul", ar, ar) VOP(vmule##q, "fmul", ar, "s[2]") \
    VOP(vmax##q, "fmax", ar, ar) VOP(vmin##q, "fmin", ar, ar) VOP(vmaxnm##q, "fmaxnm", ar, ar) VOP(vminnm##q, "fminnm", ar, ar) \
    VOP(vmaxp##q, "fmaxp", ar, ar) VOP(vminp##q, "fminp", ar, ar) VOP(vmaxnmp##q, "fmaxnmp", ar, ar) VOP(vminnmp##q, "fminnmp", ar, ar) \
    VOP(vcmeq##q, "fcmeq", ar, ar) VOP(vcmge##q, "fcmge", ar, ar) VOP(vcmgt##q, "fcmgt", ar, ar)
VOPS_AR(4, "4s")
VOPS_AR(2, "2s")
// One source, a: the destination is v2 or a.
#define VCV(name, mnem, dar, sar)                        \
    VOP1(name##_d, mnem " v2." dar ", v0." sar, "v2")    \
    VOP1(name##_n, mnem " v0." dar ", v0." sar, "v0")
VCV(scvtf4, "scvtf", "4s", "4s")
VCV(ucvtf4, "ucvtf", "4s", "4s")
VCV(scvtf2, "scvtf", "2s", "2s")
VCV(ucvtf2, "ucvtf", "2s", "2s")
VCV(scvtfd, "scvtf", "2d", "2d")
VCV(ucvtfd, "ucvtf", "2d", "2d")
VCV(fcvtn, "fcvtn", "2s", "2d")
VCV(fcvtn2, "fcvtn2", "4s", "2d")
VCV(fcvtl, "fcvtl", "2d", "2s")
VCV(fcvtl2, "fcvtl2", "2d", "4s")

typedef struct {
    const char *name;
    struct vres (*run[3])(const uint32_t *, const uint32_t *, uint64_t, int);
} VOps;
#define VE(f) {#f, {f##_d, f##_n, f##_m}}
#define VE_AR(q) VE(vadd##q), VE(vsub##q), VE(vmul##q), VE(vmule##q), VE(vmax##q), VE(vmin##q), VE(vmaxnm##q), VE(vminnm##q), VE(vmaxp##q), VE(vminp##q), VE(vmaxnmp##q), VE(vminnmp##q), VE(vcmeq##q), VE(vcmge##q), VE(vcmgt##q)
static const VOps VOPS[] = {VE_AR(4), VE_AR(2)};

static void checkv(const VOps *o, unsigned dst, const uint32_t *a, const uint32_t *b, uint64_t fpcr) {
    struct vres want = o->run[dst](a, b, fpcr, 0), got = o->run[dst](a, b, fpcr, 1);
    if (!memcmp(got.l, want.l, sizeof got.l) && got.fpsr == (want.fpsr | IXC))
        return;
    if (bad++ < 8)
        printf("%s dst %u a %08x %08x %08x %08x b %08x %08x %08x %08x fpcr %llx: %08x %08x %08x %08x flags %llx, helper %08x %08x %08x %08x flags %llx\n", o->name, dst, a[0], a[1], a[2], a[3],
               b[0], b[1], b[2], b[3], (unsigned long long)fpcr, got.l[0], got.l[1], got.l[2], got.l[3], (unsigned long long)got.fpsr, want.l[0], want.l[1], want.l[2], want.l[3],
               (unsigned long long)want.fpsr);
}

#define VU(f, src) {{#f, {f##_d, f##_n, f##_d}}, src}
static const struct {
    VOps op;
    int src;
} VCVTS[] = {VU(scvtf4, INT), VU(ucvtf4, INT), VU(scvtf2, INT), VU(ucvtf2, INT), VU(scvtfd, INT), VU(ucvtfd, INT), VU(fcvtn, F64), VU(fcvtn2, F64), VU(fcvtl, F32), VU(fcvtl2, F32)};

// Plain lanes: no sum, difference, product or extremum of them needs a special rule.
static void plain_lanes(uint32_t *a, uint32_t *b) {
    for (int i = 0; i < 4; i++) {
        a[i] = 0x3f8ccccd + (uint32_t)(rnd() & 0x3fffff);
        b[i] = 0x40200001 + (uint32_t)(rnd() & 0x3fffff);
    }
}

// One special pair of operands among plain lanes, at each lane in the plain mode (by element, lane 2 of b reaches every lane), then random registers.
static unsigned vectors(const uint64_t *mode, unsigned modes) {
    unsigned n = 0;
    uint32_t a[4], b[4];
    for (unsigned o = 0; o < LEN(VOPS); o++) {
        for (unsigned m = 0; m < modes; m++)
            for (unsigned i = 0; i < N_EDGE * N_EDGE * 4; i++)
                for (unsigned l = 0; l < (m ? 1 : 4); l++, n++) {
                    unsigned lane = m ? (i + i / 7) & 3 : l;
                    plain_lanes(a, b);
                    a[lane] = EDGE[i / 4 / N_EDGE] | (i & 1) << 31;
                    b[lane] = EDGE[i / 4 % N_EDGE] | (i & 2) << 30;
                    checkv(&VOPS[o], (i / 3 + l) % 3, a, b, mode[m]);
                }
        for (unsigned i = 0; i < 4000; i++, n++) {
            for (unsigned l = 0; l < 4; l++) {
                a[l] = (uint32_t)rnd();
                b[l] = i & 1 ? aim(strstr(VOPS[o].name, "mul") ? 0 : 2, a[l], (uint32_t)rnd()) : (uint32_t)rnd();
                if ((i & 2) && l != (i >> 2 & 3)) // one wild lane among plain ones
                    a[l] = 0x3fc00000 + (a[l] & 0xfffff), b[l] = 0x40400000 + (b[l] & 0xfffff);
            }
            checkv(&VOPS[o], i % 3, a, b, i & 4 ? mode[rnd() % modes] : 0);
        }
    }
    return n;
}

// A source register with every lane a plain value of its kind: for INT any bits, for the floats 1 to 2.
static void plain_source(int src, uint32_t *a) {
    for (int i = 0; i < 4; i++)
        a[i] = src == INT ? (uint32_t)rnd() : 0x3f800000 + (uint32_t)(rnd() & 0x7fffff);
    if (src == F64)
        a[1] = 0x3ff00000 + (uint32_t)(rnd() & 0xfffff), a[3] = 0x3ff00000 + (uint32_t)(rnd() & 0xfffff);
}

// One edge value of the source kind at each element among plain ones, in every mode, then elements near the boundaries.
static unsigned conversions(const uint64_t *mode, unsigned modes) {
    unsigned n = 0;
    uint32_t a[4], b[4] = {0};
    for (unsigned o = 0; o < LEN(VCVTS); o++) {
        int src = VCVTS[o].src;
        // two 64-bit elements or four 32-bit ones
        int wide = src == F64 || !strncmp(VCVTS[o].op.name + 1, "cvtfd", 5);
        uint64_t v;
        for (unsigned m = 0; m < modes; m++)
            for (unsigned i = 0; edge(src, i, &v); i++)
                for (int l = 0; l < (wide ? 2 : 4); l++, n++) {
                    plain_source(src, a);
                    memcpy(a + l * (wide ? 2 : 1), &v, wide ? 8 : 4);
                    checkv(&VCVTS[o].op, i & 1, a, b, mode[m]);
                }
        for (unsigned i = 0; i < 4000; i++, n++) {
            for (int l = 0; l < (wide ? 2 : 4); l++) {
                v = i & 1 ? near_edge(src) : rnd();
                memcpy(a + l * (wide ? 2 : 1), &v, wide ? 8 : 4);
            }
            checkv(&VCVTS[o].op, i >> 1 & 1, a, b, i & 4 ? mode[rnd() % modes] : 0);
        }
    }
    return n;
}

// Around a vector op in one block: an FPSR clear, a destination nothing reads, and lanes of the destination read before and after.
static void vectors_midblock(void) {
    uint64_t f;
    __asm__ volatile("dup v0.4s, %w1\n fmul v1.4s, v0.4s, v0.4s\n fmul v1.4s, v0.4s, v0.4s\n msr fpsr, xzr\n fmul v1.4s, v0.4s, v0.4s\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x3eaaaaab) : "v0", "v1");
    if ((f & FLAGS) != IXC)
        bad++, printf("inexact vector operation after a mid-block FPSR clear: flags %llx\n", (unsigned long long)f);
    __asm__ volatile("msr fpsr, xzr\n dup v0.4s, %w1\n movi v1.4s, #0\n fmul v2.4s, v0.4s, v1.4s\n movi v2.4s, #0\n mrs %0, fpsr\n" : "=&r"(f) : "r"(0x7f800000) : "v0", "v1", "v2");
    if ((f & FLAGS) != IOC)
        bad++, printf("inf * 0 in an unread vector: flags %llx\n", (unsigned long long)f);
    uint64_t before, after, high; // 64-bit reads: TCG keeps copies of these
    __asm__ volatile("fmov s3, #1.0\n fmov s4, #3.0\n fdiv s3, s3, s4\n fmov v0.4s, #2.0\n movi v2.4s, #1\n fmov %0, d2\n mov %2, v2.d[1]\n fmul v2.2s, v0.2s, v0.2s\n fmov %1, d2\n mov %2, v2.d[1]\n"
                     : "=&r"(before), "=&r"(after), "=&r"(high)
                     :
                     : "v0", "v2", "v3", "v4");
    if (before != 0x100000001ull || after != 0x4080000040800000ull || high != 0)
        bad++, printf("lanes read around a vector operation: %llx %llx %llx, not 100000001 4080000040800000 0\n", (unsigned long long)before, (unsigned long long)after, (unsigned long long)high);
}

static int plain(void) {
    uint32_t x = 0x3f8ccccd, out = 0; // 1.1
    (void)op_mul(x, x, 0, 1);         // sets inexact
    for (int i = 0; i < 1000; i++) {
        uint32_t b = 0x3f000000 + (uint32_t)(rnd() & 0x00ffffff);
        // 0 * finite and x - x too: neither needs the helper
        __asm__ volatile("fmov s0, %w1\n fmov s1, %w2\n movi v3.2s, #0\n fmul s2, s0, s1\n fmul s3, s3, s1\n fadd s2, s2, s1\n fsub s2, s2, s0\n fsub s3, s1, s1\n fmov %w0, s2\n" : "=r"(out) : "r"(x), "r"(b) : "v0", "v1", "v2", "v3");
    }
    // conversions and compares that need no helper: zero from a positive input to unsigned and from f64 zero included
    for (int i = 0; i < 1000; i++) {
        uint32_t b = 0x3f000000 + (uint32_t)(rnd() & 0x00ffffff);
        uint64_t r;
        __asm__ volatile("fmov s0, %w1\n fcvtzs w6, s0\n fcvtas x6, s0\n fcvtzu w6, s0\n fcvtms x6, s0\n scvtf s2, w6\n ucvtf s2, x6\n fcmp s0, s2\n fccmpe s0, s0, #0, ne\n"
                         "scvtf d4, w6\n ucvtf d4, x6\n scvtf d4, w6, #12\n scvtf s4, x6, #12\n"
                         "fcvt d2, s0\n fcvt s3, d2\n fcvtps w6, d2\n fmov d2, xzr\n fcvt s3, d2\n fmov s0, #0.25\n fcvtzu w6, s0\n fcvtzu x6, d2\n mov %0, x6\n"
                         : "=r"(r) : "r"(b) : "v0", "v2", "v3", "v4", "x6", "cc");
        out += (uint32_t)r;
    }
    // vectors, zero lanes of a zero operand included
    uint32_t a[4], b[4];
    for (int i = 0; i < 1000; i++) {
        plain_lanes(a, b);
        if (i & 1)
            a[i >> 1 & 3] = 0, b[i >> 3 & 3] = 0x80000000;
        for (unsigned o = 0; o < LEN(VOPS); o++)
            out += VOPS[o].run[i % 3](a, b, 0, 1).l[0];
        for (unsigned o = 0; o < LEN(VCVTS); o++) {
            uint32_t c[4];
            plain_source(VCVTS[o].src, c);
            out += VCVTS[o].op.run[i & 1](c, b, 0, 1).l[0];
        }
    }
    printf("fp2 plain %08x\n", out);
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "plain"))
        return plain();
    static const uint64_t MODE[] = {0, RMODE(1), RMODE(2), RMODE(3), FZ, DN, FZ | DN};
    unsigned n = 0;
    for (unsigned op = 0; op < N_OPS; op++) {
        for (unsigned m = 0; m < sizeof MODE / sizeof *MODE; m++)
            for (unsigned i = 0; i < N_EDGE * N_EDGE * 4; i++, n++)
                check(op, EDGE[i / 4 / N_EDGE] | (i & 1) << 31, EDGE[i / 4 % N_EDGE] | (i & 2) << 30, MODE[m]);
        for (unsigned i = 0; i < 20000; i++, n++) {
            uint32_t a = (uint32_t)rnd(), b = (uint32_t)rnd();
            check(op, a, i & 1 ? aim(op, a, b) : b, 0);
        }
    }
    n += convert(MODE, LEN(MODE));
    n += vectors(MODE, LEN(MODE));
    n += conversions(MODE, LEN(MODE));
    convert_scaled();
    vectors_midblock();
    convert_midblock();
    convert_fixed_and_half();
    uint64_t f = cleared_midblock();
    if (f != IXC)
        bad++, printf("inexact operation after a mid-block FPSR clear: flags %lx\n", f);
    f = dead_result();
    if (f != IOC)
        bad++, printf("inf * 0 with an unread result: flags %lx\n", f);
    printf("fp2 %s, %u cases, %u wrong\n", bad ? "wrong" : "ok", n, bad);
    return bad != 0;
}
