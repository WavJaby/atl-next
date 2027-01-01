/* SPDX-License-Identifier: AGPL-3.0-or-later */
/*
 * The engine C ABI. The engine `.so` (libatl_engine_<arch>.so) exports one table, atl_engine, through its version script (atl_bridgegen::engine_abi::version_script), plus the TLS names the engine reads with dlsym (thread_cpu, helper_retaddr). The Rust mirror is crates/atl-engine-api/src/lib.rs; atl-qemu-engine's build script checks every layout and value here through clang.
 * Host: refuses an engine whose major differs from its own, or whose size is below atl_engine's size as the host knows it, or whose minor or entries are older than the host's (host and engine are built together, so the host requires what it calls). Minor versions only append fields.
 * One engine per process: create once. The booted engine lives until the process ends (QEMU's main never returns), so destroy has nothing to free.
 * Threads: create runs on the thread that loaded the engine (-EINVAL elsewhere): QEMU's constructor registered that thread with its RCU, and create moves the registration to the engine's boot thread. map and destroy run on any thread. attach_ex gives the calling thread its CPU; call and detach take that CPU and must run on the thread that attached it.
 * Errors: 0 or -errno: -EINVAL (bad argument or state), -EEXIST (second create), -EIO (boot or mapping failed), -ENOMEM (no window). A call on a bad engine or CPU aborts the process.
 */
#ifndef ATL_ENGINE_H
#define ATL_ENGINE_H

#include <stdbool.h>
#include <stdint.h>

#define ATL_ENGINE_ABI_MAJOR 7
#define ATL_ENGINE_ABI_MINOR 1

/* atl_host.flags: a guest 16-byte cmpxchg takes a hashed lock instead of stopping the other threads, where the host CPU has no such instruction (riscv64); no effect elsewhere. */
#define ATL_HOST_CAS16_LOCK 0x1u
/* atl_host.flags: guest float may differ in NaN payloads, cumulative flags and estimates, for speed; A64 guest on a riscv64 host, no effect elsewhere. */
#define ATL_HOST_RELAXED_FLOAT 0x2u
/* atl_host.flags: the engine clears its translated code once, when the guest has translated much and then little new for a while. */
#define ATL_HOST_CODE_CLEAR 0x4u

/* Bytes between two of the guest's V registers as an entry sees them (atl_entry_fn): the low 64 bits of v<i> are at byte i * ATL_VREG_STRIDE. */
#define ATL_VREG_STRIDE 16

/* Lanes per bank of atl_lanes: the argument registers of the widest guest convention (aarch64 x0..x7, v0..v7). A trap's stack window (stack_window) is 16 guest stack slots. */
#define ATL_LANE_REGS 8
#define ATL_LANE_FP 8
#define ATL_LANE_STACK 16

/* Page protection, QEMU's page flags (include/exec/page-protection.h). */
#define ATL_PROT_READ 0x1u
#define ATL_PROT_WRITE 0x2u
#define ATL_PROT_EXEC 0x4u

enum atl_trap_kind {
    /* regs[0] = auxv (first argument register), regs[1] = return stub (second); the answer is the boot executable's exit status. */
    ATL_TRAP_BOOT = 0,
    /* A host call (svc #CALL): trap_ex, lanes in; the answer is lanes->ret and lanes->fp[0]. */
    ATL_TRAP_CALL = 1,
    /* A binding thunk: id = its slot; trap_ex, lanes in; the answer is lanes->ret and lanes->fp[0]. */
    ATL_TRAP_BIND = 2,
    /* A value reported for a gate: regs[0] = the first argument register; the answer is ignored. */
    ATL_TRAP_REPORT = 3,
};

typedef struct atl_engine_handle atl_engine_handle; /* opaque, one per process */
typedef struct atl_cpu atl_cpu;       /* opaque, one per attached host thread */
typedef struct atl_trap atl_trap;     /* opaque, one running CALL / BIND trap: valid until its trap_ex returns, on its thread */

