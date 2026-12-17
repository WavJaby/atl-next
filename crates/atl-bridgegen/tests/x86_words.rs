// SPDX-License-Identifier: AGPL-3.0-or-later
//! x86-64 encodings against the Intel SDM Vol. 2 forms (MOVABS REX.W B8+rd io, JMP FF /4 with REX.B, CALL E8 cd, INT3 CC), checked with GNU as 2.44 + objdump. Expected values are literals, never the emitter's output.

use atl_bridgegen::x86::{constants_rust, down_stub, entries_asm, jump};

#[test]
fn jump_is_movabs_r11_then_jmp_r11() {
    // movabs $0x1122334455667788, %r11 = 49 bb 88 77 66 55 44 33 22 11; jmp *%r11 = 41 ff e3
    assert_eq!(
        jump(0x1122_3344_5566_7788),
        [
            0x49, 0xBB, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x41, 0xFF, 0xE3
        ]
    );
}

#[test]
fn down_stub_is_push_two_movabs_then_jmp_r11_then_int3() {
    // push $kind = 68 + imm32; movabs $target, %r10 = 49 ba + imm64; movabs $entry, %r11 = 49 bb + imm64; jmp *%r11 = 41 ff e3; int3 = cc to 32 bytes
    assert_eq!(
        down_stub(0x0403_0201, 0x1122_3344_5566_7788, 0x8877_6655_4433_2211),
        [
            0x68, 0x01, 0x02, 0x03, 0x04, //
            0x49, 0xBA, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, //
            0x49, 0xBB, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, //
            0x41, 0xFF, 0xE3, 0xCC, 0xCC, 0xCC, 0xCC,
        ]
    );
}

#[test]
fn templates_are_the_zero_immediate_forms() {
    let src = constants_rust();
    assert!(
        src.contains(
            "pub const JUMP: [u8; 13] = [0x49, 0xbb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0xff, 0xe3];"
        ),
        "{src}"
    );
    // push $0 (68 + imm32), movabs $0, %r10, movabs $0, %r11, jmp *%r11, int3 x4 to 32 bytes; offsets: kind after the 1-byte 68, target after 5 + 2, entry after 7 + 8 + 2
    assert!(
        src.contains(
            "pub const DOWN: [u8; 32] = [0x68, 0x00, 0x00, 0x00, 0x00, 0x49, 0xba, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0xbb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0xff, 0xe3, 0xcc, 0xcc, 0xcc, 0xcc];"
        ),
        "{src}"
    );
    for want in [
        "pub const DOWN_LEN: usize = 32;",
        "pub const DOWN_KIND_AT: usize = 1;",
        "pub const DOWN_TARGET_AT: usize = 7;",
        "pub const DOWN_ENTRY_AT: usize = 17;",
    ] {
        assert!(src.contains(want), "{want}\n{src}");
    }
    assert!(
        src.contains("pub const STUB_PREFIX: [u8; 2] = [0x49, 0xbb];"),
        "{src}"
    );
    assert!(
        src.contains("pub const HOOK_PLACEHOLDER: [u8; 2] = [0x0f, 0x0b];"),
        "{src}"
    );
}

