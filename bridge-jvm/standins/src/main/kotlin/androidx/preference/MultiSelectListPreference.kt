// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a multi-select list preference. */
open class MultiSelectListPreference(
    context: Context,
) : Preference(context) {
    /** Creates a multi-select list preference with a default stand-in context. */
    constructor() : this(Context())
}
