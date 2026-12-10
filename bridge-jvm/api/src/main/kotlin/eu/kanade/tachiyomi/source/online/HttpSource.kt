// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.online

import android.content.Context
import eu.kanade.tachiyomi.network.GET
import eu.kanade.tachiyomi.network.NetworkHelper
import eu.kanade.tachiyomi.network.asObservableSuccess
import eu.kanade.tachiyomi.source.CatalogueSource
import eu.kanade.tachiyomi.source.awaitSingle
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import okhttp3.Headers
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import rx.Observable
import java.net.URI
import java.net.URISyntaxException
import java.security.MessageDigest

/** A source that reads series and chapters from a website. */
abstract class HttpSource : CatalogueSource {
    /** Network service shared by online sources. */
    protected open val network: NetworkHelper
        get() = sharedNetwork()

    /** Base URL of the website, without a trailing slash. */
    abstract val baseUrl: String

    /** Returns the base URL opened for this source. */
    open fun getHomeUrl(): String = baseUrl

    /** Version used to generate the source id. */
    open val versionId: Int
        get() = DEFAULT_VERSION_ID

    /** Generated id from the source name, language, and version. */
    override val id: Long
        get() = generateId(name, lang, versionId)

    /** Online sources can report latest updates unless they opt out. */
    override val supportsLatest: Boolean
        get() = true

    /** Headers sent with requests made by this source. */
    val headers: Headers by lazy { headersBuilder().build() }

    /** HTTP client used by this source. */
    open val client: OkHttpClient
        get() = network.client

    /** Builds the default request headers for this source. */
    protected open fun headersBuilder(): Headers.Builder =
        Headers
            .Builder()
            .add("User-Agent", NetworkHelper.DEFAULT_USER_AGENT)
            .add("Accept-Language", "en-US,en;q=0.9")

    override fun toString(): String = "$name (${lang.uppercase()})"

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the suspend API instead")
    override fun fetchPopularManga(page: Int): Observable<MangasPage> =
        client
            .newCall(popularMangaRequest(page))
            .asObservableSuccess()
            .map { popularMangaParse(it) }

    @Deprecated("Override a suspend entry point instead")
    protected open fun popularMangaRequest(page: Int): Request =
        throw UnsupportedOperationException("popular manga request is not implemented")

