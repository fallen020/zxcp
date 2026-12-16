// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import java.lang.reflect.InvocationTargetException

/**
 * Formats a failure with its cause chain so the waiting caller sees the root
 * cause instead of a bare wrapper class name.
 */
internal fun bridgeFailureMessage(failure: Throwable): String {
    var current: Throwable = failure
    while (current is InvocationTargetException) {
        current = current.targetException ?: break
    }
    val segments = mutableListOf<String>()
    var cursor: Throwable? = current
    var steps = 0
    while (cursor != null && steps < MAX_CAUSE_STEPS) {
        val text = cursor.message?.takeIf(String::isNotBlank)
        segments.add(
            if (text != null) {
                "${cursor.javaClass.simpleName}: $text"
            } else {
                cursor.javaClass.simpleName
            },
        )
        cursor = cursor.cause
        steps += 1
    }
    return segments.joinToString(" caused by ")
}

private const val MAX_CAUSE_STEPS = 10

/** JSON-RPC error codes used by this host. */
object RpcError {
    /** The frame could not be parsed as JSON. */
    const val PARSE_ERROR = -32700

    /** A request failed while being handled. */
    const val REQUEST_ERROR = -32000

    /** The request was cancelled. */
    const val CANCELLED = -32800
}
