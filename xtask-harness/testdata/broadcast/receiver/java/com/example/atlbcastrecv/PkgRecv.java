// SPDX-License-Identifier: AGPL-3.0-or-later
package com.example.atlbcastrecv;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Log;

/**
 * `xtask test broadcast` install rows: the filtered observer. This app cannot see the sender package (no query), so it gets none of the sender's package broadcasts; its own ADDED
 * (the liveness control) and its own MY_PACKAGE_REPLACED reach it. Logs one `pkg` row per package broadcast (xtask-harness/src/broadcast.rs pkg_rows judges them).
 */
public class PkgRecv extends BroadcastReceiver {
    @Override
    public void onReceive(Context c, Intent i) {
        Log.i(Recv.TAG, row(i));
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
