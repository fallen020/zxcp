// SPDX-License-Identifier: GPL-3.0-or-later

package android.net

/** Minimal stand-in for the Android URI type used by source page models. */
class Uri private constructor(
    private val value: String,
) {
    override fun toString(): String = value

    companion object {
        @JvmStatic
        fun parse(value: String): Uri = Uri(value)
    }
}
