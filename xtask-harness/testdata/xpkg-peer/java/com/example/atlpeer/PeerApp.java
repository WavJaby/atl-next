// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpeer;

import android.app.Application;
import android.os.Process;
import android.util.Log;

/** "process created pid=<n>": one line per process start, so the gate counts the starts a callee start made (app.rs XPKG rows). */
public class PeerApp extends Application {
    static final String TAG = "AtlPeer";

    @Override
    public void onCreate() {
        super.onCreate();
        Log.i(TAG, "process created pid=" + Process.myPid());
    }
}
