// SPDX-License-Identifier: GPL-3.0-or-later

package android.util

/** Decodes the base64 blocks some sources embed in reader pages. */
class Base64 {
    companion object {
        /** Decoder flag selecting the standard alphabet with wrapped lines. */
        const val DEFAULT = 0

        /** Decoder flag for input without line terminators. */
        const val NO_WRAP = 2

        /** Decoder flag selecting the URL-safe alphabet, where `-` and `_` replace `+` and `/`. */
        const val URL_SAFE = 8

        /** Decodes base64 text, ignoring whitespace and missing padding. */
        @JvmStatic
        fun decode(
            str: String,
            flags: Int,
        ): ByteArray {
            val cleaned = str.filterNot { it.isWhitespace() }
            val padded =
                when (cleaned.length % 4) {
                    0 -> cleaned
                    2 -> "$cleaned=="
                    3 -> "$cleaned="
                    else -> cleaned
                }
            val decoder =
                if (flags and URL_SAFE != 0) {
                    java.util.Base64.getUrlDecoder()
                } else {
                    java.util.Base64.getMimeDecoder()
                }
            return decoder.decode(padded)
        }

        /** Decodes base64 bytes, ignoring whitespace and missing padding. */
        @JvmStatic
        fun decode(
            input: ByteArray,
            flags: Int,
        ): ByteArray = decode(String(input, Charsets.UTF_8), flags)
    }
}
