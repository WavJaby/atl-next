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
 * The visible callee: an opaque activity of another package, shown on top of the caller's Task (a child toplevel of the caller's window). It finishes itself a moment after its first resume, as the
 * user's Back does, with RESULT_OK and data: "visible created", "visible resumed", "visible finishing" are the lines the gate reads (app.rs xpkg_failures).
 */
public class PeerVisible extends Activity {
    /** Long enough for AOSP to stop the opaque caller (the stop follows the callee's idle). */
    private static final long SHOWN_MS = 2000;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(PeerApp.TAG, "visible created pid=" + Process.myPid());
        TextView view = new TextView(this);
        view.setText("peer");
        setContentView(view);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(PeerApp.TAG, "visible resumed");
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            Log.i(PeerApp.TAG, "visible finishing");
            setResult(RESULT_OK, new Intent().putExtra("peer", "atl-peer-visible").putExtra("calling", getCallingPackage()));
            finish();
        }, SHOWN_MS);
    }
}
