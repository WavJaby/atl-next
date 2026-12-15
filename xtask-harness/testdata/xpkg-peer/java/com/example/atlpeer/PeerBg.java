// SPDX-License-Identifier: MIT
package com.example.atlpeer;

import android.app.Service;
import android.content.ComponentName;
import android.content.Intent;
import android.os.IBinder;
import android.os.ResultReceiver;
import android.util.Log;

/**
 * A background activity start: this service runs in the peer's process ":bg", started by the caller before any activity of this uid exists (no visible activity, no grace period: the uid has never
 * launched one), and starts PeerBgTarget in a new Task from its service context. AOSP blocks it (BackgroundActivityStartController) and aborts the start (START_ABORTED), which the app sees as success:
 * "bg blocked returned", never "bg uncaught". Then it answers the caller's ResultReceiver (extra "reply"), which goes on to the peer's other rows only afterwards: PeerResult would give the uid a
 * visible activity and a grace period. Lines: "bg blocked starting", "bg blocked returned" (app.rs xpkg_failures).
 */
public class PeerBg extends Service {
    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        Log.i(PeerApp.TAG, "bg blocked starting");
        try {
            startActivity(new Intent()
                .setComponent(new ComponentName(this, PeerBgTarget.class))
                .putExtra("case", "blocked")
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            Log.i(PeerApp.TAG, "bg blocked returned");
        } catch (Throwable e) {
            Log.i(PeerApp.TAG, "bg uncaught " + e.getClass().getName());
        }
        ResultReceiver reply = intent.getParcelableExtra("reply", ResultReceiver.class);
        if (reply != null) reply.send(0, null);
        stopSelf(startId);
        return START_NOT_STICKY;
    }
}
