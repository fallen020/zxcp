// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.ServerSocket
import java.net.URLDecoder
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.test.AfterTest
import kotlin.test.BeforeTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class ProbeLoadingTest {
    private val server = ProbeServer()

    @BeforeTest
    fun startServer() {
        server.start()
        System.setProperty("zxcp.probe.baseUrl", server.baseUrl)
    }

    @AfterTest
    fun stopServer() {
        server.stop()
        System.clearProperty("zxcp.probe.baseUrl")
    }

    @Test
    fun `hook probe lists one source`() {
        val source = hookSource()
        assertEquals("Probe Hook", source.name)
        assertEquals("en", source.language)
        assertTrue(source.id.isNotBlank())
    }

    @Test
    fun `hook probe browses popular and latest`() {
        val source = hookSource()
        val popular = call("getPopularManga", params("page" to 1, "source" to source))
        val mangas = resultArray(popular, "mangas")
        assertEquals("Probe Series", text(mangas[0], "title"))
        assertEquals("/series/1", text(mangas[0], "url"))

        val latest = call("getLatestUpdates", params("page" to 1, "source" to source))
        assertEquals("Latest Series", text(resultArray(latest, "mangas")[0], "title"))
    }

    @Test
    fun `hook probe searches with typed filters and sort direction`() {
        val source = hookSource()
        val filters =
            JsonArray(
                listOf(
                    buildJsonObject {
                        put("name", JsonPrimitive("Author"))
                        put("value", JsonPrimitive("Smith"))
                    },
                    buildJsonObject {
                        put("name", JsonPrimitive("Order"))
                        put("value", JsonPrimitive("1"))
                        put("ascending", JsonPrimitive(false))
                    },
                    buildJsonObject {
                        put("name", JsonPrimitive("Tag"))
                        put("value", JsonPrimitive("deep"))
                    },
                ),
            )
        val response =
            call(
                "getSearchManga",
                params("page" to 1, "source" to source, "query" to "needle", "filters" to filters),
            )
        val title = text(resultArray(response, "mangas")[0], "title")
        assertTrue(title.contains("Author=Smith"), title)
        assertTrue(title.contains("Sort=1:false"), title)
        assertTrue(title.contains("Tag=deep"), title)
    }

    @Test
    fun `hook probe opens series chapters and pages`() {
        val source = hookSource()
        val update =
            call(
                "getMangaUpdate",
                params("source" to source, "url" to "/series/1"),
            )
        val manga = resultObject(update)["manga"] as JsonObject
        assertEquals("Probe Series", text(manga, "title"))
        val chapters = (resultObject(update)["chapters"] as JsonArray)
        assertEquals(2, chapters.size)
        assertEquals("Chapter 2", text(chapters[1], "name"))
        assertEquals("42.0", text(chapters[1], "chapterNumber"))

        val pages = call("getPageList", params("source" to source, "url" to "/chapter/1"))
        val pageArray = (resultObject(pages)["pages"] as JsonArray)
        assertEquals(2, pageArray.size)
        assertEquals("https://images.invalid/probe-0.png", text(pageArray[0], "imageUrl"))
        assertEquals("https://images.invalid/probe-1.png", text(pageArray[1], "imageUrl"))
    }

    @Test
    fun `hook probe image url rpc asks the extension`() {
        val source = hookSource()
        val response =
            call(
                "getImageUrl",
                params(
                    "source" to source,
                    "url" to "${server.baseUrl}/pages/1.png",
                    "index" to 3,
                ),
            )
        assertEquals("https://images.invalid/probe-3.png", text(resultObject(response), "imageUrl"))
    }

    @Test
    fun `hook probe publishes filter definitions`() {
        val source = hookSource()
        val response = call("getFilterList", params("source" to source))
        val filters = resultObject(response)["filters"] as JsonArray
        val byName = filters.map { it as JsonObject }.associateBy { text(it, "name") }

        assertEquals("text", text(byName.getValue("Author"), "kind"))
        assertEquals("select", text(byName.getValue("Genre"), "kind"))
        assertEquals("sort", text(byName.getValue("Order"), "kind"))
        val sortValue = byName.getValue("Order")["value"] as JsonObject
        assertEquals("true", text(sortValue, "ascending"))
        val group = byName.getValue("More")
        assertEquals("group", text(group, "kind"))
        val nested = (group["filters"] as JsonArray)[0] as JsonObject
        assertEquals("Tag", text(nested, "name"))
    }

    @Test
    fun `hook probe preference screen reports stored values`() {
        val source = hookSource()
        val response = call("getPreferenceScreen", params("source" to source))
        val result = resultObject(response)
        assertEquals("true", text(result, "configured"))
        val prefs = (result["preferences"] as JsonArray).map { it as JsonObject }
        val byKey = prefs.associateBy { text(it, "key") }
        assertEquals("switch", text(byKey.getValue("probe_enabled"), "kind"))
        assertEquals("false", text(byKey.getValue("probe_enabled"), "checked"))
        assertEquals("editText", text(byKey.getValue("probe_domain"), "kind"))
        assertEquals("list", text(byKey.getValue("probe_mode"), "kind"))
    }

    @Test
    fun `parsed probe serves selectors and resolves a relative image URL`() {
        val sources = listSources(parsedJar())
        assertEquals(listOf("Parsed Probe", "Direct Probe"), sources.map { it.name })
        val source = sources[0]

        val popular =
            call(
                "getPopularManga",
                params("page" to 1, "jarPath" to parsedJar().absolutePath, "sourceId" to source.id),
            )
        assertEquals("Parsed Series", text(resultArray(popular, "mangas")[0], "title"))

        val update =
            call(
                "getMangaUpdate",
                params("jarPath" to parsedJar().absolutePath, "sourceId" to source.id, "url" to "/series/parsed"),
            )
        val manga = resultObject(update)["manga"] as JsonObject
        assertEquals("Parsed Details", text(manga, "title"))
        val chapters = resultObject(update)["chapters"] as JsonArray
        assertEquals("Chapter 9", text(chapters[0], "name"))

        val pages =
            call(
                "getPageList",
                params("jarPath" to parsedJar().absolutePath, "sourceId" to source.id, "url" to "/chapter/parsed"),
            )
        val pageArray = resultObject(pages)["pages"] as JsonArray
        assertEquals("${server.baseUrl}/pages/9.png", text(pageArray[0], "imageUrl"))
    }

    @Test
    fun `direct probe getImageUrl override wins over the page URL`() {
        val source = listSources(parsedJar())[1]
        val pages =
            call(
                "getPageList",
                params("jarPath" to parsedJar().absolutePath, "sourceId" to source.id, "url" to "/chapter/direct"),
            )
        val pageArray = resultObject(pages)["pages"] as JsonArray
        assertEquals("https://images.invalid/direct-0.png", text(pageArray[0], "imageUrl"))
    }

    @Test
    fun `factory probe publishes two sources`() {
        val sources = listSources(factoryJar())
        assertEquals(listOf("Factory Alpha", "Factory Beta"), sources.map { it.name })
        val beta = sources[1]
        val popular =
            call(
                "getPopularManga",
                params("page" to 1, "jarPath" to factoryJar().absolutePath, "sourceId" to beta.id),
            )
        assertEquals("Probe Series", text(resultArray(popular, "mangas")[0], "title"))
    }

    @Test
    fun `preferences persist across bridge processes`() {
        val directory = Files.createTempDirectory("zxcp-probe-data-").toFile()
        try {
            val sourceId = hookSource().id
            runBridgeProcess(directory, listOf("source.list", "setPreference"), sourceId)
            val second =
                runBridgeProcess(
                    directory,
                    listOf("source.list", "getPreferenceScreen", "getMangaUpdate"),
                    sourceId,
                )
            val screen =
                responsesByMethod(second, listOf("source.list", "getPreferenceScreen", "getMangaUpdate"))["getPreferenceScreen"]
                    ?: error("no screen response")
            val prefs =
                ((resultObject(screen)["preferences"] as JsonArray).map { it as JsonObject })
                    .associateBy { text(it, "key") }
            assertEquals("true", text(prefs.getValue("probe_enabled"), "checked"))

            val update =
                responsesByMethod(second, listOf("source.list", "getPreferenceScreen", "getMangaUpdate"))["getMangaUpdate"]
                    ?: error("no update response")
            val manga = resultObject(update)["manga"] as JsonObject
            assertTrue(text(manga, "title").contains("[enabled]"), text(manga, "title"))
        } finally {
            directory.deleteRecursively()
        }
    }

    private data class ListedSource(
        val id: String,
        val name: String,
        val language: String,
    )

    private fun hookSource(): ListedSource = listSources(hookJar()).single()

    private fun listSources(jar: File): List<ListedSource> {
        val response = call("source.list", buildJsonObject { put("jarPath", JsonPrimitive(jar.absolutePath)) })
        val sources = resultObject(response)["sources"] as JsonArray
        return sources.map { entry ->
            val obj = entry as JsonObject
            ListedSource(text(obj, "id"), text(obj, "name"), text(obj, "language"))
        }
    }

    private fun params(vararg entries: Pair<String, Any?>): JsonObject =
        buildJsonObject {
            put("jarPath", JsonPrimitive(hookJar().absolutePath))
            for ((key, value) in entries) {
                when (value) {
                    is Int -> put(key, JsonPrimitive(value))
                    is String -> put(key, JsonPrimitive(value))
                    is JsonArray -> put(key, value)
                    is ListedSource -> put("sourceId", JsonPrimitive(value.id))
                    is File -> put("jarPath", JsonPrimitive(value.absolutePath))
                    else -> error("unsupported param $key")
                }
            }
        }

    private fun call(
        method: String,
        params: JsonObject,
    ): JsonObject {
        val frame =
            buildJsonObject {
                put("jsonrpc", JsonPrimitive("2.0"))
                put("id", JsonPrimitive(1))
                put("method", JsonPrimitive(method))
                put("params", params)
            }
        val output = ByteArrayOutputStream()
        BridgeServer().serve(frame.toString().byteInputStream(), output)
        val lines = output.toString(Charsets.UTF_8).lines().filter(String::isNotBlank)
        val response = Json.parseToJsonElement(lines.single()) as JsonObject
        if (response["error"] != null) {
            error("$method failed: ${response["error"]}")
        }
        return response
    }

    private fun runBridgeProcess(
        dataDirectory: File,
        methods: List<String>,
        sourceId: String,
    ): List<JsonObject> {
        val bridge = Path.of("build/libs/bridge.jar").toAbsolutePath()
        val java = Path.of(System.getProperty("java.home"), "bin", "java").toString()
        val frames =
            methods.mapIndexed { position, method ->
                val params =
                    buildJsonObject {
                        put("jarPath", JsonPrimitive(hookJar().absolutePath))
                        if (method != "source.list") {
                            put("sourceId", JsonPrimitive(sourceId))
                        }
                        if (method == "setPreference") {
                            put("key", JsonPrimitive("probe_enabled"))
                            put("value", JsonPrimitive(true))
                        }
                        if (method == "getMangaUpdate") {
                            put("url", JsonPrimitive("/series/1"))
                        }
                    }
                buildJsonObject {
                    put("jsonrpc", JsonPrimitive("2.0"))
                    put("id", JsonPrimitive(position + 1))
                    put("method", JsonPrimitive(method))
                    put("params", params)
                }.toString()
            }
        val process =
            ProcessBuilder(
                java,
                "-Dzxcp.dataDir=${dataDirectory.absolutePath}",
                "-Dzxcp.probe.baseUrl=${server.baseUrl}",
                "-jar",
                bridge.toString(),
            ).redirectErrorStream(false).start()
        process.outputStream.use { output ->
            frames.forEach {
                output.write(it.toByteArray())
                output.write('\n'.code)
            }
            output.flush()
        }
        val stdout = process.inputStream.bufferedReader().readText()
        process.waitFor()
        return stdout.lines().filter(String::isNotBlank).map { Json.parseToJsonElement(it) as JsonObject }
    }

    private fun responsesByMethod(
        frames: List<JsonObject>,
        methods: List<String>,
    ): Map<String, JsonObject> {
        val byId =
            frames.associateBy { ((it["id"] as? JsonPrimitive)?.content?.toIntOrNull() ?: -1) }
        return methods
            .mapIndexedNotNull { index, method ->
                byId[index + 1]?.let { method to it }
            }.toMap()
    }

    private fun resultObject(response: JsonObject): JsonObject =
        response["result"] as? JsonObject ?: error("response has no result: $response")

    private fun resultArray(
        response: JsonObject,
        key: String,
    ): JsonArray = resultObject(response)[key] as JsonArray

    private fun text(
        value: kotlinx.serialization.json.JsonElement,
        key: String,
    ): String {
        val obj = value as? JsonObject ?: error("not an object: $value")
        return ((obj[key] as? JsonPrimitive) ?: error("missing $key in $obj")).content
    }

    private fun hookJar(): File = probeFile("probe-hook.jar")

    private fun factoryJar(): File = probeFile("probe-factory.jar")

    private fun parsedJar(): File = probeFile("probe-parsed.jar")

    private fun probeFile(name: String): File {
        val directory = System.getProperty("zxcp.probe.dir") ?: "build/fixtures"
        val file = File(directory, name)
        check(file.isFile) { "probe jar not built: ${file.path}" }
        return file
    }
}

