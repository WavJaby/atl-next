// SPDX-License-Identifier: AGPL-3.0-or-later
// Main executable of the Q4-5 dlopen gate (xtask `test qemu-linker`, harness qemu_dlopen, QEMU bridge plan Q4-5): a PIE with DT_NEEDED on libc.so (the guest's stub libc, whose constructor intercepts its stubs) and libdl.so.
// The guest linker loads it as argv[1]; the host then calls these functions through the crossing (`Guest::call`), so this code's dlopen runs on the guest.
// `libfix.so` is found by name through LD_LIBRARY_PATH (the gate's library path).
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
// the pinned bionic <android/dlext.h> (xtask passes its path), not the NDK sysroot's copy
#include ATL_DLEXT_H

__attribute__((used, noinline)) void *fx_open(void) {
    return dlopen("libfix.so", RTLD_NOW);
}

__attribute__((used, noinline)) void *fx_fix_value(void *h) {
    return dlsym(h, "fix_value");
}

__attribute__((used, noinline)) void *fx_fix_ctor_value(void *h) {
    return dlsym(h, "fix_ctor_value");
}

// A heap block of the guest libc's allocator (check m: a 32-bit guest's must be its own, below 4 GiB, with no host pointer refused). Kept: the gate only reads its address.
__attribute__((used, noinline)) void *fx_malloc(void) {
    return malloc(64);
}

// The last dl error (NULL when none): the host prints it when dlopen or dlsym fails.
__attribute__((used, noinline)) const char *fx_dlerror(void) {
    return dlerror();
}

// The linker namespace probe (qemu_dlopen/namespace.rs). Blocks come from the guest's allocator, so a 32-bit guest can address them; kept for the run.
__attribute__((used, noinline)) void *fx_ns_alloc(size_t n) {
    return calloc(1, n);
}

// A zeroed android_dlextinfo that loads into `ns`.
__attribute__((used, noinline)) android_dlextinfo *fx_ns_extinfo(struct android_namespace_t *ns) {
    android_dlextinfo *info = calloc(1, sizeof(*info));
    if (info != NULL) {
        info->flags = ANDROID_DLEXT_USE_NAMESPACE;
        info->library_namespace = ns;
    }
    return info;
}

// Reads this thread's guest errno, storing `value` first when `set`.
__attribute__((used, noinline)) int fx_ns_errno(int set, int value) {
    if (set) errno = value;
    return errno;
}

// Never run (the host calls the functions above, not _start): crtbegin_dynamic.o needs a main to link.
int main(void) {
    return 0;
}
