// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import java.io.ByteArrayOutputStream
import java.lang.reflect.InvocationTargetException
import java.nio.file.Files
import java.nio.file.Path
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class BridgeProtocolTest {
    @Test
    fun `initialize returns the negotiated versions`() {
        val frame = exchange(request(1, "initialize", """{"protocolVersion":1}""")).single()
        val result = frame["result"] as? JsonObject ?: error("initialize returned no result")

        assertEquals(1, number(result, "protocolVersion"))
        assertEquals(BRIDGE_VERSION, text(result, "bridgeVersion"))
        assertEquals(listOf(6L), numbers(result, "extensionLibVersions"))
    }

    @Test
    fun `initialize rejects a mismatched protocol version`() {
        val response = exchange(request(1, "initialize", """{"protocolVersion":99}""")).single()

        assertTrue(text(response, "error", "message").contains("protocol version mismatch"))
    }

    @Test
    fun `initialize rejects an unsupported extension library version`() {
        val directory = tempDir("manifest")
        try {
            val jar = manifestJar(directory, "2.0")
            val params =
                buildJsonObject {
                    put("protocolVersion", JsonPrimitive(1))
                    put("extensionJar", JsonPrimitive(jar.toString()))
                }.toString()
            val response = exchange(request(1, "initialize", params)).single()

            assertTrue(
                text(response, "error", "message").contains("unsupported extension library version"),
            )
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `initialize rejects a declared library version outside the supported set`() {
        val response =
            exchange(request(1, "initialize", """{"protocolVersion":1,"extensionLib":"2.0"}"""))
                .single()

        assertTrue(
            text(response, "error", "message").contains("unsupported extension library version"),
        )
    }

    @Test
    fun `initialize rejects a float protocol version`() {
        val response =
            exchange(request(1, "initialize", """{"protocolVersion":99.0}""")).single()

        assertTrue(text(response, "error", "message").contains("protocol version mismatch"))
    }

    @Test
    fun `initialize rejects a string protocol version`() {
        val response =
            exchange(request(1, "initialize", """{"protocolVersion":"1"}""")).single()

        assertTrue(text(response, "error", "message").contains("protocol version mismatch"))
    }

    @Test
    fun `initialize rejects a missing protocol version`() {
        val response = exchange(request(1, "initialize", """{}""")).single()

        assertTrue(text(response, "error", "message").contains("protocol version mismatch"))
    }

    @Test
    fun `a parse error frame carries a null id`() {
        val response = exchange("""{"jsonrpc":"2.0","id":7,"method":}""").single()

        assertEquals(JsonNull, response["id"])
        assertEquals(-32700L, number(response, "error", "code"))
    }

    @Test
    fun `a request without a method is a parse error carrying its id`() {
        val response = exchange("""{"jsonrpc":"2.0","id":7}""").single()

        assertEquals(7L, number(response, "id"))
        assertEquals(-32700L, number(response, "error", "code"))
    }

    @Test
    fun `a float request id is a parse error`() {
        val frame =
            """{"jsonrpc":"2.0","id":1.5,"method":"initialize","params":{"protocolVersion":1}}"""
        val response = exchange(frame).single()

        assertEquals(JsonNull, response["id"])
        assertEquals(-32700L, number(response, "error", "code"))
    }

    @Test
    fun `a string request id is a parse error`() {
        val frame =
            """{"jsonrpc":"2.0","id":"1","method":"initialize","params":{"protocolVersion":1}}"""
        val response = exchange(frame).single()

        assertEquals(JsonNull, response["id"])
        assertEquals(-32700L, number(response, "error", "code"))
    }

    @Test
    fun `a cancel arriving before the job starts gets a cancellation response`() {
        val cancel = """{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":5}}"""
        val response =
            exchange(cancel, request(5, "initialize", """{"protocolVersion":1}"""))
                .single()

        assertEquals(5L, number(response, "id"))
        assertEquals(-32800L, number(response, "error", "code"))
    }

    @Test
    fun `a corrupt extension JAR is named with its failure`() {
        val directory = tempDir("corrupt")
        try {
            val jar = directory.resolve("extension.jar")
            jar.toFile().writeBytes(byteArrayOf(1, 2, 3, 4))
            val params =
                buildJsonObject {
                    put("protocolVersion", JsonPrimitive(1))
                    put("extensionJar", JsonPrimitive(jar.toString()))
                }.toString()
            val response = exchange(request(1, "initialize", params)).single()
            val message = text(response, "error", "message")

            assertTrue(message.contains("cannot read extension JAR"), message)
            assertTrue(message.contains(jar.toString()), message)
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    @Test
    fun `wrapped failures keep their root cause`() {
        val failure = InvocationTargetException(IllegalStateException("root cause"))

        val message = bridgeFailureMessage(failure)

        assertTrue(message.contains("root cause"), message)
        assertTrue(message.contains("IllegalStateException"), message)
        assertFalse(message.contains("java.lang"), message)
    }

    @Test
    fun `a job that ignores cancellation does not succeed after a cancel`() {
        assertEquals(LaunchOutcome.Cancelled, launchOutcome(null, contextActive = false))
    }

    @Test
    fun `launch outcome keeps success and failure for active jobs`() {
        assertEquals(LaunchOutcome.Succeeded, launchOutcome(null, contextActive = true))
        val failed = launchOutcome(IllegalStateException("broken"), contextActive = true)
        assertTrue(failed is LaunchOutcome.Failed && failed.message.contains("broken"), "$failed")
        assertEquals(
            LaunchOutcome.Cancelled,
            launchOutcome(kotlinx.coroutines.CancellationException("stop"), contextActive = true),
        )
    }

    @Test
    fun `initialize rejects a wrong-typed extension jar`() {
        val response =
            exchange(request(1, "initialize", """{"protocolVersion":1,"extensionJar":7}"""))
                .single()

        assertTrue(
            text(response, "error", "message").contains("extensionJar must be a string"),
        )
    }

    @Test
    fun `verify jar rejects a wrong-typed jar path by name`() {
        val response = exchange(request(1, "verifyJar", """{"jarPath":7}""")).single()

        assertTrue(text(response, "error", "message").contains("jarPath must be a string"))
    }

    @Test
    fun `spurious cancels do not grow without bound or poison later requests`() {
        val cancels =
            (0 until 1100).map { index ->
                """{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":${20_000 + index}}}"""
            }
        val frames = cancels + request(424242, "initialize", """{"protocolVersion":1}""")
        val responses = exchange(*frames.toTypedArray())

        assertEquals(1, responses.size)
        assertTrue(responses.single()["result"] is JsonObject, "${responses.single()}")
    }

    @Test
    fun `early cancels are retained up to the limit and cleared beyond it`() {
        // The server retains early cancels in a set capped at 1024 entries.
        // A distinct cancel arriving when the set is full clears it before
        // adding itself, so retained requests are answered as cancelled
        // while cleared ones run normally.
        val limit = 1024

        val firstAtLimit = 30_000
        val atLimitFrames =
            (0 until limit).map { cancelRequest(firstAtLimit + it) } +
                request(firstAtLimit, "initialize", """{"protocolVersion":1}""")
        val atLimitResponses = exchange(*atLimitFrames.toTypedArray())

        assertEquals(1, atLimitResponses.size)
        assertEquals(-32800L, number(atLimitResponses.single(), "error", "code"))

        val firstBeyondLimit = 40_000
        val lastBeforeClear = firstBeyondLimit + limit - 1
        val clearingCancel = firstBeyondLimit + limit
        val beyondFrames =
            (0..limit).map { cancelRequest(firstBeyondLimit + it) } +
                listOf(
                    request(firstBeyondLimit, "initialize", """{"protocolVersion":1}"""),
                    request(lastBeforeClear, "initialize", """{"protocolVersion":1}"""),
                    request(clearingCancel, "initialize", """{"protocolVersion":1}"""),
                )
        val beyondResponses = exchange(*beyondFrames.toTypedArray())
        val byId = beyondResponses.associateBy { number(it, "id") }

        assertEquals(3, beyondResponses.size)
        assertTrue(byId.getValue(firstBeyondLimit.toLong())["result"] is JsonObject)
        assertTrue(byId.getValue(lastBeforeClear.toLong())["result"] is JsonObject)
        assertEquals(-32800L, number(byId.getValue(clearingCancel.toLong()), "error", "code"))
    }

    @Test
    fun `preference reads require a jar path`() {
        val response = exchange(request(1, "getPreferences")).single()

        val message = text(response, "error", "message")
        assertTrue(message.contains("sourceId is required"), message)
    }

    @Test
    fun `unknown method is reported as an error`() {
        val response = exchange(request(1, "method.does.not.exist")).single()

        assertTrue(text(response, "error", "message").contains("unknown method"))
    }

    private fun request(
        id: Int,
        method: String,
        params: String = "{}",
    ): String = """{"jsonrpc":"2.0","id":$id,"method":"$method","params":$params}"""

    private fun cancelRequest(id: Int): String = """{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":$id}}"""

    private fun exchange(vararg frames: String): List<JsonObject> {
        val output = ByteArrayOutputStream()
        BridgeServer().serve(frames.joinToString("\n").byteInputStream(), output)
        return output.toString(Charsets.UTF_8).lines().filter(String::isNotBlank).map { line ->
            Json.parseToJsonElement(line) as? JsonObject ?: error("frame is not an object: $line")
        }
    }

    private fun manifestJar(
        directory: Path,
        version: String,
    ): Path {
        val path = directory.resolve("extension.jar")
        val manifest = """<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="test.extension">
    <application>
        <meta-data android:name="tachiyomix.extensionLib" android:value="$version" />
        <meta-data android:name="tachiyomi.extension.class" android:value="test.Source" />
    </application>
</manifest>"""
        ZipOutputStream(Files.newOutputStream(path)).use { archive ->
            archive.putNextEntry(ZipEntry("AndroidManifest.xml"))
            archive.write(manifest.toByteArray())
            archive.closeEntry()
        }
        return path
    }

    private fun tempDir(prefix: String): Path {
        val root = Path.of(System.getProperty("java.io.tmpdir"), "zxcp")
        Files.createDirectories(root)
        return Files.createTempDirectory(root, "$prefix-")
    }

    private fun number(
        frame: JsonObject,
        key: String,
        nested: String? = null,
    ): Long {
        val value =
            if (nested == null) {
                frame[key]
            } else {
                (frame[key] as? JsonObject)?.get(nested)
            }
        return (value as? JsonPrimitive)?.content?.toLongOrNull()
            ?: error("frame has no $key: $frame")
    }

    private fun numbers(
        frame: JsonObject,
        key: String,
    ): List<Long> =
        (frame[key] as? JsonArray ?: error("frame has no $key")).map {
            (it as? JsonPrimitive)?.content?.toLongOrNull() ?: error("array has a non-number")
        }

    private fun text(
        frame: JsonObject,
        key: String,
        nested: String? = null,
    ): String {
        val value =
            if (nested == null) {
                frame[key]
            } else {
                (frame[key] as? JsonObject)?.get(nested)
            }
        return (value as? JsonPrimitive)?.content ?: error("frame has no $nested")
    }
}
