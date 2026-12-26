// SPDX-License-Identifier: AGPL-3.0-or-later
// The model side of a64int.c: each instruction's result written from the Arm ARM's pseudocode (DDI 0487, names kept), run on the build machine.
// Nothing here comes from QEMU; `selftest` checks it against published vectors and compiler builtins, and names what has neither.
typedef __uint128_t u128;
typedef __int128_t s128;
typedef uint16_t u16;

static u8 *model_mem;
static u32 *model_code;

static struct {
    u64 x[32]; // x[31] = sp
    u64 pc;
    u32 n, z, c, v;
    u64 q[4][2];
    int monitor;
    u64 monitor_at;
} cpu;

#define F(lsb, width) bits(w, lsb, width)
#define SF (w >> 31)
static u32 Rd(u32 w) { return F(0, 5); }
static u32 Rn(u32 w) { return F(5, 5); }
static u32 Rm(u32 w) { return F(16, 5); }

static u64 X(u32 r) { return r == 31 ? 0 : cpu.x[r]; }
static u64 XSP(u32 r) { return cpu.x[r]; }
static u64 trunc_sf(u32 sf, u64 v) { return sf ? v : (u32)v; }
static void setX(u32 r, u32 sf, u64 v) { if (r != 31) cpu.x[r] = trunc_sf(sf, v); }
static void setXSP(u32 r, u32 sf, u64 v) { cpu.x[r] = trunc_sf(sf, v); }
static u64 ones(u32 n) { return n >= 64 ? ~0ull : (1ull << n) - 1; }
static u64 sext(u64 v, u32 from) { return (u64)((s64)(v << (64 - from)) >> (64 - from)); }
static u32 rol32(u32 v, u32 n) { n &= 31; return n ? v << n | v >> (32 - n) : v; }
static u32 ror32(u32 v, u32 n) { return rol32(v, 32 - n); }
static u64 ror64(u64 v, u32 n) { n &= 63; return n ? v >> n | v << (64 - n) : v; }

static void undefined(u32 w, const char *why) {
    fprintf(stderr, "a64int model: %08x: %s\n", w, why);
    exit(3);
}

// AddWithCarry: the sum as an unsigned and as a signed integer
static u64 AddWithCarry(u32 sf, u64 a, u64 b, u32 carry, int setflags) {
    a = trunc_sf(sf, a);
    b = trunc_sf(sf, b);
    u128 usum = (u128)a + b + carry;
    s128 ssum = sf ? (s128)(s64)a + (s64)b + carry : (s128)(int32_t)a + (int32_t)b + carry;
    u64 r = trunc_sf(sf, (u64)usum);
    if (setflags) {
        cpu.n = r >> (sf ? 63 : 31) & 1;
        cpu.z = r == 0;
        cpu.c = (u128)r != usum;
        cpu.v = (sf ? (s128)(s64)r : (s128)(int32_t)r) != ssum;
    }
    return r;
}

static void flags_logic(u32 sf, u64 r) {
    cpu.n = r >> (sf ? 63 : 31) & 1;
    cpu.z = trunc_sf(sf, r) == 0;
    cpu.c = cpu.v = 0;
}

static u32 nzcv(void) { return cpu.n << 3 | cpu.z << 2 | cpu.c << 1 | cpu.v; }
static void set_nzcv(u32 f) { cpu.n = f >> 3 & 1; cpu.z = f >> 2 & 1; cpu.c = f >> 1 & 1; cpu.v = f & 1; }

static int ConditionHolds(u32 cond) {
    int r = 0;
    switch (cond >> 1) {
    case 0: r = cpu.z == 1; break;
    case 1: r = cpu.c == 1; break;
    case 2: r = cpu.n == 1; break;
    case 3: r = cpu.v == 1; break;
    case 4: r = cpu.c == 1 && cpu.z == 0; break;
    case 5: r = cpu.n == cpu.v; break;
    case 6: r = cpu.n == cpu.v && cpu.z == 0; break;
    case 7: r = 1; break;
    }
    return (cond & 1) && cond != 15 ? !r : r;
}

static u64 ShiftReg(u32 sf, u64 v, u32 type, u32 amount) {
    u32 size = sf ? 64 : 32;
    v = trunc_sf(sf, v);
    for (u32 i = 0; i < amount; i++) {
        u64 top = v >> (size - 1) & 1, low = v & 1;
        switch (type) {
        case 0: v = trunc_sf(sf, v << 1); break;
        case 1: v = v >> 1; break;
        case 2: v = v >> 1 | top << (size - 1); break;
        case 3: v = v >> 1 | low << (size - 1); break;
        }
    }
    return v;
}

static u64 ExtendReg(u64 v, u32 option, u32 shift) {
    u32 len = 8u << (option & 3);
    v = option & 4 ? sext(v, len) : v & ones(len);
    return v << shift;
}

static void m_adr(u32 w) {
    u64 imm = sext(F(5, 19) << 2 | F(29, 2), 21);
    setX(Rd(w), 1, SF ? (cpu.pc & ~0xfffull) + (imm << 12) : cpu.pc + imm);
}

static void addsub(u32 w, u64 a, u64 b, u32 sp_dest) {
    u32 sub = F(30, 1), s = F(29, 1);
    u64 r = AddWithCarry(SF, a, sub ? ~b : b, sub, (int)s);
    if (sp_dest && !s) setXSP(Rd(w), SF, r);
    else setX(Rd(w), SF, r);
}
static void m_addsub_imm(u32 w) { addsub(w, XSP(Rn(w)), (u64)F(10, 12) << (F(22, 1) ? 12 : 0), 1); }
static void m_addsub_reg(u32 w) { addsub(w, X(Rn(w)), ShiftReg(SF, X(Rm(w)), F(22, 2), F(10, 6)), 0); }
static void m_addsub_ext(u32 w) { addsub(w, XSP(Rn(w)), ExtendReg(X(Rm(w)), F(13, 3), F(10, 3)), 1); }
static void m_adc(u32 w) {
    u64 b = X(Rm(w));
    setX(Rd(w), SF, AddWithCarry(SF, X(Rn(w)), F(30, 1) ? ~b : b, cpu.c, (int)F(29, 1)));
}

// AArch64.AddressWithAllocationTag; no tag is excluded (a64int.c `setup`)
static u64 with_tag(u64 a, u32 tag) { return (a & ~(15ull << 56)) | (u64)tag << 56; }
static u32 tag_of(u64 a) { return a >> 56 & 15; }
static void m_addg(u32 w) {
    u64 a = XSP(Rn(w)), off = (u64)F(16, 6) << 4;
    setXSP(Rd(w), 1, with_tag(F(30, 1) ? a - off : a + off, (tag_of(a) + F(10, 4)) & 15));
}
static void m_subp(u32 w) {
    u64 a = sext(XSP(Rn(w)), 56), b = sext(XSP(Rm(w)), 56);
    setX(Rd(w), 1, AddWithCarry(1, a, ~b, 1, (int)F(29, 1)));
}
static void m_irg(u32 w) {
    u32 allowed = ~(u32)X(Rm(w)) & 0xffff, tag = 0;
    if (allowed & (allowed - 1)) undefined(w, "irg with a choice of tags");
    while (allowed > 1) { allowed >>= 1; tag++; }
    setXSP(Rd(w), 1, with_tag(XSP(Rn(w)), tag));
}
static void m_gmi(u32 w) { setX(Rd(w), 1, X(Rm(w)) | 1ull << tag_of(XSP(Rn(w)))); }

// DecodeBitMasks: wmask, tmask
static void DecodeBitMasks(u32 w, u32 n, u32 imms, u32 immr, int immediate, u64 *wmask, u64 *tmask) {
    u32 len = 6, v = n << 6 | (~imms & 63);
    while (len && !(v >> len & 1)) len--;
    if (len < 1) undefined(w, "bit mask length");
    u32 levels = (1u << len) - 1, s = imms & levels, r = immr & levels, esize = 1u << len;
    if (immediate && s == levels) undefined(w, "bit mask of all ones");
    u32 d = (s - r) & levels;
    u64 welem = ones(s + 1), telem = ones(d + 1);
    if (r) welem = (welem >> r | welem << (esize - r)) & ones(esize);
    *wmask = *tmask = 0;
    for (u32 at = 0; at < 64; at += esize) { *wmask |= welem << at; *tmask |= telem << at; }
}

