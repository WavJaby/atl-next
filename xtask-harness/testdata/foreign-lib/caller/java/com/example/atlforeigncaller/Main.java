// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlforeigncaller;

import android.app.Activity;
import android.content.Context;
import android.os.Build;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;
import dalvik.system.BaseDexClassLoader;
import dalvik.system.DelegateLastClassLoader;
import dalvik.system.DexClassLoader;
import dalvik.system.PathClassLoader;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.reflect.InvocationTargetException;
import java.util.Collections;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import java.util.zip.ZipOutputStream;

/**
 * `xtask test foreign-lib` (foreign_lib.rs reads the AtlForeignLib lines): one line per place of the library and kind of loader, `<place> <kind>: value <n>` or `<place> <kind>: failed <error>`.
 * Each kind makes a fresh loader over the owner's APK, so each load goes through a namespace of its own.
 */
public class Main extends Activity {
    private static final String TAG = "AtlForeignLib";
    private static final String OWNER = "com.example.atlforeignowner";

    private static final ClassLoader BOOT = Activity.class.getClassLoader();

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Log.i(TAG, "abi " + (Process.is64Bit() ? Build.SUPPORTED_64_BIT_ABIS : Build.SUPPORTED_32_BIT_ABIS)[0] + " arch " + System.getProperty("os.arch"));
        try {
            Context context = createPackageContext(OWNER, Context.CONTEXT_INCLUDE_CODE | Context.CONTEXT_IGNORE_SECURITY);
            String apk = context.getApplicationInfo().sourceDir;
            String found = ((BaseDexClassLoader) context.getClassLoader()).findLibrary("atlforeign-bare");
            Log.i(TAG, "library " + found);
            String stored = found.substring(0, found.lastIndexOf('/'));
            run("stored context", context.getClassLoader(), "atlforeign-context");
            Log.i(TAG, "invocation: " + context.getClassLoader().loadClass(OWNER + ".Lib").getMethod("invocation").invoke(null));
            String environment = (String) context.getClassLoader().loadClass(OWNER + ".Lib").getMethod("environment").invoke(null);
            for (String line : environment.split("\n")) {
                Log.i(TAG, "env " + line);
            }
            loaders("stored", apk, stored);
            loaders("extracted", apk, extracted(apk, stored));
            run("stored compressed", new PathClassLoader(apk, stored, BOOT), deflated(found));
        } catch (Throwable e) {
            Log.i(TAG, "stopped " + e, e);
        }
        Log.i(TAG, "done");
        finish(); // Theme.NoDisplay requires it before onResume
    }

    /** One load per kind of loader over `apk`, the libraries in `dir`. Each kind has its own library: ART opens one path in one class loader only (JavaVMExt::LoadNativeLibrary). */
    private void loaders(String place, String apk, String dir) {
        run(place + " path", new PathClassLoader(apk, dir, BOOT), "atlforeign-path");
        run(place + " dex", new DexClassLoader(apk, null, dir, BOOT), "atlforeign-dex");
        run(place + " last", new DelegateLastClassLoader(apk, dir, BOOT), "atlforeign-last");
        run(place + " app-child", new DelegateLastClassLoader(apk, dir, getClassLoader()), "atlforeign-app-child");
        run(place + " system-child", new DelegateLastClassLoader(apk, dir, ClassLoader.getSystemClassLoader()), "atlforeign-system-child");
        // names no library path; its load, whatever its result, gives it a namespace, which a loader below it inherits from
        ClassLoader bare = new PathClassLoader(apk, BOOT);
        run(place + " bare", bare, dir + "/libatlforeign-bare.so");
        run(place + " bare-child", new DelegateLastClassLoader(apk, dir, bare), "atlforeign-bare-child");
    }

    private static void run(String what, ClassLoader loader, String library) {
        String result;
        try {
            result = "value " + load(loader, library);
        } catch (InvocationTargetException e) {
            result = "failed " + e.getCause();
        } catch (Throwable e) {
            result = "failed " + e;
        }
        Log.i(TAG, what + ": " + result);
    }

    private static int load(ClassLoader loader, String library) throws Exception {
        return (Integer) loader.loadClass(OWNER + ".Lib").getMethod("load", String.class).invoke(null, library);
    }

    /** The libraries of `stored` (`<apk>!/<dir>`) copied to files of this app's own, in `lib/<isa>/` as an install lays them out; their dir. */
    private String extracted(String apk, String stored) throws Exception {
        File dir = new File(getFilesDir(), "lib/" + new File(getApplicationInfo().nativeLibraryDir).getName());
        dir.mkdirs();
        String prefix = stored.substring(stored.indexOf("!/") + 2) + "/";
        try (ZipFile in = new ZipFile(apk)) {
            for (ZipEntry e : Collections.list(in.entries())) {
                if (e.getName().startsWith(prefix)) {
                    try (InputStream lib = in.getInputStream(e);
                            OutputStream out = new FileOutputStream(new File(dir, e.getName().substring(prefix.length())))) {
                        copy(lib, out);
                    }
                }
            }
        }
        return dir.getPath();
    }

    /** The library `<apk>!/<entry>` copied into a zip of this app's own, compressed; its path there. */
    private String deflated(String library) throws Exception {
        int at = library.indexOf("!/");
        String entry = library.substring(at + 2);
        File zip = new File(getFilesDir(), "deflated.zip");
        try (ZipFile in = new ZipFile(library.substring(0, at));
                InputStream lib = in.getInputStream(in.getEntry(entry));
                ZipOutputStream out = new ZipOutputStream(new FileOutputStream(zip))) {
            out.putNextEntry(new ZipEntry(entry));
            copy(lib, out);
            out.closeEntry();
        }
        return zip + "!/" + entry;
    }

    private static void copy(InputStream in, OutputStream out) throws Exception {
        byte[] buf = new byte[8192];
        for (int n; (n = in.read(buf)) > 0; ) {
            out.write(buf, 0, n);
        }
    }
}
