// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest program of the QEMU gate (xtask-harness/src/qemu_gate.rs), aarch64 only: static bionic, built by the NDK clang.
// Translated code must follow the guest's page permissions and contents: a page that lost exec, was unmapped or remapped, or was rewritten must not run from a cached translation (the lookup skips the exec check and direct jumps are chained across pages: both rely on page_set_flags invalidating the TBs of such a page).
// Prints "tbinval: ok" or "tbinval: FAIL <step>" and exits 0 / 1.
#define _GNU_SOURCE
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

#if !defined(__aarch64__)
#error "tbinval.c: aarch64 instruction words"
#endif

typedef int (*fn_t)(void);

static sigjmp_buf env;
static volatile uintptr_t fault_addr;
static long pg;

static void on_segv(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)uc;
    fault_addr = (uintptr_t)si->si_addr;
    siglongjmp(env, 1);
}

// mov w0, #n (n < 65536)
static uint32_t mov_w0(uint32_t n) { return 0x52800000u | (n << 5); }
#define RET 0xd65f03c0u
#define NOP 0xd503201fu

static void emit(void *at, const uint32_t *w, int n) {
    memcpy(at, w, 4 * n);
    __builtin___clear_cache((char *)at, (char *)at + 4 * n);
}

static void emit_ret_n(void *at, uint32_t n) {
    uint32_t w[2] = {mov_w0(n), RET};
    emit(at, w, 2);
}

// 1: ran and *out holds the result; 0: faulted, fault_addr holds si_addr
static int try_call(void *p, int *out) {
    fault_addr = 0;
    if (sigsetjmp(env, 1)) {
        return 0;
    }
    *out = ((fn_t)p)();
    return 1;
}

static int failed;
#define CHECK(cond, step)                                  \
    do {                                                   \
        if (!(cond)) {                                     \
            printf("tbinval: FAIL %s (line %d)\n", step, __LINE__); \
            failed = 1;                                    \
            return;                                        \
        }                                                  \
    } while (0)

static void *map(void *at, size_t len, int prot) {
    void *p = mmap(at, len, prot, MAP_PRIVATE | MAP_ANONYMOUS | (at ? MAP_FIXED : 0), -1, 0);
    return p == MAP_FAILED ? NULL : p;
}

static void hot(void *p, int want, const char *step) {
    int r = 0;
    for (int i = 0; i < 3000; i++) {
        if (!try_call(p, &r) || r != want) {
            printf("tbinval: FAIL %s: hot call %d (line %d)\n", step, i, __LINE__);
            failed = 1;
            return;
        }
    }
}

// exec removed (PROT_NONE, PROT_READ, PROT_READ|PROT_WRITE), restored, then unmapped
static void exec_removal(void) {
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    emit_ret_n(p, 42);
    CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC), "rx");
    hot(p, 42, "rx");
    if (failed) return;
    static const int prots[] = {PROT_NONE, PROT_READ, PROT_READ | PROT_WRITE};
    for (int i = 0; i < 3; i++) {
        int r = 0;
        CHECK(!mprotect(p, pg, prots[i]), "drop exec");
        CHECK(!try_call(p, &r), "call after exec removed faulted");
        CHECK(fault_addr == (uintptr_t)p, "fault address of the page");
        CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC), "rx again");
        hot(p, 42, "exec restored");
        if (failed) return;
    }
    int r = 0;
    CHECK(!munmap(p, pg), "munmap");
    CHECK(!try_call(p, &r), "call after munmap faulted");
    CHECK(fault_addr == (uintptr_t)p, "fault address after munmap");
}

// a pc that was never executable
static void never_exec(void) {
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    emit_ret_n(p, 5);
    int r = 0;
    CHECK(!try_call(p, &r), "call into a non-exec page faulted");
    CHECK(fault_addr == (uintptr_t)p, "fault address of the non-exec page");
}

// new code at the same address: remap and rewrite
static void same_address(void) {
    char *a = map(NULL, pg, PROT_READ | PROT_WRITE | PROT_EXEC);
    CHECK(a, "map rwx");
    emit_ret_n(a, 1);
    hot(a, 1, "rwx v1");
    if (failed) return;
    // rewrite in place (self-modifying code)
    emit_ret_n(a, 2);
    hot(a, 2, "rwx rewritten");
    if (failed) return;
    // remap over it: new anonymous page, same address
    CHECK(map(a, pg, PROT_READ | PROT_WRITE), "remap fixed");
    emit_ret_n(a, 3);
    CHECK(!mprotect(a, pg, PROT_READ | PROT_EXEC), "rx");
    hot(a, 3, "remapped");
    if (failed) return;
    // rewrite through mprotect(RW) -> RX
    CHECK(!mprotect(a, pg, PROT_READ | PROT_WRITE), "rw");
    emit_ret_n(a, 4);
    CHECK(!mprotect(a, pg, PROT_READ | PROT_EXEC), "rx");
    hot(a, 4, "rewritten under rw");
    if (failed) return;
    // unmap, then map the address as plain data: no stale code
    CHECK(!munmap(a, pg), "munmap");
    CHECK(map(a, pg, PROT_READ | PROT_WRITE), "map data");
    int r = 0;
    CHECK(!try_call(a, &r), "call into data at a former code address faulted");
    CHECK(fault_addr == (uintptr_t)a, "fault address at the former code address");
}

