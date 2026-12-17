// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsessioninstaller;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageInstaller;
import android.os.Bundle;
import android.util.Log;

/**
 * A store's updates of installed packages while it is on screen, one session after the previous one's status: the user package to version 2, then back to version 1 (a downgrade
 * AOSP refuses), then the store itself, a system package, to version 2 (the update kills the store, so that session tells no status).
 */
public class Update extends Activity {
    private static final String STATUS = "com.example.atlsessioninstaller.UPDATE_STATUS";

    private int step;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        getApplicationContext().registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                Log.i(Main.TAG, "update " + (step == 0 ? "target" : "downgrade")
                        + " status=" + intent.getIntExtra(PackageInstaller.EXTRA_STATUS, -1)
                        + " message=" + intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE));
                step++;
                next();
            }
        }, new IntentFilter(STATUS), Context.RECEIVER_NOT_EXPORTED);
        next();
    }

    private void next() {
        try {
            if (step == 0) {
                commit(Main.TARGET, "target2.apk");
            } else if (step == 1) {
                commit(Main.TARGET, "base.apk");
            } else {
                commit(getPackageName(), "self2.apk");
            }
        } catch (Exception e) {
            Log.e(Main.TAG, "failed", e);
        }
    }

    private void commit(String name, String asset) throws Exception {
        int id = Main.create(this, name);
        try (PackageInstaller.Session session = getPackageManager().getPackageInstaller().openSession(id)) {
            Main.write(this, session, "base", asset);
            Intent intent = new Intent(STATUS).setPackage(getPackageName());
            PendingIntent status = PendingIntent.getBroadcast(
                    getApplicationContext(), id, intent, PendingIntent.FLAG_MUTABLE);
            session.commit(status.getIntentSender());
        }
    }
}
