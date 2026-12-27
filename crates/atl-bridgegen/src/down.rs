// SPDX-License-Identifier: AGPL-3.0-or-later
//! Down shells of the QEMU engine (host->guest, Q6-4), one generator interface with a backend per host ISA ([`backend`]): x86_64 SysV (`x86.rs`), riscv64 LP64D (`riscv64.rs`).
//! A down shell is runtime-copied bytes: a template assembled once (`atl_nb_down_shell`..`atl_nb_down_shell_end`, [`SHELL_LEN`] bytes) whose position-independent code loads two 8-byte literals stored after it -- the entry address ([`SHELL_ENTRY_AT`]) and the shell's `DownSlot` pointer ([`SHELL_SLOT_AT`]) -- and jumps to the entry with the slot pointer in a scratch register. The engine copies the template into its code chunks (atl-native-bridge engine/code_chunk.rs) and writes the two literals, so no shell count is fixed at build time (berberis' `CodePool` is unbounded too).
//! The entry stores the host call's argument registers on its own frame ([`HostAbi::int_lanes`] integer ones, then [`FP_REGS`] fp ones) and calls `atl_nb_down_dispatch(slot, frame, stack)` (atl-native-bridge engine/dispatch.rs), `stack` = the address of the caller's first stack argument. The signature is known to the slot, not to the entry, so the stack arguments are read in place, exactly as many as the signature has: no bound on their count. The dispatch answers in the integer and the fp result register, which the entry passes on.
//! What differs per host beyond the asm is [`HostAbi`]: how dispatch.rs reads the host image and shapes the answer. build.rs writes [`DownBackend::entries_asm`] (`down.s`, assembled by place.rs `global_asm!`) and [`abi_rust`] (`down_abi.rs`).

/// Bytes of the shell template: 16 bytes of code (x86_64 `movq` + `jmp *` = 13, int3-padded; riscv64 four uncompressed instructions), then the two literals.
pub const SHELL_LEN: usize = 32;
/// Offset of the entry-address literal in a shell.
pub const SHELL_ENTRY_AT: usize = 16;
/// Offset of the `DownSlot` pointer literal in a shell; the entry passes it as `atl_nb_down_dispatch`'s first argument.
pub const SHELL_SLOT_AT: usize = 24;

/// Fp argument registers the entry stores: SysV %xmm0..7, LP64D fa0..fa7.
pub const FP_REGS: usize = 8;

/// The host calling convention's rules dispatch.rs applies to a call's registers and stack words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostAbi {
    /// integer argument registers, the frame's first words: SysV 6 (%rdi..%r9), LP64D 8 (a0..a7)
    pub int_lanes: usize,
    /// a float or double past the fp argument registers takes a free integer register before the stack (RISC-V psABI: "passed according to the integer calling convention")
    pub fp_to_int: bool,
    /// an integer of 32 bits or less, argument or result, is widened by its type to 32 bits, then sign-extended to 64 (RISC-V psABI); false: zeros above the 32
    pub sign_extend_word: bool,
    /// a float result is NaN-boxed (upper 32 bits all ones; RISC-V F/D: a non-boxed value reads as the canonical NaN); AArch64 writes s0 with zero upper bits
    pub nan_box_f32: bool,
}

/// One host ISA's down-shell generator.
#[derive(Clone, Copy, Debug)]
pub struct DownBackend {
    /// its text is AT&T syntax: the engine assembles it with `options(att_syntax)` (atl-native-bridge build.rs cfg `atl_nb_down_att`), otherwise with default options
    pub att_syntax: bool,
    pub abi: HostAbi,
    /// the shell template and the entry as assembly text for the engine's `global_asm!`, with the breaks `down_drop_stack` (stack words start one word late) and `down_swap_v` (fp argument registers 0 and 1 exchanged on entry): `(drop_stack, swap_v)`
    pub entries_asm: fn(bool, bool) -> String,
}

/// The down-shell backend of host ISA `arch` (arches.toml key); None where no backend is written.
pub fn backend(arch: &str) -> Option<DownBackend> {
    match arch {
        "x86_64" => Some(crate::x86::DOWN),
        "riscv64" => Some(crate::riscv64::DOWN),
        _ => None,
    }
}

/// `down_abi.rs`: the shell template's layout and the host ABI rules dispatch.rs reads (`HOST_INT_LANES` and `HOST_FP_LANES` shape its frame struct).
pub fn abi_rust(b: &DownBackend) -> String {
    let a = b.abi;
    format!(
        "pub const SHELL_LEN: usize = {SHELL_LEN};\n\
         pub const SHELL_ENTRY_AT: usize = {SHELL_ENTRY_AT};\n\
         pub const SHELL_SLOT_AT: usize = {SHELL_SLOT_AT};\n\
         pub const HOST_INT_LANES: usize = {};\n\
         pub const HOST_FP_TO_INT: bool = {};\n\
         pub const HOST_SIGN_EXTEND_WORD: bool = {};\n\
         pub const HOST_NAN_BOX_F32: bool = {};\n\
         pub const HOST_FP_LANES: usize = {FP_REGS};\n",
        a.int_lanes, a.fp_to_int, a.sign_extend_word, a.nan_box_f32
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backends_by_arch() {
        assert_eq!(backend("x86_64").map(|b| b.abi.int_lanes), Some(6));
        assert_eq!(backend("riscv64").map(|b| b.abi.int_lanes), Some(8));
        assert!(backend("arm64").is_none());
    }

    #[test]
    fn abi_rust_names_every_rule() {
        let s = abi_rust(&crate::riscv64::DOWN);
        assert!(s.contains("SHELL_LEN: usize = 32;"));
        assert!(s.contains("SHELL_ENTRY_AT: usize = 16;"));
        assert!(s.contains("SHELL_SLOT_AT: usize = 24;"));
        assert!(s.contains("HOST_INT_LANES: usize = 8;"));
        assert!(s.contains("HOST_FP_TO_INT: bool = true;"));
    }
}
