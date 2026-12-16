// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a multi-select list preference. */
open class MultiSelectListPreference(
    context: Context,
) : DialogPreference(context) {
    private var valuesState: MutableSet<String>? = null

    /** Labels shown for each entry value. */
    var entries: Array<CharSequence>? = null

    /** Values stored for each entry. */
    var entryValues: Array<CharSequence>? = null

    /** Currently stored values. Applied without consulting the change listener, as on the platform. */
    var values: MutableSet<String>?
        get() = valuesState?.let { HashSet(it) }
        set(newValues) {
            valuesState = newValues?.let { HashSet(it) }
        }

    /** Returns the index of a stored value, or -1 when absent. */
    fun findIndexOfValue(value: String): Int = entryValues?.indexOfFirst { it.toString() == value } ?: -1
}
