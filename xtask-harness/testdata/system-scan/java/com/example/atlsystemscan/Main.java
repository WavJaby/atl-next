// SPDX-License-Identifier: MIT
package com.example.atlsystemscan;

import android.app.Activity;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.util.Log;
import java.io.FileDescriptor;
import java.io.FileInputStream;
import java.io.IOException;
import java.security.MessageDigest;

/** `xtask test system-scan` (xtask-harness/src/system_scan.rs reads the AtlSystemScan lines): its own ApplicationInfo through PackageManager, a read of its sourceDir, and a write there. */
public class Main extends Activity {
    private static final String TAG = "AtlSystemScan";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Log.i(TAG, "main create");
        try {
            ApplicationInfo ai = getPackageManager().getPackageInfo(getPackageName(), 0).applicationInfo;
            Log.i(TAG, "system " + ((ai.flags & ApplicationInfo.FLAG_SYSTEM) != 0) + " source " + ai.sourceDir);
            // probes (plan play-g8): does the installed persistent flag and the signer reach the app
            Log.i(TAG, "persistent " + ((ai.flags & ApplicationInfo.FLAG_PERSISTENT) != 0));
            Log.i(TAG, "signer " + signerDigest());
            try (FileInputStream in = new FileInputStream(ai.sourceDir)) {
                byte[] magic = new byte[2];
                int n = in.read(magic);
                Log.i(TAG, "read " + (n == 2 && magic[0] == 'P' && magic[1] == 'K' ? "zip" : "other " + n));
            } catch (IOException e) {
                Log.i(TAG, "read failed " + e);
            }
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
        Log.i(TAG, "done");
        finish(); // Theme.NoDisplay requires it before onResume
    }

    /** First 16 hex digits of SHA-256 over the first signing certificate PackageManager reports; "none" when it reports none. */
    private String signerDigest() {
        try {
            PackageInfo pi = getPackageManager().getPackageInfo(getPackageName(), PackageManager.GET_SIGNATURES);
            if (pi.signatures == null || pi.signatures.length == 0) {
                return "none";
            }
            StringBuilder hex = new StringBuilder();
            for (byte b : MessageDigest.getInstance("SHA-256").digest(pi.signatures[0].toByteArray())) {
                hex.append(String.format("%02x", b));
            }
            return hex.substring(0, 16);
        } catch (Exception e) {
            return "error " + e;
        }
    }
}
