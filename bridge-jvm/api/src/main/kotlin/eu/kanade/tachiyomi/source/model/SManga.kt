// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model

import kotlinx.serialization.json.JsonObject

/** Series metadata returned and updated by sources. */
interface SManga {
    var url: String
    var title: String

    @Suppress("ktlint:standard:property-naming") // published accessor name
    var thumbnail_url: String
    var artist: String
    var author: String
    var status: Int
    var description: String
    var genre: String

    @Suppress("ktlint:standard:property-naming") // published accessor name
    var update_strategy: UpdateStrategy
    var memo: JsonObject
    var initialized: Boolean

    companion object {
        const val UNKNOWN = 0
        const val ONGOING = 1
        const val COMPLETED = 2
        const val LICENSED = 3
        const val PUBLISHING_FINISHED = 4
        const val CANCELLED = 5
        const val ON_HIATUS = 6

        fun create(): SManga = SMangaImpl()
    }
}
