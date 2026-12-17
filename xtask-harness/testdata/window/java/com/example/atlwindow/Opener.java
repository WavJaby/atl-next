// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlwindow;

import android.app.Activity;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.graphics.Canvas;
import android.graphics.Color;
import android.os.Bundle;
import android.util.Log;
import android.view.View;

/**
 * Stage tasks' launcher (window-tasks, window-tasks-stay; xtask-harness/src/window/tasks.rs): the trampoline's first Task. After FRAMES draws it starts Single (singleInstance, a new Task) and finishes,
 * unless the manifest's meta-data STAYS is true. Its view redraws every frame, so a stall of the shared display thread is a gap in its window's commits.
 */
public class Opener extends Activity {
    static final String STAYS = "atl.openerStays";
    /** Frames drawn before the start: the window has shown its picture, which it must keep while held. */
    static final int FRAMES = 30;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(new Pulse(this));
    }

    @Override
    protected void onDestroy() {
        super.onDestroy();
        Log.i(Main.TAG, "opener destroyed");
    }

    private void open() {
        Log.i(Main.TAG, "opener starts task=" + getTaskId());
        startActivity(new Intent(this, Single.class));
        if (!stays()) {
            finish();
        }
    }

    private boolean stays() {
        try {
            ActivityInfo info = getPackageManager().getActivityInfo(getComponentName(), PackageManager.GET_META_DATA);
            return info.metaData != null && info.metaData.getBoolean(STAYS);
        } catch (PackageManager.NameNotFoundException e) {
            throw new IllegalStateException(e);
        }
    }

    private static class Pulse extends View {
        private int frame;

        Pulse(Opener opener) {
            super(opener);
        }

        @Override
        protected void onDraw(Canvas canvas) {
            if (++frame == FRAMES) {
                post(((Opener) getContext())::open);
            }
            canvas.drawColor(Color.rgb(frame & 0xff, 0x80, 0x80));
            invalidate();
        }
    }
}
