// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a list preference. */
open class ListPreference(
    context: Context,
) : Preference(context) {
    /** Creates a list preference with a default stand-in context. */
    constructor() : this(Context())
}
