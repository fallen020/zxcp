// SPDX-License-Identifier: GPL-3.0-or-later

package androidx.preference

/** Minimal stand-in for a preference that shows a dialog. */
abstract class DialogPreference : Preference() {
    /** Title shown in the dialog. */
    var dialogTitle: CharSequence? = null

    /** Message shown in the dialog. */
    var dialogMessage: CharSequence? = null
}
