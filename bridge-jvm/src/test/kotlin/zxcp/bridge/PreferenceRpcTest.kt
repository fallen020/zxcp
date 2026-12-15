// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import android.content.InMemorySharedPreferences
import android.content.SharedPreferences
import android.preference.PreferenceManager
import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import java.io.File
import java.io.RandomAccessFile
import java.nio.file.Files
import java.util.concurrent.TimeUnit
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class PreferenceRpcTest {
    @Test
    fun `updating a long preference with an int range value keeps it a long`() {
        withPreferenceRpc { rpc, namespace, _ ->
            storedPreferences(namespace).edit().putLong("stamp", 42L).apply()

            rpc.setPreference(
                buildJsonObject {
                    put("key", JsonPrimitive("stamp"))
                    put("value", JsonPrimitive(7))
                },
            )

            assertEquals(7L, storedPreferences(namespace).getLong("stamp", 0L))
        }
    }

    @Test
    fun `updating an int preference with an int range value keeps it an int`() {
        withPreferenceRpc { rpc, namespace, _ ->
            storedPreferences(namespace).edit().putInt("count", 3).apply()

            rpc.setPreference(
                buildJsonObject {
                    put("key", JsonPrimitive("count"))
                    put("value", JsonPrimitive(9))
                },
            )

            assertEquals(9, storedPreferences(namespace).getInt("count", 0))
        }
    }

    @Test
    fun `new numeric preferences keep magnitude typing`() {
        withPreferenceRpc { rpc, namespace, _ ->
            rpc.setPreference(
                buildJsonObject {
                    put("key", JsonPrimitive("fresh_count"))
                    put("value", JsonPrimitive(5))
                },
            )
            rpc.setPreference(
                buildJsonObject {
                    put("key", JsonPrimitive("fresh_stamp"))
                    put("value", JsonPrimitive(3_000_000_000L))
                },
            )

            val preferences = storedPreferences(namespace)
            assertEquals(5, preferences.getInt("fresh_count", 0))
            assertEquals(3_000_000_000L, preferences.getLong("fresh_stamp", 0L))
        }
    }

    @Test
    fun `setting a preference to null removes the existing value`() {
        withPreferenceRpc { rpc, namespace, _ ->
            storedPreferences(namespace).edit().putString("name", "old").apply()

            rpc.setPreference(
                buildJsonObject {
                    put("key", JsonPrimitive("name"))
                    put("value", JsonNull)
                },
            )

            val preferences = storedPreferences(namespace)
            assertEquals(null, preferences.getString("name", null))
            assertFalse(preferences.contains("name"))
            assertFalse(preferences.getAll().containsKey("name"))
        }
    }

    @Test
    fun `setting a non-null primitive preference still stores the value`() {
        withPreferenceRpc { rpc, namespace, _ ->
            rpc.setPreference(
                buildJsonObject {
                    put("key", JsonPrimitive("name"))
                    put("value", JsonPrimitive("new"))
                },
            )

            assertEquals("new", storedPreferences(namespace).getString("name", null))
        }
    }

    @Test
    fun `cancelled preference write does not publish after waiting for the store lock`() {
        withPreferenceRpc { rpc, namespace, directory ->
            storedPreferences(namespace).edit().putString("name", "old").apply()
            val storeFile = File(directory, "preferences/$namespace/zxcp_preferences.properties")
            val lockFile = File(storeFile.parentFile, storeFile.name + ".lock")

            coroutineScope {
                val access = RandomAccessFile(lockFile, "rw")
                val heldLock = access.channel.lock()
                val job =
                    async(Dispatchers.Default) {
                        rpc.setPreference(
                            buildJsonObject {
                                put("key", JsonPrimitive("name"))
                                put("value", JsonPrimitive("new"))
                            },
                        )
                    }
                try {
                    // Signal that the writer reached the store lock wait
                    // before cancelling: without this the cancel can land
                    // first and the assertions below would pass without
                    // exercising lock-wait cancellation.
                    val writerWaiting =
                        awaitCondition {
                            Thread.getAllStackTraces().any { (thread, stack) ->
                                thread !== Thread.currentThread() &&
                                    stack.any { frame ->
                                        frame.className ==
                                            "android.content.InMemorySharedPreferences" &&
                                            frame.methodName == "withStoreLock"
                                    }
                            }
                        }
                    assertTrue(
                        writerWaiting,
                        "preference write never reached the store lock wait",
                    )
                    job.cancel()
                    // The lock stays held until the cancelled write has had
                    // its chance to stop, so it cannot publish first.
                    val stopped = awaitCondition { job.isCompleted }
                    assertTrue(
                        stopped,
                        "cancelled preference write did not stop while waiting for the store lock",
                    )
                } finally {
                    heldLock.release()
                    access.close()
                }

                assertFailsWith<CancellationException> { job.await() }
                assertEquals("old", storedPreferences(namespace).getString("name", null))
                assertEquals("old", InMemorySharedPreferences(storeFile).getString("name", null))
            }
        }
    }

    private fun awaitCondition(condition: () -> Boolean): Boolean {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        while (!condition()) {
            if (System.nanoTime() >= deadline) {
                return false
            }
            Thread.yield()
        }
        return true
    }

    private fun withPreferenceRpc(block: suspend (PreferenceRpc, String, File) -> Unit) {
        val directory = Files.createTempDirectory("zxcp-prefs-rpc-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-rpc-" + directory.name
            val rpc = PreferenceRpc { _ -> StubSource() to namespace }
            runBlocking { block(rpc, namespace, directory) }
        } finally {
            if (previous == null) {
                System.clearProperty("zxcp.dataDir")
            } else {
                System.setProperty("zxcp.dataDir", previous)
            }
            directory.deleteRecursively()
        }
    }

    private fun storedPreferences(namespace: String): SharedPreferences =
        PreferenceManager.withNamespace(namespace) {
            PreferenceManager.getDefaultSharedPreferences(Context())
        }
}

private class StubSource : Source {
    override val id: Long = 1L
    override val name: String = "Stub"
    override val supportsLatest: Boolean = false

    override suspend fun getPopularManga(page: Int): MangasPage = MangasPage(emptyList(), false)

    override suspend fun getLatestUpdates(page: Int): MangasPage = MangasPage(emptyList(), false)

    override suspend fun getSearchManga(
        page: Int,
        query: String,
        filters: FilterList,
    ): MangasPage = MangasPage(emptyList(), false)

    override suspend fun getMangaUpdate(
        manga: SManga,
        chapters: List<SChapter>,
        fetchDetails: Boolean,
        fetchChapters: Boolean,
    ): SMangaUpdate = SMangaUpdate(manga, chapters)

    override suspend fun getPageList(chapter: SChapter): List<Page> = emptyList()
}
