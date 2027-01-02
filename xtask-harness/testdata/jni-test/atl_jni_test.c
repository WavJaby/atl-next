// SPDX-License-Identifier: AGPL-3.0-or-later
// bridge-1 fixture, C side. Uses the bionic-only surface on purpose (errno through __errno, bionic pthread/dlopen, __thread) so a glibc host cannot satisfy it.
// Java side: xtask-harness/testdata/app/java/atl/bridge1/testlib/AtlJniTest.java. C++ side: atl_jni_cxx.cpp. Built by xtask-harness/src/jni_fixture.rs.
// bionic declares cpu_set_t / sched_getaffinity under _GNU_SOURCE (sched.h __USE_GNU)
#define _GNU_SOURCE
#include <android/asset_manager.h>
#include <android/asset_manager_jni.h>
#include <android/bitmap.h>
#include <android/choreographer.h>
#include <android/log.h>
#include <android/looper.h>
#include <android/native_window.h>
#include <android/native_window_jni.h>
#include <android/performance_hint.h>
#include <media/NdkMediaFormat.h>
#include <aaudio/AAudio.h>
#include <OMXAL/OpenMAXAL.h>
#include <vulkan/vulkan.h>
#include <EGL/egl.h>
#include <GLES2/gl2.h>
#include <arpa/inet.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <netdb.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <jni.h>
#include <pthread.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/system_properties.h>
#include <sys/wait.h>
#include <sys/syscall.h>
#include <unistd.h>

#define JNI_CLS "atl/bridge1/testlib/AtlJniTest"
#define JNI_FN(ret, name) JNIEXPORT ret JNICALL Java_atl_bridge1_testlib_AtlJniTest_##name

JNI_FN(jstring, performanceHint)(JNIEnv *env, jclass cls, jlong target_nanos)
{
    // Resolve at runtime so the fixture can still build for its pre-ADPF minSdk variants.
    void *lib = dlopen("libandroid.so", RTLD_NOW);
    if (lib == NULL)
        return (*env)->NewStringUTF(env, "dlopen failed");
    APerformanceHintManager *(*get_manager)(void) = dlsym(lib, "APerformanceHint_getManager");
    int64_t (*get_rate)(APerformanceHintManager *) =
        dlsym(lib, "APerformanceHint_getPreferredUpdateRateNanos");
    APerformanceHintSession *(*create_session)(APerformanceHintManager *, const int32_t *, size_t, int64_t) =
        dlsym(lib, "APerformanceHint_createSession");
    void (*close_session)(APerformanceHintSession *) = dlsym(lib, "APerformanceHint_closeSession");
    char result[64];
    if (get_manager == NULL || get_rate == NULL || create_session == NULL || close_session == NULL) {
        snprintf(result, sizeof(result), "symbol missing");
    } else {
        APerformanceHintManager *manager = get_manager();
        if (manager == NULL) {
            snprintf(result, sizeof(result), "absent");
        } else {
            int32_t tid = gettid();
            APerformanceHintSession *session = create_session(manager, &tid, 1, target_nanos);
            snprintf(result, sizeof(result), "rate=%" PRId64 " session=%s",
                     get_rate(manager), session == NULL ? "null" : "created");
            if (session != NULL)
                close_session(session);
        }
    }
    dlclose(lib);
    return (*env)->NewStringUTF(env, result);
}

static __thread int tls_counter;

JNI_FN(jint, errnoRoundTrip)(JNIEnv *env, jclass cls)
{
    errno = 0;
    int fd = open("/atl-bridge1-no-such-path", O_RDONLY);
    if (fd >= 0) {
        close(fd);
        return -1;
    }
    return errno; // ENOENT = 2
}

// Fork gate (atl-native-bridge g2): bionic fork() -> the bridge's __clone_for_fork host side. The values below are this file's own contract, which g2 states again as its expectations.
#define FORK_CHILD_STATUS 42
#define FORK_EXEC_STATUS 7
#define FORK_STR_(x) #x
#define FORK_STR(x) FORK_STR_(x)

// waitpid of `pid`: its exit status; 1000 + signal when it was killed; -1 when waitpid answered another pid
static int fork_reap(pid_t pid)
{
    int status = 0;
    pid_t got;
    do {
        got = waitpid(pid, &status, 0);
    } while (got < 0 && errno == EINTR);
    if (got != pid)
        return -1;
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1000 + WTERMSIG(status);
}

// The child leaves with FORK_CHILD_STATUS; the parent answers what waitpid saw.
JNI_FN(jint, forkExit)(JNIEnv *env, jclass cls)
{
    pid_t pid = fork();
    if (pid < 0)
        return -2;
    if (pid == 0)
        _exit(FORK_CHILD_STATUS);
    return fork_reap(pid);
}

static volatile int atfork_seen; // bit 0 prepare, 1 parent, 2 child: each in the process whose copy of the variable it is
static void atfork_prepare(void) { atfork_seen |= 1; }
static void atfork_parent(void) { atfork_seen |= 2; }
static void atfork_child(void) { atfork_seen |= 4; }

// bionic's fork semantics: the atfork handlers (prepare + parent in the parent, prepare + child in the child), the child's cached pid and thread id are its own (getpid() != the parent's, getpid() == gettid(), pthread_gettid_np(pthread_self()) == gettid()), the parent's pid is the child's. The child leaves with the bits of what failed; the parent answers that, or 200 + its own failed bits.
JNI_FN(jint, forkIds)(JNIEnv *env, jclass cls)
{
    static int registered;
    if (!registered) {
        if (pthread_atfork(atfork_prepare, atfork_parent, atfork_child) != 0)
            return -3;
        registered = 1;
    }
    pid_t parent = getpid();
    atfork_seen = 0;
    pid_t pid = fork();
    if (pid < 0)
        return -2;
    if (pid == 0) {
        int bad = 0;
        if (getpid() == parent)
            bad |= 1;
        if (getpid() != gettid())
            bad |= 2;
        if (pthread_gettid_np(pthread_self()) != gettid())
            bad |= 4;
        if (atfork_seen != (1 | 4))
            bad |= 8;
        _exit(bad);
    }
    int child = fork_reap(pid);
    int bad = 0;
    if (getpid() != parent)
        bad |= 1;
    if (atfork_seen != (1 | 2))
        bad |= 2;
    return bad ? 200 + bad : child;
}

// The child execs a shell that exits FORK_EXEC_STATUS; 127 from the child means the exec failed.
JNI_FN(jint, forkExec)(JNIEnv *env, jclass cls)
{
    pid_t pid = fork();
    if (pid < 0)
        return -2;
    if (pid == 0) {
        execl("/bin/sh", "sh", "-c", "exit " FORK_STR(FORK_EXEC_STATUS), (char *)NULL);
        _exit(127);
    }
    return fork_reap(pid);
}

// Guest liblog (AOSP's, built for the guest) -> /dev/socket/logdw; returns __android_log_print's 1, which it returns whether or not the line reached anyone, so the gate reads the line from the app log
JNI_FN(jint, guestLog)(JNIEnv *env, jclass cls)
{
    return __android_log_print(ANDROID_LOG_WARN, "AtlJniGuest", "guest liblog %d", 42);
}

// Property callbacks the host provider calls back into guest code: each must run on the caller's guest thread pointer, seen as the same errno address (bionic's errno lives in the thread's bionic TLS)
struct prop_check {
    int *errno_at;
    int calls;
    int wrong;
};

static void read_cb(void *cookie, const char *name, const char *value, uint32_t serial)
{
    struct prop_check *c = cookie;
    c->calls++;
    if (&errno != c->errno_at || strcmp(name, "ro.dalvik.vm.native.bridge") != 0)
        c->wrong++;
}

static void each_cb(const prop_info *pi, void *cookie)
{
    struct prop_check *c = cookie;
    c->calls++;
    if (&errno != c->errno_at)
        c->wrong++;
}

// 10 * (read_callback called once, on this thread) + (foreach called at least once, every call on this thread): 11 = both
JNI_FN(jint, propCallbacks)(JNIEnv *env, jclass cls)
{
    const prop_info *pi = __system_property_find("ro.dalvik.vm.native.bridge");
    if (pi == NULL)
        return -1;
    // API 26 (availability guard): a minSdk-21 build looks it up, as such an app does
    void (*read_callback)(const prop_info *, void (*)(void *, const char *, const char *, uint32_t), void *) =
        dlsym(RTLD_DEFAULT, "__system_property_read_callback");
    if (read_callback == NULL)
        return -2;
    struct prop_check r = {&errno, 0, 0};
    read_callback(pi, read_cb, &r);
    struct prop_check e = {&errno, 0, 0};
    __system_property_foreach(each_cb, &e);
    return 10 * (r.calls == 1 && r.wrong == 0) + (e.calls > 0 && e.wrong == 0);
}

JNI_FN(jint, tlsCounter)(JNIEnv *env, jclass cls)
{
    return ++tls_counter;
}

static void *sum_worker(void *arg)
{
    int n = *(int *)arg;
    intptr_t total = 0;
    for (int i = 1; i <= n; i++)
        total += i;
    tls_counter = (int)total; // per-thread copy: the caller's counter is untouched
    return (void *)total;
}

JNI_FN(jint, threadSum)(JNIEnv *env, jclass cls, jint n)
{
    pthread_t t;
    void *ret = NULL;
    int arg = n;
    if (pthread_create(&t, NULL, sum_worker, &arg) != 0)
        return -1;
    if (pthread_join(t, &ret) != 0)
        return -1;
    return (jint)(intptr_t)ret;
}

JNI_FN(jstring, greet)(JNIEnv *env, jclass cls, jstring name)
{
    const char *in = (*env)->GetStringUTFChars(env, name, NULL);
    if (in == NULL)
        return NULL;
    char buf[256];
    snprintf(buf, sizeof buf, "hello, %s", in);
    (*env)->ReleaseStringUTFChars(env, name, in);
    return (*env)->NewStringUTF(env, buf);
}

// JNI objects rows (P5; expected values in app.rs BRIDGE1_CALLS, derived from the JNI specification and ART's jni_internal.cc). Each answers one line of values.

// Strings: `ascii` is compressed (ART kUseStringCompression), so GetStringChars / GetStringCritical copy it; `wide` ("é中", built at run time: movable) is copied by GetStringChars and handed out directly by GetStringCritical (isCopy 0).
JNI_FN(jstring, stringCharsNative)(JNIEnv *env, jclass cls, jstring ascii, jstring wide)
{
    char out[256], region[8] = {0};
    unsigned char utf_region[8] = {0};
    jboolean c1 = 9, c2 = 9, c3 = 9, c4 = 9;
    const char *utf = (*env)->GetStringUTFChars(env, ascii, &c1);
    if (utf == NULL)
        return NULL;
    size_t utf_len = strlen(utf);
    char utf_copy[64];
    snprintf(utf_copy, sizeof utf_copy, "%s", utf);
    (*env)->ReleaseStringUTFChars(env, ascii, utf);
    jsize wide_utf = (*env)->GetStringUTFLength(env, wide);
    const jchar *chars = (*env)->GetStringChars(env, wide, &c2);
    if (chars == NULL)
        return NULL;
    unsigned w0 = chars[0], w1 = chars[1];
    (*env)->ReleaseStringChars(env, wide, chars);
    (*env)->GetStringRegion(env, ascii, 1, 3, (jchar *)out);
    for (int i = 0; i < 3; i++)
        region[i] = (char)((jchar *)out)[i];
    (*env)->GetStringUTFRegion(env, wide, 0, 2, (char *)utf_region);
    const jchar *crit = (*env)->GetStringCritical(env, ascii, &c3);
    if (crit == NULL)
        return NULL;
    char crit0 = (char)crit[0];
    (*env)->ReleaseStringCritical(env, ascii, crit);
    const jchar *wcrit = (*env)->GetStringCritical(env, wide, &c4);
    if (wcrit == NULL)
        return NULL;
    unsigned wc0 = wcrit[0];
    (*env)->ReleaseStringCritical(env, wide, wcrit);
    static const jchar hi[] = {'H', 'i'};
    jstring made = (*env)->NewString(env, hi, 2);
    const char *made_utf = (*env)->GetStringUTFChars(env, made, NULL);
    if (made_utf == NULL)
        return NULL;
    snprintf(out, sizeof out, "utf %s %zu copy %d wide %d chars %x %x copy %d region %s %02x%02x%02x%02x%02x critical %c %d wide %x %d new %s",
             utf_copy, utf_len, c1, (int)wide_utf, w0, w1, c2, region, utf_region[0], utf_region[1], utf_region[2],
             utf_region[3], utf_region[4], crit0, c3, wc0, c4, made_utf);
    (*env)->ReleaseStringUTFChars(env, made, made_utf);
    return (*env)->NewStringUTF(env, out);
}

// Arrays: int elements committed then aborted (JNI spec release modes), double elements released with mode 0, a byte region set, then the byte array through GetPrimitiveArrayCritical (ART: the array's own data, isCopy 0).
JNI_FN(jstring, arrayElementsNative)(JNIEnv *env, jclass cls, jintArray ints, jdoubleArray doubles, jbyteArray bytes)
{
    char out[160];
    jboolean ci = 9, cd = 9, cc = 9;
    jint *e = (*env)->GetIntArrayElements(env, ints, &ci);
    if (e == NULL)
        return NULL;
    e[0] = 11;
    (*env)->ReleaseIntArrayElements(env, ints, e, JNI_COMMIT);
    e[1] = 22;
    (*env)->ReleaseIntArrayElements(env, ints, e, JNI_ABORT);
    jint back[3];
    (*env)->GetIntArrayRegion(env, ints, 0, 3, back);
    jdouble *d = (*env)->GetDoubleArrayElements(env, doubles, &cd);
    if (d == NULL)
        return NULL;
    d[0] *= 4;
    (*env)->ReleaseDoubleArrayElements(env, doubles, d, 0);
    static const jbyte set[] = {7, 9};
    (*env)->SetByteArrayRegion(env, bytes, 0, 2, set);
    jsize n = (*env)->GetArrayLength(env, bytes);
    jbyte *crit = (*env)->GetPrimitiveArrayCritical(env, bytes, &cc);
    if (crit == NULL)
        return NULL;
    int sum = 0;
    for (jsize i = 0; i < n; i++)
        sum += crit[i];
    crit[3] = 5;
    (*env)->ReleasePrimitiveArrayCritical(env, bytes, crit, 0);
    snprintf(out, sizeof out, "int copy %d region %d %d %d double copy %d critical copy %d sum %d len %d", ci, back[0], back[1], back[2],
             cd, cc, sum, (int)n);
    return (*env)->NewStringUTF(env, out);
}