/* The lanes of a call or trap, guest-neutral: each bank holds one convention's slots in order, zero-extended to 64 bits, unused lanes 0. Which lanes a guest uses is its calling convention's, not the ABI's:
 * regs: the integer argument registers (aarch64 AAPCS64 x0..x7; arm AAPCS32 r0..r3).
 * fp: the low 64 bits of the fp argument registers (aarch64 v0..v7; arm softfp none: fp values travel in regs and stack); out, fp[0] is the fp result (aarch64 v0).
 * ret: out, the integer result registers (aarch64 x0, x1; arm r0, r1: a 64-bit or softfp double result is the pair). The answer of a call or trap is ret and fp[0]. */
typedef struct atl_lanes {
    uint64_t regs[ATL_LANE_REGS];
    uint64_t fp[ATL_LANE_FP];
    uint64_t ret[2];
} atl_lanes;

/* The guest stack of an attach_ex, bionic's per-thread layout: a PROT_NONE guard of `guard` bytes right below a stack of `size` bytes; sp starts at base + len. In: size and guard, each rounded up to whole pages; 0 = the default (size 1 MiB, guard one page). Out: base and len, the usable stack (what bionic's pthread_getattr_np reports). */
typedef struct atl_stack {
    uint64_t size;
    uint64_t guard;
    uint64_t base;
    uint64_t len;
} atl_stack;

/* A binding call made from translated code (A64 guest). x: the guest's x0.., 8 bytes apart; v: its V registers, ATL_VREG_STRIDE apart. Reads its arguments there, calls `target`, and writes the result back (x[0]; or v0's low and high halves). Runs on the guest's thread as a trap does (end_call works; it may call back into the engine). */
typedef void (*atl_entry_fn)(uint64_t *x, uint64_t *v, uintptr_t target);

typedef struct atl_entry {
    atl_entry_fn fn;
    uintptr_t target;
} atl_entry;

typedef struct atl_host {
    uint32_t major, minor, size;
    void *ctx;
    /* BOOT and REPORT. Called on the guest's thread, inside the trap; may call back into the engine (create published the handle before BOOT). */
    uint64_t (*trap)(void *ctx, uint32_t kind, uint32_t id, const uint64_t regs[8]);
    /* CALL and BIND, the same contract with lanes; the answer is lanes->ret and lanes->fp[0]. The host owns lanes until it returns (it may rewrite them). Stack arguments are not in lanes: the host asks stack_window(trap) for them. */
    void (*trap_ex)(void *ctx, uint32_t kind, uint32_t id, atl_trap *trap, atl_lanes *lanes);
    /* 3.1: a guest fault the engine is about to hand to its guest delivery; info / ucontext are the kernel's siginfo_t * / ucontext_t *. Signal context, every signal blocked, possibly on a guest thread pointer: async-signal-safe, no TLS, must return. */
    void (*fault_report)(void *ctx, int sig, void *info, void *ucontext);
    /* 7: asked while a binding thunk `id` is translated, on the translating thread. 0 with *out filled: the thunk calls out->fn(x, v, out->target) with no trap_ex, and the answer holds for the life of the process. Nonzero: the trap stays. */
    int (*entry)(void *ctx, uint32_t id, atl_entry *out);
    /* 7.1: ATL_HOST_* switches, fixed for the engine's life. Read only when size covers it, else 0. */
    uint32_t flags;
} atl_host;

