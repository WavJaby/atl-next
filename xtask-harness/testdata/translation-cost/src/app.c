// SPDX-License-Identifier: AGPL-3.0-or-later
// The translated side: the same workloads behind one JNI call, lines to the app's log.
#include <android/log.h>
#include <jni.h>

#include "workloads.h"

static void line(const char *text) { __android_log_write(ANDROID_LOG_INFO, "AtlTranslationCost", text); }

JNIEXPORT void JNICALL Java_com_example_atltranslationcost_Main_run(JNIEnv *env, jclass cls) {
  (void)env;
  (void)cls;
  wl_run(WL_FRAMES, NULL, line);
}
