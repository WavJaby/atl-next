// SPDX-License-Identifier: AGPL-3.0-or-later
// `xtask test block-ads`: the guest's own getaddrinfo, the way an app's native code resolves.
#include <jni.h>
#include <netdb.h>
#include <stdio.h>

JNIEXPORT jstring JNICALL Java_com_example_atlblockads_Main_resolve(JNIEnv *env, jclass cls, jstring name)
{
    const char *host = (*env)->GetStringUTFChars(env, name, NULL);
    struct addrinfo hints = {.ai_socktype = SOCK_STREAM}, *res = NULL;
    char text[64];
    int rc = getaddrinfo(host, "1", &hints, &res);
    if (rc != 0 || getnameinfo(res->ai_addr, res->ai_addrlen, text, sizeof text, NULL, 0, NI_NUMERICHOST) != 0)
        snprintf(text, sizeof text, "failed");
    if (res != NULL)
        freeaddrinfo(res);
    (*env)->ReleaseStringUTFChars(env, name, host);
    return (*env)->NewStringUTF(env, text);
}
