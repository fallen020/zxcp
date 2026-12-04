// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import kotlin.test.Test
import kotlin.test.assertEquals

class ModelNullabilityTest {
    @Test
    fun `nullable series fields become empty strings`() {
        val manga = SManga.createManga()
        manga.setUrl(null)
        manga.setTitle(null)
        manga.setThumbnail_url(null)
        manga.setArtist(null)
        manga.setAuthor(null)
        manga.setDescription(null)
        manga.setGenre(null)

        assertEquals("", manga.url)
        assertEquals("", manga.title)
        assertEquals("", manga.getThumbnail_url())
        assertEquals("", manga.artist)
        assertEquals("", manga.author)
        assertEquals("", manga.description)
        assertEquals("", manga.genre)
    }

    @Test
    fun `nullable chapter fields become empty strings`() {
        val chapter = SChapter.createChapter()
        chapter.setUrl(null)
        chapter.setName(null)
        chapter.setScanlator(null)

        assertEquals("", chapter.url)
        assertEquals("", chapter.name)
        assertEquals("", chapter.scanlator)
    }
}
