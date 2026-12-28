// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlaudio;

import android.content.Context;
import android.content.res.AssetFileDescriptor;
import android.media.AudioAttributes;
import android.media.MediaPlayer;
import android.media.SoundPool;
import android.os.SystemClock;
import android.util.Log;

import java.io.BufferedReader;
import java.io.File;
import java.io.FileReader;
import java.io.IOException;
import java.util.HashMap;
import java.util.Map;

/**
 * The media run (asset `media` present): MediaPlayer sequences over the assets tone.ogg / tone.wav with a SoundPool beside them. Each window logs
 * `media: <name> wall_ms=N renderer_cpu_ms=N renderer_wakeups=N renderers=N position_ms=N`, the sums over the process's NuPlayerRenderer threads.
 */
final class MediaRun implements Runnable {
    private static final String TAG = "AtlAudio";
    private static final long WINDOW_MS = 4000;
    private static final long SETTLE_MS = 700;

    private final Context context;
    private SoundPool pool;
    private int effect;

    MediaRun(Context context) {
        this.context = context;
    }

    @Override
    public void run() {
        try {
            pool = new SoundPool.Builder().setMaxStreams(4)
                    .setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_GAME).build()).build();
            try (AssetFileDescriptor fd = context.getAssets().openFd("tone.ogg")) {
                effect = pool.load(fd, 1);
            }
            phases();
            fuzz();
        } catch (Exception e) {
            Log.e(TAG, "media: failed", e);
        }
        Log.i(TAG, "done");
    }

    private void phases() throws Exception {
        MediaPlayer loop = open("tone.ogg");
        loop.setLooping(true);
        loop.start();
        window("ogg-loop", loop);

        loop.pause();
        SystemClock.sleep(500);
        loop.start();
        window("ogg-resume", loop);

        loop.seekTo(200);
        window("ogg-seek", loop);

        loop.pause();
        loop.seekTo(100);
        SystemClock.sleep(300);
        loop.start();
        window("ogg-pause-seek-resume", loop);

        loop.stop();
        loop.prepare();
        loop.start();
        window("ogg-stop-start", loop);
        loop.release();

        MediaPlayer once = open("tone.wav");
        once.start();
        window("wav-once", once);
        SystemClock.sleep(3000);
        once.start();
        window("wav-again", once);
        once.setLooping(true);
        window("wav-loop", once);

        MediaPlayer second = open("tone.ogg");
        second.setLooping(true);
        second.start();
        window("two-players", second);
        once.release();
        window("after-release", second);
        second.release();

        MediaPlayer first = open("tone.wav");
        MediaPlayer next = open("tone.wav");
        next.setLooping(true);
        first.setNextMediaPlayer(next);
        first.start();
        SystemClock.sleep(3000);
        window("gapless-next", next);
        first.release();
        next.release();

        for (int i = 0; i < 4; i++) {
            MediaPlayer p = open(i % 2 == 0 ? "tone.ogg" : "tone.wav");
            p.start();
            SystemClock.sleep(150);
            p.pause();
            p.seekTo(0);
            p.start();
            pool.play(effect, 1, 1, 1, 0, 1);
            window("quick-" + i, p);
            p.release();
        }
    }

    private static final String[] ASSETS = {"short.ogg", "tone.ogg", "tone.wav"};

    /** Seeded random transport calls on three players; a burst whose renderers then use CPU is logged with its calls. */
    private void fuzz() throws Exception {
        java.util.Random r = new java.util.Random(1);
        MediaPlayer[] players = new MediaPlayer[3];
        boolean[] stopped = new boolean[3];
        for (int i = 0; i < 3; i++) {
            players[i] = open(ASSETS[i]);
        }
        StringBuilder calls = new StringBuilder();
        for (int burst = 0; burst < 120; burst++) {
            calls.setLength(0);
            for (int k = r.nextInt(5) + 1; k > 0; k--) {
                int i = r.nextInt(3);
                int op = r.nextInt(9);
                MediaPlayer p = players[i];
                if (stopped[i] && op != 5 && op != 7) {
                    try { p.prepare(); } catch (IllegalStateException e) { calls.append("!"); }
                    stopped[i] = false;
                    calls.append(i).append(":prepare ");
                }
                switch (op) {
                    case 0: case 1: p.start(); break;
                    case 2: p.pause(); break;
                    case 3: p.seekTo(r.nextBoolean() ? 0 : r.nextInt(300)); break;
                    case 4: p.setLooping(r.nextBoolean()); break;
                    case 5: p.stop(); stopped[i] = true; break;
                    case 6: p.seekTo(0); p.start(); break;
                    case 7: p.release(); players[i] = open(ASSETS[r.nextInt(3)]); stopped[i] = false; break;
                    default: p.pause(); p.start(); break;
                }
                calls.append(i).append(":").append(op).append(" ");
                int gap = r.nextInt(4);
                if (gap > 0) {
                    int ms = gap == 1 ? r.nextInt(30) : gap == 2 ? r.nextInt(300) : 300 + r.nextInt(600);
                    calls.append("+").append(ms).append(" ");
                    SystemClock.sleep(ms);
                }
            }
            SystemClock.sleep(SETTLE_MS);
            Map<String, long[]> before = renderers();
            SystemClock.sleep(500);
            Map<String, long[]> after = renderers();
            long cpu = 0;
            long wakeups = 0;
            for (Map.Entry<String, long[]> e : after.entrySet()) {
                long[] was = before.get(e.getKey());
                if (was != null) {
                    cpu += e.getValue()[0] - was[0];
                    wakeups += e.getValue()[1] - was[1];
                }
            }
            if (cpu * 10 > 100 || wakeups > 100) {
                Log.i(TAG, "media: SPIN burst=" + burst + " cpu_ms=" + cpu * 10 + " wakeups=" + wakeups + " calls=" + calls);
            }
        }
        Log.i(TAG, "media: fuzz done");
        for (MediaPlayer p : players) {
            p.release();
        }
    }

    private MediaPlayer open(String asset) throws IOException {
        MediaPlayer p = new MediaPlayer();
        try (AssetFileDescriptor fd = context.getAssets().openFd(asset)) {
            p.setDataSource(fd.getFileDescriptor(), fd.getStartOffset(), fd.getLength());
        }
        p.prepare();
        return p;
    }

    private void window(String name, MediaPlayer p) throws Exception {
        SystemClock.sleep(SETTLE_MS);
        Map<String, long[]> before = renderers();
        long start = SystemClock.elapsedRealtime();
        for (long t = 0; t < WINDOW_MS; t += 1000) {
            pool.play(effect, 1, 1, 1, 0, 1);
            SystemClock.sleep(1000);
        }
        Map<String, long[]> after = renderers();
        long wall = SystemClock.elapsedRealtime() - start;
        long cpu = 0;
        long wakeups = 0;
        for (Map.Entry<String, long[]> e : after.entrySet()) {
            long[] was = before.get(e.getKey());
            if (was != null) {
                cpu += e.getValue()[0] - was[0];
                wakeups += e.getValue()[1] - was[1];
            }
        }
        // /proc stat ticks are 10 ms (USER_HZ 100)
        Log.i(TAG, "media: " + name + " wall_ms=" + wall + " renderer_cpu_ms=" + cpu * 10 + " renderer_wakeups=" + wakeups
                + " renderers=" + after.size() + " position_ms=" + p.getCurrentPosition() + " playing=" + p.isPlaying());
    }

    /** NuPlayerRenderer threads: tid -> {utime + stime ticks, voluntary context switches}. */
    private static Map<String, long[]> renderers() {
        Map<String, long[]> out = new HashMap<>();
        File[] tasks = new File("/proc/self/task").listFiles();
        if (tasks == null) {
            return out;
        }
        for (File task : tasks) {
            try {
                String stat = line(new File(task, "stat"), "");
                // comm is cut at 15 characters
                if (!stat.contains("(NuPlayerRendere")) {
                    continue;
                }
                String[] f = stat.substring(stat.lastIndexOf(')') + 2).split(" ");
                String switches = line(new File(task, "status"), "voluntary_ctxt_switches:");
                out.put(task.getName(), new long[] {Long.parseLong(f[11]) + Long.parseLong(f[12]),
                        Long.parseLong(switches.substring(switches.indexOf(':') + 1).trim())});
            } catch (IOException e) {
                // the thread ended between the listing and the read
            }
        }
        return out;
    }

    private static String line(File file, String prefix) throws IOException {
        try (BufferedReader in = new BufferedReader(new FileReader(file))) {
            String l;
            while ((l = in.readLine()) != null) {
                if (l.startsWith(prefix)) {
                    return l;
                }
            }
        }
        throw new IOException("no " + prefix + " in " + file);
    }
}
