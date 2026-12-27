// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlidle;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;

/** Starts [Keep] and leaves: only the service holds the run. */
public class Fgs extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        startForegroundService(new Intent(this, Keep.class));
        finish();
    }
}
