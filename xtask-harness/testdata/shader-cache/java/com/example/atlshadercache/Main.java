// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlshadercache;

import android.app.Activity;
import android.content.Intent;
import android.opengl.EGL14;
import android.opengl.EGLConfig;
import android.opengl.EGLContext;
import android.opengl.EGLDisplay;
import android.opengl.EGLSurface;
import android.opengl.GLES20;
import android.os.Bundle;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.util.Log;

import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.FloatBuffer;
import java.util.Arrays;
import java.util.TreeSet;

/**
 * Logs what the process finds in the host GL driver's cache dir before any GL, which cache variables its environment has, and the pixel one GLES2 program draws; then leaves a file named as its package in the
 * dir and hands over to package `two`, which logs `done`. The driver's own cache lines (Mesa's `MESA_GLSL=cache_info`) go to the same log through stderr.
 */
public class Main extends Activity {
    private static final String TAG = "AtlShaderCache";
    private static final String BASE = "com.example.atlshadercache.";
    private static final File CACHE = new File("/data/.cache");
    private static final String VERTEX = "attribute vec2 p;\nvoid main() { gl_Position = vec4(p, 0.0, 1.0); }\n";
    private static final String FRAGMENT = "precision mediump float;\nuniform vec4 c;\nvoid main() { gl_FragColor = c.bgra; }\n";

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Log.i(TAG, "before " + names(CACHE.list()));
        TreeSet<String> vars = new TreeSet<>();
        for (String k : System.getenv().keySet()) {
            if (k.contains("CACHE") || k.equals("HOME")) vars.add(k + "=" + System.getenv(k));
        }
        Log.i(TAG, "env " + names(vars.toArray(new String[0])));
        Log.i(TAG, "pixel " + draw());
        try {
            Log.i(TAG, "marker " + new File(CACHE, getPackageName()).createNewFile());
        } catch (IOException e) {
            Log.i(TAG, "marker " + e.getMessage());
        }
        saveProfile();
        if (getPackageName().equals(BASE + "one")) {
            startActivity(new Intent().setClassName(BASE + "two", BASE + "Main"));
        } else {
            Log.i(TAG, "done");
        }
        finish();
    }

    /**
     * ART's signal catcher answers SIGUSR1 with ProfileSaver::ForceProcessProfiles: the profile is written now.
     * Waited for here: after finish() nothing holds the process, and atld ends it before the save is through.
     */
    private void saveProfile() {
        File profile = new File("/data/misc/profiles/cur/0/" + getPackageName() + "/primary.prof");
        try {
            Os.kill(Os.getpid(), OsConstants.SIGUSR1);
            for (int i = 0; i < 1000 && profile.length() == 0; i++) {
                Thread.sleep(10);
            }
        } catch (ErrnoException | InterruptedException e) {
            Log.i(TAG, "profile " + e);
        }
    }

    private static String names(String[] list) {
        if (list == null) return "missing";
        if (list.length == 0) return "-";
        Arrays.sort(list);
        return String.join(" ", list);
    }

    private static int shader(int type, String source) {
        int s = GLES20.glCreateShader(type);
        GLES20.glShaderSource(s, source);
        GLES20.glCompileShader(s);
        return s;
    }

    /** The centre pixel of a 16x16 pbuffer the program filled, as r,g,b,a: uniform (64, 128, 192, 255) / 255 swizzled to bgra = 192,128,64,255. */
    private static String draw() {
        EGLDisplay d = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY);
        int[] v = new int[2];
        if (!EGL14.eglInitialize(d, v, 0, v, 1)) return "no display";
        EGLConfig[] config = new EGLConfig[1];
        int[] attrs = {EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT, EGL14.EGL_SURFACE_TYPE, EGL14.EGL_PBUFFER_BIT,
            EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8, EGL14.EGL_ALPHA_SIZE, 8, EGL14.EGL_NONE};
        if (!EGL14.eglChooseConfig(d, attrs, 0, config, 0, 1, v, 0) || v[0] != 1) return "no config";
        EGLContext c = EGL14.eglCreateContext(d, config[0], EGL14.EGL_NO_CONTEXT, new int[] {EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE}, 0);
        EGLSurface s = EGL14.eglCreatePbufferSurface(d, config[0], new int[] {EGL14.EGL_WIDTH, 16, EGL14.EGL_HEIGHT, 16, EGL14.EGL_NONE}, 0);
        if (!EGL14.eglMakeCurrent(d, s, s, c)) return "no context";
        Log.i(TAG, "renderer " + GLES20.glGetString(GLES20.GL_RENDERER));
        int prog = GLES20.glCreateProgram();
        GLES20.glAttachShader(prog, shader(GLES20.GL_VERTEX_SHADER, VERTEX));
        GLES20.glAttachShader(prog, shader(GLES20.GL_FRAGMENT_SHADER, FRAGMENT));
        GLES20.glLinkProgram(prog);
        GLES20.glUseProgram(prog);
        GLES20.glUniform4f(GLES20.glGetUniformLocation(prog, "c"), 64 / 255f, 128 / 255f, 192 / 255f, 1f);
        FloatBuffer strip = ByteBuffer.allocateDirect(8 * 4).order(ByteOrder.nativeOrder()).asFloatBuffer();
        strip.put(new float[] {-1, -1, 1, -1, -1, 1, 1, 1}).position(0);
        int p = GLES20.glGetAttribLocation(prog, "p");
        GLES20.glEnableVertexAttribArray(p);
        GLES20.glVertexAttribPointer(p, 2, GLES20.GL_FLOAT, false, 0, strip);
        GLES20.glViewport(0, 0, 16, 16);
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4);
        ByteBuffer px = ByteBuffer.allocateDirect(4);
        GLES20.glReadPixels(8, 8, 1, 1, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, px);
        return (px.get(0) & 0xff) + "," + (px.get(1) & 0xff) + "," + (px.get(2) & 0xff) + "," + (px.get(3) & 0xff);
    }
}
