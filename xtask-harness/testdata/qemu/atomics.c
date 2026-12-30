// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest program (aarch64, static bionic, NDK clang): 4- and 8-byte atomics of threads that share a word lose no update, and misaligned ones behave.
// The first thread makes the translator emit its atomic forms; with one thread it emits plain loads and stores, which no row here could tell apart.
// Prints "atomics: ok" or "atomics: FAIL <step>" and exits 0 / 1.
#define _GNU_SOURCE
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>

#if !defined(__aarch64__)
#error "atomics.c: aarch64 instructions"
#endif

#define THREADS 4
#define ROUNDS 20000u

#define LSE ".arch armv8.1-a\n"

// one instruction each, acquire-release: the value read
#define RMW(name, T, w, insn)                                                  \
    static T name(T *p, T v) {                                                 \
        T old;                                                                 \
        __asm__ volatile(LSE insn " %" w "1, %" w "0, [%2]"                    \
                         : "=&r"(old) : "r"(v), "r"(p) : "memory");            \
        return old;                                                            \
    }
RMW(add32, uint32_t, "w", "ldaddal")
RMW(add64, uint64_t, "x", "ldaddal")
RMW(set32, uint32_t, "w", "ldsetal")
RMW(set64, uint64_t, "x", "ldsetal")
RMW(clr32, uint32_t, "w", "ldclral")
RMW(clr64, uint64_t, "x", "ldclral")
RMW(eor32, uint32_t, "w", "ldeoral")
RMW(eor64, uint64_t, "x", "ldeoral")
RMW(swp32, uint32_t, "w", "swpal")
RMW(swp64, uint64_t, "x", "swpal")

#define CAS(name, T, w)                                                        \
    static T name(T *p, T cmp, T v) {                                          \
        __asm__ volatile(LSE "casal %" w "0, %" w "1, [%2]"                    \
                         : "+r"(cmp) : "r"(v), "r"(p) : "memory");             \
        return cmp;                                                            \
    }
CAS(cas32, uint32_t, "w")
CAS(cas64, uint64_t, "x")

#define LLSC(name, T, w)                                                       \
    static void name(T *p) {                                                   \
        T v;                                                                   \
        uint32_t st;                                                           \
        __asm__ volatile("1: ldaxr %" w "0, [%2]\n"                            \
                         "add %" w "0, %" w "0, #1\n"                          \
                         "stlxr %w1, %" w "0, [%2]\n"                          \
                         "cbnz %w1, 1b"                                        \
                         : "=&r"(v), "=&r"(st) : "r"(p) : "memory");           \
    }
LLSC(llsc32, uint32_t, "w")
LLSC(llsc64, uint64_t, "x")

struct shared {
    // counters start with bit 31 of the low word set: a 32-bit compare sign-extends
    uint32_t llsc32, cas32, add32, set32, clr32, eor32;
    uint64_t llsc64, cas64, add64, set64, clr64, eor64;
    uint32_t swp32;
    uint64_t swp64;
    uint64_t taken32, taken64; // sums of what swp returned
    pthread_barrier_t go;
};

#define HIGH32 0x80000000u
#define HIGH64 0x8000000080000000ull

static void *worker(void *arg) {
    struct shared *s = ((void **)arg)[0];
    unsigned n = (unsigned)(uintptr_t)((void **)arg)[1];
    uint64_t taken32 = 0, taken64 = 0;
    pthread_barrier_wait(&s->go);
    for (unsigned i = 0; i < ROUNDS; i++) {
        llsc32(&s->llsc32);
        llsc64(&s->llsc64);
        for (uint32_t old = __atomic_load_n(&s->cas32, __ATOMIC_RELAXED), got;; old = got) {
            got = cas32(&s->cas32, old, old + 1);
            if (got == old) break;
        }
        for (uint64_t old = __atomic_load_n(&s->cas64, __ATOMIC_RELAXED), got;; old = got) {
            got = cas64(&s->cas64, old, old + 1);
            if (got == old) break;
        }
        add32(&s->add32, 1);
        add64(&s->add64, 1);
        // each thread owns the bits n, n + THREADS, ... and leaves them as the parity of its rounds says
        uint32_t b32 = 1u << (n + THREADS * (i % 7));
        uint64_t b64 = 1ull << (n + THREADS * (i % 15));
        set32(&s->set32, b32);
        set64(&s->set64, b64);
        clr32(&s->clr32, b32);
        clr64(&s->clr64, b64);
        eor32(&s->eor32, b32);
        eor64(&s->eor64, b64);
        taken32 += swp32(&s->swp32, i + 1);
        taken64 += swp64(&s->swp64, (uint64_t)(i + 1) << 32);
    }
    __atomic_add_fetch(&s->taken32, taken32, __ATOMIC_SEQ_CST);
    __atomic_add_fetch(&s->taken64, taken64, __ATOMIC_SEQ_CST);
    return NULL;
}

