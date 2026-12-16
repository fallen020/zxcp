// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.online

import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.util.asJsoup
import okhttp3.Response
import org.jsoup.nodes.Document
import org.jsoup.nodes.Element

/** An HTTP source that parses response documents with CSS selectors. */
@Deprecated("In most cases sources only require a subset of the methods from this class")
abstract class ParsedHttpSource : HttpSource() {
    /** Parses popular series from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun popularMangaParse(response: Response): MangasPage {
        val document = response.asJsoup()
        val mangas = document.select(popularMangaSelector()).map { popularMangaFromElement(it) }
        val hasNextPage = popularMangaNextPageSelector()?.let { document.select(it).firstOrNull() } != null
        return MangasPage(mangas, hasNextPage)
    }

    /** Returns the selector for popular series. */
    protected abstract fun popularMangaSelector(): String

    /** Builds a series from one matched element. */
    protected abstract fun popularMangaFromElement(element: Element): SManga

    /** Returns the selector for the next popular page, or nothing when there is none. */
    protected abstract fun popularMangaNextPageSelector(): String?

    /** Parses search results from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun searchMangaParse(response: Response): MangasPage {
        val document = response.asJsoup()
        val mangas = document.select(searchMangaSelector()).map { searchMangaFromElement(it) }
        val hasNextPage = searchMangaNextPageSelector()?.let { document.select(it).firstOrNull() } != null
        return MangasPage(mangas, hasNextPage)
    }

    /** Returns the selector for search results. */
    protected abstract fun searchMangaSelector(): String

    /** Builds a series from one matched search element. */
    protected abstract fun searchMangaFromElement(element: Element): SManga

    /** Returns the selector for the next search page, or nothing when there is none. */
    protected abstract fun searchMangaNextPageSelector(): String?

    /** Parses latest series from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun latestUpdatesParse(response: Response): MangasPage {
        val document = response.asJsoup()
        val mangas = document.select(latestUpdatesSelector()).map { latestUpdatesFromElement(it) }
        val hasNextPage = latestUpdatesNextPageSelector()?.let { document.select(it).firstOrNull() } != null
        return MangasPage(mangas, hasNextPage)
    }

    /** Returns the selector for latest series. */
    protected abstract fun latestUpdatesSelector(): String

    /** Builds a series from one matched latest element. */
    protected abstract fun latestUpdatesFromElement(element: Element): SManga

    /** Returns the selector for the next latest page, or nothing when there is none. */
    protected abstract fun latestUpdatesNextPageSelector(): String?

    /** Parses series details from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun mangaDetailsParse(response: Response): SManga = mangaDetailsParse(response.asJsoup())

    /** Builds series details from a parsed document. */
    protected abstract fun mangaDetailsParse(document: Document): SManga

    /** Parses chapters from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun chapterListParse(response: Response): List<SChapter> {
        val document = response.asJsoup()
        return document.select(chapterListSelector()).map { chapterFromElement(it) }
    }

    /** Returns the selector for chapters. */
    protected abstract fun chapterListSelector(): String

    /** Builds a chapter from one matched element. */
    protected abstract fun chapterFromElement(element: Element): SChapter

    /** Parses pages from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun pageListParse(response: Response): List<Page> = pageListParse(response.asJsoup())

    /** Builds pages from a parsed document. */
    protected abstract fun pageListParse(document: Document): List<Page>

    /** Parses the image URL from a response document. */
    @Deprecated("Use the document parse hook instead")
    override fun imageUrlParse(response: Response): String = imageUrlParse(response.asJsoup())

    /** Returns the image URL from a parsed document. */
    protected abstract fun imageUrlParse(document: Document): String
}
