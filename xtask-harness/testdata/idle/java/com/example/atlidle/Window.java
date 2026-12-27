// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlidle;

import android.app.Activity;
import android.os.Bundle;
import android.view.View;

/** A window that stays until it is closed. */
public class Window extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        View view = new View(this);
        view.setBackgroundColor(0xff336699);
        setContentView(view);
    }
}
