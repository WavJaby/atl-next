// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlwebviewad;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.View;
import android.webkit.JavascriptInterface;
import android.webkit.WebChromeClient;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;

/**
 * The ad: a full-window WebView in a FrameLayout (UnityAds' FullScreenWebViewDisplay, A8), its page animating as a playing ad does. The page logs the order of the mouse events it gets
 * through the bridge ({@link Events}): `wva page ev <mousedown|mouseup|click>`, each logged before the handler returns, so the log's order is the page's.
 * Logs: `wva ad resumed`, `wva ad page finished`, `wva ad layout window=<w>x<h>`.
 */
public class AdActivity extends Activity {
    static final String TAG = "AtlWindow";
    /**
     * A full-window target: mousedown, mouseup and click, in the capture phase at the document. A rotating, large element repaints every frame (the ad's video keeps the display thread busy).
     * loadData: no '#', '%' or '?' in the text (loadData takes it as a URL: a '#' ends the page there, a '%' starts an escape; measured: the first draft's '#rrggbb' colours and `%360` left a page with no script).
     * The script's last act is `atl.ev('ready')`, so a page whose script never ran fails the ad-shown sub-gate, not click-order.
     */
    static final String PAGE_HTML = "<html><head><meta name=\"viewport\" content=\"width=device-width\"></head><body style=\"margin:0;overflow:hidden\">"
            + "<div id=\"spin\" style=\"position:absolute;left:10vw;top:10vh;width:80vw;height:80vh;background:linear-gradient(45deg,rgb(192,48,48),rgb(48,96,192),rgb(48,192,96))\"></div>"
            + "<script>var n=0;(function f(){document.getElementById('spin').style.transform='rotate('+(n=n>358?0:n+1)+'deg)';requestAnimationFrame(f)})();"
            + "['mousedown','mouseup','click'].forEach(function(t){document.addEventListener(t,function(e){atl.ev(e.type)},true)});atl.ev('ready')</script></body></html>";

    /** The page's report (`atl`): a bridge call returns before the page's handler does, so the log's order is the page's. */
    static final class Events {
        @JavascriptInterface
        public void ev(String type) {
            Log.i(TAG, "wva page ev " + type);
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        FrameLayout root = new FrameLayout(this);
        WebView w = new WebView(this);
        w.getSettings().setJavaScriptEnabled(true);
        w.addJavascriptInterface(new Events(), "atl");
        w.setWebViewClient(new WebViewClient() {
            @Override
            public void onPageFinished(WebView view, String url) {
                Log.i(TAG, "wva ad page finished");
            }
        });
        w.setWebChromeClient(new WebChromeClient());
        w.addOnLayoutChangeListener(new View.OnLayoutChangeListener() {
            private String last = "";

            @Override
            public void onLayoutChange(View v, int l, int t, int r, int b, int ol, int ot, int or, int ob) {
                String line = "wva ad layout window=" + (r - l) + "x" + (b - t);
                if (!line.equals(last)) {
                    last = line;
                    Log.i(TAG, line);
                }
            }
        });
        w.loadData(PAGE_HTML, "text/html", null);
        root.addView(w, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT));
        setContentView(root);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(TAG, "wva ad resumed");
        final Handler ui = new Handler(Looper.getMainLooper());
        ui.post(new Runnable() {
            @Override
            public void run() {
                try {
                    Thread.sleep(STALL_MS);
                } catch (InterruptedException e) {
                    return;
                }
                ui.postDelayed(this, PERIOD_MS);
            }
        });
    }

    /** A playing ad's UI thread is busy (video decoding, the game engine's wrapper views): it stalls STALL_MS of every STALL_MS + PERIOD_MS, so an input event meets a Looper that is behind. */
    static final long STALL_MS = 250;
    static final long PERIOD_MS = 350;
}
