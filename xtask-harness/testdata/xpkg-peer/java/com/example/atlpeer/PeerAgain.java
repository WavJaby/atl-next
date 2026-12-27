// SPDX-License-Identifier: AGPL-3.0-or-later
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
 * A visible sheet of the caller's Task, in the process of PeerTask (":task"): Xpkg.Caller starts it for a result twice (app.rs row xpkg-again). It shows for a moment, returns RESULT_OK and
 * finishes itself. The second start is a second OPEN_TASK of the same Task in a process that still holds PeerTask's Task, so the process's window for it must open again.
 */
public class PeerAgain extends Activity {
    /** Long enough to present its first scene; the sheet closes before the caller's result starts the second one. */
    private static final long SHOWN_MS = 1000;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(PeerApp.TAG, "again created pid=" + Process.myPid());
        TextView view = new TextView(this);
        view.setText("peer again");
        setContentView(view);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(PeerApp.TAG, "again resumed");
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            Log.i(PeerApp.TAG, "again finishing");
            setResult(RESULT_OK, new Intent().putExtra("peer", "atl-peer-again"));
            finish();
        }, SHOWN_MS);
    }
}
