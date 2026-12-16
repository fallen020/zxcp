// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.model.SMangaUpdate
import eu.kanade.tachiyomi.source.online.HttpSource
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.putJsonArray
import kotlinx.serialization.json.putJsonObject
import java.net.URI
import java.net.URISyntaxException
import eu.kanade.tachiyomi.source.model.Page as SourcePage

class SourceDispatcher {
    private val json = Json

    private companion object {
        /** How many page image resolutions may run at once inside one page list. */
        const val PAGE_RESOLUTION_PARALLELISM = 8
    }

    /** Returns a page of popular series from the selected source. */
    suspend fun popular(params: JsonObject?): JsonElement {
        val page = JsonParams.requiredInt(params, "page")
        val (source, namespace) = loadSource(params)
        return inPreferenceNamespace(namespace) { pageInfoOf(json, source.getPopularManga(page = page)) }
    }

    /** Returns a page of latest updates, or fails when unsupported. */
    suspend fun latest(params: JsonObject?): JsonElement {
        val page = JsonParams.requiredInt(params, "page")
        val (source, namespace) = loadSource(params)
        if (!source.supportsLatest) {
            throw ExtensionException("source does not support latest updates")
        }
        return inPreferenceNamespace(namespace) { pageInfoOf(json, source.getLatestUpdates(page = page)) }
    }

    suspend fun search(params: JsonObject?): JsonElement {
        val query = JsonParams.requiredString(params, "query")
        val page = JsonParams.requiredInt(params, "page")
        val (source, namespace) = loadSource(params)
        return inPreferenceNamespace(namespace) {
            val filters = source.getFilterList()
            applyFilters(filters, params?.get("filters"))
            pageInfoOf(json, source.getSearchManga(page = page, query = query, filters = filters))
        }
    }

    suspend fun update(params: JsonObject?): JsonElement {
        val (source, namespace) = loadSource(params)
        val manga = SManga.create().apply { url = JsonParams.requiredString(params, "url") }
        val result = mangaUpdate(source, namespace, manga)
        val info =
            SeriesUpdateInfo(
                ModelMapping.series(result.manga),
                result.chapters.map(ModelMapping::chapter),
            )
        return json.encodeToJsonElement(SeriesUpdateInfo.serializer(), info)
    }

    /** Fetches series details and chapters for an already loaded source inside its preference namespace. */
    @Suppress("DEPRECATION") // the host calls the deprecated published chapter hook below
    internal suspend fun mangaUpdate(
        source: Source,
        namespace: String,
        manga: SManga,
    ): SMangaUpdate =
        inPreferenceNamespace(namespace) {
            val result =
                source.getMangaUpdate(
                    manga = manga,
                    chapters = emptyList(),
                    fetchDetails = true,
                    fetchChapters = true,
                )
            (source as? HttpSource)?.let { httpSource ->
                result.chapters.forEach { chapter -> httpSource.prepareNewChapter(chapter, result.manga) }
            }
            result
        }

    /** Returns the pages of one chapter, with resolved image URLs and source request headers. */
    suspend fun pageList(params: JsonObject?): JsonElement {
        val (source, namespace) = loadSource(params)
        val chapter = SChapter.create().apply { url = JsonParams.requiredString(params, "url") }
        val (pages, headers) =
            inPreferenceNamespace(namespace) {
                val listed = source.getPageList(chapter = chapter)
                // Up to PAGE_RESOLUTION_PARALLELISM resolutions run at once on this one
                // source instance, so an extension's image-URL resolution must tolerate
                // concurrent calls from this host. Page order is preserved by awaitAll.
                val semaphore = Semaphore(PAGE_RESOLUTION_PARALLELISM)
                val resolved =
                    coroutineScope {
                        listed
                            .map { page ->
                                async {
                                    semaphore.withPermit {
                                        resolveImageUrl(source, page)
                                        PageInfo(page.index, page.url, page.imageUrl, pageHeaders(source, page))
                                    }
                                }
                            }.awaitAll()
                    }
                resolved to (source as? HttpSource)?.headers
            }
        return buildJsonObject {
            put("pages", json.encodeToJsonElement(ListSerializer(PageInfo.serializer()), pages))
            putJsonObject("headers") {
                headers?.names()?.sorted()?.forEach { name ->
                    putJsonArray(name) {
                        headers.values(name).forEach { add(JsonPrimitive(it)) }
                    }
                }
            }
        }
    }

