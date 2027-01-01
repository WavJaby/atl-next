// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Activity;
import android.content.Intent;
import android.content.res.AssetFileDescriptor;
import android.graphics.Bitmap;
import android.graphics.Paint;
import android.graphics.Typeface;
import android.media.AudioManager;
import android.media.MediaExtractor;
import android.media.MediaMetadataRetriever;
import android.media.MediaPlayer;
import android.media.SoundPool;
import android.os.Bundle;
import android.util.Log;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.security.KeyStore;
import java.security.cert.X509Certificate;
import java.util.concurrent.atomic.AtomicReference;
import javax.net.ssl.TrustManager;
import javax.net.ssl.TrustManagerFactory;
import javax.net.ssl.X509TrustManager;

/**
 * The M2 gate: `xtask test app` (xtask-harness/src/app.rs MARKER) waits for the onCreate line; two lines before it are checked too.
 * CA line (app.rs CACERTS): the default TrustManagerFactory trusts a distro root.
 * Fonts line (app.rs FONTS): the default and monospace typefaces' advance of one text, which the gate compares with the pinned fonts' hmtx tables.
 * Bridge-1 line (app.rs BRIDGE1): the fixture is loaded (AtlJniTest's static initialiser) through the NativeBridge core into its guest; a failed load logs ART's UnsatisfiedLinkError, which carries the core's reason.
 * SoundPool line (app.rs SOUNDPOOL): `new SoundPool` (the legacy 3-arg path HJ takes) loads libsoundpool.so and constructs, or logs what it threw.
 * MediaPlayer lines (app.rs MEDIAPLAYER): Happy Jump's GameShared.loadMusic sequence, one line per step.
 * Service lines (app.rs SERVICE_LINES): connectivity = the host's default network as the `connectivity` service reports it, queried and through registerDefaultNetworkCallback; permission = PackageManager.checkPermission through `permissionmgr`; else `absent` / what it threw.
 * Features line (app.rs FEATURES): system features through PackageManager against this process's own GL.
 * media.player line (app.rs MEDIA_PLAYER_SERVICE): setDataSource(fd) reaches the served service and returns.
 * WAV lines (app.rs MEDIA_WAV): a valid WAV is prepared, started, sought and reset per round, by fd and by path; the served extractor must sniff it.
 * Reset lines (app.rs MEDIA_RESET): reset with a seek pending, each within a bound; a reset that never returns is named.
 * result lines (app.rs RESULT): after the marker, Main starts ResultChild for request 7; its result comes back in onActivityResult, and the singleTop self-start from it cancels request 9 before its new intent.
 * sdkext line (app.rs ASYNC_LINES `sdkext`): SdkExtensions.getExtensionVersion for R and for AD_SERVICES, the values bp2ninja's sdkext.go derives for build.prop.
 * display line (app.rs LOG_LINES `display`): Display's app vsync offset and presentation deadline less the period of its refresh rate (SurfaceFlinger: period - sfVsyncOffset + 1 ms).
 * timezone line (app.rs ASYNC_LINES `timezone`): TimeZone.getDefault()'s id and raw offset, from persist.sys.timezone (the host zone, RuntimeInit.java:252).
 */
public class Main extends Activity {
    /** A root every supported distro bundle carries (Let's Encrypt's). */
    private static final String ROOT = "CN=ISRG Root X1";
    /** The G6a authenticator's account type (res/xml/authenticator.xml): synthetic and local (M80). */
    private static final String AUTH_TYPE = "org.atl.fixture.account";
    /** G6c's non-custom authenticator type (Auth$Tokens). */
    private static final String TOKENS_TYPE = "org.atl.fixture.tokens";
    /** The account the fixture adds (app.rs ACCOUNT rows), its password and one user-data key; synthetic and local (M80). */
    private static final String ACCOUNT_NAME = "atl";
    private static final String ACCOUNT_PASSWORD = "atl-pw";
    private static final String USER_DATA_KEY = "atl.key";
    private static final String USER_DATA_VALUE = "atl-v1";
    /** The token type and token stored for ACCOUNT_NAME at the end of the first run; the account client invalidates it in run B (invalidateAuthToken has no caller check), the next run finds it gone. */
    private static final String INVALIDATE_TOKEN_TYPE = "atl.inv";
    private static final String INVALIDATE_TOKEN = "atl-inv-token";
    /** The package that is made visible to the account (the client fixture, testdata/account-client). */
    private static final String CLIENT_PACKAGE = "com.example.atlclient";
    /** The hidden copy of the client (app.rs HIDDEN_PACKAGE) and the account added with a visibility map: visible to the hidden copy, not to the client. */
    private static final String HIDDEN_PACKAGE = "com.example.atlhidden";
    private static final String MAPPED_NAME = "atl-map";
    /** AccountManager.VISIBILITY_VISIBLE / _NOT_VISIBLE / _USER_MANAGED_NOT_VISIBLE as the Integers a visibility Map holds. */
    private static final Integer VISIBLE = android.accounts.AccountManager.VISIBILITY_VISIBLE;
    private static final Integer NOT_VISIBLE = android.accounts.AccountManager.VISIBILITY_NOT_VISIBLE;
    private static final Integer USER_MANAGED_NOT_VISIBLE = android.accounts.AccountManager.VISIBILITY_USER_MANAGED_NOT_VISIBLE;
    /** The result round trip's request codes (app.rs RESULT): the child's, and the singleTop self-start's, which is cancelled. */
    private static final int REQUEST_CHILD = 7;
    private static final int REQUEST_SELF = 9;
    /**
     * AOSP's Build.HW_TIMEOUT_MULTIPLIER (Build.java:1744-1745, `ro.hw_timeout_multiplier`, default 1), what AOSP's tests multiply their waits by; the property atld and the gate's judge scale by.
     * The field is @hide and not in the SDK this compiles against, so read as it reads it, by reflection. A read that fails ends the app: never a silent x1.
     */
    static final int HW_TIMEOUT_MULTIPLIER = hwTimeoutMultiplier();

    private static int hwTimeoutMultiplier() {
        try {
            return (Integer) Class.forName("android.os.SystemProperties").getMethod("getInt", String.class, int.class).invoke(null, "ro.hw_timeout_multiplier", 1);
        } catch (ReflectiveOperationException e) {
            throw new AssertionError(e);
        }
    }

    /**
     * The priority line (app.rs PRIORITY): on a fresh thread, as Firebase's executor and ART's HandlerThread do, Process.setThreadPriority to LOWEST, to BACKGROUND, back to the start value, then FOREGROUND;
     * `start=<n> lowest=<ok|throwable>/<nice after> background=<ok|throwable>/<nice after> restore=... foreground=... java1=<nice> java10=<nice> jit=<nice>`, each nice read back with Process.getThreadPriority.
     * java1 / java10: a fresh thread's Thread.setPriority(1) / (10), through ART's palette (AOSP's table: 19 / -8); jit: the nice of the JIT pool's thread (9; 10 below H = 20).
     */
    private static String priority() {
        final StringBuilder out = new StringBuilder();
        Thread t = new Thread(new Runnable() { @Override public void run() {
            int tid = android.os.Process.myTid();
            int start = android.os.Process.getThreadPriority(tid);
            out.append("start=").append(start);
            int[] asks = {android.os.Process.THREAD_PRIORITY_LOWEST, android.os.Process.THREAD_PRIORITY_BACKGROUND, start, android.os.Process.THREAD_PRIORITY_FOREGROUND};
            String[] names = {"lowest", "background", "restore", "foreground"};
            for (int i = 0; i < asks.length; i++) {
                String r;
                try {
                    android.os.Process.setThreadPriority(asks[i]);
                    r = "ok";
                } catch (Throwable e) {
                    r = e.getClass().getSimpleName();
                }
                out.append(' ').append(names[i]).append('=').append(r).append('/').append(android.os.Process.getThreadPriority(tid));
            }
        } });
        t.start();
        try {
            t.join();
        } catch (InterruptedException e) {
            return "interrupted";
        }
        // Thread.setPriority, the Java scale through ART's palette (AOSP's table), and the JIT pool's thread, found by its name
        out.append(" java1=").append(javaNice(1)).append(" java10=").append(javaNice(10)).append(" jit=").append(jitNice());
        return out.toString();
    }

    /** The nice a fresh thread reads back after Thread.setPriority(p), as Process.getThreadPriority reports it. */
    private static String javaNice(final int p) {
        final int[] nice = new int[1];
        Thread t = new Thread(new Runnable() { @Override public void run() {
            Thread.currentThread().setPriority(p);
            nice[0] = android.os.Process.getThreadPriority(android.os.Process.myTid());
        } });
        t.start();
        try {
            t.join();
        } catch (InterruptedException e) {
            return "interrupted";
        }
        return String.valueOf(nice[0]);
    }

    /** The nice of the thread named "Jit thread pool" (comm, cut at 15 bytes), or "none" when no such thread exists. */
    private static String jitNice() {
        java.io.File[] tasks = new java.io.File("/proc/self/task").listFiles();
        if (tasks == null) {
            return "none";
        }
        for (java.io.File task : tasks) {
            try (java.io.BufferedReader comm = new java.io.BufferedReader(new java.io.FileReader(new java.io.File(task, "comm")))) {
                if ("Jit thread pool".equals(comm.readLine())) {
                    return String.valueOf(android.os.Process.getThreadPriority(Integer.parseInt(task.getName())));
                }
            } catch (java.io.IOException | NumberFormatException e) {
                // a thread that ended meanwhile
            }
        }
        return "none";
    }

    /**
     * CTS's default-UA pattern (cts WebSettingsTest.checkUserAgentStringHelper, CDD 3.4.1/C-1-3), with find() as CTS uses it. Release non-REL builds: CTS is lenient, `[^;]+`.
     */
    private static boolean ctsUserAgent(String ua) {
        String release = "REL".equals(android.os.Build.VERSION.CODENAME) ? java.util.regex.Pattern.quote(android.os.Build.VERSION.RELEASE) : "[^;]+";
        String p = java.util.regex.Pattern.quote("Mozilla/5.0 (Linux; Android ") + release + ";"
                + "( " + java.util.regex.Pattern.quote(android.os.Build.MODEL) + ")?"
                + "( Build/" + java.util.regex.Pattern.quote(android.os.Build.ID) + ")?"
                + "((?<=;)|(?<!;);)"
                + java.util.regex.Pattern.quote(" wv) ")
                + "AppleWebKit/\\d+\\.\\d+ "
                + java.util.regex.Pattern.quote("(KHTML, like Gecko) Version/4.0 ")
                + "Chrome/\\d+\\.\\d+\\.\\d+\\.\\d+ "
                + "(Mobile )?Safari/\\d+\\.\\d+";
        return java.util.regex.Pattern.compile(p).matcher(ua).find();
    }

    /**
     * The WebView UA line (app.rs WEBVIEW_UA): WebSettings.getDefaultUserAgent, AdMob's first WebView call; `cts=<pattern matched> release=<R>|model=<M>|id=<I> ua=<string>` (ua last: it has spaces),
     * or `threw=` the throwable's class and each cause's, outermost first, joined by `<`, then ` at=` the innermost one's top frame (class.method).
     */
    private String webView() {
        try {
            String ua = android.webkit.WebSettings.getDefaultUserAgent(this);
            return "cts=" + ctsUserAgent(ua) + " release=" + android.os.Build.VERSION.RELEASE + "|model=" + android.os.Build.MODEL + "|id=" + android.os.Build.ID + " ua=" + ua;
        } catch (Throwable e) {
            StringBuilder out = new StringBuilder("threw=");
            Throwable last = e;
            for (Throwable t = e; t != null; t = t.getCause()) {
                if (t != e) out.append('<');
                out.append(t.getClass().getName());
                last = t;
            }
            StackTraceElement[] frames = last.getStackTrace();
            if (frames.length > 0) out.append(" at=").append(frames[0].getClassName()).append('.').append(frames[0].getMethodName());
            return out.toString();
        }
    }

    /** The JS bridge object of webViewPage: two annotated methods and one a page must not reach (no @JavascriptInterface). */
    public static final class Bridge {
        @android.webkit.JavascriptInterface
        public int add(int a, int b) { return a + b; }

        @android.webkit.JavascriptInterface
        public String echo(String s) { return s + "!"; }

        public String hidden() { return "reached"; }
    }

    /** The page webViewPage loads; its title reaches onReceivedTitle in no fixed order with onPageFinished (CTS WebChromeClientTest.testOnReceivedTitle polls for it after the load completes). */
    static final String WEBVIEW_PAGE = "<html><head><title>atl</title></head><body>page</body></html>";

    /** The script run after onPageFinished: the bridge round trip (number and string), the unannotated method's absence, the title. */
    static final String WEBVIEW_SCRIPT = "[typeof atl.add, atl.add(2, 3), atl.echo('hi'), typeof atl.hidden, document.title]";

    /**
     * The WebView page line (app.rs WEBVIEW_PAGE): an unattached WebView (no composition before W3) with JavaScript on and the Bridge as `atl` loads WEBVIEW_PAGE through loadData;
     * `events=` the WebViewClient callbacks in order (started, finished); `titles=` every onReceivedTitle; `js=` evaluateJavascript(WEBVIEW_SCRIPT)'s JSON, run at the first onPageFinished.
     * Logged once both the script's result and a title have arrived (UI thread only: no locking); or `threw=` as webView().
     */
    private void webViewPage() {
        try {
            final StringBuilder events = new StringBuilder();
            final StringBuilder titles = new StringBuilder();
            final String[] js = new String[1];
            final Runnable report = new Runnable() {
                private boolean mLogged;
                @Override public void run() {
                    if (mLogged || js[0] == null || titles.length() == 0) return;
                    mLogged = true;
                    Log.i("AtlTest", "webview-page: events=" + events + " titles=" + titles + " js=" + js[0]);
                }
            };
            android.webkit.WebView w = new android.webkit.WebView(this);
            w.getSettings().setJavaScriptEnabled(true);
            w.addJavascriptInterface(new Bridge(), "atl");
            w.setWebChromeClient(new android.webkit.WebChromeClient() {
                @Override public void onReceivedTitle(android.webkit.WebView view, String title) {
                    titles.append(title).append(',');
                    report.run();
                }
            });
            w.setWebViewClient(new android.webkit.WebViewClient() {
                private boolean mDone;
                @Override public void onPageStarted(android.webkit.WebView view, String url, android.graphics.Bitmap favicon) { events.append("started,"); }
                @Override public void onPageFinished(android.webkit.WebView view, String url) {
                    events.append("finished,");
                    if (mDone) return;
                    mDone = true;
                    // an anonymous class: the fixture's javac has no LambdaMetafactory on its boot classpath
                    view.evaluateJavascript(WEBVIEW_SCRIPT, new android.webkit.ValueCallback<String>() {
                        @Override public void onReceiveValue(String v) {
                            js[0] = v;
                            report.run();
                        }
                    });
                }
            });
            mWebView = w;
            w.loadData(WEBVIEW_PAGE, "text/html", null);
        } catch (Throwable e) {
            StringBuilder out = new StringBuilder("threw=");
            for (Throwable t = e; t != null; t = t.getCause()) {
                if (t != e) out.append('<');
                out.append(t.getClass().getName()).append('(').append(t.getMessage()).append(')');
            }
            Log.i("AtlTest", "webview-page: " + out);
        }
    }

    /** Keeps webViewPage's WebView reachable until its line is logged. */
    private android.webkit.WebView mWebView;
    /** The same for webViewCookieWeb's and webViewDownload's. */
    private android.webkit.WebView mCookieView, mDownloadView;

    static final String COOKIE_URL = "https://atl.test/";

    /**
     * The cookie set line (app.rs WEBVIEW_COOKIE_SET, webview plan D5): a worker thread (no Looper) sets a cookie and reads it back at once (`get=`, `has=`); the callback reports `cb=` and
     * runs on the main Looper (`main=`, CookieManager.java javadoc: the caller's Looper, the main one here). Then webViewCookieWeb.
     */
    private void webViewCookies() {
        final String[] got = new String[2];
        final java.util.concurrent.CountDownLatch read = new java.util.concurrent.CountDownLatch(1);
        new Thread(new Runnable() {
            @Override public void run() {
                try {
                    final android.webkit.CookieManager cm = android.webkit.CookieManager.getInstance();
                    cm.setCookie(COOKIE_URL, "a=1; Path=/", new android.webkit.ValueCallback<Boolean>() {
                        @Override public void onReceiveValue(Boolean ok) {
                            try { read.await(); } catch (InterruptedException e) { }
                            boolean main = android.os.Looper.myLooper() == android.os.Looper.getMainLooper();
                            Log.i("AtlTest", "webview-cookie-set: get=" + got[0] + " has=" + got[1] + " cb=" + ok + " main=" + main);
                            webViewCookieWeb(cm);
                        }
                    });
                    got[0] = cm.getCookie(COOKIE_URL);
                    got[1] = String.valueOf(cm.hasCookies());
                } catch (Throwable e) {
                    Log.i("AtlTest", "webview-cookie-set: threw=" + e);
                }
                read.countDown();
            }
        }, "cookie-worker").start();
    }

    /**
     * The web cookie line (app.rs WEBVIEW_COOKIE_WEB, webview plan D5): a page at COOKIE_URL sets `w=2` through document.cookie (`page=` its document.cookie after the set, the engine has it);
     * from then a worker polls CookieManager.getCookie until w=2 shows: `visible=` and `window-us=` the time it took (D5's accepted cost: the copy learns of web-set cookies late).
     */
    private void webViewCookieWeb(final android.webkit.CookieManager cm) {
        android.webkit.WebView w = new android.webkit.WebView(this);
        w.getSettings().setJavaScriptEnabled(true);
        w.setWebViewClient(new android.webkit.WebViewClient() {
            private boolean mDone;
            @Override public void onPageFinished(android.webkit.WebView view, String url) {
                if (mDone) return;
                mDone = true;
                view.evaluateJavascript("document.cookie = 'w=2; path=/'; document.cookie", new android.webkit.ValueCallback<String>() {
                    @Override public void onReceiveValue(final String page) {
                        final long t0 = System.nanoTime();
                        new Thread(new Runnable() {
                            @Override public void run() {
                                String c = null;
                                while (System.nanoTime() - t0 < 5000000000L) {
                                    c = cm.getCookie(COOKIE_URL);
                                    if (c != null && c.contains("w=2")) break;
                                    try { Thread.sleep(1); } catch (InterruptedException e) { break; }
                                }
                                long us = (System.nanoTime() - t0) / 1000;
                                boolean visible = c != null && c.contains("w=2");
                                Log.i("AtlTest", "webview-cookie-web: visible=" + visible + " window-us=" + us + " t0=" + t0 + " page=" + page);
                            }
                        }, "cookie-poll").start();
                    }
                });
            }
        });
        mCookieView = w;
        w.loadDataWithBaseURL(COOKIE_URL, "<html><body>cookie</body></html>", "text/html", null, null);
    }

    /**
     * The download line (app.rs WEBVIEW_DOWNLOAD): a response the engine does not render (a MIME type it has no viewer for) reaches DownloadListener.onDownloadStart instead:
     * `mime=` its type, `ua=` whether its userAgent is the view's WebSettings.getUserAgentString.
     */
    /**
     * The initial scale line (app.rs WEBVIEW_SCALE): setInitialScale(200) = 2 device pixels per CSS pixel (WebView.java:1184-1188, density not applied), what the page reads as devicePixelRatio.
     */
    private void webViewScale() {
        try {
            android.webkit.WebView w = new android.webkit.WebView(this);
            w.getSettings().setJavaScriptEnabled(true);
            w.setInitialScale(200);
            w.setWebViewClient(new android.webkit.WebViewClient() {
                private boolean mDone;
                @Override public void onPageFinished(android.webkit.WebView view, String url) {
                    if (mDone) return;
                    mDone = true;
                    view.evaluateJavascript("window.devicePixelRatio", new android.webkit.ValueCallback<String>() {
                        @Override public void onReceiveValue(String v) { Log.i("AtlTest", "webview-scale: dpr=" + v); }
                    });
                }
            });
            mScaleView = w;
            w.loadData("<html><body>scale</body></html>", "text/html", null);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-scale: threw=" + e);
        }
    }

    private android.webkit.WebView mScaleView;

    /**
     * The class loader line (app.rs WEBVIEW_CLASSLOADER): WebView.getWebViewClassLoader loads the provider's own factory class (`provider=`, the class WebViewFactory instantiated), and a
     * Chromium support-library glue class is absent (`glue=`), the probe androidx.webkit makes.
     */
    private String webViewClassLoader() {
        try {
            ClassLoader cl = android.webkit.WebView.getWebViewClassLoader();
            Class<?> p = Class.forName("com.android.webview.chromium.WebViewChromiumFactoryProviderForT", false, cl);
            boolean glue;
            try {
                Class.forName("org.chromium.support_lib_glue.SupportLibReflectionUtil", false, cl);
                glue = true;
            } catch (ClassNotFoundException e) {
                glue = false;
            }
            return "provider=" + (p.getClassLoader() == cl) + " glue=" + glue;
        } catch (Throwable e) {
            return "threw=" + e;
        }
    }

    /**
     * The page of the navigation rows: marks its body with `mark` (the DOM state a later read checks: still this page), then, 500 ms after its load event (past the main-frame load, which the engine's
     * subframe heuristic watches for http(s)), sets location to `to` from script (no gesture). Loaded with loadDataWithBaseURL at NAV_BASE (an https page, as a consent page is).
     */
    static String navPage(String mark, String to) {
        return "<html><body>nav<script>onload=function(){document.body.id='" + mark + "';setTimeout(function(){location='" + to + "'},500)}</script></body></html>";
    }

    static final String NAV_BASE = "https://atl.test/";
    /** The read after the navigation: still the first page (`<mark> https:`), not an error or blank page. */
    static final String NAV_READ = "document.body.id+' '+location.protocol";
    /**
     * A row whose navigation must not load (override, scheme) cannot await an event that should never come: it reads this long after the callback, an engine round trip for a load the provider
     * failed to stop to start and replace the page. A late start under load makes such a row pass wrongly, never fail wrongly. A row whose navigation loads awaits its onPageFinished instead.
     */
    static final long NAV_SETTLE_MS = 1000;

    /** One navigation row's record (UI thread only). */
    static final class Nav {
        final StringBuilder started = new StringBuilder();
        int calls;
        String request = "none";
        String error = "none";
        boolean read;
    }

    /** NAV_READ, then destroy the view and log the row's line; once per row. */
    static void navRead(final android.webkit.WebView view, final String row, final Nav nav) {
        if (nav.read) return;
        nav.read = true;
        view.evaluateJavascript(NAV_READ, new android.webkit.ValueCallback<String>() {
            @Override public void onReceiveValue(String page) {
                view.destroy();
                Log.i("AtlTest", row + ": calls=" + nav.calls + " request=" + nav.request + " started=" + nav.started + " error=" + nav.error + " page=" + page + " destroyed=true");
            }
        });
    }

    /** onPageStarted's URL as its scheme only (the first page is https:, the navigations are not). */
    static String schemeOf(String url) {
        int c = url.indexOf(':');
        return c < 0 ? url : url.substring(0, c);
    }

    /**
     * The navigation rows (app.rs WEBVIEW_OVERRIDE, WEBVIEW_SCHEME, WEBVIEW_HTTP; WebViewClient.shouldOverrideUrlLoading javadoc): a page's script navigates; the client answers `take` and records
     * each shouldOverrideUrlLoading (the app's own loadDataWithBaseURL must not reach it), onPageStarted and onReceivedError; then the row reads the page (navRead) and, like a consent dialog closing,
     * destroys the WebView. `loads`: the navigation is let through to a loader, so the read waits for its onPageFinished (the terminal callback, also after a failed load) -- its start comes when the
     * engine gets to it (a cross-site navigation first starts a new web process: 0.3 s to over 1 s on a loaded host), with no deadline in AOSP's contract. Otherwise NAV_SETTLE_MS after the callback.
     * `<row>: calls= request=<url> main= redirect= gesture= method= started=<schemes> error=<code url> page=<NAV_READ> destroyed=true`.
     */
    private void webViewNavigation(final String row, final String to, final boolean take, final boolean loads) {
        try {
            final android.webkit.WebView w = new android.webkit.WebView(this);
            final Nav nav = new Nav();
            final android.os.Handler ui = new android.os.Handler(android.os.Looper.getMainLooper());
            w.getSettings().setJavaScriptEnabled(true);
            w.setWebViewClient(new android.webkit.WebViewClient() {
                @Override public boolean shouldOverrideUrlLoading(final android.webkit.WebView view, android.webkit.WebResourceRequest r) {
                    if (nav.calls++ == 0) {
                        nav.request = r.getUrl() + " main=" + r.isForMainFrame() + " redirect=" + r.isRedirect() + " gesture=" + r.hasGesture() + " method=" + r.getMethod();
                        if (!loads) {
                            ui.postDelayed(new Runnable() {
                                @Override public void run() { navRead(view, row, nav); }
                            }, NAV_SETTLE_MS);
                        }
                    }
                    return take;
                }
                @Override public void onPageStarted(android.webkit.WebView view, String url, android.graphics.Bitmap favicon) { nav.started.append(schemeOf(url)).append(','); }
                // the first page finishes before its script navigates (calls == 0)
                @Override public void onPageFinished(android.webkit.WebView view, String url) { if (loads && nav.calls > 0) navRead(view, row, nav); }
                @Override public void onReceivedError(android.webkit.WebView view, android.webkit.WebResourceRequest r, android.webkit.WebResourceError e) {
                    nav.error = e.getErrorCode() + " " + r.getUrl() + " main=" + r.isForMainFrame();
                }
            });
            mNavViews.add(w);
            w.loadDataWithBaseURL(NAV_BASE, navPage(row, to), "text/html", null, null);
        } catch (Throwable e) {
            Log.i("AtlTest", row + ": threw=" + e);
        }
    }

    /**
     * The webview-frames line (app.rs WEBVIEW_FRAMES): a client that records and cancels everything it is asked, on a page with an https iframe, then (after the load) a script-made about:blank
     * iframe and a custom-scheme one. Chromium asks a subframe for the custom scheme only. Read NAV_SETTLE_MS after the script made them.
     */
    private void webViewFrames() {
        try {
            final android.webkit.WebView w = new android.webkit.WebView(this);
            final java.util.TreeMap<String, Boolean> asked = new java.util.TreeMap<String, Boolean>();
            final android.os.Handler ui = new android.os.Handler(android.os.Looper.getMainLooper());
            w.getSettings().setJavaScriptEnabled(true);
            w.setWebViewClient(new android.webkit.WebViewClient() {
                boolean finished;
                @Override public boolean shouldOverrideUrlLoading(android.webkit.WebView view, android.webkit.WebResourceRequest r) {
                    asked.put(r.getUrl().toString(), r.isForMainFrame());
                    return true;
                }
                @Override public void onPageFinished(final android.webkit.WebView view, String url) {
                    if (finished) return;
                    finished = true;
                    view.evaluateJavascript("['about:blank','atl-test://frame'].forEach(function(u){var f=document.createElement('iframe');f.src=u;document.body.appendChild(f)})", null);
                    ui.postDelayed(new Runnable() {
                        @Override public void run() {
                            Log.i("AtlTest", "webview-frames: asked=" + asked.keySet() + " main=" + asked.values());
                            view.destroy();
                        }
                    }, NAV_SETTLE_MS);
                }
            });
            mNavViews.add(w);
            w.loadDataWithBaseURL(NAV_BASE, "<html><body><iframe src='https://127.0.0.1:49151/frame'></iframe></body></html>", "text/html", null, null);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-frames: threw=" + e);
        }
    }

    /** Keeps the navigation rows' WebViews reachable until their lines are logged. */
    private final java.util.List<android.webkit.WebView> mNavViews = new java.util.ArrayList<>();

    private void webViewDownload() {
        try {
            final android.webkit.WebView w = new android.webkit.WebView(this);
            w.setDownloadListener(new android.webkit.DownloadListener() {
                @Override public void onDownloadStart(String url, String userAgent, String contentDisposition, String mimetype, long contentLength) {
                    Log.i("AtlTest", "webview-download: mime=" + mimetype + " ua=" + userAgent.equals(w.getSettings().getUserAgentString()));
                }
            });
            mDownloadView = w;
            w.loadData("x", "application/x-atl-test", null);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-download: threw=" + e);
        }
    }

    /** Where a WebView callback runs: `wv` on the WebView's own Looper (WebView.getWebViewLooper), else `other:<thread name>`. */
    static String where(android.webkit.WebView v) {
        return android.os.Looper.myLooper() == v.getWebViewLooper() ? "wv" : "other:" + Thread.currentThread().getName();
    }

    /** Records `v` for callback `k`, keeping the first deviation from `wv` (a callback runs many times: progress, title). */
    static void see(java.util.Map<String, String> m, String k, String v) {
        String old = m.get(k);
        if (old == null || old.equals("wv")) m.put(k, v);
    }

    /** webViewThreads' bridge object: records the thread its method runs on. */
    public static final class WhoBridge {
        volatile String thread;
        android.os.Looper webViewLooper;

        @android.webkit.JavascriptInterface
        public String who() {
            thread = Thread.currentThread().getName() + (android.os.Looper.myLooper() == webViewLooper ? ":wv" : "");
            return thread;
        }
    }