// a block that runs across a page end: the second page losing exec must fault at its first byte
static void two_page_block(void) {
    char *p = map(NULL, 2 * pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    uint32_t w[3] = {mov_w0(7), NOP, RET};
    emit(p + pg - 8, w, 3);
    CHECK(!mprotect(p, 2 * pg, PROT_READ | PROT_EXEC), "rx");
    hot(p + pg - 8, 7, "two-page block");
    if (failed) return;
    int r = 0;
    CHECK(!mprotect(p + pg, pg, PROT_NONE), "second page none");
    CHECK(!try_call(p + pg - 8, &r), "block over a non-exec second page faulted");
    CHECK(fault_addr == (uintptr_t)(p + pg), "fault address of the second page");
    CHECK(!mprotect(p + pg, pg, PROT_READ | PROT_EXEC), "second page rx");
    hot(p + pg - 8, 7, "two-page block restored");
}

// ---- direct jumps between two pages: A holds the jump, B its target. QEMU chains them, so nothing but the invalidation of B's blocks stops a stale jump ----

// b / bl to a target `d` bytes ahead (d may be negative)
static uint32_t b_to(long d) { return 0x14000000u | ((uint32_t)(d >> 2) & 0x3ffffffu); }
static uint32_t bl_to(long d) { return 0x94000000u | ((uint32_t)(d >> 2) & 0x3ffffffu); }
// b.ne, 19-bit word offset
static uint32_t bne_to(long d) { return 0x54000001u | (((uint32_t)(d >> 2) & 0x7ffffu) << 5); }
#define SAVE_LR 0xaa1e03e9u     // mov x9, x30
#define RESTORE_LR 0xaa0903feu  // mov x30, x9
#define SUBS_W1 0x71000421u     // subs w1, w1, #1
#define MOV_W1_2 0x52800041u    // mov w1, #2
#define LDR_W1_X0 0xb9400001u   // ldr w1, [x0]

enum shape { JUMP, CALL, COND, FALL, SHAPES };
static const char *const shape_name[SHAPES] = {"b", "bl", "b.ne", "fall-through"};

// A's code for `s`; returns its entry. B is the page after A and begins with `mov w0, #n; ret`. COND leaves through both exits: taken to B + 64, which comes back, then not taken into B by falling off the end of A.
static char *emit_a(char *a, enum shape s) {
    char *b = a + pg;
    switch (s) {
    case JUMP: {
        uint32_t w[1] = {b_to(b - a)};
        emit(a, w, 1);
        return a;
    }
    case CALL: {
        uint32_t w[4] = {SAVE_LR, bl_to(b - (a + 4)), RESTORE_LR, RET};
        emit(a, w, 4);
        return a;
    }
    case COND: {
        char *e = b - 12;
        uint32_t w[3] = {MOV_W1_2, SUBS_W1, bne_to(b + 64 - (e + 8))};
        emit(e, w, 3);
        return e;
    }
    default: {
        uint32_t w[1] = {NOP};
        emit(b - 4, w, 1);
        return b - 4;
    }
    }
}

// B's code: the result n at its start, and the way back for COND's taken exit
static void emit_b(char *b, uint32_t n) {
    uint32_t back[1] = {b_to((b - 8) - (b + 64))};
    emit(b + 64, back, 1);
    emit_ret_n(b, n);
}

// where a call with B gone must fault: COND enters B at + 64 first
static uintptr_t entered(char *b, enum shape s) { return (uintptr_t)(s == COND ? b + 64 : b); }

#define XCHECK(cond, step)                                                                    \
    do {                                                                                      \
        if (!(cond)) {                                                                        \
            printf("tbinval: FAIL cross-page %s: %s (line %d)\n", shape_name[s], step, __LINE__); \
            failed = 1;                                                                       \
            return;                                                                           \
        }                                                                                     \
    } while (0)
#define XHOT(want, step)                        \
    do {                                        \
        hot(entry, want, step);                 \
        XCHECK(!failed, step);                  \
    } while (0)

// B loses exec or its mapping: the chained jump must fault at B
static void xpage_removal(enum shape s) {
    char *a = map(NULL, 2 * pg, PROT_READ | PROT_WRITE);
    XCHECK(a, "map");
    char *b = a + pg;
    char *entry = emit_a(a, s);
    emit_b(b, 11);
    XCHECK(!mprotect(a, 2 * pg, PROT_READ | PROT_EXEC), "rx");
    XHOT(11, "linked");
    static const int prots[] = {PROT_NONE, PROT_READ};
    for (int i = 0; i < 2; i++) {
        int r = 0;
        XCHECK(!mprotect(b, pg, prots[i]), "drop exec");
        XCHECK(!try_call(entry, &r), "jump into a page without exec faulted");
        XCHECK(fault_addr == entered(b, s), "fault address in the target page");
        XCHECK(!mprotect(b, pg, PROT_READ | PROT_EXEC), "rx again");
        XHOT(11, "linked again");
    }
    int r = 0;
    XCHECK(!munmap(b, pg), "munmap");
    XCHECK(!try_call(entry, &r), "jump into an unmapped page faulted");
    XCHECK(fault_addr == entered(b, s), "fault address in the unmapped page");
    munmap(a, pg);
}

// B gets other code: the chained jump must reach the new code
static void xpage_new_code(enum shape s) {
    int fd = (int)syscall(__NR_memfd_create, "tbinval", 0);
    XCHECK(fd >= 0 && !ftruncate(fd, pg), "memfd");
    char *a = map(NULL, 2 * pg, PROT_READ | PROT_WRITE);
    XCHECK(a, "map");
    char *b = a + pg;
    char *entry = emit_a(a, s);
    emit_b(b, 21);
    XCHECK(!mprotect(a, 2 * pg, PROT_READ | PROT_EXEC), "rx");
    XHOT(21, "first code");
    // a new mapping at the same address
    XCHECK(map(b, pg, PROT_READ | PROT_WRITE), "remap");
    emit_b(b, 22);
    XCHECK(!mprotect(b, pg, PROT_READ | PROT_EXEC), "rx");
    XHOT(22, "remapped");
    // RW, then RX
    XCHECK(!mprotect(b, pg, PROT_READ | PROT_WRITE), "rw");
    emit_b(b, 23);
    XCHECK(!mprotect(b, pg, PROT_READ | PROT_EXEC), "rx");
    XHOT(23, "rewritten under rw");
    // in place
    XCHECK(!mprotect(b, pg, PROT_READ | PROT_WRITE | PROT_EXEC), "rwx");
    XHOT(23, "rwx");
    emit_b(b, 24);
    XHOT(24, "rewritten in place");
    // through a second mapping of the same memory; the cache maintenance is on the executed address
    char *w = mmap(NULL, pg, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    XCHECK(w != MAP_FAILED, "second mapping");
    XCHECK(mmap(b, pg, PROT_READ | PROT_EXEC, MAP_SHARED | MAP_FIXED, fd, 0) == b, "map shared");
    uint32_t code[17] = {mov_w0(25), RET};
    code[16] = b_to((b - 8) - (b + 64));
    for (uint32_t n = 25; n < 27; n++) {
        code[0] = mov_w0(n);
        memcpy(w, code, sizeof code);
        __builtin___clear_cache(b, b + sizeof code);
        XHOT((int)n, "rewritten through a second mapping");
    }
    munmap(w, pg);
    munmap(a, 2 * pg);
    close(fd);
}

// B jumps back to A for as long as *flag is 0: entry(flag) leaves only through a fault, a signal or the flag
static char *emit_loop(char *a) {
    char *b = a + pg;
    uint32_t wa[1] = {b_to(pg)};
    // b: ldr w1, [x0]; cbnz w1, +8; b A; ret
    uint32_t wb[4] = {LDR_W1_X0, 0x35000041u, b_to(a - (b + 8)), RET};
    emit(a, wa, 1);
    emit(b, wb, 4);
    return a;
}

typedef void (*loop_t)(volatile uint32_t *);
#define LIMIT_MS 5000

struct looper {
    char *entry;
    volatile uint32_t stop, running, faulted;
    volatile uintptr_t at;
};
static __thread struct looper *self;
static __thread sigjmp_buf loop_env;

static void on_loop_segv(int sig, siginfo_t *si, void *uc) {
    if (!self) {
        on_segv(sig, si, uc);
    }
    self->at = (uintptr_t)si->si_addr;
    __atomic_store_n(&self->faulted, 1, __ATOMIC_RELEASE);
    siglongjmp(loop_env, 1);
}

static void *loop_thread(void *p) {
    self = p;
    if (!sigsetjmp(loop_env, 1)) {
        __atomic_store_n(&self->running, 1, __ATOMIC_RELEASE);
        ((loop_t)self->entry)(&self->stop);
    }
    return NULL;
}

static int wait_flag(volatile uint32_t *f) {
    for (int i = 0; i < LIMIT_MS; i++) {
        if (__atomic_load_n(f, __ATOMIC_ACQUIRE)) return 1;
        usleep(1000);
    }
    return 0;
}

// another thread runs the linked loop while this one takes exec from B
static void xpage_other_thread(void) {
    for (int round = 0; round < 50; round++) {
        char *a = map(NULL, 2 * pg, PROT_READ | PROT_WRITE);
        CHECK(a, "map");
        struct looper l = {.entry = emit_loop(a)};
        CHECK(!mprotect(a, 2 * pg, PROT_READ | PROT_EXEC), "rx");
        pthread_t t;
        CHECK(!pthread_create(&t, NULL, loop_thread, &l), "thread");
        int ok = wait_flag(&l.running);
        usleep(1000 + 100 * (round % 10));
        int dropped = !mprotect(a + pg, pg, round % 2 ? PROT_READ : PROT_NONE);
        int faulted = wait_flag(&l.faulted);
        l.stop = 1;
        pthread_join(t, NULL);
        CHECK(ok && dropped, "loop started, exec dropped");
        CHECK(faulted, "the running loop faulted within the limit");
        // B is two blocks, split after its cbnz: a thread caught in the first one faults on entry to the second
        CHECK(l.at == (uintptr_t)(a + pg) || l.at == (uintptr_t)(a + pg + 8), "the loop's fault address");
        munmap(a, 2 * pg);
    }
}

static volatile uint32_t alarm_stop;
static volatile sig_atomic_t alarms;
static void on_alarm(int sig) {
    (void)sig;
    if (++alarms == 20) alarm_stop = 1;
}

// ends the loop when the signals do not
static void *watchdog(void *p) {
    (void)p;
    if (!wait_flag(&alarm_stop)) alarm_stop = 1;
    return NULL;
}

// signals reach a thread inside the linked loop: the 20th ends it
static void xpage_signal(void) {
    char *a = map(NULL, 2 * pg, PROT_READ | PROT_WRITE);
    CHECK(a, "map");
    char *entry = emit_loop(a);
    CHECK(!mprotect(a, 2 * pg, PROT_READ | PROT_EXEC), "rx");
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm;
    CHECK(!sigaction(SIGALRM, &sa, NULL), "sigaction");
    // the watchdog keeps SIGALRM blocked: only this thread can take it
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGALRM);
    pthread_sigmask(SIG_BLOCK, &set, NULL);
    pthread_t t;
    CHECK(!pthread_create(&t, NULL, watchdog, NULL), "thread");
    pthread_sigmask(SIG_UNBLOCK, &set, NULL);
    struct itimerval it = {{0, 10000}, {0, 10000}};
    CHECK(!setitimer(ITIMER_REAL, &it, NULL), "timer");
    ((loop_t)entry)(&alarm_stop);
    struct itimerval off = {{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &off, NULL);
    pthread_join(t, NULL);
    CHECK(alarms >= 20, "alarms counted");
}

// ---- the state an indirect branch compares before it enters a cached block: pc, flags, BTYPE, validity ----

// more targets than the per-thread jump cache has slots, so some share one: each call must reach its own
static void lookup_pc(void) {
    enum { FNS = 1 << 15 };
    uint32_t(*code)[2] = map(NULL, FNS * sizeof *code, PROT_READ | PROT_WRITE);
    CHECK(code, "map");
    for (uint32_t i = 0; i < FNS; i++) {
        code[i][0] = mov_w0(i);
        code[i][1] = RET;
    }
    CHECK(!mprotect(code, FNS * sizeof *code, PROT_READ | PROT_EXEC), "rx");
    for (int i = 0; i < 4 * FNS; i++) {
        int r = ((fn_t)code[i % FNS])();
        CHECK(r == i % FNS, "an indirect call reached its own target");
    }
    munmap(code, FNS * sizeof *code);
}

#define FNEG_D0 0x1e614000u  // fneg d0, d0
#define FPCR_AH 2ul

// one pc under two FPCR states: with FPCR.AH set (FEAT_AFP: the default cpu has it, QEMU does not report HWCAP2_AFP) fneg keeps a NaN's sign, so the block differs
static void lookup_fpcr(void) {
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    uint32_t w[2] = {FNEG_D0, RET};
    emit(p, w, 2);
    CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC), "rx");
    const uint64_t nan = 0x7ff8000000000000u, neg = 0xfff8000000000000u;
    for (int i = 0; i < 1000; i++) {
        uint64_t old, r, ah = i % 2 ? FPCR_AH : 0;
        __asm__ volatile(
            "mrs %0, fpcr\n orr x9, %0, %2\n msr fpcr, x9\n"
            "fmov d0, %3\n blr %4\n fmov %1, d0\n msr fpcr, %0\n"
            : "=&r"(old), "=&r"(r)
            : "r"(ah), "r"(nan), "r"(p)
            : "x9", "x30", "d0", "memory");
        CHECK(r == (ah ? nan : neg), "fneg of a NaN follows FPCR.AH");
    }
    munmap(p, pg);
}

