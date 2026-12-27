// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlforeignowner;

/** Run by the caller's process through a class loader over this APK: the load is this class's own, so its loader's namespace takes it. */
public final class Lib {
    private Lib() {}

    /** Loads `library`: a path by `System.load`, a name by `System.loadLibrary`; then calls into it. */
    public static int load(String library) {
        if (library.startsWith("/")) {
            System.load(library);
        } else {
            System.loadLibrary(library);
        }
        return value();
    }

    private static native int value();

    /** What libnativehelper's invocation API answers this process (atl_foreign.c); after a `load`. */
    public static native String invocation();
}
