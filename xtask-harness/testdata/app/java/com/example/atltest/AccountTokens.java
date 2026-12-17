// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.accounts.Account;
import android.accounts.AccountManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.Bundle;
import android.util.Log;

import java.util.concurrent.TimeUnit;

/**
 * G6c's own-token rows (app.rs ACCOUNT_TOKENS): the account client sends it explicitly once its session rows are done. The app is the managing authenticator, so its getAuthToken
 * is granted. On a worker thread (AccountManagerFuture refuses the main thread):
 * - own / again / peek: getAuthToken twice on {@link Auth#FEATURE_ACCOUNT} of the non-custom type, then peekAuthToken: the first answer is stored, so all three are the same token.
 * - custom / customPeek: the same on G6a's customTokens type: each call asks the authenticator, nothing is stored.
 * - killed: hasFeatures on account {@link Auth#KILL}, whose authenticator process dies mid-session: an error, not a hang (the wait is bounded).
 * Logs `AtlTest: account: tokens own=<t> again=<t> peek=<t> custom=<t>,<t> customPeek=<t> killed=<exception class>:<message>`.
 */
public class AccountTokens extends BroadcastReceiver {
    private static final String TOKENS_TYPE = "org.atl.fixture.tokens";
    private static final String AUTH_TYPE = "org.atl.fixture.account";
    private static final String TOKEN_TYPE = "fixture";
    private static final long WAIT_S = 20;

    @Override
    public void onReceive(Context context, Intent intent) {
        final AccountManager am = (AccountManager) context.getSystemService(Context.ACCOUNT_SERVICE);
        final PendingResult pending = goAsync();
        new Thread(new Runnable() {
            @Override
            public void run() {
                try {
                    Account tok = new Account(Auth.FEATURE_ACCOUNT, TOKENS_TYPE);
                    Account custom = new Account("atl", AUTH_TYPE);
                    String line = "own=" + token(am, tok) + " again=" + token(am, tok) + " peek=" + am.peekAuthToken(tok, TOKEN_TYPE)
                            + " custom=" + token(am, custom) + "," + token(am, custom) + " customPeek=" + am.peekAuthToken(custom, TOKEN_TYPE)
                            + " killed=" + killed(am);
                    Log.i("AtlTest", "account: tokens " + line);
                } finally {
                    pending.finish();
                }
            }
        }, "AccountTokens").start();
    }

    /** getAuthToken's KEY_AUTHTOKEN, or the exception's class name. */
    private static String token(AccountManager am, Account account) {
        try {
            Bundle b = am.getAuthToken(account, TOKEN_TYPE, null, false, null, null).getResult(WAIT_S, TimeUnit.SECONDS);
            return b.getString(AccountManager.KEY_AUTHTOKEN);
        } catch (Exception e) {
            return e.getClass().getSimpleName();
        }
    }

    private static String killed(AccountManager am) {
        try {
            boolean has = am.hasFeatures(new Account(Auth.KILL, TOKENS_TYPE), new String[] { Auth.FEATURE }, null, null)
                    .getResult(WAIT_S, TimeUnit.SECONDS);
            return "none(" + has + ")";
        } catch (Exception e) {
            return e.getClass().getSimpleName() + ":" + e.getMessage();
        }
    }
}
