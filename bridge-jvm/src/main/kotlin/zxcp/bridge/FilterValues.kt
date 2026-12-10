// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.Filter
import eu.kanade.tachiyomi.source.model.FilterList
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import java.util.ArrayDeque

/** Applies supplied name and value pairs, leaving unsupplied filters at their defaults. */
internal fun applyFilters(
    filters: FilterList,
    requested: JsonElement?,
) {
    if (requested == null) return
    val remaining = filterValues(requested)
    applyTo(filters, remaining)
    val leftover = remaining.entries.firstOrNull { it.value.isNotEmpty() }
    if (leftover != null) {
        fail("unknown filter: ${leftover.key}")
    }
}

private const val ASC_SUFFIX_LENGTH = 4
private const val DESC_SUFFIX_LENGTH = 5

private data class SuppliedFilter(
    val value: JsonPrimitive,
    val ascending: Boolean?,
) {
    /** Parses this value as a sort choice, honoring an explicit direction field first. */
    fun sortSelection(
        size: Int,
        fallbackAscending: Boolean,
        name: String,
    ): Filter.Sort.Selection {
        var suffixAscending: Boolean? = null
        var indexText = value.content
        if (value.isString) {
            when {
                indexText.endsWith(":asc") -> {
                    suffixAscending = true
                    indexText = indexText.dropLast(ASC_SUFFIX_LENGTH)
                }

                indexText.endsWith(":desc") -> {
                    suffixAscending = false
                    indexText = indexText.dropLast(DESC_SUFFIX_LENGTH)
                }
            }
        }
        val index = indexText.toIntOrNull() ?: fail("filter $name needs an index")
        if (index !in 0 until size) {
            fail("filter $name index $index is outside 0 until $size")
        }
        return Filter.Sort.Selection(index, ascending ?: suffixAscending ?: fallbackAscending)
    }
}

private fun filterValues(requested: JsonElement): MutableMap<String, ArrayDeque<SuppliedFilter>> {
    val entries = requested as? JsonArray ?: fail("filters must be an array")
    val remaining = LinkedHashMap<String, ArrayDeque<SuppliedFilter>>()
    for (entry in entries) {
        val pair = entry as? JsonObject ?: fail("each filter needs an object")
        val name = JsonParams.string(pair["name"]) ?: fail("filter name is required")
        val value = pair["value"] as? JsonPrimitive ?: fail("filter value is required for $name")
        val ascendingElement = pair["ascending"]
        val ascendingPrimitive = ascendingElement as? JsonPrimitive
        val ascending =
            when {
                ascendingElement == null -> {
                    null
                }

                ascendingPrimitive == null || ascendingPrimitive.isString ||
                    (ascendingPrimitive.content != "true" && ascendingPrimitive.content != "false") -> {
                    fail("filter $name ascending needs true or false")
                }

                else -> {
                    ascendingPrimitive.content.toBoolean()
                }
            }
        remaining.getOrPut(name) { ArrayDeque() }.addLast(SuppliedFilter(value, ascending))
    }
    return remaining
}

private fun applyTo(
    filters: FilterList,
    remaining: MutableMap<String, ArrayDeque<SuppliedFilter>>,
) {
    for (filter in filters) {
        if (remaining[filter.name]?.peekFirst()?.ascending != null && filter !is Filter.Sort) {
            fail("filter ${filter.name} ascending applies only to a sort filter")
        }
        if (!applyStructural(filter, remaining)) {
            applyValue(filter, remaining)
        }
    }
}

private fun applyStructural(
    filter: Filter<*>,
    remaining: MutableMap<String, ArrayDeque<SuppliedFilter>>,
): Boolean =
    when (filter) {
        is Filter.Group<*> -> {
            if (!remaining[filter.name].isNullOrEmpty()) {
                fail("filter ${filter.name} is structural and takes no value")
            }
            applyTo(FilterList(filter.filters.filterIsInstance<Filter<*>>()), remaining)
            true
        }

        is Filter.Header -> {
            if (!remaining[filter.name].isNullOrEmpty()) {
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
    remaining: MutableMap<String, ArrayDeque<SuppliedFilter>>,
) {
    fun poll(): SuppliedFilter? = remaining[filter.name]?.poll()

    when (filter) {
        is Filter.Text -> {
            poll()?.let { filter.state = textValue(it.value, filter.name) }
        }

        is Filter.Select<*> -> {
            poll()?.let {
                filter.state = indexValue(it.value, filter.name, filter.values.size)
            }
        }

        is Filter.Sort -> {
            poll()?.let { supplied ->
                filter.state = supplied.sortSelection(filter.values.size, filter.state.ascending, filter.name)
            }
        }

        is Filter.CheckBox -> {
            poll()?.let { filter.state = booleanValue(it.value, filter.name) }
        }

        is Filter.TriState -> {
            poll()?.let { filter.state = triStateValue(it.value, filter.name) }
        }

        else -> {
            if (!remaining[filter.name].isNullOrEmpty()) {
                fail("unsupported filter type for ${filter.name} (${filter.javaClass.simpleName})")
            }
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
