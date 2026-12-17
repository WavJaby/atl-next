// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsetupwizard;

import android.app.Activity;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.util.Log;

/** Says once both of Provision's settings read 1; polled, as Provision runs beside this start. */
public class Main extends Activity {
    private static final long POLL_MS = 100;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        final Handler h = new Handler(Looper.getMainLooper());
        h.post(new Runnable() {
            @Override public void run() {
                int device = Settings.Global.getInt(getContentResolver(), Settings.Global.DEVICE_PROVISIONED, 0);
                int setup = Settings.Secure.getInt(getContentResolver(), "user_setup_complete", 0); // Settings.Secure.USER_SETUP_COMPLETE, hidden from the SDK
                if (device == 1 && setup == 1) {
                    Log.i("AtlSetupWizard", "provisioned: device=" + device + " setup=" + setup);
                } else {
                    h.postDelayed(this, POLL_MS);
                }
            }
        });
    }
}
