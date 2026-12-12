// SPDX-License-Identifier: MIT
package com.example.atltest;

import android.app.Activity;
import android.content.ComponentName;
import android.content.Intent;
import android.os.Bundle;
import android.util.Log;

/**
 * Cross-package start scenarios (app.rs XPKG_LINES), run after Tasks' last case. Caller starts, at its first resume, the exported NoDisplay activity of another package for a result, and at the
 * next resume (after that result) its exported visible activity. Events per stage: c create, r onResume, p onPause, t onStop, s<request>:<code>:<extra> onActivityResult (extra = the callee's
 * "peer" + "/" + "calling" extras, "none" without data). The callee side (process starts, its own lines) is judged from the peer's log (app.rs xpkg_failures).
 */
public final class Xpkg {
    private Xpkg() {}

    private static final String PEER = "com.example.atlpeer";
    private static final int REQUEST_RESULT = 31;
    private static final int REQUEST_VISIBLE = 32;

    static void start(Activity main) {
        main.startActivity(new Intent(main, Caller.class));
    }

    private static Intent peer(String activity) {
        return new Intent().setComponent(new ComponentName(PEER, PEER + "." + activity));
    }

    public static class Caller extends Activity {
        private final StringBuilder events = new StringBuilder();
        private int stage;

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
                startActivityForResult(peer("PeerResult"), REQUEST_RESULT);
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
                finish();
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
            event("s" + requestCode + ":" + resultCode + ":" + extra);
        }
    }
}