// a guarded page without a landing pad: `ret` may enter it, `blr` may not, also when the block is cached from the `ret`
static void lookup_btype(void) {
    CHECK(getauxval(AT_HWCAP2) & (1ul << 17), "HWCAP2_BTI of the default cpu");
    struct sigaction sa, old;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_segv;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    CHECK(!sigaction(SIGILL, &sa, &old), "sigaction");
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    emit_ret_n(p, 9);
    CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC | 0x10), "rx, PROT_BTI");
    for (volatile int i = 0; i < 200; i++) {
        int r = 0;
        __asm__ volatile("adr x30, 1f\n ret %1\n 1: mov %w0, w0\n"
                         : "=r"(r)
                         : "r"(p)
                         : "x0", "x30", "memory");
        CHECK(r == 9, "ret into the guarded page");
        CHECK(!try_call(p, &r), "blr into the guarded page faulted");
        CHECK(fault_addr == (uintptr_t)p, "fault address of the target");
    }
    sigaction(SIGILL, &old, NULL);
    munmap(p, pg);
}

// ---- the per-thread jump cache (accel/tcg/tb-jmp-cache.h): 2^13 sets of two entries, set = (pc ^ pc >> 13) & 0x1fff ----

#define SET_BITS 13
#define SET_SPAN (1ul << SET_BITS)
// keeps the two low bits of pc >> SET_BITS, so every mate is an insn address
#define MATE_STEP (4 * SET_SPAN)

// the k-th address, k < MATES, in the set of base + 64; base is SET_SPAN-aligned. Each lies on its own page
enum { MATES = 4 };
static char *mate(char *base, int k) {
    char *at = base + k * MATE_STEP;
    uintptr_t differ = ((uintptr_t)base ^ (uintptr_t)at) >> SET_BITS;
    return at + (64 ^ (differ & (SET_SPAN - 1)));
}

static char *map_mates(void) {
    char *p = map(NULL, (MATES + 1) * MATE_STEP, PROT_READ | PROT_WRITE | PROT_EXEC);
    return p ? (char *)(((uintptr_t)p + SET_SPAN - 1) & -SET_SPAN) : NULL;
}