static jbyte g_direct[8] = {1, 2, 3, 4, 5, 6, 7, 8};

// A direct buffer over guest memory, handed to Java.
JNI_FN(jobject, newDirectNative)(JNIEnv *env, jclass cls)
{
    return (*env)->NewDirectByteBuffer(env, g_direct, sizeof g_direct);
}

// `mine` is newDirectNative's buffer, `java` a ByteBuffer.allocateDirect(16) (its memory is an ART non-movable array: below 4 GiB); writes 42 into java[0].
JNI_FN(jstring, directInfoNative)(JNIEnv *env, jclass cls, jobject mine, jobject java)
{
    char out[96];
    jbyte *p = (*env)->GetDirectBufferAddress(env, java);
    if (p != NULL)
        p[0] = 42;
    snprintf(out, sizeof out, "same %d cap %lld %lld java %d", (*env)->GetDirectBufferAddress(env, mine) == g_direct,
             (long long)(*env)->GetDirectBufferCapacity(env, mine), (long long)(*env)->GetDirectBufferCapacity(env, java), p != NULL);
    return (*env)->NewStringUTF(env, out);
}

// jlong / jdouble / jfloat parameters around int ones: AAPCS32 puts b in an even register pair or 8-aligned stack words, leaving gaps (C.3, C.7); the caller passes (1, 0x100000002, 3, 2.5, -5, 1.25f).
JNI_FN(jstring, wideArgsNative)(JNIEnv *env, jclass cls, jint a, jlong b, jint c, jdouble d, jlong e, jfloat f)
{
    char out[128];
    snprintf(out, sizeof out, "%d %lld %d %.3f %lld %.2f", a, (long long)b, c, d, (long long)e, (double)f);
    return (*env)->NewStringUTF(env, out);
}

// jlong result in r0:r1 (AAPCS32 Result Return): x * 3 + 1.
JNI_FN(jlong, wideLongNative)(JNIEnv *env, jclass cls, jlong x)
{
    return x * 3 + 1;
}

// jdouble result (softfp: r0:r1): x * 2 + y.
JNI_FN(jdouble, wideDoubleNative)(JNIEnv *env, jclass cls, jdouble x, jfloat y)
{
    return x * 2 + y;
}

static jlong call_long_v(JNIEnv *env, jclass cls, jmethodID mid, ...)
{
    va_list ap;
    va_start(ap, mid);
    jlong r = (*env)->CallStaticLongMethodV(env, cls, mid, ap);
    va_end(ap);
    return r;
}

// AtlJniTest.mixLong(long, double, int) through `...`, `V` and `A`: 0x100000000 + 25 + 7 each time.
JNI_FN(jstring, wideCallsNative)(JNIEnv *env, jclass cls)
{
    char out[128];
    jmethodID mid = (*env)->GetStaticMethodID(env, cls, "mixLong", "(JDI)J");
    if (mid == NULL)
        return NULL;
    jlong var = (*env)->CallStaticLongMethod(env, cls, mid, (jlong)0x100000000LL, 2.5, 7);
    jlong v = call_long_v(env, cls, mid, (jlong)0x100000000LL, 2.5, 7);
    jvalue args[3];
    memset(args, 0xA5, sizeof args);
    args[0].j = 0x100000000LL;
    args[1].d = 2.5;
    args[2].i = 7;
    jlong a = (*env)->CallStaticLongMethodA(env, cls, mid, args);
    snprintf(out, sizeof out, "var %lld V %lld A %lld", (long long)var, (long long)v, (long long)a);
    return (*env)->NewStringUTF(env, out);
}

// Exceptions: ThrowNew, ExceptionCheck, ExceptionOccurred, ExceptionClear, then a new IllegalStateException made by NewObject is Thrown and left pending across the return; Java catches it.
JNI_FN(void, exceptionsNative)(JNIEnv *env, jclass cls)
{
    jclass ise = (*env)->FindClass(env, "java/lang/IllegalStateException");
    if (ise == NULL)
        return;
    (*env)->ThrowNew(env, ise, "first");
    int c1 = (*env)->ExceptionCheck(env);
    jthrowable t = (*env)->ExceptionOccurred(env);
    (*env)->ExceptionClear(env);
    int c2 = (*env)->ExceptionCheck(env);
    jthrowable none = (*env)->ExceptionOccurred(env);
    int inst = t != NULL && (*env)->IsInstanceOf(env, t, ise);
    char msg[96];
    snprintf(msg, sizeof msg, "check %d %d occurred %d null %d", c1, c2, inst, none == NULL);
    jmethodID ctor = (*env)->GetMethodID(env, ise, "<init>", "(Ljava/lang/String;)V");
    if (ctor == NULL)
        return;
    jobject e = (*env)->NewObject(env, ise, ctor, (*env)->NewStringUTF(env, msg));
    if (e != NULL)
        (*env)->Throw(env, e);
}

// Monitors: entered twice (reentrant), Thread.holdsLock seen from Java, exited twice.
JNI_FN(jstring, monitorsNative)(JNIEnv *env, jclass cls, jobject o)
{
    char out[96];
    jmethodID holds = (*env)->GetStaticMethodID(env, cls, "holds", "(Ljava/lang/Object;)Z");
    if (holds == NULL)
        return NULL;
    int e1 = (*env)->MonitorEnter(env, o), e2 = (*env)->MonitorEnter(env, o);
    int h1 = (*env)->CallStaticBooleanMethod(env, cls, holds, o);
    int x1 = (*env)->MonitorExit(env, o), x2 = (*env)->MonitorExit(env, o);
    int h2 = (*env)->CallStaticBooleanMethod(env, cls, holds, o);
    snprintf(out, sizeof out, "enter %d %d held %d exit %d %d held %d", e1, e2, h1, x1, x2, h2);
    return (*env)->NewStringUTF(env, out);
}

static jobject new_object_v(JNIEnv *env, jclass c, jmethodID ctor, ...)
{
    va_list ap;
    va_start(ap, ctor);
    jobject r = (*env)->NewObjectV(env, c, ctor, ap);
    va_end(ap);
    return r;
}

// The StringBuilder made by NewObject* from `s`, as text.
static void sb_text(JNIEnv *env, jobject sb, jmethodID to_string, char *out, size_t n)
{
    jstring s = sb != NULL ? (*env)->CallObjectMethod(env, sb, to_string) : NULL;
    const char *u = s != NULL ? (*env)->GetStringUTFChars(env, s, NULL) : NULL;
    snprintf(out, n, "%s", u != NULL ? u : "null");
    if (u != NULL)
        (*env)->ReleaseStringUTFChars(env, s, u);
}

// References: GetObjectRefType of a local (the argument), global and weak global ref (jni.h 1, 2, 3); IsSameObject; a local frame popped with a result; an `...A` call whose jvalue array carries references in entries filled after a 0xA5 memset (ILP32: `.l` sets 4 of the 8 bytes); NewObject, NewObjectV, NewObjectA.
JNI_FN(jstring, jniRefsNative)(JNIEnv *env, jclass cls, jobject o)
{
    char out[256];
    jobject g = (*env)->NewGlobalRef(env, o);
    jweak w = (*env)->NewWeakGlobalRef(env, o);
    int tl = (*env)->GetObjectRefType(env, o), tg = (*env)->GetObjectRefType(env, g), tw = (*env)->GetObjectRefType(env, w);
    int sg = (*env)->IsSameObject(env, g, o), sw = (*env)->IsSameObject(env, w, o);
    int push = (*env)->PushLocalFrame(env, 8);
    jobject kept = (*env)->PopLocalFrame(env, (*env)->NewLocalRef(env, g));
    int sk = (*env)->IsSameObject(env, kept, o);
    (*env)->DeleteGlobalRef(env, g);
    (*env)->DeleteWeakGlobalRef(env, w);
    jmethodID join = (*env)->GetStaticMethodID(env, cls, "join", "(Ljava/lang/String;JLjava/lang/Object;)Ljava/lang/String;");
    if (join == NULL)
        return NULL;
    jvalue args[3];
    memset(args, 0xA5, sizeof args);
    args[0].l = (*env)->NewStringUTF(env, "ab");
    args[1].j = 0x100000003LL;
    args[2].l = o;
    jstring joined = (*env)->CallStaticObjectMethodA(env, cls, join, args);
    char joined_text[64];
    const char *ju = joined != NULL ? (*env)->GetStringUTFChars(env, joined, NULL) : NULL;
    snprintf(joined_text, sizeof joined_text, "%s", ju != NULL ? ju : "null");
    if (ju != NULL)
        (*env)->ReleaseStringUTFChars(env, joined, ju);
    jclass sbc = (*env)->FindClass(env, "java/lang/StringBuilder");
    if (sbc == NULL)
        return NULL;
    jmethodID ctor = (*env)->GetMethodID(env, sbc, "<init>", "(Ljava/lang/String;)V");
    jmethodID to_string = (*env)->GetMethodID(env, sbc, "toString", "()Ljava/lang/String;");
    if (ctor == NULL || to_string == NULL)
        return NULL;
    char n1[16], n2[16], n3[16];
    sb_text(env, (*env)->NewObject(env, sbc, ctor, (*env)->NewStringUTF(env, "x")), to_string, n1, sizeof n1);
    sb_text(env, new_object_v(env, sbc, ctor, (*env)->NewStringUTF(env, "y")), to_string, n2, sizeof n2);
    jvalue one[1];
    memset(one, 0xA5, sizeof one);
    one[0].l = (*env)->NewStringUTF(env, "z");
    sb_text(env, (*env)->NewObjectA(env, sbc, ctor, one), to_string, n3, sizeof n3);
    snprintf(out, sizeof out, "types %d %d %d same %d %d frame %d %d join %s new %s %s %s", tl, tg, tw, sg, sw, push, sk, joined_text, n1, n2,
             n3);
    return (*env)->NewStringUTF(env, out);
}

static JavaVM *ga_vm;
static jclass ga_cls;
static volatile int ga_attach = -100, ga_add = -100, ga_detach = -100;

static void *ga_thread(void *arg)
{
    JNIEnv *env = NULL;
    ga_attach = (*ga_vm)->AttachCurrentThread(ga_vm, &env, NULL);
    if (ga_attach != JNI_OK)
        return NULL;
    jmethodID add = (*env)->GetStaticMethodID(env, ga_cls, "javaAdd", "(II)I");
    ga_add = add != NULL ? (*env)->CallStaticIntMethod(env, ga_cls, add, 20, 22) : -1;
    ga_detach = (*ga_vm)->DetachCurrentThread(ga_vm);
    return NULL;
}

// A guest pthread attaches (no JavaVMAttachArgs), up-calls javaAdd(20, 22) through a global class ref, detaches.
JNI_FN(jstring, guestThreadAttach)(JNIEnv *env, jclass cls)
{
    char out[64];
    if ((*env)->GetJavaVM(env, &ga_vm) != JNI_OK)
        return NULL;
    ga_cls = (*env)->NewGlobalRef(env, cls);
    pthread_t t;
    if (pthread_create(&t, NULL, ga_thread, NULL) != 0 || pthread_join(t, NULL) != 0)
        return NULL;
    (*env)->DeleteGlobalRef(env, ga_cls);
    snprintf(out, sizeof out, "attach %d add %d detach %d", ga_attach, ga_add, ga_detach);
    return (*env)->NewStringUTF(env, out);
}

// A guest pthread of its own name takes a null String from a method and from a field into GetStringUTFChars: NULL, and ART names
// which answer it was (patches/aosp/art). Global class ref and results as guestThreadAttach.
static volatile int ns_method = -1, ns_field = -1;

static void *ns_thread(void *arg)
{
    JNIEnv *env = NULL;
    JavaVMAttachArgs args = {JNI_VERSION_1_6, "atl-null-string", NULL};
    if ((*ga_vm)->AttachCurrentThread(ga_vm, &env, &args) != JNI_OK)
        return NULL;
    jmethodID name = (*env)->GetStaticMethodID(env, ga_cls, "nullName", "()Ljava/lang/String;");
    jfieldID field = (*env)->GetStaticFieldID(env, ga_cls, "nullField", "Ljava/lang/String;");
    if (name != NULL && field != NULL) {
        jstring s = (*env)->CallStaticObjectMethod(env, ga_cls, name);
        ns_method = (*env)->GetStringUTFChars(env, s, NULL) == NULL;
        s = (*env)->GetStaticObjectField(env, ga_cls, field);
        ns_field = (*env)->GetStringUTFChars(env, s, NULL) == NULL;
    }
    (*ga_vm)->DetachCurrentThread(ga_vm);
    return NULL;
}

JNI_FN(jstring, nullString)(JNIEnv *env, jclass cls)
{
    char out[64];
    if ((*env)->GetJavaVM(env, &ga_vm) != JNI_OK)
        return NULL;
    ga_cls = (*env)->NewGlobalRef(env, cls);
    pthread_t t;
    if (pthread_create(&t, NULL, ns_thread, NULL) != 0 || pthread_join(t, NULL) != 0)
        return NULL;
    (*env)->DeleteGlobalRef(env, ga_cls);
    snprintf(out, sizeof out, "method %d field %d", ns_method, ns_field);
    return (*env)->NewStringUTF(env, out);
}

