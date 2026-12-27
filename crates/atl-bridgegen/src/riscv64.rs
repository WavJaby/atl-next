// SPDX-License-Identifier: AGPL-3.0-or-later
//! riscv64 down shells of the QEMU engine (Q6-4; interface: down.rs). Host calling convention: RISC-V psABI LP64D -- integer arguments in a0..a7, float/double in fa0..fa7, the rest on the stack from the caller's sp (no return address on the stack: `ra` holds it), results in a0 / fa0; s0 and ra callee-saved; t0, t1 free scratch.
//! The shell template is assembled with `.option norvc`, so its code is exactly four 4-byte instructions whatever the target's C extension, and the literals land at +16 / +24; `.option push` / `pop` restore the assembler state for the rest of the crate.

use std::fmt::Write;

use crate::down::{DownBackend, FP_REGS, HostAbi};

/// LP64D integer argument registers a0..a7, all stored.
const INT_REGS: usize = 8;

/// Bytes of the stored argument registers: a0..a7, then fa0..fa7.
const REGS: usize = 8 * (INT_REGS + FP_REGS);
/// The entry's frame: the registers, then saved s0 and ra; a multiple of 16 (psABI stack alignment).
const FRAME: usize = REGS + 16;
const _: () = assert!(FRAME.is_multiple_of(16));

/// The shell template, then the entry's label: `t1` = the shell's own address, so the literals are `16(t1)` / `24(t1)`; `t1` then carries the slot pointer into the entry.
const TEMPLATE: &str = "\
.text
.option push
.option norvc
.p2align 4
.hidden atl_nb_down_shell, atl_nb_down_shell_end, atl_nb_down_entry
.globl atl_nb_down_shell, atl_nb_down_shell_end, atl_nb_down_entry
atl_nb_down_shell:
    auipc t1, 0
    ld t0, 16(t1)
    ld t1, 24(t1)
    jr t0
    .quad 0
    .quad 0
atl_nb_down_shell_end:
";

/// The riscv64 backend (down.rs [`crate::down::backend`]).
pub const DOWN: DownBackend = DownBackend {
    att_syntax: false,
    abi: HostAbi {
        int_lanes: INT_REGS,
        fp_to_int: true,
        sign_extend_word: true,
        nan_box_f32: true,
    },
    entries_asm: down_entries_asm,
};

/// Assembly for the down-shell template and entry. The template (`atl_nb_down_shell`, down.rs [`crate::down::SHELL_LEN`] bytes) is `auipc t1, 0; ld t0, 16(t1); ld t1, 24(t1); jr t0`, then the literals entry (+16) and slot (+24): PC-relative, so a copy anywhere works (after an instruction-cache flush). The entry stores a0..a7, then fa0..fa7 (`fsd`) on its frame and calls `atl_nb_down_dispatch(slot, frame, stack)`, stack = the caller's sp, where its stack arguments start; the answer is already in a0 and fa0 (psABI: a struct of one integer and one fp member). Uses t0, t1 and its frame; s0 (frame pointer = the caller's sp) and ra are saved and restored. `drop_stack` / `swap_v`: the breaks (down.rs [`DownBackend::entries_asm`]).
pub fn down_entries_asm(drop_stack: bool, swap_v: bool) -> String {
    let mut s = String::from(TEMPLATE);
    write!(
        s,
        "atl_nb_down_entry:\n    addi sp, sp, -{FRAME}\n    sd ra, {}(sp)\n    sd s0, {REGS}(sp)\n    addi s0, sp, {FRAME}\n",
        REGS + 8
    )
    .expect("writing to a String");
    for i in 0..INT_REGS {
        writeln!(s, "    sd a{i}, {}(sp)", 8 * i).expect("writing to a String");
    }
    for i in 0..FP_REGS {
        let src = if swap_v && i < 2 { 1 - i } else { i };
        writeln!(s, "    fsd fa{src}, {}(sp)", 8 * (INT_REGS + i)).expect("writing to a String");
    }
    // the caller's first stack argument is at its sp (= s0); `drop_stack` starts one word later
    let stack = if drop_stack {
        "addi a2, s0, 8"
    } else {
        "mv a2, s0"
    };
    write!(
        s,
        "    mv a0, t1\n    mv a1, sp\n    {stack}\n    call atl_nb_down_dispatch\n    ld s0, {REGS}(sp)\n    ld ra, {}(sp)\n    addi sp, sp, {FRAME}\n    ret\n.option pop\n",
        REGS + 8
    )
    .expect("writing to a String");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No break: the whole text, written out by hand from the psABI (a0..a7 at 0, fa0..fa7 at 64, s0 at 128, ra at 136, frame 144; the first stack argument at the caller's sp = s0); the template's literals at +16 / +24 = four 4-byte instructions past `auipc`'s own address. Expected text is a literal, never the emitter's output.
    #[test]
    fn template_and_entry_are_the_psabi_sequence() {
        let want = "\
.text
.option push
.option norvc
.p2align 4
.hidden atl_nb_down_shell, atl_nb_down_shell_end, atl_nb_down_entry
.globl atl_nb_down_shell, atl_nb_down_shell_end, atl_nb_down_entry
atl_nb_down_shell:
    auipc t1, 0
    ld t0, 16(t1)
    ld t1, 24(t1)
    jr t0
    .quad 0
    .quad 0
atl_nb_down_shell_end:
atl_nb_down_entry:
    addi sp, sp, -144
    sd ra, 136(sp)
    sd s0, 128(sp)
    addi s0, sp, 144
    sd a0, 0(sp)
    sd a1, 8(sp)
    sd a2, 16(sp)
    sd a3, 24(sp)
    sd a4, 32(sp)
    sd a5, 40(sp)
    sd a6, 48(sp)
    sd a7, 56(sp)
    fsd fa0, 64(sp)
    fsd fa1, 72(sp)
    fsd fa2, 80(sp)
    fsd fa3, 88(sp)
    fsd fa4, 96(sp)
    fsd fa5, 104(sp)
    fsd fa6, 112(sp)
    fsd fa7, 120(sp)
    mv a0, t1
    mv a1, sp
    mv a2, s0
    call atl_nb_down_dispatch
    ld s0, 128(sp)
    ld ra, 136(sp)
    addi sp, sp, 144
    ret
.option pop
";
        assert_eq!(down_entries_asm(false, false), want);
    }

    /// Break `down_drop_stack`: the first stack word read is the caller's second. Break `down_swap_v`: fa1 lands in v[0], fa0 in v[1].
    #[test]
    fn breaks_move_one_lane_each() {
        let d = down_entries_asm(true, false);
        assert!(d.contains("    mv a1, sp\n    addi a2, s0, 8\n    call"));
        let v = down_entries_asm(false, true);
        assert!(v.contains("    fsd fa1, 64(sp)\n    fsd fa0, 72(sp)\n"));
    }
}
