// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.network.NetworkHelper
import eu.kanade.tachiyomi.source.CatalogueSource
import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.online.HttpSource
import eu.kanade.tachiyomi.source.online.ParsedHttpSource
import okhttp3.Request
import okhttp3.Response
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotNull
import kotlin.test.assertTrue

/**
 * Pins the host surface the probe fixtures link against. The probes compile
 * and run against these stand-ins, and the measured descriptor manifest
 * names the surface they must keep covering.
 */
class ProbeDescriptorConformanceTest {
    @Test
    fun `page carries the synthetic default constructor`() {
        val type = Page::class.java
        assertNotNull(
            type.getConstructor(
                java.lang.Integer.TYPE,
                String::class.java,
                String::class.java,
                android.net.Uri::class.java,
                java.lang.Integer.TYPE,
                kotlin.jvm.internal.DefaultConstructorMarker::class.java,
            ),
        )
    }

    @Test
    fun `mangas page carries components and copy defaults`() {
        val type = MangasPage::class.java
        assertEquals(List::class.java, type.getMethod("component1").returnType)
        assertEquals(java.lang.Boolean.TYPE, type.getMethod("component2").returnType)
        assertEquals(type, type.getMethod("copy", List::class.java, java.lang.Boolean.TYPE).returnType)
        assertNotNull(
            type.getMethod(
                "copy\$default",
                type,
                List::class.java,
                java.lang.Boolean.TYPE,
                java.lang.Integer.TYPE,
                Any::class.java,
            ),
        )
    }

    @Test
    fun `filter list carries copy defaults and size`() {
        val type = FilterList::class.java
        assertEquals(java.lang.Integer.TYPE, type.getMethod("getSize").returnType)
        assertEquals(type, type.getMethod("copy", List::class.java).returnType)
        assertNotNull(
            type.getMethod(
                "copy\$default",
                type,
                List::class.java,
                java.lang.Integer.TYPE,
                Any::class.java,
            ),
        )
    }

    @Test
    fun `source fetch defaults exist`() {
        val type = Source::class.java
        listOf("fetchMangaDetails", "fetchChapterList", "fetchPageList").forEach { name ->
            val method = type.methods.single { it.name == name }
            assertTrue(method.isDefault, name)
        }
    }

    @Test
    fun `catalogue suspend defaults bridge to fetch`() {
        val type = CatalogueSource::class.java
        val popular = type.getMethod("getPopularManga", Int::class.java, kotlin.coroutines.Continuation::class.java)
        assertTrue(popular.isDefault)
        val fetch = type.getMethod("fetchPopularManga", Int::class.java)
        assertTrue(fetch.isDefault)
    }

    @Test
    fun `http source carries request parse pairs and fetch defaults`() {
        val type = HttpSource::class.java
        val pairs =
            listOf(
                "popularMangaRequest" to arrayOf<Class<*>>(java.lang.Integer.TYPE),
                "popularMangaParse" to arrayOf<Class<*>>(Response::class.java),
                "searchMangaRequest" to
                    arrayOf<Class<*>>(
                        java.lang.Integer.TYPE,
                        String::class.java,
                        FilterList::class.java,
                    ),
                "searchMangaParse" to arrayOf<Class<*>>(Response::class.java),
                "latestUpdatesRequest" to arrayOf<Class<*>>(java.lang.Integer.TYPE),
                "latestUpdatesParse" to arrayOf<Class<*>>(Response::class.java),
                "mangaDetailsRequest" to arrayOf<Class<*>>(eu.kanade.tachiyomi.source.model.SManga::class.java),
                "mangaDetailsParse" to arrayOf<Class<*>>(Response::class.java),
                "chapterListRequest" to arrayOf<Class<*>>(eu.kanade.tachiyomi.source.model.SManga::class.java),
                "chapterListParse" to arrayOf<Class<*>>(Response::class.java),
                "pageListRequest" to arrayOf<Class<*>>(eu.kanade.tachiyomi.source.model.SChapter::class.java),
                "pageListParse" to arrayOf<Class<*>>(Response::class.java),
                "imageUrlRequest" to arrayOf<Class<*>>(Page::class.java),
                "imageUrlParse" to arrayOf<Class<*>>(Response::class.java),
            )
        pairs.forEach { (name, params) ->
            val method = type.getDeclaredMethod(name, *params)
            assertNotNull(method, name)
        }
        assertNotNull(type.getMethod("fetchPopularManga", Int::class.java))
        assertNotNull(type.getMethod("fetchImageUrl", Page::class.java))
        assertTrue(type.getDeclaredMethod("imageRequest", Page::class.java).returnType == Request::class.java)
    }

    @Suppress("DEPRECATION") // inspects the deprecated published parsed source class directly
    @Test
    fun `parsed source and network helper carry the published members`() {
        assertNotNull(ParsedHttpSource::class.java.getDeclaredMethod("popularMangaSelector"))
        assertNotNull(NetworkHelper::class.java.getMethod("getCloudflareClient"))
    }

    @Test
    fun `host surface contains every measured published descriptor`() {
        val stream =
            checkNotNull(javaClass.getResourceAsStream("/published-descriptors.txt")) {
                "descriptor manifest is on the test classpath"
            }
        val lines = stream.bufferedReader().readLines()
        val entries = lines.filter { it.isNotBlank() && !it.startsWith("#") }
        val missing = mutableListOf<String>()
        for (line in entries) {
            val className = line.substringBefore("#")
            val signature = line.substringAfter("#")
            if (signature !in signaturesOf(Class.forName(className))) {
                missing.add(line)
            }
        }
        assertEquals(emptyList<String>(), missing, "measured descriptors missing on the host")
    }

    private fun signaturesOf(type: Class<*>): Set<String> {
        val result = mutableSetOf<String>()
        val seen = mutableSetOf<Class<*>>()

        fun visit(current: Class<*>) {
            if (!seen.add(current) || current == Any::class.java) {
                return
            }
            current.declaredMethods.forEach { method ->
                result.add(
                    method.name +
                        method.parameterTypes.joinToString("", "(", ")") { descriptorOf(it) },
                )
            }
            current.declaredConstructors.forEach { constructor ->
                result.add(
                    "<init>" +
                        constructor.parameterTypes.joinToString("", "(", ")") { descriptorOf(it) },
                )
            }
            current.superclass?.let { visit(it) }
            current.interfaces.forEach { visit(it) }
        }
        visit(type)
        return result
    }

    private fun descriptorOf(type: Class<*>): String =
        when (type.name) {
            "boolean" -> "Z"
            "byte" -> "B"
            "char" -> "C"
            "short" -> "S"
            "int" -> "I"
            "long" -> "J"
            "float" -> "F"
            "double" -> "D"
            "void" -> "V"
            else -> if (type.isArray) type.name.replace('.', '/') else "L" + type.name.replace('.', '/') + ";"
        }
}
