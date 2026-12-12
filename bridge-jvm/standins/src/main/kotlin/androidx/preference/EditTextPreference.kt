// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

import android.content.Context
import android.widget.EditText

/** Minimal stand-in for a text entry preference. */
open class EditTextPreference(
    context: Context,
) : DialogPreference() {
    private var textState: String? = null
    private var bindListener: OnBindEditTextListener? = null

    /** Text value of this preference. */
    var text: String?
        get() = textState
        set(value) {
            if (callChangeListener(value)) {
                textState = value
            }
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
