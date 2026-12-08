// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for the preference screen referenced by configurable sources. */
open class PreferenceScreen(
    context: Context = Context(),
) : Preference(context)
