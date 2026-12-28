// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlaudio;

import android.content.Context;
import android.content.res.AssetFileDescriptor;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioTimestamp;
import android.media.AudioTrack;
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
            positionProbe();
            timestampProbe();
            phases();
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

    /** A looped OGG shorter than the renderer's 1.5 s system-clock fallback: its position moves only on the sink's timestamps. */
    private void positionProbe() throws Exception {
        MediaPlayer p = open("tone.ogg");
        p.setLooping(true);
        p.start();
        SystemClock.sleep(300);
        int from = p.getCurrentPosition();
        long start = SystemClock.elapsedRealtime();
        SystemClock.sleep(700);
        int to = p.getCurrentPosition();
        Log.i(TAG, "media: position delta_ms=" + (to - from) + " wall_ms=" + (SystemClock.elapsedRealtime() - start));
        p.release();
    }

    /** A streaming track kept full by blocking writes: two timestamps one second apart. */
    private void timestampProbe() throws Exception {
        int rate = 44100;
        AudioFormat format = new AudioFormat.Builder().setSampleRate(rate)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT).setChannelMask(AudioFormat.CHANNEL_OUT_STEREO).build();
        int min = AudioTrack.getMinBufferSize(rate, AudioFormat.CHANNEL_OUT_STEREO, AudioFormat.ENCODING_PCM_16BIT);
        final AudioTrack track = new AudioTrack.Builder().setAudioFormat(format).setBufferSizeInBytes(min).build();
        track.play();
        Thread writer = new Thread() {
            @Override
            public void run() {
                short[] silence = new short[2048];
                while (track.getPlayState() == AudioTrack.PLAYSTATE_PLAYING && track.write(silence, 0, silence.length) > 0) {
                }
            }
        };
        writer.start();
        AudioTimestamp a = new AudioTimestamp();
        AudioTimestamp b = new AudioTimestamp();
        SystemClock.sleep(500);
        boolean first = track.getTimestamp(a);
        SystemClock.sleep(1000);
        boolean second = track.getTimestamp(b);
        Log.i(TAG, "media: timestamp ok=" + (first && second ? 1 : 0) + " frames=" + (b.framePosition - a.framePosition)
                + " ns=" + (b.nanoTime - a.nanoTime));
        track.stop();
        writer.join();
        track.release();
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
