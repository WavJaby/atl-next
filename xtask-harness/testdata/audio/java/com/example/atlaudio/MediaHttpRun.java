// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlaudio;

import android.content.Context;
import android.media.MediaDataSource;
import android.media.MediaPlayer;
import android.os.SystemClock;
import android.util.Log;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * The media-http run (asset `media` holding `http`): MediaPlayer callers whose NuPlayer threads call back into Java.
 * URL sources are served by a server this run starts on 127.0.0.1 (MediaHTTPService, a Java binder); `datasource` is a MediaDataSource (a JNI callback).
 * One line each: `media-http: <case> prepared=0|1 completed=0|1 error=0|1 ...`, then `done` (Main).
 */
final class MediaHttpRun implements Runnable {
    private static final String TAG = "AtlAudio";
    /** Above the ~30 s a failing URL takes to reach onError: NuCachedSource2 retries 10 times (kMaxNumRetries), 3 s apart. */
    private static final long EVENT_MS = 60000;
    /** `/stall/` holds the response this long, so a release lands inside prepare. */
    private static final long STALL_MS = 2000;
    /** `/slow/` sends CHUNK_BYTES every CHUNK_MS (800 KB/s, above the 176 KB/s of 44.1 kHz stereo PCM), so the 1 MB WAV is still arriving when the seek lands. */
    private static final int CHUNK_BYTES = 16384;
    private static final long CHUNK_MS = 20;

    private final Context context;
    private final AtomicInteger requests = new AtomicInteger();
    private ServerSocket server;

    MediaHttpRun(Context context) {
        this.context = context;
    }

    @Override
    public void run() {
        try {
            server = new ServerSocket(0, 16, InetAddress.getByName("127.0.0.1"));
            start(this::accept);
            play("ogg", "/tone.ogg");
            play("wav", "/tone.wav");
            seek();
            release();
            play("404", "/missing.ogg");
            play("mp3", "/tone.mp3");
            dataSource();
            server.close();
        } catch (Exception e) {
            Log.e(TAG, "media-http: failed", e);
        }
        Log.i(TAG, "done");
    }

    /** The events of one player, delivered on the main looper. */
    private static final class Events {
        final CountDownLatch prepared = new CountDownLatch(1);
        final CountDownLatch seeked = new CountDownLatch(1);
        final CountDownLatch completed = new CountDownLatch(1);
        final CountDownLatch ended = new CountDownLatch(1);
        final CountDownLatch ready = new CountDownLatch(1);
        volatile boolean error;

        Events(MediaPlayer p) {
            p.setOnPreparedListener(m -> {
                prepared.countDown();
                ready.countDown();
            });
            p.setOnSeekCompleteListener(m -> seeked.countDown());
            p.setOnCompletionListener(m -> {
                completed.countDown();
                ended.countDown();
            });
            p.setOnErrorListener((m, what, extra) -> {
                Log.i(TAG, "media-http: onError what=" + what + " extra=" + extra);
                error = true;
                ready.countDown();
                ended.countDown();
                return true;
            });
        }
    }

    private static int bit(boolean b) {
        return b ? 1 : 0;
    }

    private static boolean await(CountDownLatch latch) throws InterruptedException {
        return latch.await(EVENT_MS, TimeUnit.MILLISECONDS);
    }

    private static boolean fired(CountDownLatch latch) {
        return latch.getCount() == 0;
    }

    private String url(String path) {
        return "http://127.0.0.1:" + server.getLocalPort() + path;
    }

    private void report(String name, Events e, String more) {
        Log.i(TAG, "media-http: " + name + " prepared=" + bit(fired(e.prepared)) + " completed=" + bit(fired(e.completed))
                + " error=" + bit(e.error) + " requests=" + requests.getAndSet(0) + more);
    }

    private void finish(String name, MediaPlayer p, Events e) throws Exception {
        p.prepareAsync();
        await(e.ready);
        if (fired(e.prepared)) {
            p.start();
            await(e.ended);
        }
        report(name, e, "");
        p.release();
    }

    private void play(String name, String path) throws Exception {
        Log.i(TAG, "media-http: begin " + name);
        MediaPlayer p = new MediaPlayer();
        Events e = new Events(p);
        p.setDataSource(url(path));
        finish(name, p, e);
    }

