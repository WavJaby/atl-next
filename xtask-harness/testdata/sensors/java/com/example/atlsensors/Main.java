// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlsensors;

import android.app.Activity;
import android.content.pm.PackageManager;
import android.hardware.Sensor;
import android.hardware.SensorEvent;
import android.hardware.SensorEventListener;
import android.hardware.SensorManager;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;

/**
 * The sensors gate's app (xtask-harness/src/sensors.rs reads its `AtlSensors` lines).
 * onCreate: "start" (the gate times the lookup from it), "lookup ms=" how long getSystemService + getDefaultSensor(TYPE_ACCELEROMETER) took, then "list n=" the sensor count.
 * Then "feature accelerometer=<hasSystemFeature(FEATURE_SENSOR_ACCELEROMETER)>".
 * No accelerometer: "default null register=<registerListener result>", then "done".
 * One: "default name=... type=... stringType=... minDelay=...", registerListener(GAME), one "event ts=<timestamp> now=<elapsedRealtimeNanos> v=<x>,<y>,<z>" line per event of the wait, then unregisterListener and "done events=<n>".
 * The wait is WAIT_MS, or TILT_WAIT_MS for the key tilt's injected accelerometer (INJECTED), so the gate sees the keys its script holds.
 */
public class Main extends Activity implements SensorEventListener {
    private static final String TAG = "AtlSensors";
    /** Two of the services' 1 s rate windows (sensor.rs RATE_WINDOW) and a margin, the second wholly past the ~0.5 s of scans one raw read brings from the maintainer's laptop (iio/buffer.rs BURST_MS). A stalled stream shows in their `accelerometer rate:` lines (fresh samples), not in the event count: the services repeat the last sample. */
    private static final long WAIT_MS = 3000;
    /** atl-services sensor.rs INJECTED_NAME. */
    private static final String INJECTED = "ATL injected accelerometer";
    /** Longer than the gate's tilt script (sensors.rs TILT_SCRIPT) from the first frame. */
    private static final long TILT_WAIT_MS = 16000;

    private SensorManager manager;
    private int events;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Log.i(TAG, "start");
        long t0 = SystemClock.elapsedRealtime();
        manager = (SensorManager) getSystemService(SENSOR_SERVICE);
        Sensor accel = manager.getDefaultSensor(Sensor.TYPE_ACCELEROMETER);
        Log.i(TAG, "lookup ms=" + (SystemClock.elapsedRealtime() - t0));
        Log.i(TAG, "list n=" + manager.getSensorList(Sensor.TYPE_ALL).size());
        Log.i(TAG, "feature accelerometer=" + getPackageManager().hasSystemFeature(PackageManager.FEATURE_SENSOR_ACCELEROMETER));
        if (accel == null) {
            Log.i(TAG, "default null register=" + manager.registerListener(this, null, SensorManager.SENSOR_DELAY_GAME));
            Log.i(TAG, "done");
            return;
        }
        Log.i(TAG, "default name=" + accel.getName() + " type=" + accel.getType() + " stringType=" + accel.getStringType() + " minDelay=" + accel.getMinDelay());
        Log.i(TAG, "register=" + manager.registerListener(this, accel, SensorManager.SENSOR_DELAY_GAME));
        // no lambda: the boot classpath has no LambdaMetafactory for javac
        new Handler(Looper.getMainLooper()).postDelayed(new Runnable() {
            @Override
            public void run() {
                manager.unregisterListener(Main.this);
                Log.i(TAG, "done events=" + events);
            }
        }, INJECTED.equals(accel.getName()) ? TILT_WAIT_MS : WAIT_MS);
    }

    @Override
    public void onSensorChanged(SensorEvent e) {
        events++;
        Log.i(TAG, "event ts=" + e.timestamp + " now=" + SystemClock.elapsedRealtimeNanos() + " v=" + e.values[0] + "," + e.values[1] + "," + e.values[2]);
    }

    @Override
    public void onAccuracyChanged(Sensor sensor, int accuracy) {}
}
