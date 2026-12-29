// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atldexopt;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;
import java.io.BufferedReader;
import java.io.File;
import java.io.FileReader;
import java.io.IOException;
import java.util.TreeSet;

/**
 * `xtask test dexopt` (xtask-harness/src/dexopt_gate.rs reads the AtlDexopt line): whether an `oat/` lies beside this app's APK, and which files of it ART mapped.
 */
public class Main extends Activity {
    private static final String TAG = "AtlDexopt";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        File oat = new File(new File(getApplicationInfo().sourceDir).getParentFile(), "oat");
        TreeSet<String> mapped = new TreeSet<>();
        try (BufferedReader maps = new BufferedReader(new FileReader("/proc/self/maps"))) {
            for (String line = maps.readLine(); line != null; line = maps.readLine()) {
                int at = line.indexOf(oat.getPath() + "/");
                if (at >= 0) {
                    mapped.add(line.substring(line.lastIndexOf('/') + 1));
                }
            }
        } catch (IOException e) {
            Log.e(TAG, "maps", e);
        }
        Log.i(TAG, "oat=" + oat.exists() + " mapped=" + String.join(",", mapped));
        finish();
    }
}
