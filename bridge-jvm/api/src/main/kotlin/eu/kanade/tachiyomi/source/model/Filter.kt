// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model

/** One searchable criterion a source publishes, with its current state. */
abstract class Filter<T>(
    val name: String,
    var state: T,
) {
    /** Structural heading with no value. */
    open class Header(
        name: String,
    ) : Filter<Any?>(name, null)

    /** Structural separator with no value. */
    open class Separator(
        name: String = "",
    ) : Filter<Any?>(name, null)

    /** Filter choosing one value from a list. */
    open class Select<V>(
        name: String,
        val values: Array<V>,
        state: Int = 0,
    ) : Filter<Int>(name, state)

    /** Free-text filter. */
    open class Text(
        name: String,
        state: String = "",
    ) : Filter<String>(name, state)

    /** Boolean filter. */
    open class CheckBox(
        name: String,
        state: Boolean = false,
    ) : Filter<Boolean>(name, state)

    /** Three-state filter: ignored, included, or excluded. */
    open class TriState(
        name: String,
        state: Int = STATE_IGNORE,
    ) : Filter<Int>(name, state) {
        /** Returns whether this filter is ignored. */
        fun isIgnored(): Boolean = state == STATE_IGNORE

        /** Returns whether this filter is included. */
        fun isIncluded(): Boolean = state == STATE_INCLUDE

        /** Returns whether this filter is excluded. */
        fun isExcluded(): Boolean = state == STATE_EXCLUDE

        companion object {
            /** State that ignores the criterion. */
            const val STATE_IGNORE = 0

            /** State that requires the criterion. */
            const val STATE_INCLUDE = 1

            /** State that excludes the criterion. */
            const val STATE_EXCLUDE = 2
        }
    }

    /** Filter grouping related filters under one heading. */
    open class Group<V>(
        name: String,
        filters: List<V>,
    ) : Filter<List<V>>(name, filters) {
        /** The grouped filters. Reads the current state, so reassignment stays visible. */
        val filters: List<V>
            get() = state
    }

    /** Filter choosing a sort order from a list. */
    open class Sort(
        name: String,
        val values: Array<String>,
        state: Selection = Selection(),
    ) : Filter<Sort.Selection>(name, state) {
        /** Chosen sort index and direction. */
        data class Selection(
            val index: Int = 0,
            val ascending: Boolean = true,
        )
    }
}
