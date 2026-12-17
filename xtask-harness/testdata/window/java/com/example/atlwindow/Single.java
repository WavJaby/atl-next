// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlwindow;

import android.os.Bundle;
import android.os.SystemClock;
import android.util.Log;
import android.view.View;

/** Stage tasks' singleInstance activity, started by Opener into its own Task: Main's quadrants, the first draw held back DRAW_DELAY_MS, so the opener is gone before this Task has content. */
public class Single extends Main {
    static final long DRAW_DELAY_MS = 1000L;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Log.i(TAG, "single task=" + getTaskId() + " root=" + isTaskRoot());
        final long until = SystemClock.uptimeMillis() + DRAW_DELAY_MS;
        View decor = getWindow().getDecorView();
        // a refused pre-draw schedules the next traversal (ViewRootImpl.performTraversals), so this polls at the frame rate
        decor.getViewTreeObserver().addOnPreDrawListener(() -> SystemClock.uptimeMillis() >= until);
    }
}
