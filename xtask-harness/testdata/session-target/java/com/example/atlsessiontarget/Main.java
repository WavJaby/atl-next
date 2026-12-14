// SPDX-License-Identifier: MIT
package com.example.atlsessiontarget;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;

import java.util.Arrays;

public class Main extends Activity {
    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        Log.i("AtlSessionTarget", "started splits=" + Arrays.toString(getApplicationInfo().splitNames));
        finish();
    }
}
