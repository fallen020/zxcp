// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source

import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.async
import kotlinx.coroutines.supervisorScope
import kotlinx.coroutines.suspendCancellableCoroutine
import rx.Observable
import rx.Subscriber
import rx.Subscription
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/** A source that catalogues one language. */
interface CatalogueSource : Source {
    /** Language code of this catalogue. */
    val lang: String

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    override suspend fun getPopularManga(page: Int): MangasPage = fetchPopularManga(page).awaitSingle()

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    override suspend fun getLatestUpdates(page: Int): MangasPage = fetchLatestUpdates(page).awaitSingle()

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = fetchSearchManga(page, query, filters).awaitSingle()

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate =
        supervisorScope {
            val details = if (fetchDetails) async { fetchMangaDetails(manga).awaitSingle() } else null
            val chapterList = if (fetchChapters) async { fetchChapterList(manga).awaitSingle() } else null
            SMangaUpdate(details?.await() ?: manga, chapterList?.await() ?: chapters)
        }

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    override suspend fun getPageList(chapter: SChapter): List<Page> = fetchPageList(chapter).awaitSingle()

    /** Legacy popular fetch bridging to the suspend entry point. */
    @Deprecated("Use the suspend API instead")
    fun fetchPopularManga(page: Int): Observable<MangasPage> = throw UnsupportedOperationException("fetchPopularManga is not implemented")

    /** Legacy search fetch bridging to the suspend entry point. */
    @Deprecated("Use the suspend API instead")
    fun fetchSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): Observable<MangasPage> = throw UnsupportedOperationException("fetchSearchManga is not implemented")

    /** Legacy latest-updates fetch bridging to the suspend entry point. */
    @Deprecated("Use the suspend API instead")
    fun fetchLatestUpdates(page: Int): Observable<MangasPage> = throw UnsupportedOperationException("fetchLatestUpdates is not implemented")
}

/** Awaits the single value of this observable, unsubscribing when cancelled. */
internal suspend fun <T> Observable<T>.awaitSingle(): T = single().awaitOne()

private suspend fun <T> Observable<T>.awaitOne(): T =
    suspendCancellableCoroutine { continuation ->
        val subscription =
            subscribe(
                object : Subscriber<T>() {
                    override fun onStart() {
                        request(1)
                    }

                    override fun onNext(t: T) {
                        if (continuation.isActive) {
                            continuation.resume(t)
                        }
                    }

                    override fun onCompleted() {
                        if (continuation.isActive) {
                            continuation.resumeWithException(
                                IllegalStateException("observable completed without a value"),
                            )
                        }
                    }

                    override fun onError(error: Throwable) {
                        if (continuation.isActive) {
                            continuation.resumeWithException(error)
                        }
                    }
                },
            )
        continuation.unsubscribeOnCancellation(subscription)
    }

private fun <T> CancellableContinuation<T>.unsubscribeOnCancellation(subscription: Subscription) {
    invokeOnCancellation { subscription.unsubscribe() }
}
