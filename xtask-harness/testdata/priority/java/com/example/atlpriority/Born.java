// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpriority;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;

/** Has process ":late" started for no activity, then opens {@link Late} in it. */
public class Born extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        startActivity(new Intent(this, Late.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