    /**
     * The thread line (app.rs WEBVIEW_THREADS, display-thread S2): a WebView made on the main Looper; each client callback records where it runs (`where`). AOSP: every WebView method runs on the
     * WebView's Looper (WebView.checkThread), evaluateJavascript's callback "will be made on the UI thread" (WebView.java:878), load callbacks arrive on the WebView's Looper (CTS
     * WebViewSyncLoader.pumpMessages waits for them by looping that Looper), and @JavascriptInterface methods run "on a private, background thread of this WebView" (WebView.java:1915).
     * Order: the page calls the bridge at onload, then navigates by script to atl-test: (taken), then the evaluate callback, then a download; the line is logged at onDownloadStart.
     */
    private void webViewThreads() {
        try {
            final android.webkit.WebView w = new android.webkit.WebView(this);
            final java.util.Map<String, String> seen = new java.util.HashMap<>();
            final WhoBridge bridge = new WhoBridge();
            bridge.webViewLooper = w.getWebViewLooper();
            final android.os.Handler wv = new android.os.Handler(w.getWebViewLooper());
            w.getSettings().setJavaScriptEnabled(true);
            w.addJavascriptInterface(bridge, "atl");
            w.setWebChromeClient(new android.webkit.WebChromeClient() {
                @Override public void onReceivedTitle(android.webkit.WebView view, String title) { see(seen, "title", where(view)); }
                @Override public void onProgressChanged(android.webkit.WebView view, int p) { see(seen, "progress", where(view)); }
            });
            w.setWebViewClient(new android.webkit.WebViewClient() {
                @Override public void onPageStarted(android.webkit.WebView view, String url, android.graphics.Bitmap favicon) { see(seen, "started", where(view)); }
                @Override public void onPageFinished(android.webkit.WebView view, String url) { see(seen, "finished", where(view)); }
                @Override public boolean shouldOverrideUrlLoading(final android.webkit.WebView view, android.webkit.WebResourceRequest r) {
                    see(seen, "override", where(view));
                    wv.post(new Runnable() {
                        @Override public void run() {
                            view.evaluateJavascript("1", new android.webkit.ValueCallback<String>() {
                                @Override public void onReceiveValue(String v) {
                                    see(seen, "eval", where(view));
                                    view.loadData("x", "application/x-atl-test", null);
                                }
                            });
                        }
                    });
                    return true;
                }
            });
            w.setDownloadListener(new android.webkit.DownloadListener() {
                @Override public void onDownloadStart(String url, String userAgent, String contentDisposition, String mimetype, long contentLength) {
                    see(seen, "download", where(w));
                    StringBuilder out = new StringBuilder();
                    for (String k : new String[] {"override", "started", "finished", "title", "progress", "eval", "download"}) out.append(k).append('=').append(seen.get(k)).append(' ');
                    Log.i("AtlTest", "webview-threads: " + out + "bridge=" + bridge.thread);
                }
            });
            mThreadViews.add(w);
            w.loadDataWithBaseURL(NAV_BASE, "<html><head><title>threads</title></head><body><script>onload=function(){atl.who();setTimeout(function(){location='atl-test://threads'},500)}</script></body></html>", "text/html", null, null);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-threads: threw=" + e);
        }
    }

    /** A data: URL of `html`, base64 (no character the engine re-encodes, so the app's string and the engine's URL are equal). */
    static String dataUrl(String html) {
        return "data:text/html;base64," + android.util.Base64.encodeToString(html.getBytes(java.nio.charset.StandardCharsets.UTF_8), android.util.Base64.NO_WRAP);
    }

    /** An interface whose method records what the calling document saw; called on the JavaBridge thread. */
    public static final class Seen {
        final StringBuilder hits = new StringBuilder();
        final Runnable onHit;
        String step = "load";
        int count;
        Seen(Runnable onHit) { this.onHit = onHit; }
        @android.webkit.JavascriptInterface
        public void hit(String what) {
            synchronized (this) {
                hits.append(hits.length() == 0 ? "" : ",").append(step).append('-').append(what);
                count++;
            }
            onHit.run();
        }
        synchronized int count() { return count; }
    }

    /** One page reporting, for its top document and an iframe, which of atlA / atlB it has; each frame calls its own view's object. */
    static String bridgeViewsPage(String title) {
        String probe = "var s=(window.atlA?'A':'')+(window.atlB?'B':'');var o=window.atlA||window.atlB;if(o)o.hit(T+':'+(s||'-'));";
        return "<html><head><title>" + title + "</title></head><body><script>var T='top';" + probe + "</script>"
                + "<iframe srcdoc=\"<script>var T='frame';" + probe + "</script>\"></iframe></body></html>";
    }

    /**
     * The bridge isolation line (app.rs WEBVIEW_BRIDGE_VIEWS): two WebViews on the same URL, one with atlA, one with atlB. AOSP: an object is injected into its own WebView, into all frames
     * including iframes (WebView.java:1879), and appears after the next (re)load (:1888); so each view's top document and iframe see exactly its own object on the first load, a reload and
     * a navigation to another page.
     */
    private void webViewBridgeViews() {
        try {
            final String p1 = dataUrl(bridgeViewsPage("v1"));
            final String p2 = dataUrl(bridgeViewsPage("v2"));
            final android.os.Handler ui = new android.os.Handler(android.os.Looper.getMainLooper());
            final android.webkit.WebView[] views = new android.webkit.WebView[2];
            final Seen[] seen = new Seen[2];
            final boolean[] logged = new boolean[1];
            for (int i = 0; i < 2; i++) {
                final int k = i;
                seen[k] = new Seen(new Runnable() {
                    @Override public void run() {
                        ui.post(new Runnable() {
                            @Override public void run() {
                                Seen me = seen[k];
                                int c = me.count();
                                // two hits (top + frame) per step: load -> reload -> nav -> done
                                if (c == 2 && me.step.equals("load")) {
                                    synchronized (me) { me.step = "reload"; }
                                    views[k].reload();
                                } else if (c == 4 && me.step.equals("reload")) {
                                    synchronized (me) { me.step = "nav"; }
                                    views[k].loadUrl(p2);
                                } else if (seen[0].count() >= 6 && seen[1].count() >= 6 && !logged[0]) {
                                    logged[0] = true;
                                    String a, b;
                                    synchronized (seen[0]) { a = seen[0].hits.toString(); }
                                    synchronized (seen[1]) { b = seen[1].hits.toString(); }
                                    Log.i("AtlTest", "webview-bridge-views: a=" + a + " b=" + b);
                                }
                            }
                        });
                    }
                });
                views[k] = new android.webkit.WebView(this);
                views[k].getSettings().setJavaScriptEnabled(true);
                views[k].addJavascriptInterface(seen[k], k == 0 ? "atlA" : "atlB");
                mThreadViews.add(views[k]);
            }
            views[0].loadUrl(p1);
            views[1].loadUrl(p1);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-bridge-views: threw=" + e);
        }
    }

    /**
     * The bridge latency line (app.rs WEBVIEW_BRIDGE_LATENCY, measured, not judged): one WebView with an interface loads the same page 12 times; per load onPageStarted -> onPageFinished on
     * its Looper, the first load dropped (engine warm-up); prints the median and every sample in microseconds.
     */
    private void webViewBridgeLatency() {
        try {
            final String page = dataUrl("<html><head><title>lat</title></head><body><script>var x=typeof atl;</script><p>lat</p></body></html>");
            final android.webkit.WebView w = new android.webkit.WebView(this);
            final long[] start = new long[1];
            final java.util.List<Long> us = new java.util.ArrayList<>();
            w.getSettings().setJavaScriptEnabled(true);
            w.addJavascriptInterface(new Bridge(), "atl");
            w.setWebViewClient(new android.webkit.WebViewClient() {
                @Override public void onPageStarted(android.webkit.WebView view, String url, android.graphics.Bitmap favicon) { start[0] = System.nanoTime(); }
                @Override public void onPageFinished(android.webkit.WebView view, String url) {
                    us.add((System.nanoTime() - start[0]) / 1000);
                    if (us.size() < 12) {
                        view.loadUrl(page);
                        return;
                    }
                    java.util.List<Long> s = new java.util.ArrayList<>(us.subList(1, us.size()));
                    java.util.Collections.sort(s);
                    long median = s.get(s.size() / 2);
                    Log.i("AtlTest", "webview-bridge-latency: loads=" + s.size() + " median-us=" + median + " samples-us=" + us.subList(1, us.size()));
                }
            });
            mThreadViews.add(w);
            w.loadUrl(page);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-bridge-latency: threw=" + e);
        }
    }

    /** webViewReenter's record (main Looper only). */
    static final class Reenter {
        String p1, p2, afterLoad, override;
        boolean back, forward, titleMatch = true, logged;
        int titles;
    }

    /**
     * The re-entry line (app.rs WEBVIEW_REENTER, display-thread S2, WTC R3): getters called inside client callbacks agree with the events delivered so far, and a load from inside a callback runs.
     * AOSP: onPageFinished(url) with getUrl() = url; loadUrl from it loads the next page and getUrl() right after names it (Chromium shows a browser-initiated pending entry); in that page's
     * onPageFinished canGoBack() true, canGoForward() false; inside shouldOverrideUrlLoading the navigation has not started, so getUrl() is still the page; onReceivedTitle(t) with getTitle() = t.
     */
    private void webViewReenter() {
        try {
            final android.webkit.WebView w = new android.webkit.WebView(this);
            final Reenter r = new Reenter();
            final String p1 = dataUrl("<html><head><title>r1</title></head><body>p1</body></html>");
            final String p2 = dataUrl("<html><head><title>r2</title></head><body>p2<script>onload=function(){setTimeout(function(){location='atl-test://reenter'},500)}</script></body></html>");
            final android.os.Handler wv = new android.os.Handler(w.getWebViewLooper());
            w.getSettings().setJavaScriptEnabled(true);
            w.setWebChromeClient(new android.webkit.WebChromeClient() {
                @Override public void onReceivedTitle(android.webkit.WebView view, String title) {
                    r.titles++;
                    r.titleMatch &= title.equals(view.getTitle());
                }
            });
            w.setWebViewClient(new android.webkit.WebViewClient() {
                @Override public void onPageFinished(android.webkit.WebView view, String url) {
                    if (r.p1 == null) {
                        r.p1 = String.valueOf(url.equals(p1) && url.equals(view.getUrl()));
                        view.loadUrl(p2);
                        r.afterLoad = String.valueOf(p2.equals(view.getUrl()));
                    } else if (r.p2 == null) {
                        r.p2 = String.valueOf(url.equals(p2) && url.equals(view.getUrl()));
                        r.back = view.canGoBack();
                        r.forward = view.canGoForward();
                    }
                }
                @Override public boolean shouldOverrideUrlLoading(final android.webkit.WebView view, android.webkit.WebResourceRequest req) {
                    if (r.override == null) r.override = String.valueOf(p2.equals(view.getUrl()));
                    wv.post(new Runnable() {
                        @Override public void run() {
                            if (r.logged) return;
                            r.logged = true;
                            Log.i("AtlTest", "webview-reenter: p1-url=" + r.p1 + " after-load=" + r.afterLoad + " p2-url=" + r.p2 + " back=" + r.back + " forward=" + r.forward
                                    + " override-url=" + r.override + " title-match=" + (r.titleMatch && r.titles > 0));
                        }
                    });
                    return true;
                }
            });
            mThreadViews.add(w);
            w.loadUrl(p1);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-reenter: threw=" + e);
        }
    }

    /** A slow shouldOverrideUrlLoading's sleep: long enough that an engine not waiting for the answer would start the load inside it (a load start here takes well under 1 s). */
    static final long SLOW_CALLBACK_MS = 2000;

    /**
     * The slow callback line (app.rs WEBVIEW_SLOW_CALLBACK, WTC S5 row 5): shouldOverrideUrlLoading sleeps SLOW_CALLBACK_MS, then lets an http navigation load (port 49151, IANA-reserved and not on
     * WHATWG's bad-port list: refused at once; port 9 is a WHATWG bad port that WebKitGTK 2.52 drops before decide-policy). AOSP: the callback is synchronous (its return value decides the load,
     * WebViewClient.java:33-92), so the load starts only after it returned: `waited=true` = that load's onPageStarted came after the answer. What follows the refused connection is the engine's
     * (webview-http prints it); the line is logged at that load's onPageFinished.
     */
    private void webViewSlowCallback() {
        try {
            final android.webkit.WebView w = new android.webkit.WebView(this);
            final Nav nav = new Nav();
            final long[] answered = new long[1];
            final boolean[] waited = new boolean[1];
            w.getSettings().setJavaScriptEnabled(true);
            w.setWebViewClient(new android.webkit.WebViewClient() {
                @Override public boolean shouldOverrideUrlLoading(android.webkit.WebView view, android.webkit.WebResourceRequest r) {
                    nav.calls++;
                    android.os.SystemClock.sleep(SLOW_CALLBACK_MS);
                    answered[0] = android.os.SystemClock.uptimeMillis();
                    return false;
                }
                @Override public void onPageStarted(android.webkit.WebView view, String url, android.graphics.Bitmap favicon) {
                    String s = schemeOf(url);
                    if (s.equals("http") && nav.calls > 0 && answered[0] != 0 && android.os.SystemClock.uptimeMillis() >= answered[0]) waited[0] = true;
                    nav.started.append(s).append(',');
                }
                @Override public void onPageFinished(android.webkit.WebView view, String url) {
                    if (nav.calls == 0 || nav.read) return;
                    nav.read = true;
                    Log.i("AtlTest", "webview-slow-callback: calls=" + nav.calls + " waited=" + waited[0] + " started=" + nav.started);
                }
            });
            mThreadViews.add(w);
            w.loadDataWithBaseURL(NAV_BASE, navPage("slow", "http://127.0.0.1:49151/slow"), "text/html", null, null);
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-slow-callback: threw=" + e);
        }
    }

    /**
     * The HandlerThread line (app.rs WEBVIEW_LOOPER_THREAD, display-thread S2, WTC S5 row 6): a WebView made and loaded on a HandlerThread. AOSP: getWebViewLooper() is the Looper of the thread that
     * made it (WebView.java mWebViewThread; CTS WebViewStartupTest pins it for a HandlerThread) and every callback runs there (WebView.checkThread's thread). Same callbacks as webViewThreads but the
     * bridge and the download; the line is logged in the evaluate callback, which follows the page's script navigation (taken).
     */
    private void webViewLooperThread() {
        final android.os.HandlerThread t = new android.os.HandlerThread("wv-thread");
        t.start();
        final android.os.Handler h = new android.os.Handler(t.getLooper());
        h.post(new Runnable() {
            @Override public void run() {
                try {
                    final android.webkit.WebView w = new android.webkit.WebView(Main.this);
                    final java.util.Map<String, String> seen = new java.util.HashMap<>();
                    final String looper = w.getWebViewLooper() == t.getLooper() ? "ht" : "other";
                    w.getSettings().setJavaScriptEnabled(true);
                    w.setWebChromeClient(new android.webkit.WebChromeClient() {
                        @Override public void onReceivedTitle(android.webkit.WebView view, String title) { see(seen, "title", where(view)); }
                        @Override public void onProgressChanged(android.webkit.WebView view, int p) { see(seen, "progress", where(view)); }
                    });
                    w.setWebViewClient(new android.webkit.WebViewClient() {
                        @Override public void onPageStarted(android.webkit.WebView view, String url, android.graphics.Bitmap favicon) { see(seen, "started", where(view)); }
                        @Override public void onPageFinished(android.webkit.WebView view, String url) { see(seen, "finished", where(view)); }
                        @Override public boolean shouldOverrideUrlLoading(final android.webkit.WebView view, android.webkit.WebResourceRequest r) {
                            see(seen, "override", where(view));
                            h.post(new Runnable() {
                                @Override public void run() {
                                    view.evaluateJavascript("1", new android.webkit.ValueCallback<String>() {
                                        @Override public void onReceiveValue(String v) {
                                            see(seen, "eval", where(view));
                                            StringBuilder out = new StringBuilder("looper=" + looper);
                                            for (String k : new String[] {"override", "started", "finished", "title", "progress", "eval"}) out.append(' ').append(k).append('=').append(seen.get(k));
                                            Log.i("AtlTest", "webview-looper-thread: " + out);
                                        }
                                    });
                                }
                            });
                            return true;
                        }
                    });
                    mThreadViews.add(w);
                    w.loadDataWithBaseURL(NAV_BASE, "<html><head><title>looper</title></head><body><script>onload=function(){setTimeout(function(){location='atl-test://looper'},500)}</script></body></html>", "text/html", null, null);
                } catch (Throwable e) {
                    Log.i("AtlTest", "webview-looper-thread: threw=" + e);
                }
            }
        });
    }

    /** Keeps the S2 thread rows' WebViews reachable until their lines are logged; added to from the main thread and webViewLooperThread's. */
    private final java.util.List<android.webkit.WebView> mThreadViews = java.util.Collections.synchronizedList(new java.util.ArrayList<>());

    /**
     * The WebView settings line (app.rs WEBVIEW_SETTINGS, webview plan S4.1): a WebView reads back what it sets across the kinds (a flag and an int the engine applies, a text the engine applies, an int the core stores), and AOSP's defaults for what it leaves alone.
     */
    private void webViewSettings() {
        try {
            android.webkit.WebSettings s = new android.webkit.WebView(this).getSettings();
            s.setJavaScriptEnabled(true);
            s.setDefaultFontSize(20);
            s.setSerifFontFamily("atl-serif");
            s.setTextZoom(150);
            Log.i("AtlTest", "webview-settings: js=" + s.getJavaScriptEnabled() + " font-size=" + s.getDefaultFontSize() + " serif=" + s.getSerifFontFamily() + " text-zoom=" + s.getTextZoom() + " min-font=" + s.getMinimumFontSize() + " zoom=" + s.getDefaultZoom() + " layout=" + s.getLayoutAlgorithm() + " support-zoom=" + s.supportZoom());
        } catch (Throwable e) {
            Log.i("AtlTest", "webview-settings: threw=" + e);
        }
    }

    /**
     * The popup line (app.rs WEBVIEW_CREATE_WINDOW, webview plan A34 slice 4). An opener WebView on a HandlerThread (its Looper is the opener's getWebViewLooper()), JavaScript and popups on;
     * window.open from script (no gesture) is answered by WebChromeClient.onCreateWindow. The cases run in order on a driver thread, each waiting for its callbacks with a bound. The loopback
     * server counts popup requests; a count is read after a control request, which the server answers in order, so it includes every request sent before it. One verdict line: `ok`, or `fail`
     * with each failed check. A watchdog logs `fail` if the run does not end.
     */
    private void webViewCreateWindow() {
        Log.i("AtlTest", "hw-timeout-multiplier: " + HW_TIMEOUT_MULTIPLIER);
        final CreateWindow cw = new CreateWindow(this);
        cw.start();
        new android.os.Handler(android.os.Looper.getMainLooper()).postDelayed(new Runnable() {
            @Override public void run() { cw.watchdog(); }
        }, CreateWindow.WATCHDOG_MS);
    }

    /** webViewCreateWindow's state: the opener, the popup cases, the loopback server and the one verdict. */
    public static final class CreateWindow implements Runnable {
        /** Base bounds x the host's [`HW_TIMEOUT_MULTIPLIER`], as AOSP's tests scale theirs. A slow host's first web process alone can pass the x1 bound: its host declares the multiplier. */
        static final long WAIT_MS = 10000L * HW_TIMEOUT_MULTIPLIER;
        static final long WATCHDOG_MS = 60000L * HW_TIMEOUT_MULTIPLIER;
        /** release() gives up after WAIT_MS, as the driver waiting on it does. */
        static final long RELEASE_PERIOD_MS = 10;
        static final long RELEASE_TRIES = WAIT_MS / RELEASE_PERIOD_MS;
        /** How long a close that must not come is waited for; scaled too: a slow engine delivers a wrong one later. */
        static final long NO_CLOSE_MS = 2000L * HW_TIMEOUT_MULTIPLIER;
        static final String POPUP_PAGE = "<html><head><title>popup</title></head><body><script>atl.report(String(window.opener !== null));</script></body></html>";

        final android.content.Context ctx;
        final android.os.HandlerThread thread = new android.os.HandlerThread("popup-opener");
        final java.util.List<String> failures = new java.util.ArrayList<String>();
        final java.util.concurrent.atomic.AtomicBoolean logged = new java.util.concurrent.atomic.AtomicBoolean();
        volatile String stage = "start";
        volatile Popup current;
        volatile android.webkit.WebView opener;
        PopupServer server;
        android.os.Handler oh;
        boolean openerDestroyed;
        int fences;

        CreateWindow(android.content.Context ctx) { this.ctx = ctx; }

        void start() {
            try {
                server = new PopupServer();
            } catch (java.io.IOException e) {
                finish("fail server: " + e);
                return;
            }
            new Thread(this, "popup-driver").start();
        }

        void watchdog() { finish("fail watchdog at " + stage); }

        void finish(String verdict) {
            if (!logged.compareAndSet(false, true)) return;
            if (verdict == null) verdict = failures.isEmpty() ? "ok" : "fail " + summary();
            Log.i("AtlTest", "webview-create-window: " + verdict);
        }

        String summary() {
            StringBuilder b = new StringBuilder();
            for (String f : failures) {
                if (b.length() > 0) b.append("; ");
                b.append(f);
            }
            return b.toString();
        }

        @Override public void run() {
            try {
                drive();
            } catch (Throwable e) {
                failures.add("driver: " + e);
            } finally {
                teardown();
                finish(null);
            }
        }

        void drive() throws InterruptedException {
            thread.start();
            oh = new android.os.Handler(thread.getLooper());
            final java.util.concurrent.CountDownLatch made = new java.util.concurrent.CountDownLatch(1);
            oh.post(new Runnable() {
                @Override public void run() {
                    android.webkit.WebView w = new android.webkit.WebView(ctx);
                    opener = w;
                    android.webkit.WebSettings s = w.getSettings();
                    s.setJavaScriptEnabled(true);
                    s.setJavaScriptCanOpenWindowsAutomatically(true);
                    s.setSupportMultipleWindows(true);
                    w.setWebChromeClient(new android.webkit.WebChromeClient() {
                        @Override public boolean onCreateWindow(android.webkit.WebView view, boolean isDialog, boolean isUserGesture, android.os.Message resultMsg) {
                            return createWindow(view, isUserGesture, resultMsg);
                        }
                    });
                    made.countDown();
                }
            });
            if (!await(made, "opener")) return;
            // 1: a permitted open, the message kept across two nested posts and sent after a fence; the child reports window.opener and closes twice (one close)
            Popup c1 = new Popup("c1", Popup.Mode.OPEN);
            if (!openSent(c1) || !closeChild(c1)) return;
            // 2: declined, nothing sent
            Popup c2 = new Popup("c2", Popup.Mode.DECLINE);
            open(c2);
            if (!await(c2.created, "c2 callback")) return;
            expect(c2.createCount == 1, "c2: onCreateWindow " + c2.createCount + " times, want 1");
            fence("c2 after decline");
            expect(server.hits(c2.path) == 0, "c2: request after decline");
            // 3: declined with a queued send: stale, nothing reaches the child
            Popup c3 = new Popup("c3", Popup.Mode.DECLINE_SEND);
            open(c3);
            if (!await(c3.created, "c3 callback") || !await(c3.sent, "c3 send")) return;
            sync();
            fence("c3 after declined send");
            expect(c3.createCount == 1, "c3: onCreateWindow " + c3.createCount + " times, want 1");
            expect(server.hits(c3.path) == 0 && c3.reported.getCount() == 1, "c3: a declined popup's send reached the child");
            // 4: another valid open after the declined ones
            Popup c4 = new Popup("c4", Popup.Mode.OPEN);
            if (!openSent(c4) || !closeChild(c4)) return;
            // 5: c5a's message replayed after c5b's callback: stale, must not take c5b's request
            Popup c5a = new Popup("c5a", Popup.Mode.OPEN);
            if (!openSent(c5a)) return;
            Popup c5b = new Popup("c5b", Popup.Mode.KEEP);
            open(c5b);
            if (!await(c5b.created, "c5b callback")) return;
            c5a.requestMessage.sendToTarget();
            sync();
            fence("c5b after stale send");
            expect(server.hits(c5b.path) == 0 && c5b.reported.getCount() == 1, "c5b: a stale send reached the newer request");
            c5b.gate = true;
            if (!await(c5b.sent, "c5b send") || !await(c5b.reported, "c5b child report")) return;
            sync();
            fence("c5b after send");
            expect(server.hits(c5b.path) == 1, "c5b: " + server.hits(c5b.path) + " requests, want 1");
            expect("true".equals(c5b.openerReport), "c5b: child window.opener " + c5b.openerReport + ", want true");
            // 6: the child's content used before the send: the send is refused, nothing loads
            Popup c6 = new Popup("c6", Popup.Mode.PREMATURE);
            open(c6);
            if (!await(c6.created, "c6 callback")) return;
            c6.gate = true;
            if (!await(c6.sent, "c6 send")) return;
            sync();
            fence("c6 after send");
            expect(server.hits(c6.path) == 0 && c6.reported.getCount() == 1, "c6: the child loaded after its content was used");
            // a close from the child's own page: an adopted popup's view would report it (onCloseWindow); a refused one reports nothing
            oh.post(new Runnable() {
                @Override public void run() { c6.child.evaluateJavascript("window.close();", null); }
            });
            if (c6.closed.await(NO_CLOSE_MS, java.util.concurrent.TimeUnit.MILLISECONDS)) failures.add("c6: onCloseWindow after a refused send (the popup was adopted)");
            // 7: multiple windows off, JavaScript opening on: no callback, no request
            Popup c7 = new Popup("c7", Popup.Mode.DECLINE);
            current = c7;
            final String url7 = base() + c7.path;
            final java.util.concurrent.CountDownLatch scripted = new java.util.concurrent.CountDownLatch(1);
            oh.post(new Runnable() {
                @Override public void run() {
                    opener.getSettings().setSupportMultipleWindows(false);
                    opener.evaluateJavascript("window.open('" + url7 + "') !== null", new android.webkit.ValueCallback<String>() {
                        @Override public void onReceiveValue(String value) { scripted.countDown(); }
                    });
                }
            });
            if (!await(scripted, "c7 script")) return;
            expect(c7.createCount == 0, "c7: onCreateWindow with multiple windows off");
            fence("c7 after script");
            expect(server.hits(c7.path) == 0, "c7: request with multiple windows off");
            oh.post(new Runnable() {
                @Override public void run() { opener.getSettings().setSupportMultipleWindows(true); }
            });
            sync();
            // 8: accepted, unsent; the opener is destroyed; the held message arrives after: no request, no close. Last, it destroys the opener.
            Popup c8 = new Popup("c8", Popup.Mode.KEEP);
            open(c8);
            if (!await(c8.created, "c8 callback")) return;
            openerDestroyed = true;
            oh.post(new Runnable() {
                @Override public void run() { opener.destroy(); }
            });
            c8.requestMessage.sendToTarget();
            sync();
            fence("c8 after destroy");
            expect(server.hits(c8.path) == 0, "c8: request after the opener was destroyed");
            expect(c8.closeCount == 0, "c8: onCloseWindow after the opener was destroyed");
        }

        String base() { return "http://127.0.0.1:" + server.port(); }

        /** Loads this attempt's opener page; its script opens the popup while the page parses, so no user gesture (WebKitGTK reports one for an evaluateJavascript open). */
        void open(final Popup p) {
            current = p;
            final String html = "<html><head><title>opener</title></head><body><script>window.open('" + base() + p.path + "');</script></body></html>";
            oh.post(new Runnable() {
                @Override public void run() { opener.loadDataWithBaseURL("https://atl.test/" + p.caseId, html, "text/html", null, null); }
            });
        }

        /** A permitted open: one callback on the opener's Looper, no request before the send, then one request to the child and its report. */
        boolean openSent(Popup p) throws InterruptedException {
            open(p);
            if (!await(p.created, p.caseId + " callback")) return false;
            expect(p.createCount == 1, p.caseId + ": onCreateWindow " + p.createCount + " times, want 1");
            expect(p.opener == opener, p.caseId + ": onCreateWindow view is not the opener");
            expect(p.ownerLooper == thread.getLooper(), p.caseId + ": onCreateWindow Looper is not the opener's");
            expect(!p.gesture, p.caseId + ": isUserGesture set for a script open");
            expect(p.transport, p.caseId + ": resultMsg has no WebViewTransport");
            fence(p.caseId + " before send");
            expect(server.hits(p.path) == 0, p.caseId + ": request before send");
            p.gate = true;
            if (!await(p.sent, p.caseId + " send") || !await(p.reported, p.caseId + " child report")) return false;
            sync();
            fence(p.caseId + " after send");
            expect(server.hits(p.path) == 1, p.caseId + ": " + server.hits(p.path) + " requests, want 1");
            expect("true".equals(p.openerReport), p.caseId + ": child window.opener " + p.openerReport + ", want true");
            return true;
        }

        /** The child's window.close() twice: one onCloseWindow, on the child's Looper, with the child. */
        boolean closeChild(final Popup p) throws InterruptedException {
            oh.post(new Runnable() {
                @Override public void run() { p.child.evaluateJavascript("window.close();window.close();", null); }
            });
            if (!await(p.closed, p.caseId + " close")) return false;
            sync();
            fence(p.caseId + " after close");
            expect(p.closeCount == 1, p.caseId + ": onCloseWindow " + p.closeCount + " times, want 1");
            expect(p.closeLooper == thread.getLooper(), p.caseId + ": onCloseWindow Looper is not the child's");
            expect(p.closeView == p.child, p.caseId + ": onCloseWindow view is not the child");
            return true;
        }

