// SPDX-License-Identifier: AGPL-3.0-or-later
package atl.bridge1.testlib;

import android.content.res.AssetManager;
import android.graphics.Bitmap;
import javax.microedition.khronos.egl.EGL10;
import javax.microedition.khronos.egl.EGLConfig;
import javax.microedition.khronos.egl.EGLContext;
import javax.microedition.khronos.egl.EGLDisplay;
import javax.microedition.khronos.egl.EGLSurface;

/**
 * Java side of the bridge-1 fixture. Native code: libatl-jni-test.so (xtask-harness/testdata/jni-test, built by xtask-harness/src/jni_fixture.rs), packaged into the M2 test APK's lib/x86_64/; the M2 app does not load it until bridge 1 can.
 * A failed load must surface as UnsatisfiedLinkError naming the library; a crash is a failed gate.
 * Expected: errnoRoundTrip 2 (ENOENT), tlsCounter 1 then 2, 3 after threadSum, 1 on a fresh thread, threadSum(100) 5050, greet("bridge1") "hello, bridge1", callJavaAdd(2, 3) 5, cppThrowCatch 1, dlopenSibling 42, registeredAnswer 7, sigsegvRecover 1, then nullFieldRead "caught".
 */
public final class AtlJniTest {
    static {
        System.loadLibrary("atl-jni-test");
    }

    private AtlJniTest() {}

    /** JNI down-call target; native callJavaAdd() reaches it via GetStaticMethodID. */
    public static int javaAdd(int a, int b) {
        return a + b;
    }

    /** open() of a missing path; returns errno. */
    public static native int errnoRoundTrip();

    /** __thread counter; returns this thread's post-increment value. */
    public static native int tlsCounter();

    /** pthread worker sums 1..n in its own thread; returns the sum. */
    public static native int threadSum(int n);

    /** JNI up-call: NewStringUTF of "hello, " + name. name must be non-null. */
    public static native String greet(String name);

    /** JNI down-call: javaAdd(a, b) via CallStaticIntMethod. */
    public static native int callJavaAdd(int a, int b);

    /** C++ throw/catch of std::runtime_error through libc++. */
    public static native int cppThrowCatch();

    /** dlopen(name) from this library's namespace: "ok", or "null errno <errno> <dlerror>" (LN3 rows 1-2). */
    public static native String nsDlopen(String name);

    /** dlopen("libatl-jni-sibling.so") + dlsym + call. */
    public static native int dlopenSibling();

    /** __android_log_print(WARN, "AtlJniGuest", "guest liblog 42") through the guest's liblog; 1 = liblog's return. */
    public static native int guestLog();

    /** APerformanceHint_getManager, preferred update rate, and session creation through the app's NDK library. */
    public static native String performanceHint(long targetNanos);

    /** Guest callbacks of __system_property_read_callback / __system_property_foreach run on the caller's guest thread: 11 (atl_jni_test.c). */
    public static native int propCallbacks();

    /** The first config eglChooseConfig lists for RGB 8 minimum on pbuffer surfaces: `r=<r> g=<g> b=<b> a=<a> visual=<EGL_NATIVE_VISUAL_ID>` (atl_jni_test.c firstConfig; app.rs judges the visual). */
    public static native String firstConfig();

    /** GLES2 through the GL proxies: pixels equal to the scene (4096 = all of a 64x64 pbuffer), -1 on an EGL or GL error (atl_jni_test.c). */
    public static native int glesPbuffer();

    /** After glesPbuffer: 1 when /proc/self/maps names libEGL_atl.so, 0 when not, -1 when unreadable (atl_jni_test.c). */
    public static native int driverMapped();

    /** The ES1 context the es1 natives draw on: an EGL10 pbuffer and context made by es1Begin on the calling thread, as GLSurfaceView makes them for Happy Jump (plan gs3 S3). */
    private static EGL10 egl;
    private static EGLDisplay dpy;
    private static EGLSurface surf;
    private static EGLContext ctx;

    /** The scene's surface (es1-scene.toml [surface]); es1_scene.inc carries the same size. */
    private static final int ES1_SIZE = 64;

