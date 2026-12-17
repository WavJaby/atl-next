// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpeer;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;

/**
 * The NoDisplay callee (Theme.NoDisplay): returns RESULT_OK with data and finishes in onCreate, before any resume, as a NoDisplay activity must (Activity.java:9325-9334 throws for one that has not
 * finished when onResume completes). Logs "result created pid=<n> calling=<package>": getCallingPackage is the caller's (ActivityClientController.getCallingPackage of the result record).
 */
public class PeerResult extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        String calling = getCallingPackage();
        Log.i(PeerApp.TAG, "result created pid=" + Process.myPid() + " calling=" + calling);
        setResult(RESULT_OK, new Intent().putExtra("peer", "atl-peer-ok").putExtra("calling", calling));
        finish();
    }
}
