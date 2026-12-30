// SPDX-License-Identifier: AGPL-3.0-or-later
// Computed values of AArch64 instructions (`xtask test qemu`, qemu_gate.rs `a64int`).
// One source, two programs: built for aarch64 it runs each case's instruction words; built for the build machine it interprets the same words with the model (a64int_model.h, from the Arm ARM's pseudocode). Both make the same cases, so equal digests = equal results.
// usage: a64int            one line per row: name, cases, digest of every result register, NZCV, condition and memory
//        a64int mt [...]    guest side: the same with an idle thread started first, so that the atomic forms run
//        a64int dump ROW   every case of ROW in full, for the first difference
//        a64int words      model side: every instruction word a row runs, for the coverage check against a64.decode
//        a64int selftest   model side: the model against published vectors and compiler builtins
// Code and data sit at fixed addresses, so pc-relative results and link registers are the same numbers on both sides.
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef __aarch64__
#include <pthread.h>
#include <unistd.h>
#endif

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;

#define CODE_AT 0x1000000000ull
#define CODE_SIZE (128u << 20)
#define MEM_AT 0x1010000000ull
#define MEM_WORDS 32

struct state {
    u64 x[8];
    u64 lr, sp, nzcv;
    u64 cond; // bit 13 - c: condition c held after the case
    u64 v[4][2];
};

enum {
    MIX = 1 << 0,      // integer row: also run with constant operands and inside random blocks
    CSSC = 1u << 25,   // needs FEAT_CSSC, newer than the rest: `absent` without it, never in a block
    SF_SA = 1 << 1,    // 32-bit form: shift amount [15:10] < 32
    NO_ROR = 1 << 2,   // shift type 3 reserved
    EXT_SA = 1 << 3,   // extend shift [12:10] <= 4
    BITF = 1 << 4,     // N [22] = sf; 32-bit form: immr, imms < 32
    LOGIC = 1 << 5,    // valid DecodeBitMasks input
    HW32 = 1 << 6,     // 32-bit form: hw < 2
    MEM = 1 << 7,      // memory row: buffer filled before and compared after
    A_S9 = 1 << 8,     // address = base + simm9 [20:12]; index mode [11:10], 1 = post
    A_U12 = 1 << 9,    // base + imm12 * size
    A_S7 = 1 << 10,    // base + simm7 [21:15] * size; mode [24:23], 1 = post
    A_REG = 1 << 11,   // base + extended x2
    ALIGN = 1 << 12,   // 16-byte aligned address
    LDST = 1 << 13,    // size/opc table of integer loads and stores
    LDST_V = 1 << 14,  // size/opc table of FP/SIMD ones
    PAIR = 1 << 15,    // opc table of LDP/STP
    EXCL = 1 << 16,    // store exclusive: run after a load exclusive, after CLREX, after both
    BRANCH = 1 << 17,  // taken and not taken leave different markers
    BRREG = 1 << 18,   // branch to a register
    LITERAL = 1 << 19, // literal pool beside the instruction
    PAC = 1 << 20,     // sign, then authenticate or strip: the round trip
    ONE_TAG = 1 << 21, // x2 excludes all tags but one, or all
    UNPRIV_NO = 1 << 23, // no index mode 2
    REV_X = 1 << 22,   // rev64 has no 32-bit form
    ZERO_RN = 1 << 24, // bit 13 set: rn = 31
};

struct row {
    const char *name;
    u32 base;
    // tokens: <kind><lsb>; d n m a = general registers x0..x3 (std shape) or any of x0..x3, 31; v = v0..v3; t k p s = data, data but not 31, second data, status / compare; b = base (x1 or sp), B = x1; u = t or the base; o = x2; e / f = even pairs; *lsb.width = every value, *lsb.width<n = those below n; ?lsb.width = edge and random values
    const char *fields;
    unsigned reps, inputs; // stubs per combination of the * fields, inputs per stub
    u32 flags;
#ifndef __aarch64__
    void (*model)(u32);
#endif
};

#define BR_X17 0xd61f0220u // br x17: ends every stub
#define STUB_MAX 40

// splitmix64
static u64 seed;
static u64 rnd(void) {
    u64 z = seed += 0x9e3779b97f4a7c15ull;
    z = (z ^ z >> 30) * 0xbf58476d1ce4e5b9ull;
    z = (z ^ z >> 27) * 0x94d049bb133111ebull;
    return z ^ z >> 31;
}

static const u64 edges[16] = {
    0, 1, 2, ~0ull, ~1ull, 1ull << 63, ~0ull >> 1, 0x5555555555555555ull, 0xaaaaaaaaaaaaaaaaull,
    0x7fffffff, 0x80000000, 0xffffffff, 0x100000000ull, 0xffffffff80000000ull, 0x7fffffff80000000ull, 63,
};