static u64 logic_op(u32 opc, u64 a, u64 b) { return opc == 1 ? a | b : opc == 2 ? a ^ b : a & b; }
static void m_logic_imm(u32 w) {
    u64 imm, t;
    DecodeBitMasks(w, F(22, 1), F(10, 6), F(16, 6), 1, &imm, &t);
    u64 r = trunc_sf(SF, logic_op(F(29, 2), X(Rn(w)), imm));
    if (F(29, 2) == 3) { flags_logic(SF, r); setX(Rd(w), SF, r); }
    else setXSP(Rd(w), SF, r);
}
static void m_logic_reg(u32 w) {
    u64 b = ShiftReg(SF, X(Rm(w)), F(22, 2), F(10, 6));
    u64 r = trunc_sf(SF, logic_op(F(29, 2), X(Rn(w)), F(21, 1) ? ~b : b));
    if (F(29, 2) == 3) flags_logic(SF, r);
    setX(Rd(w), SF, r);
}

static void m_movw(u32 w) {
    u32 pos = 16 * F(21, 2), opc = F(29, 2);
    u64 imm = (u64)F(5, 16) << pos;
    setX(Rd(w), SF, opc == 0 ? ~imm : opc == 2 ? imm : (X(Rd(w)) & ~(0xffffull << pos)) | imm);
}

static u64 minmax(u32 sf, u32 op, u64 a, u64 b) {
    // op: smax umax smin umin
    int less;
    if (op & 1) less = trunc_sf(sf, a) < trunc_sf(sf, b);
    else less = sf ? (s64)a < (s64)b : (int32_t)a < (int32_t)b;
    return (op < 2) == less ? b : a;
}
static void m_minmax_imm(u32 w) {
    u32 op = F(18, 2);
    setX(Rd(w), SF, minmax(SF, op, X(Rn(w)), op & 1 ? F(10, 8) : sext(F(10, 8), 8)));
}
static void m_minmax(u32 w) { setX(Rd(w), SF, minmax(SF, F(10, 2), X(Rn(w)), X(Rm(w)))); }

static void m_bitfield(u32 w) {
    u32 opc = F(29, 2), immr = F(16, 6), imms = F(10, 6);
    u64 wmask, tmask, dst = opc == 1 ? X(Rd(w)) : 0, src = trunc_sf(SF, X(Rn(w)));
    DecodeBitMasks(w, F(22, 1), imms, immr, 0, &wmask, &tmask);
    u64 rot = ShiftReg(SF, src, 3, immr);
    if (opc == 1) {
        u64 bot = (dst & ~wmask) | (rot & wmask);
        setX(Rd(w), SF, (dst & ~tmask) | (bot & tmask));
    } else {
        u64 bot = rot & wmask, top = opc == 0 && (src >> imms & 1) ? ~0ull : 0;
        setX(Rd(w), SF, (top & ~tmask) | (bot & tmask));
    }
}
static void m_extr(u32 w) {
    u32 lsb = F(10, 6), size = SF ? 64 : 32;
    u128 concat = (u128)trunc_sf(SF, X(Rn(w))) << size | trunc_sf(SF, X(Rm(w)));
    setX(Rd(w), SF, (u64)(concat >> lsb));
}

static void m_div(u32 w) {
    u64 a = trunc_sf(SF, X(Rn(w))), b = trunc_sf(SF, X(Rm(w)));
    s128 n = a, m = b;
    if (F(10, 1)) { n = SF ? (s64)a : (int32_t)a; m = SF ? (s64)b : (int32_t)b; }
    setX(Rd(w), SF, m ? (u64)(n / m) : 0); // RoundTowardsZero; 128 bits wide, so min / -1 wraps
}
static void m_shiftv(u32 w) { setX(Rd(w), SF, ShiftReg(SF, X(Rn(w)), F(10, 2), X(Rm(w)) & (SF ? 63 : 31))); }

// CRC over the reflected value, one bit at a time; the polynomials are the pseudocode's 0x04C11DB7 and 0x1EDC6F41, reversed
static void m_crc32(u32 w) {
    u32 size = 8u << F(10, 2), poly = F(12, 1) ? 0x82f63b78 : 0xedb88320, acc = (u32)X(Rn(w));
    u64 val = X(Rm(w));
    for (u32 i = 0; i < size; i++) {
        u32 bit = (acc ^ (u32)(val >> i)) & 1;
        acc = acc >> 1 ^ (bit ? poly : 0);
    }
    setX(Rd(w), 0, acc);
}

static void m_rev(u32 w) {
    u32 op = F(10, 2), size = SF ? 64 : 32;
    u64 v = X(Rn(w)), r = 0;
    if (op == 0) {
        for (u32 i = 0; i < size; i++) r |= (v >> i & 1) << (size - 1 - i);
    } else {
        u32 container = 1u << op; // bytes
        for (u32 i = 0; i < size / 8; i++) r |= (v >> 8 * i & 255) << 8 * (i ^ (container - 1));
    }
    setX(Rd(w), SF, r);
}
static void m_count(u32 w) {
    u32 size = SF ? 64 : 32, n = 0;
    u64 v = trunc_sf(SF, X(Rn(w)));
    switch (F(10, 2)) {
    case 0: while (n < size && !(v >> (size - 1 - n) & 1)) n++; break;
    case 1: while (n < size - 1 && (v >> (size - 2 - n) & 1) == v >> (size - 1)) n++; break;
    case 2: while (n < size && !(v >> n & 1)) n++; break;
    case 3: for (u32 i = 0; i < size; i++) n += v >> i & 1; break;
    }
    setX(Rd(w), SF, n);
}
static void m_abs(u32 w) {
    u64 v = X(Rn(w));
    setX(Rd(w), SF, v >> (SF ? 63 : 31) & 1 ? 0 - v : v);
}
// a plain pointer signed, then authenticated or stripped, is the pointer
static void m_pac(u32 w) { (void)w; }

static void m_rmif(u32 w) {
    u32 f = (u32)ror64(X(Rn(w)), F(15, 6)) & 15, mask = F(0, 4);
    set_nzcv((nzcv() & ~mask) | (f & mask));
}
static void m_setf(u32 w) {
    u32 msb = F(14, 1) ? 15 : 7, v = (u32)X(Rn(w));
    cpu.n = v >> msb & 1;
    cpu.z = (v & ones(msb + 1)) == 0;
    cpu.v = (v >> (msb + 1) ^ v >> msb) & 1;
}
static void m_flagm(u32 w) {
    u32 n = cpu.n, z = cpu.z, c = cpu.c, v = cpu.v;
    switch (F(5, 3)) {
    case 0: cpu.c = !c; break;
    case 1: cpu.n = !c && !z; cpu.z = z && c; cpu.c = c || z; cpu.v = !c && z; break; // xaflag
    case 2: cpu.n = 0; cpu.z = z || v; cpu.c = c && !v; cpu.v = 0; (void)n; break;     // axflag
    default: undefined(w, "PSTATE op");
    }
}
static void m_ccmp(u32 w) {
    u32 sub = F(30, 1);
    if (!ConditionHolds(F(12, 4))) { set_nzcv(F(0, 4)); return; }
    u64 b = F(11, 1) ? Rm(w) : X(Rm(w));
    AddWithCarry(SF, X(Rn(w)), sub ? ~b : b, sub, 1);
}
static void m_csel(u32 w) {
    u64 r = X(Rm(w));
    if (ConditionHolds(F(12, 4))) r = X(Rn(w));
    else { if (F(30, 1)) r = ~r; if (F(10, 1)) r++; }
    setX(Rd(w), SF, r);
}
static void m_madd(u32 w) {
    u64 p = X(Rn(w)) * X(Rm(w)), a = X(F(10, 5));
    setX(Rd(w), SF, F(15, 1) ? a - p : a + p);
}
static void m_maddl(u32 w) {
    u32 n = (u32)X(Rn(w)), m = (u32)X(Rm(w));
    u64 p = F(23, 1) ? (u64)n * m : (u64)((s64)(int32_t)n * (int32_t)m), a = X(F(10, 5));
    setX(Rd(w), 1, F(15, 1) ? a - p : a + p);
}
// from 32-bit halves; the signed one from the unsigned
static void m_mulh(u32 w) {
    u64 a = X(Rn(w)), b = X(Rm(w)), al = (u32)a, ah = a >> 32, bl = (u32)b, bh = b >> 32;
    u64 mid = ah * bl + (al * bl >> 32), mid2 = al * bh + (u32)mid;
    u64 hi = ah * bh + (mid >> 32) + (mid2 >> 32);
    if (!F(23, 1)) { if (a >> 63) hi -= b; if (b >> 63) hi -= a; }
    setX(Rd(w), 1, hi);
}

