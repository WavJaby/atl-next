// SPDX-License-Identifier: MIT
package com.example.atlsessioninstaller;

import android.app.ActivityManager;
import android.app.usage.UsageEvents;
import android.app.usage.UsageStats;
import android.app.usage.UsageStatsManager;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

import java.util.ArrayList;
import java.util.List;

/**
 * What a privileged store reads about another app (testdata/usage-target) while that app is on screen and after it left: its process state (IActivityManager.getUidProcessState,
 * 2 = PROCESS_STATE_TOP), its usage events and its usage stats. The harness starts the app once this says it watches.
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
            for (UsageStats stats : usage.queryUsageStats(UsageStatsManager.INTERVAL_DAILY, 0, System.currentTimeMillis() + 1)) {
                if (WATCHED.equals(stats.getPackageName())) {
                    Log.i(Main.TAG, "usage stats foreground=" + (stats.getTotalTimeInForeground() > 0) + " used=" + (stats.getLastTimeUsed() > 0));
                }
            }
        } catch (Exception e) {
            Log.e(Main.TAG, "usage failed", e);
        }
    }

    private static int state(Context context, int uid) throws ReflectiveOperationException {
        // hidden: not in android.jar
        Object service = ActivityManager.class.getMethod("getService").invoke(null);
        return (int) Class.forName("android.app.IActivityManager").getMethod("getUidProcessState", int.class, String.class)
                .invoke(service, uid, context.getPackageName());
    }
}
