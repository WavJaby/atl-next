// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpriority;

import android.app.Activity;
import android.graphics.Canvas;
import android.graphics.Color;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioTrack;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;
import android.view.View;

/**
 * Draws every frame and streams a silent-enough tone through AudioTrack (its callback thread is named
 * "AudioTrack"). Once a second: `prio: frames=N late=N`, totals since start; late = more than 25 ms
 * after the frame before. A thread asking for URGENT_AUDIO logs what it reads back.
 */
public class Main extends Activity {
    private static final String TAG = "AtlPriority";
    private static final long LATE_NS = 25_000_000L;
    private static final int RATE_HZ = 48000;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        setContentView(new Frames(this));
        Thread asks = new Thread("PrioAsks") {
            @Override
            public void run() {
                Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO);
                Log.i(TAG, "prio: asked=" + Process.THREAD_PRIORITY_URGENT_AUDIO
                        + " reads=" + Process.getThreadPriority(Process.myTid()));
            }
        };
        asks.start();
        Thread sound = new Thread("PrioWriter") {
            @Override
            public void run() {
                play();
            }
        };
        sound.setDaemon(true);
        sound.start();
    }

    private static void play() {
        AudioFormat format = new AudioFormat.Builder()
                .setSampleRate(RATE_HZ)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                .build();
        AudioAttributes attributes = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_GAME)
                .build();
        int bytes = AudioTrack.getMinBufferSize(RATE_HZ, AudioFormat.CHANNEL_OUT_MONO,
                AudioFormat.ENCODING_PCM_16BIT);
        AudioTrack track = new AudioTrack(attributes, format, bytes, AudioTrack.MODE_STREAM, 0);
        short[] tone = new short[RATE_HZ / 100];
        for (int i = 0; i < tone.length; i++) {
            tone[i] = (short) (1000 * Math.sin(2 * Math.PI * 500 * i / RATE_HZ));
        }
        track.play();
        while (track.write(tone, 0, tone.length) > 0) {
            // until the process ends
        }
    }

    private static final class Frames extends View {
        private long last;
        private long reported;
        private int frames;
        private int late;

        Frames(Activity activity) {
            super(activity);
        }

        @Override
        protected void onDraw(Canvas canvas) {
            long now = System.nanoTime();
            if (last != 0 && now - last > LATE_NS) {
                late++;
            }
            last = now;
            frames++;
            if (now - reported >= 1_000_000_000L) {
                reported = now;
                Log.i(TAG, "prio: frames=" + frames + " late=" + late);
            }
            canvas.drawColor((frames & 1) == 0 ? Color.BLUE : Color.GREEN);
            invalidate();
        }
    }
}
