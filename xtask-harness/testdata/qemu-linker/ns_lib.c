// SPDX-License-Identifier: AGPL-3.0-or-later
// Fixture DSOs of the linker namespace probe (xtask `test qemu-linker --namespace`), one role per build (-DNS_<ROLE>), each -nostdlib: DT_NEEDED is only what the role names.
// private (provider dir only); public (provider dir, needs private); sibling (app default dir); own (app LD dir, needs sibling, holds the constructor marker); permitted (permitted dir); needs (app LD dir, needs own + private, its constructor sets own's marker).
// The returned numbers are the probe's expected values.

#if defined(NS_PRIVATE)
int ns_private_value(void) {
    return 0x7a11;
}
#elif defined(NS_PUBLIC)
int ns_private_value(void);
int ns_public_value(void) {
    return ns_private_value() + 1;
}
#elif defined(NS_SIBLING)
int ns_sibling_value(void) {
    return 0x51b1;
}
#elif defined(NS_OWN)
int ns_sibling_value(void);
static int marker;
int ns_own_value(void) {
    return ns_sibling_value() + 1;
}
void ns_own_mark(void) {
    marker = 1;
}
int ns_own_marker(void) {
    return marker;
}
#elif defined(NS_PERMITTED)
int ns_permitted_value(void) {
    return 0x3e37;
}
#elif defined(NS_NEEDS)
int ns_private_value(void);
void ns_own_mark(void);
__attribute__((constructor)) static void needs_ctor(void) {
    ns_own_mark();
}
int ns_needs_value(void) {
    return ns_private_value() + 2;
}
#elif defined(NS_NEEDS_CUTILS)
/* LN5 (--callbacks): DT_NEEDED is the app's own library and the platform's libcutils.so, linked against a link-only stub (not shipped). Uses nothing from libcutils, so the real guest libcutils satisfies its relocations in the baseline. */
void ns_own_mark(void);
__attribute__((constructor)) static void needs_ctor(void) {
    ns_own_mark();
}
#else
#error "no NS_<ROLE> given"
#endif
