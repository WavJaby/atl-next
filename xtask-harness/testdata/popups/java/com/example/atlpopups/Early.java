// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpopups;

import android.app.Activity;
import android.os.Bundle;
import android.view.MotionEvent;

/**
 * Scene `early`: a dialog shown in onCreate, before ActivityThread.handleResumeActivity adds the activity's own window. WindowManager keeps an activity's base window below its other windows, so the dialog takes the click.
 */
public class Early extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Main.LoggedDialog d = Main.dialog(this);
        // the scene's end finishes this activity, after its dialog
        Main.CLOSE.add(0, new Runnable() {
            @Override
            public void run() {
                finish();
            }
        });
        Main.ready(d.button, 0, 0);
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent e) {
        Main.touched("early-activity", e);
        return super.dispatchTouchEvent(e);
    }
}
