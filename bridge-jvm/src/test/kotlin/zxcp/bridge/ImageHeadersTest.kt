// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import android.preference.PreferenceManager
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import eu.kanade.tachiyomi.source.online.HttpSource
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import okhttp3.Headers
import okhttp3.Request
import java.io.File
import java.nio.file.Files
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.test.Test
import kotlin.test.assertEquals

class ImageHeadersTest {
    private val dispatcher = SourceDispatcher()
    private val source = HeaderSource()
    private val firstPage = Page(0, "https://example.invalid/1.png", null, null)
    private val secondPage = Page(1, "https://example.invalid/2.png", null, null)

    @Test
    fun `page headers exclude inherited source headers`() {
        val headers = dispatcher.pageHeaders(source, firstPage)

        assertEquals(null, headers["Referer"])
        assertEquals(null, headers["X-Source-Tag"])
        assertEquals("0", headers["X-Page-Id"]?.singleOrNull())
    }

    @Test
    fun `a source without image overrides supplies only the host cache default`() {
        val headers = dispatcher.pageHeaders(DefaultHeaderSource(), firstPage)

        assertEquals(listOf("max-age=600"), headers["Cache-Control"])
        assertEquals(1, headers.size)
    }

    @Test
    fun `each page supplies its own image headers`() {
        assertEquals("0", dispatcher.pageHeaders(source, firstPage)["X-Page-Id"]?.singleOrNull())
        assertEquals("1", dispatcher.pageHeaders(source, secondPage)["X-Page-Id"]?.singleOrNull())
    }

    @Test
    fun `a throwing image request yields no page headers`() {
        val page = Page(0, "https://example.invalid/1.png", "https://cdn.other.test/1.png", null)

        val headers = dispatcher.pageHeaders(ThrowingImageSource(), page)

        assertEquals(emptyMap(), headers)
    }

    @Test
    fun `source headers initialise inside the source preference namespace`() =
        runBlocking {
            val directory = Files.createTempDirectory("zxcp-headers-init-").toFile()
            val previous = System.getProperty("zxcp.dataDir")
            try {
                System.setProperty("zxcp.dataDir", directory.absolutePath)
                val namespace = "pkg-headersinit-" + directory.name
                PreferenceManager
                    .getDefaultSharedPreferences(Context())
                    .edit()
                    .putString(HEADERS_INIT_TOKEN_KEY, "default-token")
                    .apply()
                PreferenceManager.withNamespace(namespace) {
                    PreferenceManager
                        .getDefaultSharedPreferences(Context())
                        .edit()
                        .putString(HEADERS_INIT_TOKEN_KEY, "namespaced-token")
                        .apply()
                }

                val result =
                    dispatcher.pageList(
                        buildJsonObject {
                            put("sourceId", JsonPrimitive("Headers Init Source"))
                            put("jarPath", JsonPrimitive(extensionJar(directory, namespace).absolutePath))
                            put("url", JsonPrimitive("/chapter/1"))
                        },
                    ) as JsonObject
                val headers = result["headers"] as JsonObject
                val token =
                    headers.entries
                        .firstOrNull { it.key.equals("X-Token", ignoreCase = true) }
                        ?.value
                assertEquals(
                    JsonArray(listOf(JsonPrimitive("namespaced-token"))),
                    token,
                    "headers were read outside the preference namespace: $headers",
                )
                val seen =
                    PreferenceManager.withNamespace(namespace) {
                        PreferenceManager
                            .getDefaultSharedPreferences(Context())
                            .getString(HEADERS_INIT_SEEN_KEY, null)
                    }
                assertEquals("namespaced-token", seen)
            } finally {
                if (previous == null) {
                    System.clearProperty("zxcp.dataDir")
                } else {
                    System.setProperty("zxcp.dataDir", previous)
                }
                directory.deleteRecursively()
            }
        }

    private fun extensionJar(
        directory: File,
        namespace: String,
    ): File {
        val manifest =
            """<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="$namespace">
    <application>
        <meta-data android:name="tachiyomix.extensionLib" android:value="1.6" />
        <meta-data android:name="tachiyomi.extension.class" android:value="zxcp.bridge.HeaderInitSource" />
    </application>
</manifest>"""
        val jar = File(directory, "extension.jar")
        val classBytes =
            HeaderInitSource::class.java
                .getResourceAsStream("/zxcp/bridge/HeaderInitSource.class")
                ?.readBytes()
                ?: error("HeaderInitSource class file not found on the test classpath")
        ZipOutputStream(Files.newOutputStream(jar.toPath())).use { archive ->
            archive.putNextEntry(ZipEntry("AndroidManifest.xml"))
            archive.write(manifest.toByteArray())
            archive.closeEntry()
            archive.putNextEntry(ZipEntry("zxcp/bridge/HeaderInitSource.class"))
            archive.write(classBytes)
            archive.closeEntry()
        }
        return jar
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

private class DefaultHeaderSource : HttpSource() {
    override val name: String = "Default Header Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://example.invalid"

    override fun headersBuilder(): Headers.Builder = super.headersBuilder().add("Authorization", "Bearer source-token")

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

private class ThrowingImageSource : HttpSource() {
    override val name: String = "Throwing Image Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://example.invalid"

    override fun headersBuilder(): Headers.Builder = super.headersBuilder().add("Authorization", "Bearer chapter-token")

    override fun imageRequest(page: Page): Request = throw IllegalArgumentException("no image request")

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

private const val HEADERS_INIT_TOKEN_KEY = "headers_init_token_97"
private const val HEADERS_INIT_SEEN_KEY = "headers_init_seen_97"

/** Source whose headers are first built only when the dispatcher reads them after the page list. */
class HeaderInitSource : HttpSource() {
    override val name: String = "Headers Init Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://example.invalid"

    override fun headersBuilder(): Headers.Builder {
        val preferences = PreferenceManager.getDefaultSharedPreferences(Context())
        val token = preferences.getString(HEADERS_INIT_TOKEN_KEY, "missing-default") ?: "missing-default"
        preferences.edit().putString(HEADERS_INIT_SEEN_KEY, token).apply()
        return super.headersBuilder().add("X-Token", token)
    }

    override fun imageRequest(page: Page): Request =
        Request
            .Builder()
            .url(page.imageUrl ?: page.url)
            .addHeader("X-Page-Id", page.index.toString())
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

    override suspend fun getPageList(chapter: SChapter): List<Page> =
        listOf(Page(0, "https://example.invalid/1.png", "https://example.invalid/1.png", null))

    private fun unsupported(): Nothing = throw UnsupportedOperationException("test double")
}