JNI_FN(jint, callJavaAdd)(JNIEnv *env, jclass cls, jint a, jint b)
{
    jmethodID mid = (*env)->GetStaticMethodID(env, cls, "javaAdd", "(II)I");
    if (mid == NULL)
        return -1;
    return (*env)->CallStaticIntMethod(env, cls, mid, a, b);
}

// Up-calls whose host target is JIT-compiled Java (AtlJniTest.jitUpCall warms it first): compiled code reads ART's Thread* through %gs.
JNI_FN(jlong, jitUpCallNative)(JNIEnv *env, jclass cls, jint calls)
{
    jmethodID mid = (*env)->GetStaticMethodID(env, cls, "jitWork", "(I)I");
    if (mid == NULL)
        return -1;
    jlong s = 0;
    for (jint i = 0; i < calls; i++)
        s += (*env)->CallStaticIntMethod(env, cls, mid, i & 7);
    return s;
}

JNI_FN(jint, dlopenSibling)(JNIEnv *env, jclass cls)
{
    void *h = dlopen("libatl-jni-sibling.so", RTLD_NOW | RTLD_LOCAL);
    if (h == NULL)
        return -1;
    int (*answer)(void) = (int (*)(void))dlsym(h, "atl_sibling_answer");
    int v = answer != NULL ? answer() : -2;
    dlclose(h);
    return v;
}

// LN3 rows 1-2 (linker namespaces): dlopen of `name` from this library's namespace. "ok" (then closed), else "null errno <errno before dlerror> <dlerror>".
JNI_FN(jstring, nsDlopen)(JNIEnv *env, jclass cls, jstring name)
{
    const char *n = (*env)->GetStringUTFChars(env, name, NULL);
    errno = 0;
    void *h = dlopen(n, RTLD_NOW | RTLD_LOCAL);
    int e = errno;
    (*env)->ReleaseStringUTFChars(env, name, n);
    char buf[512];
    if (h != NULL) {
        dlclose(h);
        snprintf(buf, sizeof buf, "ok");
    } else {
        const char *err = dlerror();
        snprintf(buf, sizeof buf, "null errno %d %s", e, err != NULL ? err : "(no dlerror)");
    }
    return (*env)->NewStringUTF(env, buf);
}

static sigjmp_buf segv_env;
static volatile sig_atomic_t segv_armed;

// Only the fault sigsegvRecover raises may reach it: anything else means the host's claim on SIGSEGV (ART's implicit null checks) was lost to this handler.
static void segv_handler(int sig, siginfo_t *info, void *uc)
{
    if (!segv_armed)
        abort();
    segv_armed = 0;
    siglongjmp(segv_env, 1);
}

// 1 = a guest SIGSEGV handler ran and siglongjmp'd back. The handler stays installed, so the Java null check after this runs with a guest handler claimed.
JNI_FN(jint, sigsegvRecover)(JNIEnv *env, jclass cls)
{
    struct sigaction sa = { 0 };
    sa.sa_sigaction = segv_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSEGV, &sa, NULL) != 0)
        return -1;
    // a NULL from a path call, for the fatal-signal report of the fault below (app.rs NULL_RETURN_LINES)
    if (fopen("/atl-null-probe-fopen", "r") != NULL || opendir("/atl-null-probe-opendir") != NULL || realpath("/atl-null-probe-realpath", NULL) != NULL)
        return -3;
    // twice through one store: the bridge reports a guest pc in full once (app.rs sigsegv_report_failure)
    for (volatile int round = 0; round < 2; round++) {
        if (sigsetjmp(segv_env, 1) == 0) {
            segv_armed = 1;
            *(volatile int *)(uintptr_t)16 = 1;
            return -2;
        }
    }
    return 1;
}

static pthread_key_t registered_key;

// Bound by RegisterNatives, so no exported Java_ symbol for this one.
// Crosses up: entered without ART's trampoline it runs on the host thread pointer, where a same-ISA guest's pure `return` still works and only a crossing finds no record.
static jint registeredAnswer(JNIEnv *env, jclass cls)
{
    return pthread_getspecific(registered_key) == NULL ? 7 : -1;
}

static const JNINativeMethod k_methods[] = {
    { "registeredAnswer", "()I", (void *)registeredAnswer },
};

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM *vm, void *reserved)
{
    JNIEnv *env;
    if ((*vm)->GetEnv(vm, (void **)&env, JNI_VERSION_1_6) != JNI_OK)
        return JNI_ERR;
    jclass cls = (*env)->FindClass(env, JNI_CLS);
    if (cls == NULL)
        return JNI_ERR;
    if (pthread_key_create(&registered_key, NULL) != 0)
        return JNI_ERR;
    if ((*env)->RegisterNatives(env, cls, k_methods, 1) != JNI_OK)
        return JNI_ERR;
    return JNI_VERSION_1_6;
}

// GLES2 through the GL proxies (libEGL and libGLESv2 are DT_NEEDED: the guest stubs bind to the host fronts). A 64x64 pbuffer: blue clear, red clear inside [8,56)^2 under a scissor, one green quad over [16,48)^2 (edges on pixel boundaries, so no partial pixels), read back.
// Returns the pixels that equal the scene's expectation (4096 = all), -1 on an EGL or GL error. The expectation is the geometry, not the driver's output.
#define GLES_W 64
#define GLES_H 64
static const char *gles_vs = "attribute vec2 pos;\nvoid main() { gl_Position = vec4(pos, 0.0, 1.0); }\n";
static const char *gles_fs = "precision mediump float;\nvoid main() { gl_FragColor = vec4(0.0, 1.0, 0.0, 1.0); }\n";

static GLuint gles_shader(GLenum type, const char *src)
{
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    return ok ? s : 0;
}

// GLSurfaceView's ComponentSizeChooser: the first listed config with RGBA exactly 8 each. EGL's *_SIZE attributes are
// minimums, so the list leads with 16-bit configs, which read back zeros on the test host.
static EGLConfig exact_8888_config(EGLDisplay dpy, const EGLint *attr)
{
    EGLConfig all[64];
    EGLint n = 0;
    if (!eglChooseConfig(dpy, attr, all, 64, &n))
        return NULL;
    if (n > 64)
        n = 64;
    for (EGLint i = 0; i < n; i++) {
        EGLint r = 0, g = 0, b = 0, a = 0;
        eglGetConfigAttrib(dpy, all[i], EGL_RED_SIZE, &r);
        eglGetConfigAttrib(dpy, all[i], EGL_GREEN_SIZE, &g);
        eglGetConfigAttrib(dpy, all[i], EGL_BLUE_SIZE, &b);
        eglGetConfigAttrib(dpy, all[i], EGL_ALPHA_SIZE, &a);
        if (r == 8 && g == 8 && b == 8 && a == 8)
            return all[i];
    }
    return NULL;
}

// The first config eglChooseConfig lists for RGB 8 minimum on pbuffer surfaces: its sizes and EGL_NATIVE_VISUAL_ID (the HAL format the driver maps it to), `r=.. g=.. b=.. a=.. visual=..`.
// app.rs judges the visual against PixelFormat.aidl's list; the line carries the sizes for the record. The window default (no EGL_SURFACE_TYPE) leaves out the pbuffer-only 16-bit configs, so it cannot show them first.
JNI_FN(jstring, firstConfig)(JNIEnv *env, jclass cls)
{
    EGLDisplay dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, NULL, NULL))
        return (*env)->NewStringUTF(env, "no display");
    const EGLint attr[] = { EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_NONE };
    EGLConfig first = NULL;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, attr, &first, 1, &n) || n == 0)
        return (*env)->NewStringUTF(env, "no config");
    EGLint r = 0, g = 0, b = 0, a = 0, visual = 0;
    eglGetConfigAttrib(dpy, first, EGL_RED_SIZE, &r);
    eglGetConfigAttrib(dpy, first, EGL_GREEN_SIZE, &g);
    eglGetConfigAttrib(dpy, first, EGL_BLUE_SIZE, &b);
    eglGetConfigAttrib(dpy, first, EGL_ALPHA_SIZE, &a);
    eglGetConfigAttrib(dpy, first, EGL_NATIVE_VISUAL_ID, &visual);
    char out[96];
    snprintf(out, sizeof out, "r=%d g=%d b=%d a=%d visual=%d", r, g, b, a, visual);
    return (*env)->NewStringUTF(env, out);
}

JNI_FN(jint, glesPbuffer)(JNIEnv *env, jclass cls)
{
    EGLDisplay dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, NULL, NULL))
        return -1;
    const EGLint cfg_attr[] = { EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                                EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE };
    EGLConfig cfg = exact_8888_config(dpy, cfg_attr);
    if (cfg == NULL)
        return -1;
    const EGLint pb_attr[] = { EGL_WIDTH, GLES_W, EGL_HEIGHT, GLES_H, EGL_NONE };
    EGLSurface surf = eglCreatePbufferSurface(dpy, cfg, pb_attr);
    const EGLint ctx_attr[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attr);
    if (surf == EGL_NO_SURFACE || ctx == EGL_NO_CONTEXT || !eglMakeCurrent(dpy, surf, surf, ctx))
        return -1;

    glViewport(0, 0, GLES_W, GLES_H);
    glClearColor(0.0f, 0.0f, 1.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glEnable(GL_SCISSOR_TEST);
    glScissor(8, 8, 48, 48);
    glClearColor(1.0f, 0.0f, 0.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);

    static const GLfloat quad[] = { -0.5f, -0.5f, 0.5f, -0.5f, -0.5f, 0.5f, 0.5f, -0.5f, 0.5f, 0.5f, -0.5f, 0.5f };
    GLuint vs = gles_shader(GL_VERTEX_SHADER, gles_vs);
    GLuint fs = gles_shader(GL_FRAGMENT_SHADER, gles_fs);
    GLuint prog = glCreateProgram();
    glAttachShader(prog, vs);
    glAttachShader(prog, fs);
    glBindAttribLocation(prog, 0, "pos");
    glLinkProgram(prog);
    glUseProgram(prog);
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, quad);
    glEnableVertexAttribArray(0);
    glDrawArrays(GL_TRIANGLES, 0, 6);

    static unsigned char px[GLES_W * GLES_H * 4];
    glReadPixels(0, 0, GLES_W, GLES_H, GL_RGBA, GL_UNSIGNED_BYTE, px);
    if (glGetError() != GL_NO_ERROR)
        return -1;
    jint matches = 0;
    for (int y = 0; y < GLES_H; y++) {
        for (int x = 0; x < GLES_W; x++) {
            unsigned char want[4] = { 0, 0, 255, 255 };
            if (x >= 8 && x < 56 && y >= 8 && y < 56) {
                want[0] = 255;
                want[2] = 0;
            }
            if (x >= 16 && x < 48 && y >= 16 && y < 48) {
                want[0] = 0;
                want[1] = 255;
            }
            if (memcmp(&px[(y * GLES_W + x) * 4], want, 4) == 0)
                matches++;
        }
    }
    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroyContext(dpy, ctx);
    eglDestroySurface(dpy, surf);
    eglTerminate(dpy);
    return matches;
}

// After glesPbuffer: 1 when the process maps libEGL_atl.so (a /proc/self/maps line naming it), 0 when not, -1 when maps cannot be read: the guest's GL reached the driver, not a stand-in.
JNI_FN(jint, driverMapped)(JNIEnv *env, jclass cls)
{
    FILE *f = fopen("/proc/self/maps", "re");
    if (f == NULL)
        return -1;
    char line[4096];
    jint found = 0;
    while (!found && fgets(line, sizeof(line), f) != NULL)
        found = strstr(line, "libEGL_atl.so") != NULL;
    fclose(f);
    return found;
}

/* C3: libandroid's asset API and libjnigraphics' AndroidBitmap, through the guest. app.rs writes the assets (stored.bin, stored by `aapt2 -0 bin`; deflated.txt) and checks the SHA-256 values it computes over the same bytes. */
#define ASSET_STORED "stored.bin"
#define ASSET_DEFLATED "deflated.txt"
#define ASSET_SEEK 1000
#ifdef ATL_JNI_SEEK_BREAK
/* deliberate break (xtask `ATL_JNI_BREAK=seek`): one byte off, so the tail's hash and remaining length go red */
#define ASSET_SEEK_TO (ASSET_SEEK + 1)
#else
#define ASSET_SEEK_TO ASSET_SEEK
#endif

typedef struct {
    uint32_t h[8];
    uint64_t bits;
    unsigned char block[64];
    size_t fill;
} sha256_ctx;

static const uint32_t sha256_k[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
};

static uint32_t sha256_rotr(uint32_t x, unsigned n)
{
    return (x >> n) | (x << (32 - n));
}

static void sha256_init(sha256_ctx *c)
{
    static const uint32_t h0[8] = {
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    };
    memcpy(c->h, h0, sizeof c->h);
    c->bits = 0;
    c->fill = 0;
}

