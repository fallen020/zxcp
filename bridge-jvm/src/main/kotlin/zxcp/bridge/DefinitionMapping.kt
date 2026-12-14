// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import androidx.preference.CheckBoxPreference
import androidx.preference.EditTextPreference
import androidx.preference.ListPreference
import androidx.preference.MultiSelectListPreference
import androidx.preference.Preference
import androidx.preference.SwitchPreferenceCompat
import androidx.preference.TwoStatePreference
import eu.kanade.tachiyomi.source.model.Filter
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.putJsonArray

/** Maps one filter definition to its wire form. */
internal fun filterDefinition(filter: Filter<*>): JsonObject =
    when (filter) {
        is Filter.Header -> {
            definition(filter.name, "header")
        }

        is Filter.Separator -> {
            definition(filter.name, "separator")
        }

        is Filter.Text -> {
            definition(filter.name, "text") { put("value", JsonPrimitive(filter.state)) }
        }

        is Filter.Select<*> -> {
            definition(filter.name, "select") {
                put("value", JsonPrimitive(filter.state))
                putJsonArray("values") {
                    filter.values.forEach { value ->
                        val rendered = if (value is Pair<*, *>) value.second.toString() else value.toString()
                        add(JsonPrimitive(rendered))
                    }
                }
            }
        }

        is Filter.CheckBox -> {
            definition(filter.name, "checkBox") { put("value", JsonPrimitive(filter.state)) }
        }

        is Filter.TriState -> {
            definition(filter.name, "triState") { put("value", JsonPrimitive(filter.state)) }
        }

        is Filter.Sort -> {
            definition(filter.name, "sort") {
                putJsonArray("values") { filter.values.forEach { add(JsonPrimitive(it)) } }
                put(
                    "value",
                    buildJsonObject {
                        put("index", JsonPrimitive(filter.state.index))
                        put("ascending", JsonPrimitive(filter.state.ascending))
                    },
                )
            }
        }

        is Filter.Group<*> -> {
            definition(filter.name, "group") {
                putJsonArray("filters") {
                    filter.filters.filterIsInstance<Filter<*>>().forEach { add(filterDefinition(it)) }
                }
            }
        }

        else -> {
            definition(filter.name, "unsupported")
        }
    }

/** Maps one recorded preference to its wire form. */
internal fun preferenceDefinition(preference: Preference): JsonObject =
    buildJsonObject {
        put("kind", JsonPrimitive(preferenceKind(preference)))
        put("key", preference.key?.let { JsonPrimitive(it) } ?: JsonNull)
        put("title", preference.title?.let { JsonPrimitive(it.toString()) } ?: JsonNull)
        put("summary", preference.summary?.let { JsonPrimitive(it.toString()) } ?: JsonNull)
        put("enabled", JsonPrimitive(preference.isEnabled))
        put("visible", JsonPrimitive(preference.isVisible))
        put("defaultValue", defaultValueJson(preference.defaultValue))
        putPreferenceValue(preference)
    }

private fun kotlinx.serialization.json.JsonObjectBuilder.putPreferenceValue(preference: Preference) {
    when (preference) {
        is TwoStatePreference -> putTwoStateValue(preference)
        is EditTextPreference -> put("text", preference.text?.let { JsonPrimitive(it) } ?: JsonNull)
        is ListPreference -> putListValue(preference)
        is MultiSelectListPreference -> putMultiSelectValue(preference)
        else -> Unit
    }
}

private fun kotlinx.serialization.json.JsonObjectBuilder.putTwoStateValue(preference: TwoStatePreference) {
    put("checked", JsonPrimitive(preference.isChecked()))
    put("summaryOn", preference.summaryOn?.let { JsonPrimitive(it.toString()) } ?: JsonNull)
    put("summaryOff", preference.summaryOff?.let { JsonPrimitive(it.toString()) } ?: JsonNull)
}

private fun kotlinx.serialization.json.JsonObjectBuilder.putListValue(preference: ListPreference) {
    put("value", preference.value?.let { JsonPrimitive(it) } ?: JsonNull)
    putStringArray("entries", preference.entries)
    putStringArray("entryValues", preference.entryValues)
}

private fun kotlinx.serialization.json.JsonObjectBuilder.putMultiSelectValue(preference: MultiSelectListPreference) {
    putJsonArray("values") { preference.values?.sorted()?.forEach { add(JsonPrimitive(it)) } }
    putStringArray("entries", preference.entries)
    putStringArray("entryValues", preference.entryValues)
}

private fun preferenceKind(preference: Preference): String =
    when (preference) {
        is SwitchPreferenceCompat -> "switch"
        is CheckBoxPreference -> "checkBox"
        is EditTextPreference -> "editText"
        is ListPreference -> "list"
        is MultiSelectListPreference -> "multiSelect"
        is TwoStatePreference -> "twoState"
        else -> "preference"
    }

private fun defaultValueJson(value: Any?): kotlinx.serialization.json.JsonElement =
    when (value) {
        null -> JsonNull
        is String -> JsonPrimitive(value)
        is Boolean -> JsonPrimitive(value)
        is Int -> JsonPrimitive(value)
        is Long -> JsonPrimitive(value)
        is Float -> JsonPrimitive(value.toDouble())
        is Double -> JsonPrimitive(value)
        is Set<*> -> buildJsonArray { value.filterIsInstance<String>().sorted().forEach { add(JsonPrimitive(it)) } }
        else -> JsonPrimitive(value.toString())
    }

private fun kotlinx.serialization.json.JsonObjectBuilder.putStringArray(
    key: String,
    values: Array<CharSequence>?,
) {
    putJsonArray(key) { values?.forEach { add(JsonPrimitive(it.toString())) } }
}

private fun definition(
    name: String,
    kind: String,
    extra: kotlinx.serialization.json.JsonObjectBuilder.() -> Unit = {},
): JsonObject =
    buildJsonObject {
        put("name", JsonPrimitive(name))
        put("kind", JsonPrimitive(kind))
        extra()
    }
