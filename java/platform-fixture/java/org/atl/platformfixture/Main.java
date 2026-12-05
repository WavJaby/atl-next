// SPDX-License-Identifier: MIT
package org.atl.platformfixture;

import android.app.Activity;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.util.Log;
import java.io.FileDescriptor;

/**
 * `xtask test system-scan` row `signature` (xtask-harness/src/system_scan.rs reads the AtlPlatformFixture lines). This package is signed with the platform role and requests
 * GRANT_RUNTIME_PERMISSIONS, a signature permission defined by package android: self GRANTED. The control, org.atl.signingfixture (testkey, same permission request), is installed
 * beside it: DENIED. "control installed" shows the control is there, so DENIED is not a missing package. Row `privapp` places this package (platform- or testkey-signed) in
 * /product/priv-app and reads its verdict of CHANGE_COMPONENT_ENABLED_STATE (signature|privileged, defined by android), which follows the privapp-permissions allowlist.
 * Row `user-partition` reads the same verdict from a per-user partition source, plus the system flag and sourceDir (`system`) and a write to the sourceDir (`write`).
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
        try {
            ApplicationInfo ai = getPackageManager().getPackageInfo(getPackageName(), 0).applicationInfo;
            Log.i(TAG, "system " + ((ai.flags & ApplicationInfo.FLAG_SYSTEM) != 0) + " source " + ai.sourceDir);
            try {
                FileDescriptor fd = Os.open(ai.sourceDir, OsConstants.O_WRONLY | OsConstants.O_APPEND, 0);
                Os.close(fd);
                Log.i(TAG, "write opened");
            } catch (ErrnoException e) {
                Log.i(TAG, "write " + (e.errno == OsConstants.EROFS ? "EROFS" : OsConstants.errnoName(e.errno)));
            }
        } catch (PackageManager.NameNotFoundException e) {
            Log.i(TAG, "lookup failed " + e);
        }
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
