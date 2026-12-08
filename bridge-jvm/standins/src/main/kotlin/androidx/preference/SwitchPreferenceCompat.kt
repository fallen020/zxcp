// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a switch preference. */
open class SwitchPreferenceCompat(
    context: Context,
) : Preference(context) {
    /** Creates a switch preference with a default stand-in context. */
    constructor() : this(Context())
}
