// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model

import kotlinx.serialization.json.JsonObject

/** Chapter metadata returned by sources. */
interface SChapter {
    var url: String
    var name: String

    @Suppress("ktlint:standard:property-naming") // published accessor name
    var chapter_number: Float
    var scanlator: String

    @Suppress("ktlint:standard:property-naming") // published accessor name
    var date_upload: Long
    var memo: JsonObject

    companion object {
        fun create(): SChapter = SChapterImpl()
    }
}
