// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import eu.kanade.tachiyomi.network.GET
import eu.kanade.tachiyomi.network.NetworkHelper
import eu.kanade.tachiyomi.network.POST
import eu.kanade.tachiyomi.source.CatalogueSource
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import eu.kanade.tachiyomi.source.online.HttpSource
import eu.kanade.tachiyomi.source.online.ParsedHttpSource
import kotlinx.coroutines.runBlocking
import okhttp3.Interceptor
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.ResponseBody.Companion.toResponseBody
import org.jsoup.nodes.Document
import org.jsoup.nodes.Element
import rx.Observable
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertSame
import kotlin.test.assertTrue

class HttpSourceBridgingTest {
    @Test
    fun `hook only source serves every call through the host defaults`() =
        runBlocking {
            val source = HookSource()

            assertEquals("Popular Series", source.getPopularManga(1).mangas[0].title)
            assertEquals("Latest Series", source.getLatestUpdates(1).mangas[0].title)
            assertEquals("Found Series", source.getSearchManga(1, "q", FilterList()).mangas[0].title)
            val manga = SManga.create().apply { url = "/series/1" }
            val update = source.getMangaUpdate(manga, emptyList(), fetchDetails = true, fetchChapters = true)
            assertEquals("Hook Series", update.manga.title)
            assertEquals("Chapter 1", update.chapters[0].name)
            val chapter = SChapter.create().apply { url = "/chapter/1" }
            val pages = source.getPageList(chapter)
            assertEquals(2, pages.size)
            assertEquals("https://cdn.invalid/1.png", source.getImageUrl(pages[0]))
            assertEquals("https://hook.invalid/pages/1.png", pages[0].url)
        }

    @Test
    fun `fetch only catalogue source serves suspend calls`() =
        runBlocking {
            val source = FetchOnlySource()
            assertEquals("Fetched", source.getPopularManga(1).mangas[0].title)
            assertEquals("Fetched", source.getLatestUpdates(1).mangas[0].title)
            assertEquals("Fetched", source.getSearchManga(1, "q", FilterList()).mangas[0].title)
            val chapter = SChapter.create()
            assertEquals(1, source.getPageList(chapter).size)
            val update =
                source.getMangaUpdate(
                    SManga.create(),
                    emptyList(),
                    fetchDetails = true,
                    fetchChapters = true,
                )
            assertEquals("Fetched", update.manga.title)
            assertEquals(1, update.chapters.size)
        }

    @Suppress("DEPRECATION") // exercises the deprecated fetch defaults directly
    @Test
    fun `plain source fetch defaults fail until overridden`() {
        val source = SuspendOnlySource()
        assertFailsWith<UnsupportedOperationException> { source.fetchMangaDetails(SManga.create()) }
        assertFailsWith<UnsupportedOperationException> { source.fetchPageList(SChapter.create()) }
    }

    @Test
    fun `parsed source serves calls from selectors`() =
        runBlocking {
            val source = ParsedSource()
            assertEquals("Parsed Series", source.getPopularManga(1).mangas[0].title)
            val manga = SManga.create().apply { url = "/series/9" }
            val update = source.getMangaUpdate(manga, emptyList(), fetchDetails = true, fetchChapters = true)
            assertEquals("Parsed Details", update.manga.title)
            assertEquals("Chapter 9", update.chapters[0].name)
            val chapter = SChapter.create().apply { url = "/chapter/9" }
            assertEquals("/p.png", source.getImageUrl(source.getPageList(chapter)[0]))
        }

    @Test
    fun `request helpers build get and post requests`() {
        val get = GET("https://example.invalid/a")
        assertEquals("GET", get.method)
        assertEquals("https://example.invalid/a", get.url.toString())

        val post = POST("https://example.invalid/b", body = "x=1".toRequestBody())
        assertEquals("POST", post.method)
    }

