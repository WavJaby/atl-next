// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.IBinder;
import android.util.Log;

/**
 * Cross-package start scenarios (app.rs XPKG_LINES), run after Tasks' last case. Caller binds, at its first resume, the peer's service PeerBg (a background activity start of a uid with no visible
 * activity, made in onBind and judged from the peer's and the services' logs) and waits for the connection, then the exported NoDisplay activity of another package for a result, and at the
 * next resume (after that result) its exported visible activity. Events per stage: c create, r onResume, p onPause, t onStop, s<request>:<code>:<extra> onActivityResult (extra = the callee's
 * "peer" + "/" + "calling" extras, "none" without data; "/" + "third" when the callee forwards a third activity's result). The callee side (process starts, its own lines) is judged from the peer's
 * log (app.rs xpkg_failures). After the visible activity, the exported visible PeerSender is given a PendingIntent of this package's non-exported Third and starts its IntentSender for a result
 * (startActivityIntentSender, row xpkg-sender); Third's result goes to PeerSender, which forwards it here. Last (row xpkg-task) the peer's launch intent is started for a result (NEW_TASK: the
 * result is cancelled at once, the peer gets a Task and window of its own, this one stays resumed), and started again (the running Task only comes to front).
 */
public final class Xpkg {
    private Xpkg() {}

    private static final String PEER = "com.example.atlpeer";
    private static final int REQUEST_RESULT = 31;
    private static final int REQUEST_VISIBLE = 32;
    private static final int REQUEST_SENDER = 33;
    private static final int REQUEST_TASK = 34;
    private static final int REQUEST_AGAIN = 35;
    /** Starts of PeerAgain for a result, the second after the first's window closed: the same Task shown again by the same process (row xpkg-again). */
    private static final int AGAIN_STARTS = 2;
    /** Until the second start of the launch intent; the peer's activity stays longer (PeerTask.SHOWN_MS). */
    private static final long AGAIN_MS = 2000;
    /** From a sheet's result to the next sheet: the result comes before the sheet's destroy, and a start before that destroy reuses its window (measured: 38 ms after the finish) instead of opening one. Too short only fails the row. */
    private static final long CLOSED_MS = 2000;

    static void start(Activity main) {
        main.startActivity(new Intent(main, Caller.class));
    }

    private static Intent peer(String activity) {
        return new Intent().setComponent(new ComponentName(PEER, PEER + "." + activity));
    }

    public static class Caller extends Activity {
        private final StringBuilder events = new StringBuilder();
        private int stage;
        private int againResults;

        private void event(String e) {
            if (events.length() > 0) events.append(',');
            events.append(e);
        }

        private void report(String row) {
            Log.i("AtlTest", row + ": Caller[" + events + "]");
            events.setLength(0);
        }

        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            event("c");
        }

        @Override protected void onResume() {
            super.onResume();
            event("r");
            if (stage == 0) {
                stage = 1;
                // first the peer's background start (PeerBg, in the process ":bg": blocked while the peer uid has no visible activity and no grace period), done in its onBind: the connection releases the first start
                bindService(peer("PeerBg"), new ServiceConnection() {
                    @Override public void onServiceConnected(ComponentName name, IBinder service) {
                        unbindService(this);
                        startActivityForResult(peer("PeerResult"), REQUEST_RESULT);
                    }

                    @Override public void onServiceDisconnected(ComponentName name) {}
                }, Context.BIND_AUTO_CREATE);
            } else if (stage == 1) {
                stage = 2;
                report("xpkg-result");
                try {
                    startActivityForResult(peer("PeerVisible"), REQUEST_VISIBLE);
                } catch (RuntimeException e) {
                    event("x:" + e.getClass().getName());
                    report("xpkg-visible");
                    finish();
                }
            } else if (stage == 2) {
                stage = 3;
                report("xpkg-visible");
                try {
                    PendingIntent third = PendingIntent.getActivity(this, 0, new Intent(this, Third.class), PendingIntent.FLAG_IMMUTABLE);
                    startActivityForResult(peer("PeerSender").putExtra("sender", third), REQUEST_SENDER);
                } catch (RuntimeException e) {
                    event("x:" + e.getClass().getName());
                    report("xpkg-sender");
                    finish();
                }
            } else if (stage == 3) {
                stage = 4;
                report("xpkg-sender");
                try {
                    startActivityForResult(getPackageManager().getLaunchIntentForPackage(PEER), REQUEST_TASK);
                    new Handler(Looper.getMainLooper()).postDelayed(() -> {
                        startActivity(getPackageManager().getLaunchIntentForPackage(PEER));
                        new Handler(Looper.getMainLooper()).postDelayed(() -> {
                            report("xpkg-task");
                            startAgain();
                        }, AGAIN_MS);
                    }, AGAIN_MS);
                } catch (RuntimeException e) {
                    event("x:" + e.getClass().getName());
                    report("xpkg-task");
                    finish();
                }
            }
        }

        @Override protected void onPause() {
            super.onPause();
            event("p");
        }

        @Override protected void onStop() {
            super.onStop();
            event("t");
        }

        @Override protected void onActivityResult(int requestCode, int resultCode, Intent data) {
            super.onActivityResult(requestCode, resultCode, data);
            String extra = data == null ? "none" : data.getStringExtra("peer") + "/" + data.getStringExtra("calling");
            if (data != null && data.hasExtra("third")) extra += "/" + data.getStringExtra("third");
            event("s" + requestCode + ":" + resultCode + ":" + extra);
            if (requestCode == REQUEST_AGAIN && ++againResults < AGAIN_STARTS) {
                new Handler(Looper.getMainLooper()).postDelayed(this::startAgain, CLOSED_MS);
            } else if (requestCode == REQUEST_AGAIN) {
                Log.i("AtlTest", "xpkg-again: results=" + againResults);
                finish();
            }
        }

        /** PeerAgain as a sheet of this Task, for a result: after xpkg-task, the caller's Task has the peer process's sheet, twice (row xpkg-again). */
        private void startAgain() {
            startActivityForResult(peer("PeerAgain"), REQUEST_AGAIN);
        }
    }

    /**
     * The activity of the PendingIntent Caller hands the peer: NoDisplay, not exported (the manifest), so only a start made as this package may start it. Returns RESULT_OK with "third" and "calling"
     * (getCallingPackage = the package of the activity that asked for the result: the peer's PeerSender, not the PendingIntent's creator) and finishes in onCreate.
     */
    public static class Third extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            String calling = getCallingPackage();
            Log.i("AtlTest", "xpkg-third created calling=" + calling);
            setResult(RESULT_OK, new Intent().putExtra("third", "atl-third-ok").putExtra("calling", calling));
            finish();
        }
    }
}