        /** onCreateWindow on the opener's Looper: the child is created and attached here, the message is kept and sent after two nested posts once the driver lets it go. */
        boolean createWindow(android.webkit.WebView view, boolean gesture, android.os.Message msg) {
            final Popup p = current;
            if (p == null) return false;
            p.createCount++;
            p.opener = view;
            p.ownerLooper = android.os.Looper.myLooper();
            p.gesture = gesture;
            p.transport = msg != null && msg.obj instanceof android.webkit.WebView.WebViewTransport;
            if (msg == null || p.mode == Popup.Mode.DECLINE) {
                p.created.countDown();
                return false;
            }
            final android.webkit.WebView child = new android.webkit.WebView(ctx);
            child.getSettings().setJavaScriptEnabled(true);
            child.addJavascriptInterface(new Reporter(p), "atl");
            child.setWebChromeClient(new android.webkit.WebChromeClient() {
                @Override public void onCloseWindow(android.webkit.WebView window) {
                    p.closeCount++;
                    p.closeLooper = android.os.Looper.myLooper();
                    p.closeView = window;
                    p.closed.countDown();
                }
            });
            p.child = child;
            ((android.webkit.WebView.WebViewTransport) msg.obj).setWebView(child);
            p.requestMessage = android.os.Message.obtain(msg);
            final android.os.Handler h = new android.os.Handler(android.os.Looper.myLooper());
            final android.os.Message m = msg;
            if (p.mode == Popup.Mode.DECLINE_SEND) p.gate = true;
            // a history entry marks the content used; with no history it leaves the popup's navigation alone (an evaluateJavascript on the child lost that navigation in WebKit)
            if (p.mode == Popup.Mode.PREMATURE) child.goBack();
            h.post(new Runnable() {
                @Override public void run() {
                    h.post(new Runnable() {
                        @Override public void run() { release(p, h, m, 0); }
                    });
                }
            });
            p.created.countDown();
            return p.mode != Popup.Mode.DECLINE_SEND;
        }

        void release(final Popup p, final android.os.Handler h, final android.os.Message m, final int tries) {
            if (!p.gate) {
                if (tries < RELEASE_TRIES) {
                    h.postDelayed(new Runnable() {
                        @Override public void run() { release(p, h, m, tries + 1); }
                    }, 10);
                }
                return;
            }
            m.sendToTarget();
            p.sent.countDown();
        }

        /** A Looper barrier: everything queued on the opener's Looper before this call has run when it returns. */
        void sync() throws InterruptedException {
            final java.util.concurrent.CountDownLatch l = new java.util.concurrent.CountDownLatch(1);
            oh.post(new Runnable() {
                @Override public void run() { l.countDown(); }
            });
            await(l, "sync");
        }

        boolean await(java.util.concurrent.CountDownLatch l, String what) throws InterruptedException {
            stage = what;
            if (l.await(WAIT_MS, java.util.concurrent.TimeUnit.MILLISECONDS)) return true;
            failures.add(what + ": timed out");
            return false;
        }

        void expect(boolean ok, String why) {
            if (!ok) failures.add(why);
        }

        /** A control request to the loopback server (a raw socket: HttpURLConnection refuses cleartext here): its 200 comes after every earlier request was counted. */
        void fence(String what) {
            stage = what;
            try {
                java.net.Socket s = new java.net.Socket();
                s.connect(new java.net.InetSocketAddress("127.0.0.1", server.port()), 5000);
                s.setSoTimeout(5000);
                try {
                    s.getOutputStream().write(("GET /ctl/" + (++fences) + " HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").getBytes("US-ASCII"));
                    String status = new java.io.BufferedReader(new java.io.InputStreamReader(s.getInputStream(), "US-ASCII")).readLine();
                    expect(status != null && status.startsWith("HTTP/1.1 200"), what + ": control request answered " + status);
                } finally {
                    s.close();
                }
            } catch (java.io.IOException e) {
                failures.add(what + ": control request: " + e);
            }
        }

        void teardown() {
            if (oh != null) {
                final boolean destroyed = openerDestroyed;
                oh.post(new Runnable() {
                    @Override public void run() {
                        if (!destroyed && opener != null) opener.destroy();
                        thread.quitSafely();
                    }
                });
            }
            if (server != null) server.close();
        }

        /** One popup attempt: the opener's callback, the child, its close, and the path the server counts. */
        public static final class Popup {
            enum Mode { OPEN, DECLINE, DECLINE_SEND, KEEP, PREMATURE }

            final String caseId;
            final String path;
            final Mode mode;
            final java.util.concurrent.CountDownLatch created = new java.util.concurrent.CountDownLatch(1);
            final java.util.concurrent.CountDownLatch sent = new java.util.concurrent.CountDownLatch(1);
            final java.util.concurrent.CountDownLatch reported = new java.util.concurrent.CountDownLatch(1);
            final java.util.concurrent.CountDownLatch closed = new java.util.concurrent.CountDownLatch(1);
            volatile boolean gate;
            volatile boolean gesture;
            volatile boolean transport;
            volatile int createCount;
            volatile int closeCount;
            volatile android.webkit.WebView opener;
            volatile android.webkit.WebView child;
            volatile android.webkit.WebView closeView;
            volatile android.os.Looper ownerLooper;
            volatile android.os.Looper closeLooper;
            volatile android.os.Message requestMessage;
            volatile String openerReport;

            Popup(String caseId, Mode mode) {
                this.caseId = caseId;
                this.path = "/p/" + caseId;
                this.mode = mode;
            }
        }

        /** The popup child's JS object: the page reports whether it has an opener. */
        public static final class Reporter {
            final Popup p;

            Reporter(Popup p) { this.p = p; }

            @android.webkit.JavascriptInterface
            public void report(String openerSeen) {
                p.openerReport = openerSeen;
                p.reported.countDown();
            }
        }

        /** A loopback HTTP server: /p/<case> counts a popup request and answers POPUP_PAGE; /ctl/<n> answers ok after the requests before it. Sequential, so a fence is ordered. */
        public static final class PopupServer implements Runnable {
            final java.net.ServerSocket ss;
            final java.util.HashMap<String, Integer> hits = new java.util.HashMap<String, Integer>();

            PopupServer() throws java.io.IOException {
                ss = new java.net.ServerSocket(0, 16, java.net.InetAddress.getByName("127.0.0.1"));
                Thread t = new Thread(this, "popup-server");
                t.setDaemon(true);
                t.start();
            }

            int port() { return ss.getLocalPort(); }

            synchronized int hits(String path) {
                Integer n = hits.get(path);
                return n == null ? 0 : n;
            }

            void close() {
                try {
                    ss.close();
                } catch (java.io.IOException e) {
                    // already closed
                }
            }

            @Override public void run() {
                while (!ss.isClosed()) {
                    try {
                        java.net.Socket s = ss.accept();
                        try {
                            serve(s);
                        } finally {
                            s.close();
                        }
                    } catch (java.io.IOException e) {
                        // a bad connection or the listener closing: the next accept goes on
                    }
                }
            }

            void serve(java.net.Socket s) throws java.io.IOException {
                s.setSoTimeout(3000);
                java.io.BufferedReader in = new java.io.BufferedReader(new java.io.InputStreamReader(s.getInputStream(), "US-ASCII"));
                String request = in.readLine();
                String header = in.readLine();
                while (header != null && !header.isEmpty()) header = in.readLine();
                String[] parts = request == null ? new String[0] : request.split(" ");
                String path = parts.length > 1 ? parts[1] : "";
                String status = "200 OK";
                String body = "";
                synchronized (this) {
                    if (path.startsWith("/ctl/")) {
                        body = "ok";
                    } else if (path.startsWith("/p/")) {
                        hits.put(path, hits(path) + 1);
                        body = POPUP_PAGE;
                    } else {
                        status = "404 Not Found";
                    }
                }
                byte[] bytes = body.getBytes("UTF-8");
                java.io.OutputStream out = s.getOutputStream();
                out.write(("HTTP/1.1 " + status + "\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: " + bytes.length + "\r\nConnection: close\r\n\r\n").getBytes("US-ASCII"));
                out.write(bytes);
                out.flush();
            }
        }
    }

    /** The WebView package line (app.rs WEBVIEW_PACKAGE): WebView.getCurrentWebViewPackage's name and whether it is a system app; `null` without one. */
    private String webViewPackage() {
        android.content.pm.PackageInfo p = android.webkit.WebView.getCurrentWebViewPackage();
        if (p == null) return "null";
        boolean system = (p.applicationInfo.flags & android.content.pm.ApplicationInfo.FLAG_SYSTEM) != 0;
        return "name=" + p.packageName + " system=" + system;
    }

    /**
     * "drawing-cache app=<bytes> real=<w>x<h>" (app.rs DRAWING_CACHE): ViewConfiguration's software-layer limit from the application context, as an SDK view built on it gets it (AB2's
     * settings WebView), next to the display's real size. Logged before anything else: ViewConfiguration caches its first instance per density for the whole process.
     */
    private void drawingCache() {
        int bytes = android.view.ViewConfiguration.get(getApplicationContext()).getScaledMaximumDrawingCacheSize();
        android.graphics.Point real = new android.graphics.Point();
        getSystemService(android.hardware.display.DisplayManager.class).getDisplay(android.view.Display.DEFAULT_DISPLAY).getRealSize(real);
        Log.i("AtlTest", "drawing-cache app=" + bytes + " real=" + real.x + "x" + real.y);
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        drawingCache();
        super.onCreate(savedInstanceState);
        Log.i("AtlTest", "cacerts: " + caCerts());
        Log.i("AtlTest", "fonts: default=" + advance(Typeface.DEFAULT) + " monospace=" + advance(Typeface.MONOSPACE));
        Log.i("AtlTest", "soundpool: " + soundPool());
        mediaPlayer();
        mediaPlayerOpenPair();
        Log.i("AtlTest", "connectivity: " + connectivity());
        Log.i("AtlTest", "wifi: " + wifi());
        Log.i("AtlTest", "netactive: " + netActive());
        Log.i("AtlTest", "sync: " + sync());
        Log.i("AtlTest", "permission: " + permission());
        Log.i("AtlTest", "notification: " + channels());
        Log.i("AtlTest", "channelgroups: " + channelGroups());
        Log.i("AtlTest", "power: " + power());
        Log.i("AtlTest", "thermal: " + thermal());
        Log.i("AtlTest", "battery: " + battery());
        Log.i("AtlTest", "netstats: " + netstats());
        Log.i("AtlTest", "synckept: " + syncKept());
        Log.i("AtlTest", "account: " + accounts());
        Log.i("AtlTest", "syncset: " + syncSet());
        Log.i("AtlTest", "authtypes: " + authTypes());
        Log.i("AtlTest", "deviceidle: " + deviceIdle());
        Log.i("AtlTest", "location: " + location());
        lastUiMode = getResources().getConfiguration().uiMode;
        Log.i("AtlTest", "uimode: " + uiMode());
        Log.i("AtlTest", "locale: " + locales());
        Log.i("AtlTest", "shortcut: " + shortcuts());
        Log.i("AtlTest", "netmgmt: " + networkManagement());
        Log.i("AtlTest", "tzdetector: " + timeZoneDetector());
        Log.i("AtlTest", "timedetector: " + timeDetector());
        Log.i("AtlTest", "keyguard: " + keyguard());
        Log.i("AtlTest", "credential: " + credential());
        Log.i("AtlTest", "crossprofileapps: " + crossProfile());
        Log.i("AtlTest", "appwidget: " + appWidgets());
        Log.i("AtlTest", "restrictions: " + restrictions());
        Log.i("AtlTest", "grammatical: " + grammatical());
        Log.i("AtlTest", "biometric: " + biometric());
        Log.i("AtlTest", "recovery: " + recovery());
        Log.i("AtlTest", "safetycenter: " + safetyCenter());
        Log.i("AtlTest", "rollback: " + rollback());
        Log.i("AtlTest", "serial: " + serial());
        Log.i("AtlTest", "dropbox: " + dropBox());
        Log.i("AtlTest", "statusbar: " + statusBar());
        Log.i("AtlTest", "domainverification: " + domainVerification());
        Log.i("AtlTest", "legacypermission: " + legacyPermission());
        Log.i("AtlTest", "netdeath: " + netDeath());
        Log.i("AtlTest", "sharedlibs: " + sharedLibraries());
        Log.i("AtlTest", "bigquery: " + bigQuery());
        // first: MediaRouter keeps its singleton even when its construction threw, so a later caller sees success
        Log.i("AtlTest", "media_router: " + mediaRouter());
        Log.i("AtlTest", "nullservices: " + nullServices());
        Log.i("AtlTest", "user: " + userProfile());
        Log.i("AtlTest", "zen: " + zen());
        Log.i("AtlTest", "receiver: " + receiverInfo());
        Log.i("AtlTest", "componentstate: " + componentState());
        Log.i("AtlTest", "componentstatelist: " + componentStateList());
        Log.i("AtlTest", "installer: " + installerSessions());
        Log.i("AtlTest", "session: " + storeSession());
        Log.i("AtlTest", "audiodevices: " + audioDevices());
        Log.i("AtlTest", "telephony: " + telephony());
        Log.i("AtlTest", "appops: " + appOps());
        Log.i("AtlTest", "jobscheduler: " + jobs());
        Log.i("AtlTest", "queryservices: " + queryServices());
        jobRun();
        alarms();
        provisioned();
        Log.i("AtlTest", "bindservice: " + bound());
        bindImplicit();
        bindMissing();
        Log.i("AtlTest", "pendingintent: " + pendingIntent());
        Log.i("AtlTest", "processes: " + processes());
        StackTraceElement[] frames = Thread.currentThread().getStackTrace();
        StackTraceElement bottom = frames[frames.length - 1];
        Log.i("AtlTest", "zygote-child: bottom=" + bottom.getClassName() + "." + bottom.getMethodName());
        started();
        stickyStart();
        crashStart();
        // Posted, not inline: a service's create waits for this UI thread, and the rest of onCreate runs ~40 s on the riscv64 VM, past AOSP's 30 s start-foreground window (ActivityManagerConstants.java:318; the pin does not HW-scale it).
        final android.os.Handler ui = new android.os.Handler(android.os.Looper.getMainLooper());
        ui.post(new Runnable() { @Override public void run() { foregroundStarts(); } });
        Log.i("AtlTest", "sysanswers: " + sysAnswers());
        Log.i("AtlTest", "settings: " + settings());
        Log.i("AtlTest", "features: " + features());
        Log.i("AtlTest", "media_session: " + mediaSession());
        Log.i("AtlTest", "aconfig: " + aconfig());
        Log.i("AtlTest", "sdkext: r="+ android.os.ext.SdkExtensions.getExtensionVersion(android.os.Build.VERSION_CODES.R)
                + " ad_services=" + android.os.ext.SdkExtensions.getExtensionVersion(android.os.ext.SdkExtensions.AD_SERVICES));
        android.view.Display shown = getDisplay();
        Log.i("AtlTest", "display: offset=" + shown.getAppVsyncOffsetNanos()
                + " deadline_less_period=" + (shown.getPresentationDeadlineNanos() - Math.round(1e9 / shown.getRefreshRate())));
        Log.i("AtlTest", "timezone: id=" + java.util.TimeZone.getDefault().getID() + " raw=" + java.util.TimeZone.getDefault().getRawOffset());
        Log.i("AtlTest", "build-display: " + android.os.Build.DISPLAY);
        Log.i("AtlTest", "native-libs: " + nativeLibs());
        Log.i("AtlTest", "signatures: " + signatures());
        Log.i("AtlTest", "priority: " + priority());
        Log.i("AtlTest", "webview-package: " + webViewPackage());
        // the UA on a worker thread before any WebView exists, as AdMob's AdWorker asks it; then webview-page's WebView on this (UI) thread: the engine must stay the UI thread's.
        // The UI thread does not wait for the worker (the provider may hop to the UI thread for the UA, as Chromium's does).
        // Posted after the FGS step above, so the UA worker starts after foregroundStarts() has queued its services' creates.
        ui.post(new Runnable() { @Override public void run() {
        new Thread(new Runnable() {
            @Override public void run() {
                final String ua = webView();
                ui.post(new Runnable() {
                    @Override public void run() {
                        Log.i("AtlTest", "webview-ua: " + ua);
                        webViewSettings();
                        webViewCreateWindow();
                        webViewPage();
                        webViewCookies();
                        webViewDownload();
                        webViewScale();
                        // a consent page's last step: a custom scheme the app takes; the same declined; an http(s) navigation declined (port 49151, IANA-reserved and not a WHATWG bad port: refused at once, no network needed)
                        webViewNavigation("webview-override", "atl-test://done?x=1", true, false);
                        webViewNavigation("webview-scheme", "atl-test://fail", false, false);
                        webViewNavigation("webview-http", "http://127.0.0.1:49151/next", false, true);
                        webViewFrames();
                        webViewThreads();
                        webViewReenter();
                        webViewSlowCallback();
                        webViewLooperThread();
                        webViewBridgeViews();
                        webViewBridgeLatency();
                        Log.i("AtlTest", "webview-classloader: " + webViewClassLoader());
                    }
                });
            }
        }, "ua-worker").start();
        } });
        mediaPlayerService();
        mediaExtractorWav();
        mediaRetrieverWav();
        mediaPlayerWav();
        mediaPlayerReset();
        readSkipped();
        logIdentity();
        Class<?> jni;
        try {
            jni = Class.forName("atl.bridge1.testlib.AtlJniTest");
            Log.i("AtlTest", "bridge1 loaded");
        } catch (UnsatisfiedLinkError | ClassNotFoundException e) {
            Log.i("AtlTest", "bridge1 not loaded: " + e);
            jni = null;
        }
        if (jni != null) {
            bridge1Calls(jni);
            bridge1 = jni;
        }
        linkerNamespaces(jni, new java.io.File(getApplicationInfo().nativeLibraryDir).getName());
        Log.i("AtlTest", "performance_hint: " + performanceHint(jni));
        bridge1Legacy();
        resultToSecurity();
        Log.i("AtlTest", "onCreate reached");
        implicitNone();
        startActivityForResult(new Intent(ACTION_RESULT_CHILD), REQUEST_CHILD);
    }

    /** ResultChild's filter action: the result child is started by an implicit intent the package manager resolves to it (app.rs CALLING). */
    private static final String ACTION_RESULT_CHILD = "atl.test.RESULT_CHILD";

    /** "implicit-none <outcome>" (app.rs IMPLICIT_NONE): a market:// VIEW nothing installed handles throws ActivityNotFoundException (START_INTENT_NOT_RESOLVED), as Doodle Jump expects. */
    private void implicitNone() {
        String outcome;
        try {
            startActivity(new Intent(Intent.ACTION_VIEW, android.net.Uri.parse("market://details?id=com.example.atltest")));
            outcome = "started";
        } catch (android.content.ActivityNotFoundException e) {
            outcome = "threw ActivityNotFoundException";
        } catch (RuntimeException e) {
            outcome = "threw " + e.getClass().getName();
        }
        Log.i("AtlTest", "implicit-none " + outcome);
    }

    /** IActivityTaskManager.aidl: startActivity is the interface's first method, so FIRST_CALL_TRANSACTION. */
    private static final int START_ACTIVITY = android.os.IBinder.FIRST_CALL_TRANSACTION;
    private static final String ATM_DESCRIPTOR = "android.app.IActivityTaskManager";

    /**
     * "result-to-security <outcome>" (app.rs RESULT_TO_SECURITY): IActivityTaskManager.startActivity with this activity as resultTo but another calling package, as the generated proxy parcels it;
     * the services refuse it fail-closed with a SecurityException (activity_start.rs check), counted by the reply hook as exception:SECURITY. The binder is raw: ActivityTaskManager.getService is not
     * on the greylist, ServiceManager.getService, currentActivityThread, getApplicationThread and getActivityToken are (@UnsupportedAppUsage).
     */
    private void resultToSecurity() {
        String outcome;
        android.os.Parcel data = android.os.Parcel.obtain();
        android.os.Parcel reply = android.os.Parcel.obtain();
        try {
            android.os.IBinder atm = (android.os.IBinder) Class.forName("android.os.ServiceManager")
                    .getMethod("getService", String.class).invoke(null, "activity_task");
            Object thread = Class.forName("android.app.ActivityThread").getMethod("currentActivityThread").invoke(null);
            Object appThread = thread.getClass().getMethod("getApplicationThread").invoke(thread);
            android.os.IBinder token = (android.os.IBinder) Activity.class.getMethod("getActivityToken").invoke(this);
            data.writeInterfaceToken(ATM_DESCRIPTOR);
            data.writeStrongBinder(((android.os.IInterface) appThread).asBinder());
            data.writeString("com.example.other");
            data.writeString(null);
            data.writeInt(1);
            new Intent(this, ResultChild.class).writeToParcel(data, 0);
            data.writeString(null);
            data.writeStrongBinder(token);
            data.writeString(null);
            data.writeInt(-1);
            data.writeInt(0);
            data.writeInt(0);
            data.writeInt(0);
            atm.transact(START_ACTIVITY, data, reply, 0);
            reply.readException();
            outcome = "returned " + reply.readInt();
        } catch (SecurityException e) {
            outcome = "threw SecurityException";
        } catch (Exception e) {
            outcome = "failed " + e;
        } finally {
            data.recycle();
            reply.recycle();
        }
        Log.i("AtlTest", "result-to-security " + outcome);
    }

    /** The order check's marker: a result line must come before Main's next resume (app.rs RESULT). */
    @Override
    protected void onResume() {
        super.onResume();
        Log.i("AtlTest", "main resumed");
    }

