// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlidle;

import android.app.Activity;
import android.os.Bundle;

/** Ends its process before any window. */
public class Crash extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        throw new IllegalStateException("atl idle: crash");
    }
}
