// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlidle;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.IBinder;

/** A foreground service that never stops itself. */
public class Keep extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        nm.createNotificationChannel(new NotificationChannel("atl.idle", "idle", NotificationManager.IMPORTANCE_LOW));
        Notification n = new Notification.Builder(this, "atl.idle")
                .setSmallIcon(android.R.drawable.ic_dialog_info)
                .setContentTitle("ATL idle")
                .build();
        startForeground(1, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC);
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
