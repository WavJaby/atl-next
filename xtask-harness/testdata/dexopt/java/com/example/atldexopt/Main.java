// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atldexopt;

import android.app.Activity;
import android.app.AlarmManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Handler;
import android.os.IBinder;
import android.os.SystemClock;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.os.Bundle;
import android.util.Log;
import java.io.BufferedReader;
import java.io.File;
import java.io.FileOutputStream;
import java.io.FileReader;
import java.io.IOException;
import java.util.TreeSet;

/**
 * `xtask test dexopt` (xtask-harness/src/dexopt_gate.rs reads the AtlDexopt line): whether an `oat/` lies beside this app's APK, and which files of it ART mapped.
 */
public class Main extends Activity {
    private static final String TAG = "AtlDexopt";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        File oat = new File(new File(getApplicationInfo().sourceDir).getParentFile(), "oat");
        TreeSet<String> mapped = new TreeSet<>();
        String inode = "none";
        try (BufferedReader maps = new BufferedReader(new FileReader("/proc/self/maps"))) {
            for (String line = maps.readLine(); line != null; line = maps.readLine()) {
                int at = line.indexOf(oat.getPath() + "/");
                if (at >= 0) {
                    mapped.add(line.substring(line.lastIndexOf('/') + 1));
                    if (line.endsWith("/base.odex")) {
                        inode = line.split(" +")[4];
                    }
                }
            }
        } catch (IOException e) {
            Log.e(TAG, "maps", e);
        }
        Log.i(TAG, "oat=" + oat.exists() + " mapped=" + String.join(",", mapped));
        Log.i(TAG, "odex-inode=" + inode);
        // JIT activity: the methods get profiling info, and the saved profile names them
        long sum = 0;
        for (int i = 0; i < CALLS; i++) {
            sum += hot0(i) + hot1(i) + hot2(i) + hot3(i) + hot4(i) + hot5(i)
                    + hot6(i) + hot7(i) + hot8(i) + hot9(i) + hot10(i) + hot11(i);
        }
        String pkg = getPackageName();
        Log.i(TAG, "profile sum=" + sum
                + " own=" + new File("/data/misc/profiles/cur/0/" + pkg).exists()
                + " other_visible=" + new File("/data/misc/profiles/cur/0/com.example.other").exists()
                + " ref=" + denied("/data/misc/profiles/ref/" + pkg + "/primary.prof")
                + " other=" + denied("/data/misc/profiles/cur/0/com.example.other/primary.prof"));
        // ART's signal catcher answers SIGUSR1 with ProfileSaver::ForceProcessProfiles: the profile is written now (the shader-cache fixture's trigger)
        try {
            Os.kill(Os.getpid(), OsConstants.SIGUSR1);
        } catch (ErrnoException e) {
            Log.e(TAG, "kill", e);
        }
        useLaterIfTold();
        finish();
    }

    /** The gate's idle stage: with `files/use` there, an alarm starts a foreground service once the app has gone -- a use no control request announces. */
    private void useLaterIfTold() {
        if (!new File(getFilesDir(), "use").delete()) {
            return;
        }
        PendingIntent start = PendingIntent.getForegroundService(this, 0, new Intent(this, Hold.class), PendingIntent.FLAG_IMMUTABLE);
        // long enough for the idle compile to be under way
        getSystemService(AlarmManager.class)
                .set(AlarmManager.ELAPSED_REALTIME_WAKEUP, SystemClock.elapsedRealtime() + 5000, start);
    }

    /** In use for a moment. */
    public static class Hold extends Service {
        @Override
        public int onStartCommand(Intent intent, int flags, int startId) {
            NotificationChannel channel = new NotificationChannel(TAG, TAG, NotificationManager.IMPORTANCE_LOW);
            getSystemService(NotificationManager.class).createNotificationChannel(channel);
            Notification shown = new Notification.Builder(this, TAG)
                    .setSmallIcon(android.R.drawable.ic_dialog_info)
                    .build();
            startForeground(1, shown, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
            new Handler(getMainLooper()).postDelayed(this::stopSelf, 500);
            return START_NOT_STICKY;
        }

        @Override
        public IBinder onBind(Intent intent) {
            return null;
        }
    }

    /** "denied (cause)" when this app cannot create the file: a read-only or absent directory, or another app's. */
    private static String denied(String path) {
        try (FileOutputStream out = new FileOutputStream(path)) {
            return "written";
        } catch (IOException e) {
            return "denied (" + e.getMessage() + ")";
        }
    }

    private static final int CALLS = 20000;

    private static int hot0(int x) { return x * 3 + 1; }
    private static int hot1(int x) { return x * 5 + 2; }
    private static int hot2(int x) { return x * 7 + 3; }
    private static int hot3(int x) { return x * 11 + 4; }
    private static int hot4(int x) { return x * 13 + 5; }
    private static int hot5(int x) { return x * 17 + 6; }
    private static int hot6(int x) { return x * 19 + 7; }
    private static int hot7(int x) { return x * 23 + 8; }
    private static int hot8(int x) { return x * 29 + 9; }
    private static int hot9(int x) { return x * 31 + 10; }
    private static int hot10(int x) { return x * 37 + 11; }
    private static int hot11(int x) { return x * 41 + 12; }
}
