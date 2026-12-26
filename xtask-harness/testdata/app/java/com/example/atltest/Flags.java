// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atltest;

import android.app.Activity;
import android.content.ComponentName;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;
import java.util.LinkedHashMap;
import java.util.Map;

/**
 * Intent launch-flag scenarios (app.rs FLAG_LINES), run one after another from Main after the permission callback. Each starts A from Main; every fixture activity runs its scenario's steps at
 * its first resume. The last step (or any start that throws) begins the unwind: from then on each fixture activity finishes in onResume, so the stack empties back to Main. When the last live
 * instance is destroyed the scenario logs "flags-<name>: <instances>", each instance as Id[events] in creation order (A1 = first A). Events: c create (c<X: getCallingActivity is X), r onResume,
 * t onStop and S onRestart (only in the scenarios with holds, the see-through ones), n onNewIntent, s<request>:<code>:<from> onActivityResult (from = the instance that set the result), x the step's start threw, d onDestroy. Only per-instance order is logged: the order between
 * instances depends on when the services get each ack.
 */
public final class Flags {
    private Flags() {}

    /** One start an instance makes at its first resume: `start` with `flags`, for a result when `request` >= 0, then finish when `finish`; `last` begins the unwind. */
    private static final class Step {
        final String who;
        final Class<?> start;
        final int flags;
        final int request;
        final boolean finish;
        final boolean last;

        Step(String who, Class<?> start, int flags, int request, boolean finish, boolean last) {
            this.who = who;
            this.start = start;
            this.flags = flags;
            this.request = request;
            this.finish = finish;
            this.last = last;
        }
    }

    private static Step last(String who, Class<?> start, int flags) {
        return new Step(who, start, flags, -1, false, true);
    }

    /**
     * What the top does once the unwind began: waits until instance `who` has logged `event` `count` times, at most `ms`, then converts itself (`convert` TRUE: see-through, FALSE: opaque) and
     * goes on with the next hold, or finishes (null). An event that must not come is a hold that runs out.
     */
    private static final class Hold {
        final String who;
        final String event;
        final int count;
        final long ms;
        final Boolean convert;

        Hold(String who, String event, int count, long ms, Boolean convert) {
            this.who = who;
            this.event = event;
            this.count = count;
            this.ms = ms;
            this.convert = convert;
        }

        boolean met() {
            StringBuilder events = EVENTS.get(who);
            int n = 0;
            if (events != null) {
                for (String e : events.toString().split(",")) {
                    n += e.equals(event) ? 1 : 0;
                }
            }
            return n >= count;
        }
    }

    /** An absent stop: one would come within milliseconds of the top's resume. */
    private static final long ABSENT_MS = 2000;
    /** A stop or restart that must come; only a failing run waits this long. */
    private static final long PRESENT_MS = 10000;

    private static final class Scenario {
        final String name;
        final Hold[] holds;
        final Step[] steps;

        Scenario(String name, Step... steps) {
            this(name, new Hold[0], steps);
        }

        Scenario(String name, Hold[] holds, Step... steps) {
            this.name = name;
            this.holds = holds;
            this.steps = steps;
        }
    }

    /** Intent.FLAG_ACTIVITY_NEW_DOCUMENT: a new task, which the services refuse (the control row). */
    private static final int NEW_DOCUMENT = Intent.FLAG_ACTIVITY_NEW_DOCUMENT;

    private static final Scenario[] SCENARIOS = {
        new Scenario("clear-top", new Step("A1", B.class, 0, -1, false, false), last("B1", A.class, Intent.FLAG_ACTIVITY_CLEAR_TOP)),
        new Scenario("clear-top-single-top", new Step("A1", B.class, 0, -1, false, false),
                last("B1", A.class, Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP)),
        new Scenario("single-top", last("A1", A.class, Intent.FLAG_ACTIVITY_SINGLE_TOP)),
        new Scenario("no-history", new Step("A1", B.class, Intent.FLAG_ACTIVITY_NO_HISTORY, -1, false, false), last("B1", C.class, 0)),
        new Scenario("reorder-to-front", new Step("A1", B.class, 0, -1, false, false), last("B1", A.class, Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)),
        new Scenario("forward-result", new Step("A1", B.class, 0, 3, false, false),
                new Step("B1", C.class, Intent.FLAG_ACTIVITY_FORWARD_RESULT, -1, true, true)),
        new Scenario("refused-new-document", last("A1", B.class, NEW_DOCUMENT)),
        new Scenario("see-through", new Hold[] {new Hold("A1", "t", 1, ABSENT_MS, null)}, last("A1", T.class, 0)),
        new Scenario("see-through-covered", new Hold[] {new Hold("A1", "t", 1, PRESENT_MS, null)},
                new Step("A1", T.class, 0, -1, false, false), last("T1", B.class, 0)),
        new Scenario("convert", new Hold[] {new Hold("A1", "t", 1, PRESENT_MS, true), new Hold("A1", "S", 1, PRESENT_MS, false),
                new Hold("A1", "t", 2, PRESENT_MS, null)}, last("A1", B.class, 0)),
    };

    private static Activity main;
    private static int index = -1;
    private static boolean unwinding;
    private static int live;
    /** Live no-history instances, and the top that waits for them to be finished at their stop before it unwinds. */
    private static int noHistoryLive;
    private static Activity parked;
    /** The scenario's next hold. */
    private static int hold;
    private static final Map<String, Integer> COUNTS = new LinkedHashMap<>();
    private static final Map<String, StringBuilder> EVENTS = new LinkedHashMap<>();

