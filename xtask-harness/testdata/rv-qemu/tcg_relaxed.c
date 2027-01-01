// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program for the engine's relaxed float: one line per operation, rounding mode and FZ with a hash of the result registers over ordinary operands (every value but NaN).
// The gate runs it without and with `-atl-relaxed-float`: the lines must be equal. NaN results count as one value. Estimates are checked against their bound here: Arm's are within 2^-8 of the value.

#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    uint32_t w[4];
} vec;

// v0 = a, v1 = b, v2 = c, v3 = result, preloaded with c (the accumulator of fmla, junk the scalar forms must clear).
#define OP(name, insn)                                                                             \
    static vec name(const vec *a, const vec *b, const vec *c, uint64_t fpcr) {                     \
        vec r;                                                                                     \
        __asm__ volatile("ldr q0, [%1]\n ldr q1, [%2]\n ldr q2, [%3]\n mov v3.16b, v2.16b\n"      \
                         "msr fpcr, %4\n isb\n" insn "\n msr fpcr, xzr\n isb\n str q3, [%0]\n"    \
                         : : "r"(&r), "r"(a), "r"(b), "r"(c), "r"(fpcr)                            \
                         : "v0", "v1", "v2", "v3", "x9", "cc", "memory");                          \
        return r;                                                                                  \
    }

#define THREE(m, i) OP(m##_s, i " s3, s0, s1") OP(m##_4s, i " v3.4s, v0.4s, v1.4s") OP(m##_2s, i " v3.2s, v0.2s, v1.2s")
THREE(add, "fadd")
THREE(sub, "fsub")
THREE(mul, "fmul")
THREE(divide, "fdiv")
THREE(recps, "frecps")
THREE(rsqrts, "frsqrts")
OP(sqrt_s, "fsqrt s3, s0")
OP(sqrt_4s, "fsqrt v3.4s, v0.4s")
OP(sqrt_2s, "fsqrt v3.2s, v0.2s")
OP(sqrt_self, "mov v3.16b, v0.16b\n fsqrt v3.4s, v3.4s")
OP(madd_s, "fmadd s3, s0, s1, s2")
OP(msub_s, "fmsub s3, s0, s1, s2")
OP(nmadd_s, "fnmadd s3, s0, s1, s2")
OP(nmsub_s, "fnmsub s3, s0, s1, s2")
OP(madd_self, "fmov s3, s0\n fmadd s3, s3, s3, s3")
OP(mla_4s, "fmla v3.4s, v0.4s, v1.4s")
OP(mls_4s, "fmls v3.4s, v0.4s, v1.4s")
OP(mla_2s, "fmla v3.2s, v0.2s, v1.2s")
OP(mla_elem, "fmla v3.4s, v0.4s, v1.s[2]")
OP(mls_elem, "fmls v3.4s, v0.4s, v1.s[1]")
OP(mla_elem2, "fmla v3.2s, v0.2s, v1.s[3]")
OP(mla_self, "fmla v3.4s, v3.4s, v3.s[1]")
OP(mul_elem, "fmul v3.4s, v0.4s, v1.s[3]")
OP(max_4s, "fmax v3.4s, v0.4s, v1.4s")
OP(min_4s, "fmin v3.4s, v0.4s, v1.4s")
OP(cmeq, "fcmeq v3.4s, v0.4s, v1.4s")
OP(cmge, "fcmge v3.4s, v0.4s, v1.4s")
OP(cmgt, "fcmgt v3.4s, v0.4s, v1.4s")
OP(cmp, "fcmp s0, s1\n mrs x9, nzcv\n fmov d3, x9")
OP(cvt_ds, "fcvt d3, s0")
OP(cvt_sd, "fcvt s3, d0")
OP(scvtf_s, "fmov w9, s0\n scvtf s3, w9")
OP(scvtf_4s, "scvtf v3.4s, v0.4s")
OP(ucvtf_4s, "ucvtf v3.4s, v0.4s")
OP(fcvtzs, "fcvtzs w9, s0\n fmov s3, w9")
OP(fcvtnu, "fcvtnu x9, d0\n fmov d3, x9")

typedef vec (*fn)(const vec *, const vec *, const vec *, uint64_t);
#define E(n) {#n, n}
#define E3(n) E(n##_s), E(n##_4s), E(n##_2s)
static const struct {
    const char *name;
    fn run;
} OPS[] = {
    E3(add),      E3(sub),      E3(mul),      E3(divide),    E3(recps),   E3(rsqrts),  E(sqrt_s),  E(sqrt_4s),  E(sqrt_2s),
    E(sqrt_self), E(madd_s),    E(msub_s),    E(nmadd_s),    E(nmsub_s),  E(madd_self), E(mla_4s),  E(mls_4s),   E(mla_2s),
    E(mla_elem),  E(mls_elem),  E(mla_elem2), E(mla_self),   E(mul_elem), E(max_4s),   E(min_4s),  E(cmeq),     E(cmge),
    E(cmgt),      E(cmp),       E(cvt_ds),    E(cvt_sd),     E(scvtf_s),  E(scvtf_4s), E(ucvtf_4s), E(fcvtzs),  E(fcvtnu),
};

