// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.Filter
import eu.kanade.tachiyomi.source.model.FilterList
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive

/** Applies supplied name and value pairs, leaving unsupplied filters at their defaults. */
internal fun applyFilters(
    filters: FilterList,
    requested: JsonElement?,
) {
    if (requested == null) return
    val remaining = filterValues(requested)
    applyTo(filters, remaining)
    if (remaining.isNotEmpty()) {
        fail("unknown filter: ${remaining.keys.first()}")
    }
}

private fun filterValues(requested: JsonElement): MutableMap<String, JsonPrimitive> {
    val entries = requested as? JsonArray ?: fail("filters must be an array")
    val remaining = LinkedHashMap<String, JsonPrimitive>()
    for (entry in entries) {
        val pair = entry as? JsonObject ?: fail("each filter needs an object")
        val name = JsonParams.string(pair["name"]) ?: fail("filter name is required")
        val value = pair["value"] as? JsonPrimitive ?: fail("filter value is required for $name")
        remaining[name] = value
    }
    return remaining
}

private fun applyTo(
    filters: FilterList,
    remaining: MutableMap<String, JsonPrimitive>,
) {
    for (filter in filters) {
        if (!applyStructural(filter, remaining)) {
            applyValue(filter, remaining)
        }
    }
}

private fun applyStructural(
    filter: Filter<*>,
    remaining: MutableMap<String, JsonPrimitive>,
): Boolean =
    when (filter) {
        is Filter.Group<*> -> {
            if (remaining.remove(filter.name) != null) {
                fail("filter ${filter.name} is structural and takes no value")
            }
            applyTo(FilterList(filter.filters.filterIsInstance<Filter<*>>()), remaining)
            true
        }

        is Filter.Header -> {
            if (remaining.remove(filter.name) != null) {
                fail("filter ${filter.name} is structural and takes no value")
            }
            true
        }

        is Filter.Separator -> {
            true
        }

        else -> {
            false
        }
    }

private fun applyValue(
    filter: Filter<*>,
    remaining: MutableMap<String, JsonPrimitive>,
) {
    when (filter) {
        is Filter.Text -> {
            remaining.remove(filter.name)?.let { filter.state = textValue(it, filter.name) }
        }

        is Filter.Select<*> -> {
            remaining.remove(filter.name)?.let {
                filter.state = indexValue(it, filter.name, filter.values.size)
            }
        }

        is Filter.Sort -> {
            remaining.remove(filter.name)?.let {
                val index = indexValue(it, filter.name, filter.values.size)
                filter.state = Filter.Sort.Selection(index, filter.state.ascending)
            }
        }

        is Filter.CheckBox -> {
            remaining.remove(filter.name)?.let { filter.state = booleanValue(it, filter.name) }
        }

        is Filter.TriState -> {
            remaining.remove(filter.name)?.let { filter.state = triStateValue(it, filter.name) }
        }

        else -> {
            fail("unsupported filter type")
        }
    }
}

private fun fail(message: String): Nothing = throw ExtensionException(message)

private fun textValue(
    value: JsonPrimitive,
    name: String,
): String = JsonParams.string(value) ?: fail("filter $name needs text")

private fun indexValue(
    value: JsonPrimitive,
    name: String,
    size: Int,
): Int {
    val index = JsonParams.int(value) ?: fail("filter $name needs an index")
    if (index !in 0 until size) {
        fail("filter $name index $index is outside 0 until $size")
    }
    return index
}

private fun booleanValue(
    value: JsonPrimitive,
    name: String,
): Boolean =
    when (value.content.lowercase()) {
        "true" -> true
        "false" -> false
        else -> fail("filter $name needs true or false")
    }

private fun triStateValue(
    value: JsonPrimitive,
    name: String,
): Int {
    val state = JsonParams.int(value) ?: fail("filter $name needs 0, 1, or 2")
    if (state !in Filter.TriState.STATE_IGNORE..Filter.TriState.STATE_EXCLUDE) {
        fail("filter $name needs 0, 1, or 2")
    }
    return state
}