static u64 value(void) {
    u64 r = rnd();
    switch (r & 7) {
    case 0: case 1: case 2: case 3: return edges[r >> 8 & 15];
    case 4: return rnd() >> (r >> 8 & 63);          // short
    case 5: return (u64)((s64)rnd() >> (r >> 8 & 63)); // sign-extended short
    default: return rnd();
    }
}

static u32 bits(u32 w, unsigned lsb, unsigned width) { return w >> lsb & ((1u << width) - 1); }

// Completes an encoding; 0 = not a defined one (it would trap).
static int fix(u32 flags, u32 *w) {
    u32 i = *w, sf = i >> 31;
    if ((flags & SF_SA) && !sf && bits(i, 15, 1)) return 0;
    if ((flags & NO_ROR) && bits(i, 22, 2) == 3) return 0;
    if ((flags & EXT_SA) && bits(i, 10, 3) > 4) return 0;
    if ((flags & HW32) && !sf && bits(i, 22, 1)) return 0;
    if (flags & BITF) {
        // extr has rm where the bit-field forms have immr
        if (!sf && (bits(i, 15, 1) || (!bits(i, 23, 1) && bits(i, 21, 1)))) return 0;
        *w = i | sf << 22;
    }
    if (flags & LOGIC) {
        u32 n = bits(i, 22, 1), s = bits(i, 10, 6), r = bits(i, 16, 6), len = 6;
        if (n && !sf) return 0;
        if (!n) for (len = 5; len && !(~s >> len & 1); len--) {}
        if (len < 1 || (s & ((1u << len) - 1)) == (1u << len) - 1) return 0;
        if (r >> len) return 0; // same instruction as with those bits clear
    }
    if ((flags & REV_X) && !sf && bits(i, 10, 2) == 3) return 0;
    u32 size = i >> 30, opc = bits(i, 22, 2);
    if ((flags & LDST) && ((opc == 2 && size == 3) || (opc == 3 && size >= 2))) return 0;
    if ((flags & LDST_V) && opc >= 2 && size) return 0;
    if ((flags & UNPRIV_NO) && bits(i, 10, 2) == 2) return 0;
    if ((flags & A_REG) && !bits(i, 14, 1)) return 0;
    if (flags & PAIR) {
        if (size == 3) return 0;
        if (size == 1 && !bits(i, 26, 1) && (!bits(i, 22, 1) || !bits(i, 23, 2))) return 0;
    }
    if ((flags & LITERAL) && size == 3) return 0;
    if ((flags & ZERO_RN) && bits(i, 13, 1)) *w = i | 31u << 5;
    return 1;
}

#ifdef __aarch64__
#define M(f)
#else
#define M(f) , f
#include "a64int_model.h"
#endif

