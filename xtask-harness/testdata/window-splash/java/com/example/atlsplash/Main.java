// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsplash;

import android.app.Activity;
import android.content.Intent;
import android.graphics.Canvas;
import android.graphics.Color;
import android.os.Bundle;
import android.os.SystemClock;
import android.util.Log;
import android.view.View;

/** Shows a black first frame after FIRST_FRAME_DELAY_MS, then starts Dying (xtask-harness/src/window/splash.rs). */
public class Main extends Activity {
    static final String TAG = "AtlWindow";
    /** Long enough for two pictures of the starting window and a resize between them on a loaded host. */
    static final long FIRST_FRAME_DELAY_MS = 8000L;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        SystemClock.sleep(FIRST_FRAME_DELAY_MS);
        setContentView(new View(this) {
            private boolean drawn;

            @Override
            protected void onDraw(Canvas canvas) {
                canvas.drawColor(Color.BLACK);
                if (!drawn) {
                    drawn = true;
                    Log.i(TAG, "onDraw reached");
                    post(() -> startActivity(new Intent(Main.this, Dying.class)
                            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)));
                }
            }
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(TAG, "onResume reached");
    }
}