/** Loopback HTTP server speaking the probe text protocol. */
private class ProbeServer {
    private var socket: ServerSocket? = null
    private var thread: Thread? = null
    private val running = AtomicBoolean(false)

    val baseUrl: String
        get() = "http://127.0.0.1:${socket?.localPort ?: error("server not started")}"

    fun start() {
        if (running.get()) {
            return
        }
        val server = ServerSocket(0)
        socket = server
        running.set(true)
        thread =
            Thread {
                while (running.get()) {
                    try {
                        server.accept().use { client ->
                            val reader = client.getInputStream().bufferedReader()
                            val requestLine = reader.readLine() ?: return@use
                            while (true) {
                                val line = reader.readLine()
                                if (line.isNullOrEmpty()) {
                                    break
                                }
                            }
                            val target = requestLine.split(" ").getOrNull(1) ?: ""
                            val (status, body) = respond(target)
                            val bytes = body.toByteArray(Charsets.UTF_8)
                            val head =
                                "HTTP/1.1 $status\r\nContent-Type: text/plain\r\n" +
                                    "Content-Length: ${bytes.size}\r\nConnection: close\r\n\r\n"
                            client.getOutputStream().write(head.toByteArray())
                            client.getOutputStream().write(bytes)
                            client.getOutputStream().flush()
                        }
                    } catch (error: Exception) {
                        if (running.get()) {
                            // One broken connection must not stop later requests in this test run.
                            System.err.println("probe test server connection failed: $error")
                        }
                    }
                }
            }.apply {
                isDaemon = true
                start()
            }
    }