#define RRR "d0 n5 m16 *31.1"
static const struct row rows[] = {
    // data processing, immediate
    {"adr", 0x10000000, "d0 ?5.19 *29.2", 128, 1, MIX M(m_adr)},
    {"adrp", 0x90000000, "d0 ?5.19 *29.2", 128, 1, MIX M(m_adr)},
    {"addsub_imm", 0x11000000, "d0 n5 ?10.12 *22.1 *29.3", 24, 48, MIX M(m_addsub_imm)},
    {"addg", 0x91800000, "d0 n5 ?10.4 ?16.6", 128, 32, MIX M(m_addg)},
    {"subg", 0xd1800000, "d0 n5 ?10.4 ?16.6", 128, 32, MIX M(m_addg)},
    {"logic_imm", 0x12000000, "d0 n5 *10.6 *16.6 *22.1 *29.3", 1, 2, MIX | LOGIC M(m_logic_imm)},
    {"movn", 0x12800000, "d0 ?5.16 *21.2 *31.1", 64, 2, MIX | HW32 M(m_movw)},
    {"movz", 0x52800000, "d0 ?5.16 *21.2 *31.1", 64, 2, MIX | HW32 M(m_movw)},
    {"movk", 0x72800000, "d0 ?5.16 *21.2 *31.1", 64, 8, MIX | HW32 M(m_movw)},
    {"minmax_imm", 0x11c00000, "d0 n5 ?10.8 *18.2 *31.1", 32, 32, MIX | CSSC M(m_minmax_imm)},
    {"sbfm", 0x13000000, "d0 n5 *10.6 *16.6 *31.1", 1, 6, MIX | BITF M(m_bitfield)},
    {"bfm", 0x33000000, "d0 n5 *10.6 *16.6 *31.1", 1, 6, MIX | BITF M(m_bitfield)},
    {"ubfm", 0x53000000, "d0 n5 *10.6 *16.6 *31.1", 1, 6, MIX | BITF M(m_bitfield)},
    {"extr", 0x13800000, "d0 n5 m16 *10.6 *31.1", 6, 32, MIX | BITF M(m_extr)},
    // data processing, register
    {"udiv", 0x1ac00800, RRR, 12, 320, MIX M(m_div)},
    {"sdiv", 0x1ac00c00, RRR, 12, 320, MIX M(m_div)},
    {"shiftv", 0x1ac02000, "d0 n5 m16 *10.2 *31.1", 8, 400, MIX M(m_shiftv)},
    {"crc32", 0x1ac04000, "d0 n5 m16 *10.2<3 *12.1", 12, 256, MIX M(m_crc32)},
    {"crc32x", 0x9ac04c00, "d0 n5 m16 *12.1", 12, 256, MIX M(m_crc32)},
    {"subp", 0x9ac00000, "d0 n5 m16 *29.1", 12, 256, MIX M(m_subp)},
    {"irg", 0x9ac01000, "d0 n5 o16", 24, 64, ONE_TAG M(m_irg)},
    {"gmi", 0x9ac01400, "d0 n5 m16", 24, 64, MIX M(m_gmi)},
    {"minmax", 0x1ac06000, "d0 n5 m16 *10.2 *31.1", 8, 256, MIX | CSSC M(m_minmax)},
    {"rev", 0x5ac00000, "d0 n5 *10.2 *31.1", 16, 64, MIX | REV_X M(m_rev)},
    {"clz_cls", 0x5ac01000, "d0 n5 *10.1 *31.1", 16, 96, MIX M(m_count)},
    {"ctz_cnt", 0x5ac01800, "d0 n5 *10.1 *31.1", 16, 96, MIX | CSSC M(m_count)},
    {"abs", 0x5ac02000, "d0 n5 *31.1", 16, 64, MIX | CSSC M(m_abs)},
    {"pac", 0xdac10000, "k0 b5 *10.2 *13.1", 16, 8, PAC | ZERO_RN M(m_pac)},
    {"xpac", 0xdac143e0, "k0 *10.1", 16, 8, PAC M(m_pac)},
    {"logic_reg", 0x0a000000, "d0 n5 m16 *10.6 *21.3 *29.3", 1, 12, MIX | SF_SA M(m_logic_reg)},
    {"addsub_reg", 0x0b000000, "d0 n5 m16 *10.6 *22.2 *29.3", 1, 32, MIX | SF_SA | NO_ROR M(m_addsub_reg)},
    {"addsub_ext", 0x0b200000, "d0 n5 m16 *10.3 *13.3 *29.3", 4, 24, MIX | EXT_SA M(m_addsub_ext)},
    {"addsub_carry", 0x1a000000, "d0 n5 m16 *29.3", 8, 512, MIX M(m_adc)},
    {"rmif", 0xba000400, "n5 *0.4 *15.6", 2, 8, MIX M(m_rmif)},
    {"setf", 0x3a00080d, "n5 *14.1", 16, 64, MIX M(m_setf)},
    {"ccmp", 0x3a400000, "n5 m16 ?0.4 *12.4 *30.2", 4, 48, MIX M(m_ccmp)},
    {"ccmp_imm", 0x3a400800, "n5 ?16.5 ?0.4 *12.4 *30.2", 8, 32, MIX M(m_ccmp)},
    {"csel", 0x1a800000, "d0 n5 m16 *10.1 *12.4 *30.2", 4, 48, MIX M(m_csel)},
    {"madd", 0x1b000000, "d0 n5 m16 a10 *15.1 *31.1", 12, 320, MIX M(m_madd)},
    {"maddl", 0x9b200000, "d0 n5 m16 a10 *15.1 *23.1", 12, 320, MIX M(m_maddl)},
    {"mulh", 0x9b407c00, "d0 n5 m16 *23.1", 16, 400, MIX M(m_mulh)},
    // branches and PSTATE: value, link register and which way
    {"b", 0x14000000, "*31.1", 4, 1, BRANCH M(m_b)},
    {"cbz", 0x34000000, "n0 *24.1 *31.1", 8, 48, BRANCH M(m_cbz)},
    {"tbz", 0x36000000, "n0 *19.5 *24.1 *31.1", 2, 12, BRANCH M(m_tbz)},
    {"b_cond", 0x54000000, "*0.4", 2, 32, BRANCH M(m_bcond)},
    {"br", 0xd61f0080, "*21.2<3", 2, 1, BRREG M(m_br)},
    {"flagm", 0xd500401f, "*5.2<3", 1, 64, 0 M(m_flagm)},
    // loads and stores
    {"ldst_imm", 0x38000000, "t0 b5 *10.2 ?12.9 *22.2 *30.2", 8, 6, MEM | A_S9 | LDST M(m_ldst)},
    {"ldst_uimm", 0x39000000, "u0 b5 ?10.12 *22.2 *30.2", 24, 6, MEM | A_U12 | LDST M(m_ldst)},
    {"ldst_reg", 0x38200800, "t0 b5 *12.4 o16 *22.2 *30.2", 4, 8, MEM | A_REG | LDST M(m_ldst)},
    {"ldstp", 0x28000000, "t0 b5 p10 ?15.7 *22.3 *30.2", 12, 6, MEM | A_S7 | PAIR M(m_ldstp)},
    {"ldst_v_imm", 0x3c000000, "v0 b5 *10.2 ?12.9 *22.2 *30.2", 8, 6, MEM | A_S9 | LDST_V | UNPRIV_NO M(m_ldst)},
    {"ldst_v_uimm", 0x3d000000, "v0 b5 ?10.12 *22.2 *30.2", 24, 6, MEM | A_U12 | LDST_V M(m_ldst)},
    {"ldst_v_reg", 0x3c200800, "v0 b5 *12.4 o16 *22.2 *30.2", 4, 8, MEM | A_REG | LDST_V M(m_ldst)},
    {"ldstp_v", 0x2c000000, "v0 b5 w10 ?15.7 *22.3 *30.2", 12, 6, MEM | A_S7 | PAIR M(m_ldstp)},
    {"ld_lit", 0x18000000, "t0 *30.2", 24, 1, LITERAL M(m_ldlit)},
    {"ld_lit_v", 0x1c000000, "v0 *30.2", 24, 1, LITERAL M(m_ldlit)},
    {"ldxr", 0x085f7c00, "t0 b5 *15.1 *30.2", 8, 6, MEM | ALIGN M(m_excl)},
    {"stxr", 0x08007c00, "t0 b5 *15.1 s16 *30.2", 12, 6, MEM | ALIGN | EXCL M(m_excl)},
    {"ldxp", 0x887f0000, "t0 b5 p10 *15.1 *30.1", 8, 6, MEM | ALIGN M(m_excl)},
    {"stxp", 0x88200000, "t0 b5 p10 *15.1 s16 *30.1", 12, 6, MEM | ALIGN | EXCL M(m_excl)},
    {"ldar_stlr", 0x089f7c00, "t0 b5 *15.1 *22.1 *30.2", 8, 6, MEM | ALIGN M(m_ldar)},
    {"cas", 0x08a07c00, "t0 b5 *15.1 s16 *22.1 *30.2", 6, 32, MEM | ALIGN M(m_cas)},
    {"casp", 0x08207c00, "f0 b5 *15.1 e16 *22.1 *30.1", 6, 32, MEM | ALIGN M(m_casp)},
    {"lse", 0x38200000, "t0 b5 *12.4<9 s16 *22.2 *30.2", 2, 16, MEM | ALIGN M(m_lse)},
    {"ldapr", 0x38bfc000, "t0 b5 *30.2", 8, 8, MEM | ALIGN M(m_ldapr)},
    {"ldapr_stlr_imm", 0x19000000, "t0 B5 ?12.9 *22.2 *30.2", 12, 6, MEM | A_S9 | ALIGN | LDST M(m_ldst)},
    // cryptographic
    {"aes", 0x4e284800, "v0 v5 *12.2", 12, 64, 0 M(m_aes)},
    {"sha_3reg", 0x5e000000, "v0 v5 v16 *12.3<7", 12, 48, 0 M(m_sha3reg)},
    {"sha_2reg", 0x5e280800, "v0 v5 *12.2<3", 12, 48, 0 M(m_sha2reg)},
    {"sha512_3reg", 0xce608000, "v0 v5 v16 *10.2", 12, 48, 0 M(m_sha512)},
    {"sha512su0", 0xcec08000, "v0 v5", 12, 48, 0 M(m_sha512su0)},
    {"sha3_4reg", 0xce000000, "v0 v5 v10 v16 *21.1", 12, 48, 0 M(m_sha3_4)},
    {"xar", 0xce800000, "v0 v5 *10.6 v16", 2, 12, 0 M(m_xar)},
    {"sm3_4reg", 0xce400000, "v0 v5 v10 v16", 12, 48, 0 M(m_sm3ss1)},
    {"sm3_imm2", 0xce408000, "v0 v5 *10.4 v16", 4, 48, 0 M(m_sm3tt)},
    {"sm3_3reg", 0xce60c000, "v0 v5 *10.1 v16", 12, 48, 0 M(m_sm3part)},
    {"sm4ekey", 0xce60c800, "v0 v5 v16", 12, 48, 0 M(m_sm4)},
    {"sm4e", 0xcec08400, "v0 v5", 12, 48, 0 M(m_sm4)},
    {"pmull_p8", 0x0e20e000, "v0 v5 v16 *30.1", 12, 64, 0 M(m_pmull)},
    {"pmull_p64", 0x0ee0e000, "v0 v5 v16 *30.1", 12, 64, 0 M(m_pmull)},
};
#define ROWS (sizeof rows / sizeof rows[0])

