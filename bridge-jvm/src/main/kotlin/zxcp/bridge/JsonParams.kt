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
    ): String = requiredString(params, key)

    /** Throws ExtensionException unless the parameter is a present string. */
    fun requiredString(
        params: JsonObject?,
        key: String,
    ): String {
        val element = params?.get(key) ?: throw ExtensionException("$key is required")
        return string(element) ?: throw ExtensionException("$key must be a string")
    }

    /** Throws ExtensionException unless the parameter is a present integer. */
    fun requiredInt(
        params: JsonObject?,
        key: String,
    ): Int {
        val element = params?.get(key) ?: fail(key, "is required")
        val primitive = element as? JsonPrimitive ?: fail(key, "must be an integer")
        if (primitive.isString) {
            fail(key, "must be an integer")
        }
        return primitive.content.toIntOrNull() ?: fail(key, "must be an integer")
    }

    private fun fail(
        key: String,
        reason: String,
    ): Nothing = throw ExtensionException("$key $reason")
}