#[test]
fn entries_text_layout() {
    // slot k at pool + 8k: `e8`, then rel32 = target - (slot + 5) written as `target - . - 4` (`.` = slot + 1)
    let want = concat!(
        ".text\n",
        ".globl atl_nb_cross_to_host\n",
        ".type atl_nb_cross_to_host,@function\n",
        "atl_nb_cross_to_host:\n",
        "    pop %r11\n",
        "    lea atl_nb_host_thunks+5(%rip), %r10\n",
        "    sub %r10, %r11\n",
        "    lea atl_nb_host_targets(%rip), %r10\n",
        "    mov (%r10,%r11), %r11\n",
        "    jmp atl_nb_up\n",
        ".size atl_nb_cross_to_host, .-atl_nb_cross_to_host\n",
        ".globl atl_nb_object_up\n",
        ".type atl_nb_object_up,@function\n",
        "atl_nb_object_up:\n",
        "    pop %r11\n",
        "    lea atl_nb_object_stubs+5(%rip), %r10\n",
        "    sub %r10, %r11\n",
        "    mov 8(%rdi), %rdi\n",
        "    mov (%rdi), %r10\n",
        "    mov (%r10,%r11), %r11\n",
        "    jmp atl_nb_up\n",
        ".size atl_nb_object_up, .-atl_nb_object_up\n",
        ".p2align 3\n",
        ".globl atl_nb_host_thunks\n",
        "atl_nb_host_thunks:\n",
        "    .byte 0xe8\n",
        "    .long atl_nb_cross_to_host - . - 4\n",
        "    .p2align 3\n",
        "    .byte 0xe8\n",
        "    .long atl_nb_cross_to_host - . - 4\n",
        "    .p2align 3\n",
        ".p2align 3\n",
        ".globl atl_nb_object_stubs\n",
        "atl_nb_object_stubs:\n",
        "    .byte 0xe8\n",
        "    .long atl_nb_object_up - . - 4\n",
        "    .p2align 3\n",
    );
    assert_eq!(entries_asm(2, 1, 0, false), want);
}

#[test]
fn displacement_break_is_one_byte_short() {
    // disp_bias 1: `target - . - 3` gives rel32 = target - (slot + 4), so the call lands at target + 1
    let text = entries_asm(1, 1, 1, false);
    assert!(
        text.contains("    .long atl_nb_cross_to_host - . - 3\n"),
        "{text}"
    );
    assert!(
        text.contains("    .long atl_nb_object_up - . - 3\n"),
        "{text}"
    );
    assert!(!text.contains("- 4\n"), "{text}");
}

#[test]
#[should_panic(expected = "leaves no displacement end")]
fn bias_past_the_displacement_is_refused() {
    // CALL_LEN 5: a bias of 4 would leave the displacement with no bytes to its end
    entries_asm(1, 1, 4, false);
}

#[test]
fn counted_shells_save_restore_and_call_the_counter() {
    // literal layout, not the emitter's constants: 216 B save area (rdi, rsi, rdx, rcx, r8, r9, rax at 0..56, %r11 at 56, the index at 64, xmm0-7 at 72..200, the entry %rdi at 200, 8 B pad); rsp is 8 mod 16 after the pop, so 216 B keeps it 16-aligned at the call
    let text = entries_asm(2, 1, 0, true);
    assert!(
        text.contains(".hidden atl_nb_count_host, atl_nb_count_object\n"),
        "{text}"
    );
    assert_eq!(text.matches("    sub $216, %rsp\n").count(), 2, "{text}");
    assert_eq!(text.matches("    add $216, %rsp\n").count(), 2, "{text}");
    // the entry %rdi saved before the body, passed as the counter's third argument
    assert_eq!(
        text.matches("    mov %rdi, 200(%rsp)\n").count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("    mov 200(%rsp), %rdx\n").count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("    call atl_nb_count_host\n").count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches("    call atl_nb_count_object\n").count(),
        1,
        "{text}"
    );
    assert!(text.contains("    shr $3, %rdi\n"), "{text}");
    assert!(text.contains("    movups %xmm7, 184(%rsp)\n"), "{text}");
    assert!(text.contains("    movups 184(%rsp), %xmm7\n"), "{text}");
    // 8 saves (`movups %xmmN, off(%rsp)`) + 8 restores (`movups off(%rsp), %xmmN`) per shell, two shells: every movups line starts with the same prefix
    assert_eq!(text.matches("    movups ").count(), 32, "{text}");
    assert_eq!(text.matches("    movups %xmm").count(), 16, "{text}");
    // the plain shells: no counter, no save area
    let plain = entries_asm(2, 1, 0, false);
    assert!(
        !plain.contains("count") && !plain.contains("$200"),
        "{plain}"
    );
}