    /** Makes an ES1 context current on this thread; false when EGL refuses. */
    public static boolean es1Begin() {
        egl = (EGL10) EGLContext.getEGL();
        dpy = egl.eglGetDisplay(EGL10.EGL_DEFAULT_DISPLAY);
        if (dpy == EGL10.EGL_NO_DISPLAY || !egl.eglInitialize(dpy, new int[2])) {
            return false;
        }
        // EGL_RENDERABLE_TYPE 0x0001 is EGL_OPENGL_ES_BIT (ES1); no EGL_CONTEXT_CLIENT_VERSION attribute, so the context is ES1
        int[] cfgAttr = {
            EGL10.EGL_SURFACE_TYPE, EGL10.EGL_PBUFFER_BIT,
            EGL10.EGL_RENDERABLE_TYPE, 0x0001,
            EGL10.EGL_RED_SIZE, 8, EGL10.EGL_GREEN_SIZE, 8, EGL10.EGL_BLUE_SIZE, 8, EGL10.EGL_ALPHA_SIZE, 8,
            EGL10.EGL_NONE,
        };
        EGLConfig cfg = exact8888(egl, dpy, cfgAttr);
        if (cfg == null) {
            return false;
        }
        surf = egl.eglCreatePbufferSurface(dpy, cfg, new int[] {
            EGL10.EGL_WIDTH, ES1_SIZE, EGL10.EGL_HEIGHT, ES1_SIZE, EGL10.EGL_NONE,
        });
        ctx = egl.eglCreateContext(dpy, cfg, EGL10.EGL_NO_CONTEXT, new int[] { EGL10.EGL_NONE });
        return surf != EGL10.EGL_NO_SURFACE && ctx != EGL10.EGL_NO_CONTEXT
                && egl.eglMakeCurrent(dpy, surf, surf, ctx);
    }

    /** GLSurfaceView's ComponentSizeChooser: the first listed config with RGBA exactly 8 each (EGL's *_SIZE attributes are minimums); null when none. */
    private static EGLConfig exact8888(EGL10 egl, EGLDisplay dpy, int[] attr) {
        EGLConfig[] all = new EGLConfig[64];
        int[] n = new int[1];
        if (!egl.eglChooseConfig(dpy, attr, all, all.length, n)) {
            return null;
        }
        int[] v = new int[1];
        for (int i = 0; i < Math.min(n[0], all.length); i++) {
            boolean exact = true;
            for (int size : new int[] { EGL10.EGL_RED_SIZE, EGL10.EGL_GREEN_SIZE, EGL10.EGL_BLUE_SIZE, EGL10.EGL_ALPHA_SIZE }) {
                exact &= egl.eglGetConfigAttrib(dpy, all[i], size, v) && v[0] == 8;
            }
            if (exact) {
                return all[i];
            }
        }
        return null;
    }

    /** Releases es1Begin's context and pbuffer; "true" when EGL released both, else each call's result + eglGetError() right after it (names the failing call in the gate's FAIL line). */
    public static String es1End() {
        if (egl == null) {
            return "no egl (es1Begin did not run)";
        }
        boolean mc = egl.eglMakeCurrent(dpy, EGL10.EGL_NO_SURFACE, EGL10.EGL_NO_SURFACE, EGL10.EGL_NO_CONTEXT);
        int mcErr = egl.eglGetError();
        boolean dc = egl.eglDestroyContext(dpy, ctx);
        int dcErr = egl.eglGetError();
        boolean ds = egl.eglDestroySurface(dpy, surf);
        int dsErr = egl.eglGetError();
        if (mc && dc && ds) {
            return "true";
        }
        return String.format("makeCurrent=%b 0x%x destroyContext=%b 0x%x destroySurface=%b 0x%x", mc, mcErr, dc, dcErr, ds, dsErr);
    }

    /** GL_VERSION of the current context starts "OpenGL ES-CM 1." or "OpenGL ES 1.1" (ANGLE): 1 when so, 0 when not, 0 with no current context (atl_jni_es1.c). */
    public static native int es1Version();

    /** After es1Begin: 1 when /proc/self/maps names ANGLE's libGLESv2_angle.so, 0 when not, -1 when unreadable (atl_jni_es1.c). */
    public static native int es1Driver();

    /** The scene (es1-scene.toml, through es1_scene.inc) on the current context: 1 when no GL error came back. Its rows are logged as `row <y> <hex>`, and app.rs judges them (atl_jni_es1.c). */
    public static native int es1Pixels();

    /** C3 asset probe over libandroid's AAsset API: one line of streamed SHA-256s, a seek's tail, getBuffer and a missing name (atl_jni_test.c assetProbe, app.rs BRIDGE1_CALLS). */
    public static native String assetProbe(AssetManager assets);

    /** C3 bitmap probe over libjnigraphics' AndroidBitmap: info and the locked pixel bytes, one line (atl_jni_test.c bitmapProbe). */
    public static native String bitmapProbe(Bitmap bitmap);

