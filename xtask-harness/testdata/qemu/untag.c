// SPDX-License-Identifier: AGPL-3.0-or-later
// Program of the QEMU gate (xtask-harness/src/qemu_gate.rs), row untag (aarch64, static bionic, run at -B 0): the 2-insn user-mode data untag (patch "user-mode data untag in 2 insns").
// The 2-insn form differs from the 3-insn one only for an address with bit 55 set, whose fault restarts the insn exact. The guest must not see a difference.
// tag: pointers with bit 55 clear work. segv: bit 55 set faults once, with the registers of the faulting insn (the base changed earlier in the same block: a wrong restart adds twice).
//   si_addr of a host fault depends on the host (x86_64 gives 0, a riscv64 hart may keep only some upper bits), so it is only refused when it is the 2-insn address.
// bus: a misaligned load-exclusive pair is refused in software, so its si_addr is the guest address on every host.
#define _GNU_SOURCE
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <ucontext.h>

#define BIT55 (1ull << 55)
#define TOP(t) ((uint64_t)(t) << 56)

static volatile uint64_t g_addr, g_base;
static volatile int g_hits, g_sig;

static void handler(int sig, siginfo_t *info, void *ctx) {
    ucontext_t *uc = ctx;
    g_sig = sig;
    g_addr = (uint64_t)info->si_addr;
    g_base = uc->uc_mcontext.regs[1];
    g_hits++;
    uc->uc_mcontext.pc += 4; // skip the faulting insn
}

__attribute__((noinline)) static uint64_t ld_at(uint64_t a) {
    uint64_t v = 0;
    __asm__ volatile("ldr %0, [%1]" : "+r"(v) : "r"(a) : "memory");
    return v;
}

__attribute__((noinline)) static void st_at(uint64_t a, uint64_t v) {
    __asm__ volatile("str %0, [%1]" ::"r"(v), "r"(a) : "memory");
}

// the base is x1, written by the insn before the access, so both are in one block
__attribute__((noinline)) static uint64_t ld_add(uint64_t a, uint64_t off) {
    register uint64_t x1 __asm__("x1") = a;
    uint64_t v = 0;
    __asm__ volatile("add x1, x1, %2\n\tldr %0, [x1]" : "+r"(v), "+r"(x1) : "r"(off) : "memory");
    return v;
}

// LDXP: a 16-byte alignment TCG checks on the untagged address (LDXR under LSE2 is checked on the register as given)
__attribute__((noinline)) static uint64_t ldxp_add(uint64_t a, uint64_t off) {
    register uint64_t x1 __asm__("x1") = a;
    uint64_t lo = 0, hi = 0;
    __asm__ volatile("add x1, x1, %3\n\tldxp %0, %1, [x1]\n\tclrex" : "+r"(lo), "+r"(hi), "+r"(x1) : "r"(off) : "memory");
    return lo;
}

static int check(const char *what, unsigned top, int sig, uint64_t a, int exact) {
    uint64_t cheap = a & ~TOP(0xff);
    int ok = g_hits == 1 && g_sig == sig && (exact ? g_addr == a : top == 0 || g_addr != cheap) && g_base == a;
    if (!ok)
        printf("%s top=%02x BAD hits=%d sig=%d si_addr=%016llx x1=%016llx want=%016llx\n", what, top, g_hits, g_sig, (unsigned long long)g_addr, (unsigned long long)g_base, (unsigned long long)a);
    return !ok;
}

static void reset(void) {
    g_hits = 0;
    g_sig = 0;
    g_addr = 0;
    g_base = 0;
}

int main(void) {
    static const uint8_t tags[] = {0x00, 0x12, 0x7f, 0xff};
    static const uint8_t tops[] = {0x00, 0x12, 0x80, 0xff, 0x5a};
    const uint64_t val = 0x1122334455667788ull;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = handler;
    sa.sa_flags = SA_SIGINFO;
    if (sigaction(SIGSEGV, &sa, 0) != 0 || sigaction(SIGBUS, &sa, 0) != 0)
        return 2;
    void *m = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED)
        return 2;
    uint64_t p = (uint64_t)m;
    int bad = 0;

    st_at(p, val);
    for (unsigned i = 0; i < sizeof tags; i++) {
        uint64_t a = TOP(tags[i]) | p;
        reset();
        int ok = ld_at(a) == val && ld_add(a - 8, 8) == val && ldxp_add(a - 8, 8) == val;
        st_at(a + 8, val + tags[i]);
        ok = ok && ld_at(p + 8) == val + tags[i] && g_hits == 0;
        if (!ok)
            printf("tag %02x BAD\n", tags[i]);
        bad += !ok;
    }

    for (unsigned i = 0; i < sizeof tops; i++) {
        unsigned top = tops[i];
        uint64_t a = TOP(top) | BIT55 | (p + 0x18);
        // twice: the first fault restarts the insn exact, the second runs the exact code
        for (int round = 0; round < 2; round++) {
            reset();
            ld_add(a - 0x18, 0x18);
            bad += check("segv ld_add", top, SIGSEGV, a, 0);
        }
        // a is 8 mod 16
        reset();
        ldxp_add(a - 0x18, 0x18);
        bad += check("bus ldxp", top, SIGBUS, a, 1);
    }

    printf("untag: %s\n", bad ? "FAIL" : "PASS");
    return bad != 0;
}