typedef struct atl_engine {
    uint32_t major, minor, size;
    /* boot_exe: NUL-terminated path of a static guest executable; the engine runs its own QEMU main on a helper thread with its own command line (the host passes no QEMU flags). *out is written before QEMU runs; returns after BOOT. */
    int (*create)(const atl_host *host, const char *boot_exe, atl_engine_handle **out);
    void (*destroy)(atl_engine_handle *engine);
    /* Marks [start, start + len) as guest-mapped with prot (identity addresses: guest = host). */
    int (*map)(atl_engine_handle *engine, uint64_t start, uint64_t len, uint32_t prot);
    /* Gives the calling thread its guest CPU (a copy of the boot CPU, as clone makes one) on a sized guest stack: stack in (size, guard; 0 = default) and out (base, len). */
    int (*attach_ex)(atl_engine_handle *engine, atl_stack *stack, atl_cpu **out);
    void (*detach)(atl_engine_handle *engine, atl_cpu *cpu);
    /* Runs guest f on cpu; *tp is the thread pointer in and out. lanes in and out: regs and fp are the callee's register arguments; the answer is lanes->ret and lanes->fp[0]. stack: the callee's stack_words stack arguments, any count, one guest stack slot each (aarch64 8 bytes, arm the low 4), written in order from the callee's sp, which lies that far below the interrupted sp; read only before the guest runs, NULL allowed when stack_words is 0. */
    void (*call_ex)(atl_engine_handle *engine, atl_cpu *cpu, uint64_t *tp, uint64_t f, atl_lanes *lanes, const uint64_t *stack, uint64_t stack_words);
    /* The engine's part of a host SIGSEGV / SIGBUS handler, for a special handler in front of the process's user action (ART sigchain via NativeBridge getSignalHandler). info is the kernel's siginfo_t *, ucontext its ucontext_t *. True: the engine took the signal (a guest fault, delivered to the guest; or the translator's own fatal exit). False: not the engine's, pass it on. Signal context, on the thread that took the signal, with every signal blocked; may not return (it longjmps into the guest CPU loop), so the caller registers it as no-return (sigchain SIGCHAIN_ALLOW_NORETURN). False before create has booted. */
    bool (*fault)(int sig, void *info, void *ucontext);
    /* From inside a CALL or BIND trap callback, on the trapping thread: when the innermost trap of this thread returns, the guest call it interrupted (the innermost call_ex on this thread's CPU) ends at once with the trap's answer as its answer, instead of resuming the trapping guest code. For a thread-exit call that never returns to its guest caller (bionic pthread_exit). 0, or -EINVAL when no trap of this thread is running. */
    int (*end_call)(atl_engine_handle *engine);
    /* 4.1: a fresh zeroed anonymous window of len bytes (rounded up to pages) that the guest can address, mapped and marked guest-mapped with prot; *out = its address (identity: guest = host). The window allocator for every host allocation a guest dereferences: a 32-bit guest's window lies below 4 GiB in a host hole (hint-less probe with MAP_FIXED_NOREPLACE, never MAP_32BIT), coexisting with low mappings the engine did not make. Any thread after create; freed only with unmap_window. -EINVAL, or -ENOMEM when no hole fits. */
    int (*map_window)(atl_engine_handle *engine, uint64_t len, uint32_t prot, uint64_t *out);
    /* 4.2: gives back [start, start + len) of a map_window window (len rounded up to pages): host unmap and guest page marks cleared in one step under the engine's mmap lock (the guest's own munmap), so the range is free for the next host or guest mapping. Nothing may run guest code in it after. Any thread after create. 0, or -EINVAL (start not page aligned, empty or outside the guest's range). */
    int (*unmap_window)(atl_engine_handle *engine, uint64_t start, uint64_t len);
    /* 4.3: the host address of the guest pc that a guest fault on the calling thread interrupted, for the fault report's module line. Signal context, on the faulting thread, from inside the report: restores the guest CPU to the fault's host pc (QEMU's adjust_signal_pc and cpu_restore_state) and answers g2h(pc). 0 when the thread has no guest CPU or the host pc does not resolve to a guest pc. */
    uint64_t (*fault_pc)(atl_engine_handle *engine, void *ucontext);
    /* The stack window of the running trap: ATL_LANE_STACK words, the argument slots at the trapping code's sp, one guest stack slot each (aarch64 8 bytes, arm 4 bytes, zero-extended); a slot past the guest's readable memory reads 0. */
    void (*stack_window)(atl_engine_handle *engine, atl_trap *trap, uint64_t *out);
    /* 6.1: brackets the host fork() of a guest fork, on the forking guest thread inside its trap (QEMU's fork_start / fork_end): fork_start stops every guest CPU and takes QEMU's locks; fork_end (pid: fork()'s answer) releases them and, in the child, drops the other threads' CPUs. The host takes its own locks first: a CPU that fork_start waits for may be waiting for one of them. */
    void (*fork_start)(atl_engine_handle *engine);
    void (*fork_end)(atl_engine_handle *engine, int32_t pid);
} atl_engine;

#endif /* ATL_ENGINE_H */
