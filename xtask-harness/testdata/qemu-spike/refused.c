// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest side of the refused-access gate (crates/atl-qemu-engine/tests/refused.rs), one source for both guests: aarch64 and armv7 (Arm mode).
// _start hands the host the table below through the BOOT trap; the host then calls the functions on attached CPUs. Trap immediates: crates/atl-qemu-engine/src/trap.rs.
// Every accessor is one memory instruction on the refusing range (x0/r0), plus plain accesses to ordinary memory (x1/r1).
#include <signal.h>
#include <stdint.h>
#include <ucontext.h>

typedef uintptr_t word;

#define FN(name, body)                                                                               \
    __asm__(".pushsection .text\n" MODE ".p2align 2\n.globl " #name "\n.type " #name ",%function\n" \
            #name ":\n" body "\n" RET "\n.popsection\n");                                           \
    void name(void);

#ifdef __aarch64__
#define MODE ""
#define RET "ret"
#define SVC_RET "svc #0x7a11"
#define BOOT "adrp x0, table\n add x0, x0, :lo12:table\n adrp x1, fx_ret_stub\n add x1, x1, :lo12:fx_ret_stub\n svc #0x7a13"

// loop(dst, count, stride): the measured site, st1 {v0.4s} at a 12-byte stride; pass i stores the words 4i, 4i+1, 4i+2, 4i+3
FN(fx_loop, "movi v1.4s, #4\n mov w3, #0\n mov v0.s[0], w3\n mov w3, #1\n mov v0.s[1], w3\n mov w3, #2\n"
            "mov v0.s[2], w3\n mov w3, #3\n mov v0.s[3], w3\n"
            "1: st1 {v0.4s}, [x0], x2\n add v0.4s, v0.4s, v1.4s\n subs x1, x1, #1\n b.ne 1b")

// the same loop, a site of its own (threads gate)
FN(fx_loop_mt, "movi v1.4s, #4\n mov w3, #0\n mov v0.s[0], w3\n mov w3, #1\n mov v0.s[1], w3\n mov w3, #2\n"
               "mov v0.s[2], w3\n mov w3, #3\n mov v0.s[3], w3\n"
               "1: st1 {v0.4s}, [x0], x2\n add v0.4s, v0.4s, v1.4s\n subs x1, x1, #1\n b.ne 1b")

FN(st_h, "ldr w2, [x1]\n strh w2, [x0]")
FN(st_w, "ldr w2, [x1]\n str w2, [x0]")
FN(st_x, "ldr x2, [x1]\n str x2, [x0]")
FN(st_q, "ldr q0, [x1]\n str q0, [x0]")
FN(st_pw, "ldp w2, w3, [x1]\n stp w2, w3, [x0]")
FN(st_px, "ldp x2, x3, [x1]\n stp x2, x3, [x0]")
FN(st_pq, "ldp q0, q1, [x1]\n stp q0, q1, [x0]")
FN(st_v8h, "ldr q0, [x1]\n st1 {v0.8h}, [x0]")
FN(st_v4s, "ldr q0, [x1]\n st1 {v0.4s}, [x0]")
FN(st_v2d, "ldr q0, [x1]\n st1 {v0.2d}, [x0]")
FN(ld_h, "ldrh w2, [x0]\n str x2, [x1]")
FN(ld_sh, "ldrsh x2, [x0]\n str x2, [x1]")
FN(ld_w, "ldr w2, [x0]\n str x2, [x1]")
FN(ld_sw, "ldrsw x2, [x0]\n str x2, [x1]")
FN(ld_x, "ldr x2, [x0]\n str x2, [x1]")
FN(ld_q, "ldr q0, [x0]\n str q0, [x1]")
FN(ld_pw, "ldp w2, w3, [x0]\n stp x2, x3, [x1]")
FN(ld_psw, "ldpsw x2, x3, [x0]\n stp x2, x3, [x1]")
FN(ld_px, "ldp x2, x3, [x0]\n stp x2, x3, [x1]")
FN(ld_v4s, "ld1 {v0.4s}, [x0]\n str q0, [x1]")

// one post-indexed access, the function's first instruction
#define POST_ST "st1 {v0.4s}, [x0], #16"
#define POST_LD "ld1 {v0.4s}, [x0], #16"
// state(dst, out, word): a refused store with live registers, flags, FPSR (QC, IXC) and an open exclusive on `word`; out = base, stxr status, NZCV, FPSR, two registers
FN(fx_state, "mov x9, #0x1111\n mov x10, #0x2222\n movi v3.16b, #0x5a\n mov w3, #0x10\n movk w3, #0x0800, lsl #16\n msr fpsr, x3\n"
             "ldxr w4, [x2]\n add w4, w4, #1\n mov w3, #0xa0000000\n msr nzcv, x3\n"
             "st1 {v3.4s}, [x0], #16\n stxr w5, w4, [x2]\n mrs x6, nzcv\n mrs x7, fpsr\n"
             "stp x0, x5, [x1]\n stp x6, x7, [x1, #16]\n stp x9, x10, [x1, #32]\n msr fpsr, xzr")
#define fx_it 0
// sys(words): words = number, six arguments; the result replaces the number
FN(fx_sys, "mov x9, x0\n ldr x8, [x9]\n ldp x0, x1, [x9, #8]\n ldp x2, x3, [x9, #24]\n ldp x4, x5, [x9, #40]\n svc #0\n str x0, [x9]")
FN(fx_restorer, "mov x8, #139\n svc #0")
#define PC(m) (m).pc
#define LR(m) (m).regs[30]
#define R0(m) (m).regs[0]
#else
#define MODE ".arm\n.fpu neon\n"
#define RET "bx lr"
#define SVC_RET "svc #0x11"
#define BOOT "ldr r0, =table\n ldr r1, =fx_ret_stub\n svc #0x13"

FN(fx_loop, "mov r3, #0\n vmov.32 d0[0], r3\n mov r3, #1\n vmov.32 d0[1], r3\n mov r3, #2\n vmov.32 d1[0], r3\n"
            "mov r3, #3\n vmov.32 d1[1], r3\n vmov.i32 q1, #4\n"
            "1: vst1.32 {d0, d1}, [r0], r2\n vadd.i32 q0, q0, q1\n subs r1, r1, #1\n bne 1b")

FN(fx_loop_mt, "mov r3, #0\n vmov.32 d0[0], r3\n mov r3, #1\n vmov.32 d0[1], r3\n mov r3, #2\n vmov.32 d1[0], r3\n"
               "mov r3, #3\n vmov.32 d1[1], r3\n vmov.i32 q1, #4\n"
               "1: vst1.32 {d0, d1}, [r0], r2\n vadd.i32 q0, q0, q1\n subs r1, r1, #1\n bne 1b")

FN(st_h, "ldr r2, [r1]\n strh r2, [r0]")
FN(st_w, "ldr r2, [r1]\n str r2, [r0]")
FN(st_d, "ldrd r2, r3, [r1]\n strd r2, r3, [r0]")
FN(st_m, "ldm r1, {r2, r3}\n stm r0, {r2, r3}")
FN(st_vd, "vldr d0, [r1]\n vstr d0, [r0]")
FN(st_v16, "vldmia r1, {d0, d1}\n vst1.16 {d0, d1}, [r0]")
FN(st_v32, "vldmia r1, {d0, d1}\n vst1.32 {d0, d1}, [r0]")
FN(st_v64, "vldmia r1, {d0, d1}\n vst1.64 {d0, d1}, [r0]")
FN(ld_h, "ldrh r2, [r0]\n str r2, [r1]")
FN(ld_sh, "ldrsh r2, [r0]\n str r2, [r1]")
FN(ld_w, "ldr r2, [r0]\n str r2, [r1]")
FN(ld_d, "ldrd r2, r3, [r0]\n strd r2, r3, [r1]")
FN(ld_m, "ldm r0, {r2, r3}\n stm r1, {r2, r3}")
FN(ld_vd, "vldr d0, [r0]\n vstr d0, [r1]")
FN(ld_v32, "vld1.32 {d0, d1}, [r0]\n vstmia r1, {d0, d1}")

#define POST_ST "vst1.32 {d0, d1}, [r0]!"
#define POST_LD "vld1.32 {d0, d1}, [r0]!"
FN(fx_state, "push {r4-r9}\n movw r8, #0x1111\n movw r9, #0x2222\n vmov.i8 q1, #0x5a\n movw r3, #0x10\n movt r3, #0x0800\n vmsr fpscr, r3\n"
             "ldrex r4, [r2]\n add r4, r4, #1\n mov r3, #0xa0000000\n msr apsr_nzcvq, r3\n"
             "vst1.32 {d2, d3}, [r0]!\n strex r5, r4, [r2]\n mrs r6, apsr\n and r6, r6, #0xf8000000\n vmrs r7, fpscr\n"
             "stm r1, {r0, r5, r6, r7, r8, r9}\n mov r3, #0\n vmsr fpscr, r3\n pop {r4-r9}")
// it(dst, out): a refused store inside a Thumb IT block; out = 1 when the block's condition state survived
FN(fx_it, "adr ip, 1f\n orr ip, ip, #1\n bx ip\n .p2align 2\n .thumb\n1: cmp r1, r1\n itte eq\n streq r1, [r0]\n moveq r3, #1\n movne r3, #2\n str r3, [r1]\n bx lr\n .p2align 2\n .arm")
FN(fx_sys, "push {r4, r5, r7, ip}\n mov ip, r0\n ldr r7, [ip]\n ldmib ip, {r0-r5}\n svc #0\n str r0, [ip]\n pop {r4, r5, r7, ip}")
FN(fx_restorer, "mov r7, #173\n svc #0")
#define PC(m) (m).arm_pc
#define LR(m) (m).arm_lr
#define R0(m) (m).arm_r0
#endif

// One copy per gate that needs a site no other gate has touched.
FN(fx_post_all, POST_ST)
FN(fx_post_end, POST_ST)
FN(fx_post_st, POST_ST)
FN(fx_post_ld, POST_LD)
FN(fx_post_code, POST_ST)

// What the SIGSEGV handler saw: count, si_addr, si_code, pc, base register.
word record[5];

// Records the fault and returns from the faulting function (a leaf: lr is its caller).
static void on_segv(int sig, siginfo_t *info, void *context)
{
    mcontext_t *m = &((ucontext_t *)context)->uc_mcontext;
    (void)sig;
    record[0]++;
    record[1] = (word)info->si_addr;
    record[2] = (word)info->si_code;
    record[3] = PC(*m);
    record[4] = R0(*m);
    PC(*m) = LR(*m);
}

// The kernel's struct sigaction, for rt_sigaction through fx_sys; 0x04000000 = SA_RESTORER.
const struct {
    void (*handler)(int, siginfo_t *, void *);
    unsigned long flags;
    void (*restorer)(void);
    uint64_t mask;
} segv_action = {on_segv, SA_SIGINFO | 0x04000000, fx_restorer, 0};

// Where a host call returns.
FN(fx_ret_stub, SVC_RET "\n b fx_ret_stub")

#define STORE 0
#define LOAD 1
#define LOAD_SIGNED 2
// Row 1 is an 8-byte access: the break that refuses its 4-byte pieces must fail there.
// One accessor: `count` elements of `elem` bytes at an address that is a multiple of `step` (the instruction's own alignment rule); a load leaves each element extended to `out` bytes at x1/r1.
#define ROW(fn, kind, elem, count, out, step) (word)(fn), kind, elem, count, out, step

const word table[] = {
    (word)fx_loop,
#ifdef __aarch64__
    20,
    ROW(st_h, STORE, 2, 1, 2, 1), ROW(st_x, STORE, 8, 1, 8, 1), ROW(st_w, STORE, 4, 1, 4, 1),
    ROW(st_q, STORE, 8, 2, 8, 1), ROW(st_pw, STORE, 4, 2, 4, 1), ROW(st_px, STORE, 8, 2, 8, 1),
    ROW(st_pq, STORE, 8, 4, 8, 1), ROW(st_v8h, STORE, 2, 8, 2, 1), ROW(st_v4s, STORE, 4, 4, 4, 1),
    ROW(st_v2d, STORE, 8, 2, 8, 1), ROW(ld_h, LOAD, 2, 1, 8, 1), ROW(ld_sh, LOAD_SIGNED, 2, 1, 8, 1),
    ROW(ld_w, LOAD, 4, 1, 8, 1), ROW(ld_sw, LOAD_SIGNED, 4, 1, 8, 1), ROW(ld_x, LOAD, 8, 1, 8, 1),
    ROW(ld_q, LOAD, 8, 2, 8, 1), ROW(ld_pw, LOAD, 4, 2, 8, 1), ROW(ld_psw, LOAD_SIGNED, 4, 2, 8, 1),
    ROW(ld_px, LOAD, 8, 2, 8, 1), ROW(ld_v4s, LOAD, 4, 4, 4, 1),
#else
    15,
    ROW(st_h, STORE, 2, 1, 2, 1), ROW(st_d, STORE, 4, 2, 4, 4), ROW(st_w, STORE, 4, 1, 4, 1),
    ROW(st_m, STORE, 4, 2, 4, 4), ROW(st_vd, STORE, 8, 1, 8, 4), ROW(st_v16, STORE, 2, 8, 2, 1),
    ROW(st_v32, STORE, 4, 4, 4, 1), ROW(st_v64, STORE, 8, 2, 8, 1), ROW(ld_h, LOAD, 2, 1, 4, 1),
    ROW(ld_sh, LOAD_SIGNED, 2, 1, 4, 1), ROW(ld_w, LOAD, 4, 1, 4, 1), ROW(ld_d, LOAD, 4, 2, 4, 4),
    ROW(ld_m, LOAD, 4, 2, 4, 4), ROW(ld_vd, LOAD, 8, 1, 8, 4), ROW(ld_v32, LOAD, 4, 4, 4, 1),
#endif
    // refused.rs `Fx`, in its order
    (word)fx_loop_mt, (word)fx_post_all, (word)fx_post_end, (word)fx_post_st, (word)fx_post_ld,
    (word)fx_post_code, (word)fx_state, (word)fx_it, (word)fx_sys, (word)&segv_action, (word)record,
};

// The entry: no libc (a static bionic refuses to start on arm when pid > 65535). BOOT parks this thread for good.
FN(_start, BOOT)
