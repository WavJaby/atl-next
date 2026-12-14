// SPDX-License-Identifier: MIT
package com.example.atlpeer;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.util.Log;
import android.widget.TextView;

/**
 * The other app's launch activity, started by the caller with its launch intent (NEW_TASK): a Task and window of its own. A second start of the same intent only brings the Task to front, so
 * "task created" is logged once and "task new intent" never; it finishes itself after both starts had their time (app.rs xpkg_failures).
 */
public class PeerTask extends Activity {
    /** Longer than the caller waits before its second start (Xpkg.Caller AGAIN_MS), counted from this activity's own resume, which is later than the first start. */
    private static final long SHOWN_MS = 6000;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(PeerApp.TAG, "task created pid=" + Process.myPid());
        TextView view = new TextView(this);
        view.setText("peer task");
        setContentView(view);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        Log.i(PeerApp.TAG, "task new intent");
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(PeerApp.TAG, "task resumed");
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            Log.i(PeerApp.TAG, "task finishing");
            finish();
        }, SHOWN_MS);
    }
}
