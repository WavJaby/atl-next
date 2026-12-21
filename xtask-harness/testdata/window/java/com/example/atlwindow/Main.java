// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlwindow;

import android.app.Activity;
import android.app.ActivityManager;
import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.Rect;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;
import android.os.Process;
import android.util.Log;
import android.view.Choreographer;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;

/**
 * The window gate: `xtask test window` (xtask-harness/src/window.rs) waits for the onResume line.
 * The content view paints four solid quadrants and no text: top-left red, top-right green, bottom-left blue, bottom-right white (the frames stage checks these pixels).
 * After onResume the activity takes FRAME_CALLBACKS Choreographer frame callbacks, each logging its frame time (the frames stage checks the cadence).
 * Each touch the content view gets is logged (the input stage checks it against the injected pointer script).
 * Each layout of the content view logs its size, the window's and the display's bounds and screenWidthDp (the resize stage checks them against the configures it injects).
 * Each marker is logged once, when it is first reached.
 */
public class Main extends Activity {
    static final String TAG = "AtlWindow";
    /** The window's title: the compositor's layer name, by which the frames stage finds the first frame (xtask-harness/src/window.rs WINDOW_TITLE). */
    static final String WINDOW_TITLE = "AtlWindowFixture";
    /** The TaskDescription label set after the first draw: the desktop window's title must become it (xtask-harness/src/window.rs TASK_LABEL). */
    static final String TASK_LABEL = "ATL task description";
    /** Frame callbacks per run (xtask-harness/src/window.rs FRAME_CALLBACKS). */
    static final int FRAME_CALLBACKS = 31;
    /** The compositor registry's name and descriptor, and its GET_COMPOSER code (atl-services compositor_registry.rs). */
    static final String COMPOSER_REGISTRY = "atl.compositor_registry";
    static final String COMPOSER_REGISTRY_DESCRIPTOR = "atl.ICompositorRegistry";
    static final int GET_COMPOSER = 5;
    /** REMOVE_TASK (compositor_registry.rs) and the Task it names for the foreign-close probe: Integer.MAX_VALUE, a valid Task number the services never reach in one run, so no Task of this uid. */
    static final int REMOVE_TASK = 6;
    static final int FOREIGN_TASK = Integer.MAX_VALUE;
    /** The activity meta-data whose int value the activity requests with setRequestedOrientation (window-orientation; xtask-harness/src/window.rs stage orientation). */
    static final String REQUEST_ORIENTATION = "atl.requestOrientation";
    /** The activity meta-data that makes the first instance start the watch process (Watch, `:watch`; window-move, xtask-harness/src/window/move_output.rs `watch`). */
    static final String WATCH_PROCESS = "atl.watchProcess";
    /** The timeout sub-gate's delay (capture.rs `timeout`, armed by F11): the destroy waits this long, past KILL_TASK_PROCESSES_TIMEOUT (activity.rs, 1000 ms), so the services' timer ends the process first. */
    static final long DESTROY_DELAY_MS = 5000L;

