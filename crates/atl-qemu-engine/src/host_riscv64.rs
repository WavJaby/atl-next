// SPDX-License-Identifier: AGPL-3.0-or-later
//! riscv64 host: completes a misaligned scalar load/store of translated code that the host refused with an access fault, so a legal guest access never reaches the guest as a fault.
//! Why: a hart may raise a load/store ACCESS fault (scause 5/7, not the address-misaligned trap Linux emulates) for a misaligned access to device / PCIe memory. Measured on an Andes AX45MP: TCG `sd` at addr % 8 == 4 into a `rw-s` /dev/dri amdgpu BO mapping (an AArch64 `st1 {v0.4s}` at 12-byte stride). Linux reports it as SIGSEGV SEGV_ACCERR with si_addr = epc (`do_trap_load_fault` / `do_trap_store_fault`).
//! Signature, all from the fault itself: SEGV_ACCERR, si_addr == host pc, the insn at pc a scalar integer load/store, its address not aligned to its width. A page-permission fault reports si_addr = the data address -> never taken. No mapping test (/proc/self/maps): the access-fault signature already names the hardware cause, and the split is correct for any memory the aligned pieces may touch.
//! Covered: what TCG's riscv backend emits for guest memory (tcg/riscv `tcg_out_qemu_ld/st`: LB..LD, LBU..LWU, SB..SD; no FP, vector or AMO), plus the RVC integer forms. AMO / LR / SC are not split (atomicity), nor FP or vector accesses.
//! Risk: an aligned piece the region also refuses faults again with every signal blocked -> the kernel ends the process by SIGSEGV (unsplit, the guest got the fault).
//! Zero cost when nothing faults: runs only inside the fault handler.

use std::os::raw::c_void;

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

/// Naturally aligned pieces covering `width` bytes at `addr`, largest first that the address allows: (address, size). At most 4 (8 bytes at addr % 8 == 1).
pub(crate) fn pieces(addr: usize, width: usize) -> impl Iterator<Item = (usize, usize)> {
    let end = addr + width;
    let mut at = addr;
    std::iter::from_fn(move || {
        if at >= end {
            return None;
        }
        let mut size = 8;
        while !at.is_multiple_of(size) || at + size > end {
            size /= 2;
        }
        let piece = (at, size);
        at += size;
        Some(piece)
    })
}

/// Completes `a` on the register file `x` (`x[0]` = pc, `x[1..32]` = x1..x31: the Linux riscv `gregs` layout) when its address is misaligned: aligned pieces, little-endian, then pc steps past the insn. False when aligned (the refusal has another cause): nothing touched.
///
/// # Safety
/// The address `a` names must be valid for the access in the pieces' sizes.
pub(crate) unsafe fn complete(x: &mut [u64; 32], a: Access) -> bool {
    let reg = |r: u8| if r == 0 { 0 } else { x[usize::from(r)] };
    let addr = reg(a.base).wrapping_add(a.offset as u64) as usize;
    let width = usize::from(a.width);
    if addr.is_multiple_of(width) {
        return false;
    }
    if a.store {
        let v = reg(a.reg);
        for (at, size) in pieces(addr, width) {
            let part = v >> ((at - addr) * 8);
            // SAFETY: the caller's: at is size-aligned inside the access.
            unsafe {
                match size {
                    1 => (at as *mut u8).write_volatile(part as u8),
                    2 => (at as *mut u16).write_volatile(part as u16),
                    _ => (at as *mut u32).write_volatile(part as u32),
                }
            }
        }
    } else {
        let mut v = 0u64;
        for (at, size) in pieces(addr, width) {
            // SAFETY: the caller's: at is size-aligned inside the access.
            let part = unsafe {
                match size {
                    1 => u64::from((at as *const u8).read_volatile()),
                    2 => u64::from((at as *const u16).read_volatile()),
                    _ => u64::from((at as *const u32).read_volatile()),
                }
            };
            v |= part << ((at - addr) * 8);
        }
        if a.signed && width < 8 {
            let shift = 64 - width * 8;
            v = (((v << shift) as i64) >> shift) as u64;
        }
        if a.reg != 0 {
            x[usize::from(a.reg)] = v;
        }
    }
    x[0] = x[0].wrapping_add(u64::from(a.len));
    true
}

