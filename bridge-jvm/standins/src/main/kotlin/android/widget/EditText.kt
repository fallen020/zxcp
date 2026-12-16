// SPDX-License-Identifier: GPL-3.0-or-later

package android.widget

import android.content.Context

/** Minimal stand-in for a text field type referenced by preference listeners. */
open class EditText(
    val context: Context,
) {
    /** Creates a text field with a default stand-in context. */
    constructor() : this(Context())

    /** Text held by the field. */
    var text: CharSequence = ""
}
