// SPDX-License-Identifier: MIT
package com.example.atlsessioninstaller;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.Checksum;
import android.content.pm.PackageInstaller;
import android.os.Bundle;
import android.os.PersistableBundle;
import android.util.Log;

import java.io.InputStream;
import java.io.OutputStream;
import java.util.Arrays;
import java.util.List;

/** A store: installs the APKs of its assets through a PackageInstaller session. */
public class Main extends Activity {
    private static final String TAG = "AtlSession";
    private static final String TARGET = "com.example.atlsessiontarget";
    private static final String STATUS = "com.example.atlsessioninstaller.STATUS";

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        IntentFilter added = new IntentFilter(Intent.ACTION_PACKAGE_ADDED);
        added.addDataScheme("package");
        getApplicationContext().registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                Log.i(TAG, "added " + intent.getData().getSchemeSpecificPart());
            }
        }, added);
        getApplicationContext().registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                status(intent);
            }
        }, new IntentFilter(STATUS), Context.RECEIVER_NOT_EXPORTED);
        try {
            abandoned();
            install();
        } catch (Exception e) {
            Log.e(TAG, "failed", e);
        }
    }

    private PackageInstaller installer() {
        return getPackageManager().getPackageInstaller();
    }

    private int create() throws Exception {
        PackageInstaller.SessionParams params =
                new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(TARGET);
        return installer().createSession(params);
    }

    private void write(PackageInstaller.Session session, String name, String asset) throws Exception {
        try (InputStream in = getAssets().open(asset);
                OutputStream out = session.openWrite(name, 0, -1)) {
            byte[] buffer = new byte[65536];
            for (int n = in.read(buffer); n > 0; n = in.read(buffer)) {
                out.write(buffer, 0, n);
            }
            session.fsync(out);
        }
    }

    private static List<Checksum> checksums() {
        return List.of(new Checksum(Checksum.TYPE_WHOLE_SHA256, new byte[32]));
    }

    private void abandoned() throws Exception {
        int id = create();
        try (PackageInstaller.Session session = installer().openSession(id)) {
            write(session, "base", "base.apk");
            session.abandon();
        }
        Log.i(TAG, "abandoned info=" + installer().getSessionInfo(id));
    }

    private void install() throws Exception {
        int id = create();
        try (PackageInstaller.Session session = installer().openSession(id)) {
            // a name without .apk, as stores write them
            write(session, "base", "base.apk");
            write(session, "split_extra.apk", "split.apk");
            String[] names = session.getNames();
            Arrays.sort(names);
            Log.i(TAG, "names " + Arrays.toString(names));
            // a store's order: checksums, app metadata, the data loader query, commit
            session.setChecksums("base", checksums(), null);
            session.setChecksums("split_extra.apk", checksums(), null);
            PersistableBundle metadata = new PersistableBundle();
            metadata.putString("atl", "session");
            session.setAppMetadata(metadata);
            // @SystemApi: not in android.jar
            Log.i(TAG, "loader=" + PackageInstaller.Session.class.getMethod("getDataLoaderParams").invoke(session));
            Intent intent = new Intent(STATUS).setPackage(getPackageName());
            PendingIntent status = PendingIntent.getBroadcast(
                    getApplicationContext(), id, intent, PendingIntent.FLAG_MUTABLE);
            session.commit(status.getIntentSender());
        }
    }

    private void status(Intent intent) {
        int status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, -1);
        Log.i(TAG, "status=" + status
                + " package=" + intent.getStringExtra(PackageInstaller.EXTRA_PACKAGE_NAME)
                + " message=" + intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE));
    }
}
