// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.Source
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject

/** Calls source methods and maps their models to the wire representation. */
class SourceDispatcher {
    private val json = Json

    /** Returns the first page of popular series from the selected source. */
    suspend fun popular(params: JsonObject?): JsonElement {
        val source = sourceFor(params)
        val page = JsonParams.int(params?.get("page")) ?: DEFAULT_PAGE
        return pageInfo(source.getPopularManga(page = page))
    }

    /** Returns the first page of latest updates, or fails when unsupported. */
    suspend fun latest(params: JsonObject?): JsonElement {
        val source = sourceFor(params)
        if (!source.supportsLatest) {
            throw ExtensionException("source does not support latest updates")
        }
        val page = JsonParams.int(params?.get("page")) ?: DEFAULT_PAGE
        return pageInfo(source.getLatestUpdates(page = page))
    }

    /** Searches the selected source with the given query and supplied filter values. */
    suspend fun search(params: JsonObject?): JsonElement {
        val source = sourceFor(params)
        val query = JsonParams.string(params?.get("query")).orEmpty()
        val page = JsonParams.int(params?.get("page")) ?: DEFAULT_PAGE
        val filters = source.getFilterList()
        applyFilters(filters, params?.get("filters"))
        val result = source.getSearchManga(page = page, query = query, filters = filters)
        return pageInfo(result)
    }

    /** Returns combined series details and chapters from one source call. */
    suspend fun update(params: JsonObject?): JsonElement {
        val source = sourceFor(params)
        val manga = SManga.createManga().apply { url = JsonParams.required(params, "url") }
        val result =
            source.getMangaUpdate(
                manga = manga,
                chapters = emptyList(),
                fetchDetails = true,
                fetchChapters = true,
            )
        val info =
            SeriesUpdateInfo(
                ModelMapping.series(result.manga),
                result.chapters.map(ModelMapping::chapter),
            )
        return json.encodeToJsonElement(SeriesUpdateInfo.serializer(), info)
    }

    /** Returns the pages of one chapter. */
    suspend fun pageList(params: JsonObject?): JsonElement {
        val source = sourceFor(params)
        val chapter = SChapter.createChapter().apply { url = JsonParams.required(params, "url") }
        val pages =
            source.getPageList(chapter = chapter).map { PageInfo(it.index, it.url, it.imageUrl) }
        return json.encodeToJsonElement(ListSerializer(PageInfo.serializer()), pages)
    }

    private fun sourceFor(params: JsonObject?): Source {
        val id =
            JsonParams.string(params?.get("sourceId"))
                ?: throw ExtensionException("sourceId is required")
        val path = JsonParams.required(params, "jarPath")
        return ExtensionLoader.load(path).find(id)
            ?: throw ExtensionException("unknown source: $id")
    }

    private fun pageInfo(result: MangasPage): JsonElement {
        val page = MangasPageInfo(result.mangas.map(ModelMapping::series), result.hasNextPage)
        return json.encodeToJsonElement(MangasPageInfo.serializer(), page)
    }

    private companion object {
        const val DEFAULT_PAGE = 1
    }
}
