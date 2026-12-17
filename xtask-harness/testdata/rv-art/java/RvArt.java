// SPDX-License-Identifier: AGPL-3.0-or-later
// rv-art fixture (rv_art.rs): `hello` prints one line; `loop <reps>` runs hot() reps times and prints the sum the gate recomputes in Rust.
// hot() uses what the riscv64 code paths specialise on Zba/Zbb: long[] indexing (sh3add), rotates, bitCount, min/max, so a JIT that emits an extension the CPU lacks dies by SIGILL.
// OPS[i & 1].apply() alternates two receivers that CHA cannot resolve. Baseline code of hot() then counts hotness and keeps inline caches, so the JIT enqueues an Optimized recompile.
// Without it the baseline compile is committed as Optimized and no Optimized compile is ever requested (optimizing_compiler.cc: !IsUsefulOptimizing).
public class RvArt {
    static abstract class Mix {
        abstract long apply(long x);
    }

    static final class Xor extends Mix {
        long apply(long x) {
            return x ^ 0x5bd1e995L;
        }
    }

    static final class Add extends Mix {
        long apply(long x) {
            return x + 0x27d4eb2dL;
        }
    }

    static final Mix[] OPS = { new Xor(), new Add() };

    static long hot(int n) {
        long[] a = new long[64];
        long s = 0;
        for (int i = 0; i < n; i++) {
            s += (long) i * i ^ (s >>> 3);
            s = Long.rotateLeft(s, 7) + Integer.bitCount(i);
            a[i & 63] += Math.max(s, (long) i) - Math.min(s, (long) -i);
            s = OPS[i & 1].apply(s);
        }
        long t = 0;
        for (long v : a) {
            t ^= v;
        }
        return s ^ t;
    }

    public static void main(String[] args) {
        if (args[0].equals("hello")) {
            System.out.println("rv-art hello");
            return;
        }
        int reps = Integer.parseInt(args[1]);
        long r = 0;
        for (int k = 0; k < reps; k++) {
            r += hot(10000);
        }
        System.out.println("rv-art sum " + r);
    }
}
