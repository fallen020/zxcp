// SPDX-License-Identifier: GPL-3.0-or-later

package android.os

/** Reports a fixed platform version to extensions that read it. */
class Build private constructor() {
    /** Stand-in for the platform version values. */
    class VERSION private constructor() {
        private companion object {
            /** Stand-in platform release name. */
            @JvmField val RELEASE: String = ""

            /** Stand-in platform API level. */
            @JvmField val SDK_INT: Int = 35
        }
    }
}
