// SPDX-License-Identifier: AGPL-3.0-or-later
package org.atl.platformfixture;

import android.app.Activity;
import android.app.PendingIntent;
import android.app.usage.NetworkStats;
import android.app.usage.NetworkStatsManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.IntentSender;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.net.ConnectivityManager;
import android.os.Bundle;
import android.os.Process;
import android.os.RemoteException;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.util.Log;
import java.io.FileDescriptor;
import java.lang.reflect.InvocationTargetException;
import java.util.Collections;
import java.util.List;

/**
 * `xtask test system-scan` row `signature` (xtask-harness/src/system_scan.rs reads the AtlPlatformFixture lines). This package is signed with the platform role and requests
 * GRANT_RUNTIME_PERMISSIONS, a signature permission defined by package android: self GRANTED. The control, org.atl.signingfixture (testkey, same permission request), is installed
 * beside it: DENIED. "control installed" shows the control is there, so DENIED is not a missing package. Row `privapp` places this package (platform- or testkey-signed) in
 * /product/priv-app and reads its verdict of CHANGE_COMPONENT_ENABLED_STATE (signature|privileged, defined by android), which follows the privapp-permissions allowlist.
 * Row `privapp` also reads netstats: PACKAGE_USAGE_STATS (signature|privileged|appop) follows the same allowlist, its app op left at the default;
 * and the time and time zone capabilities: MANAGE_TIME_AND_ZONE_DETECTION (signature|privileged), the same allowlist.
 * Row `user-partition` reads the same verdict from a per-user partition source, plus the system flag and sourceDir (`system`) and a write to the sourceDir (`write`).
 */
public class Main extends Activity {
    private static final String TAG = "AtlPlatformFixture";
    private static final String PERMISSION = "android.permission.GRANT_RUNTIME_PERMISSIONS";
    private static final String PRIVILEGED = "android.permission.CHANGE_COMPONENT_ENABLED_STATE";
    private static final String CONTROL = "org.atl.signingfixture";
    private static final String ROLLBACK_STATUS = "org.atl.platformfixture.ROLLBACK_STATUS";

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
        netStats();
        timeDetection("getTimeCapabilitiesAndConfig");
        timeDetection("getTimeZoneCapabilitiesAndConfig");
        rollback();
        finish(); // Theme.NoDisplay requires it before onResume
    }

    /** A no-argument TimeManager call (a system API, so by reflection) as a setup wizard makes it: the answer's configuration is read unchecked, so a null answer logs "failed". */
    private void timeDetection(String method) {
        try {
            Object answer = call(getSystemService("time_manager"), method);
            if (answer == null) {
                Log.i(TAG, method + " SecurityException");
                return;
            }
            Object configuration = answer.getClass().getMethod("getConfiguration").invoke(answer);
            // reading one setting unparcels the configuration's Bundle, whose toString then names every setting
            configuration.getClass().getMethod("isAutoDetectionEnabled").invoke(configuration);
            Log.i(TAG, method + " " + answer);
        } catch (ReflectiveOperationException | RuntimeException e) {
            Log.i(TAG, method + " failed " + e);
        }
    }

    /**
     * NetworkStatsManager over a device that recorded no traffic: the device total needs more than the caller's own uid (NetworkStatsAccess), the per-uid summary and the own uid's history do not.
     */
    private void netStats() {
        NetworkStatsManager manager = getSystemService(NetworkStatsManager.class);
        long now = System.currentTimeMillis();
        int wifi = ConnectivityManager.TYPE_WIFI;
        try {
            try {
                NetworkStats.Bucket total = manager.querySummaryForDevice(wifi, null, 0, now);
                Log.i(TAG, "netstats device rx=" + total.getRxBytes() + " tx=" + total.getTxBytes() + " uid=" + total.getUid());
            } catch (SecurityException e) {
                Log.i(TAG, "netstats device SecurityException");
            }
            try (NetworkStats summary = manager.querySummary(wifi, null, 0, now)) {
                Log.i(TAG, "netstats summary buckets=" + summary.hasNextBucket());
            }
            try (NetworkStats own = manager.queryDetailsForUid(wifi, null, 0, now, Process.myUid())) {
                Log.i(TAG, "netstats own buckets=" + own.hasNextBucket());
            }
        } catch (RemoteException | RuntimeException e) {
            Log.i(TAG, "netstats failed " + e);
        }
    }

    /**
     * RollbackManager (a system API the debug-key build has no stub of, so by reflection) on a device with no rollbacks, as this package meets it: with MANAGE_ROLLBACKS both lists are empty, reloadPersistedData (TEST_MANAGE_ROLLBACKS, not requested) is refused and a commit
     * reports STATUS_FAILURE_ROLLBACK_UNAVAILABLE to the status receiver; without it every list is a SecurityException. Logs "done" once all of it is logged, the status included.
     */
    private void rollback() {
        Object manager = getSystemService("rollback");
        try {
            Object available = call(manager, "getAvailableRollbacks");
            Object committed = call(manager, "getRecentlyCommittedRollbacks");
            if (available == null) {
                Log.i(TAG, "rollback SecurityException");
                Log.i(TAG, "done");
                return;
            }
            Log.i(TAG, "rollback available=" + ((List<?>) available).size() + " committed=" + ((List<?>) committed).size());
            Log.i(TAG, "rollback reload " + (call(manager, "reloadPersistedData") == null ? "SecurityException" : "returned"));
            Context app = getApplicationContext();
            app.registerReceiver(new BroadcastReceiver() {
                @Override
                public void onReceive(Context context, Intent intent) {
                    Log.i(TAG, "rollback status " + intent.getIntExtra("android.content.rollback.extra.STATUS", -1) + " " + intent.getStringExtra("android.content.rollback.extra.STATUS_MESSAGE"));
                    Log.i(TAG, "done");
                    app.unregisterReceiver(this);
                }
            }, new IntentFilter(ROLLBACK_STATUS), Context.RECEIVER_NOT_EXPORTED);
            PendingIntent status = PendingIntent.getBroadcast(app, 0, new Intent(ROLLBACK_STATUS).setPackage(getPackageName()), PendingIntent.FLAG_MUTABLE);
            manager.getClass().getMethod("commitRollback", int.class, List.class, IntentSender.class).invoke(manager, 1, Collections.emptyList(), status.getIntentSender());
        } catch (ReflectiveOperationException | RuntimeException e) {
            Log.i(TAG, "rollback failed " + e);
            Log.i(TAG, "done");
        }
    }

    /** The no-argument method's result, "returned" for a void one; null when the service refused the caller. */
    private static Object call(Object manager, String name) throws ReflectiveOperationException {
        try {
            Object result = manager.getClass().getMethod(name).invoke(manager);
            return result == null ? "returned" : result;
        } catch (InvocationTargetException e) {
            if (e.getCause() instanceof SecurityException) {
                return null;
            }
            throw e;
        }
    }

    private static String verdict(int result) {
        return result == PackageManager.PERMISSION_GRANTED ? "GRANTED" : "DENIED";
    }
}