    fun stop() {
        running.set(false)
        socket?.close()
        socket = null
        thread = null
    }

    private fun respond(target: String): Pair<String, String> {
        val path = target.substringBefore("?")
        val query = parseQuery(target.substringAfter("?", ""))
        return when (path) {
            "/popular" -> {
                "200 OK" to "Probe Series|/series/1|cover.jpg"
            }

            "/latest" -> {
                "200 OK" to "Latest Series|/series/2|latest.jpg"
            }

            "/search" -> {
                "200 OK" to
                    "Author=${query["author"]} Sort=${query["sort"]}:${query["asc"]} Tag=${query["tag"]} Q=${query["q"]}|/series/1|cover.jpg"
            }

            "/series/1" -> {
                "200 OK" to "Probe Series|Probe description|Probe Author|Probe Artist|Action|1"
            }

            "/series/2" -> {
                "200 OK" to "Latest Series|Latest description|Latest Author|Latest Artist|Drama|1"
            }

            "/series/1/chapters" -> {
                "200 OK" to
                    "Chapter 1|/chapter/1|ProbeScan|1|1700000000000\nChapter 2|/chapter/2|ProbeScan|2|1700000001000"
            }

            "/series/2/chapters" -> {
                "200 OK" to "Chapter 1|/chapter/3|ProbeScan|1|1700000000000"
            }

            "/chapter/1" -> {
                "200 OK" to "/pages/1.png\n/pages/2.png"
            }

            "/chapter/2", "/chapter/3" -> {
                "200 OK" to "/pages/3.png"
            }

            "/parsed/popular" -> {
                "200 OK" to """<a class="m" href="/series/parsed">Parsed Series</a>"""
            }

            "/series/parsed" -> {
                "200 OK" to "<h1>Parsed Details</h1>"
            }

            "/series/parsed/chapters" -> {
                "200 OK" to """<ul><li class="c"><a href="/chapter/parsed">Chapter 9</a></li></ul>"""
            }

            "/chapter/parsed" -> {
                "200 OK" to """<img id="pic" src="/pages/9.png">"""
            }

            "/chapter/direct" -> {
                "200 OK" to "viewer"
            }

            "/image-url" -> {
                "200 OK" to "https://images.invalid/probe-${query["index"]}.png"
            }

            else -> {
                "404 Not Found" to "missing $path"
            }
        }
    }

    private fun parseQuery(raw: String): Map<String, String> =
        raw
            .split("&")
            .filter(String::isNotBlank)
            .associate { part ->
                val key = part.substringBefore("=")
                val value = URLDecoder.decode(part.substringAfter("=", ""), Charsets.UTF_8.name())
                key to value
            }
}