// branches: pc is the address of the next instruction once the loop adds 4
static void jump(u64 to) { cpu.pc = to - 4; }
static void m_b(u32 w) {
    if (SF) cpu.x[30] = cpu.pc + 4;
    jump(cpu.pc + sext((u64)F(0, 26) << 2, 28));
}
static void m_cbz(u32 w) {
    if ((trunc_sf(SF, X(Rd(w))) != 0) == F(24, 1)) jump(cpu.pc + sext((u64)F(5, 19) << 2, 21));
}
static void m_tbz(u32 w) {
    if ((X(Rd(w)) >> (F(31, 1) << 5 | F(19, 5)) & 1) == F(24, 1)) jump(cpu.pc + sext((u64)F(5, 14) << 2, 16));
}
static void m_bcond(u32 w) {
    if (ConditionHolds(F(0, 4))) jump(cpu.pc + sext((u64)F(5, 19) << 2, 21));
}
static void m_br(u32 w) {
    u64 to = X(Rn(w));
    if (F(21, 2) == 1) cpu.x[30] = cpu.pc + 4;
    jump(to);
}

// memory: little-endian, the case buffer and the code (literals) only
static u8 *at(u32 w, u64 a, u32 len) {
    if (a >= MEM_AT && a + len <= MEM_AT + 8 * MEM_WORDS) return model_mem + (a - MEM_AT);
    if (a >= CODE_AT && a + len <= CODE_AT + CODE_SIZE) return (u8 *)model_code + (a - CODE_AT);
    undefined(w, "address outside the case");
    return NULL;
}
static u64 load(u32 w, u64 a, u32 len) {
    u64 v = 0;
    const u8 *p = at(w, a, len);
    for (u32 i = 0; i < len; i++) v |= (u64)p[i] << 8 * i;
    return v;
}
static void store(u32 w, u64 a, u32 len, u64 v) {
    u8 *p = at(w, a, len);
    for (u32 i = 0; i < len; i++) p[i] = (u8)(v >> 8 * i);
}
static void load_q(u32 w, u64 a, u32 len, u32 r) {
    if (r > 3) undefined(w, "vector register");
    cpu.q[r][0] = load(w, a, len > 8 ? 8 : len);
    cpu.q[r][1] = len > 8 ? load(w, a + 8, 8) : 0;
}
static void store_q(u32 w, u64 a, u32 len, u32 r) {
    if (r > 3) undefined(w, "vector register");
    store(w, a, len > 8 ? 8 : len, cpu.q[r][0]);
    if (len > 8) store(w, a + 8, 8, cpu.q[r][1]);
}

static void m_ldst(u32 w) {
    u32 size = w >> 30, opc = F(22, 2), vec = F(26, 1), len = 1u << size, wback = 0, post = 0;
    s64 off;
    if (vec && opc >= 2) { len = 16; size = 4; }
    if (F(24, 1) && !(F(24, 6) == 0x19)) off = (s64)F(10, 12) << size;
    else if (F(21, 1)) off = (s64)ExtendReg(X(Rm(w)), F(13, 3), F(12, 1) ? size : 0);
    else {
        off = (s64)sext(F(12, 9), 9);
        wback = F(10, 1);
        post = F(10, 2) == 1;
    }
    u64 base = XSP(Rn(w)), a = post ? base : base + (u64)off;
    if (vec) {
        if (opc & 1) load_q(w, a, len, Rd(w));
        else store_q(w, a, len, Rd(w));
    } else if (opc == 0) {
        store(w, a, len, X(Rd(w)));
    } else {
        u64 v = load(w, a, len);
        if (opc >= 2) v = sext(v, 8 * len);
        setX(Rd(w), opc != 3, v);
    }
    if (wback) cpu.x[Rn(w)] = base + (u64)off;
}
static void m_ldstp(u32 w) {
    u32 opc = w >> 30, vec = F(26, 1), l = F(22, 1), mode = F(23, 2), t2 = F(10, 5);
    u32 len = vec ? 4u << opc : opc == 2 ? 8 : 4;
    u64 off = sext(F(15, 7), 7) * len, base = XSP(Rn(w)), a = mode == 1 ? base : base + off;
    if (vec && l) { load_q(w, a, len, Rd(w)); load_q(w, a + len, len, t2); }
    else if (vec) { store_q(w, a, len, Rd(w)); store_q(w, a + len, len, t2); }
    else if (l) {
        u64 v1 = load(w, a, len), v2 = load(w, a + len, len);
        if (opc == 1) { v1 = sext(v1, 32); v2 = sext(v2, 32); }
        setX(Rd(w), 1, v1);
        setX(t2, 1, v2);
    } else { store(w, a, len, X(Rd(w))); store(w, a + len, len, X(t2)); }
    if (mode & 1) cpu.x[Rn(w)] = base + off;
}
static void m_ldlit(u32 w) {
    u32 opc = w >> 30;
    u64 a = cpu.pc + sext((u64)F(5, 19) << 2, 21);
    if (F(26, 1)) load_q(w, a, 4u << opc, Rd(w));
    else setX(Rd(w), 1, opc == 2 ? sext(load(w, a, 4), 32) : load(w, a, 4u << opc));
}
static void m_excl(u32 w) {
    u32 pair = F(21, 1), len = 1u << (w >> 30), t2 = F(10, 5);
    u64 a = XSP(Rn(w));
    if (F(22, 1)) {
        u64 v1 = load(w, a, len), v2 = pair ? load(w, a + len, len) : 0;
        setX(Rd(w), 1, v1);
        if (pair) setX(t2, 1, v2);
        cpu.monitor = 1;
        cpu.monitor_at = a;
    } else {
        int pass = cpu.monitor && cpu.monitor_at == a;
        if (pass) {
            store(w, a, len, X(Rd(w)));
            if (pair) store(w, a + len, len, X(t2));
        }
        cpu.monitor = 0;
        setX(Rm(w), 0, !pass);
    }
}
static void m_ldar(u32 w) {
    u32 len = 1u << (w >> 30);
    if (F(22, 1)) setX(Rd(w), 1, load(w, XSP(Rn(w)), len));
    else store(w, XSP(Rn(w)), len, X(Rd(w)));
}
static void m_ldapr(u32 w) { setX(Rd(w), 1, load(w, XSP(Rn(w)), 1u << (w >> 30))); }
static void m_cas(u32 w) {
    u32 len = 1u << (w >> 30);
    u64 a = XSP(Rn(w)), old = load(w, a, len);
    if (old == (X(Rm(w)) & ones(8 * len))) store(w, a, len, X(Rd(w)));
    setX(Rm(w), 1, old);
}
static void m_casp(u32 w) {
    u32 len = F(30, 1) ? 8 : 4, s = Rm(w), t = Rd(w);
    u64 a = XSP(Rn(w)), v1 = load(w, a, len), v2 = load(w, a + len, len);
    if (v1 == (X(s) & ones(8 * len)) && v2 == (X(s + 1) & ones(8 * len))) {
        store(w, a, len, X(t));
        store(w, a + len, len, X(t + 1));
    }
    setX(s, 1, v1);
    setX(s + 1, 1, v2);
}
static void m_lse(u32 w) {
    u32 len = 1u << (w >> 30), op = F(12, 4);
    u64 a = XSP(Rn(w)), old = load(w, a, len), v = X(Rm(w)) & ones(8 * len), r = 0;
    s64 so = (s64)sext(old, 8 * len), sv = (s64)sext(v, 8 * len);
    switch (op) {
    case 0: r = old + v; break;
    case 1: r = old & ~v; break;
    case 2: r = old ^ v; break;
    case 3: r = old | v; break;
    case 4: r = so > sv ? old : v; break;
    case 5: r = so > sv ? v : old; break;
    case 6: r = old > v ? old : v; break;
    case 7: r = old > v ? v : old; break;
    case 8: r = v; break;
    default: undefined(w, "atomic op");
    }
    store(w, a, len, r);
    setX(Rd(w), 1, old);
}

// vectors as 32-bit elements, element 0 lowest
struct v4 { u32 e[4]; };
static struct v4 V4(u32 r) {
    return (struct v4){{(u32)cpu.q[r][0], (u32)(cpu.q[r][0] >> 32), (u32)cpu.q[r][1], (u32)(cpu.q[r][1] >> 32)}};
}
static void setV4(u32 r, struct v4 v) {
    cpu.q[r][0] = v.e[0] | (u64)v.e[1] << 32;
    cpu.q[r][1] = v.e[2] | (u64)v.e[3] << 32;
}
static struct v4 xor4(struct v4 a, struct v4 b) {
    for (int i = 0; i < 4; i++) a.e[i] ^= b.e[i];
    return a;
}

