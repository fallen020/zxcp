// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a two-state preference. */
open class TwoStatePreference(
    context: Context,
) : Preference(context) {
    private var checkedState: Boolean = false

    /** Summary shown while the preference is on. */
    var summaryOn: CharSequence? = null

    /** Summary shown while the preference is off. */
    var summaryOff: CharSequence? = null

    /** Recorded flag for dependents being disabled while this preference is off. The host records it and does not enforce it. */
    var disableDependentsState: Boolean = false

    /** Returns whether this preference is currently on. */
    fun isChecked(): Boolean = checkedState

    /** Sets the state. Applied without consulting the change listener, as on the platform. */
    fun setChecked(checked: Boolean) {
        checkedState = checked
    }
}
