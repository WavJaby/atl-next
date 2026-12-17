// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.os.Process;
import android.util.Log;
import java.util.ArrayList;

/** ActivityTaskManager task-selection cases for app.rs TASK_LINES. */
public final class Tasks {
    private static final int RESULT_REQUEST = 73;
    private static final int NEW_TASK = Intent.FLAG_ACTIVITY_NEW_TASK;
    private static final int MULTIPLE_TASK = Intent.FLAG_ACTIVITY_MULTIPLE_TASK;
    private static Activity main;
    private static int mainTask;
    private static int mainPid;
    private static int openerTask;
    private static SingleOpener opener;
    private static int sourceTask;
    private static boolean resultTaskMatches;
    private static int againCreated;
    private static int againNewIntents;
    private static int againDestroyed;
    private static boolean againReported;
    private static final ArrayList<SingleAgain> AGAIN = new ArrayList<>();
    private static final ArrayList<Activity> EMPTY = new ArrayList<>();
    private static final ArrayList<Integer> EMPTY_TASKS = new ArrayList<>();
    private static final ArrayList<Boolean> EMPTY_ROOTS = new ArrayList<>();
    private static int emptyDestroyCount;
    private static boolean emptyReported;
    private static final ArrayList<Activity> MULTIPLE = new ArrayList<>();
    private static final ArrayList<Integer> MULTIPLE_TASKS = new ArrayList<>();
    private static final ArrayList<Boolean> MULTIPLE_ROOTS = new ArrayList<>();
    private static int multipleDestroyCount;
    private static boolean multipleReported;

    private Tasks() {}

    static void start(Activity source) {
        main = source;
        mainTask = source.getTaskId();
        mainPid = Process.myPid();
        source.startActivity(new Intent(source, SingleOpener.class));
    }

    private static void line(String row, String value) {
        Log.i("AtlTest", "tasks-" + row + ": " + value);
    }

    private static void afterSingle() {
        againCreated = 0;
        againNewIntents = 0;
        againDestroyed = 0;
        againReported = false;
        AGAIN.clear();
        Intent intent = new Intent(main, SingleAgain.class);
        main.startActivity(intent);
        main.startActivity(new Intent(main, SingleAgain.class));
    }

    private static void reportAgain() {
        if (againReported) return;
        againReported = true;
        line("single-instance-again", "onNewIntent=" + againNewIntents + " instances=" + againCreated);
        for (Activity activity : AGAIN) activity.finish();
    }

    private static void afterAgain() {
        main.startActivityForResult(new Intent(main, SingleResult.class), RESULT_REQUEST);
    }

