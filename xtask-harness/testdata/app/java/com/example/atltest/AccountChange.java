// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.accounts.Account;
import android.accounts.AccountManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * The visibility change of the account rows (app.rs ACCOUNT_CHANGE): the account client sends it explicitly with `atl.phase=change`; the app, as the managing authenticator,
 * makes the client's package not visible, so the client's listener gets ACTION_VISIBLE_ACCOUNTS_CHANGED. Logs `AtlTest: account: change visibility=<result>`.
 */
public class AccountChange extends BroadcastReceiver {
    private static final String AUTH_TYPE = "org.atl.fixture.account";
    private static final String ACCOUNT_NAME = "atl";
    private static final String CLIENT_PACKAGE = "com.example.atlclient";

    @Override
    public void onReceive(Context context, Intent intent) {
        if (!"change".equals(intent.getStringExtra("atl.phase"))) {
            return;
        }
        AccountManager am = (AccountManager) context.getSystemService(Context.ACCOUNT_SERVICE);
        boolean changed = am.setAccountVisibility(new Account(ACCOUNT_NAME, AUTH_TYPE), CLIENT_PACKAGE,
                AccountManager.VISIBILITY_NOT_VISIBLE);
        Log.i("AtlTest", "account: change visibility=" + changed);
    }
}
