// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlrgb565;

import android.app.Activity;
import android.opengl.GLES20;
import android.opengl.GLSurfaceView;
import android.os.Bundle;
import android.util.Log;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;

import javax.microedition.khronos.egl.EGL10;
import javax.microedition.khronos.egl.EGLConfig;
import javax.microedition.khronos.egl.EGLContext;
import javax.microedition.khronos.egl.EGLDisplay;
import javax.microedition.khronos.opengles.GL10;

/**
 * RGB565 fixture: an ES 2 GLSurfaceView whose config request is exact 5/6/5/0 with 16-bit depth (GLSurfaceView's ComponentSizeChooser, as cocos2d-x's setEGLConfigChooser(5, 6, 5, 0, 16, 0)), so the window's buffers are RGB_565.
 * Fixed-function-free and shader-free: glClear under glScissor draws every probe region.
 * Logs `AtlRgb565: config r=5 g=6 b=5 a=0 depth=16` (the chosen config's sizes), `AtlRgb565: surface WxH`, then after the first frame reads back {@link #PROBES}: `AtlRgb565: readback pass` or one `AtlRgb565: readback FAIL ...` line per wrong pixel.
 */
public class Main extends Activity {
    static final String TAG = "AtlRgb565";

    /**
     * Expected pixels, derived from the scene in {@link Renderer#onDrawFrame}, not by running it; GL's window origin is the bottom-left.
     * Every colour is exactly representable in RGB565 (a channel of 5 bits n expands to (n << 3) | (n >> 2), of 6 bits to (n << 2) | (n >> 4)), so the 565 buffer, the readback and the picture agree whichever tier presents the window:
     * - background (66, 130, 198): 8/31, 32/63, 24/31 -> 66, 130, 198; the three channels differ, so a swapped red/blue or a shifted green shows.
     * - (8, 8) in the red square (0, 0, 16, 16); (24, 8) in the green square (16, 0, 16, 16); (8, 24) in the blue square (0, 16, 16, 16); (24, 24) in the white square (16, 16, 16, 16); (56, 56) in the background only.
     */
    static final int[][] PROBES = {
        {8, 8, 0xff0000ff},
        {24, 8, 0x00ff00ff},
        {8, 24, 0x0000ffff},
        {24, 24, 0xffffffff},
        {56, 56, 0x4282c6ff},
    };

    /** Per-channel slack: the clear colour goes float -> unorm -> 565 -> unorm8, its rounding left to the implementation (ES 2.0 2.1.2, 4.2.3). */
    static final int SLACK = 1;

    static boolean matches(int got, int want) {
        for (int shift = 0; shift < 32; shift += 8) {
            if (Math.abs(((got >>> shift) & 0xff) - ((want >>> shift) & 0xff)) > SLACK) {
                return false;
            }
        }
        return true;
    }

    static void square(int x, int y, float r, float g, float b) {
        GLES20.glScissor(x, y, 16, 16);
        GLES20.glClearColor(r, g, b, 1f);
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT);
    }

    static final class Renderer implements GLSurfaceView.Renderer {
        private final ByteBuffer pixel = ByteBuffer.allocateDirect(4).order(ByteOrder.nativeOrder());
        private boolean checked;

        @Override
        public void onSurfaceCreated(GL10 gl, EGLConfig config) {
            EGL10 egl = (EGL10) EGLContext.getEGL();
            EGLDisplay display = egl.eglGetDisplay(EGL10.EGL_DEFAULT_DISPLAY);
            Log.i(TAG, String.format("config r=%d g=%d b=%d a=%d depth=%d",
                size(egl, display, config, EGL10.EGL_RED_SIZE), size(egl, display, config, EGL10.EGL_GREEN_SIZE),
                size(egl, display, config, EGL10.EGL_BLUE_SIZE), size(egl, display, config, EGL10.EGL_ALPHA_SIZE),
                size(egl, display, config, EGL10.EGL_DEPTH_SIZE)));
        }

        private static int size(EGL10 egl, EGLDisplay display, EGLConfig config, int attribute) {
            int[] value = new int[1];
            return egl.eglGetConfigAttrib(display, config, attribute, value) ? value[0] : -1;
        }

        @Override
        public void onSurfaceChanged(GL10 gl, int width, int height) {
            Log.i(TAG, "surface " + width + "x" + height);
        }

        @Override
        public void onDrawFrame(GL10 gl) {
            GLES20.glDisable(GLES20.GL_SCISSOR_TEST);
            GLES20.glClearColor(66 / 255f, 130 / 255f, 198 / 255f, 1f);
            GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT);
            GLES20.glEnable(GLES20.GL_SCISSOR_TEST);
            square(0, 0, 1f, 0f, 0f);
            square(16, 0, 0f, 1f, 0f);
            square(0, 16, 0f, 0f, 1f);
            square(16, 16, 1f, 1f, 1f);
            if (checked) {
                return;
            }
            checked = true;
            int error = GLES20.glGetError();
            if (error != GLES20.GL_NO_ERROR) {
                Log.e(TAG, String.format("readback FAIL gl error 0x%x", error));
                return;
            }
            int bad = 0;
            for (int[] p : PROBES) {
                pixel.position(0);
                GLES20.glReadPixels(p[0], p[1], 1, 1, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, pixel);
                int got = ((pixel.get(0) & 0xff) << 24) | ((pixel.get(1) & 0xff) << 16) | ((pixel.get(2) & 0xff) << 8) | (pixel.get(3) & 0xff);
                if (!matches(got, p[2])) {
                    bad++;
                    Log.e(TAG, String.format("readback FAIL (%d,%d): got %08x want %08x", p[0], p[1], got, p[2]));
                }
            }
            if (bad == 0) {
                Log.i(TAG, "readback pass");
            }
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        GLSurfaceView view = new GLSurfaceView(this);
        view.setEGLContextClientVersion(2);
        // exact 5/6/5/0 + 16-bit depth: the request cocos2d-x makes; the chooser throws "No config chosen" when no RGB565 config is listed
        view.setEGLConfigChooser(5, 6, 5, 0, 16, 0);
        view.setRenderer(new Renderer());
        view.setRenderMode(GLSurfaceView.RENDERMODE_WHEN_DIRTY);
        setContentView(view);
    }
}
