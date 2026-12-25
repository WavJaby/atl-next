// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsplash;

import android.app.Activity;
import android.os.Bundle;
import android.os.SystemClock;

/** Ends its process before a first frame, with a status of its own (xtask-harness/src/window/splash.rs DYING_STATUS). */
public class Dying extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        // the starting window's picture is taken meanwhile
        SystemClock.sleep(4000L);
        Runtime.getRuntime().halt(7);
    }
}
