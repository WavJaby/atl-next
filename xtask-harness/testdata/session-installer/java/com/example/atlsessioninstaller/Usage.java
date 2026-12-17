// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsessioninstaller;

import android.app.ActivityManager;
import android.app.usage.StorageStats;
import android.app.usage.StorageStatsManager;
import android.app.usage.UsageEvents;
import android.app.usage.UsageStats;
import android.app.usage.UsageStatsManager;
import android.content.Context;
import android.content.Intent;
import android.os.Process;
import android.os.storage.StorageManager;
import android.util.Log;

import java.util.ArrayList;
import java.util.List;

/**
 * What a privileged store reads about another app (testdata/usage-target) while that app is on screen and after it left: its process state (IActivityManager.getUidProcessState,
 * 2 = PROCESS_STATE_TOP), its usage events, its usage stats and its storage sizes. The harness starts the app once this says it watches.
 */
final class Usage {
    private static final String WATCHED = "com.example.atlusagetarget";
    private static final int TOP = 2;
    private static final long POLL_MS = 100;

    static void watch(Context context) {
        try {
            // installed: it lies in /product beside this one
            int uid = context.getPackageManager().getApplicationInfo(WATCHED, 0).uid;
            Log.i(Main.TAG, "usage watching");
            while (state(context, uid) != TOP) {
                Thread.sleep(POLL_MS);
            }
            Log.i(Main.TAG, "usage on screen state=" + TOP);
            // told again until it left: its receiver is registered in onCreate, which may run after the state is TOP
            while (state(context, uid) == TOP) {
                context.sendBroadcast(new Intent(WATCHED + ".FINISH").setPackage(WATCHED));
                Thread.sleep(POLL_MS);
            }
            Log.i(Main.TAG, "usage left the screen");
            UsageStatsManager usage = context.getSystemService(UsageStatsManager.class);
            List<Integer> events = new ArrayList<>();
            while (!events.contains(UsageEvents.Event.ACTIVITY_STOPPED)) {
                Thread.sleep(POLL_MS);
                events.clear();
                UsageEvents found = usage.queryEvents(0, System.currentTimeMillis() + 1);
                UsageEvents.Event event = new UsageEvents.Event();
                while (found.getNextEvent(event)) {
                    if (WATCHED.equals(event.getPackageName())) {
                        events.add(event.getEventType());
                    }
                }
            }
            Log.i(Main.TAG, "usage events=" + events);
            storage(context);
            for (UsageStats stats : usage.queryUsageStats(UsageStatsManager.INTERVAL_DAILY, 0, System.currentTimeMillis() + 1)) {
                if (WATCHED.equals(stats.getPackageName())) {
                    Log.i(Main.TAG, "usage stats foreground=" + (stats.getTotalTimeInForeground() > 0) + " used=" + (stats.getLastTimeUsed() > 0));
                }
            }
        } catch (Exception e) {
            Log.e(Main.TAG, "usage failed", e);
        }
    }

    /** The sizes of the watched app, whose cache holds 64 KiB (testdata/usage-target); it is a system copy here, so its APK is not counted. */
    private static void storage(Context context) throws Exception {
        StorageStatsManager storage = context.getSystemService(StorageStatsManager.class);
        long total = storage.getTotalBytes(StorageManager.UUID_DEFAULT);
        long free = storage.getFreeBytes(StorageManager.UUID_DEFAULT);
        StorageStats watched = storage.queryStatsForPackage(StorageManager.UUID_DEFAULT, WATCHED, Process.myUserHandle());
        StorageStats user = storage.queryStatsForUser(StorageManager.UUID_DEFAULT, Process.myUserHandle());
        Log.i(Main.TAG, "storage disk=" + (free > 0 && total >= free)
                + " cache=" + (watched.getCacheBytes() >= 64 * 1024)
                + " data=" + (watched.getDataBytes() >= watched.getCacheBytes())
                + " systemApk=" + watched.getAppBytesByDataType(StorageStats.APP_DATA_TYPE_FILE_TYPE_APK)
                + " user=" + (user.getCacheBytes() >= watched.getCacheBytes()));
    }

    private static int state(Context context, int uid) throws ReflectiveOperationException {
        // hidden: not in android.jar
        Object service = ActivityManager.class.getMethod("getService").invoke(null);
        return (int) Class.forName("android.app.IActivityManager").getMethod("getUidProcessState", int.class, String.class)
                .invoke(service, uid, context.getPackageName());
    }
}
