// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpeer;

import android.app.Service;
import android.content.ComponentName;
import android.content.Intent;
import android.os.Binder;
import android.os.IBinder;
import android.util.Log;

/**
 * A background activity start: this service runs in the peer's process ":bg", bound by the caller before any activity of this uid exists (no visible activity, no grace period: the uid has never
 * launched one; a bind, because a start of this uid's service is refused for a stopped target-O app, ActivityManagerService.getAppStartModeLOSP), and starts PeerBgTarget in a new Task from its service
 * context in onBind. AOSP blocks it (BackgroundActivityStartController) and aborts the start (START_ABORTED), which the app sees as success: "bg blocked returned", never "bg uncaught". The caller's
 * onServiceConnected follows, and only then goes on to the peer's other rows: PeerResult would give the uid a visible activity and a grace period. Lines: "bg blocked starting", "bg blocked returned"
 * (app.rs xpkg_failures).
 */
public class PeerBg extends Service {
    @Override
    public IBinder onBind(Intent intent) {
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
        return new Binder();
    }
}
