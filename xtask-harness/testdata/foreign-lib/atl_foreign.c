// SPDX-License-Identifier: AGPL-3.0-or-later
// The library of the owner package (xtask test foreign-lib): one JNI method the caller's process runs.
#include <jni.h>

JNIEXPORT jint JNICALL Java_com_example_atlforeignowner_Lib_value(JNIEnv *env, jclass type)
{
    (void)env;
    (void)type;
    return 4711;
}
