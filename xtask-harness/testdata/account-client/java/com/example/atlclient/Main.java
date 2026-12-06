// SPDX-License-Identifier: MIT
package com.example.atlclient;

import android.accounts.Account;
import android.accounts.AccountManager;
import android.accounts.OnAccountsUpdateListener;
import android.app.Activity;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.os.Bundle;
import android.util.Log;

import java.util.concurrent.atomic.AtomicInteger;

/**
 * The account client (app.rs ACCOUNT_RESTART rows). Not the authenticator: launched, it sees the app's account only because the app made this package visible, is refused the managed
 * calls (SecurityException), registers for account changes and counts ACTION_VISIBLE_ACCOUNTS_CHANGED. Then it starts the app with `atl.phase=change` (the app makes this package
 * not visible: one change, so one broadcast) and the hidden copy (same APK, package com.example.atlhidden, never made visible), which only logs what it sees.
 * Lines (tag AtlAccountClient): `client byType=N secured=<getPassword>,<addAccountExplicitly> listener=ok`, `visible changed <n> byType=N`, `hidden byType=N`.
 */
public class Main extends Activity {
    private static final String TAG = "AtlAccountClient";
    private static final String APP = "com.example.atltest";
    private static final String HIDDEN = "com.example.atlhidden";
    private static final String AUTH_TYPE = "org.atl.fixture.account";
    private static final String ACCOUNT_NAME = "atl";
    /** @hide in AccountManager (AccountManager.java:487), so the literal. */
    private static final String ACTION_VISIBLE = "android.accounts.action.VISIBLE_ACCOUNTS_CHANGED";
    private static final String EXTRA_PHASE = "atl.phase";
    private final AtomicInteger changes = new AtomicInteger();

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(TAG, "start " + getPackageName());
        final AccountManager am = (AccountManager) getSystemService(ACCOUNT_SERVICE);
        if (am == null) {
            Log.i(TAG, "absent");
            finish();
            return;
        }
        if (HIDDEN.equals(getPackageName())) {
            Log.i(TAG, "hidden byType=" + am.getAccountsByType(AUTH_TYPE).length);
            finish();
            return;
        }
        String secured = refusal(new Account(ACCOUNT_NAME, AUTH_TYPE), am, true) + "," + refusal(new Account("other", AUTH_TYPE), am, false);
        Log.i(TAG, "client byType=" + am.getAccountsByType(AUTH_TYPE).length + " secured=" + secured);
        am.addOnAccountsUpdatedListener(new OnAccountsUpdateListener() {
            @Override
            public void onAccountsUpdated(Account[] accounts) {
            }
        }, null, false, new String[] { AUTH_TYPE });
        Log.i(TAG, "client listener=ok");
        registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                if (ACTION_VISIBLE.equals(intent.getAction())) {
                    Log.i(TAG, "visible changed " + changes.incrementAndGet() + " byType=" + am.getAccountsByType(AUTH_TYPE).length);
                }
            }
        }, new IntentFilter(ACTION_VISIBLE), Context.RECEIVER_NOT_EXPORTED);
        // explicit broadcasts, not activity starts: a cross-app start ran the launched activity inside this process and crashed it
        Intent change = new Intent();
        change.setClassName(APP, "com.example.atltest.AccountChange");
        change.putExtra(EXTRA_PHASE, "change");
        sendBroadcast(change);
        Intent probe = new Intent();
        probe.setClassName(HIDDEN, "com.example.atlclient.Probe");
        sendBroadcast(probe);
    }

    /** `getPassword` (read) or `addAccountExplicitly` (write) of a managed type: AOSP throws SecurityException for this caller. */
    private static String refusal(Account account, AccountManager am, boolean read) {
        try {
            if (read) {
                am.getPassword(account);
            } else {
                am.addAccountExplicitly(account, null, null);
            }
            return "ok";
        } catch (SecurityException e) {
            return "SecurityException";
        }
    }
}