static int64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000ll + t.tv_nsec;
}

// shortest time of one call when the first n mates are called in turn; -1: a call reached another block
#define WAYS_RATIO 1.5
static double turn_ns(char *base, int n) {
    enum { CALLS = 1200, ROUNDS = 300 };
    fn_t f[MATES];
    for (int k = 0; k < n; k++) f[k] = (fn_t)mate(base, k);
    int64_t best = INT64_MAX;
    for (int r = 0; r < ROUNDS; r++) {
        int64_t t = now_ns();
        for (int i = 0; i < CALLS; i += n) {
            for (int k = 0; k < n; k++) {
                if (f[k]() != 100 + k) return -1;
            }
        }
        t = now_ns() - t;
        if (t < best) best = t;
    }
    return (double)best / CALLS;
}

// two blocks of one set both stay cached: called in turn they cost much less than three, which always miss
static void lookup_ways(void) {
    char *base = map_mates();
    CHECK(base, "map");
    for (int k = 0; k < MATES; k++) emit_ret_n(mate(base, k), 100 + k);
    double two = turn_ns(base, 2), three = turn_ns(base, 3);
    CHECK(two > 0 && three > 0, "a call reached its own block of the set");
    CHECK(two * WAYS_RATIO < three, "two blocks of a set stay cached");
}

// two blocks fill a set, then each is rewritten in turn: no call runs the old code, whichever entry holds it
static void lookup_stale_way(void) {
    char *base = map_mates();
    CHECK(base, "map");
    for (int k = 0; k < 2; k++) emit_ret_n(mate(base, k), 0);
    for (int i = 1; i < 400; i++) {
        fn_t f = (fn_t)mate(base, i % 2), other = (fn_t)mate(base, !(i % 2));
        for (int n = 0; n < 4; n++) {
            f();
            other();
        }
        emit_ret_n((void *)f, i);
        CHECK(f() == i, "a rewritten block of a full set ran its new code");
    }
}

enum { MANY = 1 << 15 };  // twice the entries of the jump cache

// MANY blocks of 2 to 9 insns, so that they start at every offset a former block had
static void *many_blocks(void *p) {
    uint32_t(*code)[9] = p;
    for (int i = 0; i < MANY; i++) {
        if (((fn_t)code[i])() != 65535) return p;
    }
    return NULL;
}

// the first thread start drops every block and reuses the memory: an entry left in a jump cache would lead into another block. Must run before any other thread start
static void lookup_flush(void) {
    uint32_t(*code)[2] = map(NULL, MANY * sizeof *code, PROT_READ | PROT_WRITE);
    uint32_t(*fill)[9] = map(NULL, MANY * sizeof *fill, PROT_READ | PROT_WRITE);
    CHECK(code && fill, "map");
    for (uint32_t i = 0; i < MANY; i++) {
        code[i][0] = mov_w0(i);
        code[i][1] = RET;
        uint32_t n = i % 8;
        for (uint32_t k = 0; k < n; k++) fill[i][k] = NOP;
        fill[i][n] = mov_w0(65535);
        fill[i][n + 1] = RET;
    }
    CHECK(!mprotect(code, MANY * sizeof *code, PROT_READ | PROT_EXEC), "rx");
    CHECK(!mprotect(fill, MANY * sizeof *fill, PROT_READ | PROT_EXEC), "rx");
    for (int i = 0; i < MANY; i++) CHECK(((fn_t)code[i])() == i, "first call");
    pthread_t t;
    void *bad;
    CHECK(!pthread_create(&t, NULL, many_blocks, fill), "thread");
    pthread_join(t, &bad);
    CHECK(!bad, "the other thread's blocks");
    for (int i = MANY - 1; i >= 0; i--) CHECK(((fn_t)code[i])() == i, "call after the flush");
    munmap(code, MANY * sizeof *code);
    munmap(fill, MANY * sizeof *fill);
}

// run under a code buffer too small for `fill` (the gate: -tb-size 4), so that blocks are dropped and their memory reused while the jump cache holds entries: none may lead there. lookup-flush cannot show it, as its entries are older than the parallel cflags
static void lookup_full(void) {
    enum { HOT = 256, CHUNK = 1024, ROUNDS = 4 * MANY / CHUNK };
    uint32_t(*hot)[2] = map(NULL, HOT * sizeof *hot, PROT_READ | PROT_WRITE);
    uint32_t(*fill)[9] = map(NULL, MANY * sizeof *fill, PROT_READ | PROT_WRITE);
    CHECK(hot && fill, "map");
    for (uint32_t i = 0; i < HOT; i++) {
        hot[i][0] = mov_w0(i);
        hot[i][1] = RET;
    }
    for (uint32_t i = 0; i < MANY; i++) {
        uint32_t n = i % 8;
        for (uint32_t k = 0; k < n; k++) fill[i][k] = NOP;
        fill[i][n] = mov_w0(65535);
        fill[i][n + 1] = RET;
    }
    // a block left in the cache can as well fault: die then, do not jump to an old sigsetjmp
    struct sigaction dfl = {.sa_handler = SIG_DFL}, old;
    CHECK(!sigaction(SIGSEGV, &dfl, &old), "sigaction");
    CHECK(!mprotect(hot, HOT * sizeof *hot, PROT_READ | PROT_EXEC), "rx");
    CHECK(!mprotect(fill, MANY * sizeof *fill, PROT_READ | PROT_EXEC), "rx");
    for (int r = 0; r < ROUNDS && !failed; r++) {
        for (int j = 0; j < CHUNK; j++) {
            CHECK(((fn_t)fill[(r * CHUNK + j) % MANY])() == 65535, "a filling block");
            CHECK(((fn_t)hot[j % HOT])() == j % HOT, "a call after the code buffer was reused");
        }
    }
    CHECK(!sigaction(SIGSEGV, &old, NULL), "sigaction");
    munmap(hot, HOT * sizeof *hot);
    munmap(fill, MANY * sizeof *fill);
}

struct rewrite {
    fn_t f, g, h;
    volatile uint32_t seq, stop, stale;
};

// f is looked up anew every round (g and h take the two entries of its set), then called through the jump cache: never older code than `seq` said
static void *rewrite_reader(void *p) {
    struct rewrite *w = p;
    while (!w->stop) {
        w->f();
        uint32_t s = __atomic_load_n(&w->seq, __ATOMIC_ACQUIRE);
        if ((uint32_t)w->f() < s) w->stale++;
        w->g();
        w->h();
    }
    return NULL;
}

// a block invalidated between a thread's lookup and its store into the jump cache must not run from there
static void lookup_invalidated(void) {
    char *base = map_mates();
    CHECK(base, "map");
    // three misses per round over two entries: f gets either one in turn
    for (int k = 0; k < 3; k++) emit_ret_n(mate(base, k), 0);
    char *p = mate(base, 0);
    struct rewrite w = {.f = (fn_t)p, .g = (fn_t)mate(base, 1), .h = (fn_t)mate(base, 2)};
    pthread_t t;
    CHECK(!pthread_create(&t, NULL, rewrite_reader, &w), "thread");
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (uint32_t n = 1; n < 65536 && !w.stale; n++) {
        __atomic_store_n((uint32_t *)p, mov_w0(n), __ATOMIC_RELEASE);
        __builtin___clear_cache(p, p + 4);
        __atomic_store_n(&w.seq, n, __ATOMIC_RELEASE);
        clock_gettime(CLOCK_MONOTONIC, &t1);
        if (t1.tv_sec - t0.tv_sec >= 3) break;
    }
    w.stop = 1;
    pthread_join(t, NULL);
    CHECK(!w.stale, "no call ran an invalidated block");
    munmap(base, MATES * MATE_STEP);
}

