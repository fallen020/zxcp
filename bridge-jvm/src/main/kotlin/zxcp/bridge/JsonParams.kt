// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive

/** Reads JSON-RPC parameters with one error style. */
object JsonParams {
    /** Returns a string parameter, or `null` when absent or of another type. */
    fun string(value: JsonElement?): String? {
        val primitive = value as? JsonPrimitive
        return primitive?.takeIf { it.isString }?.content
    }

    /** Returns an integer parameter, or `null` when absent or not numeric. */
    fun int(value: JsonElement?): Int? = (value as? JsonPrimitive)?.content?.toIntOrNull()

    /** Returns a required string parameter or fails with a clear message. */
    fun required(
        params: JsonObject?,
        key: String,
    ): String = string(params?.get(key)) ?: throw ExtensionException("$key is required")
}
