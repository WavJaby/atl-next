// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: scalar f32 operations that the engine may translate to the host FPU, against its own softfloat helper.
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

static int plain(void) {
    uint32_t x = 0x3f8ccccd, out = 0; // 1.1
    (void)op_mul(x, x, 0, 1);         // sets inexact
    for (int i = 0; i < 1000; i++) {
        uint32_t b = 0x3f000000 + (uint32_t)(rnd() & 0x00ffffff);
        // 0 * finite and x - x too: neither needs the helper
        __asm__ volatile("fmov s0, %w1\n fmov s1, %w2\n movi v3.2s, #0\n fmul s2, s0, s1\n fmul s3, s3, s1\n fadd s2, s2, s1\n fsub s2, s2, s0\n fsub s3, s1, s1\n fmov %w0, s2\n" : "=r"(out) : "r"(x), "r"(b) : "v0", "v1", "v2", "v3");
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
    uint64_t f = cleared_midblock();
    if (f != IXC)
        bad++, printf("inexact operation after a mid-block FPSR clear: flags %lx\n", f);
    f = dead_result();
    if (f != IOC)
        bad++, printf("inf * 0 with an unread result: flags %lx\n", f);
    printf("fp2 %s, %u cases, %u wrong\n", bad ? "wrong" : "ok", n, bad);
    return bad != 0;
}
