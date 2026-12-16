// SPDX-License-Identifier: GPL-3.0-or-later

package android.util

/** Drops the log calls extensions make while running. */
class Log private constructor() {
    companion object {
        /** Verbose log entry. */
        @JvmStatic
        fun v(
            tag: String?,
            msg: String?,
        ): Int = 0

        /** Verbose log entry with a throwable. */
        @JvmStatic
        fun v(
            tag: String?,
            msg: String?,
            tr: Throwable?,
        ): Int = 0

        /** Debug log entry. */
        @JvmStatic
        fun d(
            tag: String?,
            msg: String?,
        ): Int = 0

        /** Debug log entry with a throwable. */
        @JvmStatic
        fun d(
            tag: String?,
            msg: String?,
            tr: Throwable?,
        ): Int = 0

        /** Info log entry. */
        @JvmStatic
        fun i(
            tag: String?,
            msg: String?,
        ): Int = 0

        /** Info log entry with a throwable. */
        @JvmStatic
        fun i(
            tag: String?,
            msg: String?,
            tr: Throwable?,
        ): Int = 0

        /** Warning log entry. */
        @JvmStatic
        fun w(
            tag: String?,
            msg: String?,
        ): Int = 0

        /** Warning log entry with a throwable. */
        @JvmStatic
        fun w(
            tag: String?,
            msg: String?,
            tr: Throwable?,
        ): Int = 0

        /** Warning log entry for a throwable. */
        @JvmStatic
        fun w(
            tag: String?,
            tr: Throwable?,
        ): Int = 0

        /** Error log entry. */
        @JvmStatic
        fun e(
            tag: String?,
            msg: String?,
        ): Int = 0

        /** Error log entry with a throwable. */
        @JvmStatic
        fun e(
            tag: String?,
            msg: String?,
            tr: Throwable?,
        ): Int = 0
    }
}