static u32 pick_reg(char kind, int std) {
    static const u8 any[5] = {0, 1, 2, 3, 31};
    u64 r = rnd();
    switch (kind) {
    case 'd': return std ? 0 : any[r % 5];
    case 'n': return std ? 1 : any[r % 5];
    case 'm': return std ? 2 : any[r % 5];
    case 'a': return std ? 3 : any[r % 5];
    case 't': return (const u8[]){0, 0, 5, 31}[r & 3];
    case 'k': return r & 1 ? 5 : 0; // not 31: signing xzr is dropped, authenticating it fails
    case 'p': return r & 1 ? 3 : 6;
    case 's': return r & 1 ? 4 : 7;
    case 'u': return (const u8[]){0, 1, 5, 31}[r & 3];
    case 'b': return r & 3 ? 1 : 31;
    case 'B': return 1;
    case 'o': return 2;
    case 'e': return 4;
    case 'f': return r & 1 ? 2 : 6;
    case 'v': return r & 3;
    case 'w': return 4; // second of a vector pair: the first plus one, below
    }
    abort();
}

// Word number `combo` of `row` (its * fields); a random combination when combo < 0. Returns 0 for an undefined encoding. `total` gets the number of combinations.
static int encode(const struct row *row, int combo, unsigned nth, int std, u32 *out, unsigned *total) {
    u32 w = row->base, prod = 1;
    int vstd = std, vn = 0;
    for (const char *p = row->fields; *p;) {
        char kind = *p++;
        unsigned lsb = (unsigned)strtoul(p, (char **)&p, 10), width = 0, limit;
        if (*p == '.') width = (unsigned)strtoul(p + 1, (char **)&p, 10);
        limit = 1u << (width & 31);
        if (*p == '<') limit = (unsigned)strtoul(p + 1, (char **)&p, 10);
        while (*p == ' ') p++;
        if (kind == '*') {
            u32 v = combo < 0 ? (u32)rnd() : (u32)combo / prod;
            prod *= limit;
            w |= v % limit << lsb;
        } else if (kind == '?') {
            static const u32 imm[6] = {0, ~0u, 1, 0x55555555, 0xaaaaaaaa, 0};
            u32 v = nth < 5 ? imm[nth] : nth == 5 ? 1u << (width - 1) : (u32)(rnd() >> 7);
            w |= (v & ((1u << width) - 1)) << lsb;
        } else if (kind == 'v') {
            w |= (vstd ? (u32)vn++ : pick_reg('v', 0)) << lsb;
        } else if (kind == 'w') {
            w |= ((w + 1) & 3) << lsb;
        } else {
            w |= pick_reg(kind, std) << lsb;
        }
    }
    if (total) *total = prod;
    *out = w;
    return fix(row->flags, out);
}

