// SPDX-License-Identifier: AGPL-3.0-or-later
// The Application of `xtask test zygote`'s broker stage (xtask-harness/src/zygote/app.rs), never shipped. On the boot class path, so its package needs no code: ActivityThread.handleBindApplication finds it through the package's class loader's parent.
package com.example.atltest;

import android.app.Application;
import android.os.Process;

public final class ZygoteBind extends Application {
    @Override
    public void onCreate() {
        long nanos = System.nanoTime();
        super.onCreate();
        StackTraceElement[] stack = Thread.currentThread().getStackTrace();
        StackTraceElement bottom = stack[stack.length - 1];
        System.out.println("zygote-bind: nanos=" + nanos
                + " bind_ms=" + Process.getStartUptimeMillis() + " package=" + getPackageName() + " uid="
                + Process.myUid() + " pid=" + Process.myPid() + " bottom=" + bottom.getClassName()
                + "." + bottom.getMethodName());
    }
}
