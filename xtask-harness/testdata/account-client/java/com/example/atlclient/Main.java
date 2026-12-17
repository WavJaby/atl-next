// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlclient;

import android.accounts.Account;
import android.accounts.AccountManager;
import android.accounts.AccountManagerFuture;
import android.accounts.OnAccountsUpdateListener;
import android.app.Activity;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.os.Binder;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;

import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * The account client (app.rs ACCOUNT_RESTART rows). Not the authenticator: launched, it sees the app's account only because the app made this package visible, is refused the managed
 * calls (SecurityException), registers for account changes and counts ACTION_VISIBLE_ACCOUNTS_CHANGED. Then it starts the app with `atl.phase=change` (the app makes this package
 * not visible: one change, so one broadcast) and the hidden copy (same APK, package com.example.atlhidden, never made visible), which only logs what it sees.
 * Lines (tag AtlAccountClient): `client byType=N secured=<getPassword>,<addAccountExplicitly> listener=ok`, `invalidate=<ok|exception class>`, `visible changed <n> byType=N`, `hidden byType=N`.
 */
public class Main extends Activity {
    private static final String TAG = "AtlAccountClient";
    private static final String PACKAGE = "com.example.atlclient";
    private static final String APP = "com.example.atltest";
    private static final String HIDDEN = "com.example.atlhidden";
    private static final String AUTH_TYPE = "org.atl.fixture.account";
    /** The app's non-custom authenticator type (G6c). */
    private static final String TOKENS_TYPE = "org.atl.fixture.tokens";
    /** The token the app stores for ACCOUNT_NAME in its first run (Main.INVALIDATE_TOKEN). */
    private static final String INVALIDATE_TOKEN = "atl-inv-token";
    private static final long WAIT_S = 20;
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
        // invalidateAuthToken is open to any caller (AOSP :2629 checks none): the app's token is gone by the next run, which peeks it as the authenticator
        String invalidate;
        try {
            am.invalidateAuthToken(AUTH_TYPE, INVALIDATE_TOKEN);
            invalidate = "ok";
        } catch (Exception e) {
            invalidate = e.getClass().getSimpleName();
        }
        Log.i(TAG, "invalidate=" + invalidate);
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
        new Thread(new Runnable() {
            @Override
            public void run() {
                Log.i(TAG, "tokens " + sessions(am));
                // the app's own-token rows (AccountTokens) start only now: its killed-authenticator row must not cut one of these sessions
                Intent tokens = new Intent();
                tokens.setClassName(APP, "com.example.atltest.AccountTokens");
                sendBroadcast(tokens);
            }
        }, "sessions").start();
    }

    /**
     * G6c's session rows (app.rs ACCOUNT_TOKENS), run off the main thread (AccountManagerFuture refuses it): `grant=` the KEY_INTENT component class of getAuthToken on the app's
     * non-custom account (no grant: AOSP's grant intent), `add=` the KEY_INTENT component of addAccount (the authenticator's own activity), `evil=` addAccount whose authenticator
     * names this package's activity (checkKeyIntent refuses it), `features=` the account names getAccountsByTypeAndFeatures returns for the feature, `none=` for another feature, `caller=` the identity the authenticator saw in addAccount's options, `options=` a Play-like options Bundle (nested Bundle, String[], binder) as the authenticator saw it.
     */
    private static String sessions(AccountManager am) {
        Account tok = new Account("tok", TOKENS_TYPE);
        String grant = intentOf(am.getAuthToken(tok, "fixture", null, false, null, null), true);
        String add = intentOf(am.addAccount(AUTH_TYPE, null, null, null, null, null, null), false);
        String evil = intentOf(am.addAccount(AUTH_TYPE, "atl.evil", null, null, null, null, null), false);
        String caller = callerOf(am.addAccount(AUTH_TYPE, null, null, null, null, null, null));
        String options = optionsOf(am.addAccount(AUTH_TYPE, null, null, playLikeOptions(), null, null, null));
        return "grant=" + grant + " add=" + add + " evil=" + evil + " caller=" + caller + " options=" + options
                + " features=" + names(am, "feature.a") + " none=" + names(am, "feature.b");
    }

    /** What a client like Play hands addAccount: plain entries, a nested Bundle holding a String[] and an int, a String[], and a binder. */
    private static Bundle playLikeOptions() {
        Bundle nested = new Bundle();
        nested.putStringArray("allowedDomains", new String[] { "a.example", "b.example" });
        nested.putInt("n", 7);
        Bundle options = new Bundle();
        options.putString("s", "v");
        options.putStringArray("sa", new String[] { "x", "y" });
        options.putBundle("nested", nested);
        options.putBinder("binder", new Binder());
        return options;
    }

    /**
     * What the authenticator saw of {@link #playLikeOptions}, against what AOSP hands it: the client's entries unchanged plus KEY_ANDROID_PACKAGE_NAME (AccountManager.addAccount :1957) and
     * KEY_CALLER_UID / KEY_CALLER_PID (addAccountAndLogMetrics :3522-3523). `ok`, or `got:<the authenticator's report>`, or the exception's class and message.
     */
    private static String optionsOf(AccountManagerFuture<Bundle> future) {
        final String expected = "keys=androidPackageName,binder,callerPid,callerUid,nested,s,sa;nested=a.example|b.example/7;binder=true;pkg=" + PACKAGE + ";sa=x|y;s=v";
        try {
            String seen = future.getResult(WAIT_S, TimeUnit.SECONDS).getString("seenOptions");
            return expected.equals(seen) ? "ok" : "got:" + seen;
        } catch (Exception e) {
            return e.getClass().getSimpleName() + ":" + e.getMessage();
        }
    }

    /** The identity the authenticator saw in addAccount's options (callerUid, callerPid) (uid against this process's own, pid present): `uid:true,pid:true`, or the exception's class and message. */
    private static String callerOf(AccountManagerFuture<Bundle> future) {
        try {
            Bundle result = future.getResult(WAIT_S, TimeUnit.SECONDS);
            return "uid:" + (result.getInt("seenCallerUid", -1) == Process.myUid()) + ",pid:"
                    + (result.getInt("seenCallerPid", -1) > 0);
        } catch (Exception e) {
            return e.getClass().getSimpleName() + ":" + e.getMessage();
        }
    }

    /** The result's KEY_INTENT component (its class only, or package/class), or the exception's class and message. */
    private static String intentOf(AccountManagerFuture<Bundle> future, boolean classOnly) {
        try {
            Intent intent = future.getResult(WAIT_S, TimeUnit.SECONDS).getParcelable(AccountManager.KEY_INTENT, Intent.class);
            if (intent == null || intent.getComponent() == null) {
                return "null";
            }
            return classOnly ? intent.getComponent().getClassName() : intent.getComponent().flattenToString();
        } catch (Exception e) {
            return e.getClass().getSimpleName() + ":" + e.getMessage();
        }
    }

    /** getAccountsByTypeAndFeatures of the non-custom type for one feature: the names, comma-joined; or the exception's class. */
    private static String names(AccountManager am, String feature) {
        try {
            Account[] found = am.getAccountsByTypeAndFeatures(TOKENS_TYPE, new String[] { feature }, null, null)
                    .getResult(WAIT_S, TimeUnit.SECONDS);
            StringBuilder out = new StringBuilder();
            for (Account a : found) {
                out.append(out.length() == 0 ? "" : ",").append(a.name);
            }
            return out.toString();
        } catch (Exception e) {
            return e.getClass().getSimpleName();
        }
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
