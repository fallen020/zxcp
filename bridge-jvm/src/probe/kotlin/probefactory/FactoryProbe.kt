// SPDX-License-Identifier: GPL-3.0-or-later

package probefactory

import eu.kanade.tachiyomi.network.GET
import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.SourceFactory
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.online.HttpSource
import okhttp3.Request
import okhttp3.Response

/** Factory probe publishing two hook-pattern sources. */
class FactoryProbe : SourceFactory {
    override fun createSources(): List<Source> = listOf(FactoryAlpha(), FactoryBeta())
}

/** First factory probe source. */
class FactoryAlpha : HttpSource() {
    override val name: String = "Factory Alpha"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    override val baseUrl: String
        get() = System.getProperty("zxcp.probe.baseUrl") ?: "http://127.0.0.1:9"

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun popularMangaParse(response: Response): MangasPage = parsePage(response.body.string())
}

/** Second factory probe source. */
class FactoryBeta : HttpSource() {
    override val name: String = "Factory Beta"
    override val lang: String = "fr"
    override val supportsLatest: Boolean = true

    override val baseUrl: String
        get() = System.getProperty("zxcp.probe.baseUrl") ?: "http://127.0.0.1:9"

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun popularMangaParse(response: Response): MangasPage = parsePage(response.body.string())
}

private fun parsePage(body: String): MangasPage {
    val mangas =
        body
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
