// SPDX-License-Identifier: AGPL-3.0-or-later
// Guest arm64 program: tagged pointers on every load and store form, on a host whose plain accesses take the guest address as it is and learn the tagged ones from their fault (QEMU patch `plain loads and stores without the untag`).
// Each form is one instruction, so one site: untagged (the raw translation), tagged (faults, learned), tagged and untagged again; memory, registers and writeback equal each time.
// Then true faults, each on a site nothing ran before, and again on the learned one: signal, code, si_addr and an unwritten base. Last, threads that hit one unlearned site at once.

#define _GNU_SOURCE
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <ucontext.h>
#include <unistd.h>

#define TAG 0xb400000000000000ull
#define BIT55 0x0080000000000000ull

// f(base, io, idx): v0-v3 and x3-x6 from io, the instruction, back to io; returns x0, the base after writeback
typedef uint64_t (*form_fn)(uint64_t base, uint8_t *io, uint64_t idx);

#define FORM(name, insn)                                                                      \
    uint64_t name(uint64_t, uint8_t *, uint64_t);                                             \
    __asm__(".text\n.arch armv8.5-a+lse+rcpc+memtag+pauth\n.type " #name ", %function\n" #name ":\n"  \
            "  ld1 {v0.16b-v3.16b}, [x1]\n  ldp x3, x4, [x1, #64]\n  ldp x5, x6, [x1, #80]\n"  \
            "  " insn "\n"                                                                    \
            "  st1 {v0.16b-v3.16b}, [x1]\n  stp x3, x4, [x1, #64]\n  stp x5, x6, [x1, #80]\n"  \
            "  ret\n.size " #name ", . - " #name "\n");

// name, instruction, writeback delta
#define FORMS(F)                                                  \
    F(ldrb, "ldrb w3, [x0]", 0)                                   \
    F(ldrh, "ldrh w3, [x0, #2]", 0)                               \
    F(ldrw, "ldr w3, [x0, #4]", 0)                                \
    F(ldrx, "ldr x3, [x0, #8]", 0)                                \
    F(ldrsbw, "ldrsb w3, [x0, #1]", 0)                            \
    F(ldrsbx, "ldrsb x3, [x0, #1]", 0)                            \
    F(ldrshx, "ldrsh x3, [x0, #2]", 0)                            \
    F(ldrsw, "ldrsw x3, [x0, #4]", 0)                             \
    F(ldur, "ldur x3, [x0, #-7]", 0)                              \
    F(ldr_un, "ldr x3, [x0, #1]", 0)                              \
    F(ldr_cross, "ldr x3, [x0, #12]", 0)                          \
    F(ldr_pre, "ldr x3, [x0, #16]!", 16)                          \
    F(ldr_post, "ldr x3, [x0], #-24", -24)                        \
    F(ldr_reg, "ldr x3, [x0, x2, lsl #3]", 0)                     \
    F(ldr_regw, "ldr w3, [x0, w2, sxtw]", 0)                      \
    F(ldtr, "ldtr x3, [x0, #8]", 0)                               \
    F(strb, "strb w3, [x0]", 0)                                   \
    F(strh, "strh w3, [x0, #2]", 0)                               \
    F(strw, "str w3, [x0, #4]", 0)                                \
    F(strx, "str x3, [x0, #8]", 0)                                \
    F(stur, "stur x3, [x0, #-7]", 0)                              \
    F(str_cross, "str x3, [x0, #12]", 0)                          \
    F(str_pre, "str x3, [x0, #16]!", 16)                          \
    F(str_post, "str x3, [x0], #-24", -24)                        \
    F(str_reg, "str x3, [x0, x2, lsl #3]", 0)                     \
    F(sttr, "sttr x3, [x0, #8]", 0)                               \
    F(ldp_w, "ldp w3, w4, [x0, #8]", 0)                           \
    F(ldp_x, "ldp x3, x4, [x0, #16]", 0)                          \
    F(ldp_un, "ldp w3, w4, [x0, #4]", 0)                          \
    F(ldpsw, "ldpsw x3, x4, [x0, #8]", 0)                         \
    F(ldp_pre, "ldp x3, x4, [x0, #-32]!", -32)                    \
    F(ldp_post, "ldp x3, x4, [x0], #32", 32)                      \
    F(ldnp, "ldnp x3, x4, [x0, #16]", 0)                          \
    F(stp_w, "stp w3, w4, [x0, #8]", 0)                           \
    F(stp_x, "stp x3, x4, [x0, #16]", 0)                          \
    F(stp_pre, "stp x3, x4, [x0, #-32]!", -32)                    \
    F(stp_post, "stp x3, x4, [x0], #32", 32)                      \
    F(stnp, "stnp x3, x4, [x0, #16]", 0)                          \
    F(ldar, "ldar x3, [x0]", 0)                                   \
    F(ldarb, "ldarb w3, [x0]", 0)                                 \
    F(stlr, "stlr x3, [x0]", 0)                                   \
    F(stlrh, "stlrh w3, [x0]", 0)                                 \
    F(ldapr, "ldapr x3, [x0]", 0)                                 \
    F(ldapur, "ldapur x3, [x0, #8]", 0)                           \
    F(stlur, "stlur x3, [x0, #8]", 0)                             \
    F(ldraa, "pacdza x0\n  ldraa x3, [x0, #8]!", 8)               \
    F(ldr_b, "ldr b0, [x0, #1]", 0)                               \
    F(ldr_h, "ldr h0, [x0, #2]", 0)                               \
    F(ldr_s, "ldr s0, [x0, #4]", 0)                               \
    F(ldr_d, "ldr d0, [x0, #8]", 0)                               \
    F(ldr_q, "ldr q0, [x0, #16]", 0)                              \
    F(ldur_q, "ldur q0, [x0, #3]", 0)                             \
    F(ldr_q_pre, "ldr q0, [x0, #32]!", 32)                        \
    F(ldr_q_post, "ldr q0, [x0], #32", 32)                        \
    F(ldr_q_reg, "ldr q0, [x0, x2, lsl #4]", 0)                   \
    F(str_b, "str b0, [x0, #1]", 0)                               \
    F(str_h, "str h0, [x0, #2]", 0)                               \
    F(str_s, "str s0, [x0, #4]", 0)                               \
    F(str_d, "str d0, [x0, #8]", 0)                               \
    F(str_q, "str q0, [x0, #16]", 0)                              \
    F(str_q_pre, "str q0, [x0, #32]!", 32)                        \
    F(str_q_post, "str q0, [x0], #32", 32)                        \
    F(str_q_reg, "str q0, [x0, x2, lsl #4]", 0)                   \
    F(ldp_s, "ldp s0, s1, [x0, #8]", 0)                           \
    F(ldp_d, "ldp d0, d1, [x0, #16]", 0)                          \
    F(ldp_q, "ldp q0, q1, [x0, #32]", 0)                          \
    F(ldp_q_post, "ldp q0, q1, [x0], #32", 32)                    \
    F(stp_s, "stp s0, s1, [x0, #8]", 0)                           \
    F(stp_d, "stp d0, d1, [x0, #16]", 0)                          \
    F(stp_q, "stp q0, q1, [x0, #32]", 0)                          \
    F(stp_q_pre, "stp q0, q1, [x0, #-32]!", -32)                  \
    F(ld1_1, "ld1 {v0.16b}, [x0]", 0)                             \
    F(ld1_4, "ld1 {v0.4s-v3.4s}, [x0], #64", 64)                  \
    F(ld1_reg, "ld1 {v0.8b, v1.8b}, [x0], x2", 5)                 \
    F(ld2, "ld2 {v0.8h, v1.8h}, [x0]", 0)                         \
    F(ld3, "ld3 {v0.4s-v2.4s}, [x0], #48", 48)                    \
    F(ld4, "ld4 {v0.16b-v3.16b}, [x0]", 0)                        \
    F(st1_1, "st1 {v0.16b}, [x0]", 0)                             \
    F(st1_4, "st1 {v0.4s-v3.4s}, [x0], #64", 64)                  \
    F(st2, "st2 {v0.8h, v1.8h}, [x0]", 0)                         \
    F(st3, "st3 {v0.4s-v2.4s}, [x0], #48", 48)                    \
    F(st4, "st4 {v0.16b-v3.16b}, [x0], x2", 5)                    \
    F(ld1_lane, "ld1 {v0.s}[1], [x0]", 0)                         \
    F(ld2_lane, "ld2 {v0.h, v1.h}[3], [x0], #4", 4)               \
    F(ld1r, "ld1r {v0.4s}, [x0]", 0)                              \
    F(ld4r, "ld4r {v0.8b-v3.8b}, [x0], #4", 4)                    \
    F(st1_lane, "st1 {v0.d}[1], [x0]", 0)                         \
    F(st4_lane, "st4 {v0.b-v3.b}[5], [x0], #4", 4)                \
    F(ldxr, "ldxr x3, [x0]\n  stxr w4, x3, [x0]", 0)              \
    F(ldxp, "ldaxp x3, x4, [x0]\n  stlxp w5, x4, x3, [x0]", 0)    \
    F(ldadd, "ldadd x3, x4, [x0]", 0)                             \
    F(swp, "swpb w3, w4, [x0]", 0)                                \
    F(cas, "cas x3, x4, [x0]", 0)                                 \
    F(casp, "casp x4, x5, x4, x5, [x0]", 0)                       \
    F(zva, "dc zva, x0", 0)

#define DEFINE(name, insn, delta) FORM(f_##name, insn)
FORMS(DEFINE)

static const struct {
    const char *name;
    form_fn fn;
    int64_t delta;
} forms[] = {
#define ROW(name, insn, delta) {#name, f_##name, delta},
    FORMS(ROW)
};

static int bad;

static void fail(const char *what, const char *name, unsigned long long got, unsigned long long want) {
    if (bad++ < 12)
        printf("FAIL: %s %s: got %#llx want %#llx\n", name, what, got, want);
}

static uint8_t mem[1024] __attribute__((aligned(64)));

struct result {
    uint8_t mem[sizeof(mem)];
    uint8_t io[96];
    uint64_t base;
};

static void run(int f, uint64_t tag, struct result *r) {
    for (size_t i = 0; i < sizeof(mem); i++)
        mem[i] = (uint8_t)(i * 7 + 0x85);
    for (size_t i = 0; i < sizeof(r->io); i++)
        r->io[i] = (uint8_t)(i * 13 + 0x11);
    uint64_t base = (uint64_t)(mem + 512);
    r->base = forms[f].fn(base | tag, r->io, 5);
    // ldraa's base is signed on entry: only its writeback is a pointer again
    uint64_t want = (base | tag) + forms[f].delta;
    if (r->base != want)
        fail("writeback", forms[f].name, r->base, want);
    r->base &= ~TAG;
    memcpy(r->mem, mem, sizeof(mem));
}

static void values(void) {
    static struct result first, r;
    for (size_t f = 0; f < sizeof(forms) / sizeof(forms[0]); f++) {
        static const uint64_t tags[] = {0, TAG, TAG, 0};
        for (int pass = 0; pass < 4; pass++) {
            run(f, tags[pass], pass ? &r : &first);
            if (!pass)
                continue;
            if (memcmp(r.mem, first.mem, sizeof(mem)))
                fail("memory differs, pass", forms[f].name, pass, 0);
            if (memcmp(r.io, first.io, sizeof(r.io)))
                fail("registers differ, pass", forms[f].name, pass, 0);
        }
    }
}

// true faults: every case has sites of its own, so its first fault is on the raw translation
#define FAULT_FORMS(F, C)                           \
    F(C, ldr, "ldr x3, [x0, #8]", 8, 0)             \
    F(C, str, "str x3, [x0, #8]", 8, 1)             \
    F(C, ldr_pre, "ldr x3, [x0, #16]!", 16, 0)      \
    F(C, str_post, "str x3, [x0], #8", 0, 1)        \
    F(C, ldp, "ldp x3, x4, [x0, #16]", 16, 0)       \
    F(C, stp_q, "stp q0, q1, [x0, #32]", 32, 1)     \
    F(C, ldr_reg, "ldr d0, [x0, x2, lsl #3]", 40, 0) \
    F(C, ld1_4, "ld1 {v0.4s-v3.4s}, [x0], #64", 0, 0) \
    F(C, st1_lane, "st1 {v0.s}[1], [x0]", 0, 1)     \
    F(C, stlr, "stlr x3, [x0]", 0, 1)               \
    F(C, ldapr, "ldapr x3, [x0]", 0, 0)             \
    F(C, ldxr, "ldxr x3, [x0]", 0, 0)               \
    F(C, ldadd, "ldadd x3, x4, [x0]", 0, 1)

#define FAULT_DEFINE(C, name, insn, off, write) FORM(f_##C##_##name, insn)
#define FAULT_ROW(C, name, insn, off, write) {#C "_" #name, f_##C##_##name, off, write},
struct fault_form {
    const char *name;
    form_fn fn;
    uint64_t off;
    int write;
};
#define CASE(C)                          \
    FAULT_FORMS(FAULT_DEFINE, C)         \
    static const struct fault_form C##_forms[] = {FAULT_FORMS(FAULT_ROW, C)};
CASE(plain_unmapped)
CASE(tagged_unmapped)
CASE(plain_none)
CASE(tagged_none)
CASE(plain_ro)
CASE(tagged_ro)
CASE(high)
CASE(high_tagged)
#define NFAULT (sizeof(high_forms) / sizeof(high_forms[0]))

static __thread sigjmp_buf out;
static __thread siginfo_t seen;
static __thread uint64_t seen_base, seen_far;

static void on_fault(int sig, siginfo_t *si, void *context) {
    (void)sig;
    seen = *si;
    seen_base = ((ucontext_t *)context)->uc_mcontext.regs[0];
    seen_far = ((ucontext_t *)context)->uc_mcontext.fault_address;
    siglongjmp(out, 1);
}

// `addr_mask`: the bits of si_addr that are checked; 0: si_addr is printed by no one, the host may lose it
static void fault(const struct fault_form *f, uint64_t base, int sig, int code, uint64_t addr, int check_addr) {
    static uint8_t io[96];
    for (int again = 0; again < 2; again++) {
        memset(&seen, 0, sizeof(seen));
        if (!sigsetjmp(out, 1)) {
            f->fn(base, io, 5);
            fail("did not fault, pass", f->name, again, 1);
            continue;
        }
        if (seen.si_signo != sig)
            fail("signal", f->name, seen.si_signo, sig);
        if (code && seen.si_code != code)
            fail("si_code", f->name, seen.si_code, code);
        if (check_addr && (uint64_t)seen.si_addr != addr)
            fail("si_addr", f->name, (uint64_t)seen.si_addr, addr);
        if (seen_base != base)
            fail("base written", f->name, seen_base, base);
    }
}

static void faults(void) {
    size_t page = (size_t)sysconf(_SC_PAGESIZE);
    uint8_t *p = mmap(NULL, 3 * page, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    uint64_t unmapped = (uint64_t)p, none = (uint64_t)p + page, ro = (uint64_t)p + 2 * page;
    mprotect((void *)none, page, PROT_NONE);
    munmap((void *)unmapped, page);

    static char stack[1 << 16];
    stack_t ss = {.ss_sp = stack, .ss_size = sizeof(stack)};
    sigaltstack(&ss, NULL);
    struct sigaction sa = {.sa_sigaction = on_fault, .sa_flags = SA_SIGINFO | SA_ONSTACK};
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGBUS, &sa, NULL);

    for (size_t i = 0; i < NFAULT; i++) {
        uint64_t off = plain_unmapped_forms[i].off;
        fault(&plain_unmapped_forms[i], unmapped + 64, SIGSEGV, SEGV_MAPERR, unmapped + 64 + off, 1);
        fault(&tagged_unmapped_forms[i], (unmapped + 64) | TAG, SIGSEGV, SEGV_MAPERR, unmapped + 64 + off, 1);
        fault(&plain_none_forms[i], none + 64, SIGSEGV, SEGV_ACCERR, none + 64 + off, 1);
        fault(&tagged_none_forms[i], (none + 64) | TAG, SIGSEGV, SEGV_ACCERR, none + 64 + off, 1);
        if (plain_ro_forms[i].write) {
            fault(&plain_ro_forms[i], ro + 64, SIGSEGV, SEGV_ACCERR, ro + 64 + off, 1);
            fault(&tagged_ro_forms[i], (ro + 64) | TAG, SIGSEGV, SEGV_ACCERR, ro + 64 + off, 1);
        }
        // bit 55 set is no tag: the address stays. A host may not report a non-canonical address, so only the signal is fixed here; what si_addr holds is printed under -v.
        fault(&high_forms[i], (unmapped + 64) | BIT55, SIGSEGV, 0, 0, 0);
        fault(&high_tagged_forms[i], (unmapped + 64) | BIT55 | TAG, SIGSEGV, 0, 0, 0);
    }
}

// si_addr and si_code of the bit 55 faults, for a report
static void show_high(void) {
    static uint8_t io[96];
    uint64_t bases[] = {0x0080000000001040ull, 0xb480000000001040ull};
    for (int i = 0; i < 2; i++) {
        if (!sigsetjmp(out, 1))
            f_high_ldr(bases[i], io, 0);
        printf("bit55: base %#llx si_code %d si_addr %#llx far %#llx\n", (unsigned long long)bases[i], seen.si_code,
               (unsigned long long)seen.si_addr, (unsigned long long)seen_far);
    }
}

// threads at one unlearned site
#define NRACE 256
#define NTHREAD 4
extern char race_sites[];
__asm__(".text\n.globl race_sites\nrace_sites:\n.rept 256\n  ldr x0, [x0]\n  ret\n.endr\n");

static pthread_barrier_t barrier;
static uint64_t word = 0x1122334455667788ull;
static atomic_int race_bad;

static void *racer(void *arg) {
    (void)arg;
    for (int i = 0; i < NRACE; i++) {
        uint64_t (*site)(uint64_t) = (uint64_t (*)(uint64_t))(race_sites + 8 * i);
        pthread_barrier_wait(&barrier);
        if (site((uint64_t)&word | TAG) != word || site((uint64_t)&word) != word)
            atomic_fetch_add(&race_bad, 1);
    }
    return NULL;
}

int main(int argc, char **argv) {
    values();
    pthread_t t[NTHREAD];
    pthread_barrier_init(&barrier, NULL, NTHREAD);
    for (int i = 0; i < NTHREAD; i++)
        pthread_create(&t[i], NULL, racer, NULL);
    for (int i = 0; i < NTHREAD; i++)
        pthread_join(t[i], NULL);
    if (race_bad)
        fail("wrong values", "race", race_bad, 0);
    faults();
    if (argc > 1 && !strcmp(argv[1], "-v"))
        show_high();
    printf(bad ? "tcg_untag: %d failures\n" : "tcg_untag ok\n", bad);
    return bad != 0;
}