static int failed;
#define CHECK(cond, step)                                                      \
    do {                                                                       \
        if (!(cond)) {                                                         \
            printf("atomics: FAIL %s (line %d)\n", step, __LINE__);            \
            failed = 1;                                                        \
        }                                                                      \
    } while (0)

static void counts(void) {
    static struct shared s;
    s.llsc32 = s.cas32 = s.add32 = HIGH32;
    s.llsc64 = s.cas64 = s.add64 = HIGH64;
    s.clr32 = ~0u;
    s.clr64 = ~0ull;
    CHECK(!pthread_barrier_init(&s.go, NULL, THREADS), "barrier");
    pthread_t t[THREADS];
    void *args[THREADS][2];
    for (unsigned n = 0; n < THREADS; n++) {
        args[n][0] = &s;
        args[n][1] = (void *)(uintptr_t)n;
        CHECK(!pthread_create(&t[n], NULL, worker, args[n]), "thread");
    }
    for (unsigned n = 0; n < THREADS; n++) pthread_join(t[n], NULL);

    uint32_t total = THREADS * ROUNDS;
    CHECK(s.llsc32 == HIGH32 + total, "ldaxr/stlxr w");
    CHECK(s.llsc64 == HIGH64 + total, "ldaxr/stlxr x");
    CHECK(s.cas32 == HIGH32 + total, "casal w");
    CHECK(s.cas64 == HIGH64 + total, "casal x");
    CHECK(s.add32 == HIGH32 + total, "ldaddal w");
    CHECK(s.add64 == HIGH64 + total, "ldaddal x");
    // bit n + THREADS * k, k < 7 (w) or 15 (x): every one set; eor: flipped once per round that picks k, ROUNDS / 7 or / 15 of them, one more for the first ROUNDS % 7 or % 15
    uint32_t all32 = 0x0fffffffu, odd32 = 0;
    uint64_t all64 = 0x0fffffffffffffffull, odd64 = 0;
    for (unsigned k = 0; k < 7; k++)
        if ((ROUNDS / 7 + (k < ROUNDS % 7)) & 1) odd32 |= 0xfu << (THREADS * k);
    for (unsigned k = 0; k < 15; k++)
        if ((ROUNDS / 15 + (k < ROUNDS % 15)) & 1) odd64 |= 0xfull << (THREADS * k);
    CHECK(s.set32 == all32, "ldsetal w");
    CHECK(s.set64 == all64, "ldsetal x");
    CHECK(s.clr32 == ~all32, "ldclral w");
    CHECK(s.clr64 == ~all64, "ldclral x");
    CHECK(s.eor32 == odd32, "ldeoral w");
    CHECK(s.eor64 == odd64, "ldeoral x");
    // every value put in comes out once or stays: 1 + ... + ROUNDS per thread
    uint64_t in = (uint64_t)THREADS * ROUNDS * (ROUNDS + 1) / 2;
    CHECK(s.taken32 + s.swp32 == in, "swpal w");
    CHECK(s.taken64 + s.swp64 == in << 32, "swpal x");
}

// what one instruction returns and leaves, the old value having bit 31 set
static void values(void) {
    uint32_t w = HIGH32 | 5;
    uint64_t x = HIGH64;
    CHECK(cas32(&w, HIGH32, 1) == (HIGH32 | 5) && w == (HIGH32 | 5), "casal w, no match");
    CHECK(cas32(&w, HIGH32 | 5, HIGH32 | 6) == (HIGH32 | 5) && w == (HIGH32 | 6), "casal w, match");
    CHECK(cas64(&x, 0, 1) == HIGH64 && x == HIGH64, "casal x, no match");
    CHECK(cas64(&x, HIGH64, 7) == HIGH64 && x == 7, "casal x, match");
    // the destination is the whole x register: the upper half of a w result is zero
    uint64_t old;
    w = HIGH32;
    __asm__ volatile(LSE "ldaddal %w1, %w0, [%2]" : "=&r"(old) : "r"(0), "r"(&w) : "memory");
    CHECK(old == HIGH32, "ldaddal w, upper half");
    __asm__ volatile(LSE "swpal %w1, %w0, [%2]" : "=&r"(old) : "r"(0), "r"(&w) : "memory");
    CHECK(old == HIGH32 && w == 0, "swpal w, upper half");
}

