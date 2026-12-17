// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlnobootperm;

import android.app.job.JobParameters;
import android.app.job.JobService;

/** The valid service a persisted job names (JobSchedulerService checks it before the RECEIVE_BOOT_COMPLETED check); no job ever starts here. */
public class NoBootJob extends JobService {
    @Override
    public boolean onStartJob(JobParameters params) {
        return false;
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        return false;
    }
}
