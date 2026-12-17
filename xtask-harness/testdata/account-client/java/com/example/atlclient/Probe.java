// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlclient;

import android.accounts.AccountManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * The account client's probe (app.rs ACCOUNT_RESTART rows): an explicit broadcast from the client makes this package query the accounts it may see and log
 * `hidden byType=<n>` (tag AtlAccountClient). In the hidden copy (package com.example.atlhidden, never made visible) that is the row.
 */
public class Probe extends BroadcastReceiver {
    private static final String AUTH_TYPE = "org.atl.fixture.account";

    @Override
    public void onReceive(Context context, Intent intent) {
        AccountManager am = (AccountManager) context.getSystemService(Context.ACCOUNT_SERVICE);
        Log.i("AtlAccountClient", "hidden byType=" + am.getAccountsByType(AUTH_TYPE).length);
    }
}
