// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlforeignowner;

import android.system.ErrnoException;
import android.system.Os;
import java.io.File;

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

    private static native String getenv(String name);

    private static native void setenv(String name, String value);

    private static native String names();

    /** The environment natively against Java's (atl_foreign.c), one `name: answer` line each; after a `load`. */
    public static String environment() throws ErrnoException {
        StringBuilder out = new StringBuilder();
        for (String name : new String[] {"EXTERNAL_STORAGE", "ANDROID_DATA"}) {
            out.append(name).append(": ").append(getenv(name)).append('\n');
        }
        for (String name : new String[] {"ANDROID_ROOT", "TMPDIR"}) {
            String value = getenv(name);
            boolean same = value != null && value.equals(System.getenv(name)) && new File(value).isDirectory();
            out.append(name).append(": ").append(same ? "Java's directory" : value + " / Java " + System.getenv(name)).append('\n');
        }
        Os.setenv("FOREIGN_LATE", "1", true);
        out.append("java setenv: ").append(getenv("FOREIGN_LATE"));
        Os.unsetenv("FOREIGN_LATE");
        out.append(' ').append(getenv("FOREIGN_LATE")).append('\n');
        setenv("FOREIGN_NATIVE", "2");
        out.append("native setenv: ").append(System.getenv("FOREIGN_NATIVE"));
        setenv("FOREIGN_NATIVE", null);
        out.append(' ').append(System.getenv("FOREIGN_NATIVE")).append('\n');
        getenv("FOREIGN_UNSET");
        String names = getenv("PATH") == null ? "" : names();
        String hidden = "";
        for (String name : names.split(" ")) {
            if (name.startsWith("ANDROID_SOCKET_atl_") || name.startsWith("ATL_") || name.startsWith("RUST_") || name.startsWith("LD_")) {
                hidden += name + " ";
            }
        }
        out.append("hidden: ").append(names.isEmpty() ? "no names" : hidden.isEmpty() ? "none" : hidden.trim()).append('\n');
        out.append("names: ").append(names()).append('\n');
        for (String path : new String[] {"/system/app", "/storage", "/sdcard", "/mnt/asec", "/data/cache"}) {
            out.append("path ").append(path).append(": ").append(new File(path).exists()).append('\n');
        }
        return out.toString();
    }
}
