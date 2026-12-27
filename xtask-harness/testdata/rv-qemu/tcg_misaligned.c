// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: aligned and misaligned loads and stores against a byte-wise reference, and faults at a page boundary.
// `bench` prints ns per access instead (run by hand on the host that matters).

#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

static int checks, failures;

#define CHECK(cond, ...)                                                       \
    do {                                                                       \
        checks++;                                                              \
        if (!(cond)) {                                                         \
            failures++;                                                        \
            if (failures <= 20) {                                              \
                printf("FAIL: " __VA_ARGS__);                                  \
                printf("\n");                                                  \
            }                                                                  \
        }                                                                      \
    } while (0)

static uint8_t buf[256] __attribute__((aligned(64)));
static uint8_t ref[256] __attribute__((aligned(64)));

static void reset(void) {
    for (int i = 0; i < 256; i++)
        buf[i] = ref[i] = (uint8_t)(i * 37 + 11);
}

// Byte accesses only: the reference never needs a misaligned access.
static uint64_t ref_load(const uint8_t *p, int n) {
    uint64_t v = 0;
    for (int i = n - 1; i >= 0; i--)
        v = v << 8 | ((volatile const uint8_t *)p)[i];
    return v;
}

static void ref_store(uint8_t *p, uint64_t v, int n) {
    for (int i = 0; i < n; i++)
        ((volatile uint8_t *)p)[i] = (uint8_t)(v >> (8 * i));
}

static void check_bytes(const char *what, int off) {
    CHECK(memcmp(buf, ref, sizeof buf) == 0, "%s at +%d left other bytes", what, off);
}

static void check_offset(int off) {
    uint8_t *p = buf + 64 + off, *r = ref + 64 + off;
    uint64_t a, b;
    uint32_t c, d;
    int64_t s;
    const uint64_t x = 0x0123456789abcdefULL, y = 0xfedcba9876543210ULL;

    reset();
    __asm__("ldr %0, [%1]" : "=r"(a) : "r"(p) : "memory");
    CHECK(a == ref_load(r, 8), "ldr x +%d", off);
    __asm__("ldr %w0, [%1]" : "=r"(c) : "r"(p) : "memory");
    CHECK(c == (uint32_t)ref_load(r, 4), "ldr w +%d", off);
    __asm__("ldrsw %0, [%1]" : "=r"(s) : "r"(p) : "memory");
    CHECK(s == (int32_t)ref_load(r, 4), "ldrsw +%d", off);
    __asm__("ldrh %w0, [%1]" : "=r"(c) : "r"(p) : "memory");
    CHECK(c == (uint16_t)ref_load(r, 2), "ldrh +%d", off);
    __asm__("ldrsh %0, [%1]" : "=r"(s) : "r"(p) : "memory");
    CHECK(s == (int16_t)ref_load(r, 2), "ldrsh +%d", off);
    __asm__("ldp %0, %1, [%2]" : "=&r"(a), "=&r"(b) : "r"(p) : "memory");
    CHECK(a == ref_load(r, 8) && b == ref_load(r + 8, 8), "ldp x +%d", off);
    __asm__("ldp %w0, %w1, [%2]" : "=&r"(c), "=&r"(d) : "r"(p) : "memory");
    CHECK(c == (uint32_t)ref_load(r, 4) && d == (uint32_t)ref_load(r + 4, 4), "ldp w +%d", off);
    __asm__("ldr q0, [%2]\n mov %0, v0.d[0]\n mov %1, v0.d[1]" : "=r"(a), "=r"(b) : "r"(p) : "v0", "memory");
    CHECK(a == ref_load(r, 8) && b == ref_load(r + 8, 8), "ldr q +%d", off);
    __asm__("ld1 {v0.4s}, [%2]\n mov %0, v0.d[0]\n mov %1, v0.d[1]" : "=r"(a), "=r"(b) : "r"(p) : "v0", "memory");
    CHECK(a == ref_load(r, 8) && b == ref_load(r + 8, 8), "ld1 4s +%d", off);

    reset();
    __asm__("str %1, [%0]" ::"r"(p), "r"(x) : "memory");
    ref_store(r, x, 8);
    check_bytes("str x", off);
    __asm__("str %w1, [%0]" ::"r"(p), "r"((uint32_t)y) : "memory");
    ref_store(r, y, 4);
    check_bytes("str w", off);
    __asm__("strh %w1, [%0]" ::"r"(p), "r"(0x5aa5u) : "memory");
    ref_store(r, 0x5aa5, 2);
    check_bytes("strh", off);
    __asm__("stp %1, %2, [%0]" ::"r"(p), "r"(y), "r"(x) : "memory");
    ref_store(r, y, 8);
    ref_store(r + 8, x, 8);
    check_bytes("stp x", off);
    __asm__("stp %w1, %w2, [%0]" ::"r"(p), "r"((uint32_t)x), "r"((uint32_t)y) : "memory");
    ref_store(r, (uint32_t)x, 4);
    ref_store(r + 4, (uint32_t)y, 4);
    check_bytes("stp w", off);
    __asm__("dup v0.2d, %1\n str q0, [%0]" ::"r"(p), "r"(x) : "v0", "memory");
    ref_store(r, x, 8);
    ref_store(r + 8, x, 8);
    check_bytes("str q", off);
    __asm__("dup v0.2d, %1\n st1 {v0.4s}, [%0]" ::"r"(p), "r"(y) : "v0", "memory");
    ref_store(r, y, 8);
    ref_store(r + 8, y, 8);
    check_bytes("st1 4s", off);
}

// Faults: the handler records the address and the pc and steps over the insn.
static volatile uintptr_t fault_addr, fault_pc;
static volatile int faults;

