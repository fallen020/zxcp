// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

/** JSON-RPC error codes used by this host. */
object RpcError {
    /** The frame could not be parsed as JSON. */
    const val PARSE_ERROR = -32700

    /** A request failed while being handled. */
    const val REQUEST_ERROR = -32000

    /** The request was cancelled. */
    const val CANCELLED = -32800
}
