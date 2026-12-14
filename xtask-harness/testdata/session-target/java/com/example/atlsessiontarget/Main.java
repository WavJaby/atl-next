// SPDX-License-Identifier: MIT
package com.example.atlsessiontarget;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.util.Log;

import java.io.File;
import java.util.Arrays;

public class Main extends Activity {
    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        File code = new File(getApplicationInfo().sourceDir).getParentFile();
        Log.i("AtlSessionTarget", "started splits=" + Arrays.toString(getApplicationInfo().splitNames));
        // what the installer's session added beside the APKs (a SHA-256 digests file is 4 + 4 + 32 bytes)
        Log.i("AtlSessionTarget", "digests=" + new File(code, "base.digests").length() + "," + new File(code, "split_extra.digests").length()
                + " metadata=" + new File(code, "app.metadata").isFile());
        // the store's updates run with it on screen; `am start` cannot start a second activity of a running app
        startActivity(new Intent().setClassName("com.example.atlsessioninstaller", "com.example.atlsessioninstaller.Update")
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        finish();
    }
}
