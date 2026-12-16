// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import java.io.ByteArrayOutputStream
import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class FixtureLoadingTest {
    private val jar: String
        get() = fixture().toString()

    @Test
    fun `loads the source names declared by the fixture manifest`() {
        val sources = ExtensionLoader.load(jar).sources

        assertEquals(listOf("Fixture Alpha", "Fixture Quiet"), sources.map { it.name })
    }

    @Test
    fun `source list over rpc returns ids names and languages`() {
        val response = single(2, "source.list", params("jarPath" to jar))
        val sources =
            response["result"]?.let { it as? JsonObject }?.get("sources") as? JsonArray
                ?: error("source.list returned no sources")

        assertEquals(2, sources.size)
        assertEquals("1234567890123456789", text(sources[0], "id"))
        assertEquals("Fixture Alpha", text(sources[0], "name"))
        assertEquals("en", text(sources[0], "language"))
        assertEquals("fr", text(sources[1], "language"))
    }

    @Test
    fun `series details and chapters come from the loaded source`() {
        val params =
            params(
                "jarPath" to jar,
                "sourceId" to "1234567890123456789",
                "url" to "https://fixture.test/series",
            )
        val response = single(2, "getMangaUpdate", params)
        val result = response["result"] as? JsonObject ?: error("getMangaUpdate returned no result")
        val manga = result["manga"] as? JsonObject ?: error("result has no manga")
        val chapters = result["chapters"] as? JsonArray ?: error("result has no chapters")

        assertEquals("Fixture Series", text(manga, "title"))
        assertEquals("Fixture Author", text(manga, "author"))
        assertEquals("Fixture Artist", text(manga, "artist"))
        assertEquals("https://fixture.test/cover.jpg", text(manga, "thumbnailUrl"))
        assertEquals("Action, Drama", text(manga, "genre"))
        assertEquals(listOf(1L, 2L), chapters.map { number(it, "chapterNumber").toLong() })
    }

    @Test
    fun `a source without latest support reports the reason`() {
        val params =
            buildJsonObject {
                put("jarPath", JsonPrimitive(jar))
                put("sourceId", JsonPrimitive("8765432109876543210"))
                put("page", JsonPrimitive(1))
            }
        val response = single(2, "getLatestUpdates", params)
        val message =
            (response["error"] as? JsonObject)?.get("message") as? JsonPrimitive
                ?: error("getLatestUpdates returned no error")

        assertTrue(message.content.contains("does not support latest updates"), message.content)
    }

    @Test
    fun `a source printing to stdout does not corrupt protocol frames`() {
        val bridge = Path.of("build/libs/bridge.jar").toAbsolutePath()
        val java = Path.of(System.getProperty("java.home"), "bin", "java")
        val frame =
            buildJsonObject {
                put("jsonrpc", JsonPrimitive("2.0"))
                put("id", JsonPrimitive(1))
                put("method", JsonPrimitive("getMangaUpdate"))
                put(
                    "params",
                    params(
                        "jarPath" to jar,
                        "sourceId" to "1234567890123456789",
                        "url" to "https://fixture.test/series",
                    ),
                )
            }.toString()

        val process =
            ProcessBuilder(java.toString(), "-jar", bridge.toString())
                .redirectErrorStream(false)
                .start()
        process.outputStream.use { output ->
            output.write(frame.toByteArray())
            output.write('\n'.code)
            output.flush()
        }
        val stdout = process.inputStream.bufferedReader().readText()
        val stderr = process.errorStream.bufferedReader().readText()
        process.waitFor()

        val lines = stdout.lines().filter(String::isNotBlank)
        assertEquals(1, lines.size, "stdout: $stdout, stderr: $stderr")
        val response =
            Json.parseToJsonElement(lines.single()) as? JsonObject
                ?: error("frame is not an object")
        val result = response["result"] as? JsonObject ?: error("response has no result")
        val manga = result["manga"] as? JsonObject ?: error("result has no manga")
        assertEquals("Fixture Series", text(manga, "title"))
        assertTrue(stderr.contains("fixture diagnostic on stdout"), stderr)
    }

    private fun fixture(): Path = Path.of(System.getProperty("zxcp.fixture.dir"), "fixture.jar")

    private fun params(vararg entries: Pair<String, String>): JsonObject =
        buildJsonObject {
            entries.forEach { (key, value) -> put(key, JsonPrimitive(value)) }
        }

    private fun single(
        id: Int,
        method: String,
        params: JsonObject,
    ): JsonObject {
        val frame =
            buildJsonObject {
                put("jsonrpc", JsonPrimitive("2.0"))
                put("id", JsonPrimitive(id))
                put("method", JsonPrimitive(method))
                put("params", params)
            }.toString()
        val output = ByteArrayOutputStream()
        BridgeServer().serve(frame.byteInputStream(), output)
        return output
            .toString(Charsets.UTF_8)
            .lines()
            .filter(String::isNotBlank)
            .map { Json.parseToJsonElement(it) as? JsonObject ?: error("frame is not an object") }
            .single()
    }

    private fun text(
        value: Any?,
        key: String,
    ): String {
        val objectValue = value as? JsonObject ?: error("value is not an object")
        return (objectValue[key] as? JsonPrimitive)?.content ?: error("value has no $key")
    }

    private fun number(
        value: Any?,
        key: String,
    ): Double {
        val objectValue = value as? JsonObject ?: error("value is not an object")
        return (objectValue[key] as? JsonPrimitive)?.content?.toDoubleOrNull()
            ?: error("value has no $key")
    }
}
