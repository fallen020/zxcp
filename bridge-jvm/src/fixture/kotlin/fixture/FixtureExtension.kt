// SPDX-License-Identifier: GPL-3.0-or-later

package fixture

import eu.kanade.tachiyomi.source.CatalogueSource
import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.SourceFactory
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate

/** Publishes the sources used by the local loading test. */
class FixtureFactory : SourceFactory {
    override fun createSources(): List<Source> = listOf(AlphaSource(), QuietSource())
}

/** A source with full support. */
class AlphaSource : CatalogueSource {
    override val id: Long = 1234567890123456789L
    override val name: String = "Fixture Alpha"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    override fun getFilterList(): FilterList = FilterList(emptyList())

    override suspend fun getPopularManga(page: Int): MangasPage {
        val result = series()
        return MangasPage(listOf(result), false)
    }

    override suspend fun getLatestUpdates(page: Int): MangasPage {
        val result = series()
        return MangasPage(listOf(result), false)
    }

    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = MangasPage(listOf(series()), false)

    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate {
        println("fixture diagnostic on stdout")
        return SMangaUpdate(series(), listOf(chapter(1), chapter(2)))
    }

    override suspend fun getPageList(chapter: SChapter): List<Page> =
        listOf(
            Page(0, "https://fixture.test/page/1.png", null, null),
        )
}

/** A source that cannot list latest updates. */
class QuietSource : CatalogueSource {
    override val id: Long = 8765432109876543210L
    override val name: String = "Fixture Quiet"
    override val lang: String = "fr"
    override val supportsLatest: Boolean = false

    override fun getFilterList(): FilterList = FilterList(emptyList())

    override suspend fun getPopularManga(page: Int): MangasPage {
        val result = series()
        return MangasPage(listOf(result), false)
    }

    override suspend fun getLatestUpdates(page: Int): MangasPage {
        val reason = "latest updates are not supported"
        throw UnsupportedOperationException(reason)
    }

    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = MangasPage(listOf(series()), false)

    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate = SMangaUpdate(series(), listOf(chapter(1)))

    override suspend fun getPageList(chapter: SChapter): List<Page> = emptyList()
}

private fun series(): SManga =
    SManga.create().apply {
        url = "https://fixture.test/series"
        title = "Fixture Series"
        thumbnail_url = "https://fixture.test/cover.jpg"
        artist = "Fixture Artist"
        author = "Fixture Author"
        status = SManga.ONGOING
        description = "A local fixture series."
        genre = "Action, Drama"
    }

private fun chapter(number: Int): SChapter =
    SChapter.create().apply {
        url = "https://fixture.test/chapter/$number"
        name = "Chapter $number"
        chapter_number = number.toFloat()
        date_upload = 1_700_000_000_000L + number
    }