// a race: one round misses a helper that skips the check in 3 of 10 runs, eight in about 1 of 15,000
static void lookup_invalidated_rounds(void) {
    for (int i = 0; i < 8 && !failed; i++) lookup_invalidated();
}

// ---- chained jumps to a block far away in the translator's own code memory: a host with a short direct jump needs more than one insn there, and patches them while other threads run the site ----

enum { FAR_SITES = 128, FAR_PAGES = 4, FAR_FILL = 1 << 14, FAR_THREADS = 6, FAR_MS = 1500 };

// `add x0, x0, x1` FILL_ADDS times, x1 = 0 but unknown to the translator: no add can be folded, so each takes a host insn, 2 bytes or more. That bounds the code memory of a block from below on every host
enum { FILL_ADDS = 40, FILL_WORDS = FILL_ADDS + 2, SEG_BLOCKS = 1 << 15 };
#define MIN_CODE(blocks) ((long)(blocks) * FILL_ADDS * 2)
_Static_assert(MIN_CODE(FAR_FILL) > 1 << 20, "far_links: sites and targets more than 1 MB apart");
_Static_assert(MIN_CODE(SEG_BLOCKS) > 2 << 20, "code_segments: over 2 MB of code");
typedef int (*add_t)(long, long);
static void fill_adds(uint32_t *at) {
    for (int k = 0; k < FILL_ADDS; k++) at[k] = 0x8b010000u;
}

// over 2 MB of blocks, each ends with a direct jump to the next: every such exit is taken before it is linked, wherever in the code memory its block lies, then run linked
static void code_segments(void) {
    uint32_t(*b)[FILL_WORDS] = map(NULL, SEG_BLOCKS * sizeof *b, PROT_READ | PROT_WRITE);
    CHECK(b, "map");
    for (int i = 0; i < SEG_BLOCKS; i++) {
        fill_adds(b[i]);
        b[i][FILL_ADDS] = 0x91000400u;  // add x0, x0, #1
        b[i][FILL_ADDS + 1] = i == SEG_BLOCKS - 1 ? RET : b_to(4);
    }
    CHECK(!mprotect(b, SEG_BLOCKS * sizeof *b, PROT_READ | PROT_EXEC), "rx");
    for (int n = 0; n < 3; n++) CHECK(((add_t)b[0])(n, 0) == n + SEG_BLOCKS, "every block of the chain, once");
    munmap(b, SEG_BLOCKS * sizeof *b);
}

// site i, 64 bytes: `cbnz w0, target i; mov w0, #0; ret`, so that it is translated without its target
// target i: `mov w0, #n; movk w0, #i, lsl #16; ret`, n is what the writer changes
struct far {
    char *sites, *targets;
    volatile uint32_t seq[FAR_SITES];
    volatile uint32_t go, stop, wrong, stale, calls;
};

typedef uint32_t (*far_t)(uint32_t);
static char *far_site(struct far *f, int i) { return f->sites + 64 * i; }
static uint32_t *far_target(struct far *f, int i) { return (uint32_t *)(f->targets + pg * (i % FAR_PAGES) + 64 * (i / FAR_PAGES)); }

static void *far_reader(void *p) {
    struct far *f = p;
    uint32_t calls = 0;
    while (!f->go) {
    }
    while (!f->stop) {
        for (int i = 0; i < FAR_SITES; i++, calls++) {
            uint32_t s = __atomic_load_n(&f->seq[i], __ATOMIC_ACQUIRE);
            uint32_t r = ((far_t)far_site(f, i))(1);
            if (r >> 16 != (uint32_t)i) __atomic_store_n(&f->wrong, 1, __ATOMIC_RELAXED);
            if ((r & 0xffff) < s) __atomic_store_n(&f->stale, 1, __ATOMIC_RELAXED);
        }
    }
    __atomic_fetch_add(&f->calls, calls, __ATOMIC_RELAXED);
    return NULL;
}

// sites, then FAR_FILL other blocks (MIN_CODE: over 1 MB, the reach of a short jump), then the targets: every first link is a far one, made while all threads run the sites. Each rewrite unlinks a page of targets, and the next calls link the sites to the new blocks
static void far_links(void) {
    uint32_t(*fill)[FILL_WORDS] = map(NULL, FAR_FILL * sizeof *fill, PROT_READ | PROT_WRITE);
    static struct far f;
    memset(&f, 0, sizeof f);
    f.sites = map(NULL, pg * 2 + FAR_PAGES * pg, PROT_READ | PROT_WRITE | PROT_EXEC);
    CHECK(fill && f.sites, "map");
    f.targets = f.sites + 2 * pg;
    for (int i = 0; i < FAR_SITES; i++) {
        uint32_t *t = far_target(&f, i);
        long d = (char *)t - far_site(&f, i);
        uint32_t w[3] = {0x35000000u | ((uint32_t)(d >> 2) & 0x7ffffu) << 5, mov_w0(0), RET};
        uint32_t v[3] = {mov_w0(0), 0x72a00000u | (uint32_t)i << 5, RET};
        emit(far_site(&f, i), w, 3);
        emit(t, v, 3);
    }
    pthread_t t[FAR_THREADS];
    // before the first site: the first thread start may drop every block
    for (int i = 0; i < FAR_THREADS; i++) CHECK(!pthread_create(&t[i], NULL, far_reader, &f), "thread");
    for (int i = 0; i < FAR_SITES; i++) CHECK(((far_t)far_site(&f, i))(0) == 0, "a site without its target");
    for (uint32_t i = 0; i < FAR_FILL; i++) {
        fill_adds(fill[i]);
        fill[i][FILL_ADDS] = RET;
    }
    CHECK(!mprotect(fill, FAR_FILL * sizeof *fill, PROT_READ | PROT_EXEC), "rx");
    for (uint32_t i = 0; i < FAR_FILL; i++) CHECK(((add_t)fill[i])(i, 0) == (int)i, "fill");
    f.go = 1;
    int64_t end = now_ns() + FAR_MS * 1000000ll;
    for (uint32_t n = 1; n < 65536 && !f.wrong && !f.stale && now_ns() < end; n++) {
        int i = n % FAR_SITES;
        uint32_t *at = far_target(&f, i);
        __atomic_store_n(at, mov_w0(n), __ATOMIC_RELEASE);
        __builtin___clear_cache((char *)at, (char *)at + 4);
        __atomic_store_n(&f.seq[i], n, __ATOMIC_RELEASE);
        if (n % 64 == 0) usleep(200);  // the readers link again and run the linked sites
    }
    f.stop = 1;
    for (int i = 0; i < FAR_THREADS; i++) pthread_join(t[i], NULL);
    CHECK(!f.wrong, "every site reached its own target");
    CHECK(!f.stale, "no site reached an invalidated target");
    CHECK(f.calls >= FAR_SITES * FAR_THREADS, "every thread ran the sites");
    munmap(fill, FAR_FILL * sizeof *fill);
    munmap(f.sites, pg * 2 + FAR_PAGES * pg);
}