    @Suppress("DEPRECATION") // exercises the deprecated published client accessor directly
    @Test
    fun `cloudflare client is the configured client`() {
        val helper = NetworkHelper(Context())
        assertSame(helper.client, helper.cloudflareClient)
        assertTrue(helper.cloudflareClient.interceptors.isNotEmpty())
    }
}

private class HookSource : HttpSource() {
    override val name: String = "Hook Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://hook.invalid"

    override val client: OkHttpClient =
        cannedClient { request ->
            when (request.url.encodedPath) {
                "/popular" -> "Popular Series"
                "/latest" -> "Latest Series"
                "/search" -> "Found Series"
                "/series/1/details" -> "Hook Series|Series details"
                "/series/1/chapters" -> "Chapter 1|/chapter/1"
                "/chapter/1/pages" -> "/pages/1.png\n/pages/2.png"
                "/pages/1.png" -> "https://cdn.invalid/1.png"
                else -> error("unexpected path ${request.url}")
            }
        }

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun popularMangaParse(response: Response): MangasPage = pageOf(response.body.string())

    @Deprecated("Published deprecated hook")
    override fun latestUpdatesRequest(page: Int): Request = GET("$baseUrl/latest?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun latestUpdatesParse(response: Response): MangasPage = pageOf(response.body.string())

    @Deprecated("Published deprecated hook")
    override fun searchMangaRequest(
        page: Int,
        query: String,
        filters: FilterList,
    ): Request = GET("$baseUrl/search?q=$query&page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun searchMangaParse(response: Response): MangasPage = pageOf(response.body.string())

    @Deprecated("Published deprecated hook")
    override fun mangaDetailsRequest(manga: SManga): Request = GET("$baseUrl${manga.url}/details", headers)

    @Deprecated("Published deprecated hook")
    override fun mangaDetailsParse(response: Response): SManga {
        val parts = response.body.string().split("|")
        return SManga.create().apply {
            title = parts[0]
            description = parts.getOrElse(1) { "" }
        }
    }

    @Deprecated("Published deprecated hook")
    override fun chapterListRequest(manga: SManga): Request = GET("$baseUrl${manga.url}/chapters", headers)

    @Deprecated("Published deprecated hook")
    override fun chapterListParse(response: Response): List<SChapter> =
        response.body
            .string()
            .lines()
            .filter(String::isNotBlank)
            .map { line ->
                val parts = line.split("|")
                SChapter.create().apply {
                    name = parts[0]
                    url = parts.getOrElse(1) { "" }
                }
            }

    @Deprecated("Published deprecated hook")
    override fun pageListRequest(chapter: SChapter): Request = GET("$baseUrl${chapter.url}/pages", headers)

    @Deprecated("Published deprecated hook")
    override fun pageListParse(response: Response): List<Page> =
        response.body
            .string()
            .lines()
            .filter(String::isNotBlank)
            .mapIndexed { index, path -> Page(index, "$baseUrl$path") }

    @Deprecated("Published deprecated hook")
    override fun imageUrlParse(response: Response): String = response.body.string()

    private fun pageOf(title: String): MangasPage = MangasPage(listOf(mangaNamed(title)), false)
}

private class FetchOnlySource : CatalogueSource {
    override val id: Long = 42L
    override val name: String = "Fetch Only"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    @Deprecated("Published deprecated hook")
    override fun fetchPopularManga(page: Int): Observable<MangasPage> = Observable.just(pageOf())

    @Deprecated("Published deprecated hook")
    override fun fetchLatestUpdates(page: Int): Observable<MangasPage> = Observable.just(pageOf())

    @Deprecated("Published deprecated hook")
    override fun fetchSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): Observable<MangasPage> = Observable.just(pageOf())

    @Deprecated("Published deprecated hook")
    override fun fetchMangaDetails(manga: SManga): Observable<SManga> = Observable.just(fetchedManga())

    @Deprecated("Published deprecated hook")
    override fun fetchChapterList(manga: SManga): Observable<List<SChapter>> =
        Observable.just(listOf(SChapter.create().apply { name = "Chapter 1" }))

    @Deprecated("Published deprecated hook")
    override fun fetchPageList(chapter: SChapter): Observable<List<Page>> =
        Observable.just(listOf(Page(0, "https://example.invalid/1.png")))

    private fun fetchedManga(): SManga = SManga.create().apply { title = "Fetched" }

    private fun pageOf(): MangasPage = MangasPage(listOf(SManga.create().apply { title = "Fetched" }), false)
}

private class SuspendOnlySource : CatalogueSource {
    override val id: Long = 7L
    override val name: String = "Suspend Only"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    override suspend fun getPopularManga(page: Int): MangasPage = MangasPage(emptyList(), false)

