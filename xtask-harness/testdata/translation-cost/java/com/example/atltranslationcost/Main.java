// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltranslationcost;

import android.app.Activity;
import android.os.Build;
import android.os.Bundle;
import android.widget.TextView;

/** Shows the process's ABI and runs the native workloads once on a thread of their own (they outlast the main thread's ANR limit on a board). */
public class Main extends Activity {
    private static boolean started;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        TextView text = new TextView(this);
        text.setText("ATL translation cost: " + Build.SUPPORTED_ABIS[0] + " device, see the log");
        setContentView(text);
        if (started) return;
        started = true;
        System.loadLibrary("atl-translation-cost");
        new Thread(Main::run, "workloads").start();
    }

    private static native void run();
}
