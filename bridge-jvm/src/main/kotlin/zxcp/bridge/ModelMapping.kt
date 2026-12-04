// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga

/** Maps source models to the wire representation. */
object ModelMapping {
    /** Maps one series to wire fields. */
    fun series(manga: SManga) =
        SeriesInfo(
            url = manga.url,
            title = manga.title,
            thumbnailUrl = manga.getThumbnail_url(),
            artist = manga.artist,
            author = manga.author,
            status = manga.status,
            description = manga.description,
            genre = manga.genre,
        )

    /** Maps one chapter to wire fields. */
    fun chapter(chapter: SChapter) =
        ChapterInfo(
            url = chapter.url,
            name = chapter.name,
            chapterNumber = chapter.getChapter_number(),
            scanlator = chapter.scanlator,
            dateUpload = chapter.getDate_upload(),
        )
}
