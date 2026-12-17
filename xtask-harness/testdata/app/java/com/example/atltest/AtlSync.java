// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.accounts.Account;
import android.app.Service;
import android.content.AbstractThreadedSyncAdapter;
import android.content.ContentProviderClient;
import android.content.Intent;
import android.content.SyncResult;
import android.os.Bundle;
import android.os.IBinder;
import android.util.Log;

/**
 * The fixture's sync adapter (res/xml/syncadapter.xml: authority org.atl.fixture.sync, account type org.atl.fixture.account), what Main.sync's requests name. The services keep no SyncManager,
 * so a request never starts it; it is declared so the requests are well-formed as AOSP's SyncManager would see them.
 */
public class AtlSync extends Service {
    private static final Object LOCK = new Object();
    private static AbstractThreadedSyncAdapter adapter;

    @Override
    public void onCreate() {
        synchronized (LOCK) {
            if (adapter == null) {
                adapter = new AbstractThreadedSyncAdapter(getApplicationContext(), true) {
                    @Override
                    public void onPerformSync(Account account, Bundle extras, String authority, ContentProviderClient provider, SyncResult result) {
                        Log.i("AtlTest", "sync: adapter ran for " + authority);
                    }
                };
            }
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return adapter.getSyncAdapterBinder();
    }
}
