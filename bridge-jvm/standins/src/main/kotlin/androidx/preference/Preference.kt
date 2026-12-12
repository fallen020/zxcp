// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context

/** Minimal stand-in for a preference row. */
open class Preference() {
    /** Context the preference was created with. */
    var context: Context = Context()

    /** Creates a preference with the given context. */
    constructor(context: Context) : this() {
        this.context = context
    }

    /** Stable key of this preference, when set. */
    var key: String? = null

    /** Title shown for this preference. */
    var title: CharSequence? = null

    /** Summary shown under the title. */
    var summary: CharSequence? = null

    /** Whether this preference can be changed. */
    var isEnabled: Boolean = true
        set(value) {
            field = value
        }

    /** Whether this preference is shown. */
    var isVisible: Boolean = true
        set(value) {
            field = value
        }

    /** Default value recorded for this preference. The host records it; it does not apply it. */
    var defaultValue: Any? = null

    /** Listener consulted before a value change is applied. */
    var onPreferenceChangeListener: OnPreferenceChangeListener? = null

    /** Listener consulted when the preference is clicked. */
    var onPreferenceClickListener: OnPreferenceClickListener? = null

    /** Asks the change listener to approve a new value. */
    protected fun callChangeListener(newValue: Any?): Boolean = onPreferenceChangeListener?.onPreferenceChange(this, newValue) ?: true

    /** Receives value change proposals. */
    interface OnPreferenceChangeListener {
        /** Returns whether the proposed value may be applied. */
        fun onPreferenceChange(
            preference: Preference,
            newValue: Any?,
        ): Boolean
    }

    /** Receives clicks on a preference. */
    interface OnPreferenceClickListener {
        /** Returns whether the click was handled. */
        fun onPreferenceClick(preference: Preference): Boolean
    }
}
