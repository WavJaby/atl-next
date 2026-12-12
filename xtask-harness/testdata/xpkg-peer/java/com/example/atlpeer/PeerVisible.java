// SPDX-License-Identifier: MIT
package com.example.atlpeer;

import android.app.Activity;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;
import android.widget.TextView;

/**
 * The visible callee: its window is another process's, which the services refuse (ADD_BAD_APP_TOKEN) until W1, so ViewRootImpl throws BadTokenException out of handleResumeActivity and the
 * process dies. The handler logs the exception class before the runtime's own handler ends the process: "visible uncaught <class>".
 */
public class PeerVisible extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        final Thread.UncaughtExceptionHandler runtime = Thread.getDefaultUncaughtExceptionHandler();
        Thread.setDefaultUncaughtExceptionHandler((thread, e) -> {
            Log.i(PeerApp.TAG, "visible uncaught " + e.getClass().getName());
            if (runtime != null) {
                runtime.uncaughtException(thread, e);
            }
        });
        Log.i(PeerApp.TAG, "visible created pid=" + Process.myPid());
        TextView view = new TextView(this);
        view.setText("peer");
        setContentView(view);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(PeerApp.TAG, "visible resumed");
    }
}
