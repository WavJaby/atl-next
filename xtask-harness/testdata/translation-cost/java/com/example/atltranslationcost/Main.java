// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltranslationcost;

import android.app.Activity;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.widget.FrameLayout;
import android.widget.TextView;

/** Runs the native workloads once on a thread of their own (they outlast the main thread's ANR limit on a board); the GL ones show in the surface, with their frame rate on top. */
public class Main extends Activity implements SurfaceHolder.Callback {
    private static boolean started;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private TextView text;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        SurfaceView view = new SurfaceView(this);
        view.getHolder().addCallback(this);
        text = new TextView(this);
        text.setText("ATL translation cost: " + Build.SUPPORTED_ABIS[0] + " device, see the log");
        FrameLayout frame = new FrameLayout(this);
        frame.addView(view);
        frame.addView(text, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT));
        setContentView(frame);
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        if (started) return;
        started = true;
        System.loadLibrary("atl-translation-cost");
        Surface surface = holder.getSurface();
        new Thread(() -> run(surface), "workloads").start();
        handler.post(new Runnable() {
            private int shown;

            @Override
            public void run() {
                // unchanged text draws nothing: the CPU workloads run with a still window
                int fps = fps();
                if (fps != shown) text.setText("GL workloads: " + fps + " frames/s of work");
                shown = fps;
                handler.postDelayed(this, 500);
            }
        });
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {}

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {}

    private static native void run(Surface surface);

    private static native int fps();
}