// GF(2^8): FIPS 197 sections 4.2 and 5.1.1 (polynomial 0x11b), and SM4's box over 0x1f5
static u8 gf_mul(u8 a, u8 b, u32 poly) {
    u32 r = 0, x = a;
    for (; b; b >>= 1) { if (b & 1) r ^= x; x <<= 1; if (x & 0x100) x ^= poly; }
    return (u8)r;
}
static u8 gf_inv(u8 a, u32 poly) {
    u8 r = 1;
    for (int i = 0; i < 254; i++) r = gf_mul(r, a, poly);
    return a ? r : 0;
}
static u8 rol8(u8 v, u32 n) { return (u8)(v << n | v >> (8 - n)); }
static u8 aes_sbox[256], aes_inv_sbox[256], sm4_sbox[256];
static u8 sm4_affine(u8 x) {
    // circulant matrix, first row 0xD3 (bit 7 of the result), constant 0xD3
    u8 r = 0;
    for (u32 i = 0; i < 8; i++) r |= (u8)((__builtin_popcount(x & (u8)(0xd3d3u >> i)) & 1) << (7 - i));
    return r ^ 0xd3;
}
static void boxes(void) {
    for (u32 i = 0; i < 256; i++) {
        u8 v = gf_inv((u8)i, 0x11b);
        u8 s = v ^ rol8(v, 1) ^ rol8(v, 2) ^ rol8(v, 3) ^ rol8(v, 4) ^ 0x63;
        aes_sbox[i] = s;
        aes_inv_sbox[s] = (u8)i;
        sm4_sbox[i] = sm4_affine(gf_inv(sm4_affine((u8)i), 0x1f5));
    }
}
static void m_aes(u32 w) {
    u32 d = Rd(w), n = Rn(w), op = F(12, 2);
    u8 s[16], r[16];
    u64 in[2] = {cpu.q[n][0], cpu.q[n][1]};
    if (op < 2) { in[0] ^= cpu.q[d][0]; in[1] ^= cpu.q[d][1]; }
    memcpy(s, in, 16);
    for (int c = 0; c < 4; c++) {
        for (int row = 0; row < 4; row++) {
            static const u8 enc[4] = {2, 3, 1, 1}, dec[4] = {14, 11, 13, 9};
            if (op == 0) r[4 * c + row] = aes_sbox[s[4 * ((c + row) & 3) + row]];
            else if (op == 1) r[4 * c + row] = aes_inv_sbox[s[4 * ((c - row) & 3) + row]];
            else {
                u8 v = 0;
                for (int k = 0; k < 4; k++) v ^= gf_mul(s[4 * c + ((row + k) & 3)], (op == 2 ? enc : dec)[k], 0x11b);
                r[4 * c + row] = v;
            }
        }
    }
    memcpy(cpu.q[d], r, 16);
}

static u32 choose(u32 x, u32 y, u32 z) { return ((y ^ z) & x) ^ z; }
static u32 parity(u32 x, u32 y, u32 z) { return x ^ y ^ z; }
static u32 majority(u32 x, u32 y, u32 z) { return (x & y) | ((x | y) & z); }

static void m_sha3reg(u32 w) {
    u32 op = F(12, 3), d = Rd(w);
    struct v4 vd = V4(d), vn = V4(Rn(w)), vm = V4(Rm(w));
    if (op <= 2) { // sha1c sha1p sha1m
        u32 y = vn.e[0], *x = vd.e;
        for (int e = 0; e < 4; e++) {
            u32 t = op == 0 ? choose(x[1], x[2], x[3]) : op == 1 ? parity(x[1], x[2], x[3]) : majority(x[1], x[2], x[3]);
            y += rol32(x[0], 5) + t + vm.e[e];
            x[1] = rol32(x[1], 30);
            u32 top = x[3];
            x[3] = x[2]; x[2] = x[1]; x[1] = x[0]; x[0] = y;
            y = top;
        }
        setV4(d, vd);
    } else if (op == 3) { // sha1su0
        struct v4 r = {{vd.e[2], vd.e[3], vn.e[0], vn.e[1]}};
        setV4(d, xor4(xor4(r, vd), vm));
    } else if (op <= 5) { // sha256h, sha256h2
        struct v4 a = op == 4 ? vd : vn, b = op == 4 ? vn : vd;
        u32 *x = a.e, *y = b.e;
        for (int e = 0; e < 4; e++) {
            u32 t = y[3] + (ror32(y[0], 6) ^ ror32(y[0], 11) ^ ror32(y[0], 25)) + choose(y[0], y[1], y[2]) + vm.e[e];
            u32 nx = t + x[3];
            u32 ny = t + (ror32(x[0], 2) ^ ror32(x[0], 13) ^ ror32(x[0], 22)) + majority(x[0], x[1], x[2]);
            u32 y3 = nx;
            // <Y, X> rotated left by one element
            y[3] = y[2]; y[2] = y[1]; y[1] = y[0]; y[0] = y3;
            x[3] = x[2]; x[2] = x[1]; x[1] = x[0]; x[0] = ny;
        }
        setV4(d, op == 4 ? a : b);
    } else { // sha256su1
        struct v4 t0 = {{vn.e[1], vn.e[2], vn.e[3], vm.e[0]}}, r;
        for (int e = 0; e < 4; e++) {
            u32 t = e < 2 ? vm.e[2 + e] : r.e[e - 2];
            r.e[e] = (ror32(t, 17) ^ ror32(t, 19) ^ t >> 10) + vd.e[e] + t0.e[e];
        }
        setV4(d, r);
    }
}
static void m_sha2reg(u32 w) {
    u32 op = F(12, 2), d = Rd(w);
    struct v4 vd = V4(d), vn = V4(Rn(w)), r;
    if (op == 0) r = (struct v4){{rol32(vn.e[0], 30), 0, 0, 0}};
    else if (op == 1) {
        struct v4 t = xor4(vd, (struct v4){{vn.e[1], vn.e[2], vn.e[3], 0}});
        r = (struct v4){{rol32(t.e[0], 1), rol32(t.e[1], 1), rol32(t.e[2], 1), rol32(t.e[3], 1) ^ rol32(t.e[0], 2)}};
    } else {
        for (int e = 0; e < 4; e++) {
            u32 t = e < 3 ? vd.e[e + 1] : vn.e[0];
            r.e[e] = (ror32(t, 7) ^ ror32(t, 18) ^ t >> 3) + vd.e[e];
        }
    }
    setV4(d, r);
}

static void m_sha512(u32 w) {
    u32 op = F(10, 2), d = Rd(w);
    u64 *W = cpu.q[d], X0 = cpu.q[Rn(w)][0], X1 = cpu.q[Rn(w)][1], Y0 = cpu.q[Rm(w)][0], Y1 = cpu.q[Rm(w)][1], hi, lo;
    switch (op) {
    case 0: // sha512h
        hi = ((Y1 & X0) ^ (~Y1 & X1)) + (ror64(Y1, 14) ^ ror64(Y1, 18) ^ ror64(Y1, 41)) + W[1];
        lo = hi + Y0;
        lo = ((lo & Y1) ^ (~lo & X0)) + (ror64(lo, 14) ^ ror64(lo, 18) ^ ror64(lo, 41)) + W[0];
        break;
    case 1: // sha512h2
        hi = ((X0 & Y1) ^ (X0 & Y0) ^ (Y1 & Y0)) + (ror64(Y0, 28) ^ ror64(Y0, 34) ^ ror64(Y0, 39)) + W[1];
        lo = ((hi & Y0) ^ (hi & Y1) ^ (Y1 & Y0)) + (ror64(hi, 28) ^ ror64(hi, 34) ^ ror64(hi, 39)) + W[0];
        break;
    case 2: // sha512su1
        hi = W[1] + (ror64(X1, 19) ^ ror64(X1, 61) ^ X1 >> 6) + Y1;
        lo = W[0] + (ror64(X0, 19) ^ ror64(X0, 61) ^ X0 >> 6) + Y0;
        break;
    default: // rax1
        hi = X1 ^ ror64(Y1, 63);
        lo = X0 ^ ror64(Y0, 63);
    }
    W[0] = lo;
    W[1] = hi;
}
static void m_sha512su0(u32 w) {
    u64 *W = cpu.q[Rd(w)], X0 = cpu.q[Rn(w)][0], w1 = W[1];
    W[0] += ror64(w1, 1) ^ ror64(w1, 8) ^ w1 >> 7;
    W[1] += ror64(X0, 1) ^ ror64(X0, 8) ^ X0 >> 7;
}
static void m_sha3_4(u32 w) {
    u64 r[2];
    for (int i = 0; i < 2; i++) {
        u64 n = cpu.q[Rn(w)][i], m = cpu.q[Rm(w)][i], a = cpu.q[F(10, 5)][i];
        r[i] = F(21, 1) ? n ^ (m & ~a) : n ^ m ^ a;
    }
    memcpy(cpu.q[Rd(w)], r, 16);
}
static void m_xar(u32 w) {
    u64 r[2];
    for (int i = 0; i < 2; i++) r[i] = ror64(cpu.q[Rn(w)][i] ^ cpu.q[Rm(w)][i], F(10, 6));
    memcpy(cpu.q[Rd(w)], r, 16);
}

