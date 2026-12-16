// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model

/** The filters a source publishes, in display order. */
data class FilterList(
    val list: List<Filter<*>>,
) : List<Filter<*>> by list {
    /** Builds a list from vararg filters. */
    constructor(vararg filters: Filter<*>) : this(filters.toList())
}
