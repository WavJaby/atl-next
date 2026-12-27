// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlforeignreader;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageInfo;
import android.content.pm.PackageInstaller;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.Log;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;

/**
 * `xtask test foreign-lib` (foreign_lib.rs reads the AtlForeignLib lines): one line per phase and way of reading, `<phase> <what>: <answer>` or `<phase> <what>: failed <error>`.
 * Everything runs in onCreate: with no window, the process ends once the activity does.
 */
public class Main extends Activity {
    private static final String TAG = "AtlForeignLib";
    private static final String CODE = "com.example.atlforeigncode.";
    private static final String STATUS = "com.example.atlforeignreader.STATUS";

    private final LinkedBlockingQueue<String> statuses = new LinkedBlockingQueue<>();

    private interface Read {
        Object read() throws Throwable;
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        // not the main thread, which waits below
        HandlerThread thread = new HandlerThread("status");
        thread.start();
        registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                statuses.add(intent.getIntExtra(PackageInstaller.EXTRA_STATUS, -1) + " " + intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE));
            }
        }, new IntentFilter(STATUS), null, new Handler(thread.getLooper()), Context.RECEIVER_NOT_EXPORTED);

        all("before", "before");
        say("after absent", () -> new File(apk("after")).exists());
        say("after install", () -> install("after", "after.apk"));
        all("after", "after");
        // no context of it before the update: on a device one makes this process depend on the package, and its update ends the process (ActivityManagerService.addPackageDependency)
        say("outdated file", () -> archive("updated"));
        say("updated install", () -> install("updated", "updated2.apk"));
        all("updated", "updated");
        all("hidden", "hidden");

        say("list", () -> new File("/data/app").list() == null ? "refused" : "answered");
        say("data", () -> new File("/data/user/0/" + CODE + "before").exists());
        say("write", () -> {
            new FileOutputStream(apk("before"), true).close();
            return "opened";
        });
        Log.i(TAG, "done");
        finish(); // Theme.NoDisplay requires it before onResume
    }

    private static String apk(String name) {
        return "/data/app/" + CODE + name + "/base.apk";
    }

    /** The version in the APK of `name` at its known path. */
    private String archive(String name) {
        PackageInfo info = getPackageManager().getPackageArchiveInfo(apk(name), 0);
        return info == null ? "unreadable" : info.versionName;
    }

    /** The version `name`'s code tells by each way to it: the file at its known path, the package manager's record, a context's resources, a context's class. */
    private void all(String phase, String name) {
        say(phase + " file", () -> archive(name));
        say(phase + " record", () -> {
            PackageInfo info = getPackageManager().getPackageInfo(CODE + name, 0);
            return info.versionName + " " + info.applicationInfo.sourceDir;
        });
        say(phase + " resource", () -> {
            Context context = createPackageContext(CODE + name, 0);
            return context.getString(context.getResources().getIdentifier("version", "string", CODE + name));
        });
        say(phase + " class", () -> createPackageContext(CODE + name, Context.CONTEXT_INCLUDE_CODE | Context.CONTEXT_IGNORE_SECURITY)
                .getClassLoader().loadClass("com.example.atlforeigncode.Code").getMethod("version").invoke(null));
    }

    private static void say(String what, Read read) {
        String answer;
        try {
            answer = String.valueOf(read.read());
        } catch (Throwable e) {
            answer = "failed " + e;
        }
        Log.i(TAG, what + ": " + answer);
    }

    /** Installs `asset` as package `name`; the session's status. */
    private String install(String name, String asset) throws Exception {
        PackageInstaller installer = getPackageManager().getPackageInstaller();
        PackageInstaller.SessionParams params = new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        params.setAppPackageName(CODE + name);
        int id = installer.createSession(params);
        try (PackageInstaller.Session session = installer.openSession(id)) {
            try (InputStream in = getAssets().open(asset);
                    OutputStream out = session.openWrite("base.apk", 0, -1)) {
                in.transferTo(out);
                session.fsync(out);
            }
            Intent status = new Intent(STATUS).setPackage(getPackageName());
            session.commit(PendingIntent.getBroadcast(this, id, status, PendingIntent.FLAG_MUTABLE).getIntentSender());
        }
        return String.valueOf(statuses.poll(60, TimeUnit.SECONDS));
    }
}
