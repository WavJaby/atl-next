// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlnobootperm;

import android.app.Activity;
import android.app.job.JobInfo;
import android.app.job.JobScheduler;
import android.content.ComponentName;
import android.content.Context;
import android.os.Bundle;
import android.util.Log;

/**
 * `xtask test broadcast` store row (G5b; xtask-harness/src/broadcast.rs reads the AtlNoBoot line): this package does not hold RECEIVE_BOOT_COMPLETED, so a persisted job is
 * refused: AOSP's JobSchedulerService.java:4834-4836 throws IllegalArgumentException after the service checks pass. The activity holds, as atlnet's Main does.
 */
public class Main extends Activity {
    static final String TAG = "AtlNoBoot";
    /** Longer than the harness's steps; the harness stops atld when its checks are done. */
    static final long HOLD_MS = 300_000;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        JobScheduler js = (JobScheduler) getSystemService(Context.JOB_SCHEDULER_SERVICE);
        ComponentName service = new ComponentName(this, NoBootJob.class);
        try {
            int result = js.schedule(new JobInfo.Builder(1, service).setPersisted(true).build());
            Log.i(TAG, "AtlNoBoot: persisted accepted result " + result);
        } catch (IllegalArgumentException e) {
            Log.i(TAG, "AtlNoBoot: persisted refused IllegalArgumentException");
        } catch (SecurityException e) {
            Log.i(TAG, "AtlNoBoot: persisted refused SecurityException");
        }
        try {
            Thread.sleep(HOLD_MS);
        } catch (InterruptedException e) {
            Log.i(TAG, "AtlNoBoot: hold interrupted");
        }
        finish();
    }
}
