// SPDX-License-Identifier: MIT
package com.example.atlnet;

import android.app.job.JobParameters;
import android.app.job.JobService;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;

/**
 * `xtask test broadcast` connectivity row (Main.java enqueues both jobs on the first onLost). The constrained job runs ongoing until the default route drops: its stop comes
 * with JobParameters.getStopReason() STOP_REASON_CONSTRAINT_CONNECTIVITY (7, JobParameters.java:237), and the job answers reschedule (true). The control has no constraint;
 * its fence, FENCE_MS after its start, says whether the constrained job has started.
 */
public class AtlNetJob extends JobService {
    static final int CONSTRAINED = 1;
    static final int CONTROL = 2;
    /** Long enough that a constrained job which ignores its network would have started by the fence. */
    static final long FENCE_MS = 2000;
    static int constrainedRuns;

    @Override
    public boolean onStartJob(final JobParameters params) {
        if (params.getJobId() == CONSTRAINED) {
            constrainedRuns++;
            Log.i(Main.TAG, "AtlJob: constrained started run " + constrainedRuns);
            return true;
        }
        Log.i(Main.TAG, "AtlJob: control started");
        new Handler(Looper.getMainLooper()).postDelayed(new Runnable() {
            public void run() {
                Log.i(Main.TAG, "AtlJob: pending fence constrained started " + (constrainedRuns > 0));
                jobFinished(params, false);
            }
        }, FENCE_MS);
        return true;
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        Log.i(Main.TAG, "AtlJob: constrained stopped reason " + params.getStopReason());
        return true;
    }
}
