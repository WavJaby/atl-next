// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atllineage;

import android.accounts.Account;
import android.accounts.AccountManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.Bundle;
import android.util.Log;

/**
 * One step of the chain, in the package it is addressed to; it sends the next one, so no query runs before every account exists.
 * ADD: adds this package's own account (type = package name) with user data `k` = `v`. QUERY: logs `sees <package>=<getAccountsByType size>/<getUserData, or the exception's class> ...` over the four
 * packages; the last one logs `done`.
 */
public class Step extends BroadcastReceiver {
    private static final String TAG = "AtlLineage";
    private static final String BASE = "com.example.atllineage.";
    private static final String[] PACKAGES = { "old", "rotated", "noauth", "other" };
    static final String ADD = "add";
    static final String QUERY = "query";
    private static final String NAME = "fixture";

    static void send(Context context, String phase, int index) {
        Intent next = new Intent();
        next.setClassName(BASE + PACKAGES[index], "com.example.atllineage.Step");
        next.putExtra("phase", phase);
        next.putExtra("index", index);
        context.sendBroadcast(next);
    }

    @Override
    public void onReceive(Context context, Intent intent) {
        AccountManager am = (AccountManager) context.getSystemService(Context.ACCOUNT_SERVICE);
        String phase = intent.getStringExtra("phase");
        int index = intent.getIntExtra("index", 0);
        if (ADD.equals(phase)) {
            Bundle data = new Bundle();
            data.putString("k", "v");
            Log.i(TAG, "added " + am.addAccountExplicitly(new Account(NAME, context.getPackageName()), null, data));
        } else {
            StringBuilder seen = new StringBuilder("sees");
            for (String p : PACKAGES) {
                seen.append(' ').append(p).append('=').append(am.getAccountsByType(BASE + p).length).append('/').append(userData(am, BASE + p));
            }
            Log.i(TAG, seen.toString());
        }
        if (index + 1 < PACKAGES.length) {
            send(context, phase, index + 1);
        } else if (ADD.equals(phase)) {
            send(context, QUERY, 0);
        } else {
            Log.i(TAG, "done");
        }
    }

    private static String userData(AccountManager am, String type) {
        try {
            return am.getUserData(new Account(NAME, type), "k");
        } catch (SecurityException e) {
            return "SecurityException";
        }
    }
}
