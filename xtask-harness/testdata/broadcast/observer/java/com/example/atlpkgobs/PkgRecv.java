// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlpkgobs;

import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * `xtask test broadcast` install rows: the visible observer (this app queries the receiver package, not the sender). Logs one `pkg` row per package broadcast; xtask-harness/src/broadcast.rs
 * (pkg_rows) judges them.
 */
public class PkgRecv extends BroadcastReceiver {
    static final String TAG = "AtlBcast";

    @Override
    public void onReceive(Context c, Intent i) {
        Log.i(TAG, row(i));
        // no mutability flag: PENDING_INTENT_EXPLICIT_MUTABILITY_REQUIRED (@EnabledAfter R) is off for this targetSdk 25 app
        try {
            PendingIntent.getBroadcast(c, 0, new Intent(c, PkgRecv.class), 0);
            Log.i(TAG, "unflagged pending ok");
        } catch (IllegalArgumentException e) {
            Log.i(TAG, "unflagged pending refused: " + e.getMessage());
        }
    }

    /**
     * One package broadcast as a row: action, data URI (`null` for MY_PACKAGE_REPLACED), uid, user, replacing bit. EXTRA_USER_HANDLE and UserHandle.getIdentifier are hidden in the public stubs
     * this fixture compiles against, so the key is spelled out; a UserHandle prints as UserHandle{id} and its digits are the id.
     */
    static String row(Intent i) {
        Object user = i.getExtras() == null ? null : i.getExtras().get("android.intent.extra.user_handle");
        String userId = user instanceof Integer ? String.valueOf(user) : user == null ? "-1" : user.toString().replaceAll("\\D", "");
        return "pkg " + i.getAction() + " data=" + i.getDataString() + " uid=" + i.getIntExtra(Intent.EXTRA_UID, -1)
                + " user=" + userId + " replacing=" + i.getBooleanExtra(Intent.EXTRA_REPLACING, false);
    }
}
