// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atllineage;

import android.app.Activity;
import android.os.Bundle;

/** Starts the chain of {@link Step}: every package adds its account, then every package logs what it sees. */
public class Main extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Step.send(this, Step.ADD, 0);
        finish();
    }
}