struct stub {
    u32 w[STUB_MAX];
    unsigned n, entry; // words; the first one run
    u32 tested;        // the word under test, for the address and for `words`
};

static u32 *code_top, *code_end;
static u64 *mem;
static int want_words;

static void put(struct stub *s, u32 w) {
    if (s->n == STUB_MAX) abort();
    s->w[s->n++] = w;
}

// x<reg> = v by movz and movk: a constant the translator sees
static void put_const(struct stub *s, u32 reg, u64 v) {
    put(s, 0xd2800000u | (u32)(v & 0xffff) << 5 | reg);
    for (u32 hw = 1; hw < 4; hw++)
        if (v >> 16 * hw & 0xffff) put(s, 0xf2800000u | hw << 21 | (u32)(v >> 16 * hw & 0xffff) << 5 | reg);
}

// The code around one word under test.
static void wrap(const struct row *row, u32 w, unsigned nth, struct stub *s) {
    memset(s, 0, sizeof *s);
    if (row->flags & BRANCH) {
        // forward (+3 words) or back (-2 words): not taken leaves x5 = 1, taken x5 = 2
        int back = nth & 1;
        u32 off = back ? (u32)-2 : 3;
        u32 top = w >> 24 & 0x7e;
        w |= top == 0x36 ? (off & 0x3fff) << 5 : top == 0x14 ? off & 0x3ffffff : (off & 0x7ffff) << 5;
        if (back) { put(s, 0x52800045); put(s, BR_X17); s->entry = 2; }
        put(s, w);
        put(s, 0x52800025);
        put(s, BR_X17);
        put(s, 0x52800045);
    } else if (row->flags & BRREG) {
        put(s, 0x10000084); // adr x4, +16
        put(s, w);
        put(s, 0x52800025);
        put(s, BR_X17);
        put(s, 0x52800045);
    } else if (row->flags & LITERAL) {
        // 16 bytes before or after; unaligned to the size is allowed
        if (nth & 1) {
            for (int i = 0; i < 6; i++) put(s, (u32)rnd());
            s->entry = 6;
            w |= ((u32)-(int)(4 + nth / 2 % 3) & 0x7ffff) << 5;
            put(s, w);
        } else {
            w |= (2 + nth / 2 % 3) << 5;
            put(s, w);
            put(s, BR_X17);
            for (int i = 0; i < 6; i++) put(s, (u32)rnd());
        }
    } else if (row->flags & EXCL) {
        u32 load = (w & ~(31u << 16) & ~31u) | 1u << 22 | 31u << 16 | 5;
        if (nth % 3 != 0) put(s, load);
        if (nth % 3 != 1) put(s, 0xd5033f5f); // clrex
        put(s, w);
    } else if (row->flags & PAC) {
        // xpac: on a plain pointer; pac: then aut with the same key (one more bit), or xpaci / xpacd
        put(s, w);
        if (!(w >> 14 & 1)) put(s, nth & 1 ? w | 1u << 12 : 0xdac143e0u | bits(w, 11, 1) << 10 | (w & 31));
    } else {
        put(s, w);
    }
    s->tested = w;
    put(s, BR_X17);
}

