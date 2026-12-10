// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a preference screen that records added preferences. */
open class PreferenceScreen() {
    private var screenContext: Context = Context()

    private val recorded = mutableListOf<Preference>()

    /** Creates a screen with the given context. */
    constructor(context: Context) : this() {
        screenContext = context
    }

    /** Preferences added to this screen, in order. */
    val preferences: List<Preference>
        get() = recorded.toList()

    /** Context of this screen. */
    val context: Context
        get() = screenContext

    /** Records a preference added to this screen. */
    fun addPreference(preference: Preference): Boolean {
        recorded.add(preference)
        return true
    }
}