    private void seek() throws Exception {
        Log.i(TAG, "media-http: begin seek");
        MediaPlayer p = new MediaPlayer();
        Events e = new Events(p);
        p.setDataSource(url("/slow/tone.wav"));
        p.prepareAsync();
        await(e.ready);
        boolean seeked = false;
        int position = -1;
        if (fired(e.prepared)) {
            p.start();
            SystemClock.sleep(200);
            p.seekTo(4000);
            seeked = await(e.seeked);
            position = p.getCurrentPosition();
            await(e.ended);
        }
        report("seek", e, " seeked=" + bit(seeked) + " position_ms=" + position);
        p.release();
    }

    private void release() throws Exception {
        Log.i(TAG, "media-http: begin release");
        long longest = 0;
        for (int i = 0; i < 3; i++) {
            MediaPlayer p = new MediaPlayer();
            p.setDataSource(url("/stall/tone.ogg"));
            p.prepareAsync();
            SystemClock.sleep(300);
            long start = SystemClock.elapsedRealtime();
            p.release();
            longest = Math.max(longest, SystemClock.elapsedRealtime() - start);
        }
        // the stalled responses and the released players' threads finish
        SystemClock.sleep(STALL_MS + 500);
        Log.i(TAG, "media-http: release alive=1 requests=" + requests.getAndSet(0) + " longest_ms=" + longest);
    }

    private void dataSource() throws Exception {
        Log.i(TAG, "media-http: begin datasource");
        byte[] bytes;
        try (InputStream in = context.getAssets().open("tone.ogg")) {
            bytes = read(in);
        }
        MediaPlayer p = new MediaPlayer();
        Events e = new Events(p);
        p.setDataSource(new MediaDataSource() {
            @Override
            public int readAt(long position, byte[] buffer, int offset, int size) {
                if (position >= bytes.length) {
                    return -1;
                }
                int n = (int) Math.min(size, bytes.length - position);
                System.arraycopy(bytes, (int) position, buffer, offset, n);
                return n;
            }

            @Override
            public long getSize() {
                return bytes.length;
            }

            @Override
            public void close() {
            }
        });
        finish("datasource", p, e);
    }

    private static byte[] read(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] chunk = new byte[CHUNK_BYTES];
        for (int n = in.read(chunk); n >= 0; n = in.read(chunk)) {
            out.write(chunk, 0, n);
        }
        return out.toByteArray();
    }

    private static void start(Runnable r) {
        Thread t = new Thread(r, "media-http");
        t.setDaemon(true);
        t.start();
    }

    private void accept() {
        while (!server.isClosed()) {
            try {
                Socket s = server.accept();
                start(() -> answer(s));
            } catch (IOException e) {
                return;
            }
        }
    }

    /** One request: `[/slow|/stall]/<asset>`, with `Range: bytes=<from>-`; anything that is no asset is 404. */
    private void answer(Socket socket) {
        try (Socket s = socket) {
            StringBuilder head = new StringBuilder();
            InputStream in = s.getInputStream();
            while (head.indexOf("\r\n\r\n") < 0) {
                int c = in.read();
                if (c < 0) {
                    return;
                }
                head.append((char) c);
            }
            requests.incrementAndGet();
            String path = head.toString().split(" ")[1];
            long from = 0;
            for (String line : head.toString().split("\r\n")) {
                if (line.regionMatches(true, 0, "Range: bytes=", 0, 13)) {
                    from = Long.parseLong(line.substring(13, line.indexOf('-')));
                }
            }
            byte[] body = null;
            try (InputStream asset = context.getAssets().open(path.substring(path.lastIndexOf('/') + 1))) {
                body = read(asset);
            } catch (IOException e) {
                // 404 below
            }
            if (path.startsWith("/stall/")) {
                SystemClock.sleep(STALL_MS);
            }
            OutputStream out = s.getOutputStream();
            if (body == null || from >= body.length) {
                out.write("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".getBytes(StandardCharsets.US_ASCII));
                return;
            }
            String status = from == 0 ? "200 OK\r\n"
                    : "206 Partial Content\r\nContent-Range: bytes " + from + "-" + (body.length - 1) + "/" + body.length + "\r\n";
            out.write(("HTTP/1.1 " + status + "Accept-Ranges: bytes\r\nContent-Length: " + (body.length - from)
                    + "\r\nConnection: close\r\n\r\n").getBytes(StandardCharsets.US_ASCII));
            for (int at = (int) from; at < body.length; at += CHUNK_BYTES) {
                out.write(body, at, Math.min(CHUNK_BYTES, body.length - at));
                if (path.startsWith("/slow/")) {
                    SystemClock.sleep(CHUNK_MS);
                }
            }
        } catch (IOException e) {
            // the player closed the connection (seek, release)
        }
    }
}