// compare-and-swap and fetch-or as the first write to a page that holds translated code, 4 and 8 bytes: the host instruction faults on the protected page and must be told apart from a read
static void *atomic_idle(void *p) {
    return p;
}

#define LSE ".arch armv8.1-a\n"

static void atomic_on_code(void) {
    // a second thread ever started: the translator emits its atomic forms from here on
    pthread_t t;
    CHECK(!pthread_create(&t, NULL, atomic_idle, NULL), "thread");
    pthread_join(t, NULL);
    for (volatile int kind = 0; kind < 4; kind++) {
        char *p = map(NULL, pg, PROT_READ | PROT_WRITE | PROT_EXEC);
        CHECK(p, "map");
        emit_ret_n(p, 1);
        hot(p, 1, "before the atomic");
        uint32_t *w = (uint32_t *)p;
        uint64_t *x = (uint64_t *)p;
        // `mov w0, #1; ret` as one 8-byte word
        uint64_t both = (uint64_t)RET << 32 | mov_w0(1);
        CHECK(!sigsetjmp(env, 1), "the atomic faulted");
        if (kind == 0) {
            uint32_t cmp = mov_w0(1);
            __asm__ volatile(LSE "casal %w0, %w1, [%2]" : "+r"(cmp) : "r"(mov_w0(3)), "r"(w) : "memory");
        } else if (kind == 1) {
            uint64_t cmp = both;
            __asm__ volatile(LSE "casal %0, %1, [%2]" : "+r"(cmp) : "r"((uint64_t)RET << 32 | mov_w0(3)), "r"(x) : "memory");
        } else if (kind == 2) {
            uint32_t old;
            __asm__ volatile(LSE "ldsetal %w1, %w0, [%2]" : "=&r"(old) : "r"(mov_w0(3)), "r"(w) : "memory");
        } else {
            uint64_t old;
            __asm__ volatile(LSE "ldsetal %1, %0, [%2]" : "=&r"(old) : "r"((uint64_t)mov_w0(3)), "r"(x) : "memory");
        }
        __builtin___clear_cache(p, p + 8);
        hot(p, 3, "after the atomic rewrote it");
        munmap(p, pg);
    }
}

// ---- returns: QEMU may predict one from the call that made it (accel/tcg/tb-jmp-cache.h, return stack; riscv64 hosts), so every way in which the block behind a call changes, or a `ret` goes elsewhere, before the return ----

#define PUSH_LR 0xa9bf7bfdu  // stp x29, x30, [sp, #-16]!
#define POP_LR 0xa8c17bfdu   // ldp x29, x30, [sp], #16
#define BLR_X0 0xd63f0000u
#define BR_X0 0xd61f0000u
#define SUB_W0_W1_W0 0x4b000020u

static uint32_t mov_w1(uint32_t n) { return mov_w0(n) | 1; }

typedef int (*via_t)(int (*)(void));

// the last insn of page a calls the function in x0, by `blr` or by `bl` to a `br`; the return goes to b, the next page, which holds the `n` words of `back`. Returns the entry
static char *emit_caller(char *a, int bl, const uint32_t *back, int n) {
    uint32_t tramp[1] = {BR_X0};
    uint32_t w[3] = {PUSH_LR, NOP, bl ? bl_to(a - (a + pg - 4)) : BLR_X0};
    emit(a, tramp, 1);
    emit(a + pg - 12, w, 3);
    emit(a + pg, back, n);
    return a + pg - 12;
}

// what was in the caller's block already: drops its translation, not that of the block the return goes to
static void touch_caller(char *a) {
    uint32_t w[1] = {NOP};
    emit(a + pg - 8, w, 1);
}

enum change { REWRITE, REMAP, NO_EXEC, UNMAP, CHANGES };
static const char *const change_name[CHANGES] = {"rewritten", "remapped", "without exec", "unmapped"};
static struct {
    char *a;
    enum change how;
    int caller_first, other_thread, bad;
    volatile uint32_t called, changed;
} rt;

static void change_return(void) {
    char *b = rt.a + pg;
    uint32_t back[3] = {mov_w0(32), POP_LR, RET};
    if (rt.caller_first) touch_caller(rt.a);
    if (rt.how == REMAP) rt.bad |= !map(b, pg, PROT_READ | PROT_WRITE | PROT_EXEC);
    if (rt.how == REWRITE || rt.how == REMAP) emit(b, back, 3);
    if (rt.how == NO_EXEC) rt.bad |= mprotect(b, pg, PROT_READ);
    if (rt.how == UNMAP) rt.bad |= munmap(b, pg);
}

static int cb_nothing(void) { return 0; }
static int cb_change(void) {
    if (!rt.other_thread) {
        change_return();
        return 0;
    }
    __atomic_store_n(&rt.called, 1, __ATOMIC_RELEASE);
    rt.bad |= !wait_flag(&rt.changed);
    return 0;
}

struct returner {
    struct looper l;
    int r;
};
static void *return_once(void *p) {
    struct returner *t = p;
    self = &t->l;
    if (!sigsetjmp(loop_env, 1)) t->r = ((via_t)t->l.entry)(cb_change);
    self = NULL;
    return NULL;
}

// the block a call returns to changes while the call runs, made by the calling thread or another one, with the block of the call dropped before it or not
static void ret_changed_one(int bl) {
    char *a = map(NULL, 2 * pg, PROT_READ | PROT_WRITE | PROT_EXEC);
    CHECK(a, "map");
    uint32_t back[3] = {mov_w0(31), POP_LR, RET};
    rt.a = a;
    rt.called = rt.changed = rt.bad = 0;
    struct returner t = {.l = {.entry = emit_caller(a, bl, back, 3)}};
    for (int i = 0; i < 100; i++) CHECK(((via_t)t.l.entry)(cb_nothing) == 31, "linked return");
    if (rt.other_thread) {
        pthread_t id;
        CHECK(!pthread_create(&id, NULL, return_once, &t), "thread");
        int called = wait_flag(&rt.called);
        change_return();
        __atomic_store_n(&rt.changed, 1, __ATOMIC_RELEASE);
        pthread_join(id, NULL);
        CHECK(called, "the other thread's call");
    } else {
        return_once(&t);
    }
    int faults = rt.how == NO_EXEC || rt.how == UNMAP;
    if (rt.bad || (int)t.l.faulted != faults || (faults ? t.l.at != (uintptr_t)(a + pg) : t.r != 32)) {
        printf("tbinval: FAIL return to a block %s: %s, by %s thread, caller %s: r=%d faulted=%u bad=%d (line %d)\n", change_name[rt.how], bl ? "bl" : "blr", rt.other_thread ? "another" : "the same",
               rt.caller_first ? "dropped before" : "kept", t.r, t.l.faulted, rt.bad, __LINE__);
        failed = 1;
    }
    munmap(a, 2 * pg);
}