    /** Runs the scenarios with `from` (Main) as every scenario's first source. */
    static void start(Activity from) {
        main = from;
        next();
    }

    private static void next() {
        index++;
        if (index >= SCENARIOS.length) {
            Tasks.start(main);
            return;
        }
        unwinding = false;
        hold = 0;
        COUNTS.clear();
        EVENTS.clear();
        main.startActivity(new Intent(main, A.class));
    }

    private static void record(String id, String event) {
        StringBuilder events = EVENTS.get(id);
        events.append(events.length() == 0 ? "" : ",").append(event);
    }

    /** The class's short name: Flags$A -> A. */
    private static String shortName(String className) {
        return className.substring(className.lastIndexOf('$') + 1);
    }

    /** A fixture activity: records its events and runs its scenario's steps. */
    public static class Base extends Activity {
        private String id;
        private boolean resumedOnce;
        private boolean noHistory;

        @Override
        protected void onCreate(Bundle savedInstanceState) {
            super.onCreate(savedInstanceState);
            String letter = shortName(getClass().getName());
            // no lambdas or method refs: the fixture compiles against a bootclasspath without LambdaMetafactory
            Integer prev = COUNTS.get(letter);
            int n = prev == null ? 1 : prev + 1;
            COUNTS.put(letter, n);
            id = letter + n;
            EVENTS.put(id, new StringBuilder());
            live++;
            noHistory = (getIntent().getFlags() & Intent.FLAG_ACTIVITY_NO_HISTORY) != 0;
            if (noHistory) {
                noHistoryLive++;
            }
            ComponentName calling = getCallingActivity();
            record(id, calling == null ? "c" : "c<" + shortName(calling.getClassName()));
            setResult(RESULT_OK, new Intent().putExtra("from", id));
        }

        @Override
        protected void onResume() {
            super.onResume();
            record(id, "r");
            if (unwinding && noHistoryLive > 0) {
                // AOSP finishes a no-history record only at its stop, which waits for the new top's idle (ActivityTaskSupervisor.activityIdleInternal -> processStoppingAndFinishingActivities
                // -> ActivityRecord.stopIfPossible); a finish inside onResume comes first and resumes it again. So the top waits for that finish before it unwinds.
                parked = this;
                return;
            }
            if (unwinding) {
                hold();
                return;
            }
            if (resumedOnce) {
                return;
            }
            resumedOnce = true;
            for (Step step : SCENARIOS[index].steps) {
                if (step.who.equals(id)) {
                    run(step);
                }
            }
        }

        /** Runs the scenario's remaining holds, then finishes. */
        private void hold() {
            final Hold[] holds = SCENARIOS[index].holds;
            if (hold == holds.length) {
                finish();
                return;
            }
            final Hold h = holds[hold];
            final long end = SystemClock.uptimeMillis() + h.ms;
            final Handler handler = new Handler(Looper.getMainLooper());
            handler.post(new Runnable() {
                @Override
                public void run() {
                    if (!h.met() && SystemClock.uptimeMillis() < end) {
                        handler.postDelayed(this, 20);
                        return;
                    }
                    hold++;
                    if (h.convert != null) {
                        setTranslucent(h.convert);
                    }
                    hold();
                }
            });
        }

        @Override
        protected void onStop() {
            super.onStop();
            if (SCENARIOS[index].holds.length > 0) {
                record(id, "t");
            }
        }

        @Override
        protected void onRestart() {
            super.onRestart();
            if (SCENARIOS[index].holds.length > 0) {
                record(id, "S");
            }
        }

        private void run(Step step) {
            Intent intent = new Intent(this, step.start).addFlags(step.flags);
            if (step.last) {
                unwinding = true;
            }
            try {
                if (step.request >= 0) {
                    startActivityForResult(intent, step.request);
                } else {
                    startActivity(intent);
                }
            } catch (RuntimeException e) {
                record(id, "x");
                unwinding = true;
                finish();
                return;
            }
            if (step.finish) {
                finish();
            }
        }

        @Override
        protected void onNewIntent(Intent intent) {
            super.onNewIntent(intent);
            record(id, "n");
        }

        @Override
        protected void onActivityResult(int requestCode, int resultCode, Intent data) {
            super.onActivityResult(requestCode, resultCode, data);
            record(id, "s" + requestCode + ":" + resultCode + ":" + (data == null ? "none" : data.getStringExtra("from")));
        }

        @Override
        protected void onDestroy() {
            super.onDestroy();
            record(id, "d");
            live--;
            if (noHistory) {
                noHistoryLive--;
                if (noHistoryLive == 0 && parked != null) {
                    Activity top = parked;
                    parked = null;
                    top.finish();
                }
            }
            if (live == 0) {
                StringBuilder line = new StringBuilder();
                for (Map.Entry<String, StringBuilder> e : EVENTS.entrySet()) {
                    line.append(line.length() == 0 ? "" : " ").append(e.getKey()).append('[').append(e.getValue()).append(']');
                }
                Log.i("AtlTest", "flags-" + SCENARIOS[index].name + ": " + line);
                new Handler(Looper.getMainLooper()).post(new Runnable() {
                    @Override
                    public void run() {
                        next();
                    }
                });
            }
        }
    }

    public static class A extends Base {}

    public static class B extends Base {}

    public static class C extends Base {}

    /** See-through (Theme.Translucent in the manifest): the activity below it stays visible. */
    public static class T extends Base {}
}