static sigjmp_buf env;
static volatile uintptr_t bus_pc, bus_addr;

static void on_bus(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    bus_addr = (uintptr_t)si->si_addr;
    bus_pc = ((ucontext_t *)uc)->uc_mcontext.pc;
    siglongjmp(env, 1);
}

// the misaligned forms: `*at` gets the atomic's own address, for the fault's pc
#define MIS(name, w, insn, ...)                                                \
    static uint64_t name(void *p, uint64_t cmp, uint64_t v,                    \
                         volatile uintptr_t *at) {                             \
        uintptr_t pc;                                                          \
        __asm__ volatile(LSE "adr %1, 1f\n"                                    \
                         "str %1, [%4]\n"                                      \
                         "1: " insn                                            \
                         : "+r"(cmp), "=&r"(pc)                                \
                         : "r"(v), "r"(p), "r"(at) : "memory");                \
        return cmp;                                                            \
    }
MIS(mis_add32, "w", "ldaddal %w2, %w0, [%3]")
MIS(mis_add64, "x", "ldaddal %x2, %x0, [%3]")
MIS(mis_swp32, "w", "swpal %w2, %w0, [%3]")
MIS(mis_swp64, "x", "swpal %x2, %x0, [%3]")
MIS(mis_cas32, "w", "casal %w0, %w2, [%3]")
MIS(mis_cas64, "x", "casal %x0, %x2, [%3]")

// misaligned in a 16-byte unit: with FEAT_LSE2 they succeed, without it each is a SIGBUS at the instruction
static void misaligned(void) {
    static uint8_t buf[32] __attribute__((aligned(16)));
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_bus;
    sa.sa_flags = SA_SIGINFO;
    CHECK(!sigaction(SIGBUS, &sa, NULL), "sigaction");
    int lse2 = !!(getauxval(AT_HWCAP) & (1u << 25)); // HWCAP_USCAT
    // the old values have bit 31 (and 63) set, the new ones differ in every half
    const uint64_t before = 0x8877665584332211ull, v = 0x1122334455667788ull;
    static const struct {
        const char *name;
        uint64_t (*op)(void *, uint64_t, uint64_t, volatile uintptr_t *);
        unsigned size;
        int add;
    } forms[] = {
        {"misaligned ldaddal w", mis_add32, 4, 1}, {"misaligned ldaddal x", mis_add64, 8, 1},
        {"misaligned swpal w", mis_swp32, 4, 0},   {"misaligned swpal x", mis_swp64, 8, 0},
        {"misaligned casal w", mis_cas32, 4, 0},   {"misaligned casal x", mis_cas64, 8, 0},
    };
    for (unsigned i = 0; i < sizeof forms / sizeof forms[0]; i++) {
        unsigned size = forms[i].size;
        uint64_t mask = size == 8 ? ~0ull : 0xffffffffull;
        uint64_t old = before & mask, want = (forms[i].add ? before + v : v) & mask;
        uint64_t got = 0;
        static volatile uint64_t read;
        static volatile uintptr_t at;
        uint8_t *p = buf + 1;
        memset(buf, 0, sizeof buf);
        memcpy(p, &old, size);
        bus_pc = 0;
        int done = 0;
        if (!sigsetjmp(env, 1)) {
            read = forms[i].op(p, old, v, &at);
            done = 1;
        }
        memcpy(&got, p, size);
        int outside = buf[0] != 0 || buf[1 + size] != 0;
        if (lse2) {
            CHECK(done && read == old && got == want && !outside, forms[i].name);
        } else {
            CHECK(!done && got == old && !outside && bus_addr == (uintptr_t)p && bus_pc == at, forms[i].name);
        }
    }
}

int main(void) {
    values(); // no thread yet: the plain forms
    counts();
    values(); // the atomic forms
    misaligned();
    if (failed) return 1;
    printf("atomics: ok\n");
    return 0;
}