/// The fault handler's entry: true when this delivery was a host access fault on a misaligned scalar access at the host pc and it is now complete (resume at the stepped pc). False -> the unchanged path.
///
/// # Safety
/// `info` / `uc` are the kernel's siginfo / ucontext of this delivery, and the host pc is translated code (readable).
#[cfg(target_arch = "riscv64")]
pub(crate) unsafe fn complete_refused(info: *mut libc::siginfo_t, uc: *mut c_void) -> bool {
    // SAFETY: the caller's: this delivery's siginfo and ucontext.
    let (code, addr, x) = unsafe {
        (
            (*info).si_code,
            (*info).si_addr() as usize,
            &mut (*uc.cast::<libc::ucontext_t>()).uc_mcontext.__gregs,
        )
    };
    let pc = x[libc::REG_PC] as usize;
    if code != crate::SEGV_ACCERR || addr != pc {
        return false;
    }
    // SAFETY: pc is the translated insn that just executed (readable code buffer).
    let lo = unsafe { (pc as *const u16).read() };
    // SAFETY: as for lo; decode reads it only for a 32-bit insn, whose second halfword is code too.
    let hi = || unsafe { ((pc + 2) as *const u16).read() };
    let Some(a) = decode(lo, hi) else {
        return false;
    };
    // SAFETY: the guest's own access, which QEMU translated after its guest permission check; only the alignment differs.
    unsafe { complete(x, a) }
}