    @Deprecated("Override a suspend entry point instead")
    protected open fun popularMangaParse(response: Response): MangasPage =
        throw UnsupportedOperationException("popular manga parse is not implemented")

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the suspend API instead")
    override fun fetchSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): Observable<MangasPage> =
        client
            .newCall(searchMangaRequest(page, query, filters))
            .asObservableSuccess()
            .map { searchMangaParse(it) }

    @Deprecated("Override a suspend entry point instead")
    protected open fun searchMangaRequest(
        page: Int,
        query: String,
        filters: FilterList,
    ): Request = throw UnsupportedOperationException("search manga request is not implemented")

    @Deprecated("Override a suspend entry point instead")
    protected open fun searchMangaParse(response: Response): MangasPage =
        throw UnsupportedOperationException("search manga parse is not implemented")

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the suspend API instead")
    override fun fetchLatestUpdates(page: Int): Observable<MangasPage> =
        client
            .newCall(latestUpdatesRequest(page))
            .asObservableSuccess()
            .map { latestUpdatesParse(it) }

    @Deprecated("Override a suspend entry point instead")
    protected open fun latestUpdatesRequest(page: Int): Request =
        throw UnsupportedOperationException("latest updates request is not implemented")

    @Deprecated("Override a suspend entry point instead")
    protected open fun latestUpdatesParse(response: Response): MangasPage =
        throw UnsupportedOperationException("latest updates parse is not implemented")

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the combined suspend API instead")
    override fun fetchMangaDetails(manga: SManga): Observable<SManga> =
        client
            .newCall(mangaDetailsRequest(manga))
            .asObservableSuccess()
            .map { mangaDetailsParse(it).apply { initialized = true } }

    @Deprecated("Override a suspend entry point instead")
    open fun mangaDetailsRequest(manga: SManga): Request = GET(baseUrl + manga.url, headers)

    @Deprecated("Override a suspend entry point instead")
    protected open fun mangaDetailsParse(response: Response): SManga =
        throw UnsupportedOperationException("manga details parse is not implemented")

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the combined suspend API instead")
    override fun fetchChapterList(manga: SManga): Observable<List<SChapter>> =
        client
            .newCall(chapterListRequest(manga))
            .asObservableSuccess()
            .map { chapterListParse(it) }

    @Deprecated("Override a suspend entry point instead")
    protected open fun chapterListRequest(manga: SManga): Request = GET(baseUrl + manga.url, headers)

    @Deprecated("Override a suspend entry point instead")
    protected open fun chapterListParse(response: Response): List<SChapter> =
        throw UnsupportedOperationException("chapter list parse is not implemented")

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the suspend API instead")
    override fun fetchPageList(chapter: SChapter): Observable<List<Page>> =
        client
            .newCall(pageListRequest(chapter))
            .asObservableSuccess()
            .map { pageListParse(it) }

    @Deprecated("Override a suspend entry point instead")
    protected open fun pageListRequest(chapter: SChapter): Request = GET(baseUrl + chapter.url, headers)

    @Deprecated("Override a suspend entry point instead")
    protected open fun pageListParse(response: Response): List<Page> =
        throw UnsupportedOperationException("page list parse is not implemented")

    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    @Deprecated("Use the suspend API instead")
    open fun fetchImageUrl(page: Page): Observable<String> =
        client
            .newCall(imageUrlRequest(page))
            .asObservableSuccess()
            .map { imageUrlParse(it) }

    /** Returns the image URL for a page whose parsed image URL is missing. */
    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    open suspend fun getImageUrl(page: Page): String = fetchImageUrl(page).awaitSingle()

    @Deprecated("Override a suspend entry point instead")
    protected open fun imageUrlRequest(page: Page): Request = GET(page.url, headers)

    @Deprecated("Override a suspend entry point instead")
    protected open fun imageUrlParse(response: Response): String = throw UnsupportedOperationException("image url parse is not implemented")

    /** Builds the request for a page image. */
    protected open fun imageRequest(page: Page): Request = GET(page.imageUrl ?: page.url, headers)

    /** Returns the headers carried by the image request for a page. */
    fun imageRequestHeaders(page: Page): Headers = imageRequest(page).headers

    /** Stores a chapter URL without its scheme and domain. */
    fun SChapter.setUrlWithoutDomain(url: String) {
        this.url = getUrlWithoutDomain(url)
    }

    /** Stores a series URL without its scheme and domain. */
    fun SManga.setUrlWithoutDomain(url: String) {
        this.url = getUrlWithoutDomain(url)
    }

    /** Returns the published URL of a series. */
    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    open fun getMangaUrl(manga: SManga): String = mangaDetailsRequest(manga).url.toString()

    /** Returns the published URL of a chapter. */
    @Suppress("DEPRECATION") // bridging calls the deprecated published hook
    open fun getChapterUrl(chapter: SChapter): String = pageListRequest(chapter).url.toString()

    /** Prepares a chapter before it is stored. The default keeps it as parsed. */
    @Deprecated("Prepare chapters while constructing them")
    open fun prepareNewChapter(
        chapter: SChapter,
        manga: SManga,
    ) {
    }

    /** Generates a source id from a name, language, and version. */
    protected open fun generateId(
        name: String,
        lang: String,
        versionId: Int,
    ): Long {
        val digest =
            MessageDigest
                .getInstance("MD5")
                .digest("${name.lowercase()}/$lang/$versionId".toByteArray())
        var result = 0L
        for (index in 0 until ID_BYTES) {
            result = (result shl BYTE_SHIFT) or (digest[index].toLong() and BYTE_MASK)
        }
        return result and Long.MAX_VALUE
    }

    private fun getUrlWithoutDomain(url: String): String =
        try {
            val uri = URI(url.replace(" ", "%20"))
            buildString {
                append(uri.path.orEmpty())
                uri.query?.let { append("?").append(it) }
                uri.fragment?.let { append("#").append(it) }
            }
        } catch (_: URISyntaxException) {
            url
        }

    private companion object {
        const val DEFAULT_VERSION_ID = 1
        const val ID_BYTES = 8
        const val BYTE_SHIFT = 8
        const val BYTE_MASK = 0xffL

        val SHARED_NETWORK: NetworkHelper by lazy { NetworkHelper(Context()) }

        fun sharedNetwork(): NetworkHelper = SHARED_NETWORK
    }
}