static void m_sm3ss1(u32 w) {
    struct v4 n = V4(Rn(w)), m = V4(Rm(w)), a = V4(F(10, 5));
    setV4(Rd(w), (struct v4){{0, 0, 0, rol32(rol32(n.e[3], 12) + m.e[3] + a.e[3], 7)}});
}
static void m_sm3tt(u32 w) {
    u32 op = F(10, 2);
    struct v4 d = V4(Rd(w)), n = V4(Rn(w)), m = V4(Rm(w));
    u32 wj = m.e[F(12, 2)], t;
    if (op == 0) t = d.e[1] ^ d.e[3] ^ d.e[2];
    else if (op == 1) t = (d.e[3] & d.e[1]) | (d.e[3] & d.e[2]) | (d.e[1] & d.e[2]);
    else if (op == 2) t = d.e[1] ^ d.e[3] ^ d.e[2];
    else t = (d.e[3] & d.e[2]) | (~d.e[3] & d.e[1]);
    if (op < 2) {
        t += d.e[0] + (n.e[3] ^ rol32(d.e[3], 12)) + wj;
        setV4(Rd(w), (struct v4){{d.e[1], rol32(d.e[2], 9), d.e[3], t}});
    } else {
        t += d.e[0] + n.e[3] + wj;
        setV4(Rd(w), (struct v4){{d.e[1], rol32(d.e[2], 19), d.e[3], t ^ rol32(t, 9) ^ rol32(t, 17)}});
    }
}
static void m_sm3part(u32 w) {
    struct v4 d = V4(Rd(w)), n = V4(Rn(w)), m = V4(Rm(w)), r;
    if (!F(10, 1)) { // sm3partw1
        r = xor4(d, n);
        for (int i = 0; i < 3; i++) r.e[i] ^= rol32(m.e[i + 1], 15);
        for (int i = 0; i < 4; i++) {
            if (i == 3) r.e[3] ^= rol32(r.e[0], 15);
            r.e[i] ^= rol32(r.e[i], 15) ^ rol32(r.e[i], 23);
        }
    } else {
        struct v4 t;
        for (int i = 0; i < 4; i++) t.e[i] = n.e[i] ^ rol32(m.e[i], 7);
        r = xor4(d, t);
        u32 t2 = rol32(t.e[0], 15);
        r.e[3] ^= t2 ^ rol32(t2, 15) ^ rol32(t2, 23);
    }
    setV4(Rd(w), r);
}
static void m_sm4(u32 w) {
    int key = w >> 21 == 0xce60c800u >> 21;
    struct v4 r = V4(key ? Rn(w) : Rd(w)), k = V4(key ? Rm(w) : Rn(w));
    for (int i = 0; i < 4; i++) {
        u32 t = r.e[1] ^ r.e[2] ^ r.e[3] ^ k.e[i], s = 0;
        for (int b = 0; b < 32; b += 8) s |= (u32)sm4_sbox[t >> b & 255] << b;
        s ^= key ? rol32(s, 13) ^ rol32(s, 23) : rol32(s, 2) ^ rol32(s, 10) ^ rol32(s, 18) ^ rol32(s, 24);
        s ^= r.e[0];
        r = (struct v4){{r.e[1], r.e[2], r.e[3], s}};
    }
    setV4(Rd(w), r);
}
static u128 clmul(u64 a, u64 b, u32 width) {
    u128 r = 0;
    for (u32 i = 0; i < width; i++) if (a >> i & 1) r ^= (u128)b << i;
    return r;
}
static void m_pmull(u32 w) {
    u64 a = cpu.q[Rn(w)][F(30, 1)], b = cpu.q[Rm(w)][F(30, 1)], r[2] = {0, 0};
    if (F(22, 2) == 3) {
        u128 p = clmul(a, b, 64);
        r[0] = (u64)p;
        r[1] = (u64)(p >> 64);
    } else {
        for (u32 e = 0; e < 8; e++) r[e / 4] |= (u64)clmul(a >> 8 * e & 255, b >> 8 * e & 255, 8) << 16 * (e & 3);
    }
    memcpy(cpu.q[Rd(w)], r, 16);
}
static void m_clrex(u32 w) { (void)w; cpu.monitor = 0; }

// bits a row fixes (all but its fields); 0 = one of `w`'s fields is past its limit
static u32 row_mask(const struct row *row, u32 w) {
    u32 vary = 0;
    for (const char *p = row->fields; *p;) {
        char kind = *p++;
        unsigned lsb = (unsigned)strtoul(p, (char **)&p, 10), width = 5;
        if (*p == '.') width = (unsigned)strtoul(p + 1, (char **)&p, 10);
        if (*p == '<' && bits(w, lsb, width) >= strtoul(p + 1, (char **)&p, 10)) return 0;
        while (*p == ' ') p++;
        (void)kind;
        vary |= ((1u << width) - 1) << lsb;
    }
    if (row->flags & BITF) vary |= 1u << 22;
    if (row->flags & PAC) vary |= 1u << 12;
    if (row->flags & BRANCH) vary |= row->base == 0x14000000 ? 0x3ffffff : row->base == 0x36000000 ? 0x7ffe0 : 0xffffe0;
    if (row->flags & LITERAL) vary |= 0xffffe0;
    return ~vary;
}

typedef void (*model_fn)(u32);
static const struct row *model_rows;
static size_t model_n;
static u32 model_masks[256];

static model_fn decode(u32 w) {
    static struct { u32 w; model_fn f; } cache[4096];
    unsigned slot = (w * 0x9e3779b1u) >> 20;
    if (cache[slot].f && cache[slot].w == w) return cache[slot].f;
    model_fn f = NULL;
    if (w == 0xd5033f5f) f = m_clrex;
    for (size_t i = 0; i < model_n && !f; i++) {
        u32 fixed = w;
        if ((w & model_masks[i]) == (model_rows[i].base & model_masks[i]) &&
            row_mask(&model_rows[i], w) && fix(model_rows[i].flags, &fixed) && fixed == w)
            f = model_rows[i].model;
    }
    if (!f) undefined(w, "no row decodes it");
    cache[slot].w = w;
    cache[slot].f = f;
    return f;
}
static void model_init(const struct row *rows, size_t n) {
    if (model_rows) return;
    if (n > 256) abort();
    boxes();
    model_n = n;
    for (size_t i = 0; i < n; i++) model_masks[i] = row_mask(&rows[i], 0);
    model_rows = rows;
}

static void model_run(struct state *st, u64 pc, const struct row *rows, size_t n) {
    model_init(rows, n);
    memcpy(cpu.x, st->x, sizeof st->x);
    cpu.x[30] = st->lr;
    cpu.x[31] = st->sp;
    set_nzcv((u32)(st->nzcv >> 28));
    memcpy(cpu.q, st->v, sizeof cpu.q);
    cpu.pc = pc;
    for (int steps = 0;; steps++, cpu.pc += 4) {
        u32 w = model_code[(cpu.pc - CODE_AT) / 4];
        if (w == BR_X17) break;
        if (steps > 2 * STUB_MAX) undefined(w, "does not end");
        decode(w)(w);
    }
    memcpy(st->x, cpu.x, sizeof st->x);
    st->lr = cpu.x[30];
    st->sp = cpu.x[31];
    st->nzcv = (u64)nzcv() << 28;
    for (u32 c = 0; c < 14; c++) st->cond = st->cond << 1 | (u32)ConditionHolds(c);
    memcpy(st->v, cpu.q, sizeof cpu.q);
}

// ---- the model against sources it was not written from ----