    override suspend fun getLatestUpdates(page: Int): MangasPage = MangasPage(emptyList(), false)

    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = MangasPage(emptyList(), false)

    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate = SMangaUpdate(manga, chapters)

    override suspend fun getPageList(chapter: SChapter): List<Page> = emptyList()
}

@Suppress("DEPRECATION") // exercises the deprecated published parsed source class deliberately
private class ParsedSource : ParsedHttpSource() {
    override val name: String = "Parsed Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://parsed.invalid"

    override val client: OkHttpClient =
        cannedClient { request ->
            when (request.url.encodedPath) {
                "/popular" -> {
                    """<a class="m" href="/series/9">Parsed Series</a>"""
                }

                "/series/9" -> {
                    """<h1>Parsed Details</h1><ul><li class="c"><a href="/chapter/9">Chapter 9</a></li></ul>"""
                }

                "/chapter/9" -> {
                    """<img id="pic" src="/p.png">"""
                }

                else -> {
                    error("unexpected path ${request.url}")
                }
            }
        }

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun latestUpdatesRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun searchMangaRequest(
        page: Int,
        query: String,
        filters: FilterList,
    ): Request = GET("$baseUrl/popular?page=$page", headers)

    override fun popularMangaSelector(): String = "a.m"

    override fun popularMangaFromElement(element: Element): SManga =
        SManga.create().apply {
            title = element.text()
            url = element.attr("href")
        }

    override fun popularMangaNextPageSelector(): String? = null

    override fun searchMangaSelector(): String = popularMangaSelector()

    override fun searchMangaFromElement(element: Element): SManga = popularMangaFromElement(element)

    override fun searchMangaNextPageSelector(): String? = null

    override fun latestUpdatesSelector(): String = popularMangaSelector()

    override fun latestUpdatesFromElement(element: Element): SManga = popularMangaFromElement(element)

    override fun latestUpdatesNextPageSelector(): String? = null

    override fun mangaDetailsParse(document: Document): SManga =
        SManga.create().apply {
            title = document.selectFirst("h1")?.text() ?: ""
        }

    override fun chapterListSelector(): String = "li.c a"

    override fun chapterFromElement(element: Element): SChapter =
        SChapter.create().apply {
            name = element.text()
            url = element.attr("href")
        }

    override fun pageListParse(document: Document): List<Page> {
        document.selectFirst("#pic") ?: error("missing page image element")
        return listOf(Page(0, "$baseUrl/chapter/9"))
    }

    override fun imageUrlParse(document: Document): String = document.selectFirst("#pic")?.attr("src") ?: ""
}

private fun mangaNamed(title: String): SManga = SManga.create().apply { this.title = title }

private fun cannedClient(body: (Request) -> String): OkHttpClient =
    OkHttpClient
        .Builder()
        .addInterceptor(
            Interceptor { chain ->
                val request = chain.request()
                Response
                    .Builder()
                    .request(request)
                    .protocol(Protocol.HTTP_1_1)
                    .code(200)
                    .message("OK")
                    .body(body(request).toResponseBody("text/plain".toMediaType()))
                    .build()
            },
        ).build()
