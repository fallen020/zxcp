// SPDX-License-Identifier: GPL-3.0-or-later

package probeparsed

import eu.kanade.tachiyomi.network.GET
import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.SourceFactory
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.online.HttpSource
import eu.kanade.tachiyomi.source.online.ParsedHttpSource
import okhttp3.Request
import okhttp3.Response
import org.jsoup.nodes.Document
import org.jsoup.nodes.Element

/** Factory probe publishing a parsed source and a direct image source. */
class ParsedFactory : SourceFactory {
    override fun createSources(): List<Source> = listOf(ParsedProbeSource(), DirectProbeSource())
}

/** Selector-based probe source returning a relative image URL. */
@Suppress("DEPRECATION") // exercises the deprecated published parsed source class deliberately
class ParsedProbeSource : ParsedHttpSource() {
    override val name: String = "Parsed Probe"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    override val baseUrl: String
        get() = System.getProperty("zxcp.probe.baseUrl") ?: "http://127.0.0.1:9"

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/parsed/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun latestUpdatesRequest(page: Int): Request = GET("$baseUrl/parsed/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun searchMangaRequest(
        page: Int,
        query: String,
        filters: eu.kanade.tachiyomi.source.model.FilterList,
    ): Request = GET("$baseUrl/parsed/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun chapterListRequest(manga: SManga): Request = GET("$baseUrl${manga.url}/chapters", headers)

    override fun popularMangaSelector(): String = "a.m"

    override fun popularMangaFromElement(element: Element): SManga =
        SManga.create().apply {
            title = element.text()
            url = element.attr("href")
        }

    override fun popularMangaNextPageSelector(): String? = null

    override fun searchMangaSelector(): String = "a.m"

    override fun searchMangaFromElement(element: Element): SManga = popularMangaFromElement(element)

    override fun searchMangaNextPageSelector(): String? = null

    override fun latestUpdatesSelector(): String = "a.m"

    override fun latestUpdatesFromElement(element: Element): SManga = popularMangaFromElement(element)

    override fun latestUpdatesNextPageSelector(): String? = null

    override fun mangaDetailsParse(document: Document): SManga = SManga.create().apply { title = document.selectFirst("h1")?.text() ?: "" }

    override fun chapterListSelector(): String = "li.c a"

    override fun chapterFromElement(element: Element): SChapter =
        SChapter.create().apply {
            name = element.text()
            url = element.attr("href")
        }

    override fun pageListParse(document: Document): List<Page> = listOf(Page(0, document.baseUri()))

    override fun imageUrlParse(document: Document): String = document.selectFirst("#pic")?.attr("src") ?: ""
}

/** Probe source overriding the suspend image URL entry point directly. */
class DirectProbeSource : HttpSource() {
    override val name: String = "Direct Probe"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    override val baseUrl: String
        get() = System.getProperty("zxcp.probe.baseUrl") ?: "http://127.0.0.1:9"

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun popularMangaParse(response: Response): MangasPage {
        val mangas =
            response.body
                .string()
                .lines()
                .filter(String::isNotBlank)
                .map { line ->
                    val parts = line.split("|")
                    SManga.create().apply {
                        title = parts.getOrElse(0) { "" }
                        url = parts.getOrElse(1) { "" }
                        thumbnail_url = parts.getOrElse(2) { "" }
                    }
                }
        return MangasPage(mangas, false)
    }

    @Deprecated("Published deprecated hook")
    override fun pageListParse(response: Response): List<Page> = listOf(Page(0, "$baseUrl/viewer/1"))

    override suspend fun getImageUrl(page: Page): String = "https://images.invalid/direct-${page.index}.png"
}
