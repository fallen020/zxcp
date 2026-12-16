// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga

object ModelMapping {
    fun series(manga: SManga) =
        SeriesInfo(
            url = manga.url,
            title = manga.title,
            thumbnailUrl = manga.thumbnail_url,
            artist = manga.artist,
            author = manga.author,
            status = manga.status,
            description = manga.description,
            genre = manga.genre,
        )

    fun chapter(chapter: SChapter) =
        ChapterInfo(
            url = chapter.url,
            name = chapter.name,
            chapterNumber = chapter.chapter_number,
            scanlator = chapter.scanlator,
            dateUpload = chapter.date_upload,
        )
}
