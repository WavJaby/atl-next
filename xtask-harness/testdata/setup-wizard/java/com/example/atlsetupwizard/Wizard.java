// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsetupwizard;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;

/** The wizard's HOME activity: it only says it was started. */
public class Wizard extends Activity {
    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i("AtlSetupWizard", "wizard started");
        finish();
    }
}
