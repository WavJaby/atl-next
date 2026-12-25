// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlhostproxy;

import android.app.Activity;
import android.content.Intent;
import android.content.IntentFilter;
import android.net.ConnectivityManager;
import android.net.LinkProperties;
import android.net.Network;
import android.net.Proxy;
import android.net.ProxyInfo;
import android.os.Bundle;
import android.util.Log;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.LinearLayout;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.TimeUnit;

/**
 * `xtask test host-proxy` (xtask-harness/src/host_proxy.rs). One step per change of the process's `http.proxyHost:http.proxyPort` (none at first); step 1 also starts when none came within {@link #FIRST_MS}.
 * Each step logs what the process knows of the proxy, then loads an http and an https URL with HttpURLConnection and with a WebView, and http from 127.0.0.1. Hosts are named after the step, so the proxy's log tells the loads apart.
 * Lines: `step <n> state ...`, `step <n> <http|https|local> <code> <body>` or `... failed <exception>`, `step <n> <web|webs> title <t>` or `... failed <error code>`, `step <n> done`.
 */
public class Main extends Activity {
    static final String TAG = "AtlProxy";
    /** Proxy.EXTRA_PROXY_INFO, which the SDK hides. */
    static final String EXTRA_PROXY_INFO = "android.intent.extra.PROXY_INFO";
    static final int STEPS = 4;
    static final long FIRST_MS = 45_000;
    static final long WEB_S = 30;

    /** One WebView per scheme: a failed load also finishes, and so does the engine's error page after it, under the view's then current URL; in one view that would answer the next load. */
    private Page web;
    private Page webs;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        web = new Page(this);
        webs = new Page(this);
        LinearLayout both = new LinearLayout(this);
        both.setOrientation(LinearLayout.VERTICAL);
        both.addView(web.view, new LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1));
        both.addView(webs.view, new LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1));
        setContentView(both);
        new Thread(this::steps, "steps").start();
    }

    /** A WebView and the wait for its load: the first main-frame error or finish of the URL asked for. */
    private static final class Page extends WebViewClient {
        final WebView view;
        private volatile String wanted = "";
        private final SynchronousQueue<String> loaded = new SynchronousQueue<>();

        Page(Activity activity) {
            view = new WebView(activity);
            view.getSettings().setJavaScriptEnabled(true);
            view.setWebViewClient(this);
        }

        @Override
        public void onReceivedError(WebView v, WebResourceRequest request, WebResourceError e) {
            if (request.isForMainFrame() && request.getUrl().toString().equals(wanted)) {
                loaded.offer("failed " + e.getErrorCode());
            }
        }

        @Override
        public void onPageFinished(WebView v, String url) {
            if (url.equals(wanted)) {
                // the page's own title: WebView.getTitle follows onReceivedTitle, unordered with this call. Dropped after the load's error: nobody waits then
                v.evaluateJavascript("document.title", title -> loaded.offer("title " + title));
            }
        }

        String show(String url) {
            wanted = url;
            view.post(() -> view.loadUrl(url));
            try {
                String result = loaded.poll(WEB_S, TimeUnit.SECONDS);
                return result == null ? "timeout" : result;
            } catch (InterruptedException e) {
                return "interrupted";
            }
        }
    }

    private void steps() {
        String last = "none";
        for (int n = 1; n <= STEPS; n++) {
            long until = System.currentTimeMillis() + FIRST_MS;
            while (property().equals(last) && (n > 1 || System.currentTimeMillis() < until)) {
                sleep(50);
            }
            last = property();
            String step = "step " + n + " ";
            Log.i(TAG, step + state());
            Log.i(TAG, step + "http " + get("http://url-" + n + ".atl.test/page"));
            Log.i(TAG, step + "https " + get("https://url-" + n + ".atl.test/page"));
            Log.i(TAG, step + "local " + get("http://127.0.0.1:3130/page"));
            Log.i(TAG, step + "web " + web.show("http://web-" + n + ".atl.test/page"));
            Log.i(TAG, step + "webs " + webs.show("https://web-" + n + ".atl.test/page"));
            Log.i(TAG, step + "done");
        }
    }

    private static String property() {
        return text(System.getProperty("http.proxyHost"), System.getProperty("http.proxyPort"));
    }

    private static String text(String host, Object port) {
        return host == null || host.isEmpty() ? "none" : host + ":" + port;
    }

    private static String text(ProxyInfo p) {
        return p == null ? "null" : text(p.getHost(), p.getPort());
    }

    private String state() {
        ConnectivityManager cm = getSystemService(ConnectivityManager.class);
        Network network = cm.getActiveNetwork();
        LinkProperties link = network == null ? null : cm.getLinkProperties(network);
        Intent sticky = registerReceiver(null, new IntentFilter(Proxy.PROXY_CHANGE_ACTION));
        ProxyInfo sent = sticky == null ? null : sticky.getParcelableExtra(EXTRA_PROXY_INFO, ProxyInfo.class);
        return "state property=" + property() + " direct=" + System.getProperty("http.nonProxyHosts")
                + " default=" + text(cm.getDefaultProxy()) + " link=" + (link == null ? "null" : text(link.getHttpProxy()))
                + " sticky=" + text(sent) + " network=" + (network != null);
    }

    private static String get(String url) {
        try {
            HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
            c.setConnectTimeout(10_000);
            c.setReadTimeout(10_000);
            c.setUseCaches(false);
            try (BufferedReader r = new BufferedReader(new InputStreamReader(c.getInputStream()))) {
                return c.getResponseCode() + " " + r.readLine();
            } finally {
                c.disconnect();
            }
        } catch (Exception e) {
            return "failed " + e.getClass().getSimpleName();
        }
    }

    private static void sleep(long ms) {
        try {
            Thread.sleep(ms);
        } catch (InterruptedException e) {
            throw new IllegalStateException(e);
        }
    }
}
