// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atldialog;

import android.app.Activity;
import android.graphics.drawable.ColorDrawable;
import android.os.Bundle;
import android.util.Log;
import android.view.View;
import android.view.ViewTreeObserver;
import android.view.Window;

/**
 * The back sub-gate's sub-activity (xtask-harness/src/window/dialog.rs): Main starts it after the dialog's first draw; it leaves Back unhandled, so the services' requestFinish finishes it and Main shows again.
 * It floats (Theme.Dialog in the manifest): a window of SUB, SUB_W x SUB_H, centred, dimming Main's windows below it at Main.DIM; its first draw is logged for the stage's picture of it.
 * Logs onResume and onDestroy with a "sub" prefix, so Main's lines are told apart from its.
 */
public class Sub extends Activity {
    static final int SUB = 0xff408040;
    static final int SUB_W = 120, SUB_H = 60;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        requestWindowFeature(Window.FEATURE_NO_TITLE);
        final View content = new View(this);
        setContentView(content);
        Window window = getWindow();
        window.setBackgroundDrawable(new ColorDrawable(SUB));
        window.setLayout(SUB_W, SUB_H);
        window.setDimAmount(Main.DIM);
        content.getViewTreeObserver().addOnDrawListener(new ViewTreeObserver.OnDrawListener() {
            private boolean logged;

            @Override
            public void onDraw() {
                if (!logged) {
                    logged = true;
                    Log.i(Main.TAG, "sub drawn");
                }
            }
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(Main.TAG, "sub onResume reached");
    }

    @Override
    protected void onDestroy() {
        super.onDestroy();
        Log.i(Main.TAG, "sub onDestroy reached");
    }
}