static void ret_changed(void) {
    for (int i = 0; i < 8 * CHANGES && !failed; i++) {
        rt.how = i / 8;
        rt.caller_first = i & 1;
        rt.other_thread = i >> 1 & 1;
        ret_changed_one(i >> 2 & 1);
    }
}

enum { RACE_MS = 1500, RACE_THREADS_MAX = 64 };
static struct {
    via_t entry;
    volatile uint32_t seq, stop, stale, calls;
} rr;

// what `seq` said during the call; some calls sleep, so that a rewrite falls into them
static int cb_seq(void) {
    static __thread uint32_t n;
    if (++n % 16 == 0) usleep(20);
    return (int)__atomic_load_n(&rr.seq, __ATOMIC_ACQUIRE);
}

static void *race_reader(void *p) {
    uint32_t n = 0;
    for (; !rr.stop; n++) {
        if (rr.entry(cb_seq) < 0) __atomic_store_n(&rr.stale, 1, __ATOMIC_RELAXED);
    }
    __atomic_fetch_add(&rr.calls, n, __ATOMIC_RELAXED);
    return p;
}

// more threads than cores call and return while one rewrites the block of the call, then the block behind it: no return enters code older than what the callee saw
static void ret_race(void) {
    long cores = sysconf(_SC_NPROCESSORS_ONLN);
    int threads = cores * 2 < RACE_THREADS_MAX ? (int)cores * 2 : RACE_THREADS_MAX;
    char *a = map(NULL, 2 * pg, PROT_READ | PROT_WRITE | PROT_EXEC);
    CHECK(a, "map");
    uint32_t back[4] = {mov_w1(0), SUB_W0_W1_W0, POP_LR, RET};
    memset(&rr, 0, sizeof rr);
    rr.entry = (via_t)emit_caller(a, 0, back, 4);
    pthread_t t[RACE_THREADS_MAX];
    for (int i = 0; i < threads; i++) CHECK(!pthread_create(&t[i], NULL, race_reader, NULL), "thread");
    int64_t end = now_ns() + RACE_MS * 1000000ll;
    uint32_t n = 1;
    for (; n < 65536 && !rr.stale && now_ns() < end; n++) {
        touch_caller(a);
        __atomic_store_n((uint32_t *)(a + pg), mov_w1(n), __ATOMIC_RELEASE);
        __builtin___clear_cache(a + pg, a + pg + 4);
        __atomic_store_n(&rr.seq, n, __ATOMIC_RELEASE);
        if (n % 4 == 0) usleep(100);  // the readers link again
    }
    rr.stop = 1;
    for (int i = 0; i < threads; i++) pthread_join(t[i], NULL);
    CHECK(!rr.stale, "no return entered an invalidated block");
    CHECK(rr.calls > (uint32_t)threads && n > 16, "calls and rewrites took place");
    munmap(a, 2 * pg);
}

// a callee that changes FPCR.AH: the block behind the call exists for both states
static void ret_fpcr(void) {
    char *p = map(NULL, pg, PROT_READ | PROT_WRITE);
    CHECK(p, "map");
    // p: stp; blr x0; fneg d0, d0; ldp; ret. p + 64: msr fpcr, x1; ret
    uint32_t w[5] = {PUSH_LR, BLR_X0, FNEG_D0, POP_LR, RET}, set[2] = {0xd51b4401u, RET};
    emit(p, w, 5);
    emit(p + 64, set, 2);
    CHECK(!mprotect(p, pg, PROT_READ | PROT_EXEC), "rx");
    const uint64_t nan = 0x7ff8000000000000u, neg = 0xfff8000000000000u;
    for (int i = 0; i < 1000; i++) {
        // the state stays for four calls, so that the return is linked, then changes inside a call
        uint64_t old, r, ah = i / 4 % 2 ? FPCR_AH : 0, before = i % 4 ? ah : ah ^ FPCR_AH;
        __asm__ volatile(
            "mrs %0, fpcr\n orr x9, %0, %5\n msr fpcr, x9\n"
            "mov x0, %4\n orr x1, %0, %2\n fmov d0, %3\n blr %6\n fmov %1, d0\n msr fpcr, %0\n"
            : "=&r"(old), "=&r"(r)
            : "r"(ah), "r"(nan), "r"(p + 64), "r"(before), "r"(p)
            : "x0", "x1", "x9", "x30", "d0", "memory");
        CHECK(r == (ah ? nan : neg), "the block behind a call follows an FPCR.AH the callee set");
    }
    munmap(p, pg);
}

// a leaf that returns one insn late
__asm__(".text\n.p2align 2\nret_late: add x30, x30, #4\n ret\n"
        // co_switch(save, to): the callee-saved state goes to a new frame, its address to *save; continues at `to`
        "co_switch: stp x29, x30, [sp, #-96]!\n stp x19, x20, [sp, #16]\n stp x21, x22, [sp, #32]\n stp x23, x24, [sp, #48]\n stp x25, x26, [sp, #64]\n stp x27, x28, [sp, #80]\n"
        " mov x9, sp\n str x9, [x0]\n mov sp, x1\n"
        " ldp x19, x20, [sp, #16]\n ldp x21, x22, [sp, #32]\n ldp x23, x24, [sp, #48]\n ldp x25, x26, [sp, #64]\n ldp x27, x28, [sp, #80]\n ldp x29, x30, [sp], #96\n ret\n");
extern void co_switch(void **save, void *to);

static void *co_main, *co_other;
static volatile uint32_t co_sum;
// one switch to the other stack after every call and before every return
#define WALK(name, mul, save, to)                                             \
    static __attribute__((noinline)) uint32_t name(int d) {                   \
        uint32_t r = d ? name(d - 1) * mul + (uint32_t)d : 1;                  \
        co_switch(save, *(to));                                               \
        __asm__ volatile("" : "+r"(r));                                       \
        return r;                                                             \
    }
WALK(walk_main, 31, &co_main, &co_other)
WALK(walk_other, 37, &co_other, &co_main)
static uint32_t walked(int d, uint32_t mul) {
    uint32_t r = 1;
    for (int i = 1; i <= d; i++) r = r * mul + (uint32_t)i;
    return r;
}

enum { CO_DEPTH = 20 };
static void co_entry(void) {
    for (;;) co_sum = walk_other(CO_DEPTH);
}

static sigjmp_buf deep_env;
static __attribute__((noinline)) int deep(int d) {
    if (!d) siglongjmp(deep_env, 1);
    int r = deep(d - 1);
    __asm__ volatile("" : "+r"(r));
    return r + 1;
}
static __attribute__((noinline)) uint32_t outer(int d) {
    uint32_t r;
    if (d) {
        r = outer(d - 1) * 31 + (uint32_t)d;
    } else {
        if (!sigsetjmp(deep_env, 0)) deep(25);
        r = 1;
    }
    __asm__ volatile("" : "+r"(r));
    return r;
}

