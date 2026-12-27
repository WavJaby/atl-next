// SPDX-License-Identifier: AGPL-3.0-or-later
// The translated side: the same workloads behind one JNI call, lines to the app's log. CPU workloads first, then the GL ones into the activity's surface.
#include <android/log.h>
#include <android/native_window_jni.h>
#include <jni.h>

#include "workloads.h"

static void line(const char *text) { __android_log_write(ANDROID_LOG_INFO, "AtlTranslationCost", text); }

JNIEXPORT void JNICALL Java_com_example_atltranslationcost_Main_run(JNIEnv *env, jclass cls, jobject surface) {
  (void)cls;
  wl_run(WL_FRAMES, NULL, line);
  ANativeWindow *window = ANativeWindow_fromSurface(env, surface);
  // a failure has logged its line: the missing GL lines are the gate's verdict
  wl_gl_run(WL_FRAMES, NULL, line, window);
  ANativeWindow_release(window);
  line("workloads done");
}

JNIEXPORT jint JNICALL Java_com_example_atltranslationcost_Main_fps(JNIEnv *env, jclass cls) {
  (void)env;
  (void)cls;
  return wl_gl_fps();
}