static int bad;
static void same(const char *what, u64 got, u64 want) {
    if (got == want) return;
    if (bad++ < 20) printf("selftest: %s: model %llx, reference %llx\n", what, (unsigned long long)got, (unsigned long long)want);
}
static u64 op3(u32 base, u64 n, u64 m, u64 a) {
    cpu.x[0] = a;
    cpu.x[1] = n;
    cpu.x[2] = m;
    cpu.x[3] = a;
    decode(base | 1 << 5 | 2 << 16)(base | 1 << 5 | 2 << 16);
    return cpu.x[0];
}
static u64 op2(u32 base, u64 n) {
    cpu.x[1] = n;
    decode(base | 1 << 5)(base | 1 << 5);
    return cpu.x[0];
}
static void vop(u32 w) { decode(w)(w); }

// AddWithCarry's flags by the compiler's overflow builtins
#define ADDSUB_TWIN(T, S, sf)                                                                   \
    static void addsub_twin##sf(u64 a64, u64 b64, u32 cin) {                                    \
        T a = (T)a64, b = (T)b64, r, r2, nb = ~b;                                               \
        S sr;                                                                                   \
        u32 c = __builtin_add_overflow(a, b, &r), v = __builtin_add_overflow((S)a, (S)b, &sr);  \
        u32 top = (u32)(sf) << 31;                                                              \
        same("adds", op3(top | 0x2b000000, a64, b64, 0), r);                                    \
        same("adds nzcv", nzcv(), (u32)((S)r < 0) << 3 | (r == 0) << 2 | c << 1 | v);           \
        c = !__builtin_sub_overflow(a, b, &r), v = __builtin_sub_overflow((S)a, (S)b, &sr);     \
        same("subs", op3(top | 0x6b000000, a64, b64, 0), r);                                    \
        same("subs nzcv", nzcv(), (u32)((S)r < 0) << 3 | (r == 0) << 2 | c << 1 | v);           \
        for (int sub = 0; sub < 2; sub++) {                                                     \
            T y = sub ? nb : b;                                                                 \
            c = __builtin_add_overflow(a, y, &r);                                               \
            c |= __builtin_add_overflow(r, (T)cin, &r2);                                        \
            v = __builtin_add_overflow((S)a, (S)y, &sr);                                        \
            v ^= __builtin_add_overflow(sr, (S)cin, &sr);                                       \
            cpu.c = cin;                                                                        \
            same("adcs/sbcs", op3(top | (sub ? 0x7a000000 : 0x3a000000), a64, b64, 0), r2);     \
            same("adcs/sbcs nzcv", nzcv(), (u32)((S)r2 < 0) << 3 | (r2 == 0) << 2 | c << 1 | v); \
        }                                                                                       \
    }
ADDSUB_TWIN(u32, int32_t, 0)
ADDSUB_TWIN(u64, int64_t, 1)

static void integers(void) {
    for (int i = 0; i < 40000; i++) {
        u64 a = value(), b = value(), c = value();
        u32 a4 = (u32)a, b4 = (u32)b, sh = (u32)b & 63;
        addsub_twin0(a, b, i & 1);
        addsub_twin1(a, b, i & 1);
        // division by its definition: n = q * m + r, |r| < |m|, r has n's sign
        if (b) {
            u64 q = op3(0x9ac00800, a, b, 0);
            u128 qm = (u128)q * b;
            same("udiv", qm <= a && a - qm < b, 1);
            s128 sq = (s64)op3(0x9ac00c00, a, b, 0), sa = (s64)a, sb = (s64)b, r = sa - sq * sb;
            if (!(a == 1ull << 63 && b == ~0ull)) same("sdiv", (r == 0 || (r < 0) == (sa < 0)) && (r < 0 ? -r : r) < (sb < 0 ? -sb : sb), 1);
        }
        if (b4) same("udiv w", op3(0x1ac00800, a, b, 0), a4 / b4);
        if (b4 && !(a4 == 1u << 31 && b4 == ~0u)) same("sdiv w", op3(0x1ac00c00, a, b, 0), (u32)((int32_t)a4 / (int32_t)b4));
        same("lslv", op3(0x9ac02000, a, b, 0), a << sh);
        same("lsrv", op3(0x9ac02400, a, b, 0), a >> sh);
        same("asrv", op3(0x9ac02800, a, b, 0), (u64)((s64)a >> sh));
        same("rorv", op3(0x9ac02c00, a, b, 0), ror64(a, sh));
        same("lslv w", op3(0x1ac02000, a, b, 0), (u32)(a4 << (sh & 31)));
        same("asrv w", op3(0x1ac02800, a, b, 0), (u32)((int32_t)a4 >> (sh & 31)));
        same("umulh", op3(0x9bc07c00, a, b, 0), (u64)((u128)a * b >> 64));
        same("smulh", op3(0x9b407c00, a, b, 0), (u64)((s128)(s64)a * (s64)b >> 64));
        same("madd", op3(0x9b000c00, a, b, c), (u64)((u128)a * b + c));
        same("rev", op2(0xdac00c00, a), __builtin_bswap64(a));
        same("rev w", op2(0x5ac00800, a), __builtin_bswap32(a4));
        same("rev16", op2(0x5ac00400, a), (a4 & 0xff00ff) << 8 | (a4 >> 8 & 0xff00ff));
#if __has_builtin(__builtin_bitreverse64)
        same("rbit", op2(0xdac00000, a), __builtin_bitreverse64(a));
        same("rbit w", op2(0x5ac00000, a), __builtin_bitreverse32(a4));
#endif
        same("clz", op2(0xdac01000, a), a ? (u64)__builtin_clzll(a) : 64);
        same("clz w", op2(0x5ac01000, a), a4 ? (u64)__builtin_clz(a4) : 32);
        same("cls", op2(0xdac01400, a), (u64)__builtin_clrsbll((s64)a));
        same("cls w", op2(0x5ac01400, a), (u64)__builtin_clrsb((int32_t)a4));
        same("ctz", op2(0xdac01800, a), a ? (u64)__builtin_ctzll(a) : 64);
        same("cnt", op2(0xdac01c00, a), (u64)__builtin_popcountll(a));
        same("abs", op2(0xdac02000, a), (s64)a < 0 ? 0 - a : a);
        // ubfx, sbfx, bfi by shifts
        u32 lsb = (u32)c & 63, width = 1 + (u32)(c >> 8) % (64 - lsb), w = (lsb << 16) | (lsb + width - 1) << 10;
        same("ubfx", op2(0xd3400000 | w, a), a << (64 - lsb - width) >> (64 - width));
        same("sbfx", op2(0x93400000 | w, a), (u64)((s64)(a << (64 - lsb - width)) >> (64 - width)));
        cpu.x[0] = b;
        u64 field = (~0ull >> (64 - width)) << lsb;
        same("bfi", op2(0xb3400000 | ((64 - lsb) & 63) << 16 | (width - 1) << 10, a), (b & ~field) | (a << lsb & field));
    }
    // CRC catalogue check values of "123456789": CRC-32/ISO-HDLC, CRC-32/ISCSI
    for (int k = 0; k < 2; k++) {
        u64 crc = 0xffffffff, eight = 0;
        memcpy(&eight, "12345678", 8);
        crc = op3(0x9ac04c00 | (u32)k << 12, crc, eight, 0);
        crc = op3(0x1ac04000 | (u32)k << 12, crc, '9', 0);
        same("crc32", (u32)~crc, k ? 0xe3069283 : 0xcbf43926);
    }
}

static u32 be32(const u8 *p) { return (u32)p[0] << 24 | (u32)p[1] << 16 | (u32)p[2] << 8 | p[3]; }
static void setv(u32 r, u32 a, u32 b, u32 c, u32 d) { setV4(r, (struct v4){{a, b, c, d}}); }
static void hexsame(const char *what, const u8 *got, const char *want) {
    char s[129];
    size_t n = strlen(want) / 2;
    for (size_t i = 0; i < n; i++) snprintf(s + 2 * i, 3, "%02x", got[i]);
    if (strcmp(s, want) && bad++ < 20) printf("selftest: %s: model %s, published %s\n", what, s, want);
}
static void put_be32(u8 *p, u32 v) { for (int i = 0; i < 4; i++) p[i] = (u8)(v >> (24 - 8 * i)); }

