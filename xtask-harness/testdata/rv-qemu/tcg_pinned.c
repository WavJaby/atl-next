// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: a fault sees every general register as the faulting instruction does, on a host that keeps some of them in host registers across blocks (QEMU patch `guest registers in host registers`).
// Every register is tested, so the pinned set can change. The block that loads the values also faults, so nothing has written them back on its own; the handler changes them all, then the code changes them again and faults again.
// Then a load that faults leaves its destination as it was, and last an indirect branch to nowhere: the fetch faults in the lookup of its target.

#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>

#define SP 31
#define BAD_SP 0x10ull   // unmapped, 16-byte aligned
#define BUMP 0x100ull    // the handler adds this to every register

// x19..x30 and sp of the caller of regs_fault, for the handler to return with
uint64_t saved[32];
static uint64_t in[32];
static int faults, bad;

void regs_fault(const uint64_t *in);

__asm__(".text\n"
        ".globl regs_fault\n"
        ".type regs_fault, %function\n"
        "regs_fault:\n"
        "  adrp x9, saved\n"
        "  add x9, x9, :lo12:saved\n"
        "  stp x19, x20, [x9, #152]\n"
        "  stp x21, x22, [x9, #168]\n"
        "  stp x23, x24, [x9, #184]\n"
        "  stp x25, x26, [x9, #200]\n"
        "  stp x27, x28, [x9, #216]\n"
        "  stp x29, x30, [x9, #232]\n"
        "  mov x10, sp\n"
        "  str x10, [x9, #248]\n"
        "  ldr x1, [x0, #248]\n"
        "  mov sp, x1\n"
        "  ldp x2, x3, [x0, #16]\n"
        "  ldp x4, x5, [x0, #32]\n"
        "  ldp x6, x7, [x0, #48]\n"
        "  ldp x8, x9, [x0, #64]\n"
        "  ldp x10, x11, [x0, #80]\n"
        "  ldp x12, x13, [x0, #96]\n"
        "  ldp x14, x15, [x0, #112]\n"
        "  ldp x16, x17, [x0, #128]\n"
        "  ldp x18, x19, [x0, #144]\n"
        "  ldp x20, x21, [x0, #160]\n"
        "  ldp x22, x23, [x0, #176]\n"
        "  ldp x24, x25, [x0, #192]\n"
        "  ldp x26, x27, [x0, #208]\n"
        "  ldp x28, x29, [x0, #224]\n"
        "  ldr x30, [x0, #240]\n"
        "  ldp x0, x1, [x0]\n"
        "  str xzr, [sp]\n"
        ".irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30\n"
        "  add x\\n, x\\n, #1\n"
        ".endr\n"
        "  add sp, sp, #16\n"
        "  str xzr, [sp]\n"
        "  ldr x19, [sp]\n"
        ".irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30\n"
        "  add x\\n, x\\n, #1\n"
        ".endr\n"
        "  add sp, sp, #16\n"
        "  br x17\n"
        ".size regs_fault, . - regs_fault\n");

static uint64_t *reg(mcontext_t *m, int n) {
    return (uint64_t *)(n == SP ? &m->sp : &m->regs[n]);
}

static void on_fault(int sig, siginfo_t *si, void *context) {
    mcontext_t *m = &((ucontext_t *)context)->uc_mcontext;
    (void)si;
    // what every register holds at this fault
    for (int n = 0; n <= SP; n++) {
        uint64_t want = in[n] + (faults ? BUMP + (faults == 3 ? 2 : 1) * (n == SP ? 16 : 1) : 0);
        if (*reg(m, n) != want && bad++ < 5)
            printf("FAIL: fault %d (signal %d): %s%d want %#llx got %#llx\n", faults, sig, n == SP ? "sp, reg " : "x", n,
                   (unsigned long long)want, (unsigned long long)*reg(m, n));
    }
    if (faults == 0)
        for (int n = 0; n <= SP; n++)
            *reg(m, n) += BUMP;
    // faults: a store, a store, a load (its x19 is still the second's), then the fetch the last branch asks for
    if (++faults < 4) {
        m->pc += 4;
        return;
    }
    for (int n = 19; n <= 30; n++)
        m->regs[n] = saved[n];
    m->sp = saved[SP];
    m->pc = saved[30];
}

int main(void) {
    static char stack[1 << 16];
    stack_t alt = {.ss_sp = stack, .ss_size = sizeof stack};
    struct sigaction sa = {.sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_ONSTACK};
    if (sigaltstack(&alt, 0) || sigaction(SIGSEGV, &sa, 0) || sigaction(SIGBUS, &sa, 0)) {
        perror("tcg_pinned");
        return 2;
    }
    for (int n = 0; n < SP; n++)
        in[n] = 0x5a5a000000000000ull + n * 0x0001000100010000ull + n;
    in[SP] = BAD_SP;
    regs_fault(in);
    if (faults != 4 || bad) {
        printf("tcg_pinned: FAIL, %d faults, %d registers wrong\n", faults, bad);
        return 1;
    }
    printf("tcg_pinned ok\n");
    return 0;
}
