// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Service;
import android.content.Intent;
import android.net.ConnectivityManager;
import android.os.Binder;
import android.os.IBinder;
import android.os.Parcel;
import android.os.Process;

/** A process of its own that holds network callbacks until it is killed, still holding them. */
public class NetHolder extends Service {
    /** Registers as many default network callbacks as the data's int asks; replies how many were accepted. */
    static final int REGISTER = IBinder.FIRST_CALL_TRANSACTION;
    /** Kills this process. */
    static final int DIE = IBinder.FIRST_CALL_TRANSACTION + 1;

    public static class First extends NetHolder {}

    public static class Second extends NetHolder {}

    @Override
    public IBinder onBind(Intent intent) {
        return new Binder() {
            @Override
            protected boolean onTransact(int code, Parcel data, Parcel reply, int flags) throws android.os.RemoteException {
                if (code == DIE) {
                    Process.killProcess(Process.myPid());
                    return true;
                }
                if (code != REGISTER) {
                    return super.onTransact(code, data, reply, flags);
                }
                ConnectivityManager cm = getSystemService(ConnectivityManager.class);
                int wanted = data.readInt();
                int accepted = 0;
                try {
                    while (accepted < wanted) {
                        cm.registerDefaultNetworkCallback(new ConnectivityManager.NetworkCallback());
                        accepted++;
                    }
                } catch (RuntimeException e) {
                    android.util.Log.i("AtlTest", "netholder: refused after " + accepted + ": " + e);
                }
                reply.writeInt(accepted);
                return true;
            }
        };
    }
}