// the first 32 or 64 bits of the fractional part of the cube (or square) root of a prime: FIPS 180-4 section 4.2, computed
static u64 root_fraction(u32 prime, int cube) {
    // largest r with r^k <= prime * 2^(64k), by bits; compared in 256-bit limbs
    u128 r = 0;
    for (int bit = 68; bit >= 0; bit--) {
        u128 t = r | (u128)1 << bit;
        u32 l[10] = {0}, a[3] = {(u32)t, (u32)(t >> 32), (u32)(t >> 64)}, acc[10] = {1};
        for (int k = 0; k < (cube ? 3 : 2); k++) {
            memset(l, 0, sizeof l);
            for (int i = 0; i < 10; i++) {
                u64 carry = 0;
                for (int j = 0; j < 10 - i; j++) {
                    carry += (u64)acc[i] * (j < 3 ? a[j] : 0) + l[i + j];
                    l[i + j] = (u32)carry;
                    carry >>= 32;
                }
            }
            memcpy(acc, l, sizeof acc);
        }
        int top = cube ? 6 : 4, above = 0;
        for (int i = top + 1; i < 10; i++) above |= acc[i] != 0;
        if (!above && acc[top] < prime) r = t;
    }
    return (u64)r;
}

static void sha(void) {
    u32 k256[64], primes[80], np = 0;
    u64 k512[80];
    for (u32 p = 2; np < 80; p++) {
        int is = 1;
        for (u32 i = 0; i < np; i++) if (p % primes[i] == 0) is = 0;
        if (is) primes[np++] = p;
    }
    for (int i = 0; i < 80; i++) k512[i] = root_fraction(primes[i], 1);
    for (int i = 0; i < 64; i++) k256[i] = (u32)(k512[i] >> 32);
    u8 block[128] = "abc\x80", out[64];
    block[63] = 24;
    u32 m[16];
    for (int i = 0; i < 16; i++) m[i] = be32(block + 4 * i);

    // SHA-1 "abc" (FIPS 180-2 appendix A.1): v0 = abcd, v1 = e, v2 = w + k, message in a ring of saved registers
    struct v4 w[20];
    static const u32 k1[4] = {0x5a827999, 0x6ed9eba1, 0x8f1bbcdc, 0xca62c1d6};
    for (int i = 0; i < 4; i++) w[i] = (struct v4){{m[4 * i], m[4 * i + 1], m[4 * i + 2], m[4 * i + 3]}};
    for (int i = 4; i < 20; i++) {
        setV4(0, w[i - 4]); setV4(1, w[i - 3]); setV4(2, w[i - 2]);
        vop(0x5e023020);         // sha1su0 v0.4s, v1.4s, v2.4s
        setV4(1, w[i - 1]);
        vop(0x5e281820);         // sha1su1 v0.4s, v1.4s
        w[i] = V4(0);
    }
    static const u32 h1[5] = {0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0};
    struct v4 abcd = {{h1[0], h1[1], h1[2], h1[3]}};
    u32 e = h1[4];
    for (int i = 0; i < 20; i++) {
        struct v4 wk = w[i];
        for (int j = 0; j < 4; j++) wk.e[j] += k1[i / 5];
        setV4(0, abcd); setv(1, e, 0, 0, 0); setV4(2, wk);
        setV4(3, abcd);
        vop(i / 5 == 0 ? 0x5e020020 : i / 5 == 2 ? 0x5e022020 : 0x5e021020); // sha1c, sha1m, sha1p s1
        vop(0x5e280863);         // sha1h s3, s3
        abcd = V4(0);
        e = V4(3).e[0];
    }
    for (int j = 0; j < 4; j++) put_be32(out + 4 * j, abcd.e[j] + h1[j]);
    put_be32(out + 16, e + h1[4]);
    hexsame("sha1 abc", out, "a9993e364706816aba3e25717850c26c9cd0d89d");

    // SHA-256 "abc" (FIPS 180-2 appendix B.1)
    for (int i = 4; i < 16; i++) {
        setV4(0, w[i - 4]); setV4(1, w[i - 3]);
        vop(0x5e282820);         // sha256su0 v0.4s, v1.4s
        setV4(1, w[i - 2]); setV4(2, w[i - 1]);
        vop(0x5e026020);         // sha256su1 v0.4s, v1.4s, v2.4s
        w[i] = V4(0);
    }
    u32 h[8];
    for (int i = 0; i < 8; i++) h[i] = (u32)(root_fraction(primes[i], 0) >> 32);
    struct v4 s0 = {{h[0], h[1], h[2], h[3]}}, s1 = {{h[4], h[5], h[6], h[7]}};
    for (int i = 0; i < 16; i++) {
        struct v4 wk = w[i];
        for (int j = 0; j < 4; j++) wk.e[j] += k256[4 * i + j];
        setV4(0, s0); setV4(1, s1); setV4(2, wk); setV4(3, s0);
        vop(0x5e024020);         // sha256h q0, q1, v2.4s
        s0 = V4(0);
        setV4(0, s1); setV4(1, V4(3));
        vop(0x5e025020);         // sha256h2 q0, q1 (= abcd before), v2.4s
        s1 = V4(0);
    }
    for (int j = 0; j < 4; j++) { put_be32(out + 4 * j, s0.e[j] + h[j]); put_be32(out + 16 + 4 * j, s1.e[j] + h[4 + j]); }
    hexsame("sha256 abc", out, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

    // SHA-512 "abc" (FIPS 180-2 appendix C.1)
    u64 W[80], H[8], S[8];
    memset(block, 0, sizeof block);
    memcpy(block, "abc\x80", 4);
    block[127] = 24;
    for (int i = 0; i < 16; i++) W[i] = (u64)be32(block + 8 * i) << 32 | be32(block + 8 * i + 4);
    for (int i = 16; i < 80; i += 2) {
        memcpy(cpu.q[0], &W[i - 16], 16); memcpy(cpu.q[1], &W[i - 14], 16);
        vop(0xcec08020);         // sha512su0 v0.2d, v1.2d
        memcpy(cpu.q[1], &W[i - 2], 16); memcpy(cpu.q[2], &W[i - 7], 16);
        vop(0xce628820);         // sha512su1 v0.2d, v1.2d, v2.2d
        memcpy(&W[i], cpu.q[0], 16);
    }
    for (int i = 0; i < 8; i++) S[i] = H[i] = root_fraction(primes[i], 0);
    for (int i = 0; i < 80; i += 2) {
        // a..h = S[0..7]; v0 = {g + w1 + k1, h + w0 + k0}
        cpu.q[0][1] = S[7] + W[i] + k512[i];
        cpu.q[0][0] = S[6] + W[i + 1] + k512[i + 1];
        cpu.q[1][0] = S[5]; cpu.q[1][1] = S[6];
        cpu.q[2][0] = S[3]; cpu.q[2][1] = S[4];
        vop(0xce628020);         // sha512h q0, q1, v2.2d
        u64 t0 = cpu.q[0][0], t1 = cpu.q[0][1];
        u64 e1 = S[3] + t1, e2 = S[2] + t0;
        cpu.q[1][0] = S[2]; cpu.q[1][1] = 0;
        cpu.q[2][0] = S[0]; cpu.q[2][1] = S[1];
        vop(0xce628420);         // sha512h2 q0, q1, v2.2d
        u64 a1 = cpu.q[0][1], a2 = cpu.q[0][0];
        S[7] = S[5]; S[6] = S[4]; S[5] = e1; S[4] = e2;
        S[3] = S[1]; S[2] = S[0]; S[1] = a1; S[0] = a2;
    }
    for (int j = 0; j < 8; j++) { put_be32(out + 8 * j, (u32)((S[j] + H[j]) >> 32)); put_be32(out + 8 * j + 4, (u32)(S[j] + H[j])); }
    hexsame("sha512 abc", out,
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a"
            "2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
}

// SHA3-256("") (FIPS 202): Keccak-f with eor3, rax1, xar and bcax
static void sha3(void) {
    u64 a[25] = {0}, b[25], c[5], d[5];
    a[0] = 6;
    a[16] = 1ull << 63;
    u8 lfsr = 1;
    for (int round = 0; round < 24; round++) {
        for (int x = 0; x < 5; x++) {
            cpu.q[1][0] = a[x]; cpu.q[2][0] = a[x + 5]; cpu.q[3][0] = a[x + 10];
            vop(0xce020c20);     // eor3 v0, v1, v2, v3
            cpu.q[1][0] = cpu.q[0][0]; cpu.q[2][0] = a[x + 15]; cpu.q[3][0] = a[x + 20];
            vop(0xce020c20);
            c[x] = cpu.q[0][0];
        }
        for (int x = 0; x < 5; x++) {
            cpu.q[1][0] = c[(x + 4) % 5]; cpu.q[2][0] = c[(x + 1) % 5];
            vop(0xce628c20);     // rax1 v0.2d, v1.2d, v2.2d
            d[x] = cpu.q[0][0];
        }
        for (int i = 0, x = 1, y = 0; i < 25; i++) {
            u32 rot = i == 24 ? 0 : (u32)(i + 1) * (u32)(i + 2) / 2 % 64;
            if (i == 24) x = y = 0;
            cpu.q[1][0] = a[x + 5 * y]; cpu.q[2][0] = d[x];
            vop(0xce820020 | ((64 - rot) & 63) << 10); // xar v0.2d, v1.2d, v2.2d, #(64 - rot)
            b[y + 5 * ((2 * x + 3 * y) % 5)] = cpu.q[0][0];
            int nx = y, ny = (2 * x + 3 * y) % 5;
            x = nx; y = ny;
        }
        for (int i = 0; i < 25; i++) {
            int y = i / 5 * 5;
            cpu.q[1][0] = b[i]; cpu.q[2][0] = b[y + (i + 2) % 5]; cpu.q[3][0] = b[y + (i + 1) % 5];
            vop(0xce220c20);     // bcax v0, v1, v2, v3
            a[i] = cpu.q[0][0];
        }
        for (int j = 0; j < 7; j++) {
            if (lfsr & 1) a[0] ^= 1ull << ((1 << j) - 1);
            lfsr = (u8)(lfsr << 1 ^ (lfsr >> 7) * 0x71);
        }
    }
    hexsame("sha3-256 of nothing", (const u8 *)a, "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a");
}

static void ciphers(void) {
    // AES-128, FIPS 197 appendix B (key expansion by section 5.2)
    u8 rk[176], s[16];
    static const u8 key[16] = {0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c};
    static const u8 plain[16] = {0x32, 0x43, 0xf6, 0xa8, 0x88, 0x5a, 0x30, 0x8d, 0x31, 0x31, 0x98, 0xa2, 0xe0, 0x37, 0x07, 0x34};
    memcpy(rk, key, 16);
    for (int i = 16, rcon = 1; i < 176; i += 4) {
        u8 t[4];
        memcpy(t, rk + i - 4, 4);
        if (i % 16 == 0) {
            u8 first = t[0];
            t[0] = aes_sbox[t[1]] ^ (u8)rcon; t[1] = aes_sbox[t[2]]; t[2] = aes_sbox[t[3]]; t[3] = aes_sbox[first];
            rcon = gf_mul((u8)rcon, 2, 0x11b);
        }
        for (int j = 0; j < 4; j++) rk[i + j] = rk[i - 16 + j] ^ t[j];
    }
    memcpy(cpu.q[0], plain, 16);
    for (int r = 0; r < 10; r++) {
        memcpy(cpu.q[1], rk + 16 * r, 16);
        vop(0x4e284820);             // aese v0.16b, v1.16b
        if (r < 9) vop(0x4e286800);  // aesmc v0.16b, v0.16b
    }
    memcpy(s, cpu.q[0], 16);
    for (int i = 0; i < 16; i++) s[i] ^= rk[160 + i];
    hexsame("aes-128", s, "3925841d02dc09fbdc118597196a0b32");
    memcpy(cpu.q[0], s, 16);
    for (int r = 10; r > 0; r--) {   // equivalent inverse cipher, section 5.3.5
        memcpy(cpu.q[1], rk + 16 * r, 16);
        if (r < 10) vop(0x4e287821); // aesimc v1.16b, v1.16b
        vop(0x4e285820);             // aesd v0.16b, v1.16b
        if (r > 1) vop(0x4e287800);  // aesimc v0.16b, v0.16b
    }
    memcpy(s, cpu.q[0], 16);
    for (int i = 0; i < 16; i++) s[i] ^= rk[i];
    hexsame("aes-128 inverse", s, "3243f6a8885a308d313198a2e0370734");

    // SM4, GB/T 32907-2016 example 1: key = plaintext
    static const u32 fk[4] = {0xa3b1bac6, 0x56aa3350, 0x677d9197, 0xb27022dc}, mk[4] = {0x01234567, 0x89abcdef, 0xfedcba98, 0x76543210};
    struct v4 k, x = {{mk[0], mk[1], mk[2], mk[3]}};
    for (int i = 0; i < 4; i++) k.e[i] = mk[i] ^ fk[i];
    for (int i = 0; i < 8; i++) {
        struct v4 ck;
        for (int j = 0; j < 4; j++) {
            ck.e[j] = 0;
            for (int b = 0; b < 4; b++) ck.e[j] = ck.e[j] << 8 | (u8)((4 * (4 * i + j) + b) * 7);
        }
        setV4(1, k); setV4(2, ck);
        vop(0xce62c820);             // sm4ekey v0.4s, v1.4s, v2.4s
        k = V4(0);
        setV4(0, x); setV4(1, k);
        vop(0xcec08420);             // sm4e v0.4s, v1.4s
        x = V4(0);
    }
    u8 out[32];
    for (int i = 0; i < 4; i++) put_be32(out + 4 * i, x.e[3 - i]);
    hexsame("sm4", out, "681edf34d206965e86b3e94f536e4246");

    // SM3 "abc", GB/T 32905-2016 example 1
    u32 w[68] = {0x61626380}, iv[8] = {0x7380166f, 0x4914b2b9, 0x172442d7, 0xda8a0600, 0xa96f30bc, 0x163138aa, 0xe38dee4d, 0xb0fb0e4e};
    w[15] = 24;
    for (int i = 16; i < 68; i += 4) {
        setv(0, w[i - 16], w[i - 15], w[i - 14], w[i - 13]);
        setv(1, w[i - 9], w[i - 8], w[i - 7], w[i - 6]);
        setv(2, w[i - 4], w[i - 3], w[i - 2], w[i - 1]);
        vop(0xce62c020);             // sm3partw1 v0.4s, v1.4s, v2.4s
        setv(1, w[i - 6], w[i - 5], w[i - 4], w[i - 3]);
        setv(2, w[i - 13], w[i - 12], w[i - 11], w[i - 10]);
        vop(0xce62c420);             // sm3partw2 v0.4s, v1.4s, v2.4s
        struct v4 r = V4(0);
        memcpy(w + i, r.e, 16);
    }
    struct v4 ab = {{iv[3], iv[2], iv[1], iv[0]}}, ef = {{iv[7], iv[6], iv[5], iv[4]}};
    for (int j = 0; j < 64; j++) {
        u32 lane = (u32)j & 3, *g = w + (j & ~3);
        setV4(1, ab); setv(2, 0, 0, 0, rol32(j < 16 ? 0x79cc4519 : 0x7a879d8a, (u32)j)); setV4(3, ef);
        vop(0xce420c20);  // sm3ss1 v0.4s, v1.4s, v2.4s, v3.4s
        struct v4 ss1 = V4(0);
        setV4(0, ab); setV4(1, ss1);
        setv(2, g[0] ^ g[4], g[1] ^ g[5], g[2] ^ g[6], g[3] ^ g[7]);
        vop((j < 16 ? 0xce428020 : 0xce428420) | lane << 12); // sm3tt1a / sm3tt1b v0.4s, v1.4s, v2.s[lane]
        ab = V4(0);
        setV4(0, ef); setv(2, g[0], g[1], g[2], g[3]);
        vop((j < 16 ? 0xce428820 : 0xce428c20) | lane << 12); // sm3tt2a / sm3tt2b
        ef = V4(0);
    }
    for (int i = 0; i < 4; i++) { put_be32(out + 4 * i, ab.e[3 - i] ^ iv[i]); put_be32(out + 16 + 4 * i, ef.e[3 - i] ^ iv[4 + i]); }
    hexsame("sm3 abc", out, "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0");

    // PMULL 64: the PCLMULQDQ example of Intel's carry-less multiplication white paper (323640)
    cpu.q[1][0] = 0x63746f725d53475d;
    cpu.q[2][0] = 0x5b477565726f6e5d;
    vop(0x0ee2e020);                 // pmull v0.1q, v1.1d, v2.1d
    same("pmull low", cpu.q[0][0], 0x929633d5d36f0451);
    same("pmull high", cpu.q[0][1], 0x1d4d84c85c3440c0);
}

static int selftest(const struct row *rows, size_t n) {
    model_init(rows, n);
    seed = 1;
    integers();
    sha();
    sha3();
    ciphers();
    if (!bad) puts("a64int selftest: ok");
    return bad != 0;
}
