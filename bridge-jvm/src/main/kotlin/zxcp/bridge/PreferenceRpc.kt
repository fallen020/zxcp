// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import android.preference.PreferenceManager
import androidx.preference.PreferenceScreen
import eu.kanade.tachiyomi.source.ConfigurableSource
import eu.kanade.tachiyomi.source.Source
import kotlinx.coroutines.asContextElement
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.putJsonArray
import kotlinx.serialization.json.putJsonObject

/** Handles preference RPC methods for one selected source. */
internal class PreferenceRpc(
    private val sourceFor: (JsonObject?) -> Pair<Source, String>,
) {
    /** Returns the recorded preference screen of the selected source. */
    suspend fun preferenceScreen(params: JsonObject?): JsonElement {
        val (source, namespace) = sourceFor(params)
        val configurable = source as? ConfigurableSource
        if (configurable == null) {
            return buildJsonObject {
                put("configured", JsonPrimitive(false))
                putJsonArray("preferences") {}
            }
        }
        val screen = PreferenceScreen()
        inPreferenceNamespace(namespace) { configurable.setupPreferenceScreen(screen) }
        return buildJsonObject {
            put("configured", JsonPrimitive(true))
            putJsonArray("preferences") {
                screen.preferences.forEach { add(preferenceDefinition(it)) }
            }
        }
    }

    /** Returns the stored preference values of the selected source package. */
    fun preferences(params: JsonObject?): JsonElement {
        val (_, namespace) = sourceFor(params)
        val values =
            PreferenceManager.withNamespace(namespace) {
                PreferenceManager.getDefaultSharedPreferences(Context()).getAll()
            }
        return buildJsonObject {
            putJsonObject("values") {
                values.keys.sorted().forEach { key -> put(key, storedValue(values[key])) }
            }
        }
    }

    /** Stores one preference value for the selected source package. */
    suspend fun setPreference(params: JsonObject?): JsonElement {
        val (_, namespace) = sourceFor(params)
        val key = JsonParams.requiredString(params, "key")
        val value =
            params?.get("value") ?: throw ExtensionException("value is required for preference $key")
        // The store publishes synchronously under its file lock, so run the
        // publish interruptibly: cancellation interrupts the publishing
        // thread, which the store checks after waiting for the lock. The
        // interrupt flag is cleared before that thread returns to its pool.
        runInterruptible {
            try {
                PreferenceManager.withNamespace(namespace) {
                    val preferences = PreferenceManager.getDefaultSharedPreferences(Context())
                    val editor = preferences.edit()
                    putPreferenceValue(editor, key, value, preferences.getAll()[key] is Long)
                    editor.apply()
                }
            } finally {
                Thread.interrupted()
            }
        }
        return buildJsonObject { put("key", JsonPrimitive(key)) }
    }
}

/** Runs a block with the preference namespace of one extension package. */
internal suspend fun <T> inPreferenceNamespace(
    namespace: String,
    block: suspend () -> T,
): T =
    withContext(PreferenceManager.namespaceLocal().asContextElement(namespace)) {
        block()
    }

private fun storedValue(value: Any?): JsonElement =
    when (value) {
        null -> JsonNull
        is String -> JsonPrimitive(value)
        is Int -> JsonPrimitive(value)
        is Long -> JsonPrimitive(value)
        is Float -> JsonPrimitive(value.toDouble())
        is Boolean -> JsonPrimitive(value)
        is Set<*> -> JsonArray(value.filterIsInstance<String>().sorted().map { JsonPrimitive(it) })
        else -> JsonPrimitive(value.toString())
    }

private fun putPreferenceValue(
    editor: android.content.SharedPreferences.Editor,
    key: String,
    value: JsonElement,
    existingIsLong: Boolean,
) {
    when (value) {
        JsonNull -> {
            editor.putString(key, null)
        }

        is JsonPrimitive -> {
            putPrimitivePreference(editor, key, value, existingIsLong)
        }

        is JsonArray -> {
            val items =
                value.map { element ->
                    (element as? JsonPrimitive)?.takeIf { it.isString }?.content
                        ?: throw ExtensionException("preference $key array values must be strings")
                }
            editor.putStringSet(key, items.toMutableSet())
        }

        else -> {
            throw ExtensionException("preference $key must be a string, number, boolean, or string array")
        }
    }
}

private fun putPrimitivePreference(
    editor: android.content.SharedPreferences.Editor,
    key: String,
    value: JsonPrimitive,
    existingIsLong: Boolean,
) {
    when {
        value.isString -> editor.putString(key, value.content)
        value.content == "true" || value.content == "false" -> editor.putBoolean(key, value.content.toBoolean())
        existingIsLong && value.content.toLongOrNull() != null -> editor.putLong(key, value.content.toLong())
        value.content.toIntOrNull() != null -> editor.putInt(key, value.content.toInt())
        value.content.toLongOrNull() != null -> editor.putLong(key, value.content.toLong())
        value.content.toFloatOrNull() != null -> editor.putFloat(key, value.content.toFloat())
        else -> throw ExtensionException("preference $key must be a string, number, boolean, or string array")
    }
}
