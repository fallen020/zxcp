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
import java.nio.file.Files
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse

class SourceDispatcherTest {
    private val dispatcher = SourceDispatcher()

    @Test
    fun `chapter preparation writes to the source preference namespace`() {
        val directory = Files.createTempDirectory("zxcp-prepare-chapter-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-prepare-" + directory.name
            val key = "prepared-" + directory.name
            val source = PreparingSource(key)
            val manga = SManga.create().apply { url = "/series/1" }

            val result = runBlocking { dispatcher.mangaUpdate(source, namespace, manga) }

            assertEquals(42f, result.chapters.single().chapter_number)
            val namespaced =
                PreferenceManager.withNamespace(namespace) {
                    PreferenceManager.getDefaultSharedPreferences(Context())
                }
            assertEquals("prepared", namespaced.getString(key, null))
            val global = PreferenceManager.getDefaultSharedPreferences(Context())
            assertFalse(global.contains(key))
        } finally {
            if (previous == null) {
                System.clearProperty("zxcp.dataDir")
            } else {
                System.setProperty("zxcp.dataDir", previous)
            }
            directory.deleteRecursively()
        }
    }
}

private class PreparingSource(
    private val key: String,
) : HttpSource() {
    override val name: String = "Preparing Source"
    override val lang: String = "en"
    override val baseUrl: String = "https://example.invalid"

    @Deprecated("Published deprecated hook")
    override fun prepareNewChapter(
        chapter: SChapter,
        manga: SManga,
    ) {
        chapter.chapter_number = 42f
        PreferenceManager
            .getDefaultSharedPreferences(Context())
            .edit()
            .putString(key, "prepared")
            .apply()
    }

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
    ): SMangaUpdate {
        val chapter =
            SChapter.create().apply {
                name = "Chapter 1"
                url = "/chapter/1"
            }
        return SMangaUpdate(manga, listOf(chapter))
    }

    override suspend fun getPageList(chapter: SChapter): List<Page> = unsupported()

    private fun unsupported(): Nothing = throw UnsupportedOperationException("test double")
}
