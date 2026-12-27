// SPDX-License-Identifier: AGPL-3.0-or-later
// `xtask test native-activity`: a NativeActivity app's native code. One log line per fact, `AtlNativeActivity: #<instance> <fact>`, which the gate reads.
// Instance 1: draws, takes the gate's pointer and key input, and on the release of KEYCODE_A calls the four ANativeActivity_* window and keyboard functions, onLowMemory and onConfigurationChanged of its Java object, and resizes its window.
// The resize callback then reads the window attributes those functions set and calls recreate(): the old activity saves its state and is destroyed.
// Instance 2: reads the saved state, draws and calls ANativeActivity_finish.
#include <android/asset_manager.h>
#include <android/input.h>
#include <android/log.h>
#include <android/looper.h>
#include <android/native_activity.h>
#include <android/native_window.h>
#include <android/window.h>
#include <jni.h>
#include <stdlib.h>
#include <string.h>

#define EXPORT __attribute__((visibility("default")))
#define SAY(app, fmt, ...) __android_log_print(ANDROID_LOG_INFO, "AtlNativeActivity", "#%d " fmt, (app)->n, ##__VA_ARGS__)
#define PACKAGE "com.example.atlnativeactivity"
// instance 1's saved state; AOSP frees it with free()
#define STATE "atl-state-of-1"

struct app {
    int n;
    ANativeActivity* activity;
    AInputQueue* queue;
    int resizing;
};

// the library outlives recreate(): the process's activity count
static int instances;

static const char* yes(int ok) { return ok ? "ok" : "BAD"; }

// the record the activity's callbacks find in `instance`, which only this code writes
static struct app* of(ANativeActivity* a) {
    struct app* app = a->instance;
    if (app == NULL || app->activity != a) {
        __android_log_print(ANDROID_LOG_ERROR, "AtlNativeActivity", "a callback's activity or instance is not onCreate's");
        abort();
    }
    return app;
}

static jobject call_object(JNIEnv* env, jobject o, const char* name, const char* sig) {
    jmethodID m = (*env)->GetMethodID(env, (*env)->GetObjectClass(env, o), name, sig);
    return (*env)->CallObjectMethod(env, o, m);
}

static void draw(struct app* app, ANativeWindow* window) {
    ANativeWindow_Buffer buffer;
    if (ANativeWindow_setBuffersGeometry(window, 0, 0, WINDOW_FORMAT_RGBA_8888) != 0 ||
        ANativeWindow_lock(window, &buffer, NULL) != 0) {
        SAY(app, "draw BAD");
        return;
    }
    memset(buffer.bits, 0x60, (size_t)buffer.stride * (size_t)buffer.height * 4);
    SAY(app, "draw %s", yes(ANativeWindow_unlockAndPost(window) == 0));
}

static void act(struct app* app) {
    ANativeActivity* a = app->activity;
    JNIEnv* env = a->env;
    ANativeActivity_setWindowFlags(a, AWINDOW_FLAG_KEEP_SCREEN_ON, 0);
    ANativeActivity_setWindowFormat(a, WINDOW_FORMAT_RGB_565);
    ANativeActivity_showSoftInput(a, ANATIVEACTIVITY_SHOW_SOFT_INPUT_IMPLICIT);
    ANativeActivity_hideSoftInput(a, ANATIVEACTIVITY_HIDE_SOFT_INPUT_IMPLICIT_ONLY);
    SAY(app, "functions called");
    jclass cls = (*env)->GetObjectClass(env, a->clazz);
    (*env)->CallVoidMethod(env, a->clazz, (*env)->GetMethodID(env, cls, "onLowMemory", "()V"));
    jobject resources = call_object(env, a->clazz, "getResources", "()Landroid/content/res/Resources;");
    jobject config = call_object(env, resources, "getConfiguration", "()Landroid/content/res/Configuration;");
    jmethodID changed = (*env)->GetMethodID(env, cls, "onConfigurationChanged", "(Landroid/content/res/Configuration;)V");
    (*env)->CallVoidMethod(env, a->clazz, changed, config);
    app->resizing = 1;
    jobject window = call_object(env, a->clazz, "getWindow", "()Landroid/view/Window;");
    jmethodID layout = (*env)->GetMethodID(env, (*env)->GetObjectClass(env, window), "setLayout", "(II)V");
    (*env)->CallVoidMethod(env, window, layout, 400, 300);
    SAY(app, "jni calls %s", yes(!(*env)->ExceptionCheck(env)));
}

