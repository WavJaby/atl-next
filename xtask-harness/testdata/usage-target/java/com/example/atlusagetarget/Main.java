// SPDX-License-Identifier: MIT
package com.example.atlusagetarget;

import android.app.Activity;
import android.app.usage.UsageStatsManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.os.Bundle;
import android.util.Log;

/** The app another app watches (testdata/session-installer): stays on screen until told to finish, and says what it reads of the usage history without PACKAGE_USAGE_STATS. */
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
                finish();
            }
        }, new IntentFilter("com.example.atlusagetarget.FINISH"), Context.RECEIVER_EXPORTED);
    }
}