static void on_segv(int sig, siginfo_t *si, void *uc_) {
    ucontext_t *uc = uc_;
    (void)sig;
    fault_addr = (uintptr_t)si->si_addr;
    fault_pc = uc->uc_mcontext.pc;
    uc->uc_mcontext.pc += 4;
    faults++;
}

#define FAULTING(insn, pc_var, ...)                                            \
    __asm__ volatile("adr %0, 1f\n1: " insn : "=&r"(pc_var)__VA_ARGS__)

static void check_fault(const char *what, int off, uintptr_t want_addr, uintptr_t want_pc) {
    CHECK(faults == 1, "%s page%+d: %d faults", what, off, faults);
    CHECK(fault_addr == want_addr, "%s page%+d: address %#lx, not %#lx", what, off, (unsigned long)fault_addr, (unsigned long)want_addr);
    CHECK(fault_pc == want_pc, "%s page%+d: pc %#lx, not %#lx", what, off, (unsigned long)fault_pc, (unsigned long)want_pc);
}

static void check_faults(void) {
    long page = sysconf(_SC_PAGESIZE);
    uint8_t *m = mmap(0, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(m != MAP_FAILED, "mmap");
    memset(m, 0x42, page);
    CHECK(mprotect(m + page, page, PROT_NONE) == 0, "mprotect");
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_segv;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &sa, 0);

    uint8_t *edge = m + page;
// The fault is reported at the first byte that is not accessible, from the first offset that reaches it.
#define LOAD_FAULT(insn, size)                                                 \
    if (off >= 1 - (size)) {                                                   \
        faults = 0;                                                            \
        __asm__ volatile("adr %0, 1f\n1: " insn " %w1, [%2]" : "=&r"(pc), "=&r"(v) : "r"(p) : "memory"); \
        check_fault(insn, off, want, pc);                                      \
    }
#define STORE_FAULT(insn, size)                                                \
    if (off >= 1 - (size)) {                                                   \
        faults = 0;                                                            \
        __asm__ volatile("adr %0, 1f\n1: " insn " %w1, [%2]" : "=&r"(pc) : "r"(v), "r"(p) : "memory"); \
        check_fault(insn, off, want, pc);                                      \
    }
    for (int off = -7; off <= 1; off++) {
        uint8_t *p = edge + off;
        uintptr_t want = (uintptr_t)(off > 0 ? p : edge), pc;
        uint64_t v = 0;
        faults = 0;
        __asm__ volatile("adr %0, 1f\n1: ldr %1, [%2]" : "=&r"(pc), "=&r"(v) : "r"(p) : "memory");
        check_fault("ldr x", off, want, pc);
        faults = 0;
        __asm__ volatile("adr %0, 1f\n1: str %1, [%2]" : "=&r"(pc) : "r"(v), "r"(p) : "memory");
        check_fault("str x", off, want, pc);
        LOAD_FAULT("ldr", 4)
        LOAD_FAULT("ldrh", 2)
        STORE_FAULT("str", 4)
        STORE_FAULT("strh", 2)
    }
    signal(SIGSEGV, SIG_DFL);
    munmap(m, 2 * page);
}

static uint64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000u + t.tv_nsec;
}

// Eight accesses per turn at one address; best of 7.
#define BENCH(name, off, turns, insn, per_turn)                                \
    do {                                                                       \
        uint64_t best = ~0ull;                                                 \
        for (int run = 0; run < 7; run++) {                                    \
            uint8_t *p = buf + (off);                                          \
            uint64_t t = now_ns();                                             \
            for (long i = 0; i < (turns); i++)                                 \
                __asm__ volatile(insn insn insn insn insn insn insn insn ::"r"(p) : "x9", "x10", "v0", "memory"); \
            t = now_ns() - t;                                                  \
            if (t < best)                                                      \
                best = t;                                                      \
        }                                                                      \
        printf("%-28s %8.3f ns/insn\n", name, (double)best / ((turns) * 8.0)); \
    } while (0)

static void bench(void) {
    BENCH("ldr x aligned", 0, 2000000, "ldr x9, [%0]\n", 1);
    BENCH("str x aligned", 0, 2000000, "str x9, [%0]\n", 1);
    BENCH("ldp x aligned", 0, 2000000, "ldp x9, x10, [%0]\n", 1);
    BENCH("ldr w aligned", 4, 2000000, "ldr w9, [%0]\n", 1);
    BENCH("stp w at 4 mod 8", 4, 200000, "stp w9, w10, [%0]\n", 1);
    BENCH("ldr x at 4 mod 8", 4, 20000, "ldr x9, [%0]\n", 1);
    BENCH("str x at 4 mod 8", 4, 20000, "str x9, [%0]\n", 1);
    BENCH("ldr x over a line", 60, 20000, "ldr x9, [%0]\n", 1);
    BENCH("ldr w at 1 mod 4", 1, 20000, "ldr w9, [%0]\n", 1);
    BENCH("ldr q at 4 mod 8", 4, 20000, "ldr q0, [%0]\n", 1);
    BENCH("ldp x at 4 mod 8", 4, 20000, "ldp x9, x10, [%0]\n", 1);
}

static void *idle(void *arg) { return arg; }

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "bench") == 0) {
        bench();
        return 0;
    }
    // Once alone and once with a second thread: QEMU emits atomic accesses only after one was made.
    for (int parallel = 0; parallel < 2; parallel++) {
        if (parallel) {
            pthread_t t;
            CHECK(pthread_create(&t, 0, idle, 0) == 0 && pthread_join(t, 0) == 0, "thread");
        }
        for (int off = 0; off < 64; off++)
            check_offset(off);
        check_faults();
    }
    printf("misaligned: %d checks, %d failures\n", checks, failures);
    return failures != 0;
}