// Fresh input `i` of `n` for stub `s`.
static void input(const struct row *row, const struct stub *s, unsigned i, unsigned n, struct state *st) {
    for (int r = 0; r < 8; r++) st->x[r] = value();
    if (n >= 256 && i < 256) {
        st->x[1] = edges[i & 15];
        st->x[2] = edges[i >> 4];
    } else if (n >= 256 && i < 320) {
        st->x[2] = i - 256; // every shift amount
    }
    st->lr = rnd();
    st->sp = value();
    st->nzcv = (u64)((i ^ i >> 4) & 15) << 28;
    st->cond = 0;
    for (int r = 0; r < 4; r++) {
        st->v[r][0] = i & 1 ? value() : rnd();
        st->v[r][1] = i & 1 ? value() : rnd();
    }
    if (row->flags & PAC)
        for (int r = 0; r < 8; r++) st->x[r] &= 0x7fffffffffull;
    if (row->flags & ONE_TAG)
        st->x[2] = (st->x[2] & ~0xffffull) | (i & 7 ? 0xffff & ~(1u << (rnd() & 15)) : 0xffff);
    if (row->flags & MEM) {
        u32 w = s->tested, vec = bits(w, 26, 1), size = w >> 30;
        for (int k = 0; k < MEM_WORDS; k++) mem[k] = i & 1 ? value() : rnd();
        u64 at = MEM_AT + 80 + (rnd() & 63), base;
        if (row->flags & ALIGN) at &= ~15ull;
        if (vec && bits(w, 23, 1) && !(row->flags & A_S7)) size = 4;
        s64 off = 0;
        if (row->flags & A_S9) {
            off = (s64)((u64)w << 43) >> 55;
            if (!(row->flags & ALIGN) && bits(w, 10, 2) == 1) off = 0;
        }
        if (row->flags & A_U12) off = (s64)bits(w, 10, 12) << size;
        if (row->flags & A_S7) {
            off = (s64)((u64)w << 42) >> 57;
            off *= vec ? 4 << size : size == 2 ? 8 : 4;
            if (bits(w, 23, 2) == 1) off = 0;
        }
        if (row->flags & A_REG) {
            u32 opt = bits(w, 13, 3);
            s64 idx = (s64)(rnd() & 3) - (opt == 2 ? 0 : 2);
            off = bits(w, 12, 1) ? idx * (1 << size) : idx;
            // the 32-bit extends must ignore the upper half
            st->x[2] = opt & 1 ? (u64)idx : (rnd() << 32 | (u32)idx);
        }
        base = at - (u64)off;
        if (bits(w, 5, 5) == 31) st->sp = base & ~15ull;
        else st->x[1] = base;
        // compare-and-swap: half of the cases match
        if (i & 1 && (w & 0x3f000000) == 0x08000000) {
            const u8 *m = (const u8 *)mem + ((base & (row->flags & ALIGN ? ~15ull : ~0ull)) - MEM_AT);
            u64 e[2];
            memcpy(e, m, 16);
            u32 rs = bits(w, 16, 5);
            if (row->base == 0x08207c00 && size == 0) { st->x[4] = (u32)e[0]; st->x[5] = e[0] >> 32; }
            else if (row->base == 0x08207c00) { st->x[4] = e[0]; st->x[5] = e[1]; }
            else if (rs < 8) st->x[rs] = size == 3 ? e[0] : (e[0] & ((1ull << (8 << size)) - 1)) | rnd() << (8 << size);
        }
    }
}

#include <sys/mman.h>
#ifdef __aarch64__
#include <sys/auxv.h>
#include <sys/prctl.h>