/// Not a riscv64 host: no host access fault of this kind.
#[cfg(not(target_arch = "riscv64"))]
pub(crate) unsafe fn complete_refused(_: *mut libc::siginfo_t, _: *mut c_void) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d32(insn: u32) -> Option<Access> {
        decode(insn as u16, || (insn >> 16) as u16)
    }

    fn d16(insn: u16) -> Option<Access> {
        decode(insn, || panic!("an RVC insn reads no second halfword"))
    }

    // encodings: the measured ademo host dump (`sd s3,0(s2)` = 3023 0139) and GNU objdump forms of common prologue / frame insns
    #[test]
    fn decodes_the_scalar_forms() {
        let sd = Access {
            store: true,
            width: 8,
            signed: false,
            reg: 19,
            base: 18,
            offset: 0,
            len: 4,
        };
        assert_eq!(d32(0x0139_3023), Some(sd));
        let sw = Access {
            store: true,
            width: 4,
            signed: false,
            reg: 15,
            base: 8,
            offset: -20,
            len: 4,
        };
        assert_eq!(d32(0xfef4_2623), Some(sw));
        let lw = Access {
            store: false,
            width: 4,
            signed: true,
            reg: 15,
            base: 8,
            offset: -4,
            len: 4,
        };
        assert_eq!(d32(0xffc4_2783), Some(lw));
        // ld a0,8(sp)
        let ld = Access {
            store: false,
            width: 8,
            signed: true,
            reg: 10,
            base: 2,
            offset: 8,
            len: 4,
        };
        assert_eq!(d32(0x0081_3503), Some(ld));
        // c.sdsp ra,8(sp)
        let sdsp = Access {
            store: true,
            width: 8,
            signed: false,
            reg: 1,
            base: 2,
            offset: 8,
            len: 2,
        };
        assert_eq!(d16(0xe406), Some(sdsp));
        // c.ldsp ra,8(sp)
        let ldsp = Access {
            store: false,
            width: 8,
            signed: true,
            reg: 1,
            base: 2,
            offset: 8,
            len: 2,
        };
        assert_eq!(d16(0x60a2), Some(ldsp));
        // c.sd a0,8(a1)
        let csd = Access {
            store: true,
            width: 8,
            signed: false,
            reg: 10,
            base: 11,
            offset: 8,
            len: 2,
        };
        assert_eq!(d16(0xe588), Some(csd));
    }

    #[test]
    fn declines_what_is_not_a_scalar_access() {
        // addi sp,sp,-16; amoadd.d a0,a1,(a2); fsd fa0,8(sp); c.addi sp,-16 (0x1141)
        assert_eq!(d32(0xff01_0113), None);
        assert_eq!(d32(0x00b6_352f), None);
        assert_eq!(d32(0x00a1_3427), None);
        assert_eq!(d16(0x1141), None);
    }

    #[test]
    fn pieces_are_naturally_aligned() {
        let got: Vec<_> = pieces(0x1004, 8).collect();
        assert_eq!(got, [(0x1004, 4), (0x1008, 4)]);
        let got: Vec<_> = pieces(0x1002, 8).collect();
        assert_eq!(got, [(0x1002, 2), (0x1004, 4), (0x1008, 2)]);
        let got: Vec<_> = pieces(0x1001, 8).collect();
        assert_eq!(got, [(0x1001, 1), (0x1002, 2), (0x1004, 4), (0x1008, 1)]);
    }

    #[repr(align(8))]
    struct Buf([u8; 24]);

    fn regs(pc: u64) -> [u64; 32] {
        let mut x = [0u64; 32];
        x[0] = pc;
        x
    }

    #[test]
    fn a_misaligned_store_completes_and_steps_pc() {
        let mut buf = Buf([0; 24]);
        let base = buf.0.as_mut_ptr() as u64;
        let mut x = regs(0x4000);
        x[18] = base + 4; // the measured case: mod 8 = 4
        x[19] = 0x1122_3344_5566_7788;
        let before = x;
        // SAFETY: the access lies inside buf.
        assert!(unsafe { complete(&mut x, d32(0x0139_3023).expect("sd")) });
        assert_eq!(
            buf.0[4..12],
            [0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(buf.0[..4], [0; 4]);
        assert_eq!(buf.0[12..], [0; 12]);
        assert_eq!(x[0], 0x4004);
        assert_eq!(x[1..], before[1..]);
    }

    #[test]
    fn a_misaligned_load_sign_extends_and_rvc_steps_two() {
        let mut buf = Buf([0; 24]);
        buf.0[3..7].copy_from_slice(&[0x01, 0x00, 0x00, 0x80]);
        let base = buf.0.as_mut_ptr() as u64;
        let mut x = regs(0x4000);
        x[8] = base + 7; // lw a5,-4(s0) -> base + 3
        // SAFETY: the access lies inside buf.
        assert!(unsafe { complete(&mut x, d32(0xffc4_2783).expect("lw")) });
        assert_eq!(x[15], 0xffff_ffff_8000_0001);
        assert_eq!(x[0], 0x4004);

        buf.0[9..17].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let mut x = regs(0x5000);
        x[2] = base + 1; // c.ldsp ra,8(sp) -> base + 9
        // SAFETY: the access lies inside buf.
        assert!(unsafe { complete(&mut x, d16(0x60a2).expect("c.ldsp")) });
        assert_eq!(x[1], 0x0102_0304_0506_0708);
        assert_eq!(x[0], 0x5002);
    }

    #[test]
    fn an_aligned_access_and_x0_are_left_alone() {
        let mut buf = Buf([0; 24]);
        let base = buf.0.as_mut_ptr() as u64;
        let mut x = regs(0x4000);
        x[18] = base + 8;
        x[19] = u64::MAX;
        // SAFETY: nothing is accessed when aligned.
        assert!(!unsafe { complete(&mut x, d32(0x0139_3023).expect("sd")) });
        assert_eq!(buf.0, [0; 24]);
        assert_eq!(x[0], 0x4000);

        // sd x0,4(s2) = 0x00093223: x0 stores zero, not the pc in x[0]
        buf.0 = [0xff; 24];
        let mut x = regs(0x4000);
        x[18] = base;
        // SAFETY: the access lies inside buf.
        assert!(unsafe { complete(&mut x, d32(0x0009_3223).expect("sd x0")) });
        assert_eq!(buf.0[4..12], [0; 8]);
    }
}
