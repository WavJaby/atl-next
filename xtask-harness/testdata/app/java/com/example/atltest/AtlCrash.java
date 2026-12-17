// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;
import android.util.Log;

/**
 * Main.crashStart's START_STICKY service (app.rs CRASH case), in its own process `:crash`: every onStartCommand throws, so its process crashes (RuntimeInit -> handleApplicationCrash).
 * The first crash restarts it after the normal restart delay; the second, inside MIN_CRASH_INTERVAL of that restart, has crashCount 2 and waits BOUND_SERVICE_CRASH_RESTART_DURATION.
 */
public class AtlCrash extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        Log.i("AtlTest", "crash: onStartCommand startId=" + startId + " flags=" + flags);
        throw new IllegalStateException("atl.test.CRASH");
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
