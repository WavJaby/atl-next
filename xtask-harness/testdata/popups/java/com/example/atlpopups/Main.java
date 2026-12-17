// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpopups;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.Context;
import android.content.DialogInterface;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.Rect;
import android.graphics.Region;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.PopupWindow;

import java.util.ArrayList;
import java.util.List;

/**
 * The popups gate: `xtask test window --stage popups` (xtask-harness/src/window/popups.rs). One scene at a time puts its windows over Main's, logs `popups ready <scene> <x> <y>` (the screen point to click) and
 * ends when a window got the click: each window logs `popups <scene>: <window> <event>` for every ACTION_DOWN and ACTION_OUTSIDE, its button's click, its cancel and its dismiss.
 * What each scene must log is AOSP's InputDispatcher over WindowManager's window order, judged by the harness.
 */
public class Main extends Activity {
    static final String TAG = "AtlWindow";
    /** The fixture's scenes, in order. */
    static final String[] SCENES = {"opened", "outside", "popup", "popup-outside", "watch", "update", "early", "under", "hidden", "region", "resized", "grabbed",
            "scroll-wheel", "scroll-finger", "scroll-lost", "scroll-leave"};
    /** The window size of the "resized" scene (the Task shrinks under a showing dialog). */
    static final int RESIZED_WIDTH = 600, RESIZED_HEIGHT = 500;
    /** A scene's windows have relayouted and their frames reached the input dispatcher after this. */
    static final int SETTLE_MS = 700;
    /** A scene ends this long after its first event, so every window the click reaches has logged. */
    static final int END_MS = 600;
    /** A click no window logs ends its scene after this. */
    static final int LOST_MS = 8000;
    /** A screen point outside every dialog and popup of the fixture. */
    static final int OUTSIDE = 24;

    static final Handler HANDLER = new Handler(Looper.getMainLooper());
    static Main main;
    static int scene = -1;
    static final List<Runnable> CLOSE = new ArrayList<>();
    private static final Runnable END = new Runnable() {
        @Override
        public void run() {
            end();
        }
    };

    private FrameLayout root;
    private Button open;

    static String name() {
        return SCENES[scene];
    }

    static void event(String what) {
        if (scene >= 0 && scene < SCENES.length) {
            Log.i(TAG, "popups " + name() + ": " + what);
        }
    }

    /** Logs a window's ACTION_DOWN / ACTION_OUTSIDE and schedules the scene's end. */
    static void touched(String window, MotionEvent e) {
        int action = e.getActionMasked();
        if (action != MotionEvent.ACTION_DOWN && action != MotionEvent.ACTION_OUTSIDE) {
            return;
        }
        event(window + (action == MotionEvent.ACTION_DOWN ? " down" : " outside"));
        HANDLER.removeCallbacks(END);
        HANDLER.postDelayed(END, END_MS);
    }

    /** `popups ready` for the centre of `target`, or for (x, y) when it is null, once the scene's windows settled. */
    static void ready(final View target, final int x, final int y) {
        scrollThenReady(null, null, target, x, y);
    }

    /** {@link #ready}, asking first for a scroll of `kind` over the centre of `over`, when given. */
    static void scrollThenReady(final String kind, final View over, final View target, final int x, final int y) {
        HANDLER.removeCallbacks(END);
        HANDLER.postDelayed(new Runnable() {
            @Override
            public void run() {
                if (over != null) {
                    int[] center = center(over);
                    Log.i(TAG, "popups scroll " + kind + " " + center[0] + " " + center[1]);
                }
                int[] at = target != null ? center(target) : new int[] {x, y};
                Log.i(TAG, "popups ready " + name() + " " + at[0] + " " + at[1]);
                HANDLER.postDelayed(END, LOST_MS);
            }
        }, SETTLE_MS);
    }

    static int[] center(View v) {
        int[] at = new int[2];
        v.getLocationOnScreen(at);
        at[0] += v.getWidth() / 2;
        at[1] += v.getHeight() / 2;
        return at;
    }