    /** tr-first blockers 2-3: ANativeWindow_fromSurface / getWidth / getHeight / getFormat of `surface`, one line (atl_jni_test.c windowProbe). */
    public static native String windowProbe(android.view.Surface surface);

    /** G6b: 1 when the library's DT_NEEDED libmediandk.so proxy loaded and AMediaFormat_new resolved (atl_jni_test.c mediandkLinked). */
    public static native int mediandkLinked();

    /** libmediandk's callbacks: a guest AMediaDataSource extracted (ReadAt by stores and by pread, two threads), setOnFrameRenderedCallback, the AImageReader listeners (atl_jni_test.c mediaProbe). */
    public static native String mediaProbe();

    /** aaudio-guest-route: an AAudio output stream with a data callback, opened through dlopen("libaaudio.so") as Unity FMOD does (atl_jni_test.c aaudioProbe). */
    public static native String aaudioProbe();

    /** aaudio-guest-route: the same stream in Angry Birds 2's FMOD shape, float at 24000 Hz (atl_jni_test.c aaudioFloatProbe). */
    public static native String aaudioFloatProbe();

    /** libOpenMAXAL.so by name: every NDK symbol, the engine-interface queries and xaCreateEngine's answer (atl_jni_test.c openmaxalProbe). */
    public static native String openmaxalProbe();

    /** libvulkan.so by dlopen: every symbol of libvulkan.map.txt, then the stub HAL's first answers (atl_jni_test.c vulkanProbe). */
    public static native String vulkanProbe();

    /** ab2-load: the CPU count by every native route plus the caller's Runtime.availableProcessors, and the /proc/cpuinfo features word (atl_jni_test.c cpuProbe). */
    public static native String cpuProbe(int java);

    /** fid-nbridge: the caller's whole /proc/cpuinfo against the one native code reads (atl_jni_test.c cpuinfoView). */
    public static native String cpuinfoView(String java);

    /** bridge-keydtor: a native thread that attaches and detaches only from a pthread key destructor, ending by return (0) or pthread_exit (1), or by return with a destructor that attaches first (2) (atl_jni_test.c keyDtorDetach). */
    public static native String keyDtorDetach(int mode);

    /** A native thread hands a null String from {@link #nullName} and {@link #nullField} to GetStringUTFChars (atl_jni_test.c nullString). */
    public static native String nullString();

    static String nullName() {
        return null;
    }

    static String nullField;

    /** A native thread that ends while attached, then a thread dump (atl_jni_test.c attachedExit). */
    private static native String attachedExitNative();

    /** attachedExitNative, then a blocking GC, which suspends every thread and visits the dead one's roots; `listed` counts the thread among Thread.getAllStackTraces, where a device keeps it too. */
    public static String attachedExit() {
        String v = attachedExitNative();
        System.gc();
        int listed = 0;
        for (Thread t : Thread.getAllStackTraces().keySet()) {
            if (t.getName().equals("atl-left-attached")) {
                listed++;
            }
        }
        return v + " listed " + listed;
    }

    /** net-bp: the libc resolver family through the bridge, one line of checks (atl_jni_test.c resolverProbe). */
    public static native String resolverProbe();

    /** tr-first blocker 5: a guest ALooper callback called by the host during ALooper_pollOnce on this thread (atl_jni_test.c looperNow). Main thread. */
    public static native String looperNow();

    /** tr-first blocker 5: registers a guest callback on the main looper from this thread and readies its fd (atl_jni_test.c looperArm). */
    public static native String looperArm();

    /** tr-first blocker 5: what the main Looper's later call of looperArm's callback recorded (atl_jni_test.c looperLater). Main thread. */
    public static native String looperLater();

    /** candy-crush-next-blockers: guest AChoreographer_postVsyncCallback re-posted for 8 frames on this thread's Looper, frame data read through the accessors; displayNs = the display's vsync period (atl_jni_test.c vsyncFrames). Main thread. */
    public static native String vsyncFrames(int displayNs);

    // JNI objects rows (P5): each wrapper answers one line, its natives in atl_jni_test.c; app.rs BRIDGE1_CALLS holds the expected lines.

    private static native String stringCharsNative(String ascii, String wide);

    /** Strings: an ASCII (compressed) one and a non-ASCII one built at run time. */
    public static String stringChars() {
        String wide = new StringBuilder().append('é').append('中').toString();
        return stringCharsNative("bridge1", wide);
    }

    private static native String arrayElementsNative(int[] ints, double[] doubles, byte[] bytes);

