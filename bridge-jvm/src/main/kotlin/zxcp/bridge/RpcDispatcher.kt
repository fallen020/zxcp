// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.CatalogueSource
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.putJsonArray

/** Handles protocol methods and delegates source calls. */
class RpcDispatcher {
    private val json = Json
    private val sources = SourceDispatcher()
    private val preferences = PreferenceRpc { params -> loadSource(params) }

    suspend fun dispatch(
        method: String,
        params: JsonObject?,
    ): JsonElement =
        when (method) {
            "initialize" -> initialize(params)
            "verifyJar" -> verify(params)
            "source.list" -> listSources(params)
            else -> dispatchSource(method, params) ?: throw ExtensionException("unknown method: $method")
        }

    private suspend fun dispatchSource(
        method: String,
        params: JsonObject?,
    ): JsonElement? =
        when (method) {
            "getPopularManga" -> sources.popular(params)
            "getLatestUpdates" -> sources.latest(params)
            "getSearchManga" -> sources.search(params)
            "getMangaUpdate" -> sources.update(params)
            "getPageList" -> sources.pageList(params)
            "getFilterList" -> sources.filterList(params)
            "getImageUrl" -> sources.imageUrl(params)
            "getPreferenceScreen" -> preferences.preferenceScreen(params)
            "getPreferences" -> preferences.preferences(params)
            "setPreference" -> preferences.setPreference(params)
            else -> null
        }

    private fun initialize(params: JsonObject?): JsonObject {
        val requested =
            (params?.get("protocolVersion") as? JsonPrimitive)
                ?.takeIf { !it.isString }
                ?.content
                ?.toIntOrNull()
        if (requested == null) {
            throw ExtensionException(
                "protocol version mismatch: protocolVersion must be the integer $PROTOCOL_VERSION",
            )
        }
        if (requested != PROTOCOL_VERSION) {
            throw ExtensionException(
                "protocol version mismatch: CLI uses $requested, bridge uses $PROTOCOL_VERSION",
            )
        }
        optionalString(params, "extensionJar")?.let(ExtensionLoader::validateLibraryVersion)
        optionalString(params, "extensionLib")?.let(ExtensionLoader::validateVersion)
        rejectUnsupportedLibraries(params)
        return buildJsonObject {
            put("protocolVersion", JsonPrimitive(PROTOCOL_VERSION))
            put("bridgeVersion", JsonPrimitive(BRIDGE_VERSION))
            putJsonArray("extensionLibVersions") {
                SUPPORTED_LIBRARY_VERSIONS.forEach { add(JsonPrimitive(it)) }
            }
        }
    }

    private fun verify(params: JsonObject?): JsonObject {
        val path = JsonParams.requiredString(params, "jarPath")
        val digests = JarVerifier.signerDigests(path)
        return buildJsonObject {
            putJsonArray("signerDigests") { digests.forEach { add(JsonPrimitive(it)) } }
        }
    }

    private fun listSources(params: JsonObject?): JsonObject {
        val path = JsonParams.requiredString(params, "jarPath")
        val sources =
            ExtensionLoader.load(path).sources.map { source ->
                SourceInfo(
                    id = source.id.toString(),
                    name = source.name,
                    language = if (source is CatalogueSource) source.lang else "",
                )
            }
        return buildJsonObject {
            val list = json.encodeToJsonElement(ListSerializer(SourceInfo.serializer()), sources)
            put("sources", list)
        }
    }

    private fun optionalString(
        params: JsonObject?,
        key: String,
    ): String? =
        when (val element = params?.get(key)) {
            null, JsonNull -> null
            else -> JsonParams.string(element) ?: throw ExtensionException("$key must be a string")
        }

    private fun rejectUnsupportedLibraries(params: JsonObject?) {
        val requested =
            optionalString(params, "extensionLibVersions")
                ?.split(',')
                ?.map(String::trim)
                .orEmpty()
        val unsupported = requested.filterNot { it.toIntOrNull() in SUPPORTED_LIBRARY_VERSIONS }
        if (unsupported.isNotEmpty()) {
            throw ExtensionException("unsupported extension library versions: $unsupported")
        }
    }
}
