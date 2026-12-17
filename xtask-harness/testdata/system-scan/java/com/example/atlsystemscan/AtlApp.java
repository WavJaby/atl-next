// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsystemscan;

import android.app.Application;
import android.content.pm.ApplicationInfo;
import android.util.Log;

/** `xtask test system-scan`'s persistent arms (system_scan.rs counts the `app create` lines): the Application the manifest names; its onCreate is one process start, logging the flags it has. */
public class AtlApp extends Application {
    private static final String TAG = "AtlSystemScan";

    @Override
    public void onCreate() {
        super.onCreate();
        int flags = getApplicationInfo().flags;
        Log.i(TAG, "app create persistent " + ((flags & ApplicationInfo.FLAG_PERSISTENT) != 0)
                + " system " + ((flags & ApplicationInfo.FLAG_SYSTEM) != 0));
    }
}