static void sha256_block(sha256_ctx *c, const unsigned char *p)
{
    uint32_t w[64];
    for (int i = 0; i < 16; i++)
        w[i] = ((uint32_t)p[4 * i] << 24) | ((uint32_t)p[4 * i + 1] << 16) | ((uint32_t)p[4 * i + 2] << 8) | p[4 * i + 3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = sha256_rotr(w[i - 15], 7) ^ sha256_rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = sha256_rotr(w[i - 2], 17) ^ sha256_rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = c->h[0], b = c->h[1], cc = c->h[2], d = c->h[3];
    uint32_t e = c->h[4], f = c->h[5], g = c->h[6], hh = c->h[7];
    for (int i = 0; i < 64; i++) {
        uint32_t s1 = sha256_rotr(e, 6) ^ sha256_rotr(e, 11) ^ sha256_rotr(e, 25);
        uint32_t ch = (e & f) ^ (~e & g);
        uint32_t t1 = hh + s1 + ch + sha256_k[i] + w[i];
        uint32_t s0 = sha256_rotr(a, 2) ^ sha256_rotr(a, 13) ^ sha256_rotr(a, 22);
        uint32_t maj = (a & b) ^ (a & cc) ^ (b & cc);
        uint32_t t2 = s0 + maj;
        hh = g;
        g = f;
        f = e;
        e = d + t1;
        d = cc;
        cc = b;
        b = a;
        a = t1 + t2;
    }
    c->h[0] += a;
    c->h[1] += b;
    c->h[2] += cc;
    c->h[3] += d;
    c->h[4] += e;
    c->h[5] += f;
    c->h[6] += g;
    c->h[7] += hh;
}

static void sha256_update(sha256_ctx *c, const unsigned char *p, size_t n)
{
    c->bits += (uint64_t)n * 8;
    while (n > 0) {
        size_t take = 64 - c->fill;
        if (take > n)
            take = n;
        memcpy(c->block + c->fill, p, take);
        c->fill += take;
        p += take;
        n -= take;
        if (c->fill == 64) {
            sha256_block(c, c->block);
            c->fill = 0;
        }
    }
}

/* out: 64 hex digits and NUL */
static void sha256_final_hex(sha256_ctx *c, char out[65])
{
    static const unsigned char pad[64] = { 0x80 };
    uint64_t bits = c->bits;
    unsigned char len[8];
    for (int i = 0; i < 8; i++)
        len[i] = (unsigned char)(bits >> (56 - 8 * i));
    sha256_update(c, pad, c->fill < 56 ? 56 - c->fill : 120 - c->fill);
    sha256_update(c, len, 8);
    for (int i = 0; i < 8; i++)
        snprintf(out + 8 * i, 9, "%08x", c->h[i]);
}

static void sha256_hex_of(const unsigned char *p, size_t n, char out[65])
{
    sha256_ctx c;
    sha256_init(&c);
    sha256_update(&c, p, n);
    sha256_final_hex(&c, out);
}

/* Streams an asset to its end in 4096-byte AAsset_read calls: its SHA-256 into out, the bytes read (-1 on a read error). */
static long long asset_hash(AAsset *a, char out[65])
{
    sha256_ctx c;
    unsigned char buf[4096];
    long long total = 0;
    sha256_init(&c);
    for (;;) {
        int n = AAsset_read(a, buf, sizeof buf);
        if (n < 0)
            return -1;
        if (n == 0)
            break;
        sha256_update(&c, buf, (size_t)n);
        total += n;
    }
    sha256_final_hex(&c, out);
    return total;
}

// AtlJniTest.assetProbe: the stored and deflated assets streamed (their SHA-256), the tail after a seek to ASSET_SEEK (remaining length, SHA-256), AAsset_getBuffer of the stored one (SHA-256), and AAssetManager_open of a missing name (NULL).
JNI_FN(jstring, assetProbe)(JNIEnv *env, jclass cls, jobject assetManager)
{
    AAssetManager *mgr = AAssetManager_fromJava(env, assetManager);
    if (mgr == NULL)
        return (*env)->NewStringUTF(env, "no AAssetManager");
    char stored[65] = "null", deflated[65] = "null", tail[65] = "null", buffer[65] = "null";
    char missing[16] = "null";
    long long remaining = -1;
    AAsset *a = AAssetManager_open(mgr, ASSET_STORED, AASSET_MODE_STREAMING);
    if (a != NULL) {
        asset_hash(a, stored);
        AAsset_close(a);
    }
    a = AAssetManager_open(mgr, ASSET_DEFLATED, AASSET_MODE_STREAMING);
    if (a != NULL) {
        asset_hash(a, deflated);
        AAsset_close(a);
    }
    a = AAssetManager_open(mgr, ASSET_STORED, AASSET_MODE_STREAMING);
    if (a != NULL) {
        AAsset_seek(a, ASSET_SEEK_TO, SEEK_SET);
        remaining = AAsset_getRemainingLength(a);
        asset_hash(a, tail);
        AAsset_close(a);
    }
    a = AAssetManager_open(mgr, ASSET_STORED, AASSET_MODE_BUFFER);
    if (a != NULL) {
        const unsigned char *p = AAsset_getBuffer(a);
        if (p != NULL)
            sha256_hex_of(p, (size_t)AAsset_getLength(a), buffer);
        AAsset_close(a);
    }
    a = AAssetManager_open(mgr, "missing.bin", AASSET_MODE_BUFFER);
    snprintf(missing, sizeof missing, "%s", a == NULL ? "null" : "found");
    if (a != NULL)
        AAsset_close(a);
    char line[512];
    snprintf(line, sizeof line, "stream %s deflated %s seek %lld %s buffer %s missing %s", stored, deflated, remaining, tail, buffer, missing);
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.bitmapProbe: AndroidBitmap_getInfo and the locked pixel bytes of a bitmap, as "info <width> <height> <stride> <format> <flags> bytes <hex>".
JNI_FN(jstring, bitmapProbe)(JNIEnv *env, jclass cls, jobject bitmap)
{
    AndroidBitmapInfo info;
    if (AndroidBitmap_getInfo(env, bitmap, &info) != ANDROID_BITMAP_RESULT_SUCCESS)
        return (*env)->NewStringUTF(env, "getInfo failed");
    size_t n = (size_t)info.stride * info.height;
    if (n > 64)
        return (*env)->NewStringUTF(env, "too big");
    void *px = NULL;
    if (AndroidBitmap_lockPixels(env, bitmap, &px) != ANDROID_BITMAP_RESULT_SUCCESS)
        return (*env)->NewStringUTF(env, "lockPixels failed");
    char hex[2 * 64 + 1] = "";
    const unsigned char *p = px;
    for (size_t i = 0; i < n; i++)
        snprintf(hex + 2 * i, 3, "%02x", p[i]);
    AndroidBitmap_unlockPixels(env, bitmap);
    char line[256];
    snprintf(line, sizeof line, "info %u %u %u %d %u bytes %s", info.width, info.height, info.stride, info.format, info.flags, hex);
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.windowProbe (tr-first blockers 2, 3): ANativeWindow_fromSurface (an env-class row: its JNIEnv* mapped to the host's), then rows of native_window.h bound generically, as "window <width> <height> <format>".
JNI_FN(jstring, windowProbe)(JNIEnv *env, jclass cls, jobject surface)
{
    ANativeWindow *w = ANativeWindow_fromSurface(env, surface);
    if (w == NULL)
        return (*env)->NewStringUTF(env, "fromSurface null");
    int32_t width = ANativeWindow_getWidth(w);
    int32_t height = ANativeWindow_getHeight(w);
    int32_t format = ANativeWindow_getFormat(w);
    ANativeWindow_release(w);
    char line[64];
    snprintf(line, sizeof line, "window %d %d %d", width, height, format);
    return (*env)->NewStringUTF(env, line);
}

// tr-first blocker 5 (GS2.2 G2, callback-param): ALooper_addFd's callback is a guest function the host libandroid calls; the bridge hands it a down shell (engine/ndk.rs `call_mapped`). One record per case; the user data is the record's address, so a lost or swapped pointer counts in g_cb_bad instead.
struct cb_rec {
    int calls;
    pid_t tid;
    int wfd;
};
static struct cb_rec g_cb_now = {0, 0, -1}, g_cb_later = {0, 0, -1};
static int g_cb_bad;
static ALooper *g_main_looper;
static pid_t g_main_tid, g_arm_tid;

static int looper_cb(int fd, int events, void *data)
{
    struct cb_rec *r = data == &g_cb_now ? &g_cb_now : data == &g_cb_later ? &g_cb_later : NULL;
    char b;
    read(fd, &b, 1);
    if (r == NULL || events != ALOOPER_EVENT_INPUT) {
        g_cb_bad++;
    } else {
        r->calls++;
        r->tid = gettid();
        close(r->wfd);
    }
    close(fd);
    return 0; // unregister
}

// AtlJniTest.looperNow, on the main thread: (a) the host calls the callback during the call, on the calling thread, inside ALooper_pollOnce. "now <calls> <same thread> <pollOnce result> <bad>"; also keeps the main looper for looperArm.
JNI_FN(jstring, looperNow)(JNIEnv *env, jclass cls)
{
    g_main_looper = ALooper_forThread();
    g_main_tid = gettid();
    int p[2];
    if (g_main_looper == NULL || pipe(p) != 0)
        return (*env)->NewStringUTF(env, "no looper or pipe");
    g_cb_now.wfd = p[1];
    ALooper_addFd(g_main_looper, p[0], ALOOPER_POLL_CALLBACK, ALOOPER_EVENT_INPUT, looper_cb, &g_cb_now);
    write(p[1], "x", 1);
    int r = ALooper_pollOnce(1000, NULL, NULL, NULL);
    char line[64];
    snprintf(line, sizeof line, "now %d %d %d %d", g_cb_now.calls, g_cb_now.tid == g_main_tid, r, g_cb_bad);
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.looperArm, on a fresh Java thread: registers on the main looper and makes the fd ready, then returns; the main thread's Java Looper calls the callback later, outside this call (looperLater reads it).
JNI_FN(jstring, looperArm)(JNIEnv *env, jclass cls)
{
    g_arm_tid = gettid();
    int p[2];
    if (g_main_looper == NULL || pipe(p) != 0)
        return (*env)->NewStringUTF(env, "no looper or pipe");
    g_cb_later.wfd = p[1];
    ALooper_addFd(g_main_looper, p[0], ALOOPER_POLL_CALLBACK, ALOOPER_EVENT_INPUT, looper_cb, &g_cb_later);
    write(p[1], "x", 1);
    return (*env)->NewStringUTF(env, "armed");
}

// AtlJniTest.looperLater, on the main thread after its Looper ran: (b) "later <calls> <ran on main> <main is not the arming thread> <bad>".
JNI_FN(jstring, looperLater)(JNIEnv *env, jclass cls)
{
    char line[64];
    snprintf(line, sizeof line, "later %d %d %d %d", g_cb_later.calls, g_cb_later.tid == g_main_tid, g_arm_tid != g_main_tid, g_cb_bad);
    return (*env)->NewStringUTF(env, line);
}

// candy-crush-next-blockers: AChoreographer_postVsyncCallback (API 33) as Candy Crush Saga's game thread uses it. The callback data is AOSP's opaque record, valid only inside the callback (AChoreographer.cpp accessors abort outside it), read here only through the accessors. Looked up with dlsym: the fixture's API level is below 33.
#define VSYNC_FRAMES 8
typedef AChoreographer *(*get_instance_fn)(void);
typedef void (*post_vsync_fn)(AChoreographer *, AChoreographer_vsyncCallback, void *);
typedef int64_t (*vs_time_fn)(const AChoreographerFrameCallbackData *);
typedef size_t (*vs_size_fn)(const AChoreographerFrameCallbackData *);
typedef int64_t (*vs_at_fn)(const AChoreographerFrameCallbackData *, size_t);
static struct {
    post_vsync_fn post;
    vs_time_fn frame_time;
    vs_size_fn length, preferred;
    vs_at_fn vsync_id, expected, deadline;
    AChoreographer *ch;
    int calls, bad;
    int64_t t[VSYNC_FRAMES], last_id;
} g_vs;

static void vsync_cb(const AChoreographerFrameCallbackData *d, void *data)
{
    if (data != &g_vs || d == NULL || g_vs.calls >= VSYNC_FRAMES) {
        g_vs.bad++;
        return;
    }
    int64_t t = g_vs.frame_time(d);
    size_t n = g_vs.length(d), p = g_vs.preferred(d);
    if (n < 1 || p >= n || (g_vs.calls > 0 && t <= g_vs.t[g_vs.calls - 1]))
        g_vs.bad++;
    for (size_t i = 0; i < n; i++) {
        int64_t e = g_vs.expected(d, i), dl = g_vs.deadline(d, i);
        // choreographer.h: a timeline's deadline is not after its presentation, presentation follows the frame start, later timelines present later
        if (dl > e || e <= t || (i > 0 && e <= g_vs.expected(d, i - 1)))
            g_vs.bad++;
    }
    int64_t id = n > 0 ? g_vs.vsync_id(d, p < n ? p : 0) : 0;
    if (g_vs.calls > 0 && id <= g_vs.last_id)
        g_vs.bad++;
    g_vs.last_id = id;
    g_vs.t[g_vs.calls++] = t;
    if (g_vs.calls < VSYNC_FRAMES)
        g_vs.post(g_vs.ch, vsync_cb, &g_vs);
}

// AtlJniTest.vsyncFrames, on the main thread (its Looper serves the Choreographer): posts, re-posts from inside each callback, polls until VSYNC_FRAMES arrived. "vsync <calls> bad <bad> cadence <1 if the median frame-time step is within 25% of display_ns>"; the measured step and the loop's first and last frame times go to the log.
JNI_FN(jstring, vsyncFrames)(JNIEnv *env, jclass cls, jint display_ns)
{
    void *h = dlopen("libandroid.so", RTLD_NOW);
    if (h == NULL)
        return (*env)->NewStringUTF(env, "vsync dlopen null");
    get_instance_fn instance = (get_instance_fn)dlsym(h, "AChoreographer_getInstance");
    g_vs.post = (post_vsync_fn)dlsym(h, "AChoreographer_postVsyncCallback");
    g_vs.frame_time = (vs_time_fn)dlsym(h, "AChoreographerFrameCallbackData_getFrameTimeNanos");
    g_vs.length = (vs_size_fn)dlsym(h, "AChoreographerFrameCallbackData_getFrameTimelinesLength");
    g_vs.preferred = (vs_size_fn)dlsym(h, "AChoreographerFrameCallbackData_getPreferredFrameTimelineIndex");
    g_vs.vsync_id = (vs_at_fn)dlsym(h, "AChoreographerFrameCallbackData_getFrameTimelineVsyncId");
    g_vs.expected = (vs_at_fn)dlsym(h, "AChoreographerFrameCallbackData_getFrameTimelineExpectedPresentationTimeNanos");
    g_vs.deadline = (vs_at_fn)dlsym(h, "AChoreographerFrameCallbackData_getFrameTimelineDeadlineNanos");
    if (!instance || !g_vs.post || !g_vs.frame_time || !g_vs.length || !g_vs.preferred || !g_vs.vsync_id || !g_vs.expected || !g_vs.deadline)
        return (*env)->NewStringUTF(env, "vsync dlsym null");
    g_vs.ch = instance();
    if (g_vs.ch == NULL)
        return (*env)->NewStringUTF(env, "vsync no choreographer");
    g_vs.post(g_vs.ch, vsync_cb, &g_vs);
    // bounded: 2 s is 120 frames at 60 Hz
    struct timespec t0, now;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    do {
        ALooper_pollOnce(100, NULL, NULL, NULL);
        clock_gettime(CLOCK_MONOTONIC, &now);
    } while (g_vs.calls < VSYNC_FRAMES && now.tv_sec - t0.tv_sec < 2);
    int64_t step[VSYNC_FRAMES - 1];
    int k = g_vs.calls - 1;
    for (int i = 0; i < k; i++)
        step[i] = g_vs.t[i + 1] - g_vs.t[i];
    for (int i = 1; i < k; i++) // insertion sort, k <= 7
        for (int j = i; j > 0 && step[j] < step[j - 1]; j--) {
            int64_t s = step[j];
            step[j] = step[j - 1];
            step[j - 1] = s;
        }
    int64_t median = k > 0 ? step[k / 2] : 0;
    int cadence = k > 0 && median * 4 >= (int64_t)display_ns * 3 && median * 4 <= (int64_t)display_ns * 5;
    // app.rs vsync_loop: the loop's span on CLOCK_MONOTONIC (t[0] .. t[calls-1]); no frame logs 0 (t[-1] would be out of bounds)
    long long first = g_vs.calls > 0 ? (long long)g_vs.t[0] : 0;
    long long last = g_vs.calls > 0 ? (long long)g_vs.t[g_vs.calls - 1] : 0;
    __android_log_print(ANDROID_LOG_INFO, "AtlJniTest", "vsyncFrames: median step %lld ns, display period %d ns, first %lld last %lld frames %d", (long long)median, display_ns, first, last, g_vs.calls);
    char line[64];
    snprintf(line, sizeof line, "vsync %d bad %d cadence %d", g_vs.calls, g_vs.bad, cadence);
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.mediandkLinked (G6b): this library has DT_NEEDED libmediandk.so, as every Unity libunity.so does, so it loads only when the guest finds that proxy; 1 when its AMediaFormat_new resolved.
JNI_FN(jint, mediandkLinked)(JNIEnv *env, jclass cls)
{
    AMediaFormat *(*volatile f)(void) = AMediaFormat_new;
    return f != NULL;
}

// mediaProbe (libmediandk's callbacks): a WAV of ours behind a guest AMediaDataSource. Resolved by dlsym: the fixture's API 21 variant cannot link them.
#define MEDIA_FRAMES 4096
#define MEDIA_WAV_BYTES (44 + 2 * MEDIA_FRAMES)
typedef ssize_t (*media_read_at_t)(void *, off64_t, void *, size_t);
typedef struct { void *context; void (*on)(void *, void *); } media_listener_t;
struct media_source { const uint8_t *wav; int fd; int reads; };
static struct {
    void *(*source_new)(void);
    void (*source_delete)(void *);
    void (*set_userdata)(void *, void *);
    void (*set_read_at)(void *, media_read_at_t);
    void (*set_get_size)(void *, ssize_t (*)(void *));
    void (*set_available)(void *, ssize_t (*)(void *, off64_t));
    void (*set_close)(void *, void (*)(void *));
    void *(*extractor_new)(void);
    int (*extractor_set_source)(void *, void *);
    size_t (*track_count)(void *);
    int (*select_track)(void *, size_t);
    ssize_t (*read_sample)(void *, uint8_t *, size_t);
    _Bool (*advance)(void *);
    int (*extractor_delete)(void *);
    void *(*decoder)(const char *);
    int (*set_rendered)(void *, void (*)(void *, void *, int64_t, int64_t), void *);
    int (*codec_delete)(void *);
    int (*reader_new)(int32_t, int32_t, int32_t, int32_t, void **);
    int (*set_image_listener)(void *, media_listener_t *);
    int (*set_removed_listener)(void *, media_listener_t *);
    int (*reader_window)(void *, ANativeWindow **);
    void (*reader_delete)(void *);
    int (*window_lock)(ANativeWindow *, ANativeWindow_Buffer *, void *);
    int (*window_post)(ANativeWindow *);
} g_media;
static volatile int g_images;

// the whole file's bytes from `offset`, at most `size`; -1 at its end (NdkMediaDataSource.h)
static size_t media_left(off64_t offset, size_t size)
{
    size_t left = offset < MEDIA_WAV_BYTES ? (size_t)(MEDIA_WAV_BYTES - offset) : 0;
    return left < size ? left : size;
}
static ssize_t media_read_copy(void *user, off64_t offset, void *buffer, size_t size)
{
    struct media_source *s = user;
    size_t n = media_left(offset, size);
    s->reads++;
    if (n == 0) return -1;
    memcpy(buffer, s->wav + offset, n);
    return (ssize_t)n;
}
// the same by a syscall into the buffer: it must be memory the kernel sees as the guest's
static ssize_t media_read_pread(void *user, off64_t offset, void *buffer, size_t size)
{
    struct media_source *s = user;
    size_t n = media_left(offset, size);
    s->reads++;
    if (n == 0) return -1;
    return pread64(s->fd, buffer, n, offset);
}
static ssize_t media_size(void *user) { (void)user; return MEDIA_WAV_BYTES; }
static ssize_t media_available(void *user, off64_t offset) { (void)user; return (ssize_t)(MEDIA_WAV_BYTES - offset); }
static void media_close(void *user) { (void)user; }
static void media_rendered(void *codec, void *user, int64_t media_us, int64_t system_ns) { (void)codec; (void)user; (void)media_us; (void)system_ns; }
static void media_image(void *context, void *reader)
{
    (void)reader;
    if (context == (void *)&g_images) g_images++;
}

// 1 when an extractor reading through `read_at` yields the WAV's PCM
static void *media_extract(void *read_at)
{
    static const uint8_t header[44] = {
        'R', 'I', 'F', 'F', (36 + 2 * MEDIA_FRAMES) & 0xff, (36 + 2 * MEDIA_FRAMES) >> 8, 0, 0, 'W', 'A', 'V', 'E',
        'f', 'm', 't', ' ', 16, 0, 0, 0, 1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0, 2, 0, 16, 0,
        'd', 'a', 't', 'a', (2 * MEDIA_FRAMES) & 0xff, (2 * MEDIA_FRAMES) >> 8, 0, 0};
    uint8_t wav[MEDIA_WAV_BYTES], pcm[2 * MEDIA_FRAMES], sample[2 * MEDIA_FRAMES]; // a sample may hold the whole track: AOSP's readSampleData refuses a smaller buffer (-ENOMEM)
    memcpy(wav, header, sizeof header);
    for (int k = 44; k < MEDIA_WAV_BYTES; k++) wav[k] = (uint8_t)(k * 7);
    struct media_source s = {wav, (int)syscall(__NR_memfd_create, "atl-media", 0), 0};
    if (s.fd < 0 || write(s.fd, wav, sizeof wav) != (ssize_t)sizeof wav) return 0;
    void *source = g_media.source_new();
    g_media.set_userdata(source, &s);
    g_media.set_read_at(source, (media_read_at_t)read_at);
    g_media.set_get_size(source, media_size);
    g_media.set_available(source, media_available);
    g_media.set_close(source, media_close);
    void *extractor = g_media.extractor_new();
    size_t got = 0;
    int ok = g_media.extractor_set_source(extractor, source) == 0 && g_media.track_count(extractor) == 1 && g_media.select_track(extractor, 0) == 0;
    while (ok) {
        ssize_t n = g_media.read_sample(extractor, sample, sizeof sample);
        if (n < 0) break;
        ok = got + (size_t)n <= sizeof pcm;
        if (ok) memcpy(pcm + got, sample, (size_t)n);
        got += (size_t)n;
        g_media.advance(extractor);
    }
    ok = ok && s.reads > 0 && got == sizeof pcm && memcmp(pcm, wav + 44, sizeof pcm) == 0;
    g_media.extractor_delete(extractor);
    g_media.source_delete(source);
    close(s.fd);
    return (void *)(uintptr_t)ok;
}

// AtlJniTest.mediaProbe: "media extract <1: stores> <1: pread, at the same time on a second thread> codec <setOnFrameRenderedCallback> listeners <set image> <set removed> image <1: the listener ran for a posted buffer>"
JNI_FN(jstring, mediaProbe)(JNIEnv *env, jclass cls)
{
    void *media = dlopen("libmediandk.so", RTLD_NOW), *android = dlopen("libandroid.so", RTLD_NOW);
    if (!media || !android) return (*env)->NewStringUTF(env, "media dlopen null");
#define MEDIA_SYM(handle, field, name) if (!(*(void **)&g_media.field = dlsym(handle, name))) return (*env)->NewStringUTF(env, "media dlsym " name)
    MEDIA_SYM(media, source_new, "AMediaDataSource_new");
    MEDIA_SYM(media, source_delete, "AMediaDataSource_delete");
    MEDIA_SYM(media, set_userdata, "AMediaDataSource_setUserdata");
    MEDIA_SYM(media, set_read_at, "AMediaDataSource_setReadAt");
    MEDIA_SYM(media, set_get_size, "AMediaDataSource_setGetSize");
    MEDIA_SYM(media, set_available, "AMediaDataSource_setGetAvailableSize");
    MEDIA_SYM(media, set_close, "AMediaDataSource_setClose");
    MEDIA_SYM(media, extractor_new, "AMediaExtractor_new");
    MEDIA_SYM(media, extractor_set_source, "AMediaExtractor_setDataSourceCustom");
    MEDIA_SYM(media, track_count, "AMediaExtractor_getTrackCount");
    MEDIA_SYM(media, select_track, "AMediaExtractor_selectTrack");
    MEDIA_SYM(media, read_sample, "AMediaExtractor_readSampleData");
    MEDIA_SYM(media, advance, "AMediaExtractor_advance");
    MEDIA_SYM(media, extractor_delete, "AMediaExtractor_delete");
    MEDIA_SYM(media, decoder, "AMediaCodec_createDecoderByType");
    MEDIA_SYM(media, set_rendered, "AMediaCodec_setOnFrameRenderedCallback");
    MEDIA_SYM(media, codec_delete, "AMediaCodec_delete");
    MEDIA_SYM(media, reader_new, "AImageReader_new");
    MEDIA_SYM(media, set_image_listener, "AImageReader_setImageListener");
    MEDIA_SYM(media, set_removed_listener, "AImageReader_setBufferRemovedListener");
    MEDIA_SYM(media, reader_window, "AImageReader_getWindow");
    MEDIA_SYM(media, reader_delete, "AImageReader_delete");
    MEDIA_SYM(android, window_lock, "ANativeWindow_lock");
    MEDIA_SYM(android, window_post, "ANativeWindow_unlockAndPost");
#undef MEDIA_SYM
    pthread_t second;
    void *by_pread = 0;
    if (pthread_create(&second, 0, media_extract, (void *)media_read_pread) != 0) return (*env)->NewStringUTF(env, "media thread");
    void *by_stores = media_extract((void *)media_read_copy);
    pthread_join(second, &by_pread);

    int rendered = -1;
    void *codec = g_media.decoder("audio/raw");
    if (codec) {
        rendered = g_media.set_rendered(codec, media_rendered, 0);
        g_media.codec_delete(codec);
    }

    int set_image = -1, set_removed = -1;
    void *reader = 0;
    g_images = 0;
    // 0x1 = AIMAGE_FORMAT_RGBA_8888
    if (g_media.reader_new(16, 16, 0x1, 2, &reader) == 0) {
        media_listener_t image = {(void *)&g_images, media_image};
        media_listener_t removed = {0, 0};
        set_image = g_media.set_image_listener(reader, &image);
        set_removed = g_media.set_removed_listener(reader, &removed);
        ANativeWindow *window = 0;
        ANativeWindow_Buffer buffer;
        if (g_media.reader_window(reader, &window) == 0 && g_media.window_lock(window, &buffer, 0) == 0) {
            g_media.window_post(window);
            // 2 s: the listener runs on the reader's own looper thread
            for (int k = 0; k < 200 && !g_images; k++) usleep(10000);
        }
        g_media.set_image_listener(reader, 0);
        g_media.reader_delete(reader);
    }
    char line[96];
    snprintf(line, sizeof line, "media extract %d %d codec %d listeners %d %d image %d", (int)(uintptr_t)by_stores, (int)(uintptr_t)by_pread, rendered, set_image, set_removed, g_images > 0);
    return (*env)->NewStringUTF(env, line);
}

// aaudio-guest-route: what the AAudio data callback saw; written on libaudioclient's callback thread, read after requestStop returned
#define AAUDIO_PROBE_CALLS 8
static struct {
    volatile int calls;
    volatile int bad;
    volatile int64_t frames;
    volatile int64_t frames_at_n;
    AAudioStream *stream;
    pid_t caller;
    size_t frame_bytes;
} g_aaudio;

static aaudio_data_callback_result_t aaudio_probe_cb(AAudioStream *stream, void *user, void *audio, int32_t frames)
{
    if (user != &g_aaudio || stream != g_aaudio.stream || gettid() == g_aaudio.caller || frames <= 0)
        g_aaudio.bad++;
    else
        memset(audio, 0, (size_t)frames * g_aaudio.frame_bytes); // silence (0 in both I16 and float) into the track's buffer: a guest store to host memory
    g_aaudio.frames += frames;
    if (++g_aaudio.calls == AAUDIO_PROBE_CALLS)
        g_aaudio.frames_at_n = g_aaudio.frames;
    return AAUDIO_CALLBACK_RESULT_CONTINUE;
}

// Unity FMOD's route -- dlopen libaaudio.so by name (no DT_NEEDED), a stereo output stream of `format` at `rate` (0 = unspecified) with a data callback, started until the callback ran AAUDIO_PROBE_CALLS times (2 s limit), stopped, closed.
// "aaudio open <rc> start <rc> calls <1: reached N> frames <1: getFramesWritten after stop >= the frames handed out by the Nth call> bad <wrong stream / user data / on the caller's thread> stop <rc> close <rc>"; "aaudio dlopen null" when the guest finds no libaaudio.
static jstring aaudio_probe(JNIEnv *env, aaudio_format_t format, size_t sample_bytes, int32_t rate)
{
    char line[128];
    void *lib = dlopen("libaaudio.so", RTLD_NOW);
    if (lib == NULL)
        return (*env)->NewStringUTF(env, "aaudio dlopen null");
    // AAudio.h's prototypes, typed here: the fixture's minSdk is below their __INTRODUCED_IN(26), as for an app that probes AAudio at run time
    aaudio_result_t (*create)(AAudioStreamBuilder **) = dlsym(lib, "AAudio_createStreamBuilder");
    void (*set_format)(AAudioStreamBuilder *, aaudio_format_t) = dlsym(lib, "AAudioStreamBuilder_setFormat");
    void (*set_channels)(AAudioStreamBuilder *, int32_t) = dlsym(lib, "AAudioStreamBuilder_setChannelCount");
    void (*set_rate)(AAudioStreamBuilder *, int32_t) = dlsym(lib, "AAudioStreamBuilder_setSampleRate");
    void (*set_cb)(AAudioStreamBuilder *, AAudioStream_dataCallback, void *) = dlsym(lib, "AAudioStreamBuilder_setDataCallback");
    aaudio_result_t (*open_stream)(AAudioStreamBuilder *, AAudioStream **) = dlsym(lib, "AAudioStreamBuilder_openStream");
    aaudio_result_t (*delete_builder)(AAudioStreamBuilder *) = dlsym(lib, "AAudioStreamBuilder_delete");
    aaudio_result_t (*start)(AAudioStream *) = dlsym(lib, "AAudioStream_requestStart");
    aaudio_result_t (*stop)(AAudioStream *) = dlsym(lib, "AAudioStream_requestStop");
    int64_t (*written)(AAudioStream *) = dlsym(lib, "AAudioStream_getFramesWritten");
    aaudio_result_t (*close_stream)(AAudioStream *) = dlsym(lib, "AAudioStream_close");
    if (!create || !set_format || !set_channels || !set_rate || !set_cb || !open_stream || !delete_builder || !start || !stop || !written || !close_stream)
        return (*env)->NewStringUTF(env, "aaudio dlsym null");
    memset((void *)&g_aaudio, 0, sizeof g_aaudio);
    g_aaudio.caller = gettid();
    g_aaudio.frame_bytes = 2 * sample_bytes;
    AAudioStreamBuilder *b = NULL;
    if (create(&b) != AAUDIO_OK)
        return (*env)->NewStringUTF(env, "aaudio builder failed");
    set_format(b, format);
    set_channels(b, 2);
    set_rate(b, rate);
    set_cb(b, aaudio_probe_cb, &g_aaudio);
    AAudioStream *s = NULL;
    aaudio_result_t open_rc = open_stream(b, &s);
    delete_builder(b);
    if (open_rc != AAUDIO_OK) {
        snprintf(line, sizeof line, "aaudio open %d", open_rc);
        return (*env)->NewStringUTF(env, line);
    }
    g_aaudio.stream = s;
    aaudio_result_t start_rc = start(s);
    for (int i = 0; i < 200 && g_aaudio.calls < AAUDIO_PROBE_CALLS; i++)
        usleep(10000);
    aaudio_result_t stop_rc = stop(s);
    int64_t w = written(s);
    int reached = g_aaudio.calls >= AAUDIO_PROBE_CALLS;
    snprintf(line, sizeof line, "aaudio open %d start %d calls %d frames %d bad %d stop %d close %d", open_rc, start_rc, reached,
             reached && w >= g_aaudio.frames_at_n, g_aaudio.bad, stop_rc, close_stream(s));
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.aaudioProbe: PCM 16-bit, rate unspecified (the output's, createTrack_l's rate 0).
JNI_FN(jstring, aaudioProbe)(JNIEnv *env, jclass cls)
{
    return aaudio_probe(env, AAUDIO_FORMAT_PCM_I16, sizeof(int16_t), AAUDIO_UNSPECIFIED);
}

// AtlJniTest.aaudioFloatProbe: Angry Birds 2's FMOD stream -- float, 24000 Hz (resampled to the output's rate by the mixer).
JNI_FN(jstring, aaudioFloatProbe)(JNIEnv *env, jclass cls)
{
    return aaudio_probe(env, AAUDIO_FORMAT_PCM_FLOAT, sizeof(float), 24000);
}

// AtlJniTest.openmaxalProbe: libOpenMAXAL.so by name and every symbol of AOSP's libOpenMAXAL.map.txt. Each XA_IID_* row is the first field (time_low) of its ID in wilhelm's OpenSLES_IID.cpp.
// "openmaxal functions <resolved> iids <right> bad <first wrong name or -> engine <rc> <interface count> <time_low of the 4th> <rc past the end> create <rc> <1: the engine is null> <rc of a null pEngine>"; "openmaxal dlopen null" when the library is not found.
static const struct {
    const char *name;
    uint32_t time_low;
} XA_IIDS[] = {
    {"XA_IID_ANDROIDBUFFERQUEUESOURCE", 0x7fc1a460},
    {"XA_IID_AUDIODECODERCAPABILITIES", 0xdeac0cc0},
    {"XA_IID_AUDIOENCODER", 0xebbab900},
    {"XA_IID_AUDIOENCODERCAPABILITIES", 0x83fbc600},
    {"XA_IID_AUDIOIODEVICECAPABILITIES", 0x2b276d00},
    {"XA_IID_CAMERA", 0xc7b84d20},
    {"XA_IID_CAMERACAPABILITIES", 0x01cab1c0},
    {"XA_IID_CONFIGEXTENSION", 0x6dc22ea0},
    {"XA_IID_DEVICEVOLUME", 0x4bb44020},
    {"XA_IID_DYNAMICINTERFACEMANAGEMENT", 0x6e2340c0},
    {"XA_IID_DYNAMICSOURCE", 0xc88d5480},
    {"XA_IID_ENGINE", 0x45c58f40},
    {"XA_IID_EQUALIZER", 0x7ad86d40},
    {"XA_IID_IMAGECONTROLS", 0xf46de3e0},
    {"XA_IID_IMAGEDECODERCAPABILITIES", 0xc333e7a0},
    {"XA_IID_IMAGEEFFECTS", 0xb865bca0},
    {"XA_IID_IMAGEENCODER", 0xcd49f140},
    {"XA_IID_IMAGEENCODERCAPABILITIES", 0xc19f0640},
    {"XA_IID_LED", 0xa534d920},
    {"XA_IID_METADATAEXTRACTION", 0x5df4fda0},
    {"XA_IID_METADATAINSERTION", 0x49a14d60},
    {"XA_IID_METADATATRAVERSAL", 0x73ffb0e0},
    {"XA_IID_NULL", 0xec7178ec},
    {"XA_IID_OBJECT", 0x82f5a5a0},
    {"XA_IID_OUTPUTMIX", 0xb25b6fa0},
    {"XA_IID_PLAY", 0xb9c293e0},
    {"XA_IID_PLAYBACKRATE", 0xc36f1440},
    {"XA_IID_PREFETCHSTATUS", 0xcceac0a0},
    {"XA_IID_RADIO", 0xb316ad80},
    {"XA_IID_RDS", 0xb80f42c0},
    {"XA_IID_RECORD", 0xd7948cc0},
    {"XA_IID_SEEK", 0xee6a3120},
    {"XA_IID_SNAPSHOT", 0xdb1b6dc0},
    {"XA_IID_STREAMINFORMATION", 0x3a628fe0},
    {"XA_IID_THREADSYNC", 0xf3599ea0},
    {"XA_IID_VIBRA", 0xfe374c00},
    {"XA_IID_VIDEODECODERCAPABILITIES", 0xd18cb200},
    {"XA_IID_VIDEOENCODER", 0x9444db60},
    {"XA_IID_VIDEOENCODERCAPABILITIES", 0x5aef2760},
    {"XA_IID_VIDEOPOSTPROCESSING", 0x898b6820},
    {"XA_IID_VOLUME", 0x088ba520},
};

JNI_FN(jstring, openmaxalProbe)(JNIEnv *env, jclass cls)
{
    void *lib = dlopen("libOpenMAXAL.so", RTLD_NOW);
    if (!lib)
        return (*env)->NewStringUTF(env, "openmaxal dlopen null");
    int right = 0;
    const char *bad = "-";
    for (size_t i = 0; i < sizeof XA_IIDS / sizeof XA_IIDS[0]; i++) {
        const XAInterfaceID *var = dlsym(lib, XA_IIDS[i].name);
        if (var && *var && (*var)->time_low == XA_IIDS[i].time_low)
            right++;
        else if (bad[0] == '-')
            bad = XA_IIDS[i].name;
    }
    XAresult (*create)(XAObjectItf *, XAuint32, const XAEngineOption *, XAuint32, const XAInterfaceID *, const XAboolean *) = dlsym(lib, "xaCreateEngine");
    XAresult (*count)(XAuint32 *) = dlsym(lib, "xaQueryNumSupportedEngineInterfaces");
    XAresult (*query)(XAuint32, XAInterfaceID *) = dlsym(lib, "xaQuerySupportedEngineInterfaces");
    int functions = !!create + !!count + !!query;
    char line[256];
    if (functions != 3) {
        snprintf(line, sizeof line, "openmaxal functions %d iids %d bad %s", functions, right, bad);
        return (*env)->NewStringUTF(env, line);
    }
    XAuint32 n = 0;
    XAresult count_rc = count(&n);
    XAInterfaceID id = NULL, past = NULL;
    XAresult id_rc = query(3, &id);
    XAresult past_rc = query(n, &past);
    XAObjectItf engine = (XAObjectItf)&n; // a stale value: the call must null it
    XAresult create_rc = create(&engine, 0, NULL, 0, NULL, NULL);
    snprintf(line, sizeof line, "openmaxal functions %d iids %d bad %s engine %u %u %x %u create %u %d %u", functions, right, bad, count_rc, n,
             id_rc == XA_RESULT_SUCCESS && id ? id->time_low : 0, past_rc, create_rc, engine == NULL, create(NULL, 0, NULL, 0, NULL, NULL));
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.vulkanProbe: libvulkan.so by dlopen (as openmaxalProbe; NDK API 21 has no libvulkan stub) and every symbol of AOSP's libvulkan.map.txt, then the calls an app makes first over the stub HAL (no device).
// Expected, from source: version 1.4 (api.cpp EnumerateInstanceVersion; aconfig flag vulkan_1_4_instance_api ENABLED in the pinned release config), 8 instance extensions (driver.cpp EnumerateInstanceExtensionProperties: the loader's 7 plus VK_EXT_debug_report; the stub counts 0), 0 layers (layers_extensions.cpp DiscoverLayers: no debuggable process, no layer path),
// 250 of 251 symbols (vkGetImageSubresourceLayout2EXT: in the map, defined by no AOSP source, absent from NBS's stub list),
// vkCreateInstance VK_SUCCESS (stubhal.cpp CreateInstance), 0 physical devices (stubhal.cpp EnumeratePhysicalDevices). A debug create chained into vkCreateInstance is refused by the proxy (EXTENSION_NOT_PRESENT, handle NULL).
// "vulkan functions <resolved> bad <first missing or -> version <rc> <version> ext <rc> <count> layers <rc> <count> create <rc> instance <1: non-null> devices <rc> <count> proc <known non-null> <unknown null> debug <rc> <1: handle null>"
static const char *const VK_NAMES[] = {
    "vkAcquireNextImage2KHR", "vkAcquireNextImageKHR", "vkAllocateCommandBuffers", "vkAllocateDescriptorSets", "vkAllocateMemory", "vkBeginCommandBuffer", "vkBindBufferMemory", "vkBindBufferMemory2",
    "vkBindImageMemory", "vkBindImageMemory2", "vkCmdBeginQuery", "vkCmdBeginRendering", "vkCmdBeginRenderPass", "vkCmdBeginRenderPass2", "vkCmdBindDescriptorSets", "vkCmdBindDescriptorSets2",
    "vkCmdBindIndexBuffer", "vkCmdBindIndexBuffer2", "vkCmdBindPipeline", "vkCmdBindVertexBuffers", "vkCmdBindVertexBuffers2", "vkCmdBlitImage", "vkCmdBlitImage2", "vkCmdClearAttachments",
    "vkCmdClearColorImage", "vkCmdClearDepthStencilImage", "vkCmdCopyBuffer", "vkCmdCopyBuffer2", "vkCmdCopyBufferToImage", "vkCmdCopyBufferToImage2", "vkCmdCopyImage", "vkCmdCopyImage2",
    "vkCmdCopyImageToBuffer", "vkCmdCopyImageToBuffer2", "vkCmdCopyQueryPoolResults", "vkCmdDispatch", "vkCmdDispatchBase", "vkCmdDispatchIndirect", "vkCmdDraw", "vkCmdDrawIndexed",
    "vkCmdDrawIndexedIndirect", "vkCmdDrawIndexedIndirectCount", "vkCmdDrawIndirect", "vkCmdDrawIndirectCount", "vkCmdEndQuery", "vkCmdEndRendering", "vkCmdEndRenderPass", "vkCmdEndRenderPass2",
    "vkCmdExecuteCommands", "vkCmdFillBuffer", "vkCmdNextSubpass", "vkCmdNextSubpass2", "vkCmdPipelineBarrier", "vkCmdPipelineBarrier2", "vkCmdPushConstants", "vkCmdPushConstants2",
    "vkCmdPushDescriptorSet", "vkCmdPushDescriptorSet2", "vkCmdPushDescriptorSetWithTemplate", "vkCmdPushDescriptorSetWithTemplate2", "vkCmdResetEvent", "vkCmdResetEvent2", "vkCmdResetQueryPool", "vkCmdResolveImage",
    "vkCmdResolveImage2", "vkCmdSetBlendConstants", "vkCmdSetCullMode", "vkCmdSetDepthBias", "vkCmdSetDepthBiasEnable", "vkCmdSetDepthBounds", "vkCmdSetDepthBoundsTestEnable", "vkCmdSetDepthCompareOp",
    "vkCmdSetDepthTestEnable", "vkCmdSetDepthWriteEnable", "vkCmdSetDeviceMask", "vkCmdSetEvent", "vkCmdSetEvent2", "vkCmdSetFrontFace", "vkCmdSetLineStipple", "vkCmdSetLineWidth",
    "vkCmdSetPrimitiveRestartEnable", "vkCmdSetPrimitiveTopology", "vkCmdSetRasterizerDiscardEnable", "vkCmdSetRenderingAttachmentLocations", "vkCmdSetRenderingInputAttachmentIndices", "vkCmdSetScissor", "vkCmdSetScissorWithCount", "vkCmdSetStencilCompareMask",
    "vkCmdSetStencilOp", "vkCmdSetStencilReference", "vkCmdSetStencilTestEnable", "vkCmdSetStencilWriteMask", "vkCmdSetViewport", "vkCmdSetViewportWithCount", "vkCmdUpdateBuffer", "vkCmdWaitEvents",
    "vkCmdWaitEvents2", "vkCmdWriteTimestamp", "vkCmdWriteTimestamp2", "vkCopyImageToMemory", "vkCopyMemoryToImage", "vkCreateAndroidSurfaceKHR", "vkCreateBuffer", "vkCreateBufferView",
    "vkCreateCommandPool", "vkCreateComputePipelines", "vkCreateDescriptorPool", "vkCreateDescriptorSetLayout", "vkCreateDescriptorUpdateTemplate", "vkCreateDevice", "vkCreateEvent", "vkCreateFence",
    "vkCreateFramebuffer", "vkCreateGraphicsPipelines", "vkCreateImage", "vkCreateImageView", "vkCreateInstance", "vkCreatePipelineCache", "vkCreatePipelineLayout", "vkCreatePrivateDataSlot",
    "vkCreateQueryPool", "vkCreateRenderPass", "vkCreateRenderPass2", "vkCreateSampler", "vkCreateSamplerYcbcrConversion", "vkCreateSemaphore", "vkCreateShaderModule", "vkCreateSwapchainKHR",
    "vkDestroyBuffer", "vkDestroyBufferView", "vkDestroyCommandPool", "vkDestroyDescriptorPool", "vkDestroyDescriptorSetLayout", "vkDestroyDescriptorUpdateTemplate", "vkDestroyDevice", "vkDestroyEvent",
    "vkDestroyFence", "vkDestroyFramebuffer", "vkDestroyImage", "vkDestroyImageView", "vkDestroyInstance", "vkDestroyPipeline", "vkDestroyPipelineCache", "vkDestroyPipelineLayout",
    "vkDestroyPrivateDataSlot", "vkDestroyQueryPool", "vkDestroyRenderPass", "vkDestroySampler", "vkDestroySamplerYcbcrConversion", "vkDestroySemaphore", "vkDestroyShaderModule", "vkDestroySurfaceKHR",
    "vkDestroySwapchainKHR", "vkDeviceWaitIdle", "vkEndCommandBuffer", "vkEnumerateDeviceExtensionProperties", "vkEnumerateDeviceLayerProperties", "vkEnumerateInstanceExtensionProperties", "vkEnumerateInstanceLayerProperties", "vkEnumerateInstanceVersion",
    "vkEnumeratePhysicalDeviceGroups", "vkEnumeratePhysicalDevices", "vkFlushMappedMemoryRanges", "vkFreeCommandBuffers", "vkFreeDescriptorSets", "vkFreeMemory", "vkGetAndroidHardwareBufferPropertiesANDROID", "vkGetBufferDeviceAddress",
    "vkGetBufferMemoryRequirements", "vkGetBufferMemoryRequirements2", "vkGetBufferOpaqueCaptureAddress", "vkGetDescriptorSetLayoutSupport", "vkGetDeviceBufferMemoryRequirements", "vkGetDeviceGroupPeerMemoryFeatures", "vkGetDeviceGroupPresentCapabilitiesKHR", "vkGetDeviceGroupSurfacePresentModesKHR",
    "vkGetDeviceImageMemoryRequirements", "vkGetDeviceImageSparseMemoryRequirements", "vkGetDeviceImageSubresourceLayout", "vkGetDeviceMemoryCommitment", "vkGetDeviceMemoryOpaqueCaptureAddress", "vkGetDeviceProcAddr", "vkGetDeviceQueue", "vkGetDeviceQueue2",
    "vkGetEventStatus", "vkGetFenceStatus", "vkGetImageMemoryRequirements", "vkGetImageMemoryRequirements2", "vkGetImageSparseMemoryRequirements", "vkGetImageSparseMemoryRequirements2", "vkGetImageSubresourceLayout", "vkGetImageSubresourceLayout2",
    "vkGetImageSubresourceLayout2EXT", "vkGetInstanceProcAddr", "vkGetMemoryAndroidHardwareBufferANDROID", "vkGetPhysicalDeviceExternalBufferProperties", "vkGetPhysicalDeviceExternalFenceProperties", "vkGetPhysicalDeviceExternalSemaphoreProperties", "vkGetPhysicalDeviceFeatures", "vkGetPhysicalDeviceFeatures2",
    "vkGetPhysicalDeviceFormatProperties", "vkGetPhysicalDeviceFormatProperties2", "vkGetPhysicalDeviceImageFormatProperties", "vkGetPhysicalDeviceImageFormatProperties2", "vkGetPhysicalDeviceMemoryProperties", "vkGetPhysicalDeviceMemoryProperties2", "vkGetPhysicalDevicePresentRectanglesKHR", "vkGetPhysicalDeviceProperties",
    "vkGetPhysicalDeviceProperties2", "vkGetPhysicalDeviceQueueFamilyProperties", "vkGetPhysicalDeviceQueueFamilyProperties2", "vkGetPhysicalDeviceSparseImageFormatProperties", "vkGetPhysicalDeviceSparseImageFormatProperties2", "vkGetPhysicalDeviceSurfaceCapabilitiesKHR", "vkGetPhysicalDeviceSurfaceFormatsKHR", "vkGetPhysicalDeviceSurfacePresentModesKHR",
    "vkGetPhysicalDeviceSurfaceSupportKHR", "vkGetPhysicalDeviceToolProperties", "vkGetPipelineCacheData", "vkGetPrivateData", "vkGetQueryPoolResults", "vkGetRenderAreaGranularity", "vkGetRenderingAreaGranularity", "vkGetSemaphoreCounterValue",
    "vkGetSwapchainImagesKHR", "vkInvalidateMappedMemoryRanges", "vkMapMemory", "vkMapMemory2", "vkMergePipelineCaches", "vkQueueBindSparse", "vkQueuePresentKHR", "vkQueueSubmit",
    "vkQueueSubmit2", "vkQueueWaitIdle", "vkResetCommandBuffer", "vkResetCommandPool", "vkResetDescriptorPool", "vkResetEvent", "vkResetFences", "vkResetQueryPool",
    "vkSetEvent", "vkSetPrivateData", "vkSignalSemaphore", "vkTransitionImageLayout", "vkTrimCommandPool", "vkUnmapMemory", "vkUnmapMemory2", "vkUpdateDescriptorSets",
    "vkUpdateDescriptorSetWithTemplate", "vkWaitForFences", "vkWaitSemaphores",
};

static VKAPI_ATTR VkBool32 vk_debug_cb(VkDebugUtilsMessageSeverityFlagBitsEXT s, VkDebugUtilsMessageTypeFlagsEXT t,
                                        const VkDebugUtilsMessengerCallbackDataEXT *d, void *u)
{
    (void)s; (void)t; (void)d; (void)u;
    return VK_FALSE;
}

JNI_FN(jstring, vulkanProbe)(JNIEnv *env, jclass cls)
{
    void *lib = dlopen("libvulkan.so", RTLD_NOW);
    if (!lib)
        return (*env)->NewStringUTF(env, "vulkan dlopen null");
    int resolved = 0;
    const char *bad = "-";
    for (size_t i = 0; i < sizeof VK_NAMES / sizeof VK_NAMES[0]; i++) {
        if (dlsym(lib, VK_NAMES[i]))
            resolved++;
        else if (bad[0] == '-')
            bad = VK_NAMES[i];
    }
    // the entry points by dlsym: NDK API 21 (this fixture's minSdk) has no libvulkan.so stub to link against
    PFN_vkEnumerateInstanceVersion enum_version = dlsym(lib, "vkEnumerateInstanceVersion");
    PFN_vkEnumerateInstanceExtensionProperties enum_ext = dlsym(lib, "vkEnumerateInstanceExtensionProperties");
    PFN_vkEnumerateInstanceLayerProperties enum_layer = dlsym(lib, "vkEnumerateInstanceLayerProperties");
    PFN_vkCreateInstance create_instance = dlsym(lib, "vkCreateInstance");
    PFN_vkDestroyInstance destroy_instance = dlsym(lib, "vkDestroyInstance");
    PFN_vkEnumeratePhysicalDevices enum_devices = dlsym(lib, "vkEnumeratePhysicalDevices");
    PFN_vkGetInstanceProcAddr get_proc = dlsym(lib, "vkGetInstanceProcAddr");
    if (!enum_version || !enum_ext || !enum_layer || !create_instance || !destroy_instance || !enum_devices || !get_proc)
        return (*env)->NewStringUTF(env, "vulkan entry points missing");
    uint32_t version = 0;
    VkResult version_rc = enum_version(&version);
    uint32_t ext_count = 99;
    VkResult ext_rc = enum_ext(NULL, &ext_count, NULL);
    uint32_t layer_count = 99;
    VkResult layer_rc = enum_layer(&layer_count, NULL);
    VkInstanceCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
    VkInstance instance = NULL;
    VkResult create_rc = create_instance(&ci, NULL, &instance);
    uint32_t dev_count = 99;
    VkResult dev_rc = create_rc == VK_SUCCESS ? enum_devices(instance, &dev_count, NULL) : VK_ERROR_UNKNOWN;
    PFN_vkVoidFunction known = get_proc(instance, "vkCreateInstance");
    PFN_vkVoidFunction unknown = get_proc(instance, "vkNotAFunction");
    VkDebugUtilsMessengerCreateInfoEXT dci = {
        .sType = VK_STRUCTURE_TYPE_DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT,
        .messageSeverity = VK_DEBUG_UTILS_MESSAGE_SEVERITY_ERROR_BIT_EXT,
        .messageType = VK_DEBUG_UTILS_MESSAGE_TYPE_GENERAL_BIT_EXT,
        .pfnUserCallback = vk_debug_cb,
    };
    VkInstanceCreateInfo dbg_ci = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pNext = &dci};
    VkInstance dbg_instance = (VkInstance)&dci; // a stale value: the refused create must null it
    VkResult debug_rc = create_instance(&dbg_ci, NULL, &dbg_instance);
    destroy_instance(instance, NULL);
    char line[512];
    snprintf(line, sizeof line,
             "vulkan functions %d bad %s version %d %u ext %d %u layers %d %u create %d instance %d devices %d %u proc %d %d debug %d %d",
             resolved, bad, version_rc, version, ext_rc, ext_count, layer_rc, layer_count, create_rc, instance != NULL, dev_rc, dev_count,
             known != NULL, unknown == NULL, debug_rc, dbg_instance == NULL);
    return (*env)->NewStringUTF(env, line);
}

// AtlJniTest.cpuProbe (ab2-load): every route app code counts CPUs by, as bionic answers it in this process. sysconf CONF/ONLN = get_nprocs_conf/get_nprocs (bionic sysconf.cpp; those two are API 23, above the fixture's level), which read /sys/devices/system/cpu/{possible,online} (bionic sysinfo.cpp: 1 when the file is missing); affinity = CPU_COUNT of sched_getaffinity; cpuinfo = the `processor` lines of /proc/cpuinfo;
// features = "asimd" when a `Features` line lists asimd (an arm64 kernel's, or QEMU's synthesised one), "sse2" when a `flags` line lists sse2 (x86), else "none". `java` is the caller's Runtime.availableProcessors.
static int cpu_word_in(const char *line, const char *word)
{
    size_t n = strlen(word);
    for (const char *p = strstr(line, word); p != NULL; p = strstr(p + 1, word)) {
        if ((p == line || p[-1] == ' ' || p[-1] == '\t' || p[-1] == ':') && (p[n] == ' ' || p[n] == '\n' || p[n] == '\0'))
            return 1;
    }
    return 0;
}

JNI_FN(jstring, cpuProbe)(JNIEnv *env, jclass cls, jint java)
{
    cpu_set_t set;
    int affinity = sched_getaffinity(0, sizeof set, &set) == 0 ? CPU_COUNT(&set) : -1;
    int processors = 0;
    const char *features = "none";
    FILE *f = fopen("/proc/cpuinfo", "re");
    if (f != NULL) {
        char line[4096];
        while (fgets(line, sizeof line, f) != NULL) {
            if (strncmp(line, "processor", 9) == 0)
                processors++;
            else if (strncmp(line, "Features", 8) == 0 && cpu_word_in(line, "asimd"))
                features = "asimd";
            else if (strncmp(line, "flags", 5) == 0 && cpu_word_in(line, "sse2"))
                features = "sse2";
        }
        fclose(f);
    }
    char out[160];
    snprintf(out, sizeof out, "conf %ld onln %ld affinity %d java %d cpuinfo %d features %s", sysconf(_SC_NPROCESSORS_CONF), sysconf(_SC_NPROCESSORS_ONLN), affinity, (int)java, processors, features);
    return (*env)->NewStringUTF(env, out);
}

// The features word of a whole cpuinfo text, by cpuProbe's rule.
static const char *cpu_features_of(const char *text)
{
    const char *word = "none";
    for (const char *line = text; *line != '\0';) {
        const char *end = strchr(line, '\n');
        size_t n = end != NULL ? (size_t)(end - line) : strlen(line);
        char buf[4096];
        if (n >= sizeof buf)
            n = sizeof buf - 1;
        memcpy(buf, line, n);
        buf[n] = '\0';
        if (strncmp(buf, "Features", 8) == 0 && cpu_word_in(buf, "asimd"))
            word = "asimd";
        else if (strncmp(buf, "flags", 5) == 0 && cpu_word_in(buf, "sse2"))
            word = "sse2";
        line = end != NULL ? end + 1 : line + n;
    }
    return word;
}

// AtlJniTest.cpuinfoView (fid-nbridge): `java` is the caller's whole /proc/cpuinfo as Java read it; this code reads its own (under QEMU: the engine's formatter). "same features W" when the two texts are equal, else
// "differs java J guest G bytes A/B". On a device the bridge's cpuinfo.<isa>.txt is bound over /proc/cpuinfo, so Java and a translated library see one CPU; here atld's guest cpuinfo is.
JNI_FN(jstring, cpuinfoView)(JNIEnv *env, jclass cls, jstring java)
{
    size_t cap = 4096, len = 0;
    char *mine = malloc(cap);
    FILE *f = fopen("/proc/cpuinfo", "re");
    if (mine != NULL && f != NULL) {
        size_t n;
        while ((n = fread(mine + len, 1, cap - len - 1, f)) > 0) {
            len += n;
            if (cap - len - 1 == 0) {
                char *grown = realloc(mine, cap * 2);
                if (grown == NULL)
                    break;
                mine = grown;
                cap *= 2;
            }
        }
    }
    if (f != NULL)
        fclose(f);
    if (mine == NULL)
        return (*env)->NewStringUTF(env, "no memory");
    mine[len] = '\0';
    const char *theirs = (*env)->GetStringUTFChars(env, java, NULL);
    char out[160];
    if (strcmp(theirs, mine) == 0)
        snprintf(out, sizeof out, "same features %s", cpu_features_of(mine));
    else
        snprintf(out, sizeof out, "differs java %s guest %s bytes %zu/%zu", cpu_features_of(theirs), cpu_features_of(mine), strlen(theirs), len);
    (*env)->ReleaseStringUTFChars(env, java, theirs);
    free(mine);
    return (*env)->NewStringUTF(env, out);
}

// AtlJniTest.keyDtorDetach (bridge-keydtor): Android's documented JNI thread pattern (developer.android.com JNI tips "Threads"): a native thread attaches, stores its JNIEnv under a pthread key whose destructor calls DetachCurrentThread, then ends without detaching -- by returning (exit 0) or by pthread_exit (exit 1). The bridge must run the guest's destructor, and run it while the thread can still call the VM.
// Mode 2: the destructor first calls AttachCurrentThread and GetVersion through the env it answers, as a game's exit hook does. thread_local destructors have already run there (bionic pthread_exit: __cxa_thread_finalize before pthread_key_clean_all; glibc alike), so the bridge's guest env must not live in one.
// Answer "ran R rc C attach A": R = destructor runs (1), C = its DetachCurrentThread result (JNI_OK 0), A = the thread's AttachCurrentThread result (0); mode 2 appends " dtor-attach D version V": D = the destructor's AttachCurrentThread result (JNI_OK 0: already attached), V = GetVersion (ART answers JNI_VERSION_1_6 = 0x10006 = 65542). A destructor that never runs answers "ran 0 rc -100"; the thread is then left attached, which ends nothing (attachedExit below).
static JavaVM *kd_vm;
static pthread_key_t kd_key;
static int kd_mode;
static volatile int kd_ran, kd_rc = -100, kd_attach = -100, kd_dtor_attach = -100, kd_version = -100;

static void kd_dtor(void *value)
{
    kd_ran++;
    if (kd_mode == 2) {
        JNIEnv *env = NULL;
        kd_dtor_attach = (*kd_vm)->AttachCurrentThread(kd_vm, &env, NULL);
        if (kd_dtor_attach == JNI_OK)
            kd_version = (*env)->GetVersion(env);
    }
    kd_rc = (*kd_vm)->DetachCurrentThread(kd_vm);
}

static void *kd_thread(void *arg)
{
    JNIEnv *env = NULL;
    kd_attach = (*kd_vm)->AttachCurrentThread(kd_vm, &env, NULL);
    pthread_setspecific(kd_key, env);
    if (kd_mode == 1)
        pthread_exit(NULL);
    return NULL;
}

// mode: 0 return, 1 pthread_exit, 2 return with a destructor that attaches (above)
JNI_FN(jstring, keyDtorDetach)(JNIEnv *env, jclass cls, jint mode)
{
    char out[96];
    pthread_t t;
    (*env)->GetJavaVM(env, &kd_vm);
    kd_mode = mode;
    kd_ran = 0;
    kd_rc = kd_attach = kd_dtor_attach = kd_version = -100;
    if (pthread_key_create(&kd_key, kd_dtor) != 0 || pthread_create(&t, NULL, kd_thread, NULL) != 0)
        return (*env)->NewStringUTF(env, "setup failed");
    pthread_join(t, NULL);
    pthread_key_delete(kd_key);
    int n = snprintf(out, sizeof out, "ran %d rc %d attach %d", kd_ran, kd_rc, kd_attach);
    if (mode == 2)
        snprintf(out + n, sizeof out - n, " dtor-attach %d version %d", kd_dtor_attach, kd_version);
    return (*env)->NewStringUTF(env, out);
}

// AtlJniTest.attachedExit: a native thread attaches under the name AE_NAME and returns without DetachCurrentThread, with no destructor that would do it. On a device that ends nothing: a bionic ART never sets the key whose destructor would abort (thread.cc Thread::Init), and the dead thread stays in ART's thread list.
// Then the process sends itself SIGQUIT (ART's SignalCatcher dumps every thread, the dead one included) and SIGUSR1 (its GC). The catcher takes them one after the other, SIGQUIT first (the kernel hands out the lowest number), so with neither pending the dump is over. app.rs reads the dump in the log.
// Answer "attach A dumped D": A = AttachCurrentThread's result (JNI_OK 0), D = 1 when both signals were taken within AE_LIMIT_MS.
#define AE_NAME "atl-left-attached"
// below libunwindstack's 10 s wait per thread that does not answer its signal, above a dump under load (50 threads: 0.32 s)
#define AE_LIMIT_MS 8000
static JavaVM *ae_vm;
static volatile int ae_attach = -100;

static void *ae_thread(void *arg)
{
    JNIEnv *env = NULL;
    JavaVMAttachArgs args = {JNI_VERSION_1_6, AE_NAME, NULL};
    ae_attach = (*ae_vm)->AttachCurrentThread(ae_vm, &env, &args);
    return NULL;
}

// The process-directed pending signals, /proc/self/status ShdPnd (bit n - 1 = signal n); all ones when unreadable.
static unsigned long long ae_pending(void)
{
    unsigned long long pending = ~0ULL;
    char line[128];
    FILE *f = fopen("/proc/self/status", "re");
    if (f == NULL)
        return pending;
    while (fgets(line, sizeof line, f) != NULL)
        if (sscanf(line, "ShdPnd: %llx", &pending) == 1)
            break;
    fclose(f);
    return pending;
}

JNI_FN(jstring, attachedExitNative)(JNIEnv *env, jclass cls)
{
    char out[64];
    pthread_t t;
    (*env)->GetJavaVM(env, &ae_vm);
    if (pthread_create(&t, NULL, ae_thread, NULL) != 0 || pthread_join(t, NULL) != 0)
        return (*env)->NewStringUTF(env, "setup failed");
    kill(getpid(), SIGQUIT);
    kill(getpid(), SIGUSR1);
    const unsigned long long both = 1ULL << (SIGQUIT - 1) | 1ULL << (SIGUSR1 - 1);
    int waited = 0;
    while ((ae_pending() & both) != 0 && waited < AE_LIMIT_MS) {
        usleep(10 * 1000);
        waited += 10;
    }
    snprintf(out, sizeof out, "attach %d dumped %d", ae_attach, waited < AE_LIMIT_MS);
    return (*env)->NewStringUTF(env, out);
}

// AtlJniTest.resolverProbe (net-bp, engine/netdb.rs): the libc resolver family through the bridge, every answer read in bionic's layout and values. Fields: numeric 1 (AF_INET 127.0.0.1:80, one node, no canonical name); passive 1 (AI_PASSIVE null host, 0.0.0.0:8080); service = EAI_SERVICE (9); numerichost = EAI_NONAME (8, AI_NUMERICHOST on a name); text 1 (gai_strerror of EAI_NODATA and EAI_NONAME is bionic's); loop 1000 (1000 numeric lookups, each read back and freed); list ok (AF_UNSPEC passive list walked and freed, its length host-dependent, not printed); herr 1 (h_errno set to 77, then a failed gethostbyname of the unresolvable name leaves HOST_NOT_FOUND or TRY_AGAIN in it; a name that resolves here reads 0, so a DNS that answers every name fails this field). The getaddrinfo answer for the unresolvable name is logged, not gated: its code depends on the sandbox network.
static int rp_numeric(void)
{
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo("127.0.0.1", "80", &hints, &res) != 0 || res == NULL)
        return 0;
    const struct sockaddr_in *sin = (const struct sockaddr_in *)res->ai_addr;
    int ok = res->ai_family == AF_INET && res->ai_socktype == SOCK_STREAM && res->ai_addrlen == sizeof(struct sockaddr_in) && sin != NULL && sin->sin_family == AF_INET && sin->sin_port == htons(80) && sin->sin_addr.s_addr == htonl(INADDR_LOOPBACK) && res->ai_next == NULL && res->ai_canonname == NULL;
    freeaddrinfo(res);
    return ok;
}

static int rp_passive(void)
{
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_flags = AI_PASSIVE;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(NULL, "8080", &hints, &res) != 0 || res == NULL)
        return 0;
    const struct sockaddr_in *sin = (const struct sockaddr_in *)res->ai_addr;
    int ok = sin->sin_addr.s_addr == htonl(INADDR_ANY) && sin->sin_port == htons(8080);
    freeaddrinfo(res);
    return ok;
}

static int rp_service(void)
{
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int rc = getaddrinfo("127.0.0.1", "nosuchservice", &hints, &res);
    if (rc == 0)
        freeaddrinfo(res);
    return rc;
}

static int rp_numerichost(void)
{
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_flags = AI_NUMERICHOST;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int rc = getaddrinfo("nonexistent.invalid", "80", &hints, &res);
    if (rc == 0)
        freeaddrinfo(res);
    return rc;
}

static int rp_text(void)
{
    return strcmp(gai_strerror(EAI_NODATA), "No address associated with hostname") == 0 && strcmp(gai_strerror(EAI_NONAME), "hostname nor servname provided, or not known") == 0;
}

static int rp_loop(void)
{
    for (int i = 0; i < 1000; i++) {
        struct addrinfo hints = {0}, *res = NULL;
        hints.ai_family = AF_INET;
        hints.ai_socktype = SOCK_STREAM;
        if (getaddrinfo("127.0.0.1", "80", &hints, &res) != 0 || res == NULL)
            return 0;
        int ok = ((const struct sockaddr_in *)res->ai_addr)->sin_port == htons(80);
        freeaddrinfo(res);
        if (!ok)
            return 0;
    }
    return 1000;
}

static int rp_list(void)
{
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_flags = AI_PASSIVE;
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(NULL, "80", &hints, &res) != 0 || res == NULL)
        return 0;
    int ok = 1, n = 0;
    for (struct addrinfo *a = res; a != NULL; a = a->ai_next) {
        n++;
        if (a->ai_addr == NULL || (a->ai_family != AF_INET && a->ai_family != AF_INET6))
            ok = 0;
        else if (a->ai_family == AF_INET && ((const struct sockaddr_in *)a->ai_addr)->sin_port != htons(80))
            ok = 0;
    }
    freeaddrinfo(res);
    return ok && n > 0;
}

// net-bp (build.rs `GLIBC` `__get_h_errno`): the guest's h_errno is the slot the host's gethostbyname sets. 77 is a sentinel no lookup writes, so 1 or 2 is the failed lookup's own value.
static int rp_herrno(void)
{
    h_errno = 77;
    struct hostent *he = gethostbyname("nonexistent.invalid");
    __android_log_print(ANDROID_LOG_INFO, "atl-resolver", "gethostbyname %s h_errno=%d", he == NULL ? "failed" : "answered", h_errno);
    return he == NULL && (h_errno == HOST_NOT_FOUND || h_errno == TRY_AGAIN);
}

static void rp_unresolved(void)
{
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int rc = getaddrinfo("nonexistent.invalid", "80", &hints, &res);
    __android_log_print(ANDROID_LOG_INFO, "atl-resolver", "unresolved rc=%d text=%s", rc, rc != 0 ? gai_strerror(rc) : "(success)");
    if (rc == 0)
        freeaddrinfo(res);
}

JNI_FN(jstring, resolverProbe)(JNIEnv *env, jclass cls)
{
    char line[256];
    rp_unresolved();
    snprintf(line, sizeof line, "numeric %d passive %d service %d numerichost %d text %d loop %d list %s herr %d",
             rp_numeric(), rp_passive(), rp_service(), rp_numerichost(), rp_text(), rp_loop(), rp_list() ? "ok" : "fail", rp_herrno());
    return (*env)->NewStringUTF(env, line);
}