    private static void end() {
        HANDLER.removeCallbacks(END);
        Log.i(TAG, "popups end " + name());
        for (int i = CLOSE.size() - 1; i >= 0; i--) {
            CLOSE.get(i).run();
        }
        CLOSE.clear();
        HANDLER.postDelayed(new Runnable() {
            @Override
            public void run() {
                next();
            }
        }, SETTLE_MS);
    }

    private static void next() {
        scene++;
        if (scene == SCENES.length) {
            Log.i(TAG, "popups done");
            return;
        }
        main.show(name());
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        main = this;
        root = new FrameLayout(this);
        root.setBackgroundColor(0xff204060);
        open = button("open", "activity");
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(240, 80, Gravity.TOP | Gravity.LEFT);
        lp.leftMargin = 80;
        lp.topMargin = 80;
        root.addView(open, lp);
        setContentView(root);
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(TAG, "onResume reached");
        if (scene < 0) {
            HANDLER.postDelayed(new Runnable() {
                @Override
                public void run() {
                    next();
                }
            }, SETTLE_MS);
        }
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent e) {
        touched("activity", e);
        if ("grabbed".equals(name())) {
            grabbed(e);
        }
        return super.dispatchTouchEvent(e);
    }

    /** The press the desktop takes over is cancelled at once: the dialog comes up only then, then the outside click. */
    private void grabbed(MotionEvent e) {
        if (e.getActionMasked() == MotionEvent.ACTION_CANCEL) {
            event("activity cancel");
            dialog(this);
            ready(null, OUTSIDE, OUTSIDE);
        }
    }

    @Override
    public void onConfigurationChanged(Configuration config) {
        super.onConfigurationChanged(config);
        if ("resized".equals(name())) {
            ready(null, OUTSIDE, OUTSIDE);
        }
    }