    /** The intent of the singleTop self-start, after its cancelled result (app.rs RESULT). */
    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        Log.i("AtlTest", "main new intent");
        requestPermissions(new String[] {POST_NOTIFICATIONS}, REQUEST_PERMISSION);
    }

    /** The permission request after the result round trip (app.rs PERMISSION_REQUEST). */
    private static final int REQUEST_PERMISSION = 11;
    private static final String POST_NOTIFICATIONS = "android.permission.POST_NOTIFICATIONS";

    /** "permission-request request=<r> names=<[..]> results=<[..]> self=<int>": the callback's arguments and checkSelfPermission after it (app.rs PERMISSION_REQUEST). */
    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        Log.i("AtlTest", "permission-request request=" + requestCode + " names=" + java.util.Arrays.toString(permissions)
                + " results=" + java.util.Arrays.toString(grantResults) + " self=" + checkSelfPermission(POST_NOTIFICATIONS));
        noSourceStarts();
        Flags.start(this);
    }

    /**
     * Starts with no source activity, as ad SDKs make them (Temple Run's rewarded ad, tr-ad-start-refused): NoSourceChild logs "<row>: started calling=null" for each; a start that fails logs its
     * outcome under the same row instead. start-app-context: the application Context's startActivity with NEW_TASK (ContextImpl passes resultTo null). start-stale-result-to: a raw
     * IActivityTaskManager.startActivity whose resultTo is a binder no activity has, with request code 5 and no NEW_TASK, parcelled as resultToSecurity does.
     */
    private void noSourceStarts() {
        String row = "start-app-context";
        try {
            getApplicationContext().startActivity(new Intent(this, NoSourceChild.class)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK).putExtra(NoSourceChild.EXTRA, row));
        } catch (RuntimeException e) {
            Log.i("AtlTest", row + ": threw " + e.getClass().getName());
        }
        row = "start-stale-result-to";
        android.os.Parcel data = android.os.Parcel.obtain();
        android.os.Parcel reply = android.os.Parcel.obtain();
        try {
            android.os.IBinder atm = (android.os.IBinder) Class.forName("android.os.ServiceManager")
                    .getMethod("getService", String.class).invoke(null, "activity_task");
            Object thread = Class.forName("android.app.ActivityThread").getMethod("currentActivityThread").invoke(null);
            Object appThread = thread.getClass().getMethod("getApplicationThread").invoke(thread);
            data.writeInterfaceToken(ATM_DESCRIPTOR);
            data.writeStrongBinder(((android.os.IInterface) appThread).asBinder());
            data.writeString(getPackageName());
            data.writeString(null);
            data.writeInt(1);
            new Intent(this, NoSourceChild.class).putExtra(NoSourceChild.EXTRA, row).writeToParcel(data, 0);
            data.writeString(null);
            data.writeStrongBinder(new android.os.Binder());
            data.writeString(null);
            data.writeInt(5);
            data.writeInt(0);
            data.writeInt(0);
            data.writeInt(0);
            atm.transact(START_ACTIVITY, data, reply, 0);
            reply.readException();
            int code = reply.readInt();
            if (code != 0) {
                Log.i("AtlTest", row + ": returned " + code);
            }
        } catch (Exception e) {
            Log.i("AtlTest", row + ": failed " + e);
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    /**
     * "result request=<r> code=<c> extra=<e>" for each result (app.rs RESULT); a missing extra is "none". The child's result (request 7) starts Main singleTop for request 9:
     * the services cancel that before the new intent (ActivityStarter.java:2469).
     */
    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (Tasks.onActivityResult(requestCode, resultCode, data)) {
            return;
        }
        String extra = data == null ? null : data.getStringExtra(ResultChild.EXTRA);
        Log.i("AtlTest", "result request=" + requestCode + " code=" + resultCode + " extra=" + (extra == null ? "none" : extra));
        if (requestCode == REQUEST_CHILD) {
            // tr-first blocker 5 (b): by the child's result the main Looper has run, so looperArm's callback has had its later call
            if (bridge1 != null) {
                bridge1Call(bridge1, "looperLater", "looperLater");
            }
            startActivityForResult(new Intent(this, Main.class), REQUEST_SELF);
        }
    }

    /** How long the default-network callback may take: online it arrives at registration; offline none comes, and this is the wait that shows it. */
    private static final long CALLBACK_WAIT_MS = 5000;
    private static final long AFTER_UNREGISTER_MS = 500;

    /**
     * "active=<type>/<state> metered=<bool> internet=<bool> validated=<bool> iface=<name> callback=<cb>" from ConnectivityManager: the active NetworkInfo's type name and state ("null" without one), isActiveNetworkMetered,
     * the active network's INTERNET / VALIDATED capabilities and link interface; of = getNetworkInfo of that network; cb = what registerDefaultNetworkCallback delivered within CALLBACK_WAIT_MS: "same validated=<bool> iface=<name>" when its network equals
     * getActiveNetwork ("other ..." when not), "none" when nothing came. "absent" when getSystemService returns null (Cut the Rope's NPE); else what it threw.
     */
    private String connectivity() {
        try {
            final android.net.ConnectivityManager cm =
                    (android.net.ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE);
            if (cm == null) {
                return "absent";
            }
            android.net.NetworkInfo info = cm.getActiveNetworkInfo();
            android.net.Network active = cm.getActiveNetwork();
            android.net.NetworkCapabilities nc = active == null ? null : cm.getNetworkCapabilities(active);
            android.net.LinkProperties lp = active == null ? null : cm.getLinkProperties(active);
            String line = "active=" + (info == null ? "null" : info.getTypeName() + "/" + info.getState())
                    + " metered=" + cm.isActiveNetworkMetered()
                    + " internet=" + (nc != null && nc.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_INTERNET))
                    + " validated=" + (nc != null && nc.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_VALIDATED))
                    + " iface=" + (lp == null ? "null" : lp.getInterfaceName());
            // getNetworkInfo(Network) is getNetworkInfoForUid for the own uid
            android.net.NetworkInfo of = active == null ? null : cm.getNetworkInfo(active);
            line += " of=" + (of == null ? "null" : of.getTypeName() + "/" + of.getState());
            final java.util.concurrent.CountDownLatch done = new java.util.concurrent.CountDownLatch(1);
            final AtomicReference<String> got = new AtomicReference<>("none");
            final android.net.Network expect = active;
            // onAvailable(network, caps, lp, ...) calls onAvailable, onCapabilitiesChanged, onLinkPropertiesChanged in that order (ConnectivityManager.NetworkCallback)
            android.net.ConnectivityManager.NetworkCallback cb = new android.net.ConnectivityManager.NetworkCallback() {
                private android.net.NetworkCapabilities caps;

                @Override
                public void onCapabilitiesChanged(android.net.Network n, android.net.NetworkCapabilities c) {
                    caps = c;
                }

                @Override
                public void onLinkPropertiesChanged(android.net.Network n, android.net.LinkProperties l) {
                    got.set((n.equals(expect) ? "same" : "other")
                            + " validated=" + (caps != null && caps.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_VALIDATED))
                            + " iface=" + l.getInterfaceName());
                    done.countDown();
                }
            };
            cm.registerDefaultNetworkCallback(cb);
            done.await(CALLBACK_WAIT_MS, java.util.concurrent.TimeUnit.MILLISECONDS);
            cm.unregisterNetworkCallback(cb);
            return line + " callback=" + got.get() + listen(cm);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * The sync settings before this run touches them: AOSP's defaults on a new root, the last run's values on a kept one (app.rs SYNC_KEPT rows). "none": the adapter's authority with an account type it does not sync, then an
     * authority without an adapter.
     */
    private String syncKept() {
        try {
            android.accounts.Account account = new android.accounts.Account(ACCOUNT_NAME, AUTH_TYPE);
            android.accounts.Account other = new android.accounts.Account(Auth.FEATURE_ACCOUNT, TOKENS_TYPE);
            return "none=" + android.content.ContentResolver.getIsSyncable(other, SYNC_AUTHORITY)
                    + "," + android.content.ContentResolver.getIsSyncable(account, "org.atl.fixture.none")
                    + " syncable=" + android.content.ContentResolver.getIsSyncable(account, SYNC_AUTHORITY)
                    + " auto=" + android.content.ContentResolver.getSyncAutomatically(account, SYNC_AUTHORITY)
                    + " master=" + android.content.ContentResolver.getMasterSyncAutomatically();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * The sync settings of an account that exists ("removed" and its dropped values after accounts() removed it): the adapter's row in getSyncAdapterTypes (user visible, uploads, always syncable, parallel), then syncable, automatic and master set
     * and read back, how often a SETTINGS listener and a PENDING one heard of the three changes, and that nothing is active or pending.
     */
    private String syncSet() {
        try {
            android.accounts.Account account = new android.accounts.Account(ACCOUNT_NAME, AUTH_TYPE);
            if (!java.util.Arrays.asList(android.accounts.AccountManager.get(this).getAccountsByType(AUTH_TYPE)).contains(account)) {
                return "removed syncable=" + android.content.ContentResolver.getIsSyncable(account, SYNC_AUTHORITY)
                        + " auto=" + android.content.ContentResolver.getSyncAutomatically(account, SYNC_AUTHORITY);
            }
            String types = "none";
            for (android.content.SyncAdapterType t : android.content.ContentResolver.getSyncAdapterTypes()) {
                if (SYNC_AUTHORITY.equals(t.authority)) {
                    types = t.accountType + "," + t.isUserVisible() + "," + t.supportsUploading() + "," + t.isAlwaysSyncable() + "," + t.allowParallelSyncs();
                }
            }
            java.util.concurrent.CountDownLatch changes = new java.util.concurrent.CountDownLatch(3);
            java.util.concurrent.atomic.AtomicInteger pending = new java.util.concurrent.atomic.AtomicInteger();
            Object settings = android.content.ContentResolver.addStatusChangeListener(
                    android.content.ContentResolver.SYNC_OBSERVER_TYPE_SETTINGS, which -> changes.countDown());
            Object other = android.content.ContentResolver.addStatusChangeListener(
                    android.content.ContentResolver.SYNC_OBSERVER_TYPE_PENDING, which -> pending.incrementAndGet());
            android.content.ContentResolver.setIsSyncable(account, SYNC_AUTHORITY, 1);
            android.content.ContentResolver.setSyncAutomatically(account, SYNC_AUTHORITY, true);
            // the other value than now: an unchanged one tells no one
            android.content.ContentResolver.setMasterSyncAutomatically(!android.content.ContentResolver.getMasterSyncAutomatically());
            changes.await(CALLBACK_WAIT_MS, java.util.concurrent.TimeUnit.MILLISECONDS);
            android.content.ContentResolver.removeStatusChangeListener(settings);
            android.content.ContentResolver.removeStatusChangeListener(other);
            return "types=" + types + " syncable=" + android.content.ContentResolver.getIsSyncable(account, SYNC_AUTHORITY)
                    + " auto=" + android.content.ContentResolver.getSyncAutomatically(account, SYNC_AUTHORITY)
                    + " master=" + android.content.ContentResolver.getMasterSyncAutomatically()
                    + " unheard=" + changes.getCount() + " pendingheard=" + pending.get()
                    + " active=" + android.content.ContentResolver.isSyncActive(account, SYNC_AUTHORITY)
                    + " pending=" + android.content.ContentResolver.isSyncPending(account, SYNC_AUTHORITY);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** The authority of the fixture's sync adapter (res/xml/syncadapter.xml, AtlSync) for {@link #AUTH_TYPE} accounts. */
    private static final String SYNC_AUTHORITY = "org.atl.fixture.sync";

    /**
     * "requestSync(account,authority,extras)=<ok|threw ...> requestSync(SyncRequest)=<ok|threw ...>": ContentResolver.requestSync(account, authority, extras) and requestSync(SyncRequest) of a one-off request for the fixture's account type and sync adapter
     * (IContentService.syncAsUser: the SyncRequest is parsed by the services). Neither may throw; the services count the hand-over to their absent SyncManager (app.rs SYNC_HANDOVER).
     */
    private String sync() {
        try {
            final android.accounts.Account account = new android.accounts.Account(ACCOUNT_NAME, AUTH_TYPE);
            final Bundle extras = new Bundle();
            extras.putBoolean(android.content.ContentResolver.SYNC_EXTRAS_MANUAL, true);
            extras.putString("atl.sync", "fixture");
            String legacy;
            try {
                android.content.ContentResolver.requestSync(account, SYNC_AUTHORITY, extras);
                legacy = "ok";
            } catch (Throwable t) {
                legacy = "threw " + t;
            }
            String request;
            try {
                android.content.ContentResolver.requestSync(new android.content.SyncRequest.Builder()
                        .setSyncAdapter(account, SYNC_AUTHORITY).setExtras(extras).syncOnce().build());
                request = "ok";
            } catch (Throwable t) {
                request = "threw " + t;
            }
            return "requestSync(account,authority,extras)=" + legacy + " requestSync(SyncRequest)=" + request;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "addDefaultNetworkActiveListener=<ok|threw ...> isDefaultNetworkActive=<bool> removeDefaultNetworkActiveListener=<ok|threw ...>": ConnectivityManager.addDefaultNetworkActiveListener (registerNetworkActivityListener), isDefaultNetworkActive and removeDefaultNetworkActiveListener.
     * The services read the listener's binder as a typed interface, so they query its descriptor back in this process; that query must be answered. "absent" when getSystemService returns null.
     */
    private String netActive() {
        try {
            final android.net.ConnectivityManager cm =
                    (android.net.ConnectivityManager) getSystemService(CONNECTIVITY_SERVICE);
            if (cm == null) {
                return "absent";
            }
            final android.net.ConnectivityManager.OnNetworkActiveListener l = () -> { };
            String added;
            try {
                cm.addDefaultNetworkActiveListener(l);
                added = "ok";
            } catch (Throwable t) {
                added = "threw " + t;
            }
            final boolean active = cm.isDefaultNetworkActive();
            String removed;
            try {
                cm.removeDefaultNetworkActiveListener(l);
                removed = "ok";
            } catch (Throwable t) {
                removed = "threw " + t;
            }
            return "addDefaultNetworkActiveListener=" + added + " isDefaultNetworkActive=" + active + " removeDefaultNetworkActiveListener=" + removed;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * " listen=<n> cellular=<n> after=<n>": the onAvailable calls of a registerNetworkCallback for INTERNET and of one for the cellular transport, which no desktop network has, within CALLBACK_WAIT_MS;
     * then, both unregistered, the further calls of the first within AFTER_UNREGISTER_MS.
     */
    private String listen(android.net.ConnectivityManager cm) throws InterruptedException {
        final java.util.concurrent.CountDownLatch first = new java.util.concurrent.CountDownLatch(1);
        final java.util.concurrent.atomic.AtomicInteger internet = new java.util.concurrent.atomic.AtomicInteger();
        final java.util.concurrent.atomic.AtomicInteger cellular = new java.util.concurrent.atomic.AtomicInteger();
        android.net.ConnectivityManager.NetworkCallback a = new android.net.ConnectivityManager.NetworkCallback() {
            @Override
            public void onAvailable(android.net.Network n) {
                internet.incrementAndGet();
                first.countDown();
            }
        };
        android.net.ConnectivityManager.NetworkCallback b = new android.net.ConnectivityManager.NetworkCallback() {
            @Override
            public void onAvailable(android.net.Network n) {
                cellular.incrementAndGet();
            }
        };
        cm.registerNetworkCallback(new android.net.NetworkRequest.Builder()
                .addTransportType(android.net.NetworkCapabilities.TRANSPORT_CELLULAR).build(), b);
        cm.registerNetworkCallback(new android.net.NetworkRequest.Builder()
                .addCapability(android.net.NetworkCapabilities.NET_CAPABILITY_INTERNET).build(), a);
        first.await(CALLBACK_WAIT_MS, java.util.concurrent.TimeUnit.MILLISECONDS);
        cm.unregisterNetworkCallback(a);
        cm.unregisterNetworkCallback(b);
        final int heard = internet.get();
        Thread.sleep(AFTER_UNREGISTER_MS);
        return " listen=" + heard + " cellular=" + cellular.get() + " after=" + (internet.get() - heard);
    }

    /**
     * "importance=<int> name=<name> visibility=<int> count=<n> absent=<channel> raised=<int>": a channel created at IMPORTANCE_LOW and read back, the channel count, an unknown id, and the importance
     * after re-creating it at IMPORTANCE_HIGH (Unity's registerNotificationChannel path), then " notify=ok" when notifications on that channel post and update, else the exception's class, then " enabled=<bool> packageImportance=<int>";
     * "absent" when getSystemService returns null; else what it threw.
     */
    private String channels() {
        try {
            android.app.NotificationManager nm =
                    (android.app.NotificationManager) getSystemService(NOTIFICATION_SERVICE);
            if (nm == null) {
                return "absent";
            }
            nm.createNotificationChannel(new android.app.NotificationChannel(
                    "atl.test", "ATL test", android.app.NotificationManager.IMPORTANCE_LOW));
            android.app.NotificationChannel c = nm.getNotificationChannel("atl.test");
            String read = c == null ? "importance=none"
                    : "importance=" + c.getImportance() + " name=" + c.getName() + " visibility=" + c.getLockscreenVisibility();
            int count = nm.getNotificationChannels().size();
            android.app.NotificationChannel absent = nm.getNotificationChannel("atl.none");
            nm.createNotificationChannel(new android.app.NotificationChannel(
                    "atl.test", "ATL test", android.app.NotificationManager.IMPORTANCE_HIGH));
            android.app.NotificationChannel again = nm.getNotificationChannel("atl.test");
            // nothing was posted, so AOSP's cancel finds no record and returns; the services' count shows it was served (app.rs SERVICE_CALLS)
            nm.cancel("atl.tag", 7);
            // a posted notification (GMS's availability notification in Doodle Jump): shown, then updated in place. Its cancel, and a post once the desktop's service has gone, are AtlFgs's
            // (AtlFgs.channelTail; app.rs NOTIFY_CALLS: the fake service leaves the bus at that cancel, after the FGS notice has reached it)
            String posted;
            try {
                nm.notify("atl.tag", 8, new android.app.Notification.Builder(this, "atl.test")
                        .setSmallIcon(android.R.drawable.ic_dialog_info)
                        .setContentTitle("ATL test")
                        .setContentText("posted")
                        .build());
                nm.notify("atl.tag", 8, new android.app.Notification.Builder(this, "atl.test")
                        .setSmallIcon(android.R.drawable.ic_dialog_info)
                        .setContentTitle("ATL test")
                        .setContentText("updated")
                        .build());
                // a reply notification (chat apps): an Action carrying a RemoteInput, and a BubbleMetadata; the desktop sees it as a plain post (app.rs notify_calls)
                android.app.PendingIntent sent = android.app.PendingIntent.getActivity(this, 0, new Intent(this, Main.class),
                        android.app.PendingIntent.FLAG_IMMUTABLE);
                android.app.RemoteInput input = new android.app.RemoteInput.Builder("reply").setLabel("Reply").build();
                android.app.Notification.Action action = new android.app.Notification.Action.Builder(
                        android.graphics.drawable.Icon.createWithResource(this, android.R.drawable.ic_dialog_info), "Reply", sent)
                        .addRemoteInput(input)
                        .build();
                android.app.Notification.BubbleMetadata bubble = new android.app.Notification.BubbleMetadata.Builder(sent,
                        android.graphics.drawable.Icon.createWithResource(this, android.R.drawable.ic_dialog_info))
                        .setDesiredHeight(480)
                        .build();
                nm.notify("atl.tag", 10, new android.app.Notification.Builder(this, "atl.test")
                        .setSmallIcon(android.R.drawable.ic_dialog_info)
                        .setContentTitle("ATL test")
                        .setContentText("reply")
                        .addAction(action)
                        .setBubbleMetadata(bubble)
                        .build());
                posted = "ok";
            } catch (Throwable t) {
                posted = t.getClass().getSimpleName();
            }
            // the package-level answers, both from POST_NOTIFICATIONS (NMS areNotificationsEnabled / getPackageImportance)
            return read + " count=" + count + " absent=" + absent + " raised=" + (again == null ? "none" : again.getImportance()) + " notify=" + posted
                    + " enabled=" + nm.areNotificationsEnabled() + " packageImportance=" + nm.getImportance();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "name=<group name> channels=<n> groups=<n> unknown=<exception> after=<n> channel=<gone|kept> vibration=<pattern>": GMS's first NotificationManager call is createNotificationChannelGroup; the group lists the
     * channel that names it, a channel naming an unknown group is IllegalArgumentException, and deleting the group deletes its channel.
     */
    private String channelGroups() {
        try {
            android.app.NotificationManager nm =
                    (android.app.NotificationManager) getSystemService(NOTIFICATION_SERVICE);
            nm.createNotificationChannelGroup(new android.app.NotificationChannelGroup("atl.group", "ATL group"));
            android.app.NotificationChannel in = new android.app.NotificationChannel(
                    "atl.grouped", "Grouped", android.app.NotificationManager.IMPORTANCE_LOW);
            in.setGroup("atl.group");
            nm.createNotificationChannel(in);
            // setVibrationPattern also parcels a VibrationEffect (Plants vs. Zombies' channel)
            android.app.NotificationChannel buzz = new android.app.NotificationChannel(
                    "atl.buzz", "Buzz", android.app.NotificationManager.IMPORTANCE_DEFAULT);
            buzz.setVibrationPattern(new long[] {0, 100, 50, 200});
            nm.createNotificationChannel(buzz);
            // read back through the list: the getNotificationChannel count is fixed (app.rs FORCED_TOTAL)
            String vibration = "none";
            for (android.app.NotificationChannel c : nm.getNotificationChannels()) {
                if ("atl.buzz".equals(c.getId())) {
                    vibration = java.util.Arrays.toString(c.getVibrationPattern());
                }
            }
            android.app.NotificationChannelGroup g = nm.getNotificationChannelGroup("atl.group");
            int groups = nm.getNotificationChannelGroups().size();
            android.app.NotificationChannel stray = new android.app.NotificationChannel(
                    "atl.stray", "Stray", android.app.NotificationManager.IMPORTANCE_LOW);
            stray.setGroup("atl.nogroup");
            String unknown;
            try {
                nm.createNotificationChannel(stray);
                unknown = "none";
            } catch (Throwable t) {
                unknown = t.getClass().getSimpleName();
            }
            nm.deleteNotificationChannelGroup("atl.group");
            String channel = "gone";
            for (android.app.NotificationChannel c : nm.getNotificationChannels()) {
                if ("atl.grouped".equals(c.getId())) {
                    channel = "kept";
                }
            }
            return "name=" + (g == null ? "none" : g.getName()) + " channels=" + (g == null ? -1 : g.getChannels().size())
                    + " groups=" + groups + " unknown=" + unknown + " after=" + nm.getNotificationChannelGroups().size() + " channel=" + channel
                    + " vibration=" + vibration;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "interactive=<bool> powersave=<bool> partial=<bool> held=<bool> released=<bool>": PowerManager (vungle's AndroidPlatform.<init> path) answers isInteractive / isPowerSaveMode /
     * isWakeLockLevelSupported(PARTIAL), and a PARTIAL wake lock's isHeld after acquire and after release; "absent" when getSystemService returns null; else what it threw.
     */
    /**
     * "id=<s> again=<bool> screen_off=<s> auto_time=<s> rotation=<s>": Settings.Secure ANDROID_ID (the SSAID of this package's signer), whether a second read equals it, and three keys AOSP's
     * DatabaseHelper loads from SettingsProvider's defaults.xml (System screen_off_timeout, Global auto_time, System accelerometer_rotation); "null" for an absent key; a throwable's class otherwise.
     */
    private String settings() {
        try {
            android.content.ContentResolver r = getContentResolver();
            String id = android.provider.Settings.Secure.getString(r, android.provider.Settings.Secure.ANDROID_ID);
            String again = android.provider.Settings.Secure.getString(r, android.provider.Settings.Secure.ANDROID_ID);
            return "id=" + id + " again=" + java.util.Objects.equals(id, again)
                    + " screen_off=" + android.provider.Settings.System.getString(r, android.provider.Settings.System.SCREEN_OFF_TIMEOUT)
                    + " auto_time=" + android.provider.Settings.Global.getString(r, android.provider.Settings.Global.AUTO_TIME)
                    + " rotation=" + android.provider.Settings.System.getString(r, android.provider.Settings.System.ACCELEROMETER_ROTATION);
        } catch (Throwable t) {
            return t.getClass().getSimpleName() + ": " + t.getMessage();
        }
    }

    /** Small system-service answers games read, one field each: what the call returned, or the throwable's simple name. */
    private String sysAnswers() {
        String errors;
        try {
            java.util.List<android.app.ActivityManager.ProcessErrorStateInfo> l = ((android.app.ActivityManager) getSystemService(ACTIVITY_SERVICE)).getProcessesInErrorState();
            errors = l == null ? "null" : Integer.toString(l.size());
        } catch (Throwable t) {
            errors = t.getClass().getSimpleName();
        }
        return "checksums=" + checksums() + " " + audio() + " " + installer() + " errors=" + errors + " " + memory() + " " + insets() + " " + ownActivityState() + " " + pmQueries();
    }

    /** IPackageManager.queryProperty through its public wrappers (each property as count:value:class) and isDeviceUpgrading. */
    private String pmQueries() {
        android.content.pm.PackageManager pm = getPackageManager();
        StringBuilder s = new StringBuilder();
        try {
            java.util.List<android.content.pm.PackageManager.Property> app = pm.queryApplicationProperty("atl.test.prop");
            s.append("props=").append(app.size());
            for (android.content.pm.PackageManager.Property p : app) {
                s.append(':').append(p.getString()).append(':').append(p.getClassName());
            }
        } catch (Throwable t) {
            s.append("props=").append(t.getClass().getSimpleName());
        }
        try {
            java.util.List<android.content.pm.PackageManager.Property> act = pm.queryActivityProperty("atl.test.prop");
            s.append(" actprops=").append(act.size());
            for (android.content.pm.PackageManager.Property p : act) {
                s.append(':').append(p.getInteger()).append(':').append(p.getClassName());
            }
        } catch (Throwable t) {
            s.append(" actprops=").append(t.getClass().getSimpleName());
        }
        try {
            s.append(" upgrading=").append(pm.isDeviceUpgrading());
        } catch (Throwable t) {
            s.append(" upgrading=").append(t.getClass().getSimpleName());
        }
        return s.toString();
    }

    private String ownActivityState() {
        String memory;
        try {
            android.app.ActivityManager.RunningAppProcessInfo state = new android.app.ActivityManager.RunningAppProcessInfo();
            android.app.ActivityManager.getMyMemoryState(state);
            memory = "ownMemory=" + (state.pid == android.os.Process.myPid() && state.uid == android.os.Process.myUid()
                    && state.importance == android.app.ActivityManager.RunningAppProcessInfo.IMPORTANCE_FOREGROUND
                    && state.lastTrimLevel == 0 && state.processName == null && state.pkgList == null);
        } catch (Throwable t) {
            memory = "ownMemory=" + t.getClass().getSimpleName();
        }
        try {
            android.app.ActivityManager am = getSystemService(android.app.ActivityManager.class);
            java.util.List<android.app.ActivityManager.RunningTaskInfo> running = am.getRunningTasks(1);
            android.content.ComponentName component = getComponentName();
            boolean ownRunning = am.getRunningTasks(0).isEmpty() && running.size() == 1
                    && component.equals(running.get(0).baseActivity);
            boolean ownApp = false;
            for (android.app.ActivityManager.AppTask task : am.getAppTasks()) {
                ownApp |= component.equals(task.getTaskInfo().baseActivity);
            }
            return memory + " ownRunning=" + ownRunning + " ownApp=" + ownApp;
        } catch (Throwable t) {
            return memory + " ownTasks=" + t.getClass().getSimpleName();
        }
    }

    /** ActivityManager.getMemoryInfo: the threshold, and whether the host figures are consistent (total > 0, avail <= total, advertised >= total). */
    private String memory() {
        try {
            android.app.ActivityManager.MemoryInfo m = new android.app.ActivityManager.MemoryInfo();
            ((android.app.ActivityManager) getSystemService(ACTIVITY_SERVICE)).getMemoryInfo(m);
            boolean sized = m.totalMem > 0 && m.availMem <= m.totalMem && m.advertisedMem >= m.totalMem;
            return "memthreshold=" + m.threshold + " memsized=" + sized;
        } catch (Throwable t) {
            return "mem=" + t.getClass().getSimpleName();
        }
    }

    /** WindowManager.getMaximumWindowMetrics' system-bar + cutout insets (IWindowManager.getWindowInsets), left,top,right,bottom. */
    private String insets() {
        try {
            android.view.WindowMetrics wm = getSystemService(android.view.WindowManager.class).getMaximumWindowMetrics();
            android.graphics.Insets i = wm.getWindowInsets().getInsets(android.view.WindowInsets.Type.systemBars() | android.view.WindowInsets.Type.displayCutout());
            return "insets=" + i.left + "," + i.top + "," + i.right + "," + i.bottom;
        } catch (Throwable t) {
            return "insets=" + t.getClass().getSimpleName();
        }
    }

    /** The fixture's own installer of record: getInstallerPackageName, then getInstallSourceInfo's installing / initiating package ("nosource" for a null InstallSourceInfo). */
    private String installer() {
        String out;
        try {
            out = "installer=" + getPackageManager().getInstallerPackageName(getPackageName());
        } catch (Throwable t) {
            out = "installer=" + t.getClass().getSimpleName();
        }
        try {
            android.content.pm.InstallSourceInfo s = getPackageManager().getInstallSourceInfo(getPackageName());
            return out + " source=" + (s == null ? "nosource" : s.getInstallingPackageName() + "/" + s.getInitiatingPackageName());
        } catch (Throwable t) {
            return out + " source=" + t.getClass().getSimpleName();
        }
    }

    /** AudioManager as games read it before playing: STREAM_MUSIC volume / max, ringer mode, audio mode. */
    private String audio() {
        try {
            android.media.AudioManager am = (android.media.AudioManager) getSystemService(AUDIO_SERVICE);
            return "volume=" + am.getStreamVolume(android.media.AudioManager.STREAM_MUSIC) + " max=" + am.getStreamMaxVolume(android.media.AudioManager.STREAM_MUSIC)
                    + " ringer=" + am.getRingerMode() + " mode=" + am.getMode();
        } catch (Throwable t) {
            return "audio=" + t.getClass().getSimpleName();
        }
    }

    /** PackageManager.requestChecksums on the fixture itself (TRUST_ALL, SHA256 required): the number of checksums the listener got within 5 s, "timeout", or the throwable's simple name. */
    private String checksums() {
        try {
            java.util.concurrent.CountDownLatch done = new java.util.concurrent.CountDownLatch(1);
            int[] got = {-1};
            getPackageManager().requestChecksums(getPackageName(), false, android.content.pm.Checksum.TYPE_WHOLE_SHA256,
                    android.content.pm.PackageManager.TRUST_ALL, new android.content.pm.PackageManager.OnChecksumsReadyListener() {
                        @Override
                        public void onChecksumsReady(java.util.List<android.content.pm.ApkChecksum> checksums) {
                            got[0] = checksums.size();
                            done.countDown();
                        }
                    });
            return done.await(5, java.util.concurrent.TimeUnit.SECONDS) ? Integer.toString(got[0]) : "timeout";
        } catch (Throwable t) {
            return t.getClass().getSimpleName();
        }
    }

    /**
     * "count=<n> own=<n> uid=<bool> name=<bool> pkg=<bool> importance=<n>": ActivityManager.getRunningAppProcesses as SDK "am I the main process" checks read it: how many records, how many carry
     * Process.myPid(), whether every one has Process.myUid(), and the own record's processName (= ApplicationInfo.processName), pkgList (= the package) and importance; "null" for a null list.
     */
    private String processes() {
        try {
            java.util.List<android.app.ActivityManager.RunningAppProcessInfo> list =
                    ((android.app.ActivityManager) getSystemService(ACTIVITY_SERVICE)).getRunningAppProcesses();
            if (list == null) {
                return "null";
            }
            int own = 0;
            boolean uid = true;
            android.app.ActivityManager.RunningAppProcessInfo mine = null;
            for (android.app.ActivityManager.RunningAppProcessInfo i : list) {
                if (i.pid == android.os.Process.myPid()) {
                    own++;
                    mine = i;
                }
                uid &= i.uid == android.os.Process.myUid();
            }
            String rest = mine == null ? "" : " name=" + mine.processName.equals(getApplicationInfo().processName)
                    + " pkg=" + java.util.Arrays.equals(mine.pkgList, new String[] {getPackageName()}) + " importance=" + mine.importance;
            return "count=" + list.size() + " own=" + own + " uid=" + uid + rest;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "state=<int> ssid=<s> bssid=<s> mac=<s> netid=<int> supplicant=<name> rssi=<int> speed=<int> freq=<int> scans=<n> held=<bool> released=<bool>": WifiManager as an app reads it
     * (getWifiState, getConnectionInfo, getScanResults) and one multicast lock acquired and released (each call reaches the service; a refusal throws). "absent" when WifiManager is null (no `wifi` service).
     */
    private String wifi() {
        try {
            android.net.wifi.WifiManager wm = (android.net.wifi.WifiManager) getApplicationContext().getSystemService(WIFI_SERVICE);
            if (wm == null) {
                return "absent";
            }
            android.net.wifi.WifiInfo info = wm.getConnectionInfo();
            android.net.wifi.WifiManager.MulticastLock lock = wm.createMulticastLock("atl:test");
            lock.acquire();
            boolean held = lock.isHeld();
            lock.release();
            return "state=" + wm.getWifiState() + " ssid=" + info.getSSID() + " bssid=" + info.getBSSID()
                    + " mac=" + info.getMacAddress() + " netid=" + info.getNetworkId()
                    + " supplicant=" + info.getSupplicantState() + " rssi=" + info.getRssi()
                    + " speed=" + info.getLinkSpeed() + " freq=" + info.getFrequency()
                    + " scans=" + wm.getScanResults().size() + " held=" + held
                    + " released=" + !lock.isHeld();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    private String power() {
        try {
            android.os.PowerManager pm = (android.os.PowerManager) getSystemService(POWER_SERVICE);
            if (pm == null) {
                return "absent";
            }
            android.os.PowerManager.WakeLock wl = pm.newWakeLock(android.os.PowerManager.PARTIAL_WAKE_LOCK, "atl:test");
            wl.acquire();
            boolean held = wl.isHeld();
            wl.release();
            return "interactive=" + pm.isInteractive() + " powersave=" + pm.isPowerSaveMode()
                    + " partial=" + pm.isWakeLockLevelSupported(android.os.PowerManager.PARTIAL_WAKE_LOCK)
                    + " held=" + held + " released=" + !wl.isHeld();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "status=<int> callback=<int|none> headroom=<float> thresholds=<map|exception> headroomListener=<ok|exception> removed=<ok|exception>": PowerManager's thermal API as a game or ADPF library
     * calls it: getCurrentThermalStatus, addThermalStatusListener (the first onThermalStatusChanged, waited for up to 2 s), getThermalHeadroom(10), getThermalHeadroomThresholds,
     * addThermalHeadroomListener, removeThermalStatusListener. "absent" when PowerManager is null (it needs power and thermalservice); else what the status-listener add threw.
     */
    private String thermal() {
        try {
            android.os.PowerManager pm = (android.os.PowerManager) getSystemService(POWER_SERVICE);
            if (pm == null) {
                return "absent";
            }
            int status = pm.getCurrentThermalStatus();
            java.util.concurrent.CountDownLatch first = new java.util.concurrent.CountDownLatch(1);
            java.util.concurrent.atomic.AtomicInteger seen = new java.util.concurrent.atomic.AtomicInteger(-100);
            java.util.concurrent.Executor direct = new java.util.concurrent.Executor() {
                @Override
                public void execute(Runnable r) {
                    r.run();
                }
            };
            android.os.PowerManager.OnThermalStatusChangedListener listener = new android.os.PowerManager.OnThermalStatusChangedListener() {
                @Override
                public void onThermalStatusChanged(int s) {
                    if (seen.compareAndSet(-100, s)) {
                        first.countDown();
                    }
                }
            };
            pm.addThermalStatusListener(direct, listener);
            String callback = first.await(2, java.util.concurrent.TimeUnit.SECONDS) ? String.valueOf(seen.get()) : "none";
            float headroom = pm.getThermalHeadroom(10);
            String thresholds;
            try {
                thresholds = String.valueOf(pm.getThermalHeadroomThresholds());
            } catch (Throwable t) {
                thresholds = t.getClass().getSimpleName();
            }
            String headroomListener;
            try {
                pm.addThermalHeadroomListener(direct, new android.os.PowerManager.OnThermalHeadroomChangedListener() {
                    @Override
                    public void onThermalHeadroomChanged(float h, float f, int s, java.util.Map<Integer, Float> m) {
                    }
                });
                headroomListener = "ok";
            } catch (Throwable t) {
                headroomListener = t.getClass().getSimpleName();
            }
            String removed;
            try {
                pm.removeThermalStatusListener(listener);
                removed = "ok";
            } catch (Throwable t) {
                removed = t.getClass().getSimpleName();
            }
            return "status=" + status + " callback=" + callback + " headroom=" + headroom + " thresholds=" + thresholds
                    + " headroomListener=" + headroomListener + " removed=" + removed;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "present=<bool> level=<int> status=<int> plugged=<int> charging=<bool> capacity=<int> scale=<int>": the sticky ACTION_BATTERY_CHANGED read with a null receiver (its extras), BatteryManager.isCharging
     * and getIntProperty(BATTERY_PROPERTY_CAPACITY); "absent" when getSystemService returns null (BatteryManager needs batterystats and batteryproperties), "nosticky" when no sticky was sent; else what it threw.
     */
    private String battery() {
        try {
            android.os.BatteryManager bm = (android.os.BatteryManager) getSystemService(BATTERY_SERVICE);
            if (bm == null) {
                return "absent";
            }
            Intent sticky = registerReceiver(null, new android.content.IntentFilter(Intent.ACTION_BATTERY_CHANGED));
            if (sticky == null) {
                return "nosticky";
            }
            return "present=" + sticky.getBooleanExtra(android.os.BatteryManager.EXTRA_PRESENT, false)
                    + " level=" + sticky.getIntExtra(android.os.BatteryManager.EXTRA_LEVEL, -100)
                    + " status=" + sticky.getIntExtra(android.os.BatteryManager.EXTRA_STATUS, -100)
                    + " plugged=" + sticky.getIntExtra(android.os.BatteryManager.EXTRA_PLUGGED, -100)
                    + " charging=" + bm.isCharging()
                    + " capacity=" + bm.getIntProperty(android.os.BatteryManager.BATTERY_PROPERTY_CAPACITY)
                    + " scale=" + sticky.getIntExtra(android.os.BatteryManager.EXTRA_SCALE, -100);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * The account lifecycle (app.rs ACCOUNT rows and restart rows). No phase: a root with no account adds ACCOUNT_NAME with a password and a user-data key, and makes CLIENT_PACKAGE visible;
     * a root that holds it (a restart) checks the restored password and user data, then removes it. The visibility change is AccountChange's.
     * G6c: the same add (visible to CLIENT_PACKAGE) and remove of {@link Auth#FEATURE_ACCOUNT} of the non-custom type, the account of the session rows (`tok=`).
     * The fixture is the managing authenticator, so every call here is managed. "absent" when the manager is null.
     */
    private String accounts() {
        try {
            android.accounts.AccountManager am = (android.accounts.AccountManager) getSystemService(ACCOUNT_SERVICE);
            if (am == null) {
                return "absent";
            }
            android.accounts.Account a = new android.accounts.Account(ACCOUNT_NAME, AUTH_TYPE);
            android.accounts.Account tok = new android.accounts.Account(Auth.FEATURE_ACCOUNT, TOKENS_TYPE);
            int before = am.getAccountsByType(AUTH_TYPE).length;
            String head = "byType=" + before + " all=" + am.getAccounts().length + " types=" + am.getAuthenticatorTypes().length;
            if (before == 0) {
                Bundle extras = new Bundle();
                extras.putString(USER_DATA_KEY, USER_DATA_VALUE);
                boolean added = am.addAccountExplicitly(a, ACCOUNT_PASSWORD, extras);
                boolean visible = am.setAccountVisibility(a, CLIENT_PACKAGE, android.accounts.AccountManager.VISIBILITY_VISIBLE);
                boolean tokAdded = am.addAccountExplicitly(tok, null, null)
                        && am.setAccountVisibility(tok, CLIENT_PACKAGE, android.accounts.AccountManager.VISIBILITY_VISIBLE);
                // the add with a visibility map (addAccountExplicitlyWithVisibility): the hidden copy sees it, the client does not
                android.accounts.Account mapped = new android.accounts.Account(MAPPED_NAME, AUTH_TYPE);
                java.util.Map<String, Integer> map = new java.util.HashMap<>();
                map.put(HIDDEN_PACKAGE, android.accounts.AccountManager.VISIBILITY_VISIBLE);
                map.put(CLIENT_PACKAGE, android.accounts.AccountManager.VISIBILITY_NOT_VISIBLE);
                boolean mappedAdded = am.addAccountExplicitly(mapped, null, null, map);
                // getPackagesAndVisibilityForAccount: the stored map; getAccountsAndVisibilityForPackage: what the hidden copy resolves for each account of the type
                String pv;
                try {
                    java.util.Map<String, Integer> stored = am.getPackagesAndVisibilityForAccount(mapped);
                    pv = String.valueOf(stored.size() == 2 && VISIBLE.equals(stored.get(HIDDEN_PACKAGE)) && NOT_VISIBLE.equals(stored.get(CLIENT_PACKAGE)));
                } catch (Throwable t) {
                    pv = "threw " + t;
                }
                String av;
                try {
                    java.util.Map<android.accounts.Account, Integer> seen = am.getAccountsAndVisibilityForPackage(HIDDEN_PACKAGE, AUTH_TYPE);
                    av = String.valueOf(seen.size() == 2 && VISIBLE.equals(seen.get(mapped)) && USER_MANAGED_NOT_VISIBLE.equals(seen.get(a)));
                } catch (Throwable t) {
                    av = "threw " + t;
                }
                // setPassword drops the account's tokens (setPasswordInternal :2824)
                am.setAuthToken(a, "atl.tt", "atl-tv");
                boolean had = "atl-tv".equals(am.peekAuthToken(a, "atl.tt"));
                am.setPassword(a, "atl-pw2");
                boolean tokDropped = had && am.peekAuthToken(a, "atl.tt") == null && "atl-pw2".equals(am.getPassword(a));
                am.setPassword(a, ACCOUNT_PASSWORD);
                // a token for the client's invalidateAuthToken (its row in run B; run C checks it is gone)
                am.setAuthToken(a, INVALIDATE_TOKEN_TYPE, INVALIDATE_TOKEN);
                return head + " add=" + added + " pw=" + ACCOUNT_PASSWORD.equals(am.getPassword(a))
                        + " data=" + USER_DATA_VALUE.equals(am.getUserData(a, USER_DATA_KEY))
                        + " visible=" + visible + " after=" + am.getAccountsByType(AUTH_TYPE).length + " tok=" + tokAdded
                        + " mapped=" + mappedAdded + " pv=" + pv + " av=" + av + " tokdrop=" + tokDropped;
            }
            boolean pw = ACCOUNT_PASSWORD.equals(am.getPassword(a));
            boolean data = USER_DATA_VALUE.equals(am.getUserData(a, USER_DATA_KEY));
            java.util.Map<String, Integer> kept = am.getPackagesAndVisibilityForAccount(new android.accounts.Account(MAPPED_NAME, AUTH_TYPE));
            boolean mapKept = kept.size() == 2 && VISIBLE.equals(kept.get(HIDDEN_PACKAGE)) && NOT_VISIBLE.equals(kept.get(CLIENT_PACKAGE));
            boolean invalidated = am.peekAuthToken(a, INVALIDATE_TOKEN_TYPE) == null;
            boolean removed = am.removeAccountExplicitly(a);
            boolean tokRemoved = am.removeAccountExplicitly(tok);
            int left = am.getAccountsByType(AUTH_TYPE).length;
            removeThroughAuthenticator(am, new android.accounts.Account(MAPPED_NAME, AUTH_TYPE));
            return head + " pw=" + pw + " data=" + data + " removed=" + removed
                    + " after=" + left + " tok=" + tokRemoved + " mapkept=" + mapKept + " inv=" + invalidated;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * AccountManager.removeAccount (removeAccountAsUser :2334): the service asks this app's authenticator getAccountRemovalAllowed (AbstractAccountAuthenticator's default: true), then removes the account.
     * The bind of the authenticator runs on this app's main thread, so the call waits on a worker and the answer is logged from it (`account: async removed=<result> after=<accounts of the type left>`).
     */
    private void removeThroughAuthenticator(android.accounts.AccountManager am, android.accounts.Account account) {
        new Thread(() -> {
            String result;
            try {
                boolean removed = am.removeAccount(account, null, null).getResult();
                result = "removed=" + removed + " after=" + am.getAccountsByType(AUTH_TYPE).length;
            } catch (Throwable t) {
                result = "threw " + t;
            }
            Log.i("AtlTest", "account: async " + result);
        }, "atl-remove-account").start();
    }

    /** AccountManager.getAuthenticatorTypes (AccountAuthenticatorCache): each description as the installer read it, its package and whether its label, icon and preferences ids are this app's R ids; then the count. */
    private String authTypes() {
        try {
            android.accounts.AccountManager am = (android.accounts.AccountManager) getSystemService(ACCOUNT_SERVICE);
            if (am == null) {
                return "absent";
            }
            android.accounts.AuthenticatorDescription[] types = am.getAuthenticatorTypes();
            StringBuilder out = new StringBuilder("count=" + types.length);
            for (android.accounts.AuthenticatorDescription d : types) {
                out.append(" ").append(d.type).append(" pkg=").append(d.packageName)
                        .append(" label=").append(d.labelId == R.string.auth_label)
                        .append(" icon=").append(d.iconId == R.drawable.auth_icon)
                        .append(" prefs=").append(d.accountPreferencesId == R.string.auth_prefs)
                        .append(" customTokens=").append(d.customTokens);
            }
            return out.toString();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    private String location() {
        try {
            android.location.LocationManager manager = (android.location.LocationManager)
                    getSystemService(android.content.Context.LOCATION_SERVICE);
            return "enabled=" + manager.isLocationEnabled();
        } catch (Throwable t) {
            return "threw=" + t.getClass().getSimpleName();
        }
    }

    /** PowerManager.isIgnoringBatteryOptimizations for the fixture itself (PowerExemptionManager over the deviceidle service). "absent" when DeviceIdleManager is null (service not published). */
    private String deviceIdle() {
        try {
            if (getSystemService("deviceidle") == null) {
                return "absent";
            }
            android.os.PowerManager pm = (android.os.PowerManager) getSystemService(POWER_SERVICE);
            return "ignoring=" + pm.isIgnoringBatteryOptimizations(getPackageName());
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** "uid=<long> total=<long>": TrafficStats for the app's own uid and the device total (TrafficStats.init ran in handleBindApplication); "absent" when NetworkStatsManager is null; else what it threw. */
    private String netstats() {
        try {
            if (getSystemService(NETWORK_STATS_SERVICE) == null) {
                return "absent";
            }
            return "uid=" + android.net.TrafficStats.getUidRxBytes(android.os.Process.myUid())
                    + " total=" + android.net.TrafficStats.getTotalRxBytes();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "device=1 setup=1" once Settings.Global.DEVICE_PROVISIONED and Settings.Secure.USER_SETUP_COMPLETE both read 1. Polled: the boot's HOME start of Provision, which sets them, runs beside this
     * app's own start. No bound of its own: the gate's watch gives up on a line that never comes.
     */
    private void provisioned() {
        final android.os.Handler h = new android.os.Handler(android.os.Looper.getMainLooper());
        h.post(new Runnable() {
            @Override public void run() {
                int device = android.provider.Settings.Global.getInt(getContentResolver(), android.provider.Settings.Global.DEVICE_PROVISIONED, 0);
                int setup = android.provider.Settings.Secure.getInt(getContentResolver(), "user_setup_complete", 0); // Settings.Secure.USER_SETUP_COMPLETE, hidden from the SDK
                if (device == 1 && setup == 1) {
                    Log.i("AtlTest", "provisioned: device=" + device + " setup=" + setup);
                } else {
                    h.postDelayed(this, PROVISIONED_POLL_MS);
                }
            }
        });
    }

    private static final long PROVISIONED_POLL_MS = 100;

    /** JobIntentService's path: enqueue the same job twice (its work joins one job), read it back, cancel it; a job naming an activity as its service is refused. "absent" when getSystemService returns null. */
    /** JobIntentService's run: one work item for AtlJob.WORK_JOB, which AtlJob drains and logs (`jobrun:`). A failure to enqueue shows as the absent line. */
    private void jobRun() {
        try {
            android.app.job.JobScheduler js = (android.app.job.JobScheduler) getSystemService(JOB_SCHEDULER_SERVICE);
            if (js != null) {
                js.enqueue(new android.app.job.JobInfo.Builder(AtlJob.WORK_JOB, new android.content.ComponentName(this, AtlJob.class)).setOverrideDeadline(0).build(),
                        new android.app.job.JobWorkItem(new Intent("atl.test.WORK")));
            }
        } catch (Throwable t) {
            Log.i("AtlTest", "jobrun: threw " + t);
        }
    }

    /** bindService(AtlBound, BIND_AUTO_CREATE): onServiceConnected calls the service's binder (`bound:`), then unbinds, which reaches AtlBound.onUnbind (`unbind:`). Returns bindService's answer. */
    private String bound() {
        try {
            Intent intent = new Intent("atl.test.BIND").setClass(this, AtlBound.class);
            boolean ok = bindService(intent, new android.content.ServiceConnection() {
                @Override
                public void onServiceConnected(android.content.ComponentName name, android.os.IBinder service) {
                    String answer;
                    android.os.Parcel data = android.os.Parcel.obtain();
                    android.os.Parcel reply = android.os.Parcel.obtain();
                    try {
                        service.transact(android.os.IBinder.FIRST_CALL_TRANSACTION, data, reply, 0);
                        answer = String.valueOf(reply.readInt());
                    } catch (Throwable t) {
                        answer = "threw " + t;
                    } finally {
                        data.recycle();
                        reply.recycle();
                    }
                    Log.i("AtlTest", "bound: connected=" + name.getClassName() + " answer=" + answer);
                    unbindService(this);
                }

                @Override
                public void onServiceDisconnected(android.content.ComponentName name) {
                    Log.i("AtlTest", "bound-lost: " + name.getClassName());
                }
            }, BIND_AUTO_CREATE);
            return "bindService=" + ok;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** bindService(Intent atl.test.BIND with setPackage: implicit, no component), BIND_AUTO_CREATE: onServiceConnected logs the connected class with bindService's answer, then unbinds (`bindimplicit:`). */
    private void bindImplicit() {
        final boolean[] answer = {false};
        try {
            Intent intent = new Intent("atl.test.BIND").setPackage(getPackageName());
            answer[0] = bindService(intent, new android.content.ServiceConnection() {
                @Override
                public void onServiceConnected(android.content.ComponentName name, android.os.IBinder service) {
                    Log.i("AtlTest", "bindimplicit: bindService=" + answer[0] + " connected=" + name.getClassName());
                    unbindService(this);
                }

                @Override
                public void onServiceDisconnected(android.content.ComponentName name) {
                    Log.i("AtlTest", "bindimplicit-lost: " + name.getClassName());
                }
            }, BIND_AUTO_CREATE);
            if (!answer[0]) {
                Log.i("AtlTest", "bindimplicit: bindService=false connected=none");
            }
        } catch (Throwable t) {
            Log.i("AtlTest", "bindimplicit: threw " + t);
        }
    }

    /** bindService to the absent com.android.vending (Play billing's implicit-with-package Intent, then explicit), unbindService at once: AOSP answers false (bindServiceLocked found nothing: 0),
     * never calls the connection, and unbind finds the dispatcher bindServiceCommon registered before asking ActivityManager. Logged from a main-thread post so a queued callback is seen. */
    private void bindMissing() {
        final boolean[] called = {false};
        String r;
        try {
            android.content.ServiceConnection[] conns = new android.content.ServiceConnection[2];
            for (int i = 0; i < conns.length; i++) {
                conns[i] = new android.content.ServiceConnection() {
                    @Override
                    public void onServiceConnected(android.content.ComponentName name, android.os.IBinder service) {
                        called[0] = true;
                    }

                    @Override
                    public void onServiceDisconnected(android.content.ComponentName name) {
                        called[0] = true;
                    }

                    @Override
                    public void onNullBinding(android.content.ComponentName name) {
                        called[0] = true;
                    }
                };
            }
            r = "bindService=" + bindService(new Intent("com.android.vending.billing.InAppBillingService.BIND").setPackage("com.android.vending"), conns[0], BIND_AUTO_CREATE);
            r += " explicit=" + bindService(new Intent().setClassName("com.android.vending", "com.android.vending.billing.InAppBillingService"), conns[1], BIND_AUTO_CREATE);
            for (android.content.ServiceConnection c : conns) {
                unbindService(c);
            }
            r += " unbind=ok";
        } catch (Throwable t) {
            r = "threw " + t;
        }
        final String line = r;
        new android.os.Handler(android.os.Looper.getMainLooper()).post(new Runnable() {
            @Override
            public void run() {
                Log.i("AtlTest", "bindmissing: " + line + " called=" + called[0]);
            }
        });
    }

    /** queryIntentServices: the fixture's own atl.test.BIND service (AtlBound), then Play billing's Intent to the absent com.android.vending (empty, as on a device without Play). */
    private String queryServices() {
        try {
            java.util.List<android.content.pm.ResolveInfo> own = getPackageManager().queryIntentServices(new Intent("atl.test.BIND").setPackage(getPackageName()), 0);
            java.util.List<android.content.pm.ResolveInfo> billing = getPackageManager().queryIntentServices(
                    new Intent("com.android.vending.billing.InAppBillingService.BIND").setPackage("com.android.vending"), 0);
            String r = "own=" + own.size();
            for (android.content.pm.ResolveInfo ri : own) {
                r += " " + ri.serviceInfo.name;
            }
            return r + " billing=" + billing.size();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** Both delivery kinds, one alarm each, due ALARM_DELAY_MS after the set: an RTC_WAKEUP PendingIntent broadcast to the receiver registered for ALARM_ACTION, and an ELAPSED_REALTIME OnAlarmListener on the main Looper. */
    private static final String ALARM_ACTION = "atl.test.ALARM";
    private static final long ALARM_DELAY_MS = 100;
    private int alarmBroadcasts;
    private int alarmListeners;
    /** The cancel row (alarmcancel): this action's alarm is cancelled at once, due ALARM_DELAY_MS after its set; the fence broadcast is due ALARM_FENCE_MS after its set, later than that. */
    private static final String ALARM_CANCEL_ACTION = "atl.test.ALARM_CANCEL";
    private static final String ALARM_FENCE_ACTION = "atl.test.ALARM_FENCE";
    private static final long ALARM_FENCE_MS = 600;
    private int alarmCancelledFired;

    private void alarms() {
        registerReceiver(new android.content.BroadcastReceiver() {
            @Override
            public void onReceive(android.content.Context context, Intent intent) {
                alarmBroadcasts++;
                reportAlarms();
            }
        }, new android.content.IntentFilter(ALARM_ACTION), android.content.Context.RECEIVER_NOT_EXPORTED);
        android.app.AlarmManager am = (android.app.AlarmManager) getSystemService(ALARM_SERVICE);
        android.app.PendingIntent pi = android.app.PendingIntent.getBroadcast(
                this, 0, new Intent(ALARM_ACTION), android.app.PendingIntent.FLAG_IMMUTABLE);
        am.set(android.app.AlarmManager.RTC_WAKEUP, System.currentTimeMillis() + ALARM_DELAY_MS, pi);
        am.set(android.app.AlarmManager.ELAPSED_REALTIME,
                android.os.SystemClock.elapsedRealtime() + ALARM_DELAY_MS, "atl.test",
                new android.app.AlarmManager.OnAlarmListener() {
                    @Override
                    public void onAlarm() {
                        alarmListeners++;
                        reportAlarms();
                    }
                },
                new android.os.Handler(getMainLooper()));
        // cancel before due, on the public Binder path (AlarmManager.cancel -> IAlarmManager.remove): the cancelled alarm must never deliver. The fence is the absence proof:
        // a delivery of the cancelled alarm would have come before the fence, which is due later than it.
        registerReceiver(new android.content.BroadcastReceiver() {
            @Override
            public void onReceive(android.content.Context context, Intent intent) {
                alarmCancelledFired++;
            }
        }, new android.content.IntentFilter(ALARM_CANCEL_ACTION), android.content.Context.RECEIVER_NOT_EXPORTED);
        android.app.PendingIntent cancelled = android.app.PendingIntent.getBroadcast(
                this, 1, new Intent(ALARM_CANCEL_ACTION), android.app.PendingIntent.FLAG_IMMUTABLE);
        am.set(android.app.AlarmManager.RTC_WAKEUP, System.currentTimeMillis() + ALARM_DELAY_MS, cancelled);
        am.cancel(cancelled);
        // the fence: a later PendingIntent delivery, which also proves this delivery path works; the cancelled alarm's absence is judged when it arrives
        registerReceiver(new android.content.BroadcastReceiver() {
            @Override
            public void onReceive(android.content.Context context, Intent intent) {
                Log.i("AtlTest", "alarmcancel: cancelled-fired=" + alarmCancelledFired + " fence=1");
            }
        }, new android.content.IntentFilter(ALARM_FENCE_ACTION), android.content.Context.RECEIVER_NOT_EXPORTED);
        android.app.PendingIntent fence = android.app.PendingIntent.getBroadcast(
                this, 2, new Intent(ALARM_FENCE_ACTION), android.app.PendingIntent.FLAG_IMMUTABLE);
        am.set(android.app.AlarmManager.RTC_WAKEUP, System.currentTimeMillis() + ALARM_FENCE_MS, fence);
    }

    /** The alarm line once both kinds have fired: exactly one delivery of each. */
    private void reportAlarms() {
        if (alarmBroadcasts == 1 && alarmListeners == 1) {
            Log.i("AtlTest", "alarm: broadcast=1 listener=1");
        }
    }

    /** Main.started: starts AtlStarted's chain (app.rs LOG_LINES startservice, stopservice, stopself). The service logs each row itself. */
    private void started() {
        startService(new Intent(this, AtlStarted.class).setAction(AtlStarted.ACTION_START));
    }

    /** Main.stickyStart: starts AtlSticky (START_STICKY) and AtlNotSticky (START_NOT_STICKY), each in its own process; app.rs's STICKY case ends both and reads what follows. */
    private void stickyStart() {
        startService(new Intent(this, AtlSticky.class).setAction("atl.test.STICKY"));
        startService(new Intent(this, AtlNotSticky.class).setAction("atl.test.NOTSTICKY"));
    }

    /** Main.crashStart: starts AtlCrash (`:crash`), which crashes at every start; app.rs's CRASH case reads the services' restart delays. */
    private void crashStart() {
        startService(new Intent(this, AtlCrash.class).setAction("atl.test.CRASH"));
    }

    /** Main.foregroundStarts: starts AtlFgs (dataSync, `:fgs`), AtlFgsNoType (no type, main process) and AtlFgsSilent (never startForeground, `:fgstimeout`); app.rs's FGS rows read what follows. */
    private void foregroundStarts() {
        startForegroundService(new Intent(this, AtlFgs.class));
        startForegroundService(new Intent(this, AtlFgsNoType.class));
        startForegroundService(new Intent(this, AtlFgsSilent.class));
    }

    private String jobs() {
        try {
            android.app.job.JobScheduler js = (android.app.job.JobScheduler) getSystemService(JOB_SCHEDULER_SERVICE);
            if (js == null) {
                return "absent";
            }
            android.app.job.JobInfo job = new android.app.job.JobInfo.Builder(7, new android.content.ComponentName(this, AtlJob.class)).setOverrideDeadline(0).build();
            int first = js.enqueue(job, new android.app.job.JobWorkItem(new Intent("atl.test.JOB")));
            int again = js.enqueue(job, new android.app.job.JobWorkItem(new Intent("atl.test.JOB")));
            boolean pending = js.getPendingJob(7) != null;
            int count = js.getAllPendingJobs().size();
            js.cancel(7);
            boolean cancelled = js.getPendingJob(7) == null;
            String rejected;
            try {
                js.schedule(new android.app.job.JobInfo.Builder(8, new android.content.ComponentName(this, Main.class)).setOverrideDeadline(0).build());
                rejected = "none";
            } catch (Throwable t) {
                rejected = t.getClass().getSimpleName();
            }
            return "enqueue=" + first + " again=" + again + " pending=" + pending + " count=" + count + " cancelled=" + cancelled + " rejected=" + rejected;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * The global configuration changed while Main runs (the manifest declares configChanges=uiMode, so the activity is told, not relaunched): the live uiMode line app.rs judges when the desktop's colour scheme flips.
     * Only a uiMode change is logged, so other changes (display) add no line.
     */
    @Override
    public void onConfigurationChanged(android.content.res.Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        if (newConfig.uiMode != lastUiMode) {
            lastUiMode = newConfig.uiMode;
            Log.i("AtlTest", "uimode-live: " + uiMode());
        }
    }

    /** The uiMode of the Configuration Main last saw (onCreate's, then each change [onConfigurationChanged] logged). */
    private int lastUiMode = 0;

    /** UiModeManager's mode type and night mode, and the uiMode of the app's Configuration they must agree with; "absent" when getSystemService returns null; else what it threw. */
    private String uiMode() {
        try {
            android.app.UiModeManager um = (android.app.UiModeManager) getSystemService(UI_MODE_SERVICE);
            if (um == null) {
                return "absent";
            }
            return "type=" + um.getCurrentModeType() + " night=" + um.getNightMode() + " config=" + getResources().getConfiguration().uiMode;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * LocaleManager: the fixture's own app locales (none set: the empty list, printed "[]"); the system locales, "config" when they equal the app Configuration's (one source), else their tags;
     * another package's app locales without READ_APP_SPECIFIC_LOCALES ("android") and an unknown package's, each what it threw. "absent" when getSystemService returns null; else what it threw.
     */
    /** One raw AIDL transaction on a service found by name: the exception class name when the reply carries one, else the int that follows ("ok" for a void reply). code = the method's 1-based position in the AIDL file. */
    private static String rawCall(String service, String descriptor, int code, int... args) throws Exception {
        android.os.IBinder b = (android.os.IBinder) Class.forName("android.os.ServiceManager").getMethod("getService", String.class).invoke(null, service);
        android.os.Parcel d = android.os.Parcel.obtain();
        android.os.Parcel r = android.os.Parcel.obtain();
        try {
            d.writeInterfaceToken(descriptor);
            for (int a : args) {
                d.writeInt(a);
            }
            b.transact(android.os.IBinder.FIRST_CALL_TRANSACTION + code - 1, d, r, 0);
            r.readException();
            return r.dataAvail() >= 4 ? String.valueOf(r.readInt()) : "ok";
        } catch (Throwable t) {
            return t.getClass().getSimpleName();
        } finally {
            d.recycle();
            r.recycle();
        }
    }

    /** network_management (INetworkManagementService, found by name as StrictMode does): isBandwidthControlEnabled, listInterfaces and the own-uid setUidCleartextNetworkPolicy. "absent" without the service. */
    private String networkManagement() {
        try {
            if (Class.forName("android.os.ServiceManager").getMethod("getService", String.class).invoke(null, "network_management") == null) {
                return "absent";
            }
            String d = "android.os.INetworkManagementService";
            return "bandwidth=" + rawCall("network_management", d, 22) + " list=" + rawCall("network_management", d, 3)
                    + " own=" + rawCall("network_management", d, 21, android.os.Process.myUid(), 0);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** time_zone_detector: the manager SystemServiceRegistry builds (null without the service) and getCapabilitiesAndConfig, which enforces MANAGE_TIME_AND_ZONE_DETECTION. */
    private String timeZoneDetector() {
        try {
            if (getSystemService("time_zone_detector") == null) {
                return "absent";
            }
            return "manager=yes capabilities=" + rawCall("time_zone_detector", "android.app.timezonedetector.ITimeZoneDetectorService", 1);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** time_detector: the manager SystemServiceRegistry builds (null without the service) and getCapabilitiesAndConfig, which enforces MANAGE_TIME_AND_ZONE_DETECTION. */
    private String timeDetector() {
        try {
            if (getSystemService("time_detector") == null) {
                return "absent";
            }
            return "manager=yes capabilities=" + rawCall("time_detector", "android.app.timedetector.ITimeDetectorService", 1);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    private String locales() {
        try {
            android.app.LocaleManager lm = getSystemService(android.app.LocaleManager.class);
            if (lm == null) {
                return "absent";
            }
            String app = "[" + lm.getApplicationLocales().toLanguageTags() + "]";
            String system = lm.getSystemLocales().toLanguageTags();
            String config = getResources().getConfiguration().getLocales().toLanguageTags();
            return "app=" + app + " system=" + (system.equals(config) ? "config" : system) + " other=" + localesOf(lm, "android") + " unknown=" + localesOf(lm, "com.example.absent");
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * ShortcutManager: limits (max per activity; icon "dp96" when it is 96 dp at this display's density, else the px; whether rate limiting is active = no calls left), pinning support, then set [a, b], add [c], the dynamic list as
     * id:rank in the order returned, the pinned list's size, removeDynamicShortcuts [b] and the list again, 16 shortcuts set at once (what it threw), the service asked for package "android"'s shortcuts
     * (what it threw), requestPinShortcut, removeAllDynamicShortcuts and the count left. "absent" when getSystemService returns null; else what it threw.
     */
    private String shortcuts() {
        try {
            android.content.pm.ShortcutManager sm = getSystemService(android.content.pm.ShortcutManager.class);
            if (sm == null) {
                return "absent";
            }
            int icon = sm.getIconMaxWidth();
            String iconText = icon == (int) (96 * getResources().getDisplayMetrics().density) ? "dp96" : Integer.toString(icon);
            String head = "max=" + sm.getMaxShortcutCountPerActivity() + " icon=" + iconText + " limited=" + sm.isRateLimitingActive()
                    + " pinSupported=" + sm.isRequestPinShortcutSupported();
            boolean set = sm.setDynamicShortcuts(java.util.Arrays.asList(shortcut("a"), shortcut("b")));
            boolean add = sm.addDynamicShortcuts(java.util.Collections.singletonList(shortcut("c")));
            String dyn = shortcutIds(sm.getDynamicShortcuts());
            int pinned = sm.getPinnedShortcuts().size();
            sm.removeDynamicShortcuts(java.util.Collections.singletonList("b"));
            String afterRemove = shortcutIds(sm.getShortcuts(android.content.pm.ShortcutManager.FLAG_MATCH_DYNAMIC));
            String over;
            try {
                java.util.List<android.content.pm.ShortcutInfo> many = new java.util.ArrayList<>();
                for (int i = 0; i < 16; i++) {
                    many.add(shortcut("m" + i));
                }
                over = "returned " + sm.setDynamicShortcuts(many);
            } catch (Throwable t) {
                over = t.getClass().getSimpleName();
            }
            String other;
            try {
                // ShortcutManager only names the context's own package, so the service is asked directly: IShortcutService.getShortcuts("android", FLAG_MATCH_DYNAMIC, user 0)
                android.os.IBinder b = (android.os.IBinder) Class.forName("android.os.ServiceManager").getMethod("getService", String.class).invoke(null, "shortcut");
                Object svc = Class.forName("android.content.pm.IShortcutService$Stub").getMethod("asInterface", android.os.IBinder.class).invoke(null, b);
                other = "returned " + svc.getClass().getMethod("getShortcuts", String.class, int.class, int.class).invoke(svc, "android", android.content.pm.ShortcutManager.FLAG_MATCH_DYNAMIC, 0);
            } catch (java.lang.reflect.InvocationTargetException t) {
                other = t.getCause().getClass().getSimpleName();
            } catch (Throwable t) {
                other = t.getClass().getSimpleName();
            }
            boolean pin = sm.requestPinShortcut(shortcut("p"), null);
            sm.removeAllDynamicShortcuts();
            int left = sm.getDynamicShortcuts().size();
            return head + " set=" + set + " add=" + add + " dynamic=" + dyn + " pinned=" + pinned + " removed=" + afterRemove + " over=" + over + " other=" + other + " pin=" + pin + " removeAll=" + left;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** A dynamic shortcut `id` to this activity: label and intent, no rank, no icon. */
    private android.content.pm.ShortcutInfo shortcut(String id) {
        return new android.content.pm.ShortcutInfo.Builder(this, id).setShortLabel("label " + id).setIntent(new android.content.Intent(android.content.Intent.ACTION_VIEW).setClass(this, Main.class)).build();
    }

    /** "id:rank,..." in list order; "-" for an empty list. */
    private static String shortcutIds(java.util.List<android.content.pm.ShortcutInfo> list) {
        StringBuilder b = new StringBuilder();
        for (android.content.pm.ShortcutInfo s : list) {
            b.append(b.length() == 0 ? "" : ",").append(s.getId()).append(':').append(s.getRank());
        }
        return b.length() == 0 ? "-" : b.toString();
    }

    /** getApplicationLocales(package): "[tags]", else the simple name of what it threw. */
    private static String localesOf(android.app.LocaleManager lm, String pkg) {
        try {
            return "[" + lm.getApplicationLocales(pkg).toLanguageTags() + "]";
        } catch (Throwable t) {
            return t.getClass().getSimpleName();
        }
    }

    /** UserManager.isProfile / isManagedProfile for the process user (the full system user: not a profile, so both false); getProfileType's answer is what the services' counter shows. */
    private String userProfile() {
        try {
            android.os.UserManager um = getSystemService(android.os.UserManager.class);
            if (um == null) {
                return "absent";
            }
            return "profile=" + um.isProfile() + " managed=" + um.isManagedProfile();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** PackageManager.getReceiverInfo of the fixture's declared AtlReceiver (its name and exported flag) and of an undeclared class (NameNotFoundException, ApplicationPackageManager on a null answer). */
    private String receiverInfo() {
        android.content.pm.PackageManager pm = getPackageManager();
        String own;
        try {
            android.content.pm.ActivityInfo ai = pm.getReceiverInfo(new android.content.ComponentName(this, AtlReceiver.class), 0);
            own = ai.name + " exported=" + ai.exported;
        } catch (Throwable t) {
            own = "threw " + t.getClass().getSimpleName();
        }
        String missing;
        try {
            pm.getReceiverInfo(new android.content.ComponentName(this, "com.example.atltest.NoSuchReceiver"), 0);
            missing = "found";
        } catch (Throwable t) {
            missing = t.getClass().getSimpleName();
        }
        return "own=" + own + " missing=" + missing;
    }

    /** True when getReceiverInfo finds the fixture's receiver `cls` for flags 0 (a disabled one is NameNotFoundException). */
    private boolean resolves(Class<?> cls) {
        try {
            getPackageManager().getReceiverInfo(new android.content.ComponentName(this, cls), 0);
            return true;
        } catch (android.content.pm.PackageManager.NameNotFoundException e) {
            return false;
        }
    }

    /** The exception setComponentEnabledSetting(DISABLED, DONT_KILL_APP) throws for `c`, or `none`. */
    private String setRefused(android.content.ComponentName c) {
        try {
            getPackageManager().setComponentEnabledSetting(c, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DISABLED, android.content.pm.PackageManager.DONT_KILL_APP);
            return "none";
        } catch (Throwable t) {
            return t.getClass().getSimpleName();
        }
    }

    /**
     * PackageManager component state (app.rs LOG_LINES componentstate): AtlStateReceiver's state, DISABLED (DONT_KILL_APP) then resolved, an explicit broadcast sent to it (must not arrive: n=1),
     * DEFAULT and resolved, a second broadcast (n=2, logged by AtlStateReceiver: componentstate-receive); the manifest-disabled AtlOffReceiver ENABLED and resolved, then DEFAULT; an undeclared class and
     * another package's component refused. Every state ends DEFAULT, so a data root reused by the next run starts the same.
     */
    private String componentState() {
        android.content.pm.PackageManager pm = getPackageManager();
        android.content.ComponentName state = new android.content.ComponentName(this, AtlStateReceiver.class);
        android.content.ComponentName off = new android.content.ComponentName(this, AtlOffReceiver.class);
        int dontKill = android.content.pm.PackageManager.DONT_KILL_APP;
        StringBuilder s = new StringBuilder();
        try {
            s.append("get0=").append(pm.getComponentEnabledSetting(state));
            pm.setComponentEnabledSetting(state, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DISABLED, dontKill);
            s.append(" disable=").append(pm.getComponentEnabledSetting(state));
            s.append(" resolve=").append(resolves(AtlStateReceiver.class) ? 1 : 0);
            sendBroadcast(new Intent().setComponent(state).putExtra("n", 1));
            pm.setComponentEnabledSetting(state, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DEFAULT, dontKill);
            s.append(" default=").append(pm.getComponentEnabledSetting(state));
            s.append(" resolve2=").append(resolves(AtlStateReceiver.class) ? 1 : 0);
            sendBroadcast(new Intent().setComponent(state).putExtra("n", 2));
            s.append(" off=").append(resolves(AtlOffReceiver.class) ? 1 : 0);
            pm.setComponentEnabledSetting(off, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_ENABLED, dontKill);
            s.append(" enable=").append(pm.getComponentEnabledSetting(off));
            s.append(" offresolve=").append(resolves(AtlOffReceiver.class) ? 1 : 0);
            pm.setComponentEnabledSetting(off, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DEFAULT, dontKill);
            s.append(" offdefault=").append(resolves(AtlOffReceiver.class) ? 1 : 0);
        } catch (Throwable t) {
            s.append(" threw ").append(t);
        }
        s.append(" unknown=").append(setRefused(new android.content.ComponentName(this, "com.example.atltest.NoSuchReceiver")));
        s.append(" other=").append(setRefused(new android.content.ComponentName("android", "com.android.internal.app.ResolverActivity")));
        return s.toString();
    }

    /**
     * PackageManager.setComponentEnabledSettings, the list form (app.rs LOG_LINES componentstatelist): an empty list refused (IllegalArgumentException); AtlStateReceiver DISABLED and the
     * manifest-disabled AtlOffReceiver ENABLED in one call, both read back and resolved; then both DEFAULT, read back. Every state ends DEFAULT.
     */
    private String componentStateList() {
        android.content.pm.PackageManager pm = getPackageManager();
        android.content.ComponentName state = new android.content.ComponentName(this, AtlStateReceiver.class);
        android.content.ComponentName off = new android.content.ComponentName(this, AtlOffReceiver.class);
        int dontKill = android.content.pm.PackageManager.DONT_KILL_APP;
        StringBuilder s = new StringBuilder();
        try {
            s.append("empty=");
            try {
                pm.setComponentEnabledSettings(new java.util.ArrayList<android.content.pm.PackageManager.ComponentEnabledSetting>());
                s.append("none");
            } catch (IllegalArgumentException e) {
                s.append("IllegalArgumentException");
            }
            pm.setComponentEnabledSettings(java.util.Arrays.asList(
                new android.content.pm.PackageManager.ComponentEnabledSetting(state, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DISABLED, dontKill),
                new android.content.pm.PackageManager.ComponentEnabledSetting(off, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_ENABLED, dontKill)));
            s.append(" disable=").append(pm.getComponentEnabledSetting(state));
            s.append(" resolve=").append(resolves(AtlStateReceiver.class) ? 1 : 0);
            s.append(" enable=").append(pm.getComponentEnabledSetting(off));
            s.append(" offresolve=").append(resolves(AtlOffReceiver.class) ? 1 : 0);
            pm.setComponentEnabledSettings(java.util.Arrays.asList(
                new android.content.pm.PackageManager.ComponentEnabledSetting(state, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DEFAULT, dontKill),
                new android.content.pm.PackageManager.ComponentEnabledSetting(off, android.content.pm.PackageManager.COMPONENT_ENABLED_STATE_DEFAULT, dontKill)));
            s.append(" default=").append(pm.getComponentEnabledSetting(state));
            s.append(" resolve2=").append(resolves(AtlStateReceiver.class) ? 1 : 0);
            s.append(" offdefault=").append(resolves(AtlOffReceiver.class) ? 1 : 0);
        } catch (Throwable t) {
            s.append(" threw ").append(t);
        }
        return s.toString();
    }

    /** PackageManager.getPackageInstaller's session queries with no install session on the device: getMySessions and getAllSessions empty, getSessionInfo(1) null. */
    private String installerSessions() {
        try {
            android.content.pm.PackageInstaller pi = getPackageManager().getPackageInstaller();
            return "my=" + pi.getMySessions().size() + " all=" + pi.getAllSessions().size() + " info=" + pi.getSessionInfo(1);
        } catch (Throwable t) {
            return "threw " + t.getClass().getSimpleName();
        }
    }

    /**
     * A store's install session: the params a store sets (every public setter it uses, the app icon included), createSession, the session as getSessionInfo and both lists answer it and its
     * callback hears it, abandonSession. Logs what openSession + openWrite meet on the way as `session-write:`.
     */
    private String storeSession() {
        try {
            android.content.pm.PackageInstaller pi = getPackageManager().getPackageInstaller();
            android.os.HandlerThread thread = new android.os.HandlerThread("session-callback");
            thread.start();
            SessionEvents events = new SessionEvents();
            pi.registerSessionCallback(events, new android.os.Handler(thread.getLooper()));
            android.content.pm.PackageInstaller.SessionParams params = new android.content.pm.PackageInstaller.SessionParams(
                    android.content.pm.PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            params.setAppPackageName("com.example.atlstored");
            params.setAppLabel("Stored");
            params.setAppIcon(Bitmap.createBitmap(8, 8, Bitmap.Config.ARGB_8888));
            params.setSize(123456);
            params.setInstallReason(android.content.pm.PackageManager.INSTALL_REASON_USER);
            params.setInstallScenario(android.content.pm.PackageManager.INSTALL_SCENARIO_FAST);
            params.setInstallLocation(android.content.pm.PackageInfo.INSTALL_LOCATION_AUTO);
            params.setPackageSource(android.content.pm.PackageInstaller.PACKAGE_SOURCE_STORE);
            params.setRequireUserAction(android.content.pm.PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
            params.setInstallerPackageName(getPackageName());
            params.setOriginatingUid(android.os.Process.myUid());
            params.setOriginatingUri(android.net.Uri.parse("https://example.com/from"));
            params.setReferrerUri(new android.net.Uri.Builder().scheme("https").authority("example.com").path("ref").build());
            params.setAutoRevokePermissionsMode(true);
            params.setWhitelistedRestrictedPermissions(java.util.Collections.<String>emptySet());
            params.setApplicationEnabledSettingPersistent();
            params.setDontKillApp(false);
            params.setRequestUpdateOwnership(true);
            int id = pi.createSession(params);
            android.content.pm.PackageInstaller.SessionInfo info = pi.getSessionInfo(id);
            String out = "id>0=" + (id > 0) + " pkg=" + info.getAppPackageName() + " label=" + info.getAppLabel()
                    + " installer=" + info.getInstallerPackageName() + " mine=" + (info.getInstallerUid() == android.os.Process.myUid())
                    + " mode=" + info.getMode() + " size=" + info.getSize() + " reason=" + info.getInstallReason()
                    + " source=" + info.getPackageSource() + " action=" + info.getRequireUserAction() + " originating=" + info.getOriginatingUri()
                    + " referrer=" + info.getReferrerUri() + " active=" + info.isActive() + " sealed=" + info.isSealed()
                    + " my=" + pi.getMySessions().size() + " all=" + pi.getAllSessions().size();
            Log.i("AtlTest", "session-write: " + sessionWrite(pi, id));
            pi.abandonSession(id);
            out += " abandoned info=" + pi.getSessionInfo(id) + " my=" + pi.getMySessions().size();
            out += " created=" + events.created.tryAcquire(5, java.util.concurrent.TimeUnit.SECONDS)
                    + " finished=" + events.finished.tryAcquire(5, java.util.concurrent.TimeUnit.SECONDS) + ":" + events.success;
            pi.unregisterSessionCallback(events);
            thread.quitSafely();
            return out;
        } catch (Throwable t) {
            Log.w("AtlTest", "session", t);
            return "threw " + t;
        }
    }

    private static String sessionWrite(android.content.pm.PackageInstaller pi, int id) {
        try (android.content.pm.PackageInstaller.Session session = pi.openSession(id);
                java.io.OutputStream apk = session.openWrite("base.apk", 0, 4)) {
            apk.write(new byte[] {'P', 'K', 3, 4});
            session.fsync(apk);
            return "written";
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    private static final class SessionEvents extends android.content.pm.PackageInstaller.SessionCallback {
        final java.util.concurrent.Semaphore created = new java.util.concurrent.Semaphore(0);
        final java.util.concurrent.Semaphore finished = new java.util.concurrent.Semaphore(0);
        volatile boolean success = true;

        @Override
        public void onCreated(int sessionId) {
            created.release();
        }

        @Override
        public void onBadgingChanged(int sessionId) {
        }

        @Override
        public void onActiveChanged(int sessionId, boolean active) {
        }

        @Override
        public void onProgressChanged(int sessionId, float progress) {
        }

        @Override
        public void onFinished(int sessionId, boolean ok) {
            success = ok;
            finished.release();
        }
    }

    /** AudioManager's device view: the output devices' types (getDevices, from the policy's port list), whether any input exists, and the A2DP check (AudioSystem.getDeviceConnectionState). */
    private String audioDevices() {
        try {
            AudioManager am = getSystemService(AudioManager.class);
            StringBuilder types = new StringBuilder();
            for (android.media.AudioDeviceInfo d : am.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                types.append(types.length() == 0 ? "" : ",").append(d.getType()).append(d.isSink() ? "" : "!sink");
            }
            return "outputs=[" + types + "] inputs=" + am.getDevices(AudioManager.GET_DEVICES_INPUTS).length + " a2dp=" + am.isBluetoothA2dpOn();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** NotificationManager.getCurrentInterruptionFilter: Do Not Disturb off (getZenMode ZEN_MODE_OFF) -> INTERRUPTION_FILTER_ALL (1). */
    private String zen() {
        try {
            android.app.NotificationManager nm = getSystemService(android.app.NotificationManager.class);
            return nm == null ? "absent" : "filter=" + nm.getCurrentInterruptionFilter();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** The ServiceStateListener the telephony row registers: a device with no modem never calls it. */
    private static final class NoModemCallback extends android.telephony.TelephonyCallback
            implements android.telephony.TelephonyCallback.ServiceStateListener {
        volatile int calls;

        @Override
        public void onServiceStateChanged(android.telephony.ServiceState state) {
            calls++;
        }
    }

    /**
     * TelephonyManager on a device with no modem: SIM state, voice and SMS capability, modem counts (active/phones/supported), the declared android.hardware.telephony* features, phone type, network operator, data state, then registerTelephonyCallback of a ServiceStateListener (through `telephony.registry`) and its
     * unregister; "absent" when getSystemService returns null; else what it threw (no registry: NullPointerException).
     */
    private String telephony() {
        try {
            android.telephony.TelephonyManager tm = getSystemService(android.telephony.TelephonyManager.class);
            if (tm == null) {
                return "absent";
            }
            NoModemCallback cb = new NoModemCallback();
            tm.registerTelephonyCallback(getMainExecutor(), cb);
            tm.unregisterTelephonyCallback(cb);
            java.util.TreeSet<String> features = new java.util.TreeSet<>();
            for (android.content.pm.FeatureInfo f : getPackageManager().getSystemAvailableFeatures()) {
                if (f.name != null && f.name.startsWith(android.content.pm.PackageManager.FEATURE_TELEPHONY)) {
                    features.add(f.name);
                }
            }
            return "sim=" + tm.getSimState() + " voice=" + tm.isVoiceCapable() + " deviceVoice=" + tm.isDeviceVoiceCapable() + " sms=" + tm.isSmsCapable()
                    + " modems=" + tm.getActiveModemCount() + "/" + tm.getPhoneCount() + "/" + tm.getSupportedModemCount() + " features=" + features + " phone=" + tm.getPhoneType() + " operator=[" + tm.getNetworkOperator() + "] data=" + tm.getDataState()
                    + " callback=registered calls=" + cb.calls;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** A `<uses-library>` framework library: its class loads, and the package manager lists the platform's libraries. */
    private String sharedLibraries() {
        try {
            java.util.List<String> names = java.util.Arrays.asList(getPackageManager().getSystemSharedLibraryNames());
            Class<?> geofence = getClassLoader().loadClass("com.android.location.provider.GeofenceProvider");
            return "geofence=" + geofence.getSimpleName() + " location=" + names.contains("com.android.location.provider")
                    + " obex=" + names.contains("javax.obex") + " runner=" + names.contains("android.test.runner");
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** queryIntentServices with a reply over one parcel (the six atl.test.BIG services' meta-data), asked as a job scheduler does (package and extras), then by component. */
    private String bigQuery() {
        try {
            android.content.pm.PackageManager pm = getPackageManager();
            java.util.List<android.content.pm.ResolveInfo> all = pm.queryIntentServices(
                    new Intent("atl.test.BIG").setPackage(getPackageName()).putExtra("tag", "task"), android.content.pm.PackageManager.GET_META_DATA);
            int chars = 0;
            for (android.content.pm.ResolveInfo ri : all) {
                chars += ri.serviceInfo.metaData.getString("atl.test.big").length();
            }
            int one = pm.queryIntentServices(new Intent().setComponent(new android.content.ComponentName(getPackageName(), getPackageName() + ".Big3")), 0).size();
            return "n=" + all.size() + " chars=" + chars + " component=" + one;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** SystemServiceRegistry names, except performance_hint: its dedicated probe bounds the blocking lookup. */
    private static final String SERVICE_NAMES = "accessibility account activity activity_task adb advanced_protection alarm ambient_context app_function app_hibernation app_prediction appops appwidget attestation_verification "
            + "audio audio_device_volume authentication_policy autofill background_install_control batterymanager batterystats biometric blocked_numbers bluetooth broadcastradio bugreport camera "
            + "captioning carrier_config clipboard color_display companiondevice connectivity connectivity_diagnostics consumer_ir contact_keys content_capture content_suggestions contexthub "
            + "contextual_search credential crossprofileapps dataloader_manager device_lock device_policy device_state display display_hash domain_verification download dream dropbox "
            + "dynamic_system ecm_enhanced_confirmation ethernet euicc euicc_card face file_integrity fingerprint font game grammatical_inflection hardware_properties hdmi_control healthconnect "
            + "incident incremental input input_method intrusion_detection ipsec iris jobscheduler keyguard keystore launcherapps layout_inflater legacy_permission lights locale location "
            + "media_communication media_metrics media_projection media_quality media_router media_session media_transcoding midi mms music_recognition nearby netd netpolicy netstats "
            + "network_score network_watchlist nfc notification oem_lock on_device_intelligence overlay pac_proxy people permission permission_checker permission_controller "
            + "permission_enforcer persistent_data_block phone power power_exemption print profiling ranging reboot_readiness recovery restrictions role rollback rttmanager safety_center satellite search "
            + "search_ui security_state sensor sensor_privacy serial servicediscovery shared_connectivity shortcut slice smartspace sms soundtrigger statusbar storage storagestats supervision "
            + "system_config system_update systemhealth telecom telephony_ims telephony_registry telephony_subscription_service test_network tethering textclassification textservices "
            + "time_detector time_manager time_zone_detector translation transparency trust tv_ad tv_input tv_interactive_app tv_tuner_resource_mgr ui_translation uimode uri_grants usagestats usb "
            + "user uwb vibrator vibrator_manager virtualdevice virtualization vpn_management vrmanager wallpaper wallpaper_effects_generation wearable_sensing webviewupdate wifi wifi_usd "
            + "wifiaware wifinl80211 wifip2p wifirtt wifiscanner window";

    /** The names of SERVICE_NAMES for which getSystemService answers null (`!` after one that throws). */
    private String nullServices() {
        StringBuilder r = new StringBuilder();
        for (String name : SERVICE_NAMES.split(" ")) {
            try {
                if (getSystemService(name) == null) {
                    r.append(name).append(' ');
                }
            } catch (Throwable t) {
                r.append(name).append("! ");
            }
        }
        return r.toString().trim();
    }

    /**
     * AppWidgetManager and AppWidgetHost with no widget host (AOSP config_enableAppWidgetService): the app's provider has no ids, no provider is listed, another package's ids are refused, a host is handed
     * consecutive ids and binds nothing; "absent" without the manager; else what it threw.
     */
    private String appWidgets() {
        try {
            android.appwidget.AppWidgetManager manager = android.appwidget.AppWidgetManager.getInstance(this);
            if (manager == null) {
                return "absent";
            }
            android.content.ComponentName own = new android.content.ComponentName(this, "com.example.atltest.NoProvider");
            int ids = manager.getAppWidgetIds(own).length;
            int providers = manager.getInstalledProviders().size();
            String other = "none";
            try {
                manager.getAppWidgetIds(new android.content.ComponentName("android", "com.example.atltest.NoProvider"));
            } catch (SecurityException e) {
                other = "SecurityException";
            }
            android.appwidget.AppWidgetHost host = new android.appwidget.AppWidgetHost(this, 1);
            host.startListening();
            int first = host.allocateAppWidgetId();
            boolean allocated = first > 0 && host.allocateAppWidgetId() == first + 1;
            boolean bound = manager.bindAppWidgetIdIfAllowed(first, own);
            host.stopListening();
            return "ids=" + ids + " providers=" + providers + " other=" + other + " allocated=" + allocated + " bound=" + bound;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** CredentialManager on a device whose user enabled no provider: the app's own component is not enabled, and getCredential ends in the no-credential error; "absent" without the manager; else what it threw. */
    private String credential() {
        try {
            android.credentials.CredentialManager manager = getSystemService(android.credentials.CredentialManager.class);
            if (manager == null) {
                return "absent";
            }
            boolean enabled = manager.isEnabledCredentialProviderService(new android.content.ComponentName(this, "com.example.atltest.NoProvider"));
            final String[] outcome = {"none"};
            final java.util.concurrent.CountDownLatch done = new java.util.concurrent.CountDownLatch(1);
            android.credentials.CredentialOption option = new android.credentials.CredentialOption.Builder("com.example.atltest.TYPE", new android.os.Bundle(), new android.os.Bundle()).build();
            manager.getCredential(this, new android.credentials.GetCredentialRequest.Builder(new android.os.Bundle()).addCredentialOption(option).build(), null, Runnable::run,
                    new android.os.OutcomeReceiver<android.credentials.GetCredentialResponse, android.credentials.GetCredentialException>() {
                        @Override
                        public void onResult(android.credentials.GetCredentialResponse response) {
                            outcome[0] = "response";
                            done.countDown();
                        }

                        @Override
                        public void onError(android.credentials.GetCredentialException e) {
                            outcome[0] = e.getType();
                            done.countDown();
                        }
                    });
            done.await(10, java.util.concurrent.TimeUnit.SECONDS);
            return "enabled=" + enabled + " get=" + outcome[0];
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** Callbacks one process asks for and then the next, each killed while holding them: "first=<accepted> second=<accepted>". Both fit the uid's limit of 99 only if a death gives them back. */
    private String netDeath() {
        try {
            return "first=" + holdAndDie(NetHolder.First.class) + " second=" + holdAndDie(NetHolder.Second.class);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** NET_HELD callbacks registered by `holder`'s process (asked again while the services may not have seen the previous death yet), which is then killed. */
    private int holdAndDie(Class<?> holder) throws Exception {
        final java.util.concurrent.CompletableFuture<android.os.IBinder> bound = new java.util.concurrent.CompletableFuture<>();
        android.content.ServiceConnection connection = new android.content.ServiceConnection() {
            @Override
            public void onServiceConnected(android.content.ComponentName name, android.os.IBinder service) {
                bound.complete(service);
            }

            @Override
            public void onServiceDisconnected(android.content.ComponentName name) {}
        };
        java.util.concurrent.ExecutorService executor = java.util.concurrent.Executors.newSingleThreadExecutor();
        try {
            if (!bindService(new android.content.Intent(this, holder), android.content.Context.BIND_AUTO_CREATE, executor, connection)) {
                throw new IllegalStateException("not bound: " + holder.getSimpleName());
            }
            android.os.IBinder service = bound.get(30, java.util.concurrent.TimeUnit.SECONDS);
            int held = 0;
            for (int attempt = 0; attempt < 50 && held < NET_HELD; attempt++) {
                if (attempt > 0) {
                    Thread.sleep(100);
                }
                android.os.Parcel data = android.os.Parcel.obtain();
                android.os.Parcel reply = android.os.Parcel.obtain();
                data.writeInt(NET_HELD - held);
                service.transact(NetHolder.REGISTER, data, reply, 0);
                held += reply.readInt();
                data.recycle();
                reply.recycle();
            }
            final java.util.concurrent.CountDownLatch dead = new java.util.concurrent.CountDownLatch(1);
            service.linkToDeath(dead::countDown, 0);
            unbindService(connection);
            service.transact(NetHolder.DIE, android.os.Parcel.obtain(), null, android.os.IBinder.FLAG_ONEWAY);
            if (!dead.await(30, java.util.concurrent.TimeUnit.SECONDS)) {
                throw new IllegalStateException("still alive: " + holder.getSimpleName());
            }
            return held;
        } finally {
            executor.shutdown();
        }
    }

    private static final int NET_HELD = 60;

    /** The Bundles an app asks the user and restrictions services for, none stored: the size of each (0 = empty; -1 = null, which AOSP never answers; -2 = threw), so gms-style callers never meet a null. */
    private String restrictions() {
        try {
            android.os.UserManager um = getSystemService(android.os.UserManager.class);
            android.content.RestrictionsManager rm = getSystemService(android.content.RestrictionsManager.class);
            if (um == null || rm == null) {
                return "absent";
            }
            return "um=" + size(() -> um.getApplicationRestrictions(getPackageName()))
                    + " rm=" + size(() -> rm.getApplicationRestrictions())
                    + " provider=" + rm.hasRestrictionsProvider()
                    + " userRestrictions=" + size(() -> um.getUserRestrictions());
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    private static int size(java.util.concurrent.Callable<android.os.Bundle> bundle) {
        try {
            android.os.Bundle b = bundle.call();
            return b == null ? -1 : b.size();
        } catch (Throwable t) {
            return -2;
        }
    }

    /**
     * The system grammatical gender an app reads. Settings.System.getConfiguration asks GrammaticalInflectionManager.peekSystemGrammaticalGenderByUserId, and SystemServiceRegistry fetches the manager with getService, so a missing service is the
     * NullPointerException that killed gms's MinuteMaidActivity. Nothing is stored: the configuration and the peek read GRAMMATICAL_GENDER_NOT_SPECIFIED (0), also for this app without READ_SYSTEM_GRAMMATICAL_GENDER; the app's own set of
     * NOT_SPECIFIED returns; the permission-guarded getSystemGrammaticalGender and the system-wide set (CHANGE_CONFIGURATION) are SecurityException. "absent" without the manager; else what it threw.
     */
    private String grammatical() {
        try {
            android.app.GrammaticalInflectionManager gim = getSystemService(android.app.GrammaticalInflectionManager.class);
            if (gim == null) {
                return "absent";
            }
            android.content.res.Configuration config = new android.content.res.Configuration();
            android.provider.Settings.System.getConfiguration(getContentResolver(), config);
            Object peek = callHidden(gim, "peekSystemGrammaticalGenderByUserId", 0);
            gim.setRequestedApplicationGrammaticalGender(android.content.res.Configuration.GRAMMATICAL_GENDER_NOT_SPECIFIED);
            return "config=" + config.getGrammaticalGender() + " peek=" + peek + " app=" + gim.getApplicationGrammaticalGender()
                    + " set=returned get=" + callHidden(gim, "getSystemGrammaticalGender")
                    + " setSystem=" + callHidden(gim, "setSystemWideGrammaticalGender", 0);
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** A hidden GrammaticalInflectionManager method by name: its value, or the simple name of what it threw. */
    private static String callHidden(Object gim, String name, int... arg) throws ReflectiveOperationException {
        Class<?>[] types = arg.length == 0 ? new Class<?>[0] : new Class<?>[] {int.class};
        java.lang.reflect.Method m = gim.getClass().getMethod(name, types);
        try {
            Object v = arg.length == 0 ? m.invoke(gim) : m.invoke(gim, arg[0]);
            return v == null ? "returned" : String.valueOf(v);
        } catch (java.lang.reflect.InvocationTargetException e) {
            return e.getCause().getClass().getSimpleName();
        }
    }

    /**
     * BiometricManager.canAuthenticate on a device with no biometric sensor and no lock-screen credential (SystemServiceRegistry fetches it with getServiceOrThrow("auth"), so a missing service is a null manager: gms's SetupServices NullPointerException).
     * AOSP's codes: biometric alone BIOMETRIC_ERROR_NO_HARDWARE (12), anything asking DEVICE_CREDENTIAL BIOMETRIC_ERROR_NONE_ENROLLED (11), a malformed authenticator set a SecurityException. "absent" without the manager; else what it threw.
     */
    private String biometric() {
        try {
            android.hardware.biometrics.BiometricManager bm = getSystemService(android.hardware.biometrics.BiometricManager.class);
            if (bm == null) {
                return "absent";
            }
            int strong = bm.canAuthenticate(android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_STRONG);
            int credential = bm.canAuthenticate(android.hardware.biometrics.BiometricManager.Authenticators.DEVICE_CREDENTIAL);
            int both = bm.canAuthenticate(android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_WEAK
                    | android.hardware.biometrics.BiometricManager.Authenticators.DEVICE_CREDENTIAL);
            String invalid;
            try {
                bm.canAuthenticate(0x4001);
                invalid = "returned";
            } catch (SecurityException e) {
                invalid = "SecurityException";
            }
            return "strong=" + strong + " credential=" + credential + " both=" + both + " invalid=" + invalid;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * RecoveryController (gms's KeySyncIntentOperation) and LockPatternUtils over the lock_settings binder, both looked up with ServiceManager.getService: without the service the binder is null and the first call is a NullPointerException.
     * This app holds neither RECOVER_KEYSTORE (signature|privileged) nor ACCESS_KEYGUARD_SECURE_STORAGE, so AOSP answers each with a SecurityException; "absent" when the call reached no service.
     */
    private String recovery() {
        try {
            Class<?> rc = Class.forName("android.security.keystore.recovery.RecoveryController");
            Object controller = rc.getMethod("getInstance", android.content.Context.class).invoke(null, this);
            String server = thrownBy(rc.getMethod("setServerParams", byte[].class), controller, (Object) new byte[] {1});
            String status = thrownBy(rc.getMethod("getRecoveryStatus", String.class), controller, "atl");
            Class<?> lpu = Class.forName("com.android.internal.widget.LockPatternUtils");
            Object utils = lpu.getConstructor(android.content.Context.class).newInstance(this);
            String credential = thrownBy(lpu.getMethod("getCredentialTypeForUser", int.class), utils, 0);
            return "serverParams=" + server + " status=" + status + " credential=" + credential;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** A reflective call's outcome: "returned", or the simple name of what it threw ("absent" for the NullPointerException of a missing service binder). */
    private static String thrownBy(java.lang.reflect.Method m, Object target, Object... args) throws ReflectiveOperationException {
        try {
            m.invoke(target, args);
            return "returned";
        } catch (java.lang.reflect.InvocationTargetException e) {
            return e.getCause() instanceof NullPointerException ? "absent" : e.getCause().getClass().getSimpleName();
        }
    }

    /** CrossProfileApps on a user without profiles: targets, what is allowed across profiles, and a start into the own user; "absent" without the manager; else what it threw. */
    private String crossProfile() {
        try {
            android.content.pm.CrossProfileApps apps = getSystemService(android.content.pm.CrossProfileApps.class);
            if (apps == null) {
                return "absent";
            }
            String start = "started";
            try {
                apps.startMainActivity(getComponentName(), android.os.Process.myUserHandle());
            } catch (SecurityException e) {
                start = "SecurityException";
            }
            return "targets=" + apps.getTargetUserProfiles().size() + " interact=" + apps.canInteractAcrossProfiles() + " request=" + apps.canRequestInteractAcrossProfiles() + " start=" + start;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** SafetyCenterManager as an ordinary app meets it (a system API, so by reflection): neither call is one the app may make (SEND_SAFETY_CENTER_UPDATE and READ_SAFETY_CENTER_STATUS are privileged), so each ends in the service's own permission check, after the SafetyEvent argument was read; "absent" without the manager; else what it threw. */
    private String safetyCenter() {
        try {
            Object manager = getSystemService("safety_center");
            if (manager == null) {
                return "absent";
            }
            Class<?> data = Class.forName("android.safetycenter.SafetySourceData");
            Class<?> event = Class.forName("android.safetycenter.SafetyEvent");
            Object changed = Class.forName("android.safetycenter.SafetyEvent$Builder").getConstructor(int.class).newInstance(event.getField("SAFETY_EVENT_TYPE_SOURCE_STATE_CHANGED").getInt(null));
            changed = changed.getClass().getMethod("build").invoke(changed);
            String enabled = outcome(manager, manager.getClass().getMethod("isSafetyCenterEnabled"));
            String set = outcome(manager, manager.getClass().getMethod("setSafetySourceData", String.class, data, event), "atl.test", null, changed);
            return "enabled=" + enabled + " set=" + set;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** RollbackManager as an ordinary app meets it (a system API, so by reflection): it holds neither MANAGE_ROLLBACKS nor TEST_MANAGE_ROLLBACKS, so both lists are the service's SecurityException; "absent" without the manager. The answers of a holder are the system-scan gate's row privapp. */
    private String rollback() {
        try {
            Object manager = getSystemService("rollback");
            if (manager == null) {
                return "absent";
            }
            String available = outcome(manager, manager.getClass().getMethod("getAvailableRollbacks"));
            String committed = outcome(manager, manager.getClass().getMethod("getRecentlyCommittedRollbacks"));
            return "available=" + available + " committed=" + committed;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** DropBoxManager as an ordinary app meets it (every tag disabled, no log store): isTagEnabled false, addText returns, and getNextEntry needs READ_DROPBOX_DATA (targetSdk 36), which the app lacks: SecurityException; "absent" without the manager. */
    private String dropBox() {
        try {
            android.os.DropBoxManager dbm = getSystemService(android.os.DropBoxManager.class);
            if (dbm == null) {
                return "absent";
            }
            boolean enabled = dbm.isTagEnabled("data_app_crash");
            dbm.addText("atl_test", "text");
            String next;
            try {
                dbm.getNextEntry("atl_test", 0);
                next = "returned";
            } catch (SecurityException e) {
                next = "SecurityException";
            }
            return "enabled=" + enabled + " add=returned next=" + next;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** The framework and NDK share a blocking service lookup, so keep it off the activity thread. */
    private String performanceHint(Class<?> jni) {
        java.util.concurrent.FutureTask<String> probe = new java.util.concurrent.FutureTask<>(() -> {
            android.os.PerformanceHintManager manager = getSystemService(android.os.PerformanceHintManager.class);
            if (manager == null) {
                return "absent";
            }
            long targetNanos = 16_000_000L; // A positive target duration is required by the Java API.
            long javaRate = manager.getPreferredUpdateRateNanos();
            android.os.PerformanceHintManager.Session session =
                    manager.createHintSession(new int[] { android.os.Process.myTid() }, targetNanos);
            String javaSession = session == null ? "null" : "created";
            if (session != null) {
                session.close();
            }
            Object nativeResult = jni == null ? "JNI unavailable" : jni.getMethod("performanceHint", long.class).invoke(null, targetNanos);
            return "javaRate=" + javaRate + " javaSession=" + javaSession + " native=" + nativeResult;
        });
        Thread worker = new Thread(probe, "performance-hint-probe");
        worker.setDaemon(true);
        worker.start();
        try {
            return probe.get(PROBE_MS, java.util.concurrent.TimeUnit.MILLISECONDS);
        } catch (java.util.concurrent.TimeoutException e) {
            return "no answer within " + PROBE_MS + " ms";
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return "interrupted";
        } catch (java.util.concurrent.ExecutionException e) {
            return thrown(e.getCause());
        }
    }

    /** DomainVerificationManager as an ordinary app on a device with no domain verification agent: the system-API queries need the verifier (queryValidVerificationPackageNames: no DOMAIN_VERIFICATION_AGENT) or UPDATE_DOMAIN_VERIFICATION_USER_SELECTION (getOwnersForDomain), which the app lacks -> SecurityException; the user state of a package that does not exist is NameNotFoundException; "absent" without the manager. */
    private String domainVerification() {
        try {
            android.content.pm.verify.domain.DomainVerificationManager manager = getSystemService(android.content.pm.verify.domain.DomainVerificationManager.class);
            if (manager == null) {
                return "absent";
            }
            String query = outcome(manager, manager.getClass().getMethod("queryValidVerificationPackageNames"));
            String unknown;
            try {
                manager.getDomainVerificationUserState("atl.no.such.package");
                unknown = "returned";
            } catch (android.content.pm.PackageManager.NameNotFoundException e) {
                unknown = "NameNotFoundException";
            }
            String owners = outcome(manager, manager.getClass().getMethod("getOwnersForDomain", String.class), "example.com");
            return "query=" + query + " unknown=" + unknown + " owners=" + owners;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** StatusBarManager (hidden API, by reflection) as an ordinary app with no status bar registered: collapsePanels needs STATUS_BAR (targetSdk 36), which the app lacks: SecurityException; requestTileServiceListeningState for its own package returns (the mBar-null tail Play services meets), for package android it is SecurityException (not the caller's package); "absent" without the manager. */
    private String statusBar() {
        try {
            Object manager = getSystemService("statusbar");
            if (manager == null) {
                return "absent";
            }
            java.lang.reflect.Method collapse = manager.getClass().getMethod("collapsePanels");
            java.lang.reflect.Method listen = manager.getClass().getMethod("requestTileServiceListeningState", android.content.ComponentName.class);
            String collapsed = outcome(manager, collapse);
            String own = outcome(manager, listen, new android.content.ComponentName(getPackageName(), "atl.Tile"));
            String other = outcome(manager, listen, new android.content.ComponentName("android", "atl.Tile"));
            return "collapse=" + collapsed + " own=" + own + " other=" + other;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** LegacyPermissionManager (hidden API, by reflection) as an ordinary app: asking about itself with its own Process.myPid() is SecurityException too (the binder reports the host pid, the app sees its sandbox pid; verifyCallerCanCheckAccess compares them), as is asking about uid 0; "absent" without the manager. */
    private String legacyPermission() {
        try {
            Object manager = getSystemService("legacy_permission");
            if (manager == null) {
                return "absent";
            }
            java.lang.reflect.Method check = manager.getClass().getMethod("checkDeviceIdentifierAccess", String.class, String.class, String.class, int.class, int.class);
            String guestPid = outcome(manager, check, getPackageName(), "atl", null, android.os.Process.myPid(), android.os.Process.myUid());
            String other = outcome(manager, check, getPackageName(), "atl", null, android.os.Process.myPid(), 0);
            return "guest-pid=" + guestPid + " other-uid=" + other;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** Build.getSerial() as an ordinary app (targetSdk 36, no READ_PRIVILEGED_PHONE_STATE, no app-op, no device owner): the service refuses with SecurityException (TelephonyPermissions); a null binder makes it NullPointerException; else what it returned or threw. */
    private String serial() {
        try {
            android.os.Build.getSerial();
            return "returned";
        } catch (Throwable t) {
            return t.getClass().getSimpleName();
        }
    }

    /** What invoking `method` on `target` does: "returned", or the simple name of the exception it threw. */
    private static String outcome(Object target, java.lang.reflect.Method method, Object... args) throws IllegalAccessException {
        try {
            method.invoke(target, args);
            return "returned";
        } catch (java.lang.reflect.InvocationTargetException e) {
            return e.getCause().getClass().getSimpleName();
        }
    }

    /** KeyguardManager on a device with no lock-screen credential: the manager (its constructor needs `trust`, and the window service's keyguard calls), and isDeviceLocked, isKeyguardLocked, isDeviceSecure, isKeyguardSecure all false; "absent" when getSystemService returns null; else what it threw. */
    private String keyguard() {
        try {
            android.app.KeyguardManager km = getSystemService(android.app.KeyguardManager.class);
            if (km == null) {
                return "absent";
            }
            return "manager=yes locked=" + km.isDeviceLocked() + " keyguardLocked=" + km.isKeyguardLocked()
                    + " secure=" + km.isDeviceSecure() + " keyguardSecure=" + km.isKeyguardSecure();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * AppOpsManager against the `appops` service: the mode of POST_NOTIFICATION (its runtime permission requested and denied), of COARSE_LOCATION (not requested: the op's default), a noted
     * COARSE_LOCATION for this package and for one that is not this uid's, then checkPackage for both ("ok" / what it threw); "absent" when getSystemService returns null; else what it threw.
     */
    private String appOps() {
        try {
            android.app.AppOpsManager ops = (android.app.AppOpsManager) getSystemService(APP_OPS_SERVICE);
            if (ops == null) {
                return "absent";
            }
            int uid = android.os.Process.myUid();
            String pkg = getPackageName();
            String own;
            try {
                ops.checkPackage(uid, pkg);
                own = "ok";
            } catch (SecurityException e) {
                own = "SecurityException";
            }
            String foreign;
            try {
                ops.checkPackage(uid, "android");
                foreign = "ok";
            } catch (SecurityException e) {
                foreign = "SecurityException";
            }
            return "post=" + ops.unsafeCheckOpNoThrow("android:post_notification", uid, pkg)
                    + " coarse=" + ops.unsafeCheckOpNoThrow(android.app.AppOpsManager.OPSTR_COARSE_LOCATION, uid, pkg)
                    + " noted=" + ops.noteOpNoThrow(android.app.AppOpsManager.OPSTR_COARSE_LOCATION, uid, pkg)
                    + " noted-foreign=" + ops.noteOpNoThrow(android.app.AppOpsManager.OPSTR_COARSE_LOCATION, uid, "android")
                    + " own=" + own + " foreign=" + foreign;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** What PendingIntent reads back through IActivityManager.getInfoForIntentSender (the Facebook ads SDK's getCreatorPackage path): an immutable and a mutable broadcast of this package. */
    private String pendingIntent() {
        try {
            Intent target = new Intent("atl.test.PI").setPackage(getPackageName());
            android.app.PendingIntent fixed = android.app.PendingIntent.getBroadcast(this, 1, target, android.app.PendingIntent.FLAG_IMMUTABLE);
            android.app.PendingIntent open = android.app.PendingIntent.getBroadcast(this, 2, target, android.app.PendingIntent.FLAG_MUTABLE);
            return "package=" + fixed.getCreatorPackage() + " self=" + (fixed.getCreatorUid() == android.os.Process.myUid())
                    + " immutable=" + fixed.isImmutable() + " broadcast=" + fixed.isBroadcast() + " mutable=" + !open.isImmutable();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * The aconfig line (app.rs LOG_LINES `aconfig`): "dumpImprovements=<bool> storage=<bool|error <code>> accessor=<app|boot>": android.provider.flags' exported accessor (the app's own copy of
     * configinfra_framework_flags_java_exported_lib, as an app links it: it reads the platform's aconfig storage and answers false when that fails), the same flag read from the storage with default
     * true, so only a stored value reads false, and whose class loader the accessor came from.
     */
    private String aconfig() {
        String stored;
        try {
            stored = String.valueOf(android.os.flagging.AconfigPackage.load("android.provider.flags")
                    .getBooleanFlagValue("dump_improvements", true));
        } catch (android.os.flagging.AconfigStorageReadException e) {
            stored = "error " + e.getErrorCode();
        }
        return "dumpImprovements=" + android.provider.flags.Flags.dumpImprovements() + " storage=" + stored
                + " accessor=" + (android.provider.flags.Flags.class.getClassLoader() == Main.class.getClassLoader() ? "app" : "boot");
    }

    /** A video player's use of the legacy router: the service constructs, a callback registers and the selected route is the built-in one. */
    private String mediaRouter() {
        try {
            android.media.MediaRouter router = (android.media.MediaRouter) getSystemService(MEDIA_ROUTER_SERVICE);
            android.media.MediaRouter.SimpleCallback callback = new android.media.MediaRouter.SimpleCallback() {};
            router.addCallback(android.media.MediaRouter.ROUTE_TYPE_LIVE_AUDIO, callback, android.media.MediaRouter.CALLBACK_FLAG_PERFORM_ACTIVE_SCAN);
            android.media.MediaRouter.RouteInfo selected = router.getSelectedRoute(android.media.MediaRouter.ROUTE_TYPE_LIVE_AUDIO);
            String line = "routes=" + router.getRouteCount() + " default=" + (selected == router.getDefaultRoute()) + " types=" + selected.getSupportedTypes();
            router.removeCallback(callback);
            return line + " " + mediaRouter2();
        } catch (Throwable t) {
            return t.getClass().getName();
        }
    }

    /** The same through MediaRouter2: the system route and session, and a route callback registering and unregistering. */
    private String mediaRouter2() {
        android.media.MediaRouter2 router = android.media.MediaRouter2.getInstance(this);
        android.media.MediaRouter2.RouteCallback callback = new android.media.MediaRouter2.RouteCallback() {};
        router.registerRouteCallback(getMainExecutor(), callback,
                new android.media.RouteDiscoveryPreference.Builder(java.util.Collections.singletonList(android.media.MediaRoute2Info.FEATURE_LIVE_AUDIO), false).build());
        android.media.MediaRouter2.RoutingController controller = router.getSystemController();
        android.media.MediaRoute2Info route = controller.getSelectedRoutes().get(0);
        String line = "r2 routes=" + router.getRoutes().size() + " selected=" + controller.getSelectedRoutes().size() + " system=" + route.isSystemRoute() + " type=" + route.getType() + " volume=" + (route.getVolumeMax() > 0);
        router.unregisterRouteCallback(callback);
        return line;
    }

    /** A player's use of MediaSession: state and metadata through a controller made from the token, transport controls and a media button back to the session, release. Callbacks arrive on their own thread, awaited 5 s each. */
    private String mediaSession() {
        android.os.HandlerThread thread = new android.os.HandlerThread("atl-media-session");
        thread.start();
        try {
            android.os.Handler handler = new android.os.Handler(thread.getLooper());
            final java.util.concurrent.LinkedBlockingQueue<String> app = new java.util.concurrent.LinkedBlockingQueue<>();
            final java.util.concurrent.LinkedBlockingQueue<String> seen = new java.util.concurrent.LinkedBlockingQueue<>();
            android.media.session.MediaSession session = new android.media.session.MediaSession(this, "atl");
            session.setCallback(new android.media.session.MediaSession.Callback() {
                @Override public void onPlay() { app.add("play"); }
                @Override public void onPause() { app.add("pause"); }
            }, handler);
            android.media.session.MediaController controller = new android.media.session.MediaController(this, session.getSessionToken());
            controller.registerCallback(new android.media.session.MediaController.Callback() {
                @Override public void onMetadataChanged(android.media.MediaMetadata m) { seen.add("title=" + m.getString(android.media.MediaMetadata.METADATA_KEY_TITLE)); }
                @Override public void onPlaybackStateChanged(android.media.session.PlaybackState s) { seen.add("state=" + s.getState()); }
                @Override public void onQueueChanged(java.util.List<android.media.session.MediaSession.QueueItem> q) { seen.add("queue=" + q.size()); }
                @Override public void onSessionDestroyed() { seen.add("destroyed"); }
            }, handler);
            session.setMetadata(new android.media.MediaMetadata.Builder().putString(android.media.MediaMetadata.METADATA_KEY_TITLE, "atl").build());
            session.setPlaybackState(new android.media.session.PlaybackState.Builder()
                    .setActions(android.media.session.PlaybackState.ACTION_PLAY | android.media.session.PlaybackState.ACTION_PAUSE)
                    .setState(android.media.session.PlaybackState.STATE_PAUSED, 1000, 1f).build());
            java.util.List<android.media.session.MediaSession.QueueItem> queue = new java.util.ArrayList<>();
            for (int i = 0; i < 2; i++) {
                queue.add(new android.media.session.MediaSession.QueueItem(new android.media.MediaDescription.Builder().setMediaId("m" + i).setTitle("t" + i).build(), i));
            }
            session.setQueue(queue);
            session.setActive(true);
            String callbacks = next(seen) + "," + next(seen) + "," + next(seen);
            controller.getTransportControls().play();
            String play = next(app);
            controller.getTransportControls().pause();
            String pause = next(app);
            controller.dispatchMediaButtonEvent(new android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_MEDIA_PLAY));
            String button = next(app);
            String read = controller.getPlaybackState().getState() + "@" + controller.getPlaybackState().getPosition()
                    + " items=" + controller.getQueue().size() + " type=" + controller.getPlaybackInfo().getPlaybackType()
                    + " volume=" + (controller.getPlaybackInfo().getMaxVolume() > 0) + " tag=" + controller.getTag();
            android.media.session.MediaSessionManager manager = getSystemService(android.media.session.MediaSessionManager.class);
            String others;
            try {
                others = "size " + manager.getActiveSessions(null).size();
            } catch (SecurityException e) {
                others = "SecurityException";
            }
            session.release();
            return callbacks + " " + play + "," + pause + "," + button + " " + read + " others=" + others + " end=" + next(seen);
        } catch (Throwable e) {
            return "threw " + e.getClass().getSimpleName();
        } finally {
            thread.quitSafely();
        }
    }

    private static String next(java.util.concurrent.LinkedBlockingQueue<String> events) throws InterruptedException {
        String event = events.poll(5, java.util.concurrent.TimeUnit.SECONDS);
        return event == null ? "none" : event;
    }

    /**
     * The features line (app.rs FEATURES): "landscape=<bool> touchscreen=<bool> aep=<bool> gl-aep=<bool|threw ...> listed=<bool> gles=<hex> config=<hex> wifi=<bool> cameras=<n> input=<i/i/i/i/i/i> req=<i/i/i/i>": hasSystemFeature for an always-present,
     * an absent and a probed feature; what this process's own ES 3 context lists (gl-aep); whether getSystemAvailableFeatures holds the always-present one, its GL ES entry (the one without a name)
     * and the configuration's reqGlEsVersion; the Configuration's input fields (input: touchscreen/keyboard/navigation/keyboardHidden/hardKeyboardHidden/navigationHidden) and ConfigurationInfo's (req: reqTouchScreen/reqKeyboardType/reqNavigation/reqInputFeatures); else what it threw.
     */
    private String features() {
        try {
            android.content.pm.PackageManager pm = getPackageManager();
            String landscape = android.content.pm.PackageManager.FEATURE_SCREEN_LANDSCAPE;
            boolean listed = false;
            int gles = -1;
            for (android.content.pm.FeatureInfo f : pm.getSystemAvailableFeatures()) {
                if (f.name == null) {
                    gles = f.reqGlEsVersion;
                } else if (f.name.equals(landscape)) {
                    listed = true;
                }
            }
            android.app.ActivityManager am = (android.app.ActivityManager) getSystemService(ACTIVITY_SERVICE);
            String glAep;
            try {
                glAep = String.valueOf(glHasAep());
            } catch (Throwable t) {
                glAep = "threw " + t;
            }
            android.content.res.Configuration c = getResources().getConfiguration();
            android.content.pm.ConfigurationInfo info = am.getDeviceConfigurationInfo();
            return "landscape=" + pm.hasSystemFeature(landscape)
                    + " touchscreen=" + pm.hasSystemFeature(android.content.pm.PackageManager.FEATURE_TOUCHSCREEN)
                    + " aep=" + pm.hasSystemFeature(android.content.pm.PackageManager.FEATURE_OPENGLES_EXTENSION_PACK)
                    + " gl-aep=" + glAep + " listed=" + listed + " gles=0x" + Integer.toHexString(gles)
                    + " config=0x" + Integer.toHexString(info.reqGlEsVersion)
                    + " wifi=" + pm.hasSystemFeature(android.content.pm.PackageManager.FEATURE_WIFI)
                    + " cameras=" + android.hardware.Camera.getNumberOfCameras()
                    + " input=" + c.touchscreen + "/" + c.keyboard + "/" + c.navigation + "/" + c.keyboardHidden
                    + "/" + c.hardKeyboardHidden + "/" + c.navigationHidden
                    + " req=" + info.reqTouchScreen + "/" + info.reqKeyboardType + "/" + info.reqNavigation
                    + "/" + info.reqInputFeatures;
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /** The extension whose presence a device declares as FEATURE_OPENGLES_EXTENSION_PACK (CDD 7.1.4.1). */
    private static final String AEP_EXTENSION = "GL_ANDROID_extension_pack_es31a";

    /** Whether an ES 3 context made here (1x1 pbuffer, as a game makes its first context) lists AEP_EXTENSION in GL_EXTENSIONS. */
    private static boolean glHasAep() {
        android.opengl.EGLDisplay d = android.opengl.EGL14.eglGetDisplay(android.opengl.EGL14.EGL_DEFAULT_DISPLAY);
        int[] version = new int[2];
        if (!android.opengl.EGL14.eglInitialize(d, version, 0, version, 1)) {
            throw new IllegalStateException("eglInitialize " + android.opengl.EGL14.eglGetError());
        }
        int[] attribs = {android.opengl.EGL14.EGL_RENDERABLE_TYPE, android.opengl.EGLExt.EGL_OPENGL_ES3_BIT_KHR,
                android.opengl.EGL14.EGL_SURFACE_TYPE, android.opengl.EGL14.EGL_PBUFFER_BIT, android.opengl.EGL14.EGL_NONE};
        android.opengl.EGLConfig[] config = new android.opengl.EGLConfig[1];
        int[] n = new int[1];
        if (!android.opengl.EGL14.eglChooseConfig(d, attribs, 0, config, 0, 1, n, 0) || n[0] == 0) {
            throw new IllegalStateException("no ES 3 pbuffer config");
        }
        android.opengl.EGLContext ctx = android.opengl.EGL14.eglCreateContext(d, config[0], android.opengl.EGL14.EGL_NO_CONTEXT,
                new int[] {android.opengl.EGL14.EGL_CONTEXT_CLIENT_VERSION, 3, android.opengl.EGL14.EGL_NONE}, 0);
        android.opengl.EGLSurface s = android.opengl.EGL14.eglCreatePbufferSurface(d, config[0],
                new int[] {android.opengl.EGL14.EGL_WIDTH, 1, android.opengl.EGL14.EGL_HEIGHT, 1, android.opengl.EGL14.EGL_NONE}, 0);
        if (ctx == android.opengl.EGL14.EGL_NO_CONTEXT || s == android.opengl.EGL14.EGL_NO_SURFACE
                || !android.opengl.EGL14.eglMakeCurrent(d, s, s, ctx)) {
            throw new IllegalStateException("ES 3 context " + android.opengl.EGL14.eglGetError());
        }
        try {
            String ext = android.opengl.GLES20.glGetString(android.opengl.GLES20.GL_EXTENSIONS);
            return ext != null && java.util.Arrays.asList(ext.split(" ")).contains(AEP_EXTENSION);
        } finally {
            android.opengl.EGL14.eglMakeCurrent(d, android.opengl.EGL14.EGL_NO_SURFACE, android.opengl.EGL14.EGL_NO_SURFACE, android.opengl.EGL14.EGL_NO_CONTEXT);
            android.opengl.EGL14.eglDestroySurface(d, s);
            android.opengl.EGL14.eglDestroyContext(d, ctx);
        }
    }

    /** "network_state=<int> camera=<int>": PackageManager.checkPermission for this package (Cut the Rope's getNetworkType path); else what it threw. */
    private String permission() {
        try {
            android.content.pm.PackageManager pm = getPackageManager();
            return "network_state=" + pm.checkPermission("android.permission.ACCESS_NETWORK_STATE", getPackageName())
                    + " camera=" + pm.checkPermission("android.permission.CAMERA", getPackageName());
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    /**
     * "signatures=<n> sig0=<sha256> signers=<n> signer0=<sha256> history=<bool> check=<int>": this package's GET_SIGNATURES array and GET_SIGNING_CERTIFICATES SigningInfo (the Facebook SDK's
     * getKeyHash path), each certificate's SHA-256 in lower hex, and checkSignatures against itself; `null` for a missing array or info; else what it threw.
     */
    private String signatures() {
        try {
            android.content.pm.PackageManager pm = getPackageManager();
            android.content.pm.PackageInfo old = pm.getPackageInfo(getPackageName(), android.content.pm.PackageManager.GET_SIGNATURES);
            android.content.pm.PackageInfo now = pm.getPackageInfo(getPackageName(), android.content.pm.PackageManager.GET_SIGNING_CERTIFICATES);
            StringBuilder out = new StringBuilder();
            if (old.signatures == null) {
                out.append("signatures=null");
            } else {
                out.append("signatures=").append(old.signatures.length).append(" sig0=").append(sha256(old.signatures[0].toByteArray()));
            }
            if (now.signingInfo == null) {
                out.append(" signers=null");
            } else {
                android.content.pm.Signature[] s = now.signingInfo.getApkContentsSigners();
                out.append(" signers=").append(s.length).append(" signer0=").append(sha256(s[0].toByteArray()))
                        .append(" history=").append(now.signingInfo.hasPastSigningCertificates());
            }
            out.append(" check=").append(pm.checkSignatures(getPackageName(), getPackageName()));
            return out.toString();
        } catch (Throwable t) {
            return "threw " + t;
        }
    }

    private static String sha256(byte[] bytes) throws java.security.NoSuchAlgorithmException {
        StringBuilder hex = new StringBuilder();
        for (byte b : java.security.MessageDigest.getInstance("SHA-256").digest(bytes)) {
            hex.append(String.format("%02x", b & 0xff));
        }
        return hex.toString();
    }

    /** The font gate's text (app.rs FONT_TEXT). */
    private static final String FONT_TEXT = "Handgloves";
    /** Text size = the pinned fonts' unitsPerEm, so every advance is a whole number of pixels (test_fonts.rs advance). */
    private static final float FONT_SIZE = 2048f;

    /** FONT_TEXT's advance in `tf` at FONT_SIZE, kerning and ligatures off: the sum of the font's hmtx advances. */
    private static float advance(Typeface tf) {
        Paint p = new Paint();
        p.setTypeface(tf);
        p.setTextSize(FONT_SIZE);
        p.setFontFeatureSettings("'kern' 0, 'liga' 0, 'clig' 0, 'calt' 0");
        return p.measureText(FONT_TEXT);
    }

    /** The asset naming the bridge-1 calls this run does not make, one label a line (app.rs SKIP_ASSET): the gate writes it for an engine that does not carry them yet. */
    private static final String SKIP_ASSET = "bridge1-skip.txt";
    /** The labels of SKIP_ASSET; empty when the APK has none. */
    private static final java.util.Set<String> SKIPPED = new java.util.HashSet<>();

    /** Reads SKIP_ASSET into SKIPPED; a missing asset skips nothing. */
    private void readSkipped() {
        try (java.io.BufferedReader r = new java.io.BufferedReader(new java.io.InputStreamReader(getAssets().open(SKIP_ASSET)))) {
            for (String l = r.readLine(); l != null; l = r.readLine()) {
                if (!l.isEmpty()) {
                    SKIPPED.add(l);
                }
            }
        } catch (java.io.IOException e) {
            // no asset: every call runs
        }
    }

    /** /proc/cpuinfo as this process's Java reads it (the cpuinfoView row); what it threw instead, so the row shows the reason. */
    private static String procCpuinfo() {
        try (java.io.FileInputStream in = new java.io.FileInputStream("/proc/cpuinfo")) {
            java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            for (int n; (n = in.read(buf)) > 0; ) {
                out.write(buf, 0, n);
            }
            return new String(out.toByteArray(), java.nio.charset.StandardCharsets.UTF_8);
        } catch (java.io.IOException e) {
            return "threw " + e;
        }
    }

    /**
     * ApplicationInfo.sharedLibraryInfos' native rows (app.rs NATIVE_LIBS): `<name> native=<isNative> type=<getType()>` each, `; `-joined; `none` without one.
     * The field and SharedLibraryInfo's accessors are @hide: read by reflection, as the identity line reads primaryCpuAbi.
     */
    private String nativeLibs() {
        try {
            android.content.pm.ApplicationInfo ai = getApplicationInfo();
            Object infos = ai.getClass().getField("sharedLibraryInfos").get(ai);
            StringBuilder out = new StringBuilder();
            if (infos != null) {
                for (Object info : (java.util.List<?>) infos) {
                    boolean nat = (Boolean) info.getClass().getMethod("isNative").invoke(info);
                    if (!nat) continue;
                    if (out.length() > 0) out.append("; ");
                    out.append(info.getClass().getMethod("getName").invoke(info))
                            .append(" native=").append(nat)
                            .append(" type=").append(info.getClass().getMethod("getType").invoke(info));
                }
            }
            return out.length() == 0 ? "none" : out.toString();
        } catch (ReflectiveOperationException e) {
            return "threw-" + e.getClass().getSimpleName();
        }
    }

    /** P5 identity: what this process reports of its own width and ABIs, one line (app.rs identity_failures judges it against the fixture ISA). primaryCpuAbi is a hidden field: read by reflection. */
    private void logIdentity() {
        android.content.pm.ApplicationInfo ai = getApplicationInfo();
        String primary;
        try {
            primary = String.valueOf(ai.getClass().getField("primaryCpuAbi").get(ai));
        } catch (ReflectiveOperationException e) {
            primary = "threw-" + e.getClass().getSimpleName();
        }
        Log.i("AtlTest", "identity is64=" + android.os.Process.is64Bit()
                + " cpu_abi=" + android.os.Build.CPU_ABI + " cpu_abi2=" + android.os.Build.CPU_ABI2
                + " abis=" + String.join(",", android.os.Build.SUPPORTED_ABIS)
                + " abis32=" + String.join(",", android.os.Build.SUPPORTED_32_BIT_ABIS)
                + " abis64=" + String.join(",", android.os.Build.SUPPORTED_64_BIT_ABIS)
                + " libdir=" + ai.nativeLibraryDir + " primary=" + primary
                + " os.arch=" + System.getProperty("os.arch"));
    }

    /** The bridge-1 fixture class once loaded (onActivityResult makes the looperLater call with it); null without it. */
    private Class<?> bridge1;

    /** One native call's result line (app.rs BRIDGE1_CALLS): "bridge1 call <label> = <value>", "skipped" for a SKIPPED label, or what it threw. Reflection: the fixture class is compiled apart from Main. */
    private static void bridge1Call(Class<?> jni, String label, String method, Object... args) {
        if (SKIPPED.contains(label)) {
            Log.i("AtlTest", "bridge1 call " + label + " = skipped");
            return;
        }
        String v;
        try {
            Class<?>[] types = new Class<?>[args.length];
            for (int i = 0; i < args.length; i++) {
                types[i] = args[i] instanceof Integer ? int.class : args[i].getClass();
            }
            v = String.valueOf(jni.getMethod(method, types).invoke(null, args));
        } catch (java.lang.reflect.InvocationTargetException e) {
            v = "threw " + e.getCause();
        } catch (Throwable t) {
            v = "threw " + t;
        }
        Log.i("AtlTest", "bridge1 call " + label + " = " + v);
    }

    /** A private platform library (LN3 row 1): present in the guest's lib dir, so a refusal is the namespace's, not a missing file. */
    private static final String PRIVATE_LIB = "libcutils.so";

    /** One LN3 Java load row (app.rs NS_ROWS): "ns <label> = ok", or "threw <the error>". */
    private static void nsLoad(String label, Runnable load) {
        String v;
        try {
            load.run();
            v = "ok";
        } catch (Throwable t) {
            v = "threw " + t;
        }
        Log.i("AtlTest", "ns " + label + " = " + v);
    }

    /**
     * LN3 rows 1-3 (linker namespaces, app.rs NS_ROWS): a modern unbundled app's classloader namespace refuses private platform libraries by name and by path, from Java and from its JNI code, and an own
     * library whose DT_NEEDED is private (libatl_needs_private.so: its constructor's marker must not run); public liblog/libz and the own sibling stay loadable. `jni` null: the JNI rows are skipped.
     * `isa`: the app's instruction set (its nativeLibraryDir's last part); the private path is the guest's own copy in the native-bridge lib dir `<lib>/<isa>` (NBS layout), which exists on a device with that bridge.
     */
    private static void linkerNamespaces(Class<?> jni, String isa) {
        final String privatePath = (android.os.Process.is64Bit() ? "/system/lib64/" : "/system/lib/") + isa + "/" + PRIVATE_LIB;
        nsLoad("loadLibraryPrivate", new Runnable() {
            @Override
            public void run() {
                System.loadLibrary("cutils");
            }
        });
        nsLoad("loadPrivatePath", new Runnable() {
            @Override
            public void run() {
                System.load(privatePath);
            }
        });
        nsLoad("loadNeedsPrivate", new Runnable() {
            @Override
            public void run() {
                System.loadLibrary("atl_needs_private");
            }
        });
        if (jni == null) {
            return;
        }
        String[][] rows = {
            {"dlopenPrivateName", PRIVATE_LIB},
            {"dlopenPrivatePath", privatePath},
            {"dlopenPublicLog", "liblog.so"},
            {"dlopenPublicZ", "libz.so"},
        };
        for (String[] r : rows) {
            String v;
            try {
                v = String.valueOf(jni.getMethod("nsDlopen", String.class).invoke(null, r[1]));
            } catch (java.lang.reflect.InvocationTargetException e) {
                v = "threw " + e.getCause();
            } catch (Throwable t) {
                v = "threw " + t;
            }
            Log.i("AtlTest", "ns " + r[0] + " = " + v);
        }
    }

    /** Order matters: tlsCounter is per thread, so threadSum's worker and a fresh Java thread must leave the main thread's count alone. */
    private void bridge1Calls(Class<?> jni) {
        bridge1Call(jni, "tlsCounter#1", "tlsCounter");
        bridge1Call(jni, "tlsCounter#2", "tlsCounter");
        bridge1Call(jni, "threadSum", "threadSum", 100);
        bridge1Call(jni, "tlsCounter#3", "tlsCounter");
        // no lambda: the APK build has no LambdaMetafactory desugaring
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                bridge1Call(jni, "tlsCounterFreshThread", "tlsCounter");
            }
        });
        t.start();
        try {
            t.join();
        } catch (InterruptedException e) {
            Log.i("AtlTest", "bridge1 call tlsCounterFreshThread = threw " + e);
        }
        bridge1Call(jni, "errnoRoundTrip", "errnoRoundTrip");
        bridge1Call(jni, "cppThrowCatch", "cppThrowCatch");
        bridge1Call(jni, "dlopenSibling", "dlopenSibling");
        bridge1Call(jni, "greet", "greet", "bridge1");
        bridge1Call(jni, "callJavaAdd", "callJavaAdd", 2, 3);
        bridge1Call(jni, "registeredAnswer", "registeredAnswer");
        // P5 JNI objects rows (AtlJniTest wrappers)
        bridge1Call(jni, "stringChars", "stringChars");
        bridge1Call(jni, "arrayElements", "arrayElements");
        bridge1Call(jni, "directBuffer", "directBuffer");
        bridge1Call(jni, "wideArgs", "wideArgs");
        bridge1Call(jni, "exceptions", "exceptions");
        bridge1Call(jni, "monitors", "monitors");
        bridge1Call(jni, "jniRefs", "jniRefs");
        bridge1Call(jni, "guestThreadAttach", "guestThreadAttach");
        bridge1Call(jni, "sigsegvRecover", "sigsegvRecover");
        bridge1Call(jni, "nullFieldRead", "nullFieldRead");
        bridge1Call(jni, "jitUpCall", "jitUpCall");
        bridge1Call(jni, "guestLog", "guestLog");
        bridge1Call(jni, "propCallbacks", "propCallbacks");
        bridge1Call(jni, "firstConfig", "firstConfig");
        bridge1Call(jni, "glesPbuffer", "glesPbuffer");
        bridge1Call(jni, "driverMapped", "driverMapped");
        // S3 (plan gs3): the ES1 scene through libGLESv1_CM.so on an EGL10 context made here, as Happy Jump's GLSurfaceView makes one
        bridge1Call(jni, "es1Begin", "es1Begin");
        bridge1Call(jni, "es1Version", "es1Version");
        bridge1Call(jni, "es1Driver", "es1Driver");
        bridge1Call(jni, "es1Pixels", "es1Pixels");
        bridge1Call(jni, "es1End", "es1End");
        bridge1Call(jni, "assetProbe", "assetProbe", getAssets());
        bridge1Call(jni, "bitmapArgb8888", "bitmapProbe", bitmap3x2(Bitmap.Config.ARGB_8888, ARGB_PIXELS));
        bridge1Call(jni, "bitmapRgb565", "bitmapProbe", bitmap3x2(Bitmap.Config.RGB_565, RGB565_PIXELS));
        bridge1Call(jni, "windowProbe", "windowProbe", probeSurface());
        bridge1Call(jni, "mediandkLinked", "mediandkLinked");
        bridge1Call(jni, "mediaProbe", "mediaProbe");
        bridge1Call(jni, "aaudioProbe", "aaudioProbe");
        bridge1Call(jni, "aaudioFloatProbe", "aaudioFloatProbe");
        bridge1Call(jni, "openmaxalProbe", "openmaxalProbe");
        bridge1Call(jni, "vulkanProbe", "vulkanProbe");
        bridge1Call(jni, "resolverProbe", "resolverProbe");
        bridge1Call(jni, "cpuProbe", "cpuProbe", Runtime.getRuntime().availableProcessors());
        bridge1Call(jni, "cpuinfoView", "cpuinfoView", procCpuinfo());
        bridge1Call(jni, "keyDtorDetachReturn", "keyDtorDetach", 0);
        bridge1Call(jni, "keyDtorDetachExit", "keyDtorDetach", 1);
        bridge1Call(jni, "keyDtorAttach", "keyDtorDetach", 2);
        bridge1Call(jni, "attachedExit", "attachedExit");
        bridge1Call(jni, "nullString", "nullString");
        // tr-first blocker 5: (a) on this thread inside the call; then a fresh thread arms the main looper for (b), read in onActivityResult
        bridge1Call(jni, "looperNow", "looperNow");
        bridge1Call(jni, "vsyncFrames", "vsyncFrames", (int) (1e9 / getWindowManager().getDefaultDisplay().getRefreshRate()));
        Thread arm = new Thread(new Runnable() {
            @Override
            public void run() {
                bridge1Call(jni, "looperArm", "looperArm");
            }
        });
        arm.start();
        try {
            arm.join();
        } catch (InterruptedException e) {
            Log.i("AtlTest", "bridge1 call looperArm = threw " + e);
        }
    }

    /** windowProbe's Surface: a SurfaceTexture's producer with default buffer size WINDOW_W x WINDOW_H (app.rs BRIDGE1_CALLS windowProbe). */
    private static final int WINDOW_W = 48;
    private static final int WINDOW_H = 32;

    private static android.view.Surface probeSurface() {
        android.graphics.SurfaceTexture st = new android.graphics.SurfaceTexture(0);
        st.setDefaultBufferSize(WINDOW_W, WINDOW_H);
        return new android.view.Surface(st);
    }

    /** The C3 bitmap rows' pixels, row-major, opaque, exact in both configs (app.rs BRIDGE1_CALLS): red, green, blue / white, black, gray 0x80 (ARGB_8888); yellow for the last one in RGB_565, whose 565 values are exact for primaries and 0 / 255 channels. */
    private static final int[] ARGB_PIXELS = {
        0xFFFF0000, 0xFF00FF00, 0xFF0000FF, 0xFFFFFFFF, 0xFF000000, 0xFF808080,
    };
    private static final int[] RGB565_PIXELS = {
        0xFFFF0000, 0xFF00FF00, 0xFF0000FF, 0xFFFFFFFF, 0xFF000000, 0xFFFFFF00,
    };

    /** A 3x2 bitmap of `config` holding `pixels`. */
    private static Bitmap bitmap3x2(Bitmap.Config config, int[] pixels) {
        Bitmap b = Bitmap.createBitmap(3, 2, config);
        b.setPixels(pixels, 0, 3, 0, 0, 3, 2);
        return b;
    }

    /** C12 legacy rows (AtlLegacyTest.java), loaded apart from the bridge-1 fixture. A failed load logs every row as threw, with ART's reason (the library's name). */
    private static void bridge1Legacy() {
        String[] rows = {"legacyStdio", "legacyNew", "zRoundTrip"};
        // every row skipped: the library is not loaded either
        if (SKIPPED.containsAll(java.util.Arrays.asList(rows))) {
            for (String row : rows) {
                Log.i("AtlTest", "bridge1 call " + row + " = skipped");
            }
            return;
        }
        Class<?> legacy;
        try {
            legacy = Class.forName("atl.bridge1.testlib.AtlLegacyTest");
        } catch (Throwable t) {
            for (String row : rows) {
                Log.i("AtlTest", "bridge1 call " + row + " = threw " + t);
            }
            return;
        }
        for (String row : rows) {
            bridge1Call(legacy, row, row);
        }
    }

    /** The default TrustManagerFactory's issuers (Conscrypt: AndroidCAStore -> TrustedCertificateStore): "trusted <ROOT> of <n>", or why not. */
    private static String caCerts() {
        try {
            TrustManagerFactory f = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm());
            f.init((KeyStore) null);
            for (TrustManager tm : f.getTrustManagers()) {
                if (tm instanceof X509TrustManager) {
                    X509Certificate[] issuers = ((X509TrustManager) tm).getAcceptedIssuers();
                    for (X509Certificate c : issuers) {
                        if (c.getSubjectX500Principal().getName().contains(ROOT)) {
                            return "trusted " + ROOT + " of " + issuers.length;
                        }
                    }
                    return "FAIL no " + ROOT + " among " + issuers.length;
                }
            }
            return "FAIL no X509TrustManager";
        } catch (Exception e) {
            return "FAIL " + e;
        }
    }

    /**
     * "constructed" when `new SoundPool` returns (libsoundpool.so loaded, its constructor ran); else "threw <throwable>" with its frames
     * (innermost first, " <- " between, one log line) so the line says where it came from. Released at once: the gate plays nothing.
     */
    private static String soundPool() {
        try {
            SoundPool pool = new SoundPool(4, AudioManager.STREAM_MUSIC, 0);
            pool.release();
            return "constructed";
        } catch (Throwable t) {
            StringBuilder s = new StringBuilder("threw " + t);
            StackTraceElement[] frames = t.getStackTrace();
            for (int i = 0; i < frames.length && i < 12; i++) {
                s.append(" <- ").append(frames[i]);
            }
            for (Throwable c = t.getCause(); c != null; c = c.getCause()) {
                s.append(" caused by ").append(c);
            }
            return s.toString();
        }
    }

    /**
     * Happy Jump's GameShared.loadMusic sequence (app.rs MEDIAPLAYER, native_load.rs PLAYER_STEPS): one line per step, "<step> ok" or "<step> <throwable>".
     * start() in Idle: no exception; AOSP reports INVALID_OPERATION to the (absent) listener (android_media_MediaPlayer.cpp _start). Released at once; the gate plays nothing.
     */
    private static void mediaPlayer() {
        MediaPlayer mp;
        try {
            mp = new MediaPlayer();
            mediaPlayerLog("new ok");
        } catch (Throwable t) {
            mediaPlayerLog("new " + thrown(t));
            return;
        }
        try {
            mp.setLooping(true);
            mediaPlayerLog("setLooping ok");
        } catch (Throwable t) {
            mediaPlayerLog("setLooping " + thrown(t));
        }
        try {
            mp.setVolume(0.5f, 0.5f);
            mediaPlayerLog("setVolume ok");
        } catch (Throwable t) {
            mediaPlayerLog("setVolume " + thrown(t));
        }
        try {
            mp.start();
            mediaPlayerLog("start ok");
        } catch (Throwable t) {
            mediaPlayerLog("start " + thrown(t));
        }
        try {
            mp.release();
            mediaPlayerLog("release ok");
        } catch (Throwable t) {
            mediaPlayerLog("release " + thrown(t));
        }
    }

    /**
     * Two sounds opened one after the other, each with mediaPlayer()'s steps after `new` (setLooping, setVolume, start, release); one line
     * `mediaplayer-open: pair <ms> ms`, and `mediaplayer-open: <step> <throwable>` for each step that threw. Without ENFORCE_VINTF_MANIFEST
     * each player's VINTF lookup logs "Potential race detected" (libhidl ServiceManagement.cpp getRawServiceInternal): the gate's criterion.
     */
    private static void mediaPlayerOpenPair() {
        long t0 = System.nanoTime();
        for (int i = 0; i < 2; i++) {
            MediaPlayer mp;
            try {
                mp = new MediaPlayer();
            } catch (Throwable t) {
                Log.i("AtlTest", "mediaplayer-open: new " + thrown(t));
                return;
            }
            try {
                mp.setLooping(true);
                mp.setVolume(0.5f, 0.5f);
                mp.start();
            } catch (Throwable t) {
                Log.i("AtlTest", "mediaplayer-open: step " + thrown(t));
            } finally {
                mp.release();
            }
        }
        Log.i("AtlTest", "mediaplayer-open: pair " + (System.nanoTime() - t0) / 1000000L + " ms");
    }

    private static void mediaPlayerLog(String text) {
        Log.i("AtlTest", "mediaplayer: " + text);
    }

    /** A throwable's class and message on one line. */
    private static String thrown(Throwable t) {
        return t.getClass().getName() + ": " + String.valueOf(t.getMessage()).replace('\n', ' ');
    }

    /** How long the media.player probe waits for the view's answer before its line says so (app.rs MEDIA_PLAYER_SERVICE). */
    private static final long PROBE_MS = 20000L;

    /**
     * media.player through the process's view (audio P1a): setDataSource(fd) on a stored asset of bytes no demuxer knows. The native call looks the service up
     * (IMediaDeathNotifier::getMediaPlayerService, waitForService); the service answers and setDataSource returns, so the line reads "returned" (MediaPlayer.java drops a native error). A lookup nobody
     * answers blocks the call, so the probe runs on its own thread and the line then says "no answer".
     */
    private void mediaPlayerService() {
        Thread probe = new Thread(new Runnable() {
            @Override
            public void run() {
                String r;
                try {
                    AssetFileDescriptor afd = getAssets().openFd("stored.bin");
                    MediaPlayer mp = new MediaPlayer();
                    mp.setDataSource(afd.getFileDescriptor(), afd.getStartOffset(), afd.getLength());
                    r = "returned";
                    // VideoView's next step (prepareAsync in the game): the prepare creates the extractor; the WAV rounds (app.rs MEDIA_WAV) are the check that it works
                    try {
                        mp.prepare();
                    } catch (Exception e) {
                        // the bytes are no media, so the prepare fails; the line above already answered the probe
                    }
                } catch (Throwable t) {
                    r = thrown(t);
                }
                Log.i("AtlTest", "media.player: " + r);
            }
        });
        probe.start();
        try {
            probe.join(PROBE_MS);
        } catch (InterruptedException e) {
            Log.i("AtlTest", "media.player: interrupted " + e);
        }
        if (probe.isAlive()) {
            Log.i("AtlTest", "media.player: no answer within " + PROBE_MS + " ms");
        }
    }

    /**
     * WAV rounds of the media.player WAV probe (app.rs MEDIA_WAV): even rounds pass the fd, odd rounds the path. MediaPlayer.java:1237-1238 opens a path and
     * passes its fd, so both reach GenericSource through the same fd route.
     */
    private static final int WAV_ROUNDS = 4;
    /** Length of the probe's WAV, and the position each round seeks to (app.rs MEDIA_WAV). */
    private static final int WAV_SECONDS = 2;
    private static final int WAV_SEEK_MS = 1000;
    /** Rounds of the reset probe; the bound each round of the WAV and reset probes gets (app.rs MEDIA_ROUND_BOUND_MS). */
    private static final int RESET_ROUNDS = 4;
    private static final long ROUND_BOUND_MS = 10000L;

    /**
     * Diagnosis, not gated: MediaMetadataRetriever reads the WAV's mime from the fd through a PlayerServiceFileSource and the same
     * MediaExtractorFactory::Create that GenericSource runs (StagefrightMetadataRetriever.cpp:96,105). A mime here means the sniff works on that source, so
     * a failing MediaPlayer line sits in GenericSource's own flow.
     */
    private void mediaRetrieverWav() {
        File wav;
        try {
            wav = writeWav("retriever.wav");
        } catch (IOException e) {
            Log.i("AtlTest", "mediaretriever: no file " + thrown(e));
            return;
        }
        MediaMetadataRetriever r = new MediaMetadataRetriever();
        FileInputStream in = null;
        try {
            in = new FileInputStream(wav);
            r.setDataSource(in.getFD());
            Log.i("AtlTest", "mediaretriever: fd mime " + r.extractMetadata(MediaMetadataRetriever.METADATA_KEY_MIMETYPE));
        } catch (Throwable t) {
            Log.i("AtlTest", "mediaretriever: fd " + thrown(t));
        } finally {
            try {
                r.release();
            } catch (IOException e) {
                Log.i("AtlTest", "mediaretriever: release " + thrown(e));
            }
            if (in != null) {
                try {
                    in.close();
                } catch (IOException e) {
                    Log.i("AtlTest", "mediaretriever: close " + thrown(e));
                }
            }
        }
    }

    /**
     * Diagnosis, not gated: android.media.MediaExtractor (the NDK extractor path, FileSource) reads the track count of the same WAV by path and by fd, so a
     * failing MediaPlayer line can be set against an extractor that works in the same process.
     */
    private void mediaExtractorWav() {
        File wav;
        try {
            wav = writeWav("extractor.wav");
        } catch (IOException e) {
            Log.i("AtlTest", "mediaextractor: no file " + thrown(e));
            return;
        }
        String[] how = {"path", "fd"};
        for (int i = 0; i < how.length; i++) {
            MediaExtractor ex = new MediaExtractor();
            try {
                if (i == 0) {
                    ex.setDataSource(wav.getPath());
                } else {
                    FileInputStream in = new FileInputStream(wav);
                    try {
                        ex.setDataSource(in.getFD());
                    } finally {
                        in.close();
                    }
                }
                Log.i("AtlTest", "mediaextractor: " + how[i] + " tracks " + ex.getTrackCount());
            } catch (Throwable t) {
                Log.i("AtlTest", "mediaextractor: " + how[i] + " " + thrown(t));
            } finally {
                ex.release();
            }
        }
    }

    /**
     * media.extractor end to end (app.rs MEDIA_WAV): a WAV is set, prepared, started, sought and reset, per round, on a worker (joinProbe) so a round that
     * never returns is named. A failing step logs its throwable.
     */
    private void mediaPlayerWav() {
        final File wav;
        try {
            wav = writeWav("probe.wav");
        } catch (IOException e) {
            Log.i("AtlTest", "mediaplayer-wav: no file " + thrown(e));
            return;
        }
        final AtomicReference<String> at = new AtomicReference<String>("setDataSource");
        Thread worker = new Thread(new Runnable() {
            @Override
            public void run() {
                for (int i = 0; i < WAV_ROUNDS; i++) {
                    at.set("setDataSource");
                    MediaPlayer mp = new MediaPlayer();
                    try {
                        if (i % 2 == 0) {
                            FileInputStream in = new FileInputStream(wav);
                            try {
                                mp.setDataSource(in.getFD());
                            } finally {
                                in.close();
                            }
                        } else {
                            mp.setDataSource(wav.getPath());
                        }
                        at.set("prepare");
                        mp.prepare();
                        at.set("start");
                        mp.start();
                        at.set("seekTo");
                        mp.seekTo(WAV_SEEK_MS);
                        at.set("reset");
                        long t0 = System.nanoTime();
                        mp.reset();
                        long t1 = System.nanoTime();
                        long ms = (t1 - t0) / 1000000L;
                        // t0/t1: CLOCK_MONOTONIC ns, the harness's span for the starvation rule
                        Log.i("AtlTest", "mediaplayer-wav: round " + i + " ok " + ms + " ms t0=" + t0 + " t1=" + t1);
                    } catch (Throwable t) {
                        Log.i("AtlTest", "mediaplayer-wav: round " + i + " " + at.get() + " " + thrown(t));
                    } finally {
                        mp.release();
                    }
                }
            }
        });
        worker.start();
        joinProbe(worker, "mediaplayer-wav", WAV_ROUNDS, at);
    }

    /**
     * l1-restart regression (app.rs MEDIA_RESET): a seek is issued and reset runs at once, so the seek-complete notify can still be pending in the
     * service while reset waits for the service. On a worker thread (joinProbe): each round gets ROUND_BOUND_MS; a reset that never returns leaves its round
     * line out and the probe's line says "no answer within ... at reset".
     */
    private void mediaPlayerReset() {
        final AtomicReference<String> at = new AtomicReference<String>("setDataSource");
        Thread worker = new Thread(new Runnable() {
            @Override
            public void run() {
                int i = 0;
                try {
                    File wav = writeWav("reset.wav");
                    for (i = 0; i < RESET_ROUNDS; i++) {
                        MediaPlayer mp = new MediaPlayer();
                        try {
                            at.set("setDataSource");
                            mp.setDataSource(wav.getPath());
                            at.set("prepare");
                            mp.prepare();
                            at.set("start");
                            mp.start();
                            at.set("seekTo");
                            mp.seekTo(WAV_SEEK_MS);
                            at.set("reset");
                            long t0 = System.nanoTime();
                            mp.reset();
                            long t1 = System.nanoTime();
                            long ms = (t1 - t0) / 1000000L;
                            Log.i("AtlTest", "mediaplayer-reset: round " + i + " ok " + ms + " ms t0=" + t0 + " t1=" + t1);
                        } finally {
                            mp.release();
                        }
                    }
                } catch (Throwable t) {
                    Log.i("AtlTest", "mediaplayer-reset: round " + i + " " + at.get() + " " + thrown(t));
                }
            }
        });
        worker.start();
        joinProbe(worker, "mediaplayer-reset", RESET_ROUNDS, at);
    }

    /**
     * Waits for a probe's worker: rounds * ROUND_BOUND_MS in all. A worker still running after that is named with the step it was in, so a round that
     * never returns reads "no answer within <ms> ms at <step>" (app.rs round_failures).
     */
    private void joinProbe(Thread worker, String name, int rounds, AtomicReference<String> at) {
        try {
            worker.join(rounds * ROUND_BOUND_MS);
        } catch (InterruptedException e) {
            Log.i("AtlTest", name + ": interrupted " + e);
        }
        if (worker.isAlive()) {
            Log.i("AtlTest", name + ": no answer within " + rounds * ROUND_BOUND_MS + " ms at " + at.get());
        }
    }

    /** A PCM WAV of silence, WAV_SECONDS long at 8 kHz, 16-bit mono, in the app's files dir: no asset to ship. */
    private File writeWav(String name) throws IOException {
        int rate = 8000;
        int dataLen = rate * 2 * WAV_SECONDS;
        ByteBuffer b = ByteBuffer.allocate(44 + dataLen).order(ByteOrder.LITTLE_ENDIAN);
        b.put("RIFF".getBytes()).putInt(36 + dataLen).put("WAVE".getBytes());
        b.put("fmt ".getBytes()).putInt(16).putShort((short) 1).putShort((short) 1);
        b.putInt(rate).putInt(rate * 2).putShort((short) 2).putShort((short) 16);
        b.put("data".getBytes()).putInt(dataLen);
        File f = new File(getFilesDir(), name);
        FileOutputStream out = new FileOutputStream(f);
        try {
            out.write(b.array());
        } finally {
            out.close();
        }
        return f;
    }
}