    static boolean onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode != RESULT_REQUEST) return false;
        boolean delivered = resultCode == Activity.RESULT_OK && data != null && "task-result".equals(data.getStringExtra("result"));
        line("single-instance-for-result", "callerTask=" + (resultTaskMatches ? "true" : "false") + " delivered=" + delivered);
        main.startActivity(new Intent(main, SingleSource.class));
        return true;
    }

    private static void afterFromSingle() {
        EMPTY.clear();
        EMPTY_TASKS.clear();
        EMPTY_ROOTS.clear();
        emptyDestroyCount = 0;
        emptyReported = false;
        main.startActivity(new Intent(main, EmptyA.class).addFlags(NEW_TASK));
        main.startActivity(new Intent(main, EmptyB.class).addFlags(NEW_TASK));
    }

    private static void emptyCreated(Activity activity) {
        EMPTY.add(activity);
        EMPTY_TASKS.add(activity.getTaskId());
        EMPTY_ROOTS.add(activity.isTaskRoot());
        if (EMPTY.size() != 2 || emptyReported) return;
        emptyReported = true;
        boolean distinct = !EMPTY_TASKS.get(0).equals(EMPTY_TASKS.get(1));
        boolean roots = EMPTY_ROOTS.get(0) && EMPTY_ROOTS.get(1);
        line("empty-affinity", "distinct=" + distinct + " bothRoot=" + roots);
        for (Activity item : EMPTY) item.finish();
    }

    private static void emptyDestroyed() {
        emptyDestroyCount++;
        if (emptyDestroyCount == 2) afterEmptyAffinity();
    }

    private static void afterEmptyAffinity() {
        MULTIPLE.clear();
        MULTIPLE_TASKS.clear();
        MULTIPLE_ROOTS.clear();
        multipleDestroyCount = 0;
        multipleReported = false;
        main.startActivity(new Intent(main, Multiple.class).addFlags(NEW_TASK | MULTIPLE_TASK));
        main.startActivity(new Intent(main, Multiple.class).addFlags(NEW_TASK | MULTIPLE_TASK));
    }

    private static void multipleCreated(Activity activity) {
        MULTIPLE.add(activity);
        MULTIPLE_TASKS.add(activity.getTaskId());
        MULTIPLE_ROOTS.add(activity.isTaskRoot());
        if (MULTIPLE.size() != 2 || multipleReported) return;
        multipleReported = true;
        boolean distinct = !MULTIPLE_TASKS.get(0).equals(MULTIPLE_TASKS.get(1));
        boolean roots = MULTIPLE_ROOTS.get(0) && MULTIPLE_ROOTS.get(1);
        line("multiple-task", "distinct=" + distinct + " bothRoot=" + roots);
        for (Activity item : MULTIPLE) item.finish();
    }

    private static void multipleDestroyed() {
        multipleDestroyCount++;
        if (multipleDestroyCount == 2) main.startActivity(new Intent(main, PerTask.class).addFlags(NEW_TASK));
    }

    public static class SingleOpener extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            opener = this;
            openerTask = getTaskId();
            startActivity(new Intent(this, SingleInstance.class));
            finish();
        }
    }

    public static class SingleInstance extends Activity {
        private boolean reported;
        @Override protected void onResume() {
            super.onResume();
            if (reported) return;
            reported = true;
            boolean samePid = Process.myPid() == mainPid;
            boolean processLives = samePid && Process.myPid() > 0;
            line("single-instance", "other=" + (getTaskId() != openerTask) + " root=" + isTaskRoot()
                    + " samePid=" + samePid + " openerFinished=" + (opener != null && opener.isFinishing())
                    + " processLives=" + processLives);
            finish();
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            afterSingle();
        }
    }

    public static class SingleAgain extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            againCreated++;
            AGAIN.add(this);
            if (againCreated > 1) reportAgain();
        }
        @Override protected void onNewIntent(Intent intent) {
            super.onNewIntent(intent);
            againNewIntents++;
            reportAgain();
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            againDestroyed++;
            if (againReported && againDestroyed == againCreated) afterAgain();
        }
    }

    public static class SingleResult extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            resultTaskMatches = getTaskId() == mainTask;
            setResult(RESULT_OK, new Intent().putExtra("result", "task-result"));
        }
        @Override protected void onResume() {
            super.onResume();
            finish();
        }
    }

    public static class SingleSource extends Activity {
        private boolean started;
        @Override protected void onResume() {
            super.onResume();
            if (started) return;
            started = true;
            sourceTask = getTaskId();
            startActivity(new Intent(this, StandardFromSingle.class));
            finish();
        }
    }

    public static class StandardFromSingle extends Activity {
        @Override protected void onResume() {
            super.onResume();
            line("from-single-instance", "packageTask=" + (getTaskId() == mainTask)
                    + " sourceTask=" + (getTaskId() == sourceTask) + " root=" + isTaskRoot());
            finish();
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            afterFromSingle();
        }
    }

    public static class EmptyA extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            emptyCreated(this);
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            emptyDestroyed();
        }
    }

    public static class EmptyB extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            emptyCreated(this);
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            emptyDestroyed();
        }
    }

    public static class Multiple extends Activity {
        @Override protected void onCreate(Bundle state) {
            super.onCreate(state);
            multipleCreated(this);
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            multipleDestroyed();
        }
    }

    public static class PerTask extends Activity {
        private boolean reported;
        @Override protected void onResume() {
            super.onResume();
            if (reported) return;
            reported = true;
            line("per-task", "other=" + (getTaskId() != mainTask) + " root=" + isTaskRoot() + " instances=1");
            finish();
        }
        @Override protected void onDestroy() {
            super.onDestroy();
            Xpkg.start(main);
        }
    }
}
