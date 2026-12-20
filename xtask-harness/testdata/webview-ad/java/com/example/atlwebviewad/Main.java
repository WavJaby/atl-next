// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlwebviewad;

import android.app.Activity;
import android.content.Intent;
import android.opengl.GLES20;
import android.opengl.GLSurfaceView;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.widget.FrameLayout;

import javax.microedition.khronos.egl.EGLConfig;
import javax.microedition.khronos.opengles.GL10;

/**
 * The rewarded-ad gate: `xtask test window --stage webview-ad` (xtask-harness/src/window/webview_ad.rs). The game's activity: an animating GLSurfaceView; after its first frame it starts
 * {@link AdActivity}, a second activity of the same task whose content is a full-window WebView (A8's UnityAds ad, maintainer 2026-12-20: clicks on the ad's close button never arrived).
 * Logs: `onResume reached` (the stage's marker), `wva gl frame` once, `wva ad start`.
 */
public class Main extends Activity {
    static final String TAG = "AtlWindow";
    /** After the GL view's first frame, before the ad opens: the game is running when the ad starts. */
    static final long AD_DELAY_MS = 500;

    private final Handler ui = new Handler(Looper.getMainLooper());

    final class Renderer implements GLSurfaceView.Renderer {
        private int frame;

        @Override
        public void onSurfaceCreated(GL10 gl, EGLConfig config) {}

        @Override
        public void onSurfaceChanged(GL10 gl, int width, int height) {
            GLES20.glViewport(0, 0, width, height);
        }

        @Override
        public void onDrawFrame(GL10 gl) {
            GLES20.glClearColor(0.2f, (frame % 60) / 60f, 0.3f, 1f);
            GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT);
            if (frame++ == 0) {
                Log.i(TAG, "wva gl frame");
                ui.postDelayed(new Runnable() {
                    @Override
                    public void run() {
                        Log.i(TAG, "wva ad start");
                        startActivity(new Intent(Main.this, AdActivity.class));
                    }
                }, AD_DELAY_MS);
            }
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        FrameLayout root = new FrameLayout(this);
        GLSurfaceView gl = new GLSurfaceView(this);
        gl.setEGLContextClientVersion(2);
        gl.setRenderer(new Renderer());
        root.addView(gl, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT));
        setContentView(root);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(TAG, "onResume reached");
    }
}
