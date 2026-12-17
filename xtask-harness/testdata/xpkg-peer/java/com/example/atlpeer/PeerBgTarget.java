// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpeer;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.widget.TextView;

/**
 * The target of the background starts (PeerBg: blocked, PeerTask: from a visible uid): a window in a Task of its own (its own taskAffinity, so NEW_TASK never reuses PeerTask's). Logs
 * "bg target created case=<extra>"; a blocked start never reaches it (app.rs xpkg_failures).
 */
public class PeerBgTarget extends Activity {
    private static final long SHOWN_MS = 1500;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(PeerApp.TAG, "bg target created case=" + getIntent().getStringExtra("case"));
        TextView view = new TextView(this);
        view.setText("peer bg target");
        setContentView(view);
    }

    @Override
    protected void onResume() {
        super.onResume();
        new Handler(Looper.getMainLooper()).postDelayed(this::finish, SHOWN_MS);
    }
}
