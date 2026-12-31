// SPDX-License-Identifier: AGPL-3.0-or-later
// The library of the owner package (xtask test foreign-lib): JNI methods the caller's process runs.
#include <dlfcn.h>
#include <jni.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

extern char **environ;

JNIEXPORT jint JNICALL Java_com_example_atlforeignowner_Lib_value(JNIEnv *env, jclass type)
{
    (void)env;
    (void)type;
    return 4711;
}

typedef jint (*GetCreatedJavaVMs)(JavaVM **, jsize, jsize *);
typedef jint (*CreateJavaVM)(JavaVM **, JNIEnv **, void *);
typedef jint (*GetDefaultJavaVMInitArgs)(void *);

// libnativehelper's invocation API as an app looks it up (foreign_lib.rs INVOCATION).
JNIEXPORT jstring JNICALL Java_com_example_atlforeignowner_Lib_invocation(JNIEnv *env, jclass type)
{
    (void)type;
    void *lib = dlopen("libnativehelper.so", RTLD_NOW);
    if (!lib)
        return (*env)->NewStringUTF(env, dlerror());
    GetCreatedJavaVMs get = (GetCreatedJavaVMs)dlsym(lib, "JNI_GetCreatedJavaVMs");
    CreateJavaVM create = (CreateJavaVM)dlsym(lib, "JNI_CreateJavaVM");
    GetDefaultJavaVMInitArgs defaults = (GetDefaultJavaVMInitArgs)dlsym(lib, "JNI_GetDefaultJavaVMInitArgs");
    if (!get || !create || !defaults)
        return (*env)->NewStringUTF(env, "missing symbol");

    JavaVM *own = NULL;
    (*env)->GetJavaVM(env, &own);
    JavaVM *const untouched = (JavaVM *)(uintptr_t)0x5a5a;
    JNIEnv *const env_untouched = (JNIEnv *)(uintptr_t)0x5a5a;

    JavaVM *one[2] = {untouched, untouched};
    jsize count = -1;
    jint rc = get(one, 1, &count);
    // a zero-size buffer: the count is written, the buffer is not
    JavaVM *zero[1] = {untouched};
    jsize zero_count = -1;
    jint zero_rc = get(zero, 0, &zero_count);

    JavaVM *second_vm = untouched;
    JNIEnv *second_env = env_untouched;
    JavaVMInitArgs args = {JNI_VERSION_1_6, 0, NULL, JNI_FALSE};
    jint second = create(&second_vm, &second_env, &args);
    int outs_kept = second_vm == untouched && second_env == env_untouched;
    args.version = JNI_VERSION_1_1;
    jint old_version = create(&second_vm, &second_env, &args);
    args.version = JNI_VERSION_1_6;

    char out[256];
    snprintf(out, sizeof out,
             "rc=%d count=%d own=%d past=%d zero-rc=%d zero-count=%d zero-kept=%d second=%d outs-kept=%d version-1.1=%d defaults=%d",
             rc, count, one[0] == own, one[1] == untouched, zero_rc, zero_count, zero[0] == untouched, second, outs_kept,
             old_version, defaults(&args));
    return (*env)->NewStringUTF(env, out);
}

// The environment as this library's libc has it (foreign_lib.rs judge_environ).
JNIEXPORT jstring JNICALL Java_com_example_atlforeignowner_Lib_getenv(JNIEnv *env, jclass type, jstring name)
{
    (void)type;
    const char *n = (*env)->GetStringUTFChars(env, name, NULL);
    const char *value = getenv(n);
    (*env)->ReleaseStringUTFChars(env, name, n);
    return value ? (*env)->NewStringUTF(env, value) : NULL;
}

// null value: unsetenv
JNIEXPORT void JNICALL Java_com_example_atlforeignowner_Lib_setenv(JNIEnv *env, jclass type, jstring name, jstring value)
{
    (void)type;
    const char *n = (*env)->GetStringUTFChars(env, name, NULL);
    if (value) {
        const char *v = (*env)->GetStringUTFChars(env, value, NULL);
        setenv(n, v, 1);
        (*env)->ReleaseStringUTFChars(env, value, v);
    } else {
        unsetenv(n);
    }
    (*env)->ReleaseStringUTFChars(env, name, n);
}

// The names of `environ`, space separated.
JNIEXPORT jstring JNICALL Java_com_example_atlforeignowner_Lib_names(JNIEnv *env, jclass type)
{
    (void)type;
    char names[4096] = "";
    size_t used = 0;
    for (char **e = environ; e && *e; e++) {
        int len = (int)strcspn(*e, "=");
        int n = snprintf(names + used, sizeof names - used, "%.*s ", len, *e);
        if (n < 0 || used + (size_t)n >= sizeof names)
            break;
        used += (size_t)n;
    }
    return (*env)->NewStringUTF(env, names);
}
