// SPDX-License-Identifier: GPL-3.0-or-later

package android.os

/** Reports monotonic time from the host clock. */
class SystemClock {
    companion object {
        private const val NANOS_PER_MILLI = 1_000_000L

        /** Returns milliseconds since an arbitrary monotonic origin. */
        @JvmStatic
        fun uptimeMillis(): Long = System.nanoTime() / NANOS_PER_MILLI

        /** Returns milliseconds since boot, including time in sleep. */
        @JvmStatic
        fun elapsedRealtime(): Long = System.nanoTime() / NANOS_PER_MILLI
    }
}
