// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpeer;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.Intent;
import android.content.IntentSender;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.widget.TextView;

/**
 * The IntentSender starter: an opaque activity of another package (a child toplevel of the caller's Task, as PeerVisible) that starts the IntentSender it was given (a PendingIntent of an activity of
 * the caller's package, extra "sender") for a result, as gms's UnpackingRedirectActivity does (IActivityTaskManager.startActivityIntentSender), and finishes with what came back. Lines: "sender created",
 * "sender starting", "sender result code=<n> third=<extra>" (app.rs xpkg_failures).
 */
public class PeerSender extends Activity {
    /** Long enough for AOSP to stop the opaque caller (as PeerVisible's). */
    private static final long SHOWN_MS = 2000;
    private static final int REQUEST_THIRD = 34;
    private boolean started;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(PeerApp.TAG, "sender created");
        TextView view = new TextView(this);
        view.setText("peer sender");
        setContentView(view);
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (started) return;
        started = true;
        PendingIntent sender = getIntent().getParcelableExtra("sender", PendingIntent.class);
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            Log.i(PeerApp.TAG, "sender starting");
            try {
                startIntentSenderForResult(sender.getIntentSender(), REQUEST_THIRD, null, 0, 0, 0);
            } catch (IntentSender.SendIntentException e) {
                Log.i(PeerApp.TAG, "sender uncaught " + e.getClass().getName());
                finish();
            }
        }, SHOWN_MS);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        String third = data == null ? "none" : data.getStringExtra("third") + "/" + data.getStringExtra("calling");
        Log.i(PeerApp.TAG, "sender result code=" + resultCode + " third=" + third);
        setResult(RESULT_OK, new Intent().putExtra("peer", "atl-peer-sender").putExtra("calling", getCallingPackage()).putExtra("third", third));
        finish();
    }
}