// zeros, subnormals, the normal range, overflow edges, infinities; no NaN
static const uint32_t EDGE[] = {0,          0x80000000, 1,          0x007fffff, 0x00800000, 0x80800001, 0x00ffffff, 0x3effffff, 0x3f000000, 0x3f800000,
                                0xbf800000, 0x3f800001, 0x40000000, 0x40400000, 0x4b800000, 0x7e800000, 0x7f7fffff, 0xff7fffff, 0x7f800000, 0xff800000};
#define N_EDGE (sizeof EDGE / sizeof *EDGE)

static uint64_t seed = 88172645463325252ull;
static uint32_t rnd(void) {
    seed ^= seed << 13;
    seed ^= seed >> 7;
    return (uint32_t)((seed ^= seed << 17) >> 16);
}

static int is_nan(uint32_t x) { return (x & 0x7fffffff) > 0x7f800000; }

static uint32_t operand(void) {
    uint32_t r = rnd(), x = rnd();
    switch (r & 3) {
    case 0:
        return EDGE[x % N_EDGE];
    case 1: // any bits but NaN
        return is_nan(x) ? x & 0xff800000 : x;
    default: // exponents close enough that sums round and cancel
        return (x & 0x807fffff) | (117 + (r >> 8) % 21) << 23;
    }
}

static void canon(vec *r) {
    uint64_t d;
    memcpy(&d, r, 8);
    if ((d & 0x7fffffffffffffffull) > 0x7ff0000000000000ull) { // f64 result
        d = 0x7ff8000000000000ull;
        memcpy(r, &d, 8);
    }
    for (int i = 0; i < 4; i++)
        if (is_nan(r->w[i]))
            r->w[i] = 0x7fc00000;
}

#define CASES 3000

OP(recpe_s, "frecpe s3, s0")
OP(recpe_4s, "frecpe v3.4s, v0.4s")
OP(recpe_2s, "frecpe v3.2s, v0.2s")
OP(rsqrte_s, "frsqrte s3, s0")
OP(rsqrte_4s, "frsqrte v3.4s, v0.4s")
OP(rsqrte_2s, "frsqrte v3.2s, v0.2s")

static unsigned estimates(void) {
    static const struct {
        const char *name;
        fn run;
        int lanes, root;
    } E_OPS[] = {{"recpe_s", recpe_s, 1, 0},   {"recpe_4s", recpe_4s, 4, 0},   {"recpe_2s", recpe_2s, 2, 0},
                 {"rsqrte_s", rsqrte_s, 1, 1}, {"rsqrte_4s", rsqrte_4s, 4, 1}, {"rsqrte_2s", rsqrte_2s, 2, 1}};
    unsigned bad = 0;
    for (unsigned op = 0; op < sizeof E_OPS / sizeof *E_OPS; op++) {
        for (int k = 0; k < CASES * 4; k++) {
            vec a, r;
            for (int i = 0; i < 4; i++) // exponents 2^-100 .. 2^100: results are normal
                a.w[i] = (rnd() & 0x007fffff) | (27 + rnd() % 200) << 23 | (E_OPS[op].root ? 0 : rnd() << 31);
            r = E_OPS[op].run(&a, &a, &a, 0);
            for (int i = 0; i < 4; i++) {
                float x, y;
                memcpy(&x, &a.w[i], 4);
                memcpy(&y, &r.w[i], 4);
                // |y - v| <= v * 2^-8, with v = 1/x or 1/sqrt(x): y*x, or y*y*x, around 1
                double p = E_OPS[op].root ? (double)y * y * x : (double)y * x;
                double tol = E_OPS[op].root ? 1.0 / 127 : 1.0 / 256;
                if (i >= E_OPS[op].lanes ? r.w[i] != 0 : !(p > 1 - tol && p < 1 + tol)) {
                    if (bad++ < 8)
                        printf("%s %08x: %08x lane %d\n", E_OPS[op].name, a.w[i], r.w[i], i);
                }
            }
        }
    }
    return bad;
}

// `tcg_relaxed NAME` also prints each case of NAME, to find a differing one
int main(int argc, char **argv) {
    const char *dump = argc > 1 ? argv[1] : "";
    for (unsigned op = 0; op < sizeof OPS / sizeof *OPS; op++) {
        for (unsigned mode = 0; mode < 8; mode++) { // RMode in bits 23:22, FZ in bit 24
            uint64_t fpcr = (uint64_t)mode << 22, h = 1469598103934665603ull;
            seed = 88172645463325252ull + op;
            for (int k = 0; k < CASES; k++) {
                vec a, b, c, r;
                for (int i = 0; i < 4; i++) {
                    a.w[i] = operand();
                    b.w[i] = operand();
                    c.w[i] = operand();
                }
                r = OPS[op].run(&a, &b, &c, fpcr);
                canon(&r);
                if (!strcmp(dump, OPS[op].name))
                    printf("case %u %d: %08x %08x %08x -> %08x %08x %08x %08x\n", mode, k, a.w[0], b.w[0], c.w[0], r.w[0], r.w[1], r.w[2], r.w[3]);
                for (int i = 0; i < 4; i++)
                    h = (h ^ r.w[i]) * 1099511628211ull;
            }
            printf("%s rmode %u fz %u: %016lx\n", OPS[op].name, mode & 3, mode >> 2, h);
        }
    }
    unsigned bad = estimates();
    printf(bad ? "relaxed FAIL %u estimates out of bound\n" : "relaxed ok\n", bad);
    return bad != 0;
}
