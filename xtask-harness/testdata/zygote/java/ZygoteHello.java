// SPDX-License-Identifier: AGPL-3.0-or-later
// Test main of `xtask test zygote` (xtask-harness/src/zygote.rs), run in a zygote child on host ART; never shipped. On the boot class path: ZygoteInit's child path finds its main through the boot class loader.
// One line on stdout, which the gate parses: the request's tag, System.nanoTime (CLOCK_MONOTONIC, the gate's clock), the bottom stack frame, the process's pid, ppid and uid, whether the native bridge is still mapped.
import java.io.BufferedReader;
import java.io.FileReader;
import java.io.IOException;

public final class ZygoteHello {
    public static void main(String[] args) throws IOException {
        long nanos = System.nanoTime();
        StackTraceElement[] stack = Thread.currentThread().getStackTrace();
        StackTraceElement bottom = stack[stack.length - 1];
        String pid = field("/proc/self/status", "Pid:");
        String ppid = field("/proc/self/status", "PPid:");
        String uid = field("/proc/self/status", "Uid:");
        boolean bridge = false;
        try (BufferedReader r = new BufferedReader(new FileReader("/proc/self/maps"))) {
            for (String l = r.readLine(); l != null; l = r.readLine()) {
                bridge |= l.contains("libatl_native_bridge");
            }
        }
        System.out.println("zygote-hello: tag=" + (args.length > 0 ? args[0] : "") + " nanos=" + nanos
                + " bottom=" + bottom.getClassName() + "." + bottom.getMethodName() + " pid=" + pid
                + " ppid=" + ppid + " uid=" + uid + " bridge=" + bridge);
    }

    /// The first value after `key` on its line of `file`.
    private static String field(String file, String key) throws IOException {
        try (BufferedReader r = new BufferedReader(new FileReader(file))) {
            for (String l = r.readLine(); l != null; l = r.readLine()) {
                if (l.startsWith(key)) {
                    return l.substring(key.length()).trim().split("\\s+")[0];
                }
            }
        }
        return "?";
    }
}
