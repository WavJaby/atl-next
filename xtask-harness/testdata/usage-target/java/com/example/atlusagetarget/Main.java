// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlusagetarget;

import android.app.Activity;
import android.app.usage.StorageStatsManager;
import android.app.usage.UsageStatsManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.os.Bundle;
import android.os.Process;
import android.os.storage.StorageManager;
import android.util.Log;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;

/**
 * The app another app watches (testdata/session-installer): stays on screen until told to finish, and says what it reads of the usage history and of storage sizes without PACKAGE_USAGE_STATS.
 * It leaves a cache file for the watcher to measure.
 */
public class Main extends Activity {
    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                if (isFinishing()) {
                    return;
                }
                UsageStatsManager usage = getSystemService(UsageStatsManager.class);
                long now = System.currentTimeMillis() + 1;
                Log.i("AtlUsageTarget", "all=" + usage.queryEvents(0, now).hasNextEvent()
                        + " self=" + usage.queryEventsForSelf(0, now).hasNextEvent());
                storage();
                finish();
            }
        }, new IntentFilter("com.example.atlusagetarget.FINISH"), Context.RECEIVER_EXPORTED);
    }

    private void storage() {
        try {
            write(new File(getCacheDir(), "measured"), 64 * 1024);
            StorageStatsManager storage = getSystemService(StorageStatsManager.class);
            boolean self = storage.queryStatsForPackage(StorageManager.UUID_DEFAULT, getPackageName(), Process.myUserHandle()).getCacheBytes() > 0;
            String other = "read";
            try {
                storage.queryStatsForPackage(StorageManager.UUID_DEFAULT, "com.example.atlsessioninstaller", Process.myUserHandle());
            } catch (SecurityException e) {
                other = "denied";
            }
            Log.i("AtlUsageTarget", "storage self=" + self + " other=" + other);
        } catch (Exception e) {
            Log.e("AtlUsageTarget", "storage failed", e);
        }
    }

    private static void write(File file, int length) throws IOException {
        try (FileOutputStream out = new FileOutputStream(file)) {
            out.write(new byte[length]);
            out.getFD().sync();
        }
    }
}
