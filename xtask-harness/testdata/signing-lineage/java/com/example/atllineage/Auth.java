// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atllineage;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;

/** Declares this package's authenticator type; no row binds it. */
public class Auth extends Service {
    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
