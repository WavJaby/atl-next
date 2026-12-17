// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.accounts.AbstractAccountAuthenticator;
import android.accounts.Account;
import android.accounts.AccountAuthenticatorResponse;
import android.accounts.AccountManager;
import android.accounts.NetworkErrorException;
import android.app.Service;
import android.content.Intent;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Process;

/**
 * The authenticator fixture. Auth answers G6a's type org.atl.fixture.account (res/xml/authenticator.xml, customTokens=true); {@link Tokens} answers org.atl.fixture.tokens
 * (res/xml/authenticator_tokens.xml, customTokens=false) in its own process `:auth`, so the killed-authenticator row ends only that process. Tokens and accounts are synthetic (M80).
 * - getAuthToken: KEY_AUTHTOKEN `<prefix><n>`, n counting the calls in this process (c for Auth, t for Tokens; each in its own process): a token the service stored comes back unchanged,
 *   a fresh call does not.
 * - getAuthTokenLabel: a fixed label (the grant path asks only for it).
 * - addAccount: KEY_INTENT naming this app's Main; with token type {@link #EVIL} the client fixture's Main instead (another signer: checkKeyIntent's control).
 * - hasFeatures: true when the account is {@link #FEATURE_ACCOUNT} and every feature is {@link #FEATURE}; account {@link #KILL} kills this process mid-session.
 * {@link Malformed} carries the action with no meta-data, which AOSP skips.
 */
public class Auth extends Service {
    static final String EVIL = "atl.evil";
    static final String KILL = "atl.kill";
    static final String FEATURE = "feature.a";
    static final String FEATURE_ACCOUNT = "tok";
    private AbstractAccountAuthenticator authenticator;
    /** Per process, not per instance: every session unbinds at its end, so the next one gets a new Service instance (AccountManagerService.Session.close -> unbindService). */
    private static int tokens;

    /** The token prefix of this service. */
    protected String prefix() {
        return "c";
    }

    @Override
    public void onCreate() {
        super.onCreate();
        authenticator = new AbstractAccountAuthenticator(this) {
            @Override
            public Bundle editProperties(AccountAuthenticatorResponse response, String accountType) {
                return null;
            }

            @Override
            public Bundle addAccount(AccountAuthenticatorResponse response, String accountType, String authTokenType,
                    String[] requiredFeatures, Bundle options) throws NetworkErrorException {
                Intent intent = new Intent();
                if (EVIL.equals(authTokenType)) {
                    intent.setClassName("com.example.atlclient", "com.example.atlclient.Main");
                } else {
                    intent.setClassName(getPackageName(), "com.example.atltest.Main");
                }
                Bundle result = new Bundle();
                result.putParcelable(AccountManager.KEY_INTENT, intent);
                // the identity the service put into the options (addAccountAndLogMetrics :3522-3523), handed back for the client to compare
                result.putInt("seenCallerUid", options.getInt(AccountManager.KEY_CALLER_UID, -1));
                result.putInt("seenCallerPid", options.getInt(AccountManager.KEY_CALLER_PID, -1));
                result.putString("seenOptions", describe(options));
                return result;
            }

            @Override
            public Bundle confirmCredentials(AccountAuthenticatorResponse response, Account account, Bundle options)
                    throws NetworkErrorException {
                return null;
            }

            @Override
            public Bundle getAuthToken(AccountAuthenticatorResponse response, Account account, String authTokenType,
                    Bundle options) throws NetworkErrorException {
                Bundle result = new Bundle();
                result.putString(AccountManager.KEY_ACCOUNT_NAME, account.name);
                result.putString(AccountManager.KEY_ACCOUNT_TYPE, account.type);
                result.putString(AccountManager.KEY_AUTHTOKEN, prefix() + (++tokens));
                return result;
            }

            @Override
            public String getAuthTokenLabel(String authTokenType) {
                return "ATL fixture token";
            }

            @Override
            public Bundle updateCredentials(AccountAuthenticatorResponse response, Account account, String authTokenType,
                    Bundle options) throws NetworkErrorException {
                return null;
            }

            @Override
            public Bundle hasFeatures(AccountAuthenticatorResponse response, Account account, String[] features)
                    throws NetworkErrorException {
                if (KILL.equals(account.name)) {
                    Process.killProcess(Process.myPid());
                }
                boolean has = FEATURE_ACCOUNT.equals(account.name);
                for (String f : features) {
                    has &= FEATURE.equals(f);
                }
                Bundle result = new Bundle();
                result.putBoolean(AccountManager.KEY_BOOLEAN_RESULT, has);
                return result;
            }
        };
    }

    /**
     * What the authenticator sees of addAccount's options, by the Bundle API only: the sorted key set, the nested Bundle's own entries (a Bundle and a String[] inside it), whether the binder
     * entry is an IBinder, the client's package and two plain entries. `nested=null` when the nested Bundle did not arrive (a null Bundle is what a reader of it would trip on).
     */
    private static String describe(Bundle options) {
        Bundle nested = options.getBundle("nested");
        String[] domains = nested == null ? null : nested.getStringArray("allowedDomains");
        return "keys=" + String.join(",", new java.util.TreeSet<>(options.keySet()))
                + ";nested=" + (nested == null ? "null" : String.join("|", domains == null ? new String[] { "null" } : domains) + "/" + nested.getInt("n", -1))
                + ";binder=" + (options.get("binder") instanceof IBinder)
                + ";pkg=" + options.getString(AccountManager.KEY_ANDROID_PACKAGE_NAME)
                + ";sa=" + String.join("|", options.getStringArray("sa") == null ? new String[] { "null" } : options.getStringArray("sa"))
                + ";s=" + options.getString("s");
    }

    @Override
    public IBinder onBind(Intent intent) {
        return authenticator.getIBinder();
    }

    /** The non-custom type's authenticator (org.atl.fixture.tokens), in process `:auth`. */
    public static class Tokens extends Auth {
        @Override
        protected String prefix() {
            return "t";
        }
    }

    /** The malformed control: the authenticator action, no `android.accounts.AccountAuthenticator` meta-data. */
    public static class Malformed extends Service {
        @Override
        public IBinder onBind(Intent intent) {
            return null;
        }
    }
}
