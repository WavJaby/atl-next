// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsessioninstaller;

import android.app.Activity;
import android.app.PendingIntent;
import android.app.usage.StorageStats;
import android.app.usage.StorageStatsManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ApplicationInfo;
import android.content.pm.Checksum;
import android.content.pm.PackageInstaller;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.os.PersistableBundle;
import android.os.Process;
import android.os.storage.StorageManager;
import android.util.Log;

import java.io.File;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.Arrays;
import java.util.List;

/** A store: installs the APKs of its assets through a PackageInstaller session. Version 2 (what {@link Update} installs over it) only says what it runs as. */
public class Main extends Activity {
    static final String TAG = "AtlSession";
    static final String TARGET = "com.example.atlsessiontarget";
    private static final String STATUS = "com.example.atlsessioninstaller.STATUS";
    private static final String INHERIT_STATUS = "com.example.atlsessioninstaller.INHERIT_STATUS";

    /** The inherit session, kept open past its commit: a store abandons it after the install finished. */
    private PackageInstaller.Session inheriting;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        if (version() == 2) {
            ApplicationInfo info = getApplicationInfo();
            Log.i(TAG, "updated version=2 system=" + ((info.flags & ApplicationInfo.FLAG_SYSTEM) != 0)
                    + " updatedSystem=" + ((info.flags & ApplicationInfo.FLAG_UPDATED_SYSTEM_APP) != 0)
                    + " code=" + info.sourceDir);
            try {
                // an updated system app's /data code is counted; base.apk is its only APK
                StorageStats stats = getSystemService(StorageStatsManager.class).queryStatsForUid(StorageManager.UUID_DEFAULT, Process.myUid());
                long apk = new File(info.sourceDir).length();
                Log.i(TAG, "updated storage code=" + (stats.getAppBytes() >= apk)
                        + " apk=" + (stats.getAppBytesByDataType(StorageStats.APP_DATA_TYPE_FILE_TYPE_APK) == apk));
            } catch (Exception e) {
                Log.e(TAG, "updated storage failed", e);
            }
            return;
        }
        new Thread(() -> Usage.watch(this)).start();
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
        getApplicationContext().registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                inherited(intent);
            }
        }, new IntentFilter(INHERIT_STATUS), Context.RECEIVER_NOT_EXPORTED);
        try {
            abandoned();
            install();
        } catch (Exception e) {
            Log.e(TAG, "failed", e);
        }
    }

    private long version() {
        try {
            return getPackageManager().getPackageInfo(getPackageName(), 0).getLongVersionCode();
        } catch (PackageManager.NameNotFoundException e) {
            throw new IllegalStateException(e);
        }
    }

    private PackageInstaller installer() {
        return getPackageManager().getPackageInstaller();
    }

    static int create(Context context, String name) throws Exception {
        PackageInstaller.SessionParams params =
                new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(name);
        return context.getPackageManager().getPackageInstaller().createSession(params);
    }

    static void write(Context context, PackageInstaller.Session session, String name, String asset) throws Exception {
        try (InputStream in = context.getAssets().open(asset);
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
        int id = create(this, TARGET);
        try (PackageInstaller.Session session = installer().openSession(id)) {
            write(this, session, "base", "base.apk");
            session.abandon();
        }
        Log.i(TAG, "abandoned info=" + installer().getSessionInfo(id));
    }

    private void install() throws Exception {
        int id = create(this, TARGET);
        try (PackageInstaller.Session session = installer().openSession(id)) {
            // a name without .apk, as stores write them
            write(this, session, "base", "base.apk");
            write(this, session, "split_extra.apk", "split.apk");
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
        try {
            inherit();
        } catch (Exception e) {
            Log.e(TAG, "inherit failed", e);
        }
    }

    /** A store's split install (Play's module download): a session that inherits the installed package and adds one split. */
    private void inherit() throws Exception {
        PackageInstaller.SessionParams params =
                new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_INHERIT_EXISTING);
        params.setAppPackageName(TARGET);
        int id = installer().createSession(params);
        inheriting = installer().openSession(id);
        write(this, inheriting, "split_more.apk", "split-more.apk");
        PersistableBundle metadata = new PersistableBundle();
        metadata.putString("atl", "inherit");
        inheriting.setAppMetadata(metadata);
        Intent intent = new Intent(INHERIT_STATUS).setPackage(getPackageName());
        PendingIntent status = PendingIntent.getBroadcast(
                getApplicationContext(), id, intent, PendingIntent.FLAG_MUTABLE);
        inheriting.commit(status.getIntentSender());
    }

    /** The inherit commit's status, the splits the package now holds, and an abandon of the finished session by its owner. */
    private void inherited(Intent intent) {
        Log.i(TAG, "inherit status=" + intent.getIntExtra(PackageInstaller.EXTRA_STATUS, -1)
                + " package=" + intent.getStringExtra(PackageInstaller.EXTRA_PACKAGE_NAME)
                + " message=" + intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE));
        try {
            ApplicationInfo info = getPackageManager().getPackageInfo(TARGET, 0).applicationInfo;
            String[] names = info.splitNames.clone();
            Arrays.sort(names);
            Log.i(TAG, "inherit splits=" + Arrays.toString(names));
        } catch (Exception e) {
            Log.e(TAG, "inherit check failed", e);
        }
        try {
            inheriting.abandon();
            inheriting.close();
            Log.i(TAG, "inherit abandon=ok");
        } catch (Exception e) {
            Log.i(TAG, "inherit abandon=" + e);
        }
    }
}
