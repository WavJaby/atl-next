// SPDX-License-Identifier: AGPL-3.0-or-later
//! riscv64 scalar integer loads and stores, 32-bit and RVC: what the refusing model has to do itself for translated code and for the C helpers. No FP, vector or AMO: an access by one of those stops the run.

/// One decoded scalar access: `reg` is rd (load) or rs2 (store), address = x[base] + offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Access {
    pub store: bool,
    /// Bytes: 1, 2, 4 or 8.
    pub width: u8,
    /// Load: sign-extend to 64 bits.
    pub signed: bool,
    pub reg: u8,
    pub base: u8,
    pub offset: i64,
    /// Instruction bytes: 2 (RVC) or 4.
    pub len: u8,
}

/// Decodes the insn whose low halfword is `lo`; `hi` reads the high halfword, only for a 32-bit insn (an RVC insn may end a page).
pub(crate) fn decode(lo: u16, hi: impl FnOnce() -> u16) -> Option<Access> {
    if lo & 3 == 3 {
        decode32(u32::from(lo) | u32::from(hi()) << 16)
    } else {
        decode16(lo)
    }
}

fn decode32(insn: u32) -> Option<Access> {
    let f3 = (insn >> 12) & 7;
    let rs1 = ((insn >> 15) & 31) as u8;
    match insn & 0x7f {
        // LOAD: LB LH LW LD LBU LHU LWU
        0x03 if f3 != 7 => Some(Access {
            store: false,
            width: 1 << (f3 & 3),
            signed: f3 < 4,
            reg: ((insn >> 7) & 31) as u8,
            base: rs1,
            offset: i64::from((insn as i32) >> 20),
            len: 4,
        }),
        // STORE: SB SH SW SD
        0x23 if f3 < 4 => Some(Access {
            store: true,
            width: 1 << f3,
            signed: false,
            reg: ((insn >> 20) & 31) as u8,
            base: rs1,
            offset: i64::from(((insn & 0xfe00_0000) as i32) >> 20 | ((insn >> 7) & 31) as i32),
            len: 4,
        }),
        _ => None,
    }
}

fn decode16(c: u16) -> Option<Access> {
    let c = u32::from(c);
    let bit = |hi: u32, lo: u32| (c >> lo) & ((1 << (hi - lo + 1)) - 1);
    let f3 = c >> 13;
    let access = |store: bool, width: u8, reg: u32, base: u32, offset: u32| Access {
        store,
        width,
        signed: !store,
        reg: reg as u8,
        base: base as u8,
        offset: i64::from(offset),
        len: 2,
    };
    // the unprivileged spec, RVC chapter (RV64): quadrant 0 = rs1'/rd' (x8..x15), quadrant 2 = sp-relative
    match (c & 3, f3) {
        // C.LW / C.SW: uimm[5:3] = 12:10, [2] = 6, [6] = 5
        (0, 2 | 6) => Some(access(
            f3 == 6,
            4,
            8 + bit(4, 2),
            8 + bit(9, 7),
            bit(12, 10) << 3 | bit(6, 6) << 2 | bit(5, 5) << 6,
        )),
        // C.LD / C.SD: uimm[5:3] = 12:10, [7:6] = 6:5
        (0, 3 | 7) => Some(access(
            f3 == 7,
            8,
            8 + bit(4, 2),
            8 + bit(9, 7),
            bit(12, 10) << 3 | bit(6, 5) << 6,
        )),
        // C.LWSP: uimm[5] = 12, [4:2] = 6:4, [7:6] = 3:2; rd != 0
        (2, 2) if bit(11, 7) != 0 => Some(access(
            false,
            4,
            bit(11, 7),
            2,
            bit(12, 12) << 5 | bit(6, 4) << 2 | bit(3, 2) << 6,
        )),
        // C.LDSP: uimm[5] = 12, [4:3] = 6:5, [8:6] = 4:2; rd != 0
        (2, 3) if bit(11, 7) != 0 => Some(access(
            false,
            8,
            bit(11, 7),
            2,
            bit(12, 12) << 5 | bit(6, 5) << 3 | bit(4, 2) << 6,
        )),
        // C.SWSP: uimm[5:2] = 12:9, [7:6] = 8:7
        (2, 6) => Some(access(
            true,
            4,
            bit(6, 2),
            2,
            bit(12, 9) << 2 | bit(8, 7) << 6,
        )),
        // C.SDSP: uimm[5:3] = 12:10, [8:6] = 9:7
        (2, 7) => Some(access(
            true,
            8,
            bit(6, 2),
            2,
            bit(12, 10) << 3 | bit(9, 7) << 6,
        )),
        _ => None,
    }
}

/// Checks the decoder on known encodings; Err names the first wrong one. The model trusts it for every access.
pub(crate) fn self_check() -> Result<(), String> {
    let a = |store, width, signed, reg, base, offset, len| {
        Some(Access {
            store,
            width,
            signed,
            reg,
            base,
            offset,
            len,
        })
    };
    // encodings: a QiLai host dump (`sd s3,0(s2)`) and GNU objdump forms of common prologue / frame insns
    let cases = [
        (
            0x0139_3023u32,
            "sd s3,0(s2)",
            a(true, 8, false, 19, 18, 0, 4),
        ),
        (
            0xfef4_2623,
            "sw a5,-20(s0)",
            a(true, 4, false, 15, 8, -20, 4),
        ),
        (0xffc4_2783, "lw a5,-4(s0)", a(false, 4, true, 15, 8, -4, 4)),
        (0x0081_3503, "ld a0,8(sp)", a(false, 8, true, 10, 2, 8, 4)),
        (0xe406, "c.sdsp ra,8(sp)", a(true, 8, false, 1, 2, 8, 2)),
        (0x60a2, "c.ldsp ra,8(sp)", a(false, 8, true, 1, 2, 8, 2)),
        (0xe588, "c.sd a0,8(a1)", a(true, 8, false, 10, 11, 8, 2)),
        (0xff01_0113, "addi sp,sp,-16", None),
        (0x00b6_352f, "amoadd.d a0,a1,(a2)", None),
        (0x00a1_3427, "fsd fa0,8(sp)", None),
        (0x1141, "c.addi sp,-16", None),
    ];
    for (insn, text, want) in cases {
        let got = decode(insn as u16, || (insn >> 16) as u16);
        if got != want {
            return Err(format!("{text}: {got:?}"));
        }
    }
    Ok(())
}
