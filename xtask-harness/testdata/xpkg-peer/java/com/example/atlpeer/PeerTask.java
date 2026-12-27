// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpeer;

import android.app.Activity;
import android.content.ComponentName;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.util.Log;
import android.widget.TextView;

/**
 * The other app's launch activity, started by the caller with its launch intent (NEW_TASK): a Task and window of its own. A second start of the same intent only brings the Task to front, so
 * "task created" is logged once and "task new intent" never; it finishes itself after both starts had their time (app.rs xpkg_failures). At its first resume it starts PeerBgTarget in a new Task from
 * its application context, as a worker thread of an app does: allowed, as this uid shows a window.
 */
public class PeerTask extends Activity {
    /** Holds this process's Task past the xpkg-again sheets (PeerAgain, started after the caller's second start): the process lives while they show (app.rs xpkg_again_failures). */
    private static final long SHOWN_MS = 15000;
    private boolean bgStarted;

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
        if (!bgStarted) {
            bgStarted = true;
            // a background-style start (NEW_TASK from a non-activity context) of a uid that has a visible window: allowed (BackgroundActivityStartController: the uid has a visible activity)
            try {
                getApplicationContext().startActivity(new Intent()
                    .setComponent(new ComponentName(this, PeerBgTarget.class))
                    .putExtra("case", "visible")
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            } catch (Throwable e) {
                Log.i(PeerApp.TAG, "bg uncaught " + e.getClass().getName());
            }
        }
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            Log.i(PeerApp.TAG, "task finishing");
            finish();
        }, SHOWN_MS);
    }
}
