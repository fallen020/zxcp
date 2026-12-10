// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.util.Base64
import eu.kanade.tachiyomi.source.UnmeteredSource
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import eu.kanade.tachiyomi.source.online.HttpSource
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class HostApiSurfaceTest {
    @Test
    fun `unmetered source is an interface in the api`() {
        assertTrue(UnmeteredSource::class.java.isInterface)
        assertEquals(
            "eu.kanade.tachiyomi.source.UnmeteredSource",
            UnmeteredSource::class.java.name,
        )
    }

    @Test
    fun `base64 decode ignores whitespace and missing padding`() {
        val wrapped = Base64.decode("aGVs\nbG8=", Base64.DEFAULT)
        assertEquals("hello", String(wrapped, Charsets.UTF_8))

        val unpadded = Base64.decode("aGVsbG8", Base64.DEFAULT)
        assertEquals("hello", String(unpadded, Charsets.UTF_8))
    }

    @Test
    fun `base64 url safe flags decode the web alphabet`() {
        val expected = byteArrayOf(-5, -1)

        assertContentEquals(expected, Base64.decode("-_8", Base64.URL_SAFE))
        assertContentEquals(expected, Base64.decode("-_8=", Base64.URL_SAFE or Base64.NO_WRAP))
    }

    @Test
    fun `page builds with the published default arguments`() {
        assertEquals("https://example.invalid/1.png", Page(0, "https://example.invalid/1.png").url)
        assertEquals(null, Page(0, "https://example.invalid/1.png").imageUrl)
        assertEquals("https://img.invalid/1.png", Page(1, "p", "https://img.invalid/1.png").imageUrl)
    }

    @Test
    fun `mangas page exposes components and copy defaults`() {
        val page = MangasPage(emptyList(), true)

        assertEquals(emptyList(), page.component1())
        assertEquals(true, page.component2())
        assertEquals(true, page.copy().hasNextPage)
        assertEquals(false, page.copy(hasNextPage = false).hasNextPage)
    }

    @Test
    fun `http source id uses the versioned lowercase name`() {
        val source = IdSource("Comic Asura", "en")

        assertEquals(1, source.versionId)
        assertEquals(499082788596590240L, source.id)
    }
}

private class IdSource(
    override val name: String,
    override val lang: String,
) : HttpSource() {
    override val baseUrl: String = "https://example.invalid"

    override suspend fun getPopularManga(page: Int): MangasPage = throw UnsupportedOperationException("test double")

    override suspend fun getLatestUpdates(page: Int): MangasPage = throw UnsupportedOperationException("test double")

    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = throw UnsupportedOperationException("test double")

    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate = throw UnsupportedOperationException("test double")

    override suspend fun getPageList(chapter: SChapter): List<Page> = throw UnsupportedOperationException("test double")
}