    private int frameCallbacks;
    /** Set by armDestroyDelay (F11): the next onDestroy of this instance waits DESTROY_DELAY_MS. Only the timeout sub-gate presses F11, on the window it relaunched. */
    private boolean destroyDelayed;
    /** The saved-state key holding the density this instance had: a relaunch at another density starts Moved. */
    static final String SAVED_DPI = "atl.dpi";
    /** This instance's density at its create. */
    private int createdDpi;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Log.i(TAG, "onCreate reached");
        logDensity("created", getResources().getConfiguration());
        logProcessConfiguration("created");
        logInitialDensity();
        logPhysicalDpi();
        // the title reaches the window's attributes only through them: Window.setTitle leaves the default (the component name)
        WindowManager.LayoutParams attrs = getWindow().getAttributes();
        attrs.setTitle(WINDOW_TITLE);
        getWindow().setAttributes(attrs);
        setContentView(new Quadrants(this));
        requestOrientation();
        // the first instance of the move stage: a second process runs before the move and must hear it with its own SurfaceFlinger already changed (Watch)
        Bundle meta = ownMetaData();
        if (savedInstanceState == null && meta != null && meta.getBoolean(WATCH_PROCESS)) {
            startService(new android.content.Intent(this, Watch.class));
        }
        // a relaunch for a density change (the move stage): a new process starts now, after the monitor moved, and logs the display it got (Moved)
        createdDpi = getResources().getConfiguration().densityDpi;
        if (savedInstanceState != null && savedInstanceState.getInt(SAVED_DPI, createdDpi) != createdDpi) {
            startService(new android.content.Intent(this, Moved.class));
        }
    }

    @Override
    protected void onSaveInstanceState(Bundle outState) {
        super.onSaveInstanceState(outState);
        // the density at create: by the relaunch's save the resources already hold the new configuration
        outState.putInt(SAVED_DPI, createdDpi);
    }

    /** Manifest meta-data REQUEST_ORIENTATION on this activity (window-orientation): setRequestedOrientation with its value at the first create, then the request read back (orientation stage). */
    /** This activity's manifest meta-data; null when it has none or its info is unreadable. */
    private Bundle ownMetaData() {
        try {
            return getPackageManager().getActivityInfo(getComponentName(), android.content.pm.PackageManager.GET_META_DATA).metaData;
        } catch (android.content.pm.PackageManager.NameNotFoundException e) {
            Log.w(TAG, "own activity info: " + e);
            return null;
        }
    }

    private void requestOrientation() {
        Bundle meta = ownMetaData();
        if (meta == null || !meta.containsKey(REQUEST_ORIENTATION)) {
            return;
        }
        int wanted = meta.getInt(REQUEST_ORIENTATION);
        if (getRequestedOrientation() != wanted) {
            setRequestedOrientation(wanted);
        }
        Log.i(TAG, "requested orientation set=" + wanted + " get=" + getRequestedOrientation());
    }

    /** A start that reused this instance (singleTop in window-start): the start-finish stage's new-intent sub-gate reads this line. */
    @Override
    protected void onNewIntent(android.content.Intent intent) {
        super.onNewIntent(intent);
        Log.i(TAG, "onNewIntent reached again=" + intent.getBooleanExtra("again", false));
    }

    /* The lifecycle after the desktop's close (capture stage `destroy`): AOSP's removeTask runs pause, stop, destroy in this order before the process ends. */
    @Override
    protected void onPause() {
        super.onPause();
        Log.i(TAG, "onPause reached");
    }

    @Override
    protected void onStop() {
        super.onStop();
        Log.i(TAG, "onStop reached");
    }

    @Override
    protected void onDestroy() {
        super.onDestroy();
        if (destroyDelayed) {
            Log.i(TAG, "onDestroy delayed ms=" + DESTROY_DELAY_MS);
            try {
                Thread.sleep(DESTROY_DELAY_MS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        Log.i(TAG, "onDestroy reached");
    }

    @Override
    protected void onResume() {
        super.onResume();
        Log.i(TAG, "onResume reached");
        // the virtual keyboard's ground truth (PhoneWindow.preparePanel loads this map on every resume)
        KeyCharacterMap map = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
        int keyA = map.get(KeyEvent.KEYCODE_A, 0);
        Log.i(TAG, "keymap keyboardType=" + map.getKeyboardType() + " keyA=" + (char) keyA
                + (keyA == 'a' ? " ok" : " wrong"));
        postFrame();
        logComposer();
    }

    /**
     * The capture stage's refusal probe (xtask-harness/src/window/capture.rs, sub-gate refused): this process is an app, so the registry must refuse its
     * GET_COMPOSER with SECURITY. The call is the registry's own transaction, the interface token then the package, and the reply starts with
     * the exception header, which Parcel.readException raises as SecurityException. One line: the status and the uid.
     */
    private void logComposer() {
        String status;
        try {
            // ServiceManager is hidden from the SDK stubs this build compiles against: reflection on its greylisted getService
            IBinder registry = (IBinder) Class.forName("android.os.ServiceManager")
                    .getMethod("getService", String.class).invoke(null, COMPOSER_REGISTRY);
            Parcel data = Parcel.obtain();
            Parcel reply = Parcel.obtain();
            try {
                data.writeInterfaceToken(COMPOSER_REGISTRY_DESCRIPTOR);
                data.writeString(getPackageName());
                registry.transact(GET_COMPOSER, data, reply, 0);
                reply.readException();
                status = "ok";
            } finally {
                data.recycle();
                reply.recycle();
            }
        } catch (SecurityException e) {
            status = "SECURITY";
        } catch (Exception e) {
            status = "error";
            Log.w(TAG, "composer GET_COMPOSER failed: " + e);
        }
        Log.i(TAG, "composer GET_COMPOSER status=" + status + " uid=" + Process.myUid());
    }

    /** F12 is the capture stage's trigger for the foreign-close probe; no other stage presses it, so no other stage sends the probe. F11 arms the timeout sub-gate's delayed onDestroy (armDestroyDelay). */
    /** Every key the app receives, for the overlay chord gate (xtask-harness window/overlay.rs): the chord's F12 must never appear here. */
    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        Log.i(TAG, "key " + keyCode + " down");
        return super.onKeyDown(keyCode, event);
    }

    @Override
    public boolean onKeyUp(int keyCode, KeyEvent event) {
        Log.i(TAG, "key " + keyCode + " up");
        if (keyCode == KeyEvent.KEYCODE_F12) {
            removeForeignTask();
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_F11) {
            armDestroyDelay();
            return true;
        }
        return super.onKeyUp(keyCode, event);
    }

    /** The timeout sub-gate's switch (capture.rs `timeout`): the next onDestroy waits DESTROY_DELAY_MS. Logged once armed; the sub-gate waits for that line. */
    void armDestroyDelay() {
        destroyDelayed = true;
        Log.i(TAG, "destroy delay armed");
    }

    /**
     * The capture stage's foreign-close probe (capture.rs, sub-gate foreign; its trigger is F12, onKeyUp): REMOVE_TASK naming FOREIGN_TASK, a Task this uid does not own, must be refused by the registry
     * (PERMISSION_DENIED, counted in the services log). The reply carries a status only, so the line here records that the call was made; the verdict is the services' count.
     */
    private void removeForeignTask() {
        String sent = "yes";
        try {
            IBinder registry = (IBinder) Class.forName("android.os.ServiceManager")
                    .getMethod("getService", String.class).invoke(null, COMPOSER_REGISTRY);
            Parcel data = Parcel.obtain();
            Parcel reply = Parcel.obtain();
            try {
                data.writeInterfaceToken(COMPOSER_REGISTRY_DESCRIPTOR);
                data.writeInt(FOREIGN_TASK);
                registry.transact(REMOVE_TASK, data, reply, 0);
            } finally {
                data.recycle();
                reply.recycle();
            }
        } catch (Exception e) {
            // a refused status may surface as an exception: the call was still made
            sent = "yes " + e.getClass().getSimpleName();
        }
        Log.i(TAG, "composer REMOVE_TASK foreign task=" + FOREIGN_TASK + " sent=" + sent);
    }

    /** A configuration change delivered without a relaunch (ActivityConfigurationChangeItem): one line each, with the screenWidthDp it now has. */
    @Override
    public void onConfigurationChanged(android.content.res.Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        Log.i(TAG, "configuration changed screenWidthDp=" + newConfig.screenWidthDp + " orientation=" + newConfig.orientation);
        logDensity("changed", newConfig);
        logProcessConfiguration("changed");
    }

    /** The process's configuration: the Application's resources and Resources.getSystem(), which AOSP keeps equal to the configuration of the activity launched last (xtask-harness/src/window.rs stage orientation). */
    private void logProcessConfiguration(String when) {
        android.content.res.Configuration app = getApplicationContext().getResources().getConfiguration();
        android.content.res.Configuration sys = android.content.res.Resources.getSystem().getConfiguration();
        Log.i(TAG, "process configuration " + when + " app=" + app.screenWidthDp + "x" + app.screenHeightDp + " appOrientation=" + app.orientation
                + " system=" + sys.screenWidthDp + "x" + sys.screenHeightDp + " systemOrientation=" + sys.orientation);
    }

    /**
     * IWindowManager.getInitialDisplayDensity(DEFAULT_DISPLAY) reached by reflection, as apps reach it (@UnsupportedAppUsage; no framework caller): WeChat compares it with the current density
     * (xtask-harness/src/window.rs stage orientation). An unanswered transaction reads as 0 in the AIDL proxy, so the value is logged, never only success.
     */
    private void logInitialDensity() {
        try {
            Object wm = Class.forName("android.view.WindowManagerGlobal").getMethod("getWindowManagerService").invoke(null);
            Object density = wm.getClass().getMethod("getInitialDisplayDensity", int.class).invoke(wm, 0);
            Log.i(TAG, "initial display density=" + density);
        } catch (ReflectiveOperationException | RuntimeException e) {
            Log.i(TAG, "initial display density error=" + (e.getCause() != null ? e.getCause() : e));
        }
    }

    /**
     * The display's physical dpi as the app reads it: getRealMetrics' xdpi / ydpi (DisplayInfo.physicalXDpi / physicalYDpi), logged as floats
     * (xtask-harness/src/window.rs physical_dpi_check). A display with no panel size reports its density.
     */
    private void logPhysicalDpi() {
        android.util.DisplayMetrics real = new android.util.DisplayMetrics();
        getWindowManager().getDefaultDisplay().getRealMetrics(real);
        Log.i(TAG, "physical dpi xdpi=" + real.xdpi + " ydpi=" + real.ydpi);
    }

    /** The density this instance sees (xtask-harness/src/window.rs move_checks): the Configuration's and the resources' DisplayMetrics, which must agree. */
    private void logDensity(String when, android.content.res.Configuration config) {
        Log.i(TAG, "density " + when + " config=" + config.densityDpi
                + " metrics=" + getResources().getDisplayMetrics().densityDpi);
        // the declared display (move_output.rs declared): sw = the application context's, the process's configuration (the Task's override in a freeform window, not the global);
        // task_sw = this activity's (its Task's); layout / task_layout = the same two configurations' screenLayout (hex); real = the display's size in px
        android.util.DisplayMetrics real = new android.util.DisplayMetrics();
        getWindowManager().getDefaultDisplay().getRealMetrics(real);
        Log.i(TAG, "size " + when
                + " sw=" + getApplicationContext().getResources().getConfiguration().smallestScreenWidthDp
                + " task_sw=" + config.smallestScreenWidthDp
                + " layout=0x" + Integer.toHexString(getApplicationContext().getResources().getConfiguration().screenLayout)
                + " task_layout=0x" + Integer.toHexString(config.screenLayout)
                + " real=" + real.widthPixels + "x" + real.heightPixels);
        logDisplay(when);
    }

    /** SurfaceFlinger's physical display id (atl-composer host.rs DISPLAY_ID): SurfaceControl's id-keyed queries take it. */
    private static final long SF_DISPLAY_ID = 1L;

    /**
     * The display as the app's two sources answer it (move_output.rs declared): info = IDisplayManager.getDisplayInfo(0) (DisplayManagerGlobal, the services) as `WxH@hz,dpi,rotation`;
     * sf = SurfaceFlinger's active mode (SurfaceControl.getDynamicDisplayInfo, the in-app compositor) as `WxH@hz,dpi`, the panel's natural size. Both @hide: reflection, as apps reach them.
     */
    static void logDisplay(String when) {
        String info;
        try {
            Object dmg = Class.forName("android.hardware.display.DisplayManagerGlobal").getMethod("getInstance").invoke(null);
            Object di = dmg.getClass().getMethod("getDisplayInfo", int.class).invoke(dmg, 0);
            Class<?> c = di.getClass();
            info = c.getField("logicalWidth").getInt(di) + "x" + c.getField("logicalHeight").getInt(di)
                    + "@" + c.getMethod("getRefreshRate").invoke(di)
                    + "," + c.getField("logicalDensityDpi").getInt(di) + "," + c.getField("rotation").getInt(di);
        } catch (ReflectiveOperationException | RuntimeException e) {
            info = "error:" + (e.getCause() != null ? e.getCause() : e);
        }
        String sf = "none";
        try {
            Object dyn = Class.forName("android.view.SurfaceControl").getMethod("getDynamicDisplayInfo", long.class).invoke(null, SF_DISPLAY_ID);
            Class<?> c = dyn.getClass();
            int active = c.getField("activeDisplayModeId").getInt(dyn);
            for (Object mode : (Object[]) c.getField("supportedDisplayModes").get(dyn)) {
                Class<?> m = mode.getClass();
                if (m.getField("id").getInt(mode) == active) {
                    sf = m.getField("width").getInt(mode) + "x" + m.getField("height").getInt(mode)
                            + "@" + m.getField("peakRefreshRate").getFloat(mode) + "," + Math.round(m.getField("xDpi").getFloat(mode));
                }
            }
        } catch (ReflectiveOperationException | RuntimeException e) {
            sf = "error:" + (e.getCause() != null ? e.getCause() : e);
        }
        Log.i(TAG, "display " + when + " info=" + info + " sf=" + sf);
    }

    /** One frame callback per vsync, FRAME_CALLBACKS in all; each logs the frame time it was given (CLOCK_MONOTONIC ns). */
    private void postFrame() {
        Choreographer.getInstance().postFrameCallback(new Choreographer.FrameCallback() {
            @Override
            public void doFrame(long frameTimeNanos) {
                frameCallbacks++;
                Log.i(TAG, "frame " + frameCallbacks + " time=" + frameTimeNanos);
                if (frameCallbacks < FRAME_CALLBACKS) {
                    postFrame();
                } else {
                    // the instance's frames are over: a display change that relaunched it has reached the in-app compositor too
                    logDisplay("settled");
                }
            }
        });
    }

    /** Four solid colours, one per quadrant; no text. */
    static class Quadrants extends View {
        private final Paint paint = new Paint();
        private boolean drawn;

        Quadrants(Context context) {
            super(context);
        }

        @Override
        protected void onDraw(Canvas canvas) {
            super.onDraw(canvas);
            if (!drawn) {
                drawn = true;
                // hardware=true: a RecordingCanvas, so hwui's RenderThread draws it (stage hwui checks this)
                Log.i(TAG, "onDraw reached hardware=" + canvas.isHardwareAccelerated());
                // the touch mode the window was added in (WMS ADD_FLAG_IN_TOUCH_MODE -> ViewRootImpl's first traversal): true on AOSP (config_defaultInTouchMode), so no focus highlight on the first frame
                Log.i(TAG, "touch-mode first-draw=" + isInTouchMode());
                // the title stage: the window was titled by the label (no TaskDescription label yet); a label set now retitles it
                post(new Runnable() {
                    @Override
                    public void run() {
                        ((Activity) getContext()).setTaskDescription(new ActivityManager.TaskDescription(TASK_LABEL));
                        Log.i(TAG, "task description set");
                    }
                });
            }
            int halfWidth = getWidth() / 2;
            int halfHeight = getHeight() / 2;
            int right = getWidth();
            int bottom = getHeight();
            paint.setStyle(Paint.Style.FILL);
            paint.setColor(Color.RED);
            canvas.drawRect(0, 0, halfWidth, halfHeight, paint);
            paint.setColor(Color.GREEN);
            canvas.drawRect(halfWidth, 0, right, halfHeight, paint);
            paint.setColor(Color.BLUE);
            canvas.drawRect(0, halfHeight, halfWidth, bottom, paint);
            paint.setColor(Color.WHITE);
            canvas.drawRect(halfWidth, halfHeight, right, bottom, paint);
        }

        /** One line per size change (xtask-harness/src/window.rs resize_checks): the content size, screenWidthDp, the window's bounds and the display's. */
        @Override
        protected void onSizeChanged(int w, int h, int oldw, int oldh) {
            super.onSizeChanged(w, h, oldw, oldh);
            WindowManager wm = getContext().getSystemService(WindowManager.class);
            Rect window = wm.getCurrentWindowMetrics().getBounds();
            Rect display = wm.getMaximumWindowMetrics().getBounds();
            Log.i(TAG, "size=" + w + "x" + h + " screenWidthDp=" + getResources().getConfiguration().screenWidthDp
                    + " window=" + window.width() + "x" + window.height()
                    + " display=" + display.width() + "x" + display.height()
                    + " orientation=" + getResources().getConfiguration().orientation);
        }

        /** Logs each touch: the action, the pointer's x and y, the pointer count (xtask-harness/src/window.rs input_check). An UP past BLOCK_MIN_X sleeps BLOCK_MS on the UI thread: the gtk stage's liveness probe expects no pong meanwhile. */
        @Override
        public boolean onTouchEvent(MotionEvent event) {
            Log.i(TAG, "touch action=" + event.getActionMasked() + " x=" + event.getX() + " y=" + event.getY() + " pointers=" + event.getPointerCount());
            if (event.getActionMasked() == MotionEvent.ACTION_UP && event.getX() > BLOCK_MIN_X) {
                try {
                    Thread.sleep(BLOCK_MS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }
            return true;
        }

        static final float BLOCK_MIN_X = 500f;
        static final long BLOCK_MS = 2000L;
    }
}
