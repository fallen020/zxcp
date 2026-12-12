// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source

import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import rx.Observable

/** The source surface an extension implements. */
interface Source {
    val id: Long
    val name: String
    val supportsLatest: Boolean

    fun getFilterList(): FilterList = FilterList(emptyList())

    suspend fun getPopularManga(page: Int): MangasPage

    suspend fun getLatestUpdates(page: Int): MangasPage

    suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage

    suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate

    suspend fun getPageList(chapter: SChapter): List<Page>

    /** Legacy details fetch. Throws until a source overrides it. */
    @Deprecated("Use the combined suspend API instead")
    fun fetchMangaDetails(manga: SManga): Observable<SManga> = throw UnsupportedOperationException("fetchMangaDetails is not implemented")

    /** Legacy chapter list fetch. Throws until a source overrides it. */
    @Deprecated("Use the combined suspend API instead")
    fun fetchChapterList(manga: SManga): Observable<List<SChapter>> =
        throw UnsupportedOperationException("fetchChapterList is not implemented")

    /** Legacy page list fetch. Throws until a source overrides it. */
    @Deprecated("Use the suspend API instead")
    fun fetchPageList(chapter: SChapter): Observable<List<Page>> = throw UnsupportedOperationException("fetchPageList is not implemented")
}
