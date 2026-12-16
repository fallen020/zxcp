// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a preference that shows a dialog. */
abstract class DialogPreference() : Preference() {
    /** Creates a preference with the given context. */
    constructor(context: Context) : this() {
        this.context = context
    }

    /** Title shown in the dialog. */
    var dialogTitle: CharSequence? = null

    /** Message shown in the dialog. */
    var dialogMessage: CharSequence? = null
}
