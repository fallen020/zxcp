// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a text entry preference. */
open class EditTextPreference(
    context: Context,
) : Preference(context) {
    /** Creates a text entry preference with a default stand-in context. */
    constructor() : this(Context())
}