// x0 = state, x1 = code: loads x0..x7, x30, sp, NZCV and v0..v3, runs the code, stores them back.
void a64int_run(struct state *st, const u32 *code);
__asm__(
    ".text\n.balign 16\n.globl a64int_run\n.type a64int_run,%function\na64int_run:\n"
    "stp x19, x20, [sp, #-32]!\n stp x29, x30, [sp, #16]\n mov x20, x0\n mov x16, x1\n mov x19, sp\n"
    "ldp q0, q1, [x20, #96]\n ldp q2, q3, [x20, #128]\n"
    "ldp x8, x9, [x20, #72]\n msr nzcv, x9\n ldr x30, [x20, #64]\n mov sp, x8\n"
    "ldp x0, x1, [x20]\n ldp x2, x3, [x20, #16]\n ldp x4, x5, [x20, #32]\n ldp x6, x7, [x20, #48]\n"
    "adr x17, 1f\n br x16\n"
    "1: stp x0, x1, [x20]\n stp x2, x3, [x20, #16]\n stp x4, x5, [x20, #32]\n stp x6, x7, [x20, #48]\n"
    "mov x8, sp\n mov sp, x19\n mrs x9, nzcv\n str x30, [x20, #64]\n stp x8, x9, [x20, #72]\n"
    "stp q0, q1, [x20, #96]\n stp q2, q3, [x20, #128]\n"
    "mov x9, #0\n"
    ".irp c, eq, ne, cs, cc, mi, pl, vs, vc, hi, ls, ge, lt, gt, le\n"
    "cset x10, \\c\n orr x9, x10, x9, lsl #1\n"
    ".endr\n"
    "str x9, [x20, #88]\n"
    "ldp x29, x30, [sp, #16]\n ldp x19, x20, [sp], #32\n ret\n"
    ".size a64int_run, .-a64int_run\n");
_Static_assert(offsetof(struct state, nzcv) == 80 && offsetof(struct state, cond) == 88 &&
               offsetof(struct state, v) == 96, "offsets in a64int_run");