    suspend fun filterList(params: JsonObject?): JsonElement {
        val (source, namespace) = loadSource(params)
        val definitions =
            inPreferenceNamespace(namespace) {
                buildJsonObject {
                    putJsonArray("filters") {
                        source.getFilterList().forEach { add(filterDefinition(it)) }
                    }
                }
            }
        return definitions
    }

    suspend fun imageUrl(params: JsonObject?): JsonElement {
        val (source, namespace) = loadSource(params)
        val page =
            SourcePage(
                index = JsonParams.int(params?.get("index")) ?: 0,
                url = JsonParams.requiredString(params, "url"),
                imageUrl = JsonParams.string(params?.get("imageUrl")),
            )
        val resolved = inPreferenceNamespace(namespace) { resolveImageUrl(source, page) }
        return buildJsonObject {
            put("imageUrl", JsonPrimitive(resolved ?: page.imageUrl ?: ""))
        }
    }

    internal fun pageHeaders(
        source: Source,
        page: SourcePage,
    ): Map<String, List<String>> {
        val httpSource = source as? HttpSource ?: return emptyMap()
        return try {
            val image = httpSource.imageRequestHeaders(page).toMultimap()
            val inherited = mutableMapOf<String, MutableList<String>>()
            for ((name, values) in httpSource.headers.toMultimap()) {
                inherited.getOrPut(name.lowercase()) { mutableListOf() }.addAll(values)
            }
            val explicit = java.util.TreeMap<String, List<String>>(String.CASE_INSENSITIVE_ORDER)
            for ((name, values) in image) {
                val inheritedValues = inherited[name.lowercase()]
                val pageValues = values.filter { inheritedValues?.remove(it) != true }
                if (pageValues.isNotEmpty()) {
                    explicit[name] = pageValues
                }
            }
            explicit
        } catch (_: IllegalArgumentException) {
            // An image request built from an unresolvable URL must not discard the
            // page, but no image request was built, so no per-page headers exist.
            // The downloader then applies its filtered source-wide fallback.
            emptyMap()
        }
    }

    // The published guard calls the extension only when the parsed image URL is
    // missing. A failure inside the extension propagates to the caller, as it
    // does for a page load in the host app; only an empty answer falls back.
    private suspend fun resolveImageUrl(
        source: Source,
        page: SourcePage,
    ): String? {
        val existing = page.imageUrl
        val httpSource = source as? HttpSource
        val resolved =
            when {
                !existing.isNullOrEmpty() -> {
                    absolutize(page.url, existing)
                }

                httpSource == null -> {
                    page.imageUrl
                }

                else -> {
                    val answer = httpSource.getImageUrl(page)
                    if (answer.isNotEmpty()) absolutize(page.url, answer) else page.imageUrl
                }
            }
        page.imageUrl = resolved
        return resolved
    }
}

/** Resolves a relative image URL against the page URL it was parsed from. */
private fun absolutize(
    pageUrl: String,
    imageUrl: String,
): String {
    val uri =
        try {
            URI(imageUrl)
        } catch (_: URISyntaxException) {
            null
        }
    val base =
        try {
            URI(pageUrl)
        } catch (_: URISyntaxException) {
            null
        }
    return when {
        imageUrl.isEmpty() || uri == null || base == null -> imageUrl
        uri.isAbsolute || !base.isAbsolute -> imageUrl
        else -> base.resolve(uri).toString()
    }
}

private fun pageInfoOf(
    json: Json,
    result: MangasPage,
): JsonElement {
    val page = MangasPageInfo(result.mangas.map(ModelMapping::series), result.hasNextPage)
    return json.encodeToJsonElement(MangasPageInfo.serializer(), page)
}

/** Loads the source selected by request parameters, with its preference namespace. */
internal fun loadSource(params: JsonObject?): Pair<Source, String> {
    val id = JsonParams.requiredString(params, "sourceId")
    val path = JsonParams.requiredString(params, "jarPath")
    val loaded = ExtensionLoader.load(path)
    val source = loaded.find(id) ?: throw ExtensionException("unknown source: $id")
    return source to loaded.packageName.ifBlank { java.io.File(path).nameWithoutExtension }
}
