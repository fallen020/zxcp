// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a list preference. */
open class ListPreference(
    context: Context,
) : Preference(context) {
    private var valueState: String? = null

    /** Labels shown for each entry value. */
    var entries: Array<CharSequence>? = null

    /** Values stored for each entry. */
    var entryValues: Array<CharSequence>? = null

    /** Currently stored value. Applied without consulting the change listener, as on the platform. */
    var value: String?
        get() = valueState
        set(newValue) {
            valueState = newValue
        }

    /** Selects the entry at the given index. */
    fun setValueIndex(index: Int) {
        value = entryValues?.get(index)?.toString()
    }

    /** Returns the index of a stored value, or -1 when absent. */
    fun findIndexOfValue(value: String): Int = entryValues?.indexOfFirst { it.toString() == value } ?: -1
}
