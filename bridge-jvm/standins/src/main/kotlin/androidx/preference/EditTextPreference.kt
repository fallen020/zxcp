// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context
import android.widget.EditText

/** Minimal stand-in for a text entry preference. */
open class EditTextPreference(
    context: Context,
) : DialogPreference(context) {
    private var textState: String? = null
    private var bindListener: OnBindEditTextListener? = null

    /** Text value of this preference. Applied without consulting the change listener, as on the platform. */
    var text: String?
        get() = textState
        set(value) {
            textState = value
        }

    /** Installs the listener used when an editor is bound to this preference. */
    fun setOnBindEditTextListener(listener: OnBindEditTextListener?) {
        bindListener = listener
    }

    /** Returns the installed bind listener. */
    fun getOnBindEditTextListener(): OnBindEditTextListener? = bindListener

    /** Receives editors bound to a text preference. */
    interface OnBindEditTextListener {
        /** Prepares the editor text field. */
        fun onBindEditText(editText: EditText)
    }
}