    private Button button(String text, final String window) {
        Button b = new Button(this);
        b.setText(text);
        b.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                event(window + " click");
                if (v == open && "opened".equals(name())) {
                    // a dialog opened by a gesture: the click that follows the one that opened it
                    LoggedDialog d = dialog(Main.this);
                    ready(d.button, 0, 0);
                }
            }
        });
        return b;
    }

    /** A shown AlertDialog-themed dialog with one button, its window logging its events. */
    static LoggedDialog dialog(Context context) {
        final LoggedDialog d = new LoggedDialog(context);
        d.setCanceledOnTouchOutside(true);
        d.setMessage("popups");
        d.button = new Button(context);
        d.button.setText("dialog");
        d.button.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                event("dialog click");
            }
        });
        d.setView(d.button);
        d.setOnCancelListener(new DialogInterface.OnCancelListener() {
            @Override
            public void onCancel(DialogInterface unused) {
                event("dialog cancel");
                // the dialog's dismiss must leave the activity clickable: click its button next
                if ("resized".equals(name()) || "grabbed".equals(name())) {
                    ready(main.open, 0, 0);
                }
            }
        });
        d.show();
        CLOSE.add(new Runnable() {
            @Override
            public void run() {
                d.dismiss();
            }
        });
        return d;
    }

    static final class LoggedDialog extends AlertDialog {
        Button button;

        LoggedDialog(Context context) {
            super(context);
        }

        @Override
        public boolean dispatchTouchEvent(MotionEvent e) {
            touched("dialog", e);
            return super.dispatchTouchEvent(e);
        }
    }

    /** An unshown PopupWindow of one button, its window logging its events. */
    private PopupWindow popup(boolean focusable) {
        final PopupWindow p = new PopupWindow(button("popup", "popup"), 320, 160, focusable);
        p.setAnimationStyle(0);
        p.setTouchInterceptor(new View.OnTouchListener() {
            @Override
            public boolean onTouch(View v, MotionEvent e) {
                if (e.getActionMasked() == MotionEvent.ACTION_CANCEL && "scroll-leave".equals(name())) {
                    event("popup cancel");
                }
                touched("popup", e);
                return false;
            }
        });
        p.setOnDismissListener(new PopupWindow.OnDismissListener() {
            @Override
            public void onDismiss() {
                if (scene < SCENES.length && !closing) {
                    event("popup dismiss");
                    // the scroll scenes: the outside click dismissed the popup, the activity is still clickable
                    if (name().startsWith("scroll-")) {
                        ready(main.open, 0, 0);
                    }
                }
            }
        });
        CLOSE.add(new Runnable() {
            @Override
            public void run() {
                closing = true;
                p.dismiss();
                closing = false;
            }
        });
        return p;
    }

    private boolean closing;

    private void show(String scene) {
        switch (scene) {
            case "opened":
                ready(open, 0, 0);
                break;
            case "outside":
                dialog(this);
                ready(null, OUTSIDE, OUTSIDE);
                break;
            case "popup": {
                PopupWindow p = popup(true);
                p.showAtLocation(root, Gravity.CENTER, 0, 0);
                ready(p.getContentView(), 0, 0);
                break;
            }
            case "popup-outside":
                popup(true).showAtLocation(root, Gravity.CENTER, 0, 0);
                ready(null, OUTSIDE, OUTSIDE);
                break;
            case "watch": {
                // not focusable, so not touch modal (LayoutParams.isModal): the outside click is the activity's, and FLAG_WATCH_OUTSIDE_TOUCH tells the popup
                PopupWindow p = popup(false);
                p.setOutsideTouchable(true);
                p.showAtLocation(root, Gravity.CENTER, 0, 0);
                ready(null, OUTSIDE, OUTSIDE);
                break;
            }
            case "update": {
                // added untouchable, made touchable by a relayout: the dispatcher follows the window's current flags
                final PopupWindow p = popup(true);
                p.setTouchable(false);
                p.showAtLocation(root, Gravity.CENTER, 0, 0);
                HANDLER.postDelayed(new Runnable() {
                    @Override
                    public void run() {
                        p.setTouchable(true);
                        p.update();
                        ready(p.getContentView(), 0, 0);
                    }
                }, SETTLE_MS);
                break;
            }
            case "early":
                startActivity(new Intent(this, Early.class));
                break;
            case "under": {
                // a sub-window of the activity's window, added after the dialog: WindowManager keeps it with its parent, below the dialog
                LoggedDialog d = dialog(this);
                PopupWindow p = popup(false);
                p.showAtLocation(root, Gravity.CENTER, 0, 0);
                ready(d.button, 0, 0);
                break;
            }
            case "hidden": {
                // an invisible window takes no input
                final LoggedDialog d = dialog(this);
                HANDLER.postDelayed(new Runnable() {
                    @Override
                    public void run() {
                        d.hide();
                        ready(null, OUTSIDE, OUTSIDE);
                    }
                }, SETTLE_MS);
                break;
            }
            case "region": {
                // the dialog leaves only a 1x1 corner of itself touchable (AttachedSurfaceControl.setTouchableRegion): a click on its button falls to the activity
                final LoggedDialog d = dialog(this);
                HANDLER.postDelayed(new Runnable() {
                    @Override
                    public void run() {
                        d.getWindow().getDecorView().getRootSurfaceControl().setTouchableRegion(new Region(new Rect(0, 0, 1, 1)));
                        ready(d.button, 0, 0);
                    }
                }, SETTLE_MS);
                break;
            }
            case "resized":
                // the harness shrinks the window under the dialog; onConfigurationChanged then asks for the outside click
                dialog(this);
                Log.i(TAG, "popups resize " + RESIZED_WIDTH + " " + RESIZED_HEIGHT);
                HANDLER.postDelayed(END, LOST_MS);
                break;
            case "grabbed":
                // the desktop takes the pointer mid-press (an interactive resize): no release follows. A point of the bare activity, outside its button
                Log.i(TAG, "popups grab " + OUTSIDE + " " + OUTSIDE);
                HANDLER.postDelayed(END, LOST_MS);
                break;
            case "scroll-wheel":
            case "scroll-finger":
            case "scroll-lost":
            case "scroll-leave": {
                // scroll over a popup, then the outside click that dismisses it
                PopupWindow p = popup(true);
                p.showAtLocation(root, Gravity.CENTER, 0, 0);
                scrollThenReady(scene.substring("scroll-".length()), p.getContentView(), null, OUTSIDE, OUTSIDE);
                break;
            }
            default:
                throw new IllegalStateException(scene);
        }
    }
}