static int on_input(int fd, int events, void* data) {
    (void)fd;
    (void)events;
    struct app* app = data;
    AInputEvent* ev = NULL;
    while (app->queue != NULL && AInputQueue_getEvent(app->queue, &ev) >= 0) {
        if (AInputQueue_preDispatchEvent(app->queue, ev)) continue;
        int release_a = 0;
        if (AInputEvent_getType(ev) == AINPUT_EVENT_TYPE_KEY) {
            int action = AKeyEvent_getAction(ev), code = AKeyEvent_getKeyCode(ev);
            SAY(app, "key action %d code %d", action, code);
            release_a = action == AKEY_EVENT_ACTION_UP && code == AKEYCODE_A;
        } else {
            SAY(app, "motion action %d at %d,%d", AMotionEvent_getAction(ev), (int)AMotionEvent_getX(ev, 0),
                (int)AMotionEvent_getY(ev, 0));
        }
        AInputQueue_finishEvent(app->queue, ev, 1);
        if (release_a && app->n == 1) act(app);
    }
    return 1;
}

static void on_start(ANativeActivity* a) { SAY(of(a), "onStart"); }
static void on_resume(ANativeActivity* a) { SAY(of(a), "onResume"); }
static void on_pause(ANativeActivity* a) { SAY(of(a), "onPause"); }
static void on_stop(ANativeActivity* a) { SAY(of(a), "onStop"); }
static void on_config(ANativeActivity* a) { SAY(of(a), "onConfigurationChanged"); }
static void on_low_memory(ANativeActivity* a) { SAY(of(a), "onLowMemory"); }
static void on_focus(ANativeActivity* a, int focused) { SAY(of(a), "onWindowFocusChanged %d", focused); }

static void* on_save(ANativeActivity* a, size_t* size) {
    struct app* app = of(a);
    char* state = strdup(STATE);
    *size = state == NULL ? 0 : sizeof(STATE);
    SAY(app, "onSaveInstanceState %zu", *size);
    return state;
}

static void on_destroy(ANativeActivity* a) {
    struct app* app = of(a);
    SAY(app, "onDestroy");
    a->instance = NULL;
    free(app);
}

static void on_window_created(ANativeActivity* a, ANativeWindow* window) {
    struct app* app = of(a);
    SAY(app, "onNativeWindowCreated %dx%d", ANativeWindow_getWidth(window), ANativeWindow_getHeight(window));
    draw(app, window);
    if (app->n == 2) {
        ANativeActivity_finish(a);
        SAY(app, "finish called");
    }
}

static void on_window_resized(ANativeActivity* a, ANativeWindow* window) {
    struct app* app = of(a);
    SAY(app, "onNativeWindowResized %dx%d", ANativeWindow_getWidth(window), ANativeWindow_getHeight(window));
    draw(app, window);
    if (!app->resizing) return;
    app->resizing = 0;
    JNIEnv* env = a->env;
    jobject w = call_object(env, a->clazz, "getWindow", "()Landroid/view/Window;");
    jobject attrs = call_object(env, w, "getAttributes", "()Landroid/view/WindowManager$LayoutParams;");
    jclass cls = (*env)->GetObjectClass(env, attrs);
    int flags = (*env)->GetIntField(env, attrs, (*env)->GetFieldID(env, cls, "flags", "I"));
    int format = (*env)->GetIntField(env, attrs, (*env)->GetFieldID(env, cls, "format", "I"));
    SAY(app, "attributes keep-screen-on %d format %d", (flags & AWINDOW_FLAG_KEEP_SCREEN_ON) != 0, format);
    jmethodID recreate = (*env)->GetMethodID(env, (*env)->GetObjectClass(env, a->clazz), "recreate", "()V");
    (*env)->CallVoidMethod(env, a->clazz, recreate);
}

static void on_window_redraw(ANativeActivity* a, ANativeWindow* window) {
    struct app* app = of(a);
    SAY(app, "onNativeWindowRedrawNeeded");
    draw(app, window);
}

