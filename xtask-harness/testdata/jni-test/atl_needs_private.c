// SPDX-License-Identifier: AGPL-3.0-or-later
// LN3 row 3 fixture: DT_NEEDED libcutils.so (a private platform library; jni_fixture.rs links it --no-as-needed against an empty stub), no bundled copy. AOSP refuses it before initialisation,
// so the constructor's marker line must stay absent; a load that reaches the constructor logs it (app.rs NEEDS_PRIVATE_MARKER).
#include <android/log.h>

__attribute__((constructor)) static void marker(void)
{
    __android_log_print(ANDROID_LOG_WARN, "AtlNeedsPrivate", "constructor ran");
}

__attribute__((visibility("default")))
int atl_needs_private_answer(void)
{
    return 3;
}
