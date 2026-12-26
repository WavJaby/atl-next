// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsessiontarget;

import android.app.Activity;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.InstallSourceInfo;
import android.os.Bundle;
import android.util.Log;

import java.io.File;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.security.MessageDigest;
import java.util.Arrays;

public class Main extends Activity {
    private static String sha256(String path) throws Exception {
        StringBuilder hex = new StringBuilder();
        for (byte b : MessageDigest.getInstance("SHA-256").digest(Files.readAllBytes(Paths.get(path)))) {
            hex.append(String.format("%02x", b));
        }
        return hex.toString();
    }

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        File code = new File(getApplicationInfo().sourceDir).getParentFile();
        String[] splits = getApplicationInfo().splitNames.clone();
        Arrays.sort(splits);
        Log.i("AtlSessionTarget", "started splits=" + Arrays.toString(splits));
        // the code of the split a MODE_INHERIT_EXISTING session added (testdata/session-split-more), and the installed files' hashes (the harness hashes the store's assets)
        try {
            ApplicationInfo info = getApplicationInfo();
            String more = null;
            for (int i = 0; i < info.splitNames.length; i++) {
                if (info.splitNames[i].equals("more")) {
                    more = info.splitSourceDirs[i];
                }
            }
            Log.i("AtlSessionTarget", "files base=" + sha256(info.sourceDir) + " split=" + sha256(more));
        } catch (Exception e) {
            Log.e("AtlSessionTarget", "files failed", e);
        }
        try {
            ClassLoader loader = createContextForSplit("more").getClassLoader();
            Log.i("AtlSessionTarget", "split code=" + loader.loadClass("com.example.atlsessiontarget.more.Marker").getMethod("value").invoke(null));
        } catch (Exception e) {
            Log.e("AtlSessionTarget", "split code failed", e);
        }
        // what the installer's session added beside the APKs (a SHA-256 digests file is 4 + 4 + 32 bytes)
        Log.i("AtlSessionTarget", "digests=" + new File(code, "base.digests").length() + "," + new File(code, "split_extra.digests").length()
                + " metadata=" + new File(code, "app.metadata").isFile());
        // who installed it, as a store's app asks at its start; the manifest has no <queries>: an app sees its installer
        try {
            InstallSourceInfo source = getPackageManager().getInstallSourceInfo(getPackageName());
            Log.i("AtlSessionTarget", "installer=" + getPackageManager().getInstallerPackageName(getPackageName())
                    + " installing=" + source.getInstallingPackageName() + " initiating=" + source.getInitiatingPackageName()
                    + " signers=" + source.getInitiatingPackageSigningInfo().getApkContentsSigners().length);
        } catch (Exception e) {
            Log.e("AtlSessionTarget", "install source failed", e);
        }
        // the store's updates run with it on screen; `am start` cannot start a second activity of a running app
        startActivity(new Intent().setClassName("com.example.atlsessioninstaller", "com.example.atlsessioninstaller.Update")
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        finish();
    }
}