static void *map_at(u64 at, size_t size, int prot) {
    void *p = mmap((void *)at, size, prot, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (p != (void *)at) { perror("a64int: mmap"); exit(2); }
    return p;
}

static void setup(void) {
    code_top = map_at(CODE_AT, CODE_SIZE, PROT_READ | PROT_WRITE | PROT_EXEC);
    mem = map_at(MEM_AT, 4096, PROT_READ | PROT_WRITE);
    // no tag excluded from what addg and subg generate; refused without FEAT_MTE, where they are not run
    prctl(PR_SET_TAGGED_ADDR_CTRL, PR_TAGGED_ADDR_ENABLE | 0xfffful << PR_MTE_TAG_SHIFT, 0, 0, 0);
}
static int have_cssc(void) { return getauxval(AT_HWCAP2) >> 34 & 1; }
static void code_ready(u32 *from, u32 *to) { __builtin___clear_cache((char *)from, (char *)to); }
static void execute(struct state *st, u32 *code) { a64int_run(st, code); }
#else
static void setup(void) {
    code_top = mmap(NULL, CODE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); // page-aligned, as the guest's
    mem = calloc(MEM_WORDS, 8);
    model_mem = (u8 *)mem;
    model_code = code_top;
    if (code_top == MAP_FAILED || !mem) abort();
}
static int have_cssc(void) { return 1; }
static void code_ready(u32 *from, u32 *to) { (void)from; (void)to; }
static void execute(struct state *st, u32 *code) { model_run(st, CODE_AT + (u64)((char *)code - (char *)model_code), rows, ROWS); }
#endif

static u64 mixin(u64 h, u64 v) {
    h = (h ^ v) * 0x9fb21c651e98df25ull;
    return h ^ h >> 29;
}

struct tally { u64 digest, cases; int dump; };

static void run_stub(const struct row *row, const struct stub *s, u32 *at, unsigned n, struct tally *t) {
    for (unsigned i = 0; i < n; i++) {
        struct state st, in;
        input(row, s, i, n, &st);
        in = st;
        execute(&st, at + s->entry);
        const u64 *out = (const u64 *)&st;
        u64 h = t->digest;
        for (size_t k = 0; k < sizeof st / 8; k++) h = mixin(h, out[k]);
        if (row->flags & MEM) for (int k = 0; k < MEM_WORDS; k++) h = mixin(h, mem[k]);
        t->digest = h;
        t->cases++;
        if (!t->dump) continue;
        printf("%llu", (unsigned long long)t->cases);
        for (unsigned k = 0; k < s->n; k++) printf("%s%08x", k == s->entry ? " >" : " ", s->w[k]);
        printf(" in");
        for (size_t k = 0; k < sizeof st / 8; k++) printf(" %llx", (unsigned long long)((const u64 *)&in)[k]);
        printf(" out");
        for (size_t k = 0; k < sizeof st / 8; k++) printf(" %llx", (unsigned long long)out[k]);
        if (row->flags & MEM) for (int k = 0; k < MEM_WORDS; k++) printf(" %llx", (unsigned long long)mem[k]);
        putchar('\n');
    }
}

// Stubs are written first, run after: a write to a page that holds translated code would throw it away.
#define STUBS_MAX 30000
static struct stub stubs[STUBS_MAX];
static u32 *placed[STUBS_MAX];
static unsigned n_stubs;

static struct stub *next_stub(void) {
    if (n_stubs == STUBS_MAX) abort();
    return &stubs[n_stubs++];
}

static void run_row(const struct row *row, const char *name, unsigned inputs, int dump) {
    struct tally t = {0, 0, dump};
    code_top = (u32 *)(((uintptr_t)code_top + 4095) & ~4095ull);
    u32 *from = code_top;
    for (unsigned k = 0; k < n_stubs; k++) {
        if (code_top + STUB_MAX > code_end) abort();
        placed[k] = code_top;
        memcpy(code_top, stubs[k].w, 4 * stubs[k].n);
        code_top += stubs[k].n;
    }
    code_ready(from, code_top);
    for (unsigned k = 0; k < n_stubs; k++) {
        // with clrex, aut* and xpac* from the rows that need them beside the tested word
        int all = (row->flags & (PAC | EXCL)) != 0;
        for (unsigned i = 0; want_words && i < (all ? stubs[k].n - 1 : 1); i++)
            printf("%08x\n", all ? stubs[k].w[i] : stubs[k].tested);
        if (!want_words) run_stub(row, &stubs[k], placed[k], inputs, &t);
    }
    if (!dump && !want_words) printf("%s %llu %016llx\n", name, (unsigned long long)t.cases, (unsigned long long)t.digest);
}

static void row_plain(const struct row *row, int dump) {
    unsigned total = 1, nth = 0;
    n_stubs = 0;
    for (unsigned c = 0; c < total; c++) {
        for (unsigned r = 0; r < row->reps; r++) {
            u32 w;
            int std = row->reps == 1 ? nth & 3 : r == 0 || rnd() & 1;
            if (!encode(row, (int)c, nth, std != 0, &w, &total)) continue;
            wrap(row, w, nth++, next_stub());
        }
    }
    run_row(row, row->name, row->inputs, dump);
}

// The same instructions with operands the translator knows: constant folding instead of generated code.
static void row_const(const struct row *row, int dump) {
    char name[40];
    snprintf(name, sizeof name, "%s/const", row->name);
    n_stubs = 0;
    while (n_stubs < 192) {
        u32 w;
        if (!encode(row, -1, 6, n_stubs % 4 != 0, &w, NULL)) continue;
        struct stub *s = next_stub();
        memset(s, 0, sizeof *s);
        u32 known = (u32)rnd() | (u32)rnd();
        for (u32 r = 0; r < 4; r++) if (known >> r & 1) put_const(s, r, value());
        put(s, w);
        put(s, BR_X17);
        s->tested = w;
    }
    run_row(row, name, 2, dump);
}

// Random blocks of the integer rows: values, flags and constants pass from instruction to instruction inside one block.
static void row_blocks(int dump) {
    static const struct row blocks = {.name = "blocks"};
    n_stubs = 0;
    while (n_stubs < 6000) {
        struct stub *s = next_stub();
        memset(s, 0, sizeof *s);
        while (s->n < 12) {
            const struct row *row = &rows[rnd() % ROWS];
            u32 w;
            if (!(row->flags & MIX) || row->flags & CSSC || !encode(row, -1, 6, 0, &w, NULL)) continue;
            if (rnd() % 6 == 0) put_const(s, (u32)rnd() & 3, value());
            put(s, w);
        }
        put(s, BR_X17);
    }
    run_row(&blocks, "blocks", 6, dump);
}

#ifdef __aarch64__
static void *idle(void *p) {
    (void)p;
    for (;;) pause();
}
#endif

int main(int argc, char **argv) {
#ifdef __aarch64__
    // "mt" ahead of the mode: with a second thread the translator emits its atomic forms
    if (argc > 1 && !strcmp(argv[1], "mt")) {
        pthread_t t;
        if (pthread_create(&t, NULL, idle, NULL)) return 2;
        argc--;
        argv++;
    }
#endif
    const char *mode = argc > 1 ? argv[1] : "", *only = argc > 2 ? argv[2] : NULL;
    int dump = !strcmp(mode, "dump");
    want_words = !strcmp(mode, "words");
    // a line per row at once: the last one names the row before a crash
    if (!*mode) setvbuf(stdout, NULL, _IOLBF, 0);
    setup();
    code_end = code_top + CODE_SIZE / 4;
#ifndef __aarch64__
    if (!strcmp(mode, "selftest")) return selftest(rows, ROWS);
#endif
    u32 *base = code_top;
    for (unsigned k = 0; k <= ROWS; k++) {
        for (int form = 0; form < 2; form++) {
            char name[40];
            if (k == ROWS ? form : form && !(rows[k].flags & MIX)) continue;
            snprintf(name, sizeof name, "%s%s", k < ROWS ? rows[k].name : "blocks", form ? "/const" : "");
            if (only && strcmp(only, name)) continue;
            if (k < ROWS && rows[k].flags & CSSC && !have_cssc()) { printf("%s absent\n", name); continue; }
            // each row has its own seed and its own megabytes, so a row alone gives the cases it has in the whole run
            seed = 2 * k + (unsigned)form;
            code_top = base + (2 * k + (unsigned)form) * (CODE_SIZE / 4 / (2 * ROWS + 2));
            if (k == ROWS) { if (!want_words) row_blocks(dump); }
            else if (form) row_const(&rows[k], dump);
            else row_plain(&rows[k], dump);
        }
    }
    return 0;
}