static void on_window_destroyed(ANativeActivity* a, ANativeWindow* window) {
    (void)window;
    SAY(of(a), "onNativeWindowDestroyed");
}

static void on_queue_created(ANativeActivity* a, AInputQueue* queue) {
    struct app* app = of(a);
    app->queue = queue;
    AInputQueue_attachLooper(queue, ALooper_forThread(), 1, on_input, app);
    SAY(app, "onInputQueueCreated");
}

static void on_queue_destroyed(ANativeActivity* a, AInputQueue* queue) {
    struct app* app = of(a);
    SAY(app, "onInputQueueDestroyed %s", yes(queue == app->queue));
    AInputQueue_detachLooper(queue);
    app->queue = NULL;
}

static void on_content_rect(ANativeActivity* a, const ARect* rect) {
    SAY(of(a), "onContentRectChanged %s", yes(rect->right > rect->left && rect->bottom > rect->top));
}

static int ends_with(const char* s, const char* end) {
    size_t n = strlen(s), m = strlen(end);
    return n >= m && strcmp(s + n - m, end) == 0;
}

// what the activity struct holds (native_activity.h), each against a source of its own
static void check_activity(struct app* app) {
    ANativeActivity* a = app->activity;
    JNIEnv* env = a->env;
    JNIEnv* mine = NULL;
    SAY(app, "env %s",
        yes((*a->vm)->GetEnv(a->vm, (void**)&mine, JNI_VERSION_1_6) == JNI_OK && mine == env));
    jclass native_activity = (*env)->FindClass(env, "android/app/NativeActivity");
    SAY(app, "clazz %s", yes((*env)->IsInstanceOf(env, a->clazz, native_activity)));
    jclass version = (*env)->FindClass(env, "android/os/Build$VERSION");
    int sdk = (*env)->GetStaticIntField(env, version, (*env)->GetStaticFieldID(env, version, "SDK_INT", "I"));
    SAY(app, "sdk %s", yes(a->sdkVersion == sdk));
    SAY(app, "internal %s", yes(strstr(a->internalDataPath, PACKAGE) != NULL && ends_with(a->internalDataPath, "/files")));
    SAY(app, "external %s", yes(strstr(a->externalDataPath, PACKAGE) != NULL));
    SAY(app, "obb %s", yes(strstr(a->obbPath, PACKAGE) != NULL));
    static const char want[] = "# SPDX-License-Identifier: AGPL-3.0-or-later\natl-asset\n";
    char text[128] = {0};
    AAsset* asset = AAssetManager_open(a->assetManager, "probe.txt", AASSET_MODE_BUFFER);
    int got = asset == NULL ? -1 : AAsset_read(asset, text, sizeof(text) - 1);
    if (asset != NULL) AAsset_close(asset);
    SAY(app, "asset %s", yes(got == (int)strlen(want) && strcmp(text, want) == 0));
}

EXPORT void atl_activity_create(ANativeActivity* a, void* saved, size_t size) {
    struct app* app = calloc(1, sizeof(*app));
    app->n = ++instances;
    app->activity = a;
    a->instance = app;
    int same = saved != NULL && size == sizeof(STATE) && memcmp(saved, STATE, sizeof(STATE)) == 0;
    SAY(app, "onCreate state %s", saved == NULL && size == 0 ? "none" : same ? "saved" : "BAD");
    ANativeActivityCallbacks* c = a->callbacks;
    c->onStart = on_start;
    c->onResume = on_resume;
    c->onSaveInstanceState = on_save;
    c->onPause = on_pause;
    c->onStop = on_stop;
    c->onDestroy = on_destroy;
    c->onWindowFocusChanged = on_focus;
    c->onNativeWindowCreated = on_window_created;
    c->onNativeWindowResized = on_window_resized;
    c->onNativeWindowRedrawNeeded = on_window_redraw;
    c->onNativeWindowDestroyed = on_window_destroyed;
    c->onInputQueueCreated = on_queue_created;
    c->onInputQueueDestroyed = on_queue_destroyed;
    c->onContentRectChanged = on_content_rect;
    c->onConfigurationChanged = on_config;
    c->onLowMemory = on_low_memory;
    check_activity(app);
}
