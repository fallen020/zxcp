// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.online

import android.content.Context
import eu.kanade.tachiyomi.network.NetworkHelper
import eu.kanade.tachiyomi.source.CatalogueSource
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import okhttp3.Headers
import okhttp3.OkHttpClient
import okhttp3.Request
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

    override fun toString(): String = name

    /** Returns the image URL for a page whose parsed image URL is missing. */
    open suspend fun getImageUrl(page: Page): String = page.imageUrl ?: page.url

    /** Builds the request for a page image. */
    protected open fun imageRequest(page: Page): Request =
        Request
            .Builder()
            .url(page.imageUrl ?: page.url)
            .headers(headers)
            .build()

    /** Returns the headers carried by the image request for a page. */
    fun imageRequestHeaders(page: Page): Headers = imageRequest(page).headers

    /** Stores a chapter URL without its scheme and domain. */
    fun SChapter.setUrlWithoutDomain(url: String) {
        this.url = withoutDomain(url)
    }

    /** Stores a series URL without its scheme and domain. */
    fun SManga.setUrlWithoutDomain(url: String) {
        this.url = withoutDomain(url)
    }

    /** Returns the stored series URL. */
    open fun getMangaUrl(manga: SManga): String = manga.url

    /** Returns the stored chapter URL. */
    open fun getChapterUrl(chapter: SChapter): String = chapter.url

    /** Prepares a chapter before it is stored. The default keeps it as parsed. */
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

    private fun withoutDomain(url: String): String {
        val schemeEnd = url.indexOf("://")
        if (schemeEnd < 0) {
            return url
        }
        val pathStart = url.indexOf('/', schemeEnd + SCHEME_SEPARATOR_LENGTH)
        return if (pathStart < 0) {
            url
        } else {
            url.substring(pathStart)
        }
    }

    private companion object {
        const val DEFAULT_VERSION_ID = 1
        const val ID_BYTES = 8
        const val BYTE_SHIFT = 8
        const val BYTE_MASK = 0xffL
        const val SCHEME_SEPARATOR_LENGTH = 3

        val SHARED_NETWORK: NetworkHelper by lazy { NetworkHelper(Context()) }

        fun sharedNetwork(): NetworkHelper = SHARED_NETWORK
    }
}
