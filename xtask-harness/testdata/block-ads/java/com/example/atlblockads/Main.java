// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlblockads;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import java.net.InetAddress;
import java.net.UnknownHostException;

/**
 * `xtask test block-ads` (xtask-harness/src/block_ads.rs): each name looked up by ART, by guest native code and by a WebView load, one name at a time.
 * Lines: `java <name> <address|failed>`, `native <name> <address|failed>`, `web <name> <error code>`, `done`.
 */
public class Main extends Activity {
    static final String TAG = "AtlBlockAds";
    /** The gate's names (block_ads.rs `NAMES`). */
    static final String[] NAMES = {"ad.atl-gate.test", "x.ad.atl-gate.test", "notad.atl-gate.test", "sentry.justwatch.com", "mine.ad.atl-gate.test", "localhost"};

    private int next;

    static native String resolve(String name);

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        System.loadLibrary("atlresolve");
        new Thread(this::lookups, "lookups").start();
    }

    private void lookups() {
        for (String name : NAMES) {
            String java;
            try {
                java = InetAddress.getByName(name).getHostAddress();
            } catch (UnknownHostException e) {
                java = "failed";
            }
            Log.i(TAG, "java " + name + " " + java);
            Log.i(TAG, "native " + name + " " + resolve(name));
        }
        runOnUiThread(this::load);
    }

    /** A port nobody has in the run's namespace and WebKit does not restrict (it does 1): a name that resolves is a refused connection.
     * One WebView per name: a failed load's error page follows in the same view and would end the next load. */
    private void load() {
        if (next >= NAMES.length) {
            Log.i(TAG, "done");
            return;
        }
        final String name = NAMES[next];
        WebView web = new WebView(this);
        web.setWebViewClient(new WebViewClient() {
            @Override
            public void onReceivedError(WebView v, WebResourceRequest request, WebResourceError e) {
                if (request.isForMainFrame() && next < NAMES.length && name.equals(NAMES[next]) && name.equals(request.getUrl().getHost())) {
                    Log.i(TAG, "web " + name + " " + e.getErrorCode());
                    next++;
                    load();
                }
            }
        });
        setContentView(web);
        web.loadUrl("http://" + name + ":81/");
    }
}
