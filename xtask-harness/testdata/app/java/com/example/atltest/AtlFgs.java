// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.IBinder;
import android.util.Log;

/**
 * Main.foregroundStarts' dataSync foreground service (app.rs FGS row `fgs`), in its own process `:fgs`: its log is `log/<pkg>:fgs.log`, which the gate reads.
 * Calls startForeground with the type its manifest declares (dataSync) and logs the result; the gate kills the process once the services have the start's result, and the foreground state must end with it.
 * START_NOT_STICKY: the death drops the record (ActiveServices.killServicesLocked, canStopIfKilled), so the foreground state ends there, not in a restart.
 */
public class AtlFgs extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        nm.createNotificationChannel(new NotificationChannel("atl.fgs", "fgs", NotificationManager.IMPORTANCE_LOW));
        // the desktop marker: app.rs FGS_NOTICE_TITLE / FGS_NOTICE_BODY (unique among the package's notices)
        Notification n = new Notification.Builder(this, "atl.fgs")
                .setSmallIcon(android.R.drawable.ic_dialog_info)
                .setContentTitle("ATL fgs")
                .setContentText("fgs notice")
                .build();
        try {
            startForeground(1, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC);
        } catch (RuntimeException e) {
            Log.i("AtlTest", "fgs: startForeground threw " + e);
            return START_NOT_STICKY;
        }
        // startForeground returns after the notice reached the desktop (the post is synchronous in the services), so the tail below comes after it:
        // the fake desktop service leaves at the channel row's cancel (app.rs NOTIFY_CALLS). The log line is last: the gate kills this process once it sees it.
        channelTail(nm);
        Log.i("AtlTest", "fgs: startForeground ok");
        return START_NOT_STICKY;
    }

    /** The channel row's cancel of id 8 and its post of id 9 after the desktop's service left (Main.channels no longer makes them; app.rs NOTIFY_CALLS). */
    private void channelTail(NotificationManager nm) {
        nm.cancel("atl.tag", 8);
        nm.notify("atl.tag", 9, new Notification.Builder(this, "atl.test")
                .setSmallIcon(android.R.drawable.ic_dialog_info)
                .setContentTitle("ATL test")
                .setContentText("no service")
                .build());
        nm.cancel("atl.tag", 9);
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
