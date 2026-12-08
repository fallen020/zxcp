// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import eu.kanade.tachiyomi.source.online.HttpSource
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import okhttp3.Headers
import okhttp3.Request
import kotlin.test.Test
import kotlin.test.assertEquals

class ImageHeadersTest {
    private val dispatcher = SourceDispatcher()
    private val source = HeaderSource()
    private val firstPage = Page(0, "https://example.invalid/1.png", null, null)
    private val secondPage = Page(1, "https://example.invalid/2.png", null, null)

    @Test
    fun `image headers carry the source referer and a custom header`() {
        val headers = dispatcher.pageHeaders(source, firstPage)

        assertEquals("https://example.invalid", headers["Referer"]?.singleOrNull())
        assertEquals("series", headers["X-Source-Tag"]?.singleOrNull())
    }

    @Test
    fun `each page supplies its own image headers`() {
        assertEquals("0", dispatcher.pageHeaders(source, firstPage)["X-Page-Id"]?.singleOrNull())
        assertEquals("1", dispatcher.pageHeaders(source, secondPage)["X-Page-Id"]?.singleOrNull())
    }

    @Test
    fun `multi valued headers serialize as a name and string array`() {
        val headers = dispatcher.pageHeaders(source, firstPage)
        val page = PageInfo(firstPage.index, firstPage.url, firstPage.imageUrl, headers)

        val encoded = Json.parseToJsonElement(Json.encodeToString(PageInfo.serializer(), page))
        val map = (encoded as JsonObject)["headers"] as JsonObject

        assertEquals(listOf("first", "second"), headers["X-Multi"])
        assertEquals(
            listOf<JsonElement>(JsonPrimitive("first"), JsonPrimitive("second")),
            map["x-multi"] as JsonArray,
        )
    }
}

private class HeaderSource : HttpSource() {
    override val name: String = "Header Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://example.invalid"

    override fun headersBuilder(): Headers.Builder =
        super
            .headersBuilder()
            .add("Referer", baseUrl)
            .add("X-Source-Tag", "series")

    override fun imageRequest(page: Page): Request =
        Request
            .Builder()
            .url(page.imageUrl ?: page.url)
            .headers(headers)
            .addHeader("X-Page-Id", page.index.toString())
            .addHeader("X-Multi", "first")
            .addHeader("X-Multi", "second")
            .build()

    override suspend fun getPopularManga(page: Int): MangasPage = unsupported()

    override suspend fun getLatestUpdates(page: Int): MangasPage = unsupported()

    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = unsupported()

    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate = unsupported()

    override suspend fun getPageList(chapter: SChapter): List<Page> = unsupported()

    private fun unsupported(): Nothing = throw UnsupportedOperationException("test double")
}