    /** Arrays: the native line, then what Java sees after it. */
    public static String arrayElements() {
        int[] ints = {1, 2, 3};
        double[] doubles = {0.5};
        byte[] bytes = {0, 0, 0, 1};
        String s = arrayElementsNative(ints, doubles, bytes);
        return s + " java " + ints[0] + " " + ints[1] + " " + ints[2] + " " + doubles[0] + " " + java.util.Arrays.toString(bytes);
    }

    private static native java.nio.ByteBuffer newDirectNative();

    private static native String directInfoNative(java.nio.ByteBuffer mine, java.nio.ByteBuffer java);

    /** Direct buffers both ways: one over guest memory read from Java, one allocateDirect'ed written natively. */
    public static String directBuffer() {
        java.nio.ByteBuffer mine = newDirectNative();
        java.nio.ByteBuffer heap = java.nio.ByteBuffer.allocateDirect(16);
        String s = directInfoNative(mine, heap);
        return s + " get " + mine.get(7) + " " + heap.get(0);
    }

    private static native String wideArgsNative(int a, long b, int c, double d, long e, float f);

    private static native long wideLongNative(long x);

    private static native double wideDoubleNative(double x, float y);

    private static native String wideCallsNative();

    /** wideCallsNative's target: a + (long) (b * 10) + c. */
    public static long mixLong(long a, double b, int c) {
        return a + (long) (b * 10) + c;
    }

    /** jlong / jdouble native parameters and results. */
    public static String wideArgs() {
        return "args " + wideArgsNative(1, 0x100000002L, 3, 2.5, -5L, 1.25f) + " long " + wideLongNative(0x100000002L)
                + " double " + wideDoubleNative(2.5, 1.25f) + " " + wideCallsNative();
    }

    private static native void exceptionsNative();

    /** The exception exceptionsNative leaves pending. */
    public static String exceptions() {
        try {
            exceptionsNative();
            return "no throw";
        } catch (IllegalStateException e) {
            return "caught " + e.getMessage();
        }
    }

    private static native String monitorsNative(Object o);

    /** monitorsNative's view of Java's lock state. */
    public static boolean holds(Object o) {
        return Thread.holdsLock(o);
    }

    public static String monitors() {
        return monitorsNative(new Object());
    }

    private static native String jniRefsNative(Object o);

    /** jniRefsNative's `...A` target. */
    public static String join(String s, long n, Object o) {
        return s + n + o;
    }

    public static String jniRefs() {
        return jniRefsNative("obj");
    }

    /** A guest pthread's AttachCurrentThread / up-call / DetachCurrentThread. */
    public static native String guestThreadAttach();

    /** Bound by RegisterNatives in JNI_OnLoad. */
    public static native int registeredAnswer();

    /** Guest SIGSEGV handler + siglongjmp; leaves the handler installed. */
    public static native int sigsegvRecover();

    private static final class Box {
        int v;
    }

    /** Not final: javac cannot fold the null away. */
    private static Box nullBox;

    /** Calls that make readV hot enough for the JIT, whose code checks null implicitly; the interpreter checks explicitly (no signal). */
    private static final int WARM_CALLS = 2_000_000;

    private static int readV(Box b) {
        return b.v;
    }

    /** Up-call target once JIT-compiled: its allocation goes through an entrypoint compiled code finds via %gs (ART's Thread* on x86_64). */
    public static int jitWork(int k) {
        return new int[k + 1].length + k;
    }

    /** Calls jitWork(i &amp; 7) `calls` times through JNI CallStaticIntMethod from guest code; returns the sum. */
    private static native long jitUpCallNative(int calls);

    /** Up-calls jitUpCall makes: UP_CALLS / 8 rounds of sum(2k + 1, k = 0..7) = 64 -> 8_000_000. */
    private static final int UP_CALLS = 1_000_000;

    /** JNI up-calls into JIT-compiled Java: jitWork warmed like readV, then reached from guest code. */
    public static long jitUpCall() {
        int s = 0;
        for (int i = 0; i < WARM_CALLS; i++) {
            s += jitWork(i & 7);
        }
        return s == 0 ? -1 : jitUpCallNative(UP_CALLS);
    }

    /** A field read through null in JIT code: ART's implicit null check (a SIGSEGV its fault handler turns into an NPE) must still win over the guest handler sigsegvRecover left. */
    public static String nullFieldRead() {
        Box live = new Box();
        int s = 0;
        for (int i = 0; i < WARM_CALLS; i++) {
            s += readV(live);
        }
        try {
            return "read " + (s + readV(nullBox));
        } catch (NullPointerException e) {
            return "caught";
        }
    }
}
