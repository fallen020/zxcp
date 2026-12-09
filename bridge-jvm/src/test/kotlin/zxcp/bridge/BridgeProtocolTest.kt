// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import java.io.ByteArrayOutputStream
import java.nio.file.Files
import java.nio.file.Path
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.test.Test
import kotlin.test.assertEquals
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
            val params = """{"protocolVersion":1,"extensionJar":"$jar"}"""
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
    fun `reserved preference methods report that they are reserved`() {
        val response = exchange(request(1, "getPreferences")).single()

        assertTrue(text(response, "error", "message").contains("reserved"))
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
    ): Long =
        (frame[key] as? JsonPrimitive)?.content?.toLongOrNull()
            ?: error("frame has no $key: $frame")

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
