// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlnet;

import android.app.job.JobParameters;
import android.app.job.JobService;
import android.os.Handler;
import android.os.Looper;
import android.os.PersistableBundle;
import android.util.Log;

/**
 * `xtask test broadcast` connectivity row (Main.java enqueues both jobs on the first onLost). The constrained job runs ongoing until the default route drops: its stop comes
 * with JobParameters.getStopReason() STOP_REASON_CONSTRAINT_CONNECTIVITY (7, JobParameters.java:237), and the job answers reschedule (true). The control has no constraint;
 * its fence, FENCE_MS after its start, says whether the constrained job has started.
 * Store row (G5b, Main.scheduleStored): PERSISTED in STORE_NS logs its id, namespace and extras and fences with the count of the other store jobs that started (must be 0).
 * The unpersisted and cancelled jobs, and a copy of PERSISTED under another namespace (the gate's stale record), are never expected to start: any start is logged as other.
 */
public class AtlNetJob extends JobService {
    static final int CONSTRAINED = 1;
    static final int CONTROL = 2;
    static final int PERSISTED = 5;
    static final int UNPERSISTED = 6;
    static final int CANCELLED = 7;
    static final String STORE_NS = "atl.store";
    /** Long enough that a constrained job which ignores its network would have started by the fence. */
    static final long FENCE_MS = 2000;
    static int constrainedRuns;
    static int storeRuns;
    static int otherRuns;

    @Override
    public boolean onStartJob(final JobParameters params) {
        if (params.getJobId() == CONSTRAINED) {
            constrainedRuns++;
            Log.i(Main.TAG, "AtlJob: constrained started run " + constrainedRuns);
            return true;
        }
        if (params.getJobId() == PERSISTED && STORE_NS.equals(params.getJobNamespace())) {
            storeRuns++;
            Log.i(Main.TAG, "AtlJob: persisted started run " + storeRuns + " id " + params.getJobId()
                    + " ns " + params.getJobNamespace() + " extras " + (extrasOk(params.getExtras()) ? "ok" : "bad"));
            new Handler(Looper.getMainLooper()).postDelayed(new Runnable() {
                public void run() {
                    Log.i(Main.TAG, "AtlJob: persisted fence others " + otherRuns);
                    jobFinished(params, false);
                }
            }, FENCE_MS);
            return true;
        }
        if (params.getJobId() == CONTROL) {
            Log.i(Main.TAG, "AtlJob: control started");
            new Handler(Looper.getMainLooper()).postDelayed(new Runnable() {
                public void run() {
                    Log.i(Main.TAG, "AtlJob: pending fence constrained started " + (constrainedRuns > 0));
                    jobFinished(params, false);
                }
            }, FENCE_MS);
            return true;
        }
        otherRuns++;
        Log.i(Main.TAG, "AtlJob: other started id " + params.getJobId() + " ns " + params.getJobNamespace());
        return true;
    }

    /** The extras Main.scheduleStored put: a String, an int, a long and a boolean; the restored bundle must hold them all. */
    static boolean extrasOk(PersistableBundle b) {
        return b != null && "atl".equals(b.getString("text")) && b.getInt("count") == 42
                && b.getLong("big") == 1234567890123L && b.getBoolean("flag");
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        Log.i(Main.TAG, "AtlJob: constrained stopped reason " + params.getStopReason());
        return true;
    }
}
