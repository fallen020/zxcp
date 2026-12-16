// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import kotlin.test.Test
import kotlin.test.assertEquals

class ModelNullabilityTest {
    @Test
    fun `nullable series fields become empty strings`() {
        val manga = SManga.create()
        manga.invokeStringSetter("setUrl")
        manga.invokeStringSetter("setTitle")
        manga.invokeStringSetter("setThumbnail_url")
        manga.invokeStringSetter("setArtist")
        manga.invokeStringSetter("setAuthor")
        manga.invokeStringSetter("setDescription")
        manga.invokeStringSetter("setGenre")

        assertEquals("", manga.url)
        assertEquals("", manga.title)
        assertEquals("", manga.thumbnail_url)
        assertEquals("", manga.artist)
        assertEquals("", manga.author)
        assertEquals("", manga.description)
        assertEquals("", manga.genre)
    }

    @Test
    fun `nullable chapter fields become empty strings`() {
        val chapter = SChapter.create()
        chapter.invokeStringSetter("setUrl")
        chapter.invokeStringSetter("setName")
        chapter.invokeStringSetter("setScanlator")

        assertEquals("", chapter.url)
        assertEquals("", chapter.name)
        assertEquals("", chapter.scanlator)
    }

    // Java and reflection callers can pass null through the setter descriptors
    // even though the Kotlin properties are non-null; the implementations
    // normalize those values to empty strings.
    private fun Any.invokeStringSetter(name: String) {
        val method = javaClass.getMethod(name, String::class.java)
        method.isAccessible = true
        method.invoke(this, null as String?)
    }
}