// returns that match no call or an older one: a changed x30, a longjmp over 25 frames, two stacks in turn
static void ret_elsewhere(void) {
    char *stack = map(NULL, 1 << 16, PROT_READ | PROT_WRITE);
    CHECK(stack, "map");
    void **frame = (void **)(stack + (1 << 16) - 96);
    frame[1] = (void *)co_entry;
    co_other = frame;
    for (int i = 0; i < 300; i++) {
        uint32_t r;
        __asm__ volatile("mov %w0, #1\n bl ret_late\n mov %w0, #2\n" : "=&r"(r) : : "x30");
        CHECK(r == 1, "a leaf that moves its return address on");
        CHECK(outer(10) == walked(10, 31), "returns after a longjmp");
        CHECK(walk_main(CO_DEPTH) == walked(CO_DEPTH, 31), "returns on the first of two stacks");
        CHECK(!co_sum || co_sum == walked(CO_DEPTH, 37), "returns on the second of two stacks");
    }
    CHECK(co_sum, "the second stack ran");
    munmap(stack, 1 << 16);
}

// recursion from two call sites, far deeper than any return stack
static __attribute__((noinline)) uint32_t rec(int d) {
    uint32_t r;
    if (!d) return 1;
    if (d & 1) {
        r = rec(d - 1) * 3;
        __asm__ volatile("" : "+r"(r));
    } else {
        r = rec(d - 1) + 7;
        __asm__ volatile("" : "+r"(r));
    }
    return r + 1;
}
static void ret_deep(void) {
    static const int depth[] = {31, 32, 33, 40, 64, 100, 50000};
    for (size_t i = 0; i < sizeof depth / sizeof *depth; i++) {
        uint32_t want = 1;
        for (int d = 1; d <= depth[i]; d++) want = (d & 1 ? want * 3 : want + 7) + 1;
        for (int k = 0; k < 20; k++) CHECK(rec(depth[i]) == want, "deep recursion");
    }
}

enum { FLUSH_DEPTH = 16 };
static uint32_t (*flush_fill)[9];
static void *flush_bad;
static int cb_flush(void) {
    pthread_t t;
    flush_bad = pthread_create(&t, NULL, many_blocks, flush_fill) ? flush_fill : NULL;
    if (!flush_bad) pthread_join(t, &flush_bad);
    return 0;
}

// lookup_flush with calls outstanding: FLUSH_DEPTH blocks are waited for by returns when all blocks are dropped and their memory gets others
static void ret_flush_child(void) {
    uint32_t(*f)[8] = map(NULL, pg, PROT_READ | PROT_WRITE);
    flush_fill = map(NULL, MANY * sizeof *flush_fill, PROT_READ | PROT_WRITE);
    CHECK(f && flush_fill, "map");
    for (uint32_t i = 0; i < MANY; i++) {
        uint32_t n = i % 8;
        for (uint32_t k = 0; k < n; k++) flush_fill[i][k] = NOP;
        flush_fill[i][n] = mov_w0(65535);
        flush_fill[i][n + 1] = RET;
    }
    // f[k]: stp; bl f[k + 1], the last one blr x0; add w0, w0, #k + 1; ldp; ret
    for (int k = 0; k < FLUSH_DEPTH; k++) {
        uint32_t w[5] = {PUSH_LR, k == FLUSH_DEPTH - 1 ? BLR_X0 : bl_to(28), 0x11000000u | (uint32_t)(k + 1) << 10, POP_LR, RET};
        emit(f[k], w, 5);
    }
    CHECK(!mprotect(f, pg, PROT_READ | PROT_EXEC), "rx");
    CHECK(!mprotect(flush_fill, MANY * sizeof *flush_fill, PROT_READ | PROT_EXEC), "rx");
    const int want = FLUSH_DEPTH * (FLUSH_DEPTH + 1) / 2;
    for (int i = 0; i < 100; i++) CHECK(((via_t)f[0])(cb_nothing) == want, "nested calls");
    int r = ((via_t)f[0])(cb_flush);
    CHECK(!flush_bad, "the other thread's blocks");
    CHECK(r == want, "returns after the flush");
}

// in a child: it needs a process that has started no thread, and so does lookup-flush
static void ret_flush(void) {
    fflush(stdout);
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (!pid) {
        signal(SIGSEGV, SIG_DFL);
        alarm(60);
        ret_flush_child();
        fflush(stdout);
        _exit(failed);
    }
    int st = 0;
    CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
    CHECK(st == 0, "the child's returns after the flush");
}

static void xpage_removals(void) {
    for (int s = 0; s < SHAPES && !failed; s++) xpage_removal(s);
}

static void xpage_new_codes(void) {
    for (int s = 0; s < SHAPES && !failed; s++) xpage_new_code(s);
}

static const struct {
    const char *name;
    void (*run)(void);
} cases[] = {
    {"ret-flush", ret_flush},
    {"lookup-flush", lookup_flush},
    {"exec-removal", exec_removal},
    {"never-exec", never_exec},
    {"same-address", same_address},
    {"two-page-block", two_page_block},
    {"xpage-removal", xpage_removals},
    {"xpage-new-code", xpage_new_codes},
    {"xpage-other-thread", xpage_other_thread},
    {"xpage-signal", xpage_signal},
    {"atomic-on-code", atomic_on_code},
    {"lookup-pc", lookup_pc},
    {"lookup-full", lookup_full},
    {"lookup-ways", lookup_ways},
    {"lookup-stale-way", lookup_stale_way},
    {"lookup-fpcr", lookup_fpcr},
    {"lookup-btype", lookup_btype},
    {"lookup-invalidated", lookup_invalidated_rounds},
    {"code-segments", code_segments},
    {"far-links", far_links},
    {"ret-changed", ret_changed},
    {"ret-race", ret_race},
    {"ret-fpcr", ret_fpcr},
    {"ret-elsewhere", ret_elsewhere},
    {"ret-deep", ret_deep},
};

// no argument: every case in order (ret-flush and lookup-flush need a process that has started no thread yet), up to the first failure; `name`: that case alone; `-name`: every case but that one
int main(int argc, char **argv) {
    pg = sysconf(_SC_PAGESIZE);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = on_loop_segv;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSEGV, &sa, NULL)) {
        printf("tbinval: FAIL sigaction\n");
        return 1;
    }
    const size_t n = sizeof cases / sizeof *cases;
    const char *only = argc > 1 && argv[1][0] != '-' ? argv[1] : NULL;
    const char *skip = argc > 1 && argv[1][0] == '-' ? argv[1] + 1 : NULL;
    size_t named = 0;
    for (size_t i = 0; i < n; i++) named += argc > 1 && !strcmp(only ? only : skip, cases[i].name);
    if (argc > 1 && !named) {
        printf("tbinval: FAIL no such case\n");
        return 1;
    }
    for (size_t i = 0; i < n && !failed; i++) {
        if (only ? !strcmp(only, cases[i].name) : !skip || strcmp(skip, cases[i].name)) cases[i].run();
    }
    if (failed) {
        return 1;
    }
    printf("tbinval: ok\n");
    return 0;
}
