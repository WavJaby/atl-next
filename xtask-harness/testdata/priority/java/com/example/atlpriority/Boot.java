// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpriority;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;

/** `xtask test priority --born-background`: starts {@link Born}, stays in front meanwhile, so Born may start an activity. */
public class Boot extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        startService(new Intent(this, Born.class));
    }
}
