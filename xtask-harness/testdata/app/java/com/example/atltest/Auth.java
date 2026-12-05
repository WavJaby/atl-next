// SPDX-License-Identifier: MIT
package com.example.atltest;

import android.accounts.AbstractAccountAuthenticator;
import android.accounts.Account;
import android.accounts.AccountAuthenticatorResponse;
import android.accounts.NetworkErrorException;
import android.app.Service;
import android.content.Intent;
import android.os.Bundle;
import android.os.IBinder;

/**
 * The G6a authenticator fixture: the service with the android.accounts.AccountAuthenticator action and its meta-data (res/xml/authenticator.xml, type org.atl.fixture.account).
 * Sessions answer null: getAuthToken, addAccount and the rest belong to G6c. {@link Malformed} carries the action with no meta-data, which AOSP skips.
 */
public class Auth extends Service {
    private AbstractAccountAuthenticator authenticator;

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
                return null;
            }

            @Override
            public Bundle confirmCredentials(AccountAuthenticatorResponse response, Account account, Bundle options)
                    throws NetworkErrorException {
                return null;
            }

            @Override
            public Bundle getAuthToken(AccountAuthenticatorResponse response, Account account, String authTokenType,
                    Bundle options) throws NetworkErrorException {
                return null;
            }

            @Override
            public String getAuthTokenLabel(String authTokenType) {
                return null;
            }

            @Override
            public Bundle updateCredentials(AccountAuthenticatorResponse response, Account account, String authTokenType,
                    Bundle options) throws NetworkErrorException {
                return null;
            }

            @Override
            public Bundle hasFeatures(AccountAuthenticatorResponse response, Account account, String[] features)
                    throws NetworkErrorException {
                return null;
            }
        };
    }

    @Override
    public IBinder onBind(Intent intent) {
        return authenticator.getIBinder();
    }

    /** The malformed control: the authenticator action, no `android.accounts.AccountAuthenticator` meta-data. */
    public static class Malformed extends Service {
        @Override
        public IBinder onBind(Intent intent) {
            return null;
        }
    }
}
