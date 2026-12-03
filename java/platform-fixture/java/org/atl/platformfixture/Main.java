// SPDX-License-Identifier: MIT
package org.atl.platformfixture;

import android.app.Activity;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.util.Log;

/**
 * `xtask test system-scan` row `signature` (xtask-harness/src/system_scan.rs reads the AtlPlatformFixture lines). This package is signed with the platform role and requests
 * GRANT_RUNTIME_PERMISSIONS, a signature permission defined by package android: self GRANTED. The control, org.atl.signingfixture (testkey, same permission request), is installed
 * beside it: DENIED. "control installed" shows the control is there, so DENIED is not a missing package. Row `privapp` places this package (platform- or testkey-signed) in
 * /product/priv-app and reads its verdict of CHANGE_COMPONENT_ENABLED_STATE (signature|privileged, defined by android), which follows the privapp-permissions allowlist.
 */
public class Main extends Activity {
    private static final String TAG = "AtlPlatformFixture";
    private static final String PERMISSION = "android.permission.GRANT_RUNTIME_PERMISSIONS";
    private static final String PRIVILEGED = "android.permission.CHANGE_COMPONENT_ENABLED_STATE";
    private static final String CONTROL = "org.atl.signingfixture";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Log.i(TAG, "main create");
        Log.i(TAG, "self " + PERMISSION + " " + verdict(checkSelfPermission(PERMISSION)));
        Log.i(TAG, "self " + PRIVILEGED + " " + verdict(checkSelfPermission(PRIVILEGED)));
        try {
            getPackageManager().getPackageInfo(CONTROL, 0);
            Log.i(TAG, "control installed " + CONTROL);
        } catch (PackageManager.NameNotFoundException e) {
            Log.i(TAG, "control missing " + CONTROL);
        }
        Log.i(TAG, "control " + PERMISSION + " " + verdict(getPackageManager().checkPermission(PERMISSION, CONTROL)));
        Log.i(TAG, "done");
        finish(); // Theme.NoDisplay requires it before onResume
    }

    private static String verdict(int result) {
        return result == PackageManager.PERMISSION_GRANTED ? "GRANTED" : "DENIED";
    }
}
