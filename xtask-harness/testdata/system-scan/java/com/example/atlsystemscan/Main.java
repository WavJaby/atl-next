// SPDX-License-Identifier: AGPL-3.0-or-later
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
import dalvik.system.BaseDexClassLoader;
import java.io.File;
import java.io.FileDescriptor;
import java.io.FileInputStream;
import java.io.IOException;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;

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
            Log.i(TAG, "version " + getPackageManager().getPackageInfo(getPackageName(), 0).versionCode);
            // FLAG_UPDATED_SYSTEM_APP (ApplicationInfo.java:240; hidden API, absent from the fixture's android.jar)
            Log.i(TAG, "updated " + ((ai.flags & (1 << 7)) != 0));
            Log.i(TAG, marker());
            // where the class loader finds the APK's own library (null: the package got no primaryCpuAbi for it)
            Log.i(TAG, "library " + ((BaseDexClassLoader) getClassLoader()).findLibrary("atlscanprobe"));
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
        Log.i(TAG, platform());
        Log.i(TAG, "done");
        finish(); // Theme.NoDisplay requires it before onResume
    }

    /** A file in the app's data dir: "marker kept" when an earlier run on the same data root left it, else it is made ("marker new"). */
    private String marker() {
        File marker = new File(getFilesDir(), "marker");
        String was = marker.exists() ? "kept" : "new";
        try {
            marker.createNewFile();
        } catch (IOException e) {
            return "marker failed " + e;
        }
        return "marker " + was;
    }

    /**
     * Package `android` (framework-res) as PackageManager answers it, for xtask system-scan row `platform`: uid, FLAG_SYSTEM, sourceDir and the signer's full SHA-256.
     * PRIVILEGED is not read here: ApplicationInfo.privateFlags is hidden API, absent from the fixture's javac classpath; atl-services-types system_packages' unit test covers it.
     */
    private String platform() {
        try {
            PackageInfo pi = getPackageManager().getPackageInfo("android", PackageManager.GET_SIGNING_CERTIFICATES);
            ApplicationInfo ai = pi.applicationInfo;
            return "platform uid " + ai.uid
                + " system " + ((ai.flags & ApplicationInfo.FLAG_SYSTEM) != 0)
                + " source " + ai.sourceDir
                + " signer " + sha256Hex(pi.signingInfo.getApkContentsSigners()[0].toByteArray());
        } catch (Exception e) {
            return "platform lookup failed " + e;
        }
    }

    /** Lower-case hex SHA-256 of `der` (a certificate's DER bytes: the digest apksigner and openssl print). */
    private static String sha256Hex(byte[] der) throws NoSuchAlgorithmException {
        StringBuilder hex = new StringBuilder();
        for (byte b : MessageDigest.getInstance("SHA-256").digest(der)) {
            hex.append(String.format("%02x", b));
        }
        return hex.toString();
    }

    /** First 16 hex digits of SHA-256 over the first signing certificate PackageManager reports; "none" when it reports none. */
    private String signerDigest() {
        try {
            PackageInfo pi = getPackageManager().getPackageInfo(getPackageName(), PackageManager.GET_SIGNATURES);
            if (pi.signatures == null || pi.signatures.length == 0) {
                return "none";
            }
            return sha256Hex(pi.signatures[0].toByteArray()).substring(0, 16);
        } catch (Exception e) {
            return "error " + e;
        }
    }
}
