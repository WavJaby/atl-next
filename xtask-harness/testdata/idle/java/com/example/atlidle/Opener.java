// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlidle;

import android.app.Activity;
import android.os.Bundle;

/** Opens another app and leaves: only that app's window holds the run. */
public class Opener extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        startActivity(getPackageManager().getLaunchIntentForPackage("org.fossify.math"));
        finish();
    }
}
