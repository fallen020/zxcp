// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a preference row. */
open class Preference(
    val context: Context,
) {
    /** Creates a preference with a default stand-in context. */
    constructor() : this(Context())
}
